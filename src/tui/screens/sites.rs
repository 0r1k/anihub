//! The title on the other sites: rows fill in as the sites answer.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;

use crossterm::event::KeyCode;
use ratatui::layout::Rect;

use crate::extractors::Extractor;
use crate::tui::app::{Callback, Cx, Screen};
use crate::tui::i18n::{t, tr};
use crate::tui::label::{BOLD, DIM, Label, PLAIN};
use crate::tui::subtitles::{ForeignTitle, SearchState};
use crate::tui::widgets::{Canvas, ItemList, Key, ListEvent, Mouse, Row, dialog, take};

const WIDTH: u16 = 100;

/// The search of the title on one site.
pub struct SiteRow {
    pub extractor: &'static dyn Extractor,
    pub state: SearchState,
    /// The episode `players` are for.
    pub players_of: Option<i64>,
    /// Video hostings of the episode, None: loading.
    pub players: Option<BTreeSet<String>>,
}

impl SiteRow {
    pub fn new(extractor: &'static dyn Extractor) -> Self {
        Self { extractor, state: SearchState::Searching, players_of: None, players: None }
    }

    fn label(&self, ordinal: i64, spinner: &str) -> Row {
        let name = self.extractor.name();
        let SearchState::Found(site) = &self.state else {
            let text = match &self.state {
                SearchState::Searching => format!("{spinner} {}", t("searching…")),
                SearchState::TimedOut => t("the site did not answer").into(),
                SearchState::Failed(error) => error.clone(),
                _ => t("not found").into(),
            };
            let label = Label::new(name, DIM).add(format!(" · {text}"), DIM);
            return Row { enabled: false, ..label.into() };
        };
        let mut details = vec![tr!("episodes: {count}", count = site.episodes.len())];
        if !site.exact {
            details.push(t("similar name, check the season").into());
        }
        let players = match &self.players {
            None => spinner.to_string(),
            Some(players) => players.iter().cloned().collect::<Vec<_>>().join(", "),
        };
        if !players.is_empty() {
            details.push(tr!("episode {num}: {players}", num = ordinal, players = players));
        }
        let label = Label::new(name, BOLD).add(format!(" «{}»", site.item.title), PLAIN);
        label.add(format!("\n{}", details.join(" · ")), DIM).into()
    }
}

/// Filled in by the title page, shown by the dialog.
pub struct SiteSearches {
    pub rows: Vec<SiteRow>,
    /// The episode to show the players of.
    pub ordinal: Option<i64>,
}

/// Answers with the chosen site.
pub struct SitesDialog {
    title: String,
    searches: Rc<RefCell<SiteSearches>>,
    /// The positions in the searches.
    list: ItemList<usize>,
    done: Option<Callback<Arc<ForeignTitle>>>,
}

impl SitesDialog {
    pub fn new(title: String, searches: Rc<RefCell<SiteSearches>>, done: Callback<Arc<ForeignTitle>>) -> Self {
        let mut list = ItemList::new("");
        let count = searches.borrow().rows.len();
        list.set((0..count).collect(), |_| Row { enabled: false, ..Label::default().into() });
        Self { title, searches, list, done: Some(done) }
    }

    /// Returns the line about the progress.
    fn refresh(&mut self, canvas: &mut Canvas) -> Label {
        let searches = self.searches.borrow();
        let rows = &searches.rows;
        let is_found = |row: &&SiteRow| matches!(row.state, SearchState::Found(_));
        let searching = rows.iter().filter(|r| matches!(r.state, SearchState::Searching)).count();
        let found = rows.iter().filter(is_found).count();
        let loading = searching > 0 || rows.iter().any(|r| is_found(&r) && r.players.is_none());
        let spinner = if loading { canvas.spinner() } else { "" };
        self.list.relabel(|i| rows[*i].label(searches.ordinal.unwrap_or(1), spinner));
        if self.list.current().is_none()
            && let Some(first) = rows.iter().position(|r| is_found(&r))
        {
            self.list.highlight(first);
        }
        let total = rows.len();
        if searching > 0 {
            let text =
                tr!("Searching: {answered} of {total} sites answered", answered = total - searching, total = total,);
            Label::new(format!("{spinner} "), BOLD).add(text, DIM)
        } else if found > 0 {
            Label::new(tr!("Found on {found} of {total} sites", found = found, total = total), DIM)
        } else {
            Label::new(t("The title is not found on other sites"), DIM)
        }
    }

    fn event(&mut self, cx: &mut Cx, event: ListEvent) {
        let ListEvent::Chosen(index) = event else { return };
        let state = self.searches.borrow().rows[index].state.clone();
        if let SearchState::Found(site) = state {
            cx.answer(&mut self.done, Some(site));
        }
    }
}

impl Screen for SitesDialog {
    fn draw(&mut self, _cx: &Cx, canvas: &mut Canvas, area: Rect) {
        let progress = self.refresh(canvas);
        let height = self.list.full_height(WIDTH.min(area.width).saturating_sub(6));
        let mut inner = dialog(canvas, area, WIDTH, height + 4);
        canvas.text(take(&mut inner, 1), &self.title, BOLD);
        canvas.paragraph(take(&mut inner, 1), &progress);
        let hint = Rect { y: inner.bottom().saturating_sub(1), height: inner.height.min(1), ..inner };
        inner.height = inner.height.saturating_sub(2);
        self.list.draw(canvas, inner, true);
        canvas.text(hint, t("Enter — open the title on this site"), DIM);
    }

    fn key(&mut self, cx: &mut Cx, key: Key) -> bool {
        if key.command() == KeyCode::Esc {
            cx.answer(&mut self.done, None);
        } else {
            let event = self.list.key(key);
            self.event(cx, event);
        }
        true
    }

    fn mouse(&mut self, cx: &mut Cx, mouse: Mouse) {
        let event = self.list.mouse(mouse);
        self.event(cx, event);
    }
}
