//! Prepare sparse, canonical edits from the authored and generated user roots.
//! The writer rechecks all selected sources and effective policy before publishing.

#[cfg(target_os = "linux")]
pub mod writer;

use std::collections::BTreeSet;

use kage_core::config::composition::check_managed_shape;

use super::super::{snapshot, syntax};
use super::{
    CommandIds, Data, Documents, Error, Fields, Layers, Origin, Roots, USER, Value, native_fields,
    sparse,
};

/// Exact user and managed documents, including authored imports and absence.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Revision {
    user: Option<[u8; 32]>,
    managed: Option<[u8; 32]>,
}

/// A user-owned private field to leave in place. Not a copy of its value.
pub struct Reference {
    revision: Revision,
    path: Vec<String>,
}

/// One operation on the named user setting.
pub enum Change<'a> {
    /// Set a scalar or a complete list. Edit records by their named fields.
    Set(&'a Data),
    /// Hide a present authored setting or a named provider, server or agent.
    /// A generated-only entry is removed. This cannot mask policy sections.
    Mask,
    /// Remove generated changes at this path and inherit the authored value.
    Reset,
    /// Preserve the exact private field identified by a prior read.
    Keep(&'a Reference),
}

/// A field in the generated schema and the requested change.
pub struct Edit<'a> {
    /// Literal segments. A dot in a map key is never a path separator.
    pub path: &'a [&'a str],
    /// An operation on this path, not on its effective display value.
    pub change: Change<'a>,
}

/// A private snapshot from which to prepare a new managed document.
pub struct Patch {
    revision: Revision,
    user: Fields,
    edits: Overrides,
}

#[derive(Clone)]
struct Overrides {
    fields: Fields,
    masked: BTreeSet<Vec<String>>,
}

impl Roots<'_> {
    /// Capture only the two user-level inputs, never project or environment values.
    ///
    /// # Errors
    ///
    /// Refuses unreadable, noncanonical or unsupported documents.
    pub fn managed_patch(&self, commands: CommandIds<'_>) -> Result<Patch, Error> {
        let selected = Roots {
            project: None,
            ..*self
        };
        Patch::from_documents(selected.capture(commands, USER, None, None)?)
    }
}

impl Patch {
    fn from_documents(raw: Documents) -> Result<Self, Error> {
        let edits = Overrides::decode(raw.layers.managed)?;
        edits.validate(&raw.layers.user)?;
        Ok(Patch {
            revision: Revision {
                user: raw.revisions.get(&Origin::User).copied(),
                managed: raw.revisions.get(&Origin::Managed).copied(),
            },
            user: raw.layers.user,
            edits,
        })
    }

    /// Precondition for an edit against these exact inputs.
    #[must_use]
    pub fn revision(&self) -> Revision {
        self.revision
    }

    /// Identify a present user-owned header or environment string. Only an
    /// unchanged reference to the same field may accompany an edit.
    ///
    /// # Errors
    ///
    /// Refuses absent, masked and non-private fields.
    pub fn reference(&self, path: &[&str]) -> Result<Reference, Error> {
        if !matches!(
            path,
            ["mcp", "servers", _, "headers" | "env", _]
                | ["acp", "agents", _, "env", _]
                | ["providers", "custom" | "overrides", _, "headers", _]
                | ["tools", _, "headers", _]
        ) {
            return Err(Error::Managed);
        }
        let path = segments(path)?;
        if self.edits.masked.iter().any(|p| path.starts_with(p))
            || !get(&self.edits.fields, &path)
                .or_else(|| get(&self.user, &path))
                .is_some_and(Data::is_string)
        {
            return Err(Error::Managed);
        }
        Ok(Reference {
            revision: self.revision,
            path,
        })
    }

