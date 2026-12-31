//! The status bar, footer hints, slots, the start card, the working row,
//! and themes.

use super::*;

#[test]
fn render_into_paints_status_and_buffer() {
    let buffer = shared_buffer();
    if let Ok(mut buf) = buffer.lock() {
        buf.push_user("hello");
    }
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    let backend = TestBackend::new(40, 8);
    let mut terminal = Terminal::new(backend).unwrap();
    app.render_into(&mut terminal).unwrap();
    let buf = terminal.backend().buffer();
    let mut found_user = false;
    for y in 0..buf.area.height {
        let mut row = String::new();
        for x in 0..buf.area.width {
            row.push_str(buf[(x, y)].symbol());
        }
        // The bubble pads the text with surrounding spaces; the
        // exact prefix glyph is renderer-internal.
        if row.contains(" hello ") {
            found_user = true;
        }
    }
    assert!(found_user);
}

#[test]
fn default_slot_specs_paint_exactly_the_built_in_chrome() {
    let usage = crate::usage::SessionUsage {
        model: "fake:m".into(),
        input_tokens: 1200,
        context_window: 200_000,
        working: true,
        thinking_level: Some(kage_core::ThinkingLevel::High),
        ..crate::usage::SessionUsage::default()
    };
    let frame = |slots: Option<kage_plugin::Slots>| {
        let buffer = shared_buffer();
        lock(&buffer).push_user("hello");
        let (tx, _rx) = mpsc::channel();
        let mut app = app_with_defaults(buffer, tx);
        app.set_status_model(Arc::new(Mutex::new("fake:m".to_owned())));
        app.set_status_session_id("01abcdef".to_owned());
        let shared = crate::usage::shared_session_usage();
        *lock(&shared) = usage.clone();
        app.set_session_usage(shared);
        if let Some(slots) = slots {
            app.set_slots(slots);
        }
        render_app(&mut app).backend().buffer().clone()
    };
    let rt = kage_plugin::PluginRuntime::builder().build();
    let (from_specs, built_in) = loop {
        let tick = crate::view::animation_frame();
        let pair = (frame(Some(rt.slots())), frame(None));
        if tick == crate::view::animation_frame() {
            break pair;
        }
    };
    assert_eq!(from_specs, built_in);
}

#[test]
fn a_start_spec_paints_on_an_empty_buffer_only() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    let mut specs = kage_plugin::SlotSpecs::default();
    specs.set_spec(
        kage_plugin::SlotName::Start,
        Some(Arc::new(kage_plugin::SlotSpec {
            lines: vec![kage_plugin::SlotItem::Text(kage_plugin::ChromeSpan {
                text: "HELLO START".into(),
                ..kage_plugin::ChromeSpan::default()
            })],
            ..kage_plugin::SlotSpec::default()
        })),
    );
    app.set_slots(specs.into());
    let rows = snapshot_rows(&render_app(&mut app));
    assert!(rows.iter().any(|r| r.contains("HELLO START")), "{rows:?}");
    lock(&buffer).push_user("hi");
    let rows = snapshot_rows(&render_app(&mut app));
    assert!(!rows.iter().any(|r| r.contains("HELLO START")), "{rows:?}");
}

#[test]
fn the_footer_hint_follows_the_editor_state() {
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(shared_buffer(), tx);
    app.set_editor_modeless(true);
    let usage = crate::usage::shared_session_usage();
    app.set_session_usage(usage.clone());
    assert_eq!(app.footer_hint(), "? for shortcuts \u{B7} / for commands");
    app.handle_key(key('x'));
    assert_eq!(
        app.footer_hint(),
        "enter to send \u{B7} shift+enter for a newline"
    );
    lock(&usage).working = true;
    assert_eq!(
        app.footer_hint(),
        "enter queues \u{B7} ctrl+x steers now \u{B7} esc to interrupt"
    );
    app.handle_key(code(KeyCode::Backspace));
    assert_eq!(
        app.footer_hint(),
        "tab for after the run \u{B7} esc to interrupt"
    );
    app.set_editor_modeless(false);
    assert_eq!(
        app.footer_hint(),
        "tab for after the run \u{B7} ctrl+c to interrupt"
    );
    app.handle_key(key('x'));
    assert_eq!(
        app.footer_hint(),
        "enter queues \u{B7} ctrl+x steers now \u{B7} ctrl+c to interrupt"
    );
    app.handle_key(code(KeyCode::Esc));
    assert_eq!(
        app.footer_hint(),
        "ctrl+c to interrupt \u{B7} i to type \u{B7} ? for shortcuts"
    );
    lock(&usage).working = false;
    app.handle_key(ctrl('c'));
    assert_eq!(app.footer_hint(), "ctrl+c again to quit");
    assert_eq!(app.handle_key(ctrl('c')), Some(AppExit::Quit));
}

