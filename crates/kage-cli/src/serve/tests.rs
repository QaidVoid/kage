//! `kage serve` end to end on real sockets: a mock-provider host behind
//! the same accept loop `kage serve` runs, driven by WebSocket clients.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use kage_core::config::McpServer as McpSpec;
use kage_core::permissions::PermissionsConfig;
use kage_core::{CancelFlag, StopReason as CoreStopReason, TokenUsage};
use kage_jsonrpc::{Inbound, Peer};
use kage_loop::{AgentContext, LoopConfig};
use kage_plugin::session_plugins::SessionPlugins;
use kage_provider::testing::MockProvider;
use kage_provider::{
    EventStream, Provider, ProviderError, ProviderEvent, ProviderMetadata, ProviderModel,
    ProviderRegistry, StreamRequest,
};
use kage_remote::token::Token;
use kage_tools::builtin_registry;
use tungstenite::WebSocket;
use tungstenite::http::StatusCode;
use tungstenite::protocol::Role;

use super::*;
use crate::engine::SessionSpec;
use crate::permissions::PermissionGate;
use crate::rpc::host::Host;
use crate::serve::assets::content_security_policy;

/// Every wait in these tests is bounded by this.
const WAIT: Duration = Duration::from_secs(10);

type Script = Vec<Result<ProviderEvent, ProviderError>>;

/// One turn that replies with `text`.
fn text_turn(text: &str) -> Script {
    vec![
        Ok(ProviderEvent::MessageStart),
        Ok(ProviderEvent::TextDelta {
            delta: text.to_owned(),
        }),
        Ok(ProviderEvent::MessageEnd {
            stop_reason: CoreStopReason::EndTurn,
            usage: TokenUsage::default(),
        }),
    ]
}

/// The mock provider, offering `mock:m` and `mock:other` to pickers.
#[derive(Debug)]
struct Listed {
    mock: MockProvider,
}

impl Provider for Listed {
    fn metadata(&self) -> &ProviderMetadata {
        self.mock.metadata()
    }

    fn stream(
        &self,
        req: StreamRequest,
        cancel: &CancelFlag,
    ) -> Result<EventStream, ProviderError> {
        self.mock.stream(req, cancel)
    }

    fn models(&self) -> Vec<ProviderModel> {
        ["m", "other"]
            .map(|id| ProviderModel {
                id: id.into(),
                name: format!("Mock {id}"),
                ..ProviderModel::default()
            })
            .into()
    }
}

/// A host like the rpc tests build, on the mock provider, whose
/// sessions run in `workdir`.
fn test_host(scripts: Vec<Script>, workdir: &Path) -> Arc<Host> {
    let mock = MockProvider::sequence(scripts);
    let registry = Arc::new(ProviderRegistry::new().with(Arc::new(Listed { mock })));
    let spec_workdir = workdir.to_path_buf();
    let spec: crate::rpc::host::SpecBuilder = Box::new(
        move |_: &ProviderRegistry,
              id,
              _cwd: &str,
              model: &str,
              _servers: BTreeMap<String, McpSpec>,
              _env: &kage_core::environment::Environment,
              _plugins: Option<Arc<dyn SessionPlugins>>,
              _client_system: Option<&str>| {
            Ok((
                SessionSpec {
                    id,
                    model: model.to_owned(),
                    cx: AgentContext::new(model, "").with_workdir(&spec_workdir),
                    initial_usage: None,
                    recorder: None,
                    tools: builtin_registry(),
                    gate: PermissionGate::new(PermissionsConfig::default()),
                    loop_cfg: LoopConfig::default(),
                    plugins: None,
                    mcp: None,
                    interactive: true,
                    title: false,
                    has_title: false,
                    shell: None,
                    agents: None,
                },
                None,
            ))
        },
    );
    Host::new(registry, "mock:m".to_owned(), workdir.to_path_buf(), spec)
}

/// The server under test: the real accept loop on an ephemeral port,
/// with the log lines collected instead of printed.
struct Server {
    _dir: tempfile::TempDir,
    addr: SocketAddr,
    token: Arc<Token>,
    stop: Arc<AtomicBool>,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Server {
    /// The collected `kage serve:` lines, without the prefix.
    fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }

