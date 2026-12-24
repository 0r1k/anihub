//! Local HTTP proxy between the video player and video hostings.
//!
//! Some hostings drop a part of new connections: kodik's CDN leaves every third connection unanswered. A player
//! waits for its network timeout on each of them (mpv: 60 seconds), and ffmpeg opens a new connection for every
//! 6-second HLS segment, so the video starts slowly, freezes or does not start.
//!
//! The proxy keeps working connections to the hosting alive and reuses them for the next segments, gives up a
//! connection attempt after a few seconds and tries again, and resumes a broken download from the last received
//! byte. Players get `http://127.0.0.1:<port>/<origin id>/<path of the hosting>` urls: relative urls of HLS
//! playlists keep working, absolute ones are rewritten to the proxy as well.
//!
//! A download the player stops reading (pause, full cache) is closed and requested again from the next byte when
//! the player reads on: OK.ru's CDN (yummy-anime) sends a few megabytes of other data on a connection that stood
//! for minutes, and the picture and the sound break for minutes.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use reqwest::{Response, StatusCode, Url};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::http::{MOBILE_USER_AGENT, describe};
use super::model::Video;

/// Dash manifests may point to other hosts with absolute urls and are not rewritten: played directly.
const PROXIED_KINDS: [&str; 3] = ["m3u8", "mp4", "webm"];
const RETRY_STATUSES: [u16; 3] = [502, 503, 504];
const PLAYLIST_MAX_SIZE: usize = 4 * 1024 * 1024;
const HEAD_MAX_SIZE: usize = 64 * 1024;
const KEEP_CONNECTIONS: usize = 8;
/// Player request headers passed to the hosting and hosting response headers passed to the player.
const FORWARDED_REQUEST: [&str; 2] = ["range", "if-range"];
const FORWARDED_RESPONSE: [&str; 6] =
    ["content-type", "content-length", "content-range", "accept-ranges", "last-modified", "etag"];

static URI_ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"URI="([^"]+)""#).unwrap());
static RANGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*bytes=(\d+)-(\d*)\s*$").unwrap());
static CONTENT_RANGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*bytes\s+(\d+)-\d+/(\d+|\*)\s*$").unwrap());

type Headers = BTreeMap<String, String>;

#[derive(Clone, Copy)]
struct Timing {
    /// A lost connection attempt is given up quickly: the next one usually succeeds at once.
    connect: Duration,
    /// No data from the hosting for this long: reconnect and continue from the received byte.
    read: Duration,
    /// The pause before the next attempt after a refusal.
    pause: Duration,
    /// The player has not read for this long: the download is requested again from the next byte.
    idle: Duration,
    /// A keep-alive connection without a new request for this long is closed (and so is a request head that never
    /// ends). Players send the next request on a new connection then, so a long pause does not break the video.
    keep_alive: Duration,
    attempts: u32,
}

const TIMING: Timing = Timing {
    connect: Duration::from_secs(3),
    read: Duration::from_secs(15),
    pause: Duration::from_secs(1),
    idle: Duration::from_secs(10),
    keep_alive: Duration::from_secs(120),
    attempts: 8,
};

/// `scheme://host` and the rest of an http(s) url. A broken one is left to the player, which reports it.
fn split_url(url: &str) -> Option<(&str, &str)> {
    let parsed = Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let start = url.find("://")? + 3;
    let end = url[start..].find(['/', '?', '#']).map_or(url.len(), |i| start + i);
    Some((&url[..end], url[end..].split('#').next().unwrap_or_default()))
}

/// (100, "200") of `bytes=100-200`; (0, "") without a range or with a suffix one.
fn range(value: Option<&String>) -> (u64, String) {
    let found = value.and_then(|v| RANGE.captures(v));
    found.map_or((0, String::new()), |m| (m[1].parse().unwrap_or(0), m[2].into()))
}

fn header<'a>(response: &'a Response, name: &str) -> &'a str {
    response.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or_default()
}

/// `bytes 100-199/1000` -> (100, Some(1000)); `bytes 100-199/*` -> (100, None).
fn content_range(value: &str) -> Option<(u64, Option<u64>)> {
    let found = CONTENT_RANGE.captures(value)?;
    Some((found[1].parse().ok()?, found[2].parse().ok()))
}

/// Size of the whole file on the hosting, if the response tells it.
fn file_size(status: StatusCode, length: &str, range: &str) -> Option<u64> {
    match status {
        StatusCode::PARTIAL_CONTENT => content_range(range)?.1,
        StatusCode::OK => length.parse().ok(),
        _ => None,
    }
}

