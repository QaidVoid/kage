//! Streaming events emitted by the agent loop and consumed by hosts.
//!
//! This is the only public interface from the loop to the outside world.
//! TUI, CLI, plugins, and editor integrations each subscribe to the same
//! event alphabet.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::message::{Message, MessageId, ToolCallId};

/// Why a provider's stream ended.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// Model decided the turn was complete.
    EndTurn,
    /// Hit the max output token limit.
    MaxTokens,
    /// Matched a stop sequence.
    StopSequence,
    /// Stopped because the model emitted tool calls awaiting execution.
    ToolUse,
    /// Anything else (refusal, internal stop, unknown).
    #[default]
    Other,
}

/// Token usage reported by a provider for one assistant turn.
///
/// The four fields do not overlap, so their sum is the turn's context
/// fill. Providers whose APIs count cached tokens inside the prompt
/// subtract them from `input`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Prompt tokens neither read from nor written to the prompt cache.
    pub input: u64,
    /// Tokens emitted by the model.
    pub output: u64,
    /// Tokens served from the provider's prompt cache.
    pub cache_read: u64,
    /// Tokens written to the provider's prompt cache for future reuse.
    pub cache_write: u64,
}

/// How one reply of the model went: its timing, and the limits the
/// provider reported with it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReplyStats {
    /// Milliseconds from sending the request to the first piece of text,
    /// thinking, media or a tool call. `None` when the reply had none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_token_ms: Option<u64>,
    /// Milliseconds from sending the request to the end of the reply.
    #[serde(default)]
    pub took_ms: u64,
    /// The provider's usage limits. Empty when it reports none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<RateLimit>,
}

/// One usage limit of the account a request ran on, as the provider
/// reported it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RateLimit {
    /// What is limited, such as `requests`, `input_tokens`, or `5h` for
    /// the use within a window of five hours.
    pub name: String,
    /// The share already used, from 0 to 100.
    pub used_percent: f64,
    /// When the limit is whole again, where the provider says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Output of a single tool execution carried back through the event stream.
///
/// Tools may also emit progress via a separate channel during execution; this
/// type carries the final result that the loop appends to history as a
/// [`crate::Content::ToolResultBlock`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    /// Whether the tool reported failure.
    pub is_error: bool,
    /// Stringified output. Goes verbatim into the next assistant turn's input.
    pub text: String,
    /// Optional structured detail channel for richer rendering by the host.
    ///
    /// Tools that produce structured data (diffs, file lists, exit codes,
    /// match counts) populate this field so the TUI can render a richer
    /// view than the plain `text` body alone. Tools that produce only
    /// human-readable text leave it as `None`.
    ///
    /// Conventional fields, by tool family:
    /// * `bash`: `{ exit_code, stdout_truncated, stderr_truncated, cwd }`
    /// * `edit`: `{ path, replacements, diff }` (diff is unified-diff text)
    /// * `write`: `{ path, bytes }`
    /// * `read`: typically `None`; the body is the entire payload
    /// * `find` / `glob`: `{ pattern, matches, paths }`
    /// * `grep`: `{ pattern, matches, truncated }`
    /// * `ls`: `{ entries }` (the rendered listing as a list)
    /// * `web_fetch`: `{ url, status, content_type, truncated }`
    ///
    /// Hosts MUST tolerate missing fields: never `unwrap` on a structured
    /// payload. New tools should follow the same pattern when adding
    /// new families.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured: Option<serde_json::Value>,
    /// When every tool in a single batch sets this to `true`, the loop
    /// returns after the turn without consulting follow-ups. Used by
    /// tools like `task_done` that signal a successful exit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub terminate: bool,
    /// Media the tool produced, such as an image it generated. Unlike
    /// `structured`, media go into history with the result: hosts show
    /// them with the call, and a model that reads images sees them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<ToolMedia>,
}

/// One piece of media a tool produced.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolMedia {
    /// MIME type, such as `image/png`.
    pub mime: String,
    /// The bytes, base64-encoded without a `data:` prefix.
    pub data: String,
}

