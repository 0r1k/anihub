//! anihub: search and watch anime from the terminal.

mod common;
mod extractors;
mod players;
mod tui;
mod version;

use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::builder::PossibleValuesParser;
use clap::{Args, Parser, Subcommand};

use common::cookies::{self, Cookie};
use common::utils::validate_proxy_url;
use common::{logs, storage, updater};
use players::PLAYERS;
use tui::app::{Exit, Start};
use tui::session::{Session, Settings};
use version::VERSION;

/// Release notes longer than that are cut in the update prompt.
const NOTES_LIMIT: usize = 2000;

#[derive(Parser)]
#[command(name = "anihub", version = VERSION, about, arg_required_else_help = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run TUI application (play video via mpv, vlc or another player)
    // `anihub cli ...` runs it too: backward compatibility
    #[command(alias = "cli")]
    Tui(Box<TuiArgs>),
    /// Update anihub from GitHub releases (asks before installing)
    Update {
        /// Reinstall even if the latest version is installed
        #[arg(long)]
        force: bool,
        /// Do not ask for confirmation
        #[arg(short, long)]
        yes: bool,
        #[command(flatten)]
        proxy: UpdateProxy,
    },
    /// Check for a new anihub release on GitHub
    CheckUpdates {
        #[command(flatten)]
        proxy: UpdateProxy,
    },
    /// Show the version and exit
    Version,
}

#[derive(Args)]
struct UpdateProxy {
    /// Proxy for the requests to GitHub, like scheme://user:password@host:port, '' for none
    /// [default: saved in the settings (F2)]
    #[arg(long, value_parser = proxy_or_none)]
    proxy: Option<String>,
}

/// Options override the saved settings for this run only.
#[derive(Args)]
struct TuiArgs {
    /// Source [default: saved in settings or animego]
    #[arg(short, long, value_parser = PossibleValuesParser::new(extractors::names()))]
    source: Option<String>,
    /// Default video quality, fallback to the closest available [default: saved or 1080]
    #[arg(short, long, value_parser = clap::value_parser!(i64).range(1..))]
    quality: Option<i64>,
    /// Call search by query after start
    #[arg(long, conflicts_with = "ongoing")]
    search: Option<String>,
    /// Show ongoing after start
    #[arg(long)]
    ongoing: bool,
    /// Video player [default: saved or mpv]
    #[arg(short, long, value_parser = PossibleValuesParser::new(PLAYERS))]
    player: Option<String>,
    /// Command of the custom player (with `--player custom`), eg: celluloid
    #[arg(long)]
    player_command: Option<String>,
    /// Extra player arguments, one string [short: -pa]
    // --mpv-opts, -mo: backward compatibility
    #[arg(long, alias = "mpv-opts", allow_hyphen_values = true)]
    player_args: Option<String>,
    /// Interface language [default: saved or en]
    #[arg(long, value_parser = ["en", "uk"])]
    lang: Option<String>,
    /// Max episodes in player playlist [default: saved or 6]
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
    m3u_size: Option<u16>,
    /// Http client timeout, seconds [default: saved or 60]
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    timeout: Option<u32>,
    /// Proxy for the sites, like scheme://user:password@host:port
    #[arg(long, value_parser = proxy_or_none)]
    proxy: Option<String>,
    /// Extract cookies from browser
    #[arg(long, value_parser = PossibleValuesParser::new(cookies::supported_browsers()))]
    cookies_from_browser: Option<String>,
    /// Read cookies from file in netscape format
    #[arg(long)]
    cookies: Option<PathBuf>,
    /// Add extra headers to HTTP client, can be used multiple times (Key=Value)
    #[arg(short = 'H', long, value_parser = cookies::parse_header)]
    header: Vec<(String, String)>,
    /// Path to file with headers (one per line, Key=Value)
    #[arg(long)]
    header_file: Option<PathBuf>,
}

fn proxy_or_none(value: &str) -> Result<String, String> {
    if value.is_empty() { Ok(String::new()) } else { validate_proxy_url(value) }
}

