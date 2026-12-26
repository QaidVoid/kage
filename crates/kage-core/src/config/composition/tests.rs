use figment::providers::{Format, Toml};
use serde_json::json;

use super::*;
use crate::permissions::PermissionAction;
use crate::test_support::process_globals;

fn fields(value: Value) -> Fields {
    serde_json::from_value(value).unwrap()
}

fn resolve(layers: &Layers, env: Value) -> Result<Resolved, Error> {
    layers.resolve(&Environment(fields(env)), &["native", "acp"], &["native"])
}

#[test]
fn supported_settings_match_the_complete_native_snapshot() {
    let text = r#"
        [provider]
        default_model = "native/large"
        [ui]
        editor = "vim"
        theme_light = "dawn"
        mouse = false
        [plugins]
        dir = "extensions"
        registry = "https://registry.invalid"
        disabled = ["quiet"]
        enabled = ["visible"]
        [keybindings]
        timeoutlen = 800
        leader = ","
        [loop]
        compaction_threshold = 0.75
        [agents]
        max_running = 3
        [acp.agents."agent.with.dot"]
        command = "example"
        args = ["--flag"]
        env = {"child.var" = "value"}
        [mcp.servers."s.one"]
        url = "https://server.invalid"
        headers = { "x.y" = "test" }
        disabled_tools = ["not.this"]
        oauth = { client_id = "id", scope = "local" }
        [providers.native]
        base_url = "https://provider.invalid"
        [[providers.custom.local.models]]
        id = "small.v2"
        input = ["text", "image"]
        efforts = ["high"]
        cost = { input = 1.5, output = 2.5 }
        [providers.custom.local]
        base_url = "https://local.invalid"
        [permissions.tools."s.one__tool.name"]
        deny = ["blocked*"]
        default = "ask"
        [permissions.mcp]
        "*" = "deny"
        [shell]
        scrub_env = ["SYNTHETIC"]
        [tools.read]
        max_bytes = 1024
        [tools."s.one__tool.name"]
        enabled = false
        [tools.generate_speech]
        voice = "local"
        timeout_secs = 5
        [trust]
        paths = ["/fixture"]
        parts = {"/fixture.with.dot" = ["instructions"]}
        [host]
        share = false
        [sessions]
        group = "cwd"
        [models]
        auto_refresh = false
    "#;
    let golden: Config = Figment::from(Serialized::defaults(Config::default()))
        .merge(Toml::string(text))
        .extract()
        .unwrap();
    let layers = Layers {
        user: toml::from_str(text).unwrap(),
        ..Layers::default()
    };
    let resolved = resolve(&layers, json!({})).unwrap();
    assert_eq!(resolved.config, golden);
    assert_eq!(
        resolved.origin(&["mcp", "servers", "s.one", "headers", "x.y"]),
        Origin::User
    );
    assert_eq!(
        resolved.origin(&["mcp", "servers", "s", "one", "headers", "x", "y"]),
        Origin::Default
    );
    assert_eq!(
        resolved.origin(&[
            "providers",
            "custom",
            "local",
            "models",
            "0",
            "cost",
            "input"
        ]),
        Origin::User
    );
}

#[test]
fn sparse_maps_merge_and_lists_replace_without_losing_permission_defaults() {
    let layers = Layers {
        user: fields(json!({
            "permissions":{"tools":{"shell":{"default":"ask", "allow":["show*"], "deny":["stop*"]}},"mcp":{"*":"deny"}},
            "mcp":{"servers":{"svc.1":{"command":"run", "args":["old"], "env":{"a.b":"1"}}}},
            "providers":{"custom":{"local":{"base_url":"https://example.invalid","models":[{"id":"old", "name":"old"}]}}}
        })),
        managed: fields(json!({
            "permissions":{"tools":{"shell":{"allow":[]}}},
            "mcp":{"servers":{"svc.1":{"args":[], "env":{"other":"2"}}}},
            "providers":{"custom":{"local":{"models":[{"id":"new"}]}}}
        })),
        ..Layers::default()
    };
    let resolved = resolve(&layers, json!({})).unwrap();
    let cfg = &resolved.config;
    let server = &cfg.mcp.servers["svc.1"];
    assert!(server.args.is_empty());
    assert_eq!(server.env["a.b"], "1");
    assert_eq!(server.env["other"], "2");
    let models = &cfg.providers.custom["local"].models;
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "new");
    assert!(models[0].name.is_empty());
    assert_eq!(
        resolved.origin(&["providers", "custom", "local", "models", "0", "name"]),
        Origin::Default
    );
    assert_eq!(
        cfg.permissions.check("shell", "show all"),
        PermissionAction::Ask
    );
    assert_eq!(
        cfg.permissions.check("shell", "stop now"),
        PermissionAction::Deny
    );
    assert_eq!(cfg.permissions.mcp_action("new"), PermissionAction::Deny);
    assert_eq!(
        resolved.origin(&["permissions", "tools", "shell", "allow"]),
        Origin::Managed
    );
    assert_eq!(
        resolved.origin(&["permissions", "tools", "shell", "deny"]),
        Origin::User
    );
}

