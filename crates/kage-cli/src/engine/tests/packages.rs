//! What packages do to live sessions, through a loaded runtime.

use kage_core::protocol::TimelineItem;
use kage_plugin::session_effects::{SessionAction, SessionPerformer};
use kage_plugin::{Capability, PackageSource, PluginRuntime};

use super::*;
use crate::engine::session_effects::EngineSessions;
use crate::engine::test_plugins::PluginTool;

const WRITE: &[Capability] = &[Capability::SessionStatus, Capability::SessionWrite];

/// A runtime with the package `demo` attached to the engine of `h`.
/// `hooks` is the descriptor's hook table.
fn package(
    h: &Harness,
    grants: &[Capability],
    hooks: &str,
    module: &str,
    entry: &str,
) -> Arc<PluginRuntime> {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("demo");
    std::fs::create_dir_all(dir.join("modules")).unwrap();
    let names: Vec<_> = grants.iter().map(Capability::name).collect();
    for (file, text) in [
        (
            "stav.pkg.stav",
            "name = \"demo\"\nversion = \"0.1.0\"\n".to_owned(),
        ),
        (
            "kage.plugin.stav",
            format!(
                "descriptor_version = 1\napi = 1\ncapabilities = [{}]\nhooks = {{ {hooks} }}\n",
                names.join(", ")
            ),
        ),
        ("modules/m.stav", format!("{module}\n")),
        (
            "init.stav",
            format!("import \"./modules/m.stav\" as m\n{entry}\n"),
        ),
    ] {
        std::fs::write(dir.join(file), text).unwrap();
    }
    let runtime = PluginRuntime::builder()
        .packages(vec![PackageSource {
            name: "demo".to_owned(),
            dir,
            grants: grants.to_vec(),
        }])
        .build();
    let host = runtime.packages().unwrap();
    assert_eq!(host.errors(), [] as [&str; 0]);
    host.attach_sessions(Box::new(EngineSessions(h.engine.commander())));
    Arc::new(runtime)
}

/// A runtime whose command `go` returns `effects` for its input.
fn command(h: &Harness, effects: &str) -> Arc<PluginRuntime> {
    let module = format!("fn go(input: Str) -> List<CommandEffect> = {effects}");
    package(h, WRITE, "", &module, "command go { run = m.go }")
}

/// A runtime whose guard of `event` returns `verdict` for its target.
fn guard(h: &Harness, event: &str, verdict: &str) -> Arc<PluginRuntime> {
    package(
        h,
        &[Capability::HookEvents, Capability::SessionWrite],
        &format!("g = {{ event = \"{event}\" }}"),
        &format!(
            "fn g(target: Str) -> Option<GuardEffect> = {verdict}
fn switch_to(input: Str) -> List<CommandEffect> = [switch(input)]
fn fork_off(input: Str) -> List<CommandEffect> = [fork(input)]"
        ),
        "guard g { run = m.g }\ncommand sw { run = m.switch_to }\ncommand fk { run = m.fork_off }",
    )
}

fn run(runtime: &PluginRuntime, line: &str, id: SessionId) -> Result<(), String> {
    let (name, args) = line.split_once(' ').unwrap_or((line, ""));
    runtime
        .packages()
        .unwrap()
        .command(name, args, Some(id), &|_, _| Ok(None))
        .map(drop)
}

/// Open a session with one recorded exchange.
fn recorded(
    h: &Harness,
    dir: &std::path::Path,
    runtime: &Arc<PluginRuntime>,
) -> (SessionId, std::path::PathBuf) {
    let id = SessionId::new();
    let (recorder, path) = recorder_in(dir, id);
    h.engine.open(SessionSpec {
        recorder: Some(recorder),
        plugins: Some(Arc::clone(runtime) as Arc<dyn SessionPlugins>),
        ..h.spec(id)
    });
    prompt(&h.engine, id, "hi", Delivery::Steer);
    until_runs_end(&h.events, 1);
    (id, path)
}

