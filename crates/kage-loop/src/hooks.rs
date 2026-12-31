//! Host hook trait for steering the agent loop.
//!
//! Hooks let a host (CLI, TUI, plugin runtime) observe and influence each
//! turn without coupling the loop to specific UIs. Default implementations
//! make the trait noop-by-default: a host overrides only the methods it cares
//! about.

use std::collections::BTreeMap;
use std::sync::Arc;

use kage_core::permissions::PermissionAction;
use kage_core::{Content, Message, TokenUsage, ToolOutput};
use kage_provider::StreamRequest;

/// Outcome of a pre-action hook that can veto, patch, or pass through.
///
/// Used by hook variants where the host must run code *before* an action and
/// the hook needs to be able to block the action with a user-visible reason
/// or replace the target with a different value. Transform-style hooks
/// that mutate in place (such as [`Hooks::transform_context`]) keep their
/// `Result<()>` shape because they cannot meaningfully veto.
///
/// The generic parameter is the target of [`HookResult::Patch`]: a session
/// id for `session_before_switch`, a path for `session_before_fork`, etc.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookResult<T> {
    /// The action should proceed unchanged.
    Proceed,
    /// The action is vetoed. The string is a user-facing reason the host can
    /// surface in the UI; pick wording the end user can act on, not stack
    /// traces.
    Cancel {
        /// Human-readable explanation for the veto. Surfaced verbatim by
        /// the host (toast, error block, etc.).
        reason: String,
    },
    /// The action should proceed against the patched target instead of the
    /// original. The host substitutes this value and runs the action.
    Patch(T),
}

impl<T> HookResult<T> {
    /// Map the patched target to a different type while preserving the
    /// `Proceed` and `Cancel` variants.
    pub fn map<U, F: FnOnce(T) -> U>(self, f: F) -> HookResult<U> {
        match self {
            Self::Proceed => HookResult::Proceed,
            Self::Cancel { reason } => HookResult::Cancel { reason },
            Self::Patch(t) => HookResult::Patch(f(t)),
        }
    }

    /// Returns `true` when the host should abandon the action.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancel { .. })
    }

    /// Returns the cancellation reason if the result is `Cancel`.
    #[must_use]
    pub fn cancel_reason(&self) -> Option<&str> {
        match self {
            Self::Cancel { reason } => Some(reason.as_str()),
            _ => None,
        }
    }
}

/// Snapshot of a just-finished turn passed to [`Hooks::should_stop_after_turn`].
///
/// Carries the minimum a predicate needs to decide whether to abandon the
/// run: which turn this was, whether the assistant requested tool calls,
/// and what the provider reported for usage. Hosts that need richer state
/// (full assistant message, current history) should keep that state on
/// the hook implementation itself.
#[derive(Clone, Copy, Debug)]
pub struct TurnSummary {
    /// Zero-based turn index within the current `run`, matching the index
    /// carried by [`kage_core::LoopEvent::TurnStarted`] and
    /// [`kage_core::LoopEvent::TurnEnded`].
    pub index: u32,
    /// Whether the assistant requested at least one tool call. When
    /// `true`, returning `false` from `should_stop_after_turn` will let
    /// the inner loop dispatch those tools and continue.
    pub had_tool_calls: bool,
    /// Provider-reported token usage for this turn.
    pub usage: TokenUsage,
}

/// Mutable summarization plan handed to [`Hooks::prepare_compaction`]
/// just before history compaction calls the summarizer model.
///
/// Rewrite [`Self::prompt`] or [`Self::instruction`] to steer the
/// summary, or set [`Self::summary_override`] to skip the model call
/// entirely and use the given text as the summary body.
#[derive(Clone, Debug)]
pub struct CompactionPrep {
    /// Plain-text transcript of the turns being summarized. Read-only
    /// context; change what the model sees by rewriting `prompt`.
    pub transcript: String,
    /// System instruction for the summarization call. Mutable.
    pub instruction: String,
    /// Full user-role prompt the summarizer receives. Mutable.
    pub prompt: String,
    /// Model id the summarization call uses. Defaults to the live
    /// conversation model; rewrite it to route summarization to a
    /// cheaper or faster model.
    pub model: String,
    /// Number of messages being summarized away.
    pub summarized: usize,
    /// Number of recent messages kept verbatim after compaction.
    pub kept: usize,
    /// When `Some`, the loop skips the summarizer model call and uses
    /// this text as the summary body verbatim.
    pub summary_override: Option<String>,
}

