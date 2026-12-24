//! Lists, inputs, selects and buttons. A widget remembers where it was drawn: clicks are found by that.

use std::collections::BTreeSet;

use crossterm::event::KeyCode;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Widget};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::label::{BOLD, DIM, DIM_ITALIC, Label, PLAIN};
use super::theme::role;

pub const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

// --- input events ------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub code: KeyCode,
    pub ctrl: bool,
    pub alt: bool,
}

/// Ukrainian and russian keyboards: the letters on the keys of the latin ones.
const CYRILLIC: &str = "йцукенгшщзфівапролдячсмитьыёэ.";
const LATIN: &str = "qwertyuiopasdfghjklzxcvbnms`'/";

impl Key {
    pub const fn new(code: KeyCode) -> Self {
        Self { code, ctrl: false, alt: false }
    }

    pub const fn ctrl(c: char) -> Self {
        Self { code: KeyCode::Char(c), ctrl: true, alt: false }
    }

    /// The letter on a latin keyboard: commands work without switching the layout.
    fn latin(self) -> KeyCode {
        let KeyCode::Char(c) = self.code else { return self.code };
        let lower = c.to_lowercase().next().unwrap_or(c);
        let Some(i) = CYRILLIC.chars().position(|known| known == lower) else { return self.code };
        let latin = LATIN.chars().nth(i).unwrap_or(c);
        KeyCode::Char(if c == lower { latin } else { latin.to_ascii_uppercase() })
    }

    /// The key of a command without Ctrl or Alt (`Null` with them).
    pub fn command(self) -> KeyCode {
        if self.ctrl || self.alt { KeyCode::Null } else { self.latin() }
    }

    pub fn is_ctrl(self, c: char) -> bool {
        self.ctrl && self.latin() == KeyCode::Char(c)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseKind {
    Click,
    ScrollUp,
    ScrollDown,
}

#[derive(Clone, Copy, Debug)]
pub struct Mouse {
    pub kind: MouseKind,
    pub at: Position,
}

impl Mouse {
    pub fn clicked(self, area: Rect) -> bool {
        self.kind == MouseKind::Click && area.contains(self.at)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Up,
    Left,
    Right,
}

// --- drawing -----------------------------------------------------------------

/// Where the screens draw.
pub struct Canvas<'a> {
    pub buf: &'a mut Buffer,
    /// The number of the animation frame.
    pub frame: usize,
    /// Something moves: draw the next frame soon.
    pub animated: bool,
    /// Posters may be drawn (nothing covers the screen).
    pub images: bool,
    /// The area of the drawn poster.
    pub image: Option<Rect>,
}

impl Canvas<'_> {
    pub fn spinner(&mut self) -> &'static str {
        self.animated = true;
        SPINNER[self.frame % SPINNER.len()]
    }

    /// A line of text cut at the end of the area. Returns the width taken.
    pub fn text(&mut self, area: Rect, text: &str, style: Style) -> u16 {
        if area.is_empty() {
            return 0;
        }
        let text = fit(text, area.width.into());
        let (x, _) = self.buf.set_stringn(area.x, area.y, &text, area.width.into(), style);
        x - area.x
    }

    pub fn line(&mut self, area: Rect, line: &Line) {
        if !area.is_empty() {
            self.buf.set_line(area.x, area.y, line, area.width);
        }
    }

    /// Wrapped text, returns the count of lines drawn.
    pub fn paragraph(&mut self, area: Rect, label: &Label) -> u16 {
        let lines = wrap(label, area.width.into());
        for (row, line) in area.rows().zip(&lines) {
            self.line(row, line);
        }
        (lines.len() as u16).min(area.height)
    }

    /// A rounded box, returns its inside.
    pub fn boxed(&mut self, area: Rect, color: Color, title: &str, subtitle: &str) -> Rect {
        let style = Style::new().fg(color);
        let text = if color == role::ACCENT { style } else { DIM };
        let width = area.width.saturating_sub(4).into();
        let mut block = Block::bordered().border_type(BorderType::Rounded).border_style(style);
        if !title.is_empty() {
            block = block.title_top(Span::styled(format!(" {} ", fit(title, width)), text));
        }
        if !subtitle.is_empty() {
            block = block.title_bottom(Line::styled(format!(" {} ", fit(subtitle, width)), text).right_aligned());
        }
        let inner = block.inner(area);
        block.render(area, self.buf);
        inner
    }
}

/// Cut the text to the width with an ellipsis.
pub fn fit(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.into();
    }
    let mut result = String::new();
    let mut used = 1;
    for c in text.chars() {
        used += c.width().unwrap_or(0);
        if used > width {
            break;
        }
        result.push(c);
    }
    if width > 0 { result + "…" } else { result }
}

