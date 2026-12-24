//! The command of a player: splitting into arguments and finding the program.

use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum CommandError {
    #[error("player not found: {0}")]
    NotFound(String),
    /// The command or arguments of the settings cannot be split.
    #[error("No closing quotation: {0}")]
    Quotes(String),
}

/// Windows rules without escapes: double quotes group spaces anywhere in an argument and are removed.
#[cfg(any(windows, test))]
fn split_windows(text: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut current: Option<String> = None;
    let mut quoted = false;
    for char in text.chars() {
        if char == '"' {
            quoted = !quoted;
            current.get_or_insert_default();
        } else if char.is_whitespace() && !quoted {
            args.extend(current.take());
        } else {
            current.get_or_insert_default().push(char);
        }
    }
    args.extend(current);
    (!quoted).then_some(args)
}

/// Command line arguments. On Windows backslashes are path separators, not escapes.
pub fn split_args(text: &str) -> Result<Vec<String>, CommandError> {
    #[cfg(windows)]
    let args = split_windows(text);
    #[cfg(not(windows))]
    let args = shlex::split(text);
    args.ok_or_else(|| CommandError::Quotes(text.into()))
}

/// Where installers put players that are not added to PATH (VLC on Windows and macOS, mpv.app).
fn known_locations(name: &str) -> Vec<PathBuf> {
    let in_dir = |variable: &str, path: &str| Some(PathBuf::from(std::env::var_os(variable)?).join(path));
    let found = match name.to_lowercase().as_str() {
        "mpv" => vec![
            Some("/Applications/mpv.app/Contents/MacOS/mpv".into()),
            Some("/opt/homebrew/bin/mpv".into()),
            Some("/usr/local/bin/mpv".into()),
            in_dir("ProgramFiles", r"mpv\mpv.exe"),
            in_dir("LOCALAPPDATA", r"Programs\mpv\mpv.exe"),
        ],
        "vlc" => vec![
            Some("/Applications/VLC.app/Contents/MacOS/VLC".into()),
            in_dir("ProgramFiles", r"VideoLAN\VLC\vlc.exe"),
            in_dir("ProgramFiles(x86)", r"VideoLAN\VLC\vlc.exe"),
        ],
        _ => Vec::new(),
    };
    found.into_iter().flatten().collect()
}

/// Full path of the program: from PATH or, for a bare mpv/vlc, the usual install locations.
fn find_program(name: &str) -> Option<PathBuf> {
    if let Ok(path) = which::which(name) {
        return Some(path);
    }
    if name.contains(['/', std::path::MAIN_SEPARATOR]) {
        return None;
    }
    let stem = Path::new(name).file_stem()?.to_string_lossy();
    known_locations(&stem).into_iter().find(|p| p.is_file())
}

/// Player command to arguments with the full path of the program first.
pub fn resolve_command(command: &str) -> Result<Vec<String>, CommandError> {
    let command = command.trim();
    let whole = command.trim_matches('"');
    // `C:\Program Files\VLC\vlc.exe` (an existing path with spaces) stays whole
    let mut parts = if Path::new(whole).is_file() { vec![whole.to_string()] } else { split_args(command)? };
    match parts.first().and_then(|name| find_program(name)) {
        Some(program) => {
            parts[0] = program.to_string_lossy().into_owned();
            Ok(parts)
        }
        None => Err(CommandError::NotFound(command.into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitting() {
        let args = split_windows(r#""C:\Program Files\a.exe" --x="1 2"  "" y"#).unwrap();
        assert_eq!(args, [r"C:\Program Files\a.exe", "--x=1 2", "", "y"]);
        assert_eq!(split_windows(r#"a "b"#), None);
        assert!(matches!(split_args("a \"b"), Err(CommandError::Quotes(_))));
    }

    #[cfg(unix)]
    #[test]
    fn programs() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("my player");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = path.to_str().unwrap();
        assert_eq!(resolve_command(path).unwrap(), [path]);
        assert_eq!(resolve_command(&format!("'{path}' --x")).unwrap(), [path, "--x"]);
        assert!(resolve_command("sh -c x").unwrap()[0].ends_with("/sh"));
        assert_eq!(resolve_command(""), Err(CommandError::NotFound(String::new())));
        assert!(matches!(resolve_command("/nope/mpv"), Err(CommandError::NotFound(_))));
    }
}
