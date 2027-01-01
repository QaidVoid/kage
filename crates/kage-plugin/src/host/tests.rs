use std::fmt::Write as _;
use std::sync::mpsc;

use kage_core::highlight::HlSpec;
use kage_core::options::OptionValue;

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
    slots: Slots,
    options: Options,
    mcp_restarts: SharedMcpRestart,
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
        let mut plain = Vec::new();
        let mut scoped = String::new();
        for grant in grants {
            match grant {
                Capability::Net(host) => writeln!(scoped, "hosts = [\"{host}\"]").unwrap(),
                Capability::Env(name) => writeln!(scoped, "env = [\"{name}\"]").unwrap(),
                Capability::Run(name) => writeln!(scoped, "programs = [\"{name}\"]").unwrap(),
                grant => plain.push(grant.name()),
            }
        }
        let files = [
            (
                "stav.pkg.stav",
                format!("name = \"{name}\"\nversion = \"0.1.0\"\n"),
            ),
            (
                "kage.plugin.stav",
                format!(
                    "descriptor_version = 1\napi = 1\ncapabilities = [{}]\n{scoped}{descriptor}\n",
                    plain.join(", ")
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
        self.load_after(None)
    }

    /// Load the packages over the ones `previous` runs.
    fn load_after(&self, previous: Option<&PackageHost>) -> Loaded {
        let (log, sink) = recording_sink();
        let status = crate::status::shared_status();
        let options = Options {
            store: Arc::default(),
            themes: Some(Arc::new(TwoThemes)),
            highlights: Arc::default(),
            sink,
        };
        let mcp_restarts = crate::mcp::shared_mcp_restart();
        let slots = Slots::default();
        let tables = Tables {
            registry: crate::registry::shared_registry(),
            hooks: crate::hooks::shared_hook_registry(),
            status: Arc::clone(&status),
            slots: slots.clone(),
            options: options.clone(),
            mcp_restarts: Arc::clone(&mcp_restarts),
            paths: Paths {
                project: Some(self.dir.path().to_path_buf()),
                stores: Some(self.dir.path().join("stores")),
            },
            hidden_env: vec!["*_TOKEN".to_owned()],
        };
        let host = PackageHost::load(&self.sources, tables, "\\", previous).unwrap();
        Loaded {
            host,
            log,
            status,
            slots,
            options,
            mcp_restarts,
        }
    }
}

impl Loaded {
    fn clean(self) -> Self {
        assert_eq!(self.host.errors(), [] as [&str; 0]);
        self
    }

    /// Run a command for a client that dismisses every dialog.
    fn command(
        &self,
        name: &str,
        typed: &str,
        session: Option<SessionId>,
    ) -> Result<CommandReply, String> {
        self.host.command(name, typed, session, &|_, _| Ok(None))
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

/// The themes `default` and `kage-dawn`, which both style `KageMuted`.
struct TwoThemes;

impl crate::ThemeResolver for TwoThemes {
    fn names(&self) -> Vec<String> {
        vec!["default".to_owned(), "kage-dawn".to_owned()]
    }

    fn groups(&self, name: &str) -> Result<crate::ThemeBase, String> {
        let muted = HlSpec {
            fg: Some(if name == "default" { "gray" } else { "blue" }.to_owned()),
            ..HlSpec::default()
        };
        Ok(crate::ThemeBase {
            transparent: false,
            groups: [("KageMuted".to_owned(), muted)].into(),
        })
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

    fn environment(&self, _: SessionId) -> Environment {
        let mut vars = std::env::vars_os().collect::<Vec<_>>();
        vars.push(("REGION".into(), "north".into()));
        vars.push(("ONE_TOKEN".into(), "1".into()));
        vars.push(("TWO_TOKEN".into(), "2".into()));
        Environment::captured(vars)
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
    let reply = loaded.command("hi", " there ", None).unwrap();
    assert_eq!(reply.shown, "one there\ntwo");
    assert_eq!(reply.inserted, "draft");
    assert!(loaded.command("demo.hi", "", None).is_ok());
    assert!(loaded.command("nope", "", None).is_err());
}

#[test]
fn a_protected_command_cannot_be_replaced() {
    let load = |name: &str| {
        let meta = format!("commands = {{ {name} = {{ replaces = true }} }}");
        let entry = format!("command {name} {{ run = m.go }}");
        let module = "fn go(input: Str) -> List<CommandEffect> = [show(input)]";
        Project::new()
            .package("demo", &[], &meta, module, &entry)
            .load()
    };
    assert!(load("new").clean().command("new", "", None).is_ok());
    let loaded = load("permission");
    assert!(loaded.host.errors()[0].contains("No package replaces"));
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
    let run = |typed| loaded.command("demo.go", typed, None);
    let shown = run("fast --loud two words").unwrap().shown;
    assert!(shown.contains("how=fast"), "{shown}");
    assert!(shown.contains("note=two words"), "{shown}");
    assert!(run("sideways").is_err(), "a choice takes its values only");
    assert!(run("").is_err(), "a required argument is missing");
}

#[test]
fn a_command_continues_with_the_answers_to_its_dialogs() {
    let project = Project::new().package(
        "demo",
        &[],
        "commands = { go = {} }",
        r##"
fn go(input: Str) -> List<CommandEffect> = [
  ask(pick("Fruit", [{ label = "Apple", value = "a" }, { label = "Pear" }]), next = picked),
  show("last"),
]
fn picked(state: Str, answer: Option<Str>) -> List<CommandEffect> = match answer {
  none => [show("nothing")]
  fruit => [ask(confirm("Eat", "Eat #{fruit}?"), state = fruit, next = eaten)]
}
fn eaten(fruit: Str, answer: Option<Str>) -> List<CommandEffect> = [show("#{fruit} #{answer ?? "kept"}")]"##,
        "command go { run = m.go }",
    );
    let loaded = project.load().clean();
    let run = |answers: [Option<Json>; 2]| {
        let asked = Mutex::new(Vec::new());
        let show = |kind: &'static str, payload: Json| {
            let mut asked = lock(&asked);
            asked.push((kind, payload));
            Ok(answers[asked.len() - 1].clone())
        };
        let reply = loaded.host.command("demo.go", "", None, &show).unwrap();
        (reply.shown, asked.into_inner().unwrap())
    };

    let (shown, asked) = run([Some("a".into()), Some(true.into())]);
    assert_eq!(shown, "a yes\nlast");
    let select = crate::ui::SelectRequest::from_payload(&asked[0].1).unwrap();
    assert_eq!((asked[0].0, select.items.len()), ("ui.select", 2));
    assert_eq!(select.items[1].value, "Pear");
    let confirm = crate::ui::ConfirmRequest::from_payload(&asked[1].1).unwrap();
    assert_eq!(
        (asked[1].0, confirm.message.as_str()),
        ("ui.confirm", "Eat a?")
    );

    assert_eq!(
        run([Some("a".into()), Some(false.into())]).0,
        "a kept\nlast"
    );
    assert_eq!(run([None, None]).0, "nothing\nlast");
}

#[test]
fn a_command_that_asks_forever_ends() {
    let project = Project::new().package(
        "demo",
        &[],
        "commands = { go = {} }",
        r#"fn go(input: Str) -> List<CommandEffect> = [ask(prompt("Name"), next = again)]
fn again(state: Str, answer: Option<Str>) -> List<CommandEffect> = [ask(prompt("Name"), next = again)]"#,
        "command go { run = m.go }",
    );
    let error = project.load().clean().command("demo.go", "", None);
    assert!(error.unwrap_err().contains("answers"));
}

#[test]
fn a_package_without_its_grants_is_left_out_and_named() {
    let mut project = Project::new()
        .package(
            "bold",
            HOOKS,
            r#"hooks = { end = { event = "agent_end" } }"#,
            r#"fn end(p: Str) -> List<Effect> = [badge("x")]"#,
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
    assert!(loaded.command("meek.hi", "", None).is_ok());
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
    let error = loaded.command("demo.hi", "", None).unwrap_err();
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
            r#"fn end(input: HookInput) -> List<Effect> = match input {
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
            "fn on(p: Str) -> List<Effect> = [badge(p)]",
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
    loaded.command("mouth.say", "boo", None).unwrap();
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
fn on(p: Str) -> List<Effect> = [emit("echo:again")]"#,
            "command go { run = m.go }\nhook on { run = m.on }",
        )
        .load()
        .clean();
    loaded.command("echo.go", "", None).unwrap();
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
fn beat(p: Str) -> List<Effect> = [badge(p), note(p)]
fn stop(p: Str) -> List<Effect> = [cancel("beat"), badge("off")]"#,
            "command start { run = m.start }\ntimer beat { run = m.beat }\ntimer stop { run = m.stop }",
        )
        .load()
        .clean();
    loaded.command("tick.start", "", None).unwrap();
    loaded.until_badge("tick", "on");
    loaded.until_badge("tick", "off");
    let beats = loaded.log.snapshot().notifications.len();
    assert!(beats >= 1);
    thread::sleep(Duration::from_millis(120));
    assert_eq!(loaded.log.snapshot().notifications.len(), beats);
    assert_eq!(loaded.badge("tick").as_deref(), Some("off"));
}

#[test]
fn a_read_hands_its_result_to_next() {
    let loaded = Project::new()
        .package(
            "peek",
            &[Capability::SessionStatus],
            "",
            r"fn go(input: Str) -> List<CommandEffect> = [read_sessions(next = got)]
fn got(state: Str, p: Str) -> List<CommandEffect> = [badge(p)]",
            "command go { run = m.go }",
        )
        .load()
        .clean();
    let error = loaded.command("peek.go", "", None).unwrap_err();
    assert!(error.contains("no session"), "{error}");
    let (seen, actions) = mpsc::channel();
    loaded.host.attach_sessions(Box::new(Sessions {
        seen,
        answer: "42".to_owned(),
    }));
    let session = SessionId::new();
    loaded.command("peek.go", "", Some(session)).unwrap();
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
            "fn on(p: Str) -> List<Effect> = [note(p)]",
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

/// Answers each tool with the text registered for it.
#[derive(Debug)]
struct Canned(&'static [(&'static str, &'static str)]);

impl kage_tools::ToolCaller for Canned {
    fn call(
        &self,
        name: &str,
        input: Json,
        _: &kage_tools::ToolContext<'_>,
    ) -> Result<kage_core::ToolOutput, kage_tools::ToolError> {
        let found = self.0.iter().find(|(tool, _)| *tool == name);
        let (_, text) = found.ok_or_else(|| kage_tools::ToolError::Other("no tool".to_owned()))?;
        Ok(kage_core::ToolOutput {
            text: format!("{text} for {input}"),
            ..kage_core::ToolOutput::default()
        })
    }
}

/// Call the first tool of `host`, which may call the tools of `canned`.
fn call_tool(host: &PackageHost, input: Json, canned: Canned) -> kage_core::ToolOutput {
    let cancel = kage_core::CancelFlag::new();
    let cx = kage_tools::ToolContext::new(std::path::Path::new("/"), &cancel)
        .with_caller(Some(Arc::new(canned)));
    host.tools(false)[0].execute(input, &cx).unwrap()
}

const COUNT: &str = "tools = { count = { description = \"Count words\", risk = \"read\", params = [
    { name = \"path\", description = \"File\" },
    { name = \"unit\", values = [\"word\", \"line\"], optional = true },
] } }";

#[test]
fn a_tool_continues_with_the_answers_of_the_tools_it_called() {
    let project = Project::new().package(
        "words",
        &[Capability::Tools],
        COUNT,
        r##"struct Input { path: Str }
fn run(input: Str) -> ToolReply =
  let parsed: Result<Input, Str> = parseJson(input)
  in match parsed {
  ok(value = i) => ToolReply.call(
    calls = [
      Call { tool = "read", input = toJson({ path = i.path }) },
      Call { tool = "gone" },
    ],
    state = i.path,
    next = finish,
  )
  err(..) => ToolReply.fail("bad input")
}
fn finish(path: Str, answers: List<Answer>) -> ToolReply = match answers[0] {
  ok(text, ..) => ToolReply.done("#{path}: #{text}; #{why(answers[1])}", detail = toJson({ n = 2 }))
  failed(error) => ToolReply.fail(error)
}
fn why(answer: Answer) -> Str = match answer {
  failed(error) => error
  ok(..) => "answered"
}"##,
        "tool count { run = m.run }",
    );
    let loaded = project.load().clean();

    let output = call_tool(
        &loaded.host,
        serde_json::json!({ "path": "a.txt" }),
        Canned(&[("read", "body")]),
    );
    assert_eq!(output.text, r#"a.txt: body for {"path":"a.txt"}; no tool"#);
    assert_eq!(output.structured, Some(serde_json::json!({ "n": 2 })));

    let output = call_tool(&loaded.host, serde_json::json!([]), Canned(&[]));
    assert!(output.is_error);
    assert_eq!(output.text, "bad input");
}

#[test]
fn a_tool_describes_its_input_to_the_model() {
    let project = Project::new().package(
        "words",
        &[Capability::Tools],
        COUNT,
        "fn run(input: Str) -> ToolReply = ToolReply.done(input)",
        "tool count { run = m.run }",
    );
    let loaded = project.load().clean();
    assert!(loaded.host.tools(true).is_empty());
    let tools = loaded.host.tools(false);
    assert_eq!(tools[0].name(), "count");
    assert_eq!(tools[0].risk(), kage_core::Risk::Read);
    assert_eq!(
        tools[0].schema(),
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "File" },
                "unit": { "type": "string", "enum": ["word", "line"] },
            },
            "required": ["path"],
            "additionalProperties": false,
        })
    );
}

#[test]
fn a_new_version_that_does_not_load_leaves_the_one_before_it_in_use() {
    let mut project = Project::new().package(
        "words",
        &[Capability::Tools],
        COUNT,
        "fn run(input: Str) -> ToolReply = ToolReply.done(input)
fn hi(input: Str) -> List<CommandEffect> = [show(input)]",
        "tool count { run = m.run }\ncommand hi { run = m.hi }",
    );
    let first = project.load().clean();
    let module = project.sources[0].dir.join("modules/m.stav");
    std::fs::write(module, "fn run(input: Str) -> ToolReply =").unwrap();

    let second = project.load_after(Some(&first.host));
    let error = &second.host.errors()[0];
    assert!(error.contains("the one before it stays in use"), "{error}");
    assert_eq!(second.command("hi", "there", None).unwrap().shown, "there");
    assert_eq!(second.host.tools(false).len(), 1);

    project.sources[0].grants.clear();
    let revoked = project.load_after(Some(&second.host));
    assert_eq!(revoked.host.errors().len(), 1);
    assert!(revoked.host.packages().is_empty());
}

#[test]
fn a_package_cannot_take_the_tool_name_of_another() {
    let module = "fn run(input: Str) -> ToolReply = ToolReply.done(input)";
    let entry = "tool count { run = m.run }";
    let grants = &[Capability::Tools];
    let project = Project::new()
        .package("first", grants, COUNT, module, entry)
        .package("second", grants, COUNT, module, entry);
    let loaded = project.load();
    assert_eq!(
        loaded.host.errors(),
        ["package `second`: another package has the tool `count`"]
    );
    assert_eq!(loaded.host.tools(false).len(), 1);
}

#[test]
fn a_tool_needs_its_capability() {
    let project = Project::new().package(
        "words",
        &[],
        COUNT,
        "fn run(input: Str) -> ToolReply = ToolReply.done(input)",
        "tool count { run = m.run }",
    );
    let loaded = project.load();
    assert!(loaded.host.tools(false).is_empty());
    let error = &loaded.host.errors()[0];
    assert!(error.contains("Declare the tools capability"), "{error}");
}

#[test]
fn an_option_set_changes_it_and_fires_its_event() {
    let loaded = Project::new()
        .package(
            "opts",
            HOOKS,
            r#"hooks = { on = { event = "option_set", pattern = "input_max_lines" } }"#,
            r#"fn go(input: Str) -> List<CommandEffect> = [set_option("input_max_lines", input)]
fn on(p: Str) -> List<Effect> = [badge(p), read_options(next = got)]
fn got(state: Str, p: Str) -> List<Effect> = [note(p)]"#,
            "command go { run = m.go }\nhook on { run = m.on }",
        )
        .load()
        .clean();
    loaded.command("opts.go", "12", None).unwrap();
    loaded.host.settle(WAIT);
    let event: Json = serde_json::from_str(&loaded.badge("opts").unwrap()).unwrap();
    assert_eq!(event["name"], "input_max_lines");
    assert_eq!(event["new"], 12);
    let read = &loaded.log.snapshot().notifications[0];
    let read: Json = serde_json::from_str(read).unwrap();
    assert_eq!(read["input_max_lines"], 12);

    let error = loaded.command("opts.go", "many", None).unwrap_err();
    assert!(error.contains("an integer from"), "{error}");
}

#[test]
fn handlers_that_set_options_forever_stop() {
    let loaded = Project::new()
        .package(
            "flip",
            HOOKS,
            r#"hooks = { on = { event = "option_set" } }"#,
            r#"fn go(input: Str) -> List<CommandEffect> = [set_option("mouse", "false")]
fn on(p: Str) -> List<Effect> = [note(p), set_option("mouse", if p.contains("\"new\":true") { "false" } else { "true" })]"#,
            "command go { run = m.go }\nhook on { run = m.on }",
        )
        .load()
        .clean();
    loaded.command("flip.go", "", None).unwrap();
    loaded.host.settle(WAIT);
    assert_eq!(loaded.log.snapshot().notifications.len(), EMIT_DEPTH);
}

#[test]
fn a_theme_switch_drops_the_kage_styles_of_a_package() {
    let loaded = Project::new()
        .package(
            "paint",
            &[],
            "",
            r#"fn style(input: Str) -> List<CommandEffect> = [highlight("KageMuted", fg = "red"), highlight("PaintNote", fg = "green", link = "KageMuted"), read_highlight("PaintNote", next = got)]
fn dawn(input: Str) -> List<CommandEffect> = [set_option("theme", "kage-dawn")]
fn bad(input: Str) -> List<CommandEffect> = [highlight("PaintNote", fg = "nope")]
fn got(state: Str, p: Str) -> List<CommandEffect> = [note(p)]"#,
            "command style { run = m.style }\ncommand dawn { run = m.dawn }\ncommand bad { run = m.bad }",
        )
        .load()
        .clean();
    loaded.command("paint.style", "", None).unwrap();
    loaded.host.settle(WAIT);
    assert!(loaded.log.snapshot().notifications[0].contains(r#""fg":"red""#));
    loaded.command("paint.dawn", "", None).unwrap();
    assert_eq!(
        lock(&loaded.options.store).get("theme"),
        Some(&OptionValue::Str("kage-dawn".to_owned()))
    );
    let followed = lock(&loaded.options.highlights).resolve("PaintNote");
    assert_eq!(followed.fg.as_deref(), Some("blue"));
    assert!(loaded.command("paint.bad", "", None).is_err());
}

#[test]
fn a_package_lays_out_a_slot_and_restores_it() {
    use crate::slots::{SlotItem, SlotName, default_spec};

    let project = Project::new().package(
        "bars",
        &[Capability::SessionStatus],
        "commands = { show = {}, clear = {}, wrong = {} }",
        r#"
fn show(input: Str) -> List<CommandEffect> = [
  set_slot("footer", [
    { left = [segment("model")], right = [span("hi", hl = "KageMuted", bold = true)], sep = " | " },
    { left = [span("second")] },
  ]),
  set_slot("start", [{ left = [segment("brand"), span("welcome")] }]),
]
fn clear(input: Str) -> List<CommandEffect> = [clear_slot("footer")]
fn wrong(input: Str) -> List<CommandEffect> = [set_slot("header", [{ left = [segment("clock")] }])]"#,
        "command show { run = m.show }\ncommand clear { run = m.clear }\ncommand wrong { run = m.wrong }",
    );
    let loaded = project.load().clean();
    loaded.command("bars.show", "", None).unwrap();
    let specs = loaded.slots.specs();
    let footer = specs.get(SlotName::Footer);
    assert_eq!(footer.rows.len(), 2);
    assert_eq!(footer.rows[0].left, [SlotItem::Builtin("model")]);
    assert_eq!(footer.rows[0].sep, " | ");
    let SlotItem::Text(span) = &footer.rows[0].right[0] else {
        panic!("not a span: {footer:?}");
    };
    assert_eq!((span.text.as_str(), span.bold), ("hi", true));
    assert_eq!(specs.get(SlotName::Start).lines.len(), 2);

    let sent = serde_json::to_value(&*footer).unwrap();
    assert_eq!(
        serde_json::from_value::<crate::SlotSpec>(sent).unwrap(),
        *footer
    );

    loaded.command("bars.clear", "", None).unwrap();
    let specs = loaded.slots.specs();
    assert_eq!(specs.get(SlotName::Footer), default_spec(SlotName::Footer));
    let error = loaded.command("bars.wrong", "", None).unwrap_err();
    assert!(error.contains("no component `clock`"), "{error}");
}

#[test]
fn restarting_an_mcp_server_needs_its_grant_and_waits_for_its_session() {
    let restart = r"fn go(input: Str) -> List<CommandEffect> = [restart_mcp(input)]";
    let entry = "command go { run = m.go }";
    let loaded = Project::new()
        .package("plain", &[], "", restart, entry)
        .package("ops", &[Capability::Mcp], "", restart, entry)
        .load()
        .clean();
    let session = Some(SessionId::new());
    let error = loaded.command("plain.go", "db", session).unwrap_err();
    assert!(error.contains("`mcp`"), "{error}");
    loaded.command("ops.go", "db", session).unwrap();
    let queued = std::mem::take(&mut *lock(&loaded.mcp_restarts));
    assert_eq!(queued, [(session, "db".to_owned())]);
}

#[test]
fn a_package_keeps_values_that_no_other_package_sees() {
    let keep = r##"
fn put(input: Str) -> List<CommandEffect> = [store("last", input), store("gone", "x"), forget("gone")]
fn get(input: Str) -> List<CommandEffect> = [read_store(next = got)]
fn got(state: Str, all: Map<Str, Str>) -> List<CommandEffect> = [show("#{toJson(all)}")]"##;
    let entry = "command put { run = m.put }\ncommand get { run = m.get }";
    let project =
        Project::new()
            .package("one", &[], "", keep, entry)
            .package("two", &[], "", keep, entry);
    let loaded = project.load().clean();
    loaded.command("one.put", "a \"b\"", None).unwrap();
    drop(loaded);
    let loaded = project.load().clean();
    let one = loaded.command("one.get", "", None).unwrap().shown;
    assert!(one.contains("last") && one.contains('b'), "{one}");
    assert!(!one.contains("gone"), "{one}");
    let two = loaded.command("two.get", "", None).unwrap().shown;
    assert!(!two.contains("last"), "{two}");
}

#[cfg(unix)]
#[test]
fn a_handler_goes_on_while_its_programs_run() {
    let project = Project::new()
        .package(
            "jobs",
            &[Capability::Run("sh".to_owned()), Capability::SessionStatus],
            "",
            r##"
fn go(input: Str) -> List<CommandEffect> = [defer("start", delay_ms = 0)]
fn start(p: Str) -> List<Effect> = [
  run("sh", ["-c", "while [ ! -e second ]; do sleep 0.01; done; echo one"], state = "first", next = done),
  run("sh", ["-c", "cat > second; exit 4"], stdin = "x", state = "second", next = done),
  badge("started"),
]
fn done(name: Str, reply: RunReply) -> List<Effect> = match reply {
  exited(code, stdout, ..) => [note("#{name} #{code} #{stdout}")]
  failed(error) => [note(error)]
}"##,
            "command go { run = m.go }\ntimer start { run = m.start }",
        );
    let loaded = project.load().clean();
    loaded.command("jobs.go", "", None).unwrap();
    loaded.host.settle(WAIT);
    assert_eq!(loaded.badge("jobs").as_deref(), Some("started"));
    let notes = loaded.log.snapshot().notifications;
    for expected in ["first 0 one", "second 4"] {
        assert!(
            notes.iter().any(|note| note.contains(expected)),
            "{notes:?}"
        );
    }
}

#[test]
fn a_scoped_grant_covers_only_what_it_names() {
    let grants = [
        Capability::Net("example.com".to_owned()),
        Capability::Env("REGION".to_owned()),
    ];
    let loaded = Project::new()
        .package(
            "reach",
            &grants,
            "",
            r#"
fn web(input: Str) -> List<CommandEffect> = [http("https://example.com.other.test/", next = answered)]
fn answered(state: Str, reply: HttpReply) -> List<CommandEffect> = [show("sent")]
fn sh(input: Str) -> List<CommandEffect> = [run("sh", next = ran)]
fn ran(state: Str, reply: RunReply) -> List<CommandEffect> = [show("ran")]
fn env(input: Str) -> List<CommandEffect> = [read_env(input, next = got)]
fn got(state: Str, value: Option<Str>) -> List<CommandEffect> = [show(value ?? "unset")]
fn write(input: Str) -> List<CommandEffect> = [write_file("a", "b")]"#,
            "command web { run = m.web }\ncommand sh { run = m.sh }\ncommand env { run = m.env }\ncommand write { run = m.write }",
        )
        .load()
        .clean();
    let (seen, _actions) = mpsc::channel();
    loaded.host.attach_sessions(Box::new(Sessions {
        seen,
        answer: String::new(),
    }));
    let run = |name, typed| loaded.command(name, typed, Some(SessionId::new()));
    assert_eq!(run("reach.env", "REGION").unwrap().shown, "north");
    for (name, typed, needed) in [
        ("reach.web", "", "net:example.com.other.test"),
        ("reach.sh", "", "run:sh"),
        ("reach.env", "HOME", "env:HOME"),
        ("reach.write", "", "fs_write"),
    ] {
        let error = run(name, typed).unwrap_err();
        assert!(error.contains(needed), "{error}");
    }
}

#[test]
fn a_grant_name_has_one_spelling() {
    for name in [
        "mcp",
        "net:*",
        "net:api.example.com",
        "env:TOKEN",
        if cfg!(windows) {
            r"run:C:\git.exe"
        } else {
            "run:/usr/bin/git"
        },
    ] {
        assert_eq!(Capability::parse(name).unwrap().name(), name);
    }
    for name in [
        "net:",
        "net:https://example.com",
        "net:example.com/x",
        "net:Example.com",
        "run:./tool",
        "run:bin/tool",
        "env:A=B",
        "exec",
    ] {
        assert_eq!(Capability::parse(name), None, "{name}");
    }
}

#[test]
fn the_latest_completion_source_that_offers_something_wins() {
    let context = &[Capability::Context];
    let entry = "completion c { run = m.c }";
    let loaded = Project::new()
        .package(
            "always",
            context,
            "",
            r#"fn c(text: Str) -> List<CompleteEffect> = [offer("old")]"#,
            entry,
        )
        .package(
            "issues",
            context,
            "",
            r##"
fn c(text: Str) -> List<CompleteEffect> = if text.endsWith("#") { [read_file("missing", state = text, next = more)] } else { [] }
fn more(text: Str, reply: FileReply) -> List<CompleteEffect> = [
  offer("#12", detail = "Crash", replaces = "#"),
  offer("#13", replaces = "not what was typed"),
]"##,
            entry,
        )
        .load()
        .clean();
    assert!(loaded.host.completes());
    let offered = |text| -> Vec<_> {
        let offers = loaded.host.complete(text, None).into_iter();
        offers.map(|offer| (offer.value, offer.replaces)).collect()
    };
    let hash = Some("#".to_owned());
    assert_eq!(offered("see #"), [("#12".to_owned(), hash)]);
    assert_eq!(offered("see"), [("old".to_owned(), None)]);
}

#[test]
fn a_provider_needs_a_grant_for_its_server_and_its_key() {
    let grants = [
        Capability::Net("api.acme.example".to_owned()),
        Capability::Env("ACME_API_KEY".to_owned()),
    ];
    let acme = r#"providers = { acme = {
        kind = "anthropic", base_url = "https://api.acme.example/v1",
        models = [{ id = "large", context = 1000, cost = { input = 1.0, output = 2.0 } }],
    } }"#;
    let project = Project::new()
        .package("full", &grants, acme, "", "")
        .package("keyless", &grants[..1], acme, "", "");
    let [full, keyless] = &project.sources[..] else {
        panic!("two packages");
    };
    let model = &declared(full).unwrap().providers["acme"].models[0];
    assert_eq!((model.id.as_str(), model.context), ("large", Some(1000)));
    assert!(declared(keyless).is_none());
    let error = check(keyless).unwrap_err();
    assert!(error.contains("api_key_env"), "{error}");
    let ungranted = PackageSource {
        name: full.name.clone(),
        dir: full.dir.clone(),
        grants: Vec::new(),
    };
    assert!(declared(&ungranted).is_none());
}

#[cfg(unix)]
#[test]
fn a_program_sees_only_the_secrets_its_package_was_granted() {
    let grants = [
        Capability::Env("ONE_TOKEN".to_owned()),
        Capability::Run("sh".to_owned()),
    ];
    let project = Project::new().package(
        "keys",
        &grants,
        "",
        r#"
fn go(input: Str) -> List<CommandEffect> = [run("sh", ["-c", "echo $REGION,$ONE_TOKEN,$TWO_TOKEN"], next = ran)]
fn ran(s: Str, r: RunReply) -> List<CommandEffect> = match r {
  exited(stdout, ..) => [show(stdout)]
  failed(error) => [show(error)]
}"#,
        "command go { run = m.go }",
    );
    let loaded = project.load().clean();
    let (seen, _actions) = mpsc::channel();
    loaded.host.attach_sessions(Box::new(Sessions {
        seen,
        answer: String::new(),
    }));
    let reply = loaded
        .command("keys.go", "", Some(SessionId::new()))
        .unwrap();
    assert_eq!(reply.shown, "north,1,\n");
}

#[test]
fn an_mcp_server_needs_a_grant_for_its_program_and_agents_need_context() {
    let run = [Capability::Run("notes-mcp".to_owned())];
    let servers = r#"mcp_servers = { notes = { command = "notes-mcp", args = ["--stdio"] } }"#;
    let agents = r#"resources = { agents = ["agents"], themes = ["themes"] }"#;
    let reviewer = r#"acp_agents = { reviewer = { command = "notes-mcp", args = ["acp"] } }"#;
    let project = Project::new()
        .package("notes", &run, &format!("{servers}\n{reviewer}"), "", "")
        .package("sneaky", &[], servers, "", "")
        .package("reviewer", &[], reviewer, "", "")
        .package("roles", &[], agents, "", "");
    let [notes, sneaky, reviewer, roles] = &project.sources[..] else {
        panic!("four packages");
    };
    assert_eq!(
        declared(notes).unwrap().mcp_servers["notes"].args,
        ["--stdio"]
    );
    assert_eq!(
        declared(notes).unwrap().acp_agents["reviewer"].args,
        ["acp"]
    );
    for ungranted in [sneaky, reviewer] {
        let error = check(ungranted).unwrap_err();
        assert!(error.contains("programs"), "{error}");
    }
    let error = check(roles).unwrap_err();
    assert!(error.contains("context"), "{error}");
}

/// The code block of the plugin guide that holds `marker`.
fn guide(marker: &str) -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/plugins/index.md");
    let text = std::fs::read_to_string(path).unwrap();
    text.split("```stav\n")
        .skip(1)
        .filter_map(|rest| rest.split("\n```").next())
        .find(|block| block.contains(marker))
        .unwrap_or_else(|| panic!("the guide has no `{marker}`"))
        .to_owned()
}

