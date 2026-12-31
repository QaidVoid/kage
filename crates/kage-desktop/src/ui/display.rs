//! Native view of a typed [`Display`].
//!
//! [`display_view`] shows the facts of a result above its body, laid out by
//! kind, or the canonical text when there are no details to show. Every
//! color is a theme role, and everything a color says is also a mark, a
//! word or an accessible name.
//!
//! All strings are data. They are never read as markup, a target opens
//! nothing, and characters that would hide or reorder text show as escapes.
//! Long text is split into labels of a bounded size, and a long body mounts
//! only the rows near its viewport. Details past a limit leave the complete
//! canonical text, so nothing is cut to stay fast.

use std::mem;
use std::rc::Rc;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE};
use icu_properties::CodePointSetData;
use icu_properties::props::DefaultIgnorableCodePoint;
use icu_segmenter::GraphemeClusterSegmenter;
use kage_core::ToolMedia;
use kage_core::display::{
    Body, Display, Exit, Facts, FileDiff, KeyValue, LineChange, ListItem, Target, Tone, TreeRow,
};
use kage_core::image::{human_bytes, sniff_mime};
use smudge::core::image::Image;
use smudge::core::semantics::Role;
use smudge::core::style::Edges;
use smudge::image::{ImageSource, LoadState};
use smudge::prelude::*;
use smudge::text::{FontFamily, GenericFamily, RichTextWrapExt};
use smudge::widgets::virtual_column_keyed;

use super::edit_diff::{Changes, MAX_LINE, change_view};
use super::images;
use super::kage_palette::{
    KAGE_DANGER, KAGE_DANGER_BD, KAGE_DANGER_SOFT, KAGE_DEEP, KAGE_DIFF_ADD, KAGE_DIFF_ADD_BG,
    KAGE_DIFF_DEL, KAGE_DIFF_DEL_BG, KAGE_FILL, KAGE_INFO, KAGE_INK, KAGE_INK_STRONG, KAGE_LINE,
    KAGE_LINE_STRONG, KAGE_MUTED, KAGE_OK, KAGE_OK_BD, KAGE_OK_SOFT, KAGE_SUBTLE, KAGE_WARN,
    KAGE_WARN_BD, KAGE_WARN_SOFT,
};
use super::tool_output::{OUTPUT_MAX_H, detail_box};

/// The tallest the facts grow before they scroll.
const FACTS_MAX_H: f32 = 160.0;
/// The size of all text in a display.
const TEXT_SIZE: f32 = 12.0;
/// A little more than one monospace character takes at [`TEXT_SIZE`].
pub(super) const CHAR_WIDTH: f32 = 7.5;
/// The space at the sides of a row.
const SIDE: f32 = 12.0;
/// The space between a lead and its text.
const LEAD_GAP: f32 = 8.0;
/// The columns between two tab stops.
const TAB_STOP: usize = 4;
/// Most bytes one label shapes.
const PIECE_BYTES: usize = 1024;
/// Most labels one row of running text stacks.
const ROW_PARTS: usize = 2;
/// Most rows that are mounted at once without a virtual list.
const DIRECT_ROWS: usize = 48;
/// Most labels, one above another, that are mounted at once without a
/// virtual list. This many fill the [`DIRECT_ROWS`] of running text.
const DIRECT_LABELS: usize = DIRECT_ROWS * ROW_PARTS;
/// The height a label is taken to have until its row is measured.
const LABEL_ESTIMATE: f32 = 24.0;
/// Most bytes of one item, tree row, named value or table row, whose labels
/// are all mounted together. It fills 16 labels, or about six times as many
/// when every byte is a control character that shows as an escape.
const ITEM_BYTES: usize = 16 * PIECE_BYTES;
/// Most cells of a table. Preparation grows with the cells while only the
/// rows in view are mounted. A list of named values for 128 by 128 cells of
/// one character prepared 16,512 rows to mount 46 nodes, and this is half of
/// that many cells.
const TABLE_CELLS: usize = 8192;
/// Most columns of a table. A row of named values is mounted whole, which
/// takes two labels for each column.
const TABLE_COLUMNS: usize = 64;
/// Most bytes of a name shown beside its value, over a column or in a chip.
const SHORT: usize = 80;
/// Most lines of a name over a column, which stays in place while the rows
/// below it scroll.
const HEADER_LINES: usize = 4;
/// Most chips in one row.
const ROW_CHIPS: usize = 16;
/// The width of a name beside its value.
const NAME_WIDTH: f32 = 140.0;
/// The width below which a value moves under its name.
const VALUE_WIDTH: f32 = 220.0;
/// Most tree levels drawn as indentation. A deeper row names its depth.
const MAX_LEVELS: u32 = 8;
/// The indentation of one tree level.
const LEVEL_WIDTH: f32 = 16.0;
/// Most columns of a table drawn as a grid.
const GRID_COLUMNS: usize = 16;
/// Most bytes of a cell in a table drawn as a grid.
const GRID_CELL_BYTES: usize = 400;
/// The narrowest a grid column gets.
const COLUMN_MIN: f32 = 64.0;
/// The widest a grid column asks for.
const COLUMN_MAX: f32 = 240.0;
/// The tallest an image is shown.
const IMAGE_MAX_H: f32 = 280.0;
/// Most bytes of an image that is decoded.
const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// Why an image past [`MAX_IMAGE_BYTES`] is not shown.
const TOO_LARGE: &str = "it is too large";

/// Builds an element each time it is mounted.
type Draw = Box<dyn Fn() -> AnyElement>;

/// One row of a display.
struct Row {
    /// How many labels stand one above another in it, at least one.
    labels: usize,
    draw: Draw,
}

impl Row {
    fn new(labels: usize, draw: impl Fn() -> AnyElement + 'static) -> Self {
        Self {
            labels,
            draw: Box::new(draw),
        }
    }
}

