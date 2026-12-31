//! Agent sessions: their buffers, cards, pinned rows, focused views, the
//! agents list and resumed agents.

use super::*;

/// The progress text of the tool call `id` in `buffer`.
fn progress_of(buffer: &SharedBuffer, id: &str) -> String {
    let buf = buffer.lock().unwrap();
    buf.blocks()
        .iter()
        .find_map(|b| match b.as_ref() {
            crate::buffer::Block::ToolCall {
                call_id, progress, ..
            } if call_id == id => Some(progress.clone()),
            _ => None,
        })
        .expect("tool call present")
}

/// The call ids of every tool-call block in `buffer`, oldest first.
fn tool_call_ids(buffer: &SharedBuffer) -> Vec<String> {
    buffer
        .lock()
        .unwrap()
        .blocks()
        .iter()
        .filter_map(|b| match b.as_ref() {
            crate::buffer::Block::ToolCall { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn agent_deltas_land_in_the_agent_buffer_only() {
    let (mut app, _rx, events) = app_with_events();
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    let delta = kage_core::LoopEvent::TextDelta {
        id: kage_core::MessageId::new(),
        delta: "child reply".into(),
    };
    send_to(
        &mut app,
        &events,
        child,
        vec![
            kage_core::protocol::HostEvent::RunStarted.into(),
            delta.into(),
        ],
    );
    let has_reply = |buffer: &SharedBuffer| {
        buffer.lock().unwrap().blocks().iter().any(
            |b| matches!(b.as_ref(), crate::buffer::Block::Assistant { text, .. } if text == "child reply"),
        )
    };
    assert!(has_reply(&app.agent_buffers[&child]));
    assert!(!has_reply(&app.buffer));
}

#[test]
fn an_agent_buffer_is_trimmed_like_the_main_one() {
    let (mut app, _rx, events) = app_with_events();
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    let batch: Vec<kage_core::protocol::Event> = (0..crate::buffer::MAX_BLOCKS + 8)
        .map(|i| {
            kage_core::LoopEvent::ToolCallStart {
                id: kage_core::ToolCallId::new(format!("c{i}")),
                name: "read".into(),
                input_partial: serde_json::json!({ "path": format!("f{i}") }),
            }
            .into()
        })
        .collect();
    send_to(&mut app, &events, child, batch);
    let buffer = Arc::clone(&app.agent_buffers[&child]);
    let ids = tool_call_ids(&buffer);
    assert_eq!(ids.len(), crate::buffer::MAX_BLOCKS, "{ids:#?}");
    assert_eq!(
        ids.first().map(String::as_str),
        Some("c8"),
        "the oldest calls drop first"
    );
    let newest = format!("c{}", crate::buffer::MAX_BLOCKS + 7);
    assert_eq!(
        ids.last().map(String::as_str),
        Some(newest.as_str()),
        "the newest calls survive"
    );
}

#[test]
fn an_agent_card_follows_its_latest_tool_and_asks() {
    let (mut app, _rx, events) = app_with_events();
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    assert_eq!(progress_of(&app.buffer, "a1"), "queued\n0 tools");

    let grep = kage_core::LoopEvent::ToolCallStart {
        id: kage_core::ToolCallId::new("c1"),
        name: "grep".into(),
        input_partial: serde_json::json!({ "pattern": "export ", "path": "src/components" }),
    };
    let usage = kage_core::protocol::Usage {
        total: kage_core::TokenUsage {
            input: 20_000,
            output: 2_000,
            ..kage_core::TokenUsage::default()
        },
        ..kage_core::protocol::Usage::default()
    };
    send_to(
        &mut app,
        &events,
        child,
        vec![
            kage_core::protocol::HostEvent::RunStarted.into(),
            grep.into(),
            kage_core::LoopEvent::ToolExecutionStart {
                id: kage_core::ToolCallId::new("c1"),
            }
            .into(),
            kage_core::protocol::HostEvent::UsageUpdated { usage }.into(),
        ],
    );
    assert_eq!(
        progress_of(&app.buffer, "a1"),
        "Searching \"export \" in src/components\n1 tool \u{b7} 22k tok"
    );
    send_to(
        &mut app,
        &events,
        child,
        vec![
            kage_core::LoopEvent::ToolCallEnd {
                id: kage_core::ToolCallId::new("c1"),
                output: kage_core::ToolOutput::default(),
            }
            .into(),
        ],
    );
    assert!(
        progress_of(&app.buffer, "a1").starts_with("Searched \"export \" in src/components\n"),
        "{}",
        progress_of(&app.buffer, "a1")
    );

    let input = serde_json::json!({ "command": "cargo test -p router" });
    let shell = kage_core::LoopEvent::ToolCallStart {
        id: kage_core::ToolCallId::new("c2"),
        name: "shell".into(),
        input_partial: input.clone(),
    };
    let ask = kage_core::protocol::HostEvent::PermissionRequested {
        request_id: kage_core::protocol::RequestId(9),
        tool_call_id: Some(kage_core::ToolCallId::new("c2")),
        tool: "shell".into(),
        subject: "cargo test -p router".into(),
        input,
        grant: kage_core::protocol::PermissionGrant::Tool,
    };
    send_to(&mut app, &events, child, vec![shell.into(), ask.into()]);
    assert_eq!(
        progress_of(&app.buffer, "a1"),
        "Waiting for approval: $ cargo test -p router\n2 tools \u{b7} 22k tok"
    );
    let agent_buffer = Arc::clone(&app.agent_buffers[&child]);
    let phase = agent_buffer
        .lock()
        .unwrap()
        .blocks()
        .iter()
        .find_map(|b| match b.as_ref() {
            crate::buffer::Block::ToolCall { call_id, phase, .. } if call_id == "c2" => {
                Some(*phase)
            }
            _ => None,
        });
    assert_eq!(phase, Some(crate::view::tool_view::ToolPhase::Waiting));
    assert_eq!(
        tool_phase(&app, "a1"),
        crate::view::tool_view::ToolPhase::Running
    );
}

#[test]
fn an_agent_ask_is_labeled_and_its_feedback_goes_to_the_agent() {
    let (mut app, rx, events) = app_with_events();
    lock(app.session_usage.as_ref().unwrap()).working = true;
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    send_to(
        &mut app,
        &events,
        child,
        vec![
            kage_core::protocol::HostEvent::RunStarted.into(),
            shell_start("c1"),
            permission_request("c1", 5),
        ],
    );
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let rows = snapshot_rows(&terminal);
    assert!(
        rows.iter()
            .any(|r| r.contains("explore: explore task \u{b7} Run this command?")),
        "{rows:#?}"
    );
    assert!(
        rows.iter()
            .any(|r| r.contains("t  No, and tell explore what to do instead")),
        "{rows:#?}"
    );
    let now = past_guard();
    app.approval_key_at(key('t'), now);
    for c in "use ls".chars() {
        app.approval_key_at(key(c), now);
    }
    app.approval_key_at(code(KeyCode::Enter), now);
    assert_eq!(
        resolutions(&rx),
        [
            RunRequest::ResolvePermission {
                request_id: kage_core::protocol::RequestId(5),
                decision: PermissionDecision::Deny,
            },
            RunRequest::Submit {
                text: "use ls".to_owned(),
                images: Vec::new(),
                pastes: Box::default(),
                queue: false,
                session: Some(child),
            },
        ]
    );
    assert_eq!(app.pending.len(), 1, "the feedback row must stay tracked");
    assert!(
        app.pending
            .iter()
            .all(|(session, _)| *session == Some(child)),
        "no main pending row for the agent"
    );
}

#[test]
fn run_ends_drop_only_their_own_session_approvals() {
    let (mut app, _rx, events) = app_with_events();
    let first = spawn_agent(&mut app, &events, "a1", "explore");
    let second = spawn_agent(&mut app, &events, "a2", "general");
    send_to(
        &mut app,
        &events,
        first,
        vec![shell_start("c1"), permission_request("c1", 1)],
    );
    send_to(
        &mut app,
        &events,
        second,
        vec![shell_start("c1"), permission_request("c1", 2)],
    );
    let shown = |app: &App| app.pending_permission.as_ref().map(|a| a.session);
    assert_eq!(shown(&app), Some(first));
    feed(
        &mut app,
        &events,
        vec![run_ended(kage_core::protocol::RunOutcome::Cancelled)],
    );
    assert_eq!(
        shown(&app),
        Some(first),
        "the main run end keeps agent asks"
    );
    assert_eq!(app.permission_queue.len(), 1);
    send_to(
        &mut app,
        &events,
        first,
        vec![run_ended(kage_core::protocol::RunOutcome::Cancelled)],
    );
    assert_eq!(shown(&app), Some(second));
    assert!(app.permission_queue.is_empty());
    send_to(
        &mut app,
        &events,
        second,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.approval_panel.is_none());
    assert!(app.pending_permission.is_none());
}

#[test]
fn agent_prompts_leave_the_main_pending_rows_alone() {
    let (mut app, _rx, events) = app_with_events();
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    lock(app.session_usage.as_ref().unwrap()).working = true;
    app.handle_submit("later".into(), true);
    assert_eq!(app.pending.len(), 1);
    send_to(&mut app, &events, child, vec![user_message("the task")]);
    assert_eq!(app.pending.len(), 1);
}

#[test]
fn agent_state_and_usage_leave_the_footer_alone() {
    let (mut app, _rx, events) = app_with_events();
    let status = Arc::new(Mutex::new("main:m".to_owned()));
    app.set_status_model(Arc::clone(&status));
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    let state = kage_core::protocol::SessionState {
        model: "agent:m".into(),
        thinking: Some(kage_core::ThinkingLevel::Off),
        ..kage_core::protocol::SessionState::default()
    };
    let usage = kage_core::protocol::Usage {
        context_used: 99,
        ..kage_core::protocol::Usage::default()
    };
    send_to(
        &mut app,
        &events,
        child,
        vec![
            kage_core::protocol::HostEvent::StateChanged { state }.into(),
            kage_core::protocol::HostEvent::UsageUpdated { usage }.into(),
        ],
    );
    assert_eq!(*status.lock().unwrap(), "main:m");
    let usage = app.session_usage_snapshot().unwrap();
    assert_eq!(usage.model, "");
    assert_eq!(usage.current_context, 0);
    assert_eq!(app.agents.get(child).unwrap().model, "agent:m");
}

#[test]
fn the_usage_snapshot_follows_the_focused_agent() {
    let (mut app, _rx, events) = app_with_events();
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    let state = kage_core::protocol::SessionState {
        model: "agent:m".into(),
        thinking_effective: Some(kage_core::ThinkingLevel::High),
        ..kage_core::protocol::SessionState::default()
    };
    let usage = kage_core::protocol::Usage {
        total: kage_core::event::TokenUsage {
            input: 1_000,
            output: 200,
            cache_read: 800,
            cache_write: 0,
        },
        context_used: 2_000,
        context_window: 100_000,
        cost: 0.05,
        cost_status: kage_core::CostStatus::Recorded,
        context_estimated: false,
    };
    send_to(
        &mut app,
        &events,
        child,
        vec![
            kage_core::protocol::HostEvent::StateChanged { state }.into(),
            kage_core::protocol::HostEvent::UsageUpdated { usage }.into(),
        ],
    );
    app.set_focus(Some(child));
    let snapshot = app.session_usage_snapshot().unwrap();
    assert_eq!(snapshot.model, "agent:m");
    assert_eq!(
        snapshot.thinking_level,
        Some(kage_core::ThinkingLevel::High)
    );
    assert!(!snapshot.thinking_auto);
    assert_eq!(snapshot.input_tokens, 1_000);
    assert_eq!(snapshot.output_tokens, 200);
    assert_eq!(snapshot.cache_read_tokens, 800);
    assert_eq!(snapshot.current_context, 2_000);
    assert_eq!(snapshot.context_window, 100_000);
    assert!((snapshot.total_cost - 0.05).abs() < 1e-9);
    app.set_focus(None);
    let snapshot = app.session_usage_snapshot().unwrap();
    assert_eq!(snapshot.model, "");
    assert_eq!(snapshot.thinking_level, None);
    assert_eq!(snapshot.current_context, 0);
}

#[test]
fn the_working_row_counts_live_agents() {
    let (mut app, _rx, events) = app_with_events();
    app.set_editor_modeless(true);
    app.run_started = Instant::now().checked_sub(Duration::from_secs(41));
    spawn_agent(&mut app, &events, "a1", "explore");
    let second = spawn_agent(&mut app, &events, "a2", "explore");
    let label = |app: &App| app.activity_label(&lock(&app.buffer), 80).unwrap();
    let expected = |app: &App| {
        format!(
            "Waiting for 2 agents ({}s, esc to interrupt)",
            app.run_started.unwrap().elapsed().as_secs()
        )
    };
    assert_eq!(label(&app), expected(&app));
    send_to(
        &mut app,
        &events,
        second,
        vec![
            kage_core::protocol::HostEvent::RunStarted.into(),
            run_ended(kage_core::protocol::RunOutcome::Completed),
        ],
    );
    assert!(
        label(&app).starts_with("Waiting for 1 agent ("),
        "{}",
        label(&app)
    );
}

#[test]
fn the_working_row_reports_swarm_batch_progress() {
    use kage_core::protocol::{HostEvent, SessionId, SwarmMember};
    let (mut app, _rx, events) = app_with_events();
    app.set_editor_modeless(true);
    app.run_started = Instant::now().checked_sub(Duration::from_secs(41));
    let input = serde_json::json!({
        "description": "review the crates",
        "prompt_template": "review {{item}}",
        "items": ["a", "b", "c"],
    });
    feed(
        &mut app,
        &events,
        vec![
            kage_core::LoopEvent::ToolCallStart {
                id: kage_core::ToolCallId::new("s1"),
                name: "swarm".into(),
                input_partial: input,
            }
            .into(),
            kage_core::LoopEvent::ToolExecutionStart {
                id: kage_core::ToolCallId::new("s1"),
            }
            .into(),
        ],
    );
    let parent = app.active_session.unwrap();
    let long_item =
        "SCOPE: crates/kage-tui ONLY. Do not read or comment on unrelated crates in this pass";
    let capped: String = format!("{}\u{2026}", long_item.chars().take(63).collect::<String>());
    let spawned = |_session: SessionId, item: &str, index: u32| HostEvent::AgentSpawned {
        parent,
        tool_call_id: kage_core::ToolCallId::new("s1"),
        agent: "explore".into(),
        description: "review the crates".into(),
        swarm: Some(SwarmMember {
            batch: None,
            item: item.to_owned(),
            index,
            total: 3,
        }),
        background: false,
    };
    let children = [SessionId::new(), SessionId::new(), SessionId::new()];
    for (index, (child, item)) in children
        .iter()
        .zip([long_item, "kage-tui", "kage-mcp"])
        .enumerate()
    {
        let index = u32::try_from(index).unwrap_or(u32::MAX);
        send_to(
            &mut app,
            &events,
            *child,
            vec![spawned(*child, item, index).into()],
        );
    }
    // One child running, one done, one still queued.
    send_to(
        &mut app,
        &events,
        children[0],
        vec![HostEvent::RunStarted.into()],
    );
    send_to(
        &mut app,
        &events,
        children[1],
        vec![
            kage_core::protocol::HostEvent::RunStarted.into(),
            run_ended(kage_core::protocol::RunOutcome::Completed),
        ],
    );
    let label = app.activity_label(&lock(&app.buffer), 200).unwrap();
    assert!(
        label.starts_with("Swarm 1/3 done \u{b7} 1 running"),
        "{label}"
    );
    // The batch row stays clean: no child writes its card body onto
    // the row it shares with its siblings.
    let rows = rendered(&mut app, 160, 40);
    assert!(
        !rows
            .iter()
            .any(|r| r.contains("0 tools") || r.contains(" tok")),
        "{rows:#?}"
    );
    // A long item is capped so the card keeps room for its activity.
    assert!(rows.iter().any(|r| r.contains(&capped)), "{rows:#?}");
    assert!(
        !rows.iter().any(|r| r.contains("in this pass")),
        "{rows:#?}"
    );
}

#[test]
fn the_main_session_change_forgets_its_agents() {
    let (mut app, _rx, events) = app_with_events();
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    assert!(app.agents.get(child).is_some());
    assert!(app.agent_buffers.contains_key(&child));
    feed(
        &mut app,
        &events,
        vec![
            kage_core::protocol::HostEvent::SessionChanged {
                path: std::path::PathBuf::from("/tmp/s.jsonl"),
                title: None,
                timeline: Vec::new(),
                compacted_agents: Vec::new(),
            }
            .into(),
        ],
    );
    assert!(app.agents.get(child).is_none());
    assert!(app.agent_buffers.is_empty());
}

#[test]
fn the_pinned_list_shows_queued_running_and_waiting_agents_only() {
    use crate::view::AgentRowState;
    let (mut app, _rx, events) = app_with_events();
    let queued = spawn_agent(&mut app, &events, "a1", "queued");
    let running = spawn_agent(&mut app, &events, "a2", "running");
    let asking = spawn_agent(&mut app, &events, "a3", "asking");
    let done = spawn_agent(&mut app, &events, "a4", "done");
    let grep = kage_core::LoopEvent::ToolCallStart {
        id: kage_core::ToolCallId::new("c1"),
        name: "grep".into(),
        input_partial: serde_json::json!({ "pattern": "export ", "path": "src" }),
    };
    send_to(
        &mut app,
        &events,
        running,
        vec![
            kage_core::protocol::HostEvent::RunStarted.into(),
            grep.into(),
            kage_core::LoopEvent::ToolExecutionStart {
                id: kage_core::ToolCallId::new("c1"),
            }
            .into(),
        ],
    );
    app.open_test_surface(IvySurface::Model, vec![PickItem::simple("x")]);
    send_to(
        &mut app,
        &events,
        asking,
        vec![
            kage_core::protocol::HostEvent::RunStarted.into(),
            shell_start("c1"),
            permission_request("c1", 3),
        ],
    );
    send_to(
        &mut app,
        &events,
        done,
        vec![
            kage_core::protocol::HostEvent::RunStarted.into(),
            run_ended(kage_core::protocol::RunOutcome::Completed),
        ],
    );
    assert!(app.approval_panel.is_some());
    assert!(!app.ivy_open());
    app.approval_panel = None;
    app.pending_permission = None;
    assert_eq!(
        pinned(&app),
        [
            (1, "queued".to_owned(), AgentRowState::Queued),
            (1, "running".to_owned(), AgentRowState::Running),
            (1, "asking".to_owned(), AgentRowState::Waiting),
        ]
    );
    let rows = app.agent_rows();
    assert_eq!(rows[0].session, queued);
    assert_eq!(rows[0].description, "queued task");
    assert_eq!(rows[0].elapsed_ms, None);
    assert_eq!(rows[1].activity, "Searching \"export \" in src");
    assert!(rows[1].elapsed_ms.is_some());
}

#[test]
fn a_nested_agent_is_pinned_under_its_parent() {
    let (mut app, _rx, events) = app_with_events();
    let parent = spawn_agent(&mut app, &events, "a1", "general");
    let sibling = spawn_agent(&mut app, &events, "a2", "explore");
    let nested = kage_core::SessionId::new();
    let spawned = kage_core::protocol::HostEvent::AgentSpawned {
        parent,
        tool_call_id: kage_core::ToolCallId::new("n1"),
        agent: "test".into(),
        description: "run the provider tests".into(),
        swarm: None,
        background: false,
    };
    send_to(&mut app, &events, nested, vec![spawned.into()]);
    for session in [parent, sibling, nested] {
        send_to(
            &mut app,
            &events,
            session,
            vec![kage_core::protocol::HostEvent::RunStarted.into()],
        );
    }
    let depths: Vec<(usize, String)> = pinned(&app)
        .into_iter()
        .map(|(depth, agent, _)| (depth, agent))
        .collect();
    assert_eq!(
        depths,
        [
            (1, "general".to_owned()),
            (2, "test".to_owned()),
            (1, "explore".to_owned()),
        ]
    );
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let rows = snapshot_rows(&terminal);
    let general = rows
        .iter()
        .position(|r| r.contains(" general  general task"))
        .unwrap();
    assert!(rows[general + 1].starts_with("    "), "{rows:#?}");
    assert!(rows[general + 1].contains(" test "), "{rows:#?}");
    assert!(rows[general + 3].starts_with('\u{256d}'), "{rows:#?}");
}

#[test]
fn the_pinned_list_hides_while_the_approval_panel_is_open() {
    let (mut app, _rx, events) = app_with_events();
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    send_to(
        &mut app,
        &events,
        child,
        vec![kage_core::protocol::HostEvent::RunStarted.into()],
    );
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let pinned_row = |app: &mut App, terminal: &mut Terminal<TestBackend>| {
        app.render_into(terminal).unwrap();
        snapshot_rows(terminal)
            .into_iter()
            .any(|r| r.contains("explore  explore task"))
    };
    assert!(pinned_row(&mut app, &mut terminal));
    send_to(
        &mut app,
        &events,
        child,
        vec![shell_start("c1"), permission_request("c1", 4)],
    );
    assert!(app.approval_panel.is_some());
    assert!(app.agent_rows().is_empty());
    assert!(!pinned_row(&mut app, &mut terminal));
    app.answer_permission(PermissionDecision::AllowOnce);
    assert!(pinned_row(&mut app, &mut terminal));
}

/// A modeless App with one running `explore` agent on screen.
fn focused_app() -> (
    App,
    mpsc::Receiver<RunRequest>,
    mpsc::Sender<kage_core::protocol::Envelope>,
    kage_core::SessionId,
) {
    let (mut app, rx, events) = app_with_events();
    app.set_editor_modeless(true);
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    send_to(
        &mut app,
        &events,
        child,
        vec![kage_core::protocol::HostEvent::RunStarted.into()],
    );
    app.focus_agent(child);
    assert_eq!(app.focus, Some(child));
    (app, rx, events, child)
}

#[test]
fn a_queued_skill_in_an_agent_view_is_refused_before_it_is_sent() {
    let (mut app, rx, _events, _child) = focused_app();
    app.set_skills(vec![kage_core::skills::Skill {
        name: "plain".into(),
        description: "fixture".into(),
        body: "just do the thing".into(),
        disable_model_invocation: false,
        path: std::path::PathBuf::from("/skills/fixture"),
    }]);
    let _ = app.handle_submit("/plain now".into(), true);
    assert!(rx_idle(&rx), "nothing reaches the engine");
    assert_eq!(app.input.text(), "/plain now", "the prompt stays to edit");
}

fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        app.handle_key(key(c));
    }
}

fn text_delta(text: &str) -> kage_core::protocol::Event {
    kage_core::LoopEvent::TextDelta {
        id: kage_core::MessageId::new(),
        delta: text.into(),
    }
    .into()
}

#[test]
fn focusing_shows_the_agent_and_going_back_restores_the_main_scroll() {
    let (mut app, _rx, events, child) = focused_app();
    app.set_focus(None);
    {
        let mut buf = lock(&app.root_buffer);
        for n in 0..40 {
            buf.push_user(format!("main line {n}"));
        }
    }
    rendered(&mut app, 60, 16);
    app.scroll_by(-10);
    let scroll = lock(&app.buffer).scroll();
    assert!(scroll.is_some());
    send_to(&mut app, &events, child, vec![text_delta("child reply")]);

    app.focus_agent(child);
    assert!(Arc::ptr_eq(&app.buffer, &app.agent_buffers[&child]));
    let rows = rendered(&mut app, 60, 16);
    assert!(rows.iter().any(|r| r.contains("child reply")), "{rows:#?}");
    assert!(rows.iter().all(|r| !r.contains("main line")), "{rows:#?}");

    app.leave_agent();
    assert_eq!(app.focus, None);
    assert!(Arc::ptr_eq(&app.buffer, &app.root_buffer));
    assert_eq!(lock(&app.buffer).scroll(), scroll);
}

#[test]
fn agent_deltas_repaint_while_focused() {
    let (mut app, _rx, events, child) = focused_app();
    rendered(&mut app, 60, 16);
    events
        .send(envelope(child, 9, text_delta("fresh")))
        .unwrap();
    assert!(app.drain_engine_events());
    let rows = rendered(&mut app, 60, 16);
    assert!(rows.iter().any(|r| r.contains("fresh")), "{rows:#?}");
}

#[test]
fn enter_steers_the_focused_agent_and_tab_keeps_its_draft() {
    let (mut app, rx, _events, child) = focused_app();
    type_text(&mut app, "also defaults");
    app.handle_key(code(KeyCode::Enter));
    type_text(&mut app, "then routes");
    app.handle_key(code(KeyCode::Tab));
    assert_eq!(
        resolutions(&rx),
        [RunRequest::Submit {
            text: "also defaults".into(),
            images: Vec::new(),
            pastes: Box::default(),
            queue: false,
            session: Some(child),
        }]
    );
    assert_eq!(app.input.text(), "then routes");
}

#[test]
fn esc_in_an_agent_view_goes_back_without_interrupting_or_clearing() {
    let (mut app, rx, _events, child) = focused_app();
    lock(app.session_usage.as_ref().unwrap()).working = true;
    type_text(&mut app, "draft");
    app.handle_key(code(KeyCode::Esc));
    assert_eq!(app.focus, None);
    assert!(rx_idle(&rx), "nothing was interrupted");
    app.focus_agent(child);
    assert_eq!(app.input().text(), "draft", "esc never eats the draft");
}

#[test]
fn ctrl_c_in_an_agent_view_stops_it_while_running_and_goes_back_when_idle() {
    let (mut app, rx, events, child) = focused_app();
    assert_eq!(app.handle_key(ctrl('c')), None);
    assert_eq!(
        rx.try_recv(),
        Ok(RunRequest::Cancel {
            session: Some(child)
        })
    );
    assert_eq!(app.focus, Some(child));
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Cancelled)],
    );
    assert_eq!(app.handle_key(ctrl('c')), None);
    assert_eq!(app.focus, None);
    assert!(rx_idle(&rx));
    assert_eq!(app.handle_key(ctrl('c')), None, "the main view arms quit");
    assert_eq!(app.footer_hint(), "ctrl+c again to quit");
    assert_eq!(app.handle_key(ctrl('c')), Some(AppExit::Quit));
}

