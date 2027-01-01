//! Plugin integration for the CLI.
//!
//! [`setup_user_runtime`] builds the state a client's options, keymap,
//! highlights and slots live in. [`PluginEventHooks`] wraps another
//! `Hooks` and forwards loop events to the plugins, plus synthesizes the
//! `agent_start` and `agent_end` events the loop never emits itself.

use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasher as _, RandomState};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kage_core::config::KeybindingsConfig;
use kage_core::permissions::PermissionAction;
use kage_core::{Content, LoopEvent, Message, Prompt, ToolOutput, sync::lock};
use kage_loop::{CompactionPrep, Hooks, StreamRequest, TurnSummary};
use kage_plugin::numbers::ModelReply;
use kage_plugin::{
    LogLevel, PackageSource, PluginRuntime, SharedHostLog, SharedOptions,
    session_plugins::SessionPlugins, slots::default_specs,
};
use serde_json::json;

/// The packages a runtime loads.
#[derive(Default)]
pub(crate) struct Packages {
    /// Where they are and what they were granted.
    pub(crate) sources: Vec<PackageSource>,
    /// Globs of the environment variables their programs do not see.
    pub(crate) hidden_env: Vec<String>,
    /// The runtime this one takes over from. It lends the version of a
    /// package whose new one does not load.
    pub(crate) previous: Option<Arc<PluginRuntime>>,
}

/// Build a runtime over the `keybindings` table and `options`, the
/// store seeded from the same config, and load `packages` into it.
/// `sink` receives plugin output and each keybinding that does not
/// apply, so nothing is written to stderr while the TUI owns the screen. Themes resolve against the bundled set
/// and the user themes dir, which also provide the base highlight
/// groups. `default` resolves through the `theme_dark` and `theme_light`
/// options.
pub(crate) fn setup_user_runtime(
    keybindings: KeybindingsConfig,
    options: SharedOptions,
    packages: Packages,
    project: Option<&Path>,
    theme_dirs: Vec<PathBuf>,
    sink: SharedHostLog,
) -> Arc<PluginRuntime> {
    let themes = kage_tui::theme::Themes::new(theme_dirs);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "any bits of the hash pick a tip"
    )]
    let tip = RandomState::new().hash_one(()) as usize;
    let mut runtime = PluginRuntime::builder();
    if !packages.sources.is_empty() {
        runtime = runtime
            .registry(crate::packages::base_registry())
            .paths(kage_plugin::Paths {
                project: project.map(Path::to_path_buf),
                stores: crate::paths::state_root()
                    .ok()
                    .map(|dir| dir.join("packages")),
            })
            .hidden_env(packages.hidden_env)
            .previous(packages.previous)
            .packages(packages.sources);
    }
    let runtime = runtime
        .sink(sink)
        .keybindings(keybindings)
        .options(Arc::clone(&options))
        .themes(Arc::new(themes.with_options(options)))
        .slots(default_specs(tip).into())
        .build();
    Arc::new(runtime)
}

/// Fire `before_agent_start` and `agent_start` before a run's first turn,
/// with the system prompt and first user message in scope.
pub(crate) fn dispatch_run_start(
    rt: &dyn SessionPlugins,
    system_prompt: &str,
    first_user_message: &str,
) {
    let payload = json!({
        "system_prompt": system_prompt,
        "first_user_message": first_user_message,
    });
    for (event, payload) in [("before_agent_start", payload), ("agent_start", json!({}))] {
        if let Err(err) = rt.dispatch_event(event, &payload) {
            log_plugin_error(rt, format_args!("{event} dispatch: {err}"));
        }
    }
}

/// Fire `agent_end` after a run returns.
pub(crate) fn dispatch_run_end(rt: &dyn SessionPlugins, ok: bool) {
    if let Err(err) = rt.dispatch_event("agent_end", &json!({ "ok": ok })) {
        log_plugin_error(rt, format_args!("agent_end dispatch: {err}"));
    }
}

