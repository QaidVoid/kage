//! The frame of the input box, which every dialog, picker and menu opens
//! in.
//!
//! A panel sits on the input box: both are as wide as the screen, and
//! the upper edge of the box is the lower edge of the panel. A panel
//! without a box under it closes with an edge of its own.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget as _;

use super::{UnicodeWidthStr as _, pad_to_width, scroll_offset_centered, truncate_to_width};

/// The rule of an edge.
pub(super) const RULE: &str = "\u{2500}";
/// The side of a frame.
const SIDE: &str = "\u{2502}";
/// The ends of an upper edge. The left one is longer, so the line beside
/// a running turn can end in it.
pub(super) const UPPER: [&str; 2] = ["\u{256d}\u{2500}\u{2500}", "\u{256e}"];
/// The ends of a lower edge.
pub(super) const LOWER: [&str; 2] = ["\u{2570}", "\u{256f}"];
/// Cells of an upper edge that hold no title: its ends, one rule cell at
/// each, and a space around each title.
pub(crate) const UPPER_CHROME: usize = 10;
/// Columns on either side of a panel's content: the side and a blank.
pub(crate) const PANEL_PAD: u16 = 2;
/// Rows a panel's frame takes: its upper edge, and the edge below it,
/// which it may share with the input box.
pub(crate) const PANEL_EDGES: u16 = 2;
/// The mark in front of the selected row of a panel, and its space.
pub(crate) const POINTER: &str = "\u{203a} ";
/// The lead of a row that is not selected, as wide as [`POINTER`].
pub(crate) const NO_POINTER: &str = "  ";
/// Most rows a menu shows before it scrolls.
const MENU_ROWS: usize = 8;

/// The style of the selected row of a panel.
pub(crate) fn selected_style() -> Style {
    let theme = crate::theme::current();
    Style::default()
        .fg(theme.overlay_selected_fg)
        .bg(theme.overlay_selected_bg)
        .add_modifier(Modifier::BOLD)
}

/// One edge of a frame, `width` cells wide: `left` and `right` between
/// the `ends`, each padded by a space, with `fill` for the cells
/// between. A title that does not fit is dropped, `right` first.
pub(super) fn edge_line(
    width: u16,
    ends: [&'static str; 2],
    mut left: Vec<Span<'static>>,
    mut right: Vec<Span<'static>>,
    rule: Style,
    fill: impl Fn(usize) -> Vec<Span<'static>>,
) -> Line<'static> {
    let taken = ends[0].width() + ends[1].width() + 2;
    let room = usize::from(width).saturating_sub(taken);
    let pad = |spans: &mut Vec<Span<'static>>| {
        if !spans.is_empty() {
            spans.insert(0, Span::raw(" "));
            spans.push(Span::raw(" "));
        }
        spans.iter().map(Span::width).sum::<usize>()
    };
    let mut left_width = pad(&mut left);
    let mut right_width = pad(&mut right);
    if left_width + right_width > room {
        right.clear();
        right_width = 0;
    }
    if left_width > room {
        left.clear();
        left_width = 0;
    }
    let mut spans = vec![Span::styled(format!("{}{RULE}", ends[0]), rule)];
    spans.append(&mut left);
    spans.extend(fill(room - left_width - right_width));
    spans.append(&mut right);
    spans.push(Span::styled(format!("{RULE}{}", ends[1]), rule));
    Line::from(spans)
}

/// Paint the sides of a frame over the rows of `area` between its edges.
pub(super) fn paint_sides(buf: &mut Buffer, area: Rect, rule: Style) {
    if area.width < 2 {
        return;
    }
    for y in area.y + 1..area.bottom().saturating_sub(1) {
        buf.set_string(area.x, y, SIDE, rule);
        buf.set_string(area.right() - 1, y, SIDE, rule);
    }
}

