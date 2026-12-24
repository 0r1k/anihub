//! MyAnimeList profile of any user, read from the public pages of the site: the API v2 has only own data.
//!
//! /profile/<name>: avatar, status lines (last online, gender, birthday, location, joined), about, anime and manga
//! statistics, last anime updates, favorites. /profile/<name>/friends: friends.

use scraper::{ElementRef, Node};

use super::mal::{MalClient, MalError, quote};
use crate::extractors::html::{all, attr, find, first, parse, text as raw_text};

const STATUS_CLASSES: [&str; 7] =
    ["watching", "completed", "on_hold", "dropped", "plan_to_watch", "reading", "plan_to_read"];

#[derive(Clone, Debug, PartialEq)]
pub struct StatusCount {
    /// watching, completed, on_hold, dropped, plan_to_watch (reading, plan_to_read for manga)
    pub status: String,
    pub label: String,
    pub count: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stats {
    pub days: String,
    pub mean_score: String,
    pub statuses: Vec<StatusCount>,
    /// Total Entries, Rewatched, Episodes (Reread, Chapters, Volumes for manga).
    pub data: Vec<(String, String)>,
}

/// A last list update: «Watching 5/12 · Scored 6», 59 minutes ago.
#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    pub anime_id: i64,
    pub title: String,
    pub status: String,
    pub details: String,
    pub ago: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Favorite {
    /// Anime, Manga, Character, Person
    pub kind: &'static str,
    pub title: String,
    /// "TV·1998" for anime and manga, the title for characters.
    pub details: String,
    pub anime_id: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Friend {
    pub name: String,
    pub last_online: String,
}

#[derive(Clone, Debug, Default)]
pub struct Profile {
    pub name: String,
    pub avatar: String,
    /// Last Online, Gender, Birthday, Location, Joined: in the site order.
    pub status: Vec<(String, String)>,
    pub about: String,
    pub anime: Stats,
    pub manga: Stats,
    pub updates: Vec<Update>,
    pub favorites: Vec<Favorite>,
    pub friends: Vec<Friend>,
}

pub fn url(name: &str) -> String {
    format!("https://myanimelist.net/profile/{}", quote(name))
}

fn squeeze(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn text(node: ElementRef) -> String {
    squeeze(&raw_text(node))
}

fn text_of(node: ElementRef, css: &str) -> String {
    first(node, css).map(text).unwrap_or_default()
}

fn children<'a>(node: ElementRef<'a>, name: &str) -> Vec<ElementRef<'a>> {
    node.child_elements().filter(|e| e.value().name() == name).collect()
}

fn status_class(node: ElementRef) -> String {
    let status = node.value().classes().find(|c| STATUS_CLASSES.contains(c));
    status.unwrap_or_default().into()
}

fn anime_id(link: ElementRef) -> Option<i64> {
    find(r"/anime/(\d+)", &attr(link, "href"))?.parse().ok()
}

fn stats(block: Option<ElementRef>) -> Stats {
    let mut stats = Stats { days: "0".into(), mean_score: "0".into(), ..Default::default() };
    let Some(block) = block else { return stats };
    for part in all(block, "div.stat-score > div") {
        let part = text(part);
        match part.split_once(':').map(|(label, value)| (label.trim(), value.trim())) {
            Some(("Days", value)) => stats.days = value.into(),
            Some(("Mean Score", value)) => stats.mean_score = value.into(),
            _ => {}
        }
    }
    for item in all(block, "ul.stats-status > li") {
        let Some(link) = children(item, "a").into_iter().next() else { continue };
        let count = children(item, "span").into_iter().next().map(text).unwrap_or_default();
        let count = count.replace(',', "").parse().unwrap_or(0);
        stats.statuses.push(StatusCount { status: status_class(link), label: text(link), count });
    }
    for item in all(block, "ul.stats-data > li") {
        if let [label, value, ..] = children(item, "span")[..] {
            stats.data.push((text(label), text(value)));
        }
    }
    stats
}

fn updates(root: ElementRef) -> Vec<Update> {
    let entries = all(root, "div.updates.anime div.data").into_iter();
    entries
        .filter_map(|entry| {
            let link = children(entry, "a").into_iter().next()?;
            Some(Update {
                anime_id: anime_id(link)?,
                title: text(link),
                status: first(entry, "span.graph-inner").map(status_class).unwrap_or_default(),
                details: children(entry, "div").last().map(|d| text(*d)).unwrap_or_default(),
                ago: text_of(entry, "span.fl-r"),
            })
        })
        .collect()
}

fn favorites(root: ElementRef) -> Vec<Favorite> {
    let mut favorites = Vec::new();
    for (id, kind) in [("anime", "Anime"), ("manga", "Manga"), ("character", "Character"), ("person", "Person")] {
        for item in all(root, &format!("div#{id}_favorites li")) {
            let title = Some(text_of(item, "span.title")).filter(|t| !t.is_empty());
            let link = children(item, "a").into_iter().next().filter(|_| id == "anime");
            favorites.push(Favorite {
                kind,
                title: title.unwrap_or_else(|| attr(item, "title").to_string()),
                details: text_of(item, "span.users"),
                anime_id: link.and_then(anime_id),
            });
        }
    }
    favorites
}

/// The biography with its line breaks.
fn about(node: ElementRef) -> String {
    let mut raw = String::new();
    for child in node.descendants() {
        match child.value() {
            Node::Text(text) => raw.push_str(text),
            Node::Element(e) if e.name() == "br" => raw.push('\n'),
            _ => {}
        }
    }
    let mut lines: Vec<String> = Vec::new();
    for line in raw.trim().lines().map(squeeze) {
        // no more than one empty line in a row
        if !line.is_empty() || lines.last().is_some_and(|l| !l.is_empty()) {
            lines.push(line);
        }
    }
    lines.join("\n").trim().into()
}

pub fn parse_profile(name: &str, page: &str) -> Profile {
    let doc = parse(page);
    let root = doc.root_element();
    let avatar = first(root, "div.user-image img").map(|i| {
        let lazy = attr(i, "data-src");
        if lazy.is_empty() { attr(i, "src").to_string() } else { lazy.to_string() }
    });
    // the first status block: not the links below it
    let block = first(root, "ul.user-status");
    let lines = block.map(|b| all(b, "li.clearfix")).unwrap_or_default().into_iter();
    let status = lines.map(|i| (text_of(i, "span.user-status-title"), text_of(i, "span.user-status-data")));
    Profile {
        name: name.into(),
        avatar: avatar.unwrap_or_default(),
        status: status.filter(|(title, value)| !title.is_empty() && !value.is_empty()).collect(),
        about: first(root, "div.profile-about-user").map(about).unwrap_or_default(),
        anime: stats(first(root, "div.stats.anime")),
        manga: stats(first(root, "div.stats.manga")),
        updates: updates(root),
        favorites: favorites(root),
        friends: Vec::new(),
    }
}

pub fn parse_friends(page: &str) -> Vec<Friend> {
    let doc = parse(page);
    let boxes = all(doc.root_element(), "div.boxlist-container.friend > div").into_iter();
    boxes
        .filter_map(|friend| {
            let name = Some(text_of(friend, "div.title > a")).filter(|n| !n.is_empty())?;
            let mut details = all(friend, "div.fn-grey2").into_iter().map(text);
            let last_online = details.find(|d| !d.is_empty() && !d.starts_with("Friends since"));
            Some(Friend { name, last_online: last_online.unwrap_or_default() })
        })
        .collect()
}

/// The profile with friends: both pages at once.
pub async fn load(client: &MalClient, name: &str) -> Result<Profile, MalError> {
    let path = format!("/profile/{}", quote(name));
    let friends_path = format!("{path}/friends");
    let (page, friends) = tokio::try_join!(client.page(&path), client.page(&friends_path))?;
    let mut profile = parse_profile(name, &page);
    profile.friends = parse_friends(&friends);
    Ok(profile)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile() {
        let page = r#"<div class="user-image mb8"><img class="lazyload" data-src="https://a/1.jpg"></div>
            <ul class="user-status border-top"><li class="clearfix"><span class="user-status-title">Gender</span>
            <span class="user-status-data">Any</span></li></ul>
            <ul class="user-status"><li class="clearfix"><span class="user-status-title">Forum</span>
            <span class="user-status-data">1</span></li></ul>
            <div class="profile-about-user"><div>Hi  there<br><br><br>second</div></div>
            <div class="stats anime"><div class="stat-score"><div><span>Days: </span>12.5</div>
            <div><span>Mean Score: </span>7.1</div></div><ul class="stats-status fl-l"><li class="clearfix">
            <a class="di-ib circle anime completed">Completed</a><span class="di-ib">1,234</span></li></ul>
            <ul class="stats-data fl-r"><li><span>Total Entries</span><span>1,300</span></li></ul></div>
            <div class="updates anime"><div class="statistics-updates"><div class="data"><a href="/anime/5/X">X</a>
            <div class="graph"><span class="graph-inner watching"></span></div><div class="fn-grey2">Watching 1/2
            <span class="fl-r">1 hour ago</span></div></div></div></div>
            <div id="anime_favorites"><ul><li title="Y"><a href="https://myanimelist.net/anime/7/Y"><span
            class="title">Y</span><span class="users">TV·1998</span></a></li></ul></div>"#;
        let profile = parse_profile("me", page);
        assert_eq!(profile.avatar, "https://a/1.jpg");
        assert_eq!(profile.status, [("Gender".to_string(), "Any".to_string())]);
        assert_eq!(profile.about, "Hi there\n\nsecond");
        assert_eq!((profile.anime.days.as_str(), profile.anime.mean_score.as_str()), ("12.5", "7.1"));
        let completed = StatusCount { status: "completed".into(), label: "Completed".into(), count: 1234 };
        assert_eq!(profile.anime.statuses, [completed]);
        assert_eq!(profile.anime.data, [("Total Entries".to_string(), "1,300".to_string())]);
        assert_eq!((profile.updates[0].anime_id, profile.updates[0].status.as_str()), (5, "watching"));
        assert_eq!(profile.updates[0].ago, "1 hour ago");
        assert_eq!((profile.favorites[0].anime_id, profile.favorites[0].details.as_str()), (Some(7), "TV·1998"));
        assert_eq!(profile.manga.days, "0");
    }

    #[test]
    fn friends() {
        let page = r#"<div class="boxlist-container friend mb16"><div class="boxlist"><div class="di-tc">
            <div class="title"><a href="/profile/A">A</a></div><div class="fn-grey2 fs11">5 hours ago</div>
            <div class="fn-grey2">Friends since Jan 1, 2020</div></div></div></div>"#;
        assert_eq!(parse_friends(page), [Friend { name: "A".into(), last_online: "5 hours ago".into() }]);
    }
}
