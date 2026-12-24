//! AniTube (<https://anitube.in.ua>): anime with ukrainian dubs and subtitles.
//!
//! The site runs DLE. Players of a title are loaded by ajax as a tree:
//! type (СУБТИТРИ / ОЗВУЧЕННЯ) -> team (Рідний Голос) -> player (ПЛЕЄР FENIX / MOON / ASHDI) -> episodes with an
//! iframe url per episode. A source is "<type> <team>" on a player host.
//!
//! Players:
//! - fenixplay.xyz: the page has the HLS master url and a media access token (variants and segments are public)
//! - ashdi.vip, moonanime.art, tortuga: Playerjs-like pages, the first m3u8/mp4 link is taken

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use regex::Regex;
use serde_json::{Map, Value, json};

use super::Extractor;
use crate::common::http::Http;
use crate::common::model::{Anime, Episode, Extra, Item, ItemKind, Source, Video, text as json_text};
use crate::common::utils::netloc;

const BASE_URL: &str = "https://anitube.in.ua";
/// The catalog sorted by the last update: recently released episodes first.
const ONGOING_PAGES: u32 = 2;
/// The default client is a mobile browser: the site serves another (mobile) markup to it.
const HEADERS: [(&str, &str); 2] = [
    ("Referer", "https://anitube.in.ua/"),
    ("User-Agent", "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0"),
];
/// Working players first: ashdi is often down (the site shows a warning about it).
const PLAYER_ORDER: [&str; 3] = ["fenixplay", "moonanime", "tortuga"];
/// The http client retries connection errors: a dead player would hold the playback for minutes.
const PLAYER_TIMEOUT: Duration = Duration::from_secs(20);
/// Without the episodes count a jump bigger than this is continuous numbering ("8 серія" -> "49 серія").
const MAX_GAP: i64 = 3;

macro_rules! patterns {
    ($($name:ident = $pattern:expr;)*) => {
        $(static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).unwrap());)*
    };
}

patterns! {
    // the catalog has <article class="story">, the search page has its own blocks
    STORY = r#"(?s)<article class="story">(.*?)</article>|<div class="news_2 as-news">(.*?)<div class="clr">"#;
    STORY_TITLE = r#"(?s)<(?:h2|div class="title2")[^>]*>\s*<a href="([^"]+)">(.*?)</a>"#;
    STORY_POSTER = r#"<img (?:class="[^"]*" )?(?:data-)?src="([^"]+)""#;
    STORY_ADDED = r#"(?s)class="(?:story|news)_link"><a[^>]*>(.*?)</a>"#;
    STORY_EPISODES = r"<dt>Серій:</dt>\s*([^<]+)";
    STORY_YEAR = r"/xfsearch/year/(\d{4})/|<dt>Рік виходу аніме:</dt>\s*(\d{4})";
    // <h2 id-mal="" > Крижані стіни (2 сезон) <ul class="reset moder">
    PAGE_TITLE = r#"(?s)<h2 id-mal="(\d*)"[^>]*>(.*?)<"#;
    PAGE_OG_TITLE = r#"property="og:title" content="([^"]+)""#;
    PAGE_DESCRIPTION = r#"(?s)<div class="my-text">(.*?)</div>"#;
    PAGE_POSTER = r#"property="og:image" content="([^"]+)""#;
    PAGE_NEWS_ID = r#"data-news_id="(\d+)""#;
    PAGE_XFNAME = r#"data-xfname="([^"]+)""#;
    PAGE_HASH = r"dle_login_hash\s*=\s*'([^']+)'";
    PAGE_STATUS = r#"id="anime-status"\s*data-status="([^"]*)"\s*data-episode="([^"]*)""#;
    LIST_ITEM = r#"(?s)<li data-id="([\d_]+)"[^>]*>(.*?)</li>"#;
    VIDEO_ITEM = r#"(?s)<li data-file="([^"]+)" data-id="([\d_]+)"[^>]*>(.*?)</li>"#;
    NUMBER = r"\d+";
    // "ПЛЕЄР FENIX", "Плєер mp4", "PLAYER ..."
    PLAYER_LABEL = r"(?i)^(пл[еєі]+[еєі]?р|player)\b";
    // "1 серія", "12 серія": the number is shown by the TUI, the title is left empty
    PLAIN_EPISODE = r"(?i)^\d+\s*(серія|серия|episode|еп\.?)?$";
    FENIX_ACCESS = r"(?s)window\.FENIX_MEDIA_ACCESS\s*=\s*(\{.*?\})\s*;?\s*</script>";
    FENIX_MASTER = r#""hls_master_url"\s*:\s*"([^"]+)""#;
    RESOLUTION = r"RESOLUTION=\d+x(\d+)";
    PLAYERJS_FILE = r#"file\s*:\s*['"](https?://[^'"]+)['"]"#;
    DIRECT_VIDEO = r#"https?://[^'"\s<>]+?\.(?:m3u8|mp4)(?:\?[^'"\s<>]*)?"#;
    TAG = r"<[^>]+>";
}

