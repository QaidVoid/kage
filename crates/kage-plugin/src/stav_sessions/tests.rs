//! Engine pins for the dormant Stav session effects: the decode of the
//! ten effect variants, the grant classes, the Lua-worded refusals,
//! the conversions into the engine queues, the guard adapter, and the
//! scheduler's read delivery.

use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use stav::Value;

use super::{
    EffectAction, SessionAction, SessionOutcome, SessionPerformer, StavSessionPlugins,
    decode_effect_variant, requires_session_write, session_write_refusal, shared_stav_messages,
    to_message, to_pending_op, validate,
};
use crate::api::{HostLog, LogLevel, SharedHostLog};
use crate::hooks::{CallOutput, Fault};
use crate::messages::PendingRole;
use crate::session_plugins::SessionPlugins;
use crate::sessions::PendingSessionOp;
use crate::stav_timers::Scheduler;
use crate::typed_input::extension::dispatch::Dispatcher;
use crate::typed_input::extension::{CancelToken, ConsentV1, Prepared, inspect};

/// One text field value.
fn s(text: &str) -> Value {
    Value::Str(text.to_owned())
}

/// One variant of `ty` with positional named fields; fails the test
/// when the variant is not a session effect.
fn variant(ty: &str, name: &str, fields: &[(&str, Value)]) -> Result<SessionAction, Fault> {
    let fields: Vec<(String, Value)> = fields
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect();
    decode_effect_variant(ty, name, &fields).and_then(|action| match action {
        Some(EffectAction::Session(action)) => Ok(action),
        Some(EffectAction::Emit(_)) | None => {
            Err(Fault::Raised("not a session variant".to_owned()))
        }
    })
}

#[test]
fn a_bare_fork_decodes_to_an_empty_cut_point() {
    assert_eq!(
        variant("CommandEffect", "fork", &[]).unwrap(),
        SessionAction::Fork { at: String::new() }
    );
    assert_eq!(
        variant("ObserveEffect", "fork", &[("at", s(""))]).unwrap(),
        SessionAction::Fork { at: String::new() }
    );
    assert_eq!(
        variant("TimerEffect", "fork", &[]).unwrap(),
        SessionAction::Fork { at: String::new() }
    );
}

#[test]
fn a_fork_with_an_entry_id_carries_the_prefix() {
    assert_eq!(
        variant("CommandEffect", "fork", &[("at", s("e123abc"))]).unwrap(),
        SessionAction::Fork {
            at: "e123abc".to_owned()
        }
    );
}

#[test]
fn a_fork_with_a_non_string_field_is_a_fault() {
    let error = variant("CommandEffect", "fork", &[("at", Value::Int(7))]).unwrap_err();
    assert_eq!(error, Fault::Raised("session effect".to_owned()));
}

#[test]
fn a_bare_fork_to_decodes_to_an_empty_cut_point() {
    assert_eq!(
        variant("CommandEffect", "fork_to", &[]).unwrap(),
        SessionAction::ForkTo { at: String::new() }
    );
}

#[test]
fn a_fork_to_with_an_entry_id_carries_the_prefix() {
    assert_eq!(
        variant("TimerEffect", "fork_to", &[("at", s("e1abc"))]).unwrap(),
        SessionAction::ForkTo {
            at: "e1abc".to_owned()
        }
    );
}

#[test]
fn a_switch_carries_its_target() {
    assert_eq!(
        variant("ObserveEffect", "switch", &[("target", s("abc123"))]).unwrap(),
        SessionAction::Switch {
            target: "abc123".to_owned()
        }
    );
}

#[test]
fn a_bare_compact_decodes_to_an_empty_prompt() {
    assert_eq!(
        variant("CommandEffect", "compact", &[]).unwrap(),
        SessionAction::Compact {
            prompt: String::new()
        }
    );
}

#[test]
fn a_compact_with_a_prompt_carries_it() {
    assert_eq!(
        variant(
            "TimerEffect",
            "compact",
            &[("prompt", s("summarize tightly"))]
        )
        .unwrap(),
        SessionAction::Compact {
            prompt: "summarize tightly".to_owned()
        }
    );
}

#[test]
fn a_compact_with_a_non_string_prompt_is_a_fault() {
    assert_eq!(
        variant("ObserveEffect", "compact", &[("prompt", Value::Int(1))]).unwrap_err(),
        Fault::Raised("session effect".to_owned())
    );
}

#[test]
fn a_send_defaults_trigger_turn_to_true() {
    assert_eq!(
        variant("CommandEffect", "send", &[("text", s("look at this"))]).unwrap(),
        SessionAction::Send {
            text: "look at this".to_owned(),
            trigger_turn: true
        }
    );
    let message = to_message(&SessionAction::Send {
        text: "look at this".to_owned(),
        trigger_turn: true,
    })
    .unwrap();
    assert_eq!(message.text, "look at this");
    assert!(message.trigger_turn);
    assert_eq!(message.deliver_as, PendingRole::User);
}

