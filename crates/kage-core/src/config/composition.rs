//! Resolve already checked settings as independent layers, without loading files.
//!
//! The host supplies sparse records, not serialized full configurations. Null,
//! grant tables, arbitrary extension data and legacy command strings have no
//! meaning in these records. Checking a file is not a trust decision.

use std::collections::BTreeMap;

use figment::Figment;
use figment::providers::{Env, Serialized};
use serde_json::{Map, Value};

use super::{Config, CustomProviderModel, ProvidersConfig};
use crate::options::OptionStore;

mod fields;
#[cfg(target_os = "linux")]
pub mod migration;

pub mod project;

#[cfg(test)]
mod tests;

/// A checked document's present fields, including explicit empty collections.
/// Keys are literal, not dot-separated paths. These values may contain secrets.
pub type Fields = Map<String, Value>;

/// File inputs in fixed precedence order. Missing roots contribute no fields.
#[derive(Default)]
pub struct Layers {
    /// The authored settings.
    pub user: Fields,
    /// The generated user-level overrides, after resolving any managed edits.
    pub managed: Fields,
    /// Only the project's safe data. No approvals are inferred here. Do not
    /// pass raw project settings or a trust flag in place of a filtered input.
    pub filtered_project: Fields,
}

/// The source of a setting, even when it explicitly selects the default.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub enum Origin {
    /// Not supplied by a layer.
    #[default]
    Default,
    /// The authored document.
    User,
    /// A user-level managed override.
    Managed,
    /// Filtered project data.
    Project,
    /// A process environment override.
    Environment,
}

/// A failure safe to display without quoting input keys or private values.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A document supplied an unsupported key or shape.
    #[error(
        "{0:?}: check the settings schema and remove unsupported keys. Use checked command IDs instead of legacy bindings. Migrate extension settings and grants separately."
    )]
    Unsupported(Origin),
    /// The project includes fields outside the safe subset.
    #[error(
        "Project: filter settings before composition. Keep keymap policy and extension control in user settings. Other protected sections need separate admission."
    )]
    Project,
    /// A native authority projection could not bind a supported route.
    #[error(
        "Project: this setting has no supported native authority. Move the affected policy to user or managed settings and review again."
    )]
    ProjectAuthority,
    /// A project alias crosses incompatible lookup routes.
    #[error(
        "Project: choose a rename that does not shadow a native tool or route through a media tool. Keep those mappings in user or managed settings."
    )]
    ProjectRename,
    /// The project requests out-of-workdir permission policy.
    #[error(
        "Project: move nonempty permissions.extra_dirs to user or managed settings. An explicit empty project list may only remove those entries."
    )]
    ProjectExtraDirs,
    /// A review was answered against different inputs.
    #[error("Project inputs or trust changed. Review the current request again.")]
    Stale,
    /// The host did not provide a complete, selected project snapshot.
    #[error("Check the project directory and recapture the complete project inputs.")]
    Incomplete,
    /// Replacing an allowlist would newly admit a plugin.
    #[error(
        "{0:?}: retain a nonempty subset of the earlier enabled list. An empty list would lift the restriction."
    )]
    Restriction(Origin),
    /// Policy errors cannot be hidden by a later layer.
    #[error("{0:?}: correct the permission, shell or trust policy before applying overrides.")]
    Policy(Origin),
    /// An input could not be interpreted as native settings.
    #[error("Check setting types, required fields and KAGE_ overrides.")]
    Invalid,
    /// The native semantic checks failed.
    #[error("Check limits, options and policy in the merged settings and KAGE_ overrides.")]
    Validation,
    /// An MCP server specified both transports or neither.
    #[error("In [mcp.servers], set exactly one of command (stdio) or url (HTTP) for each server.")]
    McpTransport,
    /// An ACP agent has no usable command.
    #[error("In [acp.agents], set a nonblank command for each agent.")]
    AcpCommand,
    /// The provider registry rejected the configuration.
    #[error("Check provider IDs, overrides, model sources and nonnegative model costs.")]
    Provider,
}

