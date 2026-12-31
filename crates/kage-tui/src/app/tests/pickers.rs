//! Pickers, the settings dialog, the session tree and closing overlays.

use kage_core::protocol::HostEvent;

use super::*;

#[test]
fn the_help_overlay_never_overlaps_the_input_rows() {
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(shared_buffer(), tx);
    app.set_editor_modeless(true);
    let blank = snapshot_rows(&render_app(&mut app));
    app.handle_key(key('?'));
    assert!(app.help_overlay.is_some());
    let rows = snapshot_rows(&render_app(&mut app));
    // Without session usage the footer is the hint row alone, and it
    // names the overlay's keys.
    let (input_top, footer) = (blank.len() - 4, blank.len() - 1);
    assert_eq!(
        rows[input_top + 1..footer],
        blank[input_top + 1..footer],
        "{rows:?}"
    );
    assert!(rows[input_top].starts_with('\u{251c}'), "{rows:?}");
    assert_ne!(rows[..input_top], blank[..input_top], "{rows:?}");
}

#[test]
fn pickers_and_settings_never_overlap_the_input_rows() {
    for (width, height) in [(80, 24), (60, 20)] {
        let (tx, _rx) = mpsc::channel();
        let mut app = app_with_defaults(shared_buffer(), tx);
        app.set_editor_modeless(true);
        let check = |app: &mut App| {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            app.render_into(&mut terminal).unwrap();
            let rows = snapshot_rows(&terminal);
            let top = rows.len() - 4;
            assert!(rows[top].starts_with('\u{251c}'), "{rows:#?}");
            assert!(rows[top + 1].starts_with("\u{2502} \u{203a}"), "{rows:#?}");
            assert!(rows[top + 2].starts_with('\u{2570}'), "{rows:#?}");
        };
        app.dispatch_builtin("settings", "", &crate::command::ParsedArgs::new());
        assert!(app.settings_overlay.is_some());
        check(&mut app);
        app.settings_overlay = None;

        let items = (0..40)
            .map(|i| PickItem::simple(format!("session {i}")))
            .collect();
        app.open_test_surface(IvySurface::Session, items);
        check(&mut app);
    }
}

#[test]
fn tree_command_without_source_reports_unavailable() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    assert!(
        app.dispatch_builtin("tree", "", &crate::command::ParsedArgs::new())
            .is_none()
    );
    assert!(app.session_tree.is_none());
    assert_error_notification(&app, "The session list is not available here.");
    assert!(lock(&buffer).blocks().is_empty());
}

#[test]
fn tree_command_opens_and_enter_dispatches_resume() {
    let buffer = shared_buffer();
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    app.set_session_tree_source(Box::new(|| {
        vec![
            crate::overlay::SessionNode {
                id: "root".into(),
                path: "/s/root.jsonl".into(),
                parent: None,
                label: "root".into(),
                is_current: true,
            },
            crate::overlay::SessionNode {
                id: "child".into(),
                path: "/s/child.jsonl".into(),
                parent: Some("root".into()),
                label: "child".into(),
                is_current: false,
            },
        ]
    }));
    assert!(
        app.dispatch_builtin("tree", "", &crate::command::ParsedArgs::new())
            .is_none()
    );
    assert!(app.session_tree.is_some());
    // Selection starts on the current session (root); Enter resumes.
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.session_tree.is_none());
    assert_eq!(
        rx.try_recv(),
        Ok(RunRequest::ResumeSession(std::path::PathBuf::from(
            "/s/root.jsonl"
        )))
    );
}

/// Open `:tree` on a one-node fixture and press `d` on it. Returns
/// the app and the request receiver to assert against.
fn tree_delete_fixture() -> (App, mpsc::Receiver<RunRequest>) {
    let buffer = shared_buffer();
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    app.set_session_tree_source(Box::new(|| {
        vec![crate::overlay::SessionNode {
            id: "only".into(),
            path: "/s/only.jsonl".into(),
            parent: None,
            label: "only".into(),
            is_current: false,
        }]
    }));
    app.dispatch_builtin("tree", "", &crate::command::ParsedArgs::new());
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
    (app, rx)
}

#[test]
fn tree_d_key_asks_before_deleting_and_n_declines() {
    let (mut app, rx) = tree_delete_fixture();
    // The tree closes and a confirmation opens; nothing is deleted yet.
    assert!(app.session_tree.is_none());
    assert!(app.plugin_overlay.is_some());
    assert!(app.pending_tree_delete.is_some());
    assert!(rx_idle(&rx));

    // `n` declines: the dialog closes and still nothing is deleted.
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
    assert!(app.plugin_overlay.is_none());
    assert!(app.pending_tree_delete.is_none());
    assert!(rx_idle(&rx));
}

#[test]
fn tree_delete_confirm_yes_sends_delete_request() {
    let (mut app, rx) = tree_delete_fixture();
    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    assert!(app.plugin_overlay.is_none());
    assert!(app.pending_tree_delete.is_none());
    assert_eq!(
        rx.try_recv(),
        Ok(RunRequest::DeleteSession(std::path::PathBuf::from(
            "/s/only.jsonl"
        )))
    );
}

