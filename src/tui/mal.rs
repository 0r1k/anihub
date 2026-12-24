//! MyAnimeList glue for the TUI: link resolving, progress tracking and labels.

use super::i18n::{t, tr};
use super::label::{BOLD, DIM, Label};
use crate::common::mal::{ListUpdate, MIN_QUERY_LENGTH, MalAnime, MalClient, MalError, SCORE_LABELS, STATUSES};
use crate::common::mal_links;
use crate::common::model::{Anime, Item};

pub fn has_cyrillic(text: &str) -> bool {
    text.to_lowercase().chars().any(|c| matches!(c, 'а'..='я' | 'ё' | 'і' | 'ї' | 'є' | 'ґ'))
}

pub fn status_label(status: Option<&str>) -> &'static str {
    let known = STATUSES.iter().find(|(s, _)| Some(*s) == status);
    t(known.map_or("Not in list", |(_, label)| label))
}

pub fn list_status(anime: &MalAnime) -> Option<&str> {
    anime.list_status.as_ref().map(|s| s.status.as_str())
}

pub fn score_label(score: i64) -> String {
    let label = usize::try_from(score - 1).ok().and_then(|i| SCORE_LABELS.get(i));
    label.map_or_else(|| t("No score").into(), |label| format!("{score} — {}", t(label)))
}

pub fn watched_count(anime: &MalAnime) -> i64 {
    anime.list_status.as_ref().map_or(0, |s| s.num_episodes_watched)
}

pub fn progress_label(anime: &MalAnime) -> String {
    let total = if anime.num_episodes > 0 { anime.num_episodes.to_string() } else { "?".into() };
    format!("{}/{total}", watched_count(anime))
}

/// "TV 2024"
pub fn kind_label(anime: &MalAnime) -> String {
    let year = anime.year.map(|y| y.to_string()).unwrap_or_default();
    format!("{} {year}", anime.media_type.to_uppercase()).trim().into()
}

/// One-line summary: title · [status ·] episodes · score · type year.
pub fn describe(anime: &MalAnime, with_status: bool) -> Label {
    let mut details = Vec::new();
    if with_status {
        details.push(status_label(list_status(anime)).to_string());
    }
    details.push(tr!("{progress} ep.", progress = progress_label(anime)));
    if let Some(score) = anime.list_status.as_ref().map(|s| s.score).filter(|s| *s > 0) {
        details.push(format!("★ {score}"));
    }
    let kind = kind_label(anime);
    if !kind.is_empty() {
        details.push(kind);
    }
    Label::new(&anime.title, BOLD).add(format!(" · {}", details.join(" · ")), DIM)
}

/// MAL knows romaji/english/japanese titles: try them before the russian one.
pub fn search_queries(titles: &[String], limit: usize) -> Vec<String> {
    let mut ordered: Vec<&String> =
        titles.iter().filter(|title| title.trim().chars().count() >= MIN_QUERY_LENGTH).collect();
    ordered.sort_by_key(|title| has_cyrillic(title));
    ordered.into_iter().take(limit).cloned().collect()
}

/// Every title of the entry (romaji, english, japanese, synonyms, the linked site one) for `matches`.
///
/// Titles are separated by new lines: a query cannot match across two of them.
pub fn search_text(anime: &MalAnime, extra: &str) -> String {
    let titles = anime.all_titles();
    let titles = titles.iter().map(String::as_str).chain([extra]).map(mal_links::normalize);
    titles.collect::<Vec<_>>().join("\n")
}

/// `query` in `search_text`, ignoring case, spaces and punctuation: "dr stone" finds "Dr. Stone: Terraforming".
pub fn matches(text: &str, query: &str) -> bool {
    text.contains(&mal_links::normalize(query))
}

/// MAL entry of the site title and the titles to search it manually (if not found).
///
/// Order: saved link, `hint` (chosen in the MAL tab), MAL id from the site, exact title match.
pub async fn resolve(
    client: &MalClient,
    item: &Item,
    extractor: &str,
    anime: &Anime,
    hint: Option<i64>,
) -> Result<(Option<MalAnime>, Vec<String>), MalError> {
    let (site_id, titles) = mal_links::hints(&[item, anime]);
    let link = mal_links::get(extractor, &crate::common::history::item_key(item));
    if let Some(id) = link.as_ref().and_then(mal_links::mal_id) {
        return Ok((Some(client.anime(id).await?), titles));
    }
    if let Some(id) = hint.or(site_id) {
        return Ok((Some(link_title(client, item, extractor, id).await?), titles));
    }
    for query in search_queries(&titles, 4) {
        if let Some(found) = mal_links::exact_match(client.search(&query).await?, &titles) {
            // search results carry the own list status too
            mal_links::save(item, extractor, &found);
            return Ok((Some(found), titles));
        }
    }
    Ok((None, titles))
}

