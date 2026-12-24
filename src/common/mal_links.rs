//! Links between site titles and MyAnimeList entries, title matching and progress rules.
//!
//! The sites are russian, so their titles rarely match MAL. Links chosen once (automatically or by the user) are
//! stored in the data dir and reused: also to open a MAL list entry on the site.

use std::path::PathBuf;

use serde_json::Value;

use super::config::data_dir;
use super::history::{Entry, entry_extractor, entry_key, item_key, serialize_item};
use super::mal::{ListUpdate, MalAnime};
use super::model::{Anime, Extra, Item, int};
use super::storage::{self, PRETTY};

const LINKS_LIMIT: usize = 2000;
/// Keys of the site data with a MAL id or original/english titles.
const MAL_ID_KEYS: [&str; 2] = ["myanimelist_id", "mal_id"];
const TITLE_KEYS: [&str; 12] = [
    "alternateName",
    "original",
    "english",
    "name_english",
    "eng_name",
    "alternative",
    "alt_name",
    "other_names",
    "other_titles",
    "title_orig",
    "title_en",
    "romaji",
];
/// How deep the nested data of a title is looked into.
const WALK_DEPTH: usize = 4;

// --- storage -----------------------------------------------------------------

fn path() -> PathBuf {
    data_dir().join("mal_links.json")
}

/// The links, the latest first.
pub fn read() -> Vec<Entry> {
    let links: Vec<Value> = storage::read_json(&path()).unwrap_or_default();
    links.into_iter().filter_map(|l| if let Value::Object(link) = l { Some(link) } else { None }).collect()
}

fn write(links: &[Entry]) {
    // logged only: the title is matched again the next time it is opened
    if let Err(e) = storage::write_json(&path(), &links, PRETTY) {
        log::warn!("failed to save MAL links: {e}");
    }
}

fn is_link_of(link: &Entry, extractor: &str, key: &str) -> bool {
    entry_extractor(link) == extractor && entry_key(link) == key
}

/// The MAL id of the link. The file can be edited by hand: a link may have none.
pub fn mal_id(link: &Entry) -> Option<i64> {
    link.get("mal_id")?.as_i64()
}

/// The link of the title by its `item_key`.
pub fn get(extractor: &str, key: &str) -> Option<Entry> {
    read().into_iter().find(|link| is_link_of(link, extractor, key))
}

pub fn save(item: &Item, extractor: &str, mal: &MalAnime) {
    let mut link = serialize_item(item, extractor);
    link.insert("mal_id".into(), mal.id.into());
    link.insert("mal_title".into(), mal.title.as_str().into());
    let key = item_key(item);
    let mut links = read();
    links.retain(|l| !is_link_of(l, extractor, &key));
    links.insert(0, link);
    links.truncate(LINKS_LIMIT);
    write(&links);
}

/// The latest link of the MAL entry, of the given site if it has one.
pub fn find_by_mal_id(id: i64, extractor: &str) -> Option<Entry> {
    let mut links: Vec<Entry> = read().into_iter().filter(|l| mal_id(l) == Some(id)).collect();
    let own = links.iter().position(|l| entry_extractor(l) == extractor).unwrap_or(0);
    (own < links.len()).then(|| links.swap_remove(own))
}

// --- matching ----------------------------------------------------------------

/// A title of a site or its page: what is known about the names.
pub trait Named {
    fn title(&self) -> &str;
    fn extra(&self) -> &Extra;
}

impl Named for Item {
    fn title(&self) -> &str {
        &self.title
    }
    fn extra(&self) -> &Extra {
        &self.extra
    }
}

impl Named for Anime {
    fn title(&self) -> &str {
        &self.title
    }
    fn extra(&self) -> &Extra {
        &self.extra
    }
}

#[derive(Default)]
struct Hints {
    mal_id: Option<i64>,
    titles: Vec<String>,
}

impl Hints {
    fn add(&mut self, title: &str) {
        for part in std::iter::once(title).chain(title.split(" / ")).map(str::trim) {
            if !part.is_empty() && !self.titles.iter().any(|t| t == part) {
                self.titles.push(part.into());
            }
        }
    }

    fn add_value(&mut self, value: &Value) {
        match value {
            Value::String(title) => self.add(title),
            Value::Array(list) => list.iter().filter_map(Value::as_str).for_each(|t| self.add(t)),
            _ => {}
        }
    }

    fn walk(&mut self, map: &Extra, depth: usize) {
        for (key, value) in map {
            if MAL_ID_KEYS.contains(&key.as_str()) {
                self.mal_id = self.mal_id.or(int(value).filter(|id| *id != 0));
            // animelib: "name" is romaji next to "rus_name"
            } else if TITLE_KEYS.contains(&key.as_str()) || (key == "name" && map.contains_key("rus_name")) {
                self.add_value(value);
            }
            self.nested(value, depth + 1);
        }
    }

    fn nested(&mut self, value: &Value, depth: usize) {
        if depth > WALK_DEPTH {
            return;
        }
        match value {
            Value::Object(map) => self.walk(map, depth),
            Value::Array(list) => list.iter().for_each(|v| self.nested(v, depth + 1)),
            _ => {}
        }
    }
}

