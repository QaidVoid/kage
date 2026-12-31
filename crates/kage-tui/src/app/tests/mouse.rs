//! Mouse selection, drags, clicks and the context menu.

use super::*;

#[test]
fn partial_selection_copies_only_highlighted_cells_not_whole_block() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    {
        let mut buf = buffer.lock().unwrap();
        buf.begin_thinking();
        buf.append_thinking_delta("alpha beta gamma delta epsilon");
    }
    let backend = TestBackend::new(60, 12);
    let mut terminal = Terminal::new(backend).unwrap();

    // Render once with a full-buffer selection so capture_and_overlay
    // populates captured_rows. The selection coords cover the entire
    // visible area.
    app.screen_selection = Some(((0, 0), (999, 59)));
    app.render_into(&mut terminal).unwrap();

    // Locate "gamma" in the captured grid by column (cell) index,
    // not byte offset, so a multi-byte chrome glyph on the row
    // cannot skew the mapping.
    let needle = ["g", "a", "m", "m", "a"];
    let mut sel = None;
    for (&vrow, cells) in &app.captured_rows {
        let symbols: Vec<&str> = cells.iter().map(|c| c.symbol.as_str()).collect();
        if let Some(at) = symbols
            .windows(needle.len())
            .position(|w| w == needle.as_slice())
        {
            let lo = u16::try_from(at).unwrap();
            let hi = u16::try_from(at + needle.len() - 1).unwrap();
            sel = Some(((vrow, lo), (vrow, hi)));
            break;
        }
    }
    let (anchor, cursor) = sel.expect("thinking text was never painted");
    app.screen_selection = Some((anchor, cursor));
    app.render_into(&mut terminal).unwrap();

    assert_eq!(app.extract_selection_text(), "gamma");
}

#[test]
fn selection_yanks_whole_graphemes_and_skips_wide_continuation_cells() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    let text = "e\u{301}x\u{754c}a\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}z";
    lock(&buffer).push_user(text);
    let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
    app.screen_selection = Some(((0, 0), (999, 59)));
    app.render_into(&mut terminal).unwrap();

    let (&vrow, cells) = app
        .captured_rows
        .iter()
        .find(|(_, cells)| cells.iter().any(|cell| cell.symbol == "e\u{301}"))
        .expect("the painted row holds the combining sequence");
    let start = cells
        .iter()
        .position(|cell| cell.symbol == "e\u{301}")
        .unwrap();
    let end = cells
        .iter()
        .enumerate()
        .skip(start)
        .find(|(_, cell)| cell.symbol == "z")
        .map(|(idx, _)| idx)
        .expect("the painted row holds the trailing z");
    app.screen_selection = Some((
        (vrow, u16::try_from(start).unwrap()),
        (vrow, u16::try_from(end).unwrap()),
    ));
    app.render_into(&mut terminal).unwrap();

    assert_eq!(app.extract_selection_text(), text);
}

#[test]
fn selection_skips_the_padding_cell_of_halfwidth_katakana() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    let text = "\u{ff76}\u{ff9e}z";
    lock(&buffer).push_user(text);
    let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
    app.screen_selection = Some(((0, 0), (999, 59)));
    app.render_into(&mut terminal).unwrap();

    let (&vrow, cells) = app
        .captured_rows
        .iter()
        .find(|(_, cells)| cells.iter().any(|cell| cell.symbol == "\u{ff76}\u{ff9e}"))
        .expect("the painted row holds the halfwidth katakana");
    let start = cells
        .iter()
        .position(|cell| cell.symbol == "\u{ff76}\u{ff9e}")
        .unwrap();
    let end = cells
        .iter()
        .enumerate()
        .skip(start)
        .find(|(_, cell)| cell.symbol == "z")
        .map(|(idx, _)| idx)
        .expect("the painted row holds the trailing z");
    app.screen_selection = Some((
        (vrow, u16::try_from(start).unwrap()),
        (vrow, u16::try_from(end).unwrap()),
    ));
    app.render_into(&mut terminal).unwrap();

    assert_eq!(app.extract_selection_text(), text);
}

