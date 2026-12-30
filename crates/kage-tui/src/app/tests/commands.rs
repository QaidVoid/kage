//! Commands: validation, the `:` line and `/`-prompt dispatch, and the
//! built-in commands.

use super::*;

#[test]
fn goal_command_sets_and_clears_the_goal() {
    let (mut app, rx, _events) = app_with_events();
    app.dispatch_builtin("goal", "", &crate::command::ParsedArgs::new());
    assert!(rx_idle(&rx), "no argument is a usage error");
    app.dispatch_builtin("goal", "tests pass", &crate::command::ParsedArgs::new());
    assert!(matches!(
        rx.try_recv(),
        Ok(RunRequest::SetGoal { goal: Some(goal) }) if goal == "tests pass"
    ));
    app.dispatch_builtin("goal", "clear", &crate::command::ParsedArgs::new());
    assert!(matches!(
        rx.try_recv(),
        Ok(RunRequest::SetGoal { goal: None })
    ));
}

#[test]
fn swarm_command_flips_the_mode_and_runs_one_shot_tasks() {
    let (mut app, rx, events) = app_with_events();

    app.dispatch_builtin("swarm", "", &crate::command::ParsedArgs::new());
    assert!(rx_idle(&rx), "no argument is a usage error");

    app.dispatch_builtin("swarm", "on", &crate::command::ParsedArgs::new());
    assert!(matches!(
        rx.try_recv(),
        Ok(RunRequest::SwarmMode { on: true })
    ));
    app.dispatch_builtin("swarm", "off", &crate::command::ParsedArgs::new());
    assert!(matches!(
        rx.try_recv(),
        Ok(RunRequest::SwarmMode { on: false })
    ));

    app.dispatch_builtin(
        "swarm",
        "fix all the crates",
        &crate::command::ParsedArgs::new(),
    );
    assert!(matches!(
        rx.try_recv(),
        Ok(RunRequest::SwarmMode { on: true })
    ));
    match rx.try_recv() {
        Ok(RunRequest::Submit {
            text,
            session: None,
            queue: false,
            ..
        }) => assert_eq!(text, "fix all the crates"),
        other => panic!("expected the task prompt, got {other:?}"),
    }
    assert!(app.swarm_oneshot.is_some());

    feed(
        &mut app,
        &events,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(
        matches!(rx.try_recv(), Ok(RunRequest::SwarmMode { on: false })),
        "the one-shot swarm turns itself off"
    );
    assert!(app.swarm_oneshot.is_none());
}

#[test]
fn a_session_switch_clears_a_pending_oneshot_swarm() {
    let (mut app, rx, events) = app_with_events();
    app.dispatch_builtin("swarm", "fix it", &crate::command::ParsedArgs::new());
    let _ = rx.try_recv();
    let _ = rx.try_recv();

    feed(
        &mut app,
        &events,
        vec![kage_core::protocol::Event::Host(
            kage_core::protocol::HostEvent::SessionChanged {
                path: std::path::PathBuf::from("x.jsonl"),
                title: None,
                timeline: Vec::new(),
                compacted_agents: Vec::new(),
            },
        )],
    );
    assert!(app.swarm_oneshot.is_none());
    feed(
        &mut app,
        &events,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(rx_idle(&rx), "the cleared one-shot sends no exit note");
}

#[test]
fn events_command_lists_known_hooks_by_kind() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    app.push_events();
    let buf = buffer.lock().unwrap();
    let rendered = match buf.blocks().last().map(Arc::as_ref) {
        Some(crate::buffer::Block::Custom { text, .. }) => text.clone(),
        other => panic!("expected a custom block, got {other:?}"),
    };
    assert!(rendered.contains("tool_call"), "{rendered}");
    assert!(rendered.contains("transform_context"), "{rendered}");
    assert!(rendered.contains("should_stop_after_turn"), "{rendered}");
    assert!(rendered.contains("predicate:"), "{rendered}");
}

/// The rendered row of `rows` that holds `text`.
fn usage_row<'a>(rows: &'a [String], text: &str) -> &'a str {
    rows.iter()
        .find(|row| row.contains(text))
        .unwrap_or_else(|| panic!("no row with {text:?} in {rows:#?}"))
}

