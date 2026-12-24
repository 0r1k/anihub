//! MyAnimeList API v2 client: OAuth2 (PKCE) login, user anime list management.
//!
//! Docs: <https://myanimelist.net/apiconfig/references/api/v2>
//! The user registers an own API client (App Type "other") at <https://myanimelist.net/apiconfig> with the
//! redirect URL `REDIRECT_URI` and puts its Client ID into the settings.

use std::sync::Mutex;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::Method;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use url::Url;
use url::form_urlencoded;

use super::config::config_dir;
use super::http::describe;
use super::storage::{self, PRETTY, WriteOptions};
use super::utils::{cut, now};

const AUTH_URL: &str = "https://myanimelist.net/v1/oauth2/authorize";
const TOKEN_URL: &str = "https://myanimelist.net/v1/oauth2/token";
const API_URL: &str = "https://api.myanimelist.net/v2";
/// Public pages of the site: profiles and friends (the API has no other users but their lists).
const SITE_URL: &str = "https://myanimelist.net";
const REDIRECT_PORT: u16 = 8765;
pub const REDIRECT_URI: &str = "http://localhost:8765/callback";
const CALLBACK_PATH: &str = "/callback";
pub const APICONFIG_URL: &str = "https://myanimelist.net/apiconfig";

/// User list statuses in the MAL site order, with their names.
pub const STATUSES: [(&str, &str); 5] = [
    ("watching", "Watching"),
    ("completed", "Completed"),
    ("on_hold", "On-Hold"),
    ("dropped", "Dropped"),
    ("plan_to_watch", "Plan to Watch"),
];
/// Names of the scores from 1 to 10.
pub const SCORE_LABELS: [&str; 10] =
    ["Appalling", "Horrible", "Very Bad", "Bad", "Average", "Fine", "Good", "Very Good", "Great", "Masterpiece"];
pub const ANIME_FIELDS: &str =
    "alternative_titles,main_picture,num_episodes,media_type,start_season,status,my_list_status";
/// MAL rejects search queries shorter than that.
pub const MIN_QUERY_LENGTH: usize = 3;
const SEARCH_LIMIT: &str = "10";
const PAGE_SIZE: usize = 1000;
/// Refresh the access token a bit before it expires.
const EXPIRY_MARGIN: f64 = 300.0;
/// OAuth errors (RFC 6749 5.2) after which the token will never work again: log in anew. MAL answers a dead
/// refresh token with 401 or 400 invalid_request. Anything else (429, 5xx, a proxy page, a timeout) is MAL or the
/// network failing for a while.
const REFUSED: [&str; 4] = ["invalid_grant", "invalid_client", "unauthorized_client", "invalid_request"];
/// After a failed refresh the next try waits: MAL is struggling, or rate limiting.
const REFRESH_RETRY_DELAY: f64 = 60.0;
/// MAL answers too frequent requests with 429, or with 307 to an HTML page.
const RATE_LIMITED: [u16; 2] = [307, 429];

#[derive(Clone, Debug, thiserror::Error, PartialEq)]
pub enum MalError {
    #[error("{0}")]
    Other(String),
    /// Not logged in or the refresh token is revoked/expired: the user should log in again.
    #[error("{0}")]
    Auth(String),
    /// MAL refuses too frequent requests.
    #[error("MyAnimeList limits requests ({0}), try again in a few minutes")]
    RateLimited(u16),
    #[error("MyAnimeList error {0}: {1}")]
    Status(u16, String),
    /// The redirect is not of this login attempt (no or another `state`): a tab of an earlier attempt.
    #[error("state mismatch: the address is from another login attempt")]
    ForeignRedirect,
}

fn other(message: impl Into<String>) -> MalError {
    MalError::Other(message.into())
}

