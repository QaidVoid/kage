//! Unit proofs over the hook catalog, the layered merge and the
//! dispatch machinery. Every handler call goes through a test closure,
//! so no package program runs here; the Stav-level join and the
//! adapter have their own proofs beside the typed input.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use super::{
    CallOutput, FIXTURE_ELECT_POINT, Fault, Fuel, GuardVerdict, HookCheckError, HookDecl,
    HookDeclarations, HookGroupDecl, HookMode, HookRegistry, Outcome, OwnerChange,
    RequestChangeIndicator, match_value, pattern_accepts, pattern_is_legal, point_mode,
    point_mode_or_fixture,
};
use crate::events::KNOWN_EVENTS;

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

/// A fuel with a wide deadline and `calls` calls.
fn fuel(calls: usize) -> Fuel {
    Fuel {
        deadline: Instant::now() + Duration::from_secs(60),
        calls,
    }
}

/// The transform provenance of one outcome.
fn changes(outcome: &Outcome) -> &[OwnerChange] {
    &outcome.changes
}

#[test]
fn every_catalog_kind_maps_to_its_d16_mode() {
    for (event, kind, _) in KNOWN_EVENTS {
        let mode = point_mode(event).unwrap_or_else(|| panic!("{event} maps"));
        match *kind {
            "transform" => assert_eq!(mode, HookMode::Transform, "{event}"),
            "predicate" | "veto" => assert_eq!(mode, HookMode::Guard, "{event}"),
            "notification" if event == &"resources_discover" => {
                // Its handlers feed the host directory sets, so only
                // the chained transform keeps every contributor.
                assert_eq!(mode, HookMode::Transform, "{event}");
            }
            "notification" => assert_eq!(mode, HookMode::Observe, "{event}"),
            other => panic!("{event} carries unknown kind {other}"),
        }
    }
}

#[test]
fn the_fixture_elect_point_is_elect_and_no_catalog_point_is() {
    assert_eq!(
        point_mode_or_fixture(FIXTURE_ELECT_POINT),
        Some(HookMode::Elect)
    );
    assert_eq!(point_mode(FIXTURE_ELECT_POINT), None);
    assert!(point_mode_or_fixture("no_such_event").is_none());
    for (event, _, _) in KNOWN_EVENTS {
        assert_ne!(
            point_mode(event),
            Some(HookMode::Elect),
            "{event} must not elect"
        );
    }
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
fn observe_runs_in_priority_then_load_order_and_collects_notes() {
    let mut registry = HookRegistry::default();
    let mut early = observe("early", "turn_end");
    early.priority = 5;
    merge(
        &mut registry,
        &layer("alpha", vec![observe("plain", "turn_end"), early]),
    );
    let mut late = observe("late", "turn_end");
    late.priority = 5;
    merge(&mut registry, &layer("beta", vec![late]));
    let dispatch = registry.begin("turn_end", None);
    let mut ran = Vec::new();
    let outcome = dispatch.run("payload", None, 1, fuel(8), |entry, _, _| {
        ran.push(entry.id.clone());
        Ok(CallOutput::Observe {
            notes: vec![format!("note from {}", entry.id)],
            session: Vec::new(),
            emits: Vec::new(),
        })
    });
    assert_eq!(
        ran,
        vec!["alpha.early", "beta.late", "alpha.plain"],
        "a larger priority runs first, load order breaks ties"
    );
    assert_eq!(outcome.notes.len(), 3);
    assert_eq!(outcome.notes[0].owner, "alpha");
    assert_eq!(outcome.notes[0].text, "note from alpha.early");
    assert!(outcome.failures.is_empty());
}

#[test]
fn an_observe_fault_is_logged_and_the_rest_still_run() {
    let mut registry = HookRegistry::default();
    merge(
        &mut registry,
        &layer(
            "alpha",
            vec![observe("one", "turn_end"), observe("two", "turn_end")],
        ),
    );
    let dispatch = registry.begin("turn_end", None);
    let outcome = dispatch.run("payload", None, 1, fuel(8), |entry, _, _| {
        if entry.id == "alpha.one" {
            return Err(Fault::Raised("boom".to_owned()));
        }
        Ok(CallOutput::Observe {
            notes: vec!["ok".to_owned()],
            session: Vec::new(),
            emits: Vec::new(),
        })
    });
    assert_eq!(outcome.notes.len(), 1);
    assert_eq!(outcome.failures.len(), 1);
    assert_eq!(outcome.failures[0].fault, Fault::Raised("boom".to_owned()));
    assert_eq!(outcome.failures[0].fault.as_str(), "raised");
}

#[test]
fn transform_chains_payloads_and_records_who_changed_what() {
    let mut registry = HookRegistry::default();
    merge(
        &mut registry,
        &layer("alpha", vec![observe("grow", "before_provider_request")]),
    );
    merge(
        &mut registry,
        &layer("beta", vec![observe("keep", "before_provider_request")]),
    );
    let dispatch = registry.begin("before_provider_request", None);
    let outcome = dispatch.run("request", None, 7, fuel(8), |entry, payload, _| {
        if entry.id == "alpha.grow" {
            Ok(CallOutput::Replaced(format!("{payload}+alpha")))
        } else {
            Ok(CallOutput::Replaced(payload.to_owned()))
        }
    });
    assert_eq!(outcome.payload, "request+alpha");
    let changes = changes(&outcome);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].turn, 7);
    assert_eq!(changes[0].owner, "alpha");
    assert_eq!(changes[0].handler, "alpha.grow");
    assert_eq!(changes[0].before_bytes, "request".len());
    assert_eq!(changes[0].after_bytes, "request+alpha".len());
}

