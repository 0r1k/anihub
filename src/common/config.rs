//! The user directories of anihub.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const APP_NAME: &str = "anihub";
/// Name of the directories before anihub 8.1: moved to the new name on the first start.
const OLD_APP_NAME: &str = "anicliru";
/// Old directories that could not be moved: used until anihub exits, so all files stay together.
static NOT_MOVED: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

#[cfg(test)]
thread_local! {
    /// Tests never touch the files of the user: every test thread has its own directory.
    static TEST_DIR: std::cell::RefCell<Option<tempfile::TempDir>> = const { std::cell::RefCell::new(None) };
}

/// Resolve the directory of anihub in `base` and make sure it exists.
fn app_dir(base: &Path) -> PathBuf {
    let full = base.join(APP_NAME);
    let old = base.join(OLD_APP_NAME);
    let mut guard = NOT_MOVED.lock().unwrap();
    let not_moved = guard.get_or_insert_with(HashSet::new);
    if not_moved.contains(&old) {
        return old;
    }
    if !full.exists() && old.is_dir() && std::fs::rename(&old, &full).is_err() {
        // busy (Windows: another running anihub keeps a file open): moved on the next start
        not_moved.insert(old.clone());
        return old;
    }
    if let Err(e) = std::fs::create_dir_all(&full) {
        log::warn!("cannot create {}: {e}", full.display());
    }
    full
}

#[cfg(not(test))]
pub fn home() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(not(test))]
fn base_dir(env_var: &str, default: PathBuf) -> PathBuf {
    match std::env::var_os(env_var) {
        Some(value) if !env_var.is_empty() && !value.is_empty() => PathBuf::from(value),
        _ => default,
    }
}

/// Platform-specific config directory.
#[cfg(not(test))]
pub fn config_dir() -> PathBuf {
    if cfg!(windows) {
        app_dir(&base_dir("APPDATA", home().join("AppData").join("Roaming")))
    } else if cfg!(target_os = "macos") {
        app_dir(&home().join("Library").join("Application Support"))
    } else {
        app_dir(&base_dir("XDG_CONFIG_HOME", home().join(".config")))
    }
}

/// Platform-specific data directory.
#[cfg(not(test))]
pub fn data_dir() -> PathBuf {
    if cfg!(any(windows, target_os = "macos")) {
        config_dir()
    } else {
        app_dir(&base_dir("XDG_DATA_HOME", home().join(".local").join("share")))
    }
}

#[cfg(test)]
fn test_dir(name: &str) -> PathBuf {
    TEST_DIR.with(|dir| {
        let mut dir = dir.borrow_mut();
        let root = dir.get_or_insert_with(|| tempfile::tempdir().unwrap());
        app_dir(&root.path().join(name))
    })
}

#[cfg(test)]
pub fn config_dir() -> PathBuf {
    test_dir("config")
}

#[cfg(test)]
pub fn data_dir() -> PathBuf {
    test_dir("data")
}

pub fn history_path() -> PathBuf {
    data_dir().join("history.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_directory_is_moved() {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join(OLD_APP_NAME)).unwrap();
        std::fs::write(base.path().join(OLD_APP_NAME).join("settings.json"), "{}").unwrap();
        let dir = app_dir(base.path());
        assert_eq!(dir, base.path().join(APP_NAME));
        assert!(dir.join("settings.json").exists());
        assert!(!base.path().join(OLD_APP_NAME).exists());
    }

    #[test]
    fn new_directory_wins() {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join(OLD_APP_NAME)).unwrap();
        std::fs::create_dir(base.path().join(APP_NAME)).unwrap();
        assert_eq!(app_dir(base.path()), base.path().join(APP_NAME));
        assert!(base.path().join(OLD_APP_NAME).exists());
    }
}
