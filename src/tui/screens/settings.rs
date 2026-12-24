//! The settings form, saved as the fields change: no Save button.
//!
//! Changes that rebuild the session (network, source) or the screens (language) are applied on closing.

use crossterm::event::KeyCode;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;

use super::dialogs::WIDTH;
use super::mal_dialogs::{LoginDialog, client_id_help};
use crate::common::utils::{PROXY_SCHEMES, validate_proxy_url};
use crate::extractors;
use crate::players::PLAYERS;
use crate::tui::app::{Callback, Cx, Screen};
use crate::tui::i18n::{LANGUAGES, t, tr};
use crate::tui::label::{BOLD, DIM, Label, PLAIN};
use crate::tui::posters;
use crate::tui::session::{QUALITIES, Settings};
use crate::tui::theme::role;
use crate::tui::widgets::{
    Button, Canvas, Input, InputEvent, Key, Mouse, MouseKind, Select, SelectEvent, dialog, take, wrap,
};

/// What the rest of the app has to apply after the settings are closed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub language: bool,
    /// The source or the network.
    pub sites: bool,
    /// The MyAnimeList account.
    pub mal: bool,
}

/// The fields from top to bottom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Language,
    Posters,
    SubtitlesFirst,
    ShowLeaked,
    Source,
    Quality,
    Player,
    PlayerCommand,
    PlayerArgs,
    StreamProxy,
    M3uSize,
    Proxy,
    Timeout,
    ClientId,
    MalAuto,
    Login,
    Close,
}

const FIELDS: [Field; 17] = [
    Field::Language,
    Field::Posters,
    Field::SubtitlesFirst,
    Field::ShowLeaked,
    Field::Source,
    Field::Quality,
    Field::Player,
    Field::PlayerCommand,
    Field::PlayerArgs,
    Field::StreamProxy,
    Field::M3uSize,
    Field::Proxy,
    Field::Timeout,
    Field::ClientId,
    Field::MalAuto,
    Field::Login,
    Field::Close,
];

pub struct SettingsDialog {
    focus: Field,
    language: Select<String>,
    source: Select<String>,
    quality: Select<i64>,
    player: Select<String>,
    player_command: Input,
    player_args: Input,
    m3u_size: Input,
    proxy: Input,
    timeout: Input,
    client_id: Input,
    login: Button,
    close: Button,
    /// Why the proxy is refused.
    proxy_error: String,
    /// The settings before the dialog.
    before: Settings,
    was_logged_in: bool,
    save_failed: bool,
    /// The rows of the fields on the form, for the scrolling and the mouse.
    places: Vec<(Field, Rect)>,
    scroll: u16,
    /// Scroll to the focused field with the next drawing.
    follow: bool,
    view: Rect,
    done: Option<Callback<Changes>>,
}

fn options<T: ToString>(values: impl IntoIterator<Item = T>) -> Vec<(String, String)> {
    values.into_iter().map(|v| (v.to_string(), v.to_string())).collect()
}

impl SettingsDialog {
    pub fn new(cx: &Cx, done: Callback<Changes>) -> Self {
        let s = cx.session.settings.clone();
        let languages = LANGUAGES.iter().map(|(code, name)| (name.to_string(), code.to_string())).collect();
        let mut qualities = QUALITIES.to_vec();
        if !qualities.contains(&s.quality) {
            qualities.push(s.quality);
            qualities.sort_by(|a, b| b.cmp(a));
        }
        let players = PLAYERS.map(|p| {
            let label = match p {
                "custom" => t("Other (command)"),
                "vlc" => "VLC",
                _ => p,
            };
            (label.to_string(), p.to_string())
        });
        let mut screen = Self {
            focus: Field::Language,
            language: Select::new(languages, &s.language),
            source: Select::new(options(extractors::names()), &s.extractor_name),
            quality: Select::new(qualities.into_iter().map(|q| (format!("{q}p"), q)).collect(), &s.quality),
            player: Select::new(players.into(), &s.player),
            player_command: Input::new(&s.player_command, "celluloid, haruna, /path/to/player"),
            player_args: Input::new(&s.player_args, "--fullscreen"),
            m3u_size: Input::new(s.m3u_size.to_string(), ""),
            proxy: Input::new(s.proxy.clone().unwrap_or_default(), "socks5://user:password@host:port"),
            // 2.5 stays 2.5: shown as "2", it would be saved as 2 with the next change of any field
            timeout: Input::new(s.timeout.to_string(), ""),
            client_id: Input::new(&s.mal_client_id, "0123456789abcdef0123456789abcdef"),
            login: Button::default(),
            close: Button::new(t("Close")),
            proxy_error: String::new(),
            before: s,
            was_logged_in: cx.session.mal().logged_in(),
            save_failed: false,
            places: Vec::new(),
            scroll: 0,
            follow: true,
            view: Rect::default(),
            done: Some(done),
        };
        // a saved proxy the session refused at start is shown with its error
        screen.validate();
        screen
    }

