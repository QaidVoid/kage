//! Tests for the registry schema, the layering checks and the
//! rehearsal lookups. Views and dispatch live with the rehearsal host
//! in kage-cli; everything here is registry mechanics.

use super::*;

fn arg(name: &str, kind: ArgKind) -> ArgSpec {
    ArgSpec {
        name: name.to_owned(),
        kind,
        values: Vec::new(),
        optional: false,
    }
}

fn command(name: &str, args: Vec<ArgSpec>) -> CommandDecl {
    CommandDecl {
        name: name.to_owned(),
        description: format!("the {name} command"),
        aliases: Vec::new(),
        args,
        availability: Availability::always(),
    }
}

fn binding(lhs: &str, rhs: RhsDecl) -> BindingDecl {
    BindingDecl {
        lhs: lhs.to_owned(),
        mode: Mode::Global,
        client: ClientScope::Both,
        rhs,
        availability: Availability::always(),
    }
}

fn package(owner: &str, bindings: Vec<BindingDecl>) -> PackageDeclarations {
    PackageDeclarations {
        owner: owner.to_owned(),
        commands: Vec::new(),
        bindings,
        observers: Vec::new(),
    }
}

fn merged(package: &PackageDeclarations) -> Registry {
    let mut registry = Registry::builtin();
    registry
        .merge_package(package, 1, DEFAULT_LEADER)
        .expect("the package checks");
    registry
}

#[test]
fn the_builtin_layer_carries_every_action() {
    let registry = Registry::builtin();
    for def in ACTIONS {
        let entry = registry.action(def.name).expect("every action is present");
        assert_eq!(entry.name, def.name);
        assert_eq!(entry.takes_arg, def.arg);
        assert_eq!(entry.provenance.layer, 0);
        assert_eq!(entry.provenance.owner, "builtin");
    }
}

#[test]
fn the_builtin_layer_carries_the_embedded_default_bindings() {
    let registry = Registry::builtin();
    let help = parse_keys("?", DEFAULT_LEADER).unwrap();
    let bound = registry
        .binding(Mode::Normal, Client::Terminal, &help)
        .expect("the embedded default for ? is present");
    assert_eq!(
        bound.rhs,
        RhsTarget::Action {
            name: "OpenHelp",
            count: None,
        }
    );
    assert_eq!(bound.provenance.layer, 0);
    assert_eq!(bound.provenance.owner, "builtin");
    assert!(
        registry.bindings_for(Client::Terminal).len() >= defaults::EMBEDDED_DEFAULTS.len(),
        "every embedded default is a binding of the built-in layer"
    );
}

#[test]
fn the_embedded_defaults_match_the_runtime_keymap() {
    use crate::{PluginRuntime, load_all};
    use kage_core::keymap::{OWNER_DEFAULTS, RhsData};
    use kage_core::sync::lock;

    let runtime = PluginRuntime::new().unwrap();
    let report = load_all(None, &runtime).unwrap();
    assert!(report.all_ok());
    let live = lock(&runtime.keymap()).to_data();
    let expected: Vec<(&str, &str, &str, Option<i64>)> = defaults::EMBEDDED_DEFAULTS
        .iter()
        .map(|row| (row.mode.as_str(), row.lhs, row.action, row.count))
        .collect();
    let actual: Vec<(String, String, String, Option<i64>)> = live
        .iter()
        .filter(|data| data.owner == OWNER_DEFAULTS)
        .map(|data| match &data.rhs {
            RhsData::Action { name, arg } => {
                (data.mode.clone(), data.lhs.clone(), name.clone(), *arg)
            }
            other => panic!("a default maps {other:?}; the table holds actions only"),
        })
        .collect();
    assert_eq!(expected.len(), actual.len());
    for (row, entry) in expected.iter().zip(actual.iter()) {
        assert_eq!(
            (row.0, row.1, row.2, row.3),
            (
                entry.0.as_str(),
                entry.1.as_str(),
                entry.2.as_str(),
                entry.3
            ),
            "the embedded table drifted from _defaults.lua"
        );
    }
}

#[test]
fn a_malformed_chord_is_refused() {
    let declarations = package("acme", vec![binding("<C-notakey>", RhsDecl::Nop)]);
    let error = Registry::builtin()
        .check_package(&declarations, DEFAULT_LEADER)
        .unwrap_err();
    let CheckError::MalformedChord { lhs, .. } = &error else {
        panic!("expected a malformed chord error, got {error}");
    };
    assert_eq!(lhs, "<C-notakey>");
    assert!(error.to_string().contains("<C-notakey>"));
}