/// Fill the rows of `area` between its edges with the color inside the
/// input box.
pub(super) fn fill_inside(buf: &mut Buffer, area: Rect) {
    let theme = crate::theme::current();
    if theme.transparent {
        return;
    }
    let inside = Rect::new(
        area.x + 1.min(area.width),
        area.y + 1.min(area.height),
        area.width.saturating_sub(2),
        area.height.saturating_sub(PANEL_EDGES),
    );
    buf.set_style(inside, Style::default().bg(theme.tool_bg));
}

/// A panel being painted: its place, and whether its last row is the
/// upper edge of the input box.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Panel {
    /// Every cell of the panel, the shared edge included.
    pub area: Rect,
    /// Whether the last row of `area` belongs to the input box.
    pub joined: bool,
}

impl Panel {
    /// The cells that hold the content.
    #[must_use]
    pub(crate) fn inner(self) -> Rect {
        let pad = PANEL_PAD.min(self.area.width / 2);
        Rect::new(
            self.area.x + pad,
            self.area.y + 1.min(self.area.height),
            self.area.width - 2 * pad,
            self.area.height.saturating_sub(PANEL_EDGES),
        )
    }

    /// Whether the panel is too small to hold a frame.
    #[must_use]
    pub(crate) fn is_too_small(self) -> bool {
        self.area.height < PANEL_EDGES || self.area.width < 2 * PANEL_PAD
    }

    /// Blank the panel for its content.
    pub(crate) fn clear(self, buf: &mut Buffer) {
        let own = Rect {
            height: self.area.height.saturating_sub(u16::from(self.joined)),
            ..self.area
        };
        crate::opaque::OpaqueClear.render(own, buf);
        fill_inside(buf, self.area);
    }

    /// Paint the frame: `title` on the left of the upper edge and as many
    /// parts of `aside` as fit on the right. Without a `color` the panel
    /// takes the one of the input box it is joined to.
    pub(crate) fn paint_frame(
        self,
        buf: &mut Buffer,
        title: Vec<Span<'static>>,
        aside: &[String],
        color: Option<Color>,
    ) {
        if self.is_too_small() {
            return;
        }
        let Self { area, joined } = self;
        let theme = crate::theme::current();
        let last = area.bottom() - 1;
        let color = color.unwrap_or(if joined {
            buf[(area.x, last)].fg
        } else {
            theme.overlay_border
        });
        let rule = Style::default().fg(color);
        paint_sides(buf, area, rule);

        let used = title.iter().map(Span::width).sum::<usize>();
        let room = usize::from(area.width).saturating_sub(UPPER_CHROME + used);
        let mut text = String::new();
        for part in aside {
            let next = if text.is_empty() {
                part.clone()
            } else {
                format!("{text} \u{b7} {part}")
            };
            if next.width() > room {
                break;
            }
            text = next;
        }
        let muted = Style::default().fg(theme.muted_fg);
        let right = (!text.is_empty()).then(|| Span::styled(text, muted));
        let plain = |cells: usize| vec![Span::styled(RULE.repeat(cells), rule)];
        let right = right.into_iter().collect();
        let upper = edge_line(area.width, UPPER, title, right, rule, plain);
        buf.set_line(area.x, area.y, &upper, area.width);
        if joined {
            buf[(area.x, last)].set_symbol("\u{251c}").set_fg(color);
            buf[(area.right() - 1, last)]
                .set_symbol("\u{2524}")
                .set_fg(color);
            let turn = area.x + super::buffer::MARK_COLUMN;
            if turn < area.right() && buf[(turn, last)].symbol() == TURN_END {
                buf[(turn, last)].set_symbol(RULE);
            }
        } else {
            let lower = edge_line(area.width, LOWER, Vec::new(), Vec::new(), rule, plain);
            buf.set_line(area.x, last, &lower, area.width);
        }
    }