/// The validated effective settings and display metadata. Not a writable
/// document or an authorization to load any plugin.
pub struct Resolved {
    /// Native settings. Checked command IDs never enter the legacy bindings map.
    pub config: Config,
    /// Explicit user-level model after environment overrides, independent
    /// of a project's default. None means the user supplied no model.
    pub user_model: Option<String>,
    origins: Origins,
    /// Whether the environment changed or repaired effective settings,
    /// admitted project text, or the configured default used by the host.
    pub env_changes: bool,
}

impl Resolved {
    /// Source of a field. Use literal path segments, including dotted map
    /// keys and decimal list indices. Omitted fields report the default.
    #[must_use]
    pub fn origin(&self, path: &[&str]) -> Origin {
        path.iter()
            .try_fold(&self.origins, |node, key| node.children.get(*key))
            .map_or(Origin::Default, |node| node.source)
    }

    /// The session's explicit choice wins without modifying persisted intent.
    /// This is a candidate ID, not a provider or credential availability check.
    #[must_use]
    pub fn model(&self, explicit: Option<&str>) -> String {
        crate::canonical_model(explicit.unwrap_or(&self.config.provider.default_model))
    }
}

/// Whether a process must not assume a shared host has the same settings.
/// An error with or without overrides is conservative, including a repair.
#[must_use]
pub fn env_overrides_active(result: &Result<Resolved, Error>) -> bool {
    !matches!(result, Ok(resolved) if !resolved.env_changes)
}

#[derive(Default)]
struct Origins {
    source: Origin,
    children: BTreeMap<String, Self>,
}

impl Origins {
    fn record(&mut self, source: Origin, fields: &Fields) {
        for (name, value) in fields {
            self.children
                .entry(name.clone())
                .or_default()
                .update(source, value);
        }
    }

    fn realign_model_sets(&mut self, providers: &ProvidersConfig) {
        let Some(node) = self.children.get_mut("providers") else {
            return;
        };
        if let Some(custom) = node.children.get_mut("custom") {
            for (name, provider) in &providers.custom {
                if let Some(child) = custom.children.get_mut(name) {
                    child.realign_model_lists(&provider.models);
                }
            }
        }
        for (name, provider) in &providers.overrides {
            if let Some(child) = node.children.get_mut(name) {
                child.realign_model_lists(&provider.models);
            }
        }
    }

    /// Native model sets reorder and deduplicate their inputs. The full
    /// list comes from one layer, so only its effective indices have origins.
    fn realign_model_lists(&mut self, models: &[CustomProviderModel]) {
        let Some(list) = self.children.get_mut("models") else {
            return;
        };
        for (index, model) in models.iter().enumerate() {
            let Some(children) = list.children.get_mut(&index.to_string()) else {
                continue;
            };
            for (field, len) in [
                ("input", model.input.iter().count()),
                ("produces", model.produces.iter().count()),
                ("efforts", model.efforts.iter().count()),
            ] {
                if let Some(set) = children.children.get_mut(field) {
                    set.children
                        .retain(|index, _| index.parse::<usize>().is_ok_and(|i| i < len));
                }
            }
        }
    }

    fn update(&mut self, source: Origin, value: &Value) {
        self.source = source;
        if let Value::Object(fields) = value {
            self.record(source, fields);
        } else {
            self.children.clear();
            if let Value::Array(items) = value {
                for (index, item) in items.iter().enumerate() {
                    self.children
                        .entry(index.to_string())
                        .or_default()
                        .update(source, item);
                }
            }
        }
    }
}

/// Process overrides captured once, independently of home or a project.
/// A default snapshot contains no environment settings.
#[derive(Default)]
pub struct Environment(Fields);

impl Environment {
    /// Supply an already captured typed environment without reading process
    /// variables. Resolution still validates every supplied field.
    #[must_use]
    pub fn from_fields(fields: Fields) -> Self {
        Self(fields)
    }