#[test]
fn vim_normal_esc_goes_back_from_an_agent_view() {
    let (mut app, rx, _events, _child) = focused_app();
    app.set_editor_modeless(false);
    app.handle_key(code(KeyCode::Esc));
    assert_eq!(app.input().mode(), Mode::Normal);
    assert!(app.focus.is_some(), "insert Esc only leaves insert mode");
    app.handle_key(code(KeyCode::Esc));
    assert_eq!(app.focus, None);
    assert!(rx_idle(&rx));
}

#[test]
fn pending_rows_show_in_the_view_of_their_session() {
    let (mut app, _rx, events, child) = focused_app();
    lock(app.session_usage.as_ref().unwrap()).working = true;
    type_text(&mut app, "to explore");
    app.handle_key(code(KeyCode::Enter));
    app.set_focus(None);
    type_text(&mut app, "to main");
    app.handle_key(code(KeyCode::Tab));
    let main_rows = pending_rows(&mut app);
    assert_eq!(main_rows.len(), 1);
    assert!(main_rows[0].starts_with("  > to main"), "{main_rows:#?}");

    app.focus_agent(child);
    let agent_rows = pending_rows(&mut app);
    assert_eq!(agent_rows.len(), 1);
    assert!(
        agent_rows[0].starts_with("  > to explore"),
        "{agent_rows:#?}"
    );
    send_to(&mut app, &events, child, vec![user_message("to explore")]);
    assert!(pending_rows(&mut app).is_empty());
    app.set_focus(None);
    assert_eq!(pending_rows(&mut app), main_rows);
}

