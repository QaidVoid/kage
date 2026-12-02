//! The inline file picker: trigger, filtering, insertion, and action menu.

use super::*;
use crate::overlay::ivy::{
    Candidate, CandidateId, CandidateKind, CandidatePayload, IvyPanel, PREVIEW_DELAY, PreviewState,
    actions_for,
};
use std::time::{Duration, Instant};

fn picker_app(dir: &std::path::Path) -> App {
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(shared_buffer(), tx);
    app.set_workdir(dir.to_path_buf());
    app
}

fn session_candidate(path: &std::path::Path) -> Candidate {
    Candidate {
        id: CandidateId(0),
        kind: CandidateKind::Session,
        label: "session".to_owned(),
        detail: None,
        right: None,
        group: None,
        badge: None,
        preview: None,
        actions: actions_for(CandidateKind::Session),
        disabled: None,
        payload: CandidatePayload::Session(path.to_path_buf()),
        range: None,
    }
}

#[test]
fn ivy_command_lists_files_and_enter_inserts_the_path() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/main.rs"), "fn main() {}").unwrap();
    std::fs::write(dir.path().join("README.md"), "readme").unwrap();
    let mut app = picker_app(dir.path());
    let registry = app.command_registry();

    let result = app.run_command_validated("ivy", &registry);
    assert!(matches!(result, CommandResult::Done(None)), "{result:?}");
    assert!(app.ivy_open());
    let labels: Vec<String> = app
        .ivy
        .as_ref()
        .unwrap()
        .visible()
        .iter()
        .map(|candidate| candidate.label.clone())
        .collect();
    assert!(labels.contains(&"src/main.rs".to_owned()), "{labels:?}");

    for character in "main".chars() {
        app.handle_key(key(character));
    }
    let visible: Vec<String> = app
        .ivy
        .as_ref()
        .unwrap()
        .visible()
        .iter()
        .map(|candidate| candidate.label.clone())
        .collect();
    assert_eq!(visible, vec!["src/main.rs"]);
    app.handle_key(code(KeyCode::Enter));
    assert!(!app.ivy_open());
    assert_eq!(app.input().text(), "src/main.rs");
}

#[test]
fn reopening_a_surface_after_esc_restores_its_query_and_selection() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = picker_app(dir.path());
    let items = || {
        vec![
            PickItem::simple("alpha"),
            PickItem::simple("beta"),
            PickItem::simple("gamma"),
        ]
    };
    app.open_test_surface(IvySurface::Model, items());
    app.handle_key(key('a'));
    app.handle_key(code(KeyCode::Down));
    let selected = app.ivy.as_ref().unwrap().selected_index();
    app.handle_key(code(KeyCode::Esc));
    assert!(!app.ivy_open());

    app.open_test_surface(IvySurface::Model, items());
    let panel = app.ivy.as_ref().unwrap();
    assert!(app.ivy_open());
    assert_eq!(panel.query(), "a");
    assert_eq!(panel.selected_index(), selected);
}

#[test]
fn switching_surfaces_does_not_carry_the_query_into_the_file_picker() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    std::fs::write(dir.path().join("b.txt"), "x").unwrap();
    let mut app = picker_app(dir.path());
    app.open_test_surface(IvySurface::Model, vec![PickItem::simple("x")]);
    for character in "zzz".chars() {
        app.handle_key(key(character));
    }
    app.close_ivy();
    app.open_ivy_file_picker();
    assert_eq!(app.ivy.as_ref().unwrap().query(), "");
    let labels: Vec<String> = app
        .ivy
        .as_ref()
        .unwrap()
        .visible()
        .iter()
        .map(|candidate| candidate.label.clone())
        .collect();
    assert!(labels.contains(&"a.txt".to_owned()), "{labels:?}");
    assert!(labels.contains(&"b.txt".to_owned()), "{labels:?}");
}

