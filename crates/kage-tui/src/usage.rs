//! Live session-usage snapshot rendered in the chrome.
//!
//! [`SessionUsage`] is the small bundle of numbers the App updates from
//! the engine's state and usage events. The footer reads the model,
//! token totals and context-window fill from it, and the input rule
//! and the working row read the working flag.

use std::sync::{Arc, Mutex};

use kage_core::{CostStatus, Modalities, ThinkingLevel};

/// Snapshot of one session's running token totals plus the active
/// model and its context window, kept current from the engine's
/// session events.
///
/// Two scalars track tokens: [`Self::current_context`] is the most
/// recent turn's full prompt size (`input + output + cache_*`) and
/// drives the context-window fill percentage; the cumulative
/// `*_tokens` fields are session-wide sums for cost / audit
/// display. They differ because each turn's prompt carries the whole
/// prior history, so summing prompt sizes across turns would count it
/// again on every turn. `input_tokens` holds only the uncached part
/// of each prompt.
#[derive(Clone, Debug, Default, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent session flags mirrored from the engine"
)]
pub struct SessionUsage {
    /// Provider-qualified model id (`anthropic:claude-sonnet-4-6`).
    pub model: String,
    /// Cumulative uncached input tokens across every turn.
    pub input_tokens: u64,
    /// Cumulative output tokens emitted across every turn.
    pub output_tokens: u64,
    /// Cumulative cache-read tokens.
    pub cache_read_tokens: u64,
    /// Cumulative cache-write tokens.
    pub cache_write_tokens: u64,
    /// Sum of `input + output + cache_read + cache_write` for the
    /// most recent assistant turn. Compared to [`Self::context_window`]
    /// for the modeline percentage; left at `0` until the first turn
    /// finishes.
    pub current_context: u64,
    /// Whether [`Self::current_context`] is a compaction's estimate
    /// waiting for the next turn's real usage.
    pub context_estimated: bool,
    /// Effective context window for `model`, in tokens. `0` when
    /// unknown (renderer hides the percentage in that case).
    pub context_window: u64,
    /// `true` while a run is in flight (provider streaming, tool
    /// dispatch, or compaction). The modeline reads this to paint a
    /// spinner.
    pub working: bool,
    /// Cumulative known dollar cost across every turn this session.
    pub total_cost: f64,
    /// Whether the cost is recorded, estimated, or missing some usage.
    pub cost_status: CostStatus,
    /// Thinking level the next run sends. `None` (and `Some(Off)`)
    /// leave the footer pill suppressed; the renderer draws
    /// `thinking <level>` for any other variant.
    pub thinking_level: Option<ThinkingLevel>,
    /// Whether [`Self::thinking_level`] is the automatic level rather
    /// than one the user chose.
    pub thinking_auto: bool,
    /// Levels the model accepts, lowest first. Empty when the model has
    /// no thinking setting.
    pub thinking_levels: Vec<ThinkingLevel>,
    /// Modalities the model accepts. Empty when unknown.
    pub input: Modalities,
    /// Session permission mode override. `None` hides the pill (the
    /// configured `[permissions]` rules decide); the renderer draws
    /// `perm:ask` / `perm:deny` for the matching override.
    pub permission_mode: Option<kage_core::permissions::PermissionAction>,
    /// Whether the session's swarm mode is on.
    pub swarm: bool,
    /// Whether the session's plan mode is on.
    pub plan: bool,
    /// Background shell commands still running.
    pub shells: u32,
    /// The modes the session's agent offers, when it offers any. Empty
    /// when the session has no mode switch.
    pub modes: Vec<kage_core::protocol::ModeChoice>,
    /// The id of the mode the session is in, as the agent names it.
    pub mode_value: Option<String>,
}

impl SessionUsage {
    /// Total tokens consumed (cumulative `input + output`), used as
    /// a session-wide running tally separate from the per-turn
    /// context fill in [`Self::current_context`].
    #[must_use]
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

/// The cost to show for `cost` dollars of `status`, or `None` when
/// nothing was spent or nothing is known, as for a model without
/// prices.
pub(crate) fn cost_label(cost: f64, status: CostStatus) -> Option<String> {
    if cost <= 0.0 {
        return None;
    }
    Some(match status {
        CostStatus::Recorded => format!("${cost:.2}"),
        CostStatus::Estimated => format!("~${cost:.2}"),
        CostStatus::Incomplete => format!("${cost:.2} (partial)"),
    })
}

/// The tokens a session used, as the footer, the agents list and
/// `/usage` show them: `in 12.3k out 4.5k`, the input without what the
/// cache served.
pub(crate) fn tokens_label(input: u64, output: u64) -> String {
    format!("in {} out {}", format_tokens(input), format_tokens(output))
}

/// Shared handle the host wires into [`crate::App`] and updates from
/// its worker thread after every turn.
pub type SharedSessionUsage = Arc<Mutex<SessionUsage>>;

/// Construct an empty handle.
#[must_use]
pub fn shared_session_usage() -> SharedSessionUsage {
    Arc::new(Mutex::new(SessionUsage::default()))
}

/// A token count kept narrow: under 1k as raw digits, then `k`, `M`
/// or `B` with up to three significant digits and trailing zeros
/// trimmed (`21M`, not `21000k` or `21.0M`; `78.7k`; `1.16k`; `1.5M`).
pub(crate) fn format_tokens(n: u64) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    #[expect(clippy::cast_precision_loss, reason = "a count shown to one decimal")]
    let (value, suffix) = if n < 1_000_000 {
        (n as f64 / 1_000.0, 'k')
    } else if n < 1_000_000_000 {
        (n as f64 / 1_000_000.0, 'M')
    } else {
        (n as f64 / 1_000_000_000.0, 'B')
    };
    let decimals = if value >= 100.0 {
        0
    } else if value >= 10.0 {
        1
    } else {
        2
    };
    let mut s = format!("{value:.decimals$}");
    if s.contains('.') {
        let trimmed = s.trim_end_matches('0').trim_end_matches('.');
        s.truncate(trimmed.len());
    }
    s.push(suffix);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn total_tokens_is_input_plus_output() {
        let u = SessionUsage {
            input_tokens: 1000,
            output_tokens: 250,
            ..SessionUsage::default()
        };
        assert_eq!(u.total_tokens(), 1250);
    }

    #[test]
    fn token_counts_scale_to_k_m_b_trimmed() {
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(1_000), "1k");
        assert_eq!(format_tokens(1_160), "1.16k");
        assert_eq!(format_tokens(78_700), "78.7k");
        assert_eq!(format_tokens(200_000), "200k");
        assert_eq!(format_tokens(1_500_000), "1.5M");
        assert_eq!(format_tokens(21_000_000), "21M");
        assert_eq!(format_tokens(200_000_000), "200M");
        assert_eq!(format_tokens(2_000_000_000), "2B");
        assert_eq!(format_tokens(u64::MAX), "18446744074B");
    }

    #[test]
    fn nothing_spent_shows_no_cost() {
        for status in [
            CostStatus::Recorded,
            CostStatus::Estimated,
            CostStatus::Incomplete,
        ] {
            assert_eq!(cost_label(0.0, status), None);
        }
        assert_eq!(
            cost_label(1.25, CostStatus::Incomplete).as_deref(),
            Some("$1.25 (partial)")
        );
    }
}
