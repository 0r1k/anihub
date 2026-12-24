//! The state of the application without the interface: settings, the source and shared http clients.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Map, Value, json};

use super::i18n::{LANGUAGES, tr};
use super::playback::VideoCache;
use super::watching::CountsCache;
use crate::common::config::config_dir;
use crate::common::cookies::Cookie;
use crate::common::http::{Http, HttpConfig};
use crate::common::mal::MalClient;
use crate::common::storage::{self, PRETTY};
use crate::common::stream_proxy::StreamProxy;
use crate::common::utils::validate_proxy_url;
use crate::extractors::{self, Extractor};
use crate::players::PLAYERS;

pub const QUALITIES: [i64; 5] = [2160, 1080, 720, 480, 360];
const DEFAULT_SOURCE: &str = "animego";

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub language: String,
    pub extractor_name: String,
    /// Preferred quality, fallback to the closest available.
    pub quality: i64,
    /// mpv, vlc or custom
    pub player: String,
    /// The command of the custom player, eg: "celluloid" or "/usr/bin/haruna".
    pub player_command: String,
    pub player_args: String,
    /// Max episodes per player playlist in batch mode.
    pub m3u_size: usize,
    /// Seconds.
    pub timeout: f64,
    /// As the user typed it: a saved one that is refused is not used, see `Session::proxy`.
    pub proxy: Option<String>,
    /// MyAnimeList API client id, see `common::mal`.
    pub mal_client_id: String,
    /// Count watched episodes and change the status on MyAnimeList.
    pub mal_auto_update: bool,
    /// The theme name, empty for the default one.
    pub theme: String,
    /// Show posters on the title page.
    pub posters: bool,
    /// Players with subtitles (original audio) on top of the dub list.
    pub subtitles_first: bool,
    /// The filter of the ongoing tab: all, airing, announced.
    pub ongoing_filter: String,
    /// Players load videos through anihub: see `common::stream_proxy`.
    pub stream_proxy: bool,
    /// Episodes dubbed before their release (1-6 and 12): see `common::episodes`.
    pub show_leaked: bool,
    /// Of the command line, not saved.
    pub headers: Vec<(String, String)>,
    pub cookies: Vec<Cookie>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: LANGUAGES[0].0.into(),
            extractor_name: DEFAULT_SOURCE.into(),
            quality: 1080,
            player: "mpv".into(),
            player_command: String::new(),
            player_args: String::new(),
            m3u_size: 6,
            timeout: 60.0,
            proxy: None,
            mal_client_id: String::new(),
            mal_auto_update: true,
            theme: String::new(),
            posters: true,
            subtitles_first: true,
            ongoing_filter: "airing".into(),
            stream_proxy: true,
            show_leaked: false,
            headers: Vec::new(),
            cookies: Vec::new(),
        }
    }
}

/// Saved values by their names. A value of another type (a file edited by hand) is reported and skipped.
struct Saved(Map<String, Value>);

impl Saved {
    fn take<T>(&self, name: &str, field: &mut T, read: impl Fn(&Value) -> Option<T>) {
        let Some(value) = self.0.get(name) else { return };
        match read(value) {
            Some(value) => *field = value,
            None => log::warn!("settings: the value of {name} is wrong, the default is used"),
        }
    }
}

fn string(value: &Value) -> Option<String> {
    value.as_str().map(String::from)
}

impl Settings {
    pub fn path() -> PathBuf {
        config_dir().join("settings.json")
    }

