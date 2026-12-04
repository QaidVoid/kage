//! Headless checks for the overlay and navigation layer: find matching and
//! counting, the vim state machine and modeline, the toast stack and the gate
//! banner. None of these need a window or a reactive owner.

use kage_desktop::gate::{Capability, Report};
use kage_desktop::smudge_app::find;
use kage_desktop::smudge_app::overlays::{
    GateBanner, NoticeTone, TOAST_MAX, TOAST_TTL, ToastStack, expired, gate_banner_text,
};
use kage_desktop::smudge_app::vim::{self, Command, Mode, Modeline, Outcome, Vim};
use smudge::core::input::{Key, KeyEvent, Modifiers};
use std::time::Duration;
use web_time::Instant;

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

#[test]
fn the_toast_stack_caps_at_five_and_drops_the_oldest() {
    let mut stack = ToastStack::new();
    let now = Instant::now();
    for index in 0..6 {
        stack.push(NoticeTone::Info, format!("t{index}"), now);
    }
    assert_eq!(stack.len(), TOAST_MAX);
    assert_eq!(stack.texts(), vec!["t1", "t2", "t3", "t4", "t5"]);
}

#[test]
fn a_toast_expires_at_its_ttl() {
    let now = Instant::now();
    assert!(!expired(now, now + TOAST_TTL - Duration::from_millis(1)));
    assert!(expired(now, now + TOAST_TTL));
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
