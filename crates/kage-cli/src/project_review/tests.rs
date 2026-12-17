mod routes;

use super::*;
use kage_core::config::composition::project::{Approval, Decision, Files, Report, Review, Status};
use kage_core::config::composition::{Environment, Fields, Layers, Resolved};
use serde_json::json;

fn fields(value: Value) -> Fields {
    let Value::Object(fields) = value else {
        panic!("expected fixture object")
    };
    fields
}
use kage_core::config::TrustPart;
use std::path::Path;

fn query(
    workdir: &Path,
    layers: &Layers,
    environment: &Environment,
    project: &Value,
    stored: Option<&Approval>,
    decision: Decision<'_>,
) -> (Resolved, Report) {
    Review {
        workdir,
        revision: [0; 32],
        project: fields(project.clone()),
        files: Files::new(),
        stored,
        decision,
    }
    .resolve(
        layers,
        environment,
        &["openai", "acp", "anthropic"],
        &["openai", "anthropic", "deepseek", "google"],
        &facts,
    )
    .unwrap()
}

fn approve(
    workdir: &Path,
    layers: &Layers,
    environment: &Environment,
    project: &Value,
) -> Approval {
    let (_, report) = query(
        workdir,
        layers,
        environment,
        project,
        None,
        Decision::Inspect,
    );
    let Status::Pending(token) = report.status else {
        panic!("expected challenge")
    };
    let (_, report) = query(
        workdir,
        layers,
        environment,
        project,
        None,
        Decision::Accept(&token),
    );
    let Status::Accepted(record) = report.status else {
        panic!("expected approval")
    };
    record
}

fn inspect(
    workdir: &Path,
    layers: &Layers,
    environment: &Environment,
    project: &Value,
    stored: &Approval,
) -> (Resolved, Report) {
    query(
        workdir,
        layers,
        environment,
        project,
        Some(stored),
        Decision::Inspect,
    )
}

#[test]
fn explicit_delegate_follows_the_selected_custom_provider() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "provider":{"default_model":"other/parent"},
            "providers":{"custom":{
                "fixture":{"base_url":"https://target.invalid","models_url":"https://models.invalid"},
                "other":{"base_url":"https://unrelated.invalid","models_url":"https://models.invalid"}
            }}
        })),
        ..Layers::default()
    };
    let mut project = json!({
        "agents":{"model":"fixture:deploy/workflow:v1"},
        "provider":{"default_model":"other/project"},
        "permissions":{"tools":{"agent":{"default":"allow"}}}
    });
    let record = approve(root, &layers, &env, &project);
    layers.user.get_mut("providers").unwrap()["custom"]["other"]["base_url"] =
        json!("https://edited.invalid");
    assert!(matches!(
        inspect(root, &layers, &env, &project, &record).1.status,
        Status::Reused
    ));
    layers.user.get_mut("provider").unwrap()["default_model"] = json!("other/different");
    project["provider"]["default_model"] = json!("other/new");
    assert!(matches!(
        inspect(root, &layers, &env, &project, &record).1.status,
        Status::Reused
    ));
    layers.user.get_mut("providers").unwrap()["custom"]["fixture"]["base_url"] =
        json!("https://retargeted.invalid");
    let (settings, report) = inspect(root, &layers, &env, &project, &record);
    assert!(report.withheld.contains(&TrustPart::Permissions));
    assert!(!settings.config.permissions.allows_by_default("agent"));
    layers.user.get_mut("providers").unwrap()["custom"]["fixture"]["base_url"] =
        json!("https://target.invalid");
    project["agents"]["model"] = json!("fixture/deploy/workflow:v1");
    assert!(matches!(
        inspect(root, &layers, &env, &project, &record).1.status,
        Status::Reused
    ));
}

#[test]
fn inherited_delegate_binds_both_configured_parent_providers() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "provider":{"default_model":"anthropic/parent"},
            "providers":{"openai":{"base_url":"https://original.invalid"}, "anthropic":{"base_url":"https://host.invalid"}, "custom":{"third":{"base_url":"https://unrelated.invalid","models_url":"https://models.invalid"}}}
        })),
        ..Layers::default()
    };
    let mut project = json!({
        "provider":{"default_model":"openai:child"},
        "permissions":{"tools":{"swarm":{"default":"allow"}}}
    });
    let record = approve(root, &layers, &env, &project);
    layers.user.get_mut("providers").unwrap()["custom"]["third"]["base_url"] =
        json!("https://unrelated-edited.invalid");
    assert!(matches!(
        inspect(root, &layers, &env, &project, &record).1.status,
        Status::Reused
    ));
    layers.user.get_mut("providers").unwrap()["anthropic"]["base_url"] =
        json!("https://host-edited.invalid");
    let (_, changed) = inspect(root, &layers, &env, &project, &record);
    assert!(changed.withheld.contains(&TrustPart::Permissions));
    layers.user.get_mut("providers").unwrap()["anthropic"]["base_url"] =
        json!("https://host.invalid");
    layers.user.get_mut("providers").unwrap()["openai"]["base_url"] =
        json!("https://changed.invalid");
    let (_, report) = inspect(root, &layers, &env, &project, &record);
    assert!(report.withheld.contains(&TrustPart::Permissions));
    layers.user.get_mut("providers").unwrap()["openai"]["base_url"] =
        json!("https://original.invalid");
    project["provider"]["default_model"] = json!("openai/child");
    assert!(matches!(
        inspect(root, &layers, &env, &project, &record).1.status,
        Status::Reused
    ));
}