#[test]
fn right_click_opens_context_menu_on_the_block_then_esc_and_no_block_close_it() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    {
        let mut buf = buffer.lock().unwrap();
        buf.push_user("hello there");
    }
    let backend = TestBackend::new(40, 10);
    let mut terminal = Terminal::new(backend).unwrap();
    app.render_into(&mut terminal).unwrap();

    // A screen row and the buffer-pane geometry that block 0
    // painted into.
    let (row, area_x, below) = {
        let buf = buffer.lock().unwrap();
        let y0 = buf.last_area_y();
        let y1 = y0.saturating_add(buf.last_area_height());
        let row = (y0..y1)
            .find(|&y| buf.block_at_screen_row(y) == Some(0))
            .expect("block 0 painted");
        (row, buf.last_area_x(), y1)
    };

    // Right press over the block opens a menu targeting it.
    app.open_context_menu(area_x + 1, row);
    assert_eq!(
        app.context_menu.as_ref().map(ContextMenu::block_idx),
        Some(0)
    );

    // Esc closes it.
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(app.dispatch_context_menu_key(esc), None);
    assert!(app.context_menu.is_none());

    // Reopened, a right press below the buffer pane (over no
    // block) dismisses instead of opening.
    app.open_context_menu(area_x + 1, row);
    assert!(app.context_menu.is_some());
    app.open_context_menu(area_x + 1, below);
    assert!(app.context_menu.is_none());
}

fn mouse_event(
    kind: ratatui::crossterm::event::MouseEventKind,
) -> ratatui::crossterm::event::MouseEvent {
    ratatui::crossterm::event::MouseEvent {
        kind,
        column: 5,
        row: 5,
        modifiers: KeyModifiers::NONE,
    }
}

/// An App over forty one-line replies, painted into a 40x12 terminal
/// and scrolled to the top, with a selection anchored on the first
/// buffer row.
fn drag_fixture() -> (App, SharedBuffer, Terminal<TestBackend>) {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    {
        let mut buf = buffer.lock().unwrap();
        for i in 0..40 {
            buf.append_assistant_delta(&format!("reply {i}"));
            buf.finish_streaming();
        }
        buf.set_scroll(0);
    }
    let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let area_y = buffer.lock().unwrap().last_area_y();
    app.mouse_down(area_y, 2);
    app.render_into(&mut terminal).unwrap();
    (app, buffer, terminal)
}

#[test]
fn a_drag_below_the_buffer_scrolls_one_line_and_extends_the_selection() {
    let (mut app, buffer, mut terminal) = drag_fixture();
    let (area_y, height) = {
        let buf = buffer.lock().unwrap();
        (buf.last_area_y(), buf.last_area_height())
    };
    let below = area_y + height + 1;
    app.mouse_drag(below, 5);
    assert_eq!(buffer.lock().unwrap().scroll(), Some(1));
    let (_, cursor) = app.screen_selection.unwrap();
    assert_eq!(cursor, (usize::from(height), 5));

    app.render_into(&mut terminal).unwrap();
    app.mouse_drag(below, 5);
    assert_eq!(buffer.lock().unwrap().scroll(), Some(2));
    let (anchor, cursor) = app.screen_selection.unwrap();
    assert_eq!(anchor, (0, 2));
    assert_eq!(cursor, (usize::from(height) + 1, 5));
}

#[test]
fn a_drag_above_the_top_clamps_and_a_drag_inside_does_not_scroll() {
    let (mut app, buffer, _terminal) = drag_fixture();
    let area_y = buffer.lock().unwrap().last_area_y();
    app.mouse_drag(area_y.saturating_sub(1), 3);
    assert_eq!(buffer.lock().unwrap().scroll(), Some(0));
    assert_eq!(app.screen_selection.unwrap().1, (0, 3));
    app.mouse_drag(area_y + 2, 3);
    assert_eq!(buffer.lock().unwrap().scroll(), Some(0));
    assert_eq!(app.screen_selection.unwrap().1, (2, 3));
}

#[test]
fn clicking_a_folded_header_unfolds_it_in_place() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    {
        let mut buf = lock(&buffer);
        for i in 0..20 {
            buf.append_assistant_delta(&format!("reply {i}"));
            buf.finish_streaming();
        }
        buf.push_tool_call("c1", "shell", serde_json::json!({"command": "seq 30"}));
        let out: Vec<String> = (1..=30).map(|i| format!("out {i}")).collect();
        buf.push_tool_result("c1", format!("stdout:\n{}\nexit: 0", out.join("\n")), false);
        buf.append_assistant_delta("after");
        buf.finish_streaming();
    }
    let mut terminal = Terminal::new(TestBackend::new(50, 20)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let header = |terminal: &Terminal<TestBackend>| {
        snapshot_rows(terminal)
            .iter()
            .position(|r| r.contains("Ran seq 30"))
    };
    let row = header(&terminal).expect("header on screen");
    let row = u16::try_from(row).unwrap();
    app.mouse_down(row, 5);
    app.mouse_up(row);
    app.render_into(&mut terminal).unwrap();
    assert!(
        snapshot_rows(&terminal)
            .iter()
            .any(|r| r.ends_with("out 1")),
        "the call unfolded"
    );
    assert_eq!(header(&terminal), Some(usize::from(row)));
}

