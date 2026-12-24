//! MyAnimeList profiles: the own and other users' (friends), and other users' anime lists.

use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use unicode_width::UnicodeWidthStr;

use super::anime::WIDE;
use super::home::{Tab, status_filter};
use super::mal_dialogs::{UserDialog, open_browser};
use crate::common::mal::MalAnime;
use crate::common::mal_profile::{self, Favorite, Friend, Profile, Stats, Update};
use crate::tui::app::{Binding, Cx, Screen, Task, binding, escape};
use crate::tui::i18n::{t, tr};
use crate::tui::label::{BOLD, DIM, DIM_ITALIC, Label, PLAIN};
use crate::tui::mal;
use crate::tui::posters::Poster;
use crate::tui::widgets::{
    Canvas, Direction, ItemList, Key, ListEvent, Mouse, MouseKind, Select, SelectEvent, columns, take, wrap,
};

const BAR_WIDTH: usize = 36;

/// The colors of the site for the list statuses (manga: reading, plan to read).
fn status_color(status: &str) -> Color {
    match status {
        "watching" | "reading" => Color::Rgb(0x2D, 0xB0, 0x39),
        "completed" => Color::Rgb(0x26, 0x44, 0x8F),
        "on_hold" => Color::Rgb(0xF9, 0xD4, 0x57),
        "dropped" => Color::Rgb(0xA1, 0x2F, 0x31),
        "plan_to_watch" | "plan_to_read" => Color::Rgb(0xC3, 0xC3, 0xC3),
        _ => Color::Reset,
    }
}

/// The colored status bar of the site: a part per status, as wide as its share.
fn bar(stats: &Stats) -> Label {
    let total: u64 = stats.statuses.iter().map(|s| s.count).sum();
    if total == 0 {
        return Label::new("░".repeat(BAR_WIDTH), DIM);
    }
    let mut label = Label::default();
    let (mut counted, mut used) = (0, 0);
    for status in &stats.statuses {
        counted += status.count;
        // from the sum: rounding errors do not add up
        let end = (BAR_WIDTH as f64 * counted as f64 / total as f64).round() as usize;
        label = label.add("█".repeat(end - used), Style::new().fg(status_color(&status.status)));
        used = end;
    }
    label
}

fn stats_label(title: &str, stats: &Stats) -> Label {
    let mut label = Label::new(title, BOLD.add_modifier(Modifier::UNDERLINED))
        .add(format!("\n{}: ", t("Days")), DIM)
        .add(&stats.days, BOLD)
        .add(format!("   {}: ", t("Mean Score")), DIM)
        .add(&stats.mean_score, BOLD)
        .add("\n", PLAIN);
    label.0.lines.pop();
    label.0.lines.extend(bar(stats).0.lines);
    for i in 0..stats.statuses.len().max(stats.data.len()) {
        label = label.add("\n", PLAIN);
        let left = match stats.statuses.get(i) {
            Some(status) => {
                label = label.add("● ", Style::new().fg(status_color(&status.status)));
                pair(t(&status.label), &status.count.to_string(), 17)
            }
            None => " ".repeat(19),
        };
        label = label.add(left, PLAIN);
        if let Some((name, value)) = stats.data.get(i) {
            label = label.add(format!("   {}", pair(t(name), value, 14)), DIM);
        }
    }
    label
}

/// The name on the left, the value on the right.
fn pair(name: &str, value: &str, width: usize) -> String {
    let space = width.saturating_sub(name.width() + value.width()).max(1);
    format!("{name}{}{value}", " ".repeat(space))
}

fn update_label(update: &Update) -> Label {
    let label = Label::new(&update.title, BOLD)
        .add("\n● ", Style::new().fg(status_color(&update.status)))
        .add(&update.details, DIM);
    if update.ago.is_empty() { label } else { label.add(format!(" · {}", update.ago), DIM) }
}

fn favorite_label(favorite: &Favorite) -> Label {
    let style = if favorite.anime_id.is_some() { BOLD } else { PLAIN };
    let label = Label::new(format!("{}: ", t(favorite.kind)), DIM).add(&favorite.title, style);
    if favorite.details.is_empty() { label } else { label.add(format!(" · {}", favorite.details), DIM) }
}

