//! JSON files of anihub: settings, MAL token, history, MAL links and caches.
//!
//! A file is replaced atomically: a crash, a closed terminal or a power loss in the middle of a write leaves
//! the previous file, never a truncated one. A broken file (not JSON, or JSON of another type) is moved aside
//! as `<name>.broken-<time>.json` with a warning instead of being read as empty and overwritten by the next
//! write: nothing is lost silently, the user can restore it by hand.

use std::collections::HashSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use serde::Serialize;
use serde_json::{Map, Value};

/// Windows: replacing fails while another process (an antivirus, a second anihub) has the file open.
const REPLACE_ATTEMPTS: u32 = 5;
const REPLACE_DELAY: Duration = Duration::from_millis(50);
const READ_ATTEMPTS: u32 = 4;
const STALE_TMP_AGE: Duration = Duration::from_secs(3600);

#[derive(Default)]
struct State {
    /// Files moved aside since the start, as (broken file, where it was moved): the TUI tells the user.
    broken: Vec<(PathBuf, PathBuf)>,
    /// Files found broken by a read-only read (the CLI): left in place for the TUI to set aside.
    unusable: Vec<PathBuf>,
    /// Files that exist but could not be read (no permission, a lock): a write must not replace them with data
    /// built from the empty default, until a read succeeds.
    unreadable: HashSet<PathBuf>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);

/// Files moved aside since the last call.
pub fn take_broken_files() -> Vec<(PathBuf, PathBuf)> {
    std::mem::take(&mut STATE.lock().unwrap().broken)
}

pub fn unusable_files() -> Vec<PathBuf> {
    STATE.lock().unwrap().unusable.clone()
}

/// The file behind symlinks (a dotfiles repo links settings.json): write there, keep the link.
fn real(path: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    // a link to a file that does not exist yet
    match std::fs::read_link(path) {
        Ok(target) if target.is_absolute() => target,
        Ok(target) => path.parent().unwrap_or(Path::new("")).join(target),
        Err(_) => path.to_path_buf(),
    }
}

/// The two types of the files: a list or an object. The type of the default tells what is expected.
pub trait Json: Sized {
    fn from_value(value: Value) -> Option<Self>;
}

impl Json for Map<String, Value> {
    fn from_value(value: Value) -> Option<Self> {
        match value {
            Value::Object(map) => Some(map),
            _ => None,
        }
    }
}

impl Json for Vec<Value> {
    fn from_value(value: Value) -> Option<Self> {
        match value {
            Value::Array(list) => Some(list),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct WriteOptions {
    /// Spaces of indentation, `None`: one line.
    pub indent: Option<usize>,
    /// Readable by the owner only (tokens).
    #[cfg_attr(not(unix), allow(dead_code))]
    pub private: bool,
}

pub const PRETTY: WriteOptions = WriteOptions { indent: Some(4), private: false };

fn to_text(data: &impl Serialize, indent: Option<usize>) -> io::Result<Vec<u8>> {
    let Some(indent) = indent else {
        return Ok(serde_json::to_vec(data)?);
    };
    let mut out = Vec::new();
    let spaces = " ".repeat(indent);
    let formatter = serde_json::ser::PrettyFormatter::with_indent(spaces.as_bytes());
    data.serialize(&mut serde_json::Serializer::with_formatter(&mut out, formatter))?;
    Ok(out)
}

/// Write `data` to `path` atomically.
///
/// Fails without space or permission, or if the file could not be read before: callers decide whether a failed
/// save matters.
pub fn write_json(path: &Path, data: &impl Serialize, options: WriteOptions) -> io::Result<()> {
    let text = to_text(data, options.indent)?;
    let target = real(path);
    if STATE.lock().unwrap().unreadable.contains(&target) {
        return Err(io::Error::other(format!("{} could not be read, not replacing it with new data", path.display())));
    }
    let name = target.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let dir = target.parent().unwrap_or(Path::new("."));
    remove_stale_tmp(dir, &name);
    // created readable by the owner only
    let mut tmp = tempfile::Builder::new().prefix(&format!(".{name}.")).suffix(".tmp").tempfile_in(dir)?;
    tmp.write_all(&text)?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    #[cfg(unix)]
    if !options.private {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(mode(&target)))?;
    }
    let mut attempt = 1;
    loop {
        match tmp.persist(&target) {
            Ok(_) => return Ok(()),
            Err(e) if cfg!(windows) && attempt < REPLACE_ATTEMPTS && is_denied(&e.error) => {
                tmp = e.file;
                attempt += 1;
                std::thread::sleep(REPLACE_DELAY);
            }
            Err(e) => return Err(e.error),
        }
    }
}

fn is_denied(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::PermissionDenied
}

/// The mode of the replaced file, the usual one for a new file.
#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    static NEW_FILE: LazyLock<u32> = LazyLock::new(|| {
        // what the umask leaves of a new file: there is no safe way to read the umask itself
        let probe = || -> io::Result<u32> {
            let dir = tempfile::tempdir()?;
            let file = std::fs::File::create(dir.path().join("probe"))?;
            Ok(file.metadata()?.permissions().mode() & 0o777)
        };
        probe().unwrap_or(0o644)
    });
    std::fs::metadata(path).map_or(*NEW_FILE, |m| m.permissions().mode() & 0o7777)
}