/// Lines of the label not wider than `width`, broken at spaces where possible.
pub fn wrap(label: &Label, width: usize) -> Vec<Line<'static>> {
    let mut result = Vec::new();
    if width == 0 {
        return result;
    }
    for line in &label.0.lines {
        let chars: Vec<(char, Style)> =
            line.spans.iter().flat_map(|s| s.content.chars().map(move |c| (c, s.style))).collect();
        let mut start = 0;
        loop {
            let (mut end, mut used, mut space) = (start, 0, None);
            while end < chars.len() {
                let c = chars[end].0;
                used += c.width().unwrap_or(0);
                if used > width {
                    break;
                }
                if c == ' ' {
                    space = Some(end);
                }
                end += 1;
            }
            if end == chars.len() {
                result.push(join(&chars[start..]));
                break;
            }
            let (stop, next) = match space {
                _ if chars[end].0 == ' ' => (end, end + 1),
                Some(space) if space > start => (space, space + 1),
                // a wide character in a one cell column must move on too
                _ => (end.max(start + 1), end.max(start + 1)),
            };
            result.push(join(&chars[start..stop]));
            start = next;
        }
    }
    result
}

fn join(chars: &[(char, Style)]) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (c, style) in chars {
        match spans.last_mut() {
            Some(last) if last.style == *style => last.content.to_mut().push(*c),
            _ => spans.push(Span::styled(c.to_string(), *style)),
        }
    }
    Line::from(spans)
}

/// Draw the background of a dialog in the middle of the area, returns its inside.
pub fn dialog(canvas: &mut Canvas, area: Rect, width: u16, height: u16) -> Rect {
    let (width, height) = (width.min(area.width), (height + 4).min(area.height));
    let x = area.x + (area.width - width) / 2;
    let y = area.y + (area.height - height) / 2;
    let area = Rect { x, y, width, height };
    Clear.render(area, canvas.buf);
    canvas.buf.set_style(area, Style::new().bg(role::SURFACE));
    let inner = canvas.boxed(area, role::ACCENT, "", "");
    Rect {
        x: inner.x + 2,
        y: inner.y + 1,
        width: inner.width.saturating_sub(4),
        height: inner.height.saturating_sub(2),
    }
}

/// `height` rows from the top of the area, the rest stays in it.
pub fn take(area: &mut Rect, height: u16) -> Rect {
    let height = height.min(area.height);
    let top = Rect { height, ..*area };
    area.y += height;
    area.height -= height;
    top
}

/// Split into columns of the same width.
pub fn columns<const N: usize>(area: Rect) -> [Rect; N] {
    let step = |i: usize| area.width as usize * i / N;
    std::array::from_fn(|i| Rect { x: area.x + step(i) as u16, width: (step(i + 1) - step(i)) as u16, ..area })
}

// --- list --------------------------------------------------------------------

/// What a key or a click did to a list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListEvent {
    Ignored,
    Handled,
    /// An arrow left the bounds of the list: the screen decides where to move the focus.
    Edge(Direction),
    Chosen(usize),
}

pub struct Row {
    pub label: Label,
    /// Shown at the right end of the first line.
    pub right: Option<Span<'static>>,
    pub enabled: bool,
}

impl From<Label> for Row {
    fn from(label: Label) -> Self {
        Self { label, right: None, enabled: true }
    }
}

/// A list of labels with the objects behind them.
pub struct ItemList<T> {
    pub items: Vec<T>,
    rows: Vec<Row>,
    /// The wrapped rows for the width.
    lines: Option<(u16, Vec<Vec<Line<'static>>>)>,
    highlighted: usize,
    /// The first line shown.
    scroll: usize,
    /// Scroll to the highlighted row with the next drawing.
    follow: bool,
    pub title: String,
    pub subtitle: String,
    pub empty_text: String,
    pub loading: bool,
    area: Rect,
    inner: Rect,
}

impl<T> ItemList<T> {
    pub fn new(empty_text: impl Into<String>) -> Self {
        Self {
            items: Vec::new(),
            rows: Vec::new(),
            lines: None,
            highlighted: 0,
            scroll: 0,
            follow: true,
            title: String::new(),
            subtitle: String::new(),
            empty_text: empty_text.into(),
            loading: false,
            area: Rect::default(),
            inner: Rect::default(),
        }
    }

    /// Replace the content, the cursor goes to the top.
    pub fn set(&mut self, items: Vec<T>, label: impl Fn(&T) -> Row) {
        self.rows = items.iter().map(label).collect();
        self.items = items;
        self.lines = None;
        (self.highlighted, self.scroll, self.follow) = (0, 0, true);
    }

    pub fn clear(&mut self) {
        self.set(Vec::new(), |_| Label::default().into());
    }

