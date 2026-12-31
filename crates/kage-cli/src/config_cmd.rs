//! `kage config`: tools for the settings files.
//!
//! `migrate` converts the files of an older kage. `explain` resolves
//! the effective configuration through the same composition resolver the layers feed, reads the provenance every
//! value records there, and prints the origin chain with secrets
//! redacted.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use kage_core::config::Config;
use kage_core::config::composition::{
    Environment, LayerFile, Layers, Origin, Resolved, Site, admitted_fields,
};
use kage_core::config::files::{self, Document, Fields, UserFiles};
use kage_core::trust;
use serde_json::Value;

use crate::ConfigAction;
use crate::auth::{self, AuthStore};
use crate::mcp_auth::{self, McpAuthStore};
use crate::state::{self, State};

/// Run one `kage config` action.
pub(crate) fn run(action: ConfigAction) -> ExitCode {
    match action {
        ConfigAction::Explain { path } => explain(path.as_deref()),
        ConfigAction::Migrate => migrate(),
    }
}

/// A file of an older kage, and how to convert it.
struct OldFile {
    old: PathBuf,
    new: PathBuf,
    convert: fn(&Path, &Path) -> Result<(), String>,
}

/// The JSON files of an older kage that have no Stav file yet.
fn old_files() -> Vec<OldFile> {
    let file = |new: Result<PathBuf, String>, legacy: &str, convert| {
        let new = new.ok()?;
        let old = new.with_file_name(legacy);
        (old.exists() && !new.exists()).then_some(OldFile { old, new, convert })
    };
    [
        file(AuthStore::default_path(), auth::LEGACY_FILE, |old, new| {
            legacy(old, AuthStore::from_legacy)?.save_to(new)
        }),
        file(
            McpAuthStore::default_path(),
            mcp_auth::LEGACY_FILE,
            |old, new| legacy(old, |text| serde_json::from_str::<McpAuthStore>(text))?.save_to(new),
        ),
        file(State::default_path(), state::LEGACY_FILE, |old, new| {
            let state = legacy(old, |text| serde_json::from_str::<State>(text));
            state
                .unwrap_or_else(|error| {
                    eprintln!(
                        "kage: {}: {error}; starting from empty state",
                        old.display()
                    );
                    State::empty()
                })
                .save_to(new)
        }),
        file(
            trust::store_path().map_err(|err| err.to_string()),
            trust::LEGACY_STORE_FILE,
            |old, _| trust::convert_store(old).map_err(|err| err.to_string()),
        ),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn legacy<T>(old: &Path, parse: fn(&str) -> serde_json::Result<T>) -> Result<T, String> {
    let text = std::fs::read_to_string(old).map_err(|err| err.to_string())?;
    parse(&text)
        .map_err(|err| format!("line {}, column {}: invalid JSON", err.line(), err.column()))
}

/// Refuses to go on while your credentials, trust or state are still in
/// the files of an older kage.
///
/// # Errors
///
/// Names those files and the command that converts them.
pub(crate) fn check_migrated() -> Result<(), String> {
    let old: Vec<String> = old_files()
        .iter()
        .map(|file| file.old.display().to_string())
        .collect();
    if old.is_empty() {
        return Ok(());
    }
    Err(format!(
        "kage no longer reads {}. Run `kage config migrate` to convert what an older kage saved",
        old.join(", ")
    ))
}

/// Convert the user's `config.toml`, the one of the project in the
/// current directory, and the files an older kage saved.
fn migrate() -> ExitCode {
    let workdir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let targets = Config::default_path()
        .into_iter()
        .chain([Config::project_path(&workdir)]);
    let mut found = false;
    let mut failed = false;
    for target in targets {
        let old = target.with_file_name(files::LEGACY_FILE);
        if !old.exists() {
            continue;
        }
        found = true;
        if target.exists() {
            println!(
                "{} already exists, so {} was not converted",
                target.display(),
                old.display()
            );
            continue;
        }
        match convert(&old, &target) {
            Ok(dropped) => {
                println!("wrote {}", target.display());
                if !dropped.is_empty() {
                    println!(
                        "  left out, because kage has no such setting or cannot use its value:"
                    );
                }
                for key in dropped {
                    println!("    {key}");
                }
                println!(
                    "  {} is no longer read, so you can delete it",
                    old.display()
                );
            }
            Err(err) => {
                eprintln!("kage: config migrate: {err}");
                failed = true;
            }
        }
    }
    for OldFile { old, new, convert } in old_files().into_iter().chain(old_themes()) {
        found = true;
        match convert(&old, &new) {
            Ok(()) => println!(
                "wrote {}\n  {} is no longer read, so you can delete it",
                new.display(),
                old.display()
            ),
            Err(err) => {
                eprintln!("kage: config migrate: {}: {err}", old.display());
                failed = true;
            }
        }
    }
    if !found {
        println!("nothing to convert");
    }
    let lua = lua_leftovers();
    if !lua.is_empty() {
        println!("Lua no longer loads. To keep these, write them anew as Stav packages:");
        for path in lua {
            println!("  {}", path.display());
        }
    }
    #[cfg(unix)]
    if let Some(version) = crate::shared_host::other_version() {
        println!(
            "a shared host of kage {version} still runs and saves to the old files. Stop it with `kage host stop`"
        );
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// The TOML themes of an older kage that have no Stav file yet.
fn old_themes() -> Vec<OldFile> {
    let entries = crate::themes_dir().and_then(|dir| dir.read_dir().map_err(|e| e.to_string()));
    let mut themes: Vec<OldFile> = entries
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|old| old.extension().is_some_and(|ext| ext == "toml"))
        .map(|old| OldFile {
            new: old.with_extension("theme.stav"),
            old,
            convert: convert_theme,
        })
        .filter(|theme| !theme.new.exists())
        .collect();
    themes.sort_by(|a, b| a.old.cmp(&b.old));
    themes
}

fn convert_theme(old: &Path, new: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(old).map_err(|err| err.to_string())?;
    let theme: Value = toml::from_str(&text).map_err(|err| err.message().to_owned())?;
    let body = kage_plugin::typed_input::render_theme(&theme)?;
    let name = old.file_stem().unwrap_or_default().to_string_lossy();
    kage_core::fsutil::atomic_write(new, body.as_bytes()).map_err(|err| err.to_string())?;
    kage_plugin::typed_input::check_theme(new, &name)
        .map(drop)
        .map_err(|err| {
            let _ = std::fs::remove_file(new);
            err.to_string()
        })
}

/// The Lua files of an older kage: `init.lua` and `lua/` beside the
/// settings, and the scripts and packages of the plugins directory.
fn lua_leftovers() -> Vec<PathBuf> {
    let mut found = Vec::new();
    if let Ok(config) = crate::paths::config_dir() {
        found.extend([config.join("init.lua"), config.join("lua")]);
        found.retain(|path| path.exists());
    }
    let plugins = crate::plugins_dir().and_then(|dir| dir.read_dir().map_err(|e| e.to_string()));
    let entries = plugins.into_iter().flatten().flatten();
    let mut plugins: Vec<PathBuf> = entries
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|ext| ext == "lua")
                || (path.join("init.lua").exists() && !kage_plugin::package::is_package(path))
        })
        .collect();
    plugins.sort();
    found.extend(plugins);
    found
}