fn group<'a>(pattern: &Regex, text: &'a str, index: usize) -> &'a str {
    pattern.captures(text).and_then(|m| m.get(index)).map_or("", |m| m.as_str())
}

fn plain(value: &str) -> String {
    html_escape::decode_html_entities(&TAG.replace_all(value, "")).trim().to_string()
}

fn absolute(url: &str) -> String {
    if url.is_empty() {
        return String::new();
    }
    let base = url::Url::parse(BASE_URL).unwrap();
    base.join(url).map_or_else(|_| url.to_string(), |u| u.to_string())
}

/// Search results and catalog pages share the same story blocks.
fn parse_stories(page: &str, kind: ItemKind) -> Vec<Item> {
    STORY
        .captures_iter(page)
        .filter_map(|m| {
            let block = m.get(1).or(m.get(2))?.as_str();
            let title = STORY_TITLE.captures(block)?;
            let data = json!({
                // "Додано 4 СУБ (Morys) / 4 СУБ 4 ОЗВ (Рідний Голос)": changes with every release
                "added": plain(group(&STORY_ADDED, block, 1)),
                // "3 з 12 (24 хв.)"
                "episodes_text": plain(group(&STORY_EPISODES, block, 1)),
                "year": STORY_YEAR.captures(block).and_then(|m| m.get(1).or(m.get(2))?.as_str().parse::<i64>().ok()),
            });
            Some(
                Item::new(kind, plain(&title[2]), absolute(group(&STORY_POSTER, block, 1)), &title[1])
                    .with("data", data),
            )
        })
        .collect()
}

fn parse_anime(page: &str, url: &str) -> Result<Anime> {
    let mut title = plain(group(&PAGE_TITLE, page, 2));
    if title.is_empty() {
        let og = plain(group(&PAGE_OG_TITLE, page, 1));
        title = og.strip_suffix(" українською онлайн").unwrap_or(&og).to_string();
    }
    let news_id = group(&PAGE_NEWS_ID, page, 1);
    if news_id.is_empty() {
        return Err(anyhow!("no player on the page {url}"));
    }
    let xfname = group(&PAGE_XFNAME, page, 1);
    let mut extra = Extra::new();
    extra.insert("url".into(), url.into());
    extra.insert("news_id".into(), news_id.into());
    extra.insert("xfname".into(), if xfname.is_empty() { "playlist" } else { xfname }.into());
    extra.insert("user_hash".into(), group(&PAGE_HASH, page, 1).into());
    let data = json!({
        // the site knows the MAL entry of some titles: used to link it automatically
        "mal_id": group(&PAGE_TITLE, page, 1).parse::<i64>().ok(),
        "status": group(&PAGE_STATUS, page, 1),
        "episodes_text": group(&PAGE_STATUS, page, 2),
    });
    extra.insert("data".into(), data);
    Ok(Anime {
        title,
        thumbnail: group(&PAGE_POSTER, page, 1).into(),
        description: plain(group(&PAGE_DESCRIPTION, page, 1)),
        extra,
    })
}

/// "СУБТИТРИ" -> "Субтитри"
fn label(text: &str) -> String {
    let text = plain(text);
    let upper = text.chars().any(char::is_uppercase) && !text.chars().any(char::is_lowercase);
    if !upper {
        return text;
    }
    let mut chars = text.chars();
    chars.next().map(|c| c.to_string() + &chars.as_str().to_lowercase()).unwrap_or_default()
}

/// The largest episode number of the title: "9 з 10" -> 10, "4 з ХХ" -> 4, "" -> None.
fn episodes_total(text: &str) -> Option<i64> {
    let text = text.split('(').next().unwrap_or_default();
    NUMBER.find_iter(text).filter_map(|m| m.as_str().parse().ok()).max()
}