    /// Make the labels again, the cursor stays.
    pub fn relabel(&mut self, label: impl Fn(&T) -> Row) {
        self.rows = self.items.iter().map(label).collect();
        self.lines = None;
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn highlighted(&self) -> usize {
        self.highlighted
    }

    pub fn highlight(&mut self, index: usize) {
        self.highlighted = index.min(self.items.len().saturating_sub(1));
        self.follow = true;
    }

    pub fn current(&self) -> Option<&T> {
        self.items.get(self.highlighted).filter(|_| self.rows[self.highlighted].enabled)
    }

    /// Highlight the next enabled row in the direction, false: there is none.
    fn step(&mut self, forward: bool) -> bool {
        let mut enabled = (0..self.rows.len()).filter(|i| self.rows[*i].enabled);
        let next =
            if forward { enabled.find(|i| *i > self.highlighted) } else { enabled.rfind(|i| *i < self.highlighted) };
        if let Some(next) = next {
            self.highlight(next);
        }
        next.is_some()
    }

    pub fn key(&mut self, key: Key) -> ListEvent {
        let page = usize::from(self.inner.height / 2).max(1);
        match key.command() {
            KeyCode::Left => return ListEvent::Edge(Direction::Left),
            KeyCode::Right => return ListEvent::Edge(Direction::Right),
            KeyCode::Up | KeyCode::Char('k') if self.loading || !self.step(false) => {
                return ListEvent::Edge(Direction::Up);
            }
            KeyCode::Up | KeyCode::Char('k') => {}
            KeyCode::Enter | KeyCode::Down | KeyCode::Char('j') if self.loading => {}
            KeyCode::Down | KeyCode::Char('j') => {
                self.step(true);
            }
            KeyCode::PageUp => (0..page).for_each(|_| _ = self.step(false)),
            KeyCode::PageDown => (0..page).for_each(|_| _ = self.step(true)),
            KeyCode::Home => while self.step(false) {},
            KeyCode::End => while self.step(true) {},
            KeyCode::Enter if self.current().is_some() => return ListEvent::Chosen(self.highlighted),
            KeyCode::Enter => {}
            _ => return ListEvent::Ignored,
        }
        ListEvent::Handled
    }

    /// `Ignored`: the pointer is not over the list.
    pub fn mouse(&mut self, mouse: Mouse) -> ListEvent {
        if !self.area.contains(mouse.at) {
            return ListEvent::Ignored;
        }
        let Some((_, lines)) = self.lines.as_ref().filter(|_| !self.loading) else { return ListEvent::Handled };
        let total: usize = lines.iter().map(Vec::len).sum();
        match mouse.kind {
            MouseKind::ScrollUp => self.scroll = self.scroll.saturating_sub(3),
            MouseKind::ScrollDown => {
                self.scroll = (self.scroll + 3).min(total.saturating_sub(self.inner.height.into()));
            }
            MouseKind::Click if self.inner.contains(mouse.at) => {
                let mut line = self.scroll + usize::from(mouse.at.y - self.inner.y);
                for (i, row) in lines.iter().enumerate() {
                    if line < row.len() {
                        if !self.rows[i].enabled {
                            break;
                        }
                        self.highlight(i);
                        return ListEvent::Chosen(i);
                    }
                    line -= row.len();
                }
            }
            MouseKind::Click => {}
        }
        ListEvent::Handled
    }

    /// The height with the borders for the whole content.
    pub fn full_height(&mut self, width: u16) -> u16 {
        self.layout(width.saturating_sub(4));
        let total: usize = self.lines.iter().flat_map(|(_, lines)| lines).map(Vec::len).sum();
        u16::try_from(total.max(1) + 2).unwrap_or(u16::MAX)
    }

    fn layout(&mut self, width: u16) {
        if self.lines.as_ref().is_some_and(|(known, _)| *known == width) {
            return;
        }
        let lines = self.rows.iter().map(|row| {
            let right = row.right.as_ref().map_or(0, |r| r.width() + 1);
            let mut lines = if right > 0 {
                // one line: the right column has its place
                let text = wrap(&row.label, 10_000);
                text.into_iter().map(|l| cut(&l, usize::from(width).saturating_sub(right))).collect()
            } else {
                wrap(&row.label, width.into())
            };
            if lines.is_empty() {
                lines.push(Line::default());
            }
            lines
        });
        self.lines = Some((width, lines.collect()));
        self.follow = true;
    }

    pub fn draw(&mut self, canvas: &mut Canvas, area: Rect, focused: bool) {
        self.area = area;
        let color = if focused { role::ACCENT } else { role::BORDER };
        let inner = canvas.boxed(area, color, &self.title, &self.subtitle);
        let inner = Rect { x: inner.x + 1, width: inner.width.saturating_sub(2), ..inner };
        self.inner = inner;
        if inner.is_empty() {
            return;
        }
        if self.loading {
            let middle = Rect { x: inner.x + inner.width / 2, y: inner.y + inner.height / 2, width: 1, height: 1 };
            let spinner = canvas.spinner();
            canvas.text(middle, spinner, Style::new().fg(role::ACCENT));
            return;
        }
        if self.items.is_empty() {
            canvas.paragraph(inner, &Label::new(&self.empty_text, DIM_ITALIC));
            return;
        }
        self.layout(inner.width);
        let Some((_, lines)) = &self.lines else { return };
        let height = usize::from(inner.height);
        let total: usize = lines.iter().map(Vec::len).sum();
        if std::mem::take(&mut self.follow) {
            let top: usize = lines[..self.highlighted].iter().map(Vec::len).sum();
            let bottom = top + lines[self.highlighted].len();
            self.scroll = self.scroll.min(top).max(bottom.saturating_sub(height));
        }
        self.scroll = self.scroll.min(total.saturating_sub(height));
        let mut y = 0;
        for (i, (row, text)) in self.rows.iter().zip(lines).enumerate() {
            for (n, line) in text.iter().enumerate() {
                let place = y;
                y += 1;
                if place < self.scroll || place >= self.scroll + height {
                    continue;
                }
                let area = Rect { y: inner.y + (place - self.scroll) as u16, height: 1, ..inner };
                canvas.line(area, line);
                if n == 0
                    && let Some(right) = &row.right
                {
                    let width = right.width() as u16;
                    let x = area.right().saturating_sub(width).max(area.x);
                    canvas.line(Rect { x, width, ..area }, &Line::from(right.clone()));
                }
                if i == self.highlighted && row.enabled {
                    let style = if focused {
                        Style::new().fg(role::CURSOR).bg(role::PRIMARY)
                    } else {
                        Style::new().bg(role::PRIMARY_MUTED)
                    };
                    canvas.buf.set_style(area, style);
                }
            }
        }
        if total > height {
            let size = (height * height / total).max(1);
            let top = self.scroll * (height - size) / (total - height);
            for y in top..top + size {
                let cell = Position::new(area.right() - 1, inner.y + y as u16);
                canvas.buf[cell].set_symbol("┃").set_fg(color);
            }
        }
    }
}

impl<T: Clone> ItemList<T> {
    /// Replace the content, the cursor follows its item (`same` tells it) unless it is on top.
    pub fn update(&mut self, items: Vec<T>, label: impl Fn(&T) -> Row, same: impl Fn(&T, &T) -> bool) {
        let old = self.items.get(self.highlighted).cloned().filter(|_| self.highlighted > 0);
        self.set(items, label);
        if let Some(index) = old.and_then(|old| self.items.iter().position(|item| same(item, &old))) {
            self.highlight(index);
        }
    }
}

/// The line cut to the width with an ellipsis, with its styles.
fn cut(line: &Line<'static>, width: usize) -> Line<'static> {
    if line.width() <= width {
        return line.clone();
    }
    let chars: Vec<(char, Style)> =
        line.spans.iter().flat_map(|s| s.content.chars().map(move |c| (c, s.style))).collect();
    let mut used = 1;
    let end = chars.iter().take_while(|(c, _)| {
        used += c.width().unwrap_or(0);
        used <= width
    });
    let mut line = join(&chars[..end.count()]);
    line.push_span("…");
    line
}

/// Episodes with marks: Space toggles one, Enter chooses the marked ones (or the highlighted one).
///
/// Watched episodes (MyAnimeList) have a dot in the box, but stay unmarked: marks are for playback.
pub struct EpisodeList {
    pub list: ItemList<(usize, String)>,
    pub marked: BTreeSet<usize>,
    pub watched: BTreeSet<usize>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum EpisodeEvent {
    Ignored,
    Handled,
    Marked,
    Edge(Direction),
    Chosen(Vec<usize>),
}

impl EpisodeList {
    pub fn new(empty_text: impl Into<String>) -> Self {
        Self { list: ItemList::new(empty_text), marked: BTreeSet::new(), watched: BTreeSet::new() }
    }

    /// The marks and the watched episodes are the positions in `titles`.
    pub fn set(&mut self, titles: Vec<String>, marked: BTreeSet<usize>, watched: BTreeSet<usize>) {
        (self.marked, self.watched) = (marked, watched);
        self.list.set(titles.into_iter().enumerate().collect(), |_| Label::default().into());
        self.refresh();
    }

    pub fn refresh(&mut self) {
        let (marked, watched) = (&self.marked, &self.watched);
        self.list.relabel(|(i, title)| {
            let (mark, style) = if marked.contains(i) {
                ("✓", BOLD.fg(role::SUCCESS))
            } else if watched.contains(i) {
                ("•", BOLD.fg(role::TEXT_ACCENT))
            } else {
                (" ", PLAIN)
            };
            let title_style = if watched.contains(i) { DIM } else { PLAIN };
            Label::new("[", DIM).add(mark, style).add("] ", DIM).add(title, title_style).into()
        });
    }

    pub fn mark_all(&mut self) {
        self.marked = (0..self.list.items.len()).collect();
        self.refresh();
    }

    pub fn mark(&mut self, episodes: impl IntoIterator<Item = usize>) {
        self.marked = episodes.into_iter().collect();
        self.refresh();
    }

    pub fn choose(&self) -> EpisodeEvent {
        let mut chosen: Vec<usize> = self.marked.iter().copied().collect();
        if chosen.is_empty() && !self.list.is_empty() {
            chosen.push(self.list.highlighted());
        }
        if chosen.is_empty() { EpisodeEvent::Handled } else { EpisodeEvent::Chosen(chosen) }
    }

    pub fn key(&mut self, key: Key) -> EpisodeEvent {
        if key.command() == KeyCode::Char(' ') {
            let current = self.list.highlighted();
            if !self.list.is_empty() && !self.marked.remove(&current) {
                self.marked.insert(current);
            }
            self.refresh();
            return EpisodeEvent::Marked;
        }
        match self.list.key(key) {
            ListEvent::Chosen(_) => self.choose(),
            event => event.into(),
        }
    }

    /// A click opens the episode, marks are toggled by Space (or a click on the box).
    pub fn mouse(&mut self, mouse: Mouse) -> EpisodeEvent {
        let on_box = mouse.at.x < self.list.inner.x + 3;
        match self.list.mouse(mouse) {
            ListEvent::Chosen(_) if on_box => self.key(Key::new(KeyCode::Char(' '))),
            ListEvent::Chosen(i) => EpisodeEvent::Chosen(vec![i]),
            event => event.into(),
        }
    }
}

impl From<ListEvent> for EpisodeEvent {
    fn from(event: ListEvent) -> Self {
        match event {
            ListEvent::Ignored => Self::Ignored,
            ListEvent::Handled => Self::Handled,
            ListEvent::Edge(direction) => Self::Edge(direction),
            ListEvent::Chosen(i) => Self::Chosen(vec![i]),
        }
    }
}

// --- input -------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputEvent {
    Ignored,
    Handled,
    Changed,
    Submitted,
}

/// A line of text in a box of 3 rows.
#[derive(Default)]
pub struct Input {
    value: String,
    /// In characters.
    cursor: usize,
    pub placeholder: String,
    /// The value is refused: the border is red.
    pub invalid: bool,
    /// The first character shown.
    scroll: usize,
    pub area: Rect,
}

impl Input {
    pub fn new(value: impl Into<String>, placeholder: impl Into<String>) -> Self {
        let mut input = Self { placeholder: placeholder.into(), ..Self::default() };
        input.set(value);
        input
    }

    pub fn value(&self) -> &str {
        &self.value
    }

    pub fn set(&mut self, value: impl Into<String>) {
        self.value = value.into();
        self.cursor = self.value.chars().count();
        self.scroll = 0;
    }

    fn byte(&self, position: usize) -> usize {
        self.value.char_indices().nth(position).map_or(self.value.len(), |(i, _)| i)
    }

    /// Insert at the cursor: typed or pasted, line breaks are dropped.
    pub fn insert(&mut self, text: &str) -> InputEvent {
        let text: String = text.chars().filter(|c| !c.is_control()).collect();
        let at = self.byte(self.cursor);
        self.value.insert_str(at, &text);
        self.cursor += text.chars().count();
        InputEvent::Changed
    }

    fn remove(&mut self, from: usize, to: usize) -> InputEvent {
        if from >= to {
            return InputEvent::Handled;
        }
        let range = self.byte(from)..self.byte(to);
        self.value.replace_range(range, "");
        self.cursor = from;
        InputEvent::Changed
    }

    /// The start of the word before the cursor.
    fn word_start(&self) -> usize {
        let chars: Vec<char> = self.value.chars().take(self.cursor).collect();
        let end = chars.iter().rposition(|c| c.is_alphanumeric()).map_or(0, |i| i + 1);
        chars[..end].iter().rposition(|c| !c.is_alphanumeric()).map_or(0, |i| i + 1)
    }

    fn word_end(&self) -> usize {
        let chars: Vec<char> = self.value.chars().collect();
        let skip = |from: usize, word: bool| {
            chars[from..].iter().position(|c| c.is_alphanumeric() != word).map_or(chars.len(), |i| from + i)
        };
        skip(skip(self.cursor, false), true)
    }

    pub fn key(&mut self, key: Key) -> InputEvent {
        let count = self.value.chars().count();
        let word = key.ctrl || key.alt;
        match key.code {
            KeyCode::Enter => return InputEvent::Submitted,
            KeyCode::Left if word => self.cursor = self.word_start(),
            KeyCode::Right if word => self.cursor = self.word_end(),
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(count),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = count,
            KeyCode::Backspace if word => return self.remove(self.word_start(), self.cursor),
            KeyCode::Backspace => return self.remove(self.cursor.saturating_sub(1), self.cursor),
            KeyCode::Delete => return self.remove(self.cursor, (self.cursor + 1).min(count)),
            KeyCode::Char(_) if key.is_ctrl('a') => self.cursor = 0,
            KeyCode::Char(_) if key.is_ctrl('e') => self.cursor = count,
            KeyCode::Char(_) if key.is_ctrl('w') => return self.remove(self.word_start(), self.cursor),
            KeyCode::Char(_) if key.is_ctrl('u') => return self.remove(0, self.cursor),
            KeyCode::Char(_) if key.is_ctrl('k') => return self.remove(self.cursor, count),
            KeyCode::Char(c) if !word => return self.insert(c.encode_utf8(&mut [0; 4])),
            _ => return InputEvent::Ignored,
        }
        InputEvent::Handled
    }

    /// A click puts the cursor, true: the input is clicked.
    pub fn mouse(&mut self, mouse: Mouse) -> bool {
        if !mouse.clicked(self.area) {
            return false;
        }
        let mut x = self.area.x + 2;
        let shown = self.value.chars().skip(self.scroll);
        let before = shown.take_while(|c| {
            x += c.width().unwrap_or(0) as u16;
            x <= mouse.at.x
        });
        self.cursor = self.scroll + before.count();
        true
    }

    pub fn draw(&mut self, canvas: &mut Canvas, area: Rect, focused: bool) {
        self.area = area;
        let color = match (self.invalid, focused) {
            (true, _) => role::ERROR,
            (_, true) => role::ACCENT,
            _ => role::BORDER,
        };
        let inner = canvas.boxed(area, color, "", "");
        let inner = Rect { x: inner.x + 1, width: inner.width.saturating_sub(2), ..inner };
        if inner.is_empty() {
            return;
        }
        let chars: Vec<char> = self.value.chars().collect();
        // the cursor is always visible
        self.scroll = self.scroll.min(self.cursor);
        let width = |from: usize| chars[from..self.cursor].iter().map(|c| c.width().unwrap_or(0)).sum::<usize>();
        while width(self.scroll) >= inner.width.into() {
            self.scroll += 1;
        }
        let cursor = width(self.scroll) as u16;
        if chars.is_empty() {
            canvas.text(inner, &self.placeholder, DIM);
        } else {
            let shown: String = chars[self.scroll..].iter().collect();
            canvas.buf.set_stringn(inner.x, inner.y, shown, inner.width.into(), PLAIN);
        }
        if focused {
            canvas.buf[(inner.x + cursor, inner.y)].modifier.insert(Modifier::REVERSED);
        }
    }
}

// --- select ------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectEvent {
    Ignored,
    Handled,
    Changed,
}

/// One of the options, a box of 3 rows. Enter or Space open the list over the screen.
pub struct Select<T> {
    options: Vec<(String, T)>,
    selected: Option<usize>,
    /// Shown when nothing is selected.
    pub prompt: String,
    /// The highlighted option of the open list.
    open: Option<usize>,
    pub area: Rect,
    list: Rect,
    scroll: usize,
}

impl<T: PartialEq + Clone> Select<T> {
    pub fn new(options: Vec<(String, T)>, value: &T) -> Self {
        let (area, list) = Default::default();
        let mut select = Self { options, selected: None, prompt: String::new(), open: None, area, list, scroll: 0 };
        select.set(Some(value));
        select
    }

