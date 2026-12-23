//! Widget for a typed [`Display`]. It paints the facts and then the body,
//! laid out by kind, or the canonical text when there are no details to
//! read.
//!
//! Every style comes from the theme in the [`RenderCtx`], and every
//! meaning a color carries is also a glyph, a label or a position, so a
//! theme without colors reads the same. All strings are data. Characters
//! that would steer the terminal or reorder a row show as escapes.
//!
//! Rows are wrapped here to the cells they take, so the paragraph that
//! paints them never folds one. An image is decoded once, when the widget
//! is built.

use std::io::Cursor;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE};
use image::{GrayAlphaImage, ImageError, ImageFormat, ImageReader, Limits};
use kage_core::ToolMedia;
use kage_core::display::{
    Body, Details, Display, Exit, FileDiff, Hunk, LineChange, Target, Tone, TreeRow,
};
use kage_core::image::{human_bytes, sniff_any_mime};
use ratatui::buffer::CellWidth;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;

use super::widget::{BlockWidget, RenderCtx};
use super::{DECORATION_MARKER, Emphasis, FOCUS_RULE_WIDTH};
use crate::image::MAX_IMAGE_BYTES;
use crate::theme::Theme;

/// Most rows one display paints, with the note about a cut. The
/// conversation measures a block in `u16` rows, so no row past this could
/// be scrolled to.
const MAX_ROWS: usize = 65_535;
/// Most bytes of text one display paints next to its canonical text. It
/// bounds padding and a table that repeats long column names for every
/// row.
const MAX_BYTES: usize = 32 * 1024 * 1024;
/// Most bytes one byte of text takes once it is escaped. The canonical
/// text adds this much room for itself, so only [`MAX_ROWS`] cuts it when
/// it stands alone.
const MAX_ESCAPE: usize = 6;
/// The last row of a display that reached a bound.
const CUT_NOTE: &str = "... more rows are not shown";
/// Fewest cells of text beside a lead. With less room the lead gets a row
/// of its own above the text.
const MIN_BODY: usize = 4;
/// Fewest cells a table column shrinks to before each row becomes a list
/// of named values.
const MIN_COLUMN: usize = 8;
/// What stands between two table columns.
const COLUMN_GAP: &str = " \u{2502} ";
/// What stands between two facts.
const FACT_GAP: &str = " \u{b7} ";
/// Fewest cells a diff needs to number its lines.
const NUMBERED_DIFF: usize = 40;
/// Most tree levels drawn as guides. A deeper row names its depth.
const MAX_LEVELS: usize = 8;
/// Why an image past a bound has no preview.
const TOO_LARGE: &str = "the image is too large to preview";
/// Longest side of an image that is decoded.
const MAX_IMAGE_SIDE: u32 = 4096;
/// Most bytes the pixels of a decoded image take.
const MAX_DECODED_BYTES: u64 = 64 * 1024 * 1024;
/// Longest side of the pixels kept for a preview.
const PREVIEW_SIDE: u32 = 24;
/// Preview cells from no ink to full ink.
const SHADES: [&str; 5] = [" ", "\u{2591}", "\u{2592}", "\u{2593}", "\u{2588}"];

/// Renders a [`Display`] from the text and the details it holds.
#[derive(Clone, Debug)]
pub struct DisplayBlockWidget {
    display: Display,
    picture: Option<Picture>,
}

impl DisplayBlockWidget {
    /// Construct a widget for `display`. An image body is decoded here,
    /// within fixed bounds, so painting never decodes. Details whose rows
    /// do not fit together are dropped, which leaves the canonical text.
    #[must_use]
    pub fn new(mut display: Display) -> Self {
        display.details = display.details.filter(|details| fits(&details.body));
        let picture = match &display.details {
            Some(Details {
                body: Body::Image(media),
                ..
            }) => Some(Picture::prepare(media)),
            _ => None,
        };
        Self { display, picture }
    }
}

