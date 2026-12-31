//! The catalog read path, measured as the shipped command: a full
//! `kage models refresh` against the frozen catalog baseline. The
//! budgets below keep a future catalog format from quietly growing
//! the read path: a change that exceeds them must re-measure and
//! reset them deliberately.

#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Wall-clock ceiling for one refresh. Release runs measured well
/// under a tenth of it; the distance absorbs scheduler noise on
/// shared CI runners, while a read path grown tens of times over
/// still trips it.
const TIME_BUDGET: Duration = Duration::from_millis(300);

/// Ceiling for the peak memory of one refresh, without the files it maps.
/// Release runs of the frozen fixture measured peaks of 1,400 to 2,328
/// KiB; the budget sits roughly twice above them because CI runners and
/// allocators differ, so no machine's peak sits exactly on the line a
/// catalog format change has to squeeze under.
const MEMORY_BUDGET_KIB: u64 = 5 * 1024;

/// Byte length of the frozen fixture: a different catalog must fail
/// the test loudly instead of quietly re-baselining the budgets.
const FROZEN_CATALOG_BYTES: u64 = 246_436;

/// Tool-calling models the frozen catalog exposes across kage's
/// supported providers, which the refresh must report unchanged.
const FROZEN_CATALOG_MODELS: usize = 715;

/// Measured runs per test; the spread between them shows the noise
/// the budgets absorb.
const RUNS: usize = 3;

/// How often a run polls the child's peak memory.
const POLL: Duration = Duration::from_millis(2);

/// The frozen catalog, resolved from the crate's own directory so the
/// test never depends on the working directory.
fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/catalog.json")
}

/// Peak resident memory of `pid` without the files it maps, in KiB: the
/// `VmHWM` line of its status file less the `RssFile` line. How much of the
/// program file counts as resident depends on the page cache, and differs
/// by megabytes between two copies of one binary. `None` once the process
/// is gone, since an exited process has no memory to report.
fn own_peak_kib(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let kib = |name: &str| -> Option<u64> {
        let value = status.lines().find_map(|line| line.strip_prefix(name))?;
        value.trim().trim_end_matches("kB").trim().parse().ok()
    };
    Some(kib("VmHWM:")?.saturating_sub(kib("RssFile:")?))
}

/// One `kage models refresh` of the frozen catalog in a fresh isolated
/// environment, run to exit with its peak memory polled while it
/// lives. Asserts
/// the child succeeded and reported the frozen catalog's model count.
/// Returns the child's wall-clock time from spawn to exit and its
/// peak memory in KiB, without mapped files.
fn measure_refresh() -> (Duration, u64) {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config/kage");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("kage.config.stav"),
        "models.auto_refresh = false\n",
    )
    .unwrap();
    let source = format!("file://{}", fixture_path().display());
    let started = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_kage"))
        .args(["models", "refresh", "--source", &source])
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
        peak = peak.max(own_peak_kib(child.id()));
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
        stdout.starts_with(&format!("wrote {FROZEN_CATALOG_MODELS} models to ")),
        "the refresh reported something else: {stdout}"
    );
    let Some(peak_kib) = peak else {
        panic!("the refresh exited before its peak memory was read");
    };
    (elapsed, peak_kib)
}

/// A full catalog refresh through the shipped command stays within
/// its time and memory budgets. Each run gets its own environment,
/// and the spread of the three runs is printed, so a re-measurement
/// sees the noise the budgets absorb.
#[test]
#[ignore = "measures a release build: cargo test --release -p kage-cli --test catalog_budget -- --ignored"]
fn a_full_catalog_refresh_stays_within_its_time_and_memory_budgets() {
    let fixture = fixture_path();
    assert_eq!(
        std::fs::metadata(&fixture).unwrap().len(),
        FROZEN_CATALOG_BYTES,
        "the frozen catalog changed: re-measure the budgets, then reset them deliberately"
    );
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
