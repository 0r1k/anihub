//! Watch history, stored as a JSON list (newest first) in the user data dir.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Map, Value, json};

use super::config::history_path;
use super::model::{Extra, Item, ItemKind, Source, int, text};
use super::sanitizer::sanitize_filename;
use super::storage;
use super::utils::now;

pub const HISTORY_LIMIT: usize = 50;
pub type Entry = Map<String, Value>;

/// The last write failed: the player saves the position every few seconds, one warning per failure is enough.
static WRITE_FAILED: AtomicBool = AtomicBool::new(false);

/// History entries, newest first. A broken file is moved aside (see storage), not overwritten by the next write.
pub fn read() -> Vec<Entry> {
    let entries: Vec<Value> = storage::read_json(&history_path()).unwrap_or_default();
    entries
        .into_iter()
        .filter_map(|e| match e {
            Value::Object(entry) => Some(entry),
            _ => None,
        })
        .collect()
}

/// A failure (no space, no permission) is logged, not returned: the history must not stop the playback.
fn write(entries: &[Entry]) {
    match storage::write_json(&history_path(), &entries, storage::PRETTY) {
        Ok(()) => WRITE_FAILED.store(false, Ordering::Relaxed),
        Err(e) => {
            if !WRITE_FAILED.swap(true, Ordering::Relaxed) {
                log::warn!("failed to save the history: {e}");
            }
        }
    }
}

/// A title as JSON, see `restore_item`.
pub fn serialize_item(item: &Item, extractor: &str) -> Entry {
    let value = json!({
        "extractor_name": extractor,
        "type": item.kind.name(),
        "data": {"title": item.title, "thumbnail": item.thumbnail, "url": item.url, "data": item.extra},
    });
    match value {
        Value::Object(entry) => entry,
        _ => unreachable!(),
    }
}

/// Sites without title pages (anilibria, animevost) give every title the url "_": the site id tells them apart.
fn key(url: &str, data: &Value) -> String {
    if !matches!(url, "" | "_") {
        return url.into();
    }
    let id = [&data["id"], &data["alias"]].into_iter().map(text).find(|v| !v.is_empty() && v != "0");
    id.map_or_else(|| url.into(), |id| format!("{url}#{id}"))
}

/// What tells the title apart from the others of its site: the url, or the id if the site gives no urls.
pub fn item_key(item: &Item) -> String {
    key(&item.url, item.data())
}

/// `item_key` of a saved title.
pub fn entry_key(entry: &Entry) -> String {
    let data = entry.get("data").unwrap_or(&Value::Null);
    key(data["url"].as_str().unwrap_or_default(), &data["data"]["data"])
}

pub fn entry_title(entry: &Entry) -> &str {
    entry.get("data").and_then(|d| d["title"].as_str()).unwrap_or_default()
}

pub fn entry_extractor(entry: &Entry) -> &str {
    entry.get("extractor_name").and_then(Value::as_str).unwrap_or_default()
}

pub fn entry_episode(entry: &Entry) -> &str {
    entry.get("episode").and_then(Value::as_str).unwrap_or_default()
}

fn serialize_source(episode_title: &str, source: &Source, ordinal: Option<i64>) -> Value {
    json!({
        "episode_title": episode_title,
        // episode number, used to track progress on MyAnimeList after resume
        "ordinal": ordinal,
        "title": source.title,
        "url": source.url,
        "data": source.extra,
    })
}

/// Put the title on top of the history (deduplicated by title). Without an episode: `append_source` adds them.
pub fn save(item: &Item, extractor: &str, episode: Option<(&str, &Source, i64)>) {
    let mut entry = serialize_item(item, extractor);
    entry.insert("episode".into(), episode.map_or("Unknown", |(title, ..)| title).into());
    entry.insert("time".into(), Value::Null);
    // when the title was watched the last time: a release after it is NEW in the History tab
    entry.insert("watched_at".into(), now().into());
    let sources: Vec<Value> =
        episode.map(|(title, source, ordinal)| serialize_source(title, source, Some(ordinal))).into_iter().collect();
    entry.insert("source".into(), sources.into());
    let mut entries = read();
    entries.retain(|e| entry_title(e) != item.title);
    entries.insert(0, entry);
    entries.truncate(HISTORY_LIMIT);
    write(&entries);
}

/// Change a field of the last (currently watched) entry.
pub fn update_last(field: &str, value: Value) {
    let mut entries = read();
    if let Some(entry) = entries.first_mut() {
        entry.insert(field.into(), value);
        write(&entries);
    }
}

/// Remember a source of the last (currently watched) entry for resume.
pub fn append_source(episode_title: &str, source: &Source, ordinal: Option<i64>) {
    let mut entries = read();
    let Some(entry) = entries.first_mut() else { return };
    let new = serialize_source(episode_title, source, ordinal);
    match entry.get_mut("source") {
        Some(Value::Array(sources)) => sources.push(new),
        _ => {
            entry.insert("source".into(), json!([new]));
        }
    }
    write(&entries);
}

/// Make the entry the last watched one (playback progress is written into the first entry).
pub fn move_to_top(entry: &Entry) {
    let mut entries = read();
    entries.retain(|e| e != entry);
    let mut entry = entry.clone();
    entry.insert("watched_at".into(), now().into());
    entries.insert(0, entry);
    write(&entries);
}

pub fn delete(entry: &Entry) {
    let mut entries = read();
    entries.retain(|e| e != entry);
    write(&entries);
}