/// Write the settings of the TOML file `old` to the new Stav file
/// `target`, and return the keys that have no setting any more.
fn convert(old: &Path, target: &Path) -> Result<Vec<String>, String> {
    let failed = |path: &Path, err: &dyn std::fmt::Display| format!("{}: {err}", path.display());
    let text = std::fs::read_to_string(old).map_err(|err| failed(old, &err))?;
    let mut written: Fields = toml::from_str::<toml::Table>(&text)
        .map_err(|err| failed(old, &err.message()))
        .and_then(|table| {
            serde_json::from_value(serde_json::to_value(table).map_err(|err| failed(old, &err))?)
                .map_err(|err| failed(old, &err))
        })?;
    let trust = written.remove("trust");
    let (mut settings, mut dropped) = admitted_fields(&written);
    drop_retired_grants(&mut settings, &mut dropped);
    if let Some(trust) = trust {
        settings.insert("trust".to_owned(), trust);
    }
    let body = files::render(&settings).map_err(|err| failed(old, &err))?;
    kage_core::fsutil::atomic_write_private(target, body.as_bytes())
        .map_err(|err| failed(target, &err))?;
    if let Err(err) = files::read(target) {
        let _ = std::fs::remove_file(target);
        return Err(failed(old, &err));
    }
    Ok(dropped)
}

/// Remove the capabilities only Lua plugins had from
/// `plugins.capabilities`, and add their paths to `dropped`.
fn drop_retired_grants(settings: &mut Fields, dropped: &mut Vec<String>) {
    let Some(plugins) = settings
        .get_mut("plugins")
        .and_then(|plugins| plugins.get_mut("capabilities"))
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    plugins.retain(|plugin, grants| {
        let Some(grants) = grants.as_array_mut() else {
            return true;
        };
        grants.retain(|grant| {
            let name = grant.as_str().unwrap_or_default();
            let known = kage_plugin::check_capability(name).is_ok();
            if !known {
                dropped.push(format!("plugins.capabilities.{plugin}: {name}"));
            }
            known
        });
        !grants.is_empty()
    });
}

