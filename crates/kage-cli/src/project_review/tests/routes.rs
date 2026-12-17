use super::*;

#[test]
fn disabled_http_project_target_binds_login_url_and_oauth_but_not_launch_details() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(
            json!({"mcp":{"servers":{"named":{"url":"https://fixture.invalid","oauth":{"client_id":"fixture-one","scope":"read"},"headers":{"ignored":"one"}}}}}),
        ),
        ..Layers::default()
    };
    let project = json!({"mcp":{"servers":{"named":{"disabled":true}}}});
    let record = approve(dir.path(), &layers, &env, &project);
    layers.user.get_mut("mcp").unwrap()["servers"]["named"]["headers"]["ignored"] = json!("two");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Reused
    ));
    for (key, value) in [
        ("url", json!("https://other.invalid")),
        ("oauth", json!({"client_id":"fixture-two","scope":"other"})),
    ] {
        let original = std::mem::replace(
            &mut layers.user.get_mut("mcp").unwrap()["servers"]["named"][key],
            value,
        );
        assert!(matches!(
            inspect(dir.path(), &layers, &env, &project, &record)
                .1
                .status,
            Status::Pending(_)
        ));
        layers.user.get_mut("mcp").unwrap()["servers"]["named"][key] = original;
    }
}

#[test]
fn scoped_mcp_authority_ignores_unrelated_servers_and_disabled_sampling_routes() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "provider":{"default_model":"anthropic/host"},
            "mcp":{"allow_sampling":true,"servers":{
                "named":{"command":"named-fixture"},"other":{"command":"unrelated-before"}
            }}
        })),
        ..Layers::default()
    };
    let mut project = json!({"mcp":{"servers":{"named":{"disabled":true}}}});
    let check = |layers: &Layers, project: &Value, stored, decision| {
        Review {
            workdir: dir.path(),
            revision: [0; 32],
            project: fields(project.clone()),
            files: Files::from([(
                TrustPart::Instructions,
                BTreeMap::from([(".kage/AGENTS.md".into(), [1; 32])]),
            )]),
            stored,
            decision,
        }
        .resolve(layers, &env, &[], &[], &facts)
        .unwrap()
        .1
    };
    let Status::Pending(token) = check(&layers, &project, None, Decision::Inspect).status else {
        panic!("expected prompt")
    };
    let Status::Accepted(record) = check(&layers, &project, None, Decision::Accept(&token)).status
    else {
        panic!("expected approval")
    };
    layers.user.get_mut("mcp").unwrap()["servers"]["other"]["command"] = json!("unrelated-after");
    layers.user.get_mut("provider").unwrap()["default_model"] = json!("openai/host");
    let report = check(&layers, &project, Some(&record), Decision::Inspect);
    assert!(matches!(report.status, Status::Reused));
    assert!(report.admitted_files.contains_key(&TrustPart::Instructions));

    project["mcp"]["servers"]["named"]["disabled"] = json!(false);
    let record = approve(dir.path(), &layers, &env, &project);
    layers.user.get_mut("mcp").unwrap()["servers"]["other"]["command"] = json!("unrelated-third");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Reused
    ));
    layers.user.get_mut("provider").unwrap()["default_model"] = json!("openai/changed");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Pending(_)
    ));

    let policy = json!({"mcp":{"allow_sampling":false}});
    let record = approve(dir.path(), &layers, &env, &policy);
    layers.user.get_mut("mcp").unwrap()["servers"]["other"]["command"] =
        json!("affected-by-policy");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &policy, &record)
            .1
            .status,
        Status::Pending(_)
    ));
}

#[test]
fn rename_chain_uses_last_reverse_edge_and_binds_reachable_shell() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(
            json!({"tools":{"rename":{"read":"term","shell":"term"}},"shell":{"program":"fixture-one"}}),
        ),
        ..Layers::default()
    };
    let project = json!({"tools":{"rename":{"term":"runner"}}});
    let record = approve(dir.path(), &layers, &env, &project);
    layers.user.get_mut("tools").unwrap()["read"] = json!({"max_bytes":4});
    let record = reapprove(dir.path(), &layers, &env, &project, &record);
    layers.user.get_mut("shell").unwrap()["program"] = json!("fixture-two");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Pending(_)
    ));
    layers.user.get_mut("shell").unwrap()["program"] = json!("fixture-one");
    layers.user.get_mut("tools").unwrap()["rename"]["write"] = json!("term");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Pending(_)
    ));
}

#[test]
fn rename_route_remains_bounded_and_does_not_bind_unrelated_tools_for_cycles() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(
            json!({"tools":{"rename":{"shell":"link0","link0":"link1","link1":"link2","link2":"link3","link3":"link4","link4":"link5","link5":"link6","link6":"link7","loop":"return"}},"shell":{"program":"fixture-one"}}),
        ),
        ..Layers::default()
    };
    for (name, target, changed) in [
        ("link7", "outer", true),
        ("link6", "outer", true),
        ("return", "loop", false),
    ] {
        let project = json!({"tools":{"rename":{(name):target}}});
        let record = approve(dir.path(), &layers, &env, &project);
        let (admitted, report) = inspect(dir.path(), &layers, &env, &project, &record);
        assert!(matches!(report.status, Status::Reused));
        let registry =
            kage_tools::configured_registry(&admitted.config.tools, &admitted.config.shell);
        assert!(registry.get(target).is_none());
        assert_eq!(registry.get("link5").unwrap().name(), "shell");
        layers.user.get_mut("shell").unwrap()["program"] = json!("fixture-two");
        assert_eq!(
            matches!(
                inspect(dir.path(), &layers, &env, &project, &record)
                    .1
                    .status,
                Status::Pending(_)
            ),
            changed
        );
        layers.user.get_mut("shell").unwrap()["program"] = json!("fixture-one");
    }
}

#[test]
fn static_dormancy_masks_inherited_descriptions_and_agent_only_does_not_bind_swarm_limits() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(
            json!({"mcp":{"servers":{"demo":{"command":"fixture","disabled_tools":["read"]}}}}),
        ),
        ..Layers::default()
    };
    let project = json!({"agents":{"max_depth":0},"permissions":{"tools":{"agent":{"default":"allow"},"demo__read":{"default":"allow"}}}});
    let record = approve(dir.path(), &layers, &env, &project);
    layers.user.insert(
        "tools".into(),
        json!({"agent":{"description":"unused"},"demo__read":{"description":"also unused"}}),
    );
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Reused
    ));
    for (name, stale) in [("agent", false), ("swarm", true)] {
        let project = json!({"permissions":{"tools":{(name):{"default":"allow"}}}});
        layers.user.remove("agents");
        let record = approve(dir.path(), &layers, &env, &project);
        layers.user.insert(
            "agents".into(),
            json!({"swarm_max_items":12,"swarm_timeout_ms":1000}),
        );
        assert_eq!(
            matches!(
                inspect(dir.path(), &layers, &env, &project, &record)
                    .1
                    .status,
                Status::Pending(_)
            ),
            stale
        );
    }
}

#[test]
fn media_authority_binds_only_the_selected_endpoint_branch() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    for name in [
        "generate_image",
        "edit_image",
        "generate_music",
        "generate_speech",
    ] {
        for direct in [false, true] {
            let mut layers = Layers {
                user: fields(json!({
                    "providers":{"openai":{"base_url":"https://provider.invalid"}},
                    "tools":{(name):{"model":"fixture","provider":"openai","headers":{"header":"one"},"api_key_env":"DIRECT_ONE"}}
                })),
                ..Layers::default()
            };
            if direct {
                layers.user.get_mut("tools").unwrap()[name]["base_url"] =
                    json!("https://direct.invalid");
            }
            let project = json!({"permissions":{"tools":{(name):{"default":"allow"}}}});
            let record = approve(dir.path(), &layers, &env, &project);
            let entry = &mut layers.user.get_mut("tools").unwrap()[name];
            if direct {
                entry["provider"] = json!("unused");
            } else {
                entry["base_url"] = json!("  ");
                entry["api_key_env"] = json!("DIRECT_TWO");
                entry["headers"]["header"] = json!("two");
            }
            assert!(matches!(
                inspect(dir.path(), &layers, &env, &project, &record)
                    .1
                    .status,
                Status::Reused
            ));
            if direct {
                layers.user.get_mut("tools").unwrap()[name]["base_url"] =
                    json!("https://changed.invalid");
            } else {
                layers.user.get_mut("providers").unwrap()["openai"]["base_url"] =
                    json!("https://changed.invalid");
            }
            assert!(matches!(
                inspect(dir.path(), &layers, &env, &project, &record)
                    .1
                    .status,
                Status::Pending(_)
            ));
        }
    }
}

#[test]
fn compatible_override_is_relevant_only_when_credential_availability_can_differ() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    for (custom, built, stale) in [
        ("", "OTHER_KEY", false),
        ("FIXTURE_KEY", "FIXTURE_KEY", false),
        ("FIXTURE_KEY", "", false),
        ("FIXTURE_KEY", "OTHER_KEY", true),
    ] {
        let mut layers = Layers {
            user: fields(json!({"providers":{
                "custom":{"deepseek":{"base_url":"https://custom.invalid","api_key_env":custom,"models_url":"https://models.invalid"}},
                "deepseek":{"base_url":"https://possible-fallback.invalid","api_key_env":built}
            }})),
            ..Layers::default()
        };
        let project = json!({"agents":{"model":"deepseek/model"},"permissions":{"tools":{"agent":{"default":"allow"}}}});
        let record = approve(dir.path(), &layers, &env, &project);
        layers.user.get_mut("providers").unwrap()["deepseek"]["base_url"] =
            json!("https://changed.invalid");
        assert_eq!(
            matches!(
                inspect(dir.path(), &layers, &env, &project, &record)
                    .1
                    .status,
                Status::Pending(_)
            ),
            stale
        );
    }
}

#[test]
fn project_rename_refuses_native_lookup_collisions_and_indirect_media_routes() {
    let dir = tempfile::tempdir().unwrap();
    for (inherited, project) in [
        (json!({"agent":"shell"}), json!({"shell":"runner"})),
        (
            json!({"generate_image":"helper"}),
            json!({"helper":"runner"}),
        ),
    ] {
        let layers = Layers {
            user: fields(json!({"tools":{"rename":inherited},"trust":{"paths":[dir.path()]}})),
            ..Layers::default()
        };
        let rejected = Review {
            workdir: dir.path(),
            revision: [0; 32],
            project: fields(json!({"tools":{"rename":project}})),
            files: Files::new(),
            stored: None,
            decision: Decision::Inspect,
        }
        .resolve(&layers, &Environment::default(), &[], &[], &facts);
        assert!(matches!(rejected, Err(Error::ProjectRename)));
    }
}

fn alias_review(layers: &Layers, project: Value) -> Result<(Resolved, Report), Error> {
    let dir = tempfile::tempdir().unwrap();
    alias_review_at(dir.path(), layers, project)
}

fn alias_review_at(
    root: &Path,
    layers: &Layers,
    project: Value,
) -> Result<(Resolved, Report), Error> {
    Review {
        workdir: root,
        revision: [0; 32],
        project: fields(project),
        files: Files::new(),
        stored: None,
        decision: Decision::Inspect,
    }
    .resolve(layers, &Environment::default(), &[], &[], &facts)
}

#[test]
fn inherited_aliases_are_checked_when_project_touches_a_registration_or_gate_name() {
    for name in ["agent", "swarm"] {
        let mut layers = Layers {
            user: fields(json!({
                "tools":{"shell":{"enabled":false},"rename":{(name):"shell","shell":"runner"}},
            })),
            ..Layers::default()
        };
        assert!(
            alias_review(
                &layers,
                json!({"permissions":{"tools":{(name):{"default":"ask"}}}})
            )
            .is_ok()
        );
        assert!(matches!(
            alias_review(&layers, json!({"tools":{"shell":{"enabled":true}}})),
            Err(Error::ProjectRename)
        ));
        layers.user.get_mut("tools").unwrap()["shell"]["enabled"] = json!(true);
        assert!(matches!(
            alias_review(
                &layers,
                json!({"permissions":{"tools":{(name):{"default":"deny"}}}})
            ),
            Err(Error::ProjectRename)
        ));
        assert!(
            alias_review(
                &layers,
                json!({"permissions":{"tools":{"read":{"default":"ask"}}}})
            )
            .is_ok()
        );
    }
}

#[test]
fn root_delegation_registration_participates_in_alias_collision_checks() {
    for name in ["agent", "swarm"] {
        let layers = Layers {
            ..Layers::default()
        };
        assert!(matches!(
            alias_review(&layers, json!({"tools":{"rename":{"read":name}}})),
            Err(Error::ProjectRename)
        ));
        assert!(
            alias_review(
                &layers,
                json!({"agents":{"max_depth":0}, "tools":{"rename":{"read":name}}})
            )
            .is_ok()
        );
    }
}

#[test]
fn affected_incoming_aliases_and_permission_alias_drift_bind_their_paths() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({"tools":{"rename":{"shell":"term","runner":"entry"}}})),
        ..Layers::default()
    };
    let rename = json!({"tools":{"rename":{"term":"runner"}}});
    let record = approve(dir.path(), &layers, &env, &rename);
    layers.user.get_mut("tools").unwrap()["rename"]["read"] = json!("independent");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &rename, &record)
            .1
            .status,
        Status::Reused
    ));
    layers.user.get_mut("tools").unwrap()["rename"]["runner"] = json!("replacement");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &rename, &record)
            .1
            .status,
        Status::Pending(_)
    ));

    let permission = json!({"permissions":{"tools":{"term":{"default":"ask"}}}});
    let record = approve(dir.path(), &layers, &env, &permission);
    layers.user.get_mut("tools").unwrap()["rename"]["write"] = json!("term");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &permission, &record)
            .1
            .status,
        Status::Pending(_)
    ));
}

#[test]
fn withholding_a_tool_part_cannot_expose_an_ambiguous_standing_permission_route() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();
    let mut layers = Layers {
        user: fields(json!({
            "tools":{"rename":{"agent":"shell","shell":"runner"}},
            "trust":{"parts":{(root):["permissions"]}},
        })),
        ..Layers::default()
    };
    let project = json!({
        "tools":{"shell":{"enabled":false}},
        "permissions":{"tools":{"agent":{"default":"ask"}}},
    });
    assert!(matches!(
        alias_review_at(dir.path(), &layers, project.clone()),
        Err(Error::ProjectRename)
    ));
    layers.user.get_mut("trust").unwrap()["paths"] = json!([root]);
    assert!(matches!(
        alias_review_at(dir.path(), &layers, project)
            .unwrap()
            .1
            .status,
        Status::Covered
    ));
}

#[test]
fn unrelated_user_permission_rules_do_not_withhold_approved_text() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({"permissions":{
            "tools":{"shell":{"default":"deny","deny":["*blocked*"]},"read":{"default":"ask"}},
            "mcp":{"other":"deny"},"extra_dirs":[dir.path().join("outside-one")]
        }})),
        ..Layers::default()
    };
    let project = json!({"permissions":{"tools":{"shell":{"default":"ask"}}}});
    let review = |layers: &Layers, stored, decision| {
        Review {
            workdir: dir.path(),
            revision: [0; 32],
            project: fields(project.clone()),
            files: Files::from([(
                TrustPart::Instructions,
                BTreeMap::from([(".kage/AGENTS.md".into(), [1; 32])]),
            )]),
            stored,
            decision,
        }
        .resolve(layers, &env, &[], &[], &facts)
        .unwrap()
        .1
    };
    let Status::Pending(token) = review(&layers, None, Decision::Inspect).status else {
        panic!("expected prompt")
    };
    let Status::Accepted(record) = review(&layers, None, Decision::Accept(&token)).status else {
        panic!("expected approval")
    };
    let rules = layers.user.get_mut("permissions").unwrap();
    rules["tools"]["read"]["default"] = json!("deny");
    rules["mcp"]["other"] = json!("allow");
    rules["extra_dirs"] = json!([dir.path().join("outside-two")]);
    let report = review(&layers, Some(&record), Decision::Inspect);
    assert!(matches!(report.status, Status::Reused));
    assert!(report.admitted_files.contains_key(&TrustPart::Instructions));
    layers.user.get_mut("permissions").unwrap()["tools"]["shell"]["deny"] = json!(["*related*"]);
    let report = review(&layers, Some(&record), Decision::Inspect);
    assert!(matches!(report.status, Status::Pending(_)));
    assert!(report.admitted_files.is_empty());
}

#[test]
fn permission_outside_roots_only_bind_when_project_writer_can_reach_the_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    for (rule, pending) in [
        (json!({"allow":["*file*"],"default":"ask"}), true),
        (json!({"allow":["*file*"],"default":"deny"}), true),
        (json!({"default":"allow","deny":["*file*"]}), false),
        (json!({"default":"deny"}), false),
    ] {
        let mut layers = Layers {
            user: fields(json!({"permissions":{"extra_dirs":[dir.path().join("outside-one")]}})),
            ..Layers::default()
        };
        let project = json!({"permissions":{"tools":{"write":rule}}});
        let record = approve(dir.path(), &layers, &env, &project);
        layers.user.get_mut("permissions").unwrap()["extra_dirs"] =
            json!([dir.path().join("outside-two")]);
        assert_eq!(
            matches!(
                inspect(dir.path(), &layers, &env, &project, &record)
                    .1
                    .status,
                Status::Pending(_)
            ),
            pending
        );
    }
}

#[test]
fn mcp_permission_inheritance_follows_selected_roles_and_specific_precedence() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "mcp":{"servers":{"here":{"command":"here-placeholder"},"other":{"command":"other-placeholder"}}},
            "permissions":{
                "mcp":{"*":"deny","here":"ask","other":"deny"},
                "tools":{"mcp_resource":{"default":"ask"},"here__inspect":{"default":"ask"}}
            }
        })),
        ..Layers::default()
    };
    let exact_tool = json!({"permissions":{"tools":{"here__inspect":{"deny":["*restricted*"]}}}});
    let wildcard = json!({"permissions":{"mcp":{"*":"allow"}}});
    let resource = json!({"permissions":{"tools":{"mcp_resource":{"deny":["*restricted*"]}}}});
    let server = json!({"permissions":{"mcp":{"here":"allow"}}});
    let records: Vec<_> = [&exact_tool, &wildcard, &resource, &server]
        .into_iter()
        .map(|project| approve(dir.path(), &layers, &env, project))
        .collect();
    layers.user.get_mut("permissions").unwrap()["mcp"]["other"] = json!("ask");
    layers.user.get_mut("mcp").unwrap()["servers"]["other"]["command"] = json!("other-replacement");
    for (project, record, pending) in [
        (&exact_tool, &records[0], false),
        (&wildcard, &records[1], false),
        (&resource, &records[2], true),
        (&server, &records[3], false),
    ] {
        assert_eq!(
            matches!(
                inspect(dir.path(), &layers, &env, project, record).1.status,
                Status::Pending(_)
            ),
            pending,
            "{project}"
        );
    }
    layers.user.get_mut("permissions").unwrap()["tools"]["mcp_resource"]["default"] = json!("deny");
    for (project, record, pending) in [
        (&exact_tool, &records[0], true),
        (&wildcard, &records[1], true),
        (&server, &records[3], true),
    ] {
        assert_eq!(
            matches!(
                inspect(dir.path(), &layers, &env, project, record).1.status,
                Status::Pending(_)
            ),
            pending,
            "{project}"
        );
    }
}