/// Queue `user_shell` after a `!` shell command ends. `exit_code` is
/// `None` when a signal ended the command.
pub(crate) fn notify_user_shell(rt: &dyn SessionPlugins, cmd: &str, exit_code: Option<i32>) {
    let payload = json!({ "cmd": cmd, "exit_code": exit_code });
    if let Err(err) = rt.notify_event("user_shell", &payload) {
        log_plugin_error(rt, format_args!("user_shell dispatch: {err}"));
    }
}

fn log_plugin_error(rt: &dyn SessionPlugins, args: std::fmt::Arguments<'_>) {
    let sink = rt.sink();
    lock(&sink).log(LogLevel::Error, &args.to_string());
}

/// What the runner knows about a reply of the model.
pub(crate) struct ReplyFacts<'a> {
    /// The provider-qualified model that answered.
    pub model: &'a str,
    /// The thinking level the request asked for.
    pub effort: Option<&'a str>,
    /// What the reply cost in USD, when the model is priced.
    pub cost: Option<f64>,
}

/// Fire the plugin events that mirror a loop event: message, tool, and
/// turn lifecycle. Each event is skipped when nobody subscribes to it.
/// `tool_names` maps tool call ids to tool names for the run, so
/// `tool_result` carries the name its patterns match against. `reply`
/// adds what a loop event does not know to the end of a message.
pub(crate) fn forward_event(
    rt: &dyn SessionPlugins,
    event: &LoopEvent,
    reply: &ReplyFacts<'_>,
    tool_names: &mut HashMap<String, String>,
) {
    let fire = |name: &str, payload: serde_json::Value| {
        let _ = rt.dispatch_event(name, &payload);
    };
    let wanted = |name: &str| rt.handler_count(name) > 0;
    match event {
        LoopEvent::MessageStart { id } if wanted("message_start") => {
            fire("message_start", json!({ "id": id.to_string() }));
        }
        LoopEvent::TextDelta { id, delta } if wanted("message_update") => {
            fire(
                "message_update",
                json!({
                    "id": id.to_string(),
                    "delta": delta,
                }),
            );
        }
        LoopEvent::MessageEnd {
            id, usage, stats, ..
        } => {
            let end = wanted("message_end");
            let response = wanted("after_provider_response");
            if !end && !response {
                return;
            }
            let payload = json!(ModelReply {
                id: id.to_string(),
                usage: *usage,
                model: reply.model.to_owned(),
                effort: reply.effort.map(str::to_owned),
                cost: reply.cost,
                first_token_ms: stats.first_token_ms,
                took_ms: stats.took_ms,
            });
            if end {
                fire("message_end", payload.clone());
            }
            if response {
                fire("after_provider_response", payload);
            }
        }
        LoopEvent::ToolCallStart {
            id,
            name,
            input_partial,
        } => {
            tool_names.insert(id.to_string(), name.clone());
            if wanted("tool_call") {
                fire(
                    "tool_call",
                    json!({
                        "id": id.to_string(),
                        "name": name,
                        "input": input_partial,
                    }),
                );
            }
        }
        LoopEvent::ToolCallEnd { id, output } => {
            let id = id.to_string();
            let name = tool_names.remove(&id);
            if wanted("tool_result") {
                fire(
                    "tool_result",
                    json!({
                        "id": id,
                        "name": name,
                        "is_error": output.is_error,
                        "text": output.text,
                    }),
                );
            }
        }
        LoopEvent::ToolUpdate { id, update } if wanted("tool_update") => {
            fire(
                "tool_update",
                json!({
                    "id": id.to_string(),
                    "content": update.content,
                    "structured": update.structured,
                }),
            );
        }
        LoopEvent::TurnStarted { index } if wanted("turn_start") => {
            fire("turn_start", json!({ "index": index }));
        }
        LoopEvent::TurnEnded {
            index,
            had_tool_calls,
        } if wanted("turn_end") => {
            fire(
                "turn_end",
                json!({ "index": index, "had_tool_calls": had_tool_calls }),
            );
        }
        _ => {}
    }
}

/// Hooks adapter that lets plugins steer a run: context and request
/// transforms, compaction, stop predicates, and queued messages. Plugin
/// dispatch errors are logged through the runtime's host log; they never
/// abort the loop.
pub struct PluginEventHooks<H: Hooks> {
    inner: H,
    runtime: Arc<dyn SessionPlugins>,
    /// FIFO of queued plugin messages pulled out of the runtime
    /// at most once per loop pass. The loop polls
    /// [`Hooks::get_steering`] potentially many times; we drain the
    /// runtime queue lazily into `pending_steering` so each call
    /// returns at most one message and we never lose ordering across
    /// turns.
    pending_steering: std::collections::VecDeque<String>,
}