#[test]
fn tree_delete_confirm_esc_cancels_without_deleting() {
    let (mut app, rx) = tree_delete_fixture();
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.plugin_overlay.is_none());
    assert!(app.pending_tree_delete.is_none());
    assert!(rx_idle(&rx));
}

#[test]
fn settings_command_opens_overlay_and_esc_closes_it() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    // `:settings` opens the modal (reads config read-only; never
    // writes, so this is safe in a test).
    assert!(
        app.dispatch_builtin("settings", "", &crate::command::ParsedArgs::new())
            .is_none()
    );
    assert!(app.settings_overlay.is_some());
    // While open it owns the keyboard; Esc cancels without persist.
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.settings_overlay.is_none());
    assert_eq!(app.input().text(), "", "esc went to the overlay, not input");
}

#[test]
fn settings_thinking_level_persists_and_sets_the_live_level() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kage.config.stav");
    let buffer = shared_buffer();
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    app.apply_settings_at(
        &serde_json::json!({ "thinking_level": "high" }),
        Some(path.clone()),
    );
    let cfg = kage_core::config::Config::load(&path).unwrap();
    assert_eq!(cfg.ui.thinking_level.as_deref(), Some("high"));
    assert_eq!(
        rx.try_recv(),
        Ok(RunRequest::SetThinkingLevel("high".into()))
    );
}

#[test]
fn settings_leader_key_persists_and_reloads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kage.config.stav");
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    app.apply_settings_at(&serde_json::json!({ "leader": "<F5>" }), Some(path.clone()));
    let cfg = kage_core::config::Config::load(&path).unwrap();
    assert_eq!(cfg.keybindings.leader, "<F5>");
    assert_eq!(
        kage_core::keymap::parse_keys("<leader>x", &cfg.keybindings.leader).unwrap(),
        kage_core::keymap::parse_keys("<F5>x", "\\").unwrap(),
        "the reloaded leader expands to the stored key"
    );
}

#[test]
fn settings_thinking_level_ignores_unknown_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kage.config.stav");
    let buffer = shared_buffer();
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    app.apply_settings_at(
        &serde_json::json!({ "thinking_level": "maximum" }),
        Some(path.clone()),
    );
    let cfg = kage_core::config::Config::load(&path).unwrap();
    assert_eq!(cfg.ui.thinking_level, None);
    assert!(rx_idle(&rx));
}

#[test]
fn a_failed_settings_save_leaves_the_live_value_alone() {
    let dir = tempfile::tempdir().unwrap();
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    let before = lock(&app.options).get("thinking_level").cloned();
    app.apply_settings_at(
        &serde_json::json!({ "thinking_level": "high" }),
        Some(dir.path().to_path_buf()),
    );
    assert_eq!(lock(&app.options).get("thinking_level").cloned(), before);
    assert_error_notification(&app, "Could not save the settings");
}

#[test]
fn model_picker_renders_its_login_note() {
    let mut app = defaults_app();
    app.set_model_choices(vec![PickItem::simple("fake:m")]);
    let _ = app.apply(InputAction::OpenModelPicker);
    let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let rows = snapshot_rows(&terminal);
    assert!(
        rows.iter().any(|r| r.contains("/login to add a provider")),
        "{rows:#?}"
    );
}

#[test]
fn model_picker_marks_the_current_sessions_model() {
    use kage_core::protocol::{HostEvent, SessionState};

    let (mut app, _rx, events) = app_with_events();
    app.set_status_model(Arc::new(Mutex::new("fake/default".into())));
    let choices = vec![
        PickItem::simple("fake/default")
            .with_label("Default model")
            .with_badge('*'),
        PickItem::simple("fake:session")
            .with_label("Session model")
            .with_badge(' '),
    ];

    let session = kage_core::SessionId::new();
    for (model, expected) in [
        ("fake/default", Some("Default model")),
        ("fake/session", Some("Session model")),
        ("fake/unlisted", None),
        ("fake:default", Some("Default model")),
    ] {
        send_to(
            &mut app,
            &events,
            session,
            vec![
                HostEvent::SessionChanged {
                    path: format!("/tmp/{session}.jsonl").into(),
                    title: None,
                    timeline: Vec::new(),
                    compacted_agents: Vec::new(),
                }
                .into(),
                HostEvent::StateChanged {
                    state: SessionState {
                        model: model.into(),
                        ..SessionState::default()
                    },
                }
                .into(),
            ],
        );
        app.set_model_choices(choices.clone());
        let _ = app.apply(InputAction::OpenModelPicker);
        let rows = rendered(&mut app, 120, 24);
        let starred: Vec<_> = rows.iter().filter(|row| row.contains(" * ")).collect();
        if let Some(expected) = expected {
            assert_eq!(starred.len(), 1, "{model}: {rows:#?}");
            assert!(starred[0].contains(expected), "{model}: {rows:#?}");
        } else {
            assert!(starred.is_empty(), "{model}: {rows:#?}");
        }
        app.close_ivy();
    }
}