/// How a piece of text looks and what it is.
#[derive(Clone, Copy)]
struct Look {
    /// The accessible name. It is empty when the text or its row already
    /// says what the text is.
    name: &'static str,
    ink: ColorToken,
    mono: bool,
    heading: bool,
}

impl Look {
    const fn new(name: &'static str, ink: ColorToken) -> Self {
        Self {
            name,
            ink,
            mono: false,
            heading: false,
        }
    }

    const fn mono(self) -> Self {
        Self { mono: true, ..self }
    }

    const fn heading(self) -> Self {
        Self {
            heading: true,
            ..self
        }
    }
}

const PROSE: Look = Look::new("", KAGE_INK);
const OUTPUT: Look = PROSE.mono();
const TITLE: Look = Look::new("", KAGE_INK_STRONG).heading();
const FILE: Look = TITLE.mono();
const NOTE: Look = Look::new("", KAGE_MUTED);
const NAME: Look = Look::new("", KAGE_MUTED);
const WARNING: Look = Look::new("Warning", KAGE_WARN);
const COMMAND: Look = Look::new("Command", KAGE_INK_STRONG).mono();
const CWD: Look = Look::new("Working directory", KAGE_MUTED).mono();
const HUNK: Look = Look::new("Changed region", KAGE_MUTED).mono();
const PATH: Look = Look::new("Path", KAGE_INFO).mono();
const ADDRESS: Look = Look::new("Web address", KAGE_INFO).mono();

/// One label of a row.
#[derive(Clone)]
struct Part {
    text: Rc<str>,
    look: Look,
    /// Whether the text starts here. A label that goes on with the text of
    /// the one before it repeats neither its name nor its heading role.
    first: bool,
}

impl Part {
    fn new(text: impl Into<Rc<str>>, look: Look) -> Self {
        Self {
            text: text.into(),
            look,
            first: true,
        }
    }

    fn view(&self) -> Element<RichText> {
        let spans: Rc<[Span]> = Rc::from([Span::new(&*self.text, SpanStyle::default())]);
        let mut view = rich_text(spans)
            .text_size(TEXT_SIZE)
            .overflow_wrap_anywhere(true)
            .text_color(self.look.ink)
            .min_width(px(0.0));
        if self.look.mono {
            view = view.family(FontFamily::from(GenericFamily::Monospace));
        }
        if self.look.heading {
            view = view.weight(FontWeight::SEMI_BOLD);
        }
        if self.first && self.look.heading {
            view = view.role(Role::Heading);
        }
        if self.first && !self.look.name.is_empty() {
            view = view.accessible_label(self.look.name);
        }
        view
    }
}

/// What stands before the text of an entry.
struct Lead {
    width: f32,
    draw: Draw,
    /// Whether the text moves below the lead when space is short.
    stacks: bool,
}

impl Lead {
    fn text(width: f32, part: Part) -> Self {
        Self {
            width,
            draw: Box::new(move || part.view().into_any()),
            stacks: false,
        }
    }

    /// Room as wide as another lead, for text that goes on below it.
    fn space(width: f32) -> Self {
        Self {
            width,
            draw: Box::new(|| panel().into_any()),
            stacks: false,
        }
    }

    /// The name of a value.
    fn name(part: Part) -> Self {
        Self {
            stacks: true,
            ..Self::text(NAME_WIDTH, part)
        }
    }
}

/// One fact, which gets a frame of its own when it is short.
struct Chip {
    parts: Vec<Part>,
    /// What kind of fact it is.
    kind: &'static str,
    tone: Tone,
}

/// Shows `display` natively. Call it while a view is built, because an
/// image starts to load here and belongs to the current owner.
///
/// Details that hold nothing, do not fit together or are too large to show
/// as entries leave the canonical text under the facts. The view has no
/// controls besides scrolling.
#[must_use]
pub fn display_view(display: &Display) -> AnyElement {
    let details = display.details.as_ref();
    let body = details
        .map(|details| &details.body)
        .filter(|body| fits(body) && within_limits(body) && has_content(body));
    let (kind, well) = match body {
        None => ("Text", well(canonical(&display.text, OUTPUT))),
        Some(Body::Text { language }) => {
            let look = match language.as_deref() {
                Some("markdown" | "md") => PROSE,
                _ => OUTPUT,
            };
            ("Text", well(canonical(&display.text, look)))
        }
        Some(Body::Diff { files }) => ("Diff", diff(files)),
        Some(Body::Run { command, cwd }) => {
            ("Command", run(command, cwd.as_deref(), &display.text))
        }
        Some(Body::List { items }) => ("List", list(items)),
        Some(Body::Table { columns, rows }) => ("Table", table(columns, rows)),
        Some(Body::Tree { rows }) => ("Tree", tree(rows)),
        Some(Body::Image(media)) => ("Image", picture(media, &display.text)),
        Some(Body::KeyValue { entries }) => ("Details", key_values(entries)),
    };
    let facts = details.map_or_else(Vec::new, |details| {
        let language = match &details.body {
            Body::Text { language } => language.as_deref(),
            _ => None,
        };
        fact_rows(&details.facts, language)
    });
    let head = (!facts.is_empty()).then(|| {
        column()
            .width(pct(100.0))
            .padding_edges(vertical(6.0))
            .border_edges(Edges {
                top: 0.0,
                right: 0.0,
                bottom: 1.0,
                left: 0.0,
            })
            .border_color(KAGE_SUBTLE)
            .child(scroller(facts, FACTS_MAX_H))
    });
    detail_box(head, well.into_any())
        .role(Role::Group)
        .accessible_label(kind)
        .into_any()
}