#[test]
fn an_unknown_command_rhs_is_refused() {
    let declarations = package(
        "acme",
        vec![binding(
            "<C-g>",
            RhsDecl::Command("acme.missing".to_owned()),
        )],
    );
    assert_eq!(
        Registry::builtin().check_package(&declarations, DEFAULT_LEADER),
        Err(CheckError::UnknownCommand {
            id: "acme.missing".to_owned(),
        })
    );
}

#[test]
fn a_local_command_rhs_resolves_to_the_package() {
    let declarations = PackageDeclarations {
        owner: "acme".to_owned(),
        commands: vec![command("summarize", Vec::new())],
        bindings: vec![binding("<C-g>s", RhsDecl::Command("summarize".to_owned()))],
        observers: Vec::new(),
    };
    assert!(
        Registry::builtin()
            .check_package(&declarations, DEFAULT_LEADER)
            .is_ok()
    );
}

#[test]
fn an_unknown_action_rhs_is_refused() {
    let declarations = package(
        "acme",
        vec![binding(
            "<C-g>",
            RhsDecl::Action {
                name: "NoSuchAction".to_owned(),
                count: None,
            },
        )],
    );
    assert_eq!(
        Registry::builtin().check_package(&declarations, DEFAULT_LEADER),
        Err(CheckError::UnknownAction {
            name: "NoSuchAction".to_owned(),
        })
    );
}

#[test]
fn scroll_requires_a_count_and_other_actions_refuse_one() {
    let without = package(
        "acme",
        vec![binding(
            "<PageUp>",
            RhsDecl::Action {
                name: "Scroll".to_owned(),
                count: None,
            },
        )],
    );
    assert_eq!(
        Registry::builtin().check_package(&without, DEFAULT_LEADER),
        Err(CheckError::ActionCount { name: "Scroll" })
    );
    let with = package(
        "acme",
        vec![binding(
            "<C-o>",
            RhsDecl::Action {
                name: "ToggleFold".to_owned(),
                count: Some(3),
            },
        )],
    );
    assert_eq!(
        Registry::builtin().check_package(&with, DEFAULT_LEADER),
        Err(CheckError::ActionCount { name: "ToggleFold" })
    );
    let right = package(
        "acme",
        vec![binding(
            "<PageUp>",
            RhsDecl::Action {
                name: "Scroll".to_owned(),
                count: Some(-10),
            },
        )],
    );
    assert!(
        Registry::builtin()
            .check_package(&right, DEFAULT_LEADER)
            .is_ok()
    );
}

#[test]
fn a_choice_argument_without_values_is_refused() {
    let declarations = PackageDeclarations {
        owner: "acme".to_owned(),
        commands: vec![command(
            "pick",
            vec![ArgSpec {
                name: "style".to_owned(),
                kind: ArgKind::Choice,
                values: Vec::new(),
                optional: false,
            }],
        )],
        bindings: Vec::new(),
        observers: Vec::new(),
    };
    assert_eq!(
        Registry::builtin().check_package(&declarations, DEFAULT_LEADER),
        Err(CheckError::ChoiceWithoutValues {
            arg: "style".to_owned(),
        })
    );
}

#[test]
fn two_bindings_of_one_key_in_one_layer_are_refused_with_provenance() {
    let declarations = package(
        "acme",
        vec![
            binding("<C-g>g", RhsDecl::Nop),
            binding("<C-g>g", RhsDecl::Nop),
        ],
    );
    let error = Registry::builtin()
        .check_package(&declarations, DEFAULT_LEADER)
        .unwrap_err();
    let CheckError::DuplicateKey {
        lhs,
        owner,
        earlier,
    } = &error
    else {
        panic!("expected a duplicate key error, got {error}");
    };
    assert_eq!(lhs, "<C-g>g");
    assert_eq!(owner, "acme");
    assert_eq!(earlier, "<C-g>g");
    assert!(error.to_string().contains("acme"));
}

#[test]
fn a_removal_of_an_absent_binding_is_refused() {
    let declarations = package("acme", vec![binding("<C-g>x", RhsDecl::Remove)]);
    assert_eq!(
        Registry::builtin().check_package(&declarations, DEFAULT_LEADER),
        Err(CheckError::RemoveMissing {
            lhs: "<C-g>x".to_owned(),
            owner: "acme".to_owned(),
        })
    );
}