    /// The collected lines once one satisfies `wanted`. The server logs
    /// after it replied, so a line can trail the reply a test just read.
    fn wait_line(&self, wanted: impl Fn(&str) -> bool) -> Vec<String> {
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            let lines = self.lines();
            if lines.iter().any(|l| wanted(l)) {
                return lines;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the line never came: {lines:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Stops the accept loop. The serving threads outlive the test,
    /// like the pipe threads of the rpc tests.
    fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// kage-core cannot depend on kage-cli, so the host web port's default
/// is written twice; this pins the two together.
#[test]
fn the_host_web_port_default_matches_serve() {
    assert_eq!(kage_core::config::HostConfig::default().port, DEFAULT_PORT);
}

/// Serves `scripts` from a mock host with a fresh token.
fn spawn_server(scripts: Vec<Script>) -> Server {
    spawn_server_in(scripts, None)
}

/// Serves with the web bundle directory at `web`, when given. The
/// startup lines (web UI URL, or the unavailability notice) come from
/// the same code path `serve::run` uses.
fn spawn_server_in(scripts: Vec<Script>, web_dir: Option<&Path>) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let host = test_host(scripts, dir.path());
    let token = Arc::new(Token::load_or_create(&dir.path().join("remote-token")).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let sink = Arc::clone(&lines);
    let log: Log = Arc::new(move |line| sink.lock().unwrap().push(line.to_owned()));
    let missing = dir.path().join("web");
    let web = open_web(
        web_dir.unwrap_or(&missing),
        "pass --fetch-web to install it, or --web-dir to serve another",
        "pass --fetch-web to update it",
        &log,
    );
    if web.available() {
        log(&format!("web UI: http://{addr}/"));
    }
    let served_token = Arc::clone(&token);
    let served_stop = Arc::clone(&stop);
    let served_log = Arc::clone(&log);
    let budget = Budget::new(MAX_CONNECTIONS);
    thread::spawn(move || {
        accept_until(
            &listener,
            &host,
            &served_token,
            &web,
            &budget,
            &served_stop,
            &served_log,
        );
    });
    Server {
        _dir: dir,
        addr,
        token,
        stop,
        lines,
    }
}

/// A WebSocket client of the server, as a JSON-RPC peer. Dropping it
/// shuts the socket down, because the peer's reader thread would
/// otherwise hold it open forever.
struct Client {
    peer: Peer,
    inbox: mpsc::Receiver<Inbound>,
    sock: Arc<TcpStream>,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.sock.shutdown(Shutdown::Both);
    }
}

/// Connects a WebSocket client with the token in the query.
fn connect_client(server: &Server) -> Client {
    let uri = format!("ws://{}/acp?token={}", server.addr, server.token.as_str());
    let (socket, response) = tungstenite::connect(uri).unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    let tungstenite::stream::MaybeTlsStream::Plain(sock) = socket.get_ref() else {
        panic!("expected a plain socket");
    };
    let reader_sock = sock.try_clone().unwrap();
    let writer_sock = sock.try_clone().unwrap();
    let sock = Arc::new(sock.try_clone().unwrap());
    drop(socket);
    let frames_in = WebSocket::from_partially_read(reader_sock, Vec::new(), Role::Client, None);
    let frames_out = WebSocket::from_raw_socket(writer_sock, Role::Client, None);
    let (peer, inbox, _thread) = kage_jsonrpc::connect(
        BufReader::new(FrameReader {
            ws: frames_in,
            buffer: Vec::new(),
        }),
        FrameWriter {
            ws: frames_out,
            buffer: Vec::new(),
        },
    );
    Client { peer, inbox, sock }
}

/// Reads WebSocket text frames as JSON-RPC lines: one frame, one line,
/// like the server's pipe does in reverse.
struct FrameReader {
    ws: WebSocket<TcpStream>,
    buffer: Vec<u8>,
}

impl Read for FrameReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.buffer.is_empty() {
            match self.ws.read() {
                Ok(tungstenite::Message::Text(text)) => {
                    self.buffer.extend_from_slice(text.as_bytes());
                    self.buffer.push(b'\n');
                }
                Ok(tungstenite::Message::Close(_)) | Err(_) => return Ok(0),
                Ok(_) => {}
            }
        }
        let n = buf.len().min(self.buffer.len());
        buf[..n].copy_from_slice(&self.buffer[..n]);
        self.buffer.drain(..n);
        Ok(n)
    }
}

/// Writes one text frame per flush.
struct FrameWriter {
    ws: WebSocket<TcpStream>,
    buffer: Vec<u8>,
}

impl Write for FrameWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buffer.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let message = String::from_utf8_lossy(&self.buffer).into_owned();
        self.buffer.clear();
        self.ws
            .send(tungstenite::Message::text(message))
            .map_err(io::Error::other)
    }
}