/// Delete temp files that a crashed write left. A fresh one may belong to another running anihub.
fn remove_stale_tmp(dir: &Path, name: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let prefix = format!(".{name}.");
    for entry in entries.flatten() {
        let file = entry.file_name();
        let file = file.to_string_lossy();
        if !file.starts_with(&prefix) || !file.ends_with(".tmp") {
            continue;
        }
        let modified = entry.metadata().and_then(|m| m.modified());
        let age = modified.ok().and_then(|m| SystemTime::now().duration_since(m).ok());
        if age.is_some_and(|age| age > STALE_TMP_AGE) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The data of `path`, `None` if there is no file or it cannot be used.
///
/// A file that is not JSON of the wanted type (a list, an object) is moved aside. An unreadable file (no
/// permission) is left as is, and `write_json` refuses to replace it until it can be read.
pub fn read_json<T: Json>(path: &Path) -> Option<T> {
    read(path, true)
}

/// `read_json` of the CLI: a broken file stays where it is and is listed in `unusable_files`, so that the TUI,
/// which tells the user, finds it.
pub fn read_json_only<T: Json>(path: &Path) -> Option<T> {
    read(path, false)
}

fn read<T: Json>(path: &Path, aside: bool) -> Option<T> {
    let target = real(path);
    let bytes = match read_bytes(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            STATE.lock().unwrap().unreadable.remove(&target);
            return None;
        }
        Err(e) => {
            STATE.lock().unwrap().unreadable.insert(target);
            log::warn!("cannot read {}: {e}", path.display());
            return None;
        }
    };
    STATE.lock().unwrap().unreadable.remove(&target);
    // not JSON: truncated or edited by hand
    if let Some(data) = serde_json::from_slice(&bytes).ok().and_then(T::from_value) {
        return Some(data);
    }
    if aside {
        set_aside(path);
    } else {
        let mut state = STATE.lock().unwrap();
        if !state.unusable.iter().any(|p| p == path) {
            state.unusable.push(path.to_path_buf());
        }
        log::warn!("broken file {}, left in place", path.display());
    }
    None
}

fn read_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let mut attempt = 1;
    loop {
        match std::fs::read(path) {
            // Windows reports a sharing violation or a delete-pending file this way
            Err(e) if cfg!(windows) && attempt < READ_ATTEMPTS && is_denied(&e) => {
                attempt += 1;
                std::thread::sleep(REPLACE_DELAY);
            }
            result => return result,
        }
    }
}

/// Keep a file that cannot be used next to itself and remember it for the user, see `take_broken_files`.
pub fn set_aside(path: &Path) {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let suffix = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let time = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let moved = path.with_file_name(format!("{stem}.broken-{time}{suffix}"));
    if let Err(e) = std::fs::rename(path, &moved) {
        log::warn!("broken file {}, could not move it aside: {e}", path.display());
        return;
    }
    log::warn!("broken file {} moved to {}, starting over", path.display(), moved.display());
    STATE.lock().unwrap().broken.push((path.to_path_buf(), moved));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trip_keeps_order_and_unicode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.json");
        write_json(&path, &json!({"b": "Наруто", "a": 1}), PRETTY).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\n    \"b\": \"Наруто\",\n    \"a\": 1\n}");
        let data: Map<String, Value> = read_json(&path).unwrap();
        assert_eq!(data["a"], 1);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn broken_file_is_moved_aside() {
        for text in ["{\"a\": ", "{}", "\u{0}"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("history.json");
            std::fs::write(&path, text).unwrap();
            assert!(read_json::<Vec<Value>>(&path).is_none());
            assert!(!path.exists());
            let moved = std::fs::read_dir(dir.path()).unwrap().next().unwrap().unwrap().path();
            assert!(moved.file_name().unwrap().to_str().unwrap().starts_with("history.broken-"));
            assert_eq!(std::fs::read_to_string(&moved).unwrap(), text);
        }
    }

    #[test]
    fn read_only_leaves_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "nope").unwrap();
        assert!(read_json_only::<Map<String, Value>>(&path).is_none());
        assert!(path.exists());
        assert!(unusable_files().contains(&path));
    }

    #[test]
    fn unreadable_file_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        // a directory: exists, but reading it fails even for root
        let path = dir.path().join("settings.json");
        std::fs::create_dir(&path).unwrap();
        assert!(read_json::<Map<String, Value>>(&path).is_none());
        assert!(write_json(&path, &json!({}), PRETTY).is_err());
        assert!(path.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn modes_and_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token.json");
        write_json(&token, &json!({}), WriteOptions { private: true, ..PRETTY }).unwrap();
        assert_eq!(mode(&token), 0o600);
        let file = dir.path().join("real.json");
        std::fs::write(&file, "{}").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        let link = dir.path().join("link.json");
        symlink("real.json", &link).unwrap();
        write_json(&link, &json!({"a": 1}), PRETTY).unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert!(std::fs::read_to_string(&file).unwrap().contains("\"a\""));
        assert_eq!(mode(&file), 0o640);
    }

    #[test]
    fn stale_temp_files_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join(".a.json.123.tmp");
        let fresh = dir.path().join(".a.json.456.tmp");
        std::fs::write(&fresh, "").unwrap();
        let file = std::fs::File::create(&old).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(7200)).unwrap();
        write_json(&dir.path().join("a.json"), &json!({}), PRETTY).unwrap();
        assert!(!old.exists());
        assert!(fresh.exists());
    }
}
