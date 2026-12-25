//! Rehearsal serving of the dormant command and key registry. The
//! live surfaces keep their current sources, so nothing here runs at
//! startup: the views read one assembled [`Registry`], typed
//! invocations resolve through it before the delivery path, key
//! routing resolves through it without executing anything, and the
//! observer runtime drives [`Prepared::observe_key`] on named worker
//! threads with the matrix semantics.

use std::sync::Arc;
use std::thread;
use std::time::Instant;

use kage_core::keymap::{Key, MappingData, Mode, OWNER_DEFAULTS, display_keys, find_action};
use kage_plugin::registry::{
    ArgKind, ArgSpec, ArgsError, BuiltinBinding, BuiltinCommand, CheckError, Client, Fact,
    KeySource, Registry, RhsTarget, parse_args, serialize_args,
};
use kage_plugin::typed_input::extension::Prepared;
use serde::Serialize;

/// The worker thread name the observer runtime spawns per verdict.
const OBSERVER_WORKER: &str = "stav-observer";

/// Translate one TUI argument schema into the registry form. A
/// runtime-computed choice has no data-only value list, so it becomes
/// free text until a later task gives it one.
fn builtin_args(specs: &[kage_tui::command::ArgSpec]) -> Vec<ArgSpec> {
    use kage_tui::command::ArgSpec as Tui;
    specs
        .iter()
        .map(|spec| match spec {
            Tui::Rest { name, optional, .. } | Tui::DynamicChoice { name, optional, .. } => {
                ArgSpec {
                    name: (*name).to_owned(),
                    kind: ArgKind::Text,
                    values: Vec::new(),
                    optional: *optional,
                }
            }
            Tui::Choice {
                name,
                values,
                optional,
            } => ArgSpec {
                name: (*name).to_owned(),
                kind: ArgKind::Choice,
                values: values.iter().map(|value| (*value).to_owned()).collect(),
                optional: *optional,
            },
            Tui::Path { name, optional } => ArgSpec {
                name: (*name).to_owned(),
                kind: ArgKind::Path,
                values: Vec::new(),
                optional: *optional,
            },
            Tui::SessionId { name, optional } => ArgSpec {
                name: (*name).to_owned(),
                kind: ArgKind::Session,
                values: Vec::new(),
                optional: *optional,
            },
            Tui::Flag { name } => ArgSpec {
                name: (*name).to_owned(),
                kind: ArgKind::Flag,
                values: Vec::new(),
                optional: false,
            },
        })
        .collect()
}

/// Flatten the compiled-in command table, subcommands included under
/// their dotted parent id.
fn builtin_commands() -> Vec<BuiltinCommand> {
    fn walk(
        prefix: &str,
        spec: &'static kage_tui::command::CommandSpec,
        out: &mut Vec<BuiltinCommand>,
    ) {
        let id = if prefix.is_empty() {
            spec.name.to_owned()
        } else {
            format!("{prefix}.{}", spec.name)
        };
        out.push(BuiltinCommand {
            name: id.clone(),
            description: spec.description.to_owned(),
            aliases: spec
                .aliases
                .iter()
                .map(|alias| (*alias).to_owned())
                .collect(),
            args: builtin_args(spec.args),
        });
        for sub in spec.subcommands {
            walk(&id, sub, out);
        }
    }
    let mut out = Vec::new();
    for spec in kage_tui::command::BUILTIN_COMMANDS {
        walk("", spec, &mut out);
    }
    out
}

/// The compiled-in default keys as registry bindings. Only the
/// defaults the keymap data marks as such take part; user-owned
/// mappings stay in the live keymap, and a mapping to a command line
/// or a Lua handler has no registry form and is skipped.
#[must_use]
pub(crate) fn default_bindings(defaults: &[MappingData]) -> Vec<BuiltinBinding> {
    defaults
        .iter()
        .filter(|data| data.owner == OWNER_DEFAULTS)
        .filter_map(|data| {
            let rhs = match &data.rhs {
                kage_core::keymap::RhsData::Action { name, arg } => RhsTarget::Action {
                    name: find_action(name)?.name,
                    count: *arg,
                },
                kage_core::keymap::RhsData::Nop => RhsTarget::Nop,
                kage_core::keymap::RhsData::Command { .. }
                | kage_core::keymap::RhsData::Lua { .. } => return None,
            };
            Some(BuiltinBinding {
                lhs: data.lhs.clone(),
                mode: Mode::parse(&data.mode)?,
                client: kage_plugin::registry::ClientScope::Both,
                rhs,
            })
        })
        .collect()
}