impl Client {
    /// Sends `method` and waits up to [`WAIT`] for the answer.
    fn request(&self, method: &str, params: serde_json::Value) -> serde_json::Value {
        self.peer
            .request_timeout(method, params, WAIT)
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    /// The text of the first `agent_message_chunk`, once it arrives.
    fn reply_text(&self) -> String {
        loop {
            match self.inbox.recv_timeout(WAIT).expect("no message chunk") {
                Inbound::Notification { params, .. }
                    if params["update"]["sessionUpdate"] == "agent_message_chunk" =>
                {
                    return params["update"]["content"]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                }
                Inbound::Notification { .. } => {}
                other @ Inbound::Request { .. } => {
                    panic!("expected notifications, got {other:?}")
                }
            }
        }
    }
}

/// The ACP initialize handshake.
fn initialize(client: &Client) {
    let response = client.request(
        "initialize",
        serde_json::json!({
            "protocolVersion": kage_acp::acp::PROTOCOL_VERSION,
            "clientCapabilities": {},
        }),
    );
    assert_eq!(response["agentInfo"]["name"], "kage");
}

/// Opens a session and returns its id.
fn new_session(client: &Client) -> String {
    let response = client.request(
        "session/new",
        serde_json::json!({"cwd": "/tmp", "mcpServers": []}),
    );
    response["sessionId"].as_str().unwrap().to_owned()
}

/// Starts a prompt on `session`.
fn prompt(client: &Client, session: &str) -> serde_json::Value {
    client.request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session,
            "prompt": [{"type": "text", "text": "hi"}],
        }),
    )
}

/// Sends a raw HTTP request and returns the client address together
/// with the whole reply.
fn http_request(addr: SocketAddr, request: &str) -> (SocketAddr, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    let local = stream.local_addr().unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    (local, reply)
}

fn request_with_token(addr: SocketAddr, request_line: &str, token: &Token) -> (SocketAddr, String) {
    http_request(
        addr,
        &format!(
            "{request_line} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {}\r\n\r\n",
            token.as_str()
        ),
    )
}

/// Completes a WebSocket upgrade on a raw socket and keeps it open.
fn open_upgrade(addr: SocketAddr, token: &Token) -> (TcpStream, String) {
    try_open_upgrade(addr, token).expect("the upgrade went through")
}

/// Like [`open_upgrade`], but a connection the kernel reset or closed
/// before a reply comes back as an error or an empty reply instead of
/// a panic.
fn try_open_upgrade(addr: SocketAddr, token: &Token) -> std::io::Result<(TcpStream, String)> {
    let mut stream = TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(WAIT))?;
    let request = format!(
        "GET /acp HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Authorization: Bearer {}\r\n\r\n",
        token.as_str()
    );
    stream.write_all(request.as_bytes())?;
    let mut reply = String::new();
    let mut buffered = BufReader::new(stream.try_clone()?);
    loop {
        let mut line = String::new();
        let read = buffered.read_line(&mut line)?;
        let done = read == 0 || line == "\r\n";
        reply.push_str(&line);
        if done {
            break;
        }
    }
    Ok((stream, reply))
}