#[test]
fn web_search_ignores_inherited_arguments_not_read_by_the_selected_engine() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    for (engine, active) in [
        ("duckduckgo", None),
        ("brave", Some("api_key_env")),
        ("searxng", Some("url")),
    ] {
        let mut layers = Layers {
            user: fields(json!({
                "tools":{"web_search":{"engine":engine,"url":"https://old.invalid","api_key_env":"FIXTURE_ONLY"}}
            })),
            ..Layers::default()
        };
        let project = json!({"tools":{"web_search":{"timeout_ms":1234}}});
        let record = approve(dir.path(), &layers, &env, &project);
        for (key, value) in [
            ("url", "https://changed.invalid"),
            ("api_key_env", "DIFFERENT_FIXTURE_ONLY"),
        ] {
            let prior = std::mem::replace(
                &mut layers.user.get_mut("tools").unwrap()["web_search"][key],
                json!(value),
            );
            assert_eq!(
                matches!(
                    inspect(dir.path(), &layers, &env, &project, &record)
                        .1
                        .status,
                    Status::Pending(_)
                ),
                active == Some(key),
                "{engine}: {key}"
            );
            layers.user.get_mut("tools").unwrap()["web_search"][key] = prior;
        }
        let sparse =
            json!({"tools":{"web_search":{"timeout_ms":1234,"url":"https://authored.invalid"}}});
        assert!(matches!(
            inspect(dir.path(), &layers, &env, &sparse, &record)
                .1
                .status,
            Status::Pending(_)
        ));
    }
}

#[test]
fn root_mailbox_registration_does_not_depend_on_delegation_depth() {
    let layers = Layers::default();
    assert!(matches!(
        alias_review(
            &layers,
            json!({"agents":{"max_depth":0},"tools":{"rename":{"read":"send_message"}}})
        ),
        Err(Error::ProjectRename)
    ));
    assert!(
        alias_review(
            &layers,
            json!({
                "agents":{"max_depth":0},
                "tools":{"rename":{"read":"send_message"},"send_message":{"enabled":false}},
            })
        )
        .is_ok()
    );
}

#[test]
fn a_project_toggle_cannot_redirect_an_inherited_shadow_to_media() {
    let layers = Layers {
        user: fields(json!({"tools":{"rename":{"generate_image":"shell"}}})),
        ..Layers::default()
    };
    assert!(matches!(
        alias_review(&layers, json!({"tools":{"shell":{"enabled":false}}})),
        Err(Error::ProjectRename)
    ));
    assert!(
        alias_review(
            &layers,
            json!({"permissions":{"tools":{"read":{"default":"ask"}}}})
        )
        .is_ok()
    );
    let mut layers = layers;
    layers.user.get_mut("tools").unwrap()["rename"] = json!({"generate_image":"art"});
    assert!(
        alias_review(
            &layers,
            json!({"permissions":{"tools":{"art":{"default":"ask"}}}})
        )
        .is_ok()
    );
}

#[test]
fn overwritten_and_disconnected_inherited_alias_does_not_invalidate_project_rename() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({"tools":{"rename":{"shell":"unrelated-old"}}})),
        ..Layers::default()
    };
    let project = json!({"tools":{"rename":{"shell":"runner"}}});
    let record = approve(dir.path(), &layers, &env, &project);
    layers.user.get_mut("tools").unwrap()["rename"]["shell"] = json!("unrelated-after");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Reused
    ));
}

#[test]
fn web_search_unused_inherited_only_value_does_not_change_default_material() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers::default();
    let project = json!({"permissions":{"tools":{"web_search":{"default":"ask"}}}});
    let record = approve(dir.path(), &layers, &env, &project);
    layers.user.insert(
        "tools".into(),
        json!({"web_search":{"url":"https://unused.invalid","api_key_env":"UNUSED_FIXTURE"}}),
    );
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Reused
    ));
}

#[test]
fn counterfactual_filtered_alias_conflict_is_reported_conservatively() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();
    let base = json!({
        "tools":{"rename":{"read":"shell"},"shell":{"enabled":true}},
        "trust":{"parts":{(root):["permissions"]}},
    });
    let mut layers = Layers {
        user: fields(base),
        ..Layers::default()
    };
    let project = json!({"permissions":{"tools":{"read":{"default":"ask"}}}});
    let env = Environment::from_fields(fields(json!({"tools":{"shell":{"enabled":false}}})));
    let check =
        |layers: &Layers| query(dir.path(), layers, &env, &project, None, Decision::Inspect);
    let (current, report) = check(&layers);
    assert!(matches!(report.status, Status::Covered));
    assert!(current.env_changes);
    layers.user.get_mut("tools").unwrap()["shell"]["enabled"] = json!(false);
    let (current, report) = check(&layers);
    assert!(matches!(report.status, Status::Covered));
    assert!(!current.env_changes);

    let full = json!({
        "tools":{"shell":{"enabled":false}},
        "permissions":{"tools":{"read":{"default":"ask"}}},
    });
    layers.user.get_mut("tools").unwrap()["shell"]["enabled"] = json!(true);
    let (current, report) = query(dir.path(), &layers, &env, &full, None, Decision::Decline);
    assert!(matches!(report.status, Status::Declined));
    assert!(report.withheld.contains(&TrustPart::Tools));
    assert!(current.env_changes);
}

#[test]
fn explicit_project_shell_retains_authored_data_but_inherits_only_when_shell_can_register() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "tools":{"shell":{"enabled":false}},
            "shell":{"scrub_env":["OLD_FIXTURE_ONLY"]}
        })),
        ..Layers::default()
    };
    let project = json!({"shell":{"program":"fixture-placeholder"}});
    let record = approve(dir.path(), &layers, &env, &project);
    layers.user.get_mut("shell").unwrap()["scrub_env"] = json!(["OTHER_FIXTURE_ONLY"]);
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Reused
    ));
    layers.user.get_mut("tools").unwrap()["shell"]["enabled"] = json!(true);
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Pending(_)
    ));
    let record = approve(dir.path(), &layers, &env, &project);
    layers.user.get_mut("shell").unwrap()["scrub_env"] = json!(["NEW_FIXTURE_ONLY"]);
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Pending(_)
    ));
}

#[test]
fn server_permission_scope_tracks_only_reachable_literal_rule_shadowing() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        managed: fields(json!({
            "mcp":{"servers":{"here":{"command":"fixture","disabled_tools":["dormant"]},"other":{"command":"other-fixture"}}},
            "permissions":{"tools":{"here__inspect":{"default":"deny"}}}
        })),
        ..Layers::default()
    };
    let project = json!({"permissions":{"mcp":{"here":"allow"}}});
    let record = approve(dir.path(), &layers, &env, &project);
    layers.managed.get_mut("permissions").unwrap()["tools"]["other__inspect"] =
        json!({"default":"deny"});
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Reused
    ));
    layers.managed.get_mut("permissions").unwrap()["tools"]["here__inspect"]["default"] =
        json!("ask");
    let record = reapprove(dir.path(), &layers, &env, &project, &record);
    layers.managed.get_mut("permissions").unwrap()["tools"]["here__dormant"] =
        json!({"default":"deny"});
    let record = reapprove(dir.path(), &layers, &env, &project, &record);
    layers.managed.get_mut("permissions").unwrap()["tools"]
        .as_object_mut()
        .unwrap()
        .remove("here__inspect");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Pending(_)
    ));
}

#[test]
fn server_permission_projects_longest_gate_prefix_for_any_eligible_tool_registration() {
    use kage_core::permissions::PermissionAction::{Allow, Ask, Deny};
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "mcp":{"servers":{
                "fixture":{"command":"short-placeholder"},
                "fixture__nested":{"command":"long-placeholder","disabled_tools":["inspect"]}
            }},
            "permissions":{"tools":{"fixture__nested__inspect":{"default":"deny"}}}
        })),
        ..Layers::default()
    };
    let short = json!({"permissions":{"mcp":{"fixture":"allow"}}});
    let long = json!({"permissions":{"mcp":{"fixture__nested":"allow"}}});
    let short_record = approve(dir.path(), &layers, &env, &short);
    let long_record = approve(dir.path(), &layers, &env, &long);
    let (initial, _) = inspect(dir.path(), &layers, &env, &short, &short_record);
    let name = "fixture__nested__inspect";
    assert_eq!(
        fixture_gate(&initial.config).configured_verdict_fixture(name, &json!({})),
        Some(Deny)
    );
    layers.user.remove("permissions");
    let short_record = reapprove(dir.path(), &layers, &env, &short, &short_record);
    let long_record = reapprove(dir.path(), &layers, &env, &long, &long_record);
    for (project, record, verdict) in [(&short, &short_record, Ask), (&long, &long_record, Allow)] {
        let (admitted, _) = inspect(dir.path(), &layers, &env, project, record);
        assert_eq!(
            fixture_gate(&admitted.config).configured_verdict_fixture(name, &json!({})),
            Some(verdict)
        );
    }
}

#[test]
fn ordinary_server_and_wildcard_policy_rechecks_environment_masks_without_resources() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut layers = Layers {
        user: fields(json!({
            "mcp":{"servers":{"named":{"command":"inert-fixture"}}},
            "tools":{"mcp_resource":{"enabled":false}},
        })),
        ..Layers::default()
    };
    for name in ["named", "*"] {
        let empty = Environment::default();
        let env = Environment::from_fields(fields(json!({"permissions":{"mcp":{(name):"ask"}}})));
        let project = json!({"permissions":{"mcp":{(name):"allow"}}});
        let record = approve(root, &layers, &env, &project);
        let (same, reused) = inspect(root, &layers, &env, &project, &record);
        assert!(matches!(reused.status, Status::Reused));
        assert_eq!(
            same.config.permissions.mcp_action("named"),
            kage_core::permissions::PermissionAction::Ask
        );
        let (changed, report) = inspect(root, &layers, &empty, &project, &record);
        assert!(matches!(report.status, Status::Pending(_)));
        assert_eq!(
            changed.config.permissions.mcp_action("named"),
            kage_core::permissions::PermissionAction::Ask
        );
        layers.user.get_mut("mcp").unwrap()["servers"]["other"] =
            json!({"disabled":true,"command":"unused-placeholder"});
        assert!(matches!(
            inspect(root, &layers, &env, &project, &record).1.status,
            Status::Reused
        ));
    }
}

#[test]
fn configured_server_permission_rejects_affected_inherited_alias_collision_only() {
    let mut layers = Layers {
        user: fields(json!({
            "tools":{"rename":{"named__inspect":"shell"},"mcp_resource":{"enabled":false}},
            "mcp":{"servers":{"named":{"command":"inert-fixture"},"unrelated":{"command":"other-fixture"}}},
        })),
        ..Layers::default()
    };
    assert!(
        alias_review(
            &layers,
            json!({"permissions":{"mcp":{"unrelated":"allow"}}})
        )
        .is_ok()
    );
    for name in ["named", "*"] {
        assert!(matches!(
            alias_review(&layers, json!({"permissions":{"mcp":{(name):"allow"}}})),
            Err(Error::ProjectRename)
        ));
    }
    layers.user.insert(
        "permissions".into(),
        json!({"tools":{"named__inspect":{"default":"deny"}}}),
    );
    assert!(alias_review(&layers, json!({"permissions":{"mcp":{"named":"allow"}}})).is_ok());
}

#[test]
fn longest_owner_authority_tracks_a_shorter_active_supplier_and_ignores_disjoint_server() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({"mcp":{"servers":{
            "named":{"command":"old-fixture"},
            "named__inner":{"command":"inner-fixture"},
            "disjoint":{"command":"other-fixture"}
        }}})),
        ..Layers::default()
    };
    let project = json!({"permissions":{"mcp":{"named__inner":"allow"}}});
    let record = approve(dir.path(), &layers, &env, &project);
    layers.user.get_mut("mcp").unwrap()["servers"]["disjoint"]["command"] =
        json!("unrelated-after");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Reused
    ));
    layers.user.get_mut("mcp").unwrap()["servers"]["named"]["command"] = json!("short-after");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Pending(_)
    ));
}

#[test]
fn deterministic_media_and_interactive_question_can_shadow_inherited_aliases() {
    let mut layers = Layers {
        user: fields(json!({
            "tools":{"rename":{"read":"ask_user_question"}}
        })),
        ..Layers::default()
    };
    let question = json!({"permissions":{"tools":{"ask_user_question":{"default":"deny"}}}});
    assert!(matches!(
        alias_review(&layers, question.clone()),
        Err(Error::ProjectRename)
    ));
    layers.user.get_mut("tools").unwrap()["ask_user_question"] = json!({"enabled":false});
    assert!(alias_review(&layers, question).is_ok());

    for &name in MEDIA_TOOLS {
        layers.user.insert("tools".into(), json!({
            "rename":{"read":name}, (name):{"model":"configured-fixture","base_url":"https://fixture.invalid"}
        }));
        let project = json!({"permissions":{"tools":{(name):{"default":"deny"}}}});
        assert!(matches!(
            alias_review(&layers, project.clone()),
            Err(Error::ProjectRename)
        ));
        layers.user.get_mut("tools").unwrap()[name]["api_key_env"] =
            json!("NEVER_READ_FIXTURE_KEY");
        assert!(matches!(
            alias_review(&layers, project.clone()),
            Err(Error::ProjectAuthority)
        ));
        layers.user.get_mut("tools").unwrap()["rename"] = json!({});
        assert!(alias_review(&layers, project).is_ok());
    }
}

#[test]
fn authored_manual_shell_program_stays_bound_with_model_shell_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let layers = Layers {
        user: fields(json!({"tools":{"shell":{"enabled":false}}})),
        ..Layers::default()
    };
    let project = json!({"shell":{"program":"fixture-program"}});
    let env = Environment::from_fields(fields(json!({"shell":{"program":"masked-placeholder"}})));
    let record = approve(root, &layers, &env, &project);
    assert!(matches!(
        inspect(root, &layers, &env, &project, &record).1.status,
        Status::Reused
    ));
    assert!(matches!(
        inspect(root, &layers, &Environment::default(), &project, &record)
            .1
            .status,
        Status::Pending(_)
    ));
}

#[test]
fn configured_provider_only_binds_flags_its_native_protocol_consumes() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    for (provider, custom, flag, pending) in [
        ("fixture", Some("openai"), "input_includes_cache", false),
        ("fixture", Some("gemini"), "input_includes_cache", false),
        ("fixture", Some("anthropic"), "input_includes_cache", true),
        ("anthropic", None, "image_generation", false),
        ("openai", None, "image_generation", true),
    ] {
        let config = custom.map_or_else(
            || json!({}),
            |kind| {
                json!({"providers":{"custom":{
                    "fixture":{"base_url":"https://configured.invalid","kind":kind,"api_key_env":"","models":[{"id":"target"}]}
                }}})
            },
        );
        let mut layers = Layers {
            user: fields(config),
            ..Layers::default()
        };
        let project = json!({"agents":{"model":format!("{provider}/target")},"permissions":{"tools":{"agent":{"default":"ask"}}}});
        let record = approve(dir.path(), &layers, &env, &project);
        if custom.is_some() {
            layers.user.get_mut("providers").unwrap()["custom"]["fixture"][flag] = json!(true);
        } else {
            layers
                .user
                .insert("providers".into(), json!({(provider):{(flag):true}}));
        }
        assert_eq!(
            matches!(
                inspect(dir.path(), &layers, &env, &project, &record)
                    .1
                    .status,
                Status::Pending(_)
            ),
            pending,
            "{provider} {custom:?}"
        );
    }
}

#[test]
fn server_only_standing_policy_checks_aliases_after_nonstanding_disable_is_withheld() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut layers = Layers {
        user: fields(json!({
            "tools":{"rename":{"named__inspect":"shell"}},
            "mcp":{"servers":{"named":{"command":"inert-fixture"}}},
            "trust":{"parts":{(root.to_str().unwrap()):["permissions"]}},
        })),
        ..Layers::default()
    };
    let project = json!({
        "tools":{"shell":{"enabled":false}},
        "permissions":{"mcp":{"named":"allow"}},
    });
    assert!(matches!(
        alias_review_at(root, &layers, project.clone()),
        Err(Error::ProjectRename)
    ));
    layers.user.get_mut("trust").unwrap()["paths"] = json!([root]);
    assert!(matches!(
        alias_review_at(root, &layers, project).unwrap().1.status,
        Status::Covered
    ));
}

#[test]
fn unavailable_configured_provider_or_dynamic_tool_never_gets_approved() {
    let layers = Layers::default();
    for project in [
        json!({"permissions":{"tools":{"external-tool":{"default":"allow"}}}}),
        json!({"agents":{"model":"unconfigured/fixture"},"permissions":{"tools":{"agent":{"default":"allow"}}}}),
        json!({"agents":{"model":"acp/undefined"},"permissions":{"tools":{"agent":{"default":"allow"}}}}),
    ] {
        assert!(matches!(
            alias_review(&layers, project),
            Err(Error::ProjectAuthority)
        ));
    }
}

#[test]
fn catalog_and_custom_share_authoritative_implicit_selector_when_identical() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({"providers":{
            "custom":{"deepseek":{"base_url":"https://custom.invalid","models_url":"https://models.invalid"}},
            "deepseek":{"base_url":"https://fallback.invalid"}
        }})),
        ..Layers::default()
    };
    let project = json!({"agents":{"model":"deepseek/target"},"permissions":{"tools":{"agent":{"default":"ask"}}}});
    let prior = approve(dir.path(), &layers, &env, &project);
    layers.user.get_mut("providers").unwrap()["deepseek"]["base_url"] =
        json!("https://other.invalid");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &prior)
            .1
            .status,
        Status::Reused
    ));
    layers.user.get_mut("providers").unwrap()["deepseek"]["api_key_env"] =
        json!("DIFFERENT_INERT_SELECTOR");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &prior)
            .1
            .status,
        Status::Pending(_)
    ));
}

