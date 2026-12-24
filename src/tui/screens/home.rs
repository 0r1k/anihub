//! The home screen: search, ongoing titles, Watching, history, the MyAnimeList list and notifications.

use std::collections::HashMap;
use std::sync::Arc;

use crossterm::event::KeyCode;
use futures::FutureExt;
use ratatui::layout::Rect;
use ratatui::style::Style;
use unicode_width::UnicodeWidthStr;

use super::anime::AnimeScreen;
use super::dialogs::ConfirmDialog;
use super::profile::ProfileScreen;
use crate::common::history::{self, Entry, item_key};
use crate::common::mal::{MalAnime, STATUSES};
use crate::common::mal_feed::{Feed, FeedItem, RETRY_AFTER, relation_label};
use crate::common::mal_links;
use crate::common::model::{Item, int};
use crate::common::ongoing_state::{self, Release};
use crate::common::utils::now;
use crate::extractors::{self, Extractor};
use crate::tui::app::{Binding, Cx, Screen, Start, Task, binding, run_all};
use crate::tui::i18n::{t, tr};
use crate::tui::label::{BOLD, DIM, Label, PLAIN};
use crate::tui::theme::role;
use crate::tui::watching::{self, Counts, State};
use crate::tui::widgets::{
    Button, Canvas, Direction, Input, InputEvent, ItemList, Key, ListEvent, Mouse, Select, SelectEvent, take,
};
use crate::tui::{mal, ongoing};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Search,
    Ongoing,
    Watching,
    History,
    Mal,
    Feed,
}

const TABS: [(Tab, &str); 6] = [
    (Tab::Search, "Search"),
    (Tab::Ongoing, "Ongoing"),
    (Tab::Watching, "Watching"),
    (Tab::History, "History"),
    (Tab::Mal, "MyAnimeList"),
    (Tab::Feed, "Notifications"),
];
const LOG_IN: &str = "Log in to MyAnimeList in settings (F2)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    Tabs,
    /// The search input, the filter of the ongoing titles or of the MAL list.
    Top,
    /// The search in the MAL list.
    MalQuery,
    Random,
    List,
}

/// The MAL entry searched on the site from the MAL tab, for the search results made for it.
///
/// It goes to the first opened result without a link, and only to it: the other results are other titles.
#[derive(Clone)]
struct MalHint {
    anime: MalAnime,
    /// The key of that result.
    key: Option<String>,
}

struct SearchTab {
    query: Input,
    results: ItemList<Item>,
    /// The site and the query of the shown results: the source can be changed while they are shown.
    extractor: Option<&'static dyn Extractor>,
    shown_query: String,
    hint: Option<MalHint>,
    /// The hint of a search still running or failed: F5 repeats that search for the same MAL entry.
    pending: Option<(String, MalHint)>,
    task: Task,
}

struct OngoingTab {
    filter: Select<&'static str>,
    results: ItemList<Item>,
    /// All ongoing titles of the site (recently updated first), the filter is applied on display.
    items: Vec<Item>,
    extractor: Option<&'static dyn Extractor>,
    /// When a new episode of the title was noticed, by item key.
    updated: HashMap<String, Release>,
    task: Task,
}

struct WatchingTab {
    results: ItemList<watching::Entry>,
    entries: Vec<watching::Entry>,
    loaded: bool,
    task: Task,
}

struct MalTab {
    filter: Select<&'static str>,
    query: Input,
    random: Button,
    results: ItemList<MalAnime>,
    /// The loaded list (the status filter is applied by the API, the search on display).
    items: Vec<MalAnime>,
    loaded: bool,
    task: Task,
}

/// Related titles not in the list (the API has no MAL notifications), loaded at start for the unread count.
struct FeedTab {
    results: ItemList<FeedItem>,
    feed: Option<Arc<Feed>>,
    unread: usize,
    loaded: bool,
    task: Task,
    /// The planned reload of the notifications MAL has limited.
    retry: Task,
}

pub struct HomeScreen {
    start: Start,
    tab: Tab,
    focus: Focus,
    /// The labels of the tabs by their places.
    tab_areas: Vec<(Rect, Tab)>,
    search: SearchTab,
    ongoing: OngoingTab,
    watching: WatchingTab,
    history: ItemList<(Entry, Item)>,
    mal: MalTab,
    feed: FeedTab,
}

fn format_time(seconds: i64) -> String {
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 { format!("{hours}:{minutes:02}:{seconds:02}") } else { format!("{minutes:02}:{seconds:02}") }
}

/// The saved position in the episode, None: not started.
fn entry_time(entry: &Entry) -> Option<i64> {
    entry.get("time").and_then(int).filter(|t| *t > 0)
}

/// `release`: the last new episode of the title the ongoing list noticed.
fn history_label(entry: &Entry, release: Option<&Release>, now: f64) -> Label {
    let new = release.filter(|r| ongoing::is_new(Some(r), now, Some(&history::watched(entry))));
    let mut label = Label::default();
    if new.is_some() {
        label = label.badge(t("NEW"));
    }
    label = label.add(history::entry_title(entry), BOLD);
    if let Some(release) = new {
        label = label.add(format!(" · {}", ongoing::new_episode(release.updated_at, now)), DIM);
    }
    let mut details = vec![history::entry_extractor(entry).to_string()];
    let episode = history::entry_episode(entry);
    if !episode.is_empty() && episode != "Unknown" {
        details.push(episode.into());
    }
    details.extend(entry_time(entry).map(format_time));
    label.add(format!("\n{}", details.join(" · ")), DIM)
}

fn feed_label(item: &FeedItem, unread: bool) -> Label {
    let mut label = Label::default();
    if unread {
        label = label.badge(t("NEW"));
    }
    label = label.add(&item.anime.title, BOLD);
    let kind = mal::kind_label(&item.anime);
    if !kind.is_empty() {
        label = label.add(format!(" · {kind}"), DIM);
    }
    label = label.add(format!("\n{}: {}", t(&relation_label(&item.relation)), item.source.title), DIM);
    if item.added > 0.0 {
        let when = tr!("added to MyAnimeList {when}", when = ongoing::added(item.added));
        label = label.add(format!(" · {when}"), DIM);
    }
    label
}

