//! External video players: mpv (with IPC), vlc or any command.

mod command;
mod mpv;

use std::collections::BTreeSet;
use std::io::Write;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::process::{Child, Command};

use self::command::split_args;
pub use self::command::{CommandError, resolve_command};
use crate::common::m3u::{UnsafeVideoUrl, checked_url, one_line, playlist};
use crate::common::model::Video;

/// "custom" runs any command: the url or m3u playlist path is passed as the last argument.
pub const PLAYERS: [&str; 3] = ["mpv", "vlc", "custom"];
/// Time for a player asked to stop, then it is killed.
const TERMINATE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, thiserror::Error)]
pub enum PlayerError {
    #[error(transparent)]
    Command(#[from] CommandError),
    /// The player could not play the video (a dead link, an unsupported format).
    #[error("the player could not play {0}")]
    Failed(String),
    #[error(transparent)]
    Url(#[from] UnsafeVideoUrl),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type OnWatched = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Debug, PartialEq)]
pub struct Played {
    /// True if played to the end of the last video (or the user skipped it), false if the user closed the player
    /// before, None if the player cannot report it.
    pub completed: Option<bool>,
    /// Titles reported as watched.
    pub watched: BTreeSet<String>,
}

/// A video player running one video or a playlist.
pub struct Player {
    /// One of `PLAYERS`.
    pub kind: String,
    /// The command of the custom player.
    pub custom_command: String,
    /// Extra arguments of the user.
    pub args: String,
    /// The videos with their titles, not empty.
    pub videos: Vec<(Video, String)>,
    /// Seconds.
    pub start: i64,
    /// Called once per video watched almost to the end, if the player can track it (mpv).
    pub on_watched: Option<OnWatched>,
}

/// The command of the player in the settings.
pub fn player_command<'a>(player: &'a str, custom_command: &'a str) -> &'a str {
    if player == "custom" { custom_command } else { player }
}

impl Player {
    /// Run the player and wait until it is closed. Dropping the future stops the player.
    pub async fn play(&self) -> Result<Played, PlayerError> {
        let command = resolve_command(player_command(&self.kind, &self.custom_command))?;
        // lives until the player exits
        let _file;
        let target = if let [(video, _)] = &self.videos[..] {
            // a link from the site is the last argument: "--script=..." would be taken for an option
            checked_url(&video.url)?.to_string()
        } else {
            let mut file = tempfile::Builder::new().suffix(".m3u").tempfile()?;
            file.write_all(playlist(&self.videos)?.as_bytes())?;
            file.flush()?;
            // closed, but not deleted: Windows players cannot open a file open here
            let path = file.into_temp_path();
            let target = path.to_string_lossy().into_owned();
            _file = path;
            target
        };
        if self.kind == "mpv" {
            return mpv::play(self, &command, &target).await;
        }
        let mut args = if self.kind == "vlc" { self.vlc_args() } else { Vec::new() };
        args.extend(split_args(&self.args)?);
        args.push(target);
        Process::spawn(&command, &args)?.wait().await?;
        Ok(Played { completed: None, watched: BTreeSet::new() })
    }

    /// A header of the videos: all of them are of one hosting, their headers are equal.
    fn header(&self, name: &str) -> Option<String> {
        let headers = &self.videos[0].0.headers;
        headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| one_line(v))
    }

    fn vlc_args(&self) -> Vec<String> {
        let mut args = vec!["--play-and-exit".to_string()];
        args.extend(self.header("user-agent").map(|v| format!("--http-user-agent={v}")));
        args.extend(self.header("referer").map(|v| format!("--http-referrer={v}")));
        if self.start > 0 {
            args.push(format!("--start-time={}", self.start));
        }
        if let [(_, title)] = &self.videos[..] {
            args.push(format!("--meta-title={}", one_line(title)));
        }
        args
    }
}

/// Players asked to stop that may still run: see `finish`.
static STOPPING: Mutex<Vec<tokio::task::JoinHandle<()>>> = Mutex::new(Vec::new());

/// Wait for the players stopped before the exit of anihub.
pub async fn finish() {
    let stopping = std::mem::take(&mut *STOPPING.lock().unwrap());
    futures::future::join_all(stopping).await;
}

/// A running player, stopped when dropped: politely, then it is killed if it hangs.
struct Process(Option<Child>);

impl Process {
    fn spawn(command: &[String], args: &[String]) -> std::io::Result<Self> {
        log::info!("run {}", command[0]);
        // player output must not leak into the terminal: it breaks the screen
        let child = Command::new(&command[0])
            .args(&command[1..])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        Ok(Self(Some(child)))
    }

    async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        let status = self.0.as_mut().ok_or(std::io::ErrorKind::NotFound)?.wait().await?;
        self.0 = None;
        Ok(status)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else { return };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let stop = runtime.spawn(async move {
            #[cfg(unix)]
            if let Some(id) = child.id() {
                // SAFETY: a plain system call; the child is not waited for yet, so its id is not reused
                unsafe { libc::kill(id as libc::pid_t, libc::SIGTERM) };
                if tokio::time::timeout(TERMINATE_TIMEOUT, child.wait()).await.is_ok() {
                    return;
                }
            }
            let _ = tokio::time::timeout(TERMINATE_TIMEOUT, child.kill()).await;
        });
        let mut stopping = STOPPING.lock().unwrap();
        stopping.retain(|task| !task.is_finished());
        stopping.push(stop);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn player(kind: &str, count: usize) -> Player {
        let video = |i| Video::new("mp4", 720, format!("https://a/{i}.mp4")).header("Referer", "https://a/");
        Player {
            kind: kind.into(),
            custom_command: String::new(),
            args: String::new(),
            videos: (1..=count).map(|i| (video(i), format!("T {i}"))).collect(),
            start: 0,
            on_watched: None,
        }
    }

    #[test]
    fn vlc() {
        let one = Player { start: 5, ..player("vlc", 1) };
        let args = ["--play-and-exit", "--http-referrer=https://a/", "--start-time=5", "--meta-title=T 1"];
        assert_eq!(one.vlc_args(), args);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn custom_player_gets_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let script = dir.path().join("player.sh");
        std::fs::write(&script, "out=$1; shift; echo \"$1\" > $out; cat \"$2\" >> $out 2>/dev/null\n").unwrap();
        let command = format!("sh {} {}", script.display(), out.display());
        let run = async |count| {
            let player = Player { custom_command: command.clone(), args: "'a b'".into(), ..player("custom", count) };
            assert_eq!(player.play().await.unwrap().completed, None);
            std::fs::read_to_string(&out).unwrap()
        };
        assert_eq!(run(1).await, "a b\n");
        let list = run(2).await;
        assert!(list.starts_with("a b\n#EXTM3U") && list.contains("https://a/2.mp4"), "{list}");
    }

    #[tokio::test]
    async fn errors() {
        let missing = Player { custom_command: "no-such-player-1".into(), ..player("custom", 1) };
        let error = missing.play().await.unwrap_err();
        assert!(matches!(error, PlayerError::Command(CommandError::NotFound(c)) if c == "no-such-player-1"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropped_player_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let (script, started, stopped) = (path("p.sh"), path("started"), path("stopped"));
        let text = format!(
            "trap 'touch {}; exit' TERM\ntouch {}\nwhile :; do sleep 0.02; done\n",
            stopped.display(),
            started.display()
        );
        std::fs::write(&script, text).unwrap();
        let player = Player { custom_command: format!("sh {}", script.display()), ..player("custom", 1) };
        let task = tokio::spawn(async move { player.play().await });
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        task.abort();
        let _ = task.await;
        finish().await;
        assert!(stopped.exists());
    }
}