#[test]
fn exact_acp_delegate_binds_the_matching_launch_definition_only() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "acp":{"agents":{
                "fixture":{"command":"fixture-before","args":["one"],"env":{"FIXTURE":"value"}},
                "other":{"command":"unrelated"}
            }}
        })),
        ..Layers::default()
    };
    let project = json!({
        "agents":{"model":"acp/fixture"},
        "permissions":{"tools":{"agent":{"default":"allow"}}}
    });
    let record = approve(root, &layers, &env, &project);
    layers.user.get_mut("acp").unwrap()["agents"]["other"]["command"] =
        json!("changed-but-unrelated");
    assert!(matches!(
        inspect(root, &layers, &env, &project, &record).1.status,
        Status::Reused
    ));
    for (key, value) in [
        ("command", json!("fixture-after")),
        ("args", json!(["two"])),
        ("env", json!({"FIXTURE":"else"})),
    ] {
        let target = &mut layers.user.get_mut("acp").unwrap()["agents"]["fixture"][key];
        let original = std::mem::replace(target, value);
        let (_, report) = inspect(root, &layers, &env, &project, &record);
        assert!(report.withheld.contains(&TrustPart::Permissions));
        layers.user.get_mut("acp").unwrap()["agents"]["fixture"][key] = original;
    }
}

#[test]
fn delegation_binds_ui_thinking_only_when_enabled_and_inherited() {
    let dir = tempfile::tempdir().unwrap();
    for (depth, thinking, reuse) in [
        (1, "inherit", false),
        (1, "medium", true),
        (0, "inherit", true),
    ] {
        let env = Environment::default();
        let mut project = json!({
            "ui":{"thinking_level":"low"},
            "agents":{"max_depth":depth,"thinking":thinking},
            "permissions":{"tools":{"agent":{"default":"allow"}}}
        });
        let layers = Layers::default();
        let record = approve(dir.path(), &layers, &env, &project);
        project["ui"]["thinking_level"] = json!("high");
        let (_, report) = inspect(dir.path(), &layers, &env, &project, &record);
        assert_eq!(matches!(report.status, Status::Reused), reuse);
    }
}

#[test]
fn delegation_thinking_pin_and_inherit_require_new_consent_even_at_same_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let layers = Layers::default();
    let env = Environment::default();
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for tool in ["agent", "swarm"] {
        for (before, after) in [("low", "inherit"), ("inherit", "low")] {
            let mut project = json!({
                "agents":{"max_depth":1,"thinking":before},
                "ui":{"thinking_level":"low"},
                "permissions":{"tools":{(tool):{"default":"allow"}}}
            });
            let record = approve(root, &layers, &env, &project);
            let (settings, report) = inspect(root, &layers, &env, &project, &record);
            assert!(matches!(report.status, Status::Reused));
            assert!(settings.config.permissions.allows_by_default(tool));
            assert_eq!(
                delegation_setup(&settings.config).thinking,
                (before != "inherit").then_some(kage_core::ThinkingLevel::Low)
            );

            project["agents"]["thinking"] = json!(after);
            let (settings, report) = inspect(root, &layers, &env, &project, &record);
            assert_eq!(
                delegation_setup(&settings.config).thinking,
                (after != "inherit").then_some(kage_core::ThinkingLevel::Low)
            );
            observed.push((
                tool,
                before,
                after,
                matches!(report.status, Status::Pending(_)),
                report.withheld.contains(&TrustPart::Permissions),
                settings.config.permissions.allows_by_default(tool),
            ));
            expected.push((tool, before, after, true, true, false));
            let replacement = approve(root, &layers, &env, &project);
            let (settings, report) = inspect(root, &layers, &env, &project, &replacement);
            assert!(matches!(report.status, Status::Reused));
            assert!(settings.config.permissions.allows_by_default(tool));
        }
    }
    assert_eq!(observed, expected);
}

#[test]
fn delegation_thinking_receipt_keeps_masked_inactive_and_unrelated_edits_reusable() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for tool in ["agent", "swarm"] {
        for (case, next_thinking) in [
            ("real-disabled", "inherit"),
            ("zero-depth", "inherit"),
            ("masked", "inherit"),
            ("pinned-ui", "low"),
            ("unrelated", "low"),
        ] {
            let mut layers = Layers::default();
            if case == "real-disabled" {
                layers.user = fields(json!({"tools":{(tool):{"enabled":false}}}));
            }
            let env = if case == "masked" {
                Environment::from_fields(fields(json!({"agents":{"thinking":"low"}})))
            } else {
                Environment::default()
            };
            let mut project = json!({
                "agents":{"max_depth":u8::from(case != "zero-depth"),"thinking":"low"},
                "ui":{"thinking_level":"low"},
                "permissions":{"tools":{(tool):{"default":"allow"}}}
            });
            let record = approve(root, &layers, &env, &project);
            project["agents"]["thinking"] = json!(next_thinking);
            if case == "pinned-ui" {
                project["ui"]["thinking_level"] = json!("high");
            }
            if case == "unrelated" {
                project["ui"]["mouse"] = json!(false);
            }
            let (settings, report) = inspect(root, &layers, &env, &project, &record);
            assert!(matches!(report.status, Status::Reused), "{tool} {case}");
            assert!(report.withheld.is_empty(), "{tool} {case}");
            assert!(settings.config.permissions.allows_by_default(tool));
        }
    }
}