#[test]
fn two_clients_initialize_open_sessions_and_prompt() {
    let server = spawn_server(vec![text_turn("one"), text_turn("two")]);

    let first = connect_client(&server);
    initialize(&first);
    let mine = new_session(&first);
    let second = connect_client(&server);
    initialize(&second);
    let theirs = new_session(&second);
    assert_ne!(mine, theirs);

    let answer = prompt(&first, &mine);
    assert_eq!(answer["stopReason"], "end_turn");
    let answer = prompt(&second, &theirs);
    assert_eq!(answer["stopReason"], "end_turn");
    assert_eq!(first.reply_text(), "one");
    assert_eq!(second.reply_text(), "two");

    let lines = server.lines();
    assert_eq!(
        lines.iter().filter(|l| l.starts_with("connect ")).count(),
        2,
        "{lines:?}"
    );
    assert_eq!(
        lines.iter().filter(|l| l.starts_with("attach ")).count(),
        2,
        "{lines:?}"
    );

    // Connection ids are process-wide, so a test running beside this one
    // may hold the low ones; the first client's id is in its attach line.
    let first_id = lines
        .iter()
        .find_map(|l| l.strip_prefix("attach ")?.split_once("(connection "))
        .map(|(_, id)| id.trim_end_matches(')').to_owned())
        .expect("an attach line");
    drop(first);
    drop(second);
    // The two disconnects land in either order, so wait for the first
    // client's own.
    let gone = format!("(connection {first_id})");
    let lines = server.wait_line(|l| l.starts_with("disconnect ") && l.ends_with(&gone));
    assert!(
        !lines.iter().any(|l| l.contains(server.token.as_str())),
        "the token must never be logged: {lines:?}"
    );
    server.stop();
}

#[test]
fn non_upgrade_acp_traffic_gets_405_and_other_paths_get_404() {
    let server = spawn_server(vec![]);

    let (_, post) = request_with_token(server.addr, "POST /acp", &server.token);
    assert!(post.starts_with("HTTP/1.1 405 "), "{post}");
    assert!(post.contains("WebSocket"), "{post}");

    let (_, get_acp) = request_with_token(server.addr, "GET /acp", &server.token);
    assert!(get_acp.starts_with("HTTP/1.1 405 "), "{get_acp}");

    let (_, delete) = request_with_token(server.addr, "DELETE /acp", &server.token);
    assert!(delete.starts_with("HTTP/1.1 405 "), "{delete}");

    let (_, root) = request_with_token(server.addr, "GET /", &server.token);
    assert!(root.starts_with("HTTP/1.1 404 "), "{root}");

    server.stop();
}

#[test]
fn an_upgrade_without_the_websocket_handshake_headers_is_refused() {
    let server = spawn_server(vec![]);
    let addr = server.addr;
    let authorization = format!("Authorization: Bearer {}", server.token.as_str());

    let (_, missing_version) = http_request(
        addr,
        &format!(
            "GET /acp HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             {authorization}\r\n\r\n"
        ),
    );
    assert!(
        missing_version.starts_with("HTTP/1.1 426 "),
        "{missing_version}"
    );
    assert!(
        missing_version.contains("Sec-WebSocket-Version: 13"),
        "{missing_version}"
    );

    let (_, missing_connection) = http_request(
        addr,
        &format!(
            "GET /acp HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\
             {authorization}\r\n\r\n"
        ),
    );
    assert!(
        missing_connection.starts_with("HTTP/1.1 400 "),
        "{missing_connection}"
    );

    server.stop();
}

#[test]
fn wrong_token_gets_401_and_is_never_logged() {
    let server = spawn_server(vec![]);
    let presented = "de".repeat(32);
    let host = format!("Host: {}\r\n", server.addr);

    let (local, wrong) = http_request(
        server.addr,
        &format!("GET /acp HTTP/1.1\r\n{host}Authorization: Bearer {presented}\r\n\r\n"),
    );
    assert!(wrong.starts_with("HTTP/1.1 401 "), "{wrong}");

    let (_, missing) = http_request(server.addr, &format!("GET /acp HTTP/1.1\r\n{host}\r\n"));
    assert!(missing.starts_with("HTTP/1.1 401 "), "{missing}");

    let peer = local.to_string();
    let lines = server.wait_line(|l| l.starts_with("refuse ") && l.contains(peer.as_str()));
    assert!(
        !lines.iter().any(|l| l.contains(&presented)),
        "the presented value must never be logged: {lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.contains(server.token.as_str())),
        "the token must never be logged: {lines:?}"
    );
    server.stop();
}

