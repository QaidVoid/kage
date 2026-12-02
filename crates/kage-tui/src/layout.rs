//! Layout regions: header, conversation buffer, activity, input, and footer.
//!
//! ratatui already implements differential rendering, so this crate's
//! "layout engine" is a thin helper over [`ratatui::layout::Layout`]
//! that locks in the kage TUI's vertical structure:
//!
//! ```text
//! +-----------------------------+
//! | header (0 or 1 row)         |  collapses when empty
//! +-----------------------------+
//! | conversation buffer (rest)  |
//! +-----------------------------+
//! | inline band (0 or more)     |  the completion panel
//! +-----------------------------+
//! | activity (0 or 1 row)       |  the working row
//! +-----------------------------+
//! | top rule                    |
//! | input content (1..max rows) |  input
//! | bottom rule                 |
//! +-----------------------------+
//! | footer (1..4 rows)          |  `:` and `/` lines take the top row
//! +-----------------------------+
//! ```
//!
//! The caller decides every height except the buffer's per frame and
//! passes them as [`Heights`]. The input grows with its content up to
//! a small cap ([`input_height_for`]) so a runaway prompt never eats
//! the entire screen; [`INPUT_CHROME_LINES`] is the two rules around
//! the content.

use std::sync::RwLock;

use kage_core::sync::{read, write};
use ratatui::layout::{Constraint, Direction, Layout, Rect};

/// Default minimum number of *content* rows the input card holds.
/// The live value is configurable via [`set_input_bounds`].
pub const INPUT_CONTENT_MIN_LINES: u16 = 1;
/// Default maximum number of *content* rows the input card holds
/// before it stops growing. Past this the user scrolls inside the
/// card. The live value is configurable via [`set_input_bounds`].
pub const INPUT_CONTENT_MAX_LINES: u16 = 8;

/// Hard ceiling on the configurable input content max, so a bad
/// config value cannot let the input eat the whole screen.
pub const INPUT_CONTENT_MAX_CEILING: u16 = 64;

/// Live, host-configurable `(content_min, content_max)` bounds. The
/// host sets this once at startup from `[ui]` config; the renderer
/// reads it. Defaults match the `*_LINES` constants so behavior is
/// unchanged until a user opts in. Mirrors the `theme` global.
static INPUT_BOUNDS: RwLock<(u16, u16)> =
    RwLock::new((INPUT_CONTENT_MIN_LINES, INPUT_CONTENT_MAX_LINES));

/// Read the live `(content_min, content_max)` bounds.
#[must_use]
fn input_bounds() -> (u16, u16) {
    *read(&INPUT_BOUNDS)
}

/// Set the input card's content-row bounds from config. `min` is
/// clamped to `1..=INPUT_CONTENT_MAX_CEILING` and `max` to
/// `min..=INPUT_CONTENT_MAX_CEILING`, so an out-of-range or inverted
/// config can never wedge the layout.
pub fn set_input_bounds(min: u16, max: u16) {
    *write(&INPUT_BOUNDS) = clamp_bounds(min, max);
}

fn clamp_bounds(min: u16, max: u16) -> (u16, u16) {
    let min = min.clamp(1, INPUT_CONTENT_MAX_CEILING);
    (min, max.clamp(min, INPUT_CONTENT_MAX_CEILING))
}

/// Rows the rules above and below the input content claim.
pub const INPUT_CHROME_LINES: u16 = 2;
/// Total minimum input region height (content + chrome).
pub const INPUT_MIN_LINES: u16 = INPUT_CONTENT_MIN_LINES + INPUT_CHROME_LINES;
/// Total maximum input region height (content + chrome).
pub const INPUT_MAX_LINES: u16 = INPUT_CONTENT_MAX_LINES + INPUT_CHROME_LINES;

/// Row heights of the fixed regions for one frame. The buffer takes
/// whatever is left.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Heights {
    /// Header rows: 1 when the header slot paints anything, else 0.
    pub header: u16,
    /// Inline completion band rows: 0 while the band is closed.
    pub ivy: u16,
    /// Activity rows: 1 when the activity slot paints anything, else 0.
    pub activity: u16,
    /// Input rows, rules included.
    pub input: u16,
    /// Footer rows.
    pub footer: u16,
}