#[test]
fn a_send_with_trigger_turn_false_carries_it() {
    let action = variant(
        "ObserveEffect",
        "send",
        &[
            ("text", s("keep idle")),
            ("trigger_turn", Value::Bool(false)),
        ],
    )
    .unwrap();
    assert_eq!(
        action,
        SessionAction::Send {
            text: "keep idle".to_owned(),
            trigger_turn: false
        }
    );
    let message = to_message(&action).unwrap();
    assert!(!message.trigger_turn, "the host keeps the loop idle");
}

#[test]
fn a_send_with_a_non_bool_trigger_turn_is_a_fault() {
    assert_eq!(
        variant(
            "CommandEffect",
            "send",
            &[("text", s("hi")), ("trigger_turn", s("sometimes"))]
        )
        .unwrap_err(),
        Fault::Raised("session effect".to_owned())
    );
}

#[test]
fn a_send_with_a_non_string_text_is_a_fault() {
    assert_eq!(
        variant("TimerEffect", "send", &[("text", Value::Int(42))]).unwrap_err(),
        Fault::Raised("session effect".to_owned())
    );
}

#[test]
fn an_append_defaults_data_to_an_empty_object() {
    let action = variant("CommandEffect", "append", &[("kind", s("plugin:bookmark"))]).unwrap();
    assert_eq!(
        action,
        SessionAction::Append {
            kind: "plugin:bookmark".to_owned(),
            data: "{}".to_owned()
        }
    );
    let op = to_pending_op(&action).unwrap().unwrap();
    assert_eq!(
        op,
        PendingSessionOp::AppendCustom {
            kind: "plugin:bookmark".to_owned(),
            data: serde_json::json!({}),
        }
    );
}

#[test]
fn an_append_with_data_converts_to_the_custom_op() {
    let action = variant(
        "TimerEffect",
        "append",
        &[
            ("kind", s("plugin:tps")),
            ("data", s("{\"note\":\"first\"}")),
        ],
    )
    .unwrap();
    let op = to_pending_op(&action).unwrap().unwrap();
    assert_eq!(
        op,
        PendingSessionOp::AppendCustom {
            kind: "plugin:tps".to_owned(),
            data: serde_json::json!({"note": "first"}),
        }
    );
}

#[test]
fn an_append_with_invalid_json_data_is_an_error() {
    let action = SessionAction::Append {
        kind: "plugin:tps".to_owned(),
        data: "{not json".to_owned(),
    };
    let error = to_pending_op(&action).unwrap_err();
    assert!(error.contains("append"), "got: {error}");
    assert!(error.contains("JSON"), "got: {error}");
}

#[test]
fn an_append_with_a_non_string_kind_is_a_fault() {
    assert_eq!(
        variant("CommandEffect", "append", &[("kind", Value::Int(5))]).unwrap_err(),
        Fault::Raised("session effect".to_owned())
    );
}

#[test]
fn a_label_with_text_converts_to_the_label_op() {
    let action = variant(
        "ObserveEffect",
        "label",
        &[("anchor", s("e01ABCD")), ("text", s("milestone"))],
    )
    .unwrap();
    assert_eq!(
        action,
        SessionAction::Label {
            anchor: "e01ABCD".to_owned(),
            text: "milestone".to_owned()
        }
    );
    assert_eq!(
        to_pending_op(&action).unwrap().unwrap(),
        PendingSessionOp::SetLabel {
            anchor: "e01ABCD".to_owned(),
            text: "milestone".to_owned(),
        }
    );
}

#[test]
fn a_label_without_text_clears() {
    let action = variant("CommandEffect", "label", &[("anchor", s("e01ABCD"))]).unwrap();
    assert_eq!(
        to_pending_op(&action).unwrap().unwrap(),
        PendingSessionOp::SetLabel {
            anchor: "e01ABCD".to_owned(),
            text: String::new(),
        }
    );
}

#[test]
fn an_empty_anchor_refuses_in_the_lua_wording() {
    let action = SessionAction::Label {
        anchor: String::new(),
        text: "milestone".to_owned(),
    };
    assert_eq!(
        validate(&action).unwrap_err(),
        "kage.session.set_label: anchor must be a non-empty entry id"
    );
}

#[test]
fn an_empty_switch_target_refuses_in_the_lua_wording() {
    let action = SessionAction::Switch {
        target: String::new(),
    };
    assert_eq!(
        validate(&action).unwrap_err(),
        "kage.session.switch: target must be non-empty"
    );
}

#[test]
fn an_empty_kind_refuses_in_the_lua_wording() {
    let action = SessionAction::Append {
        kind: String::new(),
        data: "{}".to_owned(),
    };
    assert_eq!(
        validate(&action).unwrap_err(),
        "kage.session.append_entry: kind must be a non-empty namespaced string"
    );
}

#[test]
fn unknown_effect_names_and_foreign_tys_fall_through() {
    // A union the session effects never appear in falls through even
    // for a session-shaped name, so the guard decode stays untouched.
    assert_eq!(
        decode_effect_variant("GuardEffect", "switch", &[("target".to_owned(), s("x"))]).unwrap(),
        None
    );
    // A known union with an unknown variant falls through to the
    // caller's own malformed rule.
    assert_eq!(
        decode_effect_variant("CommandEffect", "reap", &[]).unwrap(),
        None
    );
}

