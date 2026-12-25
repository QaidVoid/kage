//! Drift checks binding the parity inventory fixture to the live
//! plugin surface, the generated Lua stub, and the task registry
//! declared inside the fixture itself.

#[path = "parity_common/mod.rs"]
mod common;

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use common::{
    FuncCap, GRANT_CLASSES, Inventory, load_inventory, load_stub, stub_facts,
    surface_capability_variants, surface_events, surface_funcs, surface_index,
};

/// Function entries the inventory must split per session identity.
const SPLIT_SESSION_FUNCTIONS: &[&str] = &["kage.session.fork", "kage.session.fork_to"];

/// Capabilities whose removal rows must be tagged as hook removal.
const HOOK_REMOVAL_CAPABILITIES: &[&str] =
    &["kage.on", "kage.api.autocmd_del", "kage.api.augroup_del"];

/// Capabilities whose removal rows must be tagged as key binding removal.
const KEYBINDING_REMOVAL_CAPABILITIES: &[&str] = &[
    "kage.keymap.del",
    "kage.api.keymap_del",
    "kage.register_keybinding",
];

/// The renderer capability whose removal row must be tagged.
const RENDERER_REMOVAL_CAPABILITY: &str = "kage.register_block_renderer";

/// Dialog context tags every blocking dialog capability must carry.
const DIALOG_TAGS: &[&str] = &[
    "dialog-command-key",
    "dialog-driven-task",
    "dialog-timer-hook",
];

/// The blocking dialog capabilities that carry the dialog tags.
const DIALOG_CAPABILITIES: &[&str] = &[
    "kage.ui.select",
    "kage.ui.confirm",
    "kage.ui.input",
    "kage.ui.editor",
];

/// The read capability whose grant rows must carry the shared case ids.
const READ_CAPABILITY: &str = "kage.fs.read";

/// Case ids every read grant row set must cover.
const READ_CASE_IDS: &[&str] = &[
    "fs-read-workspace-no-grant",
    "fs-read-other-root-no-grant",
    "fs-read-other-root-granted",
    "fs-read-credential-path-inside-workspace",
    "fs-read-granted-root-key-file",
];

/// Control case ids every read grant row set must cover.
const READ_CONTROL_IDS: &[&str] = &[
    "fs-read-credential-path-ordinary-control",
    "fs-read-granted-root-ordinary-file",
];

type Failures = Vec<String>;

fn to_set<'a, I: Iterator<Item = &'a String>>(iter: I) -> BTreeSet<String> {
    iter.cloned().collect()
}

fn set_diff(label: &str, expected: &BTreeSet<String>, actual: &BTreeSet<String>) -> Failures {
    let mut out = Vec::new();
    for name in expected.difference(actual) {
        out.push(format!("{label}: inventory is missing {name}"));
    }
    for name in actual.difference(expected) {
        out.push(format!("{label}: inventory lists unknown {name}"));
    }
    out
}

fn duplicate_names<I: IntoIterator<Item = String>>(iter: I) -> Failures {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for name in iter {
        *counts.entry(name).or_default() += 1;
    }
    counts
        .into_iter()
        .filter(|(_, n)| *n > 1)
        .map(|(name, n)| format!("{name} is listed {n} times"))
        .collect()
}

fn capability_grant_tag(inv: &Inventory, capability: &str, tag: &str) -> bool {
    inv.capabilities
        .iter()
        .filter(|c| c.name == capability)
        .flat_map(|c| c.grants.iter())
        .any(|g| g.tag.as_deref() == Some(tag))
}

fn capability_grant_case_ids(inv: &Inventory, capability: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for c in inv.capabilities.iter().filter(|c| c.name == capability) {
        for g in &c.grants {
            if let Some(id) = &g.case_id {
                out.insert(id.clone());
            }
        }
    }
    out
}

fn capability_grant_control_ids(inv: &Inventory, capability: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for c in inv.capabilities.iter().filter(|c| c.name == capability) {
        for g in &c.grants {
            if let Some(id) = &g.control_case_id {
                out.insert(id.clone());
            }
        }
    }
    out
}

