//! Chat-bubble and block line builders.

use super::*;
use unicode_segmentation::UnicodeSegmentation;

/// Columns left of the text of every block: the focus rule, a blank, the
/// block's mark and a blank.
pub(crate) const GUTTER: usize = 4;

/// Columns kept free right of a header's right-aligned part.
const MARGIN: usize = 2;

/// Cells a row of a block `width` cells wide has for its text.
pub(crate) fn text_width(width: u16) -> usize {
    usize::from(width).saturating_sub(GUTTER + MARGIN).max(1)
}

/// The sign in the gutter of a block's first row, and its style. It
/// tells what the block is, or how its tool call went, without color.
pub(crate) type Mark = (&'static str, Style);

/// The mark of a prompt.
const PROMPT: &str = "\u{25c6}";

/// The mark of a tool call or an agent that worked.
pub(crate) const DONE: &str = "\u{25cf}";

/// Render a user prompt as a tinted full-width band behind the mark of a
/// prompt. Its text starts in the column every block's does. The rule on
/// the left edge only paints while the prompt is focused or matches a
/// search.
pub(crate) fn user_block_lines(text: &str, width: u16, emphasis: Emphasis) -> Vec<Line<'static>> {
    let theme = crate::theme::current();
    let style = Style::default()
        .fg(theme.focus_color)
        .add_modifier(Modifier::BOLD);
    let rule = Style::default()
        .fg(emphasis.rule_color(theme.user_rule))
        .bg(theme.user_bg)
        .add_modifier(Modifier::BOLD | DECORATION_MARKER);
    let band = Style::default()
        .bg(theme.user_bg)
        .add_modifier(DECORATION_MARKER);
    text.split('\n')
        .flat_map(|raw| {
            let line = Line::from(Span::styled(raw.to_owned(), style.bg(theme.user_bg)));
            split_line_into_rows(line, text_width(width))
        })
        .enumerate()
        .map(|(index, row)| {
            let mark = if index == 0 { PROMPT } else { " " };
            let used = GUTTER + row.iter().map(Span::width).sum::<usize>();
            let mut spans = vec![
                Span::styled(emphasis.rule_glyph(), rule),
                Span::styled(" ", band),
                Span::styled(mark, rule.fg(theme.user_rule)),
                Span::styled(" ", band),
            ];
            spans.extend(row);
            spans.push(Span::styled(
                " ".repeat(usize::from(width).saturating_sub(used)),
                band,
            ));
            Line::from(spans)
        })
        .collect()
}

/// Put the gutter before every visual row of an already-built block,
/// with `mark` on the first one.
///
/// The columns are reserved unconditionally, so toggling focus does not
/// shift the body. The rule only paints while the block is focused or
/// matches a search. Each logical line is wrapped here to the columns
/// the gutter leaves, so the gutter lands on **every** visual row. The
/// wrap measures in the display-width metric ratatui uses, or a row of
/// wide glyphs would overflow and fold onto a row without a gutter.
///
/// The whole gutter is decoration, so a copy leaves it out.
pub(crate) fn marked_rows(
    mark: Option<Mark>,
    lines: Vec<Line<'static>>,
    width: u16,
    emphasis: Emphasis,
) -> Vec<Line<'static>> {
    let blank = Style::default().add_modifier(DECORATION_MARKER);
    let rule = if emphasis == Emphasis::None {
        Span::styled("  ", blank)
    } else {
        let style = blank
            .fg(emphasis.rule_color(crate::theme::current().focus_color))
            .add_modifier(Modifier::BOLD);
        Span::styled(format!("{} ", emphasis.rule_glyph()), style)
    };
    let first = mark.map_or_else(
        || Span::styled("  ", blank),
        |(glyph, style)| {
            let style = style.add_modifier(Modifier::BOLD | DECORATION_MARKER);
            Span::styled(format!("{glyph} "), style)
        },
    );
    let body_width = usize::from(width).saturating_sub(GUTTER).max(1);
    let mut out: Vec<Line<'static>> = Vec::with_capacity(lines.len());
    for line in lines {
        let (gutter, hang) = list_hang(&line);
        for row in split_line_hanging(line, body_width, gutter, hang) {
            let lead = if out.is_empty() {
                first.clone()
            } else {
                Span::styled("  ", blank)
            };
            let mut spans = Vec::with_capacity(row.len() + 2);
            spans.push(rule.clone());
            spans.push(lead);
            spans.extend(row);
            out.push(Line::from(spans));
        }
    }
    out
}