#[test]
fn the_breadcrumb_names_the_agent_and_the_main_view_has_no_header() {
    let (mut app, _rx, _events, _child) = focused_app();
    let rows = rendered(&mut app, 100, 20);
    assert!(
        rows[0].starts_with(" kage > explore: explore task  running \u{b7} 0s \u{b7} 0 tools"),
        "{rows:#?}"
    );
    app.set_focus(None);
    let rows = rendered(&mut app, 100, 20);
    assert!(rows.iter().all(|r| !r.contains("kage >")), "{rows:#?}");
}

#[test]
fn a_running_agent_takes_steering_and_a_finished_one_is_read_only() {
    let (mut app, rx, events, child) = focused_app();
    let rows = rendered(&mut app, 80, 16);
    assert!(
        rows.iter()
            .any(|r| r.starts_with("\u{2502} \u{203a} Steer explore")),
        "{rows:#?}"
    );
    assert_eq!(
        app.footer_hint(),
        "enter steers \u{b7} esc back \u{b7} ctrl+c stops"
    );
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    let rows = rendered(&mut app, 80, 16);
    assert!(
        !rows
            .iter()
            .any(|r| r.contains("explore") && r.starts_with('\u{2502}')),
        "no input box shows: {rows:#?}"
    );
    assert_eq!(app.agent_placeholder(), None);
    assert_eq!(app.footer_hint(), "esc to go back");
    type_text(&mut app, "one more");
    app.handle_key(code(KeyCode::Enter));
    assert!(rx_idle(&rx), "nothing reaches the engine");
    assert_eq!(app.input.text(), "");
}

#[test]
fn a_read_only_view_restores_the_whole_hidden_draft() {
    let (mut app, _rx, events, child) = focused_app();
    app.input.attach_image(crate::image::AttachedImage {
        source: kage_core::MediaSource::Base64 {
            data: "AAAA".into(),
        },
        mime: "image/png".into(),
        label: "shot.png".into(),
        bytes: 3,
    });
    assert_eq!(app.input.attached().len(), 1);
    assert!(app.input.text().contains("image #1"));
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.focused_read_only());

    app.handle_key(code(KeyCode::Backspace));

    assert!(
        app.input.text().contains("image #1"),
        "the chip text comes back: {:?}",
        app.input.text()
    );
    assert_eq!(
        app.input.attached().len(),
        1,
        "the image backing the chip comes back with it"
    );
    assert_eq!(
        app.input.cursor(),
        app.input.text().len(),
        "the cursor comes back with the draft"
    );
}

#[test]
fn read_only_vim_visual_mode_does_not_leak() {
    let (mut app, _rx, events, child) = focused_app();
    app.set_editor_modeless(false);
    app.handle_key(code(KeyCode::Esc));
    assert_eq!(app.input().mode(), Mode::Normal);
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );

    app.handle_key(code(KeyCode::Char('v')));

    assert_eq!(
        app.input().mode(),
        Mode::Normal,
        "v must not change the hidden editor mode"
    );
}

#[test]
fn read_only_keymap_timeout_does_not_leave_a_pending_grammar_key() {
    let (mut app, _rx, events, child) = focused_app();
    app.set_editor_modeless(false);
    app.handle_key(code(KeyCode::Esc));
    assert_eq!(app.input().mode(), Mode::Normal);
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );

    app.handle_key(key('g'));
    app.apply_keeping_read_only_draft(|app| {
        app.tick_keymap(Instant::now() + Duration::from_secs(2))
    });

    assert!(
        !app.input().has_pending(),
        "the hidden grammar starts clean"
    );
}

#[test]
fn read_only_enter_does_not_submit_or_duplicate_the_hidden_draft() {
    let (mut app, rx, events, child) = focused_app();
    type_text(&mut app, "hello");
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );

    app.handle_key(code(KeyCode::Enter));

    assert!(rx_idle(&rx), "a finished agent takes no prompt");
    assert_eq!(app.input.text(), "hello", "the hidden draft is unchanged");
}

#[test]
fn read_only_enter_does_not_run_a_hidden_shell_command() {
    let (mut app, rx, events, child) = focused_app();
    type_text(&mut app, "!echo hi");
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.focused_read_only());

    app.handle_key(code(KeyCode::Enter));

    assert!(rx_idle(&rx), "a finished agent view runs no hidden shell");
    assert_eq!(app.focus, Some(child), "the view stays on the agent");
    assert_eq!(
        app.input.text(),
        "echo hi",
        "the hidden shell draft comes back"
    );
    assert!(app.input().shell_armed(), "shell mode comes back with it");
}

#[test]
fn read_only_enter_does_not_run_a_hidden_slash_command() {
    let (mut app, _rx, events, child) = focused_app();
    type_text(&mut app, "/clear");
    send_to(&mut app, &events, child, vec![text_delta("hello")]);
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.focused_read_only());
    let before = lock(&app.buffer).blocks().len();
    assert!(before > 0, "the agent buffer has a block to clear");

    app.handle_key(code(KeyCode::Enter));

    assert_eq!(
        lock(&app.buffer).blocks().len(),
        before,
        "a hidden slash command must not run"
    );
    assert_eq!(
        app.input.text(),
        "/clear",
        "the hidden command comes back as a draft"
    );
}

#[test]
fn clicking_a_pinned_row_focuses_its_agent() {
    let (mut app, _rx, _events, child) = focused_app();
    app.set_focus(None);
    let rows = rendered(&mut app, 80, 24);
    let row = rows
        .iter()
        .position(|r| r.contains("explore  explore task"))
        .unwrap();
    app.mouse_down(u16::try_from(row).unwrap(), 10);
    assert_eq!(app.focus, Some(child));
}

#[test]
fn the_main_session_change_while_focused_returns_to_the_main_view() {
    let (mut app, _rx, events, _child) = focused_app();
    feed(
        &mut app,
        &events,
        vec![
            kage_core::protocol::HostEvent::SessionChanged {
                path: std::path::PathBuf::from("/tmp/s.jsonl"),
                title: None,
                timeline: Vec::new(),
                compacted_agents: Vec::new(),
            }
            .into(),
        ],
    );
    assert_eq!(app.focus, None);
    assert!(Arc::ptr_eq(&app.buffer, &app.root_buffer));
    assert!(app.agent_buffers.is_empty());
}

#[test]
fn search_matches_reset_on_a_focus_change() {
    let (mut app, _rx, _events, child) = focused_app();
    app.set_focus(None);
    lock(&app.root_buffer).push_user("needle here");
    app.search_pattern = Some("needle".into());
    app.refresh_search_matches();
    assert_eq!(app.search_matches().len(), 1);
    app.focus_agent(child);
    assert_eq!(app.search_pattern, None);
    assert!(app.search_matches().is_empty());
}

#[test]
fn another_agents_approval_still_opens_while_focused() {
    let (mut app, _rx, events, _child) = focused_app();
    let other = spawn_agent(&mut app, &events, "a2", "general");
    send_to(
        &mut app,
        &events,
        other,
        vec![
            kage_core::protocol::HostEvent::RunStarted.into(),
            shell_start("c1"),
            permission_request("c1", 8),
        ],
    );
    assert!(app.approval_panel.is_some());
    let rows = rendered(&mut app, 80, 24);
    assert!(
        rows.iter()
            .any(|r| r.contains("general: general task \u{b7} Run this command?")),
        "{rows:#?}"
    );
}

#[test]
fn an_agents_server_grant_reaches_the_panel() {
    let (mut app, _rx, events, _child) = focused_app();
    let other = spawn_agent(&mut app, &events, "a2", "general");
    send_to(
        &mut app,
        &events,
        other,
        vec![
            kage_core::protocol::HostEvent::PermissionRequested {
                request_id: kage_core::protocol::RequestId(9),
                tool_call_id: None,
                tool: "github__create_issue".into(),
                subject: "{}".into(),
                input: serde_json::json!({ "title": "t" }),
                grant: kage_core::protocol::PermissionGrant::Server("github".into()),
            }
            .into(),
        ],
    );
    let rows = rendered(&mut app, 100, 30).join("\n");
    assert!(
        rows.contains("s  Yes, and allow all github tools for the rest of this session"),
        "{rows}"
    );
}

/// An App with a running `general` agent that started a `test` agent,
/// and a finished `explore` agent. Returns the three sessions in that
/// order.
fn agents_app() -> (
    App,
    mpsc::Receiver<RunRequest>,
    mpsc::Sender<kage_core::protocol::Envelope>,
    [kage_core::SessionId; 3],
) {
    let (mut app, rx, events) = app_with_events();
    app.set_editor_modeless(true);
    let general = spawn_agent(&mut app, &events, "a1", "general");
    let explore = spawn_agent(&mut app, &events, "a2", "explore");
    let test = kage_core::SessionId::new();
    let spawned = kage_core::protocol::HostEvent::AgentSpawned {
        parent: general,
        tool_call_id: kage_core::ToolCallId::new("n1"),
        agent: "test".into(),
        description: "run the provider tests".into(),
        swarm: None,
        background: false,
    };
    send_to(&mut app, &events, test, vec![spawned.into()]);
    for session in [general, test] {
        send_to(
            &mut app,
            &events,
            session,
            vec![kage_core::protocol::HostEvent::RunStarted.into()],
        );
    }
    send_to(
        &mut app,
        &events,
        explore,
        vec![
            kage_core::protocol::HostEvent::RunStarted.into(),
            run_ended(kage_core::protocol::RunOutcome::Completed),
        ],
    );
    (app, rx, events, [general, test, explore])
}

/// Whether the agents list is open in the band.
fn agents_list_open(app: &App) -> bool {
    app.ivy_surface == Some(IvySurface::Agents) && app.ivy_open()
}

#[test]
fn agents_list_rows_list_the_main_session_then_the_tree() {
    use crate::overlay::AgentsRowState;
    let (app, _rx, _events, [general, test, explore]) = agents_app();
    let rows: Vec<_> = app
        .agents_list_rows()
        .into_iter()
        .map(|r| (r.session, r.depth, r.name, r.state))
        .collect();
    assert_eq!(
        rows,
        [
            (None, 0, "kage".to_owned(), AgentsRowState::Idle),
            (
                Some(general),
                1,
                "general".to_owned(),
                AgentsRowState::Running
            ),
            (Some(test), 2, "test".to_owned(), AgentsRowState::Running),
            (Some(explore), 1, "explore".to_owned(), AgentsRowState::Done),
        ]
    );
}

