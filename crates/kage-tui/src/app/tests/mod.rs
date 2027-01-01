//! Integration tests for the App event and render loop.

use std::collections::HashMap;
use std::sync::mpsc;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use kage_core::config::KeybindingsConfig;
use kage_core::keymap::Keymap;

use super::*;
use crate::events::shared_buffer;
use crate::overlay::ivy::{CandidateKind, from_pick_items};

impl App {
    fn open_test_surface(&mut self, surface: IvySurface, items: Vec<PickItem>) {
        let kind = match surface {
            IvySurface::Model => CandidateKind::Model,
            IvySurface::Session => CandidateKind::Session,
            IvySurface::Jump => CandidateKind::Jump,
            IvySurface::History => CandidateKind::History,
            IvySurface::Command => CandidateKind::Command,
            IvySurface::Mcp => CandidateKind::Mcp,
            IvySurface::Rewind => CandidateKind::Rewind,
            IvySurface::RewindChoice => CandidateKind::RewindChoice,
            IvySurface::Mode => CandidateKind::Mode,
            IvySurface::Permission => CandidateKind::Permission,
            IvySurface::Theme => CandidateKind::Theme,
            IvySurface::File => CandidateKind::File,
            IvySurface::Agents => CandidateKind::Agent,
            IvySurface::Usage => CandidateKind::Usage,
        };
        self.open_ivy_surface(surface, "busy", from_pick_items(kind, items));
    }

    fn ivy_selected_value(&self) -> Option<String> {
        self.ivy
            .as_ref()
            .and_then(|panel| panel.selected_candidate())
            .map(super::ivy::candidate_value)
    }

    fn ivy_values(&self) -> Vec<String> {
        self.ivy
            .as_ref()
            .map(|panel| {
                panel
                    .visible()
                    .iter()
                    .map(super::ivy::candidate_value)
                    .collect()
            })
            .unwrap_or_default()
    }
}

mod agents;
mod approvals;
mod bindings;
mod commands;
mod completion;
mod dialogs;
mod edits;
mod ivy;
mod mcp;
mod mouse;
mod notifications;
mod pickers;
mod plugins;
mod prompts;
mod screen;
mod scroll;
mod search;

