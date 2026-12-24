//! AniLibria (AniLiberty), by its public API (<https://aniliberty.top/api/docs/v1>).

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde_json::Value;

use super::Extractor;
use crate::common::http::Http;
use crate::common::model::{Anime, Episode, Extra, Item, ItemKind, Source, Video, int, text};

const BASE_URL: &str = "https://aniliberty.top/api/v1";
const QUALITIES: [(&str, i64); 3] = [("hls_480", 480), ("hls_720", 720), ("hls_1080", 1080)];

pub struct Anilibria;

async fn catalog(http: &Http, kind: ItemKind, params: &[(&str, &str)]) -> Result<Vec<Item>> {
    let request = http.get(format!("{BASE_URL}/anime/catalog/releases")).header("Accept", "application/json");
    let mut answer: Value = request.query(params).json().await?;
    let Value::Array(found) = answer["data"].take() else { return Ok(Vec::new()) };
    Ok(found
        .into_iter()
        // the site gives no pages of the titles: told apart by the id
        .map(|data| {
            Item::new(kind, text(&data["name"]["main"]), text(&data["poster"]["thumbnail"]), "_").with("data", data)
        })
        .collect())
}

#[async_trait]
impl Extractor for Anilibria {
    fn name(&self) -> &'static str {
        "anilibria"
    }

    fn base_url(&self) -> &'static str {
        BASE_URL
    }

    async fn search(&self, http: &Http, query: &str) -> Result<Vec<Item>> {
        catalog(http, ItemKind::Search, &[("f[search]", query)]).await
    }

    async fn ongoing(&self, http: &Http) -> Result<Vec<Item>> {
        catalog(http, ItemKind::Ongoing, &[]).await
    }

    async fn anime(&self, _http: &Http, item: &Item) -> Result<Anime> {
        Ok(Anime {
            title: item.title.clone(),
            thumbnail: item.thumbnail.clone(),
            description: text(&item.data()["description"]),
            extra: item.extra.clone(),
        })
    }

    async fn episodes(&self, http: &Http, anime: &Anime) -> Result<Vec<Episode>> {
        let id = text(&anime.extra["data"]["id"]);
        let request = http.get(format!("{BASE_URL}/anime/releases/{id}")).header("Accept", "application/json");
        let mut answer: Value = request.json().await?;
        let Value::Array(found) = answer["episodes"].take() else { return Ok(Vec::new()) };
        let episodes = found.into_iter().filter_map(|data| {
            let name = text(&data["name"]);
            let ordinal = int(&data["ordinal"])?;
            let mut extra = Extra::new();
            extra.insert("data".into(), data);
            Some(Episode { title: if name.is_empty() { "Episode".into() } else { name }, ordinal, extra })
        });
        Ok(episodes.collect())
    }

    async fn sources(&self, _http: &Http, episode: &Episode) -> Result<Vec<Source>> {
        let mut source = Source::new("Aniliberty", "_");
        for (key, _) in QUALITIES {
            source.extra.insert(key.into(), episode.extra["data"][key].clone());
        }
        Ok(vec![source])
    }

    async fn videos(&self, _http: &Http, source: &Source) -> Result<Vec<Video>> {
        // the history of the Python versions does not keep the links
        if !source.extra.contains_key(QUALITIES[0].0) {
            return Err(anyhow!("no saved video links, open the title and choose the episode again"));
        }
        let videos = QUALITIES.iter().filter_map(|(key, quality)| {
            let url = source.extra.get(*key).and_then(Value::as_str).filter(|u| !u.is_empty())?;
            Some(Video::new("m3u8", *quality, url))
        });
        Ok(videos.collect())
    }
}