#[test]
fn two_removals_of_one_key_in_one_layer_are_refused_with_provenance() {
    let declarations = package(
        "acme",
        vec![
            binding("<C-g>x", RhsDecl::Nop),
            binding("<C-g>x", RhsDecl::Remove),
            binding("<C-g>x", RhsDecl::Remove),
        ],
    );
    let error = Registry::builtin()
        .check_package(&declarations, DEFAULT_LEADER)
        .unwrap_err();
    let CheckError::DuplicateRemoval {
        lhs,
        owner,
        earlier,
    } = &error
    else {
        panic!("expected a duplicate removal error, got {error}");
    };
    assert_eq!(lhs, "<C-g>x");
    assert_eq!(owner, "acme");
    assert_eq!(earlier, "<C-g>x");
    assert!(error.to_string().contains("twice"));
}

#[test]
fn two_removals_of_one_observer_in_one_layer_are_refused() {
    let attach = PackageDeclarations {
        owner: "acme".to_owned(),
        commands: Vec::new(),
        bindings: Vec::new(),
        observers: vec![ObserverDecl {
            name: "watch".to_owned(),
            handler: Some("acme.watch".to_owned()),
            condition: Availability::always(),
            remove: false,
        }],
    };
    let mut registry = Registry::builtin();
    registry.merge_package(&attach, 1, DEFAULT_LEADER).unwrap();
    let removal = |name: &str| ObserverDecl {
        name: name.to_owned(),
        handler: None,
        condition: Availability::always(),
        remove: true,
    };
    let declarations = PackageDeclarations {
        owner: "beta".to_owned(),
        commands: Vec::new(),
        bindings: Vec::new(),
        observers: vec![removal("acme.watch"), removal("acme.watch")],
    };
    assert_eq!(
        registry.check_package(&declarations, DEFAULT_LEADER),
        Err(CheckError::DuplicateObserverRemoval {
            id: "acme.watch".to_owned(),
            owner: "beta".to_owned(),
        })
    );
}

#[test]
fn a_removal_of_a_built_in_binding_applies() {
    let keys = parse_keys("<C-p>", DEFAULT_LEADER).unwrap();
    let mut registry = Registry::builtin();
    registry
        .add_builtin_bindings([BuiltinBinding {
            lhs: "<C-p>".to_owned(),
            mode: Mode::Global,
            client: ClientScope::Both,
            rhs: RhsTarget::Action {
                name: "OpenModelPicker",
                count: None,
            },
        }])
        .unwrap();
    let shadow = package("acme", vec![binding("<C-p>", RhsDecl::Nop)]);
    registry.merge_package(&shadow, 1, DEFAULT_LEADER).unwrap();
    let bound = registry
        .binding(Mode::Global, Client::Terminal, &keys)
        .unwrap();
    assert_eq!(bound.rhs, RhsTarget::Nop);
    let removal = package("beta", vec![binding("<C-p>", RhsDecl::Remove)]);
    registry.merge_package(&removal, 2, DEFAULT_LEADER).unwrap();
    assert!(
        registry
            .binding(Mode::Global, Client::Terminal, &keys)
            .is_none(),
        "the removal dropped the nop that shadowed the built-in"
    );
}

#[test]
fn a_removal_may_follow_an_addition_in_one_layer() {
    let declarations = package(
        "acme",
        vec![
            binding("<C-g>x", RhsDecl::Nop),
            binding("<C-g>x", RhsDecl::Remove),
        ],
    );
    assert!(
        Registry::builtin()
            .check_package(&declarations, DEFAULT_LEADER)
            .is_ok()
    );
}

#[test]
fn a_failing_check_applies_nothing() {
    let mut registry = Registry::builtin();
    let good = package("acme", vec![binding("<C-g>g", RhsDecl::Nop)]);
    registry.merge_package(&good, 1, DEFAULT_LEADER).unwrap();
    let bad = package(
        "other",
        vec![
            binding("<C-q>", RhsDecl::Nop),
            binding("<C-z>z", RhsDecl::Command("other.missing".to_owned())),
        ],
    );
    assert!(registry.merge_package(&bad, 2, DEFAULT_LEADER).is_err());
    let queued = parse_keys("<C-q>", DEFAULT_LEADER).unwrap();
    assert!(
        registry
            .binding(Mode::Global, Client::Terminal, &queued)
            .is_none(),
        "the binding declared before the failure must not survive"
    );
    assert!(
        registry.command("other.summarize").is_none(),
        "a failed layer must not leave the registry half applied"
    );
}

