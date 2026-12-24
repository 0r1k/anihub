//! Small dialogs: a question, the color theme.

use crossterm::event::KeyCode;
use ratatui::layout::Rect;

use crate::tui::app::{Callback, Cx, Screen};
use crate::tui::i18n::t;
use crate::tui::label::{BOLD, DIM, Label, PLAIN};
use crate::tui::theme::THEMES;
use crate::tui::widgets::{Button, Canvas, ItemList, Key, ListEvent, Mouse, dialog, draw_buttons, take, wrap};

/// The width of the dialogs.
pub const WIDTH: u16 = 72;

/// The width of the text in a dialog.
pub fn text_width(area: Rect, width: u16) -> usize {
    usize::from(width.min(area.width).saturating_sub(6))
}

pub struct ConfirmDialog {
    message: String,
    buttons: [Button; 2],
    /// The button with the focus.
    focus: usize,
    done: Option<Callback<bool>>,
}

impl ConfirmDialog {
    pub fn new(message: String, yes: &str, no: &str, done: Callback<bool>) -> Self {
        let buttons = [Button::new(format!("{yes} (y)")), Button::new(format!("{no} (n)"))];
        Self { message, buttons, focus: 0, done: Some(done) }
    }
}

impl Screen for ConfirmDialog {
    fn draw(&mut self, _cx: &Cx, canvas: &mut Canvas, area: Rect) {
        let message = Label::new(&self.message, PLAIN);
        let height = wrap(&message, text_width(area, WIDTH)).len() as u16;
        let mut inner = dialog(canvas, area, WIDTH, height + 2);
        let buttons = Rect { y: inner.bottom().saturating_sub(1), height: inner.height.min(1), ..inner };
        canvas.paragraph(take(&mut inner, height), &message);
        draw_buttons(canvas, buttons, &mut self.buttons, Some(self.focus));
    }

    fn key(&mut self, cx: &mut Cx, key: Key) -> bool {
        match key.command() {
            KeyCode::Char('y' | 'Y') => cx.answer(&mut self.done, Some(true)),
            KeyCode::Char('n' | 'N') | KeyCode::Esc => cx.answer(&mut self.done, Some(false)),
            KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => self.focus = 1 - self.focus,
            _ if self.buttons[self.focus].pressed(key) => cx.answer(&mut self.done, Some(self.focus == 0)),
            _ => {}
        }
        true
    }

    fn mouse(&mut self, cx: &mut Cx, mouse: Mouse) {
        if let Some(i) = self.buttons.iter().position(|b| b.clicked(mouse)) {
            cx.answer(&mut self.done, Some(i == 0));
        }
    }
}

/// The themes, shown at once as the cursor moves.
pub struct ThemeDialog {
    themes: ItemList<&'static str>,
    /// Back to it on Esc.
    before: &'static str,
}

impl ThemeDialog {
    pub fn new(cx: &Cx) -> Self {
        let mut themes = ItemList::new("");
        themes.set(THEMES.iter().map(|theme| theme.name).collect(), |name| Label::new(name, PLAIN).into());
        let before = cx.theme_name();
        themes.highlight(themes.items.iter().position(|name| *name == before).unwrap_or(0));
        Self { themes, before }
    }

    fn event(&mut self, cx: &mut Cx, event: ListEvent) {
        if let Some(name) = self.themes.current() {
            cx.set_theme(name);
        }
        if let ListEvent::Chosen(_) = event {
            cx.session.settings.theme = cx.theme_name().into();
            cx.save_settings();
            cx.close();
        }
    }
}

impl Screen for ThemeDialog {
    fn draw(&mut self, _cx: &Cx, canvas: &mut Canvas, area: Rect) {
        let mut inner = dialog(canvas, area, 44, THEMES.len() as u16 + 5);
        canvas.text(take(&mut inner, 1), t("Theme"), BOLD);
        let hint = Rect { y: inner.bottom().saturating_sub(1), height: inner.height.min(1), ..inner };
        inner.height = inner.height.saturating_sub(1);
        self.themes.draw(canvas, inner, true);
        canvas.text(hint, t("Enter to choose, Esc to cancel"), DIM);
    }

    fn key(&mut self, cx: &mut Cx, key: Key) -> bool {
        if key.command() == KeyCode::Esc {
            cx.set_theme(self.before);
            cx.close();
        } else {
            let event = self.themes.key(key);
            self.event(cx, event);
        }
        true
    }

    fn mouse(&mut self, cx: &mut Cx, mouse: Mouse) {
        let event = self.themes.mouse(mouse);
        self.event(cx, event);
    }
}