/// Whether table rows fill their columns and tree rows descend one level at
/// a time. Decoded details always do.
fn fits(body: &Body) -> bool {
    match body {
        Body::Table { columns, rows } => {
            !columns.is_empty() && rows.iter().all(|row| row.len() == columns.len())
        }
        Body::Tree { rows } => {
            let mut deepest = 0;
            rows.iter().all(|row| {
                let fits = row.depth <= deepest;
                deepest = row.depth.saturating_add(1);
                fits
            })
        }
        _ => true,
    }
}

/// Whether every entry of `body` can be mounted whole and a table can be
/// prepared whole. A diff always passes, because its canonical text may only
/// name the change.
fn within_limits(body: &Body) -> bool {
    let fits = |text: &str, target: Option<&Target>| {
        let target = target.map_or(0, |target| place(target).0.len());
        text.len() + target <= ITEM_BYTES
    };
    match body {
        Body::List { items } => items
            .iter()
            .all(|item| fits(&item.text, item.target.as_ref())),
        Body::Tree { rows } => rows.iter().all(|row| fits(&row.text, row.target.as_ref())),
        Body::KeyValue { entries } => entries
            .iter()
            .all(|entry| entry.key.len() + entry.value.len() <= ITEM_BYTES),
        Body::Table { columns, rows } => {
            columns.len() <= TABLE_COLUMNS
                && columns.len().saturating_mul(rows.len()) <= TABLE_CELLS
                && rows
                    .iter()
                    .all(|row| row.iter().map(String::len).sum::<usize>() <= ITEM_BYTES)
        }
        Body::Text { .. } | Body::Diff { .. } | Body::Run { .. } | Body::Image(_) => true,
    }
}

/// Whether the entries of `body` say anything. A name without a value and a
/// changed line without text do. Entries that are blank throughout do not.
fn has_content(body: &Body) -> bool {
    let placed = |target: Option<&Target>| target.is_some_and(is_placed);
    match body {
        Body::Diff { files } => files.iter().any(|file| {
            file.hunks.iter().any(|hunk| !hunk.lines.is_empty())
                || inked(&file.path)
                || file.old_path.as_deref().is_some_and(inked)
        }),
        Body::List { items } => items
            .iter()
            .any(|item| inked(&item.text) || placed(item.target.as_ref())),
        Body::Table { columns, rows } => {
            let mut values = columns.iter().chain(rows.iter().flatten());
            !rows.is_empty() && values.any(|value| inked(value))
        }
        Body::Tree { rows } => rows
            .iter()
            .any(|row| inked(&row.text) || placed(row.target.as_ref())),
        Body::KeyValue { entries } => entries
            .iter()
            .any(|entry| inked(&entry.key) || inked(&entry.value)),
        Body::Text { .. } | Body::Run { .. } | Body::Image(_) => true,
    }
}

/// Whether `c` shows as an escape, because it is a control character or
/// reorders the text around it. Tabs and line endings have a look of their
/// own.
pub(super) fn is_escaped(c: char) -> bool {
    let reorders = matches!(
        c,
        '\u{61c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    );
    reorders || (c.is_control() && !matches!(c, '\n' | '\t'))
}

/// Whether anything of `text` can be seen. Space and characters that draw
/// nothing by default cannot, and an escape can.
fn inked(text: &str) -> bool {
    let ignorable = CodePointSetData::new::<DefaultIgnorableCodePoint>();
    text.chars().any(|c| {
        if is_escaped(c) {
            c != '\r'
        } else {
            !c.is_whitespace() && !ignorable.contains(c)
        }
    })
}

/// Text on its way into labels. It is cleaned and cut while it is read, so
/// no other copy of it is made.
///
/// Tabs are expanded, `\r\n` becomes `\n`, and the characters of
/// [`is_escaped`] show as escapes. A cut follows a line, else a space, else
/// a grapheme cluster, and never goes through a cluster or an escape. The
/// line ending before a cut is left out, because the next label starts a
/// line anyway.
struct Pieces {
    /// Most bytes of one piece.
    limit: usize,
    done: Vec<Rc<str>>,
    open: String,
    /// The end of the last line in `open`, or zero.
    after_line: usize,
    /// The end of the last space in `open`, or zero.
    after_space: usize,
    /// The characters since the last line ending, across cuts.
    column: usize,
}

impl Pieces {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            done: Vec::new(),
            open: String::new(),
            after_line: 0,
            after_space: 0,
            column: 0,
        }
    }

    /// Adds `text`. A cluster longer than [`PIECE_BYTES`] shows as escapes,
    /// which can be cut between its characters.
    fn read(&mut self, text: &str) {
        let mut start = 0;
        for end in GraphemeClusterSegmenter::new().segment_str(text).skip(1) {
            let cluster = &text[start..end];
            start = end;
            match cluster {
                "\n" | "\r\n" => self.push("\n"),
                "\t" => {
                    for _ in 0..TAB_STOP - self.column % TAB_STOP {
                        self.push(" ");
                    }
                }
                _ if cluster.len() > PIECE_BYTES || cluster.chars().any(is_escaped) => {
                    for c in cluster.chars() {
                        self.push(&c.escape_default().to_string());
                    }
                }
                _ => self.push(cluster),
            }
        }
    }

    /// Adds `unit`, which no cut goes through.
    fn push(&mut self, unit: &str) {
        while !self.open.is_empty() && self.open.len() + unit.len() > self.limit {
            self.cut();
        }
        self.open.push_str(unit);
        if unit == "\n" {
            self.after_line = self.open.len();
            self.column = 0;
            return;
        }
        if unit == " " {
            self.after_space = self.open.len();
        }
        self.column += unit.chars().count();
    }

    fn cut(&mut self) {
        let at = match (self.after_line, self.after_space) {
            (0, 0) => self.open.len(),
            (0, space) => space,
            (line, _) => line,
        };
        let rest = self.open.split_off(at);
        let piece = self.open.strip_suffix('\n').unwrap_or(&self.open);
        self.done.push(Rc::from(piece));
        self.open = rest;
        self.after_line = 0;
        self.after_space = self.after_space.saturating_sub(at);
    }
}

