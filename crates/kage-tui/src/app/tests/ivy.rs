//! The modal file picker: trigger, filtering, insertion, and modal gate.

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
fn ivy_mouse_events_do_not_reach_the_buffer() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let mut app = picker_app(dir.path());
    app.open_ivy_file_picker();
    assert!(app.modal_open());
    app.handle_mouse_event(ratatui::crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left),
        column: 5,
        row: 5,
        modifiers: ratatui::crossterm::event::KeyModifiers::NONE,
    });
    assert!(app.screen_selection.is_none(), "the click was swallowed");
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