    pub fn set(&mut self, value: Option<&T>) {
        self.selected = value.and_then(|value| self.options.iter().position(|(_, v)| v == value));
    }

    pub fn value(&self) -> Option<&T> {
        self.selected.map(|i| &self.options[i].1)
    }

    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    pub fn show(&mut self) {
        self.open = Some(self.selected.unwrap_or(0));
    }

    fn choose(&mut self, index: usize) -> SelectEvent {
        self.open = None;
        let changed = self.selected != Some(index);
        self.selected = Some(index);
        if changed { SelectEvent::Changed } else { SelectEvent::Handled }
    }

    pub fn key(&mut self, key: Key) -> SelectEvent {
        let code = key.command();
        let Some(highlighted) = self.open else {
            return match code {
                KeyCode::Enter | KeyCode::Char(' ') => {
                    self.show();
                    SelectEvent::Handled
                }
                _ => SelectEvent::Ignored,
            };
        };
        let last = self.options.len() - 1;
        match code {
            KeyCode::Up | KeyCode::Char('k') => self.open = Some(highlighted.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => self.open = Some((highlighted + 1).min(last)),
            KeyCode::Home | KeyCode::PageUp => self.open = Some(0),
            KeyCode::End | KeyCode::PageDown => self.open = Some(last),
            KeyCode::Enter | KeyCode::Char(' ') => return self.choose(highlighted),
            KeyCode::Esc | KeyCode::Tab | KeyCode::BackTab => self.open = None,
            _ => {}
        }
        // the open list takes every key
        SelectEvent::Handled
    }

    /// `Ignored`: neither the open list nor the box is clicked.
    pub fn mouse(&mut self, mouse: Mouse) -> SelectEvent {
        if let Some(highlighted) = self.open {
            let inside = self.list.contains(mouse.at);
            match mouse.kind {
                MouseKind::Click if inside => {
                    let index = self.scroll + usize::from(mouse.at.y.saturating_sub(self.list.y + 1));
                    let on_option = mouse.at.y > self.list.y && mouse.at.y + 1 < self.list.bottom();
                    if on_option && index < self.options.len() {
                        return self.choose(index);
                    }
                }
                MouseKind::Click => self.open = None,
                MouseKind::ScrollUp => self.open = Some(highlighted.saturating_sub(1)),
                MouseKind::ScrollDown => self.open = Some((highlighted + 1).min(self.options.len() - 1)),
            }
            return SelectEvent::Handled;
        }
        if mouse.clicked(self.area) {
            self.show();
            return SelectEvent::Handled;
        }
        SelectEvent::Ignored
    }

    pub fn draw(&mut self, canvas: &mut Canvas, area: Rect, focused: bool) {
        self.area = area;
        let color = if focused { role::ACCENT } else { role::BORDER };
        let inner = canvas.boxed(area, color, "", "");
        if inner.width < 4 || inner.height == 0 {
            return;
        }
        let text = Rect { x: inner.x + 1, width: inner.width - 4, ..inner };
        match self.selected {
            Some(i) => canvas.text(text, &self.options[i].0, PLAIN),
            None => canvas.text(text, &self.prompt, DIM),
        };
        canvas.text(Rect { x: inner.right() - 2, width: 1, ..inner }, "▼", DIM);
    }

    /// The open list: drawn after the rest of the screen, over it.
    pub fn draw_list(&mut self, canvas: &mut Canvas, screen: Rect) {
        let Some(highlighted) = self.open else { return };
        let wanted = self.options.len() as u16 + 2;
        let (below, above) = (screen.bottom().saturating_sub(self.area.bottom()), self.area.y.saturating_sub(screen.y));
        let height = wanted.min(below.max(above));
        let y = if wanted <= below || below >= above { self.area.bottom() } else { self.area.y - height };
        self.list = Rect { y, height, ..self.area }.intersection(screen);
        if self.list.height < 3 {
            return;
        }
        Clear.render(self.list, canvas.buf);
        canvas.buf.set_style(self.list, Style::new().bg(role::SURFACE));
        let inner = canvas.boxed(self.list, role::ACCENT, "", "");
        let rows = usize::from(inner.height);
        self.scroll = self.scroll.min(highlighted).max((highlighted + 1).saturating_sub(rows));
        for (row, (i, (label, _))) in inner.rows().zip(self.options.iter().enumerate().skip(self.scroll)) {
            canvas.text(Rect { x: row.x + 1, width: row.width.saturating_sub(2), ..row }, label, PLAIN);
            if i == highlighted {
                canvas.buf.set_style(row, Style::new().fg(role::CURSOR).bg(role::PRIMARY));
            }
        }
    }
}

// --- small ones --------------------------------------------------------------

/// " Label " on a colored background, one row.
#[derive(Default)]
pub struct Button {
    pub label: String,
    pub disabled: bool,
    pub area: Rect,
}

impl Button {
    pub fn new(label: impl Into<String>) -> Self {
        Self { label: label.into(), ..Self::default() }
    }

