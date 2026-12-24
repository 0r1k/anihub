//! Related titles feed: the "New Related Anime" notifications of the MAL site, which the API does not give.
//!
//! Sequels, prequels, side stories… of the titles in the list (watching, completed, on hold) that are not in the
//! list, the newest in the MAL database first. Related lists are cached (a day for watching and on hold titles, a
//! week for completed ones), the details of related titles for a week. MAL refuses too many requests in a row
//! (307/429): then the check stops, what is checked is kept, and the next load goes on from there.

use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use futures::future::join_all;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::config::data_dir;
use super::mal::{MalAnime, MalClient, MalError};
use super::storage::{self, WriteOptions};
use super::utils::now;

/// List statuses whose related titles are wanted: not dropped, not planned.
const SOURCE_STATUSES: [&str; 3] = ["watching", "completed", "on_hold"];
const DAY: f64 = 24.0 * 3600.0;
const RELATED_TTL: f64 = DAY;
/// Completed titles get sequels rarely: a long list would ask MAL about hundreds of titles every day.
const COMPLETED_RELATED_TTL: f64 = 7.0 * DAY;
const DETAILS_TTL: f64 = 7.0 * DAY;
const CONCURRENCY: usize = 4;
/// One request a second: MAL answers 307 to every request (the whole MAL part of the app) for a few minutes after
/// ~250 requests in a minute. A long list is checked in the background, in parts if needed.
const REQUEST_INTERVAL: Duration = Duration::from_secs(1);
/// After a 307 the check goes on by itself in this time.
pub const RETRY_AFTER: Duration = Duration::from_secs(5 * 60);
/// Keep the progress of a long first check if the app is closed meanwhile.
const SAVE_EVERY: usize = 50;
/// Music videos, promo videos and commercials: noise, the site shows them but nobody watches them.
const SKIP_MEDIA_TYPES: [&str; 3] = ["music", "pv", "cm"];
/// The first time the feed is shown, titles added to MAL during this period are unread.
const FIRST_UNREAD: f64 = 30.0 * DAY;
const DETAILS_FIELDS: &str = "alternative_titles,main_picture,num_episodes,media_type,start_season,status,created_at";

/// The relation in the MAL site wording.
pub fn relation_label(relation: &str) -> String {
    if relation == "spin_off" {
        return "Spin-Off".into();
    }
    let words = relation.split('_').map(|w| {
        let mut chars = w.chars();
        chars.next().map(|c| c.to_uppercase().to_string() + chars.as_str()).unwrap_or_default()
    });
    words.collect::<Vec<_>>().join(" ")
}

#[derive(Clone, Debug, PartialEq)]
pub struct FeedItem {
    pub anime: MalAnime,
    /// sequel, prequel… of `source`
    pub relation: String,
    pub source: MalAnime,
    /// When the title was added to the MAL database, unix time (0: unknown).
    pub added: f64,
}

#[derive(Default)]
struct State {
    /// MAL id -> [time, [[id, relation], ...]]
    related: Map<String, Value>,
    /// MAL id -> [time, the title as the API gives it]
    details: Map<String, Value>,
    read_at: f64,
    hidden: BTreeSet<i64>,
    /// (checked, total) if MAL stopped answering before every title was checked: the rest on the next load.
    incomplete: Option<(usize, usize)>,
    /// The last check was stopped by MAL (307/429): it goes on after `RETRY_AFTER`.
    limited: bool,
}

fn path() -> PathBuf {
    data_dir().join("mal_feed.json")
}

