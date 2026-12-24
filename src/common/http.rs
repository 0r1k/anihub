//! The http client of the sources: a mobile Chrome with retries.
//!
//! - lost connections and timeouts are tried again with a growing delay
//! - 500, 502, 503, 504 are tried again a few times (Retry-After is respected)
//! - a cloudflare or ddos-guard refusal is tried again, then reported as `HttpError::Ddos`
//! - an Anubis challenge page is passed by a User-Agent without "Mozilla" (its documented way for simple clients)

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use reqwest::header::{CONNECTION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER, SERVER, USER_AGENT};
use reqwest::{Method, StatusCode, Url};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::cookies::Cookie;

pub const MOBILE_USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 10.0; Nexus 5 Build/MRA58N) \
     AppleWebKit/537.36 (KHTML, like Gecko) Chrome/114.0.0.0 Mobile Safari/537.36";

const HEADERS: [(&str, &str); 7] = [
    // often required
    ("x-requested-with", "XMLHttpRequest"),
    ("sec-ch-ua", "\"Not.A/Brand\";v=\"8\", \"Chromium\";v=\"114\""),
    ("sec-ch-ua-mobile", "?1"),
    ("sec-ch-ua-platform", "\"Android\""),
    ("sec-fetch-dest", "document"),
    ("sec-fetch-mode", "navigate"),
    ("sec-fetch-site", "same-origin"),
];

const DDOS_SERVICES: [&str; 2] = ["cloudflare", "ddos-guard"];
/// <https://github.com/TecharoHQ/anubis>: both script ids are on its challenge page.
const ANUBIS_MARKERS: [&str; 2] = ["id=\"anubis_version\"", "id=\"anubis_challenge\""];
const ANUBIS_TTL: Duration = Duration::from_secs(3600);

const RETRYABLE: [u16; 4] = [500, 502, 503, 504];
const MAX_5XX_RETRIES: u32 = 3;
const MAX_RETRY_AFTER: f64 = 30.0;

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("{server}: {url} returns code {status} (the site is protected from bots)")]
    Ddos { server: String, url: String, status: u16 },
    #[error("{url} returns code {status}")]
    Status { url: String, status: u16 },
    #[error("{0}")]
    Request(String),
    #[error("{url}: unexpected answer: {error}")]
    Decode { url: String, error: String },
}

impl From<reqwest::Error> for HttpError {
    fn from(e: reqwest::Error) -> Self {
        Self::Request(describe(&e))
    }
}

/// A reqwest error with its cause: the message alone is "error sending request for url".
pub fn describe(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return format!("timed out{}", error.url().map(|u| format!(": {}", place(u))).unwrap_or_default());
    }
    let mut text = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(e) = source {
        let cause = e.to_string();
        if !text.contains(&cause) {
            text = format!("{text}: {cause}");
        }
        source = e.source();
    }
    text
}

/// An url without its query: it may carry tokens.
fn place(url: &Url) -> String {
    format!("{}{}", url.host_str().unwrap_or_default(), url.path())
}

/// Settings of a client.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HttpConfig {
    /// Seconds.
    pub timeout: f64,
    pub proxy: Option<String>,
    pub headers: Vec<(String, String)>,
    pub cookies: Vec<Cookie>,
}

#[derive(Clone, Copy)]
struct RetryPolicy {
    attempts: u32,
    delay: Duration,
    step: Duration,
}

#[derive(Clone)]
pub struct Http {
    client: reqwest::Client,
    user_agent: String,
    retry: RetryPolicy,
    /// Hosts with an Anubis challenge, by the time it was seen.
    anubis: Arc<Mutex<HashMap<String, Instant>>>,
}

impl Http {
    pub fn new(config: &HttpConfig) -> anyhow::Result<Self> {
        let mut headers = HeaderMap::new();
        for (name, value) in HEADERS {
            headers.insert(HeaderName::from_static(name), HeaderValue::from_static(value));
        }
        headers.insert(USER_AGENT, HeaderValue::from_static(MOBILE_USER_AGENT));
        for (name, value) in &config.headers {
            headers.insert(HeaderName::from_bytes(name.as_bytes())?, HeaderValue::from_str(value)?);
        }
        let user_agent = headers[USER_AGENT].to_str().unwrap_or_default().to_string();
        let jar = reqwest::cookie::Jar::default();
        for cookie in &config.cookies {
            if let Some((text, url)) = cookie.set_cookie() {
                jar.add_cookie_str(&text, &url);
            }
        }
        let timeout = Duration::from_secs_f64(config.timeout.clamp(1.0, 86400.0));
        let mut builder = reqwest::Client::builder()
            .default_headers(headers)
            .cookie_provider(Arc::new(jar))
            .connect_timeout(timeout)
            // between the received bytes, as a slow site is not a dead one
            .read_timeout(timeout)
            .redirect(reqwest::redirect::Policy::limited(20));
        if let Some(proxy) = &config.proxy {
            builder = builder.proxy(reqwest::Proxy::all(proxy)?);
        }
        Ok(Self {
            client: builder.build()?,
            user_agent,
            retry: RetryPolicy { attempts: 10, delay: Duration::from_millis(1200), step: Duration::from_millis(300) },
            anubis: Arc::default(),
        })
    }

