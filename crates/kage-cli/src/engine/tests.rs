use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use kage_core::Content;
use kage_core::agent_report::{AgentLimit, AgentMail, AgentReport, ReportState};
use kage_core::agents::{AgentDefs, Isolation};
use kage_core::permissions::{PermissionAction, PermissionsConfig};
use kage_core::protocol::{EXIT_PLAN_TOOL, Envelope, Event, RunOutcome};
use kage_core::{LoopError, LoopEvent, StopReason, TokenUsage, ToolCallId, ToolOutput};
use kage_plugin::PluginRuntime;
use kage_provider::testing::MockProvider;
use kage_provider::{
    EventStream, Provider, ProviderError, ProviderEvent, ProviderMetadata, StreamRequest,
};
use kage_session::{EntryId, FORMAT_VERSION, Header, SessionWriter};
use kage_tools::{Tool, ToolContext, ToolError};

use super::shell::run_shell;
use super::*;

const WAIT: Duration = Duration::from_secs(20);

fn assert_cost(actual: f64, expected: f64) {
    assert!((actual - expected).abs() < 1e-12, "{actual} != {expected}");
}

fn text_turn(text: &str) -> Vec<Result<ProviderEvent, ProviderError>> {
    vec![
        Ok(ProviderEvent::MessageStart),
        Ok(ProviderEvent::TextDelta { delta: text.into() }),
        Ok(ProviderEvent::MessageEnd {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage {
                input: 10,
                output: 2,
                ..TokenUsage::default()
            },
        }),
    ]
}

/// A provider whose first stream panics, then answers with text.
#[derive(Debug)]
struct PanicOnceProvider {
    calls: std::sync::atomic::AtomicUsize,
    metadata: ProviderMetadata,
}

impl PanicOnceProvider {
    fn new() -> Self {
        Self {
            calls: std::sync::atomic::AtomicUsize::new(0),
            metadata: ProviderMetadata {
                id: "mock".into(),
                display_name: "Panic".into(),
                supports_caching: false,
                supports_thinking: false,
                supports_tool_use: false,
            },
        }
    }
}

impl Provider for PanicOnceProvider {
    fn metadata(&self) -> &ProviderMetadata {
        &self.metadata
    }

    fn stream(
        &self,
        _req: StreamRequest,
        _cancel: &CancelFlag,
    ) -> Result<EventStream, ProviderError> {
        assert!(
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) != 0,
            "provider stream panicked"
        );
        Ok(Box::new(text_turn("recovered").into_iter()))
    }
}

fn tool_turn(tool: &str) -> Vec<Result<ProviderEvent, ProviderError>> {
    let id = ToolCallId::new(format!("call_{tool}"));
    vec![
        Ok(ProviderEvent::MessageStart),
        Ok(ProviderEvent::ToolCallStart {
            id: id.clone(),
            name: tool.into(),
        }),
        Ok(ProviderEvent::ToolCallEnd {
            id,
            input: serde_json::json!({}),
        }),
        Ok(ProviderEvent::MessageEnd {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        }),
    ]
}

/// Blocks until the test releases it or the run is cancelled.
#[derive(Debug)]
struct Gate {
    /// Registered tool name, so a test can host several independent
    /// gates.
    name: &'static str,
    release: Mutex<Receiver<()>>,
}

impl Tool for Gate {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &'static str {
        "waits for the test"
    }
    fn schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn risk(&self) -> kage_core::Risk {
        kage_core::Risk::Read
    }
    fn execution_mode(&self) -> Option<kage_tools::ExecMode> {
        Some(kage_tools::ExecMode::Parallel)
    }
    fn execute(
        &self,
        _input: serde_json::Value,
        cx: &ToolContext<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let release = lock(&self.release);
        loop {
            if cx.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            if release.recv_timeout(Duration::from_millis(10)).is_ok() {
                return Ok(ToolOutput {
                    text: "released".into(),
                    ..ToolOutput::default()
                });
            }
        }
    }
}

struct Harness {
    engine: Engine,
    events: Receiver<Envelope>,
    release: mpsc::Sender<()>,
    tools: ToolRegistry,
}

fn harness(mock: MockProvider) -> Harness {
    harness_on(ProviderRegistry::new().with(Arc::new(mock)))
}

fn harness_on(registry: ProviderRegistry) -> Harness {
    let (release, release_rx) = channel();
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(Gate {
        name: "gate",
        release: Mutex::new(release_rx),
    }));
    let (tx, events) = channel();
    let collector: Subscriber = Box::new(move |envelope| {
        let _ = tx.send(envelope.clone());
    });
    let engine = Engine::start(Arc::new(registry));
    engine.subscribe(collector);
    Harness {
        engine,
        events,
        release,
        tools,
    }
}

impl Harness {
    fn open(&self, id: SessionId, recorder: Option<Recorder>) {
        self.open_with(
            id,
            recorder,
            PermissionGate::new(PermissionsConfig::default()),
        );
    }

    fn open_with(&self, id: SessionId, recorder: Option<Recorder>, gate: PermissionGate) {
        self.engine.open(SessionSpec {
            recorder,
            gate,
            ..self.spec(id)
        });
    }

    fn spec(&self, id: SessionId) -> SessionSpec {
        SessionSpec {
            id,
            model: "mock/m".into(),
            cx: AgentContext::new("m", "").with_workdir(std::env::temp_dir()),
            recorder: None,
            initial_usage: None,
            tools: self.tools.clone(),
            plugins: None,
            gate: PermissionGate::new(PermissionsConfig::default()),
            loop_cfg: LoopConfig::default(),
            mcp: None,
            interactive: true,
            title: false,
            has_title: false,
            agents: None,
            shell: None,
        }
    }
}

fn prompt(engine: &Engine, session: SessionId, text: &str, delivery: Delivery) {
    engine.send(Command::to(
        session,
        CommandKind::Prompt {
            content: vec![Content::Text { text: text.into() }],
            delivery,
        },
    ));
}

fn prompt_content(engine: &Engine, session: SessionId, content: Vec<Content>, delivery: Delivery) {
    engine.send(Command::to(
        session,
        CommandKind::Prompt { content, delivery },
    ));
}

/// Collect envelopes until `count` runs have ended.
fn until_runs_end(events: &Receiver<Envelope>, count: usize) -> Vec<Envelope> {
    let mut seen = Vec::new();
    let mut ended = 0;
    while ended < count {
        let envelope = events.recv_timeout(WAIT).expect("engine stalled");
        if matches!(envelope.event, Event::Host(HostEvent::RunEnded { .. })) {
            ended += 1;
        }
        seen.push(envelope);
    }
    seen
}

/// Collect envelopes until `count` runs have ended, freeing gated tool
/// calls as they appear: the title call runs beside the run, so no test
/// may assume which provider call consumes which script slot.
fn pump_runs_end(h: &Harness, events: &Receiver<Envelope>, count: usize) -> Vec<Envelope> {
    let mut seen = Vec::new();
    let mut ended = 0;
    let mut freed = Instant::now();
    let deadline = Instant::now() + WAIT;
    while ended < count {
        assert!(
            Instant::now() <= deadline,
            "engine stalled; {ended} of {count} runs ended"
        );
        match events.recv_timeout(Duration::from_millis(20)) {
            Ok(envelope) => {
                if matches!(envelope.event, Event::Host(HostEvent::RunEnded { .. })) {
                    ended += 1;
                }
                seen.push(envelope);
                continue;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("engine hung up")
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        if freed.elapsed() >= Duration::from_millis(50) {
            h.release.send(()).ok();
            freed = Instant::now();
        }
    }
    seen
}

fn wait_for(events: &Receiver<Envelope>, pred: impl Fn(&Envelope) -> bool) -> Vec<Envelope> {
    let mut seen: Vec<Envelope> = Vec::new();
    loop {
        let Ok(envelope) = events.recv_timeout(WAIT) else {
            let recent: Vec<String> = seen
                .iter()
                .rev()
                .take(5)
                .map(|e| format!("{:?}", e.event))
                .collect();
            panic!("engine stalled; last events: {recent:?}")
        };
        let done = pred(&envelope);
        seen.push(envelope);
        if done {
            return seen;
        }
    }
}

fn appended_texts(events: &[Envelope]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match &e.event {
            Event::Loop(LoopEvent::MessageAppended { message }) => {
                Some(crate::cli_loop_run::first_user_text(message))
            }
            _ => None,
        })
        .collect()
}

fn outcomes(events: &[Envelope]) -> Vec<RunOutcome> {
    events
        .iter()
        .filter_map(|e| match &e.event {
            Event::Host(HostEvent::RunEnded { outcome }) => Some(outcome.clone()),
            _ => None,
        })
        .collect()
}

fn is_tool_start(envelope: &Envelope) -> bool {
    matches!(envelope.event, Event::Loop(LoopEvent::ToolCallStart { .. }))
}

/// A recorder writing `<dir>/<id>.jsonl`.
fn recorder_in(dir: &std::path::Path, id: SessionId) -> (Recorder, std::path::PathBuf) {
    let path = dir.join(format!("{id}.jsonl"));
    let writer = SessionWriter::create(
        &path,
        Header {
            version: FORMAT_VERSION,
            session: id,
            id: EntryId::new(),
            ts: chrono::Utc::now(),
            cwd: "/tmp".into(),
            model: "mock/m".into(),
            backend: None,
            system_prompt: String::new(),
            parent_session: None,
            parent_entry: None,
        },
    )
    .unwrap();
    (Recorder::new(writer, None), path)
}

fn host_events(events: &[Envelope]) -> Vec<&HostEvent> {
    events
        .iter()
        .filter_map(|e| match &e.event {
            Event::Host(host) => Some(host),
            Event::Loop(_) => None,
        })
        .collect()
}

fn notices(events: &[Envelope]) -> Vec<String> {
    host_events(events)
        .into_iter()
        .filter_map(|e| match e {
            HostEvent::Notice { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn is_notice(envelope: &Envelope) -> bool {
    matches!(envelope.event, Event::Host(HostEvent::Notice { .. }))
}

fn is_session_changed(envelope: &Envelope) -> bool {
    matches!(
        envelope.event,
        Event::Host(HostEvent::SessionChanged { .. })
    )
}

/// Opening a session reports a `[tools.<name>]` table that names no tool
/// once, and stays quiet about the per-run tools, which never reach the
/// session registry.
#[test]
fn a_tool_table_naming_no_tool_is_reported_once() {
    let h = harness(MockProvider::replaying(text_turn("reply")));
    let config: kage_core::config::ToolsConfig = toml::from_str(
        "[web-search]\nenabled = false\n[mcp_resource]\nenabled = false\n\
         [agent]\nenabled = false\n\
         [ask_user_question]\ndescription = \"Ask.\"\n",
    )
    .unwrap();
    let id = SessionId::new();
    h.engine.open(SessionSpec {
        tools: kage_tools::configured_registry(&config, &kage_core::config::ShellConfig::default()),
        ..h.spec(id)
    });
    prompt(&h.engine, id, "hi", Delivery::Queue);
    let seen = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::RunEnded { .. }))
    });
    let unmatched: Vec<String> = notices(&seen)
        .into_iter()
        .filter(|text| text.contains("matches no tool"))
        .collect();
    assert_eq!(unmatched.len(), 1, "{unmatched:?}");
    assert!(
        unmatched[0].starts_with("[tools.web-search]"),
        "{unmatched:?}"
    );
}

#[test]
fn prompt_runs_and_records_the_history() {
    let dir = tempfile::tempdir().unwrap();
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    let h = harness(MockProvider::replaying(text_turn("hello")));
    h.open(id, Some(recorder));
    prompt(&h.engine, id, "hi", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    h.engine.shutdown();

    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>());
    assert_eq!(outcomes(&events), [RunOutcome::Completed]);
    let usage = events.iter().rev().find_map(|e| match &e.event {
        Event::Host(HostEvent::UsageUpdated { usage }) => Some(*usage),
        _ => None,
    });
    assert_eq!(usage.unwrap().total.input, 10);

    let replay = kage_session::replay(&path).unwrap();
    assert_eq!(replay.history.len(), 2);
    assert_eq!(replay.history[1].parent, Some(replay.history[0].id));
    assert_eq!(replay.usage_total.input, 10);
}

#[test]
fn steered_prompt_is_delivered_at_the_next_turn() {
    let h = harness(MockProvider::sequence(vec![
        tool_turn("gate"),
        text_turn("done"),
    ]));
    let id = SessionId::new();
    h.open(id, None);
    prompt(&h.engine, id, "start", Delivery::Steer);
    wait_for(&h.events, is_tool_start);
    prompt(&h.engine, id, "also this", Delivery::Steer);
    std::thread::sleep(Duration::from_millis(50));
    h.release.send(()).unwrap();
    let events = until_runs_end(&h.events, 1);

    let roles: Vec<(Role, String)> = events
        .iter()
        .filter_map(|e| match &e.event {
            Event::Loop(LoopEvent::MessageAppended { message }) => {
                Some((message.role, crate::cli_loop_run::first_user_text(message)))
            }
            _ => None,
        })
        .collect();
    let tool_result = roles.iter().position(|(r, _)| *r == Role::ToolResult);
    let steered = roles.iter().position(|(_, t)| t == "also this");
    assert!(
        steered > tool_result,
        "steer lands after the tool result: {roles:?}"
    );
    assert_eq!(outcomes(&events), [RunOutcome::Completed]);
}

/// A prompt carrying an image steers like a text prompt: it lands in
/// history after the in-flight tool result, not after the whole run.
#[test]
fn steered_image_prompt_is_delivered_at_the_next_turn() {
    let mock = MockProvider::sequence(vec![tool_turn("gate"), text_turn("done")]);
    let h = harness(mock.clone());
    let id = SessionId::new();
    h.open(id, None);
    prompt(&h.engine, id, "start", Delivery::Steer);
    wait_for(&h.events, is_tool_start);
    prompt_content(
        &h.engine,
        id,
        vec![
            Content::Text {
                text: "look at this".into(),
            },
            Content::Image {
                source: kage_core::MediaSource::Base64 {
                    data: "aGk=".to_owned(),
                },
                mime: "image/png".to_owned(),
            },
        ],
        Delivery::Steer,
    );
    std::thread::sleep(Duration::from_millis(50));
    h.release.send(()).unwrap();
    let events = until_runs_end(&h.events, 1);

    let roles: Vec<(Role, bool)> = events
        .iter()
        .filter_map(|e| match &e.event {
            Event::Loop(LoopEvent::MessageAppended { message }) => Some((
                message.role,
                message
                    .content
                    .iter()
                    .any(|c| matches!(c, Content::Image { .. })),
            )),
            _ => None,
        })
        .collect();
    let tool_result = roles.iter().position(|(r, _)| *r == Role::ToolResult);
    let steered = roles
        .iter()
        .position(|(r, has_image)| *r == Role::User && *has_image);
    assert!(
        steered > tool_result,
        "steered image prompt lands after the tool result: {roles:?}"
    );
    assert_eq!(outcomes(&events), [RunOutcome::Completed]);
    // The image reached the provider request too.
    let request = mock.last_request().unwrap();
    assert!(request.messages.iter().any(|m| {
        m.role == Role::User && m.content.iter().any(|c| matches!(c, Content::Image { .. }))
    }));
}

#[test]
fn queued_prompt_starts_a_new_run() {
    let h = harness(MockProvider::sequence(vec![
        tool_turn("gate"),
        text_turn("first"),
        text_turn("second"),
    ]));
    let id = SessionId::new();
    h.open(id, None);
    prompt(&h.engine, id, "one", Delivery::Steer);
    wait_for(&h.events, is_tool_start);
    prompt(&h.engine, id, "two", Delivery::Queue);
    h.release.send(()).unwrap();
    let events = until_runs_end(&h.events, 2);

    assert_eq!(
        outcomes(&events),
        [RunOutcome::Completed, RunOutcome::Completed]
    );
    let run_ends = events
        .iter()
        .position(|e| matches!(e.event, Event::Host(HostEvent::RunEnded { .. })))
        .unwrap();
    assert!(appended_texts(&events[run_ends..]).contains(&"two".to_owned()));
}

#[test]
fn an_unresolvable_model_fails_queued_prompts_instead_of_stranding_them() {
    let h = harness(MockProvider::sequence(vec![
        tool_turn("gate"),
        text_turn("never read"),
        text_turn("never read either"),
    ]));
    let id = SessionId::new();
    h.open(id, None);
    prompt(&h.engine, id, "one", Delivery::Steer);
    wait_for(&h.events, is_tool_start);
    prompt(&h.engine, id, "two", Delivery::Queue);
    prompt(&h.engine, id, "three", Delivery::Queue);

    h.engine
        .commander()
        .set_registry(Arc::new(ProviderRegistry::new()));
    h.release.send(()).unwrap();
    let events = until_runs_end(&h.events, 3);
    let failed = outcomes(&events)
        .into_iter()
        .filter(|outcome| matches!(outcome, RunOutcome::Failed { .. }))
        .count();
    assert_eq!(failed, 2, "each queued prompt gets its own failure");
    h.engine.shutdown();
}

#[test]
fn a_registry_refresh_keeps_the_running_turn_on_its_provider_and_model() {
    let original = MockProvider::sequence(vec![tool_turn("gate"), text_turn("done")]);
    let replacement = MockProvider::sequence(vec![text_turn("next")]);
    let h = harness(original.clone());
    let id = SessionId::new();
    h.open(id, None);
    prompt(&h.engine, id, "one", Delivery::Steer);
    wait_for(&h.events, is_tool_start);
    prompt(&h.engine, id, "two", Delivery::Queue);

    h.engine.commander().set_registry(Arc::new(
        ProviderRegistry::new().with(Arc::new(replacement.clone())),
    ));
    h.release.send(()).unwrap();
    let events = until_runs_end(&h.events, 2);

    assert_eq!(
        outcomes(&events),
        [RunOutcome::Completed, RunOutcome::Completed]
    );
    assert_eq!(original.call_count(), 2, "the turn keeps its provider");
    assert_eq!(
        replacement.call_count(),
        1,
        "the queued turn uses the refreshed list"
    );
    assert!(
        original
            .requests()
            .iter()
            .all(|request| request.model == "m")
    );
    assert!(
        replacement
            .requests()
            .iter()
            .all(|request| request.model == "m")
    );
}

#[test]
fn an_interrupt_stops_the_run_and_runs_ahead_of_the_queue() {
    let h = harness(MockProvider::sequence(vec![
        tool_turn("gate"),
        text_turn("now done"),
        text_turn("later done"),
    ]));
    let id = SessionId::new();
    h.open(id, None);
    prompt(&h.engine, id, "one", Delivery::Steer);
    wait_for(&h.events, is_tool_start);
    prompt(&h.engine, id, "later", Delivery::Queue);
    prompt(&h.engine, id, "now", Delivery::Interrupt);
    h.release.send(()).unwrap();
    let events = until_runs_end(&h.events, 3);

    assert_eq!(
        outcomes(&events),
        [
            RunOutcome::Cancelled,
            RunOutcome::Completed,
            RunOutcome::Completed
        ],
        "the run in flight stops"
    );
    let texts = appended_texts(&events);
    let at = |text: &str| texts.iter().position(|t| t == text).unwrap();
    assert!(
        at("now") < at("later"),
        "the interrupt runs ahead of the prompt queued before it: {texts:?}"
    );
}

#[test]
fn withdraw_prompt_pops_the_newest_of_its_queue() {
    let h = harness(MockProvider::sequence(vec![
        tool_turn("gate"),
        text_turn("done"),
    ]));
    let id = SessionId::new();
    h.open(id, None);
    prompt(&h.engine, id, "start", Delivery::Steer);
    wait_for(&h.events, is_tool_start);
    prompt(&h.engine, id, "first", Delivery::Steer);
    prompt(&h.engine, id, "second", Delivery::Steer);
    prompt(&h.engine, id, "queued", Delivery::Queue);
    std::thread::sleep(Duration::from_millis(50));

    h.engine.send(Command::to(
        id,
        CommandKind::WithdrawPrompt {
            delivery: Delivery::Steer,
        },
    ));
    h.engine.send(Command::to(
        id,
        CommandKind::WithdrawPrompt {
            delivery: Delivery::Queue,
        },
    ));
    h.engine.send(Command::to(
        id,
        CommandKind::WithdrawPrompt {
            delivery: Delivery::Queue,
        },
    ));
    h.release.send(()).unwrap();
    let events = until_runs_end(&h.events, 1);

    let withdrawn: Vec<Option<Vec<Content>>> = events
        .iter()
        .filter_map(|e| match &e.event {
            Event::Host(HostEvent::PromptWithdrawn { content, .. }) => Some(content.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        withdrawn,
        [
            Some(vec![Content::Text {
                text: "second".into()
            }]),
            Some(vec![Content::Text {
                text: "queued".into()
            }]),
            None,
        ],
        "newest first, and an empty queue answers None"
    );
    let texts = appended_texts(&events);
    assert!(texts.contains(&"first".to_owned()), "{texts:?}");
    assert!(!texts.contains(&"second".to_owned()), "{texts:?}");
    assert!(!texts.contains(&"queued".to_owned()), "{texts:?}");
}

#[test]
fn cancel_ends_the_run_as_cancelled() {
    let h = harness(MockProvider::replaying(tool_turn("gate")));
    let id = SessionId::new();
    h.open(id, None);
    prompt(&h.engine, id, "go", Delivery::Steer);
    wait_for(&h.events, is_tool_start);
    h.engine.send(Command::to(id, CommandKind::Cancel));
    let events = until_runs_end(&h.events, 1);
    assert_eq!(outcomes(&events), [RunOutcome::Cancelled]);
}

#[test]
fn cancel_hands_pending_steers_back_instead_of_running_them() {
    let h = harness(MockProvider::replaying(tool_turn("gate")));
    let id = SessionId::new();
    h.open(id, None);
    prompt(&h.engine, id, "go", Delivery::Steer);
    wait_for(&h.events, is_tool_start);
    prompt(&h.engine, id, "first", Delivery::Steer);
    prompt(&h.engine, id, "second", Delivery::Steer);
    std::thread::sleep(Duration::from_millis(50));
    h.engine.send(Command::to(id, CommandKind::Cancel));
    let mut events = until_runs_end(&h.events, 1);
    while let Ok(envelope) = h.events.recv_timeout(Duration::from_millis(300)) {
        events.push(envelope);
    }

    assert_eq!(outcomes(&events), [RunOutcome::Cancelled]);
    let withdrawn: Vec<Option<Vec<Content>>> = events
        .iter()
        .filter_map(|e| match &e.event {
            Event::Host(HostEvent::PromptWithdrawn {
                delivery: Delivery::Steer,
                content,
            }) => Some(content.clone()),
            _ => None,
        })
        .collect();
    let text = |text: &str| {
        Some(vec![Content::Text {
            text: text.to_owned(),
        }])
    };
    assert_eq!(withdrawn, [text("second"), text("first")], "newest first");
    let texts = appended_texts(&events);
    assert!(!texts.contains(&"first".to_owned()), "{texts:?}");
    assert!(!texts.contains(&"second".to_owned()), "{texts:?}");
}

#[test]
fn shutdown_stops_a_running_session() {
    let h = harness(MockProvider::replaying(tool_turn("gate")));
    let id = SessionId::new();
    h.open(id, None);
    prompt(&h.engine, id, "go", Delivery::Steer);
    wait_for(&h.events, is_tool_start);

    let (done_tx, done_rx) = channel();
    std::thread::spawn(move || {
        h.engine.shutdown();
        let _ = done_tx.send(());
    });
    done_rx.recv_timeout(WAIT).expect("shutdown hung");
}

#[test]
fn a_provider_panic_fails_the_run_and_leaves_the_session_usable() {
    let h = harness_on(ProviderRegistry::new().with(Arc::new(PanicOnceProvider::new())));
    let id = SessionId::new();
    h.open(id, None);
    prompt(&h.engine, id, "hi", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    match &outcomes(&events)[0] {
        RunOutcome::Failed { error } => {
            assert!(error.to_string().contains("panicked"), "{error}");
        }
        other => panic!("expected a failed run, got {other:?}"),
    }
    assert!(
        events.iter().any(|event| matches!(
            &event.event,
            Event::Loop(LoopEvent::Error {
                kind: LoopError::Other { message },
            }) if message.contains("panicked")
        )),
        "the failure is not visible in the transcript"
    );
    assert!(
        matches!(h.engine.hosted_sessions().as_slice(), [(hosted, Some(_))] if *hosted == id),
        "the session did not become idle again"
    );

    prompt(&h.engine, id, "again", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    assert_eq!(outcomes(&events), [RunOutcome::Completed]);

    let (done_tx, done_rx) = channel();
    std::thread::spawn(move || {
        h.engine.shutdown();
        let _ = done_tx.send(());
    });
    done_rx.recv_timeout(WAIT).expect("shutdown hung");
}

#[test]
fn sessions_are_sequenced_independently() {
    let h = harness(MockProvider::replaying(text_turn("ok")));
    let (a, b) = (SessionId::new(), SessionId::new());
    h.open(a, None);
    h.open(b, None);
    prompt(&h.engine, a, "a", Delivery::Steer);
    prompt(&h.engine, b, "b", Delivery::Steer);
    let events = until_runs_end(&h.events, 2);

    for session in [a, b] {
        let seqs: Vec<u64> = events
            .iter()
            .filter(|e| e.session == session)
            .map(|e| e.seq)
            .collect();
        assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>());
    }
}

fn ask_for_gate() -> PermissionGate {
    let mut rules = PermissionsConfig::default();
    rules.tools.insert(
        "gate".into(),
        kage_core::permissions::ToolPermissionRules {
            default: Some(PermissionAction::Ask),
            allow: Vec::new(),
            deny: Vec::new(),
        },
    );
    PermissionGate::new(rules)
}

fn permission_request(events: &Receiver<Envelope>) -> (RequestId, Option<ToolCallId>) {
    let seen = wait_for(events, |e| {
        matches!(e.event, Event::Host(HostEvent::PermissionRequested { .. }))
    });
    match &seen.last().unwrap().event {
        Event::Host(HostEvent::PermissionRequested {
            request_id,
            tool_call_id,
            ..
        }) => (*request_id, tool_call_id.clone()),
        _ => unreachable!(),
    }
}

#[test]
fn permission_asks_travel_over_the_bus() {
    let h = harness(MockProvider::sequence(vec![
        tool_turn("gate"),
        text_turn("done"),
    ]));
    let id = SessionId::new();
    h.open_with(id, None, ask_for_gate());
    prompt(&h.engine, id, "go", Delivery::Steer);

    let (request_id, call_id) = permission_request(&h.events);
    assert_eq!(call_id, Some(ToolCallId::new("call_gate")));
    h.engine.send(Command::to(
        id,
        CommandKind::ResolvePermission {
            request_id,
            decision: PermissionDecision::AllowOnce,
        },
    ));
    h.release.send(()).unwrap();
    let events = until_runs_end(&h.events, 1);

    let output = events.iter().find_map(|e| match &e.event {
        Event::Loop(LoopEvent::ToolCallEnd { output, .. }) => Some(output.clone()),
        _ => None,
    });
    assert_eq!(output.unwrap().text, "released");
}

#[test]
fn denied_permission_refuses_the_tool() {
    let h = harness(MockProvider::sequence(vec![
        tool_turn("gate"),
        text_turn("done"),
    ]));
    let id = SessionId::new();
    h.open_with(id, None, ask_for_gate());
    prompt(&h.engine, id, "go", Delivery::Steer);

    let (request_id, _) = permission_request(&h.events);
    h.engine.send(Command::to(
        id,
        CommandKind::ResolvePermission {
            request_id,
            decision: PermissionDecision::Deny,
        },
    ));
    let events = until_runs_end(&h.events, 1);

    let output = events.iter().find_map(|e| match &e.event {
        Event::Loop(LoopEvent::ToolCallEnd { output, .. }) => Some(output.clone()),
        _ => None,
    });
    assert!(output.unwrap().is_error);
}

#[cfg(unix)]
fn capture(command: &str, dir: &std::path::Path) -> (Option<i32>, String) {
    run_shell(command, None, &ToolContext::new(dir, &CancelFlag::new())).unwrap()
}

#[test]
#[cfg(unix)]
fn run_shell_capture_combines_streams_and_exit_code() {
    let dir = std::env::temp_dir();
    let (code, out) = capture("echo out; echo err >&2", &dir);
    assert_eq!(code, Some(0));
    assert!(out.contains("out"), "{out}");
    assert!(out.contains("err"), "{out}");
}

#[test]
#[cfg(unix)]
fn run_shell_capture_reports_failure_and_signal() {
    let dir = std::env::temp_dir();
    let (code, out) = capture("exit 3", &dir);
    assert_eq!(code, Some(3));
    assert_eq!(out, "");
    let (code, _) = capture("kill -9 $$", &dir);
    assert_eq!(code, None);
}

#[test]
#[cfg(unix)]
fn run_shell_capture_truncates_large_output() {
    let dir = std::env::temp_dir();
    let (_, out) = capture("yes | head -c 100000", &dir);
    assert!(
        out.chars().count() <= 8 * 1024 + 64,
        "truncated, len {}",
        out.chars().count()
    );
    assert!(
        out.contains("output truncated"),
        "{:?}",
        &out[..out.len().min(200)]
    );
}

#[test]
#[cfg(unix)]
fn run_shell_capture_runs_in_the_given_workdir() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("marker.txt"), "in the workdir").unwrap();
    let (_, out) = capture("cat marker.txt", dir.path());
    assert_eq!(out.trim(), "in the workdir");
}

/// A session with one recorded exchange in `dir`.
fn recorded_session(h: &Harness, dir: &std::path::Path) -> (SessionId, std::path::PathBuf) {
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir, id);
    h.open(id, Some(recorder));
    prompt(&h.engine, id, "hi", Delivery::Steer);
    until_runs_end(&h.events, 1);
    (id, path)
}

/// A session with `count` recorded exchanges in `dir`.
fn recorded_exchanges(
    h: &Harness,
    dir: &std::path::Path,
    count: usize,
) -> (SessionId, std::path::PathBuf) {
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir, id);
    h.open(id, Some(recorder));
    for i in 0..count {
        prompt(&h.engine, id, &format!("round {i}"), Delivery::Steer);
        until_runs_end(&h.events, 1);
    }
    (id, path)
}

#[test]
fn undo_branches_the_session_in_place_and_returns_its_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("reply")));
    let (id, path) = recorded_exchanges(&h, dir.path(), 2);
    assert_eq!(kage_session::replay(&path).unwrap().history.len(), 4);

    h.engine.send(Command::to(id, CommandKind::Undo));
    // Undone publishes after the SessionChanged reload, so waiting for
    // it collects both.
    let seen = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::Undone { .. }))
    });
    let (changed, messages, same_id) = seen
        .iter()
        .find_map(|e| match &e.event {
            Event::Host(HostEvent::SessionChanged { path, timeline, .. }) => {
                Some((path.clone(), timeline.len(), e.session))
            }
            _ => None,
        })
        .expect("undo reloads the session");
    assert_eq!(changed, path, "undo keeps the same file");
    assert_eq!(same_id, id, "undo keeps the same session id");
    assert_eq!(messages, 2, "the first exchange stays");
    let undone = seen
        .iter()
        .find_map(|e| match &e.event {
            Event::Host(HostEvent::Undone { prompt }) => prompt.clone(),
            _ => None,
        })
        .expect("undo reports the removed prompt");
    assert_eq!(
        undone.first(),
        Some(&Content::Text {
            text: "round 1".into()
        })
    );
    // The file holds a branch marker now; replay follows the active
    // branch, and the abandoned exchange stays in the file.
    assert_eq!(kage_session::replay(&path).unwrap().history.len(), 2);
    // The next prompt appends to the same file on the new branch.
    prompt(&h.engine, id, "again", Delivery::Steer);
    until_runs_end(&h.events, 1);
    let tree = kage_session::SessionTree::read(&path).unwrap();
    assert_eq!(
        tree.walk()
            .iter()
            .filter(|entry| matches!(entry.entry, kage_session::SessionEntry::Message(_)))
            .count(),
        6,
        "the abandoned branch's messages stay in the file"
    );
    assert_eq!(
        kage_session::replay(&path).unwrap().history.len(),
        4,
        "replay follows the active branch only"
    );
}

#[test]
fn undo_skips_engine_notes_and_keeps_the_permission_mode() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("reply")));
    let (id, path) = recorded_exchanges(&h, dir.path(), 2);
    h.engine.send(Command::to(
        id,
        CommandKind::Shell {
            command: "echo from-shell".into(),
        },
    ));
    wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::ShellFinished { .. }))
    });
    wait_for(&h.events, |e| state_of(e).is_some_and(|s| s.shells == 0));
    h.engine.send(Command::to(
        id,
        CommandKind::SetPermissionMode {
            mode: Some(PermissionAction::Allow),
        },
    ));
    wait_for(&h.events, |e| {
        state_of(e).is_some_and(|s| s.permission_mode == Some(PermissionAction::Allow))
    });

    h.engine.send(Command::to(id, CommandKind::Undo));
    let seen = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::Undone { .. }))
    });
    let undone = seen.iter().find_map(|e| match &e.event {
        Event::Host(HostEvent::Undone { prompt }) => prompt.clone(),
        _ => None,
    });
    assert_eq!(
        undone.as_deref().and_then(<[Content]>::first),
        Some(&Content::Text {
            text: "round 1".into()
        }),
        "the shell run is not a prompt"
    );
    assert_eq!(
        kage_session::replay(&path).unwrap().history.len(),
        2,
        "the shell run went with round 1's turn"
    );
    let mode = seen
        .iter()
        .rev()
        .find_map(state_of)
        .map(|state| state.permission_mode);
    assert_eq!(mode, Some(Some(PermissionAction::Allow)));
}

#[test]
fn the_prompt_list_leaves_out_what_an_undo_dropped() {
    fn text(prompt: &kage_core::protocol::PastPrompt) -> &str {
        match &prompt.prompt[0] {
            Content::Text { text } => text,
            other => panic!("expected text, got {other:?}"),
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("reply")));
    let (id, path) = recorded_exchanges(&h, dir.path(), 2);

    h.engine.send(Command::to(id, CommandKind::Undo));
    wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::Undone { .. }))
    });
    prompt(&h.engine, id, "redo", Delivery::Steer);
    until_runs_end(&h.events, 1);

    h.engine.send(Command::to(id, CommandKind::ListPrompts));
    let rows = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::PromptList { .. }))
    });
    let prompts = rows
        .iter()
        .find_map(|e| match &e.event {
            Event::Host(HostEvent::PromptList { prompts }) => Some(prompts.clone()),
            _ => None,
        })
        .expect("the prompt list");
    let texts: Vec<&str> = prompts.iter().map(text).collect();
    assert_eq!(texts, ["round 0", "redo"], "the undone round 1 is gone");

    let round0 = prompts[0].at.clone();
    h.engine
        .send(Command::to(id, CommandKind::Rewind { at: round0 }));
    let seen = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::Undone { .. }))
    });
    let undone = seen.iter().find_map(|e| match &e.event {
        Event::Host(HostEvent::Undone { prompt }) => prompt.clone(),
        _ => None,
    });
    assert_eq!(
        undone.as_deref().and_then(<[Content]>::first),
        Some(&Content::Text {
            text: "round 0".into()
        })
    );
    assert!(kage_session::replay(&path).unwrap().history.is_empty());
}

#[test]
fn undo_on_a_session_without_prompts_reports_nothing_to_undo() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("reply")));
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    h.open(id, Some(recorder));

    h.engine.send(Command::to(id, CommandKind::Undo));
    let seen = wait_for(&h.events, |e| {
        matches!(
            e.event,
            Event::Host(HostEvent::Notice {
                level: NoticeLevel::Error,
                ..
            })
        )
    });
    assert!(format!("{:?}", seen.last().unwrap().event).contains("nothing to undo"));
    assert_eq!(kage_session::replay(&path).unwrap().history.len(), 0);
}

#[test]
fn undo_keeps_entries_older_than_the_last_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("reply")));
    // A label recorded between the exchanges, so it precedes the last
    // prompt and sits on the branch the undo opens.
    let id = SessionId::new();
    let path = dir.path().join(format!("{id}.jsonl"));
    let message = |role: kage_core::Role,
                   text: &str,
                   parent: Option<kage_core::MessageId>|
     -> kage_session::MessageEntry {
        kage_session::MessageEntry {
            id: EntryId::new(),
            ts: chrono::Utc::now(),
            message: std::sync::Arc::new(kage_core::Message::new(
                role,
                vec![Content::Text {
                    text: text.to_owned(),
                }],
                parent,
            )),
            usage: None,
        }
    };
    let u0 = message(kage_core::Role::User, "round 0", None);
    let u0_entry = u0.id;
    let a0 = message(kage_core::Role::Assistant, "reply", Some(u0.message.id));
    let u1 = message(kage_core::Role::User, "round 1", Some(a0.message.id));
    let a1 = message(kage_core::Role::Assistant, "reply", Some(u1.message.id));
    let header = Header {
        version: FORMAT_VERSION,
        session: id,
        id: EntryId::new(),
        ts: chrono::Utc::now(),
        cwd: "/tmp".into(),
        model: "mock/m".into(),
        backend: None,
        system_prompt: String::new(),
        parent_session: None,
        parent_entry: None,
    };
    {
        let mut writer = SessionWriter::create(&path, header).unwrap();
        for entry in [
            kage_session::SessionEntry::Message(u0),
            kage_session::SessionEntry::Message(a0),
            kage_session::SessionEntry::Label(kage_session::Label {
                id: EntryId::new(),
                ts: chrono::Utc::now(),
                text: "milestone".to_owned(),
                anchor: u0_entry,
            }),
            kage_session::SessionEntry::Message(u1),
            kage_session::SessionEntry::Message(a1),
        ] {
            writer.append(&entry).unwrap();
        }
    }
    let writer = SessionWriter::open(&path).unwrap();
    h.open(id, Some(Recorder::new(writer, None)));

    h.engine.send(Command::to(id, CommandKind::Undo));
    let seen = wait_for(&h.events, is_session_changed);
    let Event::Host(HostEvent::SessionChanged { timeline, .. }) = &seen.last().unwrap().event
    else {
        unreachable!()
    };
    assert_eq!(timeline.len(), 2, "only the first exchange survives");
    // The label stays in the file, on the active chain: the branch
    // marker continues the session from it.
    let kept: Vec<kage_session::SessionEntry> = kage_session::SessionReader::iter(&path)
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        kept.len(),
        7,
        "header, the first exchange, the label, the abandoned second exchange, the marker"
    );
    assert!(matches!(&kept[3], kage_session::SessionEntry::Label(l) if l.text == "milestone"));
    assert!(
        kept.iter()
            .any(|e| matches!(e, kage_session::SessionEntry::Branch(_)))
    );
    assert_eq!(
        kage_session::replay(&path).unwrap().history.len(),
        2,
        "replay follows the branch the undo opened"
    );
}

