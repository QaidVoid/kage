//! ACP client adapter: drive another ACP agent as a kage provider.
//!
//! [`AcpProvider`] implements [`kage_provider::Provider`] by speaking
//! real ACP (newline-delimited JSON-RPC 2.0, protocol version 1) as
//! the *client* to an external agent process - `claude-code-acp`,
//! `goose`, `gemini` in ACP mode, or another `kage rpc`. The latest
//! user turn is forwarded as a `session/prompt`; the agent's
//! `session/update` stream is translated back into [`ProviderEvent`]s
//! so kage's loop can stack on top of another agent.
//!
//! ## v1 scope and limitations
//!
//! The upstream agent runs its *own* tool loop; only its assistant
//! text and thinking are surfaced (`supports_tool_use` is `false`).
//! kage advertises **no** `fs`/`terminal` client capabilities, so a
//! conformant agent will not ask kage to touch the filesystem. An
//! upstream `session/request_permission` is answered by the agent's
//! `permissions` setting. What it does not allow is denied, and the
//! reply says so.
//!
//! Every turn is a one-shot bridge. A fresh agent process and a fresh
//! ACP session are started per turn, and only the latest user turn's
//! text is forwarded - kage's history is not replayed, so the
//! upstream has no memory of earlier turns beyond that one message.
//! ACP stop reasons are translated to provider outcomes. Refusals and
//! turn request limits share [`StopReason::Other`], and token usage is
//! not reported (always zero).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use kage_acp_wire::schema::{SessionNotification, SessionUpdate};
use kage_core::permissions::PermissionsConfig;
use kage_core::{CancelFlag, Content, Message, Role, TokenUsage, sync::lock};
use kage_jsonrpc::{Inbound, Peer, RpcError, connect};
use kage_provider::{
    EventStream, Provider, ProviderError, ProviderEvent, ProviderMetadata, StopReason,
    StreamRequest,
};

use crate::acp::{
    ClientCapabilities, ContentBlock, Implementation, InitializeRequest, NewSessionRequest,
    PROTOCOL_VERSION, PermissionOption, PermissionOptionKind, PermissionOutcome, PromptRequest,
    PromptResponse, RequestPermissionRequest, RequestPermissionResponse, SelectedOption,
    ToolCallUpdate,
};
use crate::agent::PermissionDecision;

/// How long the `initialize` / `session/new` handshake waits before
/// giving up on a silent agent. The turn itself (`session/prompt`) is
/// unbounded; it is governed by the cancel flag instead.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Decides whether an upstream agent's tool call is permitted. Called
/// on the client's drain thread, so it must not block. Without one every
/// call is denied.
type PermissionResolver =
    Arc<dyn Fn(&RequestPermissionRequest) -> PermissionDecision + Send + Sync>;

/// A [`Provider`] that multiplexes over user-configured external ACP
/// agents. The model id selects the agent: `acp:<name>` resolves to
/// `req.model == "<name>"`, looked up in the configured agents map.
pub struct AcpProvider {
    agents: std::collections::BTreeMap<String, kage_core::config::AcpAgent>,
    metadata: ProviderMetadata,
    permissions: Arc<PermissionsConfig>,
}

impl std::fmt::Debug for AcpProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpProvider")
            .field("agents", &self.agents)
            .field("metadata", &self.metadata)
            .field("permissions", &self.permissions)
            .finish()
    }
}

impl AcpProvider {
    /// Build the provider from `acp.agents.*` config. What the user's
    /// own `permissions` deny is denied to every agent.
    #[must_use]
    pub fn from_config(
        acp: &kage_core::config::AcpConfig,
        permissions: &PermissionsConfig,
    ) -> Self {
        Self {
            agents: acp.agents.clone(),
            metadata: ProviderMetadata {
                id: "acp".to_owned(),
                display_name: "ACP agent".to_owned(),
                supports_caching: false,
                supports_thinking: true,
                supports_tool_use: false,
            },
            permissions: Arc::new(permissions.clone()),
        }
    }

    fn resolve_agent(&self, name: &str) -> Option<kage_core::config::AcpAgent> {
        self.agents.get(name).cloned()
    }
}

