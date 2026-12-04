//! The find bar's pure matching model.
//!
//! The bar searches the plain lines of the active transcript, case
//! insensitively, and keeps the matching row indexes plus which match the
//! counter points at. [`FindState`] is the whole state machine; the smudge
//! view in [`super::overlays`] binds it to signals, and the bridge keeps the
//! matches in sync with the transcript as it streams.
//!
//! The transcript view owns its own rows, so the tint a match takes cannot be
//! applied here without changing that view. This module names the rows and
//! the current one; see the task report for the exact transcript change.

/// The label the find bar shows beside its field.
pub const FIND_LABEL: &str = "Find in chat";

/// The row indexes `query` matches in `lines`, case insensitively.
///
/// An empty query matches nothing, so opening the bar does not tint every
/// row. The result is in transcript order.
#[must_use]
pub fn find_matches(lines: &[String], query: &str) -> Vec<usize> {
    let needle = query.to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| line.to_lowercase().contains(&needle).then_some(index))
        .collect()
}

/// The match index one step from `current`, wrapping at the ends.
///
/// No matches stays at zero. A backward step from the first match wraps to
/// the last, and a forward step from the last wraps to the first.
#[must_use]
pub fn step_match(current: usize, total: usize, back: bool) -> usize {
    if total == 0 {
        return 0;
    }
    let at = current % total;
    if back {
        (at + total - 1) % total
    } else {
        (at + 1) % total
    }
}

/// The counter the bar renders, one based on both ends.
#[must_use]
pub fn counter_text(current: usize, total: usize) -> String {
    if total == 0 {
        "0 / 0".to_owned()
    } else {
        format!("{} / {total}", current + 1)
    }
}

/// Whether the row at `index` is one of the matches.
#[must_use]
pub fn is_match(matches: &[usize], index: usize) -> bool {
    matches.contains(&index)
}

/// Whether the row at `index` is the match the counter points at.
#[must_use]
pub fn is_current(matches: &[usize], current: usize, index: usize) -> bool {
    matches.get(current) == Some(&index)
}

/// The find bar's pure state: whether it shows, the query, the matched row
/// indexes and the current match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FindState {
    open: bool,
    query: String,
    matches: Vec<usize>,
    current: usize,
}

impl FindState {
    /// A closed bar over an empty query.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the bar shows.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// The query the lines are searched by.
    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    /// The matched row indexes, in transcript order.
    #[must_use]
    pub fn matches(&self) -> &[usize] {
        &self.matches
    }

    /// Which match the counter points at.
    #[must_use]
    pub fn current(&self) -> usize {
        self.current
    }

    /// The counter's two numbers: which match and how many.
    #[must_use]
    pub fn counter(&self) -> (usize, usize) {
        (self.current, self.matches.len())
    }

    /// Opens the bar over a fresh query.
    pub fn open(&mut self) {
        self.open = true;
        self.query.clear();
        self.matches.clear();
        self.current = 0;
    }

    /// Closes the bar and clears the tint.
    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.matches.clear();
        self.current = 0;
    }

    /// Sets the query and re-matches against `lines`.
    pub fn set_query(&mut self, query: impl Into<String>, lines: &[String]) {
        self.query = query.into();
        self.rematch(lines);
    }

    /// Re-matches the current query against `lines`. The current match stays
    /// put while it still exists, otherwise it returns to the first match.
    pub fn rematch(&mut self, lines: &[String]) {
        if !self.open {
            return;
        }
        self.matches = find_matches(lines, &self.query);
        if self.current >= self.matches.len() {
            self.current = 0;
        }
    }

    /// Steps to the next or previous match and returns its row index.
    pub fn step(&mut self, back: bool) -> Option<usize> {
        if self.matches.is_empty() {
            return None;
        }
        self.current = step_match(self.current, self.matches.len(), back);
        self.matches.get(self.current).copied()
    }

    /// The row the counter points at, when there is one.
    #[must_use]
    pub fn current_row(&self) -> Option<usize> {
        self.matches.get(self.current).copied()
    }
}
