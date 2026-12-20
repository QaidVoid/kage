//! Capture and resolve settings without registering handlers, granting
//! authority or changing the active configuration loader. Only the explicit
//! managed writer publishes settings.

#[cfg(target_os = "linux")]
pub mod managed;
pub mod preflight;

use std::collections::BTreeMap;
use std::path::Path;

use kage_core::config::composition::{self, Environment, Fields, Layers, Origin, Resolved};
use kage_core::keymap::{Key, KeyCode, Mods, parse_keys};
use serde_json::Value as Data;
use stav::Value;

use super::{CommandIds, Input, InputError, Role, check_inputs_in_project};

mod project_source;

pub use project_source::ProjectSourceSelection;

#[cfg(target_os = "linux")]
pub(super) mod session_group;

macro_rules! user_schema {
    ($keys:literal, $plugins:literal, $metadata:literal) => {
        concat!(
            include_str!("settings/shared.stav"),
            $keys,
            include_str!("settings/user.stav"),
            "struct Root {
    provider: Option<Provider>
    ui: Option<Ui>
",
            $plugins,
            "    keybindings: Option<Keys>
    loop: Option<Loop>
    agents: Option<Agents>
    acp: Option<Acp>
    mcp: Option<Mcp>
    providers: Option<Providers>
    permissions: Option<Permissions>
    shell: Option<Shell>
    tools: Option<Tools>
    trust: Option<Trust>
    host: Option<Host>
    sessions: Option<Sessions>
    models: Option<Models>
",
            $metadata,
            "}\n",
        )
    };
}

pub(super) const USER: &str = user_schema!(
    "struct Keys { leader: Option<Str>, timeoutlen: Option<Int>, bindings: Option<Map<Str, CommandId>> }\n",
    "    plugins: Option<Plugins>\n",
    ""
);
pub(super) const MANAGED: &str = user_schema!(
    "struct Keys { leader: Option<Str>, timeoutlen: Option<Int> }\n",
    "",
    "    schema: Int\n    masked: Option<List<List<Str>>>\n"
);
macro_rules! project_schema {
    ($metadata:literal) => {
        concat!(
            include_str!("settings/shared.stav"),
            include_str!("settings/project.stav"),
            "struct Root {
    provider: Option<Provider>
    ui: Option<Ui>
    plugins: Option<Plugins>
    keybindings: Option<Keys>
    loop: Option<Loop>
    agents: Option<Agents>
",
            $metadata,
            "}\n",
        )
    };
}

pub(super) const PROJECT: &str = project_schema!("");
const REPORTING_PROJECT: &str = project_schema!("    sessions: UserSessionGrouping\n");

/// Host-selected roots for the settings documents that exist. A missing
/// user directory requires no substitute. A selected but broken file fails.
#[derive(Default)]
pub struct Roots<'a> {
    /// User configuration directory, if it has authored settings.
    pub user: Option<&'a Path>,
    /// User configuration directory, if it has managed settings.
    pub managed: Option<&'a Path>,
    /// Selected workdir. Ordinary resolution accepts only the safe subset.
    pub project: Option<&'a Path>,
}

/// Resolved settings and inert binding descriptors. A command ID is not
/// authorization to execute a command, even if allowed when checking.
pub struct Settings {
    /// The validated settings. No command lines are installed.
    pub resolved: Resolved,
    /// Role-separated candidate bindings. No cross-role winner is selected.
    pub bindings: BindingCandidates,
    /// Identity of each contributing document, not a grant.
    pub revisions: BTreeMap<Origin, [u8; 32]>,
}

/// Inert checked bindings. An omitted map is None; an explicit empty map
/// remains present. Project candidates never override the authored map here.
#[derive(Default)]
pub struct BindingCandidates {
    /// Authored user bindings by parsed key sequence.
    pub user: Option<BTreeMap<Vec<Key>, Binding>>,
    /// Checked project bindings, still pending host admission.
    pub project: Option<BTreeMap<Vec<Key>, Binding>>,
}

/// One checked binding. Lookup and authorization are still required at use.
pub struct Binding {
    /// The originating settings role.
    pub origin: Origin,
    /// A symbolic ID, never a command line.
    pub command: String,
}