#[test]
fn user_disables_survive_managed_project_and_environment_replacements() {
    let layers = Layers {
        user: fields(
            json!({"plugins":{"disabled":["one","shared"],"enabled":["one","two","visible"]}}),
        ),
        managed: fields(json!({"plugins":{"disabled":["two"],"enabled":["two","visible"]}})),
        filtered_project: fields(json!({"plugins":{"disabled":["project"]}})),
        ..Layers::default()
    };
    let project = resolve(&layers, json!({})).unwrap();
    assert_eq!(
        project.config.plugins.disabled,
        ["project", "one", "shared", "two"]
    );
    let result = resolve(&layers, json!({"plugins":{"disabled":["shared","env"]}})).unwrap();
    assert_eq!(
        result.config.plugins.disabled,
        ["shared", "env", "one", "two"]
    );
    assert_eq!(result.origin(&["plugins", "disabled", "2"]), Origin::User);
    assert_eq!(
        result.origin(&["plugins", "disabled", "3"]),
        Origin::Managed
    );
    assert!(result.config.plugins.loads("visible"));
    for name in ["one", "two", "future"] {
        assert!(!result.config.plugins.loads(name));
    }
}

#[test]
fn widening_an_earlier_restriction_is_refused_at_each_step() {
    let restricted = json!({"plugins":{"enabled":["only"]}});
    for enabled in [json!([]), json!(["other"]), json!(["only", "also"])] {
        let wider = json!({"plugins":{"enabled":enabled}});
        let mut layers = Layers {
            user: fields(restricted.clone()),
            managed: fields(wider.clone()),
            ..Layers::default()
        };
        assert!(matches!(
            resolve(&layers, restricted.clone()),
            Err(Error::Restriction(Origin::Managed))
        ));
        layers.managed.clear();
        assert!(matches!(
            resolve(&layers, wider.clone()),
            Err(Error::Restriction(Origin::Environment))
        ));
        layers.managed = std::mem::take(&mut layers.user);
        assert!(matches!(
            resolve(&layers, wider),
            Err(Error::Restriction(Origin::Environment))
        ));
    }
}

#[test]
fn a_project_never_asserts_trust_or_supplies_extension_and_endpoint_authority() {
    for project in [
        json!({"plugins":{"enabled":[]}}),
        json!({"plugins":{"dir":"."}}),
        json!({"plugins":{"registry":"url"}}),
        json!({"plugins":{"config":{"x":{}}}}),
        json!({"plugins":{"capabilities":{"x":[]}}}),
        json!({"keybindings":{}}),
        json!({"keybindings":{"bindings":{"x":"native.scroll"}}}),
        json!({"keybindings":{"leader":"!"}}),
        json!({"keybindings":{"timeoutlen":0}}),
        json!({"provider":{"base_url":"url"}}),
        json!({"providers":{}}),
        json!({"host":{}}),
        json!({"sessions":{}}),
        json!({"trust":{}}),
        json!({"models":{}}),
        json!({"mcp":{}}),
        json!({"acp":{}}),
        json!({"shell":{}}),
        json!({"tools":{}}),
        json!({"permissions":{}}),
    ] {
        let layers = Layers {
            filtered_project: fields(project),
            ..Layers::default()
        };
        assert!(resolve(&layers, json!({})).is_err());
    }
}

#[test]
fn unsupported_inputs_are_refused_even_when_shadowed_without_echoing_secrets() {
    for user in [
        json!({"private":42}),
        json!({"trust":{"parts":{"/fixture":["plugins"]}}}),
        json!({"permissions":{"tools":{"shell":{"dney":["private"]}}}}),
        json!({"permissions":{"tools":{"shell":[]}}}),
        json!({"plugins":{"capabilities":{"private":[]}}}),
        json!({"plugins":{"enabled":null}}),
        json!({"keybindings":{"bindings":{"x":"private"}}}),
        json!({"providers":{"native":{"models":[{"id":"m","cost":{"input":1,"output":2,"private":0}}]}}}),
        json!({"tools":{"generate_image":{"voice":"private"}}}),
        json!({"tools":{"read":{"max_bites":1}}}),
        json!({"tools":{"private":3}}),
        json!({"ui":{"mouse":7}}),
    ] {
        let layers = Layers {
            user: fields(user),
            ..Layers::default()
        };
        let err = resolve(&layers, json!({"ui":{"mouse":true}}))
            .err()
            .unwrap();
        assert!(err.to_string().contains("schema"));
        assert!(!format!("{err:?} {err}").contains("private"));
    }
}