fn last_user_text(messages: &[Arc<Message>]) -> Option<String> {
    let msg = messages.iter().rev().find(|m| m.role == Role::User)?;
    Some(
        msg.content
            .iter()
            .filter_map(|c| match c {
                Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn rpc_to_provider(e: RpcError) -> ProviderError {
    let RpcError { code, message } = e;
    if code == -32800 {
        ProviderError::Cancelled
    } else {
        ProviderError::Transport(format!("acp: {message}"))
    }
}

/// The part of a `session/new` result the client reads. The rest (such
/// as config options in shapes kage does not model) is ignored.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionCreated {
    session_id: String,
}

/// Translate one `session/update` payload into a provider event.
/// `None` for updates kage's loop has no slot for (the upstream
/// agent's own tool calls, plans, mode changes, usage, subagents and
/// unknown kinds).
fn translate(update: &SessionUpdate) -> Option<ProviderEvent> {
    let chunk = match update {
        SessionUpdate::AgentMessageChunk(c) => {
            return c.content.as_text().map(|t| ProviderEvent::TextDelta {
                delta: t.to_owned(),
            });
        }
        SessionUpdate::AgentThoughtChunk(c) => Some(c),
        _ => None,
    };
    chunk.and_then(|c| {
        c.content.as_text().map(|t| ProviderEvent::ThinkingDelta {
            delta: t.to_owned(),
        })
    })
}

fn option_id(req: &RequestPermissionRequest, kind: PermissionOptionKind) -> Option<String> {
    let selected = req
        .options
        .iter()
        .find(|option: &&PermissionOption| option.kind == kind)?;
    (req.options
        .iter()
        .filter(|option| option.option_id == selected.option_id)
        .count()
        == 1)
        .then(|| selected.option_id.clone())
}

/// Resolve an upstream `session/request_permission` into the JSON-RPC
/// result value, and why it was denied. Without a resolver, or on `Deny`,
/// a reject option is selected. A plan
/// review or a question is not a tool permission, so the tool policy
/// never answers it and it is cancelled.
fn permission_result(
    resolver: Option<&PermissionResolver>,
    req: &RequestPermissionRequest,
) -> (serde_json::Value, Option<String>) {
    let not_a_tool = req
        .meta
        .as_ref()
        .is_some_and(|meta| meta.kage.plan_review.is_some() || meta.kage.question.is_some());
    if not_a_tool {
        let cancelled = RequestPermissionResponse {
            outcome: PermissionOutcome::Cancelled,
        };
        return (
            serde_json::to_value(cancelled).unwrap_or(serde_json::Value::Null),
            None,
        );
    }
    let decision = resolver.map(|r| r(req));
    let (kind, denied) = match decision {
        Some(
            PermissionDecision::Allow
            | PermissionDecision::AllowEdited(_)
            | PermissionDecision::AllowSession
            | PermissionDecision::AllowAlways(_),
        ) => (PermissionOptionKind::AllowOnce, None),
        Some(PermissionDecision::Deny(why)) => (PermissionOptionKind::RejectOnce, why),
        _ => (PermissionOptionKind::RejectOnce, None),
    };
    let outcome = match option_id(req, kind) {
        Some(option_id) => PermissionOutcome::Selected(SelectedOption { option_id }),
        None => PermissionOutcome::Cancelled,
    };
    let answer = serde_json::to_value(RequestPermissionResponse { outcome })
        .unwrap_or(serde_json::Value::Null);
    (answer, denied)
}

/// A small in-memory tail of the agent's stderr, drained on a
/// background thread. Mirrors `kage-mcp`'s helper of the same name:
/// the agent's stderr must not draw over the host's terminal, and a
/// failed turn quotes its last lines.
#[derive(Clone, Default)]
struct StderrTail(Arc<Mutex<Vec<String>>>);

impl StderrTail {
    /// How many lines are kept.
    const LINES: usize = 8;
    /// How long one kept line may be.
    const LINE_CHARS: usize = 160;

    /// How many bytes one read of a line takes at most, so a line with
    /// no end is kept in pieces instead of growing without bound.
    const READ_BYTES: u64 = 4096;

    /// Drain `reader` on a background thread into the tail until it
    /// ends. Bytes that are not UTF-8 are kept lossily, so they never
    /// stop the drain and leave the agent blocked on a full pipe.
    fn capture(reader: impl std::io::Read + Send + 'static) -> Self {
        use std::io::{BufRead as _, Read as _};
        let tail = Self::default();
        let shared = Arc::clone(&tail.0);
        std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(reader);
            let mut bytes = Vec::new();
            loop {
                bytes.clear();
                match (&mut reader)
                    .take(Self::READ_BYTES)
                    .read_until(b'\n', &mut bytes)
                {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                let text = String::from_utf8_lossy(&bytes);
                let line: String = text
                    .trim_end_matches(['\n', '\r'])
                    .chars()
                    .take(Self::LINE_CHARS)
                    .collect();
                let Ok(mut lines) = shared.lock() else { return };
                if lines.len() == Self::LINES {
                    lines.remove(0);
                }
                lines.push(line);
            }
        });
        tail
    }

    /// The kept lines as one short string, or an empty one.
    fn snippet(&self) -> String {
        let Ok(lines) = self.0.lock() else {
            return String::new();
        };
        lines.join(" | ")
    }
}

/// Append the agent's captured stderr to a failed turn's error.
/// Variants without a message slot are returned unchanged.
fn with_stderr_tail(err: ProviderError, tail: Option<&StderrTail>) -> ProviderError {
    let Some(tail) = tail else { return err };
    let snippet = tail.snippet();
    if snippet.is_empty() {
        return err;
    }
    match err {
        ProviderError::Transport(m) => {
            ProviderError::Transport(format!("{m}; agent stderr: {snippet}"))
        }
        ProviderError::Decode(m) => ProviderError::Decode(format!("{m}; agent stderr: {snippet}")),
        other => other,
    }
}

/// The translating iterator returned by [`AcpProvider::stream`].
struct AcpClientStream {
    rx: Receiver<Result<ProviderEvent, ProviderError>>,
    child: Option<Child>,
    stderr: Option<StderrTail>,
    finished: bool,
    shutdown: Arc<AtomicBool>,
    stop: CancelFlag,
}

impl Iterator for AcpClientStream {
    type Item = Result<ProviderEvent, ProviderError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }
        let Ok(item) = self.rx.recv() else {
            self.finished = true;
            return None;
        };
        let item = match item {
            Err(e) => Err(with_stderr_tail(e, self.stderr.as_ref())),
            ok => ok,
        };
        if matches!(item, Ok(ProviderEvent::MessageEnd { .. }) | Err(_)) {
            self.finished = true;
        }
        Some(item)
    }
}