    // --- values --------------------------------------------------------------

    fn proxy_value(&self) -> Result<Option<String>, String> {
        let text = self.proxy.value().trim();
        if text.is_empty() { Ok(None) } else { validate_proxy_url(text).map(Some) }
    }

    fn m3u_value(&self) -> Option<usize> {
        self.m3u_size.value().trim().parse().ok().filter(|n| (1..=100).contains(n))
    }

    fn timeout_value(&self) -> Option<f64> {
        self.timeout.value().trim().parse().ok().filter(|t: &f64| t.is_finite() && *t >= 1.0)
    }

    fn is_custom(&self) -> bool {
        self.player.value().is_some_and(|p| p == "custom")
    }

    fn validate(&mut self) {
        self.m3u_size.invalid = self.m3u_value().is_none();
        self.timeout.invalid = self.timeout_value().is_none();
        let refused = self.proxy_value().is_err();
        self.proxy.invalid = refused;
        self.proxy_error = if refused {
            // not every scheme works (no socks4)
            tr!("format: scheme://user:password@host:port, scheme: {schemes}", schemes = PROXY_SCHEMES.join(", "))
        } else {
            String::new()
        };
    }

    /// Copy the fields to the settings and save them: fields with errors keep the previous values.
    fn autosave(&mut self, cx: &mut Cx) {
        self.validate();
        let (proxy, m3u_size, timeout) = (self.proxy_value(), self.m3u_value(), self.timeout_value());
        let s = &mut cx.session.settings;
        let before = s.clone();
        let text = |input: &Input| input.value().trim().to_string();
        s.player_command = text(&self.player_command);
        s.player_args = text(&self.player_args);
        s.mal_client_id = text(&self.client_id);
        let selects =
            [(&self.language, &mut s.language), (&self.source, &mut s.extractor_name), (&self.player, &mut s.player)];
        for (select, setting) in selects {
            if let Some(value) = select.value()
                // a custom player needs its command
                && (value != "custom" || !s.player_command.is_empty())
            {
                setting.clone_from(value);
            }
        }
        if let Some(quality) = self.quality.value() {
            s.quality = *quality;
        }
        s.m3u_size = m3u_size.unwrap_or(s.m3u_size);
        s.timeout = timeout.unwrap_or(s.timeout);
        if let Ok(proxy) = proxy {
            s.proxy = proxy;
        }
        if *s != before {
            self.save(cx);
        }
    }

    fn save(&mut self, cx: &mut Cx) {
        if let Err(e) = cx.session.settings.save()
            && !std::mem::replace(&mut self.save_failed, true)
        {
            cx.warn(tr!("Settings applied but not saved: {error}", error = e));
        }
    }

    fn flag(cx: &mut Cx, field: Field) -> Option<&mut bool> {
        let s = &mut cx.session.settings;
        Some(match field {
            Field::Posters => &mut s.posters,
            Field::SubtitlesFirst => &mut s.subtitles_first,
            Field::ShowLeaked => &mut s.show_leaked,
            Field::StreamProxy => &mut s.stream_proxy,
            Field::MalAuto => &mut s.mal_auto_update,
            _ => return None,
        })
    }