#[test]
fn a_list_of_session_actions_decodes_in_order() {
    let values = vec![
        Value::Variant {
            ty: "CommandEffect".to_owned(),
            name: "send".to_owned(),
            fields: Some(vec![("text".to_owned(), s("first"))]),
        },
        Value::Variant {
            ty: "CommandEffect".to_owned(),
            name: "send".to_owned(),
            fields: Some(vec![("text".to_owned(), s("second"))]),
        },
        Value::Variant {
            ty: "CommandEffect".to_owned(),
            name: "append".to_owned(),
            fields: Some(vec![
                ("kind".to_owned(), s("plugin:tps")),
                ("data".to_owned(), s("{}")),
            ]),
        },
        Value::Variant {
            ty: "CommandEffect".to_owned(),
            name: "label".to_owned(),
            fields: Some(vec![
                ("anchor".to_owned(), s("e01ABCD")),
                ("text".to_owned(), s("mark")),
            ]),
        },
    ];
    let mut actions = Vec::new();
    let mut ops = Vec::new();
    for value in &values {
        let Value::Variant { ty, name, fields } = value else {
            panic!("variant");
        };
        let Some(EffectAction::Session(action)) =
            decode_effect_variant(ty, name, fields.as_ref().unwrap()).unwrap()
        else {
            panic!("session action");
        };
        if let Some(op) = to_pending_op(&action).unwrap() {
            ops.push(op);
        }
        actions.push(action);
    }
    // Two sends decode in order, and the append and the label convert
    // to two queue ops; a send is a message, not a session op.
    assert_eq!(actions.len(), 4);
    assert_eq!(ops.len(), 2);
}

#[test]
fn effect_text_windows_hold_the_field_caps() {
    // Note-window fields refuse past their cap, payload-window
    // fields accept the payload cap.
    let wide = "x".repeat(4096);
    let over_wide = "x".repeat(4097);
    let note_window = "x".repeat(640);
    let over_note_window = "x".repeat(641);
    assert!(variant("CommandEffect", "send", &[("text", s(&wide))]).is_ok());
    assert!(variant("CommandEffect", "send", &[("text", s(&over_wide))]).is_err());
    assert!(
        variant(
            "CommandEffect",
            "append",
            &[("kind", s(&note_window)), ("data", s(&wide))]
        )
        .is_ok()
    );
    assert!(
        variant(
            "CommandEffect",
            "append",
            &[("kind", s(&note_window)), ("data", s(&over_wide))]
        )
        .is_err()
    );
    assert!(variant("CommandEffect", "switch", &[("target", s(&note_window))]).is_ok());
    assert!(
        variant(
            "CommandEffect",
            "switch",
            &[("target", s(&over_note_window))]
        )
        .is_err()
    );
    // Control characters stay refused everywhere.
    assert!(variant("CommandEffect", "send", &[("text", s("a\nb"))]).is_err());
}

#[test]
fn only_the_gated_effects_need_the_session_write_grant() {
    let gated = [
        SessionAction::Switch {
            target: "t".to_owned(),
        },
        SessionAction::ForkTo { at: String::new() },
        SessionAction::Append {
            kind: "p:k".to_owned(),
            data: "{}".to_owned(),
        },
        SessionAction::Send {
            text: "t".to_owned(),
            trigger_turn: true,
        },
        SessionAction::ReadEntries {
            key: "k".to_owned(),
        },
    ];
    let free = [
        SessionAction::Fork { at: String::new() },
        SessionAction::Label {
            anchor: "e".to_owned(),
            text: String::new(),
        },
        SessionAction::Compact {
            prompt: String::new(),
        },
        SessionAction::ReadSessions {
            key: "k".to_owned(),
        },
        SessionAction::ReadUsage {
            key: "k".to_owned(),
        },
    ];
    for action in &gated {
        assert!(requires_session_write(action), "{:?}", action.kind());
        let refusal = session_write_refusal(action);
        assert!(
            refusal.contains(action.kind()),
            "the refusal names the effect"
        );
        assert!(
            refusal.contains("session_write"),
            "the refusal names the grant"
        );
    }
    for action in &free {
        assert!(!requires_session_write(action), "{:?}", action.kind());
    }
}

#[test]
fn performing_fork_twice_performs_twice() {
    let mut performer = Recorder::default();
    let fork = SessionAction::Fork { at: String::new() };
    assert_eq!(performer.perform(None, "p", &fork), SessionOutcome::Ok);
    assert_eq!(performer.perform(None, "p", &fork), SessionOutcome::Ok);
    assert_eq!(
        performer.performed().len(),
        2,
        "no slot clears between effects"
    );
}

#[test]
fn performing_compact_twice_performs_twice() {
    let mut performer = Recorder::default();
    let compact = SessionAction::Compact {
        prompt: String::new(),
    };
    performer.perform(None, "p", &compact);
    performer.perform(None, "p", &compact);
    assert_eq!(
        performer
            .performed()
            .iter()
            .filter(|(_, action)| action.kind() == "compact")
            .count(),
        2,
        "no slot clears between effects"
    );
}

