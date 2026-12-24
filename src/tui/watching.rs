//! The Watching tab: MyAnimeList "watching" titles with new episodes on top, like the ongoing tab.
//!
//! For every linked title the site of the link is asked how many episodes it has; more than watched on MAL means
//! new episodes. When the count of the site grows, the time is remembered (watching.json), so the latest releases
//! go first and are marked NEW.
//!
//! NEW means an episode came out and it is not watched on MyAnimeList: a count seen for the first time (a title
//! new in the list, a new link, the first check that did not fail) is only remembered. A leaked episode is never
//! NEW, even when the setting shows them: the NEW count is the one without the leaked episodes (a title finished on
//! MyAnimeList has nothing to leak). A release the ongoing list of the site noticed (ongoing.json) counts too.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::i18n::{t, tr};
use super::label::{BOLD, DIM, DIM_ITALIC, Label};
use super::{mal, ongoing};
use crate::common::config::data_dir;
use crate::common::episodes::split_leaked;
use crate::common::history::{self, item_key};
use crate::common::http::Http;
use crate::common::mal::MalAnime;
use crate::common::model::{Episode, Item};
use crate::common::storage::{self, WriteOptions};
use crate::common::utils::now;
use crate::common::{mal_links, ongoing_state};
use crate::extractors::{self, Extractor};

const SITE_TIMEOUT: Duration = Duration::from_secs(20);
/// Parallel requests to the sites.
pub const CONCURRENCY: usize = 6;
/// Available episodes are cached: returning from the title page should not ask all sites again.
const CACHE_TTL: f64 = 600.0;
/// The counts of a link not checked for this long are forgotten: the title left the list or got another link.
const FORGET_AFTER: f64 = 90.0 * 24.0 * 3600.0;

/// The last episode on the site.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Counts {
    pub with_leaked: i64,
    pub released: i64,
}

type CountsBySite = HashMap<(String, String), (f64, Counts)>;

/// The counts with the time they were asked at, by (extractor name, item key).
///
/// Wall clock: the monotonic one stops during suspend, a night's sleep would keep the counts fresh.
#[derive(Clone, Default)]
pub struct CountsCache(Arc<Mutex<CountsBySite>>);

