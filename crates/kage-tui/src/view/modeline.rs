//! Modeline, chrome, spinner, and input geometry.

use std::sync::atomic::{AtomicBool, Ordering};

use super::*;

use crate::theme::Slot;

/// The style of a [`kage_plugin::ChromeSpan`] against the active theme.
/// `base` carries the row's default colors. The span's `hl` group
/// patches it first, then its `fg` and `bg` override it when they
/// resolve (see [`crate::theme::Theme::span_color`]). A color that does
/// not resolve is dropped, so the span inherits.
pub(super) fn chrome_style(span: &kage_plugin::ChromeSpan, base: Style) -> Style {
    let theme = crate::theme::current();
    let mut style = base;
    if let Some(group) = &span.hl {
        style = style.patch(theme.group_style(group));
    }
    let color = |name: &Option<String>, slot| theme.span_color(name.as_deref()?, slot);
    if let Some(fg) = color(&span.fg, Slot::Fg) {
        style = style.fg(fg);
    }
    if let Some(bg) = color(&span.bg, Slot::Bg) {
        style = style.bg(bg);
    }
    [
        (span.bold, Modifier::BOLD),
        (span.dim, Modifier::DIM),
        (span.italic, Modifier::ITALIC),
        (span.underline, Modifier::UNDERLINED),
    ]
    .into_iter()
    .filter(|(on, _)| *on)
    .fold(style, |style, (_, modifier)| style.add_modifier(modifier))
}

/// Lowercase label for a permission override pill.
pub(super) fn mode_label(mode: kage_core::permissions::PermissionAction) -> &'static str {
    match mode {
        kage_core::permissions::PermissionAction::Allow => "allow",
        kage_core::permissions::PermissionAction::Ask => "ask",
        kage_core::permissions::PermissionAction::Deny => "read-only",
    }
}

/// Whether anything on the screen moves by the clock, from `ui.motion`.
static MOTION: AtomicBool = AtomicBool::new(true);

/// Turn everything that moves by the clock on or off.
pub(crate) fn set_motion(on: bool) {
    MOTION.store(on, Ordering::Relaxed);
}

/// Whether things on the screen may move by the clock.
pub(crate) fn motion() -> bool {
    MOTION.load(Ordering::Relaxed)
}

/// The wall clock in milliseconds. Everything that moves takes its step
/// from it, so a paint needs no frame counter.
fn clock_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

/// The mark of running work: a turning half moon from the Geometric
/// Shapes block, one of the few symbol ranges terminal fonts ship
/// reliably. Rarer ranges paint as a blank or a hollow box.
const SPINNER_FRAMES: &[&str] = &["\u{25d0}", "\u{25d3}", "\u{25d1}", "\u{25d2}"];

/// How long one spinner frame holds before the next: slow enough to
/// read as calm, and few repaints for a long run.
const SPINNER_FRAME_MS: u128 = 400;

/// The eyes of the kage cat during a run and how long each look holds,
/// in milliseconds: left, ahead, right, ahead, and a blink.
const EYES_WORKING: [(&str, u128); 5] = [
    ("\u{258c}  \u{258c}", 1000),
    (EYES_AHEAD, 600),
    ("\u{2590}  \u{2590}", 1000),
    (EYES_AHEAD, 600),
    ("\u{2500}  \u{2500}", 150),
];

/// The open eyes of the kage cat, looking ahead.
const EYES_AHEAD: &str = "\u{2590}  \u{258c}";

/// The half-closed eyes of the kage cat between runs.
pub(super) const EYES_RESTING: &str = "\u{2597}  \u{2596}";

/// How long the light on the line beside a running turn rests on a row.
const LIGHT_MS: u128 = 90;

/// What the clock alone moves on the screen during a run, at one moment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Moving {
    spinner: &'static str,
    eyes: &'static str,
    /// Steps the light on the turn line has taken, while it moves.
    light: Option<u128>,
    /// Whole seconds, which the timers show even when nothing moves.
    seconds: u128,
}

