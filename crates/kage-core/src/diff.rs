//! Line and word differences between two texts.
//!
//! [`hunks_between`] and [`unified_hunks`] give the changed regions of a
//! file as typed [`Hunk`]s, and [`changed_words`] says which parts of a
//! changed line differ. Every client draws its diffs from these, so an
//! edit reads the same everywhere.

use std::collections::HashMap;
use std::ops::Range;
use std::time::Duration;

use similar::{ChangeTag, DiffOp, TextDiff};

use crate::display::{DiffLine, Hunk, LineChange};

mod edit;

pub use edit::{EditDiff, EditSide, PAGE_LINES, WHOLE_LINES, group_digits};

/// Unchanged lines kept around each change.
const CONTEXT: usize = 3;
/// Longest time a line diff looks for the smallest change. Past it the
/// diff is still correct, but may show more lines than it has to.
const DEADLINE: Duration = Duration::from_millis(200);
/// How far around the drawn lines a changed run is followed to find the
/// line each one replaces.
const PAIR_REACH: usize = 200;
/// Longest line that is compared word by word.
const MAX_WORD_LINE: usize = 2000;

/// The changed regions between `old` and `new`, each with up to three
/// unchanged lines around it. Empty when the texts have the same lines.
#[must_use]
pub fn hunks_between(old: &str, new: &str) -> Vec<Hunk> {
    let diff = TextDiff::configure().timeout(DEADLINE).diff_lines(old, new);
    let start = |index: usize| u32::try_from(index + 1).unwrap_or(u32::MAX);
    diff.grouped_ops(CONTEXT)
        .iter()
        .filter_map(|ops| {
            let first = ops.first()?;
            let lines = ops
                .iter()
                .flat_map(|op| diff.iter_changes(op))
                .map(|change| DiffLine {
                    change: match change.tag() {
                        ChangeTag::Equal => LineChange::Context,
                        ChangeTag::Delete => LineChange::Removed,
                        ChangeTag::Insert => LineChange::Added,
                    },
                    text: change.value().trim_end_matches(['\r', '\n']).to_owned(),
                })
                .collect();
            Some(Hunk {
                old_start: start(first.old_range().start),
                new_start: start(first.new_range().start),
                lines,
            })
        })
        .collect()
}

/// The hunks of the unified `diff` of one file. `None` when it has none,
/// or when a hunk does not hold the lines its header counts.
#[must_use]
pub fn unified_hunks(diff: &str) -> Option<Vec<Hunk>> {
    let mut lines = diff.lines();
    lines.next()?.strip_prefix("--- ")?;
    lines.next()?.strip_prefix("+++ ")?;
    let mut hunks = Vec::new();
    while let Some(header) = lines.next() {
        if header.starts_with('\\') {
            continue;
        }
        let (ranges, _) = header.strip_prefix("@@ -")?.split_once(" @@")?;
        let (old, new) = ranges.split_once(" +")?;
        let (old_start, mut old_left) = side(old)?;
        let (new_start, mut new_left) = side(new)?;
        let mut held = Vec::new();
        while old_left > 0 || new_left > 0 {
            let line = lines.next()?;
            let change = match line.chars().next()? {
                ' ' => LineChange::Context,
                '+' => LineChange::Added,
                '-' => LineChange::Removed,
                '\\' => continue,
                _ => return None,
            };
            if change != LineChange::Added {
                old_left = old_left.checked_sub(1)?;
            }
            if change != LineChange::Removed {
                new_left = new_left.checked_sub(1)?;
            }
            held.push(DiffLine {
                change,
                text: line[1..].to_owned(),
            });
        }
        hunks.push(Hunk {
            old_start,
            new_start,
            lines: held,
        });
    }
    (!hunks.is_empty()).then_some(hunks)
}

/// The first line and the line count of one side of a hunk header. An
/// empty side names the line before it.
fn side(side: &str) -> Option<(u32, u32)> {
    let (start, count) = match side.split_once(',') {
        Some((start, count)) => (start, count.parse().ok()?),
        None => (side, 1),
    };
    let start: u32 = start.parse().ok()?;
    let start = if count == 0 {
        start.checked_add(1)?
    } else {
        start
    };
    Some((start, count))
}

