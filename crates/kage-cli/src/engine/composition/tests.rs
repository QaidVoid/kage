//! The composition check classes, the layer-order determinism, and the
//! generation swap.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::{
    CatalogFacts, ComponentFacts, CompositionGenerations, Failure, Layer, Origin, Preset, Rule,
    SettingKind, SettingShape, SwitchRefusal, check,
};

/// One catalog entry with the ids copied in.
fn facts(id: &str, requires: &[&str], owns: &[&str], protected: bool) -> ComponentFacts {
    ComponentFacts {
        id: id.to_owned(),
        requires: requires.iter().map(|s| (*s).to_owned()).collect(),
        owns: owns.iter().map(|s| (*s).to_owned()).collect(),
        protected,
    }
}

/// A catalog from `facts`.
fn catalog(components: &[ComponentFacts]) -> CatalogFacts {
    CatalogFacts {
        components: components.to_vec(),
    }
}

/// An empty user layer.
fn user_layer() -> Layer {
    Layer::default()
}

/// An empty project layer.
fn project_layer() -> Layer {
    Layer {
        origin: Origin::Project,
        ..Layer::default()
    }
}

/// A rule with `enable` and the ordering target.
fn rule(enable: bool, after: &str) -> Rule {
    Rule {
        enable,
        after: after.to_owned(),
        settings: BTreeMap::new(),
    }
}

/// The codes and messages of `failures`, one line each, in report
/// order.
fn summary(failures: &[Failure]) -> Vec<String> {
    failures
        .iter()
        .map(|failure| format!("{}: {}", failure.code, failure.message))
        .collect()
}

/// The package shapes the tests read: `web` declares an int and a
/// choice field.
fn package_shapes() -> BTreeMap<String, BTreeMap<String, SettingShape>> {
    let mut web = BTreeMap::new();
    web.insert(
        "level".to_owned(),
        SettingShape {
            kind: SettingKind::Int,
            values: Vec::new(),
        },
    );
    web.insert(
        "flavor".to_owned(),
        SettingShape {
            kind: SettingKind::Choice,
            values: vec!["mint".to_owned(), "plain".to_owned()],
        },
    );
    BTreeMap::from([("web".to_owned(), web)])
}

#[test]
fn unknown_component_ids_report_the_nearest_valid_names() {
    let catalog = catalog(&[
        facts("tool:grep", &[], &[], false),
        facts("tool:read", &[], &[], false),
        facts("host:approval", &[], &["approval"], true),
    ]);
    let mut layer = user_layer();
    layer
        .components
        .insert("tool:grepp".to_owned(), rule(true, ""));
    layer
        .locations
        .insert("component:tool:grepp".to_owned(), 42);
    let failures = check(&catalog, &BTreeMap::default(), &[layer], "");
    assert_eq!(
        summary(&failures),
        [
            "composition-unknown-component: unknown component `tool:grepp` \
         (nearest: `tool:grep`, `tool:read`, `host:approval`)"
        ]
    );
    assert_eq!(failures[0].locations, [(Origin::User, 42)]);
}

#[test]
fn a_service_may_not_have_two_enabled_owners() {
    let catalog = catalog(&[
        facts("tool:one", &[], &["approval"], false),
        facts("tool:two", &[], &["approval"], false),
    ]);
    let mut layer = user_layer();
    layer
        .components
        .insert("tool:one".to_owned(), rule(true, ""));
    layer
        .components
        .insert("tool:two".to_owned(), rule(true, ""));
    layer.locations.insert("component:tool:one".to_owned(), 10);
    layer.locations.insert("component:tool:two".to_owned(), 60);
    let failures = check(&catalog, &BTreeMap::default(), &[layer.clone()], "");
    assert_eq!(
        summary(&failures),
        ["composition-service-conflict: service approval is owned by tool:one and tool:two"]
    );
    assert_eq!(
        failures[0].locations,
        [(Origin::User, 10), (Origin::User, 60)]
    );
    layer
        .components
        .insert("tool:two".to_owned(), rule(false, ""));
    assert!(check(&catalog, &BTreeMap::default(), &[layer], "").is_empty());
}

#[test]
fn a_disabled_or_absent_dependency_is_reported_by_name() {
    let catalog = catalog(&[
        facts("tool:grep", &["host:approval"], &[], false),
        facts("tool:find", &["tool:grep"], &[], false),
    ]);
    let mut layer = user_layer();
    layer
        .components
        .insert("tool:find".to_owned(), rule(true, ""));
    layer.locations.insert("component:tool:find".to_owned(), 20);
    let failures = check(&catalog, &BTreeMap::default(), &[layer.clone()], "");
    assert_eq!(
        summary(&failures),
        [
            "composition-missing-dependency: component tool:find needs tool:grep, \
         which no declaration enables"
        ]
    );
    assert_eq!(failures[0].locations, [(Origin::User, 20)]);
    layer
        .components
        .insert("tool:grep".to_owned(), rule(false, ""));
    let failures = check(&catalog, &BTreeMap::default(), &[layer], "");
    assert_eq!(
        summary(&failures),
        [
            "composition-missing-dependency: component tool:find needs tool:grep, \
         which a layer disables"
        ]
    );
}