/// Assemble the host registry: the built-in command table, the action
/// layer and the compiled-in default keys. Package layers merge on top
/// through the runtime accessors, in load order.
///
/// # Errors
///
/// Returns the first default key the registry refuses.
pub(crate) fn host_registry(defaults: &[MappingData]) -> Result<Registry, CheckError> {
    let bindings = default_bindings(defaults);
    let mut registry = Registry::builtin();
    registry.add_builtin_commands(builtin_commands());
    registry.add_builtin_bindings(bindings.iter().cloned())?;
    for (action, keys) in default_action_keys(&bindings) {
        registry.set_action_default_keys(action, keys);
    }
    Ok(registry)
}

/// The keys the built-in defaults map to each action, in notation and
/// default order, so the help view can name them from the registry
/// alone.
fn default_action_keys(bindings: &[BuiltinBinding]) -> Vec<(&'static str, Vec<String>)> {
    let mut out: Vec<(&'static str, Vec<String>)> = Vec::new();
    for binding in bindings {
        let RhsTarget::Action { name, .. } = &binding.rhs else {
            continue;
        };
        if let Some(entry) = out.iter_mut().find(|(action, _)| action == name) {
            entry.1.push(binding.lhs.clone());
        } else {
            out.push((name, vec![binding.lhs.clone()]));
        }
    }
    out
}

/// One typed invocation resolved against the registry: the qualified
/// command id and the input string the handler reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Resolved {
    /// The qualified command id.
    pub id: String,
    /// The `name=value` input in declaration order.
    pub input: String,
}

/// Resolve a slash invocation by name or alias, then parse and
/// serialize its typed arguments by name. An unknown name, a command
/// whose availability does not hold for `facts`, a choice outside its
/// values and a missing required argument are all refused before any
/// handler runs.
///
/// # Errors
///
/// Returns [`ArgsError`] for an unknown command, an unavailable
/// command and every argument refusal.
pub(crate) fn resolve_invocation(
    registry: &Registry,
    name_or_alias: &str,
    given: &[(&str, &str)],
    facts: impl Fn(Fact) -> bool + Copy,
) -> Result<Resolved, ArgsError> {
    let entry = registry
        .command(name_or_alias)
        .ok_or_else(|| ArgsError::UnknownCommand {
            name: name_or_alias.to_owned(),
        })?;
    if !entry.availability.holds(facts) {
        return Err(ArgsError::Unavailable {
            command: entry.id.clone(),
        });
    }
    let parsed = parse_args(&entry.args, &entry.id, given)?;
    Ok(Resolved {
        id: entry.id.clone(),
        input: serialize_args(&entry.args, &parsed),
    })
}

/// What one key press resolves to. The rehearsal never performs the
/// route; the host applies it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum KeyRoute {
    /// Run the command with this qualified id.
    Command {
        /// The qualified id.
        id: String,
    },
    /// Run the built-in action, with its count when it takes one.
    Action {
        /// The action name.
        name: &'static str,
        /// The integer count.
        count: Option<i64>,
    },
    /// Swallow the key.
    Nop,
    /// No binding holds this key.
    Unbound,
}

/// Resolve one key press in `mode` for `client` through the registry.
/// An exact-client binding beats one declared for both clients, and a
/// binding whose availability does not hold for `facts` routes as
/// unbound.
#[must_use]
pub(crate) fn route_key(
    registry: &Registry,
    mode: Mode,
    client: Client,
    keys: &[Key],
    facts: impl Fn(Fact) -> bool + Copy,
) -> KeyRoute {
    let Some(binding) = registry.binding(mode, client, keys) else {
        return KeyRoute::Unbound;
    };
    if !binding.availability.holds(facts) {
        return KeyRoute::Unbound;
    }
    match &binding.rhs {
        RhsTarget::Command { id } => KeyRoute::Command { id: id.clone() },
        RhsTarget::Action { name, count } => KeyRoute::Action {
            name,
            count: *count,
        },
        RhsTarget::Nop => KeyRoute::Nop,
        RhsTarget::Remove => KeyRoute::Unbound,
    }
}

