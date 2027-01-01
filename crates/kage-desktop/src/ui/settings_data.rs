//! The parts of the engine's `_kage/config/get` snapshot the settings
//! pages read: providers and their key states, permissions, plugins and
//! ACP agents.
//!
//! Every field defaults, so a section the engine leaves out reads as
//! empty rather than failing the whole snapshot. The pages say only what
//! the snapshot carries: a fact it omits reads unknown, never guessed.

use std::collections::BTreeMap;

use serde::Deserialize;

/// The settings of one config entry, such as a provider.
pub type Entry = serde_json::Map<String, serde_json::Value>;

/// The whole snapshot, parsed from the store's config document.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    /// Configured providers and overrides.
    pub providers: Providers,
    /// The MCP servers.
    pub mcp: SnapshotMcp,
    /// The servers of `mcp` that the project adds or changes.
    #[serde(rename = "projectServers")]
    pub project_servers: BTreeMap<String, ProjectServer>,
    /// Permission rules.
    pub permissions: Permissions,
    /// Plugin state.
    pub plugins: Plugins,
    /// Plugins the engine found on disk.
    #[serde(rename = "installedPlugins")]
    pub installed_plugins: Vec<InstalledPlugin>,
    /// The folder of the plugins on the engine's machine.
    #[serde(rename = "pluginDir")]
    pub plugin_dir: Option<String>,
    /// Where each provider's key comes from.
    #[serde(rename = "providerKeys")]
    pub provider_keys: BTreeMap<String, KeyState>,
    /// External ACP agents.
    pub acp: Acp,
}

impl Snapshot {
    /// Reads a snapshot answer; one that does not parse is empty.
    #[must_use]
    pub fn parse(value: &serde_json::Value) -> Self {
        serde_json::from_value(value.clone()).unwrap_or_default()
    }

    /// Where provider `id` finds its key, when the snapshot says.
    #[must_use]
    pub fn key_state(&self, id: &str) -> Option<&KeyState> {
        self.provider_keys.get(id)
    }

    /// The providers kage registers itself, by id: the ones a key makes
    /// usable without defining them.
    pub fn registered(&self) -> impl Iterator<Item = &str> {
        self.provider_keys
            .keys()
            .map(String::as_str)
            .filter(|id| !self.providers.custom.contains_key(*id))
    }

    /// The name a row or chip shows for provider `id`: what the engine
    /// calls it, else the id itself.
    #[must_use]
    pub fn provider_name(&self, id: &str) -> String {
        self.key_state(id)
            .and_then(|key| key.name.clone())
            .unwrap_or_else(|| id.to_owned())
    }

    /// What the form of MCP server `name` says about the project, when the
    /// project adds or changes that server.
    #[must_use]
    pub fn project_note(&self, name: &str) -> Option<String> {
        let server = self.project_servers.get(name)?;
        if server.own.is_none() {
            return Some(
                "The project of this session sets this server. You have no settings of your \
                 own for it, and what you save here goes into them."
                    .to_owned(),
            );
        }
        let names: Vec<&str> = server.changes.iter().map(|it| server_field(it)).collect();
        Some(format!(
            "The project of this session changes this server: {}. This form shows and saves \
             your own settings.",
            names.join(", ")
        ))
    }
}

/// Whether `permissions.<table>.<rule>` of the config snapshot `config` is
/// as the project of the session sets it, and not as the user does.
#[must_use]
pub fn is_project_rule(config: &serde_json::Value, table: &str, rule: &str) -> bool {
    config
        .get("projectRules")
        .and_then(|tables| tables.get(table)?.as_array())
        .is_some_and(|rules| rules.iter().any(|name| name == rule))
}

/// The providers section.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Providers {
    /// Providers the config defines whole.
    pub custom: BTreeMap<String, CustomProvider>,
    /// Tuning for providers kage registers itself.
    #[serde(flatten)]
    pub overrides: BTreeMap<String, ProviderOverride>,
}

/// One `providers.custom.<id>` entry.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct CustomProvider {
    /// The wire protocol.
    pub kind: Option<String>,
    /// The endpoint.
    pub base_url: String,
    /// The name the picker shows.
    pub display_name: Option<String>,
    /// The environment variable holding the key.
    pub api_key_env: Option<String>,
    /// Extra headers.
    pub headers: BTreeMap<String, String>,
    /// The models it serves.
    pub models: Vec<CustomModel>,
}