    /// Prepare canonical bytes for a freshly captured pair of user documents.
    /// The result may contain private values. No plugin edits are supported.
    /// Both the cumulative edit input and the rendered document must fit the file budget.
    /// The input charge bounds work before any edit applies: the bytes of every
    /// path segment and the compact JSON length of every set value. The rendered
    /// document is measured exactly afterwards.
    /// This checks the generated document, not full batch limits or effective
    /// policy. Capture again before encoding with an earlier revision.
    ///
    /// # Errors
    ///
    /// Rejects stale input, overlapping edits, invalid paths, invalid references
    /// and values that do not round-trip through the managed Stav checker.
    pub fn encode(&self, expected: Revision, edits: &[Edit<'_>]) -> Result<String, Error> {
        if expected != self.revision {
            return Err(Error::Stale);
        }
        if edits.len() > syntax::TOKENS {
            return Err(Error::Managed);
        }
        let mut buffer = vec![0; syntax::FILE_BYTES];
        let mut remaining = &mut buffer[..];
        for edit in edits {
            for segment in edit.path {
                remaining = remaining.get_mut(segment.len()..).ok_or(Error::Managed)?;
            }
            if let Change::Set(value) = edit.change {
                if value.is_object() || !valid_override(value, 0) {
                    return Err(Error::Managed);
                }
                serde_json::to_writer(&mut remaining, value).map_err(|_| Error::Managed)?;
            }
        }
        let mut ordered = Vec::with_capacity(edits.len());
        for edit in edits {
            let path = segments(edit.path)?;
            ordered.push((path, &edit.change));
        }
        ordered.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        if ordered
            .windows(2)
            .any(|pair| pair[1].0.starts_with(&pair[0].0))
        {
            return Err(Error::Managed);
        }
        let mut next = self.edits.clone();
        for (path, change) in ordered {
            next.edit(self, &path, change)?;
        }
        next.validate(&self.user)?;
        let mut fields = next.into_fields()?;
        fields.insert("schema".into(), Data::from(1));
        let text = document(&fields)?;
        let checked = snapshot::check_generated(&text)?;
        if sparse(checked)?.as_object() != Some(&fields) {
            return Err(Error::Managed);
        }
        native_shape(fields)?;
        Ok(text)
    }
}

fn segments(path: &[&str]) -> Result<Vec<String>, Error> {
    if path.len() < 2
        || path.len() > syntax::DEPTH
        || matches!(path[0], "schema" | "masked" | "plugins")
        || path
            .iter()
            .any(|s| s.is_empty() || s.len() > syntax::FILE_BYTES)
    {
        return Err(Error::Managed);
    }
    Ok(path.iter().map(|s| (*s).to_owned()).collect())
}

fn get<'a>(fields: &'a Fields, path: &[String]) -> Option<&'a Data> {
    let (key, rest) = path.split_first()?;
    rest.iter()
        .try_fold(fields.get(key)?, |v, k| v.as_object()?.get(k))
}

fn remove(fields: &mut Fields, path: &[String], prune: bool) -> bool {
    let Some((key, rest)) = path.split_first() else {
        return false;
    };
    if rest.is_empty() {
        return fields.remove(key).is_some();
    }
    let Some(children) = fields.get_mut(key).and_then(Data::as_object_mut) else {
        return false;
    };
    let found = remove(children, rest, prune);
    if found && prune && children.is_empty() {
        fields.remove(key);
    }
    found
}

impl Overrides {
    fn decode(mut fields: Fields) -> Result<Self, Error> {
        let mut masked = BTreeSet::new();
        if let Some(value) = fields.remove("masked") {
            let paths: Vec<Vec<String>> =
                serde_json::from_value(value).map_err(|_| Error::Managed)?;
            for path in paths {
                let parts: Vec<_> = path.iter().map(String::as_str).collect();
                segments(&parts)?;
                if get(&fields, &path).is_some()
                    || masked
                        .last()
                        .is_some_and(|p: &Vec<String>| p >= &path || path.starts_with(p))
                {
                    return Err(Error::Managed);
                }
                masked.insert(path);
            }
            if masked.is_empty() {
                return Err(Error::Managed);
            }
        }
        Ok(Self { fields, masked })
    }