fn text_of(path: &std::path::Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// The path the session moved onto.
fn moved_to(h: &Harness) -> std::path::PathBuf {
    let seen = wait_for(&h.events, is_session_changed);
    let Event::Host(HostEvent::SessionChanged { path, .. }) = &seen.last().unwrap().event else {
        unreachable!()
    };
    path.clone()
}

/// Wait until the package shows a badge, and return it.
fn badge(runtime: &PluginRuntime) -> String {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(text) = lock(&runtime.shared_status()).get("demo") {
            return text.clone();
        }
        assert!(Instant::now() < deadline, "no badge");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_guard_that_denies_keeps_the_session_where_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let runtime = guard(&h, "session_before_switch", "deny(\"locked\")");
    let (id, path) = recorded(&h, dir.path(), &runtime);
    let (_, other) = recorded_session(&h, dir.path());
    let error = run(&runtime, &format!("sw {}", other.display()), id).unwrap_err();
    assert!(
        error.contains("demo stopped the session switch: locked"),
        "{error}"
    );
    wait_for(
        &h.events,
        |e| matches!(&e.event, Event::Host(HostEvent::Notice { text, .. }) if text.contains("locked")),
    );
    prompt(&h.engine, id, "after", Delivery::Steer);
    until_runs_end(&h.events, 1);
    assert!(text_of(&path).contains("\"after\""));
    assert!(!text_of(&other).contains("\"after\""));
}

#[test]
fn a_guard_that_denies_a_fork_writes_no_child() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let runtime = guard(&h, "session_before_fork", "deny(\"locked\")");
    let (id, _) = recorded(&h, dir.path(), &runtime);
    assert!(run(&runtime, "fk", id).is_err());
    assert_eq!(jsonl_files(dir.path()), 1);
}

#[test]
fn a_guard_redirects_a_switch() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let (_, asked) = recorded_session(&h, dir.path());
    let (_, given) = recorded_session(&h, dir.path());
    h.engine.shutdown();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let verdict = format!("if target == {asked:?} {{ tighten({given:?}) }} else {{ none }}");
    let runtime = guard(&h, "session_before_switch", &verdict);
    let (id, _) = recorded(&h, dir.path(), &runtime);
    run(&runtime, &format!("sw {}", asked.display()), id).unwrap();
    assert_eq!(moved_to(&h), given);
}

#[test]
fn a_fork_stays_and_fork_to_follows_the_child() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let effects = "if input == \"follow\" { [fork_to()] } else { [fork()] }";
    let runtime = command(&h, effects);
    let (id, parent) = recorded(&h, dir.path(), &runtime);
    run(&runtime, "go", id).unwrap();
    assert_eq!(jsonl_files(dir.path()), 2);
    prompt(&h.engine, id, "stayed", Delivery::Steer);
    until_runs_end(&h.events, 1);
    assert!(text_of(&parent).contains("\"stayed\""));

    run(&runtime, "go follow", id).unwrap();
    let child = moved_to(&h);
    let tree = kage_session::SessionTree::read(&child).unwrap();
    assert_eq!(tree.header().parent_session, Some(id));
    prompt(&h.engine, tree.header().session, "moved", Delivery::Steer);
    until_runs_end(&h.events, 1);
    assert!(text_of(&child).contains("\"moved\""));
    assert!(!text_of(&parent).contains("\"moved\""));
}

#[test]
fn entries_written_during_a_run_are_recorded_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::sequence(vec![
        text_turn("hello"),
        tool_turn("gate"),
        text_turn("done"),
    ]));
    let runtime = command(
        &h,
        "[append(\"mark\", \"{\\\"n\\\":1}\"), label(input, \"here\")]",
    );
    let (id, path) = recorded(&h, dir.path(), &runtime);
    let head = kage_session::SessionTree::read(&path).unwrap().head();
    prompt(&h.engine, id, "work", Delivery::Steer);
    wait_for(&h.events, is_tool_start);
    run(&runtime, &format!("go {head}"), id).unwrap();
    h.release.send(()).unwrap();
    until_runs_end(&h.events, 1);
    let tree = kage_session::SessionTree::read(&path).unwrap();
    let entries = tree.ancestry(tree.head());
    assert!(entries.iter().any(|entry| matches!(
        entry,
        kage_session::SessionEntry::Custom(custom)
            if custom.kind == "mark" && custom.data == serde_json::json!({ "n": 1 })
    )));
    assert!(entries.iter().any(|entry| matches!(
        entry,
        kage_session::SessionEntry::Label(label) if label.anchor == head
    )));
}

#[test]
fn a_sent_message_starts_a_turn_in_an_idle_session() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let runtime = command(&h, "[send(input)]");
    let (id, path) = recorded(&h, dir.path(), &runtime);
    run(&runtime, "go from the package", id).unwrap();
    until_runs_end(&h.events, 1);
    assert!(text_of(&path).contains("from the package"));
}