/// The latest link of every MAL entry.
fn links_by_mal_id() -> HashMap<i64, Entry> {
    let mut links = HashMap::new();
    for link in mal_links::read() {
        if let Some(id) = mal_links::mal_id(&link) {
            links.entry(id).or_insert(link);
        }
    }
    links
}

fn mal_label(anime: &MalAnime, with_status: bool, link: Option<&Entry>) -> Label {
    let label = mal::describe(anime, with_status);
    match link {
        Some(link) => label.add(format!("\n↩ {}: {}", history::entry_extractor(link), history::entry_title(link)), DIM),
        None => label,
    }
}

/// "All" and the statuses of the list, for a filter.
pub fn status_filter() -> Vec<(String, &'static str)> {
    let statuses = STATUSES.iter().map(|(status, label)| (t(label).to_string(), *status));
    std::iter::once((t("All").to_string(), "")).chain(statuses).collect()
}

impl HomeScreen {
    pub fn new(cx: &Cx, start: Start) -> Self {
        let filter = &cx.session.settings.ongoing_filter;
        let filter = ongoing::FILTERS.iter().map(|(name, _)| *name).find(|name| name == filter).unwrap_or("airing");
        let filters = ongoing::FILTERS.iter().map(|(name, label)| (t(label).to_string(), *name)).collect();
        Self {
            start,
            tab: Tab::Search,
            focus: Focus::Top,
            tab_areas: Vec::new(),
            search: SearchTab {
                query: Input::new("", t("Anime title, Enter to search")),
                results: ItemList::new(t("Type a query and press Enter")),
                extractor: None,
                shown_query: String::new(),
                hint: None,
                pending: None,
                task: Task::default(),
            },
            ongoing: OngoingTab {
                filter: Select::new(filters, &filter),
                results: ItemList::new(t("No ongoing (is the site down?)")),
                items: Vec::new(),
                extractor: None,
                updated: HashMap::new(),
                task: Task::default(),
            },
            watching: WatchingTab {
                results: ItemList::new(t(LOG_IN)),
                entries: Vec::new(),
                loaded: false,
                task: Task::default(),
            },
            history: ItemList::new(t("History is empty")),
            mal: MalTab {
                filter: Select::new(status_filter(), &"watching"),
                query: Input::new("", t("Find in the list (f): any title, english or russian")),
                random: Button::new(t("Random")),
                results: ItemList::new(t(LOG_IN)),
                items: Vec::new(),
                loaded: false,
                task: Task::default(),
            },
            feed: FeedTab {
                results: ItemList::new(t(LOG_IN)),
                feed: None,
                unread: 0,
                loaded: false,
                task: Task::default(),
                retry: Task::default(),
            },
        }
    }

    /// Drop the results after the source or network settings change: they belong to the old site and http clients.
    pub fn reset(&mut self, cx: &mut Cx) {
        let search = &mut self.search;
        search.task.cancel();
        search.results.empty_text = t("Type a query and press Enter").into();
        search.results.title.clear();
        search.results.loading = false;
        search.results.clear();
        (search.hint, search.pending) = (None, None);
        let ongoing = &mut self.ongoing;
        ongoing.task.cancel();
        ongoing.extractor = None;
        ongoing.items.clear();
        ongoing.results.title.clear();
        ongoing.results.loading = false;
        ongoing.results.clear();
        if self.tab == Tab::Ongoing {
            self.load_ongoing(cx);
        }
        self.reset_mal(cx);
    }

    /// The MAL account changed: reload the lists when the tab is shown.
    pub fn reset_mal(&mut self, cx: &mut Cx) {
        // loads of the old account would show its lists when they end
        self.mal.task.cancel();
        self.watching.task.cancel();
        self.feed.task.cancel();
        (self.mal.loaded, self.watching.loaded, self.feed.loaded) = (false, false, false);
        match self.tab {
            Tab::Mal => self.load_mal(cx),
            Tab::Watching => self.load_watching(cx, false),
            _ => {}
        }
        // the unread count is on the tab: reload it on any tab
        self.load_feed(cx, false);
    }

    // --- tabs ----------------------------------------------------------------

    pub fn show_tab(&mut self, cx: &mut Cx, tab: Tab) {
        self.switch(cx, tab);
        self.focus = match tab {
            Tab::Search => Focus::Top,
            _ => Focus::List,
        };
    }

    fn switch(&mut self, cx: &mut Cx, tab: Tab) {
        self.tab = tab;
        match tab {
            Tab::Search => {}
            Tab::Ongoing if self.ongoing.extractor.is_none() => self.load_ongoing(cx),
            Tab::History => self.reload_history(),
            Tab::Mal if !self.mal.loaded => self.load_mal(cx),
            Tab::Watching if !self.watching.loaded => self.load_watching(cx, false),
            Tab::Feed if !self.feed.loaded => self.load_feed(cx, false),
            _ => {}
        }
    }

    /// Left and right: the next tab, the focus stays on the tab bar if it is there.
    fn step_tab(&mut self, cx: &mut Cx, forward: bool) {
        let index = TABS.iter().position(|(tab, _)| *tab == self.tab).unwrap_or(0);
        let next = (index + if forward { 1 } else { TABS.len() - 1 }) % TABS.len();
        let tab = TABS[next].0;
        if self.focus == Focus::Tabs { self.switch(cx, tab) } else { self.show_tab(cx, tab) }
    }

