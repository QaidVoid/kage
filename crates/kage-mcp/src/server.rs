//! Spawn and handshake one external MCP server over stdio or HTTP.
//!
//! [`McpServerHandle::spawn`] connects the server described by a
//! `mcp.servers.<name>` config block, wires its transport into the
//! shared [`kage_jsonrpc`] peer, performs the MCP `initialize`
//! handshake, and then keeps the connection live for tool discovery
//! and calls. Dropping a stdio handle kills the child so a crashed kage
//! never leaves orphaned server processes.
//!
//! The handshake is intentionally split from process spawning:
//! [`McpConnection::initialize`] works over any reader/writer so it
//! can be tested with in-process pipes, and the process plumbing in
//! [`McpServerHandle::spawn`] stays a thin shell on top.

use std::collections::HashMap;
use std::io::BufReader;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use kage_core::CancelFlag;
use kage_core::config::McpServer;
use kage_core::environment::Environment;
use kage_core::reaper;

#[cfg(unix)]
use kage_jsonrpc::OrderedInbound;
#[cfg(not(unix))]
use kage_jsonrpc::connect_with;
#[cfg(unix)]
use kage_jsonrpc::unix_peer::{self, DispatchError, RequestWaitOutcome, UnixPeer};
use kage_jsonrpc::{CancelNotice, Inbound, Peer, RpcError};

use crate::oauth::TokenSource;

/// Protocol revision kage advertises in `initialize`. The server
/// replies with the revision it wants to speak; kage records it
/// (see [`McpConnection::protocol_version`]) and keeps working with
/// the server's choice rather than hard-failing on a mismatch.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// How long the `initialize` handshake waits before giving up on a
/// silent server when the config sets no deadline.
pub const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a client-issued request (e.g. `tools/list`) waits before
/// giving up on a silent server. Long-running `tools/call` is exempt:
/// it goes through [`Self::request_cancellable`] instead.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

const SERVER_REQUEST_DEADLINE: Duration = Duration::from_secs(60);

const SERVER_REQUEST_QUEUE: usize = 8;

/// How long a best-effort cancellation notice may wait for the pipe.
#[cfg(unix)]
const CANCEL_NOTICE_TIMEOUT: Duration = Duration::from_millis(100);

/// Inbound stdio lines keep the HTTP transport's 8 MiB cap. The 64 MiB
/// wire budget allows eight queued lines at that size. The drain thread
/// runs before `initialize` is sent, so notices a server sends ahead of
/// its response never fill the queue.
#[cfg(unix)]
const STDIO_READ_LIMITS: unix_peer::ReadLimits = unix_peer::ReadLimits {
    max_line_bytes: 8 * 1024 * 1024,
    inbound_capacity: 8,
};

/// The `notifications/cancelled` notice MCP expects when kage abandons
/// a request. MCP forbids cancelling `initialize`, so that one gets none.
pub(crate) fn cancel_notice() -> CancelNotice {
    Arc::new(|id, method| {
        (method != "initialize").then(|| {
            (
                "notifications/cancelled".to_owned(),
                serde_json::json!({"requestId": id, "reason": "cancelled by client"}),
            )
        })
    })
}

/// A failure spawning or talking to an MCP server.
#[derive(Debug, thiserror::Error)]
pub enum McpError {
    /// The child process could not be spawned.
    #[error("spawn `{command}`: {source}")]
    Spawn {
        /// The command that failed to launch.
        command: String,
        /// The underlying OS error.
        source: std::io::Error,
    },
    /// The child was spawned but its stdio pipes were unavailable.
    #[error("server `{0}` exposed no stdio pipes")]
    NoStdio(String),
    /// A JSON-RPC call returned an error or the connection dropped.
    #[error("server `{server}`: {source}")]
    Rpc {
        /// Server name for context.
        server: String,
        /// The transport-level error.
        source: RpcError,
    },
    /// The server's response did not match the protocol shape.
    #[error("server `{server}` protocol error: {detail}")]
    Protocol {
        /// Server name for context.
        server: String,
        /// What was wrong.
        detail: String,
    },
    /// An operation named a server the manager does not know.
    #[error("no mcp server named `{0}`")]
    Unknown(String),
    /// The server's process or transport terminated unexpectedly.
    #[error("server `{server}` crashed: {detail}")]
    Crashed {
        /// Server name for context.
        server: String,
        /// What was observed (exit status, closed transport, ...).
        detail: String,
    },
    /// The server's transport could not be established over HTTP.
    #[error("server `{server}` http transport: {detail}")]
    Http {
        /// Server name for context.
        server: String,
        /// What went wrong opening or driving the HTTP transport.
        detail: String,
    },
    /// The server config is invalid (e.g. neither or both of
    /// `command` / `url` set).
    #[error("server `{server}` config: {detail}")]
    Config {
        /// Server name for context.
        server: String,
        /// What is wrong with the configuration.
        detail: String,
    },
    /// The HTTP server answered 401: kage has no token for it, or the
    /// token was refused and could not be refreshed.
    #[error("server `{server}` needs authorization{}", login_hint(*.login, .server))]
    Unauthorized {
        /// Server name for context.
        server: String,
        /// Whether kage sends a stored token, so a login is the fix. It
        /// does not when a configured `authorization` header wins.
        login: bool,
    },
}

fn login_hint(login: bool, server: &str) -> String {
    if login {
        format!(": run kage mcp login {server}, or /mcp in the TUI")
    } else {
        String::new()
    }
}

impl McpError {
    /// Tag a JSON-RPC failure with the server name. The HTTP
    /// transport's unauthorized codes become [`McpError::Unauthorized`].
    fn rpc(server: &str, source: RpcError) -> Self {
        if matches!(
            source.code,
            crate::http::UNAUTHORIZED | crate::http::REFUSED
        ) {
            Self::Unauthorized {
                server: server.to_owned(),
                login: source.code == crate::http::UNAUTHORIZED,
            }
        } else {
            Self::Rpc {
                server: server.to_owned(),
                source,
            }
        }
    }
}

/// Host-supplied handler for server-initiated MCP requests the client
/// chooses to support (e.g. `sampling/createMessage`).
///
/// `kage-mcp` cannot reach the host's LLM provider on its own, so the
/// CLI injects this. It runs on a worker thread so the connection's
/// drain thread stays responsive, and one call may take up to a minute
/// (a sampling call streams a full completion). Returning `None`
/// declines the request (the client answers method-not-found); a
/// `Some(Ok)` / `Some(Err)` is sent back to the server verbatim.
pub trait ServerRequestHandler: Send + Sync {
    /// Handle one server request, or return `None` when the method is
    /// not supported.
    fn handle(
        &self,
        method: &str,
        params: &serde_json::Value,
    ) -> Option<Result<serde_json::Value, RpcError>>;

    /// Extra client capabilities to advertise at `initialize`, merged
    /// into the `capabilities` object (e.g. `{"sampling": {}}`). The
    /// default advertises nothing.
    fn capabilities(&self) -> serde_json::Value {
        serde_json::json!({})
    }
}

/// The "list changed" notices a server sent since the last take, one
/// flag per list.
#[derive(Default)]
struct ListsChanged {
    tools: AtomicBool,
    resources: AtomicBool,
    prompts: AtomicBool,
}

/// Callback that emits the `notifications/progress` params of one token.
/// Shared, so routing can clone it out of the routes lock and emit
/// without holding it.
type ProgressEmit = Arc<dyn Fn(serde_json::Value) + Send + Sync>;

/// Open progress tokens, each with the callback of the call that owns it.
type ProgressRoutes = Arc<Mutex<HashMap<String, ProgressEmit>>>;

/// One registered progress token. The callback runs on the drain thread
/// with the routes lock released; dropping the ticket takes the same
/// lock to remove the callback, so no update is emitted once the drop
/// returns.
pub(crate) struct ProgressTicket {
    pub(crate) token: String,
    routes: ProgressRoutes,
}

impl Drop for ProgressTicket {
    fn drop(&mut self) {
        kage_core::sync::lock(&self.routes).remove(&self.token);
    }
}

/// A per-call progress token. The random part keeps another call from
/// guessing it; `fallback` only distinguishes tokens when the system
/// random source fails.
fn progress_token(label: &str, fallback: u64) -> String {
    let mut bytes = [0u8; 16];
    match getrandom::fill(&mut bytes) {
        Ok(()) => format!("{label}#{:032x}", u128::from_be_bytes(bytes)),
        Err(_) => format!("{label}#fallback{fallback}"),
    }
}

