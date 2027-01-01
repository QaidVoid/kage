//! Finds the packages of a project and the commands they build on.

use std::collections::BTreeSet;
use std::collections::btree_map::Entry;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kage_core::config::{
    AcpAgent, Config, McpServer, PluginsConfig, ProvidersConfig, ShellConfig, WithheldEnv,
};
use kage_core::sync::lock;
use kage_plugin::registry::{ArgKind, ArgSpec, BuiltinCommand, Registry};
use kage_plugin::{
    Capability, Descriptor, DiscoveryEntries, LogLevel, PackageSource, PluginRuntime, SharedHostLog,
};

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

/// The loaded packages that have every grant, with what they declare.
fn declared(config: &PluginsConfig) -> Vec<(PackageSource, Descriptor)> {
    let Ok(dir) = crate::plugins_dir() else {
        return Vec::new();
    };
    sources(&dir, config, &kage_plugin::default_host_log())
        .into_iter()
        .filter_map(|source| {
            let descriptor = kage_plugin::host::declared(&source)?;
            Some((source, descriptor))
        })
        .collect()
}

/// The directories of one kind that the loaded packages declare.
pub(crate) fn resource_dirs(
    config: &PluginsConfig,
    kind: impl Fn(DiscoveryEntries) -> Vec<PathBuf>,
) -> Vec<PathBuf> {
    declared(config)
        .into_iter()
        .flat_map(|(source, descriptor)| {
            let dirs = kind(descriptor.resources);
            dirs.into_iter().map(move |dir| source.dir.join(dir))
        })
        .collect()
}

/// The directories theme files are read from, the user's first.
pub(crate) fn theme_dirs(config: &PluginsConfig) -> Vec<PathBuf> {
    let mut dirs: Vec<_> = crate::themes_dir().into_iter().collect();
    dirs.extend(resource_dirs(config, |found| found.themes));
    dirs
}

/// Add the MCP servers of the loaded packages to those `config`
/// declares. Their processes start without the variables that hold
/// secrets, except those the package was granted. A server of the user
/// keeps its name, and the first package with a name has it.
pub(crate) fn add_servers(config: &mut Config) {
    let packages = declared(&config.plugins);
    if packages
        .iter()
        .all(|(_, found)| found.mcp_servers.is_empty())
    {
        return;
    }
    let hidden = shell(config).scrub_env;
    for (source, descriptor) in packages {
        let withheld = withheld(&hidden, &source);
        for (name, server) in descriptor.mcp_servers {
            let withheld = withheld.clone();
            let server = McpServer { withheld, ..server };
            config.mcp.servers.entry(name).or_insert(server);
        }
    }
}

/// Add the external ACP agents of the loaded packages to those `config`
/// declares, on the terms of [`add_servers`]. Returns the names added.
pub(crate) fn add_acp_agents(config: &mut Config) -> Vec<String> {
    let mut packages = declared(&config.plugins);
    packages.retain(|(_, found)| !found.acp_agents.is_empty());
    if packages.is_empty() {
        return Vec::new();
    }
    let hidden = shell(config).scrub_env;
    let mut added = Vec::new();
    for (source, descriptor) in packages {
        let withheld = withheld(&hidden, &source);
        for (name, agent) in descriptor.acp_agents {
            if let Entry::Vacant(free) = config.acp.agents.entry(name) {
                added.push(free.key().clone());
                free.insert(AcpAgent {
                    withheld: withheld.clone(),
                    ..agent
                });
            }
        }
    }
    added
}

/// What the processes of the package at `source` do not see: the variables
/// `hidden` matches, except those the package was granted.
fn withheld(hidden: &[String], source: &PackageSource) -> WithheldEnv {
    let kept = source.grants.iter().filter_map(|grant| match grant {
        Capability::Env(name) => Some(name.clone()),
        _ => None,
    });
    WithheldEnv {
        hidden: hidden.to_vec(),
        kept: kept.collect(),
    }
}