#[test]
fn key_label_follows_a_remap_of_the_model_picker() {
    let (mut app, _rx, _buffer) = app_with_config(&[]);
    assert_eq!(app.key_label("OpenModelPicker").as_deref(), Some("ctrl+p"));
    assert_eq!(
        app.key_label("CycleThinkingLevel").as_deref(),
        Some("alt+t")
    );
    let (mut app, _rx, _buffer) = app_with_keys(&[(
        kage_core::keymap::Mode::Global,
        "<M-m>",
        Some(act("OpenModelPicker")),
    )]);
    assert_eq!(app.key_label("OpenModelPicker").as_deref(), Some("alt+m"));
    assert_eq!(app.key_label("NoSuchAction"), None);
}

#[test]
fn the_card_hint_follows_a_remap_of_the_session_picker() {
    let (mut app, _rx, _buffer) = app_with_keys(&[(
        kage_core::keymap::Mode::Global,
        "<M-m>",
        Some(act("OpenSessionPicker")),
    )]);
    app.set_start_info(view::StartInfo {
        sessions: vec![PickItem::simple("s1").with_label("earlier work")],
        ..Default::default()
    });
    let rows = snapshot_rows(&render_app(&mut app));
    let recent = rows.iter().find(|r| r.starts_with("   recent ")).unwrap();
    assert!(recent.ends_with("alt+m to resume"), "{rows:#?}");
}

