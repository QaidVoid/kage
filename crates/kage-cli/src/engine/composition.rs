//! The composition layer check and the generation swap behind it. The
//! module is pure: plain data in, sorted failures out, no host state,
//! so a test harness can vendor it unchanged. It resolves the layers in
//! a fixed precedence no matter the discovery order: the project layer
//! wins per key, a disable anywhere sticks, and package fields merge
//! per field. Every failure carries source locations keyed by layer, so
//! shuffled capture order still reports the same bytes.
//!
//! A component is enabled when the declarations that name it, across
//! every scope that contributes, all enable it. The contributing scopes
//! are the root sections and the active preset's base chain. Nothing
//! here runs at startup; the live loader keeps its current sources.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockWriteGuard};

/// The layer a location or declaration belongs to.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Origin {
    /// The user's configuration directory.
    #[default]
    User,
    /// The selected project directory.
    Project,
}

impl Origin {
    /// The layer's name as reports and goldens spell it.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// The value kinds one declared package setting accepts. The check
/// itself reads only the integer and choice shapes; the rest keep the
/// parity mirror honest.
#[cfg_attr(not(test), expect(dead_code))]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum SettingKind {
    /// A boolean.
    Bool,
    /// An integer.
    Int,
    /// A number.
    Float,
    /// A string.
    Str,
    /// One of the declared strings.
    Choice,
}

impl SettingKind {
    /// Whether `value` fits the kind, where a choice accepts only its
    /// declared strings.
    fn accepts(self, values: &[String], value: &serde_json::Value) -> bool {
        match self {
            Self::Bool => value.is_boolean(),
            Self::Int => value.is_i64() || value.is_u64(),
            Self::Float => value.is_number(),
            Self::Str => value.is_string(),
            Self::Choice => value
                .as_str()
                .is_some_and(|s| values.iter().any(|v| v == s)),
        }
    }

    /// What the kind accepts, as refusal messages spell it.
    fn expected(self, values: &[String]) -> String {
        match self {
            Self::Bool => "a boolean".to_owned(),
            Self::Int => "an integer".to_owned(),
            Self::Float => "a number".to_owned(),
            Self::Str => "a string".to_owned(),
            Self::Choice => {
                let quoted: Vec<String> = values.iter().map(|v| format!("\"{v}\"")).collect();
                format!("one of {}", quoted.join(", "))
            }
        }
    }
}

/// The shape one package declared for a settings field.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct SettingShape {
    /// The kind of value the field accepts.
    pub(crate) kind: SettingKind,
    /// Accepted strings for [`SettingKind::Choice`], empty otherwise.
    pub(crate) values: Vec<String>,
}

/// What the host knows about one component, copied from the catalog.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct ComponentFacts {
    /// The category-qualified id, such as `tool:grep`.
    pub(crate) id: String,
    /// Components this one cannot do its work without.
    pub(crate) requires: Vec<String>,
    /// Services only this component may own.
    pub(crate) owns: Vec<String>,
    /// Whether customization is barred from enabling or replacing it.
    pub(crate) protected: bool,
}

/// The catalog subset the composition check reads.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct CatalogFacts {
    /// One entry per catalog component.
    pub(crate) components: Vec<ComponentFacts>,
}

impl CatalogFacts {
    /// The entry for `id`.
    fn facts_of(&self, id: &str) -> Option<&ComponentFacts> {
        self.components.iter().find(|facts| facts.id == id)
    }
}

/// One package's declared settings fields, by field name, keyed by
/// package name.
pub(crate) type PackageShapes = BTreeMap<String, BTreeMap<String, SettingShape>>;

/// One component instruction after decode.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Rule {
    /// Whether the component stays enabled.
    pub(crate) enable: bool,
    /// The id of the component this one must follow in registration
    /// order, or empty.
    pub(crate) after: String,
    /// Settings values, keyed by the component's settings field.
    pub(crate) settings: BTreeMap<String, serde_json::Value>,
}

/// One named sub-composition after decode.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Preset {
    /// The preset this one builds on, or empty.
    pub(crate) base: String,
    /// The components this preset names, by id.
    pub(crate) components: BTreeMap<String, Rule>,
}

