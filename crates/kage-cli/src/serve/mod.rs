//! `kage serve`: the Agent Client Protocol over WebSocket on one TCP
//! listener.
//!
//! One endpoint, `/acp`, behind a bearer token. A `GET` upgrade request
//! that presents the token in the `Authorization` header, in a
//! `Sec-WebSocket-Protocol` entry, or in the `token` query parameter is
//! upgraded and then served exactly like a `kage rpc` connection on the
//! shared [`Host`]; the `101` response names the connection with
//! `Acp-Connection-Id`. Every other request gets a plain HTTP reply:
//! `401` without a valid token, `204` for a `HEAD` with a valid one
//! (the web client's token check), `405` for other non-upgrade traffic
//! on `/acp`, `431` for an oversize request head, and `503` once
//! [`MAX_CONNECTIONS`] connections are already being served. The other
//! routes serve the web client bundle: `GET /` with the page and
//! `GET /<file>` with a file under the web directory ([`assets`]),
//! `405` for other methods, `404` elsewhere. The web directory is
//! `--web-dir`, else `$XDG_DATA_HOME/kage/web`, where `--fetch-web`
//! installs the bundle matching this build ([`fetch`]).
//!
//! The accept loop runs on the main thread and hands every connection
//! its own thread. SIGINT and SIGTERM cancel every run, give the
//! sessions a moment to close their files, and exit with status 0; a
//! second signal exits at once.
//!
//! Log lines go to stderr prefixed `kage serve:`. The connect URL,
//! token included, is written with private permissions to
//! `connect.txt` beside the token file and the startup output names
//! that file; the token is never rendered in the log. Refusals name
//! the peer address, never a presented value.
//!
//! On Unix, serve takes the shared host's single-instance lock for
//! its whole life, so it cannot run alongside a `kage host` or
//! another serve; on Windows the TCP port stays the only guard.

use std::io::{self, Read as _, Write as _};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use kage_remote::head::{self, Auth, Head, HeadError};
use kage_remote::pipe;
use kage_remote::token::Token;
use signal_hook::consts::{SIGINT, SIGTERM};
#[cfg(unix)]
use signal_hook::iterator::Signals;

use crate::rpc::host::{ASK_HOLD, Host};

mod assets;
mod fetch;

use assets::WebDir;

/// How many connections may be served at once. The next one is refused
/// with `503`.
pub(crate) const MAX_CONNECTIONS: usize = 16;

/// How often the accept loop sheds what no client holds: project
/// runtimes past their grace, and asks past the ask-hold cap.
const HOUSEKEEPING: Duration = Duration::from_millis(250);

/// The TCP port bound when `--port` is not given.
pub(crate) const DEFAULT_PORT: u16 = 7433;

/// How long a shutdown waits for runs to unwind and session files to
/// close before the process exits anyway. A run stuck inside a
/// provider read that never yields cannot be interrupted (the same
/// tradeoff print mode accepts).
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

/// How long the accept loop sleeps between polls. The listener is
/// nonblocking so the shutdown flag is checked promptly.
const ACCEPT_POLL: Duration = Duration::from_millis(25);

/// How long a rejected connection may take to collect its reply before
/// the socket is dropped.
const REJECT_DRAIN: Duration = Duration::from_millis(200);

/// How many inbound bytes a rejected connection's drain consumes before
/// the socket is dropped.
const REJECT_DRAIN_BYTES: u64 = 64 * 1024;
/// Refusals drained at once; past this a refused peer's socket just
/// closes.
const MAX_REJECTS: usize = 64;

/// The id of the next served connection, named in the 101's
/// `Acp-Connection-Id` and in the serve log lines.
static NEXT_CONNECTION: AtomicU64 = AtomicU64::new(0);

/// Consumes the next connection id.
fn next_connection_id() -> u64 {
    NEXT_CONNECTION.fetch_add(1, Ordering::Relaxed)
}

/// The sink for one `kage serve:` line, without the prefix. Real runs
/// print to stderr; tests collect the lines.
pub(crate) type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// Where the token guarding the endpoint lives:
/// `$XDG_DATA_HOME/kage/remote-token`, next to `kage.auth.stav`.
fn token_path() -> Result<PathBuf, String> {
    Ok(crate::data_root()?.join("remote-token"))
}

/// The web bundle directory when `--web-dir` is not given:
/// `$XDG_DATA_HOME/kage/web`, where `--fetch-web` installs it.
pub(crate) fn default_web_dir() -> Result<PathBuf, String> {
    Ok(crate::data_root()?.join("web"))
}