#[test]
fn enter_in_the_agents_list_opens_an_agent_or_the_main_view() {
    let (mut app, _rx, _events, [_, _, explore]) = agents_app();
    app.handle_key(ctrl('t'));
    assert!(agents_list_open(&app));
    for _ in 0..3 {
        app.handle_key(code(KeyCode::Down));
    }
    app.handle_key(code(KeyCode::Enter));
    assert!(!agents_list_open(&app));
    assert_eq!(app.focus, Some(explore), "a finished agent opens too");

    app.handle_key(ctrl('t'));
    assert_eq!(app.ivy_selected_value(), Some(explore.to_string()));
    app.handle_key(code(KeyCode::Home));
    app.handle_key(code(KeyCode::Enter));
    assert_eq!(app.focus, None);
    assert!(Arc::ptr_eq(&app.buffer, &app.root_buffer));
}

#[test]
fn x_stops_the_selected_agent_and_slash_filters_instead() {
    let (mut app, rx, _events, [general, _, explore]) = agents_app();
    app.handle_key(ctrl('t'));
    app.handle_key(key('j'));
    assert_eq!(app.ivy_selected_value(), Some(general.to_string()));
    app.handle_key(key('x'));
    assert!(rx_idle(&rx), "stopping asks first");
    app.handle_key(key('y'));
    assert_eq!(
        rx.try_recv(),
        Ok(RunRequest::Cancel {
            session: Some(general)
        })
    );

    app.handle_key(ctrl('t'));
    let finished = explore.to_string();
    assert!(
        app.ivy
            .as_mut()
            .unwrap()
            .select_matching(|candidate| crate::app::ivy::candidate_value(candidate) == finished)
    );
    app.handle_key(key('x'));
    assert!(
        app.plugin_overlay.is_none(),
        "a finished agent offers no stop"
    );
    let rows = rendered(&mut app, 100, 30);
    assert!(
        rows.iter()
            .any(|r| r.contains("Stop agent is not available here")),
        "{rows:#?}"
    );

    app.handle_key(key('/'));
    for c in "explore".chars() {
        app.handle_key(key(c));
    }
    assert_eq!(app.ivy.as_ref().unwrap().query(), "explore");
    assert!(app.plugin_overlay.is_none(), "a filter takes the letters");
    app.handle_key(code(KeyCode::Esc));
    assert!(agents_list_open(&app), "esc leaves the filter first");
    assert_eq!(app.ivy.as_ref().unwrap().query(), "");
    app.handle_key(code(KeyCode::Esc));
    assert!(!agents_list_open(&app));
}

#[test]
fn the_agents_list_stops_the_selected_agent_once_confirmed() {
    let (mut app, rx, _events, [general, _, explore]) = agents_app();
    app.handle_key(ctrl('t'));
    app.handle_key(code(KeyCode::Down));
    app.handle_key(alt('o'));
    app.handle_key(code(KeyCode::Down));
    app.handle_key(code(KeyCode::Enter));
    assert!(rx_idle(&rx), "stopping asks first");
    app.handle_key(key('y'));
    assert_eq!(
        rx.try_recv(),
        Ok(RunRequest::Cancel {
            session: Some(general)
        })
    );
    assert_eq!(app.focus, None);

    app.handle_key(ctrl('t'));
    let finished = explore.to_string();
    assert!(
        app.ivy
            .as_mut()
            .unwrap()
            .select_matching(|candidate| crate::app::ivy::candidate_value(candidate) == finished)
    );
    app.handle_key(alt('o'));
    app.handle_key(code(KeyCode::Down));
    app.handle_key(code(KeyCode::Enter));
    app.handle_key(key('y'));
    assert!(rx_idle(&rx), "a finished agent offers no stop");
}

#[test]
fn the_agents_list_stops_every_live_agent_once_confirmed() {
    let (mut app, rx, _events, [general, test, _]) = agents_app();
    app.handle_key(ctrl('t'));
    app.handle_key(alt('o'));
    app.handle_key(code(KeyCode::Down));
    app.handle_key(code(KeyCode::Down));
    app.handle_key(code(KeyCode::Enter));
    assert!(rx_idle(&rx), "stopping asks first");
    app.handle_key(key('y'));
    let stopped: Vec<_> = rx.try_iter().collect();
    assert_eq!(
        stopped,
        [
            RunRequest::Cancel {
                session: Some(general)
            },
            RunRequest::Cancel {
                session: Some(test)
            },
        ]
    );
}

#[test]
fn slash_agents_opens_the_agents_list_and_help_lists_its_key() {
    let (mut app, _rx, _events, _) = agents_app();
    let registry: Vec<&CommandSpec> = BUILTIN_COMMANDS.iter().collect();
    let result = app.run_command_validated("agents", &registry);
    assert!(matches!(result, CommandResult::Done(None)), "{result:?}");
    assert!(agents_list_open(&app));
    app.close_ivy();

    app.open_help();
    let rows = app.help_overlay.as_ref().unwrap().mapped_rows();
    assert!(rows.contains(&("ctrl+t", "agents")), "{rows:?}");
}

#[test]
fn a_session_without_agents_opens_no_agents_list() {
    let (mut app, _rx, events) = app_with_events();
    feed(&mut app, &events, vec![text_delta("hi")]);
    app.handle_key(ctrl('t'));
    assert!(!agents_list_open(&app));
}

#[test]
fn the_agents_list_fits_80_by_24_and_stays_live() {
    use kage_core::protocol::{HostEvent, Usage};
    let (mut app, _rx, events, [general, _, _]) = agents_app();
    app.handle_key(ctrl('t'));
    let rows = rendered(&mut app, 80, 24);
    let row = |rows: &[String], text: &str| {
        rows.iter()
            .find(|r| r.contains(text))
            .cloned()
            .unwrap_or_else(|| panic!("no row with {text}: {rows:#?}"))
    };
    assert!(row(&rows, "1 of 4").contains(" Agents \u{b7} 2 running \u{b7} 1 done "));
    row(&rows, "x stop \u{b7} X stop all");
    assert!(row(&rows, "main session").contains(" \u{203a}   kage"));
    row(&rows, "  test   run the provider tests");
    assert!(row(&rows, "explore  explore task").contains("   * explore"));
    row(&rows, "enter to open");

    let usage = Usage {
        total: kage_core::event::TokenUsage {
            input: 1_200,
            output: 300,
            ..kage_core::event::TokenUsage::default()
        },
        cost: 0.05,
        ..Usage::default()
    };
    send_to(
        &mut app,
        &events,
        general,
        vec![
            HostEvent::UsageUpdated { usage }.into(),
            shell_start("c1"),
            permission_request("c1", 5),
        ],
    );
    let rows = rendered(&mut app, 120, 40);
    let waiting = row(&rows, "general  general task");
    assert!(waiting.contains("   ! general"), "{waiting}");
    assert!(waiting.contains("in 1.2k  out 300  $0.05"), "{waiting}");
    assert!(row(&rows, " Agents \u{b7}").contains("1 running \u{b7} 1 waiting \u{b7} 1 done"));
    row(&rows, "Run this command?");
}

#[test]
fn the_more_row_and_the_working_hint_name_the_agents_key() {
    let check = |mut app: App, events: &mpsc::Sender<kage_core::protocol::Envelope>, key: &str| {
        app.set_editor_modeless(true);
        app.set_session_usage(crate::usage::shared_session_usage());
        lock(app.session_usage.as_ref().unwrap()).working = true;
        for n in 1..=6 {
            let child = spawn_agent(&mut app, events, &format!("a{n}"), "explore");
            send_to(
                &mut app,
                events,
                child,
                vec![kage_core::protocol::HostEvent::RunStarted.into()],
            );
        }
        let rows = rendered(&mut app, 80, 24);
        let more = format!("  +2 more \u{b7} {key} for agents");
        assert!(rows.contains(&more), "{rows:#?}");
        assert_eq!(
            app.footer_hint(),
            format!("{key} for agents \u{b7} esc to interrupt")
        );
    };
    let (app, _rx, events) = app_with_events();
    check(app, &events, "ctrl+t");

    let (mut app, _rx, _) = app_with_keys(&[
        (kage_core::keymap::Mode::Global, "<C-t>", None),
        (
            kage_core::keymap::Mode::Global,
            "<M-a>",
            Some(act("OpenAgents")),
        ),
    ]);
    let (events, events_rx) = mpsc::channel();
    app.set_engine_events(events_rx);
    check(app, &events, "alt+a");
}

#[test]
fn pinned_agents_follow_their_cards_and_finished_ones_leave_the_queue_hint() {
    let (mut app, _rx, events) = app_with_events();
    app.set_editor_modeless(true);
    lock(app.session_usage.as_ref().unwrap()).working = true;
    let input = |agent: &str| serde_json::json!({ "agent": agent, "description": format!("{agent} task"), "prompt": "go" });
    feed(
        &mut app,
        &events,
        ["c1", "c2"]
            .into_iter()
            .zip(["first", "second"])
            .map(|(id, agent)| {
                kage_core::LoopEvent::ToolCallStart {
                    id: kage_core::ToolCallId::new(id),
                    name: "agent".into(),
                    input_partial: input(agent),
                }
                .into()
            })
            .collect(),
    );
    let mut children = Vec::new();
    for (id, agent) in [("c2", "second"), ("c1", "first")] {
        let child = kage_core::SessionId::new();
        let spawned = kage_core::protocol::HostEvent::AgentSpawned {
            parent: app.active_session.unwrap(),
            tool_call_id: kage_core::ToolCallId::new(id),
            agent: agent.into(),
            description: format!("{agent} task"),
            swarm: None,
            background: false,
        };
        send_to(&mut app, &events, child, vec![spawned.into()]);
        children.push(child);
    }
    let names: Vec<String> = app.agent_rows().into_iter().map(|r| r.agent).collect();
    assert_eq!(names, ["first", "second"]);
    assert!(app.footer_hint().starts_with("ctrl+t for agents"));
    for child in children {
        send_to(
            &mut app,
            &events,
            child,
            vec![
                kage_core::protocol::HostEvent::RunStarted.into(),
                run_ended(kage_core::protocol::RunOutcome::Completed),
            ],
        );
    }
    assert_eq!(
        app.footer_hint(),
        "tab for after the run \u{b7} esc to interrupt"
    );
}

#[test]
fn finished_agents_leave_a_summary_row_whose_click_opens_the_list() {
    let (mut app, _rx, events) = app_with_events();
    app.set_editor_modeless(true);
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    send_to(
        &mut app,
        &events,
        child,
        vec![
            kage_core::protocol::HostEvent::RunStarted.into(),
            run_ended(kage_core::protocol::RunOutcome::Completed),
        ],
    );
    assert!(app.agent_rows().is_empty(), "no agent is live");
    let rows = rendered(&mut app, 80, 24);
    let summary = rows
        .iter()
        .position(|r| r.contains("1 agent \u{b7} ctrl+t for agents"))
        .expect("summary row missing");
    app.mouse_down(u16::try_from(summary).unwrap(), 10);
    assert!(agents_list_open(&app), "the click opens the list");
    let rows = rendered(&mut app, 80, 24);
    assert!(
        rows.iter().all(|r| !r.contains("1 agent \u{b7}")),
        "the open list replaces the summary row: {rows:#?}"
    );
}

#[test]
fn live_pinned_rows_leave_no_summary_row() {
    let (mut app, _rx, _events, _) = agents_app();
    assert!(!app.agent_rows().is_empty());
    let rows = rendered(&mut app, 80, 24);
    let above_footer = &rows[..rows.len() - 2];
    assert!(
        above_footer.iter().all(|r| !r.contains(" for agents")),
        "{rows:#?}"
    );
}

#[test]
fn each_view_keeps_its_own_draft() {
    let (mut app, _rx, _events, child) = focused_app();
    app.set_focus(None);
    type_text(&mut app, "main words");
    app.focus_agent(child);
    assert_eq!(app.input.text(), "", "the main draft stays behind");
    type_text(&mut app, "agent words");
    app.set_focus(None);
    assert_eq!(app.input.text(), "main words");
    app.focus_agent(child);
    assert_eq!(
        app.input.text(),
        "agent words",
        "clearing hit only the main draft"
    );
}

/// The duration on the finished row of the tool call `id` in `buffer`.
fn result_duration(buffer: &SharedBuffer, id: &str) -> Option<u64> {
    let buf = buffer.lock().unwrap();
    buf.blocks()
        .iter()
        .rev()
        .find_map(|b| match b.as_ref() {
            crate::buffer::Block::ToolResult {
                call_id,
                duration_ms,
                ..
            } if call_id == id => Some(*duration_ms),
            _ => None,
        })
        .expect("tool result present")
}

