use std::collections::BTreeMap;

use super::{
    HookCheckError, HookDecl, HookDeclarations, HookGroupDecl, HookMode, HookRegistry, match_value,
    pattern_accepts, pattern_is_legal,
};

/// One observe-mode handler declaration.
fn observe(name: &str, event: &str) -> HookDecl {
    HookDecl {
        name: name.to_owned(),
        event: event.to_owned(),
        handler: Some(format!("handlers.{name}")),
        group: String::new(),
        pattern: String::new(),
        once: false,
        priority: 0,
        remove: false,
    }
}

/// One hook layer of one owner.
fn layer(owner: &str, hooks: Vec<HookDecl>) -> HookDeclarations {
    HookDeclarations {
        owner: owner.to_owned(),
        groups: Vec::new(),
        hooks,
        events: BTreeMap::default(),
    }
}

/// Merge `declarations` at the next layer of `registry`.
fn merge(registry: &mut HookRegistry, declarations: &HookDeclarations) {
    let layer = registry
        .entries()
        .map(|entry| entry.provenance.layer)
        .max()
        .unwrap_or(0)
        + 1;
    registry.merge_layer(declarations, layer).unwrap();
}

/// Merge `declarations` at an explicit layer, so a test can place two
/// owners side by side without sweeping either.
fn merge_at(registry: &mut HookRegistry, layer: u64, declarations: &HookDeclarations) {
    registry.merge_layer(declarations, layer).unwrap();
}

#[test]
fn patterns_follow_the_autocmd_match_fields() {
    assert!(pattern_is_legal("tool_call", "grep"));
    assert!(pattern_is_legal("tool_call", "*"));
    assert!(pattern_is_legal("tool_call", ""));
    assert!(!pattern_is_legal("turn_end", "grep"), "no match field");
    assert!(pattern_is_legal("turn_end", "*"));
    assert!(pattern_accepts("*", Some("grep")));
    assert!(pattern_accepts("", None));
    assert!(!pattern_accepts("grep", Some("read")));
    assert!(pattern_accepts("grep", Some("grep")));
    let payload = serde_json::json!({ "name": "grep", "id": 1 });
    assert_eq!(match_value("tool_call", &payload), Some("grep"));
    assert_eq!(match_value("turn_end", &payload), None);
}

#[test]
fn the_check_refuses_bad_patterns_and_missing_handlers() {
    // A name outside the catalog points is a custom-event candidate:
    // the per-package check admits it and the layered merge refuses a
    // name no package declares.
    let candidate = layer("acme", vec![observe("late", "no_such_event")]);
    assert_eq!(candidate.check(), Ok(()));
    let mut registry = HookRegistry::default();
    assert_eq!(
        registry.merge_layer(&candidate, 1),
        Err(HookCheckError::UnknownEvent {
            event: "no_such_event".to_owned(),
            owner: "acme".to_owned(),
        })
    );
    let bad = layer(
        "acme",
        vec![{
            let mut decl = observe("late", "turn_end");
            decl.pattern = "grep".to_owned();
            decl
        }],
    );
    assert!(matches!(
        bad.check(),
        Err(HookCheckError::BadPattern { .. })
    ));
    let mut missing = observe("late", "turn_end");
    missing.handler = None;
    assert_eq!(
        layer("acme", vec![missing]).check(),
        Err(HookCheckError::HandlerMissing {
            name: "late".to_owned(),
            owner: "acme".to_owned(),
        })
    );
}

#[test]
fn one_layer_cannot_claim_an_id_or_a_group_twice() {
    let twice = layer(
        "acme",
        vec![observe("late", "turn_end"), observe("late", "agent_end")],
    );
    assert_eq!(
        twice.check(),
        Err(HookCheckError::DuplicateName {
            name: "late".to_owned(),
            owner: "acme".to_owned(),
        })
    );
    let groups = HookDeclarations {
        owner: "acme".to_owned(),
        groups: vec![
            HookGroupDecl {
                name: "watch".to_owned(),
                clear: true,
            },
            HookGroupDecl {
                name: "watch".to_owned(),
                clear: false,
            },
        ],
        hooks: Vec::new(),
        events: BTreeMap::default(),
    };
    assert_eq!(
        groups.check(),
        Err(HookCheckError::DuplicateGroup {
            group: "watch".to_owned(),
            owner: "acme".to_owned(),
        })
    );
}

#[test]
fn two_distinct_groups_check_and_merge_in_one_layer() {
    let mut declarations = layer("acme", vec![observe("late", "turn_end")]);
    declarations.groups = vec![
        HookGroupDecl {
            name: "watch".to_owned(),
            clear: true,
        },
        HookGroupDecl {
            name: "polish".to_owned(),
            clear: false,
        },
    ];
    declarations.check().unwrap();
    let mut registry = HookRegistry::default();
    merge(&mut registry, &declarations);
    assert_eq!(registry.count("turn_end"), 1);
}