#[test]
fn a_sent_message_steers_a_running_turn() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::sequence(vec![
        text_turn("hello"),
        tool_turn("gate"),
        text_turn("done"),
    ]));
    let runtime = command(&h, "[send(input)]");
    let (id, path) = recorded(&h, dir.path(), &runtime);
    prompt(&h.engine, id, "work", Delivery::Steer);
    wait_for(&h.events, is_tool_start);
    run(&runtime, "go steer it", id).unwrap();
    h.release.send(()).unwrap();
    until_runs_end(&h.events, 1);
    let text = text_of(&path);
    let steered = text.find("steer it").unwrap();
    assert!(steered > text.find("released").unwrap());
    assert!(steered < text.find("\"done\"").unwrap());
}

#[test]
fn a_read_answers_with_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let runtime = package(
        &h,
        WRITE,
        "",
        "fn go(input: Str) -> List<CommandEffect> = [read_entries(next = got)]
fn got(state: Str, p: Str) -> List<CommandEffect> = [badge(p)]",
        "command go { run = m.go }",
    );
    let (id, _) = recorded(&h, dir.path(), &runtime);
    run(&runtime, "go", id).unwrap();
    let entries: Vec<serde_json::Value> = serde_json::from_str(&badge(&runtime)).unwrap();
    let roles: Vec<_> = entries.iter().filter_map(|e| e["role"].as_str()).collect();
    assert_eq!(roles, ["user", "assistant"]);
}

#[test]
fn a_hook_acts_on_the_session_its_event_came_from() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let runtime = package(
        &h,
        &[Capability::HookEvents, Capability::SessionWrite],
        "done = { event = \"agent_end\" }",
        "fn done(p: Str) -> List<Effect> = [append(\"seen\")]",
        "hook done { run = m.done }",
    );
    let (id, path) = recorded(&h, dir.path(), &runtime);
    runtime.packages().unwrap().settle(WAIT);
    prompt(&h.engine, id, "again", Delivery::Steer);
    until_runs_end(&h.events, 1);
    assert!(text_of(&path).contains("\"seen\""));
}

/// Run one turn in which the model calls the package tool `peek`, which
/// reads `note.txt` through kage's `read`. `replaced` names the tool in
/// the package. Returns everything the session published.
fn peek(name: &str, rules: PermissionsConfig) -> Vec<Envelope> {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "remember the milk").unwrap();
    let h = harness(MockProvider::sequence(vec![
        tool_turn(name),
        text_turn("done"),
    ]));
    let root = tempfile::tempdir().unwrap();
    let package = root.path().join("demo");
    std::fs::create_dir_all(package.join("modules")).unwrap();
    for (file, text) in [
        (
            "stav.pkg.stav",
            "name = \"demo\"\nversion = \"0.1.0\"\n".to_owned(),
        ),
        (
            "kage.plugin.stav",
            format!(
                "descriptor_version = 1\napi = 1\ncapabilities = [tools]\n\
                 tools = {{ {name} = {{ description = \"Peek\", risk = \"read\" }} }}\n"
            ),
        ),
        (
            "modules/m.stav",
            "fn run(input: Str) -> ToolReply = ToolReply.call(\
             calls = [Call { tool = \"read\", input = toJson({ path = \"note.txt\" }) }], \
             next = show)\n\
             fn show(state: Str, answers: List<Answer>) -> ToolReply = match answers[0] {\n\
             ok(text, ..) => ToolReply.done(\"got #{text}\")\n\
             failed(error) => ToolReply.fail(\"no luck: #{error}\")\n\
             }\n"
            .to_owned(),
        ),
        (
            "init.stav",
            format!("import \"./modules/m.stav\" as m\ntool {name} {{ run = m.run }}\n"),
        ),
    ] {
        std::fs::write(package.join(file), text).unwrap();
    }
    let runtime = PluginRuntime::builder()
        .packages(vec![PackageSource {
            name: "demo".to_owned(),
            dir: package,
            grants: vec![Capability::Tools],
        }])
        .build();
    assert_eq!(runtime.packages().unwrap().errors(), [] as [&str; 0]);
    let id = SessionId::new();
    h.engine.open(SessionSpec {
        cx: AgentContext::new("m", "").with_workdir(dir.path().to_path_buf()),
        tools: kage_tools::builtin_registry(),
        plugins: Some(Arc::new(runtime)),
        gate: PermissionGate::new(rules),
        ..h.spec(id)
    });
    prompt(&h.engine, id, "peek", Delivery::Steer);
    until_runs_end(&h.events, 1)
}

/// The text of the only tool result in `events`.
fn tool_result(events: &[Envelope]) -> String {
    events
        .iter()
        .find_map(|envelope| match &envelope.event {
            Event::Loop(LoopEvent::ToolCallEnd { output, .. }) => Some(output.text.clone()),
            _ => None,
        })
        .expect("no tool result")
}