#[test]
fn a_drag_release_reports_the_copied_characters() {
    let (mut app, buffer, mut terminal) = drag_fixture();
    let area_y = buffer.lock().unwrap().last_area_y();
    app.mouse_drag(area_y, 30);
    app.render_into(&mut terminal).unwrap();
    app.mouse_up(area_y);
    assert!(app.screen_selection.is_none());
    let flash = flash_text(&app);
    assert!(
        flash.starts_with("Copied ") && flash.ends_with(" characters"),
        "{flash:?}"
    );
}

#[test]
fn a_drag_that_starts_between_two_messages_copies() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent};

    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    for text in ["first message", "second message"] {
        lock(&buffer).push_user(text);
    }
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let rows = snapshot_rows(&terminal);
    let second = rows.iter().position(|r| r.contains("second message"));
    let second = u16::try_from(second.unwrap()).unwrap();
    let gap = second - 1;
    assert!(lock(&buffer).block_at_screen_row(gap).is_none());
    let left = |kind, row, column| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };

    app.handle_mouse_event(left(MouseEventKind::Down(MouseButton::Left), gap, 0));
    app.handle_mouse_event(left(MouseEventKind::Drag(MouseButton::Left), second, 40));
    app.render_into(&mut terminal).unwrap();
    app.handle_mouse_event(left(MouseEventKind::Up(MouseButton::Left), second, 40));
    assert!(app.screen_selection.is_none(), "the selection was taken");
    let flash = flash_text(&app);
    assert!(flash.starts_with("Copied "), "{flash:?}");
}

#[test]
fn a_drag_released_over_the_picker_band_still_copies() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent};

    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    app.set_workdir(dir.path().to_path_buf());
    {
        let mut buf = buffer.lock().unwrap();
        for i in 0..40 {
            buf.append_assistant_delta(&format!("reply {i}"));
            buf.finish_streaming();
        }
    }
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    app.open_ivy_file_picker();
    app.render_into(&mut terminal).unwrap();
    assert!(app.ivy_area.height > 0, "the band is on screen");
    let area_y = buffer.lock().unwrap().last_area_y();
    let in_band = |kind| MouseEvent {
        kind,
        column: 10,
        row: app.ivy_area.y + 1,
        modifiers: KeyModifiers::NONE,
    };
    let press = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 2,
        row: area_y,
        modifiers: KeyModifiers::NONE,
    };
    let drag = in_band(MouseEventKind::Drag(MouseButton::Left));
    let release = in_band(MouseEventKind::Up(MouseButton::Left));

    app.handle_mouse_event(press);
    app.render_into(&mut terminal).unwrap();
    app.handle_mouse_event(drag);
    app.render_into(&mut terminal).unwrap();
    app.handle_mouse_event(release);
    assert!(app.screen_selection.is_none(), "the selection was taken");
    let flash = flash_text(&app);
    assert!(flash.starts_with("Copied "), "{flash:?}");
}

#[test]
fn modal_open_reflects_every_modal_field() {
    // One toggled field per arm of `App::modal_open`; extend both
    // together when a modal field joins the App.
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    assert!(!app.modal_open());

    app.cmdline = Some(CommandLine::new());
    assert!(app.modal_open());
    app.cmdline = None;

    app.search_line = Some(CommandLine::new());
    assert!(app.modal_open());
    app.search_line = None;

    app.ivy = Some(crate::overlay::IvyPanel::new("files", Vec::new()));
    assert!(
        !app.modal_open(),
        "the inline band does not gate the pointer"
    );
    app.ivy = None;

    app.session_tree = Some(SessionTreeOverlay::new(Vec::new()));
    assert!(app.modal_open());
    app.session_tree = None;

    app.settings_overlay = Some(SettingsOverlay::new(
        &kage_core::options::OptionStore::default(),
        Vec::new(),
    ));
    assert!(app.modal_open());
    app.settings_overlay = None;

    app.plugin_overlay = Some(Box::new(crate::overlay::ConfirmOverlay::new("", "")));
    assert!(app.modal_open());
    app.plugin_overlay = None;

    app.open_help();
    assert!(app.modal_open());
    app.help_overlay = None;

    app.todo_list_overlay = Some(crate::overlay::TodoListOverlay::new(
        &crate::view::todo::TodoStrip::default(),
    ));
    assert!(app.modal_open());
    app.todo_list_overlay = None;

    app.approval_panel = Some(crate::overlay::ApprovalPanel::new(
        "shell",
        &serde_json::json!({ "command": "ls" }),
        None,
        Instant::now(),
    ));
    assert!(app.modal_open());
    app.approval_panel = None;

    assert!(!app.modal_open());
}