/// Host-supplied callbacks fired during a [`run`](crate::run()).
///
/// All methods take `&mut self` so hosts can accumulate state (logs,
/// permission decisions, queued steering messages) without interior
/// mutability. Calls are sequential: the loop never invokes two hook
/// methods concurrently on the same hook instance.
pub trait Hooks {
    /// Fired before a tool's `execute` runs.
    ///
    /// Return `None` to let the tool execute normally. Return `Some(output)`
    /// to short-circuit: the loop skips the real tool and treats the
    /// returned [`ToolOutput`] as if the tool produced it. Use this for
    /// permission denials, dry-run modes, or test fixtures. A host may
    /// also change `input`, as when the user edits a call before approving
    /// it: the tool then runs with that input, and its result starts with
    /// [`kage_core::event::edited_note`]. `id` is the
    /// provider's correlation id for the call, the same id carried by
    /// [`kage_core::LoopEvent::ToolCallStart`].
    fn before_tool_call(
        &mut self,
        id: &kage_core::ToolCallId,
        name: &str,
        input: &mut serde_json::Value,
    ) -> Option<ToolOutput> {
        let _ = (id, name, input);
        None
    }

    /// The user's `permissions.read`, so a search leaves out the files it
    /// protects. Asked for before each batch of tool calls.
    fn read_rules(&self) -> BTreeMap<String, PermissionAction> {
        BTreeMap::new()
    }

    /// Fired after a tool produces an output (real, short-circuited, or
    /// synthesized when the call aborted before producing one).
    ///
    /// Return value replaces the output the loop appends to history. Use
    /// this to redact secrets, truncate output, or attach metadata.
    fn after_tool_call(&mut self, name: &str, output: ToolOutput) -> ToolOutput {
        let _ = name;
        output
    }

    /// Fired immediately before the loop hands a built [`StreamRequest`]
    /// to the provider. Hosts can rewrite the request in place: inject a
    /// system header, strip or rewrite tools, swap the model, etc. The
    /// resulting request is what the provider actually receives.
    ///
    /// Returning an error aborts the turn with
    /// [`kage_core::LoopError::HookFailed`]. The default implementation is
    /// a no-op.
    ///
    /// Runs after [`Self::transform_context`]: that hook reshapes history,
    /// then `build_request` produces a [`StreamRequest`], then this hook
    /// can adjust the request as a whole.
    fn transform_provider_request(&mut self, req: &mut StreamRequest) -> Result<(), String> {
        let _ = req;
        Ok(())
    }

    /// Fired immediately before each provider turn, with the full message
    /// history in scope. Hosts can prune, redact, or rewrite messages in
    /// place; the loop sends the resulting history to the provider.
    ///
    /// Returning an error aborts the turn with
    /// [`kage_core::LoopError::HookFailed`]; the loop emits the terminal
    /// error event and returns. The default implementation is a no-op.
    ///
    /// # Contract
    ///
    /// Mutations made here are permanent and unannounced: the loop hands
    /// this hook the persistent `cx.history` itself, so an appended,
    /// dropped, or rewritten message stays that way for the rest of the
    /// session and is written to the session file on resume, but no
    /// [`kage_core::LoopEvent::MessageAppended`] is emitted for it. UIs
    /// and recorders never see the mutation until the session is
    /// reloaded, so a host that injects per-turn text here silently
    /// diverges the in-memory view from the persisted transcript. For
    /// per-turn injections that must stay ephemeral, use
    /// [`Self::transform_provider_request`] instead: it mutates only the
    /// request copy and leaves history untouched.
    ///
    /// Use cases that fit this hook: stripping secrets from history
    /// before sending, trimming old tool outputs that have rotted,
    /// permanently pruning stale turns. Avoid expensive work here: this
    /// runs on every turn including compaction follow-ups.
    fn transform_context(&mut self, messages: &mut Vec<Arc<Message>>) -> Result<(), String> {
        let _ = messages;
        Ok(())
    }

    /// Fired right before history compaction calls the summarizer
    /// model. Rewrite `prep.prompt` / `prep.instruction` to steer the
    /// summary, or set `prep.summary_override` to replace the summary
    /// outright and skip the model call.
    ///
    /// Returning an error aborts compaction with
    /// [`kage_core::LoopError::HookFailed`]. The default is a no-op.
    fn prepare_compaction(&mut self, prep: &mut CompactionPrep) -> Result<(), String> {
        let _ = prep;
        Ok(())
    }

    /// Polled after every turn closes. Returning `true` short-circuits the
    /// run: pending tool calls are abandoned, follow-ups are not dequeued,
    /// and the loop returns `Ok(())` immediately. Use this for plan-mode
    /// plugins that halt after the model emits its plan, before the loop
    /// can execute any tools the plan requested.
    ///
    /// Fires after [`kage_core::LoopEvent::TurnEnded`] is emitted and
    /// before any tool dispatch or follow-up handling. The default
    /// implementation always returns `false`, so the loop's existing
    /// behavior is unchanged.
    fn should_stop_after_turn(&mut self, summary: &TurnSummary) -> bool {
        let _ = summary;
        false
    }

    /// Consulted when the loop detects a tool-call doom loop: the same
    /// tool called with the same input failing several times in a row.
    /// `suggested` is the steering message the loop would inject as a
    /// user turn to break the loop.
    ///
    /// Return `Some(text)` to inject `text` (the suggestion unchanged or
    /// a rewrite), or `None` to suppress the nudge entirely. The default
    /// returns the suggestion unchanged, preserving the built-in
    /// behavior. Use this to localize the message, raise the bar, or
    /// disable doom steering for an autonomous agent that handles its
    /// own retries.
    fn on_doom_loop(&mut self, name: &str, suggested: String) -> Option<String> {
        let _ = name;
        Some(suggested)
    }