fn agent_call_end(id: &str) -> kage_core::protocol::Event {
    kage_core::LoopEvent::ToolCallEnd {
        id: kage_core::ToolCallId::new(id),
        output: kage_core::ToolOutput {
            text: "<agent name=\"explore\" session=\"x\" state=\"completed\">\nok\n</agent>".into(),
            ..kage_core::ToolOutput::default()
        },
    }
    .into()
}

#[test]
fn a_queued_agent_card_has_no_timer_and_times_its_run_once_started() {
    use crate::view::tool_view::ToolPhase;
    let (mut app, _rx, events) = app_with_events();
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    // The spawn must not drag the running call back to queued; the
    // child itself still shows as queued on its card.
    assert_eq!(tool_phase(&app, "a1"), ToolPhase::Running);
    let rows = rendered(&mut app, 100, 24);
    let card = rows.iter().find(|r| r.contains("Agent explore")).unwrap();
    assert!(card.contains("explore task"), "{rows:#?}");
    assert!(rows.iter().any(|r| r.contains("queued")), "{rows:#?}");

    send_to(
        &mut app,
        &events,
        child,
        vec![kage_core::protocol::HostEvent::RunStarted.into()],
    );
    assert_eq!(tool_phase(&app, "a1"), ToolPhase::Running);
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    feed(&mut app, &events, vec![agent_call_end("a1")]);
    let took = app.agents.get(child).unwrap().took.unwrap();
    assert_eq!(
        result_duration(&app.buffer, "a1"),
        Some(u64::try_from(took.as_millis()).unwrap()),
        "the card shows the agent's own time"
    );
}

#[test]
fn an_agent_stopped_while_queued_times_no_card() {
    let (mut app, _rx, events) = app_with_events();
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    feed(&mut app, &events, vec![agent_call_end("a1")]);
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Cancelled)],
    );
    // The call row times the tool call itself; the child that never
    // ran contributes no time to any card.
    let row = app
        .agents_list_rows()
        .into_iter()
        .find(|r| r.session == Some(child))
        .unwrap();
    assert_eq!(row.elapsed_ms, None);
}

#[test]
fn allowing_a_tool_for_the_session_answers_its_queued_asks() {
    use crate::view::tool_view::ToolPhase;
    let (mut app, rx, events) = app_with_events();
    let read = |id: &str, request: u64| -> kage_core::protocol::Event {
        kage_core::protocol::HostEvent::PermissionRequested {
            request_id: kage_core::protocol::RequestId(request),
            tool_call_id: Some(kage_core::ToolCallId::new(id)),
            tool: "grep".into(),
            subject: "x".into(),
            input: serde_json::json!({ "pattern": "x" }),
            grant: kage_core::protocol::PermissionGrant::Tool,
        }
        .into()
    };
    feed(
        &mut app,
        &events,
        vec![
            shell_start("c1"),
            shell_start("c2"),
            shell_start("c3"),
            read("c1", 1),
            permission_request("c2", 2),
            read("c3", 3),
        ],
    );
    app.approval_key_at(key('s'), past_guard());
    let resolve = |request: u64, decision| RunRequest::ResolvePermission {
        request_id: kage_core::protocol::RequestId(request),
        decision,
    };
    assert_eq!(
        resolutions(&rx),
        [
            resolve(1, PermissionDecision::AllowSession),
            resolve(3, PermissionDecision::AllowOnce),
        ]
    );
    assert_eq!(tool_phase(&app, "c1"), ToolPhase::Approved);
    assert_eq!(tool_phase(&app, "c3"), ToolPhase::Approved);
    assert_eq!(tool_phase(&app, "c2"), ToolPhase::Waiting);
    assert_eq!(
        app.pending_permission.as_ref().map(|a| a.tool.as_str()),
        Some("shell")
    );
    assert!(app.permission_queue.is_empty());
    let rows = rendered(&mut app, 100, 30);
    assert!(rows.iter().any(|r| r.ends_with("approved")), "{rows:#?}");
}

#[test]
fn the_working_row_counts_only_the_agents_directly_under_the_view() {
    let (mut app, _rx, _events, [general, _, _]) = agents_app();
    app.run_started = Instant::now().checked_sub(Duration::from_secs(5));
    let label = |app: &App| app.activity_label(&lock(&app.buffer), 100).unwrap();
    assert!(
        label(&app).starts_with("Waiting for 1 agent ("),
        "{}",
        label(&app)
    );
    app.focus_agent(general);
    assert!(
        label(&app).starts_with("Waiting for 1 agent ("),
        "{}",
        label(&app)
    );
}

#[test]
fn ctrl_t_opens_the_agents_list_over_an_approval_that_answers_once_it_closes() {
    let (mut app, rx, events, [general, _, _]) = agents_app();
    send_to(
        &mut app,
        &events,
        general,
        vec![shell_start("c1"), permission_request("c1", 5)],
    );
    assert!(app.approval_panel.is_some());
    app.handle_key(ctrl('t'));
    assert!(agents_list_open(&app));
    app.handle_key(code(KeyCode::Down));
    assert_eq!(app.ivy_selected_value(), Some(general.to_string()));
    app.handle_key(key('n'));
    assert!(resolutions(&rx).is_empty(), "the list takes the keys");
    let rows = rendered(&mut app, 100, 30);
    assert!(
        rows.iter()
            .any(|r| r.contains("Agents \u{b7} 1 running \u{b7} 1 waiting")),
        "{rows:#?}"
    );
    assert!(
        rows.iter().any(|r| r.contains("Run this command?")),
        "the approval shows under the list: {rows:#?}"
    );
    app.handle_key(code(KeyCode::Esc));
    assert!(!agents_list_open(&app));
    // dispatch_key reads the clock itself, so the guard has to elapse
    // in real time here.
    std::thread::sleep(crate::overlay::approval::TYPE_AHEAD_GUARD);
    app.handle_key(key('y'));
    assert_eq!(
        resolutions(&rx),
        [RunRequest::ResolvePermission {
            request_id: kage_core::protocol::RequestId(5),
            decision: PermissionDecision::AllowOnce,
        }]
    );
}

#[test]
fn the_main_row_names_the_first_prompt_until_a_title_arrives() {
    let (mut app, _rx, events) = app_with_events();
    feed(
        &mut app,
        &events,
        vec![user_message("fix the router\nplease")],
    );
    spawn_agent(&mut app, &events, "a1", "explore");
    assert_eq!(app.agents_list_rows()[0].title, "fix the router");
}

/// A resumed main session whose history holds one finished `explore`
/// agent, with a loader that serves its transcript. Returns the agent's
/// session.
fn resumed_app() -> (
    App,
    mpsc::Receiver<RunRequest>,
    mpsc::Sender<kage_core::protocol::Envelope>,
    kage_core::SessionId,
) {
    let (mut app, rx, events) = app_with_events();
    app.set_editor_modeless(true);
    let child = kage_core::SessionId::new();
    let call = kage_core::Message::new(
        kage_core::Role::Assistant,
        vec![kage_core::Content::ToolCall {
            id: kage_core::ToolCallId::new("a1"),
            name: "agent".into(),
            input: serde_json::json!({ "agent": "explore", "description": "map src" }),
        }],
        None,
    );
    let mut result = kage_core::Message::new(
        kage_core::Role::ToolResult,
        vec![kage_core::Content::ToolResultBlock {
            call_id: kage_core::ToolCallId::new("a1"),
            output: format!(
                "<agent name=\"explore\" session=\"{child}\" state=\"completed\">\nall mapped\n</agent>"
            ),
            is_error: false,
        }],
        None,
    );
    result.ts = call.ts + chrono::Duration::milliseconds(8_800);
    app.set_agent_loader(Box::new(move |session| {
        (session == child).then(|| crate::app::StoredAgent {
            messages: vec![std::sync::Arc::new(kage_core::Message::new(
                kage_core::Role::User,
                vec![kage_core::Content::Text {
                    text: "map everything under src".into(),
                }],
                None,
            ))],
            ..Default::default()
        })
    }));
    feed(
        &mut app,
        &events,
        vec![
            kage_core::protocol::HostEvent::SessionChanged {
                path: std::path::PathBuf::from("/tmp/s.jsonl"),
                title: None,
                timeline: vec![
                    kage_core::protocol::TimelineItem::Message(std::sync::Arc::new(call)),
                    kage_core::protocol::TimelineItem::Message(std::sync::Arc::new(result)),
                ],
                compacted_agents: Vec::new(),
            }
            .into(),
        ],
    );
    (app, rx, events, child)
}

#[test]
fn a_resumed_session_lists_its_agents_and_opens_them_read_only() {
    use crate::overlay::AgentsRowState;
    let (mut app, rx, _events, child) = resumed_app();
    let rows = app.agents_list_rows();
    assert_eq!(rows.len(), 2, "{rows:#?}");
    assert_eq!(rows[1].session, Some(child));
    assert_eq!(rows[1].state, AgentsRowState::Done);
    assert_eq!(rows[1].title, "map src");
    assert_eq!(rows[1].elapsed_ms, Some(8_800));
    assert_eq!(result_duration(&app.buffer, "a1"), Some(8_800));

    app.handle_key(ctrl('t'));
    app.handle_key(code(KeyCode::Down));
    app.handle_key(code(KeyCode::Enter));
    assert_eq!(app.focus, Some(child));
    assert!(lock(&app.buffer).blocks().iter().any(
        |b| matches!(b.as_ref(), crate::buffer::Block::User { text } if text == "map everything under src")
    ));
    assert_eq!(app.agent_placeholder(), None);
    assert_eq!(app.footer_hint(), "esc to go back");
    assert_eq!(app.breadcrumb().unwrap().tool_calls, 0);
    type_text(&mut app, "more please");
    app.handle_key(code(KeyCode::Enter));
    assert!(resolutions(&rx).is_empty(), "nothing reaches the engine");
    assert_eq!(app.input.text(), "", "the hidden input takes no text");
    let rows = rendered(&mut app, 80, 24);
    assert!(
        !rows.iter().any(|r| r.contains("cannot be messaged")),
        "no placeholder shows: {rows:#?}"
    );
    assert!(
        !rows.iter().any(|r| r.contains('\u{2500}')),
        "no input rules either: {rows:#?}"
    );
    app.handle_key(code(KeyCode::Esc));
    assert_eq!(app.focus, None, "keys still act");
}

#[test]
fn a_resume_lists_agents_at_every_depth_with_their_recorded_stats() {
    let (mut app, _rx, events) = app_with_events();
    let (child, grandchild) = (kage_core::SessionId::new(), kage_core::SessionId::new());
    let call = |id: &str, description: &str| {
        kage_core::Message::new(
            kage_core::Role::Assistant,
            vec![kage_core::Content::ToolCall {
                id: kage_core::ToolCallId::new(id),
                name: "agent".into(),
                input: serde_json::json!({ "agent": "explore", "description": description }),
            }],
            None,
        )
    };
    let result = |id: &str, session: kage_core::SessionId| {
        kage_core::Message::new(
            kage_core::Role::ToolResult,
            vec![kage_core::Content::ToolResultBlock {
                call_id: kage_core::ToolCallId::new(id),
                output: format!(
                    "<agent name=\"explore\" session=\"{session}\" state=\"completed\" in=\"1200\" out=\"300\" run_ms=\"4000\">\ndone\n</agent>"
                ),
                is_error: false,
            }],
            None,
        )
    };
    let nested = vec![
        std::sync::Arc::new(call("b1", "map the tests")),
        std::sync::Arc::new(result("b1", grandchild)),
    ];
    app.set_agent_loader(Box::new(move |session| {
        (session == child).then(|| crate::app::StoredAgent {
            messages: nested.clone(),
            ..Default::default()
        })
    }));
    feed(
        &mut app,
        &events,
        vec![
            kage_core::protocol::HostEvent::SessionChanged {
                path: std::path::PathBuf::from("/tmp/s.jsonl"),
                title: None,
                timeline: vec![
                    kage_core::protocol::TimelineItem::Message(std::sync::Arc::new(call(
                        "a1", "map src",
                    ))),
                    kage_core::protocol::TimelineItem::Message(std::sync::Arc::new(result(
                        "a1", child,
                    ))),
                ],
                compacted_agents: Vec::new(),
            }
            .into(),
        ],
    );
    let rows = app.agents_list_rows();
    let deep = rows
        .iter()
        .find(|row| row.session == Some(grandchild))
        .expect("the agent the child started is listed");
    assert_eq!(deep.depth, 2);
    assert_eq!(deep.title, "map the tests");
    assert_eq!(deep.usage.input + deep.usage.output, 1_500);
    assert_eq!(deep.elapsed_ms, Some(4_000));
}