/// One decoded composition document with its source facts.
#[derive(Clone, Debug, Default)]
pub(crate) struct Layer {
    /// The layer the document came from.
    pub(crate) origin: Origin,
    /// Snapshot identity of the contributing source.
    pub(crate) revision: [u8; 32],
    /// Byte offset by entry path, such as `component:tool:grep/enable`.
    pub(crate) locations: BTreeMap<String, usize>,
    /// Component instructions of the root scope, keyed by id.
    pub(crate) components: BTreeMap<String, Rule>,
    /// Named sub-compositions, keyed by preset name.
    pub(crate) presets: BTreeMap<String, Preset>,
    /// Mode bindings, keyed by mode name. The project layer carries
    /// none: switching the active mode is the host's authority.
    pub(crate) modes: BTreeMap<String, String>,
    /// Package settings values, keyed by package name and field.
    pub(crate) packages: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
}

/// One reported check failure: a stable code, a message naming the
/// offending names, and the source locations that caused it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Failure {
    /// The stable code, such as `composition-cycle`.
    pub(crate) code: &'static str,
    /// The message as a report spells it.
    pub(crate) message: String,
    /// `(layer, byte offset)` pairs, one per contributing site.
    pub(crate) locations: Vec<(Origin, usize)>,
}

/// One component instruction after every contributing scope merged,
/// with the layer and resolved source location its fields came from.
#[derive(Clone, Debug)]
struct Effective {
    /// False once any contributing declaration disables it.
    enable: bool,
    /// The last nonempty ordering instruction.
    after: String,
    /// The layer and offset `after` was declared at.
    after_site: (Origin, usize),
    /// The layer and offset of the last contributing declaration.
    site: (Origin, usize),
    /// Settings merged per key, later scopes winning.
    settings: BTreeMap<String, serde_json::Value>,
    /// Catalog facts of the component, if the catalog knows it.
    facts: Option<ComponentFacts>,
}

/// The resolved composition: the enabled components in registration
/// order and the settings every layer contributed.
#[derive(Clone, Debug, Default, Hash, PartialEq)]
pub(crate) struct Plan {
    /// The enabled component ids in registration order.
    pub(crate) order: Vec<String>,
    /// Component settings, keyed by component id and settings field.
    pub(crate) component_settings: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
    /// Package settings, keyed by package name and field.
    pub(crate) packages: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
    /// The active mode id, or empty when none is active.
    pub(crate) mode: String,
    /// The preset chain the plan resolved, active preset first.
    pub(crate) chain: Vec<String>,
}

/// Check `layers` against `catalog` and the declared package shapes,
/// with `mode` the active mode name or empty. Returns every failure
/// found, sorted and merged, byte-identical for any layer order.
#[must_use]
pub(crate) fn check(
    catalog: &CatalogFacts,
    packages: &PackageShapes,
    layers: &[Layer],
    mode: &str,
) -> Vec<Failure> {
    resolve(catalog, packages, layers, mode)
        .err()
        .unwrap_or_default()
}

/// Check the layers and, with no failures, resolve the plan once.
/// A mode switch calls this once per generation.
///
/// # Errors
///
/// Every failure found, sorted and merged.
pub(crate) fn resolve(
    catalog: &CatalogFacts,
    packages: &PackageShapes,
    layers: &[Layer],
    mode: &str,
) -> Result<Plan, Vec<Failure>> {
    let ordered = ordered_layers(layers);
    let mut failures = Vec::new();
    check_unknown_components(catalog, &ordered, &mut failures);
    check_references(catalog, packages, &ordered, &mut failures);
    check_package_values(packages, &ordered, &mut failures);
    check_protected(catalog, &ordered, &mut failures);
    check_preset_cycles(&ordered, &mut failures);
    let chain = preset_chain(&ordered, mode);
    let effective = effective_rules(catalog, &ordered, &chain);
    check_order_cycles(&effective, &mut failures);
    check_services(&effective, &mut failures);
    check_dependencies(&effective, &mut failures);
    if failures.is_empty() {
        Ok(build_plan(&ordered, &chain, &effective, mode))
    } else {
        Err(finish(failures))
    }
}

/// The layers in canonical precedence, whatever order they arrived in.
fn ordered_layers(layers: &[Layer]) -> Vec<&Layer> {
    let mut ordered: Vec<&Layer> = layers.iter().collect();
    ordered.sort_by_key(|layer| layer.origin);
    ordered
}

