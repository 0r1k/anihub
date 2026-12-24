//! Ongoing list status: already airing, only announced or finished.
//!
//! Every site reports it differently (or not at all):
//!
//! - yummy-anime: data.episodes.aired == 0 for announced titles, data.episodes.next_date is the first episode date
//! - dreamcast: data.series is the aired episodes count
//! - animevost: "[1-3 из 12+]" in the title, "анонс" for announcements
//! - hdrezka: "2 сезон, 3 серия" or "Завершен (все серии)" in the title
//! - anitube: data.episodes_text "3 з 12 (24 хв.)" (0 aired: announced, all aired: finished), data.added for releases
//! - animego, anilibria, sameband: everything in the list is airing
//!
//! A title without any marker is airing: the site lists it as ongoing.

use std::sync::LazyLock;

use chrono::{DateTime, Local, Utc};
use regex::Regex;
use serde_json::Value;

use super::i18n::{t, tr};
use super::label::{DIM, Label, PLAIN};
use crate::common::history::Watched;
use crate::common::model::{Item, text};
use crate::common::ongoing_state::{LastEpisode, Release};
use crate::common::utils::now;
use crate::extractors;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Airing,
    Announced,
    Finished,
}

/// The filters of the ongoing tab: their names in the settings and labels.
pub const FILTERS: [(&str, &str); 3] = [("all", "All"), ("airing", "Airing"), ("announced", "Announced")];

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

static ANNOUNCED_TITLE: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)\bанонс"));
static FINISHED_TITLE: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)\bзавершен"));
/// animevost: "[1-3 из 12+]", "[1 из 12]"
static VOST_EPISODES: LazyLock<Regex> = LazyLock::new(|| regex(r"\[(?:\d+-)?(\d+) из"));
/// hdrezka: "2 сезон, 3 серия"
static REZKA_EPISODE: LazyLock<Regex> = LazyLock::new(|| regex(r"(\d+) серия"));
/// anitube: "3 з 12 (24 хв.)", "4 з ХХ"
static UA_EPISODES: LazyLock<Regex> = LazyLock::new(|| regex(r"^\s*(\d+)\s*з\s*(\d+)?"));
/// A title updated less than this ago is marked as new.
pub const NEW_FOR: f64 = 7.0 * DAY;
const HOUR: f64 = 3600.0;
const DAY: f64 = 24.0 * HOUR;

/// (aired, total) of anitube.
fn ua_episodes(item: &Item) -> Option<(i64, Option<i64>)> {
    let found = UA_EPISODES.captures(item.data()["episodes_text"].as_str()?)?;
    Some((found[1].parse().ok()?, found.get(2).and_then(|t| t.as_str().parse().ok())))
}

pub fn status(item: &Item) -> Status {
    if ANNOUNCED_TITLE.is_match(&item.title) {
        return Status::Announced;
    }
    if FINISHED_TITLE.is_match(&item.title) {
        return Status::Finished;
    }
    let data = item.data();
    if data["episodes"]["aired"] == 0 || data["series"] == 0 {
        return Status::Announced;
    }
    match ua_episodes(item) {
        Some((0, _)) => Status::Announced,
        Some((aired, Some(total))) if aired >= total => Status::Finished,
        _ => Status::Airing,
    }
}