#[test]
fn a_resume_lists_the_agents_its_compactions_summarized() {
    let (mut app, _rx, events) = app_with_events();
    let (child, grandchild) = (kage_core::SessionId::new(), kage_core::SessionId::new());
    let call = |id: &str, description: &str| {
        std::sync::Arc::new(kage_core::Message::new(
            kage_core::Role::Assistant,
            vec![kage_core::Content::ToolCall {
                id: kage_core::ToolCallId::new(id),
                name: "agent".into(),
                input: serde_json::json!({ "agent": "explore", "description": description }),
            }],
            None,
        ))
    };
    let result = |id: &str, session: kage_core::SessionId| {
        std::sync::Arc::new(kage_core::Message::new(
            kage_core::Role::ToolResult,
            vec![kage_core::Content::ToolResultBlock {
                call_id: kage_core::ToolCallId::new(id),
                output: format!(
                    "<agent name=\"explore\" session=\"{session}\" state=\"completed\">\ndone\n</agent>"
                ),
                is_error: false,
            }],
            None,
        ))
    };
    let nested = vec![call("b1", "map the tests"), result("b1", grandchild)];
    app.set_agent_loader(Box::new(move |session| {
        (session == child).then(|| crate::app::StoredAgent {
            compacted_agents: nested.clone(),
            ..Default::default()
        })
    }));
    let summary = std::sync::Arc::new(kage_core::Message::new(
        kage_core::Role::User,
        vec![kage_core::Content::Text {
            text: "summary".into(),
        }],
        None,
    ));
    feed(
        &mut app,
        &events,
        vec![
            kage_core::protocol::HostEvent::SessionChanged {
                path: std::path::PathBuf::from("/tmp/s.jsonl"),
                title: None,
                timeline: vec![
                    kage_core::protocol::TimelineItem::Message(std::sync::Arc::clone(&summary)),
                    kage_core::protocol::TimelineItem::Compaction(
                        kage_core::protocol::CompactionRecord {
                            summarized: 2,
                            kept: 0,
                            before: None,
                            after: None,
                            summary: "summary".into(),
                        },
                    ),
                ],
                compacted_agents: vec![call("a1", "map src"), result("a1", child)],
            }
            .into(),
        ],
    );
    let rows = app.agents_list_rows();
    let listed = |session| rows.iter().any(|row| row.session == Some(session));
    assert!(listed(child), "the root's compacted agent is listed");
    assert!(
        listed(grandchild),
        "and the one the child's compaction summarized"
    );
}

#[test]
fn the_footer_counts_the_agents_under_the_viewed_session() {
    use kage_core::protocol::{HostEvent, Usage};
    let (mut app, _rx, events) = app_with_events();
    {
        let handle = app.session_usage.as_ref().unwrap();
        let mut main = lock(handle);
        main.input_tokens = 100;
        main.total_cost = 1.0;
    }
    let child = spawn_agent(&mut app, &events, "a1", "general");
    let nested = kage_core::SessionId::new();
    let spawned = HostEvent::AgentSpawned {
        parent: child,
        tool_call_id: kage_core::ToolCallId::new("n1"),
        agent: "explore".into(),
        description: "look".into(),
        swarm: None,
        background: false,
    };
    send_to(&mut app, &events, nested, vec![spawned.into()]);
    let usage = |input: u64, cost: f64| Usage {
        total: kage_core::event::TokenUsage {
            input,
            ..kage_core::event::TokenUsage::default()
        },
        context_used: input,
        cost,
        ..Usage::default()
    };
    for (session, input, cost) in [(child, 20, 0.5), (nested, 3, 0.25)] {
        send_to(
            &mut app,
            &events,
            session,
            vec![
                HostEvent::UsageUpdated {
                    usage: usage(input, cost),
                }
                .into(),
            ],
        );
    }

    let main = app.session_usage_snapshot().unwrap();
    assert_eq!(main.input_tokens, 123);
    assert!((main.total_cost - 1.75).abs() < 1e-9);
    app.set_focus(Some(child));
    let viewed = app.session_usage_snapshot().unwrap();
    assert_eq!(viewed.input_tokens, 23);
    assert_eq!(
        viewed.current_context, 20,
        "the context stays the agent's own"
    );
    let rows = app.agents_list_rows();
    assert_eq!(
        rows[0].usage.input, 100,
        "the main row shows the main session"
    );
    assert!((rows[0].cost - 1.0).abs() < 1e-9);

    app.set_focus(None);
    let footer = app.session_usage_snapshot().unwrap();
    let footer = format!(
        "{} \u{b7} {}",
        crate::usage::tokens_label(footer.input_tokens, footer.output_tokens),
        crate::usage::cost_label(footer.total_cost, footer.cost_status).unwrap()
    );
    let summary = crate::overlay::agents::summary(&rows);
    assert!(
        summary.ends_with(&footer),
        "the list adds up to the footer: {summary} vs {footer}"
    );
}

/// Run the main session's background `agent` call `call`, which ends
/// at once, and start the agent it announces. Returns its session.
fn spawn_background(
    app: &mut App,
    events: &mpsc::Sender<kage_core::protocol::Envelope>,
    call: &str,
    agent: &str,
) -> kage_core::SessionId {
    let child = kage_core::SessionId::new();
    let started = kage_core::agent_report::AgentReport {
        name: agent.into(),
        session: child,
        state: kage_core::agent_report::ReportState::Started,
        limit: None,
        stats: None,
        body: "runs in the background".into(),
    };
    let input = serde_json::json!({"agent": agent, "description": "a task", "prompt": "go"});
    let id = kage_core::ToolCallId::new(call);
    feed(
        app,
        events,
        vec![
            kage_core::LoopEvent::ToolCallStart {
                id: id.clone(),
                name: "agent".into(),
                input_partial: input,
            }
            .into(),
            kage_core::LoopEvent::ToolCallEnd {
                id,
                output: kage_core::ToolOutput {
                    text: started.to_text(),
                    ..kage_core::ToolOutput::default()
                },
            }
            .into(),
        ],
    );
    let spawned = kage_core::protocol::HostEvent::AgentSpawned {
        parent: app.active_session.unwrap(),
        tool_call_id: kage_core::ToolCallId::new(call),
        agent: agent.into(),
        description: format!("{agent} task"),
        swarm: None,
        background: true,
    };
    send_to(
        app,
        events,
        child,
        vec![
            spawned.into(),
            kage_core::protocol::HostEvent::RunStarted.into(),
        ],
    );
    child
}

fn report_text(session: kage_core::SessionId, body: &str) -> String {
    kage_core::agent_report::AgentReport {
        name: "general".into(),
        session,
        state: kage_core::agent_report::ReportState::Completed,
        limit: None,
        stats: Some(kage_core::agent_report::ReportStats {
            run_ms: Some(4_000),
            ..kage_core::agent_report::ReportStats::default()
        }),
        body: body.into(),
    }
    .to_text()
}

#[test]
fn the_working_row_waits_only_for_foreground_agents() {
    let (mut app, _rx, events) = app_with_events();
    app.set_editor_modeless(true);
    app.run_started = Instant::now().checked_sub(Duration::from_secs(5));
    spawn_agent(&mut app, &events, "a1", "explore");
    spawn_background(&mut app, &events, "a2", "general");
    let label = app.activity_label(&lock(&app.buffer), 80).unwrap();
    assert!(label.starts_with("Waiting for 1 agent ("), "{label}");
}

#[test]
fn an_idle_session_pins_its_background_agent_and_names_the_key() {
    let (mut app, _rx, events) = app_with_events();
    app.set_editor_modeless(true);
    spawn_background(&mut app, &events, "a1", "general");
    assert!(app.agent_rows()[0].background);
    assert!(
        app.footer_hint().starts_with("ctrl+t for agents"),
        "{}",
        app.footer_hint()
    );
    let rows = rendered(&mut app, 100, 30);
    assert!(
        rows.iter().any(|row| row.contains("general bg")),
        "{rows:#?}"
    );
}

#[test]
fn a_report_is_a_report_block_and_leaves_the_pending_rows() {
    let (mut app, _rx, events) = app_with_events();
    let child = spawn_background(&mut app, &events, "a1", "general");
    lock(app.session_usage.as_ref().unwrap()).working = true;
    app.handle_submit("later".into(), true);
    assert_eq!(app.pending.len(), 1);
    feed(
        &mut app,
        &events,
        vec![user_message(&report_text(child, "412 passed\n2 failed"))],
    );
    assert_eq!(app.pending.len(), 1, "agent text delivers no prompt");
    let buffer = lock(&app.root_buffer);
    let last = buffer.blocks().last().unwrap();
    assert!(
        matches!(last.as_ref(), crate::Block::Custom { kind, folded: true, .. } if kind == "kage:agent"),
        "{last:?}"
    );
    drop(buffer);
    let rows = rendered(&mut app, 100, 30).join("\n");
    assert!(
        rows.contains("Agent general finished \u{b7} done \u{b7} 4.0s"),
        "{rows}"
    );
    assert!(rows.contains("412 passed"), "{rows}");
    assert!(rows.contains("... 1 more line"), "{rows}");
}

#[test]
fn a_message_from_the_parent_is_a_row_in_the_agent_view() {
    let (mut app, _rx, events) = app_with_events();
    let child = spawn_background(&mut app, &events, "a1", "general");
    let mail = kage_core::agent_report::AgentMail {
        from: "kage".into(),
        session: app.active_session.unwrap(),
        body: "also run the doc tests".into(),
    };
    send_to(
        &mut app,
        &events,
        child,
        vec![user_message(&mail.to_text())],
    );
    let buffer = lock(&app.agent_buffers[&child]);
    let last = buffer.blocks().last().unwrap();
    assert!(
        matches!(last.as_ref(), crate::Block::Custom { kind, text, .. }
            if kind == "kage:mail" && text == "< message from kage: also run the doc tests"),
        "{last:?}"
    );
}

/// A stored transcript with one user prompt, as the loader reads it.
fn stored_prompt(text: &str) -> crate::app::StoredAgent {
    crate::app::StoredAgent {
        messages: vec![std::sync::Arc::new(kage_core::Message::new(
            kage_core::Role::User,
            vec![kage_core::Content::Text { text: text.into() }],
            None,
        ))],
        ..Default::default()
    }
}

#[test]
fn a_failed_agent_read_back_from_disk_ends_with_its_error() {
    let (mut app, _rx, events) = app_with_events();
    app.set_agent_loader(Box::new(|_| Some(stored_prompt("read back from disk"))));
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    send_to(
        &mut app,
        &events,
        child,
        vec![
            kage_core::protocol::HostEvent::RunStarted.into(),
            run_ended(kage_core::protocol::RunOutcome::Failed {
                error: kage_core::LoopError::Other {
                    message: "the key was refused".into(),
                },
            }),
        ],
    );
    assert!(!app.agent_buffers.contains_key(&child));

    app.focus_agent(child);
    let last = lock(&app.buffer).blocks().last().cloned().unwrap();
    assert!(
        matches!(last.as_ref(), crate::buffer::Block::Custom { kind, text, .. }
            if kind == "kage:error" && text == "the key was refused"),
        "{last:?}"
    );
}

#[test]
fn a_finished_agent_off_screen_gives_its_buffer_back() {
    let (mut app, _rx, events) = app_with_events();
    app.set_agent_loader(Box::new(|_| Some(stored_prompt("read back from disk"))));
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    send_to(
        &mut app,
        &events,
        child,
        vec![kage_core::protocol::HostEvent::RunStarted.into()],
    );
    assert!(
        app.agent_buffers.contains_key(&child),
        "a running agent keeps its buffer"
    );

    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(!app.agent_buffers.contains_key(&child));

    app.focus_agent(child);
    assert_eq!(app.focus, Some(child));
    assert!(lock(&app.buffer).blocks().iter().any(
        |b| matches!(b.as_ref(), crate::buffer::Block::User { text } if text == "read back from disk")
    ));

    send_to(
        &mut app,
        &events,
        child,
        vec![kage_core::protocol::HostEvent::RunStarted.into()],
    );
    app.leave_agent();
    assert!(
        app.agent_buffers.contains_key(&child),
        "an agent running again keeps its buffer off screen"
    );
}

#[test]
fn without_a_loader_every_agent_keeps_its_buffer() {
    let (mut app, _rx, events) = app_with_events();
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    send_to(
        &mut app,
        &events,
        child,
        vec![
            kage_core::protocol::HostEvent::RunStarted.into(),
            run_ended(kage_core::protocol::RunOutcome::Completed),
        ],
    );
    assert!(app.agent_buffers.contains_key(&child));
}

fn child_replacement(
    timeline: Vec<kage_core::protocol::TimelineItem>,
) -> kage_core::protocol::Event {
    kage_core::protocol::HostEvent::SessionChanged {
        path: "/tmp/replaced-child.jsonl".into(),
        title: None,
        timeline,
        compacted_agents: Vec::new(),
    }
    .into()
}

