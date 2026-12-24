//! The application: the stack of screens, events, notifications, playback and MyAnimeList updates.

use std::any::Any;
use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::widgets::{Clear, Widget};
use ratatui::{DefaultTerminal, Frame};
use ratatui_image::picker::Picker;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::{AbortHandle, JoinHandle};
use unicode_width::UnicodeWidthStr;

use super::i18n::{set_language, t, tr};
use super::label::{BOLD, DIM, Label, PLAIN};
use super::playback::{Ask, Hooks, Playback, PlaybackError, command_error};
use super::posters::Posters;
use super::screens::anime::AnimeScreen;
use super::screens::dialogs::{ConfirmDialog, ThemeDialog};
use super::screens::home::{HomeScreen, Tab};
use super::screens::mal_dialogs::ScoreDialog;
use super::screens::settings::{Changes, SettingsDialog};
use super::session::Session;
use super::theme::{self, Theme, role};
use super::widgets::{Canvas, Key, Mouse, MouseKind, wrap};
use super::{mal, posters};
use crate::common::mal::{ListUpdate, MalAnime, MalError};
use crate::common::{history, logs, mal_links, storage, updater};
use crate::extractors;
use crate::players::{self, player_command, resolve_command};
use crate::version::VERSION;

/// How often to look for JSON files found broken (and moved aside) while the app runs.
const TICK: Duration = Duration::from_secs(1);
const FRAME: Duration = Duration::from_millis(100);
/// Updates of MyAnimeList still running at exit get this long to end.
const FINISH_TIMEOUT: Duration = Duration::from_secs(5);

/// Why the app has closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Quit,
    /// The user chose to update anihub: the update runs in the terminal.
    Update,
}

/// What to show at start.
#[derive(Default)]
pub struct Start {
    pub query: Option<String>,
    pub ongoing: bool,
}

// --- screens -----------------------------------------------------------------

/// A key shown in the footer (a click presses it).
pub struct Binding {
    pub key: Key,
    pub hint: &'static str,
    /// In English, translated when drawn.
    pub text: &'static str,
    pub enabled: bool,
}

pub fn binding(key: char, hint: &'static str, text: &'static str) -> Binding {
    Binding { key: Key::new(KeyCode::Char(key)), hint, text, enabled: true }
}

pub fn escape(text: &'static str) -> Binding {
    Binding { key: Key::new(KeyCode::Esc), hint: "esc", text, enabled: true }
}

pub trait Screen: Any {
    fn draw(&mut self, cx: &Cx, canvas: &mut Canvas, area: Rect);
    /// Returns false if the key means nothing here.
    fn key(&mut self, cx: &mut Cx, key: Key) -> bool;
    /// A binding clicked in the footer: works from an input too, where the key would be typed.
    fn command(&mut self, cx: &mut Cx, key: Key) -> bool {
        self.key(cx, key)
    }
    fn mouse(&mut self, _cx: &mut Cx, _mouse: Mouse) {}
    fn paste(&mut self, _cx: &mut Cx, _text: &str) {}
    /// Right after it is shown the first time: the place to start loading.
    fn opened(&mut self, _cx: &mut Cx) {}
    /// The screen over it is closed or a player has ended.
    fn resumed(&mut self, _cx: &mut Cx) {}
    fn title(&self, _cx: &Cx) -> String {
        String::new()
    }
    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        Vec::new()
    }
    /// A dialog over the previous screen.
    fn is_dialog(&self) -> bool {
        true
    }
}

type ScreenId = u64;

struct Entry {
    id: ScreenId,
    screen: Box<dyn Screen>,
}

/// The answer of a dialog, None: it is cancelled.
pub type Callback<T> = Box<dyn FnOnce(&mut App, Option<T>)>;

// --- background work ---------------------------------------------------------

type Job = Box<dyn FnOnce(&mut App) + Send>;

/// Lets background tasks act on the app.
#[derive(Clone)]
pub struct Ui(UnboundedSender<Job>);

impl Ui {
    pub fn send(&self, job: impl FnOnce(&mut App) + Send + 'static) {
        // the app is closed: nobody waits for the result
        let _ = self.0.send(Box::new(job));
    }

    /// Ask the user, false if the dialog is closed.
    fn confirm(&self, question: String, yes: &'static str, no: &'static str) -> BoxFuture<'static, bool> {
        let (sender, answer) = oneshot::channel();
        self.send(move |app| {
            let done = Box::new(move |_: &mut App, yes: Option<bool>| _ = sender.send(yes == Some(true)));
            app.push(ConfirmDialog::new(question, t(yes), t(no), done));
        });
        async move { answer.await.unwrap_or(false) }.boxed()
    }
}

/// A running request of a screen: a new one replaces it, closing the screen cancels it.
#[derive(Default)]
pub struct Task(Option<(AbortHandle, Arc<AtomicBool>)>);

impl Task {
    pub fn cancel(&mut self) {
        if let Some((handle, cancelled)) = self.0.take() {
            handle.abort();
            // its result can be on the way already
            cancelled.store(true, Ordering::Relaxed);
        }
    }

    fn start(&mut self) -> Arc<AtomicBool> {
        self.cancel();
        Arc::default()
    }
}

/// Wait for all the futures, `limit` of them run at once.
pub async fn run_all(futures: Vec<BoxFuture<'static, ()>>, limit: usize) {
    futures::stream::iter(futures).buffer_unordered(limit).collect::<()>().await;
}

