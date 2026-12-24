//! A source for the tests: titles, episodes and players without the network.

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::{Result, bail};
use async_trait::async_trait;

use super::Extractor;
use crate::common::http::Http;
use crate::common::model::{Anime, Episode, Item, ItemKind, Source, Video};

pub struct Fake(&'static str);

pub static FAKE: Fake = Fake("fake");
/// Another site with the same titles under their original names.
pub static OTHER: Fake = Fake("other");

static REQUESTS: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);

/// How many times the videos of the source url were asked for.
pub fn requests(source: &Source) -> usize {
    REQUESTS.lock().unwrap().as_ref().and_then(|r| r.get(&source.url).copied()).unwrap_or(0)
}

pub fn item(title: &str) -> Item {
    Item::new(ItemKind::Search, title, "", format!("/{title}"))
}

pub fn anime(title: &str) -> Anime {
    Anime { title: title.into(), description: format!("About {title}"), ..Default::default() }
}

pub fn episode(ordinal: i64) -> Episode {
    Episode { title: format!("Episode {ordinal}"), ordinal, extra: Default::default() }
}

pub fn source(ordinal: i64, title: &str) -> Source {
    Source::new(title, format!("https://{}.test/{ordinal}", title.to_lowercase().replace(' ', "-")))
}

#[async_trait]
impl Extractor for Fake {
    fn name(&self) -> &'static str {
        self.0
    }

    fn base_url(&self) -> &'static str {
        "https://fake.test"
    }

    /// "none" finds nothing, "error" fails.
    async fn search(&self, _http: &Http, query: &str) -> Result<Vec<Item>> {
        match query {
            "none" => Ok(Vec::new()),
            "error" => bail!("the site is down"),
            _ => Ok(vec![item(query), item(&format!("{query} 2"))]),
        }
    }

    async fn ongoing(&self, _http: &Http) -> Result<Vec<Item>> {
        Ok(["Airing [1-3 из 12]", "Soon (анонс)", "Another [1-5 из 12]"].map(item).into())
    }

    async fn anime(&self, _http: &Http, item: &Item) -> Result<Anime> {
        if item.title == "error" {
            bail!("no such page");
        }
        Ok(anime(&item.title))
    }

    /// Episodes 1-6 and a leaked 12.
    async fn episodes(&self, _http: &Http, _anime: &Anime) -> Result<Vec<Episode>> {
        Ok((1..=6).chain([12]).map(episode).collect())
    }

    async fn sources(&self, _http: &Http, episode: &Episode) -> Result<Vec<Source>> {
        let n = episode.ordinal;
        let mut sources = vec![source(n, "Other"), source(n, "Субтитры")];
        if n <= 5 {
            sources.insert(0, source(n, "Dub"));
        }
        if self.0 == "other" {
            sources = vec![source(n, "Eng Sub")];
        }
        Ok(sources)
    }

    async fn videos(&self, _http: &Http, source: &Source) -> Result<Vec<Video>> {
        *REQUESTS.lock().unwrap().get_or_insert_default().entry(source.url.clone()).or_insert(0) += 1;
        match source.title.as_str() {
            "Broken" => bail!("down"),
            "Empty" => Ok(Vec::new()),
            _ => Ok([480, 1080].map(|q| Video::new("mp4", q, format!("{}-{q}.mp4", source.url))).into()),
        }
    }
}
