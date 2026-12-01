//! Workspace configuration loaded from `~/.config/kage/config.toml` with env overrides.
//!
//! Layered loading via [`figment`]: defaults are merged with the file
//! (if present), which is then overridden by environment variables prefixed
//! with `KAGE_`. Nested keys use `__` as the separator, for example
//! `KAGE_UI__THEME=catppuccin-mocha`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use figment::Figment;
use figment::providers::{Env, Format, Serialized, Toml};
use serde::{Deserialize, Serialize};

use crate::event::ModelCost;
use crate::modality::Modalities;
use crate::options::OptionValue;
use crate::permissions::PermissionsConfig;
use crate::thinking::{Efforts, Reasoning, ReasoningField};

use crate::error::Result;

/// Top-level configuration for a kage process.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// LLM provider settings.
    pub provider: ProviderConfig,
    /// User interface settings (theme, mouse, etc.).
    pub ui: UiConfig,
    /// Plugin loader settings.
    pub plugins: PluginsConfig,
    /// Keybinding overrides.
    pub keybindings: KeybindingsConfig,
    /// Agent-loop tuning (`[loop]`): compaction threshold, etc.
    #[serde(rename = "loop")]
    pub loop_settings: LoopSettings,
    /// Subagent limits (`[agents]`).
    pub agents: AgentsConfig,
    /// External ACP agents usable as `acp:<name>` (`[acp.agents.*]`).
    pub acp: AcpConfig,
    /// External MCP tool servers (`[mcp.servers.*]`).
    pub mcp: McpConfig,
    /// Custom providers and overrides for registered providers
    /// (`[providers.custom.*]` / `[providers.<provider-id>]`).
    #[serde(skip_serializing_if = "ProvidersConfig::is_default")]
    pub providers: ProvidersConfig,
    /// Tool permission rules (`[permissions]`): allow / ask / deny
    /// per tool, plus the path-confinement flag (on by default;
    /// `confine_paths = false` opts out).
    #[serde(default, skip_serializing_if = "PermissionsConfig::is_default")]
    pub permissions: crate::permissions::PermissionsConfig,
    /// Shell tool policy (`[shell]`).
    #[serde(default, skip_serializing_if = "ShellConfig::is_default")]
    pub shell: ShellConfig,
    /// Built-in tool settings (`[tools]`): renames, per-tool
    /// `enabled` / `description` overrides and limits.
    #[serde(default, skip_serializing_if = "ToolsConfig::is_default")]
    pub tools: ToolsConfig,
    /// Standing trust for project directories (`[trust]`), read from
    /// the user config and env only: a project's own `[trust]` table
    /// never applies.
    #[serde(default, skip_serializing_if = "TrustConfig::is_default")]
    pub trust: TrustConfig,
    /// The shared host (`[host]`), read from the user config and env
    /// only.
    #[serde(default, skip_serializing_if = "HostConfig::is_default")]
    pub host: HostConfig,
    /// How recorded sessions are filed (`[sessions]`), read from the user
    /// config.
    #[serde(default, skip_serializing_if = "SessionsConfig::is_default")]
    pub sessions: SessionsConfig,
    /// How the model lists stay current (`[models]`), read from the
    /// user config.
    #[serde(default, skip_serializing_if = "ModelsConfig::is_default")]
    pub models: ModelsConfig,
}

/// The longest a media tool call may take, matching the ceiling the
/// media tools enforce when they build their client.
const MAX_MEDIA_TIMEOUT_SECS: u64 = 3600;

/// The endpoint a media tool calls, using an `OpenAI`-compatible API.
///
/// The endpoint is either a provider kage already reaches, reused with
/// its base URL, key and headers (`provider`), or named outright
/// (`base_url`, with `api_key_env` and `headers`). `base_url` wins when
/// both are set. A project's `.kage/config.toml` never sets this table,
/// because it names where a key is sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaToolConfig {
    /// `false` removes the tool: the model never sees it.
    #[serde(
        default = "crate::tools_config::default_true",
        skip_serializing_if = "crate::tools_config::is_true"
    )]
    pub enabled: bool,
    /// Replaces the description the model reads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The provider whose base URL, key and headers the tool reuses:
    /// `openai`, an OpenAI-compatible provider kage ships, or a
    /// `[providers.custom.<id>]` of kind `openai`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// The endpoint's base URL, without the API route.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// The environment variable holding the key sent to `base_url`.
    /// Unset or empty, the key saved with `kage auth login <tool>` is
    /// sent instead, and with neither no key is sent.
    /// A variable named here with no saved key to fall back on leaves the
    /// tool out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Extra HTTP headers sent to `base_url`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// The model asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Seconds one call may take, the whole request included, from
    /// 1 to 3600. Defaults to 180.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

impl Default for MediaToolConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            description: None,
            provider: None,
            base_url: None,
            api_key_env: None,
            headers: BTreeMap::new(),
            model: None,
            timeout_secs: None,
        }
    }
}

impl MediaToolConfig {
    /// Whether the defaults are in effect, which leaves the tool
    /// unregistered.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Whether the table asks for the tool: set, and not
    /// `enabled = false`.
    #[must_use]
    pub fn is_wanted(&self) -> bool {
        self.enabled && !self.is_default()
    }

    /// Reject a `timeout_secs` outside the range a call accepts.
    ///
    /// # Errors
    ///
    /// A [`crate::error::Error`] naming `[tools.{name}] timeout_secs`.
    pub fn validate(&self, name: &str) -> Result<()> {
        if self
            .timeout_secs
            .is_some_and(|secs| !(1..=MAX_MEDIA_TIMEOUT_SECS).contains(&secs))
        {
            return Err(config_error(format!(
                "[tools.{name}] timeout_secs must be from 1 to {MAX_MEDIA_TIMEOUT_SECS}"
            )));
        }
        Ok(())
    }
}

/// The speech endpoint the `generate_speech` tool calls
/// (`[tools.generate_speech]`): the endpoint keys of
/// [`MediaToolConfig`] plus a default voice. Without an endpoint the
/// tool is not registered.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpeechToolConfig {
    /// The endpoint the tool calls, shared with the other media tools.
    #[serde(flatten)]
    pub endpoint: MediaToolConfig,
    /// The voice asked when a call names none, left out of the
    /// request when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,
}

impl SpeechToolConfig {
    /// Whether the defaults are in effect, which leaves the tool
    /// unregistered.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Whether the table asks for the tool: set, `voice` included, and
    /// not `enabled = false`.
    #[must_use]
    pub fn is_wanted(&self) -> bool {
        self.endpoint.enabled && !self.is_default()
    }
}

pub use crate::tools_config::{
    EditToolConfig, GrepToolConfig, ListingToolConfig, ReadToolConfig, SearchEngine,
    ShellToolConfig, ToolToggle, ToolsConfig, WebFetchToolConfig, WebSearchConfig,
};

/// The directory `$env_var` names, with quotes and padding stripped
/// ([`crate::fsutil::unquote_and_trim`], so a quoted or spaced value
/// still names the real directory). `None` when the variable is
/// unset, empty, or cleans to empty.
fn env_base_dir(env_var: &str) -> Option<PathBuf> {
    let value = std::env::var(env_var).ok()?;
    let cleaned = crate::fsutil::unquote_and_trim(&value);
    (!cleaned.is_empty()).then(|| PathBuf::from(cleaned))
}

/// The platform base directory for a config-tier path, without the
/// `XDG_*` override: `~/.config` on Unix, `%APPDATA%` (the Roaming
/// profile) on Windows. `None` only when the platform has no home.
fn platform_config_base() -> Option<PathBuf> {
    #[cfg(windows)]
    return dirs::config_dir();
    #[cfg(unix)]
    return dirs::home_dir().map(|home| home.join(".config"));
    #[cfg(not(any(windows, unix)))]
    None
}

/// The platform base directory for a state-tier path, without the
/// `XDG_*` override: `~/.local/state` on Unix, `%LOCALAPPDATA%` on
/// Windows (which has no state directory of its own). `None` only
/// when the platform has no home.
fn platform_state_base() -> Option<PathBuf> {
    #[cfg(windows)]
    return dirs::data_local_dir();
    #[cfg(unix)]
    return dirs::home_dir().map(|home| home.join(".local").join("state"));
    #[cfg(not(any(windows, unix)))]
    None
}

impl Config {
    /// Path to the user config file: `$XDG_CONFIG_HOME/kage/config.toml`
    /// when `XDG_CONFIG_HOME` is set, else the platform directory
    /// (`~/.config/kage/config.toml` on Unix, `%APPDATA%\kage\config.toml`
    /// on Windows). `None` only when there is no home directory.
    #[must_use]
    pub fn default_path() -> Option<PathBuf> {
        let base = match env_base_dir("XDG_CONFIG_HOME") {
            Some(base) => base,
            None => platform_config_base()?,
        };
        Some(base.join("kage").join("config.toml"))
    }

    /// Check the tables a load must refuse: permission rules, shell
    /// policy, tool settings, trust, host, model costs, and the loop
    /// compaction threshold. [`Self::load`], [`Self::load_default`] and
    /// [`Self::load_layered`] run this already, so broken rules stop the
    /// process at startup instead of failing open at call time.
    /// Repair-capable callers load with the `*_raw` loaders.
    ///
    /// # Errors
    ///
    /// A [`crate::error::Error`] describing the first broken rule.
    pub fn validate(&self) -> Result<()> {
        self.permissions.validate()?;
        self.shell.validate()?;
        self.tools.validate()?;
        self.trust.validate()?;
        self.host.validate()?;
        if !(0.0..=1.0).contains(&self.loop_settings.compaction_threshold) {
            return Err(config_error(format!(
                "[loop] compaction_threshold must be from 0.0 to 1.0, got {}",
                self.loop_settings.compaction_threshold
            )));
        }
        self.models.validate()
    }