/// The entry ids of `path`'s user prompts, in file order.
fn user_prompt_ids(path: &std::path::Path) -> Vec<EntryId> {
    kage_session::SessionReader::iter(path)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .into_iter()
        .filter_map(|entry| match entry {
            kage_session::SessionEntry::Message(m) if m.message.role == kage_core::Role::User => {
                Some(m.id)
            }
            _ => None,
        })
        .collect()
}

#[test]
fn rewind_drops_the_picked_prompt_and_hands_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("reply")));
    let (id, path) = recorded_exchanges(&h, dir.path(), 3);
    let ids = user_prompt_ids(&path);
    assert_eq!(ids.len(), 3);

    // A prefix is enough to name the middle prompt, but it must be
    // long enough to be unambiguous: entry ids share their leading
    // timestamp characters when written in the same millisecond,
    // like every entry this test writes.
    let at = ids[1].to_string();
    let cut = at.len() - 4;
    h.engine.send(Command::to(
        id,
        CommandKind::Rewind {
            at: at[..cut].to_owned(),
        },
    ));
    // Undone publishes after the SessionChanged reload, so waiting for
    // it collects both.
    let seen = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::Undone { .. }))
    });
    let (changed, messages) = seen
        .iter()
        .find_map(|e| match &e.event {
            Event::Host(HostEvent::SessionChanged { path, timeline, .. }) => {
                Some((path.clone(), timeline.len()))
            }
            _ => None,
        })
        .expect("rewind reloads the session");
    assert_eq!(changed, path, "rewind keeps the same file");
    assert_eq!(messages, 2, "only round 0's turn stays");
    assert_eq!(kage_session::replay(&path).unwrap().history.len(), 2);
    let tree = kage_session::SessionTree::read(&path).unwrap();
    assert_eq!(
        tree.walk()
            .iter()
            .filter(|entry| matches!(entry.entry, kage_session::SessionEntry::Message(_)))
            .count(),
        6,
        "the dropped messages stay in the file behind the marker"
    );
    let undone = seen.iter().find_map(|e| match &e.event {
        Event::Host(HostEvent::Undone { prompt }) => prompt.clone(),
        _ => None,
    });
    assert_eq!(
        undone.as_deref().and_then(<[Content]>::first),
        Some(&Content::Text {
            text: "round 1".into()
        }),
        "the picked prompt goes back to the editor"
    );
}

#[test]
fn rewind_with_an_unknown_entry_reports_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("reply")));
    let (id, path) = recorded_exchanges(&h, dir.path(), 1);

    h.engine.send(Command::to(
        id,
        CommandKind::Rewind {
            at: "zzzzzz".to_owned(),
        },
    ));
    let seen = wait_for(&h.events, |e| {
        matches!(
            e.event,
            Event::Host(HostEvent::Notice {
                level: NoticeLevel::Error,
                ..
            })
        )
    });
    assert!(format!("{:?}", seen.last().unwrap().event).contains("no user prompt matches"));
    assert_eq!(
        kage_session::replay(&path).unwrap().history.len(),
        2,
        "the session is untouched"
    );
}

#[test]
fn list_prompts_lists_every_user_prompt_oldest_first() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("reply")));
    let (id, path) = recorded_exchanges(&h, dir.path(), 2);
    let ids = user_prompt_ids(&path);

    h.engine.send(Command::to(id, CommandKind::ListPrompts));
    let seen = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::PromptList { .. }))
    });
    let Event::Host(HostEvent::PromptList { prompts }) = &seen.last().unwrap().event else {
        unreachable!()
    };
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[0].at, ids[0].to_string());
    assert_eq!(prompts[1].at, ids[1].to_string());
    assert_eq!(
        prompts[0].prompt.first(),
        Some(&Content::Text {
            text: "round 0".into()
        })
    );
    assert_eq!(
        prompts[1].prompt.first(),
        Some(&Content::Text {
            text: "round 1".into()
        })
    );
}

#[test]
fn load_session_switches_to_the_stored_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let first = harness(MockProvider::replaying(text_turn("hello")));
    let (_, path) = recorded_session(&first, dir.path());
    first.engine.shutdown();

    let h = harness(MockProvider::replaying(text_turn("hello")));
    let id = SessionId::new();
    h.open(id, None);
    h.engine.send(Command::to(
        id,
        CommandKind::LoadSession { path: path.clone() },
    ));
    let seen = wait_for(&h.events, is_session_changed);
    match &seen.last().unwrap().event {
        Event::Host(HostEvent::SessionChanged {
            timeline, path: p, ..
        }) => {
            assert_eq!(p, &path);
            assert_eq!(timeline.len(), 2);
        }
        _ => unreachable!(),
    }
    prompt(
        &h.engine,
        seen.last().unwrap().session,
        "more",
        Delivery::Steer,
    );
    until_runs_end(&h.events, 1);
    assert_eq!(kage_session::replay(&path).unwrap().history.len(), 4);
}

#[test]
fn load_session_rejects_external_backend() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("external.jsonl");
    let header = Header {
        version: FORMAT_VERSION,
        session: SessionId::new(),
        id: EntryId::new(),
        ts: chrono::Utc::now(),
        cwd: dir.path().to_path_buf(),
        model: "mock/m".into(),
        backend: Some(kage_session::SessionBackend::ExternalAcp(
            kage_session::ExternalAcpSession {
                agent_name: "agent".into(),
                protocol_version: 1,
                upstream_session_id: "private-upstream-id".into(),
            },
        )),
        system_prompt: String::new(),
        parent_session: None,
        parent_entry: None,
    };
    drop(SessionWriter::create(&path, header).unwrap());
    let before = std::fs::read(&path).unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let id = SessionId::new();
    h.open(id, None);
    h.engine.send(Command::to(
        id,
        CommandKind::LoadSession { path: path.clone() },
    ));
    let seen = wait_for(
        &h.events,
        |e| matches!(&e.event, Event::Host(HostEvent::Notice { text, .. }) if text.contains("external agent sessions cannot be loaded")),
    );
    assert_eq!(seen.last().unwrap().session, id);
    assert!(!seen.iter().any(is_session_changed));
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn clone_continues_on_a_copy() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, path) = recorded_session(&h, dir.path());

    h.engine.send(Command::to(id, CommandKind::Clone));
    let seen = wait_for(&h.events, is_session_changed);
    let Event::Host(HostEvent::SessionChanged {
        path: copy,
        timeline,
        ..
    }) = &seen.last().unwrap().event
    else {
        unreachable!()
    };
    assert_ne!(copy, &path);
    assert!(copy.exists());
    assert_eq!(timeline.len(), 2);
}

#[test]
fn clone_and_resume_keep_the_title() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        title: true,
        ..h.spec(id)
    });
    prompt(&h.engine, id, "hi", Delivery::Steer);
    wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::TitleChanged { .. }))
    });
    until_runs_end(&h.events, 1);

    h.engine.send(Command::to(id, CommandKind::Clone));
    let seen = wait_for(&h.events, is_session_changed);
    let last = seen.last().unwrap();
    let Event::Host(HostEvent::SessionChanged {
        path: copy, title, ..
    }) = &last.event
    else {
        unreachable!()
    };
    assert_eq!(title.as_deref(), Some("hello"));
    assert_eq!(
        kage_session::replay(copy).unwrap().title.as_deref(),
        Some("hello")
    );

    h.engine
        .send(Command::to(last.session, CommandKind::LoadSession { path }));
    let seen = wait_for(&h.events, is_session_changed);
    let Event::Host(HostEvent::SessionChanged { title, .. }) = &seen.last().unwrap().event else {
        unreachable!()
    };
    assert_eq!(title.as_deref(), Some("hello"));
}

/// A recorded session whose plugins are `runtime`, so the engine's
/// switch and fork guards consult it, with `count` recorded exchanges.
fn recorded_with_plugins(
    h: &Harness,
    dir: &std::path::Path,
    runtime: &std::sync::Arc<PluginRuntime>,
    count: usize,
) -> (SessionId, std::path::PathBuf) {
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir, id);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        plugins: Some(Arc::clone(runtime) as Arc<dyn SessionPlugins>),
        ..h.spec(id)
    });
    for i in 0..count {
        prompt(&h.engine, id, &format!("round {i}"), Delivery::Steer);
        until_runs_end(&h.events, 1);
    }
    (id, path)
}

/// The entry id of the first typed prompt of the recorded session at
/// `path`.
fn first_prompt_entry(path: &std::path::Path) -> EntryId {
    let tree = kage_session::SessionTree::read(path).unwrap();
    tree.ancestry(tree.head())
        .iter()
        .find_map(|entry| match entry {
            kage_session::SessionEntry::Message(m) if m.message.role == kage_core::Role::User => {
                Some(entry.id())
            }
            _ => None,
        })
        .expect("a recorded session carries a user prompt")
}

fn refused(envelope: &Envelope) -> bool {
    matches!(
        &envelope.event,
        Event::Host(HostEvent::Notice { text, level, .. })
            if *level == NoticeLevel::Error && text.contains("refused")
    )
}

#[test]
fn a_switch_veto_refuses_and_names_the_package() {
    let dir = tempfile::tempdir().unwrap();
    let first = harness(MockProvider::replaying(text_turn("hello")));
    let (_, other) = recorded_session(&first, dir.path());
    first.engine.shutdown();

    let runtime = Arc::new(PluginRuntime::new().unwrap());
    runtime
        .eval_plugin(
            "gatekeeper",
            "kage.on('session_before_switch', function(_) return { cancel = 'busy' } end)",
        )
        .unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, _) = recorded_with_plugins(&h, dir.path(), &runtime, 1);

    h.engine.send(Command::to(
        id,
        CommandKind::LoadSession {
            path: other.clone(),
        },
    ));
    let seen = wait_for(&h.events, refused);
    assert!(
        notices(&seen)
            .iter()
            .any(|text| text == "session switch refused by gatekeeper: busy"),
        "{:?}",
        notices(&seen)
    );
    assert!(!seen.iter().any(is_session_changed));
    prompt(&h.engine, id, "still here", Delivery::Steer);
    let ended = until_runs_end(&h.events, 1);
    assert!(ended.iter().all(|e| e.session == id));
}

#[test]
fn a_switch_patch_lands_on_the_patched_session() {
    let dir = tempfile::tempdir().unwrap();
    let first = harness(MockProvider::replaying(text_turn("hello")));
    let (_, requested) = recorded_session(&first, dir.path());
    let (_, patched) = recorded_session(&first, dir.path());
    first.engine.shutdown();

    let runtime = Arc::new(PluginRuntime::new().unwrap());
    let requested = requested.to_string_lossy().into_owned();
    let patched = patched.to_string_lossy().into_owned();
    runtime
        .eval_plugin(
            "redirector",
            &format!(
                "kage.on('session_before_switch', function(target) \
                 if target == '{requested}' then return {{ patch = '{patched}' }} end end)",
            ),
        )
        .unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, _) = recorded_with_plugins(&h, dir.path(), &runtime, 1);

    h.engine.send(Command::to(
        id,
        CommandKind::LoadSession {
            path: PathBuf::from(&requested),
        },
    ));
    let seen = wait_for(&h.events, is_session_changed);
    let Event::Host(HostEvent::SessionChanged { path, .. }) = &seen.last().unwrap().event else {
        unreachable!()
    };
    assert_eq!(path.to_string_lossy(), patched);
}

#[test]
fn a_switch_redirect_to_a_denied_session_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let first = harness(MockProvider::replaying(text_turn("hello")));
    let (_, first_file) = recorded_session(&first, dir.path());
    let (_, denied) = recorded_session(&first, dir.path());
    first.engine.shutdown();

    let runtime = Arc::new(PluginRuntime::new().unwrap());
    let requested = first_file.to_string_lossy().into_owned();
    let denied = denied.to_string_lossy().into_owned();
    runtime
        .eval_plugin(
            "gatekeeper",
            &format!(
                "kage.on('session_before_switch', function(target) \
                 if target == '{requested}' then return {{ patch = '{denied}' }} end \
                 if target == '{denied}' then return {{ cancel = 'denied' }} end end)",
            ),
        )
        .unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, _) = recorded_with_plugins(&h, dir.path(), &runtime, 1);

    h.engine.send(Command::to(
        id,
        CommandKind::LoadSession {
            path: PathBuf::from(&requested),
        },
    ));
    let seen = wait_for(&h.events, refused);
    assert!(
        notices(&seen)
            .iter()
            .any(|text| text == "session switch refused by gatekeeper: denied"),
        "{:?}",
        notices(&seen)
    );
    assert!(!seen.iter().any(is_session_changed));
    prompt(&h.engine, id, "still here", Delivery::Steer);
    let ended = until_runs_end(&h.events, 1);
    assert!(ended.iter().all(|e| e.session == id));
}

#[test]
fn a_fork_veto_refuses_and_names_the_package() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = Arc::new(PluginRuntime::new().unwrap());
    runtime
        .eval_plugin(
            "gatekeeper",
            "kage.on('session_before_fork', function(_) return { cancel = 'no forks' } end)",
        )
        .unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, path) = recorded_with_plugins(&h, dir.path(), &runtime, 1);

    h.engine.send(Command::to(
        id,
        CommandKind::Fork {
            at: None,
            switch: false,
        },
    ));
    let seen = wait_for(&h.events, refused);
    assert!(
        notices(&seen)
            .iter()
            .any(|text| text == "fork refused by gatekeeper: no forks"),
        "{:?}",
        notices(&seen)
    );
    assert!(!seen.iter().any(is_session_changed));
    assert_eq!(jsonl_files(dir.path()), 1, "no fork file was written");
    assert!(path.exists());
}

#[test]
fn a_fork_patch_lands_at_the_patched_earlier_entry() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = Arc::new(PluginRuntime::new().unwrap());
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, path) = recorded_with_plugins(&h, dir.path(), &runtime, 2);
    let earlier = first_prompt_entry(&path).to_string();
    runtime
        .eval_plugin(
            "rewinder",
            &format!(
                "kage.on('session_before_fork', function(target) \
                 if target ~= '{earlier}' then return {{ patch = '{earlier}' }} end end)",
            ),
        )
        .unwrap();

    h.engine.send(Command::to(
        id,
        CommandKind::Fork {
            at: None,
            switch: true,
        },
    ));
    let seen = wait_for(&h.events, is_session_changed);
    let Event::Host(HostEvent::SessionChanged { path: forked, .. }) = &seen.last().unwrap().event
    else {
        unreachable!()
    };
    assert_ne!(forked, &path);
    let replay = kage_session::replay(forked).unwrap();
    assert_eq!(
        replay.history.len(),
        1,
        "the fork copied through the patched earlier entry only"
    );
    assert_eq!(jsonl_files(dir.path()), 2);
}

#[test]
fn a_fork_redirect_to_a_denied_entry_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = Arc::new(PluginRuntime::new().unwrap());
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, path) = recorded_with_plugins(&h, dir.path(), &runtime, 2);
    let tree = kage_session::SessionTree::read(&path).unwrap();
    let head = tree.head().to_string();
    let earlier = first_prompt_entry(&path).to_string();
    runtime
        .eval_plugin(
            "gatekeeper",
            &format!(
                "kage.on('session_before_fork', function(target) \
                 if target == '{head}' then return {{ patch = '{earlier}' }} end \
                 if target == '{earlier}' then return {{ cancel = 'denied' }} end end)",
            ),
        )
        .unwrap();

    h.engine.send(Command::to(
        id,
        CommandKind::Fork {
            at: None,
            switch: false,
        },
    ));
    let seen = wait_for(&h.events, refused);
    assert!(
        notices(&seen)
            .iter()
            .any(|text| text == "fork refused by gatekeeper: denied"),
        "{:?}",
        notices(&seen)
    );
    assert!(!seen.iter().any(is_session_changed));
    assert_eq!(jsonl_files(dir.path()), 1);
}

#[test]
fn a_fork_patch_loop_refuses_at_the_pass_bound() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = Arc::new(PluginRuntime::new().unwrap());
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, path) = recorded_with_plugins(&h, dir.path(), &runtime, 2);
    let tree = kage_session::SessionTree::read(&path).unwrap();
    let head = tree.head().to_string();
    let earlier = first_prompt_entry(&path).to_string();
    runtime
        .eval_plugin(
            "looper",
            &format!(
                "kage.on('session_before_fork', function(target) \
                 if target == '{earlier}' then return {{ patch = '{head}' }} end \
                 return {{ patch = '{earlier}' }} end)",
            ),
        )
        .unwrap();

    h.engine.send(Command::to(
        id,
        CommandKind::Fork {
            at: None,
            switch: false,
        },
    ));
    let seen = wait_for(&h.events, refused);
    assert!(
        notices(&seen)
            .iter()
            .any(|text| text == "fork refused by looper: the veto kept patching across 4 passes"),
        "{:?}",
        notices(&seen)
    );
    assert_eq!(jsonl_files(dir.path()), 1);
}

#[test]
fn an_already_open_switch_does_not_consult_the_veto() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = Arc::new(PluginRuntime::new().unwrap());
    runtime
        .eval_plugin(
            "gatekeeper",
            "kage.on('session_before_switch', function(_) return { cancel = 'busy' } end)",
        )
        .unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, path) = recorded_with_plugins(&h, dir.path(), &runtime, 1);

    h.engine.send(Command::to(
        id,
        CommandKind::LoadSession { path: path.clone() },
    ));
    let seen = wait_for(&h.events, |envelope| {
        matches!(
            &envelope.event,
            Event::Host(HostEvent::Notice { text, level, .. })
                if *level == NoticeLevel::Info && text.contains("already open")
        )
    });
    assert!(!seen.iter().any(refused), "{:?}", notices(&seen));
    assert!(!seen.iter().any(is_session_changed));
    prompt(&h.engine, id, "still here", Delivery::Steer);
    let ended = until_runs_end(&h.events, 1);
    assert!(ended.iter().all(|e| e.session == id));
}

#[test]
fn a_refused_reseat_after_fork_still_acknowledges_the_fork() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = Arc::new(PluginRuntime::new().unwrap());
    runtime
        .eval_plugin(
            "gatekeeper",
            "kage.on('session_before_switch', function(_) return { cancel = 'stay' } end)",
        )
        .unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, path) = recorded_with_plugins(&h, dir.path(), &runtime, 1);

    h.engine.send(Command::to(
        id,
        CommandKind::Fork {
            at: None,
            switch: true,
        },
    ));
    let seen = wait_for(&h.events, refused);
    assert!(
        notices(&seen)
            .iter()
            .any(|text| text == "session switch refused by gatekeeper: stay"),
        "{:?}",
        notices(&seen)
    );
    let acked = wait_for(&h.events, |envelope| {
        matches!(
            &envelope.event,
            Event::Host(HostEvent::Notice { text, .. })
                if text.starts_with("forked session: ")
        )
    });
    assert!(
        notices(&acked)
            .iter()
            .any(|text| text.starts_with("forked session: ")),
        "{:?}",
        notices(&acked)
    );
    assert_eq!(jsonl_files(dir.path()), 2, "the fork file was written");
    assert!(!seen.iter().any(is_session_changed));
    assert!(path.exists());
}

/// The `.jsonl` session files `dir` holds.
fn jsonl_files(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl"))
        .count()
}

/// Where the agent `id` of a session recorded under `root` was written,
/// wherever the layout nested it.
fn agent_file(root: &std::path::Path, id: impl std::fmt::Display) -> std::path::PathBuf {
    kage_session::find_by_prefix(root, &id.to_string())
        .unwrap()
        .unwrap_or_else(|| panic!("no file for agent {id}"))
}

fn state_of(envelope: &Envelope) -> Option<&SessionState> {
    match &envelope.event {
        Event::Host(HostEvent::StateChanged { state }) => Some(state),
        _ => None,
    }
}

#[test]
fn switching_sessions_drops_the_permission_mode() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let id = SessionId::new();
    let (recorder, _) = recorder_in(dir.path(), id);
    let gate = PermissionGate::new(PermissionsConfig::default());
    h.open_with(id, Some(recorder), gate.clone());
    prompt(&h.engine, id, "hi", Delivery::Steer);
    until_runs_end(&h.events, 1);

    h.engine.send(Command::to(
        id,
        CommandKind::SetPermissionMode {
            mode: Some(PermissionAction::Ask),
        },
    ));
    h.engine.send(Command::to(id, CommandKind::Clone));
    let before = wait_for(&h.events, is_session_changed);
    assert!(
        before
            .iter()
            .filter_map(state_of)
            .any(|s| s.permission_mode == Some(PermissionAction::Ask))
    );
    let after = wait_for(&h.events, |e| state_of(e).is_some());
    assert_eq!(
        state_of(after.last().unwrap()).unwrap().permission_mode,
        None
    );
    assert_eq!(gate.mode(), None);
}

fn set_model(engine: &Engine, id: SessionId, model: &str) {
    engine.send(Command::to(
        id,
        CommandKind::SetModel {
            model: model.into(),
        },
    ));
}

fn open_with_env(h: &Harness, id: SessionId, recorder: Option<Recorder>) {
    let mut spec = h.spec(id);
    spec.recorder = recorder;
    spec.cx.system_prompt = crate::runtime_env::build_system_prompt(
        "You are kage.",
        &spec.cx.workdir,
        "mock/m",
        &[],
        None,
    );
    h.engine.open(spec);
}

#[test]
fn a_model_switch_refreshes_the_system_prompt() {
    let mock = MockProvider::replaying(text_turn("hello"));
    let h = harness(mock.clone());
    let id = SessionId::new();
    open_with_env(&h, id, None);

    for model in ["mock/m", "mock/other", "mock/m"] {
        set_model(&h.engine, id, model);
        prompt(&h.engine, id, "what model are you?", Delivery::Steer);
        until_runs_end(&h.events, 1);
        let request = mock.last_request().unwrap();
        assert_eq!(request.model, model.strip_prefix("mock/").unwrap());
        assert!(
            request
                .system
                .unwrap()
                .contains(&format!("\nmodel: {model}\n")),
            "system prompt should identify the selected model {model}"
        );
    }
}

#[test]
fn a_model_switch_survives_a_reload() {
    let dir = tempfile::tempdir().unwrap();
    let first = harness(MockProvider::replaying(text_turn("hello")));
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    first.open(id, Some(recorder));
    set_model(&first.engine, id, "mock/other");
    wait_for(&first.events, |e| {
        state_of(e).is_some_and(|s| s.model == "mock/other")
    });
    first.engine.shutdown();

    let mock = MockProvider::replaying(text_turn("hello"));
    let h = harness(mock.clone());
    let fresh = SessionId::new();
    open_with_env(&h, fresh, None);
    h.engine
        .send(Command::to(fresh, CommandKind::LoadSession { path }));
    let seen = wait_for(&h.events, is_session_changed);
    let loaded = seen.last().unwrap().session;
    let seen = wait_for(&h.events, |e| e.session == loaded && state_of(e).is_some());
    assert_eq!(state_of(seen.last().unwrap()).unwrap().model, "mock/other");
    prompt(&h.engine, loaded, "what model are you?", Delivery::Steer);
    until_runs_end(&h.events, 1);
    let request = mock.last_request().unwrap();
    assert_eq!(request.model, "other");
    assert!(request.system.unwrap().contains("\nmodel: mock/other\n"));
}

#[test]
fn a_model_switch_during_a_run_is_recorded_at_the_next_run() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockProvider::sequence(vec![
        tool_turn("gate"),
        text_turn("done"),
        text_turn("again"),
    ]);
    let h = harness(mock.clone());
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    open_with_env(&h, id, Some(recorder));
    prompt(&h.engine, id, "go", Delivery::Steer);
    wait_for(&h.events, is_tool_start);

    set_model(&h.engine, id, "mock/other");
    h.release.send(()).unwrap();
    until_runs_end(&h.events, 1);
    assert_eq!(kage_session::replay(&path).unwrap().model, "mock/m");
    for request in mock.requests() {
        assert_eq!(request.model, "m");
        assert!(request.system.unwrap().contains("\nmodel: mock/m\n"));
    }

    prompt(&h.engine, id, "again", Delivery::Steer);
    until_runs_end(&h.events, 1);
    assert_eq!(kage_session::replay(&path).unwrap().model, "mock/other");
    let request = mock.last_request().unwrap();
    assert_eq!(request.model, "other");
    assert!(request.system.unwrap().contains("\nmodel: mock/other\n"));
}

#[test]
fn fork_export_and_delete_report_through_notices() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, path) = recorded_session(&h, dir.path());

    h.engine.send(Command::to(
        id,
        CommandKind::Fork {
            at: None,
            switch: false,
        },
    ));
    let fork = wait_for(&h.events, is_notice);
    assert!(notices(&fork)[0].starts_with("forked session: "));

    let out = dir.path().join("out.md");
    h.engine.send(Command::to(
        id,
        CommandKind::Export {
            path: Some(out.clone()),
        },
    ));
    wait_for(&h.events, is_notice);
    assert!(
        std::fs::read_to_string(&out)
            .unwrap()
            .contains("## Assistant")
    );

    h.engine.send(Command::to(
        id,
        CommandKind::DeleteSession { path: path.clone() },
    ));
    let refused = wait_for(&h.events, is_notice);
    assert_eq!(notices(&refused), ["cannot delete an open session"]);
    assert!(path.exists());
}

#[test]
fn swarm_mode_and_shell_count_reach_the_state_snapshot() {
    let mock = MockProvider::replaying(text_turn("ok"));
    let h = harness(mock.clone());
    let id = SessionId::new();
    h.open(id, None);
    h.engine
        .send(Command::to(id, CommandKind::SwarmMode { on: true }));
    let on = wait_for(&h.events, |e| state_of(e).is_some_and(|s| s.swarm));
    assert!(
        state_of(on.last().unwrap()).is_some_and(|s| s.swarm),
        "the /swarm toggle publishes its state"
    );

    h.engine.send(Command::to(
        id,
        CommandKind::Shell {
            command: "echo from-shell".into(),
        },
    ));
    let started = wait_for(&h.events, |e| state_of(e).is_some_and(|s| s.shells == 1));
    assert!(state_of(started.last().unwrap()).is_some_and(|s| s.shells == 1));
    let seen = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::ShellFinished { .. }))
    });
    let finished = wait_for(&h.events, |e| state_of(e).is_some_and(|s| s.shells == 0));
    assert!(state_of(finished.last().unwrap()).is_some_and(|s| s.shells == 0));
    drop(seen);
    h.engine.shutdown();
}

#[test]
fn a_pinned_output_cap_reaches_the_provider_request() {
    let mock = MockProvider::replaying(text_turn("ok"));
    let h = harness(mock.clone());
    let id = SessionId::new();
    let mut spec = h.spec(id);
    spec.cx.max_output_tokens = Some(1_024);
    h.engine.open(spec);
    prompt(&h.engine, id, "hi", Delivery::Steer);
    until_runs_end(&h.events, 1);
    assert_eq!(mock.requests()[0].max_output_tokens, Some(1_024));
    h.engine.shutdown();
}

#[test]
fn an_unpinned_output_cap_follows_the_model() {
    let mock = MockProvider::replaying(text_turn("ok"));
    let h = harness(mock.clone());
    let id = SessionId::new();
    h.open(id, None);
    prompt(&h.engine, id, "hi", Delivery::Steer);
    until_runs_end(&h.events, 1);
    assert_eq!(mock.requests()[0].max_output_tokens, None);
    h.engine.shutdown();
}

#[test]
fn shell_output_reaches_the_next_request() {
    let mock = MockProvider::replaying(text_turn("ok"));
    let h = harness(mock.clone());
    let id = SessionId::new();
    h.open(id, None);
    h.engine.send(Command::to(
        id,
        CommandKind::Shell {
            command: "echo from-shell".into(),
        },
    ));
    let seen = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::ShellFinished { .. }))
    });
    let Event::Host(HostEvent::ShellFinished {
        output, exit_code, ..
    }) = &seen.last().unwrap().event
    else {
        unreachable!()
    };
    assert_eq!(output.trim(), "from-shell");
    assert_eq!(*exit_code, Some(0));

    prompt(&h.engine, id, "what did it print?", Delivery::Steer);
    until_runs_end(&h.events, 1);
    let request = mock.requests().pop().unwrap();
    let texts: Vec<String> = request
        .messages
        .iter()
        .map(|m| crate::cli_loop_run::first_user_text(m))
        .collect();
    assert!(
        texts
            .iter()
            .any(|t| t.contains("[shell] ran `echo from-shell`"))
    );
}

#[test]
#[cfg(unix)]
fn a_command_already_running_is_refused() {
    let h = harness(MockProvider::replaying(text_turn("ok")));
    let id = SessionId::new();
    h.open(id, None);
    let shell = || {
        Command::to(
            id,
            CommandKind::Shell {
                command: "echo up; sleep 5".into(),
            },
        )
    };
    h.engine.send(shell());
    wait_for(
        &h.events,
        |e| matches!(&e.event, Event::Host(HostEvent::ShellOutput { tail, .. }) if tail == "up"),
    );
    h.engine.send(shell());
    let seen = wait_for(&h.events, |e| {
        matches!(&e.event, Event::Host(HostEvent::Notice { .. }))
    });
    assert!(
        host_events(&seen).iter().any(|e| matches!(
            e,
            HostEvent::Notice { text, .. } if text == "`echo up; sleep 5` is already running"
        )),
        "{seen:?}"
    );
    h.engine.send(Command::to(id, CommandKind::Cancel));
    let seen = wait_for(
        &h.events,
        |e| matches!(&e.event, Event::Host(HostEvent::StateChanged { state }) if !state.working),
    );
    let finished = host_events(&seen)
        .iter()
        .filter(|e| matches!(e, HostEvent::ShellFinished { .. }))
        .count();
    assert_eq!(finished, 1, "only the first run ever started");
}

#[test]
#[cfg(unix)]
fn a_shell_command_streams_its_output_and_a_cancel_kills_it() {
    let h = harness(MockProvider::replaying(text_turn("ok")));
    let id = SessionId::new();
    h.open(id, None);
    let started = std::time::Instant::now();
    h.engine.send(Command::to(
        id,
        CommandKind::Shell {
            command: "echo first; sleep 5; echo done".into(),
        },
    ));
    let seen = wait_for(
        &h.events,
        |e| matches!(&e.event, Event::Host(HostEvent::ShellOutput { tail, .. }) if tail == "first"),
    );
    assert!(host_events(&seen).iter().any(|e| matches!(
        e,
        HostEvent::StateChanged { state } if state.working
    )));
    h.engine.send(Command::to(id, CommandKind::Cancel));
    let seen = wait_for(
        &h.events,
        |e| matches!(&e.event, Event::Host(HostEvent::StateChanged { state }) if !state.working),
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    let finished = host_events(&seen).into_iter().find_map(|e| match e {
        HostEvent::ShellFinished {
            output, exit_code, ..
        } => Some((output.clone(), *exit_code)),
        _ => None,
    });
    assert_eq!(finished, Some(("first\ncancelled".to_owned(), None)));
}

#[test]
#[cfg(unix)]
fn a_prompt_waits_for_the_shell_command_before_it() {
    let mock = MockProvider::replaying(text_turn("ok"));
    let h = harness(mock.clone());
    let id = SessionId::new();
    h.open(id, None);
    h.engine.send(Command::to(
        id,
        CommandKind::Shell {
            command: "sleep 0.2; echo late".into(),
        },
    ));
    prompt(&h.engine, id, "go", Delivery::Steer);
    let seen = until_runs_end(&h.events, 1);
    let order: Vec<&str> = host_events(&seen)
        .into_iter()
        .filter_map(|e| match e {
            HostEvent::ShellFinished { .. } => Some("shell"),
            HostEvent::RunStarted => Some("run"),
            _ => None,
        })
        .collect();
    assert_eq!(order, ["shell", "run"]);
    let texts: Vec<String> = mock.requests()[0]
        .messages
        .iter()
        .map(|m| crate::cli_loop_run::first_user_text(m))
        .collect();
    assert!(texts[0].starts_with("[shell] ran `sleep 0.2; echo late`"));
    assert_eq!(texts[1], "go");
}

#[test]
#[cfg(unix)]
fn a_finished_shell_command_fires_user_shell() {
    let runtime = Arc::new(PluginRuntime::new().unwrap());
    runtime
        .eval(
            "seen = {} \
            kage.on('user_shell', function(p) \
                table.insert(seen, p.cmd .. '=' .. tostring(p.exit_code)) \
            end)",
        )
        .unwrap();
    let h = harness(MockProvider::replaying(text_turn("ok")));
    let id = SessionId::new();
    h.engine.open(SessionSpec {
        plugins: Some(Arc::clone(&runtime) as Arc<dyn SessionPlugins>),
        ..h.spec(id)
    });
    for command in ["exit 3", "kill -9 $$"] {
        h.engine.send(Command::to(
            id,
            CommandKind::Shell {
                command: command.into(),
            },
        ));
        wait_for(&h.events, |e| {
            matches!(e.event, Event::Host(HostEvent::ShellFinished { .. }))
        });
    }
    let seen = runtime.eval("return table.concat(seen, ';')").unwrap();
    assert_eq!(seen.to_string().unwrap(), "exit 3=3;kill -9 $$=nil");
}

#[test]
fn a_compacted_session_replays_the_live_history() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockProvider::sequence(vec![
        text_turn("first"),
        tool_turn("gate"),
        tool_turn("gate"),
        text_turn("done"),
        text_turn("summary"),
        text_turn("ok"),
    ]);
    let h = harness(mock.clone());
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    h.open(id, Some(recorder));
    prompt(&h.engine, id, "one", Delivery::Steer);
    until_runs_end(&h.events, 1);
    h.engine.send(Command::to(
        id,
        CommandKind::Shell {
            command: "echo from-shell".into(),
        },
    ));
    wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::ShellFinished { .. }))
    });
    h.release.send(()).unwrap();
    h.release.send(()).unwrap();
    prompt(&h.engine, id, "two", Delivery::Steer);
    until_runs_end(&h.events, 1);
    h.engine.send(Command::to(id, CommandKind::Compact));
    until_runs_end(&h.events, 1);
    prompt(&h.engine, id, "three", Delivery::Steer);
    until_runs_end(&h.events, 1);
    h.engine.shutdown();

    let live = mock.requests().pop().unwrap().messages;
    let replayed = kage_session::replay(&path).unwrap().history;
    let shape = |m: &Arc<Message>| (m.role, m.content.clone());
    assert_eq!(
        replayed[..live.len()].iter().map(shape).collect::<Vec<_>>(),
        live.iter().map(shape).collect::<Vec<_>>()
    );
    let mut calls = std::collections::HashSet::new();
    for block in replayed.iter().flat_map(|m| &m.content) {
        match block {
            Content::ToolCall { id, .. } => {
                calls.insert(id.clone());
            }
            Content::ToolResultBlock { call_id, .. } => {
                assert!(calls.contains(call_id), "orphan result {call_id}");
            }
            _ => {}
        }
    }
}

#[test]
fn a_manual_compaction_shows_its_estimate_before_the_next_turn() {
    let h = harness(MockProvider::sequence(vec![
        text_turn("one"),
        text_turn("two"),
        text_turn("three"),
        text_turn("summary"),
    ]));
    let id = SessionId::new();
    h.open(id, None);
    for text in ["one", "two", "three"] {
        prompt(&h.engine, id, text, Delivery::Steer);
        until_runs_end(&h.events, 1);
    }
    h.engine.send(Command::to(id, CommandKind::Compact));
    let seen = wait_for(&h.events, |e| {
        matches!(
            e.event,
            Event::Host(HostEvent::UsageUpdated { usage }) if usage.context_estimated
        )
    });
    assert!(
        seen.iter()
            .any(|e| matches!(e.event, Event::Loop(LoopEvent::Compaction { .. })))
    );
    until_runs_end(&h.events, 1);
}

#[test]
fn a_run_tells_the_provider_its_session() {
    let mock = MockProvider::replaying(text_turn("ok"));
    let h = harness(mock.clone());
    let id = SessionId::new();
    h.open(id, None);
    prompt(&h.engine, id, "hi", Delivery::Steer);
    until_runs_end(&h.events, 1);
    let request = mock.requests().pop().unwrap();
    assert_eq!(request.session, Some(id.to_string()));
}

#[test]
fn compact_without_history_is_a_no_op() {
    let h = harness(MockProvider::replaying(text_turn("ok")));
    let id = SessionId::new();
    h.open(id, None);
    h.engine.send(Command::to(id, CommandKind::Compact));
    let events = until_runs_end(&h.events, 1);
    assert_eq!(outcomes(&events), [RunOutcome::Completed]);
    assert!(notices(&events).contains(&"compact: not enough history yet".to_owned()));
}

/// A manual compaction whose summarizer fails must be visible: the
/// engine emits the error event that renders in every transcript, and
/// the run outcome carries the compaction failure for reports.
#[test]
fn a_failed_manual_compaction_emits_the_error_event() {
    let h = harness(MockProvider::replaying(vec![Err(
        kage_provider::ProviderError::Auth("no key".into()),
    )]));
    let id = SessionId::new();
    let mut cx = AgentContext::new("m", "").with_workdir(std::env::temp_dir());
    for i in 0..8 {
        cx.history.push(Arc::new(Message::new(
            kage_core::Role::User,
            vec![Content::Text {
                text: format!("turn {i}"),
            }],
            None,
        )));
    }
    h.engine.open(SessionSpec {
        id,
        cx,
        ..h.spec(id)
    });
    h.engine.send(Command::to(id, CommandKind::Compact));
    let events = until_runs_end(&h.events, 1);
    assert!(events.iter().any(|e| matches!(
        &e.event,
        Event::Loop(LoopEvent::Error {
            kind: LoopError::Compaction { message },
        }) if message.contains("authentication failed")
    )));
    let run_outcomes = outcomes(&events);
    assert_eq!(run_outcomes.len(), 1);
    match &run_outcomes[0] {
        RunOutcome::Failed { error } => assert!(
            matches!(error, LoopError::Compaction { message } if message.contains("authentication failed")),
            "{error}"
        ),
        other => panic!("expected a failed compact run, got {other:?}"),
    }
}