impl BlockWidget for DisplayBlockWidget {
    fn lines(&self, width: u16, ctx: &RenderCtx<'_>) -> Vec<Line<'static>> {
        let width = usize::from(width);
        if width == 0 {
            return Vec::new();
        }
        let gutter = if width < FOCUS_RULE_WIDTH + MIN_BODY {
            0
        } else {
            FOCUS_RULE_WIDTH
        };
        let mut rows = Rows {
            theme: ctx.theme,
            width: width - gutter,
            out: Vec::new(),
            room: MAX_BYTES.saturating_add(self.display.text.len().saturating_mul(MAX_ESCAPE)),
            cut: false,
        };
        rows.display(&self.display, self.picture.as_ref());
        rows.finish(gutter, ctx.emphasis)
    }
}

/// Whether table rows fill their columns and tree rows descend one level
/// at a time. Decoded details always do.
fn fits(body: &Body) -> bool {
    match body {
        Body::Table { columns, rows } => rows
            .iter()
            .all(|row| !row.is_empty() && row.len() == columns.len()),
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

/// Whether the entries of `body` say anything. A name without a value and
/// a changed line without text do. Entries that are blank throughout do
/// not.
fn has_content(body: &Body) -> bool {
    let placed = |target: Option<&Target>| target.is_some_and(|target| inked(&place(target)));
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

/// An image body, ready to paint.
#[derive(Clone, Debug)]
struct Picture {
    /// The type of the image with its size, as far as they are known.
    caption: String,
    /// The pixels scaled down to at most [`PREVIEW_SIDE`] a side, or why
    /// there are none.
    preview: Result<GrayAlphaImage, &'static str>,
}

impl Picture {
    fn prepare(media: &ToolMedia) -> Self {
        let bytes = match image_bytes(&media.data) {
            Ok(bytes) => bytes,
            Err(why) => {
                return Self {
                    caption: media.mime.clone(),
                    preview: Err(why),
                };
            }
        };
        let size = human_bytes(bytes.len());
        match sniff_any_mime(&bytes) {
            Some("image/png") => match decode_png(bytes) {
                Ok((width, height, pixels)) => Self {
                    caption: format!("image/png, {width} x {height}, {size}"),
                    preview: Ok(pixels),
                },
                Err(why) => Self {
                    caption: format!("image/png, {size}"),
                    preview: Err(why),
                },
            },
            Some(mime) => Self {
                caption: format!("{mime}, {size}"),
                preview: Err("no preview for this image type"),
            },
            None => Self {
                caption: format!("{}, {size}", media.mime),
                preview: Err("the data is not a known image"),
            },
        }
    }
}

/// The bytes behind the base64 `data`, checked for size before and after
/// decoding.
fn image_bytes(data: &str) -> Result<Vec<u8>, &'static str> {
    if data.is_empty() {
        return Err("the image has no data");
    }
    if data.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
        return Err(TOO_LARGE);
    }
    let bytes = STANDARD
        .decode(data)
        .or_else(|_| URL_SAFE.decode(data))
        .map_err(|_| "the image data is not base64")?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(TOO_LARGE);
    }
    Ok(bytes)
}

/// The width and height of a PNG with its pixels scaled down for a
/// preview.
fn decode_png(bytes: Vec<u8>) -> Result<(u32, u32, GrayAlphaImage), &'static str> {
    let mut limits = Limits::no_limits();
    limits.max_image_width = Some(MAX_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_IMAGE_SIDE);
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    reader.limits(limits);
    let decoded = reader.decode().map_err(|error| match error {
        ImageError::Limits(_) => TOO_LARGE,
        _ => "the image cannot be decoded",
    })?;
    let (width, height) = (decoded.width(), decoded.height());
    let small = if width.max(height) > PREVIEW_SIDE {
        decoded.thumbnail(PREVIEW_SIDE, PREVIEW_SIDE)
    } else {
        decoded
    };
    Ok((width, height, small.to_luma_alpha8()))
}

