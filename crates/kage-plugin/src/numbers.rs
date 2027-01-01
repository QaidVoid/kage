//! What plugins read about the model's replies and a session's usage.
//!
//! The extension interface declares a struct of the same name and fields
//! for each type here. Times are Unix milliseconds, like those of the
//! clock plugins read.

use kage_core::{CostStatus, TokenUsage};
use serde::{Deserialize, Serialize};

/// One finished reply of the model, the payload of `message_end`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelReply {
    /// The id of the message.
    pub id: String,
    /// The tokens of the reply.
    pub usage: TokenUsage,
    /// The provider-qualified model that answered.
    pub model: String,
    /// The thinking level the request asked for.
    pub effort: Option<String>,
    /// The price in USD, when the model is priced.
    pub cost: Option<f64>,
    /// Milliseconds from sending the request to the first text, thinking
    /// or tool call.
    pub first_token_ms: Option<u64>,
    /// Milliseconds from sending the request to the end of the reply.
    pub took_ms: u64,
}

/// The totals of a session, the answer to `read_usage`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionUsage {
    /// The tokens of every reply so far.
    pub total: TokenUsage,
    /// The tokens in the context.
    pub context_used: u64,
    /// The tokens that fit in the context, or 0 when unknown.
    pub context_window: u64,
    /// Whether `context_used` is an estimate, as after a compaction.
    pub context_estimated: bool,
    /// The cost so far in USD.
    pub cost: f64,
    /// How much of the usage `cost` covers.
    pub cost_status: CostStatus,
    /// The provider-qualified model of the session.
    pub model: String,
    /// The thinking level of the session.
    pub effort: Option<String>,
    /// The limits the provider sent with the latest reply of `model`.
    pub limits: Vec<UsageLimit>,
    /// When the provider drops the cached prompt, when it says so.
    pub cache_expires_at: Option<i64>,
}

/// One usage limit of the account a session runs on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageLimit {
    /// What is limited, such as `requests`, or `5h` for a window of five
    /// hours.
    pub name: String,
    /// The share already used, from 0 to 100.
    pub used_percent: f64,
    /// When the limit is whole again.
    pub resets_at: Option<i64>,
}
