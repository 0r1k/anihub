//! AnimeVost, by its API (<https://api.animevost.org/v1>).

use std::time::Duration;

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde_json::Value;

use super::Extractor;
use crate::common::http::{Http, Request};
use crate::common::model::{Anime, Episode, Extra, Item, ItemKind, Source, Video, text};

const BASE_URL: &str = "https://api.animevost.org/v1/";
const ONGOING_LIMIT: &str = "20";

pub struct Animevost;

/// Nothing found is an error of this API (404 or `{"error": ...}`): `Null` then.
async fn answer(request: Request<'_>) -> Result<Value> {
    let response = request.send().await?;
    if response.status.as_u16() == 404 {
        return Ok(Value::Null);
    }
    if !response.status.is_success() {
        return Err(anyhow!("animevost returns code {}", response.status.as_u16()));
    }
    let answer: Value = response.json()?;
    Ok(if answer.get("error").is_some() { Value::Null } else { answer })
}

fn items(kind: ItemKind, mut answer: Value) -> Vec<Item> {
    let Value::Array(found) = answer["data"].take() else { return Vec::new() };
    found
        .into_iter()
        .map(|data| Item::new(kind, text(&data["title"]), text(&data["urlImagePreview"]), "_").with("data", data))
        .collect()
}

#[async_trait]
impl Extractor for Animevost {
    fn name(&self) -> &'static str {
        "animevost"
    }

    fn base_url(&self) -> &'static str {
        BASE_URL
    }

    async fn search(&self, http: &Http, query: &str) -> Result<Vec<Item>> {
        let request = http.post(format!("{BASE_URL}search")).form(&[("name", query)]);
        Ok(items(ItemKind::Search, answer(request).await?))
    }

    async fn ongoing(&self, http: &Http) -> Result<Vec<Item>> {
        let request = http.get(format!("{BASE_URL}last")).query(&[("page", "1"), ("quantity", ONGOING_LIMIT)]);
        Ok(items(ItemKind::Ongoing, answer(request).await?))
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
        let Value::Array(found) = answer(http.post(format!("{BASE_URL}playlist")).form(&[("id", id)])).await? else {
            return Ok(Vec::new());
        };
        let episodes = found.into_iter().zip(1..).map(|(data, ordinal)| {
            let title = text(&data["name"]);
            let mut extra = Extra::new();
            extra.insert("data".into(), data);
            Episode { title, ordinal, extra }
        });
        Ok(episodes.collect())
    }

    async fn sources(&self, _http: &Http, episode: &Episode) -> Result<Vec<Source>> {
        let mut source = Source::new("Animevost", "https://api.animevost.org");
        for key in ["hd", "std"] {
            source.extra.insert(key.into(), episode.extra["data"][key].clone());
        }
        Ok(vec![source])
    }

    async fn videos(&self, http: &Http, source: &Source) -> Result<Vec<Video>> {
        let link = |key: &str| source.extra.get(key).map(text).filter(|u| !u.is_empty());
        // the history of the Python versions does not keep the links
        let std =
            link("std").ok_or_else(|| anyhow!("no saved video links, open the title and choose the episode again"))?;
        let mut videos = vec![Video::new("mp4", 480, std)];
        // the link is given even if there is no HD video
        if let Some(hd) = link("hd") {
            let probe = http.head(&hd).timeout(Duration::from_secs(5)).ok();
            if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_secs(6), probe).await {
                videos.push(Video::new("mp4", 720, hd));
            }
        }
        Ok(videos)
    }
}