impl Drop for Task {
    fn drop(&mut self) {
        self.cancel();
    }
}

// --- context -----------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Information,
    Warning,
    Error,
}

struct Toast {
    title: String,
    text: String,
    severity: Severity,
    until: Instant,
    area: Rect,
}

/// The playback in the background.
#[derive(Default)]
struct PlayerState {
    /// Results of the previous playbacks are not of the current one.
    id: u64,
    status: String,
    progress: Option<(usize, usize)>,
    task: Task,
}

/// What the screens work with.
pub struct Cx {
    pub session: Session,
    pub ui: Ui,
    pub picker: Picker,
    pub posters: Posters,
    /// The newer release found at start.
    new_version: Option<String>,
    theme: &'static Theme,
    toasts: Vec<Toast>,
    player: PlayerState,
    /// List updates read, modify and write the entry: they run one by one.
    mal_lock: Arc<tokio::sync::Mutex<()>>,
    updates: Vec<JoinHandle<()>>,
    /// Acts on the whole app put off until the screen has done with the event.
    deferred: VecDeque<Deferred>,
    /// The screen the event is for.
    current: ScreenId,
    exit: Option<Exit>,
}

impl Cx {
    pub fn notify(&mut self, text: impl Into<String>) {
        self.toast("", text, Severity::Information, 5);
    }

    pub fn warn(&mut self, text: impl Into<String>) {
        self.toast("", text, Severity::Warning, 5);
    }

    pub fn error(&mut self, text: impl Into<String>) {
        self.toast("", text, Severity::Error, 5);
    }

    pub fn toast(&mut self, title: &str, text: impl Into<String>, severity: Severity, seconds: u64) {
        let until = Instant::now() + Duration::from_secs(seconds);
        self.toasts.push(Toast { title: title.into(), text: text.into(), severity, until, area: Rect::default() });
    }

    pub fn defer(&mut self, act: impl FnOnce(&mut App) + 'static) {
        self.deferred.push_back(Box::new(act));
    }

    pub fn open(&mut self, screen: impl Screen) {
        self.defer(|app| app.push(screen));
    }

    /// Close the current screen.
    pub fn close(&mut self) {
        let id = self.current;
        self.defer(move |app| app.close(id));
    }

    /// Show the screen in place of the current one.
    pub fn replace(&mut self, screen: impl Screen) {
        let id = self.current;
        self.defer(move |app| {
            app.screens.retain(|s| s.id != id);
            app.push(screen);
        });
    }

