use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use kage_core::config::composition::Environment;
use kage_plugin::typed_input::CommandIds;
use kage_plugin::typed_input::settings::{Roots, managed::writer::Writer};
use serde_json::json;

use super::*;

fn fixture(settings: &str) -> tempfile::TempDir {
    let fixture = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    fs::write(fixture.path().join("kage.config.stav"), settings).unwrap();
    fixture
}

fn writer<'a>(root: &'a Path, environment: &'a Environment) -> Writer<'a> {
    Writer {
        root,
        environment,
        project: None,
        commands: CommandIds::default(),
        builtin: &[],
        overridable: &[],
    }
}

fn reload(root: &Path) -> PermissionsConfig {
    Roots {
        user: Some(root),
        managed: root.join("kage.managed.stav").exists().then_some(root),
        project: None,
    }
    .resolve(&Environment::default(), CommandIds::default(), &[], &[])
    .unwrap()
    .resolved
    .config
    .permissions
}

fn answer(expected: PermissionGrant, decision: PermissionDecision) -> Asker {
    Arc::new(move |prompt| {
        assert_eq!(prompt.grant, expected);
        let (sender, receiver) = crossbeam_channel::bounded(1);
        sender.send(decision).unwrap();
        Some(receiver)
    })
}

const SHELL: &str =
    r#"permissions = { tools = {shell = { default = "ask", deny = ["blocked*"] }} }"#;

#[test]
fn only_always_reaches_a_fresh_session_and_never_removes_a_deny() {
    let env = Environment::default();
    let id = ToolCallId::new("call");
    for decision in [
        PermissionDecision::AllowSession,
        PermissionDecision::AllowAlways,
        PermissionDecision::AllowOnce,
        PermissionDecision::Deny,
    ] {
        let dir = fixture(SHELL);
        let root = dir.path();
        let writer = writer(root, &env);
        let inspection = writer.inspect().unwrap();
        let gate = PermissionGate::new(reload(root))
            .with_aliases(BTreeMap::from([("local".into(), "shell".into())]))
            .with_asker(answer(PermissionGrant::Tool, decision));
        let output = gate.check_managed_call(&id, "local", &shell_input(), &inspection);
        assert_eq!(output.is_some(), decision == PermissionDecision::Deny);
        let durable = decision == PermissionDecision::AllowAlways;
        assert_eq!(
            gate.session_allows("shell", &shell_input()),
            durable || decision == PermissionDecision::AllowSession
        );
        assert_eq!(root.join("kage.managed.stav").exists(), durable);
        assert_eq!(
            fs::read_to_string(root.join("kage.config.stav")).unwrap(),
            SHELL
        );
        let mut current = gate.clone().with_asker(panicking_asker());
        assert!(
            current
                .before_tool_call(&id, "shell", &json!({"command":"blocked command"}))
                .is_some()
        );
        let next = reload(root);
        assert_eq!(
            next.check("shell", "ls"),
            if durable {
                PermissionAction::Allow
            } else {
                PermissionAction::Ask
            }
        );
        assert_eq!(
            next.check("shell", "blocked command"),
            PermissionAction::Deny
        );
        assert!(!next.tools.contains_key("local"));
        gate.reset_session();
        assert!(!gate.session_allows("shell", &shell_input()));
        if durable {
            let mut fresh = PermissionGate::new(next).with_asker(panicking_asker());
            assert!(
                fresh
                    .before_tool_call(&id, "shell", &shell_input())
                    .is_none()
            );
            fresh.set_plan(true);
            fresh.set_risks(BTreeMap::from([("shell".into(), Risk::Write)]));
            assert!(
                fresh
                    .before_tool_call(&id, "shell", &shell_input())
                    .is_some()
            );
        }
    }
}

#[test]
fn dotted_mcp_approval_keeps_other_servers_and_explicit_tool_denies_separate() {
    let authored = r#"permissions = { mcp = { "local.demo" = "ask", local = "ask" }, tools = { "local.demo__blocked" = { default = "deny" } } }"#;
    let dir = fixture(authored);
    let root = dir.path();
    let env = Environment::default();
    let writer = writer(root, &env);
    let inspection = writer.inspect().unwrap();
    let id = ToolCallId::new("call");
    let servers = vec!["local.demo".to_owned(), "local".to_owned()];
    let mut gate = PermissionGate::new(reload(root))
        .with_mcp_servers(servers.clone())
        .with_asker(answer(
            PermissionGrant::Server("local.demo".into()),
            PermissionDecision::AllowAlways,
        ));
    assert_eq!(
        gate.configured_verdict_fixture("local.demo__read", &json!({})),
        Some(PermissionAction::Ask)
    );
    assert!(
        gate.check_managed_call(&id, "local.demo__read", &json!({}), &inspection)
            .is_none()
    );
    assert!(gate.session_allows("local.demo__second", &json!({})));
    assert!(!gate.session_allows("local__read", &json!({})));
    assert!(
        gate.before_tool_call(&id, "local.demo__blocked", &json!({}))
            .is_some()
    );
    let next = PermissionGate::new(reload(root)).with_mcp_servers(servers);
    for (name, action) in [
        ("local.demo__second", PermissionAction::Allow),
        ("local__read", PermissionAction::Ask),
        ("local.demo__blocked", PermissionAction::Deny),
    ] {
        assert_eq!(
            next.configured_verdict_fixture(name, &json!({})),
            Some(action)
        );
    }
    assert_eq!(
        fs::read_to_string(root.join("kage.managed.stav")).unwrap(),
        "permissions { mcp = { \"local.demo\" = \"allow\" } }\nschema = 1\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("kage.config.stav")).unwrap(),
        authored
    );
}