#[test]
fn mcp_sampling_tracks_the_user_managed_environment_model_not_the_projects() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut layers = Layers {
        user: fields(json!({
            "provider":{"default_model":"anthropic/unused"},
            "providers":{"openai":{"base_url":"https://original.invalid"},"anthropic":{"base_url":"https://irrelevant.invalid"}},
            "acp":{"agents":{"fixture":{"command":"fixture-one"},"other":{"command":"irrelevant"}}},
        })),
        managed: fields(json!({"provider":{"default_model":"openai/host"}})),
        ..Layers::default()
    };
    let empty = Environment::default();
    let mut project = json!({
        "provider":{"default_model":"anthropic/project"},
        "mcp":{"allow_sampling":true}
    });
    let managed_record = approve(root, &layers, &empty, &project);
    project["provider"]["default_model"] = json!("anthropic/new");
    layers.user.get_mut("providers").unwrap()["anthropic"]["base_url"] =
        json!("https://unrelated.invalid");
    assert!(matches!(
        inspect(root, &layers, &empty, &project, &managed_record)
            .1
            .status,
        Status::Reused
    ));
    layers.user.get_mut("providers").unwrap()["openai"]["base_url"] =
        json!("https://retargeted.invalid");
    let (settings, report) = inspect(root, &layers, &empty, &project, &managed_record);
    assert!(report.withheld.contains(&TrustPart::Mcp));
    assert!(!settings.config.mcp.allow_sampling);
    let env = Environment::from_fields(fields(json!({"provider":{"default_model":"acp:fixture"}})));
    let env_record = approve(root, &layers, &env, &project);
    let env = Environment::from_fields(fields(json!({"provider":{"default_model":"acp/fixture"}})));
    layers.user.get_mut("providers").unwrap()["openai"]["base_url"] =
        json!("https://unselected.invalid");
    layers.user.get_mut("acp").unwrap()["agents"]["other"]["command"] = json!("unrelated");
    assert!(matches!(
        inspect(root, &layers, &env, &project, &env_record).1.status,
        Status::Reused
    ));
    layers.user.get_mut("acp").unwrap()["agents"]["fixture"]["command"] = json!("fixture-two");
    assert!(
        inspect(root, &layers, &env, &project, &env_record)
            .1
            .withheld
            .contains(&TrustPart::Mcp)
    );
}

#[test]
fn only_effective_mcp_sampling_binds_the_configured_host_destination() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for allowed in [false, true] {
        let mut layers = Layers {
            user: fields(json!({
                "provider":{"default_model":"fixture/host"},
                "providers":{"custom":{"fixture":{"base_url":"https://original.invalid","models_url":"https://models.invalid"}}},
                "mcp":{"allow_sampling":true}
            })),
            ..Layers::default()
        };
        let env = Environment::from_fields(fields(json!({"mcp":{"allow_sampling":allowed}})));
        let project = json!({"mcp":{"servers":{"fixture":{"command":"fixture-inert"}}}});
        let record = approve(root, &layers, &env, &project);
        layers.user.get_mut("providers").unwrap()["custom"]["fixture"]["base_url"] =
            json!("https://changed.invalid");
        let (settings, report) = inspect(root, &layers, &env, &project, &record);
        assert_eq!(matches!(report.status, Status::Reused), !allowed);
        assert_eq!(
            settings.config.mcp.servers.contains_key("fixture"),
            !allowed
        );
    }
}

#[test]
fn credential_dependent_custom_slot_binds_its_possible_same_id_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    for (selector, reused) in [("", true), ("FIXTURE_KEY_REF", false)] {
        let mut layers = Layers {
            user: fields(json!({
                "providers":{
                    "custom":{"deepseek":{"base_url":"https://custom.invalid","api_key_env":selector,"models_url":"https://models.invalid"}},
                    "deepseek":{"base_url":"https://catalog.invalid"}
                }
            })),
            ..Layers::default()
        };
        let project = json!({
            "agents":{"model":"deepseek/model"},
            "permissions":{"tools":{"agent":{"default":"allow"}}}
        });
        let record = approve(dir.path(), &layers, &env, &project);
        layers.user.get_mut("providers").unwrap()["deepseek"]["base_url"] =
            json!("https://changed.invalid");
        let (_, report) = inspect(dir.path(), &layers, &env, &project, &record);
        assert_eq!(matches!(report.status, Status::Reused), reused);
    }
}

#[test]
fn configured_fingerprint_ignores_other_model_metadata_but_binds_all_matching_patches() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let root = dir.path();
    let mut layers = Layers {
        user: fields(json!({
            "provider":{"default_model":"openai/target"},
            "providers":{"openai":{"models":[
                {"id":"target","max_output":100},
                {"id":"target","max_output":200},
                {"id":"unrelated","max_output":300}
            ]}}
        })),
        ..Layers::default()
    };
    let project = json!({"mcp":{"allow_sampling":true}});
    let record = approve(root, &layers, &env, &project);
    layers.user.get_mut("providers").unwrap()["openai"]["models"][2]["max_output"] = json!(301);
    assert!(matches!(
        inspect(root, &layers, &env, &project, &record).1.status,
        Status::Reused
    ));
    layers.user.get_mut("providers").unwrap()["openai"]["models"][1]["max_output"] = json!(201);
    assert!(
        inspect(root, &layers, &env, &project, &record)
            .1
            .withheld
            .contains(&TrustPart::Mcp)
    );
}

