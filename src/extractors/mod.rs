//! The sites: search, ongoing titles, episodes and players of a title.

mod anilibme;
mod anilibria;
mod animego;
mod animevost;
mod anitube;
mod dreamcast;
#[cfg(test)]
pub mod fake;
mod hdrezka;
pub mod html;
#[cfg(test)]
mod live;
mod playerjs;
mod players;
mod sameband;
mod yummy_anime;

use anyhow::Result;
use async_trait::async_trait;

use crate::common::http::Http;
use crate::common::model::{Anime, Episode, Item, Source, Video};

#[async_trait]
pub trait Extractor: Send + Sync {
    /// The name in the settings, the history and `--source`.
    fn name(&self) -> &'static str;
    fn base_url(&self) -> &'static str;
    async fn search(&self, http: &Http, query: &str) -> Result<Vec<Item>>;
    async fn ongoing(&self, http: &Http) -> Result<Vec<Item>>;
    async fn anime(&self, http: &Http, item: &Item) -> Result<Anime>;
    async fn episodes(&self, http: &Http, anime: &Anime) -> Result<Vec<Episode>>;
    async fn sources(&self, http: &Http, episode: &Episode) -> Result<Vec<Source>>;
    async fn videos(&self, http: &Http, source: &Source) -> Result<Vec<Video>> {
        players::videos(http, &source.url).await
    }
}

/// Sorted by name.
static EXTRACTORS: [&dyn Extractor; 9] = [
    &anilibme::Anilibme,
    &anilibria::Anilibria,
    &animego::Animego,
    &animevost::Animevost,
    &anitube::Anitube,
    &dreamcast::Dreamcast,
    &hdrezka::Hdrezka,
    &sameband::Sameband,
    &yummy_anime::YummyAnime,
];

/// All sites; in the tests only the fake ones, nothing may go to the network.
pub fn all() -> impl Iterator<Item = &'static dyn Extractor> {
    #[cfg(test)]
    return [&fake::FAKE, &fake::OTHER].into_iter().map(|e| e as &dyn Extractor);
    #[cfg(not(test))]
    EXTRACTORS.into_iter()
}

pub fn names() -> Vec<&'static str> {
    EXTRACTORS.iter().map(|e| e.name()).collect()
}

pub fn get(name: &str) -> Option<&'static dyn Extractor> {
    #[cfg(test)]
    if let Some(fake) = [&fake::FAKE, &fake::OTHER].into_iter().find(|f| f.name() == name) {
        return Some(fake);
    }
    EXTRACTORS.iter().copied().find(|e| e.name() == name)
}

pub fn exists(name: &str) -> bool {
    get(name).is_some()
}

/// The title as it is shown in the lists: some sites tell more than the name.
pub fn label(item: &Item) -> String {
    use crate::common::model::{ItemKind, text};

    let title = &item.title;
    let data = item.data();
    // animego: an entry per episode
    if let (Some(episode), Some(dub)) = (item.extra.get("episode"), item.extra.get("dub")) {
        return format!("{title} {} ({})", text(episode), text(dub));
    }
    if item.kind == ItemKind::Ongoing {
        // yummy-anime
        if let (Some(count), Some(aired)) = (data["episodes"]["count"].as_i64(), data["episodes"]["aired"].as_i64()) {
            return format!("{title} (ep count: {count}, aired={aired})");
        }
        // anitube
        let added = data["added"].as_str().unwrap_or_default();
        if !added.is_empty() && added != "Перегляд" {
            return format!("{title} ({added})");
        }
    } else if data.get("anime_status").is_some() {
        // yummy-anime
        let details = [&data["year"], &data["anime_status"]["title"], &data["type"]["name"]];
        let details: Vec<String> = details.into_iter().map(text).filter(|d| !d.is_empty() && d != "0").collect();
        if !details.is_empty() {
            return format!("{title} ({})", details.join(", "));
        }
    }
    title.clone()
}

