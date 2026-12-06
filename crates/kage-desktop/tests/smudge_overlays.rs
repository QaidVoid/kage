//! Headless checks for the overlay and navigation layer: find matching and
//! counting, the vim state machine and modeline, the toast host mapping and
//! the gate banner. The toast host tests build a headless app, but none of
//! them need a window.

use kage_desktop::gate::{Capability, Report};
use kage_desktop::smudge_app::find;
use kage_desktop::smudge_app::overlays::{
    GateBanner, NoticeTone, TOAST_LIMIT, TOAST_PLACEMENT, gate_banner_text,
};
use kage_desktop::smudge_app::vim::{self, Command, Mode, Modeline, Outcome, Vim};
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::geometry::{Color, Rect, Size};
use smudge::core::input::{Key, KeyEvent, Modifiers};
use smudge::prelude::TextSystem;
use smudge::widgets::{Toast, ToastKind, Toasts, column, toast_host_at};

/// One key press with no modifiers.
fn press(key: Key) -> KeyEvent {
    KeyEvent {
        key,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::default(),
        text: None,
    }
}

/// One character press.
fn typed(text: &str) -> KeyEvent {
    press(Key::Character(text.to_owned()))
}

/// One control chord.
fn control(text: &str) -> KeyEvent {
    KeyEvent {
        key: Key::Character(text.to_owned()),
        pressed: true,
        repeat: false,
        modifiers: Modifiers {
            control: true,
            ..Modifiers::default()
        },
        text: None,
    }
}

#[test]
fn an_empty_query_matches_nothing() {
    let lines = vec!["error one".to_owned(), "error two".to_owned()];
    assert!(find::find_matches(&lines, "").is_empty());
    assert!(find::find_matches(&lines, "   ").is_empty());
}

#[test]
fn find_matches_case_insensitively_and_counts_from_one() {
    let lines = vec![
        "Error: the build failed".to_owned(),
        "no problem here".to_owned(),
        "an ERROR again".to_owned(),
    ];
    let matches = find::find_matches(&lines, "error");
    assert_eq!(matches, vec![0, 2]);
    assert_eq!(find::counter_text(0, matches.len()), "1 / 2");
    assert_eq!(find::counter_text(1, matches.len()), "2 / 2");
    assert_eq!(find::counter_text(0, 0), "0 / 0");
}

#[test]
fn stepping_wraps_and_stays_at_zero_without_matches() {
    assert_eq!(find::step_match(1, 2, false), 0);
    assert_eq!(find::step_match(0, 2, true), 1);
    assert_eq!(find::step_match(0, 0, false), 0);
    assert_eq!(find::step_match(0, 0, true), 0);
}

#[test]
fn j_and_k_move_and_clamp_at_the_ends() {
    let mut vim = Vim::new();
    assert_eq!(vim.handle(&typed("j"), 3), Some(Outcome::Cursor(Some(0))));
    assert_eq!(vim.cursor(), Some(0));
    vim.handle(&typed("j"), 3);
    vim.handle(&typed("j"), 3);
    assert_eq!(vim.cursor(), Some(2));
    vim.handle(&typed("j"), 3);
    assert_eq!(vim.cursor(), Some(2));
    vim.handle(&typed("k"), 3);
    assert_eq!(vim.cursor(), Some(1));
}

#[test]
fn gg_and_shift_g_reach_the_top_and_bottom() {
    let mut vim = Vim::new();
    vim.set_cursor(Some(4));
    assert_eq!(vim.handle(&typed("G"), 10), Some(Outcome::Cursor(Some(9))));
    assert_eq!(vim.handle(&typed("g"), 10), Some(Outcome::Consumed));
    assert_eq!(vim.handle(&typed("g"), 10), Some(Outcome::Cursor(Some(0))));
}

#[test]
fn half_page_moves_by_the_page_size() {
    let mut vim = Vim::new();
    vim.set_cursor(Some(10));
    assert_eq!(
        vim.handle(&control("d"), 20),
        Some(Outcome::Cursor(Some(10 + vim::PAGE)))
    );
    assert_eq!(
        vim.handle(&control("u"), 20),
        Some(Outcome::Cursor(Some(10)))
    );
}

#[test]
fn normal_mode_consumes_an_unbound_letter_so_it_does_not_reach_the_composer() {
    let mut vim = Vim::new();
    assert_eq!(vim.handle(&typed("x"), 5), Some(Outcome::Consumed));
    assert_eq!(vim.mode(), Mode::Normal);
}

#[test]
fn insert_mode_is_entered_with_i_and_left_with_escape() {
    let mut vim = Vim::new();
    assert_eq!(vim.handle(&typed("i"), 5), Some(Outcome::Insert));
    assert_eq!(vim.mode(), Mode::Insert);
    assert_eq!(
        vim.handle(&press(Key::Escape), 5),
        Some(Outcome::LeaveInsert)
    );
    assert_eq!(vim.mode(), Mode::Normal);
}

#[test]
fn the_command_line_parses_and_runs() {
    let mut vim = Vim::new();
    assert_eq!(vim.handle(&typed(":"), 5), Some(Outcome::CommandLine));
    assert!(vim.command_open());
    vim.handle(&typed("q"), 5);
    assert_eq!(
        vim.handle(&press(Key::Enter), 5),
        Some(Outcome::CommandRun(Command::Quit))
    );

    let mut vim = Vim::new();
    vim.handle(&typed(":"), 5);
    for ch in ["v", "i", "m", " ", "o", "f", "f"] {
        vim.handle(&typed(ch), 5);
    }
    assert_eq!(
        vim.handle(&press(Key::Enter), 5),
        Some(Outcome::CommandRun(Command::Vim(false)))
    );
}

