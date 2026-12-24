//! AnimeGO (<https://animego.me>).

use std::collections::HashMap;

use anyhow::Result;
use async_trait::async_trait;
use scraper::ElementRef;
use serde_json::{Map, Value, json};

use super::Extractor;
use super::html::{all, attr, find, first, https, must_find, one, parse, text};
use crate::common::http::Http;
use crate::common::model::{Anime, Episode, Item, ItemKind, Source, text as json_text};

const BASE_URL: &str = "https://animego.me";
const UNKNOWN_DUB: &str = "???";

pub struct Animego;

fn parse_search(page: &str) -> Result<Vec<Item>> {
    let doc = parse(page);
    all(doc.root_element(), ".grid.ani-list .ani-grid__item")
        .into_iter()
        .map(|item| {
            Ok(Item::new(
                ItemKind::Search,
                attr(one(item, "a.ani-grid__item-picture img")?, "alt"),
                attr(one(item, ".image__img")?, "src"),
                attr(one(item, ".ani-grid__item-title a")?, "href"),
            ))
        })
        .collect()
}

/// The main page has an entry per episode and dub: one entry per episode with all its dubs.
fn parse_ongoing(page: &str) -> Result<Vec<Item>> {
    let doc = parse(page);
    let mut items: Vec<Item> = Vec::new();
    let first_numbers = regex::Regex::new(r"\d+-").unwrap();
    for item in all(doc.root_element(), ".updates-body > div.d-grid > a.aw-item") {
        let image = one(item, ".image__img")?;
        let meta = text(one(item, ".aw-meta")?);
        // "1-3 серия": the last one
        let numbers = first_numbers.replace_all(&meta, "").into_owned();
        let episode = find(r"\s(\d+)\s", &numbers).unwrap_or_default();
        let dub = find(r"(\w+)\s+—", &meta).unwrap_or_default();
        let url = attr(item, "href");
        let same = |i: &&mut Item| i.url == url && i.extra["episode"] == episode.as_str();
        if let Some(known) = items.iter_mut().find(same) {
            let dubs = format!("{}, {dub}", json_text(&known.extra["dub"]));
            known.extra.insert("dub".into(), dubs.into());
            continue;
        }
        let new = Item::new(ItemKind::Ongoing, attr(image, "alt"), attr(image, "src"), url);
        items.push(new.with("episode", episode).with("dub", dub));
    }
    Ok(items)
}

fn parse_anime(page: &str) -> Result<Anime> {
    let doc = parse(page);
    let root = doc.root_element();
    let description: String = all(root, ".description").into_iter().map(text).collect();
    let canonical = attr(one(root, "link[rel=\"canonical\"]")?, "href");
    // original titles for MyAnimeList: nice to have
    let raw_json: Value = first(root, "script[type='application/ld+json']")
        .and_then(|s| serde_json::from_str(&text(s)).ok())
        .unwrap_or_else(|| json!({}));
    let mut extra = Map::new();
    extra.insert("id".into(), must_find("title id", r"-(.?\d{2,})", &canonical)?.into());
    extra.insert("raw_json".into(), raw_json);
    Ok(Anime {
        title: text(one(root, ".entity__title h1")?).trim().into(),
        thumbnail: first(root, ".d-sm-flex .image__picture img.image__img").map(|i| attr(i, "src")).unwrap_or_default(),
        description: description.trim().into(),
        extra,
    })
}

/// Dub names by their ids.
fn dubbers(root: ElementRef) -> HashMap<String, String> {
    all(root, "button[data-translation]")
        .into_iter()
        .filter_map(|b| Some((attr(b, "data-translation"), text(first(b, "span")?).trim().to_string())))
        .collect()
}

fn parse_sources(content: &str) -> Vec<Source> {
    let doc = parse(content);
    let root = doc.root_element();
    let dubbers = dubbers(root);
    all(root, "button[data-player]")
        .into_iter()
        .map(|b| {
            let dub = dubbers.get(attr(b, "data-ptranslation").trim());
            Source::new(dub.map_or(UNKNOWN_DUB, String::as_str), https(&attr(b, "data-player")))
        })
        .collect()
}