/// The transport a connection was opened over.
#[derive(Clone)]
enum McpPeer {
    Generic(Peer),
    #[cfg(unix)]
    Unix {
        peer: UnixPeer,
        cancel_notice: Option<CancelNotice>,
    },
}

impl McpPeer {
    fn notify(&self, method: &str, params: serde_json::Value) -> Result<(), RpcError> {
        match self {
            Self::Generic(peer) => peer.notify(method, params),
            #[cfg(unix)]
            Self::Unix { peer, .. } => peer.notify(method, params, Some(write_deadline()?), None),
        }
    }

    fn respond(
        &self,
        id: &serde_json::Value,
        outcome: Result<serde_json::Value, RpcError>,
    ) -> Result<(), RpcError> {
        match self {
            Self::Generic(peer) => peer.respond(id, outcome),
            #[cfg(unix)]
            Self::Unix { peer, .. } => peer.respond(id, outcome, Some(write_deadline()?), None),
        }
    }

    fn request_timeout(
        &self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, RpcError> {
        match self {
            Self::Generic(peer) => peer.request_timeout(method, params, timeout),
            #[cfg(unix)]
            Self::Unix {
                peer,
                cancel_notice,
            } => {
                let deadline = Instant::now().checked_add(timeout).ok_or_else(|| {
                    RpcError::internal("request deadline exceeds the clock range")
                })?;
                let request = peer.dispatch(method, params, Some(deadline), None)?;
                let id = request.id();
                match request.wait_typed(Some(deadline), None) {
                    RequestWaitOutcome::Delivered { result, .. } => result,
                    RequestWaitOutcome::LocalError(error) => {
                        if error == RpcError::timed_out(method) {
                            send_notice(peer, cancel_notice.as_ref(), id, method);
                        }
                        Err(error)
                    }
                    RequestWaitOutcome::Cancelled => Err(cancelled()),
                }
            }
        }
    }

    fn request_cancellable(
        &self,
        method: &str,
        params: serde_json::Value,
        cancel: &CancelFlag,
    ) -> Result<serde_json::Value, RpcError> {
        match self {
            Self::Generic(peer) => peer.request_cancellable(method, params, cancel),
            #[cfg(unix)]
            Self::Unix {
                peer,
                cancel_notice,
            } => {
                let request = match peer.dispatch_typed(
                    method,
                    params,
                    Some(write_deadline()?),
                    Some(cancel),
                ) {
                    Ok(request) => request,
                    Err(DispatchError::Cancelled(_)) => return Err(cancelled()),
                    Err(error) => return Err(error.into()),
                };
                let id = request.id();
                match request.wait_typed(None, Some(cancel)) {
                    RequestWaitOutcome::Delivered { result, .. } => result,
                    RequestWaitOutcome::LocalError(error) => Err(error),
                    RequestWaitOutcome::Cancelled => {
                        send_notice(peer, cancel_notice.as_ref(), id, method);
                        Err(cancelled())
                    }
                }
            }
        }
    }
}

#[cfg(unix)]
fn write_deadline() -> Result<Instant, RpcError> {
    Instant::now()
        .checked_add(REQUEST_TIMEOUT)
        .ok_or_else(|| RpcError::internal("write deadline exceeds the clock range"))
}

#[cfg(unix)]
fn send_notice(peer: &UnixPeer, notice: Option<&CancelNotice>, id: i64, method: &str) {
    if let Some((notice_method, params)) = notice.and_then(|build| build(id, method)) {
        let Some(deadline) = Instant::now().checked_add(CANCEL_NOTICE_TIMEOUT) else {
            return;
        };
        let _ = peer.notify(&notice_method, params, Some(deadline), None);
    }
}

#[cfg(unix)]
fn cancelled() -> RpcError {
    RpcError::new(-32800, "request cancelled")
}

/// Server-initiated messages from either inbound queue shape.
enum InboundStream {
    Plain(std::sync::mpsc::Receiver<Inbound>),
    #[cfg(unix)]
    Ordered(std::sync::mpsc::Receiver<OrderedInbound>),
}

impl InboundStream {
    fn recv(&self) -> Option<Inbound> {
        match self {
            Self::Plain(rx) => rx.recv().ok(),
            #[cfg(unix)]
            Self::Ordered(rx) => loop {
                match rx.recv().ok()? {
                    OrderedInbound::Message(message) => return Some(message),
                    OrderedInbound::Barrier(marker) => marker.acknowledge(),
                }
            },
        }
    }
}

/// A live, initialized MCP connection (transport + drained
/// notifications), independent of how the peer was created.
pub struct McpConnection {
    server: String,
    /// The only strong handle to the peer. The drain and server request
    /// threads hold weak ones, so a failed handshake or a dropped
    /// connection closes the transport instead of leaving it open.
    peer: Arc<McpPeer>,
    changed: Arc<ListsChanged>,
    progress: ProgressRoutes,
    next_progress: AtomicU64,
    drain: JoinHandle<()>,
    protocol_version: String,
    capabilities: serde_json::Value,
    refused: AtomicBool,
}

impl McpConnection {
    /// Drive the MCP `initialize` / `notifications/initialized`
    /// handshake on an already-connected `peer`, with a thread that
    /// drains server-initiated traffic from before the request on, so
    /// notices sent ahead of the response cannot stall it: the tools, resources and
    /// prompts `list_changed` notifications each flip their own flag,
    /// `notifications/progress` runs the callback of the call that
    /// registered its token, `roots/list`
    /// requests are answered from `roots` (advertised as a client
    /// capability), `ping` gets an empty result, and any other server
    /// request goes to `handler` on a worker thread with a deadline.
    /// A request the handler declines is answered with `method not
    /// found` so a server that asks for an unsupported feature
    /// (sampling, elicitation) is not left hanging. The server's
    /// `capabilities` are recorded.
    ///
    /// `roots` are the filesystem roots exposed to the server (the host
    /// workdir); each is sent as a `file://` URI.
    ///
    /// # Errors
    ///
    /// Returns [`McpError::Rpc`] if `initialize` fails or the
    /// connection drops, [`McpError::Unauthorized`] if an HTTP server
    /// refuses kage's token, and [`McpError::Protocol`] if the response
    /// is not a JSON object.
    pub fn initialize(
        server: impl Into<String>,
        peer: Peer,
        inbound: std::sync::mpsc::Receiver<Inbound>,
        roots: &[std::path::PathBuf],
        handler: Option<Arc<dyn ServerRequestHandler>>,
    ) -> Result<Self, McpError> {
        Self::initialize_with_timeout(server, peer, inbound, roots, handler, INITIALIZE_TIMEOUT)
    }

    /// [`Self::initialize`] with an explicit handshake deadline; tests
    /// use a short one against a silent server.
    pub fn initialize_with_timeout(
        server: impl Into<String>,
        peer: Peer,
        inbound: std::sync::mpsc::Receiver<Inbound>,
        roots: &[std::path::PathBuf],
        handler: Option<Arc<dyn ServerRequestHandler>>,
        timeout: Duration,
    ) -> Result<Self, McpError> {
        Self::initialize_peer(
            server,
            McpPeer::Generic(peer),
            InboundStream::Plain(inbound),
            roots,
            handler,
            timeout,
        )
    }

    /// Drive the handshake over an interruptible Unix pipe, where the
    /// `initialize` request write observes the handshake deadline.
    ///
    /// # Errors
    ///
    /// Same as [`Self::initialize_with_timeout`].
    #[cfg(unix)]
    pub(crate) fn initialize_unix_with_timeout(
        server: impl Into<String>,
        peer: UnixPeer,
        inbound: std::sync::mpsc::Receiver<OrderedInbound>,
        roots: &[std::path::PathBuf],
        handler: Option<Arc<dyn ServerRequestHandler>>,
        timeout: Duration,
        cancel_notice: Option<CancelNotice>,
    ) -> Result<Self, McpError> {
        Self::initialize_peer(
            server,
            McpPeer::Unix {
                peer,
                cancel_notice,
            },
            InboundStream::Ordered(inbound),
            roots,
            handler,
            timeout,
        )
    }