/// Episode numbers of one playlist (a team on a player), in the playlist order.
///
/// Some teams number by the whole franchise: "1 серія" ... "8 серія", "49 серія" is the 9th one. A number above
/// the title episodes count (or a big jump when it is unknown) is replaced by the position. None: not a numbered
/// episode (ОВА, Фільм, Спешл).
fn ordinals(names: &[&str], total: Option<i64>) -> Vec<Option<i64>> {
    let mut previous = 0;
    names
        .iter()
        .map(|name| {
            let mut number: i64 = NUMBER.find(name)?.as_str().parse().ok()?;
            let continuous = match total {
                Some(total) if total > 0 => number > total,
                _ => number > previous + MAX_GAP,
            };
            if continuous || number <= previous {
                number = previous + 1;
            }
            previous = number;
            Some(number)
        })
        .collect()
}

fn player_rank(url: &str) -> usize {
    PLAYER_ORDER.iter().position(|name| netloc(url).contains(name)).unwrap_or(PLAYER_ORDER.len())
}

/// Episodes with their players, sorted by number.
fn parse_playlists(response: &str, episodes_text: &str) -> Vec<Episode> {
    let labels: HashMap<&str, String> =
        LIST_ITEM.captures_iter(response).map(|m| (m.get(1).unwrap().as_str(), label(&m[2]))).collect();
    // in the order of the site
    let mut playlists: Vec<(&str, Vec<(String, String)>)> = Vec::new();
    for m in VIDEO_ITEM.captures_iter(response) {
        let id = m.get(2).unwrap().as_str();
        let video = (html_escape::decode_html_entities(&m[1]).into_owned(), plain(&m[3]));
        match playlists.iter_mut().find(|(known, _)| *known == id) {
            Some((_, videos)) => videos.push(video),
            None => playlists.push((id, vec![video])),
        }
    }

    let total = episodes_total(episodes_text);
    let mut numbered: Vec<(i64, String, Vec<Value>)> = Vec::new();
    // ОВА, Фільм, Спешл
    let mut special: Vec<(String, Vec<Value>)> = Vec::new();
    for (id, videos) in &playlists {
        // "0_1_0_1" -> labels of "0_1" (type), "0_1_0" (team), "0_1_0_1" (player)
        let path = id.match_indices('_').map(|(i, _)| &id[..i]).skip(1).chain([*id]);
        let title = path
            .filter_map(|p| labels.get(p))
            .filter(|l| !l.is_empty() && !PLAYER_LABEL.is_match(l))
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        let names: Vec<&str> = videos.iter().map(|(_, name)| name.as_str()).collect();
        for ((url, name), ordinal) in videos.iter().zip(ordinals(&names, total)) {
            let title = if title.is_empty() { netloc(url) } else { &title };
            let source = json!({"title": title, "url": url});
            let Some(ordinal) = ordinal else {
                match special.iter_mut().find(|(known, _)| known == name) {
                    Some((_, sources)) => sources.push(source),
                    None => special.push((name.clone(), vec![source])),
                }
                continue;
            };
            match numbered.iter_mut().find(|(known, ..)| *known == ordinal) {
                Some((_, _, sources)) => sources.push(source),
                None => {
                    let title = if PLAIN_EPISODE.is_match(name) { String::new() } else { name.clone() };
                    numbered.push((ordinal, title, vec![source]));
                }
            }
        }
    }
    numbered.sort_by_key(|(ordinal, ..)| *ordinal);
    let last = numbered.last().map_or(0, |(ordinal, ..)| *ordinal);
    let special = special.into_iter().zip(1..).map(|((title, sources), i)| (last + i, title, sources));
    numbered
        .into_iter()
        .chain(special)
        .map(|(ordinal, title, mut sources)| {
            sources.sort_by_key(|s| player_rank(s["url"].as_str().unwrap_or_default()));
            let mut extra = Map::new();
            extra.insert("sources".into(), sources.into());
            Episode { title, ordinal, extra }
        })
        .collect()
}

fn fenix_video(page: &str) -> Result<Video> {
    let access = group(&FENIX_ACCESS, page, 1);
    let master = group(&FENIX_MASTER, page, 1).replace("\\/", "/");
    if access.is_empty() || master.is_empty() {
        return Err(anyhow!("fenixplay: no video on the page"));
    }
    let config: Value = serde_json::from_str(access)?;
    // media-delivery.js: the gateway origin + url prefix + media path, the token as a query param
    let master = url::Url::parse(BASE_URL)?.join(&master)?;
    let part = |key: &str| json_text(&config[key]).trim_end_matches('/').to_string();
    let query = master.query().map(|q| format!("{q}&")).unwrap_or_default();
    let token = json_text(&config["token"]);
    let url = format!("{}{}{}?{query}token={token}", part("origin"), part("url_prefix"), master.path());
    Ok(Video::new("m3u8", 1080, url))
}

