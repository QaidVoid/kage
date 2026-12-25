//! Shared helpers for the parity inventory and Lua surface drift checks.
//!
//! Both drift targets load this module with
//! `#[path = "parity_common/mod.rs"] mod common;`. The directory is
//! deliberately not a cargo test target of its own, so every file in
//! it stays private to the targets that include it. Each target uses a
//! different slice of the helpers, so unused-code lints are silenced
//! for the module as a whole.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;

/// Crate manifest directory at compile time.
#[must_use]
pub fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Absolute path of the parity inventory fixture.
#[must_use]
pub fn inventory_path() -> PathBuf {
    crate_root()
        .join("tests")
        .join("fixtures")
        .join("parity")
        .join("inventory.json")
}

/// Absolute path of the generated Lua stub under the repository root.
#[must_use]
pub fn stub_path() -> PathBuf {
    let crate_dir = crate_root();
    let repo = crate_dir
        .parent()
        .and_then(Path::parent)
        .unwrap_or(crate_dir.as_path());
    repo.join("plugins").join("types").join("kage.lua")
}

/// The grant classes a matrix row may carry.
pub const GRANT_CLASSES: &[&str] = &[
    "no-further-grant",
    "capability-grant",
    "capability-grant-plus-user-intent",
];

/// Markers whose presence means a test file loads or drives Lua.
pub const LUA_MARKERS: &[&str] = &[
    "Lua::new",
    "PluginRuntime",
    "with_lua",
    "eval_plugin",
    "json_to_lua",
    "load_dir",
];

/// The parity inventory fixture.
#[derive(Clone, Debug, Deserialize)]
pub struct Inventory {
    /// Valid owner task ids.
    pub tasks: Vec<String>,
    /// Prose notes explaining assignment resolutions.
    #[serde(default)]
    pub assignment_notes: Vec<String>,
    /// One entry per surface capability.
    pub capabilities: Vec<CapabilityEntry>,
    /// One entry per optional surface field.
    #[serde(default)]
    pub optional_params: Vec<OptionalParamEntry>,
    /// One entry per refusal rule over required parameters.
    #[serde(default)]
    pub rejection_rules: Vec<RejectionRuleEntry>,
    /// One entry per existing test.
    pub tests: Vec<TestEntry>,
    /// Test files excluded from the matrix, with reasons.
    #[serde(default)]
    pub excluded_files: Vec<ExcludedFileEntry>,
    /// Path-prefix exclusions, with reasons.
    #[serde(default)]
    pub exclusion_rules: Vec<ExclusionRuleEntry>,
}

/// One surface capability in the inventory.
#[derive(Clone, Debug, Deserialize)]
pub struct CapabilityEntry {
    /// Dotted Lua path or event name.
    pub name: String,
    /// `function`, `event` or `table`.
    pub kind: String,
    /// Owning task id, if assigned.
    #[serde(default)]
    pub task: Option<String>,
    /// Wire capability name that unlocks the function, if gated.
    #[serde(default)]
    pub cap: Option<String>,
    /// Free text describing a declared replacement, if any.
    #[serde(default)]
    pub replaced_by: Option<String>,
    /// Matrix grant rows for this capability.
    #[serde(default)]
    pub grants: Vec<GrantEntry>,
}

/// One grant row of a capability.
#[derive(Clone, Debug, Deserialize)]
pub struct GrantEntry {
    /// Short operation label.
    pub op: String,
    /// Condition under which the grant applies.
    pub condition: String,
    /// One of [`GRANT_CLASSES`].
    pub grant_class: String,
    /// Capability the Lua host requires today, if any.
    #[serde(default)]
    pub lua_capability_today: Option<String>,
    /// Expected Lua versus Stav behavior.
    #[serde(default)]
    pub expectation: String,
    /// Behavioral tag grouping related rows.
    #[serde(default)]
    pub tag: Option<String>,
    /// Shared case id for a concrete observable case.
    #[serde(default)]
    pub case_id: Option<String>,
    /// Control case id paired with [`GrantEntry::case_id`].
    #[serde(default)]
    pub control_case_id: Option<String>,
}

