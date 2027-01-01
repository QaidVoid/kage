//! The ACP wire schema kage speaks, re-exported from
//! [`kage_acp_wire`].
//!
//! [`kage_acp_wire`] owns the serde-only schema so a wasm client can
//! share the exact types `kage rpc` speaks. This module re-exports it
//! under the paths the kage crates already use, and keeps the three
//! types whose shape is kage's own engine state: [`ConfigGetResult`]
//! (the live config sections), [`McpStatusUpdate`] (the engine's
//! [`McpServerStatus`]) and the [`SessionUpdate`] form that carries
//! them. Every update converts losslessly into the wire union at the
//! send boundary ([`crate::agent::send_update`]); the serde shape is
//! identical either way.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use kage_acp_wire as wire;
pub use kage_acp_wire::services;

pub use kage_acp_wire::schema::{
    UiAttachRequest, UiCommand, UiCommandArg, UiCommandRequest, UiCompleteRequest, UiCompletion,
    UiCompletions, UiDialogRequest, UiNotice, UiOutput, UiSnapshot, UiUpdate,
};
use kage_core::config::{
    AcpConfig, DesktopConfig, McpConfig, McpServer as McpServerConfig, PluginsConfig,
    ProvidersConfig, UiConfig,
};
use kage_core::permissions::PermissionsConfig;
use kage_core::protocol::McpServerStatus;

pub use kage_acp_wire::schema::{
    AcpProbe, AgentCapabilities, AgentMeta, ApprovalMeta, AuthSetRequest, AvailableCommandsUpdate,
    BlobContent, CancelNotification, ChangedFiles, ChunkMeta, ClientCapabilities,
    CloseSessionRequest, CloseSessionResponse, CompactionPhase, CompactionUpdate, ConfigGetRequest,
    ConfigOptionUpdate, ConfigSetRequest, ConfigTestRequest, ConfigTestResult, ContentBlock, Cost,
    CostStatus, CurrentModeUpdate, DiffContent, DirectoryCost, DirectoryModel, DirectoryProvider,
    DirectoryRequest, DirectoryResult, EmbeddedResource, EnvVariable, EnvironmentNotification,
    FileEdit, FoldersRequest, FoldersResult, FsCapability, FsEntry, FsKind, FsListResult, FsOp,
    FsReadResult, FsRequest, FsResult, HttpHeader, ImageSaveRequest, Implementation,
    InitializeRequest, InitializeResponse, KageAgentInfo, KageMeta, ListSessionsRequest,
    ListSessionsResponse, LoadSessionRequest, LoadSessionResponse, Marks, MarksSetRequest,
    McpCapabilities, McpProbe, McpRestartRequest, McpServer, McpServerHttp, McpServerStdio,
    McpServersUpdate, MediaReadRequest, MediaReadResponse, MessageChunk, MessagePhase,
    MessageUpdate, ModelEntry, ModelProvider, ModelUsage, ModelsResponse, NewSessionKage,
    NewSessionMeta, NewSessionRequest, NewSessionResponse, NoticeTone, NoticeUpdate, OptionEntry,
    OptionSetRequest, OptionsResponse, PROTOCOL_VERSION, PastPrompt, PermissionOption,
    PermissionOptionKind, PermissionOutcome, Plan, PlanReview, PluginRemoveRequest, ProbeModel,
    ProbeTool, ProjectAsks, ProjectChange, PromptCapabilities, PromptDelivery, PromptRef,
    PromptRequest, PromptResponse, PromptWithdrawn, ProviderProbe, ProviderRetryUpdate,
    QuestionChoice, QuestionMeta, QuestionPrompt, REGISTRY_REPLACES, RegistryCapability,
    RegistryInstallRequest, RegistryInstallResult, RegistryPackage, RegistrySearchRequest,
    RegistrySearchResult, RequestMeta, RequestPermissionRequest, RequestPermissionResponse,
    RequestPermissionResult, ResourceLink, RestoreFilesRequest, RestoreFilesResponse,
    ResumeSessionRequest, ResumeSessionResponse, RewindWhat, RunPhase, RunUpdate, SESSION_BUSY,
    SelectedOption, SentPromptsUpdate, SessionBackground, SessionCapabilities,
    SessionConfigCategory, SessionConfigKind, SessionConfigOption, SessionConfigSelectOption,
    SessionExportResponse, SessionForkRequest, SessionForkResponse, SessionHistoryRequest,
    SessionHistoryResponse, SessionInfo, SessionInfoKage, SessionInfoMeta, SessionInfoUpdate,
    SessionMode, SessionModes, SessionNotification, SessionOpt, SessionPromptsResponse,
    SessionRenameRequest, SessionReplacedUpdate, SessionRequest, SessionRewindRequest,
    SessionUndoResponse, SessionUsageResponse, SessionsChanged, SetModeRequest, SetModeResponse,
    SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, ShellRequest, ShellUpdate,
    StopReason, SubagentSessionCapabilities, SubagentState, SubagentSwarm, SubagentUpdate,
    SubagentUsage, Supported, SwarmMeta, SwarmResumeRequest, SwarmResumeResponse, TerminalRef,
    TextContent, ThemesRequest, ThemesResult, ToolCall, ToolCallContent, ToolCallMeta,
    ToolCallStatus, ToolCallUpdate, ToolCalls, ToolKind, TrustRequest, TrustResult,
    TurnFieldUpdate, TurnPhase, TurnReason, TurnUpdate, UsageMeta, UsageTokens, UsageUpdate,
    UserTheme, WithdrawRequest, parse_session_config_options,
};