#[test]
fn native_validation_and_provider_cross_references_still_apply() {
    for user in [
        json!({"permissions":{"tools":{"shell":{"deny":["["]}}}}),
        json!({"trust":{"paths":["relative"]}}),
        json!({"shell":{"scrub_env":[""]}}),
        json!({"tools":{"web_search":{"count":0}}}),
        json!({"tools":{"generate_speech":{"timeout_secs":4000}}}),
        json!({"models":{"refresh_interval_hours":0}}),
        json!({"loop":{"compaction_threshold":1.5}}),
        json!({"keybindings":{"leader":"too long"}}),
        json!({"host":{"bind":""}}),
        json!({"providers":{"acp":{}}}),
        json!({"providers":{"custom":{"native":{"base_url":"url","models":[{"id":"m"}]}}}}),
        json!({"providers":{"native":{"models":[{"id":"m","cost":{"input":-1,"output":2}}]}}}),
    ] {
        let layers = Layers {
            user: fields(user.clone()),
            ..Layers::default()
        };
        assert!(resolve(&layers, json!({})).is_err(), "{user}");
    }
}

#[test]
fn model_intent_distinguishes_explicit_defaults_project_and_session() {
    let default = Config::default().provider.default_model;
    let model = json!({"provider":{"default_model":default}});
    let mut layers = Layers::default();
    assert!(resolve(&layers, json!({})).unwrap().user_model.is_none());
    for source in [Origin::User, Origin::Managed, Origin::Environment] {
        let mut env = json!({});
        match source {
            Origin::User => layers.user = fields(model.clone()),
            Origin::Managed => layers.managed = fields(model.clone()),
            _ => env = model.clone(),
        }
        let resolved = resolve(&layers, env).unwrap();
        assert_eq!(resolved.origin(&["provider", "default_model"]), source);
        assert_eq!(resolved.user_model.as_deref(), Some(default.as_str()));
        assert!(!resolved.env_changes);
    }
    layers.filtered_project = fields(json!({"provider":{"default_model":"project:x"}}));
    let resolved = resolve(&layers, json!({})).unwrap();
    assert_eq!(
        resolved.origin(&["provider", "default_model"]),
        Origin::Project
    );
    assert_eq!(resolved.model(None), "project/x");
    assert_eq!(resolved.model(Some("cli:model")), "cli/model");
    assert_eq!(resolved.user_model.as_deref(), Some(default.as_str()));
    layers.user.clear();
    layers.managed.clear();
    assert!(resolve(&layers, json!({})).unwrap().user_model.is_none());
}

#[test]
#[expect(
    clippy::result_large_err,
    reason = "figment::Jail closures must return figment::Error"
)]
fn process_overrides_compare_effective_results_and_fail_conservatively() {
    let _globals = process_globals();
    figment::Jail::expect_with(|jail| {
        let load =
            |layers: &Layers| Environment::capture().and_then(|env| layers.resolve(&env, &[], &[]));
        let mut layers = Layers::default();
        jail.set_env("KAGE_STANDALONE", "1");
        jail.set_env("KAGE_HOST_IDLE_SECS", "7");
        assert!(!env_overrides_active(&load(&layers)));
        jail.set_env("KAGE_UI__MOUSE", "true");
        let same = load(&layers);
        assert!(!env_overrides_active(&same));
        assert_eq!(same.unwrap().origin(&["ui", "mouse"]), Origin::Environment);
        layers.user = fields(json!({"ui":{"mouse":false}}));
        let changed = load(&layers);
        assert!(env_overrides_active(&changed));
        assert!(changed.unwrap().config.ui.mouse);
        jail.set_env("KAGE_UI__MOUSE", "7");
        let broken = load(&layers);
        assert!(env_overrides_active(&broken));
        assert!(broken.is_err());
        jail.set_env("KAGE_UI__MOUSE", "true");
        layers.user = fields(json!({"agents":{"max_depth":-1}}));
        assert!(load(&layers).is_err());
        jail.set_env("KAGE_AGENTS__MAX_DEPTH", "2");
        let repaired = load(&layers);
        assert!(env_overrides_active(&repaired));
        assert_eq!(repaired.unwrap().config.agents.max_depth, 2);
        jail.set_env("KAGE_PLUGINS__ENABLED", "[]");
        layers.user = fields(json!({"plugins":{"enabled":["keep"]}}));
        assert!(matches!(
            load(&layers),
            Err(Error::Restriction(Origin::Environment))
        ));
        Ok(())
    });
}

#[test]
fn later_overrides_never_hide_invalid_authority_rules() {
    for user in [
        json!({"permissions":{"tools":{"shell":{"deny":["INVALID["]}}}}),
        json!({"shell":{"scrub_env":[""]}}),
        json!({"trust":{"paths":["relative"]}}),
    ] {
        let layers = Layers {
            user: fields(user),
            ..Layers::default()
        };
        let env = json!({"permissions":{"tools":{"shell":{"deny":[]}}}, "shell":{"scrub_env":[]}, "trust":{"paths":[]}});
        assert!(matches!(
            resolve(&layers, env),
            Err(Error::Policy(Origin::User))
        ));
    }
}