/// The title of `serialize_item` (or a history entry). None: broken, or of a removed source.
pub fn restore_item(entry: &Entry) -> Option<Item> {
    if !crate::extractors::exists(entry_extractor(entry)) {
        return None;
    }
    let data = entry.get("data")?;
    Some(Item {
        kind: ItemKind::from_name(entry.get("type")?.as_str()?)?,
        title: data["title"].as_str()?.into(),
        thumbnail: data["thumbnail"].as_str().unwrap_or_default().into(),
        url: data["url"].as_str().unwrap_or_default().into(),
        extra: data["data"].as_object().cloned().unwrap_or_default(),
    })
}

/// Entries with their titles. Broken ones are skipped.
pub fn load() -> Vec<(Entry, Item)> {
    read()
        .into_iter()
        .filter_map(|entry| match restore_item(&entry) {
            Some(item) => Some((entry, item)),
            None => {
                log::warn!("skip broken history entry: {:?}", entry_title(&entry));
                None
            }
        })
        .collect()
}

/// The saved source of the episode.
///
/// Before 8.3 the player wrote the episode title into the history sanitized as a file name ("2: Наследие" as
/// "2- Наследие"), while the sources keep the title as it is: such entries are matched by the sanitized title.
fn saved_source<'a>(entry: &'a Entry, episode_title: &str) -> Option<&'a Value> {
    let sources = entry.get("source")?.as_array()?;
    let title = |s: &Value| s["episode_title"].as_str().unwrap_or_default().to_string();
    let exact = sources.iter().find(|s| s.is_object() && title(s) == episode_title);
    exact.or_else(|| sources.iter().find(|s| s.is_object() && sanitize_filename(&title(s)) == episode_title))
}

/// Episode number of the history entry episode, if it was saved.
pub fn episode_ordinal(entry: &Entry, episode_title: &str) -> Option<i64> {
    int(&saved_source(entry, episode_title)?["ordinal"])
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Watched {
    /// The number of the last episode watched (started), None: unknown (saved before 7.1).
    pub episode: Option<i64>,
    /// When the title was watched the last time, None: unknown (saved before 9.0).
    pub at: Option<f64>,
}

pub fn watched(entry: &Entry) -> Watched {
    Watched {
        episode: episode_ordinal(entry, entry_episode(entry)),
        at: entry.get("watched_at").and_then(Value::as_f64),
    }
}

/// `watched` of the titles in the history by (extractor name, `item_key`).
pub fn watched_titles() -> HashMap<(String, String), Watched> {
    // the newest entry wins
    read().iter().rev().map(|e| ((entry_extractor(e).into(), entry_key(e)), watched(e))).collect()
}

/// The source of the episode from a history entry, the last one if the episode has none.
pub fn load_source(entry: &Entry, episode_title: &str) -> Option<Source> {
    let last = || entry.get("source")?.as_array()?.last();
    let saved = saved_source(entry, episode_title).or_else(last)?;
    let extra: Extra = saved["data"].as_object().cloned().unwrap_or_default();
    Some(Source {
        title: saved["title"].as_str()?.into(),
        url: saved["url"].as_str().unwrap_or_default().into(),
        extra,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(title: &str, url: &str) -> Item {
        Item::new(ItemKind::Search, title, "thumb", url).with("data", json!({"id": 7, "alias": "x"}))
    }

    #[test]
    fn saves_and_restores() {
        let source = Source::new("Dub", "https://kodik.info/1");
        save(&item("A", "/a"), "animego", Some(("1 One", &source, 1)));
        save(&item("B", "/b"), "animego", Some(("1 One", &source, 1)));
        save(&item("A", "/a"), "animego", Some(("2 Two", &source, 2)));
        let entries = load();
        assert_eq!(entries.iter().map(|(_, i)| i.title.as_str()).collect::<Vec<_>>(), ["A", "B"]);
        assert_eq!(entries[0].1, item("A", "/a"));
        assert_eq!(watched(&entries[0].0).episode, Some(2));
        append_source("3 Three", &Source::new("Dub", "u3"), Some(3));
        update_last("episode", "3 Three".into());
        update_last("time", 90.into());
        let entry = &read()[0];
        assert_eq!(watched(entry).episode, Some(3));
        assert_eq!(load_source(entry, "3 Three").unwrap().url, "u3");
        assert_eq!(load_source(entry, "unknown").unwrap().url, "u3");
        move_to_top(&read()[1]);
        assert_eq!(entry_title(&read()[0]), "B");
        delete(&read()[0]);
        assert_eq!(read().len(), 1);
        write(&[]);
        assert!(read().is_empty());
    }

    #[test]
    fn limit() {
        for i in 0..HISTORY_LIMIT + 5 {
            save(&item(&i.to_string(), "/a"), "animego", None);
        }
        assert_eq!(read().len(), HISTORY_LIMIT);
    }

    #[test]
    fn keys() {
        assert_eq!(item_key(&item("A", "/a")), "/a");
        assert_eq!(item_key(&item("A", "_")), "_#7");
        assert_eq!(entry_key(&serialize_item(&item("A", "_"), "anilibria")), "_#7");
        assert_eq!(item_key(&Item::new(ItemKind::Ongoing, "A", "", "_")), "_");
    }

    #[test]
    fn python_entries_are_read() {
        let old = r#"[{"extractor_name": "animego", "type": "Ongoing", "data": {"title": "T", "thumbnail": "p",
            "url": "/anime/t-1", "data": {"episode": "3", "dub": "X"}}, "episode": "2- Наследие", "time": 5,
            "source": [{"episode_title": "2: Наследие", "ordinal": 2, "title": "X", "url": "u", "data": {}}]},
            {"extractor_name": "gone", "type": "Search", "data": {"title": "?"}}, 5]"#;
        std::fs::write(history_path(), old).unwrap();
        let entries = load();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].1.extra["dub"], "X");
        assert_eq!(watched(&entries[0].0), Watched { episode: Some(2), at: None });
    }
}