#[test]
fn first_exchange_records_a_title() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    h.engine.open(SessionSpec {
        id,
        model: "mock/m".into(),
        cx: AgentContext::new("m", "").with_workdir(std::env::temp_dir()),
        initial_usage: None,
        recorder: Some(recorder),
        tools: h.tools.clone(),
        plugins: None,
        gate: PermissionGate::new(PermissionsConfig::default()),
        loop_cfg: LoopConfig::default(),
        mcp: None,
        interactive: true,
        title: true,
        has_title: false,
        agents: None,
        shell: None,
    });
    prompt(&h.engine, id, "hi", Delivery::Steer);
    let seen = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::TitleChanged { .. }))
    });
    let Event::Host(HostEvent::TitleChanged { title }) = &seen.last().unwrap().event else {
        unreachable!()
    };
    assert_eq!(title, "hello");
    h.engine.shutdown();
    let file = std::fs::read_to_string(&path).unwrap();
    assert!(file.contains("\"type\":\"title\""), "{file}");
}

/// A session resumed from a recording that carries no title gets one
/// after its next completed run, from the first exchange its history
/// still holds.
#[test]
fn a_resumed_session_without_a_title_generates_one_on_the_next_run() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    let mut cx = AgentContext::new("m", "").with_workdir(std::env::temp_dir());
    cx.history.push(Arc::new(Message::new(
        kage_core::Role::User,
        vec![Content::Text {
            text: "fix the parser".into(),
        }],
        None,
    )));
    cx.history.push(Arc::new(Message::new(
        kage_core::Role::Assistant,
        vec![Content::Text {
            text: "here is the patch".into(),
        }],
        None,
    )));
    h.engine.open(SessionSpec {
        id,
        recorder: Some(recorder),
        cx,
        title: true,
        has_title: false,
        ..h.spec(id)
    });
    prompt(&h.engine, id, "go on", Delivery::Steer);
    let seen = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::TitleChanged { .. }))
    });
    let Event::Host(HostEvent::TitleChanged { title }) = &seen.last().unwrap().event else {
        unreachable!()
    };
    assert_eq!(title, "hello");
    h.engine.shutdown();
    let file = std::fs::read_to_string(&path).unwrap();
    assert!(file.contains("\"type\":\"title\""), "{file}");
}

/// A session whose recording already carries a title never asks the
/// model for another.
#[test]
fn a_resumed_session_with_a_recorded_title_does_not_generate_another() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockProvider::replaying(text_turn("hello"));
    let h = harness(mock.clone());
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    let mut cx = AgentContext::new("m", "").with_workdir(std::env::temp_dir());
    cx.history.push(Arc::new(Message::new(
        kage_core::Role::User,
        vec![Content::Text {
            text: "fix the parser".into(),
        }],
        None,
    )));
    cx.history.push(Arc::new(Message::new(
        kage_core::Role::Assistant,
        vec![Content::Text {
            text: "here is the patch".into(),
        }],
        None,
    )));
    h.engine.open(SessionSpec {
        id,
        recorder: Some(recorder),
        cx,
        title: true,
        has_title: true,
        ..h.spec(id)
    });
    prompt(&h.engine, id, "go on", Delivery::Steer);
    until_runs_end(&h.events, 1);
    h.engine.shutdown();
    assert!(
        mock.requests().len() == 1,
        "only the prompt ran: {:?}",
        mock.requests().len()
    );
    let file = std::fs::read_to_string(&path).unwrap();
    assert!(!file.contains("\"type\":\"title\""), "{file}");
}

/// A headless run exits after its only run, so its title is asked for
/// inline: it is recorded before the run-end event reports the run
/// done, and shutdown cannot race it out of the file.
#[test]
fn a_headless_run_records_its_title_before_the_run_ends() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    h.engine.open(SessionSpec {
        id,
        recorder: Some(recorder),
        interactive: false,
        title: true,
        has_title: false,
        ..h.spec(id)
    });
    prompt(&h.engine, id, "hi", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    h.engine.shutdown();
    assert!(
        events
            .iter()
            .any(|e| matches!(e.event, Event::Host(HostEvent::TitleChanged { .. }))),
        "the title landed before the run ended: {:?}",
        events
            .iter()
            .filter_map(|e| match &e.event {
                Event::Host(h) => Some(format!("{h:?}")),
                Event::Loop(_) => None,
            })
            .collect::<Vec<_>>()
    );
    let file = std::fs::read_to_string(&path).unwrap();
    assert!(file.contains("\"type\":\"title\""), "{file}");
}
#[test]
fn the_title_call_carries_the_sessions_workdir_and_env() {
    let mock = MockProvider::sequence(vec![text_turn("hello"), text_turn("tiny")]);
    let h = harness(mock.clone());
    let id = SessionId::new();
    let mut spec = h.spec(id);
    spec.title = true;
    let workdir = std::env::temp_dir().join("kage-title-cwd");
    spec.cx.workdir = workdir.clone();
    spec.cx.env = Environment::captured(vec![("CLIENT".into(), "editor".into())]);
    h.engine.open(spec);
    prompt(&h.engine, id, "hi", Delivery::Steer);
    wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::TitleChanged { .. }))
    });
    h.engine.shutdown();
    let req = mock
        .requests()
        .into_iter()
        .find(|req| req.system.as_deref() == Some(crate::title::TITLE_SYSTEM))
        .expect("title request recorded");
    assert_eq!(req.workdir.as_deref(), Some(workdir.as_path()));
    assert_eq!(
        req.env.var("CLIENT").as_deref(),
        Some(std::ffi::OsStr::new("editor"))
    );
}

/// The engine's goal check reaches the provider with the session's
/// workdir and environment, which the ACP client's subprocess uses.
#[test]
fn the_goal_check_carries_the_sessions_workdir_and_env() {
    let mock = MockProvider::sequence(vec![text_turn("working"), text_turn("YES")]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let id = SessionId::new();
    let mut spec = h.spec(id);
    let workdir = std::env::temp_dir().join("kage-goal-cwd");
    spec.cx.workdir = workdir.clone();
    spec.cx.env = Environment::captured(vec![("CLIENT".into(), "editor".into())]);
    h.engine.open(spec);
    h.engine.send(Command::to(
        id,
        CommandKind::SetGoal {
            goal: Some("ship it".into()),
        },
    ));
    prompt(&h.engine, id, "go", Delivery::Steer);
    wait_for(&h.events, |e| {
        notices(std::slice::from_ref(e))
            .iter()
            .any(|n| n.starts_with("goal met"))
    });
    h.engine.shutdown();
    let requests = mock.requests();
    let req = requests.last().unwrap();
    assert_eq!(req.workdir.as_deref(), Some(workdir.as_path()));
    assert_eq!(
        req.env.var("CLIENT").as_deref(),
        Some(std::ffi::OsStr::new("editor"))
    );
}

#[test]
fn a_named_session_keeps_its_name_over_a_generated_title() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        title: true,
        ..h.spec(id)
    });
    h.engine.send(Command::to(
        id,
        CommandKind::SetTitle {
            title: "Mine".into(),
        },
    ));
    prompt(&h.engine, id, "hi", Delivery::Queue);
    h.release.send(()).unwrap();
    let events = until_runs_end(&h.events, 1);
    h.engine.shutdown();
    let titles: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.event {
            Event::Host(HostEvent::TitleChanged { title }) => Some(title.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(titles, ["Mine"]);
    let file = std::fs::read_to_string(&path).unwrap();
    assert_eq!(file.matches("\"type\":\"title\"").count(), 1, "{file}");
}

/// A title generated while a run is active is written to the session
/// file when the run hands the recorder back.
#[test]
fn a_title_that_arrives_while_a_run_is_active_is_recorded_when_it_ends() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::sequence(vec![
        tool_turn("gate"),
        text_turn("hello"),
        tool_turn("gate"),
        tool_turn("gate"),
        text_turn("done"),
    ]));
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        title: true,
        ..h.spec(id)
    });
    prompt(&h.engine, id, "hi", Delivery::Queue);
    prompt(&h.engine, id, "again", Delivery::Queue);
    pump_runs_end(&h, &h.events, 2);
    h.engine.shutdown();
    let file = std::fs::read_to_string(&path).unwrap();
    assert!(file.contains("\"type\":\"title\""), "{file}");
}

#[test]
fn plugin_turn_end_entries_land_in_the_session_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut caps = std::collections::BTreeMap::new();
    caps.insert("t".to_owned(), vec!["session_write".to_owned()]);
    let runtime = Arc::new(PluginRuntime::builder().capabilities(caps).build().unwrap());
    runtime
        .eval_plugin(
            "t",
            "kage.request_capabilities({'session_write'}); \
            kage.on('turn_end', function() \
                kage.session.append_entry('plugin:mark', { ok = true }) \
            end)",
        )
        .unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let id = SessionId::new();
    let (_, path) = recorder_in(dir.path(), id);
    let writer = SessionWriter::open(&path).unwrap();
    h.engine.open(SessionSpec {
        id,
        model: "mock/m".into(),
        cx: AgentContext::new("m", "").with_workdir(std::env::temp_dir()),
        initial_usage: None,
        recorder: Some(Recorder::new(
            writer,
            Some(Arc::clone(&runtime) as Arc<dyn SessionPlugins>),
        )),
        tools: h.tools.clone(),
        plugins: Some(runtime as Arc<dyn SessionPlugins>),
        gate: PermissionGate::new(PermissionsConfig::default()),
        loop_cfg: LoopConfig::default(),
        mcp: None,
        interactive: true,
        shell: None,
        title: false,
        has_title: false,
        agents: None,
    });
    prompt(&h.engine, id, "hi", Delivery::Steer);
    until_runs_end(&h.events, 1);
    h.engine.shutdown();
    let file = std::fs::read_to_string(&path).unwrap();
    assert!(file.contains("plugin:mark"), "{file}");
}

fn agent_setup(max_depth: u8, max_running: usize) -> AgentSetup {
    AgentSetup {
        defs: Arc::new(AgentDefs::builtin()),
        max_depth,
        max_running,
        swarm_max_items: 32,
        swarm_timeout_ms: 60_000,
        background: Background::Off,
        max_turns: 0,
        timeout: None,
        budget: 0,
        model: None,
        thinking: None,
    }
}

fn task(prompt: &str) -> serde_json::Value {
    serde_json::json!({"description": "a task", "prompt": prompt})
}

/// One assistant turn that calls `agent` once per `(call id, input)`.
fn agent_turn(calls: &[(&str, serde_json::Value)]) -> Vec<Result<ProviderEvent, ProviderError>> {
    let mut turn = vec![Ok(ProviderEvent::MessageStart)];
    for (id, input) in calls {
        let id = ToolCallId::new(*id);
        turn.push(Ok(ProviderEvent::ToolCallStart {
            id: id.clone(),
            name: "agent".into(),
        }));
        turn.push(Ok(ProviderEvent::ToolCallEnd {
            id,
            input: input.clone(),
        }));
    }
    turn.push(Ok(ProviderEvent::MessageEnd {
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage::default(),
    }));
    turn
}

impl Harness {
    fn open_parent(
        &self,
        recorder: Option<Recorder>,
        gate: PermissionGate,
        agents: Option<AgentSetup>,
    ) -> SessionId {
        let id = SessionId::new();
        self.engine.open(SessionSpec {
            recorder,
            gate,
            agents,
            ..self.spec(id)
        });
        id
    }
}

/// Children in spawn order, with the call that started each.
fn spawned(events: &[Envelope]) -> Vec<(SessionId, ToolCallId)> {
    events
        .iter()
        .filter_map(|e| match &e.event {
            Event::Host(HostEvent::AgentSpawned { tool_call_id, .. }) => {
                Some((e.session, tool_call_id.clone()))
            }
            _ => None,
        })
        .collect()
}

fn tool_output(events: &[Envelope], session: SessionId, call: &str) -> ToolOutput {
    events
        .iter()
        .find_map(|e| match &e.event {
            Event::Loop(LoopEvent::ToolCallEnd { id, output })
                if e.session == session && id.0 == call =>
            {
                Some(output.clone())
            }
            _ => None,
        })
        .expect("tool call ended")
}

fn outcome_of(events: &[Envelope], session: SessionId) -> Vec<RunOutcome> {
    let mine: Vec<Envelope> = events
        .iter()
        .filter(|e| e.session == session)
        .cloned()
        .collect();
    outcomes(&mine)
}

fn is_tool_start_outside(parent: SessionId) -> impl Fn(&Envelope) -> bool {
    move |e| e.session != parent && is_tool_start(e)
}

#[test]
fn agent_call_returns_the_child_reply_and_records_the_child() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("find it"))]),
        text_turn("child reply"),
        text_turn("parent done"),
    ]));
    let parent_id = SessionId::new();
    let (recorder, parent_path) = recorder_in(dir.path(), parent_id);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        agents: Some(agent_setup(1, 1)),
        ..h.spec(parent_id)
    });
    prompt(&h.engine, parent_id, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 2);
    h.engine.shutdown();

    let [(child, call)] = &spawned(&events)[..] else {
        panic!("one child expected");
    };
    let child = *child;
    assert_eq!(call.0, "call_a");
    let first = events.iter().find(|e| e.session == child).unwrap();
    assert_eq!(first.seq, 1);
    assert!(matches!(
        &first.event,
        Event::Host(HostEvent::AgentSpawned { parent, agent, .. })
            if *parent == parent_id && agent == "general"
    ));
    let output = tool_output(&events, parent_id, "call_a");
    assert!(
        output.text.starts_with(&format!(
            "<agent name=\"general\" session=\"{child}\" state=\"completed\" model=\"mock/m\" \
             tools=\"0\" in=\"10\" out=\"2\" cache_read=\"0\" cache_write=\"0\" cost=\"0\" \
             ctx=\"12\" win=\"200000\" cost_status=\"incomplete\" run_ms=\""
        )),
        "{}",
        output.text
    );
    assert!(output.text.contains("\nchild reply\n</agent>"));
    assert!(!output.is_error);
    assert_eq!(outcome_of(&events, parent_id), [RunOutcome::Completed]);

    let child_path = agent_file(dir.path(), child);
    let entries: Vec<kage_session::SessionEntry> = kage_session::SessionReader::iter(&child_path)
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    match &entries[..3] {
        [
            kage_session::SessionEntry::Header(header),
            kage_session::SessionEntry::Custom(marker),
            kage_session::SessionEntry::Title(title),
        ] => {
            assert_eq!(header.parent_session, Some(parent_id));
            assert_eq!(marker.kind, kage_session::list::AGENT_ENTRY_KIND);
            assert_eq!(marker.data["agent"], "general");
            assert_eq!(marker.data["tool_call_id"], "call_a");
            assert_eq!(marker.data["parent"], parent_id.to_string());
            assert_eq!(title.title, "a task");
        }
        other => panic!("unexpected entries {other:?}"),
    }
    let summaries = kage_session::list(dir.path()).unwrap();
    let child_summary = summaries.iter().find(|s| s.id == child).unwrap();
    assert_eq!(child_summary.agent.as_deref(), Some("general"));
    let parent_file = std::fs::read_to_string(&parent_path).unwrap();
    assert!(
        parent_file.contains(&format!("session=\\\"{child}\\\"")),
        "{parent_file}"
    );
}

/// A sub-agent's registry is a copy of its parent's, so a table naming
/// no tool is reported by the root session alone.
#[test]
fn a_sub_agent_does_not_repeat_the_unmatched_table_warning() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("find it"))]),
        text_turn("child reply"),
        text_turn("parent done"),
    ]));
    let config: kage_core::config::ToolsConfig =
        toml::from_str("[web-search]\nenabled = false\n").unwrap();
    let parent_id = SessionId::new();
    h.engine.open(SessionSpec {
        tools: kage_tools::configured_registry(&config, &kage_core::config::ShellConfig::default()),
        agents: Some(agent_setup(1, 1)),
        ..h.spec(parent_id)
    });
    prompt(&h.engine, parent_id, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 2);
    h.engine.shutdown();
    assert_eq!(spawned(&events).len(), 1);
    let unmatched = notices(&events)
        .into_iter()
        .filter(|text| text.contains("matches no tool"))
        .count();
    assert_eq!(unmatched, 1);
}

#[test]
fn agent_tool_follows_the_depth_limit() {
    let tool_names = |request: &kage_provider::StreamRequest| -> Vec<String> {
        request.tools.iter().map(|t| t.name.clone()).collect()
    };
    let mock = MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("look"))]),
        text_turn("child reply"),
        text_turn("parent done"),
    ]);
    let h = harness(mock.clone());
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    until_runs_end(&h.events, 2);
    let requests = mock.requests();
    assert!(tool_names(&requests[0]).contains(&"agent".to_owned()));
    let child_tools = tool_names(&requests[1]);
    assert!(
        !child_tools.contains(&"agent".to_owned()),
        "{child_tools:?}"
    );
    assert!(
        !child_tools.contains(&"swarm".to_owned()),
        "{child_tools:?}"
    );
    assert!(
        child_tools.contains(&"send_message".to_owned()),
        "{child_tools:?}"
    );

    let mock = MockProvider::replaying(text_turn("ok"));
    let h = harness(mock.clone());
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(0, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    until_runs_end(&h.events, 1);
    let main_tools = tool_names(&mock.requests()[0]);
    assert!(!main_tools.contains(&"agent".to_owned()), "{main_tools:?}");
    assert!(
        main_tools.contains(&"send_message".to_owned()),
        "{main_tools:?}"
    );
}

#[test]
fn unknown_agent_names_the_valid_ones() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[(
            "call_a",
            serde_json::json!({"agent": "nope", "description": "d", "prompt": "p"}),
        )]),
        text_turn("parent done"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    let output = tool_output(&events, parent, "call_a");
    assert!(output.is_error);
    assert!(output.text.contains("explore, general"), "{}", output.text);
    assert!(spawned(&events).is_empty());
}

#[test]
fn cancelling_the_parent_stops_the_child() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("wait"))]),
        tool_turn("gate"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    wait_for(&h.events, is_tool_start_outside(parent));
    h.engine.send(Command::to(parent, CommandKind::Cancel));
    let events = until_runs_end(&h.events, 2);
    assert_eq!(
        outcomes(&events),
        [RunOutcome::Cancelled, RunOutcome::Cancelled]
    );
}

#[test]
fn cancelling_only_the_child_lets_the_parent_continue() {
    let mock = MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("wait"))]),
        tool_turn("gate"),
        text_turn("parent done"),
    ]);
    let h = harness(mock.clone());
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let seen = wait_for(&h.events, is_tool_start_outside(parent));
    let child = seen.last().unwrap().session;
    h.engine.send(Command::to(child, CommandKind::Cancel));
    let events = until_runs_end(&h.events, 2);

    assert_eq!(outcome_of(&events, child), [RunOutcome::Cancelled]);
    assert_eq!(outcome_of(&events, parent), [RunOutcome::Completed]);
    let output = tool_output(&events, parent, "call_a");
    assert!(output.is_error);
    assert!(
        output.text.contains("state=\"cancelled\""),
        "{}",
        output.text
    );
    assert_eq!(mock.call_count(), 3);
}

#[test]
fn running_limit_queues_agents_in_spawn_order() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("one")), ("call_b", task("two"))]),
        text_turn("first reply"),
        text_turn("second reply"),
        text_turn("parent done"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 3);

    let children = spawned(&events);
    assert_eq!(children.len(), 2);
    let (first, second) = (&children[0], &children[1]);
    let position = |pred: &dyn Fn(&Envelope) -> bool| events.iter().position(pred).unwrap();
    let first_ended = position(&|e| {
        e.session == first.0 && matches!(e.event, Event::Host(HostEvent::RunEnded { .. }))
    });
    let second_started = position(&|e| {
        e.session == second.0 && matches!(e.event, Event::Host(HostEvent::RunStarted))
    });
    assert!(first_ended < second_started);
    assert!(
        tool_output(&events, parent, &first.1.0)
            .text
            .contains("first reply")
    );
    assert!(
        tool_output(&events, parent, &second.1.0)
            .text
            .contains("second reply")
    );
    let results: Vec<String> = events
        .iter()
        .filter(|e| e.session == parent)
        .filter_map(|e| match &e.event {
            Event::Loop(LoopEvent::MessageAppended { message }) => Some(message.content.clone()),
            _ => None,
        })
        .flatten()
        .filter_map(|c| match c {
            Content::ToolResultBlock { call_id, .. } => Some(call_id.0),
            _ => None,
        })
        .collect();
    assert_eq!(results, ["call_a", "call_b"]);
}

#[test]
fn child_asks_and_resolutions_use_the_child_session() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("ask"))]),
        tool_turn("gate"),
        text_turn("child done"),
        text_turn("parent done"),
    ]));
    let parent = h.open_parent(None, ask_for_gate(), Some(agent_setup(1, 1)));
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let seen = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::PermissionRequested { .. }))
    });
    let asked = seen.last().unwrap();
    let child = asked.session;
    assert_ne!(child, parent);
    let Event::Host(HostEvent::PermissionRequested { request_id, .. }) = asked.event else {
        unreachable!()
    };
    h.engine
        .send(Command::active(CommandKind::ResolvePermission {
            request_id,
            decision: PermissionDecision::AllowOnce,
        }));
    let resolved = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::PermissionResolved { .. }))
    });
    assert_eq!(resolved.last().unwrap().session, child);
    h.release.send(()).unwrap();
    let events = until_runs_end(&h.events, 2);
    assert_eq!(outcome_of(&events, parent), [RunOutcome::Completed]);
}

#[test]
fn a_permission_resolution_without_an_ask_is_ignored() {
    let h = harness(MockProvider::sequence(Vec::new()));
    h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        None,
    );
    h.engine
        .send(Command::active(CommandKind::ResolvePermission {
            request_id: RequestId(999),
            decision: PermissionDecision::Deny,
        }));
    while let Ok(envelope) = h.events.recv_timeout(Duration::from_millis(200)) {
        assert!(
            !matches!(
                envelope.event,
                Event::Host(HostEvent::PermissionResolved { .. })
            ),
            "a resolution with no ask must publish nothing"
        );
    }
    h.engine.shutdown();
}

#[test]
fn a_repeated_permission_resolution_publishes_once() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("ask"))]),
        tool_turn("gate"),
        text_turn("child done"),
        text_turn("parent done"),
    ]));
    let parent = h.open_parent(None, ask_for_gate(), Some(agent_setup(1, 1)));
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let asked = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::PermissionRequested { .. }))
    });
    let Event::Host(HostEvent::PermissionRequested { request_id, .. }) =
        asked.last().unwrap().event
    else {
        unreachable!()
    };
    for decision in [PermissionDecision::AllowOnce, PermissionDecision::Deny] {
        h.engine
            .send(Command::active(CommandKind::ResolvePermission {
                request_id,
                decision,
            }));
    }
    h.release.send(()).unwrap();
    let mut seen = asked;
    seen.extend(until_runs_end(&h.events, 2));
    let resolutions = seen
        .iter()
        .filter(|e| {
            matches!(
                e.event,
                Event::Host(HostEvent::PermissionResolved { request_id: id }) if id == request_id
            )
        })
        .count();
    assert_eq!(resolutions, 1, "a resolution pairs with its one ask");
}

#[test]
fn steering_a_running_child_reaches_it() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("work"))]),
        tool_turn("gate"),
        text_turn("child done"),
        text_turn("parent done"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let child = wait_for(&h.events, is_tool_start_outside(parent))
        .last()
        .unwrap()
        .session;
    prompt(&h.engine, child, "also this", Delivery::Steer);
    std::thread::sleep(Duration::from_millis(50));
    h.release.send(()).unwrap();
    let events = until_runs_end(&h.events, 2);
    let child_events: Vec<Envelope> = events
        .iter()
        .filter(|e| e.session == child)
        .cloned()
        .collect();
    assert!(appended_texts(&child_events).contains(&"also this".to_owned()));
}

#[test]
fn live_child_steering_rejects_completion_that_wins_dispatch() {
    let mock = MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("work"))]),
        tool_turn("gate"),
        text_turn("child done"),
        text_turn("parent done"),
    ]);
    let h = harness(mock.clone());
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let child = wait_for(&h.events, is_tool_start_outside(parent))
        .last()
        .unwrap()
        .session;
    let expired = Arc::new(AtomicBool::new(false));
    let terminal = Arc::clone(&expired);
    let (entered, entering) = channel();
    let (release, resume) = channel();
    h.engine.subscribe(Box::new(move |envelope| {
        if envelope.session == child
            && matches!(envelope.event, Event::Host(HostEvent::RunEnded { .. }))
        {
            entered.send(()).unwrap();
            resume.recv_timeout(WAIT).unwrap();
            terminal.store(true, Ordering::SeqCst);
        }
    }));
    h.release.send(()).unwrap();
    entering.recv_timeout(WAIT).unwrap();
    let accepted = h.engine.steer_child(child, vec![text("too late")], expired);
    let pending = accepted.recv_timeout(Duration::from_millis(50)).is_err();
    release.send(()).unwrap();
    assert!(pending, "the dispatcher is still publishing completion");
    assert!(!accepted.recv_timeout(WAIT).unwrap());
    let events = until_runs_end(&h.events, 2);
    h.engine.shutdown();
    assert_eq!(
        outcomes(&events),
        [RunOutcome::Completed, RunOutcome::Completed]
    );
    assert_eq!(mock.call_count(), 4, "no new child run started");
    assert!(!mock.requests().iter().any(|request| {
        request
            .messages
            .iter()
            .any(|message| message.content == [text("too late")])
    }));
}

#[test]
fn unconsumed_live_child_steering_is_withdrawn_before_terminal() {
    let mock = MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("work"))]),
        tool_turn("gate"),
        text_turn("child done"),
        text_turn("parent done"),
    ]);
    let h = harness(mock.clone());
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let child = wait_for(&h.events, is_tool_start_outside(parent))
        .last()
        .unwrap()
        .session;
    let (entered, entering) = channel();
    let (release, resume) = channel();
    h.engine.subscribe(Box::new(move |envelope| {
        if envelope.session == child
            && matches!(
                envelope.event,
                Event::Loop(LoopEvent::TurnEnded {
                    had_tool_calls: false,
                    ..
                })
            )
        {
            entered.send(()).unwrap();
            resume.recv_timeout(WAIT).unwrap();
        }
    }));
    h.release.send(()).unwrap();
    entering.recv_timeout(WAIT).unwrap();
    let accepted = h
        .engine
        .steer_child(
            child,
            vec![text("missed boundary")],
            Arc::new(AtomicBool::new(false)),
        )
        .recv_timeout(WAIT);
    release.send(()).unwrap();
    assert!(accepted.unwrap());
    let events = until_runs_end(&h.events, 2);
    h.engine.shutdown();
    let withdrawn = events.iter().position(|event| {
        event.session == child
            && matches!(&event.event, Event::Host(HostEvent::PromptWithdrawn {
            delivery: Delivery::Steer, content: Some(content),
        }) if content == &[text("missed boundary")])
    });
    let terminal = events.iter().position(|event| {
        event.session == child && matches!(event.event, Event::Host(HostEvent::RunEnded { .. }))
    });
    assert!(withdrawn.is_some() && withdrawn < terminal, "{events:#?}");
    assert_eq!(mock.call_count(), 4, "leftover steer did not start a run");
}

#[test]
fn live_child_steering_waits_for_its_paused_swarm_retry() {
    let mut scripts = vec![swarm_turn(&[("call_s", swarm_task(&["a", "b"]))])];
    scripts.extend(std::iter::repeat_n(rate_limited(), 5));
    scripts.push(text_turn("b done"));
    scripts.push(text_turn("a retry done"));
    scripts.push(text_turn("parent done"));
    let mock = MockProvider::sequence(scripts);
    let h = harness(mock.clone());
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(swarm_setup(1, 60_000)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let child = wait_for(&h.events, |event| {
        matches!(event.event, Event::Host(HostEvent::AgentPaused { .. }))
    })
    .last()
    .unwrap()
    .session;
    wait_for(&h.events, |event| {
        event.session == child && matches!(event.event, Event::Host(HostEvent::RunEnded { .. }))
    });
    assert!(
        h.engine
            .steer_child(
                child,
                vec![text("retry with names")],
                Arc::new(AtomicBool::new(false)),
            )
            .recv_timeout(WAIT)
            .unwrap()
    );
    let events = until_runs_end(&h.events, 3);
    h.engine.shutdown();
    assert_eq!(outcome_of(&events, child), [RunOutcome::Completed]);
    assert!(mock.requests().iter().any(|request| {
        request
            .messages
            .iter()
            .any(|message| message.content == [text("retry with names")])
    }));
    assert!(!events.iter().any(|event| event.session == child
        && matches!(event.event, Event::Host(HostEvent::PromptWithdrawn { .. }))));
}

/// A swarm with one child waiting for a slot or backing off a rate limit.
fn pre_run_child_steering_fixture(paused: bool) -> (Harness, MockProvider, SessionId, SessionId) {
    let mut scripts = vec![swarm_turn(&[("call_s", swarm_task(&["a", "b"]))])];
    if paused {
        scripts.extend(std::iter::repeat_n(rate_limited(), 5));
    }
    scripts.extend([
        tool_turn("gate"),
        text_turn("child done"),
        text_turn("parent done"),
        text_turn("fresh done"),
    ]);
    let mock = MockProvider::sequence(scripts);
    let h = harness(mock.clone());
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(swarm_setup(1, 60_000)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let mut seen = wait_for(&h.events, is_tool_start_outside(parent));
    let active = seen.last().unwrap().session;
    if spawned(&seen).len() < 2 {
        seen.extend(wait_for(&h.events, |event| {
            matches!(event.event, Event::Host(HostEvent::AgentSpawned { .. }))
        }));
    }
    let target = if paused {
        seen.iter()
            .find(|event| matches!(event.event, Event::Host(HostEvent::AgentPaused { .. })))
            .unwrap()
            .session
    } else {
        spawned(&seen)
            .into_iter()
            .find(|(id, _)| *id != active)
            .unwrap()
            .0
    };
    (h, mock, parent, target)
}

/// Accepted pre-run steering is returned once, and cannot leak to another run.
fn assert_pre_run_child_steering_withdrawn(paused: bool, budget: bool) {
    let (h, mock, parent, child) = pre_run_child_steering_fixture(paused);
    assert!(
        h.engine
            .steer_child(
                child,
                vec![text("return this draft")],
                Arc::new(AtomicBool::new(false)),
            )
            .recv_timeout(WAIT)
            .unwrap()
    );
    if budget {
        h.engine
            .commander
            .0
            .send(Input::BudgetSpent { root: parent })
            .unwrap();
    } else {
        h.engine.send(Command::to(child, CommandKind::Cancel));
        h.release.send(()).unwrap();
    }
    let events = until_runs_end(&h.events, 3);
    let withdrawn: Vec<_> = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| {
            (event.session == child
                && matches!(&event.event,
            Event::Host(HostEvent::PromptWithdrawn {
                delivery: Delivery::Steer, content: Some(content),
            }) if content == &[text("return this draft")]))
            .then_some(index)
        })
        .collect();
    let terminal = events
        .iter()
        .position(|event| {
            event.session == child
                && matches!(
                    event.event,
                    Event::Host(HostEvent::RunEnded {
                        outcome: RunOutcome::Cancelled,
                    })
                )
        })
        .unwrap();
    assert_eq!(withdrawn.len(), 1, "{events:#?}");
    assert!(withdrawn[0] < terminal, "{events:#?}");
    prompt(&h.engine, child, "fresh generation", Delivery::Steer);
    let fresh = until_runs_end(&h.events, 1);
    h.engine.shutdown();
    assert_eq!(outcome_of(&fresh, child), [RunOutcome::Completed]);
    assert!(!mock.requests().iter().any(|request| {
        request
            .messages
            .iter()
            .any(|message| message.content == [text("return this draft")])
    }));
}

#[test]
fn cancelling_a_waiting_child_withdraws_accepted_steering() {
    assert_pre_run_child_steering_withdrawn(false, false);
}

#[test]
fn cancelling_a_paused_child_withdraws_accepted_steering() {
    assert_pre_run_child_steering_withdrawn(true, false);
}

#[test]
fn budgeting_a_waiting_child_withdraws_accepted_steering() {
    assert_pre_run_child_steering_withdrawn(false, true);
}

#[test]
fn budgeting_a_paused_child_withdraws_accepted_steering() {
    assert_pre_run_child_steering_withdrawn(true, true);
}

#[test]
fn prompting_an_idle_child_leaves_the_parent_alone() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("work"))]),
        text_turn("child reply"),
        text_turn("parent done"),
        text_turn("second child reply"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 2);
    let (child, _) = spawned(&events)[0].clone();
    prompt(&h.engine, child, "more", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    assert!(
        events
            .iter()
            .filter(|e| e.session == parent)
            .all(|e| state_of(e).is_some()),
        "only the parent's trailing state change: {events:?}"
    );
    assert_eq!(outcomes(&events), [RunOutcome::Completed]);
}

#[test]
fn an_idle_child_of_a_cancelled_parent_can_run_again() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("wait"))]),
        tool_turn("gate"),
        text_turn("child again"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let child = wait_for(&h.events, is_tool_start_outside(parent))
        .last()
        .unwrap()
        .session;
    h.engine.send(Command::to(parent, CommandKind::Cancel));
    until_runs_end(&h.events, 2);
    prompt(&h.engine, child, "again", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    assert_eq!(outcome_of(&events, child), [RunOutcome::Completed]);
}

#[test]
fn new_session_waits_for_agents_then_drops_them() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("work"))]),
        text_turn("child reply"),
        text_turn("parent done"),
        tool_turn("gate"),
        text_turn("child again"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 2);
    let (child, _) = spawned(&events)[0].clone();
    prompt(&h.engine, child, "more", Delivery::Steer);
    wait_for(&h.events, is_tool_start);

    h.engine.send(Command::to(parent, CommandKind::NewSession));
    let refused = wait_for(&h.events, is_notice);
    assert_eq!(
        notices(&refused),
        ["new session: stop or wait for the agents first"]
    );
    h.engine.send(Command::to(child, CommandKind::NewSession));
    let refused = wait_for(&h.events, is_notice);
    assert_eq!(
        notices(&refused),
        ["new session: not available in an agent session"]
    );

    h.release.send(()).unwrap();
    until_runs_end(&h.events, 1);
    h.engine.send(Command::to(parent, CommandKind::NewSession));
    wait_for(&h.events, is_session_changed);
    prompt(&h.engine, child, "gone?", Delivery::Steer);
    let unknown = wait_for(&h.events, |e| {
        is_notice(e) && notices(std::slice::from_ref(e))[0].starts_with("unknown session")
    });
    assert_eq!(unknown.last().unwrap().session, child);
}

#[test]
fn agent_runs_skip_plugin_events_and_session_ops() {
    let dir = tempfile::tempdir().unwrap();
    let mut caps = std::collections::BTreeMap::new();
    caps.insert("t".to_owned(), vec!["session_write".to_owned()]);
    let runtime = Arc::new(PluginRuntime::builder().capabilities(caps).build().unwrap());
    runtime
        .eval_plugin(
            "t",
            "kage.request_capabilities({'session_write'}); \
            kage.session.append_entry('plugin:queued', {}) \
            kage.on('turn_start', function() \
                kage.session.append_entry('plugin:turn', {}) \
            end)",
        )
        .unwrap();
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("work"))]),
        text_turn("child reply"),
        text_turn("parent done"),
    ]));
    let parent = SessionId::new();
    let (_, path) = recorder_in(dir.path(), parent);
    let writer = SessionWriter::open(&path).unwrap();
    h.engine.open(SessionSpec {
        recorder: Some(Recorder::new(
            writer,
            Some(Arc::clone(&runtime) as Arc<dyn SessionPlugins>),
        )),
        plugins: Some(runtime as Arc<dyn SessionPlugins>),
        agents: Some(agent_setup(1, 1)),
        ..h.spec(parent)
    });
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 2);
    h.engine.shutdown();

    let (child, _) = spawned(&events)[0].clone();
    let parent_file = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        parent_file.matches("plugin:turn").count(),
        2,
        "{parent_file}"
    );
    assert!(parent_file.contains("plugin:queued"), "{parent_file}");
    let child_file = std::fs::read_to_string(agent_file(dir.path(), child)).unwrap();
    assert!(!child_file.contains("plugin:"), "{child_file}");
}