/// A source-safe failure. Raw inputs and validator errors can name secrets.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The source failed bounded capture or checking.
    #[error(
        "{0}. Correct the marked settings using the schema for this role. Keep keymap policy in user settings and use only approved command IDs. Migrate extension grants and package settings separately."
    )]
    Input(#[from] InputError),
    /// The managed document requires a newer schema or edition.
    #[error("The managed settings require a newer reader.")]
    Newer,
    /// The existing managed document cannot be safely edited.
    #[error("The stored managed settings are invalid.")]
    Invalid(InputError),
    /// Data outside the supported sparse representation.
    #[error(
        "Check the settings schema. Keep built-in tool settings separate from other tools and custom providers separate from overrides."
    )]
    Shape,
    /// A conflicting operation or a patch outside the generated format.
    #[error(
        "Use typed, nonoverlapping managed edits. Check the generated file and refresh the user settings before editing."
    )]
    Managed,
    /// A managed edit no longer refers to the captured user documents.
    #[error("User settings changed. Refresh them and review the edit again.")]
    Stale,
    /// An ambiguous or unsupported binding.
    #[error("Use unique key sequences bound to approved command IDs, not raw commands.")]
    Binding,
    /// A project candidate tries to claim a built-in recovery or editor chord.
    #[error(
        "Project bindings cannot start with Ctrl+Q, Ctrl+C or Ctrl+G. Choose a different key sequence."
    )]
    ReservedBinding,
    /// Project discovery or the inventory of project files was incomplete.
    #[error(
        "Cannot verify the complete project. Check the directory, instructions, agents, skills and their limits, then retry."
    )]
    Inventory,
    /// The effective native configuration was rejected.
    #[error(transparent)]
    Composition(#[from] composition::Error),
}

