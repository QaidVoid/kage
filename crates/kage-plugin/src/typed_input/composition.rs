//! Capture composition documents without activating anything: the
//! decoded layers and the source locations of every entry, ready for
//! the semantic check the host runs against its component catalog.
//! Nothing here changes the live loader or enables a component.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use stav::Value;

use super::{CommandIds, Input, InputError, Role, check_inputs_in_project};

/// The composition schema every layer shares: the component, preset,
/// mode and package sections' types.
/// The authored user layer schema, which may bind modes to presets.
pub(crate) const USER: &str = concat!(
    include_str!("composition/shared.stav"),
    include_str!("composition/user.stav")
);
/// The restricted project layer schema, which carries no mode
/// bindings: switching the active mode is the host's authority.
pub(crate) const PROJECT: &str = concat!(
    include_str!("composition/shared.stav"),
    include_str!("composition/project.stav")
);

/// The file name of a composition document under its layer's root.
pub const FILE_NAME: &str = "kage.composition.stav";

/// The entry path of a composition document, relative to its root.
#[must_use]
pub fn entry(project: bool) -> PathBuf {
    if project {
        Path::new(".kage").join(FILE_NAME)
    } else {
        PathBuf::from(FILE_NAME)
    }
}

/// The composition roots that exist. A missing root requires no
/// substitute; a selected but broken file fails.
#[derive(Default)]
pub struct Roots<'a> {
    /// User configuration directory, if it has a composition document.
    pub user: Option<&'a Path>,
    /// Selected workdir, if it has a project composition document.
    pub project: Option<&'a Path>,
}

/// One component instruction.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ComponentRule {
    /// Whether the component is enabled.
    pub enable: bool,
    /// The id of the component this one must follow in registration
    /// order, or empty.
    pub after: String,
    /// Settings values for the component, keyed by its settings field.
    pub settings: serde_json::Value,
}

/// A named sub-composition.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Preset {
    /// The preset this one builds on, or empty.
    pub base: String,
    /// The components this preset names, by id.
    pub components: BTreeMap<String, ComponentRule>,
}

/// A session mode bound to a preset.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ModeBinding {
    /// The preset the mode activates.
    pub preset: String,
}

/// One decoded composition document.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Composition {
    /// Component instructions, keyed by category-qualified id.
    pub components: BTreeMap<String, ComponentRule>,
    /// Named sub-compositions, keyed by preset name.
    pub presets: BTreeMap<String, Preset>,
    /// Session modes bound to presets, keyed by mode id.
    pub modes: BTreeMap<String, ModeBinding>,
    /// Typed package settings values, keyed by package name and field.
    pub packages: BTreeMap<String, serde_json::Value>,
}

/// One checked layer: the decoded document, the revision of its exact
/// bytes, and the byte offset of every named entry in its source.
#[derive(Clone, Debug)]
pub struct Doc {
    /// The decoded document.
    pub composition: Composition,
    /// Snapshot identity of the contributing source.
    pub revision: [u8; 32],
    /// Byte offset by entry path, such as `component:tool:grep` or
    /// `preset:reader/base`. The layer's role identifies the file.
    pub locations: BTreeMap<String, usize>,
}

/// The checked composition layers that exist.
#[derive(Clone, Debug, Default)]
pub struct Documents {
    /// The authored user layer.
    pub user: Option<Doc>,
    /// The restricted project layer.
    pub project: Option<Doc>,
}

impl Documents {
    /// The layer of `origin`, which is never [`Origin::Default`],
    /// [`Origin::Managed`] or [`Origin::Environment`].
    #[must_use]
    pub fn layer(&self, origin: kage_core::config::composition::Origin) -> Option<&Doc> {
        use kage_core::config::composition::Origin;
        match origin {
            Origin::User => self.user.as_ref(),
            Origin::Project => self.project.as_ref(),
            _ => None,
        }
    }
}

/// Capture and check the selected composition documents, in input
/// order. The documents are data-only: no imports are followed, no
/// functions are admitted and nothing is activated. Source revisions
/// are rechecked after evaluation.
///
/// # Errors
///
/// Returns the bounded failure of the capture, the schema check or the
/// conversion, with locations when the compiler reported one.
pub fn resolve(roots: &Roots<'_>) -> Result<Documents, InputError> {
    let mut selected: Vec<(&Path, bool)> = Vec::new();
    if let Some(root) = roots.user {
        selected.push((root, false));
    }
    if let Some(root) = roots.project {
        selected.push((root, true));
    }
    selected.retain(|(root, project)| root.join(entry(*project)).is_file());
    if selected.is_empty() {
        return Ok(Documents::default());
    }
    let batch: Vec<Input<'_>> = selected
        .iter()
        .map(|(root, project)| Input {
            root,
            role: Role::composition(*project),
            schema: if *project { PROJECT } else { USER },
        })
        .collect();
    let checked = check_inputs_in_project(&batch, CommandIds::default(), None)?;
    let mut documents = Documents::default();
    for ((root, project), (number, document)) in
        selected.iter().zip(checked.into_iter().enumerate())
    {
        let text = fs::read_to_string(root.join(entry(*project)))
            .map_err(|_| InputError::unlocated("source-read", number))?;
        let doc = Doc {
            locations: locations(&text),
            composition: convert(document.value, number)?,
            revision: document.revision,
        };
        if *project {
            documents.project = Some(doc);
        } else {
            documents.user = Some(doc);
        }
    }
    Ok(documents)
}

