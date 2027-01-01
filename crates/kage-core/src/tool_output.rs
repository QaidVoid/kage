//! The limit on the text one tool call puts into the conversation.
//!
//! Every request sends the whole conversation again, so each result is paid
//! for on every step after it. A longer result is cut to the limit, and its
//! whole text goes to a file that the note at the cut names.

use std::io;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::image::human_bytes;

/// The most bytes of JSON a structured value of a tool keeps on its way to
/// clients. The model never reads it, so the limit on the text of a result
/// does not apply to it.
pub const MAX_STRUCTURED_BYTES: usize = 100_000;

/// How many whole outputs a session keeps. Saving one more removes the
/// oldest.
const SAVED_OUTPUTS: usize = 50;

/// The longest file name made from the id of a call, without the extension.
const NAME_BYTES: usize = 100;

/// How far a cut moves back or ahead to reach a line end.
const LINE_END_NEAR: usize = 1_000;

const NOTE_START: &str = "[... ";
const NOTE_MIDDLE: &str = " left out here. ";
const NOTE_END: &str = " ...]";

/// The most text one tool call puts into the conversation, whichever of the
/// two it reaches first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputLimits {
    /// The most bytes (`tools.max_output_bytes`). Default 50000.
    #[serde(rename = "max_output_bytes")]
    pub bytes: usize,
    /// The most lines (`tools.max_output_lines`). Default 2000.
    #[serde(rename = "max_output_lines")]
    pub lines: usize,
}

/// The fewest and the most bytes a result may be limited to. The first
/// leaves room for the note at a cut and for the first and last line of an
/// agent's report, the second for the result in a line of a session file.
const BYTES: RangeInclusive<usize> = 4_000..=2_000_000;

/// The fewest lines a result may be limited to, for the same lines.
const FEWEST_LINES: usize = 20;

impl Default for OutputLimits {
    fn default() -> Self {
        Self {
            bytes: 50_000,
            lines: 2_000,
        }
    }
}

/// Which part of a result that is too long stays. Both keep some of the
/// start and some of the end.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Keep {
    /// The first two thirds and the last third.
    #[default]
    Start,
    /// The first quarter and the last three quarters, for output whose end
    /// says how it went.
    End,
}

impl OutputLimits {
    /// The widest limits a config may set.
    pub const WIDEST: Self = Self {
        bytes: *BYTES.end(),
        lines: usize::MAX,
    };

    /// Whether the config sets nothing else.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Refuses limits that no cut result could keep.
    ///
    /// # Errors
    ///
    /// A message that names the setting and what it may be.
    pub fn validate(self) -> Result<(), String> {
        if !BYTES.contains(&self.bytes) {
            return Err(format!(
                "tools.max_output_bytes ({}) must be from {} to {}",
                self.bytes,
                BYTES.start(),
                BYTES.end()
            ));
        }
        if self.lines < FEWEST_LINES {
            return Err(format!(
                "tools.max_output_lines ({}) must be at least {FEWEST_LINES}",
                self.lines
            ));
        }
        Ok(())
    }

    /// Whether `text` is within the limits.
    #[must_use]
    pub fn fit(self, text: &str) -> bool {
        text.len() <= self.bytes && text.lines().count() <= self.lines
    }

    /// `text` within the limits. Text that is too long is first written to a
    /// file in `dir` named for `call`, and the note at the cut names that
    /// file. Without a `dir`, or when the file cannot be written, the note
    /// says that the rest is gone. Keys kage knows are masked in what is
    /// written and cut.
    #[must_use]
    pub fn apply(self, text: String, keep: Keep, dir: Option<&Path>, call: &str) -> String {
        if self.fit(&text) {
            return text;
        }
        let text = crate::secrets::redact(text);
        let saved = dir.and_then(|dir| save(dir, call, &text).ok());
        self.cut(&text, keep, saved.as_deref())
    }

    /// `text` cut to the limits at line ends where one is near, with one
    /// line in between that says how much is missing and that `saved` holds
    /// all of it. Text within the limits comes back as it is, and so does
    /// text that was cut before.
    #[must_use]
    pub fn cut(self, text: &str, keep: Keep, saved: Option<&Path>) -> String {
        if self.fit(text) {
            return text.to_owned();
        }
        let longest_note = note(usize::MAX, usize::MAX, saved).len() + "\n\n".len();
        let bytes = self.bytes.saturating_sub(longest_note);
        let lines = self.lines.saturating_sub(1);
        let share = |whole: usize| match keep {
            Keep::Start => whole / 3 * 2,
            Keep::End => whole / 4,
        };
        let head = head_end(text, share(bytes), share(lines));
        let tail = tail_start(text, bytes - share(bytes), lines - share(lines)).max(head);
        let (start, missing, end) = (&text[..head], &text[head..tail], &text[tail..]);
        let missing_lines = missing.bytes().filter(|&byte| byte == b'\n').count();
        let line_end = if start.is_empty() || start.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        let note = note(missing_lines, missing.len(), saved);
        format!("{start}{line_end}{note}\n{end}")
    }
}

