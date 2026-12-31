//! The change an `edit` call makes, and how diffs are drawn.
//!
//! [`EditDiff`] holds a change as typed hunks. It comes from the result of
//! the call ([`EditDiff::from_result`]), else from the file
//! ([`EditDiff::from_file`]), else from the input alone
//! ([`EditDiff::from_input`]).
//!
//! Edit rows, approvals and the diffs of packages share one renderer. It
//! draws only the lines it is asked for, so the cost of a row does not grow
//! with the change behind it. A changed line keeps its `+` or `-`, so a
//! theme without colors reads the same.

use std::collections::HashMap;
use std::ops::Range;

use kage_core::diff::{changed_words, hunks_between, unified_hunks};
use kage_core::display::{DiffLine, Hunk, LineChange};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;

use super::DECORATION_MARKER;
use super::display::{break_row, cells, push_clean};
use super::tool_view::{field, normalize_newlines};
use crate::theme::Theme;

/// Fewest columns of a conversation that shows both sides of a diff next
/// to each other.
pub const SPLIT_WIDTH: u16 = 140;
/// Most lines a diff opens with at once. A larger one opens by pages.
pub const WHOLE_LINES: usize = 2000;
/// Lines on one page of a diff above [`WHOLE_LINES`].
pub const PAGE_LINES: usize = 500;

