//! Pure checks for the brand marks, icon asset mapping and the chrome's
//! formatting helpers. None of these need a window or a reactive runtime;
//! the byte checks use the very files the app embeds.

use std::time::Duration;

use kage_client::ToolCallItem;
use kage_client::wire::{ToolCallStatus, ToolKind};
use kage_desktop::ui::brand::{MARK_SHADOW_BYTES, icon_bytes, icon_path};
use kage_desktop::ui::composer::{COMPOSER_BORDER_FOCUS, COMPOSER_BORDER_IDLE, COMPOSER_MAX_WIDTH};
use kage_desktop::ui::kage_palette;
use kage_desktop::ui::sidebar::{NEW_KEYCAP, SEARCH_KEYCAP};
use kage_desktop::ui::topbar::{CRUMB_SEPARATOR, TOPBAR_HEIGHT, breadcrumb};
use kage_desktop::ui::transcript::{thinking_label, tool_card_title, tool_icon_name};

/// The tool call the title and icon helpers read.
fn call(title: &str) -> ToolCallItem {
    ToolCallItem {
        tool_call_id: "call-1".to_owned(),
        title: title.to_owned(),
        name: None,
        locations: None,
        kind: ToolKind::Other,
        status: ToolCallStatus::Completed,
        input: None,
        swarm: None,
        content: Vec::new(),
        raw_output: None,
        took_ms: None,
    }
}

#[test]
fn icon_paths_name_the_lucide_files() {
    assert_eq!(icon_path("pencil"), "../../assets/icons/pencil.svg");
    assert_eq!(icon_path("search"), "../../assets/icons/search.svg");
    assert_eq!(icon_path("folder"), "../../assets/icons/folder.svg");
    assert_eq!(icon_path("list"), "../../assets/icons/list.svg");
    assert_eq!(icon_path("settings"), "../../assets/icons/settings.svg");
    assert_eq!(icon_path("gear"), "../../assets/icons/settings.svg");
    assert_eq!(icon_path("plus"), "../../assets/icons/plus.svg");
    assert_eq!(
        icon_path("chevron-down"),
        "../../assets/icons/chevron-down.svg"
    );
    assert_eq!(icon_path("arrow-up"), "../../assets/icons/arrow-up.svg");
    assert_eq!(icon_path("circle"), "../../assets/icons/circle.svg");
    assert_eq!(icon_path("unknown"), "../../assets/icons/circle.svg");
}

#[test]
fn icon_bytes_are_non_empty_white_stroked_svgs() {
    for name in [
        "pencil",
        "search",
        "folder",
        "list",
        "settings",
        "plus",
        "chevron-down",
        "arrow-up",
        "circle",
        "ellipsis",
        "panel-left",
        "panel-right",
        "file-text",
        "lightbulb",
        "shield-check",
        "square-pen",
        "list-todo",
        "square-terminal",
        "waypoints",
    ] {
        let bytes = icon_bytes(name);
        assert!(!bytes.is_empty(), "{name} has no bytes");
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("<svg"), "{name} is not an SVG");
        assert!(
            !text.contains("currentColor"),
            "{name} kept currentColor and would render black"
        );
        assert!(text.contains("#FFFFFF"), "{name} has no white tint base");
    }
}

#[test]
fn brand_bytes_are_non_empty_svg() {
    assert!(!MARK_SHADOW_BYTES.is_empty());
    let text = String::from_utf8_lossy(MARK_SHADOW_BYTES);
    assert!(text.contains("<svg"));
    assert!(text.contains("kage"), "the mark carries its own label");
    // The very file the app embeds is the one in the assets tree.
    let asset = include_bytes!("../assets/brand/kage-mark-shadow.svg");
    assert_eq!(MARK_SHADOW_BYTES, asset);
}

#[test]
fn tool_row_titles_name_verbs_and_targets() {
    let read = call("read");
    assert_eq!(tool_card_title(&read), "Read");
    let todo = call("todo_list");
    assert_eq!(tool_card_title(&todo), "Updated todos");
    assert_eq!(tool_icon_name("read"), "file-text");
    assert_eq!(tool_icon_name("edit"), "square-pen");
    assert_eq!(tool_icon_name("todo_list"), "list-todo");
    assert_eq!(tool_icon_name("ls"), "folder");
    assert_eq!(tool_icon_name("other"), "circle");
    assert_eq!(
        thinking_label(Some(Duration::from_secs(1))),
        "Thought for 1s"
    );
}

#[test]
fn keycaps_name_the_two_shortcuts() {
    assert_eq!(NEW_KEYCAP, "Ctrl+N");
    assert_eq!(SEARCH_KEYCAP, "Ctrl+K");
}

#[test]
fn composer_max_width_matches_the_reference() {
    assert_eq!(COMPOSER_MAX_WIDTH, 768.0);
    // The egui crop's column sits in this band; the exact value above is
    // the one it settled on.
    const _: () = assert!(COMPOSER_MAX_WIDTH >= 760.0 && COMPOSER_MAX_WIDTH <= 780.0);
}

#[test]
fn the_composer_border_names_two_theme_roles_by_state() {
    // The idle line is the muted composer line; the focused one is the
    // accent-tinted focus line. Both are theme tokens, so a theme switch
    // recolors them, and they never share a role.
    assert_eq!(COMPOSER_BORDER_IDLE.0, "kage_composer_line");
    assert_eq!(COMPOSER_BORDER_FOCUS.0, "kage_composer_focus_line");
    assert_ne!(COMPOSER_BORDER_IDLE.0, COMPOSER_BORDER_FOCUS.0);
    for theme in ["kage-shadow", "kage-dawn", "kimi-dark", "kimi-light"] {
        let idle = kage_palette::color(theme, "composer_line").expect("the idle role exists");
        let focus =
            kage_palette::color(theme, "composer_focus_line").expect("the focus role exists");
        assert_ne!(
            idle, focus,
            "{theme} gives the two border states different colors"
        );
    }
}

#[test]
fn breadcrumb_formats_the_topbar_crumb() {
    assert_eq!(
        breadcrumb("tmp", "Fix the null dereference in main"),
        format!("tmp{CRUMB_SEPARATOR}Fix the null dereference in main")
    );
    assert_eq!(
        breadcrumb("tmp", "Fix the null dereference in main"),
        "tmp / Fix the null dereference in main"
    );
    assert_eq!(breadcrumb("", "Only title"), "Only title");
    assert_eq!(TOPBAR_HEIGHT, 48.0);
}

#[test]
fn the_window_gets_the_kage_icon_once_it_decodes() {
    use smudge::core::app::{App, AppConfig, RepaintMode};
    use smudge::prelude::{Color, IntoElement, Size, panel};

    let mut app = App::new(
        AppConfig {
            viewport: Size::new(200.0, 100.0),
            scale: 1.0,
            clear_color: Color::WHITE,
            repaint: RepaintMode::Damage,
        },
        || {
            kage_desktop::ui::brand::install_window_icon();
            panel().into_any()
        },
    );
    let mut icon = None;
    for _ in 0..400 {
        app.frame();
        if let Some(taken) = app.take_window_icon() {
            icon = taken;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let icon = icon.expect("the window icon is set once the image decodes");
    assert_eq!((icon.width(), icon.height()), (256, 256));
}