/// Where the first `lines` lines of `text` end, or an earlier place that
/// leaves at most `bytes` bytes before it.
fn head_end(text: &str, bytes: usize, lines: usize) -> usize {
    let by_lines = text
        .match_indices('\n')
        .nth(lines.saturating_sub(1))
        .map_or(text.len(), |(at, _)| at + 1);
    if by_lines <= bytes {
        return by_lines;
    }
    let end = char_start(text, bytes);
    let near = char_start(text, end.saturating_sub(LINE_END_NEAR));
    text[near..end].rfind('\n').map_or(end, |at| near + at + 1)
}

/// Where the last `lines` lines of `text` start, or a later place that
/// leaves at most `bytes` bytes after it.
fn tail_start(text: &str, bytes: usize, lines: usize) -> usize {
    let closed = text.strip_suffix('\n').unwrap_or(text);
    let by_lines = closed
        .rmatch_indices('\n')
        .nth(lines.saturating_sub(1))
        .map_or(0, |(at, _)| at + 1);
    if text.len() - by_lines <= bytes {
        return by_lines;
    }
    let mut start = text.len() - bytes;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let near = char_start(text, (start + LINE_END_NEAR).min(closed.len()));
    text[start..near.max(start)]
        .find('\n')
        .map_or(start, |at| start + at + 1)
}

/// The start of the character at byte `at` of `text`.
#[must_use]
pub fn char_start(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// The line that stands where `lines` lines of `bytes` bytes were left out.
/// It gives the size alone when `lines` is 0.
#[must_use]
pub fn note(lines: usize, bytes: usize, saved: Option<&Path>) -> String {
    let size = human_bytes(bytes);
    let amount = match lines {
        0 => size,
        1 => format!("1 line ({size})"),
        _ => format!("{} lines ({size})", grouped(lines)),
    };
    let rest = where_the_rest_is(saved);
    format!("{NOTE_START}{amount}{NOTE_MIDDLE}{rest}{NOTE_END}")
}

/// What the model is told of the rest of an output: how to read it in the
/// file `saved`, or that there is none.
#[must_use]
pub fn where_the_rest_is(saved: Option<&Path>) -> String {
    match saved {
        Some(path) => format!(
            "The whole output is in {}. Read the part you need with start_line and end_line, \
             or search it with grep.",
            path.display()
        ),
        None => "It was not saved, so ask for less at a time to see it.".to_owned(),
    }
}

/// Whether [`OutputLimits::cut`] left something out of `text`.
#[must_use]
pub fn was_cut(text: &str) -> bool {
    text.lines().any(|line| {
        line.strip_prefix(NOTE_START)
            .and_then(|line| line.strip_suffix(NOTE_END))
            .is_some_and(|line| line.contains(NOTE_MIDDLE))
    })
}

/// Writes the whole `text` of `call` to a file in `dir` that only the user
/// can read, and removes the oldest files past the number a session keeps.
/// A name that is taken is not used again, because an earlier note still
/// points at it.
///
/// # Errors
///
/// When the folder or the file cannot be written.
pub fn save(dir: &Path, call: &str, text: &str) -> io::Result<PathBuf> {
    let name = file_name(call);
    let mut path = dir.join(format!("{name}.txt"));
    if path.exists() {
        path = dir.join(format!("{name}-{}.txt", ulid::Ulid::generate()));
    }
    std::fs::create_dir_all(dir)?;
    crate::fsutil::atomic_write_private(&path, text.as_bytes())?;
    remove_oldest(dir, &path);
    Ok(path)
}

/// `call` as a file name: letters, digits, `-` and `_`, and nothing else a
/// model or a server put into the id.
fn file_name(call: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
    let name: String = call
        .chars()
        .take(NAME_BYTES)
        .map(|c| if safe(c) { c } else { '_' })
        .collect();
    if name.is_empty() {
        "call".to_owned()
    } else {
        name
    }
}

fn remove_oldest(dir: &Path, newest: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok().filter(std::fs::Metadata::is_file)?;
            Some((meta.modified().ok()?, entry.path()))
        })
        .filter(|(_, path)| path != newest)
        .collect();
    files.sort_unstable();
    let extra = (files.len() + 1).saturating_sub(SAVED_OUTPUTS);
    for (_, path) in files.into_iter().take(extra) {
        let _ = std::fs::remove_file(path);
    }
}

