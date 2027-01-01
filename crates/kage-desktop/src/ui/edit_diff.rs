//! The change of an `edit` or `write` call: numbered lines with the
//! unchanged ones around them, syntax colors, and marks on the words that
//! differ.
//!
//! [`call_change`] and [`ask_change`] find the change a call made or asks to
//! make, and [`change_view`] draws it. Only the lines in view are laid out.
//! A changed line keeps its `+` or `-` and its marked words are bold, so
//! neither depends on color alone.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use kage_client::wire::{ToolCallContent, ToolCallStatus};
use kage_client::{PermissionAsk, ToolCallItem};
use kage_core::diff::{
    EditDiff, group_digits, hunks_between, line_numbers, paired_words, pairs, unified_hunks,
};
use kage_core::display::{DiffLine, FileDiff, Hunk, LineChange};
use serde_json::Value;
use smudge::core::semantics::Role;
use smudge::core::style::Edges;
use smudge::prelude::*;
use smudge::text::{RichTextWrapExt, Span, SpanStyle, rich_text};
use smudge::widgets::{ListScroll, virtual_list_keyed_with_scroll};

use super::display::{CHAR_WIDTH, is_escaped};
use super::kage_palette::{
    KAGE_DEEP, KAGE_DIFF_ADD, KAGE_DIFF_ADD_BG, KAGE_DIFF_DEL, KAGE_DIFF_DEL_BG, KAGE_FAINT,
    KAGE_INK, KAGE_INK_STRONG, KAGE_LINE, KAGE_MUTED,
};
use super::reading::scroll_key;
use super::syntax::{Highlighter, Part};
use super::theme::{DIFF_ADD_WORD_KAGE, DIFF_DEL_WORD_KAGE};
use super::tool_output::{DETAIL_LINE, DETAIL_PX, TAB_STOP, action, detail_style};

/// Fewest logical pixels of a diff that shows both sides next to each
/// other.
pub const SPLIT_WIDTH: f32 = 900.0;
/// Most bytes one line is drawn with. The rest is cut with a mark.
pub(super) const MAX_LINE: usize = 8 * 1024;
/// What stands for the unchanged lines between two regions.
const GAP: &str = "...";

/// A file of a [`Changes`].
struct File {
    path: String,
    /// The words over its lines.
    title: Option<String>,
    /// Its regions in the hunks of the change.
    hunks: Range<usize>,
}

/// What [`change_view`] draws: one change over one or more files.
pub struct Changes {
    diff: EditDiff,
    files: Vec<File>,
}

impl Changes {
    /// The change of the one file at `path`, without a title.
    #[must_use]
    pub fn of_file(diff: EditDiff, path: &str) -> Self {
        let file = File {
            path: path.to_owned(),
            title: None,
            hunks: 0..diff.hunks.len(),
        };
        Self {
            diff,
            files: vec![file],
        }
    }

    /// The changes of several files, each under the words `title` gives it.
    pub(super) fn of_files(files: &[FileDiff], title: impl Fn(&FileDiff) -> String) -> Self {
        let mut hunks = Vec::new();
        let files = files
            .iter()
            .map(|file| {
                let first = hunks.len();
                hunks.extend(file.hunks.iter().cloned());
                File {
                    path: file.path.clone(),
                    title: Some(title(file)),
                    hunks: first..hunks.len(),
                }
            })
            .collect();
        Self {
            diff: EditDiff::from_hunks(hunks),
            files,
        }
    }

    /// The `changes` that several calls made to the file at `path`, each
    /// under its number.
    #[must_use]
    pub fn of_calls(changes: Vec<EditDiff>, path: &str) -> Self {
        let count = changes.len();
        let mut hunks = Vec::new();
        let files = changes
            .into_iter()
            .enumerate()
            .map(|(at, change)| {
                let first = hunks.len();
                hunks.extend(change.hunks);
                let note = change.note.map(|note| format!(". {note}"));
                File {
                    path: path.to_owned(),
                    title: Some(format!(
                        "Change {} of {count}{}",
                        at + 1,
                        note.unwrap_or_default()
                    )),
                    hunks: first..hunks.len(),
                }
            })
            .collect();
        Self {
            diff: EditDiff::from_hunks(hunks),
            files,
        }
    }