impl State {
    fn load() -> Self {
        let mut data: Map<String, Value> = storage::read_json(&path()).unwrap_or_default();
        let mut object = |key: &str| match data.remove(key) {
            Some(Value::Object(map)) => map,
            _ => Map::new(),
        };
        let (related, details) = (object("related"), object("details"));
        let read_at = data.get("read_at").and_then(Value::as_f64).filter(|t| *t > 0.0);
        let hidden = data.get("hidden").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64);
        Self {
            related,
            details,
            read_at: read_at.unwrap_or_else(|| now() - FIRST_UNREAD),
            hidden: hidden.collect(),
            ..Default::default()
        }
    }

    /// A failure is logged: the feed works on, the next load checks again.
    fn save(&self) {
        let data = json!({
            "read_at": self.read_at, "hidden": self.hidden, "related": self.related, "details": self.details,
        });
        if let Err(e) = storage::write_json(&path(), &data, WriteOptions::default()) {
            log::warn!("failed to save the feed state: {e}");
        }
    }
}

/// Seconds since the cached answer was got.
fn age(cached: Option<&Value>, now: f64) -> f64 {
    cached.and_then(|c| c[0].as_f64()).map_or(f64::INFINITY, |at| now - at)
}

fn related_ids(cached: Option<&Value>) -> Vec<(i64, String)> {
    let pairs = cached.and_then(|c| c[1].as_array()).into_iter().flatten();
    pairs.filter_map(|p| Some((p[0].as_i64()?, p[1].as_str().unwrap_or_default().to_string()))).collect()
}

fn list_status(anime: &MalAnime) -> &str {
    anime.list_status.as_ref().map(|s| s.status.as_str()).unwrap_or_default()
}

/// One check of the list: requests go a few at a time, not more often than `interval`, none after a refusal.
struct Check<'a> {
    feed: &'a Feed,
    client: &'a MalClient,
    force: bool,
    started: f64,
    semaphore: tokio::sync::Semaphore,
    last: tokio::sync::Mutex<Option<Instant>>,
    limited: AtomicBool,
    fetched: AtomicUsize,
}

impl Check<'_> {
    /// The answer, `None` if it failed or MAL limits requests (then nothing is asked anymore).
    async fn ask<T>(
        &self,
        what: &str,
        request: impl Future<Output = Result<T, MalError>>,
    ) -> Result<Option<T>, MalError> {
        let _permit = self.semaphore.acquire().await;
        {
            let mut last = self.last.lock().await;
            if self.limited.load(Ordering::Relaxed) {
                return Ok(None);
            }
            if let Some(last) = *last {
                tokio::time::sleep_until(last + self.feed.interval).await;
            }
            *last = Some(Instant::now());
        }
        match request.await {
            Ok(answer) => {
                self.fetched.fetch_add(1, Ordering::Relaxed);
                Ok(Some(answer))
            }
            Err(MalError::RateLimited(_)) => {
                log::warn!("MyAnimeList limits requests: the feed check stopped at {what}");
                self.limited.store(true, Ordering::Relaxed);
                Ok(None)
            }
            Err(e @ MalError::Auth(_)) => Err(e),
            // one title failed: keep the old data, the rest of the feed is still useful
            Err(e) => {
                log::warn!("feed: {what}: {e}");
                Ok(None)
            }
        }
    }

    fn remember(&self, change: impl FnOnce(&mut State)) {
        let mut state = self.feed.state.lock().unwrap();
        change(&mut state);
        if self.fetched.load(Ordering::Relaxed).is_multiple_of(SAVE_EVERY) {
            state.save();
        }
    }

    async fn related(&self, anime: &MalAnime) -> Result<Vec<(i64, String)>, MalError> {
        let key = anime.id.to_string();
        let ttl = if list_status(anime) == "completed" { COMPLETED_RELATED_TTL } else { RELATED_TTL };
        // spread the checks over days: the whole list must not expire at once
        let ttl = ttl * (1.0 + (anime.id % 10) as f64 / 10.0);
        let expired = age(self.feed.state.lock().unwrap().related.get(&key), self.started) > ttl;
        if expired || self.force {
            let what = format!("related titles of {key}");
            if let Some(answer) = self.ask(&what, self.client.related(anime.id)).await? {
                self.remember(|s| {
                    s.related.insert(key.clone(), json!([self.started, answer]));
                });
            }
        }
        Ok(related_ids(self.feed.state.lock().unwrap().related.get(&key)))
    }

    async fn details(&self, id: i64) -> Result<(), MalError> {
        let key = id.to_string();
        if age(self.feed.state.lock().unwrap().details.get(&key), self.started) < DETAILS_TTL {
            return Ok(());
        }
        let what = format!("details of {key}");
        if let Some(answer) = self.ask(&what, self.client.anime_json(id, DETAILS_FIELDS)).await? {
            self.remember(|s| {
                s.details.insert(key, json!([self.started, answer]));
            });
        }
        Ok(())
    }
}

