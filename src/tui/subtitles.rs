//! Subtitles (original audio + russian subtitles) from the current and other sources, the title on other sites.
//!
//! Sites name such players like "Субтитры SubVost", "Kazoku Project.Subtitles", "Оригинал (+субтитры)".
//! If the current site has none, the same title is searched on the other sites: it is taken only on an exact match
//! (the name, the original name or the MAL id on the title page), a wrong season is worse than nothing. To choose
//! another site by hand, similar names are found too: the user sees the name on the site.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use fancy_regex::{Captures, Regex};
use futures::FutureExt;
use futures::future::{BoxFuture, Shared, join_all};

use super::mal::has_cyrillic;
use super::playback::player_name;
use crate::common::http::Http;
use crate::common::mal_links::{self, normalize};
use crate::common::model::{Anime, Episode, Item, Source};
use crate::extractors::Extractor;

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

/// The word itself, not every word that starts with it: "Subaru Dub", "Submarine" are dubs. The original audio
/// alone ("Оригинальная озвучка") does not promise subtitles: sites name them, "Оригинал (+субтитры)".
static SUBTITLES: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"(?i)субтитр|subtitle",
        // a whole word: "СУБ", "[SUB]", "Eng subs", "Hardsub"
        r"|(?<![^\W\d_])(?:суб|(?:soft|hard|fan)?subs?|subbed)(?![^\W\d_])",
    ))
});
/// A part of a team name in CamelCase: "SubVost", "YakuSub", "HorribleSubs".
static SUBTITLES_TEAM: LazyLock<Regex> = LazyLock::new(|| regex(r"(?<![A-Z])Subs?(?![a-z])"));
static BRACKETS: LazyLock<Regex> = LazyLock::new(|| regex(r"\[[^\]]*\]"));
/// Seasons are written in many ways: "[ТВ-2]", "2 сезон", "Сезон 2", "(второй сезон)", "2nd Season", "Durarara!!x2".
static SEASON: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"\b(?:тв|tv)-?\s*(\d+)\b",
        r"|\b(\d+)(?:-?(?:й|ой|st|nd|rd|th))?\s+(?:сезон|season)\w*",
        r"|\b(?:сезон|season)\w*\s+(\d+)\b",
        r"|(?<![^\W\d_])[x×](\d+)\b",
    ))
});
static ORDINAL_SEASON: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\b(перв|перш|втор|друг|трет|четв|п'?ят|шест|шост)\w*\s+сезон\w*"));
/// "[1-12 из 12]", "2 сезон, 12 серия", "12 серій", "Завершен (все серии)"
static EPISODES: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"\[[^\]]*\d+\s*-\s*\d+[^\]]*\]|\d+\s*(?:сери|сері|епізод|episode)\w*|все серии|завершен\w*")
});
static WORD: LazyLock<Regex> = LazyLock::new(|| regex(r"\w+"));

const SITE_TIMEOUT: Duration = Duration::from_secs(20);
const PLAYERS_TIMEOUT: Duration = Duration::from_secs(10);
/// Search results of a site looked at, and title pages opened to check the original name or the MAL id.
const CANDIDATES: usize = 6;
const CHECKED_PAGES: usize = 3;
/// A shorter similar name has at least this many words besides numbers: "Любви 2" is too vague.
const SIMILAR_MIN_WORDS: usize = 2;
/// How long the sites without the title wait for the original names from the found ones.
const LEARN_WAIT: Duration = Duration::from_secs(8);

fn is_match(pattern: &Regex, text: &str) -> bool {
    pattern.is_match(text).unwrap_or(false)
}

pub fn is_subtitles(source: &Source) -> bool {
    // anilibme names a player by the team only ("Crunchyroll"), the kind of the translation is in its data
    let data = source.extra.get("data");
    let kind = data.and_then(|d| d["translation_type"]["label"].as_str()).unwrap_or_default();
    [&source.title, kind].into_iter().any(|text| is_match(&SUBTITLES, text) || is_match(&SUBTITLES_TEAM, text))
}

/// The same title on another site.
#[derive(Clone)]
pub struct ForeignTitle {
    pub extractor: &'static dyn Extractor,
    pub item: Item,
    pub anime: Anime,
    /// By their numbers.
    pub episodes: BTreeMap<i64, Episode>,
    /// Named as one of the known titles; otherwise only the words and the numbers match.
    pub exact: bool,
}