/// Sort the failures by code and message and merge the locations of
/// failures that name the same thing, so shuffled layer order produces
/// byte-identical reports.
fn finish(mut failures: Vec<Failure>) -> Vec<Failure> {
    failures.sort_by(|a, b| a.code.cmp(b.code).then_with(|| a.message.cmp(&b.message)));
    let mut out: Vec<Failure> = Vec::new();
    for failure in failures {
        match out.last_mut() {
            Some(last) if last.code == failure.code && last.message == failure.message => {
                for site in failure.locations {
                    if !last.locations.contains(&site) {
                        last.locations.push(site);
                    }
                }
                last.locations.sort();
            }
            _ => out.push(failure),
        }
    }
    out
}

/// The offset of `key` in `layer`, or the top of the file when the
/// decode recorded none.
fn locate(layer: &Layer, key: &str) -> (Origin, usize) {
    (layer.origin, layer.locations.get(key).copied().unwrap_or(0))
}

/// Every `(location head, rule map)` scope of `layer`: the root scope
/// and one scope per declared preset.
fn scopes(layer: &Layer) -> Vec<(String, &BTreeMap<String, Rule>)> {
    let mut out = vec![("component:".to_owned(), &layer.components)];
    for (name, preset) in &layer.presets {
        out.push((format!("preset:{name}/component:"), &preset.components));
    }
    out
}

/// Up to three ids nearest to `name` by edit distance, ties in id
/// order, the way a refusal names what is valid.
fn nearest(known: &BTreeSet<&str>, name: &str) -> String {
    let mut ranked: Vec<(usize, &str)> = known.iter().map(|id| (distance(id, name), *id)).collect();
    ranked.sort_unstable();
    ranked.truncate(3);
    ranked
        .iter()
        .map(|(_, id)| format!("`{id}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The Levenshtein distance between `a` and `b`.
fn distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut corner = i;
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let upper = row[j + 1];
            row[j + 1] = (row[j] + 1)
                .min(upper + 1)
                .min(corner + usize::from(ca != cb));
            corner = upper;
        }
    }
    row[b.len()]
}

/// Report every declared component id the catalog does not know, over
/// every scope of every layer.
fn check_unknown_components(catalog: &CatalogFacts, layers: &[&Layer], out: &mut Vec<Failure>) {
    let known: BTreeSet<&str> = catalog.components.iter().map(|c| c.id.as_str()).collect();
    for layer in layers {
        for (head, rules) in scopes(layer) {
            for id in rules.keys() {
                if known.contains(id.as_str()) {
                    continue;
                }
                out.push(Failure {
                    code: "composition-unknown-component",
                    message: format!(
                        "unknown component `{id}` (nearest: {})",
                        nearest(&known, id)
                    ),
                    locations: vec![locate(layer, &format!("{head}{id}"))],
                });
            }
        }
    }
}

