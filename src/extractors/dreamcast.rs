//! Dream Cast (<https://dreamerscast.com>). The playlist of a title is encoded: see `playerjs`.

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde_json::Value;

use super::html::{all, attr, first, must_find, one, parse, text};
use super::{Extractor, playerjs};
use crate::common::http::Http;
use crate::common::model::{Anime, Episode, Extra, Item, ItemKind, Source, Video, text as json_text};

const BASE_URL: &str = "https://dreamerscast.com/";
const SITE: &str = "https://dreamerscast.com";
/// The site does not tell the qualities.
const QUALITY: i64 = 1080;

pub struct Dreamcast;

async fn releases(http: &Http, kind: ItemKind, query: &str) -> Result<Vec<Item>> {
    let form = [("search", query), ("status", ""), ("pageSize", "16"), ("pageNumber", "1")];
    let request = http.post(BASE_URL).header("Origin", SITE).header("Referer", BASE_URL).form(&form);
    let mut answer: Value = request.json().await?;
    let Value::Array(found) = answer["releases"].take() else { return Ok(Vec::new()) };
    Ok(found
        .into_iter()
        .map(|data| {
            let title = [&data["russian"], &data["original"]].into_iter().map(json_text).find(|t| !t.is_empty());
            let (image, url) = (super::html::https(&json_text(&data["image"])), json_text(&data["url"]));
            Item::new(kind, title.unwrap_or_default(), image, url).with("data", data)
        })
        .collect())
}

fn parse_anime(page: &str, item: &Item) -> Result<Anime> {
    let doc = parse(page);
    let root = doc.root_element();
    let mut extra = Extra::new();
    let encoded = must_find("player", r#"new Playerjs\("(.*?)"\)"#, page)?;
    let script = must_find("player script", r#"<script[^>]+src="(/js/playerjs.*?)""#, page)?;
    extra.insert("player_js_encoded".into(), encoded.into());
    extra.insert("player_js_url".into(), format!("{SITE}{script}").into());
    let image = first(root, ".details_poster img").map(|i| super::html::https(&attr(i, "src")));
    Ok(Anime {
        title: text(one(root, "h3")?).trim().into(),
        thumbnail: image.unwrap_or_else(|| item.thumbnail.clone()),
        description: all(root, ".postDesc").into_iter().next().map(text).unwrap_or_default().trim().into(),
        extra,
    })
}

/// `https://.../manifest.mpd or https://.../master.m3u8`: m3u8 goes first.
fn parse_videos(file: &str) -> Vec<Video> {
    let links = file.split_whitespace().filter(|p| p.starts_with("http"));
    let mut videos: Vec<Video> =
        links.map(|url| Video::new(url.rsplit('.').next().unwrap_or("m3u8"), QUALITY, url)).collect();
    videos.reverse();
    videos
}

#[async_trait]
impl Extractor for Dreamcast {
    fn name(&self) -> &'static str {
        "dreamcast"
    }

    fn base_url(&self) -> &'static str {
        BASE_URL
    }

    async fn search(&self, http: &Http, query: &str) -> Result<Vec<Item>> {
        releases(http, ItemKind::Search, query).await
    }

    async fn ongoing(&self, http: &Http) -> Result<Vec<Item>> {
        releases(http, ItemKind::Ongoing, "").await
    }

    async fn anime(&self, http: &Http, item: &Item) -> Result<Anime> {
        let page = http.get(format!("{SITE}{}", item.url)).header("Referer", BASE_URL).text().await?;
        parse_anime(&page, item)
    }

    async fn episodes(&self, http: &Http, anime: &Anime) -> Result<Vec<Episode>> {
        let script = http.get(json_text(&anime.extra["player_js_url"])).text().await?;
        let playlist = playerjs::playlist(&script, &json_text(&anime.extra["player_js_encoded"]))?;
        let episodes = playlist.into_iter().zip(1..).map(|(item, ordinal)| {
            let mut extra = Extra::new();
            extra.insert("file".into(), item.file.into());
            Episode { title: item.title, ordinal, extra }
        });
        Ok(episodes.collect())
    }

    async fn sources(&self, _http: &Http, episode: &Episode) -> Result<Vec<Source>> {
        let mut source = Source::new("Dreamcast", "_");
        source.extra = episode.extra.clone();
        Ok(vec![source])
    }

    async fn videos(&self, _http: &Http, source: &Source) -> Result<Vec<Video>> {
        // the history of the Python versions does not keep the links
        let file = source.extra.get("file").map(json_text);
        let file = file.ok_or_else(|| anyhow!("no saved video links, open the title and choose the episode again"))?;
        Ok(parse_videos(&file))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn videos() {
        let found = parse_videos("https://a/manifest.mpd or https://a/master.m3u8");
        assert_eq!(found.iter().map(|v| v.kind.as_str()).collect::<Vec<_>>(), ["m3u8", "mpd"]);
    }
}