    /// Load configuration from `path`, merging with defaults and env overrides.
    ///
    /// A missing file is not an error: defaults plus env are returned.
    /// The permission and shell tables are validated (see
    /// [`Self::validate`]); repair callers use [`Self::load_raw`].
    pub fn load(path: &Path) -> Result<Self> {
        let cfg = Self::load_raw(path)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Load configuration from `path` like [`Self::load`], but without
    /// validating the permission and shell tables. Repair-capable
    /// callers (doctor, config editing) use this so a broken config
    /// stays loadable and fixable.
    pub fn load_raw(path: &Path) -> Result<Self> {
        Ok(Figment::new()
            .merge(Serialized::defaults(Self::default()))
            .merge(Toml::file(path))
            .merge(Env::prefixed("KAGE_").split("__"))
            .extract()?)
    }

    /// Load configuration from [`Self::default_path`], or pure defaults plus
    /// env if no home directory is available. Validates like [`Self::load`].
    pub fn load_default() -> Result<Self> {
        let cfg = Self::load_default_raw()?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// [`Self::load_default`] without validation, for repair callers.
    pub fn load_default_raw() -> Result<Self> {
        match Self::default_path() {
            Some(p) => Self::load_raw(&p),
            None => Ok(Figment::new()
                .merge(Serialized::defaults(Self::default()))
                .merge(Env::prefixed("KAGE_").split("__"))
                .extract()?),
        }
    }

    /// Path to the project-local config inside `workdir`:
    /// `<workdir>/.kage/config.toml`.
    #[must_use]
    pub fn project_path(workdir: &Path) -> PathBuf {
        workdir.join(".kage").join("config.toml")
    }

    /// Directory for kage's mutable state: `$XDG_STATE_HOME/kage`
    /// when `XDG_STATE_HOME` is set, else the platform directory
    /// (`~/.local/state/kage` on Unix, `%LOCALAPPDATA%\kage` on
    /// Windows). `None` only when there is no home directory.
    #[must_use]
    pub fn state_dir() -> Option<PathBuf> {
        let base = match env_base_dir("XDG_STATE_HOME") {
            Some(base) => base,
            None => platform_state_base()?,
        };
        Some(base.join("kage"))
    }

    /// Load layered configuration: defaults < user file < project file < env.
    ///
    /// The project file is `<workdir>/.kage/config.toml`. Either file may be
    /// absent; only the layers that exist contribute. Env overrides win
    /// over both files just like in [`Self::load`], and the result is
    /// validated like [`Self::load`]; repair callers use
    /// [`Self::load_layered_raw`].
    ///
    /// The project file passes only its safe keys while the project
    /// is untrusted (see [`crate::trust`]): `ui`, `keybindings`,
    /// `[loop]`, `[agents]`, `provider.default_model` and
    /// `plugins.disabled`. Everything else in it waits for trust,
    /// except what the user config's `[trust]` table already trusts
    /// by path. The project file's `providers`, `acp`, `trust`, `host`,
    /// `plugins.registry` and the media tables `tools.generate_image`,
    /// `tools.edit_image`, `tools.generate_speech` and
    /// `tools.generate_music` never apply: those are only read from
    /// the user config.
    /// `plugins.disabled` is the union of the user's list and the
    /// winning layer's, so a project can disable a plugin but never
    /// enable one the user disabled.
    pub fn load_layered(workdir: &Path) -> Result<Self> {
        let cfg = Self::load_layered_raw(workdir)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// [`Self::load_layered`] without validation, for repair callers.
    pub fn load_layered_raw(workdir: &Path) -> Result<Self> {
        Self::load_layered_with_env(workdir, true)
    }

    /// [`Self::load_layered_raw`], with the process environment layer
    /// merged only when `env` says so.
    fn load_layered_with_env(workdir: &Path, env: bool) -> Result<Self> {
        let mut figment = Figment::new().merge(Serialized::defaults(Self::default()));
        if let Some(user) = Self::default_path() {
            figment = figment.merge(Toml::file(user));
        }
        if let Some(filtered) = crate::trust::filtered_project(workdir) {
            figment = figment.merge(Toml::string(&filtered));
        }
        if env {
            figment = figment.merge(Env::prefixed("KAGE_").split("__"));
        }
        let mut cfg: Self = figment.extract()?;
        // A later layer replaces an array, so a project's `disabled`
        // would otherwise re-enable what the user turned off.
        if let Some(user) = Self::default_path() {
            let user_disabled: Vec<String> = Figment::from(Toml::file(user))
                .extract_inner("plugins.disabled")
                .unwrap_or_default();
            for name in user_disabled {
                if !cfg.plugins.disabled.contains(&name) {
                    cfg.plugins.disabled.push(name);
                }
            }
        }
        Ok(cfg)
    }

    /// Whether this process's `KAGE_*` environment variables change the
    /// layered configuration of `workdir`: the config the user file,
    /// the project file and the environment produce differs from the
    /// one the files alone produce. A variable that names no
    /// configuration key, such as `KAGE_STANDALONE` or
    /// `KAGE_HOST_IDLE_SECS`, extracts to nothing and does not count;
    /// neither does one whose value the other layers already produce.
    /// An extraction that fails with the environment, or without it,
    /// counts too: a value may break the extract, or repair a file the
    /// layers alone cannot extract, and a process carrying either must
    /// not silently run without it.
    ///
    /// The answer says nothing about a host's own environment: a
    /// process whose overrides the host happens to share still falls
    /// back, which is the conservative side.
    #[must_use]
    pub fn env_overrides_active(workdir: &Path) -> bool {
        match (
            Self::load_layered_with_env(workdir, true),
            Self::load_layered_with_env(workdir, false),
        ) {
            (Ok(with), Ok(without)) => with != without,
            // An env value may break extraction, or repair a file the
            // layers alone cannot extract. Either way the process
            // carries configuration the files do not pin down.
            _ => true,
        }
    }

    /// Set each `(key path, value)` pair in the TOML file at `path`,
    /// in place. A key path is the list of table names ending in the
    /// key, such as `["ui", "theme"]`.
    ///
    /// Only the named keys change: comments, formatting, key order and
    /// every other key and table stay as written. Missing tables are
    /// created, and a missing file (and its parent directory) is
    /// created holding just these keys.
    ///
    /// The write is atomic and runs under the lock shared with every
    /// other writer of the same config: the TOML is rendered to a
    /// sibling temp file and renamed over `path`, so an interrupted
    /// save never truncates an existing config, and a concurrent edit
    /// of another key is not lost. An empty key path is an error.
    ///
    /// # Errors
    ///
    /// An edit carries an empty key path, the file cannot be read,
    /// parsed or written, or a table on a key path is already set to
    /// a value that is not a table.
    pub fn save_keys(path: &Path, edits: &[(Vec<&str>, OptionValue)]) -> Result<()> {
        crate::config_edit::update(path, |text| {
            let mut doc = text
                .parse::<toml_edit::DocumentMut>()
                .map_err(|e| crate::error::Error::ConfigWrite(e.to_string()))?;
            for (keys, value) in edits {
                set_key(doc.as_table_mut(), keys, value)?;
            }
            Ok((doc.to_string(), ()))
        })
    }
}

/// Set `keys` to `value` under `root`, creating missing tables. An
/// existing value keeps its surrounding whitespace and trailing
/// comment.
fn set_key(root: &mut toml_edit::Table, keys: &[&str], value: &OptionValue) -> Result<()> {
    use toml_edit::{InlineTable, Item, Table, TableLike, Value};

    let Some((last, parents)) = keys.split_last() else {
        return Err(crate::error::Error::ConfigWrite(
            "empty key path".to_owned(),
        ));
    };
    let mut table: &mut dyn TableLike = root;
    let mut inline = false;
    for (depth, key) in parents.iter().enumerate() {
        let dotted = table.is_dotted();
        let item = table.entry(key).or_insert_with(|| {
            if inline {
                Item::Value(Value::InlineTable(InlineTable::new()))
            } else {
                let mut new = Table::new();
                new.set_implicit(true);
                new.set_dotted(dotted);
                Item::Table(new)
            }
        });
        inline = item.is_inline_table();
        table = item.as_table_like_mut().ok_or_else(|| {
            crate::error::Error::ConfigWrite(format!(
                "`{}` is not a table",
                parents[..=depth].join(".")
            ))
        })?;
    }
    let mut new = match value {
        OptionValue::Bool(b) => Value::from(*b),
        OptionValue::Int(n) => Value::from(*n),
        OptionValue::Float(x) => Value::from(*x),
        OptionValue::Str(s) => Value::from(s.as_str()),
    };
    match table.get_mut(last) {
        Some(Item::Value(old)) => {
            *new.decor_mut() = old.decor().clone();
            *old = new;
        }
        _ => {
            table.insert(last, Item::Value(new));
        }
    }
    Ok(())
}

/// Agent-loop tuning persisted under `[loop]`. Mirrors the subset of
/// `kage-loop`'s `LoopConfig` the user is allowed to set from config /
/// the settings dialog; the host maps it onto the real loop config at
/// startup.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LoopSettings {
    /// Trigger automatic compaction once estimated token usage reaches this
    /// fraction of the model's context window. Must be in `[0.0, 1.0]`.
    /// The reply reserve can trigger compaction earlier. `0` disables all
    /// automatic compaction, including the reserve trigger.
    pub compaction_threshold: f32,
    /// Reply tokens to keep free before automatic compaction, capped by
    /// the model's output limit plus a 2% context margin and half the window.
    /// Defaults to 50,000. `0` disables only the reserve trigger, leaving
    /// the fraction threshold active. Does not change request output limits.
    pub compaction_reserve_tokens: u32,
    /// How many times to re-issue a turn whose provider request failed
    /// transiently before giving up. `0` disables auto-retry.
    pub max_provider_retries: u32,
}

impl Default for LoopSettings {
    fn default() -> Self {
        Self {
            compaction_threshold: 0.8,
            compaction_reserve_tokens: 50_000,
            max_provider_retries: 4,
        }
    }
}

/// Subagent limits persisted under `[agents]`. The option registry
/// validates the ranges (`agent_max_depth`, `agent_max_running`,
/// `swarm_max_items`, `swarm_timeout_ms`, `agent_model`,
/// `agent_thinking`, `agent_max_turns`, `agent_timeout`, `agent_budget`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentsConfig {
    /// How deep agents may nest. 0 turns the `agent` tool off, and 1
    /// lets only the main session start agents.
    pub max_depth: u8,
    /// How many agents run at once across the engine. Further agents
    /// wait until one finishes.
    pub max_running: u32,
    /// Most items one `swarm` call may run, one child agent per item.
    pub swarm_max_items: u32,
    /// Milliseconds one swarm child may run, from its run start.
    pub swarm_timeout_ms: u64,
    /// Model agents run when neither the call nor the definition names
    /// one, as `provider/model`. `inherit` uses the parent's model.
    pub model: String,
    /// Thinking level agents run with when neither the call nor the
    /// definition names one. `inherit` uses the parent's level.
    pub thinking: String,
    /// Turns one agent run may take. 0 means no limit.
    pub max_turns: u32,
    /// Seconds one agent run may take. 0 means no limit.
    pub timeout: u32,
    /// Tokens all agents of a session may use between two user
    /// prompts. 0 means no limit.
    pub budget: u64,
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            max_depth: 1,
            max_running: 4,
            swarm_max_items: 32,
            swarm_timeout_ms: 7_200_000,
            model: "inherit".to_owned(),
            thinking: "inherit".to_owned(),
            max_turns: 0,
            timeout: 0,
            budget: 0,
        }
    }
}

/// LLM provider configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    /// Model identifier in `provider/model` form.
    pub default_model: String,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            default_model: "anthropic/claude-sonnet-4-6".into(),
        }
    }
}

/// Custom providers and overrides for registered providers, loaded from
/// the `[providers]` section.
///
/// Two shapes share the section:
///
/// * `[providers.custom.<id>]` defines a brand-new provider with its own
///   id, base URL, and model list.
/// * `[providers.<registered-id>]` overrides settings of a provider kage
///   registers itself (base URL, key variable, extra headers, models).
///
/// The named `custom` field holds the first shape; every other key is
/// flattened into `overrides`, keyed by provider id.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProvidersConfig {
    /// Providers defined in this config file, keyed by their id.
    pub custom: BTreeMap<String, CustomProviderConfig>,
    /// Overrides for providers kage registers itself, keyed by provider
    /// id (`[providers.deepseek]`).
    #[serde(flatten)]
    pub overrides: BTreeMap<String, BuiltinProviderOverride>,
}

impl ProvidersConfig {
    /// True when nothing is configured, so serializing skips the section.
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.custom.is_empty() && self.overrides.is_empty()
    }

    /// Check the cross-references serde cannot express. `builtin_ids`
    /// lists the provider ids kage always registers (including `acp`);
    /// a custom provider must not shadow one. `overridable_ids` lists
    /// the ids a `[providers.<id>]` override may target: the built-in
    /// HTTP providers and the OpenAI-compatible ones, but not `acp`.
    ///
    /// Structural problems (missing `base_url`) are already load
    /// errors; an omitted model list loads as empty and fails here
    /// instead, so `kage models fetch` can still probe the endpoint.
    /// This catches the semantic ones so `kage` refuses to start on a
    /// config it would silently ignore.
    pub fn validate(&self, builtin_ids: &[&str], overridable_ids: &[&str]) -> Result<()> {
        for (id, cfg) in &self.custom {
            if id.is_empty()
                || !id
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            {
                return Err(config_error(format!(
                    "[providers.custom.{id}] id must be non-empty lowercase letters, digits, or dashes"
                )));
            }
            if builtin_ids.contains(&id.as_str()) {
                return Err(config_error(format!(
                    "[providers.custom.{id}] id conflicts with registered provider `{id}`; use [providers.{id}] to override it instead"
                )));
            }
            if cfg.models.is_empty() && cfg.models_url.is_none() {
                return Err(config_error(format!(
                    "[providers.custom.{id}] must declare at least one [[providers.custom.{id}.models]] entry, or a models_url to list them from"
                )));
            }
            validate_model_costs(&format!("providers.custom.{id}"), &cfg.models)?;
        }
        for (id, cfg) in &self.overrides {
            if !overridable_ids.contains(&id.as_str()) {
                return Err(config_error(format!(
                    "[providers.{id}] does not name a provider that can be overridden"
                )));
            }
            validate_model_costs(&format!("providers.{id}"), &cfg.models)?;
        }
        Ok(())
    }
}