fn surface_coverage_failures(inv: &Inventory) -> Failures {
    let mut out = duplicate_names(
        inv.capabilities
            .iter()
            .map(|c| format!("capability {} ({})", c.name, c.kind)),
    );
    let inv_funcs: BTreeSet<String> = inv
        .capabilities
        .iter()
        .filter(|c| c.kind == "function")
        .map(|c| c.name.clone())
        .collect();
    let expected_funcs: BTreeSet<String> = surface_funcs().into_iter().map(|f| f.path).collect();
    out.extend(set_diff("function surface", &expected_funcs, &inv_funcs));
    let inv_events: BTreeSet<String> = inv
        .capabilities
        .iter()
        .filter(|c| c.kind == "event")
        .map(|c| c.name.clone())
        .collect();
    let expected_events: BTreeSet<String> = surface_events().into_iter().collect();
    out.extend(set_diff("event surface", &expected_events, &inv_events));
    let index = surface_index();
    for c in inv.capabilities.iter().filter(|c| c.kind == "function") {
        match index.func_cap(&c.name) {
            FuncCap::Unknown => out.push(format!(
                "function surface: inventory lists unknown {}",
                c.name
            )),
            FuncCap::Ungated if c.cap.is_some() => {
                out.push(format!(
                    "capability {}: fixture gating is {:?} but the surface gates with nothing",
                    c.name, c.cap
                ));
            }
            FuncCap::Gated(surface_cap) if c.cap.as_deref() != Some(surface_cap.as_str()) => {
                out.push(format!(
                    "capability {}: fixture gating is {:?} but the surface gates with {:?}",
                    c.name,
                    c.cap,
                    Some(surface_cap)
                ));
            }
            _ => {}
        }
    }
    for required in SPLIT_SESSION_FUNCTIONS {
        if !inv_funcs.contains(*required) {
            out.push(format!(
                "function surface: inventory lacks the split entry {required}"
            ));
        }
    }
    out
}

fn stub_coverage_failures(inv: &Inventory) -> Failures {
    let facts = stub_facts(&load_stub());
    let mut out = Vec::new();
    let inv_funcs: BTreeSet<String> = inv
        .capabilities
        .iter()
        .filter(|c| c.kind == "function")
        .map(|c| c.name.clone())
        .collect();
    let stub_funcs: BTreeSet<String> = facts.functions.iter().cloned().collect();
    out.extend(set_diff("stub functions", &inv_funcs, &stub_funcs));
    let inv_events: BTreeSet<String> = inv
        .capabilities
        .iter()
        .filter(|c| c.kind == "event")
        .map(|c| c.name.clone())
        .collect();
    let stub_events: BTreeSet<String> = facts.event_variants.iter().cloned().collect();
    out.extend(set_diff("stub events", &inv_events, &stub_events));
    let cap_names: BTreeSet<String> = inv.capabilities.iter().map(|c| c.name.clone()).collect();
    let table_names: BTreeSet<String> = inv
        .capabilities
        .iter()
        .filter(|c| c.kind == "table")
        .map(|c| c.name.clone())
        .collect();
    let field_names: BTreeSet<String> = facts.field_names.iter().cloned().collect();
    for decl in &facts.declarations {
        let justified = table_names.contains(decl)
            || cap_names
                .iter()
                .any(|name| name.starts_with(&format!("{decl}.")));
        if !justified {
            out.push(format!(
                "stub declares namespace {decl} that no capability entry justifies"
            ));
        }
    }
    for table in &table_names {
        let declared = facts.declarations.contains(table);
        let parent_leaf = table.rsplit('.').next().unwrap_or(table);
        let parent = table
            .strip_suffix(&format!(".{parent_leaf}"))
            .unwrap_or("kage");
        let parent_declared = facts.declarations.iter().any(|d| d == parent);
        let rendered_as_field = parent_declared && field_names.contains(parent_leaf);
        if !declared && !rendered_as_field {
            out.push(format!(
                "table capability {table} has neither a stub namespace declaration nor a parent field"
            ));
        }
    }
    if !facts.actions_class {
        out.push("stub lacks the kage.Actions class declaration".to_string());
    }
    if !facts.action_scroll_field {
        out.push("stub lacks the kage.Actions scroll field declaration".to_string());
    }
    out
}

