//! Public settings behavior with a project session grouping preference.
#![cfg(target_os = "linux")]

use std::fs;

use kage_core::config::SessionGrouping;
use kage_core::config::composition::{Environment, Origin};
use kage_plugin::typed_input::CommandIds;
use kage_plugin::typed_input::settings::{Error, Roots, Settings};

#[test]
fn project_session_group_leaves_safe_settings_and_user_storage_intact() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("kage.config.stav"),
        r#"sessions = { group = "cwd" }"#,
    )
    .unwrap();
    fs::create_dir(root.join(".kage")).unwrap();
    fs::write(
        root.join(".kage/kage.config.stav"),
        r#"ui = { theme = "night" }
sessions = { group = "repo" }
plugins = { disabled = ["quiet"] }"#,
    )
    .unwrap();
    let roots = Roots {
        user: Some(root),
        managed: None,
        project: Some(root),
    };
    let env = Environment::default();
    let strict = roots
        .resolve(&env, CommandIds::default(), &[], &[])
        .err()
        .unwrap();
    assert!(matches!(strict, Error::Input(ref e) if e.to_string() == "check input 1 E0302:2:25"));
    let (settings, report) = roots
        .resolve_with_report(&env, CommandIds::default(), &[], &[])
        .unwrap();
    assert!(report.is_some());
    let cfg = &settings.resolved.config;
    assert_eq!(cfg.ui.theme, "night");
    assert_eq!(cfg.plugins.disabled, ["quiet"]);
    assert_eq!(cfg.sessions.group, SessionGrouping::Cwd);
    assert_eq!(
        settings.resolved.origin(&["sessions", "group"]),
        Origin::User
    );
}

fn load(project: &str) -> Result<(Settings, Option<&'static str>), Error> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join(".kage")).unwrap();
    fs::write(root.join(".kage/kage.config.stav"), project).unwrap();
    Roots {
        project: Some(root),
        ..Roots::default()
    }
    .resolve_with_report(
        &Environment::default(),
        CommandIds {
            user: &["user.inspect"],
            project: &["native.scroll"],
        },
        &["native"],
        &["native"],
    )
}