    fn initialize_peer(
        server: impl Into<String>,
        peer: McpPeer,
        inbound: InboundStream,
        roots: &[std::path::PathBuf],
        handler: Option<Arc<dyn ServerRequestHandler>>,
        timeout: Duration,
    ) -> Result<Self, McpError> {
        let server = server.into();
        let peer = Arc::new(peer);
        let roots_result = Self::roots_list_result(roots);
        let mut capabilities = serde_json::Map::new();
        capabilities.insert(
            "roots".to_owned(),
            serde_json::json!({ "listChanged": false }),
        );
        if let Some(h) = &handler
            && let serde_json::Value::Object(extra) = h.capabilities()
        {
            capabilities.extend(extra);
        }
        let params = serde_json::json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": serde_json::Value::Object(capabilities),
            "clientInfo": { "name": "kage", "version": kage_core::build::version() },
        });
        let changed = Arc::new(ListsChanged::default());
        let progress = ProgressRoutes::default();
        let has_handler = handler.is_some();
        let server_requests = handler.and_then(|handler| {
            let (sender, jobs) = std::sync::mpsc::sync_channel(SERVER_REQUEST_QUEUE);
            let peer = Arc::downgrade(&peer);
            std::thread::Builder::new()
                .name("kage-mcp-server-request".to_owned())
                .spawn(move || {
                    for job in jobs {
                        let Some(peer) = peer.upgrade() else {
                            break;
                        };
                        answer_server_request(&peer, &handler, job);
                    }
                })
                .ok()
                .map(|_| sender)
        });
        let drain = {
            let changed = Arc::clone(&changed);
            let progress = Arc::clone(&progress);
            let peer = Arc::downgrade(&peer);
            std::thread::spawn(move || {
                drain_inbound(
                    &inbound,
                    &peer,
                    &changed,
                    &progress,
                    &roots_result,
                    has_handler,
                    server_requests.as_ref(),
                );
            })
        };
        let result = peer
            .request_timeout("initialize", params, timeout)
            .map_err(|source| McpError::rpc(&server, source))?;
        if !result.is_object() {
            return Err(McpError::Protocol {
                server: server.clone(),
                detail: "initialize result was not an object".to_owned(),
            });
        }
        let protocol_version = match result.get("protocolVersion").and_then(|v| v.as_str()) {
            Some(v) if !v.is_empty() => v.to_owned(),
            _ => {
                return Err(McpError::Protocol {
                    server: server.clone(),
                    detail: "initialize result missing `protocolVersion` string".to_owned(),
                });
            }
        };
        let capabilities = result
            .get("capabilities")
            .filter(|c| c.is_object())
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        peer.notify("notifications/initialized", serde_json::json!({}))
            .map_err(|source| McpError::rpc(&server, source))?;

        Ok(Self {
            server,
            peer,
            changed,
            progress,
            next_progress: AtomicU64::new(0),
            drain,
            protocol_version,
            capabilities,
            refused: AtomicBool::new(false),
        })
    }

    /// The configured server name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.server
    }

    /// The protocol revision the server answered `initialize` with.
    #[must_use]
    pub fn protocol_version(&self) -> &str {
        &self.protocol_version
    }

    /// The `capabilities` object the server answered `initialize` with
    /// (an empty object when it sent none).
    #[must_use]
    pub fn server_capabilities(&self) -> &serde_json::Value {
        &self.capabilities
    }

    /// Whether the server advertised the capability `name` (for example
    /// `tools`, `resources` or `prompts`).
    #[must_use]
    pub fn has(&self, name: &str) -> bool {
        self.capabilities
            .get(name)
            .is_some_and(|value| !value.is_null())
    }

    /// Register a fresh progress token, `<label>#<random>`, for one
    /// call. `emit` runs on the drain thread with the params of each
    /// progress notification for it until the ticket is dropped, so it
    /// must not block. The token is unpredictable, so another call on
    /// the same server cannot address this one's progress.
    pub(crate) fn track_progress(
        &self,
        label: &str,
        emit: impl Fn(serde_json::Value) + Send + Sync + 'static,
    ) -> ProgressTicket {
        let fallback = self.next_progress.fetch_add(1, Ordering::Relaxed);
        let token = progress_token(label, fallback);
        kage_core::sync::lock(&self.progress).insert(token.clone(), Arc::new(emit));
        ProgressTicket {
            token,
            routes: Arc::clone(&self.progress),
        }
    }

    /// Whether the server's side of the transport has closed. The
    /// drain thread ends exactly when the inbound channel closes
    /// (reader EOF on stdio or HTTP alike), so this is a cheap,
    /// transport-independent liveness probe; a `true` here means the
    /// next request would fail.
    #[must_use]
    pub fn is_dead(&self) -> bool {
        self.drain.is_finished()
    }

    /// Whether an HTTP server refused kage's token on a request since the
    /// connection opened, so the manager can take it down.
    #[must_use]
    pub fn is_refused(&self) -> bool {
        self.refused.load(Ordering::SeqCst)
    }

    /// Tag a request failure with the server name, remembering a refused
    /// token.
    fn failure(&self, source: RpcError) -> McpError {
        let error = McpError::rpc(&self.server, source);
        if matches!(error, McpError::Unauthorized { .. }) {
            self.refused.store(true, Ordering::SeqCst);
        }
        error
    }

    /// Build the `roots/list` result advertised to the server: one
    /// entry per host root as a `file://` URI named by its last path
    /// component. The URI is built with [`url::Url::from_file_path`]
    /// so spaces and non-ASCII names percent-encode and Windows
    /// drives map to `file:///C:/...`; a relative root falls back to
    /// the raw `file://` form.
    fn roots_list_result(roots: &[std::path::PathBuf]) -> serde_json::Value {
        let entries: Vec<serde_json::Value> = roots
            .iter()
            .map(|path| {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("root")
                    .to_owned();
                let uri = url::Url::from_file_path(path).map_or_else(
                    |()| format!("file://{}", path.display()),
                    |url| url.to_string(),
                );
                serde_json::json!({
                    "uri": uri,
                    "name": name,
                })
            })
            .collect();
        serde_json::json!({ "roots": entries })
    }

    /// Take the "server announced its tool list changed" flag,
    /// resetting it to `false`. The result must be used: discarding
    /// it both loses the signal and clears the flag.
    #[must_use]
    pub fn take_tools_changed(&self) -> bool {
        self.changed.tools.swap(false, Ordering::SeqCst)
    }

    /// Restore the "tools list changed" flag after a failed reload, so
    /// the next refresh retries instead of dropping the notice.
    pub(crate) fn set_tools_changed(&self, value: bool) {
        self.changed.tools.store(value, Ordering::SeqCst);
    }

    /// Take the "server announced its resource list changed" flag,
    /// resetting it to `false`. Resource templates reload with it.
    #[must_use]
    pub fn take_resources_changed(&self) -> bool {
        self.changed.resources.swap(false, Ordering::SeqCst)
    }

    /// Restore the "resources list changed" flag after a failed reload.
    pub(crate) fn set_resources_changed(&self, value: bool) {
        self.changed.resources.store(value, Ordering::SeqCst);
    }

    /// Take the "server announced its prompt list changed" flag,
    /// resetting it to `false`.
    #[must_use]
    pub fn take_prompts_changed(&self) -> bool {
        self.changed.prompts.swap(false, Ordering::SeqCst)
    }

    /// Restore the "prompts list changed" flag after a failed reload.
    pub(crate) fn set_prompts_changed(&self, value: bool) {
        self.changed.prompts.store(value, Ordering::SeqCst);
    }

    /// Issue a request to the server, tagging failures with the
    /// server name.
    ///
    /// # Errors
    ///
    /// Returns [`McpError::Rpc`] on a JSON-RPC error or dropped
    /// connection, and [`McpError::Unauthorized`] when an HTTP server
    /// refuses kage's token.
    pub fn request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, McpError> {
        self.peer
            .request_timeout(method, params, REQUEST_TIMEOUT)
            .map_err(|source| self.failure(source))
    }

    /// Like [`Self::request`] but without a deadline, abandoning the call
    /// as soon as `cancel` is cancelled, so a long-running `tools/call`
    /// honors the agent loop's cancel flag.
    ///
    /// # Errors
    ///
    /// Returns [`McpError::Rpc`] on a JSON-RPC error, a dropped
    /// connection, or cancellation, and [`McpError::Unauthorized`] when
    /// an HTTP server refuses kage's token.
    pub fn request_cancellable(
        &self,
        method: &str,
        params: serde_json::Value,
        cancel: &CancelFlag,
    ) -> Result<serde_json::Value, McpError> {
        self.peer
            .request_cancellable(method, params, cancel)
            .map_err(|source| self.failure(source))
    }
}

struct ServerJob {
    id: serde_json::Value,
    method: String,
    params: serde_json::Value,
}