/// Report every reference to a name no declaration or shape defines:
/// mode bindings, preset bases, catalog modes, ordering targets and
/// package names and fields.
fn check_references(
    catalog: &CatalogFacts,
    packages: &PackageShapes,
    layers: &[&Layer],
    out: &mut Vec<Failure>,
) {
    let known: BTreeSet<&str> = catalog.components.iter().map(|c| c.id.as_str()).collect();
    let declared: BTreeSet<&str> = layers
        .iter()
        .flat_map(|layer| layer.presets.keys().map(String::as_str))
        .collect();
    let modes: BTreeSet<&str> = known
        .iter()
        .filter(|id| id.starts_with("mode:"))
        .map(|id| id.trim_start_matches("mode:"))
        .collect();
    for layer in layers {
        for (name, preset) in &layer.presets {
            if !preset.base.is_empty() && !declared.contains(preset.base.as_str()) {
                out.push(Failure {
                    code: "composition-name-collision",
                    message: format!(
                        "preset {name} builds on {}, which no layer declares",
                        preset.base
                    ),
                    locations: vec![locate(layer, &format!("preset:{name}/base"))],
                });
            }
        }
        for (name, target) in &layer.modes {
            let id = format!("mode:{name}");
            if !known.contains(id.as_str()) {
                out.push(Failure {
                    code: "composition-unknown-component",
                    message: format!("unknown mode `{name}` (nearest: {})", nearest(&modes, name)),
                    locations: vec![locate(layer, &format!("mode:{name}"))],
                });
            }
            if !declared.contains(target.as_str()) {
                out.push(Failure {
                    code: "composition-name-collision",
                    message: format!("mode {name} names preset {target}, which no layer declares"),
                    locations: vec![locate(layer, &format!("mode:{name}/preset"))],
                });
            }
        }
        for (head, rules) in scopes(layer) {
            for (id, rule) in rules {
                if !rule.after.is_empty() && !known.contains(rule.after.as_str()) {
                    out.push(Failure {
                        code: "composition-unknown-component",
                        message: format!(
                            "unknown component `{}` (nearest: {})",
                            rule.after,
                            nearest(&known, &rule.after)
                        ),
                        locations: vec![locate(layer, &format!("{head}{id}/after"))],
                    });
                }
            }
        }
        for (name, fields) in &layer.packages {
            let Some(shape) = packages.get(name) else {
                out.push(Failure {
                    code: "composition-name-collision",
                    message: format!("package {name} has no declared settings shape"),
                    locations: vec![locate(layer, &format!("package:{name}"))],
                });
                continue;
            };
            for field in fields.keys() {
                if !shape.contains_key(field) {
                    out.push(Failure {
                        code: "composition-name-collision",
                        message: format!("package {name} has no declared setting {field}"),
                        locations: vec![locate(layer, &format!("package:{name}/{field}"))],
                    });
                }
            }
        }
    }
}

/// Report every package settings value that does not fit the shape its
/// package declared, naming the field and what it accepts.
fn check_package_values(packages: &PackageShapes, layers: &[&Layer], out: &mut Vec<Failure>) {
    for layer in layers {
        for (name, fields) in &layer.packages {
            let Some(shape) = packages.get(name) else {
                continue;
            };
            for (field, value) in fields {
                let Some(declared) = shape.get(field) else {
                    continue;
                };
                if declared.kind.accepts(&declared.values, value) {
                    continue;
                }
                out.push(Failure {
                    code: "composition-setting-value",
                    message: format!(
                        "setting {field} of package {name} expects {}",
                        declared.kind.expected(&declared.values)
                    ),
                    locations: vec![locate(layer, &format!("package:{name}/{field}"))],
                });
            }
        }
    }
}

/// Report the project layer enabling a protected component. Disabling
/// one and enabling an unprotected component stay allowed.
fn check_protected(catalog: &CatalogFacts, layers: &[&Layer], out: &mut Vec<Failure>) {
    for layer in layers {
        if layer.origin != Origin::Project {
            continue;
        }
        for (head, rules) in scopes(layer) {
            for (id, rule) in rules {
                let protected = catalog.facts_of(id).is_some_and(|facts| facts.protected);
                if rule.enable && protected {
                    out.push(Failure {
                        code: "composition-protected-enable",
                        message: format!(
                            "the project layer cannot enable protected component {id}"
                        ),
                        locations: vec![locate(layer, &format!("{head}{id}/enable"))],
                    });
                }
            }
        }
    }
}

/// The visit state of one name during a cycle walk.
#[derive(Clone, Copy, PartialEq)]
enum Mark {
    /// On the current path.
    Open,
    /// Fully explored, no cycle through it.
    Done,
}

/// Find the first cycle in a name graph, walking ids in sorted order.
/// Returns the node whose edge closes the cycle and the chain it
/// closes, starting and ending at the revisited name.
fn find_cycle(
    names: impl Iterator<Item = String>,
    next: impl Fn(&str) -> Option<String>,
) -> Option<(String, Vec<String>)> {
    let mut mark: BTreeMap<String, Mark> = names.map(|name| (name, Mark::Open)).collect();
    for start in mark.keys().cloned().collect::<Vec<_>>() {
        if mark[&start] == Mark::Done {
            continue;
        }
        let mut path = vec![start];
        let head = path[0].clone();
        if let Some(found) = walk(&head, &next, &mut mark, &mut path) {
            return Some(found);
        }
    }
    None
}

