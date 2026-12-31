//! Scrolling the conversation and following new content.

use super::*;

#[test]
fn scrolling_up_freezes_viewport_when_more_content_arrives() {
    let buffer = shared_buffer();
    if let Ok(mut buf) = buffer.lock() {
        for i in 0..20 {
            buf.push_user(format!("line{i}"));
        }
    }
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    // Prime the renderer so `last_virtual_top` reflects a real frame;
    // the scroll anchor derives from it while following.
    let backend = TestBackend::new(40, 8);
    let mut terminal = Terminal::new(backend).unwrap();
    app.render_into(&mut terminal).unwrap();
    let vt0 = buffer.lock().unwrap().last_virtual_top();
    // Default mode is Insert; switch to Normal for scrolling keys.
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    // k/j/G are pane-aware: switch to the buffer pane so scrolling
    // keys hit the buffer instead of moving the input cursor.
    app.input.set_focused_pane(Pane::Buffer);
    // User scrolls up by 5 rows: an absolute anchor below the bottom.
    for _ in 0..5 {
        app.handle_key(key('k'));
    }
    let pinned = vt0.saturating_sub(5);
    assert_eq!(buffer.lock().unwrap().scroll(), Some(pinned));
    // Streaming delta arrives and the frame repaints.
    if let Ok(mut buf) = buffer.lock() {
        buf.append_assistant_delta("new\nstreaming\ncontent");
    }
    app.render_into(&mut terminal).unwrap();
    // The viewport stayed exactly where the user was reading.
    assert_eq!(buffer.lock().unwrap().scroll(), Some(pinned));
    assert_eq!(buffer.lock().unwrap().last_virtual_top(), pinned);
    // Pressing G snaps back to bottom (auto-follow re-armed).
    app.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
    assert_eq!(buffer.lock().unwrap().scroll(), None);
    assert!(buffer.lock().unwrap().is_following());
}

#[test]
fn focusing_an_offscreen_block_scrolls_it_into_view() {
    let buffer = shared_buffer();
    if let Ok(mut buf) = buffer.lock() {
        for i in 0..20 {
            buf.push_user(format!("line{i}"));
        }
    }
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    let backend = TestBackend::new(40, 8);
    let mut terminal = Terminal::new(backend).unwrap();
    app.render_into(&mut terminal).unwrap();
    // The bottom of the buffer is on screen; block 0 is not.
    assert!(buffer.lock().unwrap().screen_rows_of(0).is_none());

    // Focusing block 0 brings it into view on the next frame.
    buffer.lock().unwrap().set_focus(Some(0));
    app.render_into(&mut terminal).unwrap();
    assert_eq!(buffer.lock().unwrap().scroll(), Some(0));
    assert_eq!(buffer.lock().unwrap().last_virtual_top(), 0);
    assert!(buffer.lock().unwrap().screen_rows_of(0).is_some());

    // The newest block shows at the bottom, and stays there while new
    // output lands until the selection ends.
    buffer.lock().unwrap().set_focus(Some(19));
    app.render_into(&mut terminal).unwrap();
    let row = buffer.lock().unwrap().screen_top_of(19);
    assert!(row.is_some());
    buffer
        .lock()
        .unwrap()
        .append_assistant_delta("new\n\noutput");
    app.render_into(&mut terminal).unwrap();
    assert_eq!(buffer.lock().unwrap().screen_top_of(19), row);
    assert!(buffer.lock().unwrap().leave_focus());
    assert!(buffer.lock().unwrap().is_following());
}

