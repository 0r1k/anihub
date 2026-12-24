//! Cookies and headers given on the command line.

use std::path::Path;

use reqwest::Url;

/// curl, yt-dlp and browser extensions write HttpOnly cookies (most session cookies) like a comment.
const HTTPONLY_PREFIX: &str = "#HttpOnly_";
/// domain, include subdomains, path, secure, expires, name, value
const NETSCAPE_FIELDS: usize = 7;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cookie {
    pub domain: String,
    pub path: String,
    pub secure: bool,
    /// Unix time, 0: a session cookie.
    pub expires: i64,
    pub name: String,
    pub value: String,
    pub http_only: bool,
}

impl Cookie {
    /// The cookie as a `Set-Cookie` value with the url it could come from. None: it cannot be sent anywhere.
    pub fn set_cookie(&self) -> Option<(String, Url)> {
        if self.expires != 0 && (self.expires as f64) < super::utils::now() {
            return None;
        }
        let host = self.domain.trim_start_matches('.');
        let scheme = if self.secure { "https" } else { "http" };
        let url = Url::parse(&format!("{scheme}://{host}/")).ok()?;
        let path = if self.path.is_empty() { "/" } else { &self.path };
        let mut text = format!("{}={}; Path={path}", self.name, self.value);
        // without Domain the cookie is sent to this host only
        if self.domain.starts_with('.') {
            text += &format!("; Domain={host}");
        }
        if self.secure {
            text += "; Secure";
        }
        Some((text, url))
    }
}

pub fn supported_browsers() -> Vec<&'static str> {
    let mut names = vec![
        "firefox",
        "librewolf",
        "brave",
        "edge",
        "chrome",
        "chromium",
        "arc",
        "opera",
        "opera_gx",
        "vivaldi",
        // every installed browser
        "any_browser",
    ];
    if cfg!(target_os = "macos") {
        names.push("safari");
    } else if cfg!(windows) {
        names.extend(["internet_explorer", "octo_browser"]);
    }
    names
}

/// Cookies of the browser, only of `domains` and their subdomains.
#[cfg(feature = "browser-cookies")]
pub fn read_from_browser(browser: &str, domains: Vec<String>) -> Result<Vec<Cookie>, String> {
    if domains.is_empty() {
        return Ok(Vec::new());
    }
    let domains = Some(domains);
    let found = match browser {
        "firefox" => rookie::firefox(domains),
        "librewolf" => rookie::librewolf(domains),
        "brave" => rookie::brave(domains),
        "edge" => rookie::edge(domains),
        "chrome" => rookie::chrome(domains),
        "chromium" => rookie::chromium(domains),
        "arc" => rookie::arc(domains),
        "opera" => rookie::opera(domains),
        "opera_gx" => rookie::opera_gx(domains),
        "vivaldi" => rookie::vivaldi(domains),
        "any_browser" => rookie::load(domains),
        #[cfg(target_os = "macos")]
        "safari" => rookie::safari(domains),
        #[cfg(windows)]
        "internet_explorer" => rookie::internet_explorer(domains),
        #[cfg(windows)]
        "octo_browser" => rookie::octo_browser(domains),
        _ => return Err(format!("browser '{browser}' is not supported")),
    };
    let cookies = found.map_err(|e| e.to_string())?;
    Ok(cookies
        .into_iter()
        .map(|c| Cookie {
            domain: c.domain,
            path: c.path,
            secure: c.secure,
            expires: c.expires.map_or(0, |e| e as i64),
            name: c.name,
            value: c.value,
            http_only: c.http_only,
        })
        .collect())
}

#[cfg(not(feature = "browser-cookies"))]
pub fn read_from_browser(_browser: &str, _domains: Vec<String>) -> Result<Vec<Cookie>, String> {
    Err("this anihub is built without browser cookies (the `browser-cookies` feature)".into())
}