/// One depth-first step of [`find_cycle`], recursive on the graph's
/// next name. `path` holds the names from the start of the walk to
/// `current`, and pops them again on the way out.
fn walk(
    current: &str,
    next: &impl Fn(&str) -> Option<String>,
    mark: &mut BTreeMap<String, Mark>,
    path: &mut Vec<String>,
) -> Option<(String, Vec<String>)> {
    let Some(target) = next(current) else {
        if let Some(entry) = mark.get_mut(current) {
            *entry = Mark::Done;
        }
        return None;
    };
    if let Some(at) = path.iter().position(|name| name == &target) {
        let mut chain = path[at..].to_vec();
        chain.push(target);
        return Some((current.to_owned(), chain));
    }
    if mark.get(&target).is_some_and(|entry| *entry == Mark::Done) {
        return None;
    }
    path.push(target.clone());
    let found = walk(&target, next, mark, path);
    path.pop();
    if let Some(entry) = mark.get_mut(target.as_str()) {
        *entry = Mark::Done;
    }
    found
}

/// Report a preset reference cycle, naming the chain.
fn check_preset_cycles(layers: &[&Layer], out: &mut Vec<Failure>) {
    let base_of = |name: &str| -> Option<String> {
        layers
            .iter()
            .rev()
            .find_map(|layer| layer.presets.get(name))
            .map(|preset| preset.base.clone())
            .filter(|base| !base.is_empty())
    };
    let names = layers
        .iter()
        .flat_map(|layer| layer.presets.keys().cloned())
        .collect::<BTreeSet<_>>();
    if let Some((closing, chain)) = find_cycle(names.into_iter(), base_of) {
        let layer = layers
            .iter()
            .rev()
            .find(|layer| layer.presets.contains_key(&closing))
            .expect("the closing preset exists");
        out.push(Failure {
            code: "composition-cycle",
            message: format!("preset cycle {}", chain.join(" -> ")),
            locations: vec![locate(layer, &format!("preset:{closing}/base"))],
        });
    }
}

/// The preset chain the active mode resolves to, active preset first.
/// A cycle in the bases cannot loop here: the check reports it and the
/// walk stops at a name it already visited.
fn preset_chain(layers: &[&Layer], mode: &str) -> Vec<String> {
    if mode.is_empty() {
        return Vec::new();
    }
    let Some(active) = layers
        .iter()
        .rev()
        .find_map(|layer| layer.modes.get(mode).cloned())
    else {
        return Vec::new();
    };
    let base_of = |name: &str| -> Option<String> {
        layers
            .iter()
            .rev()
            .find_map(|layer| layer.presets.get(name))
            .map(|preset| preset.base.clone())
            .filter(|base| !base.is_empty())
    };
    let mut chain = vec![active.clone()];
    let mut visited = BTreeSet::from([active.clone()]);
    let mut cursor = active;
    while let Some(base) = base_of(&cursor).filter(|base| visited.insert(base.clone())) {
        chain.push(base.clone());
        cursor = base;
    }
    chain
}

/// The root scope of `layer` followed by the scopes of its declared
/// chain presets, base-most first.
fn root_then_chain<'a>(
    layer: &'a Layer,
    chain: &[String],
) -> Vec<(String, &'a BTreeMap<String, Rule>)> {
    let mut out = vec![("component:".to_owned(), &layer.components)];
    for name in chain.iter().rev() {
        if let Some(preset) = layer.presets.get(name) {
            out.push((format!("preset:{name}/component:"), &preset.components));
        }
    }
    out
}

/// Merge every contributing declaration into one instruction per
/// component id, in canonical layer and scope order.
fn effective_rules(
    catalog: &CatalogFacts,
    layers: &[&Layer],
    chain: &[String],
) -> BTreeMap<String, Effective> {
    let mut effective = BTreeMap::new();
    for layer in layers {
        for (head, rules) in root_then_chain(layer, chain) {
            for (id, rule) in rules {
                let entry = effective.entry(id.clone()).or_insert_with(|| Effective {
                    enable: true,
                    after: String::new(),
                    after_site: locate(layer, &format!("{head}{id}/after")),
                    site: locate(layer, &format!("{head}{id}")),
                    settings: BTreeMap::new(),
                    facts: catalog.facts_of(id).cloned(),
                });
                entry.enable &= rule.enable;
                if !rule.after.is_empty() {
                    entry.after.clone_from(&rule.after);
                    entry.after_site = locate(layer, &format!("{head}{id}/after"));
                }
                entry.site = locate(layer, &format!("{head}{id}"));
                entry.settings.extend(rule.settings.clone());
            }
        }
    }
    effective
}

