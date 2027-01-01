//! The ACP v1 wire schema: every request, response, notification and
//! update type exchanged on the `initialize` and `session/*` methods,
//! plus the `_kage/*` extensions kage adds (turn, notice, compaction,
//! `mcp_status`, `fs`, config get, steer).
//!
//! Field names are `camelCase` and update/content tags are
//! `snake_case`, matching the published ACP schema. Internally-tagged
//! enums wrap a per-variant `camelCase` struct so the discriminant
//! (`sessionUpdate`, `type`, `outcome`) sits beside the struct's
//! fields exactly as the spec shows.
//!
//! Only the surface kage needs is modelled; unknown optional fields
//! are tolerated on the way in and omitted on the way out, and an
//! unknown `sessionUpdate` kind parses as [`SessionUpdate::Unknown`].

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// ACP protocol version kage implements.
pub const PROTOCOL_VERSION: i64 = 1;

/// Name/version pair exchanged in `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Implementation {
    /// Program name.
    pub name: String,
    /// Optional display title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Program version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Client-side filesystem capability flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCapability {
    /// Client can serve `fs/read_text_file`.
    #[serde(default)]
    pub read_text_file: bool,
    /// Client can serve `fs/write_text_file`.
    #[serde(default)]
    pub write_text_file: bool,
}

/// What the client can do for the agent.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientCapabilities {
    /// Filesystem capabilities.
    #[serde(default)]
    pub fs: FsCapability,
    /// Client can serve `terminal/*`.
    #[serde(default)]
    pub terminal: bool,
    /// The draft subagents capability (RFD PR #1992), kept raw because
    /// its shape may still change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagents: Option<serde_json::Value>,
    /// Extension facts; kage's own live under `kage`.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<ClientMeta>,
}

/// The `_meta` of [`ClientCapabilities`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ClientMeta {
    /// What a kage client asks of the sessions it opens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kage: Option<KageClientCapabilities>,
}

/// What a kage client asks of the sessions it opens, under
/// `clientCapabilities._meta.kage`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KageClientCapabilities {
    /// Optional versioned services for this connection. Missing or
    /// incompatible offers do not affect base ACP.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::services::read_offer"
    )]
    pub services: Option<crate::services::Offer>,
    /// The client reads typed display details on tool content. Missing
    /// or incompatible offers do not affect base ACP.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::services::read_offer"
    )]
    pub display: Option<crate::display::Offer>,
    /// The client runs package handlers the host asks it to, when both
    /// sides also negotiate the service for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plugin_host: bool,
    /// The client can discard provisional message output after a provider retry.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub attempt_output: bool,
    /// The most transcript items the client shows. Opening a recorded
    /// session then replays only its latest items, at most this many and
    /// never starting on a tool result, after a `_kage/notice` saying how
    /// many earlier prompts were left out. Unset replays the whole
    /// transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_window: Option<u32>,
}

impl ClientCapabilities {
    /// Whether the client understands `subagent_update` and child
    /// sessions: any advertised value other than `false`.
    #[must_use]
    pub fn supports_subagents(&self) -> bool {
        self.subagents
            .as_ref()
            .is_some_and(|v| *v != serde_json::Value::Bool(false))
    }

    /// Whether the client runs package handlers the host asks it to.
    #[must_use]
    pub fn hosts_plugins(&self) -> bool {
        self.meta
            .as_ref()
            .and_then(|meta| meta.kage.as_ref())
            .is_some_and(|kage| kage.plugin_host)
    }

    /// Whether the client understands message attempts and structured provider retries.
    #[must_use]
    pub fn supports_attempt_output(&self) -> bool {
        self.meta
            .as_ref()
            .and_then(|meta| meta.kage.as_ref())
            .is_some_and(|kage| kage.attempt_output)
    }

    /// The most transcript items the client shows, when it says.
    #[must_use]
    pub fn history_window(&self) -> Option<u32> {
        self.meta
            .as_ref()
            .and_then(|meta| meta.kage.as_ref())
            .and_then(|kage| kage.history_window)
    }
}

/// Prompt content kinds the agent accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptCapabilities {
    /// Accepts image content blocks.
    #[serde(default)]
    pub image: bool,
    /// Accepts audio content blocks.
    #[serde(default)]
    pub audio: bool,
    /// Accepts embedded `resource` context.
    #[serde(default)]
    pub embedded_context: bool,
}

/// What the agent can do.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilities {
    /// Agent implements `session/load`.
    #[serde(default)]
    pub load_session: bool,
    /// Agent steers a running prompt at its next turn boundary when a
    /// `session/prompt` arrives marked [`PromptDelivery::Steer`].
    #[serde(default)]
    pub steer: bool,
    /// Prompt content the agent accepts.
    #[serde(default)]
    pub prompt_capabilities: PromptCapabilities,
    /// MCP transports the agent can connect to from `mcpServers`.
    #[serde(default)]
    pub mcp_capabilities: McpCapabilities,
    /// Optional session methods the agent implements.
    #[serde(default)]
    pub session_capabilities: SessionCapabilities,
}

/// MCP transports the agent accepts in `mcpServers` (stdio is always
/// supported).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct McpCapabilities {
    /// Accepts `http` servers.
    #[serde(default)]
    pub http: bool,
    /// Accepts `sse` servers.
    #[serde(default)]
    pub sse: bool,
}

/// Optional session methods. Each is an empty object when supported
/// and omitted otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionCapabilities {
    /// Agent implements `session/list`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list: Option<Supported>,
    /// Agent implements `session/resume`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<Supported>,
    /// Agent implements `session/close`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close: Option<Supported>,
}

/// An empty capability object whose presence means supported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Supported {}

/// `initialize` request params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeRequest {
    /// Highest protocol version the client speaks.
    pub protocol_version: i64,
    /// Client capabilities.
    #[serde(default)]
    pub client_capabilities: ClientCapabilities,
    /// Optional client identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_info: Option<Implementation>,
}

/// `initialize` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResponse {
    /// Negotiated protocol version.
    pub protocol_version: i64,
    /// Agent capabilities.
    pub agent_capabilities: AgentCapabilities,
    /// Optional agent identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_info: Option<Implementation>,
    /// Supported auth methods (empty: no auth).
    #[serde(default)]
    pub auth_methods: Vec<serde_json::Value>,
    /// Extension facts; kage's own live under `kage`.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<AgentMeta>,
}

/// The `_meta` of [`InitializeResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AgentMeta {
    /// What a kage agent tells its clients about itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kage: Option<KageAgentInfo>,
}

/// What a kage agent tells its clients about itself, under
/// `_meta.kage` of the `initialize` result.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KageAgentInfo {
    /// Optional versioned services for this connection. Missing or
    /// incompatible offers do not affect base ACP.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::services::read_offer"
    )]
    pub services: Option<crate::services::Offer>,
    /// The agent can add typed display details to tool content. Missing
    /// or incompatible offers do not affect base ACP.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::services::read_offer"
    )]
    pub display: Option<crate::display::Offer>,
    /// The directory a session opened with an empty `cwd` runs in: the
    /// server's working directory. A client that knows no directory of
    /// its own, such as a browser, names its sessions' project by it.
    /// Absent when the server was started in no project, as one that
    /// several clients share is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The config options a new session opens with, so a client can
    /// show the default model, thinking level and mode before it opens
    /// one. Unfamiliar control types are omitted.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_session_config_options"
    )]
    pub config_options: Vec<SessionConfigOption>,
    /// Whether the host accepts configured external agents at session creation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub external_sessions: bool,
}

/// `session/new` request params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewSessionRequest {
    /// Working directory for the session (absolute path).
    pub cwd: String,
    /// MCP servers the client wants the session connected to.
    #[serde(default)]
    pub mcp_servers: Vec<McpServer>,
    /// Extension facts, under `_meta`.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<NewSessionMeta>,
}

/// The `_meta` of [`NewSessionRequest`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NewSessionMeta {
    /// What a kage client asks of this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kage: Option<NewSessionKage>,
}

/// What a kage client asks of one session, under
/// `session/new`'s `_meta.kage`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewSessionKage {
    /// How the session treats a background agent's result while it is
    /// idle. Unset keeps the host's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<SessionBackground>,
    /// The permission mode the session starts in, by its id. Unset is
    /// the configured one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    /// The session is left unrecorded. Unset keeps the host's default
    /// of recording every session.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_record: bool,
    /// The system role the session starts with, replacing the host's
    /// own. Skills and context the host adds still follow it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// Loop settings and the thinking level, as the client's option
    /// store holds them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opt: Option<SessionOpt>,
    /// The most tokens one provider answer may carry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    /// Name of a configured external agent, not an executable command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_agent: Option<String>,
    /// The model the session opens on, as `provider/model`. Unset, or
    /// one the host cannot run, keeps the host's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The ids of prompts an earlier connection sent and lost before they
    /// were answered. A kage host that opens the session says what became
    /// of them in a [`SentPromptsUpdate`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sent_prompts: Vec<String>,
}

/// How a session treats a background agent's result that arrives
/// while it is idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionBackground {
    /// Start a run to read the result.
    Wake,
    /// Keep the result until the next prompt starts a run.
    Hold,
}

/// The loop settings a client asks one session to run with, under
/// `_meta.kage.opt`. Every field the client leaves out keeps the
/// host's own value.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionOpt {
    /// The context fraction a run compacts at, unless its reserve triggers earlier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_threshold: Option<f64>,
    /// Tokens reserved before automatic compaction. Zero disables this trigger.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_reserve_tokens: Option<i64>,
    /// How often a failed provider call retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_provider_retries: Option<i64>,
    /// The thinking level the session runs with, `auto` for the
    /// model's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
}

/// `session/new` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewSessionResponse {
    /// Opaque session id the client uses on later calls.
    pub session_id: String,
    /// The session's config options, if the agent offers any. Unfamiliar
    /// control types are omitted and unfamiliar categories are treated as absent.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_session_config_options"
    )]
    pub config_options: Vec<SessionConfigOption>,
    /// The session's modes, when the agent offers the standard surface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modes: Option<SessionModes>,
}

/// `session/load` request params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadSessionRequest {
    /// Session to replay.
    pub session_id: String,
    /// Working directory.
    pub cwd: String,
    /// MCP servers the client wants the session connected to.
    #[serde(default)]
    pub mcp_servers: Vec<McpServer>,
    /// Extension facts, under `_meta`, read the same way a
    /// `session/new`'s are.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<NewSessionMeta>,
}

/// `session/load` result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadSessionResponse {
    /// The session's config options, if the agent offers any. Unfamiliar
    /// control types are omitted and unfamiliar categories are treated as absent.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_session_config_options"
    )]
    pub config_options: Vec<SessionConfigOption>,
    /// The session's modes, when the agent offers the standard surface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modes: Option<SessionModes>,
}

/// `session/resume` request params: reopen a session without replay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeSessionRequest {
    /// Session to reopen.
    pub session_id: String,
    /// Working directory.
    pub cwd: String,
    /// MCP servers the client wants the session connected to.
    #[serde(default)]
    pub mcp_servers: Vec<McpServer>,
    /// Extension facts, under `_meta`, read the same way a
    /// `session/new`'s are.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<NewSessionMeta>,
}

/// `session/resume` result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeSessionResponse {
    /// The session's config options, if the agent offers any. Unfamiliar
    /// control types are omitted and unfamiliar categories are treated as absent.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_session_config_options"
    )]
    pub config_options: Vec<SessionConfigOption>,
    /// The session's modes, when the agent offers the standard surface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modes: Option<SessionModes>,
}

/// `session/close` request params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloseSessionRequest {
    /// Session the connection releases.
    pub session_id: String,
}

/// `session/close` result.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseSessionResponse {}

/// `session/list` request params.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListSessionsRequest {
    /// Only sessions recorded in this working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Opaque cursor from a previous page's `nextCursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// `session/list` result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListSessionsResponse {
    /// One page of sessions.
    pub sessions: Vec<SessionInfo>,
    /// Cursor for the next page, absent on the last one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// One entry of a `session/list` page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    /// Session id, usable with `session/load` and `session/resume`.
    pub session_id: String,
    /// Working directory the session was recorded in.
    pub cwd: String,
    /// Display title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// ISO 8601 time of the last activity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// kage's facts about the session, under `_meta.kage`.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<SessionInfoMeta>,
}

/// The `_meta` of a listed session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfoMeta {
    /// kage's facts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kage: Option<SessionInfoKage>,
}

/// kage's facts about a listed session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfoKage {
    /// The session this one was forked from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    /// The configured external ACP agent that owns this session, which
    /// takes no kage model, mode or plan changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_agent: Option<String>,
}

/// `session/set_config_option` request params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetSessionConfigOptionRequest {
    /// Target session.
    pub session_id: String,
    /// The [`SessionConfigOption::id`] to change.
    pub config_id: String,
    /// The chosen [`SessionConfigSelectOption::value`].
    pub value: String,
}

/// `session/set_config_option` result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetSessionConfigOptionResponse {
    /// Config options after the change, when the answer names any. An
    /// answer without the field confirms nothing about the options.
    /// Unfamiliar control types are omitted and unfamiliar categories
    /// are treated as absent.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_session_config_options"
    )]
    pub config_options: Option<Vec<SessionConfigOption>>,
}

/// `_kage/config/get` and `_kage/options/list` request params.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigGetRequest {
    /// The session whose workdir the configuration is read for. Without
    /// one, or for an unknown session, the server's own directory is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Whether an MCP server is usable, as reported by the
/// `_kage/mcp_status` update.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum McpServerStatus {
    /// The server is live.
    Connected,
    /// The server is configured but has not been spawned yet. A host
    /// that opens its UI first resolves this to `connected` or
    /// `failed` once it starts MCP.
    Starting,
    /// The server failed to start or its transport died.
    Failed {
        /// The spawn, handshake or crash error.
        error: String,
    },
    /// The server needs an OAuth login before it can connect.
    NeedsAuth,
    /// A status this side does not know.
    #[serde(other)]
    Unknown,
}

/// One MCP server's reachability, carried by the `_kage/mcp_status`
/// update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpStatusUpdate {
    /// Configured server name.
    pub name: String,
    /// Whether the server is usable.
    #[serde(flatten)]
    pub status: McpServerStatus,
}

/// `_kage/swarm/resume` request params: continue children of an
/// earlier `swarm` call of the session, whether they failed or never
/// ran. The children re-announce under the call and batch place they
/// first had and stream on their own sessions like any other member.
/// Once all have reported, the session gets a notice with the counts
/// and its next turn reads their results. A child that is not a swarm
/// child of the session, or is still working, refuses the request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwarmResumeRequest {
    /// Session whose swarm children continue.
    pub session_id: String,
    /// Child session id to a follow-up prompt. An empty prompt
    /// continues the child's task with a short nudge.
    pub members: BTreeMap<String, String>,
}

/// `_kage/swarm/resume` result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwarmResumeResponse {
    /// The children the engine checked and attached, in map order.
    pub resumed: Vec<String>,
}

/// A prompt of a session, named by its text and how many earlier
/// prompts carried the same text, so a client finds it without knowing
/// the session's entry ids. A prompt without a text block, such as an
/// image-only message, is named by the absent text: `occurrence`
/// counts the earlier textless prompts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptRef {
    /// The prompt's first text block, as typed. Absent names a prompt
    /// with no text block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// How many earlier prompts of the session were the same kind with
    /// the same text.
    #[serde(default)]
    pub occurrence: u32,
    /// How many later prompts of the session were the same kind with the
    /// same text. A client that shows only the session's latest window
    /// knows every later prompt but not every earlier one, so the agent
    /// counts from the end when this is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub later: Option<u32>,
}

/// `_kage/session/fork` request params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionForkRequest {
    /// The session to copy.
    pub session_id: String,
    /// Copy only what came before this prompt. Absent copies the whole
    /// session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<PromptRef>,
    /// Copy through the entry whose id starts with this, such as a
    /// prompt's `at` from `_kage/session/prompts`. Ignored when `before`
    /// is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

