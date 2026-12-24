//! Episodes typed by the user: "1-12", "1 3 5-7".

use std::sync::LazyLock;

use regex::Regex;

use super::i18n::tr;

/// "1 - 3" and "1–3" are ranges too.
static DASH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*[-–—]\s*").unwrap());

/// Positions in the episode list of the episodes with the typed numbers (`ordinals`: their numbers in list order).
///
/// Numbers are the episode numbers, not positions: "13-24" in a season numbered from 13. A range takes every
/// episode between its ends; a number marks all episodes with it (duplicates); a missing number in a range (a gap)
/// is skipped. Spaces or commas separate the parts. An error for the user: a part is not a number, or no episode
/// has it.
pub fn parse(text: &str, ordinals: &[i64]) -> Result<Vec<usize>, String> {
    let mut selected = vec![false; ordinals.len()];
    let (mut bad, mut missing) = (Vec::new(), Vec::new());
    for part in DASH.replace_all(text.trim(), "-").replace(',', " ").split_whitespace() {
        let (start, end) = part.split_once('-').unwrap_or((part, part));
        let (Ok(start), Ok(end)) = (start.parse::<i64>(), end.parse::<i64>()) else {
            bad.push(part.to_string());
            continue;
        };
        let range = start.min(end)..=start.max(end);
        let mut found = false;
        for (selected, ordinal) in selected.iter_mut().zip(ordinals) {
            if range.contains(ordinal) {
                (*selected, found) = (true, true);
            }
        }
        if !found {
            missing.push(part.to_string());
        }
    }
    if !bad.is_empty() {
        return Err(tr!("Not an episode number: {parts}", parts = bad.join(", ")));
    }
    if !missing.is_empty() {
        return Err(tr!("No such episodes in the list: {parts}", parts = missing.join(", ")));
    }
    Ok((0..selected.len()).filter(|i| selected[*i]).collect())
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn numbers_and_ranges() {
        let ordinals = [0, 13, 14, 15, 17, 17];
        for (text, expected) in [
            ("13-15", vec![1, 2, 3]),
            ("15 – 13, 0", vec![0, 1, 2, 3]),
            ("17", vec![4, 5]),
            ("15-100", vec![3, 4, 5]),
            ("", vec![]),
        ] {
            assert_eq!(parse(text, &ordinals).as_ref(), Ok(&expected), "{text}");
        }
        assert_eq!(parse("1 13 16", &ordinals), Err("No such episodes in the list: 1, 16".into()));
        assert_eq!(parse("a 13 1-b", &ordinals), Err("Not an episode number: a, 1-b".into()));
    }
}