/// One argument of a viewed command.
#[derive(Serialize)]
pub(crate) struct ArgRow {
    /// Argument name.
    pub name: String,
    /// Argument kind.
    pub kind: String,
    /// Accepted values of a choice.
    pub values: Vec<String>,
    /// Whether the argument may be omitted.
    pub optional: bool,
}

/// One row of the slash view.
#[derive(Serialize)]
pub(crate) struct SlashRow {
    /// Qualified id.
    pub id: String,
    /// Alternate names.
    pub aliases: Vec<String>,
    /// One-line description.
    pub description: String,
    /// The facts that must hold, in fact-set order.
    pub when: Vec<String>,
    /// Typed arguments, in declaration order.
    pub args: Vec<ArgRow>,
    /// Registry layer.
    pub layer: u64,
    /// Owning package, or `builtin`.
    pub owner: String,
}

/// One row of the keymap and desktop views.
#[derive(Serialize)]
pub(crate) struct KeymapRow {
    /// The mode letter.
    pub mode: String,
    /// The notation as declared, before `<leader>` expansion.
    pub lhs: String,
    /// The expanded sequence.
    pub keys: String,
    /// The client scope the binding is declared for.
    pub client: String,
    /// What the key does.
    pub rhs: RhsRow,
    /// The facts that must hold, in fact-set order.
    pub when: Vec<String>,
    /// Registry layer.
    pub layer: u64,
    /// Owning package, or `builtin`.
    pub owner: String,
}

/// What one viewed key does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum RhsRow {
    /// Run a command.
    Command {
        /// The qualified id.
        id: String,
    },
    /// Run a built-in action.
    Action {
        /// The action name.
        name: String,
        /// The integer count.
        count: Option<i64>,
    },
    /// Swallow the key.
    Nop,
}

/// One row of the help view's action table.
#[derive(Serialize)]
pub(crate) struct ActionRow {
    /// The action name.
    pub name: String,
    /// One-line description.
    pub doc: String,
    /// Whether the action takes an integer count.
    pub takes_arg: bool,
    /// The keys the built-in layer maps to it, in notation.
    pub default_keys: Vec<String>,
}

/// One row of the help view's command table.
#[derive(Serialize)]
pub(crate) struct HelpCommand {
    /// Qualified id.
    pub id: String,
    /// One-line description.
    pub description: String,
    /// Typed arguments, in declaration order.
    pub args: Vec<ArgRow>,
}

/// The help view: every command and action the registry serves.
#[derive(Serialize)]
pub(crate) struct HelpView {
    /// Commands with their typed arguments.
    pub commands: Vec<HelpCommand>,
    /// Actions with their documentation and default keys.
    pub actions: Vec<ActionRow>,
}

/// The four views of one registry, each computable from it alone.
#[derive(Serialize)]
pub(crate) struct RegistryViews {
    /// The slash list.
    pub slash: Vec<SlashRow>,
    /// The keymap view.
    pub keymap: Vec<KeymapRow>,
    /// The desktop shortcut view.
    pub desktop: Vec<KeymapRow>,
    /// The help view.
    pub help: HelpView,
}

fn args_of(specs: &[ArgSpec]) -> Vec<ArgRow> {
    specs
        .iter()
        .map(|spec| ArgRow {
            name: spec.name.clone(),
            kind: spec.kind.as_str().to_owned(),
            values: spec.values.clone(),
            optional: spec.optional,
        })
        .collect()
}

fn facts_of(availability: &kage_plugin::registry::Availability) -> Vec<String> {
    availability
        .facts()
        .iter()
        .map(|fact| fact.as_str().to_owned())
        .collect()
}

