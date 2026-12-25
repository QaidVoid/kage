//! Drift checks binding the parity inventory test entries to the tests
//! the crate actually compiles, via a source walker.

#[path = "parity_common/mod.rs"]
mod common;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use common::{
    ExcludedFileEntry, ExclusionRuleEntry, Inventory, crate_root, enumerate_tests,
    exclusion_reason, load_inventory, marker_hits, rs_files_under,
};

type Failures = Vec<String>;

/// Read a crate-relative file.
fn read_crate_file(rel: &str) -> Option<String> {
    fs::read_to_string(crate_root().join(rel)).ok()
}

fn enumerated_names_by_file() -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for e in enumerate_tests() {
        out.entry(e.name).or_default().insert(e.file);
    }
    out
}

fn walker_coverage_failures(inv: &Inventory) -> Failures {
    let mut out = duplicate_inventory_names(inv);
    let files_for_name = enumerated_names_by_file();
    for t in &inv.tests {
        match files_for_name.get(&t.test) {
            None => out.push(format!(
                "inventory test {} does not exist in the source tree",
                t.test
            )),
            Some(files) => {
                if files.iter().all(|f| exclusion_reason(inv, f).is_some()) {
                    let listed: Vec<&str> = files.iter().map(String::as_str).collect();
                    out.push(format!(
                        "inventory test {} only exists in excluded files ({})",
                        t.test,
                        listed.join(", ")
                    ));
                }
            }
        }
    }
    for (name, files) in &files_for_name {
        let unexcluded: Vec<&String> = files
            .iter()
            .filter(|f| exclusion_reason(inv, f).is_none())
            .collect();
        let covered = inv.tests.iter().any(|t| &t.test == name);
        if !unexcluded.is_empty() && !covered {
            let files: Vec<&str> = unexcluded.iter().map(|f| f.as_str()).collect();
            out.push(format!(
                "enumerated test {name} in {} has no inventory entry",
                files.join(", ")
            ));
        }
    }
    out
}

fn duplicate_inventory_names(inv: &Inventory) -> Failures {
    let mut counts: BTreeMap<&String, usize> = BTreeMap::new();
    for t in &inv.tests {
        *counts.entry(&t.test).or_default() += 1;
    }
    counts
        .into_iter()
        .filter(|(_, n)| *n > 1)
        .map(|(name, n)| format!("inventory test {name} is listed {n} times"))
        .collect()
}

fn disposition_failures(inv: &Inventory) -> Failures {
    let mut out = Vec::new();
    for t in &inv.tests {
        match t.disposition.as_str() {
            "internal" => {
                if t.reason.as_ref().is_none_or(|r| r.trim().is_empty()) {
                    out.push(format!("internal test {} carries no reason", t.test));
                }
            }
            "paired" | "gate" | "successor" => {
                if t.target.as_ref().is_none_or(|r| r.trim().is_empty()) {
                    out.push(format!(
                        "{} test {} carries no owning task",
                        t.disposition, t.test
                    ));
                }
            }
            other => out.push(format!(
                "test {} carries unknown disposition {other}",
                t.test
            )),
        }
    }
    out
}

fn exclusion_marker_failures(inv: &Inventory) -> Failures {
    let mut out = Vec::new();
    for f in &inv.excluded_files {
        match read_crate_file(&f.path) {
            None => out.push(format!("excluded file {} does not exist", f.path)),
            Some(text) => {
                let hits = marker_hits(&text);
                if !hits.is_empty() {
                    out.push(format!(
                        "excluded file {} uses Lua markers: {}",
                        f.path,
                        hits.join(", ")
                    ));
                }
            }
        }
    }
    for r in &inv.exclusion_rules {
        let base = r.path_prefix.trim_end_matches('/');
        let dir = crate_root().join(base);
        if dir.is_dir() {
            scan_rule_over(&dir, r, &mut out);
            continue;
        }
        // A file-shape prefix such as `tests/parity_` names a path
        // pattern, not one directory: scan every crate file whose
        // relative path carries the prefix, or the rule could never
        // flag a marker in the files it excludes.
        scan_rule_over_prefixed(&crate_root(), r, Some(base), &mut out);
    }
    out
}

/// Scan every Rust file under `root` for Lua markers on behalf of the
/// exclusion rule `rule`. When `path_prefix` is set, only files whose
/// relative path starts with it are scanned.
fn scan_rule_over(root: &Path, rule: &ExclusionRuleEntry, out: &mut Vec<String>) {
    scan_rule_over_prefixed(root, rule, None, out);
}

