//! Scored subsequence matcher and ordering helpers for the panel.
//!
//! The matcher is pure: it returns the score and the byte offsets of
//! the matched graphemes, or `None` when the query is not a
//! subsequence of the text. Comparison is smart case and Unicode
//! aware, but it does not normalize, so a precomposed accented letter
//! is not equal to its base letter.

use std::cmp::Reverse;
use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

use super::model::{Candidate, CandidateKind};

/// Scoring scheme that selects the available bonuses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Scheme {
    /// General labels, with camel-case boundaries counted.
    Default,
    /// Paths, with a bonus for a match starting at the basename.
    Path,
    /// History entries, without camel-case boundaries.
    History,
}

/// A successful match.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Match {
    /// Additive score. Higher is a better match.
    pub score: i32,
    /// Byte offsets of the matched graphemes, in ascending order.
    pub indices: Vec<u32>,
}

/// Score `query` against `text`.
///
/// Returns `None` when the query is not a subsequence of the text. An
/// empty query matches every text with score zero and no indices.
#[must_use]
pub fn score(query: &str, text: &str, scheme: Scheme) -> Option<Match> {
    if query.is_empty() {
        return Some(Match {
            score: 0,
            indices: Vec::new(),
        });
    }
    let case_sensitive = query.chars().any(char::is_uppercase);
    let mut best = match_from(query, text, 0, case_sensitive, scheme);
    if scheme == Scheme::Path {
        let basename = basename_start(text);
        if basename > 0
            && let Some(candidate) = match_from(query, text, basename, case_sensitive, scheme)
        {
            let better = match &best {
                Some(current) => candidate.score > current.score,
                None => true,
            };
            if better {
                best = Some(candidate);
            }
        }
    }
    best
}

/// How `query` matches the label of `candidate`: an earlier prompt by
/// its words, any other row as a subsequence.
#[must_use]
pub fn match_row(query: &str, candidate: &Candidate) -> Option<Match> {
    if candidate.kind == CandidateKind::History {
        match_words(query, &candidate.label)
    } else {
        score(query, &candidate.label, Scheme::Path)
    }
}

/// Match every word of `query` somewhere in `text`. A long text has
/// nearly any short query as a subsequence, so its letters have to stand
/// together. Every match scores the same.
fn match_words(query: &str, text: &str) -> Option<Match> {
    let case_sensitive = query.chars().any(char::is_uppercase);
    let same =
        |a: char, b: char| a == b || (!case_sensitive && a.to_lowercase().eq(b.to_lowercase()));
    let mut indices = Vec::new();
    for word in query.split_whitespace() {
        let start = text.char_indices().map(|(at, _)| at).find(|&at| {
            let mut rest = text[at..].chars();
            word.chars()
                .all(|c| rest.next().is_some_and(|t| same(c, t)))
        })?;
        let matched = text[start..].char_indices().take(word.chars().count());
        indices.extend(matched.filter_map(|(at, _)| u32::try_from(start + at).ok()));
    }
    indices.sort_unstable();
    indices.dedup();
    Some(Match { score: 0, indices })
}

/// Sort scored candidates by score, kind rank, label length, then id.
///
/// The candidate id carries the original input order, so sorting the
/// same candidates after a shuffle produces the same order.
pub fn sort_candidates(scored: &mut [(Candidate, i32)]) {
    scored.sort_by(|(left, left_score), (right, right_score)| {
        right_score
            .cmp(left_score)
            .then_with(|| left.kind.rank().cmp(&right.kind.rank()))
            .then_with(|| left.label.len().cmp(&right.label.len()))
            .then_with(|| left.id.0.cmp(&right.id.0))
    });
}