    /// Polled before each model turn.
    ///
    /// The returned content is appended to history as a user message
    /// before the next call to the provider. Use this to inject reminders,
    /// enforce policies, deliver mid-run user prompts (text or images), or
    /// prompt for clarification mid-conversation.
    fn get_steering(&mut self) -> Option<Vec<Content>> {
        None
    }

    /// Polled after the model declares the turn finished.
    ///
    /// A `Some(text)` return value re-enters the inner loop with the text
    /// as a new user message. Returning `None` lets the run end normally.
    fn get_followup(&mut self) -> Option<String> {
        None
    }
}

/// Default no-op [`Hooks`] implementation.
///
/// Use when a caller has no need to observe or influence the loop.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopHooks;

impl Hooks for NoopHooks {}

#[cfg(test)]
mod tests {

    use super::*;

    #[derive(Default)]
    struct Recording {
        tool_calls_before: Vec<String>,
        tool_calls_after: Vec<String>,
        steering: Option<Vec<Content>>,
        followup: Option<String>,
    }

    impl Hooks for Recording {
        fn before_tool_call(
            &mut self,
            _id: &kage_core::ToolCallId,
            name: &str,
            _input: &mut serde_json::Value,
        ) -> Option<ToolOutput> {
            self.tool_calls_before.push(name.to_owned());
            None
        }

        fn after_tool_call(&mut self, name: &str, output: ToolOutput) -> ToolOutput {
            self.tool_calls_after.push(name.to_owned());
            output
        }

        fn get_steering(&mut self) -> Option<Vec<Content>> {
            self.steering.take()
        }

        fn get_followup(&mut self) -> Option<String> {
            self.followup.take()
        }
    }

    #[test]
    fn noop_hooks_compile_with_defaults() {
        let mut h = NoopHooks;
        assert!(
            h.before_tool_call(
                &kage_core::ToolCallId::new("call"),
                "read",
                &mut serde_json::Value::Null
            )
            .is_none()
        );
        let out = ToolOutput {
            is_error: false,
            text: "hi".into(),
            structured: None,
            terminate: false,
            media: Vec::new(),
        };
        let back = h.after_tool_call("read", out.clone());
        assert_eq!(back, out);
        assert!(h.get_steering().is_none());
        assert!(h.get_followup().is_none());
    }

    #[test]
    fn recording_hook_captures_calls() {
        let mut h = Recording::default();
        h.before_tool_call(
            &kage_core::ToolCallId::new("call"),
            "shell",
            &mut serde_json::json!({}),
        );
        h.after_tool_call(
            "shell",
            ToolOutput {
                is_error: false,
                text: "ok".into(),
                structured: None,
                terminate: false,
                media: Vec::new(),
            },
        );
        assert_eq!(h.tool_calls_before, vec!["shell"]);
        assert_eq!(h.tool_calls_after, vec!["shell"]);
    }

    #[test]
    fn hook_result_proceed_is_not_cancelled() {
        let r: HookResult<String> = HookResult::Proceed;
        assert!(!r.is_cancelled());
        assert!(r.cancel_reason().is_none());
    }

    #[test]
    fn hook_result_cancel_carries_reason() {
        let r: HookResult<String> = HookResult::Cancel {
            reason: "no".into(),
        };
        assert!(r.is_cancelled());
        assert_eq!(r.cancel_reason(), Some("no"));
    }

    #[test]
    fn hook_result_patch_preserves_target() {
        let r: HookResult<i32> = HookResult::Patch(42);
        match r {
            HookResult::Patch(v) => assert_eq!(v, 42),
            other => panic!("expected Patch, got {other:?}"),
        }
    }

    #[test]
    fn hook_result_map_preserves_variants() {
        let p: HookResult<i32> = HookResult::Patch(7);
        match p.map(|v| v * 2) {
            HookResult::Patch(v) => assert_eq!(v, 14),
            other => panic!("expected Patch, got {other:?}"),
        }
        let c: HookResult<i32> = HookResult::Cancel { reason: "x".into() };
        match c.map(|v| v + 1) {
            HookResult::Cancel { reason } => assert_eq!(reason, "x"),
            other => panic!("expected Cancel, got {other:?}"),
        }
        let s: HookResult<i32> = HookResult::Proceed;
        assert!(matches!(s.map(|v| v.to_string()), HookResult::Proceed));
    }

    #[test]
    fn steering_and_followup_can_be_queued() {
        let mut h = Recording {
            steering: Some(vec![Content::Text {
                text: "hold on".into(),
            }]),
            followup: Some("anything else?".into()),
            ..Recording::default()
        };
        assert_eq!(
            h.get_steering(),
            Some(vec![Content::Text {
                text: "hold on".into()
            }])
        );
        assert!(h.get_steering().is_none());
        assert_eq!(h.get_followup().as_deref(), Some("anything else?"));
    }
}