/// The cookie of a line of a Netscape cookies file, `None` for a comment or an empty line.
fn parse_line(line: &str) -> Result<Option<Cookie>, String> {
    // only the line end: an empty value leaves a trailing tab
    let line = line.trim_end_matches(['\r', '\n']);
    let (line, http_only) = match line.strip_prefix(HTTPONLY_PREFIX) {
        Some(rest) => (rest, true),
        None => (line, false),
    };
    if line.trim().is_empty() || line.trim_start().starts_with('#') {
        return Ok(None);
    }
    let parts: Vec<&str> = line.split('\t').collect();
    let &[domain, _subdomains, path, secure, expires, name, value] = parts.as_slice() else {
        return Err(format!("{} tab-separated fields instead of {NETSCAPE_FIELDS}", parts.len()));
    };
    if domain.is_empty() {
        return Err("no domain".into());
    }
    // empty or 0: a session cookie
    let expires = match expires.trim() {
        "" => 0.0,
        text => text.parse::<f64>().ok().filter(|e| e.is_finite()).ok_or(format!("bad expiry time {expires:?}"))?,
    };
    Ok(Some(Cookie {
        domain: domain.into(),
        path: path.into(),
        secure: secure.eq_ignore_ascii_case("true"),
        expires: expires as i64,
        name: name.into(),
        value: value.into(),
        http_only,
    }))
}

/// Cookies of a file in the Netscape format (curl, yt-dlp, browser extensions).
///
/// Broken lines are skipped with a warning in the log. A file with broken lines only is an error: it is in
/// another format.
pub fn read_netscape_file(path: &Path) -> Result<Vec<Cookie>, String> {
    let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    // Windows editors put a BOM in front of the first line
    let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&data);
    let mut cookies = Vec::new();
    let mut broken = false;
    // line by line: a line in another encoding is skipped like any broken one
    for (i, raw) in data.split(|b| *b == b'\n').enumerate() {
        match std::str::from_utf8(raw).map_err(|e| e.to_string()).and_then(parse_line) {
            Ok(cookie) => cookies.extend(cookie),
            Err(e) => {
                broken = true;
                log::warn!("{}, line {} is skipped: {e}", path.display(), i + 1);
            }
        }
    }
    if broken && cookies.is_empty() {
        return Err(format!(
            "{}: no cookies in Netscape format (tab-separated lines: domain, include subdomains, path, secure, \
             expires, name, value)",
            path.display()
        ));
    }
    Ok(cookies)
}

pub fn parse_header(line: &str) -> Result<(String, String), String> {
    let bad = || format!("Bad header {line:?}, expected Key=Value");
    let (name, value) = line.split_once('=').ok_or_else(bad)?;
    let (name, value) = (name.trim(), value.trim());
    reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|_| bad())?;
    reqwest::header::HeaderValue::from_str(value).map_err(|_| bad())?;
    Ok((name.into(), value.into()))
}

/// A header per line, `Key=Value`. Empty lines and `#` comments are skipped.
pub fn read_headers_file(path: &Path) -> Result<Vec<(String, String)>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    text.lines().filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#')).map(parse_header).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(data: &[u8]) -> Result<Vec<Cookie>, String> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cookies.txt");
        std::fs::write(&path, data).unwrap();
        read_netscape_file(&path)
    }

    #[test]
    fn netscape_file() {
        let cookies = read(
            "\u{feff}# Netscape HTTP Cookie File\n\n.a.org\tTRUE\t/\tTRUE\t4000000000\tsid\tabc\r\n\
             #HttpOnly_b.org\tFALSE\t/x\tFALSE\t0\tempty\t\nbroken line\n"
                .as_bytes(),
        )
        .unwrap();
        assert_eq!(cookies.len(), 2);
        assert_eq!((cookies[0].domain.as_str(), cookies[0].value.as_str()), (".a.org", "abc"));
        assert!(cookies[0].secure && !cookies[0].http_only);
        assert!(cookies[1].http_only && cookies[1].value.is_empty());
        let (text, url) = cookies[0].set_cookie().unwrap();
        assert_eq!(text, "sid=abc; Path=/; Domain=a.org; Secure");
        assert_eq!(url.as_str(), "https://a.org/");
        assert_eq!(cookies[1].set_cookie().unwrap().0, "empty=; Path=/x");
    }

    #[test]
    fn other_formats_are_refused() {
        assert!(read(b"[{\"domain\": \"a.org\"}]").is_err());
        assert!(read(b"\xff\xfe\n").is_err());
        assert_eq!(read(b"# nothing\n").unwrap(), []);
    }

    #[test]
    fn expired_cookies_are_not_sent() {
        let cookie = Cookie { domain: "a.org".into(), name: "a".into(), expires: 100, ..Default::default() };
        assert!(cookie.set_cookie().is_none());
    }

    #[test]
    fn headers() {
        assert_eq!(parse_header("X-A = b=c ").unwrap(), ("X-A".into(), "b=c".into()));
        for bad in ["", "novalue", "=x", "bad name=x", "A=x\ny"] {
            assert!(parse_header(bad).is_err(), "{bad:?}");
        }
    }
}
