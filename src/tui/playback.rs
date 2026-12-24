//! Playback scenarios: fetch videos, write history and run the video player.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};

use super::i18n::tr;
use super::session::{Session, Settings};
use crate::common::history::{self, Entry};
use crate::common::http::Http;
use crate::common::model::{Anime, Episode, Item, Source, Video, video_by_quality};
use crate::common::stream_proxy::StreamProxy;
use crate::common::utils::netloc;
use crate::extractors::Extractor;
use crate::players::{CommandError, OnWatched as PlayerOnWatched, Played, Player, PlayerError};

/// Links of video hostings live for hours, a short cache is safe.
const VIDEOS_TTL: Duration = Duration::from_secs(600);
/// Episodes of a batch whose videos are requested in parallel, ahead of the played one.
const BATCH_LOOKAHEAD: usize = 4;

/// Called with the episode number when the episode is watched (MyAnimeList progress).
pub type OnWatched = Arc<dyn Fn(i64) + Send + Sync>;
/// A question to the user with a title in it.
pub type Ask = Arc<dyn Fn(String) -> BoxFuture<'static, bool> + Send + Sync>;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct PlaybackError(pub String);

// --- videos ------------------------------------------------------------------

type VideosResult = Result<Vec<Video>, Arc<anyhow::Error>>;

#[derive(Default)]
struct VideosState {
    ready: HashMap<String, (Instant, Vec<Video>)>,
    /// Requests in progress: Enter on a dub while its quality is loading waits for the same request.
    requests: HashMap<String, Shared<BoxFuture<'static, VideosResult>>>,
}

/// Video links of the sources, shared by the quality column of the dub list and the playback.
#[derive(Default)]
pub struct VideoCache(Mutex<VideosState>);

/// What tells a source from the others: some sites give their own player no url, only its data.
pub fn source_key(extractor: &str, source: &Source) -> String {
    let extra = serde_json::to_string(&source.extra).unwrap_or_default();
    format!("{extractor}\n{}\n{}\n{extra}", source.url, source.title)
}

impl VideoCache {
    /// Videos of the source, cached for `VIDEOS_TTL`. A request goes on if its waiter is gone.
    pub async fn get(
        self: &Arc<Self>,
        http: &Http,
        extractor: &'static dyn Extractor,
        source: &Source,
    ) -> VideosResult {
        let key = source_key(extractor.name(), source);
        let request = {
            let mut state = self.0.lock().unwrap();
            if let Some((at, videos)) = state.ready.get(&key)
                && at.elapsed() < VIDEOS_TTL
            {
                return Ok(videos.clone());
            }
            match state.requests.get(&key) {
                Some(request) => request.clone(),
                None => {
                    let (cache, http, source, own_key) = (self.clone(), http.clone(), source.clone(), key.clone());
                    let task = tokio::spawn(async move {
                        let result = extractor.videos(&http, &source).await.map_err(Arc::new);
                        cache.finished(own_key, &result);
                        result
                    });
                    let request =
                        task.map(|r| r.unwrap_or_else(|e| Err(Arc::new(anyhow::Error::new(e))))).boxed().shared();
                    state.requests.insert(key, request.clone());
                    request
                }
            }
        };
        request.await
    }

    fn finished(&self, key: String, result: &VideosResult) {
        let mut state = self.0.lock().unwrap();
        state.requests.remove(&key);
        // a long session opens many episodes: expired links are dropped, not kept until exit
        state.ready.retain(|_, (at, _)| at.elapsed() < VIDEOS_TTL);
        if let Ok(videos) = result
            && !videos.is_empty()
        {
            state.ready.insert(key, (Instant::now(), videos.clone()));
        }
    }
}

/// The best video quality (0: audio only or unknown).
pub fn max_quality(videos: &[Video]) -> i64 {
    videos.iter().map(|v| v.quality).max().unwrap_or(0)
}

/// The host of the player, or the url as it is if there is no host (the own player of the site).
pub fn player_name(source: &Source) -> &str {
    match netloc(&source.url) {
        "" => &source.title,
        host => host,
    }
}

// --- playback ----------------------------------------------------------------