#[test]
fn layered_noop_can_change_the_host_model_for_admitted_sampling_or_delegation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut layers = Layers {
        user: fields(json!({"provider":{"default_model":"anthropic/host"}})),
        ..Layers::default()
    };
    let empty = Environment::default();
    let env = Environment::from_fields(fields(
        json!({"provider":{"default_model":"openai/project"}}),
    ));
    for (key, section, part) in [
        ("mcp", json!({"allow_sampling":true}), TrustPart::Mcp),
        (
            "permissions",
            json!({"tools":{"agent":{"default":"allow"}}}),
            TrustPart::Permissions,
        ),
        (
            "tools",
            json!({"swarm":{"description":"fixture"}}),
            TrustPart::Tools,
        ),
    ] {
        let mut project = json!({"provider":{"default_model":"openai/project"}});
        project[key] = section;
        let record = approve(root, &layers, &empty, &project);
        let (withheld, report) = inspect(root, &layers, &env, &project, &record);
        assert!(
            withheld.env_changes,
            "the stored approval would still admit the part without env"
        );
        assert!(report.withheld.contains(&part));
        let (unapproved, _) = query(root, &layers, &env, &project, None, Decision::Inspect);
        assert!(
            unapproved.env_changes,
            "the separate host default changed even without a project approval"
        );
        let (declined, _) = query(
            root,
            &layers,
            &env,
            &project,
            Some(&record),
            Decision::Decline,
        );
        assert!(
            declined.env_changes,
            "the separate host default changed despite declined project authority"
        );
        let Status::Pending(token) = report.status else {
            panic!("expected current challenge")
        };
        let (admitted, report) = query(
            root,
            &layers,
            &env,
            &project,
            Some(&record),
            Decision::Accept(&token),
        );
        assert!(matches!(report.status, Status::Accepted(_)));
        assert!(
            admitted.env_changes,
            "an admitted part can use the changed host model"
        );
        let before = query(
            root,
            &layers,
            &empty,
            &project,
            Some(&record),
            Decision::Inspect,
        )
        .0;
        assert_eq!(
            admitted.config, before.config,
            "layered Config was unchanged"
        );
    }
    layers.user.insert(
        "trust".into(),
        json!({"parts":{(root.to_str().unwrap()):["mcp"]}}),
    );
    let project = json!({
        "provider":{"default_model":"openai/project"},
        "mcp":{"allow_sampling":true},
        "permissions":{"tools":{"agent":{"default":"allow"}}}
    });
    let (settings, report) = query(root, &layers, &env, &project, None, Decision::Inspect);
    assert!(matches!(report.status, Status::Pending(_)));
    assert!(report.standing.contains(&TrustPart::Mcp));
    assert!(report.withheld.contains(&TrustPart::Permissions));
    assert!(
        settings.env_changes,
        "standing part is admitted even with another part pending"
    );
}

#[test]
fn disabled_or_independent_uses_do_not_hide_a_changed_host_default() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut layers = Layers {
        user: fields(json!({
            "provider":{"default_model":"anthropic/host"},"trust":{"paths":[root]},"ui":{"theme":"before"}
        })),
        ..Layers::default()
    };
    let model_env = Environment::from_fields(fields(
        json!({"provider":{"default_model":"openai/project"}}),
    ));
    for mut project in [
        json!({"mcp":{"allow_sampling":false}}),
        json!({"agents":{"model":"openai/direct"},"permissions":{"tools":{"agent":{"default":"allow"}}}}),
        json!({"agents":{"max_depth":0},"permissions":{"tools":{"swarm":{"default":"allow"}}}}),
        json!({"permissions":{"tools":{"read":{"default":"allow"}}}}),
    ] {
        project["provider"] = json!({"default_model":"openai/project"});
        let (settings, report) =
            query(root, &layers, &model_env, &project, None, Decision::Inspect);
        assert!(matches!(report.status, Status::Covered));
        assert!(
            settings.env_changes,
            "normal host session still has its configured default"
        );
    }

    let project = json!({"provider":{"default_model":"openai/project"},"mcp":{"allow_sampling":true},"ui":{"theme":"after"}});
    let theme_env = Environment::from_fields(fields(json!({"ui":{"theme":"after"}})));
    let (settings, _) = query(root, &layers, &theme_env, &project, None, Decision::Inspect);
    assert!(
        !settings.env_changes,
        "masked host cosmetic edit is not relevant"
    );
    layers
        .user
        .insert("provider".into(), json!({"default_model":"openai/project"}));
    let (settings, _) = query(root, &layers, &model_env, &project, None, Decision::Inspect);
    assert!(
        !settings.env_changes,
        "identical host and layered destination is a real no-op"
    );
}