/// The rows of one display while they are laid out.
struct Rows<'a> {
    theme: &'a Theme,
    /// Cells a row may take. At least one.
    width: usize,
    out: Vec<Line<'static>>,
    /// Bytes of text the rows may still take.
    room: usize,
    /// Whether a row was left out because a bound was reached.
    cut: bool,
}

impl Rows<'_> {
    /// Whether the display ends here. Call it with a row left to paint,
    /// since that row then counts as cut. A row is padded with at most
    /// `width` spaces, so with less room than that none is built.
    fn full(&mut self) -> bool {
        self.cut |= self.out.len() >= MAX_ROWS || self.room < self.width;
        self.cut
    }

    fn push(&mut self, spans: Vec<Span<'static>>) {
        if self.full() {
            return;
        }
        let bytes: usize = spans.iter().map(|span| span.content.len()).sum();
        if let Some(room) = self.room.checked_sub(bytes) {
            self.room = room;
            self.out.push(Line::from(spans));
        } else {
            self.cut = true;
        }
    }

    /// The finished rows behind the focus gutter. The note about a cut
    /// takes the place of the last rows when there is no space after them.
    fn finish(mut self, gutter: usize, emphasis: Emphasis) -> Vec<Line<'static>> {
        if self.cut {
            let muted = fg(self.theme.muted_fg);
            let note: Vec<String> = wrap(CUT_NOTE.to_owned(), self.width).collect();
            self.out.truncate(MAX_ROWS - note.len());
            for row in note {
                self.out.push(Line::from(Span::styled(row, muted)));
            }
        }
        let rule = match emphasis {
            Emphasis::None => None,
            Emphasis::Match => Some(self.theme.match_color),
            Emphasis::Focused => Some(self.theme.focus_color),
        };
        let prefix = match rule {
            Some(color) => Span::styled(
                format!("{} ", emphasis.rule_glyph()),
                fg(color).add_modifier(Modifier::BOLD | DECORATION_MARKER),
            ),
            None => Span::styled(
                " ".repeat(gutter),
                Style::default().add_modifier(DECORATION_MARKER),
            ),
        };
        for line in &mut self.out {
            if gutter > 0 {
                line.spans.insert(0, prefix.clone());
            }
            // The paragraph paints a row of only spaces as two rows.
            if line.spans.iter().all(|span| span.content.trim().is_empty()) {
                *line = Line::default();
            }
        }
        self.out
    }

    /// Wraps `text` beside `lead`. Later rows start with `follow`, padded
    /// to the same width. Without room beside it, the lead gets its own
    /// row and the text takes the whole width.
    fn led(&mut self, lead: &str, follow: &str, lead_style: Style, text: &str, style: Style) {
        let mut indent = cells(lead);
        if indent > 0 && indent + MIN_BODY > self.width {
            let mark = lead.trim();
            if !mark.is_empty() {
                for row in wrap(mark.to_owned(), self.width) {
                    self.push(vec![Span::styled(row, lead_style)]);
                }
            }
            indent = 0;
        }
        let follow_style = lead_style.add_modifier(DECORATION_MARKER);
        let width = self.width - indent;
        let rows = lines_of(text).flat_map(|line| wrap(line, width));
        for (index, row) in rows.enumerate() {
            if self.full() {
                return;
            }
            let body = Span::styled(row, style);
            if indent == 0 {
                self.push(vec![body]);
            } else if index == 0 {
                self.push(vec![Span::styled(lead.to_owned(), lead_style), body]);
            } else {
                self.push(vec![Span::styled(pad(follow, indent), follow_style), body]);
            }
        }
    }

    fn text(&mut self, text: &str, style: Style) {
        if !text.is_empty() {
            self.led("", "", style, text, style);
        }
    }

    /// The facts, then the body. A text body and a body without content are
    /// the canonical text.
    fn display(&mut self, display: &Display, picture: Option<&Picture>) {
        let content = fg(self.theme.tool_result_fg);
        let prose = fg(self.theme.assistant_fg);
        let muted = fg(self.theme.muted_fg);
        let Some(details) = &display.details else {
            self.text(&display.text, prose);
            return;
        };
        self.facts(details);
        if !has_content(&details.body) {
            self.text(&display.text, prose);
            return;
        }
        match &details.body {
            Body::Run { command, cwd } => {
                let style = fg(self.theme.tool_rule).add_modifier(Modifier::BOLD);
                self.led("$ ", "", style, command, style);
                if let Some(cwd) = cwd {
                    self.led("in ", "", muted, cwd, content);
                }
                self.text(&display.text, content);
            }
            Body::Diff { files } => {
                for file in files {
                    if self.full() {
                        return;
                    }
                    self.file(file);
                }
            }
            Body::List { items } => {
                for item in items {
                    if self.full() {
                        return;
                    }
                    let place = beside(&item.text, item.target.as_ref());
                    self.item(("\u{2022} ", ""), muted, &item.text, place);
                }
            }
            Body::Table { columns, rows } => self.table(columns, rows),
            Body::Tree { rows } => self.tree(rows),
            Body::KeyValue { entries } => {
                let pairs: Vec<(&str, &str)> = entries
                    .iter()
                    .map(|entry| (entry.key.as_str(), entry.value.as_str()))
                    .collect();
                self.pairs(&pairs);
            }
            Body::Image(_) => {
                self.text(&display.text, prose);
                if let Some(picture) = picture {
                    self.picture(picture);
                }
            }
            Body::Text { .. } => self.text(&display.text, prose),
        }
    }

    /// The title, the ending, the badges, the counts and the language,
    /// then the target on a row of its own.
    fn facts(&mut self, details: &Details) {
        let theme = self.theme;
        let muted = fg(theme.muted_fg);
        let facts = &details.facts;
        let mut pieces = Vec::new();
        if let Some(title) = &facts.title {
            let bold = fg(theme.assistant_fg).add_modifier(Modifier::BOLD);
            pieces.push((clean(title), bold));
        }
        if let Some(exit) = facts.exit {
            let (label, tone) = ending(exit);
            pieces.push(toned(theme, &label, tone));
        }
        for badge in &facts.badges {
            pieces.push(toned(theme, &badge.label, badge.tone));
        }
        for count in &facts.counts {
            pieces.push((format!("{} {}", count.value, clean(&count.label)), muted));
        }
        if let Body::Text {
            language: Some(language),
        } = &details.body
        {
            pieces.push((clean(language), muted));
        }
        self.flow(pieces);
        if let Some(target) = &facts.target {
            self.led("at ", "", muted, &place(target), fg(theme.md_link_fg));
        }
    }

    /// Packs `pieces` into rows without breaking one that fits a row.
    fn flow(&mut self, pieces: Vec<(String, Style)>) {
        let mut row: Vec<Span<'static>> = Vec::new();
        let mut used = 0;
        for (text, style) in pieces {
            let size = cells(&text);
            if size == 0 {
                continue;
            }
            if used > 0 {
                if used + cells(FACT_GAP) + size <= self.width {
                    row.push(Span::styled(FACT_GAP, fg(self.theme.muted_fg)));
                    used += cells(FACT_GAP);
                } else {
                    self.push(std::mem::take(&mut row));
                    used = 0;
                }
            }
            if size <= self.width {
                row.push(Span::styled(text, style));
                used += size;
            } else {
                self.led("", "", style, &text, style);
            }
        }
        if used > 0 {
            self.push(row);
        }
    }

    /// One text behind a lead, with the place it refers to on the same
    /// row when both fit and below it otherwise.
    fn item(
        &mut self,
        (lead, follow): (&str, &str),
        lead_style: Style,
        text: &str,
        place: Option<String>,
    ) {
        let style = fg(self.theme.tool_result_fg);
        let link = fg(self.theme.md_link_fg);
        let Some(place) = place else {
            self.led(lead, follow, lead_style, text, style);
            return;
        };
        let label = clean(text);
        let row = cells(lead) + cells(&label) + 2 + cells(&place);
        if text.contains('\n') || row > self.width {
            self.led(lead, follow, lead_style, text, style);
            self.led(&pad(follow, cells(lead)), follow, lead_style, &place, link);
        } else {
            self.push(vec![
                Span::styled(lead.to_owned(), lead_style),
                Span::styled(label, style),
                Span::raw("  "),
                Span::styled(place, link),
            ]);
        }
    }

    fn file(&mut self, file: &FileDiff) {
        let bold = fg(self.theme.assistant_fg).add_modifier(Modifier::BOLD);
        let path = clean(&file.path);
        let name = match &file.old_path {
            Some(old) => format!("{} -> {path}", clean(old)),
            None => path,
        };
        self.led("", "", bold, &name, bold);
        for hunk in &file.hunks {
            if self.full() {
                return;
            }
            self.hunk(hunk);
        }
    }

    /// A hunk under its line ranges. A removed line has its old number,
    /// every other line its new one.
    fn hunk(&mut self, hunk: &Hunk) {
        let theme = self.theme;
        let muted = fg(theme.muted_fg);
        let without = |change: LineChange| {
            let kept = hunk.lines.iter().filter(|line| line.change != change);
            kept.count() as u64
        };
        let (mut old, old_count) = (u64::from(hunk.old_start), without(LineChange::Added));
        let (mut new, new_count) = (u64::from(hunk.new_start), without(LineChange::Removed));
        let ranges = format!("@@ -{old},{old_count} +{new},{new_count} @@");
        self.led("", "", muted, &ranges, muted);

        let last = (old + old_count).max(new + new_count).saturating_sub(1);
        let digits = last.to_string().len();
        let content = fg(theme.tool_result_fg);
        let added = fg(theme.success_fg).patch(theme.group_style("KageDiffAdd"));
        let removed = fg(theme.tool_error_rule).patch(theme.group_style("KageDiffDelete"));
        for line in &hunk.lines {
            if self.full() {
                return;
            }
            let (mark, number, style) = match line.change {
                LineChange::Context => (' ', new, content),
                LineChange::Added => ('+', new, added),
                LineChange::Removed => ('-', old, removed),
            };
            if line.change != LineChange::Added {
                old += 1;
            }
            if line.change != LineChange::Removed {
                new += 1;
            }
            let lead = if self.width < NUMBERED_DIFF {
                format!("{mark} ")
            } else {
                format!("{number:>digits$} {mark} ")
            };
            self.led(&lead, "", style, &line.text, style);
        }
    }

    /// Aligned columns, or one list of named values for each row when the
    /// columns would get too narrow to read.
    fn table(&mut self, columns: &[String], rows: &[Vec<String>]) {
        let theme = self.theme;
        if let Some(widths) = self.widths(columns, rows) {
            let header = fg(theme.md_h2_fg).add_modifier(Modifier::BOLD);
            self.grid(&widths, columns, header);
            let rule: Vec<String> = widths.iter().map(|&w| "\u{2500}".repeat(w)).collect();
            let border = fg(theme.overlay_border).add_modifier(DECORATION_MARKER);
            let rule = rule.join("\u{2500}\u{253c}\u{2500}");
            self.push(vec![Span::styled(rule, border)]);
            for row in rows {
                if self.full() {
                    return;
                }
                self.grid(&widths, row, fg(theme.tool_result_fg));
            }
            return;
        }
        let bold = fg(theme.muted_fg).add_modifier(Modifier::BOLD);
        for (index, row) in rows.iter().enumerate() {
            if self.full() {
                return;
            }
            let label = format!("row {} of {}", index + 1, rows.len());
            self.led("", "", bold, &label, bold);
            let names = columns.iter().map(String::as_str);
            let pairs: Vec<(&str, &str)> = names.zip(row.iter().map(String::as_str)).collect();
            self.pairs(&pairs);
        }
    }

    /// The width of each column. Narrow columns keep the width of their
    /// widest line and the others share what is left. `None` when a share
    /// is below [`MIN_COLUMN`].
    fn widths(&self, columns: &[String], rows: &[Vec<String>]) -> Option<Vec<usize>> {
        let gaps = cells(COLUMN_GAP).saturating_mul(columns.len().saturating_sub(1));
        let mut room = self.width.checked_sub(gaps)?;
        if room < columns.len() {
            return None;
        }
        let mut widths: Vec<usize> = columns.iter().map(|name| widest(name)).collect();
        for row in rows.iter().take(MAX_ROWS) {
            for (width, cell) in widths.iter_mut().zip(row) {
                *width = (*width).max(widest(cell));
            }
        }
        let mut order: Vec<usize> = (0..widths.len()).collect();
        order.sort_by_key(|&column| widths[column]);
        for (done, column) in order.into_iter().enumerate() {
            let share = room / (widths.len() - done);
            if widths[column] > share {
                if share < MIN_COLUMN {
                    return None;
                }
                widths[column] = share;
            }
            room -= widths[column];
        }
        Some(widths)
    }

    /// One table row. Its cells are wrapped side by side, a painted row at
    /// a time.
    fn grid(&mut self, widths: &[usize], row: &[String], style: Style) {
        let border = fg(self.theme.overlay_border).add_modifier(DECORATION_MARKER);
        let mut columns: Vec<_> = row
            .iter()
            .zip(widths)
            .map(|(cell, &width)| lines_of(cell).flat_map(move |line| wrap(line, width)))
            .collect();
        loop {
            let texts: Vec<Option<String>> = columns.iter_mut().map(Iterator::next).collect();
            if texts.iter().all(Option::is_none) || self.full() {
                return;
            }
            let mut spans = Vec::with_capacity(texts.len() * 2);
            for (index, (text, &width)) in texts.into_iter().zip(widths).enumerate() {
                if index > 0 {
                    spans.push(Span::styled(COLUMN_GAP, border));
                }
                let text = text.unwrap_or_default();
                let text = if index + 1 < widths.len() {
                    pad(&text, width)
                } else {
                    text
                };
                spans.push(Span::styled(text, style));
            }
            self.push(spans);
        }
    }

    /// Named values in two columns, or each value under its name when the
    /// names would take more than a third of the row.
    fn pairs(&mut self, pairs: &[(&str, &str)]) {
        let muted = fg(self.theme.muted_fg);
        let content = fg(self.theme.tool_result_fg);
        let names: Vec<String> = pairs
            .iter()
            .map(|(name, _)| format!("{}:", clean(name)))
            .collect();
        let widest = names.iter().map(|name| cells(name)).max().unwrap_or(0);
        for (name, (_, value)) in names.iter().zip(pairs) {
            if self.full() {
                return;
            }
            if widest <= self.width / 3 {
                let lead = format!("{} ", pad(name, widest));
                self.led(&lead, "", muted, value, content);
            } else {
                self.led("", "", muted, name, muted);
                if !value.is_empty() {
                    self.led("  ", "", muted, value, content);
                }
            }
        }
    }

    /// The rows behind guides. A row deeper than the guides that fit says
    /// its depth in words.
    fn tree(&mut self, rows: &[TreeRow]) {
        let levels = (self.width / 6).min(MAX_LEVELS);
        let border = fg(self.theme.overlay_border);
        for (row, (lead, follow)) in rows.iter().zip(guides(rows, levels)) {
            if self.full() {
                return;
            }
            let place = beside(&row.text, row.target.as_ref());
            let leads = (lead.as_str(), follow.as_str());
            if level(row, levels + 1) > levels {
                let text = format!("(depth {}) {}", row.depth, row.text);
                self.item(leads, border, &text, place);
            } else {
                self.item(leads, border, &row.text, place);
            }
        }
    }

    fn picture(&mut self, picture: &Picture) {
        let muted = fg(self.theme.muted_fg);
        self.led("", "", muted, &picture.caption, muted);
        match &picture.preview {
            Ok(pixels) => self.preview(pixels),
            Err(why) => {
                let style = fg(self.theme.warning_fg);
                self.led("! ", "", style, why, style);
            }
        }
    }

    /// The pixels as shaded cells in a frame, two cells to a pixel and
    /// fewer when the row is narrow. The ink is the text color, so bright
    /// pixels are dense on a dark theme and sparse on a light one. A row
    /// without room for the frame leaves the caption alone.
    fn preview(&mut self, pixels: &GrayAlphaImage) {
        let (width, height) = pixels.dimensions();
        let room = u32::try_from(self.width).unwrap_or(u32::MAX);
        let columns = (width * 2).min(room.saturating_sub(2));
        if columns == 0 {
            return;
        }
        let rows = (height * columns / (width * 2)).max(1);
        let border = fg(self.theme.overlay_border).add_modifier(DECORATION_MARKER);
        let ink = fg(self.theme.assistant_fg).add_modifier(DECORATION_MARKER);
        let light = self.theme.bg_is_light();
        let shade = |x: u32, y: u32| {
            let [luma, alpha] = pixels.get_pixel(x * width / columns, y * height / rows).0;
            let strength = if light { 255 - luma } else { luma };
            let covered = u16::from(strength) * u16::from(alpha) / 255;
            SHADES[usize::from(covered) * SHADES.len() / 256]
        };
        let edge: String = (0..columns).map(|_| '\u{2500}').collect();
        let top = format!("\u{250c}{edge}\u{2510}");
        let bottom = format!("\u{2514}{edge}\u{2518}");
        self.push(vec![Span::styled(top, border)]);
        for y in 0..rows {
            let shaded: String = (0..columns).map(|x| shade(x, y)).collect();
            self.push(vec![
                Span::styled("\u{2502}", border),
                Span::styled(shaded, ink),
                Span::styled("\u{2502}", border),
            ]);
        }
        self.push(vec![Span::styled(bottom, border)]);
    }
}