/// `_kage/session/fork` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionForkResponse {
    /// The copy, a recorded session `session/load` opens.
    pub session_id: String,
    /// The source ended in a torn trailing line that the copy leaves
    /// behind, so the copy is shorter than the source's bytes.
    #[serde(default)]
    pub truncated: bool,
}

/// `_kage/ui/attach` request params: a client that draws the plugin UI of
/// the project at `cwd`, which keeps that project's plugins loaded while
/// the client is attached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiAttachRequest {
    /// The project's working directory.
    pub cwd: String,
    /// The attachment's id, one per attach request. A connection
    /// refuses an attach whose id is not newer than the newest one it
    /// processed, so a watcher a newer attach replaced can never be
    /// followed by a stale one.
    pub attach_id: u64,
    /// The session whose plugin runtime the UI draws, pinning the UI
    /// to the runtime the session opened with. `None` follows the
    /// project's latest loaded runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// The plugin UI a project declares, as `_kage/ui/attach` answers it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiSnapshot {
    /// Counts this connection's snapshot and updates: an update applies
    /// only on top of the snapshot or update one generation before it.
    pub generation: u64,
    /// Every key mapping, in table order: `{ mode, lhs, rhs, desc?, group?,
    /// owner }`, where `rhs` is `{ kind: "action", name, arg? }`,
    /// `{ kind: "command", line }` or `{ kind: "nop" }`.
    pub keymap: Vec<serde_json::Value>,
    /// The keys of the desktop app, in the shape of `keymap`. Each is a
    /// single key press that the app can run. A host that does not know
    /// them leaves this out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub desktop_keymap: Vec<serde_json::Value>,
    /// The highlight table: `{ base, overrides, theme, transparent }`,
    /// each group `{ fg?, bg?, bold, italic, underline, dim, reverse,
    /// link? }`.
    pub highlights: serde_json::Value,
    /// Every engine and UI option by name, with its current value.
    pub options: BTreeMap<String, serde_json::Value>,
    /// Where each option's value came from: `default`, `file`,
    /// `runtime` or `package`.
    pub option_sources: BTreeMap<String, String>,
    /// The commands plugins registered or override.
    pub commands: Vec<UiCommand>,
    /// Status line entries plugins set, by key.
    pub status: BTreeMap<String, String>,
    /// The regions of the terminal UI plugins lay out, by slot name:
    /// `{ left?, right?, sep?, lines?, rows? }`, where an item is
    /// `{ segment: name }` or `{ span: { text, hl?, fg?, bg?, bold, dim,
    /// italic, underline } }`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub slots: BTreeMap<String, serde_json::Value>,
    /// The block kinds plugins render.
    pub block_kinds: Vec<String>,
    /// Whether a plugin completes input, so a client asks before showing
    /// its own completions.
    pub autocomplete: bool,
    /// Whether a plugin watches terminal input, so a client asks before
    /// acting on a key.
    pub terminal_hooks: bool,
}

/// `_kage/ui/command` request params: run a plugin command for the
/// client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiCommandRequest {
    /// The project whose plugins run it.
    pub cwd: String,
    /// The client's session the command runs for, if it has one open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The command's name or one of its aliases.
    pub name: String,
    /// The rest of the command line, its arguments.
    #[serde(default)]
    pub args: String,
}

/// `_kage/ui/complete` request params: what packages offer to follow a
/// draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiCompleteRequest {
    /// The project whose packages are asked.
    pub cwd: String,
    /// The client's session the draft is for, if it has one open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The draft before the cursor.
    pub text: String,
}

/// What packages offer to follow a draft, best first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiCompletions {
    /// The offers. None means the client shows its own.
    pub items: Vec<UiCompletion>,
}

/// One text that could follow a draft.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiCompletion {
    /// The text to insert.
    pub value: String,
    /// What a list shows, or empty for the value.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// What a list shows beside it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    /// The end of the draft before the cursor that the value replaces.
    /// Absent, it is the last word.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<String>,
}

/// What a plugin command produced, for the client that ran it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiOutput {
    /// Text to show; empty when there is nothing to show.
    pub text: String,
    /// Whether the handler reported a failure.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
    /// Text to insert into the prompt draft.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub insert: String,
}

/// `_kage/ui/dialog` params: a request the agent makes of the client that
/// ran a plugin command or key mapping, to show a dialog. The answer is
/// the dialog's value, or `null` when the user dismissed it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiDialogRequest {
    /// `ui.select`, `ui.confirm`, `ui.input` or `ui.editor`.
    pub kind: String,
    /// The dialog's fields, as the plugin passed them.
    pub payload: serde_json::Value,
}

/// `_kage/ui/update` params: what changed in the plugin UI of the project
/// a client attached to, and what packages told the user meanwhile. Absent
/// fields did not change.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiUpdate {
    /// The project.
    pub cwd: String,
    /// The attachment this update belongs to, the `attachId` of the
    /// `_kage/ui/attach` that started its watcher. A client applies
    /// only the updates of the attachment it holds or waits for.
    pub attach_id: u64,
    /// One more than the generation it applies on top of.
    pub generation: u64,
    /// The whole keymap, when it changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keymap: Option<Vec<serde_json::Value>>,
    /// The whole keymap of the desktop app, when it changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_keymap: Option<Vec<serde_json::Value>>,
    /// The highlight table, when it changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlights: Option<serde_json::Value>,
    /// Every option, when one changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<BTreeMap<String, serde_json::Value>>,
    /// Every option's source, when one changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_sources: Option<BTreeMap<String, String>>,
    /// Every command, when they changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commands: Option<Vec<UiCommand>>,
    /// The whole status, when it changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<BTreeMap<String, String>>,
    /// The slots plugins lay out, when one changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slots: Option<BTreeMap<String, serde_json::Value>>,
    /// The rendered block kinds, when they changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_kinds: Option<Vec<String>>,
    /// Whether a plugin completes input, when that changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autocomplete: Option<bool>,
    /// Whether a plugin watches terminal input, when that changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_hooks: Option<bool>,
    /// What packages told the user since the last update.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<UiNotice>,
}

/// One message of a package for the user, or a failure of a package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiNotice {
    /// How serious it is.
    pub tone: NoticeTone,
    /// The message.
    pub text: String,
}

/// One command a plugin registered, or a built-in command it overrides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiCommand {
    /// The command's name, without the `/`.
    pub name: String,
    /// Other names that run it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// What it does.
    pub description: String,
    /// Its arguments, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<UiCommandArg>,
    /// Whether it replaces a built-in command of the same name.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub overrides: bool,
}

/// One argument of a [`UiCommand`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum UiCommandArg {
    /// Free text to the end of the line.
    Text {
        /// Parameter name.
        name: String,
        /// Whether it may be left out.
        optional: bool,
        /// Placeholder for inline help.
        hint: String,
    },
    /// One of fixed values.
    Choice {
        /// Parameter name.
        name: String,
        /// The values it accepts.
        values: Vec<String>,
        /// Whether it may be left out.
        optional: bool,
    },
    /// A file path.
    Path {
        /// Parameter name.
        name: String,
        /// Whether it may be left out.
        optional: bool,
    },
    /// A session id.
    Session {
        /// Parameter name.
        name: String,
        /// Whether it may be left out.
        optional: bool,
    },
    /// A boolean flag.
    Flag {
        /// Parameter name.
        name: String,
    },
    /// An argument kind this side does not know.
    #[serde(other)]
    Unknown,
}

/// `_kage/shell` request params: a shell command the user typed, run in
/// the session's directory and environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellRequest {
    /// The session to run it in.
    pub session_id: String,
    /// The command line.
    pub command: String,
}

/// `_kage/prompt/withdraw` request params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WithdrawRequest {
    /// The session whose pending prompt to take back.
    pub session_id: String,
    /// Which queue to take it from.
    pub delivery: PromptDelivery,
}

/// The `_kage/prompt/withdraw` result, and the `_kage/prompt_withdrawn`
/// update every client gets, also for each steer a cancel left pending.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptWithdrawn {
    /// The queue the prompt came from.
    pub delivery: PromptDelivery,
    /// The prompt taken back, empty when nothing was pending.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<ContentBlock>,
}

/// The `_kage/sent_prompts` update, sent while a session opens whose
/// request named prompts in [`NewSessionKage::sent_prompts`]. A prompt in
/// neither list was read by the model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SentPromptsUpdate {
    /// The prompts that still wait for their turn, which from now on
    /// belong to the connection that asked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<String>,
    /// The prompts that never arrived, or were taken back since.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lost: Vec<String>,
}

/// `_kage/mcp/restart` request params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpRestartRequest {
    /// The session whose server to restart.
    pub session_id: String,
    /// The configured server name.
    pub server: String,
}

/// The `_kage/shell` update: a user shell command's progress, sent to
/// every client showing the session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellUpdate {
    /// The command line.
    pub command: String,
    /// Whether the command has ended.
    pub finished: bool,
    /// While it runs: the last lines of its output so far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<String>,
    /// Once finished: its combined, truncated output, which the model
    /// sees on the next turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// Once finished: the exit code, absent when a signal ended it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

/// The `_kage/mcp_servers` update: every MCP server of the session with
/// what it offers, sent when the catalog changes. Each server is
/// `{ name, status, error?, tools, resources, templates, prompts }`, in the
/// shape kage's engine reports.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServersUpdate {
    /// The servers, in registration order.
    pub servers: Vec<serde_json::Value>,
}

/// `_kage/session/rewind` request params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRewindRequest {
    /// The session to rewind.
    pub session_id: String,
    /// The entry id, or a prefix of it, of the prompt to drop: an `at`
    /// from `_kage/session/prompts`. Ignored when `before` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// The prompt to drop, named by its text, for a client that knows
    /// no entry ids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<PromptRef>,
    /// What goes back to before the prompt.
    #[serde(default)]
    pub what: RewindWhat,
    /// What to do with files that changed since.
    #[serde(default)]
    pub changed: ChangedFiles,
}

/// What a rewind takes back.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RewindWhat {
    /// The prompt and what followed it. The files stay as they are.
    #[default]
    Conversation,
    /// The files the turns from the prompt on changed. The conversation
    /// stays as it is.
    Files,
    /// Both.
    Both,
}

/// `_kage/session/undo` and `_kage/session/rewind` result.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionUndoResponse {
    /// The prompt the undo or rewind dropped, for the client to put
    /// back into its editor.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prompt: Vec<ContentBlock>,
    /// The files the rewind wrote or removed, relative to the project.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// The files left alone because they changed since. With
    /// [`ChangedFiles::Ask`] nothing at all was rewound when there are
    /// any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<String>,
    /// Why the files stayed as they were, when the conversation went back
    /// without them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_error: Option<String>,
}

/// `_kage/session/restore` request params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreFilesRequest {
    /// The session whose last turn to restore.
    pub session_id: String,
    /// Take back the last restore instead.
    #[serde(default)]
    pub redo: bool,
    /// What to do with files that changed since.
    #[serde(default)]
    pub changed: ChangedFiles,
}

/// What a restore does with a file that changed since the turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangedFiles {
    /// Write nothing at all, and answer with the files.
    #[default]
    Ask,
    /// Leave it as it is and restore the others.
    Keep,
    /// Restore it too.
    Overwrite,
}

/// `_kage/session/restore` result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreFilesResponse {
    /// The files that were written or removed, relative to the project.
    pub files: Vec<String>,
    /// The files left alone because they changed since. With
    /// [`ChangedFiles::Ask`] nothing was written when there are any.
    pub changed: Vec<String>,
}

/// `_kage/session/prompts` result.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPromptsResponse {
    /// Every user prompt of the conversation, oldest first.
    pub prompts: Vec<PastPrompt>,
}

/// `_kage/session/usage` result: what a recorded session spent and did,
/// rebuilt from its file. Its agents count in their own sessions.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionUsageResponse {
    /// Tokens and cost per model, by the model each request ran.
    pub models: Vec<ModelUsage>,
    /// Prompts the user sent.
    pub prompts: u32,
    /// Tool calls per tool, most called first.
    pub tools: Vec<ToolCalls>,
    /// Times the conversation was compacted.
    pub compactions: u32,
    /// Milliseconds spent waiting on models.
    pub model_ms: u64,
    /// Milliseconds the session was busy, on models or in tools,
    /// leaving out the pauses before the user's prompts.
    pub busy_ms: u64,
    /// When the session started, in RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    /// Lines changed per file by successful `edit` and `write` calls,
    /// most changed first. A `write` counts its lines as added.
    pub edits: Vec<FileEdit>,
}

/// One model's tokens and cost in a [`SessionUsageResponse`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelUsage {
    /// The provider-qualified model id.
    pub model: String,
    /// Prompt tokens, cache reads aside.
    pub input: u64,
    /// Completion tokens.
    pub output: u64,
    /// Prompt tokens read from the provider's cache.
    pub cache_read: u64,
    /// Prompt tokens written to the provider's cache.
    pub cache_write: u64,
    /// Spend in USD, where the model is priced.
    pub cost: f64,
    /// Pricing quality of `cost`.
    #[serde(default, skip_serializing_if = "CostStatus::is_recorded")]
    pub cost_status: CostStatus,
}

/// How often one tool was called, in a [`SessionUsageResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCalls {
    /// The tool's name.
    pub tool: String,
    /// Calls made to it.
    pub calls: u32,
}

/// The lines one file gained and lost, in a [`SessionUsageResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileEdit {
    /// The file as the calls named it.
    pub path: String,
    /// Lines added.
    pub added: u64,
    /// Lines removed.
    pub removed: u64,
}

/// `_kage/session/history` params: one page of a recorded session's
/// transcript, read backwards from `cursor` or from the end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHistoryRequest {
    /// The session to read.
    pub session_id: String,
    /// Where to stop, as a previous answer's cursor named it. Omit for
    /// the newest page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<u64>,
    /// The most transcript items to return. The agent caps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// `_kage/session/history` result: one page of transcript updates,
/// oldest first, and where the next older page starts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHistoryResponse {
    /// The page's updates, oldest first.
    pub updates: Vec<SessionUpdate>,
    /// The cursor of the next older page, or `None` when the page
    /// reached the start of the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<u64>,
}

/// One past user prompt a session can be rewound to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PastPrompt {
    /// The prompt's entry id, the `at` of `_kage/session/rewind` and
    /// `_kage/session/fork`.
    pub at: String,
    /// The prompt as it was sent.
    pub prompt: Vec<ContentBlock>,
    /// The files its turn changed that can be put back, relative to the
    /// project.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
}

/// The `_kage/session_replaced` update: the session's conversation was
/// replaced, by an undo or a rewind. A client drops what it shows for
/// the session; the conversation as it now stands follows as ordinary
/// updates, as after `session/load`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionReplacedUpdate {
    /// The session's title, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// `_kage/session/export`, `_kage/session/compact`, `_kage/session/undo`,
/// `_kage/session/prompts` and `_kage/session/delete` request params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRequest {
    /// The session to act on.
    pub session_id: String,
}

/// One engine option, as `_kage/options/list` reports it: the settings
/// a client can change through `_kage/options/set`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionEntry {
    /// The option name.
    pub name: String,
    /// The dotted `kage.config.stav` key it writes.
    pub toml: String,
    /// One-line description.
    pub doc: String,
    /// What it accepts: `bool`, `int`, `fraction`, `choice`, `str` or
    /// `key`.
    pub kind: String,
    /// The smallest integer an `int` accepts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<i64>,
    /// The largest integer an `int` accepts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<i64>,
    /// The values a `choice` accepts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<String>,
    /// The default value.
    pub default: serde_json::Value,
    /// The value in effect.
    pub value: serde_json::Value,
    /// Whether the value comes from a config file rather than the
    /// default.
    #[serde(default)]
    pub configured: bool,
    /// Whether a change applies while sessions run; otherwise it
    /// applies at the next session start.
    #[serde(default)]
    pub live: bool,
}