    fn close(&mut self, cx: &mut Cx) {
        self.autosave(cx);
        let (proxy, timeout) = (cx.session.settings.proxy.clone(), cx.session.settings.timeout);
        let mut changes = Changes::default();
        if (&proxy, timeout) != (&self.before.proxy, self.before.timeout) {
            if let Err(e) = cx.session.set_network(proxy, timeout) {
                // The session keeps its proxy and timeout: back to them in the settings, the file and the fields.
                // The dialog stays open with the error; with the refused values in the fields every Esc would fail
                (cx.session.settings.proxy, cx.session.settings.timeout) =
                    (self.before.proxy.clone(), self.before.timeout);
                self.save(cx);
                self.proxy.set(self.before.proxy.clone().unwrap_or_default());
                self.timeout.set(self.before.timeout.to_string());
                self.validate();
                self.set_focus(Field::Proxy);
                cx.error(tr!("Network settings not applied: {error}", error = e));
                return;
            }
            // a poster blocked for the old connection (a geo 403, a dead route) may load through the new one
            cx.posters.forget_failures();
            changes.sites = true;
        }
        let s = cx.session.settings.clone();
        if s.extractor_name != self.before.extractor_name {
            cx.session.set_extractor(&s.extractor_name);
            changes.sites = true;
        }
        let client = cx.session.mal();
        if client.logged_in() && s.mal_client_id != client.client_id() {
            // tokens belong to the old API client
            client.logout();
        }
        client.set_client_id(&s.mal_client_id);
        changes.mal = client.logged_in() != self.was_logged_in;
        changes.language = s.language != self.before.language;
        let invalid = self.m3u_size.invalid || self.timeout.invalid || self.proxy.invalid;
        if invalid || (self.is_custom() && s.player_command.is_empty()) {
            cx.warn(t("Fields with errors were not saved"));
        }
        cx.answer(&mut self.done, Some(changes));
    }

    fn press_login(&mut self, cx: &mut Cx) {
        let client = cx.session.mal();
        if client.logged_in() {
            client.logout();
            return;
        }
        let client_id = self.client_id.value().trim();
        if client_id.is_empty() {
            self.set_focus(Field::ClientId);
            cx.error(t("Enter the Client ID first"));
            return;
        }
        client.set_client_id(client_id);
        let done = cx.callback(|_: &mut Self, cx, name: Option<String>| {
            if let Some(name) = name {
                cx.notify(tr!("Logged in as {name}", name = name));
            }
        });
        let login = LoginDialog::new(cx, done);
        cx.open(login);
    }

    // --- focus ---------------------------------------------------------------

    fn set_focus(&mut self, field: Field) {
        self.focus = field;
        self.follow = true;
    }

    fn step(&mut self, forward: bool) {
        let shown = |field: &Field| *field != Field::PlayerCommand || self.is_custom();
        let index = FIELDS.iter().position(|f| *f == self.focus).unwrap_or(0);
        let next = if forward {
            FIELDS[index + 1..].iter().chain(&FIELDS).find(|f| shown(f))
        } else {
            FIELDS[..index].iter().rev().chain(FIELDS.iter().rev()).find(|f| shown(f))
        };
        if let Some(next) = next {
            self.set_focus(*next);
        }
    }

    fn input(&mut self) -> Option<&mut Input> {
        Some(match self.focus {
            Field::PlayerCommand => &mut self.player_command,
            Field::PlayerArgs => &mut self.player_args,
            Field::M3uSize => &mut self.m3u_size,
            Field::Proxy => &mut self.proxy,
            Field::Timeout => &mut self.timeout,
            Field::ClientId => &mut self.client_id,
            _ => return None,
        })
    }

    /// The select with the focus handles the event, None: another field has the focus.
    fn select(&mut self, act: impl Fn(&mut dyn AnySelect) -> SelectEvent) -> Option<SelectEvent> {
        Some(act(match self.focus {
            Field::Language => &mut self.language,
            Field::Source => &mut self.source,
            Field::Quality => &mut self.quality,
            Field::Player => &mut self.player,
            _ => return None,
        }))
    }

    // --- drawing -------------------------------------------------------------

