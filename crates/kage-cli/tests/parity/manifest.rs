//! The committed manifest enumerating the harness cases, and the
//! enumeration checks over it. The manifest drives every case walk: the
//! runner fails when a case misses its fixture or its golden, when a
//! case is marked skipped, and when a fixture directory carries no
//! manifest row.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// The fixed clock and entropy the harness injects into both legs.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Inputs {
    /// Fixed instant of the injected clock, in seconds.
    pub epoch_secs: i64,
    /// Fixed zone offset of the injected clock, seconds east of UTC.
    pub offset_secs: i32,
    /// Seed of the injected entropy generator.
    pub seed: u64,
}

/// One harness case: a Lua fixture, a Stav package, and a golden file.
#[derive(Clone, Debug, Deserialize)]
pub struct Case {
    /// Case name in kebab case, also the fixture directory name.
    pub name: String,
    /// `shared` when both legs produce one equal value, `paired` when
    /// the legs produce related pieces.
    pub expectation: String,
    /// Stav package owner, equal to the materialized directory name.
    pub owner: String,
    /// Lua fixture file name inside the `lua` fixture directory.
    pub lua_fixture: String,
    /// Lua command the harness invokes as the case entry point.
    pub lua_command: String,
    /// Qualified Stav command the harness offers as the case entry
    /// point.
    pub stav_command: String,
    /// Fixed clock and entropy injected into both legs.
    pub inputs: Inputs,
    /// Delta minutes the paired legs fan out over. Empty for cases
    /// without deltas.
    #[serde(default)]
    pub deltas: Vec<i64>,
    /// Golden file name inside the case fixture directory.
    pub golden: String,
    /// Whether the case is skipped. The runner fails on any skipped
    /// case, so a committed row must never set this.
    #[serde(default)]
    pub skipped: bool,
}

/// The committed enumeration of the harness cases.
#[derive(Debug, Deserialize)]
pub struct Manifest {
    /// One row per case.
    pub cases: Vec<Case>,
}

/// Absolute path of the fixture root.
#[must_use]
pub fn fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("parity")
        .join("fixtures")
}

/// Absolute path of the fixture directory of `case`.
#[must_use]
pub fn fixture_dir(case: &Case) -> PathBuf {
    fixtures_root().join(&case.name)
}

/// Absolute path of the manifest fixture.
#[must_use]
pub fn manifest_path() -> PathBuf {
    fixtures_root().join("manifest.json")
}

/// Load the manifest fixture, failing the test on read or parse errors.
#[must_use]
pub fn load_manifest() -> Manifest {
    let path = manifest_path();
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).expect("parse the parity harness manifest")
}

/// Every fixture directory under the fixtures root, by name.
#[must_use]
pub fn fixture_dirs() -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Ok(entries) = fs::read_dir(fixtures_root()) else {
        return out;
    };
    for entry in entries.flatten() {
        if entry.path().is_dir()
            && let Some(name) = entry.file_name().to_str()
        {
            out.insert(name.to_owned());
        }
    }
    out
}

/// The input line the harness hands both legs: the clock and entropy
/// values, then the deltas joined with commas, or a dash when the case
/// carries none.
#[must_use]
pub fn hook_input(case: &Case) -> String {
    let deltas = if case.deltas.is_empty() {
        "-".to_owned()
    } else {
        case.deltas
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",")
    };
    format!(
        "{} {} {} {deltas}",
        case.inputs.epoch_secs, case.inputs.offset_secs, case.inputs.seed
    )
}

/// The enumeration failures of `manifest`. Golden files are only
/// required when `goldens` is set, so a recording run can create them.
#[must_use]
pub fn enumeration_failures(manifest: &Manifest, goldens: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut rows = BTreeSet::new();
    for case in &manifest.cases {
        if !rows.insert(case.name.clone()) {
            out.push(format!("manifest case {} is listed twice", case.name));
        }
        if case.skipped {
            out.push(format!("case {} is marked skipped", case.name));
        }
        let dir = fixture_dir(case);
        if !dir.is_dir() {
            out.push(format!(
                "case {} has no fixture directory {}",
                case.name,
                dir.display()
            ));
            continue;
        }
        let lua = dir.join("lua").join(&case.lua_fixture);
        if !lua.is_file() {
            out.push(format!(
                "case {} has no lua fixture {}",
                case.name,
                lua.display()
            ));
        }
        let stav = dir.join("stav");
        if !stav.is_dir() {
            out.push(format!(
                "case {} has no stav fixture directory {}",
                case.name,
                stav.display()
            ));
        }
        let golden = dir.join(&case.golden);
        if goldens && !golden.is_file() {
            out.push(format!(
                "case {} has no golden file {}",
                case.name,
                golden.display()
            ));
        }
    }
    for dir in fixture_dirs() {
        if !rows.contains(&dir) {
            out.push(format!("fixture directory {dir} has no manifest row"));
        }
    }
    out
}