/// Per-million-token prices for one model, in USD.
///
/// Cache-read and cache-write are optional because not every provider
/// distinguishes them; [`TokenCost::from_usage`] says how a missing
/// rate is billed.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelCost {
    /// Dollars per million input (prompt) tokens.
    pub input: f64,
    /// Dollars per million output (completion) tokens.
    pub output: f64,
    /// Dollars per million tokens read from the provider's prompt cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    /// Dollars per million tokens written into the provider's prompt
    /// cache for a future turn to reuse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
}

impl ModelCost {
    /// Whether pricing `usage` uses a fallback rate for a cache
    /// category this model does not price, so the resulting cost is an
    /// estimate rather than a recorded figure.
    #[must_use]
    pub fn uses_cache_rate_fallback(&self, usage: &TokenUsage) -> bool {
        (usage.cache_read > 0 && self.cache_read.is_none())
            || (usage.cache_write > 0 && self.cache_write.is_none())
    }
}

/// Dollar cost of one turn's [`TokenUsage`] given a per-million pricing
/// table. All values in USD.
///
/// Cache-read tokens fall back to the input rate when the model's
/// cache-read price is missing; cache-write falls back to the output
/// rate (a conservative estimate that won't undercount).
/// [`ModelCost::uses_cache_rate_fallback`] reports when a fallback was
/// used, so a caller can mark the result estimated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenCost {
    /// Dollars spent on prompt tokens this turn.
    pub input: f64,
    /// Dollars spent on completion tokens this turn.
    pub output: f64,
    /// Dollars billed for prompt-cache reads.
    pub cache_read: f64,
    /// Dollars billed for prompt-cache writes.
    pub cache_write: f64,
    /// Sum of the other four fields.
    pub total: f64,
}

impl TokenCost {
    /// Apply per-million pricing to a `TokenUsage` to produce a
    /// concrete cost in dollars. Each component is computed as
    /// `tokens * rate_per_million / 1_000_000`.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "token counts stay far below 2^52, where f64 is exact"
    )]
    pub fn from_usage(
        usage: &TokenUsage,
        input_per_m: f64,
        output_per_m: f64,
        cache_read_per_m: Option<f64>,
        cache_write_per_m: Option<f64>,
    ) -> Self {
        let cache_read_rate = cache_read_per_m.unwrap_or(input_per_m);
        let cache_write_rate = cache_write_per_m.unwrap_or(output_per_m);
        let scale = 1_000_000.0;
        let input = usage.input as f64 * input_per_m / scale;
        let output = usage.output as f64 * output_per_m / scale;
        let cache_read = usage.cache_read as f64 * cache_read_rate / scale;
        let cache_write = usage.cache_write as f64 * cache_write_rate / scale;
        Self {
            input,
            output,
            cache_read,
            cache_write,
            total: input + output + cache_read + cache_write,
        }
    }

    /// Add `other` into `self` field-by-field. Used to accumulate
    /// session-level cost across turns.
    pub fn add(&mut self, other: Self) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.total += other.total;
    }
}

/// Mid-execution progress update emitted by a long-running tool.
///
/// Tools call `ToolContext::update` from `kage-tools` during `execute`
/// to stream progress without buffering everything into the final
/// [`ToolOutput::text`]. The loop wraps each call in a
/// [`LoopEvent::ToolUpdate`] event the host can render live.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolUpdate {
    /// Human-readable progress line (e.g. `"12/45 crates compiled"`).
    pub content: String,
    /// Optional structured payload mirroring [`ToolOutput::structured`] for
    /// richer rendering by the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured: Option<serde_json::Value>,
}

