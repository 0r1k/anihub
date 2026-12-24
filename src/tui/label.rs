//! Styled texts of the lists.
//!
//! `DIM` is turned into the muted color of the theme when the screen is drawn (see `app::finish_colors`).

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};

/// Several lines with styles.
#[derive(Clone, Debug, Default)]
pub struct Label(pub Text<'static>);

pub const PLAIN: Style = Style::new();
pub const BOLD: Style = Style::new().add_modifier(Modifier::BOLD);
pub const DIM: Style = Style::new().add_modifier(Modifier::DIM);
pub const DIM_ITALIC: Style = Style::new().add_modifier(Modifier::DIM.union(Modifier::ITALIC));
pub const ITALIC: Style = Style::new().add_modifier(Modifier::ITALIC);
const BADGE: Style = Style::new().add_modifier(Modifier::BOLD.union(Modifier::REVERSED));

impl Label {
    pub fn new(text: impl AsRef<str>, style: Style) -> Self {
        Self::default().add(text, style)
    }

    /// Append the text, line breaks start new lines.
    pub fn add(mut self, text: impl AsRef<str>, style: Style) -> Self {
        for (i, part) in text.as_ref().split('\n').enumerate() {
            if i > 0 || self.0.lines.is_empty() {
                self.0.lines.push(Line::default());
            }
            if !part.is_empty() {
                let line = self.0.lines.last_mut().expect("a line is pushed above");
                line.spans.push(Span::styled(part.to_string(), style));
            }
        }
        self
    }

    /// A mark like " NEW " with a space after it.
    pub fn badge(self, text: &str) -> Self {
        self.add(format!(" {text} "), BADGE).add(" ", PLAIN)
    }

    /// The text without styles.
    pub fn plain(&self) -> String {
        let lines: Vec<String> =
            self.0.lines.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect();
        lines.join("\n")
    }
}