/// Bytes to drop from a resumed download so that it continues at `offset` of the file.
///
/// None: the response cannot continue the body given to the player (an error page, a range after the offset,
/// another file), it must not get into the video.
fn resume_skip(status: StatusCode, length: &str, range: &str, offset: u64, size: Option<u64>) -> Option<u64> {
    if let (Some(size), Some(new_size)) = (size, file_size(status, length, range))
        && size != new_size
    {
        return None;
    }
    match status {
        // the hosting ignored the range and sends the file from the start
        StatusCode::OK => Some(offset),
        StatusCode::PARTIAL_CONTENT => match content_range(range) {
            Some((start, _)) => offset.checked_sub(start),
            // no Content-Range: trust that the requested range came
            None => Some(0),
        },
        _ => None,
    }
}

struct Request {
    method: String,
    target: String,
    headers: Headers,
    keep_alive: bool,
}

struct Server {
    port: u16,
    client: reqwest::Client,
    /// (scheme://host of the hosting, headers it requires) by the origin id of the local url path.
    origins: Mutex<Vec<(String, Headers)>>,
    timing: Timing,
}

#[derive(Default)]
pub struct StreamProxy {
    /// Two episodes started at once must not start two servers.
    server: tokio::sync::Mutex<Option<Arc<Server>>>,
}

impl StreamProxy {
    /// Videos to give the player: the supported ones point to the proxy and need no headers.
    pub async fn wrap(&self, videos: &[Video]) -> anyhow::Result<Vec<Video>> {
        let server = {
            let mut server = self.server.lock().await;
            match &*server {
                Some(server) => server.clone(),
                None => server.insert(Server::start(TIMING).await?).clone(),
            }
        };
        Ok(videos.iter().map(|v| server.wrap(v)).collect())
    }
}