/// Split one logical line into one or more visual rows, each holding
/// at most `max` characters across its spans. Style is preserved per
/// span; long spans are chunked. Empty input yields one empty row.
///
/// This is character-wise, not word-wise: it never breaks mid-word at
/// a fancy boundary, just at exactly `max` chars. Trade off: simple
/// math, OK for code/path content; English prose can mid-word break.
/// Word-aware row split for a styled line.
///
/// Walks the line's spans as a flat `(char, style)` stream, packs as
/// many chars as fit into `max` columns, and breaks at the most recent
/// ASCII space when the next char would overflow. The space is
/// consumed (not painted on either row) so the result reads cleanly
/// across the wrap. Words longer than `max` fall back to a
/// mid-character break.
///
/// Style boundaries are preserved: each output row is rebuilt as a
/// minimal sequence of `Span`s, coalescing consecutive chars that
/// share a style.
pub(crate) fn split_line_into_rows(line: Line<'static>, max: usize) -> Vec<Vec<Span<'static>>> {
    split_line_hanging(line, max, 0, 0)
}

/// Columns of quote gutter a line starts with, and the columns its
/// continuation rows indent by: the gutter, then for a list item its
/// leading spaces and a `\u{2022} ` or `N. ` marker. Zeros for other
/// lines.
fn list_hang(line: &Line<'_>) -> (usize, usize) {
    let text: String = line
        .spans
        .iter()
        .flat_map(|span| span.content.chars())
        .take(24)
        .collect();
    let mut quoted = text.as_str();
    while let Some(rest) = quoted.strip_prefix(crate::markdown::QUOTE_GUTTER) {
        quoted = rest;
    }
    let gutter = text.len() - quoted.len();
    let body = quoted.trim_start_matches(' ');
    let indent = quoted.len() - body.len();
    let marker = if body.starts_with("\u{2022} ") {
        2
    } else {
        let digits = body.bytes().take_while(u8::is_ascii_digit).count();
        match body.get(digits..digits + 2) {
            Some(". ") if digits > 0 => digits + 2,
            _ => return (gutter, gutter),
        }
    };
    (gutter, gutter + indent + marker)
}

/// [`split_line_into_rows`] with every row after the first indented
/// by `hang` columns, so it lines up under the text after a list
/// marker. The first `gutter` of those columns repeat the line's own
/// leading cells (a quote gutter), the rest are decoration. A hang
/// past half of `max` shrinks to the gutter, and a gutter past half
/// of `max` is dropped. Rows are packed by grapheme display width so
/// wide glyphs do not overflow into unguttered continuation rows.
pub(crate) fn split_line_hanging(
    line: Line<'static>,
    max: usize,
    gutter: usize,
    hang: usize,
) -> Vec<Vec<Span<'static>>> {
    let (gutter, hang) = if hang * 2 <= max {
        (gutter, hang)
    } else if gutter * 2 <= max {
        (gutter, gutter)
    } else {
        (0, 0)
    };
    if max == 0 || line.spans.is_empty() {
        return vec![Vec::new()];
    }
    let mut chars: Vec<(char, Style)> = Vec::new();
    for span in line.spans {
        let style = span.style;
        for c in span.content.chars() {
            chars.push((c, style));
        }
    }
    if chars.is_empty() {
        return vec![Vec::new()];
    }

    let text: String = chars.iter().map(|(c, _)| *c).collect();
    let mut units: Vec<(usize, usize, usize, bool)> = Vec::new();
    let mut char_idx = 0usize;
    for grapheme in text.graphemes(true) {
        let count = grapheme.chars().count();
        units.push((
            char_idx,
            char_idx + count,
            grapheme.width(),
            grapheme == " ",
        ));
        char_idx += count;
    }

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut row_start = 0usize;
    let mut row_used = 0usize;
    let mut limit = max;
    let mut last_space: Option<usize> = None;
    let mut i = 0;
    while i < units.len() {
        let (start, _, width, space) = units[i];
        if row_used > 0 && row_used + width > limit {
            limit = max - hang;
            if let Some(sp) = last_space.filter(|&sp| units[sp].0 > row_start) {
                ranges.push((row_start, units[sp].0));
                row_start = units[sp].0 + 1;
                row_used = units[sp + 1..i].iter().map(|u| u.2).sum();
                last_space = None;
                continue;
            }
            ranges.push((row_start, start));
            row_start = start;
            row_used = 0;
            last_space = None;
            continue;
        }
        if space {
            last_space = Some(i);
        }
        row_used += width;
        i += 1;
    }
    ranges.push((row_start, chars.len()));

    let gutter_spans = spans_for_range(&chars[..gutter.min(chars.len())]);
    let mut rows: Vec<Vec<Span<'static>>> = Vec::with_capacity(ranges.len());
    for (n, (start, end)) in ranges.into_iter().enumerate() {
        let body = spans_for_range(&chars[start..end]);
        if n == 0 || hang == 0 {
            rows.push(body);
            continue;
        }
        let mut row = gutter_spans.clone();
        if hang > gutter {
            let pad = Style::default().add_modifier(DECORATION_MARKER);
            row.push(Span::styled(" ".repeat(hang - gutter), pad));
        }
        row.extend(body);
        rows.push(row);
    }
    rows
}

fn spans_for_range(chars: &[(char, Style)]) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut current_style: Option<Style> = None;
    let mut current_content = String::new();
    for &(c, st) in chars {
        if Some(st) != current_style {
            if !current_content.is_empty() {
                out.push(Span::styled(
                    std::mem::take(&mut current_content),
                    current_style.unwrap_or_default(),
                ));
            }
            current_style = Some(st);
        }
        current_content.push(c);
    }
    if !current_content.is_empty() {
        out.push(Span::styled(
            current_content,
            current_style.unwrap_or_default(),
        ));
    }
    out
}

pub(crate) fn plain_lines(text: &str, style: Style) -> Vec<Line<'static>> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split('\n')
        .map(|line| Line::from(Span::styled(line.to_owned(), style)))
        .collect()
}