fn validate_model_costs(section: &str, models: &[CustomProviderModel]) -> Result<()> {
    for model in models {
        let Some(cost) = model.cost else { continue };
        let prices = [
            ("input", Some(cost.input)),
            ("output", Some(cost.output)),
            ("cache_read", cost.cache_read),
            ("cache_write", cost.cache_write),
        ];
        for (key, price) in prices {
            if let Some(price) = price
                && !(price.is_finite() && price >= 0.0)
            {
                return Err(config_error(format!(
                    "[{section}] model `{}` has cost.{key} = {price}; prices must be finite and not negative",
                    model.id
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn config_error(message: String) -> crate::error::Error {
    crate::error::Error::Config(Box::new(figment::Error::from(message)))
}

/// Which wire protocol a custom provider speaks.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CustomProviderKind {
    /// OpenAI-compatible `POST {base_url}/chat/completions`.
    #[default]
    OpenAi,
    /// Anthropic Messages `POST {base_url}/v1/messages`.
    Anthropic,
    /// Gemini `POST {base_url}/v1beta/models/<model>:streamGenerateContent`.
    Gemini,
}

/// One custom provider definition (`[providers.custom.<id>]`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors independent flags of a config table"
)]
pub struct CustomProviderConfig {
    /// Which wire protocol the endpoint speaks. Defaults to `openai`.
    #[serde(default)]
    pub kind: CustomProviderKind,
    /// Endpoint base URL, without the protocol-specific path.
    pub base_url: String,
    /// Name shown in the model picker. Defaults to the provider id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Environment variable holding the API key. Defaults to
    /// `<ID>_API_KEY` uppercased; set it to `""` for endpoints that
    /// need no auth. As everywhere else, a set environment variable
    /// wins over a key stored via `kage auth login`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Where the provider's model list is read from, when the endpoint's
    /// own list will not do: a models.dev-style directory document, for
    /// instance. A key and headers are only sent when it shares the base
    /// URL's host and port. With it set, kage keeps the list in its cache
    /// and refreshes it like the model catalog; `models` then only
    /// overrides what the list says (see
    /// [`CustomProviderConfig::models_over`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_url: Option<String>,
    /// Extra HTTP headers sent on every request, e.g. `Authorization`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Models this provider serves. Optional: a stanza without models
    /// declares the provider and lists nothing yet, ready for
    /// `kage models fetch <id>` to show what the endpoint serves.
    /// Selecting a model on a provider that lists none fails.
    #[serde(default)]
    pub models: Vec<CustomProviderModel>,
    /// Whether the endpoint accepts tool definitions. Defaults to true.
    #[serde(default = "default_true")]
    pub tool_use: bool,
    /// Whether the endpoint preserves thinking blocks across turns.
    /// Defaults to false.
    #[serde(default)]
    pub thinking: bool,
    /// Whether the endpoint supports prompt caching. Defaults to false.
    #[serde(default)]
    pub caching: bool,
    /// Whether an `anthropic` endpoint counts cached tokens inside
    /// `input_tokens`, as some gateways do. Set it when the context
    /// gauge reads about double. Defaults to false.
    #[serde(default)]
    pub input_includes_cache: bool,
}

impl CustomProviderConfig {
    /// The models of this provider given `listed`, the list its
    /// `models_url` serves: every listed model with the `models` entry
    /// of the same id merged over it, then the entries the list lacks.
    /// Without a `models_url`, `models` alone.
    #[must_use]
    pub fn models_over(&self, listed: &[CustomProviderModel]) -> Vec<CustomProviderModel> {
        if self.models_url.is_none() {
            return self.models.clone();
        }
        let mut models: Vec<CustomProviderModel> = listed
            .iter()
            .map(|model| {
                self.models
                    .iter()
                    .find(|mine| mine.id == model.id)
                    .map_or_else(|| model.clone(), |mine| mine.merged_over(model))
            })
            .collect();
        models.extend(
            self.models
                .iter()
                .filter(|mine| listed.iter().all(|model| model.id != mine.id))
                .cloned(),
        );
        models
    }

    /// The environment variable holding this provider's API key:
    /// `api_key_env` when set, else `<ID>_API_KEY` uppercased. Empty
    /// means the endpoint needs no key.
    #[must_use]
    pub fn key_env(&self, id: &str) -> String {
        self.api_key_env
            .clone()
            .unwrap_or_else(|| format!("{}_API_KEY", id.to_uppercase()))
    }
}

fn default_true() -> bool {
    true
}

/// A custom provider model (`[[providers.custom.<id>.models]]`) or a
/// built-in model override (`[[providers.<id>.models]]`).
///
/// For overrides, fields left unset or empty keep the existing model's
/// values. Standalone custom models use the defaults described below.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CustomProviderModel {
    /// Model id sent to the endpoint; addressable from kage as
    /// `<provider-id>:<this id>`.
    pub id: String,
    /// Display name shown in the picker. Empty inherits for overrides
    /// and shows the id for standalone models.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Context window in tokens, when known. Surfaces to the modeline
    /// like a catalog entry's context. Built-in overrides also replace
    /// any separate prompt input limit with this window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u64>,
    /// Maximum output tokens per turn, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output: Option<u32>,
    /// Whether the model thinks. Unset inherits for overrides. For
    /// standalone models, thinking is unknown: explicit levels are sent
    /// as chosen and the automatic default sends nothing. `true` offers
    /// every level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    /// Effort values the model accepts (`none`, `minimal`, `low`,
    /// `medium`, `high`, `xhigh`, `max`, `ultra`). Implies `reasoning = true`
    /// and limits the levels to these.
    #[serde(default, skip_serializing_if = "Efforts::is_empty")]
    pub efforts: Efforts,
    /// Modalities the model accepts (`text`, `image`, `pdf`, `audio`,
    /// `video`). Empty when unknown.
    #[serde(default, skip_serializing_if = "Modalities::is_empty")]
    pub input: Modalities,
    /// Modalities the model produces (`text`, `image`, `audio`,
    /// `video`). Empty when unknown, which is read as text only.
    #[serde(default, skip_serializing_if = "Modalities::is_empty")]
    pub produces: Modalities,
    /// Assistant message field (`reasoning_content` or
    /// `reasoning_details`) an OpenAI-compatible model reads its
    /// reasoning back from during a tool loop. Unset inherits for
    /// overrides; standalone models follow the streamed reasoning field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interleaved: Option<ReasoningField>,
    /// Per-million-token prices in USD (`input`, `output`, and the
    /// optional `cache_read` and `cache_write`). Unset inherits for
    /// overrides and is unknown for standalone models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<ModelCost>,
}

impl CustomProviderModel {
    /// This entry laid over `listed`, the model of the same id the
    /// provider's `models_url` or built-in catalog lists: each field this
    /// entry sets wins, and each it leaves unset keeps the listed value.
    #[must_use]
    pub fn merged_over(&self, listed: &Self) -> Self {
        let or = |mine: Modalities, theirs: Modalities| if mine.is_empty() { theirs } else { mine };
        Self {
            id: self.id.clone(),
            name: if self.name.is_empty() {
                listed.name.clone()
            } else {
                self.name.clone()
            },
            context: self.context.or(listed.context),
            max_output: self.max_output.or(listed.max_output),
            // Efforts of its own mean the model thinks, whatever the
            // list said.
            reasoning: self.reasoning.or(if self.efforts.is_empty() {
                listed.reasoning
            } else {
                None
            }),
            efforts: if self.efforts.is_empty() {
                listed.efforts
            } else {
                self.efforts
            },
            input: or(self.input, listed.input),
            produces: or(self.produces, listed.produces),
            interleaved: self.interleaved.or(listed.interleaved),
            cost: self.cost.or(listed.cost),
        }
    }

    /// The name the picker shows: the display name, or the id without
    /// one.
    #[must_use]
    pub fn label(&self) -> &str {
        if self.name.is_empty() {
            &self.id
        } else {
            &self.name
        }
    }

    /// The thinking settings `reasoning` and `efforts` declare.
    #[must_use]
    pub fn reasoning(&self) -> Reasoning {
        match (self.reasoning, self.efforts.is_empty()) {
            (Some(false), _) => Reasoning::None,
            (_, false) => Reasoning::Effort {
                efforts: self.efforts,
                toggle: false,
            },
            (Some(true), true) => Reasoning::Budget {
                min: 0,
                max: None,
                toggle: true,
            },
            (None, true) => Reasoning::Unknown,
        }
    }
}

/// Settings overriding a provider kage registers itself
/// (`[providers.<id>]`). Fields left out keep the built-in value.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BuiltinProviderOverride {
    /// Replace the provider's default base URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Replace the environment variable the API key is read from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Extra HTTP headers sent on every request to this provider.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Model overrides (`[[providers.<id>.models]]`), matched by id.
    /// Fields left unset or empty keep the catalog or backend values.
    /// Entries absent from that list add models.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<CustomProviderModel>,
    /// `openai` only: offer `OpenAI`'s hosted image tool to
    /// every model, so a model can answer with images. The tool runs at
    /// `OpenAI` and is billed on its own, so it is off unless set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub image_generation: bool,
}

/// User interface configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// Theme name (loaded from bundled themes or
    /// `~/.config/kage/themes/<name>.toml`).
    pub theme: String,
    /// The theme `default` (and a client's System choice) picks on a
    /// dark background. Unset means `kage-shadow`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme_dark: Option<String>,
    /// The theme `default` (and a client's System choice) picks on a
    /// light background. Unset means `kage-dawn`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme_light: Option<String>,
    /// Whether mouse events are captured by the TUI.
    pub mouse: bool,
    /// Prompt-input editing model.
    pub editor: EditorMode,
    /// Minimum content rows the input card holds (before chrome).
    /// Clamped to a sane floor of 1.
    pub input_min_lines: u16,
    /// Maximum content rows the input card grows to before it stops
    /// growing and scrolls internally. Lets a user enlarge the
    /// composing area; clamped to a sane ceiling.
    pub input_max_lines: u16,
    /// Default thinking level for new sessions: one of the
    /// `ThinkingLevel` ladder strings (`off`, `minimal`, `low`,
    /// `medium`, `high`, `xhigh`, `max`, `ultra`). Unset means automatic: high, or the
    /// nearest level the model accepts. Parsed and seeded at session
    /// start; the Shift+Tab cycle still overrides it per session. Kept
    /// as a raw string so the option registry can validate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    /// What prints to the terminal after exit: `full` for the whole
    /// transcript, `last` for the last prompt and what followed, or
    /// `none` for only the session path and a resume hint. Validated by
    /// the option registry, which keeps the default for any other value.
    pub transcript_on_exit: String,
    /// Corner for floating notifications: `top-left`, `top-right`,
    /// `bottom-left`, or `bottom-right` (the default). Kept as a raw
    /// string so the option registry can report invalid values and
    /// fall back to the default without rejecting the configuration.
    pub toast_position: String,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: "default".into(),
            theme_dark: None,
            theme_light: None,
            mouse: true,
            editor: EditorMode::default(),
            input_min_lines: 1,
            input_max_lines: 8,
            thinking_level: None,
            transcript_on_exit: "full".into(),
            toast_position: "bottom-right".into(),
        }
    }
}

/// How the prompt input behaves.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EditorMode {
    /// Modal editing in the vim style: a normal mode, an insert
    /// mode, and a visual mode, with motions, operators, and
    /// registers. Opt in with `editor = "vim"`.
    Vim,
    /// Always-editable, non-modal editing. Readline / Emacs keys do
    /// all editing (`Ctrl+A`/`E`/`W`/`U`/`K`/`Y`, `Ctrl+/`,
    /// `Alt+B`/`F`); `Esc` cancels the in-flight turn; the buffer
    /// scrolls with `PageUp` / `PageDown` and the mouse. No modal
    /// states. The default.
    #[default]
    Modeless,
}

/// Plugin loader configuration.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginsConfig {
    /// Override the default plugin directory `~/.config/kage/plugins/`.
    /// `~` expands to the home directory; relative paths resolve
    /// against the kage config directory.
    pub dir: Option<PathBuf>,
    /// Plugins that do not load, by name. A project config can add to
    /// the user's list but never shorten it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub disabled: Vec<String>,
    /// Deprecated allowlist: when non-empty, only the plugins it names
    /// load. Superseded by [`Self::disabled`]; still honored so older
    /// configs keep working, and dropped by the first toggle that
    /// writes `disabled`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub enabled: Vec<String>,
    /// The index URL of the plugin registry `kage plugin` installs from.
    /// Unset means kura, kage's own. Read from the user config only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registry: Option<String>,
    /// Per-plugin elevated capability grants, keyed by plugin file
    /// stem (`[plugins.capabilities] my-plugin = ["session_write"]`).
    /// Plugins get only the sandboxed base surface by default; a
    /// capability listed here is exposed solely to the named plugin,
    /// and only after that plugin requests it via
    /// `kage.request_capabilities`. Unknown capability names are a
    /// hard error at startup, not silently ignored.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub capabilities: BTreeMap<String, Vec<String>>,
    /// Per-plugin settings, keyed by plugin file stem
    /// (`[plugins.config.my-plugin] key = "value"`). The named plugin
    /// reads its own slice via `kage.plugin_config()`; a plugin sees
    /// only its own entry, never another's. Arbitrary nested tables are
    /// allowed.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub config: BTreeMap<String, serde_json::Value>,
}

impl PluginsConfig {
    /// Whether the plugin `name` loads under these lists.
    #[must_use]
    pub fn loads(&self, name: &str) -> bool {
        plugin_loads(&self.enabled, &self.disabled, name)
    }
}

/// Whether plugin `name` loads: it is not `disabled`, and the
/// deprecated `enabled` allowlist is empty or names it.
#[must_use]
pub fn plugin_loads(enabled: &[String], disabled: &[String], name: &str) -> bool {
    !disabled.iter().any(|entry| entry == name)
        && (enabled.is_empty() || enabled.iter().any(|entry| entry == name))
}

/// The environment variable names the shell tool hides unless
/// `[shell] scrub_env` says otherwise.
const DEFAULT_SCRUB_ENV: [&str; 4] = ["*_KEY", "*_TOKEN", "*_SECRET", "*_PASSWORD"];

fn default_scrub_env() -> Vec<String> {
    DEFAULT_SCRUB_ENV
        .iter()
        .map(|pattern| (*pattern).to_owned())
        .collect()
}

fn scrub_env_is_default(value: &[String]) -> bool {
    value.iter().map(String::as_str).eq(DEFAULT_SCRUB_ENV)
}

/// The `[shell]` table: shell tool policy.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShellConfig {
    /// Program the shell tool runs commands with (`bash`, `fish`, an
    /// absolute path, ...). Defaults to `bash`. Known Windows shells get
    /// their own command flag; every other program is driven with `-c`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    /// Glob patterns of environment variable names the shell tool strips
    /// from its child's environment. Matched case-sensitively against the
    /// whole name, so `*_TOKEN` covers `GITHUB_TOKEN` and `PATH` names one
    /// variable exactly. Defaults to `*_KEY`, `*_TOKEN`, `*_SECRET` and
    /// `*_PASSWORD`; an explicit empty list leaves the environment
    /// untouched.
    #[serde(skip_serializing_if = "scrub_env_is_default")]
    pub scrub_env: Vec<String>,
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            program: None,
            scrub_env: default_scrub_env(),
        }
    }
}

