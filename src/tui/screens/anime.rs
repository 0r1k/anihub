//! The title page: pick episodes, then a dub and a player, then play.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::KeyCode;
use futures::FutureExt;
use ratatui::layout::Rect;
use ratatui::text::Span;

use super::dialogs::ConfirmDialog;
use super::mal_dialogs::{EpisodesDialog, MalSearchDialog, ScoreDialog};
use super::sites::{SiteRow, SiteSearches, SitesDialog};
use crate::common::episodes::split_leaked;
use crate::common::history::item_key;
use crate::common::mal::{ListUpdate, MalAnime, STATUSES};
use crate::common::mal_links;
use crate::common::model::{Anime, Episode, Item};
use crate::common::utils::netloc;
use crate::extractors::{self, Extractor};
use crate::tui::app::{Binding, Cx, Screen, Severity, Task, binding, escape, run_all};
use crate::tui::i18n::{t, tr};
use crate::tui::label::{BOLD, DIM, ITALIC, Label, PLAIN};
use crate::tui::playback::{BatchResult, Playback, Title, episode_title, max_quality, player_name, source_key};
use crate::tui::posters::{Poster, resolve_url};
use crate::tui::subtitles::{
    self, Choice, ForeignTitle, Search, SearchState, find_titles, foreign_subtitles, is_subtitles,
};
use crate::tui::widgets::{
    Button, Canvas, Direction, EpisodeEvent, EpisodeList, Input, InputEvent, ItemList, Key, ListEvent, Mouse,
    MouseKind, Row, Select, SelectEvent, columns, take, wrap,
};
use crate::tui::{mal, selection};

/// The quality column: parallel requests to the players and the wait for one of them.
const QUALITY_CONCURRENCY: usize = 4;
const QUALITY_TIMEOUT: Duration = Duration::from_secs(25);
/// The poster is hidden on narrower terminals.
pub const WIDE: u16 = 110;
const INFO_HEIGHT: usize = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    Status,
    /// A button of the MyAnimeList bar.
    Button(usize),
    Range,
    Episodes,
    Sources,
}

/// The buttons of the MyAnimeList bar.
const SCORE: usize = 0;
const WATCHED: usize = 1;
const LINK: usize = 2;
const REMOVE: usize = 3;

pub struct AnimeScreen {
    item: Item,
    extractor: &'static dyn Extractor,
    anime: Option<Anime>,
    focus: Focus,
    info_scroll: usize,
    info_area: Rect,

    /// All episodes of the site; the shown ones and the hidden leaked ones.
    all_episodes: Vec<Episode>,
    episodes: Vec<Episode>,
    leaked: Vec<Episode>,
    episode_list: EpisodeList,
    range: Input,
    range_shown: bool,
    anime_task: Task,

    /// The episodes the shown sources are for.
    chosen: Vec<Episode>,
    sources: ItemList<Choice>,
    sources_task: Task,
    /// The best quality by the key of the source: missing - loading, None - the player gave no video.
    qualities: HashMap<String, Option<i64>>,
    qualities_task: Task,

    /// Chosen in the MyAnimeList tab before searching the title on the site.
    mal_hint: Option<MalAnime>,
    mal: Option<MalAnime>,
    mal_titles: Vec<String>,
    mal_label: String,
    mal_status: Select<String>,
    mal_buttons: [Button; 4],
    mal_task: Task,

    poster: Poster,
    poster_task: Task,

    /// The search of the title on other sites, once for `t` and `o` (None: not started yet).
    sites: Option<Rc<RefCell<SiteSearches>>>,
    sites_ready: bool,
    sites_task: Task,
    players_tasks: Vec<Task>,
    /// `t` waits for the sites.
    want_subtitles: bool,
    /// The sites whose subtitles are added to the sources (None: `t` not pressed yet).
    foreign: Option<Vec<Arc<ForeignTitle>>>,
}

