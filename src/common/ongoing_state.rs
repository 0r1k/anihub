//! Ongoing list history: when a title got a new episode.
//!
//! Sites return the ongoing list in their own order. Every load the last episode of each title is compared with
//! the saved one: a higher number means a new episode, the title gets `updated_at = now` and goes to the top.
//! A new dub or subtitles of an episode that is out already are not a release, a leaked episode (dubbed before
//! its release, after a gap in the numbering) is not either. The first load of a site only records the state.
//!
//! A site that gives no episode numbers in its list (anilibria, anilibme, sameband) is compared by a progress
//! mark: a mark never seen before is a release.

use std::collections::HashMap;
use std::path::PathBuf;

use serde_json::{Map, Value, json};

use super::config::data_dir;
use super::episodes::leaked_numbers;
use super::history::item_key;
use super::model::Item;
use super::storage::{self, WriteOptions};

/// Marks remembered per title: enough for a season of episodes in several dubs.
const SEEN_LIMIT: usize = 100;
/// Forget titles that left the ongoing list long ago.
const FORGET_AFTER: f64 = 90.0 * 24.0 * 3600.0;

fn path() -> PathBuf {
    data_dir().join("ongoing.json")
}

fn read() -> Map<String, Value> {
    // a broken file is moved aside (see storage): starting over only means no NEW marks on this load
    storage::read_json(&path()).unwrap_or_default()
}

/// The last episode of a title in the list.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LastEpisode {
    pub number: i64,
    /// The site names one released episode, not the count of the episodes that are out.
    pub single: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Release {
    /// When the last new episode came out (0: no release seen).
    pub updated_at: f64,
    /// The number of the last episode out, None: the site gives no numbers.
    pub episode: Option<i64>,
}

fn release(entry: &Value) -> Release {
    Release { updated_at: entry["updated_at"].as_f64().unwrap_or(0.0), episode: entry["episode"].as_i64() }
}

/// Update the saved state with the loaded list. Returns the releases by `item_key`.
pub fn track(
    extractor: &str,
    items: &[Item],
    mark: impl Fn(&Item) -> String,
    last_episode: impl Fn(&Item) -> Option<LastEpisode>,
    now: f64,
) -> HashMap<String, Release> {
    let mut data = read();
    let first_load = !data.get(extractor).is_some_and(Value::is_object);
    let mut titles = data.get(extractor).and_then(|site| site["titles"].as_object()).cloned().unwrap_or_default();

    // animego lists every episode apart: the lower ones first, so a leak after them is seen as one
    let mut sorted: Vec<&Item> = items.iter().collect();
    sorted.sort_by_key(|i| last_episode(i).map_or(0, |e| e.number));
    for item in sorted {
        let key = item_key(item);
        let is_new = !titles.get(&key).is_some_and(Value::is_object);
        if is_new {
            titles.insert(key.clone(), json!({"seen": [], "updated_at": 0.0}));
        }
        let entry = &mut titles[&key];
        entry["title"] = item.title.as_str().into();
        entry["last_seen"] = now.into();
        let Some(LastEpisode { number, single }) = last_episode(item) else {
            let mark = Value::from(mark(item));
            let mut seen = entry["seen"].as_array().cloned().unwrap_or_default();
            if !seen.contains(&mark) {
                seen.push(mark);
                let extra = seen.len().saturating_sub(SEEN_LIMIT);
                seen.drain(..extra);
                entry["seen"] = seen.into();
                // a new title in the list counts too: sites put titles there when an episode comes out
                if !first_load {
                    entry["updated_at"] = now.into();
                }
            }
            continue;
        };
        match entry["episode"].as_i64() {
            None => {
                entry["episode"] = number.into();
                // a title new in the list: an episode came out. A title known before (state of 8.3 and older,
                // which remembered marks only) is only recorded
                if is_new && !first_load && number > 0 {
                    entry["updated_at"] = now.into();
                }
            }
            Some(known) if number > known => {
                // a single episode far after the known one is a leak: not remembered, the next real episode is
                // new. A count of the episodes has no gaps (a few episodes out at once are not a leak)
                if single && leaked_numbers([known, number]).contains(&number) {
                    continue;
                }
                entry["episode"] = number.into();
                entry["updated_at"] = now.into();
            }
            // a lower or the same number: another dub of an episode that is out, or a site that lost one for a while
            Some(_) => {}
        }
    }

    titles.retain(|_, e| now - e["last_seen"].as_f64().unwrap_or(now) < FORGET_AFTER);
    let releases = titles.iter().map(|(key, e)| (key.clone(), release(e))).collect();
    data.insert(extractor.into(), json!({"titles": titles}));
    // counts of the Watching tab were here before 8.3: they live in watching.json now
    data.shift_remove("@watching");
    // logged only: the ongoing list is shown anyway, the marks are only not remembered
    if let Err(e) = storage::write_json(&path(), &data, WriteOptions { indent: Some(2), private: false }) {
        log::warn!("failed to save ongoing state: {e}");
    }
    releases
}