/// A whole number, also as text.
fn number(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// The last episode out, None: the list of the site has no numbers.
///
/// `single`: the number of one episode (a leaked one can come after a gap), otherwise the count of the episodes
/// out, which has no gaps. A new dub or subtitles of an episode do not change it.
pub fn last_episode(item: &Item) -> Option<LastEpisode> {
    let data = item.data();
    let of_title = |pattern: &Regex| pattern.captures(&item.title)?[1].parse().ok();
    // yummy-anime, dreamcast; anitube: "3 з 12 (24 хв.)", the "added" text changes with every dub
    let count = number(&data["episodes"]["aired"])
        .or_else(|| number(&data["series"]))
        .or_else(|| ua_episodes(item).map(|(aired, _)| aired));
    if let Some(number) = count {
        return Some(LastEpisode { number, single: false });
    }
    // animego: an entry per episode, its dubs in one
    if let Some(number) = item.extra.get("episode").and_then(number) {
        return Some(LastEpisode { number, single: true });
    }
    if let Some(number) = of_title(&VOST_EPISODES) {
        return Some(LastEpisode { number, single: false });
    }
    of_title(&REZKA_EPISODE).map(|number| LastEpisode { number, single: true })
}

/// What changes in the list item of a site without episode numbers (see `last_episode`) on a release.
pub fn mark(item: &Item) -> String {
    let data = item.data();
    // anilibria: time of the last released episode; anitube without the episodes text: "Додано 4 СУБ (Morys)"
    for (name, value) in [("fresh", &data["fresh_at"]), ("added", &data["added"])] {
        let value = text(value);
        if !value.is_empty() {
            return format!("{name}:{value}");
        }
    }
    format!("str:{}", extractors::label(item))
}

/// A new episode came out lately and it was not watched in anihub (`watched`, None: never watched).
pub fn is_new(release: Option<&Release>, now: f64, watched: Option<&Watched>) -> bool {
    let Some(release) = release.filter(|r| r.updated_at > 0.0 && now - r.updated_at < NEW_FOR) else { return false };
    let Some(watched) = watched else { return true };
    match (release.episode, watched.episode) {
        (Some(released), Some(watched)) => released > watched,
        // the episode numbers are unknown: new if it came out after the title was watched
        _ => watched.at.is_none_or(|at| at < release.updated_at),
    }
}

pub fn ago(seconds: f64) -> String {
    if seconds < HOUR {
        tr!("{count} min ago", count = ((seconds / 60.0) as i64).max(1))
    } else if seconds < DAY {
        tr!("{count} h ago", count = (seconds / HOUR) as i64)
    } else {
        tr!("{count} d ago", count = (seconds / DAY) as i64)
    }
}

/// The first episode date of an announced title, if the site knows it.
fn premiere(item: &Item) -> Option<DateTime<Utc>> {
    let timestamp = item.data()["episodes"]["next_date"].as_f64().filter(|t| *t > 0.0)?;
    DateTime::from_timestamp(timestamp as i64, 0)
}

/// `release`: the last new episode of the title, `watched`: the title in the history of anihub.
pub fn label(item: &Item, release: Option<&Release>, now: f64, watched: Option<&Watched>) -> Label {
    let mut label = Label::default();
    let announced = status(item) == Status::Announced;
    let new = release.filter(|r| is_new(Some(r), now, watched));
    if new.is_some() {
        label = label.badge(t("NEW"));
    }
    if announced {
        label = label.badge(t("ANNOUNCED"));
    }
    label = label.add(extractors::label(item), PLAIN);
    if let Some(date) = premiere(item).filter(|_| announced) {
        let day = date.with_timezone(&Local).format("%d.%m.%Y");
        // yummy-anime counts translated episodes: the premiere can be over while the site has none yet
        let text = if date <= Utc::now() {
            tr!("premiered {date}, no episodes on the site yet", date = day)
        } else {
            tr!("from {date}", date = day)
        };
        label = label.add(format!(" · {text}"), DIM);
    }
    if let Some(release) = new {
        label = label.add(format!(" · {}", new_episode(release.updated_at, now)), DIM);
    }
    label
}

pub fn new_episode(updated_at: f64, now: f64) -> String {
    tr!("new episode {ago}", ago = ago(now - updated_at))
}

pub fn matches(item: &Item, filter: &str) -> bool {
    match filter {
        "airing" => status(item) == Status::Airing,
        "announced" => status(item) == Status::Announced,
        _ => true,
    }
}

/// When the title was added to MAL: "5 h ago" for the last month, then the date.
pub fn added(at: f64) -> String {
    let seconds = now() - at;
    if seconds < 30.0 * DAY {
        return ago(seconds);
    }
    let date = DateTime::from_timestamp(at as i64, 0).unwrap_or_default();
    date.with_timezone(&Local).format("%Y-%m-%d").to_string()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::common::model::ItemKind;

    fn item(title: &str, data: Value) -> Item {
        Item::new(ItemKind::Ongoing, title, "", "").with("data", data)
    }

    #[test]
    fn statuses() {
        for (item, expected, last) in [
            (item("A [1-3 из 12+]", json!({})), Status::Airing, Some((3, false))),
            (item("A (Анонс)", json!({})), Status::Announced, None),
            (item("Завершен (все серии)", json!({})), Status::Finished, None),
            (item("A 2 сезон, 3 серия", json!({})), Status::Airing, Some((3, true))),
            (item("A", json!({"episodes": {"aired": 0}})), Status::Announced, Some((0, false))),
            (item("A", json!({"series": "4"})), Status::Airing, Some((4, false))),
            (item("A", json!({"episodes_text": "3 з 12 (24 хв.)"})), Status::Airing, Some((3, false))),
            (item("A", json!({"episodes_text": "12 з 12"})), Status::Finished, Some((12, false))),
            (item("A", json!({"episodes_text": "4 з ХХ"})), Status::Airing, Some((4, false))),
            (item("A", json!({})).with("episode", "5"), Status::Airing, Some((5, true))),
        ] {
            assert_eq!(status(&item), expected, "{item:?}");
            assert_eq!(last_episode(&item).map(|e| (e.number, e.single)), last, "{item:?}");
        }
        assert_eq!(mark(&item("A", json!({"fresh_at": "x"}))), "fresh:x");
        assert_eq!(mark(&item("A", json!({}))), "str:A");
    }

    #[test]
    fn new_titles() {
        let release = |episode| Release { updated_at: 1000.0, episode };
        let watched = |episode, at| Watched { episode, at };
        let new = |release: Release, watched: Option<Watched>| is_new(Some(&release), 2000.0, watched.as_ref());
        assert!(new(release(Some(3)), None));
        assert!(new(release(Some(3)), Some(watched(Some(2), Some(1500.0)))));
        assert!(!new(release(Some(3)), Some(watched(Some(3), None))));
        assert!(!new(release(None), Some(watched(Some(3), Some(1500.0)))));
        assert!(!is_new(Some(&release(None)), 1000.0 + NEW_FOR, None) && !is_new(None, 0.0, None));
    }

    #[test]
    fn labels() {
        let soon = item("A", json!({"episodes": {"aired": 0, "next_date": 86400}}));
        let text = label(&soon, None, 0.0, None).plain();
        assert!(text.starts_with(" ANNOUNCED  A · premiered "), "{text}");
        let release = Release { updated_at: 10.0, episode: None };
        assert_eq!(label(&item("B", json!({})), Some(&release), 7210.0, None).plain(), " NEW  B · new episode 2 h ago");
    }
}