/// Add the model providers of the loaded packages to those `config`
/// declares. A provider of the user keeps its id. Returns what is wrong
/// with the ones left out.
pub(crate) fn add_providers(config: &mut Config) -> Vec<String> {
    let packages = declared(&config.plugins);
    merge_providers(config, packages)
}

/// The shell settings of `config`, which hide the variables that hold
/// provider keys too.
pub(crate) fn shell(config: &Config) -> ShellConfig {
    let mut known = config.clone();
    add_providers(&mut known);
    ShellConfig {
        scrub_env: known.hidden_env(),
        ..known.shell
    }
}

fn merge_providers(config: &mut Config, packages: Vec<(PackageSource, Descriptor)>) -> Vec<String> {
    let mut problems = Vec::new();
    let mine: BTreeSet<String> = config.providers.custom.keys().cloned().collect();
    for (source, descriptor) in packages {
        for (id, provider) in descriptor.providers {
            if mine.contains(&id) {
                continue;
            }
            let alone = ProvidersConfig {
                custom: [(id.clone(), provider.clone())].into(),
                ..ProvidersConfig::default()
            };
            let taken = crate::providers::is_catalog_provider(&id)
                || config.providers.custom.contains_key(&id);
            let problem = if taken {
                Some("the id is taken".to_owned())
            } else {
                crate::providers::validate_providers(&alone).err()
            };
            match problem {
                Some(problem) => problems.push(format!(
                    "package `{}`: provider `{id}`: {problem}",
                    source.name
                )),
                None => {
                    config.providers.custom.insert(id, provider);
                }
            }
        }
    }
    problems
}

/// The runtime of a run without a shared host, or `None` when no
/// package loads.
pub(crate) fn print_runtime(workdir: &Path) -> Option<Arc<PluginRuntime>> {
    let sink = kage_plugin::default_host_log();
    let config = Config::load_layered(workdir).unwrap_or_else(|e| {
        lock(&sink).log(
            LogLevel::Warn,
            &format!("plugins: {e}; loading with the defaults"),
        );
        Config::default()
    });
    let runtime = crate::rpc::projects::load(workdir, &config, &sink, None);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_package_provider_yields_to_mine_and_takes_no_known_id() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("acme");
        std::fs::create_dir(&dir).unwrap();
        let provider = "{ base_url = \"https://acme.example/v1\", api_key_env = \"\", \
                        models = [{ id = \"m\" }] }";
        for (file, text) in [
            (
                "stav.pkg.stav",
                "name = \"acme\"\nversion = \"0.1.0\"\n".to_owned(),
            ),
            ("init.stav", String::new()),
            (
                "kage.plugin.stav",
                format!(
                    "descriptor_version = 1\napi = 1\ncapabilities = []\nhosts = [\"acme.example\"]\n\
                     providers = {{ fresh = {provider}, mine = {provider}, deepseek = {provider} }}\n"
                ),
            ),
        ] {
            std::fs::write(dir.join(file), text).unwrap();
        }
        let source = PackageSource {
            name: "acme".to_owned(),
            dir,
            grants: vec![Capability::Net("acme.example".to_owned())],
        };
        let found = kage_plugin::host::declared(&source).unwrap();
        let mut config: Config = serde_json::from_value(serde_json::json!({
            "providers": { "custom": { "mine": { "base_url": "http://localhost:1" } } }
        }))
        .unwrap();
        let problems = merge_providers(&mut config, vec![(source, found)]);
        let custom = &config.providers.custom;
        assert_eq!(custom["fresh"].base_url, "https://acme.example/v1");
        assert_eq!(custom["mine"].base_url, "http://localhost:1");
        assert!(!custom.contains_key("deepseek"));
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("deepseek"), "{problems:?}");
    }

    #[test]
    fn protected_commands_are_protected_under_every_name() {
        let protected = kage_plugin::registry::PROTECTED_COMMANDS;
        let mut names = Vec::new();
        for command in builtin_commands() {
            let all = [command.aliases, vec![command.name]].concat();
            if all.iter().any(|name| protected.contains(&name.as_str())) {
                names.extend(all);
            }
        }
        names.sort();
        assert_eq!(names, protected);
    }
}