impl Drop for AcpClientStream {
    fn drop(&mut self) {
        // Tear the turn down: the drain and prompt threads observe this
        // and unwind even when there is no child to kill.
        self.shutdown.store(true, Ordering::SeqCst);
        self.stop.cancel();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Slot the prompt thread parks its terminal event in; the drain
/// thread emits it only once `inbound` is empty, preserving wire
/// order (the upstream sends every `session/update` before it
/// answers `session/prompt`).
type Terminal = Arc<std::sync::Mutex<Option<Result<ProviderEvent, ProviderError>>>>;

type Events = mpsc::Sender<Result<ProviderEvent, ProviderError>>;

/// Keep what `update` says about a tool call in `calls`, since a request
/// for permission may name only the call.
fn remember(calls: &mut HashMap<String, ToolCallUpdate>, update: SessionUpdate) {
    let mut update = match update {
        SessionUpdate::ToolCall(call) => ToolCallUpdate {
            tool_call_id: call.tool_call_id,
            title: Some(call.title),
            locations: call.locations,
            kind: Some(call.kind),
            content: Some(call.content),
            raw_input: call.raw_input,
            ..ToolCallUpdate::default()
        },
        SessionUpdate::ToolCallUpdate(update) => update,
        _ => return,
    };
    if let Some(known) = calls.get(&update.tool_call_id) {
        fill(&mut update, known);
    }
    calls.insert(update.tool_call_id.clone(), update);
}

/// Fill in what `call` leaves out from what is `known` about it.
fn fill(call: &mut ToolCallUpdate, known: &ToolCallUpdate) {
    call.title = call.title.take().or_else(|| known.title.clone());
    call.locations = call.locations.take().or_else(|| known.locations.clone());
    call.kind = call.kind.or(known.kind);
    call.content = call.content.take().or_else(|| known.content.clone());
    call.raw_input = call.raw_input.take().or_else(|| known.raw_input.clone());
}

/// Drain inbound: translate notifications to events, answer upstream
/// permission asks, saying once in the reply why a call was denied, and - once the prompt has resolved and every
/// buffered notification is forwarded - emit the terminal event.
///
/// An upstream EOF only ends the notification stream. The terminal
/// event is published by the prompt worker, so this waits for it
/// before closing the event channel instead of treating the EOF as a
/// finished turn.
fn spawn_drain(
    inbound: Receiver<Inbound>,
    peer: Peer,
    tx: Events,
    shutdown: Arc<AtomicBool>,
    done: Receiver<()>,
    terminal: Terminal,
    resolver: Option<PermissionResolver>,
) {
    thread::spawn(move || {
        let mut prompt_done = false;
        let mut explained: Vec<String> = Vec::new();
        let mut calls: HashMap<String, ToolCallUpdate> = HashMap::new();
        loop {
            let message = match inbound.recv_timeout(Duration::from_millis(50)) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => {
                    if shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    if !prompt_done {
                        prompt_done =
                            matches!(done.try_recv(), Ok(()) | Err(TryRecvError::Disconnected));
                    }
                    if prompt_done {
                        if let Some(item) = lock(&terminal).take() {
                            let _ = tx.send(item);
                        }
                        break;
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    if !shutdown.load(Ordering::SeqCst) && !prompt_done {
                        let _ = done.recv();
                    }
                    if let Some(item) = lock(&terminal).take() {
                        let _ = tx.send(item);
                    }
                    break;
                }
            };
            match message {
                Inbound::Notification { method, params } if method == "session/update" => {
                    let Ok(note) = serde_json::from_value::<SessionNotification>(params) else {
                        continue;
                    };
                    if let Some(ev) = translate(&note.update)
                        && tx.send(Ok(ev)).is_err()
                    {
                        break;
                    }
                    remember(&mut calls, note.update);
                }
                Inbound::Notification { .. } => {}
                Inbound::Request { id, method, params } => {
                    let reply = if method == "session/request_permission" {
                        match serde_json::from_value::<RequestPermissionRequest>(params) {
                            Ok(mut req) => {
                                if let Some(known) = calls.get(&req.tool_call.tool_call_id) {
                                    fill(&mut req.tool_call, known);
                                }
                                let (answer, denied) = permission_result(resolver.as_ref(), &req);
                                if let Some(why) = denied
                                    && !explained.contains(&why)
                                {
                                    let delta = format!("\n\n[{why}]\n\n");
                                    let _ = tx.send(Ok(ProviderEvent::TextDelta { delta }));
                                    explained.push(why);
                                }
                                Ok(answer)
                            }
                            Err(e) => Err(RpcError::new(-32602, format!("bad params: {e}"))),
                        }
                    } else {
                        Err(RpcError::method_not_found(&method))
                    };
                    let _ = peer.respond(&id, reply);
                }
            }
        }
    });
}

/// Drive `session/prompt` until it resolves or `stop` is cancelled, which
/// happens on the turn's cancel or when the stream is dropped. Park the
/// outcome for the drain thread to emit in order, then mark the turn done.
fn spawn_prompt(
    peer: Peer,
    params: serde_json::Value,
    stop: CancelFlag,
    done: mpsc::Sender<()>,
    terminal: Terminal,
) {
    thread::spawn(move || {
        let outcome = peer.request_cancellable("session/prompt", params, &stop);
        let item = match outcome {
            Ok(value) => serde_json::from_value::<PromptResponse>(value)
                .map_err(|e| ProviderError::Decode(format!("session/prompt: {e}")))
                .and_then(|response| {
                    let stop_reason = match response.stop_reason {
                        crate::acp::StopReason::EndTurn => StopReason::EndTurn,
                        crate::acp::StopReason::MaxTokens => StopReason::MaxTokens,
                        crate::acp::StopReason::MaxTurnRequests
                        | crate::acp::StopReason::Refusal => StopReason::Other,
                        crate::acp::StopReason::Cancelled => return Err(ProviderError::Cancelled),
                    };
                    Ok(ProviderEvent::MessageEnd {
                        stop_reason,
                        usage: TokenUsage::default(),
                    })
                }),
            Err(e) => Err(rpc_to_provider(e)),
        };
        *lock(&terminal) = Some(item);
        let _ = done.send(());
    });
}

/// Run a full ACP client turn over an established transport: hand
/// shake, open a session, forward the prompt, and stream the agent's
/// reply back as provider events. Generic over the transport so it is
/// unit-testable against an in-process [`crate::agent::serve_agent`].
fn run_turn<R, W>(
    reader: R,
    writer: W,
    prompt: String,
    cwd: String,
    cancel: &CancelFlag,
    resolver: Option<PermissionResolver>,
    handshake_timeout: Duration,
) -> Result<AcpClientStream, ProviderError>
where
    R: BufRead + Send + 'static,
    W: Write + Send + 'static,
{
    let (peer, inbound, _rh) = connect(reader, writer);

    let init = InitializeRequest {
        protocol_version: PROTOCOL_VERSION,
        client_capabilities: ClientCapabilities::default(),
        client_info: Some(Implementation {
            name: "kage".to_owned(),
            title: None,
            version: Some(kage_core::build::version().to_owned()),
        }),
    };
    peer.request_timeout(
        "initialize",
        serde_json::to_value(&init).map_err(|e| ProviderError::Decode(e.to_string()))?,
        handshake_timeout,
    )
    .map_err(rpc_to_provider)?;

    let new_session = NewSessionRequest {
        cwd,
        mcp_servers: vec![],
        meta: None,
    };
    let session: SessionCreated = serde_json::from_value(
        peer.request_timeout(
            "session/new",
            serde_json::to_value(&new_session).map_err(|e| ProviderError::Decode(e.to_string()))?,
            handshake_timeout,
        )
        .map_err(rpc_to_provider)?,
    )
    .map_err(|e| ProviderError::Decode(format!("session/new: {e}")))?;

    let (tx, rx) = mpsc::channel();
    let shutdown = Arc::new(AtomicBool::new(false));
    let stop = cancel.child();
    let (done_tx, done_rx) = mpsc::channel();
    let terminal: Terminal = Arc::new(std::sync::Mutex::new(None));

    let prompt_req = PromptRequest {
        session_id: session.session_id,
        prompt: vec![ContentBlock::text(prompt)],
        delivery: None,
        message_id: None,
    };
    let params =
        serde_json::to_value(&prompt_req).map_err(|e| ProviderError::Decode(e.to_string()))?;

    spawn_drain(
        inbound,
        peer.clone(),
        tx,
        Arc::clone(&shutdown),
        done_rx,
        Arc::clone(&terminal),
        resolver,
    );
    spawn_prompt(peer, params, stop.clone(), done_tx, terminal);

    Ok(AcpClientStream {
        rx,
        child: None,
        stderr: None,
        finished: false,
        shutdown,
        stop,
    })
}

impl Provider for AcpProvider {
    fn metadata(&self) -> &ProviderMetadata {
        &self.metadata
    }

    fn stream(
        &self,
        req: StreamRequest,
        cancel: &CancelFlag,
    ) -> Result<EventStream, ProviderError> {
        let prompt = last_user_text(&req.messages)
            .ok_or_else(|| ProviderError::Decode("acp: no user message to forward".to_owned()))?;
        let agent = self
            .resolve_agent(&req.model)
            .ok_or_else(|| ProviderError::UnknownModel(format!("acp:{}", req.model)))?;
        let cwd = req
            .workdir
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        let mut command = Command::new(&agent.command);
        agent.sees(&req.env).apply(&mut command);
        if !cwd.as_os_str().is_empty() {
            command.current_dir(&cwd);
        }
        let mut child = command
            .args(&agent.args)
            .envs(&agent.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Captured, never inherited: the agent's stderr must not
            // draw over the host's terminal, and a failed turn quotes
            // its last lines.
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| ProviderError::Transport(format!("acp: spawn {}: {e}", agent.command)))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ProviderError::Transport("acp: no child stdin".to_owned()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ProviderError::Transport("acp: no child stdout".to_owned()))?;
        let stderr = child.stderr.take().map(StderrTail::capture);
        let workdir = cwd.clone();
        let cwd = cwd.display().to_string();

        let is_session_turn = req.session.is_some();
        let (name, rules) = (req.model.clone(), agent.clone());
        let own = Arc::clone(&self.permissions);
        let resolver: PermissionResolver =
            Arc::new(
                move |req| match crate::policy::check(&name, &rules, &own, &workdir, req) {
                    Ok(()) => PermissionDecision::Allow,
                    Err(why) => PermissionDecision::Deny(Some(why)),
                },
            );

        let mut stream = match run_turn(
            BufReader::new(stdout),
            stdin,
            prompt,
            cwd,
            cancel,
            is_session_turn.then_some(resolver),
            HANDSHAKE_TIMEOUT,
        ) {
            Ok(stream) => stream,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(with_stderr_tail(e, stderr.as_ref()));
            }
        };
        stream.child = Some(child);
        stream.stderr = stderr;
        Ok(Box::new(stream))
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::io::BufReader;

    use super::*;
    use crate::acp::{
        AgentCapabilities, InitializeResponse, MessageChunk, NewSessionResponse, PromptResponse,
        SessionUpdate,
    };
    use crate::agent::{Agent, PromptContext, serve_agent};

    #[test]
    fn denial_never_selects_an_unknown_permission_kind() {
        let req: RequestPermissionRequest = serde_json::from_value(serde_json::json!({
            "sessionId": "s1",
            "toolCall": {"toolCallId": "call-1"},
            "options": [{"optionId": "unknown", "name": "Unknown", "kind": "future_kind"}]
        }))
        .unwrap();
        assert_eq!(
            permission_result(None, &req).0,
            serde_json::json!({"outcome": {"outcome": "cancelled"}})
        );
    }

    #[test]
    fn permission_policy_never_expands_the_requested_scope() {
        let req: RequestPermissionRequest = serde_json::from_value(serde_json::json!({
            "sessionId": "s1",
            "toolCall": {"toolCallId": "call-1"},
            "options": [
                {"optionId": "always", "name": "Always", "kind": "allow_always"},
                {"optionId": "once", "name": "Once", "kind": "allow_once"}
            ]
        }))
        .unwrap();
        let once: PermissionResolver = Arc::new(|_| PermissionDecision::Allow);
        let session: PermissionResolver = Arc::new(|_| PermissionDecision::AllowSession);
        assert_eq!(
            permission_result(Some(&once), &req).0["outcome"]["optionId"],
            "once"
        );
        assert_eq!(
            permission_result(Some(&session), &req).0["outcome"]["optionId"],
            "once"
        );
        let mut only_always = req;
        only_always
            .options
            .retain(|option| option.option_id == "always");
        for resolver in [&once, &session] {
            assert_eq!(
                permission_result(Some(resolver), &only_always).0,
                serde_json::json!({"outcome": {"outcome": "cancelled"}})
            );
        }
    }

    #[test]
    fn permission_policy_never_answers_plan_reviews_or_questions() {
        let allow: PermissionResolver = Arc::new(|_| PermissionDecision::Allow);
        for meta in [
            serde_json::json!({"kage": {"planReview": {"plan": "# Plan"}}}),
            serde_json::json!({"kage": {"question": {"prompt": {
                "header": "Pick", "question": "Which?", "multiSelect": false,
                "options": [{"label": "A", "description": ""}]
            }}}}),
        ] {
            let req: RequestPermissionRequest = serde_json::from_value(serde_json::json!({
                "sessionId": "s1",
                "toolCall": {"toolCallId": "call-1"},
                "options": [
                    {"optionId": "approve", "name": "Approve", "kind": "allow_once"},
                    {"optionId": "reject", "name": "Reject", "kind": "reject_once"}
                ],
                "_meta": meta
            }))
            .unwrap();
            assert_eq!(
                permission_result(Some(&allow), &req).0,
                serde_json::json!({"outcome": {"outcome": "cancelled"}})
            );
        }
    }

    #[test]
    fn ambiguous_permission_ids_are_cancelled() {
        let allow: PermissionResolver = Arc::new(|_| PermissionDecision::Allow);
        let session: PermissionResolver = Arc::new(|_| PermissionDecision::AllowSession);
        let deny: PermissionResolver = Arc::new(|_| PermissionDecision::Deny(None));
        for (kind, resolvers) in [
            ("allow_once", vec![Some(&allow), Some(&session)]),
            ("reject_once", vec![None, Some(&deny)]),
        ] {
            for other_kind in ["allow_always", "future_kind"] {
                let req: RequestPermissionRequest = serde_json::from_value(serde_json::json!({
                    "sessionId": "s1",
                    "toolCall": {"toolCallId": "call-1"},
                    "options": [
                        {"optionId": "duplicate", "name": "Once", "kind": kind},
                        {"optionId": "duplicate", "name": "Other", "kind": other_kind}
                    ]
                }))
                .unwrap();
                for resolver in &resolvers {
                    assert_eq!(
                        permission_result(*resolver, &req).0,
                        serde_json::json!({"outcome": {"outcome": "cancelled"}})
                    );
                }
            }
        }
    }

    struct EchoAgent;

    impl Agent for EchoAgent {
        fn initialize(&self, _req: InitializeRequest) -> InitializeResponse {
            InitializeResponse {
                protocol_version: PROTOCOL_VERSION,
                agent_capabilities: AgentCapabilities::default(),
                agent_info: None,
                auth_methods: vec![],
                meta: None,
            }
        }

        fn new_session(&self, _req: NewSessionRequest) -> Result<NewSessionResponse, RpcError> {
            Ok(NewSessionResponse {
                session_id: "s1".to_owned(),
                config_options: vec![],
                modes: None,
            })
        }

        fn prompt(
            &self,
            req: PromptRequest,
            ctx: &PromptContext,
        ) -> Result<PromptResponse, RpcError> {
            let text = req
                .prompt
                .first()
                .and_then(ContentBlock::as_text)
                .unwrap_or_default()
                .to_owned();
            ctx.update(SessionUpdate::AgentThoughtChunk(MessageChunk {
                content: ContentBlock::text("thinking"),
                meta: None,
            }))?;
            ctx.update(SessionUpdate::AgentMessageChunk(MessageChunk {
                content: ContentBlock::text(format!("echo: {text}")),
                meta: None,
            }))?;
            Ok(PromptResponse {
                stop_reason: crate::acp::StopReason::EndTurn,
            })
        }

        fn cancel(&self, _session_id: &str) {}
    }

    /// Sends an update kind kage does not know, then a text chunk.
    struct NewKindAgent;

    impl Agent for NewKindAgent {
        fn initialize(&self, req: InitializeRequest) -> InitializeResponse {
            EchoAgent.initialize(req)
        }

        fn new_session(&self, req: NewSessionRequest) -> Result<NewSessionResponse, RpcError> {
            EchoAgent.new_session(req)
        }

        fn prompt(
            &self,
            _req: PromptRequest,
            ctx: &PromptContext,
        ) -> Result<PromptResponse, RpcError> {
            ctx.peer()
                .notify(
                    "session/update",
                    serde_json::json!({
                        "sessionId": ctx.session_id(),
                        "update": {"sessionUpdate": "compaction_update", "phase": "started"}
                    }),
                )
                .unwrap();
            ctx.update(SessionUpdate::UsageUpdate(crate::acp::UsageUpdate {
                used: 1,
                size: 2,
                cost: None,
                meta: None,
            }))?;
            ctx.update(SessionUpdate::AgentMessageChunk(MessageChunk {
                content: ContentBlock::text("still here"),
                meta: None,
            }))?;
            Ok(PromptResponse {
                stop_reason: crate::acp::StopReason::EndTurn,
            })
        }

        fn cancel(&self, _session_id: &str) {}
    }

    #[test]
    fn unknown_and_new_update_kinds_keep_the_stream() {
        let (srv_r, cli_w) = std::io::pipe().unwrap();
        let (cli_r, srv_w) = std::io::pipe().unwrap();
        let server =
            thread::spawn(move || serve_agent(BufReader::new(srv_r), srv_w, |_| NewKindAgent));

        let cancel = CancelFlag::new();
        let stream = run_turn(
            BufReader::new(cli_r),
            cli_w,
            "hi".to_owned(),
            "/tmp".to_owned(),
            &cancel,
            None,
            Duration::from_secs(10),
        )
        .expect("turn starts");

        let events: Vec<_> = stream.take(2).map(Result::unwrap).collect();
        assert!(matches!(
            &events[0],
            ProviderEvent::TextDelta { delta } if delta == "still here"
        ));
        assert!(matches!(events[1], ProviderEvent::MessageEnd { .. }));
        server.join().unwrap().unwrap();
    }

    /// Sends a message chunk whose content block has a type kage does
    /// not know, then a normal text chunk.
    struct NewBlockAgent;

    impl Agent for NewBlockAgent {
        fn initialize(&self, req: InitializeRequest) -> InitializeResponse {
            EchoAgent.initialize(req)
        }

        fn new_session(&self, req: NewSessionRequest) -> Result<NewSessionResponse, RpcError> {
            EchoAgent.new_session(req)
        }

        fn prompt(
            &self,
            _req: PromptRequest,
            ctx: &PromptContext,
        ) -> Result<PromptResponse, RpcError> {
            ctx.peer()
                .notify(
                    "session/update",
                    serde_json::json!({
                        "sessionId": ctx.session_id(),
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": {"type": "hologram", "data": "zzz"}
                        }
                    }),
                )
                .unwrap();
            ctx.update(SessionUpdate::AgentMessageChunk(MessageChunk {
                content: ContentBlock::text("after unknown block"),
                meta: None,
            }))?;
            Ok(PromptResponse {
                stop_reason: crate::acp::StopReason::EndTurn,
            })
        }

        fn cancel(&self, _session_id: &str) {}
    }

    #[test]
    fn unknown_block_type_keeps_the_stream() {
        let (srv_r, cli_w) = std::io::pipe().unwrap();
        let (cli_r, srv_w) = std::io::pipe().unwrap();
        let server =
            thread::spawn(move || serve_agent(BufReader::new(srv_r), srv_w, |_| NewBlockAgent));

        let cancel = CancelFlag::new();
        let stream = run_turn(
            BufReader::new(cli_r),
            cli_w,
            "hi".to_owned(),
            "/tmp".to_owned(),
            &cancel,
            None,
            Duration::from_secs(10),
        )
        .expect("turn starts");

        let events: Vec<_> = stream.take(2).map(Result::unwrap).collect();
        assert!(matches!(
            &events[0],
            ProviderEvent::TextDelta { delta } if delta == "after unknown block"
        ));
        assert!(matches!(events[1], ProviderEvent::MessageEnd { .. }));
        server.join().unwrap().unwrap();
    }

    #[test]
    fn session_new_tolerates_unmodelled_config_options() {
        let created: SessionCreated = serde_json::from_value(serde_json::json!({
            "sessionId": "s1",
            "configOptions": [{
                "id": "fast",
                "name": "Fast",
                "category": "model_config",
                "type": "boolean",
                "currentValue": true
            }]
        }))
        .unwrap();
        assert_eq!(created.session_id, "s1");
    }

    #[test]
    fn consumes_an_upstream_acp_agent() {
        let (srv_r, cli_w) = std::io::pipe().unwrap();
        let (cli_r, srv_w) = std::io::pipe().unwrap();
        let server =
            thread::spawn(move || serve_agent(BufReader::new(srv_r), srv_w, |_| EchoAgent));

        let cancel = CancelFlag::new();
        let stream = run_turn(
            BufReader::new(cli_r),
            cli_w,
            "hi".to_owned(),
            "/tmp".to_owned(),
            &cancel,
            None,
            Duration::from_secs(10),
        )
        .expect("turn starts");

        let events: Vec<_> = stream.take(3).map(Result::unwrap).collect();
        assert!(matches!(
            &events[0],
            ProviderEvent::ThinkingDelta { delta } if delta == "thinking"
        ));
        assert!(matches!(
            &events[1],
            ProviderEvent::TextDelta { delta } if delta == "echo: hi"
        ));
        assert!(matches!(
            events[2],
            ProviderEvent::MessageEnd {
                stop_reason: StopReason::EndTurn,
                ..
            }
        ));
        server.join().unwrap().unwrap();
    }

    fn turn_with_prompt_reply(
        reply: serde_json::Value,
    ) -> Vec<Result<ProviderEvent, ProviderError>> {
        let (srv_r, cli_w) = std::io::pipe().unwrap();
        let (cli_r, mut srv_w) = std::io::pipe().unwrap();
        let server = thread::spawn(move || {
            let mut reader = BufReader::new(srv_r);
            let mut line = String::new();
            for result in [
                serde_json::json!({"protocolVersion": 1}),
                serde_json::json!({"sessionId": "s1"}),
            ] {
                line.clear();
                reader.read_line(&mut line).unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                writeln!(
                    srv_w,
                    "{}",
                    serde_json::json!({
                        "jsonrpc": "2.0", "id": request["id"], "result": result
                    })
                )
                .unwrap();
            }
            line.clear();
            reader.read_line(&mut line).unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            for (kind, text) in [
                ("agent_thought_chunk", "thought"),
                ("agent_message_chunk", "text"),
            ] {
                writeln!(
                    srv_w,
                    "{}",
                    serde_json::json!({
                        "jsonrpc": "2.0", "method": "session/update", "params": {
                            "sessionId": "s1", "update": {
                                "sessionUpdate": kind, "content": {"type": "text", "text": text}
                            }
                        }
                    })
                )
                .unwrap();
            }
            let mut response = serde_json::json!({"jsonrpc": "2.0", "id": request["id"]});
            response
                .as_object_mut()
                .unwrap()
                .extend(reply.as_object().unwrap().clone());
            writeln!(srv_w, "{response}").unwrap();
            line.clear();
            let _ = reader.read_line(&mut line);
        });
        let stream = run_turn(
            BufReader::new(cli_r),
            cli_w,
            "hi".to_owned(),
            "/tmp".to_owned(),
            &CancelFlag::new(),
            None,
            Duration::from_secs(10),
        )
        .unwrap();
        let events: Vec<_> = stream.collect();
        server.join().unwrap();
        events
    }

    /// Forward one update, close the upstream before the prompt worker
    /// has published its terminal event, then release the worker.
    fn terminal_after_early_eof(item: Result<ProviderEvent, ProviderError>, expect_end: bool) {
        let (cli_r, srv_w) = std::io::pipe().unwrap();
        let (srv_r, cli_w) = std::io::pipe().unwrap();
        let (peer, inbound, reader) = connect(BufReader::new(cli_r), cli_w);
        let (tx, rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = mpsc::channel();
        let terminal: Terminal = Arc::new(Mutex::new(None));
        spawn_drain(
            inbound,
            peer,
            tx,
            Arc::clone(&shutdown),
            done_rx,
            Arc::clone(&terminal),
            None,
        );

        let mut upstream = srv_w;
        writeln!(
            upstream,
            "{}",
            serde_json::json!({
                "jsonrpc": "2.0", "method": "session/update", "params": {
                    "sessionId": "s1", "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "tail"}
                    }
                }
            })
        )
        .unwrap();
        upstream.flush().unwrap();
        drop(upstream);
        drop(srv_r);
        reader.join().unwrap();
        thread::sleep(Duration::from_millis(100));

        *lock(&terminal) = Some(item);
        done_tx.send(()).unwrap();

        let first = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("text before EOF");
        assert!(matches!(first, Ok(ProviderEvent::TextDelta { delta }) if delta == "tail"));
        let second = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("terminal after EOF");
        if expect_end {
            assert!(
                matches!(second, Ok(ProviderEvent::MessageEnd { .. })),
                "got {second:?}"
            );
        } else {
            assert!(
                matches!(second, Err(ProviderError::Cancelled)),
                "got {second:?}"
            );
        }
        assert!(
            rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "exactly one terminal event"
        );
    }

    #[test]
    fn a_terminal_result_survives_an_upstream_eof() {
        terminal_after_early_eof(
            Ok(ProviderEvent::MessageEnd {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            }),
            true,
        );
    }

    #[test]
    fn an_eof_without_a_response_still_reports_the_turn() {
        terminal_after_early_eof(Err(ProviderError::Cancelled), false);
    }

    #[test]
    fn prompt_stop_reasons_follow_streamed_updates() {
        for (wire, expected) in [
            ("end_turn", Some(StopReason::EndTurn)),
            ("max_tokens", Some(StopReason::MaxTokens)),
            ("max_turn_requests", Some(StopReason::Other)),
            ("refusal", Some(StopReason::Other)),
            ("cancelled", None),
        ] {
            let events =
                turn_with_prompt_reply(serde_json::json!({"result": {"stopReason": wire}}));
            assert_eq!(events.len(), 3, "{wire}: {events:?}");
            assert!(
                matches!(&events[0], Ok(ProviderEvent::ThinkingDelta { delta }) if delta == "thought")
            );
            assert!(
                matches!(&events[1], Ok(ProviderEvent::TextDelta { delta }) if delta == "text")
            );
            match expected {
                Some(expected) => assert!(
                    matches!(&events[2], Ok(ProviderEvent::MessageEnd { stop_reason, .. }) if *stop_reason == expected),
                    "{wire}: {events:?}"
                ),
                None => assert!(
                    matches!(&events[2], Err(ProviderError::Cancelled)),
                    "{wire}: {events:?}"
                ),
            }
        }
    }

    #[test]
    fn malformed_prompt_responses_are_decode_errors_after_updates() {
        for result in [
            serde_json::json!(null),
            serde_json::json!({}),
            serde_json::json!({"stopReason": 1}),
            serde_json::json!({"stopReason": "future_reason"}),
        ] {
            let events = turn_with_prompt_reply(serde_json::json!({"result": result}));
            assert_eq!(events.len(), 3, "{result}: {events:?}");
            assert!(matches!(
                &events[0],
                Ok(ProviderEvent::ThinkingDelta { .. })
            ));
            assert!(matches!(&events[1], Ok(ProviderEvent::TextDelta { .. })));
            assert!(
                matches!(&events[2], Err(ProviderError::Decode(message)) if message.contains("session/prompt")),
                "{result}: {events:?}"
            );
        }
    }

    #[test]
    fn prompt_rpc_cancellation_follows_streamed_updates() {
        let events = turn_with_prompt_reply(
            serde_json::json!({"error": {"code": -32800, "message": "cancelled"}}),
        );
        assert_eq!(events.len(), 3);
        assert!(matches!(
            &events[0],
            Ok(ProviderEvent::ThinkingDelta { .. })
        ));
        assert!(matches!(&events[1], Ok(ProviderEvent::TextDelta { .. })));
        assert!(matches!(&events[2], Err(ProviderError::Cancelled)));
    }

    /// The agent asks for permission; the kage ACP client always
    /// rejects (never auto-approves). Exercises `session/request_
    /// permission` flowing agent -> client over the real wire.
    struct PermissionAgent;

    impl Agent for PermissionAgent {
        fn initialize(&self, _req: InitializeRequest) -> InitializeResponse {
            InitializeResponse {
                protocol_version: PROTOCOL_VERSION,
                agent_capabilities: AgentCapabilities::default(),
                agent_info: None,
                auth_methods: vec![],
                meta: None,
            }
        }

        fn new_session(&self, _req: NewSessionRequest) -> Result<NewSessionResponse, RpcError> {
            Ok(NewSessionResponse {
                session_id: "s1".to_owned(),
                config_options: vec![],
                modes: None,
            })
        }

        fn prompt(
            &self,
            _req: PromptRequest,
            ctx: &PromptContext,
        ) -> Result<PromptResponse, RpcError> {
            let decision = crate::agent::request_permission(
                ctx.peer(),
                ctx.session_id(),
                crate::acp::ToolCallUpdate {
                    tool_call_id: "call-1".to_owned(),
                    raw_input: Some(serde_json::json!({"cmd": "ls"})),
                    ..crate::acp::ToolCallUpdate::default()
                },
                "shell",
                &CancelFlag::new(),
            );
            let verdict = match decision {
                crate::agent::PermissionDecision::Allow
                | crate::agent::PermissionDecision::AllowEdited(_)
                | crate::agent::PermissionDecision::AllowSession
                | crate::agent::PermissionDecision::AllowAlways(_) => "allowed",
                crate::agent::PermissionDecision::Deny(_) => "denied",
                crate::agent::PermissionDecision::Unanswered => "unanswered",
            };
            ctx.update(SessionUpdate::AgentMessageChunk(MessageChunk {
                content: ContentBlock::text(verdict),
                meta: None,
            }))?;
            Ok(PromptResponse {
                stop_reason: crate::acp::StopReason::EndTurn,
            })
        }

        fn cancel(&self, _session_id: &str) {}
    }

    #[test]
    fn client_rejects_upstream_permission_requests() {
        let (srv_r, cli_w) = std::io::pipe().unwrap();
        let (cli_r, srv_w) = std::io::pipe().unwrap();
        let server =
            thread::spawn(move || serve_agent(BufReader::new(srv_r), srv_w, |_| PermissionAgent));

        let cancel = CancelFlag::new();
        let stream = run_turn(
            BufReader::new(cli_r),
            cli_w,
            "do it".to_owned(),
            "/tmp".to_owned(),
            &cancel,
            Some(Arc::new(|_| {
                PermissionDecision::Deny(Some("no rule".to_owned()))
            })),
            Duration::from_secs(10),
        )
        .expect("turn starts");

        let events: Vec<_> = stream.take(3).map(Result::unwrap).collect();
        assert!(
            matches!(&events[0], ProviderEvent::TextDelta { delta } if delta.contains("[no rule]")),
            "the reply says why"
        );
        assert!(matches!(&events[1], ProviderEvent::TextDelta { delta } if delta == "denied"));
        assert!(matches!(events[2], ProviderEvent::MessageEnd { .. }));
        server.join().unwrap().unwrap();
    }

    #[test]
    fn a_request_is_completed_with_what_the_call_said_before() {
        let mut calls = HashMap::new();
        for update in [
            serde_json::json!({
                "sessionUpdate": "tool_call", "toolCallId": "1", "title": "Run",
                "kind": "execute", "rawInput": {},
            }),
            serde_json::json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "1",
                "rawInput": { "command": "git push" },
            }),
        ] {
            remember(&mut calls, serde_json::from_value(update).unwrap());
        }
        let mut asked = ToolCallUpdate {
            tool_call_id: "1".to_owned(),
            title: Some("git push".to_owned()),
            ..ToolCallUpdate::default()
        };
        fill(&mut asked, &calls["1"]);
        assert_eq!(asked.kind, Some(crate::acp::ToolKind::Execute));
        assert_eq!(asked.title.as_deref(), Some("git push"));
        assert_eq!(asked.raw_input.unwrap()["command"], "git push");
    }

    #[test]
    fn resolver_allow_lets_the_upstream_proceed() {
        let (srv_r, cli_w) = std::io::pipe().unwrap();
        let (cli_r, srv_w) = std::io::pipe().unwrap();
        let server =
            thread::spawn(move || serve_agent(BufReader::new(srv_r), srv_w, |_| PermissionAgent));

        let resolver: PermissionResolver = Arc::new(|_req| PermissionDecision::Allow);
        let cancel = CancelFlag::new();
        let stream = run_turn(
            BufReader::new(cli_r),
            cli_w,
            "do it".to_owned(),
            "/tmp".to_owned(),
            &cancel,
            Some(resolver),
            Duration::from_secs(10),
        )
        .expect("turn starts");

        let events: Vec<_> = stream.take(2).map(Result::unwrap).collect();
        assert!(
            matches!(&events[0], ProviderEvent::TextDelta { delta } if delta == "allowed"),
            "an Allow resolver must let the upstream tool run"
        );
        assert!(matches!(events[1], ProviderEvent::MessageEnd { .. }));
        server.join().unwrap().unwrap();
    }

    #[test]
    fn handshake_gives_up_on_a_silent_agent() {
        let (cli_r, srv_w) = std::io::pipe().unwrap();
        let (srv_r, cli_w) = std::io::pipe().unwrap();
        // Nobody ever answers on the server side of either pipe.
        let (_srv_reader_end, _srv_writer_end) = (srv_r, srv_w);
        let cancel = CancelFlag::new();
        let start = std::time::Instant::now();
        let err = run_turn(
            BufReader::new(cli_r),
            cli_w,
            "hi".to_owned(),
            "/tmp".to_owned(),
            &cancel,
            None,
            Duration::from_millis(100),
        )
        .err()
        .expect("silent agent must fail the handshake");
        assert!(
            matches!(&err, ProviderError::Transport(m) if m.contains("timed out")),
            "got {err:?}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "deadline must bound the handshake, took {:?}",
            start.elapsed()
        );
    }

    /// Poll `pred` until it holds or about two seconds pass.
    fn wait_until(mut pred: impl FnMut() -> bool) -> bool {
        for _ in 0..200 {
            if pred() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        pred()
    }

    #[test]
    fn stderr_tail_keeps_the_last_capped_lines() {
        let mut input = String::new();
        for n in 1..=20 {
            let _ = writeln!(input, "noise {n}");
        }
        input.push_str("fatal: no space\r");
        let tail = StderrTail::capture(std::io::Cursor::new(input));
        assert!(
            wait_until(|| tail.snippet().contains("fatal: no space")),
            "got {:?}",
            tail.snippet()
        );
        let snippet = tail.snippet();
        assert!(
            !snippet.contains("noise 12"),
            "early lines dropped: {snippet}"
        );
        assert_eq!(snippet.matches(" | ").count() + 1, StderrTail::LINES);

        let long = "x".repeat(500);
        let tail = StderrTail::capture(std::io::Cursor::new(long));
        assert!(
            wait_until(|| !tail.snippet().is_empty()),
            "got {:?}",
            tail.snippet()
        );
        assert_eq!(tail.snippet().chars().count(), StderrTail::LINE_CHARS);
    }

    /// A line that is not UTF-8 is kept lossily and the drain goes on
    /// to the lines after it.
    #[test]
    fn stderr_tail_reads_past_bytes_that_are_not_utf8() {
        let input = b"bad \xff byte\nlater line\n".to_vec();
        let tail = StderrTail::capture(std::io::Cursor::new(input));
        assert!(
            wait_until(|| tail.snippet().contains("later line")),
            "got {:?}",
            tail.snippet()
        );
        assert!(tail.snippet().starts_with("bad "), "{}", tail.snippet());
    }

    #[test]
    fn failed_turns_quote_the_agent_stderr() {
        let tail = StderrTail::capture(std::io::Cursor::new("boom".to_owned()));
        assert!(
            wait_until(|| !tail.snippet().is_empty()),
            "got {:?}",
            tail.snippet()
        );
        let err = with_stderr_tail(
            ProviderError::Transport("acp: handshake timed out".to_owned()),
            Some(&tail),
        );
        assert!(err.to_string().contains("agent stderr: boom"), "got {err}");

        // An empty or absent tail leaves the error alone, and variants
        // without a message slot pass through untouched.
        let empty = StderrTail::default();
        let err = with_stderr_tail(ProviderError::Cancelled, Some(&empty));
        assert!(matches!(err, ProviderError::Cancelled));
        let err = with_stderr_tail(ProviderError::Cancelled, None);
        assert!(matches!(err, ProviderError::Cancelled));
    }
}
