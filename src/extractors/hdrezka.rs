//! HDRezka (<https://hdrezka-home.tv>), its animation section.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};

use super::Extractor;
use super::html::{all, attr, find, first, one, parse, text};
use crate::common::http::Http;
use crate::common::model::{Anime, Episode, Extra, Item, ItemKind, Source, Video, int, text as json_text};

const BASE_URL: &str = "https://hdrezka-home.tv";

pub struct Hdrezka;

fn parse_items(page: &str, kind: ItemKind) -> Result<Vec<Item>> {
    let doc = parse(page);
    all(doc.root_element(), ".b-content__inline_item")
        .into_iter()
        // the search finds films and series too
        .filter(|i| kind == ItemKind::Ongoing || attr(*i, "data-url").contains("/animation/"))
        .map(|item| {
            let title = text(one(item, ".b-content__inline_item-link a")?);
            let season = first(item, "span.info").map(text).unwrap_or_default();
            Ok(Item::new(
                kind,
                format!("{} {season}", title.trim()).trim(),
                attr(one(item, "img[src]")?, "src"),
                attr(one(item, "a[href]")?, "href"),
            ))
        })
        .collect()
}

fn parse_anime(page: &str) -> Result<Anime> {
    let doc = parse(page);
    let root = doc.root_element();
    let script = all(root, "script").into_iter().map(text).find(|s| s.contains("sof.tv.initCDN")).unwrap_or_default();
    let translations: Vec<Value> = all(root, "#translators-list > li.b-translator__item")
        .into_iter()
        .map(|t| json!({"title": attr(t, "title"), "data_translator_id": attr(t, "data-translator_id")}))
        .collect();
    let episodes: Vec<Value> = all(root, ".b-simple_episodes__list .b-simple_episode__item")
        .into_iter()
        .map(|e| {
            json!({
                "id": attr(e, "data-id"),
                "season": attr(e, "data-season_id"),
                "episode": attr(e, "data-episode_id"),
                "title": text(e).trim(),
            })
        })
        .collect();
    let id = find(r"initCDN(?:Series|Movies)Events\(\s*(\d+)", &script).unwrap_or_default();
    let translation = find(r"initCDN(?:Series|Movies)Events\(\s*\d+\s*,\s*(\d+)", &script).unwrap_or_default();
    let data = json!({
        "id": id,
        "favs": first(root, "input#ctrl_favs[value]").map(|i| attr(i, "value")).unwrap_or_default(),
        "translation_id": translation,
        "translation_list": translations,
        "episode_list": episodes,
        // for MyAnimeList
        "original": first(root, ".b-post__origtitle").map(text).unwrap_or_default().trim(),
    });
    let mut extra = Extra::new();
    extra.insert("data".into(), data);
    Ok(Anime {
        title: text(one(root, ".b-post__title h1")?).trim().into(),
        thumbnail: first(root, "img[data-caption-title][src]").map(|i| attr(i, "src")).unwrap_or_default(),
        description: first(root, ".b-post__description_text").map(text).unwrap_or_default().trim().into(),
        extra,
    })
}

fn episodes(anime: &Anime) -> Vec<Episode> {
    let data = &anime.extra["data"];
    let common = |payload: Value| {
        let mut extra = Extra::new();
        extra.insert("payload".into(), payload);
        extra.insert("translation_id".into(), data["translation_id"].clone());
        extra.insert("translation_list".into(), data["translation_list"].clone());
        extra
    };
    let list = data["episode_list"].as_array().map(Vec::as_slice).unwrap_or_default();
    if list.is_empty() {
        let payload = json!({"id": data["id"], "favs": data["favs"], "action": "get_movie"});
        return vec![Episode { title: anime.title.clone(), ordinal: 1, extra: common(payload) }];
    }
    list.iter()
        .zip(1..)
        .map(|(e, ordinal)| {
            let payload = json!({
                "id": e["id"], "season": e["season"], "episode": e["episode"], "favs": data["favs"],
                "action": "get_stream",
            });
            Episode { title: json_text(&e["title"]), ordinal, extra: common(payload) }
        })
        .collect()
}

fn sources(episode: &Episode) -> Vec<Source> {
    let source = |title: &str, translator: &Value| {
        let mut payload = episode.extra["payload"].clone();
        payload["translator_id"] = translator.clone();
        let mut source = Source::new(title, BASE_URL);
        source.extra.insert("payload".into(), payload);
        source
    };
    let translations = episode.extra["translation_list"].as_array().map(Vec::as_slice).unwrap_or_default();
    if translations.is_empty() {
        return vec![source("hdrezka", &episode.extra["translation_id"])];
    }
    translations.iter().map(|t| source(&json_text(&t["title"]), &t["data_translator_id"])).collect()
}

