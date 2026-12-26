//! Resolve already checked settings as independent layers, without loading files.
//!
//! The host supplies sparse records, not serialized full configurations. Null,
//! grant tables, arbitrary extension data and legacy command strings have no
//! meaning in these records. Checking a file is not a trust decision.

use std::collections::BTreeMap;
use std::path::PathBuf;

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
    /// The file the user layer was read from, when it was read from a file.
    pub user_file: Option<LayerFile>,
    /// The file the managed layer was read from, when it was read from a file.
    pub managed_file: Option<LayerFile>,
    /// The file the filtered project layer was read from, when it came
    /// from a file.
    pub project_file: Option<LayerFile>,
}

/// The file a layer was read from and the position of every key in it.
/// The provenance sites of the layer's values are stamped from this.
#[derive(Clone, Debug, Default)]
pub struct LayerFile {
    /// The file the layer was read from.
    pub path: PathBuf,
    /// The 1-based line of every dotted key path, table headers
    /// included, as [`toml_lines`] collects them from the same file.
    pub lines: BTreeMap<String, u32>,
}

/// Where a recorded value physically came from.
#[derive(Clone, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub enum Site {
    /// Nothing wrote the value: it is the built-in default.
    #[default]
    Default,
    /// A file-backed layer declares the value.
    File {
        /// The file that declares it.
        path: String,
        /// The 1-based line of the key, when the document parse
        /// recorded one.
        line: Option<u32>,
    },
    /// A process environment variable supplies the value.
    Variable {
        /// The variable name, as [`env_variable_name`] derives it.
        name: String,
    },
}

/// The environment variable a field path is captured from: `KAGE_` and
/// the upper-cased path with `__` separators, the inverse of the split
/// the `KAGE_` capture applies.
#[must_use]
pub fn env_variable_name(path: &[&str]) -> String {
    format!("KAGE_{}", path.join("__").to_ascii_uppercase())
}

/// The 1-based line of every dotted key path in a TOML document, table
/// headers and array-of-tables headers included, so a checked value can
/// be traced to the position that declares it. `None` when the text is
/// not valid TOML. Elements of plain arrays have no key of their own;
/// [`file_site`] traces them to the line of the nearest declared
/// ancestor.
#[must_use]
pub fn toml_lines(text: &str) -> Option<BTreeMap<String, u32>> {
    let document = toml_edit::Document::<String>::parse(text.to_owned()).ok()?;
    let mut lines = BTreeMap::new();
    collect_lines(document.as_table(), text, &mut Vec::new(), &mut lines);
    Some(lines)
}

fn collect_lines(
    table: &dyn toml_edit::TableLike,
    text: &str,
    prefix: &mut Vec<String>,
    lines: &mut BTreeMap<String, u32>,
) {
    for (name, item) in table.iter() {
        if let Some(span) = table.key(name).and_then(toml_edit::Key::span) {
            lines.insert(join_path(prefix, name), line_of(text, span.start));
        }
        if let Some(nested) = item.as_table_like() {
            prefix.push(name.to_owned());
            collect_lines(nested, text, prefix, lines);
            prefix.pop();
        } else if let Some(items) = item.as_array_of_tables() {
            prefix.push(name.to_owned());
            for (index, entry) in items.iter().enumerate() {
                prefix.push(index.to_string());
                collect_lines(entry, text, prefix, lines);
                prefix.pop();
            }
            prefix.pop();
        }
    }
}

fn join_path(prefix: &[String], name: &str) -> String {
    let mut dotted = prefix.join(".");
    if !dotted.is_empty() {
        dotted.push('.');
    }
    dotted.push_str(name);
    dotted
}