/// A player of the dub list: of the title page or of the same title on another site.
#[derive(Clone)]
pub struct Choice {
    pub source: Source,
    pub site: Option<Arc<ForeignTitle>>,
}

#[derive(Clone)]
pub enum SearchState {
    Searching,
    Found(Arc<ForeignTitle>),
    Missing,
    TimedOut,
    Failed(String),
}

// --- names -------------------------------------------------------------------

/// Case, "ё" and the apostrophes of ukrainian ("п'ятий", "п’ятий", "пʼятий") do not tell titles apart.
fn fold(title: &str) -> String {
    title.to_lowercase().replace('ё', "е").replace(['’', 'ʼ'], "'")
}

fn season_number(number: u32) -> String {
    // the first season is usually not numbered at all
    if number > 1 { format!(" {number} ") } else { " ".into() }
}

/// Words of the title with seasons as numbers: "Наука влюблена (второй сезон)" -> {наука, влюблена, 2}.
fn words(title: &str) -> BTreeSet<String> {
    let title = fold(title);
    let text = EPISODES.replace_all(&title, " ");
    let text = ORDINAL_SEASON.replace_all(&text, |found: &Captures<str>| {
        season_number(match &found[1] {
            "втор" | "друг" => 2,
            "трет" => 3,
            "четв" => 4,
            "пят" | "п'ят" => 5,
            "шест" | "шост" => 6,
            _ => 1,
        })
    });
    let text = SEASON.replace_all(&text, |found: &Captures<str>| {
        let number = found.iter().skip(1).flatten().next().and_then(|m| m.as_str().parse().ok());
        season_number(number.unwrap_or(1))
    });
    WORD.find_iter(&*text).flatten().map(|m| m.as_str().to_string()).collect()
}

fn is_number(word: &str) -> bool {
    word.chars().all(|c| c.is_ascii_digit())
}

/// Season and part numbers.
fn numbers(words: &BTreeSet<String>) -> BTreeSet<&str> {
    words.iter().map(String::as_str).filter(|w| is_number(w)).collect()
}

fn first_word(title: &str) -> String {
    WORD.find(&fold(title)).ok().flatten().map(|m| m.as_str().to_string()).unwrap_or_default()
}

/// What the title is known as.
#[derive(Clone)]
struct Wanted {
    mal_id: Option<i64>,
    /// Season and part numbers of the title on the current site.
    numbers: BTreeSet<String>,
    exact: HashSet<String>,
    /// The words of every title, with the title itself.
    words: Vec<(BTreeSet<String>, String)>,
}

impl Wanted {
    fn new(titles: &[String], mal_id: Option<i64>, name: &str) -> Self {
        let numbers = numbers(&words(name)).into_iter().map(String::from).collect();
        let mut wanted = Self { mal_id, numbers, exact: HashSet::new(), words: Vec::new() };
        wanted.add(titles);
        wanted
    }

    fn add(&mut self, titles: &[String]) {
        for title in titles {
            self.exact.insert(normalize(title));
            self.exact.remove("");
            let words = words(title);
            if !words.is_empty() && !self.words.iter().any(|(known, _)| *known == words) {
                self.words.push((words, title.clone()));
            }
        }
    }

    fn same_season(&self, title: &str) -> bool {
        numbers(&words(title)).into_iter().eq(self.numbers.iter().map(String::as_str))
    }

    /// animevost: "Русское (второй сезон) / Ao no Hako Season 2 [1-3 из 12+]": both names without brackets.
    fn is_exact(&self, title: &str) -> bool {
        title.split(" / ").any(|part| {
            let words = words(part);
            self.exact.contains(&normalize(&BRACKETS.replace_all(part, "")))
                || self.words.iter().any(|(known, _)| *known == words)
        })
    }