    #[cfg(test)]
    pub fn for_tests() -> Self {
        let mut http = Self::new(&HttpConfig { timeout: 5.0, ..Default::default() }).unwrap();
        http.retry = RetryPolicy { attempts: 3, delay: Duration::from_millis(5), step: Duration::ZERO };
        http
    }

    /// The client itself: a request without retries (posters).
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    pub fn get(&self, url: impl AsRef<str>) -> Request<'_> {
        self.request(Method::GET, url.as_ref())
    }

    pub fn post(&self, url: impl AsRef<str>) -> Request<'_> {
        self.request(Method::POST, url.as_ref())
    }

    pub fn head(&self, url: impl AsRef<str>) -> Request<'_> {
        self.request(Method::HEAD, url.as_ref())
    }

    fn request(&self, method: Method, url: &str) -> Request<'_> {
        Request { http: self, builder: self.client.request(method, url), user_agent: None }
    }

    fn needs_anubis_bypass(&self, host: &str) -> bool {
        self.anubis.lock().unwrap().get(host).is_some_and(|seen| seen.elapsed() < ANUBIS_TTL)
    }
}

pub struct Request<'a> {
    http: &'a Http,
    builder: reqwest::RequestBuilder,
    user_agent: Option<String>,
}

impl Request<'_> {
    pub fn header(mut self, name: &str, value: &str) -> Self {
        if name.eq_ignore_ascii_case("user-agent") {
            self.user_agent = Some(value.into());
        }
        self.builder = self.builder.header(name, value);
        self
    }

    pub fn headers(mut self, headers: &[(&str, &str)]) -> Self {
        for (name, value) in headers {
            self = self.header(name, value);
        }
        self
    }

    pub fn query(mut self, params: &(impl Serialize + ?Sized)) -> Self {
        self.builder = self.builder.query(params);
        self
    }

    pub fn form(mut self, form: &(impl Serialize + ?Sized)) -> Self {
        self.builder = self.builder.form(form);
        self
    }

    /// Limit of the whole request (of one attempt).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.builder = self.builder.timeout(timeout);
        self
    }

    /// The answer with any status, read whole.
    pub async fn send(self) -> Result<Response, HttpError> {
        let request = self.builder.build()?;
        let retry = self.http.retry;
        let host = request.url().authority().to_string();
        let place = place(request.url());
        let user_agent = self.user_agent.unwrap_or_else(|| self.http.user_agent.clone());
        let mut bypass = self.http.needs_anubis_bypass(&host);
        let mut delay = retry.delay;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut current = request.try_clone().ok_or_else(|| HttpError::Request("cannot repeat".into()))?;
            if bypass && let Ok(value) = HeaderValue::from_str(&user_agent.replace("Mozilla", "")) {
                current.headers_mut().insert(USER_AGENT, value);
            }
            let error = match self.http.execute(current).await {
                Ok(response) => {
                    let status = response.status.as_u16();
                    if response.is_ddos_protection() {
                        HttpError::Ddos { server: response.header(SERVER.as_str()).into(), url: place.clone(), status }
                    } else if RETRYABLE.contains(&status) && attempt <= MAX_5XX_RETRIES && attempt < retry.attempts {
                        let wait = response.retry_after().map_or(delay, Duration::from_secs_f64);
                        log::warn!("[{attempt}] {place}: status {status}, retry in {:.1}s", wait.as_secs_f64());
                        tokio::time::sleep(wait).await;
                        delay += retry.step;
                        continue;
                    } else if !bypass && response.is_anubis_challenge() {
                        log::info!("Anubis challenge on {host}, applying the User-Agent bypass");
                        self.http.anubis.lock().unwrap().insert(host.clone(), Instant::now());
                        bypass = true;
                        continue;
                    } else {
                        return Ok(response);
                    }
                }
                Err(e) if e.is_builder() || e.is_redirect() => return Err(e.into()),
                Err(e) => e.into(),
            };
            if attempt >= retry.attempts {
                return Err(error);
            }
            log::warn!("[{attempt}] {error}, retry in {:.1}s", delay.as_secs_f64());
            tokio::time::sleep(delay).await;
            delay += retry.step;
        }
    }

    /// The answer, an error if the status is not a success.
    pub async fn ok(self) -> Result<Response, HttpError> {
        let response = self.send().await?;
        if response.status.is_success() {
            return Ok(response);
        }
        Err(HttpError::Status { status: response.status.as_u16(), url: place(&response.url) })
    }

    pub async fn text(self) -> Result<String, HttpError> {
        Ok(self.ok().await?.text())
    }

    pub async fn json<T: DeserializeOwned>(self) -> Result<T, HttpError> {
        self.ok().await?.json()
    }
}