    /// Close the current dialog with the answer.
    pub fn answer<T: 'static>(&mut self, done: &mut Option<Callback<T>>, value: Option<T>) {
        // a second click on the same button
        let Some(done) = done.take() else { return };
        self.close();
        self.defer(move |app| done(app, value));
    }

    /// The answer of a dialog comes back to the current screen.
    pub fn callback<S: Screen, T: 'static>(
        &self,
        handle: impl FnOnce(&mut S, &mut Cx, Option<T>) + 'static,
    ) -> Callback<T> {
        let id = self.current;
        Box::new(move |app, value| app.with_screen(id, |screen, cx| handle(screen, cx, value)))
    }

    /// Run the future in the background, the result comes to the current screen. Replaces the previous `task`.
    pub fn spawn<S: Screen, T: Send + 'static>(
        &self,
        task: &mut Task,
        future: impl Future<Output = T> + Send + 'static,
        done: impl FnOnce(&mut S, &mut Cx, T) + Send + 'static,
    ) {
        let (ui, id) = (self.ui.clone(), self.current);
        let cancelled = task.start();
        let flag = cancelled.clone();
        let handle = tokio::spawn(async move {
            let result = future.await;
            ui.send(move |app| {
                if !flag.load(Ordering::Relaxed) {
                    app.with_screen(id, |screen, cx| done(screen, cx, result));
                }
            });
        });
        task.0 = Some((handle.abort_handle(), cancelled));
    }

    /// Intermediate results of a background future for the current screen.
    pub fn reporter<S: Screen, T: Send + 'static>(
        &self,
        handle: impl Fn(&mut S, &mut Cx, T) + Send + Sync + 'static,
    ) -> impl Fn(T) + Send + Sync + Clone + 'static {
        let (ui, id, handle) = (self.ui.clone(), self.current, Arc::new(handle));
        move |value| {
            let handle = handle.clone();
            ui.send(move |app| app.with_screen(id, |screen, cx| handle(screen, cx, value)));
        }
    }

    /// Change the list on MyAnimeList: goes on when the screen is closed.
    pub fn mal_update<T: Send + 'static>(
        &mut self,
        update: impl Future<Output = T> + Send + 'static,
        done: impl FnOnce(&mut App, T) + Send + 'static,
    ) {
        let (ui, lock) = (self.ui.clone(), self.mal_lock.clone());
        self.updates.retain(|u| !u.is_finished());
        self.updates.push(tokio::spawn(async move {
            let result = {
                let _one_by_one = lock.lock().await;
                update.await
            };
            ui.send(|app| done(app, result));
        }));
    }

    /// `mal_update` with the result for the current screen.
    pub fn mal_update_here<S: Screen, T: Send + 'static>(
        &mut self,
        update: impl Future<Output = T> + Send + 'static,
        done: impl FnOnce(&mut S, &mut Cx, T) + Send + 'static,
    ) {
        let id = self.current;
        self.mal_update(update, move |app, result| app.with_screen(id, |screen, cx| done(screen, cx, result)));
    }

    /// Save the settings of an action that is not the settings dialog: they stay applied if it fails.
    pub fn save_settings(&self) {
        if let Err(e) = self.session.settings.save() {
            log::warn!("failed to save the settings: {e}");
        }
    }

    pub fn copy(&self, text: &str) {
        use base64::Engine;
        let data = base64::engine::general_purpose::STANDARD.encode(text);
        // OSC 52: the terminal puts the text to the clipboard, over ssh too
        let _ = std::io::Write::write_all(&mut std::io::stdout(), format!("\x1b]52;c;{data}\x07").as_bytes());
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }

    pub fn set_theme(&mut self, name: &str) {
        self.theme = theme::get(name);
    }

    pub fn theme_name(&self) -> &'static str {
        self.theme.name
    }

    // --- playback ------------------------------------------------------------

    /// Run a playback in the background, it stops the previous one.
    ///
    /// `title`: the page the progress on MyAnimeList belongs to (extractor name, item key). `status` is shown
    /// until the player starts, `total`: the count of episodes of a batch. The text `run` returns is shown.
    pub fn play<F>(&mut self, title: (String, String), status: String, total: usize, run: impl FnOnce(Playback) -> F)
    where
        F: Future<Output = Result<Option<(String, Severity)>, PlaybackError>> + Send + 'static,
    {
        self.player.id += 1;
        let id = self.player.id;
        let ui = &self.ui;
        let (on_play, on_fetched) = (ui.clone(), ui.clone());
        let confirm = ui.clone();
        let mut hooks = Hooks {
            on_play: Arc::new(move |titles| {
                let status = match titles {
                    [title] => format!("▶ {title}"),
                    _ => format!("▶ {} … {}", titles[0], titles[titles.len() - 1]),
                };
                on_play.send(move |app| app.cx.with_player(id, |player| player.status = status));
            }),
            on_fetched: Arc::new(move |count| {
                on_fetched.send(move |app| app.cx.with_player(id, |player| player.progress = Some((count, total))));
            }),
            confirm_next: Arc::new(move |title| {
                let question = tr!("Play the next episodes starting from «{title}»?", title = title);
                confirm.confirm(question, "Play", "Stop")
            }),
            on_watched: None,
            confirm_watched: None,
        };
        if self.session.mal_tracking() {
            let (track, ask) = (ui.clone(), ui.clone());
            let watched = title.clone();
            hooks.on_watched = Some(Arc::new(move |episode| {
                let title = watched.clone();
                track.send(move |app| app.mal_track(title, episode));
            }));
            let confirm: Ask = Arc::new(move |name| {
                if mal_links::get(&title.0, &title.1).is_none() {
                    return futures::future::ready(false).boxed();
                }
                ask.confirm(tr!("Mark «{title}» as watched on MyAnimeList?", title = name), "Yes", "No")
            });
            hooks.confirm_watched = Some(confirm);
        }
        let future = run(Playback::new(&self.session, hooks));
        self.player.status = status;
        self.player.progress = (total > 1).then_some((0, total));
        let cancelled = self.player.task.start();
        let (ui, flag) = (ui.clone(), cancelled.clone());
        let handle = tokio::spawn(async move {
            let result = future.await;
            ui.send(move |app| {
                if !flag.load(Ordering::Relaxed) {
                    app.played(result);
                }
            });
        });
        self.player.task.0 = Some((handle.abort_handle(), cancelled));
    }

    fn with_player(&mut self, id: u64, change: impl FnOnce(&mut PlayerState)) {
        if self.player.id == id && !self.player.status.is_empty() {
            change(&mut self.player);
        }
    }

    fn stop_playback(&mut self) {
        self.player.task.cancel();
        self.player.status.clear();
        self.player.progress = None;
    }
}

// --- app ---------------------------------------------------------------------

type Deferred = Box<dyn FnOnce(&mut App)>;

pub struct App {
    pub cx: Cx,
    /// The home screen is the first one.
    screens: Vec<Entry>,
    jobs: UnboundedReceiver<Job>,
    last_id: ScreenId,
    frame: usize,
    /// The bindings in the footer by their places.
    footer: Vec<(Rect, Key)>,
}

impl App {
    pub fn new(session: Session, start: Start, picker: Picker) -> Self {
        set_language(&session.settings.language);
        let (sender, jobs) = unbounded_channel();
        let cx = Cx {
            theme: theme::get(&session.settings.theme),
            session,
            ui: Ui(sender),
            picker,
            posters: Posters::default(),
            new_version: None,
            toasts: Vec::new(),
            player: PlayerState::default(),
            mal_lock: Arc::default(),
            updates: Vec::new(),
            deferred: VecDeque::new(),
            current: 0,
            exit: None,
        };
        let mut app = Self { cx, screens: Vec::new(), jobs, last_id: 0, frame: 0, footer: Vec::new() };
        app.push(HomeScreen::new(&app.cx, start));
        if let Some(warning) = app.cx.session.startup_warning() {
            app.cx.toast("", warning, Severity::Warning, 20);
        }
        app.check_player();
        app
    }