/// `[1080p Ultra]https://a/manifest.m3u8 or https://a/b.mp4,[720p]...`
fn parse_videos(urls: &str) -> Vec<Video> {
    let quality = Regex::new(r"\[.*?(\d+).*?\]").unwrap();
    let mut videos = Vec::new();
    for part in urls.split(',') {
        let Some(found) = quality.captures(part) else { continue };
        let Some((_, links)) = part.split_once(']') else { continue };
        for url in links.splitn(2, " or ") {
            let kind = if url.ends_with(".mp4") { "mp4" } else { "m3u8" };
            videos.push(Video::new(kind, found[1].parse().unwrap_or(0), url.trim()).header("Referer", BASE_URL));
        }
    }
    videos
}

#[async_trait]
impl Extractor for Hdrezka {
    fn name(&self) -> &'static str {
        "hdrezka"
    }

    fn base_url(&self) -> &'static str {
        BASE_URL
    }

    async fn search(&self, http: &Http, query: &str) -> Result<Vec<Item>> {
        let params = [("do", "search"), ("subaction", "search"), ("q", query)];
        parse_items(&http.get(format!("{BASE_URL}/search/")).query(&params).text().await?, ItemKind::Search)
    }

    async fn ongoing(&self, http: &Http) -> Result<Vec<Item>> {
        let request = http.get(format!("{BASE_URL}/")).query(&[("filter", "last"), ("genre", "82")]);
        parse_items(&request.text().await?, ItemKind::Ongoing)
    }

    async fn anime(&self, http: &Http, item: &Item) -> Result<Anime> {
        parse_anime(&http.get(&item.url).text().await?)
    }

    async fn episodes(&self, _http: &Http, anime: &Anime) -> Result<Vec<Episode>> {
        Ok(episodes(anime))
    }

    async fn sources(&self, _http: &Http, episode: &Episode) -> Result<Vec<Source>> {
        Ok(sources(episode))
    }

    async fn videos(&self, http: &Http, source: &Source) -> Result<Vec<Video>> {
        // the history of the Python versions does not keep the ids
        let payload = source.extra.get("payload").and_then(Value::as_object);
        let payload = payload.ok_or_else(|| anyhow!("no saved player, open the title and choose the episode again"))?;
        let form: Vec<(&str, String)> = payload.iter().map(|(k, v)| (k.as_str(), json_text(v))).collect();
        let time = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs().saturating_sub(40);
        let request = http
            .post(format!("{BASE_URL}/ajax/get_cdn_series/"))
            .header("Accept", "application/json, text/javascript, */*; q=0.01")
            .header("Origin", BASE_URL)
            .query(&[("t", time)])
            .form(&form);
        let answer: Value = request.json().await?;
        if answer["success"] == false {
            return Err(anyhow!("hdrezka: {}", json_text(&answer["message"])));
        }
        let videos = parse_videos(&json_text(&answer["url"]));
        if videos.is_empty() && int(&answer["premium_content"]).unwrap_or(0) > 0 {
            return Err(anyhow!("hdrezka: the video is for its premium users"));
        }
        Ok(videos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn videos() {
        let found = parse_videos(
            "[360p]https://a/1.mp4:hls:manifest.m3u8 or https://a/1.mp4,[1080p Ultra]https://a/2/manifest.m3u8,x",
        );
        let found: Vec<_> = found.iter().map(|v| (v.quality, v.kind.as_str())).collect();
        assert_eq!(found, [(360, "m3u8"), (360, "mp4"), (1080, "m3u8")]);
    }

    #[test]
    fn page() {
        let page = r#"<div class="b-post__title"><h1>Аниме</h1></div><input id="ctrl_favs" value="f">
            <ul id="translators-list"><li class="b-translator__item" title="Dub" data-translator_id="56"></li></ul>
            <ul class="b-simple_episodes__list"><li class="b-simple_episode__item" data-id="7" data-season_id="1"
            data-episode_id="1">Серия 1</li></ul><script>sof.tv.initCDNSeriesEvents(7, 56, 1)</script>"#;
        let anime = parse_anime(page).unwrap();
        let episodes = episodes(&anime);
        assert_eq!((episodes[0].ordinal, episodes[0].title.as_str()), (1, "Серия 1"));
        let source = &sources(&episodes[0])[0];
        assert_eq!(source.title, "Dub");
        let payload = json!({"id": "7", "season": "1", "episode": "1", "favs": "f", "action": "get_stream",
            "translator_id": "56"});
        assert_eq!(source.extra["payload"], payload);
    }
}