#[test]
fn model_picker_prefers_reported_usage_over_status_fallback() {
    use kage_core::protocol::{HostEvent, SessionState};

    let (mut app, _rx, events) = app_with_events();
    app.set_model_choices(vec![PickItem::simple("fake/m")]);
    feed(
        &mut app,
        &events,
        vec![
            HostEvent::StateChanged {
                state: SessionState {
                    model: "fake/m".into(),
                    ..SessionState::default()
                },
            }
            .into(),
        ],
    );
    let _ = app.apply(InputAction::OpenModelPicker);
    let rows = rendered(&mut app, 120, 24);
    assert!(
        rows.iter().any(|row| row.contains(" * fake/m")),
        "{rows:#?}"
    );
    for status in ["", "fake/stale"] {
        app.close_ivy();
        app.set_status_model(Arc::new(Mutex::new(status.into())));
        let _ = app.apply(InputAction::OpenModelPicker);
        let rows = rendered(&mut app, 120, 24);
        assert!(
            rows.iter().any(|row| row.contains(" * fake/m")),
            "{status}: {rows:#?}"
        );
    }
}

#[test]
fn model_picker_opens_on_the_current_model() {
    let mut app = defaults_app();
    app.set_status_model(Arc::new(Mutex::new("fake/c".into())));
    app.set_model_choices(vec![
        PickItem::simple("fake/a").with_label("A"),
        PickItem::simple("fake/b").with_label("B"),
        PickItem::simple("fake/c").with_label("C"),
    ]);

    let _ = app.apply(InputAction::OpenModelPicker);

    assert_eq!(app.ivy_selected_value().as_deref(), Some("fake/c"));
}

#[test]
fn a_model_refresh_keeps_the_selected_model() {
    let mut app = defaults_app();
    let (tx, rx) = mpsc::channel();
    app.set_model_choices_source(rx);
    app.set_status_model(Arc::new(Mutex::new("fake/a".into())));
    app.set_model_choices(vec![
        PickItem::simple("fake/a").with_label("A"),
        PickItem::simple("fake/b").with_label("B"),
        PickItem::simple("fake/c").with_label("C"),
    ]);
    let _ = app.apply(InputAction::OpenModelPicker);
    app.dispatch_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));

    tx.send(vec![
        PickItem::simple("fake/c").with_label("C"),
        PickItem::simple("fake/a").with_label("A"),
        PickItem::simple("fake/b").with_label("B"),
    ])
    .unwrap();
    assert!(app.drain_model_choices());

    let values = app.ivy_values();
    assert_eq!(values, ["fake/c", "fake/a", "fake/b"]);
    assert_eq!(app.ivy_selected_value().as_deref(), Some("fake/b"));
}

#[test]
fn a_removed_model_falls_back_to_the_current_model_with_a_notice() {
    let mut app = defaults_app();
    let (tx, rx) = mpsc::channel();
    app.set_model_choices_source(rx);
    app.set_status_model(Arc::new(Mutex::new("fake/a".into())));
    app.set_model_choices(vec![
        PickItem::simple("fake/a").with_label("A"),
        PickItem::simple("fake/b").with_label("B"),
        PickItem::simple("fake/c").with_label("C"),
    ]);
    let _ = app.apply(InputAction::OpenModelPicker);
    app.dispatch_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));

    tx.send(vec![
        PickItem::simple("fake/a").with_label("A"),
        PickItem::simple("fake/c").with_label("C"),
    ])
    .unwrap();
    assert!(app.drain_model_choices());

    let values = app.ivy_values();
    assert_eq!(values, ["fake/a", "fake/c"]);
    assert_eq!(app.ivy_selected_value().as_deref(), Some("fake/a"));
    let notice = last_notification(&app);
    assert!(notice.text.contains("is no longer listed"), "{notice:?}");
}

#[test]
fn an_empty_model_refresh_keeps_the_picker_list() {
    let mut app = defaults_app();
    let (tx, rx) = mpsc::channel();
    app.set_model_choices_source(rx);
    app.set_model_choices(vec![
        PickItem::simple("fake/a").with_label("A"),
        PickItem::simple("fake/b").with_label("B"),
    ]);
    let _ = app.apply(InputAction::OpenModelPicker);

    tx.send(Vec::new()).unwrap();
    assert!(!app.drain_model_choices());

    assert_eq!(app.model_choices.len(), 2);
    assert_eq!(app.ivy_selected_value().as_deref(), Some("fake/a"));
}

#[test]
fn model_picker_keeps_host_badges_without_live_model_state() {
    let mut app = defaults_app();
    app.set_model_choices(vec![PickItem::simple("fake/m").with_badge('*')]);
    let _ = app.apply(InputAction::OpenModelPicker);
    let rows = rendered(&mut app, 120, 24);
    assert!(
        rows.iter().any(|row| row.contains(" * fake/m")),
        "{rows:#?}"
    );
}

#[test]
fn session_picker_keeps_grouped_newest_first_order() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    app.set_session_lister(Box::new(|_| {
        vec![
            PickItem::simple("new")
                .with_label("z new")
                .with_group("today"),
            PickItem::simple("old")
                .with_label("a old")
                .with_group("yesterday"),
        ]
    }));

    app.open_session_picker(false);

    assert_eq!(app.ivy_values(), ["new", "old"]);
}

