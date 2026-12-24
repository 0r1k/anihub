//! SameBand (<https://sameband.studio>).

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde_json::{Value, json};

use super::Extractor;
use super::html::{all, attr, find, must_find, one, parse, text};
use crate::common::http::Http;
use crate::common::model::{Anime, Episode, Extra, Item, ItemKind, Source, Video, int, text as json_text};

const BASE_URL: &str = "https://sameband.studio";

pub struct Sameband;

fn parse_items(page: &str, kind: ItemKind) -> Result<Vec<Item>> {
    let doc = parse(page);
    let link = if kind == ItemKind::Search { ".image[href]" } else { "a[href]" };
    all(doc.root_element(), ".col-auto")
        .into_iter()
        .map(|item| {
            let thumbnail = format!("{BASE_URL}{}", attr(one(item, "img.swiper-lazy[src]")?, "src"));
            Ok(Item::new(kind, attr(one(item, ".poster[title]")?, "title"), thumbnail, attr(one(item, link)?, "href")))
        })
        .collect()
}

fn parse_anime(page: &str) -> Result<Anime> {
    let doc = parse(page);
    let root = doc.root_element();
    let player = attr(one(root, ".player > .player-content > iframe[src]")?, "src");
    let mut extra = Extra::new();
    extra.insert("player_url".into(), format!("{BASE_URL}{player}").into());
    Ok(Anime {
        title: text(one(root, "h1.p-0.m-0")?).trim().into(),
        thumbnail: format!("{BASE_URL}{}", attr(one(root, ".image > img[src]")?, "src")),
        description: all(root, ".limiter p").into_iter().map(text).collect::<Vec<_>>().join(" "),
        extra,
    })
}

/// `[480p]/v/a.m3u8,[720p]/v/b.m3u8`
fn parse_file(file: &str) -> Vec<Value> {
    file.split(',')
        .filter_map(|part| {
            let quality = int(&find(r"^\[(\d+)p\]", part)?.into())?;
            let path = part.split_once(']')?.1;
            Some(json!({"url": format!("{BASE_URL}{path}"), "quality": quality}))
        })
        .collect()
}

#[async_trait]
impl Extractor for Sameband {
    fn name(&self) -> &'static str {
        "sameband"
    }

    fn base_url(&self) -> &'static str {
        BASE_URL
    }

    /// The site finds only queries of 4 and more letters, mostly russian ones.
    async fn search(&self, http: &Http, query: &str) -> Result<Vec<Item>> {
        let form = [
            ("do", "search"),
            ("subaction", "search"),
            ("search_start", "0"),
            ("full_search", "0"),
            ("result_from", "1"),
            ("story", query),
        ];
        let request = http.post(format!("{BASE_URL}/index.php")).query(&[("do", "search")]).form(&form);
        parse_items(&request.text().await?, ItemKind::Search)
    }

    async fn ongoing(&self, http: &Http) -> Result<Vec<Item>> {
        parse_items(&http.get(format!("{BASE_URL}/novinki")).text().await?, ItemKind::Ongoing)
    }

    async fn anime(&self, http: &Http, item: &Item) -> Result<Anime> {
        parse_anime(&http.get(&item.url).text().await?)
    }

    async fn episodes(&self, http: &Http, anime: &Anime) -> Result<Vec<Episode>> {
        let page = http.get(json_text(&anime.extra["player_url"])).text().await?;
        let playlist = must_find("playlist", r#"Playerjs[^>]+file:\s*["']([^>]+?)["']"#, &page)?;
        let items: Vec<Value> = http.get(format!("{BASE_URL}{playlist}")).json().await?;
        let episodes = items.iter().zip(1..).map(|(item, ordinal)| {
            let mut extra = Extra::new();
            extra.insert("sources".into(), parse_file(&json_text(&item["file"])).into());
            Episode { title: "Серия".into(), ordinal, extra }
        });
        Ok(episodes.collect())
    }

    async fn sources(&self, _http: &Http, episode: &Episode) -> Result<Vec<Source>> {
        let mut source = Source::new("sameband.studio", BASE_URL);
        source.extra = episode.extra.clone();
        Ok(vec![source])
    }

    async fn videos(&self, _http: &Http, source: &Source) -> Result<Vec<Video>> {
        // the history of the Python versions does not keep the links
        let saved = source.extra.get("sources").and_then(Value::as_array);
        let saved =
            saved.ok_or_else(|| anyhow!("no saved video links, open the title and choose the episode again"))?;
        Ok(saved.iter().map(|v| Video::new("m3u8", int(&v["quality"]).unwrap_or(0), json_text(&v["url"]))).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files() {
        let found = parse_file("[480p]/v/a b.m3u8,[1080p]/v/c.m3u8,junk");
        assert_eq!(found.len(), 2);
        assert_eq!(found[0], json!({"url": "https://sameband.studio/v/a b.m3u8", "quality": 480}));
    }
}
