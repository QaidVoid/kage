//! Classify the parser tree before serde interpretation. A user key named
//! like the TOML deserializer's datetime marker must not hide sibling fields.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use kage_core::config::composition::{Fields, check_managed_shape};
use serde_json::Value;
use toml::de::{DeTable, DeValue};

use super::capture::{Entry, Snapshot, plugin_path};
use super::{Action, Error, Item, Kind, Root};
use crate::typed_input::syntax::name_component;

#[derive(Default)]
struct Restrictions {
    disabled: BTreeSet<String>,
    allowlists: Vec<BTreeSet<String>>,
}

impl Restrictions {
    fn read(&mut self, config: &DeTable<'_>) {
        let Some(plugins) = config.get("plugins") else {
            return;
        };
        for key in ["disabled", "enabled"] {
            if let Some(names) = plugins
                .get_ref()
                .get(key)
                .and_then(|v| v.get_ref().as_array())
            {
                let set = names
                    .iter()
                    .filter_map(|v| v.get_ref().as_str())
                    .map(str::to_owned);
                if key == "disabled" {
                    self.disabled.extend(set);
                } else if !names.is_empty() {
                    self.allowlists.push(set.collect());
                }
            }
        }
    }

    fn excludes(&self, name: &str) -> bool {
        self.disabled.contains(name) || self.allowlists.iter().any(|list| !list.contains(name))
    }
}

/// A top-level symbolic link may be a development package. Do not
/// follow it to decide a possible collision. A hard-linked regular file
/// with no script suffix cannot be a package directory.
fn install_name(role: Root, path: &Path, entry: &Entry) -> Option<String> {
    let relative = plugin_path(role, path)?;
    let mut parts = relative.iter();
    let first = parts.next()?;
    if first.as_encoded_bytes().starts_with(b".")
        || entry.kind == Kind::Lock
        || (entry.kind == Kind::Unknown && (!entry.linked || entry.regular))
    {
        return None;
    }
    let name = if parts.next().is_none()
        && !entry.directory
        && relative.extension().is_some_and(|e| e == "lua")
    {
        relative.file_stem()?
    } else {
        first
    };
    name.to_str().map(str::to_owned)
}

pub(super) fn report(snapshot: &Snapshot) -> Result<Vec<Item>, Error> {
    let mut restrictions = Restrictions::default();
    let mut installs = BTreeMap::<_, usize>::new();
    for ((role, path), entry) in &snapshot.entries {
        if entry.kind == Kind::Config
            && let Some(text) = &entry.text
            && let Ok(table) = DeTable::parse(text)
        {
            restrictions.read(table.get_ref());
        }
        if plugin_path(*role, path).is_some_and(|p| p.components().count() == 1)
            && let Some(name) = install_name(*role, path, entry)
        {
            *installs.entry((*role, name)).or_default() += 1;
        }
    }
    let mut rows = Vec::new();
    let mut numbers = BTreeMap::<_, usize>::new();
    let mut key_budget = 4 * 1024 * 1024;
    for ((role, path), entry) in &snapshot.entries {
        let root = *role;
        let number = numbers.entry(root).or_default();
        *number += 1;
        let name = install_name(root, path, entry);
        let restricted = name.as_deref().is_some_and(|n| restrictions.excludes(n));
        let conflict =
            name.is_some_and(|n| installs.get(&(root, n)).is_some_and(|count| *count > 1));
        let item = Item {
            root,
            source: *number,
            field: None,
            kind: entry.kind,
            section: None,
            restricted,
            action: disposition(snapshot, root, path, entry),
        };
        push(&mut rows, item)?;
        if conflict && plugin_path(root, path).is_some_and(|p| p.components().count() == 1) {
            push(
                &mut rows,
                Item {
                    action: Action::ResolveConflict,
                    ..item
                },
            )?;
        }
        if entry.kind == Kind::Config
            && let Some(text) = &entry.text
            && let Ok(table) = DeTable::parse(text)
        {
            let first = rows.len();
            for (section, value) in table.get_ref() {
                settings(
                    &mut rows,
                    item,
                    &mut vec![Some(section.get_ref().as_ref())],
                    value.get_ref(),
                    &mut key_budget,
                )?;
            }
            for (index, row) in rows[first..].iter_mut().enumerate() {
                row.field = Some(index + 1);
            }
        }
    }
    Ok(rows)
}

fn push(rows: &mut Vec<Item>, item: Item) -> Result<(), Error> {
    if rows.len() == 8192 {
        return Err(Error::Limit);
    }
    rows.push(item);
    Ok(())
}