#[test]
fn the_session_picker_does_not_offer_multi_select() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    app.set_session_lister(Box::new(|_| {
        vec![PickItem::simple("one"), PickItem::simple("two")]
    }));

    app.open_session_picker(false);
    assert!(!app.ivy.as_ref().unwrap().multi_select());

    app.dispatch_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    let panel = app.ivy.as_ref().unwrap();
    assert!(panel.marked_ids().is_empty());
    assert_eq!(panel.selected_index(), 0);
}

#[test]
fn session_picker_defaults_to_cwd_and_ctrl_a_toggles_all() {
    let buffer = shared_buffer();
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    // cwd scope -> only "here"; all scope -> "here" + "elsewhere".
    app.set_session_lister(Box::new(|all| {
        if all {
            vec![PickItem::simple("here"), PickItem::simple("elsewhere")]
        } else {
            vec![PickItem::simple("here")]
        }
    }));

    app.session_scope_all = false;
    app.open_session_picker(false);
    assert_eq!(app.ivy_surface, Some(IvySurface::Session));
    // cwd scope: Enter resolves the only cwd session.
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    match rx.recv_timeout(Duration::from_millis(100)).unwrap() {
        RunRequest::ResumeSession(p) => assert_eq!(p, std::path::PathBuf::from("here")),
        other => panic!("expected ResumeSession(here), got {other:?}"),
    }

    // Reopen, toggle to all dirs with Ctrl+A, pick the 2nd row.
    app.session_scope_all = false;
    app.open_session_picker(false);
    assert!(app.dispatch_key(ctrl('a')).is_none());
    assert!(app.session_scope_all, "Ctrl+A switched to all dirs");
    let elsewhere = app
        .ivy_values()
        .iter()
        .position(|value| value == "elsewhere")
        .expect("the wider scope lists the other project");
    app.ivy.as_mut().unwrap().select_index(elsewhere);
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    match rx.recv_timeout(Duration::from_millis(100)).unwrap() {
        RunRequest::ResumeSession(p) => {
            assert_eq!(p, std::path::PathBuf::from("elsewhere"));
        }
        other => panic!("expected ResumeSession(elsewhere), got {other:?}"),
    }
    // Toggle back to cwd-only.
    app.session_scope_all = false;
    app.open_session_picker(false);
    assert!(app.dispatch_key(ctrl('a')).is_none());
    assert!(app.session_scope_all);
    assert!(app.dispatch_key(ctrl('a')).is_none());
    assert!(!app.session_scope_all, "Ctrl+A toggles back");
}

#[test]
fn the_session_action_menu_disables_open_in_new_agent() {
    let buffer = shared_buffer();
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    app.set_session_lister(Box::new(|_| vec![PickItem::simple("here")]));
    app.open_session_picker(false);

    app.dispatch_key(alt('o'));
    let index = app
        .ivy
        .as_ref()
        .and_then(|panel| panel.menu())
        .and_then(|menu| {
            menu.actions()
                .iter()
                .position(|action| action.label == "Open in new agent")
        })
        .expect("the session menu lists open in new agent");
    for _ in 0..index {
        app.dispatch_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    assert!(app.ivy_open(), "the band stays open on a disabled action");
    assert!(
        app.ivy.as_ref().and_then(|panel| panel.menu()).is_some(),
        "the menu stays open on a disabled action"
    );
    assert!(
        matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "a disabled action sends no request"
    );
    assert!(
        !flash_text(&app).contains("not available here"),
        "a disabled action shows no unavailable notice"
    );

    app.dispatch_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.dispatch_key(alt('o'));
    app.dispatch_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    match rx.try_recv() {
        Ok(RunRequest::ForkSessionFile(path)) => {
            assert_eq!(path, std::path::PathBuf::from("here"));
        }
        other => panic!("expected ForkSessionFile(here), got {other:?}"),
    }
}

/// A rewindable prompt with entry id `at` and one text block.
fn past_prompt(at: &str, text: &str) -> kage_core::protocol::PastPrompt {
    kage_core::protocol::PastPrompt {
        at: at.to_owned(),
        prompt: vec![kage_core::Content::Text {
            text: text.to_owned(),
        }],
        files: Vec::new(),
    }
}

#[test]
fn the_rewind_picker_lists_oldest_first_and_starts_on_the_newest() {
    let (mut app, rx, events) = app_with_events();
    feed(
        &mut app,
        &events,
        vec![
            kage_core::protocol::HostEvent::PromptList {
                prompts: vec![
                    past_prompt("11111111111111111111111111", "round 0"),
                    past_prompt("22222222222222222222222222", "round 1\nmore detail"),
                ],
            }
            .into(),
        ],
    );
    assert_eq!(app.ivy_surface, Some(IvySurface::Rewind));
    // Oldest row first, and a multi-line prompt renders as its first
    // line only.
    let rows = rendered(&mut app, 60, 30);
    let first = rows.iter().position(|r| r.contains("round 0"));
    let second = rows.iter().position(|r| r.contains("round 1"));
    assert!(
        first.is_some_and(|f| second.is_some_and(|s| f < s)),
        "oldest first: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|r| r.contains("round 1") && !r.contains("more detail")),
        "{rows:?}"
    );
    // The selection starts on the newest prompt, so enter drops it.
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.ivy_surface, Some(IvySurface::RewindChoice));
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    match rx.recv_timeout(Duration::from_millis(100)).unwrap() {
        RunRequest::Rewind { at, what, .. } => {
            assert_eq!(at, "22222222222222222222222222");
            assert_eq!(what, RewindWhat::Conversation, "no files changed");
        }
        other => panic!("expected Rewind, got {other:?}"),
    }
}