#[test]
fn a_later_layer_replaces_the_same_key_silently() {
    let first = package("acme", vec![binding("<C-g>g", RhsDecl::Nop)]);
    let second = package(
        "beta",
        vec![binding(
            "<C-g>g",
            RhsDecl::Action {
                name: "OpenHelp".to_owned(),
                count: None,
            },
        )],
    );
    let mut registry = merged(&first);
    registry.merge_package(&second, 2, DEFAULT_LEADER).unwrap();
    let keys = parse_keys("<C-g>g", DEFAULT_LEADER).unwrap();
    let bound = registry
        .binding(Mode::Global, Client::Terminal, &keys)
        .expect("the later binding replaced the earlier one");
    assert_eq!(
        bound.rhs,
        RhsTarget::Action {
            name: "OpenHelp",
            count: None,
        }
    );
    assert_eq!(bound.provenance.owner, "beta");
    assert_eq!(bound.provenance.layer, 2);
}

#[test]
fn a_later_layer_removes_an_earlier_layers_binding() {
    let first = package("acme", vec![binding("<C-g>g", RhsDecl::Nop)]);
    let second = package("beta", vec![binding("<C-g>g", RhsDecl::Remove)]);
    let mut registry = merged(&first);
    registry.merge_package(&second, 2, DEFAULT_LEADER).unwrap();
    let keys = parse_keys("<C-g>g", DEFAULT_LEADER).unwrap();
    assert!(
        registry
            .binding(Mode::Global, Client::Terminal, &keys)
            .is_none()
    );
}

#[test]
fn an_observer_needs_a_handler_and_a_removal_needs_a_target() {
    let missing = PackageDeclarations {
        owner: "acme".to_owned(),
        commands: Vec::new(),
        bindings: Vec::new(),
        observers: vec![ObserverDecl {
            name: "watch".to_owned(),
            handler: None,
            condition: Availability::always(),
            remove: false,
        }],
    };
    assert_eq!(
        Registry::builtin().check_package(&missing, DEFAULT_LEADER),
        Err(CheckError::ObserverWithoutHandler {
            name: "watch".to_owned(),
            owner: "acme".to_owned(),
        })
    );
    let removal = PackageDeclarations {
        owner: "acme".to_owned(),
        commands: Vec::new(),
        bindings: Vec::new(),
        observers: vec![ObserverDecl {
            name: "watch".to_owned(),
            handler: None,
            condition: Availability::always(),
            remove: true,
        }],
    };
    assert_eq!(
        Registry::builtin().check_package(&removal, DEFAULT_LEADER),
        Err(CheckError::RemoveObserverMissing {
            id: "watch".to_owned(),
        })
    );
}

#[test]
fn a_later_layer_removes_an_earlier_layers_observer() {
    let attach = |owner: &str| PackageDeclarations {
        owner: owner.to_owned(),
        commands: Vec::new(),
        bindings: Vec::new(),
        observers: vec![ObserverDecl {
            name: "watch".to_owned(),
            handler: Some(format!("{owner}.watch")),
            condition: Availability::always(),
            remove: false,
        }],
    };
    let mut registry = merged(&attach("acme"));
    let removal = PackageDeclarations {
        owner: "beta".to_owned(),
        commands: Vec::new(),
        bindings: Vec::new(),
        observers: vec![ObserverDecl {
            name: "acme.watch".to_owned(),
            handler: None,
            condition: Availability::always(),
            remove: true,
        }],
    };
    registry.merge_package(&removal, 2, DEFAULT_LEADER).unwrap();
    assert!(registry.observers().next().is_none());
}