#[test]
fn mouse_events_are_swallowed_while_modal_is_open() {
    use ratatui::crossterm::event::MouseButton;
    use ratatui::crossterm::event::MouseEventKind;

    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    app.set_scroll(4);
    assert_eq!(buffer.lock().unwrap().scroll(), Some(4));

    app.session_tree = Some(SessionTreeOverlay::new(Vec::new()));
    app.handle_mouse_event(mouse_event(MouseEventKind::ScrollDown));
    assert_eq!(buffer.lock().unwrap().scroll(), Some(4));

    // Same while the `:` cmdline is open, and a right-click must not
    // stack a context menu on top of the modal.
    app.session_tree = None;
    app.cmdline = Some(CommandLine::new());
    app.handle_mouse_event(mouse_event(MouseEventKind::ScrollDown));
    assert_eq!(buffer.lock().unwrap().scroll(), Some(4));
    app.handle_mouse_event(mouse_event(MouseEventKind::Down(MouseButton::Right)));
    assert!(app.context_menu.is_none());

    // No modal: the same wheel event scrolls the buffer again.
    app.cmdline = None;
    app.handle_mouse_event(mouse_event(MouseEventKind::ScrollDown));
    let expected = 4 + MOUSE_SCROLL_LINES as usize;
    assert_eq!(buffer.lock().unwrap().scroll(), Some(expected));
}

#[test]
fn a_click_in_the_buffer_keeps_modeless_focus_on_the_input() {
    for (modeless, pane) in [(true, Pane::Input), (false, Pane::Buffer)] {
        let (mut app, buffer, mut terminal) = drag_fixture();
        app.set_editor_modeless(modeless);
        app.input.set_focused_pane(Pane::Input);
        let area_y = buffer.lock().unwrap().last_area_y();
        app.mouse_down(area_y, 2);
        app.render_into(&mut terminal).unwrap();
        assert_eq!(app.input.focused_pane(), pane, "modeless = {modeless}");
    }
}

#[test]
fn clicking_the_new_output_mark_snaps_back_to_the_bottom() {
    use ratatui::crossterm::event::MouseButton;
    use ratatui::crossterm::event::MouseEventKind;

    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    {
        let mut buf = lock(&buffer);
        for i in 0..40 {
            buf.append_assistant_delta(&format!("reply {i}"));
            buf.finish_streaming();
        }
    }
    let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
    app.render_into(&mut terminal).unwrap();
    buffer.lock().unwrap().set_scroll(0);
    app.render_into(&mut terminal).unwrap();

    // First screen cell of the `new output below` mark, if one is
    // painted on the buffer's last row.
    let mark = |buffer: &SharedBuffer| {
        let buf = buffer.lock().unwrap();
        let y = buf.last_area_y() + buf.last_area_height() - 1;
        (0..buf.last_area_width())
            .find(|&c| buf.mark_hit_at(y, c))
            .map(|c| (y, c))
    };
    let click = |row: u16, col: u16| ratatui::crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    };

    // Detaching alone paints no mark; output below the viewport does.
    assert!(mark(&buffer).is_none(), "no mark before new output");
    {
        let mut buf = lock(&buffer);
        buf.append_assistant_delta("streamed");
        buf.finish_streaming();
    }
    app.render_into(&mut terminal).unwrap();
    let (row, col) = mark(&buffer).expect("mark painted while scrolled up");

    // A click beside the mark stays pinned and starts a selection.
    app.handle_mouse_event(click(row, col - 1));
    app.handle_mouse_event(ratatui::crossterm::event::MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: col - 1,
        row,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(buffer.lock().unwrap().scroll(), Some(0));

    // A click on the mark jumps to the bottom and re-arms follow.
    app.handle_mouse_event(click(row, col));
    assert!(buffer.lock().unwrap().is_following());
    app.render_into(&mut terminal).unwrap();
    assert!(mark(&buffer).is_none(), "following again, mark gone");
}