fn parse_episodes(content: &str, anime: &Anime) -> Vec<Episode> {
    let doc = parse(content);
    let mut episodes = Vec::new();
    for item in all(doc.root_element(), ".player-video-bar__item") {
        let digits: String = attr(item, "data-episode-number").chars().filter(char::is_ascii_digit).collect();
        let Ok(ordinal) = digits.parse() else { continue };
        let mut extra = Map::new();
        extra.insert("id".into(), attr(item, "data-episode").into());
        episodes.push(Episode { title: attr(item, "data-episode-title"), ordinal, extra });
    }
    if episodes.is_empty() {
        // a film has no episodes, its players are on this page
        let players: Vec<Value> =
            parse_sources(content).into_iter().map(|s| json!({"title": s.title, "url": s.url})).collect();
        if !players.is_empty() {
            let mut extra = Map::new();
            extra.insert("players".into(), players.into());
            episodes.push(Episode { title: anime.title.clone(), ordinal: 1, extra });
        }
    }
    episodes
}

async fn player_content(http: &Http, path: &str) -> Result<String> {
    let answer: Value = http.get(format!("{BASE_URL}/player/{path}")).json().await?;
    Ok(answer["data"]["content"].as_str().unwrap_or_default().to_string())
}

#[async_trait]
impl Extractor for Animego {
    fn name(&self) -> &'static str {
        "animego"
    }

    fn base_url(&self) -> &'static str {
        BASE_URL
    }

    async fn search(&self, http: &Http, query: &str) -> Result<Vec<Item>> {
        let page = http.get(format!("{BASE_URL}/search/anime")).query(&[("q", query)]).text().await?;
        parse_search(&page)
    }

    async fn ongoing(&self, http: &Http) -> Result<Vec<Item>> {
        parse_ongoing(&http.get(BASE_URL).text().await?)
    }

    async fn anime(&self, http: &Http, item: &Item) -> Result<Anime> {
        let response = http.get(format!("{BASE_URL}{}", item.url)).send().await?;
        if response.status.is_success() {
            return parse_anime(&response.text());
        }
        // a hidden title: the player may still work by the id from the url
        log::warn!("{} returns status code {}", response.url, response.status);
        let mut extra = Map::new();
        extra.insert("id".into(), item.url.rsplit('-').next().unwrap_or_default().into());
        Ok(Anime { title: item.title.clone(), thumbnail: item.thumbnail.clone(), description: String::new(), extra })
    }

    async fn episodes(&self, http: &Http, anime: &Anime) -> Result<Vec<Episode>> {
        let id = json_text(anime.extra.get("id").unwrap_or(&Value::Null));
        Ok(parse_episodes(&player_content(http, &id).await?, anime))
    }

    async fn sources(&self, http: &Http, episode: &Episode) -> Result<Vec<Source>> {
        if let Some(players) = episode.extra.get("players").and_then(Value::as_array) {
            return Ok(players.iter().map(|p| Source::new(json_text(&p["title"]), json_text(&p["url"]))).collect());
        }
        let id = json_text(episode.extra.get("id").unwrap_or(&Value::Null));
        Ok(parse_sources(&player_content(http, &format!("videos/{id}")).await?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ongoing_dubs_are_joined() {
        let entry = |dub: &str| {
            format!(
                "<a class=\"aw-item\" href=\"/anime/a-10\"><img class=\"image__img\" alt=\"A\" src=\"p.jpg\">\
                 <div class=\"aw-meta\"> 1-3 серия {dub} — вышла </div></a>"
            )
        };
        let page =
            format!("<div class=\"updates-body\"><div class=\"d-grid\">{}{}</div></div>", entry("X"), entry("Y"));
        let items = parse_ongoing(&page).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(super::super::label(&items[0]), "A 3 (X, Y)");
    }

    #[test]
    fn film_players() {
        let content = "<button data-translation=\"5\"><span> Dub </span></button>\
                       <button data-player=\"//kodik.info/video/1\" data-ptranslation=\" 5\"><span>Kodik</span></button>";
        let anime = Anime { title: "Film".into(), ..Default::default() };
        let episodes = parse_episodes(content, &anime);
        assert_eq!(episodes[0].title, "Film");
        assert_eq!(episodes[0].extra["players"][0]["url"], "https://kodik.info/video/1");
        assert_eq!(parse_sources(content), [Source::new("Dub", "https://kodik.info/video/1")]);
    }
}
