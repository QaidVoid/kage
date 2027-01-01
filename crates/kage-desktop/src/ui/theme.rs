//! The smudge theme for the kage shell.
//!
//! The palette mirrors the dark and light kage palettes on the handful of
//! tokens the smudge widgets read. Extra kage tokens are inserted by name so
//! a widget can ask for a role smudge does not name, without changing what
//! the built-in tokens mean. The code tokens follow the same rule: a syntax
//! rule names one of them, and light and dark themes supply its value.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use kage_client::wire::UserTheme;
use smudge::core::App;
use smudge::core::stylesheet::Stylesheet;
use smudge::core::theme::ColorScheme;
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

/// The fill behind a changed word of an added diff line.
pub const DIFF_ADD_WORD_KAGE: ColorToken = ColorToken("diff_add_word_kage");
/// The fill behind a changed word of a removed diff line.
pub const DIFF_DEL_WORD_KAGE: ColorToken = ColorToken("diff_del_word_kage");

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

/// The color of each grammar scope in kage's code views and diffs.
pub(super) const CODE_RULES: [(&str, ColorToken); 22] = [
    ("comment", CODE_COMMENT_KAGE),
    ("string", CODE_STRING_KAGE),
    ("punctuation.definition.string", CODE_STRING_KAGE),
    ("constant.character.escape", CODE_STRING_KAGE),
    ("constant.numeric", CODE_NUMBER_KAGE),
    ("storage.type.numeric", CODE_NUMBER_KAGE),
    ("keyword", CODE_KEYWORD_KAGE),
    ("constant.language", CODE_KEYWORD_KAGE),
    ("storage.modifier", CODE_KEYWORD_KAGE),
    ("storage.type.function", CODE_KEYWORD_KAGE),
    ("storage.type.class", CODE_KEYWORD_KAGE),
    ("storage.type.struct", CODE_KEYWORD_KAGE),
    ("storage.type.enum", CODE_KEYWORD_KAGE),
    ("storage.type.trait", CODE_KEYWORD_KAGE),
    ("entity.name.function", CODE_FUNCTION_KAGE),
    ("support.function", CODE_FUNCTION_KAGE),
    ("entity.name.type", CODE_TYPE_KAGE),
    ("entity.name.class", CODE_TYPE_KAGE),
    ("entity.name.tag", CODE_TYPE_KAGE),
    ("support.type", CODE_TYPE_KAGE),
    ("support.class", CODE_TYPE_KAGE),
    ("variable.parameter", CODE_PARAMETER_KAGE),
];

/// The colors of one kage theme, by token name. [`Palette::sheet`] turns them
/// into the stylesheet the app draws with.
#[derive(Clone, Debug, PartialEq)]
pub struct Palette {
    dark: bool,
    colors: BTreeMap<&'static str, Color>,
}

impl Palette {
    /// The color of `token`, or `None` for a token kage leaves to smudge.
    #[must_use]
    pub fn color(&self, token: ColorToken) -> Option<Color> {
        self.colors.get(token.0).copied()
    }

    /// The light or dark defaults under the tokens kage does not set.
    #[must_use]
    pub fn scheme(&self) -> ColorScheme {
        if self.dark {
            ColorScheme::Dark
        } else {
            ColorScheme::Light
        }
    }

    /// The stylesheet that sets every token of the palette and the body face.
    #[must_use]
    pub fn sheet(&self) -> Stylesheet {
        let mut css = String::from(":root { font-family: sans-serif;");
        for (name, Color { r, g, b, a }) in &self.colors {
            let _ = write!(css, " --{name}: #{r:02x}{g:02x}{b:02x}{a:02x};");
        }
        css.push_str(" }");
        css.push_str(FOCUS_CSS);
        Stylesheet::parse("kage.css", &css)
    }

    /// Draws `app` in this palette, over any palette installed before.
    pub fn install(&self, app: &mut App) {
        app.set_color_scheme(Some(self.scheme()));
        app.add_stylesheet(self.sheet());
    }
}