#[test]
fn a_transform_fault_leaves_the_previous_payload_in_place() {
    let mut registry = HookRegistry::default();
    merge(
        &mut registry,
        &layer("alpha", vec![observe("grow", "transform_context")]),
    );
    merge(
        &mut registry,
        &layer("beta", vec![observe("broken", "transform_context")]),
    );
    let dispatch = registry.begin("transform_context", None);
    let outcome = dispatch.run("request", None, 1, fuel(8), |entry, payload, _| match entry
        .provenance
        .owner
        .as_str()
    {
        "alpha" => Ok(CallOutput::Replaced(format!("{payload}+alpha"))),
        _ => Err(Fault::Raised("bad shape".to_owned())),
    });
    assert_eq!(outcome.payload, "request+alpha");
    assert_eq!(outcome.failures.len(), 1);
    assert_eq!(changes(&outcome).len(), 1);
}

#[test]
fn a_guard_deny_stops_the_point_and_a_fault_denies_fail_closed() {
    let mut registry = HookRegistry::default();
    merge(
        &mut registry,
        &layer("alpha", vec![observe("decide", "session_before_switch")]),
    );
    merge(
        &mut registry,
        &layer("beta", vec![observe("never", "session_before_switch")]),
    );
    let dispatch = registry.begin("session_before_switch", None);
    let mut asked = Vec::new();
    let outcome = dispatch.run("target", None, 1, fuel(8), |entry, _, _| {
        asked.push(entry.id.clone());
        Ok(CallOutput::Verdict(Some(GuardVerdict::Deny {
            reason: "busy".to_owned(),
        })))
    });
    assert_eq!(asked, vec!["alpha.decide"], "the first decision wins");
    assert_eq!(
        outcome.verdict,
        Some(super::GuardOutcome {
            owner: "alpha".to_owned(),
            verdict: GuardVerdict::Deny {
                reason: "busy".to_owned(),
            },
        })
    );

    let dispatch = registry.begin("session_before_switch", None);
    let outcome = dispatch.run("target", None, 1, fuel(8), |_, _, _| {
        Err(Fault::Raised("handler raised".to_owned()))
    });
    let verdict = outcome.verdict.expect("a fault denies");
    assert_eq!(verdict.owner, "alpha");
    assert_eq!(
        verdict.verdict,
        GuardVerdict::Deny {
            reason: "handler fault".to_owned(),
        }
    );
}

#[test]
fn a_guard_that_tightens_reports_its_target() {
    let mut registry = HookRegistry::default();
    merge(
        &mut registry,
        &layer("alpha", vec![observe("tighten", "session_before_fork")]),
    );
    let dispatch = registry.begin("session_before_fork", None);
    let outcome = dispatch.run("entry", None, 1, fuel(8), |_, _, _| {
        Ok(CallOutput::Verdict(Some(GuardVerdict::Tighten {
            target: "entry.1".to_owned(),
        })))
    });
    assert_eq!(
        outcome.verdict,
        Some(super::GuardOutcome {
            owner: "alpha".to_owned(),
            verdict: GuardVerdict::Tighten {
                target: "entry.1".to_owned(),
            },
        })
    );
}

