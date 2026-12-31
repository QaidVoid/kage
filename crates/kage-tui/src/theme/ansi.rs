//! The bundled theme that paints with the terminal's own colors.

use kage_core::highlight::Highlights;
use ratatui::style::Color;

use super::Theme;

impl Theme {
    /// The colors the terminal itself is set to: its default text and
    /// background, and its 16 ANSI colors for everything that stands
    /// out. Only selections have a fill.
    #[must_use]
    pub fn terminal_colors() -> Self {
        let plain = Color::Reset;
        let quiet = Color::DarkGray;
        let accent = Color::Cyan;
        Self {
            name: "terminal".into(),
            transparent: false,
            bg: plain,
            user_bg: plain,
            assistant_rule: quiet,
            user_rule: accent,
            tool_bg: plain,
            tool_error_bg: plain,
            tool_pending_bg: plain,
            tool_rule: Color::Yellow,
            tool_error_rule: Color::Red,
            tool_pending_rule: Color::Yellow,
            assistant_fg: plain,
            thinking_fg: quiet,
            tool_result_fg: plain,
            tool_error_fg: Color::Red,
            custom_fg: plain,
            status_bg: plain,
            status_dim_fg: quiet,
            muted_fg: quiet,
            match_color: Color::Yellow,
            selection_color: Color::Blue,
            focus_color: plain,
            input_border_normal: quiet,
            input_border_insert: accent,
            input_border_visual: Color::Magenta,
            input_pill_normal_bg: plain,
            input_pill_normal_fg: plain,
            input_pill_insert_bg: accent,
            input_pill_insert_fg: Color::Black,
            input_pill_visual_bg: Color::Magenta,
            input_pill_visual_fg: Color::Black,
            input_glyph_fg: accent,
            input_placeholder_fg: quiet,
            input_hint_fg: quiet,
            modeline_bg: plain,
            modeline_fg: quiet,
            overlay_fg: plain,
            overlay_border: quiet,
            overlay_selected_bg: Color::Blue,
            overlay_selected_fg: Color::White,
            selection_fg: Color::White,
            warning_fg: Color::Yellow,
            md_h1_fg: accent,
            md_h2_fg: Color::Magenta,
            md_link_fg: Color::Blue,
            md_code_fg: accent,
            success_fg: Color::Green,
            groups: Highlights::new(),
        }
    }
}
