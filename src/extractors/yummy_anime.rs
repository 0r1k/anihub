//! YummyAnime, by its public API (<https://yummy-anime.ru/api/swagger>).

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde_json::{Map, Value};

use super::Extractor;
use super::html::{attr, https, must_find, one, parse};
use super::players;
use crate::common::http::Http;
use crate::common::model::{Anime, Episode, Extra, Item, ItemKind, Source, Video, int, text};
use crate::common::utils::netloc;

const BASE_URL: &str = "https://site.yummyani.me";
const API: &str = "https://api.yani.tv";
const SEARCH_LIMIT: &str = "20";

pub struct YummyAnime;

fn item(kind: ItemKind, data: Value) -> Item {
    let url = format!("{BASE_URL}/catalog/item/{}", text(&data["anime_url"]));
    Item::new(kind, text(&data["title"]), poster(&data), url).with("data", data)
}

fn poster(data: &Value) -> String {
    https(&text(&data["poster"]["medium"]))
}

fn anime(data: Value) -> Anime {
    let (title, thumbnail, description) = (text(&data["title"]), poster(&data), text(&data["description"]));
    let mut extra = Extra::new();
    extra.insert("data".into(), data);
    Anime { title, thumbnail, description, extra }
}

fn list(mut answer: Value) -> Vec<Value> {
    match answer["response"].take() {
        Value::Array(list) => list,
        _ => Vec::new(),
    }
}

async fn api(http: &Http, path: &str, params: &[(&str, &str)]) -> Result<Vec<Value>> {
    let request = http.get(format!("{API}{path}")).header("Accept", "application/json").query(params);
    let answer: Value = request.json().await?;
    if let Some(error) = answer.get("error").filter(|e| !e.is_null()) {
        return Err(anyhow!("yummy-anime: {}", text(error)));
    }
    Ok(list(answer))
}

/// An entry per dub and player: grouped by the episode number, in the site order.
fn parse_episodes(videos: Vec<Value>) -> Vec<Episode> {
    let mut episodes: Vec<Episode> = Vec::new();
    for video in videos {
        // not supported: its links are too well hidden
        if text(&video["iframe_url"]).contains("alloha") {
            continue;
        }
        let number = text(&video["number"]);
        let Some(ordinal) = int(&video["number"]).or_else(|| number.parse::<f64>().ok().map(|n| n as i64)) else {
            continue;
        };
        if let Some(Value::Array(known)) =
            episodes.iter_mut().find(|e| e.extra["number"] == number.as_str()).map(|e| &mut e.extra["data"])
        {
            known.push(video);
            continue;
        }
        let mut extra = Map::new();
        extra.insert("number".into(), number.into());
        extra.insert("data".into(), Value::Array(vec![video]));
        episodes.push(Episode { title: "Episode".into(), ordinal, extra });
    }
    episodes
}

/// A page of the site with a cdnvideohub player: the video id is found by the title, the episode and the dub.
/// `https://ru.yummyani.me/iframeCVH.html?dubbing_code=Sanae&anime_id=339&episode=1&dubbing=...`
async fn cdnvideohub(http: &Http, url: &str) -> Result<Vec<Video>> {
    let params = url::Url::parse(url)?;
    let param = |name: &str| params.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned());
    let missing = |name| anyhow!("no {name} in the player address");
    let anime_id = param("anime_id").ok_or_else(|| missing("anime_id"))?;
    let episode: i64 = param("episode").and_then(|e| e.parse().ok()).ok_or_else(|| missing("episode"))?;
    let dub = param("dubbing_code").ok_or_else(|| missing("dubbing_code"))?;

    let page = http.get(url).text().await?;
    let script = {
        let doc = parse(&page);
        attr(one(doc.root_element(), "script[type=\"module\"][crossorigin][src]")?, "src")
    };
    let code = http.get(format!("https://{}{script}", netloc(url))).text().await?;
    let publisher = must_find("publisher id", r#""data-publisher-id":\s?(\d+)"#, &code)?;
    let aggregator = must_find("aggregator", r#""data-aggregator":\s?"([^"]+)""#, &code)?;
    let found = players::cdnvideohub_playlist(http, &publisher, &aggregator, &anime_id).await?;
    let video = found.iter().find(|i| i["episode"].as_i64() == Some(episode) && i["voiceStudio"] == dub.as_str());
    match video {
        Some(video) => players::cdnvideohub_videos(http, &text(&video["vkId"]), url).await,
        // the dub is listed on the site, but its video is not uploaded
        None => Ok(Vec::new()),
    }
}

#[async_trait]
impl Extractor for YummyAnime {
    fn name(&self) -> &'static str {
        "yummy-anime"
    }

    fn base_url(&self) -> &'static str {
        BASE_URL
    }

    async fn search(&self, http: &Http, query: &str) -> Result<Vec<Item>> {
        let found = api(http, "/anime", &[("q", query), ("offset", "0"), ("limit", SEARCH_LIMIT)]).await?;
        Ok(found.into_iter().map(|data| item(ItemKind::Search, data)).collect())
    }

    async fn ongoing(&self, http: &Http) -> Result<Vec<Item>> {
        let found = api(http, "/anime/schedule", &[]).await?;
        // announced titles without episodes are not interesting
        let with_episodes = found.into_iter().filter(|d| d["episodes"]["count"].as_i64().unwrap_or(0) > 0);
        Ok(with_episodes.map(|data| item(ItemKind::Ongoing, data)).collect())
    }

    async fn anime(&self, http: &Http, item: &Item) -> Result<Anime> {
        if item.kind == ItemKind::Search {
            return Ok(anime(item.data().clone()));
        }
        // the schedule has no description
        let id = text(&item.data()["anime_id"]);
        let found = api(http, "/anime", &[("ids", &id)]).await?;
        found.into_iter().next().map(anime).ok_or_else(|| anyhow!("yummy-anime: no title {id}"))
    }

    async fn episodes(&self, http: &Http, anime: &Anime) -> Result<Vec<Episode>> {
        let id = text(&anime.extra["data"]["anime_id"]);
        Ok(parse_episodes(api(http, &format!("/anime/{id}/videos"), &[]).await?))
    }

    async fn sources(&self, _http: &Http, episode: &Episode) -> Result<Vec<Source>> {
        let videos = episode.extra["data"].as_array().into_iter().flatten();
        Ok(videos.map(|v| Source::new(text(&v["data"]["dubbing"]), https(&text(&v["iframe_url"])))).collect())
    }

    async fn videos(&self, http: &Http, source: &Source) -> Result<Vec<Video>> {
        if source.url.contains("/iframeCVH.html?") {
            return cdnvideohub(http, &source.url).await;
        }
        players::videos(http, &source.url).await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn episodes_are_grouped() {
        let video = |number: &str, url: &str| json!({"number": number, "iframe_url": url, "data": {"dubbing": "D"}});
        let videos = vec![video("1", "//a"), video("2", "//b"), video("1", "//c"), video("1", "//alloha.tv/x")];
        let episodes = parse_episodes(videos);
        assert_eq!(episodes.iter().map(|e| e.ordinal).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(episodes[0].extra["data"].as_array().unwrap().len(), 2);
    }
}