#[test]
fn the_modeline_joins_the_fields_that_are_set() {
    let modeline = Modeline {
        mode: Some(Mode::Normal),
        model: Some("acp:claude".to_owned()),
        swarm: true,
        plan: false,
        todos: Some((1, 4)),
        path: Some("/repo".to_owned()),
        cursor: Some((3, 10)),
        usage: None,
        cost: None,
        link: "kage rpc".to_owned(),
    };
    let text = vim::modeline_text(&modeline);
    assert!(text.contains("-- NORMAL --"));
    assert!(text.contains("3/10"));
    assert!(text.contains("acp:claude"));
    assert!(text.contains("swarm"));
    assert!(text.contains("todos 1/4"));
    assert!(text.contains("/repo"));
    assert!(text.contains("kage rpc"));
    assert_eq!(
        text,
        "-- NORMAL --  3/10  acp:claude  swarm  todos 1/4  /repo  kage rpc"
    );
}

/// A headless app holding `toasts` in the shell's toast corner.
fn toast_app(toasts: Toasts) -> App {
    TextSystem::bundled_only().install();
    let host = toasts.clone();
    App::new(
        AppConfig {
            viewport: Size::new(400.0, 300.0),
            scale: 1.0,
            clear_color: Color::rgb(15, 14, 19),
            repaint: RepaintMode::Damage,
        },
        move || column().child(toast_host_at(&host, TOAST_PLACEMENT)),
    )
}

/// Runs enough frames for the toast host to lay out what it shows.
fn settle(app: &mut App) {
    for _ in 0..4 {
        app.frame();
    }
}

/// The messages of the toasts that show.
fn shown(app: &App) -> Vec<String> {
    app.semantics_nodes()
        .into_iter()
        .filter_map(|node| node.value)
        .filter(|value| value.starts_with("toast "))
        .collect()
}

/// The bounds of the node labeled or valued `text`.
fn bounds_of(app: &App, text: &str) -> Rect {
    app.semantics_nodes()
        .into_iter()
        .find(|node| node.value.as_deref() == Some(text) || node.label.as_deref() == Some(text))
        .unwrap_or_else(|| panic!("{text} shows"))
        .bounds
}

#[test]
fn the_toast_host_shows_five_and_closes_the_oldest() {
    let toasts = Toasts::with_limit(TOAST_LIMIT);
    let mut app = toast_app(toasts.clone());
    for index in 0..7 {
        toasts.show(format!("toast {index}"));
    }
    settle(&mut app);
    let mut messages = shown(&app);
    messages.sort();
    assert_eq!(
        messages,
        ["toast 2", "toast 3", "toast 4", "toast 5", "toast 6"]
    );
}

#[test]
fn each_notice_tone_maps_to_its_toast_kind() {
    assert_eq!(NoticeTone::Success.toast_kind(), ToastKind::Success);
    assert_eq!(NoticeTone::Info.toast_kind(), ToastKind::Info);
    assert_eq!(NoticeTone::Warning.toast_kind(), ToastKind::Warning);
    assert_eq!(NoticeTone::Error.toast_kind(), ToastKind::Error);
}

#[test]
fn a_toast_action_shows_its_label() {
    let toasts = Toasts::with_limit(TOAST_LIMIT);
    let mut app = toast_app(toasts.clone());
    toasts.show_toast(
        Toast::new("toast failed")
            .kind(ToastKind::Error)
            .action("Retry", || {}),
    );
    settle(&mut app);
    assert_eq!(shown(&app), ["toast failed"]);
    let retry = bounds_of(&app, "Retry");
    assert!(retry.width() > 0.0 && retry.height() > 0.0);
}

#[test]
fn the_host_stacks_newest_toasts_at_the_bottom_right() {
    let toasts = Toasts::with_limit(TOAST_LIMIT);
    let mut app = toast_app(toasts.clone());
    toasts.show("toast old");
    toasts.show("toast new");
    settle(&mut app);
    let old = bounds_of(&app, "toast old");
    let new = bounds_of(&app, "toast new");
    assert!(
        new.y0 >= old.y1,
        "the newest below at bottom-right: {new:?} {old:?}"
    );
    assert!(new.x0 > 200.0, "on the right: {new:?}");
    assert!(old.x0 > 200.0, "on the right: {old:?}");
}

#[test]
fn the_gate_banner_shows_dismisses_and_resets() {
    let clean = Report::default();
    let mut banner = GateBanner::new();
    assert!(!banner.shows(&clean));

    let report = Report {
        too_old: Some("0.0.9".to_owned()),
        missing: vec![Capability::Steer],
    };
    assert!(banner.shows(&report));
    let text = gate_banner_text(&report);
    assert_eq!(text[0], "this agent is newer than the shell expects");
    assert!(text.iter().any(|line| line.contains("0.0.9")));
    assert!(text.iter().any(|line| line.contains("steering")));

    banner.dismiss();
    assert!(!banner.shows(&report));
    banner.reset();
    assert!(banner.shows(&report));
}