impl Server {
    async fn start(timing: Timing) -> anyhow::Result<Arc<Self>> {
        // the user's proxy is for the sites: players never used it for the video itself
        let client = reqwest::Client::builder()
            .user_agent(MOBILE_USER_AGENT)
            .referer(false)
            .connect_timeout(timing.connect)
            .read_timeout(timing.read)
            // hostings close idle connections themselves, keep them while the player cache is full
            .pool_max_idle_per_host(KEEP_CONNECTIONS)
            .pool_idle_timeout(Duration::from_secs(60))
            .build()?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        log::info!("stream proxy on 127.0.0.1:{port}");
        let server = Arc::new(Self { port, client, origins: Mutex::default(), timing });
        let accepting = server.clone();
        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((socket, _)) => {
                        let server = accepting.clone();
                        // an error: the player closed the connection (seek, stop)
                        tokio::spawn(async move { server.handle(socket).await });
                    }
                    Err(e) => {
                        log::warn!("stream proxy: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        });
        Ok(server)
    }

    fn wrap(&self, video: &Video) -> Video {
        if !PROXIED_KINDS.contains(&video.kind.as_str()) {
            return video.clone();
        }
        match self.local_url(&video.url, &video.headers) {
            Some(url) => Video::new(&video.kind, video.quality, url),
            None => video.clone(),
        }
    }

    fn local_url(&self, url: &str, headers: &Headers) -> Option<String> {
        let (origin, rest) = split_url(url)?;
        let mut origins = self.origins.lock().unwrap();
        let known = origins.iter().position(|(o, h)| o == origin && h == headers);
        let id = known.unwrap_or_else(|| {
            origins.push((origin.into(), headers.clone()));
            origins.len() - 1
        });
        let slash = if rest.starts_with('/') { "" } else { "/" };
        Some(format!("http://127.0.0.1:{}/{id}{slash}{rest}", self.port))
    }

    /// `/<origin id>/path?query` -> hosting url and its headers.
    fn upstream(&self, target: &str) -> Option<(String, Headers)> {
        // absolute form, sent by players configured to use an http proxy
        let target = split_url(target).map_or(target, |(_, rest)| rest);
        let (id, rest) = target.trim_start_matches('/').split_once('/')?;
        let origins = self.origins.lock().unwrap();
        let (origin, headers) = origins.get(id.parse::<usize>().ok()?)?;
        Some((format!("{origin}/{rest}"), headers.clone()))
    }

    /// Point every uri of the HLS playlist (variants, segments, keys, init sections) to the proxy.
    fn rewrite_playlist(&self, text: &str, base: &Url, headers: &Headers) -> String {
        let local = |uri: &str| {
            let url = base.join(uri.trim()).ok().and_then(|u| self.local_url(u.as_str(), headers));
            // a broken uri in the playlist: the player gets it as it is
            url.unwrap_or_else(|| uri.into())
        };
        let mut result = String::new();
        for line in text.lines() {
            let stripped = line.trim();
            if stripped.is_empty() {
                result.push_str(line);
            } else if !stripped.starts_with('#') {
                result.push_str(&local(stripped));
            } else {
                let line = URI_ATTRIBUTE.replace_all(line, |m: &regex::Captures| format!("URI=\"{}\"", local(&m[1])));
                result.push_str(&line);
            }
            result.push('\n');
        }
        result
    }

    // --- server --------------------------------------------------------------

    async fn handle(&self, mut socket: TcpStream) -> std::io::Result<()> {
        let _ = socket.set_nodelay(true);
        let mut buffer = Vec::new();
        loop {
            let request = tokio::time::timeout(self.timing.keep_alive, read_request(&mut socket, &mut buffer)).await;
            let Ok(Ok(Some(request))) = request else { break };
            if !self.serve(&request, &mut socket).await? || !request.keep_alive {
                break;
            }
        }
        socket.shutdown().await
    }

    /// Answer one request. False: the connection must be closed (the body is incomplete).
    async fn serve(&self, request: &Request, socket: &mut TcpStream) -> std::io::Result<bool> {
        let head_only = request.method == "HEAD";
        let upstream = self.upstream(&request.target);
        let Some((url, extra)) = upstream.filter(|_| head_only || request.method == "GET") else {
            return send_error(socket, "404 Not Found").await;
        };
        let wanted_range = request.headers.get("range");
        let forwarded = FORWARDED_REQUEST.iter().filter_map(|n| Some((*n, request.headers.get(*n)?)));
        let mut headers: Vec<(String, String)> = forwarded.map(|(n, v)| (n.into(), v.clone())).collect();
        // file position of the first byte given to the player
        let (mut body_start, range_end) = range(wanted_range);
        let mut sent: u64 = 0;
        // the status line is sent: a retry continues the body
        let mut started = false;
        let mut length: Option<u64> = None;
        // of the whole file: a resume from another file is refused
        let mut size: Option<u64> = None;
        // failed tries in a row
        let mut attempt = 0;

        'attempts: while attempt < self.timing.attempts {
            attempt += 1;
            // file position the body continues from
            let offset = body_start + sent;
            if started {
                if sent > 0 {
                    headers.retain(|(n, _)| n != "range");
                    headers.push(("range".into(), format!("bytes={offset}-{range_end}")));
                }
                log::info!("stream proxy: {url} again at byte {offset} (attempt {attempt})");
            }
            let mut upstream = self.client.get(&url).header("Accept-Encoding", "identity");
            for (name, value) in extra.iter().chain(headers.iter().map(|(n, v)| (n, v))) {
                upstream = upstream.header(name, value);
            }
            let mut response = match upstream.send().await {
                Ok(response) => response,
                Err(e) if e.is_builder() => return send_error(socket, "502 Bad Gateway").await,
                // a lost connection attempt: try again on another connection
                Err(e) => {
                    log::info!("stream proxy: {} (attempt {attempt})", describe(&e));
                    continue;
                }
            };
            let status = response.status();
            let mut skip = 0;
            if started {
                let (length, range) = (header(&response, "content-length"), header(&response, "content-range"));
                match resume_skip(status, length, range, offset, size) {
                    Some(bytes) => skip = bytes,
                    None => {
                        log::warn!("stream proxy: resume of {url} at {offset} refused: {status}, {range:?}, {length}");
                        tokio::time::sleep(self.timing.pause).await;
                        continue;
                    }
                }
            } else {
                if RETRY_STATUSES.contains(&status.as_u16()) && attempt < self.timing.attempts {
                    log::info!("stream proxy: {status} {url}, retry");
                    tokio::time::sleep(self.timing.pause).await;
                    continue;
                }
                let kind = header(&response, "content-type").to_string();
                let path = response.url().path().to_lowercase();
                let playlist =
                    path.ends_with(".m3u8") || path.ends_with(".m3u") || kind.to_lowercase().contains("mpegurl");
                if status.is_success() && playlist {
                    let base = response.url().clone();
                    let Ok(body) = response.bytes().await else { continue };
                    let is_text = body.len() <= PLAYLIST_MAX_SIZE && body.trim_ascii_start().starts_with(b"#EXTM3U");
                    let body = if is_text {
                        self.rewrite_playlist(&String::from_utf8_lossy(&body), &base, &extra).into_bytes()
                    } else {
                        body.to_vec()
                    };
                    let kind = if kind.is_empty() { "application/vnd.apple.mpegurl".into() } else { kind };
                    let reply = [("content-type", kind), ("content-length", body.len().to_string())];
                    // the player may have asked for a range: it gets the whole playlist
                    send_head(socket, StatusCode::OK, &reply, true).await?;
                    if !head_only {
                        socket.write_all(&body).await?;
                    }
                    return Ok(true);
                }
                let given = |name: &&str| response.headers().contains_key(*name);
                let reply: Vec<(&str, String)> = FORWARDED_RESPONSE
                    .into_iter()
                    .filter(given)
                    .map(|name| (name, header(&response, name).to_string()))
                    .collect();
                let range = header(&response, "content-range");
                length = header(&response, "content-length").parse().ok();
                size = file_size(status, header(&response, "content-length"), range);
                if status == StatusCode::OK {
                    body_start = 0; // the range is ignored: the whole file comes
                } else if let Some((start, _)) = content_range(range) {
                    body_start = start;
                }
                send_head(socket, status, &reply, length.is_some()).await?;
                started = true;
                if head_only {
                    return Ok(length.is_some());
                }
            }
            loop {
                let chunk = match response.chunk().await {
                    Ok(Some(chunk)) => chunk,
                    Ok(None) => break,
                    // a stalled or broken download
                    Err(e) => {
                        log::info!("stream proxy: {} (attempt {attempt})", describe(&e));
                        continue 'attempts;
                    }
                };
                let dropped = skip.min(chunk.len() as u64);
                skip -= dropped;
                let data = &chunk[dropped as usize..];
                if data.is_empty() {
                    continue;
                }
                let waiting = Instant::now();
                socket.write_all(data).await?;
                sent += data.len() as u64;
                if waiting.elapsed() > self.timing.idle && length.is_none_or(|l| sent < l) {
                    log::info!("stream proxy: the player was idle for {}s", waiting.elapsed().as_secs());
                    attempt = 0;
                    continue 'attempts;
                }
            }
            match length {
                Some(length) if sent < length => log::info!("stream proxy: {url} ended at {sent} of {length} bytes"),
                length => return Ok(length.is_some()),
            }
        }
        if !started {
            return send_error(socket, "504 Gateway Timeout").await;
        }
        // the player sees a short body and requests the rest itself
        log::warn!("stream proxy: gave up {url} at {sent} of {length:?} bytes");
        Ok(false)
    }
}

/// The next request of the connection, None if the player closed it.
async fn read_request(socket: &mut TcpStream, buffer: &mut Vec<u8>) -> std::io::Result<Option<Request>> {
    let end = loop {
        if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break end;
        }
        if buffer.len() > HEAD_MAX_SIZE || socket.read_buf(buffer).await? == 0 {
            return Ok(None);
        }
    };
    let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
    buffer.drain(..end + 4);
    let mut lines = head.split("\r\n");
    let mut parts = lines.next().unwrap_or_default().split(' ').map(String::from);
    let mut part = || parts.next().unwrap_or_default();
    let (method, target, version) = (part(), part(), part());
    let headers: Headers =
        lines.filter_map(|l| l.split_once(':')).map(|(n, v)| (n.trim().to_lowercase(), v.trim().into())).collect();
    let connection = headers.get("connection").map(|c| c.to_lowercase()).unwrap_or_default();
    let keep_alive = if version == "HTTP/1.1" { connection != "close" } else { connection == "keep-alive" };
    Ok(Some(Request { method: method.to_uppercase(), target, headers, keep_alive }))
}