/// One optional surface field in the inventory.
#[derive(Clone, Debug, Deserialize)]
pub struct OptionalParamEntry {
    /// Entry name, `owner.field` or `owner.field.leaf`.
    pub name: String,
    /// Function path or class name owning the field.
    pub owner: String,
    /// Field name on the owner.
    pub field: String,
    /// Case id for leaving the field at its default.
    pub case_id: String,
    /// Case ids for refusing a wrong value.
    pub refusal_case_ids: Vec<String>,
    /// Leaf name for nested optional fields.
    #[serde(default)]
    pub nested_leaf: Option<String>,
}

/// One refusal rule over required parameters.
#[derive(Clone, Debug, Deserialize)]
pub struct RejectionRuleEntry {
    /// Human readable rule statement.
    pub rule: String,
    /// Parameters the rule applies to.
    pub params: Vec<String>,
    /// Case ids refusing rule violations.
    pub refusal_case_ids: Vec<String>,
    /// Case ids for accepted boundary values.
    #[serde(default)]
    pub accepted_boundary_case_ids: Vec<String>,
}

/// One existing test in the inventory.
#[derive(Clone, Debug, Deserialize)]
pub struct TestEntry {
    /// Cargo-style full test name.
    pub test: String,
    /// `paired`, `gate`, `successor` or `internal`.
    pub disposition: String,
    /// Owning task id for dispositions with a matrix owner.
    #[serde(default)]
    pub target: Option<String>,
    /// Reason for the `internal` disposition.
    #[serde(default)]
    pub reason: Option<String>,
}

/// One excluded test file.
#[derive(Clone, Debug, Deserialize)]
pub struct ExcludedFileEntry {
    /// Crate-relative path.
    pub path: String,
    /// Why the file is out of matrix scope.
    pub reason: String,
}

/// One path-prefix exclusion.
#[derive(Clone, Debug, Deserialize)]
pub struct ExclusionRuleEntry {
    /// Crate-relative path prefix.
    pub path_prefix: String,
    /// Why the files are out of matrix scope.
    pub reason: String,
}

/// Load the parity inventory fixture, failing the test on parse errors.
#[must_use]
pub fn load_inventory() -> Inventory {
    let path = inventory_path();
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).expect("parse parity inventory fixture")
}

/// Read the generated Lua stub.
#[must_use]
pub fn load_stub() -> String {
    let path = stub_path();
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// One `@param`/`@field` mirror of a surface field.
#[derive(Clone, Debug)]
pub struct SurfaceField {
    /// Field name with the optional marker stripped.
    pub name: String,
    /// Emmylua type expression.
    pub ty: String,
    /// Whether the declaration marks the field optional.
    pub optional: bool,
}

/// One function binding mirror.
#[derive(Clone, Debug)]
pub struct SurfaceFunc {
    /// Dotted Lua path.
    pub path: String,
    /// Gating capability wire name, if any.
    pub cap: Option<String>,
    /// Parameters in declaration order.
    pub params: Vec<SurfaceField>,
}

/// One class record mirror.
#[derive(Clone, Debug)]
pub struct SurfaceClass {
    /// Fully qualified class name.
    pub name: String,
    /// Fields in declaration order.
    pub fields: Vec<SurfaceField>,
}

fn mirror_fields(fields: &[kage_plugin::spec::Field]) -> Vec<SurfaceField> {
    fields
        .iter()
        .map(|f| {
            let optional = f.name.ends_with('?');
            let name = f.name.trim_end_matches('?').to_string();
            SurfaceField {
                name,
                ty: f.ty.to_string(),
                optional,
            }
        })
        .collect()
}

/// Every function binding, base and capability gated.
#[must_use]
pub fn surface_funcs() -> Vec<SurfaceFunc> {
    let s = kage_plugin::spec::surface();
    let mut out: Vec<SurfaceFunc> = s
        .funcs
        .iter()
        .map(|f| SurfaceFunc {
            path: f.path.to_string(),
            cap: None,
            params: mirror_fields(f.params),
        })
        .collect();
    for g in s.gated {
        out.push(SurfaceFunc {
            path: g.func.path.to_string(),
            cap: Some(g.cap.to_string()),
            params: mirror_fields(g.func.params),
        });
    }
    out
}

/// Every declared class record.
#[must_use]
pub fn surface_classes() -> Vec<SurfaceClass> {
    let s = kage_plugin::spec::surface();
    s.classes
        .iter()
        .map(|c| SurfaceClass {
            name: c.name.to_string(),
            fields: mirror_fields(c.fields),
        })
        .collect()
}

/// Names of every known event.
#[must_use]
pub fn surface_events() -> Vec<String> {
    kage_plugin::events::KNOWN_EVENTS
        .iter()
        .map(|e| e.0.to_string())
        .collect()
}

/// Variants of the `kage.Capability` alias.
#[must_use]
pub fn surface_capability_variants() -> BTreeSet<String> {
    let s = kage_plugin::spec::surface();
    s.aliases
        .iter()
        .filter(|a| a.name == "kage.Capability")
        .flat_map(|a| a.variants.iter())
        .copied()
        .map(String::from)
        .collect()
}

/// Gating of a function binding lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FuncCap {
    /// No function binding with this path exists.
    Unknown,
    /// The binding exists and is on the base surface.
    Ungated,
    /// The binding exists and is gated behind the given capability.
    Gated(String),
}