fn explain(path: Option<&str>) -> ExitCode {
    match explain_values(path) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("kage: config explain: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Resolve the layers of the current directory the way the host loads
/// them, and print every effective value with its origin chain.
fn explain_values(path: Option<&str>) -> Result<(), String> {
    let workdir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut layers = Layers::default();
    let mut dropped = Vec::new();
    let mut admit = |document: Document, path: PathBuf| -> (Fields, Option<LayerFile>) {
        let (fields, keys) = admitted_fields(&document.fields);
        dropped.extend(keys);
        let lines = document.lines;
        (fields, Some(LayerFile { path, lines }))
    };
    if let Some(path) = Config::default_path() {
        let user = UserFiles::read(&path).map_err(|err| err.to_string())?;
        let managed = files::managed_path(&path);
        (layers.user, layers.user_file) = admit(user.user, path);
        (layers.managed, layers.managed_file) = admit(user.managed, managed);
    }
    if let Some(project) =
        kage_core::trust::filtered_project(&workdir).map_err(|err| err.to_string())?
    {
        let path = Config::project_path(&workdir);
        (layers.filtered_project, layers.project_file) = admit(project, path);
    }
    if !dropped.is_empty() {
        eprintln!(
            "kage: config explain: dropped keys the settings do not carry: {}",
            dropped.join(", ")
        );
    }
    let environment =
        Environment::capture().map_err(|_| "cannot decode the KAGE_ overrides".to_owned())?;
    let known = crate::providers::known_providers();
    let builtin: Vec<&str> = known.iter().filter(|p| !p.custom).map(|p| p.id).collect();
    let overridable: Vec<&str> = known
        .iter()
        .filter(|p| p.overridable)
        .map(|p| p.id)
        .collect();
    let resolved = layers
        .resolve_project(
            &layers.filtered_project,
            &environment,
            &builtin,
            &overridable,
        )
        .map_err(|err| err.to_string())?;
    let mut config = resolved.config.clone();
    crate::rpc::redact_secrets(&mut config);
    let effective = serde_json::to_value(&config).map_err(|err| err.to_string())?;
    let mut out = String::new();
    match path {
        None => walk(&effective, &mut Vec::new(), &resolved, &mut out),
        Some(path) => {
            let segments: Vec<&str> = path.split('.').collect();
            let Some(value) = descend(&effective, &segments) else {
                return Err(format!("no value at {path}"));
            };
            walk(
                value,
                &mut segments.iter().map(|s| (*s).to_owned()).collect(),
                &resolved,
                &mut out,
            );
        }
    }
    let stdout = std::io::stdout();
    let mut sink = stdout.lock();
    if let Err(err) = std::io::Write::write_all(&mut sink, out.as_bytes())
        && err.kind() != std::io::ErrorKind::BrokenPipe
    {
        return Err(format!("cannot write the explanation: {err}"));
    }
    Ok(())
}

/// Print every leaf of `value`, keys sorted, one record each.
fn walk(value: &Value, prefix: &mut Vec<String>, resolved: &Resolved, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            for (key, item) in entries {
                prefix.push(key.clone());
                walk(item, prefix, resolved, out);
                prefix.pop();
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                prefix.push(index.to_string());
                walk(item, prefix, resolved, out);
                prefix.pop();
            }
        }
        leaf => {
            let segments: Vec<&str> = prefix.iter().map(String::as_str).collect();
            let chain = resolved.chain(&segments);
            let rendered = serde_json::to_string(leaf).unwrap_or_default();
            let _ = writeln!(out, "{} = {rendered}", prefix.join("."));
            let Some((winner, shadowed)) = chain.split_first() else {
                return;
            };
            let _ = writeln!(
                out,
                "  origin: {} ({})",
                origin_label(winner.0),
                site_label(&winner.1)
            );
            if !shadowed.is_empty() {
                let displaced: Vec<String> = shadowed
                    .iter()
                    .map(|(origin, displaced_site)| {
                        format!("{} ({})", origin_label(*origin), site_label(displaced_site))
                    })
                    .collect();
                let _ = writeln!(out, "  shadowed: {}", displaced.join(", "));
            }
        }
    }
}

/// The value at the dotted `segments` of a settings tree.
fn descend<'a>(value: &'a Value, segments: &[&str]) -> Option<&'a Value> {
    let mut current = value;
    for segment in segments {
        current = match current {
            Value::Object(map) => map.get(*segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

/// The layer's fixed lowercase label.
fn origin_label(origin: Origin) -> &'static str {
    match origin {
        Origin::Default => "default",
        Origin::User => "user",
        Origin::Managed => "managed",
        Origin::Project => "project",
        Origin::Environment => "environment",
    }
}

/// The physical position a value came from.
fn site_label(site: &Site) -> String {
    match site {
        Site::Default => "default".to_owned(),
        Site::File {
            path,
            line: Some(line),
        } => format!("{path}:{line}"),
        Site::File { path, line: None } => path.clone(),
        Site::Variable { name } => name.clone(),
    }
}