#[test]
fn empty_guard_verdicts_allow_the_point() {
    let mut registry = HookRegistry::default();
    merge(
        &mut registry,
        &layer("alpha", vec![observe("one", "should_stop_after_turn")]),
    );
    merge(
        &mut registry,
        &layer("beta", vec![observe("two", "should_stop_after_turn")]),
    );
    let dispatch = registry.begin("should_stop_after_turn", None);
    let outcome = dispatch.run("summary", None, 1, fuel(8), |_, _, _| {
        Ok(CallOutput::Verdict(None))
    });
    assert_eq!(outcome.verdict, None);
    assert!(outcome.failures.is_empty());
}

#[test]
fn a_guard_out_of_fuel_or_over_deadline_denies() {
    let mut registry = HookRegistry::default();
    merge(
        &mut registry,
        &layer("alpha", vec![observe("one", "session_before_switch")]),
    );
    merge(
        &mut registry,
        &layer("beta", vec![observe("two", "session_before_switch")]),
    );
    let dispatch = registry.begin("session_before_switch", None);
    let outcome = dispatch.run("target", None, 1, fuel(1), |_, _, _| {
        Ok(CallOutput::Verdict(None))
    });
    let verdict = outcome.verdict.expect("fuel exhaustion denies");
    assert_eq!(verdict.owner, "beta");
    assert_eq!(
        verdict.verdict,
        GuardVerdict::Deny {
            reason: "fuel".to_owned(),
        }
    );
    assert_eq!(outcome.failures[0].fault, Fault::OutOfFuel);

    let dispatch = registry.begin("session_before_switch", None);
    let past = Fuel {
        deadline: Instant::now()
            .checked_sub(Duration::from_secs(1))
            .expect("a past deadline"),
        calls: 8,
    };
    let outcome = dispatch.run("target", None, 1, past, |_, _, _| {
        Ok(CallOutput::Verdict(None))
    });
    let verdict = outcome.verdict.expect("a spent deadline denies");
    assert_eq!(
        verdict.verdict,
        GuardVerdict::Deny {
            reason: "timeout".to_owned(),
        }
    );
    assert_eq!(outcome.failures[0].fault, Fault::TimedOut);
}

#[test]
fn elect_asks_latest_first_and_the_first_nonempty_result_wins() {
    let mut registry = HookRegistry::default();
    merge(
        &mut registry,
        &layer("alpha", vec![observe("first", FIXTURE_ELECT_POINT)]),
    );
    merge(
        &mut registry,
        &layer("beta", vec![observe("second", FIXTURE_ELECT_POINT)]),
    );
    let mut high = observe("high", FIXTURE_ELECT_POINT);
    high.priority = 9;
    merge(&mut registry, &layer("gamma", vec![high]));
    let dispatch = registry.begin(FIXTURE_ELECT_POINT, None);
    let mut asked = Vec::new();
    let outcome = dispatch.run("question", Some("built-in"), 1, fuel(8), |entry, _, _| {
        asked.push(entry.id.clone());
        Ok(CallOutput::Result(None))
    });
    assert_eq!(
        asked,
        vec!["gamma.high", "beta.second", "alpha.first"],
        "a larger priority is asked first, the latest load order breaks ties"
    );
    assert!(outcome.winner.is_none());
    assert!(outcome.default_used);
    assert_eq!(outcome.payload, "built-in");
}

#[test]
fn an_elect_winner_stops_the_asking_and_a_fault_counts_as_empty() {
    let mut registry = HookRegistry::default();
    merge(
        &mut registry,
        &layer("alpha", vec![observe("first", FIXTURE_ELECT_POINT)]),
    );
    merge(
        &mut registry,
        &layer("beta", vec![observe("second", FIXTURE_ELECT_POINT)]),
    );
    let dispatch = registry.begin(FIXTURE_ELECT_POINT, None);
    let mut asked = Vec::new();
    let outcome = dispatch.run("question", Some("built-in"), 1, fuel(8), |entry, _, _| {
        asked.push(entry.id.clone());
        if entry.id == "beta.second" {
            Err(Fault::Raised("refused".to_owned()))
        } else if entry.id == "alpha.first" {
            Ok(CallOutput::Result(Some("alpha wins".to_owned())))
        } else {
            Ok(CallOutput::Result(None))
        }
    });
    assert_eq!(asked, vec!["beta.second", "alpha.first"]);
    let winner = outcome.winner.expect("the first nonempty result wins");
    assert_eq!(winner.owner, "alpha");
    assert_eq!(winner.result, "alpha wins");
    assert_eq!(outcome.payload, "alpha wins");
    assert!(!outcome.default_used);
    assert_eq!(outcome.failures.len(), 1);
}

