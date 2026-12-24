//! MyAnimeList dialogs: the score, watched episodes, the search of an entry, a user name and the login.

use crossterm::event::KeyCode;
use ratatui::layout::Rect;

use super::dialogs::{WIDTH, text_width};
use crate::common::mal::{
    APICONFIG_URL, AuthRequest, MIN_QUERY_LENGTH, MalAnime, REDIRECT_URI, SCORE_LABELS, wait_for_redirect,
};
use crate::tui::app::{Callback, Cx, Screen, Task};
use crate::tui::i18n::{t, tr};
use crate::tui::label::{BOLD, DIM, Label, PLAIN};
use crate::tui::mal::{describe, score_label};
use crate::tui::widgets::{
    Button, Canvas, Direction, Input, InputEvent, ItemList, Key, ListEvent, Mouse, dialog, draw_buttons, take, wrap,
};

// --- score -------------------------------------------------------------------

/// Pick a score 10..1 or remove it (0).
pub struct ScoreDialog {
    title: String,
    /// Shown above the scores, eg: why the dialog was opened by itself.
    message: String,
    /// The title the dialog was opened for by itself.
    pub anime_id: Option<i64>,
    scores: ItemList<i64>,
    done: Option<Callback<i64>>,
}

impl ScoreDialog {
    pub fn new(title: &str, current: i64, done: Callback<i64>) -> Self {
        let mut scores = ItemList::new("");
        scores.set((0..=SCORE_LABELS.len() as i64).rev().collect(), |score| {
            Label::new(score_label(*score), if *score > 0 { PLAIN } else { DIM }).into()
        });
        if current > 0 {
            scores.highlight((SCORE_LABELS.len() as i64 - current).max(0) as usize);
        }
        let title = tr!("Rate «{title}»", title = title);
        Self { title, message: String::new(), anime_id: None, scores, done: Some(done) }
    }

    pub fn offer(title: &str, current: i64, message: String, anime_id: i64, done: Callback<i64>) -> Self {
        Self { message, anime_id: Some(anime_id), ..Self::new(title, current, done) }
    }

    fn event(&mut self, cx: &mut Cx, event: ListEvent) {
        if let ListEvent::Chosen(i) = event {
            cx.answer(&mut self.done, Some(self.scores.items[i]));
        }
    }
}

impl Screen for ScoreDialog {
    fn draw(&mut self, _cx: &Cx, canvas: &mut Canvas, area: Rect) {
        let mut text = Label::new(&self.title, BOLD);
        let mut hint = t("Digits 1-9, 0 for 10").to_string();
        if !self.message.is_empty() {
            text = text.add(format!("\n{}", self.message), PLAIN);
            hint = format!("{hint} · {}", t("Esc — later"));
        }
        let height = wrap(&text, text_width(area, WIDTH)).len() as u16;
        let list = self.scores.items.len() as u16 + 2;
        let mut inner = dialog(canvas, area, WIDTH, height + list + 1);
        canvas.paragraph(take(&mut inner, height), &text);
        let place = Rect { height: list.min(inner.height.saturating_sub(1)), ..inner };
        self.scores.draw(canvas, place, true);
        take(&mut inner, place.height);
        canvas.text(inner, &hint, DIM);
    }

    fn key(&mut self, cx: &mut Cx, key: Key) -> bool {
        match key.command() {
            KeyCode::Esc => cx.answer(&mut self.done, None),
            KeyCode::Char('0') => cx.answer(&mut self.done, Some(10)),
            KeyCode::Char(c @ '1'..='9') => cx.answer(&mut self.done, Some(i64::from(c as u8 - b'0'))),
            _ => {
                let event = self.scores.key(key);
                self.event(cx, event);
            }
        }
        true
    }

    fn mouse(&mut self, cx: &mut Cx, mouse: Mouse) {
        let event = self.scores.mouse(mouse);
        self.event(cx, event);
    }
}

// --- one input ---------------------------------------------------------------