/// A clock set back must not keep an entry forever, hence the lower bound.
fn is_fresh(at: f64) -> bool {
    (0.0..CACHE_TTL).contains(&(now() - at))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum State {
    /// Not linked: nothing to check.
    Unlinked,
    Checking,
    Checked(Counts),
    Failed,
}

#[derive(Clone)]
pub struct Entry {
    pub anime: MalAnime,
    /// The title on the site of its link.
    pub site: Option<(Item, &'static dyn Extractor)>,
    pub state: State,
    /// When the released count grew (0: never).
    pub updated_at: f64,
}

impl Entry {
    /// Finished on MyAnimeList: nothing to leak, see `common::episodes`.
    fn finished(&self) -> bool {
        self.anime.finished()
    }

    /// The last episode on the site, None: not checked yet or failed.
    fn available(&self, show_leaked: bool) -> Option<i64> {
        match self.state {
            State::Checked(counts) if show_leaked || self.finished() => Some(counts.with_leaked),
            State::Checked(counts) => Some(counts.released),
            _ => None,
        }
    }

    pub fn unwatched(&self, show_leaked: bool) -> i64 {
        self.available(show_leaked).map_or(0, |a| (a - mal::watched_count(&self.anime)).max(0))
    }

    /// A released episode not watched on MyAnimeList came out lately (whatever the setting of the leaked ones).
    pub fn is_new(&self, now: f64) -> bool {
        self.unwatched(false) > 0 && self.updated_at > 0.0 && now - self.updated_at < ongoing::NEW_FOR
    }

    fn key(&self) -> Option<(String, String)> {
        self.site.as_ref().map(|(item, extractor)| (extractor.name().into(), item_key(item)))
    }
}

pub fn entries(current: &str, animes: Vec<MalAnime>) -> Vec<Entry> {
    let releases = ongoing_state::releases();
    let entry = |anime: MalAnime| {
        let link = mal_links::find_by_mal_id(anime.id, current);
        // none: the extractor of the link was removed
        let site =
            link.and_then(|l| Some((history::restore_item(&l)?, extractors::get(history::entry_extractor(&l))?)));
        let state = if site.is_some() { State::Checking } else { State::Unlinked };
        let mut entry = Entry { anime, site, state, updated_at: 0.0 };
        if let Some(release) = entry.key().and_then(|key| releases.get(&key))
            // an episode out already watched on MyAnimeList is not a release to show
            && release.episode.is_none_or(|e| e > mal::watched_count(&entry.anime))
        {
            entry.updated_at = release.updated_at;
        }
        entry
    };
    animes.into_iter().map(entry).collect()
}

fn last(episodes: &[Episode]) -> i64 {
    episodes.iter().map(|e| e.ordinal).max().unwrap_or(0)
}

/// Ask the site for its last episode (cached for `CACHE_TTL`), `None` if it did not answer.
pub async fn check(
    cache: CountsCache,
    http: Http,
    item: Item,
    extractor: &'static dyn Extractor,
    force: bool,
) -> Option<Counts> {
    let key = (extractor.name().to_string(), item_key(&item));
    let cached = cache.0.lock().unwrap().get(&key).copied();
    if let Some((at, counts)) = cached
        && !force
        && is_fresh(at)
    {
        return Some(counts);
    }
    let request = async {
        let anime = extractor.anime(&http, &item).await?;
        extractor.episodes(&http, &anime).await
    };
    let episodes = match tokio::time::timeout(SITE_TIMEOUT, request).await {
        Ok(Ok(episodes)) => episodes,
        Ok(Err(e)) => {
            log::info!("episodes of {key:?}: {e:#}");
            return None;
        }
        Err(_) => return None,
    };
    let counts = Counts { with_leaked: last(&episodes), released: last(&split_leaked(&episodes).0) };
    let mut cache = cache.0.lock().unwrap();
    // expired ones are dropped, not only replaced: titles leave the list, links change
    cache.retain(|_, (at, _)| is_fresh(*at));
    cache.insert(key, (now(), counts));
    Some(counts)
}

fn state_path() -> PathBuf {
    data_dir().join("watching.json")
}

/// Remember the count (the highest one seen), return when it grew the last time (0: never).
fn grown_at(record: &mut Map<String, Value>, name: &str, count: i64, now: f64) -> f64 {
    let time_name = format!("{name}_at");
    match record.get(name).and_then(Value::as_i64) {
        // nothing to compare with yet
        None => {
            record.insert(name.into(), count.into());
            record.insert(time_name.clone(), 0.into());
        }
        Some(known) if count > known => {
            record.insert(name.into(), count.into());
            record.insert(time_name.clone(), now.into());
        }
        // fewer than before (the site lost an episode for a while) is not remembered: getting it back is not new
        Some(_) => {}
    }
    record.get(&time_name).and_then(Value::as_f64).unwrap_or(0.0)
}

fn object(value: &mut Value) -> &mut Map<String, Value> {
    if !value.is_object() {
        *value = json!({});
    }
    value.as_object_mut().expect("made an object above")
}

/// Notice when the episodes count of the site grows: `Entry::updated_at` of the checked entries.
pub fn remember_releases(entries: &mut [Entry], now: f64) {
    let mut state: Map<String, Value> = storage::read_json(&state_path()).unwrap_or_default();
    for entry in entries {
        let (State::Checked(counts), Some((extractor, key))) = (entry.state, entry.key()) else { continue };
        let site = object(state.entry(extractor).or_insert(Value::Null));
        let record = object(site.entry(key).or_insert(Value::Null));
        let with_leaked = grown_at(record, "with_leaked", counts.with_leaked, now);
        let released = grown_at(record, "released", counts.released, now);
        record.insert("title".into(), entry.anime.title.as_str().into());
        record.insert("checked_at".into(), now.into());
        // the count without the leaked episodes, whatever the setting: a leak is not a release.
        // The ongoing list may have noticed the release earlier (see `entries`)
        let grown = if entry.finished() { with_leaked } else { released };
        entry.updated_at = entry.updated_at.max(grown);
    }
    // only the links checked lately are kept
    for (_, site) in &mut state {
        let recent = |r: &Value| now - r["checked_at"].as_f64().unwrap_or(0.0) < FORGET_AFTER;
        object(site).retain(|_, record| recent(record));
    }
    state.retain(|_, site| site.as_object().is_some_and(|s| !s.is_empty()));
    if let Err(e) = storage::write_json(&state_path(), &state, WriteOptions { indent: Some(2), private: false }) {
        // only the times of the releases are lost: they are not marked NEW
        log::warn!("failed to save {}: {e}", state_path().display());
    }
}

/// Positions of the entries: new episodes (latest release first), then caught up, then not checked/unlinked; MAL
/// order inside.
pub fn ordered(entries: &[Entry], show_leaked: bool) -> Vec<usize> {
    let key = |i: &usize| {
        let entry = &entries[*i];
        let group = match entry.state {
            _ if entry.unwatched(show_leaked) > 0 => 0,
            State::Checked(_) | State::Checking => 1,
            State::Failed | State::Unlinked => 2,
        };
        let updated_at = if entry.unwatched(false) > 0 { entry.updated_at } else { 0.0 };
        (group, std::cmp::Reverse(updated_at as i64))
    };
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by_key(key);
    order
}

pub fn label(entry: &Entry, show_leaked: bool, now: f64) -> Label {
    let mut label = Label::default();
    let new = entry.is_new(now);
    if new {
        label = label.badge(t("NEW"));
    }
    label = label.add(&entry.anime.title, BOLD).add(format!(" · {}", mal::progress_label(&entry.anime)), DIM);
    let unwatched = entry.unwatched(show_leaked);
    label = match entry.state {
        _ if unwatched > 0 => {
            label = label.add(format!(" · {}", tr!("unwatched: {count}", count = unwatched)), BOLD);
            if new { label.add(format!(" {}", ongoing::ago(now - entry.updated_at)), DIM) } else { label }
        }
        State::Checking => label.add(format!(" · {}", t("checking the site…")), DIM_ITALIC),
        State::Checked(_) => label.add(format!(" · {}", t("caught up")), DIM),
        State::Failed => label.add(format!(" · {}", t("the site did not answer")), DIM),
        State::Unlinked => label,
    };
    match &entry.site {
        Some((item, extractor)) => label.add(format!("\n{}: {}", extractor.name(), item.title), DIM),
        None => label.add(format!("\n{}", t("not watched in anihub yet: Enter to find it on the site")), DIM_ITALIC),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::mal::ListStatus;
    use crate::extractors::fake::{self, FAKE};

    fn entry(id: i64, watched: i64, state: State) -> Entry {
        let list_status = ListStatus { num_episodes_watched: watched, ..Default::default() };
        let anime = MalAnime { id, title: format!("T{id}"), list_status: Some(list_status), ..Default::default() };
        Entry { anime, site: Some((fake::item(&format!("S{id}")), &FAKE)), state, updated_at: 0.0 }
    }

    fn checked(with_leaked: i64, released: i64) -> State {
        State::Checked(Counts { with_leaked, released })
    }

    #[test]
    fn new_only_when_the_released_count_grows() {
        let mut list = [entry(1, 3, checked(6, 6))];
        remember_releases(&mut list, 1000.0);
        assert!(!list[0].is_new(1000.0) && list[0].unwatched(false) == 3);
        // a leak
        let mut list = [entry(1, 3, checked(12, 6))];
        remember_releases(&mut list, 2000.0);
        assert!(!list[0].is_new(2000.0) && list[0].unwatched(true) == 9);
        let mut list = [entry(1, 3, checked(12, 7)), entry(2, 0, State::Failed)];
        remember_releases(&mut list, 3000.0);
        assert_eq!(list[0].updated_at, 3000.0);
        assert!(list[0].is_new(3600.0) && !list[0].is_new(3000.0 + ongoing::NEW_FOR));
        assert!(label(&list[0], false, 3600.0).plain().starts_with(" NEW  T1 · 3/? · unwatched: 4 10 min ago"));
        // watched
        let mut list = [entry(1, 7, checked(12, 7))];
        remember_releases(&mut list, 4000.0);
        assert!(!list[0].is_new(4000.0));
        assert!(label(&list[0], false, 4000.0).plain().contains("caught up\nfake: S1"));
    }

    #[test]
    fn order() {
        let mut list = [
            entry(1, 0, State::Failed),
            entry(2, 6, checked(6, 6)),
            entry(3, 1, checked(6, 6)),
            entry(4, 1, checked(6, 6)),
        ];
        list[3].updated_at = 10.0;
        assert_eq!(ordered(&list, false), [3, 2, 1, 0]);
    }

    #[tokio::test]
    async fn links_are_checked() {
        let anime = MalAnime { id: 5, title: "A".into(), ..Default::default() };
        mal_links::save(&fake::item("Show"), "fake", &anime);
        let list = entries("animego", vec![anime.clone(), MalAnime { id: 6, ..anime }]);
        assert_eq!((list[0].state, list[1].state), (State::Checking, State::Unlinked));
        let (item, extractor) = list[0].site.clone().unwrap();
        let counts = check(CountsCache::default(), Http::for_tests(), item, extractor, false).await;
        assert_eq!(counts, Some(Counts { with_leaked: 12, released: 6 }));
        let missing = check(CountsCache::default(), Http::for_tests(), fake::item("error"), extractor, false).await;
        assert_eq!(missing, None);
    }
}
