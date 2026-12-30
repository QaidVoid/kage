//! Pure checks for the command palette: row order, query filtering,
//! highlight stepping, shortcut mapping, session labels and the footer.
//! None of these need a window or a reactive runtime.

use kage_desktop::store::Store;
use kage_desktop::ui::bridge::{
    AppState, PaletteAction, command_for_shortcut, palette_commands, shortcut_for_event,
};
use kage_desktop::ui::composer::{CommandOrigin, SlashCommand};
use kage_desktop::ui::palette::palette;
use kage_desktop::ui::palette::{
    COMMANDS_TITLE, FOOTER_HINTS, PaletteRow, RECENT_TITLE, SEARCH_PLACEHOLDER, SESSIONS_TITLE,
    footer_text, highlighted, palette_rows, section_title, step_highlight,
};
use kage_desktop::ui::theme::theme_for;
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::input::{Key, KeyEvent, Modifiers};
use smudge::prelude::{Color, IntoElement, Set, Size, TextSystem};

fn key_event(key: Key, control: bool) -> KeyEvent {
    KeyEvent {
        key,
        pressed: true,
        repeat: false,
        modifiers: Modifiers {
            control,
            ..Modifiers::default()
        },
        text: None,
    }
}

#[test]
fn the_command_list_keeps_the_reference_order() {
    let rows = palette_commands(true, false, false);
    let labels: Vec<&str> = rows.iter().map(|row| row.label).collect();
    assert_eq!(
        labels,
        [
            "New session",
            "Turn swarm mode on",
            "Turn plan mode on",
            "Set goal",
            "Toggle workbench",
            "Toggle sidebar",
            "Show agents",
            "Review changes",
            "Settings",
            "Change theme",
        ]
    );
    assert_eq!(rows[0].keys, Some("Ctrl+N"));
    assert_eq!(rows[4].keys, Some("Ctrl+B"));
    assert_eq!(rows[5].keys, Some("Ctrl+\\"));
    assert_eq!(rows[8].keys, Some("Ctrl+,"));
    assert_eq!(rows[9].keys, None);
}

#[test]
fn session_commands_disappear_without_a_session() {
    let rows = palette_commands(false, false, false);
    let labels: Vec<&str> = rows.iter().map(|row| row.label).collect();
    assert_eq!(
        labels,
        [
            "New session",
            "Toggle workbench",
            "Toggle sidebar",
            "Settings",
            "Change theme",
        ]
    );
    let rows = palette_commands(true, true, true);
    let labels: Vec<&str> = rows.iter().map(|row| row.label).collect();
    assert!(labels.contains(&"Turn swarm mode off"));
    assert!(labels.contains(&"Turn plan mode off"));
}

#[test]
fn a_query_narrows_commands_and_sessions_case_insensitively() {
    let commands = palette_commands(true, false, false);
    let sessions = vec![
        ("s1".to_owned(), "Fix the null dereference".to_owned(), true),
        ("s2".to_owned(), "Design review".to_owned(), false),
    ];
    let all = palette_rows(&commands, &[], &sessions, "");
    assert_eq!(all.len(), 12);
    assert_eq!(all[10].label(), "Fix the null dereference");
    assert_eq!(all[11].label(), "Design review");

    let found = palette_rows(&commands, &[], &sessions, "SWARM");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].label(), "Turn swarm mode on");

    let by_id = palette_rows(&commands, &[], &sessions, "s2");
    assert_eq!(by_id.len(), 1);
    assert_eq!(
        by_id[0],
        PaletteRow::Session {
            id: "s2".to_owned(),
            label: "Design review".to_owned(),
            open: false,
        }
    );
    assert!(palette_rows(&commands, &[], &sessions, "nothing").is_empty());
}

#[test]
fn section_titles_follow_the_first_session_row() {
    assert_eq!(section_title(0, Some(10), ""), Some(COMMANDS_TITLE));
    assert_eq!(section_title(9, Some(10), ""), None);
    assert_eq!(section_title(10, Some(10), ""), Some(RECENT_TITLE));
    assert_eq!(section_title(10, Some(10), "fix"), Some(SESSIONS_TITLE));
}

#[test]
fn highlight_steps_wrap_in_both_directions() {
    assert_eq!(step_highlight(0, 4, -1), 3);
    assert_eq!(step_highlight(3, 4, 1), 0);
    assert_eq!(step_highlight(1, 4, 1), 2);
    assert_eq!(step_highlight(1, 4, -1), 0);
    assert_eq!(step_highlight(0, 0, 1), 0);
    assert_eq!(highlighted(2, 4), Some(2));
    assert_eq!(highlighted(9, 4), Some(3));
    assert_eq!(highlighted(0, 0), None);
}

