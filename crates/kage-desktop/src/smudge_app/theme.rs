//! The smudge theme for the kage shell.
//!
//! The palette mirrors the dark and light kage palettes on the handful of
//! tokens the smudge widgets read. Extra kage tokens are inserted by name so
//! a widget can ask for a role smudge does not name, without changing what
//! the built-in tokens mean.

use smudge::prelude::*;

/// The name of the kage surface token.
pub const SURFACE_KAGE: &str = "kage_surface";
/// The name of the kage secondary text token.
pub const TEXT_KAGE_MUTED: &str = "kage_text_muted";
/// The name of the kage warning token.
pub const WARNING_KAGE: &str = "kage_warning";

/// Inserts one color by name in `theme`.
fn insert(theme: &mut Theme, name: &'static str, color: Color) {
    theme.colors.insert(name, color);
}

/// Builds the smudge theme for a dark or a light desktop.
///
/// The built-in tokens keep their smudge roles; the kage values are inserted
/// under their own names and under the shared roles a kage view reads.
#[must_use]
pub fn theme_for(dark: bool) -> Theme {
    let mut theme = if dark {
        Theme::dark()
    } else {
        Theme::light()
    };
    let (surface, text, muted, accent, border, warning) = if dark {
        (
            Color::rgb(23, 21, 29),
            Color::rgb(236, 232, 246),
            Color::rgb(180, 174, 196),
            Color::rgb(242, 166, 90),
            Color::rgb(56, 52, 68),
            Color::rgb(232, 201, 106),
        )
    } else {
        (
            Color::rgb(239, 236, 243),
            Color::rgb(26, 20, 46),
            Color::rgb(90, 82, 108),
            Color::rgb(168, 88, 15),
            Color::rgb(206, 198, 218),
            Color::rgb(131, 100, 9),
        )
    };
    insert(&mut theme, ColorToken::SURFACE.0, surface);
    insert(&mut theme, ColorToken::TEXT.0, text);
    insert(&mut theme, ColorToken::TEXT_MUTED.0, muted);
    insert(&mut theme, ColorToken::ACCENT.0, accent);
    insert(&mut theme, ColorToken::BORDER.0, border);
    insert(&mut theme, SURFACE_KAGE, surface);
    insert(&mut theme, TEXT_KAGE_MUTED, muted);
    insert(&mut theme, WARNING_KAGE, warning);
    theme
}