#[test]
fn project_omission_does_not_mask_a_managed_default_over_author_settings() {
    let layers = Layers {
        user: fields(json!({"ui":{"mouse":false, "theme":"first"}})),
        managed: fields(json!({"ui":{"mouse":true, "theme":"second"}})),
        filtered_project: fields(json!({"ui":{"theme":"third"}})),
        ..Layers::default()
    };
    let resolved = resolve(&layers, json!({"ui":{"theme":"fourth"}})).unwrap();
    assert!(resolved.config.ui.mouse);
    assert_eq!(resolved.origin(&["ui", "mouse"]), Origin::Managed);
    assert_eq!(resolved.config.ui.theme, "fourth");
    assert_eq!(resolved.origin(&["ui", "theme"]), Origin::Environment);
    assert!(resolved.env_changes);
}

#[test]
fn model_origins_follow_effective_set_indices_without_erasing_empty_fields() {
    let mut layers = Layers {
        user: fields(json!({"providers":{
            "native":{"models":[{"id":"override", "input":["text","pdf","video"],"produces":["text"],"efforts":["none","low"]}]},
            "custom":{"local":{"base_url":"https://fixture.invalid","models":[{"id":"custom", "input":["pdf","text","pdf"],"produces":["audio","text","audio"],"efforts":["high","low","high"]}]}}
        }})),
        managed: fields(json!({"providers":{
            "native":{"models":[
                {"id":"override", "input":["pdf","image","text","image"], "produces":["audio","text","audio"], "efforts":["high","low","high"]},
                {"id":"clear", "input":[], "efforts":[]}
            ]}
        }})),
        ..Layers::default()
    };
    let solved = resolve(&layers, json!({})).unwrap();
    let native = &solved.config.providers.overrides["native"].models[0];
    let custom = &solved.config.providers.custom["local"].models[0];
    assert_eq!(native.input.label(), "text image pdf");
    assert_eq!(native.produces.label(), "text audio");
    assert_eq!(
        native
            .efforts
            .iter()
            .map(crate::Effort::as_str)
            .collect::<Vec<_>>(),
        ["low", "high"]
    );
    assert_eq!(custom.input.label(), "text pdf");
    assert_eq!(custom.produces.label(), "text audio");
    for (key, len) in [("input", 3), ("produces", 2), ("efforts", 2)] {
        let final_index = (len - 1).to_string();
        let surplus_index = len.to_string();
        assert_eq!(
            solved.origin(&["providers", "native", "models", "0", key, &final_index]),
            Origin::Managed
        );
        assert_eq!(
            solved.origin(&["providers", "native", "models", "0", key, &surplus_index]),
            Origin::Default
        );
        assert_eq!(
            solved.origin(&["providers", "custom", "local", "models", "0", key, "1"]),
            Origin::User
        );
        assert_eq!(
            solved.origin(&["providers", "custom", "local", "models", "0", key, "2"]),
            Origin::Default
        );
    }
    assert_eq!(
        solved.origin(&["providers", "native", "models", "1", "input"]),
        Origin::Managed
    );
    assert_eq!(
        solved.origin(&["providers", "native", "models", "1", "efforts"]),
        Origin::Managed
    );
    assert_eq!(
        solved.origin(&["providers", "native", "models", "1", "input", "0"]),
        Origin::Default
    );
    assert_eq!(
        solved.origin(&["providers", "native", "models", "1", "produces"]),
        Origin::Default
    );

    layers.managed.clear();
    let env = json!({"providers":{"native": {"models":[{"id":"env","input":["text","text"],"efforts":[]}]}}});
    let solved = resolve(&layers, env).unwrap();
    assert_eq!(
        solved.origin(&["providers", "native", "models", "0", "input", "0"]),
        Origin::Environment
    );
    assert_eq!(
        solved.origin(&["providers", "native", "models", "0", "input", "1"]),
        Origin::Default
    );
    assert_eq!(
        solved.origin(&["providers", "native", "models", "0", "efforts"]),
        Origin::Environment
    );
    assert_eq!(
        solved.origin(&["providers", "native", "models", "0", "efforts", "0"]),
        Origin::Default
    );
}