/// One model a client can pick, as `_kage/models/list` reports it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelEntry {
    /// `provider/model`, the value the `model` config option takes.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Context window in tokens, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u64>,
    /// USD per million input tokens, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_cost: Option<f64>,
    /// USD per million output tokens, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_cost: Option<f64>,
    /// The thinking levels it accepts, by the `thinking` option's
    /// values. Empty when it does not think.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thinking: Vec<String>,
    /// Whether it reads images.
    #[serde(default)]
    pub images: bool,
    /// Release date, `YYYY-MM-DD`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released: Option<String>,
}

/// One provider with credentials and the models it offers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelProvider {
    /// The id models are qualified with.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Its models, in the provider's order.
    pub models: Vec<ModelEntry>,
}

/// `_kage/models/list` result: every model the engine can run now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsResponse {
    /// Providers by id.
    pub providers: Vec<ModelProvider>,
    /// The config options a new session opens with now, as
    /// [`KageAgentInfo::config_options`] said when the client connected.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config_options: Vec<SessionConfigOption>,
}

/// `_kage/options/list` and `_kage/options/set` result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionsResponse {
    /// Every option, in the engine's order.
    pub options: Vec<OptionEntry>,
}

/// `_kage/options/set` request params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionSetRequest {
    /// The option to change.
    pub name: String,
    /// The new value: a boolean, a number or a string, as the option's
    /// kind takes, or null for the default.
    pub value: serde_json::Value,
}

/// `_kage/config/set` request params.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigSetRequest {
    /// The session whose workdir the answering snapshot is read for, as
    /// in [`ConfigGetRequest`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The table names leading to the entry, such as
    /// `["mcp", "servers", "github"]`. The first is `providers`, `mcp`,
    /// `permissions`, `plugins`, `acp` or `desktop`; `ui` only as the two-key
    /// `ui.theme_dark` or `ui.theme_light`.
    pub path: Vec<String>,
    /// The entry's new value in the snapshot's shape; `null` removes the
    /// entry. A string the snapshot redacted keeps the value on file.
    #[serde(default)]
    pub value: Option<serde_json::Value>,
    /// Changes single entries of the list at `path` instead of the whole
    /// list: each string of the array `value` is on the list afterwards, or
    /// off it when this is false. The snapshot holds what a project adds,
    /// so a client that wrote the whole list back would make that the
    /// user's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listed: Option<bool>,
}

/// `_kage/sessions/changed` notification params: the recorded sessions of
/// the host changed, whichever client caused it. A client that lists them
/// asks for the newest page again, which holds every one that is new, was
/// renamed or was worked on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SessionsChanged {
    /// The sessions that were deleted, by id.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deleted: Vec<String>,
}

/// The marks the user puts on sessions and models, which every client of
/// the host shows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Marks {
    /// Sessions pinned to the top of the list, by id.
    pub pinned: BTreeSet<String>,
    /// Sessions left out of the list until restored, by id.
    pub archived: BTreeSet<String>,
    /// Models starred in the model picker, as `provider/model`.
    pub starred: BTreeSet<String>,
}

/// `_kage/marks/set` request params: the marks to set (`true`) or take
/// off (`false`). Every other mark stays, so two clients can change
/// different marks at once. The answer is the [`Marks`] after it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MarksSetRequest {
    /// Sessions to pin or unpin, by id.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub pinned: BTreeMap<String, bool>,
    /// Sessions to archive or restore, by id.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub archived: BTreeMap<String, bool>,
    /// Models to star or unstar, as `provider/model`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub starred: BTreeMap<String, bool>,
}

impl MarksSetRequest {
    /// The request that turns `before` into `after`.
    #[must_use]
    pub fn between(before: &Marks, after: &Marks) -> Self {
        let changes = |before: &BTreeSet<String>, after: &BTreeSet<String>| {
            before
                .symmetric_difference(after)
                .map(|id| (id.clone(), after.contains(id)))
                .collect()
        };
        Self {
            pinned: changes(&before.pinned, &after.pinned),
            archived: changes(&before.archived, &after.archived),
            starred: changes(&before.starred, &after.starred),
        }
    }

    /// Whether it changes no mark.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pinned.is_empty() && self.archived.is_empty() && self.starred.is_empty()
    }

    /// Makes the change in `marks`.
    pub fn apply(&self, marks: &mut Marks) {
        for (changes, marked) in [
            (&self.pinned, &mut marks.pinned),
            (&self.archived, &mut marks.archived),
            (&self.starred, &mut marks.starred),
        ] {
            for (id, on) in changes {
                if *on {
                    marked.insert(id.clone());
                } else {
                    marked.remove(id);
                }
            }
        }
    }
}

/// `_kage/config/test` request params.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigTestRequest {
    /// A provider to list the models of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderProbe>,
    /// An MCP server to connect to and list the tools of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpProbe>,
    /// An external ACP agent to start and run the handshake with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp: Option<AcpProbe>,
}

/// An MCP server to connect to, as the config holds it or as a form
/// holds it before it is saved.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpProbe {
    /// The server's name. A redacted value in `server` keeps the one
    /// saved under this name.
    pub name: String,
    /// The `mcp.servers.<name>` table in the snapshot's shape.
    pub server: serde_json::Value,
}

/// An external ACP agent to start.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpProbe {
    /// The agent's name. A redacted value in `env` keeps the one saved
    /// under this name.
    pub name: String,
    /// The executable.
    pub command: String,
    /// Its arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// A provider to reach, as the config holds it or as a form holds it
/// before it is saved. Omitted fields fall back to the saved entry and
/// then to the provider's defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderProbe {
    /// The provider id.
    pub id: String,
    /// The wire protocol: `openai`, `anthropic` or `gemini`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The endpoint base URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// The environment variable holding the key; empty for none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// A key typed into the form, used for this request only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// The URL the model list is fetched from, when the endpoint's
    /// own is not the right one - a models.dev-style directory
    /// document, say. Empty or absent reads the endpoint itself. A
    /// key and headers are only sent when it shares the base URL's
    /// host and port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_url: Option<String>,
    /// Extra headers. A redacted value keeps the saved one.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

/// `_kage/config/test` result: whether the provider's model list
/// answered, and what it listed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigTestResult {
    /// Whether the endpoint answered with a model list.
    pub ok: bool,
    /// The HTTP status, when the endpoint answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// What happened, for the user: the request and its outcome.
    pub message: String,
    /// How long the request took, in milliseconds.
    pub millis: u64,
    /// The models listed, with the context and output limits the
    /// endpoint or the model catalog knows.
    #[serde(default)]
    pub models: Vec<ProbeModel>,
    /// The tools an MCP server listed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ProbeTool>,
    /// The name and version an ACP agent gave in its handshake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

/// One tool an MCP server listed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeTool {
    /// The tool's name on its server.
    pub name: String,
    /// What it does, as the server describes it.
    #[serde(default)]
    pub description: String,
}

/// `_kage/folders` request params: the folder to list, on the machine
/// kage runs on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FoldersRequest {
    /// An absolute path, or one starting with `~`. Missing or empty
    /// lists the home folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// `_kage/trust` request params: what the project in a directory asks to
/// be trusted with, and the user's approval of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustRequest {
    /// The absolute path of the project's directory.
    pub cwd: String,
    /// The [`ProjectAsks::digest`] the user approved. It trusts the project
    /// only while that is still what the project asks for. Without one,
    /// nothing changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approve: Option<String>,
}

/// `_kage/trust` result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustResult {
    /// What still waits for the user's trust. Missing when nothing does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asks: Option<ProjectAsks>,
}

/// The settings and files of a project that kage ignores until the user
/// trusts them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectAsks {
    /// One line for each server, permission rule, agent, skill and other
    /// setting.
    pub items: Vec<String>,
    /// How they differ from what the user trusted before. Empty for a
    /// project never trusted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<ProjectChange>,
    /// Names exactly these settings and files, for
    /// [`TrustRequest::approve`].
    pub digest: String,
}

/// One difference between a project and what the user trusted before.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectChange {
    /// The setting or file that changed, with its old and new value.
    pub line: String,
    /// The unified diff of a changed file, when its trusted text is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
}

/// `_kage/folders` result: the folders inside one folder, for a client
/// to browse to the folder a session opens in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FoldersResult {
    /// The listed folder, absolute and resolved.
    pub path: String,
    /// Its parent, unless it is the root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// The home folder of the user kage runs as, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    /// The names of the folders inside, hidden ones left out, sorted.
    pub folders: Vec<String>,
    /// Whether the list was cut at its cap.
    #[serde(default)]
    pub truncated: bool,
    /// How many entries were left out: hidden ones, entries that
    /// could not be read, and names that are not UTF-8.
    #[serde(default)]
    pub skipped: usize,
}

/// `_kage/themes` request params: none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThemesRequest {}

/// `_kage/themes` result: the user themes in the themes folder on the
/// machine the agent runs on, for a client that draws its own palette.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThemesResult {
    /// One entry per theme file, sorted by name.
    pub themes: Vec<UserTheme>,
    /// Files left out, as `"<file name>: <reason>"` with reason one of
    /// `non-utf8`, `unreadable`, `invalid`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
}

/// One user theme file, as a client that draws its own palette reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserTheme {
    /// The file name without its `.toml`.
    pub name: String,
    /// The bundled theme it starts from, when it names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Its `[gui]` table: palette token names to colors.
    #[serde(default)]
    pub gui: BTreeMap<String, String>,
}

/// `_kage/providers/directory` request params: a provider directory in
/// the models.dev `api.json` shape.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryRequest {
    /// Where the directory is; models.dev when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// A key the directory needs, sent as a bearer token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
}

/// `_kage/providers/directory` result.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryResult {
    /// The providers the directory lists, by id.
    pub providers: Vec<DirectoryProvider>,
}

/// One provider of a directory.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryProvider {
    /// The provider id.
    pub id: String,
    /// Its display name.
    pub name: String,
    /// Its API endpoint, when the directory names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    /// The environment variables its key is read from.
    #[serde(default)]
    pub env: Vec<String>,
    /// The protocol kage speaks to it (`openai`, `anthropic` or
    /// `gemini`), when it speaks one kage knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Its models that can call tools.
    pub models: Vec<DirectoryModel>,
}

/// One model of a directory provider.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryModel {
    /// The model id.
    pub id: String,
    /// Its display name.
    pub name: String,
    /// The context window in tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u64>,
    /// The most output tokens per turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    /// Whether it thinks.
    #[serde(default)]
    pub reasoning: bool,
    /// The inputs it takes (`text`, `image`, `pdf`, ...).
    #[serde(default)]
    pub input: Vec<String>,
    /// The media it produces (`text`, `image`, `audio`, ...).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub produces: Vec<String>,
    /// Prices in USD per million tokens, when listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<DirectoryCost>,
}

/// A model's prices in USD per million tokens.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryCost {
    /// Input tokens.
    pub input: f64,
    /// Output tokens.
    pub output: f64,
    /// Cached input reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    /// Cached input writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
}

/// One model a provider listed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeModel {
    /// The model id the endpoint takes.
    pub id: String,
    /// A display name, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The context window in tokens, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u64>,
    /// The most output tokens per turn, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output: Option<u64>,
    /// Whether the model thinks, when the listing says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    /// The inputs it takes (`text`, `image`, ...), when listed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input: Vec<String>,
    /// The media it produces (`text`, `image`, ...), when listed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub produces: Vec<String>,
    /// The effort levels it accepts, when listed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
}

/// `_kage/plugins/remove` request params.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginRemoveRequest {
    /// The plugin's name, its file stem.
    pub name: String,
}

/// `_kage/registry/search` request params.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistrySearchRequest {
    /// Words a package's name, description or tags must all contain;
    /// empty lists every package.
    #[serde(default)]
    pub query: String,
    /// Fetch the index again instead of using a cached one.
    #[serde(default)]
    pub refresh: bool,
}

/// `_kage/registry/search` result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistrySearchResult {
    /// The registry's index URL.
    pub registry: String,
    /// Set when the registry could not be reached and a cached index
    /// stood in: why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale: Option<String>,
    /// The matching packages, by name.
    pub packages: Vec<RegistryPackage>,
}

/// One package in a registry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryPackage {
    /// The package name.
    pub name: String,
    /// One line on what it does.
    #[serde(default)]
    pub description: String,
    /// Keywords it is found by.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Its home page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    /// The release an install picks, absent when none fits this kage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Why no release fits, when none does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
    /// What that release may ask for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<RegistryCapability>,
    /// The version installed from a registry, when one is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed: Option<String>,
}

/// One capability a package may ask for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryCapability {
    /// The capability's name.
    pub name: String,
    /// What it lets a plugin do.
    #[serde(default)]
    pub summary: String,
}

/// The code of a `_kage/registry/install` error that says something of
/// the user's is in the way, which the same request with `force` replaces.
pub const REGISTRY_REPLACES: i64 = -32010;

/// `_kage/registry/install` request params.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryInstallRequest {
    /// The package to install.
    pub name: String,
    /// The release, the newest that fits this kage when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Replace a script or local package of the same name, or discard
    /// local changes to an installed one.
    #[serde(default)]
    pub force: bool,
}

/// `_kage/registry/install` result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryInstallResult {
    /// The package installed.
    pub name: String,
    /// The version now installed.
    pub version: String,
    /// The version it replaced, when one came from a registry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<String>,
    /// Every capability it may request. Installing grants none.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// `_kage/media/read` request params.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaReadRequest {
    /// The open session whose recorded output to read.
    pub session_id: String,
    /// Return only images instead of images and audio clips.
    #[serde(default)]
    pub image_only: bool,
    /// Return the MIME type and digest without transferring the media bytes.
    #[serde(default)]
    pub metadata_only: bool,
}

/// The newest image or audio clip produced in a session recording.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaReadResponse {
    /// The media's MIME type.
    pub mime: String,
    /// The media's bytes encoded as standard base64, or empty for metadata only.
    pub data: String,
    /// The sha256 of the decoded bytes, lowercase hex.
    pub sha256: String,
}

/// `_kage/image/save` request params. Despite the name, it saves an
/// audio clip as well as an image.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageSaveRequest {
    /// The session the image or clip is in.
    pub session_id: String,
    /// The sha256 of the image's or clip's bytes, lowercase hex.
    pub sha256: String,
    /// Where to write it, relative to the session's directory. Omitted,
    /// a new file under `generated/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// `_kage/auth/set` request params.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthSetRequest {
    /// The provider the key is for.
    pub provider: String,
    /// The API key; `null` removes the saved one.
    #[serde(default)]
    pub key: Option<String>,
}

/// `_kage/environment` notification params: the environment a relay's
/// client runs in. Sessions the connection opens afterwards start their
/// processes with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentNotification {
    /// Every variable, by name.
    pub vars: BTreeMap<String, String>,
}

/// `_kage/session/rename` request params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRenameRequest {
    /// The session to name.
    pub session_id: String,
    /// The new title.
    pub title: String,
}

/// `_kage/session/export` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionExportResponse {
    /// The session's transcript as Markdown.
    pub markdown: String,
}

/// `_kage/fs` request params. `path` is relative to the session
/// workdir; empty or `.` lists the workdir itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsRequest {
    /// Target session, whose workdir confines every path.
    pub session_id: String,
    /// Which operation to run.
    pub op: FsOp,
    /// Path relative to the session workdir.
    #[serde(default)]
    pub path: String,
}

/// What `_kage/fs` should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FsOp {
    /// List a directory subtree, depth- and entry-capped.
    List,
    /// Read one file, capped at 512 KB.
    Read,
}

/// `_kage/fs` result for the op that was asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FsResult {
    /// The answer to a `list` op.
    List(FsListResult),
    /// The answer to a `read` op.
    Read(FsReadResult),
}

/// `_kage/fs` list result: a capped subtree of the session workdir.
/// When [`FsListResult::truncated`] is set the client continues by
/// listing a subdirectory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsListResult {
    /// The entries found, a directory directly before its children.
    pub entries: Vec<FsEntry>,
    /// Whether caps cut the subtree short.
    pub truncated: bool,
}