/// `_kage/config/get` result: the read-only sections a settings page
/// renders. Serving them never writes `kage.config.stav`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigGetResult {
    /// Custom providers and overrides of registered providers.
    pub providers: ProvidersConfig,
    /// External MCP tool servers.
    pub mcp: McpConfig,
    /// The servers of `mcp` that the project adds or changes, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub project_servers: BTreeMap<String, ProjectServer>,
    /// Tool permission rules.
    pub permissions: PermissionsConfig,
    /// The rules of each table of `permissions` that are as the project
    /// sets them and not as the user does, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub project_rules: BTreeMap<String, Vec<String>>,
    /// Plugin loader settings.
    pub plugins: PluginsConfig,
    /// User interface settings.
    pub ui: UiConfig,
    /// External ACP agents usable as `acp:<name>`.
    #[serde(default)]
    pub acp: AcpConfig,
    /// The preferences the desktop and browser clients share, holding
    /// only those that are set.
    #[serde(default)]
    pub desktop: DesktopConfig,
    /// The marks on sessions and models. Missing when they cannot be
    /// read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marks: Option<Marks>,
    /// The names of the external ACP agents packages add to those of
    /// `acp`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub package_agents: Vec<String>,
    /// The plugin files in the plugin directory, by name.
    #[serde(default)]
    pub installed_plugins: Vec<InstalledPlugin>,
    /// The plugin directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_dir: Option<String>,
    /// Where each provider kage registers or the config defines finds
    /// its key, by provider id.
    #[serde(default)]
    pub provider_keys: BTreeMap<String, ProviderKey>,
}

/// An MCP server that is not as the user's own settings have it, because the
/// project adds or changes it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectServer {
    /// The entry of the user's own settings, which `_kage/config/set`
    /// replaces. Missing when only the project has the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own: Option<McpServerConfig>,
    /// The settings of `own` that the project changes, by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<String>,
}

/// Where one provider finds its API key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderKey {
    /// The environment variable it reads; empty when it needs no key.
    pub env: String,
    /// Where the key is now.
    pub source: KeySource,
    /// A human-friendly display name, when the engine knows one for
    /// the id; a client shows it instead of the raw id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// What the credential store holds for it, which waits while `source`
    /// is the environment variable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved: Option<SavedKey>,
}

/// What the credential store holds for a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedKey {
    /// The provider it is saved for. That is another one when the two
    /// share a key and this one has none of its own.
    pub provider: String,
    /// Whether it is a login to an account, not an API key.
    pub login: bool,
}

/// Where a provider's key is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeySource {
    /// Set in the environment variable.
    Env,
    /// Saved in the credential store.
    Auth,
    /// Nowhere: the provider is not usable until one is set.
    Missing,
    /// The provider needs no key.
    Unneeded,
}

/// One plugin in the plugin directory: a script or a package.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledPlugin {
    /// The file stem or package directory, which `kage.config.stav` names
    /// the plugin by.
    pub name: String,
    /// A package's version, from its manifest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Whether it was installed from a registry.
    #[serde(default)]
    pub from_registry: bool,
    /// Whether its directory is a link, so removing it deletes no files.
    #[serde(default)]
    pub linked: bool,
    /// Whether `plugins.disabled` (and the deprecated `enabled`
    /// allowlist) let it load.
    pub enabled: bool,
    /// The capabilities it asks for. It loads once it has them all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requests: Vec<String>,
    /// Why an enabled plugin does not load, such as a missing capability
    /// or a mistake in its files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// One MCP server's reachability, as the kage engine reports it,