impl<H: Hooks> PluginEventHooks<H> {
    /// Wrap `inner` so its calls flow through `runtime`'s plugin dispatch.
    pub fn new(inner: H, runtime: Arc<dyn SessionPlugins>) -> Self {
        Self {
            inner,
            runtime,
            pending_steering: std::collections::VecDeque::new(),
        }
    }

    fn log_error(&self, args: std::fmt::Arguments<'_>) {
        log_plugin_error(&*self.runtime, args);
    }
}

impl<H: Hooks> Hooks for PluginEventHooks<H> {
    fn read_rules(&self) -> BTreeMap<String, PermissionAction> {
        self.inner.read_rules()
    }

    fn before_tool_call(
        &mut self,
        id: &kage_core::ToolCallId,
        name: &str,
        input: &mut serde_json::Value,
    ) -> Option<ToolOutput> {
        self.inner.before_tool_call(id, name, input)
    }

    fn after_tool_call(&mut self, name: &str, output: ToolOutput) -> ToolOutput {
        self.inner.after_tool_call(name, output)
    }

    fn transform_context(&mut self, messages: &mut Vec<Arc<Message>>) -> Result<(), String> {
        self.inner.transform_context(messages)?;
        if self.runtime.handler_count("transform_context") == 0 {
            return Ok(());
        }
        let payload = serde_json::to_value(&*messages)
            .map_err(|e| format!("transform_context: serialize history: {e}"))?;
        let result = self
            .runtime
            .dispatch_transform("transform_context", payload)
            .map_err(|e| format!("transform_context: {e}"))?;
        *messages = serde_json::from_value(result)
            .map_err(|e| format!("transform_context: plugin returned invalid history: {e}"))?;
        Ok(())
    }

    fn transform_provider_request(&mut self, req: &mut StreamRequest) -> Result<(), String> {
        self.inner.transform_provider_request(req)?;
        if self.runtime.handler_count("before_provider_request") == 0 {
            return Ok(());
        }
        let payload = serde_json::to_value(&*req)
            .map_err(|e| format!("before_provider_request: serialize request: {e}"))?;
        let result = self
            .runtime
            .dispatch_transform("before_provider_request", payload)
            .map_err(|e| format!("before_provider_request: {e}"))?;
        let mut next: StreamRequest = serde_json::from_value(result).map_err(|e| {
            format!("before_provider_request: plugin returned invalid request: {e}")
        })?;
        next.workdir = req.workdir.take();
        next.env = std::mem::take(&mut req.env);
        *req = next;
        Ok(())
    }

    fn prepare_compaction(&mut self, prep: &mut CompactionPrep) -> Result<(), String> {
        self.inner.prepare_compaction(prep)?;
        if self.runtime.handler_count("compact_prepare") == 0 {
            return Ok(());
        }
        let payload = json!({
            "transcript": prep.transcript,
            "instruction": prep.instruction,
            "prompt": prep.prompt,
            "model": prep.model,
            "summarized": prep.summarized,
            "kept": prep.kept,
        });
        let result = self
            .runtime
            .dispatch_transform("compact_prepare", payload)
            .map_err(|e| format!("compact_prepare: {e}"))?;
        if let Some(obj) = result.as_object() {
            if let Some(s) = obj.get("prompt").and_then(|v| v.as_str()) {
                s.clone_into(&mut prep.prompt);
            }
            if let Some(s) = obj.get("instruction").and_then(|v| v.as_str()) {
                s.clone_into(&mut prep.instruction);
            }
            if let Some(s) = obj.get("summary").and_then(|v| v.as_str()) {
                prep.summary_override = Some(s.to_owned());
            }
        }
        Ok(())
    }