#[test]
fn a_reload_drops_the_earlier_entries_the_new_layer_omits() {
    let first = PackageDeclarations {
        owner: "acme".to_owned(),
        commands: vec![
            command("summarize", Vec::new()),
            command("status", Vec::new()),
        ],
        bindings: vec![
            binding("<C-g>s", RhsDecl::Command("summarize".to_owned())),
            binding("<C-g>t", RhsDecl::Command("status".to_owned())),
        ],
        observers: Vec::new(),
    };
    let beta = package("beta", vec![binding("<C-g>b", RhsDecl::Nop)]);
    let reload = PackageDeclarations {
        owner: "acme".to_owned(),
        commands: vec![command("summarize", Vec::new())],
        bindings: vec![binding("<C-g>s", RhsDecl::Command("summarize".to_owned()))],
        observers: Vec::new(),
    };
    let mut registry = Registry::builtin();
    registry.merge_package(&first, 1, DEFAULT_LEADER).unwrap();
    registry.merge_package(&beta, 2, DEFAULT_LEADER).unwrap();
    registry.merge_package(&reload, 3, DEFAULT_LEADER).unwrap();
    assert!(registry.command("acme.status").is_none());
    let keys = |lhs: &str| parse_keys(lhs, DEFAULT_LEADER).unwrap();
    assert!(
        registry
            .binding(Mode::Global, Client::Terminal, &keys("<C-g>t"))
            .is_none(),
        "the dropped command's binding went with it"
    );
    let kept = registry
        .binding(Mode::Global, Client::Terminal, &keys("<C-g>s"))
        .expect("the restated binding stays");
    assert_eq!(kept.provenance.layer, 3);
    assert_eq!(kept.provenance.owner, "acme");
    let other = registry
        .binding(Mode::Global, Client::Terminal, &keys("<C-g>b"))
        .expect("another owner's layer is untouched");
    assert_eq!(other.provenance.owner, "beta");
    assert!(registry.command("acme.summarize").is_some());
}

#[test]
fn resolve_command_finds_ids_and_aliases() {
    let mut registry = Registry::builtin();
    registry.add_builtin_commands([BuiltinCommand {
        name: "model".to_owned(),
        description: "switch model".to_owned(),
        aliases: vec!["m".to_owned()],
        args: Vec::new(),
    }]);
    let declarations = PackageDeclarations {
        owner: "acme".to_owned(),
        commands: vec![CommandDecl {
            name: "summarize".to_owned(),
            description: "summarize".to_owned(),
            aliases: vec!["sum".to_owned()],
            args: Vec::new(),
            availability: Availability::always(),
        }],
        bindings: Vec::new(),
        observers: Vec::new(),
    };
    registry
        .merge_package(&declarations, 1, DEFAULT_LEADER)
        .unwrap();
    assert_eq!(
        registry.command("acme.summarize").unwrap().id,
        "acme.summarize"
    );
    assert_eq!(registry.command("sum").unwrap().id, "acme.summarize");
    assert_eq!(registry.command("model").unwrap().provenance.layer, 0);
    assert_eq!(registry.command("m").unwrap().id, "model");
    assert!(registry.command("acme.absent").is_none());
}

#[test]
fn two_commands_sharing_an_alias_in_one_layer_are_refused_with_provenance() {
    let named = |name: &str, alias: &str| CommandDecl {
        name: name.to_owned(),
        description: format!("the {name} command"),
        aliases: vec![alias.to_owned()],
        args: Vec::new(),
        availability: Availability::always(),
    };
    let declarations = PackageDeclarations {
        owner: "acme".to_owned(),
        commands: vec![named("summarize", "sum"), named("status", "sum")],
        bindings: Vec::new(),
        observers: Vec::new(),
    };
    let error = Registry::builtin()
        .check_package(&declarations, DEFAULT_LEADER)
        .unwrap_err();
    let CheckError::DuplicateAlias {
        alias,
        owner,
        command,
    } = &error
    else {
        panic!("expected a duplicate alias error, got {error}");
    };
    assert_eq!(alias, "sum");
    assert_eq!(owner, "acme");
    assert_eq!(command, "acme.summarize");
}

#[test]
fn an_alias_from_a_later_layer_wins_over_an_earlier_one() {
    let named = |name: &str| CommandDecl {
        name: name.to_owned(),
        description: format!("the {name} command"),
        aliases: vec!["sum".to_owned()],
        args: Vec::new(),
        availability: Availability::always(),
    };
    let layer = |owner: &str, name: &str| PackageDeclarations {
        owner: owner.to_owned(),
        commands: vec![named(name)],
        bindings: Vec::new(),
        observers: Vec::new(),
    };
    let mut registry = Registry::builtin();
    registry
        .merge_package(&layer("acme", "summarize"), 1, DEFAULT_LEADER)
        .unwrap();
    registry
        .merge_package(&layer("beta", "digest"), 2, DEFAULT_LEADER)
        .unwrap();
    let won = registry.command("sum").expect("the alias resolves");
    assert_eq!(won.id, "beta.digest");
    assert_eq!(won.provenance.layer, 2);
}

