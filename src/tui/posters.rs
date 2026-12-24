//! Title posters: kitty graphics protocol, sixel or iTerm2 images, colored half blocks as a fallback.

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use image::{DynamicImage, ImageReader};
use ratatui::buffer::Buffer;
use ratatui::layout::{Rect, Size};
use ratatui::widgets::StatefulWidget;
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::StatefulProtocol;
use ratatui_image::{Resize, StatefulImage};
use url::Url;

/// Enough for a sidebar poster, less data to send to the terminal on every redraw.
const MAX_WIDTH: u32 = 400;
const MAX_HEIGHT: u32 = 600;
const CACHE_SIZE: usize = 32;
/// Posters and avatars are a few hundred kilobytes: a bigger answer is not a poster.
const MAX_BYTES: usize = 5 * 1024 * 1024;
/// A few megabytes of PNG can hold a gigapixel image: anything larger is refused.
const MAX_PIXELS: u64 = 8192 * 8192;
/// The whole download: a poster is not worth a long wait.
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
/// A failed poster is not downloaded again for a while, or a dead url waits for the timeout on every open. A
/// network error is likely to pass: retried after a minute, the delay doubles with every failure in a row. A
/// missing or broken image (404, not an image, too large) waits the longest delay at once.
const RETRY_AFTER: Duration = Duration::from_secs(60);
const RETRY_AFTER_MAX: Duration = Duration::from_secs(3600);
const FAILED_SIZE: usize = 256;
/// Statuses of a server that is busy, not of a missing image. 401/403/451 too: a block page or a geo restriction
/// is what a proxy or another network fixes.
const TRANSIENT_STATUSES: [u16; 6] = [401, 403, 408, 425, 429, 451];

/// How the terminal draws images. Must be asked in the raw mode, before the events of the terminal are read.
pub fn picker() -> Picker {
    let mut picker = Picker::from_query_stdio().unwrap_or_else(|e| {
        log::info!("the terminal did not tell about its graphics: {e}");
        Picker::halfblocks()
    });
    // ratatui-image never asks Konsole about sixel (old versions drew it badly) and leaves it with colored blocks.
    // Asked and not assumed: a terminal started from Konsole inherits the variable
    let konsole = std::env::var("KONSOLE_VERSION").is_ok_and(|v| !v.is_empty());
    if konsole && !has_graphics(&picker) && !picker.tmux_detected() && terminal_has_sixel() {
        picker.set_protocol_type(ProtocolType::Sixel);
    }
    let size = picker.font_size();
    log::info!("images: {:?}, a cell is {}x{}", picker.protocol_type(), size.width, size.height);
    picker
}

/// Primary device attributes, `ESC [ ? 62 ; 4 c`: 4 is sixel.
fn has_sixel(answer: &[u8]) -> bool {
    let answer = String::from_utf8_lossy(answer);
    let attributes = answer.split_once("\x1b[?").and_then(|(_, rest)| rest.split_once('c'));
    attributes.is_some_and(|(list, _)| list.split(';').any(|a| a == "4"))
}

#[cfg(unix)]
fn terminal_has_sixel() -> bool {
    use std::io::Write;

    let mut out = std::io::stdout();
    if out.write_all(b"\x1b[c").and_then(|()| out.flush()).is_err() {
        return false;
    }
    let mut answer = Vec::new();
    // byte by byte and past the buffer of std: what follows the answer is for the event reader
    while !answer.ends_with(b"c") && answer.len() < 256 {
        let mut fd = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
        let mut byte = 0u8;
        // SAFETY: both pointers are to live variables of the given sizes
        let read = unsafe { libc::poll(&mut fd, 1, 1000) == 1 && libc::read(fd.fd, (&raw mut byte).cast(), 1) == 1 };
        if !read {
            break;
        }
        answer.push(byte);
    }
    has_sixel(&answer)
}

#[cfg(not(unix))]
fn terminal_has_sixel() -> bool {
    false
}