fn prompt_fixture(text: &str) -> (App, Terminal<TestBackend>, ratatui::layout::Rect) {
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(shared_buffer(), tx);
    app.input.paste(text);
    let mut terminal = Terminal::new(TestBackend::new(40, 14)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let body = crate::view::input_body_area(app.input_area);
    (app, terminal, body)
}

#[test]
fn a_drag_in_the_prompt_selects_text_that_typing_replaces() {
    let (mut app, mut terminal, body) = prompt_fixture("fix the bug now");
    app.mouse_down(body.y, body.x + 4);
    assert_eq!(app.input.cursor(), 4, "a click puts the cursor there");
    app.mouse_drag(body.y, body.x + 6);
    app.render_into(&mut terminal).unwrap();
    let selection = crate::theme::current().selection_color;
    let painted = |x: u16| terminal.backend().buffer()[(body.x + x, body.y)].bg == selection;
    assert!(!painted(3) && painted(4) && painted(6) && !painted(7));
    app.mouse_up(body.y);
    assert_eq!(app.input.selected_text().as_deref(), Some("the"));

    app.dispatch_key(code(KeyCode::Char('a')));
    assert_eq!(app.input.text(), "fix a bug now");
    app.input.undo();
    assert_eq!(app.input.text(), "fix the bug now");

    app.mouse_down(body.y, body.x + 14);
    app.mouse_drag(body.y, body.x + 11);
    app.mouse_up(body.y);
    app.dispatch_key(code(KeyCode::Esc));
    assert_eq!(app.input.selected_range(), None);
    assert!(app.escalation.is_none(), "esc only ended the selection");
    app.mouse_down(body.y, body.x + 14);
    app.mouse_drag(body.y, body.x + 11);
    app.mouse_up(body.y);
    app.dispatch_key(code(KeyCode::Backspace));
    assert_eq!(app.input.text(), "fix the bug");
}

#[test]
fn a_drag_past_the_prompt_scrolls_only_past_its_edge() {
    let text = (0..30).map(|i| format!("l{i:02}")).collect::<Vec<_>>();
    let (mut app, mut terminal, body) = prompt_fixture("");
    app.input.insert_text(&text.join("\n"));
    app.render_into(&mut terminal).unwrap();
    let body = crate::view::input_body_area(app.input_area).union(body);
    let first = 30 - usize::from(body.height);
    app.mouse_down(body.y + 1, body.x);
    app.render_into(&mut terminal).unwrap();
    assert_eq!(usize::from(app.input.top()), first, "a click moves nothing");
    app.mouse_drag(body.y - 1, body.x);
    app.render_into(&mut terminal).unwrap();
    assert_eq!(usize::from(app.input.top()), first - 1);
    let selected = app.input.selected_text().unwrap();
    assert!(selected.starts_with(&text[first - 1]), "{selected}");
}

#[test]
fn a_drag_over_wide_and_wrapped_text_takes_what_it_covers() {
    let wide = "\u{65e5}\u{672c}\u{8a9e} ab";
    let (mut app, _terminal, body) = prompt_fixture(wide);
    app.mouse_down(body.y, body.x + 3);
    app.mouse_drag(body.y, body.x + 4);
    assert_eq!(
        app.input.selected_text().as_deref(),
        Some("\u{672c}\u{8a9e}")
    );

    let width = usize::from(body.width);
    let long: String = ('a'..='z').cycle().take(width + 10).collect();
    let (mut app, _terminal, body) = prompt_fixture(&long);
    app.mouse_down(body.y, body.x + body.width - 1);
    app.mouse_drag(body.y + 1, body.x + 1);
    assert_eq!(
        app.input.selected_text().as_deref(),
        Some(&long[width - 1..width + 2])
    );
}

#[test]
fn a_drag_over_a_collapsed_paste_takes_all_of_it() {
    let (mut app, _terminal, body) = prompt_fixture("see ");
    let pasted = "line\n".repeat(40);
    app.input.paste(&pasted);
    app.mouse_down(body.y, body.x);
    app.mouse_drag(body.y, body.x + 6);
    app.mouse_up(body.y);
    assert_eq!(app.input.selected_text(), Some(format!("see {pasted}")));
    app.dispatch_key(code(KeyCode::Delete));
    assert_eq!(app.input.text(), "");
    assert_eq!(app.input.collapsed_paste_count(), 0);
}

#[test]
fn a_drag_in_vim_normal_mode_selects_for_its_operators() {
    let (mut app, _terminal, body) = prompt_fixture("one two");
    app.input.force_normal();
    app.mouse_down(body.y, body.x + 4);
    app.mouse_drag(body.y, body.x + 20);
    app.mouse_up(body.y);
    assert_eq!(app.input.mode(), Mode::Visual);
    app.dispatch_key(code(KeyCode::Char('d')));
    assert_eq!(app.input.text(), "one ");
    assert_eq!(app.input.mode(), Mode::Normal);
}