/// Draw a dialog of a title, an input and a hint.
fn draw_input(canvas: &mut Canvas, area: Rect, title: &str, input: &mut Input, hint: &str) {
    let mut inner = dialog(canvas, area, WIDTH, 4 + u16::from(!hint.is_empty()));
    canvas.text(take(&mut inner, 1), title, BOLD);
    input.draw(canvas, take(&mut inner, 3), true);
    canvas.text(inner, hint, DIM);
}

/// Edit the watched episodes count.
pub struct EpisodesDialog {
    title: String,
    total: i64,
    input: Input,
    done: Option<Callback<i64>>,
}

impl EpisodesDialog {
    pub fn new(title: &str, current: i64, total: i64, done: Callback<i64>) -> Self {
        let title = tr!("Watched episodes of «{title}»", title = title);
        let placeholder = if total > 0 { tr!("of {total}", total = total) } else { String::new() };
        Self { title, total, input: Input::new(current.to_string(), placeholder), done: Some(done) }
    }

    /// An empty field is no episodes.
    fn count(&self) -> Option<i64> {
        let text = self.input.value().trim();
        let count = if text.is_empty() { 0 } else { text.parse().ok()? };
        (count >= 0 && (self.total <= 0 || count <= self.total)).then_some(count)
    }
}

impl Screen for EpisodesDialog {
    fn draw(&mut self, _cx: &Cx, canvas: &mut Canvas, area: Rect) {
        self.input.invalid = self.count().is_none();
        let hint = if self.total > 0 { tr!("of {total}, Enter to save", total = self.total) } else { String::new() };
        draw_input(canvas, area, &self.title, &mut self.input, &hint);
    }

    fn key(&mut self, cx: &mut Cx, key: Key) -> bool {
        if key.code == KeyCode::Esc {
            cx.answer(&mut self.done, None);
        } else if self.input.key(key) == InputEvent::Submitted {
            match self.count() {
                Some(count) => cx.answer(&mut self.done, Some(count)),
                None => cx.error(t("Fix the highlighted fields")),
            }
        }
        true
    }

    fn paste(&mut self, _cx: &mut Cx, text: &str) {
        self.input.insert(text);
    }
}

/// A MyAnimeList user name to open the profile of.
pub struct UserDialog {
    input: Input,
    done: Option<Callback<String>>,
}

impl UserDialog {
    pub fn new(done: Callback<String>) -> Self {
        Self { input: Input::new("", t("User name, Enter to open the profile")), done: Some(done) }
    }
}

impl Screen for UserDialog {
    fn draw(&mut self, _cx: &Cx, canvas: &mut Canvas, area: Rect) {
        draw_input(canvas, area, t("MyAnimeList user"), &mut self.input, "");
    }

    fn key(&mut self, cx: &mut Cx, key: Key) -> bool {
        if key.code == KeyCode::Esc {
            cx.answer(&mut self.done, None);
        } else if self.input.key(key) == InputEvent::Submitted {
            let name = self.input.value().trim().to_string();
            cx.answer(&mut self.done, Some(name).filter(|n| !n.is_empty()));
        }
        true
    }

    fn paste(&mut self, _cx: &mut Cx, text: &str) {
        self.input.insert(text);
    }
}

// --- search ------------------------------------------------------------------

/// Choose the MAL entry of the title by hand.
pub struct MalSearchDialog {
    query: Input,
    results: ItemList<MalAnime>,
    in_list: bool,
    task: Task,
    done: Option<Callback<MalAnime>>,
}

impl MalSearchDialog {
    pub fn new(query: String, done: Callback<MalAnime>) -> Self {
        Self {
            query: Input::new(query, t("Original or english title, Enter to search")),
            results: ItemList::new(t("Type a query and press Enter")),
            in_list: false,
            task: Task::default(),
            done: Some(done),
        }
    }

    fn search(&mut self, cx: &mut Cx) {
        let query = self.query.value().trim().to_string();
        if query.is_empty() {
            return;
        }
        self.results.loading = true;
        let client = cx.session.mal().clone();
        let text = query.clone();
        let request = async move { client.search(&text).await };
        cx.spawn(&mut self.task, request, move |dialog: &mut Self, cx, result| {
            dialog.results.loading = false;
            match result {
                Ok(found) => {
                    dialog.results.empty_text = if query.chars().count() >= MIN_QUERY_LENGTH {
                        tr!("Nothing found for «{query}»", query = query)
                    } else {
                        t("At least 3 characters").into()
                    };
                    dialog.in_list = !found.is_empty();
                    dialog.results.set(found, |anime| describe(anime, true).into());
                }
                Err(e) => cx.error(e.to_string()),
            }
        });
    }

