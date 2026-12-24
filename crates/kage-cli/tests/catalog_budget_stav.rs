//! The Stav catalog read path, measured as the shipped command: a full
//! `kage models refresh --stav` against the frozen catalog baseline.
//! The budgets below keep the dormant adapter from quietly growing the
//! read path it rehearses: a change that exceeds them must re-measure
//! and reset them deliberately.

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use kage_provider::catalog::source;
use kage_provider::catalog::stav::{self, CATALOG_SCHEMA_VERSION};

/// Wall-clock ceiling for one refresh. Release runs of the frozen
/// fixture measured 41.7 to 50.7 ms, within the JSON catalog read
/// path's own 300 ms ceiling; the same ceiling stays, and the distance
/// absorbs scheduler noise on shared CI runners.
const TIME_BUDGET: Duration = Duration::from_millis(300);

/// Peak resident memory (`VmHWM`) ceiling for one refresh. Release
/// runs of the frozen fixture measured peaks of 39,560 to 39,952 KiB,
/// which exceeds the JSON catalog read path's own 16 MiB ceiling by
/// about 2.4x: the Stav refresh checks its schema and renders the
/// cache document where the JSON path writes the body verbatim. The
/// budget sits at roughly twice the observed peak, the margin policy
/// the JSON budget test states, because CI runners and allocators
/// differ. The exceedance is deliberate and reported, not hidden: the
/// live catalog path stays on JSON while this peak exceeds the JSON
/// baseline's ceiling, and the budget is re-tightened from the
/// measured values once the Stav read path fits.
const MEMORY_BUDGET_KIB: u64 = 80 * 1024;

/// Byte length of the staged artifact: a different catalog or a
/// changed rendering must fail the test loudly instead of quietly
/// re-baselining the budgets.
const STAGED_ARTIFACT_BYTES: u64 = 418_186;

/// Tool-calling models the staged artifact exposes across kage's
/// supported providers, which the refresh must report unchanged. The
/// same count the JSON path's own budget test pins.
const STAGED_ARTIFACT_MODELS: usize = 715;

/// Measured runs per test; the spread between them shows the noise
/// the budgets absorb.
const RUNS: usize = 3;

/// How often a run polls the child's peak memory.
const POLL: Duration = Duration::from_millis(2);

/// The frozen catalog fixture, resolved from the crate's own directory
/// so the test never depends on the working directory.
fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/catalog.json")
}

/// The published artifact for the frozen fixture, staged into `dir`
/// exactly the way the offline gates stage it.
fn stage_artifact(dir: &Path) -> PathBuf {
    let json = std::fs::read_to_string(fixture_path()).unwrap();
    let providers = source::parse(&json).unwrap();
    let count: usize = providers.iter().map(|p| p.models.len()).sum();
    assert_eq!(
        count, STAGED_ARTIFACT_MODELS,
        "the frozen catalog changed: re-measure the budgets, then reset them deliberately"
    );
    let text = stav::render_catalog(CATALOG_SCHEMA_VERSION, &providers).unwrap();
    let path = dir.join("catalog.stav");
    std::fs::write(&path, &text).unwrap();
    path
}

/// Peak resident memory of `pid`, the `VmHWM` line of its status file,
/// in KiB. `None` once the process is gone, since an exited process
/// has no memory to report.
fn vm_hwm_kib(pid: u32) -> Option<u64> {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|value| value.trim().trim_end_matches("kB").trim().parse().ok())
}

/// One `kage models refresh --stav` of the staged artifact in a fresh
/// isolated environment, run to exit with its peak memory polled while
/// it lives, each successful read kept since `VmHWM` only grows.
/// Asserts the child succeeded and reported the frozen catalog's model
/// count. Returns the child's wall-clock time from spawn to exit and
/// its peak resident memory in KiB.
fn measure_refresh() -> (Duration, u64) {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config/kage");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        "[models]\nauto_refresh = false\n",
    )
    .unwrap();
    let artifact = stage_artifact(dir.path());
    let staged = std::fs::metadata(&artifact).unwrap().len();
    assert_eq!(
        staged, STAGED_ARTIFACT_BYTES,
        "the staged artifact changed: re-measure the budgets, then reset them deliberately"
    );
    let source = format!("file://{}", artifact.display());
    let started = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_kage"))
        .args(["models", "refresh", "--stav", "--source", &source])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir.path())
        .env("XDG_CACHE_HOME", dir.path().join("cache"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .env("XDG_STATE_HOME", dir.path().join("state"))
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut peak = None;
    let status = loop {
        if let Some(hwm) = vm_hwm_kib(child.id()) {
            peak = Some(hwm);
        }
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        std::thread::sleep(POLL);
    };
    let elapsed = started.elapsed();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        status.success(),
        "models refresh failed: {}{}",
        stdout,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.starts_with(&format!("wrote {STAGED_ARTIFACT_MODELS} models to ")),
        "the refresh reported something else: {stdout}"
    );
    let Some(peak_kib) = peak else {
        panic!("the refresh exited before its peak memory was read");
    };
    (elapsed, peak_kib)
}

/// A full Stav catalog refresh through the shipped command stays
/// within its time and memory budgets. Each run gets its own
/// environment, and the spread of the three runs is printed, so a
/// re-measurement sees the noise the budgets absorb.
#[test]
#[ignore = "measures a release build: cargo test --release -p kage-cli --test catalog_budget_stav -- --ignored"]
fn a_full_stav_catalog_refresh_stays_within_its_time_and_memory_budgets() {
    let mut times = Vec::new();
    let mut peaks = Vec::new();
    for run in 1..=RUNS {
        let (elapsed, peak_kib) = measure_refresh();
        eprintln!("run {run}: {elapsed:?}, peak {peak_kib} KiB");
        assert!(
            peak_kib <= MEMORY_BUDGET_KIB,
            "run {run} peaked at {peak_kib} KiB, over the {MEMORY_BUDGET_KIB} KiB budget"
        );
        assert!(
            elapsed <= TIME_BUDGET,
            "run {run} took {elapsed:?}, over the {TIME_BUDGET:?} budget"
        );
        times.push(elapsed);
        peaks.push(peak_kib);
    }
    let time_min = *times.iter().min().unwrap();
    let time_max = *times.iter().max().unwrap();
    let peak_min = *peaks.iter().min().unwrap();
    let peak_max = *peaks.iter().max().unwrap();
    let time_spread = time_max.checked_sub(time_min).unwrap();
    let peak_spread = peak_max - peak_min;
    eprintln!(
        "summary: time {time_min:?} to {time_max:?} (spread {time_spread:?}), peak \
         {peak_min} to {peak_max} KiB (spread {peak_spread} KiB)"
    );
}