#[test]
fn usage_opens_a_band_and_fills_in_the_hosts_report() {
    use kage_core::protocol::{FileEdit, HostEvent, ModelUsage, UsageReport};
    let (mut app, rx, events) = app_with_events();
    feed(&mut app, &events, vec![HostEvent::RunStarted.into()]);
    {
        let mut usage = lock(app.session_usage.as_ref().unwrap());
        usage.model = "p:m".to_owned();
        usage.input_tokens = 1_200;
        usage.output_tokens = 300;
        usage.current_context = 190_000;
        usage.context_window = 250_000;
        usage.total_cost = 1.23;
    }
    let registry: Vec<&CommandSpec> = BUILTIN_COMMANDS.iter().collect();
    app.run_command_validated("usage", &registry);
    assert_eq!(rx.try_recv(), Ok(RunRequest::SessionUsage));
    let rows = rendered(&mut app, 120, 40);
    let bar = "\u{2588}".repeat(12) + &"\u{2591}".repeat(4);
    let context = usage_row(&rows, "context");
    assert!(
        context.contains(&format!("{bar}  76%  190k of 250k")),
        "{context}"
    );
    assert!(usage_row(&rows, "cost  ").contains("$1.23"));
    assert!(usage_row(&rows, "p/m").contains("in 1.2k"));
    assert!(
        !rows.iter().any(|row| row.contains("busy")),
        "the time waits for the report: {rows:#?}"
    );
    usage_row(&rows, "usage \u{b7} in 1.2k out 300 \u{b7} $1.23");

    let tokens = |input| kage_core::TokenUsage {
        input,
        ..kage_core::TokenUsage::default()
    };
    let report = UsageReport {
        models: vec![
            ModelUsage {
                model: "q/n".into(),
                tokens: tokens(200),
                cost: 0.23,
                ..ModelUsage::default()
            },
            ModelUsage {
                model: "p/m".into(),
                tokens: tokens(1_000),
                cost: 1.0,
                ..ModelUsage::default()
            },
        ],
        prompts: 3,
        tools: vec![("read".into(), 9), ("edit".into(), 4)],
        busy_ms: 754_000,
        model_ms: 511_000,
        edits: vec![FileEdit {
            path: "src/a.rs".into(),
            added: 12,
            removed: 3,
        }],
        ..UsageReport::default()
    };
    feed(
        &mut app,
        &events,
        vec![HostEvent::UsageReport(Box::new(report)).into()],
    );
    let rows = rendered(&mut app, 120, 40);
    assert!(usage_row(&rows, "time").contains("12m 34s busy, 8m 31s on models"));
    assert!(usage_row(&rows, "tools").contains("13 calls over 3 prompts"));
    assert!(usage_row(&rows, "edits").contains("+12 -3 across 1 file"));
    let models: Vec<&String> = rows
        .iter()
        .filter(|row| row.contains("p/m") || row.contains("q/n"))
        .collect();
    assert!(
        models[0].contains("p/m") && models[1].contains("q/n"),
        "the costliest model first: {models:#?}"
    );
    assert!(usage_row(&rows, "q/n").contains("$0.23"));

    app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    assert!(app.ivy_open(), "a plain key does not close the band");
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!app.ivy_open());
}

#[test]
fn usage_qualifies_the_cost_and_says_when_nothing_was_spent() {
    use kage_core::CostStatus;
    for (total_cost, cost_status, expected) in [
        (1.25, CostStatus::Estimated, "~$1.25"),
        (1.25, CostStatus::Incomplete, "$1.25 (partial)"),
        (0.0, CostStatus::Incomplete, "nothing spent"),
        (0.0, CostStatus::Recorded, "nothing spent"),
    ] {
        let (mut app, _rx, _events) = app_with_events();
        {
            let mut usage = lock(app.session_usage.as_ref().unwrap());
            usage.total_cost = total_cost;
            usage.cost_status = cost_status;
        }
        app.open_usage();
        let rows = rendered(&mut app, 120, 40);
        assert!(usage_row(&rows, "cost  ").contains(expected), "{rows:#?}");
    }
}

#[test]
fn ctrl_c_interrupts_over_an_open_cmdline() {
    let (mut app, rx, _events) = app_with_events();
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.handle_key(key(':'));
    assert!(app.cmdline.is_some(), "cmdline should be open");
    lock(app.session_usage.as_ref().unwrap()).working = true;
    app.handle_key(ctrl('c'));
    assert_eq!(rx.try_recv(), Ok(RunRequest::Cancel { session: None }));
    assert!(
        app.cmdline.is_some(),
        "interrupt must not close the cmdline"
    );
    lock(app.session_usage.as_ref().unwrap()).working = false;
    app.handle_key(ctrl('c'));
    assert!(app.cmdline.is_none(), "idle, ctrl+c closes the cmdline");
    assert!(rx_idle(&rx));
}

#[test]
fn cancel_command_sends_a_cancel_request() {
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(shared_buffer(), tx);
    let registry: Vec<&CommandSpec> = BUILTIN_COMMANDS.iter().collect();
    let result = app.run_command_validated("cancel", &registry);
    assert!(
        matches!(result, CommandResult::Done(None)),
        "expected Done(None), got {result:?}"
    );
    assert_eq!(rx.try_recv(), Ok(RunRequest::Cancel { session: None }));
}