/// A short `text` as its label shows it, in one piece.
fn clean(text: &str) -> String {
    let mut pieces = Pieces::new(usize::MAX);
    pieces.read(text);
    pieces.open
}

/// `text` in at least one label.
fn parts(text: &str, look: Look) -> Vec<Part> {
    joined(&[text], look)
}

/// `texts`, one after another, in at least one label.
fn joined(texts: &[&str], look: Look) -> Vec<Part> {
    let mut pieces = Pieces::new(PIECE_BYTES);
    for text in texts {
        pieces.read(text);
    }
    let mut done = pieces.done;
    done.push(Rc::from(pieces.open));
    done.into_iter()
        .enumerate()
        .map(|(index, text)| Part {
            text,
            look,
            first: index == 0,
        })
        .collect()
}

/// `parts` stacked beside `lead`.
fn line(lead: Option<&Lead>, parts: &[Part]) -> Element<Panel> {
    let mut line = row().width(pct(100.0)).padding_edges(sides(0.0));
    let mut words = column().grow(1.0).basis(px(0.0)).min_width(px(0.0));
    if let Some(lead) = lead {
        let before = column().width(px(lead.width)).shrink(0.0);
        line = line
            .padding_edges(sides(1.0))
            .gap(Size::new(LEAD_GAP, 0.0))
            .child(before.child((lead.draw)()));
        if lead.stacks {
            line = line.wrap(true);
            words = words.basis(px(VALUE_WIDTH));
        }
    }
    line.child(words.children(parts.iter().map(Part::view)))
}

/// One entry as one row, with all of `parts` beside `lead`. `frame` gives it
/// its meaning and its fill.
fn entry(
    lead: Option<Lead>,
    parts: Vec<Part>,
    frame: impl Fn(Element<Panel>) -> Element<Panel> + 'static,
) -> Row {
    Row::new(parts.len(), move || {
        frame(line(lead.as_ref(), &parts)).into_any()
    })
}

/// Running text of any length in rows of [`ROW_PARTS`] labels, with `lead`
/// before the first row.
fn running(
    mut lead: Option<Lead>,
    parts: &[Part],
    frame: impl Fn(Element<Panel>) -> Element<Panel> + Clone + 'static,
) -> Vec<Row> {
    parts
        .chunks(ROW_PARTS)
        .map(|chunk| {
            let below = lead.as_ref().map(|lead| Lead::space(lead.width));
            let before = mem::replace(&mut lead, below);
            entry(before, chunk.to_vec(), frame.clone())
        })
        .collect()
}

/// The rows of `text` on its own.
fn plain(text: &str, look: Look) -> Vec<Row> {
    running(None, &parts(text, look), |line| line)
}

/// The canonical text as it is, or a note when there is none.
fn canonical(text: &str, look: Look) -> Vec<Row> {
    if text.is_empty() {
        plain("No output", NOTE)
    } else {
        plain(text, look)
    }
}

/// `rows` in a view that grows up to `max_height` and then scrolls.
fn scroller(rows: Vec<Row>, max_height: f32) -> AnyElement {
    let labels: usize = rows.iter().map(|row| row.labels).sum();
    if rows.len() <= DIRECT_ROWS && labels <= DIRECT_LABELS {
        let content = column()
            .width(pct(100.0))
            .children(rows.iter().map(|row| (row.draw)()));
        return scroll(content)
            .width(pct(100.0))
            .max_height(px(max_height))
            .into_any();
    }
    let estimate = LABEL_ESTIMATE * (labels / rows.len()) as f32;
    let rows: Rc<[(usize, Row)]> = rows.into_iter().enumerate().collect();
    virtual_column_keyed(
        move || Rc::clone(&rows),
        |(index, _)| *index,
        estimate,
        |(_, row)| (row.draw)(),
    )
    .width(pct(100.0))
    .height(px(max_height))
    .into_any()
}

/// The body of a display.
fn well(rows: Vec<Row>) -> Element<Panel> {
    column()
        .width(pct(100.0))
        .padding_edges(vertical(8.0))
        .background(KAGE_DEEP)
        .child(scroller(rows, OUTPUT_MAX_H))
}

fn vertical(space: f32) -> Edges<f32> {
    Edges {
        top: space,
        right: 0.0,
        bottom: space,
        left: 0.0,
    }
}

fn sides(space: f32) -> Edges<f32> {
    Edges {
        right: SIDE,
        left: SIDE,
        ..vertical(space)
    }
}

/// The title, the chips and the target of `facts`.
fn fact_rows(facts: &Facts, language: Option<&str>) -> Vec<Row> {
    let mut rows = Vec::new();
    if let Some(title) = facts.title.as_deref().filter(|title| inked(title)) {
        rows.extend(plain(title, TITLE));
    }

    let mut chips = Vec::new();
    if let Some(exit) = facts.exit {
        let (text, tone) = ending(exit);
        chips.push(chip("Exit status", &[&text], tone));
    }
    let badges = facts.badges.iter().filter(|badge| inked(&badge.label));
    chips.extend(badges.map(|badge| chip("Badge", &[&badge.label], badge.tone)));
    chips.extend(facts.counts.iter().map(|count| {
        let value = count.value.to_string();
        if inked(&count.label) {
            chip("Count", &[&value, " ", &count.label], Tone::Neutral)
        } else {
            chip("Count", &[&value], Tone::Neutral)
        }
    }));
    if let Some(language) = language.filter(|language| inked(language)) {
        chips.push(chip("Language", &[language], Tone::Neutral));
    }
    let mut short = Vec::new();
    for chip in chips {
        if chip.parts.len() == 1 && chip.parts[0].text.len() <= SHORT {
            short.push(chip);
            if short.len() == ROW_CHIPS {
                rows.extend(chip_row(mem::take(&mut short)));
            }
        } else {
            rows.extend(chip_row(mem::take(&mut short)));
            rows.extend(running(None, &chip.parts, |line| line));
        }
    }
    rows.extend(chip_row(short));

    if let Some(target) = facts.target.as_ref().filter(|target| is_placed(target)) {
        let (name, line, look) = place(target);
        rows.extend(running(None, &joined(&[name, &line], look), |line| line));
    }
    rows
}