#[test]
fn ctrl_k_ctrl_b_and_ctrl_backslash_map_to_their_commands() {
    assert_eq!(
        shortcut_for_event(
            &key_event(Key::Character("k".to_owned()), true),
            false,
            false
        ),
        Some("palette")
    );
    assert_eq!(
        shortcut_for_event(
            &key_event(Key::Character("b".to_owned()), true),
            false,
            false
        ),
        Some("workbench")
    );
    assert_eq!(
        shortcut_for_event(
            &key_event(Key::Character("\\".to_owned()), true),
            false,
            false
        ),
        Some("sidebar")
    );
}

#[test]
fn existing_shortcuts_keep_their_mapping() {
    assert_eq!(
        shortcut_for_event(
            &key_event(Key::Character("n".to_owned()), true),
            false,
            false
        ),
        Some("new")
    );
    assert_eq!(
        shortcut_for_event(
            &key_event(Key::Character("f".to_owned()), true),
            false,
            false
        ),
        Some("find")
    );
    assert_eq!(
        shortcut_for_event(
            &key_event(Key::Character(",".to_owned()), true),
            false,
            false
        ),
        Some("settings")
    );
    assert_eq!(
        shortcut_for_event(
            &key_event(Key::Character("k".to_owned()), true),
            false,
            false
        ),
        command_for_shortcut("Ctrl+K", false)
    );
    assert_eq!(
        shortcut_for_event(
            &key_event(Key::Character("\\".to_owned()), true),
            false,
            false
        ),
        command_for_shortcut("Ctrl+\\", false)
    );
    assert_eq!(
        shortcut_for_event(&key_event(Key::Escape, false), false, true),
        Some("close")
    );
    assert_eq!(
        shortcut_for_event(
            &key_event(Key::Character("k".to_owned()), false),
            false,
            false
        ),
        None
    );
}

#[test]
fn session_rows_follow_the_display_title() {
    let sessions: Vec<(String, String, bool)> = vec![
        ("s1".to_owned(), "Fix the null dereference".to_owned(), true),
        ("s2".to_owned(), "untitled session".to_owned(), false),
    ];
    let rows = palette_rows(&palette_commands(false, false, false), &[], &sessions, "");
    assert_eq!(rows[5].label(), "Fix the null dereference");
    assert_eq!(rows[6].label(), "untitled session");
    assert_eq!(rows[6].keys(), None);
    assert_eq!(rows[0].icon(), "square-pen");
}

#[test]
fn the_footer_and_search_hint_name_every_key() {
    assert_eq!(SEARCH_PLACEHOLDER, "Run a command or switch session");
    assert_eq!(footer_text(), "\u{2191}\u{2193} move  Enter run  Esc close");
    assert_eq!(
        FOOTER_HINTS,
        [
            ("\u{2191}\u{2193}", "move"),
            ("Enter", "run"),
            ("Esc", "close")
        ]
    );
}

#[test]
fn every_reference_action_has_a_row() {
    let rows = palette_commands(true, false, false);
    let actions: Vec<PaletteAction> = rows.iter().map(|row| row.action).collect();
    assert_eq!(
        actions,
        [
            PaletteAction::NewSession,
            PaletteAction::Swarm,
            PaletteAction::Plan,
            PaletteAction::Goal,
            PaletteAction::Workbench,
            PaletteAction::Sidebar,
            PaletteAction::Agents,
            PaletteAction::Changes,
            PaletteAction::Settings,
            PaletteAction::Theme,
        ]
    );
}

#[test]
fn the_palette_mounts_and_narrows_a_query_in_a_headless_frame() {
    TextSystem::bundled_only().install();
    let state = std::rc::Rc::new(AppState::new(Store::empty()));
    state.palette_open.set(true);
    state.palette_query.set("settings".to_owned());
    let build_state = std::rc::Rc::clone(&state);
    let mut app = App::new(
        AppConfig {
            viewport: Size::new(800.0, 600.0),
            scale: 1.0,
            clear_color: Color::rgb(15, 14, 19),
            repaint: RepaintMode::Damage,
        },
        move || palette(&build_state).into_any(),
    );
    app.set_theme(theme_for(true));
    for _ in 0..3 {
        app.frame();
    }
}

#[test]
fn agent_commands_join_before_sessions_and_rows_carry_their_kind() {
    let commands = palette_commands(false, false, false);
    let agents = vec![SlashCommand {
        name: "compact".to_owned(),
        detail: "Compact the context".to_owned(),
        origin: CommandOrigin::Agent,
    }];
    let sessions = vec![
        ("s1".to_owned(), "Fix the null dereference".to_owned(), true),
        ("s9".to_owned(), "Old recording".to_owned(), false),
    ];
    let rows = palette_rows(&commands, &agents, &sessions, "");
    assert_eq!(rows[5].label(), "/compact");
    assert_eq!(rows[5].detail(), "Compact the context");
    assert_eq!(rows[5].badge(), Some("command"));
    assert_eq!(rows[6].badge(), Some("session"));
    assert_eq!(rows[7].badge(), Some("recorded"));
    assert_eq!(rows[7].detail(), "s9");
}