impl Roots<'_> {
    /// Check one immutable batch with role-specific sparse schemas. Environment
    /// overrides are applied only after all selected documents succeed.
    /// The batch budget includes omitted field names before sparse conversion.
    /// Do not split documents into separate checks to evade the aggregate limit.
    ///
    /// # Errors
    ///
    /// Returns a source-safe error on capture, checking, conversion or
    /// validation failure. No partial results or fallback defaults are used.
    pub fn resolve(
        &self,
        environment: &Environment,
        commands: CommandIds<'_>,
        builtin: &[&str],
        overridable: &[&str],
    ) -> Result<Settings, Error> {
        self.resolve_batch(environment, commands, builtin, overridable, None)
    }

    /// Resolve as in [`Self::resolve`], but return a fixed explanation
    /// instead of rejecting a single literal project `sessions.group`.
    /// Only user settings and environment overrides select session storage.
    ///
    /// # Errors
    ///
    /// Refuses malformed or repeated grouping, unsupported fields and any
    /// other failure of [`Self::resolve`]. No failed result is partially used.
    pub fn resolve_with_report(
        &self,
        environment: &Environment,
        commands: CommandIds<'_>,
        builtin: &[&str],
        overridable: &[&str],
    ) -> Result<(Settings, Option<&'static str>), Error> {
        let mut ignored = false;
        let settings = self.resolve_batch(
            environment,
            commands,
            builtin,
            overridable,
            Some(&mut ignored),
        )?;
        Ok((settings, ignored.then_some(
            "Ignored project sessions.group. Choose the session directory grouping in user settings.",
        )))
    }

    fn resolve_batch(
        &self,
        environment: &Environment,
        commands: CommandIds<'_>,
        builtin: &[&str],
        overridable: &[&str],
        project_report: Option<&mut bool>,
    ) -> Result<Settings, Error> {
        let project_schema = if project_report.is_some() {
            REPORTING_PROJECT
        } else {
            PROJECT
        };
        self.check(commands, project_schema, None, project_report)?
            .resolve(environment, builtin, overridable)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn converted_layers(
        &self,
        expected: &BTreeMap<Origin, [u8; 32]>,
    ) -> Result<Layers, Error> {
        let mut documents = self.check(CommandIds::default(), USER, None, None)?;
        if &documents.revisions != expected {
            return Err(Error::Inventory);
        }
        documents.layers.filtered_project = documents.project;
        Ok(documents.layers)
    }

    fn check(
        &self,
        commands: CommandIds<'_>,
        project_schema: &'static str,
        project_root: Option<(u64, u64)>,
        project_report: Option<&mut bool>,
    ) -> Result<Documents, Error> {
        self.capture(commands, project_schema, project_root, project_report)?
            .compose_ready()
    }

    fn capture(
        &self,
        commands: CommandIds<'_>,
        project_schema: &'static str,
        project_root: Option<(u64, u64)>,
        project_report: Option<&mut bool>,
    ) -> Result<Documents, Error> {
        self.capture_entry(commands, project_schema, project_root, project_report, None)
    }

    fn capture_entry(
        &self,
        commands: CommandIds<'_>,
        project_schema: &'static str,
        project_root: Option<(u64, u64)>,
        project_report: Option<&mut bool>,
        managed_entry: Option<&Path>,
    ) -> Result<Documents, Error> {
        #[cfg(not(target_os = "linux"))]
        let _ = managed_entry;
        let safe: Vec<_> = PROJECT_COMMANDS
            .iter()
            .copied()
            .filter(|id| commands.project.contains(id))
            .collect();
        let commands = CommandIds {
            user: commands.user,
            project: &safe,
        };
        let mut inputs = Vec::new();
        for (root, role, schema) in [
            (self.user, Role::User, USER),
            (self.managed, Role::Managed, MANAGED),
            (self.project, Role::Project, project_schema),
        ] {
            if let Some(root) = root {
                inputs.push(Input { root, role, schema });
            }
        }

        let mut layers = Layers::default();
        let mut project = Fields::new();
        let mut revisions = BTreeMap::new();
        let mut user_bindings = None;
        let mut project_bindings = None;
        let checked = match project_report {
            #[cfg(target_os = "linux")]
            Some(ignored) => super::snapshot::check_settings(&inputs, commands, ignored),
            #[cfg(target_os = "linux")]
            None if managed_entry.is_some() => super::snapshot::check_managed_candidate(
                &inputs,
                commands,
                managed_entry.ok_or(Error::Managed)?,
            ),
            _ => check_inputs_in_project(&inputs, commands, project_root),
        }
        .map_err(|error| {
            if error.code() == "newer-document" {
                Error::Newer
            } else if inputs
                .get(error.input)
                .is_some_and(|i| i.role == Role::Managed)
                && (!error.is_source_unavailable() || error.code() == "source-utf8")
            {
                Error::Invalid(error)
            } else {
                Error::Input(error)
            }
        })?;

        for (input, mut document) in inputs.iter().zip(checked) {
            let (origin, target) = match input.role {
                Role::User => {
                    user_bindings = take_bindings(&mut document.value, commands.user)?;
                    (Origin::User, &mut layers.user)
                }
                Role::Managed => (Origin::Managed, &mut layers.managed),
                Role::Project => {
                    project_bindings = take_bindings(&mut document.value, commands.project)?;
                    (Origin::Project, &mut project)
                }
                _ => return Err(Error::Shape),
            };
            revisions.insert(origin, document.revision);
            let Data::Object(mut fields) = sparse(document.value)? else {
                return Err(Error::Shape);
            };
            if origin == Origin::Managed {
                fields.remove("schema");
            }
            if origin == Origin::Project
                && fields
                    .get("keybindings")
                    .and_then(Data::as_object)
                    .is_some_and(Fields::is_empty)
            {
                fields.remove("keybindings");
            }
            *target = fields;
        }
        Ok(Documents {
            layers,
            project,
            user_bindings,
            project_bindings,
            revisions,
        })
    }
}

/// Navigation only. A host catalog establishes availability, not safety.
/// Reserve this ID for the native scroll action, never command-line lookup.
/// No command namespace, alias or extension is trusted by prefix.
const PROJECT_COMMANDS: &[&str] = &["native.scroll"];

struct Documents {
    layers: Layers,
    project: Fields,
    user_bindings: Option<RawBindings>,
    project_bindings: Option<RawBindings>,
    revisions: BTreeMap<Origin, [u8; 32]>,
}

impl Documents {
    fn compose_ready(mut self) -> Result<Self, Error> {
        #[cfg(target_os = "linux")]
        managed::apply(&mut self.layers)?;
        native_fields(&mut self.layers.user)?;
        native_fields(&mut self.layers.managed)?;
        native_fields(&mut self.project)?;
        Ok(self)
    }

    fn resolve(
        mut self,
        environment: &Environment,
        builtin: &[&str],
        overridable: &[&str],
    ) -> Result<Settings, Error> {
        self.layers.filtered_project = std::mem::take(&mut self.project);
        let resolved = self.layers.resolve(environment, builtin, overridable)?;
        self.finish(resolved)
    }

