//! Streaming events emitted by a [`Provider`](crate::Provider).
//!
//! Narrower alphabet than [`kage_core::LoopEvent`]: providers report deltas
//! and stop reasons; the loop is responsible for tool execution outcomes.

use kage_core::{Modality, TokenUsage, ToolCallId};
use serde::{Deserialize, Serialize};

pub use kage_core::StopReason;

/// `usage` from an API that counts cached tokens inside the prompt
/// (`prompt_tokens` of chat completions, `input_tokens` of responses,
/// some Anthropic-compatible gateways), with them taken back out:
/// [`TokenUsage::input`] holds only the uncached part, so the
/// context fill, the cost and the cache share add the fields without
/// counting a cached token twice.
#[must_use]
pub(crate) fn without_cached_input(mut usage: TokenUsage) -> TokenUsage {
    usage.input = usage
        .input
        .saturating_sub(usage.cache_read)
        .saturating_sub(usage.cache_write);
    usage
}

/// [`without_cached_input`] for an Anthropic-protocol response whose
/// endpoint may count either way. Anthropic reports `input_tokens`
/// beside the cache fields, so a request with a cache hit has less
/// input than cached tokens. A gateway fronting another model reports
/// the whole prompt in `input_tokens`, which is never below the cached
/// tokens it contains. Only the second shape is corrected.
///
/// This relies on every request ending with a cache breakpoint. Anthropic
/// then reads or writes the whole prompt up to it, leaving only the few
/// tokens after it in `input_tokens`. A prompt too short to cache has
/// no cache tokens, so the correction takes nothing out.
#[must_use]
pub(crate) fn without_cached_input_if_included(usage: TokenUsage) -> TokenUsage {
    if usage.input >= usage.cache_read.saturating_add(usage.cache_write) {
        without_cached_input(usage)
    } else {
        usage
    }
}

/// One event in a provider's streaming response.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderEvent {
    /// The account's usage limits, from the headers of the reply. Comes
    /// before every other event, and only when the provider reports any.
    RateLimits {
        /// The limits, in the provider's order.
        limits: Vec<kage_core::RateLimit>,
    },
    /// Provider acknowledged the request and is starting a response.
    MessageStart,
    /// Incremental text body delta.
    TextDelta {
        /// Text chunk to append to the in-flight assistant message.
        delta: String,
    },
    /// Incremental thinking-block delta.
    ThinkingDelta {
        /// Thinking chunk to append.
        delta: String,
    },
    /// Opaque data that closes the thinking block in flight and that
    /// the provider needs back to replay it: an Anthropic signature, a
    /// Gemini thought signature, encrypted reasoning. Stands alone as an
    /// empty thinking block when no block is in flight.
    ThinkingSignature {
        /// The provider's opaque value.
        data: String,
    },
    /// A thinking block the provider sent encrypted only (Anthropic
    /// `redacted_thinking`).
    RedactedThinking {
        /// The encrypted block.
        data: String,
    },
    /// A whole media part the model produced, such as an image. Media
    /// arrive complete, never in pieces.
    Media {
        /// The kind of media.
        kind: Modality,
        /// MIME type, such as `image/png`.
        mime: String,
        /// The bytes, base64-encoded without a `data:` prefix.
        data: String,
    },
    /// A tool call has begun. Followed by zero or more
    /// [`ProviderEvent::ToolCallArgsDelta`] then one
    /// [`ProviderEvent::ToolCallEnd`].
    ToolCallStart {
        /// Provider-issued correlation id.
        id: ToolCallId,
        /// Tool name as the model invoked it.
        name: String,
    },
    /// Partial JSON for the in-flight tool call's arguments.
    ToolCallArgsDelta {
        /// Correlation id matching the prior `ToolCallStart`.
        id: ToolCallId,
        /// Partial JSON fragment to append.
        partial: String,
    },
    /// Tool call arguments are now complete.
    ToolCallEnd {
        /// Correlation id matching the prior `ToolCallStart`.
        id: ToolCallId,
        /// Final, fully-assembled tool input.
        input: serde_json::Value,
    },
    /// Stream is over.
    MessageEnd {
        /// Why the model stopped.
        stop_reason: StopReason,
        /// Token accounting for this turn.
        usage: TokenUsage,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_event_carries_type_tag() {
        let ev = ProviderEvent::TextDelta { delta: "hi".into() };
        let json = serde_json::to_value(&ev).unwrap();
        assert_eq!(json["type"], "text_delta");
        assert_eq!(json["delta"], "hi");
    }

    #[test]
    fn message_end_roundtrips() {
        let ev = ProviderEvent::MessageEnd {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage {
                input: 10,
                output: 20,
                cache_read: 0,
                cache_write: 0,
            },
        };
        let s = serde_json::to_string(&ev).unwrap();
        let back: ProviderEvent = serde_json::from_str(&s).unwrap();
        assert_eq!(ev, back);
    }

    #[test]
    fn stop_reason_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&StopReason::EndTurn).unwrap(),
            "\"end_turn\""
        );
        assert_eq!(
            serde_json::to_string(&StopReason::ToolUse).unwrap(),
            "\"tool_use\""
        );
    }
}
