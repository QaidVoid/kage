//! The popup that lists the keys continuing a pending key sequence.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};

use super::{UnicodeWidthStr as _, pad_to_width, truncate_to_width};
use crate::keymap::Continuation;

/// Widest a column of the popup grows.
const COLUMN_MAX: usize = 36;

/// Paint `rows` at the bottom of `area`, titled with the pending keys.
/// Rows that do not fit are counted in the bottom border.
pub(crate) fn render(frame: &mut Frame, area: Rect, title: &str, rows: &[Continuation]) {
    let inner = usize::from(area.width.saturating_sub(4));
    let keys = rows.iter().map(|row| row.key.width()).max().unwrap_or(0);
    let descs = rows.iter().map(|row| row.desc.width()).max().unwrap_or(0);
    let column = (keys + 2 + descs).min(COLUMN_MAX).min(inner);
    let desc_width = column.saturating_sub(keys + 2);
    if rows.is_empty() || area.height < 3 || desc_width == 0 {
        return;
    }
    let columns = ((inner + 2) / (column + 2)).max(1);
    let visible = usize::from((area.height - 2).min(10));
    let height = rows.len().div_ceil(columns).min(visible);
    let shown = (height * columns).min(rows.len());

    let theme = crate::theme::current();
    let text = Style::default().fg(theme.overlay_fg).bg(theme.bg);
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
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(text.fg(theme.overlay_border))
        .title(format!(" {title} "))
        .padding(ratatui::widgets::Padding::horizontal(1))
        .style(text);
    if shown < rows.len() {
        block = block.title_bottom(format!(" {} more ", rows.len() - shown));
    }
    let height = u16::try_from(height + 2).unwrap_or(area.height);
    let popup = Rect::new(area.x, area.bottom() - height, area.width, height);
    frame.render_widget(crate::opaque::OpaqueClear, popup);
    frame.render_widget(Paragraph::new(lines).block(block), popup);
}