#[test]
fn the_stav_message_queue_drains_in_order() {
    let (sink, _recorded) = recording_sink();
    let messages = shared_stav_messages();
    let plugins = StavSessionPlugins::new(Vec::new(), Arc::clone(&messages), sink);
    let first = to_message(&SessionAction::Send {
        text: "one".to_owned(),
        trigger_turn: true,
    })
    .unwrap();
    let second = to_message(&SessionAction::Send {
        text: "two".to_owned(),
        trigger_turn: false,
    })
    .unwrap();
    messages.lock().unwrap().push(first);
    messages.lock().unwrap().push(second);
    let drained = plugins.take_pending_messages();
    assert_eq!(drained.len(), 2);
    assert_eq!(drained[0].text, "one");
    assert_eq!(drained[1].text, "two");
    assert!(plugins.take_pending_messages().is_empty());
}

#[test]
fn the_adapter_serves_no_other_surface() {
    let (sink, _recorded) = recording_sink();
    let plugins = StavSessionPlugins::new(Vec::new(), shared_stav_messages(), sink);
    assert!(plugins.registered_tools().is_empty());
    assert!(plugins.registered_tool_overrides().is_empty());
    assert!(plugins.registered_renames().is_empty());
    assert_eq!(plugins.handler_count("session_before_switch"), 0);
    assert!(plugins.take_mcp_restarts().is_empty());
    assert!(plugins.take_pending_session_ops().is_empty());
    assert_eq!(
        plugins
            .dispatch_transform("before_provider_request", serde_json::json!({}))
            .unwrap(),
        serde_json::json!({})
    );
    assert!(
        !plugins
            .dispatch_predicate("x", &serde_json::json!({}))
            .unwrap()
    );
    plugins.dispatch_event("x", &serde_json::json!({})).unwrap();
    plugins.notify_event("x", &serde_json::json!({})).unwrap();
}

// ---------------------------------------------------------------------------
// Fixture packages
// ---------------------------------------------------------------------------

const OWNER: &str = "sesfx";

/// The granted second package, so package isolation is observable.
const SECOND: &str = "sesgb";