/// The words for how a process ended and what they mean.
fn ending(exit: Exit) -> (String, Tone) {
    match exit {
        Exit::Exited { code: 0 } => ("exit 0".to_owned(), Tone::Success),
        Exit::Exited { code } => (format!("exit {code}"), Tone::Error),
        Exit::Signaled { signal } => (format!("signal {signal}"), Tone::Error),
        Exit::TimedOut => ("timed out".to_owned(), Tone::Error),
        Exit::Cancelled => ("cancelled".to_owned(), Tone::Warning),
    }
}

/// A chip named after its tone, or after its kind when the tone is neutral. A
/// word or a mark before the text says the tone too, in characters every
/// font has.
fn chip(kind: &'static str, texts: &[&str], tone: Tone) -> Chip {
    let (name, mark, ink) = match tone {
        Tone::Neutral => (kind, "", KAGE_MUTED),
        Tone::Success => ("Success", "ok: ", KAGE_OK),
        Tone::Warning => ("Warning", "! ", KAGE_WARN),
        Tone::Error => ("Error", "error: ", KAGE_DANGER),
    };
    Chip {
        parts: joined(&[&[mark][..], texts].concat(), Look::new(name, ink)),
        kind,
        tone,
    }
}

/// Short `chips` side by side, or nothing when there are none.
fn chip_row(chips: Vec<Chip>) -> Option<Row> {
    if chips.is_empty() {
        return None;
    }
    let view = |chip: &Chip| {
        let (fill, line) = match chip.tone {
            Tone::Neutral => (KAGE_FILL, KAGE_LINE),
            Tone::Success => (KAGE_OK_SOFT, KAGE_OK_BD),
            Tone::Warning => (KAGE_WARN_SOFT, KAGE_WARN_BD),
            Tone::Error => (KAGE_DANGER_SOFT, KAGE_DANGER_BD),
        };
        chip.parts[0]
            .view()
            .accessible_description(chip.kind)
            .max_width(pct(100.0))
            .padding_edges(Edges {
                top: 1.0,
                right: 6.0,
                bottom: 1.0,
                left: 6.0,
            })
            .background(fill)
            .border(1.0)
            .border_color(line)
            .corner_radius(6.0)
    };
    Some(Row::new(1, move || {
        row()
            .width(pct(100.0))
            .padding_edges(sides(3.0))
            .gap(Size::new(6.0, 4.0))
            .wrap(true)
            .children(chips.iter().map(view))
            .into_any()
    }))
}

/// The name of `target`, the line after it, and how both look.
fn place(target: &Target) -> (&str, String, Look) {
    match target {
        Target::Path { path, line } => {
            let line = line.map_or_else(String::new, |line| format!(":{line}"));
            (path, line, PATH)
        }
        Target::Url { url } => (url, String::new(), ADDRESS),
    }
}

/// Whether `target` names a place that can be seen.
fn is_placed(target: &Target) -> bool {
    let (name, line, _) = place(target);
    inked(name) || !line.is_empty()
}

/// `text` with its target under it. Text that is blank or says the same as
/// the target is left out, so the words show once, as the target.
fn text_and_target(text: &str, target: Option<&Target>) -> Vec<Part> {
    let Some(target) = target.filter(|target| is_placed(target)) else {
        return parts(text, OUTPUT);
    };
    let (name, line, look) = place(target);
    let repeats = text.strip_prefix(name) == Some(line.as_str());
    let mut all = if inked(text) && !repeats {
        parts(text, OUTPUT)
    } else {
        Vec::new()
    };
    all.extend(joined(&[name, &line], look));
    all
}

/// The command and its directory over the canonical text.
fn run(command: &str, cwd: Option<&str>, output: &str) -> Element<Panel> {
    let lead = |word: &str, look: Look| {
        let look = Look { name: "", ..look };
        Some(Lead::text(CHAR_WIDTH * 2.0, Part::new(word, look)))
    };
    let mut rows = Vec::new();
    if inked(command) {
        let parts = parts(command, COMMAND);
        rows.extend(running(lead("$", COMMAND), &parts, |line| line));
    }
    if let Some(cwd) = cwd.filter(|cwd| inked(cwd)) {
        let parts = parts(cwd, CWD);
        rows.extend(running(lead("in", CWD), &parts, |line| line));
    }
    rows.extend(canonical(output, OUTPUT));
    well(rows)
}

/// The changed lines under their files. See [`change_view`].
fn diff(files: &[FileDiff]) -> Element<Panel> {
    let mut lines = files
        .iter()
        .flat_map(|file| &file.hunks)
        .flat_map(|hunk| &hunk.lines);
    if lines.any(|line| line.text.len() > MAX_LINE) {
        return long_diff(files);
    }
    let title = |file: &FileDiff| {
        let path = shown_path(file);
        match file.old_path.as_deref().filter(|old| inked(old)) {
            Some(old) if old != path => format!("{old} -> {path}"),
            _ => path.to_owned(),
        }
    };
    let changes = Changes::of_files(files, title);
    let page = RwSignal::new((String::new(), 0));
    column()
        .width(pct(100.0))
        .padding_edges(vertical(4.0))
        .background(KAGE_DEEP)
        .child(change_view(changes, OUTPUT_MAX_H, "", &page))
}

