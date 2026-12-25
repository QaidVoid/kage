//! The runner: walk the manifest once, run both legs of every case, and
//! hold every failure against the committed data. Recording mode rewrites
//! the goldens from the observed outcomes instead of comparing them.

use crate::clock;
use crate::golden;
use crate::lua_leg;
use crate::manifest::{self, Case, Manifest};
use crate::stav_leg;

/// The test-only environment variable that turns recording mode on.
const RECORD_ENV: &str = "KAGE_PARITY_RECORD";

/// Run every case of `manifest`. Returns one message per failure, each
/// naming its case, or an empty result when the whole harness agrees
/// with the committed data.
///
/// # Errors
///
/// Returns the joined failures when any case drifts.
pub fn run_all(manifest: &Manifest) -> Result<(), String> {
    let recording = std::env::var(RECORD_ENV).is_ok_and(|value| value == "1");
    let failures = manifest::enumeration_failures(manifest, !recording);
    if !failures.is_empty() {
        return Err(failures.join("\n"));
    }
    let mut failures = clock::offset_failures(&manifest.cases);
    for case in &manifest.cases {
        match run_case(case, recording) {
            Ok(case_failures) => failures.extend(case_failures),
            Err(error) => failures.push(error),
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n"))
    }
}

/// Run both legs of `case` and hold them against the golden. In
/// recording mode the observed outcomes rewrite the golden instead.
fn run_case(case: &Case, recording: bool) -> Result<Vec<String>, String> {
    let lua_live = lua_leg::run_case(case)?;
    let stav_live = stav_leg::run_case(case)?;
    if recording {
        golden::record(case, &lua_live, &stav_live)?;
        return Ok(Vec::new());
    }
    let frozen = golden::load(case)?;
    let mut failures = golden::echo_failures(case, &frozen);
    failures.extend(golden::lua_failures(&case.name, &lua_live, &frozen.lua));
    failures.extend(golden::stav_failures(&case.name, &stav_live, &frozen.stav));
    if case.relation.is_empty() {
        match case.expectation.as_str() {
            "shared" => failures.extend(golden::shared_failures(&frozen, &stav_live)),
            "paired" => failures.extend(golden::relation_failures(&frozen)),
            other => failures.push(format!("case {}: unknown expectation {other}", case.name)),
        }
    } else {
        failures.extend(golden::relation_check(case, &frozen));
    }
    Ok(failures)
}