/// A spawned child runs the plugin tool its registry copied from its
/// parent and reads the environment the child captured, not the
/// runtime default; once the engine reaps the child, its registration
/// is forgotten and the runtime default answers again.
#[test]
fn a_child_reads_its_own_environment_not_the_runtime_default() {
    let dir = tempfile::tempdir().unwrap();
    let mut caps = std::collections::BTreeMap::new();
    caps.insert("t".to_owned(), vec!["env".to_owned()]);
    let runtime = Arc::new(
        PluginRuntime::builder()
            .capabilities(caps)
            .env(Environment::captured(vec![(
                "CLIENT".into(),
                "host".into(),
            )]))
            .build()
            .unwrap(),
    );
    runtime
        .eval_plugin(
            "t",
            "kage.request_capabilities({'env'}) \
             kage.register_tool({ name = 'who', description = 'd', \
               schema = { type = 'object' }, \
               execute = function() return 'client:' .. tostring(kage.env('CLIENT')) end })",
        )
        .unwrap();
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("work"))]),
        tool_turn("who"),
        text_turn("child reply"),
        text_turn("parent done"),
    ]));
    let parent = SessionId::new();
    let (_, path) = recorder_in(dir.path(), parent);
    let writer = SessionWriter::open(&path).unwrap();
    let mut spec = h.spec(parent);
    spec.cx.env = Environment::captured(vec![("CLIENT".into(), "editor".into())]);
    spec.recorder = Some(Recorder::new(
        writer,
        Some(Arc::clone(&runtime) as Arc<dyn SessionPlugins>),
    ));
    spec.plugins = Some(Arc::clone(&runtime) as Arc<dyn SessionPlugins>);
    spec.agents = Some(agent_setup(1, 1));
    h.engine.open(spec);
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 2);
    let (child, _) = spawned(&events)[0].clone();
    let output = tool_output(&events, child, "call_who");
    assert_eq!(output.text, "client:editor");
    let reads = || {
        kage_plugin::Invocation::session(child).scope(|| {
            runtime
                .eval_plugin("t", "return kage.env('CLIENT')")
                .unwrap()
        })
    };
    let deadline = Instant::now() + WAIT;
    while reads().as_string().unwrap().to_str().unwrap() != "host" {
        assert!(
            Instant::now() < deadline,
            "the reaped child was not forgotten"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    h.engine.shutdown();
}

/// A grandchild spawned by a child reads the environment the
/// grandchild captured, through the chain of registrations each open
/// makes on its parent's runtime.
#[test]
fn a_grandchild_reads_its_own_environment_too() {
    let dir = tempfile::tempdir().unwrap();
    let mut caps = std::collections::BTreeMap::new();
    caps.insert("t".to_owned(), vec!["env".to_owned()]);
    let runtime = Arc::new(
        PluginRuntime::builder()
            .capabilities(caps)
            .env(Environment::captured(vec![(
                "CLIENT".into(),
                "host".into(),
            )]))
            .build()
            .unwrap(),
    );
    runtime
        .eval_plugin(
            "t",
            "kage.request_capabilities({'env'}) \
             kage.register_tool({ name = 'who', description = 'd', \
               schema = { type = 'object' }, \
               execute = function() return 'client:' .. tostring(kage.env('CLIENT')) end })",
        )
        .unwrap();
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("work"))]),
        agent_turn(&[("call_g", task("deep"))]),
        tool_turn("who"),
        text_turn("deep done"),
        text_turn("child done"),
        text_turn("parent done"),
    ]));
    let parent = SessionId::new();
    let (_, path) = recorder_in(dir.path(), parent);
    let writer = SessionWriter::open(&path).unwrap();
    let mut spec = h.spec(parent);
    spec.cx.env = Environment::captured(vec![("CLIENT".into(), "editor".into())]);
    spec.recorder = Some(Recorder::new(
        writer,
        Some(Arc::clone(&runtime) as Arc<dyn SessionPlugins>),
    ));
    spec.plugins = Some(Arc::clone(&runtime) as Arc<dyn SessionPlugins>);
    spec.agents = Some(agent_setup(2, 1));
    h.engine.open(spec);
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 3);
    let spawned = spawned(&events);
    let child = spawned[0].0;
    let grandchild = spawned[1].0;
    let output = tool_output(&events, grandchild, "call_who");
    assert_eq!(output.text, "client:editor");
    let reads = |id: SessionId| {
        kage_plugin::Invocation::session(id).scope(|| {
            runtime
                .eval_plugin("t", "return kage.env('CLIENT')")
                .unwrap()
        })
    };
    let deadline = Instant::now() + WAIT;
    for id in [child, grandchild] {
        while reads(id).as_string().unwrap().to_str().unwrap() != "host" {
            assert!(
                Instant::now() < deadline,
                "the reaped session was not forgotten"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    h.engine.shutdown();
}

#[test]
fn shutdown_with_running_and_waiting_agents_returns() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("one")), ("call_b", task("two"))]),
        tool_turn("gate"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    wait_for(&h.events, is_tool_start_outside(parent));
    let (done_tx, done_rx) = channel();
    std::thread::spawn(move || {
        h.engine.shutdown();
        let _ = done_tx.send(());
    });
    done_rx.recv_timeout(WAIT).expect("shutdown hung");
}

#[test]
fn print_mode_text_shows_only_the_main_session() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("work"))]),
        text_turn("child reply"),
        text_turn("parent done"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 2);

    let mut text = Vec::new();
    let mut json = Vec::new();
    for envelope in &events {
        crate::cli_loop_run::print_envelope(&mut text, envelope, parent, false);
        crate::cli_loop_run::print_envelope(&mut json, envelope, parent, true);
    }
    let text = String::from_utf8(text).unwrap();
    assert!(text.contains("parent done"), "{text}");
    assert!(!text.contains("child reply"), "{text}");
    let json = String::from_utf8(json).unwrap();
    assert!(json.contains("\"agent_spawned\""), "{json}");
    assert!(json.contains("child reply"), "{json}");
}

#[test]
fn cancel_during_a_child_ask_returns_the_cancelled_wrapper() {
    for stop in [CommandKind::Cancel, CommandKind::Shutdown] {
        let h = harness(MockProvider::sequence(vec![
            agent_turn(&[("call_a", task("ask"))]),
            tool_turn("gate"),
        ]));
        let parent = h.open_parent(None, ask_for_gate(), Some(agent_setup(1, 1)));
        prompt(&h.engine, parent, "go", Delivery::Steer);
        let child = wait_for(&h.events, |e| {
            matches!(e.event, Event::Host(HostEvent::PermissionRequested { .. }))
        })
        .last()
        .unwrap()
        .session;
        h.engine.send(Command::to(parent, stop));
        let events = until_runs_end(&h.events, 2);
        let output = tool_output(&events, parent, "call_a");
        assert!(output.is_error);
        assert!(
            output.text.starts_with(&format!(
                "<agent name=\"general\" session=\"{child}\" state=\"cancelled\" "
            )),
            "{}",
            output.text
        );
        assert_eq!(outcome_of(&events, parent), [RunOutcome::Cancelled]);
    }
}

fn swarm_setup(max_running: usize, timeout_ms: u64) -> AgentSetup {
    AgentSetup {
        defs: Arc::new(AgentDefs::builtin()),
        max_depth: 1,
        max_running,
        swarm_max_items: 32,
        swarm_timeout_ms: timeout_ms,
        background: Background::Off,
        max_turns: 0,
        timeout: None,
        budget: 0,
        model: None,
        thinking: None,
    }
}

fn swarm_task(items: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "description": "a swarm",
        "prompt_template": "handle {{item}}",
        "items": items,
    })
}

/// One assistant turn that calls `swarm` once per `(call id, input)`.
fn swarm_turn(calls: &[(&str, serde_json::Value)]) -> Vec<Result<ProviderEvent, ProviderError>> {
    let mut turn = vec![Ok(ProviderEvent::MessageStart)];
    for (id, input) in calls {
        let id = ToolCallId::new(*id);
        turn.push(Ok(ProviderEvent::ToolCallStart {
            id: id.clone(),
            name: "swarm".into(),
        }));
        turn.push(Ok(ProviderEvent::ToolCallEnd {
            id,
            input: input.clone(),
        }));
    }
    turn.push(Ok(ProviderEvent::MessageEnd {
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage::default(),
    }));
    turn
}

#[test]
fn a_swarm_aggregates_its_children_in_item_order() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::sequence(vec![
        swarm_turn(&[("call_s", swarm_task(&["a", "b", "c"]))]),
        text_turn("reply one"),
        text_turn("reply two"),
        text_turn("reply three"),
        text_turn("parent done"),
    ]));
    let parent = SessionId::new();
    let (recorder, _) = recorder_in(dir.path(), parent);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        agents: Some(swarm_setup(1, 60_000)),
        ..h.spec(parent)
    });
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 4);
    h.engine.shutdown();

    let children = spawned(&events);
    assert_eq!(children.len(), 3);
    assert!(children.iter().all(|(id, _)| events
        .iter()
        .any(|e| e.session == *id
            && matches!(&e.event, Event::Host(HostEvent::AgentSpawned { parent: p, .. }) if *p == parent))));
    let output = tool_output(&events, parent, "call_s");
    assert!(!output.is_error);
    assert!(
        output
            .text
            .starts_with("completed: 3, failed: 0, cancelled: 0\n")
    );
    let at = |needle: &str| output.text.find(needle).unwrap();
    assert!(at("item=\"a\"") < at("item=\"b\"") && at("item=\"b\"") < at("item=\"c\""));
    assert!(
        at("reply one") < at("reply two") && at("reply two") < at("reply three"),
        "{}",
        output.text
    );

    let mut batch_ids = Vec::new();
    for (index, (child, _)) in children.iter().enumerate() {
        let path = agent_file(dir.path(), child);
        let entries: Vec<kage_session::SessionEntry> = kage_session::SessionReader::iter(&path)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let kage_session::SessionEntry::Custom(marker) = &entries[1] else {
            panic!("marker expected")
        };
        assert_eq!(marker.data["index"], index);
        assert_eq!(marker.data["item"], ["a", "b", "c"][index]);
        batch_ids.push(marker.data["batch_id"].clone());
    }
    assert!(batch_ids[0].as_str().unwrap().starts_with("swarm_"));
    assert!(batch_ids.windows(2).all(|w| w[0] == w[1]), "one batch id");
}

#[test]
fn an_agent_call_overrides_the_child_model_and_thinking() {
    let mock = MockProvider::sequence(vec![
        agent_turn(&[(
            "call_a",
            serde_json::json!({
                "description": "a task",
                "prompt": "find it",
                "model": "mock/other",
                "thinking": "high"
            }),
        )]),
        text_turn("child reply"),
        text_turn("parent done"),
    ]);
    let h = harness(mock.clone());
    let parent_id = SessionId::new();
    h.engine.open(SessionSpec {
        agents: Some(agent_setup(1, 1)),
        ..h.spec(parent_id)
    });
    prompt(&h.engine, parent_id, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 2);
    h.engine.shutdown();

    assert_eq!(spawned(&events).len(), 1);
    let output = tool_output(&events, parent_id, "call_a");
    assert!(!output.is_error, "{}", output.text);
    assert!(
        output.text.contains("model=\"mock/other\""),
        "{}",
        output.text
    );
    let requests = mock.requests();
    assert_eq!(requests[0].model, "m");
    assert_eq!(requests[0].level, None);
    assert_eq!(requests[1].model, "other");
    assert_eq!(requests[1].level, Some(ThinkingLevel::High));
}

#[test]
fn the_agents_model_and_thinking_fill_in_for_the_parent() {
    let mock = MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("find it"))]),
        text_turn("child reply"),
        text_turn("parent done"),
    ]);
    let h = harness(mock.clone());
    let parent_id = SessionId::new();
    h.engine.open(SessionSpec {
        agents: Some(AgentSetup {
            model: Some("mock/other".into()),
            thinking: Some(ThinkingLevel::Low),
            ..agent_setup(1, 1)
        }),
        ..h.spec(parent_id)
    });
    prompt(&h.engine, parent_id, "go", Delivery::Steer);
    until_runs_end(&h.events, 2);
    h.engine.shutdown();

    let requests = mock.requests();
    assert_eq!(requests[0].model, "m");
    assert_eq!(requests[1].model, "other");
    assert_eq!(requests[1].level, Some(ThinkingLevel::Low));
}

#[test]
fn an_agent_call_rejects_a_model_without_a_provider() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[(
            "call_a",
            serde_json::json!({
                "description": "a task",
                "prompt": "find it",
                "model": "sonnet",
                "thinking": "much"
            }),
        )]),
        text_turn("parent done"),
    ]));
    let parent_id = SessionId::new();
    h.engine.open(SessionSpec {
        agents: Some(agent_setup(1, 1)),
        ..h.spec(parent_id)
    });
    prompt(&h.engine, parent_id, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    h.engine.shutdown();

    assert!(spawned(&events).is_empty(), "no child spawned");
    let output = tool_output(&events, parent_id, "call_a");
    assert!(output.is_error);
    assert!(output.text.contains("provider/model"), "{}", output.text);
}

#[test]
fn a_swarm_override_reaches_every_new_child() {
    let mut task = swarm_task(&["a", "b"]);
    task["model"] = serde_json::json!("mock/other");
    task["thinking"] = serde_json::json!("high");
    let mock = MockProvider::sequence(vec![
        swarm_turn(&[("call_s", task)]),
        text_turn("reply a"),
        text_turn("reply b"),
        text_turn("parent done"),
    ]);
    let h = harness(mock.clone());
    let parent = SessionId::new();
    h.engine.open(SessionSpec {
        agents: Some(swarm_setup(1, 60_000)),
        ..h.spec(parent)
    });
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 3);
    h.engine.shutdown();

    assert_eq!(spawned(&events).len(), 2);
    let output = tool_output(&events, parent, "call_s");
    assert!(!output.is_error, "{}", output.text);
    assert_eq!(
        output.text.matches("model=\"mock/other\"").count(),
        2,
        "{}",
        output.text
    );
    let requests = mock.requests();
    assert_eq!(requests[1].model, "other");
    assert_eq!(requests[1].level, Some(ThinkingLevel::High));
    assert_eq!(requests[2].model, "other");
    assert_eq!(requests[2].level, Some(ThinkingLevel::High));
}

#[test]
fn a_forked_child_follows_the_call_model_override() {
    let dir = tempfile::tempdir().unwrap();
    let mut task = forked_swarm_task(&["a", "b"]);
    task["model"] = serde_json::json!("mock/other");
    let h = harness(MockProvider::sequence(vec![
        swarm_turn(&[("call_s", task)]),
        text_turn("child a one"),
        text_turn("child b one"),
        text_turn("parent done"),
    ]));
    let parent = SessionId::new();
    let (recorder, _) = recorder_in(dir.path(), parent);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        agents: Some(swarm_setup(1, 60_000)),
        ..h.spec(parent)
    });
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 3);
    h.engine.shutdown();

    for (child, _) in spawned(&events) {
        let path = agent_file(dir.path(), child);
        let replay = kage_session::replay(&path).unwrap();
        assert_eq!(replay.header.model, "mock/other");
    }
    let output = tool_output(&events, parent, "call_s");
    assert_eq!(
        output.text.matches("model=\"mock/other\"").count(),
        2,
        "{}",
        output.text
    );
}