/// Draws a ring around what the keyboard moved the focus to, the lower
/// shadow as its line and the upper one as its gap. A text field shows its
/// caret and its border instead.
const FOCUS_CSS: &str = "
*:focus-visible {
    box-shadow: 0 0 0 4px var(--focus-ring), 0 0 0 2px var(--kage_bg);
}
text-input:focus-visible, text-area:focus-visible { box-shadow: none; }
.focus-inside:focus-visible {
    box-shadow: 0 0 0 0 var(--focus-ring), 0 0 0 -2px var(--kage_bg);
}
";

/// The class of a view that draws its focus ring inside its own edge,
/// because the list around it clips what reaches over it.
pub(super) const FOCUS_INSIDE: &str = "focus-inside";

/// Inserts one color by name in `theme`.
fn insert(theme: &mut Palette, name: &'static str, color: Color) {
    theme.colors.insert(name, color);
}

/// Inserts one token's color in `theme`.
fn insert_token(theme: &mut Palette, token: ColorToken, color: Color) {
    insert(theme, token.0, color);
}

/// Builds the smudge theme for a dark or a light desktop.
///
/// The built-in tokens keep their smudge roles; the kage values are inserted
/// under their own names and under the shared roles a kage view reads. The
/// syntax tokens are named, not literal, so a theme switch changes the code
/// colors with no relayout.
#[must_use]
pub fn theme_for(dark: bool) -> Palette {
    theme_for_name(if dark { "kage-shadow" } else { "kage-dawn" })
}

/// Builds the smudge theme for the bundled theme `name`, and for the kage
/// shadow theme when no bundled theme has that name.
#[must_use]
pub fn theme_for_name(name: &str) -> Palette {
    theme_named(name, true, &[])
}

/// Whether the bundled theme `name` is dark, or `None` for a name the
/// bundled list does not know.
#[must_use]
pub fn mode_of(name: &str) -> Option<bool> {
    match name {
        "kage-shadow" | "kimi-dark" => Some(true),
        "kage-dawn" | "kimi-light" => Some(false),
        _ => None,
    }
}

/// Builds the smudge theme for `name`, which the bundled list or one of
/// the `user` themes knows.
///
/// A user theme is its base with its own colors over it, and a color that
/// does not parse keeps the one of the base. `dark` settles the base of a
/// user theme that names none, and the kage theme that is drawn for a name
/// nobody knows.
#[must_use]
pub fn theme_named(name: &str, dark: bool, user: &[UserTheme]) -> Palette {
    let own = user.iter().find(|theme| theme.name == name);
    let base = own.map_or(Some(name), |theme| theme.base.as_deref());
    let fallback = if dark { "kage-shadow" } else { "kage-dawn" };
    let base = base
        .filter(|base| mode_of(base).is_some())
        .unwrap_or(fallback);
    let none = BTreeMap::new();
    theme_over(base, own.map_or(&none, |theme| &theme.gui))
}

/// The color `text` writes as `#rrggbb` or `#rrggbbaa`.
fn parse_color(text: &str) -> Option<Color> {
    match hex::decode(text.strip_prefix('#')?).ok()?[..] {
        [r, g, b] => Some(Color::rgb(r, g, b)),
        [r, g, b, a] => Some(Color::rgba(r, g, b, a)),
        _ => None,
    }
}