#[test]
fn a_rewind_offers_the_files_and_asks_about_the_ones_changed_since() {
    let (mut app, rx, events) = app_with_events();
    let mut first = past_prompt("1", "fix the parser");
    first.files = vec!["src/parser.rs".to_owned()];
    let mut second = past_prompt("2", "add a test");
    second.files = vec!["src/parser.rs".to_owned(), "src/tests.rs".to_owned()];
    let list = HostEvent::PromptList {
        prompts: vec![first, second],
    };
    feed(&mut app, &events, vec![list.into()]);
    app.dispatch_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let rows = rendered(&mut app, 90, 30);
    let row = |label: &str| rows.iter().find(|row| row.contains(label)).unwrap();
    assert!(row("Conversation and Files").contains("drops 2 prompts, puts back 2 files"));
    assert!(row("Conversation Only").contains("leaves the files"));
    row("Files Only");
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let asked = RunRequest::Rewind {
        at: "1".to_owned(),
        what: RewindWhat::Both,
        changed: ChangedFiles::Ask,
    };
    let sent = rx.recv_timeout(Duration::from_millis(100)).unwrap();
    assert_eq!(sent, asked);

    let asks = HostEvent::RewindAsks {
        at: "1".to_owned(),
        conversation: true,
        changed: vec!["src/tests.rs".to_owned()],
    };
    feed(&mut app, &events, vec![asks.into()]);
    let rows = rendered(&mut app, 90, 30);
    assert!(rows.iter().any(|row| row.contains("tests.rs")), "{rows:?}");
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let kept = RunRequest::Rewind {
        at: "1".to_owned(),
        what: RewindWhat::Both,
        changed: ChangedFiles::Keep,
    };
    let sent = rx.recv_timeout(Duration::from_millis(100)).unwrap();
    assert_eq!(sent, kept);
}

#[test]
fn reopening_the_rewind_picker_starts_on_the_newest_prompt() {
    let (mut app, rx, events) = app_with_events();
    let list = |count: usize| kage_core::protocol::HostEvent::PromptList {
        prompts: (1..=count)
            .map(|n| past_prompt(&format!("{n}").repeat(26), &format!("round {n}")))
            .collect(),
    };
    feed(&mut app, &events, vec![list(2).into()]);
    app.dispatch_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    app.dispatch_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!app.ivy_open());

    feed(&mut app, &events, vec![list(3).into()]);
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let confirm = rendered(&mut app, 100, 30);
    assert!(
        confirm.iter().any(|row| row.contains("round 3")),
        "the choice names the target: {confirm:?}"
    );
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    match rx.recv_timeout(Duration::from_millis(100)).unwrap() {
        RunRequest::Rewind { at, .. } => assert_eq!(at, "3".repeat(26)),
        other => panic!("expected Rewind, got {other:?}"),
    }
}

#[test]
fn a_long_rewind_list_opens_scrolled_to_the_newest() {
    let (mut app, _rx, events) = app_with_events();
    let prompts: Vec<_> = (0..30)
        .map(|i| {
            past_prompt(
                &format!("{i:026}"),
                &format!("turn {i} of the long session"),
            )
        })
        .collect();
    feed(
        &mut app,
        &events,
        vec![kage_core::protocol::HostEvent::PromptList { prompts }.into()],
    );
    assert_eq!(app.ivy_surface, Some(IvySurface::Rewind));
    let rows = rendered(&mut app, 60, 30);
    assert!(
        rows.iter().any(|r| r.contains("turn 29")),
        "the newest row is on screen: {rows:?}"
    );
    assert!(
        !rows.iter().any(|r| r.contains("turn 0 of")),
        "the oldest row is scrolled off: {rows:?}"
    );
}

#[test]
fn an_empty_prompt_list_never_opens_the_picker() {
    let (mut app, _rx, events) = app_with_events();
    feed(
        &mut app,
        &events,
        vec![
            kage_core::protocol::HostEvent::PromptList {
                prompts: Vec::new(),
            }
            .into(),
        ],
    );
    assert_eq!(app.ivy_surface, None);
}

#[test]
fn a_directory_without_sessions_opens_its_own_empty_scope() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    app.set_session_lister(Box::new(|all| {
        if all {
            vec![PickItem::simple("elsewhere")]
        } else {
            Vec::new()
        }
    }));
    let _ = app.apply(InputAction::OpenSessionPicker);
    assert_eq!(app.ivy_surface, Some(IvySurface::Session));
    assert!(
        !app.session_scope_all,
        "other projects stay out of this list"
    );
    assert!(app.dispatch_key(ctrl('a')).is_none());
    assert!(app.session_scope_all, "Ctrl+A still reaches them");

    app.close_ivy();
    app.ivy_surface = None;
    app.set_session_lister(Box::new(|_| Vec::new()));
    let _ = app.apply(InputAction::OpenSessionPicker);
    assert_eq!(app.ivy_surface, None, "nothing anywhere opens nothing");
}