fn disposition(snapshot: &Snapshot, role: Root, path: &Path, entry: &Entry) -> Action {
    if entry.linked {
        return Action::ReviewAlias;
    }
    if entry.kind == Kind::Destination {
        return Action::CheckGeneration;
    }
    if entry.kind == Kind::Theme && !entry.regular {
        return Action::Repair;
    }
    if entry.kind == Kind::Theme
        && (!path
            .parent()
            .is_some_and(|p| p == Path::new("themes") || p == Path::new(".kage/themes"))
            || !path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(name_component))
    {
        return Action::ReviewThemePath;
    }
    if matches!(entry.kind, Kind::Directory | Kind::Unknown) && entry.directory {
        return Action::Preserve;
    }
    if entry.kind == Kind::Package {
        let complete = ["plugin.toml", "init.lua"].iter().all(|name| {
            snapshot
                .entries
                .get(&(role, path.join(name)))
                .is_some_and(|e| e.regular && !e.linked)
        });
        return if complete {
            Action::ReviewCode
        } else {
            Action::Repair
        };
    }
    if !entry.regular {
        return Action::Repair;
    }
    match entry.kind {
        Kind::Script | Kind::Module => Action::ReviewCode,
        Kind::PluginState | Kind::Lock | Kind::Unknown => Action::Preserve,
        Kind::Config | Kind::Manifest | Kind::Theme => {
            let Some(text) = &entry.text else {
                return Action::Repair;
            };
            let Ok(table) = DeTable::parse(text) else {
                return Action::Repair;
            };
            match entry.kind {
                Kind::Config if kage_core::config::Config::parse_legacy(text).is_ok() => {
                    Action::Validate
                }
                Kind::Manifest => manifest(path, text, table.get_ref()),
                Kind::Theme if role == Root::Project => Action::UserOnly,
                Kind::Theme
                    if table.get_ref().iter().all(|(key, value)| {
                        match key.get_ref().as_ref() {
                            "base" => value.get_ref().is_str(),
                            "transparent" => value.get_ref().is_bool(),
                            "colors" | "groups" | "gui" => value.get_ref().is_table(),
                            _ => false,
                        }
                    }) =>
                {
                    Action::ComparePalette
                }
                _ => Action::Repair,
            }
        }
        _ => Action::Repair,
    }
}

/// The keys of an old `plugin.toml` that decide how it converts.
#[derive(serde::Deserialize)]
struct Manifest {
    name: String,
    #[serde(rename = "version")]
    _version: semver::Version,
    api: i64,
    #[serde(default)]
    capabilities: Vec<String>,
}

impl Manifest {
    /// The newest plugin API generation an old package could name.
    const API: i64 = 3;

    fn parse(text: &str) -> Option<Self> {
        let manifest: Self = toml::from_str(text).ok()?;
        let valid = crate::package::check_name(&manifest.name).is_ok()
            && (1..=Self::API).contains(&manifest.api)
            && manifest
                .capabilities
                .iter()
                .all(|name| crate::capabilities::Capability::parse(name).is_ok());
        valid.then_some(manifest)
    }
}

fn manifest(path: &Path, text: &str, table: &DeTable<'_>) -> Action {
    let Some(manifest) = Manifest::parse(text) else {
        return Action::Repair;
    };
    if path
        .parent()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        != Some(&manifest.name)
        || table.keys().any(|k| {
            !matches!(
                k.get_ref().as_ref(),
                "name"
                    | "version"
                    | "api"
                    | "description"
                    | "capabilities"
                    | "authors"
                    | "license"
                    | "homepage"
                    | "repository"
                    | "tags"
            )
        })
    {
        return Action::Repair;
    }
    Action::ReviewCode
}

fn settings<'a>(
    rows: &mut Vec<Item>,
    parent: Item,
    path: &mut Vec<Option<&'a str>>,
    value: &'a DeValue<'_>,
    budget: &mut usize,
) -> Result<(), Error> {
    if path.len() > 24 {
        return Err(Error::Limit);
    }
    match value {
        DeValue::Table(t) if !t.is_empty() => {
            for (key, child) in t {
                path.push(Some(key.get_ref().as_ref()));
                settings(rows, parent, path, child.get_ref(), budget)?;
                path.pop();
            }
        }
        DeValue::Array(a) if !a.is_empty() => {
            for child in a {
                path.push(None);
                settings(rows, parent, path, child.get_ref(), budget)?;
                path.pop();
            }
        }
        _ => {
            for key in path.iter().flatten() {
                *budget = budget.checked_sub(key.len()).ok_or(Error::Limit)?;
            }
            let section = SECTIONS.iter().copied().find(|s| Some(*s) == path[0]);
            let (kind, action) = setting(parent.root, path, value);
            push(
                rows,
                Item {
                    kind,
                    section,
                    action,
                    ..parent
                },
            )?;
        }
    }
    Ok(())
}