#[test]
fn a_head_checks_the_token_without_upgrading() {
    let server = spawn_server(vec![]);
    let (_, good) = request_with_token(server.addr, "HEAD /acp", &server.token);
    assert!(good.starts_with("HTTP/1.1 204 "), "{good}");
    assert!(
        !good.contains("Content-Length"),
        "a 204 has no body: {good}"
    );
    let wrong = "de".repeat(32);
    let (_, refused) = http_request(
        server.addr,
        &format!(
            "HEAD /acp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {wrong}\r\n\r\n",
            server.addr
        ),
    );
    assert!(refused.starts_with("HTTP/1.1 401 "), "{refused}");
    server.stop();
}

#[test]
fn the_seventeenth_concurrent_connection_gets_503() {
    let server = spawn_server(vec![]);
    let mut held = Vec::new();
    for _ in 0..MAX_CONNECTIONS {
        let (stream, reply) = open_upgrade(server.addr, &server.token);
        assert!(reply.starts_with("HTTP/1.1 101 "), "{reply}");
        held.push(stream);
    }

    // macOS resets a peer that lands while the accept loop is still
    // busy with the upgrades above, before the server can write its
    // refusal; a retry lands the same 503 once the loop is idle.
    let mut reply = String::new();
    for _ in 0..10 {
        if let Ok((_, got)) = try_open_upgrade(server.addr, &server.token) {
            reply = got;
            if !reply.is_empty() {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(reply.starts_with("HTTP/1.1 503 "), "{reply}");

    server.wait_line(|l| l.contains("(503)"));
    server.stop();
}

/// Refusals run off the accept loop: every peer at the limit gets its
/// 503 while the loop keeps accepting, instead of paying one inline
/// drain (up to 200 ms) per rejected connection.
#[test]
fn simultaneous_rejections_are_answered_without_stalling_the_accept_loop() {
    let server = spawn_server(vec![]);
    let mut held = Vec::new();
    for _ in 0..MAX_CONNECTIONS {
        let (stream, reply) = open_upgrade(server.addr, &server.token);
        assert!(reply.starts_with("HTTP/1.1 101 "), "{reply}");
        held.push(stream);
    }

    let started = std::time::Instant::now();
    let readers: Vec<_> = (0..=MAX_CONNECTIONS)
        .map(|_| {
            let addr = server.addr;
            let token = Arc::clone(&server.token);
            thread::spawn(move || {
                let mut stream = TcpStream::connect(addr).unwrap();
                stream.set_read_timeout(Some(WAIT)).unwrap();
                let request = format!(
                    "GET /acp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {}\r\n\r\n",
                    token.as_str()
                );
                stream.write_all(request.as_bytes()).unwrap();
                let mut reply = String::new();
                stream.read_to_string(&mut reply).unwrap();
                reply
            })
        })
        .collect();
    let replies: Vec<String> = readers
        .into_iter()
        .map(|reader| reader.join().unwrap())
        .collect();
    let elapsed = started.elapsed();
    for reply in &replies {
        assert!(reply.starts_with("HTTP/1.1 503 "), "{reply}");
    }
    // Windows runners add seconds of scheduler noise to the burst, so
    // hold them to "not hung" loosely and keep the tight bound where
    // the runner is quiet.
    let budget = if cfg!(windows) { 15 } else { 2 };
    assert!(
        elapsed < Duration::from_secs(budget),
        "{} rejections took {elapsed:?}",
        replies.len()
    );
    server.stop();
}

#[test]
fn the_connect_url_lands_beside_the_token_and_never_in_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let token_file = dir.path().join("remote-token");
    let token = Token::load_or_create(&token_file).unwrap();
    let addr: SocketAddr = "127.0.0.1:7433".parse().unwrap();
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&lines);
    let log: Log = Arc::new(move |line| sink.lock().unwrap().push(line.to_owned()));

    log_connect(addr, &token, &token_file, &log);

    let printed = lines.lock().unwrap().join("\n");
    assert!(
        !printed.contains(token.as_str()),
        "the token must never be logged: {printed}"
    );
    assert!(printed.contains("connect.txt"), "{printed}");

    let url = std::fs::read_to_string(dir.path().join("connect.txt")).unwrap();
    assert!(url.starts_with(&format!("ws://{addr}/acp?token=")), "{url}");
    let presented = url.split("token=").nth(1).unwrap_or_default();
    assert!(token.matches(presented), "the file token must match: {url}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path().join("connect.txt"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "only the owner may read the connect URL");
    }
}

#[test]
fn non_loopback_hosts_are_warned_about_in_plain_text() {
    for (host, warned) in [
        ("127.0.0.1", false),
        ("::1", false),
        ("localhost", false),
        ("0.0.0.0", true),
        ("192.168.1.10", true),
        ("box.example.com", true),
    ] {
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&lines);
        let log: Log = Arc::new(move |line| sink.lock().unwrap().push(line.to_owned()));
        warn_non_loopback(host, &log);
        let printed = lines.lock().unwrap().join("\n");
        assert_eq!(printed.contains("no TLS"), warned, "{host}: {printed}");
    }
}

