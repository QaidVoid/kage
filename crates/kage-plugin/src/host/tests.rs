use std::sync::mpsc;

use super::*;
use crate::session_effects::SessionPerformer;
use crate::testing::{RecordingSink, recording_sink};

const WAIT: Duration = Duration::from_secs(10);

/// A project with packages on disk, loaded by [`Project::load`].
struct Project {
    dir: tempfile::TempDir,
    sources: Vec<PackageSource>,
}

/// A loaded project with everything a test looks at.
struct Loaded {
    host: PackageHost,
    log: RecordingSink,
    status: SharedStatus,
}

impl Project {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            sources: Vec::new(),
        }
    }

    /// Add a package that is granted what it asks for. `descriptor`
    /// follows the capabilities, and `entry` names handlers of `module`
    /// as `m.<name>`.
    fn package(
        mut self,
        name: &str,
        grants: &[Capability],
        descriptor: &str,
        module: &str,
        entry: &str,
    ) -> Self {
        let dir = self.dir.path().join(name);
        std::fs::create_dir_all(dir.join("modules")).unwrap();
        let names: Vec<_> = grants.iter().map(|grant| grant.name()).collect();
        let files = [
            (
                "stav.pkg.stav",
                format!("name = \"{name}\"\nversion = \"0.1.0\"\n"),
            ),
            (
                "kage.plugin.stav",
                format!(
                    "descriptor_version = 1\napi = 1\ncapabilities = [{}]\n{descriptor}\n",
                    names.join(", ")
                ),
            ),
            ("modules/m.stav", format!("{module}\n")),
            (
                "init.stav",
                format!("import \"./modules/m.stav\" as m\n{entry}\n"),
            ),
        ];
        for (file, text) in files {
            std::fs::write(dir.join(file), text).unwrap();
        }
        self.sources.push(PackageSource {
            name: name.to_owned(),
            dir,
            grants: grants.to_vec(),
        });
        self
    }

    fn load(&self) -> Loaded {
        let (log, sink) = recording_sink();
        let status = crate::status::shared_status();
        let host = PackageHost::load(
            &self.sources,
            crate::registry::shared_registry(),
            crate::hooks::shared_hook_registry(),
            Arc::clone(&status),
            sink,
            "\\",
        )
        .unwrap();
        Loaded { host, log, status }
    }
}

impl Loaded {
    fn clean(self) -> Self {
        assert_eq!(self.host.errors(), [] as [&str; 0]);
        self
    }

    fn badge(&self, package: &str) -> Option<String> {
        lock(&self.status).get(package).cloned()
    }

    /// Wait until `package` shows the badge `text`.
    fn until_badge(&self, package: &str, text: &str) {
        let deadline = Instant::now() + WAIT;
        while self.badge(package).as_deref() != Some(text) {
            assert!(Instant::now() < deadline, "{:?}", self.badge(package));
            thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Sends every action it performs, and answers reads with `answer`.
struct Sessions {
    seen: mpsc::Sender<(SessionId, SessionAction)>,
    answer: String,
}

impl SessionPerformer for Sessions {
    fn perform(&self, session: SessionId, action: &SessionAction) -> Result<String, String> {
        self.seen.send((session, action.clone())).unwrap();
        Ok(self.answer.clone())
    }
}

const HOOKS: &[Capability] = &[Capability::HookEvents, Capability::SessionStatus];

#[test]
fn a_command_shows_and_inserts_text_for_its_client() {
    let loaded = Project::new()
        .package(
            "demo",
            &[Capability::DraftInsert],
            r#"commands = { hi = { aliases = ["hey"] } }"#,
            r#"fn hi(input: Str) -> List<CommandEffect> = [show("one #{input}"), insert("draft"), show("two")]"#,
            "command hi { run = m.hi }",
        )
        .load()
        .clean();
    let reply = loaded.host.command("hi", " there ", None).unwrap();
    assert_eq!(reply.shown, "one there\ntwo");
    assert_eq!(reply.inserted, "draft");
    assert!(loaded.host.command("demo.hi", "", None).is_ok());
    assert!(loaded.host.command("nope", "", None).is_err());
}

#[test]
fn typed_words_reach_a_command_by_argument_name() {
    let loaded = Project::new()
        .package(
            "demo",
            &[],
            r#"commands = { go = { args = [
                { name = "how", kind = "choice", values = ["fast", "slow"] },
                { name = "loud", kind = "flag" },
                { name = "note", kind = "text", optional = true },
            ] } }"#,
            "fn go(input: Str) -> List<CommandEffect> = [show(input)]",
            "command go { run = m.go }",
        )
        .load()
        .clean();
    let run = |typed| loaded.host.command("demo.go", typed, None);
    let shown = run("fast --loud two words").unwrap().shown;
    assert!(shown.contains("how=fast"), "{shown}");
    assert!(shown.contains("note=two words"), "{shown}");
    assert!(run("sideways").is_err(), "a choice takes its values only");
    assert!(run("").is_err(), "a required argument is missing");
}

