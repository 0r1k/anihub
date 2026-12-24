//! Updates from GitHub releases of <https://github.com/0r1k/anihub>.
//!
//! A release is a `vX.Y` tag with an archive of the program for every platform (see
//! .github/workflows/release.yml). `anihub update` downloads the one of this platform, checks its sum and puts the
//! program in the place of the running one.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::http::describe;
use super::model::text;
use crate::version::VERSION;

const RELEASES_API: &str = "https://api.github.com/repos/0r1k/anihub/releases/latest";
pub const RELEASES_PAGE: &str = "https://github.com/0r1k/anihub/releases";
const PROGRAM: &str = if cfg!(windows) { "anihub.exe" } else { "anihub" };
/// The archive of this platform, as the release workflow names them.
pub const ASSET: &str = if cfg!(windows) {
    "anihub-windows-x86_64.zip"
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    "anihub-macos-aarch64.tar.gz"
} else if cfg!(target_os = "macos") {
    "anihub-macos-x86_64.tar.gz"
} else if cfg!(target_arch = "aarch64") {
    "anihub-linux-aarch64.tar.gz"
} else {
    "anihub-linux-x86_64.tar.gz"
};
/// A program much bigger than this is not ours.
const MAX_SIZE: u64 = 300 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    pub url: String,
    pub notes: String,
    asset_url: Option<String>,
    /// SHA-256 of the archive, as GitHub counted it.
    sha256: Option<String>,
}

impl Release {
    fn from_json(data: &Value) -> Result<Self> {
        let tag = data["tag_name"].as_str().context("no tag in the release")?;
        let asset = data["assets"].as_array().into_iter().flatten().find(|a| a["name"] == ASSET);
        let url = data["html_url"].as_str().unwrap_or(RELEASES_PAGE);
        Ok(Self {
            version: tag.trim_start_matches('v').into(),
            url: url.into(),
            notes: text(&data["body"]).trim().into(),
            asset_url: asset.map(|a| text(&a["browser_download_url"])),
            sha256: asset.and_then(|a| Some(a["digest"].as_str()?.strip_prefix("sha256:")?.to_lowercase())),
        })
    }

    pub fn is_newer(&self) -> bool {
        is_outdated(VERSION, &self.version)
    }
}

/// '7.2' -> [7, 2], 'v1.2.10' -> [1, 2, 10]. Non-numeric suffixes (rc, dev) are ignored.
///
/// Trailing zeros are dropped: a tag 'v8.1.0' is the same version as '8.1' (otherwise it is offered forever).
fn version_key(version: &str) -> Vec<u64> {
    let mut key = Vec::new();
    for part in version.trim().trim_start_matches('v').split('.') {
        let digits = &part[..part.find(|c: char| !c.is_ascii_digit()).unwrap_or(part.len())];
        let Ok(number) = digits.parse() else { break };
        key.push(number);
    }
    while key.last() == Some(&0) {
        key.pop();
    }
    key
}

fn is_outdated(current: &str, latest: &str) -> bool {
    version_key(latest) > version_key(current)
}

fn client(proxy: Option<&str>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent("anihub")
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(15));
    if let Some(proxy) = proxy {
        builder = builder.proxy(reqwest::Proxy::all(proxy)?);
    }
    Ok(builder.build()?)
}

/// The latest GitHub release, None if there are no releases yet. `proxy`: the one of the settings.
pub async fn latest_release(proxy: Option<&str>) -> Result<Option<Release>> {
    // a fork or a mirror can point the updater elsewhere
    let api = std::env::var("ANIHUB_RELEASES_URL").unwrap_or_else(|_| RELEASES_API.into());
    fetch(&api, proxy).await.with_context(|| format!("failed to check {RELEASES_PAGE}"))
}

async fn fetch(api: &str, proxy: Option<&str>) -> Result<Option<Release>> {
    let request = client(proxy)?.get(api).header("Accept", "application/vnd.github+json");
    let response = request.send().await.map_err(|e| anyhow!(describe(&e)))?;
    let status = response.status().as_u16();
    let limited = response.headers().get("x-ratelimit-remaining").is_some_and(|v| v == "0");
    match status {
        404 => Ok(None),
        403 if limited => bail!("GitHub API rate limit exceeded, try again in an hour"),
        200..300 => Ok(Some(Release::from_json(&response.json().await?)?)),
        _ => bail!("GitHub returns code {status}"),
    }
}

// --- installation ------------------------------------------------------------

/// The file to replace. An error for a program run from the source tree: `cargo build` makes it.
fn installed_program() -> Result<PathBuf> {
    let program = std::fs::canonicalize(std::env::current_exe()?)?;
    let in_target = program.ancestors().any(|dir| dir.file_name().is_some_and(|n| n == "target"));
    if in_target {
        bail!("anihub runs from a source checkout: update it with `git pull` and `cargo build --release`");
    }
    Ok(program)
}

/// Download the program of the release and replace the running one with it.
pub async fn install(release: &Release, proxy: Option<&str>) -> Result<PathBuf> {
    let program = installed_program()?;
    let url = release.asset_url.as_ref().with_context(|| format!("the release has no {ASSET}, see {}", release.url))?;
    let archive = download(url, proxy).await?;
    if let Some(expected) = &release.sha256 {
        check_sum(&archive, expected)?;
    }
    let binary = unpack(&archive, url.ends_with(".zip"))?;
    replace(&program, &binary)?;
    Ok(program)
}

async fn download(url: &str, proxy: Option<&str>) -> Result<Vec<u8>> {
    let failed = |e: reqwest::Error| anyhow!("failed to download the release: {}", describe(&e));
    let mut response = client(proxy)?.get(url).send().await.and_then(|r| r.error_for_status()).map_err(failed)?;
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        data.extend_from_slice(&chunk);
        if data.len() as u64 > MAX_SIZE {
            bail!("the archive of the release is too big");
        }
    }
    Ok(data)
}