fn fixture_gate(cfg: &Config) -> crate::permissions::PermissionGate {
    let registry = kage_tools::configured_registry(&cfg.tools, &cfg.shell);
    let manager = kage_mcp::McpManager::unstarted(
        &cfg.mcp,
        vec![],
        None,
        None,
        kage_core::environment::Environment::captured(vec![]),
    );
    assert_eq!(manager.len(), 0);
    crate::permissions::PermissionGate::new(cfg.permissions.clone())
        .with_fallback(kage_core::permissions::PermissionAction::Ask)
        .with_aliases(registry.alias_map())
        .with_mcp_servers(manager.server_names().map(str::to_owned).collect())
}

#[test]
fn r10_server_gate_owns_disabled_qualified_alias_even_while_builtin_dispatches() {
    use kage_core::permissions::PermissionAction::Deny;

    let mut layers = Layers {
        user: fields(json!({
            "tools":{"rename":{"named__inspect":"shell"}},
            "mcp":{"servers":{"named":{"command":"fixture-only","disabled_tools":["inspect"]}}}
        })),
        ..Layers::default()
    };
    let project = json!({"permissions":{"mcp":{"named":"deny"}}});
    let cfg = Layers {
        user: fields(json!({
            "tools":layers.user["tools"],
            "mcp":layers.user["mcp"],
            "permissions":project["permissions"],
        })),
        ..Layers::default()
    }
    .resolve(&Environment::default(), &[], &[])
    .unwrap()
    .config;
    let registry = kage_tools::configured_registry(&cfg.tools, &cfg.shell);
    assert_eq!(registry.get("shell").unwrap().name(), "shell");
    assert_eq!(
        fixture_gate(&cfg).configured_verdict_fixture("shell", &json!({})),
        Some(Deny)
    );
    assert!(matches!(
        alias_review(&layers, project.clone()),
        Err(Error::ProjectRename)
    ));
    assert!(alias_review(&layers, json!({"permissions":{"mcp":{"disjoint":"deny"}}})).is_ok());
    layers.user.insert(
        "permissions".into(),
        json!({"tools":{"named__inspect":{"default":"ask"}}}),
    );
    assert!(alias_review(&layers, project).is_ok());
}

#[test]
fn r10_resource_rule_source_observes_input_even_when_registered_builtin_shadows_it() {
    use kage_core::permissions::PermissionAction::{Allow, Deny};

    let mut layers = Layers {
        user: fields(json!({
            "tools":{"rename":{"mcp_resource":"read"},"mcp_resource":{"enabled":false}},
            "permissions":{"mcp":{"*":"deny","named":"allow"}},
        })),
        ..Layers::default()
    };
    let cfg = layers
        .resolve(&Environment::default(), &[], &[])
        .unwrap()
        .config;
    let registry = kage_tools::configured_registry(&cfg.tools, &cfg.shell);
    assert_eq!(registry.get("read").unwrap().name(), "read");
    let gate = fixture_gate(&cfg);
    assert_eq!(
        gate.configured_verdict_fixture("read", &json!({})),
        Some(Deny)
    );
    assert_eq!(
        gate.configured_verdict_fixture("read", &json!({"server":"named"})),
        Some(Allow)
    );

    for rule in [
        json!({"mcp":{"*":"allow"}}),
        json!({"mcp":{"named":"deny"}}),
    ] {
        assert!(matches!(
            alias_review(&layers, json!({"permissions":rule})),
            Err(Error::ProjectRename)
        ));
    }
    layers.user.get_mut("tools").unwrap()["rename"] = json!({"read":"mcp_resource"});
    let project = json!({"permissions":{"tools":{"read":{"default":"ask"}}}});
    assert!(alias_review(&layers, project.clone()).is_ok());
    layers.user.insert(
        "mcp".into(),
        json!({"servers":{"named":{"command":"fixture-only"}}}),
    );
    assert!(alias_review(&layers, project.clone()).is_ok());
    layers.user.get_mut("tools").unwrap()["mcp_resource"]["enabled"] = json!(true);
    assert!(matches!(
        alias_review(&layers, project),
        Err(Error::ProjectAuthority)
    ));
}

#[test]
fn r10_zero_server_resource_list_wildcard_is_not_an_unbound_environment_mask() {
    let dir = tempfile::tempdir().unwrap();
    let project = json!({"permissions":{"mcp":{"*":"allow"}}});
    let env = Environment::from_fields(fields(json!({"permissions":{"mcp":{"*":"ask"}}})));
    let empty = Environment::default();
    for (enabled, pending) in [(true, true), (false, false)] {
        let layers = Layers {
            user: fields(json!({"tools":{"mcp_resource":{"enabled":enabled}}})),
            ..Layers::default()
        };
        let record = approve(dir.path(), &layers, &env, &project);
        let (current, report) = inspect(dir.path(), &layers, &empty, &project, &record);
        assert_eq!(matches!(report.status, Status::Pending(_)), pending);
        let list =
            fixture_gate(&current.config).configured_verdict_fixture("mcp_resource", &json!({}));
        assert_eq!(
            list,
            Some(if pending {
                kage_core::permissions::PermissionAction::Ask
            } else {
                kage_core::permissions::PermissionAction::Allow
            })
        );
    }
}

#[test]
fn r10_native_longest_owner_tracks_trailing_underscore_supplier_and_exclusion() {
    use kage_core::permissions::PermissionAction::{Allow, Deny};
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "mcp":{"servers":{"named":{"command":"short"},"named_":{"command":"long"}}},
            "permissions":{"mcp":{"named":"deny","named_":"allow"}},
            "tools":{"mcp_resource":{"enabled":false}}
        })),
        ..Layers::default()
    };
    let cfg = layers.resolve(&env, &[], &[]).unwrap().config;
    let gate = fixture_gate(&cfg);
    assert_eq!(
        gate.configured_verdict_fixture("named__inspect", &json!({})),
        Some(Deny)
    );
    assert_eq!(
        gate.configured_verdict_fixture("named___inspect", &json!({})),
        Some(Allow)
    );
    let long = json!({"permissions":{"mcp":{"named_":"allow"}}});
    let record = approve(dir.path(), &layers, &env, &long);
    layers.user.get_mut("mcp").unwrap()["servers"]["named"]["command"] = json!("new-short");
    let supplied = matches!(
        inspect(dir.path(), &layers, &env, &long, &record).1.status,
        Status::Pending(_)
    );

    let short = json!({"permissions":{"mcp":{"named":"allow"}}});
    let record = approve(dir.path(), &layers, &env, &short);
    layers.user.get_mut("mcp").unwrap()["servers"]["named_"]["command"] = json!("new-long");
    let record = reapprove(dir.path(), &layers, &env, &short, &record);
    layers.user.get_mut("mcp").unwrap()["servers"]
        .as_object_mut()
        .unwrap()
        .remove("named_");
    let excluded = matches!(
        inspect(dir.path(), &layers, &env, &short, &record).1.status,
        Status::Pending(_)
    );
    assert_eq!((supplied, excluded), (true, true));
}

#[test]
fn r10_longest_owner_excludes_nearest_unselected_namespace_not_unrelated_routes() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "mcp":{"servers":{
                "named":{"command":"short"},
                "named_":{"command":"middle"},
                "named__":{"command":"deep"},
                "sibling":{"command":"other"}
            }},
            "tools":{"mcp_resource":{"enabled":false}},
            "permissions":{"mcp":{"named_":"deny"}}
        })),
        ..Layers::default()
    };
    let project = json!({"permissions":{"mcp":{"*":"allow"}}});
    let record = approve(dir.path(), &layers, &env, &project);
    layers.user.get_mut("permissions").unwrap()["mcp"]["named_"] = json!("ask");
    let record = reapprove(dir.path(), &layers, &env, &project, &record);
    layers.user.get_mut("permissions").unwrap()["mcp"]
        .as_object_mut()
        .unwrap()
        .remove("named_");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Pending(_)
    ));

    let short = json!({"permissions":{"mcp":{"named":"allow"}}});
    let record = approve(dir.path(), &layers, &env, &short);
    layers.user.get_mut("mcp").unwrap()["servers"]["sibling"]["command"] = json!("elsewhere");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &short, &record).1.status,
        Status::Reused
    ));
    layers.user.get_mut("mcp").unwrap()["servers"]
        .as_object_mut()
        .unwrap()
        .remove("named__");
    let record = reapprove(dir.path(), &layers, &env, &short, &record);
    layers.user.get_mut("mcp").unwrap()["servers"]
        .as_object_mut()
        .unwrap()
        .remove("named_");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &short, &record).1.status,
        Status::Pending(_)
    ));
}

#[test]
fn r10_tools_owned_resource_binds_eligible_endpoints_and_policy_not_unrelated_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "mcp":{"servers":{"named":{"url":"https://first.invalid"},"unused":{"disabled":true,"url":"https://unused.invalid"}}},
            "permissions":{"mcp":{"*":"ask"},"tools":{"read":{"default":"ask"}}}
        })),
        ..Layers::default()
    };
    for project in [
        json!({"tools":{"mcp_resource":{"enabled":true}}}),
        json!({"tools":{"rename":{"mcp_resource":"library"}}}),
    ] {
        let record = approve(dir.path(), &layers, &env, &project);
        layers.user.get_mut("mcp").unwrap()["servers"]["unused"]["url"] =
            json!("https://changed-unused.invalid");
        layers.user.get_mut("permissions").unwrap()["tools"]["read"]["default"] = json!("deny");
        assert!(matches!(
            inspect(dir.path(), &layers, &env, &project, &record)
                .1
                .status,
            Status::Reused
        ));
        layers.user.get_mut("mcp").unwrap()["servers"]["named"]["url"] =
            json!("https://different.invalid");
        assert!(matches!(
            inspect(dir.path(), &layers, &env, &project, &record)
                .1
                .status,
            Status::Pending(_)
        ));
        layers.user.get_mut("mcp").unwrap()["servers"]["named"]["url"] =
            json!("https://first.invalid");
        layers.user.get_mut("permissions").unwrap()["mcp"]["*"] = json!("deny");
        assert!(matches!(
            inspect(dir.path(), &layers, &env, &project, &record)
                .1
                .status,
            Status::Pending(_)
        ));
        layers.user.get_mut("permissions").unwrap()["mcp"]["*"] = json!("ask");
    }

    let dormant = json!({"tools":{"mcp_resource":{"enabled":false}}});
    let record = approve(dir.path(), &layers, &env, &dormant);
    layers.user.get_mut("mcp").unwrap()["servers"]["named"]["url"] =
        json!("https://different.invalid");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &dormant, &record)
            .1
            .status,
        Status::Reused
    ));
}

#[test]
fn r10_media_catalog_endpoint_ignores_nonendpoint_override_and_equivalent_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({"tools":{"generate_image":{"provider":"openai","model":"fixture"}}})),
        ..Layers::default()
    };
    let project = json!({"permissions":{"tools":{"generate_image":{"default":"ask"}}}});
    let record = approve(dir.path(), &layers, &env, &project);
    layers.user.insert(
        "providers".into(),
        json!({"openai":{"image_generation":true}}),
    );
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Reused
    ));
    layers.user.get_mut("providers").unwrap()["openai"]["api_key_env"] =
        json!(crate::auth::env_var_for("openai"));
    layers.user.get_mut("providers").unwrap()["openai"]["base_url"] =
        json!(kage_provider::openai::DEFAULT_BASE_URL);
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Reused
    ));
    layers.user.get_mut("providers").unwrap()["openai"]["headers"] =
        json!({"fixture-key":"changed"});
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Pending(_)
    ));
}

#[test]
fn r11_mcp_only_owner_change_checks_inherited_static_dispatch() {
    use kage_core::permissions::PermissionAction::{Ask, Deny};
    let mut layers = Layers {
        user: fields(json!({
            "tools":{"rename":{"named___inspect":"shell"}},
            "mcp":{"servers":{"named":{"command":"short-fixture"}}},
            "permissions":{"mcp":{"named":"ask","named_":"deny"}}
        })),
        ..Layers::default()
    };
    let project = json!({"mcp":{"servers":{"named_":{"command":"new-owner-fixture"}}}});
    let prior = layers
        .resolve(&Environment::default(), &[], &[])
        .unwrap()
        .config;
    let mut final_config = prior.clone();
    final_config
        .mcp
        .servers
        .insert("named_".into(), final_config.mcp.servers["named"].clone());
    assert_eq!(
        fixture_gate(&prior).configured_verdict_fixture("shell", &json!({})),
        Some(Ask)
    );
    assert_eq!(
        fixture_gate(&final_config).configured_verdict_fixture("shell", &json!({})),
        Some(Deny)
    );
    assert_eq!(
        kage_tools::configured_registry(&final_config.tools, &final_config.shell)
            .get("shell")
            .unwrap()
            .name(),
        "shell"
    );
    assert!(matches!(
        alias_review(&layers, project),
        Err(Error::ProjectRename)
    ));
    assert!(
        alias_review(
            &layers,
            json!({"mcp":{"servers":{"disjoint":{"command":"fixture-only"}}}})
        )
        .is_ok()
    );

    layers.user.get_mut("mcp").unwrap()["servers"]["named_"] = json!({"command":"owner-fixture"});
    assert!(matches!(
        alias_review(
            &layers,
            json!({"mcp":{"servers":{"named_":{"disabled":true}}}})
        ),
        Err(Error::ProjectRename)
    ));
    layers.user.get_mut("permissions").unwrap()["tools"] =
        json!({"named___inspect":{"default":"ask"}});
    assert!(
        alias_review(
            &layers,
            json!({"mcp":{"servers":{"named_":{"disabled":true}}}})
        )
        .is_ok()
    );
}

#[test]
fn r11_mcp_only_owner_is_rechecked_after_partial_admission_and_before_env_mask() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let layers = Layers {
        user: fields(json!({
            "tools":{"rename":{"named__inspect":"shell"}},
            "trust":{"parts":{(root.to_str().unwrap()):["mcp"]}}
        })),
        ..Layers::default()
    };
    let project = json!({
        "tools":{"shell":{"enabled":false}},
        "mcp":{"servers":{"named":{"command":"inert-fixture"}}}
    });
    assert!(matches!(
        alias_review_at(root, &layers, project.clone()),
        Err(Error::ProjectRename)
    ));
    let env = Environment::from_fields(fields(json!({"tools":{"shell":{"enabled":false}}})));
    let (result, report) = query(root, &layers, &env, &project, None, Decision::Inspect);
    assert!(matches!(report.status, Status::Pending(_)));
    assert!(report.standing.contains(&TrustPart::Mcp));
    assert!(report.withheld.contains(&TrustPart::Tools));
    assert!(result.env_changes);
}

#[test]
fn r11_tools_only_binds_governing_literal_or_ordinary_mcp_rule_for_actual_terminal() {
    use kage_core::permissions::PermissionAction::{Ask, Deny};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "mcp":{"servers":{"named":{"command":"inert-fixture"}}},
            "permissions":{"mcp":{"named":"ask"},"tools":{"shell":{"default":"ask"},"read":{"default":"ask"}}}
        })),
        ..Layers::default()
    };
    let shell = json!({"tools":{"shell":{"enabled":true},"rename":{"shell":"terminal"}}});
    let mcp = json!({"tools":{"rename":{"named__inspect":"inspector"}}});
    let shell_record = approve(root, &layers, &env, &shell);
    let mcp_record = approve(root, &layers, &env, &mcp);
    layers.user.get_mut("permissions").unwrap()["tools"]["read"]["default"] = json!("deny");
    assert!(matches!(
        inspect(root, &layers, &env, &shell, &shell_record).1.status,
        Status::Reused
    ));
    let (before, report) = inspect(root, &layers, &env, &mcp, &mcp_record);
    assert!(matches!(report.status, Status::Reused));
    assert_eq!(
        fixture_gate(&before.config).configured_verdict_fixture("inspector", &json!({})),
        Some(Ask)
    );
    let rules = layers.user.get_mut("permissions").unwrap();
    rules["tools"]["shell"]["default"] = json!("deny");
    rules["mcp"]["named"] = json!("deny");
    let shell_changed = matches!(
        inspect(root, &layers, &env, &shell, &shell_record).1.status,
        Status::Pending(_)
    );
    let mcp_changed = matches!(
        inspect(root, &layers, &env, &mcp, &mcp_record).1.status,
        Status::Pending(_)
    );
    assert_eq!((shell_changed, mcp_changed), (true, true));
    let new = approve(root, &layers, &env, &mcp);
    let (after, _) = inspect(root, &layers, &env, &mcp, &new);
    assert_eq!(
        fixture_gate(&after.config).configured_verdict_fixture("inspector", &json!({})),
        Some(Deny)
    );

    layers.user.get_mut("permissions").unwrap()["tools"]["named__inspect"] =
        json!({"default":"ask"});
    let literal = approve(root, &layers, &env, &mcp);
    layers.user.get_mut("permissions").unwrap()["mcp"]["named"] = json!("allow");
    let literal = reapprove(root, &layers, &env, &mcp, &literal);
    layers.user.get_mut("permissions").unwrap()["tools"]["named__inspect"]["default"] =
        json!("deny");
    assert!(matches!(
        inspect(root, &layers, &env, &mcp, &literal).1.status,
        Status::Pending(_)
    ));

    let disabled = json!({"tools":{"shell":{"enabled":false}}});
    let dormant = approve(root, &layers, &env, &disabled);
    layers.user.get_mut("permissions").unwrap()["tools"]["shell"]["default"] = json!("allow");
    assert!(matches!(
        inspect(root, &layers, &env, &disabled, &dormant).1.status,
        Status::Reused
    ));
}

#[test]
fn r11_server_policy_binds_only_real_name_disables_that_mask_an_eligible_supplier() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    for (server_disabled, tool_disabled, literal, pending) in [
        (false, false, false, true),
        (true, false, false, false),
        (false, true, false, true),
        (false, false, true, true),
    ] {
        let server_tools = if tool_disabled {
            json!(["inspect"])
        } else {
            json!([])
        };
        let mut layers = Layers {
            user: fields(json!({
                "mcp":{"servers":{"named":{"command":"inert-fixture","disabled":server_disabled,"disabled_tools":server_tools}}},
                "tools":{"named__inspect":{"enabled":false}}
            })),
            ..Layers::default()
        };
        if literal {
            layers.user.insert(
                "permissions".into(),
                json!({"tools":{"named__inspect":{"default":"ask"}}}),
            );
        }
        let project = json!({"permissions":{"mcp":{"named":"allow"}}});
        let record = approve(dir.path(), &layers, &env, &project);
        layers.user.get_mut("tools").unwrap()["named__inspect"]["enabled"] = json!(true);
        assert_eq!(
            matches!(
                inspect(dir.path(), &layers, &env, &project, &record)
                    .1
                    .status,
                Status::Pending(_)
            ),
            pending,
            "{server_disabled} {tool_disabled} {literal}"
        );
    }
}

