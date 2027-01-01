//! Headless checks for kage's smudge theme and fonts.
//!
//! The text system is installed as bundled-only before any tree is built, so
//! the tests do not depend on the fonts on the machine running them.

use kage_desktop::ui::fonts::{KageFonts, register_kage_fonts};
use kage_desktop::ui::kage_palette::{KAGE_ACCENT, KAGE_ACCENT_SOFT, KAGE_BG, KAGE_INK};
use kage_desktop::ui::theme::{CODE_TOKENS, code_theme, theme_for, theme_for_name, theme_named};
use smudge::prelude::{Color, ColorToken, Owner, TextLayout, TextStyle, TextSystem};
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
                theme.color(token).is_some(),
                "{:?} must be defined in the {} theme",
                token,
                if dark { "dark" } else { "light" }
            );
            assert!(
                theme.color(token).is_some_and(|color| color.a > 0),
                "{:?} must have a color",
                token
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
fn a_user_theme_draws_its_colors_over_its_base() {
    let themes: Vec<kage_client::wire::UserTheme> = serde_json::from_value(serde_json::json!([
        {"name": "mine", "base": "kimi-light", "gui": {
            "accent": "#fe8019",
            "accent_soft": "#fe80191f",
            "ink": "orange",
            "no_such_token": "#ffffff"
        }},
        {"name": "open", "gui": {"accent": "#010203"}}
    ]))
    .expect("themes as the engine sends them");
    let base = theme_for_name("kimi-light");

    let mine = theme_named("mine", true, &themes);
    let orange = Some(Color::rgb(0xfe, 0x80, 0x19));
    assert_eq!(mine.color(KAGE_ACCENT), orange);
    assert_eq!(mine.color(ColorToken::ACCENT), orange);
    assert_eq!(
        mine.color(KAGE_ACCENT_SOFT),
        Some(Color::rgba(0xfe, 0x80, 0x19, 0x1f))
    );
    assert_eq!(mine.color(KAGE_INK), base.color(KAGE_INK), "not a color");
    assert_eq!(mine.scheme(), base.scheme(), "light as its base");

    for dark in [true, false] {
        let open = theme_named("open", dark, &themes);
        assert_eq!(open.color(KAGE_ACCENT), Some(Color::rgb(1, 2, 3)));
        assert_eq!(open.color(KAGE_BG), theme_for(dark).color(KAGE_BG));
        assert_eq!(theme_named("gone", dark, &themes), theme_for(dark));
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