/// Fewest cells a diff needs to number its lines.
const NUMBERED_WIDTH: usize = 40;
/// Fewest cells of text beside the sign. With less room the sign gets a
/// row of its own above the text.
const MIN_TEXT: usize = 4;
/// Most bytes one line is drawn with. The rest is cut with a mark.
const MAX_LINE: usize = 8 * 1024;
/// How far around the drawn lines a changed run is followed to find the
/// line each one replaces.
const PAIR_REACH: usize = 200;
/// How much of its color a changed line, and a changed word, mixes into
/// the background.
const LINE_TINT: u16 = 13;
const WORD_TINT: u16 = 34;
/// What stands for the unchanged lines between two hunks.
const GAP: &str = "\u{22ee}";
/// What stands between the two sides.
const DIVIDER: &str = " \u{2502} ";
const CUT: &str = "...";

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

    fn from_hunks(hunks: Vec<Hunk>) -> Self {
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
    pub(crate) fn first_change(&self) -> usize {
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
    pub(crate) fn text_bytes(&self) -> usize {
        let lines = self.hunks.iter().flat_map(|hunk| &hunk.lines);
        lines.map(|line| line.text.len()).sum()
    }

    /// The lines `range` of the diff, drawn as `look` says, with a mark
    /// between hunks.
    pub(crate) fn rows(&self, range: Range<usize>, look: &DiffLook<'_>) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        let mut first = 0;
        for hunk in &self.hunks {
            if first >= range.end {
                break;
            }
            let last = first + hunk.lines.len();
            let start = range.start.max(first);
            if start < last {
                if !out.is_empty() {
                    let muted = Style::default().fg(look.theme.muted_fg);
                    out.push(Line::styled(GAP, muted));
                }
                out.extend(hunk_rows(
                    hunk,
                    start - first..range.end.min(last) - first,
                    look,
                ));
            }
            first = last;
        }
        out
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

/// How the lines of a diff are drawn.
pub(crate) struct DiffLook<'a> {
    /// The colors.
    pub(crate) theme: &'a Theme,
    /// Cells a row may take.
    pub(crate) width: usize,
    /// Whether both sides show next to each other where a change has two.
    pub(crate) split: bool,
    /// Whether a long line continues on the next row instead of being cut.
    pub(crate) wrap: bool,
    /// The file extension that picks the syntax colors.
    pub(crate) extension: Option<&'a str>,
}

/// The styles of one kind of changed line.
struct Paint {
    /// The sign and, without a fill, the text.
    ink: Style,
    /// The text and the free cells after it.
    text: Style,
    /// What a changed word adds to the text.
    word: Style,
}

/// The styles of the lines the group `line` colors, whose changed words
/// the group `word` colors. Without a background, words are bold and
/// underlined instead.
fn paint(theme: &Theme, color: Color, line: &str, word: &str) -> Paint {
    let ink = Style::default().fg(color).patch(theme.group_style(line));
    let tint = |percent| match (ink.fg, theme.bg) {
        (Some(fg), bg) => crate::theme::tint(fg, bg, percent),
        _ => None,
    };
    let Some(fill) = ink.bg.or_else(|| tint(LINE_TINT)) else {
        let word = Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
        let text = ink;
        return Paint { ink, text, word };
    };
    let own = theme.group_style(word).bg.filter(|bg| *bg != fill);
    let word = match own.or_else(|| tint(WORD_TINT)) {
        Some(bg) => Style::default().bg(bg).add_modifier(Modifier::BOLD),
        None => Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
    };
    Paint {
        ink: ink.bg(fill),
        text: Style::default().fg(theme.tool_result_fg).bg(fill),
        word,
    }
}

/// The lines `range` of `hunk`, drawn as `look` says.
pub(crate) fn hunk_rows(
    hunk: &Hunk,
    range: Range<usize>,
    look: &DiffLook<'_>,
) -> Vec<Line<'static>> {
    let has = |change| hunk.lines[range.clone()].iter().any(|l| l.change == change);
    let split = look.split && has(LineChange::Added) && has(LineChange::Removed);
    let drawing = Drawing::new(hunk, range.clone(), look);
    let mut out = Vec::new();
    if !split {
        for at in range {
            let number = drawing.number(at, hunk.lines[at].change != LineChange::Removed);
            out.extend(drawing.cell(Some((at, number)), look.width));
        }
        return out.into_iter().map(Line::from).collect();
    }
    let left = (look.width - cells(DIVIDER)) / 2;
    let right = look.width - cells(DIVIDER) - left;
    let muted = Style::default()
        .fg(look.theme.muted_fg)
        .add_modifier(DECORATION_MARKER);
    for (old, new) in pairs(&hunk.lines, range) {
        let side = |at: Option<usize>, new| at.map(|at| (at, drawing.number(at, new)));
        let mut lefts = drawing.cell(side(old, false), left);
        let mut rights = drawing.cell(side(new, true), right);
        let rows = lefts.len().max(rights.len());
        lefts.resize_with(rows, Vec::new);
        rights.resize_with(rows, Vec::new);
        for (mut row, other) in lefts.into_iter().zip(rights) {
            let used: usize = row.iter().map(|span| cells(&span.content)).sum();
            let blank = Style::default().add_modifier(DECORATION_MARKER);
            row.push(Span::styled(" ".repeat(left.saturating_sub(used)), blank));
            row.push(Span::styled(DIVIDER, muted));
            row.extend(other);
            out.push(row);
        }
    }
    out.into_iter().map(Line::from).collect()
}

/// The line of each side on every row of a side-by-side diff: unchanged
/// lines on both, and removed lines next to the added ones after them.
fn pairs(lines: &[DiffLine], range: Range<usize>) -> Vec<(Option<usize>, Option<usize>)> {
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

/// What the lines of one hunk share while they are drawn.
struct Drawing<'a> {
    hunk: &'a Hunk,
    look: &'a DiffLook<'a>,
    added: Paint,
    removed: Paint,
    /// The number of each drawn line before and after the change.
    numbers: HashMap<usize, (u64, u64)>,
    /// Cells of a line number, or zero without numbers.
    digits: usize,
    /// The changed words of the drawn lines.
    words: HashMap<usize, Vec<Range<usize>>>,
    /// The syntax colors of the drawn lines.
    syntax: HashMap<usize, Line<'static>>,
}

impl<'a> Drawing<'a> {
    fn new(hunk: &'a Hunk, range: Range<usize>, look: &'a DiffLook<'a>) -> Self {
        let theme = look.theme;
        let added = paint(theme, theme.success_fg, "KageDiffAdd", "KageDiffAddWord");
        let removed = paint(
            theme,
            theme.tool_error_rule,
            "KageDiffDelete",
            "KageDiffDeleteWord",
        );
        let before = |change| {
            let lines = hunk.lines[..range.start].iter();
            lines.filter(|line| line.change != change).count() as u64
        };
        let mut old = u64::from(hunk.old_start) + before(LineChange::Added);
        let mut new = u64::from(hunk.new_start) + before(LineChange::Removed);
        let mut numbers = HashMap::new();
        for at in range.clone() {
            numbers.insert(at, (old, new));
            let change = hunk.lines[at].change;
            old += u64::from(change != LineChange::Added);
            new += u64::from(change != LineChange::Removed);
        }
        let numbered = hunk.new_start > 0 && look.width >= NUMBERED_WIDTH;
        let last = old.max(new).saturating_sub(1);
        let digits = if numbered { last.to_string().len() } else { 0 };
        let mut drawing = Self {
            hunk,
            look,
            added,
            removed,
            numbers,
            digits,
            words: HashMap::new(),
            syntax: HashMap::new(),
        };
        drawing.find_words(&range);
        if drawing.added.text.bg.is_some() {
            drawing.find_syntax(&range);
        }
        drawing
    }

    /// Compares each drawn line with the one it replaces or is replaced
    /// by. A run that goes further than [`PAIR_REACH`] is left alone,
    /// since the line that belongs to it is not known.
    fn find_words(&mut self, range: &Range<usize>) {
        let lines = &self.hunk.lines;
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
            let cut =
                (removed.start == from && from > 0) || (removed.end == end && end < lines.len());
            if cut {
                continue;
            }
            for (old, new) in removed.zip(added) {
                if !range.contains(&old) && !range.contains(&new) {
                    continue;
                }
                let (gone, came) = changed_words(&lines[old].text, &lines[new].text);
                self.words.insert(old, gone);
                self.words.insert(new, came);
            }
        }
    }

    /// Colors both versions of the drawn lines as code of their file.
    fn find_syntax(&mut self, range: &Range<usize>) {
        let Some(extension) = self.look.extension else {
            return;
        };
        let base = Style::default().fg(self.look.theme.tool_result_fg);
        for skipped in [LineChange::Added, LineChange::Removed] {
            let kept: Vec<usize> = range
                .clone()
                .filter(|&at| self.hunk.lines[at].change != skipped)
                .collect();
            let texts: Vec<&str> = kept
                .iter()
                .map(|&at| self.hunk.lines[at].text.as_str())
                .collect();
            let code = texts.join("\n");
            let colored = crate::syntax::highlight_extension(&code, extension, base);
            self.syntax
                .extend(kept.into_iter().zip(colored.iter().cloned()));
        }
    }

    /// The number of the line `at` in the file after the change, or in the
    /// one before it.
    fn number(&self, at: usize, after: bool) -> Option<u64> {
        let (old, new) = self.numbers.get(&at)?;
        (self.digits > 0).then_some(if after { *new } else { *old })
    }

    /// The rows of one line in `width` cells: its number, its sign and its
    /// text. No line gives one empty row.
    fn cell(&self, line: Option<(usize, Option<u64>)>, width: usize) -> Vec<Vec<Span<'static>>> {
        let Some((at, number)) = line else {
            return vec![Vec::new()];
        };
        let theme = self.look.theme;
        let muted = Style::default().fg(theme.muted_fg);
        let DiffLine { change, text } = &self.hunk.lines[at];
        let (sign, ink, base, word) = match change {
            LineChange::Added => ("+ ", self.added.ink, self.added.text, self.added.word),
            LineChange::Removed => ("- ", self.removed.ink, self.removed.text, self.removed.word),
            LineChange::Context => {
                let content = Style::default().fg(theme.tool_result_fg);
                ("  ", muted, content, Style::default())
            }
        };
        let number = number.map_or_else(String::new, |n| {
            format!("{n:>width$} ", width = self.digits)
        });
        let mut lead = cells(&number) + cells(sign);
        let mut out = Vec::new();
        let above = lead + MIN_TEXT > width;
        if above {
            if *change != LineChange::Context {
                out.push(vec![Span::styled(sign.trim(), ink)]);
            }
            lead = 0;
        }
        let room = (width - lead).max(1);
        let words = self.words.get(&at).map_or(&[][..], Vec::as_slice);
        let most = if self.look.wrap { MAX_LINE } else { room * 8 };
        let cut = floor_boundary(text, most);
        let styles = Styles {
            syntax: self.syntax.get(&at),
            base,
            words,
            word,
        };
        let mut text = Styled::new(&text[..cut], &styles, cut < text.len());
        if !self.look.wrap {
            text.fit(room, base);
        }
        let aside = |style: Style| {
            let fill = base.bg.map_or(style, |bg| style.bg(bg));
            fill.add_modifier(DECORATION_MARKER)
        };
        for (index, mut row) in text.rows(room).into_iter().enumerate() {
            let used: usize = row.iter().map(|span| cells(&span.content)).sum();
            let mut spans = Vec::with_capacity(row.len() + 3);
            if index == 0 && !above {
                spans.push(Span::styled(number.clone(), aside(muted)));
                spans.push(Span::styled(sign, ink));
            } else {
                spans.push(Span::styled(" ".repeat(lead), aside(muted)));
            }
            spans.append(&mut row);
            if base.bg.is_some() && used < room {
                spans.push(Span::styled(" ".repeat(room - used), aside(muted)));
            }
            spans.retain(|span| !span.content.is_empty());
            out.push(spans);
        }
        out
    }
}