fn key(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn code(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn default_keymap() -> Keymap {
    kage_plugin::keymap::default_keymap()
}

/// An App whose keymap holds the embedded defaults, as the TUI builds
/// it with no plugins and no user config.
fn app_with_defaults(buffer: SharedBuffer, tx: Sender<RunRequest>) -> App {
    let mut app = App::new(buffer, tx);
    app.set_keymap(Arc::new(Mutex::new(default_keymap())));
    app
}

/// An App whose keymap holds the defaults and `bindings` as
/// `keybindings.bindings`.
fn app_with_config(bindings: &[(&str, &str)]) -> (App, mpsc::Receiver<RunRequest>, SharedBuffer) {
    let keybindings = KeybindingsConfig {
        bindings: bindings
            .iter()
            .map(|(lhs, rhs)| ((*lhs).to_owned(), (*rhs).to_owned()))
            .collect(),
        ..KeybindingsConfig::default()
    };
    let rt = kage_plugin::PluginRuntime::builder()
        .keybindings(keybindings)
        .build();
    assert!(rt.keymap_errors().is_empty(), "{:?}", rt.keymap_errors());
    let buffer = shared_buffer();
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(buffer.clone(), tx);
    app.set_keymap(rt.keymap());
    (app, rx, buffer)
}

/// An App whose keymap holds the defaults changed by `edits`: a mode, a
/// key sequence and what it runs, or `None` to unmap it.
fn app_with_keys(
    edits: &[(kage_core::keymap::Mode, &str, Option<Rhs>)],
) -> (App, mpsc::Receiver<RunRequest>, SharedBuffer) {
    let (mut app, rx, buffer) = app_with_config(&[]);
    let mut map = default_keymap();
    for (mode, lhs, rhs) in edits {
        let keys = kage_core::keymap::parse_keys(lhs, "\\").unwrap();
        match rhs {
            Some(rhs) => {
                map.set(
                    *mode,
                    keys,
                    kage_core::keymap::Mapping {
                        rhs: rhs.clone(),
                        desc: None,
                        group: None,
                        owner: kage_core::keymap::OWNER_CONFIG.to_owned(),
                    },
                );
            }
            None => {
                map.del(*mode, &keys).unwrap();
            }
        }
    }
    app.set_keymap(Arc::new(Mutex::new(map)));
    (app, rx, buffer)
}

fn act(name: &str) -> Rhs {
    Rhs::action(name, None).unwrap()
}

/// Resolve `key` through the keymap and the editor grammar without
/// carrying it out.
fn routes(app: &mut App, key: KeyEvent) -> Vec<Routed> {
    app.route_editor_key(key, Instant::now())
}

fn input(action: InputAction) -> Vec<Routed> {
    vec![Routed::Input(action)]
}

fn last_block_text(buffer: &SharedBuffer) -> String {
    match buffer.lock().unwrap().blocks().last().map(Arc::as_ref) {
        Some(crate::buffer::Block::Custom { text, .. }) => text.clone(),
        other => panic!("expected a custom block, got {other:?}"),
    }
}

fn last_notification(app: &App) -> crate::notifications::Notification {
    lock(&app.notifications)
        .history
        .back()
        .expect("notification recorded")
        .clone()
}

fn flash_text(app: &App) -> String {
    lock(&app.notifications)
        .current_flash()
        .map(|flash| flash.text.clone())
        .unwrap_or_default()
}

fn assert_error_notification(app: &App, expected: &str) {
    let notification = last_notification(app);
    assert_eq!(notification.level, kage_core::protocol::NoticeLevel::Error);
    assert!(notification.text.contains(expected), "{notification:?}");
}

fn envelope(
    session: kage_core::SessionId,
    seq: u64,
    event: impl Into<kage_core::protocol::Event>,
) -> kage_core::protocol::Envelope {
    kage_core::protocol::Envelope {
        session,
        seq,
        event: event.into(),
    }
}

/// An App fed by an engine event channel.
fn app_with_events() -> (
    App,
    mpsc::Receiver<RunRequest>,
    mpsc::Sender<kage_core::protocol::Envelope>,
) {
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(shared_buffer(), tx);
    let (events_tx, events_rx) = mpsc::channel();
    app.set_engine_events(events_rx);
    app.set_session_usage(crate::usage::shared_session_usage());
    (app, rx, events_tx)
}

/// Feed `events` as one session's envelopes and drain them.
fn feed(
    app: &mut App,
    events: &mpsc::Sender<kage_core::protocol::Envelope>,
    batch: Vec<kage_core::protocol::Event>,
) {
    let session = app.active_session.unwrap_or_default();
    for event in batch {
        let seq = next_seq(session);
        events.send(envelope(session, seq, event)).unwrap();
    }
    app.drain_engine_events();
}

fn shell_start(id: &str) -> kage_core::protocol::Event {
    kage_core::LoopEvent::ToolCallStart {
        id: kage_core::ToolCallId::new(id),
        name: "shell".into(),
        input_partial: serde_json::json!({ "command": "ls" }),
    }
    .into()
}

fn permission_request(id: &str, request: u64) -> kage_core::protocol::Event {
    kage_core::protocol::HostEvent::PermissionRequested {
        request_id: kage_core::protocol::RequestId(request),
        tool_call_id: Some(kage_core::ToolCallId::new(id)),
        tool: "shell".into(),
        subject: "ls".into(),
        input: serde_json::json!({ "command": "ls" }),
        grant: kage_core::protocol::PermissionGrant::Tool,
        change: None,
    }
    .into()
}

fn tool_phase(app: &App, id: &str) -> crate::view::tool_view::ToolPhase {
    let buf = app.buffer.lock().unwrap();
    buf.blocks()
        .iter()
        .find_map(|b| match b.as_ref() {
            crate::buffer::Block::ToolCall { call_id, phase, .. } if call_id == id => Some(*phase),
            _ => None,
        })
        .expect("tool call present")
}

/// A moment past the approval panel's type-ahead guard.
fn past_guard() -> Instant {
    Instant::now() + crate::overlay::approval::TYPE_AHEAD_GUARD + Duration::from_millis(100)
}

/// Continues one envelope sequence per session across batches. The
/// consumer ignores `seq` today; the helpers keep it ascending per
/// session so a future consumer never sees a batch restart the count.
#[derive(Default)]
struct Sequencer {
    next: HashMap<kage_core::SessionId, u64>,
}

impl Sequencer {
    fn next(&mut self, session: kage_core::SessionId) -> u64 {
        let next = self.next.entry(session).or_insert(0);
        *next += 1;
        *next
    }
}

std::thread_local! {
    static SEQUENCER: std::cell::RefCell<Sequencer> =
        std::cell::RefCell::new(Sequencer::default());
}

/// The next sequence number of `session`, continuing earlier batches.
fn next_seq(session: kage_core::SessionId) -> u64 {
    SEQUENCER.with(|seq| seq.borrow_mut().next(session))
}

/// Every request the app sent, unfiltered, so a stray `Cancel` or
/// `AnswerQuestion` fails the comparison instead of hiding behind a
/// whitelist.
fn resolutions(rx: &mpsc::Receiver<RunRequest>) -> Vec<RunRequest> {
    rx.try_iter().collect()
}

/// Whether the request channel is merely empty. `Disconnected` reads
/// as broken, not idle, so a dropped sender can never pass as "the
/// app sent nothing".
fn rx_idle(rx: &mpsc::Receiver<RunRequest>) -> bool {
    matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty))
}