    fn into_fields(mut self) -> Result<Fields, Error> {
        if !self.masked.is_empty() {
            let masks = serde_json::to_value(self.masked).map_err(|_| Error::Managed)?;
            self.fields.insert("masked".into(), masks);
        }
        Ok(self.fields)
    }

    fn validate(&self, user: &Fields) -> Result<(), Error> {
        if user.contains_key("providers") || user.contains_key("tools") {
            native_fields(&mut user.clone())?;
        }
        for path in &self.masked {
            let parts: Vec<_> = path.iter().map(String::as_str).collect();
            let value = get(user, path).ok_or(Error::Managed)?;
            let allowed = match parts.as_slice() {
                ["mcp", "servers", _]
                | ["acp", "agents", _]
                | ["providers", "custom" | "overrides", _] => true,
                ["trust" | "permissions" | "shell" | "tools", ..] => false,
                _ => !value.is_object(),
            };
            if !allowed {
                return Err(Error::Managed);
            }
        }
        Ok(())
    }

    fn edit(&mut self, base: &Patch, path: &[String], change: &Change<'_>) -> Result<(), Error> {
        if self
            .masked
            .iter()
            .any(|p| p.len() < path.len() && path.starts_with(p))
        {
            return Err(Error::Managed);
        }
        if let Change::Keep(reference) = change {
            if reference.revision != base.revision || reference.path != path {
                return Err(Error::Managed);
            }
            return Ok(());
        }

        let prior = self.masked.len();
        self.masked.retain(|p| !p.starts_with(path));
        let removed = remove(&mut self.fields, path, true) || self.masked.len() != prior;
        match change {
            Change::Set(value) => {
                let (last, parents) = path.split_last().ok_or(Error::Managed)?;
                let mut fields = &mut self.fields;
                for key in parents {
                    fields = fields
                        .entry(key.clone())
                        .or_insert_with(|| Data::Object(Fields::new()))
                        .as_object_mut()
                        .ok_or(Error::Managed)?;
                }
                fields.insert(last.clone(), (*value).clone());
            }
            Change::Mask if get(&base.user, path).is_some() => {
                self.masked.insert(path.to_vec());
            }
            Change::Mask | Change::Reset if removed => {}
            _ => return Err(Error::Managed),
        }
        Ok(())
    }
}

fn valid_override(value: &Data, depth: usize) -> bool {
    depth <= syntax::DEPTH
        && match value {
            Data::Null => false,
            Data::String(s) => s != "<redacted>",
            Data::Object(map) => {
                !map.is_empty()
                    && map
                        .iter()
                        .all(|(key, v)| !key.is_empty() && valid_override(v, depth + 1))
            }
            Data::Array(items) => items.iter().all(|v| valid_override(v, depth + 1)),
            _ => true,
        }
}

fn document(fields: &Fields) -> Result<String, Error> {
    if !fields.values().all(|v| valid_override(v, 0)) {
        return Err(Error::Managed);
    }
    let text =
        crate::typed_input::render::source(super::super::Role::Managed, super::MANAGED, fields)
            .ok_or(Error::Managed)?;
    if text.len() > syntax::FILE_BYTES {
        return Err(Error::Managed);
    }
    Ok(text)
}

pub(in crate::typed_input) fn canonical(text: &str, value: &Value) -> Result<(), Error> {
    let Data::Object(fields) = sparse(value.clone())? else {
        return Err(Error::Managed);
    };
    if text != document(&fields)? {
        return Err(Error::Managed);
    }
    native_shape(fields)
}

fn native_shape(mut fields: Fields) -> Result<(), Error> {
    fields.remove("schema");
    fields.remove("masked");
    native_fields(&mut fields)?;
    check_managed_shape(&fields)?;
    Ok(())
}

pub(super) fn apply(layers: &mut Layers) -> Result<(), Error> {
    let edits = Overrides::decode(std::mem::take(&mut layers.managed))?;
    if !edits.masked.is_empty() {
        edits.validate(&layers.user)?;
        for path in edits.masked {
            remove(&mut layers.user, &path, false);
        }
    }
    layers.managed = edits.fields;
    Ok(())
}

#[cfg(test)]
mod tests;