/// Opens the web bundle at `dir` and logs what the caller will do
/// with it: nothing when it has no page, and a nudge when it was made
/// for another build. `install_hint` and `update_hint` say how this
/// caller fills or refreshes the bundle, since `kage serve` has flags
/// for it and the shared host does not.
pub(crate) fn open_web(dir: &Path, install_hint: &str, update_hint: &str, log: &Log) -> WebDir {
    let web = WebDir::open(dir);
    if !web.available() {
        log(&format!(
            "web UI unavailable: no index.html under {}; {install_hint}",
            dir.display()
        ));
    } else if let Some(found) = fetch::installed(dir)
        && found != fetch::build().1
    {
        log(&format!(
            "warning: the web UI under {} is {found}, not this kage's {}; {update_hint}",
            dir.display(),
            fetch::build().1
        ));
    }
    web
}

/// Entry point for the `Serve` subcommand.
pub(crate) fn run(
    model: Option<&str>,
    system_role: &str,
    bind_host: &str,
    port: u16,
    rotate_token: bool,
    web_dir: Option<&Path>,
    fetch_web: bool,
) -> ExitCode {
    #[cfg(unix)]
    let _instance = match crate::shared_host::acquire_for_serve() {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            eprintln!("kage: serve: another kage host or serve is already running");
            return ExitCode::from(1);
        }
        Err(e) => {
            eprintln!("kage: serve: {e}");
            return ExitCode::from(1);
        }
    };
    kage_core::reaper::start();
    let log: Log = Arc::new(|line| eprintln!("kage serve: {line}"));
    let applied = crate::model_refresh::Applied::now();
    let host = match Host::start(model, system_role, false) {
        Ok(host) => host,
        Err(e) => {
            eprintln!("kage: serve: {e}");
            return ExitCode::from(1);
        }
    };
    crate::model_refresh::spawn_host(&host, Some(Arc::clone(&log)), applied);
    let (token_path, token) = match load_token(rotate_token) {
        Ok(found) => found,
        Err(e) => {
            eprintln!("kage: serve: {e}");
            return ExitCode::from(1);
        }
    };
    let bundle_dir = match web_dir.map_or_else(default_web_dir, |dir| Ok(dir.to_path_buf())) {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("kage: serve: {e}");
            return ExitCode::from(1);
        }
    };
    if fetch_web {
        log(&format!(
            "fetching the web UI into {}",
            bundle_dir.display()
        ));
        if let Err(e) = fetch::install(&bundle_dir) {
            eprintln!("kage: serve: cannot fetch the web UI: {e}");
            return ExitCode::from(1);
        }
    }
    let web = open_web(
        &bundle_dir,
        "pass --fetch-web to install it, or --web-dir to serve another",
        "pass --fetch-web to update it",
        &log,
    );
    let listener = match TcpListener::bind((bind_host, port)) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("kage: serve: cannot bind {bind_host}:{port}: {e}; pass a free --port");
            return ExitCode::from(1);
        }
    };
    let addr = match listener.local_addr() {
        Ok(addr) => addr,
        Err(e) => {
            eprintln!("kage: serve: bound address: {e}");
            return ExitCode::from(1);
        }
    };
    log(&format!("token file {}", token_path.display()));
    log_connect(addr, &token, &token_path, &log);
    if web.available() {
        log(&format!("web UI: http://{addr}/"));
    }
    warn_non_loopback(bind_host, &log);

    let stop = Arc::new(AtomicBool::new(false));
    install_signals(&stop, &log);
    let budget = Budget::new(MAX_CONNECTIONS);
    accept_until(&listener, &host, &token, &web, &budget, &stop, &log);

    log("shutting down; cancelling runs");
    host.shutdown();
    thread::sleep(SHUTDOWN_GRACE);
    ExitCode::SUCCESS
}

/// Keep the token of `kage serve`, if there is one, out of what tools
/// return.
pub(crate) fn mask_token() {
    if let Ok(token) =
        token_path().and_then(|p| std::fs::read_to_string(p).map_err(|e| e.to_string()))
    {
        kage_core::secrets::register(&token);
    }
}