#[test]
fn permission_command_dispatches_mode_override() {
    let buffer = shared_buffer();
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    let registry: Vec<&CommandSpec> = BUILTIN_COMMANDS.iter().collect();

    let result = app.run_command_validated("permission ask", &registry);
    assert!(matches!(result, CommandResult::Done(None)));
    match rx.recv_timeout(Duration::from_millis(100)).unwrap() {
        RunRequest::SetPermissionMode(mode) => {
            assert_eq!(mode, Some(kage_core::permissions::PermissionAction::Ask));
        }
        other => panic!("expected SetPermissionMode, got {other:?}"),
    }

    let _ = app.run_command_validated("permission deny", &registry);
    match rx.recv_timeout(Duration::from_millis(100)).unwrap() {
        RunRequest::SetPermissionMode(mode) => {
            assert_eq!(mode, Some(kage_core::permissions::PermissionAction::Deny));
        }
        other => panic!("expected SetPermissionMode, got {other:?}"),
    }

    let _ = app.run_command_validated("permission default", &registry);
    match rx.recv_timeout(Duration::from_millis(100)).unwrap() {
        RunRequest::SetPermissionMode(mode) => assert_eq!(mode, None),
        other => panic!("expected SetPermissionMode, got {other:?}"),
    }
}

#[test]
fn permission_command_rejects_unknown_mode_without_request() {
    let buffer = shared_buffer();
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    let registry: Vec<&CommandSpec> = BUILTIN_COMMANDS.iter().collect();

    let result = app.run_command_validated("permission bogus", &registry);
    assert!(
        matches!(result, CommandResult::ValidationError(_)),
        "arg validation should reject an unknown mode, got {result:?}"
    );
    assert!(
        rx.recv_timeout(Duration::from_millis(50)).is_err(),
        "no request should be sent for an invalid mode"
    );
}

#[test]
fn permission_command_without_a_session_reports_the_default() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    let registry: Vec<&CommandSpec> = BUILTIN_COMMANDS.iter().collect();

    let result = app.run_command_validated("permission", &registry);
    assert!(matches!(result, CommandResult::Done(None)));
    let buf = buffer.lock().unwrap();
    let rendered = match buf.blocks().last().map(Arc::as_ref) {
        Some(crate::buffer::Block::Custom { text, .. }) => text.clone(),
        other => panic!("expected a custom block, got {other:?}"),
    };
    assert!(rendered.contains("permission mode: default"), "{rendered}");
}

#[test]
fn a_bare_permission_opens_the_engine_permission_picker() {
    let (mut app, rx, _events) = app_with_events();
    let registry: Vec<&CommandSpec> = BUILTIN_COMMANDS.iter().collect();

    let result = app.run_command_validated("permission", &registry);
    assert!(matches!(result, CommandResult::Done(None)), "{result:?}");
    assert_eq!(app.ivy_surface, Some(IvySurface::Permission));
    assert!(rx_idle(&rx), "opening the picker sends nothing");
    let rows = rendered(&mut app, 120, 24);
    let starred: Vec<_> = rows.iter().filter(|row| row.contains(" * ")).collect();
    assert_eq!(starred.len(), 1, "{rows:#?}");
    assert!(starred[0].contains("Default"), "{rows:#?}");
    assert!(
        rows.iter().any(|row| row.contains("permission mode")),
        "{rows:#?}"
    );
}

/// Picking Default clears the override and sends the engine's own
/// permission mode.
#[test]
fn the_permission_picker_resolves_into_a_permission_override() {
    let (mut app, rx, _events) = app_with_events();
    {
        let mut usage = lock(app.session_usage.as_ref().unwrap());
        usage.permission_mode = Some(kage_core::permissions::PermissionAction::Ask);
    }
    app.run_permission_command("");
    assert_eq!(app.ivy_surface, Some(IvySurface::Permission));
    let rows = rendered(&mut app, 120, 24);
    let starred: Vec<_> = rows.iter().filter(|row| row.contains(" * ")).collect();
    assert_eq!(starred.len(), 1, "{rows:#?}");
    assert!(starred[0].contains("Ask"), "{rows:#?}");
    let default = app
        .ivy_values()
        .iter()
        .position(|value| value == "default")
        .expect("the permission list offers Default");
    app.ivy.as_mut().unwrap().select_index(default);
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        matches!(rx.try_recv(), Ok(RunRequest::SetPermissionMode(None))),
        "picking Default sends the engine's own mode"
    );
}