    /// Show the app until the user leaves it.
    pub async fn run(mut self, terminal: &mut DefaultTerminal) -> anyhow::Result<(Exit, Session)> {
        self.check_updates();
        self.show_broken_files();
        let mut events = EventStream::new();
        let mut hangup = std::pin::pin!(hangup());
        loop {
            self.settle();
            if let Some(exit) = self.cx.exit {
                self.finish().await;
                return Ok((exit, self.cx.session));
            }
            let mut animated = false;
            terminal.draw(|frame| animated = self.draw(frame))?;
            let mut wait = if animated { FRAME } else { TICK };
            if let Some(until) = self.cx.toasts.iter().map(|t| t.until).min() {
                wait = wait.min(until.saturating_duration_since(Instant::now()));
            }
            tokio::select! {
                event = events.next() => match event {
                    Some(event) => self.event(&event?),
                    // the terminal is gone
                    None => self.cx.exit = Some(Exit::Quit),
                },
                Some(job) = self.jobs.recv() => {
                    job(&mut self);
                    // results come in bunches: one redraw for all that are here
                    while let Ok(job) = self.jobs.try_recv() {
                        self.settle();
                        job(&mut self);
                    }
                }
                () = &mut hangup => self.cx.exit = Some(Exit::Quit),
                () = tokio::time::sleep(wait) => {
                    self.frame += usize::from(animated);
                    self.show_broken_files();
                }
            }
        }
    }

    /// The player is stopped, the updates of MyAnimeList end.
    async fn finish(&mut self) {
        self.cx.stop_playback();
        let updates = futures::future::join_all(std::mem::take(&mut self.cx.updates));
        if tokio::time::timeout(FINISH_TIMEOUT, updates).await.is_err() {
            log::warn!("MyAnimeList did not answer: the last update may be lost");
        }
        players::finish().await;
    }

    /// Do what the screens have put off.
    fn settle(&mut self) {
        while let Some(act) = self.cx.deferred.pop_front() {
            act(self);
        }
    }

    // --- screens -------------------------------------------------------------

    pub fn push(&mut self, screen: impl Screen) {
        self.last_id += 1;
        let id = self.last_id;
        self.screens.push(Entry { id, screen: Box::new(screen) });
        self.with_entry(self.screens.len() - 1, |screen, cx| screen.opened(cx));
    }

    fn with_entry<R>(&mut self, index: usize, act: impl FnOnce(&mut dyn Screen, &mut Cx) -> R) -> R {
        let Entry { id, screen } = &mut self.screens[index];
        self.cx.current = *id;
        act(screen.as_mut(), &mut self.cx)
    }

    /// Nothing happens if the screen is closed.
    fn with_screen<S: Screen>(&mut self, id: ScreenId, act: impl FnOnce(&mut S, &mut Cx)) {
        if let Some(index) = self.screens.iter().position(|s| s.id == id) {
            self.with_entry(index, |screen, cx| {
                if let Some(screen) = (screen as &mut dyn Any).downcast_mut() {
                    act(screen, cx);
                }
            });
        }
    }

    fn close(&mut self, id: ScreenId) {
        // the home screen stays
        let Some(index) = self.screens.iter().skip(1).position(|s| s.id == id) else { return };
        self.screens.remove(index + 1);
        if index + 1 == self.screens.len() {
            self.with_entry(index, |screen, cx| screen.resumed(cx));
        }
    }

    fn top(&mut self, act: impl FnOnce(&mut dyn Screen, &mut Cx)) {
        self.with_entry(self.screens.len() - 1, act);
        self.settle();
    }

    fn has_dialog(&self) -> bool {
        self.screens.last().is_some_and(|s| s.screen.is_dialog())
    }

    pub fn go_home(&mut self) {
        if self.screens.len() > 1 {
            self.screens.truncate(1);
            self.with_entry(0, |screen, cx| screen.resumed(cx));
        }
    }

    pub fn with_home(&mut self, act: impl FnOnce(&mut HomeScreen, &mut Cx)) {
        self.with_screen(self.screens[0].id, act);
    }

    pub fn show_home_tab(&mut self, tab: Tab) {
        self.go_home();
        self.with_home(|home, cx| home.show_tab(cx, tab));
    }

    fn for_anime_screens(&mut self, mut act: impl FnMut(&mut AnimeScreen, &mut Cx)) {
        for id in self.screens.iter().map(|s| s.id).collect::<Vec<_>>() {
            self.with_screen(id, &mut act);
        }
    }

    /// Open a MAL entry from any screen: the linked title page on top, otherwise search it from the home screen.
    pub fn open_mal_anime(&mut self, anime: MalAnime) {
        match linked_page(&self.cx, &anime) {
            Some(page) => self.push(page),
            None => {
                self.go_home();
                self.with_home(|home, cx| home.search_mal_anime(cx, anime));
            }
        }
    }

    // --- events --------------------------------------------------------------