/// A minimal stand-in for the built web bundle, with one file per
/// content type the server knows.
struct WebBundle {
    dir: tempfile::TempDir,
}

impl WebBundle {
    fn path(&self) -> &Path {
        self.dir.path()
    }
}

/// The page of the bundle, shaped like `gui/web/index.html`.
const PAGE: &str = concat!(
    "<!doctype html>\n",
    "<html lang=\"en\">\n",
    "<head>\n",
    "<meta charset=\"utf-8\">\n",
    "<title>kage</title>\n",
    "</head>\n",
    "<body>\n",
    "<script type=\"module\" src=\"./boot.js\"></script>\n",
    "</body>\n",
    "</html>\n",
);

/// Writes the bundle files into a fresh directory.
fn web_bundle() -> WebBundle {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("assets/icons")).unwrap();
    std::fs::write(dir.path().join("index.html"), PAGE).unwrap();
    std::fs::write(dir.path().join("boot.js"), "window.__kageBoot = true;\n").unwrap();
    std::fs::write(
        dir.path().join("kage_desktop.js"),
        "export default function init() {}\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("kage_desktop_bg.wasm"),
        b"\0asm\x01\x00\x00\x00",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("styles.css"),
        "body { background: #0f0e13; }\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("data.json"), "{}\n").unwrap();
    std::fs::write(dir.path().join("notes.txt"), "notes\n").unwrap();
    std::fs::write(dir.path().join("assets/icons/lucide.svg"), "<svg></svg>\n").unwrap();
    WebBundle { dir }
}

/// Every asset response carries the full security header set.
fn assert_security_headers(reply: &str) {
    assert!(
        reply.contains(&format!(
            "Content-Security-Policy: {}\r\n",
            content_security_policy()
        )),
        "CSP missing: {reply}"
    );
    assert!(
        reply.contains("X-Content-Type-Options: nosniff\r\n"),
        "nosniff missing: {reply}"
    );
    assert!(
        reply.contains("Referrer-Policy: no-referrer\r\n"),
        "referrer policy missing: {reply}"
    );
}

#[test]
fn root_serves_the_page_with_every_security_header() {
    let bundle = web_bundle();
    let server = spawn_server_in(vec![], Some(bundle.path()));

    let (_, reply) = request_with_token(server.addr, "GET /", &server.token);
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
    assert!(
        reply.contains("Content-Type: text/html; charset=utf-8\r\n"),
        "{reply}"
    );
    assert!(reply.contains("Cache-Control: no-store\r\n"), "{reply}");
    assert!(
        reply.contains("Cross-Origin-Opener-Policy: same-origin\r\n"),
        "{reply}"
    );
    assert!(
        reply.contains("Cross-Origin-Embedder-Policy: require-corp\r\n"),
        "{reply}"
    );
    assert_security_headers(&reply);
    assert!(reply.ends_with(PAGE), "{reply}");
    server.stop();
}