/// The terminal draws real images (otherwise colored half blocks).
pub fn has_graphics(picker: &Picker) -> bool {
    picker.protocol_type() != ProtocolType::Halfblocks
}

/// Thumbnails can be protocol-relative (//host/x.jpg) or site-relative (/x.jpg), item urls can be relative to the
/// base url of the site too. None if it cannot be resolved.
pub fn resolve_url(url: &str, page_url: &str, base_url: &str) -> Option<String> {
    if url.is_empty() {
        return None;
    }
    let base = Url::parse(base_url).ok();
    let page = match &base {
        Some(base) => base.join(page_url).ok(),
        None => Url::parse(page_url).ok(),
    };
    let resolved = match page.or(base) {
        Some(page) => page.join(url),
        None => Url::parse(url),
    };
    resolved.ok().filter(|u| matches!(u.scheme(), "http" | "https")).map(Into::into)
}

struct Failure {
    retry_at: Instant,
    count: u32,
}

#[derive(Default)]
struct State {
    /// The latest used last.
    images: Vec<(String, Arc<DynamicImage>)>,
    failed: HashMap<String, Failure>,
}

/// Downloaded images and the failures.
#[derive(Clone, Default)]
pub struct Posters(Arc<Mutex<State>>);

/// A failure and whether it will stay: a missing or broken image does, network errors and busy servers pass.
struct FetchError {
    error: anyhow::Error,
    lasting: bool,
}

fn passing(error: impl Into<anyhow::Error>) -> FetchError {
    FetchError { error: error.into(), lasting: false }
}

fn lasting(error: impl Into<anyhow::Error>) -> FetchError {
    FetchError { error: error.into(), lasting: true }
}

