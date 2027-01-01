//! Prompts and engine events: submitting, delivery, pending rows and
//! session changes.

use super::*;

#[test]
fn submitting_a_prompt_sends_it_without_painting() {
    let buffer = shared_buffer();
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    // Default mode is Insert; type "hi" and press Enter.
    app.handle_key(key('h'));
    app.handle_key(key('i'));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let req = rx.recv_timeout(Duration::from_millis(100)).unwrap();
    assert_eq!(
        req,
        RunRequest::Submit {
            text: "hi".into(),
            images: Vec::new(),
            pastes: Box::default(),
            queue: false,
            session: None,
        }
    );
    assert!(
        !buffer
            .lock()
            .unwrap()
            .blocks()
            .iter()
            .any(|b| matches!(b.as_ref(), crate::buffer::Block::User { .. })),
        "the user block appears when the engine delivers the prompt"
    );
    assert_eq!(app.input().mode(), Mode::Insert);
}

#[test]
fn submit_while_a_run_is_in_flight_is_still_sent() {
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(shared_buffer(), tx);
    let usage = crate::usage::shared_session_usage();
    usage.lock().unwrap().working = true;
    app.set_session_usage(usage);

    app.handle_submit("later".into(), false);

    assert_eq!(
        rx.recv_timeout(Duration::from_millis(100)).unwrap(),
        RunRequest::Submit {
            text: "later".into(),
            images: Vec::new(),
            pastes: Box::default(),
            queue: false,
            session: None,
        }
    );
}

#[test]
fn ctrl_x_stops_the_run_and_sends_the_draft_first() {
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(shared_buffer(), tx);
    let usage = crate::usage::shared_session_usage();
    app.set_session_usage(usage.clone());
    let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
    for c in "idle".chars() {
        app.handle_key(key(c));
    }
    app.handle_key(ctrl_x);
    assert!(
        rx.try_recv().is_err(),
        "idle, it sends nothing, like queueing"
    );
    assert_eq!(app.input.text(), "idle");

    usage.lock().unwrap().working = true;
    app.handle_key(code(KeyCode::Tab));
    let _ = rx.try_recv();
    for c in "now".chars() {
        app.handle_key(key(c));
    }
    app.handle_key(ctrl_x);
    assert_eq!(
        rx.recv_timeout(Duration::from_millis(100)).unwrap(),
        RunRequest::SteerNow {
            text: "now".into(),
            images: Vec::new(),
            pastes: Box::default(),
        }
    );
    let now = format!("  > now{}when this run ends", " ".repeat(34));
    let idle = format!("  > idle{}when this run ends", " ".repeat(33));
    assert_eq!(
        pending_rows(&mut app),
        [now, idle],
        "it runs ahead of what was queued"
    );
}

#[test]
fn submit_carries_attached_images() {
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(shared_buffer(), tx);
    app.input.attach_image(crate::image::AttachedImage {
        source: kage_core::MediaSource::Base64 {
            data: "AAAA".into(),
        },
        mime: "image/png".into(),
        label: "shot.png".into(),
        bytes: 3,
    });

    app.handle_submit("look".into(), false);

    match rx.recv_timeout(Duration::from_millis(100)).unwrap() {
        RunRequest::Submit { text, images, .. } => {
            assert_eq!(text, "look");
            assert_eq!(images.len(), 1);
        }
        other => panic!("expected Submit with images, got {other:?}"),
    }
}