#[test]
fn real_delegate_disable_only_counts_while_it_is_admitted() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::from_fields(fields(
        json!({"provider":{"default_model":"openai/project"}}),
    ));
    let mut layers = Layers {
        user: fields(json!({
            "provider":{"default_model":"anthropic/host"},
            "trust":{"paths":[root]},
            "tools":{"rename":{"swarm":"advertised"}}
        })),
        ..Layers::default()
    };
    let mut project = json!({
        "provider":{"default_model":"openai/project"},
        "permissions":{"tools":{"swarm":{"default":"allow"}}},
        "tools":{"swarm":{"enabled":false}}
    });
    let (settings, report) = query(root, &layers, &env, &project, None, Decision::Inspect);
    assert!(matches!(report.status, Status::Covered));
    assert!(settings.config.tools.disabled().contains("swarm"));
    assert!(
        settings.env_changes,
        "the host can still use its changed default even with delegation disabled"
    );

    project["tools"] = json!({"advertised":{"enabled":false}});
    let (settings, _) = query(root, &layers, &env, &project, None, Decision::Inspect);
    assert!(!settings.config.tools.disabled().contains("swarm"));
    assert!(
        settings.env_changes,
        "an advertised-name toggle does not disable the real delegate"
    );

    project["tools"] = json!({"swarm":{"enabled":false}});
    layers.user.remove("trust");
    let record = approve(root, &layers, &Environment::default(), &project);
    let (settings, report) = inspect(root, &layers, &env, &project, &record);
    assert!(matches!(report.status, Status::Reused));
    assert!(settings.env_changes);

    layers.user.insert(
        "trust".into(),
        json!({"parts":{(root.to_str().unwrap()):["permissions"]}}),
    );
    let (settings, report) = query(root, &layers, &env, &project, None, Decision::Inspect);
    assert!(matches!(report.status, Status::Pending(_)));
    assert!(report.standing.contains(&TrustPart::Permissions));
    assert!(report.withheld.contains(&TrustPart::Tools));
    assert!(!settings.config.tools.disabled().contains("swarm"));
    assert!(
        settings.env_changes,
        "standing named permission can rely on the host when the disable is withheld"
    );
}

#[test]
fn pinned_delegates_bind_each_inherited_loop_setting() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let layers = Layers::default();
    for name in ["agent", "swarm"] {
        let mut project = json!({
            "agents":{"model":"openai/pinned","thinking":"medium"},
            "loop":{"max_provider_retries":0,"compaction_threshold":0.8,"compaction_reserve_tokens":0},
        });
        project["permissions"] = json!({"tools":{(name):{"default":"allow"}}});
        let record = approve(root, &layers, &env, &project);
        for (key, value) in [
            ("max_provider_retries", json!(10)),
            ("compaction_threshold", json!(0.45)),
            ("compaction_reserve_tokens", json!(1410)),
        ] {
            let mut changed = project.clone();
            changed["loop"][key] = value;
            let (settings, report) = inspect(root, &layers, &env, &changed, &record);
            assert!(matches!(report.status, Status::Pending(_)));
            assert!(!settings.config.permissions.allows_by_default(name));
            let updated = approve(root, &layers, &env, &changed);
            let (covered, _) = inspect(root, &layers, &env, &changed, &updated);
            assert_eq!(settings.config.loop_settings, covered.config.loop_settings);
            assert!(covered.config.permissions.allows_by_default(name));
        }
    }
}

#[test]
fn disabled_and_masked_delegation_do_not_bind_unused_loop_changes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (depth, disabled, env) in [
        (0, false, Environment::default()),
        (1, true, Environment::default()),
        (
            1,
            false,
            Environment::from_fields(fields(json!({"loop":{"max_provider_retries":2}}))),
        ),
    ] {
        let mut layers = Layers::default();
        if disabled {
            layers.user = fields(json!({"tools":{"agent":{"enabled":false}}}));
        }
        let mut project = json!({
            "agents":{"max_depth":depth,"model":"openai/pinned","thinking":"medium"},
            "permissions":{"tools":{"agent":{"default":"allow"}}},
            "loop":{"max_provider_retries":0}
        });
        let record = approve(root, &layers, &env, &project);
        project["loop"]["max_provider_retries"] = json!(10);
        let (_, report) = inspect(root, &layers, &env, &project, &record);
        assert!(matches!(report.status, Status::Reused));
    }
}

#[test]
fn disabling_sampling_can_revoke_exact_admission_even_if_the_withheld_layer_is_a_noop() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let layers = Layers::default();
    let empty = Environment::default();
    let disabled = Environment::from_fields(fields(json!({"mcp":{"allow_sampling":false}})));
    let project = json!({"mcp":{"allow_sampling":true}});
    let record = approve(root, &layers, &empty, &project);
    let (prior, report) = inspect(root, &layers, &empty, &project, &record);
    assert!(matches!(report.status, Status::Reused));
    assert!(prior.config.mcp.allow_sampling);
    let (settings, report) = inspect(root, &layers, &disabled, &project, &record);
    assert!(matches!(report.status, Status::Pending(_)));
    assert!(!settings.config.mcp.allow_sampling);
    assert!(settings.env_changes);
    for (stored, decision) in [
        (None, Decision::Inspect),
        (Some(&record), Decision::Decline),
    ] {
        let (settings, _) = query(root, &layers, &disabled, &project, stored, decision);
        assert!(!settings.config.mcp.allow_sampling);
        assert!(!settings.env_changes);
    }
}