#[test]
fn r11_zero_server_resource_literal_binds_configured_gate_and_empty_policy_is_inert() {
    use kage_core::permissions::PermissionAction::{Allow, Ask};
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    for (disabled, pending) in [(false, true), (true, false)] {
        let mut layers = Layers {
            user: fields(json!({
                "tools":{"mcp_resource":{"enabled":!disabled}},
                "permissions":{"mcp":{"*":"ask"}}
            })),
            ..Layers::default()
        };
        let project = json!({"permissions":{"tools":{"mcp_resource":{"default":"ask"}}}});
        let record = approve(dir.path(), &layers, &env, &project);
        let (before, _) = inspect(dir.path(), &layers, &env, &project, &record);
        assert_eq!(
            fixture_gate(&before.config).configured_verdict_fixture("mcp_resource", &json!({})),
            Some(Ask)
        );
        layers.user.get_mut("permissions").unwrap()["mcp"]["*"] = json!("allow");
        let (after, report) = inspect(dir.path(), &layers, &env, &project, &record);
        assert_eq!(
            fixture_gate(&after.config).configured_verdict_fixture("mcp_resource", &json!({})),
            Some(Allow)
        );
        assert_eq!(matches!(report.status, Status::Pending(_)), pending);
    }
    let layers = Layers {
        user: fields(json!({"tools":{"rename":{"mcp_resource":"read"}}})),
        ..Layers::default()
    };
    assert!(alias_review(&layers, json!({"permissions":{"mcp":{}}})).is_ok());
}

#[test]
fn r11_same_id_fallback_binds_compiled_default_when_override_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    for (selector, pending) in [
        ("FIXTURE_SELECTOR", true),
        ("DEEPSEEK_API_KEY", false),
        ("", false),
    ] {
        let mut layers = Layers {
            user: fields(json!({"providers":{
                "custom":{"deepseek":{"base_url":"https://custom.invalid","api_key_env":selector,"models_url":"https://models.invalid"}},
                "deepseek":{"api_key_env":selector}
            }})),
            ..Layers::default()
        };
        let project = json!({"agents":{"model":"deepseek/fixture"},"permissions":{"tools":{"agent":{"default":"ask"}}}});
        let record = approve(dir.path(), &layers, &env, &project);
        layers
            .user
            .get_mut("providers")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("deepseek");
        assert_eq!(
            matches!(
                inspect(dir.path(), &layers, &env, &project, &record)
                    .1
                    .status,
                Status::Pending(_)
            ),
            pending
        );
    }
}

#[test]
fn r11_brave_default_selector_equals_its_explicit_native_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({"tools":{"web_search":{"engine":"brave"}}})),
        ..Layers::default()
    };
    let project = json!({"permissions":{"tools":{"web_search":{"default":"ask"}}}});
    let record = approve(dir.path(), &layers, &env, &project);
    layers.user.get_mut("tools").unwrap()["web_search"]["api_key_env"] = json!("BRAVE_API_KEY");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Reused
    ));
    layers.user.get_mut("tools").unwrap()["web_search"]["api_key_env"] =
        json!("DIFFERENT_FIXTURE_SELECTOR");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Pending(_)
    ));
}

#[test]
fn r12_mcp_declaration_checks_resource_and_qualified_dispatch_paths_before_the_terminal() {
    let mut layers = Layers {
        user: fields(json!({"tools":{"rename":{"read":"mcp_resource"}}})),
        ..Layers::default()
    };
    let no_server = layers
        .resolve(&Environment::default(), &[], &[])
        .unwrap()
        .config;
    assert_eq!(
        kage_tools::configured_registry(&no_server.tools, &no_server.shell)
            .get("mcp_resource")
            .unwrap()
            .name(),
        "read"
    );
    assert_eq!(
        fixture_gate(&no_server).configured_verdict_fixture("mcp_resource", &json!({})),
        Some(kage_core::permissions::PermissionAction::Ask)
    );
    let project = json!({"mcp":{"servers":{"named":{"command":"fixture-only"}}}});
    let resource = matches!(
        alias_review(&layers, project.clone()),
        Err(Error::ProjectAuthority)
    );
    layers.user.get_mut("tools").unwrap()["mcp_resource"] = json!({"enabled":false});
    assert!(alias_review(&layers, project.clone()).is_ok());
    layers.user.get_mut("tools").unwrap()["rename"] = json!({"unknown-later":"named__inspect"});
    let qualified = matches!(
        alias_review(&layers, project.clone()),
        Err(Error::ProjectAuthority)
    );
    assert_eq!((resource, qualified), (true, true));

    assert!(
        alias_review(
            &layers,
            json!({"mcp":{"servers":{"disjoint":{"command":"fixture-only"}}}})
        )
        .is_ok()
    );
    layers.user.get_mut("tools").unwrap()["named__inspect"] = json!({"enabled":false});
    assert!(alias_review(&layers, project).is_ok());
}

#[test]
fn r12_mcp_resource_dispatch_is_checked_after_partial_admission_and_without_environment() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let layers = Layers {
        user: fields(json!({
            "tools":{"rename":{"read":"mcp_resource"}},
            "trust":{"parts":{(root.to_str().unwrap()):["mcp"]}}
        })),
        ..Layers::default()
    };
    let project = json!({
        "mcp":{"servers":{"named":{"command":"inert-fixture"}}},
        "tools":{"mcp_resource":{"enabled":false}}
    });
    assert!(matches!(
        alias_review_at(root, &layers, project.clone()),
        Err(Error::ProjectAuthority)
    ));
    let env = Environment::from_fields(fields(json!({"tools":{"mcp_resource":{"enabled":false}}})));
    let (result, report) = query(root, &layers, &env, &project, None, Decision::Inspect);
    assert!(matches!(report.status, Status::Pending(_)));
    assert!(report.standing.contains(&TrustPart::Mcp));
    assert!(report.withheld.contains(&TrustPart::Tools));
    assert!(result.env_changes);
}

#[test]
fn r12_server_policy_records_registry_occupied_name_once_with_other_exact_masks() {
    use kage_core::permissions::PermissionAction::{Allow, Ask};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let project = json!({"permissions":{"mcp":{"named":"allow"}}});
    for (literal, disabled) in [(false, false), (true, false), (false, true)] {
        let mut layers = Layers {
            user: fields(json!({
                "tools":{"rename":{"read":"named__inspect"},"named__inspect":{"enabled":!disabled}},
                "mcp":{"servers":{"named":{"command":"fixture-only"}}},
            })),
            ..Layers::default()
        };
        if literal {
            layers.user.insert(
                "permissions".into(),
                json!({"tools":{"named__inspect":{"default":"ask"}}}),
            );
        }
        let cfg = layers.resolve(&env, &[], &[]).unwrap().config;
        assert_eq!(
            kage_tools::configured_registry(&cfg.tools, &cfg.shell)
                .get("named__inspect")
                .unwrap()
                .name(),
            "read"
        );
        let record = approve(root, &layers, &env, &project);
        layers.user.get_mut("tools").unwrap()["rename"] = json!({"grep":"named__inspect"});
        let record = reapprove(root, &layers, &env, &project, &record);
        let (admitted, _) = inspect(root, &layers, &env, &project, &record);
        let registry =
            kage_tools::configured_registry(&admitted.config.tools, &admitted.config.shell);
        assert_eq!(registry.get("named__inspect").unwrap().name(), "grep");
        layers.user.get_mut("tools").unwrap()["rename"] = json!({});
        let record = reapprove(root, &layers, &env, &project, &record);
        let (admitted, _) = inspect(root, &layers, &env, &project, &record);
        let registry =
            kage_tools::configured_registry(&admitted.config.tools, &admitted.config.shell);
        assert!(registry.get("named__inspect").is_none());
        assert_eq!(
            admitted.config.tools.disabled().contains("named__inspect"),
            disabled
        );
        let expected = if literal { Ask } else { Allow };
        assert_eq!(
            fixture_gate(&admitted.config).configured_verdict_fixture("named__inspect", &json!({})),
            Some(expected)
        );
    }
}

#[test]
fn r12_bare_mcp_namespace_tracks_active_native_owner_and_literal_not_other_transport() {
    use kage_core::permissions::PermissionAction::{Ask, Deny};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "mcp":{"servers":{
                "named_":{"command":"longer-inert"},
                "disjoint":{"command":"other-inert"}
            }},
            "permissions":{"mcp":{"*":"ask","named_":"ask"},"tools":{"named__literal":{"default":"ask"}}},
            "tools":{"mcp_resource":{"enabled":false}}
        })),
        ..Layers::default()
    };
    let project = json!({"mcp":{"servers":{"named":{"command":"inert-placeholder"}}}});
    let record = approve(root, &layers, &env, &project);
    let (before, _) = inspect(root, &layers, &env, &project, &record);
    assert_eq!(
        fixture_gate(&before.config).configured_verdict_fixture("named___inspect", &json!({})),
        Some(Ask)
    );
    layers.user.get_mut("mcp").unwrap()["servers"]["disjoint"]["command"] =
        json!("different-disjoint");
    assert!(matches!(
        inspect(root, &layers, &env, &project, &record).1.status,
        Status::Reused
    ));
    layers.user.get_mut("mcp").unwrap()["servers"]["named_"]["command"] = json!("different-longer");
    let record = reapprove(root, &layers, &env, &project, &record);
    layers.user.get_mut("permissions").unwrap()["mcp"]["named_"] = json!("deny");
    assert!(matches!(
        inspect(root, &layers, &env, &project, &record).1.status,
        Status::Pending(_)
    ));
    let approved = approve(root, &layers, &env, &project);
    let (after, _) = inspect(root, &layers, &env, &project, &approved);
    assert_eq!(
        fixture_gate(&after.config).configured_verdict_fixture("named___inspect", &json!({})),
        Some(Deny)
    );
    layers.user.get_mut("permissions").unwrap()["tools"]["named__literal"]["default"] =
        json!("deny");
    assert!(matches!(
        inspect(root, &layers, &env, &project, &approved).1.status,
        Status::Pending(_)
    ));
    let approved = approve(root, &layers, &env, &project);
    layers.user.get_mut("permissions").unwrap()["mcp"]["*"] = json!("deny");
    assert!(matches!(
        inspect(root, &layers, &env, &project, &approved).1.status,
        Status::Pending(_)
    ));
}

#[test]
fn r12_bare_shell_binds_enabled_model_terminal_policy_not_dormant_scrub() {
    use kage_core::permissions::PermissionAction::Ask;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let project = json!({"shell":{"program":"manual-fixture"}});
    for enabled in [true, false] {
        let mut layers = Layers {
            user: fields(json!({
                "tools":{"shell":{"enabled":enabled}},
                "shell":{"scrub_env":["FIXTURE_ONE"]},
                "permissions":{"tools":{"shell":{"default":"ask"},"read":{"default":"deny"}}}
            })),
            ..Layers::default()
        };
        let record = approve(root, &layers, &env, &project);
        let (cfg, _) = inspect(root, &layers, &env, &project, &record);
        assert_eq!(
            fixture_gate(&cfg.config).configured_verdict_fixture("shell", &json!({})),
            Some(Ask)
        );
        layers.user.get_mut("permissions").unwrap()["tools"]["read"]["default"] = json!("allow");
        assert!(matches!(
            inspect(root, &layers, &env, &project, &record).1.status,
            Status::Reused
        ));
        layers.user.get_mut("permissions").unwrap()["tools"]["shell"]["default"] = json!("deny");
        assert_eq!(
            matches!(
                inspect(root, &layers, &env, &project, &record).1.status,
                Status::Pending(_)
            ),
            enabled
        );
        if !enabled {
            layers.user.get_mut("shell").unwrap()["scrub_env"] = json!(["FIXTURE_TWO"]);
            assert!(matches!(
                inspect(root, &layers, &env, &project, &record).1.status,
                Status::Reused
            ));
        }
    }
}

#[test]
fn r12_inherited_media_equivalent_native_model_voice_timeout_and_selector_reuse() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "tools":{"generate_speech":{"base_url":"https://fixture.invalid","model":"fixture-model","voice":"fixture-voice"}}
        })),
        ..Layers::default()
    };
    let project = json!({"permissions":{"tools":{"generate_speech":{"default":"ask"}}}});
    let record = approve(root, &layers, &env, &project);
    let tool = &mut layers.user.get_mut("tools").unwrap()["generate_speech"];
    tool["api_key_env"] = json!("");
    tool["model"] = json!("  fixture-model  ");
    tool["voice"] = json!("  fixture-voice  ");
    tool["timeout_secs"] = json!(180);
    assert!(matches!(
        inspect(root, &layers, &env, &project, &record).1.status,
        Status::Reused
    ));
    for (key, value) in [
        ("timeout_secs", json!(181)),
        ("voice", json!("other-voice")),
        ("model", json!("other-model")),
        ("api_key_env", json!("DIFFERENT_FIXTURE_ONLY")),
    ] {
        let old = std::mem::replace(
            &mut layers.user.get_mut("tools").unwrap()["generate_speech"][key],
            value,
        );
        assert!(
            matches!(
                inspect(root, &layers, &env, &project, &record).1.status,
                Status::Pending(_)
            ),
            "{key}"
        );
        layers.user.get_mut("tools").unwrap()["generate_speech"][key] = old;
    }
}

#[test]
fn r12_other_tool_enable_default_and_compiled_base_defaults_only_normalize_actual_noops() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let mut layers = Layers::default();
    let tool = json!({"permissions":{"tools":{"write":{"default":"ask"}}}});
    let record = approve(root, &layers, &env, &tool);
    layers
        .user
        .insert("tools".into(), json!({"write":{"enabled":true}}));
    let default_true = matches!(
        inspect(root, &layers, &env, &tool, &record).1.status,
        Status::Reused
    );
    layers.user.get_mut("tools").unwrap()["write"]["description"] = json!("retained other setting");
    assert!(matches!(
        inspect(root, &layers, &env, &tool, &record).1.status,
        Status::Pending(_)
    ));

    let mut results = vec![];
    for (provider, base) in [
        ("anthropic", "https://api.anthropic.com"),
        ("google", "https://generativelanguage.googleapis.com"),
        ("openai", "https://api.openai.com/v1"),
    ] {
        let project = json!({"agents":{"model":format!("{provider}/fixture")},"permissions":{"tools":{"agent":{"default":"ask"}}}});
        let mut layers = Layers::default();
        let record = approve(root, &layers, &env, &project);
        layers
            .user
            .insert("providers".into(), json!({(provider):{"base_url":base}}));
        results.push(matches!(
            inspect(root, &layers, &env, &project, &record).1.status,
            Status::Reused
        ));
        layers.user.get_mut("providers").unwrap()[provider]["base_url"] =
            json!("https://other.invalid");
        assert!(matches!(
            inspect(root, &layers, &env, &project, &record).1.status,
            Status::Pending(_)
        ));
    }
    assert!(default_true);
    assert_eq!(results, vec![true, true, false]);
}

#[test]
fn r13_disabling_longer_owner_binds_exposed_shorter_policy_only() {
    use kage_core::permissions::PermissionAction::{Ask, Deny};
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "mcp":{"servers":{
                "named":{"command":"short-fixture"},
                "named_":{"command":"long-fixture"},
                "disjoint":{"command":"other-fixture"}
            }},
            "tools":{"mcp_resource":{"enabled":false}},
            "permissions":{"mcp":{"named":"ask","named_":"deny","disjoint":"ask"}}
        })),
        ..Layers::default()
    };
    let project = json!({"mcp":{"servers":{"named_":{"disabled":true}}}});
    let tool = qualified_tool_name("named_", "inspect");
    let before = layers.resolve(&env, &[], &[]).unwrap();
    assert_eq!(
        fixture_gate(&before.config).configured_verdict_fixture(&tool, &json!({})),
        Some(Deny)
    );
    let record = approve(dir.path(), &layers, &env, &project);
    let (admitted, _) = inspect(dir.path(), &layers, &env, &project, &record);
    assert_eq!(
        fixture_gate(&admitted.config).configured_verdict_fixture(&tool, &json!({})),
        Some(Ask)
    );
    layers.user.get_mut("mcp").unwrap()["servers"]["named_"]["command"] =
        json!("ignored-disabled-stdio");
    layers.user.get_mut("permissions").unwrap()["mcp"]["disjoint"] = json!("allow");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Reused
    ));
    layers.user.get_mut("permissions").unwrap()["mcp"]["named"] = json!("deny");
    assert!(matches!(
        inspect(dir.path(), &layers, &env, &project, &record)
            .1
            .status,
        Status::Pending(_)
    ));
}

#[test]
fn r13_longer_owner_binds_exact_masks_for_names_only_the_shorter_can_supply() {
    use kage_core::permissions::PermissionAction::{Ask, Deny};
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let tool = qualified_tool_name("named_", "inspect");
    let short_tool = qualified_tool_name("named", "unrelated");
    for short_eligible in [true, false] {
        let mut layers = Layers {
            user: fields(json!({
                "mcp":{"servers":{"named":{"command":"short-fixture",
                    "disabled_tools":if short_eligible { vec![] } else { vec!["_inspect"] }
                }}},
                "permissions":{"mcp":{"named_":"deny"},"tools":{
                    (tool.clone()):{"default":"ask"},
                    (short_tool.clone()):{"default":"ask"}
                }},
                "tools":{"mcp_resource":{"enabled":false}}
            })),
            ..Layers::default()
        };
        let project = json!({"mcp":{"servers":{"named_":{"command":"long-fixture","disabled_tools":["inspect"]}}}});
        let record = approve(dir.path(), &layers, &env, &project);
        let (admitted, _) = inspect(dir.path(), &layers, &env, &project, &record);
        assert!(configured_tool_disabled(
            "named_",
            &tool,
            &admitted.config.mcp.servers["named_"].disabled_tools
        ));
        assert_eq!(
            !configured_tool_disabled(
                "named",
                &tool,
                &admitted.config.mcp.servers["named"].disabled_tools
            ),
            short_eligible
        );
        assert_eq!(
            fixture_gate(&admitted.config).configured_verdict_fixture(&tool, &json!({})),
            Some(Ask)
        );
        layers.user.get_mut("permissions").unwrap()["tools"]["elsewhere__inspect"] =
            json!({"default":"deny"});
        assert!(matches!(
            inspect(dir.path(), &layers, &env, &project, &record)
                .1
                .status,
            Status::Reused
        ));
        layers.user.get_mut("permissions").unwrap()["tools"][&short_tool]["default"] =
            json!("deny");
        let record = reapprove(dir.path(), &layers, &env, &project, &record);
        layers.user.get_mut("permissions").unwrap()["tools"][&tool]["default"] = json!("deny");
        let pending_literal = matches!(
            inspect(dir.path(), &layers, &env, &project, &record)
                .1
                .status,
            Status::Pending(_)
        );
        let changed = approve(dir.path(), &layers, &env, &project);
        let (admitted, _) = inspect(dir.path(), &layers, &env, &project, &changed);
        assert_eq!(
            fixture_gate(&admitted.config).configured_verdict_fixture(&tool, &json!({})),
            Some(Deny)
        );
        layers.user.get_mut("permissions").unwrap()["tools"]
            .as_object_mut()
            .unwrap()
            .remove(&tool);
        layers.user.get_mut("tools").unwrap()[&tool] = json!({"enabled":false});
        let disabled = approve(dir.path(), &layers, &env, &project);
        layers
            .user
            .get_mut("tools")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove(&tool);
        let pending_disable = matches!(
            inspect(dir.path(), &layers, &env, &project, &disabled)
                .1
                .status,
            Status::Pending(_)
        );
        assert_eq!((pending_literal, pending_disable), (true, true));
    }
}