    /// Draw the whole form from the top of the area, returns its height.
    fn draw_form(&mut self, cx: &Cx, canvas: &mut Canvas, area: Rect) -> u16 {
        let s = &cx.session.settings;
        let mut rest = area;
        self.places.clear();
        canvas.text(take(&mut rest, 2), t("Settings"), BOLD);
        for field in FIELDS {
            if field == Field::PlayerCommand && !self.is_custom() {
                continue;
            }
            let focused = field == self.focus;
            if field == Field::ClientId {
                take(&mut rest, 1);
                canvas.text(take(&mut rest, 1), "MyAnimeList", BOLD);
                hint(canvas, &mut rest, &client_id_help());
            }
            let label = match field {
                Field::Language => t("Language"),
                Field::Source => t("Source"),
                Field::Quality => t("Quality (or the closest available)"),
                Field::Player => t("Player"),
                Field::PlayerCommand => t("Player command"),
                Field::PlayerArgs => t("Extra player arguments"),
                Field::M3uSize => t("Episodes per player playlist"),
                Field::Proxy => t("Proxy for sites"),
                Field::Timeout => t("HTTP timeout, seconds"),
                Field::ClientId => "Client ID",
                _ => "",
            };
            if !label.is_empty() {
                canvas.text(take(&mut rest, 1), label, DIM);
            }
            let flag = match field {
                Field::Posters => Some((s.posters, t("Show posters on the title page"))),
                Field::SubtitlesFirst => Some((s.subtitles_first, t("Subtitles first in the dub list"))),
                Field::ShowLeaked => Some((s.show_leaked, t("Show leaked episodes (12 when only 1-6 are out)"))),
                Field::StreamProxy => Some((s.stream_proxy, t("Local video proxy (reconnects on connection drops)"))),
                Field::MalAuto => Some((s.mal_auto_update, t("Count watched episodes and update the status"))),
                _ => None,
            };
            if let Some((on, label)) = flag {
                let row = take(&mut rest, 1);
                checkbox(canvas, row, on, label, focused);
                self.places.push((field, row));
                if field == Field::Posters && !posters::has_graphics(&cx.picker) {
                    hint(
                        canvas,
                        &mut rest,
                        t("The terminal draws no images: posters are made of colored blocks. \
                           Windows Terminal 1.22+, WezTerm or kitty show real ones"),
                    );
                }
                continue;
            }
            let row = if matches!(field, Field::Login | Field::Close) {
                take(&mut rest, 1);
                take(&mut rest, 1)
            } else {
                take(&mut rest, 3)
            };
            self.places.push((field, row));
            match field {
                Field::Language => self.language.draw(canvas, row, focused),
                Field::Source => self.source.draw(canvas, row, focused),
                Field::Quality => self.quality.draw(canvas, row, focused),
                Field::Player => self.player.draw(canvas, row, focused),
                Field::PlayerCommand => self.player_command.draw(canvas, row, focused),
                Field::PlayerArgs => self.player_args.draw(canvas, row, focused),
                Field::M3uSize => self.m3u_size.draw(canvas, row, focused),
                Field::Proxy => {
                    self.proxy.draw(canvas, row, focused);
                    if !self.proxy_error.is_empty() {
                        hint(canvas, &mut rest, &self.proxy_error);
                    }
                }
                Field::Timeout => self.timeout.draw(canvas, row, focused),
                Field::ClientId => self.client_id.draw(canvas, row, focused),
                Field::Login => {
                    let client = cx.session.mal();
                    let logged_in = client.logged_in();
                    self.login.label = t(if logged_in { "Log out" } else { "Log in" }).into();
                    let account = if logged_in {
                        let name = client.username();
                        tr!("Logged in as {name}", name = if name.is_empty() { "?" } else { &name })
                    } else {
                        t("Not logged in").into()
                    };
                    canvas.text(row, &account, PLAIN);
                    self.login.draw(canvas, row.right().saturating_sub(self.login.width()), row, focused);
                }
                _ => self.close.draw(canvas, row.right().saturating_sub(self.close.width()), row, focused),
            }
        }
        rest.y - area.y
    }
}

/// Selects of different values.
trait AnySelect {
    fn key(&mut self, key: Key) -> SelectEvent;
    fn mouse(&mut self, mouse: Mouse) -> SelectEvent;
    fn is_open(&self) -> bool;
    fn draw_list(&mut self, canvas: &mut Canvas, screen: Rect, moved: (i32, i32));
}