/// A title of a site to play.
#[derive(Clone)]
pub struct Title {
    pub item: Item,
    pub extractor: &'static dyn Extractor,
    pub anime: Anime,
}

pub fn episode_title(anime: &Anime, episode: &Episode) -> String {
    format!("{} - {} {}", anime.title, episode.ordinal, episode.title).trim().into()
}

type OnPlay = dyn Fn(&[String]) + Send + Sync;

/// What the interface is told and asked while playing.
#[derive(Clone)]
pub struct Hooks {
    /// The titles of the started player.
    pub on_play: Arc<OnPlay>,
    /// The count of the episodes with a video, in batch mode.
    pub on_fetched: Arc<dyn Fn(usize) + Send + Sync>,
    /// Asked before the next chunk of a batch if the player cannot report how the last one ended.
    pub confirm_next: Ask,
    pub on_watched: Option<OnWatched>,
    /// Asked when the player cannot report whether the episode was watched.
    pub confirm_watched: Option<Ask>,
}

#[derive(Debug, PartialEq)]
pub struct BatchResult {
    pub played: usize,
    /// The user closed the player (or declined to continue) before the end.
    pub stopped: bool,
}

/// The settings and clients a playback runs with.
#[derive(Clone)]
pub struct Playback {
    settings: Settings,
    http: Http,
    videos: Arc<VideoCache>,
    stream_proxy: Arc<StreamProxy>,
    hooks: Hooks,
}

impl Playback {
    pub fn new(session: &Session, hooks: Hooks) -> Self {
        Self {
            settings: session.settings.clone(),
            http: session.http().clone(),
            videos: session.videos.clone(),
            stream_proxy: session.stream_proxy.clone(),
            hooks,
        }
    }

    async fn pick_video(&self, extractor: &'static dyn Extractor, source: &Source) -> Result<Video, PlaybackError> {
        let player = player_name(source);
        let videos = self.videos.get(&self.http, extractor, source).await.map_err(|e| {
            PlaybackError(tr!(
                "Player {player} («{source}») failed to return video: {error}. Try another player",
                player = player,
                source = source.title,
                error = format!("{e:#}"),
            ))
        })?;
        video_by_quality(&videos, self.settings.quality).cloned().ok_or_else(|| {
            PlaybackError(tr!(
                "Player {player} («{source}») returned no video. Try another player",
                player = player,
                source = source.title,
            ))
        })
    }

    async fn run_player(
        &self,
        videos: Vec<(Video, String)>,
        start: i64,
        on_watched: Option<PlayerOnWatched>,
    ) -> Result<Played, PlaybackError> {
        let s = &self.settings;
        let (mut links, titles): (Vec<Video>, Vec<String>) = videos.into_iter().unzip();
        if s.stream_proxy {
            match self.stream_proxy.wrap(&links).await {
                Ok(wrapped) => links = wrapped,
                // the player gets the links of the site
                Err(e) => log::warn!("the stream proxy does not start: {e}"),
            }
        }
        let player = Player {
            kind: s.player.clone(),
            custom_command: s.player_command.clone(),
            args: s.player_args.clone(),
            videos: links.into_iter().zip(titles).collect(),
            start,
            on_watched,
        };
        player.play().await.map_err(|e| {
            log::warn!("playback failed: {e}");
            PlaybackError(match e {
                PlayerError::Command(e) => command_error(&e),
                PlayerError::Failed(title) => {
                    tr!("The player could not play «{title}». Try another player", title = title)
                }
                PlayerError::Url(_) => tr!("The site returned a wrong video link. Try another player"),
                PlayerError::Io(e) => tr!("Playback error: {error}", error = e),
            })
        })
    }

    /// The player cannot track watching (not mpv): ask the user.
    async fn report_unknown(&self, result: &Played, title: &str, ordinal: i64) {
        if let (Some(on_watched), Some(confirm)) = (&self.hooks.on_watched, &self.hooks.confirm_watched)
            && result.completed.is_none()
            && result.watched.is_empty()
            && confirm(title.into()).await
        {
            on_watched(ordinal);
        }
    }