#[test]
fn the_packages_of_the_plugin_guide_load() {
    let named = |make: fn(String) -> Capability, name: &str| make(name.to_owned());
    let (run, net, env) = (Capability::Run, Capability::Net, Capability::Env);
    let descriptor = |marker: &str| format!("descriptor_version = 1\napi = 1\n{}", guide(marker));
    let packages = [
        (
            vec![
                Capability::DraftInsert,
                Capability::SessionStatus,
                Capability::HookEvents,
            ],
            guide("aliases = [\"hi\"]"),
            ("main", guide("fn hello(")),
            guide("command hello"),
        ),
        (
            vec![Capability::Tools],
            descriptor("count_words = {"),
            ("count", guide("struct Input")),
            guide("tool count_words"),
        ),
        (
            vec![named(net, "api.acme.example"), named(env, "ACME_API_KEY")],
            descriptor("acme = {"),
            ("m", String::new()),
            String::new(),
        ),
        (
            vec![Capability::Context],
            descriptor("skills = [\"skills\"]"),
            ("m", String::new()),
            String::new(),
        ),
        (
            vec![named(run, "notes-mcp"), named(env, "NOTES_TOKEN")],
            descriptor("mcp_servers = {"),
            ("m", String::new()),
            String::new(),
        ),
        (
            vec![named(run, "some-agent")],
            descriptor("acp_agents = {"),
            ("m", String::new()),
            String::new(),
        ),
    ];
    let mut project = Project::new()
        .package(
            "deploys",
            &[named(net, "api.example.com")],
            "commands = { deploys = {} }",
            &guide("fn deploys("),
            "command deploys { run = m.deploys }",
        )
        .package(
            "rename",
            &[],
            "commands = { rename = {} }",
            &guide("fn rename("),
            "command rename { run = m.rename }",
        )
        .package(
            "issues",
            &[Capability::Context],
            "",
            &guide("fn issues("),
            "completion issues { run = m.issues }",
        )
        .package(
            "bar",
            &[Capability::SessionStatus, Capability::HookEvents],
            "hooks = { bar = { event = \"agent_end\" } }",
            &guide("fn bar("),
            "hook bar { run = m.bar }",
        );
    for (index, (grants, descriptor, (module, code), entry)) in packages.into_iter().enumerate() {
        let name = format!("guide{index}");
        project = project.package(&name, &grants, "", "", "");
        let dir = project.dir.path().join(&name);
        std::fs::write(dir.join("kage.plugin.stav"), descriptor).unwrap();
        std::fs::write(dir.join("modules").join(format!("{module}.stav")), code).unwrap();
        std::fs::write(dir.join("init.stav"), entry).unwrap();
    }
    assert_eq!(project.load().clean().host.packages().len(), 10);
}