#[test]
fn paste_routes_to_the_active_overlay() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);

    // Cmdline open: the paste lands in the command line.
    app.cmdline = Some(CommandLine::new());
    app.handle_paste("theme ");
    assert_eq!(app.cmdline.as_ref().unwrap().text(), "theme ");
    app.cmdline = None;

    // A modal without a text field swallows the paste instead of
    // letting it fall through to the hidden main input.
    app.session_tree = Some(SessionTreeOverlay::new(Vec::new()));
    app.handle_paste("leak");
    assert_eq!(app.input().text(), "");
    app.session_tree = None;

    // Search line open: the paste lands there.
    let (tx2, _rx2) = mpsc::channel();
    let mut app2 = app_with_defaults(shared_buffer(), tx2);
    app2.search_line = Some(CommandLine::new());
    app2.handle_paste("pat");
    assert_eq!(app2.search_line.as_ref().unwrap().text(), "pat");

    // Nothing open: the main input receives it verbatim.
    app.handle_paste("plain");
    assert_eq!(app.input().text(), "plain");
}

#[test]
fn paste_inference_only_runs_for_the_main_composer() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    let dir = tempfile::tempdir().unwrap();
    let png = dir.path().join("shot.png");
    std::fs::write(&png, [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1]).unwrap();
    let path = png.to_string_lossy().into_owned();

    app.cmdline = Some(CommandLine::new());
    app.handle_paste(&path);
    assert!(
        !app.cmdline.as_ref().unwrap().text().is_empty(),
        "the command line receives the path as text"
    );
    assert!(app.input.attached().is_empty(), "no hidden attachment");
    app.cmdline = None;

    app.search_line = Some(CommandLine::new());
    app.handle_paste(&path);
    assert!(!app.search_line.as_ref().unwrap().text().is_empty());
    assert!(app.input.attached().is_empty(), "no hidden attachment");
    app.search_line = None;

    app.plugin_overlay = Some(Box::new(crate::overlay::ConfirmOverlay::new("", "")));
    app.handle_paste(&path);
    assert!(app.input.attached().is_empty(), "no hidden attachment");
    app.plugin_overlay = None;

    app.open_help();
    app.handle_paste(&path);
    assert!(app.input.attached().is_empty(), "no hidden attachment");
    app.help_overlay = None;

    app.handle_paste("   ");
    assert_eq!(
        app.input.text(),
        "   ",
        "whitespace is prompt text, not an empty clipboard paste"
    );

    app.handle_paste(&path);
    assert_eq!(
        app.input.attached().len(),
        1,
        "the main composer still attaches an image path"
    );
}

#[test]
fn f3_opens_the_jump_picker_and_resolve_focuses_the_block() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    {
        let mut buf = app.buffer.lock().unwrap();
        buf.push_user("find me");
        buf.begin_assistant();
        buf.append_assistant_delta("answer");
    }

    app.dispatch_key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE));
    assert_eq!(app.ivy_surface, Some(IvySurface::Jump));

    // Rows are newest-first: row 0 is the latest block (the
    // assistant reply at buffer index 1).
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!app.ivy_open(), "band closed on resolve");
    assert_eq!(app.buffer.lock().unwrap().effective_focus(), Some(1));
}

#[test]
fn jump_picker_lists_the_newest_target_first() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    {
        let mut buf = app.buffer.lock().unwrap();
        buf.push_user("aaa oldest");
        buf.begin_assistant();
        buf.append_assistant_delta("middle");
        buf.push_user("zzz newest");
    }
    app.open_jump_picker();
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.buffer.lock().unwrap().effective_focus(), Some(2));
}

#[test]
fn the_jump_action_menu_copies_the_block_text() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    {
        let mut buf = app.buffer.lock().unwrap();
        buf.push_user("hello");
    }
    app.open_jump_picker();
    app.dispatch_key(alt('o'));
    app.dispatch_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!app.ivy_open());
    let notice = last_notification(&app);
    assert_eq!(notice.text, "Copied 5 characters", "{notice:?}");
}

#[test]
fn model_picker_with_no_models_explains_how_to_connect() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    let _ = app.apply(InputAction::OpenModelPicker);
    assert!(!app.ivy_open());
    assert!(
        flash_text(&app).contains("Run /login"),
        "empty model list must explain itself"
    );
}

/// Opens one overlay on an App.
type OpenOverlay = fn(&mut App);