    pub async fn play_episode(self, title: Title, episode: Episode, source: Source) -> Result<(), PlaybackError> {
        let video = self.pick_video(title.extractor, &source).await?;
        let name = episode_title(&title.anime, &episode);
        let ordinal = episode.ordinal;
        history::save(&title.item, title.extractor.name(), Some((&name, &source, ordinal)));
        (self.hooks.on_play)(std::slice::from_ref(&name));
        let on_watched = self.hooks.on_watched.clone().map(|f| -> PlayerOnWatched { Arc::new(move |_| f(ordinal)) });
        let result = self.run_player(vec![(video, name.clone())], 0, on_watched).await?;
        self.report_unknown(&result, &name, ordinal).await;
        Ok(())
    }

    /// Play episodes with the same dubber and player by chunks of `m3u_size` episodes.
    ///
    /// Stops when the user closes the player before the end of a chunk. If the player cannot report it (not mpv),
    /// `confirm_next` is asked before the next chunk.
    pub async fn play_batch(
        self,
        title: Title,
        episodes: Vec<Episode>,
        source: Source,
    ) -> Result<BatchResult, PlaybackError> {
        let quality = self.pick_video(title.extractor, &source).await?.quality;
        history::save(&title.item, title.extractor.name(), None);

        let fetch = |episode: Episode| {
            let (this, title, source) = (self.clone(), title.clone(), source.clone());
            // the next episodes are requested while the previous ones are played; dropped: cancelled
            AbortOnDrop(tokio::spawn(async move {
                let sources = title.extractor.sources(&this.http, &episode).await.map_err(Arc::new)?;
                // the dubber or the player has no such episode: the end of the batch
                let Some(found) = sources.into_iter().find(|s| s.same_player(&source)) else { return Ok(None) };
                let videos = this.videos.get(&this.http, title.extractor, &found).await?;
                let video = video_by_quality(&videos, quality).cloned();
                Ok::<_, Arc<anyhow::Error>>(video.map(|video| (episode, found, video)))
            }))
        };
        let mut waiting = episodes.into_iter();
        let mut pending: VecDeque<_> = waiting.by_ref().take(BATCH_LOOKAHEAD).map(fetch).collect();
        let mut chunk = Chunk::default();
        let mut played = 0;
        let mut ask_before = false;
        while let Some(mut task) = pending.pop_front() {
            pending.extend(waiting.next().map(fetch));
            let found = (&mut task.0).await.unwrap_or_else(|e| Err(Arc::new(e.into())));
            let found = found.map_err(|e| PlaybackError(tr!("Playback error: {error}", error = format!("{e:#}"))));
            let (episode, source, video) = match found {
                Ok(Some(found)) => found,
                Ok(None) => break,
                Err(e) if chunk.videos.is_empty() => return Err(e),
                // play what is loaded first
                Err(e) => {
                    let result = self.play_chunk(&mut chunk).await?;
                    return if result == Some(false) { Ok(BatchResult { played, stopped: true }) } else { Err(e) };
                }
            };
            let name = episode_title(&title.anime, &episode);
            if std::mem::take(&mut ask_before) && !(self.hooks.confirm_next)(name.clone()).await {
                return Ok(BatchResult { played, stopped: true });
            }
            history::append_source(&name, &source, Some(episode.ordinal));
            chunk.ordinals.insert(name.clone(), episode.ordinal);
            chunk.videos.push((video, name));
            (self.hooks.on_fetched)(played + chunk.videos.len());
            if chunk.videos.len() >= self.settings.m3u_size {
                let count = chunk.videos.len();
                let completed = self.play_chunk(&mut chunk).await?;
                played += count;
                match completed {
                    Some(true) => {}
                    Some(false) => return Ok(BatchResult { played, stopped: true }),
                    None => ask_before = true,
                }
            }
        }
        if chunk.videos.is_empty() {
            return Ok(BatchResult { played, stopped: false });
        }
        played += chunk.videos.len();
        let completed = self.play_chunk(&mut chunk).await?;
        Ok(BatchResult { played, stopped: completed == Some(false) })
    }