    fn event(&mut self, event: &Event) {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let has = |modifier| key.modifiers.contains(modifier);
                self.key(Key { code: key.code, ctrl: has(KeyModifiers::CONTROL), alt: has(KeyModifiers::ALT) });
            }
            Event::Mouse(mouse) => {
                let kind = match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left) => MouseKind::Click,
                    MouseEventKind::ScrollUp => MouseKind::ScrollUp,
                    MouseEventKind::ScrollDown => MouseKind::ScrollDown,
                    _ => return,
                };
                self.mouse(Mouse { kind, at: Position::new(mouse.column, mouse.row) });
            }
            Event::Paste(text) => self.top(|screen, cx| screen.paste(cx, text)),
            _ => {}
        }
    }

    fn key(&mut self, key: Key) {
        // Ctrl+C too: raw mode gives it to the app
        if key.is_ctrl('q') || key.is_ctrl('c') {
            self.cx.exit = Some(Exit::Quit);
            return;
        }
        let mut handled = false;
        self.top(|screen, cx| handled = screen.key(cx, key));
        if !handled {
            self.app_key(key);
        }
    }

    /// Keys of every page, not of dialogs.
    fn app_key(&mut self, key: Key) {
        if self.has_dialog() {
            return;
        }
        if key.is_ctrl('p') {
            self.push(ThemeDialog::new(&self.cx));
        }
        match key.command() {
            KeyCode::F(2) => self.open_settings(),
            KeyCode::F(9) => self.offer_update(),
            KeyCode::Char('x') => self.cx.stop_playback(),
            _ => {}
        }
        self.settle();
    }

    fn mouse(&mut self, mouse: Mouse) {
        if let Some(i) = self.cx.toasts.iter().position(|t| mouse.clicked(t.area)) {
            self.cx.toasts.remove(i);
        } else if let Some(&(_, key)) = self.footer.iter().find(|(area, _)| mouse.clicked(*area)) {
            // the footer is under the dialog
            if self.has_dialog() {
                return;
            }
            let mut handled = key.is_ctrl('q');
            if handled {
                self.cx.exit = Some(Exit::Quit);
            }
            self.top(|screen, cx| handled = handled || screen.command(cx, key));
            if !handled {
                self.app_key(key);
            }
        } else {
            self.top(|screen, cx| screen.mouse(cx, mouse));
        }
    }

    // --- drawing -------------------------------------------------------------

    /// Returns true if something moves on the screen.
    fn draw(&mut self, frame: &mut Frame) -> bool {
        let now = Instant::now();
        self.cx.toasts.retain(|t| t.until > now);
        let area = frame.area();
        let theme = self.cx.theme;
        let buf = frame.buffer_mut();
        let page = self.screens.iter().rposition(|s| !s.screen.is_dialog()).unwrap_or(0);
        let last = self.screens.len() - 1;
        let images = page == last;
        let mut canvas = Canvas { buf, frame: self.frame, animated: false, images, image: None };
        self.draw_page(&mut canvas, area, page);
        theme.finish(canvas.buf, canvas.image);
        for index in page + 1..=last {
            theme.shade(canvas.buf);
            let Entry { screen, .. } = &mut self.screens[index];
            screen.draw(&self.cx, &mut canvas, area);
            theme.finish(canvas.buf, None);
        }
        let covered = canvas.image;
        self.draw_toasts(canvas.buf, area, covered);
        // the image has its own colors, a notification does not cover it
        theme.finish(canvas.buf, covered);
        canvas.animated
    }

    /// The header, the screen, the player bar and the footer.
    fn draw_page(&mut self, canvas: &mut Canvas, area: Rect, index: usize) {
        let row = |y: u16| Rect { y, height: 1, ..area };
        if area.height < 8 || area.width < 20 {
            canvas.text(area, "anihub: ↔ ↕", PLAIN);
            return;
        }
        let Entry { screen, .. } = &mut self.screens[index];
        let subtitle = screen.title(&self.cx);
        let title = if subtitle.is_empty() { "anihub".into() } else { format!("anihub — {subtitle}") };
        let header = row(area.y);
        canvas.buf.set_style(header, Style::new().bg(role::PANEL));
        let x = area.x + area.width.saturating_sub(title.width() as u16) / 2;
        canvas.text(Rect { x, width: area.right() - x, ..header }, &title, BOLD);

        let mut bottom = area.bottom() - 1;
        let bindings = screen.bindings(&self.cx);
        self.footer = draw_footer(canvas, row(bottom), &self.cx, bindings);
        if !self.cx.player.status.is_empty() {
            bottom -= 1;
            draw_player(canvas, row(bottom), &self.cx.player);
        }
        screen.draw(&self.cx, canvas, Rect { y: area.y + 1, height: bottom - area.y - 1, ..area });
    }

    fn draw_toasts(&mut self, buf: &mut Buffer, area: Rect, image: Option<Rect>) {
        let width = 60.min(area.width.saturating_sub(4));
        let mut bottom = area.bottom().saturating_sub(2);
        for toast in self.cx.toasts.iter_mut().rev() {
            toast.area = Rect::default();
            let mut label = Label::default();
            if !toast.title.is_empty() {
                label = label.add(&toast.title, BOLD).add("\n", PLAIN);
            }
            let lines = wrap(&label.add(&toast.text, PLAIN), width.saturating_sub(4).into());
            let height = lines.len() as u16;
            if height == 0 || bottom < area.y + height + 1 {
                continue;
            }
            let place = Rect { x: area.right() - width - 1, y: bottom - height, width, height };
            if image.is_some_and(|i| i.intersects(place)) {
                continue;
            }
            Clear.render(place, buf);
            buf.set_style(place, Style::new().bg(role::PANEL));
            let color = match toast.severity {
                Severity::Information => role::SUCCESS,
                Severity::Warning => role::WARNING,
                Severity::Error => role::ERROR,
            };
            for (row, line) in place.rows().zip(&lines) {
                buf.set_string(row.x, row.y, "┃", Style::new().fg(color));
                buf.set_line(row.x + 2, row.y, line, row.width - 3);
            }
            toast.area = place;
            bottom -= height + 1;
        }
    }

    // --- start ---------------------------------------------------------------

    /// Tell about every JSON file found broken and moved aside.
    fn show_broken_files(&mut self) {
        for (path, moved) in storage::take_broken_files() {
            let moved = moved.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let text = tr!(
                "{file} was damaged and is reset. The damaged copy is kept next to it: {moved}",
                file = path.display(),
                moved = moved,
            );
            self.cx.toast(t("Damaged file"), text, Severity::Warning, 20);
        }
    }

    fn check_player(&mut self) {
        let settings = &self.cx.session.settings;
        if let Err(e) = resolve_command(player_command(&settings.player, &settings.player_command)) {
            self.cx.toast("", command_error(&e), Severity::Error, 10);
        }
    }

    fn check_updates(&self) {
        let (ui, proxy) = (self.cx.ui.clone(), self.cx.session.proxy().map(String::from));
        tokio::spawn(async move {
            match updater::latest_release(proxy.as_deref()).await {
                Ok(Some(release)) if release.is_newer() => ui.send(|app| app.update_found(release.version)),
                Ok(_) => {}
                Err(e) => log::info!("the update check failed: {e:#}"),
            }
        });
    }

    fn update_found(&mut self, version: String) {
        // F9 stays in the footer after the notification is gone
        let text = format!("anihub {VERSION} → {version}\n{}", t("F9 — update now"));
        self.cx.toast(t("Update available"), text, Severity::Information, 20);
        self.cx.new_version = Some(version);
    }

    /// Close the app and install the new release in the terminal (`anihub update`).
    fn offer_update(&mut self) {
        let Some(version) = &self.cx.new_version else { return };
        let question = tr!(
            "Update anihub {current} → {latest}? anihub will close and the update will run in the terminal.",
            current = VERSION,
            latest = version,
        );
        let done = |app: &mut App, yes: Option<bool>| {
            if yes == Some(true) {
                app.cx.exit = Some(Exit::Update);
            }
        };
        self.push(ConfirmDialog::new(question, t("Update"), t("Later"), Box::new(done)));
    }

    // --- settings ------------------------------------------------------------

    fn open_settings(&mut self) {
        let done = Box::new(|app: &mut App, changes: Option<Changes>| {
            if let Some(changes) = changes {
                app.settings_changed(&changes);
            }
        });
        self.push(SettingsDialog::new(&self.cx, done));
    }

    fn settings_changed(&mut self, changes: &Changes) {
        self.for_anime_screens(|screen, cx| screen.settings_changed(cx));
        if changes.language {
            // the screens keep translated texts: they are made again
            set_language(&self.cx.session.settings.language);
            self.screens.clear();
            self.push(HomeScreen::new(&self.cx, Start::default()));
        } else if changes.sites {
            self.with_home(HomeScreen::reset);
        } else if changes.mal {
            self.with_home(HomeScreen::reset_mal);
        }
    }

    // --- playback ------------------------------------------------------------

    fn played(&mut self, result: Result<Option<(String, Severity)>, PlaybackError>) {
        self.cx.stop_playback();
        match result {
            Ok(Some((text, severity))) => self.cx.toast("", text, severity, 5),
            Ok(None) => {}
            Err(e) => self.cx.toast("", e.to_string(), Severity::Error, 8),
        }
        // the history has the new episode
        if self.screens.len() == 1 {
            self.with_home(|home, cx| home.resumed(cx));
        }
    }

    // --- MyAnimeList ---------------------------------------------------------

    /// Count the watched episode of the title on MyAnimeList.
    fn mal_track(&mut self, title: (String, String), episode: i64) {
        let Some(id) = mal_links::get(&title.0, &title.1).as_ref().and_then(mal_links::mal_id) else {
            self.cx.warn(t("The episode is not counted on MyAnimeList: link the title first (l on the title page)"));
            return;
        };
        if episode < 1 {
            self.cx.warn(tr!(
                "Episode «{episode}» is not counted on MyAnimeList: it counts episodes 1, 2, 3… \
                 Set the watched episodes on the title page (e)",
                episode = episode,
            ));
            return;
        }
        let client = self.cx.session.mal().clone();
        self.cx.mal_update(async move { mal::episode_watched(&client, id, episode).await }, move |app, result| {
            app.mal_tracked(&title, episode, result)
        });
    }

    fn mal_tracked(
        &mut self,
        title: &(String, String),
        episode: i64,
        result: Result<(MalAnime, ListUpdate), MalError>,
    ) {
        let (anime, update) = match result {
            Ok(result) => result,
            Err(e) => {
                log::warn!("episode {episode} of {title:?} is not counted on MyAnimeList: {e}");
                let text = match e {
                    MalError::Auth(_) => tr!("{error}. Log in again in settings (F2)", error = e),
                    _ => tr!("The episode is not counted on MyAnimeList: {error}", error = e),
                };
                self.cx.error(text);
                return;
            }
        };
        if anime.num_episodes > 0 && episode > anime.num_episodes {
            // eg: the site numbers the episodes of all seasons in a row
            self.cx.warn(tr!(
                "Episode {episode} is not counted on MyAnimeList: «{title}» has {total} episodes there. \
                 Check the link on the title page (l)",
                episode = episode,
                title = anime.title,
                total = anime.num_episodes,
            ));
        }
        self.for_anime_screens(|screen, cx| {
            if screen.is_title(&title.0, &title.1) {
                screen.set_mal(cx, Some(anime.clone()));
            }
        });
        if update.is_empty() {
            return;
        }
        self.cx.toast("MyAnimeList", mal::describe(&anime, true).plain(), Severity::Information, 5);
        if update.status.as_deref() == Some("completed") {
            self.offer_score(anime);
        }
    }

    /// The title is completed: ask for a score (the current one is preselected, Esc to skip).
    fn offer_score(&mut self, anime: MalAnime) {
        let asked = |s: &Entry| {
            (s.screen.as_ref() as &dyn Any).downcast_ref::<ScoreDialog>().is_some_and(|s| s.anime_id == Some(anime.id))
        };
        if self.screens.iter().any(asked) {
            return;
        }
        let current = anime.list_status.as_ref().map_or(0, |s| s.score);
        let message = tr!("You have watched «{title}» to the end. Rate it on MyAnimeList?", title = anime.title);
        let title = anime.title.clone();
        let id = anime.id;
        let done = Box::new(move |app: &mut App, score: Option<i64>| {
            if let Some(score) = score.filter(|s| *s != current) {
                app.mal_rate(anime, score);
            }
        });
        self.push(ScoreDialog::offer(&title, current, message, id, done));
    }

    fn mal_rate(&mut self, mut anime: MalAnime, score: i64) {
        let client = self.cx.session.mal().clone();
        let id = anime.id;
        let update = async move { client.update(id, &ListUpdate { score: Some(score), ..Default::default() }).await };
        self.cx.mal_update(update, move |app, result| match result {
            Ok(status) => {
                anime.list_status = Some(status);
                app.for_anime_screens(|screen, cx| {
                    if screen.mal_id() == Some(id) {
                        screen.set_mal(cx, Some(anime.clone()));
                    }
                });
                app.cx.notify(tr!("MyAnimeList updated: {summary}", summary = mal::describe(&anime, true).plain()));
            }
            Err(e) => app.cx.error(e.to_string()),
        });
    }
}