#[test]
fn child_replacement_clears_in_place_without_changing_other_views() {
    let (mut app, _rx, events, child) = focused_app();
    app.set_focus(None);
    type_text(&mut app, "main draft");
    let sibling = spawn_agent(&mut app, &events, "a2", "general");
    app.focus_agent(sibling);
    type_text(&mut app, "sibling draft");
    send_to(
        &mut app,
        &events,
        sibling,
        vec![text_delta("sibling reply")],
    );
    app.focus_agent(child);
    type_text(&mut app, "child draft");
    send_to(&mut app, &events, child, vec![text_delta("old reply")]);
    app.search_pattern = Some("old".into());
    app.refresh_search_matches();
    assert!(!app.search_matches().is_empty());
    let _ = rendered(&mut app, 80, 24);
    assert!(app.draw_snapshot.is_some());
    let focused = Arc::clone(&app.buffer);
    let root = Arc::clone(&app.root_buffer);
    let sibling_buffer = Arc::clone(&app.agent_buffers[&sibling]);
    let root_blocks = lock(&root).blocks().to_vec();
    let sibling_blocks = lock(&sibling_buffer).blocks().to_vec();
    let node = app.agents.get(child).unwrap().clone();
    let main = app.active_session;

    send_to(
        &mut app,
        &events,
        child,
        vec![child_replacement(Vec::new())],
    );

    assert_eq!(app.active_session, main);
    assert_eq!(app.focus, Some(child));
    assert!(Arc::ptr_eq(&app.buffer, &focused));
    assert!(Arc::ptr_eq(&app.agent_buffers[&child], &focused));
    assert!(Arc::ptr_eq(&app.root_buffer, &root));
    assert!(Arc::ptr_eq(&app.agent_buffers[&sibling], &sibling_buffer));
    assert_eq!(lock(&root).blocks().len(), root_blocks.len());
    assert!(
        lock(&root)
            .blocks()
            .iter()
            .zip(&root_blocks)
            .all(|(a, b)| Arc::ptr_eq(a, b))
    );
    assert!(
        lock(&sibling_buffer)
            .blocks()
            .iter()
            .zip(&sibling_blocks)
            .all(|(a, b)| Arc::ptr_eq(a, b))
    );
    assert!(lock(&focused).blocks().is_empty());
    assert_eq!(app.input.text(), "child draft");
    assert!(app.search_pattern.is_none());
    assert!(app.search_matches().is_empty());
    assert!(app.draw_snapshot.is_none());
    let replaced = app.agents.get(child).unwrap();
    assert_eq!(replaced.parent, node.parent);
    assert_eq!(replaced.tool_call_id, node.tool_call_id);
    assert_eq!(replaced.agent, node.agent);
    assert_eq!(replaced.description, node.description);
    assert_eq!(replaced.state, node.state);
    assert_eq!(replaced.started, node.started);

    send_to(&mut app, &events, child, vec![text_delta("replayed reply")]);
    let buf = lock(&focused);
    assert_eq!(buf.blocks().len(), 1);
    assert!(
        matches!(buf.blocks()[0].as_ref(), crate::Block::Assistant { text, .. } if text == "replayed reply")
    );
    drop(buf);
    app.set_focus(None);
    assert_eq!(app.input.text(), "main draft");
    app.focus_agent(sibling);
    assert_eq!(app.input.text(), "sibling draft");
    app.focus_agent(child);
    assert_eq!(app.input.text(), "child draft");
}

#[test]
fn child_replacement_rebuilds_a_nonempty_timeline_with_tool_durations() {
    use kage_core::protocol::{CompactionRecord, TimelineItem};
    let (mut app, _rx, events, child) = focused_app();
    send_to(&mut app, &events, child, vec![text_delta("old reply")]);
    let call = kage_core::Message::new(
        kage_core::Role::Assistant,
        vec![kage_core::Content::ToolCall {
            id: kage_core::ToolCallId::new("replayed-tool"),
            name: "shell".into(),
            input: serde_json::json!({ "command": "ls" }),
        }],
        None,
    );
    let mut result = kage_core::Message::new(
        kage_core::Role::ToolResult,
        vec![kage_core::Content::ToolResultBlock {
            call_id: kage_core::ToolCallId::new("replayed-tool"),
            output: "fresh output".into(),
            is_error: false,
        }],
        None,
    );
    result.ts = call.ts + chrono::Duration::milliseconds(250);
    let mut timeline: Vec<_> = stored_prompt("fresh prompt")
        .messages
        .into_iter()
        .map(TimelineItem::Message)
        .collect();
    timeline.extend([
        TimelineItem::Compaction(CompactionRecord {
            summarized: 2,
            kept: 1,
            before: Some(100),
            after: Some(50),
            summary: "fresh summary".into(),
        }),
        TimelineItem::Message(Arc::new(call)),
        TimelineItem::Message(Arc::new(result)),
    ]);
    send_to(&mut app, &events, child, vec![child_replacement(timeline)]);
    assert_eq!(result_duration(&app.buffer, "replayed-tool"), Some(250));
    let buf = lock(&app.buffer);
    assert_eq!(buf.blocks().len(), 4);
    assert!(
        matches!(buf.blocks()[0].as_ref(), crate::Block::User { text } if text == "fresh prompt")
    );
    assert!(
        matches!(buf.blocks()[1].as_ref(), crate::Block::Custom { kind, text, .. } if kind == "kage:compaction" && text.contains("fresh summary"))
    );
    assert!(!buf.blocks().iter().any(
        |b| matches!(b.as_ref(), crate::Block::Assistant { text, .. } if text.contains("old reply"))
    ));
}

#[test]
fn an_evicted_child_replacement_stays_evicted_and_focus_loads_fresh_history() {
    let (mut app, _rx, events) = app_with_events();
    let stored = Arc::new(Mutex::new("old disk prompt".to_owned()));
    let loader = Arc::clone(&stored);
    app.set_agent_loader(Box::new(move |_| Some(stored_prompt(&lock(&loader)))));
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.evicted_agents.contains(&child));
    *lock(&stored) = "fresh disk prompt".into();
    send_to(
        &mut app,
        &events,
        child,
        vec![child_replacement(Vec::new())],
    );
    assert!(app.evicted_agents.contains(&child));
    assert!(!app.agent_buffers.contains_key(&child));
    assert_eq!(
        app.agents.get(child).unwrap().state,
        kage_core::protocol::AgentState::Done
    );
    app.focus_agent(child);
    assert_eq!(app.focus, Some(child));
    assert!(!app.evicted_agents.contains(&child));
    let buf = lock(&app.buffer);
    assert_eq!(buf.blocks().len(), 1);
    assert!(
        matches!(buf.blocks()[0].as_ref(), crate::Block::User { text } if text == "fresh disk prompt")
    );
}

#[test]
fn a_reopened_child_keeps_replay_after_run_started_before_catch_up() {
    let (mut app, _rx, events) = app_with_events();
    app.set_agent_loader(Box::new(|_| Some(stored_prompt("disk prompt"))));
    let child = spawn_agent(&mut app, &events, "a1", "explore");
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    send_to(
        &mut app,
        &events,
        child,
        vec![kage_core::protocol::HostEvent::RunStarted.into()],
    );
    let buffer = Arc::clone(&app.agent_buffers[&child]);
    send_to(
        &mut app,
        &events,
        child,
        vec![child_replacement(Vec::new()), text_delta("catch-up reply")],
    );
    assert!(!app.evicted_agents.contains(&child));
    assert!(Arc::ptr_eq(&app.agent_buffers[&child], &buffer));
    assert_eq!(
        app.agents.get(child).unwrap().state,
        kage_core::protocol::AgentState::Running
    );
    app.focus_agent(child);
    let buf = lock(&app.buffer);
    assert_eq!(buf.blocks().len(), 1);
    assert!(
        matches!(buf.blocks()[0].as_ref(), crate::Block::Assistant { text, .. } if text == "catch-up reply")
    );
}

#[test]
fn child_replacement_drops_only_its_own_approvals_and_keeps_pending_prompts() {
    let (mut app, _rx, events, child) = focused_app();
    let sibling = spawn_agent(&mut app, &events, "a2", "general");
    send_to(
        &mut app,
        &events,
        child,
        vec![shell_start("c1"), permission_request("c1", 1)],
    );
    send_to(
        &mut app,
        &events,
        child,
        vec![shell_start("c2"), permission_request("c2", 2)],
    );
    send_to(
        &mut app,
        &events,
        sibling,
        vec![shell_start("c3"), permission_request("c3", 3)],
    );
    app.handle_submit("child steer".into(), false);
    let pending = app.pending.len();
    assert!(pending > 0);
    send_to(
        &mut app,
        &events,
        child,
        vec![child_replacement(Vec::new())],
    );
    assert_eq!(app.pending.len(), pending);
    assert_eq!(
        app.pending_permission.as_ref().map(|a| a.session),
        Some(sibling)
    );
    assert!(app.permission_queue.is_empty());
}

#[test]
fn a_rejected_child_prompt_without_a_pending_row_returns_above_the_draft() {
    let (mut app, _rx, events, child) = focused_app();
    type_text(&mut app, "existing draft");
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.pending.is_empty());
    send_to(
        &mut app,
        &events,
        child,
        vec![
            kage_core::protocol::HostEvent::PromptWithdrawn {
                delivery: kage_core::protocol::Delivery::Steer,
                content: Some(vec![kage_core::Content::Text {
                    text: "rejected steer".into(),
                }]),
            }
            .into(),
        ],
    );
    assert_eq!(app.input.text(), "rejected steer\n\nexisting draft");
    assert!(app.pending.is_empty());
    send_to(
        &mut app,
        &events,
        child,
        vec![
            kage_core::protocol::HostEvent::PromptWithdrawn {
                delivery: kage_core::protocol::Delivery::Steer,
                content: None,
            }
            .into(),
        ],
    );
    assert_eq!(app.input.text(), "rejected steer\n\nexisting draft");
}

#[test]
fn rejected_steering_returns_to_its_child_draft_after_focus_changes() {
    let (mut app, _rx, events, child) = focused_app();
    type_text(&mut app, "child draft");
    app.send_prompt(
        "rejected steer".into(),
        Vec::new(),
        Box::default(),
        false,
        Some(child),
    );
    let sibling = spawn_agent(&mut app, &events, "a2", "general");
    app.focus_agent(sibling);
    type_text(&mut app, "sibling draft");
    send_to(
        &mut app,
        &events,
        child,
        vec![
            kage_core::protocol::HostEvent::PromptWithdrawn {
                delivery: kage_core::protocol::Delivery::Steer,
                content: Some(vec![
                    kage_core::Content::Text {
                        text: "rejected steer".into(),
                    },
                    kage_core::Content::Image {
                        source: kage_core::MediaSource::Url {
                            url: "https://example.test/image.png".into(),
                        },
                        mime: "image/png".into(),
                    },
                ]),
            }
            .into(),
        ],
    );
    assert_eq!(app.focus, Some(sibling));
    assert_eq!(app.input.text(), "sibling draft");
    assert!(app.input.attached().is_empty());
    assert!(
        app.pending
            .iter()
            .all(|(session, _)| *session != Some(child))
    );
    app.focus_agent(child);
    assert!(
        app.input
            .text()
            .starts_with("rejected steer\n\nchild draft")
    );
    assert_eq!(app.input.attached().len(), 1);
    app.focus_agent(sibling);
    assert_eq!(app.input.text(), "sibling draft");
    assert!(app.input.attached().is_empty());
}

#[test]
fn usage_updates_preserve_cost_quality_in_focused_and_aggregate_views() {
    use kage_core::CostStatus;
    use kage_core::protocol::{HostEvent, Usage};

    let (mut app, _rx, events) = app_with_events();
    feed(
        &mut app,
        &events,
        vec![
            HostEvent::UsageUpdated {
                usage: Usage {
                    cost: 1.0,
                    cost_status: CostStatus::Estimated,
                    ..Usage::default()
                },
            }
            .into(),
        ],
    );
    assert_eq!(app.main_usage().unwrap().cost_status, CostStatus::Estimated);
    let child = spawn_agent(&mut app, &events, "priced-child", "general");
    let nested = kage_core::SessionId::new();
    send_to(
        &mut app,
        &events,
        nested,
        vec![
            HostEvent::AgentSpawned {
                parent: child,
                tool_call_id: kage_core::ToolCallId::new("unknown-child"),
                agent: "explore".into(),
                description: "unknown pricing".into(),
                swarm: None,
                background: false,
            }
            .into(),
        ],
    );
    for (session, cost, cost_status) in [
        (child, 0.5, CostStatus::Recorded),
        (nested, 0.0, CostStatus::Incomplete),
    ] {
        send_to(
            &mut app,
            &events,
            session,
            vec![
                HostEvent::UsageUpdated {
                    usage: Usage {
                        cost,
                        cost_status,
                        ..Usage::default()
                    },
                }
                .into(),
            ],
        );
    }
    let total = app.session_usage_snapshot().unwrap();
    assert!((total.total_cost - 1.5).abs() < f64::EPSILON);
    assert_eq!(total.cost_status, CostStatus::Incomplete);
    let rows = app.agents_list_rows();
    assert_eq!(rows[0].cost_status, CostStatus::Estimated);
    assert_eq!(rows[1].cost_status, CostStatus::Recorded);
    assert_eq!(rows[2].cost_status, CostStatus::Incomplete);
    app.set_focus(Some(child));
    let focused = app.session_usage_snapshot().unwrap();
    assert!((focused.total_cost - 0.5).abs() < f64::EPSILON);
    assert_eq!(focused.cost_status, CostStatus::Incomplete);
    app.set_focus(Some(nested));
    let focused = app.session_usage_snapshot().unwrap();
    assert!(focused.total_cost.abs() < f64::EPSILON);
    assert_eq!(focused.cost_status, CostStatus::Incomplete);
}