async fn send_head(
    socket: &mut TcpStream,
    status: StatusCode,
    headers: &[(&str, String)],
    keep_alive: bool,
) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {} {}\r\n", status.as_u16(), status.canonical_reason().unwrap_or("OK"));
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(if keep_alive { "Connection: keep-alive\r\n\r\n" } else { "Connection: close\r\n\r\n" });
    socket.write_all(head.as_bytes()).await
}

async fn send_error(socket: &mut TcpStream, status: &str) -> std::io::Result<bool> {
    let head = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n");
    socket.write_all(head.as_bytes()).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::super::http::test_server::{answer, serve};
    use super::*;

    const FAST: Timing = Timing { pause: Duration::from_millis(5), attempts: 4, ..TIMING };

    async fn proxied(
        handler: impl Fn(&str, &str) -> String + Send + Sync + 'static,
        path: &str,
    ) -> (String, Arc<Server>) {
        let url = serve(handler).await;
        let server = Server::start(FAST).await.unwrap();
        let headers = BTreeMap::from([("X-Site".to_string(), "1".to_string())]);
        (server.local_url(&format!("{url}{path}"), &headers).unwrap(), server)
    }

    #[test]
    fn urls_and_ranges() {
        assert_eq!(split_url("https://a:1/b/c?x=1#y"), Some(("https://a:1", "/b/c?x=1")));
        assert_eq!(split_url("https://a?x"), Some(("https://a", "?x")));
        assert_eq!(split_url("http://[x/"), None);
        assert_eq!(split_url("ftp://a/"), None);
        assert_eq!(range(Some(&"bytes=5-9".into())), (5, "9".into()));
        assert_eq!(range(Some(&"bytes=-9".into())), (0, String::new()));
        let (ok, partial) = (StatusCode::OK, StatusCode::PARTIAL_CONTENT);
        assert_eq!(resume_skip(ok, "100", "", 40, Some(100)), Some(40));
        assert_eq!(resume_skip(ok, "90", "", 40, Some(100)), None);
        assert_eq!(resume_skip(partial, "", "bytes 30-99/100", 40, Some(100)), Some(10));
        assert_eq!(resume_skip(partial, "", "bytes 50-99/100", 40, Some(100)), None);
        assert_eq!(resume_skip(partial, "", "", 40, None), Some(0));
        assert_eq!(resume_skip(StatusCode::NOT_FOUND, "", "", 40, None), None);
    }

    #[tokio::test]
    async fn playlists_are_rewritten() {
        let playlist = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"/key\"\nseg 1.ts\nhttps://other.host/2.ts?a=b\n";
        let handler = move |head: &str, _: &str| {
            assert!(head.to_lowercase().contains("x-site: 1"));
            answer("200 OK", "", playlist)
        };
        let (url, server) = proxied(handler, "/v/index.m3u8").await;
        let text = reqwest::get(&url).await.unwrap().text().await.unwrap();
        let base = format!("http://127.0.0.1:{}", server.port);
        let key = format!("#EXT-X-KEY:METHOD=AES-128,URI=\"{base}/0/key\"");
        assert_eq!(text, format!("#EXTM3U\n{key}\n{base}/0/v/seg%201.ts\n{base}/1/2.ts?a=b\n"));
    }

    #[tokio::test]
    async fn broken_download_is_resumed() {
        let count = AtomicU32::new(0);
        let handler = move |head: &str, _: &str| match count.fetch_add(1, Ordering::SeqCst) {
            0 => answer("503 Busy", "", ""),
            // 10 bytes are promised, 4 are sent
            1 => "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n0123".into(),
            2 => answer("404 Not Found", "", "error page"),
            _ => {
                assert!(head.contains("range: bytes=4-"), "{head}");
                answer("206 Partial Content", "Content-Range: bytes 4-9/10\r\n", "456789")
            }
        };
        let (url, _server) = proxied(handler, "/v.mp4").await;
        assert_eq!(reqwest::get(&url).await.unwrap().text().await.unwrap(), "0123456789");
    }

    #[tokio::test]
    async fn errors() {
        let (url, server) = proxied(|_, _| answer("403 Forbidden", "", "no"), "/v.mp4").await;
        let response = reqwest::get(&url).await.unwrap();
        assert_eq!((response.status().as_u16(), response.text().await.unwrap()), (403, "no".into()));
        for path in ["/9/x", "/", "/x/y"] {
            let url = format!("http://127.0.0.1:{}{path}", server.port);
            assert_eq!(reqwest::get(url).await.unwrap().status(), 404);
        }
        let dead = server.local_url("http://127.0.0.1:1/x.mp4", &Headers::new()).unwrap();
        assert_eq!(reqwest::get(dead).await.unwrap().status(), 504);
    }

    #[tokio::test]
    async fn wrapped_videos() {
        let proxy = StreamProxy::default();
        let videos = [
            Video::new("m3u8", 720, "https://a/1.m3u8").header("Referer", "r"),
            Video::new("mpd", 720, "https://a/1.mpd"),
            Video::new("mp4", 720, "_"),
        ];
        let wrapped = proxy.wrap(&videos).await.unwrap();
        assert!(wrapped[0].url.starts_with("http://127.0.0.1:") && wrapped[0].headers.is_empty());
        assert_eq!(wrapped[1..], videos[1..]);
    }
}