/// The byte offset of every named entry of one composition source.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn locations(text: &str) -> BTreeMap<String, usize> {
    use stav::ast::{Expr, Item, Key, Stmt};

    fn key_text(key: Option<Key<'_>>) -> Option<String> {
        match key? {
            Key::Name(token) => Some(token.text().to_owned()),
            Key::Str(string) => string.value(),
        }
    }

    fn expr_span(expr: Option<stav::ast::Expr<'_>>) -> Option<usize> {
        Some(expr?.syntax().span().start)
    }

    fn map_entries(
        expr: Option<Expr<'_>>,
        prefix: &str,
        out: &mut BTreeMap<String, usize>,
    ) -> Option<()> {
        let Expr::Map(map) = expr? else {
            return None;
        };
        for entry in map.entries() {
            let name = key_text(entry.key())?;
            out.insert(format!("{prefix}/{name}"), entry.key()?.span().start);
        }
        Some(())
    }

    fn package_entries(expr: Option<Expr<'_>>, out: &mut BTreeMap<String, usize>) -> Option<()> {
        let Expr::Map(map) = expr? else {
            return None;
        };
        for entry in map.entries() {
            let name = key_text(entry.key())?;
            let head = format!("package:{name}");
            out.insert(head.clone(), entry.key()?.span().start);
            if let Some(Expr::Map(fields)) = entry.value() {
                for inner in fields.entries() {
                    let field = key_text(inner.key())?;
                    out.insert(format!("{head}/{field}"), inner.key()?.span().start);
                }
            }
        }
        Some(())
    }

    fn rule_fields(block: &stav::ast::Block<'_>, prefix: &str, out: &mut BTreeMap<String, usize>) {
        let Some(body) = block.body() else {
            return;
        };
        for statement in body.statements() {
            let Stmt::Attr(attr) = statement else {
                continue;
            };
            let Some(path) = attr.path() else {
                continue;
            };
            let field = path.syntax().text();
            let value = attr.value();
            let span = expr_span(value).unwrap_or_else(|| attr.syntax().span().start);
            match field {
                "enable" | "base" | "after" | "preset" => {
                    out.insert(format!("{prefix}/{field}"), span);
                }
                "settings" => {
                    map_entries(value, &format!("{prefix}/settings"), out);
                }
                _ => {}
            }
        }
    }

    fn component_block(
        block: &stav::ast::Block<'_>,
        prefix: &str,
        out: &mut BTreeMap<String, usize>,
    ) {
        let Some(label) = key_text(block.label()) else {
            return;
        };
        let head = format!("{prefix}{label}");
        if let Some(span) = block.label().map(Key::span) {
            out.insert(head.clone(), span.start);
        }
        rule_fields(block, &head, out);
    }

    let mut out = BTreeMap::new();
    for item in stav::parse(text).file().items() {
        let Item::Stmt(Stmt::Block(block)) = item else {
            if let Item::Stmt(Stmt::Attr(attr)) = item
                && attr
                    .path()
                    .is_some_and(|path| path.syntax().text() == "packages")
            {
                package_entries(attr.value(), &mut out);
            }
            continue;
        };
        match block.kind().map(|token| token.text().to_owned()).as_deref() {
            Some("component") => component_block(&block, "component:", &mut out),
            Some("mode") => component_block(&block, "mode:", &mut out),
            Some("preset") => {
                let Some(label) = key_text(block.label()) else {
                    continue;
                };
                let head = format!("preset:{label}");
                if let Some(span) = block.label().map(Key::span) {
                    out.insert(head.clone(), span.start);
                }
                rule_fields(&block, &head, &mut out);
                let Some(body) = block.body() else {
                    continue;
                };
                for statement in body.statements() {
                    if let Stmt::Block(nested) = statement {
                        component_block(&nested, &format!("{head}/component:"), &mut out);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Convert one evaluated document into its typed form. The schema
/// guarantees the shapes, so a mismatch is a bounded internal refusal,
/// never a silent loss.
fn convert(value: Value, number: usize) -> Result<Composition, InputError> {
    let invalid = || InputError::unlocated("composition-shape", number);
    let Value::Struct { fields, .. } = value else {
        return Err(invalid());
    };
    let field = |name: &str| {
        fields
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .ok_or_else(invalid)
    };
    Ok(Composition {
        components: rules(field("components")?, invalid)?,
        presets: presets(field("presets")?, invalid)?,
        // The project schema carries no mode bindings: switching the
        // active mode is the host's authority.
        modes: match field("modes") {
            Ok(value) => modes(value, invalid)?,
            Err(_) => BTreeMap::new(),
        },
        packages: packages(field("packages")?, invalid)?,
    })
}

fn rules(
    value: Value,
    invalid: impl Fn() -> InputError + Copy,
) -> Result<BTreeMap<String, ComponentRule>, InputError> {
    let Value::Map(entries) = value else {
        return Err(invalid());
    };
    entries
        .into_iter()
        .map(|(id, rule)| {
            let Value::Struct { fields, .. } = rule else {
                return Err(invalid());
            };
            let field = |name: &str| {
                fields
                    .iter()
                    .find(|(key, _)| key == name)
                    .map(|(_, value)| value.clone())
                    .ok_or_else(invalid)
            };
            let Value::Bool(enable) = field("enable")? else {
                return Err(invalid());
            };
            let Value::Str(after) = field("after")? else {
                return Err(invalid());
            };
            let settings = data(&field("settings")?).ok_or_else(invalid)?;
            Ok((
                id,
                ComponentRule {
                    enable,
                    after,
                    settings,
                },
            ))
        })
        .collect()
}

fn presets(
    value: Value,
    invalid: impl Fn() -> InputError + Copy,
) -> Result<BTreeMap<String, Preset>, InputError> {
    let Value::Map(entries) = value else {
        return Err(invalid());
    };
    entries
        .into_iter()
        .map(|(name, preset)| {
            let Value::Struct { fields, .. } = preset else {
                return Err(invalid());
            };
            let field = |name: &str| {
                fields
                    .iter()
                    .find(|(key, _)| key == name)
                    .map(|(_, value)| value.clone())
                    .ok_or_else(invalid)
            };
            let Value::Str(base) = field("base")? else {
                return Err(invalid());
            };
            Ok((
                name,
                Preset {
                    base,
                    components: rules(field("components")?, invalid)?,
                },
            ))
        })
        .collect()
}

fn modes(
    value: Value,
    invalid: impl Fn() -> InputError + Copy,
) -> Result<BTreeMap<String, ModeBinding>, InputError> {
    let Value::Map(entries) = value else {
        return Err(invalid());
    };
    entries
        .into_iter()
        .map(|(name, binding)| {
            let Value::Struct { fields, .. } = binding else {
                return Err(invalid());
            };
            let Some((_, Value::Str(preset))) = fields.iter().find(|(key, _)| key == "preset")
            else {
                return Err(invalid());
            };
            Ok((
                name,
                ModeBinding {
                    preset: preset.clone(),
                },
            ))
        })
        .collect()
}

fn packages(
    value: Value,
    invalid: impl Fn() -> InputError + Copy,
) -> Result<BTreeMap<String, serde_json::Value>, InputError> {
    let Value::Map(entries) = value else {
        return Err(invalid());
    };
    entries
        .into_iter()
        .map(|(name, slice)| {
            let fields = data(&slice).ok_or_else(invalid)?;
            Ok((name, fields))
        })
        .collect()
}

/// One `Data` value as JSON. Struct fields that nothing set drop out,
/// like the sparse settings documents; values with no JSON form are
/// refused instead of silently changed.
#[must_use]
pub fn data(value: &Value) -> Option<serde_json::Value> {
    match value {
        Value::None => Some(serde_json::Value::Null),
        Value::Bool(value) => Some((*value).into()),
        Value::Int(value) => Some((*value).into()),
        Value::Float(value) if value.is_finite() => Some((*value).into()),
        Value::Str(value) => Some(value.as_str().into()),
        Value::List(items) => items
            .iter()
            .map(data)
            .collect::<Option<Vec<_>>>()
            .map(serde_json::Value::Array),
        Value::Map(entries) => entries
            .iter()
            .map(|(key, item)| data(item).map(|item| (key.clone(), item)))
            .collect::<Option<serde_json::Map<String, serde_json::Value>>>()
            .map(serde_json::Value::Object),
        Value::Struct { fields, .. } => fields
            .iter()
            .filter(|(_, item)| item != &Value::None)
            .map(|(key, item)| data(item).map(|item| (key.clone(), item)))
            .collect::<Option<serde_json::Map<String, serde_json::Value>>>()
            .map(serde_json::Value::Object),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