#[test]
fn ordering_and_preset_cycles_name_the_chain() {
    let catalog = catalog(&[
        facts("tool:one", &[], &[], false),
        facts("tool:two", &[], &[], false),
    ]);
    let mut layer = user_layer();
    layer
        .components
        .insert("tool:one".to_owned(), rule(true, "tool:two"));
    layer
        .components
        .insert("tool:two".to_owned(), rule(true, "tool:one"));
    layer
        .locations
        .insert("component:tool:two/after".to_owned(), 30);
    let failures = check(&catalog, &BTreeMap::default(), &[layer], "");
    assert_eq!(
        summary(&failures),
        ["composition-cycle: ordering cycle tool:one -> tool:two -> tool:one"]
    );
    assert_eq!(failures[0].locations, [(Origin::User, 30)]);

    let mut layer = user_layer();
    let night = Preset {
        base: "reader".to_owned(),
        ..Preset::default()
    };
    let reader = Preset {
        base: "night".to_owned(),
        ..Preset::default()
    };
    layer.presets.insert("night".to_owned(), night);
    layer.presets.insert("reader".to_owned(), reader);
    layer.locations.insert("preset:reader/base".to_owned(), 70);
    let failures = check(&catalog, &BTreeMap::default(), &[layer], "");
    assert_eq!(
        summary(&failures),
        ["composition-cycle: preset cycle night -> reader -> night"]
    );
    assert_eq!(failures[0].locations, [(Origin::User, 70)]);
}

#[test]
fn undeclared_references_report_with_locations() {
    let catalog = catalog(&[facts("mode:plan", &[], &[], false)]);
    let mut layer = user_layer();
    layer.modes.insert("plan".to_owned(), "reader".to_owned());
    let night = Preset {
        base: "ghost".to_owned(),
        ..Preset::default()
    };
    layer.presets.insert("night".to_owned(), night);
    layer.packages.insert(
        "ghost-package".to_owned(),
        BTreeMap::from([("level".to_owned(), serde_json::json!(3))]),
    );
    layer.packages.insert(
        "web".to_owned(),
        BTreeMap::from([("nope".to_owned(), serde_json::json!(1))]),
    );
    layer.locations.insert("mode:plan/preset".to_owned(), 5);
    layer.locations.insert("preset:night/base".to_owned(), 15);
    layer
        .locations
        .insert("package:ghost-package".to_owned(), 25);
    layer.locations.insert("package:web/nope".to_owned(), 35);
    let failures = check(&catalog, &package_shapes(), &[layer], "");
    assert_eq!(
        summary(&failures),
        [
            "composition-name-collision: mode plan names preset reader, which no layer declares",
            "composition-name-collision: package ghost-package has no declared settings shape",
            "composition-name-collision: package web has no declared setting nope",
            "composition-name-collision: preset night builds on ghost, which no layer declares",
        ]
    );
    assert_eq!(failures[0].locations, [(Origin::User, 5)]);
    assert_eq!(failures[1].locations, [(Origin::User, 25)]);
    assert_eq!(failures[2].locations, [(Origin::User, 35)]);
    assert_eq!(failures[3].locations, [(Origin::User, 15)]);
}

#[test]
fn the_project_layer_cannot_enable_protected_components() {
    let catalog = catalog(&[
        facts("host:approval", &[], &["approval"], true),
        facts("tool:grep", &[], &[], false),
    ]);
    let mut project = project_layer();
    project
        .components
        .insert("host:approval".to_owned(), rule(true, ""));
    project
        .locations
        .insert("component:host:approval/enable".to_owned(), 8);
    let failures = check(&catalog, &BTreeMap::default(), &[project.clone()], "");
    assert_eq!(
        summary(&failures),
        [
            "composition-protected-enable: the project layer cannot enable protected \
         component host:approval"
        ]
    );
    assert_eq!(failures[0].locations, [(Origin::Project, 8)]);
    project
        .components
        .insert("host:approval".to_owned(), rule(false, ""));
    assert!(check(&catalog, &BTreeMap::default(), &[project], "").is_empty());
    let mut user = user_layer();
    user.components
        .insert("host:approval".to_owned(), rule(true, ""));
    assert!(check(&catalog, &BTreeMap::default(), &[user], "").is_empty());
}