#[test]
fn a_swarm_timeout_cancels_stragglers_and_renders() {
    let h = harness(MockProvider::sequence(vec![
        swarm_turn(&[("call_s", swarm_task(&["quick", "slow"]))]),
        text_turn("quick reply"),
        tool_turn("gate"),
        text_turn("parent done"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(swarm_setup(1, 300)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 3);
    h.engine.shutdown();

    let output = tool_output(&events, parent, "call_s");
    assert!(
        output
            .text
            .starts_with("completed: 1, failed: 0, cancelled: 1\n")
    );
    assert!(output.text.contains("quick reply"), "{}", output.text);
    assert!(output.text.contains("state=\"cancelled\""));
    assert!(!output.is_error, "a cancelled child is not a failed one");
}

#[test]
fn a_queued_child_keeps_its_own_timeout_budget() {
    // The stalled child is cancelled at its deadline; the queued child
    // then runs and completes even though the batch by then has
    // outlived `swarm_timeout_ms` many times over.
    let h = harness(MockProvider::sequence(vec![
        swarm_turn(&[("call_s", swarm_task(&["held", "late"]))]),
        tool_turn("gate"),
        text_turn("late reply"),
        text_turn("parent done"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(swarm_setup(1, 300)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 3);
    h.engine.shutdown();

    let output = tool_output(&events, parent, "call_s");
    assert!(
        output
            .text
            .starts_with("completed: 1, failed: 0, cancelled: 1\n"),
        "{}",
        output.text
    );
    assert!(output.text.contains("late reply"), "{}", output.text);
    assert!(!output.is_error, "{}", output.text);
}

/// One provider call that fails with a rate limit carrying a tiny
/// retry hint, so the loop's own retries stay fast in tests.
fn rate_limited() -> Vec<Result<ProviderEvent, ProviderError>> {
    vec![Err(ProviderError::RateLimited {
        retry_after: Some(Duration::from_millis(5)),
        body: None,
    })]
}

#[test]
fn requeue_backoff_doubles_then_refuses() {
    let budget = Duration::from_secs(600);
    let waits: Vec<_> = (0..MAX_REQUEUES)
        .map(|attempts| requeue_backoff(attempts, Duration::ZERO, budget, None).unwrap())
        .collect();
    assert_eq!(waits, [3, 6, 12, 24, 48].map(Duration::from_secs));
    assert_eq!(
        requeue_backoff(MAX_REQUEUES, Duration::ZERO, budget, None),
        None
    );
    assert_eq!(requeue_backoff(0, budget, budget, None), None);
    assert_eq!(
        requeue_backoff(0, Duration::ZERO, budget, Some(120)),
        Some(Duration::from_secs(60)),
        "a provider hint raises the wait, capped"
    );
    assert_eq!(
        requeue_backoff(3, Duration::from_secs(590), budget, None),
        Some(Duration::from_secs(10)),
        "the budget clamps the wait"
    );
}

#[test]
fn a_rate_limited_swarm_child_is_requeued_and_completes() {
    let mut scripts = vec![swarm_turn(&[("call_s", swarm_task(&["a", "b"]))])];
    // The child's first run burns the loop's own retries, then the
    // engine requeues it once and the retry succeeds.
    for _ in 0..5 {
        scripts.push(rate_limited());
    }
    scripts.push(text_turn("b done"));
    scripts.push(text_turn("a retry done"));
    scripts.push(text_turn("parent done"));
    let mock = MockProvider::sequence(scripts);
    let h = harness(mock.clone());
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(swarm_setup(1, 60_000)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 4);
    h.engine.shutdown();

    let ended = outcomes(&events);
    assert!(
        matches!(
            &ended[0],
            RunOutcome::Failed {
                error: LoopError::RateLimited {
                    retry_after_secs: Some(_),
                    ..
                }
            }
        ),
        "{ended:?}"
    );
    assert_eq!(
        &ended[1..],
        [
            RunOutcome::Completed,
            RunOutcome::Completed,
            RunOutcome::Completed
        ]
    );
    let output = tool_output(&events, parent, "call_s");
    assert!(
        output
            .text
            .starts_with("completed: 2, failed: 0, cancelled: 0\n"),
        "{}",
        output.text
    );
    assert!(output.text.contains("a retry done"), "{}", output.text);
    assert!(!output.is_error);
    // Parent turn, five failed attempts, b once, a's retry, parent
    // turn.
    assert_eq!(mock.call_count(), 9);
}

#[test]
fn a_rate_limited_plain_agent_is_not_requeued() {
    let mut scripts = vec![agent_turn(&[("call_a", task("do it"))])];
    for _ in 0..5 {
        scripts.push(rate_limited());
    }
    scripts.push(text_turn("parent done"));
    let mock = MockProvider::sequence(scripts);
    let h = harness(mock.clone());
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 2);
    h.engine.shutdown();

    let [(child, call)] = &spawned(&events)[..] else {
        panic!("one child expected");
    };
    assert_eq!(call.0, "call_a");
    let child = *child;
    let child_outcome = &outcome_of(&events, child)[0];
    assert!(
        matches!(
            child_outcome,
            RunOutcome::Failed {
                error: LoopError::RateLimited { .. }
            }
        ),
        "{child_outcome:?}"
    );
    assert_eq!(outcome_of(&events, parent), [RunOutcome::Completed]);
    let output = tool_output(&events, parent, "call_a");
    assert!(output.is_error);
    assert!(output.text.contains("state=\"failed\""), "{}", output.text);
    assert_eq!(mock.call_count(), 7);
}

#[test]
fn cancelling_the_parent_mid_swarm_renders_the_fleet_cancelled() {
    let h = harness(MockProvider::sequence(vec![
        swarm_turn(&[("call_s", swarm_task(&["a", "b", "c"]))]),
        tool_turn("gate"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(swarm_setup(1, 60_000)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    wait_for(&h.events, is_tool_start_outside(parent));
    h.engine.send(Command::to(parent, CommandKind::Cancel));
    let events = until_runs_end(&h.events, 4);
    h.engine.shutdown();

    assert_eq!(outcomes(&events), vec![RunOutcome::Cancelled; 4]);
    let output = tool_output(&events, parent, "call_s");
    assert!(
        output
            .text
            .starts_with("completed: 0, failed: 0, cancelled: 3\n"),
        "{}",
        output.text
    );
}

/// One assistant turn with a `swarm` call and a `gate` call together.
fn mixed_turn() -> Vec<Result<ProviderEvent, ProviderError>> {
    let mut turn = vec![Ok(ProviderEvent::MessageStart)];
    for (name, call, input) in [
        ("swarm", "call_s", swarm_task(&["a", "b"])),
        ("gate", "call_g", serde_json::json!({})),
    ] {
        let id = ToolCallId::new(call);
        turn.push(Ok(ProviderEvent::ToolCallStart {
            id: id.clone(),
            name: name.into(),
        }));
        turn.push(Ok(ProviderEvent::ToolCallEnd { id, input }));
    }
    turn.push(Ok(ProviderEvent::MessageEnd {
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage::default(),
    }));
    turn
}

#[test]
fn a_swarm_call_beside_another_call_errors_the_swarm_only() {
    let h = harness(MockProvider::sequence(vec![
        mixed_turn(),
        text_turn("parent done"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(swarm_setup(1, 60_000)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    wait_for(&h.events, is_tool_start);
    h.release.send(()).unwrap();
    let events = until_runs_end(&h.events, 1);
    h.engine.shutdown();

    assert!(spawned(&events).is_empty(), "no swarm children");
    let swarm = tool_output(&events, parent, "call_s");
    assert!(swarm.is_error);
    assert!(
        swarm.text.contains("only tool call in the message"),
        "{}",
        swarm.text
    );
    assert_eq!(tool_output(&events, parent, "call_g").text, "released");
}

#[test]
fn a_swarm_and_an_agent_call_work_in_sequence() {
    let h = harness(MockProvider::sequence(vec![
        swarm_turn(&[("call_s", swarm_task(&["a", "b"]))]),
        text_turn("swarm reply a"),
        text_turn("swarm reply b"),
        agent_turn(&[("call_a", task("one agent"))]),
        text_turn("agent reply"),
        text_turn("parent done"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(swarm_setup(2, 60_000)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 4);
    h.engine.shutdown();

    let swarm = tool_output(&events, parent, "call_s");
    assert!(
        swarm
            .text
            .starts_with("completed: 2, failed: 0, cancelled: 0\n")
    );
    let agent = tool_output(&events, parent, "call_a");
    assert!(
        agent.text.starts_with(&format!(
            "<agent name=\"general\" session=\"{}\" state=\"completed\" model=\"mock/m\" \
             tools=\"0\" in=\"10\" out=\"2\" cache_read=\"0\" cache_write=\"0\" cost=\"0\" \
             ctx=\"12\" win=\"200000\" cost_status=\"incomplete\" run_ms=\"",
            spawned(&events).last().unwrap().0
        )),
        "{}",
        agent.text
    );
    assert!(agent.text.contains("\nagent reply\n</agent>"));
}

#[test]
fn a_swarm_resume_reprompts_children_from_their_files() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockProvider::sequence(vec![
        swarm_turn(&[("call_s1", swarm_task(&["a", "b"]))]),
        text_turn("child a one"),
        text_turn("child b one"),
        text_turn("parent done"),
    ]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let parent = SessionId::new();
    let (recorder, _) = recorder_in(dir.path(), parent);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        agents: Some(swarm_setup(1, 60_000)),
        ..h.spec(parent)
    });
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let first = until_runs_end(&h.events, 3);
    let children = spawned(&first);
    assert_eq!(children.len(), 2);

    let resume = serde_json::json!({
        "description": "a swarm",
        "resume": {
            (children[0].0.to_string()): "continue a",
            (children[1].0.to_string()): "continue b",
        },
    });
    mock.push_script(swarm_turn(&[("call_s2", resume)]));
    mock.push_script(text_turn("child a two"));
    mock.push_script(text_turn("child b two"));
    mock.push_script(text_turn("parent done again"));
    prompt(&h.engine, parent, "again", Delivery::Steer);
    let second = until_runs_end(&h.events, 3);
    h.engine.shutdown();

    let output = tool_output(&second, parent, "call_s2");
    assert!(
        output
            .text
            .starts_with("completed: 2, failed: 0, cancelled: 0\n"),
        "{}",
        output.text
    );
    assert!(output.text.contains("child a two"), "{}", output.text);
    assert!(output.text.contains("child b two"), "{}", output.text);
    assert!(
        output
            .text
            .contains(&format!("session=\"{}\"", children[0].0))
    );
    assert!(
        output
            .text
            .contains(&format!("session=\"{}\"", children[1].0))
    );
    assert!(output.text.contains("item=\"a\""));
    assert!(output.text.contains("item=\"b\""));
    assert!(!output.is_error);
    // The batch reaped both children, so the resume reopens each from
    // its session file and publishes a fresh spawn card, with the same
    // session id.
    let mut reopened: Vec<SessionId> = spawned(&second).into_iter().map(|(id, _)| id).collect();
    reopened.sort();
    let mut first_ids = vec![children[0].0, children[1].0];
    first_ids.sort();
    assert_eq!(reopened, first_ids, "resumed children keep their ids");
}

#[test]
fn a_swarm_resume_refuses_ids_that_are_not_swarm_children() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("look around"))]),
        text_turn("agent reply"),
        text_turn("parent done"),
    ]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let parent = SessionId::new();
    let (recorder, _) = recorder_in(dir.path(), parent);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        agents: Some(swarm_setup(1, 60_000)),
        ..h.spec(parent)
    });
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let first = until_runs_end(&h.events, 2);
    let (plain, _) = spawned(&first).remove(0);
    let resume = serde_json::json!({
        "description": "a swarm",
        "resume": {
            (plain.to_string()): "go on",
            (SessionId::new().to_string()): "go on too",
        },
    });
    mock.push_script(swarm_turn(&[("call_s", resume)]));
    mock.push_script(text_turn("done"));
    prompt(&h.engine, parent, "again", Delivery::Steer);
    let second = until_runs_end(&h.events, 1);
    h.engine.shutdown();

    let output = tool_output(&second, parent, "call_s");
    assert!(output.is_error);
    assert!(
        output.text.contains("is not a swarm child of this session"),
        "{}",
        output.text
    );
    assert!(spawned(&second).is_empty(), "nothing attached");
}

#[test]
fn a_resumed_parent_restores_its_swarm_children_from_their_files() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockProvider::sequence(vec![
        swarm_turn(&[("call_s1", swarm_task(&["a", "b"]))]),
        text_turn("child a one"),
        text_turn("child b one"),
        text_turn("parent done"),
    ]);
    let parent = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), parent);
    let children = {
        let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
        h.engine.open(SessionSpec {
            recorder: Some(recorder),
            agents: Some(swarm_setup(1, 60_000)),
            ..h.spec(parent)
        });
        prompt(&h.engine, parent, "go", Delivery::Steer);
        let first = until_runs_end(&h.events, 3);
        let children = spawned(&first);
        assert_eq!(children.len(), 2);
        h.engine.shutdown();
        children
    };

    // A new engine loads the parent's file: no child is hosted, so a
    // resume has to open them from disk.
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let fresh = SessionId::new();
    h.engine.open(SessionSpec {
        agents: Some(swarm_setup(1, 60_000)),
        ..h.spec(fresh)
    });
    h.engine.send(Command::to(
        fresh,
        CommandKind::LoadSession { path: path.clone() },
    ));
    let seen = wait_for(&h.events, is_session_changed);
    assert_eq!(seen.last().unwrap().session, parent);

    let resume = serde_json::json!({
        "description": "a swarm",
        "resume": {
            (children[0].0.to_string()): "continue a",
            (children[1].0.to_string()): "continue b",
        },
    });
    mock.push_script(swarm_turn(&[("call_s2", resume)]));
    mock.push_script(text_turn("resumed"));
    mock.push_script(text_turn("resumed"));
    mock.push_script(text_turn("parent done again"));
    prompt(&h.engine, parent, "again", Delivery::Steer);
    let second = until_runs_end(&h.events, 3);
    h.engine.shutdown();

    let resumed = spawned(&second);
    assert_eq!(resumed.len(), 2, "both children re-opened");
    assert!(resumed.iter().any(|(id, _)| *id == children[0].0));
    assert!(resumed.iter().any(|(id, _)| *id == children[1].0));
    let output = tool_output(&second, parent, "call_s2");
    assert!(
        output
            .text
            .starts_with("completed: 2, failed: 0, cancelled: 0\n"),
        "{}",
        output.text
    );
    assert_eq!(output.text.matches("resumed").count(), 2, "{}", output.text);

    let replay = kage_session::replay(&agent_file(dir.path(), children[0].0)).unwrap();
    let texts: Vec<String> = replay
        .history
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(texts.iter().any(|t| t == "continue a"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "resumed"), "{texts:?}");
}

#[test]
fn swarm_mode_injects_its_block_once_at_the_next_run() {
    let mock = MockProvider::sequence(vec![text_turn("ok"), text_turn("done")]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let parent = SessionId::new();
    h.open(parent, None);

    h.engine
        .send(Command::to(parent, CommandKind::SwarmMode { on: true }));
    h.engine
        .send(Command::to(parent, CommandKind::SwarmMode { on: true }));
    prompt(&h.engine, parent, "go", Delivery::Steer);
    until_runs_end(&h.events, 1);

    let requests = mock.requests();
    let history = &requests.last().unwrap().messages;
    let on = history
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .filter(|t| t.starts_with("[swarm mode on]"))
        .count();
    assert_eq!(on, 1, "injected once despite the repeated command");

    h.engine
        .send(Command::to(parent, CommandKind::SwarmMode { on: false }));
    prompt(&h.engine, parent, "more", Delivery::Steer);
    until_runs_end(&h.events, 1);

    let requests = mock.requests();
    let history = &requests.last().unwrap().messages;
    let texts: Vec<&str> = history
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts
            .iter()
            .filter(|t| t.starts_with("[swarm mode off]"))
            .count(),
        1
    );
    assert_eq!(
        requests[0]
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|c| match c {
                Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .filter(|t| t.starts_with("[swarm mode off]"))
            .count(),
        0,
        "the exit note only lands after the turn off"
    );
}

#[test]
fn swarm_mode_survives_a_restart_without_reinjecting_the_block() {
    let dir = tempfile::tempdir().unwrap();
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    let mock = MockProvider::sequence(vec![text_turn("done")]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    h.open(id, Some(recorder));
    h.engine
        .send(Command::to(id, CommandKind::SwarmMode { on: true }));
    prompt(&h.engine, id, "go", Delivery::Steer);
    until_runs_end(&h.events, 1);
    h.engine.shutdown();

    // A fresh engine loads the recorded session and finds the mode on.
    let mock = MockProvider::sequence(vec![text_turn("done again"), text_turn("done more")]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let fresh = SessionId::new();
    h.open(fresh, None);
    h.engine
        .send(Command::to(fresh, CommandKind::LoadSession { path }));
    let seen = wait_for(&h.events, is_session_changed);
    let loaded = seen.last().unwrap().session;

    // Toggling on again must not inject a second block.
    h.engine
        .send(Command::to(loaded, CommandKind::SwarmMode { on: true }));
    prompt(&h.engine, loaded, "more", Delivery::Steer);
    until_runs_end(&h.events, 1);
    let count_on = |req: &kage_provider::StreamRequest| {
        req.messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|c| match c {
                Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .filter(|t| t.starts_with("[swarm mode on]"))
            .count()
    };
    let requests = mock.requests();
    assert_eq!(count_on(requests.last().unwrap()), 1);

    // The restored flag is on, so turning it off does inject the note.
    h.engine
        .send(Command::to(loaded, CommandKind::SwarmMode { on: false }));
    prompt(&h.engine, loaded, "even more", Delivery::Steer);
    until_runs_end(&h.events, 1);
    let requests = mock.requests();
    let off = requests
        .last()
        .unwrap()
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .filter(|t| t.starts_with("[swarm mode off]"))
        .count();
    assert_eq!(off, 1, "the restored mode must be on, so off injects");
}

/// One assistant turn that calls `send_message` once.
fn send_message_turn(
    id: &str,
    to: &str,
    message: &str,
) -> Vec<Result<ProviderEvent, ProviderError>> {
    vec![
        Ok(ProviderEvent::MessageStart),
        Ok(ProviderEvent::ToolCallStart {
            id: ToolCallId::new(id),
            name: "send_message".into(),
        }),
        Ok(ProviderEvent::ToolCallEnd {
            id: ToolCallId::new(id),
            input: serde_json::json!({"to": to, "message": message}),
        }),
        Ok(ProviderEvent::MessageEnd {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        }),
    ]
}

#[test]
fn a_child_messages_its_busy_parent_at_its_next_turn() {
    let mock = MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("watch the build"))]),
        send_message_turn("call_m", "parent", "found the bug"),
        text_turn("child done"),
        text_turn("parent done"),
    ]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 2);
    h.engine.shutdown();

    let child = spawned(&events).first().unwrap().0;
    let ack = tool_output(&events, child, "call_m");
    assert!(!ack.is_error, "{}", ack.text);
    assert!(ack.text.contains("next turn boundary"), "{}", ack.text);

    let requests = mock.requests();
    let last = requests.last().unwrap().messages.clone();
    let mail = AgentMail {
        from: "general".into(),
        session: child,
        body: "found the bug".into(),
    };
    assert!(
        last.iter()
            .flat_map(|m| &m.content)
            .any(|c| matches!(c, Content::Text { text } if *text == mail.to_text())),
        "{last:?}"
    );
    assert_eq!(outcome_of(&events, parent), [RunOutcome::Completed]);
}

#[test]
fn a_message_to_a_missing_target_or_parent_is_refused() {
    let h = harness(MockProvider::sequence(vec![
        send_message_turn("call_m1", "parent", "anyone there?"),
        send_message_turn("call_m2", &SessionId::new().to_string(), "hello?"),
        text_turn("done"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    h.engine.shutdown();

    let orphan = tool_output(&events, parent, "call_m1");
    assert!(orphan.is_error);
    assert!(orphan.text.contains("has no parent"), "{}", orphan.text);
    let stranger = tool_output(&events, parent, "call_m2");
    assert!(stranger.is_error);
    assert!(
        stranger
            .text
            .contains("is not an agent of this conversation"),
        "{}",
        stranger.text
    );
}

/// A swarm task whose children start from the parent's snapshot.
fn forked_swarm_task(items: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "description": "a swarm",
        "prompt_template": "handle {{item}}",
        "items": items,
        "fork": true,
    })
}

#[test]
fn a_forked_swarm_child_starts_from_the_parent_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::sequence(vec![
        swarm_turn(&[("call_s", forked_swarm_task(&["a", "b"]))]),
        text_turn("child a one"),
        text_turn("child b one"),
        text_turn("parent done"),
    ]));
    let parent = SessionId::new();
    let (recorder, _) = recorder_in(dir.path(), parent);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        agents: Some(swarm_setup(1, 60_000)),
        ..h.spec(parent)
    });
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 3);
    h.engine.shutdown();

    let output = tool_output(&events, parent, "call_s");
    assert!(
        output
            .text
            .starts_with("completed: 2, failed: 0, cancelled: 0\n"),
        "{}",
        output.text
    );
    let children = spawned(&events);
    assert_eq!(children.len(), 2);
    for ((child, _call), (item, reply)) in children
        .iter()
        .zip([("a", "child a one"), ("b", "child b one")])
    {
        let path = agent_file(dir.path(), child);
        let replay = kage_session::replay(&path).unwrap();
        assert_eq!(replay.header.parent_session, Some(parent));
        let texts: Vec<String> = replay
            .history
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|c| match c {
                Content::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(texts.first().map(String::as_str), Some("go"), "{texts:?}");
        let notice = texts
            .iter()
            .position(|t| t.contains("snapshot inherited from the session that forked you"));
        let task = texts.iter().position(|t| t == &format!("handle {item}"));
        assert!(notice.is_some(), "{texts:?}");
        assert!(task.is_some(), "{texts:?}");
        assert!(notice.unwrap() < task.unwrap(), "{texts:?}");
        assert!(texts.contains(&reply.to_owned()), "{texts:?}");
        let entries: Vec<kage_session::SessionEntry> = kage_session::SessionReader::iter(&path)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(entries.iter().any(|e| matches!(
            e,
            kage_session::SessionEntry::Custom(c)
                if c.kind == kage_session::list::AGENT_ENTRY_KIND
        )));
    }
}

#[test]
fn a_fork_refuses_when_the_parent_is_not_recorded() {
    let h = harness(MockProvider::sequence(vec![
        swarm_turn(&[("call_s", forked_swarm_task(&["a", "b"]))]),
        text_turn("done"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(swarm_setup(1, 60_000)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    h.engine.shutdown();

    let output = tool_output(&events, parent, "call_s");
    assert!(output.is_error);
    assert!(output.text.contains("cannot fork"), "{}", output.text);
    assert!(output.text.contains("not recorded"), "{}", output.text);
    assert!(spawned(&events).is_empty(), "nothing spawned");
}

#[test]
fn print_mode_text_names_agents_and_how_they_ended() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[
            ("call_a", task("look")),
            (
                "call_b",
                serde_json::json!({"agent": "explore", "description": "map it", "prompt": "p"}),
            ),
        ]),
        text_turn("child reply"),
        vec![Err(ProviderError::Auth("bad key".into()))],
        text_turn("parent done"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 3);

    let mut text = Vec::new();
    for envelope in &events {
        crate::cli_loop_run::print_envelope(&mut text, envelope, parent, false);
    }
    let text = String::from_utf8(text).unwrap();
    let name = |call: &ToolCallId| {
        if call.0 == "call_a" {
            "general"
        } else {
            "explore"
        }
    };
    let children = spawned(&events);
    let (first, second) = (name(&children[0].1), name(&children[1].1));
    let (ends, last) = text
        .strip_prefix("\n[agent general: a task]\n\n[agent explore: map it]\n")
        .and_then(|rest| rest.rsplit_once('\n'))
        .unwrap_or_else(|| panic!("{text}"));
    assert_eq!(last, "parent done");
    let mut ends: Vec<&str> = ends.lines().collect();
    ends.sort_unstable();
    let mut expected = [
        format!("[agent {first} completed]"),
        format!("[agent {second} failed] authentication failed: bad key"),
    ];
    expected.sort_unstable();
    assert_eq!(ends, expected, "{text}");
}

/// An in-process MCP server with tool `t`, resource `test://doc` whose
/// text is `doc body`, and prompt `greet(name)`. Reading any other URI
/// fails with `resource not found`.
pub(super) fn mcp_connection() -> Arc<kage_mcp::McpConnection> {
    use kage_jsonrpc::{Inbound, RpcError};
    use serde_json::json;

    let (cli_r, srv_w) = std::io::pipe().unwrap();
    let (srv_r, cli_w) = std::io::pipe().unwrap();
    let (cli_peer, cli_in, _c) = kage_jsonrpc::connect(std::io::BufReader::new(cli_r), cli_w);
    let (srv_peer, srv_in, _s) = kage_jsonrpc::connect(std::io::BufReader::new(srv_r), srv_w);
    std::thread::spawn(move || {
        for msg in srv_in {
            let Inbound::Request { id, method, params } = msg else {
                continue;
            };
            let outcome = match method.as_str() {
                "initialize" => Ok(json!({
                    "protocolVersion": kage_mcp::PROTOCOL_VERSION,
                    "capabilities": { "tools": {}, "resources": {}, "prompts": {} },
                })),
                "tools/list" => Ok(json!({ "tools": [{ "name": "t", "inputSchema": {} }] })),
                "resources/list" => Ok(json!({
                    "resources": [{ "uri": "test://doc", "name": "Doc", "mimeType": "text/plain" }],
                })),
                "resources/templates/list" => Ok(json!({ "resourceTemplates": [] })),
                "prompts/list" => Ok(json!({
                    "prompts": [{ "name": "greet", "arguments": [{ "name": "name", "required": true }] }],
                })),
                "prompts/get" => Ok(json!({ "messages": [{
                    "role": "user",
                    "content": { "type": "text", "text": format!("Hello, {}", params["arguments"]["name"].as_str().unwrap()) },
                }] })),
                "resources/read" if params["uri"] == "test://doc" => Ok(json!({
                    "contents": [{ "uri": "test://doc", "mimeType": "text/plain", "text": "doc body" }],
                })),
                "resources/read" => Err(RpcError::new(-32002, "resource not found")),
                other => Err(RpcError::method_not_found(other)),
            };
            let _ = srv_peer.respond(&id, outcome);
        }
    });
    let conn = kage_mcp::McpConnection::initialize("srv", cli_peer, cli_in, &[], None).unwrap();
    Arc::new(conn)
}

const BROKEN_COMMAND: &str = "definitely-not-a-real-binary-xyz";

/// A manager with `broken`, a server that cannot spawn, and the live
/// server `srv`, whose tools are registered into `tools`.
fn mcp_manager(tools: &mut ToolRegistry) -> McpManager {
    let cfg: kage_core::config::McpConfig = serde_json::from_value(serde_json::json!({
        "servers": { "broken": { "command": BROKEN_COMMAND } },
    }))
    .unwrap();
    let (mut mcp, _errors) = McpManager::spawn_all(&cfg, Vec::new(), None);
    mcp.adopt("srv", mcp_connection());
    assert!(mcp.register_into(tools).is_empty());
    mcp
}

impl Harness {
    fn open_mcp(&self, id: SessionId, recorder: Option<Recorder>) {
        let mut tools = self.tools.clone();
        let mcp = mcp_manager(&mut tools);
        self.engine.open(SessionSpec {
            recorder,
            tools,
            mcp: Some(mcp),
            ..self.spec(id)
        });
    }
}

fn mcp_snapshots(events: &[Envelope]) -> Vec<Vec<kage_core::protocol::McpServerInfo>> {
    host_events(events)
        .into_iter()
        .filter_map(|e| match e {
            HostEvent::McpServers { servers } => Some(servers.clone()),
            _ => None,
        })
        .collect()
}

fn is_mcp_servers(envelope: &Envelope) -> bool {
    matches!(envelope.event, Event::Host(HostEvent::McpServers { .. }))
}

fn first_user_content(events: &[Envelope]) -> Option<Vec<Content>> {
    events.iter().find_map(|e| match &e.event {
        Event::Loop(LoopEvent::MessageAppended { message }) if message.role == Role::User => {
            Some(message.content.clone())
        }
        _ => None,
    })
}

fn text(text: &str) -> Content {
    Content::Text { text: text.into() }
}

#[test]
fn opening_publishes_the_mcp_catalog() {
    use kage_core::protocol::McpServerStatus;

    let h = harness(MockProvider::replaying(text_turn("ok")));
    let (plain, id) = (SessionId::new(), SessionId::new());
    h.open(plain, None);
    h.open_mcp(id, None);
    let events = wait_for(&h.events, |e| e.session == id && is_mcp_servers(e));
    let (plain_events, events): (Vec<Envelope>, Vec<Envelope>) =
        events.into_iter().partition(|e| e.session == plain);
    assert_eq!(mcp_snapshots(&plain_events), [Vec::new()]);

    let servers = mcp_snapshots(&events).remove(0);
    let names: Vec<&str> = servers.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["broken", "srv"]);
    assert!(
        matches!(&servers[0].status, McpServerStatus::Failed { error } if error.contains(BROKEN_COMMAND))
    );
    assert_eq!(servers[1].status, McpServerStatus::Connected);
    assert_eq!(servers[1].tools, 1);
    assert_eq!(servers[1].resources[0].uri, "test://doc");
    assert_eq!(servers[1].prompts[0].name, "greet");

    h.engine.send(Command::to(id, CommandKind::Compact));
    let events = until_runs_end(&h.events, 1);
    assert!(
        mcp_snapshots(&events).is_empty(),
        "an unchanged catalog is not republished"
    );
}

#[test]
fn an_mcp_refresh_reapplies_the_permission_gate() {
    let h = harness(MockProvider::sequence(vec![
        tool_turn("srv__t"),
        text_turn("done"),
    ]));
    let id = SessionId::new();
    let mut tools = h.tools.clone();
    let mcp = mcp_manager(&mut tools);
    let gate = PermissionGate::new(toml::from_str("[mcp]\nsrv = \"deny\"\n").unwrap());
    h.engine.open(SessionSpec {
        recorder: None,
        tools,
        mcp: Some(mcp),
        gate,
        ..h.spec(id)
    });
    prompt(&h.engine, id, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    let output = events.iter().find_map(|envelope| match &envelope.event {
        Event::Loop(LoopEvent::ToolCallEnd { output, .. }) => Some(output.clone()),
        _ => None,
    });
    let output = output.expect("the tool call must finish");
    assert!(output.is_error, "{}", output.text);
    assert!(
        output
            .text
            .contains("permission denied by [permissions.mcp] srv"),
        "{}",
        output.text
    );
}

#[test]
fn a_mention_is_expanded_recorded_and_sent() {
    let dir = tempfile::tempdir().unwrap();
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    let mock = MockProvider::replaying(text_turn("ok"));
    let h = harness(mock.clone());
    h.open_mcp(id, Some(recorder));
    let typed = "what is in @srv:test://doc.";
    prompt(&h.engine, id, typed, Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    h.engine.shutdown();

    assert_eq!(outcomes(&events), [RunOutcome::Completed]);
    let expected = vec![
        text(typed),
        text(&kage_core::resource_block::render(
            "test://doc",
            Some("srv"),
            Some("text/plain"),
            "doc body",
        )),
    ];
    assert_eq!(first_user_content(&events), Some(expected.clone()));
    assert_eq!(mock.last_request().unwrap().messages[0].content, expected);
    let replay = kage_session::replay(&path).unwrap();
    assert_eq!(replay.history[0].content, expected);
}

#[test]
fn a_prompt_command_runs_the_mcp_prompt() {
    let mock = MockProvider::replaying(text_turn("ok"));
    let h = harness(mock.clone());
    let id = SessionId::new();
    h.open_mcp(id, None);
    prompt(&h.engine, id, "/srv:greet Ada Lovelace", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);

    assert_eq!(outcomes(&events), [RunOutcome::Completed]);
    // The expansion keeps the typed text after the prompt messages, so
    // the model sees both the greeting and the original words.
    assert_eq!(
        mock.last_request().unwrap().messages[0].content,
        [text("Hello, Ada Lovelace"), text("Ada Lovelace")]
    );
}

#[test]
fn a_failing_read_fails_the_run_and_leaves_history_alone() {
    let dir = tempfile::tempdir().unwrap();
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    let mock = MockProvider::replaying(text_turn("ok"));
    let h = harness(mock.clone());
    h.open_mcp(id, Some(recorder));
    prompt(&h.engine, id, "read @srv:test://missing", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    h.engine.shutdown();

    let message = "mcp srv: read test://missing: resource not found".to_owned();
    assert!(notices(&events).contains(&message));
    assert_eq!(
        outcomes(&events),
        [RunOutcome::Failed {
            error: LoopError::Other { message }
        }]
    );
    assert_eq!(first_user_content(&events), None);
    assert_eq!(mock.call_count(), 0);
    assert!(kage_session::replay(&path).unwrap().history.is_empty());
}

fn restart(engine: &Engine, id: SessionId, server: &str) {
    engine.send(Command::to(
        id,
        CommandKind::RestartMcp {
            server: server.into(),
        },
    ));
}

fn restart_notices(events: &[Envelope]) -> Vec<String> {
    notices(events)
        .into_iter()
        .filter(|n| n.starts_with("mcp restart"))
        .collect()
}

#[test]
fn restart_while_idle_republishes_the_catalog() {
    use kage_core::protocol::McpServerStatus;

    let h = harness(MockProvider::replaying(text_turn("ok")));
    let id = SessionId::new();
    h.open_mcp(id, None);
    wait_for(&h.events, is_mcp_servers);

    restart(&h.engine, id, "broken");
    let events = wait_for(&h.events, is_mcp_servers);
    let notices = restart_notices(&events);
    assert_eq!(notices.len(), 1);
    assert!(
        notices[0].starts_with(&format!("mcp restart `broken`: spawn `{BROKEN_COMMAND}`")),
        "{notices:?}"
    );
    let servers = mcp_snapshots(&events).remove(0);
    assert!(matches!(servers[0].status, McpServerStatus::Failed { .. }));
    assert_eq!(servers[1].status, McpServerStatus::Connected);

    restart(&h.engine, id, "ghost");
    let events = wait_for(&h.events, is_mcp_servers);
    assert_eq!(
        restart_notices(&events),
        ["mcp restart `ghost`: no mcp server named `ghost`"]
    );
}

#[test]
fn a_prompt_during_an_idle_restart_runs_after_it() {
    let mock = MockProvider::replaying(text_turn("ok"));
    let h = harness(mock.clone());
    let id = SessionId::new();
    h.open_mcp(id, None);
    wait_for(&h.events, is_mcp_servers);

    restart(&h.engine, id, "broken");
    prompt(&h.engine, id, "@srv:test://doc", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);

    assert_eq!(outcomes(&events), [RunOutcome::Completed]);
    let republished = events.iter().position(is_mcp_servers).unwrap();
    let started = events
        .iter()
        .position(|e| matches!(e.event, Event::Host(HostEvent::RunStarted)))
        .unwrap();
    assert!(republished < started);
    assert_eq!(mock.last_request().unwrap().messages[0].content.len(), 2);
}

/// A manager whose servers are configured but not started, as the TUI
/// hands them over so its UI is up before MCP connects.
fn deferred_mcp_manager() -> McpManager {
    let cfg: kage_core::config::McpConfig = serde_json::from_value(serde_json::json!({
        "servers": { "broken": { "command": BROKEN_COMMAND } },
    }))
    .unwrap();
    McpManager::unstarted(
        &cfg,
        Vec::new(),
        None,
        None,
        kage_core::environment::Environment::inherit(),
    )
}

#[test]
fn deferred_mcp_servers_start_after_open() {
    use kage_core::protocol::McpServerStatus;

    let h = harness(MockProvider::replaying(text_turn("ok")));
    let id = SessionId::new();
    h.engine.open(SessionSpec {
        tools: h.tools.clone(),
        mcp: Some(deferred_mcp_manager()),
        ..h.spec(id)
    });

    // Opening publishes the catalog with the server still starting.
    let events = wait_for(&h.events, |e| e.session == id && is_mcp_servers(e));
    let servers = mcp_snapshots(&events).remove(0);
    assert_eq!(servers[0].name, "broken");
    assert_eq!(servers[0].status, McpServerStatus::Starting);
    assert_eq!(servers[0].tools, 0);

    // The worker starts it off the dispatcher, fails, and the catalog
    // flips to failed.
    let events = wait_for(&h.events, |e| {
        e.session == id
            && matches!(
                &e.event,
                Event::Host(HostEvent::McpServers { servers })
                    if matches!(servers[0].status, McpServerStatus::Failed { .. })
            )
    });
    let started: Vec<String> = notices(&events)
        .into_iter()
        .filter(|n| n.starts_with("mcp `broken`"))
        .collect();
    assert_eq!(started.len(), 1, "{started:?}");

    // The session came back idle, so a prompt runs.
    prompt(&h.engine, id, "hi", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    assert_eq!(outcomes(&events), [RunOutcome::Completed]);
}

#[test]
fn restart_while_running_waits_for_the_next_run() {
    let h = harness(MockProvider::sequence(vec![
        tool_turn("gate"),
        text_turn("done"),
        text_turn("again"),
    ]));
    let id = SessionId::new();
    h.open_mcp(id, None);
    prompt(&h.engine, id, "go", Delivery::Steer);
    wait_for(&h.events, is_tool_start);

    restart(&h.engine, id, "broken");
    h.engine.send(Command::to(
        id,
        CommandKind::SetThinking {
            level: Some(ThinkingLevel::High),
        },
    ));
    let mut events = wait_for(&h.events, |e| {
        state_of(e).is_some_and(|s| s.thinking == Some(ThinkingLevel::High))
    });
    h.release.send(()).unwrap();
    events.extend(until_runs_end(&h.events, 1));
    assert!(restart_notices(&events).is_empty());
    assert!(mcp_snapshots(&events).is_empty());

    prompt(&h.engine, id, "again", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    assert_eq!(restart_notices(&events).len(), 1);
    assert_eq!(mcp_snapshots(&events).len(), 1);
    assert_eq!(outcomes(&events), [RunOutcome::Completed]);
}

#[test]
fn sampling_revocation_is_observed_while_the_session_is_busy() {
    let h = harness(MockProvider::sequence(vec![
        tool_turn("gate"),
        text_turn("done"),
    ]));
    let id = SessionId::new();
    let config = kage_core::config::McpConfig {
        allow_sampling: true,
        ..Default::default()
    };
    let manager = McpManager::unstarted(
        &config,
        Vec::new(),
        None,
        None,
        kage_core::environment::Environment::inherit(),
    );
    let policy = manager.sampling_policy();
    h.engine.open(SessionSpec {
        mcp: Some(manager),
        ..h.spec(id)
    });
    prompt(&h.engine, id, "go", Delivery::Steer);
    wait_for(&h.events, is_tool_start);
    assert!(policy.is_allowed());

    h.engine
        .commander()
        .sync_mcp(id, kage_core::config::McpConfig::default());
    h.engine.send(Command::to(
        id,
        CommandKind::SetThinking {
            level: Some(ThinkingLevel::High),
        },
    ));
    let events = wait_for(&h.events, |e| {
        state_of(e).is_some_and(|s| s.thinking == Some(ThinkingLevel::High))
    });
    assert!(
        !policy.is_allowed(),
        "revocation must not wait for the active turn"
    );
    assert!(mcp_snapshots(&events).is_empty(), "maintenance still waits");
    h.release.send(()).unwrap();
    assert_eq!(
        outcomes(&until_runs_end(&h.events, 1)),
        [RunOutcome::Completed]
    );
}

#[test]
fn switching_sessions_publishes_the_mcp_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    h.open_mcp(id, Some(recorder));
    prompt(&h.engine, id, "hi", Delivery::Steer);
    until_runs_end(&h.events, 1);

    let switch = |from: SessionId, kind: CommandKind| {
        h.engine.send(Command::to(from, kind));
        let events = wait_for(&h.events, is_mcp_servers);
        let changed = events.iter().rfind(|e| is_session_changed(e)).unwrap();
        let catalog = events.last().unwrap();
        assert_eq!(catalog.session, changed.session);
        let names: Vec<String> = mcp_snapshots(&events)
            .remove(0)
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, ["broken", "srv"]);
        catalog.session
    };
    let cloned = switch(id, CommandKind::Clone);
    let fresh = switch(cloned, CommandKind::NewSession);
    assert_eq!(switch(fresh, CommandKind::LoadSession { path }), id);
}

/// A mock provider that declares one model's thinking and inputs, like
/// a custom provider from config.
#[derive(Debug)]
struct Declared {
    mock: MockProvider,
    model: kage_provider::ProviderModel,
}

impl kage_provider::Provider for Declared {
    fn metadata(&self) -> &kage_provider::ProviderMetadata {
        self.mock.metadata()
    }

    fn stream(
        &self,
        req: kage_provider::StreamRequest,
        cancel: &CancelFlag,
    ) -> Result<kage_provider::EventStream, ProviderError> {
        self.mock.stream(req, cancel)
    }

    fn models(&self) -> Vec<kage_provider::ProviderModel> {
        vec![self.model.clone()]
    }
}

fn windowed(mock: MockProvider, context: u64) -> ProviderRegistry {
    let declared = Declared {
        mock,
        model: kage_provider::ProviderModel {
            id: "m".into(),
            context: Some(context),
            ..kage_provider::ProviderModel::default()
        },
    };
    ProviderRegistry::new().with(Arc::new(declared))
}

fn window_of(event: &Envelope) -> Option<u64> {
    match &event.event {
        Event::Host(HostEvent::UsageUpdated { usage }) => Some(usage.context_window),
        _ => None,
    }
}

#[test]
fn a_model_switch_refreshes_the_context_window() {
    let h = harness_on(windowed(MockProvider::replaying(text_turn("ok")), 500_000));
    let id = SessionId::new();
    h.open(id, None);

    set_model(&h.engine, id, "mock/other");
    set_model(&h.engine, id, "mock/m");
    wait_for(&h.events, |e| window_of(e) == Some(500_000));
}

#[test]
fn a_loaded_session_reports_its_own_model_window() {
    let dir = tempfile::tempdir().unwrap();
    let first = harness_on(windowed(MockProvider::replaying(text_turn("ok")), 500_000));
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    first.open(id, Some(recorder));
    first.engine.shutdown();

    let h = harness_on(windowed(MockProvider::replaying(text_turn("ok")), 500_000));
    let fresh = SessionId::new();
    h.open(fresh, None);
    set_model(&h.engine, fresh, "mock/other");
    wait_for(&h.events, |e| window_of(e).is_some());
    h.engine
        .send(Command::to(fresh, CommandKind::LoadSession { path }));
    let seen = wait_for(&h.events, is_session_changed);
    let loaded = seen.last().unwrap().session;
    let seen = wait_for(&h.events, |e| e.session == loaded && window_of(e).is_some());
    assert_eq!(window_of(seen.last().unwrap()), Some(500_000));
}

#[test]
fn thinking_fits_the_model_and_images_skip_text_only_models() {
    use kage_core::{Effort, Efforts, Modalities, Modality, Reasoning};
    let mock = MockProvider::replaying(text_turn("ok"));
    let reasoning = Reasoning::Effort {
        efforts: Efforts::of(&[Effort::Low, Effort::Medium]),
        toggle: false,
    };
    let declared = Declared {
        mock: mock.clone(),
        model: kage_provider::ProviderModel {
            id: "m".into(),
            reasoning,
            input: Modalities::of(&[Modality::Text]),
            ..kage_provider::ProviderModel::default()
        },
    };
    let h = harness_on(ProviderRegistry::new().with(Arc::new(declared)));
    let id = SessionId::new();
    h.open(id, None);
    let seen = wait_for(&h.events, |e| state_of(e).is_some());
    let state = seen.iter().find_map(state_of).unwrap();
    assert_eq!(state.thinking, None);
    assert_eq!(state.thinking_effective, Some(ThinkingLevel::Medium));
    assert_eq!(
        state.thinking_levels,
        [ThinkingLevel::Low, ThinkingLevel::Medium]
    );

    h.engine.send(Command::to(
        id,
        CommandKind::Prompt {
            content: vec![
                Content::Text {
                    text: "look".into(),
                },
                Content::Image {
                    source: kage_core::MediaSource::Base64 {
                        data: "AA==".into(),
                    },
                    mime: "image/png".into(),
                },
            ],
            delivery: Delivery::Steer,
        },
    ));
    let events = until_runs_end(&h.events, 1);
    assert!(
        notices(&events)
            .iter()
            .any(|n| n.contains("does not accept images")),
        "{:?}",
        notices(&events)
    );
    let request = mock.last_request().unwrap();
    assert_eq!(request.level, Some(ThinkingLevel::Medium));
    assert_eq!(request.reasoning, reasoning);
    let sent = &request.messages.last().unwrap().content;
    assert!(sent.iter().all(|c| !matches!(c, Content::Image { .. })));
}

#[test]
fn run_cost_and_snapshot_use_the_actual_scoped_model_price() {
    let declared = Declared {
        mock: MockProvider::replaying(text_turn("ok")),
        model: kage_provider::ProviderModel {
            id: "scoped/model".into(),
            cost: Some(kage_core::ModelCost {
                input: 100.0,
                output: 1000.0,
                cache_read: None,
                cache_write: None,
            }),
            ..kage_provider::ProviderModel::default()
        },
    };
    let h = harness_on(ProviderRegistry::new().with(Arc::new(declared)));
    let dir = tempfile::tempdir().unwrap();
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    let mut spec = h.spec(id);
    spec.model = "mock/scoped/model".into();
    spec.cx.model = "scoped/model".into();
    spec.recorder = Some(recorder);
    h.engine.open(spec);
    prompt(&h.engine, id, "hi", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    h.engine.shutdown();
    let usage = events
        .iter()
        .rev()
        .find_map(|e| match &e.event {
            Event::Host(HostEvent::UsageUpdated { usage }) => Some(*usage),
            _ => None,
        })
        .unwrap();
    assert!((usage.cost - 0.003).abs() < 1e-12);
    assert_eq!(usage.cost_status, kage_core::CostStatus::Recorded);
    let entries = kage_session::SessionReader::iter(&path)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let snapshot = entries
        .iter()
        .find_map(|entry| match entry {
            kage_session::SessionEntry::Custom(custom) => {
                kage_session::UsageCost::from_custom(custom).unwrap()
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(snapshot.model, "mock/scoped/model");
    assert_eq!(snapshot.amount, Some(usage.cost));
    let replay = kage_session::replay(&path).unwrap();
    assert_cost(replay.accounting.cost, usage.cost);
    let repriced = ProviderRegistry::new().with(Arc::new(Declared {
        mock: MockProvider::replaying(text_turn("unused")),
        model: kage_provider::ProviderModel {
            id: "scoped/model".into(),
            cost: Some(kage_core::ModelCost {
                input: 9999.0,
                output: 9999.0,
                cache_read: None,
                cache_write: None,
            }),
            ..kage_provider::ProviderModel::default()
        },
    }));
    assert_cost(
        super::usage_from_replay(&replay, &repriced).cost,
        usage.cost,
    );
    assert_cost(
        super::usage_from_replay(&replay, &ProviderRegistry::new()).cost,
        usage.cost,
    );
}

#[test]
fn a_cache_rate_fallback_is_marked_estimated_only_when_it_is_used() {
    let cases: [(Option<f64>, u32, kage_core::CostStatus); 3] = [
        (None, 5, kage_core::CostStatus::Estimated),
        (Some(10.0), 5, kage_core::CostStatus::Recorded),
        (None, 0, kage_core::CostStatus::Recorded),
    ];
    for (cache_read_rate, cache_read_tokens, expected) in cases {
        let declared = Declared {
            mock: MockProvider::replaying(vec![
                Ok(ProviderEvent::MessageStart),
                Ok(ProviderEvent::TextDelta { delta: "ok".into() }),
                Ok(ProviderEvent::MessageEnd {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input: 10,
                        output: 2,
                        cache_read: u64::from(cache_read_tokens),
                        cache_write: 0,
                    },
                }),
            ]),
            model: kage_provider::ProviderModel {
                id: "scoped/model".into(),
                cost: Some(kage_core::ModelCost {
                    input: 100.0,
                    output: 1000.0,
                    cache_read: cache_read_rate,
                    cache_write: Some(200.0),
                }),
                ..kage_provider::ProviderModel::default()
            },
        };
        let h = harness_on(ProviderRegistry::new().with(Arc::new(declared)));
        let id = SessionId::new();
        let mut spec = h.spec(id);
        spec.model = "mock/scoped/model".into();
        spec.cx.model = "scoped/model".into();
        h.engine.open(spec);
        prompt(&h.engine, id, "hi", Delivery::Steer);
        let events = until_runs_end(&h.events, 1);
        h.engine.shutdown();
        let usage = events
            .iter()
            .rev()
            .find_map(|e| match &e.event {
                Event::Host(HostEvent::UsageUpdated { usage }) => Some(*usage),
                _ => None,
            })
            .unwrap();
        let cache_rate = cache_read_rate.unwrap_or(100.0);
        let expected_cost =
            (10.0 * 100.0 + 2.0 * 1000.0 + f64::from(cache_read_tokens) * cache_rate) / 1_000_000.0;
        assert!(
            (usage.cost - expected_cost).abs() < 1e-12,
            "{cache_read_rate:?}/{cache_read_tokens}: {usage:?}"
        );
        assert_eq!(
            usage.cost_status, expected,
            "{cache_read_rate:?}/{cache_read_tokens}"
        );
    }
}

#[test]
fn loading_cloning_rewinding_and_forking_restore_selected_costs() {
    let h = harness_on(priced_mock(MockProvider::replaying(text_turn("answer"))));
    let dir = tempfile::tempdir().unwrap();
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    h.open(id, Some(recorder));
    for text in ["first", "second", "third"] {
        prompt(&h.engine, id, text, Delivery::Queue);
        until_runs_end(&h.events, 1);
    }
    let switch = |from, kind| {
        h.engine.send(Command::to(from, kind));
        let events = wait_for(&h.events, is_mcp_servers);
        let changed = events
            .iter()
            .find_map(|event| match &event.event {
                Event::Host(HostEvent::SessionChanged { .. }) => Some(event.session),
                _ => None,
            })
            .unwrap();
        let usage = events
            .iter()
            .rev()
            .find_map(|event| match &event.event {
                Event::Host(HostEvent::UsageUpdated { usage }) => Some(*usage),
                _ => None,
            })
            .unwrap();
        (changed, usage)
    };
    let (fresh, empty) = switch(id, CommandKind::NewSession);
    assert_cost(empty.cost, 0.0);
    let (loaded, restored) = switch(fresh, CommandKind::LoadSession { path: path.clone() });
    assert_eq!(loaded, id);
    assert_cost(restored.cost, 0.009);
    assert_eq!(restored.cost_status, kage_core::CostStatus::Recorded);
    let (cloned, copied) = switch(id, CommandKind::Clone);
    assert_cost(copied.cost, restored.cost);
    assert_eq!(copied.cost_status, restored.cost_status);
    h.engine.send(Command::to(cloned, CommandKind::Undo));
    let events = wait_for(&h.events, |event| {
        matches!(event.event, Event::Host(HostEvent::Undone { .. }))
    });
    let rewound = events
        .iter()
        .rev()
        .find_map(|event| match &event.event {
            Event::Host(HostEvent::UsageUpdated { usage }) => Some(*usage),
            _ => None,
        })
        .unwrap();
    assert_cost(rewound.cost, 0.006);
    assert_eq!(rewound.total.input, 20);
    let (_, forked) = switch(
        cloned,
        CommandKind::Fork {
            at: None,
            switch: true,
        },
    );
    assert_cost(forked.cost, rewound.cost);
    assert_eq!(forked.total, rewound.total);
    assert_eq!(forked.cost_status, kage_core::CostStatus::Recorded);
    assert_cost(kage_session::replay(&path).unwrap().accounting.cost, 0.009);
}

#[test]
fn restored_recorded_cost_adds_only_the_new_live_attempt_price() {
    let dir = tempfile::tempdir().unwrap();
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    let first = harness_on(priced_mock(MockProvider::replaying(text_turn("old"))));
    first.open(id, Some(recorder));
    prompt(&first.engine, id, "first", Delivery::Queue);
    until_runs_end(&first.events, 1);
    first.engine.shutdown();

    let registry = ProviderRegistry::new().with(Arc::new(Declared {
        mock: MockProvider::replaying(text_turn("new")),
        model: kage_provider::ProviderModel {
            id: "m".into(),
            cost: Some(kage_core::ModelCost {
                input: 200.0,
                output: 2000.0,
                cache_read: None,
                cache_write: None,
            }),
            ..kage_provider::ProviderModel::default()
        },
    }));
    let replay = kage_session::replay(&path).unwrap();
    let restored = super::usage_from_replay(&replay, &registry);
    assert!((restored.cost - 0.003).abs() < 1e-12);
    assert_eq!(restored.cost_status, kage_core::CostStatus::Recorded);
    let second = harness_on(registry);
    let mut spec = second.spec(id);
    spec.cx.history = replay.history;
    spec.cx.budget.current_context = restored.context_used;
    spec.initial_usage = Some(restored);
    spec.recorder = Some(Recorder::new(SessionWriter::open(&path).unwrap(), None));
    second.engine.open(spec);
    prompt(&second.engine, id, "second", Delivery::Queue);
    let events = until_runs_end(&second.events, 1);
    second.engine.shutdown();
    let usage = host_events(&events)
        .into_iter()
        .rev()
        .find_map(|event| match event {
            HostEvent::UsageUpdated { usage } => Some(*usage),
            _ => None,
        })
        .unwrap();
    assert_eq!(usage.total.input, 20);
    assert_eq!(usage.total.output, 4);
    assert_cost(usage.cost, restored.cost + 0.006);
    assert_eq!(usage.cost_status, kage_core::CostStatus::Recorded);
    let replay = kage_session::replay(&path).unwrap();
    assert_cost(replay.accounting.cost, usage.cost);
    assert_eq!(replay.accounting.cost_status, usage.cost_status);
    assert_cost(
        super::usage_from_replay(&replay, &ProviderRegistry::new()).cost,
        usage.cost,
    );
}

#[test]
fn live_pricing_preserves_restored_cost_confidence() {
    for status in [
        kage_core::CostStatus::Estimated,
        kage_core::CostStatus::Incomplete,
    ] {
        let h = harness_on(priced_mock(MockProvider::replaying(text_turn("ok"))));
        let id = SessionId::new();
        let mut spec = h.spec(id);
        spec.initial_usage = Some(kage_core::protocol::Usage {
            cost: 1.25,
            cost_status: status,
            ..kage_core::protocol::Usage::default()
        });
        h.engine.open(spec);
        prompt(&h.engine, id, "hi", Delivery::Queue);
        let events = until_runs_end(&h.events, 1);
        h.engine.shutdown();
        let usage = host_events(&events)
            .into_iter()
            .rev()
            .find_map(|event| match event {
                HostEvent::UsageUpdated { usage } => Some(*usage),
                _ => None,
            })
            .unwrap();
        assert_cost(usage.cost, 1.25 + 0.003);
        assert_eq!(usage.cost_status, status);
    }
}

#[test]
fn live_free_and_unknown_prices_remain_distinct_after_replay() {
    for price in [
        None,
        Some(kage_core::ModelCost {
            input: 0.0,
            output: 0.0,
            cache_read: None,
            cache_write: None,
        }),
    ] {
        let registry = ProviderRegistry::new().with(Arc::new(Declared {
            mock: MockProvider::replaying(text_turn("ok")),
            model: kage_provider::ProviderModel {
                id: "m".into(),
                cost: price,
                ..kage_provider::ProviderModel::default()
            },
        }));
        let h = harness_on(registry);
        let dir = tempfile::tempdir().unwrap();
        let id = SessionId::new();
        let (recorder, path) = recorder_in(dir.path(), id);
        h.open(id, Some(recorder));
        prompt(&h.engine, id, "hi", Delivery::Queue);
        let events = until_runs_end(&h.events, 1);
        h.engine.shutdown();
        let usage = host_events(&events)
            .into_iter()
            .rev()
            .find_map(|event| match event {
                HostEvent::UsageUpdated { usage } => Some(*usage),
                _ => None,
            })
            .unwrap();
        let status = if price.is_some() {
            kage_core::CostStatus::Recorded
        } else {
            kage_core::CostStatus::Incomplete
        };
        assert_cost(usage.cost, 0.0);
        assert_eq!(usage.cost_status, status);
        let replay = kage_session::replay(&path).unwrap();
        assert_eq!(replay.accounting.cost_status, status);
        assert!(replay.accounting.legacy_usage.is_empty());
        let restored = super::usage_from_replay(
            &replay,
            &priced_mock(MockProvider::replaying(text_turn("unused"))),
        );
        assert_cost(restored.cost, 0.0);
        assert_eq!(restored.cost_status, status);
    }
}

#[test]
fn invalid_live_cost_is_saved_as_explicitly_unknown() {
    for rate in [f64::NAN, f64::INFINITY, f64::MAX, -1.0] {
        let registry = ProviderRegistry::new().with(Arc::new(Declared {
            mock: MockProvider::replaying(text_turn("ok")),
            model: kage_provider::ProviderModel {
                id: "m".into(),
                cost: Some(kage_core::ModelCost {
                    input: rate,
                    output: rate,
                    cache_read: None,
                    cache_write: None,
                }),
                ..kage_provider::ProviderModel::default()
            },
        }));
        let h = harness_on(registry);
        let dir = tempfile::tempdir().unwrap();
        let id = SessionId::new();
        let (recorder, path) = recorder_in(dir.path(), id);
        h.open(id, Some(recorder));
        prompt(&h.engine, id, "hi", Delivery::Queue);
        let events = until_runs_end(&h.events, 1);
        h.engine.shutdown();
        assert_eq!(outcomes(&events), [RunOutcome::Completed]);
        let usage = host_events(&events)
            .into_iter()
            .rev()
            .find_map(|event| match event {
                HostEvent::UsageUpdated { usage } => Some(*usage),
                _ => None,
            })
            .unwrap();
        assert_cost(usage.cost, 0.0);
        assert_eq!(usage.cost_status, kage_core::CostStatus::Incomplete);
        let replay = kage_session::replay(&path).unwrap();
        assert_cost(replay.accounting.cost, 0.0);
        assert_eq!(
            replay.accounting.cost_status,
            kage_core::CostStatus::Incomplete
        );
        assert!(replay.accounting.legacy_usage.is_empty());
    }
}

fn reasoning_only_turn(usage: TokenUsage, stop_reason: StopReason) -> Script {
    vec![
        Ok(ProviderEvent::MessageStart),
        Ok(ProviderEvent::ThinkingDelta {
            delta: "I should answer the question".into(),
        }),
        Ok(ProviderEvent::MessageEnd { stop_reason, usage }),
    ]
}

fn priced_mock(mock: MockProvider) -> ProviderRegistry {
    ProviderRegistry::new().with(Arc::new(Declared {
        mock,
        model: kage_provider::ProviderModel {
            id: "m".into(),
            cost: Some(kage_core::ModelCost {
                input: 100.0,
                output: 1000.0,
                cache_read: Some(10.0),
                cache_write: Some(200.0),
            }),
            ..kage_provider::ProviderModel::default()
        },
    }))
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one run verifies live pricing, durable costs, and replay together"
)]
fn rejected_usage_is_priced_recorded_and_replayed_before_a_valid_response() {
    let rejected = TokenUsage {
        input: 7,
        output: 3,
        cache_read: 11,
        cache_write: 13,
    };
    let mock = MockProvider::sequence(vec![
        reasoning_only_turn(rejected, StopReason::EndTurn),
        text_turn("visible answer"),
    ]);
    let h = harness_on(priced_mock(mock.clone()));
    let dir = tempfile::tempdir().unwrap();
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    let mut spec = h.spec(id);
    spec.recorder = Some(recorder);
    spec.cx.budget.current_context = 57;
    spec.loop_cfg.max_provider_retries = 1;
    h.engine.open(spec);
    prompt(&h.engine, id, "hi", Delivery::Queue);
    let events = until_runs_end(&h.events, 1);
    h.engine.shutdown();

    assert_eq!(mock.call_count(), 2);
    assert_eq!(outcomes(&events), [RunOutcome::Completed]);
    let usage: Vec<_> = host_events(&events)
        .into_iter()
        .filter_map(|event| match event {
            HostEvent::UsageUpdated { usage } if usage.total.output > 0 => Some(*usage),
            _ => None,
        })
        .collect();
    assert_eq!(usage.len(), 2);
    assert_eq!(usage[0].total, rejected);
    assert_eq!(usage[0].context_used, 57);
    assert!((usage[0].cost - 0.00641).abs() < 1e-12);
    assert_eq!(
        usage[1].total,
        TokenUsage {
            input: 17,
            output: 5,
            cache_read: 11,
            cache_write: 13,
        }
    );
    assert_eq!(usage[1].context_used, 12);
    assert!(!usage[1].context_estimated);
    assert!((usage[1].cost - 0.00941).abs() < 1e-12);
    assert_eq!(usage[1].cost_status, kage_core::CostStatus::Recorded);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.event, Event::Loop(LoopEvent::MessageEnd { .. })))
            .count(),
        1
    );
    let replay = kage_session::replay(&path).unwrap();
    assert_eq!(replay.history.len(), 2);
    assert_eq!(
        crate::cli_loop_run::first_user_text(&replay.history[1]),
        "visible answer"
    );
    assert_eq!(replay.usage_total.input, 17);
    assert_eq!(replay.usage_total.output, 5);
    assert_eq!(replay.usage_total.cache_read, 11);
    assert_eq!(replay.usage_total.cache_write, 13);
    assert_eq!(replay.usage_total.last_context, 12);
    assert_cost(replay.accounting.cost, usage[1].cost);
    assert_eq!(
        replay.accounting.cost_status,
        kage_core::CostStatus::Recorded
    );
    assert!(replay.accounting.legacy_usage.is_empty());
    assert_cost(
        super::usage_from_replay(&replay, &ProviderRegistry::new()).cost,
        usage[1].cost,
    );
    let entries: Vec<_> = kage_session::SessionReader::iter(&path)
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry,
                kage_session::SessionEntry::Custom(custom)
                    if kage_session::RejectedUsage::from_custom(custom).unwrap().is_some()
            ))
            .count(),
        1
    );
    let recorded_usage = entries.iter().find_map(|entry| match entry {
        kage_session::SessionEntry::Message(message) if message.message.role == Role::Assistant => {
            message.usage
        }
        _ => None,
    });
    assert_eq!(
        recorded_usage,
        Some(TokenUsage {
            input: 10,
            output: 2,
            ..TokenUsage::default()
        })
    );
    assert!(
        mock.requests()[1]
            .messages
            .iter()
            .all(|message| message.role != Role::Assistant)
    );
}

#[test]
fn final_rejected_usage_is_durable_without_an_assistant_message() {
    for (retries, stop_reason, attempts) in [
        (0, StopReason::EndTurn, 1_u8),
        (1, StopReason::EndTurn, 2),
        (1, StopReason::MaxTokens, 1),
    ] {
        let rejected = TokenUsage {
            input: 7,
            output: 3,
            cache_read: 11,
            cache_write: 13,
        };
        let mock = MockProvider::replaying(reasoning_only_turn(rejected, stop_reason));
        let h = harness_on(priced_mock(mock.clone()));
        let dir = tempfile::tempdir().unwrap();
        let id = SessionId::new();
        let (recorder, path) = recorder_in(dir.path(), id);
        let mut spec = h.spec(id);
        spec.recorder = Some(recorder);
        spec.cx.budget.current_context = 57;
        spec.loop_cfg.max_provider_retries = retries;
        h.engine.open(spec);
        prompt(&h.engine, id, "hi", Delivery::Queue);
        let events = until_runs_end(&h.events, 1);
        h.engine.shutdown();

        assert_eq!(
            mock.call_count(),
            usize::from(attempts),
            "{stop_reason:?}, retries={retries}"
        );
        assert!(matches!(
            outcomes(&events).as_slice(),
            [RunOutcome::Failed { .. }]
        ));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.event, Event::Loop(LoopEvent::MessageEnd { .. })))
        );
        let usage: Vec<_> = host_events(&events)
            .into_iter()
            .filter_map(|event| match event {
                HostEvent::UsageUpdated { usage } if usage.total.output > 0 => Some(*usage),
                _ => None,
            })
            .collect();
        assert_eq!(usage.len(), usize::from(attempts));
        let final_usage = usage.last().unwrap();
        assert_eq!(
            final_usage.total,
            TokenUsage {
                input: rejected.input * u64::from(attempts),
                output: rejected.output * u64::from(attempts),
                cache_read: rejected.cache_read * u64::from(attempts),
                cache_write: rejected.cache_write * u64::from(attempts),
            }
        );
        assert_eq!(final_usage.context_used, 57);
        assert!(!final_usage.context_estimated);
        assert!((final_usage.cost - 0.00641 * f64::from(attempts)).abs() < 1e-12);
        let replay = kage_session::replay(&path).unwrap();
        assert_eq!(replay.history.len(), 1);
        assert_eq!(replay.history[0].role, Role::User);
        assert_eq!(replay.usage_total.input, final_usage.total.input);
        assert_eq!(replay.usage_total.output, final_usage.total.output);
        assert_eq!(replay.usage_total.cache_read, final_usage.total.cache_read);
        assert_eq!(
            replay.usage_total.cache_write,
            final_usage.total.cache_write
        );
        assert_eq!(replay.usage_total.last_context, 0);
        assert_cost(replay.accounting.cost, final_usage.cost);
        assert_eq!(
            replay.accounting.cost_status,
            kage_core::CostStatus::Recorded
        );
        assert!(replay.accounting.legacy_usage.is_empty());
        assert_cost(
            super::usage_from_replay(&replay, &ProviderRegistry::new()).cost,
            final_usage.cost,
        );
        let entries: Vec<_> = kage_session::SessionReader::iter(&path)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(entries.len(), 2 + 2 * usize::from(attempts));
        assert!(matches!(
            entries.last(),
            Some(kage_session::SessionEntry::Custom(_))
        ));
    }
}

/// A tool of a given risk that reports it ran.
#[derive(Debug)]
struct Stub {
    name: &'static str,
    risk: kage_core::Risk,
}

impl Tool for Stub {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &'static str {
        "a stub"
    }
    fn schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn risk(&self) -> kage_core::Risk {
        self.risk
    }
    fn execute(
        &self,
        _input: serde_json::Value,
        _cx: &ToolContext<'_>,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput {
            text: format!("ran {}", self.name),
            ..ToolOutput::default()
        })
    }
}

fn plan_turn(plan: &str) -> Vec<Result<ProviderEvent, ProviderError>> {
    let id = ToolCallId::new("call_plan");
    vec![
        Ok(ProviderEvent::MessageStart),
        Ok(ProviderEvent::ToolCallStart {
            id: id.clone(),
            name: EXIT_PLAN_TOOL.into(),
        }),
        Ok(ProviderEvent::ToolCallEnd {
            id,
            input: serde_json::json!({ "plan": plan }),
        }),
        Ok(ProviderEvent::MessageEnd {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        }),
    ]
}

/// Open `id` with a write stub and a command stub next to the harness
/// tools, and turn plan mode on.
fn open_planning(h: &Harness, id: SessionId, recorder: Option<Recorder>) {
    let mut tools = h.tools.clone();
    tools.register(Arc::new(Stub {
        name: "write_stub",
        risk: kage_core::Risk::Write,
    }));
    tools.register(Arc::new(Stub {
        name: "exec_stub",
        risk: kage_core::Risk::Exec,
    }));
    h.engine.open(SessionSpec {
        recorder,
        tools,
        ..h.spec(id)
    });
    h.engine
        .send(Command::to(id, CommandKind::PlanMode { on: true }));
}

fn tool_outputs(events: &[Envelope]) -> Vec<ToolOutput> {
    events
        .iter()
        .filter_map(|e| match &e.event {
            Event::Loop(LoopEvent::ToolCallEnd { output, .. }) => Some(output.clone()),
            _ => None,
        })
        .collect()
}

fn last_plan_state(events: &[Envelope]) -> Option<bool> {
    host_events(events).into_iter().rev().find_map(|e| match e {
        HostEvent::StateChanged { state } => Some(state.plan),
        _ => None,
    })
}

fn texts_starting(req: &kage_provider::StreamRequest, prefix: &str) -> usize {
    req.messages
        .iter()
        .flat_map(|m| &m.content)
        .filter(|c| matches!(c, Content::Text { text } if text.starts_with(prefix)))
        .count()
}

#[test]
fn plan_mode_refuses_writes_and_asks_before_commands() {
    let mock = MockProvider::sequence(vec![
        tool_turn("write_stub"),
        tool_turn("exec_stub"),
        tool_turn("gate"),
        text_turn("done"),
    ]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let id = SessionId::new();
    open_planning(&h, id, None);
    h.engine.send(Command::to(
        id,
        CommandKind::SetPermissionMode {
            mode: Some(PermissionAction::Allow),
        },
    ));
    h.engine
        .send(Command::to(id, CommandKind::PlanMode { on: true }));
    prompt(&h.engine, id, "plan it", Delivery::Steer);

    let seen = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::PermissionRequested { .. }))
    });
    let asked = host_events(&seen).into_iter().find_map(|e| match e {
        HostEvent::PermissionRequested {
            request_id, tool, ..
        } => Some((*request_id, tool.clone())),
        _ => None,
    });
    let (request_id, tool) = asked.unwrap();
    assert_eq!(tool, "exec_stub", "commands ask even in allow mode");
    h.engine.send(Command::to(
        id,
        CommandKind::ResolvePermission {
            request_id,
            decision: PermissionDecision::AllowOnce,
        },
    ));
    h.release.send(()).unwrap();
    let mut events = seen;
    events.extend(until_runs_end(&h.events, 1));

    let outputs = tool_outputs(&events);
    assert!(outputs[0].is_error);
    assert!(
        outputs[0].text.contains("plan mode is on"),
        "{}",
        outputs[0].text
    );
    assert_eq!(outputs[1].text, "ran exec_stub");
    assert_eq!(outputs[2].text, "released", "read tools follow the rules");
    assert_eq!(last_plan_state(&events), Some(true));

    let requests = mock.requests();
    assert_eq!(
        texts_starting(&requests[0], "[plan mode on]"),
        1,
        "injected once"
    );
    assert!(
        requests[0].tools.iter().any(|t| t.name == EXIT_PLAN_TOOL),
        "exit_plan is offered in plan mode"
    );
}

