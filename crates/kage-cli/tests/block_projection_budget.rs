//! The projection paint path, measured in this process: the cost a
//! conversation frame pays to draw a plugin-projected block from the
//! retained cache, plus the peak resident memory the engine's
//! projection machinery adds. The paint path exists so a frame never
//! runs a handler; a change that makes a repaint evaluate, lock
//! contend or allocate visibly must re-measure and reset the budgets
//! deliberately.

#![cfg(target_os = "linux")]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kage_plugin::projections::{
    ProjectionGrants, ProjectionRegistry, StavProjection, snapshot_renderers,
};
use kage_plugin::typed_input::extension::{ConsentV1, Prepared, inspect};
use serde_json::json;

/// Wall-clock ceiling for one batch of 1,000 retained paints. Release
/// runs on one machine (Linux `x86_64`) measured 279 to 296 us per
/// batch, about 290 ns per paint; the budget sits at roughly twice
/// the observed worst batch because CI runners and allocators differ.
const PAINT_BATCH_BUDGET: Duration = Duration::from_micros(600);

/// Peak resident memory (`VmHWM`) ceiling for the whole rehearsal:
/// package check, merge, snapshot and the batches. Release runs
/// measured a flat 7,832 KiB peak for this process, dominated by the
/// test harness itself; the budget sits at four times the observed
/// peak so no machine's harness footprint sits on the line an engine
/// allocation change has to squeeze under.
const MEMORY_BUDGET_KIB: u64 = 32 * 1024;

/// Paints per measured batch; a single retained paint is far below
/// the timer resolution, so the budget pins the batch and the run
/// prints the per-paint figure.
const BATCH: u32 = 1_000;

/// Measured runs per test; the spread between them shows the noise
/// the budgets absorb.
const RUNS: usize = 5;

/// The module of the projection package: the payload struct, the
/// decode, and the `Data` wrapper `toJson` serializes.
const MODULE: &str = r#"struct Card { kind: Str, text: Str, folded: Bool, width: Int = 0 }

fn project(payload: Str) -> Str =
let decoded: Result<Card, Str> = parseJson(payload),
card: Card = match decoded { ok(value) => value, err(..) => fail("the payload is not a card") },
projected: Data = { version = 1, variants = [
  { min_width = 60, folded = card.folded, body = { kind = "key_value", entries = [{ key = "text", value = card.text }] } },
  { min_width = 0, folded = card.folded, body = { kind = "key_value", entries = [{ key = card.text, value = "narrow" }] } }
] }
in toJson(projected)
"#;

/// Peak resident memory of this process so far, the `VmHWM` line of
/// its status file, in KiB.
fn vm_hwm_kib() -> u64 {
    fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|value| value.trim().trim_end_matches("kB").trim().parse().ok())
        .unwrap_or(0)
}

/// The four files of a package whose only handler is a projection,
/// written into `root`.
fn write_package(root: &Path, descriptor: &str, entry: &str, module: &str) {
    fs::create_dir_all(root.join("modules")).unwrap();
    fs::write(
        root.join("kage.plugin.stav"),
        format!("descriptor_version = 1\napi = 1\ncapabilities = [context]\n{descriptor}\n"),
    )
    .unwrap();
    fs::write(root.join("init.stav"), entry).unwrap();
    fs::write(root.join("modules/review.stav"), module).unwrap();
    fs::write(
        root.join("stav.pkg.stav"),
        "name = \"budget\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
}

/// Check one written package exactly as the host loads it.
fn checked(root: &Path, owner: &str) -> Arc<Prepared> {
    let (_, revision) = inspect(root, owner).unwrap();
    let grants: Vec<_> = inspect(root, owner)
        .unwrap()
        .0
        .requests
        .iter()
        .copied()
        .collect();
    let consent = ConsentV1 {
        root,
        owner,
        revision,
        grants: &grants,
    };
    Arc::new(Prepared::new(&consent, &[]).unwrap())
}

/// The granted live projection of `package`, merged as layer one.
fn projected(package: &Arc<Prepared>) -> Arc<StavProjection> {
    let mut registry = ProjectionRegistry::default();
    registry
        .merge_layer(&package.registration().projections, 1)
        .unwrap();
    let owner = package.registration().owner.as_str();
    let grants = ProjectionGrants::all(&[owner]);
    let mut projections =
        snapshot_renderers(&registry, std::slice::from_ref(package), &grants).unwrap();
    assert_eq!(projections.len(), 1, "one merged kind makes one renderer");
    projections.remove(0)
}

/// One cold evaluation to fill the cache, then `BATCH` retained
/// paints, timed. Asserts the evaluation count stayed at one, so the
/// batch measured the paint path and never the handler.
fn measure_paint_batch(projection: &Arc<StavProjection>, payload: &serde_json::Value) -> Duration {
    let mut warm = payload.clone();
    warm.as_object_mut()
        .unwrap()
        .insert("width".into(), json!(80));
    assert!(projection.render(&warm).is_some(), "the cold paint settled");
    let cold = projection.evaluation_count();
    let start = Instant::now();
    for _ in 0..BATCH {
        assert!(
            projection.render(&warm).is_some(),
            "the retained paint settled"
        );
    }
    let elapsed = start.elapsed();
    assert_eq!(
        projection.evaluation_count(),
        cold,
        "a retained paint evaluated the handler; the paint path grew a rerun"
    );
    elapsed
}

/// Five runs of a 1,000-paint batch over a checked, merged and
/// snapshotted projection. Prints the spread so a re-measurement sees
/// the noise the budgets absorb, and asserts the paint path never
/// evaluated the handler.
#[test]
#[ignore = "measures a release build: cargo test --release -p kage-cli --test block_projection_budget -- --ignored"]
fn a_retained_paint_batch_stays_within_its_time_and_memory_budgets() {
    let tmp = tempfile::tempdir().unwrap();
    let root: PathBuf = tmp.path().join("budget");
    write_package(
        &root,
        "projections = {\n  card = { exact_width = true },\n}",
        "import \"./modules/review.stav\" as review\nprojection card { run = review.project }\n",
        MODULE,
    );
    let package = checked(&root, "budget");
    let projection = projected(&package);
    let payload = json!({ "kind": "card", "text": "hello", "folded": false });

    let mut times = Vec::new();
    for run in 1..=RUNS {
        let elapsed = measure_paint_batch(&projection, &payload);
        let peak = vm_hwm_kib();
        eprintln!(
            "run {run}: batch {elapsed:?} ({:?} per paint), peak {peak} KiB",
            elapsed / BATCH
        );
        assert!(
            elapsed <= PAINT_BATCH_BUDGET,
            "run {run} painted {BATCH} frames in {elapsed:?}, over the {PAINT_BATCH_BUDGET:?} budget"
        );
        assert!(
            peak <= MEMORY_BUDGET_KIB,
            "run {run} peaked at {peak} KiB, over the {MEMORY_BUDGET_KIB} KiB budget"
        );
        times.push(elapsed);
    }
    let time_min = *times.iter().min().unwrap();
    let time_max = *times.iter().max().unwrap();
    let spread = time_max.checked_sub(time_min).unwrap();
    eprintln!("summary: batch {time_min:?} to {time_max:?} (spread {spread:?})");
}