fn fg(color: Color) -> Style {
    Style::default().fg(color)
}

/// `label` behind the glyph of its tone, in the color of its tone.
fn toned(theme: &Theme, label: &str, tone: Tone) -> (String, Style) {
    let (glyph, color) = match tone {
        Tone::Neutral => ("\u{2022}", theme.muted_fg),
        Tone::Success => ("\u{2713}", theme.success_fg),
        Tone::Warning => ("!", theme.warning_fg),
        Tone::Error => ("\u{2717}", theme.tool_error_fg),
    };
    (format!("{glyph} {}", clean(label)), fg(color))
}

fn ending(exit: Exit) -> (String, Tone) {
    match exit {
        Exit::Exited { code: 0 } => ("exit 0".to_owned(), Tone::Success),
        Exit::Exited { code } => (format!("exit {code}"), Tone::Error),
        Exit::Signaled { signal } => (format!("signal {signal}"), Tone::Error),
        Exit::TimedOut => ("timed out".to_owned(), Tone::Error),
        Exit::Cancelled => ("cancelled".to_owned(), Tone::Warning),
    }
}

/// A target as text. Nothing opens it.
fn place(target: &Target) -> String {
    match target {
        Target::Path {
            path,
            line: Some(line),
        } => format!("{}:{line}", clean(path)),
        Target::Path { path, line: None } => clean(path),
        Target::Url { url } => clean(url),
    }
}