impl Http {
    async fn execute(&self, request: reqwest::Request) -> reqwest::Result<Response> {
        let response = self.client.execute(request).await?;
        Ok(Response {
            status: response.status(),
            url: response.url().clone(),
            headers: response.headers().clone(),
            body: response.bytes().await?,
        })
    }
}

#[derive(Debug)]
pub struct Response {
    pub status: StatusCode,
    pub url: Url,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Response {
    pub fn header(&self, name: &str) -> &str {
        self.headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default()
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json<T: DeserializeOwned>(&self) -> Result<T, HttpError> {
        serde_json::from_slice(&self.body)
            .map_err(|e| HttpError::Decode { url: place(&self.url), error: e.to_string() })
    }

    fn is_ddos_protection(&self) -> bool {
        let server = self.header(SERVER.as_str()).to_lowercase();
        let closed = self.header(CONNECTION.as_str()).eq_ignore_ascii_case("close");
        DDOS_SERVICES.contains(&server.as_str()) && (closed || self.status == StatusCode::FORBIDDEN)
    }

    fn is_anubis_challenge(&self) -> bool {
        self.status == StatusCode::OK && self.header(CONTENT_TYPE.as_str()).to_lowercase().contains("html") && {
            let text = self.text();
            ANUBIS_MARKERS.iter().all(|m| text.contains(m))
        }
    }

    /// Seconds of the Retry-After header: a number or a date.
    fn retry_after(&self) -> Option<f64> {
        let value = self.header(RETRY_AFTER.as_str()).trim();
        let seconds = match value.parse::<f64>() {
            Ok(seconds) => seconds,
            Err(_) => {
                let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
                (date.with_timezone(&chrono::Utc) - chrono::Utc::now()).as_seconds_f64().max(0.0)
            }
        };
        (seconds >= 0.0).then(|| seconds.min(MAX_RETRY_AFTER))
    }
}

/// A tiny http server for the tests: answers every request with what the handler returns.
#[cfg(test)]
pub mod test_server {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// The handler gets the request head and the body, and returns the whole raw answer.
    pub async fn serve(handler: impl Fn(&str, &str) -> String + Send + Sync + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handler = std::sync::Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    let mut buffer = [0; 4096];
                    let (head, body) = loop {
                        let n = socket.read(&mut buffer).await.unwrap_or(0);
                        data.extend_from_slice(&buffer[..n]);
                        let text = String::from_utf8_lossy(&data).into_owned();
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let length = head
                                .lines()
                                .find_map(|l| {
                                    l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse())
                                })
                                .and_then(Result::ok)
                                .unwrap_or(0);
                            if body.len() >= length {
                                break (head.to_string(), body.to_string());
                            }
                        }
                        if n == 0 {
                            return;
                        }
                    };
                    let _ = socket.write_all(handler(&head, &body).as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        format!("http://{address}")
    }

    pub fn answer(status: &str, headers: &str, body: &str) -> String {
        format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n{headers}Connection: close\r\n\r\n{body}", body.len())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::test_server::{answer, serve};
    use super::*;

    #[tokio::test]
    async fn retries_server_errors() {
        let count = AtomicU32::new(0);
        let url = serve(move |_, _| match count.fetch_add(1, Ordering::SeqCst) {
            0 => answer("503 Busy", "Retry-After: 0\r\n", ""),
            _ => answer("200 OK", "", "fine"),
        })
        .await;
        assert_eq!(Http::for_tests().get(&url).text().await.unwrap(), "fine");
    }

    #[tokio::test]
    async fn reports_ddos_protection() {
        let url = serve(|_, _| answer("403 Forbidden", "Server: cloudflare\r\n", "")).await;
        let error = Http::for_tests().get(&url).send().await.unwrap_err();
        assert!(matches!(error, HttpError::Ddos { status: 403, .. }), "{error}");
    }

    #[tokio::test]
    async fn passes_anubis() {
        let url = serve(|head, _| {
            if head.contains("Mozilla") {
                let page = "<script id=\"anubis_version\"></script><script id=\"anubis_challenge\"></script>";
                answer("200 OK", "Content-Type: text/html\r\n", page)
            } else {
                answer("200 OK", "Content-Type: text/html\r\n", "page")
            }
        })
        .await;
        let http = Http::for_tests();
        assert_eq!(http.get(&url).text().await.unwrap(), "page");
        assert_eq!(http.get(&url).text().await.unwrap(), "page");
    }

    #[tokio::test]
    async fn sends_headers_and_cookies() {
        let url = serve(|head, _| answer("200 OK", "", head)).await;
        let config = HttpConfig {
            timeout: 5.0,
            headers: vec![("X-Test".into(), "1".into())],
            cookies: vec![Cookie {
                domain: "127.0.0.1".into(),
                path: "/".into(),
                name: "sid".into(),
                value: "abc".into(),
                ..Default::default()
            }],
            proxy: None,
        };
        let head = Http::new(&config).unwrap().get(&url).text().await.unwrap().to_lowercase();
        for part in ["x-test: 1", "cookie: sid=abc", "x-requested-with: xmlhttprequest", "nexus 5"] {
            assert!(head.contains(part), "{part}: {head}");
        }
    }
}