/// One model of a custom provider.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct CustomModel {
    /// The model id.
    pub id: String,
    /// The display name.
    pub name: String,
    /// Context window in tokens.
    pub context: Option<u64>,
}

/// An override of a registered provider.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ProviderOverride {
    /// The endpoint.
    pub base_url: Option<String>,
    /// The environment variable holding the key.
    pub api_key_env: Option<String>,
    /// Extra headers.
    pub headers: BTreeMap<String, String>,
}

/// Where one provider finds its key.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct KeyState {
    /// The environment variable the key is read from; empty when the
    /// provider needs none.
    pub env: String,
    /// `env`, `auth`, `missing` or `unneeded`.
    pub source: String,
    /// A display name the engine knows for the id.
    pub name: Option<String>,
    /// What the credential store holds for it, also while the variable is
    /// set and wins.
    pub saved: Option<SavedKey>,
}

/// What the credential store holds for a provider.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct SavedKey {
    /// The provider it is saved for: another one when the two share a key.
    pub provider: String,
    /// Whether it is a login to an account, not an API key.
    pub login: bool,
}

/// The MCP section.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct SnapshotMcp {
    /// The configured servers.
    pub servers: BTreeMap<String, McpServer>,
}

/// An MCP server the project adds or changes.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ProjectServer {
    /// The entry of the user's own settings, when they have the server.
    pub own: Option<McpServer>,
    /// The settings of `own` the project changes, by name.
    pub changes: Vec<String>,
}

/// What the form of a server calls the setting `name`.
fn server_field(name: &str) -> &str {
    match name {
        "command" => "Command",
        "args" => "Args",
        "env" => "Env",
        "url" => "URL",
        "headers" => "Headers",
        "disabled" => "Disabled",
        other => other,
    }
}

/// What the form of a `mcp.servers.<name>` entry shows.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct McpServer {
    /// The command that starts a stdio server.
    pub command: Option<String>,
    /// The stdio server's arguments.
    pub args: Vec<String>,
    /// The stdio server's environment.
    pub env: BTreeMap<String, String>,
    /// The http server's URL.
    pub url: Option<String>,
    /// The http server's headers.
    pub headers: BTreeMap<String, String>,
    /// Whether the server is configured but not started.
    pub disabled: bool,
}

/// The permissions section.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Permissions {
    /// Per-tool rules.
    pub tools: BTreeMap<String, ToolRules>,
    /// Per-MCP-server rules.
    pub mcp: BTreeMap<String, String>,
}

/// One tool's permission rule.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ToolRules {
    /// What a call does when no glob matches.
    pub default: String,
    /// Globs allowed without asking.
    pub allow: Vec<String>,
    /// Globs refused without asking.
    pub deny: Vec<String>,
}

/// The plugins section.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Plugins {
    /// Capability grants by plugin.
    pub capabilities: BTreeMap<String, Vec<String>>,
}

/// One plugin the engine found on disk.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct InstalledPlugin {
    /// The plugin name.
    pub name: String,
    /// Whether it loads.
    pub enabled: bool,
    /// Its version.
    pub version: Option<String>,
    /// Whether it came from the registry.
    pub from_registry: bool,
    /// Whether its folder is a link to one elsewhere.
    pub linked: bool,
    /// The capabilities it asks for. It loads once it has them all.
    pub requests: Vec<String>,
    /// Why it does not load although it is not disabled.
    pub problem: Option<String>,
}

/// The ACP section.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Acp {
    /// External agents by name.
    pub agents: BTreeMap<String, AcpAgent>,
}

/// One `acp.agents.<name>` entry.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AcpAgent {
    /// The executable that starts the agent.
    pub command: String,
    /// Its arguments.
    pub args: Vec<String>,
    /// Extra environment variables.
    pub env: BTreeMap<String, String>,
}

/// The default actions a tool rule chooses between.
pub const RULE_ACTIONS: [&str; 3] = ["allow", "ask", "deny"];