/// Reason the loop emitted an [`LoopEvent::Error`].
///
/// Carried inside events so it can travel across the rpc boundary without
/// losing the variant. Hosts pattern-match on the variant; the trailing
/// `message` fields are human-readable but not API-stable.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LoopError {
    /// The run could not start on its model: kage does not know it, or has
    /// no credentials for a provider. Retrying changes nothing.
    #[error("{message}")]
    Model {
        /// Human-readable detail, naming the remedy.
        message: String,
    },
    /// Provider request or stream failed.
    #[error("provider error: {message}")]
    Provider {
        /// Human-readable detail.
        message: String,
    },
    /// The provider rate limited the request and the loop's own
    /// retries were exhausted. Carries the provider's backoff hint so
    /// a host may retry later with it.
    #[error("rate limited: {message}")]
    RateLimited {
        /// Human-readable detail.
        message: String,
        /// Provider-supplied hint in seconds, when one was sent.
        retry_after_secs: Option<u64>,
    },
    /// The provider rejected the credentials (missing, expired, or
    /// revoked). Re-authenticating is the remedy; retrying is not.
    #[error("authentication failed: {message}")]
    Auth {
        /// Provider-supplied detail, without the raw response body.
        message: String,
    },
    /// A tool invocation raised an error the loop could not recover from.
    #[error("tool '{name}' error: {message}")]
    Tool {
        /// Tool name.
        name: String,
        /// Human-readable detail.
        message: String,
    },
    /// A history compaction failed: the summarizer call did not
    /// produce a summary. The conversation is untouched, so hosts can
    /// keep going with the full history; whether the run continues is
    /// the caller's policy, not this variant's.
    #[error("compaction failed: {message}")]
    Compaction {
        /// Human-readable detail, naming the underlying failure.
        message: String,
    },
    /// The loop was cancelled via its cancellation token.
    #[error("cancelled")]
    Cancelled,
    /// The conversation history exceeded the context window even after
    /// compaction.
    #[error("context overflow: history exceeds the model's window even after compaction")]
    ContextOverflow,
    /// A host-supplied hook returned an error the loop could not recover
    /// from. Carries the hook name so the host can surface which extension
    /// point failed (for example `transform_context`).
    #[error("hook '{hook}' failed: {message}")]
    HookFailed {
        /// Identifier of the hook method that failed.
        hook: String,
        /// Human-readable detail.
        message: String,
    },
    /// The prompt was refused before it reached the model, such as an
    /// MCP prompt command missing a required argument.
    #[error("{message}")]
    InvalidPrompt {
        /// Human-readable detail.
        message: String,
    },
    /// Anything not covered above.
    #[error("{message}")]
    Other {
        /// Human-readable detail.
        message: String,
    },
}

/// Text of the error result the loop records for a tool call that was
/// cancelled before it produced an output. Hosts match it to show the
/// call as interrupted rather than failed.
pub const TOOL_CANCELLED_TEXT: &str = "tool call cancelled before completion";

const EDITED_LEAD: &str = "The user changed this call before it ran, from ";
const EDITED_INTO: &str = " to ";

/// The first line of the result of a call the user changed from `before`
/// to `after`, so the model and the transcript know both.
#[must_use]
pub fn edited_note(before: &serde_json::Value, after: &serde_json::Value) -> String {
    format!("{EDITED_LEAD}{before}{EDITED_INTO}{after}\n")
}

/// The inputs before and after the user's change and the output itself,
/// from a result `text` that starts with an [`edited_note`].
#[must_use]
pub fn split_edited(text: &str) -> Option<(serde_json::Value, serde_json::Value, &str)> {
    let (note, output) = text.strip_prefix(EDITED_LEAD)?.split_once('\n')?;
    let mut before = serde_json::Deserializer::from_str(note).into_iter();
    let first = before.next()?.ok()?;
    let after = note[before.byte_offset()..].strip_prefix(EDITED_INTO)?;
    Some((first, serde_json::from_str(after).ok()?, output))
}

const DENIED_WITH: &str = "denied by user. They said: ";

/// The reason a call was refused with when the user said `message`.
#[must_use]
pub fn denied_with(message: &str) -> String {
    format!("{DENIED_WITH}{message}")
}

/// What the user said when they refused a call, from its result `text`.
#[must_use]
pub fn denial_message(text: &str) -> Option<&str> {
    let (lead, message) = text.split_once(DENIED_WITH)?;
    (lead.starts_with('`') && !lead.contains('\n')).then_some(message)
}

/// Body of the `agent` tool result for an agent that ended without a
/// reply. Hosts match it to say the agent was stopped before replying.
pub const AGENT_NO_REPLY_TEXT: &str = "(the agent produced no reply)";

