use std::fs;

use super::*;
use kage_core::config::{Config, EditorMode};
use kage_core::permissions::PermissionAction;

fn resolve(user: &str, managed: Option<&str>, project: Option<&str>) -> Result<Settings, Error> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("kage.config.stav"), user).unwrap();
    if let Some(text) = managed {
        fs::write(root.join("kage.managed.stav"), text).unwrap();
    }
    if let Some(text) = project {
        fs::create_dir(root.join(".kage")).unwrap();
        fs::write(root.join(".kage/kage.config.stav"), text).unwrap();
    }
    let roles = Roots {
        user: Some(root),
        managed: managed.map(|_| root),
        project: project.map(|_| root),
    };
    let commands = CommandIds {
        user: &["local.review"],
        project: &["native.scroll"],
    };
    roles.resolve(&Environment::default(), commands, &["native"], &["native"])
}

#[test]
fn absent_user_and_empty_checked_roots_do_not_materialize_defaults() {
    let missing = Roots::default()
        .resolve(&Environment::default(), CommandIds::default(), &[], &[])
        .unwrap();
    assert_eq!(missing.resolved.config, Config::default());
    assert!(missing.revisions.is_empty());
    let empty = resolve("", Some("schema = 1\n"), Some("")).unwrap();
    assert_eq!(empty.resolved.config, Config::default());
    assert_eq!(empty.revisions.len(), 3);
    assert_eq!(empty.resolved.origin(&["ui", "mouse"]), Origin::Default);
    let explicit = resolve("ui = { mouse = true }", None, None).unwrap();
    assert_eq!(explicit.resolved.config, empty.resolved.config);
    assert_eq!(explicit.resolved.origin(&["ui", "mouse"]), Origin::User);
    assert_eq!(explicit.resolved.origin(&["ui", "theme"]), Origin::Default);
}

#[test]
fn checked_symbols_remain_inert_and_distinct_from_command_strings() {
    let source = r#"provider = { default_model = "native/large" }
ui = { editor = "vim", mouse = false, theme = "night" }
keybindings = { leader = ",", bindings = { "<leader>r" = "local.review" } }
plugins = { disabled = ["quiet"], enabled = ["local.review"] }
permissions = { tools = { "s.x__read" = { default = "ask", deny = ["private*"] } } }
models = { auto_refresh = false }"#;
    let settings = resolve(source, None, None).unwrap();
    let cfg = &settings.resolved.config;
    assert_eq!(cfg.provider.default_model, "native/large");
    assert_eq!(cfg.ui.editor, EditorMode::Vim);
    assert!(!cfg.ui.mouse);
    assert!(!cfg.models.auto_refresh);
    assert!(!cfg.plugins.loads("future"));
    assert_eq!(
        cfg.permissions.check("s.x__read", "private items"),
        PermissionAction::Deny
    );
    assert_eq!(
        cfg.permissions.check("s.x__read", "other"),
        PermissionAction::Ask
    );
    let binding = &settings.bindings.user.as_ref().unwrap()[&parse_keys(",r", "").unwrap()];
    assert_eq!(binding.command, "local.review");
    assert_eq!(binding.origin, Origin::User);
    assert!(settings.revisions.contains_key(&binding.origin));
    assert!(cfg.keybindings.bindings.is_empty());
}