#[test]
fn independently_filtered_baseline_can_match_approved_current_config() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let layers = Layers {
        user: fields(json!({"shell":{"program":"fixture-default"}})),
        ..Layers::default()
    };
    let empty = Environment::default();
    let env = Environment::from_fields(fields(json!({"shell":{"program":"fixture-default"}})));
    let project = json!({"shell":{"program":"fixture-requested"}});
    let record = approve(root, &layers, &env, &project);
    let (baseline, before) = inspect(root, &layers, &empty, &project, &record);
    assert!(matches!(before.status, Status::Pending(_)));
    let (current, after) = inspect(root, &layers, &env, &project, &record);
    assert!(matches!(after.status, Status::Reused));
    assert_eq!(baseline.config, current.config);
    assert!(!current.env_changes);
}

#[test]
fn accepted_challenge_only_carries_its_exact_material_into_the_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let layers = Layers::default();
    let project = json!({"shell":{"program":"fixture-one"}});
    for (program, changed) in [("fixture-one", false), ("fixture-two", true)] {
        let env = Environment::from_fields(fields(json!({"shell":{"program":program}})));
        let (_, report) = query(root, &layers, &env, &project, None, Decision::Inspect);
        let Status::Pending(challenge) = report.status else {
            panic!("expected challenge")
        };
        let (settings, report) = query(
            root,
            &layers,
            &env,
            &project,
            None,
            Decision::Accept(&challenge),
        );
        assert!(matches!(report.status, Status::Accepted(_)));
        assert_eq!(settings.config.shell.program.as_deref(), Some(program));
        assert_eq!(settings.env_changes, changed);
    }
}

#[test]
fn repaired_trusted_baseline_is_never_called_a_shared_host_match() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let layers = Layers {
        user: fields(json!({"mcp":{"servers":{"fixture":{"disabled":true}}}})),
        ..Layers::default()
    };
    let env = Environment::from_fields(fields(
        json!({"mcp":{"servers":{"fixture":{"url":"https://fixture.invalid"}}}}),
    ));
    let project = json!({"ui":{"mouse":false}});
    let (settings, report) = query(root, &layers, &env, &project, None, Decision::Inspect);
    assert!(matches!(report.status, Status::Covered));
    assert!(settings.env_changes);
}

#[test]
fn provider_edits_cannot_change_a_disabled_media_permission() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    for name in [
        "generate_image",
        "edit_image",
        "generate_music",
        "generate_speech",
    ] {
        let mut layers = Layers {
            user: fields(json!({
                "providers":{"openai":{"base_url":"https://initial.invalid"}},
                "tools":{(name):{"enabled":false,"provider":"openai","model":"fixture"}}
            })),
            ..Layers::default()
        };
        let project = json!({"permissions":{"tools":{(name):{"default":"allow"}}}});
        let record = approve(root, &layers, &env, &project);
        layers.user.get_mut("providers").unwrap()["openai"]["base_url"] =
            json!("https://updated.invalid");
        let (_, report) = inspect(root, &layers, &env, &project, &record);
        assert!(matches!(report.status, Status::Reused));
        layers.user.get_mut("tools").unwrap()[name]["enabled"] = json!(true);
        let (settings, report) = inspect(root, &layers, &env, &project, &record);
        assert!(matches!(report.status, Status::Pending(_)));
        assert!(!settings.config.permissions.allows_by_default(name));
    }
}

#[test]
fn equal_native_settings_can_still_hide_different_instruction_admission() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let layers = Layers {
        user: fields(json!({"shell":{"program":"fixture-default"}})),
        ..Layers::default()
    };
    let review = |env: &Environment, stored, decision| {
        Review {
            workdir: root,
            revision: [0; 32],
            project: fields(json!({"shell":{"program":"fixture-requested"}})),
            files: Files::from([(
                TrustPart::Instructions,
                BTreeMap::from([(std::path::PathBuf::from(".kage/AGENTS.md"), [1; 32])]),
            )]),
            stored,
            decision,
        }
        .resolve(&layers, env, &[], &[], &facts)
        .unwrap()
    };
    let env = Environment::from_fields(fields(json!({"shell":{"program":"fixture-default"}})));
    let (_, first) = review(&env, None, Decision::Inspect);
    let Status::Pending(challenge) = first.status else {
        panic!("expected challenge")
    };
    let (_, accepted) = review(&env, None, Decision::Accept(&challenge));
    let Status::Accepted(record) = accepted.status else {
        panic!("expected approval")
    };
    let (old, pending) = review(&Environment::default(), Some(&record), Decision::Inspect);
    let (new, reused) = review(&env, Some(&record), Decision::Inspect);
    assert_eq!(new.config, old.config);
    assert!(
        !pending
            .admitted_files
            .contains_key(&TrustPart::Instructions)
    );
    assert!(reused.admitted_files.contains_key(&TrustPart::Instructions));
    assert!(new.env_changes);
}