const SECTIONS: &[&str] = &[
    "provider",
    "ui",
    "plugins",
    "keybindings",
    "loop",
    "agents",
    "acp",
    "mcp",
    "providers",
    "permissions",
    "shell",
    "tools",
    "trust",
    "host",
    "sessions",
    "models",
];

pub(super) fn setting(root: Root, path: &[Option<&str>], value: &DeValue<'_>) -> (Kind, Action) {
    let project = root == Root::Project;
    match path {
        [Some("ui"), Some("theme" | "theme_dark" | "theme_light")]
            if value.as_str().is_some_and(|s| !name_component(s)) =>
        {
            return (Kind::Setting, Action::ReviewThemePath);
        }
        [Some("plugins"), Some("capabilities"), Some(_), None] if value.is_str() => {
            return (Kind::Grant, Action::RetireGrant);
        }
        [Some("plugins"), Some("capabilities" | "config")] if value.is_table() => {
            return (Kind::Setting, Action::Preserve);
        }
        [Some("plugins"), Some("capabilities"), Some(_)] if value.is_array() => {
            return (Kind::Setting, Action::Preserve);
        }
        [Some("plugins"), Some("dir"), ..] => {
            return (
                Kind::CustomPath,
                if project {
                    Action::UserOnly
                } else {
                    Action::SelectRoot
                },
            );
        }
        [Some("plugins"), Some("config"), ..] => return (Kind::PluginData, Action::Preserve),
        [Some("keybindings"), Some("bindings"), Some(_)] if value.is_str() => {
            return (Kind::Setting, Action::Rebind);
        }
        [Some("keybindings"), Some("bindings")] if value.is_table() => {
            return (Kind::Setting, Action::Validate);
        }
        [Some("plugins"), Some("capabilities"), ..]
        | [Some("keybindings"), Some("bindings"), ..] => return (Kind::Unknown, Action::Repair),
        _ => {}
    }
    if matches!(path, [Some("trust"), Some("parts"), ..]) && value.as_str() == Some("plugins") {
        return (
            Kind::Setting,
            if project {
                Action::UserOnly
            } else {
                Action::ReviewPolicy
            },
        );
    }
    if !supported(path, value) {
        return (Kind::Unknown, Action::Preserve);
    }
    let media = |name: &str| {
        matches!(
            name,
            "generate_image" | "generate_music" | "generate_speech" | "edit_image"
        )
    };
    if project
        && match path {
            [Some("permissions"), Some("extra_dirs"), None] => true,
            [Some("tools"), Some("rename"), Some(from)] => {
                media(from) || value.as_str().is_some_and(media)
            }
            [Some("tools"), Some(tool), ..] => media(tool),
            _ => false,
        }
    {
        return (Kind::Setting, Action::UserOnly);
    }
    let action = match path {
        [Some("plugins"), Some("enabled"), None] if !project => Action::KeepAllowlist,
        [Some("plugins"), Some("disabled"), ..] => Action::Validate,
        [Some("plugins"), Some("enabled")] if !project => return (Kind::Setting, Action::Validate),
        [
            Some(
                "plugins" | "sessions" | "models" | "trust" | "providers" | "acp" | "host"
                | "keybindings",
            ),
            ..,
        ] if project => Action::UserOnly,
        [
            Some(
                "permissions" | "trust" | "plugins" | "shell" | "tools" | "acp" | "mcp"
                | "providers" | "host",
            ),
            ..,
        ] => Action::ReviewPolicy,
        _ => Action::Validate,
    };
    (Kind::Setting, action)
}

fn supported(path: &[Option<&str>], value: &DeValue<'_>) -> bool {
    let mut v = match value {
        DeValue::String(s) => Value::from(s.as_ref()),
        DeValue::Boolean(b) => Value::from(*b),
        DeValue::Integer(n) => match i64::from_str_radix(n.as_str(), n.radix()) {
            Ok(i) => Value::from(i),
            Err(_) => return false,
        },
        DeValue::Float(n) => match n.as_str().parse::<f64>() {
            Ok(f) if f.is_finite() => Value::from(f),
            _ => return false,
        },
        DeValue::Array(_) => Value::Array(Vec::new()),
        DeValue::Table(_) => Value::Object(Fields::new()),
        DeValue::Datetime(_) => return false,
    };
    for part in path.iter().rev() {
        v = match part {
            Some(key) => Value::Object(Fields::from_iter([((*key).to_owned(), v)])),
            None => Value::Array(vec![v]),
        };
    }
    v.as_object()
        .is_some_and(|fields| check_managed_shape(fields).is_ok())
}
