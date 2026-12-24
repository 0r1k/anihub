//! mpv with its JSON IPC: tracks the watched episode and time into the history, tells how the playback ended.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, WriteHalf};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::command::split_args;
use super::{Played, Player, PlayerError, Process};
use crate::common::history;
use crate::common::m3u::one_line;

/// A video is watched when played up to this percent (the rest is usually the ending).
const WATCHED_PERCENT: f64 = 80.0;
/// mpv exit code when none of the files could be played.
const EXIT_ALL_FAILED: i32 = 2;
const MONITOR_INTERVAL: Duration = Duration::from_secs(5);
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_ATTEMPTS: u32 = 50;
const CONNECT_DELAY: Duration = Duration::from_millis(100);

trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

#[cfg(unix)]
async fn open(path: &str) -> std::io::Result<Box<dyn Stream>> {
    Ok(Box::new(tokio::net::UnixStream::connect(path).await?))
}

#[cfg(windows)]
async fn open(path: &str) -> std::io::Result<Box<dyn Stream>> {
    Ok(Box::new(tokio::net::windows::named_pipe::ClientOptions::new().open(path)?))
}

#[derive(Default)]
struct Shared {
    /// Requests waiting for their reply, None: the connection is closed.
    replies: Mutex<Option<HashMap<u64, oneshot::Sender<Value>>>>,
    /// Reason of the last `end-file` event: eof, stop, quit, error, redirect, unknown.
    end_reason: Mutex<Option<String>>,
}

/// Minimal IPC client. A background task takes every line mpv sends: mpv closes the socket shortly before it
/// exits, and the last `end-file` must not be lost.
struct Ipc {
    shared: Arc<Shared>,
    writer: tokio::sync::Mutex<WriteHalf<Box<dyn Stream>>>,
    reading: JoinHandle<()>,
    next_id: AtomicU64,
}

impl Ipc {
    /// Wait until mpv creates the socket and connect to it.
    async fn connect(path: &str) -> Option<Self> {
        for _ in 0..CONNECT_ATTEMPTS {
            if let Ok(stream) = open(path).await {
                return Some(Self::new(stream));
            }
            tokio::time::sleep(CONNECT_DELAY).await;
        }
        None
    }

    fn new(stream: Box<dyn Stream>) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        let shared = Arc::new(Shared { replies: Mutex::new(Some(HashMap::new())), end_reason: Mutex::default() });
        let state = shared.clone();
        let reading = tokio::spawn(async move {
            let mut reader = BufReader::new(reader);
            let mut line = Vec::new();
            while reader.read_until(b'\n', &mut line).await.is_ok_and(|n| n > 0) {
                // a broken line (invalid UTF-8 in a title) must not hide the following events
                if let Ok(data) = serde_json::from_slice::<Value>(&line) {
                    state.dispatch(data);
                }
                line.clear();
            }
            // no reply comes after this
            *state.replies.lock().unwrap() = None;
        });
        Self { shared, writer: tokio::sync::Mutex::new(writer), reading, next_id: AtomicU64::new(1) }
    }

    /// None if mpv has closed the connection or has not answered.
    async fn property(&self, name: &str) -> Option<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, reply) = oneshot::channel();
        self.shared.replies.lock().unwrap().as_mut()?.insert(id, sender);
        let request = format!("{}\n", json!({"command": ["get_property", name], "request_id": id}));
        self.writer.lock().await.write_all(request.as_bytes()).await.ok()?;
        let reply = tokio::time::timeout(REPLY_TIMEOUT, reply).await;
        if reply.is_err()
            && let Some(replies) = self.shared.replies.lock().unwrap().as_mut()
        {
            replies.remove(&id);
        }
        reply.ok()?.ok()?.get("data").filter(|d| !d.is_null()).cloned()
    }
}

impl Drop for Ipc {
    fn drop(&mut self) {
        self.reading.abort();
    }
}

impl Shared {
    fn dispatch(&self, data: Value) {
        if let Some(event) = data.get("event") {
            if event == "end-file" {
                *self.end_reason.lock().unwrap() = data["reason"].as_str().map(String::from);
            }
        } else if let Some(id) = data["request_id"].as_u64()
            && let Some(reply) = self.replies.lock().unwrap().as_mut().and_then(|r| r.remove(&id))
        {
            let _ = reply.send(data);
        }
    }
}

/// How the playback ended by the reason of the last video. eof: played to the end; stop: the user skipped it
/// (`playlist-next`), the episodes go on; quit: the user closed mpv. Watching is counted by the position, not by the
/// reason: a stream cut by the network ends with eof too.
fn playback_result(end_reason: Option<&str>) -> Option<bool> {
    match end_reason {
        Some("eof" | "stop") => Some(true),
        Some("quit") => Some(false),
        _ => None,
    }
}

/// Map video headers to mpv arguments; a line break from the site would add a header of its own.
fn header_args(player: &Player) -> Vec<String> {
    let mut args = Vec::new();
    args.extend(player.header("user-agent").map(|v| format!("--user-agent={v}")));
    args.extend(player.header("referer").map(|v| format!("--referrer={v}")));
    for (name, value) in &player.videos[0].0.headers {
        if !name.eq_ignore_ascii_case("user-agent") && !name.eq_ignore_ascii_case("referer") {
            // one header per option: the plain option is a comma separated list and a comma in a value would split it
            args.push(format!("--http-header-fields-append={}: {}", one_line(name), one_line(value)));
        }
    }
    args
}

fn build_args(player: &Player, socket: &str, target: &str) -> Result<Vec<String>, PlayerError> {
    let mut args = header_args(player);
    args.extend(split_args(&player.args)?);
    if player.start > 0 {
        args.push(format!("--start={}", player.start));
    }
    args.push(format!("--input-ipc-server={socket}"));
    if let [(_, title)] = &player.videos[..] {
        args.push(format!("--force-media-title={}", one_line(title)));
    }
    args.push(target.into());
    Ok(args)
}