#[test]
fn a_package_without_its_grants_is_left_out_and_named() {
    let mut project = Project::new()
        .package(
            "bold",
            HOOKS,
            r#"hooks = { end = { event = "agent_end" } }"#,
            r#"fn end(p: Str) -> List<ObserveEffect> = [badge("x")]"#,
            "hook end { run = m.end }",
        )
        .package(
            "meek",
            &[],
            "",
            "fn hi(input: Str) -> List<CommandEffect> = [show(input)]",
            "command hi { run = m.hi }",
        );
    project.sources[0].grants = vec![Capability::HookEvents];
    let loaded = project.load();
    let errors = loaded.host.errors();
    assert_eq!(errors.len(), 1);
    assert!(errors[0].contains("bold") && errors[0].contains("session_status"));
    assert_eq!(loaded.host.handler_count("agent_end"), 0);
    assert!(loaded.host.command("meek.hi", "", None).is_ok());
}

#[test]
fn an_effect_without_its_capability_is_refused() {
    let loaded = Project::new()
        .package(
            "demo",
            &[],
            "",
            r#"fn hi(input: Str) -> List<CommandEffect> = [badge("x")]"#,
            "command hi { run = m.hi }",
        )
        .load()
        .clean();
    let error = loaded.host.command("demo.hi", "", None).unwrap_err();
    assert!(error.contains("session_status"), "{error}");
    assert_eq!(loaded.badge("demo"), None);
}

#[test]
fn an_event_reaches_its_handlers_with_its_payload() {
    let loaded = Project::new()
        .package(
            "demo",
            HOOKS,
            r#"hooks = { end = { event = "agent_end" } }"#,
            r#"fn end(input: HookInput) -> List<ObserveEffect> = match input {
                agent_end(ok) => [badge("ok #{ok}")],
                _ => [],
            }"#,
            "hook end { run_event = m.end }",
        )
        .load()
        .clean();
    assert_eq!(loaded.host.handler_count("agent_end"), 1);
    loaded
        .host
        .notify("agent_end", &serde_json::json!({ "ok": true }), None);
    loaded.host.settle(WAIT);
    assert_eq!(loaded.badge("demo").as_deref(), Some("ok true"));
}

#[test]
fn an_emitted_event_reaches_another_package() {
    let context = &[
        Capability::HookEvents,
        Capability::SessionStatus,
        Capability::Context,
    ];
    let loaded = Project::new()
        .package(
            "ears",
            context,
            r#"hooks = { on = { event = "mouth:said" } }"#,
            "fn on(p: Str) -> List<ObserveEffect> = [badge(p)]",
            "hook on { run = m.on }",
        )
        .package(
            "mouth",
            context,
            r#"events = { "mouth:said" = { summary = "something was said" } }"#,
            r#"fn say(input: Str) -> List<CommandEffect> = [emit("mouth:said", "", input)]"#,
            "command say { run = m.say }",
        )
        .load()
        .clean();
    loaded.host.command("mouth.say", "boo", None).unwrap();
    loaded.host.settle(WAIT);
    assert_eq!(loaded.badge("ears").as_deref(), Some("boo"));
}

#[test]
fn handlers_that_emit_to_each_other_forever_stop() {
    let loaded = Project::new()
        .package(
            "echo",
            &[Capability::HookEvents, Capability::Context],
            r#"events = { "echo:again" = { summary = "again" } }
hooks = { on = { event = "echo:again" } }"#,
            r#"fn go(input: Str) -> List<CommandEffect> = [emit("echo:again")]
fn on(p: Str) -> List<ObserveEffect> = [emit("echo:again")]"#,
            "command go { run = m.go }\nhook on { run = m.on }",
        )
        .load()
        .clean();
    loaded.host.command("echo.go", "", None).unwrap();
    loaded.host.settle(WAIT);
    let logs = loaded.log.snapshot().logs;
    assert_eq!(logs.len(), 1);
    assert!(logs[0].1.contains("events deep"), "{logs:?}");
}