/// Output of [`split`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Regions {
    /// Top row (session title, widgets, search count). Zero height
    /// while the header slot paints nothing.
    pub header: Rect,
    /// Center conversation buffer; consumes whatever vertical space is
    /// left after the other regions.
    pub buffer: Rect,
    /// Inline completion band, between the buffer and the activity row.
    /// Zero height while the band is closed.
    pub ivy: Rect,
    /// The working row. Zero height while the activity slot paints
    /// nothing.
    pub activity: Rect,
    /// The input: a top rule, the content rows and a bottom rule.
    pub input: Rect,
    /// Bottom row: the footer slot, or the open `:` or `/` line.
    pub footer: Rect,
}

/// Split `area` into the kage regions, top to bottom, with the given
/// fixed heights. The buffer takes the rest.
#[must_use]
pub fn split(area: Rect, heights: Heights) -> Regions {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(heights.header),
            Constraint::Min(0),
            Constraint::Length(heights.ivy),
            Constraint::Length(heights.activity),
            Constraint::Length(heights.input),
            Constraint::Length(heights.footer),
        ])
        .split(area);
    Regions {
        header: chunks[0],
        buffer: chunks[1],
        ivy: chunks[2],
        activity: chunks[3],
        input: chunks[4],
        footer: chunks[5],
    }
}

/// Clamp the inline band height to the rows left after the other fixed
/// regions, so a short frame never pushes the band past the buffer.
#[must_use]
pub fn clamp_ivy_height(area: Rect, heights: Heights) -> u16 {
    let fixed = heights
        .header
        .saturating_add(heights.activity)
        .saturating_add(heights.input)
        .saturating_add(heights.footer);
    heights.ivy.min(area.height.saturating_sub(fixed))
}

/// Pick the input region height that fits `content_lines` of text,
/// adding the two rules. Result is in
/// [`INPUT_MIN_LINES`]..=[`INPUT_MAX_LINES`] under the default bounds.
#[must_use]
pub fn input_height_for(content_lines: u16) -> u16 {
    input_height_within(content_lines, input_bounds())
}