/// The place `target` names, unless `text` already says it.
fn beside(text: &str, target: Option<&Target>) -> Option<String> {
    let place = place(target?);
    (place != clean(text)).then_some(place)
}

/// The depth of `row`, at most `most`.
fn level(row: &TreeRow, most: usize) -> usize {
    usize::try_from(row.depth).map_or(most, |depth| depth.min(most))
}

/// What the first and the later lines of each row start with. Rows deeper
/// than `levels`, which is at most [`MAX_LEVELS`], share the last level.
/// Walking up from the last row tells whether a sibling follows.
fn guides(rows: &[TreeRow], levels: usize) -> Vec<(String, String)> {
    let mut open = [false; MAX_LEVELS + 1];
    let mut leads = Vec::with_capacity(rows.len());
    for row in rows.iter().rev() {
        let depth = level(row, levels);
        let trunk: String = (1..depth)
            .map(|level| if open[level] { "\u{2502} " } else { "  " })
            .collect();
        leads.push(if depth == 0 {
            (String::new(), String::new())
        } else if open[depth] {
            (format!("{trunk}\u{251c} "), format!("{trunk}\u{2502} "))
        } else {
            (format!("{trunk}\u{2514} "), format!("{trunk}  "))
        });
        open[depth] = true;
        open[depth + 1..].fill(false);
    }
    leads.reverse();
    leads
}

