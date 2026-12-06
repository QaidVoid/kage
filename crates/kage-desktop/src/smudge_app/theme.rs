//! The smudge theme for the kage shell.
//!
//! The palette mirrors the dark and light kage palettes on the handful of
//! tokens the smudge widgets read. Extra kage tokens are inserted by name so
//! a widget can ask for a role smudge does not name, without changing what
//! the built-in tokens mean. The code tokens follow the same rule: a syntax
//! rule names one of them, and light and dark themes supply its value.

use smudge::markdown::{CodeStyle, CodeTheme, InvalidSelector};
use smudge::prelude::*;

/// The name of the kage surface token.
pub const SURFACE_KAGE: &str = "kage_surface";
/// The name of the kage secondary text token.
pub const TEXT_KAGE_MUTED: &str = "kage_text_muted";
/// The name of the kage warning token.
pub const WARNING_KAGE: &str = "kage_warning";

/// The color of a comment in highlighted code, muted against the surface.
pub const CODE_COMMENT_KAGE: ColorToken = ColorToken("code_comment_kage");
/// The color of a string in highlighted code, kage's green.
pub const CODE_STRING_KAGE: ColorToken = ColorToken("code_string_kage");
/// The color of a numeric literal in highlighted code, kage's violet.
pub const CODE_NUMBER_KAGE: ColorToken = ColorToken("code_number_kage");
/// The color of a keyword in highlighted code, kage's pink.
pub const CODE_KEYWORD_KAGE: ColorToken = ColorToken("code_keyword_kage");
/// The color of a function name in highlighted code, kage's blue.
pub const CODE_FUNCTION_KAGE: ColorToken = ColorToken("code_function_kage");
/// The color of a type name in highlighted code, kage's teal.
pub const CODE_TYPE_KAGE: ColorToken = ColorToken("code_type_kage");
/// The color of a parameter in highlighted code, kage's amber.
pub const CODE_PARAMETER_KAGE: ColorToken = ColorToken("code_parameter_kage");
/// The kage-tinted background of an added diff line.
pub const DIFF_ADDED_KAGE: ColorToken = ColorToken(ColorToken::DIFF_ADDED.0);
/// The kage-tinted background of a removed diff line.
pub const DIFF_REMOVED_KAGE: ColorToken = ColorToken(ColorToken::DIFF_REMOVED.0);

/// Every token this module adds to a smudge theme.
pub const CODE_TOKENS: [ColorToken; 7] = [
    CODE_COMMENT_KAGE,
    CODE_STRING_KAGE,
    CODE_NUMBER_KAGE,
    CODE_KEYWORD_KAGE,
    CODE_FUNCTION_KAGE,
    CODE_TYPE_KAGE,
    CODE_PARAMETER_KAGE,
];

/// Inserts one color by name in `theme`.
fn insert(theme: &mut Theme, name: &'static str, color: Color) {
    theme.colors.insert(name, color);
}

/// Inserts one token's color in `theme`.
fn insert_token(theme: &mut Theme, token: ColorToken, color: Color) {
    insert(theme, token.0, color);
}