    fn event(&mut self, cx: &mut Cx, event: ListEvent) {
        match event {
            ListEvent::Chosen(i) => cx.answer(&mut self.done, Some(self.results.items[i].clone())),
            ListEvent::Edge(Direction::Up) => self.in_list = false,
            _ => {}
        }
    }
}

impl Screen for MalSearchDialog {
    fn opened(&mut self, cx: &mut Cx) {
        self.search(cx);
    }

    fn draw(&mut self, _cx: &Cx, canvas: &mut Canvas, area: Rect) {
        let mut inner = dialog(canvas, area, WIDTH, (area.height * 4 / 5).saturating_sub(4));
        canvas.text(take(&mut inner, 1), t("Find the title on MyAnimeList"), BOLD);
        self.query.draw(canvas, take(&mut inner, 3), !self.in_list);
        self.results.draw(canvas, inner, self.in_list);
    }

    fn key(&mut self, cx: &mut Cx, key: Key) -> bool {
        match key.code {
            KeyCode::Esc => cx.answer(&mut self.done, None),
            KeyCode::Tab | KeyCode::BackTab => self.in_list = !self.in_list,
            KeyCode::Down if !self.in_list => self.in_list = true,
            _ if self.in_list => {
                let event = self.results.key(key);
                self.event(cx, event);
            }
            _ => {
                if self.query.key(key) == InputEvent::Submitted {
                    self.search(cx);
                }
            }
        }
        true
    }

    fn mouse(&mut self, cx: &mut Cx, mouse: Mouse) {
        if self.query.mouse(mouse) {
            self.in_list = false;
            return;
        }
        let event = self.results.mouse(mouse);
        self.event(cx, event);
    }

    fn paste(&mut self, _cx: &mut Cx, text: &str) {
        if !self.in_list {
            self.query.insert(text);
        }
    }
}

// --- login -------------------------------------------------------------------

/// Without a graphical session a console browser would break the screen.
fn can_open_browser() -> bool {
    cfg!(any(windows, target_os = "macos"))
        || ["DISPLAY", "WAYLAND_DISPLAY"].iter().any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
}

/// Open the page in the browser, false: it is not possible.
pub fn open_browser(url: &str) -> bool {
    can_open_browser() && open::that_detached(url).inspect_err(|e| log::warn!("no browser: {e}")).is_ok()
}

/// OAuth login: the browser redirects to the local server, or the user pastes the redirect url.
///
/// Answers with the user name.
pub struct LoginDialog {
    auth: AuthRequest,
    opened: bool,
    redirect: Input,
    /// Open, copy, cancel.
    buttons: [Button; 3],
    /// The button with the focus, None: the input.
    focus: Option<usize>,
    redirect_task: Task,
    login_task: Task,
    done: Option<Callback<String>>,
}

impl LoginDialog {
    pub fn new(cx: &Cx, done: Callback<String>) -> Self {
        Self {
            auth: cx.session.mal().new_auth_request(),
            opened: false,
            redirect: Input::new("", format!("{REDIRECT_URI}?code=…")),
            buttons: ["Open browser", "Copy link", "Cancel"].map(|label| Button::new(t(label))),
            focus: None,
            redirect_task: Task::default(),
            login_task: Task::default(),
            done: Some(done),
        }
    }

    fn login(&mut self, cx: &mut Cx, code: String) {
        let (client, auth) = (cx.session.mal().clone(), self.auth.clone());
        let request = async move { client.login(&auth, &code).await };
        cx.spawn(&mut self.login_task, request, |dialog: &mut Self, cx, result| match result {
            Ok((name, not_saved)) => {
                if let Some(e) = not_saved {
                    // logged in, but only until anihub exits
                    cx.warn(tr!("Logged in, but the login is not saved: {error}", error = e));
                }
                cx.answer(&mut dialog.done, Some(name));
            }
            Err(e) => cx.error(e.to_string()),
        });
    }

