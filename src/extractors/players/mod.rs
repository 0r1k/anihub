//! Video hostings: direct links from the address of a player.

mod kodik;

use std::sync::LazyLock;

use anyhow::{Result, anyhow};
use regex::Regex;
use serde_json::Value;

use super::html::{attr, find, one, parse};
use crate::common::http::Http;
use crate::common::model::{Video, text};
use crate::common::utils::netloc;

static ANIBOOM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^https://(www.)?aniboom\.one/").unwrap());
static AKSOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^https?://(www\.)?(player)?\.aksor(\.yani)?\.tv/video").unwrap());
static SIBNET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^https?://(www\.)?video\.sibnet").unwrap());
static CSST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^https?://(www\.)?csst\.online/embed/\d+").unwrap());
static CDNVIDEOHUB: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^https?://(www\.)?animego\.\w+/cdn\-iframe/\d+/[^/]+/\d+/\d+").unwrap());

const CDNVIDEOHUB_API: &str = "https://plapi.cdnvideohub.com/api/v1/player/sv";
const JSON: &str = "application/json, text/plain, */*";

/// Videos of the player, empty if it has none (deleted, not uploaded yet).
pub async fn videos(http: &Http, url: &str) -> Result<Vec<Video>> {
    if kodik::matches(url) {
        kodik::videos(http, url).await
    } else if ANIBOOM.is_match(url) {
        let request = http.get(url).header("Referer", "https://animego.org/");
        let response = request.send().await?;
        if response.status.as_u16() == 404 {
            return Err(anyhow!("aniboom has no such video (or does not show it in your country)"));
        }
        aniboom(&response.text())
    } else if AKSOR.is_match(url) {
        aksor(http, url).await
    } else if SIBNET.is_match(url) {
        Ok(sibnet(&http.get(url).text().await?, url))
    } else if CSST.is_match(url) {
        Ok(csst(&http.get(url).text().await?))
    } else if CDNVIDEOHUB.is_match(url) {
        animego_cdnvideohub(http, url).await
    } else {
        Err(anyhow!("the player {} is not supported", netloc(url)))
    }
}

fn aniboom(page: &str) -> Result<Vec<Video>> {
    let data: Value = {
        let doc = parse(page);
        serde_json::from_str(&attr(one(doc.root_element(), "#video[data-parameters]")?, "data-parameters"))?
    };
    // a JSON string inside of the JSON
    let src = |key: &str| -> Option<String> {
        let value = match &data[key] {
            Value::String(s) => serde_json::from_str(s).ok()?,
            value => value.clone(),
        };
        value["src"].as_str().filter(|s| s.starts_with("http")).map(String::from)
    };
    let video = |kind: &str, url: String| {
        Video::new(kind, 1080, url)
            // the hosting refuses names in lower case
            .header("Referer", "https://aniboom.one/")
            .header("Origin", "https://aniboom.one")
            // without it the download is slow
            .header("Accept-Language", "ru-RU")
    };
    let (dash, hls) = (src("dash"), src("hls"));
    let mut videos = Vec::new();
    // sometimes the hosting gives the m3u8 link here too
    if let Some(dash) = dash.filter(|d| !d.ends_with(".m3u8") || hls.is_none()) {
        videos.push(video(if dash.ends_with(".m3u8") { "m3u8" } else { "mpd" }, dash));
    }
    videos.extend(hls.map(|hls| video("m3u8", hls)));
    Ok(videos)
}

async fn aksor(http: &Http, url: &str) -> Result<Vec<Video>> {
    let path = url.split('?').next().unwrap_or(url);
    let id = path.rsplit('/').next().unwrap_or_default();
    let request = http
        .get(format!("https://player.aksor.tv/api/video/{id}"))
        .header("Accept", "application/json")
        .header("Referer", "https://old.yummyani.me/");
    let answer: Value = request.json().await?;
    Ok(aksor_videos(&answer["qualities"]))
}

fn aksor_videos(qualities: &Value) -> Vec<Video> {
    const QUALITIES: [(&str, i64); 6] =
        [("q360", 360), ("q480", 480), ("q720", 720), ("q1080", 1080), ("q2k", 2048), ("q4k", 4096)];
    let video = |(key, quality): (&str, i64)| {
        let url = qualities[key].as_str().filter(|u| !u.is_empty())?;
        let path = url.split('?').next().unwrap_or(url);
        Some(Video::new(path.rsplit('.').next().unwrap_or("mp4"), quality, url))
    };
    QUALITIES.into_iter().filter_map(video).collect()
}