/// One `_kage/fs` list entry. `path` is relative to the session
/// workdir, with `/` separators.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsEntry {
    /// Path relative to the session workdir.
    pub path: String,
    /// What the entry is.
    pub kind: FsKind,
    /// Size in bytes; directories report 0.
    pub size: u64,
}

/// What a `_kage/fs` list entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FsKind {
    /// A directory.
    Directory,
    /// A regular file.
    File,
    /// Anything else, such as a symlink or a fifo.
    Other,
}

/// `_kage/fs` read result. A `binary` file carries no `content`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadResult {
    /// The file bytes as UTF-8 text, capped at 512 KB.
    pub content: String,
    /// Whether the file was longer than the cap.
    pub truncated: bool,
    /// Whether the file is not valid UTF-8.
    pub binary: bool,
}

/// A session setting the client can show and change (a select).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionConfigOption {
    /// Stable id sent back in `session/set_config_option`.
    pub id: String,
    /// Human label.
    pub name: String,
    /// Optional longer explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// What the option controls, so clients can place it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<SessionConfigCategory>,
    /// The option's control type.
    #[serde(rename = "type")]
    pub kind: SessionConfigKind,
    /// The selected [`SessionConfigSelectOption::value`].
    pub current_value: String,
    /// The values to choose from.
    pub options: Vec<SessionConfigSelectOption>,
}

/// The modes an agent offers for one session, as the standard
/// `session/new` and `session/load` results carry them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionModes {
    /// The id of the mode the session is in. An agent that does not
    /// name one leaves the session's own report in charge.
    #[serde(default)]
    pub current_mode_id: String,
    /// The modes the session can switch to.
    #[serde(default)]
    pub available_modes: Vec<SessionMode>,
}

/// One mode of a [`SessionModes`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMode {
    /// The id `session/set_mode` takes.
    pub id: String,
    /// Human label.
    pub name: String,
    /// Optional longer explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// `session/set_mode` request params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetModeRequest {
    /// Session to switch.
    pub session_id: String,
    /// The mode to switch to, one of the advertised
    /// [`SessionMode::id`]s.
    pub mode_id: String,
}

/// `session/set_mode` result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetModeResponse {
    /// The modes as the session holds them after the switch, when the
    /// agent reports them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modes: Option<SessionModes>,
}

/// The control type of a [`SessionConfigOption`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionConfigKind {
    /// Pick one of `options`.
    Select,
    /// A free-form string. An empty value clears the setting.
    Text,
}

/// What a [`SessionConfigOption`] controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionConfigCategory {
    /// The permission mode.
    Mode,
    /// The model.
    Model,
    /// The thinking level.
    ThoughtLevel,
}

/// The config options one wire value holds, with unfamiliar control
/// types and categories dropped the way the open responses treat them.
/// `None` when the value is not an option list at all.
#[must_use]
pub fn parse_session_config_options(value: serde_json::Value) -> Option<Vec<SessionConfigOption>> {
    use serde::de::IntoDeserializer;

    deserialize_session_config_options(value.into_deserializer()).ok()
}

// Response options with unfamiliar controls cannot be represented by the
// current API. Keep known controls, treating unfamiliar categories as absent.
fn deserialize_session_config_options<'de, D>(
    deserializer: D,
) -> Result<Vec<SessionConfigOption>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;

    let values = Vec::<serde_json::Value>::deserialize(deserializer)?;
    let mut options = Vec::with_capacity(values.len());
    for mut value in values {
        if let Some(object) = value.as_object_mut() {
            if let Some(kind) = object.get("type").and_then(serde_json::Value::as_str)
                && !matches!(kind, "select" | "text")
            {
                continue;
            }
            if let Some(category) = object.get("category").and_then(serde_json::Value::as_str)
                && !matches!(category, "mode" | "model" | "thought_level")
            {
                object.remove("category");
            }
        }
        options.push(serde_json::from_value(value).map_err(D::Error::custom)?);
    }
    Ok(options)
}

// An absent field reads as None, an explicit list as Some: an answer
// that names no options is not an answer naming none.
fn deserialize_optional_session_config_options<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<SessionConfigOption>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct Wrapper(
        #[serde(deserialize_with = "deserialize_session_config_options")] Vec<SessionConfigOption>,
    );
    Ok(Option::<Wrapper>::deserialize(deserializer)?.map(|Wrapper(options)| options))
}

/// One value of a select [`SessionConfigOption`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionConfigSelectOption {
    /// Value sent back in `session/set_config_option`.
    pub value: String,
    /// Human label.
    pub name: String,
    /// Optional longer explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// An MCP server the client asks the agent to connect to. Stdio
/// entries carry no `type`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpServer {
    /// Streamable HTTP.
    Http(McpServerHttp),
    /// Legacy HTTP+SSE, which kage cannot connect to.
    Sse(McpServerHttp),
    /// A local process over stdio.
    #[serde(untagged)]
    Stdio(McpServerStdio),
}

/// A stdio [`McpServer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerStdio {
    /// Server name, unique within the session.
    pub name: String,
    /// Program to run.
    pub command: String,
    /// Program arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables.
    #[serde(default)]
    pub env: Vec<EnvVariable>,
}

/// An `http` or `sse` [`McpServer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerHttp {
    /// Server name, unique within the session.
    pub name: String,
    /// Endpoint URL.
    pub url: String,
    /// Headers sent with every request.
    #[serde(default)]
    pub headers: Vec<HttpHeader>,
}

/// One environment variable of a stdio [`McpServer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvVariable {
    /// Variable name.
    pub name: String,
    /// Variable value.
    pub value: String,
}

/// One header of a remote [`McpServer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpHeader {
    /// Header name.
    pub name: String,
    /// Header value.
    pub value: String,
}

/// `session/prompt` request params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptRequest {
    /// Target session.
    pub session_id: String,
    /// The user's turn as content blocks.
    pub prompt: Vec<ContentBlock>,
    /// An id the client made for the prompt. A kage host keeps a ULID it
    /// has not seen yet as the id of the message, so the client can ask
    /// for the prompt by it after it lost the connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// How the prompt joins a run already in flight. Absent queues it
    /// until that run ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<PromptDelivery>,
}

/// Error code of a prompt the host refused because another client's run is
/// in flight on the session.
pub const SESSION_BUSY: i64 = -32_010;

/// How a prompt joins a run already in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptDelivery {
    /// Deliver at the running run's next turn boundary.
    Steer,
    /// Deliver as a new run once the current run ends.
    #[default]
    Queue,
    /// Stop the running run and deliver as the next run, ahead of
    /// anything queued.
    Interrupt,
}

/// Why a prompt turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The model finished its turn.
    EndTurn,
    /// Hit the output token cap.
    MaxTokens,
    /// Hit the max-requests-per-turn cap.
    MaxTurnRequests,
    /// The model refused.
    Refusal,
    /// The turn was cancelled.
    Cancelled,
}

/// `session/prompt` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptResponse {
    /// Why the turn ended.
    pub stop_reason: StopReason,
}

/// `session/cancel` notification params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelNotification {
    /// Session to cancel.
    pub session_id: String,
}

/// One content block (`type`-tagged, ACP/MCP aligned).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    /// Plain text.
    Text(TextContent),
    /// Inline image bytes.
    Image(BlobContent),
    /// Inline audio bytes.
    Audio(BlobContent),
    /// A pointer to a resource.
    ResourceLink(ResourceLink),
    /// An embedded resource.
    Resource(EmbeddedResource),
    /// A block type this build does not know. Keeping it means one
    /// unknown block cannot fail the whole update it rode in on;
    /// matches against it contribute nothing (no text to show).
    #[serde(other)]
    Unknown,
}

impl ContentBlock {
    /// Shorthand for a text block.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(TextContent { text: text.into() })
    }

    /// The concatenated text this block contributes, if any.
    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(t) => Some(&t.text),
            _ => None,
        }
    }
}

/// `text` content payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextContent {
    /// The text.
    pub text: String,
}

/// `image` / `audio` content payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlobContent {
    /// Base64 bytes.
    pub data: String,
    /// MIME type.
    pub mime_type: String,
    /// Optional source uri.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
}

/// `resource_link` content payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceLink {
    /// Resource uri.
    pub uri: String,
    /// Resource name.
    pub name: String,
    /// Optional MIME type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// `resource` embedded payload (kept opaque; we only forward it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddedResource {
    /// The embedded resource object (uri + text|blob + mimeType).
    pub resource: serde_json::Value,
}

/// A `session/update` notification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionNotification {
    /// Session this update belongs to.
    pub session_id: String,
    /// The update payload.
    pub update: SessionUpdate,
}

/// The `sessionUpdate`-tagged update union.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "sessionUpdate", rename_all = "snake_case")]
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
    #[serde(rename = "_kage/turn")]
    Turn(TurnUpdate),
    /// A run of the session began or ended.
    #[serde(rename = "_kage/run")]
    Run(RunUpdate),
    /// A package set or removed a field of a turn that ended.
    #[serde(rename = "_kage/turn_field")]
    TurnField(TurnFieldUpdate),
    /// A provider message attempt began or committed.
    #[serde(rename = "_kage/message")]
    Message(MessageUpdate),
    /// A failed provider attempt is about to be retried.
    #[serde(rename = "_kage/provider_retry")]
    ProviderRetry(ProviderRetryUpdate),
    /// A message for the user outside the conversation.
    #[serde(rename = "_kage/notice")]
    Notice(NoticeUpdate),
    /// Older context turns were summarized.
    #[serde(rename = "_kage/compaction")]
    Compaction(CompactionUpdate),
    /// An MCP server's reachability changed.
    #[serde(rename = "_kage/mcp_status")]
    McpStatus(McpStatusUpdate),
    /// The conversation was replaced; see [`SessionReplacedUpdate`].
    #[serde(rename = "_kage/session_replaced")]
    SessionReplaced(SessionReplacedUpdate),
    /// A user shell command's progress; see [`ShellUpdate`].
    #[serde(rename = "_kage/shell")]
    Shell(ShellUpdate),
    /// A pending prompt was taken back; see [`PromptWithdrawn`].
    #[serde(rename = "_kage/prompt_withdrawn")]
    PromptWithdrawn(PromptWithdrawn),
    /// What became of the prompts a client asked about; see
    /// [`SentPromptsUpdate`].
    #[serde(rename = "_kage/sent_prompts")]
    SentPrompts(SentPromptsUpdate),
    /// The session's MCP catalog; see [`McpServersUpdate`].
    #[serde(rename = "_kage/mcp_servers")]
    McpServers(McpServersUpdate),
    /// Any update kind kage does not know. Never sent.
    #[serde(other)]
    Unknown,
}

/// The lifecycle of one provider message attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageUpdate {
    /// Attempt identity, shared by all chunks until it commits or retries.
    pub message_id: String,
    /// Whether provisional output begins or becomes committed.
    pub phase: MessagePhase,
}

/// A provider message attempt's lifecycle phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessagePhase {
    /// Output that follows is provisional until this attempt commits.
    Start,
    /// The matching attempt's output is committed.
    End,
}

/// A transient provider failure whose provisional output must be discarded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderRetryUpdate {
    /// Failed attempt, absent when the provider failed before starting a message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// One-based counter for the next retry.
    pub attempt: u32,
    /// Configured retry ceiling.
    pub max_attempts: u32,
    /// Actual backoff in whole seconds.
    pub wait_secs: u64,
    /// Precise backoff in milliseconds, including sub-second waits.
    pub wait_ms: u64,
    /// The server's requested delay, when it supplied one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_secs: Option<u64>,
    /// Human-readable underlying provider error.
    pub error: String,
}

impl ProviderRetryUpdate {
    /// The retry in words, for the row that tells the user about it.
    #[must_use]
    pub fn text(&self) -> String {
        let error = sentence(&self.error);
        let error = error.trim_end_matches('.');
        let wait = if self.wait_ms < 1000 {
            format!("{}ms", self.wait_ms)
        } else {
            format!("{}s", self.wait_secs)
        };
        let asked = match self.requested_secs {
            Some(asked) if asked > self.wait_secs => format!(" (the server asked for {asked}s)"),
            _ => String::new(),
        };
        let (attempt, max) = (self.attempt, self.max_attempts);
        format!("{error}. Retry {attempt} of {max} in {wait}{asked}.")
    }
}

/// `text` with its first letter in upper case, as a line of its own starts.
#[must_use]
pub fn sentence(text: &str) -> String {
    let mut letters = text.chars();
    letters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(letters).collect()
    })
}

/// A message/thought chunk payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageChunk {
    /// The chunk content.
    pub content: ContentBlock,
    /// Kage extension fields. A replayed thought carries how long it
    /// took under `_meta.kage.durationMs`.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<ChunkMeta>,
}

/// The `_meta` extension object kage adds to a message chunk.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChunkMeta {
    /// The kage-namespaced fields.
    #[serde(default)]
    pub kage: KageMeta,
}

/// Tool kind hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    /// Reads data.
    Read,
    /// Edits a file.
    Edit,
    /// Deletes something.
    Delete,
    /// Moves something.
    Move,
    /// Searches.
    Search,
    /// Executes a command.
    Execute,
    /// Reasoning step.
    Think,
    /// Fetches remote data.
    Fetch,
    /// Anything else, including a kind this build does not know.
    #[serde(other)]
    #[default]
    Other,
}

/// Tool-call lifecycle status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    /// Not started.
    #[default]
    Pending,
    /// Running.
    InProgress,
    /// Finished successfully.
    Completed,
    /// Failed.
    Failed,
    /// A status this build does not know, kept so one new status does
    /// not drop the whole tool call.
    #[serde(other)]
    Unknown,
}

/// A `tool_call` update.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    /// Correlation id.
    pub tool_call_id: String,
    /// Human title (usually the tool name).
    pub title: String,
    /// Programmatic tool name, when provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Affected file locations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locations: Option<Vec<ToolCallLocation>>,
    /// Tool kind hint.
    #[serde(default)]
    pub kind: ToolKind,
    /// Lifecycle status, pending when omitted.
    #[serde(default)]
    pub status: ToolCallStatus,
    /// Rich content (output, diffs, terminals).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<ToolCallContent>,
    /// Raw tool input echoed for the UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_input: Option<serde_json::Value>,
    /// Raw tool output, when provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_output: Option<serde_json::Value>,
    /// Kage extension fields. A `swarm` call names its members and
    /// template under `_meta.kage.swarm`.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<ToolCallMeta>,
}

/// A `tool_call_update` (partial; only changed fields set).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallUpdate {
    /// Correlation id.
    pub tool_call_id: String,
    /// New title, if changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Programmatic tool name, if changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Replacement file locations, if changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locations: Option<Vec<ToolCallLocation>>,
    /// New kind, if changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ToolKind>,
    /// New status, if changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ToolCallStatus>,
    /// Replacement content, if changed. An omitted field preserves the
    /// content; an explicit empty list clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Vec<ToolCallContent>>,
    /// Raw tool input, if changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_input: Option<serde_json::Value>,
    /// Raw tool output, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_output: Option<serde_json::Value>,
    /// Kage extension fields, if changed. A `swarm` call names its
    /// members and template under `_meta.kage.swarm` once its input
    /// has streamed whole.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<ToolCallMeta>,
}

/// A file location associated with a tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallLocation {
    /// Absolute file path.
    pub path: String,
    /// Optional 1-based line number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

/// Rich tool-call content (`type`-tagged).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolCallContent {
    /// A content block (typically the tool's text output).
    Content(MessageChunk),
    /// A unified diff.
    Diff(DiffContent),
    /// A reference to a created terminal.
    Terminal(TerminalRef),
    /// Content of a kind this side does not know, kept as a
    /// placeholder so the rest of the update still applies.
    #[serde(other)]
    Unknown,
}

/// `diff` tool-call content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffContent {
    /// File path.
    pub path: String,
    /// Prior text, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_text: Option<String>,
    /// New text.
    pub new_text: String,
}

/// `terminal` tool-call content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalRef {
    /// Terminal id.
    pub terminal_id: String,
}