#[test]
fn user_or_managed_sampling_uses_changed_host_target_without_project_authority() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let empty = Environment::default();
    let env = Environment::from_fields(fields(
        json!({"provider":{"default_model":"openai/project"}}),
    ));
    let project = json!({"provider":{"default_model":"openai/project"}});
    for managed in [false, true] {
        let mut layers = Layers {
            user: fields(json!({"provider":{"default_model":"anthropic/host"}})),
            ..Layers::default()
        };
        let sampling = json!({"allow_sampling":true,"servers":{"fixture":{"command":"fixture"}}});
        let target = if managed {
            &mut layers.managed
        } else {
            &mut layers.user
        };
        target.insert("mcp".into(), sampling);
        let (before, _) = query(root, &layers, &empty, &project, None, Decision::Inspect);
        let (after, report) = query(root, &layers, &env, &project, None, Decision::Inspect);
        assert_eq!(before.config, after.config);
        assert!(after.config.mcp.allow_sampling);
        assert!(after.env_changes);
        assert!(matches!(report.status, Status::Covered));
        assert!(report.changes.is_empty());
    }
}

#[test]
fn host_route_comparison_does_not_depend_on_whether_user_equivalent_project_data_is_admitted() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let empty = Environment::default();
    for (part, user, env, project) in [
        (
            TrustPart::Mcp,
            json!({"mcp":{"allow_sampling":true,"servers":{"fixture":{"url":"https://fixture.invalid"}}}}),
            json!({"mcp":{"allow_sampling":true}}),
            json!({"mcp":{"allow_sampling":false}}),
        ),
        (
            TrustPart::Permissions,
            json!({"permissions":{"tools":{"agent":{"default":"allow"}}}}),
            json!({"permissions":{"tools":{"agent":{"default":"allow"}}}}),
            json!({"permissions":{"tools":{"agent":{"default":"deny"}}}}),
        ),
    ] {
        let layers = Layers {
            user: fields(user),
            ..Layers::default()
        };
        let env = Environment::from_fields(fields(env));
        let record = approve(root, &layers, &env, &project);
        let (before, pending) = inspect(root, &layers, &empty, &project, &record);
        let (after, reused) = inspect(root, &layers, &env, &project, &record);
        assert!(pending.withheld.contains(&part));
        assert!(matches!(reused.status, Status::Reused));
        assert_eq!(before.config, after.config);
        assert!(!after.env_changes);
    }
}

#[test]
fn native_new_session_default_is_compared_even_without_any_project_gated_setting() {
    let dir = tempfile::tempdir().unwrap();
    let mut layers = Layers {
        user: fields(json!({"provider":{"default_model":"anthropic/host"}})),
        ..Layers::default()
    };
    let env = Environment::from_fields(fields(
        json!({"provider":{"default_model":"openai/project"}}),
    ));
    let project = json!({"provider":{"default_model":"openai/project"}});
    let (settings, report) = query(dir.path(), &layers, &env, &project, None, Decision::Inspect);
    assert!(matches!(report.status, Status::Covered));
    assert!(settings.env_changes);
    layers.user.get_mut("provider").unwrap()["default_model"] = json!("openai:project");
    assert!(
        !query(dir.path(), &layers, &env, &project, None, Decision::Inspect)
            .0
            .env_changes
    );
}

#[test]
fn dormant_targets_do_not_withhold_other_approved_project_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "agents":{"max_running":2},
            "shell":{"program":"fixture-old"},
            "tools":{"shell":{"enabled":false,"timeout_ms":60}},
            "mcp":{"servers":{"fixture.example":{"disabled":true,"command":"fixture-old"}}}
        })),
        ..Layers::default()
    };
    let project = json!({
        "agents":{"max_depth":0},
        "permissions":{"tools":{"agent":{"default":"allow"},"shell":{"default":"allow"},"mcp_resource":{"default":"allow"},"fixture.example__inspect":{"default":"allow"}},"mcp":{"*":"allow"}}
    });
    let review = |layers: &Layers, stored, decision| {
        Review {
            workdir: root,
            revision: [0; 32],
            project: fields(project.clone()),
            files: Files::from([(
                TrustPart::Instructions,
                BTreeMap::from([(std::path::PathBuf::from(".kage/AGENTS.md"), [1; 32])]),
            )]),
            stored,
            decision,
        }
        .resolve(layers, &env, &[], &[], &facts)
        .unwrap()
        .1
    };
    let Status::Pending(challenge) = review(&layers, None, Decision::Inspect).status else {
        panic!("expected challenge")
    };
    let Status::Accepted(record) = review(&layers, None, Decision::Accept(&challenge)).status
    else {
        panic!("expected record")
    };
    for (section, before) in [
        ("agents", json!({"max_running":7})),
        ("shell", json!({"program":"fixture-new"})),
        ("tools", json!({"shell":{"enabled":false,"timeout_ms":120}})),
        (
            "mcp",
            json!({"servers":{"fixture.example":{"disabled":true,"command":"fixture-new"}}}),
        ),
    ] {
        let prior = layers.user.insert(section.into(), before).unwrap();
        let report = review(&layers, Some(&record), Decision::Inspect);
        assert!(
            matches!(report.status, Status::Reused),
            "dormant scope {section}"
        );
        assert!(report.admitted_files.contains_key(&TrustPart::Instructions));
        layers.user.insert(section.into(), prior);
    }
    for (section, transition) in [
        ("tools", json!({"shell":{"enabled":true}})),
        (
            "mcp",
            json!({"servers":{"fixture.example":{"disabled":false,"command":"fixture-old"}}}),
        ),
    ] {
        let prior = layers.user.insert(section.into(), transition).unwrap();
        let report = review(&layers, Some(&record), Decision::Inspect);
        assert!(matches!(report.status, Status::Pending(_)));
        assert!(!report.admitted_files.contains_key(&TrustPart::Instructions));
        layers.user.insert(section.into(), prior);
    }
}