/// One provider row: a configured one, or one the session's model option
/// names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRow {
    /// The provider id.
    pub id: String,
    /// The name the picker shows.
    pub label: String,
    /// The wire protocol, when the snapshot names it.
    pub protocol: Option<String>,
    /// The endpoint, when the snapshot names it.
    pub base_url: Option<String>,
    /// Where the key comes from, when the snapshot says.
    pub key_env: Option<String>,
    /// The key source: `env`, `auth`, `missing` or `unneeded`.
    pub key_source: Option<String>,
    /// What the credential store holds for it.
    pub saved: Option<SavedKey>,
    /// The header names it sends.
    pub headers: Vec<String>,
    /// The models it serves.
    pub models: Vec<String>,
    /// Whether the config file defines it.
    pub custom: bool,
}

impl ProviderRow {
    /// Whether the provider has no key where it needs one.
    #[must_use]
    pub fn needs_key(&self) -> bool {
        self.key_source.as_deref() == Some("missing")
    }

    /// The key line the row shows.
    #[must_use]
    pub fn key_line(&self) -> String {
        if let (Some("auth"), Some(saved)) = (self.key_source.as_deref(), &self.saved) {
            if saved.login {
                return "Signed in".to_owned();
            }
            if saved.provider != self.id {
                return format!("Key saved for {}", saved.provider);
            }
        }
        match (self.key_source.as_deref(), self.key_env.as_deref()) {
            (Some("env"), Some(env)) => format!("Key from {env}"),
            (Some("auth"), _) => "Key in kage.auth.stav".to_owned(),
            (Some("unneeded"), _) => "No key needed".to_owned(),
            (Some("missing"), Some(env)) => format!("{env} not set"),
            (Some(other), _) => format!("Key source: {other}"),
            (None, _) => "Key source unknown".to_owned(),
        }
    }
}

/// The provider rows: the providers that are set up. Those are the custom
/// providers and overrides the config holds, the registered providers
/// whose key the environment or `kage.auth.stav` holds, and every provider
/// the session's model option offers. A registered provider with no key
/// is not set up, so it is offered to add instead.
#[must_use]
pub fn provider_rows(
    snapshot: &Snapshot,
    model: Option<&kage_client::wire::SessionConfigOption>,
) -> Vec<ProviderRow> {
    let mut rows: Vec<ProviderRow> = Vec::new();
    let mut push = |row: ProviderRow| {
        if !rows.iter().any(|known| known.id == row.id) {
            rows.push(row);
        }
    };
    for (id, custom) in &snapshot.providers.custom {
        let key = snapshot.key_state(id);
        push(ProviderRow {
            id: id.clone(),
            label: custom.display_name.clone().unwrap_or_else(|| id.clone()),
            protocol: Some(custom.kind.clone().unwrap_or_else(|| "openai".to_owned())),
            base_url: Some(custom.base_url.clone()).filter(|url| !url.is_empty()),
            key_env: custom
                .api_key_env
                .clone()
                .or_else(|| key.map(|k| k.env.clone())),
            key_source: key.map(|k| k.source.clone()),
            saved: key.and_then(|k| k.saved.clone()),
            headers: custom.headers.keys().cloned().collect(),
            models: custom.models.iter().map(|model| model.id.clone()).collect(),
            custom: true,
        });
    }
    for (id, tuning) in &snapshot.providers.overrides {
        let key = snapshot.key_state(id);
        push(ProviderRow {
            id: id.clone(),
            label: snapshot.provider_name(id),
            protocol: None,
            base_url: tuning.base_url.clone(),
            key_env: tuning
                .api_key_env
                .clone()
                .or_else(|| key.map(|k| k.env.clone())),
            key_source: key.map(|k| k.source.clone()),
            saved: key.and_then(|k| k.saved.clone()),
            headers: tuning.headers.keys().cloned().collect(),
            models: Vec::new(),
            custom: false,
        });
    }
    for (id, key) in &snapshot.provider_keys {
        if !matches!(key.source.as_str(), "env" | "auth") {
            continue;
        }
        push(ProviderRow {
            id: id.clone(),
            label: key.name.clone().unwrap_or_else(|| id.clone()),
            protocol: None,
            base_url: None,
            key_env: Some(key.env.clone()).filter(|env| !env.is_empty()),
            key_source: Some(key.source.clone()),
            saved: key.saved.clone(),
            headers: Vec::new(),
            models: Vec::new(),
            custom: false,
        });
    }
    if let Some(option) = model {
        for choice in &option.options {
            let id = choice
                .value
                .find(['/', ':'])
                .map_or(choice.value.as_str(), |at| &choice.value[..at])
                .to_owned();
            push(ProviderRow {
                id: id.clone(),
                label: id,
                protocol: None,
                base_url: None,
                key_env: None,
                key_source: None,
                saved: None,
                headers: Vec::new(),
                models: vec![choice.value.clone()],
                custom: false,
            });
        }
    }
    rows
}