#[test]
fn permission_switches_an_agent_mode_on_an_external_session() {
    let (mut app, rx, _events) = app_with_events();
    let registry: Vec<&CommandSpec> = BUILTIN_COMMANDS.iter().collect();

    let result = app.run_command_validated("permission bogus", &registry);
    assert!(
        matches!(result, CommandResult::ValidationError(_)),
        "while the agent publishes no modes the engine's static set \
         still validates, {result:?}"
    );

    {
        let mut usage = lock(app.session_usage.as_ref().unwrap());
        usage.modes = vec![
            kage_core::protocol::ModeChoice {
                value: "code".into(),
                name: "Code".into(),
                description: None,
            },
            kage_core::protocol::ModeChoice {
                value: "ask".into(),
                name: "Ask".into(),
                description: None,
            },
            kage_core::protocol::ModeChoice {
                value: "plan".into(),
                name: "Plan".into(),
                description: None,
            },
        ];
        usage.mode_value = Some("code".into());
    }

    let result = app.run_command_validated("permission plan", &registry);
    assert!(
        matches!(result, CommandResult::Done(None)),
        "an agent mode id outside the engine's set passes validation, {result:?}"
    );
    assert!(
        matches!(rx.try_recv(), Ok(RunRequest::SetModeValue { value }) if value == "plan"),
        "the agent's mode id reaches the pump"
    );

    let _ = app.run_command_validated("permission ASK", &registry);
    assert!(
        matches!(rx.try_recv(), Ok(RunRequest::SetModeValue { value }) if value == "ask"),
        "the mode's name resolves to its id"
    );

    let result = app.run_command_validated("permission bogus", &registry);
    assert!(matches!(result, CommandResult::Done(None)), "{result:?}");
    assert!(rx_idle(&rx), "an unknown agent mode sends nothing");
    assert_error_notification(
        &app,
        "permission: no mode `bogus`; this agent offers: code, ask, plan",
    );
    assert!(lock(&app.buffer).blocks().is_empty());

    let _ = app.run_command_validated("permission", &registry);
    assert_eq!(
        app.ivy_surface,
        Some(IvySurface::Mode),
        "a bare command opens the agent's mode picker"
    );
    let rows = rendered(&mut app, 120, 24);
    let starred: Vec<_> = rows.iter().filter(|row| row.contains(" * ")).collect();
    assert_eq!(starred.len(), 1, "{rows:#?}");
    assert!(starred[0].contains("Code"), "{rows:#?}");
    assert!(
        rows.iter().any(|row| row.contains("switch mode")),
        "{rows:#?}"
    );
}

/// The picker sorts rows by label, so Down moves from Ask to Code.
#[test]
fn the_mode_picker_resolves_a_selection_into_a_mode_switch() {
    let (mut app, rx, _events) = app_with_events();
    {
        let mut usage = lock(app.session_usage.as_ref().unwrap());
        usage.modes = vec![
            kage_core::protocol::ModeChoice {
                value: "ask".into(),
                name: "Ask".into(),
                description: None,
            },
            kage_core::protocol::ModeChoice {
                value: "code".into(),
                name: "Code".into(),
                description: None,
            },
        ];
        usage.mode_value = Some("ask".into());
    }
    app.run_permission_command("");
    assert_eq!(app.ivy_surface, Some(IvySurface::Mode));
    app.dispatch_key(code(KeyCode::Down));
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        matches!(rx.try_recv(), Ok(RunRequest::SetModeValue { value }) if value == "code"),
        "the highlighted mode is what the pump is asked to switch to"
    );
}

#[test]
fn typing_a_permission_argument_completes_the_agents_modes() {
    let (mut app, _rx, _events) = app_with_events();
    {
        let mut usage = lock(app.session_usage.as_ref().unwrap());
        usage.modes = vec![
            kage_core::protocol::ModeChoice {
                value: "code".into(),
                name: "Code".into(),
                description: None,
            },
            kage_core::protocol::ModeChoice {
                value: "ask".into(),
                name: "Ask".into(),
                description: None,
            },
            kage_core::protocol::ModeChoice {
                value: "plan".into(),
                name: "Plan".into(),
                description: None,
            },
        ];
    }
    for c in "/permission a".chars() {
        app.handle_key(key(c));
    }
    let items = app
        .input_completion
        .as_ref()
        .expect("the popup opens on the argument")
        .items()
        .to_vec();
    let values: Vec<&str> = items.iter().map(|item| item.value.as_str()).collect();
    assert_eq!(
        values,
        ["ask"],
        "the agent's own modes replace the static four"
    );
}

#[test]
fn typing_a_permission_argument_completes_the_engine_modes_without_agent_modes() {
    let (mut app, _rx, _events) = app_with_events();
    for c in "/permission a".chars() {
        app.handle_key(key(c));
    }
    let items = app
        .input_completion
        .as_ref()
        .expect("the popup opens on the argument")
        .items()
        .to_vec();
    let values: Vec<&str> = items.iter().map(|item| item.value.as_str()).collect();
    assert_eq!(values, ["allow", "ask"], "the static set stays");
}

fn builtin_registry() -> Vec<&'static CommandSpec> {
    BUILTIN_COMMANDS.iter().collect()
}

#[test]
fn validated_unknown_command_returns_error_with_suggestion() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    let registry = builtin_registry();
    let result = app.run_command_validated("quut", &registry);
    match result {
        CommandResult::ValidationError(msg) => {
            assert!(msg.contains("unknown command: quut"), "got {msg:?}");
            assert!(
                msg.contains("did you mean /quit?"),
                "should suggest closest match with the / sigil, got {msg:?}"
            );
        }
        other @ CommandResult::Done(_) => {
            panic!("expected ValidationError, got {other:?}");
        }
    }
}