fn shown_path(file: &FileDiff) -> &str {
    if inked(&file.path) {
        &file.path
    } else {
        "Unnamed file"
    }
}

/// [`diff`] of files with a line past [`MAX_LINE`], which cannot be mounted
/// whole. The lines are running text with their numbers, marks and fills.
fn long_diff(files: &[FileDiff]) -> Element<Panel> {
    let hunks = || files.iter().flat_map(|file| &file.hunks);
    let highest = hunks()
        .map(|hunk| u64::from(hunk.old_start.max(hunk.new_start)) + hunk.lines.len() as u64)
        .max()
        .unwrap_or(0);
    let digits = highest.to_string().len().max(3);
    let mut rows = Vec::new();
    for file in files {
        let path = shown_path(file);
        match file.old_path.as_deref().filter(|old| inked(old)) {
            Some(old) if old != path => {
                let parts = joined(&[old, " -> ", path], FILE);
                rows.extend(running(None, &parts, |line| line));
            }
            _ => rows.extend(plain(path, FILE)),
        }
        for hunk in &file.hunks {
            let (mut old, mut new) = (u64::from(hunk.old_start), u64::from(hunk.new_start));
            let without = |change: LineChange| {
                let kept = hunk.lines.iter().filter(|line| line.change != change);
                kept.count()
            };
            let before = without(LineChange::Added);
            let after = without(LineChange::Removed);
            let range = format!("@@ -{old},{before} +{new},{after} @@");
            rows.extend(plain(&range, HUNK));
            for line in &hunk.lines {
                let (mark, number, ink, fill) = match line.change {
                    LineChange::Context => (' ', new, KAGE_INK, None),
                    LineChange::Added => {
                        let fill = Some(KAGE_DIFF_ADD_BG);
                        ('+', new, KAGE_DIFF_ADD, fill)
                    }
                    LineChange::Removed => {
                        let fill = Some(KAGE_DIFF_DEL_BG);
                        ('-', old, KAGE_DIFF_DEL, fill)
                    }
                };
                old += u64::from(line.change != LineChange::Added);
                new += u64::from(line.change != LineChange::Removed);
                let gutter = Part::new(
                    format!("{number:>digits$} {mark}"),
                    Look::new("", if fill.is_some() { ink } else { KAGE_MUTED }).mono(),
                );
                let lead = Some(Lead::text(CHAR_WIDTH * (digits + 2) as f32, gutter));
                let parts = parts(&line.text, Look::new("", ink).mono());
                let filled = move |line: Element<Panel>| match fill {
                    Some(fill) => line.background(fill),
                    None => line,
                };
                rows.extend(running(lead, &parts, filled));
            }
        }
    }
    well(rows)
}

fn list(items: &[ListItem]) -> Element<Panel> {
    let mut rows = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let bullet = Lead {
            width: 6.0,
            draw: Box::new(|| {
                column()
                    .padding_edges(vertical(6.0))
                    .child(
                        panel()
                            .width(px(4.0))
                            .height(px(4.0))
                            .corner_radius(2.0)
                            .background(KAGE_MUTED),
                    )
                    .into_any()
            }),
            stacks: false,
        };
        let parts = text_and_target(&item.text, item.target.as_ref());
        rows.push(entry(Some(bullet), parts, move |line| {
            line.role(Role::ListItem).accessible_position(index)
        }));
    }
    well(rows).role(Role::List).accessible_set_size(items.len())
}

fn tree(tree_rows: &[TreeRow]) -> Element<Panel> {
    let mut rows = Vec::new();
    for tree_row in tree_rows {
        let depth = tree_row.depth;
        let branch = (depth > 0).then(|| Lead {
            width: LEVEL_WIDTH * depth.min(MAX_LEVELS) as f32,
            draw: Box::new(|| {
                row()
                    .width(pct(100.0))
                    .justify_content(Justify::End)
                    .child(
                        panel()
                            .width(px(8.0))
                            .height(px(10.0))
                            .border_edges(Edges {
                                top: 0.0,
                                right: 0.0,
                                bottom: 1.0,
                                left: 1.0,
                            })
                            .border_color(KAGE_LINE_STRONG),
                    )
                    .into_any()
            }),
            stacks: false,
        });
        let mut parts = text_and_target(&tree_row.text, tree_row.target.as_ref());
        if depth > MAX_LEVELS {
            parts.insert(0, Part::new(format!("(depth {depth})"), NOTE));
        }
        let level = usize::try_from(depth)
            .unwrap_or(usize::MAX)
            .saturating_add(1);
        rows.push(entry(branch, parts, move |line| {
            line.role(Role::TreeItem).accessible_level(level)
        }));
    }
    well(rows).role(Role::Tree)
}

/// Each value beside its name, or under it when space is short. A value is
/// always under a long name.
fn key_values(entries: &[KeyValue]) -> Element<Panel> {
    let mut rows = Vec::new();
    for (index, pair) in entries.iter().enumerate() {
        let mut names = parts(&pair.key, NAME);
        let values = parts(&pair.value, PROSE);
        let mut label: Rc<str> = Rc::from(format!("Entry {}", index + 1));
        let (lead, words) = if pair.key.len() <= SHORT {
            let name = names.swap_remove(0);
            if inked(&name.text) {
                label = Rc::clone(&name.text);
            }
            (Some(Lead::name(name)), values)
        } else {
            names.extend(values);
            (None, names)
        };
        rows.push(entry(lead, words, move |line| {
            line.role(Role::ListItem)
                .accessible_label(&*label)
                .accessible_position(index)
        }));
    }
    well(rows)
        .role(Role::List)
        .accessible_set_size(entries.len())
}