/// carried by the `_kage/mcp_status` update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpStatusUpdate {
    /// Configured server name.
    pub name: String,
    /// Whether the server is usable.
    #[serde(flatten)]
    pub status: McpServerStatus,
}

/// The `sessionUpdate`-tagged update union, in the form kage's engine
/// produces. It mirrors the wire union
/// ([`kage_acp_wire::SessionUpdate`]) variant for variant; only
/// [`SessionUpdate::McpStatus`] differs, carrying the engine's own
/// [`McpServerStatus`] instead of the wire copy. The serde form is the
/// wire union, which every update converts into losslessly.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionUpdate {
    /// Echo of a user message chunk.
    UserMessageChunk(MessageChunk),
    /// Assistant text chunk.
    AgentMessageChunk(MessageChunk),
    /// Assistant reasoning chunk.
    AgentThoughtChunk(MessageChunk),
    /// A tool call started.
    ToolCall(ToolCall),
    /// A tool call's status/output changed.
    ToolCallUpdate(ToolCallUpdate),
    /// The agent's plan.
    Plan(Plan),
    /// Slash-command list changed.
    AvailableCommandsUpdate(AvailableCommandsUpdate),
    /// The active session mode changed.
    CurrentModeUpdate(CurrentModeUpdate),
    /// Context window usage changed.
    UsageUpdate(UsageUpdate),
    /// Session metadata (title, activity time) changed.
    SessionInfoUpdate(SessionInfoUpdate),
    /// The session's config options changed.
    ConfigOptionUpdate(ConfigOptionUpdate),
    /// A subagent was announced or changed (draft RFD PR #1992).
    SubagentUpdate(SubagentUpdate),
    /// A turn of the running prompt began or ended.
    Turn(TurnUpdate),
    /// A run of the session began or ended.
    Run(RunUpdate),
    /// A package set or removed a field of a turn that ended.
    TurnField(TurnFieldUpdate),
    /// A provider message attempt began or committed.
    Message(MessageUpdate),
    /// A failed provider attempt is about to be retried.
    ProviderRetry(ProviderRetryUpdate),
    /// A message for the user outside the conversation.
    Notice(NoticeUpdate),
    /// Older context turns were summarized.
    Compaction(CompactionUpdate),
    /// An MCP server's reachability changed.
    McpStatus(McpStatusUpdate),
    /// The conversation was replaced in place.
    SessionReplaced(SessionReplacedUpdate),
    /// A user shell command's progress.
    Shell(ShellUpdate),
    /// A pending prompt was taken back.
    PromptWithdrawn(PromptWithdrawn),
    /// What became of the prompts a client asked about.
    SentPrompts(SentPromptsUpdate),
    /// The session's MCP catalog.
    McpServers(McpServersUpdate),
    /// Any update kind kage does not know. Never sent.
    Unknown,
}

impl From<SessionUpdate> for wire::SessionUpdate {
    fn from(update: SessionUpdate) -> Self {
        match update {
            SessionUpdate::UserMessageChunk(update) => Self::UserMessageChunk(update),
            SessionUpdate::AgentMessageChunk(update) => Self::AgentMessageChunk(update),
            SessionUpdate::AgentThoughtChunk(update) => Self::AgentThoughtChunk(update),
            SessionUpdate::ToolCall(update) => Self::ToolCall(update),
            SessionUpdate::ToolCallUpdate(update) => Self::ToolCallUpdate(update),
            SessionUpdate::Plan(update) => Self::Plan(update),
            SessionUpdate::AvailableCommandsUpdate(update) => Self::AvailableCommandsUpdate(update),
            SessionUpdate::CurrentModeUpdate(update) => Self::CurrentModeUpdate(update),
            SessionUpdate::UsageUpdate(update) => Self::UsageUpdate(update),
            SessionUpdate::SessionInfoUpdate(update) => Self::SessionInfoUpdate(update),
            SessionUpdate::ConfigOptionUpdate(update) => Self::ConfigOptionUpdate(update),
            SessionUpdate::SubagentUpdate(update) => Self::SubagentUpdate(update),
            SessionUpdate::Turn(update) => Self::Turn(update),
            SessionUpdate::Run(update) => Self::Run(update),
            SessionUpdate::TurnField(update) => Self::TurnField(update),
            SessionUpdate::Message(update) => Self::Message(update),
            SessionUpdate::ProviderRetry(update) => Self::ProviderRetry(update),
            SessionUpdate::Notice(update) => Self::Notice(update),
            SessionUpdate::Compaction(update) => Self::Compaction(update),
            SessionUpdate::McpStatus(update) => Self::McpStatus(update.into()),
            SessionUpdate::SessionReplaced(update) => Self::SessionReplaced(update),
            SessionUpdate::Shell(update) => Self::Shell(update),
            SessionUpdate::PromptWithdrawn(update) => Self::PromptWithdrawn(update),
            SessionUpdate::SentPrompts(update) => Self::SentPrompts(update),
            SessionUpdate::McpServers(update) => Self::McpServers(update),
            SessionUpdate::Unknown => Self::Unknown,
        }
    }
}