#[test]
fn reopening_the_file_picker_keeps_its_own_query() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    std::fs::write(dir.path().join("b.txt"), "x").unwrap();
    let mut app = picker_app(dir.path());
    app.open_ivy_file_picker();
    for character in "a".chars() {
        app.handle_key(key(character));
    }
    app.close_ivy();
    app.open_ivy_file_picker();
    assert_eq!(app.ivy.as_ref().unwrap().query(), "a");
    let labels: Vec<String> = app
        .ivy
        .as_ref()
        .unwrap()
        .visible()
        .iter()
        .map(|candidate| candidate.label.clone())
        .collect();
    assert_eq!(labels, vec!["a.txt"]);
}

#[test]
fn reopening_the_file_picker_after_a_model_surface_restores_multi_select() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let mut app = picker_app(dir.path());
    app.open_test_surface(IvySurface::Model, vec![PickItem::simple("x")]);
    app.close_ivy();
    app.open_ivy_file_picker();
    assert!(
        app.ivy.as_ref().unwrap().multi_select(),
        "the file picker keeps TAB marking"
    );
}

fn mouse_click(row: u16, column: u16) -> ratatui::crossterm::event::MouseEvent {
    ratatui::crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left),
        column,
        row,
        modifiers: ratatui::crossterm::event::KeyModifiers::NONE,
    }
}

#[test]
fn opening_the_band_leaves_the_transcript_rows_above_it_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let mut app = picker_app(dir.path());
    {
        let mut buffer = lock(&app.buffer);
        for index in 0..40 {
            buffer.append_assistant_delta(&format!("reply {index}"));
            buffer.finish_streaming();
        }
    }
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    app.render_into(&mut terminal).unwrap();
    app.set_scroll(0);
    app.render_into(&mut terminal).unwrap();
    let before = snapshot_rows(&terminal);
    let buffer_y = app.buffer.lock().unwrap().last_area_y();

    app.open_ivy_file_picker();
    app.render_into(&mut terminal).unwrap();
    let after = snapshot_rows(&terminal);
    let band_top = usize::from(app.ivy_area.y);
    let buffer_bottom = {
        let buffer = app.buffer.lock().unwrap();
        buffer.last_area_y() + buffer.last_area_height()
    };
    assert_eq!(band_top, usize::from(buffer_bottom));
    assert!(band_top > usize::from(buffer_y), "the band took rows");
    assert_eq!(
        before[usize::from(buffer_y)..band_top],
        after[usize::from(buffer_y)..band_top],
        "the band painted over the transcript"
    );
    assert!(after[band_top].starts_with('>'), "the band is not painted");
}

#[test]
fn the_band_keeps_three_candidate_rows_at_80x10() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        std::fs::write(dir.path().join(name), "x").unwrap();
    }
    let mut app = picker_app(dir.path());
    app.open_ivy_file_picker();
    let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let rows = snapshot_rows(&terminal);
    let band_top = usize::from(app.ivy_area.y);
    let status = band_top + usize::from(app.ivy_area.height) - 1;
    assert_eq!(app.ivy_area.height, 5, "{rows:#?}");
    assert!(rows[band_top].starts_with('>'), "{rows:#?}");
    assert!(rows[band_top + 1].starts_with("> "), "{rows:#?}");
    assert!(rows[band_top + 2].starts_with("  "), "{rows:#?}");
    assert!(rows[band_top + 3].starts_with("  "), "{rows:#?}");
    assert!(rows[status].contains("1/4"), "{rows:#?}");
}

#[test]
fn a_tiny_frame_keeps_the_too_small_notice_off_the_band_status() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let mut app = picker_app(dir.path());
    app.open_ivy_file_picker();
    let mut terminal = Terminal::new(TestBackend::new(80, 11)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let rows = snapshot_rows(&terminal);
    let status = usize::from(app.ivy_area.y) + usize::from(app.ivy_area.height) - 1;
    assert!(rows[status].contains("1/1"), "{rows:#?}");
    assert!(!rows[status].contains("terminal too small"), "{rows:#?}");
}