fn scan_rule_over_prefixed(
    root: &Path,
    rule: &ExclusionRuleEntry,
    path_prefix: Option<&str>,
    out: &mut Vec<String>,
) {
    for file in rs_files_under(root) {
        let rel = file
            .strip_prefix(crate_root())
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        if let Some(prefix) = path_prefix
            && !rel.starts_with(prefix)
        {
            continue;
        }
        if let Ok(text) = fs::read_to_string(&file) {
            let hits = marker_hits(&text);
            if !hits.is_empty() {
                out.push(format!(
                    "file {rel} excluded by rule {} uses Lua markers: {}",
                    rule.path_prefix,
                    hits.join(", ")
                ));
            }
        }
    }
}

#[test]
fn the_inventory_names_every_compiled_test_once() {
    let inv = load_inventory();
    let failures = walker_coverage_failures(&inv);
    assert!(
        failures.is_empty(),
        "walker coverage drift:\n{}",
        failures.join("\n")
    );
}

#[test]
fn every_inventory_disposition_carries_its_provenance() {
    let inv = load_inventory();
    let failures = disposition_failures(&inv);
    assert!(
        failures.is_empty(),
        "disposition drift:\n{}",
        failures.join("\n")
    );
}

#[test]
fn excluded_files_load_no_lua() {
    let inv = load_inventory();
    let failures = exclusion_marker_failures(&inv);
    assert!(
        failures.is_empty(),
        "exclusion marker drift:\n{}",
        failures.join("\n")
    );
}

#[test]
fn a_duplicated_inventory_test_is_reported_by_name() {
    let mut inv = load_inventory();
    let name = inv
        .tests
        .first()
        .expect("inventory has test entries")
        .test
        .clone();
    let duplicate = inv
        .tests
        .iter()
        .find(|t| t.test == name)
        .expect("entry exists")
        .clone();
    inv.tests.push(duplicate);
    let failures = walker_coverage_failures(&inv);
    assert!(
        failures.iter().any(|f| f.contains(&name)),
        "expected drift naming {name}, got:\n{}",
        failures.join("\n")
    );
}

#[test]
fn a_renamed_test_is_reported_as_missing_from_the_tree() {
    const BOGUS: &str = "x_unlisted_drift_renamed_test";
    let mut inv = load_inventory();
    let entry = inv.tests.first_mut().expect("inventory has test entries");
    entry.test = BOGUS.to_string();
    let failures = walker_coverage_failures(&inv);
    assert!(
        failures
            .iter()
            .any(|f| f.contains(BOGUS) && f.contains("does not exist")),
        "expected drift naming {BOGUS}, got:\n{}",
        failures.join("\n")
    );
}

#[test]
fn an_empty_internal_reason_is_reported_by_name() {
    let mut inv = load_inventory();
    let entry = inv
        .tests
        .iter_mut()
        .find(|t| t.disposition == "internal")
        .expect("inventory has internal entries");
    let name = entry.test.clone();
    entry.reason = Some(String::new());
    let failures = disposition_failures(&inv);
    assert!(
        failures.iter().any(|f| f.contains(&name)),
        "expected drift naming {name}, got:\n{}",
        failures.join("\n")
    );
}

#[test]
fn a_marker_inside_an_excluded_file_is_reported() {
    let mut inv = load_inventory();
    inv.excluded_files.clear();
    inv.exclusion_rules.clear();
    inv.excluded_files.push(ExcludedFileEntry {
        path: "src/api.rs".to_string(),
        reason: "drift probe".to_string(),
    });
    let failures = exclusion_marker_failures(&inv);
    assert!(
        failures
            .iter()
            .any(|f| f.contains("src/api.rs") && f.contains("Lua markers")),
        "expected marker drift naming src/api.rs, got:\n{}",
        failures.join("\n")
    );
}

#[test]
fn the_marker_scan_ignores_comments_and_strings() {
    assert!(marker_hits("fn main() { let x = 1; }").is_empty());
    assert!(marker_hits("// PluginRuntime in a doc comment\n").is_empty());
    assert!(marker_hits("let s = r#\"PluginRuntime inside raw lua\"#;").is_empty());
    assert_eq!(
        marker_hits("let r = PluginRuntime::new();"),
        vec!["PluginRuntime"]
    );
}

#[test]
fn an_unreachable_excluded_file_is_reported() {
    let mut inv = load_inventory();
    inv.excluded_files.clear();
    inv.exclusion_rules.clear();
    inv.excluded_files.push(ExcludedFileEntry {
        path: "src/does_not_exist.rs".to_string(),
        reason: "drift probe".to_string(),
    });
    let failures = exclusion_marker_failures(&inv);
    assert!(
        failures.iter().any(|f| f.contains("does not exist")),
        "expected missing file drift, got:\n{}",
        failures.join("\n")
    );
}