#[test]
fn unknown_paths_are_404_and_acp_is_unchanged_with_a_web_dir() {
    let bundle = web_bundle();
    let server = spawn_server_in(vec![], Some(bundle.path()));

    let (_, missing) = request_with_token(server.addr, "GET /nope", &server.token);
    assert!(missing.starts_with("HTTP/1.1 404 "), "{missing}");
    assert_security_headers(&missing);

    let (_, deep) = request_with_token(server.addr, "GET /assets/missing.svg", &server.token);
    assert!(deep.starts_with("HTTP/1.1 404 "), "{deep}");

    let (_, post) = request_with_token(server.addr, "POST /acp", &server.token);
    assert!(post.starts_with("HTTP/1.1 405 "), "{post}");
    assert!(post.contains("WebSocket"), "{post}");

    let (_, unauthorized) = http_request(
        server.addr,
        &format!("GET /acp HTTP/1.1\r\nHost: {}\r\n\r\n", server.addr),
    );
    assert!(unauthorized.starts_with("HTTP/1.1 401 "), "{unauthorized}");

    server.wait_line(|l| l.contains("(404)"));
    server.stop();
}

#[test]
fn post_and_delete_on_asset_paths_get_405() {
    let bundle = web_bundle();
    let server = spawn_server_in(vec![], Some(bundle.path()));

    let (_, post) = request_with_token(server.addr, "POST /", &server.token);
    assert!(post.starts_with("HTTP/1.1 405 "), "{post}");
    assert_security_headers(&post);

    let (_, delete) = request_with_token(server.addr, "DELETE /boot.js", &server.token);
    assert!(delete.starts_with("HTTP/1.1 405 "), "{delete}");
    assert_security_headers(&delete);
    server.stop();
}

#[test]
fn traversal_attempts_are_refused() {
    let bundle = web_bundle();
    let secret = "the engine binary is not an asset";
    std::fs::write(bundle.path().join("secret.txt"), secret).unwrap();
    let server = spawn_server_in(vec![], Some(bundle.path()));

    for target in [
        "/../secret.txt",
        "/%2e%2e/secret.txt",
        "/%2e%2e%2fsecret.txt",
        "/assets/../../secret.txt",
        "/..%2fsecret.txt",
    ] {
        let (local, reply) =
            request_with_token(server.addr, &format!("GET {target}"), &server.token);
        assert!(reply.starts_with("HTTP/1.1 404 "), "{target}: {reply}");
        assert!(
            !reply.contains(secret),
            "{target} must not leak the file: {reply}"
        );
        let peer = local.to_string();
        server.wait_line(|l| l.contains("(traversal)") && l.contains(peer.as_str()));
    }
    server.stop();
}

#[test]
fn content_types_match_the_bundle() {
    let bundle = web_bundle();
    let server = spawn_server_in(vec![], Some(bundle.path()));

    let (_, js) = request_with_token(server.addr, "GET /boot.js", &server.token);
    assert!(js.starts_with("HTTP/1.1 200 "), "{js}");
    assert!(
        js.contains("Content-Type: application/javascript\r\n"),
        "{js}"
    );

    let (_, glue) = request_with_token(server.addr, "GET /kage_desktop.js", &server.token);
    assert!(
        glue.contains("Content-Type: application/javascript\r\n"),
        "{glue}"
    );

    let (_, wasm) = request_with_token(server.addr, "GET /kage_desktop_bg.wasm", &server.token);
    assert!(
        wasm.contains("Content-Type: application/wasm\r\n"),
        "{wasm}"
    );
    assert!(
        wasm.contains("Cross-Origin-Opener-Policy: same-origin\r\n"),
        "{wasm}"
    );
    assert!(
        wasm.contains("Cross-Origin-Embedder-Policy: require-corp\r\n"),
        "{wasm}"
    );
    assert!(
        wasm.contains("Cache-Control: public, max-age=300\r\n"),
        "{wasm}"
    );
    assert_security_headers(&wasm);

    let (_, svg) = request_with_token(server.addr, "GET /assets/icons/lucide.svg", &server.token);
    assert!(svg.contains("Content-Type: image/svg+xml\r\n"), "{svg}");

    let (_, css) = request_with_token(server.addr, "GET /styles.css", &server.token);
    assert!(
        css.contains("Content-Type: text/css; charset=utf-8\r\n"),
        "{css}"
    );

    let (_, json) = request_with_token(server.addr, "GET /data.json", &server.token);
    assert!(
        json.contains("Content-Type: application/json\r\n"),
        "{json}"
    );

    let (_, txt) = request_with_token(server.addr, "GET /notes.txt", &server.token);
    assert!(
        txt.contains("Content-Type: text/plain; charset=utf-8\r\n"),
        "{txt}"
    );
    server.stop();
}