#[test]
fn fuel_stops_a_dispatch_after_its_call_budget() {
    let mut registry = HookRegistry::default();
    merge(
        &mut registry,
        &layer(
            "alpha",
            vec![
                observe("h0", "turn_end"),
                observe("h1", "turn_end"),
                observe("h2", "turn_end"),
            ],
        ),
    );
    let dispatch = registry.begin("turn_end", None);
    let mut ran = Vec::new();
    let outcome = dispatch.run("payload", None, 1, fuel(2), |entry, _, _| {
        ran.push(entry.id.clone());
        Ok(CallOutput::Observe {
            notes: vec!["ok".to_owned()],
            session: Vec::new(),
            emits: Vec::new(),
        })
    });
    assert_eq!(ran.len(), 2);
    assert_eq!(outcome.failures.len(), 1);
    assert_eq!(outcome.failures[0].fault, Fault::OutOfFuel);
    assert_eq!(outcome.failures[0].handler, "alpha.h2");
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
    let outcome = dispatch.run("payload", None, 1, fuel(8), |_, _, _| {
        Ok(CallOutput::Observe {
            notes: vec!["fired".to_owned()],
            session: Vec::new(),
            emits: Vec::new(),
        })
    });
    assert_eq!(outcome.notes.len(), 1);
    let again = registry.begin("turn_end", None);
    assert!(again.is_empty(), "the second dispatch never sees it");
}

#[test]
fn a_removal_during_a_dispatch_waits_for_the_next_one() {
    let mut registry = HookRegistry::default();
    merge(
        &mut registry,
        &layer(
            "alpha",
            vec![observe("one", "turn_end"), observe("two", "turn_end")],
        ),
    );
    let dispatch = registry.begin("turn_end", None);
    merge(
        &mut registry,
        &layer("beta", vec![HookDecl::removal("alpha.one")]),
    );
    let outcome = dispatch.run("payload", None, 1, fuel(8), |entry, _, _| {
        Ok(CallOutput::Observe {
            notes: vec![entry.id.clone()],
            session: Vec::new(),
            emits: Vec::new(),
        })
    });
    assert_eq!(outcome.notes.len(), 2, "the snapshot completes");
    let next = registry.begin("turn_end", None);
    let mut ran = Vec::new();
    let outcome = next.run("payload", None, 1, fuel(8), |entry, _, _| {
        ran.push(entry.id.clone());
        Ok(CallOutput::Observe {
            notes: Vec::new(),
            session: Vec::new(),
            emits: Vec::new(),
        })
    });
    assert!(outcome.failures.is_empty());
    assert_eq!(
        ran,
        vec!["alpha.two"],
        "the removal applied to this dispatch"
    );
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

#[test]
fn the_indicator_names_every_package_once_with_per_change_details() {
    let changes = vec![
        OwnerChange {
            turn: 3,
            owner: "alpha".to_owned(),
            handler: "alpha.grow".to_owned(),
            before_bytes: 96,
            after_bytes: 120,
        },
        OwnerChange {
            turn: 3,
            owner: "beta".to_owned(),
            handler: "beta.trim".to_owned(),
            before_bytes: 120,
            after_bytes: 118,
        },
    ];
    let indicator = RequestChangeIndicator::for_changes(3, &changes).expect("changed");
    assert_eq!(indicator.turn, 3);
    assert_eq!(indicator.owners, vec!["alpha", "beta"]);
    assert_eq!(
        indicator.details,
        vec!["alpha.grow: 96 -> 120 bytes", "beta.trim: 120 -> 118 bytes"]
    );
    assert_eq!(
        indicator.summary(),
        "request changed by alpha, beta (2 changes)"
    );
    let one = vec![changes[0].clone()];
    let indicator = RequestChangeIndicator::for_changes(3, &one).unwrap();
    assert_eq!(
        indicator.summary(),
        "request changed by alpha (1 change)",
        "one package names itself once"
    );
}

#[test]
fn an_unchanged_turn_produces_no_indicator() {
    assert_eq!(RequestChangeIndicator::for_changes(3, &[]), None);
}

#[test]
fn the_fixture_point_dispatches_as_elect_through_the_registry() {
    let mut registry = HookRegistry::default();
    merge(
        &mut registry,
        &layer("alpha", vec![observe("pick", FIXTURE_ELECT_POINT)]),
    );
    let dispatch = registry.begin(FIXTURE_ELECT_POINT, None);
    assert_eq!(dispatch.mode(), HookMode::Elect);
}