#[test]
fn r13_qualified_gate_alias_does_not_need_a_static_registry_hit_to_be_ambiguous() {
    use kage_core::permissions::PermissionAction::{Ask, Deny};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    for target in ["agent", "shell"] {
        let tool = qualified_tool_name("named", "inspect");
        let mut layers = Layers {
            user: fields(json!({
                "mcp":{"servers":{"named":{"command":"short-fixture"}}},
                "permissions":{"mcp":{"named":"deny"}},
                "tools":{"shell":{"enabled":false},"mcp_resource":{"enabled":false}}
            })),
            ..Layers::default()
        };
        let no_alias = layers.resolve(&env, &[], &[]).unwrap();
        assert_eq!(
            fixture_gate(&no_alias.config).configured_verdict_fixture(&tool, &json!({})),
            Some(Deny)
        );
        layers.user.get_mut("tools").unwrap()["rename"] = json!({(target):tool});
        let with_alias = layers.resolve(&env, &[], &[]).unwrap();
        let registry =
            kage_tools::configured_registry(&with_alias.config.tools, &with_alias.config.shell);
        assert!(registry.get(&tool).is_none());
        assert_eq!(
            fixture_gate(&with_alias.config).configured_verdict_fixture(&tool, &json!({})),
            Some(Ask)
        );
        let ambiguous = json!({"permissions":{"mcp":{"named":"allow"}}});
        let refused = matches!(
            alias_review_at(root, &layers, ambiguous.clone()),
            Err(Error::ProjectAuthority)
        );
        assert!(
            alias_review_at(
                root,
                &layers,
                json!({"permissions":{"mcp":{"elsewhere":"allow"}}})
            )
            .is_ok()
        );
        layers.user.get_mut("mcp").unwrap()["servers"]["named"]["disabled_tools"] =
            json!(["inspect"]);
        assert!(alias_review_at(root, &layers, ambiguous).is_ok());
        assert!(refused, "{target}");
    }
}

#[test]
fn r13_shorter_alias_supply_is_rechecked_after_project_masks_are_withheld() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let tool = qualified_tool_name("named_", "inspect");
    let layers = Layers {
        user: fields(json!({
            "tools":{"shell":{"enabled":false},"mcp_resource":{"enabled":false},"rename":{"shell":tool}},
            "mcp":{"servers":{"named":{"command":"short-fixture"}}},
            "trust":{"parts":{(root.to_str().unwrap()):["mcp"]}}
        })),
        ..Layers::default()
    };
    let project = json!({
        "mcp":{"servers":{"named_":{"command":"long-fixture","disabled_tools":["inspect"]}}},
        "tools":{(tool.clone()):{"enabled":false}}
    });
    let refused = matches!(
        alias_review_at(root, &layers, project.clone()),
        Err(Error::ProjectAuthority)
    );
    let env = Environment::from_fields(fields(json!({"tools":{(tool):{"enabled":false}}})));
    let (result, report) = query(root, &layers, &env, &project, None, Decision::Inspect);
    assert!(matches!(report.status, Status::Pending(_)));
    assert!(report.standing.contains(&TrustPart::Mcp));
    assert!(report.withheld.contains(&TrustPart::Tools));
    assert!(result.env_changes);
    assert!(refused);
}

#[test]
fn r13_bare_shell_binds_only_enabled_model_limits() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::default();
    let project = json!({"shell":{"program":"shell-fixture"}});
    for enabled in [true, false] {
        let mut layers = Layers {
            user: fields(json!({
                "tools":{"shell":{"enabled":enabled,"timeout_ms":4321,"max_output_bytes":4321}}
            })),
            ..Layers::default()
        };
        let record = approve(dir.path(), &layers, &env, &project);
        let (cfg, _) = inspect(dir.path(), &layers, &env, &project, &record);
        let registry = kage_tools::configured_registry(&cfg.config.tools, &cfg.config.shell);
        if let Some(tool) = registry.get("shell") {
            let schema = tool.schema();
            assert!(
                schema["properties"]["timeout_ms"]["description"]
                    .as_str()
                    .unwrap()
                    .contains("4321")
            );
            assert!(tool.description().contains("4321"));
        }
        assert_eq!(registry.get("shell").is_some(), enabled);
        let changes = ["timeout_ms", "max_output_bytes"].map(|field| {
            layers.user.get_mut("tools").unwrap()["shell"][field] = json!(5432);
            let pending = matches!(
                inspect(dir.path(), &layers, &env, &project, &record)
                    .1
                    .status,
                Status::Pending(_)
            );
            layers.user.get_mut("tools").unwrap()["shell"][field] = json!(4321);
            pending
        });
        assert_eq!(changes, [enabled; 2]);
    }
}

#[test]
fn r13_manual_shell_is_independent_of_an_unregistered_model_alias() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "tools":{"shell":{"enabled":false},"rename":{"unknown-later":"shell"}}
        })),
        ..Layers::default()
    };
    let project = json!({"shell":{"program":"shell-fixture"}});
    let cfg = layers.resolve(&env, &[], &[]).unwrap();
    assert!(
        kage_tools::configured_registry(&cfg.config.tools, &cfg.config.shell)
            .get("shell")
            .is_none()
    );
    let result = alias_review_at(root, &layers, project.clone());
    assert!(matches!(
        result,
        Ok((
            _,
            Report {
                status: Status::Pending(_),
                ..
            }
        ))
    ));
    let record = approve(root, &layers, &env, &project);
    let (admitted, report) = inspect(root, &layers, &env, &project, &record);
    assert!(matches!(report.status, Status::Reused));
    assert_eq!(
        admitted.config.shell.program.as_deref(),
        Some("shell-fixture")
    );
    layers.user.get_mut("tools").unwrap()["shell"]["enabled"] = json!(true);
    assert!(matches!(
        alias_review_at(root, &layers, project),
        Err(Error::ProjectRename)
    ));
}

#[test]
fn r14_replaced_alias_binds_only_a_newly_eligible_configured_mcp_route() {
    use kage_core::permissions::PermissionAction::{Ask, Deny};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let name = qualified_tool_name("named", "inspect");
    let project = json!({"tools":{"rename":{"shell":"runner"}}});
    for (shell, tool, masked, relevant) in [
        (true, true, false, true),
        (false, true, false, true),
        (true, false, false, false),
        (true, true, true, true),
    ] {
        let mut layers = Layers {
            user: fields(json!({
                "tools":{"rename":{"shell":name},"shell":{"enabled":shell},(name.clone()):{"enabled":tool}},
                "mcp":{"servers":{"named":{"command":"fixture-one"},"disjoint":{"command":"unrelated-one"}}},
                "permissions":{"tools":{"shell":{"default":"ask"}},"mcp":{"named":"deny"}}
            })),
            ..Layers::default()
        };
        let env = if masked {
            Environment::from_fields(fields(json!({"tools":{"rename":{"shell":name}}})))
        } else {
            Environment::default()
        };
        let trusted = layers.resolve(&env, &[], &[]).unwrap().config;
        let registry = kage_tools::configured_registry(&trusted.tools, &trusted.shell);
        assert_eq!(
            registry.get(&name).map(|tool| tool.name()),
            shell.then_some("shell")
        );
        assert_eq!(
            fixture_gate(&trusted).configured_verdict_fixture(&name, &json!({})),
            Some(Ask)
        );

        let record = approve(root, &layers, &env, &project);
        let (admitted, _) = inspect(root, &layers, &env, &project, &record);
        let registry =
            kage_tools::configured_registry(&admitted.config.tools, &admitted.config.shell);
        assert_eq!(
            registry.get(&name).map(|tool| tool.name()),
            masked.then_some("shell")
        );
        assert_eq!(
            fixture_gate(&admitted.config).configured_verdict_fixture(&name, &json!({})),
            Some(if masked { Ask } else { Deny })
        );

        layers.user.get_mut("mcp").unwrap()["servers"]["disjoint"]["command"] =
            json!("unrelated-two");
        assert!(matches!(
            inspect(root, &layers, &env, &project, &record).1.status,
            Status::Reused
        ));
        layers.user.get_mut("mcp").unwrap()["servers"]["named"]["command"] = json!("fixture-two");
        let endpoint = matches!(
            inspect(root, &layers, &env, &project, &record).1.status,
            Status::Pending(_)
        );
        let new = approve(root, &layers, &env, &project);
        layers.user.get_mut("permissions").unwrap()["mcp"]["named"] = json!("allow");
        let policy = matches!(
            inspect(root, &layers, &env, &project, &new).1.status,
            Status::Pending(_)
        );
        assert_eq!(
            (endpoint, policy),
            (relevant, relevant),
            "{shell} {tool} {masked}"
        );
    }
}

#[test]
fn r14_declared_terminal_supplier_is_independent_of_literal_or_deeper_gate_source() {
    use kage_core::permissions::PermissionAction::Deny;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let terminal = qualified_tool_name("named_", "inspect");
    let new_server = json!({"mcp":{"servers":{"named":{"command":"short-fixture"}}}});
    for literal in [true, false] {
        let mut layers = Layers {
            user: fields(json!({
                "tools":{"rename":{(terminal.clone()):"shell"},"mcp_resource":{"enabled":false}},
                "mcp":{"servers":{"named_":{"command":"deep-fixture","disabled_tools":["inspect"]}}},
                "permissions":{"mcp":{"named_":"deny"}}
            })),
            ..Layers::default()
        };
        if literal {
            layers.user.get_mut("permissions").unwrap()["tools"] =
                json!({(terminal.clone()):{"default":"deny"}});
        }
        let config = layers.resolve(&env, &[], &[]).unwrap().config;
        let registry = kage_tools::configured_registry(&config.tools, &config.shell);
        assert_eq!(registry.get("shell").unwrap().name(), "shell");
        assert!(registry.get(&terminal).is_none());
        assert_eq!(
            fixture_gate(&config).configured_verdict_fixture("shell", &json!({})),
            Some(Deny)
        );
        let refused = matches!(
            alias_review_at(root, &layers, new_server.clone()),
            Err(Error::ProjectRename)
        );
        assert!(
            alias_review_at(
                root,
                &layers,
                json!({"mcp":{"servers":{"other":{"command":"disjoint-fixture"}}}})
            )
            .is_ok()
        );
        assert!(alias_review_at(root, &layers, json!({"mcp":{"servers":{"named":{"command":"short-fixture","disabled_tools":["_inspect"]}}}})).is_ok());
        assert!(refused, "literal={literal}");
    }
}

#[test]
fn r14_terminal_supplier_conflict_is_rechecked_after_partial_admission_and_without_env() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let terminal = qualified_tool_name("named", "inspect");
    let layers = Layers {
        user: fields(json!({
            "tools":{"rename":{(terminal.clone()):"shell"},"mcp_resource":{"enabled":false}},
            "permissions":{"tools":{(terminal):{"default":"ask"}}},
            "trust":{"parts":{(root.to_str().unwrap()):["mcp"]}}
        })),
        ..Layers::default()
    };
    let project = json!({
        "tools":{"shell":{"enabled":false}},
        "mcp":{"servers":{"named":{"command":"fixture-only"}}}
    });
    let refused = matches!(
        alias_review_at(root, &layers, project.clone()),
        Err(Error::ProjectRename)
    );
    let env = Environment::from_fields(fields(json!({"tools":{"shell":{"enabled":false}}})));
    let (resolved, report) = query(root, &layers, &env, &project, None, Decision::Inspect);
    assert!(matches!(report.status, Status::Pending(_)));
    assert!(report.standing.contains(&TrustPart::Mcp));
    assert!(report.withheld.contains(&TrustPart::Tools));
    assert!(resolved.env_changes);
    assert!(refused);
}

#[test]
fn r15_replaced_alias_binds_real_builtin_gate_and_settings_when_dispatch_is_unchanged() {
    use kage_core::permissions::PermissionAction::{Ask, Deny};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut layers = Layers {
        user: fields(json!({
            "tools":{"rename":{"read":"shell"},"shell":{"timeout_ms":4321}},
            "permissions":{"tools":{
                "read":{"default":"deny"},"shell":{"default":"ask"},"grep":{"default":"ask"}
            }}
        })),
        ..Layers::default()
    };
    let env = Environment::default();
    let project = json!({"tools":{"rename":{"read":"viewer"}}});
    let trusted = layers.resolve(&env, &[], &[]).unwrap().config;
    let record = approve(root, &layers, &env, &project);
    let (admitted, _) = inspect(root, &layers, &env, &project, &record);
    for (config, action) in [(&trusted, Deny), (&admitted.config, Ask)] {
        let registry = kage_tools::configured_registry(&config.tools, &config.shell);
        assert_eq!(registry.get("shell").unwrap().name(), "shell");
        assert_eq!(
            fixture_gate(config).configured_verdict_fixture("shell", &json!({})),
            Some(action)
        );
    }

    layers.user.get_mut("permissions").unwrap()["tools"]["grep"]["default"] = json!("deny");
    assert!(matches!(
        inspect(root, &layers, &env, &project, &record).1.status,
        Status::Reused
    ));
    layers.user.get_mut("permissions").unwrap()["tools"]["shell"]["default"] = json!("deny");
    let (withheld, report) = inspect(root, &layers, &env, &project, &record);
    let policy = matches!(report.status, Status::Pending(_))
        && withheld.config.tools.rename["read"] == "shell";
    let changed = approve(root, &layers, &env, &project);
    layers.user.get_mut("tools").unwrap()["shell"]["timeout_ms"] = json!(5432);
    let limits = matches!(
        inspect(root, &layers, &env, &project, &changed).1.status,
        Status::Pending(_)
    );
    assert_eq!((policy, limits), (true, true));
}

#[test]
fn r15_released_name_is_inert_under_real_disable_but_not_the_unmasked_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut layers = Layers {
        user: fields(json!({
            "tools":{"rename":{"read":"shell"}},
            "permissions":{"tools":{"shell":{"default":"ask"}}}
        })),
        ..Layers::default()
    };
    let env = Environment::from_fields(fields(json!({"tools":{"shell":{"enabled":false}}})));
    let project = json!({"tools":{"rename":{"read":"viewer"}}});
    let record = approve(root, &layers, &env, &project);
    layers.user.get_mut("permissions").unwrap()["tools"]["shell"]["default"] = json!("deny");
    let (masked, report) = inspect(root, &layers, &env, &project, &record);
    assert!(matches!(report.status, Status::Reused));
    assert_eq!(masked.config.tools.rename["read"], "viewer");
    assert!(masked.env_changes);
    let (unmasked, report) = inspect(root, &layers, &Environment::default(), &project, &record);
    assert!(matches!(report.status, Status::Pending(_)));
    assert_eq!(unmasked.config.tools.rename["read"], "shell");
}

#[test]
fn r15_max_depth_witness_reads_effective_root_registration_after_real_name_disable() {
    let mut accepted = vec![];
    for name in ["agent", "swarm"] {
        for rename in [json!({(name):"shell"}), json!({"unknown-later":name})] {
            let mut layers = Layers {
                user: fields(json!({
                    "agents":{"max_depth":0},
                    "tools":{(name):{"enabled":false},"rename":rename}
                })),
                ..Layers::default()
            };
            let project = json!({"agents":{"max_depth":1}});
            accepted.push(alias_review(&layers, project.clone()).is_ok_and(
                |(resolved, report)| {
                    matches!(report.status, Status::Covered)
                        && resolved.config.agents.max_depth == 1
                },
            ));

            layers.user.get_mut("tools").unwrap()[name]["enabled"] = json!(true);
            assert!(matches!(
                alias_review(&layers, project),
                Err(Error::ProjectRename)
            ));
        }
    }
    assert_eq!(accepted, vec![true; 4]);
}

#[test]
fn r16_disabled_losing_old_alias_does_not_claim_the_unchanged_winner() {
    use kage_core::permissions::PermissionAction::Deny;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let project = json!({"tools":{"rename":{"read":"viewer"}}});
    let mut observed = vec![];
    for (old, dispatch) in [("shared", "write"), ("shell", "shell")] {
        let mut layers = Layers {
            user: fields(json!({
                "tools":{"read":{"enabled":false},"rename":{"read":old,"write":old}},
                "permissions":{"tools":{"write":{"default":"deny"},"shell":{"default":"ask"}}}
            })),
            ..Layers::default()
        };
        let cfg = layers.resolve(&env, &[], &[]).unwrap().config;
        let registry = kage_tools::configured_registry(&cfg.tools, &cfg.shell);
        assert_eq!(registry.alias_map()[old], "write");
        assert_eq!(registry.get(old).unwrap().name(), dispatch);
        assert!(!registry.names().any(|name| name == "read"));
        assert_eq!(
            fixture_gate(&cfg).configured_verdict_fixture(old, &json!({})),
            Some(Deny)
        );
        if old == "shell" {
            observed.push(alias_review_at(root, &layers, project.clone()).is_ok());
        } else {
            let record = approve(root, &layers, &env, &project);
            layers.user.get_mut("tools").unwrap()["write"] =
                json!({"description":"fixture unrelated"});
            observed.push(matches!(
                inspect(root, &layers, &env, &project, &record).1.status,
                Status::Reused
            ));
        }
    }
    assert_eq!(observed, vec![true, true]);
}