#[test]
fn resolve_key_routes_to_command_action_and_nop() {
    let declarations = PackageDeclarations {
        owner: "acme".to_owned(),
        commands: vec![command("summarize", Vec::new())],
        bindings: vec![
            binding("<C-g>c", RhsDecl::Command("summarize".to_owned())),
            binding(
                "<C-g>a",
                RhsDecl::Action {
                    name: "Scroll".to_owned(),
                    count: Some(-5),
                },
            ),
            binding("<C-g>n", RhsDecl::Nop),
        ],
        observers: Vec::new(),
    };
    let registry = merged(&declarations);
    let route = |lhs: &str| -> Option<RhsTarget> {
        let keys = parse_keys(lhs, DEFAULT_LEADER).unwrap();
        registry
            .binding(Mode::Global, Client::Terminal, &keys)
            .map(|binding| binding.rhs.clone())
    };
    assert_eq!(
        route("<C-g>c"),
        Some(RhsTarget::Command {
            id: "acme.summarize".to_owned(),
        })
    );
    assert_eq!(
        route("<C-g>a"),
        Some(RhsTarget::Action {
            name: "Scroll",
            count: Some(-5),
        })
    );
    assert_eq!(route("<C-g>n"), Some(RhsTarget::Nop));
    assert_eq!(route("<C-g>none"), None);
}

#[test]
fn leader_expands_at_composition() {
    let declarations = package("acme", vec![binding("<leader>g", RhsDecl::Nop)]);
    let mut registry = Registry::builtin();
    registry.merge_package(&declarations, 1, ",").unwrap();
    let keys = parse_keys(",g", ",").unwrap();
    let bound = registry
        .binding(Mode::Global, Client::Terminal, &keys)
        .expect("the leader expanded to the host leader");
    assert_eq!(bound.lhs, "<leader>g");
    let default_keys = parse_keys("<leader>g", DEFAULT_LEADER).unwrap();
    assert!(
        registry
            .binding(Mode::Global, Client::Terminal, &default_keys)
            .is_none(),
        "the default leader must not match a leader expanded to another key"
    );
}

#[test]
fn an_exact_client_scope_wins_over_both() {
    let declarations = PackageDeclarations {
        owner: "acme".to_owned(),
        commands: Vec::new(),
        bindings: vec![
            BindingDecl {
                client: ClientScope::Both,
                ..binding("<C-g>g", RhsDecl::Nop)
            },
            BindingDecl {
                client: ClientScope::Desktop,
                ..binding("<C-g>g", RhsDecl::Nop)
            },
        ],
        observers: Vec::new(),
    };
    let registry = merged(&declarations);
    let keys = parse_keys("<C-g>g", DEFAULT_LEADER).unwrap();
    let terminal = registry
        .binding(Mode::Global, Client::Terminal, &keys)
        .unwrap();
    assert_eq!(terminal.key.client, ClientScope::Both);
    let desktop = registry
        .binding(Mode::Global, Client::Desktop, &keys)
        .unwrap();
    assert_eq!(desktop.key.client, ClientScope::Desktop);
}

#[test]
fn availability_gates_on_the_fact_answers() {
    let condition = Availability::new([Fact::RunIdle, Fact::PlanOff]);
    assert!(condition.holds(|fact| fact != Fact::RunBusy));
    assert!(!condition.holds(|fact| fact != Fact::PlanOff));
    assert!(Availability::always().holds(|_| false));
    assert_eq!(
        Availability::new([Fact::RunIdle, Fact::RunIdle]).facts(),
        &[Fact::RunIdle]
    );
}

