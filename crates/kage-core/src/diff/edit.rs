//! The change an edit makes, for every client that shows one.
//!
//! [`EditDiff`] holds a change as typed hunks. It comes from the result of
//! the call ([`EditDiff::from_result`]), else from the file
//! ([`EditDiff::from_file`]), else from the input alone
//! ([`EditDiff::from_input`]).

use crate::protocol::FileChange;
use std::borrow::Cow;
use std::fmt::Write as _;
use std::ops::Range;

use serde_json::Value;

use super::{hunks_between, unified_hunks};
use crate::display::{DiffLine, Hunk, LineChange};

/// Most lines a diff opens with at once. A larger one opens by pages.
pub const WHOLE_LINES: usize = 2000;
/// Lines on one page of a diff above [`WHOLE_LINES`].
pub const PAGE_LINES: usize = 500;

/// Which version of its file an `edit` call is compared against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditSide {
    /// The file before the edit, which holds `old_str`.
    Before,
    /// The file after the edit, which holds `new_str`.
    After,
}

/// The change an `edit` call makes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditDiff {
    /// The changed regions. One that starts at line zero has no known
    /// place in its file, so its lines show no numbers.
    pub hunks: Vec<Hunk>,
    /// What the change leaves out, or why there is none to show.
    pub note: Option<String>,
    /// Number of added lines.
    pub added: usize,
    /// Number of removed lines.
    pub removed: usize,
}

impl EditDiff {
    /// The change the result of an `edit` call reports, read from its
    /// structured value.
    #[must_use]
    pub fn from_result(structured: &Value) -> Option<Self> {
        let hunks = unified_hunks(structured.get("diff")?.as_str()?)?;
        Some(Self::from_hunks(hunks))
    }

    /// The change a waiting call would make, as the host read it from the
    /// file.
    #[must_use]
    pub fn from_change(change: &FileChange) -> Self {
        let hunks = change.diff.as_deref().and_then(unified_hunks);
        Self {
            note: change.note.clone(),
            ..Self::from_hunks(hunks.unwrap_or_default())
        }
    }

    /// The change that writes `new` over a file with the text `old`.
    #[must_use]
    pub fn from_texts(old: &str, new: &str) -> Self {
        Self::from_hunks(hunks_between(
            &normalize_newlines(old),
            &normalize_newlines(new),
        ))
    }

    /// The change as a unified diff of `path`, which
    /// [`unified_hunks`] reads back.
    #[must_use]
    pub fn unified(&self, path: &str) -> String {
        let mut out = format!("--- {path}\n+++ {path}\n");
        for hunk in &self.hunks {
            let count = |skipped| {
                let lines = hunk.lines.iter();
                lines.filter(|line| line.change != skipped).count()
            };
            let side = |start: u32, count: usize| {
                let start = start.saturating_sub(u32::from(count == 0));
                format!("{start},{count}")
            };
            let old = side(hunk.old_start, count(LineChange::Added));
            let new = side(hunk.new_start, count(LineChange::Removed));
            let _ = writeln!(out, "@@ -{old} +{new} @@");
            for line in &hunk.lines {
                out.push(match line.change {
                    LineChange::Context => ' ',
                    LineChange::Added => '+',
                    LineChange::Removed => '-',
                });
                out.push_str(&line.text);
                out.push('\n');
            }
        }
        out
    }

    /// The change as whole lines of its file, where `content` is the file
    /// on `side` of the edit. `None` when a change does not fit `content`,
    /// or when it replaced lines by number and only the file after the
    /// edit is left.
    #[must_use]
    pub fn from_file(input: &Value, content: &str, side: EditSide) -> Option<Self> {
        let content = normalize_newlines(content);
        let mut splices: Vec<(Range<usize>, String)> = Vec::new();
        for change in changes(input) {
            let old = normalize_newlines(field(change, "old_str"));
            let new = normalize_newlines(field(change, "new_str"));
            if let Some((start, end)) = range_of(change) {
                if side == EditSide::After {
                    return None;
                }
                let text = normalize_newlines(field(change, "text"));
                splices.push((line_bytes(&content, start, end)?, text.into_owned()));
                continue;
            }
            let (found, other) = match side {
                EditSide::Before => (old, new),
                EditSide::After => (new, old),
            };
            if found.is_empty() {
                return None;
            }
            let all = change.get("replace_all").and_then(Value::as_bool) == Some(true);
            let before = splices.len();
            let most = if all { usize::MAX } else { 1 };
            let places = content.match_indices(found.as_ref()).take(most);
            splices.extend(places.map(|(at, text)| (at..at + text.len(), other.to_string())));
            if splices.len() == before {
                return None;
            }
        }
        splices.sort_by_key(|(range, _)| range.start);
        let mut changed = String::with_capacity(content.len());
        let mut at = 0;
        for (range, text) in &splices {
            changed.push_str(content.get(at..range.start)?);
            changed.push_str(text);
            at = range.end;
        }
        changed.push_str(&content[at..]);
        Some(Self::from_hunks(match side {
            EditSide::Before => hunks_between(&content, &changed),
            EditSide::After => hunks_between(&changed, &content),
        }))
    }