impl<T: PartialEq + Clone> AnySelect for Select<T> {
    fn key(&mut self, key: Key) -> SelectEvent {
        Select::key(self, key)
    }

    fn mouse(&mut self, mouse: Mouse) -> SelectEvent {
        Select::mouse(self, mouse)
    }

    fn is_open(&self) -> bool {
        Select::is_open(self)
    }

    /// `moved`: from the form to the screen.
    fn draw_list(&mut self, canvas: &mut Canvas, screen: Rect, (x, y): (i32, i32)) {
        let form = self.area;
        let to_screen = |value: u16, by: i32| u16::try_from(i32::from(value) + by).unwrap_or(0);
        self.area = Rect { x: to_screen(form.x, x), y: to_screen(form.y, y), ..form };
        Select::draw_list(self, canvas, screen);
    }
}

fn hint(canvas: &mut Canvas, rest: &mut Rect, text: &str) {
    let label = Label::new(text, DIM);
    let height = wrap(&label, rest.width.into()).len() as u16;
    canvas.paragraph(take(rest, height), &label);
}

fn checkbox(canvas: &mut Canvas, row: Rect, on: bool, label: &str, focused: bool) {
    let mark = if on { "[✓]" } else { "[ ]" };
    let mark_style = if on { BOLD.fg(role::SUCCESS) } else { DIM };
    canvas.text(row, mark, mark_style);
    let text = Rect { x: row.x + 4, width: row.width.saturating_sub(4), ..row };
    let width = canvas.text(text, label, PLAIN);
    if focused {
        let style = Style::new().fg(role::CURSOR).bg(role::PRIMARY);
        canvas.buf.set_style(Rect { width: width + 5, ..row }.intersection(row), style);
    }
}

impl Screen for SettingsDialog {
    fn draw(&mut self, cx: &Cx, canvas: &mut Canvas, area: Rect) {
        // the form is higher than most terminals: it is drawn apart, the visible part is copied
        let width = WIDTH.min(area.width).saturating_sub(6);
        let place = Rect::new(0, 0, width, 100);
        let mut form = Buffer::empty(place);
        form.set_style(place, Style::new().bg(role::SURFACE));
        let mut inside = Canvas { buf: &mut form, frame: canvas.frame, animated: false, images: false, image: None };
        let height = self.draw_form(cx, &mut inside, place);
        let view = dialog(canvas, area, WIDTH, height);
        self.view = view;
        if std::mem::take(&mut self.follow)
            && let Some((_, field)) = self.places.iter().find(|(f, _)| *f == self.focus)
        {
            // with the label above the field and a hint below it
            let (top, bottom) = (field.y.saturating_sub(2), (field.bottom() + 1).min(height));
            self.scroll = self.scroll.min(top).max(bottom.saturating_sub(view.height));
        }
        self.scroll = self.scroll.min(height.saturating_sub(view.height));
        for position in view.positions() {
            let source = Position::new(position.x - view.x, position.y - view.y + self.scroll);
            if source.x < place.width && source.y < place.height {
                canvas.buf[position] = form[source].clone();
            }
        }
        if height > view.height && view.height > 0 {
            let more = |shown: bool, symbol: &'static str| if shown { symbol } else { " " };
            let edge = Rect { x: view.right(), width: 1, height: 1, ..view };
            canvas.text(edge, more(self.scroll > 0, "↑"), DIM);
            let bottom = Rect { y: view.bottom() - 1, ..edge };
            canvas.text(bottom, more(self.scroll + view.height < height, "↓"), DIM);
        }
        let moved = (i32::from(view.x), i32::from(view.y) - i32::from(self.scroll));
        for select in [&mut self.language as &mut dyn AnySelect, &mut self.source, &mut self.quality, &mut self.player]
        {
            if select.is_open() {
                select.draw_list(canvas, area, moved);
            }
        }
    }