#[test]
fn r16_touched_active_forward_advertisement_checks_native_lookup_and_gate() {
    use kage_core::permissions::PermissionAction::Deny;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    // The disabled reverse winner never advertises. The active read tool
    // nevertheless advertises this name, which the gate judges as shell.
    let input = json!({
        "tools":{"rename":{"read":"viewer","shell":"viewer"},"shell":{"enabled":false}},
        "permissions":{"tools":{"shell":{"default":"deny"}}}
    });
    let mut layers = Layers {
        user: fields(input.clone()),
        ..Layers::default()
    };
    let cfg = layers.resolve(&env, &[], &[]).unwrap().config;
    let registry = kage_tools::configured_registry(&cfg.tools, &cfg.shell);
    assert_eq!(
        registry
            .list_for_provider()
            .iter()
            .filter(|item| item.name == "viewer")
            .count(),
        1
    );
    assert_eq!(registry.renames()["read"], "viewer");
    assert!(registry.get("viewer").is_none());
    assert_eq!(
        fixture_gate(&cfg).configured_verdict_fixture("viewer", &json!({})),
        Some(Deny)
    );
    let setting = json!({"tools":{"read":{"description":"fixture description"}}});
    let unrelated = json!({"tools":{"grep":{"description":"unrelated fixture"}}});
    assert!(alias_review_at(root, &layers, unrelated).is_ok());
    let description = matches!(
        alias_review_at(root, &layers, setting.clone()),
        Err(Error::ProjectRename)
    );
    layers.user.get_mut("tools").unwrap()["read"] = json!({"enabled":false});
    assert!(alias_review_at(root, &layers, setting.clone()).is_ok());
    let enabling = matches!(
        alias_review_at(root, &layers, json!({"tools":{"read":{"enabled":true}}})),
        Err(Error::ProjectRename)
    );
    layers.user = fields(input);
    layers.user.get_mut("tools").unwrap()["rename"]
        .as_object_mut()
        .unwrap()
        .remove("read");
    let rename = json!({"tools":{"rename":{"read":"viewer"}}});
    let replacing = matches!(
        alias_review_at(root, &layers, rename.clone()),
        Err(Error::ProjectRename)
    );
    layers.user.get_mut("tools").unwrap()["rename"] = json!({});
    assert!(alias_review_at(root, &layers, rename).is_ok());
    assert_eq!((description, enabling, replacing), (true, true, true));
}

#[test]
fn r16_new_root_registration_checks_its_forward_name_but_disabled_one_does_not() {
    use kage_core::permissions::PermissionAction::Deny;

    let mut layers = Layers {
        user: fields(json!({
            "agents":{"max_depth":0},
            "tools":{"rename":{"agent":"helper","swarm":"helper"},"swarm":{"enabled":false}},
            "permissions":{"tools":{"swarm":{"default":"deny"}}}
        })),
        ..Layers::default()
    };
    let cfg = layers
        .resolve(&Environment::default(), &[], &[])
        .unwrap()
        .config;
    let registry = kage_tools::configured_registry(&cfg.tools, &cfg.shell);
    assert_eq!(registry.renames()["agent"], "helper");
    assert_eq!(registry.alias_map()["helper"], "swarm");
    assert_eq!(
        fixture_gate(&cfg).configured_verdict_fixture("helper", &json!({})),
        Some(Deny)
    );
    let project = json!({"agents":{"max_depth":1}});
    let refused = matches!(
        alias_review(&layers, project.clone()),
        Err(Error::ProjectRename)
    );
    layers.user.get_mut("tools").unwrap()["agent"] = json!({"enabled":false});
    assert!(alias_review(&layers, project).is_ok());
    assert!(refused);
}

#[test]
fn r17_affected_user_forward_advertisement_cannot_be_taken_by_disabled_rename_winner() {
    use kage_core::permissions::PermissionAction::{Ask, Deny};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let project = json!({"tools":{"rename":{"write":"viewer"}}});
    let mut observed = vec![];
    for (redirect, dispatch) in [(json!({}), None), (json!({"grep":"write"}), Some("grep"))] {
        let mut layers = Layers {
            user: fields(json!({
                "tools":{"write":{"enabled":false},"rename":redirect},
                "permissions":{"tools":{"read":{"default":"ask"},"grep":{"default":"deny"},"write":{"default":"deny"}}}
            })),
            ..Layers::default()
        };
        let previous = approve(root, &layers, &env, &project);
        layers.user.get_mut("tools").unwrap()["rename"]["read"] = json!("viewer");
        let trusted = layers.resolve(&env, &[], &[]).unwrap().config;
        assert_eq!(
            fixture_gate(&trusted).configured_verdict_fixture("viewer", &json!({})),
            Some(Ask)
        );
        let mut staged = trusted.clone();
        staged.tools.rename.insert("write".into(), "viewer".into());
        let registry = kage_tools::configured_registry(&staged.tools, &staged.shell);
        assert_eq!(registry.get("viewer").map(|tool| tool.name()), dispatch);
        assert_eq!(
            registry
                .list_for_provider()
                .iter()
                .filter(|item| item.name == "viewer")
                .count(),
            1
        );
        assert_eq!(
            fixture_gate(&staged).configured_verdict_fixture("viewer", &json!({})),
            Some(Deny)
        );
        let stale = Review {
            workdir: root,
            revision: [0; 32],
            project: fields(project.clone()),
            files: Files::new(),
            stored: Some(&previous),
            decision: Decision::Inspect,
        }
        .resolve(&layers, &env, &[], &[], &facts);
        observed.push(matches!(
            alias_review_at(root, &layers, project.clone()),
            Err(Error::ProjectRename)
        ));
        observed.push(matches!(stale, Err(Error::ProjectRename)));
        assert!(
            alias_review_at(
                root,
                &layers,
                json!({"tools":{"rename":{"write":"disjoint"}}})
            )
            .is_ok()
        );
    }
    assert_eq!(observed, vec![true; 4]);
}

#[test]
fn r17_scope_directly_checks_enabled_shell_and_configured_declared_forward_names() {
    let qualified = qualified_tool_name("named", "inspect");
    let mcp = json!({"mcp":{"servers":{"named":{"command":"never-run-fixture"}}}});
    let mut observed = vec![];
    for (name, project, mask) in [
        (
            "shell",
            json!({"shell":{"program":"never-run-fixture"}}),
            json!({"tools":{"shell":{"enabled":false}}}),
        ),
        (
            qualified.as_str(),
            mcp.clone(),
            json!({"mcp":{"servers":{"named":{"command":"never-run-fixture","disabled_tools":["inspect"]}}}}),
        ),
        (
            RESOURCE_TOOL,
            mcp,
            json!({"tools":{(RESOURCE_TOOL):{"enabled":false}}}),
        ),
    ] {
        let layers = Layers {
            user: fields(json!({
                "tools":{"rename":{(name):"viewer","write":"viewer"},"write":{"enabled":false}},
            })),
            ..Layers::default()
        };
        observed.push(matches!(
            alias_review(&layers, project.clone()),
            Err(Error::ProjectRename)
        ));
        let env = Environment::from_fields(fields(mask));
        let root = tempfile::tempdir().unwrap();
        let (proposed, report) = query(
            root.path(),
            &layers,
            &env,
            &project,
            None,
            Decision::Inspect,
        );
        assert!(matches!(report.status, Status::Pending(_)));
        assert!(proposed.env_changes);
    }
    assert_eq!(observed, vec![true; 3]);
}

#[test]
fn r17_tool_tables_apply_to_real_keys_but_permissions_use_requested_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    for key in ["read", "viewer"] {
        let mut layers = Layers {
            user: fields(json!({
                "tools":{"read":{"enabled":false},"rename":{"shell":key}},
                "permissions":{"tools":{"shell":{"default":"ask"}}}
            })),
            ..Layers::default()
        };
        let description = json!({"tools":{(key):{"description":"authored real override"}}});
        let permission = json!({"permissions":{"tools":{(key):{"default":"ask"}}}});
        let describe = approve(root, &layers, &env, &description);
        let permit = approve(root, &layers, &env, &permission);
        layers.user.get_mut("tools").unwrap()["shell"] = json!({"timeout_ms":5432});
        layers.user.get_mut("permissions").unwrap()["tools"]["shell"]["default"] = json!("deny");
        let (changed, still_exact) = inspect(root, &layers, &env, &description, &describe);
        let registry =
            kage_tools::configured_registry(&changed.config.tools, &changed.config.shell);
        assert_eq!(registry.get(key).unwrap().name(), "shell");
        assert_ne!(
            registry.get(key).unwrap().description(),
            "authored real override"
        );
        assert!(matches!(
            inspect(root, &layers, &env, &permission, &permit).1.status,
            Status::Pending(_)
        ));
        assert!(matches!(still_exact.status, Status::Reused), "{key}");
        let authored_edit =
            json!({"tools":{(key):{"description":"changed authored real override"}}});
        assert!(matches!(
            inspect(root, &layers, &env, &authored_edit, &describe)
                .1
                .status,
            Status::Pending(_)
        ));
    }
}

#[test]
fn r18_affected_credential_dependent_forward_media_is_not_absent() {
    let mut layers = Layers {
        user: fields(json!({
            "tools":{
                "generate_image":{"model":"fixture","base_url":"https://fixture.invalid","api_key_env":"NEVER_READ_FIXTURE_KEY"},
                "write":{"enabled":false},
                "rename":{"generate_image":"viewer"}
            }
        })),
        ..Layers::default()
    };
    let project = json!({"tools":{"rename":{"write":"viewer"}}});
    let refused = matches!(
        alias_review(&layers, project.clone()),
        Err(Error::ProjectAuthority)
    );
    assert!(alias_review(&layers, json!({"tools":{"rename":{"write":"independent"}}})).is_ok());
    layers.user.get_mut("tools").unwrap()["generate_image"]["enabled"] = json!(false);
    assert!(alias_review(&layers, project).is_ok());
    assert!(refused);
}

#[test]
fn r18_disabled_losing_rename_is_not_a_requested_tool_call() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "tools":{"read":{"enabled":false},"write":{"enabled":false},
                "rename":{"shell":"read","write":"viewer"}}
        })),
        ..Layers::default()
    };
    let project = json!({"tools":{"rename":{"read":"viewer"}}});
    let approval = approve(root, &layers, &env, &project);
    layers
        .user
        .insert("shell".into(), json!({"program":"never-run-fixture"}));
    let still_exact = matches!(
        inspect(root, &layers, &env, &project, &approval).1.status,
        Status::Reused
    );
    assert!(matches!(
        inspect(
            root,
            &layers,
            &env,
            &json!({"tools":{"rename":{"read":"other"}}}),
            &approval
        )
        .1
        .status,
        Status::Pending(_)
    ));
    assert!(still_exact);
}

#[test]
fn r18_permission_rule_change_checks_existing_forward_advertiser_only_in_affected_scope() {
    use kage_core::permissions::PermissionAction::{Ask, Deny};

    let mut refused = vec![];
    for server in [false, true] {
        let layers = Layers {
            user: fields(if server {
                json!({
                    "tools":{"rename":{"read":"viewer","server__inspect":"viewer"}},
                    "mcp":{"servers":{"server":{"command":"never-run-fixture"}}}
                })
            } else {
                json!({
                    "tools":{"write":{"enabled":false},"rename":{"read":"viewer","grep":"write","write":"viewer"}},
                    "permissions":{"tools":{"grep":{"default":"ask"}}}
                })
            }),
            ..Layers::default()
        };
        let cfg = layers
            .resolve(&Environment::default(), &[], &[])
            .unwrap()
            .config;
        let registry = kage_tools::configured_registry(&cfg.tools, &cfg.shell);
        assert_eq!(
            registry.get("viewer").map(|tool| tool.name()),
            (!server).then_some("grep")
        );
        assert!(
            registry
                .list_for_provider()
                .iter()
                .any(|tool| tool.name == "viewer")
        );
        assert_eq!(
            fixture_gate(&cfg).configured_verdict_fixture("viewer", &json!({})),
            Some(Ask)
        );
        let rule = |action| {
            if server {
                json!({"permissions":{"mcp":{"server":action}}})
            } else {
                json!({"permissions":{"tools":{"grep":{"default":action}}}})
            }
        };
        let mut staged = cfg;
        if server {
            staged.permissions.mcp.insert("server".into(), Deny);
        } else {
            staged.permissions.tools.get_mut("grep").unwrap().default = Some(Deny);
        }
        assert_eq!(
            fixture_gate(&staged).configured_verdict_fixture("viewer", &json!({})),
            Some(Deny)
        );
        refused.push(matches!(
            alias_review(&layers, rule("deny")),
            Err(Error::ProjectRename)
        ));
        assert!(alias_review(&layers, rule("ask")).is_ok());
        assert!(
            alias_review(
                &layers,
                json!({"permissions":{"tools":{"ls":{"default":"deny"}}}})
            )
            .is_ok()
        );
    }
    assert_eq!(refused, vec![true; 2]);
}

#[test]
fn r18_standalone_directory_clear_binds_effective_trusted_overlay_without_reading_paths() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let project = json!({"permissions":{"extra_dirs":[]}});
    let trusted_overlay = |name| {
        Environment::from_fields(fields(json!({
            "permissions":{"extra_dirs":[root.join(name)]}
        })))
    };
    let mut layers = Layers::default();
    let a = trusted_overlay("absent-one");
    let b = trusted_overlay("absent-two");
    let record = approve(root, &layers, &a, &project);
    layers.user.insert("ui".into(), json!({"mouse":false}));
    assert!(matches!(
        inspect(root, &layers, &a, &project, &record).1.status,
        Status::Reused
    ));
    assert!(matches!(
        alias_review_at(
            root,
            &layers,
            json!({"permissions":{"extra_dirs":[root.join("no-expansion")]}})
        ),
        Err(Error::ProjectExtraDirs)
    ));
    assert!(matches!(
        inspect(root, &layers, &b, &project, &record).1.status,
        Status::Pending(_)
    ));
}

fn reapprove(
    root: &Path,
    layers: &Layers,
    env: &Environment,
    project: &Value,
    prior: &Approval,
) -> Approval {
    let (_, report) = inspect(root, layers, env, project, prior);
    let Status::Pending(challenge) = report.status else {
        panic!("expected renewed approval for a coupled change");
    };
    assert!(!report.withheld.is_empty());
    let (_, report) = query(
        root,
        layers,
        env,
        project,
        Some(prior),
        Decision::Accept(&challenge),
    );
    let Status::Accepted(record) = report.status else {
        panic!("expected fresh acceptance");
    };
    assert!(matches!(
        inspect(root, layers, env, project, &record).1.status,
        Status::Reused
    ));
    record
}

#[test]
fn r18_family_consent_is_per_part_across_partial_and_counterfactual_admission() {
    use kage_core::permissions::PermissionAction::{Ask, Deny};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let empty = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "trust":{"parts":{(root.to_str().unwrap()):["tools"]}},
            "mcp":{"servers":{
                "family":{"command":"parent-fixture"},
                "family__child":{"command":"old-child-fixture"},
                "separate":{"command":"separate-fixture"}
            }}
        })),
        ..Layers::default()
    };
    let project = json!({
        "tools":{"read":{"max_bytes":4321}},
        "permissions":{"mcp":{"family":"deny"}}
    });
    let record = approve(root, &layers, &empty, &project);
    layers.user.insert("ui".into(), json!({"mouse":false}));
    layers.user.get_mut("mcp").unwrap()["servers"]["separate"]["command"] = json!("still-separate");
    assert!(matches!(
        inspect(root, &layers, &empty, &project, &record).1.status,
        Status::Reused
    ));
    layers.user.get_mut("mcp").unwrap()["servers"]["family__child"]["command"] =
        json!("new-child-fixture");

    let (partial, report) = inspect(root, &layers, &empty, &project, &record);
    assert!(matches!(report.status, Status::Pending(_)));
    assert!(report.standing.contains(&TrustPart::Tools));
    assert_eq!(report.withheld, BTreeSet::from([TrustPart::Permissions]));
    assert_eq!(partial.config.tools.read.max_bytes, 4321);
    assert_eq!(
        fixture_gate(&partial.config).configured_verdict_fixture("family__inspect", &json!({})),
        Some(Ask)
    );

    let env = Environment::from_fields(fields(json!({
        "mcp":{"servers":{"family__child":{"command":"old-child-fixture"}}}
    })));
    let (masked, report) = inspect(root, &layers, &env, &project, &record);
    assert!(matches!(report.status, Status::Reused));
    assert!(masked.env_changes);
    assert_eq!(
        fixture_gate(&masked.config).configured_verdict_fixture("family__inspect", &json!({})),
        Some(Deny)
    );

    let fresh = reapprove(root, &layers, &empty, &project, &record);
    let (accepted, report) = inspect(root, &layers, &empty, &project, &fresh);
    assert!(matches!(report.status, Status::Reused));
    assert_eq!(
        fixture_gate(&accepted.config).configured_verdict_fixture("family__inspect", &json!({})),
        Some(Deny)
    );
}

#[test]
fn r19_default_live_tool_membership_is_positive_and_explicit_default_is_equivalent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut layers = Layers::default();
    let project = json!({"tools":{"read":{"enabled":true}}});
    let masked = Environment::from_fields(fields(json!({"tools":{"read":{"enabled":false}}})));
    let empty = Environment::default();
    let dormant = approve(root, &layers, &masked, &project);
    let (config, report) = inspect(root, &layers, &masked, &project, &dormant);
    assert!(matches!(report.status, Status::Reused));
    assert!(!config.config.tools.read.enabled);
    let live = approve(root, &layers, &empty, &project);
    let (pending_config, pending) = inspect(root, &layers, &empty, &project, &dormant);
    let changed = matches!(pending.status, Status::Pending(_))
        && pending.withheld.contains(&TrustPart::Tools);
    assert!(
        pending_config.config.tools.read.enabled,
        "trusted default remains independently active"
    );
    layers.user = fields(json!({"tools":{"read":{"enabled":true},"ls":{"max_entries":15}}}));
    assert!(matches!(
        inspect(root, &layers, &empty, &project, &live).1.status,
        Status::Reused
    ));
    assert!(changed);
}

#[test]
fn r19_server_roots_are_typed_and_literal_star_is_a_declaration() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let empty = Environment::default();
    let mut layers = Layers {
        user: fields(json!({
            "tools":{"mcp":{"enabled":false}},
            "mcp":{"servers":{"description":{"command":"unrelated-first"}}}
        })),
        ..Layers::default()
    };
    let tool = json!({"tools":{"mcp":{"description":"stored as a dormant tool description"}}});
    let record = approve(root, &layers, &empty, &tool);
    layers.user.get_mut("mcp").unwrap()["servers"]["description"]["command"] =
        json!("unrelated-second");
    let disjoint = matches!(
        inspect(root, &layers, &empty, &tool, &record).1.status,
        Status::Reused
    );

    let mcp = json!({"mcp":{"servers":{"*":{"command":"literal-fixture"}}}});
    let env = |command| {
        Environment::from_fields(fields(json!({
            "mcp":{"servers":{"*":{"command":command}}}
        })))
    };
    let a = env("literal-first");
    let b = env("literal-second");
    let record = approve(root, &layers, &a, &mcp);
    let (before, _) = inspect(root, &layers, &a, &mcp, &record);
    assert_eq!(
        fixture_gate(&before.config).configured_verdict_fixture("*__inspect", &json!({})),
        Some(kage_core::permissions::PermissionAction::Ask)
    );
    let changed = matches!(
        inspect(root, &layers, &b, &mcp, &record).1.status,
        Status::Pending(_)
    );
    assert_eq!((disjoint, changed), (true, true));
}