/// Where the style of each part of a line comes from.
struct Styles<'a> {
    syntax: Option<&'a Line<'static>>,
    base: Style,
    words: &'a [Range<usize>],
    word: Style,
}

/// One line without characters that steer the terminal, and the style of
/// each part of it.
struct Styled {
    text: String,
    /// Where each part ends, with its style.
    parts: Vec<(usize, Style)>,
}

impl Styled {
    fn new(raw: &str, styles: &Styles<'_>, cut: bool) -> Self {
        let mut line = Self {
            text: String::with_capacity(raw.len()),
            parts: Vec::new(),
        };
        let mut colors = Vec::new();
        let mut end = 0;
        for span in styles.syntax.iter().flat_map(|line| &line.spans) {
            end += span.content.len();
            colors.push((end, span.style));
        }
        let mut color = 0;
        for (at, c) in raw.char_indices() {
            while colors.get(color).is_some_and(|(end, _)| at >= *end) {
                color += 1;
            }
            let mut style = styles.base;
            if let Some((_, syntax)) = colors.get(color) {
                style = style.patch(*syntax);
            }
            if styles.words.iter().any(|word| word.contains(&at)) {
                style = style.patch(styles.word);
            }
            push_clean(&mut line.text, c);
            line.mark(style);
        }
        if cut {
            line.text.push_str(CUT);
            line.mark(styles.base);
        }
        line
    }