#[test]
fn a_handler_may_only_join_a_group_its_layer_declares() {
    let mut declarations = layer(
        "acme",
        vec![{
            let mut decl = observe("late", "turn_end");
            decl.group = "watch".to_owned();
            decl
        }],
    );
    assert_eq!(
        declarations.check(),
        Err(HookCheckError::UnknownGroup {
            group: "watch".to_owned(),
            owner: "acme".to_owned(),
        })
    );
    declarations.groups.push(HookGroupDecl {
        name: "watch".to_owned(),
        clear: true,
    });
    declarations.check().unwrap();
}

#[test]
fn merge_records_provenance_and_load_order() {
    let mut registry = HookRegistry::default();
    merge(
        &mut registry,
        &layer("alpha", vec![observe("one", "turn_end")]),
    );
    merge(
        &mut registry,
        &layer("beta", vec![observe("two", "turn_end")]),
    );
    let entries = registry.in_load_order();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].id, "alpha.one");
    assert_eq!(entries[1].id, "beta.two");
    assert_eq!(entries[0].provenance.layer, 1);
    assert_eq!(entries[1].provenance.layer, 2);
    assert_eq!(entries[1].provenance.owner, "beta");
    assert_eq!(entries[1].provenance.source, "kage.plugin.stav");
    assert_eq!(entries[0].mode, HookMode::Observe);
    assert_eq!(registry.count("turn_end"), 2);
}

#[test]
fn a_later_layer_replaces_the_same_handler_id_silently() {
    let mut registry = HookRegistry::default();
    merge(
        &mut registry,
        &layer("alpha", vec![observe("late", "turn_end")]),
    );
    let mut changed = observe("late", "agent_end");
    changed.handler = Some("handlers.other".to_owned());
    merge(&mut registry, &layer("alpha", vec![changed]));
    assert_eq!(registry.count("turn_end"), 0);
    let entry = registry.entry("alpha.late").unwrap();
    assert_eq!(entry.event, "agent_end");
    assert_eq!(entry.provenance.layer, 2);
}

#[test]
fn a_reload_drops_the_earlier_handlers_the_layer_omits() {
    let mut registry = HookRegistry::default();
    merge(
        &mut registry,
        &layer(
            "alpha",
            vec![observe("one", "turn_end"), observe("two", "agent_end")],
        ),
    );
    merge(
        &mut registry,
        &layer("beta", vec![observe("other", "turn_end")]),
    );
    merge(
        &mut registry,
        &layer("alpha", vec![observe("one", "turn_end")]),
    );
    assert!(registry.entry("alpha.one").is_some());
    assert!(registry.entry("alpha.two").is_none());
    assert!(registry.entry("beta.other").is_some());
}

#[test]
fn a_removal_drops_one_handler_and_a_missing_removal_is_refused() {
    let mut registry = HookRegistry::default();
    merge(
        &mut registry,
        &layer("alpha", vec![observe("late", "turn_end")]),
    );
    merge(
        &mut registry,
        &layer("beta", vec![HookDecl::removal("alpha.late")]),
    );
    assert!(registry.entry("alpha.late").is_none());
    let refused = layer("beta", vec![HookDecl::removal("alpha.late")]);
    assert_eq!(
        registry.merge_layer(&refused, 9),
        Err(HookCheckError::RemoveMissing {
            id: "alpha.late".to_owned(),
        })
    );
}

#[test]
fn a_removal_may_follow_an_addition_in_one_layer() {
    let mut registry = HookRegistry::default();
    merge(
        &mut registry,
        &layer(
            "alpha",
            vec![observe("late", "turn_end"), HookDecl::removal("alpha.late")],
        ),
    );
    assert!(registry.entry("alpha.late").is_none());
}

#[test]
fn two_removals_of_one_handler_in_one_layer_are_refused() {
    let declarations = layer(
        "beta",
        vec![
            HookDecl::removal("alpha.late"),
            HookDecl::removal("alpha.late"),
        ],
    );
    let mut registry = HookRegistry::default();
    merge(
        &mut registry,
        &layer("alpha", vec![observe("late", "turn_end")]),
    );
    assert_eq!(
        registry.merge_layer(&declarations, 2),
        Err(HookCheckError::DuplicateRemoval {
            id: "alpha.late".to_owned(),
            owner: "beta".to_owned(),
        })
    );
}