/// The cells `text` takes on screen.
fn cells(text: &str) -> usize {
    text.graphemes(true)
        .map(|grapheme| usize::from(grapheme.cell_width()))
        .sum()
}

/// Whether any line of `text` puts something on screen.
fn inked(text: &str) -> bool {
    lines_of(text).any(|line| cells(line.trim()) > 0)
}

/// The cells of the widest line of `text` that a display can reach, at
/// least one.
fn widest(text: &str) -> usize {
    let lines = lines_of(text).take(MAX_ROWS);
    lines.fold(1, |most, line| most.max(cells(&line)))
}

fn pad(text: &str, width: usize) -> String {
    let missing = width.saturating_sub(cells(text));
    format!("{text}{}", " ".repeat(missing))
}

/// The lines of `text`, each [`clean`]. Empty text is one empty line.
fn lines_of(text: &str) -> impl Iterator<Item = String> {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or_default();
    std::iter::once(first).chain(lines).map(clean)
}

/// `text` as cells can hold it. A tab is four spaces. Control characters,
/// line separators and marks that change the text direction are written
/// as escapes, so they stay visible and do nothing.
fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\t' => out.push_str("    "),
            ch if ch.is_control() || reorders(ch) => out.extend(ch.escape_default()),
            ch => out.push(ch),
        }
    }
    out
}