    /// Gives the text added since the last part `style`.
    fn mark(&mut self, style: Style) {
        match self.parts.last_mut() {
            Some((end, last)) if *last == style => *end = self.text.len(),
            _ => self.parts.push((self.text.len(), style)),
        }
    }

    /// Cuts the text to `room` cells, with a mark in `style` at the cut.
    fn fit(&mut self, room: usize, style: Style) {
        if cells(&self.text) <= room {
            return;
        }
        let mark = &CUT[..CUT.len().min(room)];
        let mut used = mark.len();
        let end = self.text.grapheme_indices(true).find_map(|(at, grapheme)| {
            used += cells(grapheme);
            (used > room).then_some(at)
        });
        let end = end.unwrap_or(self.text.len());
        self.text.truncate(end);
        let ends_in = self.parts.iter().find(|(stop, _)| *stop >= end).copied();
        self.parts.retain(|(stop, _)| *stop < end);
        self.parts.extend(ends_in.map(|(_, style)| (end, style)));
        self.text.push_str(mark);
        self.mark(style);
    }

    /// The text broken into rows of at most `room` cells.
    fn rows(&self, room: usize) -> Vec<Vec<Span<'static>>> {
        let mut out = Vec::new();
        let mut at = 0;
        loop {
            let rest = &self.text[at..];
            let (mut end, mut next) = break_row(rest, room);
            if next == 0 && !rest.is_empty() {
                end = rest.graphemes(true).next().map_or(rest.len(), str::len);
                next = end;
            }
            out.push(self.spans(at..at + end));
            at += next;
            if at >= self.text.len() {
                return out;
            }
        }
    }

    fn spans(&self, range: Range<usize>) -> Vec<Span<'static>> {
        let mut out = Vec::new();
        let mut start = 0;
        for (end, style) in &self.parts {
            let (from, to) = (range.start.max(start), range.end.min(*end));
            if from < to {
                out.push(Span::styled(self.text[from..to].to_owned(), *style));
            }
            start = *end;
        }
        out
    }
}

/// `n` with a comma between groups of three digits.
pub(crate) fn group_digits(n: usize) -> String {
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

/// The last character boundary of `text` at or before `most` bytes.
fn floor_boundary(text: &str, most: usize) -> usize {
    if most >= text.len() {
        return text.len();
    }
    (0..=most)
        .rev()
        .find(|&at| text.is_char_boundary(at))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