#[test]
fn the_colon_line_suggests_with_its_own_prefix() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    app.handle_key(code(KeyCode::Esc));
    app.handle_key(key(':'));
    type_str(&mut app, "quut");
    app.handle_key(code(KeyCode::Enter));
    let error = app.cmdline.as_ref().and_then(|c| c.error()).unwrap_or("");
    assert_eq!(error, "unknown command: quut (did you mean :quit?)");
}

#[test]
fn validated_invalid_choice_returns_error() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    let registry = builtin_registry();
    // "mouse mayb" is invalid: "mayb" is not in [on, off, toggle]
    let result = app.run_command_validated("mouse mayb", &registry);
    match result {
        CommandResult::ValidationError(msg) => {
            assert!(
                msg.contains("state"),
                "error should mention the arg name, got {msg:?}"
            );
        }
        other @ CommandResult::Done(_) => {
            panic!("expected ValidationError, got {other:?}");
        }
    }
}

#[test]
fn validated_missing_required_arg_returns_error() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    let registry = builtin_registry();
    let result = app.run_command_validated("fold", &registry);
    match result {
        CommandResult::ValidationError(msg) => {
            assert!(
                msg.contains("missing"),
                "error should mention missing arg, got {msg:?}"
            );
        }
        other @ CommandResult::Done(_) => {
            panic!("expected ValidationError, got {other:?}");
        }
    }
}

#[test]
fn validated_valid_command_returns_done() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    let registry = builtin_registry();
    let result = app.run_command_validated("help", &registry);
    assert!(
        matches!(result, CommandResult::Done(_)),
        "expected Done, got {result:?}"
    );
}

#[test]
fn slash_quit_submit_returns_exit() {
    let (mut app, rx, _events) = app_with_events();
    assert_eq!(
        app.apply(InputAction::Submit("/quit".to_owned())),
        Some(AppExit::Quit)
    );
    assert!(rx_idle(&rx));
}

#[test]
fn slash_quit_keystrokes_return_exit() {
    let (mut app, rx, _events) = app_with_events();
    type_str(&mut app, "/quit");
    assert_eq!(app.handle_key(code(KeyCode::Enter)), Some(AppExit::Quit));
    assert!(app.input.text().is_empty());
    assert!(rx_idle(&rx));
}

#[test]
fn slash_quit_queue_and_steer_return_exit() {
    for action in [InputAction::QueuePrompt, InputAction::SteerNow] {
        let (mut app, rx, _events) = app_with_events();
        let usage = crate::usage::shared_session_usage();
        usage.lock().unwrap().working = true;
        app.set_session_usage(usage);
        type_str(&mut app, "/quit");
        assert_eq!(app.apply(action), Some(AppExit::Quit));
        assert!(app.input.text().is_empty());
        assert!(rx_idle(&rx));
    }
}

#[test]
fn submit_without_exit_keeps_the_app_running() {
    let (mut app, rx, _events) = app_with_events();
    assert_eq!(app.apply(InputAction::Submit("hello".to_owned())), None);
    assert!(matches!(rx.try_recv(), Ok(RunRequest::Submit { text, .. }) if text == "hello"));
    assert_eq!(app.apply(InputAction::Submit("/".to_owned())), None);
    assert_eq!(app.apply(InputAction::Submit("/help".to_owned())), None);
    assert_eq!(
        app.apply(InputAction::Submit("/not-a-command".to_owned())),
        None
    );
    assert_eq!(app.input.text(), "/not-a-command");
    assert!(rx_idle(&rx));
}

#[test]
fn validated_quit_returns_done_with_exit() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    let registry = builtin_registry();
    let result = app.run_command_validated("quit", &registry);
    assert!(
        matches!(result, CommandResult::Done(Some(AppExit::Quit))),
        "expected Done(Some(Quit)), got {result:?}"
    );
}

#[test]
fn validated_subcommand_validates_against_leaf_spec() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    let registry = builtin_registry();
    // "theme set" without required <name> arg should error
    let result = app.run_command_validated("theme set", &registry);
    match result {
        CommandResult::ValidationError(msg) => {
            assert!(
                msg.contains("missing"),
                "error should mention missing arg, got {msg:?}"
            );
        }
        other @ CommandResult::Done(_) => {
            panic!("expected ValidationError, got {other:?}");
        }
    }
}

#[test]
fn validated_empty_input_returns_done_none() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    let registry = builtin_registry();
    let result = app.run_command_validated("", &registry);
    assert!(
        matches!(result, CommandResult::Done(None)),
        "expected Done(None), got {result:?}"
    );
}