/// A `plan` update.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    /// Plan entries.
    pub entries: Vec<serde_json::Value>,
}

/// An `available_commands_update`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableCommandsUpdate {
    /// The current slash-command list.
    pub available_commands: Vec<serde_json::Value>,
}

/// A `current_mode_update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CurrentModeUpdate {
    /// The newly active mode id.
    pub current_mode_id: String,
}

/// A `usage_update`: context tokens in use and the window size.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageUpdate {
    /// Tokens currently in context.
    pub used: u64,
    /// Context window size in tokens.
    pub size: u64,
    /// Cumulative session cost, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    /// kage's token totals, under `_meta.kage`.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<UsageMeta>,
}

/// The `_meta` of a usage update.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageMeta {
    /// kage's token totals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kage: Option<UsageTokens>,
}

/// How completely a cumulative monetary amount is priced.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostStatus {
    /// Every contributing amount was recorded with known pricing.
    #[default]
    Recorded,
    /// All usage is priced, but some amounts were estimated.
    Estimated,
    /// Some usage has no known price, or the pricing status is unrecognized.
    #[serde(other)]
    Incomplete,
}

impl CostStatus {
    /// Combines statuses, retaining the least complete pricing quality.
    #[must_use]
    pub fn merge(self, other: Self) -> Self {
        self.max(other)
    }

    /// Whether every contributing amount was recorded with known pricing.
    #[must_use]
    pub fn is_recorded(&self) -> bool {
        *self == Self::Recorded
    }
}

/// The session's cumulative token totals, split the way providers bill
/// them. The four counts do not overlap.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTokens {
    /// Prompt tokens neither read from nor written to the prompt cache.
    pub input: u64,
    /// Tokens the model emitted.
    pub output: u64,
    /// Prompt tokens served from the provider's cache.
    pub cache_read: u64,
    /// Prompt tokens written to the provider's cache.
    pub cache_write: u64,
    /// Pricing quality of the session's cumulative monetary amount.
    #[serde(default, skip_serializing_if = "CostStatus::is_recorded")]
    pub cost_status: CostStatus,
    /// Whether `used` is a compaction's estimate, waiting for the next
    /// turn's reported usage.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub context_estimated: bool,
}

/// A monetary amount.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cost {
    /// The amount.
    pub amount: f64,
    /// ISO 4217 currency code.
    pub currency: String,
}

/// A `session_info_update`. Omitted fields are unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfoUpdate {
    /// New display title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// ISO 8601 time of the last activity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// The cursor of the transcript page just before the window a load
    /// replayed, for a client that pages older history. kage-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_cursor: Option<u64>,
    /// The cursor just after the window a load replayed: where live
    /// output began. A client that drops the window moves its next
    /// page here. kage-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_end: Option<u64>,
}

/// A `config_option_update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigOptionUpdate {
    /// Current config options. Unfamiliar control types are omitted and
    /// unfamiliar categories are treated as absent.
    #[serde(deserialize_with = "deserialize_session_config_options")]
    pub config_options: Vec<SessionConfigOption>,
}

/// A `subagent_update`, sent on the parent session. The first one for
/// an id announces the child. Omitted fields are unchanged.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentUpdate {
    /// The child's session id, used by its own `session/update`s.
    pub subagent_session_id: String,
    /// Short label for the child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Summary of the work delegated to the child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// Operations the client may perform on the child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<SubagentSessionCapabilities>,
    /// Lifecycle state. A child never given one is running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<SubagentState>,
    /// Swarm batch membership, when a `swarm` call started the child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swarm: Option<SubagentSwarm>,
    /// Why the child paused, while [`SubagentState::Paused`], or why its
    /// last run failed, once [`SubagentState::Failed`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The parent's `agent` or `swarm` call that started the child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// What the child has used so far, or in all once it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<SubagentUsage>,
    /// The model the child runs, as `provider/model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The thinking level the child's runs send, such as `high`. Absent
    /// while unknown or when its model has no thinking setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    /// Whether the child runs in the background: the parent's turn does
    /// not wait for it, and its end arrives on its own later.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
}

/// A subagent's token totals, cost and run time.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentUsage {
    /// Prompt tokens, cache reads aside.
    pub input: u64,
    /// Completion tokens.
    pub output: u64,
    /// Prompt tokens read from the provider's cache.
    #[serde(default)]
    pub cache_read: u64,
    /// Prompt tokens written to the provider's cache.
    #[serde(default)]
    pub cache_write: u64,
    /// Spend in USD, when the model is priced.
    #[serde(default)]
    pub cost: f64,
    /// Pricing quality of the child's cumulative USD amount.
    #[serde(default, skip_serializing_if = "CostStatus::is_recorded")]
    pub cost_status: CostStatus,
    /// Time spent running, in milliseconds, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_ms: Option<u64>,
}

/// Client operations permitted on one subagent session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SubagentSessionCapabilities {
    /// The client may `session/cancel` the child.
    #[serde(default)]
    pub cancel: bool,
}

/// Lifecycle state of a subagent. Every state but `queued`, `running`
/// and `paused` is final.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentState {
    /// Announced, but waiting for a free slot under the limit on agents
    /// running at once. `running` follows when it starts.
    Queued,
    /// Working on its task.
    Running,
    /// Finished its task.
    Completed,
    /// Could not finish its task.
    Failed,
    /// Was cancelled.
    Cancelled,
    /// Temporarily not making progress, such as a child waiting out a
    /// provider rate limit. `SubagentUpdate::reason` says why, and a
    /// later state follows.
    Paused,
    /// A state this build does not know, kept so one new state does
    /// not drop the update that carried it.
    #[serde(other)]
    Unknown,
}

/// Swarm batch membership of a subagent: which batch it belongs to and
/// where it sits in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentSwarm {
    /// Id of the swarm batch, shared by every member of one call.
    pub id: String,
    /// The item this child was spawned for.
    pub item: String,
    /// Position of this child in the batch, 0-based.
    pub index: u32,
    /// How many children the batch has.
    pub total: u32,
}

/// Whether a `_kage/turn` update opens or closes a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnPhase {
    /// The turn began.
    Start,
    /// The turn ended.
    End,
}

/// Why a turn ended: whether the model asked for tool calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnReason {
    /// The model requested tool calls, so more turns follow.
    ToolCalls,
    /// The model replied without tool calls.
    NoToolCalls,
}

/// A `_kage/turn` update: one provider round trip of the running
/// prompt, with the tool calls it asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnUpdate {
    /// Whether the turn began or ended.
    pub phase: TurnPhase,
    /// Why the turn ended. Present on `end`, absent on `start`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<TurnReason>,
    /// When the prompt's run ended, in seconds since the Unix epoch.
    /// Present on the replayed end of a run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
    /// How long the prompt's run took, in milliseconds. Present on the
    /// replayed end of a run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub took_ms: Option<u64>,
    /// The name of the turn that a [`TurnFieldUpdate`] uses. Present on the
    /// replayed end of a run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
}

/// A `_kage/turn_field` update: a package set or removed a field of a turn
/// that ended, such as its speed. Clients show it where the turn ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnFieldUpdate {
    /// The turn, as its [`TurnUpdate`] or [`RunUpdate`] end named it.
    pub turn: String,
    /// The package that set the field.
    pub package: String,
    /// What the package calls it. Setting it again replaces it.
    pub name: String,
    /// What it shows, or empty to remove it.
    pub text: String,
}

/// Whether a `_kage/run` update opens or closes a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunPhase {
    /// The run began.
    Start,
    /// The run ended.
    End,
}

/// A `_kage/run` update: one run of the session's agent, from its first
/// turn to its last, whether a `session/prompt` started it or the
/// session woke to read a background agent's result. The `end` of a
/// prompted run comes before that prompt's answer, so a client learns
/// the same ending either way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunUpdate {
    /// Whether the run began or ended.
    pub phase: RunPhase,
    /// How the run ended, as `session/prompt` answers it. Present on
    /// the `end` of a run that did not fail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    /// Why the run failed. Present on the `end` of a failed run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The name of the turn that a [`TurnFieldUpdate`] uses. Present, like
    /// `at`, on the `end` of a run that made one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    /// When the turn ended, in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
    /// How long the turn took, in milliseconds. On the `start` a client
    /// hears when it attaches during a run, how long that run has gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub took_ms: Option<u64>,
}

/// Severity of a `_kage/notice` update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeTone {
    /// Informational.
    Info,
    /// Something the user may want to act on.
    Warn,
    /// Something failed.
    Error,
    /// Something the user wanted happened.
    Success,
}

/// The block kind a client draws the opening-window history notice as,
/// so a later page can remove it once it is wrong.
pub const HISTORY_NOTICE_KIND: &str = "kage:history_notice";

/// The kind of the notice on a loaded session that another kage process
/// records: the client shows it read-only, and prompts to it are refused.
pub const READ_ONLY_NOTICE_KIND: &str = "kage:read_only";

/// The kind of the notice on a read-only session whose recording process
/// let it go: loading it again hosts it for this client.
pub const RELEASED_NOTICE_KIND: &str = "kage:released";

/// A `_kage/notice` update: a contextual message or transient notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoticeUpdate {
    /// Whether the message belongs in notifications rather than the conversation.
    /// Defaults to false when absent, preserving contextual notice behavior.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transient: bool,
    /// Severity.
    pub tone: NoticeTone,
    /// Message text.
    pub text: String,
    /// The custom block kind a client draws the notice as. Unset draws
    /// it as a plain notice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// The phase of a `_kage/compaction` update.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionPhase {
    /// The agent began summarizing older turns.
    Started,
    /// The summary replaced the older turns.
    #[default]
    Complete,
    /// The compaction was given up before a summary replaced any
    /// turns, as when the summarizer failed or the run was cancelled.
    Aborted,
}

/// A `_kage/compaction` update: the agent summarized older turns to
/// fit the context window, or gave up trying. `phase` names which;
/// an absent phase (a host older than the field) reads as
/// [`CompactionPhase::Complete`], the shape such hosts always sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionUpdate {
    /// What happened.
    #[serde(default)]
    pub phase: CompactionPhase,
    /// Recent turns kept verbatim, on `started` and `complete`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<u64>,
    /// Older turns the summary replaced, on `started` and `complete`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarized: Option<u64>,
    /// Context tokens in use before the compaction, on `complete`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<u64>,
    /// Context tokens in use by the first turn after the compaction,
    /// on `complete` once that turn has reported usage. Absent when
    /// the run ended before such a turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
    /// The summary text that replaced the older turns, framed for the
    /// model, on `complete`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// How a permission option resolves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOptionKind {
    /// Allow this one call.
    AllowOnce,
    /// Allow and remember.
    AllowAlways,
    /// Reject this one call.
    RejectOnce,
    /// Reject and remember.
    RejectAlways,
    /// A kind this build does not know, kept so one new kind does not
    /// drop the whole permission request.
    #[serde(other)]
    Unknown,
}

/// One choice offered in a permission prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    /// Stable id echoed back in the response.
    pub option_id: String,
    /// Human label.
    pub name: String,
    /// What picking it means.
    pub kind: PermissionOptionKind,
}

/// `session/request_permission` request params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestPermissionRequest {
    /// Session the call belongs to.
    pub session_id: String,
    /// The tool call awaiting a verdict.
    pub tool_call: ToolCallUpdate,
    /// The choices offered.
    pub options: Vec<PermissionOption>,
    /// Kage extension fields. A plan-mode review carries the plan
    /// document under `_meta.kage.planReview`.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<RequestMeta>,
}

/// The client's verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PermissionOutcome {
    /// The turn was cancelled before the user chose.
    Cancelled,
    /// The user picked an option.
    Selected(SelectedOption),
}

/// The chosen option id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectedOption {
    /// Which [`PermissionOption::option_id`] was picked.
    pub option_id: String,
}

/// `session/request_permission` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestPermissionResponse {
    /// The verdict.
    pub outcome: PermissionOutcome,
}

/// The `session/request_permission` result as the agent reads it: the
/// base response plus the kage `_meta`, which a revise answer uses to
/// carry the user's requested changes under `_meta.kage.planReview`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestPermissionResult {
    /// The verdict.
    pub outcome: PermissionOutcome,
    /// Kage extension fields.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<RequestMeta>,
}

/// The `_meta` extension object kage adds to a permission exchange.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestMeta {
    /// The kage-namespaced fields.
    #[serde(default)]
    pub kage: KageMeta,
}

/// The `_meta` extension object kage adds to a tool call and its
/// updates.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallMeta {
    /// The kage-namespaced fields.
    #[serde(default)]
    pub kage: KageMeta,
}

/// The swarm facts of a `swarm` tool call, under
/// `_meta.kage.swarm`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwarmMeta {
    /// One entry per member: the item a new child runs, or the session
    /// id of a child the call resumes.
    pub members: Vec<String>,
    /// The prompt template the items substitute into. Absent on a
    /// resume-only call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
}

/// The `kage` extension fields of a `_meta`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KageMeta {
    /// The plan review of a plan-mode `exit_plan` ask: the plan
    /// document on the request, the user's requested changes on a
    /// revise answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_review: Option<PlanReview>,
    /// The swarm batch a `swarm` tool call announces, on the call and
    /// on the update that carries its whole input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swarm: Option<SwarmMeta>,
    /// How long a replayed thought or tool call took, in milliseconds,
    /// as recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// One question of an `ask_user_question` call: the question on
    /// the request, the user's answer on the response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<Box<QuestionMeta>>,
    /// The change an `edit` or a `write` call that waits for permission
    /// would make to its file, as a unified diff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    /// What `diff` does not show, or why there is none, as a sentence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_note: Option<String>,
    /// What an answer to a permission request may carry, on the tool call
    /// that waits, and what it does carry, on the response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<Box<ApprovalMeta>>,
    /// Typed display details of the text block that carries this
    /// `_meta`, sent only to a peer that agreed to them. The value stays
    /// raw so that a version or kind this build does not know leaves the
    /// block's text intact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<Box<serde_json::Value>>,
}

/// What goes with a permission request and its answer beside the option.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalMeta {
    /// On the request, whether the `allow` option may carry a changed
    /// [`Self::command`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub editable: bool,
    /// The rules that `allow_always` saves: the ones suggested on the
    /// request, and the ones to save instead on the response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<Vec<String>>,
    /// On the request, the table of `permissions` that [`Self::rules`] go
    /// into: `commands`, `edit`, `read` or `hosts`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    /// On the request, whether no rule can be saved for the call, so
    /// `allow_always` is not offered.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsaved: bool,
    /// On the request, the MCP server whose tools `allow_session` and
    /// `allow_always` cover, instead of the one tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// On an `allow` response, the command to run instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// On a `reject` response, what the user tells the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// One question's payload. `prompt` rides the
/// `session/request_permission` request; `answer` may ride the
/// response, where it takes the place of the option picked: several
/// choices, or the user's own words.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionMeta {
    /// The question asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<QuestionPrompt>,
    /// The labels picked, or the user's own words as one entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<Vec<String>>,
}

/// A question the model asks, with its choices.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionPrompt {
    /// A short label, such as `Auth method`.
    pub header: String,
    /// The whole question.
    pub question: String,
    /// The choices, in order. Option `choice-<n>` of the request picks
    /// the `n`th, counting from zero.
    pub options: Vec<QuestionChoice>,
    /// Whether the user may pick several choices.
    #[serde(default)]
    pub multi_select: bool,
}

/// One choice of a [`QuestionPrompt`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionChoice {
    /// What the user picks.
    pub label: String,
    /// What picking it means.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