    fn name(&self) -> String {
        match self.files.as_slice() {
            [file, more @ ..] if more.iter().all(|it| it.path == file.path) => {
                format!("Changes to {}", file.path)
            }
            files => format!("Changes to {} files", files.len()),
        }
    }
}

/// The page a large diff is open at, with the id of the call it belongs to.
pub type DiffPage = RwSignal<(String, usize)>;

/// Whether [`call_change`] can have a change to show for `call`, without
/// comparing its texts.
#[must_use]
pub fn has_change(call: &ToolCallItem) -> bool {
    let reported = |content: &ToolCallContent| matches!(content, ToolCallContent::Diff(_));
    let named = |input: &Value| call.title == "edit" && names_lines(input);
    let result = |output: &Value| output.get("diff").is_some_and(Value::is_string);
    call.status != ToolCallStatus::Failed
        && (call.content.iter().any(reported)
            || call.raw_output.as_ref().is_some_and(result)
            || call.input.as_ref().is_some_and(named))
}

/// The change `call` made: what its result reports, else the texts it
/// replaced. `None` when it failed or changed no text.
#[must_use]
pub fn call_change(call: &ToolCallItem) -> Option<EditDiff> {
    if call.status == ToolCallStatus::Failed {
        return None;
    }
    if let Some(diff) = call.raw_output.as_ref().and_then(EditDiff::from_result) {
        return Some(diff);
    }
    if let Some(input) = call.input.as_ref().filter(|input| names_lines(input)) {
        return shown(EditDiff::from_input(input));
    }
    let reported: Vec<_> = call
        .content
        .iter()
        .filter_map(|content| match content {
            ToolCallContent::Diff(diff) => Some((diff.old_text.as_deref(), diff.new_text.as_str())),
            _ => None,
        })
        .collect();
    let texts = if reported.is_empty() {
        call.input.as_ref().map(replaced_texts).unwrap_or_default()
    } else {
        reported
    };
    if !texts.is_empty() {
        return shown(replacements(&texts));
    }
    patch(&call.text())
}

/// The change `ask` waits for permission to make: the lines of the file
/// or why there are none when the host sent that, else the texts of the call. `None` for a call
/// that is no edit.
#[must_use]
pub fn ask_change(ask: &PermissionAsk) -> Option<EditDiff> {
    let call = &ask.tool_call;
    if let Some(change) = ask.change() {
        return Some(EditDiff::from_change(&change));
    }
    let input = call.raw_input.as_ref()?;
    match call.title.as_deref()? {
        "edit" if names_lines(input) => shown(EditDiff::from_input(input)),
        "edit" | "write" => shown(replacements(&replaced_texts(input))),
        _ => None,
    }
}

fn shown(diff: EditDiff) -> Option<EditDiff> {
    (!diff.is_empty() || diff.note.is_some()).then_some(diff)
}

/// The changes of an edit input, or the input itself when it holds one.
fn changes(input: &Value) -> &[Value] {
    let list = input.get("changes").and_then(Value::as_array);
    list.map_or_else(|| std::slice::from_ref(input), Vec::as_slice)
}

/// Whether a change of `input` names the lines it replaces by number.
fn names_lines(input: &Value) -> bool {
    changes(input).iter().any(|it| it.get("range").is_some())
}

/// The old and the new text of each change of `input`. A written file has
/// no old text.
fn replaced_texts(input: &Value) -> Vec<(Option<&str>, &str)> {
    changes(input)
        .iter()
        .filter_map(|change| {
            let field = |key: &str| change.get(key).and_then(Value::as_str);
            let old = field("oldText").or_else(|| field("old_str"));
            let new = field("newText").or_else(|| field("new_str"));
            Some((old, new.or_else(|| field("content"))?))
        })
        .collect()
}