/// `-pa` and `-mo` are short names of more than one letter: clap does not know such.
fn arguments(args: impl Iterator<Item = OsString>) -> Vec<OsString> {
    let long = |arg: OsString| if arg == "-pa" || arg == "-mo" { "--player-args".into() } else { arg };
    args.map(long).collect()
}

/// A later cookie replaces the same one.
fn merge_cookies(cookies: Vec<Cookie>) -> Vec<Cookie> {
    let mut merged: Vec<Cookie> = Vec::new();
    for cookie in cookies {
        merged.retain(|c| (&c.domain, &c.path, &c.name) != (&cookie.domain, &cookie.path, &cookie.name));
        merged.push(cookie);
    }
    merged
}

impl TuiArgs {
    fn settings(&self) -> Result<Settings> {
        let mut s = Settings::load(false);
        let set = |field: &mut String, value: &Option<String>| {
            if let Some(value) = value {
                field.clone_from(value);
            }
        };
        set(&mut s.extractor_name, &self.source);
        set(&mut s.player, &self.player);
        set(&mut s.player_command, &self.player_command);
        set(&mut s.player_args, &self.player_args);
        set(&mut s.language, &self.lang);
        s.quality = self.quality.unwrap_or(s.quality);
        s.m3u_size = self.m3u_size.map_or(s.m3u_size, usize::from);
        s.timeout = self.timeout.map_or(s.timeout, f64::from);
        if let Some(proxy) = &self.proxy {
            s.proxy = Some(proxy.clone()).filter(|p| !p.is_empty());
        }
        s.headers.clone_from(&self.header);
        if let Some(path) = &self.header_file {
            s.headers.extend(cookies::read_headers_file(path).map_err(anyhow::Error::msg)?);
        }
        let mut jar = Vec::new();
        if let Some(browser) = &self.cookies_from_browser {
            // the sites of all sources: the source is chosen later (saved settings, F2) and can change while it runs
            jar = cookies::read_from_browser(browser, extractors::source_domains()).map_err(anyhow::Error::msg)?;
        }
        if let Some(path) = &self.cookies {
            jar.extend(cookies::read_netscape_file(path).map_err(anyhow::Error::msg)?);
        }
        s.cookies = merge_cookies(jar);
        Ok(s)
    }
}

/// `--proxy` of the command, otherwise the proxy saved in the settings (F2). `--proxy ""`: no proxy.
fn proxy_or_saved(proxy: UpdateProxy) -> Option<String> {
    if let Some(proxy) = proxy.proxy {
        return Some(proxy).filter(|p| !p.is_empty());
    }
    // read only: a broken file stays for the TUI, which moves it aside and tells the user
    let saved = Settings::load(true).proxy;
    let path = Settings::path();
    if storage::unusable_files().contains(&path) {
        let path = path.display();
        eprintln!("{path} could not be read, the saved proxy is not used. Fix the file or pass --proxy");
    }
    match validate_proxy_url(&saved?) {
        Ok(proxy) => Some(proxy),
        Err(e) => {
            // like the TUI does with it (anihub 8.2 and older saved any scheme)
            eprintln!(
                "The saved proxy is not used, anihub connects directly: {e}. Fix it in settings (F2) or pass --proxy"
            );
            None
        }
    }
}

fn confirm(question: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!("cannot ask for confirmation without a terminal, pass --yes");
    }
    print!("{question} [Y/n]: ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    // Ctrl+D is a no
    let read = std::io::stdin().read_line(&mut answer)?;
    Ok(read > 0 && matches!(answer.trim().to_lowercase().as_str(), "" | "y" | "yes"))
}