impl ShellConfig {
    /// Whether nothing is configured.
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.program.is_none() && scrub_env_is_default(&self.scrub_env)
    }

    /// Reject patterns that could never match: they are empty or do not
    /// compile as globs, which would silently disable a rule the user
    /// wrote.
    pub fn validate(&self) -> Result<()> {
        if self.program.as_ref().is_some_and(String::is_empty) {
            return Err(config_error("[shell] program must not be empty".to_owned()));
        }
        for pattern in &self.scrub_env {
            if pattern.is_empty() {
                return Err(config_error(
                    "[shell] scrub_env patterns must be non-empty".to_owned(),
                ));
            }
            if let Err(e) = globset::Glob::new(pattern) {
                return Err(config_error(format!(
                    "[shell] scrub_env pattern `{pattern}` does not compile: {e}"
                )));
            }
        }
        Ok(())
    }
}

/// One part of a project that `[trust] parts` can trust on its own.
/// The set is closed: a project key kage does not know about is
/// covered only by full `paths` trust or a stored `kage trust`
/// record, never by a part.
#[derive(Clone, Copy, Debug, Ord, PartialEq, Eq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrustPart {
    /// The project's AGENTS.md instruction files.
    Instructions,
    /// The project's agent definitions in `.kage/agents` and
    /// `.agents/agents`.
    Agents,
    /// The project's skills in `.kage/skills` and `.agents/skills`.
    Skills,
    /// The project's `[mcp]` table.
    Mcp,
    /// The project's `[permissions]` table.
    Permissions,
    /// The project's `[tools]` table.
    Tools,
    /// The project's `[shell]` table.
    Shell,
    /// The gated keys of the project's `[plugins]` table
    /// (`capabilities`, `dir`, `enabled`).
    Plugins,
}

impl TrustPart {
    /// The name as written in `[trust] parts`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Instructions => "instructions",
            Self::Agents => "agents",
            Self::Skills => "skills",
            Self::Mcp => "mcp",
            Self::Permissions => "permissions",
            Self::Tools => "tools",
            Self::Shell => "shell",
            Self::Plugins => "plugins",
        }
    }
}

/// How recorded sessions are filed under the sessions directory
/// (`[sessions]`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionsConfig {
    /// What each session's project directory is named for.
    pub group: SessionGrouping,
}

impl SessionsConfig {
    /// Whether nothing is configured, so serializing skips the table.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The longest `[models] refresh_interval_hours` may be: a year.
pub const MAX_REFRESH_INTERVAL_HOURS: u64 = 24 * 366;

/// How the model lists stay current (`[models]`): the curated catalog,
/// the `ChatGPT` plan's list when signed in, and the lists of custom
/// providers that name a `models_url`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelsConfig {
    /// Whether kage refreshes the model lists on its own while it runs.
    /// `kage models refresh` works either way.
    pub auto_refresh: bool,
    /// Hours between checks for newer model lists.
    pub refresh_interval_hours: u64,
}

impl Default for ModelsConfig {
    fn default() -> Self {
        Self {
            auto_refresh: true,
            refresh_interval_hours: 24,
        }
    }
}

impl ModelsConfig {
    /// Whether nothing is configured, so serializing skips the table.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Refuses an interval of zero, which would check without pause, or
    /// past [`MAX_REFRESH_INTERVAL_HOURS`]; `auto_refresh = false` is how
    /// to never check.
    ///
    /// # Errors
    ///
    /// When `refresh_interval_hours` is out of that range.
    pub fn validate(&self) -> Result<()> {
        if !(1..=MAX_REFRESH_INTERVAL_HOURS).contains(&self.refresh_interval_hours) {
            return Err(config_error(format!(
                "[models] refresh_interval_hours must be from 1 to {MAX_REFRESH_INTERVAL_HOURS}; set auto_refresh = false to never refresh"
            )));
        }
        Ok(())
    }
}

/// What a session's project directory groups by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionGrouping {
    /// The repository the working directory sits in, so a session
    /// started in a subdirectory or a worktree groups with its project.
    /// Outside any repository, the working directory itself.
    #[default]
    Repo,
    /// The working directory.
    Cwd,
}

/// The shared host every `kage rpc` connects to (`[host]`). Only the user
/// config sets it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostConfig {
    /// Whether `kage rpc` connects to the shared host. With `false`, every
    /// `kage rpc` runs a private engine.
    pub share: bool,
    /// Seconds the host waits with no clients and no work before it
    /// exits.
    pub idle_timeout_secs: u64,
    /// Whether the host also serves the web endpoint that `kage serve`
    /// runs, with the same token.
    pub web: bool,
    /// TCP port the web endpoint binds when [`HostConfig::web`] is on.
    pub port: u16,
    /// Address the web endpoint binds when [`HostConfig::web`] is on.
    /// Anything but a loopback address serves the token to other
    /// machines.
    pub bind: String,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            share: true,
            idle_timeout_secs: 600,
            web: false,
            port: 7433,
            bind: "127.0.0.1".to_owned(),
        }
    }
}

impl HostConfig {
    /// Whether nothing is configured, so serializing skips the table.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Refuses an idle timeout of zero, which would stop the host before
    /// a client could connect, and an empty bind address.
    ///
    /// # Errors
    ///
    /// When `idle_timeout_secs` is zero or `bind` is empty.
    pub fn validate(&self) -> Result<()> {
        if self.idle_timeout_secs == 0 {
            return Err(config_error(
                "[host] idle_timeout_secs must be at least 1".to_owned(),
            ));
        }
        if self.bind.is_empty() {
            return Err(config_error(
                "[host] bind must name an address, or be left unset for 127.0.0.1".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Standing trust for project directories from the user-level
/// `[trust]` table. It is the user's own trust, so it never expires
/// when a project's files change, unlike a stored `kage trust`
/// record. See `crate::trust` for how entries match a project.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrustConfig {
    /// Directories whose projects are fully trusted, `~` expanding to
    /// the home directory: a project at or under a listed path loads
    /// every gated part without a prompt, so `"~"` or `"/"` trusts
    /// every project.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<PathBuf>,
    /// Directories trusted only for the named parts, keyed by
    /// directory: `"~/work/client" = ["instructions", "skills"]`.
    /// Every other part of a project at or under the key still prompts
    /// as usual. The key `"/"` trusts the listed parts for every
    /// project.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub parts: BTreeMap<String, Vec<TrustPart>>,
}

impl TrustConfig {
    /// Whether nothing is configured, so serializing skips the table.
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.paths.is_empty() && self.parts.is_empty()
    }

    /// Reject entries that do not name an absolute path. A relative
    /// entry would resolve against whatever directory kage was
    /// started in, which for the trust check is always the project
    /// itself, so `"."` would quietly trust every project.
    ///
    /// # Errors
    ///
    /// A [`crate::error::Error`] naming the first relative entry.
    pub fn validate(&self) -> Result<()> {
        for entry in &self.paths {
            if !crate::fsutil::expand_tilde(entry).has_root() {
                return Err(config_error(format!(
                    "[trust] paths entry \"{}\" is not an absolute path; \
                     a relative entry would depend on where kage starts",
                    entry.display()
                )));
            }
        }
        for key in self.parts.keys() {
            if !crate::fsutil::expand_tilde(Path::new(key)).has_root() {
                return Err(config_error(format!(
                    "[trust.parts] key \"{key}\" is not an absolute path; \
                     a relative entry would depend on where kage starts"
                )));
            }
        }
        Ok(())
    }
}

/// The `[keybindings]` table: chord overrides plus the leader key and
/// the sequence timeout.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeybindingsConfig {
    /// Map of keybinding chord (for example `<leader>cf`) to command name.
    pub bindings: BTreeMap<String, String>,
    /// The key `<leader>` expands to, as one key in keymap notation.
    #[serde(skip_serializing_if = "is_default_leader")]
    pub leader: String,
    /// How long a mapping that is also a prefix waits for more keys,
    /// in milliseconds.
    #[serde(skip_serializing_if = "is_default_timeoutlen")]
    pub timeoutlen: u32,
    /// Keys in the table other than the ones above, such as a chord
    /// written directly under `[keybindings]`. Kept so the loader can
    /// report them instead of dropping them silently.
    #[serde(flatten, skip_serializing)]
    pub unknown: BTreeMap<String, serde_json::Value>,
}

const DEFAULT_LEADER: &str = "\\";
const DEFAULT_TIMEOUTLEN: u32 = 1000;

fn is_default_leader(leader: &str) -> bool {
    leader == DEFAULT_LEADER
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if passes the field by reference"
)]
fn is_default_timeoutlen(timeoutlen: &u32) -> bool {
    *timeoutlen == DEFAULT_TIMEOUTLEN
}

impl Default for KeybindingsConfig {
    fn default() -> Self {
        Self {
            bindings: BTreeMap::new(),
            leader: DEFAULT_LEADER.to_owned(),
            timeoutlen: DEFAULT_TIMEOUTLEN,
            unknown: BTreeMap::new(),
        }
    }
}

/// External ACP agents kage can drive as a provider. Each entry is
/// addressable as the model id `acp:<name>`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AcpConfig {
    /// Map of agent name to its launch spec.
    pub agents: BTreeMap<String, AcpAgent>,
}

/// How to launch one external ACP agent over stdio.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AcpAgent {
    /// Executable to spawn.
    pub command: String,
    /// Arguments passed to `command`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables for the child process.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// External MCP tool servers, keyed by name (`[mcp.servers.<name>]`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    /// Map of server name to its launch spec.
    pub servers: BTreeMap<String, McpServer>,
    /// Allow MCP servers to drive `sampling/createMessage`: an LLM
    /// completion run against the host's default model and billed to the
    /// user. Off by default because it lets a server spend the user's
    /// token budget; opt in per project with `[mcp] allow_sampling =
    /// true`.
    #[serde(default)]
    pub allow_sampling: bool,
}

/// How to reach one external MCP server.
///
/// Two transports, selected by which field is set (exactly one of
/// `command` or `url` is required; setting both, or neither, is a
/// configuration error surfaced when the server is brought up):
///
/// * stdio: set `command` (and optionally `args` / `env`). kage spawns
///   the child and speaks JSON-RPC over its stdio.
/// * Streamable HTTP: set `url`. kage POSTs each JSON-RPC message to
///   that endpoint; `headers` are sent on every request (use it for
///   `Authorization`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpServer {
    /// Executable to spawn for a stdio transport (e.g. `npx`). Mutually
    /// exclusive with `url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Arguments passed to `command`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Extra environment variables for the child process.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Base URL for a remote Streamable HTTP transport. Mutually
    /// exclusive with `command`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Extra headers sent on every request (HTTP transport only),
    /// e.g. `Authorization`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// When `true`, the server is configured but not spawned/connected.
    #[serde(default)]
    pub disabled: bool,
    /// Tools of this server, by the server's own name, that are never
    /// registered: the model does not see them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_tools: Vec<String>,
    /// OAuth settings for an HTTP server that needs a login
    /// (`[mcp.servers.<name>.oauth]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<McpOAuth>,
    /// Seconds the `initialize` handshake may wait for a silent server
    /// before kage gives up; 10 when unset. Raise it for a server whose
    /// cold start (a first `npx` download) is slow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_timeout_secs: Option<u64>,
}

/// OAuth settings for one HTTP MCP server. Every field is optional:
/// without them kage registers itself with the authorization server and
/// requests the scope the server advertises.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpOAuth {
    /// A pre-registered client id, which skips dynamic client
    /// registration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// The scope to request, overriding the one the server advertises.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

#[cfg(test)]
#[expect(
    clippy::result_large_err,
    reason = "figment::Jail closures must return figment::Error"
)]
mod tests {
    use super::*;

    use crate::test_support::process_globals;

    #[test]
    fn default_provider_model_is_anthropic_sonnet() {
        let cfg = Config::default();
        assert_eq!(cfg.provider.default_model, "anthropic/claude-sonnet-4-6");
    }