/// Link the site title to the MAL entry: refetched for the list status.
pub async fn link_title(client: &MalClient, item: &Item, extractor: &str, id: i64) -> Result<MalAnime, MalError> {
    let found = client.anime(id).await?;
    mal_links::save(item, extractor, &found);
    Ok(found)
}

/// Update the list after the episode was watched. Returns the fresh entry and the changed fields.
pub async fn episode_watched(client: &MalClient, id: i64, episode: i64) -> Result<(MalAnime, ListUpdate), MalError> {
    // refetch: the list could be changed on the site or by another anihub instance
    let mut anime = client.anime(id).await?;
    let update = mal_links::watched_update(&anime, episode);
    if !update.is_empty() {
        anime.list_status = Some(client.update(id, &update).await?);
    }
    Ok((anime, update))
}

/// Add the title to Plan to Watch unless it is in the list already: (the entry, added).
pub async fn plan_to_watch(client: &MalClient, id: i64) -> Result<(MalAnime, bool), MalError> {
    let mut anime = client.anime(id).await?;
    if anime.list_status.is_some() {
        return Ok((anime, false));
    }
    anime.list_status = Some(client.update(id, &ListUpdate::status("plan_to_watch")).await?);
    anime.my_list_status = anime.list_status.clone();
    Ok((anime, true))
}

/// What the user is told after `plan_to_watch`.
pub fn planned_message(anime: &MalAnime, added: bool) -> String {
    if added {
        return tr!("«{title}» added to Plan to Watch", title = anime.title);
    }
    let status = status_label(list_status(anime));
    tr!("«{title}» is in your list already: {status}", title = anime.title, status = status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::http::test_server::{answer, serve};
    use crate::common::mal::{ListStatus, tests::client};
    use crate::extractors::fake;

    fn anime() -> MalAnime {
        let list_status =
            ListStatus { status: "watching".into(), num_episodes_watched: 3, score: 8, ..Default::default() };
        MalAnime {
            id: 7,
            title: "Dr. Stone".into(),
            alt_titles: vec!["Доктор Стоун".into()],
            media_type: "tv".into(),
            year: Some(2019),
            list_status: Some(list_status),
            ..Default::default()
        }
    }

    #[test]
    fn labels() {
        assert_eq!(describe(&anime(), true).plain(), "Dr. Stone · Watching · 3/? ep. · ★ 8 · TV 2019");
        assert_eq!(score_label(10), "10 — Masterpiece");
        assert_eq!(score_label(0), "No score");
        assert_eq!(status_label(None), "Not in list");
    }

    #[test]
    fn searching() {
        let titles = ["Наука", "ab", "Science"].map(String::from);
        assert_eq!(search_queries(&titles, 4), ["Science", "Наука"]);
        let text = search_text(&anime(), "Site");
        assert!(matches(&text, "dr stone") && matches(&text, "СТОУН") && matches(&text, "site"));
        assert!(!matches(&text, "stone доктор"));
    }

    #[tokio::test]
    async fn title_is_found_by_its_name_and_linked() {
        let url = serve(|head, _| {
            let node = r#"{"id": 7, "title": "Show!"}"#;
            if head.contains("/anime?q=") {
                return answer("200 OK", "", &format!(r#"{{"data": [{{"node": {node}}}]}}"#));
            }
            answer("200 OK", "", node)
        })
        .await;
        let client = client(&url);
        let (item, page) = (fake::item("Show"), fake::anime("Show"));
        let found = resolve(&client, &item, "fake", &page, None).await.unwrap().0.unwrap();
        assert_eq!(found.id, 7);
        assert_eq!(mal_links::mal_id(&mal_links::get("fake", "/Show").unwrap()), Some(7));
        let (missing, titles) =
            resolve(&client, &fake::item("Other"), "fake", &fake::anime("Other"), None).await.unwrap();
        assert_eq!((missing, titles), (None, vec!["Other".to_string()]));
    }
}
