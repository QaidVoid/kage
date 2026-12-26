//! `kage config`: diagnostics over the composed settings.
//!
//! `explain` resolves the effective configuration through the same
//! composition resolver the layers feed, reads the provenance every
//! value records there, and prints the origin chain with secrets
//! redacted. The group is hidden until it is documented for regular
//! use.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use kage_core::config::Config;
use kage_core::config::composition::{
    Environment, Fields, LayerFile, Layers, Origin, Resolved, Site, admitted_fields, toml_lines,
};
use serde_json::Value;

use crate::ConfigAction;

/// Run one `kage config` action.
pub(crate) fn run(action: ConfigAction) -> ExitCode {
    match action {
        ConfigAction::Explain { path } => explain(path.as_deref()),
    }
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
    if let Some(user_path) = Config::default_path()
        && let Some((fields, file)) = file_layer(&user_path)?
    {
        let (fields, keys) = admitted_fields(&fields);
        dropped.extend(keys);
        layers.user = fields;
        layers.user_file = Some(file);
    }
    if let Some((fields, file)) = project_layer(&workdir)? {
        let (fields, keys) = admitted_fields(&fields);
        dropped.extend(keys);
        layers.filtered_project = fields;
        layers.project_file = Some(file);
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

/// The checked fields of one file-backed layer and the provenance of
/// its keys. A missing file contributes nothing; a file that does not
/// parse is an error.
fn file_layer(path: &Path) -> Result<Option<(Fields, LayerFile)>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("cannot read {}: {err}", path.display())),
    };
    let lines = toml_lines(&text).ok_or_else(|| format!("cannot parse {}", path.display()))?;
    let fields: Fields =
        toml::from_str(&text).map_err(|err| format!("cannot parse {}: {err}", path.display()))?;
    Ok(Some((
        fields,
        LayerFile {
            path: path.to_path_buf(),
            lines,
        },
    )))
}

/// The project layer the loader applies: the trust-filtered fields,
/// with the lines of the file as written. The filter reads the file
/// itself, and the line map comes from a second read, so a file
/// rewritten between the two reads can pair values and lines from
/// different snapshots; this is a diagnostic, not a load. A project
/// file that cannot be read contributes nothing, exactly as the
/// loader's filter treats it.
fn project_layer(workdir: &Path) -> Result<Option<(Fields, LayerFile)>, String> {
    let path = Config::project_path(workdir);
    let Some(filtered) = kage_core::trust::filtered_project(workdir) else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(&path)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    let lines = toml_lines(&text).ok_or_else(|| format!("cannot parse {}", path.display()))?;
    let fields: Fields = toml::from_str(&filtered)
        .map_err(|err| format!("cannot parse {}: {err}", path.display()))?;
    Ok(Some((fields, LayerFile { path, lines })))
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