    /// One name contains all words of the other and the numbers (season, part) are the same.
    ///
    /// "Научное доказательство любви 2" ~ "Влюблённые учёные и научное доказательство любви 2", not the first
    /// season. A one-word name is too vague ("Любви 2") unless both names start with it: "Дюрарара!! x2" ~
    /// "Дюрарара!! 2: Наследие".
    fn is_similar(&self, title: &str) -> bool {
        title.split(" / ").any(|part| {
            let words = words(part);
            self.words.iter().any(|(known, known_title)| {
                let (short, long) = if words.len() <= known.len() { (&words, known) } else { (known, &words) };
                let named: Vec<&String> = short.iter().filter(|w| !is_number(w)).collect();
                let first = first_word(part);
                let same_start = matches!(named[..], [word] if *word == first) && first == first_word(known_title);
                numbers(&words) == numbers(known)
                    && (named.len() >= SIMILAR_MIN_WORDS || same_start)
                    && short.is_subset(long)
            })
        })
    }
}

// --- search ------------------------------------------------------------------

struct Site<'a> {
    http: &'a Http,
    extractor: &'static dyn Extractor,
}

impl Site<'_> {
    async fn title(&self, item: &Item, anime: Option<Anime>, exact: bool) -> anyhow::Result<Option<ForeignTitle>> {
        let anime = match anime {
            Some(anime) => anime,
            None => self.extractor.anime(self.http, item).await?,
        };
        let mut episodes = BTreeMap::new();
        for episode in self.extractor.episodes(self.http, &anime).await? {
            episodes.entry(episode.ordinal).or_insert(episode);
        }
        Ok(Some(ForeignTitle { extractor: self.extractor, item: item.clone(), anime, episodes, exact }))
    }

    async fn find(&self, queries: &[String], wanted: &Wanted) -> anyhow::Result<Option<ForeignTitle>> {
        // search results and the queries that found them. By url and name (anilibria, animevost: no urls)
        let mut found: Vec<(Item, BTreeSet<usize>)> = Vec::new();
        // sites name the title differently in russian, the original name finds it on more of them
        for (i, query) in queries.iter().enumerate() {
            let results = self.extractor.search(self.http, query).await?;
            if let Some(item) = results.iter().find(|r| wanted.is_exact(&r.title)) {
                return self.title(item, None, true).await;
            }
            for item in results.into_iter().take(CANDIDATES) {
                match found.iter_mut().find(|(f, _)| (&f.url, &f.title) == (&item.url, &item.title)) {
                    Some((_, hits)) => {
                        hits.insert(i);
                    }
                    None => found.push((item, BTreeSet::from([i]))),
                }
            }
        }
        // the title page knows the original name or the MAL id: check the results of the same season first
        let mut likely: Vec<usize> = (0..found.len()).collect();
        likely.sort_by_key(|i| !wanted.same_season(&found[*i].0.title));
        let mut rejected = BTreeSet::new();
        for i in likely.into_iter().take(CHECKED_PAGES) {
            let item = &found[i].0;
            let anime = self.extractor.anime(self.http, item).await?;
            let (mal_id, titles) = mal_links::hints(&[item, &anime]);
            let same_id = mal_id.is_some() && mal_id == wanted.mal_id;
            if same_id || titles.iter().any(|t| wanted.is_exact(t)) {
                return self.title(item, Some(anime), true).await;
            }
            if mal_id.is_some() && wanted.mal_id.is_some() {
                rejected.insert(i);
            }
        }
        let candidates = || found.iter().enumerate().filter(|(i, _)| !rejected.contains(i)).map(|(_, f)| f);
        // the site search finds it both by the russian and by the original name, the season is the same
        let twice = |(item, hits): &&(Item, BTreeSet<usize>)| {
            hits.contains(&0) && hits.len() > 1 && wanted.same_season(&item.title)
        };
        let similar =
            candidates().find(|(item, _)| wanted.is_similar(&item.title)).or_else(|| candidates().find(twice));
        match similar {
            Some((item, _)) => self.title(item, None, false).await,
            None => Ok(None),
        }
    }

    async fn attempt(&self, queries: &[String], wanted: &Wanted) -> SearchState {
        match tokio::time::timeout(SITE_TIMEOUT, self.find(queries, wanted)).await {
            Ok(Ok(Some(title))) => SearchState::Found(Arc::new(title)),
            Ok(Ok(None)) => SearchState::Missing,
            Err(_) => SearchState::TimedOut,
            // ddos guards, layout changes: other sites still work
            Ok(Err(e)) => {
                log::info!("search on {} failed: {e:#}", self.extractor.name());
                SearchState::Failed(e.to_string())
            }
        }
    }
}