/// An App in the modeless editor whose conversation has six commands
/// with long replies between them, painted once.
fn commands_fixture() -> (App, Terminal<TestBackend>, mpsc::Receiver<RunRequest>) {
    let (mut app, rx, _events) = app_with_events();
    app.set_editor_modeless(true);
    {
        let mut buf = lock(&app.buffer);
        for i in 0..6 {
            let id = format!("c{i}");
            buf.push_tool_call(
                &id,
                "shell",
                serde_json::json!({"command": format!("run {i}")}),
            );
            buf.push_tool_result(&id, format!("stdout:\nout {i}\nexit: 0"), false);
            buf.append_assistant_delta("one\n\ntwo\n\nthree");
            buf.finish_streaming();
        }
    }
    let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
    app.render_into(&mut terminal).unwrap();
    (app, terminal, rx)
}

fn unfolded(app: &App) -> Vec<usize> {
    let buf = lock(&app.buffer);
    let calls = buf.blocks().iter().enumerate();
    calls
        .filter(|(_, b)| matches!(b.as_ref(), crate::Block::ToolCall { folded: false, .. }))
        .map(|(idx, _)| idx / 3)
        .collect()
}

#[test]
fn esc_ends_the_selection_and_the_fold_key_opens_the_newest_again() {
    let (mut app, mut terminal, _rx) = commands_fixture();
    app.handle_key(alt('p'));
    for _ in 0..4 {
        app.handle_key(code(KeyCode::Up));
        app.render_into(&mut terminal).unwrap();
    }
    assert!(!lock(&app.buffer).is_following());
    app.handle_key(code(KeyCode::Enter));
    assert_eq!(unfolded(&app), [1]);
    app.handle_key(code(KeyCode::Left));
    assert_eq!(unfolded(&app), [0_usize; 0]);
    assert!(app.footer_hint().contains("enter to open"));

    app.handle_key(code(KeyCode::Esc));
    app.render_into(&mut terminal).unwrap();
    assert!(lock(&app.buffer).is_following());
    app.handle_key(ctrl('o'));
    assert_eq!(unfolded(&app), [5]);
}

#[test]
fn typing_ends_the_selection_and_goes_to_the_draft() {
    let (mut app, _terminal, _rx) = commands_fixture();
    app.handle_key(alt('p'));
    type_str(&mut app, "hi");
    assert_eq!(app.input.text(), "hi");
    assert_eq!(lock(&app.buffer).focus(), None);
}

#[test]
fn scrolling_the_selected_message_away_ends_the_selection() {
    let (mut app, mut terminal, _rx) = commands_fixture();
    app.handle_key(alt('p'));
    app.render_into(&mut terminal).unwrap();
    app.scroll_by(-3);
    assert_eq!(lock(&app.buffer).focus(), Some(15), "it is still on screen");
    app.render_into(&mut terminal).unwrap();
    app.scroll_by(-14);
    assert_eq!(lock(&app.buffer).focus(), None);
    app.render_into(&mut terminal).unwrap();

    app.handle_key(ctrl('o'));
    let opened = unfolded(&app);
    let buf = lock(&app.buffer);
    assert_eq!(opened.len(), 1);
    assert!(buf.screen_top_of(opened[0] * 3).is_some(), "{opened:?}");
}

#[test]
fn a_click_selects_nothing_so_enter_still_sends_the_draft() {
    let (mut app, _terminal, _rx) = commands_fixture();
    type_str(&mut app, "hi");
    let row = lock(&app.buffer).screen_top_of(15).unwrap();
    app.mouse_down(row, 5);
    app.mouse_up(row);
    assert_eq!(unfolded(&app), [5]);
    app.handle_key(code(KeyCode::Enter));
    assert_eq!(app.input.text(), "");
    assert_eq!(unfolded(&app), [5]);
}

#[test]
fn sending_a_prompt_while_scrolled_up_follows_the_conversation() {
    let (mut app, _rx, _events) = app_with_events();
    app.set_editor_modeless(true);
    {
        let mut buf = lock(&app.buffer);
        for _ in 0..40 {
            buf.push_user("earlier");
        }
        buf.set_scroll(0);
        assert!(!buf.is_following());
    }
    type_str(&mut app, "hi");
    app.handle_key(code(KeyCode::Enter));
    assert!(lock(&app.buffer).is_following());
}