/// Fast lookup index over the surface.
#[derive(Clone, Debug)]
pub struct SurfaceIndex {
    funcs: BTreeMap<String, Vec<SurfaceField>>,
    caps: BTreeMap<String, Option<String>>,
    classes: BTreeMap<String, Vec<SurfaceField>>,
}

/// Build a [`SurfaceIndex`] from the live surface.
#[must_use]
pub fn surface_index() -> SurfaceIndex {
    let mut funcs = BTreeMap::new();
    let mut caps = BTreeMap::new();
    for f in surface_funcs() {
        caps.insert(f.path.clone(), f.cap.clone());
        funcs.insert(f.path, f.params);
    }
    let classes = surface_classes()
        .into_iter()
        .map(|c| (c.name, c.fields))
        .collect();
    SurfaceIndex {
        funcs,
        caps,
        classes,
    }
}

impl SurfaceIndex {
    /// Gating of a function binding by path.
    #[must_use]
    pub fn func_cap(&self, path: &str) -> FuncCap {
        match self.caps.get(path) {
            None => FuncCap::Unknown,
            Some(None) => FuncCap::Ungated,
            Some(Some(cap)) => FuncCap::Gated(cap.clone()),
        }
    }

    /// Type of a field on a function or a class, `?` stripped.
    #[must_use]
    pub fn field_ty(&self, owner: &str, field: &str) -> Option<String> {
        if let Some(params) = self.funcs.get(owner)
            && let Some(f) = params.iter().find(|f| f.name == field)
        {
            return Some(f.ty.clone());
        }
        if let Some(fields) = self.classes.get(owner)
            && let Some(f) = fields.iter().find(|f| f.name == field)
        {
            return Some(f.ty.clone());
        }
        None
    }

    /// Class names whose dotted name appears in the type expression.
    #[must_use]
    pub fn classes_contained(&self, ty: &str) -> Vec<String> {
        let mut out = Vec::new();
        for name in self.classes.keys() {
            if boundary_contains(ty, name) {
                out.push(name.clone());
            }
        }
        out
    }

    /// Whether a parent field resolves to a leaf field, inline or on a
    /// referenced class.
    #[must_use]
    pub fn parent_resolves(&self, owner: &str, field: &str, leaf: &str) -> bool {
        let Some(ty) = self.field_ty(owner, field) else {
            return false;
        };
        if ty_names_leaf(&ty, leaf) {
            return true;
        }
        self.classes_contained(&ty)
            .iter()
            .any(|c| self.class_field_present(c, leaf))
    }

    /// Optional leaves a parent field exposes, inline and via
    /// referenced classes. Only optional leaves are reported, and only
    /// from the parameter side of the type expression.
    #[must_use]
    pub fn exposed_leaves(&self, owner: &str, field: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let Some(ty) = self.field_ty(owner, field) else {
            return out;
        };
        let param_side = param_side_of(&ty);
        let chars: Vec<char> = param_side.chars().collect();
        for (i, tok) in ident_tokens(&chars) {
            let after = i + tok.chars().count();
            if chars.get(after) == Some(&'?') && chars.get(after + 1) == Some(&':') {
                out.insert(tok);
            }
        }
        for class in self.classes_contained(&param_side) {
            if let Some(fields) = self.classes.get(&class) {
                for f in fields.iter().filter(|f| f.optional) {
                    out.insert(f.name.clone());
                }
            }
        }
        out
    }