fn choice_site(choice: &Choice, own: &'static dyn Extractor) -> &'static dyn Extractor {
    choice.site.as_ref().map_or(own, |site| site.extractor)
}

fn source_label(choice: &Choice) -> Label {
    let mut label = Label::default();
    if is_subtitles(&choice.source) {
        label = label.badge(t("SUB"));
    }
    label = label.add(&choice.source.title, PLAIN);
    if let Some(site) = &choice.site {
        label = label.add(format!(" · {} «{}»", site.extractor.name(), site.item.title), ITALIC);
    }
    let host = netloc(&choice.source.url);
    if host.is_empty() { label } else { label.add(format!(" · {host}"), DIM) }
}

impl AnimeScreen {
    pub fn new(cx: &Cx, item: Item, extractor: &'static dyn Extractor, mal_hint: Option<MalAnime>) -> Self {
        let statuses = STATUSES.iter().map(|(status, label)| (t(label).to_string(), status.to_string())).collect();
        let mut mal_status = Select::new(statuses, &String::new());
        mal_status.prompt = t("Not in list").into();
        let buttons = [("★ ", "Rate", "g"), ("", "Episodes", "e"), ("", "Link", "l"), ("", "Remove", "D")];
        let mut screen = Self {
            item,
            extractor,
            anime: None,
            focus: Focus::Episodes,
            info_scroll: 0,
            info_area: Rect::default(),
            all_episodes: Vec::new(),
            episodes: Vec::new(),
            leaked: Vec::new(),
            episode_list: EpisodeList::new(t("Empty")),
            range: Input::new("", t("Episodes: 1-12 or 1 3 5-7, Enter to mark")),
            range_shown: false,
            anime_task: Task::default(),
            chosen: Vec::new(),
            sources: ItemList::new(t("Select an episode on the left")),
            sources_task: Task::default(),
            qualities: HashMap::new(),
            qualities_task: Task::default(),
            mal_hint,
            mal: None,
            mal_titles: Vec::new(),
            mal_label: String::new(),
            mal_status,
            mal_buttons: buttons.map(|(icon, label, key)| Button::new(format!("{icon}{} ({key})", t(label)))),
            mal_task: Task::default(),
            poster: Poster::default(),
            poster_task: Task::default(),
            sites: None,
            sites_ready: false,
            sites_task: Task::default(),
            players_tasks: Vec::new(),
            want_subtitles: false,
            foreign: None,
        };
        screen.sources.title = t("Dub / player").into();
        screen.episode_list.list.subtitle = t("Space to mark, Enter to choose").into();
        screen.show_episodes(cx);
        screen
    }

    /// The page of the title with this `history::item_key`.
    pub fn is_title(&self, extractor: &str, key: &str) -> bool {
        self.extractor.name() == extractor && item_key(&self.item) == key
    }

    pub fn mal_id(&self) -> Option<i64> {
        self.mal.as_ref().map(|m| m.id)
    }

    pub fn settings_changed(&mut self, cx: &Cx) {
        self.show_episodes(cx);
        self.label_sources(cx);
    }

    // --- episodes ------------------------------------------------------------

    fn load_anime(&mut self, cx: &mut Cx, refresh: bool) {
        self.episode_list.list.loading = true;
        let (http, extractor, item) = (cx.session.http().clone(), self.extractor, self.item.clone());
        let request = async move {
            let anime = extractor.anime(&http, &item).await?;
            let episodes = extractor.episodes(&http, &anime).await?;
            anyhow::Ok((anime, episodes))
        };
        cx.spawn(&mut self.anime_task, request, move |page: &mut Self, cx, result| {
            page.episode_list.list.loading = false;
            let (anime, episodes) = match result {
                Ok(result) => result,
                Err(e) => {
                    log::warn!("the title {:?} of {} is not loaded: {e:#}", page.item.title, extractor.name());
                    cx.error(tr!("Failed to load the title: {error}", error = format!("{e:#}")));
                    return;
                }
            };
            page.anime = Some(anime);
            page.all_episodes = episodes;
            let before = page.episodes.len();
            page.show_episodes(cx);
            if !refresh {
                if cx.session.mal().logged_in() {
                    // the poster is chosen after the MAL entry is resolved
                    page.load_mal(cx);
                } else {
                    page.update_poster(cx);
                }
            }
            if page.episodes.is_empty() {
                cx.warn(t("No episodes available"));
            } else if refresh {
                let new = page.episodes.len().saturating_sub(before);
                cx.notify(if new > 0 {
                    tr!("New episodes: {count}", count = new)
                } else {
                    t("No new episodes").into()
                });
            }
        });
    }

    /// MAL keeps only the watched count: episodes up to it are watched.
    fn is_watched(&self, episode: &Episode) -> bool {
        self.mal.as_ref().and_then(|m| m.list_status.as_ref()).is_some_and(|status| {
            (status.status == "completed" && !status.is_rewatching)
                || (1..=status.num_episodes_watched).contains(&episode.ordinal)
        })
    }

    /// Fill the list; marks, the cursor and the chosen episodes follow the episode numbers.
    ///
    /// Leaked episodes are hidden unless the setting shows them or the title is finished on MyAnimeList: it has
    /// nothing to leak.
    fn show_episodes(&mut self, cx: &Cx) {
        let everything = cx.session.settings.show_leaked || self.mal.as_ref().is_some_and(MalAnime::finished);
        let (shown, leaked) =
            if everything { (self.all_episodes.clone(), Vec::new()) } else { split_leaked(&self.all_episodes) };
        let old = std::mem::replace(&mut self.episodes, shown);
        self.leaked = leaked;
        let list = &mut self.episode_list;
        let place = list.list.highlighted();
        let marked: BTreeSet<i64> = list.marked.iter().filter_map(|i| Some(old.get(*i)?.ordinal)).collect();
        let positions = |is: &dyn Fn(&Episode) -> bool| -> BTreeSet<usize> {
            self.episodes.iter().enumerate().filter(|(_, e)| is(e)).map(|(i, _)| i).collect()
        };
        let marked = positions(&|e| marked.contains(&e.ordinal));
        let watched = positions(&|e| self.is_watched(e));
        let titles = self.episodes.iter().map(|e| {
            let title = e.title.trim();
            format!("{:>4}. {}", e.ordinal, if title.is_empty() { t("Episode") } else { title })
        });
        self.episode_list.set(titles.collect(), marked, watched);
        let current = old.get(place).and_then(|old| self.episodes.iter().position(|e| e.ordinal == old.ordinal));
        self.episode_list.list.highlight(current.unwrap_or(place));
        // a refresh gives new objects with the same numbers
        let chosen = std::mem::take(&mut self.chosen);
        self.chosen = chosen.iter().filter_map(|old| self.fresh(old)).collect();
        self.update_counter();
    }

    fn fresh(&self, old: &Episode) -> Option<Episode> {
        let same = |e: &&Episode| e.ordinal == old.ordinal;
        let exact = self.episodes.iter().filter(same).find(|e| e.title == old.title);
        exact.or_else(|| self.episodes.iter().find(same)).cloned()
    }

    fn update_counter(&mut self) {
        let list = &mut self.episode_list;
        let mut parts = vec![t("Episodes").to_string()];
        if !list.watched.is_empty() {
            parts.push(tr!("watched {count}", count = list.watched.len()));
        }
        if !list.marked.is_empty() {
            parts.push(tr!("marked {count}", count = list.marked.len()));
        }
        if !self.leaked.is_empty() {
            let mut numbers: Vec<i64> = self.leaked.iter().map(|e| e.ordinal).collect();
            numbers.sort_unstable();
            let numbers: Vec<String> = numbers.iter().map(ToString::to_string).collect();
            parts.push(tr!("leak hidden: {episodes} (F2)", episodes = numbers.join(", ")));
        }
        list.list.title = parts.join(" · ");
    }

    fn episode_event(&mut self, cx: &mut Cx, event: EpisodeEvent) {
        match event {
            EpisodeEvent::Marked => self.update_counter(),
            EpisodeEvent::Chosen(indices) => {
                self.load_sources(cx, indices.iter().filter_map(|i| self.episodes.get(*i).cloned()).collect());
            }
            EpisodeEvent::Edge(Direction::Right) => {
                if self.sources.is_empty() {
                    // nothing to show on the right yet: load the sources of the highlighted episode
                    let chosen = self.episode_list.choose();
                    self.episode_event(cx, chosen);
                } else {
                    self.focus = Focus::Sources;
                }
            }
            _ => {}
        }
    }

    fn mark_range(&mut self, cx: &mut Cx) {
        let ordinals: Vec<i64> = self.episodes.iter().map(|e| e.ordinal).collect();
        match selection::parse(self.range.value(), &ordinals) {
            Ok(marked) => {
                self.episode_list.mark(marked);
                self.update_counter();
                self.hide_range();
            }
            Err(e) => cx.error(e),
        }
    }

    fn hide_range(&mut self) {
        self.range_shown = false;
        self.focus = Focus::Episodes;
    }

    // --- sources -------------------------------------------------------------

    fn load_sources(&mut self, cx: &mut Cx, chosen: Vec<Episode>) {
        let Some(first) = chosen.first().cloned() else { return };
        self.sources.loading = true;
        let (http, extractor) = (cx.session.http().clone(), self.extractor);
        let ordinal = first.ordinal;
        let request = async move { extractor.sources(&http, &first).await };
        cx.spawn(&mut self.sources_task, request, move |page: &mut Self, cx, result| {
            page.sources.loading = false;
            let sources = match result {
                Ok(sources) => sources,
                Err(e) => {
                    log::warn!("sources of {} episode {ordinal} failed: {e:#}", extractor.name());
                    cx.error(tr!("Failed to load sources: {error}", error = format!("{e:#}")));
                    return;
                }
            };
            let chosen: Vec<Episode> = chosen.iter().filter_map(|e| page.fresh(e)).collect();
            if chosen.is_empty() {
                return; // the episode is gone after a refresh
            }
            page.chosen = chosen;
            let foreign = page.foreign.clone().unwrap_or_default();
            if !sources.is_empty() {
                page.focus = Focus::Sources;
            } else if foreign.is_empty() {
                cx.warn(t("No sources available"));
            }
            let own: Vec<Choice> = sources.into_iter().map(|source| Choice { source, site: None }).collect();
            page.show_sources(cx, own.clone(), false);
            if foreign.is_empty() {
                return;
            }
            // own sources are shown at once, subtitles from other sites are appended when loaded
            page.sources.subtitle = t("loading subtitles from other sites…").into();
            let http = cx.session.http().clone();
            let request = async move { foreign_subtitles(&http, &foreign, ordinal).await };
            cx.spawn(&mut page.sources_task, request, move |page: &mut Self, cx, found| {
                if own.is_empty() && !found.is_empty() {
                    page.focus = Focus::Sources;
                }
                page.show_sources(cx, [own, found].concat(), true);
            });
        });
    }

    fn show_sources(&mut self, cx: &mut Cx, mut choices: Vec<Choice>, more: bool) {
        if cx.session.settings.subtitles_first {
            // a stable sort: the order of the site inside
            choices.sort_by_key(|c| !is_subtitles(&c.source));
        }
        let Some(first) = self.chosen.first() else { return };
        let mut subtitle = match self.chosen.len() {
            1 => tr!("episode {num}", num = first.ordinal),
            count => tr!("{count} episodes from {num}", count = count, num = first.ordinal),
        };
        if !choices.iter().any(|c| is_subtitles(&c.source)) {
            subtitle = format!("{} · {subtitle}", t("no subtitles: t — search other sites"));
        }
        self.sources.subtitle = subtitle;
        let own = self.extractor;
        let blank = |_: &Choice| Label::default().into();
        if more {
            let key = |c: &Choice| source_key(choice_site(c, own).name(), &c.source);
            self.sources.update(choices, blank, |a, b| key(a) == key(b));
        } else {
            self.sources.set(choices, blank);
        }
        self.label_sources(cx);
        self.load_qualities(cx);
    }

    fn label_sources(&mut self, cx: &Cx) {
        let (qualities, wanted, own) = (&self.qualities, cx.session.settings.quality, self.extractor);
        self.sources.relabel(|choice| {
            let right = match qualities.get(&source_key(choice_site(choice, own).name(), &choice.source)) {
                None => Span::styled("…", DIM),
                Some(None) => Span::styled("—", DIM),
                Some(Some(0)) => Span::styled("?", DIM),
                // below the quality of the settings: the closest one will be played
                Some(Some(quality)) => {
                    Span::styled(format!("{quality}p"), if *quality >= wanted { BOLD } else { PLAIN })
                }
            };
            Row { label: source_label(choice), right: Some(right), enabled: true }
        });
    }

    /// Ask the players of the shown sources for their videos, a few at a time; the labels update as they answer.
    fn load_qualities(&mut self, cx: &mut Cx) {
        let wanted: Vec<_> = self
            .sources
            .items
            .iter()
            .map(|choice| (choice_site(choice, self.extractor), choice.source.clone()))
            .map(|(site, source)| (source_key(site.name(), &source), site, source))
            .filter(|(key, ..)| !self.qualities.contains_key(key))
            .collect();
        let answered = cx.reporter(|page: &mut Self, cx, (key, quality): (String, Option<i64>)| {
            page.qualities.insert(key, quality);
            page.label_sources(cx);
        });
        let (videos, http) = (cx.session.videos.clone(), cx.session.http().clone());
        let requests = wanted.into_iter().map(|(key, site, source)| {
            let (videos, http, answered) = (videos.clone(), http.clone(), answered.clone());
            async move {
                let found = tokio::time::timeout(QUALITY_TIMEOUT, videos.get(&http, site, &source)).await;
                // the player is down or blocked: shown as "—"
                let found = found.ok().and_then(Result::ok).filter(|v| !v.is_empty());
                answered((key, found.map(|v| max_quality(&v))));
            }
            .boxed()
        });
        let requests = run_all(requests.collect(), QUALITY_CONCURRENCY);
        cx.spawn(&mut self.qualities_task, requests, |_: &mut Self, _, ()| {});
    }

    fn play(&mut self, cx: &mut Cx, index: usize) {
        let (Some(anime), Some(choice)) = (self.anime.clone(), self.sources.items.get(index).cloned()) else { return };
        let mut episodes = self.chosen.clone();
        let mut title = Title { item: self.item.clone(), extractor: self.extractor, anime };
        if let Some(site) = &choice.site {
            // play from the other site: its episodes with the same numbers
            episodes = episodes.iter().filter_map(|e| site.episodes.get(&e.ordinal).cloned()).collect();
            title = Title { item: site.item.clone(), extractor: site.extractor, anime: site.anime.clone() };
        }
        // MAL progress belongs to this page's title whatever site plays it
        let page = (self.extractor.name().to_string(), item_key(&self.item));
        let source = choice.source;
        let total = episodes.len();
        if total <= 1 {
            let Some(episode) = episodes.pop() else { return };
            // the site can answer for a while: the player is not started yet
            let status = tr!(
                "{title}: getting the video from {player}…",
                title = episode_title(&title.anime, &episode),
                player = player_name(&source),
            );
            let run =
                |playback: Playback| async move { playback.play_episode(title, episode, source).await.map(|()| None) };
            cx.play(page, status, 1, run);
            return;
        }
        let status = tr!("{title}: loading {count} episodes…", title = title.anime.title, count = total);
        let run = |playback: Playback| async move {
            let dub = source.title.clone();
            let BatchResult { played, stopped } = playback.play_batch(title, episodes, source).await?;
            Ok(if stopped {
                Some((t("Playback stopped").to_string(), Severity::Information))
            } else if played < total {
                let text = tr!(
                    "Played {played} of {total}: «{source}» has no next episodes",
                    played = played,
                    total = total,
                    source = dub,
                );
                Some((text, Severity::Warning))
            } else {
                None
            })
        };
        cx.play(page, status, total, run);
    }

    // --- MyAnimeList ---------------------------------------------------------

    fn load_mal(&mut self, cx: &mut Cx) {
        let Some(anime) = self.anime.clone() else { return };
        self.mal_label = t("MyAnimeList: searching…").into();
        let (client, item, extractor) = (cx.session.mal().clone(), self.item.clone(), self.extractor.name());
        let hint = self.mal_hint.as_ref().map(|m| m.id);
        let request = async move { mal::resolve(&client, &item, extractor, &anime, hint).await };
        cx.spawn(&mut self.mal_task, request, |page: &mut Self, cx, result| match result {
            Ok((found, titles)) => {
                page.mal_titles = titles;
                page.set_mal(cx, found);
            }
            Err(e) => {
                page.mal_label = t("MyAnimeList: error").into();
                cx.error(e.to_string());
                page.update_poster(cx);
            }
        });
    }

    /// Show the MAL entry (None: not linked).
    pub fn set_mal(&mut self, cx: &mut Cx, anime: Option<MalAnime>) {
        self.mal_label = t("Not linked to MyAnimeList: press l to choose").into();
        let status = anime.as_ref().and_then(mal::list_status).map(String::from);
        self.mal_status.set(status.as_ref());
        self.mal_buttons[REMOVE].disabled = status.is_none();
        self.mal = anime;
        if !self.focus_order(cx).contains(&self.focus) {
            self.focus = Focus::Episodes;
        }
        self.show_episodes(cx);
        self.update_poster(cx);
    }

    fn mal_update(&mut self, cx: &mut Cx, update: ListUpdate) {
        let Some(mut anime) = self.mal.clone() else { return };
        let client = cx.session.mal().clone();
        let request = async move {
            let result = client.update(anime.id, &update).await;
            if let Ok(status) = &result {
                anime.list_status = Some(status.clone());
            }
            (anime, result.err())
        };
        cx.mal_update_here(request, |page: &mut Self, cx, (anime, error)| {
            match error {
                Some(e) => cx.error(e.to_string()),
                None => {
                    cx.notify(tr!("MyAnimeList updated: {summary}", summary = mal::describe(&anime, true).plain()));
                }
            }
            // after a failure too: the select goes back
            if page.mal_id() == Some(anime.id) {
                page.set_mal(cx, Some(anime));
            }
        });
    }

    fn status_event(&mut self, cx: &mut Cx, event: SelectEvent) {
        let (SelectEvent::Changed, Some(anime)) = (event, &self.mal) else { return };
        let Some(status) = self.mal_status.value().cloned() else { return };
        if mal::list_status(anime) == Some(status.as_str()) {
            return;
        }
        let mut update = ListUpdate::status(&status);
        // like the site does: completed means all episodes are watched
        if status == "completed" && anime.num_episodes > 0 {
            update.num_watched_episodes = Some(anime.num_episodes);
        }
        self.mal_update(cx, update);
    }

    fn rate(&mut self, cx: &mut Cx) {
        let Some(anime) = &self.mal else { return };
        let current = anime.list_status.as_ref().map_or(0, |s| s.score);
        let done = cx.callback(move |page: &mut Self, cx, score: Option<i64>| {
            let Some(score) = score.filter(|s| *s != current) else { return };
            let in_list = page.mal.as_ref().is_some_and(|m| m.list_status.is_some());
            // a score adds the title to the list: give it a status like the site does
            let status = (!in_list).then(|| "watching".to_string());
            page.mal_update(cx, ListUpdate { score: Some(score), status, ..Default::default() });
        });
        cx.open(ScoreDialog::new(&anime.title, current, done));
    }

    fn edit_watched(&mut self, cx: &mut Cx) {
        let Some(anime) = &self.mal else { return };
        let (current, total) = (mal::watched_count(anime), anime.num_episodes);
        let done = cx.callback(move |page: &mut Self, cx, count: Option<i64>| {
            let (Some(count), Some(anime)) = (count.filter(|c| *c != current), &page.mal) else { return };
            let status = match mal::list_status(anime) {
                _ if total > 0 && count >= total => Some("completed"),
                None | Some("plan_to_watch") if count > 0 => Some("watching"),
                None => Some("plan_to_watch"),
                Some(_) => None,
            };
            let status = status.map(String::from);
            page.mal_update(cx, ListUpdate { num_watched_episodes: Some(count), status, ..Default::default() });
        });
        cx.open(EpisodesDialog::new(&anime.title, current, total, done));
    }

    fn link(&mut self, cx: &mut Cx) {
        let found = mal::search_queries(&self.mal_titles, 1).pop().unwrap_or_else(|| self.item.title.clone());
        let query = self.mal.as_ref().map_or(found, |m| m.title.clone());
        let done = cx.callback(|page: &mut Self, cx, chosen: Option<MalAnime>| {
            let Some(chosen) = chosen else { return };
            let (client, item, extractor) = (cx.session.mal().clone(), page.item.clone(), page.extractor.name());
            let request = async move { mal::link_title(&client, &item, extractor, chosen.id).await };
            cx.spawn(&mut page.mal_task, request, |page: &mut Self, cx, result| match result {
                Ok(anime) => page.set_mal(cx, Some(anime)),
                Err(e) => cx.error(e.to_string()),
            });
        });
        cx.open(MalSearchDialog::new(query, done));
    }

    fn remove(&mut self, cx: &mut Cx) {
        let Some(anime) = self.mal.clone().filter(|m| m.list_status.is_some()) else { return };
        let question =
            tr!("Remove «{title}» from your MyAnimeList? The score and progress will be lost.", title = anime.title);
        let done = cx.callback(move |_: &mut Self, cx, confirmed: Option<bool>| {
            if confirmed != Some(true) {
                return;
            }
            let client = cx.session.mal().clone();
            let request = async move { client.delete(anime.id).await };
            cx.mal_update_here(request, move |page: &mut Self, cx, result| match result {
                Ok(()) => {
                    cx.notify(tr!("«{title}» removed from your MyAnimeList", title = anime.title));
                    if page.mal_id() == Some(anime.id) {
                        page.set_mal(cx, Some(MalAnime { list_status: None, ..anime }));
                    }
                }
                Err(e) => cx.error(e.to_string()),
            });
        });
        cx.open(ConfirmDialog::new(question, t("Remove"), t("Cancel"), done));
    }

    fn press(&mut self, cx: &mut Cx, button: usize) {
        match button {
            SCORE => self.rate(cx),
            WATCHED => self.edit_watched(cx),
            LINK => self.link(cx),
            _ => self.remove(cx),
        }
    }

    // --- poster --------------------------------------------------------------

    /// MAL poster if the title is linked, otherwise the site thumbnail.
    fn update_poster(&mut self, cx: &mut Cx) {
        let Some(anime) = self.anime.as_ref().filter(|_| cx.session.settings.posters) else { return };
        let picture = self.mal.as_ref().map(|m| m.picture.clone()).filter(|p| !p.is_empty());
        let (url, client) = if let Some(picture) = picture {
            (picture, cx.session.mal().web().clone())
        } else {
            let thumbnail = if anime.thumbnail.is_empty() { &self.item.thumbnail } else { &anime.thumbnail };
            let Some(url) = resolve_url(thumbnail, &self.item.url, self.extractor.base_url()) else { return };
            (url, cx.session.http().client().clone())
        };
        if url == self.poster.url {
            return;
        }
        self.poster.url.clone_from(&url);
        let posters = cx.posters.clone();
        let request = async move { posters.fetch(&client, &url).await };
        cx.spawn(&mut self.poster_task, request, |page: &mut Self, cx, image| {
            if let Some(image) = image {
                page.poster.set(&cx.picker, &image);
            }
        });
    }

    // --- the title on other sites ---------------------------------------------

    /// Search the title on the other sites (exact and similar names) once per page.
    fn search_sites(&mut self, cx: &mut Cx, anime: &Anime) -> Rc<RefCell<SiteSearches>> {
        if let Some(sites) = &self.sites {
            return sites.clone();
        }
        // original and english titles from the site: MyAnimeList can be not logged in or fail
        let (hint_id, hints) = mal_links::hints(&[&self.item, anime]);
        let mut titles = vec![self.item.title.clone(), anime.title.clone()];
        titles.extend(self.mal_titles.iter().cloned().chain(hints));
        let known = self.mal.as_ref().map(MalAnime::all_titles).unwrap_or_default();
        titles.extend(known.iter().cloned());
        // russian names differ from site to site, the original one finds the title on more of them
        let originals = if known.is_empty() { &titles } else { &known };
        let mut queries = vec![self.item.title.clone()];
        for query in mal::search_queries(originals, 2) {
            if !queries.contains(&query) {
                queries.push(query);
            }
        }
        let search = Search { queries, titles, mal_id: self.mal_id().or(hint_id) };
        let others: Vec<&'static dyn Extractor> =
            extractors::all().filter(|e| e.name() != self.extractor.name()).collect();
        let rows = others.iter().map(|&extractor| SiteRow::new(extractor)).collect();
        let sites = Rc::new(RefCell::new(SiteSearches { rows, ordinal: None }));
        self.sites = Some(sites.clone());
        let answered = cx.reporter(|page: &mut Self, cx, (name, state): (&'static str, SearchState)| {
            if let Some(sites) = &page.sites
                && let Some(row) = sites.borrow_mut().rows.iter_mut().find(|r| r.extractor.name() == name)
            {
                row.state = state;
            }
            page.load_players(cx);
        });
        let http = cx.session.http().clone();
        let request = async move { find_titles(http, others, search, |e, state| answered((e.name(), state))).await };
        cx.spawn(&mut self.sites_task, request, |page: &mut Self, cx, ()| {
            page.sites_ready = true;
            if std::mem::take(&mut page.want_subtitles) {
                page.add_subtitles(cx);
            }
        });
        sites
    }

    /// Video hostings of the episode of the open dialog on the found sites.
    fn load_players(&mut self, cx: &Cx) {
        let Some(sites) = self.sites.clone() else { return };
        let mut sites = sites.borrow_mut();
        let Some(ordinal) = sites.ordinal else { return };
        for row in &mut sites.rows {
            let SearchState::Found(site) = &row.state else { continue };
            if row.players_of == Some(ordinal) {
                continue;
            }
            (row.players_of, row.players) = (Some(ordinal), None);
            let (http, site, name) = (cx.session.http().clone(), site.clone(), row.extractor.name());
            let request = async move { subtitles::site_players(&http, &site, ordinal).await };
            let mut task = Task::default();
            cx.spawn(&mut task, request, move |page: &mut Self, _, players| {
                if let Some(sites) = &page.sites
                    && let Some(row) = sites.borrow_mut().rows.iter_mut().find(|r| r.extractor.name() == name)
                    && row.players_of == Some(ordinal)
                {
                    row.players = Some(players);
                }
            });
            self.players_tasks.push(task);
        }
    }

    fn find_subtitles(&mut self, cx: &mut Cx) {
        let Some(anime) = self.anime.clone() else { return };
        if self.sites.is_none() {
            cx.notify(tr!("Searching «{title}» on other sites…", title = self.item.title));
        }
        self.search_sites(cx, &anime);
        if self.sites_ready { self.add_subtitles(cx) } else { self.want_subtitles = true }
    }

    fn add_subtitles(&mut self, cx: &mut Cx) {
        let Some(sites) = &self.sites else { return };
        // subtitles are added by themselves: only exact names, a wrong season is worse than nothing
        let exact = |row: &SiteRow| match &row.state {
            SearchState::Found(site) if site.exact => Some(site.clone()),
            _ => None,
        };
        let found: Vec<Arc<ForeignTitle>> = sites.borrow().rows.iter().filter_map(exact).collect();
        if found.is_empty() {
            cx.warn(t("The title is not found on other sites"));
        } else {
            let names: Vec<String> =
                found.iter().map(|s| format!("{} «{}»", s.extractor.name(), s.item.title)).collect();
            cx.notify(tr!("Found on: {sites}", sites = names.join(", ")));
            if self.chosen.is_empty() {
                cx.notify(t("Choose an episode: subtitles from these sites are added to the list"));
            }
        }
        self.foreign = Some(found);
        if !self.chosen.is_empty() {
            self.load_sources(cx, self.chosen.clone());
        }
    }

    /// Choose another site of the title (other players and dubs): the dialog fills in as the sites answer.
    fn other_sites(&mut self, cx: &mut Cx) {
        let Some(anime) = self.anime.clone() else { return };
        let sites = self.search_sites(cx, &anime);
        // players of the chosen episode, or of the first one
        let ordinal = self.chosen.first().or(self.episodes.first()).map_or(1, |e| e.ordinal);
        sites.borrow_mut().ordinal = Some(ordinal);
        self.load_players(cx);
        let done = cx.callback(|page: &mut Self, cx, site: Option<Arc<ForeignTitle>>| {
            if let Some(site) = site {
                let other = Self::new(cx, site.item.clone(), site.extractor, page.mal.clone());
                cx.replace(other);
            }
        });
        cx.open(SitesDialog::new(tr!("«{title}» on other sites", title = self.item.title), sites, done));
    }

    // --- focus ---------------------------------------------------------------

    /// What is shown, from top to bottom.
    fn focus_order(&self, cx: &Cx) -> Vec<Focus> {
        let mut order = Vec::new();
        if cx.session.mal().logged_in() {
            if self.mal.is_some() {
                order.extend([Focus::Status, Focus::Button(SCORE), Focus::Button(WATCHED)]);
            }
            order.push(Focus::Button(LINK));
            if self.mal.is_some() && !self.mal_buttons[REMOVE].disabled {
                order.push(Focus::Button(REMOVE));
            }
        }
        if self.range_shown {
            order.push(Focus::Range);
        }
        order.extend([Focus::Episodes, Focus::Sources]);
        order
    }

    fn step_focus(&mut self, cx: &Cx, forward: bool) {
        let order = self.focus_order(cx);
        let index = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        self.focus = order[(index + if forward { 1 } else { order.len() - 1 }) % order.len()];
    }

    // --- drawing -------------------------------------------------------------

    fn draw_info(&mut self, canvas: &mut Canvas, rest: &mut Rect) {
        let anime = self.anime.as_ref();
        let title = anime.map_or(&self.item.title, |a| &a.title);
        let mut label = Label::new(title, BOLD);
        if let Some(anime) = anime.filter(|a| !a.description.is_empty()) {
            label = label.add(format!("\n{}", anime.description), DIM);
        }
        let lines = wrap(&label, rest.width.saturating_sub(4).into());
        // the lists need their place on a low terminal
        let height = lines.len().min(INFO_HEIGHT).min(usize::from(rest.height / 3).max(1));
        let area = take(rest, height as u16 + 1);
        self.info_area = area;
        self.info_scroll = self.info_scroll.min(lines.len() - height.min(lines.len()));
        let text = Rect { x: area.x + 2, width: area.width.saturating_sub(4), height: height as u16, ..area };
        for (row, line) in text.rows().zip(&lines[self.info_scroll..]) {
            canvas.line(row, line);
        }
        if self.info_scroll + height < lines.len() {
            canvas.text(Rect { x: text.right() + 1, y: text.bottom() - 1, width: 1, height: 1 }, "↓", DIM);
        }
    }

    fn draw_mal(&mut self, canvas: &mut Canvas, rest: &mut Rect) {
        let row = take(rest, 3);
        let middle = Rect { y: row.y + 1, height: row.height.saturating_sub(1).min(1), ..row };
        self.mal_status.area = Rect::default();
        self.mal_buttons.iter_mut().for_each(Button::hide);
        let shown: &[usize] = if self.mal.is_some() { &[SCORE, WATCHED, LINK, REMOVE] } else { &[LINK] };
        let buttons: u16 = shown.iter().map(|i| self.mal_buttons[*i].width() + 1).sum();
        let select = if self.mal.is_some() { 20 } else { 0 };
        let label_width = row.width.saturating_sub(buttons + select + 3);
        let label = Rect { x: row.x + 2, width: label_width, ..middle };
        match &self.mal {
            Some(anime) => {
                let text = mal::describe(anime, false);
                let lines = wrap(&text, 1000);
                canvas.line(label, &lines[0]);
            }
            None => _ = canvas.text(label, &self.mal_label, DIM),
        }
        let mut x = label.right() + 1;
        if self.mal.is_some() {
            let area = Rect { x, width: select.min(row.right().saturating_sub(x)), ..row };
            self.mal_status.draw(canvas, area, self.focus == Focus::Status);
            x = area.right();
        }
        for &i in shown {
            x += 1;
            self.mal_buttons[i].draw(canvas, x.min(row.right()), middle, self.focus == Focus::Button(i));
            x += self.mal_buttons[i].width();
        }
    }
}

impl Screen for AnimeScreen {
    fn is_dialog(&self) -> bool {
        false
    }

    /// The site matters: titles from history and MyAnimeList open where they were watched.
    fn title(&self, _cx: &Cx) -> String {
        format!("{} · {}", self.item.title, self.extractor.name())
    }

    fn opened(&mut self, cx: &mut Cx) {
        self.load_anime(cx, false);
    }

    fn bindings(&self, cx: &Cx) -> Vec<Binding> {
        let mut bindings = vec![
            escape("Back"),
            binding('a', "a", "All episodes"),
            binding('n', "n", "Clear marks"),
            binding('r', "r", "Range"),
            binding('u', "u", "Refresh"),
            binding('t', "t", "Subtitles from other sites"),
            binding('o', "o", "Other sites"),
        ];
        if cx.session.mal().logged_in() {
            bindings.push(Binding { enabled: self.mal.is_some(), ..binding('g', "g", "Rate") });
        }
        bindings
    }

    fn draw(&mut self, cx: &Cx, canvas: &mut Canvas, area: Rect) {
        let mut rest = Rect { y: area.y + 1, height: area.height - 1, ..area };
        if cx.session.settings.posters && area.width >= WIDE {
            let side = Rect { x: rest.x + 2, width: 30, ..rest };
            if canvas.images {
                let height = self.poster.draw(canvas.buf, side);
                canvas.image = (height > 0).then_some(Rect { height, ..side });
            }
            rest = Rect { x: side.right(), width: area.right() - side.right(), ..rest };
        }
        self.draw_info(canvas, &mut rest);
        if cx.session.mal().logged_in() {
            self.draw_mal(canvas, &mut rest);
        }
        let body = Rect { x: rest.x + 1, width: rest.width.saturating_sub(2), ..rest };
        rest = body;
        if self.range_shown {
            let row = take(&mut rest, 3);
            self.range.draw(canvas, row, self.focus == Focus::Range);
        }
        let [episodes, sources] = columns(rest);
        self.episode_list.list.draw(canvas, episodes, self.focus == Focus::Episodes);
        self.sources.draw(canvas, sources, self.focus == Focus::Sources);
        self.mal_status.draw_list(canvas, area);
    }

    fn key(&mut self, cx: &mut Cx, key: Key) -> bool {
        let code = key.command();
        if self.mal_status.is_open() || self.focus == Focus::Status {
            let event = self.mal_status.key(key);
            if event != SelectEvent::Ignored {
                self.status_event(cx, event);
                return true;
            }
        }
        if self.focus == Focus::Range && code != KeyCode::Esc {
            match self.range.key(key) {
                InputEvent::Submitted => self.mark_range(cx),
                InputEvent::Ignored if code == KeyCode::Down => self.focus = Focus::Episodes,
                InputEvent::Ignored if matches!(code, KeyCode::Tab | KeyCode::BackTab) => {
                    self.step_focus(cx, code == KeyCode::Tab);
                }
                InputEvent::Ignored => return false,
                _ => {}
            }
            return true;
        }
        match (code, self.focus) {
            (KeyCode::Tab, _) => self.step_focus(cx, true),
            (KeyCode::BackTab, _) => self.step_focus(cx, false),
            (KeyCode::Down, Focus::Status | Focus::Button(_)) => self.focus = Focus::Episodes,
            (KeyCode::Right, Focus::Status | Focus::Button(_)) => self.step_focus(cx, true),
            (KeyCode::Left, Focus::Button(_)) => self.step_focus(cx, false),
            (_, Focus::Button(i)) if self.mal_buttons[i].pressed(key) => self.press(cx, i),
            (_, Focus::Episodes) => match self.episode_list.key(key) {
                EpisodeEvent::Ignored => return self.command(cx, key),
                event => self.episode_event(cx, event),
            },
            (_, Focus::Sources) => match self.sources.key(key) {
                ListEvent::Ignored => return self.command(cx, key),
                ListEvent::Chosen(index) => self.play(cx, index),
                ListEvent::Edge(Direction::Left) => self.focus = Focus::Episodes,
                _ => {}
            },
            _ => return self.command(cx, key),
        }
        true
    }

    fn command(&mut self, cx: &mut Cx, key: Key) -> bool {
        let logged_in = cx.session.mal().logged_in();
        match key.command() {
            KeyCode::Esc if self.range_shown => self.hide_range(),
            KeyCode::Esc if self.focus == Focus::Sources => self.focus = Focus::Episodes,
            KeyCode::Esc => cx.close(),
            KeyCode::Char('a') => {
                self.episode_list.mark_all();
                self.update_counter();
            }
            KeyCode::Char('n') => {
                self.episode_list.mark([]);
                self.update_counter();
            }
            KeyCode::Char('u') | KeyCode::F(5) => self.load_anime(cx, true),
            KeyCode::Char('r') if !self.episodes.is_empty() => {
                self.range.set("");
                self.range_shown = true;
                self.focus = Focus::Range;
            }
            KeyCode::Char('t') => self.find_subtitles(cx),
            KeyCode::Char('o') => self.other_sites(cx),
            KeyCode::Char('g') if logged_in => self.rate(cx),
            KeyCode::Char('e') if logged_in => self.edit_watched(cx),
            KeyCode::Char('l') if logged_in => self.link(cx),
            KeyCode::Char('D') if logged_in => self.remove(cx),
            KeyCode::Char('s') if logged_in && self.mal.is_some() => {
                self.focus = Focus::Status;
                self.mal_status.show();
            }
            _ => return false,
        }
        true
    }

    fn mouse(&mut self, cx: &mut Cx, mouse: Mouse) {
        let event = self.mal_status.mouse(mouse);
        if event != SelectEvent::Ignored {
            self.focus = Focus::Status;
            self.status_event(cx, event);
            return;
        }
        if let Some(i) = self.mal_buttons.iter().position(|b| b.clicked(mouse)) {
            self.press(cx, i);
            return;
        }
        if self.range_shown && self.range.mouse(mouse) {
            self.focus = Focus::Range;
            return;
        }
        if self.info_area.contains(mouse.at) {
            match mouse.kind {
                MouseKind::ScrollUp => self.info_scroll = self.info_scroll.saturating_sub(1),
                MouseKind::ScrollDown => self.info_scroll += 1,
                MouseKind::Click => {}
            }
            return;
        }
        let event = self.episode_list.mouse(mouse);
        if matches!(event, EpisodeEvent::Chosen(_) | EpisodeEvent::Marked) {
            self.focus = Focus::Episodes;
        }
        self.episode_event(cx, event);
        if let ListEvent::Chosen(index) = self.sources.mouse(mouse) {
            self.focus = Focus::Sources;
            self.play(cx, index);
        }
    }

    fn paste(&mut self, _cx: &mut Cx, text: &str) {
        if self.focus == Focus::Range {
            self.range.insert(text);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, json};

    use super::*;
    use crate::common::history;
    use crate::common::http::test_server::{answer, serve};
    use crate::extractors::fake::{self, FAKE};
    use crate::tui::app::Start;
    use crate::tui::app::tests::TestApp;

    async fn open(title: &str) -> TestApp {
        let mut test = TestApp::new(Start::default());
        let page = AnimeScreen::new(&test.app.cx, fake::item(title), &FAKE, None);
        test.app.push(page);
        test.wait("Episode 6").await;
        test
    }

    #[tokio::test]
    async fn episodes_and_sources() {
        let mut test = open("Show").await;
        let screen = test.screen();
        assert!(screen.contains("leak hidden: 12 (F2)") && !screen.contains("Episode 12"), "{screen}");
        assert!(screen.contains("About Show"));
        test.press("enter");
        // subtitles are first, the players answer with their qualities
        let screen = test.wait_for("all qualities", |s| s.matches("1080p").count() == 3).await;
        let (subtitles, dub) = (screen.find("SUB  Субтитры").unwrap(), screen.find("Dub · dub.test").unwrap());
        assert!(subtitles < dub && screen.contains("episode 1"), "{screen}");
        test.press("esc r");
        test.type_text("2-3 6");
        test.press("enter");
        assert!(test.screen().contains("marked 3"));
        test.press("enter");
        test.wait("3 episodes from 2").await;
        test.press("esc n u");
        assert!(!test.screen().contains("marked"));
        test.wait("No new episodes").await;
        test.press("esc");
        assert!(test.screen().contains("anihub — fake"));
    }

    #[tokio::test]
    async fn failures_are_shown() {
        let mut test = TestApp::new(Start::default());
        let page = AnimeScreen::new(&test.app.cx, fake::item("error"), &FAKE, None);
        test.app.push(page);
        test.wait("Failed to load the title: no such page").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn plays_with_the_bar() {
        let mut test = open("Show").await;
        test.app.cx.session.settings.player_command = "sh -c 'sleep 30' --".into();
        test.app.cx.session.settings.stream_proxy = false;
        test.press("enter");
        test.wait("Dub · dub.test").await;
        test.press("enter");
        assert!(test.screen().contains("getting the video from"));
        test.wait("▶ Show - 1 Episode 1").await;
        assert_eq!(history::entry_episode(&history::read()[0]), "Show - 1 Episode 1");
        test.press("x");
        assert!(!test.screen().contains("▶ Show"));
        test.app.cx.session.settings.player_command = "true".into();
        test.press("left a enter");
        test.wait("6 episodes from 1").await;
        // on subtitles: all six episodes have them
        test.press("enter");
        assert!(test.screen().contains("0/6"));
        test.wait_for("the end", |s| !s.contains('▶') && !s.contains("loading 6")).await;
        assert_eq!(history::read()[0]["source"].as_array().unwrap().len(), 6);
    }

    /// MyAnimeList with one title: the list entry is kept as the client changes it.
    async fn mal() -> String {
        let entry = std::sync::Mutex::new(Map::from_iter([
            ("status".to_string(), json!("watching")),
            ("num_episodes_watched".to_string(), json!(2)),
            ("score".to_string(), json!(0)),
        ]));
        serve(move |head, body| {
            let mut entry = entry.lock().unwrap();
            if head.starts_with("DELETE") {
                entry.clear();
                return answer("200 OK", "", "[]");
            }
            if head.starts_with("PATCH") {
                for (name, value) in url::form_urlencoded::parse(body.as_bytes()) {
                    let name = name.replace("num_watched_episodes", "num_episodes_watched");
                    entry.insert(name, value.parse::<i64>().map_or_else(|_| json!(value), |n| json!(n)));
                }
                return answer("200 OK", "", &json!(*entry).to_string());
            }
            let mut anime = json!({"id": 1, "title": "Show", "num_episodes": 12, "media_type": "tv"});
            if !entry.is_empty() {
                anime["my_list_status"] = json!(*entry);
            }
            answer("200 OK", "", &anime.to_string())
        })
        .await
    }

    #[tokio::test]
    async fn edits_the_mal_entry() {
        let anime = json!({"id": 1, "title": "Show", "num_episodes": 12});
        mal_links::save(&fake::item("Show"), "fake", &MalAnime::from_json(&anime, None).unwrap());
        let mut test = TestApp::new(Start::default());
        test.app.cx.session.use_mal(crate::common::mal::tests::client(&mal().await));
        let page = AnimeScreen::new(&test.app.cx, fake::item("Show"), &FAKE, None);
        test.app.push(page);
        test.wait("Episode 6").await;
        test.wait("watched 2").await;
        test.press("g 8");
        test.wait("★ 8").await;
        test.press("e");
        assert!(test.screen().contains("Watched episodes of «Show»"));
        test.clear();
        test.type_text("99");
        test.press("enter");
        assert!(test.screen().contains("Fix the highlighted fields"));
        test.clear();
        test.type_text("5");
        test.press("enter");
        test.wait("watched 5").await;
        test.press("D");
        let screen = test.screen();
        assert!(screen.contains("Remove «Show» from your MyAnimeList?"), "{screen}");
        test.press("y");
        let screen = test.wait("removed from your MyAnimeList").await;
        assert!(!screen.contains("watched 5"), "{screen}");
        // the link itself stays
        assert_eq!(mal_links::mal_id(&mal_links::get("fake", "/Show").unwrap()), Some(1));
    }

    #[tokio::test]
    async fn opens_the_title_on_another_site() {
        let mut test = open("Show").await;
        test.press("o");
        let screen = test.wait("Found on 1 of 1").await;
        assert!(screen.contains("other «Show»"), "{screen}");
        test.press("enter");
        test.wait("anihub — Show · other").await;
        // it takes the place of this page
        test.press("esc");
        assert!(test.screen().contains("anihub — fake"));
    }
}