#[test]
fn a_transform_that_fails_keeps_the_payload_of_the_others() {
    let context = &[Capability::HookEvents, Capability::Context];
    let hook = |priority| {
        format!("hooks = {{ t = {{ event = \"transform_context\", priority = {priority} }} }}")
    };
    let loaded = Project::new()
        .package(
            "good",
            context,
            &hook(2),
            r#"fn t(p: Str) -> Str = "[1]""#,
            "transform t { run = m.t }",
        )
        .package(
            "bad",
            context,
            &hook(1),
            r#"fn t(p: Str) -> Str = "not json""#,
            "transform t { run = m.t }",
        )
        .load()
        .clean();
    let out = loaded
        .host
        .transform("transform_context", serde_json::json!([]));
    assert_eq!(out, serde_json::json!([1]));
    assert_eq!(loaded.log.snapshot().logs.len(), 1);
}

#[test]
fn the_first_guard_that_objects_decides() {
    let guard = |priority| {
        format!("hooks = {{ g = {{ event = \"session_before_switch\", priority = {priority} }} }}")
    };
    let loaded = Project::new()
        .package(
            "open",
            HOOKS,
            &guard(3),
            "fn g(target: Str) -> Option<GuardEffect> = none",
            "guard g { run = m.g }",
        )
        .package(
            "lock",
            HOOKS,
            &guard(2),
            r#"fn g(target: Str) -> Option<GuardEffect> = if target == "a" { deny("locked") } else { tighten("b") }"#,
            "guard g { run = m.g }",
        )
        .load()
        .clean();
    let owner = Some("lock".to_owned());
    assert_eq!(
        loaded.host.decide("session_before_switch", "a"),
        SessionOpDecision::Cancel {
            reason: "locked".to_owned(),
            owner: owner.clone(),
        }
    );
    assert_eq!(
        loaded.host.decide("session_before_switch", "c"),
        SessionOpDecision::Patch {
            target: "b".to_owned(),
            owner,
        }
    );
}

#[test]
fn a_repeating_timer_runs_until_it_is_cancelled() {
    let loaded = Project::new()
        .package(
            "tick",
            &[Capability::SessionStatus],
            "",
            r#"fn start(input: Str) -> List<CommandEffect> = [repeat("beat", "on", 50), defer("stop", "", 220)]
fn beat(p: Str) -> List<TimerEffect> = [badge(p), note(p)]
fn stop(p: Str) -> List<TimerEffect> = [cancel("beat"), badge("off")]"#,
            "command start { run = m.start }\ntimer beat { run = m.beat }\ntimer stop { run = m.stop }",
        )
        .load()
        .clean();
    loaded.host.command("tick.start", "", None).unwrap();
    loaded.until_badge("tick", "on");
    loaded.until_badge("tick", "off");
    let beats = loaded.log.snapshot().notifications.len();
    assert!(beats >= 1);
    thread::sleep(Duration::from_millis(120));
    assert_eq!(loaded.log.snapshot().notifications.len(), beats);
    assert_eq!(loaded.badge("tick").as_deref(), Some("off"));
}

#[test]
fn a_read_hands_its_result_to_the_timer_it_names() {
    let loaded = Project::new()
        .package(
            "peek",
            &[Capability::SessionStatus],
            "",
            r#"fn go(input: Str) -> List<CommandEffect> = [read_usage("got")]
fn got(p: Str) -> List<TimerEffect> = [badge(p)]"#,
            "command go { run = m.go }\ntimer got { run = m.got }",
        )
        .load()
        .clean();
    let error = loaded.host.command("peek.go", "", None).unwrap_err();
    assert!(error.contains("no session"), "{error}");
    let (seen, actions) = mpsc::channel();
    loaded.host.attach_sessions(Box::new(Sessions {
        seen,
        answer: "42".to_owned(),
    }));
    let session = SessionId::new();
    loaded.host.command("peek.go", "", Some(session)).unwrap();
    assert_eq!(actions.recv().unwrap().0, session);
    loaded.until_badge("peek", "42");
}

#[test]
fn a_slow_handler_gets_message_deltas_joined() {
    let context = &[Capability::HookEvents, Capability::Context];
    let loaded = Project::new()
        .package(
            "deltas",
            context,
            r#"hooks = { on = { event = "message_update" } }"#,
            "fn on(p: Str) -> List<ObserveEffect> = [note(p)]",
            "hook on { run = m.on }",
        )
        .load()
        .clean();
    for delta in ["a", "b", "c", "d"] {
        let payload = serde_json::json!({ "id": "m1", "delta": delta });
        loaded.host.notify("message_update", &payload, None);
    }
    loaded.host.settle(WAIT);
    let text: String = loaded
        .log
        .snapshot()
        .notifications
        .iter()
        .map(|note| {
            let note: Json = serde_json::from_str(note).unwrap();
            note["delta"].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(text, "abcd");
}