/// Loads the token at [`token_path`], or replaces it when `rotate` is
/// set. Returns the path beside the token for the startup line.
pub(crate) fn load_token(rotate: bool) -> Result<(PathBuf, Arc<Token>), String> {
    let path = token_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let token = if rotate {
        Token::rotate(&path)
    } else {
        Token::load_or_create(&path)
    }
    .map_err(|e| format!("token at {}: {e}", path.display()))?;
    kage_core::secrets::register(token.as_str());
    Ok((path, Arc::new(token)))
}

/// The `ws://` URL a client dials to reach the endpoint on `addr`.
fn connect_url(addr: SocketAddr, token: &Token) -> String {
    format!("ws://{addr}/acp?token={}", token.as_str())
}

/// Writes the connect URL, token included, with private permissions to
/// a file beside the token and logs where it went. The token itself
/// never reaches the log: stderr lands in journals anyone on the
/// machine can read, while the file is user-only.
pub(crate) fn log_connect(addr: SocketAddr, token: &Token, token_file: &Path, log: &Log) {
    let url = connect_url(addr, token);
    let file = token_file.with_file_name("connect.txt");
    match kage_core::fsutil::atomic_write_private(&file, url.as_bytes()) {
        Ok(()) => log(&format!("connect URL in {}", file.display())),
        Err(e) => log(&format!(
            "connect: ws://{addr}/acp (cannot write {}: {e}; read the token from {})",
            file.display(),
            token_file.display()
        )),
    }
}

/// Registers SIGINT and SIGTERM handlers. The first signal sets `stop`
/// so the accept loop unwinds into the graceful shutdown; a second one
/// exits immediately. When the handler thread cannot start, a plain
/// flag still stops the loop.
#[cfg(unix)]
pub(crate) fn install_signals(stop: &Arc<AtomicBool>, log: &Log) {
    let Ok(mut signals) = Signals::new([SIGINT, SIGTERM]) else {
        log("warning: cannot register signal handlers; kill the process to stop it");
        return;
    };
    let thread_stop = Arc::clone(stop);
    let thread_log = Arc::clone(log);
    let spawned = thread::Builder::new()
        .name("kage-serve-signal".to_owned())
        .spawn(move || {
            let mut received = signals.forever();
            if received.next().is_some() {
                thread_stop.store(true, Ordering::SeqCst);
                thread_log("shutting down; signal again to exit at once");
                if received.next().is_some() {
                    std::process::exit(130);
                }
            }
        });
    if spawned.is_err() {
        let _ = signal_hook::flag::register(SIGINT, Arc::clone(stop));
    }
}

/// Registers SIGINT and SIGTERM handlers without a handler thread,
/// which signal-hook offers only on unix. The first signal sets `stop`;
/// a second one, arriving with `stop` already set, exits immediately.
#[cfg(not(unix))]
pub(crate) fn install_signals(stop: &Arc<AtomicBool>, log: &Log) {
    for signal in [SIGINT, SIGTERM] {
        let registered =
            signal_hook::flag::register_conditional_shutdown(signal, 130, Arc::clone(stop))
                .and_then(|_| signal_hook::flag::register(signal, Arc::clone(stop)));
        if registered.is_err() {
            log("warning: cannot register signal handlers; kill the process to stop it");
            return;
        }
    }
}

/// The connection budget an accept loop admits against: a counter of
/// live connections and the most it may hold. Cloning shares the
/// counter, so several accept loops (the shared host's socket and its
/// web endpoint) can share one budget, and a web client holds the host
/// exactly like a local one.
#[derive(Clone)]
pub(crate) struct Budget {
    connections: Arc<AtomicUsize>,
    max: usize,
}

/// The bit of a budget's count that marks it closed to new peers.
const CLOSED: usize = 1 << (usize::BITS - 1);

impl Budget {
    /// A fresh budget of `max` live connections.
    pub(crate) fn new(max: usize) -> Self {
        Self {
            connections: Arc::new(AtomicUsize::new(0)),
            max,
        }
    }

    /// How many connections the budget holds now.
    pub(crate) fn live(&self) -> usize {
        self.connections.load(Ordering::SeqCst) & !CLOSED
    }

    /// Counts one more connection, released when the returned guard
    /// drops. `None` when the budget is spent or closed: the check and
    /// the count are one step, so two accept loops sharing the budget
    /// never pass `max` between them.
    pub(crate) fn try_admit(&self) -> Option<Connection> {
        self.connections
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                (count & CLOSED == 0 && count < self.max).then_some(count + 1)
            })
            .ok()?;
        Some(Connection(Arc::clone(&self.connections)))
    }

    /// Admits nobody until [`Self::reopen`], so [`Self::live`] can only
    /// fall from here: a host deciding whether it is idle reads a count
    /// no new peer joins.
    pub(crate) fn close(&self) {
        self.connections.fetch_or(CLOSED, Ordering::SeqCst);
    }

    /// Admits peers again after [`Self::close`].
    pub(crate) fn reopen(&self) {
        self.connections.fetch_and(!CLOSED, Ordering::SeqCst);
    }
}