/// Render the four views of `registry`. The keymap view lists every
/// binding; the desktop view lists the bindings that cover the desktop
/// client.
#[must_use]
pub(crate) fn views(registry: &Registry) -> RegistryViews {
    fn row(binding: &kage_plugin::registry::Binding) -> KeymapRow {
        KeymapRow {
            mode: binding.key.mode.as_str().to_owned(),
            lhs: binding.lhs.clone(),
            keys: display_keys(&binding.key.keys),
            client: binding.key.client.as_str().to_owned(),
            rhs: match &binding.rhs {
                RhsTarget::Command { id } => RhsRow::Command { id: id.clone() },
                RhsTarget::Action { name, count } => RhsRow::Action {
                    name: (*name).to_owned(),
                    count: *count,
                },
                RhsTarget::Nop | RhsTarget::Remove => RhsRow::Nop,
            },
            when: facts_of(&binding.availability),
            layer: binding.provenance.layer,
            owner: binding.provenance.owner.clone(),
        }
    }
    let slash = registry
        .commands()
        .map(|entry| SlashRow {
            id: entry.id.clone(),
            aliases: entry.aliases.clone(),
            description: entry.description.clone(),
            when: facts_of(&entry.availability),
            args: args_of(&entry.args),
            layer: entry.provenance.layer,
            owner: entry.provenance.owner.clone(),
        })
        .collect();
    let terminal_and_both = registry.bindings_for(Client::Terminal);
    let desktop_only = registry
        .bindings_for(Client::Desktop)
        .into_iter()
        .filter(|binding| binding.key.client == kage_plugin::registry::ClientScope::Desktop);
    let keymap = terminal_and_both
        .into_iter()
        .chain(desktop_only)
        .map(row)
        .collect();
    let desktop = registry
        .bindings_for(Client::Desktop)
        .into_iter()
        .map(row)
        .collect();
    let help = HelpView {
        commands: registry
            .commands()
            .map(|entry| HelpCommand {
                id: entry.id.clone(),
                description: entry.description.clone(),
                args: args_of(&entry.args),
            })
            .collect(),
        actions: registry
            .actions()
            .map(|entry| ActionRow {
                name: entry.name.to_owned(),
                doc: entry.doc.to_owned(),
                takes_arg: entry.takes_arg,
                default_keys: entry.default_keys.clone(),
            })
            .collect(),
    };
    RegistryViews {
        slash,
        keymap,
        desktop,
        help,
    }
}

/// One observer verdict as the runtime ran it. The worker name is the
/// proof of execution off the caller's thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Observation {
    /// The package that declared the observer.
    pub owner: String,
    /// The observer name inside that package.
    pub observer: String,
    /// Whether the verdict consumed the key.
    pub consumed: bool,
    /// The worker thread the verdict ran on.
    pub worker: String,
}

/// Deliver one key to the observers the merged registry serves, in
/// load order. Keys of host-owned surfaces never arrive: a source that
/// does not deliver returns without running any handler. An observer
/// whose condition does not hold for `facts`, or that a later layer
/// removed, is skipped. Each verdict runs on its own named worker
/// thread with the shared deadline, and the first consuming verdict
/// stops the rest. Every other verdict, a failed call and a deadline
/// expiry pass the key through.
pub(crate) fn observe_key(
    registry: &Registry,
    packages: &[Arc<Prepared>],
    key: &str,
    source: KeySource,
    facts: impl Fn(Fact) -> bool + Copy,
    deadline: Instant,
    cancel: &stav::CancelToken,
) -> Vec<Observation> {
    if !source.delivers() {
        return Vec::new();
    }
    let mut seen = Vec::new();
    for entry in registry.observers_in_load_order() {
        let Some((owner, observer)) = entry.id.split_once('.') else {
            continue;
        };
        if !entry.condition.holds(facts) {
            continue;
        }
        let Some(package) = packages
            .iter()
            .find(|package| package.registration().owner == owner)
        else {
            continue;
        };
        let worker = thread::Builder::new()
            .name(OBSERVER_WORKER.into())
            .spawn({
                let package = Arc::clone(package);
                let observer = observer.to_owned();
                let key = key.to_owned();
                let cancel = cancel.clone();
                move || {
                    let worker = thread::current().name().unwrap_or("").to_owned();
                    let consumed = package
                        .observe_key(&observer, &key, deadline, &cancel)
                        .unwrap_or(false);
                    (worker, consumed)
                }
            })
            .expect("spawn the observer worker");
        let (worker_name, consumed) = worker.join().expect("the observer worker");
        seen.push(Observation {
            owner: owner.to_owned(),
            observer: observer.to_owned(),
            consumed,
            worker: worker_name,
        });
        if consumed {
            return seen;
        }
    }
    seen
}

#[cfg(test)]
mod tests;