    /// Read only `KAGE_` settings. Controls such as `KAGE_STANDALONE` and
    /// `KAGE_HOST_IDLE_SECS` are not configuration sections.
    ///
    /// # Errors
    ///
    /// Refuses overrides that cannot be decoded as setting values.
    pub fn capture() -> Result<Self, Error> {
        let env = Env::prefixed("KAGE_").split("__").filter(|key| {
            let first = key.as_str().split('.').next().unwrap_or_default();
            fields::section(&first.to_ascii_lowercase())
        });
        Figment::from(env)
            .extract()
            .map(Self)
            .map_err(|_| Error::Invalid)
    }
}

/// Check whether sparse managed fields have a supported native shape.
/// This does not validate policy or resolve the result against other layers.
///
/// # Errors
///
/// Rejects unsupported field names, types and structures.
pub fn check_managed_shape(fields: &Fields) -> Result<(), Error> {
    fields
        .iter()
        .try_for_each(|(key, value)| fields::check_shape(Origin::Managed, key, value))
}

impl Layers {
    /// Resolve in native precedence order with one snapshot of process
    /// overrides. The host supplies its registered and overridable provider
    /// IDs for the same cross-reference checks used at startup.
    ///
    /// # Errors
    ///
    /// Rejects unsupported fields, policy violations, wider allowlists,
    /// malformed inputs and invalid effective settings. A failed document
    /// check must be returned by the caller, not submitted as an empty layer.
    pub fn resolve(
        &self,
        environment: &Environment,
        builtin: &[&str],
        overridable: &[&str],
    ) -> Result<Resolved, Error> {
        if self
            .filtered_project
            .iter()
            .any(|(key, value)| !fields::safe_project(key, value))
        {
            return Err(Error::Project);
        }
        self.compose(&self.filtered_project, environment, builtin, overridable)
            .map(|(resolved, _)| resolved)
    }

    /// Resolve a checked managed update, also validating newly persisted values
    /// that would otherwise be hidden by the selected project or environment.
    /// Use the preceding managed fields in the same native sparse representation.
    /// Unchanged and removed fields retain their ordinary precedence.
    /// Returns the effective configuration and, when an override was
    /// omitted, the additional resolution for checking dependent bindings.
    ///
    /// # Errors
    ///
    /// Rejects failures of ordinary resolution and invalid new managed values
    /// revealed when their higher overrides are omitted from a validation pass.
    pub fn resolve_managed_update(
        &self,
        previous_managed: &Fields,
        environment: &Environment,
        builtin: &[&str],
        overridable: &[&str],
    ) -> Result<(Resolved, Option<Resolved>), Error> {
        let resolved = self.resolve(environment, builtin, overridable)?;
        if previous_managed == &self.managed {
            return Ok((resolved, None));
        }
        let mut project = self.filtered_project.clone();
        let mut env = Environment(environment.0.clone());
        let project_shadows =
            reveal_managed_changes(&mut project, Some(previous_managed), &self.managed);
        let env_shadows = reveal_managed_changes(&mut env.0, Some(previous_managed), &self.managed);
        let revealed = if project_shadows || env_shadows {
            Some(self.compose(&project, &env, builtin, overridable)?.0)
        } else {
            None
        };
        Ok((resolved, revealed))
    }