    fn key(&mut self, cx: &mut Cx, key: Key) -> bool {
        match self.select(|select| select.key(key)) {
            Some(SelectEvent::Changed) => {
                self.autosave(cx);
                return true;
            }
            Some(SelectEvent::Handled) => return true,
            _ => {}
        }
        let code = key.command();
        if code == KeyCode::Esc {
            self.close(cx);
            return true;
        }
        match self.input().map(|input| input.key(key)) {
            Some(InputEvent::Changed) => self.autosave(cx),
            Some(InputEvent::Submitted) => self.step(true),
            Some(InputEvent::Handled) => {}
            _ => {
                let press = matches!(code, KeyCode::Enter | KeyCode::Char(' '));
                let is_button = matches!(self.focus, Field::Login | Field::Close);
                match code {
                    KeyCode::Down | KeyCode::Tab => self.step(true),
                    KeyCode::Up | KeyCode::BackTab => self.step(false),
                    KeyCode::Right if is_button => self.step(true),
                    KeyCode::Left if is_button => self.step(false),
                    KeyCode::F(2) => self.close(cx),
                    _ if press => self.press(cx),
                    _ => {}
                }
            }
        }
        true
    }

    fn mouse(&mut self, cx: &mut Cx, mouse: Mouse) {
        if self
            .select(|select| if select.is_open() { select.mouse(mouse) } else { SelectEvent::Ignored })
            .is_some_and(|event| event != SelectEvent::Ignored)
        {
            self.autosave(cx);
            return;
        }
        match mouse.kind {
            MouseKind::ScrollUp => self.scroll = self.scroll.saturating_sub(3),
            // limited when drawn
            MouseKind::ScrollDown => self.scroll += 3,
            MouseKind::Click if self.view.contains(mouse.at) => {
                let at = Position::new(mouse.at.x - self.view.x, mouse.at.y - self.view.y + self.scroll);
                let Some((field, _)) = self.places.iter().find(|(_, place)| place.contains(at)).copied() else {
                    return;
                };
                self.focus = field;
                if let Some(input) = self.input() {
                    input.mouse(Mouse { at, ..mouse });
                    return;
                }
                let on_button = match field {
                    Field::Login => self.login.area.contains(at),
                    Field::Close => self.close.area.contains(at),
                    _ => true,
                };
                if on_button && self.select(|select| select.key(Key::new(KeyCode::Enter))).is_none() {
                    self.press(cx);
                }
            }
            MouseKind::Click => {}
        }
    }

    fn paste(&mut self, cx: &mut Cx, text: &str) {
        if self.input().is_some_and(|input| input.insert(text) == InputEvent::Changed) {
            self.autosave(cx);
        }
    }
}

impl SettingsDialog {
    /// Enter, Space or a click on a checkbox or a button.
    fn press(&mut self, cx: &mut Cx) {
        match self.focus {
            Field::Login => self.press_login(cx),
            Field::Close => self.close(cx),
            field => {
                if let Some(flag) = Self::flag(cx, field) {
                    *flag = !*flag;
                    self.save(cx);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::Start;
    use crate::tui::app::tests::TestApp;

    #[tokio::test]
    async fn fields_are_saved_as_they_change() {
        let mut test = TestApp::new(Start::default());
        test.press("f2");
        assert!(test.screen().contains("colored blocks"));
        // posters off, then the quality
        test.press("down space down down down down enter down enter");
        let saved = Settings::load(true);
        assert!(!saved.posters && saved.quality == 720, "{saved:?}");
        // the player is custom without a command: it is not saved, the rest is
        test.press("down down down down down down");
        test.type_text("socks4://a:1");
        assert!(test.screen().contains("format: scheme://"));
        assert_eq!(Settings::load(true).proxy, None);
        test.press("esc");
        assert!(test.screen().contains("Fields with errors were not saved"));
    }

    #[tokio::test]
    async fn network_and_language_are_applied_on_closing() {
        let mut test = TestApp::new(Start::default());
        test.press("f2 enter down enter backtab backtab backtab backtab backtab backtab");
        test.type_text("http://127.0.0.1:9");
        assert_eq!(test.app.cx.session.proxy(), None);
        test.press("esc");
        assert!(test.app.cx.session.proxy().is_some());
        assert!(test.screen().contains("Пошук"), "{}", test.screen());
    }

    #[tokio::test]
    async fn login_needs_a_client_id() {
        let mut test = TestApp::new(Start::default());
        test.press("f2 backtab backtab");
        assert!(test.screen().contains("Not logged in"));
        test.press("enter");
        assert!(test.screen().contains("Enter the Client ID first"));
    }
}