impl From<McpStatusUpdate> for wire::McpStatusUpdate {
    fn from(update: McpStatusUpdate) -> Self {
        let status = match update.status {
            McpServerStatus::Connected => wire::McpServerStatus::Connected,
            McpServerStatus::Starting => wire::McpServerStatus::Starting,
            McpServerStatus::Failed { error } => wire::McpServerStatus::Failed { error },
            McpServerStatus::NeedsAuth => wire::McpServerStatus::NeedsAuth,
        };
        Self {
            name: update.name,
            status,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip<T>(value: &T, json: serde_json::Value)
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let encoded = serde_json::to_value(value).unwrap();
        assert_eq!(encoded, json, "serialized shape must match the spec");
        let decoded: T = serde_json::from_value(json).unwrap();
        assert_eq!(&decoded, value, "round-trip must be lossless");
    }

    #[test]
    fn config_get_shapes() {
        roundtrip(&ConfigGetRequest::default(), serde_json::json!({}));
        let value = serde_json::to_value(ConfigGetResult::default()).unwrap();
        for section in ["providers", "mcp", "permissions", "plugins", "ui"] {
            assert!(value.get(section).is_some(), "{section} must be present");
        }
        let back: ConfigGetResult = serde_json::from_value(value).unwrap();
        assert_eq!(back, ConfigGetResult::default());
    }

    /// The engine's `_kage/mcp_status` updates reach the wire union
    /// with the serde shape unchanged.
    #[test]
    fn mcp_status_updates_convert_to_the_wire_shape() {
        let cases = [
            (
                "fs",
                McpServerStatus::Connected,
                serde_json::json!({"sessionUpdate": "_kage/mcp_status", "name": "fs", "status": "connected"}),
            ),
            (
                "db",
                McpServerStatus::Failed {
                    error: "spawn failed".to_owned(),
                },
                serde_json::json!({"sessionUpdate": "_kage/mcp_status", "name": "db", "status": "failed", "error": "spawn failed"}),
            ),
            (
                "api",
                McpServerStatus::NeedsAuth,
                serde_json::json!({"sessionUpdate": "_kage/mcp_status", "name": "api", "status": "needs_auth"}),
            ),
        ];
        for (name, status, json) in cases {
            let update = SessionUpdate::McpStatus(McpStatusUpdate {
                name: name.to_owned(),
                status,
            });
            let wire_update: wire::SessionUpdate = update.into();
            assert_eq!(serde_json::to_value(wire_update).unwrap(), json);
        }
    }
    #[test]
    fn attempt_updates_convert_to_the_wire_shape() {
        let message: wire::SessionUpdate = SessionUpdate::Message(MessageUpdate {
            message_id: "m1".into(),
            phase: MessagePhase::Start,
        })
        .into();
        assert_eq!(
            serde_json::to_value(message).unwrap(),
            serde_json::json!({
                "sessionUpdate": "_kage/message", "messageId": "m1", "phase": "start"
            })
        );
        let retry: wire::SessionUpdate = SessionUpdate::ProviderRetry(ProviderRetryUpdate {
            message_id: Some("m1".into()),
            attempt: 1,
            max_attempts: 4,
            wait_secs: 0,
            wait_ms: 250,
            requested_secs: None,
            error: "busy".into(),
        })
        .into();
        assert_eq!(
            serde_json::to_value(retry).unwrap(),
            serde_json::json!({
                "sessionUpdate": "_kage/provider_retry", "messageId": "m1", "attempt": 1,
                "maxAttempts": 4, "waitSecs": 0, "waitMs": 250, "error": "busy"
            })
        );
    }
}