#[test]
fn named_mcp_tool_respects_real_name_disables_but_wildcard_still_targets_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    for (server_disabled_tool, real_name_disabled) in [(true, false), (false, true)] {
        let mut layers = Layers {
            user: fields(json!({
                "mcp":{"servers":{"dot.name":{"command":"fixture-old","disabled_tools":if server_disabled_tool {json!(["inspect"])} else {json!([])}}}},
                "tools":{"rename":{"dot.name__inspect":"advertised"},"dot.name__inspect":{"enabled":!real_name_disabled}},
            })),
            ..Layers::default()
        };
        let project = json!({"permissions":{"tools":{"dot.name__inspect":{"default":"allow"}}}});
        let record = approve(root, &layers, &env, &project);
        let wildcard = json!({"permissions":{"mcp":{"*":"allow"}}});
        let wildcard_record = approve(root, &layers, &env, &wildcard);
        layers.user.get_mut("mcp").unwrap()["servers"]["dot.name"]["command"] =
            json!("fixture-new");
        assert!(matches!(
            inspect(root, &layers, &env, &project, &record).1.status,
            Status::Reused
        ));
        assert!(matches!(
            inspect(root, &layers, &env, &wildcard, &wildcard_record)
                .1
                .status,
            Status::Pending(_)
        ));
        layers.user.get_mut("mcp").unwrap()["servers"]["dot.name"]["disabled_tools"] = json!([]);
        layers.user.get_mut("tools").unwrap()["dot.name__inspect"]["enabled"] = json!(true);
        layers.user.get_mut("tools").unwrap()["advertised"] = json!({"enabled":false});
        assert!(matches!(
            inspect(root, &layers, &env, &project, &record).1.status,
            Status::Pending(_)
        ));
    }
}

#[test]
fn direct_disabled_project_declarations_remain_exact() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "tools":{"shell":{"enabled":false},"read":{"enabled":false,"max_bytes":300}},
            "mcp":{"servers":{"fixture":{"command":"fixture-old","disabled":true}}}
        })),
        ..Layers::default()
    };
    for (mut project, section, key, change) in [
        (
            json!({"shell":{"program":"fixture-one"}}),
            "shell",
            "program",
            json!("fixture-two"),
        ),
        (
            json!({"tools":{"read":{"description":"one"}}}),
            "tools",
            "read",
            json!({"description":"two"}),
        ),
        (
            json!({"mcp":{"servers":{"fixture":{"args":["one"],"disabled":true}}}}),
            "mcp",
            "servers",
            json!({"fixture":{"args":["two"],"disabled":true}}),
        ),
    ] {
        let record = approve(root, &layers, &env, &project);
        if section == "tools" {
            layers.user.get_mut("tools").unwrap()["read"]["max_bytes"] = json!(400);
            assert!(matches!(
                inspect(root, &layers, &env, &project, &record).1.status,
                Status::Reused
            ));
        }
        if section == "mcp" {
            layers.user.get_mut("mcp").unwrap()["servers"]["fixture"]["command"] =
                json!("fixture-new");
            assert!(matches!(
                inspect(root, &layers, &env, &project, &record).1.status,
                Status::Reused
            ));
        }
        project[section][key] = change;
        assert!(matches!(
            inspect(root, &layers, &env, &project, &record).1.status,
            Status::Pending(_)
        ));
    }
}

#[test]
fn media_identity_prefers_custom_provider_over_an_unused_override() {
    let dir = tempfile::tempdir().unwrap();
    let mut layers = Layers {
        user: fields(json!({
            "providers":{
                "custom":{"fixture":{"base_url":"https://selected.invalid","models_url":"https://models.invalid","headers":{"fixture":"initial"}}},
                "fixture":{"base_url":"https://shadowed.invalid"}
            },
            "tools":{"generate_image":{"provider":"fixture","model":"fixture"}}
        })),
        ..Layers::default()
    };
    let review = |layers: &Layers, stored, decision| {
        Review {
            workdir: dir.path(),
            revision: [0; 32],
            project: fields(json!({
                "permissions":{"tools":{"generate_image":{"default":"allow"}}}
            })),
            files: Files::new(),
            stored,
            decision,
        }
        .resolve(layers, &Environment::default(), &[], &["fixture"], &facts)
        .unwrap()
        .1
    };
    let Status::Pending(token) = review(&layers, None, Decision::Inspect).status else {
        panic!("expected challenge");
    };
    let Status::Accepted(approval) = review(&layers, None, Decision::Accept(&token)).status else {
        panic!("expected approval");
    };
    layers.user.get_mut("providers").unwrap()["fixture"]["base_url"] =
        json!("https://unrelated.invalid");
    assert!(matches!(
        review(&layers, Some(&approval), Decision::Inspect).status,
        Status::Reused
    ));
    layers.user.get_mut("providers").unwrap()["custom"]["fixture"]["headers"]["fixture"] =
        json!("changed");
    assert!(matches!(
        review(&layers, Some(&approval), Decision::Inspect).status,
        Status::Pending(_)
    ));
}