#[test]
fn language_priority_cannot_outrank_another_role() {
    let user = r#"ui = exact({ theme = "authored", mouse = false })
shell = { scrub_env = ["TOKEN"] }
plugins = { disabled = ["quiet"] }"#;
    let managed = "ui { theme = \"managed\" }\nshell { scrub_env = [] }\nschema = 1\n";
    let project = r#"ui = { theme = "project" }
plugins = { disabled = ["local"] }"#;
    let result = resolve(user, Some(managed), Some(project))
        .unwrap()
        .resolved;
    assert_eq!(result.config.ui.theme, "project");
    assert!(!result.config.ui.mouse);
    assert_eq!(result.origin(&["ui", "theme"]), Origin::Project);
    assert_eq!(result.origin(&["ui", "mouse"]), Origin::User);
    assert_eq!(result.origin(&["shell", "scrub_env"]), Origin::Managed);
    assert!(result.config.shell.scrub_env.is_empty());
    assert_eq!(result.config.plugins.disabled, ["local", "quiet"]);
    assert!(resolve(user, None, Some(r#"ui = exact({ theme = "x" })"#)).is_err());
}

#[test]
fn project_bindings_require_safe_symbols_and_cannot_retarget_global_mappings() {
    let user = r#"keybindings = { leader = ",", bindings = { "<leader>x" = "local.review" } }"#;
    for input in [
        r#"keybindings = { leader = "x" }"#,
        "keybindings = { timeoutlen = 1 }",
        r#"keybindings = { bindings = { x = "local.review" } }"#,
        r#"keybindings = { bindings = { x = "action:Send" } }"#,
        r#"keybindings = { bindings = { x = "/quit" } }"#,
        r#"plugins = { enabled = ["local.review"] }"#,
        r#"plugins = { capabilities = { bad = ["exec"] } }"#,
        "permissions = { tools = {} }",
    ] {
        assert!(
            matches!(resolve(user, None, Some(input)), Err(Error::Input(_))),
            "{input}"
        );
    }
    let safe = r#"keybindings = { bindings = { "gg" = "native.scroll" } }"#;
    let settings = resolve(user, None, Some(safe)).unwrap();
    assert_eq!(
        settings.bindings.user.as_ref().unwrap()[&parse_keys(",x", "").unwrap()].origin,
        Origin::User
    );
    assert_eq!(
        settings.bindings.project.as_ref().unwrap()[&parse_keys("gg", "").unwrap()].origin,
        Origin::Project
    );
    assert_eq!(settings.resolved.origin(&["keybindings"]), Origin::User);
    assert_eq!(settings.resolved.config.keybindings.leader, ",");
    assert!(settings.resolved.config.keybindings.bindings.is_empty());
    assert!(matches!(
        resolve("", Some(&format!("schema = 1\n{safe}")), None),
        Err(Error::Invalid(_))
    ));
    let duplicate =
        r#"keybindings = { bindings = { "<CR>" = "local.review", "enter" = "local.review" } }"#;
    assert!(matches!(
        resolve(duplicate, None, None),
        Err(Error::Binding)
    ));
}

#[test]
fn nested_maps_models_and_tool_overrides_use_native_names() {
    let user = r#"providers = {
        custom = { demo = {
            base_url = "https://example.invalid",
            headers = { "dotted.name" = "literal" },
            models = [{ id = "model.v2", cost = { input = 0.5, output = 1.0 } }]
        } },
        overrides = { native = { image_generation = true } }
    }"#;
    let result = resolve(user, None, None).unwrap().resolved;
    let demo = &result.config.providers.custom["demo"];
    assert_eq!(demo.headers["dotted.name"], "literal");
    assert_eq!(demo.models[0].id, "model.v2");
    assert_eq!(
        demo.models[0].cost.unwrap().input.to_bits(),
        0.5f64.to_bits()
    );
    assert!(result.config.providers.overrides["native"].image_generation);
    let tools = r#"tools = {
        other = { "server.x__tool" = { enabled = false } },
        generate_speech = { voice = "default", timeout_secs = 5 }
    }"#;
    let result = resolve(tools, None, None).unwrap().resolved;
    assert!(result.config.tools.disabled().contains("server.x__tool"));
    assert_eq!(
        result.config.tools.generate_speech.endpoint.timeout_secs,
        Some(5)
    );
    for bad in [
        "tools = { other = { read = { enabled = false } } }",
        "providers = { overrides = { custom = {} } }",
    ] {
        assert!(matches!(resolve(bad, None, None), Err(Error::Shape)));
    }
}

#[test]
fn a_bad_document_cannot_be_replaced_by_valid_later_settings() {
    for source in [
        r#"permissions = { tools = { shell = { dney = ["private"] } } }"#,
        r#"ui = { mouse = "private" }"#,
        r#"plugins = { config = { x = "private" } }"#,
    ] {
        let err = resolve(source, Some("ui { mouse = true }\nschema = 1\n"), None)
            .err()
            .unwrap();
        assert!(matches!(err, Error::Input(_)));
        assert!(err.to_string().contains("schema"));
        assert!(!format!("{err} {err:?}").contains("private"));
    }
    let models = (0..100)
        .map(|n| format!(r#"{{id = "m{n:03}"}}"#))
        .collect::<Vec<_>>()
        .join(", ");
    let large = format!(
        r#"providers = {{ custom = {{ demo = {{ base_url = "https://example.invalid", models = [{models}] }} }} }}"#
    );
    let err = resolve(&large, Some("ui { mouse = true }\nschema = 1\n"), None)
        .err()
        .unwrap();
    assert!(err.to_string().contains("decoded-limit"));
}

#[test]
fn eighty_models_fit_in_user_and_generated_managed_settings() {
    let models = (0..80)
        .map(|n| format!(r#"{{id = "m{n:03}"}}"#))
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!(
        r#"providers = {{ custom = {{ demo = {{ base_url = "https://example.invalid", models = [{models}] }} }} }}"#
    );
    let settings = resolve(&source, None, None).unwrap();
    let custom = &settings.resolved.config.providers.custom;
    assert_eq!(custom["demo"].models.len(), 80);

    let managed = format!("schema = 1\n{source}\n");
    assert!(crate::typed_input::snapshot::check_generated(&managed).is_ok());
}

#[test]
fn legacy_text_cannot_stand_in_for_a_checked_symbol_with_the_same_spelling() {
    let mut value = Value::Struct {
        name: "Root".into(),
        fields: vec![(
            "keybindings".into(),
            Value::Struct {
                name: "Keys".into(),
                fields: vec![(
                    "bindings".into(),
                    Value::Map(vec![("x".into(), Value::Str("native.scroll".into()))]),
                )],
            },
        )],
    };
    assert!(matches!(
        take_bindings(&mut value, &["native.scroll"]),
        Err(Error::Binding)
    ));
}

#[test]
fn binding_maps_distinguish_inheritance_from_a_present_empty_map() {
    let omitted = resolve("keybindings = {}", None, Some("keybindings = {}")).unwrap();
    assert!(omitted.bindings.user.is_none());
    assert!(omitted.bindings.project.is_none());
    let empty = "keybindings = { bindings = {} }";
    let explicit = resolve(empty, None, Some(empty)).unwrap();
    assert!(explicit.bindings.user.is_some_and(|b| b.is_empty()));
    assert!(explicit.bindings.project.is_some_and(|b| b.is_empty()));
    assert_eq!(explicit.resolved.config, omitted.resolved.config);
    assert!(explicit.resolved.config.keybindings.bindings.is_empty());
}

#[test]
fn normalized_shared_chords_remain_separate_pending_candidates() {
    let user = r#"keybindings = { leader = ",", bindings = { "<leader>x" = "local.review", "<C-q>" = "local.review" } }"#;
    let project = r#"keybindings = { bindings = { ",x" = "native.scroll" } }"#;
    let settings = resolve(user, None, Some(project)).unwrap();
    let sequence = parse_keys(",x", "").unwrap();
    let user = settings.bindings.user.unwrap();
    let project = settings.bindings.project.unwrap();
    assert_eq!(user[&sequence].command, "local.review");
    assert_eq!(user[&sequence].origin, Origin::User);
    assert_eq!(project[&sequence].command, "native.scroll");
    assert_eq!(project[&sequence].origin, Origin::Project);
    assert!(user.contains_key(&parse_keys("Ctrl+Q", "").unwrap()));
    assert!(settings.revisions.contains_key(&user[&sequence].origin));
    assert!(settings.revisions.contains_key(&project[&sequence].origin));
}

#[test]
fn project_bindings_do_not_claim_recovery_or_editor_chords() {
    for (leader, key) in [
        (",", "<C-q>"),
        (",", "Ctrl+C"),
        (",", "Ctrl+G"),
        (",", "<C-g>x"),
        ("Ctrl+Q", "<leader>"),
        ("<C-c>", "<leader>x"),
    ] {
        let user = format!(r#"keybindings = {{ leader = "{leader}" }}"#);
        let project = format!(r#"keybindings = {{ bindings = {{ "{key}" = "native.scroll" }} }}"#);
        assert!(matches!(
            resolve(&user, None, Some(&project)),
            Err(Error::ReservedBinding)
        ));
    }
}

#[test]
fn project_binding_aliases_still_reject_same_role_duplicate_sequences() {
    let project =
        r#"keybindings = { bindings = { "<CR>" = "native.scroll", "enter" = "native.scroll" } }"#;
    assert!(matches!(
        resolve("", None, Some(project)),
        Err(Error::Binding)
    ));
}

#[test]
fn managed_text_outside_the_generated_form_is_not_accepted() {
    let input = "# handwritten\nui = { theme = \"fixture-value\" }";
    let error = resolve("", Some(input), None).err().unwrap();
    assert!(!format!("{error:?} {error}").contains("fixture-value"));
}

#[test]
fn authored_settings_may_group_a_literal_in_parentheses() {
    let settings = resolve("ui = { mouse = (false) }", None, None).unwrap();
    assert!(!settings.resolved.config.ui.mouse);
}