#[test]
fn start_sessions_are_listed_on_session_changes_only() {
    let (mut app, _rx, events) = app_with_events();
    let listed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls = Arc::clone(&listed);
    app.set_session_lister(Box::new(move |all| {
        assert!(!all);
        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        (0..5).map(|i| PickItem::simple(format!("s{i}"))).collect()
    }));
    let session = |title: &str| PickItem::simple(title).with_label(title);
    app.set_start_info(view::StartInfo {
        sessions: ["a", "b", "c", "d"].map(session).to_vec(),
        ..view::StartInfo::default()
    });
    let sessions = |app: &App| {
        app.start_info
            .as_ref()
            .unwrap()
            .sessions
            .iter()
            .map(|s| s.value.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(sessions(&app), ["a", "b", "c"]);
    let mut terminal = render_app(&mut app);
    app.render_into(&mut terminal).unwrap();
    assert_eq!(listed.load(std::sync::atomic::Ordering::SeqCst), 0);
    events
        .send(envelope(
            kage_core::SessionId::new(),
            1,
            kage_core::protocol::HostEvent::SessionChanged {
                path: "/tmp/s.jsonl".into(),
                title: None,
                timeline: Vec::new(),
                compacted_agents: Vec::new(),
            },
        ))
        .unwrap();
    app.drain_engine_events();
    assert_eq!(listed.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(sessions(&app), ["s0", "s1", "s2"]);
}

#[test]
fn a_session_change_during_the_startup_scan_lists_once_it_is_done() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (mut app, _rx, _events) = app_with_events();
    app.set_session_lister(Box::new(|_| vec![PickItem::simple("fresh")]));
    app.set_start_info(view::StartInfo::default());
    let warmed = Arc::new(AtomicBool::new(false));
    app.set_sessions_warmed(Arc::clone(&warmed));
    let (tx, rx) = mpsc::channel();
    app.set_start_sessions(rx);

    app.on_session_changed();
    assert!(!app.drain_start_sessions(), "the scan is still running");
    assert!(app.start_info.as_ref().unwrap().sessions.is_empty());

    assert!(
        tx.send(vec![PickItem::simple("scanned")]).is_err(),
        "the change is newer than the scan's result, which is dropped"
    );
    warmed.store(true, Ordering::Release);
    assert!(app.drain_start_sessions());
    assert_eq!(app.start_info.as_ref().unwrap().sessions[0].value, "fresh");
    assert!(!app.drain_start_sessions(), "listed once");
}

#[test]
fn the_startup_session_scan_fills_the_start_card_when_it_lands() {
    let (mut app, _rx, _events) = app_with_events();
    let (tx, rx) = mpsc::channel();
    app.set_start_info(view::StartInfo::default());
    app.set_start_sessions(rx);
    assert!(!app.drain_start_sessions(), "nothing delivered yet");
    assert!(app.start_info.as_ref().unwrap().sessions.is_empty());

    tx.send(vec![PickItem::simple("late"), PickItem::simple("newer")])
        .unwrap();
    assert!(app.drain_start_sessions(), "the delivery forces a repaint");
    let values: Vec<_> = app
        .start_info
        .as_ref()
        .unwrap()
        .sessions
        .iter()
        .map(|s| s.value.clone())
        .collect();
    assert_eq!(values, ["late", "newer"]);
    assert!(!app.drain_start_sessions(), "one delivery only");
    assert!(app.start_sessions.is_none());
}

#[test]
fn a_run_shows_its_time_on_the_box_and_moves_nothing() {
    let buffer = shared_buffer();
    lock(&buffer).push_user("hello");
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    app.set_session_usage(crate::usage::shared_session_usage());
    let (events_tx, events_rx) = mpsc::channel();
    app.set_engine_events(events_rx);
    let session = kage_core::SessionId::new();
    let run_event = |seq, event: kage_core::protocol::HostEvent| {
        events_tx.send(envelope(session, seq, event)).unwrap();
    };
    let ended = || kage_core::protocol::HostEvent::RunEnded {
        outcome: kage_core::protocol::RunOutcome::Completed,
    };
    let idle = snapshot_rows(&render_app(&mut app));
    assert!(idle.iter().all(|r| !r.contains("Working")), "{idle:?}");
    run_event(1, kage_core::protocol::HostEvent::RunStarted);
    app.drain_engine_events();
    let rows = snapshot_rows(&render_app(&mut app));
    let edge = idle
        .iter()
        .position(|r| r.starts_with('\u{256d}'))
        .expect("the input box is on screen");
    assert!(
        rows[edge].contains("Working (0s, ctrl+c to interrupt)"),
        "{rows:?}"
    );
    let still: Vec<String> = rows[..edge]
        .iter()
        .map(|r| r.replacen("  \u{2502}", "", 1))
        .collect();
    assert_eq!(still, idle[..edge], "the run moved nothing: {rows:?}");
    app.run_started = Instant::now().checked_sub(Duration::from_secs(14));
    lock(&buffer).push_tool_call(
        "c1",
        "shell",
        serde_json::json!({ "command": "cargo test" }),
    );
    lock(&buffer).set_tool_phase("c1", crate::view::tool_view::ToolPhase::Running);
    let expected = format!(
        "Running ({}s, ctrl+c to interrupt)",
        app.run_started.unwrap().elapsed().as_secs()
    );
    let rows = snapshot_rows(&render_app(&mut app));
    assert!(rows[edge].contains(&expected), "{rows:?}");
    run_event(2, ended());
    run_event(3, kage_core::protocol::HostEvent::RunStarted);
    app.drain_engine_events();
    let rows = snapshot_rows(&render_app(&mut app));
    assert!(
        rows[edge].contains("Working (0s, ctrl+c to interrupt)"),
        "the restarted run starts its clock over: {rows:?}"
    );
    run_event(4, ended());
    app.drain_engine_events();
    let rows = snapshot_rows(&render_app(&mut app));
    assert!(rows.iter().all(|r| !r.contains("to interrupt")), "{rows:?}");
}

#[test]
fn the_palette_follows_the_highlight_table_without_a_turn_boundary() {
    let rt = kage_plugin::PluginRuntime::builder()
        .themes(Arc::new(crate::theme::Themes::new(Vec::new())))
        .build();
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    app.set_highlights(rt.highlights());
    assert_eq!(crate::theme::current().name, "default");

    rt.set_option("theme", OptionValue::Str("kage-dawn".into()))
        .unwrap();
    assert!(app.refresh_highlights());
    assert!(!app.refresh_highlights());
    let dawn = crate::theme::Theme::kage_dawn();
    assert_eq!(crate::theme::current().name, "kage-dawn");
    assert_eq!(crate::theme::current().user_bg, dawn.user_bg);

    lock(&rt.highlights())
        .set(
            "KageUserBubble",
            kage_core::highlight::HlSpec {
                bg: Some("#010203".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(app.refresh_highlights());
    assert_eq!(
        crate::theme::current().user_bg,
        ratatui::style::Color::Rgb(1, 2, 3)
    );
    crate::theme::reset_current_for_tests();
}

#[test]
fn the_theme_list_shows_the_selected_theme_until_it_closes() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("broken.theme.stav"), "colors = 3\n").unwrap();
    let rt = kage_plugin::PluginRuntime::builder()
        .themes(Arc::new(crate::theme::Themes::new(Vec::new())))
        .build();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(shared_buffer(), tx);
    app.set_highlights(rt.highlights());
    app.set_theme_dirs(vec![dir.path().to_path_buf()]);
    let shown = |app: &mut App| {
        app.preview_selected_theme();
        crate::theme::current().name.clone()
    };

    app.run_theme_command("");
    assert_eq!(shown(&mut app), "default");
    app.dispatch_ivy_key(KeyEvent::from(KeyCode::Down));
    app.dispatch_ivy_key(KeyEvent::from(KeyCode::Down));
    assert_eq!(shown(&mut app), "kage-dawn");
    for c in "broken".chars() {
        app.dispatch_ivy_key(KeyEvent::from(KeyCode::Char(c)));
    }
    assert_eq!(shown(&mut app), "default", "a theme that does not load");
    for _ in "broken".chars() {
        app.dispatch_ivy_key(KeyEvent::from(KeyCode::Backspace));
    }
    app.dispatch_ivy_key(KeyEvent::from(KeyCode::Down));
    assert_ne!(shown(&mut app), "default");
    app.dispatch_ivy_key(KeyEvent::from(KeyCode::Esc));
    assert_eq!(shown(&mut app), "default");
    crate::theme::reset_current_for_tests();
}

#[test]
fn draw_snapshot_is_reused_while_the_buffer_is_unchanged() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);

    // First take: no resident snapshot yet, so this is a fresh clone.
    let (snap, version) = app.take_draw_snapshot();
    app.park_draw_snapshot(snap, version);

    // Unchanged version: the parked snapshot comes back at the same
    // version, ready to redraw verbatim.
    let (snap2, version2) = app.take_draw_snapshot();
    assert_eq!(version, version2, "nothing mutated between takes");
    app.park_draw_snapshot(snap2, version2);

    // A mutation bumps the version and forces a fresh clone.
    app.buffer.lock().unwrap().push_user("bump");
    let (_, version3) = app.take_draw_snapshot();
    assert_ne!(version2, version3, "mutation invalidates the snapshot");
}

#[test]
fn the_footer_hint_names_the_keys_of_the_open_overlay() {
    let mut app = defaults_app();
    app.set_editor_modeless(true);
    app.apply(InputAction::BeginCommand);
    assert_eq!(
        app.footer_hint(),
        "tab to complete \u{B7} enter to run \u{B7} esc to close"
    );
    app.handle_key(code(KeyCode::Esc));
    assert!(app.cmdline.is_none());
    app.handle_key(key('?'));
    assert_eq!(app.footer_hint(), "up/down to scroll \u{B7} esc to close");
    app.handle_key(code(KeyCode::Esc));
    assert!(app.help_overlay.is_none());
    app.handle_key(key('!'));
    assert_eq!(app.footer_hint(), "backspace to leave shell mode");
    type_str(&mut app, "ls");
    assert_eq!(app.footer_hint(), "enter to run the command");
}

#[test]
fn the_box_keeps_the_mode_and_the_context_at_60_columns() {
    let (mut app, _rx, _events) = app_with_events();
    app.set_editor_modeless(true);
    app.set_model_choices(vec![PickItem::simple("fake:m").with_label("Fake")]);
    {
        let mut usage = lock(app.session_usage.as_ref().unwrap());
        usage.model = "fake:m".into();
        usage.input_tokens = 14_000;
        usage.current_context = 24_000;
        usage.context_window = 200_000;
        usage.permission_mode = Some(kage_core::permissions::PermissionMode::Ask);
    }
    let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let mut rows = snapshot_rows(&terminal);
    let facts = rows.pop().unwrap();
    let top = rows.pop().unwrap();
    assert!(
        top.starts_with("\u{2570}\u{2500} Ask First \u{2501}"),
        "{top:?}"
    );
    assert!(
        top.ends_with(" Fake \u{b7} 12% of 200k \u{2500}\u{256f}"),
        "{top:?}"
    );
    assert!(facts.ends_with("in 14k out 0"), "{facts:?}");
}

#[test]
fn the_working_row_names_the_verb_and_leaves_the_command_to_the_call_row() {
    let buffer = shared_buffer();
    lock(&buffer).push_user("hello");
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    app.set_editor_modeless(true);
    app.run_started = Instant::now().checked_sub(Duration::from_secs(2));
    let command = "for i in 1 2 3 4 5 6 7 8 9 10; do echo $i; sleep 1; done; echo all done";
    lock(&buffer).push_tool_call("c1", "shell", serde_json::json!({ "command": command }));
    lock(&buffer).set_tool_phase("c1", crate::view::tool_view::ToolPhase::Running);
    let secs = app.run_started.unwrap().elapsed().as_secs();
    let label = app.activity_label(&lock(&buffer), 80).unwrap();
    assert_eq!(label, format!("Running ({secs}s, esc to interrupt)"));
}

#[test]
fn a_running_compaction_names_the_turns_it_is_summarizing() {
    let buffer = shared_buffer();
    lock(&buffer).push_user("hello");
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    app.set_editor_modeless(true);
    app.run_started = Instant::now().checked_sub(Duration::from_secs(2));
    app.compacting = Some((12, 4));
    let secs = app.run_started.unwrap().elapsed().as_secs();
    let label = app.activity_label(&lock(&buffer), 80).unwrap();
    assert!(
        label.starts_with(&format!("Compacting 12 turns ({secs}s")),
        "{label}"
    );
    app.compacting = Some((1, 4));
    let label = app.activity_label(&lock(&buffer), 80).unwrap();
    assert!(label.starts_with("Compacting 1 turn ("), "{label}");
}

#[test]
fn a_long_start_tip_wraps_instead_of_clipping() {
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(shared_buffer(), tx);
    let mut specs = kage_plugin::SlotSpecs::default();
    specs.set_spec(
        kage_plugin::SlotName::Start,
        Some(Arc::new(kage_plugin::SlotSpec {
            lines: vec![kage_plugin::SlotItem::Text(kage_plugin::ChromeSpan {
                text: "Tip: one two three four five six seven eight nine".into(),
                ..kage_plugin::ChromeSpan::default()
            })],
            ..kage_plugin::SlotSpec::default()
        })),
    );
    app.set_slots(specs.into());
    let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let rows = snapshot_rows(&terminal);
    assert!(
        rows.iter()
            .any(|r| r == "   Tip: one two three four five six"),
        "{rows:#?}"
    );
    assert!(rows.iter().any(|r| r == "   seven eight nine"), "{rows:#?}");
}

#[test]
fn a_theme_switch_repaints_existing_notice_rows() {
    let rt = kage_plugin::PluginRuntime::builder()
        .themes(Arc::new(crate::theme::Themes::new(Vec::new())))
        .build();
    let buffer = shared_buffer();
    lock(&buffer).push_custom("kage:notify", "Interrupted", false);
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    app.set_highlights(rt.highlights());
    let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
    let notice_fg = |terminal: &Terminal<TestBackend>| {
        let buf = terminal.backend().buffer();
        let row = (0..buf.area.height)
            .find(|&y| snapshot_rows(terminal)[usize::from(y)].contains("Interrupted"))
            .expect("notice row");
        let x = (0..buf.area.width)
            .find(|&x| buf[(x, row)].symbol() == "I")
            .expect("notice text");
        buf[(x, row)].fg
    };
    app.render_into(&mut terminal).unwrap();
    assert_eq!(notice_fg(&terminal), crate::theme::current().muted_fg);

    rt.set_option("theme", OptionValue::Str("kage-dawn".into()))
        .unwrap();
    assert!(app.refresh_highlights());
    app.render_into(&mut terminal).unwrap();
    let dawn = crate::theme::current().muted_fg;
    crate::theme::reset_current_for_tests();
    assert_ne!(dawn, crate::theme::Theme::default().muted_fg);
    assert_eq!(notice_fg(&terminal), dawn);
}

#[test]
fn without_truecolor_no_frame_cell_keeps_a_24_bit_color() {
    use ratatui::style::Color;
    let buffer = shared_buffer();
    {
        let mut buf = lock(&buffer);
        buf.push_user("hello");
        buf.append_assistant_delta("a reply with `code`");
        buf.finish_streaming();
        buf.push_custom("kage:error", "boom", false);
    }
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
    let colors = |terminal: &Terminal<TestBackend>| {
        let cells = &terminal.backend().buffer().content;
        cells
            .iter()
            .flat_map(|c| [c.fg, c.bg])
            .collect::<Vec<Color>>()
    };
    app.render_into(&mut terminal).unwrap();
    assert!(
        colors(&terminal)
            .iter()
            .any(|c| matches!(c, Color::Rgb(..)))
    );

    app.color_depth = crate::theme::ColorDepth::Ansi256;
    app.render_into(&mut terminal).unwrap();
    let colors256 = colors(&terminal);
    assert!(!colors256.iter().any(|c| matches!(c, Color::Rgb(..))));
    assert!(colors256.iter().any(|c| matches!(c, Color::Indexed(_))));

    app.color_depth = crate::theme::ColorDepth::Ansi16;
    app.render_into(&mut terminal).unwrap();
    assert!(
        !colors(&terminal)
            .iter()
            .any(|c| matches!(c, Color::Rgb(..) | Color::Indexed(_)))
    );
}

#[test]
fn ending_a_run_retires_provisional_ownership_without_removing_output() {
    for outcome in [
        kage_core::protocol::RunOutcome::Completed,
        kage_core::protocol::RunOutcome::Cancelled,
        kage_core::protocol::RunOutcome::Failed {
            error: kage_core::LoopError::Provider {
                message: "terminal failure".into(),
            },
        },
    ] {
        let buffer = shared_buffer();
        {
            let mut buf = lock(&buffer);
            buf.start_attempt("incomplete");
            buf.append_assistant_delta("retained partial");
        }
        let (tx, _rx) = mpsc::channel();
        let mut app = app_with_defaults(buffer.clone(), tx);
        app.apply_envelope(envelope(
            kage_core::SessionId::new(),
            1,
            kage_core::protocol::HostEvent::RunEnded { outcome },
        ));
        let mut buf = lock(&buffer);
        buf.discard_attempt(None);
        assert!(
            matches!(buf.blocks()[0].as_ref(), crate::Block::Assistant { text, live: false } if text == "retained partial")
        );
    }
}

#[test]
fn pending_prompts_keep_edit_and_force_steer_hints_visible() {
    for modeless in [true, false] {
        let (tx, _rx) = mpsc::channel();
        let mut app = app_with_defaults(shared_buffer(), tx);
        app.set_editor_modeless(modeless);
        let usage = crate::usage::shared_session_usage();
        lock(&usage).working = true;
        app.set_session_usage(usage);
        app.handle_submit("pending followup".into(), false);
        assert!(app.footer_hint().contains("up to edit pending"));
        app.handle_key(key('x'));
        let hint = app.footer_hint();
        assert!(hint.contains("up to edit pending"), "{hint}");
        assert!(hint.contains("ctrl+x steers now"), "{hint}");
        assert!(hint.contains("enter queues"), "{hint}");
    }
}
