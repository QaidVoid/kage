//! Engine pins for the emit delivery: compiled fixture packages, the
//! decode surface of the effect unions, the depth counter and the
//! tag rules.

use std::fs;
use std::sync::{Arc, Mutex};

use stav::{CancelToken, Value};

use super::{
    DeliveryOrigin, EmitAction, EmitEngine, MAX_EMIT_DEPTH, decode_emit_variant, hook_input_value,
    reset_depth,
};
use crate::api::{HostLog, LogLevel, SharedHostLog};
use crate::hooks::{EFFECT_BYTES, Fuel, HookRegistry, PAYLOAD_BYTES};
use crate::typed_input::extension::{ConsentV1, Prepared, inspect};

const OWNER: &str = "radio";

/// The owner of the fault-and-lifecycle fixture. Its handlers pin the
/// raise behavior and the host-field spelling of the lifecycle tags.
const FAULTER: &str = "boom";

/// The owner of the subscriber package. It declares no events of its
/// own; its handlers listen to the first package's custom event.
const SECOND: &str = "ear";

/// A package with no context grant, so the conversation gate is
/// observable from the outside.
const UNGRANTED: &str = "mute";

/// The emitting fixture. `radio:ping` is a custom event the descriptor
/// declares; the handlers cover the plain and tagged delivery shapes,
/// the self-emit chain and the relay.
const MODULE: &str = "\
fn plain(text: Str) -> List<ObserveEffect> = [note(\"plain #{text}\")]
fn tagged(input: HookInput) -> List<ObserveEffect> =
  match input {
    emitted(origin, emitter, event, matched, data) => [note(\"emitted #{origin} #{emitter} #{event} #{matched} #{data}\")],
    host(event, matched, payload) => [note(\"host #{event} #{matched} #{payload}\")],
    turn_end(index, had_tool_calls) => [note(\"turn_end #{index} #{had_tool_calls}\")],
    agent_end(ok) => [note(\"agent_end #{ok}\")],
  }
fn again(input: HookInput) -> List<ObserveEffect> = [emit(\"turn_start\", \"\", \"{}\")]
fn relay(text: Str) -> List<ObserveEffect> = [note(\"relay #{text}\"), emit(\"radio:ping\", \"Tick\", text)]
";

const ENTRY: &str = "\
import \"./modules/review.stav\" as review
hook plain { run = review.plain }
hook tagged { run_event = review.tagged }
hook again { run_event = review.again }
hook relay { run = review.relay }
hook watcher { run_event = review.tagged }
";

const DESCRIPTOR: &str = "\
descriptor_version = 1
api = 1
capabilities = [hook_events, context]
hooks = {
  plain = { event = \"radio:ping\" },
  tagged = { event = \"radio:ping\" },
  again = { event = \"turn_start\" },
  relay = { event = \"user\" },
  watcher = { event = \"user\" },
}
events = {
  \"radio:ping\" = { summary = \"A tick\" },
}
";

/// The fault-and-lifecycle fixture: the raising handler on `tool_call`
/// and the tagged lifecycle listeners whose notes spell the tag they
/// received.
const MODULE_FAULTER: &str = "\
fn boomer(text: Str) -> List<ObserveEffect> = [fail(\"boom #{text}\")]
fn spell(input: HookInput) -> List<ObserveEffect> =
  match input {
    emitted(origin, emitter, event, matched, data) => [note(\"emitted #{origin} #{emitter} #{event} #{matched} #{data}\")],
    host(event, matched, payload) => [note(\"host #{event} #{matched} #{payload}\")],
    turn_end(index, had_tool_calls) => [note(\"turn_end #{index} #{had_tool_calls}\")],
    agent_end(ok) => [note(\"agent_end #{ok}\")],
  }
";

const ENTRY_FAULTER: &str = "\
import \"./modules/review.stav\" as review
hook boomer { run = review.boomer }
hook ender { run_event = review.spell }
hook finisher { run_event = review.spell }
";

const DESCRIPTOR_FAULTER: &str = "\
descriptor_version = 1
api = 1
capabilities = [hook_events, context]
hooks = {
  boomer = { event = \"tool_call\" },
  ender = { event = \"turn_end\" },
  finisher = { event = \"agent_end\" },
}
";

/// The subscriber fixture: three listeners on the first package's
/// custom event, two patterned and one patternless.
const MODULE_SECOND: &str = "\
fn listen(text: Str) -> List<ObserveEffect> = [note(\"listen #{text}\")]
fn other(text: Str) -> List<ObserveEffect> = [note(\"other #{text}\")]
fn free(text: Str) -> List<ObserveEffect> = [note(\"free #{text}\")]
";

const ENTRY_SECOND: &str = "\
import \"./modules/review.stav\" as review
hook listen { run = review.listen }
hook other { run = review.other }
hook free { run = review.free }
";

const DESCRIPTOR_SECOND: &str = "\
descriptor_version = 1
api = 1
capabilities = [hook_events, context]
hooks = {
  listen = { event = \"radio:ping\", pattern = \"Tick\" },
  other = { event = \"radio:ping\", pattern = \"Tock\" },
  free = { event = \"radio:ping\" },
}
";

/// The ungranted fixture: no context capability, one grant-free hook
/// so the descriptor is not empty.
const MODULE_MUTE: &str = "\
fn quiet(text: Str) -> List<ObserveEffect> = [note(\"quiet #{text}\")]
";

const ENTRY_MUTE: &str = "\
import \"./modules/review.stav\" as review
hook quiet { run = review.quiet }
";

const DESCRIPTOR_MUTE: &str = "\
descriptor_version = 1
api = 1
capabilities = [hook_events]
hooks = {
  quiet = { event = \"turn_start\" },
}
";

/// What the host sink saw.
#[derive(Default, Clone)]
struct Recorded {
    warns: Vec<String>,
    errors: Vec<String>,
}

/// A sink that splits the log levels into a shared recording.
struct Forwarder(Arc<Mutex<Recorded>>);

impl HostLog for Forwarder {
    fn notify(&mut self, _message: &str) {}

    fn log(&mut self, level: LogLevel, message: &str) {
        let mut seen = self.0.lock().unwrap();
        if level == LogLevel::Error {
            seen.errors.push(message.to_owned());
        }
        if level == LogLevel::Warn {
            seen.warns.push(message.to_owned());
        }
    }
}

/// A shared sink and the recording it fills.
fn sink() -> (SharedHostLog, Arc<Mutex<Recorded>>) {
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
    let (descriptor, revision) = inspect(&root, owner).unwrap();
    let grants: Vec<_> = descriptor.requests.iter().copied().collect();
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

/// One fixture package: descriptor, entry, module and manifest.
fn package(
    owner: &'static str,
    descriptor: &'static str,
    entry: &'static str,
    module: &'static str,
) -> Prepared {
    let manifest = format!("name = \"{owner}\"\nversion = \"0.1.0\"\n");
    package_files(
        owner,
        &[
            ("kage.plugin.stav", descriptor.to_owned()),
            ("init.stav", entry.to_owned()),
            ("modules/review.stav", module.to_owned()),
            (stav::manifest::FILE_NAME, manifest),
        ],
    )
}

/// The emitting fixture package.
fn radio() -> Prepared {
    package(OWNER, DESCRIPTOR, ENTRY, MODULE)
}

/// The fault-and-lifecycle fixture package.
fn boomer() -> Prepared {
    package(FAULTER, DESCRIPTOR_FAULTER, ENTRY_FAULTER, MODULE_FAULTER)
}

/// The subscriber fixture package.
fn ear() -> Prepared {
    package(SECOND, DESCRIPTOR_SECOND, ENTRY_SECOND, MODULE_SECOND)
}

/// The ungranted fixture package.
fn mute() -> Prepared {
    package(UNGRANTED, DESCRIPTOR_MUTE, ENTRY_MUTE, MODULE_MUTE)
}

/// An engine over the given packages: the packages' events are
/// declared and their hook layers merged in load order first, exactly
/// like the host load path.
fn engine_of(packages: Vec<Prepared>) -> (EmitEngine, Arc<Mutex<HookRegistry>>) {
    let registry = Arc::new(Mutex::new(HookRegistry::default()));
    let mut arc_packages = Vec::new();
    for (layer, prepared) in packages.into_iter().enumerate() {
        {
            let mut hooks = registry.lock().unwrap();
            hooks.declare_events(&prepared.registration().events);
            hooks
                .merge_layer(&prepared.registration().hooks, (layer + 1) as u64)
                .unwrap();
        }
        arc_packages.push(Arc::new(prepared));
    }
    let (shared, _recorded) = sink();
    let engine = EmitEngine::new(Arc::clone(&registry), arc_packages, shared);
    (engine, registry)
}

/// One emit of the engine's action shape.
fn emit_action(event: &str, pattern: &str, payload: &str) -> EmitAction {
    EmitAction {
        event: event.to_owned(),
        pattern: pattern.to_owned(),
        payload: payload.to_owned(),
    }
}

#[test]
fn an_emit_decodes_on_every_effect_union() {
    for ty in ["ObserveEffect", "CommandEffect", "TimerEffect"] {
        let emit = decode_emit_variant(
            ty,
            "emit",
            &[("event".to_owned(), Value::Str("radio:ping".to_owned()))],
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            emit,
            EmitAction {
                event: "radio:ping".to_owned(),
                pattern: String::new(),
                payload: "{}".to_owned(),
            }
        );
    }
    let full = decode_emit_variant(
        "CommandEffect",
        "emit",
        &[
            ("event".to_owned(), Value::Str("turn_start".to_owned())),
            ("pattern".to_owned(), Value::Str("Tick".to_owned())),
            ("payload".to_owned(), Value::Str("{\"n\":1}".to_owned())),
        ],
    )
    .unwrap()
    .unwrap();
    assert_eq!(full.event, "turn_start");
    assert_eq!(full.pattern, "Tick");
    assert_eq!(full.payload, "{\"n\":1}");
}

#[test]
fn an_emit_outside_the_unions_or_name_falls_through() {
    for (ty, name) in [
        ("SessionEffect", "note"),
        ("ObserveEffect", "observe"),
        ("TimerEffect", "schedule"),
    ] {
        assert!(
            decode_emit_variant(
                ty,
                name,
                &[("event".to_owned(), Value::Str("radio:ping".to_owned()))]
            )
            .unwrap()
            .is_none(),
            "{ty} {name} falls through"
        );
    }
    assert!(
        decode_emit_variant(
            "ObserveEffect",
            "emit",
            &[("event".to_owned(), Value::Bool(true))]
        )
        .is_err(),
        "a non-string event is refused"
    );
    assert!(
        decode_emit_variant(
            "ObserveEffect",
            "emit",
            &[("pattern".to_owned(), Value::Str("Tick".to_owned()))]
        )
        .is_err(),
        "a missing event is refused"
    );
}

#[test]
fn an_emit_field_outside_its_shape_or_window_faults() {
    let fault = |field: &str, value: String| {
        let mut fields = vec![
            ("event".to_owned(), Value::Str("user".to_owned())),
            ("pattern".to_owned(), Value::Str(String::new())),
            ("payload".to_owned(), Value::Str("{}".to_owned())),
        ];
        assert!(decode_emit_variant("ObserveEffect", "emit", &fields).is_ok());
        let slot = fields.iter_mut().find(|(name, _)| name == field).unwrap();
        slot.1 = Value::Str(value);
        assert!(
            decode_emit_variant("ObserveEffect", "emit", &fields).is_err(),
            "{field}"
        );
    };
    fault("event", "x".repeat(EFFECT_BYTES + 1));
    fault("pattern", "x".repeat(EFFECT_BYTES + 1));
    fault("payload", "y".repeat(PAYLOAD_BYTES + 1));
    fault("pattern", "a\nb".to_owned());
}

/// Deliver one host fire to the registry's handlers the way the host
/// leg does, returning the outcome the dispatch recorded.
fn host_fire(
    registry: &Arc<Mutex<HookRegistry>>,
    packages: &[Arc<Prepared>],
    event: &str,
    matched: Option<&str>,
    payload: &str,
) -> crate::hooks::Outcome {
    let dispatch = registry.lock().unwrap().begin(event, matched);
    let fuel = Fuel::budget();
    let cancel = CancelToken::new();
    dispatch.run(payload, None, 1, fuel, |entry, payload, fuel| {
        let package = packages
            .iter()
            .find(|p| p.registration().owner == entry.provenance.owner)
            .ok_or_else(|| crate::hooks::Fault::Raised("no package".to_owned()))?;
        let local = entry.id.rsplit('.').next().unwrap_or(entry.id.as_str());
        if package.registration().tagged_hooks.contains(local) {
            let value = hook_input_value(event, matched, payload, DeliveryOrigin::Host, None);
            package.call_hook_tagged(
                &entry.handler,
                dispatch.mode(),
                value,
                fuel.deadline,
                &cancel,
            )
        } else {
            package.call_hook(
                &entry.handler,
                dispatch.mode(),
                payload,
                fuel.deadline,
                &cancel,
            )
        }
    })
}

#[test]
fn nested_emits_are_capped_and_the_depth_recovers() {
    let (mut engine, _registry) = engine_of(vec![radio(), boomer(), ear()]);
    let outcome = engine.emit(OWNER, &emit_action("turn_start", "", "{}"));
    let flat = outcome.flatten();
    assert_eq!(
        flat.len(),
        MAX_EMIT_DEPTH + 1,
        "16 deliveries run and the 17th is refused"
    );
    assert!(
        flat[..MAX_EMIT_DEPTH]
            .iter()
            .all(|level| level.ran == vec![format!("{OWNER}.again")])
    );
    let refused = flat[MAX_EMIT_DEPTH];
    assert_eq!(refused.ran, Vec::<String>::new());
    assert_eq!(refused.refusals, vec!["emit: nested deeper than 16"]);
    assert_eq!(*engine.depth().lock().unwrap(), 0);
}

#[test]
fn a_faulting_handler_keeps_the_emit_depth_stable() {
    let (mut engine, _registry) = engine_of(vec![radio(), boomer(), ear()]);
    let outcome = engine.emit(OWNER, &emit_action("tool_call", "", "{}"));
    let flat = outcome.flatten();
    assert_eq!(flat.len(), 1);
    assert_eq!(
        flat[0].failures,
        vec![crate::hooks::HandlerFault {
            owner: FAULTER.to_owned(),
            handler: format!("{FAULTER}.boomer"),
            fault: crate::hooks::Fault::Raised("hook call failed".to_owned()),
        }]
    );
    assert_eq!(
        *engine.depth().lock().unwrap(),
        0,
        "the fault leaked nothing"
    );
    let chain = engine.emit(OWNER, &emit_action("turn_start", "", "{}"));
    assert_eq!(chain.flatten().len(), MAX_EMIT_DEPTH + 1);
    assert_eq!(*engine.depth().lock().unwrap(), 0);
}

#[test]
fn reset_clears_a_leaked_emit_depth() {
    let (mut engine, _registry) = engine_of(vec![radio(), boomer(), ear()]);
    *engine.depth().lock().unwrap() = MAX_EMIT_DEPTH;
    let refused = engine.emit(OWNER, &emit_action("turn_start", "", "{}"));
    assert_eq!(refused.flatten().len(), 1);
    assert_eq!(
        refused.refusals,
        vec!["emit: nested deeper than 16"],
        "a leaked depth refuses every emit"
    );
    reset_depth(engine.depth());
    let recovered = engine.emit(OWNER, &emit_action("turn_start", "", "{}"));
    assert_eq!(recovered.flatten().len(), MAX_EMIT_DEPTH + 1);
    assert_eq!(*engine.depth().lock().unwrap(), 0);
}

#[test]
fn emitted_data_reaches_other_handlers_as_plain_data() {
    let (mut engine, registry) = engine_of(vec![radio(), boomer(), ear()]);
    let before = registry.lock().unwrap().count("radio:ping");
    let outcome = engine.emit(OWNER, &emit_action("radio:ping", "Tick", "{\"n\":3}"));
    assert!(outcome.refusals.is_empty());
    assert_eq!(
        outcome.ran,
        vec![
            format!("{OWNER}.plain"),
            format!("{OWNER}.tagged"),
            format!("{SECOND}.free"),
            format!("{SECOND}.listen"),
        ],
        "the Tock listener does not match"
    );
    assert_eq!(outcome.notes[0].text, "plain {\"n\":3}");
    assert_eq!(
        outcome.notes[1].text,
        "emitted emitted radio radio:ping Tick {\"n\":3}"
    );
    assert_eq!(outcome.notes[2].text, "free {\"n\":3}");
    assert_eq!(outcome.notes[3].text, "listen {\"n\":3}");
    assert_eq!(
        registry.lock().unwrap().count("radio:ping"),
        before,
        "delivery registers nothing"
    );
    let empty = engine.emit(OWNER, &emit_action("radio:ping", "", "{\"n\":3}"));
    assert_eq!(
        empty.ran,
        vec![
            format!("{OWNER}.plain"),
            format!("{OWNER}.tagged"),
            format!("{SECOND}.free"),
        ],
        "an empty pattern matches only patternless handlers"
    );
}

#[test]
fn an_emitted_user_delivery_carries_data_and_matches_the_pattern() {
    let (mut engine, _registry) = engine_of(vec![radio(), boomer(), ear()]);
    let outcome = engine.emit(OWNER, &emit_action("user", "greeting", "{\"text\":\"hi\"}"));
    assert!(outcome.refusals.is_empty(), "{:?}", outcome.refusals);
    assert_eq!(
        outcome.ran,
        vec![format!("{OWNER}.relay"), format!("{OWNER}.watcher")]
    );
    assert_eq!(outcome.notes[0].text, "relay {\"text\":\"hi\"}");
    assert_eq!(
        outcome.notes[1].text,
        "emitted emitted radio user greeting {\"text\":\"hi\"}"
    );
    let nested = &outcome.nested[0];
    assert_eq!(nested.event, "radio:ping");
    assert_eq!(nested.emitter, OWNER);
    assert_eq!(nested.matched, "Tick");
    assert_eq!(
        nested
            .notes
            .iter()
            .map(|note| note.text.as_str())
            .collect::<Vec<_>>(),
        vec![
            "plain {\"text\":\"hi\"}",
            "emitted emitted radio radio:ping Tick {\"text\":\"hi\"}",
            "free {\"text\":\"hi\"}",
            "listen {\"text\":\"hi\"}",
        ],
        "the relay's pattern reaches the other packages' listeners"
    );
}

#[test]
fn a_gated_event_without_context_warns_once_and_delivers_nothing() {
    let (shared, recorded) = sink();
    let registry = Arc::new(Mutex::new(HookRegistry::default()));
    let mut engine = EmitEngine::new(
        Arc::clone(&registry),
        vec![Arc::new(radio()), Arc::new(boomer()), Arc::new(mute())],
        shared,
    );
    for (layer, prepared) in [radio(), boomer(), ear(), mute()].into_iter().enumerate() {
        let mut hooks = registry.lock().unwrap();
        hooks.declare_events(&prepared.registration().events);
        hooks
            .merge_layer(&prepared.registration().hooks, (layer + 1) as u64)
            .unwrap();
    }
    let outcome = engine.emit(UNGRANTED, &emit_action("user", "", "{\"text\":\"hi\"}"));
    assert!(outcome.warned);
    assert!(outcome.ran.is_empty());
    let again = engine.emit(UNGRANTED, &emit_action("user", "", "{\"text\":\"ho\"}"));
    assert!(again.warned);
    let seen = recorded.lock().unwrap().clone();
    assert_eq!(seen.warns.len(), 1, "{:?}", seen.warns);
    assert!(
        seen.warns[0].contains("needs the context capability"),
        "{:?}",
        seen.warns
    );
    let granted = engine.emit(OWNER, &emit_action("user", "", "{\"text\":\"hi\"}"));
    assert!(!granted.warned);
    assert!(granted.ran.contains(&format!("{OWNER}.relay")));
}

#[test]
fn a_host_delivery_spells_the_host_tag_and_an_emitted_one_the_emitted_tag() {
    let (mut engine, registry) = engine_of(vec![radio(), boomer()]);
    let packages = vec![Arc::new(radio()), Arc::new(boomer())];
    let host = host_fire(&registry, &packages, "user", Some("greeting"), "{\"p\":1}");
    assert_eq!(
        host.notes
            .iter()
            .map(|note| note.text.as_str())
            .collect::<Vec<_>>(),
        vec!["relay {\"p\":1}", "host user greeting {\"p\":1}"],
        "the same handler takes the host tag on a host fire"
    );
    let emitted = engine.emit(OWNER, &emit_action("user", "greeting", "{\"p\":1}"));
    assert_eq!(
        emitted.notes[1].text, "emitted emitted radio user greeting {\"p\":1}",
        "and the emitted tag on an emitted fire"
    );
}

#[test]
fn a_host_turn_end_delivery_spells_its_fields_with_a_host_tag_fallback() {
    let (mut engine, registry) = engine_of(vec![radio(), boomer()]);
    let packages = vec![Arc::new(radio()), Arc::new(boomer())];
    let typed = host_fire(
        &registry,
        &packages,
        "turn_end",
        None,
        "{\"index\":3,\"had_tool_calls\":true}",
    );
    assert_eq!(
        typed
            .notes
            .iter()
            .map(|note| note.text.as_str())
            .collect::<Vec<_>>(),
        vec!["turn_end 3 true"],
        "the host fire spells the typed fields"
    );
    let fallback = host_fire(&registry, &packages, "turn_end", None, "{\"junk\":1}");
    assert_eq!(
        fallback.notes[0].text, "host turn_end  {\"junk\":1}",
        "a payload without the host fields takes the host tag"
    );
    let agent = host_fire(&registry, &packages, "agent_end", None, "{\"ok\":false}");
    assert_eq!(
        agent.notes[0].text, "agent_end false",
        "a host agent_end fire spells its typed field"
    );
    let emitted_agent = engine.emit(FAULTER, &emit_action("agent_end", "", "{\"ok\":false}"));
    assert_eq!(
        emitted_agent.notes[0].text, "emitted emitted boom agent_end  {\"ok\":false}",
        "an emitted agent_end never takes the host tag"
    );
    let emitted_turn_end = engine.emit(FAULTER, &emit_action("turn_end", "", "{}"));
    assert_eq!(
        emitted_turn_end.notes[0].text, "emitted emitted boom turn_end  {}",
        "an emitted turn_end never takes the host tag"
    );
}