    /// `text` as the title of the panel, cut to the room on its edge. What
    /// follows a name and a dot is muted, unless the title has a `color`.
    #[must_use]
    pub(crate) fn title(self, text: &str, color: Option<Color>) -> Vec<Span<'static>> {
        let room = usize::from(self.area.width).saturating_sub(UPPER_CHROME);
        let text = truncate_to_width(text, room, "\u{2026}");
        if text.is_empty() {
            return Vec::new();
        }
        let theme = crate::theme::current();
        let strong = |color| Style::default().fg(color).add_modifier(Modifier::BOLD);
        if let Some(color) = color {
            return vec![Span::styled(text, strong(color))];
        }
        let end = text.find(" \u{b7} ").unwrap_or(text.len());
        let (name, facts) = text.split_at(end);
        vec![
            Span::styled(name.to_owned(), strong(theme.overlay_fg)),
            Span::styled(facts.to_owned(), Style::default().fg(theme.muted_fg)),
        ]
    }
}

/// The end of the line beside a running turn in the edge below it.
const TURN_END: &str = "\u{2534}";

/// Let the line beside a running turn end in the upper edge of a frame,
/// in row `y`, when it reaches it.
pub(super) fn join_turn_line(buf: &mut Buffer, area: Rect, y: u16) {
    let x = area.x + super::buffer::MARK_COLUMN;
    if y == 0 || y >= buf.area.bottom() || x >= area.right() {
        return;
    }
    if buf[(x, y - 1)].symbol() == super::buffer::TURN_LINE && buf[(x, y)].symbol() == RULE {
        buf[(x, y)].set_symbol(TURN_END);
    }
}

/// One row of a menu.
#[derive(Clone, Debug)]
pub(crate) struct MenuRow<'a> {
    /// What the row inserts or runs.
    pub label: std::borrow::Cow<'a, str>,
    /// What it is for.
    pub detail: Option<&'a str>,
}

/// Rows a menu of `total` entries takes with its frame, in at most `room`
/// rows. Zero when not even one entry fits.
#[must_use]
pub(crate) fn menu_height(total: usize, room: u16) -> u16 {
    if total == 0 || room <= PANEL_EDGES {
        return 0;
    }
    let rows = u16::try_from(total.min(MENU_ROWS)).unwrap_or(u16::MAX);
    rows.saturating_add(PANEL_EDGES).min(room)
}

/// Paint a menu of `rows` into `panel`, scrolled to the `selected` one,
/// with its place among all of them on the upper edge.
pub(crate) fn paint_menu(
    buf: &mut Buffer,
    panel: Panel,
    rows: &[MenuRow<'_>],
    selected: Option<usize>,
) {
    if panel.is_too_small() {
        return;
    }
    panel.clear(buf);
    let inner = panel.inner();
    let theme = crate::theme::current();
    let visible = usize::from(inner.height);
    let offset = scroll_offset_centered(selected.unwrap_or(0), rows.len(), visible);
    let page = || rows.iter().enumerate().skip(offset).take(visible);
    let labels = page().map(|(_, row)| row.label.width()).max().unwrap_or(0);
    let width = usize::from(inner.width);
    for (y, (index, row)) in (inner.y..inner.bottom()).zip(page()) {
        let on = selected == Some(index);
        let (lead, main, aside) = if on {
            let style = selected_style();
            (POINTER, style, style.remove_modifier(Modifier::BOLD))
        } else {
            let main = Style::default().fg(theme.overlay_fg);
            (NO_POINTER, main, main.fg(theme.muted_fg))
        };
        let label = format!("{lead}{}", pad_to_width(&row.label, labels));
        let room = width.saturating_sub(label.width() + 2);
        let detail = truncate_to_width(row.detail.unwrap_or(""), room, "\u{2026}");
        let line = Line::from(vec![
            Span::styled(label, main),
            Span::styled(pad_to_width(&format!("  {detail}"), room + 2), aside),
        ]);
        buf.set_line(inner.x, y, &line, inner.width);
    }
    let total = rows.len();
    let aside = match selected {
        Some(index) => format!("{} of {total}", index + 1),
        None => total.to_string(),
    };
    panel.paint_frame(buf, Vec::new(), &[aside], None);
}