async fn download(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, FetchError> {
    let mut response = client.get(url).send().await.map_err(passing)?;
    if let Err(e) = response.error_for_status_ref() {
        let status = response.status();
        let stays = !status.is_server_error() && !TRANSIENT_STATUSES.contains(&status.as_u16());
        return Err(FetchError { error: e.into(), lasting: stays });
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(passing)? {
        data.extend_from_slice(&chunk);
        if data.len() > MAX_BYTES {
            return Err(lasting(anyhow::anyhow!("more than {MAX_BYTES} bytes")));
        }
    }
    Ok(data)
}

fn decode(data: &[u8]) -> Result<DynamicImage> {
    let reader = || ImageReader::new(Cursor::new(data)).with_guessed_format();
    let (width, height) = reader()?.into_dimensions()?;
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        bail!("{width}x{height} pixels");
    }
    let image = reader()?.decode()?;
    let small = width <= MAX_WIDTH && height <= MAX_HEIGHT;
    Ok(if small { image } else { image.thumbnail(MAX_WIDTH, MAX_HEIGHT) })
}

async fn load(client: &reqwest::Client, url: &str) -> Result<DynamicImage, FetchError> {
    let data = tokio::time::timeout(FETCH_TIMEOUT, download(client, url)).await.map_err(passing)??;
    let decoded = tokio::task::spawn_blocking(move || decode(&data)).await;
    decoded.map_err(lasting)?.map_err(lasting)
}

impl Posters {
    /// The image (cached), None if it is broken or failed recently: a poster is not worth an error on the screen.
    pub async fn fetch(&self, client: &reqwest::Client, url: &str) -> Option<Arc<DynamicImage>> {
        {
            let mut state = self.0.lock().unwrap();
            if let Some(i) = state.images.iter().position(|(known, _)| known == url) {
                let found = state.images.remove(i);
                state.images.push(found);
                return state.images.last().map(|(_, image)| image.clone());
            }
            if state.failed.get(url).is_some_and(|f| Instant::now() < f.retry_at) {
                return None;
            }
        }
        let result = load(client, url).await;
        let mut state = self.0.lock().unwrap();
        let failed = state.failed.remove(url);
        match result {
            Ok(image) => {
                let image = Arc::new(image);
                state.images.push((url.into(), image.clone()));
                let extra = state.images.len().saturating_sub(CACHE_SIZE);
                state.images.drain(..extra);
                Some(image)
            }
            Err(FetchError { error, lasting }) => {
                log::warn!("failed to load poster {url}: {error:#}");
                let count = failed.map_or(0, |f| f.count);
                let delay = RETRY_AFTER.saturating_mul(2u32.saturating_pow(count)).min(RETRY_AFTER_MAX);
                let retry_at = Instant::now() + if lasting { RETRY_AFTER_MAX } else { delay };
                if state.failed.len() >= FAILED_SIZE {
                    state.failed.clear();
                }
                state.failed.insert(url.into(), Failure { retry_at, count: count + 1 });
                None
            }
        }
    }

    /// Retry the failed posters right away: the network changed (a proxy was set), the old failures may be gone.
    pub fn forget_failures(&self) {
        self.0.lock().unwrap().failed.clear();
    }
}

/// An image on a screen.
#[derive(Default)]
pub struct Poster {
    /// The url of the shown or loading image.
    pub url: String,
    protocol: Option<StatefulProtocol>,
}

impl Poster {
    pub fn set(&mut self, picker: &Picker, image: &DynamicImage) {
        self.protocol = Some(picker.new_resize_protocol(image.clone()));
    }

    /// Draw the image into the top of the area, returns its height in rows.
    pub fn draw(&mut self, buf: &mut Buffer, area: Rect) -> u16 {
        let Some(protocol) = &mut self.protocol else { return 0 };
        if area.is_empty() {
            return 0;
        }
        let resize = || Resize::Scale(None);
        let size = protocol.size_for(resize(), Size::new(area.width, area.height));
        let area = Rect { width: size.width.min(area.width), height: size.height.min(area.height), ..area };
        StatefulImage::<StatefulProtocol>::new().resize(resize()).render(area, buf, protocol);
        area.height
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[test]
    fn urls() {
        let resolve = |url, page| resolve_url(url, page, "https://site.test/x").unwrap_or_default();
        assert_eq!(resolve("//cdn/a.jpg", "/p"), "https://cdn/a.jpg");
        assert_eq!(resolve("/a.jpg", "https://m.test/p/1"), "https://m.test/a.jpg");
        assert_eq!(resolve("a.jpg", "/p/1"), "https://site.test/p/a.jpg");
        assert_eq!(resolve("https://c/a.jpg", "_"), "https://c/a.jpg");
        assert_eq!(resolve("", "/p"), "");
        assert_eq!(resolve_url("/a.jpg", "_", ""), None);
    }

    #[test]
    fn sixel_is_found_in_the_answer() {
        assert!(has_sixel(b"\x1b[?62;1;4c") && has_sixel(b"q\x1b[?4c"));
        assert!(!has_sixel(b"\x1b[?62;14;22c") && !has_sixel(b"\x1b[?62;4") && !has_sixel(b""));
    }

    #[tokio::test]
    async fn images_are_cached_and_failures_wait() {
        let mut png = Vec::new();
        DynamicImage::new_rgb8(800, 100).write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let count = Arc::new(AtomicUsize::new(0));
        let requests = count.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                requests.fetch_add(1, Ordering::SeqCst);
                let mut head = [0; 2048];
                let n = socket.read(&mut head).await.unwrap();
                let body: &[u8] = if head[..n].starts_with(b"GET /a") { &png } else { b"<html>" };
                let answer = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                socket.write_all(&[answer.as_bytes(), body].concat()).await.unwrap();
            }
        });
        let (posters, client) = (Posters::default(), reqwest::Client::new());
        for _ in 0..2 {
            let image = posters.fetch(&client, &format!("{url}/a")).await.unwrap();
            assert_eq!((image.width(), image.height()), (400, 50));
            assert!(posters.fetch(&client, &format!("{url}/b")).await.is_none());
        }
        assert_eq!(count.load(Ordering::SeqCst), 2);
        posters.forget_failures();
        assert!(posters.fetch(&client, &format!("{url}/b")).await.is_none());
        assert_eq!(count.load(Ordering::SeqCst), 3);
    }
}