#[test]
#[expect(
    clippy::result_large_err,
    reason = "figment::Jail closures must return figment::Error"
)]
fn range_repairs_are_material_but_bad_authority_and_wrong_types_are_not_repaired() {
    let _globals = process_globals();
    figment::Jail::expect_with(|jail| {
        let mut layers = Layers {
            user: fields(json!({
                "mcp":{"servers":{"fixture":{"url":"https://fixture.invalid","startup_timeout_secs":-1}}},
                "tools":{"read":{"max_bytes":-1},"web_fetch":{"max_redirects":4_294_967_296_u64}},
                "providers":{"native":{"models":[{"id":"m","max_output":4_294_967_296_u64}]}}
            })),
            ..Layers::default()
        };
        let load = |layers: &Layers| {
            Environment::capture().and_then(|env| layers.resolve(&env, &["native"], &["native"]))
        };
        assert!(load(&layers).is_err());
        jail.set_env("KAGE_MCP__SERVERS__FIXTURE__STARTUP_TIMEOUT_SECS", "2");
        jail.set_env("KAGE_TOOLS__READ__MAX_BYTES", "1200");
        jail.set_env("KAGE_TOOLS__WEB_FETCH__MAX_REDIRECTS", "3");
        jail.set_env(
            "KAGE_PROVIDERS__NATIVE__MODELS",
            r#"[{id="m",max_output=2048}]"#,
        );
        let repaired = load(&layers).unwrap();
        assert!(repaired.env_changes);
        assert_eq!(
            repaired.config.mcp.servers["fixture"].startup_timeout_secs,
            Some(2)
        );
        assert_eq!(repaired.config.tools.read.max_bytes, 1200);
        assert_eq!(repaired.config.tools.web_fetch.max_redirects, 3);
        assert_eq!(
            repaired.config.providers.overrides["native"].models[0].max_output,
            Some(2048)
        );
        for path in [
            &["mcp", "servers", "fixture", "startup_timeout_secs"][..],
            &["tools", "read", "max_bytes"],
            &["tools", "web_fetch", "max_redirects"],
            &["providers", "native", "models", "0", "max_output"],
        ] {
            assert_eq!(repaired.origin(path), Origin::Environment);
        }
        jail.set_env("KAGE_TOOLS__READ__MAX_BYTES", "invalid");
        assert!(env_overrides_active(&load(&layers)));
        assert!(load(&layers).is_err());
        jail.set_env("KAGE_TOOLS__READ__MAX_BYTES", "1200");
        layers.user = fields(json!({"tools":{"read":{"max_bytes":"1200"}}}));
        assert!(matches!(
            load(&layers),
            Err(Error::Unsupported(Origin::User))
        ));
        layers.user = fields(json!({"permissions":{"tools":{"shell":{"deny":["[invalid"]}}}}));
        jail.set_env("KAGE_PERMISSIONS__TOOLS__SHELL__DENY", "[]");
        assert!(matches!(load(&layers), Err(Error::Policy(Origin::User))));
        Ok(())
    });
}

#[test]
fn effective_endpoint_validation_rejects_invalid_shapes_without_echoing_values() {
    for (user, managed) in [
        (
            json!({"mcp":{"servers":{"private.example":{"command":"private-cmd","url":"https://private.invalid"}}}}),
            json!({}),
        ),
        (
            json!({"mcp":{"servers":{"private.example":{"command":"private-cmd"}}}}),
            json!({"mcp":{"servers":{"private.example":{"url":"https://private.invalid"}}}}),
        ),
        (
            json!({"mcp":{"servers":{"private.example":{"disabled":true}}}}),
            json!({}),
        ),
    ] {
        let layers = Layers {
            user: fields(user),
            managed: fields(managed),
            ..Layers::default()
        };
        let error = resolve(&layers, json!({})).err().unwrap();
        assert!(matches!(error, Error::McpTransport));
        assert!(error.to_string().contains("exactly one"));
        assert!(!format!("{error} {error:?}").contains("private"));
    }
    for command in ["", " \t\n"] {
        let mut layers = Layers {
            user: fields(json!({"acp":{"agents":{"private.agent":{"command":command}}}})),
            ..Layers::default()
        };
        let error = resolve(&layers, json!({})).err().unwrap();
        assert!(matches!(error, Error::AcpCommand));
        assert!(error.to_string().contains("nonblank command"));
        assert!(!format!("{error} {error:?}").contains("private"));
        layers.managed =
            fields(json!({"acp":{"agents":{"private.agent":{"command":"fixture-helper"}}}}));
        let config = resolve(&layers, json!({})).unwrap();
        assert_eq!(
            config.config.acp.agents["private.agent"].command,
            "fixture-helper"
        );
        assert_eq!(
            config.origin(&["acp", "agents", "private.agent", "command"]),
            Origin::Managed
        );
    }
}

#[test]
fn a_later_layer_can_complete_partial_endpoint_records() {
    let layers = Layers {
        user: fields(json!({
            "mcp":{"servers":{"local":{"disabled_tools":["off"],"headers":{"x.y":"fixture"}}}},
            "acp":{"agents":{"helper":{"args":["--fixture"]}}}
        })),
        managed: fields(json!({
            "mcp":{"servers":{"local":{"url":"https://fixture.invalid"}}},
            "acp":{"agents":{"helper":{"command":"fixture-helper"}}}
        })),
        ..Layers::default()
    };
    let result = resolve(&layers, json!({})).unwrap();
    let server = &result.config.mcp.servers["local"];
    assert_eq!(server.url.as_deref(), Some("https://fixture.invalid"));
    assert_eq!(server.disabled_tools, ["off"]);
    assert_eq!(server.headers["x.y"], "fixture");
    assert_eq!(result.config.acp.agents["helper"].args, ["--fixture"]);
    assert_eq!(
        result.origin(&["mcp", "servers", "local", "url"]),
        Origin::Managed
    );
    assert!(!result.env_changes);
}

