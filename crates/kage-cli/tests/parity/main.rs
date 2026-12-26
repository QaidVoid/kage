#![cfg(target_os = "linux")]
//! The paired parity harness. Every case in the committed manifest runs
//! a Lua fixture through a real plugin runtime and a Stav package
//! through the real Stav host, both in isolated in-process state with
//! the injected clock and entropy, and holds both legs against the
//! committed golden files. The goldens are recorded from the Lua leg
//! and the Stav leg through the test-only `KAGE_PARITY_RECORD`
//! environment variable; the specs never serve as the Lua oracle.

#[path = "clock.rs"]
mod clock;
#[path = "composition/mod.rs"]
#[allow(dead_code)]
mod composition;
#[path = "golden.rs"]
mod golden;
#[path = "lua_leg.rs"]
mod lua_leg;
#[path = "manifest.rs"]
mod manifest;
#[path = "options.rs"]
mod options;
#[path = "runner.rs"]
mod runner;
#[path = "stav_leg.rs"]
mod stav_leg;

// The engine's composition check, compiled into the harness so the
// Stav leg drives the same `check`, `resolve` and generation swap the
// host reaches the composition through. The copy under `composition/`
// carries the engine source minus its unit-test declaration; the
// drift check below holds it against the engine file. The
// `dead_code` allowance covers the engine's test-only helpers that
// nothing here calls.

/// The copy of the engine's composition check tracks the engine file:
/// the engine source minus its unit-test declaration equals the copy,
/// so the harness never drives a stale check.
#[test]
fn the_composition_copy_tracks_the_engine_source() {
    let engine = std::fs::read_to_string(format!(
        "{}/src/engine/composition.rs",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("the engine composition source reads");
    let copy = std::fs::read_to_string(format!(
        "{}/tests/parity/composition/mod.rs",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("the harness composition copy reads");
    let stripped = engine
        .replace("#[cfg(test)]\nmod tests;\n", "")
        .trim_end()
        .to_owned();
    assert_eq!(
        stripped,
        copy.trim_end(),
        "the harness composition copy drifted from the engine source"
    );
}

/// The engine's rehearsal serving, compiled into the harness so the
/// Stav leg drives the same `host_registry`, `resolve_invocation`,
/// `route_key` and `observe_key` entry points the host reaches the
/// registry through. The copy under `rehearsal/` carries the engine
/// source minus its unit-test declaration; the drift check below
/// holds it against the engine file.
mod rehearsal;

/// The copy of the engine's rehearsal serving tracks the engine file:
/// the engine source minus its unit-test declaration equals the copy,
/// so the harness never drives a stale serving.
#[test]
fn the_rehearsal_copy_tracks_the_engine_source() {
    let engine = std::fs::read_to_string(format!(
        "{}/src/engine/rehearsal.rs",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("the engine rehearsal source reads");
    let copy = std::fs::read_to_string(format!(
        "{}/tests/parity/rehearsal/mod.rs",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("the harness rehearsal copy reads");
    let stripped = engine
        .replace("#[cfg(test)]\nmod tests;\n", "")
        .trim_end()
        .to_owned();
    assert_eq!(
        stripped,
        copy.trim_end(),
        "the harness rehearsal copy drifted from the engine source"
    );
}

/// Every harness case matches its golden, and the manifest enumerates
/// the fixture tree completely.
#[test]
fn harness_cases_match_their_goldens() {
    let manifest = manifest::load_manifest();
    if let Err(failures) = runner::run_all(&manifest) {
        panic!("parity harness failures:\n{failures}");
    }
}

/// A deliberately altered copy of a shared expectation fails the
/// Lua-side check and names its case, without touching committed data.
#[test]
fn an_altered_shared_expectation_fails_naming_the_case() {
    let manifest = manifest::load_manifest();
    let case = manifest
        .cases
        .iter()
        .find(|case| case.expectation == "shared")
        .expect("the manifest lists a shared case");
    let live = lua_leg::run_case(case).expect("the lua leg of the shared case runs");
    let mut altered = golden::load(case).expect("the shared case golden loads");
    altered.lua.text = "altered".to_owned();
    altered.lua.structured = serde_json::json!({ "value": "altered" });
    let failures = golden::lua_failures(&altered.case, &live, &altered.lua);
    assert!(
        failures
            .iter()
            .any(|failure| failure.contains(altered.case.as_str())),
        "expected a failure naming {}, got:\n{}",
        altered.case,
        failures.join("\n")
    );
}

/// Altering only the frozen Stav expectation of the relation case in a
/// copy breaks the relation check, which reads the two frozen
/// expectations alone.
#[test]
fn an_altered_stav_expectation_breaks_the_relation() {
    let manifest = manifest::load_manifest();
    let case = manifest
        .cases
        .iter()
        .find(|case| case.expectation == "paired")
        .expect("the manifest lists a paired case");
    let mut altered = golden::load(case).expect("the paired case golden loads");
    let proposal = altered
        .stav
        .proposals
        .first_mut()
        .expect("the frozen stav expectation holds a proposal");
    proposal.push('9');
    let failures = golden::relation_failures(&altered);
    assert!(
        failures
            .iter()
            .any(|failure| failure.contains(altered.case.as_str())),
        "expected a failure naming {}, got:\n{}",
        altered.case,
        failures.join("\n")
    );
}

/// Losing one manifest row reports the orphaned fixture by name, and
/// marking another row skipped reports that case too.
#[test]
fn a_lost_manifest_row_and_a_skip_are_both_reported() {
    let mut manifest = manifest::load_manifest();
    let lost = manifest
        .cases
        .first()
        .expect("the manifest lists a case to drop")
        .name
        .clone();
    manifest.cases.remove(0);
    let skipped = manifest
        .cases
        .first_mut()
        .expect("the manifest keeps a case to mark skipped");
    skipped.skipped = true;
    let name = skipped.name.clone();
    let failures = manifest::enumeration_failures(&manifest, true);
    assert!(
        failures
            .iter()
            .any(|failure| failure.contains(lost.as_str())),
        "expected a failure naming the orphaned fixture {lost}, got:\n{}",
        failures.join("\n")
    );
    assert!(
        failures
            .iter()
            .any(|failure| failure.contains(name.as_str()) && failure.contains("skipped")),
        "expected a failure naming the skipped case {name}, got:\n{}",
        failures.join("\n")
    );
}
