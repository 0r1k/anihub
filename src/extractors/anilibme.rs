//! AnimeLib (<https://anilib.me>), by the API of its site.

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde_json::Value;

use super::html::https;
use super::{Extractor, players};
use crate::common::http::{Http, Response};
use crate::common::model::{Anime, Episode, Extra, Item, ItemKind, Source, Video, int, text};

const BASE_URL: &str = "https://api.cdnlibs.org/api/";
const API: &str = "https://api.cdnlibs.org/api";
const VIDEO_HOST: &str = "https://video1.cdnlibs.org/.%D0%B0s/";

pub struct Anilibme;

fn title(data: &Value) -> String {
    [&data["rus_name"], &data["name"], &data["eng_name"]]
        .into_iter()
        .map(text)
        .find(|t| !t.is_empty())
        .unwrap_or_default()
}

fn item(kind: ItemKind, data: Value) -> Item {
    Item::new(kind, title(&data), text(&data["cover"]["default"]), text(&data["slug_url"])).with("data", data)
}

fn data(response: Response) -> Result<Value> {
    let mut answer: Value = response.json()?;
    Ok(answer["data"].take())
}

async fn api(http: &Http, path: &str, params: &[(&str, &str)]) -> Result<Value> {
    data(http.get(format!("{API}{path}")).header("Accept", "application/json").query(params).ok().await?)
}

fn list(value: Value) -> Vec<Value> {
    match value {
        Value::Array(list) => list,
        _ => Vec::new(),
    }
}

fn sources(players: &Value) -> Vec<Source> {
    let mut sources = Vec::new();
    for player in players.as_array().into_iter().flatten() {
        let url = match text(&player["player"]).to_lowercase().as_str() {
            "kodik" => https(&text(&player["src"])),
            // given only with the token of an account (`-H "Authorization=Bearer ..."`)
            "animelib" => VIDEO_HOST.to_string(),
            _ => continue,
        };
        let mut source = Source::new(text(&player["team"]["name"]), url);
        source.extra.insert("data".into(), player.clone());
        sources.push(source);
    }
    sources
}

#[async_trait]
impl Extractor for Anilibme {
    fn name(&self) -> &'static str {
        "anilibme"
    }

    fn base_url(&self) -> &'static str {
        BASE_URL
    }

    async fn search(&self, http: &Http, query: &str) -> Result<Vec<Item>> {
        let params = [
            ("fields[]", "rate"),
            ("fields[]", "rate_avg"),
            ("fields[]", "releaseDate"),
            ("site_id[]", "1"),
            ("site_id[]", "3"),
            ("q", query),
        ];
        let found = list(api(http, "/anime", &params).await?);
        Ok(found.into_iter().map(|d| item(ItemKind::Search, d)).collect())
    }

    async fn ongoing(&self, http: &Http) -> Result<Vec<Item>> {
        let params = [
            ("fields[]", "rate"),
            ("fields[]", "rate_avg"),
            ("fields[]", "userBookmark"),
            ("site_id[]", "1"),
            ("site_id[]", "3"),
            // airing
            ("status[]", "1"),
            ("sort_by", "last_episode_at"),
        ];
        let found = list(api(http, "/anime", &params).await?);
        Ok(found.into_iter().map(|d| item(ItemKind::Ongoing, d)).collect())
    }

    async fn anime(&self, http: &Http, item: &Item) -> Result<Anime> {
        let data = api(http, &format!("/anime/{}", item.url), &[]).await?;
        if data.is_null() {
            return Err(anyhow!("anilibme: no title {}", item.url));
        }
        let (thumbnail, description) = (text(&data["cover"]["default"]), text(&data["summary"]));
        let mut extra = Extra::new();
        extra.insert("data".into(), data);
        Ok(Anime { title: item.title.clone(), thumbnail, description, extra })
    }

    async fn episodes(&self, http: &Http, anime: &Anime) -> Result<Vec<Episode>> {
        let slug = text(&anime.extra["data"]["slug_url"]);
        let found = list(api(http, "/episodes", &[("anime_id", &slug)]).await?);
        let episodes = found.into_iter().filter_map(|data| {
            let number = &data["number"];
            let ordinal = int(number).or_else(|| text(number).parse::<f64>().ok().map(|n| n as i64))?;
            let name = text(&data["name"]);
            let mut extra = Extra::new();
            extra.insert("data".into(), data);
            Some(Episode { title: if name.is_empty() { "Episode".into() } else { name }, ordinal, extra })
        });
        Ok(episodes.collect())
    }

    async fn sources(&self, http: &Http, episode: &Episode) -> Result<Vec<Source>> {
        let id = text(&episode.extra["data"]["id"]);
        Ok(sources(&api(http, &format!("/episodes/{id}"), &[]).await?["players"]))
    }

    async fn videos(&self, http: &Http, source: &Source) -> Result<Vec<Video>> {
        let data = source.extra.get("data").unwrap_or(&Value::Null);
        if !text(&data["player"]).eq_ignore_ascii_case("animelib") {
            return players::videos(http, &source.url).await;
        }
        let videos = data["video"]["quality"].as_array().into_iter().flatten();
        Ok(videos
            .map(|v| {
                Video::new("mp4", int(&v["quality"]).unwrap_or(0), format!("{}{}", source.url, text(&v["href"])))
                    .header("Referer", "https://v3.animelib.org")
                    .header("User-Agent", http.user_agent())
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn players() {
        let players = json!([
            {"player": "Kodik", "src": "//kodik.info/seria/1/a/720p", "team": {"name": "A"}},
            {"player": "Animelib", "team": {"name": "B"}, "video": {"quality": [{"quality": 1080, "href": "x.mp4"}]}},
            {"player": "Other", "team": {"name": "C"}},
        ]);
        let found = sources(&players);
        assert_eq!(found.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["A", "B"]);
        assert_eq!(found[0].url, "https://kodik.info/seria/1/a/720p");
    }

    #[test]
    fn titles() {
        assert_eq!(title(&json!({"rus_name": "", "name": "Romaji"})), "Romaji");
    }
}