/// Sort scored candidates so the rows of one group stay contiguous.
///
/// Group headers render once per run of equal group names, so a plain
/// score sort scatters a group's rows and its header repeats for each
/// fragment. This keeps every group one block: blocks rank by their
/// best row's score, first appearance breaks ties, and rows inside a
/// block sort by their own score with input order for ties. Rows
/// without a group form blocks of their own, so a mixed list keeps
/// every group intact too.
pub fn sort_grouped(scored: &mut Vec<(Candidate, i32)>) {
    let mut block_of: Vec<usize> = Vec::with_capacity(scored.len());
    let mut first_of_block: Vec<usize> = Vec::new();
    let mut previous: Option<String> = None;
    for (index, (candidate, _)) in scored.iter().enumerate() {
        let group = candidate.group.clone();
        if group.is_none() || previous.as_deref() != group.as_deref() {
            first_of_block.push(index);
            previous = group;
        }
        block_of.push(first_of_block.len() - 1);
    }
    let mut best: Vec<i32> = vec![i32::MIN; first_of_block.len()];
    for ((_, score), block) in scored.iter().zip(&block_of) {
        best[*block] = best[*block].max(*score);
    }
    let mut keyed: Vec<(Reverse<i32>, usize, Reverse<i32>, usize)> = scored
        .iter()
        .enumerate()
        .map(|(index, (_, score))| {
            let block = block_of[index];
            (
                Reverse(best[block]),
                first_of_block[block],
                Reverse(*score),
                index,
            )
        })
        .collect();
    keyed.sort();
    let mut slots: Vec<Option<(Candidate, i32)>> =
        std::mem::take(scored).into_iter().map(Some).collect();
    *scored = keyed
        .into_iter()
        .map(|(_, _, _, index)| slots[index].take().expect("each row reordered once"))
        .collect();
}

/// Merge matched indices into byte ranges suitable for highlighting.
///
/// Each index is expanded to the grapheme that starts at or contains
/// it. Adjacent and overlapping ranges are merged. Indices are
/// expected in ascending order, as the matcher returns them.
#[must_use]
pub fn highlight_ranges(text: &str, indices: &[u32]) -> Vec<Range<usize>> {
    let mut ranges: Vec<Range<usize>> = Vec::new();
    for &raw in indices {
        let Ok(index) = usize::try_from(raw) else {
            continue;
        };
        let Some((start, grapheme)) = text
            .grapheme_indices(true)
            .find(|(start, grapheme)| *start <= index && index < *start + grapheme.len())
        else {
            continue;
        };
        let end = start + grapheme.len();
        match ranges.last_mut() {
            Some(last) if start <= last.end => last.end = last.end.max(end),
            _ => ranges.push(start..end),
        }
    }
    ranges
}

fn match_from(
    query: &str,
    text: &str,
    from_byte: usize,
    case_sensitive: bool,
    scheme: Scheme,
) -> Option<Match> {
    let mut wanted = query.chars();
    let mut want = wanted.next()?;
    let mut indices = Vec::new();
    let mut char_index = 0_usize;
    let mut ordinal = 0_usize;
    let mut first_char = None;
    let mut first_byte = None;
    let mut previous_char = None;
    let mut prefix = true;
    let mut consecutive = 0_i32;
    let mut case_exact = 0_i32;
    let mut gap_penalty = 0_i32;
    let mut complete = false;
    for (byte_index, have) in text.char_indices() {
        if byte_index < from_byte {
            char_index += 1;
            continue;
        }
        if chars_equal(want, have, case_sensitive) {
            let index = u32::try_from(grapheme_start(text, byte_index)).ok()?;
            if indices.last() != Some(&index) {
                indices.push(index);
            }
            if first_char.is_none() {
                first_char = Some(char_index);
                first_byte = Some(byte_index);
            }
            if char_index != ordinal {
                prefix = false;
            }
            if let Some(previous) = previous_char {
                if char_index == previous + 1 {
                    consecutive = consecutive.saturating_add(15);
                } else {
                    let skipped = i32::try_from(char_index - previous - 1).unwrap_or(i32::MAX);
                    gap_penalty = gap_penalty.saturating_add(skipped.min(20));
                }
            }
            if want == have {
                case_exact = case_exact.saturating_add(5);
            }
            previous_char = Some(char_index);
            ordinal += 1;
            if let Some(next) = wanted.next() {
                want = next;
            } else {
                complete = true;
                break;
            }
        }
        char_index += 1;
    }
    if !complete {
        return None;
    }
    let first_char = first_char?;
    let first_byte = first_byte?;
    let mut total = consecutive.saturating_add(case_exact);
    if text == query {
        total = total.saturating_add(100);
    }
    if prefix {
        total = total.saturating_add(60);
    }
    if is_word_boundary(text, first_byte, scheme) {
        total = total.saturating_add(40);
    }
    if scheme == Scheme::Path && first_byte == basename_start(text) {
        total = total.saturating_add(30);
    }
    total = total.saturating_sub(i32::try_from(first_char).unwrap_or(i32::MAX).min(10));
    total = total.saturating_sub(gap_penalty);
    Some(Match {
        score: total,
        indices,
    })
}