#[test]
fn r19_scoped_server_receipt_tags_resource_state_and_aliases_without_absorbing_other_server() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let mut cases = vec![];
    for project in [
        json!({"permissions":{"mcp":{"named":"deny"}}}),
        json!({"permissions":{"mcp":{"*":"deny"}}}),
        json!({"mcp":{"servers":{"named":{"command":"project-fixture"}}}}),
    ] {
        let mut layers = Layers {
            user: fields(json!({
                "tools":{(RESOURCE_TOOL):{"enabled":false}},
                "mcp":{"servers":{"named":{"command":"named-fixture"},"other":{"command":"other-first"}}}
            })),
            ..Layers::default()
        };
        let off = approve(root, &layers, &env, &project);
        layers.user.get_mut("tools").unwrap()["rename"] = json!({(RESOURCE_TOOL):"catalogue"});
        assert!(matches!(
            inspect(root, &layers, &env, &project, &off).1.status,
            Status::Reused
        ));
        layers.user.get_mut("tools").unwrap()[RESOURCE_TOOL]["enabled"] = json!(true);
        let enabled = matches!(
            inspect(root, &layers, &env, &project, &off).1.status,
            Status::Pending(_)
        );
        let on = approve(root, &layers, &env, &project);
        if project["permissions"]["mcp"].get("*").is_none() {
            layers.user.get_mut("mcp").unwrap()["servers"]["other"]["command"] =
                json!("other-second");
            assert!(matches!(
                inspect(root, &layers, &env, &project, &on).1.status,
                Status::Reused
            ));
        }
        layers.user.get_mut("tools").unwrap()["rename"] = json!({(RESOURCE_TOOL):"resource-view"});
        let aliased = matches!(
            inspect(root, &layers, &env, &project, &on).1.status,
            Status::Pending(_)
        );
        let renamed = approve(root, &layers, &env, &project);
        layers.user.get_mut("tools").unwrap()[RESOURCE_TOOL]["description"] =
            json!("resource override");
        let control = matches!(
            inspect(root, &layers, &env, &project, &renamed).1.status,
            Status::Pending(_)
        );
        cases.push((enabled, aliased, control));
    }
    assert_eq!(cases, vec![(true, true, true); 3]);
}

#[test]
fn r19_explicit_directory_clear_checks_only_an_effective_applicable_writer_advertisement() {
    use kage_core::permissions::PermissionAction::Allow;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut layers = Layers {
        user: fields(json!({
            "tools":{"rename":{"read":"viewer","write":"viewer"}},
            "permissions":{"extra_dirs":[root.join("not-read")],"tools":{"write":{"deny":["*fixture*"]}}}
        })),
        ..Layers::default()
    };
    let project = json!({"permissions":{"extra_dirs":[]}});
    let plain = Environment::default();
    let before = layers.resolve(&plain, &[], &[]).unwrap().config;
    let registry = kage_tools::configured_registry(&before.tools, &before.shell);
    assert_eq!(registry.get("viewer").unwrap().name(), "write");
    assert_eq!(registry.renames()["read"], "viewer");
    assert_eq!(
        fixture_gate(&before).configured_verdict_fixture("viewer", &json!({"path":"unprobed"})),
        Some(Allow)
    );
    let original = matches!(
        alias_review_at(root, &layers, project.clone()),
        Err(Error::ProjectRename)
    );

    let masked = Environment::from_fields(fields(json!({
        "permissions":{"extra_dirs":[root.join("not-read")]}
    })));
    let (unchanged, report) = query(root, &layers, &masked, &project, None, Decision::Inspect);
    assert!(matches!(report.status, Status::Pending(_)));
    let baseline_changed = unchanged.env_changes;
    layers.user.get_mut("permissions").unwrap()["extra_dirs"] = json!([]);
    assert!(alias_review_at(root, &layers, project.clone()).is_ok());
    layers.user.get_mut("permissions").unwrap()["extra_dirs"] = json!([root.join("not-read")]);
    layers.user.get_mut("permissions").unwrap()["tools"]["write"]["default"] = json!("allow");
    assert!(alias_review_at(root, &layers, project).is_ok());
    assert_eq!((original, baseline_changed), (true, true));
}

#[test]
fn r20_ignored_native_aliases_do_not_connect_tools_or_seed_unrelated_guards() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({"tools":{"rename":{"shell":""}}})),
        ..Layers::default()
    };
    let empty = json!({"tools":{"rename":{"read":""}}});
    let self_alias = json!({"tools":{"rename":{"read":"read"}}});
    let current = approve(root, &layers, &env, &empty);
    layers
        .user
        .insert("shell".into(), json!({"program":"inert-change"}));
    let ignored = matches!(
        inspect(root, &layers, &env, &empty, &current).1.status,
        Status::Reused
    );
    assert!(matches!(
        inspect(root, &layers, &env, &self_alias, &current).1.status,
        Status::Pending(_)
    ));

    layers.user.get_mut("tools").unwrap()["rename"] = json!({"shell":"read"});
    let cfg = layers.resolve(&env, &[], &[]).unwrap().config;
    let registry = kage_tools::configured_registry(&cfg.tools, &cfg.shell);
    assert_eq!(registry.get("read").unwrap().name(), "read");
    assert_eq!(registry.alias_map()["read"], "shell");
    let no_seed = alias_review_at(root, &layers, self_alias).is_ok();

    layers.user = fields(json!({
        "tools":{"rename":{(RESOURCE_TOOL):"","read":""}},
        "mcp":{"servers":{"named":{"command":"never-run-fixture"}}}
    }));
    let project = json!({"permissions":{"mcp":{"named":"deny"}}});
    let resource = approve(root, &layers, &env, &project);
    let cfg = layers.resolve(&env, &[], &[]).unwrap().config;
    assert!(
        kage_tools::configured_registry(&cfg.tools, &cfg.shell)
            .renames()
            .is_empty()
    );
    layers.user.get_mut("tools").unwrap()["rename"] = json!({(RESOURCE_TOOL):"","grep":""});
    let resource_ignored = matches!(
        inspect(root, &layers, &env, &project, &resource).1.status,
        Status::Reused
    );
    assert_eq!((ignored, no_seed, resource_ignored), (true, true, true));
}

#[test]
fn r20_clear_checks_dispatch_through_disabled_writer_gate_and_binds_eligible_writers() {
    use kage_core::permissions::PermissionAction::Allow;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let project = json!({"permissions":{"extra_dirs":[]}});
    let mut layers = Layers {
        user: fields(json!({
            "tools":{"write":{"enabled":false},"edit":{"enabled":false},"rename":{"write":"shell"}},
            "permissions":{"extra_dirs":[root.join("not-read")],"tools":{"write":{"deny":["*fixture*"]}}}
        })),
        ..Layers::default()
    };
    let before = layers.resolve(&env, &[], &[]).unwrap().config;
    let registry = kage_tools::configured_registry(&before.tools, &before.shell);
    assert!(registry.get("write").is_none());
    assert_eq!(registry.get("shell").unwrap().name(), "shell");
    assert_eq!(registry.alias_map()["shell"], "write");
    assert_eq!(
        fixture_gate(&before).configured_verdict_fixture("shell", &json!({"path":"unprobed"})),
        Some(Allow)
    );
    let mismatch = matches!(
        alias_review_at(root, &layers, project.clone()),
        Err(Error::ProjectRename)
    );

    let masked = Environment::from_fields(fields(
        json!({"permissions":{"extra_dirs":[root.join("not-read")]}}),
    ));
    let (unchanged, report) = query(root, &layers, &masked, &project, None, Decision::Inspect);
    assert!(matches!(report.status, Status::Pending(_)));
    let counterfactual = unchanged.env_changes;
    layers.user.get_mut("tools").unwrap()["rename"] = json!({});
    let dormant = approve(root, &layers, &env, &project);
    layers.user.get_mut("tools").unwrap()["write"]["enabled"] = json!(true);
    let newly_enabled = matches!(
        inspect(root, &layers, &env, &project, &dormant).1.status,
        Status::Pending(_)
    );
    layers.user.get_mut("permissions").unwrap()["tools"]["write"]["default"] = json!("allow");
    let bypassed = approve(root, &layers, &env, &project);
    layers.user.get_mut("permissions").unwrap()["tools"]["write"]
        .as_object_mut()
        .unwrap()
        .remove("default");
    let newly_applicable = matches!(
        inspect(root, &layers, &env, &project, &bypassed).1.status,
        Status::Pending(_)
    );
    assert_eq!(
        (mismatch, counterfactual, newly_enabled, newly_applicable),
        (true, true, true, true)
    );
}

#[test]
fn r20_changed_builtin_and_mcp_targets_check_other_forward_advertisers_without_alias_change() {
    use kage_core::permissions::PermissionAction::Deny;

    let mut refused = vec![];
    for (target, change, same, dispatch) in [
        (
            "shell",
            json!({"shell":{"program":"changed-inert"}}),
            json!({"shell":{"program":"original-inert"}}),
            Some("shell"),
        ),
        (
            "shell",
            json!({"tools":{"shell":{"timeout_ms":5678}}}),
            json!({"tools":{"shell":{"timeout_ms":1234}}}),
            Some("shell"),
        ),
        (
            "server__inspect",
            json!({"mcp":{"servers":{"server":{"command":"changed-inert"}}}}),
            json!({"mcp":{"servers":{"server":{"command":"original-inert"}}}}),
            None,
        ),
    ] {
        let mut layers = Layers {
            user: fields(json!({
                "tools":{"rename":{"read":"viewer",(target):"viewer"},"shell":{"timeout_ms":1234}},
                "shell":{"program":"original-inert"},
                "mcp":{"servers":{"server":{"command":"original-inert"}}},
                "permissions":{"tools":{(target):{"default":"deny"}}}
            })),
            ..Layers::default()
        };
        let cfg = layers
            .resolve(&Environment::default(), &[], &[])
            .unwrap()
            .config;
        let registry = kage_tools::configured_registry(&cfg.tools, &cfg.shell);
        assert_eq!(registry.renames()["read"], "viewer");
        assert_eq!(registry.get("viewer").map(|tool| tool.name()), dispatch);
        assert_eq!(
            fixture_gate(&cfg).configured_verdict_fixture("viewer", &json!({})),
            Some(Deny)
        );
        assert!(alias_review(&layers, same).is_ok());
        assert!(alias_review(&layers, json!({"tools":{"ls":{"max_entries":16}}})).is_ok());
        refused.push(matches!(
            alias_review(&layers, change),
            Err(Error::ProjectRename)
        ));

        if target == "shell" {
            layers.user.get_mut("tools").unwrap()["shell"]["enabled"] = json!(false);
            assert!(alias_review(&layers, json!({"shell":{"program":"manual-only"}})).is_ok());
        } else {
            layers.user.get_mut("mcp").unwrap()["servers"]["server"]["disabled_tools"] =
                json!(["inspect"]);
            assert!(
                alias_review(
                    &layers,
                    json!({"mcp":{"servers":{"server":{"command":"disabled-exact-control"}}}})
                )
                .is_ok()
            );
        }
    }
    assert_eq!(refused, vec![true; 3]);
}

#[test]
fn r20_ignored_override_that_retires_native_advertisement_still_binds_its_real_tool() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let mut layers = Layers {
        user: fields(json!({"tools":{"rename":{"shell":"unretired"}}})),
        ..Layers::default()
    };
    let project = json!({"tools":{"rename":{"shell":""}}});
    let record = approve(root, &layers, &env, &project);
    let (admitted, _) = inspect(root, &layers, &env, &project, &record);
    let registry = kage_tools::configured_registry(&admitted.config.tools, &admitted.config.shell);
    assert!(!registry.renames().contains_key("shell"));
    assert!(registry.get("unretired").is_none());
    assert_eq!(registry.get("shell").unwrap().name(), "shell");
    layers
        .user
        .insert("shell".into(), json!({"program":"never-run-fixture"}));
    assert!(matches!(
        inspect(root, &layers, &env, &project, &record).1.status,
        Status::Pending(_)
    ));
}

#[test]
fn r21_directory_clear_checks_only_canonical_writer_paths_including_possible_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let project = json!({"permissions":{"extra_dirs":[]}});
    let mut refused = vec![];
    for (source, request, extra, known) in [
        ("send_message", "send_message", json!({}), true),
        (
            "generate_image",
            "generate_image",
            json!({"generate_image":{"model":"fixture","base_url":"https://fixture.invalid"}}),
            true,
        ),
        (
            "generate_music",
            "generate_music",
            json!({"generate_music":{"model":"fixture","base_url":"https://fixture.invalid","api_key_env":"NEVER_READ_FIXTURE"}}),
            false,
        ),
        ("server__inspect", "server__inspect", json!({}), false),
        ("read", "viewer", json!({"rename":{"read":"viewer"}}), true),
    ] {
        let mut tools = fields(extra);
        let rename = tools
            .entry("rename")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .unwrap();
        rename.insert("write".into(), json!(request));
        tools.insert("write".into(), json!({"enabled":false}));
        tools.insert("edit".into(), json!({"enabled":false}));
        let mut layers = Layers {
            user: fields(json!({
                "tools":tools,"mcp":{"servers":{"server":{"command":"never-run-fixture"}}},
                "permissions":{"extra_dirs":[root.join("unprobed")],"tools":{"write":{"deny":["*fixture*"]}}}
            })),
            ..Layers::default()
        };
        let cfg = layers.resolve(&env, &[], &[]).unwrap().config;
        let registry = kage_tools::configured_registry(&cfg.tools, &cfg.shell);
        assert!(registry.get(request).is_none());
        assert_eq!(registry.alias_map()[request], "write");
        assert_eq!(
            fixture_gate(&cfg).configured_verdict_fixture(request, &json!({"path":"unprobed"})),
            Some(kage_core::permissions::PermissionAction::Allow)
        );
        let result = alias_review_at(root, &layers, project.clone());
        refused.push(if known {
            matches!(result, Err(Error::ProjectRename))
        } else {
            matches!(result, Err(Error::ProjectAuthority))
        });
        let tool = layers
            .user
            .get_mut("tools")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .entry(source.to_owned())
            .or_insert_with(|| json!({}));
        tool["enabled"] = json!(false);
        assert!(alias_review_at(root, &layers, project.clone()).is_ok());
    }
    let layers = Layers {
        user: fields(json!({
            "tools":{"rename":{"read":"write"}},
            "permissions":{"extra_dirs":[root.join("unprobed")],"tools":{"write":{"deny":["*fixture*"]}}}
        })),
        ..Layers::default()
    };
    let cfg = layers.resolve(&env, &[], &[]).unwrap().config;
    let registry = kage_tools::configured_registry(&cfg.tools, &cfg.shell);
    assert_eq!(registry.get("write").unwrap().name(), "write");
    assert_eq!(registry.alias_map()["write"], "read");
    let unrelated = alias_review_at(root, &layers, project).is_ok();
    assert_eq!((refused, unrelated), (vec![true; 5], true));
}

#[test]
fn r21_safe_delegation_inputs_check_affected_paths_without_registration_change() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut observed = vec![];
    for (name, rename, agents, mask) in [
        (
            "agent",
            json!({"agent":"viewer","read":"viewer"}),
            json!({"max_turns":3}),
            json!({"max_turns":0}),
        ),
        (
            "swarm",
            json!({"read":"viewer","swarm":"viewer"}),
            json!({"swarm_max_items":4}),
            json!({"swarm_max_items":32}),
        ),
    ] {
        let mut layers = Layers {
            user: fields(json!({
                "tools":{"rename":rename},
                "permissions":{"tools":{"read":{"default":"deny"},"swarm":{"default":"deny"}}}
            })),
            ..Layers::default()
        };
        let cfg = layers
            .resolve(&Environment::default(), &[], &[])
            .unwrap()
            .config;
        let registry = kage_tools::configured_registry(&cfg.tools, &cfg.shell);
        assert_eq!(registry.renames()[name], "viewer");
        assert_eq!(
            registry.get("viewer").map(|tool| tool.name()),
            (name == "agent").then_some("read")
        );
        assert_eq!(
            fixture_gate(&cfg).configured_verdict_fixture("viewer", &json!({})),
            Some(kage_core::permissions::PermissionAction::Deny)
        );

        let project = json!({"agents":agents});
        observed.push(matches!(
            alias_review_at(root, &layers, project.clone()),
            Err(Error::ProjectRename)
        ));
        let env = Environment::from_fields(fields(json!({"agents":mask})));
        let (masked, report) = query(root, &layers, &env, &project, None, Decision::Inspect);
        assert!(matches!(report.status, Status::Covered));
        observed.push(masked.env_changes);
        if name == "agent" {
            assert!(
                alias_review_at(root, &layers, json!({"agents":{"swarm_max_items":4}})).is_ok()
            );
        }
        assert!(alias_review_at(root, &layers, json!({"ui":{"mouse":false}})).is_ok());
        layers.user.get_mut("tools").unwrap()[name] = json!({"enabled":false});
        let disabled = if name == "agent" {
            json!({"agents":{"max_turns":3,"swarm_max_items":4}})
        } else {
            project.clone()
        };
        assert!(alias_review_at(root, &layers, disabled).is_ok());
        layers.user.get_mut("tools").unwrap()[name]["enabled"] = json!(true);
        layers.user.insert("agents".into(), json!({"max_depth":0}));
        assert!(alias_review_at(root, &layers, project).is_ok());
    }
    assert_eq!(observed, vec![true; 4]);
}