    /// Saved settings, defaults for missing or invalid values.
    ///
    /// A broken file is moved aside by `storage`, which keeps the list for the app to tell the user.
    /// `read_only` (the CLI): a broken file stays in place, so that the TUI finds and reports it.
    pub fn load(read_only: bool) -> Self {
        let read = if read_only { storage::read_json_only } else { storage::read_json };
        let mut saved = Saved(read(&Self::path()).unwrap_or_default());
        // renamed in 7.0: player is not mpv only anymore
        if let Some(options) = saved.0.get("mpv_opts").cloned() {
            saved.0.entry("player_args").or_insert(options);
        }
        let mut s = Self::default();
        let known = |names: &[&str], value: &Value| string(value).filter(|v| names.contains(&v.as_str()));
        saved.take("language", &mut s.language, |v| known(&LANGUAGES.map(|(code, _)| code), v));
        saved.take("extractor_name", &mut s.extractor_name, |v| known(&extractors::names(), v));
        saved.take("quality", &mut s.quality, |v| v.as_i64().filter(|q| *q > 0));
        saved.take("player", &mut s.player, |v| known(&PLAYERS, v));
        saved.take("player_command", &mut s.player_command, string);
        saved.take("player_args", &mut s.player_args, string);
        saved.take("m3u_size", &mut s.m3u_size, |v| usize::try_from(v.as_u64()?).ok().filter(|n| *n > 0));
        saved.take("timeout", &mut s.timeout, |v| v.as_f64().filter(|t| *t > 0.0));
        saved.take("proxy", &mut s.proxy, |v| if v.is_null() { Some(None) } else { string(v).map(Some) });
        saved.take("mal_client_id", &mut s.mal_client_id, string);
        saved.take("mal_auto_update", &mut s.mal_auto_update, Value::as_bool);
        saved.take("theme", &mut s.theme, string);
        saved.take("posters", &mut s.posters, Value::as_bool);
        saved.take("subtitles_first", &mut s.subtitles_first, Value::as_bool);
        saved.take("ongoing_filter", &mut s.ongoing_filter, string);
        saved.take("stream_proxy", &mut s.stream_proxy, Value::as_bool);
        saved.take("show_leaked", &mut s.show_leaked, Value::as_bool);
        s.proxy = s.proxy.filter(|p| !p.is_empty());
        s
    }

    fn persistent(&self) -> Value {
        json!({
            "language": self.language,
            "extractor_name": self.extractor_name,
            "quality": self.quality,
            "player": self.player,
            "player_command": self.player_command,
            "player_args": self.player_args,
            "m3u_size": self.m3u_size,
            "timeout": self.timeout,
            "proxy": self.proxy,
            "mal_client_id": self.mal_client_id,
            "mal_auto_update": self.mal_auto_update,
            "theme": self.theme,
            "posters": self.posters,
            "subtitles_first": self.subtitles_first,
            "ongoing_filter": self.ongoing_filter,
            "stream_proxy": self.stream_proxy,
            "show_leaked": self.show_leaked,
        })
    }

    /// Replace the file atomically. On an error the settings stay applied for this run.
    pub fn save(&self) -> std::io::Result<()> {
        storage::write_json(&Self::path(), &self.persistent(), PRETTY)
    }
}

/// The http clients of one proxy and timeout.
struct Network {
    proxy: Option<String>,
    http: Http,
    mal: Arc<MalClient>,
}

impl Network {
    fn new(settings: &Settings, proxy: Option<&str>, timeout: f64, mal_client_id: &str) -> anyhow::Result<Self> {
        let proxy = proxy.map(validate_proxy_url).transpose().map_err(anyhow::Error::msg)?;
        let config = HttpConfig {
            timeout,
            proxy: proxy.clone(),
            headers: settings.headers.clone(),
            cookies: settings.cookies.clone(),
        };
        let mal = MalClient::new(mal_client_id, proxy.as_deref(), timeout)?;
        Ok(Self { http: Http::new(&config)?, mal: Arc::new(mal), proxy })
    }
}

pub struct Session {
    pub settings: Settings,
    pub extractor: &'static dyn Extractor,
    network: Network,
    pub stream_proxy: Arc<StreamProxy>,
    pub videos: Arc<VideoCache>,
    pub counts: CountsCache,
    /// Why the saved proxy is not used, see `startup_warning`.
    proxy_error: Option<String>,
}

fn extractor(name: &str) -> &'static dyn Extractor {
    extractors::get(name).or_else(|| extractors::get(DEFAULT_SOURCE)).expect("the default source exists")
}