#[test]
fn a_group_declared_again_replaces_its_handlers_by_default() {
    let mut registry = HookRegistry::default();
    let mut alpha = layer(
        "alpha",
        vec![{
            let mut decl = observe("one", "turn_end");
            decl.group = "watch".to_owned();
            decl
        }],
    );
    alpha.groups.push(HookGroupDecl {
        name: "watch".to_owned(),
        clear: false,
    });
    merge_at(&mut registry, 1, &alpha);
    let mut beta = layer(
        "beta",
        vec![{
            let mut decl = observe("two", "turn_end");
            decl.group = "watch".to_owned();
            decl
        }],
    );
    beta.groups.push(HookGroupDecl {
        name: "watch".to_owned(),
        clear: true,
    });
    merge(&mut registry, &beta);
    assert!(
        registry.entry("alpha.one").is_none(),
        "the re-declared group replaced its handlers by default"
    );
    assert!(registry.entry("beta.two").is_some());
}

#[test]
fn a_group_declared_with_clear_false_keeps_its_handlers() {
    let mut registry = HookRegistry::default();
    let mut alpha = layer(
        "alpha",
        vec![{
            let mut decl = observe("one", "turn_end");
            decl.group = "watch".to_owned();
            decl
        }],
    );
    alpha.groups.push(HookGroupDecl {
        name: "watch".to_owned(),
        clear: false,
    });
    merge_at(&mut registry, 1, &alpha);
    let mut beta = layer(
        "beta",
        vec![{
            let mut decl = observe("two", "turn_end");
            decl.group = "watch".to_owned();
            decl
        }],
    );
    beta.groups.push(HookGroupDecl {
        name: "watch".to_owned(),
        clear: false,
    });
    merge(&mut registry, &beta);
    assert!(registry.entry("alpha.one").is_some());
    assert!(registry.entry("beta.two").is_some());
}

#[test]
fn a_cleared_group_drops_every_handler_in_it() {
    let mut registry = HookRegistry::default();
    for (owner, name) in [("alpha", "one"), ("beta", "two")] {
        let next = registry.entries().count() as u64 + 1;
        let mut declarations = layer(
            owner,
            vec![{
                let mut decl = observe(name, "turn_end");
                decl.group = "shared".to_owned();
                decl
            }],
        );
        declarations.groups.push(HookGroupDecl {
            name: "shared".to_owned(),
            clear: false,
        });
        merge_at(&mut registry, next, &declarations);
    }
    assert_eq!(registry.count("turn_end"), 2);
    let mut gamma = layer(
        "gamma",
        vec![{
            let mut decl = observe("fresh", "turn_end");
            decl.group = "shared".to_owned();
            decl
        }],
    );
    gamma.groups.push(HookGroupDecl {
        name: "shared".to_owned(),
        clear: true,
    });
    merge(&mut registry, &gamma);
    assert!(registry.entry("alpha.one").is_none());
    assert!(registry.entry("beta.two").is_none());
    assert!(registry.entry("gamma.fresh").is_some());
}

#[test]
fn a_once_handler_is_removed_before_its_first_call() {
    let mut registry = HookRegistry::default();
    let mut once = observe("oneshot", "turn_end");
    once.once = true;
    merge(&mut registry, &layer("alpha", vec![once]));
    let dispatch = registry.begin("turn_end", None);
    assert_eq!(dispatch.len(), 1, "the snapshot carries the handler");
    assert!(
        registry.entry("alpha.oneshot").is_none(),
        "removed before the call"
    );
    let again = registry.begin("turn_end", None);
    assert!(again.is_empty(), "the second dispatch never sees it");
}

#[test]
fn a_pattern_narrows_a_dispatch_to_the_matching_handlers() {
    let mut registry = HookRegistry::default();
    let mut only_grep = observe("only_grep", "tool_call");
    only_grep.pattern = "grep".to_owned();
    merge(
        &mut registry,
        &layer("alpha", vec![observe("any", "tool_call"), only_grep]),
    );
    let dispatch = registry.begin("tool_call", Some("read"));
    assert_eq!(dispatch.len(), 1);
    let dispatch = registry.begin("tool_call", Some("grep"));
    assert_eq!(dispatch.len(), 2);
}

#[test]
fn the_user_event_accepts_exact_patterns_and_matches_its_exec_pattern() {
    assert!(pattern_is_legal("user", "greeting"));
    assert!(pattern_is_legal("user", "*"));
    assert!(pattern_is_legal("user", ""));
    let declarations = layer(
        "acme",
        vec![
            {
                let mut decl = observe("hello", "user");
                decl.pattern = "greeting".to_owned();
                decl
            },
            observe("any", "user"),
        ],
    );
    declarations.check().unwrap();
    let mut registry = HookRegistry::default();
    merge(&mut registry, &declarations);
    let dispatch = registry.begin("user", Some("other"));
    assert_eq!(dispatch.len(), 1);
    let dispatch = registry.begin("user", Some("greeting"));
    assert_eq!(dispatch.len(), 2);
}