    /// Every optional field grouped by owner.
    #[must_use]
    pub fn optional_fields(&self) -> BTreeMap<String, BTreeMap<String, String>> {
        let mut out: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        for (path, params) in &self.funcs {
            for f in params.iter().filter(|f| f.optional) {
                out.entry(path.clone())
                    .or_default()
                    .insert(f.name.clone(), f.ty.clone());
            }
        }
        for (name, fields) in &self.classes {
            for f in fields.iter().filter(|f| f.optional) {
                out.entry(name.clone())
                    .or_default()
                    .insert(f.name.clone(), f.ty.clone());
            }
        }
        out
    }

    fn class_field_present(&self, class: &str, leaf: &str) -> bool {
        self.classes
            .get(class)
            .is_some_and(|fields| fields.iter().any(|f| f.name == leaf))
    }
}

/// Whether the type expression mentions `leaf` as an inline field name
/// (`leaf:` or `leaf?:`) or as a standalone identifier.
#[must_use]
fn ty_names_leaf(ty: &str, leaf: &str) -> bool {
    let chars: Vec<char> = ty.chars().collect();
    let tokens = ident_tokens(&chars);
    tokens.iter().any(|(i, tok)| {
        tok == leaf
            && chars
                .get(i + tok.chars().count())
                .is_some_and(|c| *c == '?' || *c == ':')
    })
}

/// Whether `needle` occurs in `hay` with identifier and dot boundaries.
#[must_use]
fn boundary_contains(hay: &str, needle: &str) -> bool {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut rest = hay;
    while let Some(pos) = rest.find(needle) {
        let before_ok = pos == 0 || !is_word(rest[..pos].chars().next_back().unwrap_or('_'));
        let after = pos + needle.len();
        let after_ok = after == rest.len() || !is_word(rest[after..].chars().next().unwrap_or('_'));
        if before_ok && after_ok {
            return true;
        }
        rest = &rest[pos + 1..];
    }
    false
}

/// Identifiers of a type expression with their offsets.
#[must_use]
fn ident_tokens(chars: &[char]) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut i = 0;
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    while i < chars.len() {
        if is_word(chars[i]) && (i == 0 || !is_word(chars[i - 1])) {
            let start = i;
            while i < chars.len() && is_word(chars[i]) {
                i += 1;
            }
            out.push((start, chars[start..i].iter().collect()));
        } else {
            i += 1;
        }
    }
    out
}