impl Session {
    pub fn new(settings: Settings) -> anyhow::Result<Self> {
        let make = |proxy| Network::new(&settings, proxy, settings.timeout, &settings.mal_client_id);
        let (network, proxy_error) = match (make(settings.proxy.as_deref()), &settings.proxy) {
            (Ok(network), _) => (network, None),
            (Err(e), None) => return Err(e),
            (Err(e), Some(_)) => {
                // anihub 8.2 and older saved any scheme: start without the proxy instead of not at all. The settings
                // keep it as typed: the settings screen shows it as an error, the user fixes or clears it there
                log::warn!("the saved proxy is not used: {e}");
                (make(None)?, Some(e.to_string()))
            }
        };
        Ok(Self {
            extractor: extractor(&settings.extractor_name),
            network,
            stream_proxy: Arc::default(),
            videos: Arc::default(),
            counts: CountsCache::default(),
            proxy_error,
            settings,
        })
    }

    pub fn http(&self) -> &Http {
        &self.network.http
    }

    pub fn mal(&self) -> &Arc<MalClient> {
        &self.network.mal
    }

    #[cfg(test)]
    pub fn use_mal(&mut self, client: MalClient) {
        self.network.mal = Arc::new(client);
    }

    /// The proxy really used: None if the saved one is refused.
    pub fn proxy(&self) -> Option<&str> {
        self.network.proxy.as_deref()
    }

    pub fn mal_tracking(&self) -> bool {
        self.mal().logged_in() && self.settings.mal_auto_update
    }

    pub fn set_extractor(&mut self, name: &str) {
        self.extractor = extractor(name);
        self.settings.extractor_name = self.extractor.name().into();
    }

    /// Switch to new http clients. On an error the clients and settings stay as they were.
    ///
    /// The MyAnimeList client keeps its Client ID: the account is not a network setting, the settings screen
    /// compares the Client ID after this. Requests in progress go on with the old clients.
    pub fn set_network(&mut self, proxy: Option<String>, timeout: f64) -> anyhow::Result<()> {
        self.network = Network::new(&self.settings, proxy.as_deref(), timeout, &self.mal().client_id())?;
        (self.settings.proxy, self.settings.timeout) = (proxy, timeout);
        Ok(())
    }

    /// A problem of the saved settings that the start worked around, for the user.
    pub fn startup_warning(&self) -> Option<String> {
        let error = self.proxy_error.as_ref()?;
        Some(tr!(
            "The saved proxy is not used, anihub connects directly: {error}. Fix it in settings (F2)",
            error = error
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: &str) -> Settings {
        std::fs::write(Settings::path(), text).unwrap();
        Settings::load(false)
    }

    #[test]
    fn settings_are_saved() {
        let settings = Settings { quality: 720, timeout: 2.5, proxy: Some("http://a:1".into()), ..Settings::default() };
        settings.save().unwrap();
        assert_eq!(Settings::load(true), settings);
    }

    #[test]
    fn wrong_values_are_defaults() {
        let settings = load(
            r#"{"quality": true, "player": "none", "language": "xx", "extractor_name": 5, "timeout": "60",
                "m3u_size": 0, "proxy": "", "posters": false, "mpv_opts": "--fs"}"#,
        );
        assert_eq!(settings, Settings { posters: false, player_args: "--fs".into(), ..Settings::default() });
        // of the Python versions
        assert_eq!(load(r#"{"timeout": 60, "proxy": null}"#), Settings::default());
    }

    #[tokio::test]
    async fn refused_proxy_does_not_stop_the_start() {
        let settings = Settings { proxy: Some("socks4://a:1".into()), ..Settings::default() };
        let mut session = Session::new(settings).unwrap();
        assert_eq!(session.proxy(), None);
        assert!(session.startup_warning().unwrap().contains("socks4"));
        assert!(session.set_network(Some("bad".into()), 5.0).is_err());
        assert_eq!(session.settings.proxy.as_deref(), Some("socks4://a:1"));
        session.set_network(Some("http://a:1".into()), 5.0).unwrap();
        assert_eq!((session.proxy(), session.settings.timeout), (Some("http://a:1"), 5.0));
    }
}