#[test]
fn a_package_tool_reads_files_through_the_read_tool() {
    let result = tool_result(&peek("peek", PermissionsConfig::default()));
    assert!(result.contains("remember the milk"), "{result}");
}

#[test]
fn a_tool_a_package_calls_follows_the_permission_rules() {
    let mut rules = PermissionsConfig::default();
    rules.tools.insert(
        "read".into(),
        kage_core::permissions::ToolPermissionRules {
            default: Some(PermissionAction::Deny),
            allow: Vec::new(),
            deny: Vec::new(),
        },
    );
    let result = tool_result(&peek("peek", rules));
    assert!(result.contains("no luck"), "{result}");
    assert!(result.contains("permission denied"), "{result}");
}

#[test]
fn a_package_tool_does_not_take_the_name_of_a_kage_tool_unasked() {
    let events = peek("ls", PermissionsConfig::default());
    let warned = notices(&events);
    assert!(
        warned.iter().any(|text| text.contains("exists already")),
        "{warned:?}"
    );
    assert!(!tool_result(&events).contains("milk"));
}

/// The next run of a session has the plugins its project loaded anew. A
/// run in flight keeps the ones it started with.
#[test]
fn new_plugins_reach_a_session_once_its_run_ends() {
    let with_tool = |name| -> Option<Arc<dyn SessionPlugins>> {
        Some(Arc::new(TestPlugins {
            tools: vec![PluginTool::named(name)],
            ..TestPlugins::default()
        }))
    };
    let mock = MockProvider::sequence(vec![
        tool_turn("gate"),
        text_turn("one"),
        text_turn("two"),
        text_turn("three"),
    ]);
    let h = harness(mock.clone());
    let id = SessionId::new();
    h.engine.open(SessionSpec {
        plugins: with_tool("before"),
        ..h.spec(id)
    });
    prompt(&h.engine, id, "go", Delivery::Steer);
    wait_for(&h.events, is_tool_start);
    h.engine.commander().set_plugins(id, with_tool("after"));
    h.release.send(()).unwrap();
    until_runs_end(&h.events, 1);
    prompt(&h.engine, id, "go", Delivery::Steer);
    until_runs_end(&h.events, 1);
    h.engine.commander().set_plugins(id, None);
    prompt(&h.engine, id, "go", Delivery::Steer);
    until_runs_end(&h.events, 1);

    let offered: Vec<Vec<String>> = mock
        .requests()
        .iter()
        .map(|request| {
            let names = request.tools.iter().map(|tool| tool.name.clone());
            names
                .filter(|name| name == "before" || name == "after")
                .collect()
        })
        .collect();
    assert_eq!(
        offered,
        [vec!["before"], vec!["before"], vec!["after"], vec![]]
    );
}

/// A field set while the turn runs, one set after it and one that comes
/// when the next turn already ended are all saved under their own turn.
#[test]
fn fields_of_a_turn_are_saved_under_the_turn_they_are_for() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::sequence(vec![
        text_turn("hello"),
        tool_turn("gate"),
        text_turn("done"),
    ]));
    let runtime = package(
        &h,
        &[
            Capability::SessionStatus,
            Capability::HookEvents,
            Capability::Context,
        ],
        "said = { event = \"message_end\" }",
        "fn said(p: Str) -> List<Effect> = [turn_field(\"hook\", \"heard\")]
fn go(input: Str) -> List<CommandEffect> = [turn_field(input, input)]",
        "hook said { run = m.said }\ncommand go { run = m.go }",
    );
    let until = |done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + WAIT;
        while !done() {
            assert!(Instant::now() < deadline, "a field was not saved");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let (id, path) = recorded(&h, dir.path(), &runtime);
    until(&|| text_of(&path).contains("heard"));
    run(&runtime, "go after", id).unwrap();
    let written = text_of(&path);
    run(&runtime, "go after", id).unwrap();
    assert_eq!(text_of(&path), written, "the same text writes nothing");
    prompt(&h.engine, id, "work", Delivery::Steer);
    wait_for(&h.events, is_tool_start);
    run(&runtime, "go during", id).unwrap();
    h.release.send(()).unwrap();
    until_runs_end(&h.events, 1);

    let replay = kage_session::replay(&path).unwrap();
    let late = SessionAction::TurnField {
        prompt: Some(replay.history[0].id),
        field: kage_core::protocol::TurnField {
            package: "demo".to_owned(),
            name: "late".to_owned(),
            text: "late".to_owned(),
        },
    };
    EngineSessions(h.engine.commander())
        .perform(id, &late)
        .unwrap();

    let ends = [replay.history[1].id, replay.history.last().unwrap().id];
    let of = |turn| -> Vec<String> {
        let replay = kage_session::replay(&path).unwrap();
        let mut fields = Vec::new();
        for item in replay.timeline {
            if let TimelineItem::TurnField {
                turn: on, field, ..
            } = item
                && on == turn
            {
                field.put(&mut fields);
            }
        }
        let mut names: Vec<_> = fields.into_iter().map(|field| field.name).collect();
        names.sort();
        names
    };
    until(&|| of(ends[1]).len() == 2);
    assert_eq!(of(ends[0]), ["after", "hook", "late"]);
    assert_eq!(of(ends[1]), ["during", "hook"]);
}