fn chars_equal(query: char, text: char, case_sensitive: bool) -> bool {
    if case_sensitive {
        query == text
    } else {
        query.to_lowercase().eq(text.to_lowercase())
    }
}

fn is_word_boundary(text: &str, byte_index: usize, scheme: Scheme) -> bool {
    if byte_index == 0 {
        return true;
    }
    let Some(current) = text[byte_index..].chars().next() else {
        return false;
    };
    let Some(previous) = text[..byte_index].chars().next_back() else {
        return true;
    };
    if matches!(previous, ' ' | '/' | '\\' | '_' | '-' | '.' | ':') {
        return true;
    }
    scheme == Scheme::Default && previous.is_lowercase() && current.is_uppercase()
}

fn basename_start(text: &str) -> usize {
    let end = text.trim_end_matches(['/', '\\']).len();
    text[..end].rfind(['/', '\\']).map_or(0, |slash| slash + 1)
}

fn grapheme_start(text: &str, byte_index: usize) -> usize {
    text.grapheme_indices(true)
        .take_while(|(start, _)| *start <= byte_index)
        .last()
        .map_or(byte_index, |(start, _)| start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::ivy::model::{CandidateId, CandidateKind, CandidatePayload};

    fn candidate(id: u64, kind: CandidateKind, label: &str) -> Candidate {
        Candidate {
            id: CandidateId(id),
            kind,
            label: label.to_owned(),
            detail: None,
            right: None,
            group: None,
            badge: None,
            preview: None,
            actions: Vec::new(),
            disabled: None,
            payload: CandidatePayload::Text(label.to_owned()),
            range: None,
        }
    }

    fn score_of(query: &str, text: &str, scheme: Scheme) -> i32 {
        score(query, text, scheme).expect("expected a match").score
    }

    fn grouped(id: u64, label: &str, group: &str) -> Candidate {
        let mut row = candidate(id, CandidateKind::File, label);
        row.group = Some(group.to_owned());
        row
    }

    #[test]
    fn grouped_sort_keeps_each_group_one_block() {
        // "zeta" scores highest overall but lives in the second group;
        // the group must move as a block, not interleave.
        let mut scored = vec![
            (grouped(0, "alpha one", "A"), 1),
            (grouped(1, "alpha two", "A"), 2),
            (grouped(2, "zeta", "B"), 30),
            (grouped(3, "beta", "B"), 3),
        ];
        sort_grouped(&mut scored);
        let groups: Vec<&str> = scored
            .iter()
            .map(|(candidate, _)| candidate.group.as_deref().expect("grouped"))
            .collect();
        assert_eq!(groups, ["B", "B", "A", "A"]);
        let labels: Vec<&str> = scored
            .iter()
            .map(|(candidate, _)| candidate.label.as_str())
            .collect();
        assert_eq!(labels, ["zeta", "beta", "alpha two", "alpha one"]);
    }

    #[test]
    fn grouped_sort_keeps_input_order_for_tied_groups() {
        let mut scored = vec![
            (grouped(0, "one", "A"), 0),
            (grouped(1, "two", "B"), 0),
            (grouped(2, "three", "A"), 0),
        ];
        sort_grouped(&mut scored);
        let labels: Vec<&str> = scored
            .iter()
            .map(|(candidate, _)| candidate.label.as_str())
            .collect();
        assert_eq!(labels, ["one", "two", "three"]);
    }

    #[test]
    fn grouped_sort_separates_ungrouped_rows_into_their_own_blocks() {
        let mut scored = vec![
            (grouped(0, "kept", "G"), 0),
            (candidate(1, CandidateKind::File, "bare"), 5),
            (grouped(2, "kept two", "G"), 0),
        ];
        sort_grouped(&mut scored);
        let labels: Vec<&str> = scored
            .iter()
            .map(|(candidate, _)| candidate.label.as_str())
            .collect();
        assert_eq!(labels, ["bare", "kept", "kept two"]);
    }

    #[test]
    fn empty_query_matches_everything() {
        let matched = score("", "anything", Scheme::Default).expect("match");
        assert_eq!(matched.score, 0);
        assert!(matched.indices.is_empty());
    }

    #[test]
    fn missing_subsequence_does_not_match() {
        assert!(score("xyz", "abc", Scheme::Default).is_none());
        assert!(score("ba", "ab", Scheme::Default).is_none());
    }

    #[test]
    fn exact_match_scores_all_bonuses() {
        assert_eq!(score_of("main", "main", Scheme::Default), 265);
    }

    #[test]
    fn prefix_match_scores_without_exact_bonus() {
        assert_eq!(score_of("mai", "main", Scheme::Default), 145);
    }

    #[test]
    fn word_boundary_bonus_applies_to_the_first_match() {
        assert_eq!(score_of("b", "foo bar", Scheme::Default), 41);
    }

    #[test]
    fn consecutive_run_adds_fifteen_per_following_char() {
        assert_eq!(score_of("ab", "abc", Scheme::Default), 125);
    }

    #[test]
    fn gap_costs_one_per_skipped_char() {
        assert_eq!(score_of("ac", "abc", Scheme::Default), 49);
    }

    #[test]
    fn gap_penalty_is_floored_at_twenty() {
        let text = format!("a{}z", "x".repeat(30));
        assert_eq!(score_of("az", &text, Scheme::Default), 30);
    }

    #[test]
    fn each_gap_is_floored_at_twenty() {
        let text = format!("a{}b{}c", "x".repeat(30), "x".repeat(30));
        assert_eq!(score_of("abc", &text, Scheme::Default), 15);
    }

    #[test]
    fn leading_gap_is_floored_at_ten() {
        let text = format!("{}z", "x".repeat(20));
        assert_eq!(score_of("z", &text, Scheme::Default), -5);
    }

    #[test]
    fn smart_case_is_insensitive_for_a_lowercase_query() {
        let matched = score("ab", "aB", Scheme::Default).expect("match");
        assert_eq!(matched.score, 120);
        assert_eq!(matched.indices, vec![0, 1]);
    }

    #[test]
    fn uppercase_query_forces_case_sensitive_matching() {
        assert_eq!(score_of("aB", "aB", Scheme::Default), 225);
        assert!(score("aB", "ab", Scheme::Default).is_none());
    }

    #[test]
    fn path_scheme_rewards_a_basename_start() {
        assert_eq!(score_of("main", "src/main.rs", Scheme::Path), 131);
        assert_eq!(score_of("main", "src/main.rs", Scheme::Default), 101);
    }

    #[test]
    fn path_scheme_finds_a_basename_after_a_multibyte_directory() {
        assert_eq!(score_of("main", "ma/\u{e9}/main", Scheme::Path), 130);
        assert_eq!(score_of("main", "ma/\u{e9}/main", Scheme::Default), 85);
    }

    #[test]
    fn path_scheme_treats_a_backslash_as_a_basename_separator() {
        assert_eq!(score_of("main", "ma\\x\\main", Scheme::Path), 130);
        assert_eq!(score_of("main", "ma\\x\\main", Scheme::Default), 85);
    }

    #[test]
    fn path_scheme_ignores_a_trailing_separator_in_the_basename() {
        assert_eq!(score_of("src", "src/", Scheme::Path), 175);
        assert_eq!(score_of("src", "a/src/", Scheme::Path), 113);
    }

    #[test]
    fn camel_boundary_counts_only_for_the_default_scheme() {
        assert_eq!(score_of("B", "camelBad", Scheme::Default), 40);
        assert_eq!(score_of("B", "camelBad", Scheme::History), 0);
        assert_eq!(score_of("B", "camelBad", Scheme::Path), 0);
    }

    #[test]
    fn unicode_comparison_does_not_normalize() {
        assert!(score("e", "\u{e9}", Scheme::Default).is_none());
        assert!(score("e", "e\u{301}", Scheme::Default).is_some());
        assert!(score("\u{e9}", "\u{e9}", Scheme::Default).is_some());
    }

    #[test]
    fn indices_are_byte_offsets() {
        let matched = score("ai", "main", Scheme::Default).expect("match");
        assert_eq!(matched.indices, vec![1, 2]);
        let matched = score("\u{e9}", "a\u{e9}", Scheme::Default).expect("match");
        assert_eq!(matched.indices, vec![1]);
    }

    #[test]
    fn indices_snap_to_the_grapheme_start() {
        let matched = score("\u{301}", "e\u{301}", Scheme::Default).expect("match");
        assert_eq!(matched.indices, vec![0]);
        let matched = score("e\u{301}", "e\u{301}", Scheme::Default).expect("match");
        assert_eq!(matched.indices, vec![0]);
    }

    #[test]
    fn equal_scores_fall_back_to_kind_then_length_then_id() {
        let mut scored = vec![
            (candidate(0, CandidateKind::Session, "a"), 10),
            (candidate(1, CandidateKind::File, "zz"), 10),
            (candidate(2, CandidateKind::File, "a"), 10),
            (candidate(3, CandidateKind::File, "bb"), 10),
            (candidate(5, CandidateKind::File, "bb"), 10),
        ];
        sort_candidates(&mut scored);
        let ids: Vec<u64> = scored.iter().map(|(c, _)| c.id.0).collect();
        assert_eq!(ids, vec![2, 1, 3, 5, 0]);
    }

    #[test]
    fn sorting_a_shuffled_input_produces_one_order() {
        let mut scored = vec![
            (candidate(3, CandidateKind::File, "same"), 7),
            (candidate(1, CandidateKind::File, "same"), 7),
            (candidate(2, CandidateKind::File, "same"), 7),
            (candidate(0, CandidateKind::File, "same"), 7),
        ];
        sort_candidates(&mut scored);
        let expected: Vec<u64> = scored.iter().map(|(c, _)| c.id.0).collect();
        scored.rotate_left(1);
        sort_candidates(&mut scored);
        let actual: Vec<u64> = scored.iter().map(|(c, _)| c.id.0).collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn highlight_merges_consecutive_indices() {
        assert_eq!(highlight_ranges("abcd", &[0, 1, 2]), vec![0..3]);
    }

    #[test]
    fn highlight_keeps_disjoint_indices_separate() {
        assert_eq!(highlight_ranges("abcd", &[0, 2]), vec![0..1, 2..3]);
    }

    #[test]
    fn highlight_uses_byte_ranges_for_multibyte_chars() {
        assert_eq!(highlight_ranges("a\u{e9}b", &[1]), vec![1..3]);
    }

    #[test]
    fn highlight_expands_to_the_whole_grapheme() {
        assert_eq!(highlight_ranges("e\u{301}x", &[0]), vec![0..3]);
    }

    #[test]
    fn highlight_expands_an_index_inside_a_grapheme() {
        assert_eq!(highlight_ranges("e\u{301}x", &[1]), vec![0..3]);
    }

    #[test]
    fn highlight_of_no_indices_is_empty() {
        assert!(highlight_ranges("text", &[]).is_empty());
    }
}