/// The byte ranges of `old` and of `new` that differ, in whole words.
/// Both are empty when the lines have too little in common for the parts
/// to help, or when one is too long to compare.
#[must_use]
pub fn changed_words(old: &str, new: &str) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    if old.len().max(new.len()) > MAX_WORD_LINE {
        return (Vec::new(), Vec::new());
    }
    let (old_words, new_words) = (words(old), words(new));
    let diff = TextDiff::configure().diff_slices(&old_words, &new_words);
    let (mut removed, mut added) = (Vec::new(), Vec::new());
    let (mut old_at, mut new_at, mut shared) = (0, 0, 0);
    let inked = |words: &[&str]| words.iter().map(|word| word.trim().len()).sum::<usize>();
    for op in diff.ops() {
        let (from, to) = (&old_words[op.old_range()], &new_words[op.new_range()]);
        let (old_len, new_len) = (length(from), length(to));
        if matches!(op, DiffOp::Equal { .. }) {
            shared += inked(from);
        } else {
            extend(&mut removed, old, old_at..old_at + old_len);
            extend(&mut added, new, new_at..new_at + new_len);
        }
        old_at += old_len;
        new_at += new_len;
    }
    if shared * 3 < inked(&old_words).max(inked(&new_words)) {
        return (Vec::new(), Vec::new());
    }
    (removed, added)
}

fn length(words: &[&str]) -> usize {
    words.iter().map(|word| word.len()).sum()
}

/// Adds `range` to `ranges`, joined to the last one when only blanks
/// stand between them.
fn extend(ranges: &mut Vec<Range<usize>>, text: &str, range: Range<usize>) {
    if range.is_empty() {
        return;
    }
    match ranges.last_mut() {
        Some(last) if text[last.end..range.start].trim().is_empty() => last.end = range.end,
        _ => ranges.push(range),
    }
}

/// `line` cut into words, runs of blanks, and single other characters.
fn words(line: &str) -> Vec<&str> {
    let kind = |c: char| match c {
        c if c.is_alphanumeric() || c == '_' => 0,
        c if c.is_whitespace() => 1,
        _ => 2,
    };
    let mut out = Vec::new();
    let mut start = 0;
    let mut last = None;
    for (at, c) in line.char_indices() {
        let now = kind(c);
        if last.is_some_and(|last| last != now || now == 2) {
            out.push(&line[start..at]);
            start = at;
        }
        last = Some(now);
    }
    if start < line.len() {
        out.push(&line[start..]);
    }
    out
}

/// The line numbers before and after the change of each line `range` of
/// `hunk`. A line on one side only holds the number the other side is at.
#[must_use]
pub fn line_numbers(hunk: &Hunk, range: &Range<usize>) -> Vec<(u64, u64)> {
    let before = |change| {
        let lines = hunk.lines[..range.start].iter();
        lines.filter(|line| line.change != change).count() as u64
    };
    let mut old = u64::from(hunk.old_start) + before(LineChange::Added);
    let mut new = u64::from(hunk.new_start) + before(LineChange::Removed);
    let lines = hunk.lines[range.clone()].iter();
    lines
        .map(|line| {
            let numbers = (old, new);
            old += u64::from(line.change != LineChange::Added);
            new += u64::from(line.change != LineChange::Removed);
            numbers
        })
        .collect()
}

/// The line of each side on every row of a side-by-side diff: unchanged
/// lines on both, and removed lines next to the added ones after them.
#[must_use]
pub fn pairs(lines: &[DiffLine], range: Range<usize>) -> Vec<(Option<usize>, Option<usize>)> {
    let mut out = Vec::new();
    let mut at = range.start;
    while at < range.end {
        if lines[at].change == LineChange::Context {
            out.push((Some(at), Some(at)));
            at += 1;
            continue;
        }
        let (removed, added) = run(lines, at, range.end);
        for row in 0..removed.len().max(added.len()) {
            let nth = |side: &Range<usize>| side.clone().nth(row);
            out.push((nth(&removed), nth(&added)));
        }
        at = added.end;
    }
    out
}

