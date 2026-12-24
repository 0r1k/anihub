//! What the sources give: titles, episodes, players and videos.
//!
//! `extra` keeps the data a source needs for its next request (ids, the raw answer of its API). It is JSON, so
//! titles and players are written to the history and MyAnimeList links as they are and restored from there.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

pub type Extra = Map<String, Value>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemKind {
    Search,
    Ongoing,
}

impl ItemKind {
    /// The name in the saved files.
    pub fn name(self) -> &'static str {
        match self {
            Self::Search => "Search",
            Self::Ongoing => "Ongoing",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "Search" => Some(Self::Search),
            "Ongoing" => Some(Self::Ongoing),
            _ => None,
        }
    }
}

/// A title in the search results or the ongoing list.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub kind: ItemKind,
    pub title: String,
    pub thumbnail: String,
    pub url: String,
    pub extra: Extra,
}

impl Item {
    pub fn new(kind: ItemKind, title: impl Into<String>, thumbnail: impl Into<String>, url: impl Into<String>) -> Self {
        Self { kind, title: title.into(), thumbnail: thumbnail.into(), url: url.into(), extra: Extra::new() }
    }

    pub fn with(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.extra.insert(key.into(), value.into());
        self
    }

    /// The raw data of the site.
    pub fn data(&self) -> &Value {
        self.extra.get("data").unwrap_or(&Value::Null)
    }
}

/// A title page.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Anime {
    pub title: String,
    pub thumbnail: String,
    pub description: String,
    pub extra: Extra,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Episode {
    pub title: String,
    pub ordinal: i64,
    pub extra: Extra,
}

/// A player with a dub or subtitles of an episode.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    pub title: String,
    pub url: String,
    pub extra: Extra,
}

impl Source {
    pub fn new(title: impl Into<String>, url: impl Into<String>) -> Self {
        Self { title: title.into(), url: url.into(), extra: Extra::new() }
    }

    /// The same dub in the same player: how the next episodes are matched.
    pub fn same_player(&self, other: &Source) -> bool {
        self.title == other.title && super::utils::netloc(&self.url) == super::utils::netloc(&other.url)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Video {
    /// m3u8, mp4, mpd, webm, audio
    pub kind: String,
    pub quality: i64,
    pub url: String,
    pub headers: BTreeMap<String, String>,
}

impl Video {
    pub fn new(kind: &str, quality: i64, url: impl Into<String>) -> Self {
        Self { kind: kind.into(), quality, url: url.into(), headers: BTreeMap::new() }
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }
}

/// The video of the quality, or of the closest one.
pub fn video_by_quality(videos: &[Video], quality: i64) -> Option<&Video> {
    videos.iter().min_by_key(|v| (v.quality - quality).abs())
}

/// A JSON value as text: strings as they are, numbers as printed, "" for the rest.
pub fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

/// An integer given as a number or as text.
pub fn int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closest_quality() {
        let videos: Vec<Video> = [1080, 720, 480].map(|q| Video::new("mp4", q, "")).into();
        for (wanted, got) in [(1080, 1080), (2160, 1080), (720, 720), (144, 480)] {
            assert_eq!(video_by_quality(&videos, wanted).unwrap().quality, got);
        }
        assert!(video_by_quality(&[], 1).is_none());
    }
}