/// The change from each old text to its new one. Only a text without an old
/// one is a whole file, whose line numbers are known.
fn replacements(texts: &[(Option<&str>, &str)]) -> EditDiff {
    let ended = |text: &str| match text {
        "" => String::new(),
        text if text.ends_with('\n') => text.to_owned(),
        text => format!("{text}\n"),
    };
    let mut all = Vec::new();
    for (old, new) in texts {
        let mut hunks = hunks_between(&ended(old.unwrap_or_default()), &ended(new));
        if old.is_some() {
            for hunk in &mut hunks {
                (hunk.old_start, hunk.new_start) = (0, 0);
            }
        }
        all.append(&mut hunks);
    }
    EditDiff::from_hunks(all)
}

/// The change a unified diff in `text` describes.
pub(super) fn patch(text: &str) -> Option<EditDiff> {
    let hunks = if text.starts_with("@@ ") {
        unified_hunks(&format!("--- a\n+++ b\n{text}"))
    } else {
        unified_hunks(text)
    };
    hunks.map(EditDiff::from_hunks)
}

/// Draws `changes`, at most what `max_height` says tall. It shows
/// both sides next to each other from [`SPLIT_WIDTH`] on. More than
/// [`WHOLE_LINES`](kage_core::diff::WHOLE_LINES) lines open by pages, and `page` keeps the one the call
/// `id` is at. The keyboard scrolls the focused diff.
pub fn change_view(
    changes: Changes,
    max_height: fn() -> f32,
    id: &str,
    page: &DiffPage,
) -> AnyElement {
    let changes = Rc::new(changes);
    let diff = &changes.diff;
    let mut body = column().width(pct(100.0)).background(KAGE_DEEP);
    if let Some(note) = &diff.note {
        body = body.child(
            label(note.clone())
                .text_color(KAGE_MUTED)
                .padding(px(DETAIL_PX)),
        );
    }
    if diff.is_empty() && changes.files.iter().all(|file| file.title.is_none()) {
        return body.into_any();
    }
    let at = {
        let (id, page, last) = (id.to_owned(), page.clone(), diff.pages() - 1);
        move || page.with(|(open, at)| if *open == id { (*at).min(last) } else { 0 })
    };
    let wide = RwSignal::new(false);
    let list = {
        let (changes, at, wide) = (Rc::clone(&changes), at.clone(), wide.clone());
        for_each(
            move || vec![(at(), wide.get())],
            |shown| *shown,
            move |(at, wide)| {
                detail_style(page_view(&changes, changes.diff.page(at), wide, max_height))
            },
        )
        .width(pct(100.0))
    };
    body = body.child(list).on_layout(move |rect| {
        let now = rect.width() >= SPLIT_WIDTH;
        if wide.read(|wide| *wide != now) {
            wide.set(now);
        }
    });
    if diff.pages() > 1 {
        body = body.child(pager(&changes, at, id, page));
    }
    body.into_any()
}

