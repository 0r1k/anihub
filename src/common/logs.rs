//! Logs go to `anihub.log` in the data directory: a line on the terminal would break the TUI screen.
//! The other commands print warnings to stderr.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use log::{Level, LevelFilter, Log, Metadata, Record};

const MAX_SIZE: u64 = 1_000_000;

enum Target {
    Stderr,
    File { path: PathBuf, file: Option<File>, size: u64 },
}

struct Logger(Mutex<Target>);

static LOGGER: OnceLock<Logger> = OnceLock::new();

pub fn log_path() -> PathBuf {
    super::config::data_dir().join("anihub.log")
}

fn open(path: &PathBuf) -> (Option<File>, u64) {
    let file = OpenOptions::new().create(true).append(true).open(path).ok();
    let size = file.as_ref().and_then(|f| f.metadata().ok()).map_or(0, |m| m.len());
    (file, size)
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        // of the libraries only problems are interesting
        metadata.level() <= if metadata.target().starts_with("anihub") { Level::Info } else { Level::Warn }
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let mut target = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match &mut *target {
            Target::Stderr => {
                if record.level() <= Level::Warn {
                    eprintln!("{}", record.args());
                }
            }
            Target::File { path, file, size } => {
                let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
                let line = format!("{time} [{}] {}: {}\n", record.level(), record.target(), record.args());
                if *size + line.len() as u64 > MAX_SIZE {
                    *file = None;
                    let _ = std::fs::rename(&*path, path.with_extension("log.1"));
                    (*file, *size) = open(path);
                }
                if let Some(file) = file
                    && file.write_all(line.as_bytes()).is_ok()
                {
                    *size += line.len() as u64;
                }
            }
        }
    }

    fn flush(&self) {}
}

pub fn to_stderr() {
    if log::set_logger(LOGGER.get_or_init(|| Logger(Mutex::new(Target::Stderr)))).is_ok() {
        log::set_max_level(LevelFilter::Info);
    }
}

/// Route the logs into the file: until `to_stderr_again` nothing is written to the terminal.
pub fn to_file() -> PathBuf {
    to_stderr();
    let path = log_path();
    let (file, size) = open(&path);
    if let Some(logger) = LOGGER.get() {
        *logger.0.lock().unwrap() = Target::File { path: path.clone(), file, size };
    }
    path
}

pub fn to_stderr_again() {
    if let Some(logger) = LOGGER.get() {
        *logger.0.lock().unwrap() = Target::Stderr;
    }
}