#[test]
fn idle_ctrl_c_closes_each_overlay_and_the_footer_names_its_keys() {
    let (mut app, rx, _events) = app_with_events();
    app.set_editor_modeless(true);
    app.set_model_choices(vec![PickItem::simple("fake:m").with_label("Fake")]);
    app.set_session_lister(Box::new(|_| vec![PickItem::simple("/tmp/s.jsonl")]));
    app.set_session_tree_source(Box::new(|| {
        vec![crate::overlay::SessionNode {
            id: "s".into(),
            path: "/tmp/s.jsonl".into(),
            label: "work".into(),
            ..Default::default()
        }]
    }));
    let open: [(OpenOverlay, &str); 5] = [
        (
            |app| {
                app.handle_key(ctrl('p'));
            },
            "type to filter \u{b7} enter to switch \u{b7} esc to dismiss",
        ),
        (
            |app| {
                app.handle_key(ctrl('s'));
            },
            "type to filter \u{b7} enter to resume \u{b7} esc to dismiss",
        ),
        (
            App::open_settings,
            "left/right to change \u{b7} enter to save \u{b7} esc to cancel",
        ),
        (
            App::open_session_tree,
            "enter to resume \u{b7} f to fork \u{b7} d to delete \u{b7} esc to close",
        ),
        (App::open_help, "up/down to scroll \u{b7} esc to close"),
    ];
    for (open, hint) in open {
        open(&mut app);
        assert!(app.keyboard_modal_open(), "{hint}");
        assert_eq!(app.footer_hint(), hint);
        app.handle_key(ctrl('c'));
        assert!(!app.keyboard_modal_open(), "ctrl+c closes: {hint}");
    }
    assert!(app.escalation.is_none(), "closing never arms quit");
    assert!(rx_idle(&rx), "idle, nothing is cancelled");
}

#[test]
fn the_session_picker_and_tree_mark_the_session_on_screen() {
    let (mut app, _rx, events) = app_with_events();
    let current = kage_core::SessionId::new();
    let other = kage_core::SessionId::new();
    send_to(
        &mut app,
        &events,
        current,
        vec![
            kage_core::protocol::HostEvent::SessionChanged {
                path: format!("/tmp/{current}.jsonl").into(),
                title: None,
                timeline: Vec::new(),
                compacted_agents: Vec::new(),
            }
            .into(),
        ],
    );
    let paths = [current, other].map(|id| format!("/tmp/{id}.jsonl"));
    let listed = paths.clone();
    app.set_session_lister(Box::new(move |_| {
        listed.iter().map(|p| PickItem::simple(p.clone())).collect()
    }));
    app.set_session_tree_source(Box::new(move || {
        [current, other]
            .map(|id| crate::overlay::SessionNode {
                id: id.to_string(),
                path: format!("/tmp/{id}.jsonl"),
                label: id.to_string(),
                ..Default::default()
            })
            .to_vec()
    }));
    app.open_session_picker(false);
    let rows = rendered(&mut app, 120, 24);
    let marked: Vec<&String> = rows.iter().filter(|r| r.contains(" * ")).collect();
    assert_eq!(marked.len(), 1, "{rows:#?}");
    assert!(marked[0].contains(&paths[0]), "{rows:#?}");
    app.close_ivy();
    app.open_session_tree();
    let rows = rendered(&mut app, 120, 24);
    let marked: Vec<&String> = rows.iter().filter(|r| r.contains("* ")).collect();
    assert_eq!(marked.len(), 1, "{rows:#?}");
    assert!(marked[0].contains(&current.to_string()), "{rows:#?}");
}

#[test]
fn reopening_the_model_picker_selects_the_active_model() {
    let mut app = defaults_app();
    app.set_status_model(Arc::new(Mutex::new("fake/a".into())));
    app.set_model_choices(vec![
        PickItem::simple("fake/a").with_label("A"),
        PickItem::simple("fake/b").with_label("B"),
        PickItem::simple("fake/c").with_label("C"),
    ]);
    let _ = app.apply(InputAction::OpenModelPicker);
    app.dispatch_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(app.ivy_selected_value().as_deref(), Some("fake/b"));
    app.dispatch_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!app.ivy_open());
    let _ = app.apply(InputAction::OpenModelPicker);
    assert_eq!(app.ivy_selected_value().as_deref(), Some("fake/a"));
}

#[test]
fn a_model_refresh_without_a_match_selects_the_first_row() {
    let mut app = defaults_app();
    let (tx, rx) = mpsc::channel();
    app.set_model_choices_source(rx);
    app.set_status_model(Arc::new(Mutex::new("fake/default".into())));
    app.set_model_choices(vec![
        PickItem::simple("fake/a").with_label("A"),
        PickItem::simple("fake/b").with_label("B"),
        PickItem::simple("fake/c").with_label("C"),
    ]);
    let _ = app.apply(InputAction::OpenModelPicker);
    app.dispatch_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.dispatch_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(app.ivy_selected_value().as_deref(), Some("fake/c"));
    tx.send(vec![
        PickItem::simple("fake/x").with_label("X"),
        PickItem::simple("fake/y").with_label("Y"),
        PickItem::simple("fake/z").with_label("Z"),
    ])
    .unwrap();
    assert!(app.drain_model_choices());
    assert_eq!(app.ivy_selected_value().as_deref(), Some("fake/x"));
    let notice = last_notification(&app);
    assert!(notice.text.contains("the first model"), "{notice:?}");
}