/// The page of the title linked to the MAL entry.
pub fn linked_page(cx: &Cx, anime: &MalAnime) -> Option<AnimeScreen> {
    let link = mal_links::find_by_mal_id(anime.id, &cx.session.settings.extractor_name)?;
    let extractor = extractors::get(history::entry_extractor(&link))?;
    Some(AnimeScreen::new(cx, history::restore_item(&link)?, extractor, None))
}

fn draw_footer(canvas: &mut Canvas, area: Rect, cx: &Cx, mut bindings: Vec<Binding>) -> Vec<(Rect, Key)> {
    canvas.buf.set_style(area, Style::new().bg(role::PANEL));
    let function = |n: u8, hint, text| Binding { key: Key::new(KeyCode::F(n)), hint, text, enabled: true };
    bindings.push(function(2, "f2", "Settings"));
    if cx.new_version.is_some() {
        bindings.insert(0, function(9, "f9", "Update anihub"));
    }
    if !cx.player.status.is_empty() {
        bindings.insert(0, binding('x', "x", "Stop"));
    }
    bindings.push(Binding { key: Key::ctrl('q'), hint: "^q", text: "Quit", enabled: true });
    let mut places = Vec::new();
    let mut x = area.x + 1;
    for binding in bindings {
        let text = t(binding.text);
        let width = (binding.hint.width() + text.width() + 1) as u16;
        if x + width > area.right() {
            break;
        }
        let place = Rect { x, width, ..area };
        let style = if binding.enabled { PLAIN } else { DIM };
        canvas.text(place, binding.hint, if binding.enabled { BOLD.fg(role::TEXT_ACCENT) } else { DIM });
        let after = binding.hint.width() as u16 + 1;
        canvas.text(Rect { x: x + after, width: width - after, ..area }, text, style);
        places.push((place, binding.key));
        x += width + 2;
    }
    places
}

