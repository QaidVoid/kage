use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use serde_json::json;

use super::*;
use crate::typed_input::CommandIds;
use crate::typed_input::settings::managed::writer::Writer;

fn fixture() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

fn writer<'a>(root: &'a Path, environment: &'a Environment) -> Writer<'a> {
    Writer {
        root,
        environment,
        commands: CommandIds::default(),
        project: None,
        builtin: &[],
        overridable: &[],
    }
}

#[test]
fn every_registered_option_round_trips_without_persisting_any_other_fields() {
    let dir = fixture();
    let env = Environment::default();
    let writer = writer(dir.path(), &env);
    let mut request = Vec::new();
    for def in OPTIONS {
        let value = option_to_json(&def.default_value());
        request.push(OptionEdit::parse(def.name, &value).unwrap());
    }
    let saved = writer.inspect().unwrap().save_options(&request).unwrap();
    assert_eq!(saved, vec![Origin::Managed; OPTIONS.len()]);
    let roots = crate::typed_input::settings::Roots {
        managed: Some(dir.path()),
        ..Default::default()
    };
    let read = roots
        .resolve(&env, CommandIds::default(), &[], &[])
        .unwrap();
    let (options, errors) = kage_core::options::OptionStore::from_config(&read.resolved.config);
    assert!(errors.is_empty());
    for def in OPTIONS {
        assert_eq!(options.get(def.name), Some(&def.default_value()));
        assert_eq!(
            read.resolved
                .origin(&def.toml.split('.').collect::<Vec<_>>()),
            Origin::Managed
        );
    }
    assert!(read.resolved.config.permissions.is_default());
}

#[test]
fn option_batch_reports_shadowing_and_never_publishes_duplicate_edits() {
    let dir = fixture();
    let root = dir.path();
    let authored = "# keep\nui = { theme = \"user\" }";
    fs::write(root.join("kage.config.stav"), authored).unwrap();
    fs::create_dir(root.join(".kage")).unwrap();
    fs::write(
        root.join(".kage/kage.config.stav"),
        r#"ui = { theme = "project" }"#,
    )
    .unwrap();
    let env = Environment::from_fields(json!({"ui":{"mouse":true}}).as_object().unwrap().clone());
    let mut writer = writer(root, &env);
    writer.project = Some(root);
    let inspection = writer.inspect().unwrap();
    let make = |name, value| OptionEdit::parse(name, &value).unwrap();
    assert!(inspection.save_options(&[]).unwrap().is_empty());
    assert!(!root.join("kage.managed.stav.lock").exists());
    assert!(
        inspection
            .save_options(&[make("mouse", json!(true)), make("mouse", json!(false))])
            .is_err()
    );
    assert!(!root.join("kage.managed.stav").exists());
    assert!(OptionEdit::parse("permissions.tools.shell.default", &json!("allow")).is_err());
    assert!(OptionEdit::parse("theme", &json!(["wrong"])).is_err());
    let saved = inspection
        .save_options(&[
            make("theme", json!("chosen")),
            make("mouse", json!(false)),
            make("compaction_threshold", json!(1)),
        ])
        .unwrap();
    assert_eq!(
        saved,
        [Origin::Project, Origin::Environment, Origin::Managed]
    );
    assert_eq!(
        fs::read_to_string(root.join("kage.config.stav")).unwrap(),
        authored
    );
    let text = fs::read_to_string(root.join("kage.managed.stav")).unwrap();
    assert_eq!(
        text,
        "ui { theme = \"chosen\", mouse = false }\nloop { compaction_threshold = 1.0 }\nschema = 1\n"
    );
    assert!(matches!(
        inspection.save_options(&[make("mouse", json!(true))]),
        Err(WriteError::Changed)
    ));
    let stored = fs::read_to_string(root.join("kage.managed.stav")).unwrap();
    assert_eq!(stored, text);
}

#[test]
fn approvals_do_not_overwrite_a_hidden_deny_or_wildcard_or_follow_changed_rules() {
    let dir = fixture();
    let root = dir.path();
    let text =
        r#"permissions = { tools = {shell = { default = "deny" }}, mcp = { "*" = "deny" } }"#;
    fs::write(root.join("kage.config.stav"), text).unwrap();
    let env = Environment::from_fields(
        json!({"permissions":{"tools":{"shell":{"default":"ask"}}, "mcp":{"*":"ask"}}})
            .as_object()
            .unwrap()
            .clone(),
    );
    let writer = writer(root, &env);
    let ready = writer.inspect().unwrap();
    let rules = crate::typed_input::settings::Roots {
        user: Some(root),
        ..Default::default()
    }
    .resolve(&env, CommandIds::default(), &[], &[])
    .unwrap()
    .resolved
    .config
    .permissions;
    for grant in [
        PermissionGrant::Tool,
        PermissionGrant::Server("local.demo".into()),
        PermissionGrant::Server("*".into()),
        PermissionGrant::Server(String::new()),
    ] {
        assert!(matches!(
            ready.save_always("shell", Some("local.demo"), &grant, &rules),
            Err(WriteError::Scope)
        ));
    }
    assert!(matches!(
        ready.save_always(
            "shell",
            None,
            &PermissionGrant::Tool,
            &PermissionsConfig::default()
        ),
        Err(WriteError::Changed)
    ));
    assert!(matches!(
        ready.save_always(EXIT_PLAN_TOOL, None, &PermissionGrant::Tool, &rules),
        Err(WriteError::Scope)
    ));
    let authored = fs::read_to_string(root.join("kage.config.stav")).unwrap();
    assert_eq!(authored, text);
    assert!(!root.join("kage.managed.stav").exists());
}
