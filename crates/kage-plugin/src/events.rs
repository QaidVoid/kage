//! The events the host fires and what their handlers may answer.
//!
//! Most events fire at turn boundaries. The `message_*` events fire
//! while the model streams. An event nobody subscribes to costs one
//! count lookup. [`KNOWN_EVENTS`] is the catalog. A `session_before_*`
//! handler can stop or redirect a session action, see
//! [`SessionOpDecision`].

use std::path::PathBuf;

/// Every event name with its dispatch kind and a one-line summary. The single source of truth for runtime
/// introspection (`:events`) so the catalog cannot drift from what
/// the host actually fires. Kinds: `notification` (return ignored),
/// `transform` (chained, may replace the payload), `predicate` (any
/// `true` short-circuits), `veto` (first decision wins).
pub const KNOWN_EVENTS: &[(&str, &str, &str)] = &[
    (
        "before_agent_start",
        "notification",
        "before the first provider call",
    ),
    (
        "agent_start",
        "notification",
        "loop about to call the provider",
    ),
    ("agent_end", "notification", "loop returned (ok or error)"),
    ("turn_start", "notification", "a new inner turn is starting"),
    (
        "turn_end",
        "notification",
        "the turn's provider stream closed",
    ),
    (
        "message_start",
        "notification",
        "model began an assistant message",
    ),
    (
        "message_update",
        "notification",
        "model emitted a text delta",
    ),
    (
        "message_end",
        "notification",
        "model finished an assistant turn",
    ),
    (
        "after_provider_response",
        "notification",
        "provider stream closed, with the payload of message_end",
    ),
    ("tool_call", "notification", "a tool invocation began"),
    ("tool_update", "notification", "mid-execution tool progress"),
    ("tool_result", "notification", "a tool produced output"),
    ("model_select", "notification", "active model changed"),
    (
        "thinking_level_select",
        "notification",
        "thinking level changed",
    ),
    (
        "user_shell",
        "notification",
        "inline `!cmd` from input completed",
    ),
    (
        "permission_mode_select",
        "notification",
        "permission mode changed",
    ),
    ("option_set", "notification", "an option changed"),
    (
        "color_scheme",
        "notification",
        "the theme's base groups changed",
    ),
    (
        "user",
        "notification",
        "fired by the host or a package with a pattern",
    ),
    (
        "resources_discover",
        "notification",
        "return {skills?,templates?,themes?} dirs",
    ),
    (
        "transform_context",
        "transform",
        "rewrite message history before send",
    ),
    (
        "before_provider_request",
        "transform",
        "patch the outgoing StreamRequest",
    ),
    (
        "compact_prepare",
        "transform",
        "customize or skip compaction summary",
    ),
    (
        "should_stop_after_turn",
        "predicate",
        "true abandons the run after a turn",
    ),
    (
        "session_before_switch",
        "veto",
        "veto/patch a session switch",
    ),
    ("session_before_fork", "veto", "veto/patch a fork point"),
];

/// Whether an event requires the `context` capability: its payload carries
/// conversation or prompt text, or when it feeds the prompt: the
/// transforms, the system-prompt notification, every stream event a
/// plugin could reassemble a transcript from, the tool events, whose
/// payloads carry raw tool arguments and full tool outputs, and
/// `resources_discover`, whose directories can shadow user skills.
/// Everything else is base surface.
pub(crate) fn carries_context(event: &str) -> bool {
    matches!(
        event,
        "transform_context"
            | "before_provider_request"
            | "compact_prepare"
            | "before_agent_start"
            | "message_start"
            | "message_update"
            | "message_end"
            | "after_provider_response"
            | "user"
            | "tool_call"
            | "tool_update"
            | "tool_result"
            | "resources_discover"
    )
}

/// Resource directories packages contribute, in load order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveryEntries {
    /// Directories the host should walk when loading SKILL.md files,
    /// in addition to its built-in user/project dirs.
    pub skills: Vec<PathBuf>,
    /// Directories the host should walk when loading prompt templates.
    pub templates: Vec<PathBuf>,
    /// Directories the host should walk when loading theme files.
    pub themes: Vec<PathBuf>,
    /// Directories the host should walk when loading agent definitions.
    pub agents: Vec<PathBuf>,
}

/// Outcome of a session-op pre-hook (`session_before_switch` or
/// `session_before_fork`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionOpDecision {
    /// Run the action against the original target.
    Proceed,
    /// Abandon the action. `reason` is human-facing.
    Cancel {
        /// Reason text the host can show in a toast or error block.
        reason: String,
        /// The package whose handler cancelled, when the host can name
        /// it.
        owner: Option<String>,
    },
    /// Run the action against the patched target instead.
    Patch {
        /// The patched target the host should act on instead.
        target: String,
        /// The package whose handler patched, when the host can name
        /// it.
        owner: Option<String>,
    },
}