/// One live connection, counted against a [`Budget`] until dropped.
pub(crate) struct Connection(Arc<AtomicUsize>);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Accepts connections until `stop` is set. Every connection gets its
/// own thread and one slot in `budget`; once the budget is spent the
/// next peer is refused with `503`.
pub(crate) fn accept_until(
    listener: &TcpListener,
    host: &Arc<Host>,
    token: &Arc<Token>,
    web: &WebDir,
    budget: &Budget,
    stop: &AtomicBool,
    log: &Log,
) {
    let _ = listener.set_nonblocking(true);
    let rejects = Budget::new(MAX_REJECTS);
    let mut ticked = Instant::now();
    while !stop.load(Ordering::SeqCst) {
        if ticked.elapsed() >= HOUSEKEEPING {
            host.prune_projects();
            host.decline_expired_asks(ASK_HOLD);
            ticked = Instant::now();
        }
        match listener.accept() {
            Ok((stream, peer)) => {
                log(&format!("connect {peer}"));
                // BSD and macOS hand the listener's nonblocking flag
                // to the accepted socket.
                let _ = stream.set_nonblocking(false);
                let Some(guard) = budget.try_admit() else {
                    refuse_busy(stream, peer, &rejects, log);
                    continue;
                };
                let thread_host = Arc::clone(host);
                let thread_token = Arc::clone(token);
                let thread_web = web.clone();
                let thread_log = Arc::clone(log);
                let spawned = thread::Builder::new()
                    .name("kage-serve-conn".to_owned())
                    .spawn(move || {
                        let _guard = guard;
                        handle_connection(
                            stream,
                            peer,
                            &thread_host,
                            &thread_token,
                            &thread_web,
                            &thread_log,
                        );
                    });
                if spawned.is_err() {
                    log(&format!("refuse {peer} (thread spawn failed)"));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(ACCEPT_POLL),
            Err(e) => {
                log(&format!("accept failed: {e}"));
                thread::sleep(ACCEPT_POLL);
            }
        }
    }
}

/// Refuses `peer` with a `503` while the connection budget is spent.
/// The rejection drains up to [`REJECT_DRAIN`], so it runs on its own
/// thread and the accept loop never stalls one drain per refused peer;
/// with `rejects` spent too, the socket just closes, so a flood of
/// peers cannot start a thread each.
fn refuse_busy(stream: TcpStream, peer: SocketAddr, rejects: &Budget, log: &Log) {
    let Some(guard) = rejects.try_admit() else {
        log(&format!("refuse {peer} (closed, too many refusals)"));
        return;
    };
    log(&format!("refuse {peer} (503)"));
    let _ = thread::Builder::new()
        .name("kage-serve-reject".to_owned())
        .spawn(move || {
            let _guard = guard;
            reject(stream, 503, "Service Unavailable", BODY_503);
        });
}

/// The routing table for one accepted connection: read the head, then
/// upgrade `/acp` on a valid token, or answer with the plain reply the
/// request earns.
fn handle_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    host: &Arc<Host>,
    token: &Arc<Token>,
    web: &WebDir,
    log: &Log,
) {
    match head::read_head(&mut stream) {
        Err(HeadError::TooLarge) => {
            log(&format!("refuse {peer} (431)"));
            reject(
                stream,
                431,
                "Request Header Fields Too Large",
                "request head is too large\n",
            );
        }
        Err(_) => log(&format!("refuse {peer} (unreadable request head)")),
        Ok(head) => route(head, stream, peer, host, token, web, log),
    }
}

/// Routes a parsed request head.
fn route(
    head: Head,
    mut stream: TcpStream,
    peer: SocketAddr,
    host: &Arc<Host>,
    token: &Arc<Token>,
    web: &WebDir,
    log: &Log,
) {
    if head.path != "/acp" {
        if !head.method.eq_ignore_ascii_case("GET") {
            log(&format!("refuse {peer} (405)"));
            assets::reject_method(&mut stream);
            return;
        }
        match web.serve(&head.path, &mut stream) {
            assets::Outcome::Served => {}
            assets::Outcome::NotFound => log(&format!("refuse {peer} (404)")),
            assets::Outcome::Traversal => log(&format!("refuse {peer} (traversal)")),
        }
        return;
    }
    let Some(auth) = head::authorize(&head, token) else {
        log(&format!("refuse {peer} (401)"));
        reject(stream, 401, "Unauthorized", BODY_401);
        return;
    };
    let upgraded = head.method.eq_ignore_ascii_case("GET")
        && head
            .header("upgrade")
            .is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
    if !upgraded {
        // The web client checks a token with a HEAD before it dials,
        // since a browser hides why a WebSocket handshake failed.
        if head.method.eq_ignore_ascii_case("HEAD") {
            reject(stream, 204, "No Content", "");
            return;
        }
        log(&format!("refuse {peer} (405)"));
        reject(stream, 405, "Method Not Allowed", BODY_405);
        return;
    }
    let connection = head.header_all("connection").any(|value| {
        value
            .split(',')
            .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
    });
    if !connection {
        log(&format!("refuse {peer} (400)"));
        reject(stream, 400, "Bad Request", BODY_400);
        return;
    }
    if head
        .header("sec-websocket-version")
        .is_none_or(|value| value.trim() != "13")
    {
        log(&format!("refuse {peer} (426)"));
        reject_version(stream);
        return;
    }
    let subprotocol = match &auth {
        Auth::Subprotocol(entry) => Some(entry.as_str()),
        Auth::Bearer | Auth::Query => None,
    };
    let id = next_connection_id().to_string();
    match pipe::upgrade(&mut stream, head, &id, subprotocol) {
        Ok((reader, writer)) => {
            log(&format!("attach {peer} (connection {id})"));
            let _ = Arc::clone(host).serve(reader, writer);
            log(&format!("disconnect {peer} (connection {id})"));
        }
        Err(e) => log(&format!("refuse {peer} (upgrade failed: {e})")),
    }
}

fn reject_version(mut stream: TcpStream) {
    let reply = "HTTP/1.1 426 Upgrade Required\r\n\
                 Sec-WebSocket-Version: 13\r\n\
                 Content-Length: 0\r\n\
                 Connection: close\r\n\r\n";
    if stream.write_all(reply.as_bytes()).is_ok() && stream.flush().is_ok() {
        let _ = stream.shutdown(Shutdown::Write);
        drain_inbound(&mut stream);
    }
}

/// Writes a plain HTTP reply and drains the unread inbound, so the
/// peer receives the answer instead of a reset when the socket closes.
fn reject(mut stream: TcpStream, status: u16, reason: &str, body: &str) {
    if head::respond(&mut stream, status, reason, body).is_err() {
        return;
    }
    let _ = stream.shutdown(Shutdown::Write);
    drain_inbound(&mut stream);
}

/// Consumes what the peer already sent, up to [`REJECT_DRAIN_BYTES`] and
/// [`REJECT_DRAIN`] in total, so a peer that keeps sending cannot hold
/// the connection slot open. Each read waits only for what is left of
/// the deadline.
pub(crate) fn drain_inbound(stream: &mut TcpStream) {
    let deadline = Instant::now() + REJECT_DRAIN;
    let mut budget = REJECT_DRAIN_BYTES;
    let mut sink = [0u8; 4096];
    while budget > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
            return;
        }
        match stream.read(&mut sink) {
            Ok(0) | Err(_) => return,
            Ok(n) => budget = budget.saturating_sub(u64::try_from(n).unwrap_or(u64::MAX)),
        }
    }
}

const BODY_401: &str = "a valid token is required\n";
const BODY_400: &str = "the /acp upgrade needs Connection: Upgrade\n";
const BODY_405: &str =
    "the ACP endpoint /acp speaks the WebSocket protocol; send a GET upgrade request\n";
const BODY_503: &str = "the server is at its connection limit; try again later\n";

/// Prints the plain-text warning when `bind_host` does not name a
/// loopback address, because kage itself serves no TLS.
pub(crate) fn warn_non_loopback(bind_host: &str, log: &Log) {
    let loopback = match bind_host.parse::<IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => bind_host.eq_ignore_ascii_case("localhost"),
    };
    if !loopback {
        log(&format!(
            "warning: {bind_host} is not loopback: the connection has no TLS, so anyone who \
             learns the connect URL can drive kage on this machine"
        ));
    }
}

#[cfg(test)]
mod tests;