/// The removed lines from `at` and the added lines after them, before
/// `end`.
fn run(lines: &[DiffLine], at: usize, end: usize) -> (Range<usize>, Range<usize>) {
    let until = |from: usize, change| {
        let rest = lines[from..end].iter();
        from + rest.take_while(|line| line.change == change).count()
    };
    let middle = until(at, LineChange::Removed);
    (at..middle, middle..until(middle, LineChange::Added))
}

/// The changed words of the lines `range` of a hunk, by line. Each line is
/// compared with the one it replaces or is replaced by. A run of changes
/// that goes more than 200 lines past `range` is left alone, since the
/// line that belongs to it is not known.
#[must_use]
pub fn paired_words(lines: &[DiffLine], range: &Range<usize>) -> HashMap<usize, Vec<Range<usize>>> {
    let mut words = HashMap::new();
    let from = range.start.saturating_sub(PAIR_REACH);
    let end = (range.end + PAIR_REACH).min(lines.len());
    let mut at = from;
    while at < range.end {
        if lines[at].change == LineChange::Context {
            at += 1;
            continue;
        }
        let (removed, added) = run(lines, at, end);
        at = added.end;
        let cut = (removed.start == from && from > 0) || (removed.end == end && end < lines.len());
        if cut {
            continue;
        }
        for (old, new) in removed.zip(added) {
            if !range.contains(&old) && !range.contains(&new) {
                continue;
            }
            let (gone, came) = changed_words(&lines[old].text, &lines[new].text);
            words.insert(old, gone);
            words.insert(new, came);
        }
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marked(old: &str, new: &str) -> (Vec<String>, Vec<String>) {
        let (removed, added) = changed_words(old, new);
        let cut = |text: &str, ranges: Vec<Range<usize>>| {
            ranges.into_iter().map(|r| text[r].to_owned()).collect()
        };
        (cut(old, removed), cut(new, added))
    }

    #[test]
    fn only_the_changed_words_of_a_line_are_marked() {
        let (old, new) = marked("let total = count(rows);", "let total = count(lines) + 1;");
        assert_eq!(old, ["rows"]);
        assert_eq!(new, ["lines", " + 1"]);
    }

    #[test]
    fn a_change_of_indentation_marks_the_blanks() {
        assert_eq!(marked("  run();", "    run();").1, ["    "]);
    }

    #[test]
    fn lines_with_little_in_common_mark_no_words() {
        assert_eq!(marked("use std::fs;", "return Ok(None);"), (vec![], vec![]));
    }

    #[test]
    fn hunks_carry_line_numbers_and_context_and_read_back_from_a_unified_diff() {
        let old: Vec<String> = (1..=20).map(|n| format!("line {n}\n")).collect();
        let old = old.concat();
        let new = old.replace("line 10\n", "ten\nand more\n");
        let hunks = hunks_between(&old, &new);
        assert_eq!(hunks.len(), 1);
        assert_eq!((hunks[0].old_start, hunks[0].new_start), (7, 7));
        assert_eq!(hunks[0].lines.len(), 9);
        let diff = TextDiff::from_lines(&old, &new);
        let unified = format!("--- a\n+++ b\n{}", diff.unified_diff());
        assert_eq!(unified_hunks(&unified).as_ref(), Some(&hunks));

        let from_nothing = hunks_between("", "a\nb\n");
        for hunks in [hunks, from_nothing] {
            let written = EditDiff::from_hunks(hunks.clone()).unified("a.rs");
            assert_eq!(unified_hunks(&written), Some(hunks));
        }
    }

    #[test]
    fn windows_line_endings_do_not_show_in_the_lines() {
        let hunks = hunks_between("a\r\nb\r\n", "a\r\nc\r\n");
        let lines: Vec<&str> = hunks[0].lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(lines, ["a", "b", "c"]);
    }
}