#[test]
fn arguments_parse_by_name_and_optional_arguments_may_be_omitted() {
    let specs = vec![
        ArgSpec {
            name: "scope".to_owned(),
            kind: ArgKind::Text,
            values: Vec::new(),
            optional: false,
        },
        ArgSpec {
            name: "style".to_owned(),
            kind: ArgKind::Choice,
            values: vec!["full".to_owned(), "brief".to_owned()],
            optional: true,
        },
        ArgSpec {
            name: "save".to_owned(),
            kind: ArgKind::Flag,
            values: Vec::new(),
            optional: true,
        },
    ];
    let parsed = parse_args(
        &specs,
        "acme.summarize",
        &[("save", "yes"), ("scope", "changes")],
    )
    .unwrap();
    assert_eq!(
        parsed.get("scope"),
        Some(&ArgValue::Text("changes".to_owned()))
    );
    assert_eq!(parsed.get("save"), Some(&ArgValue::Flag(true)));
    assert!(!parsed.contains_key("style"));
    assert_eq!(
        parse_args(&specs, "acme.summarize", &[]),
        Err(ArgsError::MissingArg {
            name: "scope".to_owned(),
            command: "acme.summarize".to_owned(),
        })
    );
    assert_eq!(
        parse_args(&specs, "acme.summarize", &[("nope", "x")]),
        Err(ArgsError::UnknownArg {
            given: "nope".to_owned(),
            command: "acme.summarize".to_owned(),
        })
    );
    assert_eq!(
        serialize_args(&specs, &parsed),
        "scope=changes save=yes",
        "the handler input follows the declaration order, not the call order"
    );
}

#[test]
fn choice_outside_declared_values_is_refused_before_any_handler() {
    let specs = vec![ArgSpec {
        name: "style".to_owned(),
        kind: ArgKind::Choice,
        values: vec!["full".to_owned(), "brief".to_owned()],
        optional: false,
    }];
    assert_eq!(
        parse_args(&specs, "acme.summarize", &[("style", "loud")]),
        Err(ArgsError::NotInChoices {
            name: "style".to_owned(),
            given: "loud".to_owned(),
            values: vec!["full".to_owned(), "brief".to_owned()],
        })
    );
    let parsed = parse_args(&specs, "acme.summarize", &[("style", "brief")]).unwrap();
    assert_eq!(
        parsed.get("style"),
        Some(&ArgValue::Choice("brief".to_owned()))
    );
}

#[test]
fn flag_arguments_parse_yes_no_and_reject_other_words() {
    let specs = vec![arg("save", ArgKind::Flag)];
    assert_eq!(
        parse_args(&specs, "cmd", &[("save", "YES")])
            .unwrap()
            .get("save"),
        Some(&ArgValue::Flag(true))
    );
    assert_eq!(
        parse_args(&specs, "cmd", &[("save", "false")])
            .unwrap()
            .get("save"),
        Some(&ArgValue::Flag(false))
    );
    assert!(matches!(
        parse_args(&specs, "cmd", &[("save", "maybe")]),
        Err(ArgsError::BadFlag { name, given }) if name == "save" && given == "maybe"
    ));
}

#[test]
fn an_omitted_non_optional_flag_parses_as_false() {
    let specs = vec![ArgSpec {
        name: "save".to_owned(),
        kind: ArgKind::Flag,
        values: Vec::new(),
        optional: false,
    }];
    let parsed = parse_args(&specs, "cmd", &[]).unwrap();
    assert_eq!(parsed.get("save"), Some(&ArgValue::Flag(false)));
    assert_eq!(serialize_args(&specs, &parsed), "save=no");
}

#[test]
fn values_on_a_non_choice_argument_are_refused() {
    let declarations = PackageDeclarations {
        owner: "acme".to_owned(),
        commands: vec![CommandDecl {
            name: "summarize".to_owned(),
            description: "summarize the session".to_owned(),
            aliases: Vec::new(),
            args: vec![ArgSpec {
                name: "style".to_owned(),
                kind: ArgKind::Text,
                values: vec!["brief".to_owned()],
                optional: true,
            }],
            availability: Availability::always(),
        }],
        bindings: Vec::new(),
        observers: Vec::new(),
    };
    let error = Registry::builtin()
        .check_package(&declarations, DEFAULT_LEADER)
        .unwrap_err();
    let CheckError::ValuesOutsideChoice { arg } = &error else {
        panic!("expected a values-outside-choice error, got {error}");
    };
    assert_eq!(arg, "style");
}

#[test]
fn only_user_keys_reach_observers() {
    assert!(KeySource::User.delivers());
    for source in [
        KeySource::ApprovalPrompt,
        KeySource::RecoveryShell,
        KeySource::Confidential,
    ] {
        assert!(!source.delivers(), "{source:?}");
    }
}