/// Second levels under a two-letter country domain: 'example.co.uk', 'anitube.in.ua'. Any other short second
/// level ('abc.ru' with 'www.' before it) is a registered name.
const SECOND_LEVELS: [&str; 8] = ["ac", "co", "com", "edu", "gov", "in", "net", "org"];

/// Hosts that the sources and their players request besides the base url (the same http client sends the cookies
/// there): API hosts, players, mirrors.
const EXTRA_HOSTS: [&str; 18] = [
    "api.yani.tv", // yummy-anime API
    "yummy-anime.ru",
    "ru.yummyani.me",
    "api.animevost.org",
    "aniliberty.top", // anilibria API
    "anilibria.top",
    "api.cdnlibs.org", // anilib.me API and video hosts
    "video1.cdnlibs.org",
    "v3.animelib.org",
    "animego.org", // a mirror of animego.me
    "kodik.info",  // players
    "kodikplayer.com",
    "aniqit.com",
    "aniboom.one",
    "video.sibnet.ru",
    "player.aksor.tv",
    "plapi.cdnvideohub.com",
    "play.dreamerscast.com",
];

/// 'api.animevost.org' -> 'animevost.org': the site with every subdomain (old.yummyani.me after a redirect).
fn site_domain(host: &str) -> String {
    let labels: Vec<&str> = host.split('.').collect();
    if labels.iter().all(|l| l.chars().all(|c| c.is_ascii_digit())) {
        return host.into(); // an IP address: a part of it would match other hosts
    }
    let country =
        labels.len() > 2 && labels[labels.len() - 1].len() == 2 && SECOND_LEVELS.contains(&labels[labels.len() - 2]);
    labels[labels.len().saturating_sub(if country { 3 } else { 2 })..].join(".")
}

/// Domains of the sites of all sources: browser cookies are read for them only, not for every site.
///
/// All sources, not only the chosen one: it can be changed in the settings (F2), and titles from the history and
/// MyAnimeList links open with their own source.
pub fn source_domains() -> Vec<String> {
    let own = EXTRACTORS.iter().map(|e| crate::common::utils::netloc(e.base_url()));
    let domains: std::collections::BTreeSet<String> = own.chain(EXTRA_HOSTS).map(site_domain).collect();
    domains.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::common::model::ItemKind;

    #[test]
    fn registry() {
        let names = names();
        assert!(names.is_sorted());
        assert!(names.contains(&"yummy-anime"));
        assert!(get("nope").is_none());
    }

    #[test]
    fn domains() {
        for (host, domain) in [
            ("api.animevost.org", "animevost.org"),
            ("anitube.in.ua", "anitube.in.ua"),
            ("www.abc.ru", "abc.ru"),
            ("127.0.0.1", "127.0.0.1"),
        ] {
            assert_eq!(site_domain(host), domain);
        }
        let domains = source_domains();
        for domain in ["animego.me", "anitube.in.ua", "kodik.info", "yani.tv", "sibnet.ru"] {
            assert!(domains.iter().any(|d| d == domain), "{domain}");
        }
    }

    #[test]
    fn labels() {
        let item = |kind| Item::new(kind, "T", "", "");
        let label = |i: &Item| super::label(i);
        assert_eq!(label(&item(ItemKind::Search)), "T");
        let animego = item(ItemKind::Ongoing).with("episode", "3").with("dub", "A, B");
        assert_eq!(label(&animego), "T 3 (A, B)");
        let yummy = json!({"episodes": {"count": 12, "aired": 3}});
        assert_eq!(label(&item(ItemKind::Ongoing).with("data", yummy)), "T (ep count: 12, aired=3)");
        let found = json!({"year": 2010, "anime_status": {"title": "вышел"}, "type": {"name": "Сериал"}});
        assert_eq!(label(&item(ItemKind::Search).with("data", found)), "T (2010, вышел, Сериал)");
        assert_eq!(label(&item(ItemKind::Ongoing).with("data", json!({"added": "4 СУБ"}))), "T (4 СУБ)");
    }
}