fn draw_player(canvas: &mut Canvas, area: Rect, player: &PlayerState) {
    const BAR: usize = 20;
    canvas.buf.set_style(area, Style::new().bg(role::PRIMARY_MUTED));
    let mut text = Rect { x: area.x + 2, width: area.width - 4, ..area };
    if let Some((count, total)) = player.progress {
        let done = BAR * count / total.max(1);
        let counts = format!(" {count}/{total}");
        let width = (BAR + counts.len()) as u16;
        if text.width > width + 10 {
            let bar = Rect { x: text.right() - width, width, ..text };
            canvas.text(bar, &"━".repeat(BAR), DIM);
            canvas.text(bar, &"━".repeat(done), Style::new().fg(role::ACCENT));
            canvas.text(Rect { x: bar.x + BAR as u16, width: counts.len() as u16, ..bar }, &counts, PLAIN);
            text.width -= width + 1;
        }
    }
    canvas.text(text, &player.status, PLAIN);
}

/// The terminal window is closed or the system asks to stop: leave like on Ctrl+Q, the player must not stay.
#[cfg(unix)]
async fn hangup() {
    use tokio::signal::unix::{SignalKind, signal};
    match (signal(SignalKind::hangup()), signal(SignalKind::terminate())) {
        (Ok(mut hangup), Ok(mut terminate)) => {
            tokio::select! { _ = hangup.recv() => {}, _ = terminate.recv() => {} }
        }
        _ => std::future::pending().await,
    }
}

