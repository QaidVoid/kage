//! Flashes, conversation lines and the notification history.

use super::*;
use kage_core::protocol::{HostEvent, NoticeLevel};
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

#[test]
fn slash_notifications_opens_retained_history_without_submitting() {
    let (mut app, rx, _events) = app_with_events();
    app.push_error("retained command failure");
    type_str(&mut app, "/notifications");
    app.handle_key(code(KeyCode::Enter));

    assert!(app.notifications_overlay.is_some());
    assert!(app.input.text().is_empty());
    assert!(rx_idle(&rx));
    assert!(lock(&app.buffer).blocks().is_empty());
    let rows = rendered(&mut app, 80, 18);
    assert!(
        rows.iter()
            .any(|row| row.contains("retained command failure")),
        "{rows:?}"
    );
}

#[test]
fn notifications_command_preserves_the_draft_and_editor_state() {
    let (mut app, rx, _events) = app_with_events();
    type_str(&mut app, "unfinished prompt");
    app.handle_key(code(KeyCode::Left));
    let cursor = app.input.cursor();
    let mode = app.input.mode();
    let pane = app.input.focused_pane();
    let registry: Vec<&CommandSpec> = BUILTIN_COMMANDS.iter().collect();
    let result = app.run_command_validated("notifications", &registry);
    assert!(matches!(result, CommandResult::Done(None)), "{result:?}");
    assert!(app.notifications_overlay.is_some());
    assert!(app.modal_open());
    app.handle_key(code(KeyCode::Esc));

    assert!(app.notifications_overlay.is_none());
    assert_eq!(app.input.text(), "unfinished prompt");
    assert_eq!(app.input.cursor(), cursor);
    assert_eq!(app.input.mode(), mode);
    assert_eq!(app.input.focused_pane(), pane);
    assert!(rx_idle(&rx));
    assert!(lock(&app.buffer).blocks().is_empty());
}

#[test]
fn notifications_swallow_unrelated_keys_and_paste() {
    let (mut app, rx, _events) = app_with_events();
    type_str(&mut app, "keep this draft");
    let cursor = app.input.cursor();
    app.open_notifications();
    for event in [
        key('x'),
        key('/'),
        code(KeyCode::Enter),
        code(KeyCode::Backspace),
        ctrl('p'),
    ] {
        assert_eq!(app.handle_key(event), None);
        assert!(app.notifications_overlay.is_some());
    }
    app.handle_paste("do not insert this\nsecond line");
    app.handle_paste("/missing/notification-paste.png");

    assert_eq!(app.input.text(), "keep this draft");
    assert_eq!(app.input.cursor(), cursor);
    assert!(!app.ivy_open());
    assert!(app.cmdline.is_none());
    assert!(app.input.attached().is_empty());
    assert!(lock(&app.notifications).history.is_empty());
    assert!(rx_idle(&rx));
}