    fn press(&mut self, cx: &mut Cx, button: usize) {
        match button {
            0 => {
                if !open_browser(&self.auth.url()) {
                    cx.warn(t("Could not open the browser, copy the link"));
                }
            }
            1 => {
                cx.copy(&self.auth.url());
                cx.notify(t("Link copied"));
            }
            _ => cx.answer(&mut self.done, None),
        }
    }
}

impl Screen for LoginDialog {
    fn opened(&mut self, cx: &mut Cx) {
        self.opened = open_browser(&self.auth.url());
        self.focus = (!self.opened).then_some(0);
        let auth = self.auth.clone();
        let request = async move { wait_for_redirect(&auth).await };
        cx.spawn(&mut self.redirect_task, request, |dialog: &mut Self, cx, result| match result {
            Ok(Ok(code)) => dialog.login(cx, code),
            Ok(Err(e)) => cx.error(e.to_string()),
            Err(e) => {
                log::warn!("cannot wait for the redirect of MyAnimeList: {e}");
                let text = tr!("Port of {url} is busy: paste the redirect address manually", url = REDIRECT_URI);
                cx.warn(text);
            }
        });
    }

    fn draw(&mut self, _cx: &Cx, canvas: &mut Canvas, area: Rect) {
        let help = if self.opened {
            t("Allow access in the browser, it will return you here automatically.")
        } else {
            t("Open this link in a browser and allow access:")
        };
        let text = Label::new(t("Log in to MyAnimeList"), BOLD)
            .add(format!("\n\n{help}\n\n"), PLAIN)
            .add(self.auth.url(), DIM)
            .add(format!("\n\n{}", t("Or paste the address of the page you were redirected to")), PLAIN);
        let height = wrap(&text, text_width(area, WIDTH)).len() as u16;
        let mut inner = dialog(canvas, area, WIDTH, height + 5);
        let buttons = Rect { y: inner.bottom().saturating_sub(1), height: inner.height.min(1), ..inner };
        inner.height = inner.height.saturating_sub(5);
        canvas.paragraph(inner, &text);
        let input = Rect { y: inner.bottom(), height: 3, ..inner };
        self.redirect.draw(canvas, input, self.focus.is_none());
        draw_buttons(canvas, buttons, &mut self.buttons, self.focus);
    }

    fn key(&mut self, cx: &mut Cx, key: Key) -> bool {
        let last = self.buttons.len() - 1;
        match (key.code, self.focus) {
            (KeyCode::Esc, _) => cx.answer(&mut self.done, None),
            (KeyCode::Tab | KeyCode::Down, None) => self.focus = Some(0),
            (KeyCode::BackTab, None) => self.focus = Some(last),
            (KeyCode::Tab | KeyCode::Right, Some(i)) => self.focus = (i < last).then_some(i + 1),
            (KeyCode::BackTab | KeyCode::Left, Some(i)) => self.focus = i.checked_sub(1),
            (KeyCode::Up, Some(_)) => self.focus = None,
            (_, Some(i)) if self.buttons[i].pressed(key) => self.press(cx, i),
            (_, Some(_)) => {}
            (_, None) => {
                if self.redirect.key(key) == InputEvent::Submitted {
                    match self.auth.parse_redirect(self.redirect.value()) {
                        Ok(code) => self.login(cx, code),
                        Err(e) => cx.error(e.to_string()),
                    }
                }
            }
        }
        true
    }

    fn mouse(&mut self, cx: &mut Cx, mouse: Mouse) {
        if let Some(i) = self.buttons.iter().position(|b| b.clicked(mouse)) {
            self.press(cx, i);
        } else if self.redirect.mouse(mouse) {
            self.focus = None;
        }
    }

    fn paste(&mut self, _cx: &mut Cx, text: &str) {
        self.focus = None;
        self.redirect.insert(text);
    }
}

pub fn client_id_help() -> String {
    tr!(
        "Create an API client at {url}: App Type «other», App Redirect URL {redirect}. Paste its Client ID here.",
        url = APICONFIG_URL,
        redirect = REDIRECT_URI,
    )
}