fn optional_coverage_failures(inv: &Inventory) -> Failures {
    let index = surface_index();
    let optional = index.optional_fields();
    let mut out = duplicate_names(inv.optional_params.iter().map(|e| e.name.clone()));
    let mut flat: BTreeSet<String> = BTreeSet::new();
    let mut nested: BTreeMap<String, BTreeMap<String, BTreeSet<String>>> = BTreeMap::new();
    for e in &inv.optional_params {
        match e.nested_leaf.as_ref() {
            None => {
                let expected = format!("{}.{}", e.owner, e.field);
                if e.name != expected {
                    out.push(format!(
                        "optional entry {} should be named {expected}",
                        e.name
                    ));
                }
                let present = optional
                    .get(&e.owner)
                    .is_some_and(|fields| fields.contains_key(&e.field));
                if !present {
                    out.push(format!(
                        "optional entry {}: {} has no optional field {}",
                        e.name, e.owner, e.field
                    ));
                }
                flat.insert(e.name.clone());
            }
            Some(leaf) => {
                let expected = format!("{}.{}.{}", e.owner, e.field, leaf);
                if e.name != expected {
                    out.push(format!(
                        "optional entry {} should be named {expected}",
                        e.name
                    ));
                }
                if !index.parent_resolves(&e.owner, &e.field, leaf) {
                    out.push(format!(
                        "optional entry {}: parent {}.{} does not expose leaf {leaf}",
                        e.name, e.owner, e.field
                    ));
                }
                nested
                    .entry(e.owner.clone())
                    .or_default()
                    .entry(e.field.clone())
                    .or_default()
                    .insert(leaf.clone());
            }
        }
    }
    for (owner, fields) in &optional {
        for field in fields.keys() {
            let name = format!("{owner}.{field}");
            if !flat.contains(&name) {
                out.push(format!(
                    "surface optional field {name} has no inventory entry"
                ));
            }
        }
    }
    for (owner, fields) in &nested {
        for (field, leaves) in fields {
            let exposed = index.exposed_leaves(owner, field);
            for leaf in exposed.difference(leaves) {
                out.push(format!(
                    "surface exposes optional leaf {owner}.{field}.{leaf} with no inventory entry"
                ));
            }
        }
    }
    out
}