#[test]
fn a_click_in_the_band_selects_a_candidate_without_selecting_the_transcript() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(dir.path().join(name), "x").unwrap();
    }
    let mut app = picker_app(dir.path());
    app.open_ivy_file_picker();
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    app.render_into(&mut terminal).unwrap();
    assert!(app.ivy_area.height > 0, "the band reserved rows");

    let second_row = app.ivy_area.y + 3;
    app.handle_mouse_event(mouse_click(second_row, 5));
    assert_eq!(app.ivy.as_ref().unwrap().selected_index(), 1);
    assert!(app.screen_selection.is_none(), "the band owns the click");
}

#[test]
fn a_click_in_the_transcript_scrolls_while_the_band_is_open() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let mut app = picker_app(dir.path());
    {
        let mut buffer = lock(&app.buffer);
        for index in 0..40 {
            buffer.append_assistant_delta(&format!("reply {index}"));
            buffer.finish_streaming();
        }
    }
    app.open_ivy_file_picker();
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    app.render_into(&mut terminal).unwrap();
    app.set_scroll(0);

    let buffer_row = app.buffer.lock().unwrap().last_area_y();
    app.handle_mouse_event(ratatui::crossterm::event::MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 5,
        row: buffer_row,
        modifiers: ratatui::crossterm::event::KeyModifiers::NONE,
    });
    assert_eq!(
        app.buffer.lock().unwrap().scroll(),
        Some(MOUSE_SCROLL_LINES as usize)
    );
    assert!(app.ivy_open(), "the band stays open");
}

#[test]
fn a_click_in_the_transcript_still_selects_while_the_band_is_open() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let mut app = picker_app(dir.path());
    {
        let mut buffer = lock(&app.buffer);
        for index in 0..40 {
            buffer.append_assistant_delta(&format!("reply {index}"));
            buffer.finish_streaming();
        }
    }
    app.open_ivy_file_picker();
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    app.render_into(&mut terminal).unwrap();
    app.set_scroll(0);
    app.render_into(&mut terminal).unwrap();

    let row = app.buffer.lock().unwrap().last_area_y() + 1;
    app.handle_mouse_event(mouse_click(row, 2));
    assert!(
        app.screen_selection.is_some(),
        "the transcript took the click"
    );
    assert!(app.ivy_open(), "the band stays open");
}

#[test]
fn the_band_action_menu_gates_the_pointer() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let mut app = picker_app(dir.path());
    app.open_ivy_file_picker();
    app.handle_key(alt('o'));
    assert!(app.modal_open(), "the action menu is modal");
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    app.render_into(&mut terminal).unwrap();
    app.set_scroll(0);

    app.handle_mouse_event(ratatui::crossterm::event::MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 5,
        row: 1,
        modifiers: ratatui::crossterm::event::KeyModifiers::NONE,
    });
    assert_eq!(app.buffer.lock().unwrap().scroll(), Some(0));
}

#[test]
fn an_open_cmdline_or_search_line_outranks_the_band() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let mut app = picker_app(dir.path());
    app.open_ivy_file_picker();

    app.cmdline = Some(CommandLine::new());
    app.handle_key(key('x'));
    assert_eq!(app.cmdline.as_ref().unwrap().text(), "x");
    assert_eq!(app.ivy.as_ref().unwrap().query(), "");

    app.cmdline = None;
    app.search_line = Some(CommandLine::new());
    app.handle_key(key('y'));
    assert_eq!(app.search_line.as_ref().unwrap().text(), "y");
    assert_eq!(app.ivy.as_ref().unwrap().query(), "");
}

#[test]
fn an_approval_closes_the_band_and_takes_the_screen() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let (mut app, _rx, events) = app_with_events();
    app.set_workdir(dir.path().to_path_buf());
    app.open_ivy_file_picker();
    assert!(app.ivy_open());

    feed(&mut app, &events, vec![permission_request("c1", 1)]);
    assert!(!app.ivy_open(), "the approval closes the band");
    assert!(app.approval_panel.is_some(), "the approval shows");

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    app.render_into(&mut terminal).unwrap();
    assert_eq!(app.ivy_area.height, 0, "the closed band reserves no rows");
}