    pub fn width(&self) -> u16 {
        self.label.width() as u16 + 4
    }

    /// Forget the place: a button not drawn cannot be clicked.
    pub fn hide(&mut self) {
        self.area = Rect::default();
    }

    pub fn draw(&mut self, canvas: &mut Canvas, x: u16, area: Rect, focused: bool) {
        let width = self.width().min(area.right().saturating_sub(x));
        self.area = Rect { x, width, height: area.height.min(1), ..area };
        let style = match (self.disabled, focused) {
            (true, _) => DIM.bg(role::PANEL),
            (_, true) => BOLD.fg(role::CURSOR).bg(role::PRIMARY),
            _ => Style::new().bg(role::PANEL),
        };
        canvas.buf.set_style(self.area, style);
        let text = Rect { x: x + 2, width: width.saturating_sub(2), ..self.area };
        canvas.text(text, &self.label, style);
    }

    pub fn clicked(&self, mouse: Mouse) -> bool {
        !self.disabled && mouse.clicked(self.area)
    }

    /// Enter and Space press the button with the focus.
    pub fn pressed(&self, key: Key) -> bool {
        !self.disabled && matches!(key.command(), KeyCode::Enter | KeyCode::Char(' '))
    }
}

/// Buttons in a row at the right end of the area.
pub fn draw_buttons(canvas: &mut Canvas, area: Rect, buttons: &mut [Button], focused: Option<usize>) {
    let total: u16 = buttons.iter().map(|b| b.width() + 1).sum();
    let mut x = area.right().saturating_sub(total.saturating_sub(1)).max(area.x);
    for (i, button) in buttons.iter_mut().enumerate() {
        button.draw(canvas, x, area, focused == Some(i));
        x += button.width() + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canvas(width: u16, height: u16, draw: impl FnOnce(&mut Canvas, Rect)) -> Vec<String> {
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        let area = buf.area;
        draw(&mut Canvas { buf: &mut buf, frame: 0, animated: false, images: true, image: None }, area);
        area.rows().map(|row| row.columns().map(|c| buf[(c.x, c.y)].symbol()).collect::<String>()).collect()
    }

    fn key(code: KeyCode) -> Key {
        Key::new(code)
    }

    fn lines(text: &str, width: usize) -> Vec<String> {
        wrap(&Label::new(text, PLAIN), width).iter().map(ToString::to_string).collect()
    }

    #[test]
    fn wrapping() {
        assert_eq!(lines("one two three", 7), ["one two", "three"]);
        assert_eq!(lines("abcdefgh ij", 3), ["abc", "def", "gh", "ij"]);
        assert_eq!(lines("a\n\nb", 5), ["a", "", "b"]);
        assert_eq!(lines("日本", 1).concat(), "日本");
        assert_eq!((fit("hello", 5), fit("hello", 4), fit("日本語", 4)), ("hello".into(), "hel…".into(), "日…".into()));
    }

    #[test]
    fn commands_work_on_a_cyrillic_keyboard() {
        assert_eq!(key(KeyCode::Char('щ')).command(), KeyCode::Char('o'));
        assert_eq!(key(KeyCode::Char('В')).command(), KeyCode::Char('D'));
        assert!(Key::ctrl('й').is_ctrl('q'));
        assert_eq!(Key::ctrl('a').command(), KeyCode::Null);
        assert_eq!(CYRILLIC.chars().count(), LATIN.chars().count());
    }

    #[test]
    fn list_moves_and_scrolls() {
        let mut list = ItemList::new("nothing");
        assert_eq!(list.key(key(KeyCode::Enter)), ListEvent::Handled);
        list.set((1..=9).collect(), |n| Label::new(format!("row {n}"), PLAIN).into());
        assert_eq!(list.key(key(KeyCode::Up)), ListEvent::Edge(Direction::Up));
        for _ in 0..5 {
            assert_eq!(list.key(key(KeyCode::Down)), ListEvent::Handled);
        }
        assert_eq!(list.key(key(KeyCode::Enter)), ListEvent::Chosen(5));
        let screen = canvas(12, 5, |c, area| list.draw(c, area, true));
        assert!(screen[3].contains("row 6"), "{screen:?}");
        let click = Mouse { kind: MouseKind::Click, at: Position::new(4, 1) };
        assert_eq!(list.mouse(click), ListEvent::Chosen(3));
        list.update(vec![9, 4], |n| Label::new(format!("row {n}"), PLAIN).into(), |a, b| a == b);
        assert_eq!(list.current(), Some(&4));
    }

    #[test]
    fn list_right_column() {
        let mut list = ItemList::new("");
        list.set(vec![()], |()| Row { right: Some("1080p".into()), ..Label::new("a long long name", PLAIN).into() });
        assert_eq!(canvas(18, 3, |c, area| list.draw(c, area, false))[1], "│ a long … 1080p │");
    }

    #[test]
    fn episodes() {
        let mut list = EpisodeList::new("");
        list.set(vec!["a".into(), "b".into(), "c".into()], BTreeSet::new(), BTreeSet::from([0]));
        assert_eq!(list.key(key(KeyCode::Enter)), EpisodeEvent::Chosen(vec![0]));
        list.key(key(KeyCode::Down));
        assert_eq!(list.key(key(KeyCode::Char(' '))), EpisodeEvent::Marked);
        list.key(key(KeyCode::Down));
        list.key(key(KeyCode::Char(' ')));
        assert_eq!(list.key(key(KeyCode::Enter)), EpisodeEvent::Chosen(vec![1, 2]));
        let screen = canvas(12, 5, |c, area| list.list.draw(c, area, false));
        assert!(screen[1].contains("[•] a") && screen[2].contains("[✓] b"), "{screen:?}");
    }

    #[test]
    fn input_editing() {
        let mut input = Input::new("один два", "");
        assert_eq!(input.key(Key::ctrl('w')), InputEvent::Changed);
        assert_eq!(input.value(), "один ");
        input.key(key(KeyCode::Home));
        input.key(key(KeyCode::Delete));
        input.insert("О\n");
        assert_eq!(input.value(), "Один ");
        input.key(Key { code: KeyCode::Right, ctrl: true, alt: false });
        input.key(key(KeyCode::Char('!')));
        assert_eq!(input.value(), "Один! ");
        let mut long = Input::new("abcdefghij", "");
        assert_eq!(canvas(8, 3, |c, area| long.draw(c, area, true))[1], "│ hij  │");
    }

    #[test]
    fn select_opens() {
        let mut select = Select::new(vec![("One".into(), 1), ("Two".into(), 2)], &1);
        assert_eq!(select.key(key(KeyCode::Down)), SelectEvent::Ignored);
        select.key(key(KeyCode::Enter));
        select.key(key(KeyCode::Down));
        let screen = canvas(12, 8, |c, area| {
            select.draw(c, Rect { height: 3, ..area }, true);
            select.draw_list(c, area);
        });
        assert!(screen[1].contains("One") && screen[5].contains("Two"), "{screen:?}");
        assert_eq!(select.key(key(KeyCode::Enter)), SelectEvent::Changed);
        assert_eq!(select.value(), Some(&2));
    }
}
