//! The encoded playlist of the Dream Cast player.
//!
//! The player script is packed ("eval(function(p,a,c,k,e,d)...") and has an encoded config inside. The config
//! has junk strings (`bk0`..`bk4`) that are put into the base64 of the playlist. The decoding was researched by
//! <https://github.com/barsikus007>.

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::alphabet::STANDARD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use regex::{Captures, Regex};
use serde_json::Value;

/// Sites are careless with the padding.
pub const BASE64: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

const LETTERS: &[u8; 52] = b"ABCDEFGHIJKLMabcdefghijklmNOPQRSTUVWXYZnopqrstuvwxyz";
/// The alphabet of the script is rotated by its key ("xx???x=xx?x??=" is 14 in a silly code): (-14 + 26) * 2.
const ROTATION: usize = 24;
const JUNK_SEPARATOR: &str = "//";
const PACKED_START: &str = "return p}('";

#[derive(Debug, PartialEq)]
pub struct PlaylistItem {
    pub title: String,
    pub file: String,
}

/// The number in the base of the packer: 0-9a-zA-Z.
fn word(number: usize, base: usize) -> String {
    let digit = number % base;
    let last = match digit {
        0..=9 => (b'0' + digit as u8) as char,
        10..=35 => (b'a' + (digit - 10) as u8) as char,
        _ => char::from_u32(digit as u32 + 29).unwrap_or_default(),
    };
    if number < base { last.to_string() } else { word(number / base, base) + &last.to_string() }
}

fn unpack(script: &str) -> Result<String> {
    let start = script.find(PACKED_START).ok_or_else(|| anyhow!("the player script is not packed"))?;
    let packed = &script[start + PACKED_START.len() - 1..];
    let parts = Regex::new(r"'(.*[^\\])',\s*(\d+),\s*(\d+),\s*'(.*)'\.split")?;
    let parts = parts.captures(packed).ok_or_else(|| anyhow!("unknown packing of the player script"))?;
    let base: usize = parts[2].parse()?;
    let count: usize = parts[3].parse()?;
    if base < 2 {
        return Err(anyhow!("unknown packing of the player script"));
    }
    let words: Vec<&str> = parts[4].split('|').collect();
    let names: std::collections::HashMap<String, &str> =
        (0..count).filter_map(|i| Some((word(i, base), *words.get(i)?))).filter(|(_, name)| !name.is_empty()).collect();
    let replaced = Regex::new(r"\b\w+\b")?.replace_all(&parts[1], |found: &Captures| {
        names.get(&found[0]).map_or_else(|| found[0].to_string(), |name| name.to_string())
    });
    Ok(replaced.into_owned())
}

fn decode_base64(text: &str) -> Result<String> {
    let clean: String = text.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/')).collect();
    // junk left in the text may leave one extra letter
    let clean = &clean[..clean.len() - usize::from(clean.len() % 4 == 1)];
    Ok(String::from_utf8(BASE64.decode(clean)?)?)
}

/// The config is in base64 with the letters in another order (`LETTERS`), "#1...": they are rotated too.
fn decode_config(text: &str) -> Result<String> {
    let (rest, rotation) = match (text.strip_prefix("#1"), text.strip_prefix("#0")) {
        (Some(rest), _) => (rest, ROTATION),
        (_, Some(rest)) => (rest, 0),
        _ => return Ok(text.into()),
    };
    let standard: String = rest
        .chars()
        .map(|c| match LETTERS.iter().position(|l| *l as char == c) {
            Some(i) => STANDARD.as_str().as_bytes()[(i + rotation) % LETTERS.len()] as char,
            None if c == '#' => '+',
            None => c,
        })
        .collect();
    decode_base64(&standard)
}

/// `encodeURIComponent`, but "/" stays.
fn quote(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' | b'/' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub fn unquote(text: &str) -> String {
    // a query parser would take "+" for a space
    let query = format!("x={}", text.replace('+', "%2B").replace('&', "%26"));
    url::form_urlencoded::parse(query.as_bytes()).next().map(|(_, v)| v.into_owned()).unwrap_or_default()
}

fn decode_playlist(config: &Value, encoded: &str) -> Result<Vec<PlaylistItem>> {
    let mut text = encoded.get(2..).unwrap_or_default().to_string();
    for i in (0..5).rev() {
        let junk = config[format!("bk{i}")].as_str().unwrap_or_default();
        if !junk.is_empty() && junk != "undefined" {
            let encoded = base64::engine::general_purpose::STANDARD.encode(quote(junk));
            text = text.replace(&format!("{JUNK_SEPARATOR}{encoded}"), "");
        }
    }
    let json = unquote(&String::from_utf8(BASE64.decode(&text).context("broken playlist")?)?);
    let playlist: Value = serde_json::from_str(&json).context("broken playlist")?;
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    Ok(match &playlist["file"] {
        Value::Array(items) => {
            items.iter().map(|i| PlaylistItem { title: text(&i["title"]), file: text(&i["file"]) }).collect()
        }
        // one episode
        Value::String(file) if !file.is_empty() => vec![PlaylistItem { title: String::new(), file: file.clone() }],
        _ => Vec::new(),
    })
}

/// The playlist of the title page from the player script and the string given to `new Playerjs("...")`.
pub fn playlist(script: &str, encoded: &str) -> Result<Vec<PlaylistItem>> {
    let script = unpack(script)?;
    let config = Regex::new(r#"u:\s*\\\s*['"]([^=]+=[\\]+)\s*['"]"#)?
        .captures(&script)
        .ok_or_else(|| anyhow!("no config in the player script"))?;
    let config: Value = serde_json::from_str(&decode_config(&config[1])?).context("broken player config")?;
    decode_playlist(&config, encoded)
}

#[cfg(test)]
mod tests {
    use base64::engine::general_purpose::STANDARD as B64;
    use serde_json::json;

    use super::*;

    #[test]
    fn unpacks() {
        assert_eq!(word(61, 62), "Z");
        assert_eq!(word(62, 62), "10");
        let packed = "eval(function(p,a,c,k,e,d){return p}('0 1=\\'2\\';3',62,3,'var|name|value'.split('|'),0,{}))";
        assert_eq!(unpack(packed).unwrap(), "var name=\\'value\\';3");
    }

    #[test]
    fn decodes() {
        let rotate = |text: &str| -> String {
            text.chars()
                .map(|c| match STANDARD.as_str()[..52].find(c) {
                    Some(i) => LETTERS[(i + 52 - ROTATION) % 52] as char,
                    None => c,
                })
                .collect()
        };
        let config = json!({"bk0": "junk!", "bk1": "undefined"}).to_string();
        assert_eq!(decode_config(&format!("#1{}\\", rotate(&B64.encode(&config)))).unwrap(), config);

        let playlist = json!({"file": [{"title": "Серия 1", "file": "https://a/1.mpd or https://a/1.m3u8"}]});
        let text = B64.encode(quote(&playlist.to_string()));
        let encoded = format!("#2{}//{}{}", &text[..10], B64.encode(quote("junk!")), &text[10..]);
        let found = decode_playlist(&serde_json::from_str(&config).unwrap(), &encoded).unwrap();
        assert_eq!(found[0].title, "Серия 1");
        assert!(found[0].file.ends_with("1.m3u8"));
    }
}