#[test]
fn only_valid_user_grouping_literals_are_reported_and_do_not_set_storage() {
    for declaration in [
        r#"sessions = { group = "cwd" }"#,
        r#"sessions.group = "repo""#,
        r#""sessions"."group" = "cwd""#,
    ] {
        let (data, report) = load(&format!(
            r#"{declaration}
            ui = {{ theme = "day" }}
            provider = {{ default_model = "native/large" }}
            plugins = {{ disabled = ["local"] }}
            keybindings = {{ bindings = {{ gg = "native.scroll" }} }}
            loop = {{ max_provider_retries = 1 }}
            agents = {{ max_running = 3 }}
        "#
        ))
        .unwrap();
        assert_eq!(
            report,
            Some(
                "Ignored project sessions.group. Choose the session directory grouping in user settings."
            )
        );
        let cfg = &data.resolved.config;
        assert_eq!(cfg.sessions.group, SessionGrouping::Repo);
        assert_eq!(
            data.resolved.origin(&["sessions", "group"]),
            Origin::Default
        );
        assert_eq!(cfg.ui.theme, "day");
        assert_eq!(cfg.provider.default_model, "native/large");
        assert_eq!(cfg.plugins.disabled, ["local"]);
        assert_eq!(data.bindings.project.unwrap().len(), 1);
        assert!(cfg.keybindings.bindings.is_empty());
        assert_eq!(cfg.loop_settings.max_provider_retries, 1);
        assert_eq!(cfg.agents.max_running, 3);
    }
    assert!(load(r#"ui = { theme = "sessions" }"#).unwrap().1.is_none());
}

#[test]
fn malformed_ambiguous_and_non_literal_session_metadata_fail_the_batch() {
    for declaration in [
        "sessions = {}",
        "sessions = false",
        "sessions.group = false",
        "sessions.group = unknown",
        r#"sessions.group = "private_canary""#,
        r#"sessions = { group = "cwd", unknown = "private_canary" }"#,
        r#"sessions = { group = "cwd", group = "repo" }"#,
        r#"sessions = { group = "cwd", "group" = "repo" }"#,
        r#"sessions.group = "cwd", sessions.group = "repo""#,
        r#"sessions.group = "cwd", "sessions".group = "repo""#,
        r#"sessions = { group = "cwd" }, sessions.group = "repo""#,
        r#"sessions = { group = "cwd" }, sessions { group = "cwd" }"#,
        r#"sessions { group = "repo" }"#,
        r#"sessions.group.value = "repo""#,
        r#"sessions.group = exact("cwd")"#,
        r#"sessions = { group = "cwd", permissions = { tools = {} } }"#,
        r#"sessions.group = "cwd", sessions.deny = ["private_canary"]"#,
    ] {
        let err = load(&format!("ui = {{ mouse = false }}\n{declaration}"))
            .err()
            .unwrap();
        assert!(!format!("{err} {err:?}").contains("private_canary"));
        assert!(matches!(err, Error::Input(_)));
    }
}

#[test]
fn valid_group_cannot_relax_other_rejections() {
    for other in [
        "unknown = true",
        "ui = { mouse = false }, ui = { mouse = true }",
        "provider = { default_model = 1 }",
        "tools = { read = { enabled = false } }",
        r#"permissions = { tools = { read = { default = "deny" } } }"#,
        r#"shell = { scrub_env = ["private_canary"] }"#,
        r#"mcp = { servers = { demo = { disabled = true, url = "https://demo.invalid" } } }"#,
        "models = { auto_refresh = false }",
        r#"providers = { overrides = { native = { base_url = "https://demo.invalid" } } }"#,
        r#"trust = { paths = ["/private_canary"] }"#,
        r#"plugins = { enabled = ["private_canary"] }"#,
        "plugins = { capabilities = {} }",
        "plugins = { config = {} }",
        r#"keybindings = { bindings = { gg = "user.inspect" } }"#,
        r#"keybindings = { bindings = { gg = "/private_canary" } }"#,
        r#"keybindings = { bindings = { "<C-q>" = "native.scroll" } }"#,
    ] {
        let baseline = load(other).err().unwrap();
        let mixed = load(&format!("sessions.group = \"cwd\"\n{other}"))
            .err()
            .unwrap();
        assert!(!format!("{mixed} {mixed:?}").contains("private_canary"));
        match (baseline, mixed) {
            (Error::Input(a), Error::Input(b)) => assert_eq!(a.code(), b.code()),
            (Error::ReservedBinding, Error::ReservedBinding) => {}
            _ => panic!("the refusal changed"),
        }
    }
}

#[test]
fn ignored_input_stays_in_the_byte_budget_and_snapshot_identity() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join(".kage")).unwrap();
    let read = |text: &str| {
        fs::write(root.join(".kage/kage.config.stav"), text).unwrap();
        Roots {
            project: Some(root),
            ..Roots::default()
        }
        .resolve_with_report(&Environment::default(), CommandIds::default(), &[], &[])
    };
    let filled = |text: &str| text.to_owned() + &" ".repeat(64 * 1024 - text.len());
    let cwd = filled(r#"sessions.group = "cwd""#);
    let repo = filled(r#"sessions.group = "repo""#);
    let (first, _) = read(&cwd).unwrap();
    let (second, _) = read(&repo).unwrap();
    assert_eq!(first.resolved.config, second.resolved.config);
    assert_ne!(first.revisions, second.revisions);
    assert!(matches!(read(&(repo+" ")), Err(Error::Input(ref e)) if e.code() == "byte-limit"));
    assert_eq!(read(&cwd).unwrap().0.revisions, first.revisions);
}

#[test]
fn generic_project_schema_does_not_use_the_settings_exception() {
    use kage_plugin::typed_input::{Input, Role, check_inputs};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join(".kage")).unwrap();
    fs::write(
        root.join(".kage/kage.config.stav"),
        r#"sessions = "custom""#,
    )
    .unwrap();
    let inputs = [Input {
        root,
        role: Role::Project,
        schema: "struct Root { sessions: Str }",
    }];
    let data = check_inputs(&inputs, CommandIds::default()).unwrap();
    assert_eq!(
        data[0].value.get("sessions"),
        Some(&stav::Value::Str("custom".to_owned()))
    );
}