/// One event in the loop's output stream.
///
/// `MessageStart` opens a logical message; `TextDelta` and `ThinkingDelta`
/// carry incremental text; `ToolCallStart` / `ToolCallEnd` bracket each tool
/// invocation, with `ToolExecutionStart` marking when the tool runs; `MessageEnd` closes the message with usage accounting.
/// `Compaction` reports a context summarization; `Error` is terminal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LoopEvent {
    /// A new assistant message has begun.
    MessageStart {
        /// Id of the message being assembled.
        id: MessageId,
    },
    /// Incremental text delta to append to the current message.
    TextDelta {
        /// Id of the message receiving the delta.
        id: MessageId,
        /// Text chunk to append.
        delta: String,
    },
    /// Incremental thinking delta to append to the current message.
    ThinkingDelta {
        /// Id of the message receiving the delta.
        id: MessageId,
        /// Thinking chunk to append.
        delta: String,
    },
    /// The model produced a whole media part, such as an image, which
    /// follows the text before it in the current message.
    Media {
        /// Id of the message receiving the part.
        id: MessageId,
        /// The kind of media.
        kind: crate::modality::Modality,
        /// MIME type, such as `image/png`.
        mime: String,
        /// The bytes, base64-encoded.
        data: String,
    },
    /// The model finished streaming a tool call's arguments. The call
    /// has not started executing: it may still wait for approval or for
    /// earlier calls. [`LoopEvent::ToolExecutionStart`] marks the start
    /// of execution and [`LoopEvent::ToolCallEnd`] its result.
    ToolCallStart {
        /// Provider-issued correlation id for this call.
        id: ToolCallId,
        /// Name of the tool to invoke.
        name: String,
        /// Tool arguments as parsed so far. May be empty.
        input_partial: serde_json::Value,
    },
    /// Progressive, best-effort tool-call argument update emitted
    /// while the model is still streaming the call's JSON. Purely a
    /// UI hint: the authoritative call is delivered exactly once by
    /// [`LoopEvent::ToolCallStart`] when the arguments are complete,
    /// so recording and plugin hooks ignore this variant.
    ToolCallArgsDelta {
        /// Correlation id matching the eventual
        /// [`LoopEvent::ToolCallStart`].
        id: ToolCallId,
        /// Tool name, known from the call's start.
        name: String,
        /// Arguments parsed so far. An empty object until the first
        /// fragment forms valid JSON.
        input_partial: serde_json::Value,
    },
    /// The user changed the call before approving it. Comes before its
    /// [`LoopEvent::ToolExecutionStart`]. The history keeps the input the
    /// model sent, and the result names both, see [`edited_note`]. Live.
    ToolCallEdited {
        /// Correlation id matching the prior [`LoopEvent::ToolCallStart`].
        id: ToolCallId,
        /// The input the tool runs with.
        input: serde_json::Value,
    },
    /// A tool call passed `before_tool_call`, including any approval,
    /// and its tool begins executing now. Not emitted for a call the
    /// host short-circuited. Live.
    ToolExecutionStart {
        /// Correlation id matching the prior [`LoopEvent::ToolCallStart`].
        id: ToolCallId,
    },
    /// Mid-execution progress update from a running tool.
    ToolUpdate {
        /// Correlation id matching the prior [`LoopEvent::ToolCallStart`].
        id: ToolCallId,
        /// The progress payload the tool reported.
        update: ToolUpdate,
    },
    /// A tool call has completed.
    ToolCallEnd {
        /// Correlation id matching the prior [`LoopEvent::ToolCallStart`].
        id: ToolCallId,
        /// Final output of the tool invocation.
        output: ToolOutput,
    },
    /// The current assistant message has finished.
    MessageEnd {
        /// Id of the message that just ended.
        id: MessageId,
        /// Token usage for this turn.
        usage: TokenUsage,
        /// Why the provider stream ended. `MaxTokens` means the reply
        /// was cut off mid-generation; hosts surface this so a silent
        /// truncation is never mistaken for a complete answer.
        #[serde(default)]
        stop_reason: StopReason,
        /// The timing of the reply and the limits that came with it.
        #[serde(default)]
        stats: ReplyStats,
    },
    /// Usage charged for a request that added no message: a reply kage
    /// refused, or the summary of a compaction. Durable.
    ///
    /// Accounting only: this does not complete an assistant message, append
    /// history, update context fill, or finish a pending compaction card.
    ExtraUsage {
        /// Token usage the provider reported for the reply.
        usage: TokenUsage,
    },
    /// A message was appended to the conversation history: the initial
    /// prompt, a steered or follow-up prompt, an assistant reply, or a
    /// tool result. Recording these in order reproduces the history
    /// exactly. Durable.
    MessageAppended {
        /// The appended message, with its parent link set. Shared with
        /// the loop's history buffer; serializes identically to
        /// [`Message`].
        message: Arc<Message>,
    },
    /// A turn (one provider round trip plus its tool calls) began. Durable.
    TurnStarted {
        /// Zero-based turn index within the run.
        index: u32,
    },
    /// A turn finished. Durable.
    TurnEnded {
        /// Zero-based turn index within the run.
        index: u32,
        /// Whether the assistant requested tool calls this turn.
        had_tool_calls: bool,
    },
    /// Older turns were summarized to fit the context window.
    Compaction {
        /// Number of recent turns kept verbatim.
        kept: usize,
        /// Number of older turns replaced by a summary.
        summarized: usize,
        /// Text of the synthetic message that replaced the summarized turns.
        summary: String,
        /// Context fill in use right before the compaction spliced the
        /// summary in, from the live budget. The real fill after the
        /// compaction lands with the next turn's usage. Absent in event
        /// streams from older versions.
        #[serde(default)]
        before: u64,
        /// Rough fill after the splice: `before` less the summarized
        /// turns plus the summary, by character count. `0` when
        /// `before` is unknown or in streams from older versions.
        #[serde(default)]
        estimate: u64,
    },
    /// History compaction began summarizing: the loop is about to call
    /// the summarizer model, which can take a while. Transient, like
    /// [`LoopEvent::ProviderRetry`], so UIs can show "compacting"
    /// instead of a generic working state; the matching
    /// [`LoopEvent::Compaction`] closes it. Not emitted when a plugin
    /// hands over the summary, because that path never waits on a
    /// model.
    CompactionStarted {
        /// Number of older turns the summarizer will read.
        summarized: usize,
        /// Number of recent turns that will stay verbatim.
        kept: usize,
    },
    /// A transient provider failure that the loop is about to retry.
    /// Surfaced to the user as a non-persisted notice so the host can
    /// show "retrying 2/4 in 8s" (and, when the server asked for a
    /// longer wait than the loop's cap, "anthropic asked for 5m").
    ProviderRetry {
        /// 1-based attempt counter for the next retry.
        attempt: u32,
        /// Configured retry ceiling.
        max_attempts: u32,
        /// Seconds the loop will actually sleep before retrying. Always
        /// less than or equal to the loop's internal cap (60s).
        wait_secs: u64,
        /// The precise wait in milliseconds. Sub-second backoffs round
        /// down to zero `wait_secs`, so UIs render this instead of
        /// claiming "in 0s".
        #[serde(default)]
        wait_ms: u64,
        /// Seconds the server asked for via `Retry-After` when present.
        /// `Some` whenever the provider returned a hint, even if the
        /// hint did not exceed the cap; UIs decide whether to surface
        /// it. `None` for purely client-side backoff.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested_secs: Option<u64>,
        /// Stringified underlying error for human display.
        error: String,
    },
    /// Terminal error.
    Error {
        /// Variant detailing the failure.
        kind: LoopError,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_edited_note_gives_back_both_inputs_and_the_output() {
        let before = serde_json::json!({"command": "echo \" to {}\"\nls"});
        let after = serde_json::json!({"command": "ls -la"});
        let text = format!("{}stdout:\na\nexit: 0", edited_note(&before, &after));
        assert_eq!(
            split_edited(&text),
            Some((before, after, "stdout:\na\nexit: 0"))
        );
        assert_eq!(split_edited("stdout:\na\nexit: 0"), None);
    }

    #[test]
    fn token_usage_default_is_zero() {
        let u = TokenUsage::default();
        assert_eq!(u.input, 0);
        assert_eq!(u.output, 0);
        assert_eq!(u.cache_read, 0);
        assert_eq!(u.cache_write, 0);
    }

    #[test]
    fn missing_cache_rates_only_flag_usage_that_needs_them() {
        let priced = ModelCost {
            input: 1.0,
            output: 2.0,
            cache_read: None,
            cache_write: None,
        };
        let usage = |cache_read, cache_write| TokenUsage {
            input: 0,
            output: 0,
            cache_read,
            cache_write,
        };
        assert!(!priced.uses_cache_rate_fallback(&usage(0, 0)));
        assert!(priced.uses_cache_rate_fallback(&usage(1, 0)));
        assert!(priced.uses_cache_rate_fallback(&usage(0, 1)));
        let full = ModelCost {
            cache_read: Some(0.1),
            cache_write: Some(0.2),
            ..priced
        };
        assert!(!full.uses_cache_rate_fallback(&usage(5, 5)));
    }

    #[test]
    fn loop_event_carries_type_tag() {
        let ev = LoopEvent::TextDelta {
            id: MessageId::new(),
            delta: "hi".into(),
        };
        let json = serde_json::to_value(&ev).unwrap();
        assert_eq!(json["type"], "text_delta");
        assert_eq!(json["delta"], "hi");
    }

    #[test]
    fn loop_event_roundtrips() {
        let ev = LoopEvent::MessageEnd {
            id: MessageId::new(),
            usage: TokenUsage {
                input: 100,
                output: 50,
                cache_read: 80,
                cache_write: 20,
            },
            stop_reason: StopReason::MaxTokens,
            stats: crate::ReplyStats::default(),
        };
        let s = serde_json::to_string(&ev).unwrap();
        let back: LoopEvent = serde_json::from_str(&s).unwrap();
        assert_eq!(ev, back);
    }

    #[test]
    fn extra_usage_roundtrips_without_message_identity() {
        let event = LoopEvent::ExtraUsage {
            usage: TokenUsage {
                input: 11,
                output: 7,
                cache_read: 5,
                cache_write: 3,
            },
        };
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["type"], "extra_usage");
        assert!(value.get("id").is_none());
        assert_eq!(serde_json::from_value::<LoopEvent>(value).unwrap(), event);
    }

    #[test]
    fn message_end_deserializes_without_stop_reason() {
        let ev = LoopEvent::MessageEnd {
            id: MessageId::new(),
            usage: TokenUsage {
                input: 1,
                output: 2,
                cache_read: 0,
                cache_write: 0,
            },
            stop_reason: StopReason::Other,
            stats: crate::ReplyStats::default(),
        };
        let mut json = serde_json::to_value(&ev).unwrap();
        json.as_object_mut().unwrap().remove("stop_reason");
        let back: LoopEvent = serde_json::from_value(json).unwrap();
        assert_eq!(back, ev);
    }

    #[test]
    fn tool_output_omits_structured_when_none() {
        let out = ToolOutput {
            is_error: false,
            text: "ok".into(),
            structured: None,
            terminate: false,
            media: Vec::new(),
        };
        let json = serde_json::to_value(&out).unwrap();
        assert!(json.get("structured").is_none());
    }

    #[test]
    fn tool_output_omits_terminate_when_default_false() {
        let out = ToolOutput {
            is_error: false,
            text: "ok".into(),
            structured: None,
            terminate: false,
            media: Vec::new(),
        };
        let json = serde_json::to_value(&out).unwrap();
        assert!(json.get("terminate").is_none());
    }

    #[test]
    fn tool_output_emits_terminate_when_true() {
        let out = ToolOutput {
            is_error: false,
            text: "done".into(),
            structured: None,
            terminate: true,
            media: Vec::new(),
        };
        let json = serde_json::to_value(&out).unwrap();
        assert_eq!(json["terminate"], true);
    }

    #[test]
    fn loop_error_serializes_with_kind_tag() {
        let err = LoopError::Tool {
            name: "shell".into(),
            message: "exit 1".into(),
        };
        let json = serde_json::to_value(&err).unwrap();
        assert_eq!(json["kind"], "tool");
        assert_eq!(json["name"], "shell");
    }

    #[test]
    fn auth_error_serializes_with_auth_kind() {
        let err = LoopError::Auth {
            message: "token expired".into(),
        };
        let json = serde_json::to_value(&err).unwrap();
        assert_eq!(json["kind"], "auth");
        assert_eq!(json["message"], "token expired");
        assert_eq!(err.to_string(), "authentication failed: token expired");
    }
}