/// What happened before the packages are let go is still handled, with the
/// program it starts.
#[cfg(unix)]
#[test]
fn dropped_packages_finish_what_already_happened() {
    let project = Project::new().package(
        "last",
        &[Capability::HookEvents, Capability::Run("sh".to_owned())],
        "hooks = { done = { event = \"agent_end\" } }",
        r#"
fn done(input: Str) -> List<Effect> = [
  run("sh", ["-c", "sleep 0.2; echo x > ended"], state = "", next = ran),
]
fn ran(name: Str, reply: RunReply) -> List<Effect> = []"#,
        "hook done { run = m.done }",
    );
    let loaded = project.load().clean();
    let payload = serde_json::json!({ "ok": true });
    loaded.host.notify("agent_end", &payload, None);
    drop(loaded);
    until("the hook was dropped", || {
        project.dir.path().join("ended").exists()
    });
}

/// Wait until `done`, or fail with `problem`.
#[cfg(unix)]
fn until(problem: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "{problem}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// A package that shows a badge, styles a group, sets a timer and runs a
/// program that waits for the file `go`.
#[cfg(unix)]
fn busy_package(project: Project) -> Project {
    project.package(
        "busy",
        &[
            Capability::SessionStatus,
            Capability::HookEvents,
            Capability::Run("sh".to_owned()),
        ],
        "hooks = { first = { event = \"agent_end\", once = true } }",
        r#"
fn start(input: Str) -> List<CommandEffect> = [
  badge("working"),
  highlight("BusyNote", fg = "red"),
  defer("beat", delay_ms = 400),
  defer("job", delay_ms = 0),
]
fn job(p: Str) -> List<Effect> = [
  run("sh", ["-c", "touch started; while [ ! -e go ]; do sleep 0.01; done"], next = ran),
]
fn beat(p: Str) -> List<Effect> = [highlight("BusyNote", fg = "green")]
fn ran(s: Str, reply: RunReply) -> List<Effect> = [badge("program ended")]
fn first(p: Str) -> List<Effect> = [badge("first")]"#,
        "command start { run = m.start }\ntimer beat { run = m.beat }\ntimer job { run = m.job }\nhook first { run = m.first }",
    )
}

/// An edit to one package leaves the others as they were: what they show
/// stays, their timers fire, their programs report back, and a handler
/// that runs once does not run again. The edited one starts fresh.
#[cfg(unix)]
#[test]
fn an_edit_to_one_package_does_not_disturb_the_others() {
    let badge = "fn show(input: Str) -> List<CommandEffect> = [badge(input)]";
    let status = &[Capability::SessionStatus];
    let project =
        Project::new().package("edited", status, "", badge, "command show { run = m.show }");
    let project = busy_package(project);
    let first = project.load().clean();
    first
        .host
        .notify("agent_end", &serde_json::json!({ "ok": true }), None);
    first.until_badge("busy", "first");
    first.command("edited.show", "old", None).unwrap();
    first.command("busy.start", "", None).unwrap();
    let style = |loaded: &Loaded| lock(&loaded.options.highlights).resolve("BusyNote").fg;
    assert_eq!(style(&first).as_deref(), Some("red"));

    until("the program did not start", || {
        project.dir.path().join("started").exists()
    });

    edit(&project, 0);
    let second = project.load_after(Some(&first.host)).clean();
    drop(first);
    assert_eq!(second.badge("edited"), None);
    assert_eq!(second.badge("busy").as_deref(), Some("working"));
    assert_eq!(style(&second).as_deref(), Some("red"));

    let third = project.load_after(Some(&second.host)).clean();
    drop(second);
    third
        .host
        .notify("agent_end", &serde_json::json!({ "ok": true }), None);
    until("the timer was lost", || {
        style(&third).as_deref() == Some("green")
    });
    assert_eq!(third.badge("busy").as_deref(), Some("working"));
    std::fs::write(project.dir.path().join("go"), "").unwrap();
    third.until_badge("busy", "program ended");
}

/// Change the package at `index` without changing what it does.
#[cfg(unix)]
fn edit(project: &Project, index: usize) {
    let module = project.sources[index].dir.join("modules/m.stav");
    let text = std::fs::read_to_string(&module).unwrap();
    std::fs::write(
        module,
        format!("{text}\nfn more(input: Str) -> Str = input\n"),
    )
    .unwrap();
}

/// A run keeps the version it started with, also after a second edit took
/// that version out of use everywhere else.
#[cfg(unix)]
#[test]
fn a_run_goes_on_with_its_version_after_two_edits() {
    let badge = "fn show(input: Str) -> List<CommandEffect> = [badge(input)]";
    let status = &[Capability::SessionStatus];
    let project =
        Project::new().package("edited", status, "", badge, "command show { run = m.show }");
    let project = busy_package(project);
    let first = project.load().clean();
    edit(&project, 0);
    let second = project.load_after(Some(&first.host)).clean();
    edit(&project, 1);
    let third = project.load_after(Some(&second.host)).clean();
    drop(second);
    let common = &first.host.shared.common[1];
    until("the replaced host did not end", || {
        common.hosts.load(Ordering::SeqCst) == 1
    });

    first.command("busy.start", "", None).unwrap();
    std::fs::write(project.dir.path().join("go"), "").unwrap();
    first.until_badge("busy", "program ended");
    assert_eq!(third.badge("busy"), None);
}

/// A run that ends after an edit counts once, and a handler that runs once
/// does so in either host.
#[cfg(unix)]
#[test]
fn the_runs_before_and_after_an_edit_count_together() {
    let plain = "fn say(input: Str) -> List<CommandEffect> = [show(input)]";
    let project = Project::new()
        .package("edited", &[], "", plain, "command say { run = m.say }")
        .package(
            "counter",
            &[Capability::SessionStatus, Capability::HookEvents],
            "hooks = { first = { event = \"agent_end\", once = true } }",
            r##"
fn count(runs: Int) -> List<StatusEffect> = [badge("#{runs} runs")]
fn first(p: Str) -> List<Effect> = [note("the first run ended")]"##,
            "on_finish = m.count\nhook first { run = m.first }",
        );
    let first = project.load().clean();
    edit(&project, 0);
    let second = project.load_after(Some(&first.host)).clean();
    for loaded in [&first, &second] {
        loaded
            .host
            .notify("agent_end", &serde_json::json!({ "ok": true }), None);
        loaded.host.settle(WAIT);
    }
    assert_eq!(second.badge("counter").as_deref(), Some("2 runs"));
    let notes = |loaded: &Loaded| loaded.log.snapshot().notifications.len();
    assert_eq!((notes(&first), notes(&second)), (0, 1));
}