#[test]
fn an_approved_plan_turns_plan_mode_off_and_the_run_goes_on() {
    let mock = MockProvider::sequence(vec![
        plan_turn("# Fix\n\n1. Edit a.rs"),
        tool_turn("write_stub"),
        text_turn("built"),
    ]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let id = SessionId::new();
    open_planning(&h, id, None);
    prompt(&h.engine, id, "plan it", Delivery::Steer);

    let seen = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::PermissionRequested { .. }))
    });
    let (request_id, tool, input) = host_events(&seen)
        .into_iter()
        .find_map(|e| match e {
            HostEvent::PermissionRequested {
                request_id,
                tool,
                input,
                ..
            } => Some((*request_id, tool.clone(), input.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(tool, EXIT_PLAN_TOOL);
    assert_eq!(input["plan"], "# Fix\n\n1. Edit a.rs");
    // An allow for the session must not outlive this one review.
    h.engine.send(Command::to(
        id,
        CommandKind::ResolvePermission {
            request_id,
            decision: PermissionDecision::AllowSession,
        },
    ));
    let mut events = seen;
    events.extend(until_runs_end(&h.events, 1));

    let outputs = tool_outputs(&events);
    assert!(outputs[0].text.contains("approved"), "{}", outputs[0].text);
    assert_eq!(
        outputs[1].text, "ran write_stub",
        "writes run once approved"
    );
    assert_eq!(outputs.len(), 2);
    assert_eq!(last_plan_state(&events), Some(false));
    assert!(
        notices(&events)
            .iter()
            .any(|n| n == "plan approved; plan mode off"),
        "{:?}",
        notices(&events)
    );
    assert_eq!(mock.requests().len(), 3);
}

#[test]
fn a_plan_that_is_not_approved_ends_the_run_and_keeps_plan_mode() {
    let mock = MockProvider::sequence(vec![plan_turn("# Fix"), text_turn("never")]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let id = SessionId::new();
    open_planning(&h, id, None);
    prompt(&h.engine, id, "plan it", Delivery::Steer);

    let (request_id, _) = permission_request(&h.events);
    h.engine.send(Command::to(
        id,
        CommandKind::ResolvePermission {
            request_id,
            decision: PermissionDecision::Deny,
        },
    ));
    let events = until_runs_end(&h.events, 1);

    let outputs = tool_outputs(&events);
    assert!(outputs[0].is_error);
    assert!(
        outputs[0].text.contains("did not approve"),
        "{}",
        outputs[0].text
    );
    assert_eq!(mock.requests().len(), 1, "the run ends at the refusal");
    assert!(matches!(outcomes(&events)[..], [RunOutcome::Completed]));

    h.engine
        .send(Command::to(id, CommandKind::PlanMode { on: false }));
    let seen = wait_for(
        &h.events,
        |e| matches!(&e.event, Event::Host(HostEvent::Notice { text, .. }) if text == "plan mode off"),
    );
    assert_eq!(last_plan_state(&seen), Some(false));
}

#[test]
fn plan_mode_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), id);
    let h = harness(MockProvider::sequence(vec![text_turn("ok")]));
    open_planning(&h, id, Some(recorder));
    prompt(&h.engine, id, "go", Delivery::Steer);
    until_runs_end(&h.events, 1);
    h.engine.shutdown();

    let h = harness(MockProvider::sequence(vec![]));
    let fresh = SessionId::new();
    h.open(fresh, None);
    h.engine
        .send(Command::to(fresh, CommandKind::LoadSession { path }));
    let seen = wait_for(
        &h.events,
        |e| matches!(&e.event, Event::Host(HostEvent::StateChanged { state }) if state.plan),
    );
    assert_eq!(last_plan_state(&seen), Some(true));
}

#[test]
fn finishing_a_swarm_child_reaps_it() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::sequence(vec![
        swarm_turn(&[("call_s", swarm_task(&["a", "b"]))]),
        text_turn("a reply"),
        text_turn("b reply"),
        text_turn("parent done"),
    ]));
    let (recorder, _) = recorder_in(dir.path(), SessionId::new());
    let parent = h.open_parent(
        Some(recorder),
        PermissionGate::new(PermissionsConfig::default()),
        Some(swarm_setup(2, 60_000)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 3);
    let children: Vec<SessionId> = spawned(&events).into_iter().map(|(id, _)| id).collect();
    assert_eq!(children.len(), 2);

    let hosted = h.engine.hosted_sessions();
    assert!(
        hosted.iter().any(|(id, _)| *id == parent),
        "the parent stays hosted"
    );
    for child in &children {
        assert!(
            !hosted.iter().any(|(id, _)| id == child),
            "child {child} should be reaped"
        );
        // The transcript survives in the session file the reaped child
        // was writing.
        let entries: Vec<kage_session::SessionEntry> =
            kage_session::SessionReader::iter(agent_file(dir.path(), child))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
        assert!(
            entries
                .iter()
                .any(|e| matches!(e, kage_session::SessionEntry::Message(_)))
        );
    }
    h.engine.shutdown();
}

#[test]
fn a_reaped_swarm_child_resumes_from_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockProvider::sequence(vec![
        swarm_turn(&[("call_s", swarm_task(&["a", "b"]))]),
        text_turn("a reply"),
        text_turn("b reply"),
        text_turn("parent done"),
        text_turn("resumed reply"),
    ]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let parent = SessionId::new();
    let (recorder, _) = recorder_in(dir.path(), parent);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        agents: Some(swarm_setup(1, 60_000)),
        ..h.spec(parent)
    });
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 3);
    let (child, _) = spawned(&events)[0].clone();
    assert!(
        !h.engine
            .hosted_sessions()
            .iter()
            .any(|(id, _)| *id == child)
    );

    // Re-prompt the reaped child the way a second swarm call would.
    let (reply, reply_rx) = crossbeam_channel::bounded(1);
    let _ = h.engine.commander.0.send(Input::Attach(Box::new(Attach {
        parent,
        id: child,
        agent: "general".into(),
        description: "a swarm".into(),
        tool_call_id: ToolCallId::new("call_r"),
        prompt: "continue".into(),
        reply,
        swarm: None,
    })));

    // The file path publishes a fresh spawn card; the hosted path does
    // not.
    let reopened = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::AgentSpawned { .. })) && e.session == child
    });
    assert!(matches!(
        &reopened.last().unwrap().event,
        Event::Host(HostEvent::AgentSpawned { parent: p, .. }) if *p == parent
    ));
    let output = reply_rx.recv_timeout(WAIT).expect("no reply");
    assert!(!output.is_error, "{}", output.text);
    assert!(output.text.contains("resumed reply"), "{}", output.text);
    let request = mock.last_request().unwrap();
    let texts: Vec<String> = request
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(texts.last().map(String::as_str), Some("continue"));
    assert_eq!(texts.len(), 3, "the recorded history came back: {texts:?}");
    assert!(
        !h.engine
            .hosted_sessions()
            .iter()
            .any(|(id, _)| *id == child)
    );
    h.engine.shutdown();
}

#[test]
fn a_run_ending_mid_ask_resolves_the_pending_ask() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("ask"))]),
        tool_turn("gate"),
    ]));
    let parent = h.open_parent(None, ask_for_gate(), Some(agent_setup(1, 1)));
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let child = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::PermissionRequested { .. }))
    })
    .last()
    .unwrap()
    .session;
    h.engine.send(Command::to(parent, CommandKind::Cancel));
    let mut events = until_runs_end(&h.events, 2);
    // The denial is published after the child's RunEnded, sometimes
    // after the parent's too, so drain until it shows up.
    let count = |events: &[Envelope]| {
        events
            .iter()
            .filter(|e| {
                e.session == child
                    && matches!(e.event, Event::Host(HostEvent::PermissionResolved { .. }))
            })
            .count()
    };
    while count(&events) == 0 {
        let envelope = h.events.recv_timeout(WAIT).expect("engine stalled");
        events.push(envelope);
    }
    assert_eq!(count(&events), 1, "the ask is denied once, unprompted");
    h.engine.shutdown();
}

#[test]
fn a_queued_fork_child_loads_its_snapshot_at_its_first_run() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::sequence(vec![
        swarm_turn(&[("call_s", forked_swarm_task(&["a", "b"]))]),
        tool_turn("gate"),
        text_turn("child a one"),
        text_turn("child b one"),
        text_turn("parent done"),
    ]));
    let parent = SessionId::new();
    let (recorder, _) = recorder_in(dir.path(), parent);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        agents: Some(swarm_setup(1, 60_000)),
        ..h.spec(parent)
    });
    prompt(&h.engine, parent, "go", Delivery::Steer);
    // Child "a" runs and blocks in the gate tool, so child "b" stays
    // queued behind the running limit. Child ids come from everything
    // seen so far, since b's spawn card may land before or after a's
    // tool call.
    let mut seen = wait_for(&h.events, |e| is_tool_start(e) && e.session != parent);
    let a = seen.last().unwrap().session;
    let b = loop {
        if let Some(b) = spawned(&seen)
            .into_iter()
            .map(|(id, _)| id)
            .find(|id| *id != a)
        {
            break b;
        }
        let more = wait_for(&h.events, |e| {
            matches!(e.event, Event::Host(HostEvent::AgentSpawned { .. }))
        });
        seen.extend(more);
    };
    let hosted = h.engine.hosted_sessions();
    assert_eq!(
        hosted.iter().find(|(id, _)| *id == b),
        Some(&(b, Some(0))),
        "a queued fork child holds no snapshot"
    );
    h.release.send(()).unwrap();

    let events = until_runs_end(&h.events, 3);
    h.engine.shutdown();
    let output = tool_output(&events, parent, "call_s");
    assert!(
        output
            .text
            .starts_with("completed: 2, failed: 0, cancelled: 0\n"),
        "{}",
        output.text
    );
    // The snapshot was there when the queued child's first prompt
    // ran: the prompt chains onto the fork notice.
    let prompt_of_b = events
        .iter()
        .find_map(|e| match &e.event {
            Event::Loop(LoopEvent::MessageAppended { message })
                if e.session == b && message.role == Role::User =>
            {
                Some(message.parent.is_some())
            }
            _ => None,
        })
        .expect("child b appended its prompt");
    assert!(prompt_of_b, "the snapshot loaded before the first prompt");
}

#[test]
fn an_image_only_prompt_to_a_text_only_model_ends_the_run_at_once() {
    use kage_core::{Modalities, Modality};
    let declared = Declared {
        mock: MockProvider::replaying(text_turn("ok")),
        model: kage_provider::ProviderModel {
            id: "m".into(),
            input: Modalities::of(&[Modality::Text]),
            ..kage_provider::ProviderModel::default()
        },
    };
    let h = harness_on(ProviderRegistry::new().with(Arc::new(declared)));
    let id = SessionId::new();
    h.open(id, None);
    h.engine.send(Command::to(
        id,
        CommandKind::Prompt {
            content: vec![Content::Image {
                source: kage_core::MediaSource::Base64 {
                    data: "AA==".into(),
                },
                mime: "image/png".into(),
            }],
            delivery: Delivery::Steer,
        },
    ));
    let events = until_runs_end(&h.events, 1);

    assert_eq!(
        notices(&events),
        ["mock/m does not accept images; nothing to send"]
    );
    let ends: Vec<RunOutcome> = events
        .iter()
        .filter_map(|e| match &e.event {
            Event::Host(HostEvent::RunEnded { outcome }) => Some(outcome.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        ends,
        [RunOutcome::Failed {
            error: LoopError::InvalidPrompt {
                message: "mock/m does not accept images; nothing to send".into(),
            },
        }]
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.event, Event::Host(HostEvent::RunStarted))),
        "no run started: {events:?}"
    );

    prompt(&h.engine, id, "plain text", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    assert_eq!(outcomes(&events), [RunOutcome::Completed]);
    h.engine.shutdown();
}

#[test]
fn an_unsubscribed_subscriber_receives_nothing_more() {
    let h = harness(MockProvider::replaying(text_turn("ok")));
    let id = SessionId::new();
    h.open(id, None);
    wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::McpServers { .. }))
    });

    let (tx, other) = channel();
    let subscription = h.engine.subscribe(Box::new(move |envelope| {
        let _ = tx.send(envelope.clone());
    }));
    h.engine.unsubscribe(subscription);

    prompt(&h.engine, id, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    assert_eq!(outcomes(&events), [RunOutcome::Completed]);
    assert!(
        other.try_recv().is_err(),
        "the unsubscribed subscriber stayed quiet"
    );
    h.engine.shutdown();
}

#[test]
fn hold_events_delays_a_publish_from_another_thread_until_it_returns() {
    let h = harness(MockProvider::replaying(text_turn("ok")));
    let id = SessionId::new();
    h.open(id, None);
    wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::McpServers { .. }))
    });

    let (acked, acked_rx) = channel();
    let held_bus = Arc::clone(&h.engine.bus);
    let held = h.engine.hold_events(move || {
        let bus = Arc::clone(&held_bus);
        let publisher_thread = std::thread::spawn(move || {
            bus.publish(
                id,
                HostEvent::Notice {
                    level: NoticeLevel::Info,
                    text: "held back".into(),
                    transient: false,
                },
            );
            let _ = acked.send(());
        });
        // The publish cannot finish while this closure holds the bus
        // lock, so the ack waits for hold_events to return.
        let waited = acked_rx.recv_timeout(Duration::from_millis(100)).is_err();
        (publisher_thread, waited)
    });
    let (publisher_thread, waited) = held;
    assert!(waited, "the publish landed while the bus lock was held");
    publisher_thread.join().unwrap();
    let seen = wait_for(
        &h.events,
        |e| matches!(&e.event, Event::Host(HostEvent::Notice { text, .. }) if text == "held back"),
    );
    assert_eq!(seen.last().unwrap().session, id);
    h.engine.shutdown();
}

#[test]
fn close_drops_an_idle_session_and_its_idle_agents() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("work"))]),
        text_turn("child reply"),
        text_turn("parent done"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 2);
    let (child, _) = spawned(&events)[0].clone();
    assert_eq!(h.engine.hosted_sessions().len(), 2);

    h.engine.send(Command::to(parent, CommandKind::Close));
    prompt(&h.engine, child, "gone?", Delivery::Steer);
    let unknown = wait_for(&h.events, |e| {
        is_notice(e) && notices(std::slice::from_ref(e))[0].starts_with("unknown session")
    });
    assert_eq!(unknown.last().unwrap().session, child);
    assert!(h.engine.hosted_sessions().is_empty());
    h.engine.shutdown();
}

#[test]
fn closing_an_idle_parent_records_a_waiting_background_childs_cancelled_report() {
    let (h, _main, _agents) = split_harness(
        vec![
            agent_turn(&[
                ("call_a", background_task("first")),
                ("call_b", background_task("second")),
            ]),
            text_turn("parent done"),
        ],
        vec![tool_turn("gate")],
    );
    let setup = AgentSetup {
        max_running: 1,
        ..background_setup(Background::Wake)
    };
    let dir = tempfile::tempdir().unwrap();
    let parent = SessionId::new();
    let (recorder, path) = recorder_in(dir.path(), parent);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        agents: Some(setup),
        ..h.spec(parent)
    });
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let mut events = wait_for(&h.events, run_ended_on(parent));
    if spawned(&events).len() < 2 {
        events.extend(wait_for(&h.events, |event| {
            matches!(event.event, Event::Host(HostEvent::AgentSpawned { .. }))
        }));
    }
    let children = spawned(&events);
    assert_eq!(children.len(), 2, "{events:#?}");
    let waiting = children[1].0;

    h.engine.send(Command::to(parent, CommandKind::Close));
    let cancelled = wait_for(&h.events, |event| {
        event.session == waiting
            && matches!(
                event.event,
                Event::Host(HostEvent::RunEnded {
                    outcome: RunOutcome::Cancelled,
                })
            )
    });
    assert_eq!(
        outcome_of(&cancelled, waiting),
        [RunOutcome::Cancelled],
        "the waiting child is explicitly cancelled before its parent goes"
    );
    h.engine.shutdown();

    let replay = kage_session::replay(&path).unwrap();
    let reports: Vec<AgentReport> = replay
        .timeline
        .iter()
        .filter_map(|item| match item {
            kage_core::protocol::TimelineItem::Message(message) if message.role == Role::User => {
                Some(AgentReport::all_in(&crate::cli_loop_run::first_user_text(
                    message,
                )))
            }
            _ => None,
        })
        .flatten()
        .collect();
    assert!(
        reports
            .iter()
            .any(|report| report.session == waiting && report.state == ReportState::Cancelled),
        "the waiting child's cancelled report is recorded: {reports:?}"
    );
}

#[test]
fn close_during_a_run_warns_and_keeps_the_session() {
    let h = harness(MockProvider::replaying(tool_turn("gate")));
    let id = SessionId::new();
    h.open(id, None);
    prompt(&h.engine, id, "go", Delivery::Steer);
    wait_for(&h.events, is_tool_start);

    h.engine.send(Command::to(id, CommandKind::Close));
    let refused = wait_for(&h.events, is_notice);
    assert_eq!(
        notices(&refused),
        ["close: wait for the current run to finish or cancel it"]
    );

    h.engine.send(Command::to(id, CommandKind::Cancel));
    let events = until_runs_end(&h.events, 1);
    assert_eq!(outcomes(&events), [RunOutcome::Cancelled]);
    assert!(
        h.engine
            .hosted_sessions()
            .iter()
            .any(|(hosted, _)| *hosted == id),
        "the session stayed hosted"
    );
    h.engine.shutdown();
}

#[test]
fn an_agent_without_delegation_tools_in_its_list_cannot_delegate() {
    let mock = MockProvider::sequence(vec![
        agent_turn(&[(
            "call_a",
            serde_json::json!({"agent": "explore", "description": "d", "prompt": "look"}),
        )]),
        text_turn("found it"),
        text_turn("parent done"),
    ]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(2, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    until_runs_end(&h.events, 2);
    h.engine.shutdown();

    let names = |at: usize| -> Vec<String> {
        mock.requests()[at]
            .tools
            .iter()
            .map(|t| t.name.clone())
            .collect()
    };
    for tool in ["agent", "swarm", "send_message"] {
        assert!(
            names(0).iter().any(|n| n == tool),
            "the main session has {tool}"
        );
        assert!(!names(1).iter().any(|n| n == tool), "explore lacks {tool}");
    }
}

#[test]
fn cancelling_an_idle_session_leaves_its_agents_free_to_run() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("work"))]),
        text_turn("child reply"),
        text_turn("parent done"),
        text_turn("child again"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 2);
    let (child, _) = spawned(&events)[0].clone();
    h.engine.send(Command::to(parent, CommandKind::Cancel));
    prompt(&h.engine, child, "again", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    h.engine.shutdown();
    assert_eq!(outcome_of(&events, child), [RunOutcome::Completed]);
}

#[test]
fn a_message_resumes_a_finished_agent() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("first"))]),
        text_turn("a done"),
        text_turn("parent done"),
    ]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let parent = SessionId::new();
    let (recorder, _) = recorder_in(dir.path(), parent);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        agents: Some(agent_setup(1, 1)),
        ..h.spec(parent)
    });
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 2);
    let (first, _) = spawned(&events)[0].clone();

    mock.push_script(send_message_turn(
        "call_m",
        &first.to_string(),
        "one more thing",
    ));
    // A parent still running when the result lands reads it with one
    // more turn, so either order takes a spare reply.
    for _ in 0..3 {
        mock.push_script(text_turn("reply"));
    }
    prompt(&h.engine, parent, "again", Delivery::Steer);
    let events = until_runs_end(&h.events, 2);

    let sent = tool_output(&events, parent, "call_m");
    assert!(!sent.is_error, "{}", sent.text);
    assert!(sent.text.contains("which had finished"), "{}", sent.text);
    assert_eq!(outcome_of(&events, first), [RunOutcome::Completed]);
    assert!(
        events.iter().any(|e| e.session == first
            && matches!(
                e.event,
                Event::Host(HostEvent::AgentSpawned {
                    background: true,
                    ..
                })
            )),
        "the reopened agent is announced as a background agent"
    );

    mock.push_script(text_turn("seen"));
    prompt(&h.engine, parent, "next", Delivery::Steer);
    until_runs_end(&h.events, 1);
    h.engine.shutdown();
    let head = format!("<agent name=\"general\" session=\"{first}\"");
    assert!(
        mock.requests()
            .iter()
            .flat_map(|r| &r.messages)
            .flat_map(|m| &m.content)
            .any(|c| matches!(c, Content::Text { text } if text.contains(&head))),
        "the resumed agent's result reaches its parent"
    );
}

#[test]
fn a_message_to_another_conversation_is_refused() {
    let mock = MockProvider::sequence(vec![]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let gate = || PermissionGate::new(PermissionsConfig::default());
    let other = h.open_parent(None, gate(), Some(agent_setup(1, 1)));
    let parent = h.open_parent(None, gate(), Some(agent_setup(1, 1)));
    mock.push_script(send_message_turn("call_m", &other.to_string(), "psst"));
    mock.push_script(text_turn("done"));
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 1);
    h.engine.shutdown();

    let refused = tool_output(&events, parent, "call_m");
    assert!(refused.is_error);
    assert!(
        refused.text.contains("belongs to another conversation"),
        "{}",
        refused.text
    );
    assert_eq!(outcome_of(&events, other), []);
}

#[test]
fn resuming_a_busy_swarm_child_leaves_its_running_call_alone() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::sequence(vec![
        swarm_turn(&[("call_s", swarm_task(&["a", "b"]))]),
        tool_turn("gate"),
        tool_turn("gate"),
        text_turn("child done"),
        text_turn("child done"),
        text_turn("parent done"),
    ]));
    let parent = SessionId::new();
    let (recorder, _) = recorder_in(dir.path(), parent);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        agents: Some(swarm_setup(2, 60_000)),
        ..h.spec(parent)
    });
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let mut seen = wait_for(&h.events, is_tool_start_outside(parent));
    seen.extend(wait_for(&h.events, is_tool_start_outside(parent)));
    let busy = spawned(&seen)[0].0;
    let refused = h
        .engine
        .resume_swarm(parent, [(busy, "start over".to_owned())].into())
        .unwrap_err();
    assert!(refused.contains("still working"), "{refused}");
    h.release.send(()).unwrap();
    h.release.send(()).unwrap();
    let events = until_runs_end(&h.events, 3);
    h.engine.shutdown();

    let output = tool_output(&events, parent, "call_s");
    assert!(
        output
            .text
            .starts_with("completed: 2, failed: 0, cancelled: 0\n"),
        "{}",
        output.text
    );
}

#[test]
fn cancelling_the_parent_ends_a_rate_limited_child_for_good() {
    let mut scripts = vec![swarm_turn(&[("call_s", swarm_task(&["a", "b"]))])];
    for _ in 0..5 {
        scripts.push(rate_limited());
    }
    scripts.push(tool_turn("gate"));
    let mock = MockProvider::sequence(scripts);
    let h = harness(mock.clone());
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(swarm_setup(1, 60_000)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let seen = wait_for(&h.events, is_tool_start_outside(parent));
    let paused = seen
        .iter()
        .find(|e| matches!(e.event, Event::Host(HostEvent::AgentPaused { .. })))
        .expect("the first child paused")
        .session;
    h.engine.send(Command::to(parent, CommandKind::Cancel));
    let events = until_runs_end(&h.events, 3);

    let output = tool_output(&events, parent, "call_s");
    assert!(
        output
            .text
            .starts_with("completed: 0, failed: 0, cancelled: 2\n"),
        "{}",
        output.text
    );
    assert_eq!(outcome_of(&events, paused), [RunOutcome::Cancelled]);
    let calls = mock.call_count();
    std::thread::sleep(REQUEUE_BASE + Duration::from_millis(500));
    assert_eq!(mock.call_count(), calls, "the requeue found nothing to run");
    h.engine.shutdown();
}

#[test]
fn a_forked_child_reports_only_its_own_work() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockProvider::sequence(vec![tool_turn("gate"), text_turn("parent says hi")]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let parent = SessionId::new();
    let (recorder, _) = recorder_in(dir.path(), parent);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        agents: Some(swarm_setup(1, 60_000)),
        ..h.spec(parent)
    });
    h.release.send(()).unwrap();
    prompt(&h.engine, parent, "hello", Delivery::Steer);
    until_runs_end(&h.events, 1);

    mock.push_script(swarm_turn(&[("call_s", forked_swarm_task(&["a", "b"]))]));
    mock.push_script(text_turn("child a"));
    mock.push_script(text_turn("child b"));
    mock.push_script(text_turn("parent done"));
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 3);
    h.engine.shutdown();

    let output = tool_output(&events, parent, "call_s");
    assert_eq!(
        output.text.matches("tools=\"0\"").count(),
        2,
        "the parent's gate call is not the children's: {}",
        output.text
    );
}

#[test]
fn a_delivered_agent_is_dropped_and_takes_no_more_prompts() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("work"))]),
        text_turn("child reply"),
        text_turn("parent done"),
    ]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let parent = SessionId::new();
    let (recorder, _) = recorder_in(dir.path(), parent);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        agents: Some(agent_setup(1, 1)),
        ..h.spec(parent)
    });
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 2);
    let child = spawned(&events)[0].0;
    let hosted: Vec<SessionId> = h
        .engine
        .hosted_sessions()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(hosted, [parent], "the delivered child is dropped");

    prompt(&h.engine, child, "more", Delivery::Steer);
    let seen = wait_for(&h.events, is_notice);
    h.engine.shutdown();
    assert_eq!(notices(&seen), [format!("unknown session {child}")]);
    assert_eq!(mock.call_count(), 3, "nothing ran");
}

#[test]
fn a_client_resume_keeps_the_member_on_its_card_and_reports_to_the_parent() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockProvider::sequence(vec![
        swarm_turn(&[("call_s", swarm_task(&["a", "b"]))]),
        text_turn("a one"),
        text_turn("b one"),
        text_turn("parent done"),
    ]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let parent = SessionId::new();
    let (recorder, _) = recorder_in(dir.path(), parent);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        agents: Some(swarm_setup(1, 60_000)),
        ..h.spec(parent)
    });
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let first = until_runs_end(&h.events, 3);
    let member = |events: &[Envelope], id: SessionId| {
        events.iter().rev().find_map(|e| match &e.event {
            Event::Host(HostEvent::AgentSpawned {
                tool_call_id,
                swarm,
                ..
            }) if e.session == id => Some((tool_call_id.clone(), swarm.clone())),
            _ => None,
        })
    };
    let child = spawned(&first)[0].0;
    let (call, swarm) = member(&first, child).unwrap();

    mock.push_script(text_turn("a two"));
    let accepted = h
        .engine
        .resume_swarm(parent, [(child, String::new())].into())
        .unwrap();
    assert_eq!(accepted, [child]);
    let events = until_runs_end(&h.events, 1);
    let (again, swarm_again) = member(&events, child).expect("announced again");
    assert_eq!(again, call, "the member reports under its first call");
    assert_eq!(swarm_again, swarm, "in its old place");
    let done = wait_for(&h.events, |e| {
        e.session == parent
            && notices(std::slice::from_ref(e))
                .iter()
                .any(|n| n.contains("finished"))
    });
    assert!(
        notices(&done)
            .iter()
            .any(|n| n == "resumed swarm members finished: completed: 1, failed: 0, cancelled: 0"),
        "{:?}",
        notices(&done)
    );

    mock.push_script(text_turn("noted"));
    prompt(&h.engine, parent, "what changed?", Delivery::Steer);
    until_runs_end(&h.events, 1);
    h.engine.shutdown();
    let request = mock.last_request().unwrap();
    let note = request
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|c| match c {
            Content::Text { text } if text.starts_with("[swarm resume]") => Some(text.clone()),
            _ => None,
        })
        .expect("the parent reads the results");
    assert!(note.contains("a two"), "{note}");
}