fn grant_completeness_failures(inv: &Inventory) -> Failures {
    let mut out = Vec::new();
    let variants = surface_capability_variants();
    let mut rows: BTreeSet<(&str, &str, &str)> = BTreeSet::new();
    for c in &inv.capabilities {
        if c.grants.is_empty() && c.replaced_by.is_none() {
            out.push(format!(
                "capability {}: no grants and no replacement declared",
                c.name
            ));
        }
        for g in &c.grants {
            if !rows.insert((c.name.as_str(), g.op.as_str(), g.condition.as_str())) {
                out.push(format!(
                    "capability {} repeats grant op {} under condition {}",
                    c.name, g.op, g.condition
                ));
            }
            if !GRANT_CLASSES.contains(&g.grant_class.as_str()) {
                out.push(format!(
                    "capability {}: grant class {} is not one of the declared classes",
                    c.name, g.grant_class
                ));
            }
            if let Some(lc) = &g.lua_capability_today
                && !variants.contains(lc)
            {
                out.push(format!(
                    "capability {}: lua capability {lc} is not a kage.Capability variant",
                    c.name
                ));
            }
        }
    }
    for capability in HOOK_REMOVAL_CAPABILITIES {
        if !capability_grant_tag(inv, capability, "hook-removal") {
            out.push(format!(
                "capability {capability} lacks a hook-removal grant tag"
            ));
        }
    }
    for capability in KEYBINDING_REMOVAL_CAPABILITIES {
        if !capability_grant_tag(inv, capability, "key-binding-removal") {
            out.push(format!(
                "capability {capability} lacks a key-binding-removal grant tag"
            ));
        }
    }
    if !capability_grant_tag(inv, RENDERER_REMOVAL_CAPABILITY, "block-renderer-removal") {
        out.push(format!(
            "capability {RENDERER_REMOVAL_CAPABILITY} lacks a block-renderer-removal grant tag"
        ));
    }
    for capability in DIALOG_CAPABILITIES {
        for tag in DIALOG_TAGS {
            if !capability_grant_tag(inv, capability, tag) {
                out.push(format!("capability {capability} lacks a {tag} grant tag"));
            }
        }
    }
    let case_ids = capability_grant_case_ids(inv, READ_CAPABILITY);
    for id in READ_CASE_IDS {
        if !case_ids.contains(*id) {
            out.push(format!("capability {READ_CAPABILITY} lacks case id {id}"));
        }
    }
    let control_ids = capability_grant_control_ids(inv, READ_CAPABILITY);
    for id in READ_CONTROL_IDS {
        if !control_ids.contains(*id) {
            out.push(format!(
                "capability {READ_CAPABILITY} lacks control case id {id}"
            ));
        }
    }
    out
}

fn assignment_failures(inv: &Inventory) -> Failures {
    let mut out = duplicate_names(inv.tasks.iter().cloned());
    let tasks: BTreeSet<String> = to_set(inv.tasks.iter());
    if tasks.is_empty() {
        out.push("task list is empty".to_string());
    }
    for c in &inv.capabilities {
        match c.task.as_ref() {
            None => out.push(format!("capability {}: unassigned", c.name)),
            Some(task) if !tasks.contains(task) => {
                out.push(format!("capability {}: unknown task {task}", c.name));
            }
            Some(_) => {}
        }
    }
    for t in &inv.tests {
        if t.disposition == "internal" {
            continue;
        }
        match t.target.as_ref() {
            None => out.push(format!("test {}: no owning task", t.test)),
            Some(task) if !tasks.contains(task) => {
                out.push(format!("test {}: unknown task {task}", t.test));
            }
            Some(_) => {}
        }
    }
    out
}

fn claim(id: &str, origin: &str, seen: &mut BTreeMap<String, String>, out: &mut Vec<String>) {
    if let Some(first) = seen.get(id) {
        out.push(format!(
            "case id {id} is claimed by both {first} and {origin}"
        ));
    } else {
        seen.insert(id.to_string(), origin.to_string());
    }
}

/// Case ids one refusal case may legitimately carry in two sections.
/// The `kage.CommandArg.choices` refusal and the choices rejection rule
/// describe the same refusal case, so both sections name it.
const SANCTIONED_SHARED_IDS: &[&str] = &["command-arg-choices-missing-for-choice"];

/// Claim every case id of every section, so an id reused across
/// sections without a sanction, or an id listed twice, fails by name.
/// A sanctioned id may be claimed exactly twice, once per section: the
/// same section claiming it twice fails, and so does a third section.
fn claim_all(
    ids: &[String],
    origin: &str,
    seen: &mut BTreeMap<String, String>,
    sanctioned: &mut BTreeMap<String, BTreeSet<String>>,
    out: &mut Vec<String>,
) {
    for id in ids {
        if SANCTIONED_SHARED_IDS.contains(&id.as_str()) {
            let origins = sanctioned.entry(id.clone()).or_default();
            if !origins.insert(origin.to_owned()) {
                out.push(format!("case id {id} is claimed twice by {origin}"));
            } else if origins.len() > 2 {
                out.push(format!(
                    "case id {id} is sanctioned for two sections but claimed by {}",
                    origins.len()
                ));
            }
        } else {
            claim(id, origin, seen, out);
        }
    }
}