/// Report an ordering cycle among the enabled components, naming the
/// chain.
fn check_order_cycles(effective: &BTreeMap<String, Effective>, out: &mut Vec<Failure>) {
    let enabled: BTreeSet<String> = effective
        .iter()
        .filter(|(_, entry)| entry.enable)
        .map(|(id, _)| id.clone())
        .collect();
    let after_of = |id: &str| -> Option<String> {
        let entry = effective.get(id)?;
        (entry.enable && enabled.contains(entry.after.as_str())).then(|| entry.after.clone())
    };
    if let Some((closing, chain)) = find_cycle(enabled.clone().into_iter(), after_of) {
        let entry = effective.get(&closing).expect("the closing rule exists");
        out.push(Failure {
            code: "composition-cycle",
            message: format!("ordering cycle {}", chain.join(" -> ")),
            locations: vec![entry.after_site],
        });
    }
}

/// Join `names` as `a and b` or `a, b and c`.
fn join_names(names: &[&str]) -> String {
    match names {
        [one] => (*one).to_owned(),
        [first, second] => format!("{first} and {second}"),
        _ => {
            let (last, head) = names.split_last().expect("at least one name");
            format!("{} and {last}", head.join(", "))
        }
    }
}

/// Report every service two or more enabled components own, naming the
/// service and every owner.
fn check_services(effective: &BTreeMap<String, Effective>, out: &mut Vec<Failure>) {
    let mut owners: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (id, entry) in effective {
        if !entry.enable {
            continue;
        }
        let Some(facts) = entry.facts.as_ref() else {
            continue;
        };
        for service in &facts.owns {
            owners.entry(service.as_str()).or_default().push(id);
        }
    }
    for (service, owned) in owners {
        if owned.len() < 2 {
            continue;
        }
        let locations = owned
            .iter()
            .map(|id| effective[*id].site)
            .collect::<Vec<_>>();
        out.push(Failure {
            code: "composition-service-conflict",
            message: format!("service {service} is owned by {}", join_names(&owned)),
            locations,
        });
    }
}

/// Report every enabled component whose dependency is disabled or
/// absent, naming both.
fn check_dependencies(effective: &BTreeMap<String, Effective>, out: &mut Vec<Failure>) {
    for (id, entry) in effective {
        if !entry.enable {
            continue;
        }
        let Some(facts) = entry.facts.as_ref() else {
            continue;
        };
        for dep in &facts.requires {
            let state = match effective.get(dep) {
                None => "which no declaration enables",
                Some(dep_entry) if !dep_entry.enable => "which a layer disables",
                Some(_) => continue,
            };
            out.push(Failure {
                code: "composition-missing-dependency",
                message: format!("component {id} needs {dep}, {state}"),
                locations: vec![entry.site],
            });
        }
    }
}

/// Build the plan once the check is clean: the enabled components in
/// registration order, the merged settings, the merged package values.
#[must_use]
fn build_plan(
    layers: &[&Layer],
    chain: &[String],
    effective: &BTreeMap<String, Effective>,
    mode: &str,
) -> Plan {
    let enabled: BTreeSet<&str> = effective
        .iter()
        .filter(|(_, entry)| entry.enable)
        .map(|(id, _)| id.as_str())
        .collect();
    let after_of = |id: &str| -> Option<String> {
        let entry = effective.get(id)?;
        (entry.enable && enabled.contains(entry.after.as_str())).then(|| entry.after.clone())
    };
    let order = topological(&enabled, &after_of);
    let component_settings = order
        .iter()
        .map(|id| (id.clone(), effective[id].settings.clone()))
        .collect::<BTreeMap<_, _>>();
    let mut merged = BTreeMap::new();
    for layer in layers {
        for (name, fields) in &layer.packages {
            merged
                .entry(name.clone())
                .or_insert_with(BTreeMap::new)
                .extend(fields.clone());
        }
    }
    Plan {
        order,
        component_settings,
        packages: merged,
        mode: mode.to_owned(),
        chain: chain.to_vec(),
    }
}

