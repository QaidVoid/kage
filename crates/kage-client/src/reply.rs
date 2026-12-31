//! How a client shows a reply while it is still being written.
//!
//! A burst of text appears over a few steps, and a table waits until all of
//! it has arrived, because its columns would move with every row.

use std::time::Duration;

use pulldown_cmark::{Event, Options, Parser, Tag};

/// How often a reply shows more of its text. A step costs one parse of the
/// Markdown.
pub const STEP: Duration = Duration::from_millis(50);

/// The characters each step shows while a reply keeps up: 600 a second,
/// more than most models write, so their text is not held back.
const STEADY: usize = 30;

/// The characters waiting above which a reply catches up, showing a quarter
/// of them in each step. A burst of 2,000 characters is on screen within 0.8
/// seconds.
const BACKLOG: usize = 120;

/// How long text may wait for a step. Steps stop for a conversation that is
/// off screen, and the first one after that shows everything.
const LAPSE: Duration = Duration::from_millis(500);

/// How many of the `waiting` characters the next step shows, when it runs
/// `late` after it was due.
#[must_use]
pub fn next_characters(waiting: usize, late: Duration) -> usize {
    if late > LAPSE {
        waiting
    } else if waiting > BACKLOG {
        (waiting / 4).max(STEADY)
    } else {
        waiting.min(STEADY)
    }
}

/// Where the table starts that `text` ends in the middle of. Last lines of a
/// last paragraph that start with a pipe count too, as the header of a table
/// to come.
#[must_use]
pub fn open_table(text: &str) -> Option<usize> {
    if text.ends_with("\n\n") {
        return None;
    }
    let mut piped = text.len();
    for line in text.split_inclusive('\n').rev() {
        if !line.starts_with('|') {
            break;
        }
        piped -= line.len();
    }
    let written = text.trim_end().len();
    Parser::new_ext(text, Options::ENABLE_TABLES)
        .into_offset_iter()
        .filter(|(_, range)| range.end >= written)
        .find_map(|(event, range)| match event {
            Event::Start(Tag::Table(_)) => Some(range.start),
            Event::Start(Tag::Paragraph) if piped < text.len() => Some(piped),
            _ => None,
        })
}

/// What stands in for `table`, the lines from [`open_table`] on, until it is
/// complete.
#[must_use]
pub fn table_note(table: &str) -> String {
    match table.lines().count().saturating_sub(2) {
        0 => "Writing a table".to_owned(),
        1 => "Writing a table, 1 row so far".to_owned(),
        rows => format!("Writing a table, {rows} rows so far"),
    }
}
