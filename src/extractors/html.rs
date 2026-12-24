//! Shortcuts over `scraper`, and searches in the raw page text.

use anyhow::{Result, anyhow};
use regex::Regex;
use scraper::{ElementRef, Html, Selector};

fn selector(css: &str) -> Selector {
    Selector::parse(css).unwrap_or_else(|e| panic!("bad selector {css}: {e}"))
}

pub fn parse(page: &str) -> Html {
    Html::parse_document(page)
}

pub fn all<'a>(node: ElementRef<'a>, css: &str) -> Vec<ElementRef<'a>> {
    node.select(&selector(css)).collect()
}

pub fn first<'a>(node: ElementRef<'a>, css: &str) -> Option<ElementRef<'a>> {
    node.select(&selector(css)).next()
}

pub fn one<'a>(node: ElementRef<'a>, css: &str) -> Result<ElementRef<'a>> {
    first(node, css).ok_or_else(|| anyhow!("no {css:?} on the page (the site has changed its layout?)"))
}

pub fn attr(node: ElementRef, name: &str) -> String {
    node.attr(name).unwrap_or_default().to_string()
}

pub fn text(node: ElementRef) -> String {
    node.text().collect::<String>()
}

/// The first group of the pattern in the text.
pub fn find(pattern: &str, text: &str) -> Option<String> {
    let found = Regex::new(pattern).unwrap_or_else(|e| panic!("bad pattern: {e}")).captures(text)?;
    Some(found.get(1)?.as_str().to_string())
}

pub fn must_find(what: &str, pattern: &str, text: &str) -> Result<String> {
    find(pattern, text).ok_or_else(|| anyhow!("no {what} on the page (the site has changed its layout?)"))
}

/// `//host/path` -> `https://host/path`.
pub fn https(url: &str) -> String {
    if url.starts_with("//") { format!("https:{url}") } else { url.to_string() }
}
