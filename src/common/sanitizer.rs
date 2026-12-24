//! File names from titles: the rules of yt-dlp's `sanitize_filename`, simplified.
//! Before 8.3 the episode titles were written into the history this way, see `history::saved_source`.

use std::sync::LazyLock;

use regex::Regex;

static TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([0-9]+):([0-9]+):([0-9]+)").unwrap());
static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
static UNDERSCORES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"_+").unwrap());

pub fn sanitize_filename(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    let s = TIMESTAMP.replace_all(s, "${1}_${2}_${3}");
    let s: String = s
        .chars()
        .filter(|c| !matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}' | '?'))
        .map(|c| match c {
            '"' => '\'',
            ':' => '-',
            '/' | '\\' | '|' | '*' | '<' | '>' => '_',
            c => c,
        })
        .collect();
    let s = SPACES.replace_all(&s, " ");
    let s = UNDERSCORES.replace_all(&s, "_");
    let s = s.trim_matches(['.', '_', '-', ' ']);
    if s.is_empty() { "_".into() } else { s.into() }
}

#[cfg(test)]
mod tests {
    use super::sanitize_filename;

    #[test]
    fn names() {
        for (raw, expected) in [
            ("", ""),
            ("2: Наследие", "2- Наследие"),
            ("at 01:23:45", "at 01_23_45"),
            ("what?", "what"),
            ("a/b\\c|d", "a_b_c_d"),
            ("  __x__  ", "x"),
            ("???", "_"),
            ("a\n\tb   c", "ab c"),
        ] {
            assert_eq!(sanitize_filename(raw), expected, "{raw:?}");
        }
    }
}