/// Order `names` so every `next` target comes before its dependent,
/// ties in id order. `next` is acyclic here: the check reports cycles
/// before a plan is built.
fn topological(names: &BTreeSet<&str>, next: &impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut dependents: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    let mut waiting: BTreeMap<&str, usize> = BTreeMap::new();
    for name in names.iter().copied() {
        match next(name) {
            Some(target) => {
                dependents.entry(target).or_default().push(name);
                waiting.insert(name, 1);
            }
            None => {
                waiting.insert(name, 0);
            }
        }
    }
    let mut ready: BTreeSet<&str> = waiting
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(name, _)| *name)
        .collect();
    let mut out = Vec::with_capacity(names.len());
    while let Some(name) = ready.pop_first() {
        out.push(name.to_owned());
        for id in dependents.get(name).map_or(&[][..], Vec::as_slice) {
            if let Some(count) = waiting.get_mut(*id) {
                *count -= 1;
                if *count == 0 {
                    ready.insert(id);
                }
            }
        }
    }
    out
}

/// One resolved composition generation. A turn captures the shared
/// handle and finishes on it; the generation retires when its last
/// holder drops.
#[derive(Clone, Debug)]
pub(crate) struct Generation {
    /// The monotonically growing generation number.
    pub(crate) id: u64,
    /// The fingerprint the contributing sources and plan hashed to.
    pub(crate) fingerprint: u64,
    /// The plan the generation resolved once.
    pub(crate) plan: Arc<Plan>,
}

/// Why a mode switch refused to swap.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SwitchRefusal {
    /// The check failed; the current generation keeps serving.
    Failed(Vec<Failure>),
    /// The fingerprint would not change, so the swap is refused.
    Unchanged,
}

/// The composition generations of one session. A switch checks,
/// resolves and fingerprints once, swaps the current generation
/// atomically, and refuses when the fingerprint would not change.
pub(crate) struct CompositionGenerations {
    current: RwLock<Arc<Generation>>,
    next_id: AtomicU64,
}

impl Default for CompositionGenerations {
    fn default() -> Self {
        Self {
            current: RwLock::new(Arc::new(Generation {
                id: 0,
                fingerprint: 0,
                plan: Arc::new(Plan::default()),
            })),
            next_id: AtomicU64::new(1),
        }
    }
}

impl CompositionGenerations {
    /// The generation serving now. A turn captures it and finishes on
    /// it even when a switch swaps the current one mid-turn.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn current(&self) -> Arc<Generation> {
        Arc::clone(&read_lock(&self.current))
    }

    /// Check the layers for `mode` and, when clean, swap in a new
    /// generation with the plan resolved once. Refuses when the check
    /// fails or the fingerprint would not change.
    ///
    /// # Errors
    ///
    /// [`SwitchRefusal::Failed`] with the sorted failures, or
    /// [`SwitchRefusal::Unchanged`] when the fingerprint repeats.
    pub(crate) fn switch(
        &self,
        catalog: &CatalogFacts,
        packages: &PackageShapes,
        layers: &[Layer],
        mode: &str,
    ) -> Result<Arc<Generation>, SwitchRefusal> {
        let plan = resolve(catalog, packages, layers, mode).map_err(SwitchRefusal::Failed)?;
        let fingerprint = fingerprint(layers, &plan);
        let mut current = write_lock(&self.current);
        if current.fingerprint == fingerprint {
            return Err(SwitchRefusal::Unchanged);
        }
        let generation = Arc::new(Generation {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            fingerprint,
            plan: Arc::new(plan),
        });
        *current = Arc::clone(&generation);
        Ok(generation)
    }
}

/// The fingerprint of the contributing sources and the resolved plan:
/// the layer revisions, then the plan's own hash.
fn fingerprint(layers: &[Layer], plan: &Plan) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for layer in ordered_layers(layers) {
        layer.revision.hash(&mut hasher);
    }
    plan.hash(&mut hasher);
    hasher.finish()
}

/// Read a lock, tolerating the poison of a panicked holder.
#[cfg(test)]
fn read_lock<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    match lock.read() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Write a lock, tolerating the poison of a panicked holder.
fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    match lock.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests;