    /// The widgets of the tab from top to bottom.
    fn focus_order(&self) -> &'static [Focus] {
        match self.tab {
            Tab::Search | Tab::Ongoing => &[Focus::Tabs, Focus::Top, Focus::List],
            Tab::Mal => &[Focus::Tabs, Focus::Top, Focus::MalQuery, Focus::Random, Focus::List],
            _ => &[Focus::Tabs, Focus::List],
        }
    }

    fn step_focus(&mut self, forward: bool) {
        let order = self.focus_order();
        let index = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        self.focus = order[(index + if forward { 1 } else { order.len() - 1 }) % order.len()];
    }

    fn list_edge(&mut self, cx: &mut Cx, direction: Direction) {
        match (direction, self.tab) {
            (Direction::Up, Tab::Search | Tab::Ongoing) => self.focus = Focus::Top,
            (Direction::Up, Tab::Mal) => self.focus = Focus::MalQuery,
            (Direction::Up, _) => self.focus = Focus::Tabs,
            (Direction::Left, _) => self.step_tab(cx, false),
            (Direction::Right, _) => self.step_tab(cx, true),
        }
    }

    fn refresh(&mut self, cx: &mut Cx) {
        match self.tab {
            Tab::Ongoing => self.load_ongoing(cx),
            Tab::History => self.reload_history(),
            Tab::Mal => self.load_mal(cx),
            Tab::Watching => self.load_watching(cx, true),
            Tab::Feed => self.load_feed(cx, true),
            Tab::Search => {
                let query = self.search.query.value().trim().to_string();
                if query.is_empty() {
                    return;
                }
                // the same search again: still for the MAL entry
                let hint = self.search.hint.clone().filter(|_| query == self.search.shown_query);
                let pending = self.search.pending.clone().filter(|(pending, _)| *pending == query);
                self.search(cx, query, hint.or(pending.map(|(_, hint)| hint)));
            }
        }
    }

    // --- search --------------------------------------------------------------

    /// Search the site, `hint`: the MAL entry searched for from the MAL tab.
    fn search(&mut self, cx: &mut Cx, query: String, hint: Option<MalHint>) {
        // kept apart from `hint`: the results still shown are not the ones it was meant for
        self.search.pending = hint.clone().map(|hint| (query.clone(), hint));
        self.search.results.loading = true;
        let (http, extractor) = (cx.session.http().clone(), cx.session.extractor);
        let text = query.clone();
        let request = async move { extractor.search(&http, &text).await };
        cx.spawn(&mut self.search.task, request, move |home: &mut Self, cx, result| {
            let search = &mut home.search;
            search.results.loading = false;
            let items = match result {
                Ok(items) => items,
                Err(e) => {
                    log::warn!("search on {} failed: {e:#}", extractor.name());
                    cx.error(tr!("Search error: {error}", error = format!("{e:#}")));
                    return;
                }
            };
            search.extractor = Some(extractor);
            search.hint = hint;
            search.results.empty_text = tr!("Nothing found for «{query}»", query = query);
            search.shown_query = query;
            let count = items.len();
            search.results.title = if count > 0 { tr!("Results: {count}", count = count) } else { String::new() };
            search.results.set(items, |item| Label::new(extractors::label(item), PLAIN).into());
            if count > 0 && home.tab == Tab::Search {
                home.focus = Focus::List;
            }
        });
    }

    /// Search a MAL entry never watched in anihub on the current site: the opened result gets linked.
    pub fn search_mal_anime(&mut self, cx: &mut Cx, anime: MalAnime) {
        let query = mal::search_queries(&anime.all_titles(), 1).pop().unwrap_or_else(|| anime.title.clone());
        let query = query.trim().to_string();
        self.show_tab(cx, Tab::Search);
        self.search.query.set(&query);
        cx.notify(tr!("Pick «{title}» in the search results: it will be linked to MyAnimeList", title = anime.title));
        self.search(cx, query, Some(MalHint { anime, key: None }));
    }

    /// The MAL entry of the search for the opened result: the first one opened without a link takes it.
    fn take_hint(&mut self, item: &Item, extractor: &str) -> Option<MalAnime> {
        let hint = self.search.hint.as_mut()?;
        let key = item_key(item);
        if hint.key.is_none() {
            // linked already: the title keeps its link, the hint waits for the result it was meant for
            if mal_links::get(extractor, &key).is_some() {
                return None;
            }
            hint.key = Some(key.clone());
        }
        (hint.key == Some(key)).then(|| hint.anime.clone())
    }

    // --- ongoing -------------------------------------------------------------

    fn load_ongoing(&mut self, cx: &mut Cx) {
        self.ongoing.results.loading = true;
        let (http, extractor) = (cx.session.http().clone(), cx.session.extractor);
        let request = async move { extractor.ongoing(&http).await };
        cx.spawn(&mut self.ongoing.task, request, move |home: &mut Self, cx, result| {
            let tab = &mut home.ongoing;
            tab.results.loading = false;
            let mut items = match result {
                Ok(items) => items,
                Err(e) => {
                    log::warn!("ongoing of {} failed: {e:#}", extractor.name());
                    cx.error(tr!("Failed to load ongoing: {error}", error = format!("{e:#}")));
                    return;
                }
            };
            tab.extractor = Some(extractor);
            tab.updated = ongoing_state::track(extractor.name(), &items, ongoing::mark, ongoing::last_episode, now());
            // titles with new episodes on top, the rest in the site order
            let updated_at = |item: &Item| tab.updated.get(&item_key(item)).map_or(0.0, |r| r.updated_at);
            items.sort_by(|a, b| updated_at(b).total_cmp(&updated_at(a)));
            tab.items = items;
            home.show_ongoing();
        });
    }

    fn show_ongoing(&mut self) {
        let tab = &mut self.ongoing;
        let filter = tab.filter.value().copied().unwrap_or("all");
        let items: Vec<Item> = tab.items.iter().filter(|i| ongoing::matches(i, filter)).cloned().collect();
        let mut title = String::new();
        if !tab.items.is_empty() {
            tab.results.empty_text = t("No titles with this status").into();
            let count = |status| tab.items.iter().filter(|i| ongoing::status(i) == status).count();
            title = tr!(
                "Airing: {airing} · Announced: {announced}",
                airing = count(ongoing::Status::Airing),
                announced = count(ongoing::Status::Announced),
            );
        }
        tab.results.title = title;
        // an episode watched in anihub already is not new
        let (now, watched) = (now(), history::watched_titles());
        let site = tab.extractor.map_or("", |e| e.name());
        let label = |item: &Item| {
            let key = item_key(item);
            let release = tab.updated.get(&key);
            ongoing::label(item, release, now, watched.get(&(site.to_string(), key))).into()
        };
        tab.results.update(items, label, |a, b| item_key(a) == item_key(b));
    }

    // --- MyAnimeList ---------------------------------------------------------

    fn load_mal(&mut self, cx: &mut Cx) {
        let tab = &mut self.mal;
        if !cx.session.mal().logged_in() {
            tab.results.empty_text = t(LOG_IN).into();
            tab.results.title.clear();
            tab.results.loading = false;
            tab.results.clear();
            tab.items.clear();
            return;
        }
        tab.results.loading = true;
        let client = cx.session.mal().clone();
        let status = tab.filter.value().copied().filter(|s| !s.is_empty());
        let request = async move { client.user_list("@me", status).await };
        cx.spawn(&mut tab.task, request, |home: &mut Self, cx, result| {
            home.mal.results.loading = false;
            match result {
                Ok(items) => {
                    (home.mal.items, home.mal.loaded) = (items, true);
                    home.show_mal(cx);
                }
                Err(e) => cx.error(e.to_string()),
            }
        });
    }

    fn show_mal(&mut self, cx: &Cx) {
        let tab = &mut self.mal;
        let query = tab.query.value().trim().to_string();
        let with_status = tab.filter.value() == Some(&"");
        let links = links_by_mal_id();
        let site_title = |anime: &MalAnime| links.get(&anime.id).map_or("", |link| history::entry_title(link));
        let found = |a: &&MalAnime| query.is_empty() || mal::matches(&mal::search_text(a, site_title(a)), &query);
        let items: Vec<MalAnime> = tab.items.iter().filter(found).cloned().collect();
        let (user, shown, total) = (cx.session.mal().username(), items.len(), tab.items.len());
        tab.results.title = if !query.is_empty() {
            tr!("{user} · {shown} of {total}", user = user, shown = shown, total = total)
        } else if total > 0 {
            format!("{user} · {total}")
        } else {
            user
        };
        tab.results.empty_text = if query.is_empty() || total == 0 {
            t("No titles with this status").into()
        } else {
            tr!("Nothing matches «{query}»", query = query)
        };
        let label = |anime: &MalAnime| mal_label(anime, with_status, links.get(&anime.id)).into();
        tab.results.update(items, label, |a, b| a.id == b.id);
    }

    fn random(&mut self, cx: &mut Cx) {
        if !self.mal.loaded {
            return;
        }
        let items = &self.mal.results.items;
        if items.is_empty() {
            cx.notify(t("No titles with this status"));
            return;
        }
        let anime = items[rand::random_range(0..items.len())].clone();
        cx.defer(|app| app.open_mal_anime(anime));
    }

    // --- watching ------------------------------------------------------------

    fn load_watching(&mut self, cx: &mut Cx, force: bool) {
        let tab = &mut self.watching;
        if !cx.session.mal().logged_in() {
            tab.results.empty_text = t(LOG_IN).into();
            tab.results.title.clear();
            tab.results.loading = false;
            tab.results.clear();
            return;
        }
        tab.results.loading = true;
        let client = cx.session.mal().clone();
        let request = async move { client.user_list("@me", Some("watching")).await };
        cx.spawn(&mut tab.task, request, move |home: &mut Self, cx, result| {
            let tab = &mut home.watching;
            tab.results.loading = false;
            match result {
                Ok(animes) => {
                    tab.loaded = true;
                    tab.results.empty_text = t("Nothing in Watching on MyAnimeList").into();
                    tab.entries = watching::entries(&cx.session.settings.extractor_name, animes);
                    home.show_watching(cx);
                    home.check_sites(cx, force);
                }
                Err(e) => cx.error(e.to_string()),
            }
        });
    }

    /// Ask the sites of the links for new episodes: the list is updated as they answer.
    fn check_sites(&mut self, cx: &Cx, force: bool) {
        let answered = cx.reporter(|home: &mut Self, cx, (id, counts): (i64, Option<Counts>)| {
            if let Some(entry) = home.watching.entries.iter_mut().find(|e| e.anime.id == id) {
                entry.state = counts.map_or(State::Failed, State::Checked);
                home.show_watching(cx);
            }
        });
        let (cache, http) = (cx.session.counts.clone(), cx.session.http().clone());
        let sites = self.watching.entries.iter().filter_map(|e| Some((e.anime.id, e.site.clone()?)));
        let checks = sites.map(|(id, (item, extractor))| {
            let (cache, http, answered) = (cache.clone(), http.clone(), answered.clone());
            async move { answered((id, watching::check(cache, http, item, extractor, force).await)) }.boxed()
        });
        let checks = run_all(checks.collect(), watching::CONCURRENCY);
        cx.spawn(&mut self.watching.task, checks, |home: &mut Self, cx, ()| {
            watching::remember_releases(&mut home.watching.entries, now());
            home.show_watching(cx);
        });
    }

    fn show_watching(&mut self, cx: &Cx) {
        let WatchingTab { results, entries, .. } = &mut self.watching;
        let (show_leaked, now) = (cx.session.settings.show_leaked, now());
        let ordered = watching::ordered(entries, show_leaked).into_iter().map(|i| entries[i].clone()).collect();
        // the cursor on top stays there, on the new episodes
        results.update(ordered, |e| watching::label(e, show_leaked, now).into(), |a, b| a.anime.id == b.anime.id);
        let unwatched = entries.iter().filter(|e| e.unwatched(show_leaked) > 0).count();
        results.title = if entries.is_empty() {
            String::new()
        } else {
            tr!("With unwatched episodes: {new} of {total}", new = unwatched, total = entries.len())
        };
    }

    // --- notifications -------------------------------------------------------

    fn load_feed(&mut self, cx: &mut Cx, force: bool) {
        let tab = &mut self.feed;
        // this load replaces the planned one: one retry at a time, however often F5 is pressed
        tab.retry.cancel();
        if !cx.session.mal().logged_in() {
            tab.results.empty_text = t(LOG_IN).into();
            tab.results.loading = false;
            (tab.feed, tab.unread) = (None, 0);
            tab.results.title.clear();
            tab.results.clear();
            return;
        }
        let feed = tab.feed.get_or_insert_with(|| Arc::new(Feed::new())).clone();
        // the first load asks MAL about every title of the list: show the progress, keep the old items
        tab.results.loading = tab.results.is_empty();
        let progress = cx.reporter(|home: &mut Self, _, (done, total): (usize, usize)| {
            if done < total {
                home.feed.results.title =
                    tr!("Checking related titles: {done} of {total}…", done = done, total = total);
            }
        });
        let client = cx.session.mal().clone();
        let request = async move { feed.load(&client, force, move |done, total| progress((done, total))).await };
        cx.spawn(&mut tab.task, request, |home: &mut Self, cx, result| {
            let tab = &mut home.feed;
            tab.results.loading = false;
            let items = match result {
                Ok(items) => items,
                Err(e) => {
                    log::warn!("the notifications are not loaded: {e}");
                    tab.results.title.clear();
                    if home.tab == Tab::Feed {
                        cx.error(e.to_string());
                    }
                    return;
                }
            };
            tab.loaded = true;
            let Some(feed) = &tab.feed else { return };
            tab.results.empty_text = if feed.incomplete().is_some() {
                t("MyAnimeList limits requests: the rest will be checked in a few minutes").into()
            } else {
                t("No new related titles").into()
            };
            if feed.limited() {
                // MAL lifts the limit in a few minutes: go on from where the check stopped
                let wait = tokio::time::sleep(RETRY_AFTER);
                cx.spawn(&mut tab.retry, wait, |home: &mut Self, cx, ()| home.load_feed(cx, false));
            }
            home.show_feed(items);
        });
    }

    fn show_feed(&mut self, items: Vec<FeedItem>) {
        let tab = &mut self.feed;
        let Some(feed) = &tab.feed else { return };
        tab.unread = items.iter().filter(|i| feed.is_unread(i)).count();
        let mut parts = Vec::new();
        if !items.is_empty() {
            parts.push(tr!(
                "Related titles not in your list: {total} · new: {unread}",
                total = items.len(),
                unread = tab.unread,
            ));
        }
        if let Some((checked, total)) = feed.incomplete() {
            parts.push(tr!(
                "checked {checked} of {total}, the rest in a few minutes",
                checked = checked,
                total = total,
            ));
        }
        tab.results.title = parts.join(" · ");
        let same = |a: &FeedItem, b: &FeedItem| a.anime.id == b.anime.id;
        tab.results.update(items, |i| feed_label(i, feed.is_unread(i)).into(), same);
    }

    /// Show the list without the title, the cursor stays in its place.
    fn feed_without(&mut self, id: i64) {
        let list = &self.feed.results;
        let place = list.highlighted();
        let items = list.items.iter().filter(|i| i.anime.id != id).cloned().collect();
        self.show_feed(items);
        self.feed.results.highlight(place);
    }

    fn feed_command(&mut self, cx: &mut Cx, code: KeyCode) -> bool {
        let current = self.feed.results.current().map(|item| item.anime.id);
        match (code, current) {
            (KeyCode::Char('a'), Some(id)) => {
                let client = cx.session.mal().clone();
                let update = async move { mal::plan_to_watch(&client, id).await };
                cx.mal_update_here(update, |home: &mut Self, cx, result| match result {
                    Ok((anime, added)) => {
                        // in the list now: not a notification anymore
                        home.feed_without(anime.id);
                        cx.notify(mal::planned_message(&anime, added));
                    }
                    Err(e) => cx.error(e.to_string()),
                });
            }
            (KeyCode::Char('d') | KeyCode::Delete, Some(id)) => {
                if let Some(feed) = &self.feed.feed {
                    feed.hide(id);
                }
                self.feed_without(id);
            }
            (KeyCode::Char('c'), _) => {
                if let Some(feed) = &self.feed.feed {
                    feed.mark_read();
                    self.show_feed(self.feed.results.items.clone());
                }
            }
            (KeyCode::Char('a' | 'd') | KeyCode::Delete, None) => {}
            _ => return false,
        }
        true
    }

    // --- history -------------------------------------------------------------

    fn reload_history(&mut self) {
        let place = self.history.highlighted();
        let (released, now) = (ongoing_state::releases(), now());
        self.history.set(history::load(), |(entry, _)| {
            let key = (history::entry_extractor(entry).to_string(), history::entry_key(entry));
            history_label(entry, released.get(&key), now).into()
        });
        self.history.highlight(place);
    }

    fn open_history(&mut self, cx: &mut Cx, index: usize) {
        let Some((entry, item)) = self.history.items.get(index).cloned() else { return };
        let Some(extractor) = extractors::get(history::entry_extractor(&entry)) else { return };
        let has_source = entry.get("source").and_then(|s| s.as_array()).is_some_and(|s| !s.is_empty());
        let time = entry_time(&entry).filter(|_| has_source);
        let Some(time) = time else { return open_title(cx, item, extractor, None) };
        let episode = history::entry_episode(&entry).to_string();
        let question = tr!("Continue «{episode}» from {time}?", episode = episode, time = format_time(time));
        let done = cx.callback(move |_: &mut Self, cx, resume| {
            if resume == Some(true) {
                let title = (extractor.name().to_string(), history::entry_key(&entry));
                let run = |playback: crate::tui::playback::Playback| async move {
                    playback.resume(entry).await.map(|()| None)
                };
                cx.play(title, format!("▶ {episode}"), 1, run);
            } else {
                open_title(cx, item, extractor, None);
            }
        });
        cx.open(ConfirmDialog::new(question, t("Continue"), t("To episodes"), done));
    }

    // --- events --------------------------------------------------------------

    fn list_key(&mut self, key: Key) -> ListEvent {
        match self.tab {
            Tab::Search => self.search.results.key(key),
            Tab::Ongoing => self.ongoing.results.key(key),
            Tab::Watching => self.watching.results.key(key),
            Tab::History => self.history.key(key),
            Tab::Mal => self.mal.results.key(key),
            Tab::Feed => self.feed.results.key(key),
        }
    }

    fn list_mouse(&mut self, mouse: Mouse) -> ListEvent {
        match self.tab {
            Tab::Search => self.search.results.mouse(mouse),
            Tab::Ongoing => self.ongoing.results.mouse(mouse),
            Tab::Watching => self.watching.results.mouse(mouse),
            Tab::History => self.history.mouse(mouse),
            Tab::Mal => self.mal.results.mouse(mouse),
            Tab::Feed => self.feed.results.mouse(mouse),
        }
    }

    fn list_event(&mut self, cx: &mut Cx, event: ListEvent) {
        match event {
            ListEvent::Edge(direction) => self.list_edge(cx, direction),
            ListEvent::Chosen(index) => self.open(cx, index),
            ListEvent::Handled | ListEvent::Ignored => {}
        }
    }

    fn open(&mut self, cx: &mut Cx, index: usize) {
        match self.tab {
            Tab::Search => {
                let Some(extractor) = self.search.extractor else { return };
                let item = self.search.results.items[index].clone();
                let hint = self.take_hint(&item, extractor.name());
                open_title(cx, item, extractor, hint);
            }
            Tab::Ongoing => {
                let Some(extractor) = self.ongoing.extractor else { return };
                open_title(cx, self.ongoing.results.items[index].clone(), extractor, None);
            }
            Tab::Watching => {
                let entry = &self.watching.results.items[index];
                match entry.site.clone() {
                    Some((item, extractor)) => open_title(cx, item, extractor, None),
                    None => {
                        let anime = entry.anime.clone();
                        cx.defer(|app| app.open_mal_anime(anime));
                    }
                }
            }
            Tab::History => self.open_history(cx, index),
            Tab::Mal => {
                let anime = self.mal.results.items[index].clone();
                cx.defer(|app| app.open_mal_anime(anime));
            }
            Tab::Feed => {
                let anime = self.feed.results.items[index].anime.clone();
                cx.defer(|app| app.open_mal_anime(anime));
            }
        }
    }

    fn filter_event(&mut self, cx: &mut Cx, event: SelectEvent) {
        if event != SelectEvent::Changed {
            return;
        }
        if self.tab == Tab::Mal {
            self.load_mal(cx);
            return;
        }
        let filter = self.ongoing.filter.value().copied().unwrap_or("all");
        cx.session.settings.ongoing_filter = filter.into();
        cx.save_settings();
        if self.ongoing.extractor.is_some() {
            self.show_ongoing();
        }
    }

    /// The input with the focus.
    fn input(&mut self) -> Option<&mut Input> {
        match (self.tab, self.focus) {
            (Tab::Search, Focus::Top) => Some(&mut self.search.query),
            (Tab::Mal, Focus::MalQuery) => Some(&mut self.mal.query),
            _ => None,
        }
    }

    fn input_event(&mut self, cx: &mut Cx, event: InputEvent) {
        match (event, self.tab) {
            (InputEvent::Submitted, Tab::Search) => {
                let query = self.search.query.value().trim().to_string();
                if !query.is_empty() {
                    self.search(cx, query, None);
                }
            }
            (InputEvent::Submitted, _) => self.focus = Focus::List,
            (InputEvent::Changed, Tab::Mal) if self.mal.loaded => self.show_mal(cx),
            _ => {}
        }
    }

    /// The filter of the shown tab.
    fn filter(&mut self) -> Option<&mut Select<&'static str>> {
        match self.tab {
            Tab::Ongoing => Some(&mut self.ongoing.filter),
            Tab::Mal => Some(&mut self.mal.filter),
            _ => None,
        }
    }

    // --- drawing -------------------------------------------------------------

    fn draw_tabs(&mut self, canvas: &mut Canvas, mut area: Rect) {
        let (labels, line) = (take(&mut area, 1), take(&mut area, 1));
        canvas.text(line, &"─".repeat(line.width.into()), Style::new().fg(role::BORDER));
        self.tab_areas.clear();
        let mut x = labels.x + 1;
        for (tab, name) in TABS {
            let mut label = t(name).to_string();
            if tab == Tab::Feed && self.feed.unread > 0 {
                label = format!("{label} ({})", self.feed.unread);
            }
            let width = (label.width() as u16 + 2).min(labels.right().saturating_sub(x));
            if width < 3 {
                break;
            }
            let place = Rect { x, width, ..labels };
            let text = Rect { x: x + 1, width: width - 1, ..labels };
            if tab == self.tab {
                let style = if self.focus == Focus::Tabs {
                    BOLD.fg(role::CURSOR).bg(role::PRIMARY)
                } else {
                    BOLD.fg(role::TEXT_ACCENT)
                };
                canvas.buf.set_style(place, style);
                canvas.text(text, &label, style);
                canvas.text(Rect { y: line.y, ..place }, &"━".repeat(width.into()), Style::new().fg(role::ACCENT));
            } else {
                canvas.text(text, &label, DIM);
            }
            self.tab_areas.push((place, tab));
            x += width + 1;
        }
    }
}