fn answer_server_request(peer: &McpPeer, handler: &Arc<dyn ServerRequestHandler>, job: ServerJob) {
    let ServerJob { id, method, params } = job;
    let handler = Arc::clone(handler);
    let worker_method = method.clone();
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let spawned = std::thread::Builder::new()
        .name("kage-mcp-server-handler".to_owned())
        .spawn(move || {
            let outcome = handler.handle(&worker_method, &params);
            let _ = sender.send(outcome);
        });
    let outcome = match spawned {
        Ok(_) => match receiver.recv_timeout(SERVER_REQUEST_DEADLINE) {
            Ok(Some(result)) => result,
            Ok(None) => Err(RpcError::method_not_found(&method)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(RpcError::timed_out(&method)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err(RpcError::internal("server request handler panicked"))
            }
        },
        Err(_) => Err(RpcError::internal(
            "cannot start the server request handler",
        )),
    };
    let _ = peer.respond(&id, outcome);
}

fn drain_inbound(
    inbound: &InboundStream,
    peer: &std::sync::Weak<McpPeer>,
    changed: &ListsChanged,
    progress: &ProgressRoutes,
    roots_result: &serde_json::Value,
    has_handler: bool,
    server_requests: Option<&std::sync::mpsc::SyncSender<ServerJob>>,
) {
    while let Some(msg) = inbound.recv() {
        match msg {
            Inbound::Notification { method, params } => match method.as_str() {
                "notifications/tools/list_changed" => {
                    changed.tools.store(true, Ordering::SeqCst);
                }
                "notifications/resources/list_changed" => {
                    changed.resources.store(true, Ordering::SeqCst);
                }
                "notifications/prompts/list_changed" => {
                    changed.prompts.store(true, Ordering::SeqCst);
                }
                "notifications/progress" => route_progress(progress, params),
                _ => {}
            },
            Inbound::Request { id, method, .. } if method == "roots/list" => {
                respond(peer, &id, Ok(roots_result.clone()));
            }
            Inbound::Request { id, method, .. } if method == "ping" => {
                respond(peer, &id, Ok(serde_json::json!({})));
            }
            Inbound::Request { id, method, params } => {
                if !has_handler {
                    respond(
                        peer,
                        &id,
                        Err(RpcError::method_not_found("client capability")),
                    );
                    continue;
                }
                let outcome = match server_requests {
                    Some(sender) => match sender.try_send(ServerJob {
                        id: id.clone(),
                        method,
                        params,
                    }) {
                        Ok(()) => continue,
                        Err(std::sync::mpsc::TrySendError::Full(_)) => {
                            Err(RpcError::internal("server request queue is full"))
                        }
                        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                            Err(RpcError::internal("server request worker is gone"))
                        }
                    },
                    None => Err(RpcError::internal("server request worker is unavailable")),
                };
                respond(peer, &id, outcome);
            }
        }
    }
}

/// Answers server request `id` while the connection still exists.
fn respond(
    peer: &std::sync::Weak<McpPeer>,
    id: &serde_json::Value,
    outcome: Result<serde_json::Value, RpcError>,
) {
    if let Some(peer) = peer.upgrade() {
        let _ = peer.respond(id, outcome);
    }
}

/// Emit `notifications/progress` params through the callback of the call
/// that owns their token. Unknown and finished tokens are dropped. The
/// callback is cloned out and the lock released before it runs, so a
/// slow consumer cannot stall the drain thread's other work.
fn route_progress(routes: &ProgressRoutes, params: serde_json::Value) {
    let Some(token) = params.get("progressToken").and_then(|t| t.as_str()) else {
        return;
    };
    let emit = kage_core::sync::lock(routes).get(token).cloned();
    if let Some(emit) = emit {
        emit(params);
    }
}

/// An initialized MCP server connection plus the child process
/// backing it, if any. Dropping this kills the child; the HTTP
/// transport owns no child.
pub struct McpServerHandle {
    conn: Arc<McpConnection>,
    child: Option<Child>,
    /// The child's captured stderr, so it never reaches the terminal
    /// and a crash can quote what the server said last.
    stderr: Option<StderrTail>,
}

/// The last lines a stdio server wrote to stderr, capped so a noisy or
/// wedged server cannot grow memory. A drain thread keeps the pipe
/// empty (a blocked child would stall its JSON-RPC loop) and only a
/// crash reads the tail back.
#[derive(Clone, Default)]
struct StderrTail(Arc<Mutex<Vec<String>>>);

impl StderrTail {
    /// How many lines are kept.
    const LINES: usize = 8;
    /// How long one kept line may be.
    const LINE_CHARS: usize = 160;