fn identifier_failures(inv: &Inventory) -> Failures {
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    let mut sanctioned: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut out = Vec::new();
    for c in &inv.capabilities {
        for g in &c.grants {
            if let Some(id) = &g.case_id {
                claim(id, &format!("grant of {}", c.name), &mut seen, &mut out);
            }
            if let Some(id) = &g.control_case_id {
                claim(id, &format!("control of {}", c.name), &mut seen, &mut out);
            }
        }
    }
    for e in &inv.optional_params {
        claim(
            &e.case_id,
            &format!("optional entry {}", e.name),
            &mut seen,
            &mut out,
        );
        claim_all(
            &e.refusal_case_ids,
            &format!("optional entry {}", e.name),
            &mut seen,
            &mut sanctioned,
            &mut out,
        );
    }
    for r in &inv.rejection_rules {
        claim_all(
            &r.refusal_case_ids,
            &format!("rule {}", r.rule),
            &mut seen,
            &mut sanctioned,
            &mut out,
        );
        claim_all(
            &r.accepted_boundary_case_ids,
            &format!("rule {}", r.rule),
            &mut seen,
            &mut sanctioned,
            &mut out,
        );
    }
    out
}

#[test]
fn the_inventory_covers_every_surface_function_and_event() {
    let inv = load_inventory();
    let failures = surface_coverage_failures(&inv);
    assert!(
        failures.is_empty(),
        "surface coverage drift:\n{}",
        failures.join("\n")
    );
}

#[test]
fn the_generated_stub_mirrors_the_inventory_surface() {
    let inv = load_inventory();
    let failures = stub_coverage_failures(&inv);
    assert!(
        failures.is_empty(),
        "stub coverage drift:\n{}",
        failures.join("\n")
    );
}

#[test]
fn the_inventory_lists_every_optional_surface_field() {
    let inv = load_inventory();
    let failures = optional_coverage_failures(&inv);
    assert!(
        failures.is_empty(),
        "optional parameter drift:\n{}",
        failures.join("\n")
    );
}

#[test]
fn every_capability_declares_grants_or_a_replacement() {
    let inv = load_inventory();
    let failures = grant_completeness_failures(&inv);
    assert!(
        failures.is_empty(),
        "grant completeness drift:\n{}",
        failures.join("\n")
    );
}

#[test]
fn every_inventory_assignment_names_a_declared_task() {
    let inv = load_inventory();
    let failures = assignment_failures(&inv);
    assert!(
        failures.is_empty(),
        "assignment drift:\n{}",
        failures.join("\n")
    );
}

#[test]
fn inventory_case_identifiers_are_unique_across_sections() {
    let inv = load_inventory();
    let failures = identifier_failures(&inv);
    assert!(
        failures.is_empty(),
        "identifier drift:\n{}",
        failures.join("\n")
    );
}

#[test]
fn removing_a_surface_function_is_reported_by_name() {
    let mut inv = load_inventory();
    let victim = inv
        .capabilities
        .iter()
        .position(|c| c.kind == "function")
        .expect("inventory has a function entry");
    let name = inv.capabilities[victim].name.clone();
    inv.capabilities.remove(victim);
    let failures = surface_coverage_failures(&inv);
    assert!(
        failures.iter().any(|f| f.contains(&name)),
        "expected drift naming {name}, got:\n{}",
        failures.join("\n")
    );
}

#[test]
fn an_unknown_task_assignment_is_reported_by_name() {
    const BOGUS: &str = "X-UNLISTED-DRIFT";
    let mut inv = load_inventory();
    let entry = inv
        .capabilities
        .iter_mut()
        .find(|c| c.task.is_some())
        .expect("inventory has an assigned capability");
    let name = entry.name.clone();
    entry.task = Some(BOGUS.to_string());
    let failures = assignment_failures(&inv);
    assert!(
        failures
            .iter()
            .any(|f| f.contains(&name) && f.contains(BOGUS)),
        "expected drift naming {name} and {BOGUS}, got:\n{}",
        failures.join("\n")
    );
}