    async fn play_chunk(&self, chunk: &mut Chunk) -> Result<Option<bool>, PlaybackError> {
        let Chunk { videos, ordinals } = std::mem::take(chunk);
        let titles: Vec<String> = videos.iter().map(|(_, title)| title.clone()).collect();
        // the player reports the current title later, remember the start point right now
        history::update_last("episode", titles[0].as_str().into());
        history::update_last("time", serde_json::Value::Null);
        (self.hooks.on_play)(&titles);
        // progress is the max watched episode: the last one of the chunk is enough
        let last = titles.last().and_then(|t| Some((t.clone(), *ordinals.get(t)?)));
        let on_watched = self.hooks.on_watched.clone().map(|f| -> PlayerOnWatched {
            Arc::new(move |title| {
                if let Some(ordinal) = ordinals.get(title) {
                    f(*ordinal);
                }
            })
        });
        let result = self.run_player(videos, 0, on_watched).await?;
        if let Some((title, ordinal)) = last {
            self.report_unknown(&result, &title, ordinal).await;
        }
        Ok(result.completed)
    }

    /// Continue the last watched episode of the history entry from the saved position.
    pub async fn resume(self, entry: Entry) -> Result<(), PlaybackError> {
        let title = history::entry_episode(&entry).to_string();
        let extractor = crate::extractors::get(history::entry_extractor(&entry));
        let (Some(source), Some(extractor)) = (history::load_source(&entry, &title), extractor) else {
            return Err(PlaybackError(tr!("No saved sources for this title")));
        };
        let video = self.pick_video(extractor, &source).await?;
        history::move_to_top(&entry);
        let start = entry.get("time").and_then(crate::common::model::int).unwrap_or(0);
        // entries saved before 7.1 have no episode numbers
        let ordinal = history::episode_ordinal(&entry, &title);
        let on_watched = self.hooks.on_watched.clone().zip(ordinal);
        let on_watched = on_watched.map(|(f, ordinal)| -> PlayerOnWatched { Arc::new(move |_| f(ordinal)) });
        let result = self.run_player(vec![(video, title.clone())], start, on_watched).await?;
        if let Some(ordinal) = ordinal {
            self.report_unknown(&result, &title, ordinal).await;
        }
        Ok(())
    }
}

/// Why the player of the settings cannot run, for the user.
pub fn command_error(error: &CommandError) -> String {
    match error {
        CommandError::NotFound(command) => {
            let command = if command.is_empty() { "?" } else { command };
            tr!("Player not found: {command}. Choose another one in settings (F2)", command = command)
        }
        // an unclosed quote in a custom command: the player may well be installed
        CommandError::Quotes(_) => tr!("Wrong player arguments: {error}. Fix them in settings (F2)", error = error),
    }
}

/// Episodes of one player run.
#[derive(Default)]
struct Chunk {
    videos: Vec<(Video, String)>,
    ordinals: HashMap<String, i64>,
}

