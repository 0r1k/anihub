//! The language of the interface.
//!
//! English source strings are the message keys, so English needs no catalog and a missing translation falls back
//! to English. `tr!("Text {name}", name = ...)` fills the placeholders.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::LazyLock;

use super::uk::UK;

/// Codes and names, the first one is the default.
pub const LANGUAGES: [(&str, &str); 2] = [("en", "English"), ("uk", "Українська")];

static CATALOG: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| UK.iter().copied().collect());

#[cfg(not(test))]
mod language {
    use std::sync::atomic::{AtomicBool, Ordering};

    static UKRAINIAN: AtomicBool = AtomicBool::new(false);

    pub fn set(ukrainian: bool) {
        UKRAINIAN.store(ukrainian, Ordering::Relaxed);
    }

    pub fn is_ukrainian() -> bool {
        UKRAINIAN.load(Ordering::Relaxed)
    }
}

/// Tests run at once: each has its own language.
#[cfg(test)]
mod language {
    use std::cell::Cell;

    thread_local!(static UKRAINIAN: Cell<bool> = const { Cell::new(false) });

    pub fn set(ukrainian: bool) {
        UKRAINIAN.set(ukrainian);
    }

    pub fn is_ukrainian() -> bool {
        UKRAINIAN.get()
    }
}

/// Switch the language of the texts made from now on.
pub fn set_language(code: &str) {
    language::set(code == "uk");
}

pub fn t(text: &str) -> &str {
    if language::is_ukrainian() { CATALOG.get(text).copied().unwrap_or(text) } else { text }
}

/// Replace `{name}` placeholders. One pass: braces in the values stay as they are.
pub fn fill(text: &str, args: &[(&str, &dyn Display)]) -> String {
    let mut result = String::with_capacity(text.len() + 32);
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        result.push_str(&rest[..start]);
        rest = &rest[start..];
        let found = rest.find('}').and_then(|end| Some((end, args.iter().find(|(n, _)| *n == &rest[1..end])?)));
        match found {
            Some((end, (_, value))) => {
                result.push_str(&value.to_string());
                rest = &rest[end + 1..];
            }
            None => {
                result.push('{');
                rest = &rest[1..];
            }
        }
    }
    result + rest
}

/// A translated text with the placeholders filled in.
macro_rules! tr {
    ($text:expr $(, $name:ident = $value:expr)* $(,)?) => {
        $crate::tui::i18n::fill($crate::tui::i18n::t($text), &[$((stringify!($name), &$value)),*])
    };
}
pub(crate) use tr;

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn texts() {
        assert_eq!(tr!("{a} of {b} {c}", a = "{b}", b = 2), "{b} of 2 {c}");
        assert_eq!(t("Quit"), "Quit");
        set_language("uk");
        assert_eq!(t("Quit"), "Вихід");
        assert_eq!(t("no such text"), "no such text");
    }

    #[test]
    fn placeholders_are_the_same() {
        let names = |text: &str| -> BTreeSet<String> {
            text.split('{').skip(1).filter_map(|p| Some(p.split_once('}')?.0.to_string())).collect()
        };
        for (english, ukrainian) in UK {
            assert_eq!(names(english), names(ukrainian), "{english}");
        }
    }

    /// Every text of the program is translated and no translation is left without its text.
    #[test]
    fn catalog_is_complete() {
        let mut sources = String::new();
        let mut dirs = vec![std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/src"))];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.file_name().is_some_and(|n| n != "uk.rs" && n != "i18n.rs") {
                    sources += &std::fs::read_to_string(&path).unwrap();
                }
            }
        }
        // a long text is split into lines with `\`, git on Windows ends them with CRLF
        let sources = regex::Regex::new(r"\\\r?\n\s*").unwrap().replace_all(&sources, "");
        // words of the MyAnimeList pages and relations of its API
        let of_mal = "Rewatched Reread Chapters Volumes Reading Plan_to_Read Last_Online Birthday Location Joined \
                      Sequel Prequel Alternative_Setting Alternative_Version Parent_Story Summary Full_Story";
        let of_mal = of_mal.replace('_', " ");
        let unused: Vec<&str> = UK
            .iter()
            .map(|(e, _)| *e)
            .filter(|e| !sources.contains(&format!("\"{e}\"")) && !of_mal.contains(e))
            .collect();
        assert!(unused.is_empty(), "translations of missing texts: {unused:#?}");
        let calls = regex::Regex::new(r#"\b(?:t\(|tr!\(\s*)"([^"]+)""#).unwrap();
        let missing: BTreeSet<&str> = calls
            .captures_iter(&sources)
            .map(|c| c.get(1).unwrap().as_str())
            .filter(|e| !CATALOG.contains_key(e))
            .collect();
        assert!(missing.is_empty(), "not translated: {missing:#?}");
    }
}