#[test]
fn an_unknown_grant_class_is_reported_by_name() {
    const BOGUS: &str = "X-UNLISTED-DRIFT";
    let mut inv = load_inventory();
    let with_grants = inv
        .capabilities
        .iter_mut()
        .find(|c| !c.grants.is_empty())
        .expect("inventory has a capability with grants");
    let name = with_grants.name.clone();
    let grant = with_grants.grants.first_mut().expect("grant exists");
    grant.grant_class = BOGUS.to_string();
    let failures = grant_completeness_failures(&inv);
    assert!(
        failures
            .iter()
            .any(|f| f.contains(&name) && f.contains(BOGUS)),
        "expected drift naming {name} and {BOGUS}, got:\n{}",
        failures.join("\n")
    );
}

#[test]
fn a_duplicated_case_identifier_is_reported_by_name() {
    let mut inv = load_inventory();
    let first = inv
        .optional_params
        .first()
        .expect("inventory has optional entries")
        .case_id
        .clone();
    let second = inv
        .optional_params
        .get(1)
        .expect("inventory has a second optional entry");
    let second_name = second.name.clone();
    let entry = inv
        .optional_params
        .iter_mut()
        .find(|e| e.name == second_name)
        .expect("entry exists");
    entry.case_id = first.clone();
    let failures = identifier_failures(&inv);
    assert!(
        failures.iter().any(|f| f.contains(&first)),
        "expected drift naming {first}, got:\n{}",
        failures.join("\n")
    );
}

#[test]
fn a_duplicated_grant_row_is_reported_by_name() {
    let mut inv = load_inventory();
    let with_grants = inv
        .capabilities
        .iter_mut()
        .find(|c| c.grants.len() >= 2)
        .expect("inventory has a capability with grants");
    let name = with_grants.name.clone();
    let row = with_grants.grants[0].clone();
    let op = row.op.clone();
    with_grants.grants.push(row);
    let failures = grant_completeness_failures(&inv);
    assert!(
        failures
            .iter()
            .any(|f| f.contains(&name) && f.contains(&op) && f.contains("repeats")),
        "expected drift naming {name} and {op}, got:\n{}",
        failures.join("\n")
    );
}

#[test]
fn a_sanctioned_id_claimed_twice_by_one_section_is_reported() {
    const SANCTIONED: &str = "command-arg-choices-missing-for-choice";
    let mut inv = load_inventory();
    let rule = inv
        .rejection_rules
        .iter_mut()
        .find(|r| r.refusal_case_ids.iter().any(|id| id == SANCTIONED))
        .expect("a rule claims the sanctioned id");
    rule.refusal_case_ids.push(SANCTIONED.to_owned());
    let failures = identifier_failures(&inv);
    assert!(
        failures
            .iter()
            .any(|f| f.contains(SANCTIONED) && f.contains("claimed twice")),
        "expected drift naming {SANCTIONED}, got:\n{}",
        failures.join("\n")
    );
}

#[test]
fn an_unsanctioned_cross_section_id_reuse_is_reported() {
    let mut inv = load_inventory();
    let source = inv
        .optional_params
        .iter()
        .find(|e| !e.refusal_case_ids.is_empty())
        .expect("inventory has an optional entry with refusal ids")
        .clone();
    let reused = source.refusal_case_ids[0].clone();
    let rule = inv
        .rejection_rules
        .iter_mut()
        .find(|r| !r.refusal_case_ids.iter().any(|id| id == &reused))
        .expect("inventory has a rule without that id");
    rule.refusal_case_ids.push(reused.clone());
    let failures = identifier_failures(&inv);
    assert!(
        failures
            .iter()
            .any(|f| f.contains(&reused) && f.contains("claimed by both")),
        "expected drift naming {reused}, got:\n{}",
        failures.join("\n")
    );
}