pub struct AbortOnDrop<T>(pub tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::extractors::fake::{self, FAKE};

    struct Setup {
        dir: tempfile::TempDir,
        playback: Playback,
        events: Arc<Mutex<Vec<String>>>,
    }

    /// A playback with a player that writes its targets into a file.
    fn setup(answer: bool) -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("player.sh");
        let out = dir.path().join("out");
        let text = "case \"$2\" in *.m3u) grep '^http' \"$2\" >> \"$1\";; *) echo \"$2\" >> \"$1\";; esac\n";
        std::fs::write(&script, text).unwrap();
        let settings = Settings {
            player: "custom".into(),
            player_command: format!("sh {} {}", script.display(), out.display()),
            stream_proxy: false,
            m3u_size: 2,
            ..Settings::default()
        };
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = |events: &Arc<Mutex<Vec<String>>>| {
            let events = events.clone();
            move |event: String| events.lock().unwrap().push(event)
        };
        let ask = |name: &'static str, answer: bool| -> Ask {
            let log = log(&events);
            Arc::new(move |title| {
                log(format!("{name} {title}"));
                futures::future::ready(answer).boxed()
            })
        };
        let (play, fetched, watched) = (log(&events), log(&events), log(&events));
        let hooks = Hooks {
            on_play: Arc::new(move |titles| play(format!("play {}", titles.join(", ")))),
            on_fetched: Arc::new(move |count| fetched(format!("fetched {count}"))),
            confirm_next: ask("next?", answer),
            on_watched: Some(Arc::new(move |episode| watched(format!("watched {episode}")))),
            confirm_watched: Some(ask("watched?", true)),
        };
        let session = Session::new(settings).unwrap();
        Setup { dir, playback: Playback::new(&session, hooks), events }
    }

    impl Setup {
        fn played(&self) -> Vec<String> {
            let text = std::fs::read_to_string(self.dir.path().join("out")).unwrap_or_default();
            text.lines().map(String::from).collect()
        }

        fn events(&self) -> Vec<String> {
            std::mem::take(&mut self.events.lock().unwrap())
        }
    }

    fn title() -> Title {
        Title { item: fake::item("Show"), extractor: &FAKE, anime: fake::anime("Show") }
    }

    #[tokio::test]
    async fn one_episode_and_resume() {
        let setup = setup(true);
        let source = fake::source(2, "Dub");
        setup.playback.clone().play_episode(title(), fake::episode(2), source).await.unwrap();
        assert_eq!(setup.played(), ["https://dub.test/2-1080.mp4"]);
        assert_eq!(setup.events(), ["play Show - 2 Episode 2", "watched? Show - 2 Episode 2", "watched 2"]);
        let (entry, item) = history::load().remove(0);
        assert_eq!((history::entry_episode(&entry), item), ("Show - 2 Episode 2", fake::item("Show")));
        setup.playback.clone().resume(entry).await.unwrap();
        assert_eq!(setup.played().len(), 2);
        let no_sources = history::serialize_item(&fake::item("X"), "fake");
        assert!(setup.playback.clone().resume(no_sources).await.is_err());
    }

    #[tokio::test]
    async fn batch_by_chunks() {
        let setup = setup(true);
        // "Dub" has 5 episodes, the sixth has no player of it
        let episodes = (1..=6).map(fake::episode).collect();
        let result = setup.playback.clone().play_batch(title(), episodes, fake::source(1, "Dub")).await.unwrap();
        assert_eq!(result, BatchResult { played: 5, stopped: false });
        let expected: Vec<String> = (1..=5).map(|i| format!("https://dub.test/{i}-1080.mp4")).collect();
        assert_eq!(setup.played(), expected);
        let events = setup.events();
        assert!(events.contains(&"next? Show - 3 Episode 3".into()) && events.contains(&"watched 4".into()));
        assert_eq!(history::read()[0]["source"].as_array().unwrap().len(), 5);
    }

    #[tokio::test]
    async fn batch_is_stopped() {
        let setup = setup(false);
        let episodes = (1..=5).map(fake::episode).collect();
        let result = setup.playback.clone().play_batch(title(), episodes, fake::source(1, "Dub")).await.unwrap();
        assert_eq!(result, BatchResult { played: 2, stopped: true });
    }

    #[tokio::test]
    async fn failures_are_explained() {
        let setup = setup(true);
        let play = |source| setup.playback.clone().play_episode(title(), fake::episode(1), source);
        let error = play(Source::new("Broken", "https://broken.test/1")).await.unwrap_err().to_string();
        assert!(error.contains("Player broken.test («Broken») failed to return video: down"), "{error}");
        let error = play(Source::new("Empty", "https://empty.test/1")).await.unwrap_err().to_string();
        assert!(error.contains("returned no video"), "{error}");
        assert!(history::read().is_empty());
    }

    #[tokio::test]
    async fn videos_are_requested_once() {
        let (cache, http) = (Arc::new(VideoCache::default()), Http::for_tests());
        let source = fake::source(77, "Dub");
        let (a, b) = tokio::join!(cache.get(&http, &FAKE, &source), cache.get(&http, &FAKE, &source));
        assert_eq!(a.unwrap(), b.unwrap());
        cache.get(&http, &FAKE, &source).await.unwrap();
        assert_eq!(fake::requests(&source), 1);
        // the same stub url, other data
        let mut other = source.clone();
        other.extra.insert("id".into(), 2.into());
        cache.get(&http, &FAKE, &other).await.unwrap();
        assert_eq!(fake::requests(&source), 2);
    }
}