/// `n` with a comma between every three digits, as in `3,210`.
#[must_use]
pub fn grouped(n: impl std::fmt::Display) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: OutputLimits = OutputLimits {
        bytes: 5_000,
        lines: 100,
    };

    fn numbered(lines: usize) -> String {
        let lines: Vec<String> = (1..=lines).map(|n| format!("line {n}")).collect();
        lines.join("\n") + "\n"
    }

    #[test]
    fn text_within_the_limits_is_unchanged_and_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        for text in [
            String::new(),
            "x".repeat(LIMITS.bytes),
            "\n".repeat(LIMITS.lines),
            numbered(LIMITS.lines),
        ] {
            let out = LIMITS.apply(text.clone(), Keep::Start, Some(dir.path()), "call");
            assert_eq!(out, text);
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_cut_result_is_within_the_limits_and_stays_as_it_is_when_cut_again() {
        for text in [
            numbered(5_000),
            format!("{}\n", "y".repeat(90)).repeat(300),
            "x".repeat(20_000),
            "\u{e9}".repeat(20_000),
            format!("a\n{}\nb", "\u{1f600}".repeat(9_000)),
            "\n".repeat(9_000),
        ] {
            for keep in [Keep::Start, Keep::End] {
                for saved in [None, Some(Path::new("/a/b/output/call_1.txt"))] {
                    let cut = LIMITS.cut(&text, keep, saved);
                    assert!(LIMITS.fit(&cut), "{} bytes", cut.len());
                    assert!(was_cut(&cut));
                    assert_eq!(LIMITS.cut(&cut, keep, saved), cut);
                }
            }
        }
    }

    /// The parts that stay are whole lines, and together with the lines the
    /// note counts they are all lines there were.
    #[test]
    fn a_cut_falls_on_line_ends_and_counts_what_it_left_out() {
        let text = numbered(5_000);
        let cut = LIMITS.cut(&text, Keep::Start, None);
        let (start, rest) = cut.split_once("[... ").unwrap();
        let (note, end) = rest.split_once(" ...]\n").unwrap();
        assert!(text.starts_with(start) && start.ends_with('\n'));
        assert!(text.ends_with(end) && text.contains(&format!("\n{end}")));
        assert!(start.len() > end.len());
        let kept = start.lines().count() + end.lines().count();
        assert_eq!(kept, 99);
        assert!(note.starts_with("4,901 lines ("), "{note}");
    }

    #[test]
    fn output_whose_end_matters_keeps_more_of_the_end() {
        let text = numbered(5_000);
        let cut = LIMITS.cut(&text, Keep::End, None);
        let (start, end) = cut.split_once("[... ").unwrap();
        assert_eq!(start.lines().count(), 24);
        assert!(end.ends_with("\nline 4999\nline 5000\n"));
        assert!(end.contains("\nline 4926\n"));
    }

    #[test]
    fn a_taken_name_is_not_written_again() {
        let dir = tempfile::tempdir().unwrap();
        let first = save(dir.path(), "../call:1", "one").unwrap();
        let second = save(dir.path(), "../call:1", "two").unwrap();
        assert_eq!(first, dir.path().join("___call_1.txt"));
        assert_ne!(first, second);
        assert_eq!(std::fs::read_to_string(first).unwrap(), "one");
        assert_eq!(std::fs::read_to_string(second).unwrap(), "two");
    }

    #[cfg(unix)]
    #[test]
    fn only_the_user_can_read_a_saved_output() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = save(&dir.path().join("output"), "call", "one").unwrap();
        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn one_saved_output_too_many_removes_the_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let age = |path: &Path, secs| {
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(now - std::time::Duration::from_secs(secs))
                .unwrap();
        };
        let saved: Vec<PathBuf> = (0..50)
            .map(|n| {
                let path = save(dir.path(), &format!("call_{n}"), "text").unwrap();
                age(&path, if n == 7 { 900 } else { 100 });
                path
            })
            .collect();
        assert!(saved.iter().all(|path| path.exists()));
        let last = save(dir.path(), "last", "text").unwrap();
        assert!(last.exists());
        assert!(!saved[7].exists(), "the oldest is gone");
        assert_eq!(saved.iter().filter(|path| path.exists()).count(), 49);
    }

    #[test]
    fn a_result_is_still_cut_when_its_file_cannot_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let taken = dir.path().join("output");
        std::fs::write(&taken, "a file").unwrap();
        let cut = LIMITS.apply(numbered(5_000), Keep::Start, Some(&taken), "call");
        assert!(LIMITS.fit(&cut) && was_cut(&cut));
        assert!(!cut.contains("output is in"), "{cut}");
    }
}