#[test]
fn a_model_refresh_falls_back_to_a_canonical_match() {
    let mut app = defaults_app();
    let (tx, rx) = mpsc::channel();
    app.set_model_choices_source(rx);
    app.set_status_model(Arc::new(Mutex::new("fake/default".into())));
    app.set_model_choices(vec![
        PickItem::simple("fake/a").with_label("A"),
        PickItem::simple("fake/b").with_label("B"),
    ]);
    let _ = app.apply(InputAction::OpenModelPicker);
    tx.send(vec![
        PickItem::simple("fake/x").with_label("X"),
        PickItem::simple("fake:default").with_label("D"),
    ])
    .unwrap();
    assert!(app.drain_model_choices());
    assert_eq!(app.ivy_selected_value().as_deref(), Some("fake:default"));
}

#[test]
fn reopening_the_rewind_picker_restores_the_selection() {
    let (mut app, _rx, events) = app_with_events();
    let prompts = vec![
        past_prompt("11111111111111111111111111", "round 0"),
        past_prompt("22222222222222222222222222", "round 1"),
        past_prompt("33333333333333333333333333", "round 2"),
    ];
    feed(
        &mut app,
        &events,
        vec![
            kage_core::protocol::HostEvent::PromptList {
                prompts: prompts.clone(),
            }
            .into(),
        ],
    );
    app.dispatch_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    let selected = app.ivy_selected_value();
    assert_eq!(selected.as_deref(), Some("22222222222222222222222222"));
    app.dispatch_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!app.ivy_open());
    feed(
        &mut app,
        &events,
        vec![kage_core::protocol::HostEvent::PromptList { prompts }.into()],
    );
    assert_eq!(app.ivy_selected_value(), selected);
}

#[test]
fn the_palette_runs_commands_and_actions_and_shows_their_keys() {
    let (mut app, _rx, _buffer) = app_with_keys(&[(
        kage_core::keymap::Mode::Global,
        "<M-u>",
        Some(Rhs::Command("usage".into())),
    )]);
    let pick = |app: &mut App, query: &str| {
        app.dispatch_key(code(KeyCode::F(2)));
        for c in query.chars() {
            app.dispatch_key(key(c));
        }
        let row = app.ivy.as_ref().unwrap().selected_candidate().cloned();
        (row.unwrap(), app.dispatch_key(code(KeyCode::Enter)))
    };
    let (row, exit) = pick(&mut app, "/usage");
    assert_eq!(row.right.as_deref(), Some("alt+u"));
    assert_eq!(exit, None);
    assert_eq!(app.ivy_surface, Some(IvySurface::Usage));
    app.close_ivy();

    let (row, _) = pick(&mut app, "keyboard reference");
    assert!(row.label.contains("keyboard reference"), "{}", row.label);
    assert!(app.help_overlay.take().is_some());

    let (_, exit) = pick(&mut app, "/quit");
    assert_eq!(exit, Some(AppExit::Quit));
}

#[test]
fn the_open_palette_follows_the_commands_of_the_packages() {
    let (mut app, _rx, _buffer) = app_with_config(&[]);
    let greet = PluginCommand {
        name: "greet".into(),
        aliases: vec!["demo.greet".into()],
        is_override: false,
        description: "say hello".into(),
        args: vec![crate::command::OwnedArgSpec::Text {
            name: "who".into(),
            optional: false,
            hint: "<who>".into(),
        }],
    };
    let listed = |app: &App| {
        let mut rows = app.ivy.as_ref().unwrap().visible().iter();
        rows.any(|row| row.label.starts_with("/greet "))
    };
    app.dispatch_key(code(KeyCode::F(2)));
    for c in "/greet".chars() {
        app.dispatch_key(key(c));
    }
    assert!(!listed(&app));
    app.set_plugin_commands(vec![greet.clone()]);
    assert!(listed(&app));
    app.set_plugin_commands(Vec::new());
    assert!(!listed(&app));
    app.set_plugin_commands(vec![greet]);
    app.dispatch_key(key(' '));
    app.dispatch_key(code(KeyCode::Enter));
    assert_eq!(app.input().text(), "/greet ");
}

#[test]
fn ctrl_r_finds_an_earlier_prompt_and_leaves_the_draft_on_cancel() {
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(shared_buffer(), tx);
    app.set_history(
        [
            "fix the retry test",
            "write the docs",
            "fix the build",
            "a test of retries",
        ]
        .map(str::to_owned)
        .to_vec(),
    );
    app.input.paste("half a draft");
    let ctrl_r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
    let open_and_type = |app: &mut App, text: &str| {
        app.dispatch_key(ctrl_r);
        assert_eq!(app.ivy_surface, Some(IvySurface::History));
        for c in text.chars() {
            app.dispatch_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
    };
    open_and_type(&mut app, "fix");
    app.dispatch_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.input.text(), "half a draft");

    open_and_type(&mut app, "no such words");
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.input.text(), "half a draft");
    app.dispatch_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    open_and_type(&mut app, "test fix");
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!app.ivy_open());
    assert_eq!(app.input.text(), "fix the retry test");
    app.dispatch_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL));
    assert_eq!(app.input.text(), "half a draft");
}