#[test]
#[expect(
    clippy::result_large_err,
    reason = "figment::Jail closures must return figment::Error"
)]
fn endpoint_comparison_validates_with_and_without_real_environment() {
    let _globals = process_globals();
    figment::Jail::expect_with(|jail| {
        let mut layers = Layers {
            user: fields(json!({
                "mcp":{"servers":{"local":{}}},
                "acp":{"agents":{"helper":{"command":" "}}}
            })),
            ..Layers::default()
        };
        let load =
            |layers: &Layers| Environment::capture().and_then(|env| layers.resolve(&env, &[], &[]));
        assert!(matches!(load(&layers), Err(Error::McpTransport)));
        jail.set_env("KAGE_MCP__SERVERS__LOCAL__URL", "https://fixture.invalid");
        assert!(matches!(load(&layers), Err(Error::AcpCommand)));
        jail.set_env("KAGE_ACP__AGENTS__HELPER__COMMAND", "fixture-helper");
        let repaired = load(&layers).unwrap();
        assert!(repaired.env_changes);
        assert_eq!(
            repaired.origin(&["mcp", "servers", "local", "url"]),
            Origin::Environment
        );
        assert_eq!(
            repaired.origin(&["acp", "agents", "helper", "command"]),
            Origin::Environment
        );
        assert_eq!(
            repaired.config.acp.agents["helper"].command,
            "fixture-helper"
        );
        layers.user = fields(json!({"mcp":{"servers":{"local":{"command":"good"}}}}));
        let invalid = load(&layers);
        assert!(env_overrides_active(&invalid));
        assert!(matches!(invalid, Err(Error::McpTransport)));
        Ok(())
    });
}

fn fixture_facts(request: project::FactRequest<'_>) -> project::AuthorityFacts {
    let mut facts = project::AuthorityFacts::default();
    for part in [
        crate::config::TrustPart::Shell,
        crate::config::TrustPart::Mcp,
    ] {
        if request.project.contains_key(part.as_str()) {
            facts.parts.insert(part, [0; 32]);
        }
    }
    facts.host_default = request.compare_host.then_some([0; 32]);
    facts
}

#[test]
fn project_review_uses_only_the_supplied_environment_snapshot() {
    use super::project::{Decision, Files, Review, Status};
    use crate::config::TrustPart;

    let dir = tempfile::tempdir().unwrap();
    let review = |env: &Environment, decision| {
        Review {
            workdir: dir.path(),
            revision: [0; 32],
            project: fields(json!({"shell":{"program":"fixture"}, "mcp":{"allow_sampling":true}})),
            files: Files::new(),
            stored: None,
            decision,
        }
        .resolve(&Layers::default(), env, &[], &[], &|request| {
            Ok(fixture_facts(request))
        })
    };
    let snapshot = |mouse| {
        Environment(fields(json!({
            "trust": {"parts":{(dir.path().to_str().unwrap()):["shell"]}},
            "ui": {"mouse":mouse}
        })))
    };
    let (effective, report) = review(&snapshot(true), Decision::Inspect).unwrap();
    assert!(effective.config.ui.mouse);
    assert_eq!(effective.origin(&["ui", "mouse"]), Origin::Environment);
    assert!(report.standing.contains(&TrustPart::Shell));
    assert_eq!(effective.config.shell.program.as_deref(), Some("fixture"));
    assert!(!effective.config.mcp.allow_sampling);
    let Status::Pending(challenge) = report.status else {
        panic!("expected request")
    };
    assert!(matches!(
        review(&snapshot(false), Decision::Accept(&challenge)),
        Err(Error::Stale)
    ));
    let malformed = Environment(fields(json!({"trust":{"paths":["relative"]}})));
    assert!(matches!(
        review(&malformed, Decision::Inspect),
        Err(Error::Policy(Origin::Environment))
    ));
}

