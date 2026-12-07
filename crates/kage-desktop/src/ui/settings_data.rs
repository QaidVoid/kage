//! The parts of the engine's `_kage/config/get` snapshot the settings
//! pages read: providers and their key states, permissions, plugins and
//! ACP agents.
//!
//! Every field defaults, so a section the engine leaves out reads as
//! empty rather than failing the whole snapshot. The pages say only what
//! the snapshot carries: a fact it omits reads unknown, never guessed.

use std::collections::BTreeMap;

use serde::Deserialize;

/// The whole snapshot, parsed from the store's config document.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    /// Configured providers and overrides.
    pub providers: Providers,
    /// The MCP servers.
    pub mcp: SnapshotMcp,
    /// Permission rules.
    pub permissions: Permissions,
    /// Plugin state.
    pub plugins: Plugins,
    /// Plugins the engine found on disk.
    #[serde(rename = "installedPlugins")]
    pub installed_plugins: Vec<InstalledPlugin>,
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

    /// The ACP agent configured as `name`.
    #[must_use]
    pub fn acp_agent(&self, name: &str) -> Option<&AcpAgent> {
        self.acp.agents.get(name)
    }

    /// The MCP server configured as `name`.
    #[must_use]
    pub fn mcp_server(&self, name: &str) -> Option<&McpServer> {
        self.mcp.servers.get(name)
    }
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

/// One `[providers.custom.<id>]` entry.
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
}

/// The MCP section.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct SnapshotMcp {
    /// The configured servers.
    pub servers: BTreeMap<String, McpServer>,
}

/// One `[mcp.servers.<name>]` entry.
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
    /// The plugin directory.
    pub dir: Option<String>,
    /// Plugins held off.
    pub disabled: Vec<String>,
    /// The deprecated allowlist.
    pub enabled: Vec<String>,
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
}

/// The ACP section.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Acp {
    /// External agents by name.
    pub agents: BTreeMap<String, AcpAgent>,
}

/// One `[acp.agents.<name>]` entry.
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

/// The capabilities `[plugins.capabilities]` may grant, as kage-plugin
/// names them.
pub const CAPABILITIES: [&str; 8] = [
    "session_write",
    "exec",
    "env",
    "net",
    "crypto",
    "context",
    "provider",
    "ui",
];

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
        match (self.key_source.as_deref(), self.key_env.as_deref()) {
            (Some("env"), Some(env)) => format!("key from {env}"),
            (Some("auth"), _) => "key in auth.json".to_owned(),
            (Some("unneeded"), _) => "no key needed".to_owned(),
            (Some("missing"), Some(env)) => format!("{env} not set"),
            (Some(other), _) => format!("key source {other}"),
            (None, _) => "key source unknown".to_owned(),
        }
    }
}

/// The provider rows: custom providers and overrides from the snapshot,
/// joined with every provider the session's model option offers.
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
            headers: tuning.headers.keys().cloned().collect(),
            models: Vec::new(),
            custom: false,
        });
    }
    for (id, key) in &snapshot.provider_keys {
        push(ProviderRow {
            id: id.clone(),
            label: key.name.clone().unwrap_or_else(|| id.clone()),
            protocol: None,
            base_url: None,
            key_env: Some(key.env.clone()).filter(|env| !env.is_empty()),
            key_source: Some(key.source.clone()),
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
                headers: Vec::new(),
                models: vec![choice.value.clone()],
                custom: false,
            });
        }
    }
    rows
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

/// The tool rule written back to config: its default and its globs.
#[must_use]
pub fn rule_json(rule: &ToolRules) -> serde_json::Value {
    let mut json = serde_json::json!({
        "allow": rule.allow,
        "deny": rule.deny,
    });
    if !rule.default.is_empty() {
        json["default"] = serde_json::json!(rule.default);
    }
    json
}

/// The disabled list after plugin `name` is switched to `on`.
///
/// A plugin the engine reports as not loading joins the list, and one that
/// loads leaves it, so the switch and the list agree. The deprecated
/// allowlist is not consulted.
#[must_use]
pub fn toggled_disabled(
    installed: &[InstalledPlugin],
    disabled: &[String],
    name: &str,
    on: bool,
) -> Vec<String> {
    let mut list: Vec<String> = installed
        .iter()
        .filter(|plugin| !plugin.enabled)
        .map(|plugin| plugin.name.clone())
        .chain(disabled.iter().cloned())
        .filter(|entry| entry != name)
        .collect();
    if !on {
        list.push(name.to_owned());
    }
    list.sort();
    list.dedup();
    list
}