fn line_of(text: &str, offset: usize) -> u32 {
    1 + text.as_bytes()[..offset]
        .iter()
        .fold(0u32, |lines, byte| lines + u32::from(*byte == b'\n'))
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

    /// The provenance chain of the value at `path`: the layer and
    /// physical site that supplied it first, then the writes it
    /// displaced, oldest first, and the built-in default when no layer
    /// wrote it. Use literal path segments, including dotted map keys
    /// and decimal list indices.
    #[must_use]
    pub fn chain(&self, path: &[&str]) -> Vec<(Origin, Site)> {
        path.iter()
            .try_fold(&self.origins, |node, key| node.children.get(*key))
            .map_or_else(
                || vec![(Origin::Default, Site::Default)],
                |node| {
                    let mut chain = vec![(node.source, node.site.clone())];
                    chain.extend(node.shadowed.iter().cloned());
                    chain
                },
            )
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
    site: Site,
    /// The writes this node's current value displaced, oldest first.
    shadowed: Vec<(Origin, Site)>,
    children: BTreeMap<String, Self>,
}

impl Origins {
    fn record(&mut self, source: Origin, fields: &Fields, sites: &dyn Fn(&[String]) -> Site) {
        for (name, value) in fields {
            self.children.entry(name.clone()).or_default().update(
                source,
                value,
                &mut vec![name.clone()],
                sites,
            );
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

    fn update(
        &mut self,
        source: Origin,
        value: &Value,
        path: &mut Vec<String>,
        sites: &dyn Fn(&[String]) -> Site,
    ) {
        self.displace(source, sites(path));
        if let Value::Object(fields) = value {
            for (name, field) in fields {
                path.push(name.clone());
                self.children
                    .entry(name.clone())
                    .or_default()
                    .update(source, field, path, sites);
                path.pop();
            }
        } else {
            self.children.clear();
            if let Value::Array(items) = value {
                for (index, item) in items.iter().enumerate() {
                    path.push(index.to_string());
                    self.children
                        .entry(index.to_string())
                        .or_default()
                        .update(source, item, path, sites);
                    path.pop();
                }
            }
        }
    }

    /// Make `source` the current writer of this node, keeping the write
    /// it displaced. A further write appends to the chain whatever
    /// layer it comes from, so a future layer beyond the live four
    /// rides the same record.
    fn displace(&mut self, source: Origin, site: Site) {
        if self.source != Origin::Default {
            let previous = self.source;
            let site = std::mem::take(&mut self.site);
            self.shadowed.push((previous, site));
        }
        self.source = source;
        self.site = site;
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

/// A copy of `fields` with the keys the section and shape whitelist
/// refuses removed, so a reader of real files composes the rest instead
/// of failing, together with the dotted paths of everything dropped
/// (names only, no values), sorted. The keys the typed extraction drops
/// carry no effective value, so their provenance is moot. A table that
/// passes the whitelist but fails a policy validation still fails the
/// resolve; this filter does not pre-decide policy.
#[must_use]
pub fn admitted_fields(fields: &Fields) -> (Fields, Vec<String>) {
    fields::admitted(fields)
}

impl Layers {
    /// The physical site of the layer `source`'s value at `path`: the
    /// file and line for a file-backed layer, the derived variable name
    /// for the environment, and nothing for a default. A layer read
    /// without its file records a bare [`Site::Default`].
    fn site(&self, source: Origin, path: &[String]) -> Site {
        match source {
            Origin::Default => Site::Default,
            Origin::Environment => Site::Variable {
                name: env_variable_name(&path.iter().map(String::as_str).collect::<Vec<_>>()),
            },
            Origin::User => file_site(self.user_file.as_ref(), path),
            Origin::Managed => file_site(self.managed_file.as_ref(), path),
            Origin::Project => file_site(self.project_file.as_ref(), path),
        }
    }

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
        self.resolve_project(&self.filtered_project, environment, builtin, overridable)
    }

    /// Resolve with the project layer passed in, already trust-filtered
    /// and key-checked: the admitted projection a review composes.
    /// [`Self::resolve`] keeps the safe-only default and refuses project
    /// data beyond its closed list; this entry point is for callers that
    /// run the trust decision themselves.
    ///
    /// # Errors
    ///
    /// Rejects unsupported fields, policy violations, wider allowlists,
    /// malformed inputs and invalid effective settings, exactly like
    /// [`Self::resolve`].
    pub fn resolve_project(
        &self,
        project: &Fields,
        environment: &Environment,
        builtin: &[&str],
        overridable: &[&str],
    ) -> Result<Resolved, Error> {
        self.compose(project, environment, builtin, overridable)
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
            let sites = |path: &[String]| self.site(source, path);
            origins.record(source, fields, &sites);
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
                    let path = [
                        "plugins".to_owned(),
                        "disabled".to_owned(),
                        index.to_string(),
                    ];
                    let site = self.site(source, &path);
                    disabled_index(&mut origins, index).displace(source, site);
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

/// The provenance node of one `plugins.disabled` list entry, so a
/// unioned entry carries the layer that disabled it.
fn disabled_index(origins: &mut Origins, index: usize) -> &mut Origins {
    let plugins = origins.children.entry("plugins".into()).or_default();
    let disabled = plugins.children.entry("disabled".into()).or_default();
    disabled.children.entry(index.to_string()).or_default()
}

/// The site of a file-backed layer's value: the file's path and, when
/// the layer's line map names the path, its 1-based line. A value
/// inside a plain array has no key of its own, so the nearest declared
/// ancestor names its line.
fn file_site(file: Option<&LayerFile>, path: &[String]) -> Site {
    let Some(file) = file else {
        return Site::Default;
    };
    let line = (0..=path.len())
        .rev()
        .find_map(|end| file.lines.get(&path[..end].join(".")))
        .copied();
    Site::File {
        path: file.path.to_string_lossy().into_owned(),
        line,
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
