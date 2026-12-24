//! Playlists for the players, and checks of what the sites put into them.

use url::Url;

use super::model::Video;

/// The video link from the site is not a plain http(s) url: the player could take it for a file or an option.
#[derive(Debug, thiserror::Error)]
#[error("unsafe video url: {0:?}")]
pub struct UnsafeVideoUrl(pub String);

/// Text from a site as a single line: a line break would start a new playlist entry or HTTP header.
pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The video url if it is http(s) without spaces or control characters.
pub fn checked_url(url: &str) -> Result<&str, UnsafeVideoUrl> {
    let plain = !url.chars().any(|c| c.is_whitespace() || c.is_control());
    match Url::parse(url) {
        Ok(parsed) if plain && matches!(parsed.scheme(), "http" | "https") => Ok(url),
        _ => Err(UnsafeVideoUrl(url.into())),
    }
}

pub fn playlist(videos: &[(Video, String)]) -> Result<String, UnsafeVideoUrl> {
    let mut items = vec!["#EXTM3U".to_string()];
    for (video, title) in videos {
        items.push(format!("#EXTINF:0,{}\n{}", one_line(title), checked_url(&video.url)?));
    }
    Ok(items.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlists() {
        let video = |url: &str| Video::new("m3u8", 1080, url);
        let items = [(video("https://a/1.m3u8"), "One\n#EXTINF".into()), (video("http://b/2"), "Two".into())];
        assert_eq!(
            playlist(&items).unwrap(),
            "#EXTM3U\n\n#EXTINF:0,One #EXTINF\nhttps://a/1.m3u8\n\n#EXTINF:0,Two\nhttp://b/2"
        );
        assert!(playlist(&[(video("file:///etc/passwd"), String::new())]).is_err());
    }

    #[test]
    fn unsafe_urls() {
        for url in ["", "_", "--script=x", "file:///x", "https://a/b c", "https://a/\nhttps://b", "http://[x/"] {
            assert!(checked_url(url).is_err(), "{url:?}");
        }
        assert!(checked_url("HTTPS://a/b.m3u8?x=1").is_ok());
    }
}