/// Builds the smudge theme for the bundled theme `base` with the roles
/// `own` names in its place.
///
/// Every kage role is inserted as `kage_<role>` alongside the generic
/// smudge tokens, which take the kage color for the job they do: `surface`
/// is a panel, `text` is ink, `border` is a line. A view that wants an exact
/// egui color asks for its role, and a widget that only knows the generic
/// tokens still draws in the kage palette.
fn theme_over(base: &str, own: &BTreeMap<String, String>) -> Palette {
    let roles: BTreeMap<&'static str, Color> = super::kage_palette::roles(base)
        .iter()
        .map(|(token, [r, g, b, a])| {
            let role = token.strip_prefix("kage_").unwrap_or(token);
            let color = own.get(role).and_then(|text| parse_color(text));
            (*token, color.unwrap_or(Color::rgba(*r, *g, *b, *a)))
        })
        .collect();
    let role = |name: &str| {
        let token = format!("kage_{name}");
        roles.get(token.as_str()).copied().unwrap_or(Color::BLACK)
    };
    let soft = |name: &str, alpha: u8| {
        let Color { r, g, b, .. } = role(name);
        Color::rgba(r, g, b, alpha)
    };
    let mut theme = Palette {
        dark: mode_of(base).unwrap_or(true),
        colors: roles.clone(),
    };
    let set =
        |theme: &mut Palette, token: ColorToken, color: Color| insert_token(theme, token, color);
    set(&mut theme, ColorToken::WINDOW, role("surface"));
    set(&mut theme, ColorToken::SURFACE, role("surface"));
    set(&mut theme, ColorToken::SURFACE_HOVER, role("selected"));
    set(
        &mut theme,
        ColorToken::SURFACE_PRESSED,
        role("selected_hover"),
    );
    set(&mut theme, ColorToken::SURFACE_SELECTED, role("selected"));
    set(&mut theme, ColorToken::TEXT, role("ink"));
    set(&mut theme, ColorToken::TEXT_MUTED, role("muted"));
    set(&mut theme, ColorToken::ACCENT, role("accent"));
    set(&mut theme, ColorToken::ACCENT_HOVER, role("accent_hover"));
    set(&mut theme, ColorToken::ACCENT_PRESSED, role("accent_hover"));
    set(&mut theme, ColorToken::ACCENT_TEXT, role("bg"));
    set(&mut theme, ColorToken::BORDER, role("line"));
    set(&mut theme, ColorToken::LINK, role("info"));
    set(&mut theme, ColorToken::FOCUS_RING, role("accent"));
    set(&mut theme, ColorToken::BACKDROP, Color::rgba(0, 0, 0, 115));
    set(&mut theme, ColorToken::ERROR, role("danger"));
    set(&mut theme, ColorToken::SUCCESS, role("ok"));
    set(&mut theme, ColorToken::INFO, role("info"));
    set(&mut theme, ColorToken::WARNING, role("warn"));
    set(&mut theme, ColorToken::SUCCESS_SURFACE, role("ok_soft"));
    set(&mut theme, ColorToken::INFO_SURFACE, soft("info", 0x1C));
    set(&mut theme, ColorToken::WARNING_SURFACE, role("warn_soft"));
    set(&mut theme, ColorToken::ERROR_SURFACE, role("danger_soft"));
    insert(&mut theme, SURFACE_KAGE, role("surface"));
    insert(&mut theme, TEXT_KAGE_MUTED, role("muted"));
    insert(&mut theme, WARNING_KAGE, role("warn"));
    insert_token(&mut theme, DIFF_ADDED_KAGE, role("diff_add_bg"));
    insert_token(&mut theme, DIFF_REMOVED_KAGE, role("diff_del_bg"));
    insert_token(&mut theme, DIFF_ADD_WORD_KAGE, soft("diff_add", 0x4D));
    insert_token(&mut theme, DIFF_DEL_WORD_KAGE, soft("diff_del", 0x4D));

    // Syntax colors by palette role: a comment recedes, a string is the
    // success green, a keyword the danger pink, a function the info blue,
    // a type the done violet and a parameter the warning amber.
    let code = [
        role("faint"),
        role("ok"),
        role("done"),
        role("danger"),
        role("info"),
        role("done"),
        role("warn"),
    ];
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
    let style = |token: ColorToken| CodeStyle {
        color: Some(token.into()),
        ..CodeStyle::default()
    };
    CODE_RULES
        .iter()
        .try_fold(CodeTheme::bundled(), |theme, (selector, token)| {
            theme.rule(selector, style(*token))
        })
}