/// Write the current episode and time into the history, report the watched ones.
async fn monitor(player: &Player, ipc: &Ipc, watched: &Mutex<BTreeSet<String>>) {
    let (mut last_title, mut last_time) = (None, None);
    loop {
        // the playlist position, not media-title: the title of the history must stay the same
        let index = ipc.property("playlist-pos").await.and_then(|v| usize::try_from(v.as_i64()?).ok());
        let title = index.and_then(|i| Some(player.videos.get(i)?.1.as_str()));
        if title.is_some() && title != last_title {
            last_title = title;
            history::update_last("episode", title.into());
        }
        let time = ipc.property("time-pos").await.and_then(|v| v.as_f64()).map(|t| t as i64);
        if time.is_some() && time != last_time {
            last_time = time;
            history::update_last("time", time.into());
        }
        if let (Some(title), Some(on_watched)) = (title, &player.on_watched) {
            let percent = ipc.property("percent-pos").await.and_then(|v| v.as_f64());
            if percent.is_some_and(|p| p >= WATCHED_PERCENT) && watched.lock().unwrap().insert(title.into()) {
                on_watched(title);
            }
        }
        tokio::time::sleep(MONITOR_INTERVAL).await;
    }
}

pub async fn play(player: &Player, command: &[String], target: &str) -> Result<Played, PlayerError> {
    let dir = tempfile::Builder::new().prefix("anihub_mpv_").tempdir()?;
    let socket = if cfg!(windows) {
        // unique per player: a previous mpv can still be closing
        format!(r"\\.\pipe\mpvserver_{}_{:08x}", std::process::id(), rand::random::<u32>())
    } else {
        dir.path().join("socket").to_string_lossy().into_owned()
    };
    let args = build_args(player, &socket, target)?;
    let mut process = Process::spawn(command, &args)?;
    let watched = Mutex::new(BTreeSet::new());
    let ipc = tokio::sync::OnceCell::new();
    let tracking = async {
        if let Some(connected) = Ipc::connect(&socket).await {
            monitor(player, ipc.get_or_init(async || connected).await, &watched).await;
        }
        std::future::pending::<()>().await;
    };
    let status = tokio::select! {
        status = process.wait() => status?,
        () = tracking => unreachable!("the tracking has no end"),
    };
    let mut end_reason = None;
    if let Some(mut ipc) = ipc.into_inner() {
        // the events mpv sent before its exit: it closes the socket after them
        let _ = tokio::time::timeout(Duration::from_secs(1), &mut ipc.reading).await;
        end_reason = ipc.shared.end_reason.lock().unwrap().take();
    }
    // a dead link can close mpv before the IPC connects: its exit code tells it
    let all_failed = end_reason.is_none() && status.code() == Some(EXIT_ALL_FAILED);
    if end_reason.as_deref() == Some("error") || all_failed {
        return Err(PlayerError::Failed(player.videos.last().map(|(_, t)| t.clone()).unwrap_or_default()));
    }
    Ok(Played { completed: playback_result(end_reason.as_deref()), watched: watched.into_inner().unwrap() })
}

#[cfg(test)]
mod tests {
    use super::super::tests::player;
    use super::*;

    #[test]
    fn arguments() {
        let mut one = player("mpv", 1);
        one.videos[0].0.headers.insert("X-A".into(), "1,\r\n2".into());
        one.start = 7;
        // double quotes: the only ones on Windows
        one.args = r#"--fs --title="a b""#.into();
        let args = build_args(&one, "/s", "https://a/1.mp4").unwrap();
        let expected = [
            "--referrer=https://a/",
            "--http-header-fields-append=X-A: 1, 2",
            "--fs",
            "--title=a b",
            "--start=7",
            "--input-ipc-server=/s",
            "--force-media-title=T 1",
            "https://a/1.mp4",
        ];
        assert_eq!(args, expected);
    }

    #[test]
    fn results() {
        assert_eq!(playback_result(Some("eof")), Some(true));
        assert_eq!(playback_result(Some("quit")), Some(false));
        assert_eq!(playback_result(None), None);
    }

    #[tokio::test]
    async fn ipc() {
        let (client, server) = tokio::io::duplex(1024);
        let ipc = Ipc::new(Box::new(client));
        let mpv = tokio::spawn(async move {
            let (reader, mut writer) = tokio::io::split(server);
            let mut lines = BufReader::new(reader).lines();
            let request: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let reply = json!({"data": 5, "request_id": request["request_id"], "error": "success"});
            let end = r#"{"event":"end-file","reason":"quit"}"#;
            writer.write_all(format!("junk\n{{\"event\":\"pause\"}}\n{reply}\n{end}\n").as_bytes()).await.unwrap();
        });
        assert_eq!(ipc.property("time-pos").await, Some(json!(5)));
        mpv.await.unwrap();
        // closed: no answer and no hang
        assert_eq!(ipc.property("time-pos").await, None);
        assert_eq!(ipc.shared.end_reason.lock().unwrap().as_deref(), Some("quit"));
    }

    /// The real mpv, if it is installed.
    #[tokio::test]
    async fn real_mpv_reports_a_dead_link() {
        if super::super::resolve_command("mpv").is_err() {
            return;
        }
        let mut one = player("mpv", 1);
        one.args = "--no-config --vo=null --ao=null".into();
        one.videos[0].0.url = "http://127.0.0.1:1/x.mp4".into();
        assert!(matches!(one.play().await, Err(PlayerError::Failed(title)) if title == "T 1"));
    }
}
