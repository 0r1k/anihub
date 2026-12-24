//! Small helpers shared by the whole program.

use std::time::{SystemTime, UNIX_EPOCH};

use url::Url;

pub const PROXY_SCHEMES: [&str; 4] = ["http", "https", "socks5", "socks5h"];
const SCHEMES_TEXT: &str = "http, https, socks5 or socks5h";

/// Unix time in seconds.
pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// Host with the port of an url ("" if it is not an url), as sites and players are told apart by it.
pub fn netloc(url: &str) -> &str {
    let rest = match url.split_once("//") {
        Some((_, rest)) => rest,
        None => return "",
    };
    &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())]
}

/// Validate a proxy url: `scheme://[user:password@]host:port`. Returns the normalized one.
pub fn validate_proxy_url(value: &str) -> Result<String, String> {
    let value = value.trim();
    let Some((scheme, rest)) = value.split_once("://").filter(|(s, r)| !s.is_empty() && !r.is_empty()) else {
        return Err(format!("Missing proxy scheme ({SCHEMES_TEXT})"));
    };
    let scheme = scheme.to_ascii_lowercase();
    if !PROXY_SCHEMES.contains(&scheme.as_str()) {
        return Err(format!("Unsupported proxy scheme '{scheme}', use {SCHEMES_TEXT}"));
    }
    if rest.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("Invalid character in the proxy url".into());
    }
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let (user, address) = match authority.rsplit_once('@') {
        Some((user, address)) => (Some(user), address),
        None => (None, authority),
    };
    // the port is checked on the text: the parser drops the default one (http://host:80)
    let (host, port) = match address.strip_prefix('[').and_then(|a| a.split_once(']')) {
        Some((host, tail)) => (format!("[{host}]"), tail.strip_prefix(':')),
        None => match address.rsplit_once(':') {
            Some((host, port)) => (host.to_string(), Some(port)),
            None => (address.to_string(), None),
        },
    };
    if host.is_empty() || host == "[]" {
        return Err("Missing proxy hostname".into());
    }
    let Some(port) = port.filter(|p| !p.is_empty()) else {
        return Err("Missing proxy port".into());
    };
    let port: u16 = port.parse().map_err(|_| format!("Bad proxy port '{port}'"))?;
    let host = host.to_lowercase();
    let url = match user {
        Some(user) if !user.is_empty() => format!("{scheme}://{user}@{host}:{port}"),
        _ => format!("{scheme}://{host}:{port}"),
    };
    // the parser of the http client is stricter: ask it too
    Url::parse(&url).map_err(|e| e.to_string())?;
    reqwest::Proxy::all(&url).map_err(|e| e.to_string())?;
    Ok(url)
}

/// `text` cut to `limit` characters.
pub fn cut(text: &str, limit: usize) -> &str {
    text.char_indices().nth(limit).map_or(text, |(i, _)| &text[..i])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxies() {
        for (raw, expected) in [
            ("http://host:80", "http://host:80"),
            ("socks5://user:pa%20ss@Host:1080/x", "socks5://user:pa%20ss@host:1080"),
            ("socks5h://[::1]:9050", "socks5h://[::1]:9050"),
            ("HTTPS://1.2.3.4:443", "https://1.2.3.4:443"),
        ] {
            assert_eq!(validate_proxy_url(raw).as_deref(), Ok(expected));
        }
        for bad in ["", "host:80", "ftp://host:1", "http://host", "http://:80", "http://host:99999", "http://ho st:80"]
        {
            assert!(validate_proxy_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn netlocs() {
        assert_eq!(netloc("https://kodik.info/seria/1"), "kodik.info");
        assert_eq!(netloc("//a.b:80?x"), "a.b:80");
        assert_eq!(netloc("_"), "");
    }
}