/// Builds the smudge theme for a dark or a light desktop.
///
/// The built-in tokens keep their smudge roles; the kage values are inserted
/// under their own names and under the shared roles a kage view reads. The
/// syntax tokens are named, not literal, so a theme switch changes the code
/// colors with no relayout.
#[must_use]
pub fn theme_for(dark: bool) -> Theme {
    let mut theme = if dark { Theme::dark() } else { Theme::light() };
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
            Color::rgb(250, 249, 252),
            Color::rgb(44, 38, 58),
            Color::rgb(100, 92, 116),
            Color::rgb(168, 88, 15),
            Color::rgb(226, 222, 232),
            Color::rgb(131, 100, 9),
        )
    };
    insert(&mut theme, ColorToken::SURFACE.0, surface);
    insert(
        &mut theme,
        ColorToken::SURFACE_HOVER.0,
        if dark {
            Color::rgb(44, 40, 54)
        } else {
            Color::rgb(224, 218, 232)
        },
    );
    insert(&mut theme, ColorToken::TEXT.0, text);
    insert(&mut theme, ColorToken::TEXT_MUTED.0, muted);
    insert(&mut theme, ColorToken::ACCENT.0, accent);
    insert(&mut theme, ColorToken::BORDER.0, border);
    insert(&mut theme, SURFACE_KAGE, surface);
    insert(&mut theme, TEXT_KAGE_MUTED, muted);
    insert(&mut theme, WARNING_KAGE, warning);
    let (added, removed) = if dark {
        (Color::rgb(31, 57, 39), Color::rgb(64, 37, 42))
    } else {
        (Color::rgb(222, 244, 226), Color::rgb(252, 229, 230))
    };
    insert_token(&mut theme, DIFF_ADDED_KAGE, added);
    insert_token(&mut theme, DIFF_REMOVED_KAGE, removed);

    let code = if dark {
        [
            Color::rgb(146, 138, 162), // comment
            Color::rgb(163, 214, 156), // string
            Color::rgb(196, 167, 242), // number
            Color::rgb(244, 149, 173), // keyword
            Color::rgb(138, 180, 248), // function
            Color::rgb(126, 205, 195), // type
            Color::rgb(232, 189, 136), // parameter
        ]
    } else {
        [
            Color::rgb(112, 104, 124), // comment
            Color::rgb(45, 118, 66),   // string
            Color::rgb(112, 64, 168),  // number
            Color::rgb(178, 58, 96),   // keyword
            Color::rgb(35, 87, 168),   // function
            Color::rgb(17, 118, 110),  // type
            Color::rgb(150, 88, 24),   // parameter
        ]
    };
    for (token, color) in CODE_TOKENS.into_iter().zip(code) {
        insert_token(&mut theme, token, color);
    }
    theme
}

/// The syntax rules kage's code views use, starting from smudge's bundled look.
///
/// Each rule names a theme token, so light and dark pick different values for
/// the same scope. Scopes not named here keep the bundled rule's color.
///
/// # Errors
///
/// Returns [`InvalidSelector`] when one of the scope selectors does not parse.
pub fn code_theme() -> Result<CodeTheme, InvalidSelector> {
    let rule = |theme: CodeTheme, selector: &str, token: ColorToken| {
        theme.rule(
            selector,
            CodeStyle {
                color: Some(token.into()),
                ..CodeStyle::default()
            },
        )
    };
    let theme = CodeTheme::bundled();
    let theme = rule(theme, "comment", CODE_COMMENT_KAGE)?;
    let theme = rule(theme, "string", CODE_STRING_KAGE)?;
    let theme = rule(theme, "punctuation.definition.string", CODE_STRING_KAGE)?;
    let theme = rule(theme, "constant.character.escape", CODE_STRING_KAGE)?;
    let theme = rule(theme, "constant.numeric", CODE_NUMBER_KAGE)?;
    let theme = rule(theme, "storage.type.numeric", CODE_NUMBER_KAGE)?;
    let theme = rule(theme, "keyword", CODE_KEYWORD_KAGE)?;
    let theme = rule(theme, "constant.language", CODE_KEYWORD_KAGE)?;
    let theme = rule(theme, "storage.modifier", CODE_KEYWORD_KAGE)?;
    let theme = rule(theme, "storage.type.function", CODE_KEYWORD_KAGE)?;
    let theme = rule(theme, "storage.type.class", CODE_KEYWORD_KAGE)?;
    let theme = rule(theme, "storage.type.struct", CODE_KEYWORD_KAGE)?;
    let theme = rule(theme, "storage.type.enum", CODE_KEYWORD_KAGE)?;
    let theme = rule(theme, "storage.type.trait", CODE_KEYWORD_KAGE)?;
    let theme = rule(theme, "entity.name.function", CODE_FUNCTION_KAGE)?;
    let theme = rule(theme, "support.function", CODE_FUNCTION_KAGE)?;
    let theme = rule(theme, "entity.name.type", CODE_TYPE_KAGE)?;
    let theme = rule(theme, "entity.name.class", CODE_TYPE_KAGE)?;
    let theme = rule(theme, "entity.name.tag", CODE_TYPE_KAGE)?;
    let theme = rule(theme, "support.type", CODE_TYPE_KAGE)?;
    let theme = rule(theme, "support.class", CODE_TYPE_KAGE)?;
    rule(theme, "variable.parameter", CODE_PARAMETER_KAGE)
}