/// One plan review's payload. Exactly one field is set per message:
/// `plan` rides the `session/request_permission` request, `revision`
/// rides the answer when the user picked revise.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanReview {
    /// The plan document in Markdown, as `exit_plan` presented it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// The changes the user asked for, in their own words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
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
    fn external_session_capability_is_opt_in() {
        let default: KageAgentInfo = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(!default.external_sessions);
        assert_eq!(
            serde_json::to_value(default).unwrap(),
            serde_json::json!({})
        );
        let supported = KageAgentInfo {
            external_sessions: true,
            ..KageAgentInfo::default()
        };
        roundtrip(&supported, serde_json::json!({"externalSessions": true}));
    }

    #[test]
    fn tool_call_metadata_decodes_nullable_and_typed_locations() {
        let call: ToolCall = serde_json::from_value(serde_json::json!({
            "toolCallId":"c", "title":"Read", "name":null, "locations":null,
            "rawInput":null, "rawOutput":null
        }))
        .unwrap();
        assert_eq!(call.name, None);
        assert_eq!(call.locations, None);
        assert_eq!(call.raw_input, None);
        assert_eq!(call.raw_output, None);
        let update: ToolCallUpdate = serde_json::from_value(serde_json::json!({
            "toolCallId":"c", "name":"read", "locations":[], "rawOutput": false
        }))
        .unwrap();
        assert_eq!(update.locations, Some(vec![]));
        assert_eq!(
            serde_json::to_value(&update).unwrap()["locations"],
            serde_json::json!([])
        );
        assert_eq!(update.raw_output, Some(serde_json::json!(false)));
        for line in [
            serde_json::json!(-1),
            serde_json::json!(4_294_967_296_u64),
            serde_json::json!(1.5),
        ] {
            assert!(
                serde_json::from_value::<ToolCallLocation>(
                    serde_json::json!({"path":"/a", "line":line})
                )
                .is_err()
            );
        }
    }

    #[test]
    fn tool_call_update_distinguishes_omitted_from_empty_content() {
        let omitted: ToolCallUpdate =
            serde_json::from_value(serde_json::json!({"toolCallId": "c"})).unwrap();
        assert_eq!(omitted.content, None);
        assert!(
            serde_json::to_value(&omitted)
                .unwrap()
                .get("content")
                .is_none(),
            "an omitted field is not written"
        );

        let cleared: ToolCallUpdate =
            serde_json::from_value(serde_json::json!({"toolCallId": "c", "content": []})).unwrap();
        assert_eq!(cleared.content, Some(Vec::new()));
        assert_eq!(
            serde_json::to_value(&cleared).unwrap()["content"],
            serde_json::json!([]),
            "an explicit clear survives serialization"
        );

        let filled: ToolCallUpdate = serde_json::from_value(serde_json::json!({
            "toolCallId": "c",
            "content": [{"type": "diff", "path": "a.rs", "newText": "x"}]
        }))
        .unwrap();
        assert_eq!(filled.content.as_ref().map(Vec::len), Some(1));
    }

    #[test]
    fn tool_call_defaults_missing_status_to_pending() {
        let call: ToolCall = serde_json::from_value(serde_json::json!({
            "toolCallId": "call-1",
            "title": "Read file"
        }))
        .unwrap();
        assert_eq!(call.status, ToolCallStatus::Pending);
    }

    /// Variants a newer peer adds decode as `Unknown` instead of
    /// failing the whole message they ride in.
    #[test]
    fn unknown_variants_decode_as_placeholders() {
        let call: ToolCall = serde_json::from_value(serde_json::json!({
            "toolCallId": "call-1",
            "title": "Read file",
            "content": [{"type": "hologram", "data": 1}],
        }))
        .unwrap();
        assert_eq!(call.content, [ToolCallContent::Unknown]);
        let status: McpServerStatus =
            serde_json::from_value(serde_json::json!({"status": "sleeping"})).unwrap();
        assert_eq!(status, McpServerStatus::Unknown);
        let arg: UiCommandArg =
            serde_json::from_value(serde_json::json!({"kind": "color", "name": "c"})).unwrap();
        assert_eq!(arg, UiCommandArg::Unknown);
    }

    #[test]
    fn a_session_new_meta_carries_what_the_client_sets() {
        let kage = |kage| NewSessionRequest {
            cwd: "/proj".into(),
            mcp_servers: Vec::new(),
            meta: Some(NewSessionMeta { kage: Some(kage) }),
        };
        roundtrip(
            &kage(NewSessionKage {
                background: Some(SessionBackground::Wake),
                permission_mode: Some("bypass".into()),
                no_record: false,
                system_prompt: Some("code carefully".into()),
                opt: Some(SessionOpt {
                    compaction_threshold: Some(0.5),
                    compaction_reserve_tokens: Some(8_192),
                    max_provider_retries: Some(2),
                    thinking_level: Some("high".into()),
                }),
                max_output_tokens: Some(8_192),
                external_agent: None,
                model: None,
                sent_prompts: vec!["01ARZ3NDEKTSV4RRFFQ69G5FAV".into()],
            }),
            serde_json::json!({
                "cwd": "/proj",
                "mcpServers": [],
                "_meta": {"kage": {
                    "background": "wake",
                    "permissionMode": "bypass",
                    "systemPrompt": "code carefully",
                    "opt": {
                        "compactionThreshold": 0.5,
                        "compactionReserveTokens": 8192,
                        "maxProviderRetries": 2,
                        "thinkingLevel": "high",
                    },
                    "maxOutputTokens": 8192,
                    "sentPrompts": ["01ARZ3NDEKTSV4RRFFQ69G5FAV"],
                }},
            }),
        );
    }

    #[test]
    fn session_reserve_override_is_optional_and_keeps_zero() {
        let legacy: SessionOpt = serde_json::from_value(serde_json::json!({})).unwrap();
        roundtrip(&legacy, serde_json::json!({}));
        for reserve in [0, 8_192, u32::MAX] {
            let value = serde_json::json!({"compactionReserveTokens": reserve});
            let opt: SessionOpt = serde_json::from_value(value.clone()).unwrap();
            roundtrip(&opt, value);
        }
    }

    #[test]
    fn new_session_selection_round_trips_and_is_optional() {
        let mut request = NewSessionRequest {
            cwd: "/project".into(),
            mcp_servers: vec![],
            meta: None,
        };
        roundtrip(
            &request,
            serde_json::json!({"cwd": "/project", "mcpServers": []}),
        );
        let legacy: NewSessionRequest = serde_json::from_value(serde_json::json!({
            "cwd": "/project"
        }))
        .unwrap();
        assert_eq!(legacy, request);

        request.meta = Some(NewSessionMeta {
            kage: Some(NewSessionKage {
                external_agent: Some("reviewer".into()),
                ..NewSessionKage::default()
            }),
        });
        roundtrip(
            &request,
            serde_json::json!({
                "cwd": "/project", "mcpServers": [],
                "_meta": {"kage": {"externalAgent": "reviewer"}}
            }),
        );
        roundtrip(&NewSessionKage::default(), serde_json::json!({}));
    }

    #[test]
    fn option_shapes_round_trip() {
        roundtrip(
            &OptionsResponse {
                options: vec![OptionEntry {
                    name: "agent_max_depth".into(),
                    toml: "agents.max_depth".into(),
                    doc: "How deep agents may nest.".into(),
                    kind: "int".into(),
                    min: Some(0),
                    max: Some(3),
                    values: Vec::new(),
                    default: serde_json::json!(1),
                    value: serde_json::json!(2),
                    configured: true,
                    live: false,
                }],
            },
            serde_json::json!({"options": [{
                "name": "agent_max_depth", "toml": "agents.max_depth",
                "doc": "How deep agents may nest.", "kind": "int", "min": 0, "max": 3,
                "default": 1, "value": 2, "configured": true, "live": false,
            }]}),
        );
        roundtrip(
            &OptionSetRequest {
                name: "thinking_level".into(),
                value: serde_json::json!("high"),
            },
            serde_json::json!({"name": "thinking_level", "value": "high"}),
        );
    }

    #[test]
    fn initialize_shapes_match_spec() {
        roundtrip(
            &InitializeRequest {
                protocol_version: 1,
                client_capabilities: ClientCapabilities {
                    fs: FsCapability {
                        read_text_file: true,
                        write_text_file: true,
                    },
                    terminal: true,
                    subagents: Some(serde_json::json!({})),
                    meta: None,
                },
                client_info: None,
            },
            serde_json::json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": {"readTextFile": true, "writeTextFile": true},
                    "terminal": true,
                    "subagents": {}
                }
            }),
        );
        roundtrip(
            &InitializeResponse {
                protocol_version: 1,
                agent_capabilities: AgentCapabilities {
                    load_session: true,
                    steer: true,
                    prompt_capabilities: PromptCapabilities {
                        image: false,
                        audio: false,
                        embedded_context: true,
                    },
                    mcp_capabilities: McpCapabilities {
                        http: true,
                        sse: false,
                    },
                    session_capabilities: SessionCapabilities {
                        list: Some(Supported {}),
                        resume: Some(Supported {}),
                        close: Some(Supported {}),
                    },
                },
                agent_info: Some(Implementation {
                    name: "kage".into(),
                    title: None,
                    version: Some("0.1.0".into()),
                }),
                auth_methods: vec![],
                meta: None,
            },
            serde_json::json!({
                "protocolVersion": 1,
                "agentCapabilities": {
                    "loadSession": true,
                    "steer": true,
                    "promptCapabilities": {
                        "image": false, "audio": false, "embeddedContext": true
                    },
                    "mcpCapabilities": {"http": true, "sse": false},
                    "sessionCapabilities": {"list": {}, "resume": {}, "close": {}}
                },
                "agentInfo": {"name": "kage", "version": "0.1.0"},
                "authMethods": []
            }),
        );
    }

    /// An unknown block type decodes to [`ContentBlock::Unknown`] so
    /// the update carrying it stays usable.
    #[test]
    fn unknown_content_block_decodes_without_failing() {
        let block: ContentBlock =
            serde_json::from_value(serde_json::json!({"type": "hologram"})).unwrap();
        assert_eq!(block, ContentBlock::Unknown);
        assert_eq!(block.as_text(), None);
        let known: ContentBlock =
            serde_json::from_value(serde_json::json!({"type": "text", "text": "hi"})).unwrap();
        assert_eq!(known, ContentBlock::text("hi"));
    }

    /// An unknown tool kind or status decodes to a fallback instead of
    /// failing the whole `tool_call`, and encodes back to a legal
    /// value.
    #[test]
    fn unknown_tool_kind_and_status_fall_back() {
        let call: ToolCall = serde_json::from_value(serde_json::json!({
            "toolCallId": "c1",
            "title": "shiny",
            "kind": "brand_new",
            "status": "brand_new"
        }))
        .unwrap();
        assert_eq!(call.kind, ToolKind::Other);
        assert_eq!(call.status, ToolCallStatus::Unknown);
        let encoded = serde_json::to_value(&call).unwrap();
        assert_eq!(encoded["kind"], serde_json::json!("other"));
        assert_eq!(encoded["status"], serde_json::json!("unknown"));
        let again: ToolCall = serde_json::from_value(encoded).unwrap();
        assert_eq!(again, call);
        let known: ToolCall = serde_json::from_value(serde_json::json!({
            "toolCallId": "c1",
            "title": "shiny",
            "kind": "execute",
            "status": "in_progress"
        }))
        .unwrap();
        assert_eq!(known.kind, ToolKind::Execute);
        assert_eq!(known.status, ToolCallStatus::InProgress);
    }

    /// An unknown subagent state decodes instead of dropping the
    /// `subagent_update` that carried it.
    #[test]
    fn unknown_subagent_state_decodes() {
        let update: SessionNotification = serde_json::from_value(serde_json::json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "subagent_update",
                "subagentSessionId": "child-1",
                "state": "dreaming"
            }
        }))
        .unwrap();
        let SessionUpdate::SubagentUpdate(sub) = update.update else {
            panic!("expected a subagent update");
        };
        assert_eq!(sub.state, Some(SubagentState::Unknown));
        assert_eq!(
            serde_json::to_value(&sub).unwrap()["state"],
            serde_json::json!("unknown")
        );
    }

    /// An unknown permission option kind decodes so the request keeps
    /// its other options and the ask still reaches the user.
    #[test]
    fn unknown_permission_option_kind_falls_back() {
        let request: RequestPermissionRequest = serde_json::from_value(serde_json::json!({
            "sessionId": "s1",
            "toolCall": {"toolCallId": "c1", "title": "t", "status": "pending"},
            "options": [
                {"optionId": "o1", "name": "New", "kind": "brand_new"},
                {"optionId": "o2", "name": "Allow", "kind": "allow_once"}
            ]
        }))
        .unwrap();
        assert_eq!(request.options[0].kind, PermissionOptionKind::Unknown);
        assert_eq!(request.options[1].kind, PermissionOptionKind::AllowOnce);
        assert_eq!(
            serde_json::to_value(&request).unwrap()["options"][0]["kind"],
            serde_json::json!("unknown")
        );
    }

    #[test]
    fn subagents_capability_is_any_value_but_false() {
        let caps = |json| serde_json::from_value::<ClientCapabilities>(json).unwrap();
        assert!(caps(serde_json::json!({"subagents": {}})).supports_subagents());
        assert!(caps(serde_json::json!({"subagents": true})).supports_subagents());
        assert!(!caps(serde_json::json!({"subagents": false})).supports_subagents());
        assert!(!caps(serde_json::json!({"subagents": null})).supports_subagents());
        assert!(!caps(serde_json::json!({})).supports_subagents());
    }

    #[test]
    fn default_agent_capabilities_advertise_nothing_new() {
        roundtrip(
            &AgentCapabilities::default(),
            serde_json::json!({
                "loadSession": false,
                "steer": false,
                "promptCapabilities": {"image": false, "audio": false, "embeddedContext": false},
                "mcpCapabilities": {"http": false, "sse": false},
                "sessionCapabilities": {}
            }),
        );
    }

    fn model_option() -> SessionConfigOption {
        SessionConfigOption {
            id: "model".into(),
            name: "Model".into(),
            description: None,
            category: Some(SessionConfigCategory::Model),
            kind: SessionConfigKind::Select,
            current_value: "a/one".into(),
            options: vec![
                SessionConfigSelectOption {
                    value: "a/one".into(),
                    name: "One".into(),
                    description: Some("the first".into()),
                },
                SessionConfigSelectOption {
                    value: "a/two".into(),
                    name: "Two".into(),
                    description: None,
                },
            ],
        }
    }

    fn model_option_json() -> serde_json::Value {
        serde_json::json!({
            "id": "model",
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": "a/one",
            "options": [
                {"value": "a/one", "name": "One", "description": "the first"},
                {"value": "a/two", "name": "Two"}
            ]
        })
    }

    #[test]
    fn config_option_shapes() {
        roundtrip(&model_option(), model_option_json());
        let mut goal = model_option();
        goal.id = "goal".into();
        goal.name = "Goal".into();
        goal.description = Some("what done looks like".into());
        goal.category = None;
        goal.kind = SessionConfigKind::Text;
        goal.current_value = "ship it".into();
        goal.options = vec![];
        roundtrip(
            &goal,
            serde_json::json!({
                "id": "goal",
                "name": "Goal",
                "description": "what done looks like",
                "type": "text",
                "currentValue": "ship it",
                "options": []
            }),
        );
        roundtrip(
            &SessionConfigOption {
                id: "thinking".into(),
                name: "Thinking".into(),
                description: Some("reasoning effort".into()),
                category: Some(SessionConfigCategory::ThoughtLevel),
                kind: SessionConfigKind::Select,
                current_value: "high".into(),
                options: vec![],
            },
            serde_json::json!({
                "id": "thinking",
                "name": "Thinking",
                "description": "reasoning effort",
                "category": "thought_level",
                "type": "select",
                "currentValue": "high",
                "options": []
            }),
        );
        roundtrip(
            &SetSessionConfigOptionRequest {
                session_id: "s1".into(),
                config_id: "model".into(),
                value: "a/two".into(),
            },
            serde_json::json!({"sessionId": "s1", "configId": "model", "value": "a/two"}),
        );
        roundtrip(
            &SetSessionConfigOptionResponse {
                config_options: Some(vec![model_option()]),
            },
            serde_json::json!({"configOptions": [model_option_json()]}),
        );
    }

    #[test]
    fn initialize_ignores_unfamiliar_optional_config() {
        let response: InitializeResponse = serde_json::from_value(serde_json::json!({
            "protocolVersion": 1,
            "agentCapabilities": {},
            "_meta": {"kage": {"configOptions": [
                model_option_json(),
                {"type": "vendor_control", "arbitrary": true}
            ]}}
        }))
        .unwrap();
        assert_eq!(
            response.meta.unwrap().kage.unwrap().config_options,
            [model_option()]
        );
    }

    #[test]
    fn session_responses_ignore_unfamiliar_optional_config() {
        let mut unfamiliar_category = model_option_json();
        unfamiliar_category["category"] = serde_json::json!("vendor_category");
        let options = serde_json::json!([
            model_option_json(),
            {"type": "vendor_control", "arbitrary": true},
            unfamiliar_category
        ]);
        let new: NewSessionResponse = serde_json::from_value(serde_json::json!({
            "sessionId": "upstream", "configOptions": options
        }))
        .unwrap();
        assert_eq!(new.session_id, "upstream");
        assert_eq!(new.config_options.len(), 2);
        assert_eq!(new.config_options[0], model_option());
        assert_eq!(new.config_options[1].category, None);
        assert!(
            serde_json::to_value(&new).unwrap()["configOptions"][1]
                .get("category")
                .is_none()
        );
        let response = serde_json::json!({"configOptions": options});
        let load: LoadSessionResponse = serde_json::from_value(response.clone()).unwrap();
        let resume: ResumeSessionResponse = serde_json::from_value(response.clone()).unwrap();
        let set: SetSessionConfigOptionResponse = serde_json::from_value(response).unwrap();
        let update: SessionUpdate = serde_json::from_value(serde_json::json!({
            "sessionUpdate": "config_option_update", "configOptions": options
        }))
        .unwrap();
        assert_eq!(load.config_options, new.config_options);
        assert_eq!(resume.config_options, new.config_options);
        assert_eq!(set.config_options, Some(new.config_options.clone()));
        assert_eq!(
            update,
            SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate {
                config_options: new.config_options,
            })
        );

        let mut invalid_category = model_option_json();
        invalid_category["category"] = serde_json::json!(42);
        for invalid in [
            serde_json::json!({"type":"select"}),
            serde_json::json!({"type":42}),
            serde_json::json!({"id":"x"}),
            invalid_category,
        ] {
            let result = serde_json::json!({"sessionId":"s", "configOptions":[invalid]});
            assert!(serde_json::from_value::<NewSessionResponse>(result.clone()).is_err());
            assert!(serde_json::from_value::<LoadSessionResponse>(result.clone()).is_err());
            assert!(serde_json::from_value::<ResumeSessionResponse>(result.clone()).is_err());
            assert!(
                serde_json::from_value::<SetSessionConfigOptionResponse>(result.clone()).is_err()
            );
            let mut update = result;
            update["sessionUpdate"] = serde_json::json!("config_option_update");
            assert!(serde_json::from_value::<SessionUpdate>(update).is_err());
        }
        let empty = serde_json::from_value::<SetSessionConfigOptionResponse>(serde_json::json!({}))
            .unwrap();
        assert!(empty.config_options.is_none());
        assert!(
            serde_json::from_value::<SessionUpdate>(serde_json::json!({
                "sessionUpdate": "config_option_update"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<NewSessionResponse>(serde_json::json!({
                "configOptions": []
            }))
            .is_err()
        );
    }

    #[test]
    fn session_method_shapes() {
        roundtrip(
            &NewSessionResponse {
                session_id: "s1".into(),
                config_options: vec![model_option()],
                modes: None,
            },
            serde_json::json!({"sessionId": "s1", "configOptions": [model_option_json()]}),
        );
        roundtrip(
            &NewSessionResponse {
                session_id: "s1".into(),
                config_options: vec![],
                modes: Some(SessionModes {
                    current_mode_id: "code".into(),
                    available_modes: vec![SessionMode {
                        id: "code".into(),
                        name: "Code".into(),
                        description: None,
                    }],
                }),
            },
            serde_json::json!({"sessionId": "s1", "modes": {"currentModeId": "code",
                "availableModes": [{"id": "code", "name": "Code"}]}}),
        );
        roundtrip(&LoadSessionResponse::default(), serde_json::json!({}));
        roundtrip(
            &LoadSessionResponse {
                config_options: vec![model_option()],
                modes: None,
            },
            serde_json::json!({"configOptions": [model_option_json()]}),
        );
        roundtrip(
            &ListSessionsRequest {
                cwd: Some("/w".into()),
                cursor: Some("50".into()),
            },
            serde_json::json!({"cwd": "/w", "cursor": "50"}),
        );
        roundtrip(&ListSessionsRequest::default(), serde_json::json!({}));
        roundtrip(
            &ListSessionsResponse {
                sessions: vec![
                    SessionInfo {
                        session_id: "s1".into(),
                        cwd: "/w".into(),
                        title: Some("Fix the build".into()),
                        updated_at: Some("2026-09-25T10:00:00Z".into()),
                        meta: None,
                    },
                    SessionInfo {
                        session_id: "s2".into(),
                        cwd: "/w".into(),
                        title: None,
                        updated_at: None,
                        meta: Some(SessionInfoMeta {
                            kage: Some(SessionInfoKage {
                                parent_session_id: Some("s1".into()),
                                external_agent: None,
                            }),
                        }),
                    },
                ],
                next_cursor: Some("50".into()),
            },
            serde_json::json!({
                "sessions": [
                    {
                        "sessionId": "s1",
                        "cwd": "/w",
                        "title": "Fix the build",
                        "updatedAt": "2026-09-25T10:00:00Z"
                    },
                    {"sessionId": "s2", "cwd": "/w", "_meta": {"kage": {"parentSessionId": "s1"}}}
                ],
                "nextCursor": "50"
            }),
        );
        roundtrip(
            &ResumeSessionRequest {
                session_id: "s1".into(),
                cwd: "/w".into(),
                mcp_servers: vec![],
                meta: None,
            },
            serde_json::json!({"sessionId": "s1", "cwd": "/w", "mcpServers": []}),
        );
        roundtrip(&ResumeSessionResponse::default(), serde_json::json!({}));
        roundtrip(
            &CloseSessionRequest {
                session_id: "s1".into(),
            },
            serde_json::json!({"sessionId": "s1"}),
        );
        roundtrip(&CloseSessionResponse {}, serde_json::json!({}));
    }

    #[test]
    fn mcp_server_shapes() {
        roundtrip(
            &McpServer::Stdio(McpServerStdio {
                name: "fs".into(),
                command: "/bin/mcp-fs".into(),
                args: vec!["--root".into(), "/w".into()],
                env: vec![EnvVariable {
                    name: "TOKEN".into(),
                    value: "x".into(),
                }],
            }),
            serde_json::json!({
                "name": "fs",
                "command": "/bin/mcp-fs",
                "args": ["--root", "/w"],
                "env": [{"name": "TOKEN", "value": "x"}]
            }),
        );
        let remote = McpServerHttp {
            name: "api".into(),
            url: "https://example.com/mcp".into(),
            headers: vec![HttpHeader {
                name: "Authorization".into(),
                value: "Bearer x".into(),
            }],
        };
        let remote_json = |kind| {
            serde_json::json!({
                "type": kind,
                "name": "api",
                "url": "https://example.com/mcp",
                "headers": [{"name": "Authorization", "value": "Bearer x"}]
            })
        };
        roundtrip(&McpServer::Http(remote.clone()), remote_json("http"));
        roundtrip(&McpServer::Sse(remote), remote_json("sse"));
        let load: LoadSessionRequest = serde_json::from_value(serde_json::json!({
            "sessionId": "s1",
            "cwd": "/w",
            "mcpServers": [
                {"name": "fs", "command": "mcp-fs", "args": [], "env": []},
                remote_json("http")
            ]
        }))
        .unwrap();
        assert!(matches!(load.mcp_servers[0], McpServer::Stdio(_)));
        assert!(matches!(load.mcp_servers[1], McpServer::Http(_)));
    }

    #[test]
    fn prompt_and_stop_reason_shapes() {
        roundtrip(
            &PromptRequest {
                session_id: "s1".into(),
                prompt: vec![ContentBlock::text("hello")],
                delivery: None,
                message_id: None,
            },
            serde_json::json!({
                "sessionId": "s1",
                "prompt": [{"type": "text", "text": "hello"}]
            }),
        );
        roundtrip(
            &PromptRequest {
                session_id: "s1".into(),
                prompt: vec![ContentBlock::text("look")],
                delivery: Some(PromptDelivery::Steer),
                message_id: None,
            },
            serde_json::json!({
                "sessionId": "s1",
                "prompt": [{"type": "text", "text": "look"}],
                "delivery": "steer"
            }),
        );
        let queued: PromptRequest = serde_json::from_value(serde_json::json!({
            "sessionId": "s1",
            "prompt": [],
            "delivery": "queue"
        }))
        .unwrap();
        assert_eq!(queued.delivery, Some(PromptDelivery::Queue));
        roundtrip(
            &PromptResponse {
                stop_reason: StopReason::EndTurn,
            },
            serde_json::json!({"stopReason": "end_turn"}),
        );
    }

    #[test]
    fn session_update_variants_shapes() {
        roundtrip(
            &SessionNotification {
                session_id: "s1".into(),
                update: SessionUpdate::AgentMessageChunk(MessageChunk {
                    content: ContentBlock::text("hi"),
                    meta: None,
                }),
            },
            serde_json::json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "hi"}
                }
            }),
        );
        roundtrip(
            &SessionUpdate::ToolCall(ToolCall {
                tool_call_id: "t1".into(),
                title: "shell".into(),
                name: None,
                locations: None,
                raw_output: None,
                kind: ToolKind::Execute,
                status: ToolCallStatus::Pending,
                content: vec![],
                raw_input: Some(serde_json::json!({"cmd": "ls"})),
                meta: None,
            }),
            serde_json::json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "t1",
                "title": "shell",
                "kind": "execute",
                "status": "pending",
                "rawInput": {"cmd": "ls"}
            }),
        );
    }

    /// A `swarm` call names its members and template under
    /// `_meta.kage.swarm`, on the announce and on the update that
    /// carries the whole input.
    #[test]
    fn swarm_tool_call_meta_shapes() {
        let meta = ToolCallMeta {
            kage: KageMeta {
                swarm: Some(SwarmMeta {
                    members: vec!["kage-core".into(), "kage-tui".into()],
                    template: Some("review {{item}}".into()),
                }),
                ..KageMeta::default()
            },
        };
        let json = serde_json::json!({
            "kage": {"swarm": {"members": ["kage-core", "kage-tui"], "template": "review {{item}}"}}
        });
        roundtrip(&meta, json.clone());
        roundtrip(
            &SessionUpdate::ToolCallUpdate(ToolCallUpdate {
                tool_call_id: "t1".into(),
                raw_input: Some(serde_json::json!({})),
                meta: Some(meta),
                ..ToolCallUpdate::default()
            }),
            serde_json::json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "t1",
                "rawInput": {},
                "_meta": json
            }),
        );
    }

    /// A resume-only swarm call carries the resumed session ids as its
    /// members and no template.
    #[test]
    fn swarm_meta_omits_an_absent_template() {
        let meta = ToolCallMeta {
            kage: KageMeta {
                swarm: Some(SwarmMeta {
                    members: vec!["01J8".into()],
                    template: None,
                }),
                ..KageMeta::default()
            },
        };
        roundtrip(
            &meta,
            serde_json::json!({"kage": {"swarm": {"members": ["01J8"]}}}),
        );
    }

    #[test]
    fn config_get_request_shapes() {
        roundtrip(&ConfigGetRequest::default(), serde_json::json!({}));
        roundtrip(
            &ConfigGetRequest {
                session_id: Some("s1".into()),
            },
            serde_json::json!({"sessionId": "s1"}),
        );
    }

    #[test]
    fn mcp_status_shapes() {
        roundtrip(
            &SessionNotification {
                session_id: "s1".into(),
                update: SessionUpdate::McpStatus(McpStatusUpdate {
                    name: "fs".into(),
                    status: McpServerStatus::Connected,
                }),
            },
            serde_json::json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "_kage/mcp_status",
                    "name": "fs",
                    "status": "connected"
                }
            }),
        );
        roundtrip(
            &SessionUpdate::McpStatus(McpStatusUpdate {
                name: "db".into(),
                status: McpServerStatus::Failed {
                    error: "spawn failed".into(),
                },
            }),
            serde_json::json!({
                "sessionUpdate": "_kage/mcp_status",
                "name": "db",
                "status": "failed",
                "error": "spawn failed"
            }),
        );
        roundtrip(
            &SessionUpdate::McpStatus(McpStatusUpdate {
                name: "api".into(),
                status: McpServerStatus::NeedsAuth,
            }),
            serde_json::json!({
                "sessionUpdate": "_kage/mcp_status",
                "name": "api",
                "status": "needs_auth"
            }),
        );
    }

    #[test]
    fn fs_request_and_result_shapes() {
        roundtrip(
            &FsRequest {
                session_id: "s1".into(),
                op: FsOp::List,
                path: "src".into(),
            },
            serde_json::json!({"sessionId": "s1", "op": "list", "path": "src"}),
        );
        roundtrip(
            &FsRequest {
                session_id: "s1".into(),
                op: FsOp::Read,
                path: String::new(),
            },
            serde_json::json!({"sessionId": "s1", "op": "read", "path": ""}),
        );
        roundtrip(
            &FsResult::List(FsListResult {
                entries: vec![
                    FsEntry {
                        path: "src".into(),
                        kind: FsKind::Directory,
                        size: 0,
                    },
                    FsEntry {
                        path: "src/lib.rs".into(),
                        kind: FsKind::File,
                        size: 512,
                    },
                    FsEntry {
                        path: "link".into(),
                        kind: FsKind::Other,
                        size: 0,
                    },
                ],
                truncated: true,
            }),
            serde_json::json!({
                "op": "list",
                "entries": [
                    {"path": "src", "kind": "directory", "size": 0},
                    {"path": "src/lib.rs", "kind": "file", "size": 512},
                    {"path": "link", "kind": "other", "size": 0}
                ],
                "truncated": true
            }),
        );
        roundtrip(
            &FsResult::Read(FsReadResult {
                content: "hello".into(),
                truncated: false,
                binary: false,
            }),
            serde_json::json!({"op": "read", "content": "hello", "truncated": false, "binary": false}),
        );
        roundtrip(
            &FsResult::Read(FsReadResult {
                content: String::new(),
                truncated: true,
                binary: true,
            }),
            serde_json::json!({
                "op": "read",
                "content": "",
                "truncated": true,
                "binary": true
            }),
        );
    }

    #[test]
    fn usage_info_and_config_update_shapes() {
        roundtrip(
            &SessionUpdate::UsageUpdate(UsageUpdate {
                used: 1200,
                size: 200_000,
                cost: Some(Cost {
                    amount: 0.25,
                    currency: "USD".into(),
                }),
                meta: None,
            }),
            serde_json::json!({
                "sessionUpdate": "usage_update",
                "used": 1200,
                "size": 200_000,
                "cost": {"amount": 0.25, "currency": "USD"}
            }),
        );
        roundtrip(
            &SessionUpdate::UsageUpdate(UsageUpdate {
                used: 5,
                size: 10,
                cost: None,
                meta: None,
            }),
            serde_json::json!({"sessionUpdate": "usage_update", "used": 5, "size": 10}),
        );
        roundtrip(
            &SessionUpdate::UsageUpdate(UsageUpdate {
                used: 5,
                size: 10,
                cost: None,
                meta: Some(UsageMeta {
                    kage: Some(UsageTokens {
                        input: 3,
                        output: 2,
                        cache_read: 7,
                        cache_write: 1,
                        cost_status: CostStatus::default(),
                        context_estimated: false,
                    }),
                }),
            }),
            serde_json::json!({
                "sessionUpdate": "usage_update",
                "used": 5,
                "size": 10,
                "_meta": {"kage": {"input": 3, "output": 2, "cacheRead": 7, "cacheWrite": 1}}
            }),
        );
        roundtrip(
            &SessionUpdate::SessionInfoUpdate(SessionInfoUpdate {
                title: Some("Fix the build".into()),
                updated_at: Some("2026-09-25T10:00:00Z".into()),
                history_cursor: None,
                history_end: None,
            }),
            serde_json::json!({
                "sessionUpdate": "session_info_update",
                "title": "Fix the build",
                "updatedAt": "2026-09-25T10:00:00Z"
            }),
        );
        roundtrip(
            &SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate {
                config_options: vec![model_option()],
            }),
            serde_json::json!({
                "sessionUpdate": "config_option_update",
                "configOptions": [model_option_json()]
            }),
        );
    }

    #[test]
    fn subagent_update_shapes() {
        roundtrip(
            &SessionUpdate::SubagentUpdate(SubagentUpdate {
                subagent_session_id: "child".into(),
                name: Some("reviewer".into()),
                task: Some("review the diff".into()),
                capabilities: Some(SubagentSessionCapabilities { cancel: true }),
                state: None,
                tool_call_id: Some("call_agent".into()),
                ..SubagentUpdate::default()
            }),
            serde_json::json!({
                "sessionUpdate": "subagent_update",
                "subagentSessionId": "child",
                "name": "reviewer",
                "task": "review the diff",
                "capabilities": {"cancel": true},
                "toolCallId": "call_agent"
            }),
        );
        for (state, name) in [
            (SubagentState::Running, "running"),
            (SubagentState::Completed, "completed"),
            (SubagentState::Failed, "failed"),
            (SubagentState::Cancelled, "cancelled"),
            (SubagentState::Paused, "paused"),
        ] {
            roundtrip(
                &SessionUpdate::SubagentUpdate(SubagentUpdate {
                    subagent_session_id: "child".into(),
                    state: Some(state),
                    ..SubagentUpdate::default()
                }),
                serde_json::json!({
                    "sessionUpdate": "subagent_update",
                    "subagentSessionId": "child",
                    "state": name
                }),
            );
        }
    }

    /// A swarm child's update carries its batch membership, and a
    /// rate-limited one pauses with a reason.
    #[test]
    fn subagent_swarm_and_paused_shapes() {
        roundtrip(
            &SessionUpdate::SubagentUpdate(SubagentUpdate {
                subagent_session_id: "child".into(),
                swarm: Some(SubagentSwarm {
                    id: "swarm_01J8".into(),
                    item: "kage-core".into(),
                    index: 0,
                    total: 2,
                }),
                ..SubagentUpdate::default()
            }),
            serde_json::json!({
                "sessionUpdate": "subagent_update",
                "subagentSessionId": "child",
                "swarm": {"id": "swarm_01J8", "item": "kage-core", "index": 0, "total": 2}
            }),
        );
        roundtrip(
            &SessionUpdate::SubagentUpdate(SubagentUpdate {
                subagent_session_id: "child".into(),
                state: Some(SubagentState::Paused),
                reason: Some("rate limited; retrying in 3s".into()),
                ..SubagentUpdate::default()
            }),
            serde_json::json!({
                "sessionUpdate": "subagent_update",
                "subagentSessionId": "child",
                "state": "paused",
                "reason": "rate limited; retrying in 3s"
            }),
        );
    }

    #[test]
    fn swarm_resume_shapes() {
        roundtrip(
            &SwarmResumeRequest {
                session_id: "s1".into(),
                members: BTreeMap::from([("01J8".into(), "go on".into())]),
            },
            serde_json::json!({"sessionId": "s1", "members": {"01J8": "go on"}}),
        );
        roundtrip(
            &SwarmResumeResponse {
                resumed: vec!["01J8".into()],
            },
            serde_json::json!({"resumed": ["01J8"]}),
        );
    }

    #[test]
    fn turn_update_shapes() {
        roundtrip(
            &SessionUpdate::Turn(TurnUpdate {
                phase: TurnPhase::Start,
                reason: None,
                at: None,
                took_ms: None,
                turn: None,
            }),
            serde_json::json!({"sessionUpdate": "_kage/turn", "phase": "start"}),
        );
        for (reason, name) in [
            (TurnReason::ToolCalls, "tool_calls"),
            (TurnReason::NoToolCalls, "no_tool_calls"),
        ] {
            roundtrip(
                &SessionUpdate::Turn(TurnUpdate {
                    phase: TurnPhase::End,
                    reason: Some(reason),
                    at: None,
                    took_ms: None,
                    turn: None,
                }),
                serde_json::json!({
                    "sessionUpdate": "_kage/turn",
                    "phase": "end",
                    "reason": name
                }),
            );
        }
    }

    #[test]
    fn run_update_shapes() {
        roundtrip(
            &SessionUpdate::Run(RunUpdate {
                phase: RunPhase::Start,
                stop_reason: None,
                error: None,
                turn: None,
                at: None,
                took_ms: None,
            }),
            serde_json::json!({"sessionUpdate": "_kage/run", "phase": "start"}),
        );
        roundtrip(
            &SessionUpdate::Run(RunUpdate {
                phase: RunPhase::End,
                stop_reason: Some(StopReason::EndTurn),
                error: None,
                turn: None,
                at: None,
                took_ms: None,
            }),
            serde_json::json!({"sessionUpdate": "_kage/run", "phase": "end", "stopReason": "end_turn"}),
        );
        roundtrip(
            &SessionUpdate::Run(RunUpdate {
                phase: RunPhase::End,
                stop_reason: None,
                error: Some("provider down".into()),
                turn: None,
                at: None,
                took_ms: None,
            }),
            serde_json::json!({"sessionUpdate": "_kage/run", "phase": "end", "error": "provider down"}),
        );
    }

    #[test]
    fn notice_update_shapes() {
        for (tone, name) in [
            (NoticeTone::Info, "info"),
            (NoticeTone::Warn, "warn"),
            (NoticeTone::Error, "error"),
            (NoticeTone::Success, "success"),
        ] {
            roundtrip(
                &SessionUpdate::Notice(NoticeUpdate {
                    transient: false,
                    tone,
                    text: "heads up".into(),
                    kind: None,
                }),
                serde_json::json!({
                    "sessionUpdate": "_kage/notice",
                    "tone": name,
                    "text": "heads up"
                }),
            );
        }
    }

    #[test]
    fn notice_kind_roundtrips() {
        roundtrip(
            &SessionUpdate::Notice(NoticeUpdate {
                transient: false,
                tone: NoticeTone::Info,
                text: "heads up".into(),
                kind: Some(HISTORY_NOTICE_KIND.into()),
            }),
            serde_json::json!({
                "sessionUpdate": "_kage/notice",
                "tone": "info",
                "text": "heads up",
                "kind": "kage:history_notice"
            }),
        );
    }

    #[test]
    fn transient_notice_update_roundtrips() {
        roundtrip(
            &SessionUpdate::Notice(NoticeUpdate {
                transient: true,
                tone: NoticeTone::Warn,
                text: "heads up".into(),
                kind: None,
            }),
            serde_json::json!({
                "sessionUpdate": "_kage/notice",
                "transient": true,
                "tone": "warn",
                "text": "heads up"
            }),
        );
    }

    #[test]
    fn compaction_update_shapes() {
        roundtrip(
            &SessionUpdate::Compaction(CompactionUpdate {
                phase: CompactionPhase::Complete,
                kept: Some(4),
                summarized: Some(12),
                before: Some(1200),
                after: Some(300),
                summary: Some("framed summary".into()),
            }),
            serde_json::json!({
                "sessionUpdate": "_kage/compaction",
                "phase": "complete",
                "kept": 4,
                "summarized": 12,
                "before": 1200,
                "after": 300,
                "summary": "framed summary"
            }),
        );
    }

    #[test]
    fn compaction_started_shapes() {
        roundtrip(
            &SessionUpdate::Compaction(CompactionUpdate {
                phase: CompactionPhase::Started,
                kept: Some(4),
                summarized: Some(12),
                before: None,
                after: None,
                summary: None,
            }),
            serde_json::json!({
                "sessionUpdate": "_kage/compaction",
                "phase": "started",
                "kept": 4,
                "summarized": 12
            }),
        );
    }

    #[test]
    fn compaction_aborted_shapes() {
        roundtrip(
            &SessionUpdate::Compaction(CompactionUpdate {
                phase: CompactionPhase::Aborted,
                kept: None,
                summarized: None,
                before: None,
                after: None,
                summary: None,
            }),
            serde_json::json!({
                "sessionUpdate": "_kage/compaction",
                "phase": "aborted"
            }),
        );
    }

    #[test]
    fn compaction_update_without_a_phase_reads_complete() {
        let note: SessionNotification = serde_json::from_value(serde_json::json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "_kage/compaction",
                "kept": 4,
                "before": 1200,
                "after": 300
            }
        }))
        .unwrap();
        let SessionUpdate::Compaction(update) = note.update else {
            panic!("expected a compaction update");
        };
        assert_eq!(update.phase, CompactionPhase::Complete);
        assert_eq!(update.kept, Some(4));
        assert_eq!(update.before, Some(1200));
        assert_eq!(update.after, Some(300));
        assert_eq!(update.summarized, None);
        assert_eq!(update.summary, None);
    }

    #[test]
    fn unknown_session_update_parses_as_unknown() {
        let note: SessionNotification = serde_json::from_value(serde_json::json!({
            "sessionId": "s1",
            "update": {"sessionUpdate": "compaction_update", "phase": "started"}
        }))
        .unwrap();
        assert_eq!(note.update, SessionUpdate::Unknown);
    }

    #[test]
    fn request_permission_outcome_shapes() {
        roundtrip(
            &RequestPermissionResponse {
                outcome: PermissionOutcome::Selected(SelectedOption {
                    option_id: "allow".into(),
                }),
            },
            serde_json::json!({"outcome": {"outcome": "selected", "optionId": "allow"}}),
        );
        roundtrip(
            &RequestPermissionResponse {
                outcome: PermissionOutcome::Cancelled,
            },
            serde_json::json!({"outcome": {"outcome": "cancelled"}}),
        );
        roundtrip(
            &PermissionOption {
                option_id: "a".into(),
                name: "Allow".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            serde_json::json!({"optionId": "a", "name": "Allow", "kind": "allow_once"}),
        );
    }

    /// A plan-mode review carries the plan document to the client under
    /// `_meta.kage.planReview`, and a revise answer brings the user's
    /// requested changes back through the same field.
    #[test]
    fn plan_review_shapes() {
        roundtrip(
            &RequestPermissionRequest {
                session_id: "s1".into(),
                tool_call: ToolCallUpdate {
                    tool_call_id: "t1".into(),
                    title: Some("exit_plan".into()),
                    ..ToolCallUpdate::default()
                },
                options: vec![
                    PermissionOption {
                        option_id: "approve".into(),
                        name: "Approve".into(),
                        kind: PermissionOptionKind::AllowOnce,
                    },
                    PermissionOption {
                        option_id: "revise".into(),
                        name: "Revise".into(),
                        kind: PermissionOptionKind::RejectOnce,
                    },
                    PermissionOption {
                        option_id: "reject".into(),
                        name: "Reject".into(),
                        kind: PermissionOptionKind::RejectOnce,
                    },
                ],
                meta: Some(RequestMeta {
                    kage: KageMeta {
                        plan_review: Some(PlanReview {
                            plan: Some("# Fix the build".into()),
                            revision: None,
                        }),
                        ..KageMeta::default()
                    },
                }),
            },
            serde_json::json!({
                "sessionId": "s1",
                "toolCall": {"toolCallId": "t1", "title": "exit_plan"},
                "options": [
                    {"optionId": "approve", "name": "Approve", "kind": "allow_once"},
                    {"optionId": "revise", "name": "Revise", "kind": "reject_once"},
                    {"optionId": "reject", "name": "Reject", "kind": "reject_once"}
                ],
                "_meta": {"kage": {"planReview": {"plan": "# Fix the build"}}}
            }),
        );
        roundtrip(
            &RequestPermissionResult {
                outcome: PermissionOutcome::Selected(SelectedOption {
                    option_id: "revise".into(),
                }),
                meta: Some(RequestMeta {
                    kage: KageMeta {
                        plan_review: Some(PlanReview {
                            plan: None,
                            revision: Some("also add tests".into()),
                        }),
                        ..KageMeta::default()
                    },
                }),
            },
            serde_json::json!({
                "outcome": {"outcome": "selected", "optionId": "revise"},
                "_meta": {"kage": {"planReview": {"revision": "also add tests"}}}
            }),
        );
        let plain: RequestPermissionResponse = serde_json::from_value(serde_json::json!({
            "outcome": {"outcome": "selected", "optionId": "approve"},
            "_meta": {"kage": {"planReview": {"revision": "x"}}}
        }))
        .unwrap();
        assert_eq!(
            plain.outcome,
            PermissionOutcome::Selected(SelectedOption {
                option_id: "approve".into()
            })
        );
    }
    #[test]
    fn attempt_output_capability_is_opt_in() {
        let absent: KageClientCapabilities = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(!absent.attempt_output);
        assert_eq!(serde_json::to_value(absent).unwrap(), serde_json::json!({}));
        assert!(!ClientCapabilities::default().supports_attempt_output());
        let caps: ClientCapabilities = serde_json::from_value(serde_json::json!({
            "_meta": {"kage": {"attemptOutput": true}}
        }))
        .unwrap();
        assert!(caps.supports_attempt_output());
        assert_eq!(
            serde_json::to_value(caps).unwrap()["_meta"]["kage"],
            serde_json::json!({"attemptOutput": true})
        );
    }

    #[test]
    fn message_attempt_updates_round_trip() {
        for (phase, value) in [(MessagePhase::Start, "start"), (MessagePhase::End, "end")] {
            roundtrip(
                &SessionUpdate::Message(MessageUpdate {
                    message_id: "m1".into(),
                    phase,
                }),
                serde_json::json!({
                    "sessionUpdate": "_kage/message", "messageId": "m1", "phase": value
                }),
            );
        }
        roundtrip(
            &SessionUpdate::ProviderRetry(ProviderRetryUpdate {
                message_id: Some("m1".into()),
                attempt: 2,
                max_attempts: 4,
                wait_secs: 1,
                wait_ms: 1250,
                requested_secs: Some(300),
                error: "busy".into(),
            }),
            serde_json::json!({
                "sessionUpdate": "_kage/provider_retry", "messageId": "m1", "attempt": 2,
                "maxAttempts": 4, "waitSecs": 1, "waitMs": 1250,
                "requestedSecs": 300, "error": "busy"
            }),
        );
        roundtrip(
            &SessionUpdate::ProviderRetry(ProviderRetryUpdate {
                message_id: None,
                attempt: 1,
                max_attempts: 4,
                wait_secs: 0,
                wait_ms: 250,
                requested_secs: None,
                error: "busy".into(),
            }),
            serde_json::json!({
                "sessionUpdate": "_kage/provider_retry", "attempt": 1,
                "maxAttempts": 4, "waitSecs": 0, "waitMs": 250, "error": "busy"
            }),
        );
    }
    #[test]
    fn media_read_uses_camel_case_and_defaults_to_all_media() {
        let request: MediaReadRequest = serde_json::from_value(serde_json::json!({
            "sessionId": "session"
        }))
        .unwrap();
        assert!(!request.image_only);
        assert!(!request.metadata_only);
        roundtrip(
            &MediaReadRequest {
                session_id: "session".into(),
                image_only: true,
                metadata_only: true,
            },
            serde_json::json!({"sessionId": "session", "imageOnly": true, "metadataOnly": true}),
        );
        roundtrip(
            &MediaReadResponse {
                mime: "audio/mpeg".into(),
                data: "Y2xpcA==".into(),
                sha256: "digest".into(),
            },
            serde_json::json!({"mime": "audio/mpeg", "data": "Y2xpcA==", "sha256": "digest"}),
        );
        assert!(
            serde_json::from_value::<MediaReadResponse>(serde_json::json!({
                "mime": "image/png", "data": "aW1hZ2U="
            }))
            .is_err()
        );
    }
}