/// A grid when its names and cells are small enough to read as one, and
/// otherwise each row as a list of named values. The header of a grid does
/// not scroll with the rows, so its names stay short as they are shown.
fn table(columns: &[String], rows: &[Vec<String>]) -> Element<Panel> {
    let heads_column = |name: &String| {
        name.len() <= SHORT
            && clean(name).len() <= SHORT
            && name.split('\n').count() <= HEADER_LINES
    };
    let small = columns.len() <= GRID_COLUMNS
        && columns.iter().all(heads_column)
        && rows
            .iter()
            .flatten()
            .all(|cell| cell.len() <= GRID_CELL_BYTES);
    let table = if small {
        grid_table(columns, rows)
    } else {
        record_table(columns, rows)
    };
    table
        .role(Role::Table)
        .accessible_row_count(rows.len())
        .accessible_column_count(columns.len())
}

/// The column names over the rows. The columns share the width there is, and
/// scroll sideways together when it is not enough.
fn grid_table(columns: &[String], rows: &[Vec<String>]) -> Element<Panel> {
    let mut longest = vec![0; columns.len()];
    for cells in std::iter::once(columns).chain(rows.iter().map(Vec::as_slice)) {
        for (longest, cell) in longest.iter_mut().zip(cells) {
            let line = cell.lines().map(|line| line.chars().count()).max();
            *longest = line.unwrap_or(0).max(*longest);
        }
    }
    let widths: Rc<[f32]> = longest
        .into_iter()
        .map(|longest| (longest as f32 * CHAR_WIDTH + SIDE * 2.0).clamp(COLUMN_MIN, COLUMN_MAX))
        .collect();
    let total: f32 = widths.iter().sum();

    let names: Vec<Vec<Part>> = columns
        .iter()
        .map(|name| parts(name, Look::new("", KAGE_INK_STRONG)))
        .collect();
    let labels: Vec<String> = columns
        .iter()
        .enumerate()
        .map(|(index, name)| {
            if inked(name) {
                clean(name)
            } else {
                format!("Column {}", index + 1)
            }
        })
        .collect();
    let header = grid_row(&names, &widths, Role::ColumnHeader, &labels, None).background(KAGE_FILL);
    let body = rows
        .iter()
        .enumerate()
        .map(|(index, cells)| {
            let widths = Rc::clone(&widths);
            let cells: Vec<Vec<Part>> = cells.iter().map(|cell| parts(cell, PROSE)).collect();
            let labels = cells.iter().map(Vec::len).max().unwrap_or(1);
            Row::new(labels, move || {
                grid_row(&cells, &widths, Role::Cell, &[], Some(index)).into_any()
            })
        })
        .collect();
    let grid = column()
        .width(px(total))
        .min_width(pct(100.0))
        .child(header)
        .child(scroller(body, OUTPUT_MAX_H));
    let view = scroll(grid).axis(ScrollAxis::Horizontal);
    column()
        .width(pct(100.0))
        .background(KAGE_DEEP)
        .child(view.width(pct(100.0)))
}

/// One row of a grid. `labels` are the accessible names of the first cells,
/// which only the header has. The header has no `index`, since it is none of
/// the rows of the table.
fn grid_row(
    cells: &[Vec<Part>],
    widths: &[f32],
    role: Role,
    labels: &[String],
    index: Option<usize>,
) -> Element<Panel> {
    let views = cells
        .iter()
        .zip(widths)
        .enumerate()
        .map(|(at, (cell, width))| {
            let mut view = column()
                .width(px(*width))
                .grow(*width)
                .shrink(0.0)
                .padding_edges(sides(5.0))
                .role(role)
                .accessible_column_index(at)
                .children(cell.iter().map(Part::view));
            if let Some(label) = labels.get(at) {
                view = view.accessible_label(label.as_str());
            }
            match index {
                Some(index) => view.accessible_row_index(index),
                None => view,
            }
        });
    let line = row()
        .width(pct(100.0))
        .shrink(0.0)
        .border_edges(Edges {
            top: 0.0,
            right: 0.0,
            bottom: 1.0,
            left: 0.0,
        })
        .border_color(KAGE_SUBTLE)
        .role(Role::Row)
        .children(views);
    match index {
        Some(index) => line.accessible_row_index(index),
        None => line,
    }
}

/// Each row of a table as named values under a heading. A long column name is
/// given once above the rows and by its number in them, so the names are not
/// repeated at full length for every row.
fn record_table(columns: &[String], table_rows: &[Vec<String>]) -> Element<Panel> {
    let mut rows = Vec::new();
    let mut names = Vec::new();
    for (index, column) in columns.iter().enumerate() {
        let number = format!("Column {}", index + 1);
        let name = if column.len() > SHORT {
            let parts = joined(&[&number, ": ", column], NAME);
            rows.extend(running(None, &parts, |line| line));
            number
        } else if inked(column) {
            clean(column)
        } else {
            number
        };
        names.push(Part::new(name, NAME));
    }
    let names: Rc<[Part]> = Rc::from(names);
    for (at_row, cells) in table_rows.iter().enumerate() {
        let title = format!("Row {} of {}", at_row + 1, table_rows.len());
        let title = Part::new(title, TITLE);
        let names = Rc::clone(&names);
        let cells: Vec<Vec<Part>> = cells.iter().map(|cell| parts(cell, PROSE)).collect();
        let labels = 1 + cells.iter().map(Vec::len).sum::<usize>();
        rows.push(Row::new(labels, move || {
            let views = names
                .iter()
                .zip(&cells)
                .enumerate()
                .map(|(at_column, (name, cell))| {
                    line(Some(&Lead::name(name.clone())), cell)
                        .role(Role::Cell)
                        .accessible_label(&*name.text)
                        .accessible_row_index(at_row)
                        .accessible_column_index(at_column)
                });
            column()
                .width(pct(100.0))
                .role(Role::Row)
                .accessible_row_index(at_row)
                .child(line(None, std::slice::from_ref(&title)))
                .children(views)
                .into_any()
        }));
    }
    well(rows)
}

