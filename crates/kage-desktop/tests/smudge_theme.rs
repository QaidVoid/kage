//! Headless checks for kage's smudge theme and fonts.
//!
//! The text system is installed as bundled-only before any tree is built, so
//! the tests do not depend on the fonts on the machine running them.

use kage_desktop::smudge_app::fonts::{KageFonts, register_kage_fonts};
use kage_desktop::smudge_app::theme::{CODE_TOKENS, code_theme, theme_for};
use smudge::prelude::{ColorToken, Owner, TextLayout, TextStyle, TextSystem};
use smudge::text::{FontFamily, FontWeight, GenericFamily};

/// Installs a bundled-only system and makes a fresh owner current, as a
/// frame's build does. Returning the owner keeps the context alive.
fn setup() -> Owner {
    TextSystem::bundled_only().install();
    let owner = Owner::new();
    owner.set();
    owner
}

#[test]
fn code_theme_rules_build_without_error() {
    let theme = code_theme();
    assert!(theme.is_ok(), "every kage scope selector parses: {theme:?}");
}

#[test]
fn both_themes_define_every_code_token() {
    for dark in [true, false] {
        let theme = theme_for(dark);
        for token in CODE_TOKENS {
            assert!(
                theme.colors.contains_key(token.0),
                "{:?} must be defined in the {} theme",
                token,
                if dark { "dark" } else { "light" }
            );
            assert!(theme.color(token).a > 0, "{:?} must have a color", token);
        }
        for built_in in [
            ColorToken::CODE_KEYWORD,
            ColorToken::CODE_STRING,
            ColorToken::CODE_COMMENT,
            ColorToken::CODE_FUNCTION,
            ColorToken::CODE_TYPE,
            ColorToken::CODE_NUMBER,
        ] {
            assert!(
                theme.color(built_in).a > 0,
                "the built-in code token {built_in:?} keeps its value"
            );
        }
    }
}

#[test]
fn dark_and_light_code_tokens_differ() {
    let light = theme_for(false);
    let dark = theme_for(true);
    for token in CODE_TOKENS {
        assert_ne!(
            light.color(token),
            dark.color(token),
            "{token:?} follows the desktop scheme"
        );
    }
}

#[test]
fn fonts_register_and_report_their_family_names() {
    let _owner = setup();
    let fonts = register_kage_fonts();
    assert!(fonts.is_ok(), "all 15 embedded faces register: {fonts:?}");
    let KageFonts {
        body,
        display,
        mono,
    } = fonts.expect("the font files are readable");
    assert!(
        body.as_deref()
            .is_some_and(|name| name.contains("Schibsted")),
        "{body:?}"
    );
    assert!(
        display
            .as_deref()
            .is_some_and(|name| name.contains("Schibsted")),
        "{display:?}"
    );
    assert!(
        mono.as_deref()
            .is_some_and(|name| name.contains("JetBrains")),
        "{mono:?}"
    );
}

#[test]
fn sans_serif_text_uses_the_body_family_and_its_weights() {
    let _owner = setup();
    register_kage_fonts().expect("the font files are readable");
    let width = |family: FontFamily<'static>, weight: FontWeight| {
        TextLayout::new(
            "New session Hag 123",
            &TextStyle {
                family,
                size: 13.0,
                weight,
                ..TextStyle::default()
            },
            None,
        )
        .size()
        .width
    };
    let body = || FontFamily::named("Schibsted Grotesk");
    for generic in [GenericFamily::SansSerif, GenericFamily::SystemUi] {
        let generic = FontFamily::from(generic);
        assert_eq!(
            width(generic.clone(), FontWeight::NORMAL),
            width(body(), FontWeight::NORMAL)
        );
        assert_eq!(
            width(generic.clone(), FontWeight::SEMI_BOLD),
            width(body(), FontWeight::SEMI_BOLD)
        );
        assert_ne!(
            width(generic, FontWeight::NORMAL),
            width(FontFamily::named("Inter"), FontWeight::NORMAL)
        );
    }
    assert_ne!(
        width(body(), FontWeight::NORMAL),
        width(body(), FontWeight::SEMI_BOLD)
    );
}