    fn compose(
        &self,
        project: &Fields,
        environment: &Environment,
        builtin: &[&str],
        overridable: &[&str],
    ) -> Result<(Resolved, Option<Config>), Error> {
        let env = &environment.0;
        let layers = [
            (Origin::User, &self.user),
            (Origin::Managed, &self.managed),
            (Origin::Project, project),
            (Origin::Environment, env),
        ];
        let mut restriction: Option<&Vec<Value>> = None;
        let mut origins = Origins::default();
        let mut user_model = None;
        let mut config = Figment::from(Serialized::defaults(Config::default()));
        for (source, fields) in layers {
            fields::check(source, fields)?;
            if let Some(enabled) = plugins(fields, "enabled") {
                if restriction.is_some_and(|prior| {
                    enabled.is_empty() || enabled.iter().any(|id| !prior.contains(id))
                }) {
                    return Err(Error::Restriction(source));
                }
                restriction = (!enabled.is_empty()).then_some(enabled);
            }
            if source != Origin::Project
                && let Some(model) = fields
                    .get("provider")
                    .and_then(|p| p.get("default_model"))
                    .and_then(Value::as_str)
            {
                user_model = Some(crate::canonical_model(model));
            }
            if source != Origin::Environment {
                config = config.merge(Serialized::defaults(fields));
            }
            origins.record(source, fields);
        }

        let extract = |figment: &Figment| -> Result<Config, Error> {
            let cfg: Config = figment.extract().map_err(|_| Error::Invalid)?;
            cfg.validate().map_err(|_| Error::Validation)?;
            validate_endpoints(&cfg)?;
            if !OptionStore::from_config(&cfg).1.is_empty() {
                return Err(Error::Validation);
            }
            cfg.providers
                .validate(builtin, overridable)
                .map_err(|_| Error::Provider)?;
            Ok(cfg)
        };
        let (mut effective, mut without) = if env.is_empty() {
            (extract(&config)?, None)
        } else {
            let without = extract(&config).ok();
            (extract(&config.merge(Serialized::defaults(env)))?, without)
        };
        for (source, fields) in [(Origin::User, &self.user), (Origin::Managed, &self.managed)] {
            for name in plugins(fields, "disabled")
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if let Some(base) = &mut without {
                    retain_disabled(base, name);
                }
                if let Some(index) = retain_disabled(&mut effective, name) {
                    let plugins = origins.children.entry("plugins".into()).or_default();
                    let disabled = plugins.children.entry("disabled".into()).or_default();
                    disabled
                        .children
                        .entry(index.to_string())
                        .or_default()
                        .source = source;
                }
            }
        }
        origins.realign_model_sets(&effective.providers);
        Ok((
            Resolved {
                user_model,
                origins,
                env_changes: !env.is_empty() && without.as_ref() != Some(&effective),
                config: effective,
            },
            without,
        ))
    }
}

fn reveal_managed_changes(
    higher: &mut Fields,
    previous: Option<&Fields>,
    proposed: &Fields,
) -> bool {
    let mut revealed = false;
    higher.retain(|name, upper| {
        let Some(next) = proposed.get(name) else {
            return true;
        };
        let prior = previous.and_then(|fields| fields.get(name));
        if prior == Some(next) {
            return true;
        }
        if let (Value::Object(upper), Value::Object(next)) = (upper, next) {
            revealed |= reveal_managed_changes(upper, prior.and_then(Value::as_object), next);
            return true;
        }
        revealed = true;
        false
    });
    revealed
}

fn plugins<'a>(fields: &'a Fields, key: &str) -> Option<&'a Vec<Value>> {
    fields.get("plugins")?.get(key)?.as_array()
}

fn retain_disabled(cfg: &mut Config, name: &str) -> Option<usize> {
    let disabled = &mut cfg.plugins.disabled;
    if disabled.iter().any(|id| id == name) {
        return None;
    }
    let index = disabled.len();
    disabled.push(name.to_owned());
    Some(index)
}

/// Check the transport selection used at MCP launch and the command required
/// by ACP settings. Partial records are allowed until all layers are merged.
fn validate_endpoints(config: &Config) -> Result<(), Error> {
    if config
        .mcp
        .servers
        .values()
        .any(|server| server.command.is_some() == server.url.is_some())
    {
        return Err(Error::McpTransport);
    }
    if config
        .acp
        .agents
        .values()
        .any(|agent| agent.command.trim().is_empty())
    {
        return Err(Error::AcpCommand);
    }
    Ok(())
}
