//! The popup that lists the keys continuing a pending key sequence.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget as _};

use super::frame::{PANEL_EDGES, PANEL_PAD, Panel};
use super::{UnicodeWidthStr as _, pad_to_width, truncate_to_width};
use crate::keymap::Continuation;

/// Widest a column of the popup grows.
const COLUMN_MAX: usize = 36;

/// Paint `rows` at the bottom of `area`, titled with the pending keys.
/// Rows that do not fit are counted on the upper edge. The last row of
/// `area` is the edge of the input box when the popup is `joined` to it.
pub(crate) fn render(
    frame: &mut Frame,
    area: Rect,
    joined: bool,
    title: &str,
    rows: &[Continuation],
) {
    let inner = usize::from(area.width.saturating_sub(2 * PANEL_PAD));
    let keys = rows.iter().map(|row| row.key.width()).max().unwrap_or(0);
    let descs = rows.iter().map(|row| row.desc.width()).max().unwrap_or(0);
    let column = (keys + 2 + descs).min(COLUMN_MAX).min(inner);
    let desc_width = column.saturating_sub(keys + 2);
    if rows.is_empty() || area.height <= PANEL_EDGES || desc_width == 0 {
        return;
    }
    let columns = ((inner + 2) / (column + 2)).max(1);
    let visible = usize::from((area.height - PANEL_EDGES).min(10));
    let height = rows.len().div_ceil(columns).min(visible);
    let shown = (height * columns).min(rows.len());

    let theme = crate::theme::current();
    let text = Style::default().fg(theme.overlay_fg);
    let key_style = text.fg(theme.focus_color).add_modifier(Modifier::BOLD);
    let lines: Vec<Line> = (0..height)
        .map(|line| {
            let cells = rows[..shown].iter().skip(line).step_by(height);
            let spans = cells.flat_map(|row| {
                let desc = truncate_to_width(&row.desc, desc_width, "...");
                [
                    Span::styled(pad_to_width(&row.key, keys + 2), key_style),
                    Span::styled(pad_to_width(&desc, desc_width + 2), text),
                ]
            });
            Line::from(spans.collect::<Vec<_>>())
        })
        .collect();
    let height = u16::try_from(height).unwrap_or(u16::MAX) + PANEL_EDGES;
    let panel = Panel {
        area: Rect::new(area.x, area.bottom() - height, area.width, height),
        joined,
    };
    let buf = frame.buffer_mut();
    panel.clear(buf);
    Paragraph::new(lines).render(panel.inner(), buf);
    let hidden = rows.len() - shown;
    let aside = (hidden > 0).then(|| format!("{hidden} more"));
    panel.paint_frame(buf, panel.title(title, None), aside.as_slice(), None);
}