    /// The change as the input alone describes it: the old text, then the
    /// new text. Only a change of lines named by number has line numbers.
    #[must_use]
    pub fn from_input(input: &Value) -> Self {
        let mut unseen = 0;
        let hunks = changes(input)
            .map(|change| {
                let side = |key, change_of| {
                    let lines = field(change, key).lines();
                    lines.map(move |text| DiffLine {
                        change: change_of,
                        text: text.to_owned(),
                    })
                };
                if let Some((start, end)) = range_of(change) {
                    if start > 0 && end >= start {
                        unseen += end - start + 1;
                    }
                    let start = u32::try_from(start).unwrap_or(u32::MAX);
                    return Hunk {
                        old_start: start,
                        new_start: start,
                        lines: side("text", LineChange::Added).collect(),
                    };
                }
                let old = side("old_str", LineChange::Removed);
                Hunk {
                    old_start: 0,
                    new_start: 0,
                    lines: old.chain(side("new_str", LineChange::Added)).collect(),
                }
            })
            .filter(|hunk| !hunk.lines.is_empty())
            .collect();
        let mut diff = Self::from_hunks(hunks);
        diff.removed += unseen;
        diff.note = match unseen {
            0 => None,
            1 => Some("The replaced line is not shown.".to_owned()),
            _ => Some(format!(
                "The {} replaced lines are not shown.",
                group_digits(unseen)
            )),
        };
        diff
    }

    /// No change, with the reason why.
    #[must_use]
    pub fn absent(note: String) -> Self {
        Self {
            note: Some(note),
            ..Self::default()
        }
    }

    /// The change `hunks` make, with its lines counted.
    #[must_use]
    pub fn from_hunks(hunks: Vec<Hunk>) -> Self {
        let count = |change| {
            let lines = hunks.iter().flat_map(|hunk| &hunk.lines);
            lines.filter(|line| line.change == change).count()
        };
        Self {
            added: count(LineChange::Added),
            removed: count(LineChange::Removed),
            note: None,
            hunks,
        }
    }

    /// How many lines there are to show.
    #[must_use]
    pub fn len(&self) -> usize {
        self.hunks.iter().map(|hunk| hunk.lines.len()).sum()
    }

    /// Whether there is no line to show.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.hunks.iter().all(|hunk| hunk.lines.is_empty())
    }

    /// The first added or removed line.
    #[must_use]
    pub fn first_change(&self) -> usize {
        let mut lines = self.hunks.iter().flat_map(|hunk| &hunk.lines);
        let changed = |line: &DiffLine| line.change != LineChange::Context;
        lines.position(changed).unwrap_or(0)
    }

    /// How many pages the opened diff has.
    #[must_use]
    pub fn pages(&self) -> usize {
        match self.len() {
            0..=WHOLE_LINES => 1,
            lines => lines.div_ceil(PAGE_LINES),
        }
    }

    /// The lines on `page`, counted from zero.
    #[must_use]
    pub fn page(&self, page: usize) -> Range<usize> {
        let len = self.len();
        if len <= WHOLE_LINES {
            return 0..len;
        }
        let start = page.min(self.pages() - 1) * PAGE_LINES;
        start..(start + PAGE_LINES).min(len)
    }

    /// Bytes of text the diff keeps in memory.
    #[must_use]
    pub fn text_bytes(&self) -> usize {
        let lines = self.hunks.iter().flat_map(|hunk| &hunk.lines);
        lines.map(|line| line.text.len()).sum()
    }
}

/// The changes of an `edit` input: its `changes` list, else the input
/// itself.
fn changes(input: &Value) -> impl Iterator<Item = &Value> {
    let list = input.get("changes").and_then(Value::as_array);
    let single = list.is_none().then_some(input);
    list.into_iter().flatten().chain(single)
}

/// The first and the last line a change replaces by number.
fn range_of(change: &Value) -> Option<(usize, usize)> {
    let range = change.get("range")?;
    let bound = |key| {
        let line = range.get(key).and_then(Value::as_u64).unwrap_or(0);
        usize::try_from(line).unwrap_or(usize::MAX)
    };
    Some((bound("start"), bound("end")))
}

/// The bytes of the lines `start` to `end` of `content`, counted from one.
fn line_bytes(content: &str, start: usize, end: usize) -> Option<Range<usize>> {
    if start == 0 || end < start {
        return None;
    }
    let mut at = 0;
    let mut from = None;
    for (index, line) in content.split_inclusive('\n').enumerate().take(end) {
        if index + 1 == start {
            from = Some(at);
        }
        at += line.len();
        if index + 1 == end {
            return Some(from?..at);
        }
    }
    None
}

/// `n` with a comma between groups of three digits.
#[must_use]
pub fn group_digits(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn field<'a>(input: &'a Value, key: &str) -> &'a str {
    input.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// `text` with the line endings the edit tool matches with.
fn normalize_newlines(text: &str) -> Cow<'_, str> {
    if text.contains("\r\n") {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(text)
    }
}
