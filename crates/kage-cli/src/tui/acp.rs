//! The TUI's ACP link, to one of three agents: a `kage rpc` child of
//! this binary, the user's shared host over its socket, or a private
//! host served inside this process. The default is the shared host,
//! started when it is not running; `--standalone`, a host of another
//! kage version, and platforms without the socket serve a private host
//! over an in-memory pipe instead, and `KAGE_LINK=acp` runs a child.
//!
//! A reader thread turns the connection's lines into [`Event`]s and
//! a writer thread drains [`Frame`]s onto it. A pump thread
//! owns the [`Store`]: it feeds the agent's frames in, sends what the
//! client produces, and fabricates the signals the wire cannot carry
//! as [`Envelope`]s for the App's engine channel, because the agent
//! echoes a prompt only to its other clients and reports the run's
//! shape only through this side's own bookkeeping. What needs
//! `&mut App` waits in a [`FeedState`] the App drains as its
//! [`kage_tui::AcpFeed`]. The child's stderr is captured to a short
//! tail rather than let loose on the raw terminal, and the tail rides
//! the notice when the child dies; the socket and the private pipe
//! have no stderr. The child is this same `kage` binary, so the TUI
//! and its engine share a build; [`spawn`] runs another program
//! instead, which the tests use. A session on the shared host outlives
//! the TUI: it and a running turn stay with the host until the host
//! goes idle. The child is killed when the transport drops, which
//! happens when the user quits; a socket or pipe merely hangs up.
//!
//! The plugins load in this process: the runtime the engine path would
//! build runs beside the pump, answers the agent's
//! `_kage/plugin/{tools,call,hook,event,drain}` reverse requests from
//! it, and serves the App's plugin surfaces (commands, keymap,
//! widgets) locally. The agent learns this at initialize through
//! `plugin_host` and opens sessions with `_meta.kage.plugins =
//! "client"`. The plugin requests run in order on a worker thread
//! and are answered from there, so the pump keeps serving the App and
//! the agent's frames while a Lua tool runs; `Esc` raises the
//! worker's cancel flag. A resumed or loaded session carries the same
//! `_meta.kage` a new one does, so its settings and the plugin
//! hosting survive the switch.
//!
//! Backend-specific actions are refused when the active session does not
//! support them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use kage_client::wire::{
    BlobContent, ClientCapabilities, ClientMeta, ContentBlock, EnvVariable,
    EnvironmentNotification, HttpHeader, Implementation, KageClientCapabilities, McpServer,
    McpServerHttp, McpServerStdio, NewSessionKage, NewSessionMeta, PermissionOptionKind,
    PluginCallRequest, PluginCallResult, PluginDrainQueue, PluginDrainRequest, PluginDrainResult,
    PluginEventRequest, PluginHookKind, PluginHookRequest, PluginPendingMessage, PluginPendingRole,
    PluginSessionOp, PluginToolRename, PluginToolSpec, PluginToolsRequest, PluginToolsResult,
    PluginsSource, PromptDelivery, SessionNotification, SessionOpt, SessionUpdate, SubagentState,
    TextContent, ToolCallStatus, UnconfiguredTools,
};
use kage_client::{Change, DialogAsk, Frame, PermissionDecision, RequestId, RpcError};
use kage_core::keymap::{Keymap, MappingData};
use kage_core::options::OptionValue;
use kage_core::protocol::{
    Delivery, Envelope, HostEvent, ImageAction, NoticeLevel, PermissionGrant, Question,
    QuestionOption, RunOutcome, SessionId, SessionState, SwarmMember,
};
use kage_core::{
    CancelFlag, LoopEvent, MediaSource, Message, MessageId, Modality, Role, ThinkingLevel,
    ToolCallId, ToolOutput,
};
use kage_plugin::events::KNOWN_EVENTS;
use kage_plugin::messages::PendingRole;
use kage_plugin::sessions::PendingSessionOp;
use kage_tui::command::PluginCommand;
use kage_tui::{AcpUpdate, SharedBuffer, Store};
use serde::Deserialize;
use serde_json::Value;

use super::entry::{Frontend, startup_config};
use super::*;

/// What the connection delivered.
#[derive(Debug)]
pub(crate) enum Event {
    /// A frame from the agent.
    Frame(Frame),
    /// The connection's read side ended: the agent is gone.
    Closed,
}

/// Which agent the TUI speaks ACP to. The shared host is the default;
/// the private host takes over where it cannot be used, and the child
/// stays for `KAGE_LINK=acp`.
pub(crate) enum Upstream {
    /// A `kage rpc` child of this same binary.
    Child,
    /// The user's shared host, over the socket a client connected to.
    #[cfg(unix)]
    Host(std::os::unix::net::UnixStream),
    /// A private host served inside this process.
    Private,
    /// The shared host unless asked or unable to use it, decided after
    /// onboarding had its turn, so a host started for a first run
    /// carries the credentials that run saved.
    Decide { standalone: bool },
}

/// Everything the threads and the handle share.
#[derive(Default)]
struct Shared {
    /// The writer thread's queue, absent once the agent is gone.
    writer: Mutex<Option<mpsc::Sender<Frame>>>,
    /// The child, so a drop can kill it. Absent on the socket and the
    /// private pipe, whose agent is a process that outlives the
    /// transport or a host in this same process.
    child: Mutex<Option<Child>>,
    /// The child's last stderr bytes, kept by the stderr thread.
    stderr: Mutex<Vec<u8>>,
    /// Shuts a socket down, which a reader blocked on it needs: its
    /// own handle keeps the connection open past the writer's drop.
    hangup: Mutex<Option<Hangup>>,
}

/// What ends a socket transport's blocked read.
type Hangup = Box<dyn FnOnce() + Send>;

/// The TUI's end of the ACP connection. Its drop kills a spawned
/// child and hangs up a socket or pipe, so it is passed by ownership,
/// never cloned.
pub(crate) struct Transport {
    shared: Arc<Shared>,
}

impl Transport {
    /// Spawns `kage rpc` beside this binary and starts its io
    /// threads.
    pub(crate) fn child(events: crossbeam_channel::Sender<Event>) -> Result<Transport, String> {
        let program = program()?;
        spawn(&program, &["rpc".to_owned()], events)
    }

    /// Connects to the shared host over the client's socket. The host
    /// serves one agent per connection, so this TUI's sessions are its
    /// own, and it runs their tools with the environment the pump
    /// announces in `_kage/environment`.
    #[cfg(unix)]
    pub(crate) fn host(
        stream: std::os::unix::net::UnixStream,
        events: crossbeam_channel::Sender<Event>,
    ) -> Result<Transport, String> {
        let reader = stream
            .try_clone()
            .map_err(|error| format!("cannot split the socket: {error}"))?;
        let hangup = shutdown_on_drop(&stream)
            .map_err(|error| format!("cannot split the socket: {error}"))?;
        let transport = Self::stream(BufReader::new(reader), stream, None, events)?;
        *transport.shared.hangup.lock().unwrap() = Some(hangup);
        Ok(transport)
    }

    /// Serves a private `rpc::Host` inside this process and connects
    /// to it over an in-memory pipe: the shape `--standalone` runs and
    /// the fallback where the shared host cannot be used. The host
    /// serves this TUI alone and is dropped with the transport.
    pub(crate) fn memory(
        model: Option<&str>,
        system: &str,
        yolo: bool,
        events: crossbeam_channel::Sender<Event>,
        sink: kage_plugin::SharedHostLog,
    ) -> Result<Transport, String> {
        let applied = crate::model_refresh::Applied::now();
        let refresh_sink = Arc::clone(&sink);
        let host = crate::rpc::host::Host::start_with_log(model, system, yolo, sink)?;
        let log: crate::serve::Log = Arc::new(move |line| {
            lock(&refresh_sink).log(kage_plugin::LogLevel::Warn, line);
        });
        crate::model_refresh::spawn_host(&host, Some(log), applied);
        let (client_read, client_write, host_read, host_write, hangup) =
            private_pair().map_err(|error| format!("cannot open the private pipe: {error}"))?;
        let spawned = thread::Builder::new()
            .name("kage-acp-private-host".to_owned())
            .spawn(move || {
                let _ = host.serve_local(host_read, host_write);
            });
        spawned.map_err(|error| format!("cannot start the private host: {error}"))?;
        let transport = Self::stream(BufReader::new(client_read), client_write, None, events)?;
        *transport.shared.hangup.lock().unwrap() = hangup;
        Ok(transport)
    }

    /// Starts the reader and writer threads on a connected byte
    /// transport. `child` rides the shared state so the transport's
    /// drop kills it.
    fn stream(
        reader: impl BufRead + Send + 'static,
        writer: impl Write + Send + 'static,
        child: Option<Child>,
        events: crossbeam_channel::Sender<Event>,
    ) -> Result<Transport, String> {
        let (queue, frames) = mpsc::channel::<Frame>();
        let shared = Arc::new(Shared {
            writer: Mutex::new(Some(queue)),
            child: Mutex::new(child),
            stderr: Mutex::new(Vec::new()),
            hangup: Mutex::new(None),
        });
        let transport = Transport {
            shared: Arc::clone(&shared),
        };
        let shared_for_writer = Arc::clone(&shared);
        let spawned = thread::Builder::new()
            .name("kage-acp-writer".to_owned())
            .spawn(move || {
                let mut writer = writer;
                for frame in frames {
                    let line = serde_json::to_string(&frame.to_value()).expect("frame serializes");
                    if writeln!(writer, "{line}").is_err() || writer.flush().is_err() {
                        // The agent is gone; senders learn at once.
                        *shared_for_writer.writer.lock().unwrap() = None;
                        break;
                    }
                }
            });
        spawned.map_err(|error| format!("cannot start the io threads: {error}"))?;
        let spawned = thread::Builder::new()
            .name("kage-acp-reader".to_owned())
            .spawn(move || {
                let mut reader = reader;
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) => {
                            while line.ends_with('\n') || line.ends_with('\r') {
                                line.pop();
                            }
                            let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
                                continue;
                            };
                            let Some(frame) = Frame::parse(&value) else {
                                continue;
                            };
                            if events.send(Event::Frame(frame)).is_err() {
                                break;
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                let _ = events.send(Event::Closed);
            });
        spawned.map_err(|error| format!("cannot start the io threads: {error}"))?;
        Ok(transport)
    }

    /// Queues `frame` for the agent. A frame the connection cannot
    /// take is dropped; [`Event::Closed`] is how the pump learns the
    /// agent is gone.
    pub(crate) fn send(&self, frame: Frame) {
        let writer = self.shared.writer.lock().unwrap().clone();
        if let Some(writer) = writer {
            let _ = writer.send(frame);
        }
    }

    /// The child's last stderr bytes, lossily decoded. Empty while the
    /// child said nothing on stderr; always empty on the socket and
    /// the private pipe, which have none.
    pub(crate) fn stderr_tail(&self) -> String {
        let tail = self.shared.stderr.lock().unwrap();
        String::from_utf8_lossy(&tail).into_owned()
    }
}

/// The four halves of the private host's in-memory pipe: the client
/// reads the first and writes the second, the host the other two, and
/// the hangup ends the client's blocked read where the pipe needs one.
/// A Unix stream pair on Unix, a channel pipe elsewhere.
type PrivateRead = Box<dyn BufRead + Send>;
type PrivateWrite = Box<dyn Write + Send>;
type PrivatePair = (
    PrivateRead,
    PrivateWrite,
    PrivateRead,
    PrivateWrite,
    Option<Hangup>,
);

/// Rebuilds local providers for model metadata lookups on the pump.
type ModelRebuild = Box<dyn Fn() -> Option<Arc<ProviderRegistry>> + Send>;
type MediaOpener = fn(&str, &[u8]) -> Result<PathBuf, String>;

/// The local providers used for model metadata, including plugin
/// registrations. Warnings go to `sink` so a background rebuild never
/// writes over the screen.
fn rebuilt_registry(
    plugins: Option<&PluginRuntime>,
    sink: &kage_plugin::SharedHostLog,
) -> Option<ProviderRegistry> {
    let mut registry = crate::build_provider_registry_with_log(sink).ok()?;
    if let Some(runtime) = plugins {
        crate::plugins::merge_plugin_providers(runtime, &mut registry);
    }
    Some(registry)
}

/// An event for the App's engine channel.
type AppEvent = kage_core::protocol::Event;

/// What the App has not heard of a child transcript yet, given what
/// `track` says it has: updates to the tool calls still open, then the
/// items past the last one handed over, in transcript order. The
/// streaming tail, the last item while it grows, goes as deltas.
fn child_events(items: &[kage_client::TranscriptItem], track: &mut ChildTrack) -> Vec<AppEvent> {
    let mut out = Vec::new();
    let open: Vec<usize> = track
        .tools
        .values()
        .filter(|tool| tool.phase != ToolSent::Ended)
        .map(|tool| tool.index)
        .collect();
    for index in open {
        if let Some(kage_client::TranscriptItem::ToolCall(call)) = items.get(index) {
            child_tool_events(index, call, &mut track.tools, &mut out);
        }
    }
    let streaming = match items.last() {
        Some(kage_client::TranscriptItem::Assistant { text }) if items.len() > track.committed => {
            Some((TailKind::Assistant, text.as_str()))
        }
        Some(kage_client::TranscriptItem::Thinking { text, .. })
            if items.len() > track.committed =>
        {
            Some((TailKind::Thinking, text.as_str()))
        }
        _ => None,
    }
    .map(|(kind, text)| (kind, text, items.len() - 1));
    let live = streaming.is_some_and(|(kind, _, index)| {
        track
            .tail
            .is_some_and(|(sent_kind, sent_index, _)| (sent_kind, sent_index) == (kind, index))
    });
    if track.tail.is_some() && !live {
        if let Some((_, index, _)) = track.tail.take() {
            track.committed = track.committed.max(index + 1);
        }
        out.push(message_end());
    }
    let end = streaming.map_or(items.len(), |(_, _, index)| index);
    if !live {
        for (index, item) in items.iter().enumerate().take(end).skip(track.committed) {
            match item {
                kage_client::TranscriptItem::ToolCall(call) => {
                    child_tool_events(index, call, &mut track.tools, &mut out);
                }
                item => commit_child_item(item, &mut out),
            }
        }
        track.committed = track.committed.max(end);
    }
    if let Some((kind, text, index)) = streaming {
        let sent = if live {
            track.tail.map_or(0, |(_, _, sent)| sent)
        } else {
            0
        };
        if text.len() > sent {
            let delta = text[sent..].to_owned();
            match kind {
                TailKind::Assistant => push(
                    &mut out,
                    LoopEvent::TextDelta {
                        id: MessageId::new(),
                        delta,
                    },
                ),
                TailKind::Thinking => push(
                    &mut out,
                    LoopEvent::ThinkingDelta {
                        id: MessageId::new(),
                        delta,
                    },
                ),
            }
        }
        track.tail = Some((kind, index, text.len()));
        track.committed = index;
    }
    out
}

/// Announces child tool call `call`, at transcript `index`, the
/// first time it is seen, and brings the App up to its name, input,
/// progress and phase. Updates merge into the call they name
/// wherever it sits, so an open call is looked at again each time.
fn child_tool_events(
    index: usize,
    call: &kage_client::ToolCallItem,
    tools: &mut BTreeMap<String, ChildTool>,
    out: &mut Vec<AppEvent>,
) {
    let id = ToolCallId::new(&call.tool_call_id);
    let name = call.name.as_ref().unwrap_or(&call.title);
    let input = call.input.clone().unwrap_or_else(|| serde_json::json!({}));
    let sent = tools.entry(call.tool_call_id.clone()).or_insert_with(|| {
        push(
            out,
            LoopEvent::ToolCallStart {
                id: id.clone(),
                name: name.clone(),
                input_partial: input.clone(),
            },
        );
        ChildTool {
            index,
            phase: ToolSent::Started,
            name: name.clone(),
            input: input.clone(),
            progress: String::new(),
        }
    });
    if sent.name != *name || sent.input != input {
        push(
            out,
            LoopEvent::ToolCallArgsDelta {
                id: id.clone(),
                name: name.clone(),
                input_partial: input.clone(),
            },
        );
        sent.name.clone_from(name);
        sent.input = input;
    }
    let text = call.text();
    match call.status {
        ToolCallStatus::InProgress if sent.phase != ToolSent::Ended => {
            if sent.phase == ToolSent::Started {
                push(out, LoopEvent::ToolExecutionStart { id: id.clone() });
                sent.phase = ToolSent::Executing;
            }
            if text != sent.progress {
                push(
                    out,
                    LoopEvent::ToolUpdate {
                        id,
                        update: kage_core::ToolUpdate {
                            content: text.clone(),
                            structured: None,
                        },
                    },
                );
                sent.progress = text;
            }
        }
        ToolCallStatus::Completed | ToolCallStatus::Failed if sent.phase != ToolSent::Ended => {
            push(
                out,
                LoopEvent::ToolCallEnd {
                    id,
                    output: ToolOutput {
                        is_error: call.status == ToolCallStatus::Failed,
                        text,
                        ..ToolOutput::default()
                    },
                },
            );
            sent.phase = ToolSent::Ended;
        }
        _ => {}
    }
}

/// Publishes one finished child transcript item whole.
fn commit_child_item(item: &kage_client::TranscriptItem, out: &mut Vec<AppEvent>) {
    match item {
        kage_client::TranscriptItem::User { content, .. } => {
            let message = Message::new(Role::User, content_of(content), None);
            push(
                out,
                LoopEvent::MessageAppended {
                    message: Arc::new(message),
                },
            );
        }
        kage_client::TranscriptItem::Assistant { text } => {
            push(
                out,
                LoopEvent::TextDelta {
                    id: MessageId::new(),
                    delta: text.clone(),
                },
            );
            out.push(message_end());
        }
        kage_client::TranscriptItem::Thinking { text, .. } => {
            push(
                out,
                LoopEvent::ThinkingDelta {
                    id: MessageId::new(),
                    delta: text.clone(),
                },
            );
            out.push(message_end());
        }
        kage_client::TranscriptItem::Media { mime, data } => {
            push(
                out,
                LoopEvent::Media {
                    id: MessageId::new(),
                    kind: media_kind(mime),
                    mime: mime.clone(),
                    data: data.clone(),
                },
            );
        }
        kage_client::TranscriptItem::Notice { tone, text } => {
            push(
                out,
                HostEvent::Notice {
                    level: notice_level(*tone),
                    text: text.clone(),
                    transient: false,
                },
            );
        }
        kage_client::TranscriptItem::Compaction {
            kept,
            summarized,
            summary,
            ..
        } => {
            push(
                out,
                LoopEvent::Compaction {
                    kept: usize::try_from(*kept).unwrap_or(0),
                    summarized: usize::try_from(summarized.unwrap_or(0)).unwrap_or(0),
                    summary: summary.clone().unwrap_or_default(),
                    before: 0,
                    estimate: 0,
                },
            );
        }
        // Tool calls went out in the phase walk; turn boundaries,
        // plans and decision records have no agent-buffer shape.
        kage_client::TranscriptItem::ToolCall(_)
        | kage_client::TranscriptItem::TurnEnd { .. }
        | kage_client::TranscriptItem::Plan { .. }
        | kage_client::TranscriptItem::Decision { .. } => {}
    }
}

/// The event that closes a child's streaming message.
fn message_end() -> AppEvent {
    LoopEvent::MessageEnd {
        id: MessageId::new(),
        usage: kage_core::TokenUsage::default(),
        stop_reason: kage_core::StopReason::EndTurn,
    }
    .into()
}

/// Adds `event` to the events a child transcript move produced.
fn push(out: &mut Vec<AppEvent>, event: impl Into<AppEvent>) {
    out.push(event.into());
}

/// Moves the App's requests onto a channel the pump can wait on next
/// to the agent's frames.
fn forward_requests(
    requests: mpsc::Receiver<RunRequest>,
) -> crossbeam_channel::Receiver<RunRequest> {
    let (tx, rx) = crossbeam_channel::unbounded();
    let _ = std::thread::Builder::new()
        .name("kage-acp-requests".to_owned())
        .spawn(move || {
            for request in requests {
                if tx.send(request).is_err() {
                    break;
                }
            }
        });
    rx
}

/// Moves the diagnostics startup wrote before any session existed from
/// `from` into `into`, the adopted session's transcript.
fn carry_startup_notes(from: &SharedBuffer, into: &SharedBuffer) {
    let blocks = lock(from).take();
    let mut into = lock(into);
    for block in blocks {
        if let kage_tui::Block::Custom { kind, text, folded } = block.as_ref() {
            into.push_custom(kind.clone(), text.clone(), *folded);
        }
    }
}

/// A hangup that stops reads on `stream`, so a reader blocked on a
/// clone of it returns end of file. Writes already queued still go
/// out: the writer thread closes its own end once its queue is empty.
#[cfg(unix)]
fn shutdown_on_drop(stream: &std::os::unix::net::UnixStream) -> std::io::Result<Hangup> {
    let handle = stream.try_clone()?;
    Ok(Box::new(move || {
        let _ = handle.shutdown(std::net::Shutdown::Read);
    }))
}

#[cfg(unix)]
fn private_pair() -> std::io::Result<PrivatePair> {
    use std::os::unix::net::UnixStream;
    let (client, host_end) = UnixStream::pair()?;
    let host_reader = host_end.try_clone()?;
    let client_reader = client.try_clone()?;
    let hangup = shutdown_on_drop(&client)?;
    Ok((
        Box::new(BufReader::new(client_reader)),
        Box::new(client),
        Box::new(BufReader::new(host_reader)),
        Box::new(host_end),
        Some(hangup),
    ))
}

#[cfg(not(unix))]
fn private_pair() -> std::io::Result<PrivatePair> {
    let (client_write, host_read) = super::pipe::channel_pair();
    let (host_write, client_read) = super::pipe::channel_pair();
    Ok((
        Box::new(BufReader::new(client_read)),
        Box::new(client_write),
        Box::new(BufReader::new(host_read)),
        Box::new(host_write),
        None,
    ))
}

impl Drop for Transport {
    fn drop(&mut self) {
        *self.shared.writer.lock().unwrap() = None;
        if let Some(hangup) = self.shared.hangup.lock().unwrap().take() {
            hangup();
        }
        if let Some(mut child) = self.shared.child.lock().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The program to run for `kage rpc`: this same binary, so the TUI
/// and its engine share a build. `KAGE_RPC_BIN` names another, which
/// tests use to stand in for the engine.
fn program() -> Result<PathBuf, String> {
    if let Some(named) = std::env::var_os("KAGE_RPC_BIN") {
        return Ok(PathBuf::from(named));
    }
    std::env::current_exe().map_err(|error| format!("cannot find this kage: {error}"))
}

/// Spawns `program args` with piped stdio and starts the reader and
/// writer threads. A thread that would not start leaves the transport
/// to drop, which kills the child.
fn spawn(
    program: &Path,
    args: &[String],
    events: crossbeam_channel::Sender<Event>,
) -> Result<Transport, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot spawn {}: {error}", program.display()))?;
    let stdin = child.stdin.take().expect("spawned with piped stdin");
    let stdout = child.stdout.take().expect("spawned with piped stdout");
    let stderr = child.stderr.take().expect("spawned with piped stderr");
    let transport = Transport::stream(BufReader::new(stdout), stdin, Some(child), events)?;
    let shared_for_stderr = Arc::clone(&transport.shared);
    let spawned = thread::Builder::new()
        .name("kage-acp-stderr".to_owned())
        .spawn(move || {
            let mut stderr = stderr;
            let mut chunk = [0u8; 512];
            while let Ok(read) = stderr.read(&mut chunk) {
                if read == 0 {
                    break;
                }
                let mut tail = shared_for_stderr.stderr.lock().unwrap();
                tail.extend_from_slice(&chunk[..read]);
                let excess = tail.len().saturating_sub(STDERR_TAIL);
                tail.drain(..excess);
            }
        });
    spawned.map_err(|error| format!("cannot start the io threads: {error}"))?;
    Ok(transport)
}

/// How long the pump waits with nothing arriving before it polls the
/// replies of open plugin dialogs again.
const TICK: Duration = Duration::from_millis(20);

/// Frames the pump absorbs in one pass before it serves the App's
/// requests and flushes, so a burst cannot starve them.
const FRAMES_PER_PASS: usize = 64;

/// Writes the runs the pump reports to the saved state, one at a time
/// and off the pump thread: the model the last run used (never an
/// external agent pick, which is no model), and the auth failures the
/// run outcomes clear or add. Ends with its queue.
fn start_run_recorder(runs: mpsc::Receiver<(String, RunOutcome)>) {
    let spawned = thread::Builder::new()
        .name("kage-acp-state".to_owned())
        .spawn(move || {
            for (model, outcome) in runs {
                if external_agent(&model).is_none() {
                    let _ = crate::state::record_last_model(&model);
                }
                let _ = crate::state::record_run_outcome(&model, &outcome);
            }
        });
    if let Err(error) = spawned {
        eprintln!("kage: cannot start the state thread: {error}");
    }
}

/// What the App sees once the agent is gone.
const DETACHED: &str = "the kage agent stopped; this TUI is detached";

/// The answer to a prompt or stop aimed at an agent whose session no
/// longer maps, such as one left open past its eviction.
const GONE_AGENT: &str = "that agent is gone";

/// The answer to a request for the session while none is open, as
/// after the first one failed to open.
const NO_SESSION: &str = "no session is open; start one with /new or resume one";

/// Whether `request` starts work a stop takes back while it waits for a
/// session to open.
fn cancellable(request: &RunRequest) -> bool {
    matches!(
        request,
        RunRequest::Submit { .. } | RunRequest::RunShell(_) | RunRequest::CompactNow
    )
}

/// Whether `request` goes to the open session, so cannot run without
/// one.
fn needs_session(request: &RunRequest) -> bool {
    match request {
        RunRequest::SwitchModel(model) => external_agent(model).is_none(),
        _ => matches!(
            request,
            RunRequest::Submit { .. }
                | RunRequest::Cancel { .. }
                | RunRequest::CycleThinkingLevel
                | RunRequest::SetThinkingLevel(_)
                | RunRequest::SetPermissionMode(_)
                | RunRequest::PlanMode { .. }
                | RunRequest::SwarmMode { .. }
                | RunRequest::SetGoal { .. }
                | RunRequest::CompactNow
                | RunRequest::ExportSession(_)
                | RunRequest::RunShell(_)
                | RunRequest::UndoSession
                | RunRequest::ListPrompts
                | RunRequest::SessionUsage
                | RunRequest::Rewind { .. }
                | RunRequest::ForkSession { .. }
                | RunRequest::RestartMcp(_)
                | RunRequest::CloneSession
                | RunRequest::Image { .. }
                | RunRequest::Media { .. }
        ),
    }
}

/// The most transcript items opening a session replays here. Older
/// items arrive in [`HISTORY_PAGE`] pages as the viewport reaches the
/// top.
const HISTORY_WINDOW: u32 = 256;

/// Transcript items per older-history page the TUI asks for.
const HISTORY_PAGE: u32 = 256;

/// How many runs may end before the TUI stops looking for a wire
/// session's file the host has not recorded where it expected.
const MIRROR_RECHECKS: u8 = 3;

/// How many stderr bytes the child's last words are kept in, for the
/// notice when it dies.
const STDERR_TAIL: usize = 2000;

/// What the pump holds back for the App's `&mut App` work, shared
/// through `kage_tui::AcpFeed`. Every field is a one-shot handover:
/// `take` empties it, so the App applies exactly what is waiting.
#[derive(Default)]
struct FeedState {
    commands: Mutex<Option<Vec<PluginCommand>>>,
    keymap: Mutex<Option<Keymap>>,
    buffer: Mutex<Option<SharedBuffer>>,
    status: Mutex<Option<Vec<(String, String)>>>,
    /// Wakes the App's event loop to take what was handed over.
    wake: Option<crossbeam_channel::Sender<()>>,
}

impl FeedState {
    fn send_commands(&self, commands: Vec<PluginCommand>) {
        *self.commands.lock().unwrap() = Some(commands);
        self.wake();
    }

    fn send_keymap(&self, keymap: Option<Keymap>) {
        *self.keymap.lock().unwrap() = keymap;
        self.wake();
    }

    fn send_buffer(&self, buffer: SharedBuffer) {
        *self.buffer.lock().unwrap() = Some(buffer);
        self.wake();
    }

    fn send_status(&self, status: Vec<(String, String)>) {
        *self.status.lock().unwrap() = Some(status);
        self.wake();
    }

    /// Wakes the App to repaint, as after the pump folded a transcript
    /// change into a buffer it draws.
    fn wake(&self) {
        if let Some(wake) = &self.wake {
            let _ = wake.try_send(());
        }
    }
}

impl kage_tui::AcpFeed for FeedState {
    fn take(&self) -> AcpUpdate {
        AcpUpdate {
            commands: self.commands.lock().unwrap().take(),
            keymap: self.keymap.lock().unwrap().take(),
            root_buffer: self.buffer.lock().unwrap().take(),
            status: self.status.lock().unwrap().take(),
        }
    }
}

/// The external ACP agent `model` selects, `acp:<name>`, or `None`
/// for an engine model. An `acp:` pick opens a persistent external
/// session through `_meta.kage.externalAgent`; the engine's `acp`
/// provider stays the one-shot path for `-p`.
fn external_agent(model: &str) -> Option<&str> {
    model.strip_prefix("acp:").filter(|name| !name.is_empty())
}

/// The thinking option value a requested level sends: an empty level
/// leaves the choice to the agent.
fn thinking_value(level: &str) -> &str {
    if level.is_empty() { "auto" } else { level }
}

/// The values a select option offers, comma separated, for a refusal
/// that lists them.
fn choice_values(option: &kage_acp::acp::SessionConfigOption) -> String {
    option
        .options
        .iter()
        .map(|choice| choice.value.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The `_meta.kage` the TUI asks of the session it opens: what this
/// process would have set up on the engine path, phrased for the
/// agent to apply instead. Only what the user actually set is sent.
/// `plugins` marks this process as the session's plugin host.
fn session_meta(
    options: &kage_plugin::SharedOptions,
    registry: &ProviderRegistry,
    model: &str,
    system: &str,
    yolo: bool,
    plugins: bool,
    no_record: bool,
) -> NewSessionMeta {
    let store = lock(options);
    // A fresh store pre-seeds every option with its default, so only
    // a value the user or the config actually set is sent: the host
    // keeps its own defaults otherwise.
    let set = |name: &str| {
        store
            .source(name)
            .is_some_and(|source| source != kage_core::options::OptionSource::Default)
    };
    let threshold = set("compaction_threshold")
        .then(|| store.get("compaction_threshold"))
        .flatten()
        .and_then(OptionValue::as_float);
    let reserve = set("compaction_reserve_tokens")
        .then(|| store.get("compaction_reserve_tokens"))
        .flatten()
        .and_then(OptionValue::as_int);
    let retries = set("max_provider_retries")
        .then(|| store.get("max_provider_retries"))
        .flatten()
        .and_then(OptionValue::as_int);
    let thinking = set("thinking_level")
        .then(|| store.get("thinking_level"))
        .flatten()
        .and_then(OptionValue::as_str)
        .and_then(ThinkingLevel::parse)
        .map(|level| level.as_str().to_owned());
    let opt = (threshold.is_some() || reserve.is_some() || retries.is_some() || thinking.is_some())
        .then_some(SessionOpt {
            compaction_threshold: threshold,
            compaction_reserve_tokens: reserve,
            max_provider_retries: retries,
            thinking_level: thinking,
        });
    NewSessionMeta {
        kage: Some(NewSessionKage {
            plugins: plugins.then_some(PluginsSource::Client),
            background: None,
            yolo,
            no_record,
            system_prompt: (!system.is_empty()).then(|| system.to_owned()),
            opt,
            max_output_tokens: crate::runtime_env::max_output_tokens_for(registry, model),
            external_agent: None,
            model: (!model.is_empty() && external_agent(model).is_none()).then(|| model.to_owned()),
        }),
    }
}

/// The wire form of the plugins' MCP servers, and a warning for each
/// server using a setting the wire cannot carry, `disabled_tools` or
/// OAuth, which the agent then runs without. A disabled server and one
/// with neither a command nor a URL, which the config validator
/// rejects, are left out.
fn wire_mcp_servers(
    registered: Vec<(String, kage_core::config::McpServer)>,
) -> (Vec<McpServer>, Vec<String>) {
    let mut servers = Vec::new();
    let mut warnings = Vec::new();
    for (name, server) in registered {
        if server.disabled {
            continue;
        }
        let lost = match (server.disabled_tools.is_empty(), server.oauth.is_some()) {
            (true, false) => None,
            (false, false) => Some("disabled_tools"),
            (true, true) => Some("oauth"),
            (false, true) => Some("disabled_tools and oauth"),
        };
        let wire = match (server.command, server.url) {
            (Some(command), _) => McpServer::Stdio(McpServerStdio {
                name: name.clone(),
                command,
                args: server.args,
                env: server
                    .env
                    .into_iter()
                    .map(|(name, value)| EnvVariable { name, value })
                    .collect(),
            }),
            (None, Some(url)) => McpServer::Http(McpServerHttp {
                name: name.clone(),
                url,
                headers: server
                    .headers
                    .into_iter()
                    .map(|(name, value)| HttpHeader { name, value })
                    .collect(),
            }),
            (None, None) => continue,
        };
        if let Some(lost) = lost {
            warnings.push(format!(
                "plugin MCP server `{name}` sets {lost}, which the ACP link cannot carry; \
                 the agent runs it without"
            ));
        }
        servers.push(wire);
    }
    (servers, warnings)
}

/// The external agent a recorded session file names in its header,
/// or `None` for a native session or one whose header does not read.
fn recorded_external_agent(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut line = String::new();
    let mut limited = BufReader::new(file).take(kage_session::MAX_ENTRY_BYTES.saturating_add(1));
    limited.read_line(&mut line).ok()?;
    if u64::try_from(line.len()).unwrap_or(u64::MAX) > kage_session::MAX_ENTRY_BYTES {
        return None;
    }
    match serde_json::from_str::<kage_session::SessionEntry>(line.trim()).ok()? {
        kage_session::SessionEntry::Header(header) => match header.backend {
            Some(kage_session::SessionBackend::ExternalAcp(external)) => Some(external.agent_name),
            None => None,
        },
        _ => None,
    }
}

/// The `session/prompt` params of a frame this client sent, for
/// watching its own prompts go by.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OutgoingPrompt {
    session_id: String,
    prompt: Vec<ContentBlock>,
}

/// The `_kage/plugin/*` surface of the session whose plugins this
/// process hosts: the local runtime answering for it. One surface per
/// connection, whatever session the agent names, like the engine
/// serves every session from one runtime.
#[derive(Clone)]
struct PluginSurface {
    runtime: Arc<PluginRuntime>,
    /// Where the runtime's tools execute.
    workdir: PathBuf,
    /// Raised when the connection ends, so no tool call runs on.
    cancel: CancelFlag,
    /// The flag the tool calls queued from now on run under, a child of
    /// `cancel`. `Esc` raises it and puts a fresh one in its place, so
    /// it stops the calls queued before it and no later one.
    turn: Arc<Mutex<CancelFlag>>,
}

/// The threads answering plugin reverse requests: tool calls, which a
/// Lua tool may hold for as long as it runs, apart from the snapshot,
/// hook, event and drain requests, so those never wait behind a call.
struct PluginWorkers {
    calls: mpsc::Sender<PluginJob>,
    rest: mpsc::Sender<PluginJob>,
}

/// One plugin reverse request waiting for a worker.
struct PluginJob {
    id: RequestId,
    method: String,
    params: Value,
    /// The flag a tool call runs under, taken when it was queued.
    turn: CancelFlag,
}

/// What the worker answers a [`PluginJob`] with.
type PluginAnswer = (RequestId, Result<Value, RpcError>);

impl PluginSurface {
    fn new(runtime: Arc<PluginRuntime>, workdir: PathBuf) -> Self {
        let cancel = CancelFlag::new();
        let turn = Arc::new(Mutex::new(cancel.child()));
        Self {
            runtime,
            workdir,
            cancel,
            turn,
        }
    }

    /// The flag a tool call queued now runs under.
    fn current_turn(&self) -> CancelFlag {
        lock(&self.turn).clone()
    }

    /// Stops the tool calls queued so far, running or waiting, and
    /// leaves later ones a fresh flag.
    fn cancel_turn(&self) {
        let mut turn = lock(&self.turn);
        turn.cancel();
        *turn = self.cancel.child();
    }

    /// Starts the threads that answer plugin requests, each in arrival
    /// order. They end with the returned queues.
    fn start_workers(
        &self,
        answers: &crossbeam_channel::Sender<PluginAnswer>,
    ) -> Result<PluginWorkers, String> {
        Ok(PluginWorkers {
            calls: self.start_worker("kage-acp-plugin-calls", answers.clone())?,
            rest: self.start_worker("kage-acp-plugins", answers.clone())?,
        })
    }

    fn start_worker(
        &self,
        name: &str,
        answers: crossbeam_channel::Sender<PluginAnswer>,
    ) -> Result<mpsc::Sender<PluginJob>, String> {
        let surface = self.clone();
        let (jobs, queue) = mpsc::channel::<PluginJob>();
        thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                for job in queue {
                    let answer = surface.answer(&job.method, &job.params, &job.turn);
                    if answers.send((job.id, answer)).is_err() {
                        break;
                    }
                }
            })
            .map_err(|error| format!("cannot start the plugin thread: {error}"))?;
        Ok(jobs)
    }

    /// Answer one reverse request. Unknown methods cannot reach here:
    /// the pump only routes the `_kage/plugin/` prefix.
    fn answer(&self, method: &str, params: &Value, turn: &CancelFlag) -> Result<Value, RpcError> {
        match method {
            crate::rpc::client_plugins::PLUGIN_TOOLS => self.tools(params),
            crate::rpc::client_plugins::PLUGIN_CALL => self.call(params, turn),
            crate::rpc::client_plugins::PLUGIN_HOOK => self.hook(params),
            crate::rpc::client_plugins::PLUGIN_EVENT => self.event(params),
            crate::rpc::client_plugins::PLUGIN_DRAIN => self.drain(params),
            other => Err(RpcError::method_not_found(other)),
        }
    }

    /// Runs `f` with the request session's invocation in effect, the
    /// way the engine scopes its dispatches, so work the handlers
    /// queue is tagged to the session that asked for it.
    fn in_session<R>(session_id: &str, f: impl FnOnce() -> R) -> Result<R, RpcError> {
        let session = ulid::Ulid::from_string(session_id)
            .map(kage_core::SessionId)
            .map_err(|e| RpcError::invalid_params(format!("plugin session: {e}")))?;
        Ok(kage_plugin::Invocation::session(session).scope(f))
    }

    /// Drains `take` inside the request session's scope when it names
    /// one, so only that session's queued work leaves. A session-less
    /// ask drains across every session, as the wire describes.
    fn drain_scoped<R>(session_id: Option<&str>, take: impl FnOnce() -> R) -> Result<R, RpcError> {
        match session_id {
            Some(id) => Self::in_session(id, take),
            None => Ok(take()),
        }
    }

    /// The registration snapshot the host takes once at session open:
    /// the tools, overrides and renames the runtime holds, the
    /// per-event handler counts that let it skip round trips, and the
    /// skill directories the plugins report for the session.
    fn tools(&self, params: &Value) -> Result<Value, RpcError> {
        let request = serde_json::from_value::<PluginToolsRequest>(params.clone())
            .map_err(|e| RpcError::invalid_params(format!("plugin tools: {e}")))?;
        let runtime = &*self.runtime;
        let discover = || kage_plugin::session_plugins::SessionPlugins::skill_dirs(runtime);
        let skills = Self::in_session(&request.session_id, discover).unwrap_or_else(|_| discover());
        let spec = |tool: &Arc<dyn kage_tools::Tool>| PluginToolSpec {
            name: tool.name().to_owned(),
            description: tool.description().to_owned(),
            schema: tool.schema(),
            risk: serde_json::to_value(tool.risk())
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned)),
            parallel: tool
                .execution_mode()
                .map(|mode| mode == kage_tools::ExecMode::Parallel),
        };
        let result = PluginToolsResult {
            tools: runtime.registered_tools().iter().map(spec).collect(),
            overrides: runtime
                .registered_tool_overrides()
                .iter()
                .map(spec)
                .collect(),
            renames: runtime
                .registered_renames()
                .into_iter()
                .map(|(from, to)| PluginToolRename { from, to })
                .collect(),
            handlers: KNOWN_EVENTS
                .iter()
                .filter_map(|(name, _, _)| {
                    let count = u32::try_from(runtime.handler_count(name)).ok()?;
                    (count > 0).then(|| (name.to_string(), count))
                })
                .collect(),
            skills: skills.iter().map(|dir| dir.display().to_string()).collect(),
        };
        serde_json::to_value(result).map_err(|e| plugin_internal(format!("plugin tools: {e}")))
    }

    /// Run one tool call on the runtime. A tool that reports failure
    /// answers `is_error`; one that throws or was cancelled fails the
    /// request, which the host turns into a failed tool call. An
    /// override wins the name, the way the engine's registry replaces
    /// tools by name.
    fn call(&self, params: &Value, turn: &CancelFlag) -> Result<Value, RpcError> {
        let request = serde_json::from_value::<PluginCallRequest>(params.clone())
            .map_err(|e| RpcError::invalid_params(format!("plugin call: {e}")))?;
        let runtime = &*self.runtime;
        let tool = runtime
            .registered_tool_overrides()
            .into_iter()
            .chain(runtime.registered_tools())
            .find(|tool| tool.name() == request.tool);
        let Some(tool) = tool else {
            return Err(plugin_internal(format!(
                "no plugin tool `{}`",
                request.tool
            )));
        };
        let cx = kage_tools::ToolContext::new(&self.workdir, turn);
        let output = Self::in_session(&request.session_id, || tool.execute(request.input, &cx))?
            .map_err(|e| plugin_internal(format!("plugin tool `{}`: {e}", request.tool)))?;
        let result = PluginCallResult {
            is_error: output.is_error,
            text: output.text,
            structured: output.structured,
        };
        serde_json::to_value(result).map_err(|e| plugin_internal(format!("plugin call: {e}")))
    }

    /// Run one synchronous hook. A transform's reply replaces the
    /// payload, a predicate's is the decision.
    fn hook(&self, params: &Value) -> Result<Value, RpcError> {
        let request = serde_json::from_value::<PluginHookRequest>(params.clone())
            .map_err(|e| RpcError::invalid_params(format!("plugin hook: {e}")))?;
        let runtime = &*self.runtime;
        match request.kind {
            PluginHookKind::Transform => Self::in_session(&request.session_id, || {
                runtime.dispatch_transform(&request.event, request.payload)
            })?
            .map_err(|e| plugin_internal(format!("{} transform: {e}", request.event))),
            PluginHookKind::Predicate => Self::in_session(&request.session_id, || {
                runtime.dispatch_predicate(&request.event, &request.payload)
            })?
            .map(Value::Bool)
            .map_err(|e| plugin_internal(format!("{} predicate: {e}", request.event))),
        }
    }

    /// Fire one event. The runtime queues notify events and logs
    /// handler trouble itself, so a notify failure still answers.
    fn event(&self, params: &Value) -> Result<Value, RpcError> {
        let request = serde_json::from_value::<PluginEventRequest>(params.clone())
            .map_err(|e| RpcError::invalid_params(format!("plugin event: {e}")))?;
        let runtime = &*self.runtime;
        let outcome = Self::in_session(&request.session_id, || {
            if request.notify {
                runtime.notify_event(&request.event, &request.payload)
            } else {
                runtime.dispatch_event(&request.event, &request.payload)
            }
        })?;
        outcome.map_err(|e| plugin_internal(format!("{} event: {e}", request.event)))?;
        Ok(Value::Null)
    }

    /// Hand over one queued queue of plugin work. Only the requested
    /// queue's field carries anything.
    fn drain(&self, params: &Value) -> Result<Value, RpcError> {
        let request = serde_json::from_value::<PluginDrainRequest>(params.clone())
            .map_err(|e| RpcError::invalid_params(format!("plugin drain: {e}")))?;
        let runtime = &*self.runtime;
        let result = match request.queue {
            PluginDrainQueue::McpRestarts => {
                Self::drain_scoped(request.session_id.as_deref(), || PluginDrainResult {
                    restarts: runtime.take_mcp_restarts(),
                    ..PluginDrainResult::default()
                })?
            }
            PluginDrainQueue::Messages => {
                Self::drain_scoped(request.session_id.as_deref(), || PluginDrainResult {
                    messages: runtime
                        .take_pending_messages()
                        .into_iter()
                        .map(|message| PluginPendingMessage {
                            text: message.text,
                            trigger_turn: message.trigger_turn,
                            deliver_as: match message.deliver_as {
                                PendingRole::User => PluginPendingRole::User,
                                PendingRole::Assistant => PluginPendingRole::Assistant,
                                PendingRole::System => PluginPendingRole::System,
                            },
                        })
                        .collect(),
                    ..PluginDrainResult::default()
                })?
            }
            PluginDrainQueue::SessionOps => PluginDrainResult {
                ops: runtime
                    .take_pending_session_ops()
                    .into_iter()
                    .map(plugin_session_op)
                    .collect(),
                ..PluginDrainResult::default()
            },
            PluginDrainQueue::SessionOpsFor => {
                let session = request
                    .session_id
                    .as_deref()
                    .map(ulid::Ulid::from_string)
                    .transpose()
                    .map_err(|e| RpcError::invalid_params(format!("plugin drain: {e}")))?;
                let Some(session) = session else {
                    return Err(RpcError::invalid_params(
                        "plugin drain: SessionOpsFor needs a session",
                    ));
                };
                PluginDrainResult {
                    ops: runtime
                        .take_pending_session_ops_for(kage_core::SessionId(session))
                        .into_iter()
                        .map(plugin_session_op)
                        .collect(),
                    ..PluginDrainResult::default()
                }
            }
        };
        serde_json::to_value(result).map_err(|e| plugin_internal(format!("plugin drain: {e}")))
    }
}

/// The internal-error answer for a well-formed plugin request the
/// runtime could not serve.
fn plugin_internal(message: impl std::fmt::Display) -> RpcError {
    RpcError::new(-32603, message.to_string())
}

/// The plugin form of one queued session write.
fn plugin_session_op(op: PendingSessionOp) -> PluginSessionOp {
    match op {
        PendingSessionOp::AppendCustom { kind, data } => {
            PluginSessionOp::AppendCustom { kind, data }
        }
        PendingSessionOp::SetLabel { anchor, text } => PluginSessionOp::SetLabel { anchor, text },
    }
}

/// The `_kage/environment` notification carrying this process's
/// environment, or `None` when it cannot be sent and the host keeps
/// its own, like the `kage rpc` relay does.
fn environment_frame() -> Option<Frame> {
    let notification = EnvironmentNotification {
        vars: crate::rpc::environment_vars(),
    };
    let Ok(params) = serde_json::to_value(&notification) else {
        eprintln!("kage: the environment cannot be serialized; tools use the shared host's");
        return None;
    };
    if params.to_string().len() > crate::rpc::MAX_ENVIRONMENT_BYTES {
        eprintln!("kage: the environment is too large to send; tools use the shared host's");
        return None;
    }
    Some(Frame::Notification {
        method: "_kage/environment".to_owned(),
        params,
    })
}

/// A recorded session being opened over the wire.
struct PendingOpen {
    id: String,
    request: u64,
    /// A resume the App started with: when it fails there is no
    /// session to fall back to, so the pump asks for a new one.
    bootstrap: bool,
}

/// How a prompt goes to a session with a run in flight.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sending {
    /// Joins the run at its next turn boundary.
    Steer,
    /// Runs once the run ends, after what is queued.
    Queue,
    /// Stops the run and runs next, ahead of what is queued.
    Now,
}

/// How many answered main-session prompts the pump keeps for a late
/// hand-back.
const ANSWERED_KEPT: usize = 8;

/// A mode switch of an external session the agent has not answered
/// yet, with the prompts held until it does.
struct ModeSwitch {
    /// The `session/set_config_option` request id.
    request: u64,
    /// The mode the switch asked for.
    value: String,
    /// Prompts sent while the switch was in flight. They run in the
    /// mode they were sent for, so they wait for the agent's answer.
    held: Vec<RunRequest>,
}

/// The pending request a frame answers.
#[derive(Clone, Copy)]
enum Answer {
    NewSession,
    Open,
    Clone,
}

/// How much of a child tool call the App has already heard of.
#[derive(Clone, Copy, PartialEq)]
enum ToolSent {
    /// Its `ToolCallStart` went out.
    Started,
    /// Its execution began, as `ToolExecutionStart`.
    Executing,
    /// Its result went out as `ToolCallEnd`.
    Ended,
}

/// The latest tool state delivered to a child view.
#[derive(Clone)]
struct ChildTool {
    /// Where the call sits in the child's transcript.
    index: usize,
    phase: ToolSent,
    name: String,
    input: Value,
    progress: String,
}

/// Which kind of child message is streaming into the App.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TailKind {
    /// Reply text, carried by `TextDelta`.
    Assistant,
    /// Reasoning text, carried by `ThinkingDelta`.
    Thinking,
}

/// What the pump has already told the App about one subagent session.
struct ChildTrack {
    /// The App session the child's envelopes ride.
    app: SessionId,
    /// The wire id of the session that announced this child.
    parent: String,
    /// Transcript items fully handed over. The streaming tail stays
    /// uncommitted until it stops being the last item.
    committed: usize,
    /// Tool phases, arguments and progress already delivered to the App.
    tools: BTreeMap<String, ChildTool>,
    /// The streaming tail: its kind, transcript index and the text
    /// length already sent. The item stays uncommitted while it is
    /// still the last one.
    tail: Option<(TailKind, usize, usize)>,
    /// Whether the child's run is in flight, for the run edges.
    running: bool,
    /// Whether the last announced run has already settled.
    ended: bool,
    /// Whether the client let go of the finished child's transcript
    /// items: a restart then shows its history from its file.
    pruned: bool,
}

/// The thread that turns the store's view of the wire into the App's
/// engine vocabulary: changes into
/// [`HostEvent`]s, its own prompts into user bubbles, and everything
/// the App asks into client calls. One connection, one pump.
#[expect(
    clippy::struct_excessive_bools,
    reason = "the flags answer unrelated questions: a session setting, \
              the bootstrap, the run edge and the lifecycle"
)]
struct Pump {
    store: Store,
    transport: Transport,
    frames: crossbeam_channel::Receiver<Event>,
    events: mpsc::Sender<Envelope>,
    requests: crossbeam_channel::Receiver<RunRequest>,
    dialog_tx: mpsc::Sender<PluginDialog>,
    /// Dialogs the App is showing, by wire request id, with the
    /// channel its answer lands on.
    dialogs: Vec<(RequestId, mpsc::Receiver<Option<Value>>)>,
    feed: Arc<FeedState>,
    /// The mirror the run loop and the App read, pointed at the wire
    /// session's file as sessions are adopted.
    mirror: Arc<Mutex<Mirror>>,
    /// The session id the main view's envelopes name: the wire
    /// session's id once one is adopted, so the App's status line and
    /// session picker name the real session.
    app_session: SessionId,
    /// [`Self::app_session`], shared with publishers outside the pump
    /// such as the plugin log.
    main_view: Arc<Mutex<SessionId>>,
    /// The wire id of the session the App is on.
    wire: String,
    /// What the App asked while a session was opening, the first or
    /// one a switch asked for, in order, run once it adopts. The
    /// composer is usable meanwhile, and a request then would otherwise
    /// name an empty wire, or the session being left, or run without
    /// the settings asked before it.
    unadopted: Vec<RunRequest>,
    /// The recorded session being opened. Its answer adopts it; a
    /// failed answer leaves the current session as it was.
    pending_open: Option<PendingOpen>,
    /// The request id of the `session/new` in flight, whose answer's
    /// session adopts.
    pending_new: Option<u64>,
    pending_clone: Option<u64>,
    cwd: String,
    /// The model the session runs, as the config option carries it.
    model: String,
    warned_model: Option<String>,
    /// The option store the session settings are read from at each
    /// session's opening, so a `:set` since startup reaches the next
    /// session too.
    options: kage_plugin::SharedOptions,
    /// The provider registry, for the model's output token cap.
    registry: Arc<ProviderRegistry>,
    /// The plugins this process hosts for the wire session, answering
    /// the agent's `_kage/plugin/*` reverse requests. `None` leaves
    /// plugin loading to the agent.
    plugins: Option<PluginSurface>,
    /// Where plugin reverse requests queue for the worker.
    plugin_jobs: Option<PluginWorkers>,
    /// The worker's answers, to send on the wire.
    plugin_answers: crossbeam_channel::Receiver<PluginAnswer>,
    plugin_answers_tx: crossbeam_channel::Sender<PluginAnswer>,
    /// The thread running this TUI's plugin commands and key mappings,
    /// started on first use.
    command_jobs: Option<crossbeam_channel::Sender<CommandJob>>,
    /// What those commands and plugin reloads report, to act on here.
    command_notices: crossbeam_channel::Receiver<CommandNote>,
    command_notices_tx: crossbeam_channel::Sender<CommandNote>,
    /// Where a plugin reload reads the plugins from.
    plugins_dir: Option<PathBuf>,
    /// Where a plugin reload hands the App the new commands, widgets
    /// and completions.
    plugin_refresh: mpsc::Sender<PluginRefresh>,
    /// Where finished runs go to be written to the saved state, off
    /// this thread.
    recorder: mpsc::Sender<(String, RunOutcome)>,
    /// Sent prompts and their owning sessions, so failures can settle
    /// the main run or return a rejected child submission to its draft.
    prompts: HashMap<RequestId, (String, Vec<ContentBlock>)>,
    /// Older-history requests in flight, by request id, so a failure
    /// releases the session's load claim without a notice.
    history_requests: HashMap<u64, String>,
    /// The usage report request in flight. Its failure goes unshown:
    /// the App already shows what it knows without the report.
    usage_request: Option<u64>,
    /// The main session's latest answered prompts, newest last: a steer
    /// a stop hands back can arrive after its own answer.
    answered: Vec<(String, Vec<ContentBlock>)>,
    /// Prompts sent to the main session while it ran, oldest first,
    /// whose bubbles wait for the run to take them: the next turn
    /// start, where steering joins, or the prompt's answer. A
    /// withdrawn or failed one never shows.
    held: Vec<RequestId>,
    recalls: HashMap<u64, RequestId>,
    /// Whether the main session was in a turn when last seen, so a turn
    /// start is noticed once.
    in_turn: bool,
    /// The error that ended the run being settled.
    run_error: Option<String>,
    /// The run-wide session settings that do not come from options.
    yolo: bool,
    /// Whether the sessions this connection opens are left unrecorded.
    no_record: bool,
    /// Whether the agent serves sessions for this connection without
    /// this process's environment, so the pump announces it in
    /// `_kage/environment` and their tools run with the terminal's
    /// `PATH` and variables. The shared host does; a child inherits
    /// this process's environment and the private host is this
    /// process.
    environment: bool,
    system_prompt: String,
    seq: u64,
    /// Whether the wire session's run is in flight, for the
    /// run-started and run-ended edges.
    running: bool,
    /// The buffer the App was last handed for the wire session. A
    /// reset on the store side (a replaced session) swaps the object,
    /// which is when the App must be handed the new one.
    handed: Option<SharedBuffer>,
    /// The model a session opening for a model pick takes once it is
    /// adopted; until then the session on screen keeps its own.
    pending_model: Option<String>,
    /// Rebuilds local providers for output-token-cap lookups after reload.
    rebuild_models: ModelRebuild,
    model_updates: mpsc::Sender<Vec<kage_tui::PickItem>>,
    external_choices: Vec<kage_tui::PickItem>,
    /// What startup wrote before any session existed: config, plugin
    /// and state errors. Carried into the first adopted session.
    startup_notes: Option<SharedBuffer>,
    /// The keymap data last offered to the App, so a snapshot that
    /// moved for other reasons does not clear a half-typed chord.
    last_keymap: Option<Vec<MappingData>>,
    /// Ask ids the App has been shown, by wire id. An ask that leaves
    /// the state closes its card.
    forwarded: HashSet<RequestId>,
    /// Dialog ids the App has been shown.
    dialog_shown: HashSet<RequestId>,
    /// App-facing ask id to wire ask id and the wire session that
    /// asked, for the answers.
    ask_ids: BTreeMap<u64, (String, RequestId)>,
    next_ask: u64,
    /// Subagent sessions the agent announced, by wire id, with what
    /// the App has already been told about each.
    children: HashMap<String, ChildTrack>,
    /// Wire ids of the sessions an external ACP agent owns, with the
    /// agent's configured name. The client marks sessions it creates
    /// itself; this map also covers the ones a recorded file names,
    /// which the wire list never describes to this connection.
    external: HashMap<String, String>,
    /// App child session id to the wire id the child's transcript is
    /// recorded under, shared with the App's agent loader: the App
    /// only knows its own minted ids, the files use the wire's.
    child_files: Arc<Mutex<HashMap<SessionId, String>>>,
    /// Where an export writes once the agent answers.
    pending_export: Option<PathBuf>,
    pending_media: HashMap<u64, (ImageAction, Option<String>)>,
    /// Background requests whose failures are notifications, not turn output.
    operational_requests: HashSet<u64>,
    media_opener: MediaOpener,
    /// Update kinds this build cannot show, warned of once each.
    unknown: HashSet<String>,
    /// Dropped MCP server settings, warned of once each.
    mcp_warnings: HashSet<String>,
    /// The mode the wire session was in before it entered plan mode,
    /// so `/plan off` restores it. Cleared once the agent reports a
    /// mode other than plan.
    pre_plan_mode: Option<String>,
    /// The mode value last seen for the wire session, for the
    /// plan-mode edges.
    last_mode: Option<String>,
    /// The external mode switch in flight, if any.
    mode_switch: Option<ModeSwitch>,
    /// How often the mirror of the wire session was looked for again after
    /// a run, up to [`MIRROR_RECHECKS`]: a session the host never records
    /// would otherwise rescan after every run.
    mirror_rechecks: u8,
    /// The user shell commands running in each session, which keep it
    /// working: a cancel stops them. A session that opens hears its
    /// running commands again, so its list starts over then.
    shells: HashMap<String, Vec<String>>,
    /// The latest MCP catalog the host sent for each session, so the
    /// App gets the adopted session's servers even when the catalog
    /// arrived while it was opening.
    mcp_catalogs: HashMap<String, Vec<kage_core::protocol::McpServerInfo>>,
    closed: bool,
}

impl Pump {
    /// Serves the connection until the App quits.
    fn serve(mut self) {
        while self.pass() {}
    }

    /// Absorbs a frame from the agent. `None`, the reader's `Closed` or
    /// its dropped channel, closes the connection.
    fn take_frame(&mut self, event: Option<Event>) {
        match event {
            Some(Event::Frame(frame)) => self.absorb(frame),
            Some(Event::Closed) | None => self.close(),
        }
    }

    /// One turn of the loop: waits up to a tick for whichever comes
    /// first, a frame from the agent (until it is gone), a request from
    /// the App or a plugin answer, then handles everything else already
    /// queued. The tick bounds the wait only for plugin dialogs, which
    /// are polled. `false` once the App is gone, which ends the child
    /// with the transport.
    fn pass(&mut self) -> bool {
        let frames = if self.closed {
            crossbeam_channel::never()
        } else {
            self.frames.clone()
        };
        let requests = self.requests.clone();
        let answers = self.plugin_answers.clone();
        let command_notices = self.command_notices.clone();
        crossbeam_channel::select_biased! {
            recv(frames) -> event => self.take_frame(event.ok()),
            recv(requests) -> request => match request {
                Ok(request) => self.handle(request),
                Err(_) => return false,
            },
            recv(answers) -> answer => {
                if let Ok(answer) = answer {
                    self.send_plugin_answer(answer);
                }
            },
            recv(command_notices) -> note => {
                if let Ok(note) = note {
                    self.command_note(note);
                }
            },
            default(TICK) => {}
        }
        for _ in 0..FRAMES_PER_PASS {
            if self.closed {
                break;
            }
            match frames.try_recv() {
                Ok(event) => self.take_frame(Some(event)),
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => self.take_frame(None),
            }
        }
        loop {
            match requests.try_recv() {
                Ok(request) => self.handle(request),
                Err(crossbeam_channel::TryRecvError::Disconnected) => return false,
                Err(crossbeam_channel::TryRecvError::Empty) => break,
            }
        }
        while let Ok(answer) = answers.try_recv() {
            self.send_plugin_answer(answer);
        }
        while let Ok(note) = command_notices.try_recv() {
            self.command_note(note);
        }
        self.poll_dialogs();
        self.flush();
        true
    }

    fn command_note(&mut self, note: CommandNote) {
        match note {
            CommandNote::Notice(level, text) => self.conversation_notice(level, text),
            CommandNote::Notification(level, text) => self.toast(level, text),
            CommandNote::Reloaded => self.plugins_reloaded(),
        }
    }

    /// Asks the agent to read the session's plugin registrations again
    /// after this TUI reloaded the plugins it hosts, so the session's
    /// next run uses their tools. An external agent's session hosts no
    /// plugins of this TUI.
    fn plugins_reloaded(&mut self) {
        self.refresh_providers();
        if self.wire.is_empty() || self.external.contains_key(&self.wire) {
            return;
        }
        let wire = self.wire.clone();
        let request = self.store.client().plugins_resync(&wire);
        self.operational_requests.insert(request);
    }

    fn send_plugin_answer(&mut self, (id, answer): PluginAnswer) {
        match answer {
            Ok(result) => self.store.client().reply(id, result),
            Err(error) => self.store.client().fail(id, error),
        }
    }

    /// Starts answering the plugin reverse requests from `surface`.
    fn host_plugins(&mut self, surface: PluginSurface) -> Result<(), String> {
        self.plugin_jobs = Some(surface.start_workers(&self.plugin_answers_tx)?);
        self.plugins = Some(surface);
        Ok(())
    }

    /// Hands a plugin reverse request in `frame` to its worker when this
    /// TUI hosts the plugins: tool calls to their own, the rest to the
    /// other. Whether `frame` was one.
    fn route_plugin_request(&mut self, frame: &Frame) -> bool {
        let Frame::Request { id, method, params } = frame else {
            return false;
        };
        let (Some(workers), Some(surface)) = (&self.plugin_jobs, &self.plugins) else {
            return false;
        };
        if !method.starts_with("_kage/plugin/") {
            return false;
        }
        let job = PluginJob {
            id: id.clone(),
            method: method.clone(),
            params: params.clone(),
            turn: surface.current_turn(),
        };
        let queue = if method == crate::rpc::client_plugins::PLUGIN_CALL {
            &workers.calls
        } else {
            &workers.rest
        };
        if queue.send(job).is_err() {
            self.store
                .client()
                .fail(id.clone(), plugin_internal("the plugin thread stopped"));
        }
        true
    }

    /// Settles the prompt `frame` answers, if it answers one, and
    /// returns a failed one's session, content, error and whether it
    /// was a steer.
    fn prompt_answered(
        &mut self,
        frame: &Frame,
    ) -> Option<(String, Vec<ContentBlock>, String, bool)> {
        match frame {
            Frame::Failure { id, error } => {
                let steered = self.held.contains(id);
                self.held.retain(|held| held != id);
                self.prompts
                    .remove(id)
                    .map(|(wire, blocks)| (wire, blocks, error.message.clone(), steered))
            }
            Frame::Success { id, .. } => {
                if let Some(answered) = self.prompts.remove(id)
                    && answered.0 == self.wire
                {
                    if let Some(at) = self.held.iter().position(|held| held == id) {
                        self.held.remove(at);
                        self.show_prompt(&answered.1);
                    } else {
                        self.in_turn = false;
                    }
                    self.answered.push(answered);
                    if self.answered.len() > ANSWERED_KEPT {
                        self.answered.remove(0);
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Feeds one frame in. The plugin reverse requests never touch the
    /// store: the worker answers them, because the client would
    /// otherwise fail them as methods it does not know. Hosting
    /// nothing leaves them to the store, which fails them the same way.
    /// A failed prompt is reported once: by the run it ends, or by
    /// handing the prompt back, not again as a failed request.
    fn absorb(&mut self, frame: Frame) {
        if let Frame::Success {
            id: RequestId::Number(id),
            ..
        } = &frame
        {
            self.operational_requests.remove(id);
        }
        if self.route_plugin_request(&frame) {
            return;
        }
        self.withdrawn_child_prompt(&frame);
        let answer = self.answer_of(&frame);
        let switched = matches!(
            (&frame, &self.mode_switch),
            (
                Frame::Success { id: RequestId::Number(id), .. }
                    | Frame::Failure { id: RequestId::Number(id), .. },
                Some(switch),
            ) if *id == switch.request
        );
        let failed_prompt = self.prompt_answered(&frame);
        let replaced = match &frame {
            Frame::Notification { method, params }
                if method == "session/update"
                    && params["update"]["sessionUpdate"] == "_kage/session_replaced" =>
            {
                params["sessionId"].as_str().map(str::to_owned)
            }
            _ => None,
        };
        let shell = shell_update(&frame);
        let catalog = mcp_servers_update(&frame);
        let finished_call = finished_tool_call(&frame).is_some_and(|wire| wire == self.wire);
        let compaction = compaction_update(&frame).filter(|(wire, _)| *wire == self.wire);
        let reported = failed_prompt
            .as_ref()
            .is_some_and(|(wire, ..)| *wire == self.wire || self.app_of(wire).is_some());
        let changes: Vec<Change> = self
            .store
            .absorb(frame)
            .into_iter()
            .filter(|change| !(reported && matches!(change, Change::Failed { .. })))
            .collect();
        if finished_call {
            self.annotate_edits();
        }
        if let Some((_, update)) = compaction {
            self.compaction_moved(&update);
        }
        if let Some((wire, servers)) = catalog {
            self.mcp_catalog(wire, servers);
        }
        if let Some(wire) = replaced {
            self.reset_child_transcript(&wire, Vec::new());
        }
        if let Some((wire, update)) = shell {
            self.track_shell(&wire, &update);
        }
        if let Some((wire, _, message, false)) = &failed_prompt
            && *wire == self.wire
        {
            self.run_error = Some(message.clone());
        }
        match answer {
            Some(answer) => self.settle(answer, changes),
            None => {
                for change in changes {
                    self.react(change);
                }
            }
        }
        if switched {
            self.finish_mode_switch();
        }
        if let Some((wire, blocks, message, steered)) = failed_prompt {
            if wire == self.wire && steered {
                self.return_prompt(self.app_session, content_of(&blocks), false, message);
            } else if wire == self.wire {
                if self.running {
                    self.end_run();
                }
                self.session_moved(&wire);
                self.run_error = None;
            } else if let Some(app) = self.app_of(&wire) {
                self.return_prompt(app, content_of(&blocks), false, message);
            }
        }
    }

    /// Returns live steering a run ended without consuming: a child's,
    /// or one this TUI sent to the main session before a stop.
    fn withdrawn_child_prompt(&mut self, frame: &Frame) {
        let Frame::Notification { method, params } = frame else {
            return;
        };
        if method != "session/update"
            || params["update"]["sessionUpdate"] != "_kage/prompt_withdrawn"
        {
            return;
        }
        let Ok(SessionNotification {
            session_id,
            update: SessionUpdate::PromptWithdrawn(prompt),
        }) = serde_json::from_value::<SessionNotification>(params.clone())
        else {
            return;
        };
        let content = content_of(&prompt.content);
        if session_id == self.wire {
            // Every client attached hears it; only the one that sent the
            // prompt takes it back. Its bubble already shows, so a word
            // says it never reached the agent.
            let ours = |(wire, blocks): &(String, Vec<ContentBlock>)| {
                wire == &session_id && content_of(blocks) == content
            };
            let pending = self
                .prompts
                .iter()
                .find(|(_, sent)| ours(sent))
                .map(|(id, _)| id.clone());
            if let Some(id) = pending {
                self.prompts.remove(&id);
                self.held.retain(|held| held != &id);
            } else if let Some(at) = self.answered.iter().rposition(ours) {
                self.answered.remove(at);
            } else {
                return;
            }
            self.publish(HostEvent::PromptWithdrawn {
                delivery: Delivery::Steer,
                content: Some(content),
            });
            self.notice(
                NoticeLevel::Info,
                "a prompt the run never reached is back in the editor".to_owned(),
            );
            return;
        }
        let Some(track) = self.children.get(&session_id) else {
            return;
        };
        let app = track.app;
        self.prompts
            .retain(|_, (wire, blocks)| wire != &session_id || content_of(blocks) != content);
        self.publish_on(
            app,
            HostEvent::PromptWithdrawn {
                delivery: match prompt.delivery {
                    PromptDelivery::Steer => Delivery::Steer,
                    PromptDelivery::Queue => Delivery::Queue,
                    PromptDelivery::Interrupt => Delivery::Interrupt,
                },
                content: Some(content),
            },
        );
    }

    /// Which pending session request `frame` answers, if any.
    fn answer_of(&self, frame: &Frame) -> Option<Answer> {
        let (Frame::Success { id, .. } | Frame::Failure { id, .. }) = frame else {
            return None;
        };
        let RequestId::Number(request) = id else {
            return None;
        };
        if self.pending_clone == Some(*request) {
            return Some(Answer::Clone);
        }
        if self.pending_new == Some(*request) {
            return Some(Answer::NewSession);
        }
        self.pending_open
            .as_ref()
            .is_some_and(|open| open.request == *request)
            .then_some(Answer::Open)
    }

    /// Reacts to the changes of the answer to a pending session
    /// request. A session that answered adopts the wire; a failed
    /// request clears its pending state and leaves the session the
    /// App is on as it was, with the failure shown. The client's
    /// restore of a failed load reports a session change that must
    /// not adopt.
    fn settle(&mut self, answer: Answer, changes: Vec<Change>) {
        let failed = changes
            .iter()
            .any(|change| matches!(change, Change::Failed { .. }));
        let adopted = match answer {
            Answer::Clone => {
                self.pending_clone = None;
                if !failed
                    && let Some(to) = changes.iter().find_map(|change| match change {
                        Change::Forked { from, to } if from == &self.wire => Some(to),
                        _ => None,
                    })
                {
                    self.open_recorded(Path::new(&format!("{to}.jsonl")));
                }
                None
            }
            Answer::NewSession => {
                self.pending_new = None;
                changes.iter().find_map(|change| match change {
                    Change::Session { id } if !failed => Some((id.clone(), true)),
                    _ => None,
                })
            }
            Answer::Open => {
                let open = self.pending_open.take().expect("an open answered");
                if failed && open.bootstrap {
                    // The startup resume never opened: the wire names
                    // a session the agent does not know. Fall back to
                    // a new one off an empty wire, so its adoption
                    // does not close the phantom.
                    self.wire.clear();
                    self.request_new_session();
                    None
                } else {
                    (!failed).then_some((open.id, false))
                }
            }
        };
        for change in changes {
            if !matches!(change, Change::Session { .. }) {
                self.react(change);
            }
        }
        if let Some((id, new)) = adopted {
            self.adopt(&id, new);
        } else if self.pending_new.is_none() && self.pending_open.is_none() {
            self.pending_model = None;
            self.publish(HostEvent::OpenFailed);
            // No session opened and none is on its way, the first or the
            // one a switch asked for: the work held for it goes back to
            // the composer. A switch that failed leaves its session on
            // screen, where the rest, a model pick or a resume, runs as
            // asked; with no session at all it is dropped with a word.
            let held = std::mem::take(&mut self.unadopted);
            if !self.wire.is_empty() {
                let (work, rest): (Vec<_>, Vec<_>) = held.into_iter().partition(cancellable);
                for request in &work {
                    let what = match request {
                        RunRequest::RunShell(command) => format!("!{command}"),
                        RunRequest::CompactNow => "/compact".to_owned(),
                        _ => continue,
                    };
                    self.notice(
                        NoticeLevel::Warning,
                        format!("the session did not open; {what} did not run"),
                    );
                }
                self.return_held(work, "the session did not open; the prompt was not sent");
                for request in rest {
                    self.handle(request);
                }
                return;
            }
            let settings = held
                .iter()
                .filter(|request| !matches!(request, RunRequest::Submit { .. }))
                .count();
            self.return_held(held, "no session opened; the prompt was not sent");
            if settings > 0 {
                self.notice(
                    NoticeLevel::Warning,
                    format!(
                        "no session opened; {settings} earlier request{} did not run",
                        if settings == 1 { "" } else { "s" }
                    ),
                );
            }
        }
    }

    /// Opens the connection before the App starts: handshake, session
    /// and, when the agent hosts the plugins, their UI, with the frames
    /// these produce sent at once. A TUI hosting the plugins serves
    /// their UI itself, so the agent never loads them a second time.
    /// Resuming replays on a fresh buffer; otherwise the new session's
    /// answer lands while the App runs and adopts the wire then.
    fn bootstrap(&mut self, resume: Option<&Path>) {
        if self.environment
            && let Some(frame) = environment_frame()
        {
            self.transport.send(frame);
        }
        let capabilities = ClientCapabilities {
            meta: Some(ClientMeta {
                kage: Some(KageClientCapabilities {
                    services: None,
                    display: None,
                    // Built-in tools run without asking, like the
                    // engine path of a default configuration.
                    unconfigured_tools: Some(UnconfiguredTools::Allow),
                    plugin_host: self.plugins.is_some(),
                    attempt_output: true,
                    // Opening a long session replays its latest items
                    // only, about what the buffer keeps.
                    history_window: Some(HISTORY_WINDOW),
                }),
            }),
            // Subagents announce on their parent and stream on their
            // own sessions; an agent without them flattens the tree
            // into the parent transcript, as before.
            subagents: Some(serde_json::json!({})),
            ..ClientCapabilities::default()
        };
        let info = Implementation {
            name: "kage".to_owned(),
            title: Some("TUI".to_owned()),
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        };
        self.store.client().initialize(capabilities, Some(info));
        self.store.client().models_list();
        if let Some(id) = resume.and_then(|path| path.file_stem()?.to_str().map(str::to_owned)) {
            self.wire.clone_from(&id);
            let fresh = self.store.reset_session(&id);
            self.shells.remove(&id);
            self.handed = Some(Arc::clone(&fresh));
            self.feed.send_buffer(fresh);
            self.note_session_file();
            let meta = self.load_meta();
            let servers = self.recorded_servers(&id, resume.expect("a recorded session"));
            let (request, _) =
                self.store
                    .client()
                    .load_session(&id, &self.cwd, &servers, Some(meta));
            self.pending_open = Some(PendingOpen {
                id,
                request,
                bootstrap: true,
            });
        } else {
            self.request_new_session();
        }
        if self.plugins.is_none() {
            self.store.client().ui_attach(&self.cwd, None);
        }
        self.flush();
    }

    /// Asks the agent for a new session, whose answer adopts the wire.
    /// An `acp:<name>` model opens a persistent external session on the
    /// configured agent instead of an engine session.
    /// Opens a new session on `model`, which becomes the model in use
    /// only once that session is adopted, so a failed open leaves the
    /// session on screen and its model as they were.
    fn open_on(&mut self, model: String) {
        self.stop_for_switch();
        let kept = std::mem::replace(&mut self.model, model);
        self.request_new_session();
        self.pending_model = Some(std::mem::replace(&mut self.model, kept));
    }

    /// Stops the run of the session the App is leaving as soon as the
    /// switch is asked for, so it does not stream on while the next
    /// session opens.
    fn stop_for_switch(&mut self) {
        if self.running && !self.wire.is_empty() {
            self.store.client().cancel(&self.wire);
        }
    }

    fn request_new_session(&mut self) {
        if let Some(agent) = external_agent(&self.model).map(str::to_owned) {
            self.request_external_session(&agent);
            return;
        }
        let meta = self.session_meta();
        let servers = self.mcp_servers();
        let request = self
            .store
            .client()
            .new_session(&self.cwd, &servers, Some(meta));
        self.pending_new = Some(request);
    }

    /// Opens a persistent session on the configured external ACP agent
    /// `name`: the host spawns it once and the conversation survives
    /// turns, unlike the one-shot `acp` provider path. No MCP servers
    /// ride along: external sessions refuse them.
    fn request_external_session(&mut self, name: &str) {
        let request = self
            .store
            .client()
            .new_session_with_external_agent(&self.cwd, &[], name);
        self.pending_new = Some(request);
    }

    /// The external ACP agent owning wire session `id`, when known:
    /// the client marks the sessions it created and the directory
    /// lists, and [`Self::external`] covers the ones a recorded file
    /// named before the wire ever described them.
    fn external_agent_of(&self, id: &str) -> Option<String> {
        if let Some(agent) = self.external.get(id) {
            return Some(agent.clone());
        }
        self.store
            .state()
            .session(id)
            .and_then(|session| session.external_agent.clone())
    }

    /// The agent owning the session on screen, when it is external.
    fn external(&self) -> Option<String> {
        self.external_agent_of(&self.wire)
    }

    /// Reports and returns `true` when the session on screen belongs
    /// to an external ACP agent, whose own agent manages models, modes,
    /// history and files: kage cannot change them here.
    fn refuse_external(&mut self) -> bool {
        let Some(agent) = self.external() else {
            return false;
        };
        self.notice(
            NoticeLevel::Warning,
            format!(
                "{agent} is an external agent session. Its agent manages models, modes, history and files, so kage cannot change them here."
            ),
        );
        true
    }

    /// Whether `request` asks an external session for something its
    /// agent owns. An `acp:` model pick is not one: it opens a session
    /// of its own. Thinking follows the options the agent advertises,
    /// modes translate onto the agent's own values, and the rest of
    /// kage's engine settings have no external meaning. Reports the
    /// refusal and returns `true` so [`Self::handle`] skips the request.
    fn refuse_external_request(&mut self, request: &RunRequest) -> bool {
        if self.external().is_none() {
            return false;
        }
        match request {
            RunRequest::SetThinkingLevel(level) => {
                let Some(option) = self.config_option("thinking") else {
                    return self.refuse_external();
                };
                let value = thinking_value(level);
                if option.options.iter().any(|choice| choice.value == value) {
                    return false;
                }
                let agent = self.external().unwrap_or_default();
                self.notice(
                    NoticeLevel::Warning,
                    format!(
                        "{agent} has no thinking level {value:?}; its levels are: {}",
                        choice_values(&option)
                    ),
                );
                true
            }
            RunRequest::SetPermissionMode(_) => {
                if self
                    .config_option("mode")
                    .is_some_and(|option| option.kind == kage_acp::acp::SessionConfigKind::Select)
                {
                    let agent = self.external().unwrap_or_default();
                    self.notice(
                        NoticeLevel::Warning,
                        format!("{agent} names its own modes; run /permission to pick one"),
                    );
                    true
                } else {
                    self.refuse_external()
                }
            }
            RunRequest::PlanMode { on } => {
                self.plan_external(*on);
                true
            }
            RunRequest::SetModeValue { value } => {
                self.set_mode_value(value);
                true
            }
            RunRequest::SwarmMode { .. }
            | RunRequest::SetGoal { .. }
            | RunRequest::CompactNow
            | RunRequest::ExportSession(_)
            | RunRequest::RunShell(_)
            | RunRequest::UndoSession
            | RunRequest::ListPrompts
            | RunRequest::Rewind { .. }
            | RunRequest::ForkSession { .. }
            | RunRequest::CloneSession
            | RunRequest::Image { .. }
            | RunRequest::Media { .. }
            | RunRequest::RestartMcp(_) => self.refuse_external(),
            _ => false,
        }
    }

    /// The session's advertised config option of `id`, when it has one.
    fn config_option(&self, id: &str) -> Option<kage_acp::acp::SessionConfigOption> {
        self.store.state().session(&self.wire).and_then(|session| {
            session
                .config_options
                .iter()
                .find(|option| option.id == id)
                .cloned()
        })
    }

    /// The mode the session is in, as the agent names it: what the
    /// agent last reported, else the mode option's value.
    fn mode_value(&self) -> Option<String> {
        let session = self.store.state().session(&self.wire)?;
        let reported = session.mode.clone().filter(|mode| !mode.is_empty());
        reported.or_else(|| {
            session
                .config_options
                .iter()
                .find(|option| option.id == "mode")
                .map(|option| option.current_value.clone())
                .filter(|value| !value.is_empty())
        })
    }

    /// The mode value the agent names `value` moves to. Records the
    /// mode it leaves so `/plan off` can restore it.
    fn set_mode_value(&mut self, value: &str) {
        let Some(agent) = self.external() else {
            return;
        };
        let Some(option) = self.config_option("mode") else {
            self.notice(
                NoticeLevel::Warning,
                format!("{agent} offers no modes to switch"),
            );
            return;
        };
        if !option.options.iter().any(|choice| choice.value == value) {
            self.notice(
                NoticeLevel::Warning,
                format!(
                    "{agent} has no mode {value:?}; its modes are: {}",
                    choice_values(&option)
                ),
            );
            return;
        }
        let previous = self.mode_value();
        if value == "plan" && previous.as_deref() != Some("plan") {
            self.pre_plan_mode = previous;
        }
        let (request, _) = self
            .store
            .client()
            .set_config_option(&self.wire, "mode", value);
        let held = self
            .mode_switch
            .take()
            .map(|switch| switch.held)
            .unwrap_or_default();
        self.mode_switch = Some(ModeSwitch {
            request,
            value: value.to_owned(),
            held,
        });
    }

    /// Settles the mode switch the agent just answered: the prompts
    /// held for it run when the agent confirmed the mode, and go back
    /// to the App otherwise, so a `/plan <task>` never runs outside
    /// plan mode.
    fn finish_mode_switch(&mut self) {
        let Some(switch) = self.mode_switch.take() else {
            return;
        };
        let mode = self.mode_value();
        if mode.as_deref().is_some_and(|mode| mode != "plan") {
            self.pre_plan_mode = None;
        }
        // With another session opening, the prompts would run there, a
        // session the mode was never asked of.
        let opening = self.pending_new.is_some()
            || self.pending_open.is_some()
            || self.pending_clone.is_some();
        if mode.as_deref() == Some(switch.value.as_str()) && !opening {
            for request in switch.held {
                self.handle(request);
            }
            return;
        }
        if opening {
            self.return_held(
                switch.held,
                "the session changed before its mode did; the prompt was not sent",
            );
            return;
        }
        let agent = self.external().unwrap_or_default();
        let message = format!(
            "{agent} did not switch to {:?}; the prompt was not sent",
            switch.value
        );
        self.return_held(switch.held, &message);
    }

    /// Hands prompts held for a mode switch back to the App.
    fn return_held(&mut self, held: Vec<RunRequest>, message: &str) {
        for request in held {
            if let RunRequest::Submit {
                text,
                images,
                queue,
                session,
            } = request
            {
                self.return_prompt(
                    session.unwrap_or(self.app_session),
                    submission_content(text, &images),
                    queue,
                    message.to_owned(),
                );
            }
        }
    }

    /// `/plan` on an external session: to the agent's own plan mode
    /// when it has one, and back to the mode the session came from
    /// when switching off.
    fn plan_external(&mut self, on: bool) {
        if on {
            if self
                .config_option("mode")
                .is_some_and(|option| option.options.iter().any(|choice| choice.value == "plan"))
            {
                self.set_mode_value("plan");
            } else {
                self.notice(
                    NoticeLevel::Warning,
                    "this agent has no plan mode; run /permission to pick one".to_owned(),
                );
            }
            return;
        }
        let Some(restore) = self.pre_plan_mode.clone() else {
            // A session the mode is known for and that is not in plan
            // mode has nothing to switch off; the warning is only for
            // a session in plan with no mode before it to go back to.
            if self.mode_value().is_none_or(|mode| mode == "plan") {
                let agent = self.external().unwrap_or_default();
                self.notice(
                    NoticeLevel::Warning,
                    format!("nothing to restore {agent} from; run /permission to pick a mode"),
                );
            }
            return;
        };
        // The restore target stays saved until the switch is possible:
        // an agent that dropped the mode since keeps the question open
        // instead of a `/plan off` that silently does nothing.
        if !self
            .config_option("mode")
            .is_some_and(|option| option.options.iter().any(|choice| choice.value == restore))
        {
            let agent = self.external().unwrap_or_default();
            self.notice(
                NoticeLevel::Warning,
                format!("{agent} no longer offers {restore:?}; run /permission to pick a mode"),
            );
            return;
        }
        // The target is dropped only once the agent reports a mode
        // other than plan, so a refused switch can be retried.
        self.set_mode_value(&restore);
    }

    /// The `_meta.kage` a session of this connection opens with: what
    /// this process would have set up on the engine path, phrased for
    /// the agent to apply. Read fresh, so a `:set` since the last
    /// session reaches the next one.
    fn session_meta(&self) -> NewSessionMeta {
        session_meta(
            &self.options,
            &self.registry,
            &self.model,
            &self.system_prompt,
            self.yolo,
            self.plugins.is_some(),
            self.no_record,
        )
    }

    /// The `_meta.kage` a load or resume carries. A load opens on the
    /// session's recorded model, so the output cap is left out: one
    /// sized for the current model would pin the wrong limit.
    fn load_meta(&mut self) -> NewSessionMeta {
        let mut meta = self.session_meta();
        if let Some(kage) = meta.kage.as_mut() {
            kage.max_output_tokens = None;
        }
        meta
    }

    /// The MCP servers the session brings: the hosted plugins' own
    /// registrations, disabled ones left out, like the engine path.
    /// The agent spawns them, so none of this process's MCP runs
    /// beside the pump. A setting the wire cannot carry is warned of.
    fn mcp_servers(&mut self) -> Vec<McpServer> {
        let Some(surface) = self.plugins.as_ref() else {
            return Vec::new();
        };
        let (servers, warnings) = wire_mcp_servers(surface.runtime.registered_mcp_servers());
        for warning in warnings {
            // Every session open recomputes these; one toast each is
            // enough.
            if self.mcp_warnings.insert(warning.clone()) {
                self.notice(NoticeLevel::Warning, warning);
            }
        }
        servers
    }

    /// Sends what the client produced, watching its own prompts go by
    /// so the App hears of the runs they start.
    fn flush(&mut self) {
        for frame in self.store.take_outgoing() {
            self.observe_outgoing(&frame);
            self.transport.send(frame);
        }
    }

    fn observe_outgoing(&mut self, frame: &kage_client::Frame) {
        let kage_client::Frame::Request { id, method, params } = frame else {
            return;
        };
        if method != "session/prompt" {
            return;
        }
        let Ok(prompt) = serde_json::from_value::<OutgoingPrompt>(params.clone()) else {
            return;
        };
        if prompt.session_id != self.wire && !self.children.contains_key(&prompt.session_id) {
            return;
        }
        self.prompts.insert(
            id.clone(),
            (prompt.session_id.clone(), prompt.prompt.clone()),
        );
        if prompt.session_id != self.wire {
            self.child_transcript(&prompt.session_id);
            return;
        }
        let steers = self.running;
        if !self.running {
            self.running = true;
            self.publish(HostEvent::RunStarted);
        }
        self.publish(HostEvent::StateChanged {
            state: self.state_snapshot(),
        });
        if steers {
            self.held.push(id.clone());
        } else {
            self.show_prompt(&prompt.prompt);
        }
    }

    /// Ends the main session's run: records how it ended and tells the
    /// App. A run records the session, so a mirror that named a file
    /// the host did not write (it groups sessions another way) finds
    /// the real one now.
    fn end_run(&mut self) {
        self.running = false;
        let outcome = self.run_outcome();
        let _ = self.recorder.send((self.model.clone(), outcome.clone()));
        self.publish(HostEvent::RunEnded { outcome });
        if self.mirror_rechecks < MIRROR_RECHECKS
            && lock(&self.mirror).path().is_some_and(|path| !path.exists())
        {
            self.mirror_rechecks += 1;
            self.note_session_file();
        }
    }

    /// Keeps session `wire`'s MCP catalog and shows it when it is the
    /// session on screen.
    fn mcp_catalog(&mut self, wire: String, servers: Vec<kage_core::protocol::McpServerInfo>) {
        if wire == self.wire {
            self.publish(HostEvent::McpServers {
                servers: servers.clone(),
            });
        }
        self.mcp_catalogs.insert(wire, servers);
    }

    /// Shows the main session compacting while it does, the way the
    /// engine path's `CompactionStarted` does; the card itself is the
    /// store's.
    fn compaction_moved(&mut self, update: &kage_acp::acp::CompactionUpdate) {
        if update.phase == kage_acp::acp::CompactionPhase::Started {
            let count = |n: Option<u64>| usize::try_from(n.unwrap_or(0)).unwrap_or(0);
            self.publish(LoopEvent::CompactionStarted {
                summarized: count(update.summarized),
                kept: count(update.kept),
            });
        } else {
            self.publish(HostEvent::CompactionEnded);
        }
    }

    /// Gives the main session's finished edits line diffs read from
    /// their files, as the engine path does when a call ends.
    fn annotate_edits(&mut self) {
        let cwd = PathBuf::from(&self.cwd);
        lock(&self.store.shared_buffer(&self.wire))
            .annotate_edits(|path| std::fs::read_to_string(cwd.join(path)).ok());
    }

    /// Shows a prompt this TUI sent to the main session as its user
    /// bubble. The agent echoes a prompt only to the other clients, so
    /// the bubble is this side's own copy.
    fn show_prompt(&mut self, blocks: &[ContentBlock]) {
        let message = Message::new(Role::User, content_of(blocks), None);
        self.publish(LoopEvent::MessageAppended {
            message: Arc::new(message),
        });
    }

    /// Shows the held prompts, oldest first, once a turn start says
    /// the run took them.
    fn release_held(&mut self) {
        for id in std::mem::take(&mut self.held) {
            if let Some((_, blocks)) = self.prompts.get(&id) {
                let blocks = blocks.clone();
                self.show_prompt(&blocks);
            }
        }
    }

    /// Turns one handled frame's changes into the App's signals.
    fn request_failed(&mut self, request: u64, error: &RpcError) {
        if let Some(session) = self.history_requests.remove(&request) {
            self.store.abort_history_load(&session, request);
            return;
        }
        if self
            .usage_request
            .take_if(|usage| *usage == request)
            .is_some()
        {
            return;
        }
        let media = self.pending_media.remove(&request).is_some();
        let recall = self.recalls.remove(&request).is_some();
        let text = format!("kage agent: {}", error.message);
        if self.operational_requests.remove(&request) || media || recall {
            self.toast(NoticeLevel::Error, text);
        } else {
            self.conversation_notice(NoticeLevel::Error, text);
        }
    }

    /// Hands the App the usage report it asked for about the open
    /// session.
    fn usage_answered(
        &mut self,
        session_id: &str,
        report: kage_client::wire::SessionUsageResponse,
    ) {
        self.usage_request = None;
        if session_id == self.wire {
            self.publish(HostEvent::UsageReport(Box::new(usage_report(report))));
        }
    }

    #[expect(clippy::too_many_lines, reason = "one arm per client change")]
    fn react(&mut self, change: Change) {
        match change {
            Change::Session { id } => {
                if id == self.wire {
                    self.session_moved(&id);
                } else {
                    self.child_moved(&id);
                }
            }
            Change::AttemptDiscarded { id, .. } => {
                if id == self.wire {
                    self.feed.wake();
                    self.hand_buffer();
                } else {
                    self.reset_child_transcript(&id, Vec::new());
                    self.child_transcript(&id);
                }
            }
            Change::Transcript { id } => {
                if id == self.wire {
                    self.feed.wake();
                    self.hand_buffer();
                } else {
                    self.child_transcript(&id);
                }
            }
            Change::Permission { id } => {
                if id == self.wire {
                    self.asks_moved(&id);
                } else {
                    self.child_asks(&id);
                }
            }
            Change::AnsweredElsewhere { id, request_id } => {
                if id == self.wire || self.children.contains_key(&id) {
                    self.forwarded.remove(&request_id);
                    self.publish_resolved(&request_id);
                }
            }
            Change::Unknown { method, .. } => {
                if self.unknown.insert(method.clone()) {
                    self.notice(
                        NoticeLevel::Warning,
                        format!("the agent sent {method}, which this kage cannot show"),
                    );
                }
            }
            Change::Ui => self.ui_moved(),
            Change::UiOutput { output, cwd: _ } => {
                let level = if output.is_error {
                    NoticeLevel::Error
                } else {
                    NoticeLevel::Info
                };
                self.conversation_notice(level, output.text);
            }
            Change::Dialog => self.dialogs_moved(),
            Change::Released { id } => self.session_released(&id),
            Change::Failed { request, error } => self.request_failed(request, &error),
            Change::MediaRead {
                request,
                session,
                mime,
                data,
                sha256,
            } => {
                self.media_read(request, &session, &mime, &data, &sha256);
            }
            Change::PromptWithdrawn {
                request,
                session_id,
                delivery,
                content,
            } => self.prompt_withdrawn(request, &session_id, delivery, &content),
            Change::Exported { markdown, .. } => self.export(markdown),
            Change::Models { providers } => self.models_changed(providers),
            Change::HistoryPage {
                request,
                session_id,
                updates,
                cursor,
            } => self.land_history_page(request, &session_id, &updates, cursor),
            change @ (Change::Undone { .. }
            | Change::Prompts { .. }
            | Change::Forked { .. }
            | Change::Deleted { .. }) => self.session_op_answered(change),
            Change::Usage { session_id, report } => self.usage_answered(&session_id, *report),
            Change::Agents { id } => self.agents_moved(&id),
            Change::Config { .. }
            | Change::Connection
            | Change::Directory
            | Change::Folders { .. }
            | Change::Fs { .. }
            | Change::KeySaved { .. }
            | Change::Options { .. }
            | Change::Plugins { .. }
            | Change::Prepended { .. }
            | Change::Replaced { .. }
            | Change::ProviderDirectory { .. }
            | Change::Registry { .. }
            | Change::RegistryInstalled { .. }
            | Change::Tested { .. }
            | Change::Themes { .. } => {}
        }
    }

    /// The kage process that recorded the active session, which this TUI
    /// shows read-only, let it go: load it again, so it is hosted here
    /// and takes prompts, and say so.
    fn session_released(&mut self, id: &str) {
        if id != self.wire || self.pending_open.is_some() {
            return;
        }
        self.notice(
            NoticeLevel::Info,
            "The other kage process closed this session, so it is open here now.".to_owned(),
        );
        let servers = self.mcp_servers();
        self.load_recorded(id.to_owned(), &servers);
    }

    /// A session moved. Only the active one is followed: it publishes
    /// its state, with the run edges its running flag crosses.
    fn session_moved(&mut self, id: &str) {
        if id != self.wire {
            return;
        }
        let mode = self.mode_value();
        if mode != self.last_mode {
            match (&mode, &self.last_mode) {
                (Some(new), Some(old)) if new == "plan" && old != "plan" => {
                    self.pre_plan_mode = Some(old.clone());
                }
                (Some(new), _) if new != "plan" => self.pre_plan_mode = None,
                _ => {}
            }
            self.last_mode = mode;
        }
        let working = self
            .store
            .state()
            .session(&self.wire)
            .is_some_and(|session| session.running || session.compacting);
        if working && !self.running {
            self.running = true;
            self.publish(HostEvent::RunStarted);
        }
        let in_turn = working
            && self
                .store
                .state()
                .session(&self.wire)
                .is_some_and(|session| session.in_turn);
        if in_turn && !self.in_turn {
            self.release_held();
        }
        self.in_turn = in_turn;
        if !working && self.running {
            self.end_run();
        }
        if self.external_agent_of(&self.wire).is_none()
            && let Some(model) = self
                .store
                .state()
                .session(&self.wire)
                .and_then(|session| {
                    session
                        .config_options
                        .iter()
                        .find(|option| option.id == "model")
                        .map(|option| option.current_value.clone())
                })
                .filter(|model| !model.is_empty())
        {
            self.model = model;
        }
        let state = self.state_snapshot();
        let title = self
            .store
            .state()
            .session(&self.wire)
            .and_then(|session| session.title.clone());
        self.update_ui_slot(|ui| {
            ui.state = state.clone();
            ui.session_title = title;
        });
        self.publish(HostEvent::StateChanged { state });
        self.publish(HostEvent::UsageUpdated {
            usage: self.usage_snapshot(),
        });
        self.hand_buffer();
    }

    /// How the run that just ended finished: the error its prompt
    /// answered with, else the stop reason the agent reported.
    fn run_outcome(&mut self) -> RunOutcome {
        if let Some(message) = self.run_error.take() {
            return RunOutcome::Failed {
                error: kage_core::LoopError::Provider { message },
            };
        }
        let stop = self
            .store
            .state()
            .session(&self.wire)
            .and_then(|session| session.last_stop);
        match stop {
            Some(kage_client::wire::StopReason::Cancelled) => RunOutcome::Cancelled,
            _ => RunOutcome::Completed,
        }
    }

    /// The App session a wire session's envelopes ride: the main
    /// session's for the wire itself, the child's mapping for one of
    /// its subagents. `None` for a session this TUI no longer shows,
    /// whose late envelopes must not land on the main session.
    fn app_of(&self, wire: &str) -> Option<SessionId> {
        if wire == self.wire {
            return Some(self.app_session);
        }
        self.children.get(wire).map(|child| child.app)
    }

    /// The wire id an App session maps to: the wire session itself, or
    /// a subagent's own session. `None` for an id nothing owns.
    fn wire_of(&self, app: SessionId) -> Option<String> {
        if app == self.app_session {
            return Some(self.wire.clone());
        }
        self.children
            .iter()
            .find(|(_, child)| child.app == app)
            .map(|(wire, _)| wire.clone())
    }

    /// A subagent's session moved: refreshes its App view without
    /// treating provider turns as child-run boundaries.
    fn child_moved(&mut self, wire: &str) {
        if self.children.contains_key(wire) {
            self.child_sync(wire);
        }
    }

    /// Refreshes a child's model, thinking level, usage, run time and
    /// transcript. Its parent announces the run lifetime independently
    /// of provider turns, and reports the child's totals and run time
    /// with every change, live, restored or attached alike. The child's
    /// own `usage_update`s add its context fill while it streams.
    fn child_sync(&mut self, wire: &str) {
        let Some(track) = self.children.get(wire) else {
            return;
        };
        let (app, working) = (track.app, track.running);
        let (listed, thinking, reported) = self
            .store
            .state()
            .session(&track.parent)
            .and_then(|parent| parent.agents.get(wire))
            .map(|agent| {
                let thinking = agent.thinking.as_deref().and_then(ThinkingLevel::parse);
                (agent.model.clone(), thinking, agent.usage.clone())
            })
            .unwrap_or_default();
        let snapshot = self.store.state().session(wire).map(|session| {
            (
                session
                    .config_options
                    .iter()
                    .find(|option| option.id == "model")
                    .map(|option| option.current_value.clone())
                    .or(listed),
                session.usage.clone(),
            )
        });
        let Some((model, usage)) = snapshot else {
            return;
        };
        if let Some(model) = model {
            self.publish_on(
                app,
                HostEvent::StateChanged {
                    state: SessionState {
                        model,
                        thinking_effective: thinking,
                        working,
                        ..SessionState::default()
                    },
                },
            );
        }
        let mut usage = Self::usage_of(&usage);
        if let Some(reported) = &reported {
            usage.total = kage_core::TokenUsage {
                input: reported.input,
                output: reported.output,
                cache_read: reported.cache_read,
                cache_write: reported.cache_write,
            };
            usage.cost = reported.cost;
            usage.cost_status = Self::cost_status_of(reported.cost_status);
        }
        self.publish_on(app, HostEvent::UsageUpdated { usage });
        if let Some(ms) = reported.and_then(|reported| reported.run_ms) {
            self.publish_on(app, HostEvent::RunTime { ms });
        }
        self.child_transcript(wire);
    }

    /// Resets a replaced or restarted child's tracking and displayed
    /// conversation, showing `timeline` first, before the replacement
    /// replay or the restart's new items arrive. A restarted child the
    /// client was pruned of passes its recorded history, which the
    /// client no longer holds.
    fn reset_child_transcript(
        &mut self,
        wire: &str,
        timeline: Vec<kage_core::protocol::TimelineItem>,
    ) {
        let Some(track) = self.children.get_mut(wire) else {
            return;
        };
        track.committed = 0;
        track.tools.clear();
        track.tail = None;
        track.pruned = false;
        let app = track.app;
        self.publish_on(
            app,
            HostEvent::SessionChanged {
                path: PathBuf::from(format!("{wire}.jsonl")),
                title: None,
                timeline,
                compacted_agents: Vec::new(),
            },
        );
    }

    /// The recorded history of child `wire`, from its session file
    /// beside the main session's. Empty when it cannot be read.
    fn child_history(&self, wire: &str) -> Vec<kage_core::protocol::TimelineItem> {
        let Some(root) = lock(&self.mirror).path().map(Path::to_path_buf) else {
            return Vec::new();
        };
        kage_session::replay(&kage_session::layout::agent_file(&root, wire))
            .map(|replay| replay.timeline)
            .unwrap_or_default()
    }

    /// Lets the client free a finished child's transcript items once
    /// all of them reached the App, which keeps its own view and
    /// reopens an evicted one from the file.
    fn prune_child(&mut self, wire: &str) {
        let Some(track) = self.children.get_mut(wire) else {
            return;
        };
        track.committed = 0;
        track.tools.clear();
        track.tail = None;
        track.pruned = true;
        self.store.client().drop_items(wire);
    }

    /// Settles a child exactly once, finalizing its stream before the
    /// App may evict the finished view.
    fn end_child(&mut self, wire: &str, outcome: RunOutcome) {
        let Some(track) = self.children.get_mut(wire) else {
            return;
        };
        if track.ended {
            return;
        }
        track.running = false;
        track.ended = true;
        let app = track.app;
        self.child_transcript(wire);
        self.child_close_tail(wire);
        self.publish_on(app, HostEvent::RunEnded { outcome });
        self.prune_child(wire);
    }

    /// Finalizes a child's streaming bubble and counts its item as
    /// handed over, so the finished text is never sent twice.
    fn child_close_tail(&mut self, wire: &str) {
        let Some(track) = self.children.get_mut(wire) else {
            return;
        };
        if let Some((_, index, _)) = track.tail.take() {
            track.committed = track.committed.max(index + 1);
            let app = track.app;
            self.publish_on(app, message_end());
        }
    }

    /// Reconciles the children announced by a mapped parent. Incoming
    /// session trees wait in the store until that session is adopted.
    fn agents_moved(&mut self, parent: &str) {
        if parent != self.wire && !self.children.contains_key(parent) {
            return;
        }
        let agents = self
            .store
            .state()
            .session(parent)
            .map(|session| session.agents.clone())
            .unwrap_or_default();
        let Some(parent_app) = self.app_of(parent) else {
            return;
        };
        for (wire, sub) in &agents {
            let fresh = !self.children.contains_key(wire);
            if fresh {
                let app = SessionId::new();
                self.children.insert(
                    wire.clone(),
                    ChildTrack {
                        app,
                        parent: parent.to_owned(),
                        committed: 0,
                        tools: BTreeMap::new(),
                        tail: None,
                        running: false,
                        ended: false,
                        pruned: false,
                    },
                );
                lock(&self.child_files).insert(app, wire.clone());
                self.publish_on(
                    app,
                    HostEvent::AgentSpawned {
                        parent: parent_app,
                        tool_call_id: ToolCallId::new(sub.tool_call_id.as_deref().unwrap_or(wire)),
                        agent: sub.name.clone().unwrap_or_else(|| "agent".to_owned()),
                        description: sub.task.clone().unwrap_or_default(),
                        swarm: sub.swarm.as_ref().map(|swarm| SwarmMember {
                            batch: Some(ToolCallId::new(&swarm.id)),
                            item: swarm.item.clone(),
                            index: swarm.index,
                            total: swarm.total,
                        }),
                        background: sub.background,
                    },
                );
            }
            let terminal = matches!(
                sub.state,
                Some(
                    SubagentState::Completed
                        | SubagentState::Failed
                        | SubagentState::Cancelled
                        | SubagentState::Unknown
                )
            );
            let track = self.children.get_mut(wire).expect("mapped above");
            let app = track.app;
            let queued = sub.state == Some(SubagentState::Queued);
            let starting = !track.running && !terminal && !queued;
            let restarting = starting && track.ended;
            if starting {
                track.running = true;
                track.ended = false;
                self.publish_on(app, HostEvent::RunStarted);
                if restarting {
                    let history = if self.children.get(wire).is_some_and(|t| t.pruned) {
                        self.child_history(wire)
                    } else {
                        Vec::new()
                    };
                    self.reset_child_transcript(wire, history);
                }
            }
            self.child_sync(wire);
            if terminal {
                let outcome = match sub.state {
                    Some(SubagentState::Failed | SubagentState::Unknown) => RunOutcome::Failed {
                        error: kage_core::LoopError::Other {
                            message: sub
                                .reason
                                .clone()
                                .unwrap_or_else(|| "subagent failed".to_owned()),
                        },
                    },
                    Some(SubagentState::Cancelled) => RunOutcome::Cancelled,
                    _ => RunOutcome::Completed,
                };
                self.end_child(wire, outcome);
            }
            if fresh {
                self.child_asks(wire);
                self.agents_moved(wire);
            }
        }
        self.children
            .retain(|wire, track| track.parent != parent || agents.contains_key(wire));
        let live: HashSet<SessionId> = self.children.values().map(|track| track.app).collect();
        lock(&self.child_files).retain(|app, _| live.contains(app));
    }

    /// Publishes a child session's transcript moves on its App
    /// session: finished items whole and in order, the streaming tail
    /// as deltas, tool calls by phase.
    fn child_transcript(&mut self, wire: &str) {
        let Some(session) = self.store.state().session(wire) else {
            return;
        };
        let Some(track) = self.children.get_mut(wire) else {
            return;
        };
        let app = track.app;
        let events = child_events(&session.items, track);
        for event in events {
            self.publish_on(app, event);
        }
    }

    /// A subagent's permission asks moved. Children ask no questions,
    /// so only tool approvals forward.
    fn child_asks(&mut self, wire: &str) {
        if !self.children.contains_key(wire) {
            return;
        }
        let (open, asks) = {
            let Some(session) = self.store.state().session(wire) else {
                return;
            };
            let open: HashSet<RequestId> = session
                .permissions
                .iter()
                .map(|ask| ask.request_id.clone())
                .collect();
            (open, session.permissions.clone())
        };
        let Some(app) = self.app_of(wire) else {
            return;
        };
        let closed = self.close_stray_asks(wire, &open);
        for wire_id in closed {
            self.publish_resolved(&wire_id);
        }
        for ask in asks {
            if ask.question.is_some() || !self.forwarded.insert(ask.request_id.clone()) {
                continue;
            }
            let app_id = self.next_ask;
            self.next_ask += 1;
            self.ask_ids
                .insert(app_id, (wire.to_owned(), ask.request_id.clone()));
            self.publish_on(
                app,
                HostEvent::PermissionRequested {
                    request_id: kage_core::protocol::RequestId(app_id),
                    tool_call_id: Some(ToolCallId::new(&ask.tool_call.tool_call_id)),
                    tool: ask.tool_call.title.clone().unwrap_or_else(|| ask.subject()),
                    subject: ask.subject(),
                    input: ask.tool_call.raw_input.clone().unwrap_or(Value::Null),
                    grant: PermissionGrant::Tool,
                },
            );
        }
    }

    /// Sets the wire session's `config_id` option to `value` and shows
    /// it at once, ahead of the agent's answer. Returns the request id.
    /// Mode changes do not come here: plan mode tracks the mode the
    /// agent confirmed.
    fn set_option(&mut self, config_id: &str, value: &str) -> u64 {
        let (request, changes) = self
            .store
            .client()
            .set_config_option(&self.wire, config_id, value);
        for change in changes {
            self.react(change);
        }
        request
    }

    /// Hands the App the wire session's current buffer when the store
    /// swapped it, as a replaced session does: the replay of the
    /// replacement folds into the new object, so the old one the App
    /// still draws has to go. The handover is announced with
    /// `SessionAdopted`, so the App swaps in order with the session's
    /// events. Returns whether a buffer was handed.
    fn hand_buffer(&mut self) -> bool {
        let buffer = self.store.shared_buffer(&self.wire);
        let same = self
            .handed
            .as_ref()
            .is_some_and(|handed| Arc::ptr_eq(handed, &buffer));
        if !same {
            lock(&crate::host_client::diag_log()).log(
                kage_plugin::LogLevel::Warn,
                &format!("handed buffer for session {} to the app", self.wire),
            );
            self.handed = Some(Arc::clone(&buffer));
            self.feed.send_buffer(buffer);
            self.publish(HostEvent::SessionAdopted);
        }
        !same
    }

    /// Points the mirror at the wire session's file, which the exit
    /// summary, the session tree and the agent loader read.
    fn note_session_file(&mut self) {
        self.point_mirror(crate::paths::sessions_dir(), true);
    }

    /// Points the mirror at the wire session's file under the sessions
    /// directory `root`: where a session started here is recorded, else
    /// wherever the session's id is found, which covers a session from
    /// another project or one recorded before the layout. Points at
    /// nothing when the sessions directory cannot be resolved: a stale
    /// path would send the readers to another session's file.
    /// `search` looks the id up when the session is not where it would be
    /// recorded here; a session the host is only now creating cannot be
    /// found yet, so its mirror skips the scan.
    fn point_mirror(&mut self, root: Result<PathBuf, String>, search: bool) {
        let Ok(root) = root else {
            lock(&self.mirror).clear();
            return;
        };
        let here = kage_session::layout::project_dir(
            &root,
            Path::new(&self.cwd),
            crate::paths::session_grouping(),
        )
        .join(format!("{}.jsonl", self.wire));
        let path = if here.exists() || !search {
            here
        } else {
            kage_session::layout::find_session(&root, &self.wire).unwrap_or(here)
        };
        lock(&self.mirror).point_at(path);
    }

    /// Draws from the freshly opened session from now on: the buffer
    /// it folds into, no stale cards, and on a brand-new session the
    /// model carried over. A resumed session keeps the model it was
    /// recorded with, as the engine path does.
    fn adopt(&mut self, id: &str, carry_model: bool) {
        if self.wire != id {
            self.held.clear();
            self.in_turn = false;
            self.close_ask_cards();
            self.children.clear();
            lock(&self.child_files).clear();
        }
        if self.running {
            self.store.client().cancel(&self.wire);
            self.running = false;
            let outcome = RunOutcome::Cancelled;
            let _ = self.recorder.send((self.model.clone(), outcome.clone()));
            self.publish(HostEvent::RunEnded { outcome });
        }
        if let Some(model) = self.pending_model.take() {
            self.model = model;
        }
        let old = std::mem::replace(&mut self.wire, id.to_owned());
        self.app_session = ulid::Ulid::from_string(id).map_or_else(|_| SessionId::new(), SessionId);
        *lock(&self.main_view) = self.app_session;
        // A cold start adopts its first session off an empty wire;
        // there is nothing to close. A bootstrap resume adopts the
        // session `wire` already names: closing it would end the very
        // session the App just moved onto. The session the App leaves
        // is closed on the agent side, so the shared host does not
        // keep it loaded for a TUI that moved on.
        if !old.is_empty() && old != id {
            self.store.client().close_session(&old);
            self.store.forget_session(&old);
            self.shells.remove(&old);
            self.mcp_catalogs.remove(&old);
        }
        self.warned_model = None;
        self.handed = None;
        self.pre_plan_mode = None;
        if let Some(switch) = self.mode_switch.take() {
            self.return_held(
                switch.held,
                "the session changed before its mode switch was answered",
            );
        }
        // The mode the session opens in seeds the plan-edge tracking:
        // `/plan off` restores the mode the session came from only if
        // the open reported one.
        self.last_mode = self.mode_value();
        if let Some(notes) = self.startup_notes.take() {
            carry_startup_notes(&notes, &self.store.shared_buffer(&self.wire));
        }
        if !self.hand_buffer() {
            self.publish(HostEvent::SessionAdopted);
        }
        self.mirror_rechecks = 0;
        self.point_mirror(crate::paths::sessions_dir(), !carry_model);
        self.update_ui_slot(|ui| ui.session_id.clone_from(&self.wire));
        // An external session carries no engine model option: the
        // status shows the agent pick instead, and nothing is sent.
        let external = self.external_agent_of(id);
        if let Some(agent) = &external {
            self.external.insert(id.to_owned(), agent.clone());
            self.model = format!("acp:{agent}");
        }
        if carry_model && external.is_none() {
            self.store
                .client()
                .set_config_option(&self.wire, "model", &self.model);
        }
        self.session_moved(id);
        self.agents_moved(id);
        self.asks_moved(id);
        let servers = self.mcp_catalogs.get(id).cloned().unwrap_or_default();
        self.publish(HostEvent::McpServers { servers });
        // What the App asked while this session was opening runs on it
        // now that it exists, in the order it was asked.
        for request in std::mem::take(&mut self.unadopted) {
            self.handle(request);
        }
    }

    fn asks_moved(&mut self, id: &str) {
        if id != self.wire {
            return;
        }
        let (open, asks) = {
            let Some(session) = self.store.state().session(&self.wire) else {
                return;
            };
            let open: HashSet<RequestId> = session
                .permissions
                .iter()
                .map(|ask| ask.request_id.clone())
                .collect();
            (open, session.permissions.clone())
        };
        let closed = self.close_stray_asks(id, &open);
        for wire_id in closed {
            self.publish_resolved(&wire_id);
        }
        for ask in asks {
            if !self.forwarded.insert(ask.request_id.clone()) {
                continue;
            }
            let app_id = self.next_ask;
            self.next_ask += 1;
            self.ask_ids
                .insert(app_id, (self.wire.clone(), ask.request_id.clone()));
            let request_id = kage_core::protocol::RequestId(app_id);
            let tool_call_id = Some(ToolCallId::new(&ask.tool_call.tool_call_id));
            if let Some(prompt) = ask.question.as_ref() {
                self.publish(HostEvent::QuestionAsked {
                    request_id,
                    tool_call_id,
                    questions: vec![Question {
                        header: prompt.header.clone(),
                        question: prompt.question.clone(),
                        options: prompt
                            .options
                            .iter()
                            .map(|choice| QuestionOption {
                                label: choice.label.clone(),
                                description: choice.description.clone(),
                            })
                            .collect(),
                        multi_select: prompt.multi_select,
                    }],
                });
            } else {
                self.publish(HostEvent::PermissionRequested {
                    request_id,
                    tool_call_id,
                    tool: ask.tool_call.title.clone().unwrap_or_else(|| ask.subject()),
                    subject: ask.subject(),
                    input: ask.tool_call.raw_input.clone().unwrap_or(Value::Null),
                    grant: PermissionGrant::Tool,
                });
            }
        }
    }

    fn publish_resolved(&mut self, wire_id: &RequestId) {
        let found = self
            .ask_ids
            .iter()
            .find(|(_, (_, wire))| wire == wire_id)
            .map(|(app, (session, _))| (*app, session.clone()));
        if let Some((app, session)) = found {
            // One resolved per ask: the entry leaves, so a second
            // notice of the same ask publishes nothing.
            self.ask_ids.remove(&app);
            let Some(view) = self.app_of(&session) else {
                return;
            };
            self.publish_on(
                view,
                HostEvent::PermissionResolved {
                    request_id: kage_core::protocol::RequestId(app),
                },
            );
        }
    }

    /// The forwarded ids of one session's asks, closing and dropping
    /// the ones that left it. Ids another session forwarded stay
    /// alone: a child's ask moving says nothing about the main
    /// session's cards.
    fn close_stray_asks(&mut self, wire: &str, open: &HashSet<RequestId>) -> Vec<RequestId> {
        let mine: HashSet<RequestId> = self
            .ask_ids
            .values()
            .filter(|(session, _)| session == wire)
            .map(|(_, wire_id)| wire_id.clone())
            .collect();
        let closed: Vec<RequestId> = self
            .forwarded
            .iter()
            .filter(|wire_id| mine.contains(*wire_id) && !open.contains(*wire_id))
            .cloned()
            .collect();
        self.forwarded
            .retain(|wire_id| !mine.contains(wire_id) || open.contains(wire_id));
        closed
    }

    /// Closes every ask card the App still shows: the conversation
    /// moved elsewhere, so the asks cannot be answered here.
    fn close_ask_cards(&mut self) {
        for wire_id in std::mem::take(&mut self.forwarded) {
            self.publish_resolved(&wire_id);
        }
    }

    fn ui_moved(&mut self) {
        // Hosting the plugins makes the local runtime authoritative
        // for its own surfaces: the agent's `_kage/ui` snapshot
        // describes the host process's project runtime, whose handler
        // ids and command set never match what this process serves.
        if self.plugins.is_some() {
            return;
        }
        let commands = self.store.plugin_commands();
        let keymap = self.store.plugin_keymap();
        let status = self.store.state().plugin_ui.as_ref().map(|ui| {
            ui.status
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        });
        self.feed.send_commands(commands);
        // A snapshot that moved for other reasons must not rebuild the
        // keymap the App routes with: a rebuild clears a half-typed
        // chord, so only one whose mappings actually changed is sent.
        let data = keymap.as_ref().map(kage_core::keymap::Keymap::to_data);
        if self.last_keymap != data {
            self.last_keymap = data;
            self.feed.send_keymap(keymap);
        }
        if let Some(status) = status {
            self.feed.send_status(status);
        }
    }

    /// Shows the dialogs the agent asked of this client. One this
    /// build cannot show is dismissed at once, so the parked plugin
    /// call does not hang.
    fn dialogs_moved(&mut self) {
        let asks = self.store.state().dialogs.clone();
        for ask in asks {
            if !self.dialog_shown.insert(ask.request_id.clone()) {
                continue;
            }
            let (reply_tx, reply_rx) = mpsc::channel();
            if let Some(dialog) = plugin_dialog(&ask, reply_tx) {
                let _ = self.dialog_tx.send(dialog);
                self.feed.wake();
                self.dialogs.push((ask.request_id.clone(), reply_rx));
            } else {
                self.dialog_shown.remove(&ask.request_id);
                self.store
                    .client()
                    .reply_dialog(ask.request_id, Value::Null);
            }
        }
        let open: HashSet<RequestId> = self
            .store
            .state()
            .dialogs
            .iter()
            .map(|ask| ask.request_id.clone())
            .collect();
        self.dialog_shown.retain(|id| open.contains(id));
        self.dialogs.retain(|(id, _)| open.contains(id));
    }

    /// Forwards the answers the App's overlays produced. A dialog whose
    /// reply was dropped unanswered resolves as dismissed, so the
    /// plugin is not left waiting.
    fn poll_dialogs(&mut self) {
        let mut answered = Vec::new();
        for (index, (id, reply)) in self.dialogs.iter().enumerate() {
            let answer = match reply.try_recv() {
                Ok(answer) => answer.unwrap_or(Value::Null),
                Err(mpsc::TryRecvError::Disconnected) => Value::Null,
                Err(mpsc::TryRecvError::Empty) => continue,
            };
            self.store.client().reply_dialog(id.clone(), answer);
            answered.push(index);
        }
        for index in answered.into_iter().rev() {
            self.dialogs.swap_remove(index);
        }
    }

    fn export(&mut self, markdown: String) {
        let path = self.pending_export.take().unwrap_or_else(|| {
            PathBuf::from(format!("{}.md", self.wire.get(..8).unwrap_or("kage")))
        });
        match std::fs::write(&path, markdown) {
            Ok(()) => self.notice(NoticeLevel::Success, format!("wrote {}", path.display())),
            Err(error) => self.notice(NoticeLevel::Error, format!("export: {error}")),
        }
    }

    fn state_snapshot(&self) -> SessionState {
        let Some(session) = self.store.state().session(&self.wire) else {
            return SessionState::default();
        };
        let shells = self.shells.get(&self.wire).map_or(0, Vec::len);
        let option = |id: &str| {
            session
                .config_options
                .iter()
                .find(|option| option.id == id)
                .map(|option| option.current_value.clone())
        };
        let thinking_value = option("thinking");
        let thinking = thinking_value.as_deref().and_then(ThinkingLevel::parse);
        let thinking_levels = session
            .config_options
            .iter()
            .find(|option| option.id == "thinking")
            .map(|option| {
                option
                    .options
                    .iter()
                    .filter_map(|choice| ThinkingLevel::parse(&choice.value))
                    .collect()
            })
            .unwrap_or_default();
        let mode = option("mode");
        let permission_mode = mode.as_deref().and_then(|mode| match mode {
            "allow" => Some(kage_core::permissions::PermissionAction::Allow),
            "ask" => Some(kage_core::permissions::PermissionAction::Ask),
            "deny" => Some(kage_core::permissions::PermissionAction::Deny),
            _ => None,
        });
        // An external session reports no model option: the status
        // shows the agent pick the session was opened with.
        let model = option("model").unwrap_or_else(|| {
            self.external_agent_of(&self.wire)
                .map_or_else(String::new, |agent| format!("acp:{agent}"))
        });
        let external = self.external_agent_of(&self.wire).is_some();
        let mode_value = session
            .mode
            .clone()
            .filter(|mode| !mode.is_empty())
            .or(mode);
        let agent_modes = if external {
            session
                .config_options
                .iter()
                .find(|option| option.id == "mode")
                .filter(|option| !option.options.is_empty())
                .map(|option| {
                    option
                        .options
                        .iter()
                        .map(|choice| kage_core::protocol::ModeChoice {
                            value: choice.value.clone(),
                            name: choice.name.clone(),
                            description: choice.description.clone(),
                        })
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let input = crate::runtime_env::input_for(&self.registry, &model);
        let thinking_effective =
            crate::runtime_env::reasoning_for(&self.registry, &model).resolve(thinking);
        SessionState {
            model,
            thinking,
            thinking_effective,
            thinking_levels,
            input,
            permission_mode,
            working: session.running || session.compacting || shells > 0,
            swarm: option("swarm").as_deref() == Some("on"),
            goal: option("goal").filter(|goal| !goal.is_empty()),
            plan: mode_value.as_deref() == Some("plan"),
            shells: u32::try_from(shells).unwrap_or(u32::MAX),
            modes: agent_modes,
            mode_value: mode_value.filter(|_| external),
        }
    }

    fn usage_snapshot(&self) -> kage_core::protocol::Usage {
        self.store
            .state()
            .session(&self.wire)
            .map(|session| Self::usage_of(&session.usage))
            .unwrap_or_default()
    }

    /// The App's usage totals for a session's store usage.
    fn usage_of(usage: &kage_client::Usage) -> kage_core::protocol::Usage {
        let tokens = usage.tokens.unwrap_or_default();
        kage_core::protocol::Usage {
            total: kage_core::TokenUsage {
                input: tokens.input,
                output: tokens.output,
                cache_read: tokens.cache_read,
                cache_write: tokens.cache_write,
            },
            context_used: usage.used,
            context_window: usage.size,
            cost: usage.cost.as_ref().map_or(0.0, |cost| cost.amount),
            cost_status: if usage.cost.is_none()
                && (usage.used > 0
                    || tokens.input > 0
                    || tokens.output > 0
                    || tokens.cache_read > 0
                    || tokens.cache_write > 0)
            {
                kage_core::CostStatus::Incomplete
            } else {
                Self::cost_status_of(usage.cost_status())
            },
            context_estimated: tokens.context_estimated,
        }
    }

    /// The App's cost status for a wire one.
    fn cost_status_of(status: kage_client::wire::CostStatus) -> kage_core::CostStatus {
        match status {
            kage_client::wire::CostStatus::Recorded => kage_core::CostStatus::Recorded,
            kage_client::wire::CostStatus::Estimated => kage_core::CostStatus::Estimated,
            kage_client::wire::CostStatus::Incomplete => kage_core::CostStatus::Incomplete,
        }
    }

    /// Holds `request` until the session opening adopts. A cancel hands
    /// the work held so far back to the composer instead: it must not
    /// start once that session opens. A newer session open replaces one
    /// held, and a `/new` while a new session is opening is dropped.
    fn hold_unadopted(&mut self, request: RunRequest) {
        if matches!(request, RunRequest::Cancel { .. }) {
            let (cancelled, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.unadopted)
                .into_iter()
                .partition(cancellable);
            self.unadopted = rest;
            for held in &cancelled {
                let what = match held {
                    RunRequest::RunShell(command) => format!("!{command}"),
                    RunRequest::CompactNow => "/compact".to_owned(),
                    _ => continue,
                };
                self.notice(
                    NoticeLevel::Info,
                    format!("cancelled before the session opened: {what}"),
                );
            }
            self.return_held(cancelled, "cancelled before the session opened");
        } else {
            let opens =
                |r: &RunRequest| matches!(r, RunRequest::NewSession | RunRequest::ResumeSession(_));
            if opens(&request) {
                self.unadopted.retain(|held| !opens(held));
                if matches!(request, RunRequest::NewSession) && self.pending_new.is_some() {
                    return;
                }
            }
            self.unadopted.push(request);
        }
    }

    /// Returns submissions that raced with transport shutdown.
    fn handle_closed(&mut self, request: RunRequest) {
        if let RunRequest::Submit {
            text,
            images,
            queue,
            session,
        } = request
        {
            self.return_prompt(
                session.unwrap_or(self.app_session),
                submission_content(text, &images),
                queue,
                DETACHED.to_owned(),
            );
        } else {
            self.notice(NoticeLevel::Error, DETACHED.to_owned());
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one dispatch over every request the App sends"
    )]
    fn handle(&mut self, request: RunRequest) {
        // A stop-and-send with nothing to stop, or nothing settled to
        // stop yet, is an ordinary prompt and takes its path.
        let request = match request {
            RunRequest::SteerNow { text, images } if !self.can_stop_and_send() => {
                RunRequest::Submit {
                    text,
                    images,
                    queue: false,
                    session: None,
                }
            }
            RunRequest::SteerNow { text, images } => {
                let wire = self.wire.clone();
                self.submit_to(&wire, text, images, Sending::Now);
                return;
            }
            request => request,
        };
        if self.closed {
            self.handle_closed(request);
            return;
        }
        // While a session opens, the first one or one a switch asked for
        // (`/new`, an external agent's pick, a resume), requests wait for
        // it: a prompt typed meanwhile goes where the user is headed, not
        // to the session being left. Dialog answers run at once: opening
        // a session can be what waits on them. A stop with nothing
        // waiting is for the run of the session being left. With no
        // session on its way, as after the first failed, requests run as
        // they come, so `/new` or a resume can open one, and those for
        // the session are answered here.
        let opening = self.pending_new.is_some()
            || self.pending_open.is_some()
            || self.pending_clone.is_some();
        let leaving_run = matches!(request, RunRequest::Cancel { .. })
            && !self.wire.is_empty()
            && !self.unadopted.iter().any(cancellable);
        if opening
            && !leaving_run
            && !self.for_a_child(&request)
            && !matches!(
                request,
                RunRequest::ResolvePermission { .. }
                    | RunRequest::AnswerQuestion { .. }
                    | RunRequest::DeleteSession(_)
                    | RunRequest::ForkSessionFile(_)
            )
        {
            self.hold_unadopted(request);
            return;
        }
        if self.wire.is_empty() && needs_session(&request) {
            self.without_session(request);
            return;
        }
        if let RunRequest::Submit { session, .. } = &request
            && self.route_of(*session).as_deref() == Some(self.wire.as_str())
            && let Some(switch) = self.mode_switch.as_mut()
        {
            switch.held.push(request);
            return;
        }
        if self.refuse_external_request(&request) {
            return;
        }
        match request {
            RunRequest::Submit {
                text,
                images,
                queue,
                session,
            } => match self.route_of(session) {
                Some(wire) => {
                    let how = if queue {
                        Sending::Queue
                    } else {
                        Sending::Steer
                    };
                    self.submit_to(&wire, text, images, how);
                }
                None => self.return_prompt(
                    session.unwrap_or(self.app_session),
                    submission_content(text, &images),
                    queue,
                    GONE_AGENT.to_owned(),
                ),
            },
            RunRequest::Cancel { session } => self.cancel_of(session),
            RunRequest::RecallPrompt { session, delivery } => self.recall_of(session, delivery),
            RunRequest::SwitchModel(model) => {
                // An external agent is a different backend, not a
                // model: it opens as a session of its own, like the
                // desktop's new-session pick, and leaving one for a
                // kage model opens a kage session.
                if external_agent(&model).is_some() || self.external().is_some() {
                    self.open_on(model);
                } else {
                    self.model.clone_from(&model);
                    self.set_option("model", &model);
                }
            }
            RunRequest::ResolvePermission {
                request_id,
                decision,
            } => self.resolve_permission(request_id, decision),
            RunRequest::AnswerQuestion {
                request_id,
                answers,
            } => self.answer_question(request_id, answers),
            RunRequest::CycleThinkingLevel => self.cycle_thinking(),
            RunRequest::SetThinkingLevel(level) => {
                self.set_option("thinking", thinking_value(&level));
            }
            RunRequest::SetPermissionMode(mode) => {
                let value = match mode {
                    Some(kage_core::permissions::PermissionAction::Ask) => "ask",
                    Some(kage_core::permissions::PermissionAction::Deny) => "deny",
                    Some(kage_core::permissions::PermissionAction::Allow) => "allow",
                    None => "default",
                };
                self.store
                    .client()
                    .set_config_option(&self.wire, "mode", value);
            }
            RunRequest::PlanMode { on } => {
                self.store.client().set_config_option(
                    &self.wire,
                    "mode",
                    if on { "plan" } else { "default" },
                );
            }
            // Reached only when the session stopped being external
            // between the App's request and this dispatch.
            RunRequest::SetModeValue { .. } => {}
            RunRequest::SwarmMode { on } => {
                self.set_option("swarm", if on { "on" } else { "off" });
            }
            RunRequest::SetGoal { goal } => {
                self.set_option("goal", goal.as_deref().unwrap_or(""));
            }
            RunRequest::CompactNow => {
                self.store.client().compact_session(&self.wire);
            }
            RunRequest::ExportSession(path) => {
                self.pending_export = path;
                self.store.client().export_session(&self.wire);
            }
            RunRequest::InvokePluginCommand { name, args } => {
                self.invoke_plugin_command(&name, &args);
            }
            RunRequest::InvokeKeymap { id } => self.invoke_keymap(id),
            RunRequest::RunShell(command) => {
                self.store.client().shell(&self.wire, &command);
            }
            RunRequest::UndoSession => {
                self.store.client().undo_session(&self.wire);
            }
            RunRequest::ListPrompts => {
                self.store.client().session_prompts(&self.wire);
            }
            RunRequest::SessionUsage => {
                self.usage_request = Some(self.store.client().session_usage(&self.wire));
            }
            RunRequest::LoadHistory { session } => self.load_history(session),
            RunRequest::Rewind { at } => {
                self.store
                    .client()
                    .rewind_session(&self.wire, None, Some(at));
            }
            RunRequest::Image { action, path, .. } => self.request_media(true, action, path),
            RunRequest::Media { action, path, .. } => self.request_media(false, action, path),
            RunRequest::CloneSession => {
                if self.running
                    || self.state_snapshot().working
                    || self.children.values().any(|child| child.running)
                {
                    self.notice(
                        NoticeLevel::Warning,
                        "clone: the session is busy".to_owned(),
                    );
                } else if self.pending_clone.is_none() {
                    self.pending_clone =
                        Some(self.store.client().fork_session(&self.wire, None, None));
                }
            }
            RunRequest::ForkSession { at } => {
                let at = (!at.is_empty()).then_some(at);
                self.store.client().fork_session(&self.wire, None, at);
            }
            RunRequest::ForkSessionFile(path) => match recorded_id(&path) {
                Some(id) => {
                    self.store.client().fork_session(&id, None, None);
                }
                None => self.notice(NoticeLevel::Error, format!("fork: {}", path.display())),
            },
            RunRequest::DeleteSession(path) => match recorded_id(&path) {
                Some(id) => {
                    self.store.client().delete_session(&id);
                }
                None => self.notice(NoticeLevel::Error, format!("delete: {}", path.display())),
            },
            RunRequest::RestartMcp(server) => {
                self.store.client().restart_mcp(&self.wire, &server);
            }
            RunRequest::NewSession => {
                self.stop_for_switch();
                self.request_new_session();
            }
            RunRequest::ResumeSession(path) => self.open_recorded(&path),
            RunRequest::SwitchSession(SwitchTarget::Session(target)) => {
                match super::support::resolve_switch_target(&target) {
                    Ok(path) => self.open_recorded(&path),
                    Err(error) => self.notice(NoticeLevel::Error, error),
                }
            }
            RunRequest::RefreshProviders => self.refresh_providers(),
            RunRequest::ReloadPlugins => {
                if self.plugins.is_some() {
                    self.run_command(CommandJob::Reload);
                } else {
                    self.notice(NoticeLevel::Warning, "no plugins are loaded".to_owned());
                }
            }
            other => self.refuse(&other),
        }
    }

    /// Answers a request for the session while none is open: a prompt
    /// goes back to the composer, a stop has nothing to stop, a model
    /// pick opens the next session and the rest is refused.
    fn without_session(&mut self, request: RunRequest) {
        match request {
            RunRequest::Submit {
                text,
                images,
                queue,
                session,
            } => self.return_prompt(
                session.unwrap_or(self.app_session),
                submission_content(text, &images),
                queue,
                NO_SESSION.to_owned(),
            ),
            RunRequest::Cancel { .. } => {}
            RunRequest::SwitchModel(model) => {
                self.notice(NoticeLevel::Info, format!("{model} opens the next session"));
                self.model = model;
            }
            _ => self.notice(NoticeLevel::Warning, NO_SESSION.to_owned()),
        }
    }

    /// Whether `request` steers, recalls from or stops one of the
    /// agents of the session on screen, which run on whatever session
    /// opens meanwhile.
    fn for_a_child(&self, request: &RunRequest) -> bool {
        let session = match request {
            RunRequest::Submit { session, .. }
            | RunRequest::Cancel { session }
            | RunRequest::RecallPrompt { session, .. } => *session,
            _ => None,
        };
        session.is_some_and(|app| app != self.app_session)
    }

    /// The wire id a prompt or stop aims at: the main session for
    /// `None` or the main App id, the mapped child otherwise. `None`
    /// means an id nothing owns, never a fallback to the main run.
    fn route_of(&self, session: Option<SessionId>) -> Option<String> {
        match session {
            None => Some(self.wire.clone()),
            Some(app) if app == self.app_session => Some(self.wire.clone()),
            Some(app) => self.wire_of(app),
        }
    }

    /// Records a landed older-history page and shows it. Only the page
    /// the session is still waiting for lands: one from before a reset
    /// or a new opening window is dropped, so it cannot enter a
    /// transcript it no longer describes.
    fn land_history_page(
        &mut self,
        request: u64,
        session_id: &str,
        updates: &[SessionUpdate],
        cursor: Option<u64>,
    ) {
        self.history_requests.remove(&request);
        if !self.store.finish_history_load(session_id, request, cursor) {
            return;
        }
        self.store.prepend_history(session_id, updates, cursor);
        if session_id == self.wire {
            self.feed.wake();
            self.hand_buffer();
        }
    }

    /// Asks the host for the next older page of `session`'s
    /// transcript, unless one is already in flight or the start was
    /// reached.
    fn load_history(&mut self, session: Option<SessionId>) {
        let Some(wire) = self.route_of(session) else {
            return;
        };
        if wire.is_empty() || !self.store.begin_history_load(&wire) {
            return;
        }
        let cursor = self.store.history_cursor(&wire);
        let request = self
            .store
            .client()
            .session_history(&wire, cursor, HISTORY_PAGE);
        self.store.record_history_request(&wire, request);
        self.history_requests.insert(request, wire);
    }

    /// Cancels a child's run, or the wire session's with every agent
    /// under it.
    fn cancel_of(&mut self, session: Option<SessionId>) {
        match self.route_of(session) {
            Some(wire) if wire == self.wire => {
                if let Some(surface) = &self.plugins {
                    surface.cancel_turn();
                }
                self.store.client().cancel(&self.wire);
            }
            Some(wire) => self.store.client().cancel(&wire),
            None => self.notice(NoticeLevel::Warning, GONE_AGENT.to_owned()),
        }
    }

    /// Sends a prompt to `wire`: steering while its run is in
    /// flight, plain otherwise, and the echo published on the App
    /// session that asked.
    fn submit_to(
        &mut self,
        wire: &str,
        text: String,
        images: Vec<kage_tui::image::AttachedImage>,
        how: Sending,
    ) {
        let queue = how == Sending::Queue;
        if wire != self.wire {
            let live = self
                .children
                .get(wire)
                .is_some_and(|track| track.running && !track.ended);
            let refusal = if queue {
                Some("subagents accept live steering only; queued prompts are not supported")
            } else if !live {
                Some("that agent has finished; only a running agent can be steered")
            } else {
                None
            };
            if let Some(message) = refusal {
                self.return_prompt(
                    self.app_of(wire).unwrap_or(self.app_session),
                    submission_content(text, &images),
                    queue,
                    message.to_owned(),
                );
                return;
            }
        }
        let _ = crate::history::append(&text);
        let blocks = self.prompt_blocks(text, images);
        if wire != self.wire {
            if let Err(error) = self.store.client().steer(wire, blocks.clone()) {
                self.return_prompt(
                    self.app_of(wire).unwrap_or(self.app_session),
                    content_of(&blocks),
                    false,
                    match error {
                        kage_client::SteerError::NotRunning => {
                            "that agent is no longer running".to_owned()
                        }
                        kage_client::SteerError::NotAdvertised => {
                            "the host does not support live steering".to_owned()
                        }
                    },
                );
            }
            return;
        }
        match how {
            Sending::Queue => {
                self.store.client().prompt(wire, blocks);
                return;
            }
            // The host stops the run and runs the prompt next in one
            // step. An external agent knows no such delivery: the prompt
            // goes ahead of this client's queue, then the stop, and the
            // run's end sends it.
            Sending::Now => {
                if self.external_agent_of(wire).is_none() {
                    self.store.client().interrupt(wire, blocks);
                } else if let kage_client::PromptOutcome::Queued =
                    self.store.client().prompt_first(wire, blocks)
                {
                    self.cancel_of(None);
                }
                return;
            }
            Sending::Steer => {}
        }
        // Steering joins the run in flight; anything else goes plain,
        // which queues while a run is in flight and starts one
        // otherwise. An external session cannot be steered: its agent
        // owns the turn, so the prompt goes plain and the host decides.
        let running = self
            .store
            .state()
            .session(wire)
            .is_some_and(|session| session.running);
        if running
            && self.external_agent_of(wire).is_none()
            && self.store.client().steer(wire, blocks.clone()).is_ok()
        {
            return;
        }
        self.store.client().prompt(wire, blocks);
    }

    /// `text` and `images` as the blocks of a `session/prompt`, with a
    /// word about attachments that cannot ride the ACP link.
    fn prompt_blocks(
        &mut self,
        text: String,
        images: Vec<kage_tui::image::AttachedImage>,
    ) -> Vec<ContentBlock> {
        let mut blocks = Vec::new();
        if !text.is_empty() || images.is_empty() {
            blocks.push(ContentBlock::Text(TextContent { text }));
        }
        let mut dropped = 0usize;
        for image in images {
            match &image.source {
                MediaSource::Base64 { data } => blocks.push(ContentBlock::Image(BlobContent {
                    data: data.clone(),
                    mime_type: image.mime.clone(),
                    uri: None,
                })),
                MediaSource::Url { url } => blocks.push(ContentBlock::Image(BlobContent {
                    data: String::new(),
                    mime_type: image.mime.clone(),
                    uri: Some(url.clone()),
                })),
                // Bytes the session blob store holds: this side has no
                // store, so the attachment cannot ride the link.
                MediaSource::Blob { .. } => dropped += 1,
            }
        }
        if dropped > 0 {
            let (noun, verb) = if dropped == 1 {
                ("attachment", "was")
            } else {
                ("attachments", "were")
            };
            self.notice(
                NoticeLevel::Warning,
                format!("{dropped} {noun} cannot ride the ACP link and {verb} dropped"),
            );
        }
        blocks
    }

    /// Whether a stop-and-send can stop the main session's run and send
    /// at once: the connection is up, the session is settled, a run is
    /// in flight, and no mode switch holds its prompts.
    fn can_stop_and_send(&self) -> bool {
        !self.closed
            && !self.wire.is_empty()
            && self.pending_new.is_none()
            && self.pending_open.is_none()
            && self.pending_clone.is_none()
            && self.mode_switch.is_none()
            && self
                .store
                .state()
                .session(&self.wire)
                .is_some_and(|session| session.running)
    }

    /// Returns a refused submission to the composer instead of silently
    /// dropping it when its child session cannot accept the prompt.
    fn return_prompt(
        &mut self,
        app: SessionId,
        content: Vec<kage_core::Content>,
        queue: bool,
        message: String,
    ) {
        self.publish_on(
            app,
            HostEvent::PromptWithdrawn {
                delivery: if queue {
                    Delivery::Queue
                } else {
                    Delivery::Steer
                },
                content: Some(content),
            },
        );
        self.notice(NoticeLevel::Warning, message);
    }

    /// Recalls only main-session prompts. Child steering is live-only
    /// and cannot withdraw an unrelated prompt from the main session.
    fn recall_of(&mut self, session: Option<SessionId>, delivery: Delivery) {
        if self.route_of(session).is_some_and(|wire| wire == self.wire) {
            self.recall(delivery);
        } else {
            self.notice(
                NoticeLevel::Warning,
                "subagent steering cannot be recalled".to_owned(),
            );
        }
    }

    fn prompt_withdrawn(
        &mut self,
        request: u64,
        session: &str,
        delivery: PromptDelivery,
        blocks: &[ContentBlock],
    ) {
        let recalled = self.recalls.remove(&request);
        if session != self.wire {
            return;
        }
        let content = (!blocks.is_empty()).then(|| content_of(blocks));
        if content.is_some()
            && let Some(id) = recalled
        {
            self.held.retain(|held| held != &id);
            self.prompts.remove(&id);
        }
        self.publish(HostEvent::PromptWithdrawn {
            delivery: match delivery {
                PromptDelivery::Steer => Delivery::Steer,
                PromptDelivery::Queue => Delivery::Queue,
                PromptDelivery::Interrupt => Delivery::Interrupt,
            },
            content,
        });
    }

    fn recall(&mut self, delivery: Delivery) {
        if !self.recalls.is_empty() {
            return;
        }
        let queued = self.store.state().session(&self.wire).and_then(|session| {
            session
                .queue
                .last()
                .map(|prompt| (session.queue.len() - 1, prompt.prompt.clone()))
        });
        if let Some((index, blocks)) = queued {
            self.store.client().withdraw_queued(&self.wire, index);
            self.publish(HostEvent::PromptWithdrawn {
                delivery,
                content: Some(content_of(&blocks)),
            });
        } else if delivery == Delivery::Steer && self.external().is_none() {
            let request = self
                .store
                .client()
                .withdraw_prompt(&self.wire, PromptDelivery::Steer);
            if let Some(id) = self.held.last() {
                self.recalls.insert(request, id.clone());
            }
        } else {
            self.publish(HostEvent::PromptWithdrawn {
                delivery,
                content: None,
            });
        }
    }

    fn resolve_permission(
        &mut self,
        request_id: kage_core::protocol::RequestId,
        decision: kage_tui::PermissionDecision,
    ) {
        let Some((session, wire_id)) = self.ask_ids.get(&request_id.0).cloned() else {
            return;
        };
        let answer = match decision {
            kage_tui::PermissionDecision::AllowOnce => PermissionDecision::Allow,
            kage_tui::PermissionDecision::AllowSession
            | kage_tui::PermissionDecision::AllowAlways => {
                let has_always = self
                    .store
                    .state()
                    .session(&session)
                    .and_then(|session| {
                        session
                            .permissions
                            .iter()
                            .find(|ask| ask.request_id == wire_id)
                    })
                    .is_some_and(|ask| ask.option_of(PermissionOptionKind::AllowAlways).is_some());
                if has_always {
                    PermissionDecision::AllowAlways
                } else {
                    PermissionDecision::Allow
                }
            }
            kage_tui::PermissionDecision::Deny => PermissionDecision::Reject,
        };
        self.store
            .client()
            .reply_permission(&session, wire_id, &answer);
    }

    /// Answers the one question each wire ask carries. A row picks the
    /// matching `choice-<n>` option; the written answer rides the
    /// `_meta.kage.question` channel either way, and an empty row
    /// cancels.
    fn answer_question(
        &mut self,
        request_id: kage_core::protocol::RequestId,
        answers: Option<Vec<Vec<String>>>,
    ) {
        let Some((session, wire_id)) = self.ask_ids.get(&request_id.0).cloned() else {
            return;
        };
        let row = answers.and_then(|rows| rows.into_iter().next());
        let Some(row) = row.filter(|row| !row.is_empty()) else {
            self.store
                .client()
                .reply_permission(&session, wire_id, &PermissionDecision::Cancel);
            return;
        };
        let option_id = self
            .store
            .state()
            .session(&session)
            .and_then(|session| {
                session
                    .permissions
                    .iter()
                    .find(|ask| ask.request_id == wire_id)
            })
            .and_then(|ask| ask.question.as_ref())
            .and_then(|prompt| {
                row.iter()
                    .find_map(|label| {
                        prompt
                            .options
                            .iter()
                            .position(|choice| &choice.label == label)
                    })
                    .map(|index| format!("choice-{index}"))
            })
            .unwrap_or_else(|| "skip".to_owned());
        let answer = PermissionDecision::Answer {
            option_id,
            answer: row,
        };
        self.store
            .client()
            .reply_permission(&session, wire_id, &answer);
    }

    fn cycle_thinking(&mut self) {
        let current = {
            let Some(session) = self.store.state().session(&self.wire) else {
                return;
            };
            let Some(option) = session
                .config_options
                .iter()
                .find(|option| option.id == "thinking")
            else {
                self.notice(
                    NoticeLevel::Warning,
                    "this model has no thinking levels".to_owned(),
                );
                return;
            };
            let ladder: Vec<String> = option
                .options
                .iter()
                .map(|choice| choice.value.clone())
                .filter(|value| value != "auto")
                .collect();
            if ladder.is_empty() {
                self.notice(
                    NoticeLevel::Warning,
                    "this model has no thinking levels".to_owned(),
                );
                return;
            }
            Some(match option.current_value.as_str() {
                "" | "auto" => ladder[0].clone(),
                value => ladder.iter().position(|level| level == value).map_or_else(
                    || ladder[0].clone(),
                    |index| ladder[(index + 1) % ladder.len()].clone(),
                ),
            })
        };
        if let Some(next) = current {
            self.set_option("thinking", &next);
        }
    }

    /// Replays a recorded session: the wire id is the file stem, and
    /// the replay folds into a fresh buffer once the agent answers.
    /// The App stays on its current session until that answer adopts
    /// the new one, so a failed load loses nothing.
    fn open_recorded(&mut self, path: &Path) {
        let Some(id) = path
            .file_stem()
            .and_then(std::ffi::OsStr::to_str)
            .map(str::to_owned)
        else {
            self.notice(
                NoticeLevel::Error,
                "that session has no id to open".to_owned(),
            );
            return;
        };
        if self.pending_open.as_ref().is_some_and(|open| open.id == id) || id == self.wire {
            return;
        }
        self.stop_for_switch();
        let servers = self.recorded_servers(&id, path);
        self.load_recorded(id, &servers);
    }

    /// Loads recorded session `id` with MCP `servers` into a fresh client
    /// session, to be adopted once the agent answers.
    fn load_recorded(&mut self, id: String, servers: &[McpServer]) {
        self.store.reset_session(&id);
        self.shells.remove(&id);
        let meta = self.load_meta();
        let (request, _) = self
            .store
            .client()
            .load_session(&id, &self.cwd, servers, Some(meta));
        self.pending_open = Some(PendingOpen {
            id,
            request,
            bootstrap: false,
        });
    }

    fn models_changed(&self, providers: Vec<kage_client::wire::ModelProvider>) {
        let mut choices = Vec::new();
        for provider in providers {
            for model in provider.models {
                let badge = if model.id == self.model { '*' } else { ' ' };
                choices.push(
                    kage_tui::PickItem::simple(model.id)
                        .with_label(model.name)
                        .with_group(&provider.name)
                        .with_badge(badge),
                );
            }
        }
        choices.extend(self.external_choices.iter().cloned());
        let _ = self.model_updates.send(choices);
    }

    fn media_read(&mut self, request: u64, session: &str, mime: &str, data: &str, sha256: &str) {
        let Some((action, path)) = self.pending_media.remove(&request) else {
            return;
        };
        match action {
            ImageAction::Save => {
                self.store
                    .client()
                    .image_save(session, sha256, path.as_deref());
            }
            ImageAction::Open => {
                use base64::Engine as _;
                let result = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map_err(|error| format!("cannot decode media: {error}"))
                    .and_then(|bytes| (self.media_opener)(mime, &bytes));
                match result {
                    Ok(path) => {
                        self.notice(NoticeLevel::Info, format!("opened {}", path.display()));
                    }
                    Err(error) => self.notice(NoticeLevel::Error, error),
                }
            }
        }
    }

    fn request_media(&mut self, image_only: bool, action: ImageAction, path: Option<PathBuf>) {
        let Ok(path) = path
            .map(PathBuf::into_os_string)
            .map(std::ffi::OsString::into_string)
            .transpose()
        else {
            self.notice(
                NoticeLevel::Error,
                "the media save path is not UTF-8".to_owned(),
            );
            return;
        };
        let request = match action {
            ImageAction::Save => self.store.client().media_metadata(&self.wire, image_only),
            ImageAction::Open => self.store.client().media_read(&self.wire, image_only),
        };
        self.pending_media.insert(request, (action, path));
    }

    fn refresh_providers(&mut self) {
        let request = self.store.client().providers_reload();
        self.operational_requests.insert(request);
        self.store.client().models_list();
        if let Some(registry) = (self.rebuild_models)() {
            self.registry = registry;
        }
    }

    fn recorded_servers(&mut self, id: &str, path: &Path) -> Vec<McpServer> {
        if let Some(agent) = recorded_external_agent(path) {
            self.external.insert(id.to_owned(), agent);
        }
        if self.external_agent_of(id).is_some() {
            Vec::new()
        } else {
            self.mcp_servers()
        }
    }

    fn refuse(&mut self, request: &RunRequest) {
        let what = match request {
            RunRequest::SwitchSession(SwitchTarget::PendingFork(_)) => "that switch",
            _ => "that command",
        };
        self.notice(
            NoticeLevel::Error,
            format!("{what} is not available over the ACP link yet"),
        );
    }

    fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let mut held = std::mem::take(&mut self.unadopted);
        if let Some(switch) = self.mode_switch.take() {
            held.extend(switch.held);
        }
        self.return_held(held, DETACHED);
        // A tool call the agent left running must not run on: the
        // surface's next execute sees the flag at once.
        if let Some(surface) = &self.plugins {
            surface.cancel.cancel();
        }
        self.store.interrupt_running();
        let children: Vec<String> = self.children.keys().cloned().collect();
        for wire in children {
            self.end_child(&wire, RunOutcome::Cancelled);
        }
        if self.running {
            self.running = false;
            let outcome = RunOutcome::Cancelled;
            let _ = self.recorder.send((self.model.clone(), outcome.clone()));
            self.publish(HostEvent::RunEnded { outcome });
        }
        // No update will finish a shell command the agent was running.
        if self.shells.values().any(|running| !running.is_empty()) {
            self.shells.clear();
            let state = self.state_snapshot();
            self.update_ui_slot(|ui| ui.state = state.clone());
            self.publish(HostEvent::StateChanged { state });
        }
        // No card survives a dead agent: the asks can never be
        // answered now.
        self.close_ask_cards();
        self.dialogs.clear();
        self.dialog_shown.clear();
        // The agent's last stderr lines say why it died, when it said
        // anything.
        let mut text = DETACHED.to_owned();
        let stderr = self.transport.stderr_tail();
        if !stderr.trim().is_empty() {
            text.push_str(": ");
            text.push_str(stderr.trim_end());
        }
        self.notice(NoticeLevel::Error, text);
    }

    fn publish(&mut self, event: impl Into<kage_core::protocol::Event>) {
        self.publish_on(self.app_session, event);
    }

    /// Publishes an envelope on `session`'s App view: the main
    /// session's id for the wire session, a child's mapped id for one
    /// of its subagents.
    fn publish_on(&mut self, session: SessionId, event: impl Into<kage_core::protocol::Event>) {
        let event = event.into();
        // The one-shot warning is for engine sessions on the `acp`
        // provider; an external session's `acp:<name>` model is the
        // agent pick, not that provider.
        let warning = if session == self.app_session
            && self.external_agent_of(&self.wire).is_none()
            && let kage_core::protocol::Event::Host(HostEvent::StateChanged { state }) = &event
            && self.warned_model.as_deref() != Some(state.model.as_str())
        {
            self.warned_model = Some(state.model.clone());
            support::legacy_acp_warning(&state.model)
        } else {
            None
        };
        self.seq += 1;
        let _ = self.events.send(Envelope {
            session,
            seq: self.seq,
            event,
        });
        if let Some(warning) = warning {
            self.notice(NoticeLevel::Error, warning.to_owned());
        }
    }

    /// Feeds the runtime's UI-state slot the way the engine path's
    /// bus subscriber does, so plugin widgets and slots read the
    /// session's current shape.
    fn update_ui_slot(&self, f: impl FnOnce(&mut kage_plugin::UiState)) {
        let Some(surface) = self.plugins.as_ref() else {
            return;
        };
        let ui = surface.runtime.slots().ui_state();
        f(&mut lock(&ui));
    }

    fn notice(&mut self, level: NoticeLevel, text: String) {
        self.toast(level, text);
    }

    fn conversation_notice(&mut self, level: NoticeLevel, text: String) {
        self.publish(HostEvent::Notice {
            level,
            text,
            transient: false,
        });
    }

    /// Counts a user shell command of `wire` in while it runs and out
    /// once it finished, and shows the App the state it leaves when
    /// `wire` is the session on screen. A run's first update carries no
    /// output yet, so two runs of one command count twice.
    fn track_shell(&mut self, wire: &str, update: &kage_acp::acp::ShellUpdate) {
        let shells = self.shells.entry(wire.to_owned()).or_default();
        let running = shells.iter().position(|command| *command == update.command);
        let starts = update.tail.as_deref().is_none_or(str::is_empty);
        match (update.finished, running) {
            (true, Some(index)) => {
                shells.remove(index);
            }
            (false, None) => shells.push(update.command.clone()),
            (false, Some(_)) if starts => shells.push(update.command.clone()),
            _ => return,
        }
        if wire != self.wire {
            return;
        }
        let state = self.state_snapshot();
        self.update_ui_slot(|ui| ui.state = state.clone());
        self.publish(HostEvent::StateChanged { state });
    }

    /// Answers the App's undo, rewind, prompt list, fork and delete as
    /// the engine path did. A prompt list about a session the App left
    /// is dropped, but the prompt an undo or rewind removed there still
    /// goes back to the editor: it is the user's text.
    fn session_op_answered(&mut self, change: Change) {
        match change {
            Change::Undone { session_id, prompt } => {
                let prompt = (!prompt.is_empty()).then(|| content_of(&prompt));
                if session_id == self.wire {
                    self.publish(HostEvent::Undone { prompt });
                } else if prompt.is_some() {
                    self.publish(HostEvent::Undone { prompt });
                    self.notice(
                        NoticeLevel::Info,
                        format!(
                            "the undo of session {} finished after you left it; \
                             its prompt is in the editor",
                            session_id.get(..8).unwrap_or(&session_id)
                        ),
                    );
                }
            }
            Change::Prompts {
                session_id,
                prompts,
            } if session_id == self.wire => {
                let prompts = prompts
                    .into_iter()
                    .map(|prompt| kage_core::protocol::PastPrompt {
                        at: prompt.at,
                        prompt: content_of(&prompt.prompt),
                    })
                    .collect();
                self.publish(HostEvent::PromptList { prompts });
            }
            Change::Forked { to, .. } => self.toast(
                NoticeLevel::Success,
                format!("forked into {}", to.get(..8).unwrap_or(&to)),
            ),
            Change::Deleted { .. } => {
                self.toast(NoticeLevel::Success, "session deleted".to_owned());
            }
            _ => {}
        }
    }

    fn toast(&mut self, level: NoticeLevel, text: String) {
        self.publish(HostEvent::Notice {
            level,
            text,
            transient: true,
        });
    }

    /// Runs a plugin command the App asked for. Hosting the plugins
    /// runs it on the command thread, where its handler's dialogs ride
    /// the App's dialog channel and the output comes back as a notice;
    /// otherwise the agent, which hosts them, is asked over the wire.
    fn invoke_plugin_command(&mut self, name: &str, args: &str) {
        if self.plugins.is_none() {
            // Without a session open it runs at project scope.
            let session = (!self.wire.is_empty()).then_some(self.wire.as_str());
            self.store
                .client()
                .ui_command(&self.cwd, name, args, session);
            return;
        }
        self.run_command(CommandJob::Command {
            name: name.to_owned(),
            args: args.to_owned(),
        });
    }

    /// Runs a key mapping's handler the way
    /// [`Self::invoke_plugin_command`] runs a command.
    fn invoke_keymap(&mut self, id: u64) {
        if self.plugins.is_none() {
            let session = (!self.wire.is_empty()).then_some(self.wire.as_str());
            self.store.client().ui_keymap(&self.cwd, id, session);
            return;
        }
        self.run_command(CommandJob::Keymap(id));
    }

    /// Hands `job` to the command thread, starting it on first use.
    fn run_command(&mut self, job: CommandJob) {
        if self.command_jobs.is_none() {
            let Some(runtime) = self.plugins.as_ref().map(|s| Arc::clone(&s.runtime)) else {
                return;
            };
            self.command_jobs = start_command_worker(
                runtime,
                self.dialog_tx.clone(),
                self.feed.wake.clone(),
                self.command_notices_tx.clone(),
                Reload {
                    dir: self.plugins_dir.clone(),
                    workdir: PathBuf::from(&self.cwd),
                    refresh: self.plugin_refresh.clone(),
                },
            );
        }
        let sent = self
            .command_jobs
            .as_ref()
            .is_some_and(|jobs| jobs.send(job).is_ok());
        if !sent {
            self.command_jobs = None;
            self.notice(
                NoticeLevel::Error,
                "the plugin command thread is not running".to_owned(),
            );
        }
    }
}

/// A plugin command or key mapping this TUI hosts, or a reload of
/// its plugins.
enum CommandJob {
    /// The command `name` with its raw `args`.
    Command { name: String, args: String },
    /// The key mapping with this id.
    Keymap(u64),
    /// Read the plugins from disk again.
    Reload,
}

/// What the command thread reports to the pump.
enum CommandNote {
    /// Output explicitly returned by a command for the conversation.
    Notice(NoticeLevel, String),
    /// Operational feedback retained in notification history.
    Notification(NoticeLevel, String),
    /// The plugins reloaded, so the agent reads their registrations
    /// again.
    Reloaded,
}

/// What a plugin reload on the command thread needs: where the plugins
/// live, the workdir whose layered config holds the grants, and where
/// the App takes the new surfaces.
struct Reload {
    dir: Option<PathBuf>,
    workdir: PathBuf,
    refresh: mpsc::Sender<PluginRefresh>,
}

/// Reads the plugins from disk again and republishes what they
/// contribute: block renderers, then commands, widgets and completions
/// to the App. Reports the outcome, and `Reloaded` once the runtime
/// holds the new registrations.
fn reload_plugins(
    runtime: &PluginRuntime,
    reload: &Reload,
    wake: Option<&crossbeam_channel::Sender<()>>,
    notes: &crossbeam_channel::Sender<CommandNote>,
) {
    let grants = match kage_core::config::Config::load_layered(&reload.workdir) {
        Ok(config) => config.plugins.capabilities,
        Err(err) => {
            let _ = notes.send(CommandNote::Notification(
                NoticeLevel::Error,
                format!("plugin reload: {err}"),
            ));
            return;
        }
    };
    if let Err(err) = runtime.set_capabilities(grants) {
        let _ = notes.send(CommandNote::Notification(
            NoticeLevel::Error,
            format!("plugin reload: {err}"),
        ));
        return;
    }
    let report = runtime.reload_all(reload.dir.as_deref());
    register_block_renderers(runtime);
    let _ = reload.refresh.send(PluginRefresh {
        commands: snapshot_plugin_commands(runtime),
        widgets: runtime.registered_widgets(),
        autocomplete: runtime.registered_autocomplete_providers(),
        models: Vec::new(),
    });
    if let Some(wake) = wake {
        let _ = wake.try_send(());
    }
    let report = match report {
        Ok(report) => report,
        Err(err) => {
            let _ = notes.send(CommandNote::Notification(
                NoticeLevel::Error,
                format!("plugin reload: {err}"),
            ));
            return;
        }
    };
    let init = match report.init {
        Some(Ok(())) => ", init.lua ok",
        Some(Err(_)) => ", init.lua failed",
        None => "",
    };
    let failed = !report.failed.is_empty()
        || !report.keymap_errors.is_empty()
        || matches!(report.init, Some(Err(_)));
    let summary = if report.failed.is_empty() {
        format!("plugins reloaded ({} loaded{init})", report.loaded.len())
    } else {
        format!(
            "plugins reloaded ({} ok, {} failed{init})",
            report.loaded.len(),
            report.failed.len()
        )
    };
    let _ = notes.send(CommandNote::Notification(
        if failed {
            NoticeLevel::Warning
        } else {
            NoticeLevel::Success
        },
        summary,
    ));
    let _ = notes.send(CommandNote::Reloaded);
}

/// Starts the thread that runs this TUI's plugin commands and key
/// mappings one at a time, so a handler waiting on a dialog or slow Lua
/// never stalls the pump. Dialogs go to the App on `dialog_tx` with a
/// `wake`; what a handler reports comes back on `notices`.
fn start_command_worker(
    runtime: Arc<PluginRuntime>,
    dialog_tx: mpsc::Sender<PluginDialog>,
    wake: Option<crossbeam_channel::Sender<()>>,
    notices: crossbeam_channel::Sender<CommandNote>,
    reload: Reload,
) -> Option<crossbeam_channel::Sender<CommandJob>> {
    let (jobs, queue) = crossbeam_channel::unbounded::<CommandJob>();
    let dialog_wake = wake.clone();
    let show = move |dialog: PluginDialog| {
        let shown = dialog_tx.send(dialog).is_ok();
        if let Some(wake) = &dialog_wake {
            let _ = wake.try_send(());
        }
        shown
    };
    thread::Builder::new()
        .name("kage-acp-commands".to_owned())
        .spawn(move || {
            for job in queue {
                let mut errors = |text| {
                    let _ = notices.send(CommandNote::Notice(NoticeLevel::Error, text));
                };
                let output = match job {
                    CommandJob::Command { name, args } => {
                        let command = runtime
                            .registered_command_overrides()
                            .into_iter()
                            .chain(runtime.registered_commands())
                            .find(|command| command.name() == name);
                        if let Some(command) = command {
                            run_bridged_command(&runtime, &command, &args, &show, &mut errors)
                        } else {
                            errors(format!("no plugin command: {name}"));
                            None
                        }
                    }
                    CommandJob::Keymap(id) => run_bridged_keymap(&runtime, id, &show, &mut errors),
                    CommandJob::Reload => {
                        reload_plugins(&runtime, &reload, wake.as_ref(), &notices);
                        None
                    }
                };
                if let Some(output) = output.filter(|output| !output.text.is_empty()) {
                    let level = if output.is_error {
                        NoticeLevel::Error
                    } else {
                        NoticeLevel::Info
                    };
                    let _ = notices.send(CommandNote::Notice(level, output.text));
                }
            }
        })
        .ok()?;
    Some(jobs)
}

/// Watches the user configuration and asks for the providers again when
/// it changes, so the model picker lists a model the file now names.
/// The thread ends with the App's request channel.
fn watch_user_config(requests: mpsc::Sender<RunRequest>) {
    let Some(file) = kage_core::config::Config::default_path() else {
        return;
    };
    let _ = thread::Builder::new()
        .name("kage-config-watch".to_owned())
        .spawn(move || {
            let files = [file];
            let mut stamps = crate::config_watch::Stamps::default();
            stamps.changed(&files);
            loop {
                thread::sleep(crate::config_watch::POLL);
                if !stamps.changed(&files).is_empty()
                    && requests.send(RunRequest::RefreshProviders).is_err()
                {
                    return;
                }
            }
        });
}

/// Watches the plugins directory, `init.lua` and `lua/` for changes
/// and asks for a reload when a Lua file changes. The thread ends with
/// the App's request channel.
fn watch_plugins(
    dir: Option<PathBuf>,
    user: Option<PathBuf>,
    requests: mpsc::Sender<RunRequest>,
    sink: &kage_plugin::SharedHostLog,
) {
    let errors = sink.clone();
    let spawned = thread::Builder::new()
        .name("kage-plugin-watch".to_owned())
        .spawn(move || {
            let watcher = match kage_plugin::PluginWatcher::for_config(dir, user) {
                Ok(watcher) => watcher,
                Err(err) => {
                    lock(&errors).log(
                        kage_plugin::LogLevel::Error,
                        &format!("plugin watcher: {err}"),
                    );
                    return;
                }
            };
            loop {
                thread::sleep(Duration::from_millis(150));
                if watcher.poll() && requests.send(RunRequest::ReloadPlugins).is_err() {
                    return;
                }
            }
        });
    if let Err(err) = spawned {
        lock(sink).log(
            kage_plugin::LogLevel::Error,
            &format!("plugin watcher: {err}"),
        );
    }
}

/// The session and progress of a user shell command update.
fn shell_update(frame: &Frame) -> Option<(String, kage_acp::acp::ShellUpdate)> {
    let Frame::Notification { method, params } = frame else {
        return None;
    };
    if method != "session/update" || params["update"]["sessionUpdate"] != "_kage/shell" {
        return None;
    }
    match serde_json::from_value::<SessionNotification>(params.clone()).ok()? {
        SessionNotification {
            session_id,
            update: SessionUpdate::Shell(update),
        } => Some((session_id, update)),
        _ => None,
    }
}

/// The session and update of a compaction in `frame`.
fn compaction_update(frame: &Frame) -> Option<(String, kage_acp::acp::CompactionUpdate)> {
    let Frame::Notification { method, params } = frame else {
        return None;
    };
    if method != "session/update" || params["update"]["sessionUpdate"] != "_kage/compaction" {
        return None;
    }
    match serde_json::from_value::<SessionNotification>(params.clone()).ok()? {
        SessionNotification {
            session_id,
            update: SessionUpdate::Compaction(update),
        } => Some((session_id, update)),
        _ => None,
    }
}

/// The session of a tool call that completed in `frame`.
fn finished_tool_call(frame: &Frame) -> Option<String> {
    let Frame::Notification { method, params } = frame else {
        return None;
    };
    let update = &params["update"];
    let kind = update["sessionUpdate"].as_str()?;
    (method == "session/update"
        && matches!(kind, "tool_call" | "tool_call_update")
        && update["status"] == "completed")
        .then(|| params["sessionId"].as_str().map(str::to_owned))
        .flatten()
}

/// The session and servers of a `_kage/mcp_servers` update in `frame`.
fn mcp_servers_update(frame: &Frame) -> Option<(String, Vec<kage_core::protocol::McpServerInfo>)> {
    let Frame::Notification { method, params } = frame else {
        return None;
    };
    if method != "session/update" || params["update"]["sessionUpdate"] != "_kage/mcp_servers" {
        return None;
    }
    let session = params["sessionId"].as_str()?.to_owned();
    let servers = serde_json::from_value(params["update"]["servers"].clone()).ok()?;
    Some((session, servers))
}

/// The id of the recorded session at `path`: its file stem.
fn recorded_id(path: &Path) -> Option<String> {
    path.file_stem()?.to_str().map(str::to_owned)
}

/// The wire blocks of a prompt as the App's messages: text and the
/// media it can draw.
/// The App's usage report for a wire one.
fn usage_report(
    report: kage_client::wire::SessionUsageResponse,
) -> kage_core::protocol::UsageReport {
    kage_core::protocol::UsageReport {
        models: report
            .models
            .into_iter()
            .map(|row| kage_core::protocol::ModelUsage {
                model: row.model,
                tokens: kage_core::TokenUsage {
                    input: row.input,
                    output: row.output,
                    cache_read: row.cache_read,
                    cache_write: row.cache_write,
                },
                cost: row.cost,
                cost_status: Pump::cost_status_of(row.cost_status),
            })
            .collect(),
        prompts: report.prompts,
        tools: report
            .tools
            .into_iter()
            .map(|tool| (tool.tool, tool.calls))
            .collect(),
        compactions: report.compactions,
        model_ms: report.model_ms,
        busy_ms: report.busy_ms,
        started: report
            .started_at
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(&at).ok())
            .map(|at| at.with_timezone(&chrono::Utc)),
        edits: report
            .edits
            .into_iter()
            .map(|edit| kage_core::protocol::FileEdit {
                path: edit.path,
                added: edit.added,
                removed: edit.removed,
            })
            .collect(),
    }
}

fn content_of(blocks: &[ContentBlock]) -> Vec<Content> {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(Content::Text {
                text: text.text.clone(),
            }),
            ContentBlock::Image(blob) => Some(Content::Image {
                source: media_source(blob),
                mime: blob.mime_type.clone(),
            }),
            ContentBlock::Audio(blob) => Some(Content::Audio {
                source: media_source(blob),
                mime: blob.mime_type.clone(),
            }),
            _ => None,
        })
        .collect()
}

fn media_source(blob: &BlobContent) -> MediaSource {
    match blob.uri.as_deref() {
        Some(url) => MediaSource::Url {
            url: url.to_owned(),
        },
        None => MediaSource::Base64 {
            data: blob.data.clone(),
        },
    }
}

/// The original draft content of a submission that could not be sent.
fn submission_content(
    text: String,
    images: &[kage_tui::image::AttachedImage],
) -> Vec<kage_core::Content> {
    let mut content = Vec::new();
    if !text.is_empty() || images.is_empty() {
        content.push(kage_core::Content::Text { text });
    }
    content.extend(images.iter().map(|image| kage_core::Content::Image {
        source: image.source.clone(),
        mime: image.mime.clone(),
    }));
    content
}

/// The modality a child's media item carries, by MIME type.
fn media_kind(mime: &str) -> Modality {
    if mime.starts_with("audio/") {
        Modality::Audio
    } else if mime.starts_with("video/") {
        Modality::Video
    } else if mime == "application/pdf" {
        Modality::Pdf
    } else {
        Modality::Image
    }
}

/// The App's severity for a child notice's tone.
fn notice_level(tone: kage_client::wire::NoticeTone) -> NoticeLevel {
    match tone {
        kage_client::wire::NoticeTone::Info => NoticeLevel::Info,
        kage_client::wire::NoticeTone::Warn => NoticeLevel::Warning,
        kage_client::wire::NoticeTone::Error => NoticeLevel::Error,
        kage_client::wire::NoticeTone::Success => NoticeLevel::Success,
    }
}

/// The dialog the App shows for a `_kage/ui/dialog` ask, or `None`
/// when the kind is one this build cannot show.
fn plugin_dialog(ask: &DialogAsk, reply: mpsc::Sender<Option<Value>>) -> Option<PluginDialog> {
    match ask.kind.as_str() {
        "ui.select" => {
            let select = kage_plugin::ui::SelectRequest::from_payload(&ask.payload).ok()?;
            Some(PluginDialog::Select {
                title: select.title,
                items: select.items,
                reply,
            })
        }
        "ui.confirm" => {
            let confirm = kage_plugin::ui::ConfirmRequest::from_payload(&ask.payload).ok()?;
            Some(PluginDialog::Confirm {
                title: confirm.title,
                message: confirm.message,
                reply,
            })
        }
        "ui.input" => {
            let input = kage_plugin::ui::InputRequest::from_payload(&ask.payload).ok()?;
            Some(PluginDialog::Input {
                title: input.title,
                placeholder: input.placeholder,
                reply,
            })
        }
        "ui.editor" => {
            let editor = kage_plugin::ui::EditorRequest::from_payload(&ask.payload).ok()?;
            Some(PluginDialog::Editor {
                title: editor.title,
                prefill: editor.prefill,
                reply,
            })
        }
        _ => None,
    }
}

/// Which agent the TUI drives: the shared host of this user, or a
/// private host in this process when `--standalone`, `[host] share =
/// false`, a client configuration override, `KAGE_HTTP_DUMP`, a host
/// of another version, a host that cannot be started, or a platform
/// without the socket rules the shared one out.
///
/// A host that could not be reached also returns a notice for the TUI,
/// since the fallback was not asked for and every other client can then
/// only read its sessions.
fn choose_upstream(standalone: bool, workdir: &Path) -> (Upstream, Option<String>) {
    #[cfg(not(unix))]
    {
        let _ = (standalone, workdir);
        return (Upstream::Private, None);
    }
    #[cfg(unix)]
    {
        if standalone
            || !crate::user_host_config().share
            || kage_provider::dump::active()
            || kage_core::config::Config::env_overrides_active(workdir)
        {
            return (Upstream::Private, None);
        }
        match crate::host_client::connect() {
            Ok(stream) => (Upstream::Host(stream), None),
            Err(error) => (
                Upstream::Private,
                Some(format!(
                    "Using a private engine because the shared host is unavailable: \
                     {error}. Other kage clients can only read this session while it runs."
                )),
            ),
        }
    }
}

/// Runs the TUI over an ACP link to `kage rpc`, to the shared host's
/// socket, or to a private host in this process, on the recorded
/// session at `resume` when given. Returns the exit code once the user
/// quits.
#[expect(clippy::too_many_lines, reason = "one linear startup sequence")]
pub(crate) fn run(
    model: Option<&str>,
    system: &str,
    resume: Option<&Path>,
    yolo: bool,
    no_record: bool,
    upstream: Upstream,
) -> ExitCode {
    // Before the registry, so a model list written meanwhile reaches the
    // picker rather than being taken as shown.
    let applied = crate::model_refresh::Applied::now();
    let buffer = shared_buffer();
    let toasts = shared_toasts();
    let sink = notification_host_log(toasts.clone());
    let mut registry = match crate::build_provider_registry_with_log(&sink) {
        Ok(registry) => registry,
        Err(e) => {
            eprintln!("kage: {e}");
            return ExitCode::from(1);
        }
    };
    let workdir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    kage_tui::theme::detect_terminal_background();
    let Some((config, options)) = startup_config(&workdir, &buffer) else {
        return ExitCode::from(1);
    };
    let mut shown_model = model.map_or_else(|| crate::default_model(&registry), str::to_owned);
    // The plugins load in this process, like the engine path builds its
    // runtime: tools, commands, handlers and the UI surfaces run beside
    // the pump, and the session names this process the plugin host.
    let plugins_dir_path = match crate::plugins_dir() {
        Ok(dir) => Some(dir),
        Err(e) => {
            lock(&sink).log(kage_plugin::LogLevel::Error, &e);
            None
        }
    };
    let user_dir = crate::config_dir().ok();
    // Built against a bare prompt, like the engine path; the session's
    // real prompt is the agent's business.
    let bare_prompt = crate::runtime_env::build_system_prompt(
        system,
        &workdir,
        &shown_model,
        &[],
        config.shell.program.as_deref(),
    );
    let plugins = match setup_user_runtime(
        plugins_dir_path.as_deref(),
        user_dir.as_deref(),
        config.plugins.clone(),
        config.keybindings.clone(),
        Arc::clone(&options),
        &workdir,
        &shown_model,
        &bare_prompt,
        Arc::clone(&sink),
        &kage_core::environment::Environment::inherit(),
    ) {
        Ok(rt) => Some(rt),
        Err(e) => {
            lock(&sink).log(kage_plugin::LogLevel::Error, &e);
            None
        }
    };
    if let Some(rt) = plugins.as_ref() {
        for id in crate::plugins::merge_plugin_providers(rt, &mut registry) {
            lock(&sink).log(
                kage_plugin::LogLevel::Warn,
                &format!("plugin provider `{id}` shadows the built-in registration"),
            );
        }
        register_block_renderers(rt);
        let ui = rt.slots().ui_state();
        lock(&ui).cwd = workdir.display().to_string();
    }
    // First-run onboarding, like the engine path ran it: with no
    // credentials anywhere, walk the new user through `auth login`
    // (its provider picker and key prompt run in the normal terminal
    // before the TUI starts) instead of exiting with instructions.
    // Esc on the picker or an empty key falls back to the env-var
    // guidance and exits.
    if !crate::has_usable_provider(&registry) && registry.resolve(&shown_model).is_err() {
        eprintln!("kage: welcome! no provider credentials found, let's add one.");
        loop {
            let code = crate::auth::run_login(None, &config);
            if code != ExitCode::SUCCESS {
                eprintln!("{}", crate::NO_CREDENTIALS_MESSAGE);
                return ExitCode::from(1);
            }
            registry = match crate::build_provider_registry_with_log(&sink) {
                Ok(registry) => registry,
                Err(e) => {
                    eprintln!("kage: {e}");
                    return ExitCode::from(1);
                }
            };
            if let Some(rt) = plugins.as_ref() {
                for id in crate::plugins::merge_plugin_providers(rt, &mut registry) {
                    lock(&sink).log(
                        kage_plugin::LogLevel::Warn,
                        &format!("plugin provider `{id}` shadows the built-in registration"),
                    );
                }
            }
            if crate::has_usable_provider(&registry) {
                break;
            }
            eprintln!("kage: credential saved, but no provider is usable yet; add another.");
        }
    }
    // Recompute the default against the merged registry so a last-used
    // plugin-provided model resolves on restart.
    if model.is_none() {
        shown_model = crate::default_model(&registry);
    }
    if shown_model.is_empty() {
        eprintln!("{}", crate::NO_MODEL_MESSAGE);
        return ExitCode::from(1);
    }
    let mut notices = start_notices(
        &registry,
        model.is_none().then_some(shown_model.as_str()),
        chrono::Utc::now(),
    );
    let registry = Arc::new(registry);
    let app_session = SessionId::new();
    let main_view = Arc::new(Mutex::new(app_session));
    let mut store = Store::new();
    store.set_notifications(toasts.clone());
    store.set_host_log(crate::host_client::diag_log());
    let (frames_tx, frames_rx) = crossbeam_channel::unbounded();
    let upstream = match upstream {
        Upstream::Decide { standalone } => {
            let (upstream, fallback) = choose_upstream(standalone, &workdir);
            if let Some(note) = fallback {
                lock(&sink).log(kage_plugin::LogLevel::Warn, &note);
                notices.push((NoticeLevel::Warning, note));
            }
            upstream
        }
        upstream => upstream,
    };
    #[cfg(unix)]
    let environment = matches!(upstream, Upstream::Host(_));
    #[cfg(not(unix))]
    let environment = false;
    let transport = match upstream {
        Upstream::Child => Transport::child(frames_tx),
        #[cfg(unix)]
        Upstream::Host(stream) => Transport::host(stream, frames_tx),
        Upstream::Private => Transport::memory(model, system, yolo, frames_tx, Arc::clone(&sink)),
        Upstream::Decide { .. } => unreachable!("resolved above"),
    };
    let transport = match transport {
        Ok(transport) => transport,
        Err(error) => {
            eprintln!("kage: {error}");
            return ExitCode::from(1);
        }
    };
    let (events_tx, events_rx) = mpsc::channel();
    let (requests_tx, app_requests) = mpsc::channel::<RunRequest>();
    let requests_rx = forward_requests(app_requests);
    let (dialog_tx, dialog_rx) = mpsc::channel::<PluginDialog>();
    let (refresh_tx, refresh_rx) = mpsc::channel::<PluginRefresh>();
    watch_user_config(requests_tx.clone());
    if plugins.is_some() {
        watch_plugins(
            plugins_dir_path.clone(),
            user_dir.clone(),
            requests_tx.clone(),
            &sink,
        );
    }
    let (wake_tx, wake_rx) = crossbeam_channel::bounded(1);
    let feed = Arc::new(FeedState {
        wake: Some(wake_tx.clone()),
        ..FeedState::default()
    });
    let surface = plugins
        .as_ref()
        .map(|rt| PluginSurface::new(Arc::clone(rt), workdir.clone()));
    let (plugin_answers_tx, plugin_answers) = crossbeam_channel::unbounded();
    let (command_notices_tx, command_notices) = crossbeam_channel::unbounded();
    let (recorder, finished_runs) = mpsc::channel();
    start_run_recorder(finished_runs);
    let mirror = Arc::new(Mutex::new(Mirror::new()));
    let child_files = Arc::new(Mutex::new(HashMap::new()));
    let (model_updates_tx, model_updates) = mpsc::channel();
    let rebuild_models: ModelRebuild = {
        let plugins = plugins.clone();
        let sink = Arc::clone(&sink);
        Box::new(move || rebuilt_registry(plugins.as_deref(), &sink).map(Arc::new))
    };
    let mut pump = Pump {
        store,
        transport,
        frames: frames_rx,
        events: events_tx.clone(),
        requests: requests_rx,
        dialog_tx,
        dialogs: Vec::new(),
        feed: Arc::clone(&feed),
        mirror: Arc::clone(&mirror),
        app_session,
        main_view: Arc::clone(&main_view),
        wire: String::new(),
        unadopted: Vec::new(),
        pending_open: None,
        pending_new: None,
        pending_clone: None,
        cwd: workdir.display().to_string(),
        model: shown_model.clone(),
        warned_model: None,
        options: Arc::clone(&options),
        registry: Arc::clone(&registry),
        plugins: None,
        plugin_jobs: None,
        plugin_answers,
        plugin_answers_tx,
        command_jobs: None,
        command_notices,
        command_notices_tx,
        plugins_dir: plugins_dir_path.clone(),
        plugin_refresh: refresh_tx,
        recorder,
        prompts: HashMap::new(),
        history_requests: HashMap::new(),
        usage_request: None,
        answered: Vec::new(),
        held: Vec::new(),
        recalls: HashMap::new(),
        in_turn: false,
        run_error: None,
        external: HashMap::new(),
        yolo,
        no_record,
        environment,
        system_prompt: system.to_owned(),
        seq: 0,
        running: false,
        handed: None,
        pending_model: None,
        rebuild_models,
        model_updates: model_updates_tx,
        external_choices: external_agent_items(&config, &shown_model),
        startup_notes: Some(buffer.clone()),
        last_keymap: None,
        forwarded: HashSet::new(),
        dialog_shown: HashSet::new(),
        ask_ids: BTreeMap::new(),
        children: HashMap::new(),
        child_files: Arc::clone(&child_files),
        next_ask: 0,
        pending_export: None,
        pending_media: HashMap::new(),
        operational_requests: HashSet::new(),
        media_opener: crate::engine::images::open,
        unknown: HashSet::new(),
        mcp_warnings: HashSet::new(),
        pre_plan_mode: None,
        last_mode: None,
        mode_switch: None,
        shells: HashMap::new(),
        mcp_catalogs: HashMap::new(),
        mirror_rechecks: 0,
        closed: false,
    };
    if let Some(surface) = surface
        && let Err(error) = pump.host_plugins(surface)
    {
        eprintln!("kage: {error}");
        return ExitCode::from(1);
    }
    pump.bootstrap(resume);
    // The buffer the App draws first: a resumed session's replay
    // target, or the startup notes until the new session's answer
    // adopts the wire and the feed swaps the store's buffer in.
    let root = if pump.wire.is_empty() {
        buffer.clone()
    } else {
        pump.store.shared_buffer(&pump.wire)
    };
    if let Err(error) = thread::Builder::new()
        .name("kage-acp-pump".to_owned())
        .spawn(move || pump.serve())
    {
        // The transport drops here and kills the child.
        eprintln!("kage: cannot start the pump thread: {error}");
        return ExitCode::from(1);
    }
    let model_choices = external_agent_items(&config, &shown_model);
    {
        let plugins = plugins.clone();
        let sink = Arc::clone(&sink);
        let requests = requests_tx.clone();
        crate::model_refresh::spawn_watcher(applied, move || {
            // A config that does not build cannot say what the lists now
            // hold; the next wake tries again.
            if rebuilt_registry(plugins.as_deref(), &sink).is_none() {
                return crate::model_refresh::Rebuilt::Failed;
            }
            if requests.send(RunRequest::RefreshProviders).is_ok() {
                crate::model_refresh::Rebuilt::Done
            } else {
                crate::model_refresh::Rebuilt::Gone
            }
        });
    }
    // The commands the local plugins register; the App completes them
    // and the pump runs them, never the agent.
    let plugin_commands = plugins
        .as_ref()
        .map(|rt| snapshot_plugin_commands(rt))
        .unwrap_or_default();
    let skills = crate::load_skills_with_log(
        &workdir,
        plugins
            .as_deref()
            .map(|rt| rt as &dyn kage_plugin::session_plugins::SessionPlugins),
        &sink,
    );
    Frontend {
        buffer: root,
        toasts,
        options,
        config,
        workdir,
        plugins,
        mirror,
        child_files,
        requests: requests_tx,
        events: events_rx,
        dialogs: dialog_rx,
        refresh: refresh_rx,
        acp_feed: feed,
        wake: (wake_tx, wake_rx),
        model: shown_model,
        model_choices,
        model_updates,
        plugin_commands,
        skills,
        notices,
        session: app_session,
        recorded: !no_record,
    }
    .run(|| {})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::Duration;

    use kage_client::RequestId;

    #[test]
    fn usage_mirror_preserves_cost_quality_and_legacy_defaults() {
        use kage_client::wire::{Cost, CostStatus, UsageTokens};
        for (wire, core) in [
            (CostStatus::Recorded, kage_core::CostStatus::Recorded),
            (CostStatus::Estimated, kage_core::CostStatus::Estimated),
            (CostStatus::Incomplete, kage_core::CostStatus::Incomplete),
        ] {
            for amount in [Some(1.25), Some(0.0), None] {
                let usage = kage_client::Usage {
                    cost: amount.map(|amount| Cost {
                        amount,
                        currency: "USD".to_owned(),
                    }),
                    tokens: Some(UsageTokens {
                        cost_status: wire,
                        ..UsageTokens::default()
                    }),
                    ..kage_client::Usage::default()
                };
                let mirrored = Pump::usage_of(&usage);
                assert!((mirrored.cost - amount.unwrap_or_default()).abs() < f64::EPSILON);
                assert_eq!(mirrored.cost_status, core);
            }
        }
        assert_eq!(
            Pump::usage_of(&kage_client::Usage::default()).cost_status,
            kage_core::CostStatus::Recorded
        );
        let estimated = kage_client::Usage {
            used: 40,
            size: 200,
            tokens: Some(UsageTokens {
                context_estimated: true,
                ..UsageTokens::default()
            }),
            ..kage_client::Usage::default()
        };
        assert!(Pump::usage_of(&estimated).context_estimated);
        let tokens: UsageTokens = serde_json::from_value(serde_json::json!({
            "input": 1, "output": 2, "cacheRead": 0, "cacheWrite": 0
        }))
        .unwrap();
        assert_eq!(
            Pump::usage_of(&kage_client::Usage {
                tokens: Some(tokens),
                ..kage_client::Usage::default()
            })
            .cost_status,
            kage_core::CostStatus::Incomplete
        );
        assert_eq!(
            Pump::usage_of(&kage_client::Usage {
                used: 3,
                size: 100,
                ..kage_client::Usage::default()
            })
            .cost_status,
            kage_core::CostStatus::Incomplete
        );
    }

    /// Writes a child that echoes every line back and then ignores
    /// stdin EOF, standing in for `kage rpc`. Hanging past EOF is the
    /// point: the close the test sees after a drop can only come from
    /// the drop killing the child. Run it through
    /// [`echo_child_program`] rather than exec'ing the script: a
    /// just-written file is briefly still open for writing somewhere
    /// in a forking process, and an exec of it loses that race as
    /// text file busy.
    #[cfg(unix)]
    fn echo_child(dir: &Path) -> String {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("echo-kage-rpc");
        std::fs::write(
            &script,
            "#!/bin/sh\nwhile read -r line; do printf '%s\\n' \"$line\"; done\nwhile :; do sleep 0.1; done\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script.display().to_string()
    }

    /// The interpreter the stand-in child runs under.
    #[cfg(unix)]
    fn echo_child_program() -> std::path::PathBuf {
        PathBuf::from("sh")
    }

    /// A fresh directory for the stand-in child, unique per call so
    /// parallel tests never share one.
    fn scratch() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("kage-acp-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn private_host_reload_uses_the_ui_log_after_startup() {
        const CHILD: &str = "KAGE_PRIVATE_HOST_UI_LOG_CHILD";
        const NAME: &str = "tui::acp::tests::private_host_reload_uses_the_ui_log_after_startup";
        const MARKER: &str = "private-host-ui-log-marker";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture"])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", root.path())
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_STATE_HOME", root.path().join("state"))
                .env("XDG_CACHE_HOME", root.path().join("cache"))
                .env(CHILD, "1")
                .current_dir(root.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "stdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            assert!(
                output.stderr.is_empty(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!String::from_utf8_lossy(&output.stdout).contains(MARKER));
            return;
        }
        let config = crate::config_dir().unwrap();
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("config.toml"),
            "[models]\nauto_refresh = false\n",
        )
        .unwrap();
        std::fs::write(
            config.join("init.lua"),
            format!("kage.log('warn', '{MARKER}')\nkage.notify('{MARKER}')"),
        )
        .unwrap();
        let buffer = shared_buffer();
        let toasts = shared_toasts();
        let sink = notification_host_log(toasts.clone());
        let (events, received) = crossbeam_channel::unbounded();
        let transport = Transport::memory(None, "test", false, events, sink).unwrap();
        assert!(lock(&buffer).blocks().is_empty());
        assert!(
            lock(&toasts)
                .history
                .iter()
                .any(|entry| entry.kind == kage_tui::toast::ToastKind::Warning
                    && entry.text.contains(MARKER))
        );
        for (id, method, params) in [
            (1, "initialize", serde_json::json!({"protocolVersion": 1})),
            (2, "_kage/providers/reload", serde_json::json!({})),
        ] {
            transport.send(Frame::Request {
                id: RequestId::Number(id),
                method: method.to_owned(),
                params,
            });
            loop {
                match received.recv_timeout(Duration::from_secs(10)).unwrap() {
                    Event::Frame(Frame::Success { id: response, .. })
                        if response == RequestId::Number(id) =>
                    {
                        break;
                    }
                    Event::Frame(Frame::Notification { .. }) => {}
                    other => panic!("unexpected response: {other:?}"),
                }
            }
        }
        assert!(lock(&buffer).blocks().is_empty());
        let state = lock(&toasts);
        let warning = state
            .history
            .iter()
            .find(|entry| {
                entry.kind == kage_tui::toast::ToastKind::Warning && entry.text.contains(MARKER)
            })
            .unwrap();
        assert_eq!(warning.count, 2);
        assert_eq!(
            state
                .history
                .iter()
                .filter(|entry| entry.text.contains(MARKER))
                .count(),
            2
        );
        drop(state);
        drop(transport);
    }

    #[cfg(unix)]
    #[test]
    fn frames_round_trip_through_the_child() {
        let dir = scratch();
        let (events, received) = crossbeam_channel::unbounded();
        let transport = spawn(&echo_child_program(), &[echo_child(&dir)], events).unwrap();
        transport.send(Frame::Request {
            id: RequestId::Number(1),
            method: "initialize".to_owned(),
            params: serde_json::json!({"protocolVersion": 1}),
        });
        // Generous waits: the workspace suite runs this beside
        // hundreds of other tests, and a slow machine must not fail
        // it.
        let wait = Duration::from_secs(30);
        match received.recv_timeout(wait) {
            Ok(Event::Frame(Frame::Request { method, .. })) => {
                assert_eq!(method, "initialize");
            }
            other => panic!("expected the echo, got {other:?}"),
        }
        drop(transport);
        // The child ignores stdin EOF, so this close can only be the
        // drop's kill.
        loop {
            match received.recv_timeout(wait) {
                Ok(Event::Frame(_)) => {}
                Ok(Event::Closed) => break,
                other => panic!("expected the close, got {other:?}"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn frames_round_trip_through_a_stream_pair() {
        let (mine, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let (events, received) = crossbeam_channel::unbounded();
        let transport = Transport::stream(
            BufReader::new(mine.try_clone().unwrap()),
            mine,
            None,
            events,
        )
        .unwrap();
        let agent = std::thread::spawn(move || {
            let mut reader = BufReader::new(&theirs);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            (&theirs).write_all(line.as_bytes()).unwrap();
            // The end drops when the closure's return does, ending the
            // transport's read side.
            theirs
        });
        transport.send(Frame::Request {
            id: RequestId::Number(1),
            method: "initialize".to_owned(),
            params: serde_json::json!({"protocolVersion": 1}),
        });
        let wait = Duration::from_secs(30);
        match received.recv_timeout(wait) {
            Ok(Event::Frame(Frame::Request { method, .. })) => {
                assert_eq!(method, "initialize");
            }
            other => panic!("expected the echo, got {other:?}"),
        }
        drop(agent);
        loop {
            match received.recv_timeout(wait) {
                Ok(Event::Frame(_)) => {}
                Ok(Event::Closed) => break,
                other => panic!("expected the close, got {other:?}"),
            }
        }
    }

    #[test]
    fn the_environment_notification_names_this_process_environment() {
        let Some(Frame::Notification { method, params }) = environment_frame() else {
            panic!("the environment rides a notification")
        };
        assert_eq!(method, "_kage/environment");
        assert!(params["vars"].is_object(), "{params}");
    }

    #[test]
    fn a_prompt_typed_before_the_first_session_rides_its_adoption() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        awaiting_first_session(&mut pump);
        pump.handle(RunRequest::Submit {
            text: "early".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        pump.handle(RunRequest::Submit {
            text: "later".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        assert!(
            pump.store.take_outgoing().is_empty(),
            "prompts with no session wait for one"
        );
        answer_new(&mut pump, "s1");
        let sent = pump.store.take_outgoing();
        let prompts = sent
            .iter()
            .filter(|frame| {
                matches!(
                    frame,
                    Frame::Request { method: m, .. } if m == "session/prompt"
                )
            })
            .count();
        assert_eq!(
            prompts, 1,
            "the first deferred prompt starts the adopted session's run"
        );
        let session = pump.store.state().session("s1").expect("adopted session");
        assert_eq!(
            session.queue.len(),
            1,
            "the second deferred prompt queues behind it in order"
        );
        assert!(pump.unadopted.is_empty());
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancel_before_adoption_returns_the_held_prompt() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        awaiting_first_session(&mut pump);
        pump.handle(RunRequest::Submit {
            text: "early".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        pump.handle(RunRequest::Cancel { session: None });
        assert!(pump.unadopted.is_empty(), "the cancel takes it back");
        assert!(
            app.try_iter().any(|envelope| matches!(
                envelope.event,
                kage_core::protocol::Event::Host(HostEvent::PromptWithdrawn { .. })
            )),
            "the text goes back to the composer"
        );
        assert!(
            !has_notification(&pump.store.take_outgoing(), "session/cancel"),
            "there is no session to cancel yet"
        );
        answer_new(&mut pump, "s1");
        assert!(
            !has_request(&pump.store.take_outgoing(), "session/prompt"),
            "a cancelled early prompt must not start on adoption"
        );
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancel_before_adoption_drops_the_held_shell_run() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        awaiting_first_session(&mut pump);
        pump.handle(RunRequest::PlanMode { on: true });
        pump.handle(RunRequest::RunShell("sleep 30".to_owned()));
        pump.handle(RunRequest::Cancel { session: None });
        assert!(
            matches!(
                pump.unadopted.as_slice(),
                [RunRequest::PlanMode { on: true }]
            ),
            "the setting stays held"
        );
        answer_new(&mut pump, "s1");
        let sent = pump.store.take_outgoing();
        assert!(
            !has_request(&sent, "_kage/shell"),
            "a cancelled shell run must not start on adoption"
        );
        assert!(
            sent.iter().any(|frame| matches!(frame,
                Frame::Request { params, .. }
                    if params["configId"] == "mode" && params["value"] == "plan")),
            "the held plan mode applies"
        );
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn with_no_session_open_a_prompt_returns_and_nothing_is_sent() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        awaiting_first_session(&mut pump);
        pump.settle(
            Answer::NewSession,
            vec![Change::Failed {
                request: 1,
                error: RpcError::invalid_params("no model"),
            }],
        );
        let _ = app.try_iter().count();
        pump.handle(RunRequest::Submit {
            text: "later".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        pump.handle(RunRequest::RunShell("ls".to_owned()));
        pump.handle(RunRequest::Cancel { session: None });
        assert!(
            pump.store.take_outgoing().is_empty(),
            "nothing goes out under an empty session id"
        );
        let returned = app.try_iter().find_map(|envelope| match envelope.event {
            kage_core::protocol::Event::Host(HostEvent::PromptWithdrawn { content, .. }) => content,
            _ => None,
        });
        assert_eq!(
            returned,
            Some(vec![kage_core::Content::Text {
                text: "later".to_owned()
            }]),
            "the prompt goes back to the composer"
        );
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_mode_asked_before_the_first_session_applies_before_its_prompt() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        awaiting_first_session(&mut pump);
        pump.handle(RunRequest::PlanMode { on: true });
        pump.handle(RunRequest::Submit {
            text: "plan this".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        assert!(pump.store.take_outgoing().is_empty());
        answer_new(&mut pump, "s1");
        let methods: Vec<String> = pump
            .store
            .take_outgoing()
            .into_iter()
            .filter_map(|frame| match frame {
                Frame::Request { method, params, .. }
                    if method == "session/prompt"
                        || params.get("configId").and_then(Value::as_str) == Some("mode") =>
                {
                    Some(method)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            methods,
            ["session/set_config_option", "session/prompt"],
            "the task runs in the mode asked first"
        );
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_first_session_that_fails_returns_the_held_prompt() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        awaiting_first_session(&mut pump);
        pump.handle(RunRequest::Submit {
            text: "early".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        pump.settle(
            Answer::NewSession,
            vec![Change::Failed {
                request: 1,
                error: RpcError::invalid_params("no model"),
            }],
        );
        assert!(pump.unadopted.is_empty());
        let returned = app.try_iter().find_map(|envelope| match envelope.event {
            kage_core::protocol::Event::Host(HostEvent::PromptWithdrawn { content, .. }) => content,
            _ => None,
        });
        assert_eq!(
            returned,
            Some(vec![kage_core::Content::Text {
                text: "early".to_owned()
            }]),
            "the prompt goes back to the composer"
        );
        pump.handle(RunRequest::NewSession);
        assert!(
            has_request(&pump.store.take_outgoing(), "session/new"),
            "with no session on its way, `/new` can open one"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Adopts `id` as the answer to the `session/new` in flight, as
    /// `settle` does.
    fn answer_new(pump: &mut Pump, id: &str) {
        pump.pending_new = None;
        pump.adopt(id, true);
    }

    /// Seeds `s1`'s opening window cursor, as its replay does before a
    /// scroll can page.
    fn seed_history(pump: &mut Pump, cursor: u64) {
        let note: SessionNotification = serde_json::from_value(serde_json::json!({
            "sessionId": "s1",
            "update": {"sessionUpdate": "session_info_update", "historyCursor": cursor},
        }))
        .unwrap();
        pump.store.absorb(Frame::Notification {
            method: "session/update".to_owned(),
            params: serde_json::to_value(note).unwrap(),
        });
    }

    /// Empties the wire with the first `session/new` in flight, as a
    /// cold start is until its answer lands.
    fn awaiting_first_session(pump: &mut Pump) {
        pump.wire.clear();
        pump.request_new_session();
        let _ = pump.store.take_outgoing();
    }

    #[test]
    fn a_missing_program_refuses_without_events() {
        let (events, received) = crossbeam_channel::unbounded();
        let Err(error) = spawn(Path::new("/nonexistent/kage-acp-missing"), &[], events) else {
            panic!("a missing program does not start")
        };
        assert!(error.contains("cannot spawn"), "{error}");
        assert!(
            received.recv_timeout(Duration::from_secs(1)).is_err(),
            "a refusal sends no events"
        );
    }

    #[test]
    fn a_stale_history_page_is_dropped_even_when_a_new_page_is_in_flight() {
        let mut pump = test_pump().0;
        let _ = pump.store.shared_buffer("s1");
        seed_history(&mut pump, 100);
        assert!(pump.store.begin_history_load("s1"));
        pump.store.record_history_request("s1", 1);
        pump.store.reset_session("s1");
        seed_history(&mut pump, 100);
        assert!(pump.store.begin_history_load("s1"));
        pump.store.record_history_request("s1", 2);
        let page: SessionNotification = serde_json::from_value(serde_json::json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": "stale"},
            },
        }))
        .unwrap();
        pump.land_history_page(1, "s1", std::slice::from_ref(&page.update), Some(4));
        assert!(
            lock(&pump.store.shared_buffer("s1")).blocks().is_empty(),
            "a page from before the reset is dropped"
        );
        pump.land_history_page(2, "s1", std::slice::from_ref(&page.update), None);
        assert_eq!(
            lock(&pump.store.shared_buffer("s1")).blocks().len(),
            1,
            "the page the session is waiting for still lands"
        );
    }

    #[test]
    fn a_history_page_that_lands_after_a_reset_is_dropped() {
        let mut pump = test_pump().0;
        let _ = pump.store.shared_buffer("s1");
        seed_history(&mut pump, 100);
        assert!(pump.store.begin_history_load("s1"));
        pump.store.record_history_request("s1", 1);
        pump.store.reset_session("s1");
        let page: SessionNotification = serde_json::from_value(serde_json::json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": "stale"},
            },
        }))
        .unwrap();
        pump.land_history_page(1, "s1", &[page.update], None);
        assert!(
            lock(&pump.store.shared_buffer("s1")).blocks().is_empty(),
            "a page for the replaced transcript is dropped"
        );
    }

    /// A pump on an in-memory pipe with nobody behind it, with the
    /// channels the App would hold. The pump is driven method by
    /// method, so the agent never speaks.
    fn test_pump() -> (
        Pump,
        mpsc::Receiver<Envelope>,
        mpsc::Receiver<PluginDialog>,
        Arc<FeedState>,
        PathBuf,
    ) {
        let dir = scratch();
        let (frames_tx, frames_rx) = crossbeam_channel::unbounded();
        let (to_agent, unread) = crate::tui::pipe::channel_pair();
        let (unwritten, from_agent) = crate::tui::pipe::channel_pair();
        // The silent agent's ends stay open for the life of the test
        // process, so the connection never reads as closed.
        Box::leak(Box::new((unread, unwritten)));
        let transport =
            Transport::stream(BufReader::new(from_agent), to_agent, None, frames_tx).unwrap();
        let (events, app) = mpsc::channel();
        let (_requests, requests_rx) = crossbeam_channel::unbounded::<RunRequest>();
        let (dialog_tx, dialog_rx) = mpsc::channel::<PluginDialog>();
        let feed = Arc::new(FeedState::default());
        let (plugin_answers_tx, plugin_answers) = crossbeam_channel::unbounded();
        let (command_notices_tx, command_notices) = crossbeam_channel::unbounded();
        let (recorder, _recorded) = mpsc::channel();
        let pump = Pump {
            store: Store::new(),
            transport,
            frames: frames_rx,
            events,
            requests: requests_rx,
            dialog_tx,
            dialogs: Vec::new(),
            feed: Arc::clone(&feed),
            mirror: Arc::new(Mutex::new(Mirror::new())),
            app_session: SessionId::new(),
            main_view: Arc::new(Mutex::new(SessionId::new())),
            wire: "s1".to_owned(),
            unadopted: Vec::new(),
            pending_open: None,
            pending_new: None,
            pending_clone: None,
            cwd: "/w".to_owned(),
            model: "test:model".to_owned(),
            warned_model: None,
            options: Arc::new(Mutex::new(kage_core::options::OptionStore::default())),
            registry: Arc::new(ProviderRegistry::default()),
            plugins: None,
            plugin_jobs: None,
            plugin_answers,
            plugin_answers_tx,
            command_jobs: None,
            command_notices,
            command_notices_tx,
            plugins_dir: None,
            plugin_refresh: mpsc::channel().0,
            recorder,
            prompts: HashMap::new(),
            history_requests: HashMap::new(),
            usage_request: None,
            answered: Vec::new(),
            held: Vec::new(),
            recalls: HashMap::new(),
            in_turn: false,
            run_error: None,
            yolo: false,
            no_record: false,
            environment: false,
            system_prompt: String::new(),
            seq: 0,
            running: false,
            handed: None,
            pending_model: None,
            rebuild_models: Box::new(|| None),
            model_updates: mpsc::channel().0,
            external_choices: Vec::new(),
            startup_notes: None,
            last_keymap: None,
            forwarded: HashSet::new(),
            dialog_shown: HashSet::new(),
            ask_ids: BTreeMap::new(),
            children: HashMap::new(),
            external: HashMap::new(),
            child_files: Arc::new(Mutex::new(HashMap::new())),
            next_ask: 0,
            pending_export: None,
            pending_media: HashMap::new(),
            operational_requests: HashSet::new(),
            media_opener: crate::engine::images::open,
            unknown: HashSet::new(),
            mcp_warnings: HashSet::new(),
            pre_plan_mode: None,
            last_mode: None,
            mode_switch: None,
            shells: HashMap::new(),
            mcp_catalogs: HashMap::new(),
            mirror_rechecks: 0,
            closed: false,
        };
        (pump, app, dialog_rx, feed, dir)
    }

    /// The model option a load or session answer carries.
    fn model_options(model: &str) -> Value {
        serde_json::json!([{
            "id": "model", "name": "Model", "category": "model",
            "type": "select", "currentValue": model, "options": []
        }])
    }

    /// The id of the first request of `method` among `frames`.
    fn request_id(frames: &[Frame], method: &str) -> RequestId {
        frames
            .iter()
            .find_map(|frame| match frame {
                Frame::Request { id, method: m, .. } if m == method => Some(id.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no {method} request in {frames:?}"))
    }

    fn has_notification(frames: &[Frame], method: &str) -> bool {
        frames
            .iter()
            .any(|frame| matches!(frame, Frame::Notification { method: m, .. } if m == method))
    }

    fn has_request(frames: &[Frame], method: &str) -> bool {
        frames
            .iter()
            .any(|frame| matches!(frame, Frame::Request { method: m, .. } if m == method))
    }

    /// Opens the recorded session `id` and answers the load with
    /// `model`.
    fn resume_as(pump: &mut Pump, id: &str, model: &str) {
        pump.open_recorded(Path::new(&format!("/sessions/{id}.jsonl")));
        let load = request_id(&pump.store.take_outgoing(), "session/load");
        pump.absorb(Frame::Success {
            id: load,
            result: serde_json::json!({"configOptions": model_options(model)}),
        });
    }

    fn notices(app: &mpsc::Receiver<Envelope>) -> Vec<(NoticeLevel, String)> {
        app.try_iter()
            .filter_map(|envelope| match envelope.event {
                kage_core::protocol::Event::Host(HostEvent::Notice { level, text, .. }) => {
                    Some((level, text))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_resumed_legacy_model_warns_once_and_switching_back_warns_again() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        resume_as(&mut pump, "resumed", "acp:reviewer");
        let warnings = || {
            app.try_iter()
                .filter(|envelope| {
                    matches!(
                        &envelope.event,
                        kage_core::protocol::Event::Host(HostEvent::Notice { text, .. })
                            if text.contains("legacy one-shot ACP")
                    )
                })
                .count()
        };
        assert_eq!(warnings(), 1);
        for model in ["test:model", "acp:reviewer", "acp:reviewer"] {
            pump.absorb(Frame::Notification {
                method: "session/update".into(),
                params: serde_json::json!({"sessionId": "resumed", "update": {
                    "sessionUpdate": "config_option_update",
                    "configOptions": model_options(model)
                }}),
            });
        }
        assert_eq!(warnings(), 1);
        resume_as(&mut pump, "another", "acp:reviewer");
        assert_eq!(
            warnings(),
            1,
            "a different transcript needs its own warning"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_opens_only_when_its_load_answers() {
        let (mut pump, app, _dialogs, feed, dir) = test_pump();
        pump.open_recorded(Path::new("/sessions/next.jsonl"));
        let sent = pump.store.take_outgoing();
        let load = request_id(&sent, "session/load");
        assert!(
            !has_request(&sent, "session/close"),
            "the old session stays open while the load is out"
        );
        assert_eq!(pump.wire, "s1");
        assert!(
            kage_tui::AcpFeed::take(&*feed).root_buffer.is_none(),
            "the App keeps its buffer until the load answers"
        );
        pump.absorb(Frame::Success {
            id: load,
            result: serde_json::json!({"configOptions": []}),
        });
        assert_eq!(pump.wire, "next");
        assert!(pump.pending_open.is_none());
        assert!(
            kage_tui::AcpFeed::take(&*feed).root_buffer.is_some(),
            "the adopted session's buffer reaches the App"
        );
        assert!(
            has_request(&pump.store.take_outgoing(), "session/close"),
            "the session the App left is closed once"
        );
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_released_session_loads_again_and_stays_on_screen() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "_kage/notice",
                    "tone": "info",
                    "text": "let go",
                    "kind": kage_client::wire::RELEASED_NOTICE_KIND,
                },
            }),
        });
        let sent = pump.store.take_outgoing();
        let load = request_id(&sent, "session/load");
        pump.absorb(Frame::Success {
            id: load,
            result: serde_json::json!({"configOptions": []}),
        });
        assert_eq!(pump.wire, "s1");
        assert!(pump.pending_open.is_none());
        assert!(
            !has_request(&pump.store.take_outgoing(), "session/close"),
            "the reloaded session is not closed"
        );
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_load_keeps_the_session_and_a_retry_loads_again() {
        let (mut pump, app, _dialogs, feed, dir) = test_pump();
        pump.open_recorded(Path::new("/sessions/next.jsonl"));
        let load = request_id(&pump.store.take_outgoing(), "session/load");
        pump.absorb(Frame::Failure {
            id: load,
            error: RpcError::new(-32000, "no such session".to_owned()),
        });
        assert_eq!(pump.wire, "s1", "the failed switch never adopts");
        assert!(pump.pending_open.is_none(), "the failure clears the open");
        assert!(kage_tui::AcpFeed::take(&*feed).root_buffer.is_none());
        let sent = pump.store.take_outgoing();
        assert!(
            !has_request(&sent, "session/close"),
            "the old session is still in use"
        );
        let shown = notices(&app);
        assert!(
            shown
                .iter()
                .any(|(level, text)| *level == NoticeLevel::Error
                    && text.contains("no such session")),
            "{shown:?}"
        );
        pump.open_recorded(Path::new("/sessions/next.jsonl"));
        let retry = request_id(&pump.store.take_outgoing(), "session/load");
        pump.absorb(Frame::Success {
            id: retry,
            result: serde_json::json!({"configOptions": []}),
        });
        assert_eq!(pump.wire, "next", "the retry opens the session");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_new_session_clears_the_pending_request() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::NewSession);
        let new = request_id(&pump.store.take_outgoing(), "session/new");
        assert_eq!(new, RequestId::Number(pump.pending_new.expect("in flight")));
        pump.absorb(Frame::Failure {
            id: new,
            error: RpcError::new(-32000, "cannot start".to_owned()),
        });
        assert_eq!(pump.pending_new, None);
        assert_eq!(pump.wire, "s1");
        assert!(
            notices(&app)
                .iter()
                .any(|(_, text)| text.contains("cannot start"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failed `/new` tells the App, so it stops showing the session
    /// as opening.
    #[test]
    fn a_failed_new_session_tells_the_app() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::NewSession);
        let new = request_id(&pump.store.take_outgoing(), "session/new");
        while app.try_recv().is_ok() {}
        pump.absorb(Frame::Failure {
            id: new,
            error: RpcError::new(-32000, "cannot start".to_owned()),
        });
        assert!(app.try_iter().any(|event| matches!(
            event.event,
            kage_core::protocol::Event::Host(HostEvent::OpenFailed)
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `/new` during a run stops it at once, not when the new session
    /// is adopted.
    #[test]
    fn a_new_session_during_a_run_stops_it_at_once() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::Submit {
            text: "work".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        pump.flush();
        pump.handle(RunRequest::NewSession);
        let sent = pump.store.take_outgoing();
        assert!(has_notification(&sent, "session/cancel"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_answer_to_session_new_adopts_a_new_session() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::NewSession);
        let new = request_id(&pump.store.take_outgoing(), "session/new");
        // A session that appears for another reason, such as another
        // client's `session/new` echo, is not the answer.
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "stray", "update": {
                "sessionUpdate": "config_option_update",
                "configOptions": model_options("test:model")
            }}),
        });
        assert_eq!(pump.wire, "s1", "an unrelated session does not adopt");
        assert!(pump.pending_new.is_some());
        pump.absorb(Frame::Success {
            id: new,
            result: serde_json::json!({"sessionId": "fresh"}),
        });
        assert_eq!(pump.wire, "fresh");
        assert_eq!(pump.pending_new, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A new session's adoption reaches the App first among the new
    /// session's envelopes, named by the session's own id, so the App
    /// swaps its buffer and resets in order.
    #[test]
    fn adoption_is_announced_under_the_new_session_id_before_its_state() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::NewSession);
        let new = request_id(&pump.store.take_outgoing(), "session/new");
        while app.try_recv().is_ok() {}
        let fresh = SessionId::new().to_string();
        pump.absorb(Frame::Success {
            id: new,
            result: serde_json::json!({"sessionId": fresh}),
        });
        let first = app
            .try_iter()
            .find(|e| e.session.to_string() == fresh)
            .expect("an envelope for the new session");
        assert_eq!(
            first.event,
            kage_core::protocol::Event::Host(HostEvent::SessionAdopted)
        );
        assert_eq!(*lock(&pump.main_view), first.session);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn advertise_steering(pump: &mut Pump) {
        let request = pump
            .store
            .client()
            .initialize(ClientCapabilities::default(), None);
        pump.store.take_outgoing();
        pump.absorb(Frame::Success {
            id: RequestId::Number(request),
            result: serde_json::json!({
                "protocolVersion": 1,
                "agentCapabilities": {"steer": true}
            }),
        });
    }

    /// Announces a subagent of the wire session and returns the App
    /// session its envelopes ride. `extra` folds into the update, as
    /// a terminal `state` does.
    fn announced_child(
        pump: &mut Pump,
        app: &mpsc::Receiver<Envelope>,
        extra: &Value,
    ) -> SessionId {
        let mut update = serde_json::json!({
            "sessionUpdate": "subagent_update",
            "subagentSessionId": "child",
            "name": "general",
            "task": "list files",
            "toolCallId": "call-agent",
            "capabilities": {"cancel": true}
        });
        if let (Some(update), Some(extra)) = (update.as_object_mut(), extra.as_object()) {
            for (key, value) in extra {
                update.insert(key.clone(), value.clone());
            }
        }
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "s1", "update": update}),
        });
        let spawned = app
            .try_iter()
            .find_map(|envelope| match &envelope.event {
                kage_core::protocol::Event::Host(HostEvent::AgentSpawned { parent, .. }) => {
                    Some((envelope.session, *parent))
                }
                _ => None,
            })
            .expect("the announcement spawns the agent");
        assert_eq!(spawned.1, pump.app_session, "the child hangs off the main");
        assert_ne!(spawned.0, pump.app_session);
        spawned.0
    }

    /// Feeds one `session/update` frame for the child session.
    fn child_update(pump: &mut Pump, update: &Value) {
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "child", "update": update}),
        });
    }

    /// The child-agent activity of one App session, as short tags in
    /// order.
    fn agent_events(app: &mpsc::Receiver<Envelope>, session: SessionId) -> Vec<String> {
        app.try_iter()
            .filter(|envelope| envelope.session == session)
            .filter_map(|envelope| match envelope.event {
                kage_core::protocol::Event::Loop(LoopEvent::ToolCallStart { name, .. }) => {
                    Some(format!("start:{name}"))
                }
                kage_core::protocol::Event::Loop(LoopEvent::ToolCallEnd { output, .. }) => {
                    Some(format!("end:{}", output.text))
                }
                kage_core::protocol::Event::Loop(LoopEvent::TextDelta { delta, .. }) => {
                    Some(format!("text:{delta}"))
                }
                kage_core::protocol::Event::Loop(LoopEvent::MessageEnd { .. }) => {
                    Some("msgend".to_owned())
                }
                kage_core::protocol::Event::Host(HostEvent::SessionChanged { .. }) => {
                    Some("reset".to_owned())
                }
                kage_core::protocol::Event::Host(HostEvent::RunStarted) => {
                    Some("runstart".to_owned())
                }
                kage_core::protocol::Event::Host(HostEvent::RunEnded { outcome }) => {
                    Some(format!("runend:{outcome:?}"))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn an_announced_subagent_opens_its_own_app_view() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        announced_child(&mut pump, &app, &Value::Null);
        assert!(pump.children.contains_key("child"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_announced_child_maps_its_app_session_to_its_wire_file() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &Value::Null);
        assert_eq!(
            lock(&pump.child_files).get(&child),
            Some(&"child".to_owned())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adopting_a_session_drops_the_child_file_map() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        announced_child(&mut pump, &app, &Value::Null);
        pump.adopt("s2", false);
        assert!(lock(&pump.child_files).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_subagent_turn_streams_into_its_own_view() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &Value::Null);
        let _ = app.try_iter().count();
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call-child",
                "title": "ls",
                "kind": "read",
                "status": "pending",
                "rawInput": {"path": "/w"}
            }),
        );
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "_kage/turn", "phase": "start"
            }),
        );
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "Listed."}
            }),
        );
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "_kage/turn", "phase": "end", "reason": "no_tool_calls"
            }),
        );
        assert_eq!(
            agent_events(&app, child),
            ["start:ls", "text:Listed.", "msgend"]
        );
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "s1", "update": {
                "sessionUpdate": "subagent_update", "subagentSessionId": "child", "state": "completed"
            }}),
        });
        assert_eq!(agent_events(&app, child), ["runend:Completed"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn tool_calling_child_turn(pump: &mut Pump) {
        for update in [
            serde_json::json!({
                "sessionUpdate": "_kage/turn", "phase": "start"
            }),
            serde_json::json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call-child",
                "title": "ls",
                "kind": "read",
                "status": "pending",
                "rawInput": {"path": "/w"}
            }),
            serde_json::json!({
                "sessionUpdate": "_kage/turn", "phase": "end", "reason": "tool_calls"
            }),
        ] {
            child_update(pump, &update);
        }
    }

    #[test]
    fn a_child_stays_running_between_provider_turns() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &serde_json::json!({"state": "running"}));
        tool_calling_child_turn(&mut pump);
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call-child",
                "status": "in_progress"
            }),
        );
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call-child",
                "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": "main.rs"}}]
            }),
        );
        assert_eq!(
            pump.store.state().session("s1").unwrap().agents["child"].state,
            Some(SubagentState::Running)
        );
        let events = agent_events(&app, child);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            events,
            ["runstart", "start:ls", "end:main.rs"],
            "a tool-calling provider turn ends before tool execution, not the child run; the parent still announces Running"
        );
    }

    #[test]
    fn a_queued_child_starts_its_run_when_it_reports_running() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &serde_json::json!({"state": "queued"}));
        let queued = agent_events(&app, child);
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "subagent_update",
                    "subagentSessionId": "child",
                    "state": "running"
                }
            }),
        });
        let running = agent_events(&app, child);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(queued.is_empty(), "{queued:?}");
        assert_eq!(running, ["runstart"]);
    }

    #[test]
    fn a_subagent_shows_the_model_its_parent_names() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &serde_json::json!({"state": "running"}));
        let models = |app: &mpsc::Receiver<Envelope>| -> Vec<(String, Option<ThinkingLevel>)> {
            app.try_iter()
                .filter(|envelope| envelope.session == child)
                .filter_map(|envelope| match envelope.event {
                    kage_core::protocol::Event::Host(HostEvent::StateChanged { state }) => {
                        Some((state.model, state.thinking_effective))
                    }
                    _ => None,
                })
                .collect()
        };
        assert!(models(&app).is_empty(), "no model named yet");
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "subagent_update",
                    "subagentSessionId": "child",
                    "model": "lab/large",
                    "thinking": "high"
                }
            }),
        });
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            models(&app),
            [("lab/large".to_owned(), Some(ThinkingLevel::High))],
            "the footer of the agent's view names its own model and thinking"
        );
    }

    #[test]
    fn a_terminal_announcement_reports_the_actual_child_failure() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &serde_json::json!({"state": "running"}));
        tool_calling_child_turn(&mut pump);
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call-child",
                "status": "failed",
                "content": [{"type": "content", "content": {"type": "text", "text": "permission denied"}}]
            }),
        );
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "subagent_update",
                    "subagentSessionId": "child",
                    "state": "failed"
                }
            }),
        });
        assert_eq!(
            pump.store.state().session("s1").unwrap().agents["child"].state,
            Some(SubagentState::Failed)
        );
        let outcomes: Vec<_> = app
            .try_iter()
            .filter(|envelope| envelope.session == child)
            .filter_map(|envelope| match envelope.event {
                kage_core::protocol::Event::Host(HostEvent::RunEnded { outcome }) => Some(outcome),
                _ => None,
            })
            .collect();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            outcomes,
            [RunOutcome::Failed {
                error: kage_core::LoopError::Other {
                    message: "subagent failed".to_owned(),
                },
            }],
            "the terminal parent announcement, not the earlier provider turn, determines the child outcome"
        );
    }

    #[test]
    fn a_bootstrap_resume_keeps_its_restored_child_mappings() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.bootstrap(Some(Path::new("/sessions/s1.jsonl")));
        let load = RequestId::Number(
            pump.pending_open
                .as_ref()
                .expect("the load is pending")
                .request,
        );
        let child = announced_child(&mut pump, &app, &serde_json::json!({"state": "completed"}));
        assert_eq!(pump.wire, "s1");
        assert_eq!(pump.children["child"].app, child);
        assert_eq!(
            lock(&pump.child_files).get(&child).map(String::as_str),
            Some("child")
        );
        pump.absorb(Frame::Success {
            id: load,
            result: serde_json::json!({"configOptions": model_options("test:model")}),
        });
        let mapping = (
            pump.children.get("child").map(|track| track.app),
            lock(&pump.child_files).get(&child).cloned(),
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            mapping,
            (Some(child), Some("child".to_owned())),
            "session/load announces restored children before its response; adopting that same session must retain their routing and file mappings"
        );
    }

    #[test]
    fn child_retry_resets_and_replays_even_when_item_count_is_unchanged() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &Value::Null);
        let _ = app.try_iter().count();
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "_kage/message", "messageId": "same", "phase": "start",
            }),
        );
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "complete"},
            }),
        );
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "_kage/message", "messageId": "same", "phase": "end",
            }),
        );
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "_kage/message", "messageId": "same", "phase": "start",
            }),
        );
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "discard"},
            }),
        );
        let before = pump.store.state().session("child").unwrap().items.len();
        let _ = app.try_iter().count();
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "_kage/provider_retry", "messageId": "same", "attempt": 1,
                "maxAttempts": 3, "waitSecs": 0, "waitMs": 25, "error": "busy",
            }),
        );
        assert_eq!(
            pump.store.state().session("child").unwrap().items.len(),
            before
        );
        let events: Vec<_> = app
            .try_iter()
            .filter(|event| event.session == child)
            .collect();
        assert!(matches!(events.first().map(|event| &event.event), Some(
            kage_core::protocol::Event::Host(HostEvent::SessionChanged { timeline, .. })
        ) if timeline.is_empty()));
        let mut displayed = kage_tui::Buffer::new();
        for event in events {
            match event.event {
                kage_core::protocol::Event::Loop(event) => {
                    kage_tui::events::apply_loop_event(&mut displayed, &event);
                }
                kage_core::protocol::Event::Host(HostEvent::Notice { text, .. }) => {
                    displayed.push_custom("notice", text, false);
                }
                kage_core::protocol::Event::Host(_) => {}
            }
        }
        assert_eq!(displayed.blocks().len(), 2);
        assert!(
            matches!(displayed.blocks()[0].as_ref(), kage_tui::Block::Assistant { text, .. } if text == "complete")
        );
        assert!(
            matches!(displayed.blocks()[1].as_ref(), kage_tui::Block::Custom { text, .. } if text.contains("retrying"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn child_retry_drops_mixed_output_and_allows_reused_tool_id() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &Value::Null);
        let _ = app.try_iter().count();
        for update in [
            serde_json::json!({"sessionUpdate": "_kage/message", "messageId": "attempt", "phase": "start"}),
            serde_json::json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "thinking"}}),
            serde_json::json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "partial"}}),
            serde_json::json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "image", "mimeType": "image/png", "data": "YWJj"}}),
            serde_json::json!({"sessionUpdate": "tool_call", "toolCallId": "reused", "title": "read", "status": "pending", "rawInput": {"path": "bad"}}),
        ] {
            child_update(&mut pump, &update);
        }
        assert!(pump.children["child"].tools.contains_key("reused"));
        let _ = app.try_iter().count();
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "_kage/provider_retry", "messageId": "attempt", "attempt": 1,
                "maxAttempts": 3, "waitSecs": 1, "waitMs": 1000, "error": "busy",
            }),
        );
        assert_eq!(agent_events(&app, child), ["reset"]);
        assert!(pump.children["child"].tools.is_empty());
        assert!(pump.children["child"].tail.is_none());
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "_kage/message", "messageId": "attempt", "phase": "start",
            }),
        );
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "tool_call", "toolCallId": "reused", "title": "read", "status": "pending", "rawInput": {"path": "good"},
            }),
        );
        assert_eq!(agent_events(&app, child), ["start:read"]);
        assert_eq!(pump.children["child"].tools["reused"].input["path"], "good");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replacing_a_childs_first_streaming_message_resets_before_replay() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &Value::Null);
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "old answer"}
            }),
        );
        assert_eq!(pump.children["child"].committed, 0);
        assert!(pump.children["child"].tail.is_some());
        child_update(
            &mut pump,
            &serde_json::json!({"sessionUpdate": "_kage/session_replaced"}),
        );
        assert_eq!(pump.children["child"].committed, 0);
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "new answer"}
            }),
        );
        let events = agent_events(&app, child);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            events,
            ["runstart", "text:old answer", "reset", "text:new answer"]
        );
    }

    #[test]
    fn terminal_announcements_settle_open_child_turns_once() {
        for (state, outcome) in [
            ("completed", "Completed"),
            ("cancelled", "Cancelled"),
            (
                "failed",
                "Failed { error: Other { message: \"subagent failed\" } }",
            ),
        ] {
            let (mut pump, app, _dialogs, _feed, dir) = test_pump();
            let child = announced_child(&mut pump, &app, &Value::Null);
            let _ = app.try_iter().count();
            child_update(
                &mut pump,
                &serde_json::json!({
                    "sessionUpdate": "_kage/turn", "phase": "start"
                }),
            );
            child_update(
                &mut pump,
                &serde_json::json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "partial"}
                }),
            );
            let terminal = Frame::Notification {
                method: "session/update".into(),
                params: serde_json::json!({"sessionId": "s1", "update": {
                    "sessionUpdate": "subagent_update", "subagentSessionId": "child", "state": state
                }}),
            };
            pump.absorb(terminal.clone());
            assert_eq!(
                agent_events(&app, child),
                [
                    "text:partial".to_owned(),
                    "msgend".to_owned(),
                    format!("runend:{outcome}")
                ]
            );
            pump.absorb(terminal);
            assert!(
                agent_events(&app, child).is_empty(),
                "a terminal announcement cannot replay or settle twice"
            );
            assert!(!pump.children["child"].running);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn replacing_a_first_thinking_tail_clears_tracking_before_replay() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &Value::Null);
        let _ = app.try_iter().count();
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "old reasoning"}
            }),
        );
        let _ = app.try_iter().count();
        child_update(
            &mut pump,
            &serde_json::json!({"sessionUpdate": "_kage/session_replaced"}),
        );
        assert_eq!(agent_events(&app, child), ["reset"]);
        assert!(pump.children["child"].tail.is_none());
        assert_eq!(pump.children["child"].committed, 0);
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "new answer"}
            }),
        );
        assert_eq!(agent_events(&app, child), ["text:new answer"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn child_tool_updates_deliver_arguments_and_replaced_progress() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &Value::Null);
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "tool_call", "toolCallId": "call-child", "title": "read", "status": "pending", "rawInput": {}
            }),
        );
        let _ = app.try_iter().count();
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "call-child", "rawInput": {"path": "file.rs"}
            }),
        );
        for progress in ["step 1", "step 2", "step 2"] {
            child_update(
                &mut pump,
                &serde_json::json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": "call-child", "status": "in_progress",
                    "content": [{"type": "content", "content": {"type": "text", "text": progress}}]
                }),
            );
        }
        let delivered: Vec<String> = app
            .try_iter()
            .filter(|event| event.session == child)
            .filter_map(|envelope| match envelope.event {
                kage_core::protocol::Event::Loop(LoopEvent::ToolCallArgsDelta {
                    input_partial,
                    ..
                }) => Some(format!("args:{input_partial}")),
                kage_core::protocol::Event::Loop(LoopEvent::ToolExecutionStart { .. }) => {
                    Some("executing".to_owned())
                }
                kage_core::protocol::Event::Loop(LoopEvent::ToolUpdate { update, .. }) => {
                    Some(format!("progress:{}", update.content))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            delivered,
            [
                "args:{\"path\":\"file.rs\"}",
                "executing",
                "progress:step 1",
                "progress:step 2"
            ]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn adopting_an_incoming_session_rebuilds_its_nested_child_mappings() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let old = announced_child(&mut pump, &app, &Value::Null);
        pump.open_recorded(Path::new("/sessions/next.jsonl"));
        let load = request_id(&pump.store.take_outgoing(), "session/load");
        let _ = app.try_iter().count();
        for (parent, child) in [("next", "incoming"), ("incoming", "nested")] {
            pump.absorb(Frame::Notification {
                method: "session/update".into(),
                params: serde_json::json!({"sessionId": parent, "update": {
                    "sessionUpdate": "subagent_update", "subagentSessionId": child, "toolCallId": child, "state": "running"
                }}),
            });
        }
        assert!(
            !pump.children.contains_key("incoming"),
            "the outgoing view must not adopt incoming agents early"
        );
        pump.absorb(Frame::Success {
            id: load,
            result: serde_json::json!({"configOptions": []}),
        });
        let incoming = pump.children["incoming"].app;
        let nested = pump.children["nested"].app;
        assert_eq!(pump.children.len(), 2);
        assert_eq!(pump.children["nested"].parent, "incoming");
        let files = lock(&pump.child_files);
        assert!(!files.contains_key(&old));
        assert_eq!(files.get(&incoming).map(String::as_str), Some("incoming"));
        assert_eq!(files.get(&nested).map(String::as_str), Some("nested"));
        drop(files);
        assert!(app.try_iter().any(|envelope| envelope.session == nested && matches!(
            envelope.event, kage_core::protocol::Event::Host(HostEvent::AgentSpawned { parent, .. }) if parent == incoming
        )));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn disconnect_settles_nested_children_and_closes_their_streams() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &Value::Null);
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "subagent_update", "subagentSessionId": "nested", "toolCallId": "nested", "state": "running"
            }),
        );
        let nested = pump.children["nested"].app;
        let _ = app.try_iter().count();
        for wire in ["child", "nested"] {
            pump.absorb(Frame::Notification {
                method: "session/update".into(),
                params: serde_json::json!({"sessionId": wire, "update": {
                    "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "partial"}
                }}),
            });
        }
        let _ = app.try_iter().count();
        pump.close();
        let envelopes: Vec<_> = app.try_iter().collect();
        for session in [child, nested] {
            let events: Vec<_> = envelopes
                .iter()
                .filter(|event| event.session == session)
                .map(|event| &event.event)
                .collect();
            assert!(
                matches!(
                    events.as_slice(),
                    [
                        kage_core::protocol::Event::Loop(LoopEvent::MessageEnd { .. }),
                        kage_core::protocol::Event::Host(HostEvent::RunEnded {
                            outcome: RunOutcome::Cancelled
                        })
                    ]
                ),
                "each live child closes its stream before it can be evicted: {events:?}"
            );
        }
        pump.close();
        assert!(app.try_iter().next().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_refused_child_prompt_returns_the_original_draft() {
        for (state, queue) in [("running", true), ("completed", false)] {
            let (mut pump, app, _dialogs, _feed, dir) = test_pump();
            let child = announced_child(&mut pump, &app, &serde_json::json!({"state": state}));
            let _ = app.try_iter().count();
            pump.handle(RunRequest::Submit {
                text: "keep this draft".to_owned(),
                images: Vec::new(),
                queue,
                session: Some(child),
            });
            assert!(!has_request(&pump.store.take_outgoing(), "session/prompt"));
            let returned = app.try_iter().find_map(|envelope| match envelope.event {
                kage_core::protocol::Event::Host(HostEvent::PromptWithdrawn {
                    content, ..
                }) if envelope.session == child => content,
                _ => None,
            });
            assert_eq!(
                returned,
                Some(vec![kage_core::Content::Text {
                    text: "keep this draft".to_owned()
                }])
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn child_steering_echoes_on_the_child_and_returns_a_rejected_prompt() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        advertise_steering(&mut pump);
        let child = announced_child(&mut pump, &app, &Value::Null);
        let _ = app.try_iter().count();
        pump.handle(RunRequest::Submit {
            text: "steer this child".to_owned(),
            images: Vec::new(),
            queue: false,
            session: Some(child),
        });
        let sent = pump.store.take_outgoing();
        let prompt = request_id(&sent, "session/prompt");
        for frame in &sent {
            pump.observe_outgoing(frame);
        }
        let echoes: Vec<_> = app
            .try_iter()
            .filter(|envelope| {
                matches!(
                    envelope.event,
                    kage_core::protocol::Event::Loop(LoopEvent::MessageAppended { .. })
                )
            })
            .collect();
        assert_eq!(echoes.len(), 1);
        assert_eq!(echoes[0].session, child);
        pump.absorb(Frame::Failure {
            id: prompt,
            error: RpcError::new(-32603, "child busy"),
        });
        let returned =
            app.try_iter().find_map(|envelope| match envelope.event {
                kage_core::protocol::Event::Host(HostEvent::PromptWithdrawn {
                    content, ..
                }) if envelope.session == child => content,
                _ => None,
            });
        assert_eq!(
            returned,
            Some(vec![kage_core::Content::Text {
                text: "steer this child".to_owned()
            }])
        );
        assert!(
            pump.children["child"].running,
            "a rejected steer must not settle the independent child run"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bootstrap_adoption_preserves_an_outstanding_child_approval() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.bootstrap(Some(Path::new("/sessions/s1.jsonl")));
        let load = RequestId::Number(pump.pending_open.as_ref().unwrap().request);
        let child = announced_child(&mut pump, &app, &Value::Null);
        pump.absorb(Frame::Request {
            id: RequestId::Number(101),
            method: "session/request_permission".into(),
            params: serde_json::json!({
                "sessionId": "child",
                "toolCall": {"toolCallId": "child-call", "title": "ls", "status": "pending", "rawInput": {}},
                "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}]
            }),
        });
        let ask = app
            .try_iter()
            .find_map(|event| match event.event {
                kage_core::protocol::Event::Host(HostEvent::PermissionRequested {
                    request_id,
                    ..
                }) if event.session == child => Some(request_id),
                _ => None,
            })
            .expect("the resumed child asks before the load response");
        pump.absorb(Frame::Success {
            id: load,
            result: serde_json::json!({"configOptions": []}),
        });
        assert!(pump.ask_ids.contains_key(&ask.0));
        assert!(!app.try_iter().any(|event| matches!(event.event,
            kage_core::protocol::Event::Host(HostEvent::PermissionResolved { request_id }) if request_id == ask
        )));
        pump.resolve_permission(ask, kage_tui::PermissionDecision::AllowOnce);
        assert!(pump.store.take_outgoing().iter().any(|frame| matches!(
            frame,
            Frame::Success {
                id: RequestId::Number(101),
                ..
            }
        )));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A permission the resumed session asked before `/resume` answered
    /// arrives while the wire still names the session left; adopting
    /// the resumed session shows it.
    #[test]
    fn resuming_a_session_shows_the_permission_it_already_asked() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let resumed = SessionId::new().to_string();
        pump.handle(RunRequest::ResumeSession(PathBuf::from(format!(
            "/sessions/{resumed}.jsonl"
        ))));
        let load = RequestId::Number(pump.pending_open.as_ref().unwrap().request);
        pump.absorb(Frame::Request {
            id: RequestId::Number(77),
            method: "session/request_permission".into(),
            params: serde_json::json!({
                "sessionId": resumed,
                "toolCall": {"toolCallId": "call-1", "title": "ls", "status": "pending", "rawInput": {}},
                "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}]
            }),
        });
        pump.absorb(Frame::Success {
            id: load,
            result: serde_json::json!({"configOptions": []}),
        });
        assert!(
            app.try_iter()
                .any(|event| event.session.to_string() == resumed
                    && matches!(
                        event.event,
                        kage_core::protocol::Event::Host(HostEvent::PermissionRequested { .. })
                    )),
            "the approval card reaches the App"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Errors startup wrote before any session existed show in the
    /// first session the App adopts.
    #[test]
    fn startup_notes_join_the_first_adopted_session() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        let notes = shared_buffer();
        lock(&notes).push_custom("kage:error", "config: bad option", false);
        pump.startup_notes = Some(Arc::clone(&notes));
        pump.handle(RunRequest::NewSession);
        let new = request_id(&pump.store.take_outgoing(), "session/new");
        pump.absorb(Frame::Success {
            id: new,
            result: serde_json::json!({"sessionId": "fresh"}),
        });
        let adopted = pump.store.shared_buffer("fresh");
        assert!(lock(&adopted).blocks().iter().any(|block| matches!(
            block.as_ref(),
            kage_tui::Block::Custom { text, .. } if text == "config: bad option"
        )));
        assert!(pump.startup_notes.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A streamed token wakes the App to repaint instead of sending it
    /// a state and a usage event that did not change.
    #[test]
    fn a_streamed_token_wakes_the_app_without_state_events() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let (wake_tx, wake_rx) = crossbeam_channel::bounded(1);
        pump.feed = Arc::new(FeedState {
            wake: Some(wake_tx),
            ..FeedState::default()
        });
        while app.try_recv().is_ok() {}
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "s1", "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "hi"}
            }}),
        });
        assert!(wake_rx.try_recv().is_ok(), "the App is woken");
        assert!(!app.try_iter().any(|event| matches!(
            event.event,
            kage_core::protocol::Event::Host(
                HostEvent::StateChanged { .. } | HostEvent::UsageUpdated { .. }
            )
        )));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The host's MCP catalog for the session on screen reaches the
    /// App, which `/mcp`, resource mentions and prompt commands read.
    #[test]
    fn the_mcp_catalog_reaches_the_app() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        while app.try_recv().is_ok() {}
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "s1", "update": {
                "sessionUpdate": "_kage/mcp_servers",
                "servers": [{"name": "docs", "status": "connected", "tools": 2}]
            }}),
        });
        let servers = app
            .try_iter()
            .find_map(|event| match event.event {
                kage_core::protocol::Event::Host(HostEvent::McpServers { servers }) => {
                    Some(servers)
                }
                _ => None,
            })
            .expect("the catalog is published");
        assert_eq!(servers[0].name, "docs");
        assert_eq!(servers[0].tools, 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A finished edit of the main session gets its line diff from the
    /// file, so the card shows where in the file it changed.
    #[test]
    fn a_finished_edit_gets_its_file_diff() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        std::fs::write(dir.join("a.txt"), "one\nTWO\nthree\n").unwrap();
        pump.cwd = dir.display().to_string();
        let tool = |status: &str| Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "s1", "update": {
                "sessionUpdate": if status == "in_progress" { "tool_call" } else { "tool_call_update" },
                "toolCallId": "e1",
                "title": "edit",
                "kind": "edit",
                "status": status,
                "rawInput": {"path": "a.txt", "old_string": "two", "new_string": "TWO"},
            }}),
        };
        pump.absorb(tool("in_progress"));
        pump.absorb(tool("completed"));
        let buffer = pump.store.shared_buffer("s1");
        let has_diff = lock(&buffer).blocks().iter().any(|block| {
            matches!(block.as_ref(), kage_tui::Block::ToolCall { name, diff: Some(_), .. } if name == "edit")
        });
        assert!(has_diff);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A compaction of the main session shows while it runs: its start
    /// as the engine path's `CompactionStarted`, its end as
    /// `CompactionEnded`.
    #[test]
    fn a_compaction_shows_while_it_runs() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let compaction = |fields: serde_json::Value| {
            let mut update = serde_json::json!({"sessionUpdate": "_kage/compaction"});
            for (key, value) in fields.as_object().unwrap() {
                update[key] = value.clone();
            }
            Frame::Notification {
                method: "session/update".into(),
                params: serde_json::json!({"sessionId": "s1", "update": update}),
            }
        };
        while app.try_recv().is_ok() {}
        pump.absorb(compaction(
            serde_json::json!({"phase": "started", "summarized": 7, "kept": 3}),
        ));
        assert!(app.try_iter().any(|event| matches!(
            event.event,
            kage_core::protocol::Event::Loop(LoopEvent::CompactionStarted {
                summarized: 7,
                kept: 3
            })
        )));
        pump.absorb(compaction(serde_json::json!({"phase": "aborted"})));
        assert!(app.try_iter().any(|event| matches!(
            event.event,
            kage_core::protocol::Event::Host(HostEvent::CompactionEnded)
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two runs of one shell command count as two, so the first to
    /// finish does not mark the other done.
    #[test]
    fn two_runs_of_one_shell_command_count_twice() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        let shell = |finished: bool, tail: &str| kage_acp::acp::ShellUpdate {
            command: "make".to_owned(),
            finished,
            tail: (!tail.is_empty()).then(|| tail.to_owned()),
            output: None,
            exit_code: None,
        };
        pump.track_shell("s1", &shell(false, ""));
        pump.track_shell("s1", &shell(false, "building"));
        pump.track_shell("s1", &shell(false, ""));
        assert_eq!(pump.shells["s1"].len(), 2);
        pump.track_shell("s1", &shell(true, ""));
        assert_eq!(pump.shells["s1"].len(), 1, "the other run goes on");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// After a login the host rebuilds its providers and this side
    /// rebuilds its own, so the new models are offered and run.
    #[test]
    fn a_provider_refresh_reloads_the_host_and_the_local_models() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        let rebuilt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&rebuilt);
        pump.rebuild_models = Box::new(move || {
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
            None
        });
        pump.handle(RunRequest::RefreshProviders);
        assert!(has_request(
            &pump.store.take_outgoing(),
            "_kage/providers/reload"
        ));
        assert!(rebuilt.load(std::sync::atomic::Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn background_provider_reload_failures_are_retained_as_notifications() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.refresh_providers();
        let request = pump
            .store
            .take_outgoing()
            .into_iter()
            .find_map(|frame| match frame {
                Frame::Request { id, method, .. } if method == "_kage/providers/reload" => Some(id),
                _ => None,
            })
            .unwrap();
        pump.absorb(Frame::Failure {
            id: request,
            error: RpcError::new(-32603, "invalid provider configuration"),
        });
        assert!(pump.operational_requests.is_empty());
        let notices: Vec<_> = app
            .try_iter()
            .filter_map(|envelope| match envelope.event {
                kage_core::protocol::Event::Host(HostEvent::Notice {
                    text, transient, ..
                }) => Some((text, transient)),
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].0.contains("invalid provider configuration"));
        assert!(notices[0].1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn successful_background_requests_do_not_accumulate_routing_state() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.refresh_providers();
        let request = pump
            .store
            .take_outgoing()
            .into_iter()
            .find_map(|frame| match frame {
                Frame::Request { id, method, .. } if method == "_kage/providers/reload" => Some(id),
                _ => None,
            })
            .unwrap();
        pump.absorb(Frame::Success {
            id: request,
            result: serde_json::json!({}),
        });
        assert!(pump.operational_requests.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A child transcript replayed whole goes to the App in transcript
    /// order: the text before a tool call ahead of it, the call, then
    /// what follows, which streams as the tail.
    #[test]
    fn a_replayed_child_transcript_keeps_its_order() {
        let call = kage_client::ToolCallItem {
            tool_call_id: "t1".to_owned(),
            title: "read".to_owned(),
            name: Some("read".to_owned()),
            locations: None,
            kind: kage_acp::acp::ToolKind::Read,
            status: ToolCallStatus::Completed,
            input: Some(serde_json::json!({"path": "a"})),
            swarm: None,
            content: Vec::new(),
            raw_output: None,
            took_ms: None,
        };
        let items = vec![
            kage_client::TranscriptItem::Assistant {
                text: "looking".to_owned(),
            },
            kage_client::TranscriptItem::ToolCall(call),
            kage_client::TranscriptItem::Assistant {
                text: "found".to_owned(),
            },
        ];
        let mut track = ChildTrack {
            app: SessionId::new(),
            parent: "s1".to_owned(),
            committed: 0,
            tools: BTreeMap::new(),
            tail: None,
            running: true,
            ended: false,
            pruned: false,
        };
        let order: Vec<String> = child_events(&items, &mut track)
            .into_iter()
            .map(|event| match event {
                kage_core::protocol::Event::Loop(LoopEvent::TextDelta { delta, .. }) => {
                    format!("text:{delta}")
                }
                kage_core::protocol::Event::Loop(LoopEvent::MessageEnd { .. }) => "end".to_owned(),
                kage_core::protocol::Event::Loop(LoopEvent::ToolCallStart { name, .. }) => {
                    format!("start:{name}")
                }
                kage_core::protocol::Event::Loop(LoopEvent::ToolCallEnd { .. }) => {
                    "done".to_owned()
                }
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            order,
            ["text:looking", "end", "start:read", "done", "text:found"]
        );
        assert_eq!(track.committed, 2);
        assert!(child_events(&items, &mut track).is_empty(), "nothing twice");
    }

    /// A finished subagent's transcript reaches its view whole, then the
    /// client lets go of its items, which the view already holds.
    #[test]
    fn a_finished_child_is_pruned_after_its_transcript_reached_the_app() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &serde_json::json!({"state": "running"}));
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "all done"}
            }),
        );
        let _ = app.try_iter().count();
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "s1", "update": {
                "sessionUpdate": "subagent_update",
                "subagentSessionId": "child",
                "name": "general",
                "task": "list files",
                "toolCallId": "call-agent",
                "state": "completed",
            }}),
        });
        let session = pump
            .store
            .state()
            .session("child")
            .expect("the child is still known");
        assert!(session.items.is_empty(), "{:?}", session.items);
        assert!(pump.children["child"].pruned);
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": " late"}
            }),
        );
        let late: Vec<String> = app
            .try_iter()
            .filter(|envelope| envelope.session == child)
            .filter_map(|envelope| match envelope.event {
                kage_core::protocol::Event::Loop(LoopEvent::TextDelta { delta, .. }) => Some(delta),
                _ => None,
            })
            .collect();
        assert_eq!(late, [" late"], "a late item still reaches the view, once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A pruned subagent that runs again shows its past from its file,
    /// since the client no longer holds it.
    #[test]
    fn a_restarted_pruned_child_shows_its_recorded_history() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let main = dir.join("s1.jsonl");
        let header = |session| kage_session::entry::Header {
            version: kage_session::FORMAT_VERSION,
            session,
            id: kage_session::EntryId::new(),
            ts: chrono::Utc::now(),
            cwd: dir.clone(),
            model: "test:model".to_owned(),
            system_prompt: String::new(),
            backend: None,
            parent_session: None,
            parent_entry: None,
        };
        kage_session::SessionWriter::create(&main, header(SessionId::new())).unwrap();
        let file = kage_session::layout::agent_file(&main, "child");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut writer =
            kage_session::SessionWriter::create(&file, header(SessionId::new())).unwrap();
        writer
            .append(&kage_session::entry::SessionEntry::Message(
                kage_session::entry::MessageEntry {
                    id: kage_session::EntryId::new(),
                    ts: chrono::Utc::now(),
                    message: Arc::new(Message::new(
                        Role::User,
                        vec![Content::Text {
                            text: "earlier task".to_owned(),
                        }],
                        None,
                    )),
                    usage: None,
                },
            ))
            .unwrap();
        drop(writer);
        lock(&pump.mirror).point_at(main);
        let child = announced_child(&mut pump, &app, &serde_json::json!({"state": "completed"}));
        assert!(pump.children["child"].pruned);
        let _ = app.try_iter().count();
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "s1", "update": {
                "sessionUpdate": "subagent_update",
                "subagentSessionId": "child",
                "name": "general",
                "task": "list files",
                "toolCallId": "call-agent",
                "state": "running",
            }}),
        });
        let timeline = app
            .try_iter()
            .find_map(|envelope| match envelope.event {
                kage_core::protocol::Event::Host(HostEvent::SessionChanged {
                    timeline, ..
                }) if envelope.session == child => Some(timeline),
                _ => None,
            })
            .expect("the restart resets the view");
        assert_eq!(timeline.len(), 1, "{timeline:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A second `/new` while one is opening adds nothing: the session
    /// on its way is already new.
    #[test]
    fn a_second_new_session_while_one_opens_is_dropped() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::NewSession);
        pump.handle(RunRequest::NewSession);
        assert!(
            !pump
                .unadopted
                .iter()
                .any(|held| matches!(held, RunRequest::NewSession))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_submission_racing_with_disconnect_returns_text_and_attachments() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &Value::Null);
        pump.close();
        let _ = app.try_iter().count();
        pump.handle(RunRequest::Submit {
            text: "not delivered".into(),
            images: vec![kage_tui::image::AttachedImage {
                source: MediaSource::Url {
                    url: "https://example.test/image.png".into(),
                },
                mime: "image/png".into(),
                label: "image".into(),
                bytes: 0,
            }],
            queue: false,
            session: Some(child),
        });
        assert!(!has_request(&pump.store.take_outgoing(), "session/prompt"));
        let content = app
            .try_iter()
            .find_map(|event| match event.event {
                kage_core::protocol::Event::Host(HostEvent::PromptWithdrawn {
                    content, ..
                }) if event.session == child => content,
                _ => None,
            })
            .expect("a disconnected submission returns to its draft");
        assert_eq!(
            content,
            vec![
                kage_core::Content::Text {
                    text: "not delivered".into()
                },
                kage_core::Content::Image {
                    source: MediaSource::Url {
                        url: "https://example.test/image.png".into()
                    },
                    mime: "image/png".into()
                },
            ]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn recalling_a_child_prompt_does_not_withdraw_from_the_main_session() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &Value::Null);
        pump.handle(RunRequest::RecallPrompt {
            session: Some(child),
            delivery: Delivery::Steer,
        });
        assert!(pump.store.take_outgoing().is_empty());
        assert!(
            notices(&app)
                .iter()
                .any(|(_, message)| message.contains("cannot be recalled"))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_unconsumed_child_steer_returns_once_even_if_the_run_failed() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        advertise_steering(&mut pump);
        let child = announced_child(&mut pump, &app, &Value::Null);
        pump.handle(RunRequest::Submit {
            text: "unconsumed".into(),
            images: Vec::new(),
            queue: false,
            session: Some(child),
        });
        let outgoing = pump.store.take_outgoing();
        let prompt = request_id(&outgoing, "session/prompt");
        for frame in &outgoing {
            pump.observe_outgoing(frame);
        }
        let _ = app.try_iter().count();
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "_kage/prompt_withdrawn", "delivery": "steer",
                "content": [{"type": "text", "text": "unconsumed"}]
            }),
        );
        pump.absorb(Frame::Failure {
            id: prompt,
            error: RpcError::new(-32603, "provider failed"),
        });
        let returned: Vec<_> = app
            .try_iter()
            .filter_map(|event| match event.event {
                kage_core::protocol::Event::Host(HostEvent::PromptWithdrawn {
                    content, ..
                }) if event.session == child => content,
                _ => None,
            })
            .collect();
        assert_eq!(
            returned,
            vec![vec![kage_core::Content::Text {
                text: "unconsumed".into()
            }]]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_subagent_ask_answers_on_its_own_session() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &Value::Null);
        let _ = app.try_iter().count();
        pump.absorb(Frame::Request {
            id: RequestId::Number(101),
            method: "session/request_permission".into(),
            params: serde_json::json!({
                "sessionId": "child",
                "toolCall": {
                    "toolCallId": "call-child",
                    "title": "ls",
                    "kind": "read",
                    "status": "pending",
                    "rawInput": {"path": "/w"}
                },
                "options": [
                    {"optionId": "allow", "name": "Allow ls", "kind": "allow_once"},
                    {"optionId": "allow_session", "name": "Allow ls for this session", "kind": "allow_always"},
                    {"optionId": "reject", "name": "Reject ls", "kind": "reject_once"}
                ]
            }),
        });
        let asked = app
            .try_iter()
            .filter(|envelope| envelope.session == child)
            .find_map(|envelope| match envelope.event {
                kage_core::protocol::Event::Host(HostEvent::PermissionRequested {
                    request_id,
                    tool,
                    ..
                }) => Some((request_id, tool)),
                _ => None,
            })
            .expect("the child's ask forwards");
        assert_eq!(asked.1, "ls");
        pump.resolve_permission(asked.0, kage_tui::PermissionDecision::AllowOnce);
        let sent = pump.store.take_outgoing();
        assert!(
            sent.iter().any(
                |frame| matches!(frame, Frame::Success { id, .. } if *id == RequestId::Number(101))
            ),
            "the answer rides the child's request: {sent:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_prompt_addressed_to_an_agent_reaches_its_session() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        advertise_steering(&mut pump);
        let child = announced_child(&mut pump, &app, &Value::Null);
        let _ = app.try_iter().count();
        pump.handle(RunRequest::Submit {
            text: "keep going".to_owned(),
            images: Vec::new(),
            queue: false,
            session: Some(child),
        });
        let sent = pump.store.take_outgoing();
        let to_child = sent.iter().any(|frame| match frame {
            Frame::Request { method, params, .. } if method == "session/prompt" => {
                params.get("sessionId").and_then(Value::as_str) == Some("child")
                    && params["delivery"] == "steer"
            }
            _ => false,
        });
        assert!(to_child, "the prompt rides the child session: {sent:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancel_addressed_to_an_agent_cancels_its_session() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &Value::Null);
        let _ = app.try_iter().count();
        pump.handle(RunRequest::Cancel {
            session: Some(child),
        });
        let sent = pump.store.take_outgoing();
        let to_child = sent.iter().any(|frame| match frame {
            Frame::Notification { method, params } if method == "session/cancel" => {
                params.get("sessionId").and_then(Value::as_str) == Some("child")
            }
            _ => false,
        });
        let to_main = sent.iter().any(|frame| match frame {
            Frame::Notification { method, params } if method == "session/cancel" => {
                params.get("sessionId").and_then(Value::as_str) == Some("s1")
            }
            _ => false,
        });
        assert!(to_child, "the cancel rides the child session: {sent:?}");
        assert!(!to_main, "the main run keeps going: {sent:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_child_shows_its_error_in_its_view() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &serde_json::json!({}));
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "_kage/notice",
                "tone": "error",
                "text": "auth failed: the key was refused"
            }),
        );
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "s1", "update": {
                "sessionUpdate": "subagent_update",
                "subagentSessionId": "child",
                "state": "failed",
                "reason": "auth failed: the key was refused"
            }}),
        });
        let notices: Vec<_> = app
            .try_iter()
            .filter(|envelope| envelope.session == child)
            .filter_map(|envelope| match envelope.event {
                kage_core::protocol::Event::Host(HostEvent::Notice { text, .. }) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(notices, ["auth failed: the key was refused"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_restored_agent_takes_the_totals_and_run_time_its_parent_reports() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(
            &mut pump,
            &app,
            &serde_json::json!({
                "state": "completed",
                "model": "mock/m",
                "usage": {
                    "input": 120,
                    "output": 30,
                    "cacheRead": 400,
                    "cost": 0.5,
                    "costStatus": "estimated",
                    "runMs": 4200
                }
            }),
        );
        let events: Vec<_> = app
            .try_iter()
            .filter(|envelope| envelope.session == child)
            .map(|envelope| envelope.event)
            .collect();
        assert!(
            !events.iter().any(|event| matches!(
                event,
                kage_core::protocol::Event::Host(HostEvent::RunStarted)
            )),
            "a finished agent never reads as running: {events:?}"
        );
        let usage = events
            .iter()
            .rev()
            .find_map(|event| match event {
                kage_core::protocol::Event::Host(HostEvent::UsageUpdated { usage }) => Some(*usage),
                _ => None,
            })
            .expect("the reported totals reach the agent");
        assert_eq!(
            (
                usage.total.input,
                usage.total.output,
                usage.total.cache_read
            ),
            (120, 30, 400)
        );
        assert!((usage.cost - 0.5).abs() < 1e-9);
        assert_eq!(usage.cost_status, kage_core::CostStatus::Estimated);
        assert!(
            events.iter().any(|event| matches!(
                event,
                kage_core::protocol::Event::Host(HostEvent::RunTime { ms: 4200 })
            )),
            "{events:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_agent_announced_finished_replays_and_settles() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        // The child's whole turn arrives before its announcement, as
        // on a reconnect.
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call-child",
                "title": "ls",
                "kind": "read",
                "status": "completed",
                "rawInput": {"path": "/w"},
                "content": [{"type": "content", "content": {"type": "text", "text": "main.rs\nlib.rs"}}]
            }),
        );
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "Listed both."}
            }),
        );
        let _ = app.try_iter().count();
        let child = announced_child(&mut pump, &app, &serde_json::json!({"state": "completed"}));
        assert_eq!(
            agent_events(&app, child),
            [
                "start:ls",
                "end:main.rs\nlib.rs",
                "text:Listed both.",
                "msgend",
                "runend:Completed",
            ],
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bootstraps `pump` and returns the `initialize` message it sent.
    fn bootstrap_initialize(pump: &mut Pump) -> Value {
        // A pipe whose read half this helper holds: the frames bootstrap
        // flushes land here instead of the leaked ends.
        let (to_agent, mut from_pump) = crate::tui::pipe::channel_pair();
        let (_, from_agent) = crate::tui::pipe::channel_pair();
        pump.transport = Transport::stream(
            BufReader::new(from_agent),
            to_agent,
            None,
            crossbeam_channel::unbounded().0,
        )
        .unwrap();
        pump.bootstrap(None);
        let mut lines = Vec::new();
        for _ in 0..3 {
            let mut line = Vec::new();
            let mut byte = [0u8; 1];
            while !line.ends_with(b"\n") {
                if from_pump.read(&mut byte).unwrap_or(0) == 0 {
                    break;
                }
                line.push(byte[0]);
            }
            lines.push(String::from_utf8_lossy(&line).to_string());
        }
        lines
            .iter()
            .find_map(|line| {
                serde_json::from_str::<Value>(line.trim())
                    .ok()
                    .filter(|frame| frame["method"] == "initialize")
            })
            .expect("bootstrap initializes")
    }

    /// Bootstraps `pump`, checks that `settings` are all the kage
    /// settings it asks for, and answers with an agent that offers
    /// display details.
    fn assert_bootstrap_without_display_details(pump: &mut Pump, settings: &Value) {
        let initialize = bootstrap_initialize(pump);
        assert_eq!(
            &initialize["params"]["clientCapabilities"]["_meta"]["kage"],
            settings
        );
        pump.store.absorb(Frame::Success {
            id: RequestId::from_value(&initialize["id"]).unwrap(),
            result: serde_json::json!({
                "protocolVersion": 1,
                "agentCapabilities": {},
                "_meta": {"kage": {"display": {"version": 1}}},
            }),
        });
        assert!(pump.store.state().capabilities.is_some());
        assert!(!pump.store.state().display_details);
    }

    #[test]
    fn the_bootstrap_does_not_ask_for_display_details() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        assert_bootstrap_without_display_details(
            &mut pump,
            &serde_json::json!({
                "unconfiguredTools": "allow",
                "attemptOutput": true,
                "historyWindow": HISTORY_WINDOW,
            }),
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_bootstrap_of_a_plugin_host_does_not_ask_for_display_details() {
        let (mut pump, _app, dir) = hosted_pump();
        assert_bootstrap_without_display_details(
            &mut pump,
            &serde_json::json!({
                "unconfiguredTools": "allow",
                "pluginHost": true,
                "attemptOutput": true,
                "historyWindow": HISTORY_WINDOW,
            }),
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_bootstrap_advertises_subagents() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        let initialize = bootstrap_initialize(&mut pump);
        assert_eq!(
            initialize["params"]["clientCapabilities"]["subagents"],
            serde_json::json!({})
        );
        assert_eq!(
            initialize["params"]["clientCapabilities"]["_meta"]["kage"]["attemptOutput"],
            true
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_replaced_child_transcript_replays_from_empty() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &Value::Null);
        let _ = app.try_iter().count();
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call-child",
                "title": "ls",
                "kind": "read",
                "status": "pending",
                "rawInput": {"path": "/w"}
            }),
        );
        // An undo or rewind replaces the child's conversation: the
        // tracking must reset instead of slicing past the transcript.
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "_kage/session_replaced"
            }),
        );
        child_update(
            &mut pump,
            &serde_json::json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call-again",
                "title": "rm",
                "kind": "edit",
                "status": "completed",
                "rawInput": {"path": "/w"},
                "content": [{"type": "content", "content": {"type": "text", "text": "done"}}]
            }),
        );
        assert_eq!(
            agent_events(&app, child),
            ["start:ls", "reset", "start:rm", "end:done"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_session_s_ask_moving_leaves_other_cards_alone() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &Value::Null);
        let _ = app.try_iter().count();
        let ask = |session: &str, id: u64| Frame::Request {
            id: RequestId::Number(id),
            method: "session/request_permission".into(),
            params: serde_json::json!({
                "sessionId": session,
                "toolCall": {
                    "toolCallId": "call",
                    "title": "ls",
                    "kind": "read",
                    "status": "pending",
                    "rawInput": {"path": "/w"}
                },
                "options": [
                    {"optionId": "allow", "name": "Allow ls", "kind": "allow_once"},
                    {"optionId": "reject", "name": "Reject ls", "kind": "reject_once"}
                ]
            }),
        };
        pump.absorb(ask("s1", 201));
        pump.absorb(ask("child", 101));
        let _ = app.try_iter().count();
        // The agent withdraws the child's ask: only its card resolves.
        pump.absorb(Frame::Notification {
            method: "$/cancel_request".into(),
            params: serde_json::json!({"requestId": 101}),
        });
        let resolved: Vec<(SessionId, u64)> = app
            .try_iter()
            .filter_map(|envelope| match envelope.event {
                kage_core::protocol::Event::Host(HostEvent::PermissionResolved { request_id }) => {
                    Some((envelope.session, request_id.0))
                }
                _ => None,
            })
            .collect();
        assert_eq!(resolved.len(), 1, "one card resolves: {resolved:?}");
        assert_eq!(resolved[0].0, child, "the child's card resolves");
        assert_ne!(resolved[0].0, pump.app_session);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_request_for_a_gone_agent_is_refused_not_aimed_at_the_main() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let child = announced_child(&mut pump, &app, &Value::Null);
        let _ = app.try_iter().count();
        pump.children.clear();
        pump.handle(RunRequest::Cancel {
            session: Some(child),
        });
        let sent = pump.store.take_outgoing();
        assert!(
            !sent.iter().any(|frame| matches!(
                frame,
                Frame::Notification { method, .. } if method == "session/cancel"
            )),
            "the main run keeps going: {sent:?}"
        );
        pump.handle(RunRequest::Submit {
            text: "hi".to_owned(),
            images: Vec::new(),
            queue: false,
            session: Some(child),
        });
        let sent = pump.store.take_outgoing();
        assert!(
            !sent.iter().any(|frame| matches!(
                frame,
                Frame::Request { method, .. } if method == "session/prompt"
            )),
            "the main agent is not prompted: {sent:?}"
        );
        assert!(
            notices(&app)
                .iter()
                .any(|(level, _)| *level == NoticeLevel::Warning),
            "the gone agent is named"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A pump whose run on `s1` is in flight, with the recorder's
    /// queue to read.
    fn running_pump() -> (
        Pump,
        mpsc::Receiver<Envelope>,
        mpsc::Receiver<(String, RunOutcome)>,
        PathBuf,
    ) {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let (recorder, finished_runs) = mpsc::channel();
        pump.recorder = recorder;
        pump.handle(RunRequest::Submit {
            text: "go".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        pump.flush();
        let _ = app.try_iter().count();
        (pump, app, finished_runs, dir)
    }

    fn run_ended(app: &mpsc::Receiver<Envelope>) -> Vec<RunOutcome> {
        app.try_iter()
            .filter_map(|envelope| match envelope.event {
                kage_core::protocol::Event::Host(HostEvent::RunEnded { outcome }) => Some(outcome),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_run_ends_as_the_stop_reason_says() {
        for (reason, expected) in [
            ("end_turn", RunOutcome::Completed),
            ("cancelled", RunOutcome::Cancelled),
        ] {
            let (mut pump, app, recorded, dir) = running_pump();
            // The prompt is the only request the pump has sent.
            let prompt = pump
                .prompts
                .keys()
                .next()
                .cloned()
                .expect("a prompt is out");
            pump.absorb(Frame::Success {
                id: prompt,
                result: serde_json::json!({"stopReason": reason}),
            });
            assert_eq!(run_ended(&app), std::slice::from_ref(&expected), "{reason}");
            assert_eq!(
                recorded.try_recv().unwrap(),
                ("test:model".to_owned(), expected)
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_failed_prompt_ends_the_run_as_failed() {
        let (mut pump, app, recorded, dir) = running_pump();
        let prompt = pump
            .prompts
            .keys()
            .next()
            .cloned()
            .expect("a prompt is out");
        pump.absorb(Frame::Failure {
            id: prompt,
            error: RpcError::new(-32000, "provider down".to_owned()),
        });
        let ended = run_ended(&app);
        assert!(
            matches!(
                ended.as_slice(),
                [RunOutcome::Failed {
                    error: kage_core::LoopError::Provider { message }
                }] if message == "provider down"
            ),
            "{ended:?}"
        );
        assert!(matches!(
            recorded.try_recv().unwrap().1,
            RunOutcome::Failed { .. }
        ));
        assert!(!pump.running);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failed prompt shows its error once, as the run's failure,
    /// not again as a failed request.
    #[test]
    fn a_failed_prompt_reports_its_error_once() {
        let (mut pump, app, _recorded, dir) = running_pump();
        let prompt = pump
            .prompts
            .keys()
            .next()
            .cloned()
            .expect("a prompt is out");
        let _ = app.try_iter().count();
        pump.absorb(Frame::Failure {
            id: prompt,
            error: RpcError::new(-32000, "provider down".to_owned()),
        });
        let repeated = notices(&app)
            .into_iter()
            .filter(|(_, text)| text.contains("provider down"))
            .count();
        assert_eq!(repeated, 0, "the run's failure carries the error");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_closed_pump_waits_for_the_app_instead_of_spinning() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        // The frames sender is gone, so every read of the channel
        // fails at once, as after the reader thread ends.
        let (frames_tx, frames_rx) = crossbeam_channel::unbounded();
        drop(frames_tx);
        pump.frames = frames_rx;
        pump.close();
        let (requests, requests_rx) = crossbeam_channel::unbounded::<RunRequest>();
        pump.requests = requests_rx;
        let start = std::time::Instant::now();
        for _ in 0..5 {
            assert!(pump.pass());
        }
        assert!(
            start.elapsed() >= TICK * 4,
            "five passes took {:?}: the pump spins on the dead connection",
            start.elapsed()
        );
        drop(requests);
        assert!(!pump.pass(), "a gone App ends the pump");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bootstrap_resume_does_not_close_the_session_it_adopts() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.bootstrap(Some(Path::new("/sessions/resumed.jsonl")));
        let _ = std::fs::remove_dir_all(&dir);
        // bootstrap flushed its frames to the transport, so the load's
        // request id is read from the pump's pending open.
        let load = RequestId::Number(
            pump.pending_open
                .as_ref()
                .expect("the load is pending")
                .request,
        );
        pump.absorb(Frame::Success {
            id: load,
            result: serde_json::json!({"configOptions": model_options("test:model")}),
        });
        assert_eq!(pump.wire, "resumed");
        let after = pump.store.take_outgoing();
        assert!(
            !after.iter().any(|frame| {
                frame.to_value()["method"] == "session/close"
                    && frame.to_value()["params"]["sessionId"] == "resumed"
            }),
            "the resume was closed on adoption: {after:?}"
        );

        // A failed startup resume falls back to a new session and
        // closes neither the phantom nor anything else.
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.bootstrap(Some(Path::new("/sessions/resumed.jsonl")));
        // bootstrap flushed its frames to the transport, so the load's
        // request id is read from the pump's pending open.
        let load = RequestId::Number(
            pump.pending_open
                .as_ref()
                .expect("the load is pending")
                .request,
        );
        pump.absorb(Frame::Failure {
            id: load,
            error: kage_client::RpcError::new(-32603, "the session file is gone".to_owned()),
        });
        let after = pump.store.take_outgoing();
        assert!(
            !after
                .iter()
                .any(|frame| frame.to_value()["method"] == "session/close"),
            "the phantom resume was closed: {after:?}"
        );
        assert_eq!(pump.wire, "", "the phantom wire is dropped");
        assert!(
            after
                .iter()
                .any(|frame| frame.to_value()["method"] == "session/new"),
            "the fallback asks for a new session: {after:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_resumed_session_rides_the_same_meta_a_new_one_does() {
        let (mut pump, _app, dir) = hosted_pump();
        pump.yolo = true;
        pump.open_recorded(Path::new("/sessions/resumed.jsonl"));
        let frames = pump.store.take_outgoing();
        let load = frames
            .iter()
            .find(|frame| frame.to_value()["method"] == "session/load")
            .expect("the load went out");
        let params = &load.to_value()["params"];
        let kage = &params["_meta"]["kage"];
        assert_eq!(
            kage["plugins"], "client",
            "a hosted pump hosts the resume too"
        );
        assert_eq!(kage["yolo"], pump.yolo);
        assert_eq!(params["sessionId"], "resumed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_config_override_selects_a_private_tui_host() {
        const CHILD: &str = "TEST_KAGE_PRIVATE_UPSTREAM";
        if std::env::var_os(CHILD).is_some() {
            assert!(matches!(
                choose_upstream(false, Path::new(".")),
                (Upstream::Private, None)
            ));
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tui::acp::tests::a_config_override_selects_a_private_tui_host",
                "--nocapture",
            ])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .env("XDG_STATE_HOME", dir.path().join("state"))
            .env("XDG_RUNTIME_DIR", dir.path().join("runtime"))
            .env("KAGE_PERMISSIONS__TOOLS__READ__DEFAULT", "deny")
            .env("KAGE_HOST_IDLE_SECS", "1")
            .env(CHILD, "1")
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            output.stderr.is_empty(),
            "the override must select private hosting before trying to connect: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// The question ask the agent sends for an `ask_user_question`
    /// call.
    fn question_frame() -> Frame {
        Frame::Request {
            id: RequestId::Number(9),
            method: "session/request_permission".into(),
            params: serde_json::json!({
                "sessionId": "s1",
                "toolCall": {"toolCallId": "call-q", "title": "ask_user_question",
                    "kind": "other", "status": "pending",
                    "rawInput": {"question": "Which auth?"}},
                "options": [
                    {"optionId": "choice-0", "name": "API key", "kind": "allow_once"},
                    {"optionId": "skip", "name": "Skip", "kind": "reject_once"},
                ],
                "_meta": {"kage": {"question": {"prompt": {
                    "header": "Auth",
                    "question": "How should the agent sign in?",
                    "options": [
                        {"label": "API key"},
                        {"label": "OAuth", "description": "opens a browser"},
                    ],
                    "multiSelect": false,
                }}}},
            }),
        }
    }

    #[test]
    fn a_question_ask_becomes_a_question_panel() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let changes = pump.store.absorb(question_frame());
        for change in changes {
            pump.react(change);
        }
        let envelope = app.recv_timeout(Duration::from_secs(5)).unwrap();
        match envelope.event {
            kage_core::protocol::Event::Host(HostEvent::QuestionAsked {
                request_id,
                questions,
                ..
            }) => {
                assert_eq!(request_id, kage_core::protocol::RequestId(0));
                assert_eq!(questions.len(), 1);
                assert_eq!(questions[0].header, "Auth");
                assert_eq!(questions[0].options.len(), 2);
                assert_eq!(questions[0].options[1].label, "OAuth");
            }
            other => panic!("expected the question, got {other:?}"),
        }
        // The panel's answer maps the picked label back to the wire's
        // `choice-<n>` option and rides the written answer.
        pump.handle(RunRequest::AnswerQuestion {
            request_id: kage_core::protocol::RequestId(0),
            answers: Some(vec![vec!["API key".to_owned()]]),
        });
        let outgoing = pump.store.take_outgoing();
        let Frame::Success { id, result } = &outgoing[0] else {
            panic!("the answer replies, got {:?}", outgoing[0])
        };
        assert_eq!(*id, RequestId::Number(9));
        assert_eq!(result["outcome"]["optionId"], "choice-0", "{result}");
        assert_eq!(
            result["_meta"]["kage"]["question"]["answer"][0], "API key",
            "{result}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_ask_shows_a_card_and_allow_session_falls_back_to_allow() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let changes = pump.store.absorb(Frame::Request {
            id: RequestId::Number(7),
            method: "session/request_permission".into(),
            params: serde_json::json!({
                "sessionId": "s1",
                "toolCall": {"toolCallId": "call-sh", "title": "shell",
                    "kind": "execute", "status": "pending",
                    "rawInput": {"command": "cargo test"}},
                "options": [
                    {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "reject", "name": "Reject", "kind": "reject_once"},
                ],
            }),
        });
        for change in changes {
            pump.react(change);
        }
        let envelope = app.recv_timeout(Duration::from_secs(5)).unwrap();
        match envelope.event {
            kage_core::protocol::Event::Host(HostEvent::PermissionRequested {
                request_id,
                tool,
                subject,
                ..
            }) => {
                assert_eq!(request_id, kage_core::protocol::RequestId(0));
                assert_eq!(tool, "shell");
                assert_eq!(subject, "cargo test");
            }
            other => panic!("expected the ask, got {other:?}"),
        }
        // The session offers no allow-always option, so a session-long
        // verdict answers the allow-once one instead of vanishing.
        pump.handle(RunRequest::ResolvePermission {
            request_id: kage_core::protocol::RequestId(0),
            decision: kage_tui::PermissionDecision::AllowSession,
        });
        let outgoing = pump.store.take_outgoing();
        let Frame::Success { result, .. } = &outgoing[0] else {
            panic!("the verdict replies, got {:?}", outgoing[0])
        };
        assert_eq!(result["outcome"]["optionId"], "allow", "{result}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dialog_ask_reaches_the_app_and_its_answer_replies() {
        let (mut pump, _app, dialogs, _feed, dir) = test_pump();
        let changes = pump.store.absorb(Frame::Request {
            id: RequestId::Number(11),
            method: "_kage/ui/dialog".into(),
            params: serde_json::json!({
                "kind": "ui.select",
                "payload": {"title": "Pick one", "items": ["a", "b"]},
            }),
        });
        for change in changes {
            pump.react(change);
        }
        match dialogs.recv_timeout(Duration::from_secs(5)).unwrap() {
            PluginDialog::Select {
                title,
                items,
                reply,
            } => {
                assert_eq!(title, "Pick one");
                assert_eq!(items.len(), 2);
                let _ = reply.send(Some(serde_json::json!("b")));
            }
            PluginDialog::Confirm { .. }
            | PluginDialog::Input { .. }
            | PluginDialog::Editor { .. } => {
                panic!("expected the select")
            }
        }
        pump.poll_dialogs();
        let outgoing = pump.store.take_outgoing();
        let Frame::Success { id, result } = &outgoing[0] else {
            panic!("the answer replies, got {:?}", outgoing[0])
        };
        assert_eq!(*id, RequestId::Number(11));
        assert_eq!(result, "b", "{result}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_settings_ride_the_new_session_meta() {
        let options: kage_plugin::SharedOptions =
            Arc::new(Mutex::new(kage_core::options::OptionStore::default()));
        lock(&options)
            .set(
                "compaction_threshold",
                // Off the default of 0.8: a value the default already
                // holds never changes its source.
                OptionValue::Float(0.6),
                kage_core::options::OptionSource::Lua,
            )
            .unwrap();
        lock(&options)
            .set(
                "max_provider_retries",
                OptionValue::Int(2),
                kage_core::options::OptionSource::Lua,
            )
            .unwrap();
        lock(&options)
            .set(
                "thinking_level",
                OptionValue::Str("high".to_owned()),
                kage_core::options::OptionSource::Lua,
            )
            .unwrap();
        let registry = ProviderRegistry::default();
        let meta = session_meta(&options, &registry, "test:model", "", false, false, false);
        let kage = meta.kage.expect("the settings are set");
        assert_eq!(kage.model.as_deref(), Some("test:model"));
        assert!(
            session_meta(&options, &registry, "acp:reviewer", "", false, false, false)
                .kage
                .unwrap()
                .model
                .is_none(),
            "an external agent pick is not an engine model"
        );
        assert!(!kage.yolo);
        assert!(kage.system_prompt.is_none(), "an empty system adds nothing");
        let opt = kage.opt.expect("the options are set");
        assert_eq!(opt.compaction_threshold, Some(0.6));
        assert_eq!(opt.max_provider_retries, Some(2));
        assert_eq!(
            opt.thinking_level.as_deref(),
            Some("high"),
            "the level keeps its ladder string"
        );
        // A clean store sends nothing, and a system prompt rides along.
        let clean: kage_plugin::SharedOptions =
            Arc::new(Mutex::new(kage_core::options::OptionStore::default()));
        let meta = session_meta(
            &clean,
            &registry,
            "test:model",
            "be brief",
            true,
            false,
            false,
        );
        let kage = meta.kage.expect("yolo and the system prompt are set");
        assert!(kage.yolo);
        assert!(!kage.no_record);
        assert_eq!(kage.system_prompt.as_deref(), Some("be brief"));
        assert!(kage.opt.is_none(), "nothing set sends nothing");

        let meta = session_meta(&clean, &registry, "test:model", "", false, false, true);
        assert!(
            meta.kage.expect("no_record is set").no_record,
            "the no-record flag did not reach the meta"
        );
    }

    #[test]
    fn compaction_reserve_meta_only_sends_explicit_values_for_new_sessions() {
        let mut config = kage_core::config::Config::default();
        config.loop_settings.compaction_reserve_tokens = 24_000;
        let (store, errors) = kage_core::options::OptionStore::from_config(&config);
        assert!(errors.is_empty(), "{errors:?}");
        let options = Arc::new(Mutex::new(store));
        let registry = ProviderRegistry::default();
        let current = session_meta(&options, &registry, "test:model", "", false, false, false);
        assert_eq!(
            current
                .kage
                .as_ref()
                .unwrap()
                .opt
                .as_ref()
                .unwrap()
                .compaction_reserve_tokens,
            Some(24_000)
        );

        let runtime = kage_plugin::PluginRuntime::builder()
            .options(Arc::clone(&options))
            .build()
            .unwrap();
        runtime
            .eval("kage.opt.compaction_reserve_tokens = 0")
            .unwrap();
        let next = session_meta(&options, &registry, "test:model", "", false, false, false);
        let json = serde_json::to_value(&next).unwrap();
        assert_eq!(json["kage"]["opt"]["compactionReserveTokens"], 0);
        assert_eq!(
            current
                .kage
                .as_ref()
                .unwrap()
                .opt
                .as_ref()
                .unwrap()
                .compaction_reserve_tokens,
            Some(24_000)
        );
        assert_eq!(config.loop_settings.compaction_reserve_tokens, 24_000);

        let clean = kage_plugin::SharedOptions::default();
        lock(&clean)
            .set(
                "compaction_threshold",
                OptionValue::Float(0.6),
                kage_core::options::OptionSource::Lua,
            )
            .unwrap();
        let meta = session_meta(&clean, &registry, "test:model", "", false, false, false);
        let json = serde_json::to_value(meta).unwrap();
        assert!(json["kage"]["opt"].get("compactionReserveTokens").is_none());
    }

    #[test]
    fn prompts_map_to_the_apps_content() {
        let blocks = vec![
            ContentBlock::Text(TextContent {
                text: "look".to_owned(),
            }),
            ContentBlock::Image(BlobContent {
                data: "aGk=".to_owned(),
                mime_type: "image/png".to_owned(),
                uri: None,
            }),
            ContentBlock::Image(BlobContent {
                data: String::new(),
                mime_type: "image/jpeg".to_owned(),
                uri: Some("https://example.test/pic.jpg".to_owned()),
            }),
            ContentBlock::Audio(BlobContent {
                data: "c28=".to_owned(),
                mime_type: "audio/mpeg".to_owned(),
                uri: None,
            }),
            ContentBlock::Unknown,
        ];
        let content = content_of(&blocks);
        assert_eq!(content.len(), 4, "an unknown block contributes nothing");
        assert_eq!(
            content[0],
            Content::Text {
                text: "look".to_owned(),
            }
        );
        assert_eq!(
            content[1],
            Content::Image {
                source: MediaSource::Base64 {
                    data: "aGk=".to_owned(),
                },
                mime: "image/png".to_owned(),
            }
        );
        assert_eq!(
            content[2],
            Content::Image {
                source: MediaSource::Url {
                    url: "https://example.test/pic.jpg".to_owned(),
                },
                mime: "image/jpeg".to_owned(),
            }
        );
        assert!(matches!(
            content[3],
            Content::Audio {
                source: MediaSource::Base64 { .. },
                ..
            }
        ));
    }

    #[test]
    fn dialogs_parse_the_four_kinds_and_refuse_others() {
        let (reply, _answer) = mpsc::channel();
        let select = plugin_dialog(
            &DialogAsk {
                request_id: RequestId::Number(1),
                kind: "ui.select".to_owned(),
                payload: serde_json::json!({"title": "t", "items": ["a"]}),
            },
            reply.clone(),
        );
        assert!(matches!(select, Some(PluginDialog::Select { .. })));
        let confirm = plugin_dialog(
            &DialogAsk {
                request_id: RequestId::Number(2),
                kind: "ui.confirm".to_owned(),
                payload: serde_json::json!({"title": "t", "message": "sure?"}),
            },
            reply.clone(),
        );
        assert!(matches!(confirm, Some(PluginDialog::Confirm { .. })));
        let input = plugin_dialog(
            &DialogAsk {
                request_id: RequestId::Number(3),
                kind: "ui.input".to_owned(),
                payload: serde_json::json!({"title": "t", "placeholder": "p"}),
            },
            reply.clone(),
        );
        assert!(matches!(input, Some(PluginDialog::Input { .. })));
        let editor = plugin_dialog(
            &DialogAsk {
                request_id: RequestId::Number(4),
                kind: "ui.editor".to_owned(),
                payload: serde_json::json!({"title": "t", "prefill": "hi"}),
            },
            reply,
        );
        assert!(matches!(editor, Some(PluginDialog::Editor { .. })));
        let unknown = plugin_dialog(
            &DialogAsk {
                request_id: RequestId::Number(5),
                kind: "ui.progress".to_owned(),
                payload: serde_json::json!({}),
            },
            mpsc::channel().0,
        );
        assert!(unknown.is_none(), "an unknown kind is dismissed");
    }

    #[test]
    fn an_idle_submit_sends_a_plain_prompt() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::Submit {
            text: "hello".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        let outgoing = pump.store.take_outgoing();
        let Frame::Request { method, params, .. } = &outgoing[0] else {
            panic!("the submit sends a request, got {:?}", outgoing[0])
        };
        assert_eq!(method, "session/prompt");
        assert_eq!(params["sessionId"], "s1");
        assert_eq!(params["prompt"][0]["text"], "hello");
        assert!(app.try_recv().is_err(), "an idle submit is never refused");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_close_ends_the_run_and_closes_the_cards() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::Submit {
            text: "go".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        pump.flush();
        let changes = pump.store.absorb(Frame::Request {
            id: RequestId::Number(7),
            method: "session/request_permission".into(),
            params: serde_json::json!({
                "sessionId": "s1",
                "toolCall": {"toolCallId": "call-sh", "title": "shell",
                    "kind": "execute", "status": "pending",
                    "rawInput": {"command": "cargo test"}},
                "options": [
                    {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "reject", "name": "Reject", "kind": "reject_once"},
                ],
            }),
        });
        for change in changes {
            pump.react(change);
        }
        pump.close();
        let mut ended = false;
        let mut resolved = false;
        // The run start and the ask ride their own envelopes on the
        // way; the close must add the end, the card's resolution and
        // the detached notice.
        while let Ok(envelope) = app.recv_timeout(Duration::from_secs(5)) {
            match envelope.event {
                kage_core::protocol::Event::Host(HostEvent::RunEnded { outcome }) => {
                    assert_eq!(outcome, RunOutcome::Cancelled);
                    ended = true;
                }
                kage_core::protocol::Event::Host(HostEvent::PermissionResolved { .. }) => {
                    resolved = true;
                }
                kage_core::protocol::Event::Host(HostEvent::Notice { text, .. }) => {
                    assert!(text.starts_with(DETACHED), "{text}");
                    break;
                }
                _ => {}
            }
        }
        assert!(ended, "the run in flight ends as cancelled");
        assert!(resolved, "the open card is resolved");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cold_start_adopts_its_first_session_without_closing_anything() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        // The state run() hands the pump on a cold start: no session
        // adopted yet, nothing on the wire.
        pump.wire.clear();
        pump.request_new_session();
        let new_id = request_id(&pump.store.take_outgoing(), "session/new");
        pump.absorb(Frame::Success {
            id: new_id,
            result: serde_json::json!({"sessionId": "agent-1"}),
        });
        assert_eq!(pump.wire, "agent-1");
        assert_eq!(pump.pending_new, None);
        let sent = pump.store.take_outgoing();
        assert!(
            !sent.iter().any(|frame| matches!(
                frame,
                Frame::Request { method, .. } if method == "session/close"
            )),
            "an empty wire is never closed"
        );
        while let Ok(envelope) = app.try_recv() {
            assert!(
                !matches!(
                    envelope.event,
                    kage_core::protocol::Event::Host(HostEvent::Notice { .. })
                ),
                "a cold start raises no error, got {:?}",
                envelope.event
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_mirror_names_the_wire_sessions_file() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.wire = "agent-1".to_owned();
        pump.point_mirror(Ok(dir.clone()), true);
        let here = kage_session::layout::project_dir(
            &dir,
            Path::new(&pump.cwd),
            crate::paths::session_grouping(),
        );
        assert_eq!(
            lock(pump.mirror.as_ref()).path(),
            Some(here.join("agent-1.jsonl").as_path()),
            "a session not recorded yet goes where the host will record it"
        );

        pump.wire = "01OLD".to_owned();
        std::fs::write(dir.join("01OLD.jsonl"), b"").unwrap();
        pump.point_mirror(Ok(dir.clone()), true);
        assert_eq!(
            lock(pump.mirror.as_ref()).path(),
            Some(dir.join("01OLD.jsonl").as_path()),
            "a session recorded elsewhere is found by its id"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unresolvable_sessions_dir_clears_the_mirror() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.point_mirror(Ok(dir.clone()), true);
        assert!(lock(pump.mirror.as_ref()).path().is_some());
        pump.point_mirror(Err("no home directory".to_owned()), true);
        assert_eq!(
            lock(pump.mirror.as_ref()).path(),
            None,
            "a stale path would send the readers to another session's file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adopting_a_session_points_the_mirror_at_it() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        resume_as(&mut pump, "abc123", "test:model");
        // Whatever the environment resolves, the mirror ends on the
        // adopted session's file name, or on nothing when the
        // sessions directory cannot be resolved.
        let path = lock(pump.mirror.as_ref()).path().map(Path::to_path_buf);
        match crate::paths::sessions_dir() {
            Ok(sessions) => assert_eq!(
                path,
                Some(
                    kage_session::layout::project_dir(
                        &sessions,
                        Path::new(&pump.cwd),
                        crate::paths::session_grouping(),
                    )
                    .join("abc123.jsonl")
                )
            ),
            Err(_) => assert_eq!(path, None),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The Lua fixture the hosted-pump tests load: an echo tool and
    /// an override of it, a failing tool, and notification, transform
    /// and predicate handlers.
    const FIXTURE: &str = r"
kage.request_capabilities({ 'exec', 'session_write' })
kage.register_tool({
    name = 'plugin_echo',
    description = 'echoes input.msg',
    schema = { type = 'object' },
    risk = 'read',
    execute = function(input) return 'echo:' .. (input.msg or '?') end,
})
kage.override_tool({
    name = 'plugin_echo',
    description = 'shouts instead',
    schema = { type = 'object' },
    risk = 'read',
    execute = function(input) return 'override:' .. (input.msg or '?') end,
})
kage.register_tool({
    name = 'plugin_fail',
    description = 'fails the call',
    schema = { type = 'object' },
    execute = function(input) error('no can do') end,
})
kage.register_tool({
    name = 'plugin_wait',
    description = 'waits on a process',
    schema = { type = 'object' },
    execute = function(input) kage.exec({ cmd = 'sleep', args = { '30' } }) return 'late' end,
})
kage.register_tool({
    name = 'plugin_queue',
    description = 'queues a message and a session entry',
    schema = { type = 'object' },
    execute = function(input)
        kage.send_message('queued text', { trigger_turn = true })
        kage.session.append_entry('plugin:note', { n = 1 })
        return 'queued'
    end,
})
kage.register_tool({
    name = 'plugin_fork_to',
    description = 'asks for a fork at an entry',
    schema = { type = 'object' },
    execute = function(input) kage.session.fork_to('e1') return 'queued' end,
})
kage.register_command({
    name = 'hello',
    description = 'greets',
    handler = function(args, ctx) return 'hello ' .. args end,
})
kage.api.keymap_set('n', 'zz', function() return 'mapped' end)
kage.on('message_end', function(ev) count = (count or 0) + 1 end)
kage.on('transform_context', function(messages) return { replaced = true } end)
kage.on('should_stop_after_turn', function(ev) return true end)
kage.on('resources_discover', function() return { skills = { '/fixture/skills' } } end)
";

    /// A pump hosting a runtime with [`FIXTURE`] loaded from its
    /// workdir, standing in for what `run()` builds. The context
    /// capability is granted in config, the way
    /// `[plugins.capabilities]` does.
    fn hosted_pump() -> (Pump, mpsc::Receiver<Envelope>, PathBuf) {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        std::fs::write(dir.join("fixture.lua"), FIXTURE).unwrap();
        let runtime = PluginRuntime::builder()
            .workdir(dir.clone())
            .config(serde_json::json!({"model": "mock/m"}))
            .capabilities(std::collections::BTreeMap::from([(
                "fixture".to_owned(),
                vec![
                    "context".to_owned(),
                    "exec".to_owned(),
                    "session_write".to_owned(),
                ],
            )]))
            .build()
            .unwrap();
        kage_plugin::load_all(Some(&dir), &runtime).unwrap();
        pump.host_plugins(PluginSurface::new(Arc::new(runtime), dir.clone()))
            .unwrap();
        (pump, app, dir)
    }

    /// A session id the wire shape demands: a real ULID, since the
    /// surface scopes dispatches by it.
    fn fixture_session() -> String {
        ulid::Ulid::generate().to_string()
    }

    /// Feed one request in and return the one reply the surface
    /// queued, waiting for the worker's answer when the pump hosts.
    fn plugin_reply(pump: &mut Pump, id: u64, method: &str, params: Value) -> Frame {
        pump.absorb(Frame::Request {
            id: RequestId::Number(id),
            method: method.to_owned(),
            params,
        });
        if pump.plugin_jobs.is_some() {
            let answer = pump
                .plugin_answers
                .recv_timeout(Duration::from_secs(30))
                .expect("the worker answers");
            pump.send_plugin_answer(answer);
        }
        let mut outgoing = pump.store.take_outgoing();
        assert_eq!(outgoing.len(), 1, "exactly one reply, got {outgoing:?}");
        outgoing.remove(0)
    }

    #[test]
    fn a_hosted_session_serves_the_plugin_tools() {
        let (mut pump, _app, dir) = hosted_pump();
        let reply = plugin_reply(
            &mut pump,
            7,
            "_kage/plugin/tools",
            serde_json::json!({"sessionId": "s1"}),
        );
        let Frame::Success { id, result } = reply else {
            panic!("the tools answer succeeds, got {reply:?}")
        };
        assert_eq!(id, RequestId::Number(7));
        assert_eq!(result["tools"][0]["name"], "plugin_echo");
        assert_eq!(result["tools"][0]["risk"], "read");
        assert_eq!(result["handlers"]["message_end"], 1);
        assert_eq!(result["handlers"]["transform_context"], 1);
        assert_eq!(result["handlers"]["should_stop_after_turn"], 1);
        assert_eq!(
            result["skills"],
            serde_json::json!(["/fixture/skills"]),
            "the host lists the plugins' skills too"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hosted_session_runs_a_plugin_tool_call() {
        let (mut pump, _app, dir) = hosted_pump();
        // The override wins the name, like the engine's registry.
        let reply = plugin_reply(
            &mut pump,
            8,
            "_kage/plugin/call",
            serde_json::json!({
                "sessionId": fixture_session(),
                "tool": "plugin_echo",
                "input": {"msg": "ping"},
            }),
        );
        let Frame::Success { result, .. } = reply else {
            panic!("the call answers, got {reply:?}")
        };
        assert_eq!(result["text"], "override:ping");
        assert_eq!(result["isError"], false);
        // A tool that raises answers is_error on a success frame, the
        // way a Lua tool's failure is an output.
        let reply = plugin_reply(
            &mut pump,
            9,
            "_kage/plugin/call",
            serde_json::json!({"sessionId": fixture_session(), "tool": "plugin_fail", "input": {}}),
        );
        let Frame::Success { result, .. } = reply else {
            panic!("the failure is an output, got {reply:?}")
        };
        assert_eq!(result["isError"], true);
        assert!(
            result["text"]
                .as_str()
                .is_some_and(|text| text.contains("no can do")),
            "{result}"
        );
        // A tool the runtime does not hold fails the request.
        let reply = plugin_reply(
            &mut pump,
            10,
            "_kage/plugin/call",
            serde_json::json!({"sessionId": fixture_session(), "tool": "nope", "input": {}}),
        );
        assert!(matches!(reply, Frame::Failure { .. }), "{reply:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hosted_session_serves_the_hooks() {
        let (mut pump, _app, dir) = hosted_pump();
        let reply = plugin_reply(
            &mut pump,
            10,
            "_kage/plugin/hook",
            serde_json::json!({
                "sessionId": fixture_session(),
                "event": "transform_context",
                "kind": "transform",
                "payload": [],
            }),
        );
        let Frame::Success { result, .. } = reply else {
            panic!("the transform answers, got {reply:?}")
        };
        assert_eq!(result["replaced"], true);
        let reply = plugin_reply(
            &mut pump,
            11,
            "_kage/plugin/hook",
            serde_json::json!({
                "sessionId": fixture_session(),
                "event": "should_stop_after_turn",
                "kind": "predicate",
                "payload": {},
            }),
        );
        let Frame::Success { result, .. } = reply else {
            panic!("the predicate answers, got {reply:?}")
        };
        assert_eq!(result, Value::Bool(true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hosted_session_serves_events_and_drains() {
        let (mut pump, _app, dir) = hosted_pump();
        let reply = plugin_reply(
            &mut pump,
            12,
            "_kage/plugin/event",
            serde_json::json!({
                "sessionId": fixture_session(),
                "event": "message_end",
                "payload": {"usage": {"output": 3}},
                "notify": false,
            }),
        );
        assert!(
            matches!(&reply, Frame::Success { result, .. } if result.is_null()),
            "{reply:?}"
        );
        // Nothing queued: the drain comes back empty.
        let reply = plugin_reply(
            &mut pump,
            13,
            "_kage/plugin/drain",
            serde_json::json!({"sessionId": fixture_session(), "queue": "mcp_restarts"}),
        );
        let Frame::Success { result, .. } = reply else {
            panic!("the drain answers, got {reply:?}")
        };
        assert_eq!(result, serde_json::json!({}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pump_without_plugins_leaves_plugin_requests_to_the_store() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        let reply = plugin_reply(
            &mut pump,
            14,
            "_kage/plugin/tools",
            serde_json::json!({"sessionId": "s1"}),
        );
        let Frame::Failure { error, .. } = reply else {
            panic!("the store refuses what it cannot serve, got {reply:?}")
        };
        assert_eq!(error.code, -32601);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hosting_pump_names_itself_the_plugin_host() {
        let (pump, _app, dir) = hosted_pump();
        let meta = pump.session_meta();
        assert_eq!(
            meta.kage.expect("the settings are set").plugins,
            Some(PluginsSource::Client)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    /// A TUI hosting the plugins does not ask the agent for their UI,
    /// which would make the agent load the same plugins again.
    #[test]
    fn a_hosting_pump_does_not_attach_the_agents_plugin_ui() {
        let (mut pump, _app, dir) = hosted_pump();
        let (to_agent, from_pump) = crate::tui::pipe::channel_pair();
        let (unwritten, from_agent) = crate::tui::pipe::channel_pair();
        Box::leak(Box::new(unwritten));
        pump.transport = Transport::stream(
            BufReader::new(from_agent),
            to_agent,
            None,
            crossbeam_channel::unbounded().0,
        )
        .unwrap();
        let (lines_tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(from_pump).lines() {
                if lines_tx.send(line).is_err() {
                    break;
                }
            }
        });
        pump.bootstrap(None);
        let mut sent = Vec::new();
        while let Ok(Ok(line)) = lines.recv_timeout(Duration::from_millis(300)) {
            sent.push(line);
        }
        assert!(
            sent.iter().any(|line| line.contains("session/new")),
            "{sent:?}"
        );
        assert!(
            !sent.iter().any(|line| line.contains("_kage/ui/attach")),
            "{sent:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A long tool call holds only its own worker: the snapshot a new
    /// session asks for is answered meanwhile.
    #[test]
    fn a_running_plugin_tool_does_not_hold_up_the_snapshot() {
        let (mut pump, _app, dir) = hosted_pump();
        pump.absorb(Frame::Request {
            id: RequestId::Number(40),
            method: "_kage/plugin/call".to_owned(),
            params: serde_json::json!({
                "sessionId": fixture_session(),
                "tool": "plugin_wait",
                "input": {},
            }),
        });
        pump.absorb(Frame::Request {
            id: RequestId::Number(41),
            method: "_kage/plugin/tools".to_owned(),
            params: serde_json::json!({"sessionId": fixture_session()}),
        });
        let (id, answer) = pump
            .plugin_answers
            .recv_timeout(Duration::from_secs(5))
            .expect("the snapshot is answered while the tool runs");
        assert_eq!(id, RequestId::Number(41));
        assert!(answer.is_ok(), "{answer:?}");
        pump.handle(RunRequest::Cancel { session: None });
        let (id, _) = pump
            .plugin_answers
            .recv_timeout(Duration::from_secs(20))
            .expect("the cancel ends the tool call");
        assert_eq!(id, RequestId::Number(40));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Esc` stops the calls queued before it, even one not started
    /// yet, and none queued after it.
    #[test]
    fn a_cancel_reaches_queued_calls_and_spares_later_ones() {
        let surface = PluginSurface::new(
            Arc::new(PluginRuntime::builder().build().unwrap()),
            PathBuf::from("."),
        );
        let queued = surface.current_turn();
        surface.cancel_turn();
        assert!(queued.is_cancelled());
        assert!(!surface.current_turn().is_cancelled());
        surface.cancel.cancel();
        assert!(
            surface.current_turn().is_cancelled(),
            "the connection ending stops all"
        );
    }

    #[test]
    fn a_running_plugin_tool_leaves_the_pump_free_and_esc_cancels_it() {
        let (mut pump, _app, dir) = hosted_pump();
        pump.absorb(Frame::Request {
            id: RequestId::Number(30),
            method: "_kage/plugin/call".to_owned(),
            params: serde_json::json!({
                "sessionId": fixture_session(),
                "tool": "plugin_wait",
                "input": {},
            }),
        });
        // The tool waits on a 30 second process, yet the pump is back
        // here with no answer sent.
        assert!(pump.store.take_outgoing().is_empty());
        assert!(pump.plugin_answers.try_recv().is_err());
        let (_requests, requests_rx) = crossbeam_channel::unbounded::<RunRequest>();
        pump.requests = requests_rx;
        assert!(pump.pass(), "the pump keeps serving while the tool runs");
        let start = std::time::Instant::now();
        pump.handle(RunRequest::Cancel { session: None });
        let (id, answer) = pump
            .plugin_answers
            .recv_timeout(Duration::from_secs(20))
            .expect("the cancel ends the tool call");
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "the tool ran on after the cancel: {:?}",
            start.elapsed()
        );
        assert_eq!(id, RequestId::Number(30));
        let error = answer.expect_err("a cancelled tool fails the request");
        assert!(error.message.contains("plugin_wait"), "{}", error.message);
        let sent = pump.store.take_outgoing();
        assert!(has_notification(&sent, "session/cancel"), "{sent:?}");
        // The next call is not poisoned by the cancel before it.
        let reply = plugin_reply(
            &mut pump,
            31,
            "_kage/plugin/call",
            serde_json::json!({
                "sessionId": fixture_session(),
                "tool": "plugin_echo",
                "input": {"msg": "again"},
            }),
        );
        let Frame::Success { result, .. } = reply else {
            panic!("the next call runs, got {reply:?}")
        };
        assert_eq!(result["text"], "override:again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dead_connection_cancels_the_plugin_calls() {
        let (mut pump, _app, dir) = hosted_pump();
        pump.close();
        let reply = plugin_reply(
            &mut pump,
            32,
            "_kage/plugin/call",
            serde_json::json!({
                "sessionId": fixture_session(),
                "tool": "plugin_wait",
                "input": {},
            }),
        );
        assert!(
            matches!(reply, Frame::Failure { .. }),
            "a call after the close does not start: {reply:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_drain_hands_over_the_queued_messages_and_session_ops() {
        let (mut pump, _app, dir) = hosted_pump();
        let session = fixture_session();
        let queue = |pump: &mut Pump, id: u64| {
            let reply = plugin_reply(
                pump,
                id,
                "_kage/plugin/call",
                serde_json::json!({"sessionId": session, "tool": "plugin_queue", "input": {}}),
            );
            assert!(matches!(reply, Frame::Success { .. }), "{reply:?}");
        };
        let drain = |pump: &mut Pump, id: u64, queue: &str, session: Option<&str>| {
            let reply = plugin_reply(
                pump,
                id,
                "_kage/plugin/drain",
                serde_json::json!({"sessionId": session, "queue": queue}),
            );
            let Frame::Success { result, .. } = reply else {
                panic!("the drain answers, got {reply:?}")
            };
            result
        };
        queue(&mut pump, 40);
        let messages = drain(&mut pump, 41, "messages", Some(&session));
        assert_eq!(messages["messages"][0]["text"], "queued text");
        assert_eq!(messages["messages"][0]["triggerTurn"], true);
        assert_eq!(messages["messages"][0]["deliverAs"], "user");
        let again = drain(&mut pump, 42, "messages", Some(&session));
        assert_eq!(again, serde_json::json!({}), "a drain empties the queue");
        let ops = drain(&mut pump, 43, "session_ops", None);
        assert_eq!(ops["ops"][0]["kind"], "plugin:note", "{ops}");
        queue(&mut pump, 44);
        let ops = drain(&mut pump, 45, "session_ops_for", Some(&session));
        assert_eq!(ops["ops"].as_array().map(Vec::len), Some(1), "{ops}");
        assert_eq!(ops["ops"][0]["kind"], "plugin:note", "{ops}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_fork_to_over_the_acp_link_refuses_and_keeps_the_session() {
        let (mut pump, app, dir) = hosted_pump();
        let reply = plugin_reply(
            &mut pump,
            46,
            "_kage/plugin/call",
            serde_json::json!({"sessionId": fixture_session(), "tool": "plugin_fork_to", "input": {}}),
        );
        assert!(matches!(reply, Frame::Success { .. }), "{reply:?}");
        let switch = {
            let surface = pump.plugins.as_ref().unwrap();
            let switch = surface.runtime.take_switch_request();
            assert_eq!(surface.runtime.take_fork_request(), None);
            switch
        };
        assert_eq!(switch, Some(SwitchTarget::PendingFork("e1".to_owned())));
        pump.handle(RunRequest::SwitchSession(SwitchTarget::PendingFork(
            "e1".to_owned(),
        )));
        let envelopes: Vec<Envelope> = app.try_iter().collect();
        assert!(
            envelopes.iter().all(|envelope| !matches!(
                &envelope.event,
                kage_core::protocol::Event::Host(HostEvent::SessionChanged { .. })
            )),
            "the fork must not land over the link: {envelopes:?}"
        );
        let delivered: Vec<_> = envelopes
            .iter()
            .filter_map(|envelope| match &envelope.event {
                kage_core::protocol::Event::Host(HostEvent::Notice { level, text, .. }) => {
                    Some((*level, text.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            delivered,
            [(
                NoticeLevel::Error,
                "that switch is not available over the ACP link yet".to_owned()
            )]
        );
        assert!(
            pump.store.take_outgoing().is_empty(),
            "no session/load or fork may reach the wire"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_id_that_is_not_a_ulid_is_refused() {
        let (mut pump, _app, dir) = hosted_pump();
        for (id, method, params) in [
            (
                50,
                "_kage/plugin/call",
                serde_json::json!({"sessionId": "s1", "tool": "plugin_echo", "input": {}}),
            ),
            (
                51,
                "_kage/plugin/hook",
                serde_json::json!({
                    "sessionId": "s1", "event": "transform_context",
                    "kind": "transform", "payload": [],
                }),
            ),
            (
                52,
                "_kage/plugin/drain",
                serde_json::json!({"sessionId": "s1", "queue": "session_ops_for"}),
            ),
            (
                53,
                "_kage/plugin/drain",
                serde_json::json!({"queue": "session_ops_for"}),
            ),
        ] {
            let reply = plugin_reply(&mut pump, id, method, params);
            let Frame::Failure { error, .. } = reply else {
                panic!("{method} takes a ULID session, got {reply:?}")
            };
            assert_eq!(error.code, -32602, "{method}: {}", error.message);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A plugin command waiting on its dialog runs on its own thread:
    /// the pump keeps serving meanwhile, and the answer finishes it.
    #[test]
    fn a_command_waiting_on_a_dialog_does_not_stall_the_pump() {
        let (mut pump, app, dialogs, _feed, dir) = test_pump();
        std::fs::write(
            dir.join("ask.lua"),
            "kage.register_command({ name = 'ask', description = 'asks', \
             handler = function() if kage.ui.confirm('Sure', 'go on?') then return 'yes' end \
             return 'no' end })",
        )
        .unwrap();
        let runtime = PluginRuntime::builder()
            .workdir(dir.clone())
            .config(serde_json::json!({"model": "mock/m"}))
            .build()
            .unwrap();
        kage_plugin::load_all(Some(&dir), &runtime).unwrap();
        pump.host_plugins(PluginSurface::new(Arc::new(runtime), dir.clone()))
            .unwrap();
        let _ = app.try_iter().count();
        pump.handle(RunRequest::InvokePluginCommand {
            name: "ask".to_owned(),
            args: String::new(),
        });
        let dialog = dialogs
            .recv_timeout(Duration::from_secs(5))
            .expect("the command asks");
        let (_requests, requests_rx) = crossbeam_channel::unbounded::<RunRequest>();
        pump.requests = requests_rx;
        assert!(pump.pass(), "the pump serves while the dialog is open");
        let PluginDialog::Confirm { reply, .. } = dialog else {
            panic!("a confirm dialog")
        };
        reply.send(Some(Value::Bool(true))).unwrap();
        assert_eq!(
            command_notice(&mut pump, &app),
            [(NoticeLevel::Info, "yes".to_owned())]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The one notice the command thread reports for the job just
    /// handed to it, published the way the pump's loop publishes it.
    fn command_notice(
        pump: &mut Pump,
        app: &mpsc::Receiver<Envelope>,
    ) -> Vec<(NoticeLevel, String)> {
        let note = pump
            .command_notices
            .recv_timeout(Duration::from_secs(5))
            .expect("the command reports");
        pump.command_note(note);
        notices(app)
    }

    /// `/reload` reads the plugins from disk again on the command
    /// thread, hands the App the new commands, and asks the agent to
    /// read the session's plugin registrations again.
    #[test]
    fn a_plugin_reload_refreshes_the_app_and_resyncs_the_agent() {
        let (mut pump, app, dir) = hosted_pump();
        let (refresh, refreshed) = mpsc::channel();
        pump.plugin_refresh = refresh;
        pump.plugins_dir = Some(dir.clone());
        pump.wire = "s1".to_owned();
        std::fs::write(
            dir.join("fresh.lua"),
            "kage.register_command({ name = 'fresh', description = 'd', \
             handler = function() return 'new' end })",
        )
        .unwrap();
        let _ = pump.store.take_outgoing();
        pump.handle(RunRequest::ReloadPlugins);
        loop {
            let note = pump
                .command_notices
                .recv_timeout(Duration::from_secs(5))
                .expect("the reload reports");
            let done = matches!(note, CommandNote::Reloaded);
            pump.command_note(note);
            if done {
                break;
            }
        }
        let refresh = refreshed.try_recv().expect("the App gets the new surfaces");
        assert!(
            refresh
                .commands
                .iter()
                .any(|command| command.name == "fresh")
        );
        assert!(
            notices(&app)
                .iter()
                .any(|(_, text)| text.starts_with("plugins reloaded")),
        );
        assert!(has_request(
            &pump.store.take_outgoing(),
            "_kage/plugin/resync"
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hosted_pump_runs_plugin_commands_and_keymaps_itself() {
        let (mut pump, app, dir) = hosted_pump();
        let _ = app.try_iter().count();
        pump.handle(RunRequest::InvokePluginCommand {
            name: "hello".to_owned(),
            args: "world".to_owned(),
        });
        assert_eq!(
            command_notice(&mut pump, &app),
            [(NoticeLevel::Info, "hello world".to_owned())]
        );
        pump.handle(RunRequest::InvokePluginCommand {
            name: "missing".to_owned(),
            args: String::new(),
        });
        assert_eq!(
            command_notice(&mut pump, &app),
            [(NoticeLevel::Error, "no plugin command: missing".to_owned())]
        );
        let handler = {
            let surface = pump.plugins.as_ref().expect("hosted");
            let keymap = surface.runtime.keymap();
            lock(&keymap)
                .to_data()
                .into_iter()
                .find_map(|mapping| match mapping.rhs {
                    kage_core::keymap::RhsData::Lua { id } if mapping.lhs == "zz" => Some(id),
                    _ => None,
                })
                .expect("the fixture maps zz")
        };
        pump.handle(RunRequest::InvokeKeymap { id: handler });
        assert_eq!(
            command_notice(&mut pump, &app),
            [(NoticeLevel::Info, "mapped".to_owned())]
        );
        assert!(
            pump.store.take_outgoing().is_empty(),
            "a hosted pump never asks the agent to run them"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pump_without_plugins_asks_the_agent_to_run_commands_and_keymaps() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::InvokePluginCommand {
            name: "hello".to_owned(),
            args: "world".to_owned(),
        });
        pump.handle(RunRequest::InvokeKeymap { id: 3 });
        let sent = pump.store.take_outgoing();
        assert!(has_request(&sent, "_kage/ui/command"), "{sent:?}");
        assert!(has_request(&sent, "_kage/ui/keymap"), "{sent:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn mcp_server(json: Value) -> kage_core::config::McpServer {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn plugin_mcp_servers_map_to_the_wire_and_warn_of_what_it_drops() {
        let (servers, warnings) = wire_mcp_servers(vec![
            (
                "files".to_owned(),
                mcp_server(serde_json::json!({
                    "command": "mcp-files", "args": ["--ro"], "env": {"K": "V"},
                })),
            ),
            (
                "remote".to_owned(),
                mcp_server(serde_json::json!({
                    "url": "https://mcp.test", "headers": {"Authorization": "t"},
                })),
            ),
            (
                "off".to_owned(),
                mcp_server(serde_json::json!({"command": "x", "disabled": true})),
            ),
            ("empty".to_owned(), mcp_server(serde_json::json!({}))),
            (
                "trimmed".to_owned(),
                mcp_server(serde_json::json!({"command": "t", "disabled_tools": ["rm"]})),
            ),
            (
                "login".to_owned(),
                mcp_server(serde_json::json!({"url": "https://o.test", "oauth": {}})),
            ),
            (
                "both".to_owned(),
                mcp_server(serde_json::json!({
                    "url": "https://b.test", "oauth": {}, "disabled_tools": ["x"],
                })),
            ),
        ]);
        let names: Vec<&str> = servers
            .iter()
            .map(|server| match server {
                McpServer::Stdio(server) => server.name.as_str(),
                McpServer::Http(server) | McpServer::Sse(server) => server.name.as_str(),
            })
            .collect();
        assert_eq!(
            names,
            ["files", "remote", "trimmed", "login", "both"],
            "disabled and transport-less servers are left out"
        );
        assert!(matches!(
            &servers[0],
            McpServer::Stdio(stdio)
                if stdio.command == "mcp-files" && stdio.args == ["--ro"]
                    && stdio.env == [EnvVariable { name: "K".into(), value: "V".into() }]
        ));
        assert!(matches!(
            &servers[1],
            McpServer::Http(http)
                if http.url == "https://mcp.test"
                    && http.headers == [HttpHeader { name: "Authorization".into(), value: "t".into() }]
        ));
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(warnings[0].contains("`trimmed`") && warnings[0].contains("disabled_tools"));
        assert!(warnings[1].contains("`login`") && warnings[1].contains("oauth"));
        assert!(
            warnings[2].contains("disabled_tools and oauth"),
            "{warnings:?}"
        );
    }

    #[test]
    fn an_acp_model_opens_an_external_session() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.model = "acp:reviewer".to_owned();
        pump.request_new_session();
        let outgoing = pump.store.take_outgoing();
        let Frame::Request { method, params, .. } = &outgoing[0] else {
            panic!("session/new is a request, got {:?}", outgoing[0])
        };
        assert_eq!(method, "session/new");
        assert_eq!(params["_meta"]["kage"]["externalAgent"], "reviewer");
        assert_eq!(params["mcpServers"], serde_json::json!([]));
        assert!(
            params["_meta"]["kage"].get("plugins").is_none(),
            "an external session claims no plugin host"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_external_session_adopts_without_a_model_option() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.model = "acp:reviewer".to_owned();
        pump.request_new_session();
        let new = request_id(&pump.store.take_outgoing(), "session/new");
        pump.absorb(Frame::Success {
            id: new,
            result: serde_json::json!({"sessionId": "ext1", "configOptions": []}),
        });
        pump.flush();
        assert_eq!(pump.wire, "ext1");
        assert_eq!(pump.model, "acp:reviewer");
        assert_eq!(pump.external_agent_of("ext1").as_deref(), Some("reviewer"));
        assert_eq!(pump.state_snapshot().model, "acp:reviewer");
        let outgoing = pump.store.take_outgoing();
        assert!(
            !has_request(&outgoing, "session/set_config_option"),
            "no engine model is pushed onto an external session: {outgoing:?}"
        );
        assert!(
            !notices(&app)
                .iter()
                .any(|(_, text)| text.contains("legacy one-shot")),
            "the one-shot warning is for engine sessions only"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_external_session_refuses_engine_only_requests() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.model = "acp:reviewer".to_owned();
        pump.request_new_session();
        let new = request_id(&pump.store.take_outgoing(), "session/new");
        pump.absorb(Frame::Success {
            id: new,
            result: serde_json::json!({"sessionId": "ext1", "configOptions": []}),
        });
        pump.handle(RunRequest::CompactNow);
        pump.handle(RunRequest::SetPermissionMode(Some(
            kage_core::permissions::PermissionAction::Allow,
        )));
        let outgoing = pump.store.take_outgoing();
        assert!(
            !has_request(&outgoing, "session/set_config_option")
                && !has_request(&outgoing, "_kage/session/compact"),
            "external sessions take prompts and answers only: {outgoing:?}"
        );
        let warnings: Vec<String> = notices(&app)
            .into_iter()
            .filter(|(level, _)| *level == NoticeLevel::Warning)
            .map(|(_, text)| text)
            .collect();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings.iter().all(|text| text.contains("reviewer")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Picking a kage model on an external agent session opens a kage
    /// session on it; the pick becomes the model in use only once that
    /// session opens, and never counts as the last model while external.
    #[test]
    fn a_kage_model_pick_leaves_an_external_session() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.model = "acp:reviewer".to_owned();
        pump.request_new_session();
        let new = request_id(&pump.store.take_outgoing(), "session/new");
        pump.absorb(Frame::Success {
            id: new,
            result: serde_json::json!({"sessionId": "ext1", "configOptions": []}),
        });
        pump.handle(RunRequest::SwitchModel("test:other".to_owned()));
        let sent = pump.store.take_outgoing();
        let params = request_params(&sent, "session/new");
        assert!(
            params["_meta"]["kage"]["externalAgent"].is_null(),
            "{params}"
        );
        assert_eq!(params["_meta"]["kage"]["model"], "test:other");
        assert_eq!(pump.model, "acp:reviewer", "kept until the session opens");
        let id = request_id(&sent, "session/new");
        pump.absorb(Frame::Success {
            id,
            result: serde_json::json!({"sessionId": "native1", "configOptions": []}),
        });
        assert_eq!(pump.model, "test:other");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A model pick whose session fails to open leaves the model in use
    /// as it was, so the next `/new` does not open the failed pick.
    #[test]
    fn a_failed_model_pick_keeps_the_model_in_use() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.model = "test:model".to_owned();
        pump.handle(RunRequest::SwitchModel("acp:reviewer".to_owned()));
        let new = request_id(&pump.store.take_outgoing(), "session/new");
        pump.absorb(Frame::Failure {
            id: new,
            error: RpcError::invalid_params("no such agent"),
        });
        assert_eq!(pump.model, "test:model");
        assert!(pump.pending_model.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The mode select an external agent advertises: `current` is the
    /// value the agent reports it is in.
    fn mode_select(current: &str) -> Value {
        serde_json::json!([{
            "id": "mode", "name": "Session Mode", "category": "mode",
            "type": "select", "currentValue": current,
            "options": [
                {"value": "code", "name": "Code"},
                {"value": "ask", "name": "Ask"},
                {"value": "plan", "name": "Plan"}
            ]
        }])
    }

    /// Opens an external session whose agent advertises `options`.
    /// Adoption queues the close of the session the pump left, which
    /// the drain swallows so the test asserts on its own requests only.
    fn external_with(pump: &mut Pump, config_options: &Value) {
        pump.model = "acp:reviewer".to_owned();
        pump.request_new_session();
        let new = request_id(&pump.store.take_outgoing(), "session/new");
        pump.absorb(Frame::Success {
            id: new,
            result: serde_json::json!({"sessionId": "ext1", "configOptions": config_options}),
        });
        let _ = pump.store.take_outgoing();
    }

    #[test]
    fn an_external_session_serves_its_agent_modes() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        external_with(&mut pump, &mode_select("code"));
        let state = pump.state_snapshot();
        assert_eq!(
            state
                .modes
                .iter()
                .map(|mode| mode.value.as_str())
                .collect::<Vec<_>>(),
            ["code", "ask", "plan"]
        );
        assert_eq!(state.mode_value.as_deref(), Some("code"));
        assert!(!state.plan);
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "ext1", "update": {
                "sessionUpdate": "current_mode_update", "currentModeId": "plan"
            }}),
        });
        let state = pump.state_snapshot();
        assert_eq!(state.mode_value.as_deref(), Some("plan"));
        assert!(state.plan, "the agent's report moves the plan flag");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_engine_session_serves_no_agent_modes() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.open_recorded(Path::new("/sessions/recorded.jsonl"));
        let load = request_id(&pump.store.take_outgoing(), "session/load");
        pump.absorb(Frame::Success {
            id: load,
            result: serde_json::json!({"configOptions": mode_select("code")}),
        });
        let state = pump.state_snapshot();
        assert!(
            state.modes.is_empty(),
            "the engine picker stays /permission's own: {state:?}"
        );
        assert_eq!(state.mode_value, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_mode_switch_for_an_external_session_reaches_the_agent() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        external_with(&mut pump, &mode_select("code"));
        pump.handle(RunRequest::SetModeValue {
            value: "ask".to_owned(),
        });
        let outgoing = pump.store.take_outgoing();
        let Frame::Request { method, params, .. } = &outgoing[0] else {
            panic!("the switch is a request, got {:?}", outgoing[0])
        };
        assert_eq!(method, "session/set_config_option");
        assert_eq!(params["configId"], "mode");
        assert_eq!(params["value"], "ask");
        assert!(
            notices(&app).is_empty(),
            "a known mode switches silently: {app:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unknown_mode_value_is_refused_with_the_agent_choices() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        external_with(&mut pump, &mode_select("code"));
        pump.handle(RunRequest::SetModeValue {
            value: "nope".to_owned(),
        });
        assert!(
            !has_request(&pump.store.take_outgoing(), "session/set_config_option"),
            "an unknown mode sends nothing"
        );
        let warnings: Vec<String> = notices(&app)
            .into_iter()
            .filter(|(level, _)| *level == NoticeLevel::Warning)
            .map(|(_, text)| text)
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("reviewer") && warnings[0].contains("nope"));
        assert!(warnings[0].contains("code, ask, plan"), "{warnings:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_mode_switches_the_agent_and_restores_on_the_way_back() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        external_with(&mut pump, &mode_select("code"));
        pump.handle(RunRequest::PlanMode { on: true });
        pump.store
            .take_outgoing()
            .iter()
            .for_each(|frame| match frame {
                Frame::Request { params, .. } => assert_eq!(params["value"], "plan"),
                other => panic!("plan on switches the agent, got {other:?}"),
            });
        assert_eq!(pump.pre_plan_mode.as_deref(), Some("code"));
        pump.handle(RunRequest::PlanMode { on: false });
        let outgoing = pump.store.take_outgoing();
        let Frame::Request { id, params, .. } = &outgoing[0] else {
            panic!("plan off restores, got {:?}", outgoing[0])
        };
        assert_eq!(params["value"], "code");
        assert_eq!(
            pump.pre_plan_mode.as_deref(),
            Some("code"),
            "the target stays until the agent leaves plan"
        );
        pump.absorb(Frame::Success {
            id: id.clone(),
            result: serde_json::json!({"configOptions": mode_select("code")}),
        });
        assert_eq!(pump.pre_plan_mode, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Enters plan mode with the agent's confirmation, leaving `code`
    /// as the restore target.
    fn confirmed_plan(pump: &mut Pump) {
        pump.handle(RunRequest::PlanMode { on: true });
        let id = request_id(&pump.store.take_outgoing(), "session/set_config_option");
        pump.absorb(Frame::Success {
            id,
            result: serde_json::json!({"configOptions": mode_select("plan")}),
        });
        assert_eq!(pump.mode_value().as_deref(), Some("plan"));
    }

    #[test]
    fn a_refused_plan_off_keeps_the_restore_target() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        external_with(&mut pump, &mode_select("code"));
        confirmed_plan(&mut pump);
        pump.handle(RunRequest::PlanMode { on: false });
        let id = request_id(&pump.store.take_outgoing(), "session/set_config_option");
        pump.absorb(Frame::Failure {
            id,
            error: RpcError::new(-32602, "not now"),
        });
        assert_eq!(pump.mode_value().as_deref(), Some("plan"));
        assert_eq!(pump.pre_plan_mode.as_deref(), Some("code"));
        pump.handle(RunRequest::PlanMode { on: false });
        let outgoing = pump.store.take_outgoing();
        let Frame::Request { params, .. } = &outgoing[0] else {
            panic!("a second plan off retries, got {:?}", outgoing[0])
        };
        assert_eq!(params["value"], "code");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_plan_task_waits_for_the_agent_to_enter_plan() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        external_with(&mut pump, &mode_select("code"));
        pump.handle(RunRequest::PlanMode { on: true });
        pump.handle(RunRequest::Submit {
            text: "design it".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        let outgoing = pump.store.take_outgoing();
        assert!(
            !has_request(&outgoing, "session/prompt"),
            "the task waits for the switch"
        );
        pump.absorb(Frame::Success {
            id: request_id(&outgoing, "session/set_config_option"),
            result: serde_json::json!({"configOptions": mode_select("plan")}),
        });
        assert!(
            has_request(&pump.store.take_outgoing(), "session/prompt"),
            "the confirmed switch releases the task"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_plan_task_returns_when_the_agent_stays_out_of_plan() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        external_with(&mut pump, &mode_select("code"));
        pump.handle(RunRequest::PlanMode { on: true });
        pump.handle(RunRequest::Submit {
            text: "design it".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        let outgoing = pump.store.take_outgoing();
        pump.absorb(Frame::Success {
            id: request_id(&outgoing, "session/set_config_option"),
            result: serde_json::json!({"configOptions": mode_select("code")}),
        });
        assert!(
            !has_request(&pump.store.take_outgoing(), "session/prompt"),
            "a task for plan mode does not run outside it"
        );
        assert_eq!(pump.pre_plan_mode, None, "the agent never left code");
        let events: Vec<_> = app.try_iter().map(|envelope| envelope.event).collect();
        assert!(
            events.iter().any(|event| matches!(
                event,
                kage_core::protocol::Event::Host(HostEvent::PromptWithdrawn { content: Some(content), .. })
                    if *content == vec![kage_core::Content::Text { text: "design it".to_owned() }]
            )),
            "the task goes back to the composer: {events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                kage_core::protocol::Event::Host(HostEvent::Notice { text, .. })
                    if text.contains("did not switch")
            )),
            "{events:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_off_restores_the_mode_the_agent_entered_plan_from() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        external_with(&mut pump, &mode_select("code"));
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "ext1", "update": {
                "sessionUpdate": "current_mode_update", "currentModeId": "plan"
            }}),
        });
        assert_eq!(pump.pre_plan_mode.as_deref(), Some("code"));
        pump.handle(RunRequest::PlanMode { on: false });
        let outgoing = pump.store.take_outgoing();
        let Frame::Request { params, .. } = &outgoing[0] else {
            panic!("plan off restores, got {:?}", outgoing[0])
        };
        assert_eq!(params["value"], "code");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The agent opened the session already in plan: no mode came
    /// before it, so there is nothing to restore.
    #[test]
    fn plan_off_without_a_previous_mode_reports_nothing_to_restore() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        external_with(&mut pump, &mode_select("plan"));
        pump.handle(RunRequest::PlanMode { on: false });
        assert!(
            !has_request(&pump.store.take_outgoing(), "session/set_config_option"),
            "nothing to restore sends nothing"
        );
        let warnings: Vec<String> = notices(&app)
            .into_iter()
            .filter(|(level, _)| *level == NoticeLevel::Warning)
            .map(|(_, text)| text)
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("nothing to restore"), "{warnings:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An agent that leaves plan mode on its own and reports it only
    /// through its options takes the plan flag with it.
    #[test]
    fn an_agent_leaving_plan_through_its_options_clears_the_plan_flag() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        external_with(&mut pump, &mode_select("code"));
        pump.handle(RunRequest::PlanMode { on: true });
        let _ = pump.store.take_outgoing();
        assert!(pump.state_snapshot().plan);
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "ext1", "update": {
                "sessionUpdate": "config_option_update",
                "configOptions": mode_select("code")
            }}),
        });
        let state = pump.state_snapshot();
        assert_eq!(state.mode_value.as_deref(), Some("code"));
        assert!(!state.plan, "the agent's option report ends plan mode");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_thinking_level_the_agent_lacks_is_refused_with_its_levels() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        external_with(
            &mut pump,
            &serde_json::json!([{
                "id": "thinking", "name": "Thinking", "category": "thought_level",
                "type": "select", "currentValue": "low",
                "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]
            }]),
        );
        pump.handle(RunRequest::SetThinkingLevel(String::new()));
        assert!(
            !has_request(&pump.store.take_outgoing(), "session/set_config_option"),
            "a level the agent lacks sends nothing"
        );
        let warnings: Vec<String> = notices(&app)
            .into_iter()
            .filter(|(level, _)| *level == NoticeLevel::Warning)
            .map(|(_, text)| text)
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("\"auto\"") && warnings[0].contains("low, high"),
            "{warnings:?}"
        );
        pump.handle(RunRequest::SetThinkingLevel("high".to_owned()));
        let outgoing = pump.store.take_outgoing();
        let Frame::Request { params, .. } = &outgoing[0] else {
            panic!("a level the agent offers switches, got {:?}", outgoing[0])
        };
        assert_eq!(params["configId"], "thinking");
        assert_eq!(params["value"], "high");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_off_outside_plan_mode_stays_silent() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        external_with(&mut pump, &mode_select("code"));
        pump.handle(RunRequest::PlanMode { on: false });
        assert!(
            !has_request(&pump.store.take_outgoing(), "session/set_config_option"),
            "nothing to switch off sends nothing"
        );
        assert!(
            notices(&app).is_empty(),
            "a session not in plan mode has nothing to report, {:?}",
            notices(&app)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The agent rewrites its own modes after the switch, so the
    /// restore target `code` no longer exists.
    #[test]
    fn plan_off_when_the_restore_mode_is_gone_keeps_the_target() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        external_with(&mut pump, &mode_select("code"));
        pump.handle(RunRequest::PlanMode { on: true });
        let _ = pump.store.take_outgoing();
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "ext1", "update": {
                "sessionUpdate": "config_option_update",
                "configOptions": [{
                    "id": "mode", "name": "Session Mode", "category": "mode",
                    "type": "select", "currentValue": "plan",
                    "options": [{"value": "plan", "name": "Plan"}, {"value": "ask", "name": "Ask"}]
                }]
            }}),
        });
        pump.handle(RunRequest::PlanMode { on: false });
        assert!(
            !has_request(&pump.store.take_outgoing(), "session/set_config_option"),
            "a restore with no target sends nothing"
        );
        let warnings: Vec<String> = notices(&app)
            .into_iter()
            .filter(|(level, _)| *level == NoticeLevel::Warning)
            .map(|(_, text)| text)
            .collect();
        assert!(
            warnings
                .iter()
                .any(|text| text.contains("no longer offers")),
            "{warnings:?}"
        );
        assert_eq!(
            pump.pre_plan_mode.as_deref(),
            Some("code"),
            "the restore target stays until a switch is possible"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adopting_a_session_leaves_the_previous_plan_target_behind() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        external_with(&mut pump, &mode_select("code"));
        pump.handle(RunRequest::PlanMode { on: true });
        let _ = pump.store.take_outgoing();
        pump.request_new_session();
        let new = request_id(&pump.store.take_outgoing(), "session/new");
        pump.absorb(Frame::Success {
            id: new,
            result: serde_json::json!({"sessionId": "ext2", "configOptions": mode_select("code")}),
        });
        let _ = pump.store.take_outgoing();
        pump.handle(RunRequest::PlanMode { on: false });
        assert!(
            !has_request(&pump.store.take_outgoing(), "session/set_config_option"),
            "a session that never went to plan sends nothing"
        );
        assert_eq!(pump.pre_plan_mode, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn steer_now_asks_the_host_to_stop_and_run_it_next() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        let _ = pump.store.take_outgoing();
        pump.handle(RunRequest::Submit {
            text: "work".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        let _ = pump.store.take_outgoing();
        pump.handle(RunRequest::SteerNow {
            text: "now".to_owned(),
            images: Vec::new(),
        });
        let sent = pump.store.take_outgoing();
        let params = request_params(&sent, "session/prompt");
        assert_eq!(params["prompt"][0]["text"], "now");
        assert_eq!(
            params["delivery"], "interrupt",
            "the host stops the run and runs it next in one step"
        );
        assert!(
            !has_notification(&sent, "session/cancel"),
            "no separate stop that something else could slip behind"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The user bubbles `app` received, in order.
    fn user_bubbles(app: &mpsc::Receiver<Envelope>) -> Vec<String> {
        app.try_iter()
            .filter_map(|envelope| match envelope.event {
                kage_core::protocol::Event::Loop(LoopEvent::MessageAppended { message })
                    if message.role == Role::User =>
                {
                    Some(
                        message
                            .content
                            .iter()
                            .filter_map(|block| match block {
                                Content::Text { text } => Some(text.as_str()),
                                _ => None,
                            })
                            .collect::<String>(),
                    )
                }
                _ => None,
            })
            .collect()
    }

    fn turn_start() -> Frame {
        Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "s1", "update": {
                "sessionUpdate": "_kage/turn", "phase": "start"
            }}),
        }
    }

    /// A steer typed while the agent works shows its bubble where the
    /// run takes it, at the next turn start, not inside the live reply.
    #[test]
    fn a_steer_shows_its_bubble_when_the_next_turn_starts() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        advertise_steering(&mut pump);
        let submit = |text: &str| RunRequest::Submit {
            text: text.to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        };
        pump.handle(submit("work"));
        pump.flush();
        pump.absorb(turn_start());
        assert_eq!(user_bubbles(&app), ["work"]);
        pump.handle(submit("also this"));
        pump.flush();
        assert!(user_bubbles(&app).is_empty(), "no bubble mid-reply");
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "s1", "update": {
                "sessionUpdate": "_kage/turn", "phase": "end", "reason": "tool_calls"
            }}),
        });
        assert!(user_bubbles(&app).is_empty(), "nor at the turn's end");
        pump.absorb(turn_start());
        assert_eq!(user_bubbles(&app), ["also this"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Stop-and-send shows its bubble once the stopped run is answered,
    /// after everything it streamed, and only once.
    #[test]
    fn a_stop_and_send_shows_its_bubble_after_the_stopped_run() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        advertise_steering(&mut pump);
        pump.handle(RunRequest::Submit {
            text: "work".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        pump.flush();
        pump.absorb(turn_start());
        let work = pump
            .prompts
            .iter()
            .find(|(_, (_, blocks))| {
                content_of(blocks)
                    .iter()
                    .any(|c| matches!(c, Content::Text { text } if text == "work"))
            })
            .map(|(id, _)| id.clone())
            .unwrap();
        let _ = user_bubbles(&app);
        pump.handle(RunRequest::SteerNow {
            text: "now".to_owned(),
            images: Vec::new(),
        });
        pump.flush();
        assert!(user_bubbles(&app).is_empty(), "not while the run streams");
        pump.absorb(Frame::Success {
            id: work,
            result: serde_json::json!({"stopReason": "cancelled"}),
        });
        pump.absorb(turn_start());
        assert_eq!(user_bubbles(&app), ["now"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A steer the run never took goes back to the editor and leaves no
    /// bubble behind.
    #[test]
    fn a_withdrawn_steer_never_shows_a_bubble() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        advertise_steering(&mut pump);
        let submit = |text: &str| RunRequest::Submit {
            text: text.to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        };
        pump.handle(submit("work"));
        pump.flush();
        pump.handle(submit("never mind"));
        pump.flush();
        pump.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "s1", "update": {
                "sessionUpdate": "_kage/prompt_withdrawn",
                "delivery": "steer",
                "content": [{"type": "text", "text": "never mind"}]
            }}),
        });
        pump.absorb(turn_start());
        assert_eq!(user_bubbles(&app), ["work"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn steer_now_on_an_external_session_stops_then_sends_first() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.external.insert("s1".to_owned(), "reviewer".to_owned());
        let _ = pump.store.take_outgoing();
        let submit = |text: &str, queue: bool| RunRequest::Submit {
            text: text.to_owned(),
            images: Vec::new(),
            queue,
            session: None,
        };
        pump.handle(submit("work", false));
        let running = request_id(&pump.store.take_outgoing(), "session/prompt");
        pump.handle(submit("later", true));
        pump.handle(RunRequest::SteerNow {
            text: "now".to_owned(),
            images: Vec::new(),
        });
        assert!(
            has_notification(&pump.store.take_outgoing(), "session/cancel"),
            "an external agent has no stop-and-run delivery"
        );
        pump.absorb(Frame::Success {
            id: running,
            result: serde_json::json!({"stopReason": "cancelled"}),
        });
        let params = request_params(&pump.store.take_outgoing(), "session/prompt");
        assert_eq!(
            params["prompt"][0]["text"], "now",
            "it runs ahead of the prompt queued before it"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_steer_the_stop_hands_back_returns_to_the_editor() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        advertise_steering(&mut pump);
        let _ = pump.store.take_outgoing();
        pump.handle(RunRequest::Submit {
            text: "work".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        pump.handle(RunRequest::Submit {
            text: "also check X".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        let sent = pump.store.take_outgoing();
        assert_eq!(
            sent.iter()
                .filter(|frame| matches!(frame, Frame::Request { method, .. } if method == "session/prompt"))
                .count(),
            2,
            "the second one steers"
        );
        for frame in &sent {
            pump.observe_outgoing(frame);
        }
        // The steer's own answer lands before the hand-back.
        let steer = sent
            .iter()
            .filter_map(|frame| match frame {
                Frame::Request { id, method, .. } if method == "session/prompt" => Some(id.clone()),
                _ => None,
            })
            .nth(1)
            .unwrap();
        pump.absorb(Frame::Success {
            id: steer,
            result: serde_json::json!({"stopReason": "cancelled"}),
        });
        let _ = app.try_iter().count();
        let withdrawn = |text: &str| Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "_kage/prompt_withdrawn",
                    "delivery": "steer",
                    "content": [{"type": "text", "text": text}]
                }
            }),
        };
        pump.absorb(withdrawn("someone else's"));
        pump.absorb(withdrawn("also check X"));
        let returned: Vec<_> = app
            .try_iter()
            .filter_map(|envelope| match envelope.event {
                kage_core::protocol::Event::Host(HostEvent::PromptWithdrawn {
                    content, ..
                }) => content,
                _ => None,
            })
            .collect();
        assert_eq!(
            returned,
            [vec![kage_core::Content::Text {
                text: "also check X".to_owned()
            }]],
            "only the prompt this TUI sent comes back"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_refused_steer_now_goes_back_to_the_editor() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let _ = pump.store.take_outgoing();
        pump.handle(RunRequest::Submit {
            text: "work".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        pump.flush();
        pump.handle(RunRequest::SteerNow {
            text: "now".to_owned(),
            images: Vec::new(),
        });
        let sent = pump.store.take_outgoing();
        let interrupt = request_id(&sent, "session/prompt");
        for frame in &sent {
            pump.observe_outgoing(frame);
        }
        let _ = app.try_iter().count();
        pump.absorb(Frame::Failure {
            id: interrupt,
            error: RpcError::invalid_params("unknown variant `interrupt`"),
        });
        let returned = app.try_iter().find_map(|envelope| match envelope.event {
            kage_core::protocol::Event::Host(HostEvent::PromptWithdrawn { content, .. }) => content,
            _ => None,
        });
        assert_eq!(
            returned,
            Some(vec![kage_core::Content::Text {
                text: "now".to_owned()
            }]),
            "the run goes on, so the refused prompt comes back"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A run that fails while another prompt waits in the queue ends as
    /// failed; its prompt does not come back as a refused steer.
    #[test]
    fn a_failed_run_with_a_queued_prompt_ends_failed() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        let submit = |text: &str, queue: bool| RunRequest::Submit {
            text: text.to_owned(),
            images: Vec::new(),
            queue,
            session: None,
        };
        pump.handle(submit("work", false));
        let sent = pump.store.take_outgoing();
        let work = request_id(&sent, "session/prompt");
        for frame in &sent {
            pump.observe_outgoing(frame);
        }
        pump.handle(submit("next", true));
        pump.flush();
        let _ = app.try_iter().count();
        pump.absorb(Frame::Failure {
            id: work,
            error: RpcError::new(-32603, "provider down"),
        });
        let events: Vec<_> = app.try_iter().map(|envelope| envelope.event).collect();
        assert!(events.iter().any(|event| matches!(
            event,
            kage_core::protocol::Event::Host(HostEvent::RunEnded {
                outcome: RunOutcome::Failed { .. }
            })
        )));
        assert!(!events.iter().any(|event| matches!(
            event,
            kage_core::protocol::Event::Host(HostEvent::PromptWithdrawn { .. })
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn steer_now_with_nothing_running_just_sends() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        let _ = pump.store.take_outgoing();
        pump.handle(RunRequest::SteerNow {
            text: "go".to_owned(),
            images: Vec::new(),
        });
        let sent = pump.store.take_outgoing();
        assert!(!has_notification(&sent, "session/cancel"));
        assert_eq!(
            request_params(&sent, "session/prompt")["prompt"][0]["text"],
            "go"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_acp_pick_in_the_model_picker_opens_an_external_session() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::SwitchModel("acp:reviewer".to_owned()));
        let outgoing = pump.store.take_outgoing();
        let Frame::Request { method, params, .. } = &outgoing[0] else {
            panic!("session/new is a request, got {:?}", outgoing[0])
        };
        assert_eq!(method, "session/new");
        assert_eq!(params["_meta"]["kage"]["externalAgent"], "reviewer");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_prompt_typed_while_switching_to_an_acp_agent_goes_to_it() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        assert_eq!(pump.wire, "s1");
        let _ = pump.store.take_outgoing();
        pump.handle(RunRequest::SwitchModel("acp:reviewer".to_owned()));
        let new = request_id(&pump.store.take_outgoing(), "session/new");
        pump.handle(RunRequest::Submit {
            text: "review this".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        assert!(
            !has_request(&pump.store.take_outgoing(), "session/prompt"),
            "nothing goes to the session being left"
        );
        pump.absorb(Frame::Success {
            id: new,
            result: serde_json::json!({"sessionId": "ext1", "configOptions": []}),
        });
        let params = request_params(&pump.store.take_outgoing(), "session/prompt");
        assert_eq!(params["sessionId"], "ext1", "the prompt rides the switch");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_switch_that_fails_returns_the_prompt_typed_meanwhile() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        assert_eq!(pump.wire, "s1");
        let _ = pump.store.take_outgoing();
        pump.handle(RunRequest::SwitchModel("acp:reviewer".to_owned()));
        let new = request_id(&pump.store.take_outgoing(), "session/new");
        pump.handle(RunRequest::Submit {
            text: "review this".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        let _ = app.try_iter().count();
        pump.absorb(Frame::Failure {
            id: new,
            error: RpcError::invalid_params("no such agent"),
        });
        let returned = app.try_iter().find_map(|envelope| match envelope.event {
            kage_core::protocol::Event::Host(HostEvent::PromptWithdrawn { content, .. }) => content,
            _ => None,
        });
        assert_eq!(
            returned,
            Some(vec![kage_core::Content::Text {
                text: "review this".to_owned()
            }]),
            "the prompt goes back to the composer"
        );
        assert_eq!(pump.wire, "s1", "the session stays where it was");
        pump.handle(RunRequest::Submit {
            text: "again".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        let params = request_params(&pump.store.take_outgoing(), "session/prompt");
        assert_eq!(params["sessionId"], "s1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stop_while_switching_takes_back_the_prompt_held_for_it() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::NewSession);
        let _ = pump.store.take_outgoing();
        pump.handle(RunRequest::Submit {
            text: "for the new one".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        let _ = app.try_iter().count();
        pump.handle(RunRequest::Cancel { session: None });
        assert!(
            !has_notification(&pump.store.take_outgoing(), "session/cancel"),
            "the stop takes back the waiting prompt, not the run being left"
        );
        assert!(
            app.try_iter().any(|envelope| matches!(
                envelope.event,
                kage_core::protocol::Event::Host(HostEvent::PromptWithdrawn { .. })
            )),
            "the prompt goes back to the composer"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_switch_runs_the_model_pick_asked_meanwhile() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        let _ = pump.store.take_outgoing();
        pump.handle(RunRequest::SwitchModel("acp:reviewer".to_owned()));
        let new = request_id(&pump.store.take_outgoing(), "session/new");
        pump.handle(RunRequest::SwitchModel("test:other".to_owned()));
        assert!(pump.store.take_outgoing().is_empty(), "held for the switch");
        pump.absorb(Frame::Failure {
            id: new,
            error: RpcError::invalid_params("no such agent"),
        });
        let params = request_params(&pump.store.take_outgoing(), "session/set_config_option");
        assert_eq!(params["sessionId"], "s1", "the session kept takes the pick");
        assert_eq!(params["value"], "test:other");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn steering_an_agent_while_switching_reaches_it() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        advertise_steering(&mut pump);
        let child = announced_child(&mut pump, &app, &serde_json::json!({"state": "running"}));
        let _ = pump.store.take_outgoing();
        pump.handle(RunRequest::NewSession);
        let _ = pump.store.take_outgoing();
        pump.handle(RunRequest::Submit {
            text: "look in src too".to_owned(),
            images: Vec::new(),
            queue: false,
            session: Some(child),
        });
        let params = request_params(&pump.store.take_outgoing(), "session/prompt");
        assert_eq!(
            params["sessionId"], "child",
            "the agent's steering is not held"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stop_while_switching_still_reaches_the_run_being_left() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        assert_eq!(pump.wire, "s1");
        let _ = pump.store.take_outgoing();
        pump.handle(RunRequest::NewSession);
        let _ = pump.store.take_outgoing();
        pump.handle(RunRequest::Cancel { session: None });
        assert!(
            has_notification(&pump.store.take_outgoing(), "session/cancel"),
            "with nothing waiting, the stop is for the session being left"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_recorded_external_session_is_marked_from_its_header() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        let path = dir.join("ext-rec.jsonl");
        let header = kage_session::entry::Header {
            version: kage_session::FORMAT_VERSION,
            session: kage_core::SessionId::new(),
            id: kage_session::EntryId::new(),
            ts: chrono::Utc::now(),
            cwd: dir.clone(),
            model: "external".to_owned(),
            system_prompt: String::new(),
            backend: Some(kage_session::SessionBackend::ExternalAcp(
                kage_session::entry::ExternalAcpSession {
                    agent_name: "reviewer".to_owned(),
                    protocol_version: 1,
                    upstream_session_id: "up-1".to_owned(),
                },
            )),
            parent_session: None,
            parent_entry: None,
        };
        kage_session::SessionWriter::create(&path, header).unwrap();
        pump.open_recorded(&path);
        assert_eq!(
            pump.external.get("ext-rec").map(String::as_str),
            Some("reviewer"),
            "the file's header marks the session external before the load answers"
        );
        let load = request_id(&pump.store.take_outgoing(), "session/load");
        pump.absorb(Frame::Success {
            id: load,
            result: serde_json::json!({"configOptions": []}),
        });
        assert_eq!(pump.wire, "ext-rec");
        assert_eq!(pump.model, "acp:reviewer");
        assert_eq!(pump.state_snapshot().model, "acp:reviewer");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_oversized_session_header_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oversized.jsonl");
        let header = kage_session::entry::Header {
            version: kage_session::FORMAT_VERSION,
            session: kage_core::SessionId::new(),
            id: kage_session::EntryId::new(),
            ts: chrono::Utc::now(),
            cwd: dir.path().to_path_buf(),
            model: "external".to_owned(),
            system_prompt: String::new(),
            backend: Some(kage_session::SessionBackend::ExternalAcp(
                kage_session::entry::ExternalAcpSession {
                    agent_name: "reviewer".to_owned(),
                    protocol_version: 1,
                    upstream_session_id: "up-1".to_owned(),
                },
            )),
            parent_session: None,
            parent_entry: None,
        };
        let mut line = serde_json::to_string(&kage_session::SessionEntry::Header(header)).unwrap();
        line.push_str(&" ".repeat(usize::try_from(kage_session::MAX_ENTRY_BYTES).unwrap()));
        line.push('\n');
        std::fs::write(&path, line).unwrap();
        assert_eq!(
            recorded_external_agent(&path),
            None,
            "a header past the entry cap is not read"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dropping_a_socket_transport_ends_its_reader_and_the_peer_sees_eof() {
        let (mine, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        theirs
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let (events, received) = crossbeam_channel::unbounded();
        let transport = Transport::host(mine, events).unwrap();
        drop(transport);
        match received.recv_timeout(Duration::from_secs(30)) {
            Ok(Event::Closed) => {}
            other => panic!("the reader must end on the drop, got {other:?}"),
        }
        let mut line = String::new();
        let read = BufReader::new(&theirs).read_line(&mut line).unwrap();
        assert_eq!(read, 0, "the peer reads end of file, not a timeout");
    }

    /// The params of the first request of `method` among `frames`.
    fn request_params(frames: &[Frame], method: &str) -> Value {
        frames
            .iter()
            .find_map(|frame| match frame {
                Frame::Request {
                    method: m, params, ..
                } if m == method => Some(params.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no {method} request in {frames:?}"))
    }

    fn host_events(app: &mpsc::Receiver<Envelope>) -> Vec<HostEvent> {
        app.try_iter()
            .filter_map(|envelope| match envelope.event {
                kage_core::protocol::Event::Host(event) => Some(event),
                kage_core::protocol::Event::Loop(_) => None,
            })
            .collect()
    }

    fn shell_note(command: &str, finished: bool) -> Frame {
        shell_note_on("s1", command, finished)
    }

    fn shell_note_on(session: &str, command: &str, finished: bool) -> Frame {
        let mut update = serde_json::json!({
            "sessionUpdate": "_kage/shell", "command": command, "finished": finished,
        });
        if finished {
            update["output"] = "a\nb".into();
            update["exitCode"] = 0.into();
        } else {
            update["tail"] = "".into();
        }
        Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": session, "update": update}),
        }
    }

    fn working(app: &mpsc::Receiver<Envelope>) -> Option<(bool, u32)> {
        host_events(app)
            .into_iter()
            .rev()
            .find_map(|event| match event {
                HostEvent::StateChanged { state } => Some((state.working, state.shells)),
                _ => None,
            })
    }

    #[test]
    fn a_shell_command_runs_on_the_host_and_keeps_the_session_working() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.wire.clear();
        resume_as(&mut pump, "s1", "test:model");
        pump.handle(RunRequest::RunShell("ls".to_owned()));
        let params = request_params(&pump.store.take_outgoing(), "_kage/shell");
        assert_eq!(
            params,
            serde_json::json!({"sessionId": "s1", "command": "ls"})
        );

        pump.absorb(shell_note("ls", false));
        assert_eq!(working(&app), Some((true, 1)), "a cancel must reach it");
        let shown = |pump: &mut Pump| {
            lock(&pump.store.shared_buffer("s1"))
                .blocks()
                .iter()
                .filter_map(|block| match block.as_ref() {
                    kage_tui::Block::Custom { kind, text, .. } if kind == "kage:shell" => {
                        Some(text.clone())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(shown(&mut pump), ["$ ls\n"]);

        pump.absorb(shell_note("ls", true));
        assert_eq!(working(&app), Some((false, 0)));
        let shown = shown(&mut pump);
        assert_eq!(
            shown.len(),
            1,
            "the finished block replaces the running one"
        );
        assert!(shown[0].starts_with("$ ls\na\nb"), "{shown:?}");
        pump.absorb(shell_note("sleep 9", false));
        assert_eq!(working(&app), Some((true, 1)));
        pump.close();
        assert_eq!(
            working(&app),
            Some((false, 0)),
            "no update finishes a shell once the link closed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_that_opens_mid_command_shows_it_running() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.open_recorded(Path::new("/sessions/r2.jsonl"));
        let load = request_id(&pump.store.take_outgoing(), "session/load");
        pump.absorb(shell_note_on("r2", "sleep 9", false));
        pump.absorb(Frame::Success {
            id: load,
            result: serde_json::json!({"configOptions": model_options("test:model")}),
        });
        assert_eq!(working(&app), Some((true, 1)), "a cancel must reach it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_and_rewind_answer_the_app_as_the_engine_did() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::UndoSession);
        let frames = pump.store.take_outgoing();
        assert_eq!(
            request_params(&frames, "_kage/session/undo"),
            serde_json::json!({"sessionId": "s1"})
        );
        pump.absorb(Frame::Success {
            id: request_id(&frames, "_kage/session/undo"),
            result: serde_json::json!({"prompt": [{"type": "text", "text": "second"}]}),
        });
        let undone = host_events(&app).into_iter().find_map(|event| match event {
            HostEvent::Undone { prompt } => Some(prompt),
            _ => None,
        });
        assert_eq!(
            undone,
            Some(Some(vec![Content::Text {
                text: "second".to_owned()
            }]))
        );

        pump.handle(RunRequest::Rewind {
            at: "01ab".to_owned(),
        });
        let frames = pump.store.take_outgoing();
        assert_eq!(
            request_params(&frames, "_kage/session/rewind"),
            serde_json::json!({"sessionId": "s1", "at": "01ab"})
        );
        pump.absorb(Frame::Success {
            id: request_id(&frames, "_kage/session/rewind"),
            result: serde_json::json!({"prompt": [{"type": "text", "text": "first"}]}),
        });
        assert!(host_events(&app).iter().any(|event| matches!(
            event,
            HostEvent::Undone { prompt: Some(prompt) }
                if prompt == &[Content::Text { text: "first".to_owned() }]
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_undo_that_lands_after_a_switch_still_returns_its_prompt() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::UndoSession);
        let undo = request_id(&pump.store.take_outgoing(), "_kage/session/undo");
        pump.wire = "other".to_owned();
        pump.absorb(Frame::Success {
            id: undo,
            result: serde_json::json!({"prompt": [{"type": "text", "text": "kept"}]}),
        });
        let events = host_events(&app);
        assert!(events.iter().any(|event| matches!(
            event,
            HostEvent::Undone { prompt: Some(prompt) }
                if prompt == &[Content::Text { text: "kept".to_owned() }]
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            HostEvent::Notice { text, .. } if text.contains("finished after you left it")
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_prompt_list_opens_the_rewind_picker() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::ListPrompts);
        let frames = pump.store.take_outgoing();
        pump.absorb(Frame::Success {
            id: request_id(&frames, "_kage/session/prompts"),
            result: serde_json::json!({"prompts": [
                {"at": "01aa", "prompt": [{"type": "text", "text": "first"}]},
                {"at": "01bb", "prompt": [{"type": "text", "text": "again"}]},
            ]}),
        });
        let listed = host_events(&app).into_iter().find_map(|event| match event {
            HostEvent::PromptList { prompts } => Some(prompts),
            _ => None,
        });
        let listed = listed.expect("the picker opens");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[1].at, "01bb");
        assert_eq!(
            listed[0].prompt,
            [Content::Text {
                text: "first".to_owned()
            }]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_usage_report_reaches_the_app_and_an_old_host_fails_quietly() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::SessionUsage);
        let frames = pump.store.take_outgoing();
        pump.absorb(Frame::Success {
            id: request_id(&frames, "_kage/session/usage"),
            result: serde_json::json!({
                "models": [{"model": "p/m", "input": 5, "output": 2, "cacheRead": 0,
                    "cacheWrite": 0, "cost": 0.5, "costStatus": "estimated"}],
                "prompts": 2,
                "tools": [{"tool": "edit", "calls": 3}],
                "compactions": 1,
                "modelMs": 4000,
                "busyMs": 9000,
                "startedAt": "2026-09-25T10:00:00Z",
                "edits": [{"path": "a.rs", "added": 4, "removed": 1}],
            }),
        });
        let report = host_events(&app).into_iter().find_map(|event| match event {
            HostEvent::UsageReport(report) => Some(report),
            _ => None,
        });
        let report = report.expect("the report reaches the App");
        assert_eq!(report.models[0].tokens.input, 5);
        assert_eq!(
            report.models[0].cost_status,
            kage_core::CostStatus::Estimated
        );
        assert_eq!(report.tools, [("edit".to_owned(), 3)]);
        assert_eq!(report.busy_ms, 9000);
        assert_eq!(
            report.started.map(|at| at.to_rfc3339()),
            Some("2026-09-25T10:00:00+00:00".to_owned())
        );
        assert_eq!(report.edits[0].added, 4);

        pump.handle(RunRequest::SessionUsage);
        let frames = pump.store.take_outgoing();
        pump.absorb(Frame::Failure {
            id: request_id(&frames, "_kage/session/usage"),
            error: RpcError::new(-32601, "method not found".to_owned()),
        });
        assert!(
            host_events(&app).is_empty(),
            "a host without the report says nothing"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forks_deletes_and_mcp_restarts_go_to_the_host() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::ForkSession { at: String::new() });
        pump.handle(RunRequest::ForkSessionFile(PathBuf::from("/s/other.jsonl")));
        pump.handle(RunRequest::DeleteSession(PathBuf::from("/s/gone.jsonl")));
        pump.handle(RunRequest::RestartMcp("fs".to_owned()));
        let frames = pump.store.take_outgoing();
        let forks: Vec<Value> = frames
            .iter()
            .filter_map(|frame| match frame {
                Frame::Request { method, params, .. } if method == "_kage/session/fork" => {
                    Some(params.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            forks,
            [
                serde_json::json!({"sessionId": "s1"}),
                serde_json::json!({"sessionId": "other"}),
            ]
        );
        assert_eq!(
            request_params(&frames, "_kage/session/delete"),
            serde_json::json!({"sessionId": "gone"})
        );
        assert_eq!(
            request_params(&frames, "_kage/mcp/restart"),
            serde_json::json!({"sessionId": "s1", "server": "fs"})
        );
        pump.handle(RunRequest::ForkSession {
            at: "01cc".to_owned(),
        });
        assert_eq!(
            request_params(&pump.store.take_outgoing(), "_kage/session/fork"),
            serde_json::json!({"sessionId": "s1", "at": "01cc"})
        );

        pump.absorb(Frame::Success {
            id: request_id(&frames, "_kage/session/fork"),
            result: serde_json::json!({"sessionId": "0123456789"}),
        });
        pump.absorb(Frame::Success {
            id: request_id(&frames, "_kage/session/delete"),
            result: serde_json::json!({}),
        });
        let texts: Vec<String> = notices(&app).into_iter().map(|(_, text)| text).collect();
        assert_eq!(texts, ["forked into 01234567", "session deleted"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_external_session_refuses_the_engine_session_commands() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.external.insert("s1".to_owned(), "devin".to_owned());
        for request in [
            RunRequest::RunShell("ls".to_owned()),
            RunRequest::UndoSession,
            RunRequest::ListPrompts,
            RunRequest::Rewind {
                at: "01ab".to_owned(),
            },
            RunRequest::ForkSession { at: String::new() },
            RunRequest::RestartMcp("fs".to_owned()),
        ] {
            pump.handle(request);
        }
        let frames = pump.store.take_outgoing();
        assert!(
            frames
                .iter()
                .all(|frame| !matches!(frame, Frame::Request { method, .. } if method.starts_with("_kage/"))),
            "{frames:?}"
        );
        assert_eq!(notices(&app).len(), 6);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cloning_opens_the_copy_only_after_success() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::CloneSession);
        let frames = pump.store.take_outgoing();
        assert_eq!(
            request_params(&frames, "_kage/session/fork"),
            serde_json::json!({"sessionId": "s1"})
        );
        let fork = request_id(&frames, "_kage/session/fork");
        pump.absorb(Frame::Success {
            id: fork,
            result: serde_json::json!({"sessionId": "copy"}),
        });
        assert_eq!(pump.wire, "s1");
        let frames = pump.store.take_outgoing();
        assert_eq!(request_params(&frames, "session/load")["sessionId"], "copy");
        pump.absorb(Frame::Success {
            id: request_id(&frames, "session/load"),
            result: serde_json::json!({"configOptions": model_options("mock/m")}),
        });
        assert_eq!(pump.wire, "copy");
        assert!(has_request(&pump.store.take_outgoing(), "session/close"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_clone_keeps_the_active_session() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::CloneSession);
        let fork = request_id(&pump.store.take_outgoing(), "_kage/session/fork");
        pump.absorb(Frame::Failure {
            id: fork,
            error: RpcError::invalid_params("cannot clone"),
        });
        assert_eq!(pump.wire, "s1");
        assert!(pump.pending_clone.is_none());
        assert!(pump.store.take_outgoing().is_empty());
        assert!(
            notices(&app)
                .iter()
                .any(|(_, text)| text.contains("cannot clone"))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_new_session_asked_while_cloning_waits_for_the_copy() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::CloneSession);
        let fork = request_id(&pump.store.take_outgoing(), "_kage/session/fork");
        pump.handle(RunRequest::NewSession);
        assert!(pump.store.take_outgoing().is_empty());
        pump.absorb(Frame::Success {
            id: fork,
            result: serde_json::json!({"sessionId": "copy"}),
        });
        let frames = pump.store.take_outgoing();
        let load = request_id(&frames, "session/load");
        pump.absorb(Frame::Success {
            id: load,
            result: serde_json::json!({"configOptions": []}),
        });
        assert!(has_request(&pump.store.take_outgoing(), "session/new"));
        assert!(pump.pending_new.is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_model_picker_uses_only_the_hosts_catalog_and_external_agents() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        let (send, receive) = mpsc::channel();
        pump.model_updates = send;
        pump.external_choices = vec![kage_tui::PickItem::simple("acp:reviewer")];
        pump.store.client().models_list();
        let request = request_id(&pump.store.take_outgoing(), "_kage/models/list");
        pump.absorb(Frame::Success {
            id: request,
            result: serde_json::json!({"providers": [{
                "id": "host", "name": "Host provider", "models": [{"id": "host/small", "name": "Small"}]
            }]}),
        });
        let choices = receive.try_recv().unwrap();
        assert_eq!(
            choices
                .iter()
                .map(|choice| choice.value.as_str())
                .collect::<Vec<_>>(),
            ["host/small", "acp:reviewer"]
        );
        assert_eq!(choices[0].group.as_deref(), Some("Host provider"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plugin_mcp_servers_only_accompany_native_reopens() {
        let (mut pump, _app, dir) = hosted_pump();
        pump.plugins
            .as_ref()
            .unwrap()
            .runtime
            .eval_plugin(
                "fixture",
                "kage.mcp.add_server({name='fixture', command='fixture'})",
            )
            .unwrap();
        pump.open_recorded(&dir.join("native.jsonl"));
        assert_eq!(
            request_params(&pump.store.take_outgoing(), "session/load")["mcpServers"][0]["name"],
            "fixture"
        );
        pump.external
            .insert("live".to_owned(), "reviewer".to_owned());
        pump.open_recorded(&dir.join("live.jsonl"));
        assert_eq!(
            request_params(&pump.store.take_outgoing(), "session/load")["mcpServers"],
            serde_json::json!([])
        );
        let path = dir.join("recorded.jsonl");
        let mut header = kage_session::entry::Header {
            version: kage_session::FORMAT_VERSION,
            session: SessionId::new(),
            id: kage_session::EntryId::new(),
            ts: chrono::Utc::now(),
            cwd: dir.clone(),
            model: "external".to_owned(),
            system_prompt: String::new(),
            backend: None,
            parent_session: None,
            parent_entry: None,
        };
        header.backend = Some(kage_session::SessionBackend::ExternalAcp(
            kage_session::entry::ExternalAcpSession {
                agent_name: "reviewer".to_owned(),
                protocol_version: 1,
                upstream_session_id: "up".to_owned(),
            },
        ));
        drop(kage_session::SessionWriter::create(&path, header).unwrap());
        pump.open_recorded(&path);
        assert_eq!(
            request_params(&pump.store.take_outgoing(), "session/load")["mcpServers"],
            serde_json::json!([])
        );
        assert_eq!(
            pump.external.get("recorded").map(String::as_str),
            Some("reviewer")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn image_save_looks_up_the_full_recording_then_uses_the_save_route() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::Image {
            action: ImageAction::Save,
            path: Some(PathBuf::from("out.png")),
        });
        let frames = pump.store.take_outgoing();
        assert_eq!(
            request_params(&frames, "_kage/media/read"),
            serde_json::json!({"sessionId": "s1", "imageOnly": true, "metadataOnly": true})
        );
        pump.absorb(Frame::Success {
            id: request_id(&frames, "_kage/media/read"),
            result: serde_json::json!({"mime": "image/png", "data": "aW1hZ2U=", "sha256": "digest"}),
        });
        assert_eq!(
            request_params(&pump.store.take_outgoing(), "_kage/image/save"),
            serde_json::json!({"sessionId": "s1", "sha256": "digest", "path": "out.png"})
        );
        assert!(pump.pending_media.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn media_open_launches_the_viewer_on_the_client() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.media_opener = |mime, bytes| {
            assert_eq!(mime, "audio/wav");
            assert_eq!(bytes, b"clip");
            Ok(PathBuf::from("local/clip.wav"))
        };
        pump.handle(RunRequest::Media {
            action: ImageAction::Open,
            path: None,
        });
        let frames = pump.store.take_outgoing();
        assert_eq!(
            request_params(&frames, "_kage/media/read"),
            serde_json::json!({"sessionId": "s1", "imageOnly": false, "metadataOnly": false})
        );
        pump.absorb(Frame::Success {
            id: request_id(&frames, "_kage/media/read"),
            result: serde_json::json!({"mime": "audio/wav", "data": "Y2xpcA==", "sha256": "digest"}),
        });
        assert!(pump.store.take_outgoing().is_empty());
        assert!(
            notices(&app)
                .iter()
                .any(|(_, text)| text == "opened local/clip.wav")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_media_lookup_does_not_leave_a_pending_action() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::Media {
            action: ImageAction::Save,
            path: None,
        });
        let request = request_id(&pump.store.take_outgoing(), "_kage/media/read");
        pump.absorb(Frame::Failure {
            id: request,
            error: RpcError::invalid_params("no produced media"),
        });
        assert!(pump.pending_media.is_empty());
        assert!(pump.store.take_outgoing().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn a_prompt_typed_while_cloning_runs_in_the_copy() {
        let (mut pump, _app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::CloneSession);
        let fork = request_id(&pump.store.take_outgoing(), "_kage/session/fork");
        pump.handle(RunRequest::Submit {
            text: "continue".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        assert!(pump.store.take_outgoing().is_empty());
        pump.absorb(Frame::Success {
            id: fork,
            result: serde_json::json!({"sessionId": "copy"}),
        });
        let frames = pump.store.take_outgoing();
        assert!(!has_request(&frames, "session/prompt"));
        pump.absorb(Frame::Success {
            id: request_id(&frames, "session/load"),
            result: serde_json::json!({"configOptions": []}),
        });
        assert_eq!(
            request_params(&pump.store.take_outgoing(), "session/prompt")["sessionId"],
            "copy"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_clone_returns_the_prompt_held_for_it() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::CloneSession);
        let fork = request_id(&pump.store.take_outgoing(), "_kage/session/fork");
        pump.handle(RunRequest::Submit {
            text: "continue".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        pump.absorb(Frame::Failure {
            id: fork,
            error: RpcError::invalid_params("cannot clone"),
        });
        assert_eq!(pump.wire, "s1");
        assert!(pump.unadopted.is_empty());
        assert!(!has_request(&pump.store.take_outgoing(), "session/prompt"));
        assert!(host_events(&app).iter().any(|event| matches!(
            event,
            HostEvent::PromptWithdrawn {
                content: Some(_),
                ..
            }
        )));
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn cloning_waits_for_active_runs_shells_and_agents() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.running = true;
        pump.handle(RunRequest::CloneSession);
        pump.running = false;
        pump.shells
            .insert("s1".to_owned(), vec!["sleep 30".to_owned()]);
        pump.store.client().load_session("s1", "/w", &[], None);
        let request = request_id(&pump.store.take_outgoing(), "session/load");
        pump.absorb(Frame::Success {
            id: request,
            result: serde_json::json!({"configOptions": []}),
        });
        pump.handle(RunRequest::CloneSession);
        pump.shells.clear();
        pump.children.insert(
            "child".to_owned(),
            ChildTrack {
                app: SessionId::new(),
                parent: "s1".to_owned(),
                committed: 0,
                tools: BTreeMap::new(),
                tail: None,
                running: true,
                ended: false,
                pruned: false,
            },
        );
        pump.handle(RunRequest::CloneSession);
        assert!(!has_request(
            &pump.store.take_outgoing(),
            "_kage/session/fork"
        ));
        assert_eq!(
            notices(&app)
                .iter()
                .filter(|(_, text)| text.contains("session is busy"))
                .count(),
            3
        );
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn a_followup_waiting_on_the_host_can_be_recalled() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        advertise_steering(&mut pump);
        pump.handle(RunRequest::Submit {
            text: "work".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        pump.flush();
        pump.absorb(turn_start());
        let _ = user_bubbles(&app);
        pump.handle(RunRequest::Submit {
            text: "edit this followup".to_owned(),
            images: Vec::new(),
            queue: false,
            session: None,
        });
        let sent = pump.store.take_outgoing();
        let followup = request_id(&sent, "session/prompt");
        for frame in &sent {
            pump.observe_outgoing(frame);
        }
        pump.handle(RunRequest::RecallPrompt {
            session: None,
            delivery: Delivery::Steer,
        });
        let frames = pump.store.take_outgoing();
        assert_eq!(
            request_params(&frames, "_kage/prompt/withdraw"),
            serde_json::json!({"sessionId": "s1", "delivery": "steer"})
        );
        pump.handle(RunRequest::RecallPrompt {
            session: None,
            delivery: Delivery::Steer,
        });
        assert!(pump.store.take_outgoing().is_empty());
        pump.absorb(Frame::Success {
            id: request_id(&frames, "_kage/prompt/withdraw"),
            result: serde_json::json!({"delivery": "steer", "content": [{"type": "text", "text": "rewritten followup"}]}),
        });
        let withdrawn = host_events(&app).into_iter().find_map(|event| match event {
            HostEvent::PromptWithdrawn { content, .. } => content,
            _ => None,
        });
        assert_eq!(
            withdrawn,
            Some(vec![Content::Text {
                text: "rewritten followup".to_owned()
            }])
        );
        pump.absorb(Frame::Success {
            id: followup,
            result: serde_json::json!({"stopReason": "end_turn"}),
        });
        pump.absorb(turn_start());
        assert!(user_bubbles(&app).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn locally_queued_followups_can_be_recalled_without_a_host_request() {
        for queue in [false, true] {
            let (mut pump, app, _dialogs, _feed, dir) = test_pump();
            pump.handle(RunRequest::Submit {
                text: "work".into(),
                images: Vec::new(),
                queue: false,
                session: None,
            });
            pump.flush();
            pump.absorb(turn_start());
            let _ = host_events(&app);
            pump.handle(RunRequest::Submit {
                text: "edit locally queued".into(),
                images: Vec::new(),
                queue,
                session: None,
            });
            assert!(pump.store.take_outgoing().is_empty());
            let delivery = if queue {
                Delivery::Queue
            } else {
                Delivery::Steer
            };
            pump.handle(RunRequest::RecallPrompt {
                session: None,
                delivery,
            });
            assert!(pump.store.take_outgoing().is_empty());
            assert!(pump.store.state().session("s1").unwrap().queue.is_empty());
            assert!(host_events(&app).iter().any(|event| matches!(event, HostEvent::PromptWithdrawn { content: Some(content), .. } if content == &[Content::Text { text: "edit locally queued".into() }])));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn an_actually_delivered_followup_is_not_returned_by_recall() {
        let (mut pump, app, _dialogs, _feed, dir) = test_pump();
        pump.handle(RunRequest::RecallPrompt {
            session: None,
            delivery: Delivery::Steer,
        });
        let frames = pump.store.take_outgoing();
        pump.absorb(Frame::Success {
            id: request_id(&frames, "_kage/prompt/withdraw"),
            result: serde_json::json!({"delivery": "steer"}),
        });
        assert!(
            host_events(&app)
                .iter()
                .any(|event| matches!(event, HostEvent::PromptWithdrawn { content: None, .. }))
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