/// What to search on the other sites.
#[derive(Clone)]
pub struct Search {
    /// The name on the current site first, then the original names.
    pub queries: Vec<String>,
    /// Every known name of the title.
    pub titles: Vec<String>,
    pub mal_id: Option<i64>,
}

type SharedSearch<'a, T> = Shared<BoxFuture<'a, T>>;

/// Original names from the pages of the found titles, not searched yet; true if found exactly.
///
/// Without MyAnimeList only the russian name can be known, and sites name the title differently in russian: the
/// original name from one site finds it on the others.
async fn learn(first: &[SharedSearch<'_, SearchState>], queries: &[String]) -> (Vec<String>, bool) {
    let _ = tokio::time::timeout(LEARN_WAIT, join_all(first.iter().cloned())).await;
    let (mut exact, mut similar) = (Vec::new(), Vec::new());
    for search in first {
        let Some(SearchState::Found(site)) = search.peek() else { continue };
        let learned = if site.exact { &mut exact } else { &mut similar };
        for title in mal_links::hints(&[&site.item, &site.anime]).1 {
            if !has_cyrillic(&title) && !queries.contains(&title) && !learned.contains(&title) {
                learned.push(title);
            }
        }
    }
    let is_exact = !exact.is_empty();
    let mut learned = if is_exact { exact } else { similar };
    learned.truncate(2);
    (learned, is_exact)
}

/// Search the title on the sites in parallel, `on_site` is called as each site answers.
///
/// Without an exact match a name with the same words and numbers is taken (`ForeignTitle::exact` is false).
pub async fn find_titles(
    http: Http,
    sites: Vec<&'static dyn Extractor>,
    search: Search,
    on_site: impl Fn(&'static dyn Extractor, SearchState) + Send + Sync,
) {
    let Search { queries, titles, mal_id } = search;
    let name = queries.first().cloned().unwrap_or_default();
    let wanted = Wanted::new(&titles, mal_id, &name);
    let first: Vec<SharedSearch<SearchState>> = sites
        .iter()
        .map(|&extractor| {
            let site = Site { http: &http, extractor };
            let (queries, wanted) = (&queries, &wanted);
            async move { site.attempt(queries, wanted).await }.boxed().shared()
        })
        .collect();
    let learning: SharedSearch<(Vec<String>, bool)> = learn(&first, &queries).boxed().shared();
    join_all(sites.iter().zip(&first).map(|(&extractor, search)| {
        let (learning, http, wanted, on_site) = (learning.clone(), &http, &wanted, &on_site);
        async move {
            let mut state = search.clone().await;
            if matches!(state, SearchState::Missing) {
                let (learned, exact) = learning.await;
                if !learned.is_empty() {
                    let mut wanted = wanted.clone();
                    wanted.add(&learned);
                    state = Site { http, extractor }.attempt(&learned, &wanted).await;
                    // names learned from a similar title: what they find is not more certain than it
                    if let SearchState::Found(site) = &mut state
                        && !exact
                    {
                        Arc::make_mut(site).exact = false;
                    }
                }
            }
            on_site(extractor, state);
        }
    }))
    .await;
}

/// The players of the episode on the site, none if there is no such episode or the site failed.
async fn site_sources(http: &Http, site: &ForeignTitle, ordinal: i64, timeout: Duration) -> Vec<Source> {
    let Some(episode) = site.episodes.get(&ordinal) else { return Vec::new() };
    match tokio::time::timeout(timeout, site.extractor.sources(http, episode)).await {
        Ok(Ok(sources)) => sources,
        Ok(Err(e)) => {
            log::info!("players of {} episode {ordinal} failed: {e:#}", site.extractor.name());
            Vec::new()
        }
        Err(_) => Vec::new(),
    }
}

/// Video hostings of the episode on the site.
pub async fn site_players(http: &Http, site: &ForeignTitle, ordinal: i64) -> BTreeSet<String> {
    let sources = site_sources(http, site, ordinal, PLAYERS_TIMEOUT).await;
    // anilibria, dreamcast: the site's own player has no url, its name instead
    sources.iter().map(|s| player_name(s).to_string()).filter(|name| !name.is_empty()).collect()
}

/// Subtitles of the episode on the found sites.
pub async fn foreign_subtitles(http: &Http, sites: &[Arc<ForeignTitle>], ordinal: i64) -> Vec<Choice> {
    let requests = sites.iter().map(|site| async move {
        let sources = site_sources(http, site, ordinal, SITE_TIMEOUT).await.into_iter().filter(is_subtitles);
        sources.map(|source| Choice { source, site: Some(site.clone()) }).collect::<Vec<_>>()
    });
    join_all(requests).await.concat()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::extractors::fake::{FAKE, OTHER};

    #[test]
    fn subtitles_are_recognized() {
        let is = |title: &str| is_subtitles(&Source::new(title, ""));
        for title in [
            "Субтитры SubVost",
            "Kazoku Project.Subtitles",
            "Оригинал (+субтитры)",
            "СУБ",
            "[SUB]",
            "Eng subs",
            "Hardsub",
            "SubVost",
            "YakuSub",
            "HorribleSubs",
        ] {
            assert!(is(title), "{title}");
        }
        for title in ["Subaru Dub", "Submarine", "Оригинальная озвучка", "AniLibria", "Субарашии"]
        {
            assert!(!is(title), "{title}");
        }
        let mut team = Source::new("Crunchyroll", "");
        team.extra.insert("data".into(), serde_json::json!({"translation_type": {"label": "Субтитры"}}));
        assert!(is_subtitles(&team));
    }

    #[test]
    fn seasons_are_numbers() {
        let set = |list: &[&str]| -> BTreeSet<String> { list.iter().map(|s| s.to_string()).collect() };
        assert_eq!(words("Наука влюблена (второй сезон)"), set(&["наука", "влюблена", "2"]));
        assert_eq!(words("Наука влюблена [ТВ-2] [1-12 из 12]"), set(&["наука", "влюблена", "2"]));
        assert_eq!(words("Дюрарара!!x2"), set(&["дюрарара", "2"]));
        assert_eq!(words("Show 1st Season"), set(&["show"]));
        assert_eq!(words("П’ятий сезон Ёж 3 серия"), set(&["5", "еж"]));
    }

    #[test]
    fn names() {
        let wanted =
            |titles: &[&str]| Wanted::new(&titles.iter().map(|t| t.to_string()).collect::<Vec<_>>(), None, titles[0]);
        let science = wanted(&["Влюблённые учёные и научное доказательство любви 2", "Ao no Hako Season 2"]);
        assert!(science.is_exact("Синяя коробка (второй сезон) / Ao no Hako 2 [1-3 из 12+]"));
        assert!(science.is_similar("Научное доказательство любви 2"));
        assert!(!science.is_similar("Научное доказательство любви"));
        assert!(!science.is_similar("Любви 2"));
        assert!(wanted(&["Дюрарара!! x2"]).is_similar("Дюрарара!! 2: Наследие"));
    }

    #[tokio::test]
    async fn other_sites_are_searched() {
        let search = |query: &str| Search { queries: vec![query.into()], titles: vec![query.into()], mal_id: None };
        let answers = Mutex::new(Vec::new());
        let on_site = |e: &'static dyn Extractor, state| answers.lock().unwrap().push((e.name(), state));
        find_titles(Http::for_tests(), vec![&FAKE, &OTHER], search("Show 2"), &on_site).await;
        for query in ["none", "error"] {
            find_titles(Http::for_tests(), vec![&FAKE], search(query), &on_site).await;
        }
        let answers = answers.into_inner().unwrap();
        assert_eq!(answers.iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["fake", "other", "fake", "fake"]);
        let SearchState::Found(site) = &answers[1].1 else { panic!("not found") };
        assert!(site.exact && site.item.title == "Show 2");
        assert!(matches!(answers[2].1, SearchState::Missing) && matches!(answers[3].1, SearchState::Failed(_)));

        let http = Http::for_tests();
        let subtitles = foreign_subtitles(&http, std::slice::from_ref(site), 3).await;
        assert_eq!(subtitles.iter().map(|c| c.source.title.as_str()).collect::<Vec<_>>(), ["Eng Sub"]);
        assert_eq!(site_players(&http, site, 3).await, BTreeSet::from(["eng-sub.test".to_string()]));
        assert!(site_players(&http, site, 99).await.is_empty());
    }
}