impl Moving {
    fn at(ms: u128, motion: bool) -> Self {
        let seconds = ms / 1000;
        if !motion {
            return Self {
                spinner: SPINNER_FRAMES[0],
                eyes: EYES_AHEAD,
                light: None,
                seconds,
            };
        }
        let turns = SPINNER_FRAMES.len() as u128;
        let frame = usize::try_from(ms / SPINNER_FRAME_MS % turns).unwrap_or(0);
        let mut left = ms % EYES_WORKING.iter().map(|(_, hold)| hold).sum::<u128>();
        let eyes = EYES_WORKING.iter().find(|(_, hold)| {
            let shown = left < *hold;
            left = left.saturating_sub(*hold);
            shown
        });
        Self {
            spinner: SPINNER_FRAMES[frame],
            eyes: eyes.map_or(EYES_AHEAD, |(eyes, _)| eyes),
            light: Some(ms / LIGHT_MS),
            seconds,
        }
    }
}

/// What the clock moves right now. The event loop repaints a run when it
/// differs from the last paint.
pub(crate) fn animation_frame() -> Moving {
    Moving::at(clock_ms(), motion())
}

pub(crate) fn spinner_frame() -> &'static str {
    animation_frame().spinner
}

/// The eyes of the kage cat at this moment of a run.
pub(super) fn eyes_working() -> &'static str {
    animation_frame().eyes
}

/// The row of a turn line `rows` long that the light is on, if any. It
/// walks down the line, then stays away for a while.
pub(super) fn turn_light(rows: u16) -> Option<u16> {
    let cycle = u128::from(rows) + 12;
    u16::try_from(animation_frame().light? % cycle)
        .ok()
        .filter(|row| *row < rows)
}

pub(crate) fn mode_border_color(theme: &crate::theme::Theme, mode: Mode) -> Color {
    match mode {
        Mode::Normal => theme.input_border_normal,
        Mode::Insert => theme.input_border_insert,
        Mode::Visual => theme.input_border_visual,
    }
}

pub(crate) fn mode_pill_style(theme: &crate::theme::Theme, mode: Mode) -> Style {
    let fg = match mode {
        Mode::Normal => theme.input_pill_normal_fg,
        Mode::Insert => theme.input_pill_insert_fg,
        Mode::Visual => theme.input_pill_visual_fg,
    };
    Style::default().fg(fg).add_modifier(Modifier::BOLD)
}

/// Total visual rows the input text occupies inside `body_width`,
/// counting wrapped continuation rows. Empty logical lines still
/// count for one row each (so a trailing newline grows the input).
#[must_use]
pub fn input_visual_row_count(text: &str, body_width: u16) -> u16 {
    u16::try_from(wrap_input_rows(text, body_width).len()).unwrap_or(u16::MAX)
}

/// Visual `(row, col)` of the cursor in the wrapped layout. Walks
/// the same wrap plan [`build_input_body_lines`] paints so the
/// cursor lands on the row and column that match what's on screen,
/// regardless of whether the row break was a soft (word) or hard
/// (mid-character) cut.
pub(crate) fn input_visual_cursor(text: &str, cursor: usize, body_width: u16) -> (u16, u16) {
    let rows = wrap_input_rows(text, body_width);
    if rows.is_empty() {
        return (0, 0);
    }
    let cursor = cursor.min(text.len());
    for (idx, (start, end)) in rows.iter().enumerate() {
        if cursor <= *end {
            let row_text = text.get(*start..cursor).unwrap_or("");
            let col = row_text.width();
            return (
                u16::try_from(idx).unwrap_or(u16::MAX),
                u16::try_from(col).unwrap_or(u16::MAX),
            );
        }
    }
    let (last_start, last_end) = rows[rows.len() - 1];
    let last_chars = text[last_start..last_end].width();
    (
        u16::try_from(rows.len() - 1).unwrap_or(u16::MAX),
        u16::try_from(last_chars).unwrap_or(u16::MAX),
    )
}

/// How many rows to scroll the input Paragraph so the cursor's
/// visual row stays inside `body_area`. Wrap-aware: a long single
/// logical line that wraps to many visual rows scrolls correctly.
pub(crate) fn input_scroll_offset(input: &InputState, body_area: ratatui::layout::Rect) -> u16 {
    if body_area.height == 0 || body_area.width == 0 {
        return 0;
    }
    let (cursor_row, _) = input_visual_cursor(input.text(), input.cursor(), body_area.width);
    let max_visible_row = body_area.height.saturating_sub(1);
    cursor_row.saturating_sub(max_visible_row)
}