    fn should_stop_after_turn(&mut self, summary: &TurnSummary) -> bool {
        if self.inner.should_stop_after_turn(summary) {
            return true;
        }
        if self.runtime.handler_count("should_stop_after_turn") == 0 {
            return false;
        }
        let payload = json!({
            "index": summary.index,
            "had_tool_calls": summary.had_tool_calls,
            "usage": {
                "input": summary.usage.input,
                "output": summary.usage.output,
                "cache_read": summary.usage.cache_read,
                "cache_write": summary.usage.cache_write,
            },
        });
        match self
            .runtime
            .dispatch_predicate("should_stop_after_turn", &payload)
        {
            Ok(stop) => stop,
            Err(err) => {
                self.log_error(format_args!("should_stop_after_turn dispatch: {err}"));
                false
            }
        }
    }

    fn get_steering(&mut self) -> Option<Prompt> {
        // Inner host hooks win when they have a steering message: a
        // CLI-issued slash command or the user's typed prompt should
        // not be overridden by a plugin's `send_message` chatter. We
        // only consult the plugin queue when the inner hook produced
        // nothing.
        if let Some(msg) = self.inner.get_steering() {
            return Some(msg);
        }
        self.drain_plugin_messages();
        self.pending_steering
            .pop_front()
            .map(|text| vec![Content::Text { text }].into())
    }

    fn get_followup(&mut self) -> Option<String> {
        if let Some(msg) = self.inner.get_followup() {
            return Some(msg);
        }
        self.drain_plugin_messages();
        self.pending_steering.pop_front()
    }
}

impl<H: Hooks> PluginEventHooks<H> {
    /// Move every queued plugin message from the runtime into
    /// `pending_steering`. Other roles than user are logged and dropped,
    /// because there is no synthetic-assistant or system-note delivery
    /// path.
    fn drain_plugin_messages(&mut self) {
        for msg in self.runtime.take_pending_messages() {
            match msg.deliver_as {
                kage_plugin::PendingRole::User => self.pending_steering.push_back(msg.text),
                other => self.log_error(format_args!(
                    "send_message: dropping unsupported deliver_as {other:?}"
                )),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use kage_loop::NoopHooks;
    use kage_plugin::messages::{PendingMessage, PendingRole};

    use super::*;

    fn send(rt: &PluginRuntime, text: &str) {
        let message = PendingMessage {
            text: text.to_owned(),
            trigger_turn: false,
            deliver_as: PendingRole::User,
        };
        lock(&rt.shared_pending_messages()).push((None, message));
    }

    fn text(text: &str) -> Vec<Content> {
        vec![Content::Text { text: text.into() }]
    }

    #[test]
    fn queued_messages_steer_in_order_until_the_queue_is_empty() {
        let rt = Arc::new(PluginRuntime::default());
        send(&rt, "first");
        send(&rt, "second");
        let mut hooks = PluginEventHooks::new(NoopHooks, rt);
        let mut next = || hooks.get_steering().map(|prompt| prompt.content);
        assert_eq!(next(), Some(text("first")));
        assert_eq!(next(), Some(text("second")));
        assert_eq!(next(), None);
    }

    #[test]
    fn inner_steering_takes_precedence_over_plugin_queue() {
        struct InnerOnce(Option<Prompt>);
        impl Hooks for InnerOnce {
            fn get_steering(&mut self) -> Option<Prompt> {
                self.0.take()
            }
        }
        let rt = Arc::new(PluginRuntime::default());
        send(&rt, "plugin says hi");
        let mut hooks = PluginEventHooks::new(InnerOnce(Some(text("user typed this").into())), rt);
        let mut next = || hooks.get_steering().map(|prompt| prompt.content);
        assert_eq!(next(), Some(text("user typed this")));
        assert_eq!(next(), Some(text("plugin says hi")));
    }

    #[test]
    fn a_keybinding_that_does_not_apply_is_logged() {
        let notes = kage_tui::shared_notifications();
        let mut keys = KeybindingsConfig::default();
        keys.bindings
            .insert("<C-g>".to_owned(), "action:no_such_action".to_owned());
        setup_user_runtime(
            keys,
            SharedOptions::default(),
            Packages::default(),
            None,
            Vec::new(),
            kage_tui::hostlog::notification_host_log(notes.clone()),
        );
        assert!(!lock(&notes).history.is_empty());
    }
}