#[test]
fn safe_delegation_inputs_check_only_affected_configured_routes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (name, reverse) in [("agent", "read"), ("swarm", "swarm")] {
        let mut layers = Layers {
            user: fields(json!({
                "tools":{"rename":{(name):"viewer","read":"viewer"}},
                "permissions":{"tools":{"read":{"default":"deny"},"swarm":{"default":"deny"}}},
                "agents":{"thinking":"medium"},
                "ui":{"thinking_level":"low"}
            })),
            ..Layers::default()
        };
        let cfg = layers.resolve(&env, &[], &[]).unwrap().config;
        let registry = kage_tools::configured_registry(&cfg.tools, &cfg.shell);
        assert_eq!(registry.renames()[name], "viewer");
        assert_eq!(registry.alias_map()["viewer"], reverse);
        assert_eq!(
            registry.get("viewer").map(|tool| tool.name()),
            (reverse == "read").then_some("read")
        );
        assert_eq!(
            fixture_gate(&cfg).configured_verdict_fixture("viewer", &json!({})),
            Some(kage_core::permissions::PermissionAction::Deny)
        );
        assert!(matches!(
            alias_review_at(root, &layers, json!({"agents":{"max_turns":3}})),
            Err(Error::ProjectRename)
        ));

        let retries = cfg.loop_settings.max_provider_retries;
        let reserve = cfg.loop_settings.compaction_reserve_tokens;
        for (key, changed, original) in [
            ("max_provider_retries", 0, retries),
            ("compaction_reserve_tokens", 1024, reserve),
        ] {
            assert_ne!(changed, original);
            let project = json!({"loop":{(key):changed}});
            let refused = match alias_review_at(root, &layers, project.clone()) {
                Err(Error::ProjectRename) => true,
                Ok((settings, report)) => {
                    assert!(matches!(report.status, Status::Covered));
                    let loop_settings =
                        serde_json::to_value(settings.config.loop_settings).unwrap();
                    assert_eq!(loop_settings[key], json!(changed));
                    false
                }
                Err(error) => panic!("unexpected review error: {error}"),
            };
            observed.push((name, key, refused));
            expected.push((name, key, true));

            let masked = Environment::from_fields(fields(json!({"loop":{(key):original}})));
            let (settings, report) =
                query(root, &layers, &masked, &project, None, Decision::Inspect);
            assert!(matches!(report.status, Status::Covered));
            assert!(settings.env_changes);
            let loop_settings = serde_json::to_value(settings.config.loop_settings).unwrap();
            assert_eq!(loop_settings[key], json!(original));
            assert!(alias_review_at(root, &layers, json!({"loop":{(key):original}})).is_ok());
        }
        let thinking = json!({"ui":{"thinking_level":"high"}});
        assert!(alias_review_at(root, &layers, thinking.clone()).is_ok());
        layers.user.get_mut("agents").unwrap()["thinking"] = json!("inherit");
        let refused = match alias_review_at(root, &layers, thinking.clone()) {
            Err(Error::ProjectRename) => true,
            Ok((settings, report)) => {
                assert!(matches!(report.status, Status::Covered));
                assert_eq!(settings.config.ui.thinking_level.as_deref(), Some("high"));
                false
            }
            Err(error) => panic!("unexpected review error: {error}"),
        };
        observed.push((name, "thinking_level", refused));
        expected.push((name, "thinking_level", true));
        let masked = Environment::from_fields(fields(json!({"ui":{"thinking_level":"low"}})));
        let (settings, report) = query(root, &layers, &masked, &thinking, None, Decision::Inspect);
        assert!(matches!(report.status, Status::Covered));
        assert!(settings.env_changes);
        assert_eq!(settings.config.ui.thinking_level.as_deref(), Some("low"));

        let changed = json!({"loop":{"max_provider_retries":0}});
        assert!(alias_review_at(root, &layers, json!({"ui":{"mouse":false}})).is_ok());
        layers.user.get_mut("tools").unwrap()[name] = json!({"enabled":false});
        for change in [changed.clone(), thinking.clone()] {
            assert!(alias_review_at(root, &layers, change).is_ok());
        }
        layers.user.get_mut("tools").unwrap()[name]["enabled"] = json!(true);
        layers.user.get_mut("agents").unwrap()["max_depth"] = json!(0);
        for change in [changed.clone(), thinking.clone()] {
            assert!(alias_review_at(root, &layers, change).is_ok());
        }
        layers.user.get_mut("agents").unwrap()["max_depth"] = json!(cfg.agents.max_depth);
        layers.user.remove("tools");
        for change in [changed, thinking] {
            assert!(alias_review_at(root, &layers, change).is_ok());
        }
    }
    assert_eq!(observed, expected);
}

fn nonterminal_resource_layers() -> Layers {
    Layers {
        user: fields(json!({
            "tools":{"rename":{"read":RESOURCE_TOOL}},
            "mcp":{"servers":{
                "named":{"command":"named-fixture"},
                "other":{"command":"other-fixture"}
            }}
        })),
        ..Layers::default()
    }
}

#[test]
fn project_resource_policy_checks_nonterminal_resource_in_prior_and_standing_reviews() {
    use kage_core::permissions::PermissionAction::{Ask, Deny};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let layers = nonterminal_resource_layers();
    let mut observed = Vec::new();
    for (server, input) in [
        ("named", json!({"server":"named"})),
        (ANY_SERVER, json!({})),
    ] {
        let project = json!({"permissions":{"mcp":{(server):"deny"}}});
        let mut cfg = layers.resolve(&env, &[], &[]).unwrap().config;
        cfg.permissions.mcp.insert(server.into(), Deny);
        let registry = kage_tools::configured_registry(&cfg.tools, &cfg.shell);
        assert_eq!(registry.get(RESOURCE_TOOL).unwrap().name(), "read");
        assert_eq!(
            canonical_tool(&registry.alias_map(), RESOURCE_TOOL, |_| {}),
            Some("read")
        );
        assert!(Routes::new(&cfg).available(RESOURCE_TOOL));
        assert_eq!(
            fixture_gate(&cfg).configured_verdict_fixture(RESOURCE_TOOL, &input),
            Some(Ask)
        );
        cfg.tools.rename.clear();
        assert_eq!(
            fixture_gate(&cfg).configured_verdict_fixture(RESOURCE_TOOL, &input),
            Some(Deny)
        );

        let mut plain = nonterminal_resource_layers();
        plain.user.remove("tools");
        let record = approve(root, &plain, &env, &project);
        assert!(matches!(
            inspect(root, &plain, &env, &project, &record).1.status,
            Status::Reused
        ));
        let review = |layers: &Layers, stored| {
            Review {
                workdir: root,
                revision: [0; 32],
                project: fields(project.clone()),
                files: Files::new(),
                stored,
                decision: Decision::Inspect,
            }
            .resolve(layers, &env, &[], &[], &facts)
        };
        let mut standing = nonterminal_resource_layers();
        standing.user.insert(
            "trust".into(),
            json!({"parts":{(root.to_string_lossy()):["permissions"]}}),
        );
        assert!(matches!(
            review(&plain, None).unwrap().1.status,
            Status::Pending(_)
        ));
        for (condition, result) in [
            ("fresh", review(&layers, None)),
            ("prior", review(&layers, Some(&record))),
            ("standing", review(&standing, None)),
        ] {
            let refused = match result {
                Err(Error::ProjectAuthority) => true,
                Err(error) => panic!("unexpected review error: {error}"),
                Ok((_, report)) => {
                    assert!(matches!(
                        (condition, report.status),
                        ("fresh" | "prior", Status::Pending(_)) | ("standing", Status::Covered)
                    ));
                    false
                }
            };
            observed.push((server, condition, refused));
        }
    }
    assert_eq!(observed.len(), 6);
    assert!(
        observed.iter().all(|(_, _, refused)| *refused),
        "{observed:?}"
    );
}

#[test]
fn named_resource_rules_still_apply_to_lookups_without_a_matching_server() {
    let mut layers = nonterminal_resource_layers();
    layers.user.get_mut("mcp").unwrap()["servers"]["named"]["disabled"] = json!(true);
    for server in ["named", "absent"] {
        for action in ["allow", "ask", "deny"] {
            let project = json!({"permissions":{"mcp":{(server):action}}});
            assert!(
                matches!(
                    alias_review(&layers, project.clone()),
                    Err(Error::ProjectAuthority)
                ),
                "{server} {action}"
            );
            let mut off = nonterminal_resource_layers();
            off.user.get_mut("tools").unwrap()[RESOURCE_TOOL] = json!({"enabled":false});
            assert!(alias_review(&off, project.clone()).is_ok());
            off.user.remove("mcp");
            off.user.get_mut("tools").unwrap()[RESOURCE_TOOL]["enabled"] = json!(true);
            assert!(alias_review(&off, project.clone()).is_ok());
            off.user.remove("tools");
            assert!(alias_review(&off, project).is_ok());
        }
    }
}

#[test]
fn project_resource_policy_leaves_unaffected_or_disabled_dispatch_alone() {
    let mut layers = nonterminal_resource_layers();
    let named = json!({"permissions":{"mcp":{"named":"deny"}}});
    let wildcard = json!({"permissions":{"mcp":{"*":"deny"}}});
    let declared = json!({"mcp":{"servers":{"named":{"command":"new-fixture"}}}});
    assert!(matches!(
        alias_review(&layers, declared.clone()),
        Err(Error::ProjectAuthority)
    ));
    assert!(matches!(
        alias_review(&layers, json!({"permissions":{"mcp":{"unrelated":"deny"}}})),
        Err(Error::ProjectAuthority)
    ));

    layers.user.get_mut("mcp").unwrap()["servers"]["named"]["disabled"] = json!(true);
    assert!(matches!(
        alias_review(&layers, named.clone()),
        Err(Error::ProjectAuthority)
    ));
    layers.user.get_mut("mcp").unwrap()["servers"]["other"]["disabled"] = json!(true);
    assert!(alias_review(&layers, named.clone()).is_ok());
    assert!(alias_review(&layers, wildcard.clone()).is_ok());
    layers.user.remove("mcp");
    assert!(alias_review(&layers, wildcard.clone()).is_ok());

    let mut layers = nonterminal_resource_layers();
    layers.user.get_mut("tools").unwrap()[RESOURCE_TOOL] = json!({"enabled":false});
    for project in [named.clone(), wildcard.clone(), declared] {
        assert!(alias_review(&layers, project).is_ok());
    }
    layers.user.get_mut("tools").unwrap()["rename"] = json!({(RESOURCE_TOOL):"read"});
    assert!(matches!(
        alias_review(&layers, wildcard),
        Err(Error::ProjectRename)
    ));

    let mut layers = nonterminal_resource_layers();
    layers.user.get_mut("tools").unwrap()["rename"] = json!({(RESOURCE_TOOL):"catalogue"});
    assert!(alias_review(&layers, named).is_ok());
}

fn configured_list_policy_layers() -> Layers {
    Layers {
        user: fields(json!({
            "mcp":{"servers":{
                "seed":{"command":"seed-fixture"},
                "standby":{"command":"standby-fixture","disabled":true}
            }},
            "permissions":{"mcp":{"seed":"deny","standby":"deny","new-peer":"deny"}}
        })),
        ..Layers::default()
    }
}

fn change_list_peer(layers: &mut Layers, change: &str) {
    let servers = &mut layers.user.get_mut("mcp").unwrap()["servers"];
    if change == "enable" {
        servers["standby"]["disabled"] = json!(false);
    } else {
        assert_eq!(change, "add");
        servers["new-peer"] = json!({"command":"added-fixture"});
    }
}

#[test]
fn project_review_resource_list_tracks_each_eligible_peer_under_wildcard_consent() {
    use kage_core::permissions::PermissionAction::{Allow, Ask, Deny};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    let project = json!({"permissions":{"mcp":{"*":"allow"}}});
    let mut observed = Vec::new();
    for change in ["enable", "add"] {
        let mut layers = configured_list_policy_layers();
        let record = approve(root, &layers, &env, &project);
        let (before, report) = inspect(root, &layers, &env, &project, &record);
        assert!(matches!(report.status, Status::Reused));
        assert!(Routes::new(&before.config).available(RESOURCE_TOOL));
        let gate = fixture_gate(&before.config);
        assert_eq!(
            gate.configured_verdict_fixture(RESOURCE_TOOL, &json!({})),
            Some(Allow)
        );
        assert_eq!(
            gate.configured_verdict_fixture(RESOURCE_TOOL, &json!({"server":"seed"})),
            Some(Deny)
        );

        change_list_peer(&mut layers, change);
        let (settings, report) = inspect(root, &layers, &env, &project, &record);
        assert!(Routes::new(&settings.config).available(RESOURCE_TOOL));
        assert_eq!(enabled_servers(&settings.config.mcp).count(), 2);
        observed.push((
            change,
            matches!(report.status, Status::Pending(_)),
            report.withheld.contains(&TrustPart::Permissions),
            fixture_gate(&settings.config).configured_verdict_fixture(RESOURCE_TOOL, &json!({})),
        ));

        let fresh = approve(root, &layers, &env, &project);
        let (settings, report) = inspect(root, &layers, &env, &project, &fresh);
        assert!(matches!(report.status, Status::Reused));
        let gate = fixture_gate(&settings.config);
        assert_eq!(
            gate.configured_verdict_fixture(RESOURCE_TOOL, &json!({})),
            Some(Allow)
        );
        let name = if change == "enable" {
            "standby"
        } else {
            "new-peer"
        };
        assert_eq!(
            gate.configured_verdict_fixture(RESOURCE_TOOL, &json!({"server":name})),
            Some(Deny)
        );
    }
    assert_eq!(
        observed,
        ["enable", "add"].map(|change| (change, true, true, Some(Ask)))
    );
}

#[test]
fn named_resource_review_tracks_the_possible_unavailable_server_listing() {
    use kage_core::permissions::PermissionAction::{Allow, Deny};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    for server in ["seed", "absent"] {
        let project = json!({"permissions":{"mcp":{(server):"allow"}}});
        for change in ["enable", "add"] {
            let mut layers = configured_list_policy_layers();
            layers.user.get_mut("permissions").unwrap()["mcp"][server] = json!("deny");
            let record = approve(root, &layers, &env, &project);
            let (settings, report) = inspect(root, &layers, &env, &project, &record);
            assert!(matches!(report.status, Status::Reused));
            let input = json!({"server":server});
            assert_eq!(
                fixture_gate(&settings.config).configured_verdict_fixture(RESOURCE_TOOL, &input),
                Some(Allow)
            );
            change_list_peer(&mut layers, change);
            let (settings, report) = inspect(root, &layers, &env, &project, &record);
            assert!(
                matches!(report.status, Status::Pending(_)),
                "{server} {change}"
            );
            assert!(report.withheld.contains(&TrustPart::Permissions));
            assert_eq!(
                fixture_gate(&settings.config).configured_verdict_fixture(RESOURCE_TOOL, &input),
                Some(Deny)
            );
        }
    }
}

#[test]
fn resource_review_does_not_import_disabled_listings_or_peer_details() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    for id in ["seed", "*"] {
        let project = json!({"permissions":{"mcp":{(id):"allow"}}});
        for change in ["enable", "add"] {
            let mut layers = configured_list_policy_layers();
            layers
                .user
                .insert("tools".into(), json!({(RESOURCE_TOOL):{"enabled":false}}));
            let record = approve(root, &layers, &env, &project);
            change_list_peer(&mut layers, change);
            assert!(matches!(
                inspect(root, &layers, &env, &project, &record).1.status,
                Status::Reused
            ));
        }
        let mut layers = configured_list_policy_layers();
        change_list_peer(&mut layers, "enable");
        let record = approve(root, &layers, &env, &project);
        layers.user.get_mut("mcp").unwrap()["servers"]["standby"]["command"] =
            json!("other-fixture");
        assert!(matches!(
            inspect(root, &layers, &env, &project, &record).1.status,
            Status::Reused
        ));
    }
}

#[test]
fn inherited_model_changes_check_only_affected_delegation_routes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let project = json!({"provider":{"default_model":"openai/child"}});
    for name in ["agent", "swarm"] {
        let mut layers = Layers {
            user: fields(json!({
                "provider":{"default_model":"anthropic/host"},
                "tools":{"rename":{"read":name}},
                "agents":{"model":"inherit","max_depth":1}
            })),
            ..Layers::default()
        };
        assert!(matches!(
            alias_review_at(root, &layers, project.clone()),
            Err(Error::ProjectRename)
        ));
        let equivalent = json!({"provider":{"default_model":"anthropic:host"}});
        assert!(alias_review_at(root, &layers, equivalent).is_ok());
        let mask = Environment::from_fields(fields(
            json!({"provider":{"default_model":"anthropic/host"}}),
        ));
        let (settings, report) = query(root, &layers, &mask, &project, None, Decision::Inspect);
        assert!(matches!(report.status, Status::Covered));
        assert!(settings.env_changes);
        layers.user.get_mut("agents").unwrap()["model"] = json!("openai/pin");
        assert!(alias_review_at(root, &layers, project.clone()).is_ok());
        layers.user.get_mut("agents").unwrap()["model"] = json!("inherit");
        layers.user.get_mut("tools").unwrap()[name] = json!({"enabled":false});
        assert!(alias_review_at(root, &layers, project.clone()).is_ok());
        layers.user.remove("tools");
        assert!(alias_review_at(root, &layers, project.clone()).is_ok());
    }
}

#[test]
fn resource_policy_exceptions_include_unavailable_named_lookups() {
    use kage_core::permissions::PermissionAction::{Allow, Ask, Deny};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let env = Environment::default();
    for project in [
        json!({"permissions":{"tools":{(RESOURCE_TOOL):{"default":"allow"}}}}),
        json!({"permissions":{"mcp":{"*":"allow"}}}),
    ] {
        for server in ["absent", "standby"] {
            let input = json!({"server":server});
            let mut layers = configured_list_policy_layers();
            layers.user.get_mut("permissions").unwrap()["mcp"][server] = json!("deny");
            let record = approve(root, &layers, &env, &project);
            let (before, report) = inspect(root, &layers, &env, &project, &record);
            assert!(matches!(report.status, Status::Reused));
            assert_eq!(
                fixture_gate(&before.config).configured_verdict_fixture(RESOURCE_TOOL, &input),
                Some(Deny)
            );
            layers.user.get_mut("permissions").unwrap()["mcp"]
                .as_object_mut()
                .unwrap()
                .remove(server);
            let (pending, report) = inspect(root, &layers, &env, &project, &record);
            assert!(matches!(report.status, Status::Pending(_)));
            assert_eq!(
                fixture_gate(&pending.config).configured_verdict_fixture(RESOURCE_TOOL, &input),
                Some(Ask)
            );
            let fresh = approve(root, &layers, &env, &project);
            let (after, report) = inspect(root, &layers, &env, &project, &fresh);
            assert!(matches!(report.status, Status::Reused));
            assert_eq!(
                fixture_gate(&after.config).configured_verdict_fixture(RESOURCE_TOOL, &input),
                Some(Allow)
            );
            let wildcard = project["permissions"]["mcp"].is_object();
            let equal = if wildcard { "allow" } else { "ask" };
            layers.user.get_mut("permissions").unwrap()["mcp"][server] = json!(equal);
            let (_, report) = inspect(root, &layers, &env, &project, &fresh);
            if wildcard {
                assert!(matches!(report.status, Status::Pending(_)));
                let masked = approve(root, &layers, &env, &project);
                layers.user.get_mut("permissions").unwrap()["mcp"][server] = json!("ask");
                assert!(matches!(
                    inspect(root, &layers, &env, &project, &masked).1.status,
                    Status::Reused
                ));
            } else {
                assert!(matches!(report.status, Status::Reused));
            }
            layers
                .user
                .insert("tools".into(), json!({(RESOURCE_TOOL):{"enabled":false}}));
            let disabled = approve(root, &layers, &env, &project);
            layers.user.get_mut("permissions").unwrap()["mcp"][server] = json!("deny");
            assert!(matches!(
                inspect(root, &layers, &env, &project, &disabled).1.status,
                Status::Reused
            ));
        }
    }
}