/// The models a provider form's lines describe, one `id | name | context`
/// per line, as `providers.custom.<id>.models` entries.
///
/// A line whose id `start` already lists keeps that entry's other
/// fields, such as prices and limits the form does not show.
///
/// # Errors
///
/// Says which model has a context that is not a number.
pub fn model_entries(
    lines: &str,
    start: &[serde_json::Value],
) -> Result<Vec<serde_json::Value>, String> {
    lines
        .lines()
        .filter(|line| !line_id(line).is_empty())
        .map(|line| {
            let mut parts = line.split('|').map(str::trim).skip(1);
            let id = line_id(line);
            let mut model = start
                .iter()
                .find(|model| model["id"] == id)
                .and_then(serde_json::Value::as_object)
                .cloned()
                .unwrap_or_default();
            put(&mut model, "id", Some(serde_json::json!(id)));
            put(&mut model, "name", parts.next().and_then(unless_empty));
            let context = parts.next().filter(|context| !context.is_empty());
            let context = context
                .map(|context| context.parse::<u64>())
                .transpose()
                .map_err(|_| format!("Write the context of {id} as a number of tokens."))?;
            put(&mut model, "context", context.map(|n| serde_json::json!(n)));
            Ok(serde_json::Value::Object(model))
        })
        .collect()
}