#[test]
fn a_disable_anywhere_sticks() {
    let catalog = catalog(&[facts("tool:grep", &[], &[], false)]);
    let mut user = user_layer();
    user.components
        .insert("tool:grep".to_owned(), rule(false, ""));
    let mut project = project_layer();
    project
        .components
        .insert("tool:grep".to_owned(), rule(true, ""));
    let failures = check(
        &catalog,
        &BTreeMap::default(),
        &[user.clone(), project.clone()],
        "",
    );
    assert!(
        failures.is_empty(),
        "the silent union must not report: {failures:?}"
    );
    let plan =
        super::resolve(&catalog, &BTreeMap::default(), &[user, project], "").expect("resolves");
    assert!(
        !plan.order.contains(&"tool:grep".to_owned()),
        "a user disable must survive a project enable"
    );
}

#[test]
fn shuffled_layer_order_produces_identical_results() {
    let catalog = catalog(&[
        facts("tool:one", &[], &["approval"], false),
        facts("tool:two", &[], &["approval"], false),
        facts("tool:grep", &["tool:find"], &[], false),
    ]);
    let mut user = user_layer();
    user.components
        .insert("tool:grepp".to_owned(), rule(true, ""));
    user.components
        .insert("tool:one".to_owned(), rule(true, ""));
    user.components
        .insert("tool:grep".to_owned(), rule(true, ""));
    user.locations.insert("component:tool:grepp".to_owned(), 12);
    user.locations.insert("component:tool:one".to_owned(), 48);
    let mut project = project_layer();
    project
        .components
        .insert("tool:two".to_owned(), rule(true, ""));
    project.packages.insert(
        "ghost-package".to_owned(),
        BTreeMap::from([("level".to_owned(), serde_json::json!(1))]),
    );
    let as_json = |failures: &[Failure]| -> String {
        let rendered: Vec<serde_json::Value> = failures
            .iter()
            .map(|failure| {
                serde_json::json!({
                    "code": failure.code,
                    "message": failure.message,
                    "locations": failure
                        .locations
                        .iter()
                        .map(|(origin, offset)| serde_json::json!([origin.as_str(), offset]))
                        .collect::<Vec<_>>(),
                })
            })
            .collect();
        serde_json::to_string(&rendered).expect("the failures render")
    };
    let forward = check(
        &catalog,
        &package_shapes(),
        &[user.clone(), project.clone()],
        "",
    );
    let mut reversed = vec![project, user];
    for swaps in 0..6 {
        reversed.rotate_left(1);
        assert_eq!(
            as_json(&forward),
            as_json(&check(&catalog, &package_shapes(), &reversed, "")),
            "order {swaps}"
        );
    }
}

#[test]
fn package_values_must_fit_the_declared_shape() {
    let mut user = user_layer();
    user.packages.insert(
        "web".to_owned(),
        BTreeMap::from([
            ("level".to_owned(), serde_json::json!("many")),
            ("flavor".to_owned(), serde_json::json!("vanilla")),
        ]),
    );
    user.locations.insert("package:web/level".to_owned(), 20);
    user.locations.insert("package:web/flavor".to_owned(), 44);
    let failures = check(&CatalogFacts::default(), &package_shapes(), &[user], "");
    assert_eq!(
        summary(&failures),
        [
            "composition-setting-value: setting flavor of package web expects one of \"mint\", \"plain\"",
            "composition-setting-value: setting level of package web expects an integer",
        ]
    );
    assert_eq!(failures[0].locations, [(Origin::User, 44)]);
    assert_eq!(failures[1].locations, [(Origin::User, 20)]);
}