fn generic_video(page: &str, player_url: &str) -> Result<Video> {
    let page = page.replace("\\/", "/");
    let direct = || DIRECT_VIDEO.find(&page).map(|m| m.as_str());
    let url = Some(group(&PLAYERJS_FILE, &page, 1)).filter(|u| !u.is_empty()).or_else(direct);
    let host = netloc(player_url);
    let url = url.ok_or_else(|| anyhow!("{host}: no video link on the player page (blocked or not supported)"))?;
    let kind = if url.split('?').next().unwrap_or(url).contains(".mp4") { "mp4" } else { "m3u8" };
    let scheme = player_url.split("//").next().unwrap_or("https:");
    Ok(Video::new(kind, 1080, url).header("Referer", format!("{scheme}//{host}/")))
}

/// The highest variant of the master playlist (mpv picks the stream itself, this is for the quality label).
async fn fenix_quality(http: &Http, url: &str) -> Option<i64> {
    let text = http.get(url).header("User-Agent", HEADERS[1].1).text().await.ok()?;
    RESOLUTION.captures_iter(&text).filter_map(|m| m[1].parse().ok()).max()
}

#[async_trait]
impl Extractor for Anitube {
    fn name(&self) -> &'static str {
        "anitube"
    }

    fn base_url(&self) -> &'static str {
        BASE_URL
    }

    async fn search(&self, http: &Http, query: &str) -> Result<Vec<Item>> {
        let form = [("do", "search"), ("subaction", "search"), ("story", query)];
        let request = http.post(format!("{BASE_URL}/index.php?do=search")).headers(&HEADERS).form(&form);
        Ok(parse_stories(&request.text().await?, ItemKind::Search))
    }

    async fn ongoing(&self, http: &Http) -> Result<Vec<Item>> {
        let mut stories = Vec::new();
        for page in 1..=ONGOING_PAGES {
            let path = if page == 1 { "/anime/".to_string() } else { format!("/anime/page/{page}/") };
            let text = http.get(format!("{BASE_URL}{path}")).headers(&HEADERS).text().await?;
            stories.extend(parse_stories(&text, ItemKind::Ongoing));
        }
        Ok(stories)
    }

    async fn anime(&self, http: &Http, item: &Item) -> Result<Anime> {
        parse_anime(&http.get(&item.url).headers(&HEADERS).text().await?, &item.url)
    }

    async fn episodes(&self, http: &Http, anime: &Anime) -> Result<Vec<Episode>> {
        let field = |key: &str| json_text(anime.extra.get(key).unwrap_or(&Value::Null));
        let params = [("news_id", field("news_id")), ("xfield", field("xfname")), ("user_hash", field("user_hash"))];
        let answer: Value = http
            .get(format!("{BASE_URL}/engine/ajax/playlists.php"))
            .header("User-Agent", HEADERS[1].1)
            .header("Referer", &field("url"))
            .query(&params)
            .json()
            .await?;
        if answer["success"] != true {
            return Ok(Vec::new());
        }
        let episodes_text = json_text(&anime.extra["data"]["episodes_text"]);
        Ok(parse_playlists(&json_text(&answer["response"]), &episodes_text))
    }

    async fn sources(&self, _http: &Http, episode: &Episode) -> Result<Vec<Source>> {
        let sources = episode.extra["sources"].as_array().into_iter().flatten();
        Ok(sources.map(|s| Source::new(json_text(&s["title"]), json_text(&s["url"]))).collect())
    }

    async fn videos(&self, http: &Http, source: &Source) -> Result<Vec<Video>> {
        let host = netloc(&source.url);
        let page = tokio::time::timeout(PLAYER_TIMEOUT, http.get(&source.url).headers(&HEADERS).text()).await;
        let page = page.map_err(|_| {
            anyhow!("{host} did not answer in {}s (down or blocked in your network)", PLAYER_TIMEOUT.as_secs())
        })??;
        if !host.contains("fenixplay") {
            return Ok(vec![generic_video(&page, &source.url)?]);
        }
        let mut video = fenix_video(&page)?;
        if let Some(quality) = fenix_quality(http, &video.url).await {
            video.quality = quality;
        }
        Ok(vec![video])
    }
}