/// The form lines for `models`, the inverse of [`model_entries`].
#[must_use]
pub fn model_lines(models: &[serde_json::Value]) -> String {
    models
        .iter()
        .filter_map(|model| {
            Some(model_line(
                model["id"].as_str()?,
                model["name"].as_str(),
                model["context"].as_u64(),
            ))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The model id of a form line.
#[must_use]
pub fn line_id(line: &str) -> &str {
    line.split('|').next().unwrap_or_default().trim()
}

/// One `id | name | context` form line, leaving out a name that is
/// missing, empty or the id itself, and a context that is unknown.
#[must_use]
pub fn model_line(id: &str, name: Option<&str>, context: Option<u64>) -> String {
    let name = name.filter(|name| !name.is_empty() && *name != id);
    match (name, context) {
        (name, Some(context)) => format!("{id} | {} | {context}", name.unwrap_or_default()),
        (Some(name), None) => format!("{id} | {name}"),
        (None, None) => id.to_owned(),
    }
}

/// Drops the fields of a provider entry that only restate the engine's
/// defaults. The config snapshot names every field, defaults too, so an
/// entry read from it and written back would otherwise pin them.
pub fn drop_snapshot_defaults(entry: &mut serde_json::Map<String, serde_json::Value>) {
    for (key, default) in [
        ("tool_use", true),
        ("thinking", false),
        ("caching", false),
        ("input_includes_cache", false),
    ] {
        if entry.get(key) == Some(&serde_json::json!(default)) {
            entry.remove(key);
        }
    }
}

/// The id and `providers.custom.<id>` table that importing `provider`
/// from a directory starts a form from, carrying the models in `picked`
/// with their prices and limits.
#[must_use]
pub fn directory_entry(
    provider: &kage_client::wire::DirectoryProvider,
    picked: &std::collections::BTreeSet<String>,
) -> (String, serde_json::Map<String, serde_json::Value>) {
    let id: String = provider
        .id
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    let models: Vec<serde_json::Value> = provider
        .models
        .iter()
        .filter(|model| picked.contains(&model.id) && seen.insert(model.id.as_str()))
        .map(directory_model)
        .collect();
    let mut entry = serde_json::Map::new();
    entry.insert("display_name".into(), serde_json::json!(provider.name));
    entry.insert(
        "kind".into(),
        serde_json::json!(provider.kind.as_deref().unwrap_or("openai")),
    );
    if let Some(api) = &provider.api {
        entry.insert("base_url".into(), serde_json::json!(api));
    }
    if let Some(env) = provider.env.first() {
        entry.insert("api_key_env".into(), serde_json::json!(env));
    }
    entry.insert("models".into(), serde_json::Value::Array(models));
    (id, entry)
}

/// One `providers.custom.<id>.models` entry for a directory's `model`.
fn directory_model(model: &kage_client::wire::DirectoryModel) -> serde_json::Value {
    let mut entry = serde_json::Map::new();
    entry.insert("id".into(), serde_json::json!(model.id));
    entry.insert("name".into(), serde_json::json!(model.name));
    if let Some(context) = model.context {
        entry.insert("context".into(), serde_json::json!(context));
    }
    if let Some(output) = model.output {
        entry.insert("max_output".into(), serde_json::json!(output));
    }
    if model.reasoning {
        entry.insert("reasoning".into(), serde_json::json!(true));
    }
    if !model.input.is_empty() {
        entry.insert("input".into(), serde_json::json!(model.input));
    }
    if model.produces.iter().any(|kind| kind != "text") {
        entry.insert("produces".into(), serde_json::json!(model.produces));
    }
    if let Some(cost) = &model.cost {
        let mut prices = serde_json::Map::new();
        prices.insert("input".into(), serde_json::json!(cost.input));
        prices.insert("output".into(), serde_json::json!(cost.output));
        if let Some(read) = cost.cache_read {
            prices.insert("cache_read".into(), serde_json::json!(read));
        }
        if let Some(write) = cost.cache_write {
            prices.insert("cache_write".into(), serde_json::json!(write));
        }
        entry.insert("cost".into(), serde_json::Value::Object(prices));
    }
    serde_json::Value::Object(entry)
}

/// The one provider entry as the config holds it, for the form to edit:
/// `(path, is-registered)`.
#[must_use]
pub fn provider_path(id: &str, registered: bool) -> Vec<String> {
    if registered {
        vec!["providers".to_owned(), id.to_owned()]
    } else {
        vec!["providers".to_owned(), "custom".to_owned(), id.to_owned()]
    }
}

/// The entry at `path` of `config`, for a form to change.
///
/// A form writes the whole entry back. It starts from this one, so the
/// settings it does not show stay as they are.
#[must_use]
pub fn saved_entry(config: Option<&serde_json::Value>, path: &[&str]) -> Option<Entry> {
    path.iter()
        .try_fold(config?, |at, part| at.get(part))?
        .as_object()
        .cloned()
}

/// The user's own `mcp.servers.<name>` entry in the snapshot `config`,
/// without what the project changes in it.
#[must_use]
pub fn own_server(config: Option<&serde_json::Value>, name: &str) -> Option<Entry> {
    let of_project = saved_entry(config, &["projectServers", name]);
    match of_project {
        Some(server) => server.get("own")?.as_object().cloned(),
        None => saved_entry(config, &["mcp", "servers", name]),
    }
}

/// Sets `name` of `entry` to `value`, or removes it when there is none.
pub fn put(entry: &mut Entry, name: &str, value: Option<serde_json::Value>) {
    match value {
        Some(value) => entry.insert(name.to_owned(), value),
        None => entry.remove(name),
    };
}

/// `value` for [`put`], or nothing when it is empty.
#[must_use]
pub fn unless_empty<T: serde::Serialize>(value: T) -> Option<serde_json::Value> {
    let value = serde_json::json!(value);
    let empty = match &value {
        serde_json::Value::String(text) => text.is_empty(),
        serde_json::Value::Array(items) => items.is_empty(),
        serde_json::Value::Object(fields) => fields.is_empty(),
        _ => false,
    };
    (!empty).then_some(value)
}

/// Reads `text` with one name and value per line, split at `separator`.
///
/// # Errors
///
/// Gives back the first line that is not written that way.
pub fn pairs(text: &str, separator: char) -> Result<BTreeMap<String, String>, String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            line.split_once(separator)
                .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
                .filter(|(name, _)| !name.is_empty())
                .ok_or_else(|| line.to_owned())
        })
        .collect()
}