#[test]
fn every_declared_kind_accepts_its_own_values() {
    let shapes = BTreeMap::from([(
        "web".to_owned(),
        BTreeMap::from([
            (
                "on".to_owned(),
                SettingShape {
                    kind: SettingKind::Bool,
                    values: Vec::new(),
                },
            ),
            (
                "share".to_owned(),
                SettingShape {
                    kind: SettingKind::Float,
                    values: Vec::new(),
                },
            ),
            (
                "name".to_owned(),
                SettingShape {
                    kind: SettingKind::Str,
                    values: Vec::new(),
                },
            ),
        ]),
    )]);
    let mut user = user_layer();
    user.packages.insert(
        "web".to_owned(),
        BTreeMap::from([
            ("on".to_owned(), serde_json::json!(true)),
            ("share".to_owned(), serde_json::json!(0.5)),
            ("name".to_owned(), serde_json::json!("web")),
        ]),
    );
    let failures = check(&CatalogFacts::default(), &shapes, &[user], "");
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
fn the_plan_orders_enabled_components_and_merges_settings() {
    let catalog = catalog(&[
        facts("tool:grep", &[], &[], false),
        facts("tool:find", &[], &[], false),
    ]);
    let mut user = user_layer();
    let mut grep = rule(true, "");
    grep.settings
        .insert("lines".to_owned(), serde_json::json!(3));
    user.components.insert("tool:grep".to_owned(), grep);
    user.packages.insert(
        "web".to_owned(),
        BTreeMap::from([("level".to_owned(), serde_json::json!(1))]),
    );
    let mut project = project_layer();
    let mut grep_project = rule(true, "");
    grep_project
        .settings
        .insert("lines".to_owned(), serde_json::json!(5));
    grep_project
        .settings
        .insert("ignore".to_owned(), serde_json::json!(".git"));
    project
        .components
        .insert("tool:grep".to_owned(), grep_project);
    project
        .components
        .insert("tool:find".to_owned(), rule(true, "tool:grep"));
    project.packages.insert(
        "web".to_owned(),
        BTreeMap::from([("level".to_owned(), serde_json::json!(2))]),
    );
    let plan = super::resolve(&catalog, &package_shapes(), &[user, project], "")
        .expect("the layers resolve");
    assert_eq!(plan.order, ["tool:grep", "tool:find"]);
    assert_eq!(
        plan.component_settings["tool:grep"]["lines"],
        serde_json::json!(5)
    );
    assert_eq!(
        plan.component_settings["tool:grep"]["ignore"],
        serde_json::json!(".git")
    );
    assert_eq!(plan.packages["web"]["level"], serde_json::json!(2));
    assert_eq!(plan.mode, "");
}

#[test]
fn a_mode_switch_serves_its_own_generation_and_retires_the_old() {
    let catalog = catalog(&[
        facts("mode:plan", &[], &[], false),
        facts("tool:one", &[], &[], false),
        facts("tool:two", &[], &[], false),
    ]);
    let mut user = user_layer();
    user.modes.insert("plan".to_owned(), "reader".to_owned());
    let mut reader = Preset::default();
    reader
        .components
        .insert("tool:one".to_owned(), rule(true, ""));
    let mut nightly = Preset::default();
    nightly
        .components
        .insert("tool:two".to_owned(), rule(true, ""));
    user.presets.insert("reader".to_owned(), reader);
    user.presets.insert("nightly".to_owned(), nightly);
    let generations = CompositionGenerations::default();
    let first = generations
        .switch(&catalog, &BTreeMap::default(), &[user.clone()], "plan")
        .expect("the first switch swaps");
    assert_eq!(first.id, 1);
    assert_eq!(first.plan.mode, "plan");
    assert_eq!(first.plan.chain, ["reader"]);
    assert_eq!(first.plan.order, ["tool:one"]);
    // A turn captures the generation and finishes on it.
    let inflight = generations.current();
    assert_eq!(inflight.id, 1);
    let refusal = generations
        .switch(&catalog, &BTreeMap::default(), &[user.clone()], "plan")
        .expect_err("the second switch must refuse");
    assert_eq!(refusal, SwitchRefusal::Unchanged);

    user.modes.insert("plan".to_owned(), "nightly".to_owned());
    let second = generations
        .switch(&catalog, &BTreeMap::default(), &[user], "plan")
        .expect("the chain change swaps");
    assert_eq!(second.id, 2);
    assert_eq!(second.plan.order, ["tool:two"]);
    assert_eq!(inflight.plan.order, ["tool:one"]);
    assert_eq!(generations.current().plan.order, ["tool:two"]);
    // The old generation retires when its last holder drops.
    assert_eq!(Arc::strong_count(&first), 2);
    drop(inflight);
    assert_eq!(Arc::strong_count(&first), 1);
    drop(first);
    assert_eq!(Arc::strong_count(&second), 2);
}

#[test]
fn a_failing_check_keeps_the_current_generation() {
    let catalog = catalog(&[facts("tool:one", &[], &["approval"], false)]);
    let mut user = user_layer();
    user.components
        .insert("tool:one".to_owned(), rule(true, ""));
    let generations = CompositionGenerations::default();
    let first = generations
        .switch(&catalog, &BTreeMap::default(), &[user.clone()], "")
        .expect("the clean layer swaps");
    let mut broken = user;
    broken
        .components
        .insert("tool:ghost".to_owned(), rule(true, ""));
    let refusal = generations
        .switch(&catalog, &BTreeMap::default(), &[broken], "")
        .expect_err("the broken layer refuses");
    let SwitchRefusal::Failed(failures) = refusal else {
        panic!("the broken layer must fail the check");
    };
    assert_eq!(failures[0].code, "composition-unknown-component");
    assert_eq!(generations.current().id, first.id);
}

#[test]
fn the_default_generation_serves_an_empty_plan() {
    let generations = CompositionGenerations::default();
    let current = generations.current();
    assert_eq!(current.id, 0);
    assert_eq!(current.fingerprint, 0);
    assert_eq!(current.plan.order, Vec::<String>::new());
}