fn open_title(cx: &mut Cx, item: Item, extractor: &'static dyn Extractor, hint: Option<MalAnime>) {
    let page = AnimeScreen::new(cx, item, extractor, hint);
    cx.open(page);
}

impl Screen for HomeScreen {
    fn is_dialog(&self) -> bool {
        false
    }

    fn title(&self, cx: &Cx) -> String {
        cx.session.settings.extractor_name.clone()
    }

    fn opened(&mut self, cx: &mut Cx) {
        if let Some(query) = self.start.query.take() {
            self.search.query.set(&query);
            self.search(cx, query, None);
        } else if self.start.ongoing {
            self.show_tab(cx, Tab::Ongoing);
        }
        if cx.session.mal().logged_in() {
            self.load_feed(cx, false);
        }
    }

    fn resumed(&mut self, cx: &mut Cx) {
        // the lists could be changed on the title page
        (self.mal.loaded, self.watching.loaded, self.feed.loaded) = (false, false, false);
        match self.tab {
            Tab::History => self.reload_history(),
            Tab::Mal => self.load_mal(cx),
            Tab::Watching => self.load_watching(cx, false),
            Tab::Feed => self.load_feed(cx, false),
            Tab::Ongoing if self.ongoing.extractor.is_some() => self.show_ongoing(),
            Tab::Ongoing | Tab::Search => {}
        }
    }

    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        let mut bindings = Vec::new();
        match self.tab {
            Tab::History => bindings.push(binding('d', "d", "Delete from history")),
            Tab::Feed => {
                bindings.push(binding('a', "a", "To Plan to Watch"));
                bindings.push(binding('d', "d", "Hide"));
                bindings.push(binding('c', "c", "Mark all as read"));
            }
            Tab::Mal => bindings.push(binding('f', "f", "Find")),
            _ => {}
        }
        bindings.extend([
            binding('/', "/", "Search"),
            binding('o', "o", "Ongoing"),
            binding('w', "w", "Watching"),
            binding('h', "h", "History"),
            binding('m', "m", "MyAnimeList"),
            binding('n', "n", "Notifications"),
            binding('p', "p", "Profile"),
            binding('r', "r", "Refresh"),
        ]);
        bindings
    }

    fn draw(&mut self, _cx: &Cx, canvas: &mut Canvas, area: Rect) {
        let mut rest = area;
        let tabs = take(&mut rest, 2);
        self.draw_tabs(canvas, tabs);
        rest = Rect { x: rest.x + 1, width: rest.width.saturating_sub(2), ..rest };
        let focus = self.focus;
        let (top, list) = (focus == Focus::Top, focus == Focus::List);
        match self.tab {
            Tab::Search => {
                self.search.query.draw(canvas, take(&mut rest, 3), top);
                self.search.results.draw(canvas, rest, list);
            }
            Tab::Ongoing => {
                let row = take(&mut rest, 3);
                self.ongoing.filter.draw(canvas, Rect { width: row.width.min(30), ..row }, top);
                self.ongoing.results.draw(canvas, rest, list);
            }
            Tab::Watching => self.watching.results.draw(canvas, rest, list),
            Tab::History => self.history.draw(canvas, rest, list),
            Tab::Mal => {
                let row = take(&mut rest, 3);
                let filter = Rect { width: row.width.min(26), ..row };
                self.mal.filter.draw(canvas, filter, top);
                let button = self.mal.random.width();
                let query_width = row.width.saturating_sub(filter.width + button + 2);
                let query = Rect { x: filter.right() + 1, width: query_width, ..row };
                self.mal.query.draw(canvas, query, focus == Focus::MalQuery);
                let middle = Rect { y: row.y + 1, height: row.height.min(1), ..row };
                self.mal.random.draw(canvas, query.right() + 1, middle, focus == Focus::Random);
                self.mal.results.draw(canvas, rest, list);
            }
            Tab::Feed => self.feed.results.draw(canvas, rest, list),
        }
        if let Some(filter) = self.filter() {
            filter.draw_list(canvas, area);
        }
    }

    fn key(&mut self, cx: &mut Cx, key: Key) -> bool {
        let code = key.command();
        if let Some(filter) = self.filter().filter(|f| f.is_open()) {
            let event = filter.key(key);
            self.filter_event(cx, event);
            return true;
        }
        let in_mal = self.tab == Tab::Mal;
        if let Some(input) = self.input() {
            if code == KeyCode::Esc && in_mal {
                // the second Esc goes back to the list
                if input.value().is_empty() {
                    self.focus = Focus::List;
                } else {
                    input.set("");
                    self.input_event(cx, InputEvent::Changed);
                }
                return true;
            }
            let event = input.key(key);
            if event != InputEvent::Ignored {
                self.input_event(cx, event);
                return true;
            }
        }
        match (code, self.focus) {
            (KeyCode::Tab, _) => self.step_focus(true),
            (KeyCode::BackTab, _) => self.step_focus(false),
            (KeyCode::Left, Focus::Tabs) => self.step_tab(cx, false),
            (KeyCode::Right, Focus::Tabs) => self.step_tab(cx, true),
            (KeyCode::Down | KeyCode::Enter, Focus::Tabs) => {
                let to_results = self.tab != Tab::Search || !self.search.results.is_empty();
                self.focus = if to_results { Focus::List } else { Focus::Top };
            }
            (KeyCode::Up, Focus::Top | Focus::MalQuery | Focus::Random) => self.focus = Focus::Tabs,
            (KeyCode::Down, Focus::Top | Focus::MalQuery | Focus::Random) => {
                if self.tab != Tab::Search || !self.search.results.is_empty() {
                    self.focus = Focus::List;
                }
            }
            (KeyCode::Right, Focus::Top) => self.step_focus(true),
            (KeyCode::Left, Focus::Random) => self.step_focus(false),
            (_, Focus::Random) if self.mal.random.pressed(key) => self.random(cx),
            (_, Focus::Top) if matches!(code, KeyCode::Enter | KeyCode::Char(' ')) => {
                if let Some(filter) = self.filter() {
                    filter.show();
                }
            }
            (_, Focus::List) => {
                let event = self.list_key(key);
                if event == ListEvent::Ignored {
                    return self.command(cx, key);
                }
                self.list_event(cx, event);
            }
            _ => return self.command(cx, key),
        }
        true
    }

    fn command(&mut self, cx: &mut Cx, key: Key) -> bool {
        let code = key.command();
        match (code, self.tab) {
            (KeyCode::Char('/'), _) => self.show_tab(cx, Tab::Search),
            (KeyCode::Char('o'), _) => self.show_tab(cx, Tab::Ongoing),
            (KeyCode::Char('w'), _) => self.show_tab(cx, Tab::Watching),
            (KeyCode::Char('h'), _) => self.show_tab(cx, Tab::History),
            (KeyCode::Char('m'), _) => self.show_tab(cx, Tab::Mal),
            (KeyCode::Char('n'), _) => self.show_tab(cx, Tab::Feed),
            (KeyCode::Char('r') | KeyCode::F(5), _) => self.refresh(cx),
            (KeyCode::Char('f'), Tab::Mal) => self.focus = Focus::MalQuery,
            (KeyCode::Char('p'), _) => {
                let client = cx.session.mal();
                if client.logged_in() {
                    cx.open(ProfileScreen::new(client.username()));
                } else {
                    cx.warn(t(LOG_IN));
                }
            }
            (KeyCode::Char('d') | KeyCode::Delete, Tab::History) => {
                if let Some((entry, _)) = self.history.current() {
                    history::delete(entry);
                    self.reload_history();
                }
            }
            (_, Tab::Feed) => return self.feed_command(cx, code),
            _ => return false,
        }
        true
    }

    fn mouse(&mut self, cx: &mut Cx, mouse: Mouse) {
        if let Some(filter) = self.filter() {
            let was_open = filter.is_open();
            let event = filter.mouse(mouse);
            if event != SelectEvent::Ignored {
                if !was_open {
                    self.focus = Focus::Top;
                }
                self.filter_event(cx, event);
                return;
            }
        }
        if let Some((_, tab)) = self.tab_areas.iter().find(|(area, _)| mouse.clicked(*area)) {
            self.show_tab(cx, *tab);
        } else if self.tab == Tab::Search && self.search.query.mouse(mouse) {
            self.focus = Focus::Top;
        } else if self.tab == Tab::Mal && self.mal.query.mouse(mouse) {
            self.focus = Focus::MalQuery;
        } else if self.tab == Tab::Mal && self.mal.random.clicked(mouse) {
            self.random(cx);
        } else {
            let event = self.list_mouse(mouse);
            if matches!(event, ListEvent::Chosen(_)) {
                self.focus = Focus::List;
            }
            self.list_event(cx, event);
        }
    }

    fn paste(&mut self, cx: &mut Cx, text: &str) {
        if let Some(event) = self.input().map(|input| input.insert(text)) {
            self.input_event(cx, event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::http::test_server::{answer, serve};
    use crate::common::model::Source;
    use crate::extractors::fake;
    use crate::tui::app::tests::TestApp;
    use crate::tui::session::Settings;

    #[test]
    fn times() {
        assert_eq!((format_time(65), format_time(3725)), ("01:05".into(), "1:02:05".into()));
    }

    #[tokio::test]
    async fn search_and_open() {
        let mut test = TestApp::new(Start { query: Some("Show".into()), ongoing: false });
        let screen = test.wait("Results: 2").await;
        assert!(screen.contains("anihub — fake") && screen.contains("Show 2"), "{screen}");
        test.press("down enter");
        let screen = test.wait("Episode 6").await;
        assert!(screen.contains("anihub — Show 2 · fake"), "{screen}");
        test.press("esc /");
        test.app.with_home(|home, _| home.search.query.set(""));
        test.type_text("none");
        test.press("enter");
        test.wait("Nothing found for «none»").await;
        // the failure is told, the shown results stay
        test.app.with_home(|home, _| home.search.query.set("error"));
        test.press("enter");
        test.wait("Search error: the site is down").await;
    }

    #[tokio::test]
    async fn ongoing_filter_is_saved() {
        let mut test = TestApp::new(Start { query: None, ongoing: true });
        let screen = test.wait("Airing: 2 · Announced: 1").await;
        assert!(screen.contains("Another") && !screen.contains("Soon"), "{screen}");
        test.press("up enter down enter");
        let screen = test.screen();
        assert!(screen.contains("ANNOUNCED  Soon") && !screen.contains("Another"), "{screen}");
        assert_eq!(Settings::load(true).ongoing_filter, "announced");
    }

    #[tokio::test]
    async fn tabs_by_arrows_and_clicks() {
        let mut test = TestApp::new(Start::default());
        test.press("up right right");
        assert!(test.screen().contains("Log in to MyAnimeList"));
        test.press("right");
        assert!(test.screen().contains("History is empty"));
        test.click("Ongoing");
        test.wait("Airing: 2").await;
        // letters go to the input, a click on the footer does not
        test.press("/ o");
        assert!(test.app_query() == "o");
        test.click("h History");
        assert!(test.screen().contains("History is empty"));
        test.press("p");
        assert!(test.screen().contains("Log in to MyAnimeList in settings"));
    }

    impl TestApp {
        fn app_query(&mut self) -> String {
            let mut query = String::new();
            self.app.with_home(|home, _| query = home.search.query.value().into());
            query
        }
    }

    #[tokio::test]
    async fn history_is_shown_and_deleted() {
        for (title, time) in [("A", 0), ("B", 125)] {
            history::save(&fake::item(title), "fake", Some(("B - 1", &Source::new("Dub", "https://dub.test/1"), 1)));
            history::update_last("time", time.into());
        }
        let mut test = TestApp::new(Start::default());
        test.press("up right right right down enter");
        let screen = test.screen();
        assert!(screen.contains("fake · B - 1 · 02:05") && screen.contains("Continue «B - 1» from 02:05?"), "{screen}");
        test.press("n");
        test.wait("Episode 6").await;
        test.press("esc d");
        assert!(!test.screen().contains("02:05"));
        assert_eq!(history::read().len(), 1);
    }

    /// MyAnimeList with two titles in Watching.
    async fn mal() -> String {
        serve(|head, body| {
            let node = |id: i64, title: &str| {
                format!(
                    r#"{{"id": {id}, "title": "{title}", "num_episodes": 12, "media_type": "tv",
                        "my_list_status": {{"status": "watching", "num_episodes_watched": 2, "score": 0}}}}"#
                )
            };
            let show = node(1, "Show");
            if head.starts_with("PATCH") {
                let status = if body.contains("completed") { "completed" } else { "watching" };
                return answer(
                    "200 OK",
                    "",
                    &format!(r#"{{"status": "{status}", "num_episodes_watched": 3, "score": 0}}"#),
                );
            }
            if head.contains("/animelist") {
                let status = r#"{"status": "watching", "num_episodes_watched": 2, "score": 0}"#;
                let entries = [show, node(2, "Доктор: Stone")]
                    .map(|n| format!(r#"{{"node": {n}, "list_status": {status}}}"#))
                    .join(",");
                return answer("200 OK", "", &format!(r#"{{"data": [{entries}]}}"#));
            }
            if head.contains("/anime?q=") {
                return answer("200 OK", "", &format!(r#"{{"data": [{{"node": {show}}}]}}"#));
            }
            answer("200 OK", "", &show)
        })
        .await
    }

    #[tokio::test]
    async fn mal_list_watching_and_links() {
        let mut test = TestApp::new(Start::default());
        test.app.cx.session.use_mal(crate::common::mal::tests::client(&mal().await));
        test.press("up right right right right down");
        test.wait("Доктор: Stone · 2/12 ep. · TV").await;
        test.press("f");
        test.type_text("доктор stone");
        let screen = test.screen();
        assert!(screen.contains("1 of 2") && !screen.contains("Show · 2/12"), "{screen}");
        test.press("esc esc");
        // not linked: searched on the site, the opened result is linked
        test.press("enter");
        test.wait("Results: 2").await;
        assert!(test.screen().contains("Pick «Show» in the search results"));
        test.press("enter");
        test.wait("Episode 6").await;
        test.wait("★ Rate").await;
        assert_eq!(mal_links::mal_id(&mal_links::get("fake", "/Show").unwrap()), Some(1));
        test.press("esc w");
        let screen = test.wait("With unwatched episodes: 1 of 2").await;
        assert!(screen.contains("Show · 2/12 ep. · unwatched: 4") || screen.contains("unwatched: 4"), "{screen}");
        test.press("enter");
        test.wait("anihub — Show · fake").await;
    }
}