#[test]
fn validated_optional_arg_missing_is_ok() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    let registry = builtin_registry();
    // "mouse" without arg is valid (optional arg)
    let result = app.run_command_validated("mouse", &registry);
    assert!(
        matches!(result, CommandResult::Done(_)),
        "mouse with no arg should be valid, got {result:?}"
    );
}

// These tests drive the modal state machine with raw `KeyEvent`s
// and confirm that `:` reaches `run_command_validated` through
// `dispatch_key` and that a `/` draft reaches it through submit.

#[test]
fn colon_keystrokes_dispatch_quit_handler() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    // Default mode is Insert; switch to Normal so `:` is bound.
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    let exit = app.handle_key(key(':'));
    assert!(exit.is_none());
    assert!(app.cmdline.is_some(), "':' should open the command line");
    type_str(&mut app, "quit");
    let exit = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(exit, Some(AppExit::Quit));
    assert!(app.cmdline.is_none(), "successful submit closes cmdline");
}

/// Two plugin commands whose names share the prefix `zz-`, so the tab
/// tests do not depend on which builtins start alike.
fn lcp_commands(app: &mut App) {
    let command = |name: &str| PluginCommand {
        name: name.into(),
        aliases: Vec::new(),
        is_override: false,
        description: String::new(),
        args: Vec::new(),
    };
    app.set_plugin_commands(vec![command("zz-one"), command("zz-two")]);
}

#[test]
fn colon_tab_completes_to_lcp_and_opens_popup() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    lcp_commands(&mut app);
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.handle_key(key(':'));
    app.handle_key(key('z'));
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    let cl = app.cmdline.as_ref().expect("cmdline open");
    assert_eq!(cl.text(), "zz-", "tab should extend to the LCP");
    assert!(cl.popup_open(), "popup should be visible after LCP step");
    assert_eq!(cl.selected(), None, "LCP step does not pre-select a row");
}

#[test]
fn slash_draft_completes_commands_on_the_prompt() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    lcp_commands(&mut app);
    type_str(&mut app, "/z");
    let completion = app.input_completion.as_ref().expect("popup open");
    assert!(completion.items().iter().any(|i| i.value == "zz-one"));
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.input().text(), "/zz-one");
}

#[test]
fn colon_completions_paint_in_the_inline_band() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.handle_key(key(':'));
    type_str(&mut app, "mo");
    let rows = rendered(&mut app, 80, 24);
    assert!(app.ivy_area.height > 0, "the palette reserves the band");
    let start = usize::from(app.ivy_area.y);
    let end = start + usize::from(app.ivy_area.height);
    let band = &rows[start..end];
    assert!(
        band.iter().any(|row| row.contains("model")),
        "the band lists command completions: {band:#?}"
    );
    assert!(
        rows.iter().any(|row| row.starts_with(":mo")),
        "the editable line stays on the footer: {rows:#?}"
    );
}

#[test]
fn colon_bad_arg_keeps_cmdline_open_with_error() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.handle_key(key(':'));
    type_str(&mut app, "mouse mayb");
    let exit = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(exit.is_none());
    let cl = app.cmdline.as_ref().expect("cmdline stays open on bad arg");
    assert!(cl.error().is_some(), "validation error should be set");
    let rows = rendered(&mut app, 80, 24);
    assert_eq!(app.ivy_area.height, 0, "an error hides the palette");
    assert!(
        rows.iter().any(|row| row.contains("mouse mayb")),
        "the bad argument stays editable: {rows:#?}"
    );
}

#[test]
fn slash_reload_sends_reload_plugins() {
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(shared_buffer(), tx);
    type_str(&mut app, "/reload");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(rx.try_recv(), Ok(RunRequest::ReloadPlugins));
}

#[test]
fn login_command_defers_to_the_run_loop_via_pending_login() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    app.set_login_runner(std::sync::Arc::new(|_| true));
    let registry: Vec<&CommandSpec> = BUILTIN_COMMANDS.iter().collect();

    let result = app.run_command_validated("login", &registry);
    assert!(matches!(result, CommandResult::Done(None)));
    assert_eq!(app.pending_login, Some(crate::app::PendingLogin::Picker));

    let result = app.run_command_validated("login anthropic", &registry);
    assert!(matches!(result, CommandResult::Done(None)));
    assert_eq!(
        app.pending_login,
        Some(crate::app::PendingLogin::Provider("anthropic".to_owned()))
    );
}

#[test]
fn login_command_errors_without_a_runner() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    let registry: Vec<&CommandSpec> = BUILTIN_COMMANDS.iter().collect();

    let result = app.run_command_validated("login", &registry);
    assert!(matches!(result, CommandResult::Done(None)));
    assert_eq!(app.pending_login, None, "no flow queued without a runner");
    assert_error_notification(&app, "login: unavailable");
    assert!(lock(&buffer).blocks().is_empty());
}

