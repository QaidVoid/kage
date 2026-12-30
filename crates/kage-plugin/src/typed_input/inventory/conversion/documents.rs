//! Only known settings enter the candidate. A dropped leaf cannot
//! synthesize a table or an empty list in its place.

use kage_core::config::composition::Fields;
use serde_json::Value;
use toml::de::{DeTable, DeValue};

use super::{Action, Error, Kind, capture::Snapshot, classify};
use crate::typed_input::inventory::Root;
use crate::typed_input::{Role, THEME_SCHEMA, render, settings as schemas};

#[derive(Default)]
pub(super) struct Documents<'a> {
    pub user: Option<(&'a str, String)>,
    pub project: Option<(&'a str, String)>,
    pub themes: Vec<(&'a str, &'a str, String)>,
}

pub(super) fn prepare(snapshot: &Snapshot) -> Result<Documents<'_>, Error> {
    let mut docs = Documents::default();
    for ((role, path), entry) in &snapshot.entries {
        let Some(text) = entry.text.as_deref() else {
            continue;
        };
        match (role, entry.kind) {
            (Root::User, Kind::Config) => docs.user = Some((text, settings(*role, text)?)),
            (Root::Project, Kind::Config) => docs.project = Some((text, settings(*role, text)?)),
            (Root::User, Kind::Theme) => {
                let name = path
                    .file_stem()
                    .and_then(|n| n.to_str())
                    .ok_or(Error::Unsupported)?;
                let fields = table(None, text)?;
                if fields
                    .get("gui")
                    .and_then(Value::as_object)
                    .is_some_and(|gui| gui.values().any(|v| !v.is_string()))
                {
                    return Err(Error::Palette);
                }
                docs.themes.push((
                    name,
                    text,
                    render::source(Role::Theme(name), THEME_SCHEMA, &fields)
                        .ok_or(Error::Unsupported)?,
                ));
            }
            _ => {}
        }
    }
    if let Some((project, _)) = &docs.project {
        let parse = |text: &str| {
            kage_core::config::Config::parse_legacy(text).map_err(|_| Error::Unsupported)
        };
        let project = parse(project)?;
        let required = &project.plugins.enabled;
        let dirs = &project.permissions.extra_dirs;
        if !required.is_empty() || !dirs.is_empty() {
            let user = parse(docs.user.as_ref().map_or("", |(text, _)| text))?;
            let enabled = &user.plugins.enabled;
            if !required.is_empty()
                && (enabled.is_empty() || enabled.iter().any(|id| !required.contains(id)))
            {
                return Err(Error::Check);
            }
            if !dirs.is_empty()
                && user
                    .permissions
                    .extra_dirs
                    .iter()
                    .any(|path| !dirs.contains(path))
            {
                return Err(Error::Check);
            }
        }
    }
    Ok(docs)
}

fn settings(role: Root, text: &str) -> Result<String, Error> {
    let mut fields = table(Some(role), text)?;
    wrap(&mut fields, "providers", "overrides", &["custom"]);
    wrap(
        &mut fields,
        "tools",
        "other",
        &[
            "rename",
            "read",
            "edit",
            "grep",
            "find",
            "ls",
            "shell",
            "web_fetch",
            "web_search",
            "generate_image",
            "edit_image",
            "generate_music",
            "generate_speech",
        ],
    );
    let (role, schema) = match role {
        Root::User => (Role::User, schemas::USER),
        Root::Project => (Role::Project, schemas::USER),
        _ => return Err(Error::Unsupported),
    };
    render::source(role, schema, &fields).ok_or(Error::Unsupported)
}

fn wrap(fields: &mut Fields, section: &str, map: &str, reserved: &[&str]) {
    if let Some(Value::Object(table)) = fields.get_mut(section) {
        let mut entries = Fields::new();
        for (name, value) in std::mem::take(table) {
            if reserved.contains(&name.as_str()) {
                table.insert(name, value);
            } else {
                entries.insert(name, value);
            }
        }
        if !entries.is_empty() {
            table.insert(map.into(), Value::Object(entries));
        }
    }
}

fn table(role: Option<Root>, text: &str) -> Result<Fields, Error> {
    let parsed = DeTable::parse(text).map_err(|_| Error::Unsupported)?;
    let mut out = Fields::new();
    for (key, value) in parsed.get_ref() {
        let key = key.get_ref().as_ref();
        if let Some(data) = convert(role, &mut vec![Some(key)], value.get_ref())? {
            out.insert(key.to_owned(), data);
        }
    }
    Ok(out)
}

fn convert<'a>(
    role: Option<Root>,
    path: &mut Vec<Option<&'a str>>,
    value: &'a DeValue<'_>,
) -> Result<Option<Value>, Error> {
    if path.len() > 24 || path.last() == Some(&Some("$__toml_private_datetime")) {
        return Err(Error::Unsupported);
    }
    match value {
        DeValue::Table(entries) if !entries.is_empty() => {
            let mut fields = Fields::new();
            for (key, child) in entries {
                let key = key.get_ref().as_ref();
                path.push(Some(key));
                if let Some(data) = convert(role, path, child.get_ref())? {
                    fields.insert(key.to_owned(), data);
                }
                path.pop();
            }
            return Ok((!fields.is_empty()).then_some(Value::Object(fields)));
        }
        DeValue::Array(items) if !items.is_empty() => {
            let mut values = Vec::new();
            path.push(None);
            for child in items {
                if let Some(data) = convert(role, path, child.get_ref())? {
                    values.push(data);
                }
            }
            path.pop();
            if !values.is_empty() && values.len() != items.len() {
                return Err(Error::Unsupported);
            }
            return Ok((!values.is_empty()).then_some(Value::Array(values)));
        }
        _ => {}
    }
    if let Some(root) = role {
        let (kind, action) = classify::setting(root, path, value);
        match action {
            Action::Validate | Action::KeepAllowlist | Action::ReviewPolicy => {}
            Action::Preserve
                if kind == Kind::Unknown
                    && matches!(
                        path.first(),
                        Some(Some(
                            "trust"
                                | "permissions"
                                | "tools"
                                | "shell"
                                | "providers"
                                | "mcp"
                                | "acp"
                        ))
                    ) =>
            {
                return Err(Error::Unsupported);
            }
            Action::UserOnly
            | Action::SelectRoot
            | Action::RetireGrant
            | Action::Rebind
            | Action::Preserve => return Ok(None),
            _ => return Err(Error::Unsupported),
        }
    }
    let data = match value {
        DeValue::String(s) => Value::from(s.as_ref()),
        DeValue::Boolean(b) => Value::from(*b),
        DeValue::Integer(n) => {
            Value::from(i64::from_str_radix(n.as_str(), n.radix()).map_err(|_| Error::Unsupported)?)
        }
        DeValue::Float(n) => Value::from(
            n.as_str()
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .ok_or(Error::Unsupported)?,
        ),
        DeValue::Array(_) => Value::Array(Vec::new()),
        DeValue::Table(_) => Value::Object(Fields::new()),
        DeValue::Datetime(_) => return Err(Error::Unsupported),
    };
    Ok(Some(data))
}

#[cfg(test)]
mod tests;