#[test]
fn native_facts_are_mandatory_for_prior_fresh_and_partial_admission() {
    use project::{Decision, Files, Review, Status};

    let root = tempfile::tempdir().unwrap();
    let project = json!({"shell":{"program":"fixture"},"mcp":{"allow_sampling":true}});
    let mut layers = Layers::default();
    let env = Environment::default();
    let review = |layers: &Layers, authority: &project::ProjectFacts<'_>, stored, decision| {
        Review {
            workdir: root.path(),
            revision: [0; 32],
            project: fields(project.clone()),
            files: Files::new(),
            stored,
            decision,
        }
        .resolve(layers, &env, &[], &[], authority)
    };
    let check = review(
        &layers,
        &|request| Ok(fixture_facts(request)),
        None,
        Decision::Inspect,
    )
    .unwrap()
    .1;
    let Status::Pending(token) = check.status else {
        panic!("expected prompt")
    };
    let missing = |_: project::FactRequest<'_>| Ok(project::AuthorityFacts::default());
    assert!(matches!(
        review(&layers, &missing, None, Decision::Accept(&token)),
        Err(Error::ProjectAuthority)
    ));
    let passed = review(
        &layers,
        &|request| Ok(fixture_facts(request)),
        None,
        Decision::Accept(&token),
    )
    .unwrap()
    .1;
    let Status::Accepted(record) = passed.status else {
        panic!("expected approval")
    };
    assert!(matches!(
        review(&layers, &missing, Some(&record), Decision::Inspect),
        Err(Error::ProjectAuthority)
    ));
    layers.user.insert(
        "trust".into(),
        json!({"parts":{(root.path().to_str().unwrap()):["shell"]}}),
    );
    let partial = |req: project::FactRequest<'_>| {
        if !req.project.contains_key("mcp") {
            return Err(Error::ProjectAuthority);
        }
        Ok(fixture_facts(req))
    };
    assert!(matches!(
        review(&layers, &partial, None, Decision::Decline),
        Err(Error::ProjectAuthority)
    ));
}

#[test]
fn environment_variable_names_follow_the_field_path() {
    assert_eq!(env_variable_name(&["ui", "mouse"]), "KAGE_UI__MOUSE");
    assert_eq!(
        env_variable_name(&["providers", "custom", "local"]),
        "KAGE_PROVIDERS__CUSTOM__LOCAL"
    );
    assert_eq!(
        env_variable_name(&["mcp", "servers", "s.one", "url"]),
        "KAGE_MCP__SERVERS__S.ONE__URL"
    );
}

#[test]
fn toml_lines_map_dotted_paths_to_one_based_lines() {
    let text = "[ui]\ntheme = \"dark\"\n\n[plugins]\ndisabled = [\"one\"]\n";
    let lines = toml_lines(text).expect("valid TOML");
    assert_eq!(lines.get("ui"), Some(&1));
    assert_eq!(lines.get("ui.theme"), Some(&2));
    assert_eq!(lines.get("plugins"), Some(&4));
    assert_eq!(lines.get("plugins.disabled"), Some(&5));
    let dotted = toml_lines("ui.mouse = false\n").expect("valid TOML");
    assert_eq!(dotted.get("ui"), Some(&1));
    assert_eq!(dotted.get("ui.mouse"), Some(&1));
    let tables = toml_lines("[[providers.custom.local.models]]\nid = \"m\"\n").expect("valid TOML");
    assert_eq!(tables.get("providers.custom.local.models.0.id"), Some(&2));
    assert!(toml_lines("[broken").is_none());
}

/// The winner comes first and the displaced writes follow oldest to
/// newest, so an explain reading can show the chain in write order.
#[test]
fn shadowed_chains_keep_every_displaced_layer_in_write_order() {
    let layers = Layers {
        user: fields(json!({"ui":{"theme":"first"}})),
        managed: fields(json!({"ui":{"theme":"second"}})),
        filtered_project: fields(json!({"ui":{"theme":"third"}})),
        ..Layers::default()
    };
    let resolved = resolve(&layers, json!({"ui":{"theme":"fourth"}})).expect("supported layers");
    assert_eq!(
        resolved.chain(&["ui", "theme"]),
        vec![
            (
                Origin::Environment,
                Site::Variable {
                    name: "KAGE_UI__THEME".to_owned()
                }
            ),
            (Origin::User, Site::Default),
            (Origin::Managed, Site::Default),
            (Origin::Project, Site::Default),
        ]
    );
    assert_eq!(
        resolved.chain(&["ui", "unset"]),
        vec![(Origin::Default, Site::Default)]
    );
}

/// No live layer binds a mode, so no golden can show a mode-set value;
/// this pins that the model carries such an attribution instead: a
/// further write from any later layer appends its own site to the
/// chain without losing the entries before it.
#[test]
fn a_further_write_appends_its_site_instead_of_replacing_the_chain() {
    let user_file = LayerFile {
        path: PathBuf::from("/fixture/config/kage/config.toml"),
        lines: BTreeMap::from([("ui".to_owned(), 3), ("ui.theme".to_owned(), 3)]),
    };
    let project_file = LayerFile {
        path: PathBuf::from("/fixture/project/.kage/config.toml"),
        lines: BTreeMap::from([("ui.theme".to_owned(), 7)]),
    };
    let mut origins = Origins::default();
    let user_sites = |path: &[String]| file_site(Some(&user_file), path);
    origins.record(
        Origin::User,
        &fields(json!({"ui":{"theme":"a"}})),
        &user_sites,
    );
    let project_sites = |path: &[String]| file_site(Some(&project_file), path);
    origins.children.get_mut("ui").unwrap().update(
        Origin::Project,
        &json!({"theme":"b"}),
        &mut vec!["ui".to_owned()],
        &project_sites,
    );
    origins
        .children
        .get_mut("ui")
        .and_then(|ui| ui.children.get_mut("theme"))
        .expect("the theme node")
        .displace(
            Origin::Environment,
            Site::Variable {
                name: "KAGE_UI__THEME".to_owned(),
            },
        );
    let resolved = Resolved {
        config: Config::default(),
        user_model: None,
        origins,
        env_changes: true,
    };
    assert_eq!(
        resolved.chain(&["ui", "theme"]),
        vec![
            (
                Origin::Environment,
                Site::Variable {
                    name: "KAGE_UI__THEME".to_owned()
                }
            ),
            (
                Origin::User,
                Site::File {
                    path: "/fixture/config/kage/config.toml".to_owned(),
                    line: Some(3)
                }
            ),
            (
                Origin::Project,
                Site::File {
                    path: "/fixture/project/.kage/config.toml".to_owned(),
                    line: Some(7)
                }
            ),
        ]
    );
}