fn sibnet(page: &str, referer: &str) -> Vec<Video> {
    let path = find(r#""(/v/.*?\.mp4)""#, page);
    path.map(|p| Video::new("mp4", 480, format!("https://video.sibnet.ru{p}")).header("Referer", referer))
        .into_iter()
        .collect()
}

fn csst(page: &str) -> Vec<Video> {
    static LINKS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\[(\d{3,4})p\](https?://(?:www\.)?.*?\.mp4)").unwrap());
    LINKS.captures_iter(page).take(4).map(|m| Video::new("mp4", m[1].parse().unwrap_or(0), &m[2])).collect()
}

/// Videos of the title on cdnvideohub: an entry per episode and dub.
pub async fn cdnvideohub_playlist(http: &Http, publisher: &str, aggregator: &str, id: &str) -> Result<Vec<Value>> {
    let request = http.get(format!("{CDNVIDEOHUB_API}/playlist")).header("Accept", JSON).query(&[
        ("pub", publisher),
        ("aggr", aggregator),
        ("id", id),
    ]);
    let mut answer: Value = request.json().await?;
    Ok(match answer["items"].take() {
        Value::Array(items) => items,
        _ => Vec::new(),
    })
}

/// `page`: the address of the player on the site, videos are given only to the sites which show them.
pub async fn cdnvideohub_videos(http: &Http, id: &str, page: &str) -> Result<Vec<Video>> {
    let origin = format!("https://{}", crate::common::utils::netloc(page));
    let request = http
        .get(format!("{CDNVIDEOHUB_API}/video/{id}"))
        .header("Accept", JSON)
        .header("Referer", &format!("{origin}/"))
        .header("Origin", &origin);
    let answer: Value = request.json().await?;
    Ok(cdnvideohub_sources(&answer["sources"], http.user_agent()))
}

fn cdnvideohub_sources(sources: &Value, user_agent: &str) -> Vec<Video> {
    const QUALITIES: [(&str, i64); 9] = [
        ("mpegTinyUrl", 144),
        ("mpegLowestUrl", 240),
        ("mpegLowUrl", 360),
        ("mpegMediumUrl", 480),
        ("mpegHighUrl", 720),
        ("mpegFullHdUrl", 1080),
        ("mpegQhdUrl", 1440),
        ("mpeg2kUrl", 2048),
        ("mpeg4kUrl", 4096),
    ];
    let link = |key: &str| sources[key].as_str().filter(|u| !u.is_empty());
    let video = |kind: &str, quality, url: &str| Video::new(kind, quality, url).header("User-Agent", user_agent);
    let mut videos: Vec<Video> =
        QUALITIES.into_iter().filter_map(|(key, quality)| Some(video("mp4", quality, link(key)?))).collect();
    if let Some(best) = videos.last().map(|v| v.quality) {
        videos.extend(link("hlsUrl").map(|url| video("m3u8", best, url)));
        videos.extend(link("dashUrl").map(|url| video("mpd", best, url)));
    }
    videos
}

/// `https://animego.me/cdn-iframe/47158/Dream Cast/1/1`: id, dub, season, episode.
async fn animego_cdnvideohub(http: &Http, url: &str) -> Result<Vec<Video>> {
    let path = url.split("cdn-iframe/").nth(1).unwrap_or_default().trim();
    let &[_, dub, season, episode] = path.split('/').collect::<Vec<_>>().as_slice() else {
        return Err(anyhow!("unknown player address"));
    };
    let dub = super::playerjs::unquote(dub);
    let page = http.get(url).header("Referer", "https://animego.me").text().await?;
    let (title, publisher, aggregator) = {
        let doc = parse(&page);
        let player = one(doc.root_element(), "video-player")?;
        (attr(player, "data-title-id"), attr(player, "data-publisher-id"), attr(player, "data-aggregator"))
    };
    let found = cdnvideohub_playlist(http, &publisher, &aggregator, &title).await?;
    let same =
        |v: &&Value| text(&v["episode"]) == episode && text(&v["season"]) == season && v["voiceStudio"] == dub.as_str();
    match found.iter().find(same) {
        Some(video) => cdnvideohub_videos(http, &text(&video["vkId"]), url).await,
        None => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn aniboom_links() {
        let page = |dash: &str| {
            let data = json!({
                "dash": json!({"src": dash}).to_string(),
                "hls": json!({"src": "https://a/master_device.m3u8"}).to_string(),
            });
            let data = data.to_string().replace('"', "&quot;");
            format!("<div id=\"video\" data-parameters=\"{data}\"></div>")
        };
        let kinds = |page: &str| -> Vec<String> { aniboom(page).unwrap().into_iter().map(|v| v.kind).collect() };
        assert_eq!(kinds(&page("https://a/x.mpd")), ["mpd", "m3u8"]);
        assert_eq!(kinds(&page("https://a/master_device.m3u8")), ["m3u8"]);
        assert!(aniboom("<html></html>").is_err());
    }

    #[test]
    fn simple_players() {
        let found = sibnet("player.src([{src: \"/v/abc/1.mp4\"}])", "https://video.sibnet.ru/x");
        assert_eq!(found[0].url, "https://video.sibnet.ru/v/abc/1.mp4");
        assert_eq!(found[0].headers["Referer"], "https://video.sibnet.ru/x");
        let found = csst("file:\"[360p]https://a/1.mp4,[720p]https://a/2.mp4\"");
        assert_eq!(found.iter().map(|v| v.quality).collect::<Vec<_>>(), [360, 720]);
        let found = aksor_videos(&json!({"q1080": "https://a/x.mp4", "q360": "https://a/y.m3u8", "q4k": null}));
        assert_eq!(
            found.iter().map(|v| (v.quality, v.kind.as_str())).collect::<Vec<_>>(),
            [(360, "m3u8"), (1080, "mp4")]
        );
    }

    #[test]
    fn cdnvideohub_links() {
        let sources = json!({"hlsUrl": "https://a/h", "dashUrl": "https://a/d", "mpegHighUrl": "https://a/720",
            "mpegLowUrl": "https://a/360", "mpeg4kUrl": ""});
        let found = cdnvideohub_sources(&sources, "UA");
        let found: Vec<_> = found.iter().map(|v| (v.kind.as_str(), v.quality)).collect();
        assert_eq!(found, [("mp4", 360), ("mp4", 720), ("m3u8", 720), ("mpd", 720)]);
    }

    #[test]
    fn urls() {
        assert!(AKSOR.is_match("https://player.aksor.tv/video/be348c0423c77acd06f24bcbee51c5fc"));
        assert!(CDNVIDEOHUB.is_match("https://animego.me/cdn-iframe/47158/Dream Cast/1/1"));
        assert!(CSST.is_match("https://csst.online/embed/12"));
    }
}