#[cfg(windows)]
async fn hangup() {
    match tokio::signal::windows::ctrl_close() {
        Ok(mut close) => _ = close.recv().await,
        Err(_) => std::future::pending().await,
    }
}

/// Run the app in the terminal.
pub async fn run(session: Session, start: Start) -> anyhow::Result<(Exit, Session)> {
    use crossterm::event::{DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture};
    use crossterm::execute;

    logs::to_file();
    // it restores the terminal on a panic too
    let mut terminal = ratatui::try_init()?;
    let restore = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(std::io::stdout(), DisableMouseCapture, DisableBracketedPaste);
        log::error!("{info}");
        restore(info);
    }));
    let picker = posters::picker();
    let _ = execute!(std::io::stdout(), EnableMouseCapture, EnableBracketedPaste);
    let result = App::new(session, start, picker).run(&mut terminal).await;
    let _ = execute!(std::io::stdout(), DisableMouseCapture, DisableBracketedPaste);
    ratatui::restore();
    logs::to_stderr_again();
    result
}

#[cfg(test)]
pub mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::tui::session::Settings;

    /// The app on a screen in memory.
    pub struct TestApp {
        pub app: App,
        terminal: Terminal<TestBackend>,
    }

    impl TestApp {
        pub fn new(start: Start) -> Self {
            Self::with(
                Settings { extractor_name: "fake".into(), player: "custom".into(), ..Settings::default() },
                start,
            )
        }

        pub fn with(settings: Settings, start: Start) -> Self {
            let app = App::new(Session::new(settings).unwrap(), start, Picker::halfblocks());
            Self { app, terminal: Terminal::new(TestBackend::new(120, 40)).unwrap() }
        }

        pub fn screen(&mut self) -> String {
            self.app.settle();
            self.terminal.draw(|frame| _ = self.app.draw(frame)).unwrap();
            let buf = self.terminal.backend().buffer();
            let row = |row: Rect| row.columns().map(|c| buf[(c.x, c.y)].symbol()).collect::<String>();
            buf.area.rows().map(row).collect::<Vec<_>>().join("\n")
        }

        /// "down enter a": names of keys or characters.
        pub fn press(&mut self, keys: &str) {
            for key in keys.split(' ') {
                let code = match key {
                    "up" => KeyCode::Up,
                    "down" => KeyCode::Down,
                    "left" => KeyCode::Left,
                    "right" => KeyCode::Right,
                    "enter" => KeyCode::Enter,
                    "esc" => KeyCode::Esc,
                    "tab" => KeyCode::Tab,
                    "backtab" => KeyCode::BackTab,
                    "space" => KeyCode::Char(' '),
                    "f2" => KeyCode::F(2),
                    "f9" => KeyCode::F(9),
                    _ => KeyCode::Char(key.chars().next().unwrap()),
                };
                self.app.key(Key::new(code));
            }
        }

        /// Clear the input.
        pub fn clear(&mut self) {
            self.app.key(Key::ctrl('u'));
        }

        pub fn type_text(&mut self, text: &str) {
            self.app.event(&Event::Paste(text.into()));
        }

        /// Click the text on the screen.
        pub fn click(&mut self, text: &str) {
            let screen = self.screen();
            let found = screen.lines().enumerate().find_map(|(y, line)| Some((y, line.split_once(text)?.0.width())));
            let (y, x) = found.unwrap_or_else(|| panic!("no «{text}» on the screen:\n{screen}"));
            self.app.mouse(Mouse { kind: MouseKind::Click, at: Position::new(x as u16, y as u16) });
        }

        /// Wait until the screen has the text.
        pub async fn wait(&mut self, text: &str) -> String {
            self.wait_for(text, |screen| screen.contains(text)).await
        }

        pub async fn wait_for(&mut self, what: &str, ready: impl Fn(&str) -> bool) -> String {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                let screen = self.screen();
                if ready(&screen) {
                    return screen;
                }
                match tokio::time::timeout_at(deadline, self.app.jobs.recv()).await {
                    Ok(Some(job)) => job(&mut self.app),
                    _ => panic!("no «{what}» on the screen:\n{screen}"),
                }
            }
        }
    }

    #[tokio::test]
    async fn keys_of_the_app() {
        let mut test = TestApp::new(Start::default());
        // the custom player has no command
        assert!(test.screen().contains("Player not found: ?"));
        test.press("tab");
        test.app.key(Key::ctrl('p'));
        assert!(test.screen().contains("nord"));
        test.press("down enter");
        assert_eq!(Settings::load(true).theme, "textual-light");
        test.press("f9");
        assert!(!test.screen().contains("Update anihub"));
        test.app.update_found("99.0".into());
        test.click("Update anihub");
        test.press("y");
        assert_eq!(test.app.cx.exit, Some(Exit::Update));
    }

    #[tokio::test]
    async fn small_terminals_do_not_break_it() {
        let mut test = TestApp::new(Start::default());
        for (width, height) in [(1, 1), (20, 8), (30, 10), (60, 15), (300, 90)] {
            test.terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            test.press("f2");
            test.screen();
            test.press("esc");
            for tab in ["/", "o", "w", "h", "m", "n"] {
                test.press("esc");
                test.press(tab);
                test.screen();
            }
        }
    }
}