    #[test]
    fn missing_file_yields_defaults() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            let cfg = Config::load(jail.directory().join("nope.toml").as_path()).unwrap();
            assert_eq!(cfg, Config::default());
            Ok(())
        });
    }

    #[test]
    fn quoted_and_spaced_config_env_yields_a_clean_default_path() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            let home = jail.directory().to_path_buf();
            jail.set_env("HOME", home.to_string_lossy().as_ref());
            let quoted = format!("\"{}\"", home.join("cfg").display());
            jail.set_env("XDG_CONFIG_HOME", quoted.as_str());
            assert_eq!(
                Config::default_path(),
                Some(home.join("cfg").join("kage").join("config.toml"))
            );
            let spaced = format!(" {} ", home.join("cfg").display());
            jail.set_env("XDG_CONFIG_HOME", spaced.as_str());
            assert_eq!(
                Config::default_path(),
                Some(home.join("cfg").join("kage").join("config.toml"))
            );
            Ok(())
        });
    }

    #[test]
    fn an_empty_config_env_value_falls_back_to_home() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            let home = jail.directory().to_path_buf();
            jail.set_env("HOME", home.to_string_lossy().as_ref());
            jail.set_env("XDG_CONFIG_HOME", "");
            // `dirs::home_dir()` follows `HOME` on Unix but reads the
            // Windows Known Folder API on Windows, where the jail's
            // `HOME` is inert; expect the platform's own directory.
            let base = if cfg!(windows) {
                dirs::config_dir().expect("test needs a config directory")
            } else {
                dirs::home_dir()
                    .expect("test needs a home directory")
                    .join(".config")
            };
            assert_eq!(
                Config::default_path(),
                Some(base.join("kage").join("config.toml"))
            );
            Ok(())
        });
    }

    #[test]
    fn quoted_and_spaced_state_env_yields_a_clean_state_dir() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            let home = jail.directory().to_path_buf();
            jail.set_env("HOME", home.to_string_lossy().as_ref());
            let quoted = format!("\"{}\"", home.join("state").display());
            jail.set_env("XDG_STATE_HOME", quoted.as_str());
            assert_eq!(Config::state_dir(), Some(home.join("state").join("kage")));
            let spaced = format!(" {} ", home.join("state").display());
            jail.set_env("XDG_STATE_HOME", spaced.as_str());
            assert_eq!(Config::state_dir(), Some(home.join("state").join("kage")));
            jail.set_env("XDG_STATE_HOME", "");
            let base = if cfg!(windows) {
                dirs::data_local_dir().expect("test needs a local data directory")
            } else {
                dirs::home_dir()
                    .expect("test needs a home directory")
                    .join(".local")
                    .join("state")
            };
            assert_eq!(Config::state_dir(), Some(base.join("kage")));
            Ok(())
        });
    }

    #[test]
    fn acp_agents_default_empty_and_parse_from_table() {
        assert!(Config::default().acp.agents.is_empty());
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                [acp.agents.claude-code]
                command = "npx"
                args = ["-y", "@zed-industries/claude-code-acp"]

                [acp.agents.claude-code.env]
                ANTHROPIC_API_KEY = "xxx"
                "#,
            )?;
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            let agent = cfg.acp.agents.get("claude-code").expect("agent parsed");
            assert_eq!(agent.command, "npx");
            assert_eq!(agent.args, ["-y", "@zed-industries/claude-code-acp"]);
            assert_eq!(
                agent.env.get("ANTHROPIC_API_KEY").map(String::as_str),
                Some("xxx")
            );
            Ok(())
        });
    }

    #[test]
    fn host_web_settings_default_off_and_parse_from_table() {
        let host = HostConfig::default();
        assert!(!host.web);
        assert_eq!(host.port, 7433);
        assert_eq!(host.bind, "127.0.0.1");
        assert!(host.validate().is_ok());
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                [host]
                web = true
                port = 8123
                bind = "0.0.0.0"
                "#,
            )?;
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            assert!(cfg.host.web);
            assert_eq!(cfg.host.port, 8123);
            assert_eq!(cfg.host.bind, "0.0.0.0");
            assert!(!cfg.host.is_default());
            Ok(())
        });
    }

    #[test]
    fn a_models_url_list_takes_config_entries_field_by_field() {
        let listed = |id: &str| CustomProviderModel {
            id: id.to_owned(),
            name: format!("Listed {id}"),
            context: Some(128_000),
            max_output: Some(8_000),
            efforts: Efforts::of(&[crate::thinking::Effort::Low, crate::thinking::Effort::High]),
            input: Modalities::of(&[
                crate::modality::Modality::Text,
                crate::modality::Modality::Image,
            ]),
            cost: Some(ModelCost {
                input: 1.0,
                output: 2.0,
                cache_read: None,
                cache_write: None,
            }),
            ..CustomProviderModel::default()
        };
        let mut provider: CustomProviderConfig = serde_json::from_value(serde_json::json!({
            "base_url": "https://lab.example",
            "models_url": "https://lab.example/models.json",
        }))
        .unwrap();
        provider.models = vec![
            CustomProviderModel {
                id: "a".to_owned(),
                context: Some(200_000),
                ..CustomProviderModel::default()
            },
            CustomProviderModel {
                id: "mine".to_owned(),
                name: "Mine".to_owned(),
                ..CustomProviderModel::default()
            },
        ];

        let models = provider.models_over(&[listed("a"), listed("b")]);
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "mine"]);
        assert_eq!(models[0].context, Some(200_000), "the override wins");
        assert_eq!(
            CustomProviderModel {
                context: Some(128_000),
                ..models[0].clone()
            },
            listed("a"),
            "every field it leaves unset keeps the listed value"
        );
        assert_eq!(models[1], listed("b"));
        assert_eq!(models[2].label(), "Mine");

        let off = CustomProviderModel {
            reasoning: Some(false),
            ..listed("a")
        };
        let efforts = CustomProviderModel {
            id: "a".to_owned(),
            efforts: Efforts::of(&[crate::thinking::Effort::High]),
            ..CustomProviderModel::default()
        };
        assert!(
            matches!(
                efforts.merged_over(&off).reasoning(),
                Reasoning::Effort { .. }
            ),
            "efforts of its own mean the model thinks"
        );

        let without_url = CustomProviderConfig {
            models_url: None,
            ..provider.clone()
        };
        assert_eq!(
            without_url.models_over(&[listed("a")]),
            without_url.models,
            "without a models_url the config lists them"
        );
    }

    #[test]
    fn models_refresh_defaults_on_daily_and_parses_from_table() {
        let models = ModelsConfig::default();
        assert!(models.auto_refresh);
        assert_eq!(models.refresh_interval_hours, 24);
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                "
                [models]
                auto_refresh = false
                refresh_interval_hours = 6
                ",
            )?;
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            assert!(!cfg.models.auto_refresh);
            assert_eq!(cfg.models.refresh_interval_hours, 6);
            Ok(())
        });
        let never = ModelsConfig {
            refresh_interval_hours: 0,
            ..ModelsConfig::default()
        };
        let err = format!("{}", never.validate().unwrap_err());
        assert!(err.contains("refresh_interval_hours"), "{err}");
    }

    #[test]
    fn host_web_settings_refuse_an_empty_bind() {
        let host = HostConfig {
            bind: String::new(),
            ..HostConfig::default()
        };
        let err = format!("{}", host.validate().unwrap_err());
        assert!(err.contains("[host] bind"), "{err}");
    }

    #[test]
    fn mcp_server_parses_stdio_and_http_transports() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                [mcp.servers.local]
                command = "npx"
                args = ["-y", "server"]

                [mcp.servers.remote]
                url = "https://mcp.example.com/sse"
                [mcp.servers.remote.headers]
                Authorization = "Bearer x"
                "#,
            )?;
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            let local = cfg.mcp.servers.get("local").expect("stdio server");
            assert_eq!(local.command.as_deref(), Some("npx"));
            assert!(local.url.is_none());
            let remote = cfg.mcp.servers.get("remote").expect("http server");
            assert!(remote.command.is_none());
            assert_eq!(remote.url.as_deref(), Some("https://mcp.example.com/sse"));
            assert_eq!(
                remote.headers.get("Authorization").map(String::as_str),
                Some("Bearer x")
            );
            assert!(remote.oauth.is_none());
            Ok(())
        });
    }

    #[test]
    fn mcp_server_parses_the_oauth_table() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                [mcp.servers.linear]
                url = "https://mcp.linear.app/mcp"

                [mcp.servers.linear.oauth]
                client_id = "kage-4f2c"
                scope = "read write"

                [mcp.servers.bare]
                url = "https://mcp.example.com/mcp"
                [mcp.servers.bare.oauth]
                "#,
            )?;
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            let linear = cfg.mcp.servers.get("linear").expect("linear parsed");
            assert_eq!(
                linear.oauth,
                Some(McpOAuth {
                    client_id: Some("kage-4f2c".to_owned()),
                    scope: Some("read write".to_owned()),
                })
            );
            let bare = cfg.mcp.servers.get("bare").expect("bare parsed");
            assert_eq!(bare.oauth, Some(McpOAuth::default()));
            Ok(())
        });
    }

    #[test]
    fn plugins_config_parses_nested_tables_per_stem() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                [plugins.config.my-plugin]
                api_url = "https://example.com"
                retries = 3

                [plugins.config.my-plugin.nested]
                flag = true
                "#,
            )?;
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            let slice = cfg.plugins.config.get("my-plugin").expect("slice parsed");
            assert_eq!(slice["api_url"], serde_json::json!("https://example.com"));
            assert_eq!(slice["retries"], serde_json::json!(3));
            assert_eq!(slice["nested"]["flag"], serde_json::json!(true));
            Ok(())
        });
    }

    #[test]
    fn file_overrides_defaults() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                [ui]
                theme = "tokyo-night"
                mouse = false

                [provider]
                default_model = "openai:gpt-4o"
                "#,
            )?;
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            assert_eq!(cfg.ui.theme, "tokyo-night");
            assert!(!cfg.ui.mouse);
            assert_eq!(cfg.provider.default_model, "openai:gpt-4o");
            Ok(())
        });
    }

    #[test]
    fn env_overrides_file() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                [ui]
                theme = "tokyo-night"
                "#,
            )?;
            jail.set_env("KAGE_UI__THEME", "catppuccin-mocha");
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            assert_eq!(cfg.ui.theme, "catppuccin-mocha");
            Ok(())
        });
    }

    #[test]
    fn env_overrides_see_config_keys_but_not_control_variables() {
        let _globals = process_globals();
        // Process-control variables name no configuration key, so they
        // never count as configuration overrides.
        figment::Jail::expect_with(|jail| {
            let home = jail.directory().to_path_buf();
            jail.set_env("HOME", home.to_string_lossy().as_ref());
            jail.set_env(
                "XDG_CONFIG_HOME",
                home.join(".config").to_string_lossy().as_ref(),
            );
            jail.set_env("KAGE_STANDALONE", "1");
            jail.set_env("KAGE_HOST_IDLE_SECS", "5");
            jail.set_env("KAGE_DEBUG_KEYS", "1");
            assert!(!Config::env_overrides_active(&home));
            Ok(())
        });
        figment::Jail::expect_with(|jail| {
            let home = jail.directory().to_path_buf();
            jail.set_env("HOME", home.to_string_lossy().as_ref());
            jail.set_env(
                "XDG_CONFIG_HOME",
                home.join(".config").to_string_lossy().as_ref(),
            );
            jail.set_env("KAGE_UI__THEME", "catppuccin-mocha");
            assert!(Config::env_overrides_active(&home));
            Ok(())
        });
    }

    /// An override whose value equals a built-in default still counts
    /// when it takes the value away from a config file: the layered
    /// config changes even though defaults plus env equal the defaults.
    #[test]
    fn an_env_value_equal_to_the_default_still_overrides_a_file() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            let home = jail.directory().to_path_buf();
            jail.set_env("HOME", home.to_string_lossy().as_ref());
            let xdg_config = home.join(".config");
            jail.set_env("XDG_CONFIG_HOME", xdg_config.to_string_lossy().as_ref());
            let io = |e: std::io::Error| figment::Error::from(e.to_string());
            std::fs::create_dir_all(xdg_config.join("kage")).map_err(io)?;
            std::fs::write(
                xdg_config.join("kage/config.toml"),
                "[ui]\ntheme = \"catppuccin-mocha\"\n",
            )
            .map_err(io)?;
            jail.set_env("KAGE_UI__THEME", "default");
            assert!(Config::env_overrides_active(&home));
            let layered = Config::load_layered(&home).unwrap();
            assert_eq!(layered.ui.theme, "default");
            Ok(())
        });
    }

    /// An override whose value the other layers already produce changes
    /// nothing and does not count.
    #[test]
    fn an_env_value_the_files_already_produce_does_not_count() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            let home = jail.directory().to_path_buf();
            jail.set_env("HOME", home.to_string_lossy().as_ref());
            let xdg_config = home.join(".config");
            jail.set_env("XDG_CONFIG_HOME", xdg_config.to_string_lossy().as_ref());
            let io = |e: std::io::Error| figment::Error::from(e.to_string());
            std::fs::create_dir_all(xdg_config.join("kage")).map_err(io)?;
            std::fs::write(
                xdg_config.join("kage/config.toml"),
                "[ui]\ntheme = \"catppuccin-mocha\"\n",
            )
            .map_err(io)?;
            jail.set_env("KAGE_UI__THEME", "catppuccin-mocha");
            assert!(!Config::env_overrides_active(&home));
            Ok(())
        });
    }

    #[test]
    fn a_broken_config_env_value_counts_as_an_override() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            let home = jail.directory().to_path_buf();
            jail.set_env("HOME", home.to_string_lossy().as_ref());
            jail.set_env(
                "XDG_CONFIG_HOME",
                home.join(".config").to_string_lossy().as_ref(),
            );
            // A string where the config wants a boolean: extraction
            // with the environment fails, so the override counts.
            jail.set_env("KAGE_UI__MOUSE", "7");
            assert!(Config::env_overrides_active(&home));
            Ok(())
        });
    }

    /// An env value that repairs a file the layers alone cannot
    /// extract changes the layered config all the same, so it counts:
    /// the host without it would refuse a config this process loads.
    #[test]
    fn an_env_value_that_repairs_a_broken_file_counts_as_an_override() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            let home = jail.directory().to_path_buf();
            jail.set_env("HOME", home.to_string_lossy().as_ref());
            let xdg_config = home.join(".config");
            jail.set_env("XDG_CONFIG_HOME", xdg_config.to_string_lossy().as_ref());
            let io = |e: std::io::Error| figment::Error::from(e.to_string());
            std::fs::create_dir_all(xdg_config.join("kage")).map_err(io)?;
            std::fs::write(xdg_config.join("kage/config.toml"), "[ui]\nmouse = 7\n").map_err(io)?;
            assert!(Config::load_layered(&home).is_err());
            jail.set_env("KAGE_UI__MOUSE", "true");
            assert!(Config::env_overrides_active(&home));
            assert!(Config::load_layered(&home).unwrap().ui.mouse);
            Ok(())
        });
    }

    #[test]
    fn a_project_adds_to_the_disabled_plugins_but_never_removes_one() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            let home = jail.directory().to_path_buf();
            jail.set_env("HOME", home.to_string_lossy().as_ref());
            let xdg_config = home.join(".config");
            jail.set_env("XDG_CONFIG_HOME", xdg_config.to_string_lossy().as_ref());
            let io = |e: std::io::Error| figment::Error::from(e.to_string());
            std::fs::create_dir_all(xdg_config.join("kage")).map_err(io)?;
            std::fs::write(
                xdg_config.join("kage/config.toml"),
                "[plugins]\ndisabled = [\"spy\"]\n",
            )
            .map_err(io)?;
            let project = home.join("project");
            std::fs::create_dir_all(project.join(".kage")).map_err(io)?;
            std::fs::write(
                project.join(".kage/config.toml"),
                "[plugins]\ndisabled = [\"noisy\"]\n",
            )
            .map_err(io)?;
            let cfg =
                Config::load_layered(&project).map_err(|e| figment::Error::from(e.to_string()))?;
            assert_eq!(cfg.plugins.disabled, ["noisy", "spy"]);
            assert!(!cfg.plugins.loads("spy"));
            assert!(cfg.plugins.loads("other"));
            Ok(())
        });
    }

    #[test]
    fn project_file_overrides_user_file() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            // Pin XDG_CONFIG_HOME at the jail so default_path resolves
            // the user config beneath it deterministically, regardless
            // of any XDG_CONFIG_HOME inherited by the test runner.
            let home = jail.directory().to_path_buf();
            jail.set_env("HOME", home.to_string_lossy().as_ref());
            let xdg_config = home.join(".config");
            jail.set_env("XDG_CONFIG_HOME", xdg_config.to_string_lossy().as_ref());
            let user_cfg = xdg_config.join("kage");
            std::fs::create_dir_all(&user_cfg).map_err(|e| figment::Error::from(e.to_string()))?;
            std::fs::write(
                user_cfg.join("config.toml"),
                r#"
                [ui]
                theme = "user-theme"
                mouse = true
                "#,
            )
            .map_err(|e| figment::Error::from(e.to_string()))?;
            let project = home.join("project");
            std::fs::create_dir_all(project.join(".kage"))
                .map_err(|e| figment::Error::from(e.to_string()))?;
            std::fs::write(
                project.join(".kage").join("config.toml"),
                r#"
                [ui]
                theme = "project-theme"
                "#,
            )
            .map_err(|e| figment::Error::from(e.to_string()))?;

            let cfg =
                Config::load_layered(&project).map_err(|e| figment::Error::from(e.to_string()))?;
            assert_eq!(cfg.ui.theme, "project-theme");
            // mouse not set in project file -> inherited from user file.
            assert!(cfg.ui.mouse);
            Ok(())
        });
    }

    #[test]
    fn editor_mode_defaults_modeless_and_parses_vim() {
        assert_eq!(Config::default().ui.editor, EditorMode::Modeless);
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                [ui]
                editor = "vim"
                "#,
            )?;
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            assert_eq!(cfg.ui.editor, EditorMode::Vim);
            Ok(())
        });
    }

    #[test]
    fn editor_mode_serializes_lowercase() {
        assert_eq!(
            serde_json::to_string(&EditorMode::Modeless).unwrap(),
            "\"modeless\""
        );
        assert_eq!(serde_json::to_string(&EditorMode::Vim).unwrap(), "\"vim\"");
    }

    #[test]
    fn loop_section_defaults_and_parses() {
        assert!((Config::default().loop_settings.compaction_threshold - 0.8).abs() < f32::EPSILON);
        assert_eq!(
            Config::default().loop_settings.compaction_reserve_tokens,
            50_000
        );
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r"
                [loop]
                compaction_threshold = 0.6
                compaction_reserve_tokens = 8192
                ",
            )?;
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            assert!((cfg.loop_settings.compaction_threshold - 0.6).abs() < f32::EPSILON);
            assert_eq!(cfg.loop_settings.compaction_reserve_tokens, 8_192);
            Ok(())
        });
    }

    #[test]
    fn loop_reserve_serde_defaults_and_bounds() {
        let legacy: LoopSettings =
            serde_json::from_str(r#"{"compaction_threshold":0.95}"#).unwrap();
        assert_eq!(legacy.compaction_reserve_tokens, 50_000);
        for reserve in [0, 8_192, u32::MAX] {
            let settings: LoopSettings =
                toml::from_str(&format!("compaction_reserve_tokens = {reserve}")).unwrap();
            assert_eq!(settings.compaction_reserve_tokens, reserve);
            let back: LoopSettings = toml::from_str(&toml::to_string(&settings).unwrap()).unwrap();
            assert_eq!(back, settings);
        }
        for reserve in [-1_i64, i64::from(u32::MAX) + 1] {
            assert!(
                toml::from_str::<LoopSettings>(&format!("compaction_reserve_tokens = {reserve}"))
                    .is_err()
            );
        }
    }

    #[test]
    fn leftover_sandbox_table_still_parses() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                "[sandbox]\nbackend = \"local\"\nnetwork_allowlist = [\"example.com\"]\n",
            )?;
            Config::load(jail.directory().join("config.toml").as_path())
                .expect("removed [sandbox] keys must stay tolerated in existing configs");
            Ok(())
        });
    }

    #[test]
    fn shell_scrub_env_defaults_to_provider_secret_globs() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(
            cfg.shell.scrub_env,
            ["*_KEY", "*_TOKEN", "*_SECRET", "*_PASSWORD"]
        );
    }

    #[test]
    fn explicit_empty_scrub_env_survives_a_save() {
        let _globals = process_globals();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = Config::default();
        cfg.shell.scrub_env.clear();
        let body = toml::to_string(&cfg).unwrap();
        assert!(body.contains("scrub_env = []"), "{body}");
        std::fs::write(&path, body).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert!(loaded.shell.scrub_env.is_empty());
    }

    #[test]
    fn explicit_empty_scrub_env_restores_inheritance() {
        let cfg: Config = toml::from_str("[shell]\nscrub_env = []\n").unwrap();
        assert!(cfg.shell.scrub_env.is_empty());
    }

    #[test]
    fn a_loaded_config_keeps_the_default_scrub_and_an_explicit_empty_list() {
        let _globals = process_globals();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[ui]\ntheme = \"default\"\n").unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(
            cfg.shell.scrub_env,
            ["*_KEY", "*_TOKEN", "*_SECRET", "*_PASSWORD"]
        );
        std::fs::write(&path, "[shell]\nscrub_env = []\n").unwrap();
        let cfg = Config::load(&path).unwrap();
        assert!(cfg.shell.scrub_env.is_empty());
    }

    #[test]
    fn shell_scrub_env_parses_and_validates() {
        let cfg: Config = toml::from_str("[shell]\nscrub_env = [\"*_TOKEN\", \"PATH\"]\n").unwrap();
        assert_eq!(
            cfg.shell.scrub_env,
            vec!["*_TOKEN".to_owned(), "PATH".to_owned()]
        );
        cfg.shell.validate().unwrap();
    }

    #[test]
    fn shell_scrub_env_rejects_bad_globs() {
        let cfg: Config = toml::from_str("[shell]\nscrub_env = [\"[\"]\n").unwrap();
        let err = cfg.shell.validate().unwrap_err().to_string();
        assert!(err.contains("[shell] scrub_env"), "{err}");
    }

    #[test]
    fn load_rejects_bad_security_patterns_and_load_raw_keeps_them_loadable() {
        let _globals = process_globals();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[permissions.tools.shell]\ndeny = [\"[\"]\n").unwrap();
        let err = Config::load(&path).expect_err("bad deny pattern must fail the load");
        assert!(err.to_string().contains("does not compile"), "{err}");
        let cfg = Config::load_raw(&path).unwrap();
        assert_eq!(cfg.permissions.tools["shell"].deny, ["[".to_owned()]);

        std::fs::write(&path, "[shell]\nscrub_env = [\"[\"]\n").unwrap();
        let err = Config::load(&path).expect_err("bad scrub pattern must fail the load");
        assert!(err.to_string().contains("does not compile"), "{err}");
        let cfg = Config::load_raw(&path).unwrap();
        assert_eq!(cfg.shell.scrub_env, ["[".to_owned()]);
    }

    #[test]
    fn load_rejects_an_invalid_compaction_threshold() {
        let _globals = process_globals();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for value in ["nan", "-1.0", "2.0"] {
            std::fs::write(&path, format!("[loop]\ncompaction_threshold = {value}\n")).unwrap();
            let err = Config::load(&path).expect_err("invalid threshold must fail the load");
            assert!(
                err.to_string().contains("compaction_threshold"),
                "{value}: {err}"
            );
        }
    }

    #[test]
    fn load_default_rejects_bad_security_patterns_in_the_user_file() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            let home = jail.directory().to_path_buf();
            jail.set_env("HOME", home.to_string_lossy().as_ref());
            let xdg_config = home.join(".config");
            jail.set_env("XDG_CONFIG_HOME", xdg_config.to_string_lossy().as_ref());
            let user_cfg = xdg_config.join("kage");
            std::fs::create_dir_all(&user_cfg).map_err(|e| figment::Error::from(e.to_string()))?;

            std::fs::write(
                user_cfg.join("config.toml"),
                "[permissions.tools.shell]\ndeny = [\"[\"]\n",
            )
            .map_err(|e| figment::Error::from(e.to_string()))?;
            let err = Config::load_default().expect_err("bad deny pattern must fail the load");
            assert!(err.to_string().contains("does not compile"), "{err}");

            std::fs::write(
                user_cfg.join("config.toml"),
                "[shell]\nscrub_env = [\"[\"]\n",
            )
            .map_err(|e| figment::Error::from(e.to_string()))?;
            let err = Config::load_default().expect_err("bad scrub pattern must fail the load");
            assert!(err.to_string().contains("does not compile"), "{err}");
            assert!(
                Config::load_default_raw().is_ok(),
                "the raw loader must keep a broken config repairable"
            );
            Ok(())
        });
    }

    #[test]
    fn load_layered_rejects_bad_security_patterns_in_the_user_file() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            let home = jail.directory().to_path_buf();
            jail.set_env("HOME", home.to_string_lossy().as_ref());
            let xdg_config = home.join(".config");
            jail.set_env("XDG_CONFIG_HOME", xdg_config.to_string_lossy().as_ref());
            let user_cfg = xdg_config.join("kage");
            std::fs::create_dir_all(&user_cfg).map_err(|e| figment::Error::from(e.to_string()))?;
            let project = home.join("project");
            std::fs::create_dir_all(&project).map_err(|e| figment::Error::from(e.to_string()))?;

            std::fs::write(
                user_cfg.join("config.toml"),
                "[permissions.tools.shell]\ndeny = [\"[\"]\n",
            )
            .map_err(|e| figment::Error::from(e.to_string()))?;
            let err =
                Config::load_layered(&project).expect_err("bad deny pattern must fail the load");
            assert!(err.to_string().contains("does not compile"), "{err}");

            std::fs::write(
                user_cfg.join("config.toml"),
                "[shell]\nscrub_env = [\"[\"]\n",
            )
            .map_err(|e| figment::Error::from(e.to_string()))?;
            let err =
                Config::load_layered(&project).expect_err("bad scrub pattern must fail the load");
            assert!(err.to_string().contains("does not compile"), "{err}");
            assert!(
                Config::load_layered_raw(&project).is_ok(),
                "the raw loader must keep a broken config repairable"
            );
            Ok(())
        });
    }

    #[test]
    fn shell_program_parses() {
        let cfg: Config = toml::from_str("[shell]\nprogram = \"fish\"\n").unwrap();
        assert_eq!(cfg.shell.program.as_deref(), Some("fish"));
        assert!(cfg.shell.validate().is_ok());
    }

    #[test]
    fn shell_program_rejects_empty() {
        let cfg: Config = toml::from_str("[shell]\nprogram = \"\"\n").unwrap();
        let err = cfg.shell.validate().unwrap_err().to_string();
        assert!(err.contains("[shell] program"), "{err}");
    }

    const HAND_WRITTEN: &str = r#"# my kage config