/// The canonical text, then the image with its type and size, or why there
/// is no image.
fn picture(media: &ToolMedia, text: &str) -> Element<Panel> {
    let words = parts(text, PROSE);
    let mut rows = Vec::new();
    if !text.is_empty() {
        rows.extend(running(None, &words, |line| line));
    }
    match load(&media.data) {
        Ok((source, facts)) => {
            let name: Rc<str> = words
                .into_iter()
                .map(|part| part.text)
                .find(|text| inked(text))
                .unwrap_or_else(|| Rc::from("Image"));
            let (shown, noted) = (source.clone(), source);
            let described = facts.clone();
            rows.push(Row::new(1, move || {
                image_row(&shown, &name, &described).into_any()
            }));
            rows.push(Row::new(1, move || caption(&noted, &facts).into_any()));
        }
        Err(why) => rows.extend(plain(&format!("Image not shown: {why}"), WARNING)),
    }
    well(rows)
}

/// Starts to load the image in the base64 `data`, and names its type and its
/// size in bytes. Both come from the bytes, whatever type was declared.
fn load(data: &str) -> Result<(ImageSource, String), &'static str> {
    if data.is_empty() {
        return Err("it has no data");
    }
    if data.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
        return Err(TOO_LARGE);
    }
    let bytes = STANDARD
        .decode(data)
        .or_else(|_| URL_SAFE.decode(data))
        .map_err(|_| "its data is not base64")?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(TOO_LARGE);
    }
    let icon = || bytes.starts_with(&[0, 0, 1, 0]).then_some("image/x-icon");
    let mime = sniff_mime(&bytes)
        .or_else(icon)
        .ok_or("its type is not supported")?;
    let facts = format!("{mime}, {}", human_bytes(bytes.len()));
    Ok((images::source_for_bytes(bytes), facts))
}

/// The loaded image. It reads the state of the source, which leaves an
/// animated image on its first frame.
fn ready(source: &ImageSource) -> Option<Image> {
    match source.state() {
        LoadState::Ready(image) => Some(image),
        _ => None,
    }
}

/// The image at its own size, scaled down to the width there is and to
/// [`IMAGE_MAX_H`].
fn image_row(source: &ImageSource, name: &str, facts: &str) -> Element<Panel> {
    let (shown, sized, awaited) = (source.clone(), source.clone(), source.clone());
    let width = move || {
        px(ready(&sized).map_or(1.0, |image| {
            let (width, height) = image.natural_size();
            let scale = (IMAGE_MAX_H / height as f32).min(1.0);
            (width as f32 * scale).max(1.0)
        }))
    };
    row()
        .width(pct(100.0))
        .padding_edges(sides(6.0))
        .align_items(Align::Start)
        .child(
            image(move || ready(&shown))
                .width(pct(100.0))
                .max_width(width)
                .min_height(px(1.0))
                .max_height(px(IMAGE_MAX_H))
                .hidden(move || ready(&awaited).is_none())
                .role(Role::Image)
                .accessible_label(name)
                .accessible_description(facts),
        )
}

/// What is known about the image, kept up to date while it loads.
fn caption(source: &ImageSource, facts: &str) -> Element<Panel> {
    let (source, facts) = (source.clone(), facts.to_owned());
    let words = move || -> Rc<[Span]> {
        let (text, ink) = match source.state() {
            LoadState::Ready(image) => {
                let (width, height) = image.natural_size();
                (format!("{facts}, {width} x {height} pixels"), KAGE_MUTED)
            }
            LoadState::Failed(error) => (format!("Image not shown: {error} ({facts})"), KAGE_WARN),
            _ => (format!("Loading image ({facts})"), KAGE_MUTED),
        };
        let style = SpanStyle {
            color: Some(ink.into()),
            ..SpanStyle::default()
        };
        Rc::from([Span::new(text, style)])
    };
    column().width(pct(100.0)).padding_edges(sides(0.0)).child(
        rich_text(words)
            .text_size(TEXT_SIZE)
            .overflow_wrap_anywhere(true),
    )
}

#[cfg(test)]
mod tests {
    use super::{NOTE, PIECE_BYTES, clean, parts};

    #[test]
    fn long_text_is_split_without_losing_a_character() {
        let word = "\u{6f22}".repeat(PIECE_BYTES);
        let words = "caf\u{e9} \u{1f980} ".repeat(PIECE_BYTES);
        for text in [word, words] {
            let pieces = parts(&text, NOTE);
            assert!(pieces.len() > 1);
            assert!(pieces.iter().all(|part| part.text.len() <= PIECE_BYTES));
            let joined: String = pieces.iter().map(|part| &*part.text).collect();
            assert_eq!(joined, text);
        }
    }

    #[test]
    fn long_text_is_split_between_lines() {
        let lines: Vec<String> = (0..500).map(|line| format!("line {line}")).collect();
        let pieces = parts(&lines.join("\n"), NOTE);
        assert!(pieces.len() > 1);
        let shown: Vec<&str> = pieces.iter().flat_map(|part| part.text.lines()).collect();
        assert_eq!(shown, lines);
    }

    #[test]
    fn characters_that_hide_or_reorder_text_show_as_escapes() {
        assert_eq!(
            clean("a\u{1b}[31m\u{202e}b\u{7}\r\n\tc\rd"),
            "a\\u{1b}[31m\\u{202e}b\\u{7}\n    c\\rd"
        );
    }
}