#[test]
fn notifications_block_mouse_scroll_selection_and_context_menus() {
    let (mut app, _rx, _events) = app_with_events();
    lock(&app.buffer).push_user("transcript remains unchanged");
    let _terminal = render_app(&mut app);
    app.set_scroll(4);
    let pane = app.input.focused_pane();
    app.open_notifications();
    for kind in [
        MouseEventKind::ScrollDown,
        MouseEventKind::ScrollUp,
        MouseEventKind::Down(MouseButton::Right),
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Drag(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        app.handle_mouse_event(MouseEvent {
            kind,
            column: 2,
            row: 1,
            modifiers: KeyModifiers::NONE,
        });
    }

    assert_eq!(lock(&app.buffer).scroll(), Some(4));
    assert!(app.context_menu.is_none());
    assert!(app.screen_selection.is_none());
    assert_eq!(app.input.focused_pane(), pane);
    assert!(app.notifications_overlay.is_some());
}

fn announce(app: &App, level: NoticeLevel, text: &str) {
    lock(&app.notifications).announce(level, "runtime", text);
}

fn row_with(rows: &[String], text: &str) -> Option<usize> {
    rows.iter().position(|row| row.contains(text))
}

fn alerts(rows: &[String]) -> bool {
    rows.last().unwrap().contains(" alert")
}

#[test]
fn a_flash_shows_in_the_input_rule_and_moves_nothing() {
    let (mut app, _rx, _events) = app_with_events();
    for index in 0..40 {
        lock(&app.buffer).push_user(format!("conversation row {index:02}"));
    }
    type_str(&mut app, "draft");
    let plain = rendered(&mut app, 80, 18);
    app.notify("theme: dawn");
    let rows = rendered(&mut app, 80, 18);
    let rule = row_with(&rows, "theme: dawn").expect("the flash is on screen");
    assert!(rows[rule].starts_with('\u{256d}'), "{rows:#?}");
    assert!(rows[rule + 1].contains("draft"), "{rows:#?}");
    for (index, (row, before)) in rows.iter().zip(&plain).enumerate() {
        assert!(index == rule || row == before, "{rows:#?}");
    }
    assert!(!alerts(&rows));
}

#[test]
fn a_flash_the_rule_cannot_show_in_full_becomes_a_line() {
    let (mut app, _rx, _events) = app_with_events();
    let long = format!("nothing was written, because of {}", "file.rs, ".repeat(12));
    for text in [long.as_str(), "first line\nsecond line"] {
        app.notify(text);
        let _ = rendered(&mut app, 60, 18);
        assert_eq!(last_block_text(&app.buffer), text);
        assert!(flash_text(&app).is_empty());
    }
}

#[test]
fn a_background_line_waits_for_the_streaming_reply() {
    let (mut app, _rx, _events) = app_with_events();
    lock(&app.buffer).append_assistant_delta("first half ");
    announce(&app, NoticeLevel::Warning, "server crashed");
    let rows = rendered(&mut app, 80, 18);
    assert!(row_with(&rows, "server crashed").is_none(), "{rows:?}");
    lock(&app.buffer).append_assistant_delta("second half");
    lock(&app.buffer).finish_streaming();
    let rows = rendered(&mut app, 80, 18);
    let reply = row_with(&rows, "first half second half").expect("the reply is whole");
    let line = row_with(&rows, "! server crashed").expect("the line follows");
    assert!(reply < line, "{rows:?}");
    assert_eq!(lock(&app.buffer).blocks().len(), 2);
}

#[test]
fn a_background_line_keeps_the_start_card() {
    let (mut app, _rx, _events) = app_with_events();
    app.set_start_info(crate::view::StartInfo {
        notices: vec![(NoticeLevel::Warning, "the login expires".into())],
        ..Default::default()
    });
    let before = rendered(&mut app, 80, 24);
    assert!(
        row_with(&before, "the login expires").is_some(),
        "{before:?}"
    );
    announce(&app, NoticeLevel::Error, "plugin failed");
    let rows = rendered(&mut app, 80, 24);
    let line = row_with(&rows, "\u{2717} plugin failed").expect("the line shows");
    let card = row_with(&rows, "the login expires").expect("the card stays");
    assert!(line < card, "{rows:?}");
}

#[test]
fn a_failed_request_stays_in_the_conversation() {
    let (mut app, _rx, events) = app_with_events();
    let notice = |level, text: &str| {
        HostEvent::Notice {
            level,
            text: text.into(),
            transient: true,
        }
        .into()
    };
    feed(
        &mut app,
        &events,
        vec![
            notice(NoticeLevel::Error, "fork: no such session"),
            notice(NoticeLevel::Success, "session deleted"),
        ],
    );
    let _ = rendered(&mut app, 80, 18);
    assert_eq!(last_block_text(&app.buffer), "fork: no such session");
    assert_eq!(lock(&app.buffer).blocks().len(), 1);
    assert_eq!(flash_text(&app), "session deleted");
}

#[test]
fn background_problems_count_as_alerts_until_reviewed() {
    let (mut app, _rx, _events) = app_with_events();
    announce(&app, NoticeLevel::Warning, "warning");
    announce(&app, NoticeLevel::Error, "error");
    announce(&app, NoticeLevel::Info, "information");
    let rows = rendered(&mut app, 80, 18);
    assert!(rows.last().unwrap().contains("2 alerts"), "{rows:?}");
    app.open_notifications();
    app.handle_key(code(KeyCode::Down));
    app.handle_key(code(KeyCode::Esc));
    assert_eq!(lock(&app.notifications).unread_count(), 2);
    app.open_notifications();
    app.handle_key(key('r'));
    app.handle_key(code(KeyCode::Esc));
    let rows = rendered(&mut app, 80, 18);
    assert!(!alerts(&rows), "{rows:?}");
    assert_eq!(lock(&app.notifications).history.len(), 3);
}

#[test]
fn contextual_errors_and_run_failures_stay_inline() {
    let (mut app, _rx, events) = app_with_events();
    feed(
        &mut app,
        &events,
        vec![
            HostEvent::Notice {
                level: NoticeLevel::Error,
                text: "contextual failure for this turn".into(),
                transient: false,
            }
            .into(),
            kage_core::LoopEvent::Error {
                kind: kage_core::LoopError::Provider {
                    message: "provider run failure".into(),
                },
            }
            .into(),
        ],
    );

    let buffer = lock(&app.buffer);
    let text: Vec<_> = buffer
        .blocks()
        .iter()
        .filter_map(|block| match block.as_ref() {
            crate::buffer::Block::Custom { kind, text, .. } if kind == "kage:error" => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(text.len(), 2, "{text:?}");
    assert_eq!(text[0], "contextual failure for this turn");
    assert!(text[1].contains("provider run failure"), "{text:?}");
    assert!(lock(&app.notifications).history.is_empty());
}

#[test]
fn approval_feedback_paste_keeps_the_draft() {
    let (mut app, rx, events) = app_with_events();
    type_str(&mut app, "keep my draft");
    app.open_notifications();
    feed(&mut app, &events, vec![permission_request("c1", 1)]);
    assert!(app.notifications_overlay.is_some());
    assert!(
        app.approval_panel.is_none(),
        "the panel waits for the notification history to close"
    );
    app.notifications_overlay = None;
    assert!(app.drain_engine_events());
    let ready = Instant::now() + crate::overlay::approval::TYPE_AHEAD_GUARD;
    app.approval_key_at(key('t'), ready);
    assert!(app.approval_panel.as_ref().unwrap().in_field());
    app.handle_paste("use a read-only command instead");
    app.approval_key_at(code(KeyCode::Enter), ready);
    let feedback = rx.try_iter().find_map(|request| match request {
        RunRequest::ResolvePermission {
            decision: PermissionDecision::DenyWith(text),
            ..
        } => Some(text),
        _ => None,
    });
    assert_eq!(feedback.as_deref(), Some("use a read-only command instead"));
    assert_eq!(app.input.text(), "keep my draft");
}