#[test]
fn a_message_too_large_to_send_stays_in_the_draft() {
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(shared_buffer(), tx);
    let image = |bytes: usize| crate::image::AttachedImage {
        source: kage_core::MediaSource::Base64 {
            data: "A".repeat(bytes),
        },
        mime: "image/png".into(),
        label: "shot.png".into(),
        bytes,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shot.png");
    std::fs::write(&path, b"\x89PNG\r\n\x1a\nthe rest of a picture").unwrap();
    app.input.attach_image(image(kage_client::MAX_PROMPT_BYTES));
    app.attach_image_path(path.to_str());
    assert_eq!(app.input.attached().len(), 1, "there is no room for it");

    for c in "look".chars() {
        app.handle_key(key(c));
    }
    let typed = app.input.text().to_owned();
    app.handle_key(code(KeyCode::Enter));
    assert!(rx.try_recv().is_err());
    assert_eq!(app.input.text(), typed);
    assert_eq!(app.input.attached().len(), 1);
}

#[test]
fn a_stopped_worker_keeps_the_draft_and_its_images() {
    let (tx, rx) = mpsc::channel();
    drop(rx);
    let mut app = app_with_defaults(shared_buffer(), tx);
    app.input.attach_image(crate::image::AttachedImage {
        source: kage_core::MediaSource::Base64 {
            data: "AAAA".into(),
        },
        mime: "image/png".into(),
        label: "shot.png".into(),
        bytes: 3,
    });
    for c in "look".chars() {
        app.handle_key(key(c));
    }

    app.handle_key(code(KeyCode::Enter));

    assert!(app.input.text().starts_with("look"), "{}", app.input.text());
    assert_eq!(app.input.attached().len(), 1);
    assert_eq!(app.input().mode(), Mode::Insert);
}

#[test]
fn a_stopped_worker_keeps_the_shell_command() {
    let (tx, rx) = mpsc::channel();
    drop(rx);
    let mut app = app_with_defaults(shared_buffer(), tx);
    for c in "!ls".chars() {
        app.handle_key(key(c));
    }
    assert!(app.input().shell_armed());

    app.handle_key(code(KeyCode::Enter));

    assert!(app.input().shell_armed(), "shell mode comes back with it");
    assert_eq!(app.input.text(), "ls");
}

#[test]
fn delivered_prompts_paint_user_blocks() {
    let (mut app, _rx, events) = app_with_events();
    let session = kage_core::SessionId::new();
    let message = kage_core::Message::new(
        kage_core::Role::User,
        vec![kage_core::Content::Text { text: "hi".into() }],
        None,
    );
    events
        .send(envelope(
            session,
            1,
            kage_core::LoopEvent::MessageAppended {
                message: std::sync::Arc::new(message),
            },
        ))
        .unwrap();
    assert!(app.drain_engine_events());
    assert!(matches!(
        app.buffer.lock().unwrap().blocks().last().map(Arc::as_ref),
        Some(crate::buffer::Block::User { text }) if text == "hi"
    ));
}

#[test]
fn events_from_other_sessions_are_ignored() {
    let (mut app, _rx, events) = app_with_events();
    let (mine, other) = (kage_core::SessionId::new(), kage_core::SessionId::new());
    let notice = |text: &str| kage_core::protocol::HostEvent::Notice {
        level: kage_core::protocol::NoticeLevel::Error,
        text: text.into(),
        transient: false,
    };
    events
        .send(envelope(
            mine,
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
    assert_eq!(app.active_session, Some(mine), "startup pinned the session");
    events.send(envelope(mine, 2, notice("mine"))).unwrap();
    events.send(envelope(other, 2, notice("other"))).unwrap();
    app.drain_engine_events();
    let count = app.buffer.lock().unwrap().blocks().len();
    assert_eq!(count, 1);
}

#[test]
fn the_first_session_to_report_becomes_the_main_one() {
    let (mut app, _rx, events) = app_with_events();
    let (mine, other) = (kage_core::SessionId::new(), kage_core::SessionId::new());
    let notice = |text: &str| kage_core::protocol::HostEvent::Notice {
        level: kage_core::protocol::NoticeLevel::Error,
        text: text.into(),
        transient: false,
    };
    events.send(envelope(mine, 1, notice("mine"))).unwrap();
    events.send(envelope(other, 1, notice("other"))).unwrap();
    app.drain_engine_events();
    assert_eq!(
        app.active_session,
        Some(mine),
        "with no SessionChanged, first wins"
    );
    let count = app.buffer.lock().unwrap().blocks().len();
    assert_eq!(count, 1);
}

#[test]
fn an_unknown_session_changed_only_takes_over_after_a_switch_request() {
    let (mut app, _rx, events) = app_with_events();
    let (mine, late) = (kage_core::SessionId::new(), kage_core::SessionId::new());
    let changed = || kage_core::protocol::HostEvent::SessionChanged {
        path: "/tmp/s.jsonl".into(),
        title: None,
        timeline: Vec::new(),
        compacted_agents: Vec::new(),
    };

    events.send(envelope(mine, 1, changed())).unwrap();
    app.drain_engine_events();
    assert_eq!(app.active_session, Some(mine));

    events.send(envelope(late, 1, changed())).unwrap();
    app.drain_engine_events();
    assert_eq!(
        app.active_session,
        Some(mine),
        "a late event must not promote an unknown session"
    );

    let _ = app.send_request(RunRequest::CloneSession);
    events.send(envelope(late, 2, changed())).unwrap();
    app.drain_engine_events();
    assert_eq!(
        app.active_session,
        Some(late),
        "a requested switch still adopts the new session"
    );
}

#[test]
fn two_switches_before_the_first_lands_still_take_over() {
    let (mut app, _rx, events) = app_with_events();
    let mine = kage_core::SessionId::new();
    let first = kage_core::SessionId::new();
    let second = kage_core::SessionId::new();
    let changed = || kage_core::protocol::HostEvent::SessionChanged {
        path: "/tmp/s.jsonl".into(),
        title: None,
        timeline: Vec::new(),
        compacted_agents: Vec::new(),
    };
    events.send(envelope(mine, 1, changed())).unwrap();
    app.drain_engine_events();
    let _ = app.send_request(RunRequest::CloneSession);
    let _ = app.send_request(RunRequest::CloneSession);
    events.send(envelope(first, 2, changed())).unwrap();
    events.send(envelope(second, 3, changed())).unwrap();
    app.drain_engine_events();
    assert_eq!(app.active_session, Some(second));
}

#[test]
fn a_same_session_reload_keeps_a_pending_switch() {
    let (mut app, _rx, events) = app_with_events();
    let mine = kage_core::SessionId::new();
    let clone = kage_core::SessionId::new();
    let changed = || kage_core::protocol::HostEvent::SessionChanged {
        path: "/tmp/s.jsonl".into(),
        title: None,
        timeline: Vec::new(),
        compacted_agents: Vec::new(),
    };
    events.send(envelope(mine, 1, changed())).unwrap();
    app.drain_engine_events();
    let _ = app.send_request(RunRequest::CloneSession);
    events.send(envelope(mine, 2, changed())).unwrap();
    events.send(envelope(clone, 3, changed())).unwrap();
    app.drain_engine_events();
    assert_eq!(
        app.active_session,
        Some(clone),
        "a reload of the session on screen must not use up the clone's permit"
    );
}

#[test]
fn run_ended_stops_every_running_tool() {
    use crate::view::tool_view::ToolPhase;
    let (mut app, _rx, events) = app_with_events();
    feed(&mut app, &events, vec![shell_start("c1")]);
    assert!(app.has_running_tool_call());
    feed(
        &mut app,
        &events,
        vec![
            kage_core::protocol::HostEvent::RunEnded {
                outcome: kage_core::protocol::RunOutcome::Cancelled,
                turn: None,
            }
            .into(),
        ],
    );
    assert!(!app.has_running_tool_call());
    assert_eq!(tool_phase(&app, "c1"), ToolPhase::Interrupted);
}

#[test]
fn session_changed_rebuilds_the_transcript() {
    let (mut app, _rx, events) = app_with_events();
    app.buffer.lock().unwrap().push_user("stale");
    let message = kage_core::Message::new(
        kage_core::Role::User,
        vec![kage_core::Content::Text {
            text: "restored".into(),
        }],
        None,
    );
    events
        .send(envelope(
            kage_core::SessionId::new(),
            1,
            kage_core::protocol::HostEvent::SessionChanged {
                path: "/tmp/s.jsonl".into(),
                title: None,
                timeline: vec![kage_core::protocol::TimelineItem::Message(
                    std::sync::Arc::new(message),
                )],
                compacted_agents: Vec::new(),
            },
        ))
        .unwrap();
    app.drain_engine_events();
    let buf = app.buffer.lock().unwrap();
    assert_eq!(buf.blocks().len(), 1);
    assert!(matches!(
        buf.blocks().first().map(Arc::as_ref),
        Some(crate::buffer::Block::User { text }) if text == "restored"
    ));
}

#[test]
fn session_changed_resets_view_state_even_when_already_on_the_main_view() {
    let (mut app, _rx, events) = app_with_events();
    for c in "half-written prompt".chars() {
        app.handle_key(key(c));
    }
    app.mouse_drag_anchor = Some((Some(0), false));
    app.input_completion = crate::overlay::completion::InputCompletion::new(vec![
        crate::overlay::completion::AutocompleteItem {
            label: "run".into(),
            detail: None,
            value: "run".into(),
            range: None,
        },
    ]);
    assert!(app.input_completion.is_some());

    let message = kage_core::Message::new(
        kage_core::Role::User,
        vec![kage_core::Content::Text {
            text: "restored".into(),
        }],
        None,
    );
    events
        .send(envelope(
            kage_core::SessionId::new(),
            1,
            kage_core::protocol::HostEvent::SessionChanged {
                path: "/tmp/s.jsonl".into(),
                title: None,
                timeline: vec![kage_core::protocol::TimelineItem::Message(
                    std::sync::Arc::new(message),
                )],
                compacted_agents: Vec::new(),
            },
        ))
        .unwrap();
    app.drain_engine_events();

    assert!(app.mouse_drag_anchor.is_none(), "drag anchor dropped");
    assert!(app.input_completion.is_none(), "completion popup dropped");
    assert!(app.input().text().is_empty(), "the old draft does not leak");
    assert_eq!(app.focus, None, "the main view is focused");
}

#[test]
fn state_changes_update_the_modeline() {
    let (mut app, _rx, events) = app_with_events();
    events
        .send(envelope(
            kage_core::SessionId::new(),
            1,
            kage_core::protocol::HostEvent::StateChanged {
                state: kage_core::protocol::SessionState {
                    model: "mock:m".into(),
                    working: true,
                    ..Default::default()
                },
            },
        ))
        .unwrap();
    app.drain_engine_events();
    let usage = app.session_usage_snapshot().unwrap();
    assert_eq!(usage.model, "mock:m");
    assert!(usage.working);
    assert!(app.is_run_in_flight());
}

#[test]
fn pending_rows_show_until_delivered_steers_first() {
    let (mut app, _rx, events) = app_with_events();
    lock(app.session_usage.as_ref().unwrap()).working = true;
    for c in "later".chars() {
        app.handle_key(key(c));
    }
    app.handle_key(code(KeyCode::Tab));
    for c in "now".chars() {
        app.handle_key(key(c));
    }
    app.handle_key(code(KeyCode::Enter));
    let steer = format!("  > now{}after the current tool call", " ".repeat(25));
    let queue = format!("  > later{}when this run ends", " ".repeat(32));
    assert_eq!(pending_rows(&mut app), [steer, queue.clone()]);
    feed(&mut app, &events, vec![user_message("now")]);
    assert_eq!(pending_rows(&mut app), [queue]);
    feed(
        &mut app,
        &events,
        vec![user_message("rewritten by a plugin")],
    );
    assert!(pending_rows(&mut app).is_empty());
}

#[test]
fn pending_rows_fold_past_three_and_clear_on_session_change() {
    let (mut app, _rx, events) = app_with_events();
    lock(app.session_usage.as_ref().unwrap()).working = true;
    for text in ["one", "two", "three", "four", "five"] {
        app.handle_submit(text.into(), true);
    }
    let mut terminal = Terminal::new(TestBackend::new(60, 14)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let rows = snapshot_rows(&terminal);
    let first = rows.iter().position(|r| r.starts_with("  > one")).unwrap();
    assert!(rows[first + 2].starts_with("  > three"), "{rows:#?}");
    assert_eq!(rows[first + 3], "  +2 more");
    assert!(rows[first + 4].starts_with('\u{256d}'), "{rows:#?}");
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
    assert!(app.pending.is_empty());
}

#[test]
fn a_returned_prompt_with_an_image_keeps_the_selected_draft() {
    let (mut app, _rx, _buffer) = app_with_config(&[]);
    app.input.insert_text("draft");
    app.input.select((0, 1), (4, 5));
    let image = kage_core::Content::Image {
        source: kage_core::MediaSource::Base64 {
            data: "AAAA".into(),
        },
        mime: "image/png".into(),
    };
    app.restore_prompt_into_draft(app.focus, vec![image]);
    assert!(app.input.text().starts_with("draft"));
}

#[test]
fn recall_pulls_the_newest_pending_prompt_back_into_the_editor() {
    let (mut app, rx, events) = app_with_events();
    lock(app.session_usage.as_ref().unwrap()).working = true;
    app.handle_submit("first steer".into(), false);
    app.handle_submit("queued one".into(), true);
    while rx.try_recv().is_ok() {}

    // Recall unwinds the submissions in reverse order.
    app.apply(InputAction::RecallPrompt);
    assert_eq!(
        rx.recv_timeout(Duration::from_millis(100)).unwrap(),
        RunRequest::RecallPrompt {
            session: None,
            delivery: kage_core::protocol::Delivery::Queue,
        }
    );
    feed(
        &mut app,
        &events,
        vec![
            kage_core::protocol::HostEvent::PromptWithdrawn {
                delivery: kage_core::protocol::Delivery::Queue,
                id: None,
                content: Some(vec![
                    kage_core::Content::Text {
                        text: "queued one".into(),
                    },
                    kage_core::Content::Image {
                        source: kage_core::MediaSource::Base64 {
                            data: "AAAA".into(),
                        },
                        mime: "image/png".into(),
                    },
                ]),
            }
            .into(),
        ],
    );
    assert_eq!(
        app.input().text(),
        "queued one\n\n[\u{200b}image #1 recall image/png 3 B] "
    );
    assert_eq!(app.input().attached().len(), 1);
    assert_eq!(pending_rows(&mut app).len(), 1, "the steer row stays");

    app.apply(InputAction::RecallPrompt);
    assert_eq!(
        rx.recv_timeout(Duration::from_millis(100)).unwrap(),
        RunRequest::RecallPrompt {
            session: None,
            delivery: kage_core::protocol::Delivery::Steer,
        }
    );
    feed(
        &mut app,
        &events,
        vec![
            kage_core::protocol::HostEvent::PromptWithdrawn {
                delivery: kage_core::protocol::Delivery::Steer,
                id: None,
                content: Some(vec![kage_core::Content::Text {
                    text: "first steer".into(),
                }]),
            }
            .into(),
        ],
    );
    assert!(pending_rows(&mut app).is_empty());
    assert_eq!(
        app.input().text(),
        "first steer\n\nqueued one\n\n[\u{200b}image #1 recall image/png 3 B] "
    );
}

#[test]
fn recall_when_the_engine_queue_was_empty_keeps_the_row() {
    let (mut app, _rx, events) = app_with_events();
    lock(app.session_usage.as_ref().unwrap()).working = true;
    app.handle_submit("still queued".into(), true);
    feed(
        &mut app,
        &events,
        vec![
            kage_core::protocol::HostEvent::PromptWithdrawn {
                delivery: kage_core::protocol::Delivery::Queue,
                id: None,
                content: None,
            }
            .into(),
        ],
    );
    assert_eq!(pending_rows(&mut app).len(), 1);
    assert!(app.input().text().is_empty());
}

#[test]
fn up_on_the_prompt_recalls_a_pending_prompt() {
    let (mut app, rx, _events) = app_with_events();
    lock(app.session_usage.as_ref().unwrap()).working = true;
    app.handle_submit("queued one".into(), true);
    while rx.try_recv().is_ok() {}
    app.handle_key(code(KeyCode::Up));
    assert_eq!(
        rx.recv_timeout(Duration::from_millis(100)).unwrap(),
        RunRequest::RecallPrompt {
            session: None,
            delivery: kage_core::protocol::Delivery::Queue,
        }
    );
}

#[test]
fn recall_with_nothing_pending_sends_nothing() {
    let (mut app, rx, _events) = app_with_events();
    app.apply(InputAction::RecallPrompt);
    assert!(rx_idle(&rx));
}

#[test]
fn pasting_an_image_path_attaches_instead_of_inserting_text() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    let dir = tempfile::tempdir().unwrap();
    let png = dir.path().join("caf\u{e9} \u{1f5d7}.png");
    std::fs::write(&png, [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1]).unwrap();

    app.handle_paste(&png.to_string_lossy());
    assert_eq!(app.input.attached().len(), 1, "image path attached");
    assert!(
        app.input
            .text()
            .contains("[\u{200b}image #1 caf\u{e9} \u{1f5d7}.png"),
        "an editable marker is inserted, not the raw path: {:?}",
        app.input.text()
    );
    assert!(
        !app.input.text().contains(&*dir.path().to_string_lossy()),
        "the path itself was not pasted as text: {:?}",
        app.input.text()
    );

    app.handle_paste("just some text");
    assert_eq!(app.input.attached().len(), 1, "no new attachment");
    assert!(
        app.input.text().contains("just some text"),
        "non-image paste inserted verbatim"
    );
}

#[test]
fn attach_uses_the_parsed_path_for_slash_and_colon_commands() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    let registry: Vec<&CommandSpec> = BUILTIN_COMMANDS.iter().collect();
    let dir = tempfile::tempdir().unwrap();
    let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1];

    let spaced = dir.path().join("my shot \u{e9}.png");
    std::fs::write(&spaced, png).unwrap();
    let line = format!("attach \"{}\"", spaced.display());
    app.run_command_validated(&line, &registry);
    assert_eq!(
        app.input.attached().len(),
        1,
        "a quoted path with spaces and unicode attaches through /attach"
    );

    let second = dir.path().join("second shot \u{1f5d7}.png");
    std::fs::write(&second, png).unwrap();
    let line = format!("attach \"{}\"", second.display());
    app.run_command_line(&line, &registry, ':');
    assert_eq!(
        app.input.attached().len(),
        2,
        "a quoted path with spaces and unicode attaches through :attach"
    );
}

#[test]
fn shell_submit_sends_run_shell_without_a_user_block() {
    let buffer = shared_buffer();
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    app.input.set_modeless(true);
    for c in "!ls".chars() {
        app.dispatch_key(key(c));
    }
    app.dispatch_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    match rx.recv_timeout(Duration::from_millis(100)).unwrap() {
        RunRequest::RunShell(cmd) => assert_eq!(cmd, "ls"),
        other => panic!("expected RunShell, got {other:?}"),
    }
    assert!(
        !buffer
            .lock()
            .unwrap()
            .blocks()
            .iter()
            .any(|b| matches!(b.as_ref(), crate::buffer::Block::User { .. })),
        "shell submit must not paint a user block"
    );
}

/// An undo puts the removed prompt back into the editor: text above any
/// draft, images back as attachments.
#[test]
fn undo_restores_the_removed_prompt_into_the_editor() {
    let (mut app, _rx, events) = app_with_events();
    app.input.splice(0, 0, "a draft");
    feed(
        &mut app,
        &events,
        vec![
            kage_core::protocol::HostEvent::Undone {
                prompt: Some(vec![
                    kage_core::Content::Text {
                        text: "redo me".into(),
                    },
                    kage_core::Content::Image {
                        source: kage_core::MediaSource::Base64 {
                            data: "AAAA".into(),
                        },
                        mime: "image/png".into(),
                    },
                ]),
            }
            .into(),
        ],
    );
    // Images attach at the editor's end, so with a draft present the
    // chip lands after it (same as prompt recall).
    assert_eq!(
        app.input().text(),
        "redo me\n\na draft[\u{200b}image #1 recall image/png 3 B] "
    );
    assert_eq!(app.input().attached().len(), 1);
}

/// An undo without restorable content only says so.
#[test]
fn undo_without_a_prompt_leaves_the_editor_alone() {
    let (mut app, _rx, events) = app_with_events();
    app.input.splice(0, 0, "a draft");
    feed(
        &mut app,
        &events,
        vec![kage_core::protocol::HostEvent::Undone { prompt: None }.into()],
    );
    assert_eq!(app.input().text(), "a draft");
    assert_eq!(app.input().attached().len(), 0);
}

#[test]
fn a_recalled_followup_can_be_edited_and_force_steered() {
    let (mut app, rx, events) = app_with_events();
    lock(app.session_usage.as_ref().unwrap()).working = true;
    for c in "followup".chars() {
        app.handle_key(key(c));
    }
    app.handle_key(code(KeyCode::Enter));
    assert!(matches!(
        rx.try_recv().unwrap(),
        RunRequest::Submit { queue: false, .. }
    ));
    app.handle_key(code(KeyCode::Up));
    assert!(matches!(
        rx.try_recv().unwrap(),
        RunRequest::RecallPrompt {
            delivery: kage_core::protocol::Delivery::Steer,
            ..
        }
    ));
    feed(
        &mut app,
        &events,
        vec![
            kage_core::protocol::HostEvent::PromptWithdrawn {
                delivery: kage_core::protocol::Delivery::Steer,
                id: None,
                content: Some(vec![kage_core::Content::Text {
                    text: "followup".into(),
                }]),
            }
            .into(),
        ],
    );
    assert!(app.pending.is_empty());
    assert_eq!(app.input.text(), "followup");
    app.handle_key(key('!'));
    assert!(app.footer_hint().contains("ctrl+x steers now"));
    app.handle_key(ctrl('x'));
    assert_eq!(
        rx.try_recv().unwrap(),
        RunRequest::SteerNow {
            text: "followup!".into(),
            images: Vec::new(),
            pastes: Box::default(),
        }
    );
}

/// Submits the draft and returns the text and the pastes it sends.
fn submitted(app: &mut App, rx: &mpsc::Receiver<RunRequest>) -> (String, Box<[Paste]>) {
    app.handle_key(code(KeyCode::Enter));
    match rx.recv_timeout(Duration::from_millis(100)).unwrap() {
        RunRequest::Submit { text, pastes, .. } => (text, pastes),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn a_very_large_paste_goes_as_a_file_and_comes_back_when_recalled() {
    let (mut app, rx, events) = app_with_events();
    let big = "line of a log\n".repeat(10_000);
    app.input.insert_text("why does this fail? ");
    app.handle_paste(&big);
    let (text, pastes) = submitted(&mut app, &rx);
    assert_eq!(text, "why does this fail? [paste #1: 136 KB file]");
    assert_eq!(&*pastes[0].text, big);

    feed(
        &mut app,
        &events,
        vec![
            kage_core::protocol::HostEvent::PromptWithdrawn {
                delivery: kage_core::protocol::Delivery::Queue,
                id: None,
                content: Some(vec![
                    kage_core::Content::Text { text },
                    kage_core::Content::Text {
                        text: pastes[0].inline(),
                    },
                ]),
            }
            .into(),
        ],
    );
    let (_, again) = submitted(&mut app, &rx);
    assert_eq!(&*again[0].text, big);
}

#[test]
fn ctrl_o_puts_a_very_large_paste_into_the_prompt() {
    let (mut app, rx, _events) = app_with_events();
    let big = "x".repeat(kage_client::paste::FILE_BYTES + 1);
    app.handle_paste(&big);
    app.handle_key(ctrl('o'));
    let (text, pastes) = submitted(&mut app, &rx);
    assert_eq!(text, big);
    assert!(pastes.is_empty());
}

#[test]
fn a_refused_command_leaves_the_draft_as_it_was() {
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(shared_buffer(), tx);
    app.input.paste("/nosuch ");
    app.input.paste(&"line\n".repeat(40));
    app.input.paste(" end");
    let draft = app.input.text().to_owned();
    app.input.set_cursor(8);
    app.dispatch_key(code(KeyCode::Enter));
    assert_eq!(app.input.text(), draft);
    assert_eq!(app.input.cursor(), 8);
    assert_eq!(app.input.collapsed_paste_count(), 1);
}
