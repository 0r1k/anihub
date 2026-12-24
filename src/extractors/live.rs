//! Requests to the real sites: `cargo test live -- --ignored --nocapture`.

use crate::common::http::{Http, HttpConfig};

async fn check(name: &str, query: &str) {
    let http = Http::new(&HttpConfig { timeout: 15.0, ..Default::default() }).unwrap();
    let site = super::get(name).unwrap();
    let ongoing = site.ongoing(&http).await;
    println!("{name}: ongoing {:?}", ongoing.as_ref().map(|o| (o.len(), o.first().map(super::label))));
    let found = site.search(&http, query).await.unwrap();
    println!("{name}: found {:?}", found.iter().take(3).map(super::label).collect::<Vec<_>>());
    let anime = site.anime(&http, found.first().expect("nothing found")).await.unwrap();
    println!("{name}: {:?} poster {:?}, about {} chars", anime.title, anime.thumbnail, anime.description.len());
    let episodes = site.episodes(&http, &anime).await.unwrap();
    println!("{name}: {} episodes, the first is {} {:?}", episodes.len(), episodes[0].ordinal, episodes[0].title);
    let sources = site.sources(&http, &episodes[0]).await.unwrap();
    assert!(!sources.is_empty());
    let mut hosts: Vec<&str> = Vec::new();
    for source in &sources {
        let host = crate::common::utils::netloc(&source.url);
        if hosts.contains(&host) {
            continue;
        }
        hosts.push(host);
        let videos = site.videos(&http, source).await;
        let videos = videos.map(|v| v.iter().map(|v| (v.quality, v.kind.clone())).collect::<Vec<_>>());
        println!("{name}: {:?} on {host}: {videos:?}", source.title);
    }
    assert!(ongoing.is_ok_and(|o| !o.is_empty()));
}

macro_rules! live {
    ($($test:ident: $name:expr, $query:expr;)*) => {
        $(#[tokio::test]
        #[ignore = "needs the network"]
        async fn $test() {
            check($name, $query).await;
        })*
    };
}

live! {
    animego: "animego", "лейн";
    anilibme: "anilibme", "naruto";
    anilibria: "anilibria", "наруто";
    animevost: "animevost", "наруто";
    anitube: "anitube", "наруто";
    dreamcast: "dreamcast", "евангелион";
    hdrezka: "hdrezka", "наруто";
    sameband: "sameband", "кагуя";
    yummy_anime: "yummy-anime", "лейн";
}

/// A public page of MyAnimeList: the API does not give profiles.
#[tokio::test]
#[ignore = "needs the network"]
async fn mal_profile() {
    let client = crate::common::mal::MalClient::new("", None, 15.0).unwrap();
    let profile = crate::common::mal_profile::load(&client, "Xinil").await.unwrap();
    println!("mal: {} {} friends, {} anime", profile.name, profile.friends.len(), profile.anime.days);
    assert!(
        profile.avatar.starts_with("https://") && !profile.anime.statuses.is_empty() && !profile.friends.is_empty()
    );
}
