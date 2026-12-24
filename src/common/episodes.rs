//! Leaked episodes: dubbed before their release, ahead of the episodes that are out (1-6 and 12).
//!
//! The sites give no release dates, so a leak is seen by a gap in the numbering: a few episodes after the gap
//! are a leak, many are the next episodes of a site that misses one (1-3 and 5-8 is not a leak).

use std::collections::BTreeSet;

use super::model::Episode;

/// Episode numbers after a gap that are fewer than the missing numbers of the gap, from the last gap.
pub fn leaked_numbers(ordinals: impl IntoIterator<Item = i64>) -> BTreeSet<i64> {
    // episode 0 is a special: a season numbered from 13 with it is not a leak
    let unique: BTreeSet<i64> = ordinals.into_iter().filter(|n| *n > 0).collect();
    let mut numbers: Vec<i64> = unique.into_iter().collect();
    let mut leaked = BTreeSet::new();
    while let Some(cut) = (1..numbers.len()).rev().find(|&i| numbers[i] - numbers[i - 1] > 1) {
        let missing = numbers[cut] - numbers[cut - 1] - 1;
        if (numbers.len() - cut) as i64 >= missing {
            break;
        }
        leaked.extend(numbers.drain(cut..));
    }
    leaked
}

/// (released, leaked) in the site order.
pub fn split_leaked(episodes: &[Episode]) -> (Vec<Episode>, Vec<Episode>) {
    let leaked = leaked_numbers(episodes.iter().map(|e| e.ordinal));
    episodes.iter().cloned().partition(|e| !leaked.contains(&e.ordinal))
}

#[cfg(test)]
mod tests {
    use super::leaked_numbers;

    #[test]
    fn leaks() {
        let check = |numbers: &[i64], leaked: &[i64]| {
            assert_eq!(leaked_numbers(numbers.iter().copied()).into_iter().collect::<Vec<_>>(), leaked, "{numbers:?}");
        };
        check(&[], &[]);
        check(&[1, 2, 3], &[]);
        check(&[1, 2, 3, 4, 5, 6, 12], &[12]);
        check(&[1, 2, 3, 5, 6, 7, 8], &[]);
        check(&[1, 2, 6, 12], &[6, 12]);
        check(&[0, 13, 14], &[]);
        check(&[12], &[]);
    }
}