#[test]
fn a_closed_band_reserves_no_rows_on_a_read_only_view() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let (mut app, _rx, events) = app_with_events();
    app.set_editor_modeless(false);
    app.handle_key(code(KeyCode::Esc));
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    send_to(
        &mut app,
        &events,
        child,
        vec![kage_core::protocol::HostEvent::RunStarted.into()],
    );
    app.focus_agent(child);
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.focused_read_only());
    assert!(!app.ivy_open());

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    app.render_into(&mut terminal).unwrap();
    assert_eq!(app.ivy_area.height, 0);
}

#[test]
fn ivy_ctrl_c_still_reaches_the_hatch() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let (mut app, rx, _events) = app_with_events();
    app.set_workdir(dir.path().to_path_buf());
    app.open_ivy_file_picker();
    assert!(app.ivy_open());
    lock(app.session_usage.as_ref().unwrap()).working = true;
    app.handle_key(ctrl('c'));
    assert_eq!(rx.try_recv(), Ok(RunRequest::Cancel { session: None }));
    assert!(app.ivy_open(), "the interrupt does not close the picker");
}

#[test]
fn a_file_beyond_the_result_cap_is_still_filterable() {
    let dir = tempfile::tempdir().unwrap();
    for index in 0..55 {
        std::fs::write(dir.path().join(format!("a{index:02}.txt")), "x").unwrap();
    }
    std::fs::create_dir(dir.path().join("deep")).unwrap();
    std::fs::write(dir.path().join("deep/needle_file.rs"), "x").unwrap();
    let mut app = picker_app(dir.path());
    app.open_ivy_file_picker();
    assert_eq!(
        app.ivy.as_ref().unwrap().visible().len(),
        crate::overlay::completion::FILE_RESULT_CAP
    );

    for character in "needle".chars() {
        app.handle_key(key(character));
    }
    let visible: Vec<String> = app
        .ivy
        .as_ref()
        .unwrap()
        .visible()
        .iter()
        .map(|candidate| candidate.label.clone())
        .collect();
    assert_eq!(visible, vec!["deep/needle_file.rs"]);
    app.handle_key(code(KeyCode::Enter));
    assert_eq!(app.input.text(), "deep/needle_file.rs");
}

#[test]
fn accepting_into_a_finished_agent_does_not_type_into_the_hidden_draft() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let (mut app, _rx, events) = app_with_events();
    app.set_editor_modeless(false);
    app.handle_key(code(KeyCode::Esc));
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    send_to(
        &mut app,
        &events,
        child,
        vec![kage_core::protocol::HostEvent::RunStarted.into()],
    );
    app.focus_agent(child);
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.focused_read_only());
    app.set_workdir(dir.path().to_path_buf());

    app.handle_key(key(':'));
    for character in "ivy".chars() {
        app.handle_key(key(character));
    }
    app.handle_key(code(KeyCode::Enter));
    assert!(app.ivy_open());

    for character in "a".chars() {
        app.handle_key(key(character));
    }
    app.handle_key(code(KeyCode::Enter));

    assert!(!app.ivy_open());
    assert_eq!(app.input.text(), "", "the finished agent takes no path");
}

#[test]
fn the_footer_shows_the_file_picker_keys() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let mut app = picker_app(dir.path());
    app.open_ivy_file_picker();
    assert_eq!(
        app.footer_hint(),
        "type to filter \u{b7} enter to insert \u{b7} esc to dismiss"
    );
}

#[test]
fn the_completion_popup_does_not_paint_behind_the_picker() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let mut app = picker_app(dir.path());
    app.input_completion = InputCompletion::new(vec![kage_plugin::AutocompleteItem {
        label: "sentinel-completion".into(),
        detail: None,
        value: "sentinel-completion".into(),
        range: None,
    }]);
    app.open_ivy_file_picker();
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let rows = snapshot_rows(&terminal);
    assert!(
        rows.iter().all(|row| !row.contains("sentinel-completion")),
        "{rows:#?}"
    );
}