/// Compute the screen position of the prompt cursor inside the input
/// body area. Returns `None` if `body_area` is empty. Wrap-aware:
/// the visual `(row, col)` mirrors what `Paragraph::wrap` paints,
/// so a long line that wraps places the cursor on the right wrapped
/// row instead of clamping to the right edge of row 0.
pub(crate) fn input_cursor_position(
    input: &InputState,
    body_area: ratatui::layout::Rect,
    scroll_off: u16,
) -> Option<(u16, u16)> {
    if body_area.height == 0 || body_area.width == 0 {
        return None;
    }
    let max_x = body_area.x + body_area.width - 1;
    let max_y = body_area.y + body_area.height - 1;
    let (row, col) = input_visual_cursor(input.text(), input.cursor(), body_area.width);
    let row_offset = row.saturating_sub(scroll_off);
    let cx = body_area.x.saturating_add(col).min(max_x);
    let cy = body_area.y.saturating_add(row_offset).min(max_y);
    Some((cx, cy))
}

#[cfg(test)]
mod tests {
    use kage_plugin::ChromeSpan;

    use super::*;
    use crate::theme::{self, Theme};

    fn span(fg: &str) -> ChromeSpan {
        ChromeSpan {
            text: "x".into(),
            fg: Some(fg.into()),
            ..ChromeSpan::default()
        }
    }

    #[test]
    fn span_color_resolves_a_theme_role_then_ratatui_grammar() {
        theme::set_current(Theme {
            muted_fg: Color::Rgb(1, 2, 3),
            ..Theme::default()
        });
        let colors = ["muted_fg", "red", "nope"]
            .map(|color| chrome_style(&span(color), Style::default()).fg);
        theme::reset_current_for_tests();
        assert_eq!(colors, [Some(Color::Rgb(1, 2, 3)), Some(Color::Red), None]);
    }

    #[test]
    fn span_hl_and_group_colors_resolve_at_paint_time() {
        use kage_core::highlight::HlSpec;

        let mut hl = theme::groups_for("default", &[])
            .unwrap()
            .into_highlights("default");
        hl.set(
            "Loud",
            HlSpec {
                bg: Some("#0a0b0c".into()),
                italic: true,
                underline: true,
                ..HlSpec::default()
            },
        )
        .unwrap();
        theme::set_current(Theme::from_groups(&hl));
        let muted = theme::current().muted_fg;
        let bubble = theme::current().user_bg;
        let spans = [
            ChromeSpan {
                hl: Some("KageMuted".into()),
                bold: true,
                ..ChromeSpan::default()
            },
            ChromeSpan {
                hl: Some("Loud".into()),
                fg: Some("KageMuted".into()),
                ..ChromeSpan::default()
            },
            ChromeSpan {
                fg: Some("Loud".into()),
                bg: Some("KageUserBubble".into()),
                ..ChromeSpan::default()
            },
        ];
        let [a, b, c] = spans.map(|span| chrome_style(&span, Style::default().fg(Color::White)));
        theme::reset_current_for_tests();
        assert_eq!(a.fg, Some(muted));
        assert!(a.add_modifier.contains(Modifier::BOLD));
        assert_eq!(b.fg, Some(muted));
        assert_eq!(b.bg, Some(Color::Rgb(10, 11, 12)));
        assert!(
            b.add_modifier
                .contains(Modifier::ITALIC | Modifier::UNDERLINED)
        );
        assert_eq!(c.fg, Some(Color::White));
        assert_eq!(c.bg, Some(bubble));
    }

    #[test]
    fn only_the_seconds_move_without_motion() {
        let still = Moving::at(5_000, false);
        assert!((5_000..6_000).all(|ms| Moving::at(ms, false) == still));
        assert_ne!(Moving::at(6_000, false), still, "timers still count");
        assert_ne!(Moving::at(5_500, true), Moving::at(5_000, true));
    }
}