#[test]
fn export_uses_the_unquoted_parsed_path() {
    let buffer = shared_buffer();
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    let res = app.run_command_validated("export \"a b.md\"", &builtin_registry());
    assert!(matches!(res, CommandResult::Done(None)));
    match rx.recv_timeout(Duration::from_millis(100)).unwrap() {
        RunRequest::ExportSession(dest) => {
            assert_eq!(dest, Some(std::path::PathBuf::from("a b.md")));
        }
        other => panic!("expected ExportSession, got {other:?}"),
    }
}

#[test]
fn image_opens_by_default_and_saves_to_a_parsed_path() {
    use kage_core::protocol::ImageAction;
    let buffer = shared_buffer();
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    for (line, want_action, want_path) in [
        ("image", ImageAction::Open, None),
        ("image open", ImageAction::Open, None),
        ("image save", ImageAction::Save, None),
        (
            "image save \"art/a cat.png\"",
            ImageAction::Save,
            Some(std::path::PathBuf::from("art/a cat.png")),
        ),
    ] {
        let res = app.run_command_validated(line, &builtin_registry());
        assert!(matches!(res, CommandResult::Done(None)), "{line}");
        match rx.recv_timeout(Duration::from_millis(100)).unwrap() {
            RunRequest::Image { action, path } => {
                assert_eq!((action, path), (want_action, want_path), "{line}");
            }
            other => panic!("{line}: expected Image, got {other:?}"),
        }
    }
}

#[test]
fn media_opens_by_default_and_saves_to_a_parsed_path() {
    use kage_core::protocol::ImageAction;
    let buffer = shared_buffer();
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    for (line, want_action, want_path) in [
        ("media", ImageAction::Open, None),
        ("media open", ImageAction::Open, None),
        ("media save", ImageAction::Save, None),
        (
            "media save \"a b/c.mp3\"",
            ImageAction::Save,
            Some(std::path::PathBuf::from("a b/c.mp3")),
        ),
    ] {
        let res = app.run_command_validated(line, &builtin_registry());
        assert!(matches!(res, CommandResult::Done(None)), "{line}");
        match rx.recv_timeout(Duration::from_millis(100)).unwrap() {
            RunRequest::Media { action, path } => {
                assert_eq!((action, path), (want_action, want_path), "{line}");
            }
            other => panic!("{line}: expected Media, got {other:?}"),
        }
    }
}

#[test]
fn slash_missing_argument_restores_the_draft_with_the_reason() {
    let mut app = defaults_app();
    app.set_toasts(crate::toast::shared_toasts());
    type_str(&mut app, "/theme set");
    app.handle_key(code(KeyCode::Enter));
    assert_eq!(app.input().text(), "/theme set", "the draft is restored");
    let toasts = app.live_toasts();
    assert!(
        toasts
            .iter()
            .any(|t| t.text.contains("missing required argument `name`")),
        "{toasts:?}"
    );
}

#[test]
fn slash_descriptions_line_up_after_the_argument_hints() {
    let mut app = defaults_app();
    type_str(&mut app, "/m");
    let completion = app.input_completion.as_ref().expect("popup open");
    let detail = |value: &str| match completion.items().iter().find(|i| i.value == value) {
        Some(i) => i.detail.clone().unwrap_or_default(),
        None => panic!("{value}: {completion:?}"),
    };
    assert!(detail("model").starts_with("[id] \u{b7} switch to provider/model"));
    assert!(detail("mouse").starts_with("[on|off|toggle] \u{b7} toggle mouse capture"));
    assert!(detail("mcp").starts_with("[restart|login] \u{b7} list MCP servers"));
}

#[test]
fn answers_to_commands_land_in_the_conversation() {
    let (mut app, _rx, _events) = app_with_events();
    let registry = builtin_registry();
    for (line, want) in [
        ("theme current", "theme: "),
        (
            "mcp",
            "Add one under mcp.servers.<name> in kage.config.stav",
        ),
        ("agents", "no agents in this session yet"),
    ] {
        let result = app.run_command_validated(line, &registry);
        assert!(matches!(result, CommandResult::Done(None)), "{line}");
        let text = last_block_text(&app.buffer);
        assert!(text.contains(want), "{line}: {text}");
    }
    let result = app.run_command_validated("permission", &registry);
    assert!(matches!(result, CommandResult::Done(None)));
    assert_eq!(
        app.ivy_surface,
        Some(IvySurface::Permission),
        "a bare permission opens the picker instead of reporting"
    );
}

#[test]
fn a_slash_submission_runs_the_command() {
    let (mut app, rx, _events) = app_with_events();
    app.handle_submit("/swarm whatever".into(), false);
    assert!(matches!(
        rx.try_recv(),
        Ok(RunRequest::SwarmMode { on: true })
    ));
    match rx.try_recv() {
        Ok(RunRequest::Submit {
            text,
            session: None,
            queue: false,
            ..
        }) => assert_eq!(text, "whatever"),
        other => panic!("expected the task prompt, got {other:?}"),
    }
    assert!(rx_idle(&rx), "the literal text must not submit");
}