fn wait_for_preview(app: &mut App) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        app.tick_ivy_preview(Instant::now());
        if matches!(
            app.ivy.as_ref().unwrap().preview_state(),
            PreviewState::Ready(_)
        ) {
            return;
        }
        assert!(Instant::now() < deadline, "preview did not finish");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_wide_picker_paints_the_selected_file_preview() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "preview-body\nsecond line\n").unwrap();
    let mut app = picker_app(dir.path());
    app.open_ivy_file_picker();
    app.tick_ivy_preview(Instant::now() + PREVIEW_DELAY);
    wait_for_preview(&mut app);

    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let rows = snapshot_rows(&terminal);
    assert!(
        rows.iter().any(|row| row.contains("preview-body")),
        "{rows:#?}"
    );

    let mut small = Terminal::new(TestBackend::new(80, 24)).unwrap();
    app.render_into(&mut small).unwrap();
    let rows = snapshot_rows(&small);
    assert!(
        rows.iter().all(|row| !row.contains("preview-body")),
        "{rows:#?}"
    );
}

#[test]
fn select_all_inserts_every_visible_path_in_list_order() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(dir.path().join(name), "x").unwrap();
    }
    let mut app = picker_app(dir.path());
    app.open_ivy_file_picker();
    let expected = app
        .ivy
        .as_ref()
        .unwrap()
        .visible()
        .iter()
        .map(|candidate| candidate.label.clone())
        .collect::<Vec<_>>()
        .join(" ");

    app.handle_key(alt('a'));
    app.handle_key(code(KeyCode::Enter));

    assert!(!app.ivy_open());
    assert_eq!(app.input.text(), expected);
}

#[test]
fn the_action_menu_opens_returns_and_runs_the_default_action() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let mut app = picker_app(dir.path());
    app.open_ivy_file_picker();
    let first = app.ivy.as_ref().unwrap().visible()[0].label.clone();

    app.handle_key(alt('o'));
    assert!(app.ivy.as_ref().unwrap().menu().is_some());
    assert_eq!(app.footer_hint(), "enter to run \u{b7} esc to go back");
    app.handle_key(code(KeyCode::Esc));
    assert!(app.ivy.as_ref().unwrap().menu().is_none());
    assert!(app.ivy_open());

    app.handle_key(alt('o'));
    app.handle_key(code(KeyCode::Enter));
    assert!(!app.ivy_open());
    assert_eq!(app.input.text(), first);
}

#[test]
fn deleting_a_session_from_the_action_menu_asks_first() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    std::fs::write(&path, "entry\n").unwrap();
    let candidate = session_candidate(&path);
    let (mut app, rx, _events) = app_with_events();
    app.ivy = Some(IvyPanel::new("sessions", vec![candidate]));

    app.handle_key(alt('o'));
    for _ in 0..4 {
        app.handle_key(code(KeyCode::Down));
    }
    app.handle_key(code(KeyCode::Enter));

    assert!(!app.ivy_open());
    assert!(app.plugin_overlay.is_some());
    assert!(app.pending_ivy_action.is_some());
    app.handle_key(key('y'));
    assert_eq!(rx.try_recv(), Ok(RunRequest::DeleteSession(path)));
}

#[test]
fn forking_a_session_from_the_action_menu_uses_the_session_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    std::fs::write(&path, "entry\n").unwrap();
    let candidate = session_candidate(&path);
    let (mut app, rx, _events) = app_with_events();
    app.ivy = Some(IvyPanel::new("sessions", vec![candidate]));

    app.handle_key(alt('o'));
    app.handle_key(code(KeyCode::Down));
    app.handle_key(code(KeyCode::Enter));

    assert!(!app.ivy_open());
    assert_eq!(rx.try_recv(), Ok(RunRequest::ForkSessionFile(path)));
}