/// Drop the return type tail of a function type expression, so leaf
/// scans only see parameter positions.
#[must_use]
fn param_side_of(ty: &str) -> String {
    let chars: Vec<char> = ty.chars().collect();
    let mut depth = 0usize;
    for (i, c) in chars.iter().enumerate() {
        match c {
            '(' => depth += 1,
            ')' if depth > 0 => {
                if depth == 1 && chars.get(i + 1) == Some(&':') {
                    return chars[..i].iter().collect();
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    ty.to_string()
}

/// Facts parsed from the generated Lua stub.
#[derive(Clone, Debug, Default)]
pub struct StubFacts {
    /// Dotted names declared with `function NAME(`.
    pub functions: Vec<String>,
    /// String variants of the `kage.Event` alias.
    pub event_variants: Vec<String>,
    /// Names declared as `NAME = {}` namespace tables.
    pub declarations: Vec<String>,
    /// Whether the stub declares the `kage.Actions` scroll field.
    pub action_scroll_field: bool,
    /// Whether the stub declares the `kage.Actions` class.
    pub actions_class: bool,
    /// Field names declared with `---@field <name>`.
    pub field_names: Vec<String>,
}

/// Parse the stub facts the drift checks lean on.
#[must_use]
pub fn stub_facts(text: &str) -> StubFacts {
    let mut facts = StubFacts::default();
    let mut in_event_alias = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == "---@alias kage.Event" {
            in_event_alias = true;
            continue;
        }
        if in_event_alias {
            if let Some(name) = trimmed.strip_prefix("---|") {
                let name = name.trim().trim_matches('"');
                facts.event_variants.push(name.to_string());
                continue;
            }
            in_event_alias = false;
        }
        if let Some(rest) = trimmed.strip_prefix("function ") {
            if let Some(name) = rest.split('(').next() {
                facts.functions.push(name.trim().to_string());
            }
            continue;
        }
        if trimmed.starts_with("---@field scroll fun") {
            facts.action_scroll_field = true;
            facts.field_names.push("scroll".to_string());
            continue;
        }
        if trimmed.starts_with("---@class kage.Actions") {
            facts.actions_class = true;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("---@field ") {
            if let Some(name) = rest
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .next()
                && !name.is_empty()
            {
                facts.field_names.push(name.to_string());
            }
            continue;
        }
        if let Some(eq) = trimmed.find("= {}") {
            let name = trimmed[..eq].trim();
            let dotted_ok = !name.is_empty()
                && name.split('.').all(|seg| {
                    !seg.is_empty() && seg.chars().all(|c| c.is_alphanumeric() || c == '_')
                });
            if dotted_ok && name.starts_with("kage") {
                facts.declarations.push(name.to_string());
            }
        }
    }
    facts
}

/// One test found by the source walker.
#[derive(Clone, Debug)]
pub struct EnumeratedTest {
    /// Cargo-style full test name.
    pub name: String,
    /// Crate-relative file path with forward slashes.
    pub file: String,
}

/// Every `#[test]` function the crate compiles, with cargo-style names.
///
/// Source files contribute module paths derived from their location
/// under `src`; test target files contribute bare names.
#[must_use]
pub fn enumerate_tests() -> Vec<EnumeratedTest> {
    let root = crate_root();
    let mut out = Vec::new();
    walk_dir(&root.join("src"), &root, &mut out);
    walk_tests_dir(&root.join("tests"), &root, &mut out);
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn walk_dir(dir: &Path, root: &Path, out: &mut Vec<EnumeratedTest>) {
    for path in sorted_entries(dir) {
        if path.is_dir() {
            walk_dir(&path, root, out);
        } else if path.extension().is_some_and(|e| e == "rs")
            && let Ok(text) = fs::read_to_string(&path)
        {
            let rel = crate_relative(&path, root);
            let prefix = module_prefix(&rel);
            scan_file(&text, &prefix, &rel, out);
        }
    }
}

fn walk_tests_dir(dir: &Path, root: &Path, out: &mut Vec<EnumeratedTest>) {
    for path in sorted_entries(dir) {
        if path.is_file()
            && path.extension().is_some_and(|e| e == "rs")
            && let Ok(text) = fs::read_to_string(&path)
        {
            let rel = crate_relative(&path, root);
            scan_file(&text, "", &rel, out);
        }
    }
}

/// Every `.rs` file under a directory, recursively, sorted.
#[must_use]
pub fn rs_files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for path in sorted_entries(dir) {
        if path.is_dir() {
            out.extend(rs_files_under(&path));
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    out
}

fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = match fs::read_dir(dir) {
        Ok(entries) => entries.flatten().map(|e| e.path()).collect(),
        Err(_) => Vec::new(),
    };
    paths.sort();
    paths
}

/// Crate-relative path with forward slashes.
#[must_use]
fn crate_relative(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Module path prefix a source file contributes to its test names.
#[must_use]
fn module_prefix(rel: &str) -> String {
    let Some(inner) = rel.strip_prefix("src/") else {
        return String::new();
    };
    let inner = inner.strip_suffix(".rs").unwrap_or(inner);
    if inner.is_empty() || inner == "lib" || inner == "main" {
        return String::new();
    }
    let segs: Vec<&str> = inner.split('/').collect();
    let segs: &[&str] = if segs.last() == Some(&"mod") {
        &segs[..segs.len() - 1]
    } else {
        &segs[..]
    };
    segs.join("::")
}

fn scan_file(text: &str, prefix: &str, file: &str, out: &mut Vec<EnumeratedTest>) {
    let chars: Vec<char> = text.chars().collect();
    let (stripped, attrs) = strip_noise(&chars);
    scan_stripped(&stripped, &attrs, prefix, file, out);
}

/// The noise-free skeleton of a source file plus its attributes.
///
/// The buffer has the same length as the input with comments, string
/// and char literals blanked, so stripped indexes equal raw indexes.
/// Attributes are kept verbatim for gate evaluation.
type Stripped = (Vec<char>, Vec<(usize, usize, String)>);

/// Blank comments, string and char literals, keeping the identifier
/// structure of the code, and collect attribute spans verbatim.
// The scanner reads best as one loop over every lexical case.
#[allow(clippy::too_many_lines)]
fn strip_noise(chars: &[char]) -> Stripped {
    let mut out = vec![' '; chars.len()];
    let mut attrs: Vec<(usize, usize, String)> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i..].starts_with(&['/', '/']) {
            while i < chars.len() && chars[i] != '\n' {
                out[i] = ' ';
                i += 1;
            }
            continue;
        }
        if chars[i..].starts_with(&['/', '*']) {
            let start = i;
            let mut depth = 1usize;
            i += 2;
            while i < chars.len() && depth > 0 {
                if chars[i..].starts_with(&['/', '*']) {
                    depth += 1;
                    i += 2;
                } else if chars[i..].starts_with(&['*', '/']) {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            let end = i.min(chars.len());
            for slot in &mut out[start..end] {
                *slot = ' ';
            }
            i = end;
            continue;
        }
        if chars[i] == '#' && chars.get(i + 1) == Some(&'[') {
            let start = i;
            let mut j = i + 2;
            let mut bracket = 1usize;
            while j < chars.len() && bracket > 0 {
                match chars[j] {
                    '[' => {
                        bracket += 1;
                        j += 1;
                    }
                    ']' => {
                        bracket -= 1;
                        j += 1;
                    }
                    '"' => {
                        j += 1;
                        while j < chars.len() {
                            if chars[j] == '\\' {
                                j += 2;
                                continue;
                            }
                            let close = chars[j] == '"';
                            j += 1;
                            if close {
                                break;
                            }
                        }
                    }
                    _ => {
                        j += 1;
                    }
                }
            }
            let end = j.min(chars.len());
            let inner: String = chars[start + 2..end.saturating_sub(1)].iter().collect();
            attrs.push((start, end, inner.trim().to_string()));
            i = end;
            continue;
        }
        if let Some(end) = raw_string_end(chars, i) {
            let end = end.min(chars.len());
            for slot in &mut out[i..end] {
                *slot = ' ';
            }
            i = end;
            continue;
        }
        if chars[i] == '"' {
            let start = i;
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                let close = chars[i] == '"';
                i += 1;
                if close {
                    break;
                }
            }
            let end = i.min(chars.len());
            for slot in &mut out[start..end] {
                *slot = ' ';
            }
            i = end;
            continue;
        }
        if chars[i] == '\'' {
            if chars.get(i + 1) == Some(&'\\') {
                let start = i;
                i += 2;
                while i < chars.len() && chars[i] != '\'' {
                    i += 1;
                }
                i = (i + 1).min(chars.len());
                for slot in &mut out[start..i] {
                    *slot = ' ';
                }
                continue;
            }
            if i + 2 < chars.len() && chars[i + 2] == '\'' && chars[i + 1] != '\n' {
                for slot in &mut out[i..i + 3] {
                    *slot = ' ';
                }
                i += 3;
                continue;
            }
            out[i] = chars[i];
            i += 1;
            continue;
        }
        out[i] = chars[i];
        i += 1;
    }
    (out, attrs)
}

/// If a raw string starts at `i`, the index just past its close.
fn raw_string_end(chars: &[char], start: usize) -> Option<usize> {
    let mut probe = start;
    if chars.get(probe) == Some(&'b') && matches!(chars.get(probe + 1), Some('"' | 'r')) {
        probe += 1;
    }
    if chars.get(probe) != Some(&'r') {
        return None;
    }
    let mut hashes = 0usize;
    let mut body = probe + 1;
    while chars.get(body) == Some(&'#') {
        hashes += 1;
        body += 1;
    }
    if chars.get(body) != Some(&'"') {
        return None;
    }
    let mut cursor = body + 1;
    while cursor < chars.len() {
        if chars[cursor] == '"' {
            let mut closing = 0usize;
            let mut after = cursor + 1;
            while chars.get(after) == Some(&'#') {
                closing += 1;
                after += 1;
            }
            if closing == hashes {
                return Some(after);
            }
        }
        cursor += 1;
    }
    Some(chars.len())
}

/// Walk stripped source text for `#[test]` functions and inline mods.
///
/// Platform gates that exclude the current target (`windows`, `macos`,
/// `wasm`, `not(unix)`, `not(target_os = "linux")`) suppress the gated
/// item, matching what the test harness lists on Linux.
// The scanner reads best as one loop over every lexical case.
#[allow(clippy::too_many_lines)]
fn scan_stripped(
    chars: &[char],
    attrs: &[(usize, usize, String)],
    prefix: &str,
    file: &str,
    out: &mut Vec<EnumeratedTest>,
) {
    let is_word = |candidate: char| candidate.is_alphanumeric() || candidate == '_';
    let mut depth = 0usize;
    let mut scopes: Vec<(String, usize, bool)> = Vec::new();
    let mut pending_test = false;
    let mut pending_gate: Option<String> = None;
    let mut attr_i = 0usize;
    let mut i = 0;
    while i < chars.len() {
        while attr_i < attrs.len() && attrs[attr_i].0 < i {
            attr_i += 1;
        }
        if attr_i < attrs.len() && attrs[attr_i].0 == i {
            let (_, end, inner) = &attrs[attr_i];
            if inner == "test" {
                pending_test = true;
            } else if inner.starts_with("cfg") {
                pending_gate = Some(inner.clone());
            }
            let end = *end;
            attr_i += 1;
            i = end;
            continue;
        }
        let ch = chars[i];
        if ch == '{' {
            depth += 1;
            i += 1;
            continue;
        }
        if ch == '}' {
            depth = depth.saturating_sub(1);
            while scopes.last().is_some_and(|(_, d, _)| *d > depth) {
                scopes.pop();
            }
            i += 1;
            continue;
        }
        if is_word(ch) && (i == 0 || !is_word(chars[i - 1])) {
            let start = i;
            while i < chars.len() && is_word(chars[i]) {
                i += 1;
            }
            let token: String = chars[start..i].iter().collect();
            if token == "fn" {
                let mut scan = i;
                while scan < chars.len() && chars[scan].is_whitespace() {
                    scan += 1;
                }
                let name_start = scan;
                while scan < chars.len() && is_word(chars[scan]) {
                    scan += 1;
                }
                let name: String = chars[name_start..scan].iter().collect();
                let suppressed = scopes.iter().any(|(_, _, s)| *s);
                let gated_off = pending_gate.as_deref().is_some_and(gate_excludes_linux);
                if pending_test && !name.is_empty() && !suppressed && !gated_off {
                    let mut full = String::new();
                    if !prefix.is_empty() {
                        full.push_str(prefix);
                        full.push_str("::");
                    }
                    for (segment, _, _) in &scopes {
                        full.push_str(segment);
                        full.push_str("::");
                    }
                    full.push_str(&name);
                    out.push(EnumeratedTest {
                        name: full,
                        file: file.to_string(),
                    });
                }
                pending_test = false;
                pending_gate = None;
                i = scan;
                continue;
            }
            if token == "mod" {
                let mut scan = i;
                while scan < chars.len() && chars[scan].is_whitespace() {
                    scan += 1;
                }
                let name_start = scan;
                while scan < chars.len() && is_word(chars[scan]) {
                    scan += 1;
                }
                let name: String = chars[name_start..scan].iter().collect();
                if !name.is_empty() {
                    let mut after = scan;
                    while after < chars.len() && chars[after].is_whitespace() {
                        after += 1;
                    }
                    if chars.get(after) == Some(&'{') {
                        let suppressed = scopes.iter().any(|(_, _, s)| *s)
                            || pending_gate.as_deref().is_some_and(gate_excludes_linux);
                        scopes.push((name, depth + 1, suppressed));
                    }
                }
                pending_gate = None;
                i = scan;
                continue;
            }
            continue;
        }
        i += 1;
    }
}

/// Whether a cfg expression excludes the platform the harness lists
/// on. The walker hands over the attribute's inner text with its
/// `cfg(...)` wrapper, the unit tests hand over bare predicates, so
/// the wrapper is normalized away first. A predicate that negates the
/// current platform excludes, whether it is the whole gate or one arm
/// of a compound gate. A negated FOREIGN platform inside a compound
/// gate, such as `not(windows)`, is true on Linux and must not
/// exclude, so exactly those groups are stripped before the positive
/// scan; what remains may only exclude when it still negates the
/// current platform or names a foreign platform.
fn gate_excludes_linux(gate: &str) -> bool {
    let predicate = strip_cfg_wrapper(gate.trim());
    if predicate == "not(unix)"
        || predicate == r#"not(target_os = "linux")"#
        || predicate == r#"not(target_os="linux")"#
    {
        return true;
    }
    let text = strip_foreign_negations(predicate);
    let negated_linux = text.contains("not(unix)")
        || text.contains(r#"not(target_os = "linux")"#)
        || text.contains(r#"not(target_os="linux")"#);
    let foreign = ["windows", "macos", "wasm"].iter().any(|name| {
        text.match_indices(name).any(|(at, _)| {
            let before = text[..at].chars().next_back();
            let after = text[at + name.len()..].chars().next();
            let word = |c: Option<char>| !c.is_some_and(|c| c.is_alphanumeric() || c == '_');
            word(before) && word(after)
        })
    });
    negated_linux || foreign
}

/// Drop one leading `cfg(` wrapper whose matching close ends the text.
fn strip_cfg_wrapper(text: &str) -> &str {
    if !text.starts_with("cfg(") {
        return text;
    }
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    for (at, &byte) in bytes.iter().enumerate().skip(4) {
        match byte {
            b'(' => depth += 1,
            b')' => {
                if depth == 0 {
                    if at == text.len() - 1 {
                        return &text[4..at];
                    }
                    return text;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    text
}

/// Remove every balanced `not(...)` group whose inner text does not
/// name the current platform, so a negated foreign platform stops
/// hiding the foreign scan while a negated current platform stays.
fn strip_foreign_negations(text: &str) -> String {
    let mut out = text.to_owned();
    let mut at = 0;
    while let Some(found) = out[at..].find("not(") {
        let start = at + found;
        let bytes = out.as_bytes();
        let mut depth = 0i32;
        let mut close = None;
        for (i, &byte) in bytes.iter().enumerate().skip(start + 4) {
            match byte {
                b'(' => depth += 1,
                b')' => {
                    if depth == 0 {
                        close = Some(i);
                        break;
                    }
                    depth -= 1;
                }
                _ => {}
            }
        }
        let Some(close) = close else { break };
        let inner = &out[start + 4..close];
        let current = inner.contains("unix")
            || inner.contains(r#"target_os = "linux""#)
            || inner.contains(r#"target_os="linux""#);
        if current {
            at = close + 1;
        } else {
            out.replace_range(start..=close, "");
            at = start;
        }
    }
    out
}

/// Markers present in a file once comments and literals are stripped.
#[must_use]
pub fn marker_hits(text: &str) -> Vec<&'static str> {
    let chars: Vec<char> = text.chars().collect();
    let (stripped, _) = strip_noise(&chars);
    let text: String = stripped.iter().collect();
    LUA_MARKERS
        .iter()
        .filter(|m| text.contains(**m))
        .copied()
        .collect()
}

/// Why a crate-relative path is excluded, if it is.
#[must_use]
pub fn exclusion_reason(inv: &Inventory, rel: &str) -> Option<String> {
    for f in &inv.excluded_files {
        if f.path == rel {
            return Some(f.reason.clone());
        }
    }
    for r in &inv.exclusion_rules {
        if rel.starts_with(&r.path_prefix) {
            return Some(r.reason.clone());
        }
    }
    None
}

#[cfg(test)]
mod gate_tests {
    use super::gate_excludes_linux;

    #[test]
    fn a_whole_gate_negation_of_the_current_platform_excludes() {
        assert!(gate_excludes_linux("not(unix)"));
        assert!(gate_excludes_linux(r"cfg(not(unix))"));
        assert!(gate_excludes_linux(r#"not(target_os = "linux")"#));
        assert!(gate_excludes_linux(r#"cfg(not(target_os = "linux"))"#));
    }

    #[test]
    fn a_positive_foreign_platform_excludes() {
        assert!(gate_excludes_linux("windows"));
        assert!(gate_excludes_linux(r"cfg(windows)"));
        assert!(gate_excludes_linux(r#"cfg(target_os = "macos")"#));
    }

    #[test]
    fn a_negated_foreign_platform_in_a_compound_gate_keeps_the_item() {
        assert!(!gate_excludes_linux("not(windows)"));
        assert!(!gate_excludes_linux(r"cfg(not(windows))"));
        assert!(!gate_excludes_linux(
            r#"cfg(all(unix, not(target_os = "macos")))"#
        ));
    }

    #[test]
    fn a_compound_negation_of_the_current_platform_excludes() {
        assert!(gate_excludes_linux(
            r#"cfg(all(unix, not(target_os = "linux")))"#
        ));
    }

    #[test]
    fn the_current_platform_alone_keeps_the_item() {
        assert!(!gate_excludes_linux("unix"));
        assert!(!gate_excludes_linux(r"cfg(unix)"));
        assert!(!gate_excludes_linux(r#"cfg(target_os = "linux")"#));
    }
}