#[test]
fn web_ui_startup_line_names_the_page_url_and_never_the_token() {
    let bundle = web_bundle();
    let server = spawn_server_in(vec![], Some(bundle.path()));

    let lines = server.lines();
    let expected = format!("web UI: http://{}/", server.addr);
    assert!(
        lines.contains(&expected),
        "the startup line names the page URL: {lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.contains(server.token.as_str())),
        "the token must never be logged: {lines:?}"
    );

    let (_, with_query) = request_with_token(
        server.addr,
        &format!("GET /acp?token={}", server.token.as_str()),
        &server.token,
    );
    assert!(with_query.starts_with("HTTP/1.1 405 "), "{with_query}");

    let (_, page_with_query) = http_request(
        server.addr,
        &format!(
            "GET /?token={} HTTP/1.1\r\nHost: {}\r\n\r\n",
            server.token.as_str(),
            server.addr
        ),
    );
    assert!(
        page_with_query.starts_with("HTTP/1.1 200 "),
        "{page_with_query}"
    );

    let lines = server.lines();
    assert!(
        !lines.iter().any(|l| l.contains(server.token.as_str())),
        "a query-string token must never be logged: {lines:?}"
    );
    server.stop();
}

#[test]
fn a_missing_web_dir_logs_unavailable_and_keeps_acp_working() {
    let server = spawn_server(vec![text_turn("hi")]);

    let (_, root) = request_with_token(server.addr, "GET /", &server.token);
    assert!(root.starts_with("HTTP/1.1 404 "), "{root}");

    let lines = server.lines();
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("web UI unavailable") && l.contains("--web-dir")),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.starts_with("web UI: ")),
        "{lines:?}"
    );

    let client = connect_client(&server);
    initialize(&client);
    let session = new_session(&client);
    let answer = prompt(&client, &session);
    assert_eq!(answer["stopReason"], "end_turn");
    drop(client);
    server.stop();
}

/// A peer that keeps sending after its response cannot hold the
/// connection slot: the drain stops at its byte or time budget and the
/// guard drops, so the next peer is admitted.
#[test]
fn a_continuous_peer_cannot_hold_a_connection_slot() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let client = TcpStream::connect(addr).unwrap();
    let (mut server, _) = listener.accept().unwrap();

    let budget = Budget::new(1);
    let guard = budget.try_admit().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let writer_stop = Arc::clone(&stop);
    let writer = thread::spawn(move || {
        let mut client = client;
        let chunk = [b'x'; 4096];
        while !writer_stop.load(Ordering::SeqCst) {
            if client.write_all(&chunk).is_err() {
                break;
            }
        }
    });

    let started = Instant::now();
    let drain = thread::spawn(move || {
        let _guard = guard;
        drain_inbound(&mut server);
    });
    while budget.live() > 0 && started.elapsed() < WAIT {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(budget.live(), 0, "the drain held its slot");
    assert!(started.elapsed() < WAIT);
    drain.join().unwrap();
    stop.store(true, Ordering::SeqCst);
    writer.join().unwrap();
    assert!(budget.try_admit().is_some());
}

/// Admitting checks and counts in one step, never past the budget, and
/// a closed budget admits nobody until it reopens while the peers it
/// holds still count.
#[test]
fn a_budget_admits_atomically_and_closes() {
    let budget = Budget::new(2);
    let first = budget.try_admit().unwrap();
    let _second = budget.try_admit().unwrap();
    assert!(budget.try_admit().is_none(), "spent");
    drop(first);
    budget.close();
    assert!(budget.try_admit().is_none(), "closed");
    assert_eq!(budget.live(), 1);
    budget.reopen();
    assert!(budget.try_admit().is_some());

    let shared = Budget::new(50);
    let admitted: usize = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    (0..20)
                        .filter_map(|_| shared.try_admit())
                        .map(std::mem::forget)
                        .count()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).sum()
    });
    assert_eq!(admitted, 50);
}