[provider]
default_model = "fake:small"  # keyless local model

[ui]
# picked by hand
theme = "default"

[providers.custom.fake]
base_url = "http://127.0.0.1:8080/v1"
api_key_env = ""

[[providers.custom.fake.models]]
id = "small"
name = "Small"

[[providers.custom.fake.models]]
id = "large"
name = "Large"
context = 32768

[mcp.servers.files]
command = "mcp-files"
args = ["--root", "."]

[permissions.tools.write]
default = "ask"   # keep asking
"#;

    fn str_value(s: &str) -> OptionValue {
        OptionValue::Str(s.to_owned())
    }

    #[test]
    fn save_keys_changes_only_the_named_keys() {
        let _globals = process_globals();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, HAND_WRITTEN).unwrap();
        Config::save_keys(
            &path,
            &[
                (vec!["ui", "theme"], str_value("tokyo-night")),
                (
                    vec!["permissions", "tools", "write", "default"],
                    str_value("allow"),
                ),
            ],
        )
        .unwrap();
        let expected = HAND_WRITTEN
            .replace("theme = \"default\"", "theme = \"tokyo-night\"")
            .replace("default = \"ask\"", "default = \"allow\"");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    }

    #[test]
    fn save_keys_appends_missing_tables_after_the_hand_written_ones() {
        let _globals = process_globals();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, HAND_WRITTEN).unwrap();
        Config::save_keys(
            &path,
            &[
                (
                    vec!["permissions", "tools", "shell", "default"],
                    str_value("allow"),
                ),
                (
                    vec!["loop", "compaction_threshold"],
                    OptionValue::Float(0.6),
                ),
            ],
        )
        .unwrap();
        let expected = format!(
            "{HAND_WRITTEN}\n[permissions.tools.shell]\ndefault = \"allow\"\n\n[loop]\ncompaction_threshold = 0.6\n"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.providers.custom["fake"].models.len(), 2);
        assert!((cfg.loop_settings.compaction_threshold - 0.6).abs() < f32::EPSILON);
    }

    #[test]
    fn create_dir_all_of_an_empty_parent_is_a_noop() {
        // `save_keys` on a bare filename gets `Path::parent() == Some("")`;
        // std special-cases the empty path on every platform, so the save
        // proceeds into the current directory. Pins the contract the
        // `parent()` call relies on (plans/verify/38 F9 settler).
        std::fs::create_dir_all(Path::new("")).unwrap();
    }

    #[test]
    fn save_keys_creates_a_missing_file_with_only_those_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        Config::save_keys(
            &path,
            &[
                (vec!["ui", "mouse"], OptionValue::Bool(false)),
                (vec!["agents", "max_running"], OptionValue::Int(2)),
            ],
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[ui]\nmouse = false\n\n[agents]\nmax_running = 2\n"
        );
        assert!(!path.with_extension("toml.tmp").exists());
    }

    #[test]
    fn save_keys_edits_inline_and_dotted_tables_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "ui.theme = \"default\"\n\n[permissions]\ntools = { grep = { default = \"ask\" } }\n",
        )
        .unwrap();
        Config::save_keys(
            &path,
            &[
                (vec!["ui", "theme"], str_value("ayu")),
                (
                    vec!["permissions", "tools", "shell", "default"],
                    str_value("allow"),
                ),
                (
                    vec!["permissions", "tools", "edit", "default"],
                    str_value("allow"),
                ),
            ],
        )
        .unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(
            body.starts_with(
                "ui.theme = \"ayu\"\n\n[permissions]\ntools = { grep = { default = \"ask\" }"
            ),
            "{body}"
        );
        let cfg = Config::load(&path).unwrap();
        assert_eq!(
            cfg.permissions.check("edit", ""),
            crate::permissions::PermissionAction::Allow
        );
    }

    #[test]
    fn save_keys_refuses_to_replace_a_value_with_a_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "ui = 3\n").unwrap();
        let err = Config::save_keys(&path, &[(vec!["ui", "theme"], str_value("ayu"))])
            .expect_err("ui is not a table");
        assert!(err.to_string().contains("`ui` is not a table"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ui = 3\n");
    }

    #[test]
    fn save_keys_refuses_an_empty_key_path_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let err =
            Config::save_keys(&path, &[(vec![], str_value("ayu"))]).expect_err("empty key path");
        assert!(err.to_string().contains("empty key path"), "{err}");
        assert!(!path.exists(), "no file is created for a rejected edit");
    }

    fn sample_custom_provider() -> CustomProviderConfig {
        CustomProviderConfig {
            kind: CustomProviderKind::OpenAi,
            base_url: "https://api.together.xyz/v1".into(),
            display_name: None,
            api_key_env: None,
            models_url: None,
            headers: BTreeMap::new(),
            models: vec![CustomProviderModel {
                id: "meta-llama/Llama-3.3-70B-Instruct-Turbo".into(),
                name: "Llama 3.3 70B".into(),
                context: Some(131_072),
                ..CustomProviderModel::default()
            }],
            tool_use: true,
            thinking: false,
            caching: false,
            input_includes_cache: false,
        }
    }

    #[test]
    fn keybindings_leader_and_timeoutlen_skip_defaults() {
        let body = toml::to_string(&Config::default()).unwrap();
        assert!(!body.contains("leader"), "{body}");
        assert!(!body.contains("timeoutlen"), "{body}");

        let mut cfg = Config::default();
        cfg.keybindings.leader = ",".to_owned();
        cfg.keybindings.timeoutlen = 300;
        let body = toml::to_string(&cfg).unwrap();
        assert!(body.contains("leader = \",\""), "{body}");
        assert!(body.contains("timeoutlen = 300"), "{body}");
    }

    #[test]
    fn keybindings_leader_and_timeoutlen_parse() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                [keybindings]
                leader = "<Space>"
                timeoutlen = 250
                "#,
            )?;
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            assert_eq!(cfg.keybindings.leader, "<Space>");
            assert_eq!(cfg.keybindings.timeoutlen, 250);
            assert!(cfg.keybindings.bindings.is_empty());
            assert!(cfg.keybindings.unknown.is_empty());
            Ok(())
        });
    }

    #[test]
    fn keybindings_keep_unknown_keys_for_reporting() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                [keybindings]
                "ctrl+t" = "theme set tokyo-night"
                bindings = { "ctrl+k" = "compact" }
                "#,
            )?;
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            assert_eq!(cfg.keybindings.bindings.len(), 1);
            assert_eq!(
                cfg.keybindings.unknown.keys().collect::<Vec<_>>(),
                ["ctrl+t"]
            );
            let body = toml::to_string(&cfg).unwrap();
            assert!(!body.contains("ctrl+t"), "{body}");
            Ok(())
        });
    }

    #[test]
    fn providers_section_defaults_empty() {
        let cfg = Config::default();
        assert!(cfg.providers.is_default());
        assert!(cfg.providers.custom.is_empty());
        assert!(cfg.providers.overrides.is_empty());
        let body = toml::to_string(&cfg).unwrap();
        assert!(!body.contains("[providers"), "{body}");
    }

    #[test]
    fn permissions_section_defaults_empty_and_hidden() {
        let cfg = Config::default();
        assert!(cfg.permissions.is_default());
        let body = toml::to_string(&cfg).unwrap();
        assert!(!body.contains("[permissions"), "{body}");
    }

    #[test]
    fn permissions_table_parses_under_config() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                [permissions]
                confine_paths = true

                [permissions.tools.shell]
                default = "ask"
                allow = ["git *"]
                deny = ["rm -rf *"]
                "#,
            )?;
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            assert!(cfg.permissions.confine_paths);
            assert_eq!(
                cfg.permissions.check("shell", "git status"),
                crate::permissions::PermissionAction::Allow
            );
            assert_eq!(
                cfg.permissions.check("shell", "rm -rf /"),
                crate::permissions::PermissionAction::Deny
            );
            Ok(())
        });
    }

    #[test]
    fn thinking_level_parses_and_roundtrips() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                [ui]
                thinking_level = "medium"
                "#,
            )?;
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            assert_eq!(cfg.ui.thinking_level.as_deref(), Some("medium"));
            let body = toml::to_string(&cfg).unwrap();
            assert!(body.contains("thinking_level = \"medium\""), "{body}");
            Ok(())
        });
    }

    #[test]
    fn providers_parses_custom_and_override_tables_side_by_side() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                [providers.custom.together]
                base_url = "https://api.together.xyz/v1"

                [[providers.custom.together.models]]
                id = "meta-llama/Llama-3.3-70B-Instruct-Turbo"
                name = "Llama 3.3 70B"
                context = 131072

                [providers.deepseek]
                base_url = "https://relay.example.com/v1"
                [providers.deepseek.headers]
                X-Team = "infra"
                "#,
            )?;
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            let together = cfg.providers.custom.get("together").expect("custom parsed");
            assert_eq!(
                together.kind,
                CustomProviderKind::OpenAi,
                "kind defaults to openai"
            );
            assert_eq!(together.base_url, "https://api.together.xyz/v1");
            assert!(together.tool_use, "tool_use defaults to true");
            assert!(!together.thinking);
            assert!(!together.caching);
            assert_eq!(together.models.len(), 1);
            assert_eq!(
                together.models[0].id,
                "meta-llama/Llama-3.3-70B-Instruct-Turbo"
            );
            assert_eq!(together.models[0].name, "Llama 3.3 70B");
            assert_eq!(together.models[0].context, Some(131_072));
            assert_eq!(together.models[0].max_output, None);
            let deepseek = cfg
                .providers
                .overrides
                .get("deepseek")
                .expect("override parsed via flatten");
            assert_eq!(
                deepseek.base_url.as_deref(),
                Some("https://relay.example.com/v1")
            );
            assert_eq!(deepseek.api_key_env, None);
            assert!(deepseek.models.is_empty());
            assert_eq!(
                deepseek.headers.get("X-Team").map(String::as_str),
                Some("infra")
            );
            assert!(!cfg.providers.custom.contains_key("deepseek"));
            Ok(())
        });
    }

    #[test]
    fn builtin_model_overrides_parse_and_roundtrip_without_filling_absent_fields() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                [providers.deepseek]
                base_url = "https://relay.example.com/v1"

                [[providers.deepseek.models]]
                id = "thinker"
                name = "Thinker"
                context = 131072
                max_output = 8192
                reasoning = true
                efforts = ["low", "high"]
                input = ["text", "image"]
                produces = ["text", "audio"]
                interleaved = "reasoning_details"
                cost = { input = 0.27, output = 1.10, cache_read = 0.07, cache_write = 0.0 }

                [[providers.deepseek.models]]
                id = "plain"
                reasoning = false
                interleaved = "reasoning_content"
                cost = { input = 0, output = 0 }

                [[providers.deepseek.models]]
                id = "inherited"

                [providers.openai]
                image_generation = true
                "#,
            )?;
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            let deepseek = &cfg.providers.overrides["deepseek"];
            let models = &deepseek.models;
            assert_eq!(models.len(), 3);
            assert_eq!(
                models[0],
                CustomProviderModel {
                    id: "thinker".into(),
                    name: "Thinker".into(),
                    context: Some(131_072),
                    max_output: Some(8192),
                    reasoning: Some(true),
                    efforts: Efforts::of(&[
                        crate::thinking::Effort::Low,
                        crate::thinking::Effort::High
                    ]),
                    input: Modalities::of(&[
                        crate::modality::Modality::Text,
                        crate::modality::Modality::Image
                    ]),
                    produces: Modalities::of(&[
                        crate::modality::Modality::Text,
                        crate::modality::Modality::Audio
                    ]),
                    interleaved: Some(ReasoningField::ReasoningDetails),
                    cost: Some(ModelCost {
                        input: 0.27,
                        output: 1.10,
                        cache_read: Some(0.07),
                        cache_write: Some(0.0),
                    }),
                }
            );
            assert_eq!(models[1].reasoning, Some(false));
            assert_eq!(
                models[1].interleaved,
                Some(ReasoningField::ReasoningContent)
            );
            assert_eq!(
                models[1].cost,
                Some(ModelCost {
                    input: 0.0,
                    output: 0.0,
                    cache_read: None,
                    cache_write: None,
                })
            );
            assert_eq!(
                models[2],
                CustomProviderModel {
                    id: "inherited".into(),
                    ..CustomProviderModel::default()
                }
            );
            cfg.providers
                .validate(&["openai", "deepseek"], &["openai", "deepseek"])
                .expect("valid model overrides pass");

            let body = toml::to_string(&cfg).unwrap();
            assert!(body.contains("[[providers.deepseek.models]]"), "{body}");
            assert!(!body.contains("[[providers.openai.models]]"), "{body}");
            let serialized: toml::Value = toml::from_str(&body).unwrap();
            let providers = &serialized["providers"];
            assert!(providers["openai"].get("models").is_none());
            let inherited = providers["deepseek"]["models"][2].as_table().unwrap();
            assert_eq!(inherited.len(), 1, "{inherited:?}");
            assert_eq!(inherited["id"].as_str(), Some("inherited"));
            jail.create_file("roundtrip.toml", &body)?;
            let loaded = Config::load(jail.directory().join("roundtrip.toml").as_path()).unwrap();
            assert_eq!(loaded, cfg);
            Ok(())
        });
    }

    #[test]
    fn builtin_model_cost_validation_rejects_negative_and_nonfinite_prices() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            for key in ["input", "output", "cache_read", "cache_write"] {
                for price in ["-0.5", "nan", "inf", "-inf"] {
                    let mut prices = BTreeMap::from([("input", "1"), ("output", "2")]);
                    prices.insert(key, price);
                    let cost = prices
                        .iter()
                        .map(|(key, value)| format!("{key} = {value}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    jail.create_file(
                        "bad.toml",
                        &format!(
                            r#"
                        [[providers.deepseek.models]]
                        id = "bad"
                        cost = {{ {cost} }}
                        "#
                        ),
                    )?;
                    let cfg = Config::load(jail.directory().join("bad.toml").as_path()).unwrap();
                    let err = cfg
                        .providers
                        .validate(&["deepseek"], &["deepseek"])
                        .expect_err("invalid built-in model price must be rejected");
                    let message = err.to_string();
                    assert!(
                        message.contains(&format!(
                            "[providers.deepseek] model `bad` has cost.{key} = "
                        )),
                        "{message}"
                    );
                    assert!(
                        message.contains("prices must be finite and not negative"),
                        "{message}"
                    );
                }
            }
            Ok(())
        });
    }

    #[test]
    fn custom_models_declare_reasoning_efforts_and_input() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                [providers.custom.local]
                base_url = "http://localhost:8080/v1"

                [[providers.custom.local.models]]
                id = "thinker"
                name = "Thinker"
                efforts = ["low", "high"]
                input = ["text", "image"]
                produces = ["text", "image"]
                interleaved = "reasoning_content"

                [[providers.custom.local.models]]
                id = "plain"
                name = "Plain"
                reasoning = false

                [[providers.custom.local.models]]
                id = "mystery"
                name = "Mystery"
                "#,
            )?;
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            let models = &cfg.providers.custom["local"].models;
            assert_eq!(
                models[0].reasoning(),
                Reasoning::Effort {
                    efforts: Efforts::of(&[
                        crate::thinking::Effort::Low,
                        crate::thinking::Effort::High
                    ]),
                    toggle: false,
                }
            );
            assert!(models[0].input.contains(crate::modality::Modality::Image));
            assert!(
                models[0]
                    .produces
                    .contains(crate::modality::Modality::Image)
            );
            assert!(models[1].produces.is_empty());
            assert_eq!(
                models[0].interleaved,
                Some(ReasoningField::ReasoningContent)
            );
            assert_eq!(models[1].interleaved, None);
            assert_eq!(models[1].reasoning(), Reasoning::None);
            assert_eq!(models[2].reasoning(), Reasoning::Unknown);
            assert!(models[2].input.is_empty());
            Ok(())
        });
    }

    #[test]
    fn custom_model_cost_parses_and_bad_prices_fail_validation() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                [providers.custom.local]
                base_url = "http://localhost:8080/v1"

                [[providers.custom.local.models]]
                id = "priced"
                name = "Priced"
                cost = { input = 0.27, output = 1.10, cache_read = 0.07, cache_write = 0.0 }

                [[providers.custom.local.models]]
                id = "partial"
                name = "Partial"
                cost = { input = 1, output = 2 }
                "#,
            )?;
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            let models = &cfg.providers.custom["local"].models;
            assert_eq!(
                models[0].cost,
                Some(ModelCost {
                    input: 0.27,
                    output: 1.10,
                    cache_read: Some(0.07),
                    cache_write: Some(0.0),
                })
            );
            assert_eq!(
                models[1].cost,
                Some(ModelCost {
                    input: 1.0,
                    output: 2.0,
                    cache_read: None,
                    cache_write: None,
                })
            );
            cfg.providers.validate(&[], &[]).expect("valid prices pass");

            for (cost, key) in [
                ("{ input = -0.5, output = 1 }", "cost.input"),
                ("{ input = 1, output = nan }", "cost.output"),
                (
                    "{ input = 1, output = 1, cache_read = inf }",
                    "cost.cache_read",
                ),
                (
                    "{ input = 1, output = 1, cache_write = -1 }",
                    "cost.cache_write",
                ),
            ] {
                jail.create_file(
                    "bad.toml",
                    &format!(
                        r#"
                        [providers.custom.local]
                        base_url = "http://localhost:8080/v1"

                        [[providers.custom.local.models]]
                        id = "bad"
                        name = "Bad"
                        cost = {cost}
                        "#
                    ),
                )?;
                let cfg = Config::load(jail.directory().join("bad.toml").as_path()).unwrap();
                let err = cfg
                    .providers
                    .validate(&[], &[])
                    .expect_err("invalid price must be rejected");
                let message = err.to_string();
                assert!(message.contains("[providers.custom.local]"), "{message}");
                assert!(message.contains("`bad`"), "{message}");
                assert!(message.contains(key), "{message}");
                assert!(message.contains("finite and not negative"), "{message}");
            }

            jail.create_file(
                "missing.toml",
                r#"
                [providers.custom.local]
                base_url = "http://localhost:8080/v1"

                [[providers.custom.local.models]]
                id = "bad"
                name = "Bad"
                cost = { input = 1 }
                "#,
            )?;
            let err = Config::load(jail.directory().join("missing.toml").as_path())
                .expect_err("cost without output must fail the load");
            assert!(err.to_string().contains("output"), "{err}");
            Ok(())
        });
    }

    #[test]
    fn providers_custom_requires_base_url_and_defaults_models() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "no-base-url.toml",
                r#"
                [providers.custom.broken]
                display_name = "No base URL"
                "#,
            )?;
            let err = Config::load(jail.directory().join("no-base-url.toml").as_path())
                .expect_err("missing base_url must fail the load");
            assert!(err.to_string().contains("base_url"), "{err}");

            jail.create_file(
                "no-models.toml",
                r#"
                [providers.custom.broken]
                base_url = "https://api.example.com/v1"
                "#,
            )?;
            let cfg = Config::load(jail.directory().join("no-models.toml").as_path())
                .expect("models are optional");
            let broken = cfg.providers.custom.get("broken").expect("provider parsed");
            assert!(broken.models.is_empty(), "{broken:?}");
            Ok(())
        });
    }

    #[test]
    fn providers_env_overrides_file_values() {
        let _globals = process_globals();
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                [providers.deepseek]
                base_url = "https://api.deepseek.com/v1"
                "#,
            )?;
            jail.set_env(
                "KAGE_PROVIDERS__DEEPSEEK__BASE_URL",
                "https://relay.example.com/v1",
            );
            let cfg = Config::load(jail.directory().join("config.toml").as_path()).unwrap();
            let deepseek = cfg
                .providers
                .overrides
                .get("deepseek")
                .expect("override parsed");
            assert_eq!(
                deepseek.base_url.as_deref(),
                Some("https://relay.example.com/v1")
            );
            Ok(())
        });
    }

    #[test]
    fn providers_validate_accepts_well_formed_config() {
        let providers = ProvidersConfig {
            custom: BTreeMap::from([("together".to_owned(), sample_custom_provider())]),
            overrides: BTreeMap::from([(
                "deepseek".to_owned(),
                BuiltinProviderOverride {
                    base_url: Some("https://relay.example.com/v1".into()),
                    api_key_env: None,
                    headers: BTreeMap::from([("X-Team".to_owned(), "infra".to_owned())]),
                    image_generation: false,
                    models: Vec::new(),
                },
            )]),
        };
        providers
            .validate(
                &["acp", "anthropic", "openai", "google"],
                &["anthropic", "openai", "google", "deepseek"],
            )
            .expect("well-formed providers validate");
    }

    #[test]
    fn providers_validate_rejects_invalid_custom_id() {
        for id in ["", "DeepSeek", "has_underscore", "has space", "has.dot"] {
            let providers = ProvidersConfig {
                custom: BTreeMap::from([(id.to_owned(), sample_custom_provider())]),
                overrides: BTreeMap::new(),
            };
            let err = providers
                .validate(&["anthropic"], &["anthropic"])
                .expect_err("invalid custom id must be rejected");
            assert!(err.to_string().contains("id must be"), "{err}");
        }
    }

    #[test]
    fn providers_validate_rejects_custom_id_shadowing_registered() {
        let providers = ProvidersConfig {
            custom: BTreeMap::from([("openai".to_owned(), sample_custom_provider())]),
            overrides: BTreeMap::new(),
        };
        let err = providers
            .validate(&["openai", "acp"], &["openai"])
            .expect_err("custom id must not shadow a registered provider");
        assert!(err.to_string().contains("conflicts"), "{err}");
    }

    #[test]
    fn providers_validate_requires_models() {
        let mut provider = sample_custom_provider();
        provider.models.clear();
        let providers = ProvidersConfig {
            custom: BTreeMap::from([("together".to_owned(), provider)]),
            overrides: BTreeMap::new(),
        };
        let err = providers
            .validate(&[], &[])
            .expect_err("custom provider without models must be rejected");
        assert!(err.to_string().contains("models"), "{err}");
    }

    #[test]
    fn providers_validate_rejects_unknown_override_id() {
        let providers = ProvidersConfig {
            custom: BTreeMap::new(),
            overrides: BTreeMap::from([(
                "not-a-provider".to_owned(),
                BuiltinProviderOverride::default(),
            )]),
        };
        let err = providers
            .validate(&["openai"], &["openai"])
            .expect_err("unknown override id must be rejected");
        assert!(err.to_string().contains("not-a-provider"), "{err}");

        let providers = ProvidersConfig {
            custom: BTreeMap::new(),
            overrides: BTreeMap::from([("acp".to_owned(), BuiltinProviderOverride::default())]),
        };
        let err = providers
            .validate(&["acp"], &["openai"])
            .expect_err("acp must not be overridable");
        assert!(err.to_string().contains("acp"), "{err}");
    }

    #[test]
    fn providers_serialize_then_load_roundtrips() {
        let _globals = process_globals();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = Config::default();
        cfg.providers
            .custom
            .insert("together".to_owned(), sample_custom_provider());
        cfg.providers.overrides.insert(
            "deepseek".to_owned(),
            BuiltinProviderOverride {
                base_url: Some("https://relay.example.com/v1".into()),
                api_key_env: Some("DEEPSEEK_API_KEY".into()),
                headers: BTreeMap::from([("X-Team".to_owned(), "infra".to_owned())]),
                image_generation: false,
                models: Vec::new(),
            },
        );
        let body = toml::to_string(&cfg).unwrap();
        assert!(body.contains("[providers.custom.together]"), "{body}");
        assert!(
            body.contains("[[providers.custom.together.models]]"),
            "{body}"
        );
        assert!(body.contains("[providers.deepseek]"), "{body}");
        std::fs::write(&path, body).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded, cfg);
    }

    #[test]
    fn tools_rename_parses_from_the_toml_table() {
        let _globals = process_globals();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[tools.rename]\nshell = \"run_command\"\nweb_fetch = \"browse\"\n",
        )
        .unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(
            cfg.tools.rename.get("shell").map(String::as_str),
            Some("run_command")
        );
        assert_eq!(
            cfg.tools.rename.get("web_fetch").map(String::as_str),
            Some("browse")
        );
        // The default config carries no renames.
        assert!(Config::default().tools.is_default());
    }

    #[test]
    fn tools_edit_image_roundtrips_and_hides_by_default() {
        let _globals = process_globals();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = Config::default();
        cfg.tools.edit_image = MediaToolConfig {
            base_url: Some("https://api.example.com/v1".into()),
            api_key_env: Some("EDIT_IMAGE_API_KEY".into()),
            headers: BTreeMap::from([("X-Team".to_owned(), "infra".to_owned())]),
            model: Some("image-large".into()),
            timeout_secs: Some(60),
            ..MediaToolConfig::default()
        };
        assert!(!cfg.tools.is_default());
        std::fs::write(&path, toml::to_string(&cfg).unwrap()).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded, cfg);

        let default_body = toml::to_string(&Config::default()).unwrap();
        assert!(!default_body.contains("edit_image"), "{default_body}");

        let mut only_model = Config::default();
        only_model.tools.edit_image.model = Some("image-large".into());
        assert!(!only_model.tools.is_default());
    }

    #[test]
    fn tools_generate_speech_roundtrips_and_hides_by_default() {
        let _globals = process_globals();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = Config::default();
        cfg.tools.generate_speech = SpeechToolConfig {
            endpoint: MediaToolConfig {
                base_url: Some("https://speech.example/v1".into()),
                api_key_env: Some("GENERATE_SPEECH_API_KEY".into()),
                headers: BTreeMap::from([("X-Team".to_owned(), "infra".to_owned())]),
                model: Some("speech-small".into()),
                timeout_secs: Some(90),
                ..MediaToolConfig::default()
            },
            voice: Some("alloy".into()),
        };
        assert!(!cfg.tools.is_default());
        std::fs::write(&path, toml::to_string(&cfg).unwrap()).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded, cfg);

        let default_body = toml::to_string(&Config::default()).unwrap();
        assert!(!default_body.contains("generate_speech"), "{default_body}");

        let mut only_voice = Config::default();
        only_voice.tools.generate_speech.voice = Some("alloy".into());
        assert!(!only_voice.tools.is_default());
    }

    #[test]
    fn tools_generate_speech_flat_keys_parse_beside_voice() {
        let cfg: Config = toml::from_str(
            "[tools.generate_speech]\n\
             base_url = \"https://speech.example/v1\"\n\
             model = \"speech-small\"\n\
             timeout_secs = 90\n\
             voice = \"alloy\"\n",
        )
        .unwrap();
        let speech = &cfg.tools.generate_speech;
        assert_eq!(
            speech.endpoint.base_url.as_deref(),
            Some("https://speech.example/v1")
        );
        assert_eq!(speech.endpoint.model.as_deref(), Some("speech-small"));
        assert_eq!(speech.endpoint.timeout_secs, Some(90));
        assert_eq!(speech.voice.as_deref(), Some("alloy"));
    }

    /// A voice-only table still asks for the tool, so its missing
    /// endpoint is reported; `enabled = false` is what turns it off.
    #[test]
    fn a_speech_table_is_wanted_until_disabled() {
        let speech = |toml: &str| {
            toml::from_str::<Config>(toml)
                .unwrap()
                .tools
                .generate_speech
        };
        assert!(!speech("").is_wanted());
        assert!(speech("[tools.generate_speech]\nvoice = \"alloy\"\n").is_wanted());
        assert!(
            !speech("[tools.generate_speech]\nvoice = \"alloy\"\nenabled = false\n").is_wanted()
        );
    }
}