fn check_sum(archive: &[u8], expected: &str) -> Result<()> {
    let sum: String = Sha256::digest(archive).iter().map(|b| format!("{b:02x}")).collect();
    if sum != expected {
        bail!("the downloaded archive is damaged: its SHA-256 is {sum}, not {expected}");
    }
    Ok(())
}

/// The program from the archive of the release.
fn unpack(archive: &[u8], is_zip: bool) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    let is_program = |path: &Path| path.file_name().is_some_and(|n| n == PROGRAM);
    if is_zip {
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(archive))?;
        for i in 0..zip.len() {
            let file = zip.by_index(i)?;
            if file.is_file() && is_program(Path::new(&*file.name()?)) {
                file.take(MAX_SIZE).read_to_end(&mut data)?;
                return Ok(data);
            }
        }
    } else {
        for entry in tar::Archive::new(flate2::read::GzDecoder::new(archive)).entries()? {
            let entry = entry?;
            if entry.header().entry_type().is_file() && is_program(&entry.path()?) {
                entry.take(MAX_SIZE).read_to_end(&mut data)?;
                return Ok(data);
            }
        }
    }
    bail!("no {PROGRAM} in the archive of the release")
}

/// Windows does not replace a running program, but renames it: the old one is deleted on the next start.
fn old_program(program: &Path) -> PathBuf {
    program.with_extension("old.exe")
}

/// Put the new program in the place of the old one: a failure leaves the old one working.
fn replace(program: &Path, binary: &[u8]) -> Result<()> {
    let dir = program.parent().context("no directory of the program")?;
    let denied = || format!("cannot write to {}: update anihub the way it was installed", dir.display());
    let mut new = tempfile::Builder::new().prefix(".anihub-").tempfile_in(dir).with_context(denied)?;
    std::io::Write::write_all(&mut new, binary)?;
    new.as_file().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(new.path(), std::fs::Permissions::from_mode(0o755))?;
    }
    // closed: Windows does not run a file open for writing
    let new = new.into_temp_path();
    if cfg!(windows) {
        let old = old_program(program);
        let _ = std::fs::remove_file(&old);
        std::fs::rename(program, &old).with_context(denied)?;
        if let Err(e) = new.persist(program) {
            std::fs::rename(&old, program)?;
            return Err(e.error.into());
        }
        return Ok(());
    }
    new.persist(program).with_context(denied)?;
    Ok(())
}

/// Delete the program replaced by the last update (Windows).
pub fn clean_up() {
    if cfg!(windows)
        && let Ok(program) = std::env::current_exe()
    {
        let _ = std::fs::remove_file(old_program(&program));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::http::test_server::{answer, serve};
    use super::*;

    #[test]
    fn versions() {
        for (current, latest) in [("7.9", "7.10"), ("7.9", "8.0"), ("8.1", "v8.1.1"), ("8.1", "9")] {
            assert!(is_outdated(current, latest), "{current} {latest}");
        }
        for (current, latest) in [("8.1", "v8.1.0"), ("8.1", "8.1"), ("8.2", "8.1"), ("8.1", "unknown")] {
            assert!(!is_outdated(current, latest), "{current} {latest}");
        }
    }

    #[tokio::test]
    async fn releases() {
        let release = json!({"tag_name": "v99.1", "body": " notes ", "assets": [
            {"name": "other.zip", "browser_download_url": "https://a/other"},
            {"name": ASSET, "browser_download_url": "https://a/own", "digest": "sha256:AB"}]});
        let url = serve(move |_, _| answer("200 OK", "", &release.to_string())).await;
        let found = fetch(&url, None).await.unwrap().unwrap();
        assert_eq!((found.version.as_str(), found.notes.as_str()), ("99.1", "notes"));
        assert_eq!((found.asset_url.as_deref(), found.sha256.as_deref()), (Some("https://a/own"), Some("ab")));
        assert!(found.is_newer());
        let url = serve(|_, _| answer("404 Not Found", "", "")).await;
        assert_eq!(fetch(&url, None).await.unwrap(), None);
        let url = serve(|_, _| answer("403 Forbidden", "x-ratelimit-remaining: 0\r\n", "")).await;
        assert!(fetch(&url, None).await.unwrap_err().to_string().contains("rate limit"));
    }

    fn archive() -> Vec<u8> {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
        for (name, data) in [("anihub/README.md", "readme"), (&format!("anihub/{PROGRAM}"), "new")] {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            tar.append_data(&mut header, name, data.as_bytes()).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    /// The one for Windows.
    fn zip_archive() -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, data) in [("README.md", "readme"), (PROGRAM, "new")] {
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            std::io::Write::write_all(&mut zip, data.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn program_is_replaced() {
        let archive = archive();
        assert_eq!(unpack(&archive, false).unwrap(), b"new");
        assert_eq!(unpack(&zip_archive(), true).unwrap(), b"new");
        assert!(unpack(b"junk", false).is_err() && unpack(b"junk", true).is_err());
        assert!(check_sum(&archive, "00").is_err());
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join(PROGRAM);
        std::fs::write(&program, "old").unwrap();
        replace(&program, b"new").unwrap();
        assert_eq!(std::fs::read(&program).unwrap(), b"new");
        assert!(replace(&dir.path().join("none").join(PROGRAM), b"new").is_err());
    }

    #[test]
    fn source_checkout_is_not_updated() {
        assert!(installed_program().unwrap_err().to_string().contains("source checkout"));
    }
}
