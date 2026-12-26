#![cfg(target_os = "linux")]
//! Mode-switch latency budget for the composition generations, measured
//! in this process against wall-clock spans. The measured stage is one
//! full switch preparation: the composition documents decode, the
//! check runs, the plan resolves and the fingerprint seals a
//! generation. The measured accept is the swap itself, the same
//! documents under the new active mode. The reference is the staged
//! publish of the settings pipeline, whose pinned release run measured
//! 2.119 ms staged and 0.353 ms submission-to-accept.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Instant;

use kage_plugin::typed_input::composition as plugin_composition;
use kage_plugin::typed_input::composition::Roots;

#[path = "parity/composition/mod.rs"]
#[allow(dead_code)]
mod composition;

use composition::{CatalogFacts, ComponentFacts, SettingKind, SettingShape};

/// Repetitions of each measurement, so a re-measurement sees the
/// spread the budgets absorb.
const RUNS: usize = 5;

/// One full switch preparation per run: decode, check, plan,
/// fingerprint. Release runs on one machine (Linux `x86_64`) measured
/// 350 to 915 us, cold first run included, under half the 2.119 ms
/// staged-publish reference. The budget holds the run at that
/// reference.
const STAGE_BUDGET_US: u128 = 2_119;

/// The swap itself, the same layers under the new active mode. Release
/// runs measured 7 to 12 us, far under the 0.353 ms
/// submission-to-accept reference. The budget holds the run at that
/// reference.
const ACCEPT_BUDGET_US: u128 = 353;

/// The component facts the switch checks against: the review tools,
/// their ordering only, and the `mode:review` id the mode binding
/// names.
fn facts() -> CatalogFacts {
    let ids = [
        "review:notes",
        "review:diff",
        "review:publish",
        "review:checks",
        "review:mirror",
        "mode:review",
    ];
    CatalogFacts {
        components: ids
            .into_iter()
            .map(|id| ComponentFacts {
                id: id.to_owned(),
                requires: Vec::new(),
                owns: Vec::new(),
                protected: false,
            })
            .collect(),
    }
}

/// The package settings shapes the switch validates against: one
/// package with one integer field.
fn shapes() -> BTreeMap<String, BTreeMap<String, SettingShape>> {
    let mut fields = BTreeMap::new();
    fields.insert(
        "depth".to_owned(),
        SettingShape {
            kind: SettingKind::Int,
            values: Vec::new(),
        },
    );
    let mut out = BTreeMap::new();
    out.insert("review-kit".to_owned(), fields);
    out
}

/// The two composition documents of one root: the user layer wires the
/// review chain and binds `review` to its preset; the project layer
/// adds one component and re-points the package field.
fn write_documents(root: &Path) {
    fs::create_dir_all(root.join(".kage")).unwrap();
    fs::write(
        root.join(plugin_composition::FILE_NAME),
        r#"
component "review:notes" { enable = true }
component "review:diff" { after = "review:notes" }
component "review:publish" { after = "review:diff", settings = { depth = 3 } }
mode "review" { preset = "focused" }
preset "focused" {
  component "review:checks" { enable = true }
}
packages = { review-kit = { depth = 2 } }
"#,
    )
    .unwrap();
    fs::write(
        root.join(".kage").join(plugin_composition::FILE_NAME),
        r#"
component "review:mirror" { enable = true }
packages = { review-kit = { depth = 4 } }
"#,
    )
    .unwrap();
}

/// The decoded layers of `root`, user layer first.
///
/// # Panics
///
/// Panics when the frozen documents stop decoding.
fn layers(root: &Path) -> Vec<composition::Layer> {
    let documents = plugin_composition::resolve(&Roots {
        user: Some(root),
        project: Some(root),
    })
    .expect("the frozen documents decode");
    let mut out = Vec::new();
    for (origin, doc) in [
        (composition::Origin::User, documents.user),
        (composition::Origin::Project, documents.project),
    ] {
        let Some(doc) = doc else { continue };
        let decoded = &doc.composition;
        out.push(composition::Layer {
            origin,
            revision: doc.revision,
            locations: doc.locations,
            components: decoded
                .components
                .iter()
                .map(|(id, rule)| {
                    (
                        id.clone(),
                        composition::Rule {
                            enable: rule.enable,
                            after: rule.after.clone(),
                            settings: rule
                                .settings
                                .as_object()
                                .map(|entries| {
                                    entries
                                        .iter()
                                        .map(|(field, value)| (field.clone(), value.clone()))
                                        .collect()
                                })
                                .unwrap_or_default(),
                        },
                    )
                })
                .collect(),
            presets: decoded
                .presets
                .iter()
                .map(|(name, preset)| {
                    (
                        name.clone(),
                        composition::Preset {
                            base: preset.base.clone(),
                            components: preset
                                .components
                                .iter()
                                .map(|(id, rule)| {
                                    (
                                        id.clone(),
                                        composition::Rule {
                                            enable: rule.enable,
                                            after: rule.after.clone(),
                                            settings: rule
                                                .settings
                                                .as_object()
                                                .map(|entries| {
                                                    entries
                                                        .iter()
                                                        .map(|(k, v)| (k.clone(), v.clone()))
                                                        .collect()
                                                })
                                                .unwrap_or_default(),
                                        },
                                    )
                                })
                                .collect(),
                        },
                    )
                })
                .collect(),
            modes: decoded
                .modes
                .iter()
                .map(|(name, binding)| (name.clone(), binding.preset.clone()))
                .collect(),
            packages: decoded
                .packages
                .iter()
                .map(|(name, value)| {
                    (
                        name.clone(),
                        value
                            .as_object()
                            .map(|entries| {
                                entries
                                    .iter()
                                    .map(|(field, value)| (field.clone(), value.clone()))
                                    .collect()
                            })
                            .unwrap_or_default(),
                    )
                })
                .collect(),
        });
    }
    out
}

/// Every run stages both documents into the first generation and
/// accepts the mode switch into the second, each span inside its
/// budget.
#[test]
#[ignore = "measures a release build: cargo test --release -p kage-cli --test mode_switch_budget -- --ignored"]
fn a_mode_switch_stages_and_accepts_within_its_budget() {
    let root = tempfile::tempdir().unwrap();
    write_documents(root.path());
    let catalog = facts();
    let package_shapes = shapes();
    for run in 1..=RUNS {
        let generations = composition::CompositionGenerations::default();
        let stage_started = Instant::now();
        let layer_list = layers(root.path());
        generations
            .switch(&catalog, &package_shapes, &layer_list, "")
            .expect("the initial stage accepts");
        let staged = stage_started.elapsed();

        let accept_started = Instant::now();
        let generation = generations
            .switch(&catalog, &package_shapes, &layer_list, "review")
            .expect("the switch accepts");
        let accepted = accept_started.elapsed();

        assert_eq!(
            generation.id, 2,
            "run {run}: the switch must serve its own generation"
        );
        assert!(
            staged.as_micros() <= STAGE_BUDGET_US,
            "run {run} staged in {} us, over the {STAGE_BUDGET_US} us budget",
            staged.as_micros()
        );
        assert!(
            accepted.as_micros() <= ACCEPT_BUDGET_US,
            "run {run} accepted in {} us, over the {ACCEPT_BUDGET_US} us budget",
            accepted.as_micros()
        );
    }
}