fn user_message(text: &str) -> kage_core::protocol::Event {
    let message = kage_core::Message::new(
        kage_core::Role::User,
        vec![kage_core::Content::Text { text: text.into() }],
        None,
    );
    kage_core::LoopEvent::MessageAppended {
        message: std::sync::Arc::new(message),
    }
    .into()
}

fn pending_rows(app: &mut App) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
    app.render_into(&mut terminal).unwrap();
    snapshot_rows(&terminal)
        .into_iter()
        .filter(|r| r.starts_with("  > "))
        .collect()
}

/// Render `app` into a fresh 60x10 terminal.
fn render_app(app: &mut App) -> Terminal<TestBackend> {
    let mut terminal = Terminal::new(TestBackend::new(60, 10)).unwrap();
    app.render_into(&mut terminal).unwrap();
    terminal
}

fn snapshot_rows(terminal: &Terminal<TestBackend>) -> Vec<String> {
    let buf = terminal.backend().buffer();
    let mut out = Vec::new();
    for y in 0..buf.area.height {
        let mut row = String::new();
        for x in 0..buf.area.width {
            row.push_str(buf[(x, y)].symbol());
        }
        out.push(row.trim_end().to_owned());
    }
    out
}

fn type_str(app: &mut App, s: &str) {
    for c in s.chars() {
        app.handle_key(key(c));
    }
}

fn defaults_app() -> App {
    let (tx, _rx) = mpsc::channel();
    app_with_defaults(shared_buffer(), tx)
}

fn alt(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT)
}

/// Send `batch` as envelopes of `session` and drain them.
fn send_to(
    app: &mut App,
    events: &mpsc::Sender<kage_core::protocol::Envelope>,
    session: kage_core::SessionId,
    batch: Vec<kage_core::protocol::Event>,
) {
    for event in batch {
        let seq = next_seq(session);
        events.send(envelope(session, seq, event)).unwrap();
    }
    app.drain_engine_events();
}

/// Run the main session's `agent` call `call` and announce the agent it
/// starts, which has not run yet. Returns the agent's session.
fn spawn_agent(
    app: &mut App,
    events: &mpsc::Sender<kage_core::protocol::Envelope>,
    call: &str,
    agent: &str,
) -> kage_core::SessionId {
    let input = serde_json::json!({
        "agent": agent,
        "description": format!("{agent} task"),
        "prompt": "go",
    });
    feed(
        app,
        events,
        vec![
            kage_core::LoopEvent::ToolCallStart {
                id: kage_core::ToolCallId::new(call),
                name: "agent".into(),
                input_partial: input,
            }
            .into(),
            kage_core::LoopEvent::ToolExecutionStart {
                id: kage_core::ToolCallId::new(call),
            }
            .into(),
        ],
    );
    let child = kage_core::SessionId::new();
    let spawned = kage_core::protocol::HostEvent::AgentSpawned {
        parent: app.active_session.unwrap(),
        tool_call_id: kage_core::ToolCallId::new(call),
        agent: agent.into(),
        description: format!("{agent} task"),
        swarm: None,
        background: false,
    };
    send_to(app, events, child, vec![spawned.into()]);
    child
}

fn run_ended(outcome: kage_core::protocol::RunOutcome) -> kage_core::protocol::Event {
    kage_core::protocol::HostEvent::RunEnded {
        outcome,
        turn: None,
    }
    .into()
}