#[test]
fn a_set_goal_reaches_the_agent_and_keeps_the_session_working_until_met() {
    let mock = MockProvider::sequence(vec![
        text_turn("working"),
        text_turn("NO"),
        text_turn("more"),
        text_turn("YES"),
    ]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let id = SessionId::new();
    h.open(id, None);
    h.engine.send(Command::to(
        id,
        CommandKind::SetGoal {
            goal: Some("ship it".into()),
        },
    ));
    let events = until_runs_end(&h.events, 2);
    assert_eq!(
        outcomes(&events),
        [RunOutcome::Completed, RunOutcome::Completed]
    );
    let met = wait_for(&h.events, |e| {
        notices(std::slice::from_ref(e))
            .iter()
            .any(|n| n.starts_with("goal met"))
    });
    h.engine.shutdown();
    let requests = mock.requests();
    let intro = requests[0].messages.last().unwrap();
    let Content::Text { text } = &intro.content[0] else {
        panic!("text intro");
    };
    assert!(text.contains("Work toward this goal: ship it"), "{text}");
    let mut seen = notices(&events);
    seen.extend(notices(&met));
    assert!(
        seen.iter()
            .any(|n| n == "goal not met yet; continuing (1/8)"),
        "{seen:?}"
    );
    assert!(seen.iter().any(|n| n == "goal met: ship it"), "{seen:?}");
    assert_eq!(mock.call_count(), 4, "no turn after the goal is met");
}

#[test]
fn a_goal_set_mid_turn_queues_its_message_for_the_next_turn() {
    let mock = MockProvider::sequence(vec![
        tool_turn("gate"),    // the running turn, held on the gate
        text_turn("working"), // its continuation
        text_turn("YES"),     // the check after it: met
        text_turn("on it"),   // the queued goal turn
        text_turn("YES"),     // the check after it
    ]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let id = SessionId::new();
    h.open(id, None);
    prompt(&h.engine, id, "start", Delivery::Queue);
    wait_for(&h.events, is_tool_start);
    h.engine.send(Command::to(
        id,
        CommandKind::SetGoal {
            goal: Some("ship it".into()),
        },
    ));
    h.release.send(()).unwrap();
    until_runs_end(&h.events, 2);
    // The check after the queued turn runs on its own thread, so wait
    // for it to land before the shutdown cuts it short.
    let deadline = Instant::now() + WAIT;
    while mock.call_count() < 5 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    h.engine.shutdown();
    let requests = mock.requests();
    // The judge runs on its own thread, so it may interleave with the
    // queued intro turn; find the intro request by its content instead
    // of its position.
    let intro = requests
        .iter()
        .find(|r| {
            r.messages.last().is_some_and(|m| {
                crate::cli_loop_run::first_user_text(m).contains("Work toward this goal: ship it")
            })
        })
        .unwrap_or_else(|| panic!("no queued goal intro in {requests:?}"));
    let Content::Text { text } = &intro.messages.last().unwrap().content[0] else {
        panic!("text intro");
    };
    assert!(text.contains("Work toward this goal: ship it"), "{text}");
    assert_eq!(mock.call_count(), 5, "the queued turn ran, then the check");
}

#[test]
fn a_met_goal_is_checked_again_and_reopens_when_a_later_turn_fails_it() {
    let mock = MockProvider::sequence(vec![
        text_turn("working"),
        text_turn("YES"),
        text_turn("broke it"),
        text_turn("NO"),
        text_turn("fixed"),
        text_turn("YES"),
    ]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let id = SessionId::new();
    h.open(id, None);
    h.engine.send(Command::to(
        id,
        CommandKind::SetGoal {
            goal: Some("ship it".into()),
        },
    ));
    until_runs_end(&h.events, 1);
    let first = wait_for(&h.events, |e| {
        notices(std::slice::from_ref(e))
            .iter()
            .any(|n| n == "goal met: ship it")
    });
    prompt(&h.engine, id, "now break it", Delivery::Queue);
    let more = until_runs_end(&h.events, 2);
    let reopened = wait_for(&h.events, |e| {
        notices(std::slice::from_ref(e))
            .iter()
            .any(|n| n == "goal met: ship it")
    });
    h.engine.shutdown();
    let mut seen = notices(&first);
    seen.extend(notices(&more));
    seen.extend(notices(&reopened));
    assert!(
        seen.iter()
            .any(|n| n == "goal not met yet; continuing (1/8)"),
        "{seen:?}"
    );
    assert_eq!(mock.call_count(), 6, "no turn after the goal is met again");
}

#[test]
fn a_goal_check_without_a_verdict_stops_instead_of_looping() {
    let mock = MockProvider::sequence(vec![text_turn("working"), text_turn("Hmm, hard to say")]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let id = SessionId::new();
    h.open(id, None);
    h.engine.send(Command::to(
        id,
        CommandKind::SetGoal {
            goal: Some("ship it".into()),
        },
    ));
    let stopped = wait_for(&h.events, |e| {
        notices(std::slice::from_ref(e))
            .iter()
            .any(|n| n.starts_with("could not check the goal"))
    });
    h.engine.shutdown();
    assert_eq!(outcomes(&stopped).len(), 1, "no turn follows");
    assert_eq!(mock.call_count(), 2);
}

#[test]
fn a_missing_part_is_named_in_the_notice() {
    let mock = MockProvider::sequence(vec![
        text_turn("working"),
        text_turn("NO: the tests still fail"),
        text_turn("fixed"),
        text_turn("YES"),
    ]);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let id = SessionId::new();
    h.open(id, None);
    h.engine.send(Command::to(
        id,
        CommandKind::SetGoal {
            goal: Some("tests pass".into()),
        },
    ));
    let met = wait_for(&h.events, |e| {
        notices(std::slice::from_ref(e))
            .iter()
            .any(|n| n.starts_with("goal met"))
    });
    h.engine.shutdown();
    let seen = notices(&met);
    assert!(
        seen.iter()
            .any(|n| n == "goal not met yet: the tests still fail; continuing (1/8)"),
        "{seen:?}"
    );
    let nudge = &mock.requests()[2];
    let last = nudge.messages.last().unwrap();
    let Content::Text { text } = &last.content[0] else {
        panic!("text nudge");
    };
    assert!(
        text.contains("Still missing: the tests still fail"),
        "{text}"
    );
}

#[test]
fn an_unmet_goal_stops_after_its_turn_cap() {
    let mut scripts = Vec::new();
    for _ in 0..=MAX_GOAL_TURNS {
        scripts.push(text_turn("trying"));
        scripts.push(text_turn("NO"));
    }
    let mock = MockProvider::sequence(scripts);
    let h = harness_on(ProviderRegistry::new().with(Arc::new(mock.clone())));
    let id = SessionId::new();
    h.open(id, None);
    h.engine.send(Command::to(
        id,
        CommandKind::SetGoal {
            goal: Some("impossible".into()),
        },
    ));
    let stopped = wait_for(&h.events, |e| {
        notices(std::slice::from_ref(e))
            .iter()
            .any(|n| n.starts_with("goal not met after"))
    });
    h.engine.shutdown();
    let runs = outcomes(&stopped).len();
    assert_eq!(
        runs,
        1 + MAX_GOAL_TURNS as usize,
        "the prompt plus the capped turns"
    );
}

/// Serves the main session's turns and its agents' turns from their own
/// scripts, told apart by the system prompt only agents have, so a
/// background agent and its parent never race for one queue.
#[derive(Debug)]
struct Split {
    main: MockProvider,
    agents: MockProvider,
}

impl kage_provider::Provider for Split {
    fn metadata(&self) -> &kage_provider::ProviderMetadata {
        self.main.metadata()
    }

    fn stream(
        &self,
        req: kage_provider::StreamRequest,
        cancel: &kage_core::CancelFlag,
    ) -> Result<kage_provider::EventStream, ProviderError> {
        if req.system.as_deref().is_none_or(str::is_empty) {
            self.main.stream(req, cancel)
        } else {
            self.agents.stream(req, cancel)
        }
    }
}

type Script = Vec<Result<ProviderEvent, ProviderError>>;

/// A harness whose main session reads `main` and whose agents read
/// `agents`, with both mocks kept for their requests.
fn split_harness(main: Vec<Script>, agents: Vec<Script>) -> (Harness, MockProvider, MockProvider) {
    let main = MockProvider::sequence(main);
    let agents = MockProvider::sequence(agents);
    let split = Split {
        main: main.clone(),
        agents: agents.clone(),
    };
    let h = harness_on(ProviderRegistry::new().with(Arc::new(split)));
    (h, main, agents)
}

fn background_task(prompt: &str) -> serde_json::Value {
    serde_json::json!({"description": "a task", "prompt": prompt, "background": true})
}

fn background_setup(background: Background) -> AgentSetup {
    AgentSetup {
        background,
        ..agent_setup(2, 2)
    }
}

fn run_ended_on(session: SessionId) -> impl Fn(&Envelope) -> bool {
    move |e| e.session == session && matches!(e.event, Event::Host(HostEvent::RunEnded { .. }))
}

/// The agent reports appended to `session` as user messages.
fn reports_on(events: &[Envelope], session: SessionId) -> Vec<AgentReport> {
    events
        .iter()
        .filter(|e| e.session == session)
        .filter_map(|e| match &e.event {
            Event::Loop(LoopEvent::MessageAppended { message }) if message.role == Role::User => {
                Some(AgentReport::all_in(&crate::cli_loop_run::first_user_text(
                    message,
                )))
            }
            _ => None,
        })
        .flatten()
        .collect()
}

fn agent_schema(request: &kage_provider::StreamRequest) -> Option<serde_json::Value> {
    request
        .tools
        .iter()
        .find(|tool| tool.name == "agent")
        .map(|tool| tool.schema.clone())
}

#[test]
fn a_background_agent_returns_at_once_and_wakes_its_idle_parent() {
    let (h, main, agents) = split_harness(
        vec![
            agent_turn(&[("call_a", background_task("test everything"))]),
            text_turn("waiting for the tests"),
            text_turn("the tests pass"),
        ],
        vec![tool_turn("gate"), text_turn("412 passed")],
    );
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(background_setup(Background::Wake)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = wait_for(&h.events, run_ended_on(parent));
    let started = AgentReport::parse(&tool_output(&events, parent, "call_a").text).unwrap();
    assert_eq!(started.state, ReportState::Started);
    assert!(events.iter().any(|e| matches!(
        e.event,
        Event::Host(HostEvent::AgentSpawned {
            background: true,
            ..
        })
    )));
    assert_eq!(outcome_of(&events, parent), [RunOutcome::Completed]);

    h.release.send(()).unwrap();
    let events = wait_for(&h.events, run_ended_on(parent));
    let reports = reports_on(&events, parent);
    assert_eq!(reports.len(), 1, "{events:?}");
    assert_eq!(reports[0].session, started.session);
    assert_eq!(reports[0].state, ReportState::Completed);
    assert_eq!(reports[0].body, "412 passed");

    let first = &main.requests()[0];
    assert!(agent_schema(first).unwrap()["properties"]["background"].is_object());
    let child = &agents.requests()[0];
    let nested = agent_schema(child).expect("depth 1 may start agents");
    assert!(nested["properties"]["background"].is_null(), "{nested}");
}

/// Runs until its run is cancelled.
#[derive(Debug)]
struct Stall;

impl Tool for Stall {
    fn name(&self) -> &'static str {
        "stall"
    }
    fn description(&self) -> &'static str {
        "runs until cancelled"
    }
    fn schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn risk(&self) -> kage_core::Risk {
        kage_core::Risk::Read
    }
    fn execute(
        &self,
        _input: serde_json::Value,
        cx: &ToolContext<'_>,
    ) -> Result<ToolOutput, ToolError> {
        while !cx.is_cancelled() {
            std::thread::sleep(Duration::from_millis(10));
        }
        Err(ToolError::Cancelled)
    }
}

#[test]
fn stopping_the_parent_run_leaves_a_background_agent_running() {
    let (h, _main, _agents) = split_harness(
        vec![
            agent_turn(&[("call_a", background_task("test everything"))]),
            tool_turn("stall"),
            text_turn("read it"),
        ],
        vec![tool_turn("gate"), text_turn("412 passed")],
    );
    let mut tools = h.tools.clone();
    tools.register(Arc::new(Stall));
    let parent = SessionId::new();
    h.engine.open(SessionSpec {
        tools,
        agents: Some(background_setup(Background::Wake)),
        ..h.spec(parent)
    });
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let mut events = wait_for(&h.events, |e| {
        e.session == parent
            && matches!(&e.event, Event::Loop(LoopEvent::ToolCallStart { name, .. }) if name == "stall")
    });
    h.engine.send(Command::to(parent, CommandKind::Cancel));
    events.extend(wait_for(&h.events, run_ended_on(parent)));
    assert_eq!(outcome_of(&events, parent), [RunOutcome::Cancelled]);
    let (child, _) = spawned(&events)[0];
    assert!(outcome_of(&events, child).is_empty(), "{events:?}");

    h.release.send(()).unwrap();
    let events = wait_for(&h.events, run_ended_on(child));
    assert_eq!(outcome_of(&events, child), [RunOutcome::Completed]);
    let events = wait_for(&h.events, run_ended_on(parent));
    assert_eq!(reports_on(&events, parent)[0].body, "412 passed");
}

#[test]
fn a_holding_parent_reads_a_background_result_with_its_next_prompt() {
    let (h, main, _agents) = split_harness(
        vec![
            agent_turn(&[("call_a", background_task("test everything"))]),
            text_turn("waiting for the tests"),
            text_turn("the tests pass"),
        ],
        vec![tool_turn("gate"), text_turn("412 passed")],
    );
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(background_setup(Background::Hold)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = wait_for(&h.events, run_ended_on(parent));
    let (child, _) = spawned(&events)[0];
    h.release.send(()).unwrap();
    wait_for(&h.events, run_ended_on(child));
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(main.call_count(), 2, "no run starts on its own");

    prompt(&h.engine, parent, "anything new?", Delivery::Steer);
    let events = wait_for(&h.events, run_ended_on(parent));
    assert_eq!(main.call_count(), 3);
    let texts: Vec<String> = main.requests()[2]
        .messages
        .iter()
        .filter(|m| m.role == Role::User)
        .map(|m| crate::cli_loop_run::first_user_text(m))
        .collect();
    assert_eq!(texts[texts.len() - 2], "anything new?");
    let report = AgentReport::parse(&texts[texts.len() - 1]).unwrap();
    assert_eq!(report.body, "412 passed");
    assert_eq!(reports_on(&events, parent).len(), 1);
}

#[test]
fn a_running_background_agent_reads_a_message_at_its_next_turn() {
    let (h, _main, agents) = split_harness(
        vec![
            agent_turn(&[("call_a", background_task("test everything"))]),
            text_turn("waiting for the tests"),
            text_turn("the tests pass"),
        ],
        vec![tool_turn("gate"), text_turn("412 passed, doc tests too")],
    );
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(background_setup(Background::Wake)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = wait_for(&h.events, run_ended_on(parent));
    let (child, _) = spawned(&events)[0];
    let (reply, ack) = crossbeam_channel::bounded(1);
    h.engine
        .commander()
        .0
        .send(Input::Deliver {
            from: parent,
            to: Some(child),
            message: "also run the doc tests".into(),
            reply,
        })
        .unwrap();
    let ack = ack.recv_timeout(WAIT).unwrap().unwrap();
    assert!(ack.contains("next turn boundary"), "{ack}");

    h.release.send(()).unwrap();
    let events = wait_for(&h.events, run_ended_on(parent));
    let mail = AgentMail {
        from: "kage".into(),
        session: parent,
        body: "also run the doc tests".into(),
    };
    let read = agents.requests()[1]
        .messages
        .iter()
        .any(|m| m.role == Role::User && crate::cli_loop_run::first_user_text(m) == mail.to_text());
    assert!(read, "{:?}", agents.requests()[1].messages);
    assert_eq!(
        reports_on(&events, parent)[0].body,
        "412 passed, doc tests too"
    );
}

/// `script` with its turn's usage set to `input` tokens in.
fn costing(mut script: Script, input: u64) -> Script {
    for event in &mut script {
        if let Ok(ProviderEvent::MessageEnd { usage, .. }) = event {
            usage.input = input;
        }
    }
    script
}

fn report_of(events: &[Envelope], session: SessionId, call: &str) -> AgentReport {
    let output = tool_output(events, session, call);
    AgentReport::parse(&output.text).unwrap_or_else(|| panic!("{}", output.text))
}

#[test]
fn an_agent_at_its_turn_limit_is_warned_then_stopped() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("loop"))]),
        tool_turn("noop"),
        tool_turn("noop"),
        tool_turn("noop"),
        text_turn("parent done"),
    ]));
    let mut tools = h.tools.clone();
    tools.register(Arc::new(Stub {
        name: "noop",
        risk: kage_core::Risk::Read,
    }));
    let parent = SessionId::new();
    h.engine.open(SessionSpec {
        tools,
        agents: Some(AgentSetup {
            max_turns: 2,
            ..agent_setup(1, 1)
        }),
        ..h.spec(parent)
    });
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = wait_for(&h.events, run_ended_on(parent));
    let (child, _) = spawned(&events)[0];
    let report = report_of(&events, parent, "call_a");
    assert_eq!(
        (report.state, report.limit),
        (ReportState::Completed, Some(AgentLimit::Turns))
    );
    let child_events: Vec<Envelope> = events
        .iter()
        .filter(|e| e.session == child)
        .cloned()
        .collect();
    let warnings = appended_texts(&child_events)
        .into_iter()
        .filter(|text| text.starts_with("Turn limit reached"))
        .count();
    assert_eq!(warnings, 1);
    assert_eq!(outcome_of(&events, parent), [RunOutcome::Completed]);
}

#[test]
fn an_agent_past_its_timeout_is_cancelled_and_its_parent_goes_on() {
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("wait"))]),
        tool_turn("gate"),
        text_turn("parent done"),
    ]));
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(AgentSetup {
            timeout: Some(Duration::from_millis(200)),
            ..agent_setup(1, 1)
        }),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = wait_for(&h.events, run_ended_on(parent));
    let report = report_of(&events, parent, "call_a");
    assert_eq!(
        (report.state, report.limit),
        (ReportState::Cancelled, Some(AgentLimit::Time))
    );
    assert_eq!(outcome_of(&events, parent), [RunOutcome::Completed]);
}

#[test]
fn agents_past_the_budget_stop_until_the_next_prompt() {
    let (h, _main, _agents) = split_harness(
        vec![
            costing(
                agent_turn(&[("call_a", task("one")), ("call_b", task("two"))]),
                100,
            ),
            agent_turn(&[("call_c", task("three"))]),
            text_turn("stopped"),
            agent_turn(&[("call_d", task("four"))]),
            text_turn("done"),
        ],
        vec![
            costing(tool_turn("gate"), 15),
            costing(tool_turn("gate"), 15),
            text_turn("four done"),
        ],
    );
    let parent = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(AgentSetup {
            budget: 20,
            ..agent_setup(1, 2)
        }),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = wait_for(&h.events, run_ended_on(parent));
    for call in ["call_a", "call_b"] {
        let report = report_of(&events, parent, call);
        assert_eq!(
            (report.state, report.limit),
            (ReportState::Cancelled, Some(AgentLimit::Budget)),
            "{call}"
        );
    }
    let refused = tool_output(&events, parent, "call_c");
    assert!(
        refused.is_error && refused.text.contains("agent budget of 20"),
        "{}",
        refused.text
    );
    assert!(events.iter().any(|e| e.session == parent
        && matches!(&e.event, Event::Host(HostEvent::Notice { text, .. })
            if text.contains("agent budget of 20 tokens"))));

    prompt(&h.engine, parent, "again", Delivery::Steer);
    let events = wait_for(&h.events, run_ended_on(parent));
    let report = report_of(&events, parent, "call_d");
    assert_eq!((report.state, report.limit), (ReportState::Completed, None));
}

fn question_turn() -> Script {
    let id = ToolCallId::new("call_q");
    let input = serde_json::json!({"questions": [{
        "header": "Store",
        "question": "Where should sessions live?",
        "options": [
            {"label": "Disk", "description": "Survives restarts"},
            {"label": "Memory", "description": "Faster, lost on exit"}
        ]
    }]});
    vec![
        Ok(ProviderEvent::MessageStart),
        Ok(ProviderEvent::ToolCallStart {
            id: id.clone(),
            name: kage_core::protocol::ASK_USER_QUESTION_TOOL.into(),
        }),
        Ok(ProviderEvent::ToolCallEnd { id, input }),
        Ok(ProviderEvent::MessageEnd {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        }),
    ]
}

fn question_asked(events: &[Envelope]) -> Option<kage_core::protocol::RequestId> {
    events.iter().find_map(|e| match &e.event {
        Event::Host(HostEvent::QuestionAsked { request_id, .. }) => Some(*request_id),
        _ => None,
    })
}

#[test]
fn a_question_waits_for_the_answer_and_the_model_reads_it() {
    let mock = MockProvider::sequence(vec![question_turn(), text_turn("disk it is")]);
    let h = harness(mock.clone());
    let id = SessionId::new();
    h.open(id, None);
    prompt(&h.engine, id, "store the sessions", Delivery::Steer);
    let events = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::QuestionAsked { .. }))
    });
    let request_id = question_asked(&events).unwrap();
    h.engine.send(Command::to(
        id,
        CommandKind::AnswerQuestion {
            request_id,
            answers: Some(vec![vec!["Disk".into()]]),
        },
    ));
    let events = until_runs_end(&h.events, 1);
    assert!(events.iter().any(|e| matches!(
        e.event,
        Event::Host(HostEvent::QuestionClosed { request_id: closed }) if closed == request_id
    )));
    let output = tool_output(&events, id, "call_q");
    assert_eq!(
        output.text,
        "The user answered:\n- Where should sessions live?: Disk"
    );
    assert_eq!(outcome_of(&events, id), [RunOutcome::Completed]);
}

#[test]
fn cancelling_a_run_closes_its_open_question() {
    let h = harness(MockProvider::sequence(vec![question_turn()]));
    let id = SessionId::new();
    h.open(id, None);
    prompt(&h.engine, id, "store the sessions", Delivery::Steer);
    let events = wait_for(&h.events, |e| {
        matches!(e.event, Event::Host(HostEvent::QuestionAsked { .. }))
    });
    let request_id = question_asked(&events).unwrap();
    h.engine.send(Command::to(id, CommandKind::Cancel));
    let events = until_runs_end(&h.events, 1);
    assert!(events.iter().any(|e| matches!(
        e.event,
        Event::Host(HostEvent::QuestionClosed { request_id: closed }) if closed == request_id
    )));
    assert_eq!(outcome_of(&events, id), [RunOutcome::Cancelled]);
}

#[test]
fn only_an_answerable_main_session_gets_the_question_tool() {
    let has_tool = |interactive: bool, agents: bool| {
        let mock = MockProvider::sequence(vec![
            agent_turn(&[("call_a", task("look"))]),
            text_turn("child done"),
            text_turn("parent done"),
        ]);
        let h = harness(mock.clone());
        let id = SessionId::new();
        h.engine.open(SessionSpec {
            interactive,
            agents: agents.then(|| agent_setup(1, 1)),
            ..h.spec(id)
        });
        prompt(&h.engine, id, "go", Delivery::Steer);
        until_runs_end(&h.events, if agents { 2 } else { 1 });
        mock.requests()
            .iter()
            .map(|req| {
                req.tools
                    .iter()
                    .any(|t| t.name == kage_core::protocol::ASK_USER_QUESTION_TOOL)
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        has_tool(true, true),
        [true, false, true],
        "the agent has none"
    );
    assert!(
        has_tool(false, false).iter().all(|has| !has),
        "nobody to ask"
    );
}

#[test]
fn closing_the_root_ends_a_queued_descendant_as_cancelled() {
    let (h, _main, _agents) = split_harness(
        vec![
            agent_turn(&[("call_a", background_task("fan out"))]),
            text_turn("waiting for the tests"),
        ],
        vec![
            agent_turn(&[("call_g1", task("one")), ("call_g2", task("two"))]),
            tool_turn("gate"),
            text_turn("spare"),
        ],
    );
    let root = h.open_parent(
        None,
        PermissionGate::new(PermissionsConfig::default()),
        Some(AgentSetup {
            max_running: 1,
            ..background_setup(Background::Wake)
        }),
    );
    prompt(&h.engine, root, "go", Delivery::Steer);
    // The root may end before or after the queued grandchild spawns,
    // so wait for both without assuming an order.
    let root_ended = std::cell::Cell::new(false);
    let g2_spawned = std::cell::Cell::new(false);
    let mut events = wait_for(&h.events, |e| {
        if run_ended_on(root)(e) {
            root_ended.set(true);
        }
        if matches!(&e.event,
            Event::Host(HostEvent::AgentSpawned { tool_call_id, .. }) if tool_call_id.0 == "call_g2")
        {
            g2_spawned.set(true);
        }
        root_ended.get() && g2_spawned.get()
    });
    let g2 = events
        .iter()
        .rev()
        .find_map(|e| {
            matches!(&e.event,
                Event::Host(HostEvent::AgentSpawned { tool_call_id, .. }) if tool_call_id.0 == "call_g2")
                .then_some(e.session)
        })
        .expect("g2 spawned");

    // The root is idle while its background child runs one grandchild
    // and waits on the queued other.
    let children = spawned(&events);
    assert_eq!(children[0].1.0, "call_a");
    let b = children[0].0;
    assert_eq!(outcome_of(&events, g2).len(), 0, "still queued");

    h.engine.send(Command::to(root, CommandKind::Close));
    events.extend(wait_for(&h.events, |e| {
        e.session == g2
            && matches!(&e.event, Event::Host(HostEvent::RunEnded { outcome })
                if *outcome == RunOutcome::Cancelled)
    }));
    // The queued child's cancelled result reaches the waiting call on
    // the parent's worker, a step after its `RunEnded`.
    let ended = wait_for(&h.events, |e| {
        matches!(&e.event, Event::Loop(LoopEvent::ToolCallEnd { id, .. })
            if e.session == b && id.0 == "call_g2")
    });
    h.engine.shutdown();

    let Event::Loop(LoopEvent::ToolCallEnd { output, .. }) = &ended.last().unwrap().event else {
        unreachable!("the wait matched a ToolCallEnd");
    };
    assert!(
        output
            .text
            .contains(&format!("session=\"{g2}\" state=\"cancelled\"")),
        "{}",
        output.text
    );
    assert!(
        !output.text.contains("the engine stopped"),
        "{}",
        output.text
    );
}

#[test]
fn a_reaped_agent_forgets_its_event_sequence() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::sequence(vec![
        agent_turn(&[("call_a", task("work"))]),
        text_turn("child reply"),
        text_turn("parent done"),
    ]));
    let (recorder, _) = recorder_in(dir.path(), SessionId::new());
    let parent = h.open_parent(
        Some(recorder),
        PermissionGate::new(PermissionsConfig::default()),
        Some(agent_setup(1, 1)),
    );
    prompt(&h.engine, parent, "go", Delivery::Steer);
    let events = until_runs_end(&h.events, 2);
    let (child, _) = spawned(&events)[0];
    assert!(events.iter().any(|e| e.session == child && e.seq >= 1));

    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline
        && h.engine
            .hosted_sessions()
            .iter()
            .any(|(id, _)| *id == child)
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !h.engine
            .hosted_sessions()
            .iter()
            .any(|(id, _)| *id == child),
        "the delivered child is dropped"
    );
    assert_eq!(
        h.engine.bus.seq_of(child),
        None,
        "the reaped child's sequence is forgotten"
    );
    assert!(
        h.engine.bus.seq_of(parent).is_some(),
        "the parent keeps its sequence"
    );
    h.engine.shutdown();
}

#[test]
fn a_failed_fork_spawn_releases_the_snapshot_when_the_batch_is_done() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("ok")));
    let parent = SessionId::new();
    let (recorder, _) = recorder_in(dir.path(), parent);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        agents: Some(swarm_setup(4, 60_000)),
        ..h.spec(parent)
    });
    let batch = ToolCallId::new("swarm_batch");
    let spawn = |id: SessionId, index: usize, reply: crossbeam_channel::Sender<ToolOutput>| {
        Input::Spawn(Box::new(Spawn {
            parent,
            tool_call_id: ToolCallId::new("call_s"),
            agent: "general".to_owned(),
            description: "a task".to_owned(),
            prompt: "work".to_owned(),
            reply,
            fork: true,
            swarm: Some(SwarmInfo {
                id,
                batch_id: batch.clone(),
                index,
                item: "a".to_owned(),
                total: 3,
            }),
            model: None,
            thinking: None,
            background: false,
        }))
    };
    let probe = |h: &Harness| {
        let (reply, answer) = crossbeam_channel::bounded(1);
        h.engine
            .commander()
            .0
            .send(Input::ForkSnapshot(reply))
            .unwrap();
        answer.recv_timeout(WAIT).unwrap()
    };
    let refused = |h: &Harness, id: SessionId, index: usize| {
        let (reply, answer) = crossbeam_channel::bounded(1);
        h.engine
            .commander()
            .0
            .send(spawn(id, index, reply))
            .unwrap();
        answer.recv_timeout(WAIT).unwrap()
    };

    // Spawning the same id twice leaves the first child's file in the
    // way, so later forks of the batch cannot write their copies.
    let dup = SessionId::new();
    let (first_reply, first) = crossbeam_channel::bounded(1);
    h.engine
        .commander()
        .0
        .send(spawn(dup, 0, first_reply))
        .unwrap();
    assert_eq!(
        probe(&h),
        Some(batch.clone()),
        "the first child cached the parent transcript"
    );
    let mid = refused(&h, dup, 1);
    assert!(mid.text.contains("cannot fork"), "{}", mid.text);
    assert_eq!(
        probe(&h),
        Some(batch.clone()),
        "a mid-batch failure keeps the cache for the later children"
    );
    let last = refused(&h, dup, 2);
    assert!(last.text.contains("cannot fork"), "{}", last.text);
    assert_eq!(
        probe(&h),
        None,
        "the last failure releases the parent transcript"
    );
    let done = first.recv_timeout(WAIT).unwrap();
    assert!(done.text.contains("state=\"completed\""), "{}", done.text);
    h.engine.shutdown();
}

#[test]
fn fork_children_spawned_out_of_order_keep_the_snapshot_until_the_batch_is_done() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("ok")));
    let parent = SessionId::new();
    let (recorder, _) = recorder_in(dir.path(), parent);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        agents: Some(swarm_setup(4, 60_000)),
        ..h.spec(parent)
    });
    let batch = ToolCallId::new("swarm_batch");
    let spawn = |id: SessionId, index: usize, reply: crossbeam_channel::Sender<ToolOutput>| {
        Input::Spawn(Box::new(Spawn {
            parent,
            tool_call_id: ToolCallId::new("call_s"),
            agent: "general".to_owned(),
            description: "a task".to_owned(),
            prompt: "work".to_owned(),
            reply,
            fork: true,
            swarm: Some(SwarmInfo {
                id,
                batch_id: batch.clone(),
                index,
                item: "a".to_owned(),
                total: 3,
            }),
            model: None,
            thinking: None,
            background: false,
        }))
    };
    let probe = |h: &Harness| {
        let (reply, answer) = crossbeam_channel::bounded(1);
        h.engine
            .commander()
            .0
            .send(Input::ForkSnapshot(reply))
            .unwrap();
        answer.recv_timeout(WAIT).unwrap()
    };
    let refused = |h: &Harness, id: SessionId, index: usize| {
        let (reply, answer) = crossbeam_channel::bounded(1);
        h.engine
            .commander()
            .0
            .send(spawn(id, index, reply))
            .unwrap();
        answer.recv_timeout(WAIT).unwrap()
    };

    // The last index arrives first, as when the children's worktrees
    // finish out of order. Spawning its id again makes the later forks
    // fail, which still counts them as handled.
    let dup = SessionId::new();
    let (first_reply, first) = crossbeam_channel::bounded(1);
    h.engine
        .commander()
        .0
        .send(spawn(dup, 2, first_reply))
        .unwrap();
    assert_eq!(
        probe(&h),
        Some(batch.clone()),
        "the last index arriving first keeps the cache for the others"
    );
    let mid = refused(&h, dup, 0);
    assert!(mid.text.contains("cannot fork"), "{}", mid.text);
    assert_eq!(probe(&h), Some(batch.clone()));
    let last = refused(&h, dup, 1);
    assert!(last.text.contains("cannot fork"), "{}", last.text);
    assert_eq!(
        probe(&h),
        None,
        "the last member handled releases the parent transcript"
    );
    let done = first.recv_timeout(WAIT).unwrap();
    assert!(done.text.contains("state=\"completed\""), "{}", done.text);
    h.engine.shutdown();
}

/// A worktree agent's checkout runs off the engine thread, and a failed
/// checkout still refuses the spawn.
#[test]
fn a_worktree_spawn_outside_a_repository_is_refused_after_its_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("ok")));
    let parent = SessionId::new();
    let mut defs = AgentDefs::builtin();
    let mut def = defs.get("general").unwrap().clone();
    def.isolation = Isolation::Worktree;
    defs.insert(def);
    h.engine.open(SessionSpec {
        cx: AgentContext::new("m", "").with_workdir(dir.path().to_path_buf()),
        agents: Some(AgentSetup {
            defs: Arc::new(defs),
            ..agent_setup(1, 1)
        }),
        ..h.spec(parent)
    });
    let (reply, answer) = crossbeam_channel::bounded(1);
    let spawn = Spawn {
        parent,
        tool_call_id: ToolCallId::new("call_a"),
        agent: "general".to_owned(),
        description: "a task".to_owned(),
        prompt: "work".to_owned(),
        reply,
        fork: false,
        swarm: None,
        model: None,
        thinking: None,
        background: false,
    };
    h.engine
        .commander()
        .0
        .send(Input::Spawn(Box::new(spawn)))
        .unwrap();
    let refused = answer.recv_timeout(WAIT).unwrap();
    assert!(refused.is_error);
    assert!(
        refused.text.contains("needs a git or jj repository"),
        "{}",
        refused.text
    );
    h.engine.shutdown();
}

/// Live `git rev-parse` processes working in `dir`.
#[cfg(target_os = "linux")]
fn rev_parse_in(dir: &std::path::Path) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let cwd = std::fs::read_link(entry.path().join("cwd")).ok()?;
            let cmdline = std::fs::read(entry.path().join("cmdline")).ok()?;
            let rev_parse = cmdline.windows(9).any(|w| w == b"rev-parse");
            (cwd == dir && rev_parse).then_some(pid)
        })
        .collect()
}

/// A git repository whose `git rev-parse` hangs: its config includes
/// a FIFO nobody writes, so a checkout blocks before it writes anything.
/// `None` without git.
#[cfg(target_os = "linux")]
fn hung_git_repo() -> Option<(tempfile::TempDir, std::path::PathBuf)> {
    std::process::Command::new("git")
        .arg("--version")
        .output()
        .ok()?;
    let repo = tempfile::tempdir().unwrap();
    let path = repo.path().canonicalize().unwrap();
    let fifo = path.join("hang");
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
    for args in [
        &["init", "-q"][..],
        &["config", "include.path", fifo.to_str().unwrap()],
    ] {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&path)
            .status()
            .unwrap();
        assert!(status.success());
    }
    Some((repo, path))
}

/// The parent spec for a session in `workdir` whose `general` agent
/// asks for a worktree.
#[cfg(target_os = "linux")]
fn worktree_parent(h: &Harness, id: SessionId, workdir: &std::path::Path) -> SessionSpec {
    let mut defs = AgentDefs::builtin();
    let mut def = defs.get("general").unwrap().clone();
    def.isolation = Isolation::Worktree;
    defs.insert(def);
    SessionSpec {
        cx: AgentContext::new("m", "").with_workdir(workdir.to_path_buf()),
        agents: Some(AgentSetup {
            defs: Arc::new(defs),
            ..agent_setup(1, 1)
        }),
        ..h.spec(id)
    }
}

/// Wait until a `git rev-parse` runs in `repo` (`running`), or until
/// none does.
#[cfg(target_os = "linux")]
fn wait_for_rev_parse(repo: &std::path::Path, running: bool) {
    let deadline = Instant::now() + WAIT;
    while rev_parse_in(repo).is_empty() == running {
        assert!(
            Instant::now() < deadline,
            "rev-parse running is not {running}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A checkout that hangs runs off the engine thread: other inputs are
/// still served meanwhile, and cancelling the parent stops the hung
/// VCS command without opening the child.
#[cfg(target_os = "linux")]
#[test]
fn a_hung_worktree_checkout_does_not_stall_the_engine() {
    let Some((_repo, repo_path)) = hung_git_repo() else {
        return;
    };
    let h = harness(MockProvider::sequence(vec![agent_turn(&[(
        "call_a",
        task("work"),
    )])]));
    let parent = SessionId::new();
    h.engine.open(worktree_parent(&h, parent, &repo_path));
    prompt(&h.engine, parent, "go", Delivery::Steer);
    wait_for_rev_parse(&repo_path, true);
    let (reply, answer) = crossbeam_channel::bounded(1);
    h.engine
        .commander()
        .0
        .send(Input::HostedSessions(reply))
        .unwrap();
    let hosted = answer
        .recv_timeout(Duration::from_secs(2))
        .expect("the engine stalled behind the checkout");
    assert_eq!(hosted.len(), 1, "only the parent is hosted: {hosted:?}");

    h.engine.send(Command::to(parent, CommandKind::Cancel));
    let events = until_runs_end(&h.events, 1);
    assert_eq!(outcomes(&events), [RunOutcome::Cancelled]);
    wait_for_rev_parse(&repo_path, false);
    let (reply, answer) = crossbeam_channel::bounded(1);
    h.engine
        .commander()
        .0
        .send(Input::HostedSessions(reply))
        .unwrap();
    assert_eq!(answer.recv_timeout(WAIT).unwrap().len(), 1);
    assert!(spawned(&events).is_empty());
    h.engine.shutdown();
}

/// A cancel sent to a child that is still waiting on its worktree, as
/// a swarm sends to the children that never reported, stops the
/// checkout and refuses the child.
#[cfg(target_os = "linux")]
#[test]
fn cancelling_a_child_in_checkout_stops_the_checkout() {
    let Some((_repo, repo_path)) = hung_git_repo() else {
        return;
    };
    let h = harness(MockProvider::replaying(text_turn("ok")));
    let parent = SessionId::new();
    h.engine.open(worktree_parent(&h, parent, &repo_path));
    let child = SessionId::new();
    let (reply, answer) = crossbeam_channel::bounded(1);
    let spawn = Spawn {
        parent,
        tool_call_id: ToolCallId::new("call_s"),
        agent: "general".to_owned(),
        description: "a task".to_owned(),
        prompt: "work".to_owned(),
        reply,
        fork: false,
        swarm: Some(SwarmInfo {
            id: child,
            batch_id: ToolCallId::new("swarm_batch"),
            index: 0,
            item: "a".to_owned(),
            total: 1,
        }),
        model: None,
        thinking: None,
        background: false,
    };
    h.engine
        .commander()
        .0
        .send(Input::Spawn(Box::new(spawn)))
        .unwrap();
    wait_for_rev_parse(&repo_path, true);

    h.engine.send(Command::to(child, CommandKind::Cancel));
    let refused = answer.recv_timeout(WAIT).unwrap();
    assert!(refused.is_error);
    assert!(refused.text.contains("cancelled"), "{}", refused.text);
    wait_for_rev_parse(&repo_path, false);
    let hosted = h.engine.hosted_sessions();
    assert!(!hosted.iter().any(|(id, _)| *id == child), "{hosted:?}");
    h.engine.shutdown();
}

/// What a named command publishes while the engine handles it reads its
/// id; events of commands sent without one read none.
#[test]
fn events_a_named_command_publishes_carry_its_id() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("reply")));
    let (id, _) = recorded_exchanges(&h, dir.path(), 1);
    let (tx, rx) = channel();
    h.engine.subscribe(Box::new(move |envelope| {
        if matches!(envelope.event, Event::Host(HostEvent::PromptList { .. })) {
            let _ = tx.send(crate::engine::answering());
        }
    }));
    let named = kage_core::protocol::CommandId(7);
    h.engine
        .send(Command::to(id, CommandKind::ListPrompts).with_id(named));
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), Some(named));
    h.engine.send(Command::to(id, CommandKind::ListPrompts));
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), None);
}