#[test]
fn a_bare_slash_submission_does_nothing() {
    let (mut app, rx, _events) = app_with_events();
    app.handle_submit("/".into(), false);
    assert!(rx_idle(&rx));
}

#[test]
fn an_unknown_slash_submission_returns_to_the_draft() {
    let (mut app, rx, _events) = app_with_events();
    app.handle_submit("/nope args".into(), false);
    assert!(rx_idle(&rx), "unknown commands send nothing");
    assert_eq!(app.input.text(), "/nope args");
}

#[test]
fn a_skill_submission_sends_its_body_and_args() {
    use kage_core::skills::Skill;
    let (mut app, rx, _events) = app_with_events();
    app.set_skills(vec![Skill {
        name: "review".into(),
        description: "review things".into(),
        body: "Review carefully.".into(),
        disable_model_invocation: false,
        path: std::path::PathBuf::from("/skills/review"),
    }]);
    assert!(
        app.command_registry()
            .iter()
            .any(|spec| spec.name == "review")
    );

    app.handle_submit("/review the input box".into(), false);
    match rx.try_recv() {
        Ok(RunRequest::Submit { text, session, .. }) => {
            assert_eq!(text, "Review carefully.\n\nthe input box");
            assert_eq!(session, None);
        }
        other => panic!("expected the skill prompt, got {other:?}"),
    }
    assert!(rx_idle(&rx), "the literal text must not submit");
}

#[test]
fn a_disabled_skill_takes_no_command() {
    use kage_core::skills::Skill;
    let (mut app, rx, _events) = app_with_events();
    app.set_skills(vec![Skill {
        name: "review".into(),
        description: "review things".into(),
        body: "Review carefully.".into(),
        disable_model_invocation: true,
        path: std::path::PathBuf::from("/skills/review"),
    }]);
    app.handle_submit("/review".into(), false);
    assert!(rx_idle(&rx));
    assert_eq!(app.input.text(), "/review");
}

#[test]
fn plan_command_toggles_sets_and_plans_one_task() {
    let (mut app, rx, _events) = app_with_events();
    let args = crate::command::ParsedArgs::new();

    app.dispatch_builtin("plan", "", &args);
    assert!(matches!(
        rx.try_recv(),
        Ok(RunRequest::PlanMode { on: true })
    ));
    if let Some(usage) = &app.session_usage {
        lock(usage).plan = true;
    }
    app.dispatch_builtin("plan", "", &args);
    assert!(
        matches!(rx.try_recv(), Ok(RunRequest::PlanMode { on: false })),
        "a bare /plan toggles from the engine's state"
    );
    app.dispatch_builtin("plan", "on", &args);
    assert!(matches!(
        rx.try_recv(),
        Ok(RunRequest::PlanMode { on: true })
    ));

    app.dispatch_builtin("plan", "map the auth flow", &args);
    assert!(matches!(
        rx.try_recv(),
        Ok(RunRequest::PlanMode { on: true })
    ));
    match rx.try_recv() {
        Ok(RunRequest::Submit {
            text, queue: false, ..
        }) => {
            assert_eq!(text, "map the auth flow");
        }
        other => panic!("expected the task prompt, got {other:?}"),
    }
}

#[test]
fn undo_command_sends_an_undo_request() {
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(shared_buffer(), tx);
    let registry: Vec<&CommandSpec> = BUILTIN_COMMANDS.iter().collect();
    let result = app.run_command_validated("undo", &registry);
    assert!(
        matches!(result, CommandResult::Done(None)),
        "expected Done(None), got {result:?}"
    );
    assert_eq!(rx.try_recv(), Ok(RunRequest::UndoSession));
}

#[test]
fn rewind_command_requests_the_prompt_list() {
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(shared_buffer(), tx);
    let registry: Vec<&CommandSpec> = BUILTIN_COMMANDS.iter().collect();
    let result = app.run_command_validated("rewind", &registry);
    assert!(
        matches!(result, CommandResult::Done(None)),
        "expected Done(None), got {result:?}"
    );
    assert_eq!(rx.try_recv(), Ok(RunRequest::ListPrompts));
}

#[test]
fn a_template_submission_fills_in_its_arguments() {
    let (mut app, rx, _events) = app_with_events();
    app.set_templates(vec![kage_core::Template {
        name: "explain".into(),
        description: "Explain a file".into(),
        argument_hint: "<path>".into(),
        body: "Explain $1 for $2.".into(),
        path: std::path::PathBuf::from("/templates/explain.template.stav"),
    }]);
    app.handle_submit("/explain main.rs beginners".into(), false);
    match rx.try_recv() {
        Ok(RunRequest::Submit { text, .. }) => assert_eq!(text, "Explain main.rs for beginners."),
        other => panic!("expected the filled in prompt, got {other:?}"),
    }
}