fn input_height_within(content_lines: u16, (cmin, cmax): (u16, u16)) -> u16 {
    content_lines
        .clamp(cmin, cmax)
        .saturating_add(INPUT_CHROME_LINES)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heights(header: u16, ivy: u16, activity: u16, input: u16) -> Heights {
        Heights {
            header,
            ivy,
            activity,
            input,
            footer: 1,
        }
    }

    #[test]
    fn split_stacks_every_height_combination_top_to_bottom() {
        let area = Rect::new(0, 0, 80, 24);
        for header in [0, 1] {
            for ivy in [0, 8] {
                for activity in [0, 1] {
                    for input in [INPUT_MIN_LINES, INPUT_MAX_LINES] {
                        let r = split(area, heights(header, ivy, activity, input));
                        let label = format!(
                            "header {header}, ivy {ivy}, activity {activity}, input {input}"
                        );
                        assert_eq!(r.header, Rect::new(0, 0, 80, header), "{label}");
                        assert_eq!(r.buffer.y, header, "{label}");
                        assert_eq!(
                            r.buffer.height,
                            24 - header - ivy - activity - input - 1,
                            "{label}"
                        );
                        assert_eq!(r.ivy, Rect::new(0, r.buffer.bottom(), 80, ivy), "{label}");
                        assert_eq!(r.activity.y, r.ivy.bottom(), "{label}");
                        assert_eq!(r.activity.height, activity, "{label}");
                        assert_eq!(
                            r.input,
                            Rect::new(0, r.activity.bottom(), 80, input),
                            "{label}"
                        );
                        assert_eq!(r.footer, Rect::new(0, 23, 80, 1), "{label}");
                    }
                }
            }
        }
    }

    #[test]
    fn inline_band_heights_sum_to_the_frame_at_common_sizes() {
        for (width, height, band) in [
            (160, 40, 16),
            (120, 40, 14),
            (100, 30, 10),
            (80, 24, 8),
            (60, 20, 6),
        ] {
            let area = Rect::new(0, 0, width, height);
            let mut heights = heights(1, band, 0, INPUT_MIN_LINES);
            heights.ivy = clamp_ivy_height(area, heights);
            let r = split(area, heights);
            let total = r.header.height
                + r.buffer.height
                + r.ivy.height
                + r.activity.height
                + r.input.height
                + r.footer.height;
            assert_eq!(total, height, "{width}x{height}");
            assert!(r.buffer.height > 0, "{width}x{height}");
            assert_eq!(r.ivy.height, band, "{width}x{height}");
        }
    }

    #[test]
    fn an_inline_band_larger_than_the_free_rows_is_clamped_to_zero() {
        let area = Rect::new(0, 0, 80, 5);
        let mut heights = heights(1, 8, 0, INPUT_MIN_LINES);
        heights.ivy = clamp_ivy_height(area, heights);
        assert_eq!(heights.ivy, 0);
        let r = split(area, heights);
        assert_eq!(r.buffer.height, 0);
        assert_eq!(r.ivy.height, 0);
        assert_eq!(r.footer, Rect::new(0, 4, 80, 1));
    }

    #[test]
    fn a_terminal_shorter_than_the_chrome_leaves_no_buffer_rows() {
        let area = Rect::new(0, 0, 80, 5);
        let r = split(area, heights(1, 0, 0, INPUT_MIN_LINES));
        assert_eq!(r.buffer.height, 0);
        assert_eq!(r.buffer.y + r.buffer.height, r.activity.y);
    }

    #[test]
    fn input_height_for_clamps_both_directions() {
        assert_eq!(input_height_for(0), INPUT_MIN_LINES);
        assert_eq!(input_height_for(1), INPUT_MIN_LINES);
        assert_eq!(input_height_for(3), 3 + INPUT_CHROME_LINES);
        assert_eq!(input_height_for(8), INPUT_MAX_LINES);
        assert_eq!(input_height_for(20), INPUT_MAX_LINES);
    }

    #[test]
    fn clamp_bounds_keeps_a_valid_interval_when_the_min_exceeds_the_ceiling() {
        for (min, max) in [
            (INPUT_CONTENT_MAX_CEILING + 1, 8),
            (u16::MAX, 0),
            (0, 0),
            (5, 2),
            (u16::MAX, u16::MAX),
        ] {
            let (lo, hi) = clamp_bounds(min, max);
            assert!(lo >= 1, "min {min}, max {max} produced {lo}");
            assert!(
                lo <= hi && hi <= INPUT_CONTENT_MAX_CEILING,
                "min {min}, max {max} produced ({lo}, {hi})"
            );
        }
        assert_eq!(
            clamp_bounds(INPUT_CONTENT_MAX_CEILING + 1, 8),
            (INPUT_CONTENT_MAX_CEILING, INPUT_CONTENT_MAX_CEILING)
        );
        assert_eq!(
            clamp_bounds(u16::MAX, 0),
            (INPUT_CONTENT_MAX_CEILING, INPUT_CONTENT_MAX_CEILING)
        );
        assert_eq!(clamp_bounds(0, 0), (1, 1));
        assert_eq!(clamp_bounds(5, 2), (5, 5));
    }

    #[test]
    fn configured_bounds_resize_the_input() {
        let bounds = clamp_bounds(2, 20);
        assert_eq!(input_height_within(15, bounds), 15 + INPUT_CHROME_LINES);
        assert_eq!(
            input_height_within(0, bounds),
            2 + INPUT_CHROME_LINES,
            "min floor"
        );
        let capped = input_height_within(99, bounds);
        assert_eq!(capped, 20 + INPUT_CHROME_LINES, "max cap");
        let r = split(Rect::new(0, 0, 80, 40), heights(0, 0, 0, capped));
        assert_eq!(r.input.height, 20 + INPUT_CHROME_LINES);
        let bounds = clamp_bounds(0, 9999);
        assert_eq!(
            input_height_within(0, bounds),
            1 + INPUT_CHROME_LINES,
            "min floored to 1"
        );
        assert_eq!(
            input_height_within(9999, bounds),
            INPUT_CONTENT_MAX_CEILING + INPUT_CHROME_LINES,
            "max clamped to ceiling"
        );
    }
}