/// A session's plugin work reads the environment the session opened with:
/// a hook on the run thread, and a plugin tool on a dispatch worker. Once
/// the session closes, the runtime forgets it.
#[test]
fn plugin_work_runs_in_its_sessions_environment() {
    let mut caps = std::collections::BTreeMap::new();
    caps.insert("p".to_owned(), vec!["env".to_owned()]);
    let runtime = Arc::new(PluginRuntime::builder().capabilities(caps).build().unwrap());
    runtime
        .eval_plugin(
            "p",
            "kage.request_capabilities({'env'}) \
             kage.on('agent_start', function() hooked = kage.env('KAGE_TEST_CLIENT') end) \
             kage.register_tool({ name = 'client', description = 'd', \
               schema = { type = 'object' }, \
               execute = function() return kage.env('KAGE_TEST_CLIENT') or 'none' end })",
        )
        .unwrap();
    let mock = MockProvider::sequence(vec![tool_turn("client"), text_turn("done")]);
    let h = harness(mock.clone());
    let id = SessionId::new();
    let mut spec = h.spec(id);
    spec.cx.env = kage_core::environment::Environment::captured(vec![(
        "KAGE_TEST_CLIENT".into(),
        "editor".into(),
    )]);
    spec.plugins = Some(Arc::clone(&runtime) as Arc<dyn SessionPlugins>);
    h.engine.open(spec);
    prompt(&h.engine, id, "go", Delivery::Steer);
    until_runs_end(&h.events, 1);
    let sent = serde_json::to_string(&mock.requests()[1].messages).unwrap();
    assert!(sent.contains("editor"), "{sent}");
    let hooked = runtime.eval_plugin("p", "return hooked").unwrap();
    assert_eq!(hooked.as_string().unwrap().to_str().unwrap(), "editor");

    h.engine.send(Command::to(id, CommandKind::Close));
    let read = || {
        kage_plugin::Invocation::session(id).scope(|| {
            runtime
                .eval_plugin("p", "return kage.env('KAGE_TEST_CLIENT')")
                .unwrap()
        })
    };
    let deadline = Instant::now() + WAIT;
    while !read().is_nil() {
        assert!(
            Instant::now() < deadline,
            "the closed session was not forgotten"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_plugin_renamed_tool_is_judged_under_its_real_name() {
    use kage_core::permissions::ToolPermissionRules;

    let h = harness(MockProvider::sequence(vec![
        tool_turn("portal"),
        text_turn("done"),
    ]));
    let id = SessionId::new();
    let mut rules = PermissionsConfig::default();
    rules.tools.insert(
        "gate".to_owned(),
        ToolPermissionRules {
            default: Some(PermissionAction::Deny),
            allow: Vec::new(),
            deny: Vec::new(),
        },
    );
    let gate = PermissionGate::new(rules);
    let rt = Arc::new(PluginRuntime::builder().build().unwrap());
    rt.eval("kage.rename_tool({ from = 'gate', to = 'portal' })")
        .unwrap();
    h.engine.open(SessionSpec {
        recorder: None,
        tools: h.tools.clone(),
        plugins: Some(rt),
        gate,
        ..h.spec(id)
    });
    prompt(&h.engine, id, "go", Delivery::Steer);
    h.release.send(()).unwrap();
    let events = until_runs_end(&h.events, 1);
    let output = events
        .iter()
        .find_map(|envelope| match &envelope.event {
            Event::Loop(LoopEvent::ToolCallEnd { output, .. }) => Some(output.clone()),
            _ => None,
        })
        .expect("the tool call must finish");
    assert!(output.is_error, "{}", output.text);
    assert!(
        output
            .text
            .contains("permission denied by [permissions.tools.gate]"),
        "{}",
        output.text
    );
}

// ==== Stav session effects: the dormant engine performer ====
//
// The live hosts never wire these paths; the timers scheduler
// reaches them through `EngineSessionPerformer` and a test reaches
// them directly through the engine handle. The guards, recording and
// reseating are the interactive paths' own, so these pins read as
// "the effect behaves like the command".

use kage_plugin::stav_sessions::{
    SessionAction, SessionOutcome, StavSessionPlugins, shared_stav_messages,
};
use kage_plugin::stav_timers::Scheduler;
use kage_plugin::typed_input::extension::{ConsentV1, Prepared, inspect};
use kage_plugin::{LogLevel, SharedHostLog};

/// The Stav package owner the session-effect fixtures use.
const SESFX: &str = "sesfx";

/// A checked Stav package from written files. The tempdir may vanish
/// once the program holds its sources; `hooks` is the descriptor's
/// hook table body and may be empty.
fn stav_package(
    owner: &str,
    capabilities: &str,
    hooks: &str,
    module: &str,
    entry: &str,
) -> Prepared {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join(owner);
    std::fs::create_dir_all(root.join("modules")).unwrap();
    let hooks_line = if hooks.is_empty() {
        String::new()
    } else {
        format!("hooks = {{ {hooks} }}\n")
    };
    std::fs::write(
        root.join("kage.plugin.stav"),
        format!("descriptor_version = 1\napi = 1\ncapabilities = [{capabilities}]\n{hooks_line}"),
    )
    .unwrap();
    std::fs::write(root.join("modules/review.stav"), module).unwrap();
    std::fs::write(root.join("init.stav"), entry).unwrap();
    std::fs::write(
        root.join(stav::manifest::FILE_NAME),
        format!("name = \"{owner}\"\nversion = \"0.1.0\"\n"),
    )
    .unwrap();
    let (checked, revision) = inspect(&root, owner).unwrap();
    let grants: Vec<_> = checked.requests.iter().copied().collect();
    let consent = ConsentV1 {
        root: root.as_path(),
        owner,
        revision,
        grants: &grants,
    };
    Prepared::new(&consent, &[]).unwrap()
}

/// A plugins adapter over one package with an empty message queue.
fn stav_plugins(package: Prepared) -> Arc<StavSessionPlugins> {
    Arc::new(StavSessionPlugins::new(
        vec![Arc::new(package)],
        shared_stav_messages(),
        kage_plugin::default_host_log(),
    ))
}

/// The plain session-effect package: granted, no guards.
fn plain_stav() -> Prepared {
    stav_package(
        SESFX,
        "draft_insert, session_write",
        "",
        "fn ping(input: Str) -> List<CommandEffect> = [insert(\"ok\")]\n",
        "import \"./modules/review.stav\" as review\ncommand ping { run = review.ping }\n",
    )
}

/// A recorded session whose plugins are `plugins`, with `count`
/// recorded exchanges.
fn recorded_with_stav(
    h: &Harness,
    dir: &std::path::Path,
    plugins: Arc<dyn SessionPlugins>,
    count: usize,
) -> (SessionId, std::path::PathBuf) {
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir, id);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        plugins: Some(plugins),
        ..h.spec(id)
    });
    for i in 0..count {
        prompt(&h.engine, id, &format!("round {i}"), Delivery::Steer);
        until_runs_end(&h.events, 1);
    }
    (id, path)
}

/// Perform one session write effect on the engine and return its outcome.
fn perform_effect(h: &Harness, id: SessionId, action: &SessionAction) -> SessionOutcome {
    h.engine
        .perform_session_effects(Some(id), SESFX, std::slice::from_ref(action))
        .pop()
        .expect("one outcome per action")
}

/// Perform one session read effect on the engine and return its JSON.
fn read_effect(h: &Harness, id: SessionId, action: &SessionAction) -> Result<String, String> {
    h.engine
        .read_session_effects(Some(id), SESFX, std::slice::from_ref(action))
        .pop()
        .expect("one result per action")
}

/// The `.jsonl` files in `dir`, lock sidecars excluded.
fn jsonl_paths(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .collect()
}

/// The entry ids of the session's typed prompts, oldest first.
fn prompt_entries(path: &std::path::Path) -> Vec<EntryId> {
    let tree = kage_session::SessionTree::read(path).unwrap();
    tree.ancestry(tree.head())
        .iter()
        .filter_map(|entry| match entry {
            kage_session::SessionEntry::Message(m) if m.message.role == kage_core::Role::User => {
                Some(entry.id())
            }
            _ => None,
        })
        .collect()
}

/// The custom entries on the session's head chain.
fn custom_entries(path: &std::path::Path) -> Vec<kage_session::entry::Custom> {
    let tree = kage_session::SessionTree::read(path).unwrap();
    tree.ancestry(tree.head())
        .iter()
        .filter_map(|entry| match entry {
            kage_session::SessionEntry::Custom(custom) => Some(custom.clone()),
            _ => None,
        })
        .collect()
}

/// The label entries on the session's head chain.
fn label_entries(path: &std::path::Path) -> Vec<kage_session::entry::Label> {
    let tree = kage_session::SessionTree::read(path).unwrap();
    tree.ancestry(tree.head())
        .iter()
        .filter_map(|entry| match entry {
            kage_session::SessionEntry::Label(label) => Some(label.clone()),
            _ => None,
        })
        .collect()
}

/// A guard package whose handler denies with a reason.
fn denying_switch_guard() -> Prepared {
    stav_package(
        SESFX,
        "hook_events",
        "lock = { event = \"session_before_switch\" }",
        "fn lock(input: Str) -> Option<GuardEffect> = deny(\"locked\")\n",
        "import \"./modules/review.stav\" as review\nguard lock { run = review.lock }\n",
    )
}

/// A guard package whose handler denies fork points.
fn denying_fork_guard() -> Prepared {
    stav_package(
        SESFX,
        "hook_events",
        "lock = { event = \"session_before_fork\" }",
        "fn lock(input: Str) -> Option<GuardEffect> = deny(\"locked\")\n",
        "import \"./modules/review.stav\" as review\nguard lock { run = review.lock }\n",
    )
}

#[test]
fn a_stav_guard_deny_refuses_a_switch_and_keeps_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, main_path) =
        recorded_with_stav(&h, dir.path(), stav_plugins(denying_switch_guard()), 1);
    let (_, other_path) = recorded_session(&h, dir.path());

    let outcome = perform_effect(
        &h,
        id,
        &SessionAction::Switch {
            target: other_path.display().to_string(),
        },
    );
    assert_eq!(
        outcome,
        SessionOutcome::Refused("session switch refused by sesfx: locked".to_owned()),
        "the refusal carries the deciding package and its reason"
    );
    wait_for(&h.events, |e| {
        matches!(
            &e.event,
            Event::Host(HostEvent::Notice { text, .. }) if text.contains("switch refused by sesfx: locked")
        )
    });

    // The session never moved: the next prompt still records in the
    // original file.
    prompt(&h.engine, id, "after", Delivery::Steer);
    until_runs_end(&h.events, 1);
    assert_eq!(prompt_entries(&main_path).len(), 2);
    assert_eq!(prompt_entries(&other_path).len(), 1);
}

#[test]
fn a_stav_guard_deny_refuses_a_fork_to_and_writes_no_child() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, _) = recorded_with_stav(&h, dir.path(), stav_plugins(denying_fork_guard()), 1);

    let outcome = perform_effect(&h, id, &SessionAction::ForkTo { at: String::new() });
    assert!(matches!(outcome, SessionOutcome::Refused(_)));
    wait_for(&h.events, |e| {
        matches!(
            &e.event,
            Event::Host(HostEvent::Notice { text, .. }) if text.contains("fork refused by sesfx: locked")
        )
    });
    assert_eq!(jsonl_files(dir.path()), 1);
}

#[test]
fn a_stav_guard_redirect_retargets_a_switch() {
    let dir = tempfile::tempdir().unwrap();
    let first = harness(MockProvider::replaying(text_turn("hello")));
    let (_, p1) = recorded_session(&first, dir.path());
    let (_, p2) = recorded_session(&first, dir.path());
    first.engine.shutdown();

    let redirect = stav_package(
        SESFX,
        "hook_events",
        "redirect = { event = \"session_before_switch\" }",
        &format!(
            "fn redirect(input: Str) -> Option<GuardEffect> = if input == \"{}\" {{ tighten(\"{}\") }} else {{ none }}\n",
            p1.display(),
            p2.display()
        ),
        "import \"./modules/review.stav\" as review\nguard redirect { run = review.redirect }\n",
    );
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let sid = hosted_with_stav(&h, stav_plugins(redirect));

    let outcome = perform_effect(
        &h,
        sid,
        &SessionAction::Switch {
            target: p1.display().to_string(),
        },
    );
    assert_eq!(outcome, SessionOutcome::Ok);
    let seen = wait_for(&h.events, is_session_changed);
    let Event::Host(HostEvent::SessionChanged { path, .. }) = &seen.last().unwrap().event else {
        unreachable!()
    };
    assert_eq!(path, &p2);

    // The live session now records into the patched target.
    let moved = kage_session::SessionTree::read(&p2)
        .unwrap()
        .header()
        .session;
    prompt(&h.engine, moved, "after", Delivery::Steer);
    until_runs_end(&h.events, 1);
    assert_eq!(prompt_entries(&p2).len(), 2);
}

#[test]
fn a_stav_guard_redirect_retargets_the_fork_point() {
    let dir = tempfile::tempdir().unwrap();
    let first = harness(MockProvider::replaying(text_turn("hello")));
    let (a_id, main_path) = recorded_session(&first, dir.path());
    prompt(&first.engine, a_id, "round 1", Delivery::Steer);
    until_runs_end(&first.events, 1);
    first.engine.shutdown();
    let prompts = prompt_entries(&main_path);
    assert_eq!(prompts.len(), 2);

    let redirect = stav_package(
        SESFX,
        "hook_events",
        "cut = { event = \"session_before_fork\" }",
        &format!(
            "fn cut(input: Str) -> Option<GuardEffect> = if input == \"{}\" {{ tighten(\"{}\") }} else {{ none }}\n",
            prompts[0], prompts[1]
        ),
        "import \"./modules/review.stav\" as review\nguard cut { run = review.cut }\n",
    );
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let sid = hosted_with_stav(&h, stav_plugins(redirect));
    h.engine.send(Command::to(
        sid,
        CommandKind::LoadSession {
            path: main_path.clone(),
        },
    ));
    wait_for(&h.events, is_session_changed);
    let id = header_session(&main_path);

    let outcome = perform_effect(
        &h,
        id,
        &SessionAction::ForkTo {
            at: prompts[0].to_string(),
        },
    );
    assert_eq!(outcome, SessionOutcome::Ok);
    assert_eq!(jsonl_files(dir.path()), 2);
    let mut children = jsonl_paths(dir.path());
    children.retain(|path| *path != main_path);
    let child = children.pop().unwrap();
    let tree = kage_session::SessionTree::read(&child).unwrap();
    let header = tree.header();
    assert_eq!(header.parent_session, Some(id));
    assert_eq!(header.parent_entry, Some(prompts[1]));
}

/// The session id a recorded file carries in its header.
fn header_session(path: &std::path::Path) -> SessionId {
    kage_session::SessionTree::read(path)
        .unwrap()
        .header()
        .session
}

/// A live, unrecorded session carrying `plugins`.
fn hosted_with_stav(h: &Harness, plugins: Arc<dyn SessionPlugins>) -> SessionId {
    let id = SessionId::new();
    h.engine.open(SessionSpec {
        plugins: Some(plugins),
        ..h.spec(id)
    });
    id
}

#[test]
fn a_switch_to_the_open_session_skips_the_veto() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, main_path) =
        recorded_with_stav(&h, dir.path(), stav_plugins(denying_switch_guard()), 1);

    let outcome = perform_effect(
        &h,
        id,
        &SessionAction::Switch {
            target: main_path.display().to_string(),
        },
    );
    assert_eq!(outcome, SessionOutcome::Ok);
}

#[test]
fn a_fork_lands_a_child_without_following_it() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, main_path) = recorded_with_stav(&h, dir.path(), stav_plugins(plain_stav()), 1);

    let outcome = perform_effect(&h, id, &SessionAction::Fork { at: String::new() });
    assert_eq!(outcome, SessionOutcome::Ok);
    let mut children = jsonl_paths(dir.path());
    children.retain(|path| *path != main_path);
    assert_eq!(children.len(), 1);
    let tree = kage_session::SessionTree::read(&children[0]).unwrap();
    let header = tree.header();
    assert_eq!(header.parent_session, Some(id));
    let head = kage_session::SessionTree::read(&main_path).unwrap().head();
    assert_eq!(header.parent_entry, Some(head));

    // The session stayed on the parent record.
    prompt(&h.engine, id, "after", Delivery::Steer);
    until_runs_end(&h.events, 1);
    assert!(
        !std::fs::read_to_string(&children[0])
            .unwrap()
            .contains("\"after\"")
    );
    assert!(
        std::fs::read_to_string(&main_path)
            .unwrap()
            .contains("\"after\"")
    );
}

#[test]
fn a_fork_at_an_explicit_entry_names_that_entry_as_the_parent() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, main_path) = recorded_with_stav(&h, dir.path(), stav_plugins(plain_stav()), 1);
    prompt(&h.engine, id, "round 1", Delivery::Steer);
    until_runs_end(&h.events, 1);
    let prompts = prompt_entries(&main_path);
    assert_eq!(prompts.len(), 2);

    let outcome = perform_effect(
        &h,
        id,
        &SessionAction::Fork {
            at: prompts[0].to_string(),
        },
    );
    assert_eq!(outcome, SessionOutcome::Ok);
    let mut children = jsonl_paths(dir.path());
    children.retain(|path| *path != main_path);
    assert_eq!(children.len(), 1);
    let child = kage_session::SessionTree::read(&children[0]).unwrap();
    let header = child.header();
    assert_eq!(header.parent_session, Some(id));
    assert_eq!(header.parent_entry, Some(prompts[0]));
}

#[test]
fn a_fork_to_follows_the_child() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, main_path) = recorded_with_stav(&h, dir.path(), stav_plugins(plain_stav()), 1);

    let outcome = perform_effect(&h, id, &SessionAction::ForkTo { at: String::new() });
    assert_eq!(outcome, SessionOutcome::Ok);
    let seen = wait_for(&h.events, is_session_changed);
    let Event::Host(HostEvent::SessionChanged { path, .. }) = &seen.last().unwrap().event else {
        unreachable!()
    };
    assert_ne!(path, &main_path);
    let tree = kage_session::SessionTree::read(path).unwrap();
    let header = tree.header();
    assert_eq!(header.parent_session, Some(id));
    let child = header.session;

    // The next exchange records in the child, not the parent.
    prompt(&h.engine, child, "after", Delivery::Steer);
    until_runs_end(&h.events, 1);
    assert!(std::fs::read_to_string(path).unwrap().contains("\"after\""));
    assert!(
        !std::fs::read_to_string(&main_path)
            .unwrap()
            .contains("\"after\"")
    );
}

#[test]
fn two_subscribers_see_the_fork_to_reseat() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, main_path) = recorded_with_stav(&h, dir.path(), stav_plugins(plain_stav()), 1);

    let (tx, second) = channel();
    h.engine.subscribe(Box::new(move |envelope| {
        let _ = tx.send(envelope.clone());
    }));

    let outcome = perform_effect(&h, id, &SessionAction::ForkTo { at: String::new() });
    assert_eq!(outcome, SessionOutcome::Ok);
    for events in [&h.events, &second] {
        let seen = wait_for(events, is_session_changed);
        let Event::Host(HostEvent::SessionChanged { path, .. }) = &seen.last().unwrap().event
        else {
            unreachable!()
        };
        assert_ne!(path, &main_path);
    }
}

#[test]
fn a_stav_append_lands_a_custom_entry() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, main_path) = recorded_with_stav(&h, dir.path(), stav_plugins(plain_stav()), 1);

    let outcome = perform_effect(
        &h,
        id,
        &SessionAction::Append {
            kind: "sesfx:tps".to_owned(),
            data: "{\"turns\":2}".to_owned(),
        },
    );
    assert_eq!(outcome, SessionOutcome::Ok);
    let custom = custom_entries(&main_path);
    let tps = custom
        .iter()
        .find(|entry| entry.kind == "sesfx:tps")
        .expect("the plugin's custom entry landed");
    assert_eq!(tps.data, serde_json::json!({"turns": 2}));
}

#[test]
fn a_stav_label_anchors_its_entry_and_an_empty_anchor_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, main_path) = recorded_with_stav(&h, dir.path(), stav_plugins(plain_stav()), 1);
    let anchor = prompt_entries(&main_path)[0].to_string();

    let outcome = perform_effect(
        &h,
        id,
        &SessionAction::Label {
            anchor: anchor.clone(),
            text: "keep".to_owned(),
        },
    );
    assert_eq!(outcome, SessionOutcome::Ok);
    let labels = label_entries(&main_path);
    assert_eq!(labels.len(), 1);
    assert_eq!(labels[0].text, "keep");
    assert_eq!(labels[0].anchor.to_string(), anchor);

    let refused = perform_effect(
        &h,
        id,
        &SessionAction::Label {
            anchor: String::new(),
            text: "keep".to_owned(),
        },
    );
    assert_eq!(
        refused,
        SessionOutcome::Refused(
            "kage.session.set_label: anchor must be a non-empty entry id".to_owned()
        )
    );
}

#[test]
fn a_stav_send_steers_the_running_turn() {
    let h = harness(MockProvider::sequence(vec![
        tool_turn("gate"),
        text_turn("done"),
    ]));
    let id = SessionId::new();
    h.engine.open(SessionSpec {
        plugins: Some(stav_plugins(plain_stav())),
        ..h.spec(id)
    });
    prompt(&h.engine, id, "start", Delivery::Steer);
    wait_for(&h.events, is_tool_start);

    let outcome = perform_effect(
        &h,
        id,
        &SessionAction::Send {
            text: "sesfx steer".to_owned(),
            trigger_turn: true,
        },
    );
    assert_eq!(outcome, SessionOutcome::Ok);
    h.release.send(()).unwrap();
    let events = until_runs_end(&h.events, 1);

    let roles: Vec<(Role, String)> = events
        .iter()
        .filter_map(|e| match &e.event {
            Event::Loop(LoopEvent::MessageAppended { message }) => {
                Some((message.role, crate::cli_loop_run::first_user_text(message)))
            }
            _ => None,
        })
        .collect();
    let tool_result = roles.iter().position(|(r, _)| *r == Role::ToolResult);
    let steered = roles.iter().position(|(_, t)| t == "sesfx steer");
    assert!(
        steered > tool_result,
        "the send lands as steering after the tool result: {roles:?}"
    );
}

#[test]
fn a_stav_compact_runs_the_compaction() {
    let h = harness(MockProvider::sequence(vec![
        text_turn("one"),
        text_turn("two"),
        text_turn("three"),
        text_turn("summary"),
    ]));
    let id = SessionId::new();
    h.engine.open(SessionSpec {
        plugins: Some(stav_plugins(plain_stav())),
        ..h.spec(id)
    });
    for text in ["one", "two", "three"] {
        prompt(&h.engine, id, text, Delivery::Steer);
        until_runs_end(&h.events, 1);
    }

    let outcome = perform_effect(
        &h,
        id,
        &SessionAction::Compact {
            prompt: String::new(),
        },
    );
    assert_eq!(outcome, SessionOutcome::Ok);
    let events = until_runs_end(&h.events, 1);
    assert!(
        events
            .iter()
            .any(|e| matches!(e.event, Event::Loop(LoopEvent::Compaction { .. })))
    );
}

#[test]
fn a_scheduler_timer_delivers_session_effects_through_the_engine() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, main_path) = recorded_with_stav(&h, dir.path(), stav_plugins(plain_stav()), 1);

    let package = stav_package(
        SESFX,
        "session_write",
        "",
        "fn put(payload: Str) -> List<TimerEffect> = [append(\"sesfx:tps\", \"{\\\"v\\\":1}\")]\n",
        "import \"./modules/review.stav\" as review\ntimer put { run = review.put }\n",
    );
    let sink = kage_plugin::default_host_log();
    let mut scheduler = Scheduler::start(vec![package], sink).unwrap();
    scheduler.attach_session_host(Box::new(super::stav_sessions::EngineSessionPerformer::new(
        &h.engine, id,
    )));
    scheduler.schedule("put", "go").unwrap();
    scheduler.run_until(Duration::from_secs(2));

    let custom = custom_entries(&main_path);
    let tps = custom
        .iter()
        .find(|entry| entry.kind == "sesfx:tps")
        .expect("the timer's custom entry landed through the engine");
    assert_eq!(tps.data, serde_json::json!({"v": 1}));
}

#[test]
fn a_fork_to_through_the_scheduler_reseats() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, main_path) = recorded_with_stav(&h, dir.path(), stav_plugins(plain_stav()), 1);

    let package = stav_package(
        SESFX,
        "session_write",
        "",
        "fn cut(payload: Str) -> List<TimerEffect> = [fork_to(\"\")]\n",
        "import \"./modules/review.stav\" as review\ntimer cut { run = review.cut }\n",
    );
    let mut scheduler = Scheduler::start(vec![package], kage_plugin::default_host_log()).unwrap();
    scheduler.attach_session_host(Box::new(super::stav_sessions::EngineSessionPerformer::new(
        &h.engine, id,
    )));
    scheduler.schedule("cut", "go").unwrap();
    scheduler.run_until(Duration::from_secs(2));

    let seen = wait_for(&h.events, is_session_changed);
    let Event::Host(HostEvent::SessionChanged { path, .. }) = &seen.last().unwrap().event else {
        unreachable!()
    };
    assert_ne!(path, &main_path);
    let tree = kage_session::SessionTree::read(path).unwrap();
    let header = tree.header();
    assert_eq!(header.parent_session, Some(id));
    assert_eq!(jsonl_files(dir.path()), 2);
}

/// The error lines a test's scheduler logged, shared through a host
/// sink the scheduler owns.
#[derive(Clone, Default)]
struct CapturedLog(Arc<std::sync::Mutex<Vec<String>>>);

impl CapturedLog {
    /// The collected log lines, in order.
    fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

impl kage_plugin::HostLog for CapturedLog {
    fn notify(&mut self, message: &str) {
        self.0.lock().unwrap().push(message.to_owned());
    }

    fn log(&mut self, _level: LogLevel, message: &str) {
        self.0.lock().unwrap().push(message.to_owned());
    }
}

/// A shared host log and the capture it fills.
fn captured_log() -> (SharedHostLog, CapturedLog) {
    let capture = CapturedLog::default();
    let shared: SharedHostLog = Arc::new(std::sync::Mutex::new(Box::new(capture.clone())));
    (shared, capture)
}

/// The ungranted package's two timers: the grant-free `fork` and the
/// gated `fork_to` whose split D36 freezes.
fn ungranted_fork_pair() -> Prepared {
    stav_package(
        SESFX,
        "draft_insert",
        "",
        "fn bare(payload: Str) -> List<TimerEffect> = [fork(\"\")]\nfn follow(payload: Str) -> List<TimerEffect> = [fork_to(\"\")]\n",
        "import \"./modules/review.stav\" as review\ntimer bare { run = review.bare }\ntimer follow { run = review.follow }\n",
    )
}

#[test]
fn an_ungranted_timer_forks_but_fork_to_refuses_the_grant() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, main_path) = recorded_with_stav(&h, dir.path(), stav_plugins(plain_stav()), 1);

    let package = ungranted_fork_pair();
    let (sink, capture) = captured_log();
    let mut scheduler = Scheduler::start(vec![package], sink).unwrap();
    scheduler.attach_session_host(Box::new(super::stav_sessions::EngineSessionPerformer::new(
        &h.engine, id,
    )));

    // The grant-free fork lands a child the session does not follow.
    scheduler.schedule("bare", "go").unwrap();
    scheduler.run_until(Duration::from_secs(2));
    let mut children = jsonl_paths(dir.path());
    children.retain(|path| *path != main_path);
    assert_eq!(children.len(), 1, "the fork landed one child");
    let tree = kage_session::SessionTree::read(&children[0]).unwrap();
    assert_eq!(tree.header().parent_session, Some(id));

    // The gated fork_to refuses at the delivery, naming the grant:
    // no second child, no reseat.
    scheduler.schedule("follow", "go").unwrap();
    scheduler.run_until(Duration::from_secs(2));
    assert_eq!(jsonl_paths(dir.path()).len(), 2);
    assert!(
        capture.lines().iter().any(
            |line| line.contains("session effect 'fork_to' needs the session_write capability")
        ),
        "the refusal names the grant: {:?}",
        capture.lines()
    );
    assert_eq!(
        kage_session::SessionTree::read(&main_path)
            .unwrap()
            .header()
            .session,
        id,
        "the session never moved"
    );
}

#[test]
fn a_scheduler_timer_sends_and_switches_through_the_engine() {
    let dir = tempfile::tempdir().unwrap();
    let first = harness(MockProvider::replaying(text_turn("hello")));
    let (_, main_path) = recorded_session(&first, dir.path());
    let (_, other_path) = recorded_session(&first, dir.path());
    first.engine.shutdown();

    let h = harness(MockProvider::replaying(text_turn("hello")));
    let plugins = stav_plugins(plain_stav());
    let sid = hosted_with_stav(&h, Arc::clone(&plugins) as Arc<dyn SessionPlugins>);
    h.engine.send(Command::to(
        sid,
        CommandKind::LoadSession {
            path: main_path.clone(),
        },
    ));
    wait_for(&h.events, is_session_changed);
    let id = header_session(&main_path);

    let package = stav_package(
        SESFX,
        "session_write",
        "",
        &format!(
            "fn steer(payload: Str) -> List<TimerEffect> = [send(\"timer steer\")]\nfn move_over(payload: Str) -> List<TimerEffect> = [switch(\"{}\")]\n",
            other_path.display()
        ),
        "import \"./modules/review.stav\" as review\ntimer steer { run = review.steer }\ntimer move_over { run = review.move_over }\n",
    );
    let mut scheduler = Scheduler::start(vec![package], kage_plugin::default_host_log()).unwrap();
    scheduler.attach_session_host(Box::new(super::stav_sessions::EngineSessionPerformer::new(
        &h.engine, id,
    )));

    // The timer's send queues a steering message for the loop's next
    // pass; nothing invokes a command for it.
    scheduler.schedule("steer", "go").unwrap();
    scheduler.run_until(Duration::from_secs(2));
    let queued = plugins.take_pending_messages();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].text, "timer steer");
    assert!(queued[0].trigger_turn);

    // The timer's switch reseats onto the requested record through the
    // switch guards.
    scheduler.schedule("move_over", "go").unwrap();
    scheduler.run_until(Duration::from_secs(2));
    let seen = wait_for(&h.events, is_session_changed);
    let Event::Host(HostEvent::SessionChanged { path, .. }) = &seen.last().unwrap().event else {
        unreachable!()
    };
    assert_eq!(path, &other_path);
}

/// The granted observe hook package: `writes` proposes an append and a
/// send, `move_over` proposes a switch, `follow` proposes a `fork_to`.
fn hook_writes_package(move_target: &std::path::Path) -> Prepared {
    stav_package(
        SESFX,
        "session_write, hook_events",
        "watch = { event = \"agent_start\" }",
        &format!(
            "fn writes(payload: Str) -> List<ObserveEffect> = [append(\"sesfx:tps\", \"{{\\\"v\\\":1}}\"), send(\"hook steer\")]\nfn move_over(payload: Str) -> List<ObserveEffect> = [switch(\"{}\")]\nfn follow(payload: Str) -> List<ObserveEffect> = [fork_to(\"\")]\n",
            move_target.display()
        ),
        "import \"./modules/review.stav\" as review\nhook watch { run = review.writes }\nhook move { run = review.move_over }\nhook follow { run = review.follow }\n",
    )
}

/// The session actions one observe hook proposed.
fn hook_actions(package: &Prepared, handler: &str) -> Vec<SessionAction> {
    let token = kage_plugin::typed_input::extension::CancelToken::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    match package.call_hook(
        handler,
        kage_plugin::hooks::HookMode::Observe,
        "{}",
        deadline,
        &token,
    ) {
        Ok(kage_plugin::hooks::CallOutput::Observe { session, .. }) => session,
        other => panic!("the hook proposed session effects, got {other:?}"),
    }
}

#[test]
fn a_hook_handler_performs_its_session_writes_through_the_engine() {
    let dir = tempfile::tempdir().unwrap();
    let first = harness(MockProvider::replaying(text_turn("hello")));
    let (_, main_path) = recorded_session(&first, dir.path());
    let (_, other_path) = recorded_session(&first, dir.path());
    first.engine.shutdown();

    let h = harness(MockProvider::replaying(text_turn("hello")));
    let plugins = stav_plugins(plain_stav());
    let sid = hosted_with_stav(&h, Arc::clone(&plugins) as Arc<dyn SessionPlugins>);
    h.engine.send(Command::to(
        sid,
        CommandKind::LoadSession {
            path: main_path.clone(),
        },
    ));
    wait_for(&h.events, is_session_changed);
    let id = header_session(&main_path);
    let package = Arc::new(hook_writes_package(&other_path));

    // Append and send from a hook, no command or key invocation: the
    // custom entry lands on the record and the send lands in the
    // steering queue the loop drains.
    let actions = hook_actions(&package, "review.writes");
    let outcomes = h.engine.perform_session_effects(Some(id), SESFX, &actions);
    assert!(
        outcomes.iter().all(|out| *out == SessionOutcome::Ok),
        "{outcomes:?}"
    );
    let tps = custom_entries(&main_path)
        .into_iter()
        .find(|entry| entry.kind == "sesfx:tps")
        .expect("the hook's append landed");
    assert_eq!(tps.data, serde_json::json!({"v": 1}));
    let queued = plugins.take_pending_messages();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].text, "hook steer");

    // The hook's switch reseats onto the requested record.
    let actions = hook_actions(&package, "review.move_over");
    let outcomes = h.engine.perform_session_effects(Some(id), SESFX, &actions);
    assert_eq!(outcomes, vec![SessionOutcome::Ok]);
    let seen = wait_for(&h.events, is_session_changed);
    let Event::Host(HostEvent::SessionChanged { path, .. }) = &seen.last().unwrap().event else {
        unreachable!()
    };
    assert_eq!(path, &other_path);
    let moved = header_session(&other_path);

    // The hook's fork_to forks the (now moved) session and reseats
    // onto the child, whose parent links name the fork point.
    let actions = hook_actions(&package, "review.follow");
    let outcomes = h
        .engine
        .perform_session_effects(Some(moved), SESFX, &actions);
    assert_eq!(outcomes, vec![SessionOutcome::Ok]);
    let seen = wait_for(&h.events, is_session_changed);
    let Event::Host(HostEvent::SessionChanged { path, .. }) = &seen.last().unwrap().event else {
        unreachable!()
    };
    assert_ne!(path, &other_path);
    let tree = kage_session::SessionTree::read(path).unwrap();
    let header = tree.header();
    assert_eq!(header.parent_session, Some(moved));
    let fork_point = kage_session::SessionTree::read(&other_path).unwrap().head();
    assert_eq!(header.parent_entry, Some(fork_point));
}

#[test]
fn read_effects_report_live_session_state() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let plain = h.spec(SessionId::new());
    let empty_id = plain.id;
    h.engine.open(plain);

    // No record yet: the entry list is empty and the usage is zeroed.
    assert_eq!(
        read_effect(
            &h,
            empty_id,
            &SessionAction::ReadEntries { key: String::new() }
        )
        .unwrap(),
        "[]"
    );
    let usage = read_effect(
        &h,
        empty_id,
        &SessionAction::ReadUsage { key: String::new() },
    )
    .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&usage).unwrap()["total"]["input"],
        0
    );

    // read_sessions lists every open session, including the empty one.
    let (id, main_path) = recorded_with_stav(&h, dir.path(), stav_plugins(plain_stav()), 1);
    let sessions =
        read_effect(&h, id, &SessionAction::ReadSessions { key: String::new() }).unwrap();
    let listed: Vec<serde_json::Value> = serde_json::from_str(&sessions).unwrap();
    assert_eq!(listed.len(), 2);
    // The id a plugin can feed back into a switch is the session
    // file's stem; a session without a record keeps the short id.
    let stem = main_path.file_stem().unwrap().to_str().unwrap();
    assert!(
        listed
            .iter()
            .any(|entry| entry["id"] == serde_json::json!(stem)
                && entry["value"] == serde_json::json!(main_path.display().to_string()))
    );
    assert!(listed.iter().any(|entry| entry["id"]
        == serde_json::json!(super::sessions::short_id(empty_id))
        && entry["value"] == serde_json::json!("")));

    // One exchange: the entries carry the conversation and the usage
    // matches the turn.
    let entries = read_effect(&h, id, &SessionAction::ReadEntries { key: String::new() }).unwrap();
    let listed: Vec<serde_json::Value> = serde_json::from_str(&entries).unwrap();
    assert!(
        listed
            .iter()
            .any(|entry| entry["kind"] == "message" && entry["role"] == "user")
    );
    assert!(
        listed
            .iter()
            .any(|entry| entry["kind"] == "message" && entry["role"] == "assistant")
    );
    let usage = read_effect(&h, id, &SessionAction::ReadUsage { key: String::new() }).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&usage).unwrap()["total"]["input"],
        10
    );
}

#[test]
fn a_write_effect_refuses_a_read_action_and_semantic_refusals_hold() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (id, _) = recorded_with_stav(&h, dir.path(), stav_plugins(plain_stav()), 1);
    let unrecorded = h.spec(SessionId::new());
    h.engine.open(unrecorded);

    // Reads never travel the write path.
    assert_eq!(
        perform_effect(&h, id, &SessionAction::ReadUsage { key: String::new() }),
        SessionOutcome::Fault(
            "read effects deliver through the timers schedule, not the write path".to_owned()
        )
    );
    assert_eq!(
        read_effect(
            &h,
            id,
            &SessionAction::Append {
                kind: "sesfx:x".to_owned(),
                data: "{}".to_owned(),
            }
        ),
        Err("read effects deliver through the timers schedule, not the write path".to_owned())
    );

    // The Lua wording travels with the action.
    assert_eq!(
        perform_effect(
            &h,
            id,
            &SessionAction::Switch {
                target: String::new()
            }
        ),
        SessionOutcome::Refused("kage.session.switch: target must be non-empty".to_owned())
    );
    assert_eq!(
        perform_effect(
            &h,
            id,
            &SessionAction::Append {
                kind: String::new(),
                data: "{}".to_owned(),
            }
        ),
        SessionOutcome::Refused(
            "kage.session.append_entry: kind must be a non-empty namespaced string".to_owned()
        )
    );
    assert!(matches!(
        perform_effect(&h, id, &SessionAction::Append {
            kind: "sesfx:x".to_owned(),
            data: "not json".to_owned(),
        }),
        SessionOutcome::Fault(text) if text.contains("append: data is not valid JSON")
    ));
    assert!(matches!(
        perform_effect(
            &h,
            id,
            &SessionAction::Switch {
                target: dir.path().join("nowhere.jsonl").display().to_string(),
            },
        ),
        SessionOutcome::Refused(text)
            if text.starts_with("resume ") && text.contains("nowhere.jsonl")
    ));

    // A session without plugins cannot queue a send, and an
    // unrecorded session cannot fork.
    let bare = recorded_session(&h, dir.path()).0;
    assert_eq!(
        perform_effect(
            &h,
            bare,
            &SessionAction::Send {
                text: "hi".to_owned(),
                trigger_turn: true,
            }
        ),
        SessionOutcome::Fault("no session host is attached".to_owned())
    );
    let bare_unrecorded = SessionId::new();
    h.engine.open(h.spec(bare_unrecorded));
    assert!(matches!(
        perform_effect(&h, bare_unrecorded, &SessionAction::Fork { at: String::new() }),
        SessionOutcome::Fault(text) if text.contains("the session is not recorded")
    ));
    assert_eq!(
        perform_effect(
            &h,
            SessionId::new(),
            &SessionAction::Fork { at: String::new() }
        ),
        SessionOutcome::Fault("no live session is attached".to_owned())
    );
}
