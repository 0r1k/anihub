//! Everything without the user interface: files, sites data, MyAnimeList, the stream proxy, updates.

pub mod config;
pub mod cookies;
pub mod episodes;
pub mod history;
pub mod http;
pub mod logs;
pub mod m3u;
pub mod mal;
pub mod mal_feed;
pub mod mal_links;
pub mod mal_profile;
pub mod model;
pub mod ongoing_state;
pub mod sanitizer;
pub mod storage;
pub mod stream_proxy;
pub mod updater;
pub mod utils;