/// The lines of `text` that hold something, without the space around them.
#[must_use]
pub fn filled_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Whether `url` is an address a client can send requests to.
#[must_use]
pub fn is_http_url(url: &str) -> bool {
    ["http://", "https://"]
        .iter()
        .find_map(|scheme| url.strip_prefix(scheme))
        .is_some_and(|rest| {
            !rest.is_empty() && !rest.starts_with('/') && !rest.contains(char::is_whitespace)
        })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_providers_that_are_set_up_are_listed() {
        let snapshot = Snapshot::parse(&json!({
            "providerKeys": {
                "zai": {"env": "ZAI_API_KEY", "source": "env"},
                "anthropic": {"env": "ANTHROPIC_API_KEY", "source": "auth"},
                "openai": {"env": "OPENAI_API_KEY", "source": "missing"},
                "ollama": {"env": "", "source": "unneeded"},
                "groq": {"env": "GROQ_API_KEY", "source": "missing"},
            },
            "providers": {"groq": {"base_url": "https://proxy.example/v1"}},
        }));
        let mut ids: Vec<String> = provider_rows(&snapshot, None)
            .into_iter()
            .map(|row| row.id)
            .collect();
        ids.sort();
        assert_eq!(ids, ["anthropic", "groq", "zai"]);
    }

    #[test]
    fn editing_a_model_line_keeps_its_prices() {
        let start = [json!({
            "id": "m1",
            "name": "Old",
            "context": 1000,
            "cost": {"input": 1.0, "output": 2.0},
        })];
        let models = model_entries("m1 | New\nm2 | Two | 8000", &start).unwrap();
        assert_eq!(
            models,
            [
                json!({"id": "m1", "name": "New", "cost": {"input": 1.0, "output": 2.0}}),
                json!({"id": "m2", "name": "Two", "context": 8000}),
            ]
        );
        assert_eq!(model_lines(&models), "m1 | New\nm2 | Two | 8000");
    }

    #[test]
    fn a_model_without_its_own_name_reads_and_saves_as_its_id_alone() {
        let models = vec![
            serde_json::json!({"id": "qwen3"}),
            serde_json::json!({"id": "big", "context": 32000}),
        ];
        let lines = model_lines(&models);
        assert_eq!(lines, "qwen3\nbig |  | 32000");
        assert_eq!(model_entries(&lines, &[]).unwrap(), models);
    }

    #[test]
    fn an_import_takes_a_model_listed_twice_once() {
        let model = kage_client::wire::DirectoryModel {
            id: "m1".into(),
            name: "One".into(),
            ..Default::default()
        };
        let provider = kage_client::wire::DirectoryProvider {
            id: "moon".into(),
            name: "Moon".into(),
            models: vec![model.clone(), model],
            ..Default::default()
        };
        let picked = std::collections::BTreeSet::from(["m1".to_owned()]);
        let (_, entry) = directory_entry(&provider, &picked);
        assert_eq!(
            entry["models"],
            serde_json::json!([{"id": "m1", "name": "One"}])
        );
    }

    #[test]
    fn an_import_keeps_the_picked_models_with_their_prices() {
        use kage_client::wire::{DirectoryCost, DirectoryModel, DirectoryProvider};
        let provider = DirectoryProvider {
            id: "Moon.AI".into(),
            name: "Moon AI".into(),
            api: Some("https://moon/v1".into()),
            env: vec!["MOON_KEY".into()],
            kind: None,
            models: vec![
                DirectoryModel {
                    id: "m1".into(),
                    name: "One".into(),
                    context: Some(128_000),
                    output: Some(8_000),
                    reasoning: true,
                    input: vec!["text".into()],
                    produces: vec!["text".into(), "image".into()],
                    cost: Some(DirectoryCost {
                        input: 1.0,
                        output: 2.0,
                        cache_read: Some(0.1),
                        cache_write: None,
                    }),
                },
                DirectoryModel {
                    id: "m2".into(),
                    name: "Two".into(),
                    ..DirectoryModel::default()
                },
            ],
        };
        let (id, entry) = directory_entry(&provider, &["m1".to_owned()].into());
        assert_eq!(id, "moon-ai");
        assert_eq!(entry["kind"], "openai");
        assert_eq!(entry["api_key_env"], "MOON_KEY");
        let models = entry["models"].as_array().unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["max_output"], 8_000);
        assert_eq!(models[0]["reasoning"], true);
        assert_eq!(models[0]["cost"]["cache_read"], 0.1);
        assert!(models[0]["cost"].get("cache_write").is_none());
    }
}