#[test]
fn a_finished_agent_refuses_a_slash_skill() {
    use kage_core::skills::Skill;

    let (mut app, rx, events, child) = focused_app();
    app.set_skills(vec![Skill {
        name: "review".into(),
        description: "review things".into(),
        body: "Review carefully.".into(),
        disable_model_invocation: false,
        path: std::path::PathBuf::from("/skills/review"),
    }]);
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );

    app.handle_submit("/review the input box".into(), false);

    assert!(rx_idle(&rx), "a finished agent must not be prompted");
    assert_eq!(app.input.text(), "/review the input box");
}

#[test]
fn an_mcp_prompt_with_a_finished_agent_focused_goes_to_the_main_session() {
    use kage_core::protocol::{McpPrompt, McpServerInfo, McpServerStatus};
    let (mut app, rx, events, child) = focused_app();
    let prompt = McpPrompt {
        name: "simple_prompt".into(),
        description: None,
        arguments: Vec::new(),
    };
    feed(
        &mut app,
        &events,
        vec![
            kage_core::protocol::HostEvent::McpServers {
                servers: vec![McpServerInfo {
                    name: "everything".into(),
                    status: McpServerStatus::Connected,
                    tools: 0,
                    resources: Vec::new(),
                    templates: Vec::new(),
                    prompts: vec![prompt],
                }],
            }
            .into(),
        ],
    );
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );

    app.handle_submit("/everything:simple_prompt".into(), false);

    assert_eq!(
        rx.try_recv(),
        Ok(RunRequest::Submit {
            text: "/everything:simple_prompt".into(),
            images: Vec::new(),
            pastes: Box::default(),
            queue: true,
            session: None,
        })
    );
}

#[test]
fn read_only_escape_keeps_the_hidden_draft_out_of_the_main_view() {
    let (mut app, _rx, events, child) = focused_app();
    app.set_focus(None);
    type_text(&mut app, "main draft");
    app.focus_agent(child);
    type_text(&mut app, "agent draft");
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.focused_read_only());

    app.handle_key(code(KeyCode::Esc));

    assert_eq!(app.focus, None, "esc leaves the finished agent view");
    assert_eq!(
        app.input.text(),
        "main draft",
        "the main draft is untouched"
    );
    app.focus_agent(child);
    assert_eq!(
        app.input.text(),
        "agent draft",
        "the agent draft is still there"
    );
}

#[test]
fn read_only_enter_does_not_add_to_history() {
    let (mut app, _rx, events, child) = focused_app();
    type_text(&mut app, "hello");
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    app.handle_key(code(KeyCode::Enter));
    app.set_focus(None);
    app.handle_key(code(KeyCode::Up));
    assert_eq!(app.input.text(), "", "an unsent prompt is not in history");
}

#[test]
fn read_only_visual_mode_does_not_leave_a_selection() {
    let (mut app, _rx, events, child) = focused_app();
    app.set_editor_modeless(false);
    app.handle_key(code(KeyCode::Esc));
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.focused_read_only());
    assert!(app.screen_selection.is_none());

    app.handle_key(key('v'));

    assert_eq!(app.input().mode(), Mode::Normal);
    assert!(
        app.screen_selection.is_none(),
        "v must not leave a selection the hidden editor cannot drive"
    );
}

#[test]
fn read_only_buffer_visual_does_not_leave_a_selection() {
    let (mut app, _rx, events, child) = focused_app();
    app.set_editor_modeless(false);
    app.handle_key(code(KeyCode::Esc));
    app.input.set_focused_pane(Pane::Buffer);
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.focused_read_only());
    assert!(app.screen_selection.is_none());

    app.handle_key(key('v'));

    assert_eq!(app.input().mode(), Mode::Normal);
    assert!(
        app.screen_selection.is_none(),
        "v must not leave a buffer selection the hidden editor cannot drive"
    );
}

#[test]
fn read_only_paste_does_not_type_into_the_hidden_draft() {
    let (mut app, _rx, events, child) = focused_app();
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.focused_read_only());

    app.handle_paste("pasted");

    assert_eq!(
        app.input.text(),
        "",
        "a paste must not land in the hidden draft"
    );
}

#[test]
fn read_only_stale_completion_does_not_type_into_the_hidden_draft() {
    let (mut app, _rx, events, child) = focused_app();
    type_text(&mut app, "/");
    assert!(app.input_completion.is_some(), "slash opens the popup");
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.focused_read_only());

    app.handle_key(code(KeyCode::Enter));

    assert_eq!(
        app.input.text(),
        "/",
        "accepting a stale completion must not edit the hidden draft"
    );
    assert!(
        app.input_completion.is_none(),
        "the popup closes on a read-only view"
    );
}

#[test]
fn read_only_run_end_drops_the_completion_popup() {
    let (mut app, _rx, events, child) = focused_app();
    type_text(&mut app, "/");
    assert!(app.input_completion.is_some(), "slash opens the popup");
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.focused_read_only());
    assert!(
        app.input_completion.is_none(),
        "the run end drops the popup with the input"
    );

    let rows = snapshot_rows(&render_app(&mut app));
    assert!(
        !rows
            .last()
            .is_some_and(|row| row.contains("enter to complete")),
        "the footer no longer offers completion: {rows:#?}"
    );
}

#[test]
fn read_only_view_does_not_paint_a_stale_completion_popup() {
    let (mut app, _rx, events, child) = focused_app();
    type_text(&mut app, "/");
    let stale = app.input_completion.take().expect("slash opens the popup");
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.focused_read_only());

    let control = snapshot_rows(&render_app(&mut app));

    app.input_completion = Some(stale);
    let stale_rows = snapshot_rows(&render_app(&mut app));
    let transcript = |rows: &[String]| rows[..rows.len().saturating_sub(1)].to_vec();
    assert_eq!(
        transcript(&stale_rows),
        transcript(&control),
        "a stale popup must not paint over the read-only transcript"
    );
}

#[test]
fn read_only_escape_leaves_with_a_pending_grammar_key() {
    let (mut app, _rx, events, child) = focused_app();
    app.set_editor_modeless(false);
    app.handle_key(code(KeyCode::Esc));
    assert_eq!(app.input().mode(), Mode::Normal);
    app.handle_key(key('d'));
    assert!(app.input().is_pending(), "d starts an operator");
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.focused_read_only());

    app.handle_key(code(KeyCode::Esc));

    assert_eq!(
        app.focus, None,
        "a pending key hidden by the read-only view must not trap esc"
    );
    assert!(
        !app.input().is_pending(),
        "the hidden pending operator must not leak into the main view"
    );
}

#[test]
fn read_only_external_editor_key_is_not_offered() {
    let (mut app, _rx, events, child) = focused_app();
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.focused_read_only());

    assert!(
        !app.external_edit_key(ctrl('g')),
        "a read-only view must not open an editor on the hidden draft"
    );
}

#[test]
fn read_only_cmdline_attach_does_not_touch_the_hidden_draft() {
    let (mut app, _rx, events, child) = focused_app();
    app.set_editor_modeless(false);
    app.handle_key(code(KeyCode::Esc));
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.focused_read_only());
    let dir = tempfile::tempdir().unwrap();
    let png = dir.path().join("shot.png");
    std::fs::write(&png, [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1]).unwrap();
    let line = format!("attach {}", png.display());
    app.handle_key(key(':'));
    for c in line.chars() {
        app.handle_key(key(c));
    }
    app.handle_key(code(KeyCode::Enter));
    assert_eq!(
        app.input.attached().len(),
        0,
        "a command on a read-only view must not attach to the hidden draft"
    );
}

#[test]
fn read_only_ctrl_v_does_not_queue_a_clipboard_attach() {
    let (mut app, _rx, events, child) = focused_app();
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.focused_read_only());

    app.handle_key(ctrl('v'));

    assert_eq!(
        app.input.attached().len(),
        0,
        "a read-only view must not queue an image for the hidden draft"
    );
    let flash = flash_text(&app);
    assert!(flash.contains("cannot take an image"), "{flash:?}");
    let rows = rendered(&mut app, 80, 18);
    assert!(
        rows.iter().any(|row| row.contains("cannot take an image")),
        "a view without an input still shows it: {rows:?}"
    );
}

#[test]
fn read_only_clipboard_attach_result_does_not_land_in_the_hidden_draft() {
    let (mut app, _rx, events, child) = focused_app();
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.focused_read_only());

    app.attach_tx
        .send(crate::app::ClipboardAttach {
            target: app.clipboard_target(),
            result: Ok(crate::image::AttachedImage {
                source: kage_core::MediaSource::Base64 {
                    data: "AAAA".into(),
                },
                mime: "image/png".into(),
                label: "clipboard".into(),
                bytes: 3,
            }),
        })
        .unwrap();
    app.drain_clipboard_attach();

    assert_eq!(
        app.input.attached().len(),
        0,
        "a late clipboard read must not attach to the hidden draft"
    );
    assert_eq!(app.input.text(), "");
}

fn clipboard_image() -> crate::image::AttachedImage {
    crate::image::AttachedImage {
        source: kage_core::MediaSource::Base64 {
            data: "AAAA".into(),
        },
        mime: "image/png".into(),
        label: "clipboard".into(),
        bytes: 3,
    }
}

#[test]
fn a_late_clipboard_image_lands_in_the_draft_that_asked_for_it() {
    let (mut app, _rx, _events, child) = focused_app();
    app.set_focus(None);
    let target = app.clipboard_target();
    app.focus_agent(child);

    app.attach_tx
        .send(crate::app::ClipboardAttach {
            target,
            result: Ok(clipboard_image()),
        })
        .unwrap();
    app.drain_clipboard_attach();
    assert_eq!(
        app.input.attached().len(),
        0,
        "the focused agent draft must not take the main draft's image"
    );

    app.set_focus(None);
    assert_eq!(
        app.input.attached().len(),
        0,
        "a stale image must not follow the focus back to the main draft"
    );

    app.attach_tx
        .send(crate::app::ClipboardAttach {
            target: app.clipboard_target(),
            result: Ok(clipboard_image()),
        })
        .unwrap();
    app.drain_clipboard_attach();
    assert_eq!(app.input.attached().len(), 1);
}

#[test]
fn a_late_clipboard_image_is_dropped_when_the_main_session_changes() {
    let (mut app, _rx, _events) = app_with_events();
    let target = app.clipboard_target();

    app.session_adopted(kage_core::SessionId::new());
    app.attach_tx
        .send(crate::app::ClipboardAttach {
            target,
            result: Ok(clipboard_image()),
        })
        .unwrap();
    app.drain_clipboard_attach();

    assert_eq!(app.input.attached().len(), 0);
    assert_eq!(app.input.text(), "");
}

#[test]
fn read_only_escape_leaves_the_view_from_vim_insert_mode() {
    let (mut app, _rx, events, child) = focused_app();
    app.set_editor_modeless(false);
    type_text(&mut app, "agent draft");
    assert_eq!(app.input().mode(), Mode::Insert);
    send_to(
        &mut app,
        &events,
        child,
        vec![run_ended(kage_core::protocol::RunOutcome::Completed)],
    );
    assert!(app.focused_read_only());
    assert_eq!(
        app.input().mode(),
        Mode::Insert,
        "the hidden draft keeps the restored mode"
    );

    app.handle_key(code(KeyCode::Esc));

    assert_eq!(
        app.focus, None,
        "one esc leaves the finished agent view from insert mode"
    );
    assert_eq!(
        app.input().text(),
        "",
        "leaving does not type into the main draft"
    );
    app.focus_agent(child);
    assert_eq!(
        app.input().text(),
        "agent draft",
        "the agent draft is still there"
    );
    assert_eq!(app.input().mode(), Mode::Insert);
}