fn friend_label(friend: &Friend) -> Label {
    let label = Label::new(&friend.name, BOLD);
    if friend.last_online.is_empty() { label } else { label.add(format!("\n{}", friend.last_online), DIM) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    Friends,
    Updates,
    Favorites,
}

const LISTS: [Focus; 3] = [Focus::Friends, Focus::Updates, Focus::Favorites];

/// A profile like on the site: avatar, statistics, last updates, favorites, friends.
pub struct ProfileScreen {
    name: String,
    profile: Option<Profile>,
    focus: Focus,
    friends: ItemList<Friend>,
    updates: ItemList<Update>,
    favorites: ItemList<Favorite>,
    avatar: Poster,
    about_scroll: usize,
    about_area: Rect,
    task: Task,
    avatar_task: Task,
    open_task: Task,
}

impl ProfileScreen {
    pub fn new(name: String) -> Self {
        let mut screen = Self {
            name,
            profile: None,
            focus: Focus::Updates,
            friends: ItemList::new(t("No friends")),
            updates: ItemList::new(t("No updates yet")),
            favorites: ItemList::new(t("No favorites yet")),
            avatar: Poster::default(),
            about_scroll: 0,
            about_area: Rect::default(),
            task: Task::default(),
            avatar_task: Task::default(),
            open_task: Task::default(),
        };
        screen.friends.title = t("Friends").into();
        screen.updates.title = t("Last Anime Updates").into();
        screen.favorites.title = t("Favorites").into();
        screen
    }

    fn is_own(&self, cx: &Cx) -> bool {
        self.name.to_lowercase() == cx.session.mal().username().to_lowercase()
    }

    fn set_loading(&mut self, loading: bool) {
        (self.friends.loading, self.updates.loading, self.favorites.loading) = (loading, loading, loading);
    }

    fn load(&mut self, cx: &mut Cx) {
        self.set_loading(true);
        let (client, name) = (cx.session.mal().clone(), self.name.clone());
        let request = async move { mal_profile::load(&client, &name).await };
        cx.spawn(&mut self.task, request, |page: &mut Self, cx, result| {
            page.set_loading(false);
            match result {
                Ok(profile) => page.show(cx, profile),
                Err(e) => cx.error(e.to_string()),
            }
        });
    }

    fn show(&mut self, cx: &mut Cx, profile: Profile) {
        self.name.clone_from(&profile.name);
        self.friends.title = tr!("Friends: {count}", count = profile.friends.len());
        self.friends.set(profile.friends.clone(), |f| friend_label(f).into());
        self.updates.set(profile.updates.clone(), |u| update_label(u).into());
        self.favorites.set(profile.favorites.clone(), |f| favorite_label(f).into());
        if self.profile.is_none() && self.updates.is_empty() {
            self.focus = Focus::Friends;
        }
        if cx.session.settings.posters && !profile.avatar.is_empty() && profile.avatar != self.avatar.url {
            self.avatar.url.clone_from(&profile.avatar);
            let (posters, client) = (cx.posters.clone(), cx.session.mal().web().clone());
            let url = profile.avatar.clone();
            let request = async move { posters.fetch(&client, &url).await };
            cx.spawn(&mut self.avatar_task, request, |page: &mut Self, cx, image| {
                if let Some(image) = image {
                    page.avatar.set(&cx.picker, &image);
                }
            });
        }
        self.profile = Some(profile);
    }

    /// The anime under the cursor.
    fn anime_id(&self) -> Option<i64> {
        match self.focus {
            Focus::Friends => None,
            Focus::Updates => self.updates.current().map(|u| u.anime_id),
            Focus::Favorites => self.favorites.current().and_then(|f| f.anime_id),
        }
    }

    fn open(&mut self, cx: &mut Cx) {
        if self.focus == Focus::Friends {
            if let Some(friend) = self.friends.current() {
                cx.open(Self::new(friend.name.clone()));
            }
            return;
        }
        let Some(id) = self.anime_id() else { return };
        let client = cx.session.mal().clone();
        cx.spawn(&mut self.open_task, async move { client.anime(id).await }, |_: &mut Self, cx, result| match result {
            Ok(anime) => cx.defer(|app| app.open_mal_anime(anime)),
            Err(e) => cx.error(e.to_string()),
        });
    }

    fn event(&mut self, cx: &mut Cx, event: ListEvent) {
        let step = match event {
            ListEvent::Chosen(_) => return self.open(cx),
            ListEvent::Edge(Direction::Left) => -1,
            ListEvent::Edge(Direction::Right) => 1,
            _ => return,
        };
        let index = LISTS.iter().position(|f| *f == self.focus).unwrap_or(0) as isize + step;
        if let Some(focus) = usize::try_from(index).ok().and_then(|i| LISTS.get(i)) {
            self.focus = *focus;
        }
    }

    fn side(&mut self, cx: &Cx, canvas: &mut Canvas, mut area: Rect, wide: bool) {
        if wide && cx.session.settings.posters {
            let place = Rect { height: area.height / 2, ..area };
            if canvas.images {
                let height = self.avatar.draw(canvas.buf, place);
                canvas.image = (height > 0).then_some(Rect { height, ..place });
                take(&mut area, height);
            } else {
                // the place of the avatar under a dialog
                take(&mut area, place.height);
            }
        }
        let mut status = Label::new(&self.name, BOLD);
        for (name, value) in self.profile.iter().flat_map(|p| &p.status) {
            status = status.add(format!("\n{}: ", t(name)), DIM).add(value, PLAIN);
        }
        let height = (wrap(&status, area.width.into()).len() as u16).min(area.height.saturating_sub(6));
        canvas.paragraph(take(&mut area, height), &status);
        take(&mut area, 1);
        self.friends.draw(canvas, area, self.focus == Focus::Friends);
    }

    fn info(&mut self, canvas: &mut Canvas, rest: &mut Rect) {
        let Some(profile) = &self.profile else { return };
        let about = if profile.about.is_empty() {
            Label::new(t("No biography yet."), DIM_ITALIC)
        } else {
            Label::new(&profile.about, DIM)
        };
        let inner = |area: Rect| Rect { x: area.x + 2, width: area.width.saturating_sub(4), ..area };
        let lines = wrap(&about, rest.width.saturating_sub(4).into());
        let height = lines.len().min(5).min(usize::from(rest.height / 5));
        self.about_area = take(rest, height as u16);
        self.about_scroll = self.about_scroll.min(lines.len() - height);
        for (row, line) in inner(self.about_area).rows().zip(&lines[self.about_scroll..]) {
            canvas.line(row, line);
        }
        take(rest, 1);
        let (anime, manga) =
            (stats_label(t("Anime Stats"), &profile.anime), stats_label(t("Manga Stats"), &profile.manga));
        let height = anime.0.lines.len().max(manga.0.lines.len()) as u16;
        // the lists need their place on a low terminal
        let area = take(rest, height.min(rest.height.saturating_sub(6)));
        let [left, right] = columns(inner(area));
        for (area, label) in [(left, anime), (right, manga)] {
            for (row, line) in area.rows().zip(&label.0.lines) {
                canvas.line(Rect { width: row.width.saturating_sub(1), ..row }, line);
            }
        }
        take(rest, 1);
    }
}

/// Add the title to Plan to Watch, `done` gets the entry of the list.
fn plan_to_watch<S: Screen>(cx: &mut Cx, id: i64, done: impl FnOnce(&mut S, MalAnime) + Send + 'static) {
    let client = cx.session.mal().clone();
    let update = async move { mal::plan_to_watch(&client, id).await };
    cx.mal_update_here(update, |screen: &mut S, cx, result| match result {
        Ok((anime, added)) => {
            cx.notify(mal::planned_message(&anime, added));
            done(screen, anime);
        }
        Err(e) => cx.error(e.to_string()),
    });
}

impl Screen for ProfileScreen {
    fn is_dialog(&self) -> bool {
        false
    }

    fn title(&self, _cx: &Cx) -> String {
        tr!("{user}'s profile", user = self.name)
    }

    fn opened(&mut self, cx: &mut Cx) {
        self.load(cx);
    }

    fn bindings(&self, cx: &Cx) -> Vec<Binding> {
        let mut bindings = vec![escape("Back"), binding('l', "l", "Anime list")];
        // own updates and favorites are in the own list already; on others' profiles only titles can be added
        if !self.is_own(cx) && self.anime_id().is_some() {
            bindings.push(binding('a', "a", "To Plan to Watch"));
        }
        bindings.extend([
            binding('u', "u", "Other user"),
            binding('b', "b", "In browser"),
            binding('r', "r", "Refresh"),
        ]);
        bindings
    }

    fn draw(&mut self, cx: &Cx, canvas: &mut Canvas, area: Rect) {
        let mut rest = Rect { y: area.y + 1, height: area.height - 1, ..area };
        let side = Rect { x: rest.x + 2, width: 30.min(rest.width / 3), ..rest };
        self.side(cx, canvas, side, area.width >= WIDE);
        rest = Rect { x: side.right(), width: area.right() - side.right(), ..rest };
        self.info(canvas, &mut rest);
        let [updates, favorites] = columns(Rect { x: rest.x + 1, width: rest.width.saturating_sub(2), ..rest });
        self.updates.draw(canvas, updates, self.focus == Focus::Updates);
        self.favorites.draw(canvas, favorites, self.focus == Focus::Favorites);
    }

    fn key(&mut self, cx: &mut Cx, key: Key) -> bool {
        let index = LISTS.iter().position(|f| *f == self.focus).unwrap_or(0);
        let event = match (key.command(), self.focus) {
            (KeyCode::Tab, _) => {
                self.focus = LISTS[(index + 1) % LISTS.len()];
                return true;
            }
            (KeyCode::BackTab, _) => {
                self.focus = LISTS[(index + LISTS.len() - 1) % LISTS.len()];
                return true;
            }
            (_, Focus::Friends) => self.friends.key(key),
            (_, Focus::Updates) => self.updates.key(key),
            (_, Focus::Favorites) => self.favorites.key(key),
        };
        if event != ListEvent::Ignored {
            self.event(cx, event);
            return true;
        }
        match key.command() {
            KeyCode::Esc => cx.close(),
            KeyCode::Char('l') if self.is_own(cx) => cx.defer(|app| app.show_home_tab(Tab::Mal)),
            KeyCode::Char('l') => cx.open(UserListScreen::new(self.name.clone())),
            KeyCode::Char('u') => {
                let done = cx.callback(|_: &mut Self, cx, name: Option<String>| {
                    if let Some(name) = name {
                        cx.open(Self::new(name));
                    }
                });
                cx.open(UserDialog::new(done));
            }
            KeyCode::Char('b') => {
                if !open_browser(&mal_profile::url(&self.name)) {
                    cx.warn(t("Could not open the browser, copy the link"));
                    cx.copy(&mal_profile::url(&self.name));
                }
            }
            KeyCode::Char('r') | KeyCode::F(5) => self.load(cx),
            KeyCode::Char('a') if !self.is_own(cx) => {
                if let Some(id) = self.anime_id() {
                    plan_to_watch(cx, id, |_: &mut Self, _| {});
                }
            }
            _ => return false,
        }
        true
    }

    fn mouse(&mut self, cx: &mut Cx, mouse: Mouse) {
        if self.about_area.contains(mouse.at) {
            match mouse.kind {
                MouseKind::ScrollUp => self.about_scroll = self.about_scroll.saturating_sub(1),
                MouseKind::ScrollDown => self.about_scroll += 1,
                MouseKind::Click => {}
            }
            return;
        }
        for focus in LISTS {
            let event = match focus {
                Focus::Friends => self.friends.mouse(mouse),
                Focus::Updates => self.updates.mouse(mouse),
                Focus::Favorites => self.favorites.mouse(mouse),
            };
            if matches!(event, ListEvent::Chosen(_)) {
                self.focus = focus;
                self.event(cx, event);
            }
        }
    }
}

// --- the list of another user ------------------------------------------------

fn user_entry_label(anime: &MalAnime) -> Label {
    let label = mal::describe(anime, true).add("\n", PLAIN);
    match &anime.my_list_status {
        Some(mine) => label.add(tr!("in your list: {status}", status = mal::status_label(Some(&mine.status))), DIM),
        None => label.add(t("not in your list: a — to Plan to Watch"), DIM_ITALIC),
    }
}

/// Another user's anime list: their status, episodes and score, and whether the title is in yours.
pub struct UserListScreen {
    name: String,
    /// The whole list, loaded once: the status filter is applied here.
    items: Option<Vec<MalAnime>>,
    filter: Select<&'static str>,
    in_filter: bool,
    list: ItemList<MalAnime>,
    task: Task,
}

impl UserListScreen {
    fn new(name: String) -> Self {
        Self {
            name,
            items: None,
            filter: Select::new(status_filter(), &""),
            in_filter: false,
            list: ItemList::new(t("No titles with this status")),
            task: Task::default(),
        }
    }

    fn load(&mut self, cx: &mut Cx) {
        self.list.loading = true;
        let (client, name) = (cx.session.mal().clone(), self.name.clone());
        let request = async move { client.user_list(&name, None).await };
        cx.spawn(&mut self.task, request, |page: &mut Self, _, result| {
            page.list.loading = false;
            match result {
                Ok(items) => {
                    page.items = Some(items);
                    page.show();
                }
                // private lists answer 403
                Err(e) => {
                    page.list.empty_text = tr!("The list is not available: {error}", error = e);
                    page.list.clear();
                }
            }
        });
    }

    fn show(&mut self) {
        let Some(everything) = &self.items else { return };
        let status = self.filter.value().copied().unwrap_or_default();
        let shown = |a: &&MalAnime| status.is_empty() || mal::list_status(a) == Some(status);
        let items: Vec<MalAnime> = everything.iter().filter(shown).cloned().collect();
        self.list.title = if items.len() == everything.len() {
            format!("{} · {}", self.name, items.len())
        } else {
            format!("{} · {} / {}", self.name, items.len(), everything.len())
        };
        self.list.empty_text = t("No titles with this status").into();
        self.list.update(items, |a| user_entry_label(a).into(), |a, b| a.id == b.id);
    }

    fn filter_event(&mut self, event: SelectEvent) {
        if event == SelectEvent::Changed {
            self.show();
        }
    }

    fn event(&mut self, cx: &mut Cx, event: ListEvent) {
        match event {
            ListEvent::Chosen(i) => {
                let anime = self.list.items[i].clone();
                cx.defer(|app| app.open_mal_anime(anime));
            }
            ListEvent::Edge(Direction::Up) => self.in_filter = true,
            _ => {}
        }
    }
}

impl Screen for UserListScreen {
    fn is_dialog(&self) -> bool {
        false
    }

    fn title(&self, _cx: &Cx) -> String {
        tr!("{user}'s anime list", user = self.name)
    }

    fn opened(&mut self, cx: &mut Cx) {
        self.load(cx);
    }

    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        vec![escape("Back"), binding('a', "a", "To Plan to Watch"), binding('r', "r", "Refresh")]
    }

    fn draw(&mut self, _cx: &Cx, canvas: &mut Canvas, area: Rect) {
        let mut rest = Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area };
        let row = take(&mut rest, 3);
        self.filter.draw(canvas, Rect { width: row.width.min(30), ..row }, self.in_filter);
        self.list.draw(canvas, rest, !self.in_filter);
        self.filter.draw_list(canvas, area);
    }

    fn key(&mut self, cx: &mut Cx, key: Key) -> bool {
        if self.in_filter {
            let event = self.filter.key(key);
            if event != SelectEvent::Ignored {
                self.filter_event(event);
                return true;
            }
        } else {
            let event = self.list.key(key);
            if event != ListEvent::Ignored {
                self.event(cx, event);
                return true;
            }
        }
        match key.command() {
            KeyCode::Tab | KeyCode::BackTab => self.in_filter = !self.in_filter,
            KeyCode::Down => self.in_filter = false,
            KeyCode::Esc => cx.close(),
            KeyCode::Char('r') | KeyCode::F(5) => self.load(cx),
            KeyCode::Char('a') => {
                let Some(id) = self.list.current().map(|a| a.id) else { return true };
                plan_to_watch(cx, id, |page: &mut Self, anime| {
                    for entry in page.items.iter_mut().flatten().filter(|e| e.id == anime.id) {
                        entry.my_list_status = anime.my_list_status.clone().or(anime.list_status.clone());
                    }
                    page.show();
                });
            }
            _ => return false,
        }
        true
    }

    fn mouse(&mut self, cx: &mut Cx, mouse: Mouse) {
        let event = self.filter.mouse(mouse);
        if event != SelectEvent::Ignored {
            self.in_filter = true;
            self.filter_event(event);
            return;
        }
        let event = self.list.mouse(mouse);
        if matches!(event, ListEvent::Chosen(_)) {
            self.in_filter = false;
        }
        self.event(cx, event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::mal_profile::StatusCount;

    #[test]
    fn stats() {
        let status = |status: &str, count| StatusCount { status: status.into(), label: "Watching".into(), count };
        let mut stats = Stats {
            days: "1.5".into(),
            mean_score: "8.00".into(),
            statuses: vec![status("watching", 1), status("completed", 2)],
            data: vec![("Total Entries".into(), "3".into())],
        };
        let text = stats_label("Anime Stats", &stats).plain();
        let expected = format!(
            "Anime Stats\nDays: 1.5   Mean Score: 8.00\n{}\n● Watching        1   Total Entries 3\n● Watching        2",
            "█".repeat(BAR_WIDTH)
        );
        assert_eq!(text, expected);
        assert_eq!(bar(&stats).0.lines[0].spans[0].width(), BAR_WIDTH / 3);
        stats.statuses.clear();
        assert_eq!(bar(&stats).plain(), "░".repeat(BAR_WIDTH));
    }
}