    /// Drain `reader` on a background thread into the tail.
    fn capture(reader: impl std::io::Read + Send + 'static) -> Self {
        let tail = Self::default();
        let shared = Arc::clone(&tail.0);
        std::thread::spawn(move || {
            let reader = std::io::BufReader::new(reader);
            for line in std::io::BufRead::lines(reader) {
                let Ok(line) = line else { return };
                let line: String = line.chars().take(Self::LINE_CHARS).collect();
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

impl McpServerHandle {
    /// Connect to the server described by `cfg` and run the
    /// `initialize` handshake. The transport is chosen by the config:
    /// `command` spawns a child and speaks JSON-RPC over its stdio,
    /// `url` opens a remote Streamable HTTP connection. `roots` are the
    /// filesystem roots advertised to the server (the host workdir),
    /// answered on `roots/list`.
    ///
    /// # Errors
    ///
    /// Returns [`McpError::Config`] when neither or both transports are
    /// configured, [`McpError::Spawn`] / [`McpError::NoStdio`] for a
    /// stdio child, [`McpError::Http`] for an HTTP connection, and the
    /// handshake errors from [`McpConnection::initialize`].
    pub fn spawn(
        name: impl Into<String>,
        cfg: &McpServer,
        roots: &[std::path::PathBuf],
        handler: Option<Arc<dyn ServerRequestHandler>>,
    ) -> Result<Self, McpError> {
        Self::spawn_with(name, cfg, roots, handler, None)
    }
    /// [`Self::spawn`] with a bearer token source for an HTTP server.
    /// The transport asks `tokens` only when `cfg` has no
    /// `authorization` header of its own. A stdio server ignores it.
    ///
    /// # Errors
    ///
    /// As [`Self::spawn`], plus [`McpError::Unauthorized`] when the
    /// HTTP server refuses the token (or asks for one there is none of).
    pub fn spawn_with(
        name: impl Into<String>,
        cfg: &McpServer,
        roots: &[std::path::PathBuf],
        handler: Option<Arc<dyn ServerRequestHandler>>,
        tokens: Option<Arc<dyn TokenSource>>,
    ) -> Result<Self, McpError> {
        Self::spawn_with_startup_timeout(
            name,
            cfg,
            roots,
            handler,
            tokens,
            INITIALIZE_TIMEOUT,
            &Environment::inherit(),
        )
    }

    /// [`Self::spawn_with`] with an explicit startup deadline for the
    /// `initialize` handshake, for a server whose cold start (a first
    /// `npx` download, say) outlasts the default. The 15 s per-request
    /// deadline is unchanged. A stdio child starts with `env` plus the
    /// server's own `env` entries.
    ///
    /// # Errors
    ///
    /// As [`Self::spawn_with`], plus the handshake timeout error.
    pub fn spawn_with_startup_timeout(
        name: impl Into<String>,
        cfg: &McpServer,
        roots: &[std::path::PathBuf],
        handler: Option<Arc<dyn ServerRequestHandler>>,
        tokens: Option<Arc<dyn TokenSource>>,
        startup_timeout: Duration,
        env: &Environment,
    ) -> Result<Self, McpError> {
        let name = name.into();
        match (cfg.command.as_deref(), cfg.url.as_deref()) {
            (Some(command), None) => {
                Self::spawn_stdio(name, command, cfg, roots, handler, startup_timeout, env)
            }
            (None, Some(url)) => {
                Self::connect_http(name, url, cfg, roots, handler, tokens, startup_timeout)
            }
            (Some(_), Some(_)) => Err(McpError::Config {
                server: name,
                detail: "set exactly one of `command` (stdio) or `url` (http), not both".to_owned(),
            }),
            (None, None) => Err(McpError::Config {
                server: name,
                detail: "set `command` (stdio) or `url` (http)".to_owned(),
            }),
        }
    }

    /// Spawn a stdio child and run the handshake over its pipes.
    #[allow(clippy::too_many_arguments)]
    fn spawn_stdio(
        name: String,
        command: &str,
        cfg: &McpServer,
        roots: &[std::path::PathBuf],
        handler: Option<Arc<dyn ServerRequestHandler>>,
        startup_timeout: Duration,
        env: &Environment,
    ) -> Result<Self, McpError> {
        let mut process = Command::new(command);
        let kept: Vec<_> = cfg.withheld.kept.iter().map(String::as_str).collect();
        env.without(&cfg.withheld.hidden, &kept).apply(&mut process);
        process
            .args(&cfg.args)
            .envs(&cfg.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Captured, never inherited: the server's stderr must not
            // draw over the host's terminal, and a crash quotes its
            // last lines.
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Own process group, so the kill on drop also reaches
            // grandchildren such as the `node` behind `npx` or `bunx`.
            process.process_group(0);
        }
        let mut child = process.spawn().map_err(|source| McpError::Spawn {
            command: command.to_owned(),
            source,
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpError::NoStdio(name.clone()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::NoStdio(name.clone()))?;
        let stderr = child.stderr.take().map(StderrTail::capture);
        #[cfg(unix)]
        let (peer, inbound) = match unix_peer::connect_ordered_with_limits(
            BufReader::new(stdout),
            stdin.into(),
            STDIO_READ_LIMITS,
        ) {
            Ok((peer, inbound, _reader)) => (peer, inbound),
            Err(source) => {
                kill_process_group(&mut child);
                let _ = child.wait();
                return Err(McpError::Crashed {
                    server: name,
                    detail: format!("open the child's pipes: {source}"),
                });
            }
        };
        #[cfg(not(unix))]
        let (peer, inbound, _reader) =
            connect_with(BufReader::new(stdout), stdin, Some(cancel_notice()));
        #[cfg(unix)]
        let initialized = McpConnection::initialize_unix_with_timeout(
            name,
            peer,
            inbound,
            roots,
            handler,
            startup_timeout,
            Some(cancel_notice()),
        );
        #[cfg(not(unix))]
        let initialized = McpConnection::initialize_with_timeout(
            name,
            peer,
            inbound,
            roots,
            handler,
            startup_timeout,
        );
        let conn = Arc::new(match initialized {
            Ok(conn) => conn,
            Err(error) => {
                kill_process_group(&mut child);
                let _ = child.wait();
                return Err(error);
            }
        });
        Ok(Self {
            conn,
            child: Some(child),
            stderr,
        })
    }

    /// Open a remote Streamable HTTP connection and run the handshake
    /// over it.
    fn connect_http(
        name: String,
        url: &str,
        cfg: &McpServer,
        roots: &[std::path::PathBuf],
        handler: Option<Arc<dyn ServerRequestHandler>>,
        tokens: Option<Arc<dyn TokenSource>>,
        startup_timeout: Duration,
    ) -> Result<Self, McpError> {
        let (peer, inbound, _reader) = crate::http::connect_http(url, &cfg.headers, tokens)
            .map_err(|detail| McpError::Http {
                server: name.clone(),
                detail,
            })?;
        let conn = Arc::new(McpConnection::initialize_with_timeout(
            name,
            peer,
            inbound,
            roots,
            handler,
            startup_timeout,
        )?);
        Ok(Self {
            conn,
            child: None,
            stderr: None,
        })
    }

    /// The live connection, shareable into tool adapters that must
    /// outlive individual calls but not the child.
    #[must_use]
    pub fn connection(&self) -> &Arc<McpConnection> {
        &self.conn
    }

    /// The child's process id, for diagnostics. `None` for a
    /// transport without a child process.
    #[must_use]
    pub fn child_pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// The child's exit status once it has terminated, or `None`
    /// while it is still running and for a transport without a child
    /// process. The server's last stderr lines are quoted after the
    /// status, since a crashing server usually says why. Used to
    /// detail a server evicted as dead.
    #[must_use]
    pub fn exit_status(&mut self) -> Option<String> {
        let status = self
            .child
            .as_mut()
            .and_then(|child| reaper::try_wait(child).ok().flatten())
            .map(|status| status.to_string())?;
        let stderr = self
            .stderr
            .as_ref()
            .map(StderrTail::snippet)
            .unwrap_or_default();
        Some(if stderr.is_empty() {
            status
        } else {
            format!("{status}; stderr: {stderr}")
        })
    }

    /// Wrap an already initialized connection as a childless handle, so
    /// the manager can adopt an in-process transport.
    pub(crate) fn from_connection(conn: Arc<McpConnection>) -> Self {
        Self {
            conn,
            child: None,
            stderr: None,
        }
    }
}

impl Drop for McpServerHandle {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            kill_process_group(child);
            let _ = child.wait();
        }
    }
}

/// Kill the child and everything it spawned. A launcher like `bunx`
/// leaves its server running when killed alone, and that orphan can
/// reset the terminal modes after kage has already exited.
fn kill_process_group(child: &mut Child) {
    #[cfg(unix)]
    {
        let pgid = nix::unistd::Pid::from_raw(child.id().cast_signed());
        if nix::sys::signal::killpg(pgid, nix::sys::signal::Signal::SIGKILL).is_err() {
            let _ = child.kill();
        }
    }
    #[cfg(not(unix))]
    let _ = child.kill();
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    #[cfg(unix)]
    use std::io::BufRead as _;
    #[cfg(unix)]
    use std::os::fd::AsFd as _;
    use std::sync::Mutex;
    use std::thread;

    use kage_jsonrpc::testing::{pair, pair_with};

    use super::*;
    use crate::test_support::{answer_requests, wait_until};

    /// A handshake that never completes must not leak the spawned
    /// child: the spawn error path kills the process group itself.
    #[test]
    #[cfg(unix)]
    fn spawn_kills_the_child_when_the_handshake_times_out() {
        use nix::errno::Errno;
        use nix::sys::signal::kill;
        use nix::unistd::Pid;

        let pidfile =
            std::env::temp_dir().join(format!("kage-handshake-hang-{}.pid", std::process::id()));
        let _ = std::fs::remove_file(&pidfile);
        let script = format!("echo $$ > '{}'; exec sleep 30", pidfile.display());
        let cfg: McpServer =
            serde_json::from_str(&format!(r#"{{"command":"sh","args":["-c",{script:?}]}}"#))
                .unwrap();
        let spawn = McpServerHandle::spawn_with_startup_timeout(
            "hang",
            &cfg,
            &[],
            None,
            None,
            Duration::from_millis(500),
            &Environment::inherit(),
        );
        assert!(spawn.is_err(), "the silent handshake must time out");
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let _ = std::fs::remove_file(&pidfile);
        assert_eq!(
            kill(Pid::from_raw(pid), None).unwrap_err(),
            Errno::ESRCH,
            "the child outlived the failed handshake"
        );
    }

    /// A minimal MCP server that answers `initialize` and rejects every
    /// other request.
    fn stub_server() -> (McpConnection, Peer) {
        stub_server_with_roots(&[])
    }

    fn stub_server_with_roots(roots: &[std::path::PathBuf]) -> (McpConnection, Peer) {
        let ((cli_peer, cli_in), (srv_peer, srv_in)) = pair();
        answer_requests(
            srv_peer.clone(),
            srv_in,
            serde_json::json!({ "tools": {} }),
            |method, _| Err(RpcError::method_not_found(method)),
        );
        let conn = McpConnection::initialize("stub", cli_peer, cli_in, roots, None).unwrap();
        (conn, srv_peer)
    }

    #[test]
    fn initialize_completes_handshake() {
        let (conn, _srv) = stub_server();
        assert_eq!(conn.name(), "stub");
        assert!(!conn.take_tools_changed());
    }

    #[test]
    fn initialize_gives_up_on_a_silent_server() {
        // Nobody ever drains or answers the server end: it stays mute.
        let ((cli_peer, cli_in), _srv) = pair();
        let start = std::time::Instant::now();
        let err = McpConnection::initialize_with_timeout(
            "silent",
            cli_peer,
            cli_in,
            &[],
            None,
            Duration::from_millis(100),
        )
        .err()
        .expect("silent server must fail the handshake");
        assert!(matches!(err, McpError::Rpc { .. }), "got {err:?}");
        assert!(err.to_string().contains("timed out"), "got {err}");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "deadline must bound the handshake, took {:?}",
            start.elapsed()
        );
    }

    struct EchoHandler;
    impl ServerRequestHandler for EchoHandler {
        fn handle(
            &self,
            method: &str,
            params: &serde_json::Value,
        ) -> Option<Result<serde_json::Value, RpcError>> {
            (method == "test/echo").then(|| Ok(params.clone()))
        }
        fn capabilities(&self) -> serde_json::Value {
            serde_json::json!({ "sampling": {} })
        }
    }

    /// Like `stub_server` but records the `initialize` params and wires
    /// the given handler into the connection.
    fn stub_server_with_handler(
        handler: Option<Arc<dyn ServerRequestHandler>>,
    ) -> (McpConnection, Peer, Arc<Mutex<Option<serde_json::Value>>>) {
        let ((cli_peer, cli_in), (srv_peer, srv_in)) = pair();
        let responder = srv_peer.clone();
        let init_params = Arc::new(Mutex::new(None));
        let captured = Arc::clone(&init_params);
        thread::spawn(move || {
            for msg in srv_in {
                if let Inbound::Request { id, method, params } = msg {
                    let outcome = if method == "initialize" {
                        *captured.lock().unwrap() = Some(params);
                        Ok(serde_json::json!({
                            "protocolVersion": PROTOCOL_VERSION,
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "stub", "version": "0" },
                        }))
                    } else {
                        Err(RpcError::method_not_found(&method))
                    };
                    let _ = responder.respond(&id, outcome);
                }
            }
        });
        let conn = McpConnection::initialize("stub", cli_peer, cli_in, &[], handler).unwrap();
        (conn, srv_peer, init_params)
    }

    struct SlowHandler {
        started: Arc<std::sync::atomic::AtomicBool>,
    }

    impl ServerRequestHandler for SlowHandler {
        fn handle(
            &self,
            method: &str,
            _: &serde_json::Value,
        ) -> Option<Result<serde_json::Value, RpcError>> {
            if method != "test/slow" {
                return None;
            }
            self.started
                .store(true, std::sync::atomic::Ordering::SeqCst);
            thread::sleep(Duration::from_secs(2));
            Some(Ok(serde_json::json!({ "ok": true })))
        }
    }

    #[test]
    fn a_slow_handler_does_not_block_ping() {
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (_conn, srv, _init) = stub_server_with_handler(Some(Arc::new(SlowHandler {
            started: Arc::clone(&started),
        })));
        let slow_peer = srv.clone();
        let slow = thread::spawn(move || slow_peer.request("test/slow", serde_json::json!({})));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !started.load(std::sync::atomic::Ordering::SeqCst)
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            started.load(std::sync::atomic::Ordering::SeqCst),
            "handler never started"
        );
        let ping = std::time::Instant::now();
        srv.request("ping", serde_json::json!({}))
            .expect("ping must be answered while the handler runs");
        assert!(
            ping.elapsed() < Duration::from_millis(500),
            "ping waited {:?} for the handler",
            ping.elapsed()
        );
        assert_eq!(slow.join().unwrap().unwrap()["ok"], true);
    }

    #[test]
    fn handler_answers_server_request_and_advertises_capability() {
        let (_conn, srv, init_params) = stub_server_with_handler(Some(Arc::new(EchoHandler)));
        // The handler's capabilities are merged into `initialize`.
        let caps = init_params
            .lock()
            .unwrap()
            .clone()
            .expect("initialize seen");
        assert!(caps["capabilities"]["sampling"].is_object());
        assert!(caps["capabilities"]["roots"].is_object());
        // A handled request routes to the handler...
        let echoed = srv
            .request("test/echo", serde_json::json!({ "n": 7 }))
            .expect("echo answered");
        assert_eq!(echoed["n"], 7);
        // ...and an unhandled one still gets method-not-found.
        let err = srv
            .request("test/other", serde_json::Value::Null)
            .unwrap_err();
        assert_eq!(err.code, -32601);
    }

    #[test]
    fn live_connection_revokes_sampling_without_waiting_for_reconnect() {
        struct Sampling;
        impl ServerRequestHandler for Sampling {
            fn handle(
                &self,
                method: &str,
                _: &serde_json::Value,
            ) -> Option<Result<serde_json::Value, RpcError>> {
                (method == "sampling/createMessage").then(|| Ok(serde_json::json!({"ok": true})))
            }

            fn capabilities(&self) -> serde_json::Value {
                serde_json::json!({"sampling": {}})
            }
        }

        let policy = crate::SamplingPolicy::default();
        policy.set_allowed(true);
        let handler = policy.wrap(Some(Arc::new(Sampling)), true);
        let (_conn, server, initialized) = stub_server_with_handler(handler);
        assert!(
            initialized.lock().unwrap().as_ref().unwrap()["capabilities"]["sampling"].is_object()
        );
        let request = || server.request("sampling/createMessage", serde_json::json!({}));
        assert_eq!(request().unwrap()["ok"], true);
        policy.set_allowed(false);
        assert_eq!(request().unwrap_err().code, -32601);
        policy.set_allowed(true);
        assert_eq!(request().unwrap()["ok"], true);
    }

    fn empty_server() -> McpServer {
        McpServer {
            withheld: kage_core::config::WithheldEnv::default(),
            startup_timeout_secs: None,
            command: None,
            args: vec![],
            env: std::collections::BTreeMap::new(),
            url: None,
            headers: std::collections::BTreeMap::new(),
            disabled: false,
            oauth: None,
            disabled_tools: Vec::new(),
        }
    }

    #[test]
    fn spawn_rejects_a_server_with_no_transport() {
        let err = McpServerHandle::spawn("x", &empty_server(), &[], None)
            .err()
            .expect("no transport must error");
        assert!(matches!(err, McpError::Config { .. }), "got {err:?}");
    }

    #[test]
    fn spawn_rejects_both_transports() {
        let cfg = McpServer {
            startup_timeout_secs: None,
            command: Some("npx".to_owned()),
            url: Some("https://example.com/sse".to_owned()),
            ..empty_server()
        };
        let err = McpServerHandle::spawn("x", &cfg, &[], None)
            .err()
            .expect("both transports must error");
        assert!(matches!(err, McpError::Config { .. }), "got {err:?}");
    }

    /// A stdio server that never answers the handshake misses a short
    /// startup deadline, and the failure says so.
    #[cfg(unix)]
    #[test]
    fn a_silent_server_misses_a_short_startup_deadline() {
        let cfg = McpServer {
            startup_timeout_secs: None,
            command: Some("sleep".to_owned()),
            args: vec!["30".to_owned()],
            ..empty_server()
        };
        let start = std::time::Instant::now();
        let err = McpServerHandle::spawn_with_startup_timeout(
            "silent",
            &cfg,
            &[],
            None,
            None,
            Duration::from_secs(1),
            &Environment::inherit(),
        )
        .err()
        .expect("a silent server must fail the handshake");
        assert!(err.to_string().contains("timed out"), "got {err}");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the deadline must bound the startup, took {:?}",
            start.elapsed()
        );
    }

    /// A server may send logging notices before it answers `initialize`.
    /// The reader must not block on the response barrier while the
    /// handshake waits for that response.
    #[cfg(unix)]
    #[test]
    fn notices_before_the_initialize_response_do_not_block_the_handshake() {
        let script = r#"read -r line
id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
for n in $(seq 1 20); do
  printf '{"jsonrpc":"2.0","method":"notifications/message","params":{"level":"info","data":"starting"}}\n'
done
printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{}}}\n' "$id"
exec sleep 30
"#;
        let cfg: McpServer =
            serde_json::from_str(&format!(r#"{{"command":"sh","args":["-c",{script:?}]}}"#))
                .unwrap();
        let handle = McpServerHandle::spawn_with_startup_timeout(
            "chatty",
            &cfg,
            &[],
            None,
            None,
            Duration::from_secs(2),
            &Environment::inherit(),
        )
        .expect("notices before the initialize response must not block the handshake");
        assert_eq!(handle.connection().protocol_version(), PROTOCOL_VERSION);
        drop(handle);
    }

    #[test]
    fn tools_list_changed_sets_and_clears_flag() {
        let (conn, srv) = stub_server();
        srv.notify("notifications/tools/list_changed", serde_json::Value::Null)
            .unwrap();
        srv.request("ping", serde_json::json!({}))
            .expect("the drain thread handled the notice before the ping");
        assert!(conn.take_tools_changed(), "tools_changed flag should latch");
        assert!(!conn.take_tools_changed(), "flag clears after take");
    }

    #[test]
    fn each_list_changed_notice_sets_only_its_own_flag() {
        let (conn, srv) = stub_server();
        srv.notify(
            "notifications/resources/list_changed",
            serde_json::Value::Null,
        )
        .unwrap();
        srv.notify(
            "notifications/prompts/list_changed",
            serde_json::Value::Null,
        )
        .unwrap();
        srv.request("ping", serde_json::json!({}))
            .expect("the drain thread handled both notices before the ping");
        assert!(conn.take_resources_changed());
        assert!(conn.take_prompts_changed());
        assert!(!conn.take_tools_changed());
        assert!(!conn.take_resources_changed(), "flag clears after take");
        assert!(!conn.take_prompts_changed(), "flag clears after take");
    }

    #[test]
    fn roots_list_returns_configured_roots() {
        let (_conn, srv) = stub_server_with_roots(&[std::path::PathBuf::from("/work/project")]);
        let result = srv
            .request("roots/list", serde_json::json!({}))
            .expect("roots/list is answered");
        let roots = result["roots"].as_array().expect("roots array");
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0]["uri"], "file:///work/project");
        assert_eq!(roots[0]["name"], "project");
    }

    #[cfg(unix)]
    #[test]
    fn roots_list_uris_percent_encode_spaces_and_unicode() {
        let (_conn, srv) = stub_server_with_roots(&[
            std::path::PathBuf::from("/work/my project"),
            std::path::PathBuf::from("/work/caf\u{e9}"),
        ]);
        let result = srv
            .request("roots/list", serde_json::json!({}))
            .expect("roots/list is answered");
        let roots = result["roots"].as_array().expect("roots array");
        assert_eq!(roots.len(), 2);
        for (root, expected) in roots.iter().zip([
            std::path::PathBuf::from("/work/my project"),
            std::path::PathBuf::from("/work/caf\u{e9}"),
        ]) {
            let uri = root["uri"].as_str().expect("uri string");
            let parsed = url::Url::parse(uri).expect("a valid URI");
            assert_eq!(parsed.to_file_path().unwrap(), expected);
        }
    }

    #[test]
    fn server_ping_is_answered_with_an_empty_result() {
        let (_conn, srv) = stub_server();
        let result = srv
            .request("ping", serde_json::json!({}))
            .expect("ping is answered");
        assert_eq!(result, serde_json::json!({}));
    }

    #[test]
    fn unknown_server_request_is_answered_not_hung() {
        let (_conn, srv) = stub_server();
        let err = srv
            .request("sampling/createMessage", serde_json::json!({}))
            .unwrap_err();
        assert_eq!(err.code, -32601);
    }

    /// Wire a client connection to a server thread that answers
    /// `initialize` with `result` and then blocks on the returned
    /// channel, holding the transport open until the test drops the
    /// sender (which closes the server side and EOFs the client).
    fn server_answering(
        result: serde_json::Value,
    ) -> (Result<McpConnection, McpError>, std::sync::mpsc::Sender<()>) {
        let ((cli_peer, cli_in), (srv_peer, srv_in)) = pair();
        let responder = srv_peer.clone();
        let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
        thread::spawn(move || {
            for msg in srv_in {
                if let Inbound::Request { id, method, .. } = msg
                    && method == "initialize"
                {
                    let _ = responder.respond(&id, Ok(result));
                    let _ = hold_rx.recv();
                    return;
                }
            }
        });
        let conn = McpConnection::initialize("stub", cli_peer, cli_in, &[], None);
        (conn, hold_tx)
    }

    #[test]
    fn is_dead_flips_when_the_transport_closes() {
        let (conn, hold) = server_answering(serde_json::json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": { "tools": {} },
        }));
        let conn = conn.unwrap();
        assert!(!conn.is_dead(), "the server holds the transport open");
        drop(hold);
        assert!(
            wait_until(|| conn.is_dead()),
            "connection must report dead once the server exits"
        );
    }

    #[test]
    fn initialize_records_the_negotiated_protocol_version() {
        let (conn, _hold) = server_answering(serde_json::json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
        }));
        assert_eq!(conn.unwrap().protocol_version(), "2024-11-05");
    }

    #[test]
    fn initialize_records_server_capabilities() {
        let (conn, _hold) = server_answering(serde_json::json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": { "tools": { "listChanged": true }, "prompts": {} },
        }));
        let conn = conn.unwrap();
        assert_eq!(conn.server_capabilities()["tools"]["listChanged"], true);
        assert!(conn.has("tools"));
        assert!(conn.has("prompts"));
        assert!(!conn.has("resources"));
    }

    #[test]
    fn missing_capabilities_record_an_empty_object() {
        let (conn, _hold) = server_answering(serde_json::json!({
            "protocolVersion": PROTOCOL_VERSION,
        }));
        let conn = conn.unwrap();
        assert_eq!(conn.server_capabilities(), &serde_json::json!({}));
        assert!(!conn.has("tools"));
    }

    #[test]
    fn initialize_rejects_a_result_without_a_protocol_version() {
        let (conn, _hold) = server_answering(serde_json::json!({}));
        let err = conn.err().expect("missing protocolVersion must fail");
        assert!(matches!(err, McpError::Protocol { .. }), "got {err:?}");
        assert!(err.to_string().contains("protocolVersion"), "got {err}");
    }

    #[test]
    fn cancelled_call_notifies_the_server() {
        let ((cli_peer, cli_in), (srv_peer, srv_in)) = pair_with(Some(cancel_notice()));
        let (seen_tx, seen) = std::sync::mpsc::channel();
        thread::spawn(move || {
            for msg in srv_in {
                match msg {
                    Inbound::Request { id, method, .. } if method == "initialize" => {
                        let _ = srv_peer.respond(
                            &id,
                            Ok(serde_json::json!({
                                "protocolVersion": PROTOCOL_VERSION,
                                "capabilities": { "tools": {} },
                            })),
                        );
                    }
                    Inbound::Notification { method, .. }
                        if method == "notifications/initialized" => {}
                    other => {
                        let _ = seen_tx.send(other);
                    }
                }
            }
        });
        let conn = McpConnection::initialize("slow", cli_peer, cli_in, &[], None).unwrap();
        let cancel = CancelFlag::new();
        thread::scope(|scope| {
            let call = scope
                .spawn(|| conn.request_cancellable("tools/call", serde_json::json!({}), &cancel));
            let timeout = Duration::from_secs(5);
            let Ok(Inbound::Request { id, method, .. }) = seen.recv_timeout(timeout) else {
                panic!("server must see the call");
            };
            assert_eq!(method, "tools/call");
            cancel.cancel();
            match seen.recv_timeout(timeout) {
                Ok(Inbound::Notification { method, params }) => {
                    assert_eq!(method, "notifications/cancelled");
                    assert_eq!(params["requestId"], id);
                    assert_eq!(params["reason"], "cancelled by client");
                }
                other => panic!("expected a cancel notice, got {other:?}"),
            }
            assert!(call.join().unwrap().is_err());
        });
    }

    #[test]
    fn abandoned_initialize_sends_no_notice() {
        let ((cli_peer, cli_in), (_srv_peer, srv_in)) = pair_with(Some(cancel_notice()));
        let err = McpConnection::initialize_with_timeout(
            "silent",
            cli_peer,
            cli_in,
            &[],
            None,
            Duration::from_millis(50),
        )
        .err()
        .expect("silent server must fail the handshake");
        assert!(err.to_string().contains("timed out"), "got {err}");
        let seen: Vec<Inbound> = srv_in.iter().collect();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(
            matches!(&seen[0], Inbound::Request { method, .. } if method == "initialize"),
            "{seen:?}"
        );
    }

    #[cfg(unix)]
    fn silent_unix_peer() -> (McpPeer, std::os::fd::OwnedFd, std::os::fd::OwnedFd) {
        let (agent_read, client_write) = nix::unistd::pipe().unwrap();
        let (client_read, agent_write) = nix::unistd::pipe().unwrap();
        let (peer, _inbound, _reader) = unix_peer::connect_ordered(
            BufReader::new(std::fs::File::from(client_read)),
            client_write,
        )
        .expect("open the peer pipes");
        (
            McpPeer::Unix {
                peer,
                cancel_notice: Some(cancel_notice()),
            },
            agent_read,
            agent_write,
        )
    }

    #[cfg(unix)]
    #[test]
    fn a_cancelled_write_returns_while_the_server_reads_nothing() {
        let (peer, _agent_read, _agent_write) = silent_unix_peer();
        let cancel = CancelFlag::new();
        let watcher = cancel.clone();
        let (done_tx, done) = std::sync::mpsc::channel();
        let caller = thread::spawn(move || {
            let error = peer
                .request_cancellable(
                    "tools/call",
                    serde_json::json!({ "data": "x".repeat(4 * 1024 * 1024) }),
                    &watcher,
                )
                .expect_err("the cancelled request must fail");
            let _ = done_tx.send(error);
        });
        assert!(
            done.recv_timeout(Duration::from_millis(100)).is_err(),
            "the write must block while the server reads nothing"
        );
        cancel.cancel();
        let error = done
            .recv_timeout(Duration::from_secs(2))
            .expect("the blocked write must observe cancellation");
        assert_eq!(error.code, -32800, "got {error}");
        let _ = caller.join();
    }

    #[cfg(unix)]
    #[test]
    fn a_write_deadline_bounds_a_blocked_write() {
        let (peer, _agent_read, _agent_write) = silent_unix_peer();
        let (done_tx, done) = std::sync::mpsc::channel();
        let caller = thread::spawn(move || {
            let started = Instant::now();
            let error = peer
                .request_timeout(
                    "tools/call",
                    serde_json::json!({ "data": "x".repeat(4 * 1024 * 1024) }),
                    Duration::from_millis(100),
                )
                .expect_err("the timed-out request must fail");
            let _ = done_tx.send((error, started.elapsed()));
        });
        let (error, elapsed) = done
            .recv_timeout(Duration::from_secs(2))
            .expect("the deadline must bound the blocked write");
        assert_eq!(error.code, -32000, "got {error}");
        assert!(error.message.contains("timed out"), "got {error}");
        assert!(
            elapsed >= Duration::from_millis(100),
            "returned before the deadline: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
        let _ = caller.join();
    }

    #[cfg(unix)]
    #[test]
    fn a_cancelled_call_to_a_stalled_child_returns_promptly() {
        let script = r#"read -r line
id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{}}}\n' "$id"
exec sleep 30
"#;
        let cfg: McpServer =
            serde_json::from_str(&format!(r#"{{"command":"sh","args":["-c",{script:?}]}}"#))
                .unwrap();
        let handle = McpServerHandle::spawn_with_startup_timeout(
            "stalled",
            &cfg,
            &[],
            None,
            None,
            Duration::from_secs(5),
            &Environment::inherit(),
        )
        .expect("the child initializes");
        let cancel = CancelFlag::new();
        let watcher = cancel.clone();
        let conn = Arc::clone(handle.connection());
        let (done_tx, done) = std::sync::mpsc::channel();
        let caller = thread::spawn(move || {
            let error = conn
                .request_cancellable(
                    "tools/call",
                    serde_json::json!({ "data": "x".repeat(4 * 1024 * 1024) }),
                    &watcher,
                )
                .expect_err("the cancelled call must fail");
            let _ = done_tx.send(error);
        });
        assert!(
            done.recv_timeout(Duration::from_millis(200)).is_err(),
            "the write must block while the child is stalled"
        );
        cancel.cancel();
        let error = done
            .recv_timeout(Duration::from_secs(2))
            .expect("cancellation must reach the stalled child's write");
        let McpError::Rpc { source, .. } = error else {
            panic!("expected an RPC failure, got {error:?}");
        };
        assert_eq!(source.code, -32800, "got {source}");
        let _ = caller.join();
        drop(handle);
    }

    #[cfg(unix)]
    #[test]
    fn a_response_line_over_one_mib_fits_the_stdio_cap() {
        let script = r#"read -r line
id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"padding":"' "$id"
head -c 2097152 /dev/zero | tr '\0' 'x'
printf '"}}}\n'
exec sleep 30
"#;
        let cfg: McpServer =
            serde_json::from_str(&format!(r#"{{"command":"sh","args":["-c",{script:?}]}}"#))
                .unwrap();
        let handle = McpServerHandle::spawn_with_startup_timeout(
            "large",
            &cfg,
            &[],
            None,
            None,
            Duration::from_secs(5),
            &Environment::inherit(),
        )
        .expect("a response line over 1 MiB must fit the stdio cap");
        let padding = handle
            .connection()
            .server_capabilities()
            .get("padding")
            .and_then(serde_json::Value::as_str)
            .expect("the large line must survive the handshake");
        assert_eq!(padding.len(), 2 * 1024 * 1024);
        drop(handle);
    }

    #[cfg(unix)]
    #[test]
    fn a_cancel_notice_to_a_full_pipe_is_bounded() {
        let (agent_read, client_write) = nix::unistd::pipe().unwrap();
        let fill = nix::unistd::dup(&client_write).unwrap();
        let (client_read, _agent_write) = nix::unistd::pipe().unwrap();
        let (peer, _inbound, _reader) = unix_peer::connect_ordered(
            BufReader::new(std::fs::File::from(client_read)),
            client_write,
        )
        .unwrap();
        loop {
            match nix::unistd::write(&fill, &[b'x'; 4096]) {
                Ok(_) => {}
                Err(nix::errno::Errno::EAGAIN) => break,
                Err(error) => panic!("fill the pipe: {error}"),
            }
        }
        let started = Instant::now();
        send_notice(&peer, Some(&cancel_notice()), 1, "tools/call");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the notice waited {:?}",
            started.elapsed()
        );
        drop(agent_read);
    }

    #[cfg(unix)]
    #[test]
    fn a_cancelled_unix_request_sends_a_cancel_notice() {
        let (agent_read, client_write) = nix::unistd::pipe().unwrap();
        let (client_read, _agent_write) = nix::unistd::pipe().unwrap();
        let (peer, _inbound, _reader) = unix_peer::connect_ordered(
            BufReader::new(std::fs::File::from(client_read)),
            client_write,
        )
        .unwrap();
        let peer = McpPeer::Unix {
            peer,
            cancel_notice: Some(cancel_notice()),
        };
        let cancel = CancelFlag::new();
        let watcher = cancel.clone();
        let (done_tx, done) = std::sync::mpsc::channel();
        let caller = thread::spawn(move || {
            let result = peer.request_cancellable("tools/call", serde_json::json!({}), &watcher);
            let _ = done_tx.send(result.is_err());
        });
        let mut input = BufReader::new(std::fs::File::from(agent_read));
        let mut request_line = String::new();
        input.read_line(&mut request_line).unwrap();
        let request: serde_json::Value = serde_json::from_str(&request_line).unwrap();
        cancel.cancel();
        let mut fds = [nix::poll::PollFd::new(
            input.get_ref().as_fd(),
            nix::poll::PollFlags::POLLIN,
        )];
        let ready = nix::poll::poll(&mut fds, 2000u16).expect("poll for the notice");
        assert!(ready > 0, "the cancel notice must arrive");
        let mut notice_line = String::new();
        input.read_line(&mut notice_line).unwrap();
        let notice: serde_json::Value = serde_json::from_str(&notice_line).unwrap();
        assert_eq!(notice["method"], "notifications/cancelled");
        assert_eq!(notice["params"]["requestId"], request["id"]);
        assert!(done.recv_timeout(Duration::from_secs(2)).unwrap());
        let _ = caller.join();
    }

    /// A slow progress consumer must not hold the routes lock: while one
    /// emitter blocks, registering another token still completes.
    #[test]
    fn a_blocked_progress_emitter_does_not_stall_the_routes_lock() {
        let ((cli_peer, cli_in), (srv_peer, srv_in)) = pair();
        answer_requests(
            srv_peer.clone(),
            srv_in,
            serde_json::json!({}),
            |method, _| Err(RpcError::method_not_found(method)),
        );
        let conn =
            Arc::new(McpConnection::initialize("stub", cli_peer, cli_in, &[], None).unwrap());
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release = std::sync::Mutex::new(release_rx);
        let blocked = conn.track_progress("blocked", move |_| {
            let _ = started_tx.send(());
            let _ = release.lock().unwrap().recv();
        });
        srv_peer
            .notify(
                "notifications/progress",
                serde_json::json!({ "progressToken": blocked.token, "progress": 1 }),
            )
            .unwrap();
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the emitter started");

        let second = thread::spawn({
            let conn = Arc::clone(&conn);
            move || {
                let ticket = conn.track_progress("second", |_| {});
                ticket.token.clone()
            }
        });
        assert!(
            wait_until(|| second.is_finished()),
            "track_progress must not wait on a blocked emitter"
        );
        release_tx.send(()).unwrap();
        let _ = second.join().unwrap();
    }

    /// A sequential token would let another call on the same server
    /// address this one's progress by guessing its number.
    #[test]
    fn a_guessed_progress_token_does_not_route_to_another_call() {
        let (conn, srv) = stub_server();
        let (tx, rx) = std::sync::mpsc::channel();
        let ticket = conn.track_progress("call", move |_| {
            let _ = tx.send(());
        });
        assert_ne!(ticket.token, "call#0", "the token must not be predictable");
        srv.notify(
            "notifications/progress",
            serde_json::json!({ "progressToken": "call#0", "progress": 1 }),
        )
        .unwrap();
        srv.request("ping", serde_json::json!({}))
            .expect("the drain thread handled the notice before the ping");
        assert!(
            rx.try_recv().is_err(),
            "a guessed token routed another call's progress"
        );
        srv.notify(
            "notifications/progress",
            serde_json::json!({ "progressToken": ticket.token, "progress": 2 }),
        )
        .unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the call's own token routes progress");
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
            wait_until(|| tail.snippet().contains("noise 20")),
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
}
