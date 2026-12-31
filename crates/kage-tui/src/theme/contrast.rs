//! The text colors of a theme that are hard to read.

use ratatui::style::Color;

use super::Theme;
use super::depth::indexed_rgb;

/// The ratio text needs against its background, WCAG 2 level AA.
const TEXT: f64 = 4.5;
/// The ratio of text that recedes on purpose, and of marks.
const QUIET: f64 = 3.0;

/// Every text or mark role with the background role it is painted on
/// and the contrast ratio it needs.
const PAIRS: [(&str, &str, f64); 29] = [
    ("assistant_fg", "bg", TEXT),
    ("assistant_fg", "tool_bg", TEXT),
    ("focus_color", "user_bg", TEXT),
    ("tool_result_fg", "bg", TEXT),
    ("tool_error_fg", "bg", TEXT),
    ("custom_fg", "bg", TEXT),
    ("muted_fg", "bg", TEXT),
    ("status_dim_fg", "status_bg", TEXT),
    ("warning_fg", "bg", TEXT),
    ("success_fg", "bg", TEXT),
    ("md_h1_fg", "bg", TEXT),
    ("md_h2_fg", "bg", TEXT),
    ("md_link_fg", "bg", TEXT),
    ("md_code_fg", "bg", TEXT),
    ("tool_rule", "bg", TEXT),
    ("tool_error_rule", "bg", TEXT),
    ("tool_pending_rule", "bg", TEXT),
    ("input_hint_fg", "bg", TEXT),
    ("overlay_fg", "tool_bg", TEXT),
    ("overlay_selected_fg", "overlay_selected_bg", TEXT),
    ("selection_fg", "selection_color", TEXT),
    ("input_pill_insert_fg", "input_pill_insert_bg", TEXT),
    ("thinking_fg", "bg", QUIET),
    ("input_placeholder_fg", "tool_bg", QUIET),
    ("input_glyph_fg", "tool_bg", QUIET),
    ("input_border_insert", "tool_bg", QUIET),
    ("input_border_visual", "tool_bg", QUIET),
    ("user_rule", "bg", QUIET),
    ("match_color", "bg", QUIET),
];

/// Two roles of a theme that are too close to read one on the other.
#[derive(Clone, Debug, PartialEq)]
pub struct LowContrast {
    /// The role of the text or mark.
    pub text: &'static str,
    /// The role of the background it is painted on.
    pub background: &'static str,
    /// The contrast ratio of the two, from 1 to 21.
    pub ratio: f64,
    /// The ratio the pair needs.
    pub needed: f64,
}

impl Theme {
    /// The role pairs of this theme below the contrast they need: 4.5
    /// for text, 3 for thinking, placeholders and marks. A pair with one
    /// of the terminal's own 16 colors or its default is left out, since
    /// only the terminal knows how those look.
    #[must_use]
    pub fn low_contrast(&self) -> Vec<LowContrast> {
        PAIRS
            .into_iter()
            .filter_map(|(text, background, needed)| {
                let ratio = ratio(self.role(text)?, self.role(background)?)?;
                (ratio < needed).then_some(LowContrast {
                    text,
                    background,
                    ratio,
                    needed,
                })
            })
            .collect()
    }
}

/// The WCAG 2 contrast ratio of two colors.
fn ratio(a: Color, b: Color) -> Option<f64> {
    let (a, b) = (luminance(a)?, luminance(b)?);
    Some((a.max(b) + 0.05) / (a.min(b) + 0.05))
}

/// The WCAG 2 relative luminance of a color that looks the same in every
/// terminal.
pub(super) fn luminance(color: Color) -> Option<f64> {
    let (r, g, b) = match color {
        Color::Rgb(r, g, b) => (r, g, b),
        Color::Indexed(i) if i >= 16 => indexed_rgb(i),
        _ => return None,
    };
    let linear = |channel: u8| {
        let c = f64::from(channel) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    Some(0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_themes_are_readable() {
        for name in Theme::bundled_names() {
            assert_eq!(Theme::by_name(name).low_contrast(), [], "{name}");
        }
    }

    #[test]
    fn a_pair_below_its_ratio_is_reported() {
        let theme = Theme {
            muted_fg: Color::Rgb(0x55, 0x55, 0x55),
            bg: Color::Rgb(0, 0, 0),
            ..Theme::kimi_dark()
        };
        let low = theme.low_contrast();
        assert_eq!(low.len(), 1);
        assert_eq!((low[0].text, low[0].background), ("muted_fg", "bg"));
        assert!((low[0].ratio - 2.82).abs() < 0.01, "{}", low[0].ratio);
    }
}