/// MAL id (if the site knows it) and original/english titles of the site title.
pub fn hints(objects: &[&dyn Named]) -> (Option<i64>, Vec<String>) {
    let mut hints = Hints::default();
    objects.iter().for_each(|o| hints.walk(o.extra(), 0));
    objects.iter().for_each(|o| hints.add(o.title()));
    (hints.mal_id, hints.titles)
}

pub fn normalize(title: &str) -> String {
    title.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect()
}

/// The candidate with a title equal (ignoring case and punctuation) to one of `titles`.
pub fn exact_match(candidates: Vec<MalAnime>, titles: &[String]) -> Option<MalAnime> {
    let wanted: Vec<String> = titles.iter().map(|t| normalize(t)).filter(|t| !t.is_empty()).collect();
    candidates.into_iter().find(|c| c.all_titles().iter().any(|t| wanted.contains(&normalize(t))))
}

// --- progress ----------------------------------------------------------------

/// List status fields to send after the episode number `episode` was watched, empty if nothing changes.
///
/// - plan to watch, on-hold, dropped or not in the list -> watching
/// - the last episode -> completed
/// - completed titles are not touched unless they are being rewatched
pub fn watched_update(mal: &MalAnime, episode: i64) -> ListUpdate {
    let current = mal.list_status.clone().unwrap_or_default();
    let total = mal.num_episodes;
    let mut update = ListUpdate::default();
    // the site numbering does not match this MAL entry (continuous numbering of seasons)
    if episode < 1 || (total > 0 && episode > total) || (current.status == "completed" && !current.is_rewatching) {
        return update;
    }
    let watched = current.num_episodes_watched.max(episode);
    if watched > current.num_episodes_watched {
        update.num_watched_episodes = Some(watched);
    }
    if total > 0 && watched >= total {
        update.status = Some("completed".into());
        update.is_rewatching = current.is_rewatching.then_some(false);
    } else if matches!(current.status.as_str(), "" | "plan_to_watch" | "on_hold" | "dropped") {
        update.status = Some("watching".into());
    }
    update
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::common::mal::ListStatus;
    use crate::common::model::ItemKind;

    #[test]
    fn links() {
        let item = |title: &str| Item::new(ItemKind::Search, title, "", format!("/{title}"));
        let mal = |id| MalAnime { id, title: "M".into(), ..Default::default() };
        save(&item("a"), "animego", &mal(1));
        save(&item("b"), "animevost", &mal(1));
        assert_eq!(entry_extractor(&find_by_mal_id(1, "animego").unwrap()), "animego");
        assert_eq!(entry_extractor(&find_by_mal_id(1, "other").unwrap()), "animevost");
        save(&item("a"), "animego", &mal(2));
        assert_eq!(read().len(), 2);
        assert_eq!(mal_id(&get("animego", &item_key(&item("a"))).unwrap()), Some(2));
        assert!(find_by_mal_id(3, "animego").is_none());
    }

    #[test]
    fn title_hints() {
        let data = json!({"rus_name": "Имя", "name": "Romaji", "other_titles": ["One", 5, "Two / Three"],
            "remote_ids": {"myanimelist_id": "42"}});
        let item = Item::new(ItemKind::Search, "Имя / Name", "", "").with("data", data);
        let (id, titles) = hints(&[&item]);
        assert_eq!(id, Some(42));
        assert_eq!(titles, ["Romaji", "One", "Two / Three", "Two", "Three", "Имя / Name", "Имя", "Name"]);
    }

    #[test]
    fn matching() {
        let anime = |title: &str| MalAnime { title: title.into(), ..Default::default() };
        let found = exact_match(vec![anime("Dr. Stone 2"), anime("Dr. STONE")], &["dr stone".into(), "!".into()]);
        assert_eq!(found.unwrap().title, "Dr. STONE");
        assert!(exact_match(vec![anime("...")], &["!".into()]).is_none());
    }

    #[test]
    fn progress() {
        let update = |status: Option<(&str, i64, bool)>, total, episode| {
            let list_status = status.map(|(status, watched, is_rewatching)| ListStatus {
                status: status.into(),
                num_episodes_watched: watched,
                is_rewatching,
                score: 0,
            });
            watched_update(&MalAnime { num_episodes: total, list_status, ..Default::default() }, episode)
        };
        let watched = |n, status: Option<&str>| ListUpdate {
            num_watched_episodes: Some(n),
            status: status.map(Into::into),
            ..Default::default()
        };
        assert_eq!(update(None, 12, 1), watched(1, Some("watching")));
        assert_eq!(update(Some(("watching", 3, false)), 12, 4), watched(4, None));
        assert!(update(Some(("watching", 3, false)), 12, 2).is_empty());
        assert_eq!(update(Some(("watching", 11, false)), 12, 12), watched(12, Some("completed")));
        assert!(update(Some(("completed", 12, false)), 12, 5).is_empty());
        let rewatched = ListUpdate { is_rewatching: Some(false), ..watched(12, Some("completed")) };
        assert_eq!(update(Some(("completed", 3, true)), 12, 12), rewatched);
        assert!(update(None, 12, 13).is_empty() && update(None, 12, 0).is_empty());
    }
}