fn unavailable(error: &reqwest::Error) -> MalError {
    other(format!("MyAnimeList is unavailable: {}", describe(error)))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListStatus {
    pub status: String,
    pub score: i64,
    pub num_episodes_watched: i64,
    pub is_rewatching: bool,
}

impl ListStatus {
    pub fn from_json(data: &Value) -> Option<Self> {
        let data = data.as_object().filter(|d| !d.is_empty())?;
        let number = |key: &str| data.get(key).and_then(Value::as_i64).unwrap_or(0);
        Some(Self {
            status: data.get("status").and_then(Value::as_str).unwrap_or_default().into(),
            score: number("score"),
            num_episodes_watched: number("num_episodes_watched"),
            is_rewatching: data.get("is_rewatching") == Some(&Value::Bool(true)),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MalAnime {
    pub id: i64,
    pub title: String,
    /// English, japanese and synonyms.
    pub alt_titles: Vec<String>,
    /// 0 if unknown (an ongoing without an announced episodes count).
    pub num_episodes: i64,
    pub media_type: String,
    pub year: Option<i64>,
    /// finished_airing, currently_airing, not_yet_aired
    pub airing_status: String,
    /// Poster url.
    pub picture: String,
    /// The entry in the list that was asked for: own or another user's.
    pub list_status: Option<ListStatus>,
    /// The entry in the own list, whatever list was asked for.
    pub my_list_status: Option<ListStatus>,
    /// When the title was added to the MAL database (ISO 8601), only if asked for.
    pub created_at: String,
}

impl MalAnime {
    pub fn all_titles(&self) -> Vec<String> {
        std::iter::once(&self.title).chain(&self.alt_titles).cloned().collect()
    }

    pub fn finished(&self) -> bool {
        self.airing_status == "finished_airing"
    }

    pub fn from_json(node: &Value, list_status: Option<&Value>) -> Option<Self> {
        let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let alt = &node["alternative_titles"];
        let synonyms = alt["synonyms"].as_array().into_iter().flatten();
        let alt_titles = [&alt["en"], &alt["ja"]].into_iter().chain(synonyms).map(text).filter(|t| !t.is_empty());
        let picture = &node["main_picture"];
        let pictures = [&picture["large"], &picture["medium"]].into_iter().map(text);
        let my_list_status = ListStatus::from_json(&node["my_list_status"]);
        Some(Self {
            id: node["id"].as_i64()?,
            title: text(&node["title"]),
            alt_titles: alt_titles.collect(),
            num_episodes: node["num_episodes"].as_i64().unwrap_or(0),
            media_type: text(&node["media_type"]),
            year: node["start_season"]["year"].as_i64(),
            airing_status: text(&node["status"]),
            picture: pictures.into_iter().find(|p| !p.is_empty()).unwrap_or_default(),
            list_status: list_status.and_then(ListStatus::from_json).or_else(|| my_list_status.clone()),
            my_list_status,
            created_at: text(&node["created_at"]),
        })
    }
}

/// Fields of the list entry to change: only the given ones are sent.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListUpdate {
    pub status: Option<String>,
    pub score: Option<i64>,
    pub num_watched_episodes: Option<i64>,
    pub is_rewatching: Option<bool>,
}

impl ListUpdate {
    pub fn status(status: &str) -> Self {
        Self { status: Some(status.into()), ..Default::default() }
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn form(&self) -> Vec<(&'static str, String)> {
        let mut form = Vec::new();
        form.extend(self.status.clone().map(|s| ("status", s)));
        form.extend(self.score.map(|s| ("score", s.clamp(0, 10).to_string())));
        form.extend(self.num_watched_episodes.map(|n| ("num_watched_episodes", n.max(0).to_string())));
        form.extend(self.is_rewatching.map(|r| ("is_rewatching", r.to_string())));
        form
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Token {
    access_token: String,
    refresh_token: String,
    expires_at: f64,
    username: String,
}

fn token_path() -> std::path::PathBuf {
    config_dir().join("mal_token.json")
}

impl Token {
    /// The saved token. A file that is not JSON is moved aside (see storage).
    fn load() -> Option<Self> {
        let data: Map<String, Value> = storage::read_json(&token_path())?;
        if data.is_empty() {
            return None;
        }
        let text = |key: &str| data.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        let refresh_token = text("refresh_token");
        if refresh_token.is_empty() {
            log::warn!("no refresh token in {}, log in to MyAnimeList again", token_path().display());
            // not a login: kept aside and shown to the user like a broken file, the next login writes a new one
            storage::set_aside(&token_path());
            return None;
        }
        // the refresh token is the login: the rest, if broken, is got anew by a refresh at the first request
        let access_token = text("access_token");
        let expires_at = data.get("expires_at").and_then(Value::as_f64);
        let (access_token, expires_at) = match expires_at {
            Some(expires_at) if !access_token.is_empty() => (access_token, expires_at),
            _ => (String::new(), 0.0),
        };
        Some(Self { access_token, refresh_token, expires_at, username: text("username") })
    }

    /// On an error the token stays in memory, the next start asks to log in again.
    fn save(&self) -> std::io::Result<()> {
        let data = json!({
            "access_token": self.access_token,
            "refresh_token": self.refresh_token,
            "expires_at": self.expires_at,
            "username": self.username,
        });
        // the token gives write access to the user list: readable by the owner only
        storage::write_json(&token_path(), &data, WriteOptions { private: true, ..PRETTY })
    }

    /// The token from the answer of the token endpoint. `refresh_token`: the current one, kept if MAL sends none.
    fn from_response(data: &Value, username: &str, refresh_token: &str) -> Result<Self, MalError> {
        let text = |key: &str| data[key].as_str().filter(|t| !t.is_empty());
        let refresh = text("refresh_token").unwrap_or(refresh_token);
        match text("access_token") {
            Some(access) if !refresh.is_empty() => Ok(Self {
                access_token: access.into(),
                refresh_token: refresh.into(),
                expires_at: now() + data["expires_in"].as_f64().unwrap_or(0.0),
                username: username.into(),
            }),
            _ => Err(other("MyAnimeList answered without a token, try again later")),
        }
    }
}

// --- OAuth -------------------------------------------------------------------

/// One login attempt. MAL supports only the `plain` PKCE method: challenge == verifier.
#[derive(Clone, Debug)]
pub struct AuthRequest {
    client_id: String,
    verifier: String,
    state: String,
}

fn random_text(bytes: usize) -> String {
    let data: Vec<u8> = (0..bytes).map(|_| rand::random()).collect();
    URL_SAFE_NO_PAD.encode(data)
}

impl AuthRequest {
    fn new(client_id: &str) -> Self {
        Self { client_id: client_id.into(), verifier: random_text(96), state: random_text(16) }
    }

    pub fn url(&self) -> String {
        let params = [
            ("response_type", "code"),
            ("client_id", &self.client_id),
            ("state", &self.state),
            ("redirect_uri", REDIRECT_URI),
            ("code_challenge", &self.verifier),
            ("code_challenge_method", "plain"),
        ];
        Url::parse_with_params(AUTH_URL, params).unwrap().into()
    }

    /// The authorization code from the pasted address of the redirect page, or the pasted code itself.
    pub fn parse_redirect(&self, value: &str) -> Result<String, MalError> {
        let value = value.trim();
        if value.is_empty() {
            return Err(other("empty authorization code"));
        }
        // a code is letters and digits: anything like an address must be the redirect of this attempt
        if !value.contains(['/', '?', '&', '=', ':']) {
            return Ok(value.into());
        }
        let query = value.split_once('?').map_or(value, |(_, q)| q);
        let query = query.split('#').next().unwrap_or(query);
        if !form_urlencoded::parse(query.as_bytes()).any(|(k, _)| k == "code" || k == "error") {
            return Err(other("no authorization code in the address"));
        }
        self.parse_callback(query, false)
    }

    /// The authorization code from the query of the redirect. Strict: only the redirect of this attempt.
    ///
    /// `accept_stateless_error`: an `error` without any `state` is reported as the failure of this attempt (MAL's
    /// denial redirect may carry no state; it only reports a failure, so it is safe).
    fn parse_callback(&self, query: &str, accept_stateless_error: bool) -> Result<String, MalError> {
        let params: Vec<(String, String)> = form_urlencoded::parse(query.as_bytes()).into_owned().collect();
        let all = |name: &str| -> Vec<&str> {
            params.iter().filter(|(k, v)| k == name && !v.is_empty()).map(|(_, v)| v.as_str()).collect()
        };
        let (state, error, code) = (all("state"), all("error"), all("code"));
        let denied = |error: &str| Err(other(format!("authorization denied: {error}")));
        if let [error, ..] = error[..]
            && accept_stateless_error
            && state.is_empty()
        {
            return denied(error);
        }
        if state != [self.state.as_str()] {
            return Err(MalError::ForeignRedirect);
        }
        match (&error[..], &code[..]) {
            ([error, ..], _) => denied(error),
            (_, [code]) => Ok((*code).into()),
            _ => Err(other("no authorization code in the address")),
        }
    }
}

/// Run a one-shot http server on `REDIRECT_URI` and return the authorization code.
///
/// Only the redirect of this login attempt ends the wait: other requests (the favicon, a tab of an earlier attempt)
/// are answered and ignored. An io error: the port is busy (then the user can paste the redirect url manually).
pub async fn wait_for_redirect(auth: &AuthRequest) -> std::io::Result<Result<String, MalError>> {
    let listener = TcpListener::bind(("127.0.0.1", REDIRECT_PORT)).await?;
    // browsers may try the IPv6 localhost first
    let listener_v6 = TcpListener::bind(("::1", REDIRECT_PORT)).await.ok();
    Ok(accept_redirect(auth, listener, listener_v6).await)
}

async fn accept_redirect(auth: &AuthRequest, v4: TcpListener, v6: Option<TcpListener>) -> Result<String, MalError> {
    let (sender, mut results) = tokio::sync::mpsc::channel(1);
    // browsers keep spare connections open: each is served apart, and all are dropped with the set
    let mut connections = tokio::task::JoinSet::new();
    loop {
        let accept_v6 = async {
            match &v6 {
                Some(listener) => listener.accept().await,
                None => std::future::pending().await,
            }
        };
        let accepted = tokio::select! {
            // its page is sent already, see `answer_redirect`
            result = results.recv() => return result.unwrap_or_else(|| Err(other("the login server has stopped"))),
            accepted = v4.accept() => accepted,
            accepted = accept_v6 => accepted,
        };
        let Ok((socket, _)) = accepted else { continue };
        let (auth, sender) = (auth.clone(), sender.clone());
        connections.spawn(async move {
            let answered = tokio::time::timeout(Duration::from_secs(10), answer_redirect(&auth, socket)).await;
            if let Ok(Ok(Some(result))) = answered {
                let _ = sender.send(result).await;
            }
        });
    }
}

/// Answer the browser. The result if the request ends the login attempt.
async fn answer_redirect(auth: &AuthRequest, socket: TcpStream) -> std::io::Result<Option<Result<String, MalError>>> {
    let mut stream = BufReader::new(socket.take(64 * 1024));
    let mut request = String::new();
    stream.read_line(&mut request).await?;
    // drain the headers
    let mut line = String::new();
    while stream.read_line(&mut line).await? > 0 && !line.trim().is_empty() {
        line.clear();
    }
    let mut socket = stream.into_inner().into_inner();
    let address = request.split_whitespace().nth(1).unwrap_or_default();
    let (path, query) = address.split_once('?').unwrap_or((address, ""));
    if path != CALLBACK_PATH {
        socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
        return Ok(None);
    }
    let result = auth.parse_callback(query, true);
    let (status, message) = match &result {
        Ok(_) => ("200 OK", "Logged in to MyAnimeList".to_string()),
        Err(e) => ("400 Bad Request", format!("Login failed: {e}")),
    };
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>anihub</title>\
         <body style='font-family:sans-serif;text-align:center;margin-top:20vh'><h2>{}</h2>\
         <p>You can close this tab and return to the terminal.</p>",
        html_escape::encode_text(&message)
    );
    let answer = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    // the browser may be gone: the login goes on
    let _ = socket.write_all(answer.as_bytes()).await;
    let _ = socket.shutdown().await;
    Ok((result != Err(MalError::ForeignRedirect)).then_some(result))
}

// --- client ------------------------------------------------------------------

struct Account {
    client_id: String,
    token: Option<Token>,
    /// Time of the last failed refresh (MAL failing, not a refusal).
    refresh_failed_at: f64,
}

pub struct MalClient {
    account: Mutex<Account>,
    /// Redirects are not followed: a 307 is a refusal of the API.
    api: reqwest::Client,
    /// Pages and pictures.
    web: reqwest::Client,
    refresh_lock: tokio::sync::Mutex<()>,
    api_url: String,
    token_url: String,
}

fn not_logged_in() -> MalError {
    MalError::Auth("not logged in to MyAnimeList".into())
}

impl MalClient {
    pub fn new(client_id: &str, proxy: Option<&str>, timeout: f64) -> anyhow::Result<Self> {
        let client = |redirect| -> anyhow::Result<reqwest::Client> {
            let timeout = Duration::from_secs_f64(timeout.clamp(1.0, 86400.0));
            let builder = reqwest::Client::builder().connect_timeout(timeout).read_timeout(timeout);
            let mut builder = builder.redirect(redirect);
            if let Some(proxy) = proxy {
                builder = builder.proxy(reqwest::Proxy::all(proxy)?);
            }
            Ok(builder.build()?)
        };
        Ok(Self {
            account: Mutex::new(Account { client_id: client_id.into(), token: Token::load(), refresh_failed_at: 0.0 }),
            api: client(reqwest::redirect::Policy::none())?,
            web: client(reqwest::redirect::Policy::limited(10))?,
            refresh_lock: tokio::sync::Mutex::default(),
            api_url: API_URL.into(),
            token_url: TOKEN_URL.into(),
        })
    }

    /// The http client for pictures.
    pub fn web(&self) -> &reqwest::Client {
        &self.web
    }

    pub fn client_id(&self) -> String {
        self.account.lock().unwrap().client_id.clone()
    }

    pub fn set_client_id(&self, client_id: &str) {
        self.account.lock().unwrap().client_id = client_id.into();
    }

    pub fn logged_in(&self) -> bool {
        let account = self.account.lock().unwrap();
        !account.client_id.is_empty() && account.token.is_some()
    }

    pub fn username(&self) -> String {
        self.account.lock().unwrap().token.as_ref().map(|t| t.username.clone()).unwrap_or_default()
    }

    fn token(&self) -> Option<Token> {
        self.account.lock().unwrap().token.clone()
    }

    fn set_token(&self, token: Option<Token>) {
        self.account.lock().unwrap().token = token;
    }

    // --- auth ----------------------------------------------------------------

    pub fn new_auth_request(&self) -> AuthRequest {
        AuthRequest::new(&self.client_id())
    }

    /// Exchange the authorization code for tokens. Returns the user name, and the error if the token could not be
    /// saved: logged in until anihub exits.
    pub async fn login(&self, auth: &AuthRequest, code: &str) -> Result<(String, Option<std::io::Error>), MalError> {
        let form = [
            ("client_id", auth.client_id.as_str()),
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", &auth.verifier),
        ];
        let data = self.token_request(&form).await?;
        self.set_token(Some(Token::from_response(&data, "", "")?));
        let me = self.request(Method::GET, "/users/@me", &[], None).await;
        let token = {
            let mut account = self.account.lock().unwrap();
            let token = account.token.as_mut().ok_or_else(not_logged_in)?;
            if let Ok(me) = &me {
                token.username = me["name"].as_str().unwrap_or_default().into();
            }
            token.clone()
        };
        let saved = token.save();
        me?;
        Ok((token.username, saved.err()))
    }

    pub fn logout(&self) {
        self.set_token(None);
        if let Err(e) = std::fs::remove_file(token_path())
            && e.kind() != std::io::ErrorKind::NotFound
        {
            // logged out until anihub exits: the next start reads the token again
            log::warn!("cannot delete {}: {e}", token_path().display());
        }
    }

    /// POST to the token endpoint. `MalError::Auth` only if MAL refused the grant: logging in again is the way.
    async fn token_request(&self, form: &[(&str, &str)]) -> Result<Value, MalError> {
        let response = self.api.post(&self.token_url).form(form).send().await.map_err(|e| unavailable(&e))?;
        let status = response.status();
        let text = response.text().await.map_err(|e| unavailable(&e))?;
        let data: Option<Value> = serde_json::from_str(&text).ok().filter(Value::is_object);
        if status.is_success()
            && let Some(data) = data
        {
            return Ok(data);
        }
        // the form is not logged: it has the refresh token or the authorization code
        log::warn!("MyAnimeList token request failed: {status} {}", cut(&text, 500));
        let field = |key: &str| data.as_ref().and_then(|d| d[key].as_str()).filter(|t| !t.is_empty());
        let error = field("error").unwrap_or_default();
        let detail = field("hint").or(field("message")).or(field("error")).unwrap_or_default();
        let code = status.as_u16();
        if RATE_LIMITED.contains(&code) {
            return Err(MalError::RateLimited(code));
        }
        let message = format!("MyAnimeList auth error {code}{}{detail}", if detail.is_empty() { "" } else { ": " });
        // 401 at the token endpoint is always a refusal; 400 only with an OAuth error saying so
        if code == 401 || (code == 400 && REFUSED.contains(&error)) {
            return Err(MalError::Auth(message));
        }
        Err(other(if status.is_server_error() {
            format!("MyAnimeList is unavailable ({code}), try again later")
        } else if status.is_success() {
            "MyAnimeList answered not JSON, try again later".into()
        } else {
            message
        }))
    }

    /// A new access token. Only a refused refresh token logs out: MAL or the network failing keep the login.
    async fn refresh(&self, stale: &Token) -> Result<(), MalError> {
        let _guard = self.refresh_lock.lock().await;
        // another request has already refreshed it, or another anihub instance: MAL revoked the token then
        if self.token().as_ref() != Some(stale) || self.take_saved(stale) {
            return Ok(());
        }
        let client_id = self.client_id();
        let form = [
            ("client_id", client_id.as_str()),
            ("grant_type", "refresh_token"),
            ("refresh_token", &stale.refresh_token),
        ];
        let token = match self.token_request(&form).await {
            Ok(data) => Token::from_response(&data, &stale.username, &stale.refresh_token)?,
            Err(e @ MalError::Auth(_)) => {
                // refused because another instance has refreshed it meanwhile
                if self.take_saved(stale) {
                    return Ok(());
                }
                self.set_token(None);
                // the file may hold a token another instance has saved just now: not ours to delete
                if Token::load().is_none_or(|saved| saved.refresh_token == stale.refresh_token) {
                    self.logout();
                }
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        if let Err(e) = token.save() {
            // the new token works until anihub exits, the saved one is revoked: the next start asks to log in
            log::warn!("cannot save {}: {e}", token_path().display());
        }
        self.set_token(Some(token));
        Ok(())
    }

    /// Use the saved token if it is newer than `stale`: refreshed or logged in anew by another instance.
    fn take_saved(&self, stale: &Token) -> bool {
        match Token::load() {
            // not newer: the saved one is older if saving `stale` has failed
            Some(saved) if saved.refresh_token != stale.refresh_token && saved.expires_at > stale.expires_at => {
                self.set_token(Some(saved));
                true
            }
            _ => false,
        }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        params: &[(&str, &str)],
        form: Option<&[(&str, String)]>,
    ) -> Result<Value, MalError> {
        if !self.logged_in() {
            return Err(not_logged_in());
        }
        let token = self.token().ok_or_else(not_logged_in)?;
        // no new attempt right after a failed one while the access token still works
        let failed_at = self.account.lock().unwrap().refresh_failed_at;
        let backing_off = token.expires_at > now() && now() - failed_at < REFRESH_RETRY_DELAY;
        if token.expires_at - EXPIRY_MARGIN < now() && !backing_off {
            match self.refresh(&token).await {
                Ok(()) => {}
                Err(e @ MalError::Auth(_)) => return Err(e),
                Err(e) => {
                    self.account.lock().unwrap().refresh_failed_at = now();
                    // MAL or the network fails for a while: the token still works until it expires
                    if self.token().is_none_or(|t| t.expires_at <= now()) {
                        return Err(e);
                    }
                    log::warn!("MyAnimeList token refresh failed, the current one works for now: {e}");
                }
            }
        }
        let mut refreshed = false;
        loop {
            let token = self.token().ok_or_else(not_logged_in)?;
            let mut request = self.api.request(method.clone(), format!("{}{path}", self.api_url)).query(params);
            request = request.bearer_auth(&token.access_token);
            if let Some(form) = form {
                request = request.form(form);
            }
            let response = request.send().await.map_err(|e| unavailable(&e))?;
            let status = response.status().as_u16();
            if status == 401 && !refreshed {
                refreshed = true;
                self.refresh(&token).await?;
                continue;
            }
            let text = response.text().await.map_err(|e| unavailable(&e))?;
            return match status {
                // MAL has just refreshed the token and still refuses it: its failure, the login is kept
                401 => Err(other("MyAnimeList refused the request (401), try again later")),
                _ if RATE_LIMITED.contains(&status) => Err(MalError::RateLimited(status)),
                400.. => Err(MalError::Status(status, cut(&text, 200).into())),
                _ if text.is_empty() => Ok(json!({})),
                _ => {
                    serde_json::from_str(&text).map_err(|_| other(format!("MyAnimeList answered not JSON ({status})")))
                }
            };
        }
    }

    async fn get(&self, path: &str, params: &[(&str, &str)]) -> Result<Value, MalError> {
        self.request(Method::GET, path, params, None).await
    }

    // --- anime ---------------------------------------------------------------

    pub async fn search(&self, query: &str) -> Result<Vec<MalAnime>, MalError> {
        let query = cut(query.trim(), 64);
        if query.chars().count() < MIN_QUERY_LENGTH {
            return Ok(Vec::new());
        }
        let params = [("q", query), ("limit", SEARCH_LIMIT), ("fields", ANIME_FIELDS), ("nsfw", "true")];
        let data = self.get("/anime", &params).await?;
        let found = data["data"].as_array().into_iter().flatten();
        Ok(found.filter_map(|i| MalAnime::from_json(&i["node"], None)).collect())
    }

    pub async fn anime(&self, id: i64) -> Result<MalAnime, MalError> {
        let data = self.anime_json(id, ANIME_FIELDS).await?;
        MalAnime::from_json(&data, None).ok_or_else(|| other("MyAnimeList answered without the title"))
    }

    pub async fn anime_json(&self, id: i64, fields: &str) -> Result<Value, MalError> {
        self.get(&format!("/anime/{id}"), &[("fields", fields)]).await
    }

    /// Related titles (sequels, prequels, side stories…): (MAL id, relation type).
    pub async fn related(&self, id: i64) -> Result<Vec<(i64, String)>, MalError> {
        let data = self.anime_json(id, "related_anime").await?;
        let related = data["related_anime"].as_array().into_iter().flatten();
        let related = related.filter_map(|r| {
            Some((r["node"]["id"].as_i64()?, r["relation_type"].as_str().unwrap_or_default().to_string()))
        });
        Ok(related.collect())
    }

    /// A public page of the site (profiles, friends): the API has nothing about other users.
    pub async fn page(&self, path: &str) -> Result<String, MalError> {
        let request = self.web.get(format!("{SITE_URL}{path}")).header("User-Agent", "Mozilla/5.0");
        let response = request.send().await.map_err(|e| unavailable(&e))?;
        match response.status().as_u16() {
            404 => Err(other("MyAnimeList: no such user")),
            status @ 400.. => Err(other(format!("MyAnimeList error {status}"))),
            _ => response.text().await.map_err(|e| unavailable(&e)),
        }
    }

    /// Add the anime to the list or update its entry.
    pub async fn update(&self, id: i64, update: &ListUpdate) -> Result<ListStatus, MalError> {
        let path = format!("/anime/{id}/my_list_status");
        let data = self.request(Method::PATCH, &path, &[], Some(&update.form())).await?;
        ListStatus::from_json(&data)
            .ok_or_else(|| other("MyAnimeList answered without the list status, try again later"))
    }

    pub async fn delete(&self, id: i64) -> Result<(), MalError> {
        match self.request(Method::DELETE, &format!("/anime/{id}/my_list_status"), &[], None).await {
            // 404: already not in the list
            Ok(_) | Err(MalError::Status(404, _)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// The anime list of the user ("@me": own) or its part with the given status, recently updated first.
    ///
    /// Another user's entries are in `list_status`, own ones in `my_list_status`.
    pub async fn user_list(&self, user: &str, status: Option<&str>) -> Result<Vec<MalAnime>, MalError> {
        // "@me" must stay as is: MAL redirects "%40me" to an HTML page
        let user = if user == "@me" { user.to_string() } else { quote(user) };
        let path = format!("/users/{user}/animelist");
        let fields = format!("list_status,{ANIME_FIELDS}");
        let limit = PAGE_SIZE.to_string();
        let mut result = Vec::new();
        for page in 0.. {
            let offset = (page * PAGE_SIZE).to_string();
            let mut params = vec![
                ("fields", fields.as_str()),
                ("sort", "list_updated_at"),
                ("limit", &limit),
                ("offset", &offset),
                ("nsfw", "true"),
            ];
            params.extend(status.map(|s| ("status", s)));
            let data = self.get(&path, &params).await?;
            let items = data["data"].as_array().map(Vec::as_slice).unwrap_or_default();
            result.extend(items.iter().filter_map(|i| MalAnime::from_json(&i["node"], Some(&i["list_status"]))));
            if items.is_empty() || data["paging"]["next"].as_str().is_none_or(str::is_empty) {
                break;
            }
        }
        Ok(result)
    }
}

/// A user name as a part of an url path.
pub fn quote(name: &str) -> String {
    form_urlencoded::byte_serialize(name.as_bytes()).collect::<String>().replace('+', "%20")
}

#[cfg(test)]
pub mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::super::http::test_server::{answer, serve};
    use super::*;

    fn token(refresh_token: &str, expires_in: f64) -> Token {
        Token {
            access_token: "access".into(),
            refresh_token: refresh_token.into(),
            expires_at: now() + expires_in,
            username: "me".into(),
        }
    }

    /// A client of a fake MyAnimeList, logged in.
    pub fn client(url: &str) -> MalClient {
        logged_in(url, 3600.0)
    }

    fn logged_in(url: &str, expires_in: f64) -> MalClient {
        token("old", expires_in).save().unwrap();
        let mut client = MalClient::new("id", None, 5.0).unwrap();
        client.api_url = url.into();
        client.token_url = format!("{url}/token");
        client
    }

    fn auth() -> AuthRequest {
        AuthRequest { client_id: "id".into(), verifier: "v".into(), state: "S".into() }
    }

    #[test]
    fn redirects() {
        let auth = auth();
        assert_eq!(auth.parse_redirect(" abc123 ").unwrap(), "abc123");
        assert_eq!(auth.parse_redirect("http://localhost:8765/callback?code=abc&state=S").unwrap(), "abc");
        assert_eq!(auth.parse_redirect("http://localhost/callback?code=abc&state=X"), Err(MalError::ForeignRedirect));
        for bad in ["", "http://localhost/callback", "?state=S&error=denied", "?state=S&code=1&code=2"] {
            assert!(auth.parse_redirect(bad).is_err(), "{bad}");
        }
        // without a state only a failure of the local server is accepted
        assert_eq!(auth.parse_callback("error=denied", false), Err(MalError::ForeignRedirect));
        assert_eq!(auth.parse_callback("error=denied", true), Err(other("authorization denied: denied")));
        let long = AuthRequest::new("id");
        assert_eq!(long.verifier.len(), 128);
        assert!(long.url().contains(&format!("code_challenge={}", long.verifier)));
    }

    #[tokio::test]
    async fn redirect_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let login = tokio::spawn(async move { accept_redirect(&auth(), listener, None).await });
        let _spare = TcpStream::connect(url.trim_start_matches("http://")).await.unwrap();
        assert_eq!(reqwest::get(format!("{url}/favicon.ico")).await.unwrap().status(), 404);
        assert_eq!(reqwest::get(format!("{url}/callback?code=1&state=X")).await.unwrap().status(), 400);
        let page = reqwest::get(format!("{url}/callback?code=abc&state=S")).await.unwrap().text().await.unwrap();
        assert!(page.contains("Logged in"));
        assert_eq!(login.await.unwrap().unwrap(), "abc");
    }

    #[tokio::test]
    async fn expired_token_is_refreshed() {
        let refreshes = Arc::new(AtomicU32::new(0));
        let count = refreshes.clone();
        let url = serve(move |head, body| {
            if head.starts_with("POST /token") {
                assert!(body.contains("refresh_token=old"));
                count.fetch_add(1, Ordering::SeqCst);
                return answer("200 OK", "", r#"{"access_token": "new", "refresh_token": "next", "expires_in": 3600}"#);
            }
            assert!(head.to_lowercase().contains("authorization: bearer new"));
            answer("200 OK", "", r#"{"id": 1, "title": "A"}"#)
        })
        .await;
        let client = logged_in(&url, -1.0);
        let (a, b) = tokio::join!(client.anime(1), client.anime(1));
        assert_eq!((a.unwrap().title, b.unwrap().id), ("A".into(), 1));
        assert_eq!(refreshes.load(Ordering::SeqCst), 1);
        assert_eq!(Token::load().unwrap().refresh_token, "next");
        assert_eq!(client.username(), "me");
    }

    #[tokio::test]
    async fn refused_token_logs_out_and_a_failure_does_not() {
        let url = serve(|_, _| answer("400 Bad Request", "", r#"{"error": "invalid_grant"}"#)).await;
        let client = logged_in(&url, -1.0);
        assert!(matches!(client.anime(1).await, Err(MalError::Auth(_))));
        assert!(!client.logged_in());
        assert!(Token::load().is_none());

        let url = serve(|_, _| answer("503 Busy", "", "")).await;
        let client = logged_in(&url, -1.0);
        assert!(matches!(client.anime(1).await, Err(MalError::Other(_))));
        assert!(client.logged_in());
    }

    #[tokio::test]
    async fn rate_limit_and_errors() {
        let url = serve(|head, _| match head.split(' ').nth(1).unwrap() {
            p if p.starts_with("/anime/1") => answer("307 Temporary Redirect", "Location: /html\r\n", ""),
            _ => answer("404 Not Found", "", "{}"),
        })
        .await;
        let client = client(&url);
        assert_eq!(client.anime(1).await, Err(MalError::RateLimited(307)));
        assert!(matches!(client.anime(2).await, Err(MalError::Status(404, _))));
        client.delete(2).await.unwrap();
    }

    #[tokio::test]
    async fn list_pages_and_updates() {
        let url = serve(|head, body| {
            if head.starts_with("PATCH") {
                assert_eq!(body, "status=watching&num_watched_episodes=3");
                return answer("200 OK", "", r#"{"status": "watching", "num_episodes_watched": 3}"#);
            }
            assert!(head.contains("/users/@me/animelist?"), "{head}");
            let (id, next) = if head.contains("offset=0&") { (1, "x") } else { (2, "") };
            let item = json!({"node": {"id": id, "title": "T", "my_list_status": {"score": 5}},
                "list_status": {"status": "dropped"}});
            answer("200 OK", "", &json!({"data": [item], "paging": {"next": next}}).to_string())
        })
        .await;
        let client = client(&url);
        let list = client.user_list("@me", Some("dropped")).await.unwrap();
        assert_eq!(list.iter().map(|a| a.id).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(list[0].list_status.as_ref().unwrap().status, "dropped");
        assert_eq!(list[0].my_list_status.as_ref().unwrap().score, 5);
        let update = ListUpdate { num_watched_episodes: Some(3), ..ListUpdate::status("watching") };
        assert_eq!(client.update(1, &update).await.unwrap().num_episodes_watched, 3);
    }

    #[test]
    fn broken_tokens() {
        std::fs::create_dir_all(config_dir()).unwrap();
        std::fs::write(token_path(), r#"{"refresh_token": "r", "expires_at": "x"}"#).unwrap();
        assert_eq!(Token::load().unwrap().expires_at, 0.0);
        std::fs::write(token_path(), r#"{"access_token": "a"}"#).unwrap();
        assert!(Token::load().is_none());
        assert!(!token_path().exists());
    }
}