pub struct Anitube;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stories() {
        let page = r#"<article class="story"><h2 class="x"><a href="https://anitube.in.ua/1-a.html">Наруто &amp; Ко</a>
            </h2><img data-src="/uploads/1.jpg"><div class="story_link"><a href="x">Додано <b>4 СУБ</b></a></div>
            <dl><dt>Серій:</dt> 3 з 12 (24 хв.)</dl><a href="/xfsearch/year/2024/">2024</a></article>"#;
        let items = parse_stories(page, ItemKind::Search);
        assert_eq!(items[0].title, "Наруто & Ко");
        assert_eq!(items[0].thumbnail, "https://anitube.in.ua/uploads/1.jpg");
        assert_eq!(items[0].data()["added"], "Додано 4 СУБ");
        assert_eq!(items[0].data()["episodes_text"], "3 з 12 (24 хв.)");
        assert_eq!(items[0].data()["year"], 2024);
    }

    #[test]
    fn found_stories() {
        let page = r#"<div class="box as-box"><div class="news_2 as-news"><div class="title2" title="Наруто"><a
            href="https://anitube.in.ua/1816-nar.html">Наруто</a></div><img class="xfieldimage poster" src="/u/1.jpg">
            <span class="news_link"><a href="x">Перегляд</a></span><dt>Рік виходу аніме:</dt> 2002 <hr>
            <dt>Серій:</dt> 220 з 220 (23 хв.) <hr></div><div class="clr"></div></div>"#
            .replace("<a\n            href", "<a href");
        let items = parse_stories(&page, ItemKind::Search);
        assert_eq!(items[0].title, "Наруто");
        assert_eq!(items[0].url, "https://anitube.in.ua/1816-nar.html");
        assert_eq!(items[0].thumbnail, "https://anitube.in.ua/u/1.jpg");
        assert_eq!(items[0].data()["episodes_text"], "220 з 220 (23 хв.)");
        assert_eq!(items[0].data()["year"], 2002);
    }

    #[test]
    fn numbering() {
        let check = |names: &[&str], total, expected: &[Option<i64>]| assert_eq!(ordinals(names, total), expected);
        check(&["1 серія", "2 серія", "49 серія"], None, &[Some(1), Some(2), Some(3)]);
        check(&["1 серія", "ОВА", "5 серія"], Some(12), &[Some(1), None, Some(5)]);
        check(&["13 серія", "14 серія"], Some(12), &[Some(1), Some(2)]);
        assert_eq!(episodes_total("9 з 10 (24 хв.)"), Some(10));
        assert_eq!(episodes_total("4 з ХХ"), Some(4));
        assert_eq!(episodes_total(""), None);
    }

    #[test]
    fn playlists() {
        let response = r#"<li data-id="0_0">СУБТИТРИ</li><li data-id="0_1">ОЗВУЧЕННЯ</li>
            <li data-id="0_1_0">Рідний Голос</li><li data-id="0_1_0_0">ПЛЕЄР ASHDI</li>
            <li data-id="0_1_0_1">ПЛЕЄР FENIX</li>
            <li data-file="https://ashdi.vip/vod/1" data-id="0_1_0_0">1 серія</li>
            <li data-file="https://ashdi.vip/vod/9" data-id="0_1_0_0">ОВА</li>
            <li data-file="https://fenixplay.xyz/e/1?a=1&amp;b=2" data-id="0_1_0_1">1 серія</li>"#;
        let episodes = parse_playlists(response, "1 з 12");
        assert_eq!(episodes.len(), 2);
        assert_eq!((episodes[0].ordinal, episodes[0].title.as_str()), (1, ""));
        let first = &episodes[0].extra["sources"][0];
        assert_eq!(first["title"], "Озвучення Рідний Голос");
        assert_eq!(first["url"], "https://fenixplay.xyz/e/1?a=1&b=2");
        assert_eq!((episodes[1].ordinal, episodes[1].title.as_str()), (2, "ОВА"));
    }

    #[test]
    fn players() {
        let page = r#"<script>window.FENIX_MEDIA_ACCESS = {"origin": "https://m.x/", "url_prefix": "/p/", "token": "T"};
            </script>"hls_master_url":"https:\/\/cdn\/a\/master.m3u8?v=1""#;
        assert_eq!(fenix_video(page).unwrap().url, "https://m.x/p/a/master.m3u8?v=1&token=T");
        let video = generic_video("file:\"https:\\/\\/a\\/v.mp4\"", "https://ashdi.vip/vod/1").unwrap();
        assert_eq!((video.kind.as_str(), video.url.as_str()), ("mp4", "https://a/v.mp4"));
        assert_eq!(video.headers["Referer"], "https://ashdi.vip/");
        assert!(generic_video("nothing", "https://ashdi.vip/vod/1").is_err());
    }
}
