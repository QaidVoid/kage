//! Finds the packages of a project and the commands they build on.

use std::path::Path;
use std::sync::Arc;

use kage_core::config::PluginsConfig;
use kage_core::sync::lock;
use kage_plugin::registry::{ArgKind, ArgSpec, BuiltinCommand, Registry};
use kage_plugin::{Capability, LogLevel, PackageSource, PluginRuntime, SharedHostLog};

/// The packages under `dir` that `config` loads, with what the user
/// granted each. A directory that cannot be read is logged to `sink`.
pub(crate) fn sources(
    dir: &Path,
    config: &PluginsConfig,
    sink: &SharedHostLog,
) -> Vec<PackageSource> {
    let found = kage_plugin::package::discover(dir).unwrap_or_else(|error| {
        let error = format!("packages: {}: {error}", dir.display());
        lock(sink).log(LogLevel::Error, &error);
        Vec::new()
    });
    found
        .into_iter()
        .filter(|package| config.loads(&package.name))
        .map(|package| {
            let granted = config.capabilities.get(&package.name);
            PackageSource {
                grants: granted
                    .into_iter()
                    .flatten()
                    .filter_map(|name| Capability::parse(name))
                    .collect(),
                name: package.name,
                dir: package.dir,
            }
        })
        .collect()
}

/// The runtime of a run without a shared host, or `None` when no
/// package loads.
pub(crate) fn print_runtime(workdir: &Path) -> Option<Arc<PluginRuntime>> {
    let runtime = crate::rpc::projects::load(workdir, &kage_plugin::default_host_log());
    runtime.packages().is_some().then_some(runtime)
}

/// The actions, default keys and slash commands packages merge over.
pub(crate) fn base_registry() -> Registry {
    let mut registry = Registry::builtin();
    registry.add_builtin_commands(builtin_commands());
    registry
}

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