#[test]
fn a_compaction_card_gains_its_token_delta_when_the_next_usage_arrives() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    let (events_tx, events_rx) = mpsc::channel();
    app.set_engine_events(events_rx);
    app.set_session_usage(crate::usage::shared_session_usage());
    let events = events_tx;

    feed(
        &mut app,
        &events,
        vec![
            kage_core::LoopEvent::CompactionStarted {
                summarized: 12,
                kept: 4,
            }
            .into(),
            kage_core::LoopEvent::Compaction {
                kept: 4,
                summarized: 12,
                summary: "kept decisions".into(),
                before: 84_000,
                estimate: 0,
            }
            .into(),
        ],
    );
    assert!(
        last_block_text(&buffer)
            .starts_with("Compacted history (12 messages summarized, 4 kept)\n")
    );

    // The engine's estimate updates the footer but leaves the card
    // waiting for the real fill.
    feed(
        &mut app,
        &events,
        vec![
            kage_core::protocol::HostEvent::UsageUpdated {
                usage: kage_core::protocol::Usage {
                    context_used: 15_000,
                    context_estimated: true,
                    ..Default::default()
                },
            }
            .into(),
        ],
    );
    assert!(
        last_block_text(&buffer)
            .starts_with("Compacted history (12 messages summarized, 4 kept)\n")
    );

    feed(
        &mut app,
        &events,
        vec![
            kage_core::protocol::HostEvent::UsageUpdated {
                usage: kage_core::protocol::Usage {
                    context_used: 12_000,
                    ..Default::default()
                },
            }
            .into(),
        ],
    );
    assert!(
        last_block_text(&buffer).starts_with(
            "Compacted history (12 messages summarized, 4 kept) \u{b7} 84k \u{2192} 12k tokens\n"
        ),
        "{}",
        last_block_text(&buffer)
    );

    feed(
        &mut app,
        &events,
        vec![
            run_ended(kage_core::protocol::RunOutcome::Completed),
            kage_core::protocol::HostEvent::UsageUpdated {
                usage: kage_core::protocol::Usage {
                    context_used: 13_000,
                    ..Default::default()
                },
            }
            .into(),
        ],
    );
    assert!(!last_block_text(&buffer).contains("13k"));
}

/// A failed compaction closes the modeline's compacting indicator and
/// leaves an error block naming the failure.
#[test]
fn a_failed_compaction_closes_the_compacting_indicator() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer.clone(), tx);
    let (events_tx, events_rx) = mpsc::channel();
    app.set_engine_events(events_rx);
    app.set_session_usage(crate::usage::shared_session_usage());
    let events = events_tx;

    feed(
        &mut app,
        &events,
        vec![
            kage_core::LoopEvent::CompactionStarted {
                summarized: 12,
                kept: 4,
            }
            .into(),
        ],
    );
    assert!(app.compacting.is_some(), "the indicator opens on start");

    feed(
        &mut app,
        &events,
        vec![
            kage_core::LoopEvent::Error {
                kind: kage_core::LoopError::Compaction {
                    message: "provider error: HTTP 503".into(),
                },
            }
            .into(),
        ],
    );
    assert!(
        app.compacting.is_none(),
        "the failure must close the indicator"
    );
    assert!(
        last_block_text(&buffer).contains("Compaction failed: provider error: HTTP 503"),
        "{}",
        last_block_text(&buffer)
    );
}

/// The pinned rows as `(depth, agent, state)`.
fn pinned(app: &App) -> Vec<(usize, String, crate::view::AgentRowState)> {
    app.agent_rows()
        .into_iter()
        .map(|row| (row.depth, row.agent, row.state))
        .collect()
}

fn rendered(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    app.render_into(&mut terminal).unwrap();
    snapshot_rows(&terminal)
}

#[test]
fn the_sequencer_continues_one_stream_per_session() {
    let (a, b) = (kage_core::SessionId::new(), kage_core::SessionId::new());
    let mut seq = Sequencer::default();
    assert_eq!(seq.next(a), 1);
    assert_eq!(seq.next(b), 1);
    assert_eq!(seq.next(a), 2);
    assert_eq!(seq.next(a), 3);
    assert_eq!(seq.next(b), 2);
}

#[test]
fn interleaved_session_batches_still_route_to_their_own_session() {
    let (mut app, _rx, events) = app_with_events();
    let (a, b) = (kage_core::SessionId::new(), kage_core::SessionId::new());
    let notice = |text: &str| {
        kage_core::protocol::HostEvent::Notice {
            level: kage_core::protocol::NoticeLevel::Error,
            text: text.into(),
            transient: false,
        }
        .into()
    };
    for n in 0..3 {
        send_to(&mut app, &events, a, vec![notice(&format!("a{n}"))]);
        send_to(&mut app, &events, b, vec![notice(&format!("b{n}"))]);
    }
    assert_eq!(app.active_session, Some(a), "the first session is main");
    let blocks: Vec<String> = app
        .buffer
        .lock()
        .unwrap()
        .blocks()
        .iter()
        .filter_map(|b| match b.as_ref() {
            crate::buffer::Block::Custom { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(blocks, ["a0", "a1", "a2"], "b never leaks in");
}