    fn bindings(&self, leader: &str) -> Result<BindingCandidates, Error> {
        Ok(BindingCandidates {
            user: self
                .user_bindings
                .as_deref()
                .map(|entries| normalize(entries, leader, Origin::User))
                .transpose()?,
            project: self
                .project_bindings
                .as_deref()
                .map(|entries| normalize(entries, leader, Origin::Project))
                .transpose()?,
        })
    }

    fn finish(self, resolved: Resolved) -> Result<Settings, Error> {
        Ok(Settings {
            bindings: self.bindings(&resolved.config.keybindings.leader)?,
            resolved,
            revisions: self.revisions,
        })
    }
}

fn native_fields(fields: &mut Fields) -> Result<(), Error> {
    flatten(fields, "providers", "overrides", &["custom"])?;
    flatten(
        fields,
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
    )?;
    Ok(())
}

fn flatten(fields: &mut Fields, section: &str, map: &str, reserved: &[&str]) -> Result<(), Error> {
    if let Some(Data::Object(table)) = fields.get_mut(section)
        && let Some(Data::Object(entries)) = table.remove(map)
    {
        for (key, value) in entries {
            if reserved.contains(&key.as_str()) || table.insert(key, value).is_some() {
                return Err(Error::Shape);
            }
        }
    }
    Ok(())
}

type RawBindings = Vec<(String, String)>;

fn take_bindings(value: &mut Value, allowed: &[&str]) -> Result<Option<RawBindings>, Error> {
    let Value::Struct { fields, .. } = value else {
        return Err(Error::Shape);
    };
    let Some((_, Value::Struct { fields, .. })) =
        fields.iter_mut().find(|(key, _)| key == "keybindings")
    else {
        return Ok(None);
    };
    let Some(index) = fields.iter().position(|(key, _)| key == "bindings") else {
        return Ok(None);
    };
    match fields.swap_remove(index).1 {
        Value::None => Ok(None),
        Value::Map(entries) => entries
            .into_iter()
            .map(|(key, command)| match command {
                Value::Symbol { ty, text }
                    if ty == "CommandId" && allowed.contains(&text.as_str()) =>
                {
                    Ok((key, text))
                }
                _ => Err(Error::Binding),
            })
            .collect::<Result<_, _>>()
            .map(Some),
        _ => Err(Error::Binding),
    }
}

fn normalize(
    entries: &[(String, String)],
    leader: &str,
    origin: Origin,
) -> Result<BTreeMap<Vec<Key>, Binding>, Error> {
    let mut map = BTreeMap::new();
    for (notation, command) in entries {
        let sequence = parse_keys(notation, leader).map_err(|_| Error::Binding)?;
        if origin == Origin::Project
            && sequence.first().is_some_and(|key| {
                key.mods().contains(Mods::CTRL)
                    && matches!(key.code(), KeyCode::Char('q' | 'c' | 'g'))
            })
        {
            return Err(Error::ReservedBinding);
        }
        if map
            .insert(
                sequence,
                Binding {
                    origin,
                    command: command.clone(),
                },
            )
            .is_some()
        {
            return Err(Error::Binding);
        }
    }
    Ok(map)
}

/// Only struct fields use Option to represent omission. An empty collection
/// remains present. Symbols must be taken from their typed field first.
fn sparse(value: Value) -> Result<Data, Error> {
    Ok(match value {
        Value::Bool(v) => v.into(),
        Value::Str(v) => v.into(),
        Value::Int(v) => v.into(),
        Value::Float(v) if v.is_finite() => v.into(),
        Value::List(items) => Data::Array(items.into_iter().map(sparse).collect::<Result<_, _>>()?),
        Value::Map(fields) => Data::Object(
            fields
                .into_iter()
                .map(|(key, item)| Ok((key, sparse(item)?)))
                .collect::<Result<_, Error>>()?,
        ),
        Value::Struct { fields, .. } => Data::Object(
            fields
                .into_iter()
                .filter(|(_, item)| item != &Value::None)
                .map(|(key, item)| Ok((key, sparse(item)?)))
                .collect::<Result<_, Error>>()?,
        ),
        _ => return Err(Error::Shape),
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