/// Every layer stamps its own site: the file and line for the file
/// layers, the derived variable name for the environment, and the
/// built-in default where nothing wrote the value.
#[test]
fn sites_stamp_each_layer_with_its_own_file_line_or_variable() {
    let user_text = "[ui]\ntheme = \"user\"\n";
    let project_text = "[ui]\ntheme = \"project\"\n";
    let layers = Layers {
        user: toml::from_str(user_text).unwrap(),
        filtered_project: toml::from_str(project_text).unwrap(),
        user_file: Some(LayerFile {
            path: PathBuf::from("/fixture/config/kage/config.toml"),
            lines: toml_lines(user_text).unwrap(),
        }),
        project_file: Some(LayerFile {
            path: PathBuf::from("/fixture/project/.kage/config.toml"),
            lines: toml_lines(project_text).unwrap(),
        }),
        ..Layers::default()
    };
    let resolved = resolve(&layers, json!({"ui":{"mouse":true}})).expect("supported layers");
    assert_eq!(
        resolved.chain(&["ui", "theme"]),
        vec![
            (
                Origin::Project,
                Site::File {
                    path: "/fixture/project/.kage/config.toml".to_owned(),
                    line: Some(2)
                }
            ),
            (
                Origin::User,
                Site::File {
                    path: "/fixture/config/kage/config.toml".to_owned(),
                    line: Some(2)
                }
            ),
        ]
    );
    assert_eq!(
        resolved.chain(&["ui", "mouse"]),
        vec![(
            Origin::Environment,
            Site::Variable {
                name: "KAGE_UI__MOUSE".to_owned()
            }
        )]
    );
}

/// A value a layer check refuses stays out of the layer instead of
/// failing the whole resolve, so a file with an unknown key still
/// explains the keys around it.
#[test]
fn admitted_layers_drop_refused_keys_without_dropping_their_neighbours() {
    let user = fields(json!({
        "ui":{"theme":"dark", "private":42},
        "mcp":{"servers":{
            "good":{"command":"run", "private":1},
            "bad":{"nope":true}
        }},
        "plugins":{"config":{"my-lint":{"strict":true}}}
    }));
    let layers = Layers {
        user: fields::admitted(&user).0,
        ..Layers::default()
    };
    let resolved = resolve(&layers, json!({})).expect("refused keys are dropped first");
    assert_eq!(resolved.origin(&["ui", "theme"]), Origin::User);
    assert_eq!(resolved.origin(&["ui", "private"]), Origin::Default);
    assert_eq!(
        resolved.origin(&["mcp", "servers", "good", "command"]),
        Origin::User
    );
    assert_eq!(
        resolved.origin(&["mcp", "servers", "good", "private"]),
        Origin::Default
    );
    assert_eq!(resolved.origin(&["mcp", "servers", "bad"]), Origin::Default);
    assert_eq!(
        resolved.origin(&["plugins", "config", "my-lint", "strict"]),
        Origin::User
    );
    assert_eq!(
        fields::admitted(&user).1,
        vec![
            "mcp.servers.bad.nope",
            "mcp.servers.good.private",
            "ui.private"
        ]
    );
}

/// An element of a plain array has no key of its own, so its site
/// carries the line of the nearest declared ancestor key.
#[test]
fn an_array_element_inherits_the_line_of_its_declaring_key() {
    let text = "[ui]\nmouse = false\n\n[plugins]\ndisabled = [\"old-lint\"]\n";
    let lines = toml_lines(text).expect("valid toml");
    let layers = Layers {
        user: toml::from_str(text).unwrap(),
        user_file: Some(LayerFile {
            path: PathBuf::from("/fixture/config/kage/config.toml"),
            lines,
        }),
        ..Layers::default()
    };
    let resolved = resolve(&layers, json!({})).expect("supported layers");
    assert_eq!(
        resolved.chain(&["plugins", "disabled", "0"]),
        vec![(
            Origin::User,
            Site::File {
                path: "/fixture/config/kage/config.toml".to_owned(),
                line: Some(5)
            }
        )]
    );
}