/// The feed state: cached related lists and title details, what is read and hidden.
pub struct Feed {
    state: Mutex<State>,
    interval: Duration,
}

impl Feed {
    pub fn new() -> Self {
        Self { state: Mutex::new(State::load()), interval: REQUEST_INTERVAL }
    }

    pub fn incomplete(&self) -> Option<(usize, usize)> {
        self.state.lock().unwrap().incomplete
    }

    pub fn limited(&self) -> bool {
        self.state.lock().unwrap().limited
    }

    pub fn is_unread(&self, item: &FeedItem) -> bool {
        item.added > self.state.lock().unwrap().read_at
    }

    pub fn mark_read(&self) {
        let mut state = self.state.lock().unwrap();
        state.read_at = now();
        state.save();
    }

    pub fn hide(&self, id: i64) {
        let mut state = self.state.lock().unwrap();
        state.hidden.insert(id);
        state.save();
    }

    /// Related titles not in the list, the newest in the MAL database first.
    pub async fn load(
        &self,
        client: &MalClient,
        force: bool,
        on_progress: impl Fn(usize, usize),
    ) -> Result<Vec<FeedItem>, MalError> {
        let entries = client.user_list("@me", None).await?;
        let in_list: HashSet<i64> = entries.iter().map(|a| a.id).collect();
        let sources: Vec<&MalAnime> = entries.iter().filter(|a| SOURCE_STATUSES.contains(&list_status(a))).collect();
        let check = Check {
            feed: self,
            client,
            force,
            started: now(),
            semaphore: tokio::sync::Semaphore::new(CONCURRENCY),
            last: tokio::sync::Mutex::default(),
            limited: AtomicBool::new(false),
            fetched: AtomicUsize::new(0),
        };
        let done = AtomicUsize::new(0);
        let related = join_all(sources.iter().map(|anime| {
            let request = check.related(anime);
            let (done, on_progress, total) = (&done, &on_progress, sources.len());
            async move {
                let result = request.await;
                on_progress(done.fetch_add(1, Ordering::Relaxed) + 1, total);
                result
            }
        }))
        .await;

        // the first relation found is shown, in the list order
        let mut found: Vec<(i64, String, &MalAnime)> = Vec::new();
        let mut known = in_list;
        known.extend(&self.state.lock().unwrap().hidden);
        let mut failed = None;
        for (anime, pairs) in sources.iter().zip(related) {
            match pairs {
                Ok(pairs) => {
                    found.extend(pairs.into_iter().filter(|(id, _)| known.insert(*id)).map(|(id, r)| (id, r, *anime)));
                }
                Err(e) => failed = Some(e),
            }
        }
        if failed.is_none() {
            failed = join_all(found.iter().map(|(id, ..)| check.details(*id))).await.into_iter().find_map(Result::err);
        }

        let mut state = self.state.lock().unwrap();
        let checked = sources.iter().filter(|a| state.related.contains_key(&a.id.to_string())).count();
        let unknown = found.iter().any(|(id, ..)| !state.details.contains_key(&id.to_string()));
        state.limited = check.limited.load(Ordering::Relaxed);
        let incomplete = state.limited || checked < sources.len() || unknown || failed.is_some();
        state.incomplete = incomplete.then_some((checked, sources.len()));
        if !incomplete {
            // forget titles that are not related anymore
            let related: HashSet<String> = found.iter().map(|(id, ..)| id.to_string()).collect();
            state.details.retain(|id, _| related.contains(id));
        }
        state.save();
        if let Some(e) = failed {
            return Err(e);
        }
        let mut items: Vec<FeedItem> = found
            .into_iter()
            .filter_map(|(id, relation, source)| {
                let anime = MalAnime::from_json(&state.details.get(&id.to_string())?[1], None)?;
                let added = chrono::DateTime::parse_from_rfc3339(&anime.created_at).map_or(0, |d| d.timestamp());
                (!SKIP_MEDIA_TYPES.contains(&anime.media_type.as_str())).then(|| FeedItem {
                    anime,
                    relation,
                    source: source.clone(),
                    added: added as f64,
                })
            })
            .collect();
        items.sort_by(|a, b| b.added.total_cmp(&a.added));
        Ok(items)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::http::test_server::{answer, serve};
    use super::super::mal::tests::client;
    use super::*;

    fn fake(limit_after: usize, count: Arc<AtomicUsize>) -> impl Fn(&str, &str) -> String + Send + Sync {
        move |head, _| {
            let path = head.split(' ').nth(1).unwrap();
            if path.starts_with("/users") {
                let item = |id, status: &str| json!({"node": {"id": id, "title": format!("T{id}")}, "list_status": {"status": status}});
                let list = [item(1, "completed"), item(2, "watching"), item(3, "dropped")];
                return answer("200 OK", "", &json!({"data": list}).to_string());
            }
            if count.fetch_add(1, Ordering::SeqCst) >= limit_after {
                return answer("307 Temporary Redirect", "", "");
            }
            let id: i64 = path["/anime/".len()..path.find('?').unwrap()].parse().unwrap();
            let related = |id, relation: &str| json!({"node": {"id": id}, "relation_type": relation});
            let body = match id {
                1 => json!({"related_anime": [related(2, "sequel"), related(10, "sequel"), related(11, "other")]}),
                2 => json!({"related_anime": [related(10, "prequel"), related(12, "side_story")]}),
                11 => json!({"id": 11, "title": "Clip", "media_type": "music"}),
                id => json!({"id": id, "title": format!("New {id}"), "media_type": "tv",
                    "created_at": format!("2026-01-{id}T00:00:00+00:00")}),
            };
            answer("200 OK", "", &body.to_string())
        }
    }

    fn feed(interval: u64) -> Feed {
        Feed { interval: Duration::from_millis(interval), ..Feed::new() }
    }

    #[tokio::test]
    async fn finds_related_titles() {
        let count = Arc::new(AtomicUsize::new(0));
        let client = client(&serve(fake(100, count.clone())).await);
        let first = feed(0);
        let items = first.load(&client, false, |_, total| assert_eq!(total, 2)).await.unwrap();
        let found: Vec<_> = items.iter().map(|i| (i.anime.id, i.relation.as_str(), i.source.id)).collect();
        assert_eq!(found, [(12, "side_story", 2), (10, "sequel", 1)]);
        assert_eq!(first.incomplete(), None);
        let asked = count.load(Ordering::SeqCst);
        // everything is cached, also in the file
        first.hide(12);
        let second = feed(0);
        assert_eq!(second.load(&client, false, |_, _| ()).await.unwrap().len(), 1);
        assert_eq!(count.load(Ordering::SeqCst), asked);
        second.mark_read();
        assert!(!second.is_unread(&items[0]));
    }

    #[tokio::test]
    async fn goes_on_after_the_limit() {
        let limited = client(&serve(fake(1, Arc::default())).await);
        // the refusal of the second request comes before the third one is sent
        let feed = feed(30);
        feed.load(&limited, false, |_, _| ()).await.unwrap();
        assert!(feed.limited());
        assert_eq!(feed.incomplete(), Some((1, 2)));
        let free = client(&serve(fake(100, Arc::default())).await);
        assert_eq!(feed.load(&free, false, |_, _| ()).await.unwrap().len(), 2);
        assert!(!feed.limited());
    }

    #[test]
    fn relations() {
        assert_eq!(relation_label("side_story"), "Side Story");
        assert_eq!(relation_label("spin_off"), "Spin-Off");
    }
}