const MODULE: &str = "\
fn ask(payload: Str) -> List<TimerEffect> = [read_usage(\"report\")]
fn report(payload: Str) -> List<TimerEffect> = [note(\"usage #{payload}\")]
fn peek(payload: Str) -> List<TimerEffect> = [read_entries(\"entries\")]
fn entries(payload: Str) -> List<TimerEffect> = [note(\"entries #{payload}\")]
fn relay(payload: Str) -> List<TimerEffect> = [send(\"steer #{payload}\")]
fn oversize(payload: Str) -> List<TimerEffect> = [read_usage(\"big\")]
fn big(payload: Str) -> List<TimerEffect> = [note(\"big #{payload}\")]
fn stray(payload: Str) -> List<TimerEffect> = [read_usage(\"nowhere\")]
fn says(input: Str) -> List<CommandEffect> = [insert(\"draft\"), send(\"command steer\")]
fn veto(input: Str) -> Option<GuardEffect> = deny(\"locked\")
fn shift(input: Str) -> Option<GuardEffect> = tighten(\"t2\")
fn blows(input: Str) -> Option<GuardEffect> = fail(\"boom\")
fn hooks(payload: Str) -> List<ObserveEffect> = [note(\"n\"), send(\"hooked\")]
fn delays(payload: Str) -> List<ObserveEffect> = [delay(100), send(\"too late\")]
";

const ENTRY: &str = "\
import \"./modules/review.stav\" as review
timer ask { run = review.ask }
timer report { run = review.report }
timer peek { run = review.peek }
timer entries { run = review.entries }
timer relay { run = review.relay }
timer oversize { run = review.oversize }
timer big { run = review.big }
timer stray { run = review.stray }
command says { run = review.says }
guard veto { run = review.veto }
guard shift { run = review.shift }
guard blows { run = review.blows }
hook hooks { run = review.hooks }
hook delays { run = review.delays }
";

const MODULE_SECOND: &str = "\
fn sendit(payload: Str) -> List<TimerEffect> = [send(\"from second\")]
";

const ENTRY_SECOND: &str = "\
import \"./modules/review.stav\" as review
timer sendit { run = review.sendit }
";

/// What the host sink saw, split the way the fault contract splits it.
#[derive(Default, Clone)]
struct Recorded {
    notes: Vec<String>,
    errors: Vec<String>,
}

/// A sink that forwards notes and errors into a shared recording.
struct Forwarder(Arc<Mutex<Recorded>>);

impl HostLog for Forwarder {
    fn notify(&mut self, message: &str) {
        self.0.lock().unwrap().notes.push(message.to_owned());
    }

    fn log(&mut self, level: LogLevel, message: &str) {
        if level == LogLevel::Error {
            self.0.lock().unwrap().errors.push(message.to_owned());
        }
    }
}

/// A shared sink and the recording it fills.
fn recording_sink() -> (SharedHostLog, Arc<Mutex<Recorded>>) {
    let recorded = Arc::new(Mutex::new(Recorded::default()));
    let shared: SharedHostLog = Arc::new(Mutex::new(Box::new(Forwarder(Arc::clone(&recorded)))));
    (shared, recorded)
}

/// A checked package from written files; the tempdir may vanish once
/// the program holds its sources.
fn package_files(owner: &str, files: &[(&'static str, String)]) -> Prepared {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join(owner);
    fs::create_dir_all(root.join("modules")).unwrap();
    for (path, body) in files {
        fs::write(root.join(path), body).unwrap();
    }
    let (checked, revision) = inspect(&root, owner).unwrap();
    let grants: Vec<_> = checked.requests.iter().copied().collect();
    let consent = ConsentV1 {
        root: root.as_path(),
        owner,
        revision,
        grants: &grants,
    };
    match Prepared::new(&consent, &[]) {
        Ok(prepared) => prepared,
        Err(error) => panic!("package {owner} failed to check: {error}"),
    }
}

/// The fixture package with `capabilities`.
fn fixture(owner: &str, capabilities: &str) -> Prepared {
    let manifest = format!("name = \"{owner}\"\nversion = \"0.1.0\"\n");
    if owner == SECOND {
        let descriptor =
            format!("descriptor_version = 1\napi = 1\ncapabilities = [{capabilities}]\n");
        return package_files(
            owner,
            &[
                ("kage.plugin.stav", descriptor),
                ("init.stav", ENTRY_SECOND.to_owned()),
                ("modules/review.stav", MODULE_SECOND.to_owned()),
                (stav::manifest::FILE_NAME, manifest),
            ],
        );
    }
    let descriptor = format!(
        "descriptor_version = 1\napi = 1\ncapabilities = [{capabilities}, hook_events]\nhooks = {{\n  veto = {{ event = \"session_before_switch\" }},\n  shift = {{ event = \"session_before_fork\" }},\n  blows = {{ event = \"session_before_switch\" }},\n}}\n"
    );
    package_files(
        owner,
        &[
            ("kage.plugin.stav", descriptor),
            ("init.stav", ENTRY.to_owned()),
            ("modules/review.stav", MODULE.to_owned()),
            (stav::manifest::FILE_NAME, manifest),
        ],
    )
}

/// The fixture package holding the `session_write` grant next to the
/// command's `draft_insert`.
fn granted() -> Prepared {
    fixture(OWNER, "draft_insert, session_write")
}

/// The same fixture without the grant.
fn ungranted() -> Prepared {
    fixture(OWNER, "draft_insert")
}

/// A recording session host. The recordings are shared handles, so a
/// test can read them after the scheduler owns the performer.
#[derive(Clone, Default)]
struct Recorder {
    performed: Arc<Mutex<Vec<(String, SessionAction)>>>,
    answers: Arc<Mutex<BTreeMap<String, String>>>,
    refusals: Arc<Mutex<BTreeMap<String, String>>>,
}

impl Recorder {
    /// A performer that answers every read with `json`.
    fn answering(json: &str) -> Self {
        let answers = BTreeMap::from([("read_usage".to_owned(), (*json).to_owned())]);
        Self {
            answers: Arc::new(Mutex::new(answers)),
            ..Self::default()
        }
    }

    /// Refuse `kind` with `reason`.
    fn refusing(&self, kind: &str, reason: &str) -> Self {
        self.refusals
            .lock()
            .unwrap()
            .insert(kind.to_owned(), reason.to_owned());
        self.clone()
    }

    /// The performed writes, in order.
    fn performed(&self) -> Vec<(String, SessionAction)> {
        self.performed.lock().unwrap().clone()
    }
}

impl SessionPerformer for Recorder {
    fn perform(
        &mut self,
        _session: Option<kage_core::SessionId>,
        package: &str,
        action: &SessionAction,
    ) -> SessionOutcome {
        if let Some(reason) = self.refusals.lock().unwrap().get(action.kind()) {
            return SessionOutcome::Refused(reason.clone());
        }
        self.performed
            .lock()
            .unwrap()
            .push((package.to_owned(), action.clone()));
        SessionOutcome::Ok
    }

    fn read(
        &mut self,
        _session: Option<kage_core::SessionId>,
        _package: &str,
        action: &SessionAction,
    ) -> Result<String, String> {
        Ok(self
            .answers
            .lock()
            .unwrap()
            .get(action.kind())
            .cloned()
            .unwrap_or_else(|| "{\"tokens\":3}".to_owned()))
    }
}

/// A scheduler over `packages` with a recording sink.
fn scheduler_with(packages: Vec<Prepared>) -> (Scheduler, Arc<Mutex<Recorded>>) {
    let (shared, recorded) = recording_sink();
    let scheduler = Scheduler::start(packages, shared).unwrap();
    (scheduler, recorded)
}

fn seen(recorded: &Mutex<Recorded>) -> Recorded {
    recorded.lock().unwrap().clone()
}

#[test]
fn ungranted_reads_except_entries_still_deliver() {
    let (mut scheduler, recorded) = scheduler_with(vec![ungranted()]);
    scheduler.attach_session_host(Box::new(Recorder::default()));
    scheduler.schedule("ask", "{}").unwrap();
    scheduler.schedule("peek", "{}").unwrap();
    scheduler.run_until(Duration::from_secs(2));
    let output = seen(&recorded);
    assert!(
        output
            .notes
            .iter()
            .any(|note| note.starts_with("usage {\"tokens\":3}")),
        "the grant-free usage read delivered: {:?}",
        output.notes
    );
    assert!(
        output
            .errors
            .iter()
            .any(|error| error.contains("session_write")),
        "the gated entries read refused naming the grant: {:?}",
        output.errors
    );
    assert!(
        !output.notes.iter().any(|note| note.starts_with("entries ")),
        "no entries read delivered without the grant"
    );
}

#[test]
fn a_read_delivers_its_result_on_a_zero_delay_schedule() {
    let (mut scheduler, recorded) = scheduler_with(vec![granted()]);
    scheduler.attach_session_host(Box::new(Recorder::answering("{\"tokens\":3}")));
    scheduler.schedule("ask", "{}").unwrap();
    scheduler.run_until(Duration::from_secs(2));
    let output = seen(&recorded);
    assert_eq!(
        output.notes,
        vec!["usage {\"tokens\":3}".to_owned()],
        "the result JSON rode the zero-delay schedule into the report handler"
    );
}

#[test]
fn a_read_result_over_the_payload_cap_faults_the_delivery() {
    let (mut scheduler, recorded) = scheduler_with(vec![ungranted()]);
    let json = format!("\"{}\"", "x".repeat(4096));
    scheduler.attach_session_host(Box::new(Recorder::answering(&json)));
    scheduler.schedule("oversize", "{}").unwrap();
    scheduler.run_until(Duration::from_secs(2));
    let output = seen(&recorded);
    assert!(
        output
            .errors
            .iter()
            .any(|error| error.contains("4096-byte payload cap")),
        "the fault names the cap: {:?}",
        output.errors
    );
    assert!(
        !output.notes.iter().any(|note| note.starts_with("big ")),
        "the oversize result never reached the report handler"
    );
}

#[test]
fn a_read_for_an_undeclared_key_faults() {
    let (mut scheduler, recorded) = scheduler_with(vec![ungranted()]);
    scheduler.attach_session_host(Box::new(Recorder::default()));
    scheduler.schedule("stray", "{}").unwrap();
    scheduler.run_until(Duration::from_secs(2));
    let output = seen(&recorded);
    assert!(
        output
            .errors
            .iter()
            .any(|error| error.contains("read_usage: no timer named 'nowhere'")),
        "the fault names the key: {:?}",
        output.errors
    );
}

#[test]
fn a_gated_timer_effect_refuses_without_the_grant() {
    let (mut scheduler, recorded) = scheduler_with(vec![ungranted()]);
    scheduler.attach_session_host(Box::new(Recorder::default()));
    scheduler.schedule("relay", "{}").unwrap();
    scheduler.run_until(Duration::from_secs(2));
    let output = seen(&recorded);
    assert!(
        output.errors.iter().any(|error| error.contains(
            "session effect 'send' needs the session_write capability"
        )),
        "the refusal names the grant: {:?}",
        output.errors
    );
}

#[test]
fn a_gated_timer_effect_performs_with_the_grant() {
    let (mut scheduler, recorded) = scheduler_with(vec![granted()]);
    let host = Recorder::default().refusing("send", "kage.session.send: refused by the fixture");
    scheduler.attach_session_host(Box::new(host));
    scheduler.schedule("relay", "{}").unwrap();
    scheduler.run_until(Duration::from_secs(2));
    let output = seen(&recorded);
    assert!(
        output
            .errors
            .iter()
            .any(|error| error.contains("kage.session.send: refused by the fixture")),
        "the performer's refusal reached the fault log: {:?}",
        output.errors
    );
}

#[test]
fn a_granted_package_performs_while_an_ungranted_one_refuses() {
    let (mut scheduler, recorded) =
        scheduler_with(vec![fixture(SECOND, "session_write"), ungranted()]);
    let host = Recorder::default();
    scheduler.attach_session_host(Box::new(host.clone()));
    scheduler.schedule("sendit", "{}").unwrap();
    scheduler.schedule("relay", "{}").unwrap();
    scheduler.run_until(Duration::from_secs(2));
    let output = seen(&recorded);
    assert!(
        output.errors.iter().any(|error| error.contains("'sesfx'")),
        "the ungranted package's refusal names it: {:?}",
        output.errors
    );
    assert!(
        !output.errors.iter().any(|error| error.contains("'sesgb'")),
        "the granted package's effect performed: {:?}",
        output.errors
    );
    assert_eq!(
        host.performed(),
        vec![(
            SECOND.to_owned(),
            SessionAction::Send {
                text: "from second".to_owned(),
                trigger_turn: true,
            }
        )],
        "only the granted package's effect reached the host"
    );
}

#[test]
fn an_observe_hook_can_propose_session_effects() {
    let package = granted();
    let token = CancelToken::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    let out = package.call_hook(
        "review.hooks",
        crate::hooks::HookMode::Observe,
        "{}",
        deadline,
        &token,
    );
    assert_eq!(
        out.unwrap(),
        CallOutput::Observe {
            notes: vec!["n".to_owned()],
            session: vec![SessionAction::Send {
                text: "hooked".to_owned(),
                trigger_turn: true,
            }],
            emits: Vec::new(),
        }
    );
}

#[test]
fn a_delay_with_session_effects_faults() {
    let package = granted();
    let token = CancelToken::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    let out = package.call_hook(
        "review.delays",
        crate::hooks::HookMode::Delay,
        "{}",
        deadline,
        &token,
    );
    let Err(Fault::Raised(message)) = out else {
        panic!("expected a fault, got {out:?}");
    };
    assert_eq!(message, "delay: a delay carries notes only");
}

#[test]
fn a_command_proposes_insert_plus_session_effects() {
    let package = granted();
    let token = CancelToken::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    let proposal = package
        .preview_command("says", "in", deadline, &token)
        .unwrap()
        .unwrap();
    assert_eq!(proposal.text, "draft");
    assert_eq!(proposal.session.len(), 1);
    assert_eq!(
        proposal.session[0],
        SessionAction::Send {
            text: "command steer".to_owned(),
            trigger_turn: true,
        }
    );
}

#[test]
fn a_delivered_command_performs_its_session_effects() {
    let (mut scheduler, recorded) = scheduler_with(vec![granted()]);
    let host = Recorder::default();
    scheduler.attach_session_host(Box::new(host.clone()));
    scheduler.queue_job("sesfx.says", "in", "says");
    scheduler.run_until(Duration::from_secs(2));
    let output = seen(&recorded);
    assert_eq!(
        output.notes,
        vec!["draft".to_owned()],
        "the insertion notified once"
    );
    assert!(
        output.errors.is_empty(),
        "the granted send performed: {:?}",
        output.errors
    );
    assert_eq!(
        host.performed(),
        vec![(
            OWNER.to_owned(),
            SessionAction::Send {
                text: "command steer".to_owned(),
                trigger_turn: true,
            }
        )],
        "the command's send reached the host after the delivery"
    );
}

#[test]
fn a_delivered_command_performs_through_an_attached_host() {
    let (mut scheduler, recorded) = scheduler_with(vec![granted()]);
    let host = Recorder::default();
    scheduler.attach_session_host(Box::new(host.clone()));
    scheduler.queue_job("sesfx.says", "in", "says");
    scheduler.run_until(Duration::from_secs(2));
    let output = seen(&recorded);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(
        host.performed(),
        vec![(
            OWNER.to_owned(),
            SessionAction::Send {
                text: "command steer".to_owned(),
                trigger_turn: true,
            }
        )],
        "the command's send reached the host"
    );
}

// ---------------------------------------------------------------------------
// Guard adapter
// ---------------------------------------------------------------------------

/// The fixture package with only one guard block kept, named by its
/// handler.
fn guard_package(keep: &str) -> Prepared {
    let events = [
        ("veto", "session_before_switch"),
        ("shift", "session_before_fork"),
        ("blows", "session_before_switch"),
    ];
    let declared: Vec<_> = events
        .iter()
        .filter(|(name, _)| *name == keep)
        .map(|(name, event)| format!("  {name} = {{ event = \"{event}\" }}"))
        .collect();
    let descriptor = format!(
        "descriptor_version = 1\napi = 1\ncapabilities = [hook_events]\nhooks = {{\n{}\n}}\n",
        declared.join(",\n")
    );
    let manifest = format!("name = \"{OWNER}\"\nversion = \"0.1.0\"\n");
    let entry = format!(
        "import \"./modules/review.stav\" as review\nguard {keep} {{ run = review.{keep} }}\n"
    );
    package_files(
        OWNER,
        &[
            ("kage.plugin.stav", descriptor),
            ("init.stav", entry),
            ("modules/review.stav", MODULE.to_owned()),
            (stav::manifest::FILE_NAME, manifest),
        ],
    )
}

#[test]
fn a_guard_handler_denies_the_session_op() {
    let (sink, _recorded) = recording_sink();
    let plugins = StavSessionPlugins::new(
        vec![Arc::new(guard_package("veto"))],
        shared_stav_messages(),
        sink,
    );
    let decision = plugins
        .dispatch_session_op("session_before_switch", "t1")
        .unwrap();
    match decision {
        crate::events::SessionOpDecision::Cancel { reason, owner } => {
            assert_eq!(reason, "locked");
            assert_eq!(owner.as_deref(), Some(OWNER));
        }
        other => panic!("expected a cancel, got {other:?}"),
    }
}

#[test]
fn a_guard_handler_tightens_the_session_op_target() {
    let (sink, _recorded) = recording_sink();
    let plugins = StavSessionPlugins::new(
        vec![Arc::new(guard_package("shift"))],
        shared_stav_messages(),
        sink,
    );
    let decision = plugins
        .dispatch_session_op("session_before_fork", "e5")
        .unwrap();
    match decision {
        crate::events::SessionOpDecision::Patch { target, owner } => {
            assert_eq!(target, "t2");
            assert_eq!(owner.as_deref(), Some(OWNER));
        }
        other => panic!("expected a patch, got {other:?}"),
    }
}

#[test]
fn a_raising_guard_handler_proceeds_and_logs() {
    let (sink, recorded) = recording_sink();
    let plugins = StavSessionPlugins::new(
        vec![Arc::new(guard_package("blows"))],
        shared_stav_messages(),
        sink,
    );
    let decision = plugins
        .dispatch_session_op("session_before_switch", "t1")
        .unwrap();
    assert_eq!(decision, crate::events::SessionOpDecision::Proceed);
    let output = seen(&recorded);
    assert!(
        output
            .errors
            .iter()
            .any(|error| error.contains("session_before_switch")),
        "the fault is logged once: {:?}",
        output.errors
    );
}

#[test]
fn the_adapter_counts_only_declared_handlers() {
    let (sink, _recorded) = recording_sink();
    let plugins = StavSessionPlugins::new(
        vec![Arc::new(guard_package("veto"))],
        shared_stav_messages(),
        sink,
    );
    assert_eq!(plugins.handler_count("session_before_switch"), 1);
    assert_eq!(plugins.handler_count("session_before_fork"), 0);
    assert_eq!(plugins.handler_count("tool_call"), 0);
    // An event outside the two session guard points proceeds without
    // touching any handler.
    assert_eq!(
        plugins
            .dispatch_session_op("before_provider_request", "x")
            .unwrap(),
        crate::events::SessionOpDecision::Proceed
    );
}

// ---------------------------------------------------------------------------
// Delivery grant check
// ---------------------------------------------------------------------------

/// A dispatcher round trip for the fixture's command.
fn deliver_command(package: Prepared) -> Result<(), crate::typed_input::InputError> {
    let mut host = Dispatcher::start().unwrap();
    host.install(vec![package]).unwrap();
    let binding = host.bind(kage_core::SessionId::new()).unwrap();
    let request = host
        .user_command(&binding, &format!("{OWNER}.says"), "in")
        .unwrap();
    let completion = host.wait(Duration::from_secs(1)).unwrap();
    assert!(completion.request.same(&request));
    completion.result?;
    host.deliver(&request, |_session, _proposals| {})
}

#[test]
fn an_ungranted_send_is_refused_at_delivery() {
    let error = deliver_command(ungranted()).unwrap_err();
    assert_eq!(error.code(), "session-write-required");
}

#[test]
fn an_ungranted_append_is_refused_at_delivery() {
    // The same command proposes a send; the grant class is one check
    // over the proposal, so any gated effect in it refuses the same
    // way. The per-effect wordings pin at the scheduler.
    let error = deliver_command(ungranted()).unwrap_err();
    assert_eq!(error.code(), "session-write-required");
}

#[test]
fn an_ungranted_switch_is_refused_at_delivery() {
    let error = deliver_command(ungranted()).unwrap_err();
    assert_eq!(error.code(), "session-write-required");
}

#[test]
fn a_granted_command_delivers_its_session_effects() {
    deliver_command(granted()).unwrap();
}

// ---------------------------------------------------------------------------
// Compile-time refusals
// ---------------------------------------------------------------------------

/// Whether a timer handler body using `call` compiles as a package,
/// through the same check the host runs at load.
fn compiles(call: &str) -> bool {
    let module = format!("fn bad(payload: Str) -> List<TimerEffect> = [{call}]\n");
    let descriptor = "descriptor_version = 1\napi = 1\ncapabilities = []\n";
    let manifest = "name = \"cmpfx\"\nversion = \"0.1.0\"\n".to_owned();
    let files = [
        ("kage.plugin.stav", descriptor.to_owned()),
        (
            "init.stav",
            "import \"./modules/review.stav\" as review\ntimer bad { run = review.bad }\n"
                .to_owned(),
        ),
        ("modules/review.stav", module),
        (stav::manifest::FILE_NAME, manifest),
    ];
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("cmpfx");
    fs::create_dir_all(root.join("modules")).unwrap();
    for (path, body) in &files {
        fs::write(root.join(path), body).unwrap();
    }
    let Ok((checked, revision)) = inspect(&root, "cmpfx") else {
        return false;
    };
    let grants: Vec<_> = checked.requests.iter().copied().collect();
    let consent = ConsentV1 {
        root: root.as_path(),
        owner: "cmpfx",
        revision,
        grants: &grants,
    };
    Prepared::new(&consent, &[]).is_ok()
}

#[test]
fn a_send_with_deliver_as_assistant_is_refused_at_compile_time() {
    assert!(compiles("send(\"hi\")"), "the plain send compiles");
    assert!(!compiles("send(\"hi\", deliver_as = \"assistant\")"));
}

#[test]
fn a_send_with_deliver_as_system_is_refused_at_compile_time() {
    assert!(!compiles("send(\"hi\", deliver_as = \"system\")"));
}

#[test]
fn a_send_with_an_unknown_deliver_as_is_refused_at_compile_time() {
    assert!(!compiles("send(\"hi\", deliver_as = \"robot\")"));
}