async fn update(force: bool, yes: bool, proxy: Option<&str>) -> Result<()> {
    let Some(release) = updater::latest_release(proxy).await? else {
        println!("No releases yet: {}", updater::RELEASES_PAGE);
        return Ok(());
    };
    if !release.is_newer() && !force {
        println!("anihub {VERSION} is up to date ✓");
        return Ok(());
    }
    println!("anihub {VERSION} → {}  {}", release.version, release.url);
    if !release.notes.is_empty() {
        let mut notes: String = release.notes.chars().take(NOTES_LIMIT).collect();
        if notes.len() < release.notes.len() {
            notes += "\n\n…";
        }
        println!("\n{notes}\n");
    }
    if !yes && !confirm(&format!("Update anihub to {}?", release.version))? {
        println!("Cancelled");
        return Ok(());
    }
    let path = updater::install(&release, proxy).await.context("the update failed")?;
    println!("anihub {} installed ✓ ({})", release.version, path.display());
    Ok(())
}

async fn check_updates(proxy: Option<&str>) -> Result<()> {
    match updater::latest_release(proxy).await? {
        None => println!("No releases yet: {}", updater::RELEASES_PAGE),
        Some(release) if release.is_newer() => {
            println!("anihub {VERSION} → {}: a new version is available", release.version);
            println!("TIP: run `anihub update` to install the new version");
        }
        Some(_) => println!("anihub {VERSION} is up to date ✓"),
    }
    Ok(())
}

async fn run(command: Command) -> Result<()> {
    match command {
        Command::Version => println!("anihub {VERSION}"),
        Command::Update { force, yes, proxy } => update(force, yes, proxy_or_saved(proxy).as_deref()).await?,
        Command::CheckUpdates { proxy } => check_updates(proxy_or_saved(proxy).as_deref()).await?,
        Command::Tui(args) => {
            if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
                bail!("anihub tui needs a terminal");
            }
            let session = Session::new(args.settings()?)?;
            let start = Start { query: args.search.clone().filter(|q| !q.trim().is_empty()), ongoing: args.ongoing };
            let (exit, session) = tui::app::run(session, start).await?;
            if exit == Exit::Update {
                // confirmed in the app (F9): the terminal is free now.
                // The proxy the run ended with (changed in F2 or not, None if the saved one is refused)
                update(false, true, session.proxy()).await?;
            }
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse_from(arguments(std::env::args_os()));
    logs::to_stderr();
    // the previous program of a finished update
    updater::clean_up();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("Error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(run(cli.command));
    // a request to a dead site must not hold the exit
    runtime.shutdown_background();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // not eprintln: it panics if the terminal is closed already
            let _ = writeln!(std::io::stderr(), "Error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    fn tui(args: &str) -> Result<Settings> {
        let args = ["anihub", "tui"].into_iter().chain(args.split(' ')).map(OsString::from);
        match Cli::try_parse_from(arguments(args))?.command {
            Command::Tui(args) => args.settings(),
            _ => unreachable!(),
        }
    }

    #[test]
    fn command_line_overrides_the_settings() {
        Cli::command().debug_assert();
        Settings { quality: 480, timeout: 2.5, player_args: "--mute".into(), ..Settings::default() }.save().unwrap();
        let s = tui("-s anitube -pa --fs -H A=1 -H B=2 --m3u-size 3 -p vlc --lang uk --proxy http://a:1").unwrap();
        assert_eq!((s.extractor_name.as_str(), s.player_args.as_str(), s.m3u_size), ("anitube", "--fs", 3));
        assert_eq!((s.quality, s.timeout, s.headers.len(), s.player.as_str()), (480, 2.5, 2, "vlc"));
        assert!(s.proxy.is_some());
        // not saved
        assert_eq!(Settings::load(true).player_args, "--mute");
        assert_eq!(tui("--mpv-opts --fs -q 720 --timeout 9").unwrap().timeout, 9.0);
        for wrong in [
            "-s nosite",
            "--search a --ongoing",
            "--proxy socks4://a:1",
            "-H bad",
            "--m3u-size 0",
            "--lang ru",
            "--cookies /nope",
        ] {
            assert!(tui(wrong).is_err(), "{wrong}");
        }
        assert!(Cli::try_parse_from(["anihub", "cli"]).is_ok());
    }
}
