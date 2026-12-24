//! Kodik: the page of the player has signed parameters for its API, the API answers with encoded links.

use std::sync::{LazyLock, Mutex};

use anyhow::{Result, anyhow};
use base64::Engine;
use regex::Regex;
use serde_json::Value;

use super::super::html::{attr, find, must_find, one, parse};
use super::super::playerjs::BASE64;
use crate::common::http::{Http, Response};
use crate::common::model::Video;
use crate::common::utils::netloc;

/// The player lives on many domains (kodik.info, aniqit.com, kodikplayer.com): known by the path.
static URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^https://(www\.)?\w{5,32}\.\w{2,6}/(?:serial?|season|video|film)/\d+/\w+/\d{3,4}p").unwrap()
});
/// The path of the API changes from time to time: read from the player script and kept until it stops working.
static API_PATH: Mutex<Option<String>> = Mutex::new(None);

pub fn matches(url: &str) -> bool {
    URL.is_match(url)
}

fn payload(page: &str) -> Result<Vec<(&'static str, String)>> {
    const VARIABLES: [(&str, &str); 6] = [
        ("d", "domain"),
        ("d_sign", "d_sign"),
        ("pd", "pd"),
        ("pd_sign", "pd_sign"),
        ("ref", "ref"),
        ("ref_sign", "ref_sign"),
    ];
    let mut payload = Vec::new();
    for (name, variable) in VARIABLES {
        let pattern = format!(r#"var\s*{variable}\s+=\s+['"](.*?)['"];"#);
        payload.push((name, must_find(variable, &pattern, page)?));
    }
    for name in ["type", "hash", "id"] {
        let pattern = format!(r#"vInfo\.{name} = ['"](.*?)['"];"#);
        payload.push((name, must_find(name, &pattern, page)?));
    }
    payload.push(("bad_user", "false".into()));
    payload.push(("info", "{}".into()));
    payload.push(("cdn_is_working", "true".into()));
    Ok(payload)
}

async fn read_api_path(http: &Http, host: &str, script: &str) -> Result<String> {
    let code = http.get(format!("https://{host}{script}")).text().await?;
    let encoded = must_find("API path", r#"\$\.ajax[^)]+atob\(["'](\w+=*)['"]\)"#, &code)?;
    let path = String::from_utf8(BASE64.decode(encoded)?)?;
    *API_PATH.lock().unwrap() = Some(path.clone());
    Ok(path)
}

pub async fn videos(http: &Http, url: &str) -> Result<Vec<Video>> {
    let response = http.get(url).send().await?;
    let page = response.text();
    if page.contains("<div class=\"message\">Видео не найдено</div>") {
        return Err(anyhow!("kodik: the video is deleted"));
    }
    if !response.status.is_success() {
        return Err(anyhow!("kodik returns code {}", response.status.as_u16()));
    }
    let payload = payload(&page)?;
    let script = {
        let doc = parse(&page);
        attr(one(doc.root_element(), "head > script[type=\"text/javascript\"][src*=\"assets/js\"]")?, "src")
    };
    let host = netloc(url);
    let origin = format!("https://{host}");
    let ask = async |path: &str| -> Result<Response> {
        let request = http
            .post(format!("https://{host}{path}"))
            .header("Origin", &origin)
            .header("Referer", url)
            .header("Accept", "application/json, text/javascript, */*; q=0.01")
            .form(&payload);
        Ok(request.send().await?)
    };
    let known = API_PATH.lock().unwrap().clone();
    let mut answer = match &known {
        Some(path) => ask(path).await?,
        None => ask(&read_api_path(http, host, &script).await?).await?,
    };
    if known.is_some() && !answer.status.is_success() {
        answer = ask(&read_api_path(http, host, &script).await?).await?;
    }
    if !answer.status.is_success() {
        // may happen to fresh episodes: «Кэш: Ошибка манифеста»
        let message = find("<div class=\"message\">(.*?)</div>", &answer.text());
        let message = message.unwrap_or_else(|| format!("code {}", answer.status.as_u16()));
        return Err(anyhow!("kodik: {message}, try later"));
    }
    let answer: Value = answer.json()?;
    links(&answer["links"])
}

/// The letters are rotated by 18 over base64.
fn decode(encoded: &str) -> Result<String> {
    let absolute = |url: String| if url.starts_with("https") { url } else { format!("https:{url}") };
    if encoded.ends_with(".m3u8") {
        return Ok(absolute(encoded.into()));
    }
    let rotate = |c: char, first: u8| ((c as u8 - first + 18) % 26 + first) as char;
    let text: String = encoded
        .chars()
        .map(|c| match c {
            'A'..='Z' => rotate(c, b'A'),
            'a'..='z' => rotate(c, b'a'),
            c => c,
        })
        .collect();
    Ok(absolute(String::from_utf8(BASE64.decode(text.trim_end_matches('='))?)?))
}

fn links(links: &Value) -> Result<Vec<Video>> {
    let mut videos = Vec::new();
    // old titles may have no 720p
    for quality in [360, 480, 720] {
        let Some(src) = links[quality.to_string()][0]["src"].as_str() else { continue };
        let mut url = decode(src)?;
        if quality == 720 {
            // the API gives the 480p link here
            url = url.replace("/480.mp4:", "/720.mp4:");
        }
        videos.push(Video::new("m3u8", quality, url));
    }
    Ok(videos)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn encode(url: &str) -> String {
        let rotate = |c: char, first: u8| ((c as u8 - first + 8) % 26 + first) as char;
        let text = base64::engine::general_purpose::STANDARD_NO_PAD.encode(url);
        text.chars()
            .map(|c| match c {
                'A'..='Z' => rotate(c, b'A'),
                'a'..='z' => rotate(c, b'a'),
                c => c,
            })
            .collect()
    }

    #[test]
    fn urls() {
        assert!(matches("https://kodik.info/seria/1133512/04d5f7824ba3563bd78e44a22451bb45/720p"));
        assert!(matches("https://aniqit.com/video/72755/dc966c03a7cb719dac577d8004a9b091/720p?x=1"));
        assert!(!matches("https://aniboom.one/embed/1"));
    }

    #[test]
    fn decoded_links() {
        let url = "//cloud.kodik-storage.com/a/480.mp4:hls:manifest.m3u8";
        let answer = json!({
            "360": [{"src": "//a/360.mp4:hls:manifest.m3u8"}],
            "480": [{"src": encode(url)}],
            "720": [{"src": encode(url)}],
        });
        let videos = links(&answer).unwrap();
        assert_eq!(videos[0].url, "https://a/360.mp4:hls:manifest.m3u8");
        assert_eq!(videos[1].url, format!("https:{url}"));
        assert_eq!(videos[2].url, format!("https:{}", url.replace("480", "720")));
    }

    #[test]
    fn page_payload() {
        let page = "var domain = \"a.me\"; var d_sign = \"1\"; var pd = \"k\"; var pd_sign = \"2\"; \
                    var ref = \"\"; var ref_sign = \"3\"; vInfo.type = 'seria'; vInfo.hash = 'h'; vInfo.id = '5';";
        let payload = payload(page).unwrap();
        assert!(payload.contains(&("d", "a.me".into())) && payload.contains(&("id", "5".into())));
        assert!(super::payload("").is_err());
    }
}