#[test]
fn an_edit_during_the_prompt_leaves_only_a_session_grant_and_warns() {
    let dir = fixture(SHELL);
    let root = dir.path();
    let env = Environment::default();
    let writer = writer(root, &env);
    let inspection = writer.inspect().unwrap();
    let sink = RecordingSink::default();
    let path = root.join("kage.config.stav");
    let gate = PermissionGate::new(reload(root))
        .with_log(Arc::new(Mutex::new(Box::new(sink.clone()))))
        .with_asker(Arc::new(move |_| {
            fs::write(&path, format!("{SHELL}\n# newer")).unwrap();
            let (tx, rx) = crossbeam_channel::bounded(1);
            tx.send(PermissionDecision::AllowAlways).unwrap();
            Some(rx)
        }));
    assert!(
        gate.check_managed_call(
            &ToolCallId::new("call"),
            "shell",
            &shell_input(),
            &inspection
        )
        .is_none()
    );
    assert!(gate.session_allows("shell", &shell_input()));
    assert!(!root.join("kage.managed.stav").exists());
    gate.reset_session();
    assert!(!gate.session_allows("shell", &shell_input()));
    assert_eq!(
        gate.configured_verdict_fixture("shell", &shell_input()),
        Some(PermissionAction::Ask)
    );
    assert_eq!(reload(root).check("shell", "ls"), PermissionAction::Ask);
    let messages = lock(&sink.0);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].0, LogLevel::Warn);
    assert!(messages[0].1.contains("session only"));
}

#[test]
fn plan_review_and_configured_deny_never_write_an_allow() {
    let dir = fixture(SHELL);
    let root = dir.path();
    let env = Environment::default();
    let writer = writer(root, &env);
    let inspection = writer.inspect().unwrap();
    let gate = PermissionGate::new(reload(root)).with_asker(panicking_asker());
    let id = ToolCallId::new("call");
    assert!(
        gate.check_managed_call(&id, "shell", &json!({"command":"blocked"}), &inspection)
            .is_some()
    );
    gate.set_plan(true);
    let gate = gate.with_asker(answer(
        PermissionGrant::Tool,
        PermissionDecision::AllowAlways,
    ));
    assert!(
        gate.check_managed_call(&id, EXIT_PLAN_TOOL, &json!({}), &inspection)
            .is_none()
    );
    assert!(!gate.session_allows(EXIT_PLAN_TOOL, &json!({})));
    assert!(!root.join("kage.managed.stav").exists());
}

#[test]
fn a_second_always_answer_in_the_same_session_preserves_the_first() {
    let dir = fixture(SHELL);
    let root = dir.path();
    let env = Environment::default();
    let writer = writer(root, &env);
    let gate = PermissionGate::new(reload(root))
        .with_fallback(PermissionAction::Ask)
        .with_asker(answer(
            PermissionGrant::Tool,
            PermissionDecision::AllowAlways,
        ));
    for tool in ["shell", "edit"] {
        let inspection = writer.inspect().unwrap();
        assert!(
            gate.check_managed_call(&ToolCallId::new(tool), tool, &shell_input(), &inspection)
                .is_none()
        );
    }
    let next = reload(root);
    assert!(next.allows_by_default("shell"));
    assert!(next.allows_by_default("edit"));
    assert_eq!(next.check("shell", "blocked"), PermissionAction::Deny);
}

#[test]
fn a_transient_literal_rule_cannot_create_an_exception_to_a_stored_server_deny() {
    for server in ["demo", "*"] {
        let dir = fixture(&format!(
            "permissions = {{ mcp = {{ \"{server}\" = \"deny\" }} }}"
        ));
        let root = dir.path();
        let env = Environment::from_fields(
            json!({"permissions":{"tools":{"demo__read":{"deny":["blocked*"]}}}})
                .as_object()
                .unwrap()
                .clone(),
        );
        let writer = writer(root, &env);
        let inspection = writer.inspect().unwrap();
        let effective = Roots {
            user: Some(root),
            ..Default::default()
        }
        .resolve(&env, CommandIds::default(), &[], &[])
        .unwrap();
        let gate = PermissionGate::new(effective.resolved.config.permissions)
            .with_mcp_servers(vec!["demo".into()])
            .with_asker(answer(
                PermissionGrant::Tool,
                PermissionDecision::AllowAlways,
            ));
        gate.set_mode(Some(PermissionAction::Ask));
        assert!(
            gate.check_managed_call(
                &ToolCallId::new("call"),
                "demo__read",
                &json!({}),
                &inspection
            )
            .is_none()
        );
        assert!(gate.session_allows("demo__read", &json!({})));
        let next = PermissionGate::new(reload(root)).with_mcp_servers(vec!["demo".into()]);
        assert_eq!(
            next.configured_verdict_fixture("demo__read", &json!({})),
            Some(PermissionAction::Deny)
        );
        assert!(!root.join("kage.managed.stav").exists());
    }
}