#[test]
fn values_kept_with_a_session_follow_a_rewind_and_a_fork() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(MockProvider::replaying(text_turn("hello")));
    let effects = "if input == \"follow\" { [fork_to()] } else { [session_store(\"n\", input)] }";
    let runtime = command(&h, effects);
    let kept = |id, package: &str| {
        let action = SessionAction::ReadKept {
            package: package.to_owned(),
        };
        let sessions = EngineSessions(h.engine.commander());
        sessions.perform(id, &action).unwrap()
    };
    let (id, _) = recorded(&h, dir.path(), &runtime);
    run(&runtime, "go one", id).unwrap();
    prompt(&h.engine, id, "again", Delivery::Steer);
    until_runs_end(&h.events, 1);
    run(&runtime, "go two", id).unwrap();
    assert_eq!(kept(id, "demo"), r#"{"n":"two"}"#);
    assert_eq!(kept(id, "other"), "{}");

    h.engine.send(Command::to(id, CommandKind::Undo));
    moved_to(&h);
    assert_eq!(kept(id, "demo"), r#"{"n":"one"}"#);

    run(&runtime, "go follow", id).unwrap();
    let child = kage_session::SessionTree::read(&moved_to(&h)).unwrap();
    assert_eq!(kept(child.header().session, "demo"), r#"{"n":"one"}"#);

    let large = "x".repeat(64 * 1024);
    let error = run(&runtime, &format!("go {large}"), child.header().session).unwrap_err();
    assert!(error.contains("at most 64 KiB"), "{error}");
}

/// A package asks at the end of each reply, while the run goes on.
#[test]
fn the_numbers_of_a_reply_can_be_read_while_the_run_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = tool_turn("gate");
    first.insert(
        0,
        Ok(ProviderEvent::RateLimits {
            limits: vec![kage_core::RateLimit {
                name: "tokens".to_owned(),
                used_percent: 25.0,
                resets_at: chrono::DateTime::from_timestamp(1_200, 0),
            }],
        }),
    );
    *first.last_mut().unwrap() = Ok(ProviderEvent::MessageEnd {
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage {
            input: 30,
            output: 12,
            ..TokenUsage::default()
        },
    });
    let h = harness(MockProvider::sequence(vec![
        text_turn("hello"),
        first,
        text_turn("done"),
    ]));
    let runtime = package(
        &h,
        &[
            Capability::HookEvents,
            Capability::Context,
            Capability::SessionWrite,
        ],
        "said = { event = \"message_end\" }",
        r##"fn said(input: HookInput) -> List<Effect> = match input {
  message_end(reply) => [read_usage(state = "#{reply.model} #{reply.usage.output}", next = got)]
  _ => []
}
fn got(state: Str, usage: SessionUsage) -> List<Effect> =
  [session_store("seen", "#{state} of #{usage.total.output}, #{toJson(usage.limits)}")]"##,
        "hook said { run_event = m.said }",
    );
    let (id, _) = recorded(&h, dir.path(), &runtime);
    prompt(&h.engine, id, "work", Delivery::Steer);
    wait_for(&h.events, is_tool_start);

    let seen = || {
        let action = SessionAction::ReadKept {
            package: "demo".to_owned(),
        };
        let kept = EngineSessions(h.engine.commander())
            .perform(id, &action)
            .unwrap();
        let kept: serde_json::Value = serde_json::from_str(&kept).unwrap();
        kept["seen"].as_str().unwrap_or_default().to_owned()
    };
    let wanted = r#"mock/m 12 of 14, [{"name":"tokens","resets_at":1200000,"used_percent":25}]"#;
    let deadline = Instant::now() + WAIT;
    while seen() != wanted {
        assert!(Instant::now() < deadline, "{}", seen());
        std::thread::sleep(Duration::from_millis(5));
    }
    h.release.send(()).unwrap();
    until_runs_end(&h.events, 1);
}
