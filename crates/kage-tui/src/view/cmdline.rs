//! The `:` command line and the `/` search line, painted over the
//! footer row like vim, with their error row and completion popup
//! stacked above it.

use super::*;

use crate::buffer::ascii_ifind;

/// Paint the open `:` command line over `row`.
pub(super) fn render_cmdline_line(frame: &mut Frame, row: Rect, cmdline: &CommandLine) {
    let line = Line::from(vec![
        Span::styled(":", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(cmdline.text().to_owned()),
    ]);
    frame.render_widget(crate::opaque::OpaqueClear, row);
    frame.render_widget(Paragraph::new(line), row);
}

/// Paint the open `/` search line over `row`, with the match count on
/// the right.
pub(super) fn render_search_line(
    frame: &mut Frame,
    row: Rect,
    line: &CommandLine,
    count: Option<(usize, usize)>,
) {
    let theme = crate::theme::current();
    let prefix = Style::default()
        .fg(theme.match_color)
        .add_modifier(Modifier::BOLD);
    let mut spans = vec![Span::styled("/", prefix), Span::raw(line.text().to_owned())];
    if let Some(count) = count {
        let label = super::slot::search_count_label(count);
        let used = 1 + line.text().width() + label.width();
        let pad = usize::from(row.width).saturating_sub(used);
        spans.push(Span::raw(" ".repeat(pad)));
        spans.push(Span::styled(label, Style::default().fg(theme.muted_fg)));
    }
    frame.render_widget(crate::opaque::OpaqueClear, row);
    frame.render_widget(Paragraph::new(Line::from(spans)), row);
}

/// Walk every `Line` in `lines`, find every match of `pattern`
/// (ASCII case-insensitive) in the line's concatenated text, and
/// split the spans at the match boundaries so a match that crosses
/// two spans is still highlighted whole. The concatenated matcher
/// matches the block search, which searches across span boundaries.
pub(crate) fn highlight_matches_in_lines(lines: &mut [Line<'static>], pattern: &str) {
    let needle = pattern.trim();
    if needle.is_empty() {
        return;
    }
    for line in lines {
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        let mut matches: Vec<(usize, usize)> = Vec::new();
        let mut cursor = 0;
        while let Some(at) = ascii_ifind(&text, needle, cursor) {
            let end = at + needle.len();
            matches.push((at, end));
            cursor = end.max(at + 1);
        }
        if matches.is_empty() {
            continue;
        }
        let theme = crate::theme::current();
        let highlight = Style::default()
            .bg(theme.match_color)
            .fg(theme.selection_fg)
            .add_modifier(Modifier::BOLD)
            .add_modifier(Modifier::REVERSED);
        let original = std::mem::take(&mut line.spans);
        let mut rebuilt: Vec<Span<'static>> =
            Vec::with_capacity(original.len() + matches.len() * 2);
        let mut here = 0usize;
        for span in original {
            let len = span.content.len();
            let stop = here + len;
            let hit = span.style.patch(highlight);
            let mut local = 0usize;
            for &(start, end) in &matches {
                if end <= here || start >= stop {
                    continue;
                }
                let from = start.max(here) - here;
                let to = end.min(stop) - here;
                if from > local {
                    rebuilt.push(Span::styled(
                        span.content[local..from].to_owned(),
                        span.style,
                    ));
                }
                rebuilt.push(Span::styled(span.content[from..to].to_owned(), hit));
                local = to;
            }
            if local < len {
                rebuilt.push(Span::styled(span.content[local..].to_owned(), span.style));
            }
            here = stop;
        }
        line.spans = rebuilt;
    }
}

/// Paint an inline validation error on the row above the cmdline.
/// Shown when the host set [`CommandLine::set_error`] after a failed
/// submit attempt. The error is rendered in the tool-error foreground
/// colour so it is visually distinct from the completion popup. The
/// popup is suppressed while an error is visible so the user focuses
/// on fixing the input.
pub(super) fn render_cmdline_error(frame: &mut Frame, regions: Regions, cmdline: &CommandLine) {
    let Some(err) = cmdline.error() else {
        return;
    };
    let theme = crate::theme::current();
    let bg = theme.modeline_bg;
    let fg = theme.tool_error_fg;
    let style = Style::default().fg(fg).bg(bg);

    if regions.footer.y <= regions.buffer.y {
        return;
    }
    let area = Rect {
        x: regions.footer.x,
        y: regions.footer.y - 1,
        width: regions.footer.width,
        height: 1,
    };

    let marker = "! ";
    let marker_chars = marker.len();
    let inner = usize::from(area.width).saturating_sub(marker_chars);
    let text = truncate_to_width(err, inner, "\u{2026}");
    let total_width = marker_chars + text.width();
    let pad = usize::from(area.width).saturating_sub(total_width);
    let line = Line::from(vec![
        Span::styled(marker.to_owned(), style.add_modifier(Modifier::BOLD)),
        Span::styled(format!("{text}{}", " ".repeat(pad)), style),
    ]);
    frame.render_widget(crate::opaque::OpaqueClear, area);
    frame.render_widget(Paragraph::new(line), area);
}

/// Rows the command palette reserves in the inline band.
///
/// Returns zero when no completion is visible, including while an
/// inline validation error is shown.
#[must_use]
pub(crate) fn cmdline_band_height(area: Rect, cmdline: &CommandLine) -> u16 {
    if cmdline.error().is_some() {
        return 0;
    }
    let room = crate::overlay::IvyPanel::band_height(area).saturating_add(1);
    let height = super::frame::menu_height(cmdline.completions().items.len(), room);
    height.saturating_sub(1)
}

/// Paint the command palette into `band` when it has candidate
/// completions, each with its description. Suppressed while an inline
/// error is shown, so the user can focus on fixing the input.
pub(super) fn render_cmdline_popup(
    frame: &mut Frame,
    band: super::frame::Panel,
    cmdline: &CommandLine,
) {
    if cmdline.error().is_some() || cmdline.completions().items.is_empty() {
        return;
    }
    let rows: Vec<super::frame::MenuRow<'_>> = cmdline
        .completions()
        .items
        .iter()
        .map(|item| super::frame::MenuRow {
            label: item.label().into(),
            detail: item.description.as_deref(),
        })
        .collect();
    super::frame::paint_menu(frame.buffer_mut(), band, &rows, cmdline.selected());
}

/// Position the terminal cursor on the footer row at the editing
/// position of the open `:` or `/` line. Without this the user has no
/// visual cue where typing will land.
pub(super) fn place_cmdline_cursor(frame: &mut Frame, regions: Regions, cmdline: &CommandLine) {
    let row = regions.footer;
    if row.width == 0 || row.height == 0 {
        return;
    }
    let prefix_width = 1u16;
    let text = cmdline.text();
    let col =
        u16::try_from(text.get(..cmdline.cursor()).unwrap_or(text).width()).unwrap_or(u16::MAX);
    let cx = row
        .x
        .saturating_add(prefix_width)
        .saturating_add(col)
        .min(row.x + row.width - 1);
    frame.set_cursor_position((cx, row.y));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(spans: &[&str]) -> Line<'static> {
        Line::from(
            spans
                .iter()
                .map(|s| Span::raw((*s).to_owned()))
                .collect::<Vec<_>>(),
        )
    }

    fn highlighted(line: &Line<'static>) -> String {
        let theme = crate::theme::current();
        line.spans
            .iter()
            .filter(|s| s.style.bg == Some(theme.match_color))
            .map(|s| s.content.as_ref())
            .collect()
    }

    #[test]
    fn a_match_crossing_two_spans_is_highlighted_whole() {
        let mut lines = vec![line(&["f", "oo"])];
        highlight_matches_in_lines(&mut lines, "foo");
        let text: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "foo");
        assert_eq!(highlighted(&lines[0]), "foo");
    }

    #[test]
    fn every_ascii_case_insensitive_match_is_highlighted() {
        let mut lines = vec![line(&["ab", "cd", "bc"])];
        highlight_matches_in_lines(&mut lines, "BC");
        let text: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "abcdbc");
        assert_eq!(highlighted(&lines[0]), "bcbc");
    }

    #[test]
    fn non_ascii_text_matches_only_exactly() {
        let mut lines = vec![line(&["caf\u{e9}"])];
        highlight_matches_in_lines(&mut lines, "CAF\u{c9}");
        assert_eq!(highlighted(&lines[0]), "");
        highlight_matches_in_lines(&mut lines, "caf\u{e9}");
        assert_eq!(highlighted(&lines[0]), "caf\u{e9}");
    }
}