/// Whether `ch` breaks a row or changes the direction text is shown in.
fn reorders(ch: char) -> bool {
    matches!(ch, '\u{61c}' | '\u{200e}' | '\u{200f}')
        || matches!(ch, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Breaks one [`clean`] line into rows of at most `width` cells, at the
/// last space that fits and otherwise between graphemes. Each row is made
/// when it is taken, so a caller that stops early leaves the rest alone.
fn wrap(line: String, width: usize) -> impl Iterator<Item = String> {
    let text = legible(line, width);
    let mut start = Some(0);
    std::iter::from_fn(move || {
        let rest = &text[start?..];
        let (end, next) = break_row(rest, width);
        let row = rest[..end].to_owned();
        start = start.map(|at| at + next).filter(|&at| at < text.len());
        Some(row)
    })
}

/// Where the first row of `text` ends and where the next one starts.
fn break_row(text: &str, width: usize) -> (usize, usize) {
    let mut used = 0;
    let mut space = None;
    let mut inked = false;
    for (at, grapheme) in text.grapheme_indices(true) {
        let size = cells(grapheme);
        if used + size > width {
            let gap = if grapheme == " " && inked {
                Some(at)
            } else {
                space
            };
            return gap.map_or((at, at), |gap| (gap, gap + 1));
        }
        if grapheme != " " {
            inked = true;
        } else if inked {
            space = Some(at);
        }
        used += size;
    }
    (text.len(), text.len())
}

/// `line` with each grapheme wider than a whole row written as the escapes
/// of its characters. One grapheme gives no more escapes than a display
/// has cells for.
fn legible(line: String, width: usize) -> String {
    let whole = |grapheme: &str| cells(grapheme) <= width;
    if line.graphemes(true).all(whole) {
        return line;
    }
    let mut out = String::with_capacity(line.len());
    for grapheme in line.graphemes(true) {
        if whole(grapheme) {
            out.push_str(grapheme);
        } else {
            let escapes = grapheme.chars().flat_map(char::escape_unicode);
            out.extend(escapes.take(MAX_ROWS * width + 1));
        }
    }
    out
}

#[cfg(test)]
mod tests;