/// The releases of the titles of every site by (extractor name, `item_key`). The state is not changed.
///
/// The Watching and History tabs mark their titles NEW with it: the ongoing list notices releases first.
pub fn releases() -> HashMap<(String, String), Release> {
    let mut result = HashMap::new();
    for (name, site) in read() {
        for (key, entry) in site["titles"].as_object().into_iter().flatten() {
            let release = release(entry);
            if release.updated_at > 0.0 {
                result.insert((name.clone(), key.clone()), release);
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::model::ItemKind;

    fn item(url: &str, episode: i64) -> Item {
        Item::new(ItemKind::Ongoing, url, "", url).with("episode", episode)
    }

    fn load(items: &[Item], single: bool, now: f64) -> HashMap<String, Release> {
        let last = |i: &Item| i.extra["episode"].as_i64().map(|number| LastEpisode { number, single });
        track("site", items, |_| String::new(), last, now)
    }

    #[test]
    fn new_episodes() {
        assert_eq!(load(&[item("a", 1), item("b", 5)], true, 10.0)["a"].updated_at, 0.0);
        let releases = load(&[item("a", 2), item("b", 5), item("c", 1)], true, 20.0);
        assert_eq!(releases["a"], Release { updated_at: 20.0, episode: Some(2) });
        assert_eq!(releases["b"].updated_at, 0.0);
        assert_eq!(releases["c"].updated_at, 20.0);
        // the same or a lower number is not a release
        assert_eq!(load(&[item("a", 1)], true, 30.0)["a"], Release { updated_at: 20.0, episode: Some(2) });
        assert_eq!(super::releases().len(), 2);
    }

    #[test]
    fn leaks_are_not_releases() {
        load(&[item("a", 5)], true, 10.0);
        assert_eq!(load(&[item("a", 12)], true, 20.0)["a"], Release { updated_at: 0.0, episode: Some(5) });
        assert_eq!(load(&[item("a", 6), item("a", 12)], true, 30.0)["a"].episode, Some(6));
        // a count has no gaps
        assert_eq!(load(&[item("a", 12)], false, 40.0)["a"].episode, Some(12));
    }

    #[test]
    fn marks() {
        let load = |mark: &str, now| track("s", &[item("a", 0)], |_| mark.into(), |_| None, now)["a"].updated_at;
        assert_eq!(load("1", 10.0), 0.0);
        assert_eq!(load("2", 20.0), 20.0);
        assert_eq!(load("1", 30.0), 20.0);
    }

    #[test]
    fn old_titles_are_forgotten() {
        load(&[item("a", 1)], true, 0.0);
        assert!(!load(&[item("b", 1)], true, FORGET_AFTER + 1.0).contains_key("a"));
    }
}
