//! The numbers of a session that plugins can read, kept up to date while
//! a run goes on.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use kage_core::protocol::{SessionState, Usage};
use kage_core::{LoopEvent, RateLimit};
use kage_plugin::numbers::{SessionUsage, UsageLimit};

/// Shared by a session and its run.
pub(super) type SharedNumbers = Arc<Mutex<Numbers>>;

/// What the latest reply told about a session, and the totals of the run
/// in flight.
#[derive(Debug, Default)]
pub(super) struct Numbers {
    /// The totals with every reply of the run in flight.
    pub(super) usage: Usage,
    /// The provider-qualified model the fields below belong to.
    pub(super) model: String,
    /// The limits the provider reported, when it reports any.
    pub(super) limits: Vec<RateLimit>,
    /// When the provider drops the cached prompt, when it says so.
    pub(super) cache_expires_at: Option<DateTime<Utc>>,
}

impl Numbers {
    /// Keep what the end of a reply of `model` tells. `cache_ttl` is how
    /// long the provider keeps a cached prompt. A compaction replaces the
    /// conversation the provider has cached.
    pub(super) fn heard(&mut self, model: &str, event: &LoopEvent, cache_ttl: Option<Duration>) {
        let (usage, stats) = match event {
            LoopEvent::MessageEnd { usage, stats, .. } => (usage, stats),
            LoopEvent::Compaction { .. } => {
                self.cache_expires_at = None;
                return;
            }
            _ => return,
        };
        model.clone_into(&mut self.model);
        self.limits.clone_from(&stats.limits);
        self.cache_expires_at = cache_ttl
            .filter(|_| usage.cache_read + usage.cache_write > 0)
            .and_then(|ttl| ttl.checked_sub(Duration::from_millis(stats.took_ms)))
            .map(|left| Utc::now() + left);
    }

    /// The answer to a plugin that asks for the usage of a session with
    /// these totals and settings. Limits and cache belong to a model, so
    /// they are left out once the session switched to another.
    pub(super) fn answer(&self, usage: &Usage, state: &SessionState) -> SessionUsage {
        let same_model = self.model == state.model;
        let limits = self.limits.iter().filter(|_| same_model);
        SessionUsage {
            total: usage.total,
            context_used: usage.context_used,
            context_window: usage.context_window,
            context_estimated: usage.context_estimated,
            cost: usage.cost,
            cost_status: usage.cost_status,
            model: state.model.clone(),
            effort: state
                .thinking_effective
                .map(|level| level.as_str().to_owned()),
            limits: limits
                .map(|limit| UsageLimit {
                    name: limit.name.clone(),
                    used_percent: limit.used_percent,
                    resets_at: limit.resets_at.map(|at| at.timestamp_millis()),
                })
                .collect(),
            cache_expires_at: self
                .cache_expires_at
                .filter(|_| same_model)
                .map(|at| at.timestamp_millis()),
        }
    }
}

#[cfg(test)]
mod tests {
    use kage_core::{MessageId, ReplyStats, StopReason, TokenUsage};

    use super::*;

    #[test]
    fn limits_and_cache_are_told_only_for_the_model_they_belong_to() {
        let mut numbers = Numbers::default();
        let reply = |cache_read| LoopEvent::MessageEnd {
            id: MessageId::new(),
            usage: TokenUsage {
                cache_read,
                ..TokenUsage::default()
            },
            stop_reason: StopReason::EndTurn,
            stats: ReplyStats {
                took_ms: 60_000,
                limits: vec![RateLimit {
                    name: "requests".to_owned(),
                    used_percent: 10.0,
                    resets_at: None,
                }],
                ..ReplyStats::default()
            },
        };
        let told = |numbers: &Numbers, model: &str| {
            let state = SessionState {
                model: model.to_owned(),
                ..SessionState::default()
            };
            let answer = numbers.answer(&Usage::default(), &state);
            let left = answer
                .cache_expires_at
                .map(|at| (at - Utc::now().timestamp_millis() + 30_000) / 60_000);
            (answer.limits.len(), left)
        };
        let ttl = Some(Duration::from_secs(5 * 60));
        numbers.heard("a:one", &reply(100), ttl);
        assert_eq!(told(&numbers, "a:one"), (1, Some(4)));
        assert_eq!(told(&numbers, "a:two"), (0, None));
        numbers.heard("a:one", &reply(0), ttl);
        assert_eq!(told(&numbers, "a:one"), (1, None));
    }
}