/// The row under a diff with pages: which lines show, and the
/// buttons that turn the page.
fn pager(
    changes: &Rc<Changes>,
    at: impl Fn() -> usize + Clone + 'static,
    id: &str,
    page: &DiffPage,
) -> Element<Panel> {
    let last = changes.diff.pages() - 1;
    let shown = {
        let (changes, at) = (Rc::clone(changes), at.clone());
        move || {
            let diff = &changes.diff;
            let lines = diff.page(at());
            format!(
                "Lines {} to {} of {}",
                group_digits(lines.start + 1),
                group_digits(lines.end),
                group_digits(diff.len())
            )
        }
    };
    let turn = |forward: bool| {
        let (page, id, at) = (page.clone(), id.to_owned(), at.clone());
        move || {
            let now = at();
            let next = if forward {
                (now + 1).min(last)
            } else {
                now.saturating_sub(1)
            };
            page.set((id.clone(), next));
        }
    };
    let button = |text, forward: bool| {
        let (ends, shown) = (if forward { last } else { 0 }, at.clone());
        let faded = at.clone();
        action(text, turn(forward))
            .disabled(move || shown() == ends)
            .opacity(move || if faded() == ends { 0.4 } else { 1.0 })
    };
    row()
        .width(pct(100.0))
        .padding_edges(Edges {
            top: 5.0,
            right: 6.0,
            bottom: 5.0,
            left: DETAIL_PX,
        })
        .border_edges(Edges {
            top: 1.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
        .border_color(KAGE_LINE)
        .align_items(Align::Center)
        .child(label(shown).font_size(11.5).text_color(KAGE_MUTED))
        .child(spacer().grow(1.0))
        .child(button("Previous", false))
        .child(button("Next", true))
}

/// One row of the list.
#[derive(Clone, Copy)]
enum Row {
    /// The title of a file.
    File(usize),
    /// The unchanged lines left out between two regions.
    Gap,
    /// One line across the whole width.
    Line { region: usize, at: usize },
    /// The lines of both sides.
    Pair {
        region: usize,
        old: Option<usize>,
        new: Option<usize>,
    },
}

/// The lines `range` of `changes` in a list that grows with them up to
/// `max_height`.
fn page_view(
    changes: &Rc<Changes>,
    range: Range<usize>,
    wide: bool,
    max_height: fn() -> f32,
) -> AnyElement {
    let mut regions = Vec::new();
    let mut rows = Vec::new();
    let mut first = 0;
    let total = changes.diff.len();
    for (at, file) in changes.files.iter().enumerate() {
        let title = rows.len();
        let here = range.contains(&first) || (first == range.end && first == total);
        let mut titled = file.hunks.is_empty() && here;
        for index in file.hunks.clone() {
            let hunk = &changes.diff.hunks[index];
            let last = first + hunk.lines.len();
            let start = range.start.max(first);
            let end = range.end.min(last);
            first = last;
            if start >= end {
                continue;
            }
            let lines = start + hunk.lines.len() - last..end + hunk.lines.len() - last;
            let region = regions.len();
            if titled {
                rows.push(Row::Gap);
            }
            titled = true;
            let has = |change| hunk.lines[lines.clone()].iter().any(|l| l.change == change);
            if wide && has(LineChange::Added) && has(LineChange::Removed) {
                let sides = pairs(&hunk.lines, lines.clone());
                rows.extend(
                    sides
                        .into_iter()
                        .map(|(old, new)| Row::Pair { region, old, new }),
                );
            } else {
                rows.extend(lines.clone().map(|at| Row::Line { region, at }));
            }
            regions.push(Region::new(index, hunk, lines, &file.path));
        }
        if titled && file.title.is_some() {
            rows.insert(title, Row::File(at));
        }
    }
    let highest = regions.iter().flat_map(|region| region.numbers.iter());
    let highest = highest.map(|(old, new)| *old.max(new)).max().unwrap_or(0);
    let digits = if highest > 0 {
        highest.to_string().len().max(3)
    } else {
        0
    };
    let page = Page {
        changes: Rc::clone(changes),
        regions,
        digits,
    };
    let keys: Rc<[usize]> = (0..rows.len()).collect();
    let scroll = ListScroll::new();
    let list = virtual_list_keyed_with_scroll(
        move || Rc::clone(&keys),
        |index| *index,
        DETAIL_LINE,
        move |&index| page.row(rows[index]),
        None,
        &scroll,
    );
    let extent = scroll.clone();
    list.width(pct(100.0))
        .height(move || {
            px(extent
                .extent()
                .clamp(DETAIL_LINE, max_height().max(DETAIL_LINE)))
        })
        .role(Role::Group)
        .accessible_label(changes.name())
        .on_key(move |event| scroll_key(&scroll, DETAIL_LINE, event))
        .into_any()
}

/// The drawn lines of one hunk, with what is known about each.
struct Region {
    /// The hunk of the diff.
    hunk: usize,
    lines: Range<usize>,
    /// The number of each line before and after the change.
    numbers: Vec<(u64, u64)>,
    /// Whether the numbers are places in the file.
    placed: bool,
    words: HashMap<usize, Vec<Range<usize>>>,
    colors: RefCell<Colors>,
}

impl Region {
    fn new(index: usize, hunk: &Hunk, lines: Range<usize>, path: &str) -> Self {
        let placed = hunk.new_start > 0;
        Self {
            hunk: index,
            numbers: if placed {
                line_numbers(hunk, &lines)
            } else {
                Vec::new()
            },
            placed,
            words: paired_words(&hunk.lines, &lines),
            lines,
            colors: RefCell::new(Colors {
                old: Highlighter::new(path),
                new: Highlighter::new(path),
                done: Vec::new(),
            }),
        }
    }
}

/// The syntax colors of a region, found from its first line on and only as
/// far as a line was drawn.
struct Colors {
    old: Highlighter,
    new: Highlighter,
    done: Vec<Vec<Part>>,
}

impl Colors {
    /// The parts of the line `at` of `lines`.
    fn line(&mut self, lines: &[DiffLine], at: usize) -> &[Part] {
        while self.done.len() <= at {
            let DiffLine { change, text } = &lines[self.done.len()];
            let old = (*change != LineChange::Added).then(|| self.old.line(text));
            let new = (*change != LineChange::Removed).then(|| self.new.line(text));
            self.done.push(new.or(old).unwrap_or_default());
        }
        &self.done[at]
    }
}

/// Draws the rows of one page.
struct Page {
    changes: Rc<Changes>,
    regions: Vec<Region>,
    /// Characters of a line number, or zero when no line has one.
    digits: usize,
}

impl Page {
    fn row(&self, row_at: Row) -> Element<Panel> {
        let line = row().width(pct(100.0)).min_height(px(DETAIL_LINE));
        match row_at {
            Row::File(at) => {
                let file = &self.changes.files[at];
                let title = file.title.as_deref().unwrap_or(&file.path);
                let words = spans(
                    title,
                    &[],
                    std::slice::from_ref(&(0..title.len())),
                    KAGE_DEEP,
                );
                let name: String = words.iter().map(|span| span.text.as_str()).collect();
                line.padding_edges(Edges {
                    top: 4.0,
                    right: 8.0,
                    bottom: 4.0,
                    left: 8.0,
                })
                .child(
                    rich_text(words)
                        .role(Role::Heading)
                        .accessible_label(name)
                        .text_color(KAGE_INK_STRONG)
                        .overflow_wrap_anywhere(true)
                        .min_width(px(0.0))
                        .grow(1.0),
                )
            }
            Row::Gap => line.child(self.gutter(GAP.to_owned(), KAGE_FAINT)),
            Row::Line { region, at } => {
                let region = &self.regions[region];
                let added = self.line(region, at).change != LineChange::Removed;
                line.role(Role::Group)
                    .accessible_label(self.name(region, at, added))
                    .child(self.cell(region, Some(at), added).grow(1.0))
            }
            Row::Pair { region, old, new } => {
                let region = &self.regions[region];
                let names: Vec<String> = [(old, false), (new, true)]
                    .into_iter()
                    .filter_map(|(at, added)| Some(self.name(region, at?, added)))
                    .collect();
                let half = |at, added| self.cell(region, at, added).width(pct(50.0));
                line.role(Role::Group)
                    .accessible_label(names.join(", "))
                    .child(half(old, false))
                    .child(half(new, true).border_color(KAGE_LINE).border_edges(Edges {
                        top: 0.0,
                        right: 0.0,
                        bottom: 0.0,
                        left: 1.0,
                    }))
            }
        }
    }

    fn line(&self, region: &Region, at: usize) -> &DiffLine {
        &self.changes.diff.hunks[region.hunk].lines[at]
    }

    /// The number of the line `at` after the change, or before it.
    fn number(region: &Region, at: usize, after: bool) -> Option<u64> {
        let (old, new) = region.numbers.get(at - region.lines.start)?;
        region.placed.then_some(if after { *new } else { *old })
    }

    fn name(&self, region: &Region, at: usize, after: bool) -> String {
        let kind = match self.line(region, at).change {
            LineChange::Context => "Line",
            LineChange::Added => "Added line",
            LineChange::Removed => "Removed line",
        };
        match Self::number(region, at, after) {
            Some(number) => format!("{kind} {number}"),
            None => kind.to_owned(),
        }
    }

    fn gutter(&self, text: String, ink: ColorToken) -> Element<smudge::text::Label> {
        label(text)
            .font_family(FontFamily::Monospace)
            .text_color(ink)
            .width(px(CHAR_WIDTH * (self.digits + 3) as f32 + 8.0))
            .shrink(0.0)
            .padding_edges(Edges {
                top: 0.0,
                right: 0.0,
                bottom: 0.0,
                left: 8.0,
            })
    }

    /// One side of a row: the number, the sign and the text of the line
    /// `at`, or nothing.
    fn cell(&self, region: &Region, at: Option<usize>, after: bool) -> Element<Panel> {
        let cell = row().min_width(px(0.0)).clip(true);
        let Some(at) = at else {
            return cell;
        };
        let line = self.line(region, at);
        let (sign, ink, fill, word) = match line.change {
            LineChange::Context => (' ', KAGE_FAINT, None, KAGE_DEEP),
            LineChange::Added => (
                '+',
                KAGE_DIFF_ADD,
                Some(KAGE_DIFF_ADD_BG),
                DIFF_ADD_WORD_KAGE,
            ),
            LineChange::Removed => (
                '-',
                KAGE_DIFF_DEL,
                Some(KAGE_DIFF_DEL_BG),
                DIFF_DEL_WORD_KAGE,
            ),
        };
        let number = Self::number(region, at, after).map_or_else(String::new, |n| n.to_string());
        let space = if self.digits > 0 { " " } else { "" };
        let lead = format!("{number:>digits$}{space}{sign}", digits = self.digits);
        let mut colors = region.colors.borrow_mut();
        let lines = &self.changes.diff.hunks[region.hunk].lines[region.lines.clone()];
        let parts = colors.line(lines, at - region.lines.start);
        let words = region.words.get(&at).map_or(&[][..], Vec::as_slice);
        let text = rich_text(spans(&line.text, parts, words, word))
            .text_color(KAGE_INK)
            .overflow_wrap_anywhere(true)
            .min_width(px(0.0))
            .grow(1.0);
        let cell = cell.child(self.gutter(lead, ink)).child(text);
        match fill {
            Some(fill) => cell.background(fill),
            None => cell,
        }
    }
}

/// `text` in the colors of `parts`, with `fill` behind `words`. Tabs become
/// blanks, and a character that would hide or reorder text shows as its
/// escape.
fn spans(text: &str, parts: &[Part], words: &[Range<usize>], fill: ColorToken) -> Rc<[Span]> {
    let mut out: Vec<Span> = Vec::new();
    let mut last = None;
    let mut part = 0;
    let mut column = 0;
    let end = text.floor_char_boundary(MAX_LINE);
    for (at, c) in text[..end].char_indices() {
        while parts.get(part).is_some_and(|(end, _)| at >= *end) {
            part += 1;
        }
        let color = parts.get(part).and_then(|(_, color)| *color);
        let marked = words.iter().any(|word| word.contains(&at));
        if last != Some((color, marked)) {
            last = Some((color, marked));
            out.push(Span::new(
                "",
                SpanStyle {
                    monospace: true,
                    color: color.map(Into::into),
                    background: marked.then_some(fill.into()),
                    weight: marked.then_some(FontWeight::BOLD),
                    ..SpanStyle::default()
                },
            ));
        }
        let Some(span) = out.last_mut() else {
            continue;
        };
        match c {
            '\t' => {
                let blanks = TAB_STOP - column % TAB_STOP;
                span.text.extend(std::iter::repeat_n(' ', blanks));
                column += blanks;
            }
            c if is_escaped(c) => {
                span.text.extend(c.escape_unicode());
                column += c.escape_unicode().count();
            }
            c => {
                span.text.push(c);
                column += 1;
            }
        }
    }
    if end < text.len() {
        out.push(Span::new(
            "...",
            SpanStyle {
                monospace: true,
                ..SpanStyle::default()
            },
        ));
    }
    out.into()
}
