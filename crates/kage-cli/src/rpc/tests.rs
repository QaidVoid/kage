use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
#[cfg(unix)]
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use kage_acp::acp::{
    ContentBlock, EmbeddedResource, McpServer, NewSessionKage, SessionBackground, SessionOpt,
    SessionUpdate, ToolCallStatus, ToolKind,
};
use kage_client::wire::{READ_ONLY_NOTICE_KIND, RELEASED_NOTICE_KIND};
use kage_core::agents::AgentDefs;
use kage_core::config::McpServer as McpSpec;
use kage_core::environment::Environment;
use kage_core::permissions::{
    PermissionAction, PermissionMode, PermissionsConfig, ToolPermissionRules,
};
use kage_core::protocol::{HostEvent, McpServerInfo, McpServerStatus, Usage};
use kage_core::{
    Content, LoopEvent, MediaSource, Message, MessageId, Modalities, Modality, Role, ThinkingLevel,
    TokenUsage, ToolCallId, ToolOutput, ToolUpdate,
};
use kage_jsonrpc::{Inbound, Peer};
use kage_loop::{AgentContext, LoopConfig};
use kage_provider::testing::MockProvider;
use kage_provider::{ProviderError, ProviderEvent, ProviderRegistry, StreamRequest};
use kage_session::{
    EntryId, FORMAT_VERSION, Header, MessageEntry, SessionEntry, SessionError, SessionWriter,
};
use kage_tools::builtin_registry;

use crate::engine::{AgentSetup, Commander};
use crate::permissions::PermissionGate;

use super::bridge::{to_update, tool_kind, usage_update};
use super::content::prompt_content;
use super::host::Host;
use super::mcp::prompt_commands;
use super::*;
use kage_client::paste::Paste;

const WAIT: Duration = Duration::from_secs(20);

/// How long a turn that runs a real shell loop may take. A loaded CI
/// runner spawns processes slowly, and a passing run returns early.
#[cfg(unix)]
const SHELL_WAIT: Duration = Duration::from_secs(30);

type Script = Vec<Result<ProviderEvent, ProviderError>>;

fn tool_turn(id: &str, name: &str, input: serde_json::Value) -> Script {
    tool_turn_with_usage(id, name, input, 0)
}

fn tool_turn_with_usage(
    id: &str,
    name: &str,
    input: serde_json::Value,
    input_tokens: u64,
) -> Script {
    let id = ToolCallId::new(id);
    vec![
        Ok(ProviderEvent::MessageStart),
        Ok(ProviderEvent::ToolCallStart {
            id: id.clone(),
            name: name.into(),
        }),
        Ok(ProviderEvent::ToolCallEnd { id, input }),
        Ok(ProviderEvent::MessageEnd {
            stop_reason: CoreStopReason::ToolUse,
            usage: usage(input_tokens, 0),
        }),
    ]
}

fn text_turn(text: &str) -> Script {
    text_turn_with_usage(text, 0)
}

fn text_turn_with_usage(text: &str, input_tokens: u64) -> Script {
    vec![
        Ok(ProviderEvent::MessageStart),
        Ok(ProviderEvent::TextDelta { delta: text.into() }),
        Ok(ProviderEvent::MessageEnd {
            stop_reason: CoreStopReason::EndTurn,
            usage: usage(input_tokens, 0),
        }),
    ]
}

const WINDOW: u64 = 1000;

/// The client side of a served `kage rpc`, the provider its sessions
/// call, and the id of the session open from the start.
struct Harness {
    host: Arc<Host>,
    client: Peer,
    inbox: mpsc::Receiver<Inbound>,
    mock: MockProvider,
    commander: Commander,
    id: SessionId,
    session: String,
}

/// A second client on a harness host.
pub(super) struct Connection {
    pub(super) client: Peer,
    pub(super) inbox: mpsc::Receiver<Inbound>,
}

impl Harness {
    /// Sends `kind` to the open session the way a non-client change
    /// would reach the engine.
    fn command(&self, kind: CommandKind) {
        self.commander.send(Command::to(self.id, kind));
    }

    /// Opens a second connection on the same host.
    fn connect(&self) -> Connection {
        connect(&self.host)
    }
}

/// Opens a second connection on `host`.
pub(super) fn connect(host: &Arc<Host>) -> Connection {
    connect_with(host, |_| {})
}

fn connect_with(
    host: &Arc<Host>,
    prepare: impl FnOnce(&CliAcpAgent) + Send + 'static,
) -> Connection {
    let (srv_r, cli_w) = std::io::pipe().unwrap();
    let (cli_r, srv_w) = std::io::pipe().unwrap();
    let host = Arc::clone(host);
    std::thread::spawn(move || {
        host.serve_with(BufReader::new(srv_r), srv_w, prepare)
            .unwrap();
    });
    let (client, inbox, _reader) = kage_jsonrpc::connect(BufReader::new(cli_r), cli_w);
    Connection { client, inbox }
}

/// The mock provider, offering `mock:m` and `mock:other` to pickers.
/// `input` is what both listed models declare; empty means unknown.
#[derive(Debug)]
struct Listed {
    mock: MockProvider,
    input: Modalities,
}

impl Listed {
    fn of(mock: MockProvider) -> Self {
        Self {
            mock,
            input: Modalities::default(),
        }
    }
}

impl kage_provider::Provider for Listed {
    fn metadata(&self) -> &kage_provider::ProviderMetadata {
        self.mock.metadata()
    }

    fn stream(
        &self,
        req: kage_provider::StreamRequest,
        cancel: &kage_core::CancelFlag,
    ) -> Result<kage_provider::EventStream, ProviderError> {
        self.mock.stream(req, cancel)
    }

    fn models(&self) -> Vec<kage_provider::ProviderModel> {
        ["m", "other"]
            .map(|id| kage_provider::ProviderModel {
                id: id.into(),
                name: format!("Mock {id}"),
                input: self.input,
                context: Some(WINDOW),
                ..kage_provider::ProviderModel::default()
            })
            .into()
    }
}

/// Serves `kage rpc` over pipes on the sessions recorded in
/// `sessions`, with one open session. Every session runs in
/// `workdir`, asks before `ls` calls and generates a title.
fn serve(scripts: Vec<Script>, workdir: &Path, sessions: &Path) -> Harness {
    serve_with(scripts, workdir, sessions, false, Modalities::default())
}

/// [`serve`] whose first prompt also generates a title from `titles`,
/// one script per title call, no matter how the calls interleave with
/// the run's own.
fn serve_titled(
    scripts: Vec<Script>,
    titles: Vec<Script>,
    workdir: &Path,
    sessions: &Path,
) -> Harness {
    serve_titled_with(
        scripts,
        titles,
        workdir,
        sessions,
        false,
        Modalities::default(),
    )
}

/// [`serve`], where every session also has the MCP server of
/// [`mcp_connection`] as `srv` when `mcp` is set. Servers a client
/// passes are spawned, and the tools of every server ask. `input` is
/// what the listed models declare; empty means unknown.
fn serve_with(
    scripts: Vec<Script>,
    workdir: &Path,
    sessions: &Path,
    mcp: bool,
    input: Modalities,
) -> Harness {
    serve_inner(
        scripts,
        Vec::new(),
        workdir,
        sessions,
        mcp,
        input,
        default_agents(),
        false,
    )
}

/// [`serve_titled`], where every session also has the MCP server of
/// [`mcp_connection`] as `srv` when `mcp` is set.
fn serve_titled_with(
    scripts: Vec<Script>,
    titles: Vec<Script>,
    workdir: &Path,
    sessions: &Path,
    mcp: bool,
    input: Modalities,
) -> Harness {
    serve_inner(
        scripts,
        titles,
        workdir,
        sessions,
        mcp,
        input,
        default_agents(),
        false,
    )
}

/// [`serve`] with the session's agent setup replaced, for swarm tests
/// that need their children to run in a fixed order. The open session
/// is recorded, so its swarm children can be resumed.
fn serve_agents(
    scripts: Vec<Script>,
    workdir: &Path,
    sessions: &Path,
    agents: AgentSetup,
) -> Harness {
    serve_agents_titled(scripts, Vec::new(), workdir, sessions, agents)
}

/// [`serve_agents`] whose first prompt also generates a title from
/// `titles`, on the title queue, so the calls never take a run script.
fn serve_agents_titled(
    scripts: Vec<Script>,
    titles: Vec<Script>,
    workdir: &Path,
    sessions: &Path,
    agents: AgentSetup,
) -> Harness {
    serve_inner(
        scripts,
        titles,
        workdir,
        sessions,
        false,
        Modalities::default(),
        agents,
        true,
    )
}

#[expect(clippy::too_many_arguments, reason = "a flat test fixture")]
fn serve_inner(
    scripts: Vec<Script>,
    titles: Vec<Script>,
    workdir: &Path,
    sessions: &Path,
    mcp: bool,
    input: Modalities,
    agents: AgentSetup,
    record: bool,
) -> Harness {
    // Title calls route to their own queue, so a session that still
    // lacks a recorded title can ask for one beside the run without
    // stealing the run's next script. An empty queue answers nothing
    // and the engine falls back to a heuristic title.
    let kick = !titles.is_empty();
    let mock = MockProvider::routed(title_route(), titles, scripts);
    let provider = Listed {
        mock: mock.clone(),
        input,
    };
    serve_on_titled(
        Arc::new(provider),
        mock,
        kick,
        workdir,
        sessions,
        mcp,
        agents,
        record,
    )
}

/// Matches the title call's request, so a routed mock can give title
/// calls their own scripts.
fn title_route() -> impl Fn(&StreamRequest) -> bool + Send + Sync {
    |req: &StreamRequest| req.system.as_deref() == Some(crate::title::TITLE_SYSTEM)
}

/// [`serve_inner`] on `provider`, with `mock` kept for the harness.
fn serve_on(
    provider: Arc<dyn kage_provider::Provider>,
    mock: MockProvider,
    workdir: &Path,
    sessions: &Path,
    mcp: bool,
    agents: AgentSetup,
    record: bool,
) -> Harness {
    serve_on_titled(
        provider, mock, false, workdir, sessions, mcp, agents, record,
    )
}

/// [`serve_on`] whose sessions generate titles.
#[expect(clippy::too_many_arguments, reason = "a flat test fixture")]
fn serve_on_titled(
    provider: Arc<dyn kage_provider::Provider>,
    mock: MockProvider,
    titled: bool,
    workdir: &Path,
    sessions: &Path,
    mcp: bool,
    agents: AgentSetup,
    record: bool,
) -> Harness {
    let host = test_host_agents(
        provider,
        workdir.to_path_buf(),
        sessions.to_path_buf(),
        mcp,
        agents,
        titled,
    );
    serve_on_host(mock, host, SessionId::new(), sessions, record)
}

/// [`serve_on`] on a host the caller built, opening its standing
/// session as the host's spec names it.
fn serve_on_host(
    mock: MockProvider,
    host: Arc<Host>,
    id: SessionId,
    sessions: &Path,
    record: bool,
) -> Harness {
    let sessions = sessions.to_path_buf();
    let (srv_r, cli_w) = std::io::pipe().unwrap();
    let (cli_r, srv_w) = std::io::pipe().unwrap();
    let commander = host.engine.commander();
    let standing = Arc::clone(&host);
    let (opened_tx, opened_rx) = mpsc::channel();
    std::thread::spawn(move || {
        standing
            .serve_with(BufReader::new(srv_r), srv_w, move |agent| {
                let (mut spec, runtime) = (agent.host.spec)(
                    &agent.host.registry(),
                    id,
                    "",
                    "mock/m",
                    BTreeMap::new(),
                    &Environment::inherit(),
                    None,
                )
                .unwrap();
                if record {
                    let path = sessions.join(format!("{id}.jsonl"));
                    let header = Header {
                        version: FORMAT_VERSION,
                        session: id,
                        id: EntryId::new(),
                        ts: chrono::Utc::now(),
                        cwd: spec.cx.workdir.clone(),
                        model: "mock/m".into(),
                        backend: None,
                        system_prompt: spec.cx.system_prompt.clone(),
                        parent_session: None,
                        parent_entry: None,
                    };
                    spec.recorder = Some(Recorder::planned(path, header, spec.plugins.clone()));
                }
                agent.open(&agent.host.providers(), id.to_string(), spec, runtime);
                agent.session_announced(&id.to_string());
                let _ = opened_tx.send(());
            })
            .unwrap();
    });
    let (client, inbox, _reader) = kage_jsonrpc::connect(BufReader::new(cli_r), cli_w);
    opened_rx.recv_timeout(WAIT).unwrap();
    Harness {
        host,
        client,
        inbox,
        mock,
        commander,
        id,
        session: id.to_string(),
    }
}

/// A host on `provider` whose sessions run in `workdir`, ask before
/// `ls` calls and generate a title when `titled` is set.
fn test_host(
    provider: Arc<dyn kage_provider::Provider>,
    workdir: PathBuf,
    sessions: PathBuf,
    mcp: bool,
    titled: bool,
) -> Arc<Host> {
    test_host_agents(provider, workdir, sessions, mcp, default_agents(), titled)
}

/// The agent setup every non-swarm test runs with.
fn default_agents() -> AgentSetup {
    AgentSetup {
        defs: Arc::new(AgentDefs::builtin()),
        max_depth: 1,
        max_running: 4,
        swarm_max_items: 32,
        swarm_timeout_ms: 60_000,
        background: crate::engine::Background::Hold,
        max_turns: 0,
        timeout: None,
        budget: 0,
        thinking: None,
        model: None,
    }
}

/// [`test_host`] with the session's agent setup replaced, and with
/// `fallback` for tools that have no rule (production asks).
fn test_host_agents(
    provider: Arc<dyn kage_provider::Provider>,
    workdir: PathBuf,
    sessions: PathBuf,
    mcp: bool,
    agents: AgentSetup,
    titled: bool,
) -> Arc<Host> {
    test_host_with_plugins(provider, workdir, sessions, mcp, agents, None, titled)
}

/// [`test_host_agents`] whose sessions run with `plugins`.
fn test_host_with_plugins(
    provider: Arc<dyn kage_provider::Provider>,
    workdir: PathBuf,
    sessions: PathBuf,
    mcp: bool,
    agents: AgentSetup,
    plugins: Option<Arc<dyn kage_plugin::session_plugins::SessionPlugins>>,
    titled: bool,
) -> Arc<Host> {
    let registry = Arc::new(ProviderRegistry::new().with(provider));
    let agents = Arc::new(agents);
    let spec: super::host::SpecBuilder = Box::new(
        move |_: &ProviderRegistry,
              id,
              _cwd: &str,
              model: &str,
              servers,
              env: &Environment,
              _client_system: Option<&str>| {
            let agents = Arc::clone(&agents);
            let mut rules = PermissionsConfig::default();
            rules.tools.insert(
                "shell".into(),
                ToolPermissionRules {
                    default: Some(PermissionAction::Allow),
                    ..ToolPermissionRules::default()
                },
            );
            rules.tools.insert(
                "ls".into(),
                ToolPermissionRules {
                    default: Some(PermissionAction::Ask),
                    allow: Vec::new(),
                    deny: Vec::new(),
                },
            );
            rules
                .commands
                .insert("printf".into(), PermissionAction::Ask);
            let mut tools = builtin_registry();
            let mcp = mcp_manager(&mut tools, servers, mcp);
            let names = mcp.iter().flat_map(kage_mcp::McpManager::server_names);
            let gate =
                PermissionGate::new(rules).with_mcp_servers(names.map(str::to_owned).collect());
            Ok((
                SessionSpec {
                    checkpoints: None,
                    id,
                    model: model.to_owned(),
                    cx: AgentContext {
                        env: env.clone(),
                        ..AgentContext::new(model, "")
                            .with_workdir(&workdir)
                            .with_context_window(WINDOW)
                    },
                    initial_usage: None,
                    recorder: None,
                    tools,
                    gate,
                    loop_cfg: LoopConfig::default(),
                    plugins: plugins.clone(),
                    mcp,
                    interactive: true,
                    title: Some(crate::title::Style::default()),
                    has_title: !titled,
                    swarm: false,
                    shell: None,
                    agents: Some((*agents).clone()),
                },
                None,
            ))
        },
    );
    Host::new(registry, "mock/m".into(), sessions, spec)
}

/// An in-process MCP server with the prompt `p(a, b?)`, which answers
/// `p a=<a>`.
fn mcp_connection() -> Arc<kage_mcp::McpConnection> {
    let (cli_r, srv_w) = std::io::pipe().unwrap();
    let (srv_r, cli_w) = std::io::pipe().unwrap();
    let (cli_peer, cli_in, _c) = kage_jsonrpc::connect(BufReader::new(cli_r), cli_w);
    let (srv_peer, srv_in, _s) = kage_jsonrpc::connect(BufReader::new(srv_r), srv_w);
    std::thread::spawn(move || {
        for msg in srv_in {
            let Inbound::Request { id, method, params } = msg else {
                continue;
            };
            let outcome = match method.as_str() {
                "initialize" => Ok(serde_json::json!({
                    "protocolVersion": kage_mcp::PROTOCOL_VERSION,
                    "capabilities": { "tools": {}, "prompts": {} },
                })),
                "tools/list" => Ok(serde_json::json!({ "tools": [] })),
                "prompts/list" => Ok(serde_json::json!({ "prompts": [{
                    "name": "p",
                    "description": "Run p",
                    "arguments": [{ "name": "a", "required": true }, { "name": "b" }],
                }] })),
                "prompts/get" => Ok(serde_json::json!({ "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": format!("p a={}", params["arguments"]["a"].as_str().unwrap()),
                    },
                }] })),
                other => Err(RpcError::method_not_found(other)),
            };
            let _ = srv_peer.respond(&id, outcome);
        }
    });
    let conn = kage_mcp::McpConnection::initialize("srv", cli_peer, cli_in, &[], None).unwrap();
    Arc::new(conn)
}

/// The manager of `servers`, with the server of [`mcp_connection`] as
/// `srv` when `adopt` is set, or `None` when it would have no server.
fn mcp_manager(
    tools: &mut kage_tools::ToolRegistry,
    servers: BTreeMap<String, McpSpec>,
    adopt: bool,
) -> Option<kage_mcp::McpManager> {
    if servers.is_empty() && !adopt {
        return None;
    }
    let cfg = kage_core::config::McpConfig {
        servers,
        ..kage_core::config::McpConfig::default()
    };
    let (mut mcp, errors) = kage_mcp::McpManager::spawn_all(&cfg, Vec::new(), None);
    assert!(errors.is_empty(), "{errors:?}");
    if adopt {
        mcp.adopt("srv", mcp_connection());
    }
    assert!(mcp.register_into(tools).is_empty());
    Some(mcp)
}

/// A stdio MCP server script in `dir` with the tool `show`, which
/// answers `ED_VAR=<$ED_VAR>`, and the prompt `greet`.
fn editor_server(dir: &Path) -> String {
    let script = dir.join("server.sh");
    let body = r#"while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\),.*/\1/p')
  [ -z "$id" ] && continue
  case "$line" in
    *'"method":"initialize"'*)
      result='{"protocolVersion":"2025-06-18","capabilities":{"tools":{},"prompts":{}}}' ;;
    *'"method":"tools/list"'*)
      result='{"tools":[{"name":"show","inputSchema":{"type":"object"}}]}' ;;
    *'"method":"tools/call"'*)
      result="{\"content\":[{\"type\":\"text\",\"text\":\"ED_VAR=$ED_VAR\"}]}" ;;
    *'"method":"prompts/list"'*)
      result='{"prompts":[{"name":"greet","description":"Say hi"}]}' ;;
    *)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"no"}}\n' "$id"
      continue ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#;
    std::fs::write(&script, body).unwrap();
    script.display().to_string()
}

/// The `mcpServers` entry of [`editor_server`] as `ed`, with `ED_VAR`
/// set to `hello`.
fn editor_entry(dir: &Path) -> serde_json::Value {
    serde_json::json!({
        "name": "ed",
        "command": "sh",
        "args": [editor_server(dir)],
        "env": [{"name": "ED_VAR", "value": "hello"}],
    })
}

/// Collects `session/update` params until a permission request
/// arrives, and returns them with that request's id and params.
fn until_ask(
    inbox: &mpsc::Receiver<Inbound>,
    updates: &mut Vec<serde_json::Value>,
) -> (serde_json::Value, serde_json::Value) {
    loop {
        match inbox.recv_timeout(WAIT).expect("no permission request") {
            Inbound::Notification { params, .. } => updates.push(params),
            Inbound::Request { id, method, params } => {
                assert_eq!(method, "session/request_permission");
                return (id, params);
            }
        }
    }
}

fn allow(client: &Peer, id: &serde_json::Value) {
    let outcome = serde_json::json!({"outcome": {"outcome": "selected", "optionId": "allow"}});
    client.respond(id, Ok(outcome)).unwrap();
}

fn contents_of(updates: &[serde_json::Value], call: &str) -> Vec<String> {
    updates
        .iter()
        .map(|p| &p["update"])
        .filter(|u| u["toolCallId"] == call)
        .filter_map(|u| u["content"][0]["content"]["text"].as_str())
        .map(str::to_owned)
        .collect()
}

#[test]
fn agent_asks_and_progress_reach_the_root_session() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let task = serde_json::json!({"description": "list files", "prompt": "list"});
    let Harness {
        client,
        inbox,
        session,
        ..
    } = serve(
        vec![
            tool_turn("call_agent", "agent", task),
            tool_turn("call_child", "ls", serde_json::json!({ "path": path })),
            text_turn("child done"),
            tool_turn("call_root", "ls", serde_json::json!({ "path": path })),
            text_turn("parent done"),
        ],
        dir.path(),
        dir.path(),
    );
    let (done, prompt_end) = mpsc::channel();
    let prompter = client.clone();
    let params = serde_json::json!({
        "sessionId": session,
        "prompt": [{"type": "text", "text": "go"}],
    });
    std::thread::spawn(move || {
        let _ = done.send(prompter.request("session/prompt", params));
    });

    let mut updates = Vec::new();
    let (child_ask, params) = until_ask(&inbox, &mut updates);
    assert_eq!(params["sessionId"], session);
    assert_eq!(params["toolCall"]["toolCallId"], "call_agent");
    assert_eq!(params["toolCall"]["title"], "general: ls");
    assert_eq!(params["toolCall"]["rawInput"]["path"], path);
    allow(&client, &child_ask);

    let (root_ask, params) = until_ask(&inbox, &mut updates);
    assert_eq!(params["sessionId"], session);
    assert_eq!(params["toolCall"]["toolCallId"], "call_root");
    assert!(prompt_end.recv_timeout(Duration::from_millis(100)).is_err());
    allow(&client, &root_ask);

    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    while let Ok(Inbound::Notification { params, .. }) = inbox.try_recv() {
        updates.push(params);
    }
    assert!(updates.iter().all(|p| p["sessionId"] == session));
    let announced = updates
        .iter()
        .find(|p| p["update"]["toolCallId"] == "call_agent");
    assert_eq!(announced.unwrap()["update"]["sessionUpdate"], "tool_call");
    let progress = contents_of(&updates, "call_agent");
    assert_eq!(
        progress[..4],
        [
            format!("general: List {path}"),
            format!("general: Waiting for approval: List {path}"),
            format!("general: List {path}"),
            "general: done".to_owned(),
        ]
    );
    assert!(contents_of(&updates, "call_child").is_empty());
    assert!(progress[4].contains("child done"), "{progress:?}");
}

/// Initializes as a client that advertises subagents.
fn initialize(client: &Peer) {
    let params = serde_json::json!({
        "protocolVersion": PROTOCOL_VERSION,
        "clientCapabilities": {"subagents": {}},
    });
    client.request("initialize", params).unwrap();
}

/// Starts a `session/prompt` of `text` on `session` and returns where
/// its response arrives.
fn prompt_async(
    client: &Peer,
    session: &str,
    text: &str,
) -> mpsc::Receiver<Result<serde_json::Value, kage_jsonrpc::RpcError>> {
    prompt_async_with(client, session, text, None)
}

/// [`prompt_async`] with a `delivery` marker on the params.
fn prompt_async_with(
    client: &Peer,
    session: &str,
    text: &str,
    delivery: Option<&str>,
) -> mpsc::Receiver<Result<serde_json::Value, kage_jsonrpc::RpcError>> {
    let (done, end) = mpsc::channel();
    let client = client.clone();
    let mut params = serde_json::json!({
        "sessionId": session,
        "prompt": [{"type": "text", "text": text}],
    });
    if let Some(delivery) = delivery {
        params["delivery"] = serde_json::json!(delivery);
    }
    std::thread::spawn(move || {
        let _ = done.send(client.request("session/prompt", params));
    });
    end
}

fn is_terminal(params: &serde_json::Value) -> bool {
    let state = &params["update"]["state"];
    params["update"]["sessionUpdate"] == "subagent_update"
        && !state.is_null()
        && state != "queued"
        && state != "running"
        && state != "paused"
}

/// Collects notifications with their methods until a subagent's
/// terminal update arrives.
fn until_terminal(inbox: &mpsc::Receiver<Inbound>) -> Vec<(String, serde_json::Value)> {
    let mut notes = Vec::new();
    loop {
        if let Inbound::Notification { method, params } =
            inbox.recv_timeout(WAIT).expect("no terminal update")
        {
            let done = is_terminal(&params);
            notes.push((method, params));
            if done {
                return notes;
            }
        }
    }
}

#[test]
fn an_agent_reports_the_thinking_level_its_runs_send() {
    use kage_core::{Effort, Efforts, Reasoning};
    let dir = tempfile::tempdir().unwrap();
    let task = serde_json::json!({"description": "list files", "prompt": "list"});
    let mock = MockProvider::sequence(vec![
        tool_turn("call_agent", "agent", task),
        text_turn("child done"),
        text_turn("parent done"),
    ]);
    let provider = Declared {
        mock: mock.clone(),
        models: vec![kage_provider::ProviderModel {
            id: "m".into(),
            reasoning: Reasoning::Effort {
                efforts: Efforts::of(&[Effort::Low, Effort::High]),
                toggle: false,
            },
            ..kage_provider::ProviderModel::default()
        }],
    };
    let h = serve_on(
        Arc::new(provider),
        mock.clone(),
        dir.path(),
        dir.path(),
        false,
        default_agents(),
        false,
    );
    initialize(&h.client);
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    let updates = until_terminal(&h.inbox);
    let _ = prompt_end.recv_timeout(WAIT);
    let terminal = &updates.last().unwrap().1["update"];
    assert_eq!(terminal["state"], "completed");
    assert_eq!(terminal["thinking"], "high", "{terminal}");
    let reported = mock.requests()[2].messages.iter().any(|message| {
        message.content.iter().any(|block| {
            matches!(block, kage_core::Content::ToolResultBlock { output, .. }
                if output.contains("thinking=\"high\""))
        })
    });
    assert!(reported, "{:#?}", mock.requests()[2].messages);
}

#[test]
fn a_new_agent_is_queued_until_its_run_starts() {
    let dir = tempfile::tempdir().unwrap();
    let task = serde_json::json!({"description": "list files", "prompt": "list"});
    let h = serve(
        vec![
            tool_turn("call_agent", "agent", task),
            text_turn("child done"),
            text_turn("parent done"),
        ],
        dir.path(),
        dir.path(),
    );
    initialize(&h.client);
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    let updates = until_terminal(&h.inbox);
    let _ = prompt_end.recv_timeout(WAIT);
    let states: Vec<_> = updates
        .iter()
        .map(|(_, params)| &params["update"])
        .filter(|update| update["sessionUpdate"] == "subagent_update")
        .filter_map(|update| update["state"].as_str())
        .collect();
    assert_eq!(states, ["queued", "running", "completed"], "{updates:#?}");
}

#[test]
fn a_failed_subagent_shows_its_error_on_its_own_session() {
    let dir = tempfile::tempdir().unwrap();
    let task = serde_json::json!({"description": "list files", "prompt": "list"});
    let h = serve(
        vec![
            tool_turn("call_agent", "agent", task),
            vec![Err(ProviderError::Auth("the key was refused".into()))],
            text_turn("parent done"),
        ],
        dir.path(),
        dir.path(),
    );
    initialize(&h.client);
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    let updates = until_terminal(&h.inbox);
    let _ = prompt_end.recv_timeout(WAIT);
    let terminal = &updates.last().unwrap().1["update"];
    assert_eq!(terminal["state"], "failed");
    let child = terminal["subagentSessionId"].clone();
    let shown: Vec<_> = updates
        .iter()
        .map(|(_, params)| params)
        .filter(|params| params["sessionId"] == child)
        .filter_map(|params| params["update"]["text"].as_str())
        .collect();
    assert!(
        shown
            .iter()
            .any(|text| text.contains("the key was refused")),
        "{updates:#?}"
    );
    assert!(
        terminal["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("the key was refused")),
        "{terminal}"
    );
}

#[test]
fn subagents_stream_and_ask_on_their_own_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let task = serde_json::json!({"description": "list files", "prompt": "list"});
    let h = serve(
        vec![
            tool_turn("call_agent", "agent", task),
            tool_turn("call_child", "ls", serde_json::json!({ "path": path })),
            text_turn("child done"),
            text_turn("parent done"),
        ],
        dir.path(),
        dir.path(),
    );
    initialize(&h.client);
    let prompt_end = prompt_async(&h.client, &h.session, "go");

    let mut updates = Vec::new();
    let (ask, params) = until_ask(&h.inbox, &mut updates);
    let announced = updates
        .iter()
        .find(|p| p["update"]["sessionUpdate"] == "subagent_update")
        .expect("subagent announced before its ask");
    assert_eq!(announced["sessionId"], h.session);
    let child = announced["update"]["subagentSessionId"].clone();
    assert_eq!(announced["update"]["name"], "general");
    assert_eq!(announced["update"]["task"], "list files");
    assert_eq!(announced["update"]["capabilities"]["cancel"], true);
    assert_eq!(announced["update"]["state"], "queued");
    assert_eq!(params["sessionId"], child);
    assert_eq!(params["toolCall"]["toolCallId"], "call_child");
    assert_eq!(params["toolCall"]["title"], "ls");
    allow(&h.client, &ask);

    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    updates.extend(drain(&h.inbox));
    let terminal = updates
        .iter()
        .position(is_terminal)
        .expect("terminal update before the prompt answer");
    assert_eq!(updates[terminal]["sessionId"], h.session);
    assert_eq!(updates[terminal]["update"]["subagentSessionId"], child);
    assert_eq!(updates[terminal]["update"]["state"], "completed");
    let ended = &updates[terminal]["update"];
    assert!(
        ended["model"].as_str().is_some_and(|m| m.contains('/')),
        "{ended}"
    );
    assert!(ended["usage"]["runMs"].is_u64(), "{ended}");
    let last_child = updates.iter().rposition(|p| p["sessionId"] == child);
    assert!(last_child < Some(terminal), "{updates:#?}");
    let own: Vec<_> = updates.iter().filter(|p| p["sessionId"] == child).collect();
    let position = |kind: &str| {
        own.iter()
            .position(|p| p["update"]["sessionUpdate"] == kind)
    };
    let asked = position("user_message_chunk").expect("the child shows its task");
    assert!(Some(asked) < position("tool_call"), "{own:#?}");
    let task = own[asked];
    assert!(
        task["update"]["content"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("list")),
        "{task}"
    );
    assert!(
        own.iter()
            .any(|p| p["update"]["toolCallId"] == "call_child")
    );
    assert!(
        own.iter()
            .any(|p| p["update"]["content"]["text"] == "child done")
    );
    assert!(
        updates
            .iter()
            .all(|p| p["sessionId"] == h.session || p["sessionId"] == child)
    );
    let root_call = contents_of(&updates, "call_agent");
    assert_eq!(root_call.len(), 1, "{root_call:?}");
    assert!(root_call[0].contains("child done"));

    let refused = h
        .client
        .request(
            "session/prompt",
            serde_json::json!({"sessionId": child, "prompt": []}),
        )
        .unwrap_err();
    assert_eq!(refused.code, -32602);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one permission-blocked child exercises admission through settlement"
)]
fn live_child_steering_is_owned_explicit_and_scoped_to_prompts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let main = MockProvider::sequence(vec![
        tool_turn(
            "call_agent",
            "agent",
            serde_json::json!({
                "description": "list files", "prompt": "list"
            }),
        ),
        text_turn("parent done"),
    ]);
    let agents = MockProvider::sequence(vec![
        tool_turn("call_child", "ls", serde_json::json!({ "path": path })),
        text_turn("child done"),
    ]);
    let h = serve_on(
        Arc::new(Routed {
            main: Listed::of(main.clone()),
            agents: Arc::new(agents.clone()),
        }),
        main,
        dir.path(),
        dir.path(),
        false,
        default_agents(),
        true,
    );
    initialize(&h.client);
    let root_end = prompt_async(&h.client, &h.session, "go");
    let (ask, params) = until_ask(&h.inbox, &mut Vec::new());
    let child = params["sessionId"].as_str().unwrap();
    let child_id = SessionId(child.parse().unwrap());
    assert_ne!(child, h.session);

    let observer = h.connect();
    initialize(&observer.client);
    observer
        .client
        .request(
            "session/load",
            serde_json::json!({
                "sessionId": h.session, "cwd": path, "mcpServers": []
            }),
        )
        .unwrap();
    let announced = drain(&observer.inbox);
    assert!(
        announced
            .iter()
            .any(|p| p["update"]["subagentSessionId"] == child)
    );
    let refused = prompt_async_with(&observer.client, child, "intrude", Some("steer"))
        .recv_timeout(WAIT)
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.code, kage_acp::acp::SESSION_BUSY);
    assert!(refused.message.contains("busy"));

    let stranger = h.connect();
    initialize(&stranger.client);
    let refused = prompt_async_with(&stranger.client, child, "guess", Some("steer"))
        .recv_timeout(WAIT)
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.code, -32602);
    for delivery in [None, Some("queue")] {
        let refused = prompt_async_with(&h.client, child, "later", delivery)
            .recv_timeout(WAIT)
            .unwrap()
            .unwrap_err();
        assert_eq!(refused.code, -32602);
    }
    for (method, params) in [
        (
            "session/set_config_option",
            serde_json::json!({
                "sessionId": child, "configId": "model", "value": "mock/other"
            }),
        ),
        (
            "_kage/prompt/withdraw",
            serde_json::json!({
                "sessionId": child, "delivery": "steer"
            }),
        ),
        (
            "_kage/session/prompts",
            serde_json::json!({"sessionId": child}),
        ),
    ] {
        let refused = h.client.request(method, params).unwrap_err();
        assert_eq!(refused.code, -32602, "{method}: {refused}");
    }

    let child_end = prompt_async_with(&h.client, child, "also inspect names", Some("steer"));
    until(|| lock(&h.host.live).owner_of(child_id).is_some());
    h.host.engine.hold_events(|| ());
    assert!(child_end.recv_timeout(Duration::from_millis(50)).is_err());
    allow(&h.client, &ask);
    assert_eq!(
        child_end.recv_timeout(WAIT).unwrap().unwrap()["stopReason"],
        "end_turn"
    );
    let updates = drain(&h.inbox);
    assert!(
        updates.iter().any(|p| is_terminal(p)
            && p["update"]["subagentSessionId"] == child
            && p["update"]["state"] == "completed"),
        "{updates:#?}"
    );
    assert_eq!(
        root_end.recv_timeout(WAIT).unwrap().unwrap()["stopReason"],
        "end_turn"
    );
    let requests = agents.requests();
    assert_eq!(
        requests[1].messages.last().unwrap().content,
        [text("also inspect names")]
    );
    let refused = prompt_async_with(&h.client, child, "too late", Some("steer"))
        .recv_timeout(WAIT)
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.code, -32602);
}

#[test]
fn a_live_background_child_accepts_explicit_steering_after_its_parent_ends() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let main = MockProvider::sequence(vec![
        tool_turn(
            "call_agent",
            "agent",
            serde_json::json!({
                "description": "list files", "prompt": "list", "background": true
            }),
        ),
        text_turn("the agent is on it"),
    ]);
    let agents = MockProvider::sequence(vec![
        tool_turn("call_child", "ls", serde_json::json!({ "path": path })),
        text_turn("child done"),
    ]);
    let h = serve_on(
        Arc::new(Routed {
            main: Listed::of(main.clone()),
            agents: Arc::new(agents.clone()),
        }),
        main,
        dir.path(),
        dir.path(),
        false,
        default_agents(),
        true,
    );
    initialize(&h.client);
    assert_eq!(
        prompt_async(&h.client, &h.session, "go")
            .recv_timeout(WAIT)
            .unwrap()
            .unwrap()["stopReason"],
        "end_turn"
    );
    let (ask, params) = until_ask(&h.inbox, &mut Vec::new());
    let child = params["sessionId"].as_str().unwrap();
    let child_id = SessionId(child.parse().unwrap());
    let pending = prompt_async_with(&h.client, child, "keep going", Some("steer"));
    until(|| lock(&h.host.live).owner_of(child_id).is_some());
    h.host.engine.hold_events(|| ());
    allow(&h.client, &ask);
    assert_eq!(
        pending.recv_timeout(WAIT).unwrap().unwrap()["stopReason"],
        "end_turn"
    );
    let updates = drain(&h.inbox);
    assert!(
        updates
            .iter()
            .any(|p| is_terminal(p) && p["update"]["subagentSessionId"] == child)
    );
    assert_eq!(
        agents.requests()[1].messages.last().unwrap().content,
        [text("keep going")]
    );
}

#[test]
fn an_edit_ask_shows_the_lines_the_edit_would_change() {
    let dir = tempfile::tempdir().unwrap();
    let before: String = (1..=20)
        .map(|n| format!("line {n}\n"))
        .collect::<Vec<_>>()
        .concat();
    std::fs::write(dir.path().join("a.txt"), before).unwrap();
    let input = serde_json::json!({"path": "a.txt", "old_str": "line 12\n", "new_str": "twelve\n"});
    let h = serve(
        vec![tool_turn("call_edit", "edit", input), text_turn("done")],
        dir.path(),
        dir.path(),
    );
    set_option(&h, "mode", "ask").unwrap();
    let _end = prompt_async(&h.client, &h.session, "go");
    let (ask, params) = until_ask(&h.inbox, &mut Vec::new());
    let diff = params["toolCall"]["_meta"]["kage"]["diff"]
        .as_str()
        .unwrap();
    assert!(
        diff.contains("@@ -9,7 +9,7 @@\n line 9\n line 10\n line 11\n-line 12\n+twelve\n"),
        "{diff}"
    );
    allow(&h.client, &ask);
}

/// A bridge whose notifications can be inspected through its held updates.
fn test_bridge(h: &Harness) -> Bridge {
    Bridge {
        peer: h.client.clone().into(),
        commander: h.commander.clone(),
        connection: 0,
        live: Arc::clone(&h.host.live),
        ids: Arc::default(),
        waiters: Waiters::default(),
        deferred: Deferred::default(),
        models: h.host.shared_models(),
        shown: ShownBySession::default(),
        aliases: Arc::default(),
        seen: HashMap::new(),
        attempts: HashMap::new(),
        attempt_output: Arc::new(AtomicBool::new(false)),
        stops: HashMap::new(),
        tree: AgentTree::default(),
        subagents: Arc::new(AtomicBool::new(false)),
        kage_client: Arc::new(AtomicBool::new(false)),
        history_window: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        streaming: HashSet::new(),
        ended: HashMap::new(),
        commands: HashMap::new(),
        modes: HashMap::new(),
        names: HashMap::new(),
        statuses: HashMap::new(),
        fills: HashMap::new(),
        pruned_cost: HashMap::new(),
        compacting: HashMap::new(),
        compacting_started: HashSet::new(),
        paused: HashSet::new(),
        queued: HashSet::new(),
        held: Held::default(),
        approving: HashMap::new(),
        asks: AskSet::default(),
        seeds: Arc::default(),
        closed: Arc::default(),
    }
}

#[test]
fn a_client_that_attaches_later_hears_that_the_session_is_not_saved() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    let cwd = dir.path().display().to_string();
    let params = serde_json::json!({
        "sessionId": two_turns(dir.path()), "cwd": cwd, "mcpServers": [],
    });
    h.client.request("session/load", params.clone()).unwrap();
    let session = params["sessionId"].as_str().unwrap();
    let id = crate::engine::session_id_of(Path::new(&format!("{session}.jsonl"))).unwrap();
    lock(&h.host.live).observe(&kage_core::protocol::Envelope {
        session: id,
        seq: 0,
        event: kage_core::protocol::HostEvent::SavingStopped.into(),
    });
    let later = h.connect();
    later
        .client
        .request("session/load", params.clone())
        .unwrap();
    let told = updates_until(&later.inbox, session, "_kage/notice");
    assert!(
        told.last().unwrap()["update"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("no longer saved")),
        "{told:?}"
    );
}

#[test]
fn a_session_kage_could_not_save_refuses_a_fork_and_an_export() {
    let dir = tempfile::tempdir().unwrap();
    let source = two_turns(dir.path());
    let h = serve(Vec::new(), dir.path(), dir.path());
    let id = crate::engine::session_id_of(Path::new(&format!("{source}.jsonl"))).unwrap();
    let ask = |method: &str| {
        let params = serde_json::json!({ "sessionId": source });
        h.client.request(method, params)
    };
    ask("_kage/session/export").unwrap();
    lock(&h.host.live).observe(&kage_core::protocol::Envelope {
        session: id,
        seq: 0,
        event: kage_core::protocol::HostEvent::SavingStopped.into(),
    });
    for method in ["_kage/session/fork", "_kage/session/export"] {
        let refused = ask(method).unwrap_err();
        assert!(refused.message.contains("could not save"), "{refused:?}");
    }
}

#[test]
fn child_waiters_survive_a_rate_limit_and_settle_without_a_tree_node() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    let child = SessionId::new();
    let ids = Arc::new(Mutex::new(Ids::default()));
    lock(&ids).subagents.insert(child.to_string(), child);
    let waiters = Waiters::default();
    let (done, end) = crossbeam_channel::unbounded();
    lock(&waiters).insert(
        child,
        vec![PendingPrompt {
            id: kage_core::MessageId::new(),
            done,
        }],
    );
    let mut bridge = test_bridge(&h);
    bridge.ids = Arc::clone(&ids);
    bridge.waiters = Arc::clone(&waiters);
    bridge.subagents.store(true, Ordering::SeqCst);
    bridge.streaming.insert(child);
    bridge.paused.insert(child);
    let event = |outcome| kage_core::protocol::Envelope {
        session: child,
        seq: 0,
        event: kage_core::protocol::HostEvent::RunEnded {
            outcome,
            turn: None,
        }
        .into(),
    };
    bridge.handle(&event(RunOutcome::Failed {
        error: LoopError::RateLimited {
            message: "retry later".into(),
            retry_after_secs: None,
        },
    }));
    assert!(end.try_recv().is_err());
    assert!(lock(&waiters).contains_key(&child));
    assert!(lock(&ids).subagents.contains_key(&child.to_string()));
    bridge.handle(&event(RunOutcome::Completed));
    assert_eq!(
        end.recv_timeout(WAIT).unwrap().outcome,
        RunOutcome::Completed
    );
    assert!(lock(&waiters).is_empty());
    assert!(lock(&ids).subagents.is_empty());
}

#[test]
fn refused_child_admission_removes_only_its_own_waiter_and_owner() {
    for other_waiter in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let h = serve(Vec::new(), dir.path(), dir.path());
        let host = Arc::clone(&h.host);
        let child = SessionId::new();
        let parent = h.id;
        let (srv_r, cli_w) = std::io::pipe().unwrap();
        let (cli_r, srv_w) = std::io::pipe().unwrap();
        let (ready, prepared) = mpsc::channel();
        let (done, unrelated) = crossbeam_channel::unbounded();
        std::thread::spawn(move || {
            Arc::clone(&host)
                .serve_with(BufReader::new(srv_r), srv_w, move |agent| {
                    let mut live = lock(&host.live);
                    live.observe(&kage_core::protocol::Envelope {
                        session: child,
                        seq: 0,
                        event: kage_core::protocol::HostEvent::AgentSpawned {
                            parent,
                            tool_call_id: ToolCallId::new("missing"),
                            agent: "general".into(),
                            description: "not hosted".into(),
                            swarm: None,
                            background: false,
                        }
                        .into(),
                    });
                    lock(&agent.ids).subagents.insert(child.to_string(), child);
                    if other_waiter {
                        lock(&agent.waiters).insert(
                            child,
                            vec![PendingPrompt {
                                id: kage_core::MessageId::new(),
                                done,
                            }],
                        );
                        assert!(live.claim_prompt(child, agent.connection));
                    }
                    ready
                        .send((Arc::clone(&agent.waiters), agent.connection))
                        .unwrap();
                })
                .unwrap();
        });
        let (client, _inbox, _reader) = kage_jsonrpc::connect(BufReader::new(cli_r), cli_w);
        let (waiters, connection) = prepared.recv_timeout(WAIT).unwrap();
        let refused = prompt_async_with(&client, &child.to_string(), "no session", Some("steer"))
            .recv_timeout(WAIT)
            .unwrap()
            .unwrap_err();
        assert_eq!(refused.code, -32602);
        assert_eq!(
            lock(&waiters).get(&child).map_or(0, Vec::len),
            usize::from(other_waiter)
        );
        assert_eq!(
            lock(&h.host.live).owner_of(child),
            other_waiter.then_some(connection)
        );
        assert!(unrelated.try_recv().is_err());
        assert_eq!(h.mock.call_count(), 0);
    }
}

/// A foreground agent that ends while its parent's run goes on stays
/// in the live tree, so an attach meanwhile still sees it and the
/// agents under it keep their root; the end of the parent's run
/// prunes it.
#[test]
fn a_foreground_agent_stays_live_until_its_parents_run_ends() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    let root = SessionId::new();
    let child = SessionId::new();
    let mut live = lock(&h.host.live);
    let observe = |live: &mut super::live::Live,
                   session: SessionId,
                   event: kage_core::protocol::HostEvent| {
        live.observe(&kage_core::protocol::Envelope {
            session,
            seq: 0,
            event: event.into(),
        });
    };
    let working = |working: bool| kage_core::protocol::HostEvent::StateChanged {
        state: kage_core::protocol::SessionState {
            working,
            ..Default::default()
        },
    };
    observe(&mut live, root, working(true));
    observe(
        &mut live,
        child,
        kage_core::protocol::HostEvent::AgentSpawned {
            parent: root,
            tool_call_id: ToolCallId::new("call_agent"),
            agent: "general".into(),
            description: "work".into(),
            swarm: None,
            background: false,
        },
    );
    observe(&mut live, child, kage_core::protocol::HostEvent::RunStarted);
    observe(
        &mut live,
        child,
        kage_core::protocol::HostEvent::RunEnded {
            outcome: RunOutcome::Completed,
            turn: None,
        },
    );
    assert!(live.in_use(child), "the parent's run still goes on");
    observe(&mut live, root, working(false));
    observe(
        &mut live,
        root,
        kage_core::protocol::HostEvent::RunEnded {
            outcome: RunOutcome::Completed,
            turn: None,
        },
    );
    assert!(!live.in_use(child), "the parent's run ended");
}

#[test]
fn child_prompt_ownership_checks_every_owned_ancestor() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    let root = SessionId::new();
    let child = SessionId::new();
    let grandchild = SessionId::new();
    let mut live = lock(&h.host.live);
    for (session, parent) in [(child, root), (grandchild, child)] {
        live.observe(&kage_core::protocol::Envelope {
            session,
            seq: 0,
            event: kage_core::protocol::HostEvent::AgentSpawned {
                parent,
                tool_call_id: ToolCallId::new(session.to_string()),
                agent: "general".into(),
                description: "work".into(),
                swarm: None,
                background: false,
            }
            .into(),
        });
    }
    let first_lifetime = live.steering_lifetime(child).unwrap();
    assert!(live.claim_prompt(root, 1));
    assert!(!live.claim_prompt(grandchild, 2));
    assert!(live.claim_prompt(grandchild, 1));
    live.release_prompts_of(1);
    assert!(live.claim_prompt(child, 1));
    assert!(!live.claim_prompt(grandchild, 2));
    assert!(live.claim_prompt(SessionId::new(), 2));
    for event in [
        kage_core::protocol::HostEvent::AgentPaused {
            reason: "rate limited".into(),
        },
        kage_core::protocol::HostEvent::RunEnded {
            outcome: RunOutcome::Failed {
                error: LoopError::RateLimited {
                    message: "retry later".into(),
                    retry_after_secs: None,
                },
            },
            turn: None,
        },
    ] {
        live.observe(&kage_core::protocol::Envelope {
            session: child,
            seq: 0,
            event: event.into(),
        });
    }
    assert_eq!(live.owner_of(child), Some(1));
    assert!(live.steerable_subagent(child));
    assert!(!live.claim_prompt(child, 2));
    live.observe(&kage_core::protocol::Envelope {
        session: child,
        seq: 0,
        event: kage_core::protocol::HostEvent::RunStarted.into(),
    });
    assert!(live.steerable_subagent(child));
    live.observe(&kage_core::protocol::Envelope {
        session: child,
        seq: 0,
        event: kage_core::protocol::HostEvent::RunEnded {
            outcome: RunOutcome::Completed,
            turn: None,
        }
        .into(),
    });
    assert!(!live.steerable_subagent(child));
    assert_eq!(live.owner_of(child), None);
    assert!(first_lifetime.load(Ordering::SeqCst));
    live.observe(&kage_core::protocol::Envelope {
        session: child,
        seq: 0,
        event: kage_core::protocol::HostEvent::AgentSpawned {
            parent: root,
            tool_call_id: ToolCallId::new("again"),
            agent: "general".into(),
            description: "resume".into(),
            swarm: None,
            background: false,
        }
        .into(),
    });
    let next_lifetime = live.steering_lifetime(child).unwrap();
    assert!(!Arc::ptr_eq(&first_lifetime, &next_lifetime));
    assert!(!next_lifetime.load(Ordering::SeqCst));
    assert!(live.claim_prompt(child, 2));
    live.release_child_prompt(child, 2, &first_lifetime);
    assert_eq!(live.owner_of(child), Some(2));
}

#[test]
fn cancelling_a_subagent_withdraws_its_ask_and_the_parent_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let task = serde_json::json!({"description": "list files", "prompt": "list"});
    let h = serve(
        vec![
            tool_turn("call_agent", "agent", task),
            tool_turn("call_child", "ls", serde_json::json!({ "path": path })),
            text_turn("parent done"),
        ],
        dir.path(),
        dir.path(),
    );
    initialize(&h.client);
    let prompt_end = prompt_async(&h.client, &h.session, "go");

    let (ask, params) = until_ask(&h.inbox, &mut Vec::new());
    let child = params["sessionId"].clone();
    assert_ne!(child, h.session);
    let child_id = SessionId(child.as_str().unwrap().parse().unwrap());
    let child_end = prompt_async_with(&h.client, child.as_str().unwrap(), "more", Some("steer"));
    until(|| lock(&h.host.live).owner_of(child_id).is_some());
    h.host.engine.hold_events(|| ());
    h.client
        .notify("session/cancel", serde_json::json!({"sessionId": child}))
        .unwrap();

    let notes = until_terminal(&h.inbox);
    let withdrawn = notes
        .iter()
        .position(|(method, p)| method == "$/cancel_request" && p["requestId"] == ask);
    assert!(withdrawn.is_some(), "{notes:#?}");
    let (_, terminal) = notes.last().unwrap();
    assert_eq!(terminal["sessionId"], h.session);
    assert_eq!(terminal["update"]["subagentSessionId"], child);
    assert_eq!(terminal["update"]["state"], "cancelled");
    assert_eq!(
        child_end.recv_timeout(WAIT).unwrap().unwrap()["stopReason"],
        "cancelled"
    );
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
}

#[test]
fn a_cancelled_prompt_answers_after_its_subagents_end() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let task = serde_json::json!({"description": "list files", "prompt": "list"});
    let h = serve(
        vec![
            tool_turn("call_agent", "agent", task),
            tool_turn("call_child", "ls", serde_json::json!({ "path": path })),
        ],
        dir.path(),
        dir.path(),
    );
    initialize(&h.client);
    let prompt_end = prompt_async(&h.client, &h.session, "go");

    let (ask, params) = until_ask(&h.inbox, &mut Vec::new());
    let child = params["sessionId"].clone();
    h.client
        .notify(
            "session/cancel",
            serde_json::json!({"sessionId": h.session}),
        )
        .unwrap();

    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "cancelled");
    let notes: Vec<_> = std::iter::from_fn(|| h.inbox.try_recv().ok())
        .filter_map(|message| match message {
            Inbound::Notification { method, params } => Some((method, params)),
            Inbound::Request { .. } => None,
        })
        .collect();
    let terminal = notes.iter().position(|(_, p)| is_terminal(p));
    let withdrawn = notes
        .iter()
        .position(|(method, p)| method == "$/cancel_request" && p["requestId"] == ask);
    assert!(withdrawn.is_some() && withdrawn < terminal, "{notes:#?}");
    let (_, terminal) = &notes[terminal.unwrap()];
    assert_eq!(terminal["update"]["subagentSessionId"], child);
    assert_eq!(terminal["update"]["state"], "cancelled");
}

/// One provider call that fails with a rate limit carrying a tiny
/// retry hint, so the loop's own retries stay fast in tests.
fn rate_limited() -> Script {
    vec![Err(ProviderError::RateLimited {
        retry_after: Some(Duration::from_millis(5)),
        body: None,
    })]
}

fn swarm_input(items: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "description": "review crates",
        "agent": "general",
        "prompt_template": "review {{item}}",
        "items": items,
    })
}

#[test]
fn a_swarm_call_announces_its_members_and_batch() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_agents(
        vec![
            tool_turn("call_s", "swarm", swarm_input(&["kage-core", "kage-tui"])),
            text_turn("core done"),
            text_turn("tui done"),
            text_turn("parent done"),
        ],
        dir.path(),
        dir.path(),
        AgentSetup {
            max_running: 1,
            ..default_agents()
        },
    );
    initialize(&h.client);
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    let updates = drain(&h.inbox);

    let announced = updates
        .iter()
        .find(|p| {
            p["update"]["toolCallId"] == "call_s"
                && p["update"]["_meta"]["kage"]["swarm"].is_object()
        })
        .expect("the swarm call announces its members");
    let meta = &announced["update"]["_meta"]["kage"]["swarm"];
    assert_eq!(
        meta["members"],
        serde_json::json!(["kage-core", "kage-tui"])
    );
    assert_eq!(meta["template"], "review {{item}}");

    let members: Vec<_> = updates
        .iter()
        .filter(|p| {
            p["update"]["sessionUpdate"] == "subagent_update" && p["update"]["swarm"].is_object()
        })
        .map(|p| &p["update"])
        .collect();
    assert_eq!(members.len(), 2, "{updates:#?}");
    let batch = members[0]["swarm"]["id"].as_str().unwrap().to_owned();
    assert!(batch.starts_with("swarm_"), "{batch}");
    assert_eq!(members[0]["swarm"]["index"], 0);
    assert_eq!(members[0]["swarm"]["item"], "kage-core");
    assert_eq!(members[0]["swarm"]["total"], 2);
    assert_eq!(members[1]["swarm"]["id"], batch.as_str());
    assert_eq!(members[1]["swarm"]["index"], 1);
    assert_eq!(members[1]["swarm"]["item"], "kage-tui");
    for member in &members {
        assert_eq!(member["task"], "review crates");
    }
    let states: Vec<_> = updates
        .iter()
        .filter(|p| is_terminal(p))
        .map(|p| p["update"]["state"].clone())
        .collect();
    assert_eq!(states, ["completed", "completed"]);
}

#[test]
fn a_rate_limited_swarm_child_pauses_with_a_reason_and_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let mut scripts = vec![tool_turn("call_s", "swarm", swarm_input(&["a", "b"]))];
    scripts.push(text_turn("a done"));
    scripts.extend(std::iter::repeat_n(rate_limited(), 5));
    scripts.push(text_turn("b done"));
    scripts.push(text_turn("parent done"));
    let h = serve_agents(
        scripts,
        dir.path(),
        dir.path(),
        AgentSetup {
            max_running: 1,
            ..default_agents()
        },
    );
    initialize(&h.client);
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    let updates = drain(&h.inbox);

    let announced = updates
        .iter()
        .find(|p| p["update"]["swarm"]["item"] == "b")
        .expect("b announced");
    let b = announced["update"]["subagentSessionId"].as_str().unwrap();
    let paused_at = updates
        .iter()
        .position(|p| p["update"]["subagentSessionId"] == b && p["update"]["state"] == "paused")
        .expect("b pauses");
    let reason = updates[paused_at]["update"]["reason"].as_str().unwrap();
    assert!(reason.contains("Rate limited"), "{reason}");
    let terminal_at = updates
        .iter()
        .position(|p| is_terminal(p) && p["update"]["subagentSessionId"] == b)
        .expect("b ends");
    assert!(paused_at < terminal_at, "{updates:#?}");
    let running_again = updates
        .iter()
        .skip(paused_at)
        .position(|p| p["update"]["subagentSessionId"] == b && p["update"]["state"] == "running")
        .map(|at| at + paused_at)
        .expect("b reports running again");
    assert!(running_again < terminal_at, "{updates:#?}");
    assert_eq!(updates[terminal_at]["update"]["state"], "completed");
    let failed = updates.iter().any(|p| {
        is_terminal(p) && p["update"]["subagentSessionId"] == b && p["update"]["state"] == "failed"
    });
    assert!(!failed, "{updates:#?}");
}

#[test]
fn a_failed_swarm_member_resumes_from_the_wire() {
    let dir = tempfile::tempdir().unwrap();
    // The open session is recorded, so it has swarm children to resume.
    // Member b fails on an auth error, which no requeue retries. The
    // parent's title call runs on the title queue, so it never takes a
    // run script.
    let h = serve_agents_titled(
        vec![
            tool_turn("call_s", "swarm", swarm_input(&["a", "b"])),
            text_turn("a done"),
            vec![Err(ProviderError::Auth("boom".into()))],
            text_turn("parent done"),
            text_turn("b resumed"),
        ],
        vec![text_turn("Parent title")],
        dir.path(),
        dir.path(),
        AgentSetup {
            max_running: 1,
            ..default_agents()
        },
    );
    initialize(&h.client);
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    let updates = drain(&h.inbox);
    let announced = updates
        .iter()
        .find(|p| p["update"]["swarm"]["item"] == "b")
        .expect("b announced");
    let b = announced["update"]["subagentSessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let batch = announced["update"]["swarm"]["id"].clone();
    let call = announced["update"]["toolCallId"].clone();
    let failed = updates
        .iter()
        .find(|p| is_terminal(p) && p["update"]["subagentSessionId"] == b)
        .expect("b ends");
    assert_eq!(failed["update"]["state"], "failed");

    // The parent's title call follows its first turn. Waiting for its
    // recorded title keeps the call from consuming b's resumed script.
    let title = updates
        .iter()
        .find(|p| {
            p["update"]["sessionUpdate"] == "session_info_update"
                && p["update"]["title"] == "Parent title"
        })
        .cloned()
        .unwrap_or_else(|| {
            loop {
                let Inbound::Notification { params, .. } =
                    h.inbox.recv_timeout(WAIT).expect("no title update")
                else {
                    continue;
                };
                if params["update"]["sessionUpdate"] == "session_info_update"
                    && params["update"]["title"] == "Parent title"
                {
                    break params;
                }
            }
        });
    assert_eq!(title["update"]["title"], "Parent title");

    // A session that is no swarm child refuses the whole request.
    let stranger = SessionId::new().to_string();
    let refused = h.client.request(
        "_kage/swarm/resume",
        serde_json::json!({"sessionId": h.session, "members": {&stranger: "go on"}}),
    );
    assert!(refused.is_err(), "{refused:?}");

    // Resuming the failed member continues it on its own card.
    let resumed = h
        .client
        .request(
            "_kage/swarm/resume",
            serde_json::json!({"sessionId": h.session, "members": {&b: "go on"}}),
        )
        .unwrap();
    assert_eq!(resumed["resumed"], serde_json::json!([b]));
    let updates: Vec<_> = until_terminal(&h.inbox)
        .into_iter()
        .map(|(_, p)| p)
        .collect();
    let reannounced = updates
        .iter()
        .find(|p| p["update"]["subagentSessionId"] == b && p["update"]["swarm"].is_object())
        .expect("b re-announced");
    assert_eq!(reannounced["update"]["swarm"]["id"], batch);
    assert_eq!(reannounced["update"]["swarm"]["item"], "b");
    assert_eq!(reannounced["update"]["toolCallId"], call);
    let states: Vec<_> = updates
        .iter()
        .filter(|p| p["sessionId"] == h.session && p["update"]["subagentSessionId"] == b)
        .filter_map(|p| p["update"]["state"].as_str())
        .collect();
    assert_eq!(states, ["queued", "running", "completed"], "{updates:#?}");
    assert!(updates.iter().any(|p| p["sessionId"] == b));
}

#[test]
fn the_swarm_option_toggles_swarm_mode_with_enter_and_exit_notices() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(vec![text_turn("ok")], dir.path(), dir.path());

    let created = set_option(&h, "swarm", "on").unwrap();
    let options = created["configOptions"].as_array().unwrap();
    assert_eq!(options[3]["id"], "swarm");
    assert_eq!(options[3]["currentValue"], "on");
    assert_eq!(values_of(&options[3], "value"), ["off", "on"]);
    // A change the client made rides the response, so only the notice
    // follows.
    let updates = updates_until(&h.inbox, &h.session, "_kage/notice");
    let notice = updates.last().unwrap();
    assert_eq!(notice["update"]["tone"], "info");
    assert_eq!(notice["update"]["text"], "Swarm mode on");

    let cleared = set_option(&h, "swarm", "off").unwrap();
    assert_eq!(cleared["configOptions"][3]["currentValue"], "off");
    let updates = updates_until(&h.inbox, &h.session, "_kage/notice");
    let notice = updates.last().unwrap();
    assert_eq!(notice["update"]["tone"], "info");
    assert_eq!(notice["update"]["text"], "Swarm mode off");
}

#[test]
fn the_goal_option_sets_and_clears_the_goal() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(vec![text_turn("ok")], dir.path(), dir.path());

    let created = set_option(&h, "goal", "ship it").unwrap();
    let options = created["configOptions"].as_array().unwrap();
    assert_eq!(options[4]["id"], "goal");
    assert_eq!(options[4]["type"], "text");
    assert_eq!(options[4]["currentValue"], "ship it");

    let cleared = set_option(&h, "goal", "").unwrap();
    assert_eq!(cleared["configOptions"][4]["currentValue"], "");
}

#[test]
fn a_set_goal_is_sent_to_the_agent_checked_each_turn_and_clearing_stops_the_checks() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_titled(
        vec![
            text_turn("hello"),  // the "first" turn
            text_turn("on it"),  // the turn the goal set starts
            text_turn("YES"),    // the check after it: met
            text_turn("again"),  // the "go" turn
            text_turn("NO"),     // the check after it: reopens the goal
            text_turn("fixing"), // the turn the nudge starts
            text_turn("YES"),    // the check after it: met again
            text_turn("done"),   // the "last" turn
        ],
        vec![text_turn("T1")], // the "first" turn's title call
        dir.path(),
        dir.path(),
    );

    // No goal: the turn and its title call are the only provider calls.
    // The title call runs on its own thread, so wait for it to land.
    let response = prompt(&h.client, &h.session, "first");
    assert_eq!(response["stopReason"], "end_turn");
    let deadline = Instant::now() + WAIT;
    while h.mock.call_count() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(h.mock.call_count(), 2);

    // Setting a goal sends it to the agent as a turn of its own, and
    // meeting the goal reaches the client as a success notice.
    let created = set_option(&h, "goal", "ship it").unwrap();
    assert_eq!(created["configOptions"][4]["currentValue"], "ship it");
    let deadline = Instant::now() + WAIT;
    while h.mock.call_count() < 4 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(h.mock.call_count(), 4);
    let requests = h.mock.requests();
    let intro = requests[2].messages.last().unwrap();
    let Content::Text { text } = &intro.content[0] else {
        panic!("text intro");
    };
    assert!(text.contains("Work toward this goal: ship it"), "{text}");
    let deadline = Instant::now() + WAIT;
    let mut texts: Vec<String> = Vec::new();
    loop {
        texts.extend(notice_texts(&h.inbox));
        if h.mock.call_count() >= 4 && texts.iter().any(|t| t == "Goal met: ship it") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "count {}, {texts:?}",
            h.mock.call_count()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(h.mock.call_count(), 4);

    // A later turn is still checked; a not-met verdict reopens the
    // goal and keeps the session working until the check says met.
    let response = prompt(&h.client, &h.session, "go");
    assert_eq!(response["stopReason"], "end_turn");
    let deadline = Instant::now() + WAIT;
    let mut texts: Vec<String> = Vec::new();
    loop {
        texts.extend(notice_texts(&h.inbox));
        let reopened = texts
            .iter()
            .any(|t| t == "The goal is not met yet. Continuing (1/8)");
        let met = texts.iter().any(|t| t == "Goal met: ship it");
        if h.mock.call_count() >= 8 && reopened && met {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "count {}, {texts:?}",
            h.mock.call_count()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(h.mock.call_count(), 8);

    // Clearing the goal stops the checks.
    let cleared = set_option(&h, "goal", "").unwrap();
    assert_eq!(cleared["configOptions"][4]["currentValue"], "");
    let response = prompt(&h.client, &h.session, "last");
    assert_eq!(response["stopReason"], "end_turn");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(h.mock.call_count(), 9);
}

#[test]
fn initialize_advertises_image_audio_and_embedded_context() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    let params = serde_json::json!({"protocolVersion": PROTOCOL_VERSION, "clientCapabilities": {}});
    let init = h.client.request("initialize", params).unwrap();
    let caps = &init["agentCapabilities"]["promptCapabilities"];
    assert_eq!(caps["image"], true);
    assert_eq!(caps["embeddedContext"], true);
    assert_eq!(caps["audio"], true);
    assert_eq!(init["agentCapabilities"]["steer"], true);
    let cwd = std::env::current_dir().unwrap().display().to_string();
    assert_eq!(
        init["_meta"]["kage"]["cwd"], cwd,
        "a client without a directory learns the server's"
    );
    let defaults = init["_meta"]["kage"]["configOptions"].as_array().unwrap();
    let current = |id: &str| {
        defaults
            .iter()
            .find(|option| option["id"] == id)
            .map(|option| option["currentValue"].clone())
    };
    assert_eq!(current("model"), Some(serde_json::json!("mock/m")));
    assert_eq!(current("mode"), Some(serde_json::json!("accept-edits")));
}

#[test]
fn a_client_that_offers_display_details_still_gets_plain_tool_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let path = dir.path().display().to_string();
    let h = serve(
        vec![
            tool_turn("call_ls", "ls", serde_json::json!({ "path": path })),
            text_turn("done"),
        ],
        dir.path(),
        sessions.path(),
    );
    let params = serde_json::json!({
        "protocolVersion": PROTOCOL_VERSION,
        "clientCapabilities": {"_meta": {"kage": {"display": {"version": 1}}}},
    });
    let init = h.client.request("initialize", params).unwrap();
    assert!(init["_meta"]["kage"].is_object());
    assert_eq!(init["_meta"]["kage"].get("display"), None);

    let prompt_end = prompt_async(&h.client, &h.session, "go");
    let mut updates = Vec::new();
    let (ask, _) = until_ask(&h.inbox, &mut updates);
    allow(&h.client, &ask);
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    updates.extend(drain(&h.inbox));
    let ended = updates
        .iter()
        .map(|params| &params["update"])
        .find(|update| update["toolCallId"] == "call_ls" && update["status"] == "completed")
        .expect("the call completed");
    assert_eq!(
        ended["content"],
        serde_json::json!([{
            "type": "content",
            "content": {"type": "text", "text": "f a.txt"},
        }])
    );
    let requests = h.mock.requests();
    let told: Vec<&str> = requests
        .last()
        .unwrap()
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            Content::ToolResultBlock { output, .. } => Some(output.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(told, ["f a.txt"], "the model reads the same text");
}

#[test]
fn prompt_blocks_reach_the_engine_as_content() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(vec![text_turn("ok")], dir.path(), dir.path());
    let params = serde_json::json!({
        "sessionId": h.session,
        "prompt": [
            {"type": "text", "text": "review these"},
            {"type": "resource", "resource": {
                "uri": "file:///w/a.rs", "mimeType": "text/rust", "text": "fn a() {}",
            }},
            {"type": "resource_link", "uri": "file:///w/b.rs", "name": "b.rs"},
            {"type": "resource_link", "uri": "https://example.com/doc", "name": "doc"},
            {"type": "image", "data": "aGk=", "mimeType": "image/png"},
            {"type": "resource", "resource": {
                "uri": "file:///w/c.png", "mimeType": "image/png", "blob": "aGk=",
            }},
            {"type": "resource", "resource": {"uri": "file:///w/d.bin", "blob": "AAAA"}},
            {"type": "audio", "data": "AAAA", "mimeType": "audio/wav"},
        ],
    });
    let response = h.client.request("session/prompt", params).unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    let image = || Content::Image {
        source: MediaSource::Base64 {
            data: "aGk=".into(),
        },
        mime: "image/png".into(),
    };
    let request = h.mock.requests().swap_remove(0);
    assert_eq!(
        request.messages.last().unwrap().content,
        [
            text("review these"),
            text("<resource uri=\"file:///w/a.rs\" mime=\"text/rust\">\nfn a() {}\n</resource>"),
            text("Referenced file: /w/b.rs"),
            text("Referenced resource: https://example.com/doc (doc)"),
            image(),
            image(),
            text("[binary resource file:///w/d.bin: application/octet-stream]"),
            Content::Audio {
                source: MediaSource::Base64 {
                    data: "AAAA".into(),
                },
                mime: "audio/wav".into(),
            },
        ]
    );
}

#[test]
fn a_very_large_paste_is_saved_and_the_model_gets_its_path() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(
        vec![text_turn("read it"), text_turn("title")],
        dir.path(),
        dir.path(),
    );
    let params = serde_json::json!({"cwd": dir.path(), "mcpServers": []});
    let created = h.client.request("session/new", params).unwrap();
    let paste = Paste::new(1, "a line\n".repeat(20_000));
    let params = serde_json::json!({
        "sessionId": created["sessionId"],
        "prompt": [ContentBlock::text("sum up [paste #1]"), paste.block()],
    });
    h.client.request("session/prompt", params).unwrap();
    let request = h.mock.requests().swap_remove(0);
    let Some(Content::Text { text }) = request.messages.last().unwrap().content.last() else {
        panic!("the paste became no text: {request:#?}");
    };
    let (says, path) = text.rsplit_once(": ").unwrap();
    assert_eq!(says, "[paste #1] is saved as a file, 136 KB in 20000 lines");
    assert_eq!(std::fs::read_to_string(path).unwrap(), *paste.text);
}

#[test]
fn an_unknown_prompt_block_is_omitted_with_a_note() {
    let content = prompt_content(ContentBlock::Unknown);
    assert_eq!(content, text("[unsupported block omitted]"));
}

#[test]
fn a_resource_without_text_or_blob_is_omitted_with_a_note() {
    let block = ContentBlock::Resource(EmbeddedResource {
        resource: serde_json::json!({ "uri": "file:///w/e.txt" }),
    });
    let content = prompt_content(block);
    assert_eq!(content, text("[resource omitted]"));
}

#[test]
fn an_image_only_prompt_to_a_text_only_model_answers_invalid_params() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_with(
        vec![],
        dir.path(),
        dir.path(),
        false,
        Modalities::of(&[Modality::Text]),
    );
    let params = serde_json::json!({
        "sessionId": h.session,
        "prompt": [{"type": "image", "data": "aGk=", "mimeType": "image/png"}],
    });
    let err = h.client.request("session/prompt", params).unwrap_err();
    assert_eq!(err.code, -32602);
    assert!(
        err.message.contains("does not accept images"),
        "{}",
        err.message
    );
}

#[test]
fn a_refused_image_prompt_leaves_the_run_in_flight_alone() {
    let dir = tempfile::tempdir().unwrap();
    let input = serde_json::json!({ "path": dir.path().display().to_string() });
    let h = serve_with(
        vec![tool_turn("call_1", "ls", input), text_turn("done")],
        dir.path(),
        dir.path(),
        false,
        Modalities::of(&[Modality::Text]),
    );
    let running = prompt_async(&h.client, &h.session, "go");
    let (ask, _) = until_ask(&h.inbox, &mut Vec::new());

    for delivery in ["steer", "queue"] {
        let params = serde_json::json!({
            "sessionId": h.session,
            "prompt": [{"type": "image", "data": "aGk=", "mimeType": "image/png"}],
            "delivery": delivery,
        });
        let err = h.client.request("session/prompt", params).unwrap_err();
        assert_eq!(err.code, -32602, "{delivery}");
        assert!(err.message.contains("does not accept images"));
        assert!(running.try_recv().is_err(), "{delivery} ended the run");
    }

    let outcome = serde_json::json!({"outcome": {"outcome": "selected", "optionId": "allow"}});
    h.client.respond(&ask, Ok(outcome)).unwrap();
    let response = running.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
}

#[test]
fn allow_for_this_session_stops_the_next_identical_ask() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let input = serde_json::json!({ "path": path });
    let h = serve(
        vec![
            tool_turn("call_1", "ls", input.clone()),
            tool_turn("call_2", "ls", input),
            text_turn("done"),
        ],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "go");

    let (ask, params) = until_ask(&h.inbox, &mut Vec::new());
    let options: Vec<_> = params["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| (o["optionId"].as_str().unwrap(), o["kind"].as_str().unwrap()))
        .collect();
    assert_eq!(
        options,
        [
            ("allow", "allow_once"),
            ("allow_session", "allow_always"),
            ("allow_always", "allow_always"),
            ("reject", "reject_once"),
        ]
    );
    assert_eq!(params["options"][1]["name"], "Allow ls for this session");
    let outcome =
        serde_json::json!({"outcome": {"outcome": "selected", "optionId": "allow_session"}});
    h.client.respond(&ask, Ok(outcome)).unwrap();

    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    let asked_again = std::iter::from_fn(|| h.inbox.try_recv().ok())
        .any(|message| matches!(message, Inbound::Request { .. }));
    assert!(!asked_again);
    let turn = h.mock.requests().swap_remove(2);
    let results: Vec<_> = turn
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|c| match c {
            Content::ToolResultBlock { is_error, .. } => Some(*is_error),
            _ => None,
        })
        .collect();
    assert_eq!(results, [false, false]);
}

#[test]
fn a_command_edited_in_the_approval_runs_and_the_model_reads_both() {
    let dir = tempfile::tempdir().unwrap();
    let input = serde_json::json!({ "command": "printf one" });
    let h = serve(
        vec![
            tool_turn("call_1", "shell", input.clone()),
            tool_turn("call_2", "shell", input),
            text_turn("done"),
        ],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "go");

    let mut updates = Vec::new();
    let (ask, params) = until_ask(&h.inbox, &mut updates);
    let approval = &params["toolCall"]["_meta"]["kage"]["approval"];
    assert_eq!(approval["editable"], true, "{params}");
    let options = params["options"].as_array().unwrap();
    assert!(
        options.iter().all(|o| o["optionId"] != "allow_always"),
        "a rule asks for this command, so no rule can allow it: {params}"
    );
    let answer = |option: &str, approval: serde_json::Value| {
        serde_json::json!({
            "outcome": {"outcome": "selected", "optionId": option},
            "_meta": {"kage": {"approval": approval}},
        })
    };
    let edited = answer("allow", serde_json::json!({ "command": "printf two" }));
    h.client.respond(&ask, Ok(edited)).unwrap();
    let (ask, _) = until_ask(&h.inbox, &mut updates);
    let refused = answer("reject", serde_json::json!({ "message": "use echo" }));
    h.client.respond(&ask, Ok(refused)).unwrap();
    prompt_end.recv_timeout(WAIT).unwrap().unwrap();

    let told = serde_json::to_string(&h.mock.requests().swap_remove(2).messages).unwrap();
    for part in ["printf one", "printf two", "two", "They said: use echo"] {
        assert!(told.contains(part), "{part} is missing from {told}");
    }
    assert!(
        updates
            .iter()
            .any(|update| update["update"]["rawInput"]["command"] == "printf two"),
        "the client must learn the command that ran"
    );
}

#[test]
fn plan_mode_refuses_a_write_and_announces_entry_and_exit() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("new.txt");
    let h = serve(
        vec![
            tool_turn(
                "call_w",
                "write",
                serde_json::json!({"path": file.display().to_string(), "content": "nope"}),
            ),
            text_turn("still planning"),
        ],
        dir.path(),
        dir.path(),
    );

    let set = set_option(&h, "mode", "plan").unwrap();
    assert_eq!(
        current_values(&set),
        ["mock/m", "default", "plan", "off", ""]
    );
    let updates = updates_until(&h.inbox, &h.session, "current_mode_update");
    assert_eq!(updates.last().unwrap()["update"]["currentModeId"], "plan");

    let response = prompt(&h.client, &h.session, "investigate");
    assert_eq!(response["stopReason"], "end_turn");
    let updates = drain(&h.inbox);
    let refused = updates
        .iter()
        .find(|p| p["update"]["toolCallId"] == "call_w" && p["update"]["status"] == "failed")
        .expect("the write is refused");
    assert!(
        refused["update"]["content"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("plan mode is on"),
        "{refused}"
    );
    assert!(!file.exists(), "the write must not execute");

    let set = set_option(&h, "mode", "accept-edits").unwrap();
    assert_eq!(
        current_values(&set),
        ["mock/m", "default", "accept-edits", "off", ""]
    );
    let updates = updates_until(&h.inbox, &h.session, "current_mode_update");
    assert_eq!(
        updates.last().unwrap()["update"]["currentModeId"],
        "accept-edits"
    );
}

#[test]
fn a_plan_review_offers_three_options_and_approve_resumes_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(
        vec![
            tool_turn(
                "call_p",
                "exit_plan",
                serde_json::json!({"plan": "# Fix\n\n1. Edit a.rs"}),
            ),
            text_turn("doing the work"),
        ],
        dir.path(),
        dir.path(),
    );
    set_option(&h, "mode", "plan").unwrap();
    updates_until(&h.inbox, &h.session, "current_mode_update");

    let prompt_end = prompt_async(&h.client, &h.session, "plan it");
    let mut updates = Vec::new();
    let (ask, params) = until_ask(&h.inbox, &mut updates);
    assert_eq!(params["toolCall"]["toolCallId"], "call_p");
    assert_eq!(params["toolCall"]["title"], "exit_plan");
    let options: Vec<&str> = params["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["optionId"].as_str().unwrap())
        .collect();
    assert_eq!(options, ["approve", "revise", "reject"]);
    assert_eq!(
        params["_meta"]["kage"]["planReview"]["plan"],
        "# Fix\n\n1. Edit a.rs"
    );

    let outcome = serde_json::json!({"outcome": {"outcome": "selected", "optionId": "approve"}});
    h.client.respond(&ask, Ok(outcome)).unwrap();
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    updates.extend(drain(&h.inbox));

    let ran = updates
        .iter()
        .find(|p| p["update"]["toolCallId"] == "call_p" && p["update"]["status"] == "completed")
        .expect("exit_plan runs once approved");
    assert!(
        ran["update"]["content"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("approved"),
        "{ran}"
    );
    assert!(updates.iter().any(|p| {
        p["update"]["sessionUpdate"] == "agent_message_chunk"
            && p["update"]["content"]["text"] == "doing the work"
    }));
    let modes: Vec<&str> = updates
        .iter()
        .filter(|p| p["update"]["sessionUpdate"] == "current_mode_update")
        .filter_map(|p| p["update"]["currentModeId"].as_str())
        .collect();
    assert_eq!(modes, ["accept-edits"], "plan mode ends with the approval");
}

#[test]
fn a_rejected_plan_ends_the_turn_like_a_denial() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(
        vec![tool_turn(
            "call_p",
            "exit_plan",
            serde_json::json!({"plan": "# Fix"}),
        )],
        dir.path(),
        dir.path(),
    );
    set_option(&h, "mode", "plan").unwrap();
    updates_until(&h.inbox, &h.session, "current_mode_update");

    let prompt_end = prompt_async(&h.client, &h.session, "plan it");
    let (ask, _) = until_ask(&h.inbox, &mut Vec::new());
    let outcome = serde_json::json!({"outcome": {"outcome": "selected", "optionId": "reject"}});
    h.client.respond(&ask, Ok(outcome)).unwrap();

    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        h.mock.call_count(),
        1,
        "a rejected plan must not resume the run"
    );
    let late = drain(&h.inbox);
    assert!(
        !late
            .iter()
            .any(|p| p["update"]["sessionUpdate"] == "current_mode_update"),
        "plan mode stays on: {late:?}"
    );
    assert!(
        !late.iter().any(|p| {
            p["update"]["sessionUpdate"] == "_kage/notice"
                && p["update"]["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("plan mode off"))
        }),
        "{late:?}"
    );
}

#[test]
fn a_revised_plan_delivers_the_text_to_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(
        vec![
            tool_turn("call_p", "exit_plan", serde_json::json!({"plan": "# Fix"})),
            text_turn("revised"),
        ],
        dir.path(),
        dir.path(),
    );
    set_option(&h, "mode", "plan").unwrap();
    updates_until(&h.inbox, &h.session, "current_mode_update");

    let prompt_end = prompt_async(&h.client, &h.session, "plan it");
    let (ask, _) = until_ask(&h.inbox, &mut Vec::new());
    let outcome = serde_json::json!({
        "outcome": {"outcome": "selected", "optionId": "revise"},
        "_meta": {"kage": {"planReview": {"revision": "cover the tests too"}}},
    });
    h.client.respond(&ask, Ok(outcome)).unwrap();

    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    until(|| h.mock.call_count() >= 2);
    let requests = h.mock.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests.iter().any(|request| request
            .messages
            .last()
            .is_some_and(|m| m.content == [text("cover the tests too")])),
        "the revision reaches the model as its own prompt"
    );
    // The revision runs as a fresh turn; the ended run's title call
    // may take the scripted turn, so only the turn boundary is
    // asserted on the wire.
    let mut updates = updates_until(&h.inbox, &h.session, "_kage/turn");
    updates.extend(drain(&h.inbox));
    assert!(
        !updates.iter().any(|p| {
            p["update"]["sessionUpdate"] == "current_mode_update"
                && p["update"]["currentModeId"] != "plan"
        }),
        "plan mode stays on through a revision: {updates:?}"
    );
}

fn usage(input: u64, output: u64) -> TokenUsage {
    TokenUsage {
        input,
        output,
        ..TokenUsage::default()
    }
}

fn message(role: Role, content: Vec<Content>, usage: Option<TokenUsage>) -> SessionEntry {
    SessionEntry::Message(MessageEntry {
        id: EntryId::new(),
        ts: chrono::Utc::now(),
        message: Arc::new(Message::new(role, content, None)),
        usage,
    })
}

/// A recorded title entry, so a resumed fixture counts as titled and
/// its first run kicks no title call.
fn titled(title: &str) -> SessionEntry {
    SessionEntry::Title(kage_session::SessionTitle {
        id: EntryId::new(),
        ts: chrono::Utc::now(),
        title: title.to_owned(),
    })
}

fn text(text: &str) -> Content {
    Content::Text { text: text.into() }
}

/// Records a session in `dir` created in `cwd` on `model`, `age`
/// minutes ago, and returns its id.
fn record(dir: &Path, cwd: &str, model: &str, age: i64, entries: &[SessionEntry]) -> String {
    record_as(dir, SessionId::new(), cwd, model, age, entries)
}

/// [`record`] under the fixed `session` id, so a test can host the
/// same session in the engine its file was recorded for.
fn record_as(
    dir: &Path,
    session: SessionId,
    cwd: &str,
    model: &str,
    age: i64,
    entries: &[SessionEntry],
) -> String {
    let header = Header {
        version: FORMAT_VERSION,
        session,
        id: EntryId::new(),
        ts: chrono::Utc::now() - chrono::Duration::minutes(age),
        cwd: cwd.into(),
        model: model.into(),
        backend: None,
        system_prompt: String::new(),
        parent_session: None,
        parent_entry: None,
    };
    record_header(dir, header, entries)
}

/// [`record`] with its header naming `parent`: an agent `parent`
/// started, or a fork of `parent`.
fn record_agent(dir: &Path, parent: SessionId, entries: &[SessionEntry]) -> String {
    let header = Header {
        version: FORMAT_VERSION,
        session: SessionId::new(),
        id: EntryId::new(),
        ts: chrono::Utc::now(),
        cwd: "/p".into(),
        model: "mock/m".into(),
        backend: None,
        system_prompt: String::new(),
        parent_session: Some(parent),
        parent_entry: None,
    };
    record_header(dir, header, entries)
}

/// Writes a session file of `header` and `entries` into `dir`.
fn record_header(dir: &Path, header: Header, entries: &[SessionEntry]) -> String {
    let session = header.session;
    let path = dir.join(format!("{session}.jsonl"));
    let mut writer = SessionWriter::create(&path, header).unwrap();
    for entry in entries {
        writer.append(entry).unwrap();
    }
    session.to_string()
}

/// Collects the `session/update` params of `session` until one of
/// `kind` arrives, and returns them all.
fn updates_until(
    inbox: &mpsc::Receiver<Inbound>,
    session: &str,
    kind: &str,
) -> Vec<serde_json::Value> {
    let mut updates = Vec::new();
    loop {
        if let Inbound::Notification { params, .. } = inbox.recv_timeout(WAIT).expect("no update")
            && params["sessionId"] == session
        {
            let done = params["update"]["sessionUpdate"] == kind;
            updates.push(params);
            if done {
                return updates;
            }
        }
    }
}

fn drain(inbox: &mpsc::Receiver<Inbound>) -> Vec<serde_json::Value> {
    let mut updates = Vec::new();
    while let Ok(Inbound::Notification { params, .. }) = inbox.try_recv() {
        updates.push(params);
    }
    updates
}

/// The text of every notice pending in the inbox, drained.
fn notice_texts(inbox: &mpsc::Receiver<Inbound>) -> Vec<String> {
    drain(inbox)
        .iter()
        .filter_map(|params| params["update"]["text"].as_str().map(str::to_owned))
        .collect()
}

fn update_kinds(updates: &[serde_json::Value]) -> Vec<&str> {
    updates
        .iter()
        .filter_map(|p| p["update"]["sessionUpdate"].as_str())
        .collect()
}

fn prompt(client: &Peer, session: &str, text: &str) -> serde_json::Value {
    let params = serde_json::json!({
        "sessionId": session,
        "prompt": [{"type": "text", "text": text}],
    });
    client.request("session/prompt", params).unwrap()
}

fn listed(client: &Peer, params: serde_json::Value) -> (Vec<String>, serde_json::Value) {
    let page = client.request("session/list", params).unwrap();
    let ids = page["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["sessionId"].as_str().unwrap().to_owned())
        .collect();
    (ids, page["nextCursor"].clone())
}

#[test]
fn session_list_hides_agents_filters_by_cwd_and_orders_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path();
    let parent = SessionId::new();
    let title = SessionEntry::Title(kage_session::SessionTitle {
        id: EntryId::new(),
        ts: chrono::Utc::now() - chrono::Duration::minutes(1),
        title: "Fix the build".into(),
    });
    let marker = SessionEntry::Custom(kage_session::Custom {
        id: EntryId::new(),
        ts: chrono::Utc::now(),
        kind: kage_session::list::AGENT_ENTRY_KIND.into(),
        data: serde_json::json!({ "parent": parent.to_string(), "agent": "explore" }),
    });
    let recent = record(sessions, "/p", "mock/m", 30, &[title]);
    let old = record(sessions, "/p", "mock/m", 10, &[]);
    record_agent(sessions, parent, &[marker]);
    let elsewhere = record(sessions, "/q", "mock/m", 5, &[]);
    let h = serve(Vec::new(), sessions, sessions);

    let page = h
        .client
        .request("session/list", serde_json::json!({ "cwd": "/p" }))
        .unwrap();
    assert_eq!(page["sessions"][0]["sessionId"], recent);
    assert_eq!(page["sessions"][0]["cwd"], "/p");
    assert_eq!(page["sessions"][0]["title"], "Fix the build");
    assert!(
        page["sessions"][0]["updatedAt"]
            .as_str()
            .unwrap()
            .ends_with('Z')
    );
    let (ids, next) = listed(&h.client, serde_json::json!({ "cwd": "/p" }));
    assert_eq!(ids, [recent.clone(), old.clone()]);
    assert!(next.is_null());
    let (ids, _) = listed(&h.client, serde_json::json!({}));
    assert_eq!(ids, [recent, elsewhere, old]);
}

#[test]
fn session_list_shows_a_fork_of_an_agent() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path();
    let (root, agent) = (SessionId::new(), SessionId::new());
    // The agent's marker, copied with its history, names the session
    // that started the agent, not the fork's source.
    let copied = SessionEntry::Custom(kage_session::Custom {
        id: EntryId::new(),
        ts: chrono::Utc::now(),
        kind: kage_session::list::AGENT_ENTRY_KIND.into(),
        data: serde_json::json!({ "parent": root.to_string(), "agent": "explore" }),
    });
    let fork = record_agent(sessions, agent, &[copied]);
    let h = serve(Vec::new(), sessions, sessions);

    let (ids, _) = listed(&h.client, serde_json::json!({}));
    assert_eq!(ids, [fork]);
}

#[test]
fn session_fork_names_an_image_only_prompt_without_text() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path();
    let image = || Content::Image {
        source: MediaSource::Base64 {
            data: "AAAA".into(),
        },
        mime: "image/png".into(),
    };
    let entries = [
        message(Role::User, vec![image()], None),
        message(Role::Assistant, vec![text("one")], None),
        message(Role::User, vec![image()], None),
    ];
    let source = record(sessions, "/p", "mock/m", 1, &entries);
    let h = serve(Vec::new(), sessions, sessions);
    let history = |id: &str| {
        let path = kage_session::find_by_prefix(sessions, id).unwrap().unwrap();
        kage_session::replay(&path).unwrap().history.len()
    };
    let fork = |before: serde_json::Value| {
        h.client
            .request(
                "_kage/session/fork",
                serde_json::json!({ "sessionId": source, "before": before }),
            )
            .map(|page| page["sessionId"].as_str().unwrap().to_owned())
    };
    let second = fork(serde_json::json!({ "occurrence": 1 })).unwrap();
    assert_eq!(
        history(&second),
        2,
        "copies through the first image-only turn"
    );
    let first = fork(serde_json::json!({})).unwrap();
    assert_eq!(
        history(&first),
        0,
        "the first image-only prompt has no past"
    );
    let textful = fork(serde_json::json!({ "text": "" })).unwrap_err();
    assert_eq!(
        textful.code, -32602,
        "empty text no longer matches a textless prompt"
    );
}

#[test]
fn session_fork_copies_up_to_the_named_prompt_and_links_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path();
    let turn = |prompt: &str, reply: &str| {
        [
            message(Role::User, vec![text(prompt)], None),
            message(Role::Assistant, vec![text(reply)], None),
        ]
    };
    let entries: Vec<SessionEntry> = [
        turn("again", "one"),
        turn("next", "two"),
        turn("again", "three"),
    ]
    .into_iter()
    .flatten()
    .collect();
    let source = record(sessions, "/p", "mock/m", 1, &entries);
    let h = serve(Vec::new(), sessions, sessions);
    let fork = |before: serde_json::Value| {
        let mut params = serde_json::json!({ "sessionId": source });
        if !before.is_null() {
            params["before"] = before;
        }
        h.client.request("_kage/session/fork", params)
    };
    let history = |id: &str| {
        let path = kage_session::find_by_prefix(sessions, id).unwrap().unwrap();
        kage_session::replay(&path).unwrap().history.len()
    };

    let second = fork(serde_json::json!({ "text": "again", "occurrence": 1 })).unwrap();
    let second = second["sessionId"].as_str().unwrap();
    assert_eq!(history(second), 4, "copies the two turns before it");
    let first = fork(serde_json::json!({ "text": "again" })).unwrap();
    assert_eq!(history(first["sessionId"].as_str().unwrap()), 0);
    let counted_back =
        fork(serde_json::json!({ "text": "again", "occurrence": 0, "later": 0 })).unwrap();
    assert_eq!(
        history(counted_back["sessionId"].as_str().unwrap()),
        4,
        "a later count names the prompt from the end, whatever occurrence says"
    );
    let whole = fork(serde_json::Value::Null).unwrap();
    assert_eq!(history(whole["sessionId"].as_str().unwrap()), 6);
    let missing = fork(serde_json::json!({ "text": "never" })).unwrap_err();
    assert_eq!(missing.code, -32602);

    let page = h
        .client
        .request("session/list", serde_json::json!({}))
        .unwrap();
    let listed = page["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["sessionId"] == second)
        .unwrap();
    assert_eq!(listed["_meta"]["kage"]["parentSessionId"], source);
}

#[test]
fn session_export_renders_the_recorded_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path();
    let source = record(
        sessions,
        "/p",
        "mock/m",
        1,
        &[
            message(Role::User, vec![text("explain the parser")], None),
            message(Role::Assistant, vec![text("it reads tokens")], None),
        ],
    );
    let h = serve(Vec::new(), sessions, sessions);

    let out = h
        .client
        .request(
            "_kage/session/export",
            serde_json::json!({ "sessionId": source }),
        )
        .unwrap();
    let markdown = out["markdown"].as_str().unwrap();
    assert!(markdown.contains("explain the parser"), "{markdown}");
    assert!(markdown.contains("it reads tokens"), "{markdown}");
    let unknown = h
        .client
        .request(
            "_kage/session/export",
            serde_json::json!({ "sessionId": "zz" }),
        )
        .unwrap_err();
    assert_eq!(unknown.code, -32602);
}

/// An external agent's session file holds its display history only,
/// so exporting it as a native transcript is refused.
#[test]
fn session_export_refuses_an_external_session() {
    let dir = tempfile::tempdir().unwrap();
    let header = Header {
        version: FORMAT_VERSION,
        session: SessionId::new(),
        id: EntryId::new(),
        ts: chrono::Utc::now(),
        cwd: dir.path().to_path_buf(),
        model: "external".into(),
        backend: Some(kage_session::entry::SessionBackend::ExternalAcp(
            kage_session::entry::ExternalAcpSession {
                agent_name: "fake".into(),
                protocol_version: 1,
                upstream_session_id: "up".into(),
            },
        )),
        system_prompt: String::new(),
        parent_session: None,
        parent_entry: None,
    };
    let source = record_header(dir.path(), header, &[]);
    let h = serve(Vec::new(), dir.path(), dir.path());
    let error = h
        .client
        .request(
            "_kage/session/export",
            serde_json::json!({ "sessionId": source }),
        )
        .unwrap_err();
    assert_eq!(error.code, -32602, "{error}");
}

#[test]
fn session_rename_names_the_session_for_every_client() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    let rename = |title: &str| {
        h.client.request(
            "_kage/session/rename",
            serde_json::json!({ "sessionId": h.session, "title": title }),
        )
    };

    assert_eq!(rename("  Parser work ").unwrap(), serde_json::json!({}));
    let updates = updates_until(&h.inbox, &h.session, "session_info_update");
    assert_eq!(updates.last().unwrap()["update"]["title"], "Parser work");
    assert_eq!(rename(" ").unwrap_err().code, -32602);
}

#[test]
fn session_compact_needs_an_open_session() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    let params = serde_json::json!({"cwd": dir.path(), "mcpServers": []});
    let created = h.client.request("session/new", params).unwrap();

    let compact = |id: &serde_json::Value| {
        h.client.request(
            "_kage/session/compact",
            serde_json::json!({ "sessionId": id }),
        )
    };
    assert_eq!(
        compact(&created["sessionId"]).unwrap(),
        serde_json::json!({})
    );
    assert_eq!(compact(&serde_json::json!("zz")).unwrap_err().code, -32602);
}

#[test]
fn session_list_pages_with_a_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path();
    let ids: Vec<String> = (0..52)
        .map(|age| record(sessions, "/p", "mock/m", age, &[]))
        .collect();
    let h = serve(Vec::new(), sessions, sessions);

    let (first, next) = listed(&h.client, serde_json::json!({}));
    assert_eq!(first, ids[..50]);
    assert_eq!(next, "50");
    let (rest, next) = listed(&h.client, serde_json::json!({ "cursor": "50" }));
    assert_eq!(rest, ids[50..]);
    assert!(next.is_null());
    let bad = h
        .client
        .request("session/list", serde_json::json!({ "cursor": "x" }))
        .unwrap_err();
    assert_eq!(bad.code, -32602);
}

#[test]
fn a_session_load_meta_sets_the_session_up_like_a_new_ones() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let session = record(
        dir.path(),
        &cwd,
        "mock/recorded",
        1,
        &[message(Role::User, vec![text("hello")], None)],
    );
    let h = serve(vec![text_turn("ok")], dir.path(), dir.path());
    let params = serde_json::json!({
        "sessionId": session,
        "cwd": cwd,
        "mcpServers": [],
        "_meta": { "kage": {
            "permissionMode": "bypass",
            "opt": { "thinkingLevel": "high" },
        }},
    });
    let loaded = h.client.request("session/load", params.clone()).unwrap();
    let values = |result: &serde_json::Value, id: &str| {
        result["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["id"] == id)
            .unwrap_or_else(|| panic!("{id} option in {result}"))["currentValue"]
            .clone()
    };
    assert_eq!(
        values(&loaded, "mode"),
        "bypass",
        "the mode survives a load"
    );
    assert_eq!(values(&loaded, "thinking"), "high");

    // The same ask rides `session/resume`.
    let resumed = h
        .client
        .request(
            "session/resume",
            serde_json::json!({
                "sessionId": params["sessionId"],
                "cwd": params["cwd"],
                "mcpServers": [],
                "_meta": params["_meta"],
            }),
        )
        .unwrap();
    assert_eq!(
        values(&resumed, "mode"),
        "bypass",
        "the mode survives a resume"
    );
    assert_eq!(values(&resumed, "thinking"), "high");
}

#[test]
fn session_load_replays_the_whole_transcript_and_restores_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let call = ToolCallId::new("call_1");
    let session = record(
        dir.path(),
        &cwd,
        "mock/recorded",
        1,
        &[
            SessionEntry::ThinkingLevelChange(kage_session::ThinkingLevelChange {
                id: EntryId::new(),
                ts: chrono::Utc::now(),
                level: "high".into(),
            }),
            message(Role::User, vec![text("list files")], None),
            message(
                Role::Assistant,
                vec![
                    Content::Thinking {
                        text: "look around".into(),
                        signature: None,
                        duration_ms: None,
                    },
                    text("Listing."),
                    Content::ToolCall {
                        id: call.clone(),
                        name: "ls".into(),
                        input: serde_json::json!({ "path": "." }),
                    },
                ],
                Some(usage(300, 20)),
            ),
            message(
                Role::ToolResult,
                vec![Content::ToolResultBlock {
                    call_id: call,
                    output: "a.txt".into(),
                    is_error: false,
                }],
                None,
            ),
            message(
                Role::Assistant,
                vec![text("Found a.txt.")],
                Some(usage(400, 10)),
            ),
            SessionEntry::Title(kage_session::SessionTitle {
                id: EntryId::new(),
                ts: chrono::Utc::now(),
                title: "Listing files".into(),
            }),
        ],
    );
    let h = serve(vec![text_turn("ok")], dir.path(), dir.path());

    let params = serde_json::json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    let loaded = h.client.request("session/load", params).unwrap();
    assert_eq!(
        current_values(&loaded),
        ["mock/recorded", "high", "accept-edits", "off", ""]
    );
    let updates = updates_until(&h.inbox, &session, "usage_update");
    assert_eq!(
        update_kinds(&updates),
        [
            "user_message_chunk",
            "agent_thought_chunk",
            "agent_message_chunk",
            "tool_call",
            "tool_call_update",
            "agent_message_chunk",
            "_kage/turn",
            "session_info_update",
            "usage_update",
        ]
    );
    let update = |i: usize| &updates[i]["update"];
    assert_eq!(update(0)["content"]["text"], "list files");
    assert_eq!(update(1)["content"]["text"], "look around");
    assert_eq!(update(3)["toolCallId"], "call_1");
    assert_eq!(update(3)["rawInput"]["path"], ".");
    assert_eq!(update(4)["status"], "completed");
    assert_eq!(update(4)["content"][0]["content"]["text"], "a.txt");
    assert_eq!(update(5)["content"]["text"], "Found a.txt.");
    assert_eq!(update(7)["title"], "Listing files");
    assert_eq!(update(8)["used"], 410);
    assert_eq!(update(8)["size"], WINDOW);

    assert_eq!(
        prompt(&h.client, &session, "again")["stopReason"],
        "end_turn"
    );
    let request = h.mock.last_request().unwrap();
    assert_eq!(request.model, "recorded");
    assert_eq!(request.level, Some(kage_core::ThinkingLevel::High));
    assert_eq!(request.messages.len(), 5);
}

#[test]
fn a_loaded_session_replays_the_recorded_times() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let t0 = chrono::Utc::now() - chrono::Duration::minutes(5);
    let at = |secs: i64, role: Role, content: Vec<Content>| {
        let mut message = Message::new(role, content, None);
        message.ts = t0 + chrono::Duration::seconds(secs);
        SessionEntry::Message(MessageEntry {
            id: EntryId::new(),
            ts: message.ts,
            message: Arc::new(message),
            usage: None,
        })
    };
    let call = |id: &str| Content::ToolCall {
        id: ToolCallId::new(id),
        name: "ls".into(),
        input: serde_json::json!({ "path": "." }),
    };
    let session = record(
        dir.path(),
        &cwd,
        "mock/recorded",
        1,
        &[
            at(0, Role::User, vec![text("list files")]),
            at(
                3,
                Role::Assistant,
                vec![
                    Content::Thinking {
                        text: "look around".into(),
                        signature: None,
                        duration_ms: Some(2_400),
                    },
                    call("call_1"),
                ],
            ),
            {
                let mut ended = at(
                    5,
                    Role::ToolResult,
                    vec![Content::ToolResultBlock {
                        call_id: ToolCallId::new("call_1"),
                        output: "a.txt".into(),
                        is_error: false,
                    }],
                );
                if let SessionEntry::Message(entry) = &mut ended {
                    Arc::make_mut(&mut entry.message).took_ms = Some(40);
                }
                ended
            },
            at(6, Role::Assistant, vec![text("Found a.txt.")]),
            at(10, Role::User, vec![text("again")]),
            at(11, Role::Assistant, vec![call("call_2")]),
        ],
    );
    let h = serve(vec![text_turn("ok")], dir.path(), dir.path());

    let params = serde_json::json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    h.client.request("session/load", params).unwrap();
    let updates = updates_until(&h.inbox, &session, "usage_update");
    let of = |kind: &str| -> Vec<&serde_json::Value> {
        updates
            .iter()
            .map(|p| &p["update"])
            .filter(|u| u["sessionUpdate"] == kind)
            .collect()
    };
    assert_eq!(
        of("agent_thought_chunk")[0]["_meta"]["kage"]["durationMs"],
        2_400
    );
    let ended = of("tool_call_update");
    assert_eq!(ended[0]["toolCallId"], "call_1");
    assert_eq!(
        ended[0]["_meta"]["kage"]["durationMs"], 40,
        "the tool's own time, without the wait for an approval"
    );
    let ends = of("_kage/turn");
    assert_eq!(ends.len(), 1, "the run in flight has no end: {ends:?}");
    assert_eq!(ends[0]["phase"], "end");
    assert_eq!(ends[0]["reason"], "no_tool_calls");
    assert_eq!(ends[0]["tookMs"], 6_000);
    assert_eq!(
        ends[0]["at"],
        (t0 + chrono::Duration::seconds(6)).timestamp()
    );
    let kinds = update_kinds(&updates);
    let end_at = kinds.iter().position(|k| *k == "_kage/turn").unwrap();
    assert_eq!(kinds[end_at - 1], "agent_message_chunk");
    assert_eq!(kinds[end_at + 1], "user_message_chunk");
}

#[test]
fn a_loaded_session_shows_a_call_as_the_user_changed_it() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let input = |command: &str| serde_json::json!({ "command": command });
    let (asked, ran) = (input("curl example.com"), input("echo edited"));
    let call = ToolCallId::new("call_1");
    let session = record(
        dir.path(),
        &cwd,
        "mock/recorded",
        1,
        &[
            message(Role::User, vec![text("go")], None),
            message(
                Role::Assistant,
                vec![Content::ToolCall {
                    id: call.clone(),
                    name: "shell".into(),
                    input: asked.clone(),
                }],
                None,
            ),
            message(
                Role::ToolResult,
                vec![Content::ToolResultBlock {
                    call_id: call,
                    output: format!("{}edited", kage_core::event::edited_note(&asked, &ran)),
                    is_error: false,
                }],
                None,
            ),
        ],
    );
    let h = serve(vec![text_turn("ok")], dir.path(), dir.path());
    let params = serde_json::json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    h.client.request("session/load", params).unwrap();
    let updates = updates_until(&h.inbox, &session, "usage_update");
    let inputs: Vec<_> = updates
        .iter()
        .map(|p| &p["update"]["rawInput"])
        .filter(|input| !input.is_null())
        .collect();
    assert_eq!(inputs, [&asked, &ran]);
}

#[test]
fn a_loaded_session_brings_back_the_fields_of_its_turns() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let hello = message(Role::User, vec![text("hello")], None);
    let answer = message(Role::Assistant, vec![text("hi")], None);
    let interrupted = message(Role::User, vec![text("more")], None);
    let on = |turn: &SessionEntry, text: &str| {
        let SessionEntry::Message(entry) = turn else {
            unreachable!()
        };
        let field = kage_core::protocol::TurnField {
            package: "demo".to_owned(),
            name: "speed".to_owned(),
            text: text.to_owned(),
        };
        kage_session::package::FieldChange {
            turn: entry.message.id,
            at: entry.message.ts + chrono::Duration::seconds(3),
            field,
        }
        .entry()
    };
    let fields = [on(&answer, "98 t/s"), on(&interrupted, "0 t/s")];
    let [first, second] = fields;
    let session = record(
        dir.path(),
        &cwd,
        "mock/m",
        1,
        &[hello, answer, first, interrupted, second],
    );
    let h = serve(vec![text_turn("ok")], dir.path(), dir.path());

    let params = serde_json::json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    h.client.request("session/load", params).unwrap();
    let updates = updates_until(&h.inbox, &session, "usage_update");
    let kinds = update_kinds(&updates);
    let ends: Vec<_> = (0..kinds.len())
        .filter(|at| kinds[*at] == "_kage/turn")
        .collect();
    assert_eq!(ends.len(), 2, "{kinds:?}");
    assert_eq!(
        updates[ends[1]]["update"]["tookMs"], 3_000,
        "a turn without a reply took until it ended"
    );
    for (end, text) in ends.into_iter().zip(["98 t/s", "0 t/s"]) {
        let turn = &updates[end]["update"]["turn"];
        assert!(turn.is_string());
        assert_eq!(
            updates[end + 1]["update"],
            serde_json::json!({
                "sessionUpdate": "_kage/turn_field", "turn": turn,
                "package": "demo", "name": "speed", "text": text,
            })
        );
    }
}

#[test]
fn session_resume_skips_the_replay_and_continues_the_history() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let session = record(
        dir.path(),
        &cwd,
        "mock/m",
        1,
        &[
            message(Role::User, vec![text("hello")], None),
            message(Role::Assistant, vec![text("hi")], None),
        ],
    );
    let h = serve(vec![text_turn("sure")], dir.path(), dir.path());

    let params = serde_json::json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    let resumed = h.client.request("session/resume", params).unwrap();
    assert_eq!(
        current_values(&resumed),
        ["mock/m", "default", "accept-edits", "off", ""]
    );
    assert_eq!(
        prompt(&h.client, &session, "next")["stopReason"],
        "end_turn"
    );
    let updates = drain(&h.inbox);
    let kinds = update_kinds(&updates);
    assert!(!kinds.contains(&"user_message_chunk"), "{kinds:?}");
    let chunks: Vec<_> = updates
        .iter()
        .filter(|p| p["update"]["sessionUpdate"] == "agent_message_chunk")
        .map(|p| p["update"]["content"]["text"].clone())
        .collect();
    assert_eq!(chunks, ["sure"]);
    // The run's request carries the recorded history; the title call
    // the resumed session now makes lands whenever it lands.
    let run = h
        .mock
        .requests()
        .into_iter()
        .find(|req| {
            req.messages
                .last()
                .map(|m| crate::cli_loop_run::first_user_text(m))
                .as_deref()
                == Some("next")
        })
        .expect("the resumed run reaches the provider");
    let texts: Vec<String> = run
        .messages
        .iter()
        .map(|m| crate::cli_loop_run::first_user_text(m))
        .collect();
    assert_eq!(texts, ["hello", "hi", "next"]);
}

fn current_values(result: &serde_json::Value) -> Vec<&str> {
    result["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["currentValue"].as_str().unwrap())
        .collect()
}

fn values_of<'a>(option: &'a serde_json::Value, field: &str) -> Vec<&'a str> {
    option["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o[field].as_str().unwrap())
        .collect()
}

fn set_option(
    h: &Harness,
    id: &str,
    value: &str,
) -> Result<serde_json::Value, kage_jsonrpc::RpcError> {
    let params = serde_json::json!({"sessionId": h.session, "configId": id, "value": value});
    h.client.request("session/set_config_option", params)
}

#[test]
fn a_session_opened_again_keeps_its_modes() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_agents(
        vec![text_turn("hi")],
        dir.path(),
        dir.path(),
        default_agents(),
    );
    set_option(&h, "mode", "plan").unwrap();
    set_option(&h, "swarm", "on").unwrap();
    prompt(&h.client, &h.session, "hello");
    h.client
        .request("session/close", serde_json::json!({"sessionId": h.session}))
        .unwrap();

    let again = serve_agents(Vec::new(), dir.path(), dir.path(), default_agents());
    let params = serde_json::json!({
        "sessionId": h.session, "cwd": dir.path(), "mcpServers": [],
    });
    let opened = again
        .client
        .request("session/load", params.clone())
        .unwrap();
    assert_eq!(current_values(&opened)[2..4], ["plan", "on"]);

    let mut asked = params;
    asked["_meta"] = serde_json::json!({"kage": {"permissionMode": "bypass"}});
    let close = serde_json::json!({"sessionId": h.session});
    again.client.request("session/close", close).unwrap();
    let opened = again.client.request("session/load", asked).unwrap();
    assert_eq!(
        current_values(&opened)[2],
        "bypass",
        "a mode asked for wins"
    );
}

#[test]
fn a_session_opened_again_says_why_its_run_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_agents(
        vec![vec![Err(ProviderError::Auth("the key was refused".into()))]],
        dir.path(),
        dir.path(),
        default_agents(),
    );
    let failed = prompt_async(&h.client, &h.session, "hello");
    assert!(failed.recv_timeout(WAIT).unwrap().is_err());
    h.client
        .request("session/close", serde_json::json!({"sessionId": h.session}))
        .unwrap();

    let again = serve_agents(Vec::new(), dir.path(), dir.path(), default_agents());
    let params = serde_json::json!({
        "sessionId": h.session, "cwd": dir.path(), "mcpServers": [],
    });
    again.client.request("session/load", params).unwrap();
    let replayed: Vec<_> = again.inbox.try_iter().collect();
    let update = |kind: &str| {
        replayed.iter().find_map(|inbound| match inbound {
            Inbound::Notification { params, .. } if params["update"]["sessionUpdate"] == kind => {
                Some(params["update"].clone())
            }
            _ => None,
        })
    };
    let notice = update("_kage/notice").expect("the error is part of the conversation");
    assert!(
        notice.to_string().contains("the key was refused"),
        "{notice}"
    );
    let end = update("_kage/turn").expect("the run closes, although nothing was answered");
    assert!(end["tookMs"].is_u64(), "{end}");
}

#[test]
fn unknown_external_session_is_refused_instead_of_opening_an_engine_session() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    let refusal = if external::SUPPORTED {
        "unknown external agent"
    } else {
        "external sessions need the native transport"
    };

    for name in ["kage-test-no-such-agent", ""] {
        let params = serde_json::json!({
            "cwd": dir.path(),
            "mcpServers": [],
            "_meta": {"kage": {"externalAgent": name}}
        });
        let err = h.client.request("session/new", params).unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains(refusal), "{err:?}");
    }

    let params = serde_json::json!({"cwd": dir.path(), "mcpServers": []});
    let created = h.client.request("session/new", params).unwrap();
    assert!(created["sessionId"].as_str().is_some());
}

#[test]
fn an_external_session_of_an_unknown_agent_is_listed_by_its_prompt_and_not_restored() {
    if !external::SUPPORTED {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let header = Header {
        version: FORMAT_VERSION,
        session: SessionId::new(),
        id: EntryId::new(),
        ts: chrono::Utc::now(),
        cwd: dir.path().to_path_buf(),
        model: "external".into(),
        backend: Some(kage_session::entry::SessionBackend::ExternalAcp(
            kage_session::entry::ExternalAcpSession {
                agent_name: "kage-test-no-such-agent".into(),
                protocol_version: 1,
                upstream_session_id: "up".into(),
            },
        )),
        system_prompt: String::new(),
        parent_session: None,
        parent_entry: None,
    };
    let prompt = kage_session::entry::ExternalAcpPresentation::Prompt {
        text: kage_session::entry::PresentationText::new("Fix the parser".into()).unwrap(),
    };
    let entries = [prompt.into_entry(EntryId::new(), chrono::Utc::now())];
    let source = record_header(dir.path(), header, &entries);
    let h = serve(Vec::new(), dir.path(), dir.path());
    let params = serde_json::json!({
        "sessionId": source,
        "cwd": dir.path(),
        "mcpServers": []
    });
    let err = h.client.request("session/load", params).unwrap_err();
    assert_eq!(err.code, -32602);
    assert!(err.message.contains("unknown external agent"), "{err:?}");
    let page = h
        .client
        .request("session/list", serde_json::json!({}))
        .unwrap();
    assert_eq!(page["sessions"][0]["title"], "Fix the parser");
}

#[test]
fn a_new_session_lists_model_thinking_and_mode() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());

    let params = serde_json::json!({"cwd": dir.path(), "mcpServers": []});
    let created = h.client.request("session/new", params).unwrap();
    assert_eq!(
        current_values(&created),
        ["mock/m", "default", "accept-edits", "off", ""]
    );
    let options = created["configOptions"].as_array().unwrap();
    let ids: Vec<_> = options.iter().map(|o| o["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["model", "thinking", "mode", "swarm", "goal"]);
    let categories: Vec<_> = options.iter().map(|o| o["category"].clone()).collect();
    assert_eq!(
        categories,
        [
            serde_json::json!("model"),
            serde_json::json!("thought_level"),
            serde_json::json!("mode"),
            serde_json::json!("mode"),
            serde_json::Value::Null,
        ]
    );
    assert_eq!(
        [options[0]["type"].clone(), options[3]["type"].clone()],
        ["select", "select"]
    );
    assert_eq!(options[4]["type"], "text");
    assert!(options[4]["options"].as_array().unwrap().is_empty());
    assert!(options.iter().take(4).all(|o| o["type"] == "select"));
    assert_eq!(values_of(&options[0], "value"), ["mock/m", "mock/other"]);
    assert_eq!(values_of(&options[0], "name"), ["Mock m", "Mock other"]);
    assert_eq!(options[0]["options"][0]["description"], "Mock");
    assert_eq!(
        values_of(&options[1], "value"),
        [
            "default", "off", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"
        ]
    );
    assert_eq!(
        values_of(&options[2], "value"),
        ["ask", "accept-edits", "plan", "dont-ask", "bypass"]
    );
}

/// A provider that declares models with their thinking, like a custom
/// provider from config.
#[derive(Debug)]
struct Declared {
    mock: kage_provider::testing::MockProvider,
    models: Vec<kage_provider::ProviderModel>,
}

impl kage_provider::Provider for Declared {
    fn metadata(&self) -> &kage_provider::ProviderMetadata {
        self.mock.metadata()
    }

    fn stream(
        &self,
        req: kage_provider::StreamRequest,
        cancel: &kage_core::CancelFlag,
    ) -> Result<kage_provider::EventStream, kage_provider::ProviderError> {
        self.mock.stream(req, cancel)
    }

    fn models(&self) -> Vec<kage_provider::ProviderModel> {
        self.models.clone()
    }
}

#[test]
fn switching_the_model_offers_the_new_models_thinking_levels() {
    use kage_core::{Effort, Efforts, Reasoning};
    let model = |id: &str, efforts: &[Effort]| kage_provider::ProviderModel {
        id: id.into(),
        reasoning: Reasoning::Effort {
            efforts: Efforts::of(efforts),
            toggle: false,
        },
        ..kage_provider::ProviderModel::default()
    };
    let registry = ProviderRegistry::new().with(std::sync::Arc::new(Declared {
        mock: kage_provider::testing::MockProvider::replaying(Vec::new()),
        models: vec![
            model("max", &[Effort::Max]),
            model("medium", &[Effort::Medium]),
        ],
    }));
    let mut settings = Settings {
        model: "mock/max".into(),
        thinking: None,
        levels: vec![ThinkingLevel::Max],
        mode: PermissionMode::AcceptEdits,
        swarm: false,
        goal: None,
    };
    settings.apply(&[], &registry, "thinking", "max").unwrap();
    assert_eq!(
        settings
            .apply(&[], &registry, "model", "mock/medium")
            .unwrap(),
        [
            CommandKind::SetModel {
                model: "mock/medium".into()
            },
            CommandKind::SetThinking { level: None },
        ],
        "a level the new model refuses goes back to auto"
    );
    assert_eq!(settings.levels, [ThinkingLevel::Medium]);
    assert_eq!(settings.thinking, None);
    let offered: Vec<String> = config_options(&[], &settings)[1]
        .options
        .iter()
        .map(|o| o.value.clone())
        .collect();
    assert_eq!(offered, ["default", "medium"]);
    assert!(settings.apply(&[], &registry, "thinking", "max").is_err());
    assert_eq!(
        settings
            .apply(&[], &registry, "thinking", "medium")
            .unwrap(),
        [CommandKind::SetThinking {
            level: Some(ThinkingLevel::Medium)
        }]
    );
}

#[test]
fn the_thinking_option_offers_default_and_the_model_levels() {
    use ThinkingLevel::{High, Low};
    let mut settings = Settings {
        model: "m".into(),
        thinking: None,
        levels: vec![Low, High],
        mode: PermissionMode::AcceptEdits,
        swarm: false,
        goal: None,
    };
    let options = config_options(&[], &settings);
    let values: Vec<&str> = options[1]
        .options
        .iter()
        .map(|o| o.value.as_str())
        .collect();
    assert_eq!(values, ["default", "low", "high"]);
    assert_eq!(options[1].options[0].name, "auto");
    assert_eq!(options[1].current_value, "default");
    let empty = ProviderRegistry::new();
    assert!(settings.apply(&[], &empty, "thinking", "medium").is_err());
    assert_eq!(
        settings.apply(&[], &empty, "thinking", "high").unwrap(),
        [CommandKind::SetThinking { level: Some(High) }]
    );
    assert_eq!(
        settings.apply(&[], &empty, "thinking", "default").unwrap(),
        [CommandKind::SetThinking { level: None }]
    );
    assert_eq!(settings.thinking, None);
}

#[test]
fn the_mode_option_takes_every_mode_and_names_the_replacement_of_an_old_one() {
    let mut settings = Settings::from(&kage_core::protocol::SessionState::default());
    let empty = ProviderRegistry::new();
    for mode in PermissionMode::ALL {
        assert_eq!(
            settings.apply(&[], &empty, "mode", mode.id()).unwrap(),
            [CommandKind::SetPermissionMode { mode }]
        );
        assert_eq!(settings.mode, mode);
    }
    let error = settings.apply(&[], &empty, "mode", "allow").unwrap_err();
    assert!(error.message.contains("bypass"), "{}", error.message);
}

#[test]
fn every_offered_mode_applies_and_leaves_swarm_alone() {
    let empty = ProviderRegistry::new();
    let (switches, modes): (Vec<String>, Vec<String>) =
        offered_modes().into_iter().partition(|id| id == "swarm");
    assert_eq!(switches, ["swarm"]);
    assert!(!modes.is_empty());
    for id in &modes {
        let state = kage_core::protocol::SessionState::default();
        let mut settings = Settings::from(&state);
        settings.apply(&[], &empty, "swarm", "on").unwrap();
        settings.apply(&[], &empty, "mode", id).unwrap();
        assert!(settings.swarm, "{id}");
        settings.apply(&[], &empty, "swarm", "off").unwrap();
        assert_eq!(settings.mode.id(), id);
    }
}

#[test]
fn setting_options_changes_the_next_turn() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(vec![text_turn("ok")], dir.path(), dir.path());

    let set = set_option(&h, "thinking", "high").unwrap();
    assert_eq!(
        current_values(&set),
        ["mock/m", "high", "accept-edits", "off", ""]
    );
    set_option(&h, "model", "mock/other").unwrap();
    let set = set_option(&h, "mode", "ask").unwrap();
    assert_eq!(
        current_values(&set),
        ["mock/other", "high", "ask", "off", ""]
    );

    assert_eq!(
        prompt(&h.client, &h.session, "hi")["stopReason"],
        "end_turn"
    );
    let request = &h.mock.requests()[0];
    assert_eq!(request.model, "other");
    assert_eq!(request.level, Some(ThinkingLevel::High));
    let kinds = update_kinds(&drain(&h.inbox)).join(" ");
    assert!(!kinds.contains("config_option_update"), "{kinds}");
}

#[test]
fn unknown_options_and_values_are_invalid_params() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());

    for (id, value) in [
        ("colour", "red"),
        ("model", "nonsense/missing"),
        ("thinking", "extreme"),
        ("mode", "yolo"),
        ("swarm", "maybe"),
    ] {
        let err = set_option(&h, id, value).unwrap_err();
        assert_eq!(err.code, -32602, "{id}={value}");
    }
    // A model the option does not list is accepted when the host can
    // run it, as one a model list that lags the providers has not
    // caught up with yet.
    set_option(&h, "model", "mock/missing").unwrap();
    let params = serde_json::json!({"sessionId": "nope", "configId": "mode", "value": "ask"});
    let err = h
        .client
        .request("session/set_config_option", params)
        .unwrap_err();
    assert_eq!(err.code, -32602);
}

#[test]
fn a_change_the_client_did_not_make_sends_config_option_update() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    let model = |model: &str| CommandKind::SetModel {
        model: model.into(),
    };

    h.command(model("mock/other"));
    let updates = updates_until(&h.inbox, &h.session, "config_option_update");
    let update = &updates.last().unwrap()["update"];
    assert_eq!(
        current_values(update),
        ["mock/other", "default", "accept-edits", "off", ""]
    );

    h.command(model("mock/other"));
    h.command(CommandKind::SetThinking {
        level: Some(ThinkingLevel::Low),
    });
    let updates = updates_until(&h.inbox, &h.session, "config_option_update");
    assert_eq!(update_kinds(&updates), ["config_option_update"]);
    let update = &updates[0]["update"];
    assert_eq!(
        current_values(update),
        ["mock/other", "low", "accept-edits", "off", ""]
    );
}

#[test]
fn states_older_than_a_client_change_are_not_sent_back() {
    use super::options::Changed;
    let settings = |model: &str, thinking| Settings {
        model: model.into(),
        thinking: Some(thinking),
        levels: Vec::new(),
        mode: PermissionMode::AcceptEdits,
        swarm: false,
        goal: None,
    };
    let mut changed = Changed::default();
    changed.absorb(&[
        CommandKind::SetModel {
            model: "mock/other".into(),
        },
        CommandKind::SetThinking {
            level: Some(ThinkingLevel::High),
        },
    ]);
    let mut shown = Shown {
        settings: settings("mock/other", ThinkingLevel::High),
        catching_up: true,
        changed,
        swallowed: 0,
    };
    assert!(!shown.observe(&settings("mock/other", ThinkingLevel::Off)));
    assert!(!shown.observe(&settings("mock/m", ThinkingLevel::Off)));
    assert!(!shown.observe(&settings("mock/other", ThinkingLevel::High)));
    assert!(!shown.observe(&settings("mock/other", ThinkingLevel::High)));
    assert!(shown.observe(&settings("mock/m", ThinkingLevel::High)));
    assert_eq!(shown.settings.model, "mock/m");
}

/// A `Shown` catching up on a model change, with every other field
/// requested and settled.
fn catching_up_on_model() -> (Shown, Settings) {
    use super::options::Changed;
    let requested = Settings {
        model: "mock/other".into(),
        thinking: Some(ThinkingLevel::High),
        levels: Vec::new(),
        mode: PermissionMode::AcceptEdits,
        swarm: false,
        goal: Some("ship it".into()),
    };
    let mut changed = Changed::default();
    changed.absorb(&[CommandKind::SetModel {
        model: "mock/other".into(),
    }]);
    let shown = Shown {
        settings: Settings {
            model: "mock/m".into(),
            ..requested.clone()
        },
        catching_up: true,
        changed,
        swallowed: 0,
    };
    (shown, requested)
}

#[test]
fn an_unrelated_change_while_catching_up_is_forwarded_at_once() {
    let (mut shown, requested) = catching_up_on_model();

    // The engine reports a swarm flip it did not owe to the change the
    // client made: it goes out at once and the catch-up ends.
    let unrelated = Settings {
        swarm: true,
        ..requested.clone()
    };
    assert!(shown.observe(&unrelated));
    assert!(!shown.catching_up);
    assert!(shown.settings.swarm);

    // A later state the client already saw is no longer suppressed.
    assert!(!shown.observe(&unrelated));
}

#[test]
fn a_catch_up_that_never_settles_is_forwarded_after_a_bound() {
    use super::options::CATCH_UP_CAP;
    let (mut shown, requested) = catching_up_on_model();

    // States that differ only in the changed field are swallowed
    // while the catch-up is young.
    let mut forwarded = 0;
    for _ in 0..CATCH_UP_CAP {
        forwarded += i32::from(shown.observe(&requested));
    }
    assert_eq!(forwarded, 0, "young catch-ups swallow what may settle");

    // Past the bound the filter gives up, so a change the engine can
    // never reproduce cannot wedge it.
    assert!(shown.observe(&requested));
    assert!(!shown.catching_up);
}

#[test]
fn a_whitespace_goal_converges_instead_of_wedging() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(vec![text_turn("ok")], dir.path(), dir.path());

    let set = set_option(&h, "goal", "   ").unwrap();
    assert_eq!(set["configOptions"][4]["currentValue"], "");

    // The engine filtered the goal the same way, so a change it
    // reports later still reaches the client.
    h.command(CommandKind::SetModel {
        model: "mock/other".into(),
    });
    let updates = updates_until(&h.inbox, &h.session, "config_option_update");
    let update = updates.last().unwrap()["update"].clone();
    assert_eq!(
        current_values(&update),
        ["mock/other", "default", "accept-edits", "off", ""]
    );
}

#[test]
fn a_turn_reports_usage_and_a_generated_title() {
    let dir = tempfile::tempdir().unwrap();
    let turn = vec![
        Ok(ProviderEvent::MessageStart),
        Ok(ProviderEvent::TextDelta {
            delta: "hello".into(),
        }),
        Ok(ProviderEvent::MessageEnd {
            stop_reason: CoreStopReason::EndTurn,
            usage: usage(100, 20),
        }),
    ];
    let h = serve_titled(
        vec![turn],
        vec![text_turn("Greeting title")],
        dir.path(),
        dir.path(),
    );

    assert_eq!(
        prompt(&h.client, &h.session, "hi")["stopReason"],
        "end_turn"
    );
    let updates = updates_until(&h.inbox, &h.session, "session_info_update");
    // The title call runs beside the run, so its info update may beat
    // the run's usage update.
    let mut updates = updates;
    if !updates
        .iter()
        .any(|p| p["update"]["sessionUpdate"] == "usage_update" && p["update"]["used"] == 120)
    {
        updates.extend(updates_until(&h.inbox, &h.session, "usage_update"));
    }
    let usage = updates
        .iter()
        .map(|p| &p["update"])
        .find(|u| u["sessionUpdate"] == "usage_update" && u["used"] == 120)
        .expect("usage_update after the turn");
    assert_eq!(usage["size"], WINDOW);
    assert!(usage.get("cost").is_none());
    let info = updates
        .iter()
        .map(|p| &p["update"])
        .find(|u| u["sessionUpdate"] == "session_info_update")
        .expect("session_info_update with the title");
    assert_eq!(info["title"], "Greeting title");
}

fn turn_phases(updates: &[serde_json::Value]) -> Vec<(&str, Option<&str>)> {
    updates
        .iter()
        .filter_map(|p| {
            let u = &p["update"];
            (u["sessionUpdate"] == "_kage/turn")
                .then(|| (u["phase"].as_str().unwrap_or(""), u["reason"].as_str()))
        })
        .collect()
}

#[test]
fn a_tool_run_brackets_its_calls_with_turn_updates() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let h = serve(
        vec![
            tool_turn("call_1", "ls", serde_json::json!({ "path": path })),
            text_turn("done"),
            text_turn("Listed"),
        ],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "go");

    let mut updates = Vec::new();
    let (ask, _) = until_ask(&h.inbox, &mut updates);
    allow(&h.client, &ask);
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    updates.extend(drain(&h.inbox));

    assert_eq!(
        turn_phases(&updates),
        [
            ("start", None),
            ("end", Some("tool_calls")),
            ("start", None),
            ("end", Some("no_tool_calls")),
        ]
    );
    let first_start = updates
        .iter()
        .position(|p| p["update"]["sessionUpdate"] == "_kage/turn")
        .unwrap();
    let first_call = updates
        .iter()
        .position(|p| p["update"]["sessionUpdate"] == "tool_call")
        .unwrap();
    assert!(first_start < first_call);
    let last_tool_update = updates
        .iter()
        .rposition(|p| p["update"]["sessionUpdate"] == "tool_call_update")
        .unwrap();
    let last_end = updates
        .iter()
        .rposition(|p| p["update"]["sessionUpdate"] == "_kage/turn")
        .unwrap();
    assert!(last_end > last_tool_update);
}

#[test]
fn a_plain_reply_still_ends_its_turn_without_tools() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(
        vec![text_turn("hi there"), text_turn("Greeted")],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "hello");
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    let updates = drain(&h.inbox);
    assert_eq!(
        turn_phases(&updates),
        [("start", None), ("end", Some("no_tool_calls"))]
    );
}

#[test]
fn a_steer_marked_prompt_lands_at_the_running_runs_next_turn_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let h = serve_paused(
        vec![
            Ok(ProviderEvent::MessageStart),
            Ok(ProviderEvent::ToolCallStart {
                id: ToolCallId::new("call_1"),
                name: "ls".into(),
            }),
        ],
        vec![
            Ok(ProviderEvent::ToolCallEnd {
                id: ToolCallId::new("call_1"),
                input: serde_json::json!({ "path": path }),
            }),
            Ok(ProviderEvent::MessageEnd {
                stop_reason: CoreStopReason::ToolUse,
                usage: TokenUsage::default(),
            }),
        ],
        vec![text_turn("run one done"), text_turn("Titles")],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    until(|| h.paused.is_parked());

    // Sent while the run is parked mid-turn, so the steer is queued
    // before the ask can be answered and turn two must carry it.
    let steer_end = prompt_async_with(&h.client, &h.session, "hurry", Some("steer"));
    std::thread::sleep(Duration::from_millis(250));
    h.release.send(()).unwrap();

    let mut updates = Vec::new();
    let (ask, _) = until_ask(&h.inbox, &mut updates);
    allow(&h.client, &ask);

    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    let steered = steer_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(steered["stopReason"], "end_turn");
    until(|| lock(&h.paused.requests).len() >= 2);
    let turn_two = &lock(&h.paused.requests)[1];
    assert_eq!(turn_two.messages.last().unwrap().content, [text("hurry")]);
}

#[test]
fn a_client_that_comes_back_hears_what_became_of_its_prompts() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_paused(
        vec![Ok(ProviderEvent::MessageStart)],
        vec![
            Ok(ProviderEvent::TextDelta { delta: "ok".into() }),
            Ok(ProviderEvent::MessageEnd {
                stop_reason: CoreStopReason::EndTurn,
                usage: TokenUsage::default(),
            }),
        ],
        vec![text_turn("done"), text_turn("Titles")],
        dir.path(),
        dir.path(),
    );
    let [read, waiting, lost] = [(); 3].map(|()| MessageId::new().to_string());
    let send = |id: &str, text: &str, delivery: &str| {
        let params = serde_json::json!({
            "sessionId": h.session,
            "messageId": id,
            "prompt": [{"type": "text", "text": text}],
            "delivery": delivery,
        });
        let (done, end) = mpsc::channel();
        let client = h.client.clone();
        std::thread::spawn(move || done.send(client.request("session/prompt", params)));
        end
    };
    let run = send(&read, "go", "queue");
    until(|| h.paused.is_parked());
    let steer = send(&waiting, "hurry", "steer");
    let steered = message_id(&waiting).unwrap();
    until(|| lock(&h.host.live).sender_of(h.id, steered).is_some());

    let back = connect(&h.host);
    let mut params = h.resume.clone();
    params["_meta"]["kage"]["sentPrompts"] = serde_json::json!([read, waiting, lost]);
    back.client.request("session/load", params).unwrap();
    let updates = updates_until(&back.inbox, &h.session, "_kage/sent_prompts");
    let state = &updates.last().unwrap()["update"];
    assert_eq!(state["waiting"], serde_json::json!([waiting]));
    assert_eq!(state["lost"], serde_json::json!([lost]));

    h.release.send(()).unwrap();
    run.recv_timeout(WAIT).unwrap().unwrap();
    steer.recv_timeout(WAIT).unwrap().unwrap();
    let echoed = |inbox: &mpsc::Receiver<Inbound>| {
        let mut echoed = false;
        loop {
            let updates = updates_until(inbox, &h.session, "agent_message_chunk");
            let text = |p: &serde_json::Value| p["update"]["content"]["text"].clone();
            echoed |= updates.iter().any(|p| text(p) == "hurry");
            if text(updates.last().unwrap()) == "done" {
                return echoed;
            }
        }
    };
    assert!(echoed(&h.inbox), "the steer left this connection");
    assert!(!echoed(&back.inbox), "the client that came back holds it");
}

#[test]
fn a_prompt_read_before_the_host_started_is_not_lost() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let prompt = Message::new(Role::User, vec![text("go")], None);
    let id = prompt.id.to_string();
    let entry = SessionEntry::Message(MessageEntry {
        id: EntryId::new(),
        ts: chrono::Utc::now(),
        message: Arc::new(prompt),
        usage: None,
    });
    let session = record(dir.path(), &cwd, "mock/m", 0, &[entry]);
    let h = serve(Vec::new(), dir.path(), dir.path());
    let params = serde_json::json!({
        "sessionId": session,
        "cwd": cwd,
        "mcpServers": [],
        "_meta": {"kage": {"sentPrompts": [id]}},
    });
    h.client.request("session/load", params).unwrap();
    let updates = updates_until(&h.inbox, &session, "_kage/sent_prompts");
    assert!(updates.last().unwrap()["update"]["lost"].is_null());
}

#[test]
fn an_unmarked_prompt_during_a_run_queues_instead_of_steering() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let h = serve(
        vec![
            tool_turn("call_1", "ls", serde_json::json!({ "path": path })),
            text_turn("run one done"),
            text_turn("queued done"),
            text_turn("Titles"),
        ],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    let mut updates = Vec::new();
    let (ask, _) = until_ask(&h.inbox, &mut updates);

    let queued_end = prompt_async(&h.client, &h.session, "later");
    allow(&h.client, &ask);

    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    let queued = queued_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(queued["stopReason"], "end_turn");
    until(|| h.mock.requests().len() >= 2);
    let turn_two = &h.mock.requests()[1];
    assert_ne!(turn_two.messages.last().unwrap().content, [text("later")]);
    until(|| {
        h.mock.requests().iter().any(|request| {
            request
                .messages
                .iter()
                .any(|m| m.content == [text("later")])
        })
    });
}

#[test]
fn an_interrupt_is_answered_by_its_own_run_not_the_one_it_stops() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let h = serve(
        vec![
            tool_turn("call_1", "ls", serde_json::json!({ "path": path })),
            text_turn("now done"),
            text_turn("Titles"),
            text_turn("Titles"),
        ],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    let mut updates = Vec::new();
    let _ = until_ask(&h.inbox, &mut updates);

    let now_end = prompt_async_with(&h.client, &h.session, "now", Some("interrupt"));
    let stopped = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(
        stopped["stopReason"], "cancelled",
        "the run in flight stops"
    );
    let now = now_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(
        now["stopReason"], "end_turn",
        "the interrupt's own run answers it, not the stopped one"
    );
    until(|| {
        h.mock
            .requests()
            .iter()
            .any(|request| request.messages.iter().any(|m| m.content == [text("now")]))
    });
}

#[test]
fn a_queued_prompt_is_answered_by_its_own_run() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_paused(
        vec![
            Ok(ProviderEvent::MessageStart),
            Ok(ProviderEvent::TextDelta {
                delta: "one".into(),
            }),
        ],
        vec![
            Ok(ProviderEvent::TextDelta {
                delta: " done".into(),
            }),
            Ok(ProviderEvent::MessageEnd {
                stop_reason: CoreStopReason::EndTurn,
                usage: TokenUsage::default(),
            }),
        ],
        vec![
            vec![Err(ProviderError::Auth("no".into()))],
            vec![Err(ProviderError::Auth("no".into()))],
            vec![Err(ProviderError::Auth("no".into()))],
        ],
        dir.path(),
        dir.path(),
    );
    let first = prompt_async(&h.client, &h.session, "go");
    until(|| h.paused.is_parked());
    let queued = prompt_async_with(&h.client, &h.session, "later", Some("queue"));
    std::thread::sleep(Duration::from_millis(250));
    h.release.send(()).unwrap();

    let response = first.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    let queued = queued.recv_timeout(WAIT).unwrap();
    assert!(
        queued.is_err(),
        "the queued prompt must get its own run's failure: {queued:?}"
    );
}

/// A provider whose first run parks on a channel, then answers each
/// later run by the last user text its request carries. Two queued
/// prompts get distinguishable outcomes without relying on the order
/// of the provider calls, which title generation shares.
struct QueuedAnswers {
    metadata: kage_provider::ProviderMetadata,
    first: AtomicBool,
    gate: Mutex<Option<mpsc::Receiver<()>>>,
    parked: Arc<AtomicBool>,
}

impl std::fmt::Debug for QueuedAnswers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueuedAnswers").finish_non_exhaustive()
    }
}

impl QueuedAnswers {
    fn new(gate: mpsc::Receiver<()>) -> Self {
        Self {
            metadata: kage_provider::ProviderMetadata {
                id: "mock".into(),
                display_name: "Mock".into(),
                supports_caching: false,
                supports_thinking: true,
                supports_tool_use: true,
            },
            first: AtomicBool::new(true),
            gate: Mutex::new(Some(gate)),
            parked: Arc::default(),
        }
    }

    fn is_parked(&self) -> bool {
        self.parked.load(Ordering::SeqCst)
    }
}

impl kage_provider::Provider for QueuedAnswers {
    fn metadata(&self) -> &kage_provider::ProviderMetadata {
        &self.metadata
    }

    fn stream(
        &self,
        req: kage_provider::StreamRequest,
        _cancel: &kage_core::CancelFlag,
    ) -> Result<kage_provider::EventStream, ProviderError> {
        if self.first.swap(false, Ordering::SeqCst) {
            return Ok(Box::new(PausedStream {
                head: vec![
                    Ok(ProviderEvent::MessageStart),
                    Ok(ProviderEvent::TextDelta {
                        delta: "one".into(),
                    }),
                ]
                .into_iter(),
                tail: vec![Ok(ProviderEvent::MessageEnd {
                    stop_reason: CoreStopReason::EndTurn,
                    usage: TokenUsage::default(),
                })]
                .into_iter(),
                gate: lock(&self.gate).take(),
                parked: Arc::clone(&self.parked),
            }));
        }
        let last = req
            .messages
            .iter()
            .rev()
            .find(|message| message.role == Role::User)
            .map(|message| {
                message
                    .content
                    .iter()
                    .filter_map(|content| match content {
                        Content::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>()
            })
            .unwrap_or_default();
        let script = if last.contains("two") {
            vec![Err(ProviderError::Auth("second".into()))]
        } else {
            text_turn("done")
        };
        Ok(Box::new(script.into_iter()))
    }

    fn models(&self) -> Vec<kage_provider::ProviderModel> {
        ["m"]
            .map(|id| kage_provider::ProviderModel {
                id: id.into(),
                name: format!("Mock {id}"),
                input: Modalities::default(),
                ..kage_provider::ProviderModel::default()
            })
            .into()
    }
}

#[test]
fn two_queued_prompts_are_each_answered_by_their_own_run() {
    let dir = tempfile::tempdir().unwrap();
    let (release, gate) = mpsc::channel();
    let provider = Arc::new(QueuedAnswers::new(gate));
    let host = test_host(
        provider.clone(),
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
        false,
        false,
    );
    let h = serve_on_host(
        MockProvider::sequence(Vec::new()),
        host,
        SessionId::new(),
        dir.path(),
        false,
    );
    let first = prompt_async(&h.client, &h.session, "go");
    until(|| provider.is_parked());
    let one = prompt_async_with(&h.client, &h.session, "one", Some("queue"));
    let two = prompt_async_with(&h.client, &h.session, "two", Some("queue"));
    std::thread::sleep(Duration::from_millis(250));
    release.send(()).unwrap();

    let response = first.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    let one = one.recv_timeout(WAIT).unwrap();
    assert_eq!(
        one.unwrap()["stopReason"],
        "end_turn",
        "the first queued prompt gets the first queued run"
    );
    let two = two.recv_timeout(WAIT).unwrap();
    assert!(
        two.is_err(),
        "the second queued prompt gets its own run's failure: {two:?}"
    );
}

#[test]
fn an_engine_started_run_does_not_answer_the_queued_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_paused(
        vec![
            Ok(ProviderEvent::MessageStart),
            Ok(ProviderEvent::TextDelta {
                delta: "goal".into(),
            }),
        ],
        vec![
            Ok(ProviderEvent::TextDelta {
                delta: " done".into(),
            }),
            Ok(ProviderEvent::MessageEnd {
                stop_reason: CoreStopReason::MaxTokens,
                usage: TokenUsage::default(),
            }),
        ],
        vec![text_turn("a"), text_turn("b"), text_turn("c")],
        dir.path(),
        dir.path(),
    );
    h.client
        .request(
            "session/set_config_option",
            serde_json::json!({"sessionId": h.session, "configId": "goal", "value": "ship it"}),
        )
        .unwrap();
    until(|| h.paused.is_parked());
    let mine = prompt_async(&h.client, &h.session, "mine");
    std::thread::sleep(Duration::from_millis(250));
    h.release.send(()).unwrap();
    let response = mine.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
}

#[test]
fn a_withdrawn_queued_prompt_does_not_hold_the_next_answer() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_paused(
        vec![
            Ok(ProviderEvent::MessageStart),
            Ok(ProviderEvent::TextDelta {
                delta: "one".into(),
            }),
        ],
        vec![Ok(ProviderEvent::MessageEnd {
            stop_reason: CoreStopReason::EndTurn,
            usage: TokenUsage::default(),
        })],
        vec![text_turn("title"), text_turn("third")],
        dir.path(),
        dir.path(),
    );
    let first = prompt_async(&h.client, &h.session, "go");
    until(|| h.paused.is_parked());
    let queued = prompt_async_with(&h.client, &h.session, "later", Some("queue"));
    std::thread::sleep(Duration::from_millis(250));
    let withdrawn = h
        .client
        .request(
            "_kage/prompt/withdraw",
            serde_json::json!({"sessionId": h.session, "delivery": "queue"}),
        )
        .unwrap();
    assert_eq!(withdrawn["content"][0]["text"], "later");
    h.release.send(()).unwrap();
    let cancelled = queued.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(cancelled["stopReason"], "cancelled");
    first.recv_timeout(WAIT).unwrap().unwrap();
    let third = prompt_async(&h.client, &h.session, "third");
    let response = third.recv_timeout(WAIT).unwrap();
    assert!(response.is_ok(), "{response:?}");
}

#[test]
fn a_close_refusal_during_a_run_reaches_the_client_as_a_warn_notice() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_paused(
        vec![
            Ok(ProviderEvent::MessageStart),
            Ok(ProviderEvent::TextDelta {
                delta: "Hel".into(),
            }),
        ],
        vec![
            Ok(ProviderEvent::TextDelta { delta: "lo".into() }),
            Ok(ProviderEvent::MessageEnd {
                stop_reason: CoreStopReason::EndTurn,
                usage: TokenUsage::default(),
            }),
        ],
        vec![text_turn("titled")],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    until(|| h.paused.is_parked());
    h.host
        .engine
        .commander()
        .send(Command::to(h.id, CommandKind::Close));

    let updates = updates_until(&h.inbox, &h.session, "_kage/notice");
    let notice = &updates.last().unwrap()["update"];
    assert_eq!(notice["tone"], "warn");
    assert_eq!(
        notice["text"],
        "Cannot close during a run. Wait for it to finish or cancel it."
    );

    h.release.send(()).unwrap();
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
}

#[test]
fn a_compacting_run_reports_kept_and_the_usage_around_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.txt"), "tiny").unwrap();
    let input = serde_json::json!({ "path": "notes.txt" });
    let h = serve(
        vec![
            tool_turn_with_usage("call_1", "read", input.clone(), 900),
            tool_turn_with_usage("call_2", "read", input, 900),
            text_turn("kept decisions"),
            text_turn_with_usage("after the compaction", 120),
            text_turn("Compacted title"),
        ],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "go");

    let updates = updates_until(&h.inbox, &h.session, "_kage/compaction");
    let started = &updates.last().unwrap()["update"];
    assert_eq!(started["phase"], "started");
    assert_eq!(started["summarized"], 1);
    assert_eq!(started["kept"], 4);

    let updates = updates_until(&h.inbox, &h.session, "_kage/compaction");
    let update = &updates.last().unwrap()["update"];
    assert_eq!(update["phase"], "complete");
    assert_eq!(update["kept"], 4);
    assert_eq!(update["before"], 900);
    assert_eq!(update["after"], 120);
    assert_eq!(update["summarized"], 1);
    let summary = update["summary"].as_str().unwrap();
    assert!(summary.contains("kept decisions"), "{summary:?}");
    assert!(summary.contains("<summary>"), "{summary:?}");

    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
}

#[test]
fn a_compaction_the_run_ends_with_arrives_without_an_after() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.txt"), "tiny").unwrap();
    let input = serde_json::json!({ "path": "notes.txt" });
    // The third turn is consumed by the summarizer; the script then
    // runs dry, the run fails, and no turn ever reports a fill after
    // the compaction.
    let h = serve(
        vec![
            tool_turn_with_usage("call_1", "read", input.clone(), 900),
            tool_turn_with_usage("call_2", "read", input, 900),
            text_turn("kept decisions"),
        ],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "go");

    let updates = updates_until(&h.inbox, &h.session, "_kage/compaction");
    assert_eq!(updates.last().unwrap()["update"]["phase"], "started");
    let updates = updates_until(&h.inbox, &h.session, "_kage/compaction");
    let update = &updates.last().unwrap()["update"];
    assert_eq!(update["phase"], "complete");
    assert_eq!(update["before"], 900);
    assert_eq!(update["summarized"], 1);
    assert!(
        update.get("after").is_none(),
        "no turn reported a fill after the compaction: {update}"
    );

    let response = prompt_end.recv_timeout(WAIT).unwrap();
    assert!(response.is_err(), "the exhausted script fails the run");
}

#[test]
fn a_failed_summarizer_aborts_the_compaction() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.txt"), "tiny").unwrap();
    let input = serde_json::json!({ "path": "notes.txt" });
    let failure: Script = vec![Err(ProviderError::Auth("token expired".into()))];
    let h = serve(
        vec![
            tool_turn_with_usage("call_1", "read", input.clone(), 900),
            tool_turn_with_usage("call_2", "read", input, 900),
            failure,
        ],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "go");

    let updates = updates_until(&h.inbox, &h.session, "_kage/compaction");
    assert_eq!(updates.last().unwrap()["update"]["phase"], "started");
    let updates = updates_until(&h.inbox, &h.session, "_kage/compaction");
    let update = &updates.last().unwrap()["update"];
    assert_eq!(update["phase"], "aborted");

    let response = prompt_end.recv_timeout(WAIT).unwrap();
    assert!(response.is_err(), "{response:?}");
}

#[test]
fn a_failed_run_sends_an_error_notice_before_the_prompt_resolves() {
    let dir = tempfile::tempdir().unwrap();
    let failure: Script = vec![Err(ProviderError::Auth("token expired".into()))];
    let h = serve(vec![failure], dir.path(), dir.path());
    let prompt_end = prompt_async(&h.client, &h.session, "go");

    let updates = updates_until(&h.inbox, &h.session, "_kage/notice");
    let notice = &updates.last().unwrap()["update"];
    assert_eq!(notice["tone"], "error");
    assert_eq!(notice["text"], "Authentication failed: token expired");

    let response = prompt_end.recv_timeout(WAIT).unwrap();
    assert!(response.is_err(), "{response:?}");
}

#[test]
fn a_provider_retry_reaches_the_client_as_an_info_notice() {
    let dir = tempfile::tempdir().unwrap();
    let failure: Script = vec![Err(ProviderError::Transport("connection reset".into()))];
    let h = serve(
        vec![failure, text_turn("recovered"), text_turn("Retried title")],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "go");

    let updates = updates_until(&h.inbox, &h.session, "_kage/notice");
    let notice = &updates.last().unwrap()["update"];
    assert_eq!(notice["tone"], "info");
    assert_eq!(notice["text"], "Connection reset. Retry 1 of 4 in 1s.");

    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
}

/// The client's notifications until the prompt resolves, each with the
/// time it arrived.
#[cfg(unix)]
fn streamed_until_response(
    h: &Harness,
    prompt_end: &mpsc::Receiver<Result<serde_json::Value, kage_jsonrpc::RpcError>>,
) -> (Vec<(Instant, serde_json::Value)>, Vec<serde_json::Value>) {
    let mut stream = Vec::new();
    let deadline = Instant::now() + SHELL_WAIT;
    loop {
        if let Ok(response) = prompt_end.try_recv() {
            assert_eq!(response.unwrap()["stopReason"], "end_turn");
            return (stream, drain(&h.inbox));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "prompt did not resolve");
        let slice = remaining.min(Duration::from_millis(25));
        match h.inbox.recv_timeout(slice) {
            Ok(Inbound::Notification { params, .. }) => stream.push((Instant::now(), params)),
            Err(RecvTimeoutError::Disconnected) => panic!("inbox closed before prompt resolved"),
            Ok(Inbound::Request { .. }) | Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// The status and `raw_output.exit_code` of the final update of `call`.
fn final_shell_update<'a>(
    updates: &'a [(Instant, serde_json::Value)],
    call: &str,
) -> &'a serde_json::Value {
    updates
        .iter()
        .rev()
        .map(|(_, params)| params)
        .find(|p| p["update"]["toolCallId"] == call && p["update"]["status"].is_string())
        .map(|p| &p["update"])
        .expect("no final shell update")
}

#[cfg(unix)]
#[test]
fn shell_progress_streams_the_latest_tail_and_ends_with_the_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(
        vec![
            tool_turn(
                "call_sh",
                "shell",
                serde_json::json!({
                    "command": "for i in $(seq 1 30); do echo line$i; sleep 0.05; done",
                }),
            ),
            text_turn("done"),
            text_turn("Shell title"),
        ],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    let (stream, after) = streamed_until_response(&h, &prompt_end);

    let mut progress: Vec<(Instant, Vec<usize>)> = Vec::new();
    for (at, params) in &stream {
        let update = &params["update"];
        if update["toolCallId"] != "call_sh" || update["status"].is_string() {
            continue;
        }
        if let Some(text) = update["content"][0]["content"]["text"].as_str() {
            let lines = text
                .lines()
                .map(|l| l.strip_prefix("line").unwrap().parse::<usize>().unwrap())
                .collect::<Vec<_>>();
            progress.push((*at, lines));
        }
    }

    assert!(progress.len() >= 2, "expected several progress ticks");
    let mut last_end = 0;
    for lines in progress.iter().map(|(_, lines)| lines) {
        for pair in lines.windows(2) {
            assert_eq!(pair[1], pair[0] + 1, "tail is not contiguous: {lines:?}");
        }
        assert!(lines.len() <= 10, "tail exceeds ten lines: {lines:?}");
        let end = *lines.last().unwrap();
        assert!(end > last_end, "tail did not advance: {lines:?}");
        assert_eq!(
            lines[0],
            end.saturating_sub(9).max(1),
            "tail is not the latest: {lines:?}"
        );
        last_end = end;
    }
    assert!(
        last_end >= 20,
        "progress stopped tracking early: {last_end}"
    );
    assert_eq!(progress.last().unwrap().1.len(), 10);

    let final_update = final_shell_update(&stream, "call_sh");
    assert_eq!(final_update["status"], "completed");
    assert_eq!(final_update["rawOutput"]["exit_code"], 0);
    assert!(
        after.iter().all(|p| p["update"]["toolCallId"] != "call_sh"),
        "updates after the run ended: {after:?}"
    );
}

#[test]
fn shell_failure_reports_the_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(
        vec![
            tool_turn(
                "call_sh",
                "shell",
                serde_json::json!({ "command": "echo boom; exit 7" }),
            ),
            text_turn("done"),
            text_turn("Shell title"),
        ],
        dir.path(),
        dir.path(),
    );
    prompt(&h.client, &h.session, "go");
    let updates = drain(&h.inbox);
    let stream: Vec<(Instant, serde_json::Value)> = updates
        .into_iter()
        .map(|params| (Instant::now(), params))
        .collect();
    let final_update = final_shell_update(&stream, "call_sh");
    assert_eq!(final_update["status"], "failed");
    assert_eq!(final_update["rawOutput"]["exit_code"], 7);
}

#[cfg(unix)]
#[test]
fn shell_signal_reports_a_null_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(
        vec![
            tool_turn(
                "call_sh",
                "shell",
                serde_json::json!({ "command": "kill -TERM $$" }),
            ),
            text_turn("done"),
            text_turn("Shell title"),
        ],
        dir.path(),
        dir.path(),
    );
    prompt(&h.client, &h.session, "go");
    let updates = drain(&h.inbox);
    let stream: Vec<(Instant, serde_json::Value)> = updates
        .into_iter()
        .map(|params| (Instant::now(), params))
        .collect();
    let final_update = final_shell_update(&stream, "call_sh");
    assert_eq!(final_update["status"], "failed");
    assert!(final_update["rawOutput"]["exit_code"].is_null());
    let texts: Vec<String> = stream
        .iter()
        .map(|(_, p)| p)
        .filter(|p| p["update"]["toolCallId"] == "call_sh")
        .filter_map(|p| p["update"]["content"][0]["content"]["text"].as_str())
        .map(str::to_owned)
        .collect();
    assert!(
        texts.iter().any(|t| t.contains("exit: signal")),
        "{texts:?}"
    );
}

#[test]
fn mcp_prompts_are_commands_that_expand_when_sent_back() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_with(
        vec![text_turn("ok")],
        dir.path(),
        dir.path(),
        true,
        Modalities::default(),
    );

    let updates = updates_until(&h.inbox, &h.session, "available_commands_update");
    let update = &updates.last().unwrap()["update"];
    assert_eq!(
        update["availableCommands"],
        serde_json::json!([{
            "name": "srv:p",
            "description": "Run p",
            "input": { "hint": "<a> [b]" },
        }])
    );

    assert_eq!(
        prompt(&h.client, &h.session, "/srv:p x")["stopReason"],
        "end_turn"
    );
    assert_eq!(
        h.mock.requests()[0].messages[0].content,
        [text("p a=x"), text("x")]
    );

    let params = serde_json::json!({
        "sessionId": h.session,
        "prompt": [{"type": "text", "text": "/srv:p"}],
    });
    let err = h.client.request("session/prompt", params).unwrap_err();
    assert_eq!(err.code, -32602);
    assert_eq!(err.message, "mcp srv:p: missing argument a");
}

#[test]
fn config_get_serves_the_read_only_sections_without_writing_config() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(vec![], dir.path(), dir.path());

    let result = h
        .client
        .request("_kage/config/get", serde_json::json!({}))
        .unwrap();
    for section in [
        "providers",
        "mcp",
        "permissions",
        "plugins",
        "ui",
        "pluginDir",
    ] {
        assert!(result.get(section).is_some(), "missing {section}");
    }
    assert!(!dir.path().join("kage.config.stav").exists());
}

#[test]
fn config_get_and_options_list_read_the_session_workdir() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".kage")).unwrap();
    std::fs::write(
        dir.path().join(".kage/kage.config.stav"),
        "ui.theme = \"session-workdir-theme\"\n",
    )
    .unwrap();
    let h = serve(vec![], dir.path(), dir.path());
    let theme = |options: &serde_json::Value| {
        options["options"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["name"] == "theme")
            .unwrap()["value"]
            .clone()
    };

    let session = serde_json::json!({"sessionId": h.session});
    let config = h
        .client
        .request("_kage/config/get", session.clone())
        .unwrap();
    assert_eq!(config["ui"]["theme"], "session-workdir-theme");
    let options = h.client.request("_kage/options/list", session).unwrap();
    assert_eq!(theme(&options), "session-workdir-theme");

    let config = h
        .client
        .request("_kage/config/get", serde_json::json!({}))
        .unwrap();
    assert_ne!(config["ui"]["theme"], "session-workdir-theme");
    let options = h
        .client
        .request("_kage/options/list", serde_json::json!({}))
        .unwrap();
    assert_ne!(theme(&options), "session-workdir-theme");
}

#[test]
fn config_get_names_headers_and_env_without_their_values() {
    let mut config = kage_core::config::Config::default();
    config.mcp.servers.insert(
        "gh".into(),
        McpSpec {
            withheld: kage_core::config::WithheldEnv::default(),
            startup_timeout_secs: None,
            command: None,
            args: Vec::new(),
            url: Some("https://mcp.example".into()),
            headers: [("Authorization".to_owned(), "Bearer sk-live".to_owned())].into(),
            env: [("TOKEN".to_owned(), "t0ps3cret".to_owned())].into(),
            disabled: false,
            oauth: None,
            disabled_tools: Vec::new(),
        },
    );
    super::redact_secrets(&mut config);
    let server = &config.mcp.servers["gh"];
    assert_eq!(server.headers["Authorization"], super::REDACTED);
    assert_eq!(server.env["TOKEN"], super::REDACTED);
}

/// Saves the JSON `entry` under `keys` for the user of the file `path`.
fn save_entry(path: &Path, keys: &[&str], entry: &serde_json::Value) {
    kage_core::config::files::edit(path, |settings| settings.set(keys, Some(entry))).unwrap();
}

#[test]
fn config_test_refuses_an_unsaved_agent_instead_of_running_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kage.config.stav");
    // No `acp.agents.pwned` on file: the request names one and the
    // saved-spec contract refuses before anything can spawn.
    let err = super::test_saved_acp(&path, "pwned").unwrap_err();
    assert_eq!(err.code, -32602);
    assert!(err.message.contains("save the agent"), "{}", err.message);

    let err = super::test_saved_mcp(&path, "pwned").unwrap_err();
    assert_eq!(err.code, -32602);
    assert!(err.message.contains("save the server"), "{}", err.message);
    assert!(!path.exists());
}

#[test]
fn config_test_probes_the_saved_agent_spec() {
    let answer = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"fake","version":"1.0"}}}"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kage.config.stav");
    save_entry(
        &path,
        &["acp", "agents", "echo"],
        &serde_json::json!({
            "command": "sh",
            "args": ["-c", format!("read line; printf '%s\\n' '{answer}'; sleep 5")],
            "env": {},
        }),
    );
    let result = super::test_saved_acp(&path, "echo").unwrap();
    assert!(result.ok, "{}", result.message);
    assert_eq!(result.agent.as_deref(), Some("fake 1.0"));
}

#[test]
fn config_test_probes_the_saved_server_spec() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kage.config.stav");
    save_entry(
        &path,
        &["mcp", "servers", "gone"],
        &serde_json::json!({ "command": "/nonexistent/config-test-server" }),
    );
    let result = super::test_saved_mcp(&path, "gone").unwrap();
    assert!(!result.ok);
    assert!(!result.message.is_empty(), "{}", result.message);
}

#[test]
fn mcp_status_arrives_per_server_and_only_carries_changes() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_with(
        vec![text_turn("ok")],
        dir.path(),
        dir.path(),
        true,
        Modalities::default(),
    );

    let updates = updates_until(&h.inbox, &h.session, "_kage/mcp_status");
    let statuses: Vec<(&str, &str)> = updates
        .iter()
        .filter(|p| p["update"]["sessionUpdate"] == "_kage/mcp_status")
        .map(|p| {
            (
                p["update"]["name"].as_str().unwrap(),
                p["update"]["status"].as_str().unwrap(),
            )
        })
        .collect();
    let (name, status) = statuses.last().unwrap();
    assert_eq!(*name, "srv");
    assert_eq!(*status, "connected");
    for pair in statuses.windows(2) {
        assert_ne!(pair[0], pair[1], "repeated status: {statuses:?}");
    }
}

#[test]
fn fs_requests_list_and_read_under_the_session_workdir() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hello.txt"), "hi").unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let h = serve(vec![], dir.path(), dir.path());
    let created = h
        .client
        .request(
            "session/new",
            serde_json::json!({"cwd": dir.path().display().to_string()}),
        )
        .unwrap();
    let session = created["sessionId"].as_str().unwrap();

    let list = h
        .client
        .request(
            "_kage/fs",
            serde_json::json!({"sessionId": session, "op": "list", "path": ""}),
        )
        .unwrap();
    assert_eq!(
        list,
        serde_json::json!({
            "op": "list",
            "entries": [
                {"path": "hello.txt", "kind": "file", "size": 2},
                {"path": "sub", "kind": "directory", "size": 0}
            ],
            "truncated": false
        })
    );

    let read = h
        .client
        .request(
            "_kage/fs",
            serde_json::json!({"sessionId": session, "op": "read", "path": "hello.txt"}),
        )
        .unwrap();
    assert_eq!(
        read,
        serde_json::json!({
            "op": "read",
            "content": "hi",
            "truncated": false,
            "binary": false
        })
    );

    let err = h
        .client
        .request(
            "_kage/fs",
            serde_json::json!({"sessionId": session, "op": "read", "path": "../escape"}),
        )
        .unwrap_err();
    assert_eq!(err.code, -32602);
    assert!(err.message.contains("escapes workdir"));
}

#[test]
fn a_todo_write_reaches_the_client_as_a_plan_update() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(
        vec![
            tool_turn(
                "call_1",
                "todo_list",
                serde_json::json!({"todos": [
                    {"title": "Read", "status": "in_progress", "id": "1"},
                    {"title": "Write", "status": "pending", "owner": "agent", "blockedBy": ["1"]},
                    {"title": "Ship", "status": "done"}
                ]}),
            ),
            text_turn("planned"),
            text_turn("Titles"),
        ],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "go");

    let updates = updates_until(&h.inbox, &h.session, "plan");
    let plan = &updates.last().unwrap()["update"];
    assert_eq!(
        plan["entries"],
        serde_json::json!([
            {
                "content": "Read",
                "priority": "medium",
                "status": "in_progress",
                "_meta": {"kage": {"id": "1"}}
            },
            {
                "content": "Write",
                "priority": "medium",
                "status": "pending",
                "_meta": {"kage": {"owner": "agent", "blockedBy": ["1"]}}
            },
            {"content": "Ship", "priority": "medium", "status": "completed"}
        ])
    );
    prompt_end.recv_timeout(WAIT).unwrap().unwrap();
}

#[test]
fn a_todo_read_sends_no_plan_update() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(
        vec![
            tool_turn("call_1", "todo_list", serde_json::json!({})),
            text_turn("read it"),
            text_turn("Titles"),
        ],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "go");

    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    let drained = drain(&h.inbox);
    assert!(
        !update_kinds(&drained).contains(&"plan"),
        "{:?}",
        update_kinds(&drained)
    );
}

#[test]
fn editor_entries_become_server_specs_and_sse_is_refused() {
    let entries: Vec<McpServer> = serde_json::from_value(serde_json::json!([
        {
            "name": "local",
            "command": "srv",
            "args": ["--stdio"],
            "env": [{"name": "TOKEN", "value": "t"}],
        },
        {
            "type": "http",
            "name": "remote",
            "url": "https://mcp.example.com/mcp",
            "headers": [{"name": "Authorization", "value": "Bearer x"}],
        },
    ]))
    .unwrap();
    let specs = editor_servers(&entries).unwrap();
    let local = &specs["local"];
    assert_eq!(local.command.as_deref(), Some("srv"));
    assert_eq!(local.args, ["--stdio"]);
    assert_eq!(local.env["TOKEN"], "t");
    assert!(local.url.is_none());
    let remote = &specs["remote"];
    assert!(remote.command.is_none());
    assert_eq!(remote.url.as_deref(), Some("https://mcp.example.com/mcp"));
    assert_eq!(remote.headers["Authorization"], "Bearer x");
    assert!(!remote.disabled && remote.oauth.is_none());

    let sse: Vec<McpServer> = serde_json::from_value(serde_json::json!([
        {"type": "sse", "name": "old", "url": "https://mcp.example.com/sse", "headers": []},
    ]))
    .unwrap();
    let err = editor_servers(&sse).unwrap_err();
    assert_eq!(err.code, -32602);
    assert!(
        err.message.contains("`old` uses the sse transport"),
        "{}",
        err.message
    );
}

#[test]
fn initialize_advertises_http_mcp_servers_only() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    let params = serde_json::json!({"protocolVersion": PROTOCOL_VERSION, "clientCapabilities": {}});
    let init = h.client.request("initialize", params).unwrap();
    let caps = &init["agentCapabilities"]["mcpCapabilities"];
    assert_eq!(caps["http"], true);
    assert_eq!(caps["sse"], false);
}

#[test]
fn a_new_session_connects_the_editor_servers() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());

    let params = serde_json::json!({"cwd": dir.path(), "mcpServers": [editor_entry(dir.path())]});
    let created = h.client.request("session/new", params).unwrap();
    let session = created["sessionId"].as_str().unwrap();
    let updates = updates_until(&h.inbox, session, "available_commands_update");
    let update = &updates.last().unwrap()["update"];
    assert_eq!(
        update["availableCommands"],
        serde_json::json!([{ "name": "ed:greet", "description": "Say hi" }])
    );

    let sse = serde_json::json!({"type": "sse", "name": "old", "url": "http://x", "headers": []});
    let params = serde_json::json!({"cwd": dir.path(), "mcpServers": [sse]});
    let err = h.client.request("session/new", params).unwrap_err();
    assert_eq!(err.code, -32602);
}

#[test]
fn a_tool_of_an_editor_server_asks_and_sees_its_env() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let session = record(dir.path(), &cwd, "mock/m", 1, &[]);
    let h = serve(
        vec![
            tool_turn("call_1", "ed__show", serde_json::json!({})),
            text_turn("done"),
            text_turn("title"),
        ],
        dir.path(),
        dir.path(),
    );
    let params = serde_json::json!({
        "sessionId": session,
        "cwd": cwd,
        "mcpServers": [editor_entry(dir.path())],
    });
    h.client.request("session/resume", params).unwrap();
    let prompt_end = prompt_async(&h.client, &session, "show it");

    let (ask, params) = until_ask(&h.inbox, &mut Vec::new());
    assert_eq!(params["sessionId"], session);
    assert_eq!(params["toolCall"]["title"], "ed.show");
    allow(&h.client, &ask);

    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    // The resumed session's title call may land first; keep the run's
    // own calls in order.
    let runs: Vec<_> = h
        .mock
        .requests()
        .into_iter()
        .filter(|req| req.system.is_none())
        .collect();
    assert!(runs[0].tools.iter().any(|t| t.name == "ed__show"));
    let results: Vec<_> = runs[1]
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|c| match c {
            Content::ToolResultBlock {
                output, is_error, ..
            } => Some((output.as_str(), *is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(results, [("ED_VAR=hello", false)]);
}

#[test]
fn a_new_session_is_answered_before_its_updates_as_the_input_ends() {
    let dir = tempfile::tempdir().unwrap();
    let (srv_r, mut cli_w) = std::io::pipe().unwrap();
    let (cli_r, srv_w) = std::io::pipe().unwrap();
    let params = serde_json::json!({"cwd": dir.path(), "mcpServers": []});
    let request =
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": params});
    writeln!(cli_w, "{request}").unwrap();
    let provider = Listed::of(MockProvider::sequence(Vec::new()));
    let host = test_host(
        Arc::new(provider),
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
        true,
        false,
    );
    std::thread::spawn(move || host.serve(BufReader::new(srv_r), srv_w).unwrap());

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(cli_r).lines() {
            if tx
                .send(serde_json::from_str::<serde_json::Value>(&line.unwrap()).unwrap())
                .is_err()
            {
                break;
            }
        }
    });
    let mut lines = Vec::new();
    loop {
        match rx.recv_timeout(WAIT).expect("no session/new answer") {
            line if line["id"] == 1 => {
                lines.push(line);
                break;
            }
            line => lines.push(line),
        }
    }
    loop {
        match rx.recv_timeout(WAIT).expect("no session updates") {
            line if line["params"]["sessionId"].is_string() => {
                lines.push(line);
                break;
            }
            line => lines.push(line),
        }
    }
    drop(cli_w);
    while let Ok(line) = rx.recv_timeout(WAIT) {
        lines.push(line);
    }
    let answered = lines.iter().position(|l| l["id"] == 1).expect("answered");
    let session = &lines[answered]["result"]["sessionId"];
    let updates: Vec<usize> = (0..lines.len())
        .filter(|&i| lines[i]["params"]["sessionId"] == *session)
        .collect();
    assert!(!updates.is_empty(), "{lines:?}");
    assert!(updates.iter().all(|&i| i > answered), "{lines:?}");
}

/// Loading an open session again under a prefix renames it on the
/// connection: the old id is gone, so the one attachment is released
/// once and the session closes.
#[test]
fn a_reload_under_a_prefix_replaces_the_old_id() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let session = record(
        dir.path(),
        &cwd,
        "mock/m",
        1,
        &[message(Role::User, vec![text("hello")], None)],
    );
    let h = serve(vec![text_turn("ok")], dir.path(), dir.path());
    let load = |id: &str| {
        h.client
            .request(
                "session/load",
                serde_json::json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
            )
            .unwrap()
    };
    let close = |id: &str| {
        h.client
            .request("session/close", serde_json::json!({"sessionId": id}))
    };
    let prefix = &session[..12];
    load(&session);
    load(prefix);
    close(prefix).unwrap();
    let error = close(&session).unwrap_err();
    assert_eq!(error.code, -32602, "{error}");
    let engine = SessionId(session.parse().unwrap());
    let deadline = Instant::now() + WAIT;
    while h.host.workdir(engine).is_some() {
        assert!(Instant::now() < deadline, "the session closes");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A session closed and loaded again on one connection gets its
/// commands again: the bridge forgot what it had sent the closed one.
#[test]
fn a_reloaded_session_gets_its_commands_again() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let session = record(
        dir.path(),
        &cwd,
        "mock/m",
        1,
        &[message(Role::User, vec![text("hello")], None)],
    );
    let h = serve_with(
        vec![text_turn("ok")],
        dir.path(),
        dir.path(),
        true,
        Modalities::default(),
    );
    let params = serde_json::json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    for _ in 0..2 {
        h.client.request("session/load", params.clone()).unwrap();
        updates_until(&h.inbox, &session, "available_commands_update");
        h.client
            .request("session/close", serde_json::json!({"sessionId": session}))
            .unwrap();
    }
}

#[test]
fn a_session_without_mcp_prompts_gets_no_commands() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(vec![text_turn("ok")], dir.path(), dir.path());
    prompt(&h.client, &h.session, "hi");
    let updates = drain(&h.inbox);
    assert!(!update_kinds(&updates).contains(&"available_commands_update"));
}

#[test]
fn only_live_servers_offer_commands_and_bare_prompts_take_no_input() {
    use kage_core::protocol::McpPrompt;

    let prompt = McpPrompt {
        name: "p".into(),
        description: None,
        arguments: Vec::new(),
    };
    let server = |name: &str, status| McpServerInfo {
        name: name.into(),
        status,
        tools: 0,
        resources: Vec::new(),
        templates: Vec::new(),
        prompts: vec![prompt.clone()],
    };
    let failed = McpServerStatus::Failed {
        error: "gone".into(),
    };
    let servers = [
        server("down", failed),
        server("auth", McpServerStatus::NeedsAuth),
        server("up", McpServerStatus::Connected),
    ];
    assert_eq!(
        prompt_commands(&servers),
        [serde_json::json!({ "name": "up:p", "description": "" })]
    );
}

#[test]
fn usage_updates_carry_tokens_and_known_zero_costs() {
    let mut usage = Usage {
        context_used: 50,
        context_window: 200,
        ..Usage::default()
    };
    let Some(SessionUpdate::UsageUpdate(update)) = usage_update(&usage) else {
        panic!("no usage_update");
    };
    assert_eq!((update.used, update.size), (50, 200));
    assert!(update.cost.unwrap().amount.abs() < f64::EPSILON);
    usage.total.input = 30;
    usage.total.cache_read = 12;
    let Some(SessionUpdate::UsageUpdate(update)) = usage_update(&usage) else {
        panic!("no usage_update");
    };
    let tokens = update.meta.and_then(|meta| meta.kage).unwrap();
    assert_eq!((tokens.input, tokens.cache_read), (30, 12));
    usage.cost = 0.25;
    let Some(SessionUpdate::UsageUpdate(update)) = usage_update(&usage) else {
        panic!("no usage_update");
    };
    let cost = update.cost.unwrap();
    assert_eq!((cost.amount, cost.currency.as_str()), (0.25, "USD"));
    usage.context_window = 0;
    assert!(usage_update(&usage).is_none());
}

#[test]
fn a_usage_update_marks_a_compactions_estimated_context() {
    let usage = Usage {
        context_used: 40,
        context_window: 200,
        context_estimated: true,
        ..Usage::default()
    };
    let Some(SessionUpdate::UsageUpdate(update)) = usage_update(&usage) else {
        panic!("no usage_update");
    };
    let tokens = update.meta.and_then(|meta| meta.kage).unwrap();
    assert!(tokens.context_estimated);
    let wire = serde_json::to_value(tokens).unwrap();
    assert_eq!(wire["contextEstimated"], true, "{wire}");
}

#[test]
fn usage_updates_distinguish_recorded_estimated_and_incomplete_costs() {
    for (status, expected) in [
        (
            kage_core::CostStatus::Recorded,
            kage_acp::acp::CostStatus::Recorded,
        ),
        (
            kage_core::CostStatus::Estimated,
            kage_acp::acp::CostStatus::Estimated,
        ),
        (
            kage_core::CostStatus::Incomplete,
            kage_acp::acp::CostStatus::Incomplete,
        ),
    ] {
        let usage = Usage {
            total: usage(30, 10),
            context_window: WINDOW,
            cost: 0.25,
            cost_status: status,
            ..Usage::default()
        };
        let Some(SessionUpdate::UsageUpdate(update)) = usage_update(&usage) else {
            panic!("expected usage");
        };
        assert!((update.cost.unwrap().amount - 0.25).abs() < 1e-12);
        assert_eq!(update.meta.unwrap().kage.unwrap().cost_status, expected);
    }
    let mut usage = Usage {
        total: usage(30, 10),
        context_window: WINDOW,
        ..Usage::default()
    };
    let Some(SessionUpdate::UsageUpdate(free)) = usage_update(&usage) else {
        panic!("expected usage");
    };
    assert!(free.cost.unwrap().amount.abs() < f64::EPSILON);
    usage.cost_status = kage_core::CostStatus::Incomplete;
    let Some(SessionUpdate::UsageUpdate(unknown)) = usage_update(&usage) else {
        panic!("expected usage");
    };
    assert!(unknown.cost.is_none());
}

#[test]
fn a_loaded_session_reports_saved_costs_without_the_original_provider() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let accepted = message(
        Role::Assistant,
        vec![text("saved answer")],
        Some(usage(100, 20)),
    );
    let rejected = kage_session::ExtraUsage {
        usage: usage(50, 10),
    }
    .into_entry(EntryId::new(), chrono::Utc::now());
    let price = |entry: &SessionEntry, model: &str, amount| {
        kage_session::UsageCost {
            entry: entry.id(),
            model: model.into(),
            amount: Some(amount),
        }
        .into_entry(EntryId::new(), chrono::Utc::now())
        .unwrap()
    };
    let session = record(
        dir.path(),
        &cwd,
        "unavailable/original",
        1,
        &[
            message(Role::User, vec![text("saved prompt")], None),
            price(&accepted, "unavailable/original", 0.25),
            accepted,
            price(&rejected, "unavailable/other", 0.1),
            rejected,
        ],
    );
    let h = serve(Vec::new(), dir.path(), dir.path());
    h.client
        .request(
            "session/load",
            serde_json::json!({
                "sessionId": session,
                "cwd": cwd,
                "mcpServers": []
            }),
        )
        .unwrap();
    let updates = updates_until(&h.inbox, &session, "usage_update");
    let usage = &updates.last().unwrap()["update"];
    assert!((usage["cost"]["amount"].as_f64().unwrap() - 0.35).abs() < 1e-12);
    assert_eq!(usage["_meta"]["kage"]["input"], 150);
    assert_eq!(usage["_meta"]["kage"]["output"], 30);
    assert_eq!(usage["used"], 120);
    assert!(usage["_meta"]["kage"].get("costStatus").is_none());
}

fn kind(update: &SessionUpdate) -> &'static str {
    match update {
        SessionUpdate::ToolCall(_) => "tool_call",
        SessionUpdate::ToolCallUpdate(_) => "tool_call_update",
        _ => "other",
    }
}

/// The per-session held buffer keeps the first updates and drops
/// later ones, so an unannounced session cannot grow it without
/// bound.
#[test]
fn held_updates_stop_at_a_hard_cap() {
    use super::bridge::{HELD_CAP, HeldUpdates, hold};
    use kage_acp::acp::{ContentBlock, MessageChunk};

    let held = Held::default();
    let session = SessionId::new();
    lock(&held).insert(session, HeldUpdates::default());
    let chunk = |n: u64| {
        SessionUpdate::AgentMessageChunk(MessageChunk {
            content: ContentBlock::text(n.to_string()),
            meta: None,
        })
    };
    for n in 0..HELD_CAP as u64 + 100 {
        let mut held = lock(&held);
        hold(held.get_mut(&session).unwrap(), chunk(n));
    }
    let updates = lock(&held).remove(&session).unwrap();
    assert_eq!(updates.updates.len(), HELD_CAP);
    assert_eq!(updates.updates[0], chunk(0));
    assert_eq!(updates.updates.last().unwrap(), &chunk(HELD_CAP as u64 - 1));
    assert_eq!(updates.dropped, 100);
}

/// The agent side of a pipe pair, and the inbox its notifications
/// land in.
fn peer_inbox() -> (Peer, mpsc::Receiver<Inbound>) {
    let (cli_r, srv_w) = std::io::pipe().unwrap();
    let (srv_r, cli_w) = std::io::pipe().unwrap();
    let (agent, _agent_in, _reader) = kage_jsonrpc::connect(BufReader::new(srv_r), srv_w);
    let (_client, inbox, _client_reader) = kage_jsonrpc::connect(BufReader::new(cli_r), cli_w);
    (agent, inbox)
}

#[test]
fn a_flushed_held_buffer_reports_what_the_cap_dropped() {
    use super::bridge::{HELD_CAP, HeldUpdates, flush_held, hold};
    use kage_acp::acp::{ContentBlock, MessageChunk};

    let (peer, inbox) = peer_inbox();
    let chunk = |n: usize| {
        SessionUpdate::AgentMessageChunk(MessageChunk {
            content: ContentBlock::text(n.to_string()),
            meta: None,
        })
    };
    let mut held = HeldUpdates::default();
    for n in 0..HELD_CAP + 3 {
        hold(&mut held, chunk(n));
    }
    // The pipe plus the inbound channel hold far less than HELD_CAP
    // updates, so the flush must run while this thread drains.
    let flush_peer = peer.clone();
    let flusher = std::thread::spawn(move || flush_held(&flush_peer.into(), "c1", held));

    let mut seen = 0;
    let marker = loop {
        let Inbound::Notification { params, .. } = inbox.recv_timeout(WAIT).expect("no update")
        else {
            continue;
        };
        let text = params["update"]["content"]["text"].as_str().unwrap_or("");
        if text.contains("were dropped") {
            break text.to_owned();
        }
        seen += 1;
    };
    flusher.join().unwrap();
    assert_eq!(seen, HELD_CAP, "every kept update is replayed first");
    assert!(marker.contains("3 updates were dropped"), "{marker}");
}

#[test]
fn an_under_cap_flush_sends_no_marker() {
    use super::bridge::{HeldUpdates, flush_held, hold};
    use kage_acp::acp::{ContentBlock, MessageChunk};

    let (peer, inbox) = peer_inbox();
    let mut held = HeldUpdates::default();
    hold(
        &mut held,
        SessionUpdate::AgentMessageChunk(MessageChunk {
            content: ContentBlock::text("only"),
            meta: None,
        }),
    );
    let flush_peer = peer.clone();
    let flusher = std::thread::spawn(move || flush_held(&flush_peer.into(), "c1", held));
    flusher.join().unwrap();

    let mut texts = Vec::new();
    while let Ok(Inbound::Notification { params, .. }) =
        inbox.recv_timeout(Duration::from_millis(300))
    {
        texts.push(
            params["update"]["content"]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        );
    }
    assert_eq!(texts, ["only"]);
}

#[test]
fn a_malformed_question_ask_shows_as_an_ordinary_permission() {
    use super::bridge::{AskKind, ask_kind, permission_call, question_prompts};

    let malformed = serde_json::json!({"questions": "nope"});
    let tool_call = permission_call(
        Some(&ToolCallId::new("call_q")),
        "ask_user_question",
        &malformed,
        &kage_core::protocol::PermissionGrant::Tool,
    );
    let kind = ask_kind("ask_user_question", &malformed, tool_call);
    let AskKind::Permission(update) = kind else {
        panic!("a malformed questions array must not spawn questions");
    };
    assert_eq!(update.raw_input.unwrap(), malformed);

    assert_eq!(question_prompts(&malformed), None);
    assert_eq!(
        question_prompts(&serde_json::json!({"questions": []})),
        None
    );
    let valid = serde_json::json!({"questions": [
        {"header": "Store", "question": "Where?",
         "options": [{"label": "Disk", "description": "Kept"}]}
    ]});
    assert_eq!(question_prompts(&valid).unwrap().len(), 1);
}

fn status(update: &SessionUpdate) -> Option<ToolCallStatus> {
    match update {
        SessionUpdate::ToolCall(call) => Some(call.status),
        SessionUpdate::ToolCallUpdate(update) => update.status,
        _ => None,
    }
}

#[test]
fn a_tool_call_is_announced_once_then_updated_when_something_changed() {
    let id = ToolCallId::new("call_1");
    let args = |input: serde_json::Value| LoopEvent::ToolCallArgsDelta {
        id: id.clone(),
        name: "ed__run".into(),
        input_partial: input,
    };
    let events = [
        args(serde_json::json!({})),
        args(serde_json::json!({ "command": "ls" })),
        args(serde_json::json!({ "command": "ls" })),
        LoopEvent::ToolCallStart {
            id: id.clone(),
            name: "ed__run".into(),
            input_partial: serde_json::json!({ "command": "ls" }),
        },
        LoopEvent::ToolExecutionStart { id: id.clone() },
        LoopEvent::ToolUpdate {
            id: id.clone(),
            update: ToolUpdate {
                content: "a.txt".into(),
                structured: None,
            },
        },
        LoopEvent::ToolCallEnd {
            id,
            output: ToolOutput::default(),
        },
    ];
    let mut seen = HashMap::new();
    let updates: Vec<SessionUpdate> = events
        .iter()
        .filter_map(|e| to_update(&mut seen, e))
        .collect();
    let kinds: Vec<&str> = updates.iter().map(kind).collect();
    assert_eq!(
        kinds,
        [
            "tool_call",
            "tool_call_update",
            "tool_call_update",
            "tool_call_update",
            "tool_call_update"
        ]
    );
    let statuses: Vec<Option<ToolCallStatus>> = updates.iter().map(status).collect();
    assert_eq!(
        statuses,
        [
            Some(ToolCallStatus::Pending),
            None,
            Some(ToolCallStatus::InProgress),
            None,
            Some(ToolCallStatus::Completed)
        ]
    );
    let SessionUpdate::ToolCall(call) = &updates[0] else {
        unreachable!()
    };
    assert_eq!(call.title, "ed.run");
    let SessionUpdate::ToolCallUpdate(update) = &updates[1] else {
        unreachable!()
    };
    assert_eq!(
        update.raw_input,
        Some(serde_json::json!({ "command": "ls" }))
    );
    // The running call carries the complete input, so a client showing
    // the call as it runs can name what is running.
    let SessionUpdate::ToolCallUpdate(update) = &updates[2] else {
        unreachable!()
    };
    assert_eq!(
        update.raw_input,
        Some(serde_json::json!({ "command": "ls" }))
    );
}

#[test]
fn a_finished_edit_carries_its_changes_as_diffs() {
    let id = ToolCallId::new("call_edit");
    let mut seen = HashMap::new();
    let input = serde_json::json!({
        "path": "src/a.rs",
        "changes": [
            {"old_str": "a", "new_str": "b"},
            {"range": {"start": 2, "end": 2}, "text": "c\n"},
        ],
    });
    to_update(
        &mut seen,
        &LoopEvent::ToolCallStart {
            id: id.clone(),
            name: "edit".into(),
            input_partial: input,
        },
    );
    let Some(SessionUpdate::ToolCallUpdate(update)) = to_update(
        &mut seen,
        &LoopEvent::ToolCallEnd {
            id,
            output: ToolOutput {
                text: "edited".into(),
                ..ToolOutput::default()
            },
        },
    ) else {
        panic!("the end is an update");
    };
    let diffs: Vec<_> = update
        .content
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter_map(|content| match content {
            kage_acp::acp::ToolCallContent::Diff(diff) => Some(diff),
            _ => None,
        })
        .collect();
    assert_eq!(diffs.len(), 1, "a line-range change names no old text");
    assert_eq!(diffs[0].path, "src/a.rs");
    assert_eq!(diffs[0].old_text.as_deref(), Some("a"));
    assert_eq!(diffs[0].new_text, "b");
}

#[test]
fn a_streamed_swarm_call_sends_its_meta_only_when_it_changes() {
    let id = ToolCallId::new("call_swarm");
    let inputs = [
        serde_json::json!({"description": "fan"}),
        serde_json::json!({"description": "fan", "items": ["a"]}),
        serde_json::json!({"description": "fan", "items": ["a"], "agent": "general"}),
        serde_json::json!({"description": "fan", "items": ["a"], "agent": "general", "fork": true}),
        serde_json::json!({"description": "fan", "items": ["a", "b"], "agent": "general", "fork": true}),
    ];
    let mut seen = HashMap::new();
    let members: Vec<Option<Vec<String>>> = inputs
        .into_iter()
        .map(|input_partial| {
            let update = to_update(
                &mut seen,
                &LoopEvent::ToolCallArgsDelta {
                    id: id.clone(),
                    name: "swarm".into(),
                    input_partial,
                },
            );
            let meta = match update {
                Some(SessionUpdate::ToolCall(call)) => call.meta,
                Some(SessionUpdate::ToolCallUpdate(update)) => update.meta,
                other => panic!("expected a tool call update, got {other:?}"),
            };
            meta.and_then(|meta| meta.kage.swarm)
                .map(|swarm| swarm.members)
        })
        .collect();
    assert_eq!(
        members,
        [
            None,
            Some(vec!["a".to_owned()]),
            None,
            None,
            Some(vec!["a".to_owned(), "b".to_owned()]),
        ]
    );
}

#[test]
fn text_maps_to_agent_message_chunks() {
    let update = to_update(
        &mut HashMap::new(),
        &LoopEvent::TextDelta {
            id: MessageId::new(),
            delta: "hi".into(),
        },
    );
    assert!(matches!(update, Some(SessionUpdate::AgentMessageChunk(_))));
}

#[test]
fn max_tokens_surfaces_as_max_tokens() {
    assert_eq!(
        stop_reason(Some(CoreStopReason::MaxTokens)),
        StopReason::MaxTokens
    );
}

#[test]
fn ordinary_endings_map_to_end_turn() {
    assert_eq!(stop_reason(None), StopReason::EndTurn);
    assert_eq!(
        stop_reason(Some(CoreStopReason::EndTurn)),
        StopReason::EndTurn
    );
    assert_eq!(
        stop_reason(Some(CoreStopReason::ToolUse)),
        StopReason::EndTurn
    );
}

#[test]
fn built_in_tools_get_kind_hints() {
    assert_eq!(tool_kind("shell"), ToolKind::Execute);
    assert_eq!(tool_kind("grep"), ToolKind::Search);
    assert_eq!(tool_kind("github__create_issue"), ToolKind::Other);
}

fn chunk_texts(updates: &[serde_json::Value]) -> Vec<String> {
    updates
        .iter()
        .filter(|p| p["update"]["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|p| p["update"]["content"]["text"].as_str())
        .map(str::to_owned)
        .collect()
}

/// Waits until `call` holds, so an async side effect (a generated title
/// taking the next provider script) settles before the test moves on.
fn until(call: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + WAIT;
    while !call() {
        assert!(
            std::time::Instant::now() < deadline,
            "condition not reached"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Attaches the harness client and a second connection to the recorded
/// `session`, one connection each on the same host.
fn attach_both(h: &Harness, c2: &Connection, session: &str, cwd: &str) {
    let params = serde_json::json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    h.client.request("session/resume", params.clone()).unwrap();
    c2.client.request("session/load", params).unwrap();
}

/// Waits for the `$/cancel_request` withdrawing `ask`, returning the
/// session updates that arrived first: the engine resumes the run before
/// it publishes the answer that withdraws the other asks, so the run's
/// updates can come ahead of the cancel.
fn wait_cancel(inbox: &mpsc::Receiver<Inbound>, ask: &serde_json::Value) -> Vec<serde_json::Value> {
    let mut before = Vec::new();
    loop {
        match inbox.recv_timeout(WAIT).expect("no cancel") {
            Inbound::Notification { method, params }
                if method == "$/cancel_request" && params["requestId"] == *ask =>
            {
                return before;
            }
            Inbound::Notification { method, params } if method == "session/update" => {
                before.push(params);
            }
            _ => {}
        }
    }
}

/// A connection driven by hand, so the test can close it while a
/// request is still out.
struct RawClient {
    writer: std::io::PipeWriter,
    reader: BufReader<std::io::PipeReader>,
}

impl RawClient {
    fn send(&mut self, id: u64, method: &str, params: &serde_json::Value) {
        let request =
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.writer, "{request}").unwrap();
    }

    /// The next message, or `None` when the connection closed.
    fn recv(&mut self) -> Option<serde_json::Value> {
        let mut line = String::new();
        self.reader.read_line(&mut line).ok().filter(|n| *n > 0)?;
        Some(serde_json::from_str(&line).unwrap())
    }

    /// Reads until the `session/request_permission` request arrives.
    fn until_ask(&mut self) -> serde_json::Value {
        loop {
            let message = self.recv().expect("no permission request");
            if message["method"] == "session/request_permission" {
                return message["id"].clone();
            }
        }
    }
}

impl Harness {
    /// Attaches the survivor before starting the run. A load response alone
    /// does not mean its held live updates have been sent.
    fn connect_announced(&self, session: &str, cwd: &str) -> Connection {
        let (opened, announced) = mpsc::channel();
        let (session, cwd) = (session.to_owned(), cwd.to_owned());
        let connection = connect_with(&self.host, move |agent| {
            agent
                .open_recorded(&session, &cwd, &[], None, false, None)
                .unwrap();
            // This returns after the held updates have been written, not
            // just after the held queue has been removed from the map.
            agent.session_announced(&session);
            opened.send(()).unwrap();
        });
        announced.recv_timeout(WAIT).expect("survivor announced");
        connection
    }

    /// Close the raw owner, fence its possible queued decision, and require
    /// the survivor's wire to remain silent within one observation window.
    fn assert_silent_detach(
        &self,
        raw: RawClient,
        detached: &mpsc::Receiver<Result<(), RpcError>>,
        c2: &Connection,
        engine_id: SessionId,
    ) {
        let deadline = Instant::now() + Duration::from_millis(300);
        let remaining = || {
            deadline
                .checked_duration_since(Instant::now())
                .expect("disconnect observation deadline elapsed")
        };
        drop(raw);
        detached
            .recv_timeout(remaining())
            .expect("raw connection did not detach")
            .expect("raw connection did not close cleanly");
        // Detach joined the raw ask worker. This query follows any decision it
        // or detach enqueued on the same dispatcher, before the survivor can allow.
        let hosted = self
            .host
            .engine
            .request_hosted_sessions()
            .recv_timeout(remaining())
            .expect("dispatcher did not reach the detach fence");
        assert!(hosted.contains(&(engine_id, None)));
        let message = c2.inbox.recv_timeout(remaining());
        assert!(
            matches!(message, Err(mpsc::RecvTimeoutError::Timeout)),
            "unexpected message after peer disconnect: {message:?}"
        );
    }

    /// Opens a second connection on the same host, driven by hand.
    fn connect_raw(&self) -> (RawClient, mpsc::Receiver<Result<(), RpcError>>) {
        let (srv_r, cli_w) = std::io::pipe().unwrap();
        let (cli_r, srv_w) = std::io::pipe().unwrap();
        let host = Arc::clone(&self.host);
        let (finished, detached) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = finished.send(host.serve(BufReader::new(srv_r), srv_w));
        });
        (
            RawClient {
                writer: cli_w,
                reader: BufReader::new(cli_r),
            },
            detached,
        )
    }
}

#[test]
fn the_first_answer_wins_and_the_other_ask_is_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let path = dir.path().display().to_string();
    let session = record(dir.path(), &cwd, "mock/m", 0, &[]);
    let h = serve(
        vec![
            tool_turn("call_1", "ls", serde_json::json!({ "path": path })),
            text_turn("done"),
        ],
        dir.path(),
        dir.path(),
    );
    let c2 = h.connect();
    attach_both(&h, &c2, &session, &cwd);
    let prompt_end = prompt_async(&h.client, &session, "go");

    let mut first = Vec::new();
    let (ask_1, params_1) = until_ask(&h.inbox, &mut first);
    let mut second = Vec::new();
    let (ask_2, params_2) = until_ask(&c2.inbox, &mut second);
    assert_eq!(params_1["sessionId"], session);
    assert_eq!(params_2["sessionId"], session);
    assert_eq!(params_1["toolCall"]["toolCallId"], "call_1");
    assert_eq!(params_2["toolCall"]["toolCallId"], "call_1");

    allow(&h.client, &ask_1);
    wait_cancel(&c2.inbox, &ask_2);
    allow(&c2.client, &ask_2);

    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    let mut all = first;
    all.extend(drain(&h.inbox));
    let announced = all
        .iter()
        .filter(|p| {
            p["update"]["sessionUpdate"] == "tool_call" && p["update"]["toolCallId"] == "call_1"
        })
        .count();
    assert_eq!(announced, 1, "the tool ran more than once");
}

fn decision_or_call_execution(event: &kage_core::protocol::Event) -> bool {
    use kage_core::protocol::Event;
    match event {
        Event::Host(HostEvent::PermissionResolved { .. }) => true,
        Event::Loop(LoopEvent::ToolExecutionStart { id } | LoopEvent::ToolCallEnd { id, .. }) => {
            id.0 == "call_1"
        }
        _ => false,
    }
}

#[test]
fn native_disconnect_oracle_distinguishes_call_execution_from_proposal() {
    use kage_core::protocol::{Event, RequestId};

    let id = ToolCallId::new("call_1");
    assert!(!decision_or_call_execution(&Event::Loop(
        LoopEvent::ToolCallStart {
            id: id.clone(),
            name: "ls".into(),
            input_partial: serde_json::Value::Null,
        }
    )));
    assert!(decision_or_call_execution(&Event::Host(
        HostEvent::PermissionResolved {
            request_id: RequestId(7),
        }
    )));
    assert!(decision_or_call_execution(&Event::Loop(
        LoopEvent::ToolExecutionStart { id }
    )));
}

#[test]
fn a_connection_that_closes_while_asked_sends_no_decision() {
    struct Observer<'a> {
        engine: &'a crate::engine::Engine,
        id: crate::engine::SubscriptionId,
    }
    impl Drop for Observer<'_> {
        fn drop(&mut self) {
            self.engine.unsubscribe(self.id);
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let path = dir.path().display().to_string();
    let engine_id = SessionId::new();
    let session = record_as(
        dir.path(),
        engine_id,
        &cwd,
        "mock/m",
        0,
        &[titled("Permission disconnect fixture")],
    );
    let h = serve(
        vec![
            tool_turn("call_1", "ls", serde_json::json!({ "path": path })),
            text_turn("done"),
        ],
        dir.path(),
        dir.path(),
    );
    let (mut raw, detached) = h.connect_raw();
    let before_allow = Arc::new(AtomicBool::new(true));
    let premature = Arc::new(AtomicBool::new(false));
    let _observer = Observer {
        engine: &h.host.engine,
        id: h.host.engine.subscribe(Box::new({
            let before_allow = Arc::clone(&before_allow);
            let premature = Arc::clone(&premature);
            move |envelope| {
                if envelope.session == engine_id
                    && before_allow.load(Ordering::SeqCst)
                    && decision_or_call_execution(&envelope.event)
                {
                    premature.store(true, Ordering::SeqCst);
                }
            }
        })),
    };
    let engine_ask = || {
        let asks = lock(&h.host.live).asks_under(engine_id);
        let [ask] = asks.as_slice() else {
            panic!("expected exactly one surviving engine permission request");
        };
        assert_eq!(ask.session, engine_id);
        assert!(!ask.question);
        ask.request_id
    };

    let params = serde_json::json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    raw.send(1, "session/resume", &params);
    let resumed = std::iter::from_fn(|| raw.recv())
        .find(|message| message["id"] == 1)
        .expect("no raw resume response");
    assert!(resumed.get("result").is_some(), "{resumed:?}");
    let c2 = h.connect_announced(&session, &cwd);

    let params = serde_json::json!({
        "sessionId": session,
        "prompt": [{"type": "text", "text": "go"}],
    });
    raw.send(2, "session/prompt", &params);
    raw.until_ask();
    let (ask_2, params) = until_ask(&c2.inbox, &mut Vec::new());
    assert_eq!(params["sessionId"], session);
    assert_eq!(params["toolCall"]["toolCallId"], "call_1");
    let pending = h.host.engine.hold_events(engine_ask);

    h.assert_silent_detach(raw, &detached, &c2, engine_id);

    h.host
        .engine
        .hold_events(|| assert_eq!(engine_ask(), pending));
    before_allow.store(false, Ordering::SeqCst);
    allow(&c2.client, &ask_2);
    let seen = updates_until(&c2.inbox, &session, "agent_message_chunk");
    let terminal: Vec<_> = seen
        .iter()
        .filter_map(|params| {
            let update = &params["update"];
            let status = update["status"].as_str()?;
            (update["sessionUpdate"] == "tool_call_update"
                && update["toolCallId"] == "call_1"
                && matches!(status, "completed" | "failed"))
            .then_some(status)
        })
        .collect();
    assert_eq!(terminal, ["completed"]);
    assert_eq!(chunk_texts(&seen).last().unwrap(), "done");
    assert!(
        !premature.load(Ordering::SeqCst),
        "permission resolved or call_1 ran before survivor allow"
    );
}

#[test]
fn a_prompt_from_another_client_is_refused_while_a_run_is_out() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let path = dir.path().display().to_string();
    let session = record(dir.path(), &cwd, "mock/m", 0, &[]);
    let h = serve(
        vec![
            tool_turn("call_1", "ls", serde_json::json!({ "path": path })),
            text_turn("done"),
            text_turn("run title"),
            text_turn("again"),
        ],
        dir.path(),
        dir.path(),
    );
    let c2 = h.connect();
    attach_both(&h, &c2, &session, &cwd);
    let prompt_end = prompt_async(&h.client, &session, "go");

    let (ask_1, _) = until_ask(&h.inbox, &mut Vec::new());
    let params = serde_json::json!({
        "sessionId": session,
        "prompt": [{"type": "text", "text": "me too"}],
    });
    let refused = c2.client.request("session/prompt", params).unwrap_err();
    assert_eq!(refused.code, kage_acp::acp::SESSION_BUSY);
    assert!(refused.message.contains("busy"), "{}", refused.message);

    allow(&h.client, &ask_1);
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    until(|| h.mock.call_count() >= 2);

    assert_eq!(
        prompt(&c2.client, &session, "again")["stopReason"],
        "end_turn"
    );
}

#[test]
fn the_non_owner_sees_the_prompt_and_the_owner_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let session = record(dir.path(), &cwd, "mock/m", 0, &[]);
    let h = serve(
        vec![
            text_turn("hi there"),
            text_turn("first title"),
            text_turn("look reply"),
        ],
        dir.path(),
        dir.path(),
    );
    let c2 = h.connect();
    attach_both(&h, &c2, &session, &cwd);

    let params = serde_json::json!({
        "sessionId": session,
        "prompt": [{"type": "text", "text": "hello"}],
    });
    let response = h.client.request("session/prompt", params).unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    until(|| h.mock.call_count() >= 2);

    let owner = drain(&h.inbox);
    assert!(
        !owner
            .iter()
            .any(|p| p["update"]["sessionUpdate"] == "user_message_chunk")
    );
    let other = updates_until(&c2.inbox, &session, "agent_message_chunk");
    let echo = other
        .iter()
        .position(|p| p["update"]["sessionUpdate"] == "user_message_chunk")
        .expect("no echo");
    let reply = other
        .iter()
        .position(|p| p["update"]["sessionUpdate"] == "agent_message_chunk")
        .expect("no reply");
    assert!(echo < reply);
    assert_eq!(other[echo]["update"]["content"]["text"], "hello");

    let params = serde_json::json!({
        "sessionId": session,
        "prompt": [
            {"type": "text", "text": "look"},
            {"type": "image", "data": "aGk=", "mimeType": "image/png"},
        ],
    });
    let response = h.client.request("session/prompt", params).unwrap();
    assert_eq!(response["stopReason"], "end_turn");

    let other = drain(&c2.inbox);
    let echoed: Vec<_> = other
        .iter()
        .filter(|p| p["update"]["sessionUpdate"] == "user_message_chunk")
        .map(|p| p["update"]["content"].clone())
        .collect();
    assert_eq!(echoed.len(), 2, "{other:?}");
    assert_eq!(echoed[0]["text"], "look");
    assert_eq!(echoed[1]["type"], "image");
    assert_eq!(echoed[1]["data"], "aGk=");
}

#[test]
fn the_owner_sees_an_agent_burst_with_prose_between_reports() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let session = record(dir.path(), &cwd, "mock/m", 0, &[]);
    let burst = format!(
        "<agent name=\"alpha\" session=\"{}\" state=\"completed\">\nfirst body\n</agent>\
         \n\nwords between\n\n<agent name=\"beta\" session=\"{}\" state=\"completed\">\nsecond \
         body\n</agent>",
        "01ARZ3NDEKTSV4RRFFQ69G5FAV", "01ARZ3NDEKTSV4RRFFQ69G5FAW"
    );
    let h = serve(vec![text_turn("reply")], dir.path(), dir.path());
    let params = serde_json::json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    h.client.request("session/resume", params).unwrap();

    let params = serde_json::json!({
        "sessionId": session,
        "prompt": [{"type": "text", "text": burst}],
    });
    let response = h.client.request("session/prompt", params).unwrap();
    assert_eq!(response["stopReason"], "end_turn");

    let echoed: Vec<String> = drain(&h.inbox)
        .iter()
        .filter(|p| p["update"]["sessionUpdate"] == "user_message_chunk")
        .filter_map(|p| p["update"]["content"]["text"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(echoed.len(), 1, "{echoed:?}");
    assert_eq!(echoed[0], burst);
    assert_eq!(
        kage_core::agent_report::AgentReport::all_in(&echoed[0]).len(),
        2
    );
}

#[test]
fn a_cancel_from_the_second_client_ends_the_owners_run() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let path = dir.path().display().to_string();
    let session = record(dir.path(), &cwd, "mock/m", 0, &[]);
    let h = serve(
        vec![
            tool_turn("call_1", "ls", serde_json::json!({ "path": path })),
            text_turn("done"),
        ],
        dir.path(),
        dir.path(),
    );
    let c2 = h.connect();
    attach_both(&h, &c2, &session, &cwd);
    let prompt_end = prompt_async(&h.client, &session, "go");

    let (_ask, _) = until_ask(&h.inbox, &mut Vec::new());
    c2.client
        .notify("session/cancel", serde_json::json!({"sessionId": session}))
        .unwrap();

    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "cancelled");
}

#[test]
fn a_new_session_is_recorded_in_the_host_sessions_directory() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(
        vec![text_turn("hi"), text_turn("title")],
        dir.path(),
        dir.path(),
    );
    let params = serde_json::json!({"cwd": dir.path(), "mcpServers": []});
    let created = h.client.request("session/new", params).unwrap();
    let session = created["sessionId"].as_str().unwrap().to_owned();
    assert_eq!(prompt(&h.client, &session, "hi")["stopReason"], "end_turn");
    let file =
        kage_session::layout::project_dir(dir.path(), dir.path(), crate::paths::session_grouping())
            .join(format!("{session}.jsonl"));
    until(|| file.is_file());
}

#[test]
fn a_no_record_session_is_not_written_to_disk() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(
        vec![text_turn("hi"), text_turn("title")],
        dir.path(),
        dir.path(),
    );
    let params = serde_json::json!({
        "cwd": dir.path(),
        "mcpServers": [],
        "_meta": { "kage": { "noRecord": true } },
    });
    let created = h.client.request("session/new", params).unwrap();
    let session = created["sessionId"].as_str().unwrap().to_owned();
    assert_eq!(prompt(&h.client, &session, "hi")["stopReason"], "end_turn");
    let file =
        kage_session::layout::project_dir(dir.path(), dir.path(), crate::paths::session_grouping())
            .join(format!("{session}.jsonl"));
    assert!(
        !file.exists(),
        "a no-record session wrote {}",
        file.display()
    );
}

#[test]
fn the_meta_no_record_flag_reaches_the_settings() {
    let meta = NewSessionMeta {
        kage: Some(NewSessionKage {
            no_record: true,
            ..NewSessionKage::default()
        }),
    };
    assert!(SessionSettings::of(Some(&meta), false).unwrap().no_record);
    assert!(!SessionSettings::of(None, false).unwrap().no_record);
}

#[test]
fn two_connections_prompt_their_own_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(
        vec![text_turn("one"), text_turn("two")],
        dir.path(),
        dir.path(),
    );
    let c2 = h.connect();
    let params = serde_json::json!({"cwd": dir.path(), "mcpServers": []});
    let mine = h.client.request("session/new", params.clone()).unwrap();
    let theirs = c2.client.request("session/new", params).unwrap();
    let mine = mine["sessionId"].as_str().unwrap().to_owned();
    let theirs = theirs["sessionId"].as_str().unwrap().to_owned();
    assert_ne!(mine, theirs);

    assert_eq!(prompt(&h.client, &mine, "hi")["stopReason"], "end_turn");
    assert_eq!(prompt(&c2.client, &theirs, "hi")["stopReason"], "end_turn");
    assert_eq!(chunk_texts(&drain(&h.inbox)), ["one"]);
    assert_eq!(chunk_texts(&drain(&c2.inbox)), ["two"]);
}

#[test]
fn a_second_connection_attaches_to_an_open_session() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let session = record(dir.path(), &cwd, "mock/m", 0, &[]);
    let h = serve(vec![text_turn("attached reply")], dir.path(), dir.path());
    let c2 = h.connect();

    let params = serde_json::json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    h.client.request("session/resume", params.clone()).unwrap();
    let loaded = c2.client.request("session/load", params).unwrap();
    assert_eq!(
        current_values(&loaded),
        ["mock/m", "default", "accept-edits", "off", ""]
    );

    let prompt_end = prompt_async(&h.client, &session, "hello");
    updates_until(&h.inbox, &session, "agent_message_chunk");
    updates_until(&c2.inbox, &session, "agent_message_chunk");
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");

    let hosted = h.host.engine.hosted_sessions();
    assert_eq!(
        hosted
            .iter()
            .filter(|(id, _)| id.to_string() == session)
            .count(),
        1,
        "{hosted:?}"
    );
}

#[test]
fn a_late_connection_hears_the_usage_spent_so_far() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let session = record(dir.path(), &cwd, "mock/m", 0, &[]);
    let h = serve(
        vec![text_turn_with_usage("first", 120), text_turn("title")],
        dir.path(),
        dir.path(),
    );
    let params = serde_json::json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    h.client.request("session/resume", params.clone()).unwrap();
    assert_eq!(prompt(&h.client, &session, "hi")["stopReason"], "end_turn");
    let spent = |update: &serde_json::Value| {
        update["update"]["sessionUpdate"] == "usage_update"
            && update["update"]["_meta"]["kage"]["input"].as_u64() > Some(0)
    };
    let seen = Mutex::new(Vec::new());
    until(|| {
        let mut seen = seen.lock().unwrap();
        seen.extend(drain(&h.inbox));
        seen.iter().any(spent)
    });
    let seen = seen.into_inner().unwrap();
    let after_turn = &seen.iter().rfind(|update| spent(update)).unwrap()["update"];

    let c2 = h.connect();
    c2.client.request("session/load", params).unwrap();
    let heard = updates_until(&c2.inbox, &session, "usage_update");
    let heard = &heard.last().unwrap()["update"];
    assert_eq!(heard["_meta"], after_turn["_meta"]);
    assert_eq!(heard["used"], after_turn["used"]);
}

#[test]
fn a_no_record_load_leaves_the_recording_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let session = record(dir.path(), &cwd, "mock/m", 0, &[]);
    let file = dir.path().join(format!("{session}.jsonl"));
    let before = std::fs::read(&file).unwrap();
    let h = serve(vec![text_turn("hi")], dir.path(), dir.path());
    let params = serde_json::json!({
        "sessionId": session,
        "cwd": cwd,
        "mcpServers": [],
        "_meta": { "kage": { "noRecord": true } },
    });
    h.client.request("session/load", params).unwrap();
    assert_eq!(prompt(&h.client, &session, "hi")["stopReason"], "end_turn");
    assert_eq!(
        std::fs::read(&file).unwrap(),
        before,
        "a no-record load appended to the recording"
    );
}

#[test]
fn a_no_record_load_refuses_a_session_that_is_already_open() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let session = record(dir.path(), &cwd, "mock/m", 0, &[]);
    let h = serve(vec![text_turn("opened")], dir.path(), dir.path());
    let c2 = h.connect();

    let params = serde_json::json!({
        "sessionId": session.clone(),
        "cwd": cwd.clone(),
        "mcpServers": [],
    });
    h.client.request("session/resume", params).unwrap();
    let params = serde_json::json!({
        "sessionId": session,
        "cwd": cwd,
        "mcpServers": [],
        "_meta": { "kage": { "noRecord": true } },
    });
    let error = c2.client.request("session/load", params).unwrap_err();
    assert_eq!(error.code, -32602);
    assert!(error.message.contains("already open"), "{}", error.message);
}

#[test]
fn an_unrecorded_session_takes_unrecorded_loads_and_refuses_recorded_ones() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let session = record(dir.path(), &cwd, "mock/m", 0, &[]);
    let h = serve(vec![text_turn("opened")], dir.path(), dir.path());
    let c2 = h.connect();
    let unrecorded = serde_json::json!({
        "sessionId": session.clone(),
        "cwd": cwd.clone(),
        "mcpServers": [],
        "_meta": { "kage": { "noRecord": true } },
    });
    h.client
        .request("session/load", unrecorded.clone())
        .unwrap();
    c2.client.request("session/load", unrecorded).unwrap();
    let hosted = h.host.engine.hosted_sessions();
    assert_eq!(
        hosted
            .iter()
            .filter(|(id, _)| id.to_string() == session)
            .count(),
        1,
        "{hosted:?}"
    );

    let recorded = serde_json::json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    let error = h
        .connect()
        .client
        .request("session/load", recorded)
        .unwrap_err();
    assert_eq!(error.code, -32602);
    assert!(
        error.message.contains("without recording"),
        "{}",
        error.message
    );
}

#[test]
fn a_no_record_load_refuses_a_session_another_kage_records() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let session = record(dir.path(), &cwd, "mock/m", 0, &[]);
    let file = dir.path().join(format!("{session}.jsonl"));
    let _other = kage_session::SessionWriter::open(&file).unwrap();
    let h = serve(vec![text_turn("hi")], dir.path(), dir.path());
    let params = serde_json::json!({
        "sessionId": session,
        "cwd": cwd,
        "mcpServers": [],
        "_meta": { "kage": { "noRecord": true } },
    });
    let error = h.client.request("session/load", params).unwrap_err();
    assert!(error.message.contains("locked"), "{}", error.message);
    let hosted = h.host.engine.hosted_sessions();
    assert!(
        hosted.iter().all(|(id, _)| id.to_string() != session),
        "{hosted:?}"
    );
}

#[test]
fn a_connection_that_ends_leaves_its_run_running() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let path = dir.path().display().to_string();
    let session = record(dir.path(), &cwd, "mock/m", 0, &[]);
    let h = serve(
        vec![
            tool_turn("call_1", "ls", serde_json::json!({ "path": path })),
            text_turn("done"),
        ],
        dir.path(),
        dir.path(),
    );
    let c2 = h.connect();
    let params = serde_json::json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    h.client.request("session/resume", params.clone()).unwrap();
    c2.client.request("session/load", params).unwrap();
    let prompt_end = prompt_async(&h.client, &session, "go");

    let mut updates = Vec::new();
    let (_, params) = until_ask(&h.inbox, &mut updates);
    assert_eq!(params["sessionId"], session);
    let (ask_2, _) = until_ask(&c2.inbox, &mut Vec::new());

    let Harness { client, inbox, .. } = h;
    drop(client);
    drop(inbox);

    // The run outlives its client: the bystander answers the still open
    // ask and sees the rest of the turn.
    allow(&c2.client, &ask_2);
    let seen = updates_until(&c2.inbox, &session, "agent_message_chunk");
    assert_eq!(chunk_texts(&seen).last().unwrap(), "done");
    // The prompt's client is gone, so its request fails even though the
    // run it started completed.
    let response = prompt_end.recv_timeout(WAIT).unwrap();
    assert!(response.is_err(), "{response:?}");
}

/// A provider whose first stream parks on a channel between `head` and
/// `tail`, so a test can attach a second connection while the turn is
/// still streaming. Every later stream takes one script from `rest`,
/// and every request is recorded.
struct Paused {
    metadata: kage_provider::ProviderMetadata,
    requests: Mutex<Vec<kage_provider::StreamRequest>>,
    head: Script,
    tail: Script,
    rest: Mutex<Vec<Script>>,
    gate: Mutex<Option<mpsc::Receiver<()>>>,
    parked: Arc<AtomicBool>,
}

impl std::fmt::Debug for Paused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Paused").finish_non_exhaustive()
    }
}

impl Paused {
    fn new(head: Script, tail: Script, rest: Vec<Script>, gate: mpsc::Receiver<()>) -> Self {
        Self {
            metadata: kage_provider::ProviderMetadata {
                id: "mock".into(),
                display_name: "Mock".into(),
                supports_caching: false,
                supports_thinking: true,
                supports_tool_use: true,
            },
            requests: Mutex::new(Vec::new()),
            head,
            tail,
            rest: Mutex::new(rest),
            gate: Mutex::new(Some(gate)),
            parked: Arc::default(),
        }
    }

    /// Whether the first stream is waiting on the gate.
    fn is_parked(&self) -> bool {
        self.parked.load(Ordering::SeqCst)
    }
}

impl kage_provider::Provider for Paused {
    fn metadata(&self) -> &kage_provider::ProviderMetadata {
        &self.metadata
    }

    fn stream(
        &self,
        req: kage_provider::StreamRequest,
        _cancel: &kage_core::CancelFlag,
    ) -> Result<kage_provider::EventStream, ProviderError> {
        lock(&self.requests).push(req);
        let first = lock(&self.requests).len() == 1;
        let (head, tail, gate) = if first {
            (
                self.head.clone(),
                self.tail.clone(),
                lock(&self.gate).take(),
            )
        } else {
            let mut rest = lock(&self.rest);
            let script = if rest.is_empty() {
                Vec::new()
            } else {
                rest.remove(0)
            };
            (Vec::new(), script, None)
        };
        Ok(Box::new(PausedStream {
            head: head.into_iter(),
            tail: tail.into_iter(),
            gate,
            parked: Arc::clone(&self.parked),
        }))
    }

    fn models(&self) -> Vec<kage_provider::ProviderModel> {
        ["m", "other"]
            .map(|id| kage_provider::ProviderModel {
                id: id.into(),
                name: format!("Mock {id}"),
                input: Modalities::default(),
                ..kage_provider::ProviderModel::default()
            })
            .into()
    }
}

/// The stream that parks between its head and its tail.
struct PausedStream {
    head: std::vec::IntoIter<Result<ProviderEvent, ProviderError>>,
    tail: std::vec::IntoIter<Result<ProviderEvent, ProviderError>>,
    gate: Option<mpsc::Receiver<()>>,
    parked: Arc<AtomicBool>,
}

impl Iterator for PausedStream {
    type Item = Result<ProviderEvent, ProviderError>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(event) = self.head.next() {
            return Some(event);
        }
        if let Some(gate) = self.gate.take() {
            self.parked.store(true, Ordering::SeqCst);
            let _ = gate.recv();
        }
        self.tail.next()
    }
}

/// The client side of a served `kage rpc` on a [`Paused`] provider,
/// with the standing session recorded in `sessions` under its own id,
/// so a second connection can load it. `release` lets the parked
/// stream finish its `tail`.
struct PausedHarness {
    host: Arc<Host>,
    client: Peer,
    inbox: mpsc::Receiver<Inbound>,
    paused: Arc<Paused>,
    release: mpsc::Sender<()>,
    id: SessionId,
    session: String,
    /// The `session/load` and `session/resume` params for the standing
    /// session, which the harness hosts unrecorded.
    resume: serde_json::Value,
}

/// [`serve`] on a [`Paused`] provider, with the standing session's
/// file holding one recorded user message so loads find it.
fn serve_paused(
    head: Script,
    tail: Script,
    rest: Vec<Script>,
    workdir: &Path,
    sessions: &Path,
) -> PausedHarness {
    let (srv_r, cli_w) = std::io::pipe().unwrap();
    let (cli_r, srv_w) = std::io::pipe().unwrap();
    let id = SessionId::new();
    let cwd = workdir.display().to_string();
    record_as(
        sessions,
        id,
        &cwd,
        "mock/m",
        0,
        &[
            titled("Recorded"),
            message(Role::User, vec![text("hello")], None),
        ],
    );
    let (release, gate) = mpsc::channel();
    let paused = Arc::new(Paused::new(head, tail, rest, gate));
    let host = test_host(
        paused.clone(),
        workdir.to_path_buf(),
        sessions.to_path_buf(),
        false,
        false,
    );
    let standing = Arc::clone(&host);
    let (opened_tx, opened_rx) = mpsc::channel();
    std::thread::spawn(move || {
        standing
            .serve_with(BufReader::new(srv_r), srv_w, move |agent| {
                let (spec, runtime) = (agent.host.spec)(
                    &agent.host.registry(),
                    id,
                    "",
                    "mock/m",
                    BTreeMap::new(),
                    &Environment::inherit(),
                    None,
                )
                .unwrap();
                agent.open(&agent.host.providers(), id.to_string(), spec, runtime);
                agent.session_announced(&id.to_string());
                let _ = opened_tx.send(());
            })
            .unwrap();
    });
    let (client, inbox, _reader) = kage_jsonrpc::connect(BufReader::new(cli_r), cli_w);
    opened_rx.recv_timeout(WAIT).unwrap();
    PausedHarness {
        host,
        client,
        inbox,
        paused,
        release,
        id,
        session: id.to_string(),
        resume: serde_json::json!({
            "sessionId": id.to_string(),
            "cwd": cwd,
            "mcpServers": [],
            "_meta": { "kage": { "noRecord": true } },
        }),
    }
}

#[test]
fn attaching_mid_turn_shows_the_file_then_the_flight_then_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let h = serve_paused(
        vec![
            Ok(ProviderEvent::MessageStart),
            Ok(ProviderEvent::TextDelta {
                delta: "Hel".into(),
            }),
            Ok(ProviderEvent::ToolCallStart {
                id: ToolCallId::new("call_1"),
                name: "ls".into(),
            }),
        ],
        vec![
            Ok(ProviderEvent::ToolCallEnd {
                id: ToolCallId::new("call_1"),
                input: serde_json::json!({ "path": cwd }),
            }),
            Ok(ProviderEvent::MessageEnd {
                stop_reason: CoreStopReason::ToolUse,
                usage: TokenUsage::default(),
            }),
        ],
        vec![text_turn("done"), text_turn("titled")],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    until(|| h.paused.is_parked());

    let c2 = connect(&h.host);
    c2.client.request("session/load", h.resume.clone()).unwrap();
    let updates = updates_until(&c2.inbox, &h.session, "tool_call");
    assert_eq!(
        update_kinds(&updates),
        [
            "user_message_chunk",
            "_kage/run",
            "agent_message_chunk",
            "tool_call"
        ]
    );
    assert_eq!(chunk_texts(&updates), ["Hel"]);
    assert_eq!(updates[3]["update"]["toolCallId"], "call_1");
    assert_eq!(updates[3]["update"]["status"], "pending");

    h.release.send(()).unwrap();
    let mut asked = Vec::new();
    let (ask_1, params) = until_ask(&h.inbox, &mut asked);
    assert_eq!(params["toolCall"]["toolCallId"], "call_1");
    let mut all = updates;
    let (ask_2, _) = until_ask(&c2.inbox, &mut all);
    allow(&h.client, &ask_1);
    let before_cancel = wait_cancel(&c2.inbox, &ask_2);
    let replied = before_cancel
        .iter()
        .any(|p| p["update"]["sessionUpdate"] == "agent_message_chunk");
    all.extend(before_cancel);
    if !replied {
        all.extend(updates_until(&c2.inbox, &h.session, "agent_message_chunk"));
    }
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    all.extend(drain(&c2.inbox));
    assert_eq!(chunk_texts(&all), ["Hel", "done"]);
    let statuses: Vec<&str> = all
        .iter()
        .filter(|p| p["update"]["toolCallId"] == "call_1")
        .filter_map(|p| p["update"]["status"].as_str())
        .collect();
    assert_eq!(statuses, ["pending", "in_progress", "completed"]);
    let announced = all
        .iter()
        .filter(|p| {
            p["update"]["sessionUpdate"] == "tool_call" && p["update"]["toolCallId"] == "call_1"
        })
        .count();
    assert_eq!(announced, 1, "the tool call was announced twice");
}

#[test]
fn a_kage_client_attaching_mid_run_hears_the_run_began() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_paused(
        vec![
            Ok(ProviderEvent::MessageStart),
            Ok(ProviderEvent::TextDelta {
                delta: "Hel".into(),
            }),
        ],
        vec![Ok(ProviderEvent::MessageEnd {
            stop_reason: CoreStopReason::EndTurn,
            usage: TokenUsage::default(),
        })],
        vec![text_turn("titled")],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    until(|| h.paused.is_parked());

    let c2 = connect(&h.host);
    as_kage_client(&c2);
    c2.client.request("session/load", h.resume.clone()).unwrap();
    let updates = updates_until(&c2.inbox, &h.session, "agent_message_chunk");
    assert!(
        updates
            .iter()
            .map(|params| &params["update"])
            .any(|it| it["sessionUpdate"] == "_kage/run" && it["phase"] == "start"),
        "{updates:#?}"
    );
    h.release.send(()).unwrap();
    prompt_end.recv_timeout(WAIT).unwrap().unwrap();
}

#[test]
fn a_client_that_joins_a_run_hears_how_long_it_and_its_command_have_gone() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let session = record(dir.path(), &cwd, "mock/m", 0, &[]);
    let input = serde_json::json!({"command": "while [ ! -e stop ]; do sleep 0.02; done"});
    let h = serve(
        vec![tool_turn("call_1", "shell", input), text_turn("done")],
        dir.path(),
        dir.path(),
    );
    let params = serde_json::json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    h.client.request("session/resume", params.clone()).unwrap();
    let end = prompt_async(&h.client, &session, "go");
    while updates_until(&h.inbox, &session, "tool_call_update")
        .last()
        .is_some_and(|params| params["update"]["status"] != "in_progress")
    {}
    std::thread::sleep(Duration::from_millis(50));

    let late = h.connect();
    late.client.request("session/load", params).unwrap();
    let updates = drain(&late.inbox);
    let updates: Vec<_> = updates.iter().map(|params| &params["update"]).collect();
    let run = updates.iter().find(|it| it["sessionUpdate"] == "_kage/run");
    assert!(
        run.unwrap()["tookMs"].as_u64().unwrap() >= 50,
        "{updates:?}"
    );
    let call = updates.iter().find(|it| it["status"] == "in_progress");
    let call = call.expect("the command runs");
    assert_eq!(call["toolCallId"], "call_1");
    assert!(call["_meta"]["kage"]["durationMs"].as_u64().unwrap() >= 50);

    std::fs::write(dir.path().join("stop"), "").unwrap();
    end.recv_timeout(WAIT).unwrap().unwrap();
}

#[test]
fn an_ask_opened_before_attach_is_re_asked_of_a_late_connection() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let h = serve_paused(
        vec![
            Ok(ProviderEvent::MessageStart),
            Ok(ProviderEvent::ToolCallStart {
                id: ToolCallId::new("call_1"),
                name: "ls".into(),
            }),
        ],
        vec![
            Ok(ProviderEvent::ToolCallEnd {
                id: ToolCallId::new("call_1"),
                input: serde_json::json!({ "path": cwd }),
            }),
            Ok(ProviderEvent::MessageEnd {
                stop_reason: CoreStopReason::ToolUse,
                usage: TokenUsage::default(),
            }),
        ],
        vec![text_turn("done"), text_turn("titled")],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    until(|| h.paused.is_parked());
    h.release.send(()).unwrap();

    let mut asked = Vec::new();
    let (ask_1, params) = until_ask(&h.inbox, &mut asked);
    assert_eq!(params["toolCall"]["toolCallId"], "call_1");

    let c2 = connect(&h.host);
    c2.client.request("session/load", h.resume.clone()).unwrap();
    let mut updates = Vec::new();
    let (ask_2, params) = until_ask(&c2.inbox, &mut updates);
    assert_eq!(
        update_kinds(&updates),
        [
            "user_message_chunk",
            "_kage/run",
            "session_info_update",
            "usage_update"
        ]
    );
    assert_eq!(params["sessionId"], h.session);
    assert_eq!(params["toolCall"]["toolCallId"], "call_1");
    assert_eq!(params["toolCall"]["status"], "pending");

    allow(&c2.client, &ask_2);
    wait_cancel(&h.inbox, &ask_1);
    let seen = updates_until(&c2.inbox, &h.session, "agent_message_chunk");
    assert_eq!(chunk_texts(&seen).last().unwrap(), "done");
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    let request = lock(&h.paused.requests)[1].clone();
    let results: Vec<_> = request
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|c| match c {
            Content::ToolResultBlock { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(results, [ToolCallId::new("call_1")]);
}

#[test]
fn an_ask_whose_last_client_drops_waits_for_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let h = serve_paused(
        vec![
            Ok(ProviderEvent::MessageStart),
            Ok(ProviderEvent::ToolCallStart {
                id: ToolCallId::new("call_1"),
                name: "ls".into(),
            }),
        ],
        vec![
            Ok(ProviderEvent::ToolCallEnd {
                id: ToolCallId::new("call_1"),
                input: serde_json::json!({ "path": cwd }),
            }),
            Ok(ProviderEvent::MessageEnd {
                stop_reason: CoreStopReason::ToolUse,
                usage: TokenUsage::default(),
            }),
        ],
        vec![text_turn("done"), text_turn("titled")],
        dir.path(),
        dir.path(),
    );
    // The prompt gives up on its answer, so its clone of the client
    // goes and dropping the harness's own closes the connection.
    let (done, prompt_end) = mpsc::channel();
    let prompter = h.client.clone();
    let params = serde_json::json!({
        "sessionId": h.session,
        "prompt": [{"type": "text", "text": "go"}],
    });
    std::thread::spawn(move || {
        let _ =
            done.send(prompter.request_timeout("session/prompt", params, Duration::from_secs(2)));
    });
    until(|| h.paused.is_parked());
    h.release.send(()).unwrap();
    until_ask(&h.inbox, &mut Vec::new());

    let PausedHarness {
        host,
        client,
        inbox,
        paused,
        id,
        resume,
        ..
    } = h;
    drop(client);
    drop(inbox);
    until(|| !host.held(id));

    let back = connect(&host);
    back.client.request("session/load", resume).unwrap();
    let (ask, _) = until_ask(&back.inbox, &mut Vec::new());
    allow(&back.client, &ask);
    until(|| lock(&paused.requests).len() >= 2);
    let request = lock(&paused.requests)[1].clone();
    let refused = request
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|c| match c {
            Content::ToolResultBlock {
                call_id, is_error, ..
            } if *call_id == ToolCallId::new("call_1") => Some(*is_error),
            _ => None,
        });
    assert_eq!(refused, Some(false), "the answer of the second client");
    let response = prompt_end.recv_timeout(WAIT).unwrap();
    assert!(response.is_err(), "the dropped client got an answer");
}

#[test]
fn questions_nobody_came_back_to_are_declined() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(
        vec![
            tool_turn("call_q", "ask_user_question", questions_input()),
            text_turn("noted"),
            text_turn("titled"),
        ],
        dir.path(),
        dir.path(),
    );
    // The prompt gives up on its answer, so dropping the harness's
    // own client closes the connection.
    let (done, prompt_end) = mpsc::channel();
    let prompter = h.client.clone();
    let params = serde_json::json!({
        "sessionId": h.session,
        "prompt": [{"type": "text", "text": "set it up"}],
    });
    std::thread::spawn(move || {
        let _ =
            done.send(prompter.request_timeout("session/prompt", params, Duration::from_secs(2)));
    });
    until_ask(&h.inbox, &mut Vec::new());

    let Harness {
        host,
        client,
        inbox,
        mock,
        id,
        ..
    } = h;
    drop(client);
    drop(inbox);
    until(|| !host.held(id));
    host.decline_expired_asks(Duration::ZERO);
    until(|| mock.requests().len() >= 2);
    let sent = mock.requests()[1].messages.clone();
    let declined = sent.iter().flat_map(|m| &m.content).any(|block| {
        matches!(block, Content::ToolResultBlock { output, .. }
            if output.starts_with("The user declined"))
    });
    assert!(declined, "{sent:#?}");
    let response = prompt_end.recv_timeout(WAIT).unwrap();
    assert!(response.is_err(), "the dropped client got an answer");
}

#[test]
fn closing_a_session_with_an_open_ask_denies_it_and_closes_once_idle() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let h = serve_paused(
        vec![
            Ok(ProviderEvent::MessageStart),
            Ok(ProviderEvent::ToolCallStart {
                id: ToolCallId::new("call_1"),
                name: "ls".into(),
            }),
        ],
        vec![
            Ok(ProviderEvent::ToolCallEnd {
                id: ToolCallId::new("call_1"),
                input: serde_json::json!({ "path": cwd }),
            }),
            Ok(ProviderEvent::MessageEnd {
                stop_reason: CoreStopReason::ToolUse,
                usage: TokenUsage::default(),
            }),
        ],
        vec![text_turn("done"), text_turn("titled")],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    until(|| h.paused.is_parked());
    h.release.send(()).unwrap();
    let (ask, _) = until_ask(&h.inbox, &mut Vec::new());

    h.client
        .request("session/close", serde_json::json!({"sessionId": h.session}))
        .unwrap();
    // The deny reaches the engine and the run finishes before the
    // session closes.
    until(|| lock(&h.paused.requests).len() >= 2);
    let request = lock(&h.paused.requests)[1].clone();
    let denied = request
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|c| match c {
            Content::ToolResultBlock {
                call_id, is_error, ..
            } if *call_id == ToolCallId::new("call_1") => Some(*is_error),
            _ => None,
        });
    assert_eq!(denied, Some(true), "the ask was answered with a deny");
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    wait_cancel(&h.inbox, &ask);
    until(|| {
        !h.host
            .engine
            .hosted_sessions()
            .iter()
            .any(|(id, _)| *id == h.id)
    });
}

#[test]
fn closing_a_session_with_an_open_question_answers_with_no_answers() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(
        vec![
            tool_turn("call_q", "ask_user_question", questions_input()),
            text_turn("noted"),
            text_turn("titled"),
        ],
        dir.path(),
        dir.path(),
    );
    let prompt_end = prompt_async(&h.client, &h.session, "set it up");
    let (ask, _) = until_ask(&h.inbox, &mut Vec::new());

    h.client
        .request("session/close", serde_json::json!({"sessionId": h.session}))
        .unwrap();
    wait_cancel(&h.inbox, &ask);
    until(|| h.mock.requests().len() >= 2);
    let sent = h.mock.requests()[1].messages.clone();
    let declined = sent.iter().flat_map(|m| &m.content).any(|block| {
        matches!(block, Content::ToolResultBlock { output, .. }
            if output.starts_with("The user declined"))
    });
    assert!(declined, "{sent:#?}");
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    until(|| {
        !h.host
            .engine
            .hosted_sessions()
            .iter()
            .any(|(id, _)| *id == h.id)
    });
}

#[test]
fn a_late_subagent_client_hears_of_a_running_agent_and_its_ask() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let task = serde_json::json!({"description": "list files", "prompt": "list"});
    let h = serve_paused(
        vec![
            Ok(ProviderEvent::MessageStart),
            Ok(ProviderEvent::ToolCallStart {
                id: ToolCallId::new("call_agent"),
                name: "agent".into(),
            }),
        ],
        vec![
            Ok(ProviderEvent::ToolCallEnd {
                id: ToolCallId::new("call_agent"),
                input: task,
            }),
            Ok(ProviderEvent::MessageEnd {
                stop_reason: CoreStopReason::ToolUse,
                usage: TokenUsage::default(),
            }),
        ],
        vec![
            tool_turn("call_child", "ls", serde_json::json!({ "path": path })),
            text_turn("child done"),
            text_turn("parent done"),
            text_turn("titled"),
        ],
        dir.path(),
        dir.path(),
    );
    initialize(&h.client);
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    until(|| h.paused.is_parked());
    h.release.send(()).unwrap();
    let (root_ask, params) = until_ask(&h.inbox, &mut Vec::new());
    let child = params["sessionId"].clone();
    assert_ne!(child, h.session);
    assert_eq!(params["toolCall"]["toolCallId"], "call_child");

    let c2 = connect(&h.host);
    initialize(&c2.client);
    c2.client.request("session/load", h.resume.clone()).unwrap();
    let updates = updates_until(&c2.inbox, &h.session, "subagent_update");
    let announced = updates.last().unwrap();
    assert_eq!(announced["update"]["subagentSessionId"], child);
    assert_eq!(announced["update"]["name"], "general");
    assert_eq!(announced["update"]["task"], "list files");
    assert_eq!(announced["update"]["capabilities"]["cancel"], true);
    assert_eq!(announced["update"]["state"], "running");
    let root_call = params["toolCall"].clone();
    let (re_asked, params) = until_ask(&c2.inbox, &mut Vec::new());
    assert_eq!(params["sessionId"], child);
    assert_eq!(params["toolCall"]["toolCallId"], "call_child");
    assert_eq!(
        params["toolCall"]["title"], root_call["title"],
        "the late client is asked the way the live one was"
    );

    let refused = c2
        .client
        .request("session/close", serde_json::json!({"sessionId": child}))
        .unwrap_err();
    assert_eq!(refused.code, -32602);

    allow(&c2.client, &re_asked);
    wait_cancel(&h.inbox, &root_ask);
    let notes = until_terminal(&c2.inbox);
    let (_, terminal) = notes.last().unwrap();
    assert_eq!(terminal["update"]["subagentSessionId"], child);
    assert_eq!(terminal["update"]["state"], "completed");
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
}

/// A late client without the `subagents` capability hears of no
/// subagent session; the running agent's ask comes on the client's own
/// session as the agent call's card, as the live bridge sends it.
#[test]
fn a_late_plain_client_is_asked_on_its_own_session() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let task = serde_json::json!({"description": "list files", "prompt": "list"});
    let h = serve_paused(
        vec![
            Ok(ProviderEvent::MessageStart),
            Ok(ProviderEvent::ToolCallStart {
                id: ToolCallId::new("call_agent"),
                name: "agent".into(),
            }),
        ],
        vec![
            Ok(ProviderEvent::ToolCallEnd {
                id: ToolCallId::new("call_agent"),
                input: task,
            }),
            Ok(ProviderEvent::MessageEnd {
                stop_reason: CoreStopReason::ToolUse,
                usage: TokenUsage::default(),
            }),
        ],
        vec![
            tool_turn("call_child", "ls", serde_json::json!({ "path": path })),
            text_turn("child done"),
            text_turn("parent done"),
            text_turn("titled"),
        ],
        dir.path(),
        dir.path(),
    );
    initialize(&h.client);
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    until(|| h.paused.is_parked());
    h.release.send(()).unwrap();
    let (root_ask, _) = until_ask(&h.inbox, &mut Vec::new());

    let c2 = connect(&h.host);
    let params = serde_json::json!({"protocolVersion": PROTOCOL_VERSION, "clientCapabilities": {}});
    c2.client.request("initialize", params).unwrap();
    c2.client.request("session/load", h.resume.clone()).unwrap();
    let mut seen = Vec::new();
    let (re_asked, params) = until_ask(&c2.inbox, &mut seen);
    assert_eq!(params["sessionId"], h.session.as_str());
    assert_eq!(params["toolCall"]["toolCallId"], "call_agent");
    assert_eq!(params["toolCall"]["title"], "general: ls");
    assert!(
        !seen
            .iter()
            .any(|note| note["update"]["sessionUpdate"] == "subagent_update"),
        "{seen:#?}"
    );

    allow(&c2.client, &re_asked);
    wait_cancel(&h.inbox, &root_ask);
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
}

#[test]
fn session_close_releases_only_the_callers_attachment() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_paused(
        vec![Ok(ProviderEvent::MessageStart)],
        vec![
            Ok(ProviderEvent::TextDelta {
                delta: "one".into(),
            }),
            Ok(ProviderEvent::MessageEnd {
                stop_reason: CoreStopReason::EndTurn,
                usage: TokenUsage::default(),
            }),
        ],
        vec![text_turn("one title")],
        dir.path(),
        dir.path(),
    );
    let c2 = connect(&h.host);
    c2.client.request("session/load", h.resume.clone()).unwrap();
    let hosted = || {
        h.host
            .engine
            .hosted_sessions()
            .iter()
            .any(|(id, _)| *id == h.id)
    };
    assert!(hosted());

    let closed = h
        .client
        .request("session/close", serde_json::json!({"sessionId": h.session}))
        .unwrap();
    assert_eq!(closed, serde_json::json!({}));
    assert!(hosted(), "the other connection still holds the session");
    let refused = h
        .client
        .request("session/close", serde_json::json!({"sessionId": h.session}))
        .unwrap_err();
    assert_eq!(refused.code, -32602);
    let stale = drain(&h.inbox);

    let prompt_end = prompt_async(&c2.client, &h.session, "hi");
    until(|| h.paused.is_parked());
    h.release.send(()).unwrap();
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    assert_eq!(chunk_texts(&drain(&c2.inbox)), ["one"]);
    assert!(
        h.inbox.recv_timeout(Duration::from_millis(300)).is_err(),
        "the closed connection still receives updates after {stale:?}"
    );

    c2.client
        .request("session/close", serde_json::json!({"sessionId": h.session}))
        .unwrap();
    until(|| {
        !h.host
            .engine
            .hosted_sessions()
            .iter()
            .any(|(id, _)| *id == h.id)
    });
}

#[test]
fn the_last_detach_of_an_idle_session_closes_it() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_paused(
        vec![Ok(ProviderEvent::MessageStart)],
        vec![
            Ok(ProviderEvent::TextDelta {
                delta: "sure".into(),
            }),
            Ok(ProviderEvent::MessageEnd {
                stop_reason: CoreStopReason::EndTurn,
                usage: TokenUsage::default(),
            }),
        ],
        vec![text_turn("titled")],
        dir.path(),
        dir.path(),
    );
    let hosted = || {
        h.host
            .engine
            .hosted_sessions()
            .iter()
            .any(|(id, _)| *id == h.id)
    };
    assert!(hosted());
    let PausedHarness {
        client,
        inbox,
        host,
        paused,
        release,
        id,
        session,
        resume,
    } = h;
    drop(client);
    drop(inbox);
    until(|| {
        !host
            .engine
            .hosted_sessions()
            .iter()
            .any(|(sid, _)| *sid == id)
    });

    let c2 = connect(&host);
    c2.client.request("session/resume", resume).unwrap();
    let prompt_end = prompt_async(&c2.client, &session, "next");
    until(|| paused.is_parked());
    release.send(()).unwrap();
    let seen = updates_until(&c2.inbox, &session, "agent_message_chunk");
    assert_eq!(chunk_texts(&seen), ["sure"]);
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
}

#[test]
fn an_unattached_working_session_closes_after_its_run_ends() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_paused(
        vec![
            Ok(ProviderEvent::MessageStart),
            Ok(ProviderEvent::TextDelta {
                delta: "Hel".into(),
            }),
        ],
        vec![
            Ok(ProviderEvent::TextDelta { delta: "lo".into() }),
            Ok(ProviderEvent::MessageEnd {
                stop_reason: CoreStopReason::EndTurn,
                usage: TokenUsage::default(),
            }),
        ],
        vec![text_turn("titled"), text_turn("sure")],
        dir.path(),
        dir.path(),
    );
    let _prompt_end = prompt_async(&h.client, &h.session, "go");
    until(|| h.paused.is_parked());

    let PausedHarness {
        client,
        inbox,
        host,
        release,
        id,
        session,
        resume,
        ..
    } = h;
    drop(client);
    drop(inbox);
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        host.engine
            .hosted_sessions()
            .iter()
            .any(|(sid, _)| *sid == id),
        "the working session stays hosted"
    );

    release.send(()).unwrap();
    until(|| {
        !host
            .engine
            .hosted_sessions()
            .iter()
            .any(|(sid, _)| *sid == id)
    });

    let c2 = connect(&host);
    c2.client.request("session/resume", resume).unwrap();
    assert_eq!(
        prompt(&c2.client, &session, "next")["stopReason"],
        "end_turn"
    );
}

#[test]
fn an_agent_session_loads_to_read_and_refuses_prompts() {
    let dir = tempfile::tempdir().unwrap();
    let task = serde_json::json!({"description": "look around", "prompt": "list"});
    let h = serve_agents(
        vec![
            tool_turn("call_agent", "agent", task),
            text_turn("child done"),
            text_turn("parent done"),
        ],
        dir.path(),
        dir.path(),
        default_agents(),
    );
    initialize(&h.client);
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    let updates = drain(&h.inbox);
    let child = updates
        .iter()
        .find(|p| p["update"]["sessionUpdate"] == "subagent_update")
        .and_then(|p| p["update"]["subagentSessionId"].as_str())
        .expect("child announced")
        .to_owned();

    let cwd = dir.path().display().to_string();
    let params = serde_json::json!({"sessionId": child, "cwd": cwd, "mcpServers": []});
    let loaded = h.client.request("session/load", params).unwrap();
    assert!(
        loaded["configOptions"].as_array().is_none_or(Vec::is_empty),
        "{loaded}"
    );
    let shown = updates_until(&h.inbox, &child, "agent_message_chunk");
    assert!(
        shown
            .iter()
            .any(|p| p["update"]["content"]["text"] == "child done"),
        "{shown:#?}"
    );
    let calls = h.mock.call_count();

    for delivery in [None, Some("steer"), Some("queue")] {
        let refused = prompt_async_with(&h.client, &child, "more", delivery)
            .recv_timeout(WAIT)
            .unwrap()
            .unwrap_err();
        assert_eq!(refused.code, -32602);
        assert!(refused.to_string().contains("read-only"), "{refused}");
    }
    assert_eq!(h.mock.call_count(), calls, "nothing ran");
    let hosted: Vec<String> = h
        .host
        .engine
        .hosted_sessions()
        .into_iter()
        .map(|(id, _)| id.to_string())
        .collect();
    assert!(!hosted.contains(&child), "{hosted:?}");
}

#[test]
fn a_session_another_kage_records_loads_to_read_and_follows_it() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let session = record(
        dir.path(),
        &cwd,
        "mock/m",
        1,
        &[
            message(Role::User, vec![text("first")], None),
            message(Role::Assistant, vec![text("first reply")], None),
        ],
    );
    let mut other = SessionWriter::open(dir.path().join(format!("{session}.jsonl"))).unwrap();
    let h = serve(vec![text_turn("never")], dir.path(), dir.path());
    initialize(&h.client);

    let params = serde_json::json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    let loaded = h.client.request("session/load", params).unwrap();
    let model = loaded["configOptions"]
        .as_array()
        .and_then(|options| options.iter().find(|option| option["id"] == "model"))
        .unwrap_or_else(|| panic!("the recorded settings show: {loaded}"));
    assert_eq!(model["currentValue"], "mock/m");
    let shown = updates_until(&h.inbox, &session, "usage_update");
    assert_eq!(
        shown.last().unwrap()["update"]["size"],
        WINDOW,
        "{shown:#?}"
    );
    assert!(
        shown
            .iter()
            .any(|p| p["update"]["content"]["text"] == "first reply"),
        "{shown:#?}"
    );
    assert!(
        shown
            .iter()
            .any(|p| p["update"]["kind"] == READ_ONLY_NOTICE_KIND),
        "{shown:#?}"
    );
    let refused = prompt_async(&h.client, &session, "more")
        .recv_timeout(WAIT)
        .unwrap()
        .unwrap_err();
    assert!(refused.to_string().contains("read-only"), "{refused}");
    let params =
        serde_json::json!({"sessionId": session, "configId": "model", "value": "mock/other"});
    let refused = h
        .client
        .request("session/set_config_option", params)
        .unwrap_err();
    assert!(refused.to_string().contains("read-only"), "{refused}");

    other
        .append(&message(Role::User, vec![text("second")], None))
        .unwrap();
    other
        .append(&message(Role::Assistant, vec![text("second reply")], None))
        .unwrap();
    let followed = updates_until(&h.inbox, &session, "agent_message_chunk");
    let texts: Vec<_> = followed
        .iter()
        .filter_map(|p| p["update"]["content"]["text"].as_str())
        .collect();
    assert_eq!(texts, ["second", "second reply"], "{followed:#?}");

    other
        .append(&SessionEntry::ModelChange(kage_session::ModelChange {
            id: EntryId::new(),
            ts: chrono::Utc::now(),
            model: "mock/other".to_owned(),
        }))
        .unwrap();
    let changed = updates_until(&h.inbox, &session, "config_option_update");
    let options = &changed.last().unwrap()["update"]["configOptions"];
    let model = options
        .as_array()
        .and_then(|options| options.iter().find(|option| option["id"] == "model"))
        .unwrap_or_else(|| panic!("the new model shows: {changed:#?}"));
    assert_eq!(model["currentValue"], "mock/other");

    drop(other);
    let released = updates_until(&h.inbox, &session, "_kage/notice");
    assert_eq!(
        released.last().unwrap()["update"]["kind"],
        RELEASED_NOTICE_KIND
    );
    assert_eq!(h.mock.call_count(), 0, "nothing ran");
}

#[test]
fn a_read_only_view_stops_when_the_other_kage_rewrites_what_it_showed() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let first = message(Role::User, vec![text("first")], None);
    let SessionEntry::Message(MessageEntry { id: first_id, .. }) = &first else {
        unreachable!("message makes a message entry");
    };
    let first_id = *first_id;
    let session = record(
        dir.path(),
        &cwd,
        "mock/m",
        1,
        &[
            first,
            message(Role::Assistant, vec![text("first reply")], None),
        ],
    );
    let mut other = SessionWriter::open(dir.path().join(format!("{session}.jsonl"))).unwrap();
    let h = serve(vec![text_turn("never")], dir.path(), dir.path());
    initialize(&h.client);
    let params = serde_json::json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    h.client.request("session/load", params).unwrap();
    updates_until(&h.inbox, &session, "_kage/notice");

    other
        .append(&SessionEntry::Branch(kage_session::BranchEntry {
            id: EntryId::new(),
            ts: chrono::Utc::now(),
            at: first_id,
        }))
        .unwrap();
    other
        .append(&message(Role::Assistant, vec![text("another reply")], None))
        .unwrap();
    let ended = updates_until(&h.inbox, &session, "_kage/notice");
    let notice = &ended.last().unwrap()["update"];
    assert!(
        notice["text"].as_str().unwrap().contains("rewrote"),
        "{ended:#?}"
    );
    assert!(
        ended
            .iter()
            .all(|p| p["update"]["content"]["text"] != "another reply"),
        "the rewritten turn is not shown as if it followed: {ended:#?}"
    );
}

#[test]
fn loading_a_session_rebuilds_its_agents_at_every_depth() {
    let dir = tempfile::tempdir().unwrap();
    let task = |prompt: &str| serde_json::json!({"description": prompt, "prompt": prompt});
    let h = serve_agents(
        vec![
            tool_turn("call_outer", "agent", task("outer")),
            tool_turn("call_inner", "agent", task("inner")),
            text_turn("inner done"),
            text_turn("outer done"),
            text_turn("parent done"),
        ],
        dir.path(),
        dir.path(),
        AgentSetup {
            max_depth: 2,
            ..default_agents()
        },
    );
    initialize(&h.client);
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    drain(&h.inbox);
    h.client
        .request("session/close", serde_json::json!({"sessionId": h.session}))
        .unwrap();

    let cwd = dir.path().display().to_string();
    let params = serde_json::json!({"sessionId": h.session, "cwd": cwd, "mcpServers": []});
    h.client.request("session/load", params).unwrap();
    let updates: Vec<serde_json::Value> = drain(&h.inbox)
        .into_iter()
        .filter(|p| p["update"]["sessionUpdate"] == "subagent_update")
        .collect();
    let outer = updates
        .iter()
        .find(|p| p["update"]["toolCallId"] == "call_outer")
        .expect("the outer agent comes back");
    assert_eq!(outer["sessionId"], h.session);
    assert_eq!(outer["update"]["state"], "completed");
    assert_eq!(outer["update"]["name"], "general");
    assert_eq!(outer["update"]["task"], "outer");
    let outer_id = outer["update"]["subagentSessionId"].clone();
    let inner = updates
        .iter()
        .find(|p| p["update"]["toolCallId"] == "call_inner")
        .expect("the inner agent comes back from the outer one's file");
    assert_eq!(inner["sessionId"], outer_id, "announced on its parent");
    assert_eq!(inner["update"]["state"], "completed");
}

#[test]
fn loading_a_compacted_session_still_lists_its_agents() {
    let dir = tempfile::tempdir().unwrap();
    let task = serde_json::json!({"description": "look around", "prompt": "list"});
    let h = serve_agents(
        vec![
            tool_turn("call_agent", "agent", task),
            text_turn("child done"),
            text_turn("parent done"),
        ],
        dir.path(),
        dir.path(),
        default_agents(),
    );
    initialize(&h.client);
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    drain(&h.inbox);
    h.client
        .request("session/close", serde_json::json!({"sessionId": h.session}))
        .unwrap();

    // A compaction that summarizes the whole run, agent call included.
    let path = kage_session::find_by_prefix(dir.path(), &h.session)
        .unwrap()
        .unwrap();
    let summarized = kage_session::replay(&path).unwrap().history.len();
    // The close reply races the engine dropping the session's writer,
    // so wait the window out the way the hosted load path does.
    let mut writer = {
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            match SessionWriter::open(&path) {
                Ok(writer) => break writer,
                Err(SessionError::Locked { .. }) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the closed session's file stays locked"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("{err}"),
            }
        }
    };
    writer
        .append(&SessionEntry::Compaction(kage_session::Compaction {
            id: EntryId::new(),
            ts: chrono::Utc::now(),
            kept: 0,
            summarized,
            summary: "the agent looked around".into(),
            before: None,
        }))
        .unwrap();
    drop(writer);

    let cwd = dir.path().display().to_string();
    let params = serde_json::json!({"sessionId": h.session, "cwd": cwd, "mcpServers": []});
    h.client.request("session/load", params).unwrap();
    let updates = drain(&h.inbox);
    let agent = updates
        .iter()
        .find(|p| p["update"]["sessionUpdate"] == "subagent_update")
        .unwrap_or_else(|| panic!("the compacted agent comes back: {updates:#?}"));
    assert_eq!(agent["update"]["toolCallId"], "call_agent");
    assert_eq!(agent["update"]["state"], "completed");
}

/// A restart shows the compaction card with the token counts the file
/// recorded: the restore emits the `_kage/compaction` update carrying
/// the `before` the loop stored and the `after` replay read from the
/// next turn's usage, and the summarized turns stay visible around it.
#[test]
fn restoring_a_compacted_session_emits_the_card_with_its_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_agents(
        vec![text_turn_with_usage("early reply", 500)],
        dir.path(),
        dir.path(),
        default_agents(),
    );
    initialize(&h.client);
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    drain(&h.inbox);
    h.client
        .request("session/close", serde_json::json!({"sessionId": h.session}))
        .unwrap();

    let path = kage_session::find_by_prefix(dir.path(), &h.session)
        .unwrap()
        .unwrap();
    let summarized = kage_session::replay(&path).unwrap().history.len();
    let mut writer = {
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            match SessionWriter::open(&path) {
                Ok(writer) => break writer,
                Err(SessionError::Locked { .. }) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the closed session's file stays locked"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("{err}"),
            }
        }
    };
    writer
        .append(&SessionEntry::Compaction(kage_session::Compaction {
            id: EntryId::new(),
            ts: chrono::Utc::now(),
            kept: 0,
            summarized,
            summary: "the handoff".into(),
            before: Some(900),
        }))
        .unwrap();
    // The post-compaction turn whose fill pairs with `before`.
    writer
        .append(&SessionEntry::Message(kage_session::MessageEntry {
            id: EntryId::new(),
            ts: chrono::Utc::now(),
            message: std::sync::Arc::new(kage_core::Message::new(
                kage_core::Role::Assistant,
                vec![kage_core::Content::Text {
                    text: "after the cut".into(),
                }],
                None,
            )),
            usage: Some(kage_core::TokenUsage {
                input: 42_000,
                output: 100,
                ..kage_core::TokenUsage::default()
            }),
        }))
        .unwrap();
    drop(writer);

    let cwd = dir.path().display().to_string();
    let params = serde_json::json!({"sessionId": h.session, "cwd": cwd, "mcpServers": []});
    h.client.request("session/load", params).unwrap();
    let updates = drain(&h.inbox);
    let card = updates
        .iter()
        .find(|p| p["update"]["sessionUpdate"] == "_kage/compaction")
        .unwrap_or_else(|| panic!("the compaction card is restored: {updates:#?}"));
    assert_eq!(card["update"]["phase"], "complete");
    assert_eq!(card["update"]["before"], 900);
    assert_eq!(
        card["update"]["after"], 42_100,
        "the first usage after the cut"
    );
    assert_eq!(card["update"]["summary"], "the handoff");
    let prompts = updates
        .iter()
        .filter(|p| p["update"]["sessionUpdate"] == "user_message_chunk")
        .count();
    assert!(
        prompts >= 1,
        "the pre-compaction turns stay visible on a restore: {updates:#?}"
    );
}

#[test]
fn a_client_attaching_mid_swarm_hears_each_members_place() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let h = serve_agents(
        vec![
            tool_turn("call_s", "swarm", swarm_input(&["a", "b"])),
            tool_turn("call_a", "ls", serde_json::json!({ "path": path })),
            text_turn("a done"),
            text_turn("b done"),
            text_turn("parent done"),
        ],
        dir.path(),
        dir.path(),
        AgentSetup {
            max_running: 1,
            ..default_agents()
        },
    );
    initialize(&h.client);
    let prompt_end = prompt_async(&h.client, &h.session, "go");
    let (ask, _) = until_ask(&h.inbox, &mut Vec::new());

    let c2 = connect(&h.host);
    initialize(&c2.client);
    let cwd = dir.path().display().to_string();
    let params = serde_json::json!({"sessionId": h.session, "cwd": cwd, "mcpServers": []});
    c2.client.request("session/load", params).unwrap();
    let mut seeds = updates_until(&c2.inbox, &h.session, "subagent_update");
    seeds.extend(drain(&c2.inbox));
    let items: Vec<(serde_json::Value, serde_json::Value)> = seeds
        .iter()
        .filter(|p| p["update"]["sessionUpdate"] == "subagent_update")
        .map(|p| {
            (
                p["update"]["swarm"]["item"].clone(),
                p["update"]["swarm"]["index"].clone(),
            )
        })
        .collect();
    assert!(items.contains(&("a".into(), 0.into())), "{seeds:#?}");
    assert!(items.contains(&("b".into(), 1.into())), "{seeds:#?}");

    allow(&h.client, &ask);
    let response = prompt_end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
}

#[test]
fn the_model_catalog_lists_each_provider_with_its_models() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    let catalog = h
        .client
        .request("_kage/models/list", serde_json::json!({}))
        .unwrap();
    let mock = catalog["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "mock")
        .expect("the mock provider");
    assert_eq!(mock["name"], "Mock");
    let ids: Vec<_> = mock["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["mock/m", "mock/other"]);
    assert_eq!(mock["models"][0]["name"], "Mock m");
}

/// A provider under a catalog id that declares no models, so the
/// catalog drives what its picker lists.
#[derive(Debug)]
struct CatalogDriven {
    meta: kage_provider::ProviderMetadata,
}

impl CatalogDriven {
    fn of(id: &str, display_name: &str) -> Self {
        Self {
            meta: kage_provider::ProviderMetadata {
                id: id.into(),
                display_name: display_name.into(),
                supports_caching: false,
                supports_thinking: false,
                supports_tool_use: true,
            },
        }
    }
}

impl kage_provider::Provider for CatalogDriven {
    fn metadata(&self) -> &kage_provider::ProviderMetadata {
        &self.meta
    }

    fn stream(
        &self,
        _req: kage_provider::StreamRequest,
        _cancel: &kage_core::CancelFlag,
    ) -> Result<kage_provider::EventStream, ProviderError> {
        Err(ProviderError::Auth("not used".into()))
    }
}

#[test]
fn a_provider_outside_the_catalog_with_no_declared_models_is_left_out() {
    let registry = ProviderRegistry::new().with(Arc::new(MockProvider::replaying(vec![])));
    let catalog = models::catalog(&registry);
    assert!(
        !catalog.iter().any(|p| p.id == "mock"),
        "mock declares no models and has no catalog entry"
    );
}

#[test]
fn a_catalog_provider_without_declared_models_lists_catalog_entries() {
    let registry =
        ProviderRegistry::new().with(Arc::new(CatalogDriven::of("anthropic", "Anthropic Direct")));
    let catalog = models::catalog(&registry);
    assert_eq!(catalog.len(), 1);
    let provider = &catalog[0];
    assert_eq!(provider.id, "anthropic");
    assert_eq!(provider.name, "Anthropic", "the catalog names the provider");
    let entry = provider
        .models
        .iter()
        .find(|m| m.id == "anthropic/claude-fable-5")
        .expect("the catalog's claude-fable-5");
    assert_eq!(entry.name, "Claude Fable 5");
    assert_eq!(entry.context, Some(1_000_000));
    assert_eq!(entry.input_cost, Some(10.0));
    assert!(
        entry.released.is_some(),
        "catalog entries carry release dates"
    );
}

/// Serves the main session from `main` and its agents from `agents`,
/// told apart by the `agent` tool only the main session has. A request
/// without tools, such as the title, gets a fixed answer.
#[derive(Debug)]
struct Routed {
    main: Listed,
    agents: Arc<dyn kage_provider::Provider>,
}

impl kage_provider::Provider for Routed {
    fn metadata(&self) -> &kage_provider::ProviderMetadata {
        self.main.metadata()
    }

    fn stream(
        &self,
        req: kage_provider::StreamRequest,
        cancel: &kage_core::CancelFlag,
    ) -> Result<kage_provider::EventStream, ProviderError> {
        if req.tools.is_empty() {
            Ok(Box::new(text_turn("title").into_iter()))
        } else if req.tools.iter().any(|tool| tool.name == "agent") {
            self.main.stream(req, cancel)
        } else {
            self.agents.stream(req, cancel)
        }
    }

    fn models(&self) -> Vec<kage_provider::ProviderModel> {
        self.main.models()
    }
}

/// Holds the agents provider's stream until the gate fires, so a test
/// decides when a background agent completes.
#[derive(Debug)]
struct Gated {
    inner: MockProvider,
    gate: Mutex<mpsc::Receiver<()>>,
}

impl kage_provider::Provider for Gated {
    fn metadata(&self) -> &kage_provider::ProviderMetadata {
        self.inner.metadata()
    }

    fn stream(
        &self,
        req: kage_provider::StreamRequest,
        cancel: &kage_core::CancelFlag,
    ) -> Result<kage_provider::EventStream, ProviderError> {
        let _ = self.gate.lock().unwrap().recv();
        self.inner.stream(req, cancel)
    }
}

#[test]
fn a_prompt_returns_while_its_background_agent_still_runs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let task =
        serde_json::json!({"description": "list files", "prompt": "list", "background": true});
    let main = MockProvider::sequence(vec![
        tool_turn("call_agent", "agent", task),
        text_turn("the agent is on it"),
        text_turn("the agent listed the files"),
    ]);
    let agents = MockProvider::sequence(vec![
        tool_turn("call_child", "ls", serde_json::json!({ "path": path })),
        text_turn("child done"),
    ]);
    let routed = Routed {
        main: Listed::of(main.clone()),
        agents: Arc::new(agents),
    };
    let h = serve_on(
        Arc::new(routed),
        main.clone(),
        dir.path(),
        dir.path(),
        false,
        default_agents(),
        false,
    );
    initialize(&h.client);
    let first = prompt_async(&h.client, &h.session, "go");
    let response = first.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");

    let mut updates = Vec::new();
    let (ask, _) = until_ask(&h.inbox, &mut updates);
    assert!(!updates.iter().any(is_terminal), "{updates:#?}");
    allow(&h.client, &ask);
    let notes = until_terminal(&h.inbox);
    let (_, terminal) = notes.last().unwrap();
    assert_eq!(terminal["sessionId"], h.session);
    assert_eq!(terminal["update"]["state"], "completed");

    let second = prompt_async(&h.client, &h.session, "anything new?");
    let response = second.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    let read = main.requests()[2].messages.iter().any(|message| {
        message.content.iter().any(|block| {
            matches!(block, kage_core::Content::Text { text }
                if text.starts_with("<agent name=\"general\"") && text.contains("child done"))
        })
    });
    assert!(read, "{:#?}", main.requests()[2].messages);
}

#[test]
fn a_background_agent_and_its_ask_survive_the_parent_run_ending() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let task =
        serde_json::json!({"description": "list files", "prompt": "list", "background": true});
    let main = MockProvider::sequence(vec![
        tool_turn("call_agent", "agent", task),
        text_turn("the agent is on it"),
    ]);
    let agents = MockProvider::sequence(vec![
        tool_turn("call_child", "ls", serde_json::json!({ "path": path })),
        text_turn("child done"),
        text_turn("titled twice"),
    ]);
    let routed = Routed {
        main: Listed::of(main.clone()),
        agents: Arc::new(agents),
    };
    let h = serve_on(
        Arc::new(routed),
        main.clone(),
        dir.path(),
        dir.path(),
        false,
        default_agents(),
        true,
    );
    initialize(&h.client);
    let resume = serde_json::json!({"sessionId": h.session, "cwd": path, "mcpServers": []});
    let response = prompt_async(&h.client, &h.session, "go")
        .recv_timeout(WAIT)
        .unwrap()
        .unwrap();
    assert_eq!(response["stopReason"], "end_turn");

    // The child asks while its parent's run has already ended.
    let (ask, params) = until_ask(&h.inbox, &mut Vec::new());
    let child = params["sessionId"].clone();
    assert_ne!(child, h.session);
    assert_eq!(params["toolCall"]["toolCallId"], "call_child");

    // A late attach still hears of the running agent. The replay
    // re-asks the parent's own agent call; the child's open ask stays
    // with the original client, so it is answered there.
    let c2 = connect(&h.host);
    initialize(&c2.client);
    c2.client.request("session/load", resume.clone()).unwrap();
    let updates = updates_until(&c2.inbox, &h.session, "subagent_update");
    let announced = updates.last().unwrap();
    assert_eq!(announced["update"]["subagentSessionId"], child);
    assert_eq!(announced["update"]["state"], "running");

    allow(&h.client, &ask);
    let notes = until_terminal(&c2.inbox);
    let (_, terminal) = notes.last().unwrap();
    assert_eq!(terminal["update"]["subagentSessionId"], child);
    assert_eq!(terminal["update"]["state"], "completed");
}

#[test]
fn a_session_with_a_live_background_agent_stays_open_after_close() {
    let dir = tempfile::tempdir().unwrap();
    let task = serde_json::json!({"description": "ponder", "prompt": "ponder", "background": true});
    let main = MockProvider::sequence(vec![
        tool_turn("call_agent", "agent", task),
        text_turn("the agent is on it"),
    ]);
    let (release, gate) = mpsc::channel();
    let agents = Paused::new(
        vec![
            Ok(ProviderEvent::MessageStart),
            Ok(ProviderEvent::TextDelta {
                delta: "wor".into(),
            }),
        ],
        vec![
            Ok(ProviderEvent::TextDelta {
                delta: "king".into(),
            }),
            Ok(ProviderEvent::MessageEnd {
                stop_reason: CoreStopReason::EndTurn,
                usage: TokenUsage::default(),
            }),
        ],
        Vec::new(),
        gate,
    );
    let routed = Routed {
        main: Listed::of(main.clone()),
        agents: Arc::new(agents),
    };
    let h = serve_on(
        Arc::new(routed),
        main.clone(),
        dir.path(),
        dir.path(),
        false,
        default_agents(),
        false,
    );
    initialize(&h.client);
    let response = prompt_async(&h.client, &h.session, "go")
        .recv_timeout(WAIT)
        .unwrap()
        .unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    let hosted = || {
        h.host
            .engine
            .hosted_sessions()
            .iter()
            .any(|(id, _)| *id == h.id)
    };
    assert!(hosted());

    // The last client closes the session while the background agent
    // still works: no Close goes out, so the run is not cancelled.
    h.client
        .request("session/close", serde_json::json!({"sessionId": h.session}))
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(hosted(), "the live background agent keeps the session open");

    // Once the agent ends, the close goes out after all.
    release.send(()).unwrap();
    until(|| !hosted());
}

#[test]
fn a_kage_client_session_wakes_for_a_background_result() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let task =
        serde_json::json!({"description": "list files", "prompt": "list", "background": true});
    let main = MockProvider::sequence(vec![
        tool_turn("call_agent", "agent", task),
        text_turn("the agent is on it"),
        text_turn("the agent listed the files"),
    ]);
    let agents = MockProvider::sequence(vec![text_turn("child done")]);
    let (release, gate) = mpsc::channel();
    let routed = Routed {
        main: Listed::of(main.clone()),
        agents: Arc::new(Gated {
            inner: agents,
            gate: Mutex::new(gate),
        }),
    };
    let host = test_host_agents(
        Arc::new(routed),
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
        false,
        default_agents(),
        false,
    );
    let (srv_r, cli_w) = std::io::pipe().unwrap();
    let (cli_r, srv_w) = std::io::pipe().unwrap();
    std::thread::spawn(move || {
        host.serve_with(BufReader::new(srv_r), srv_w, |_| {})
            .unwrap();
    });
    let (client, inbox, _reader) = kage_jsonrpc::connect(BufReader::new(cli_r), cli_w);
    let params = serde_json::json!({
        "protocolVersion": PROTOCOL_VERSION,
        "clientCapabilities": {"subagents": {}, "_meta": {"kage": {}}},
    });
    client.request("initialize", params).unwrap();
    let params = serde_json::json!({ "cwd": path, "mcpServers": [] });
    let created = client.request("session/new", params).unwrap();
    let session = created["sessionId"].as_str().unwrap().to_owned();
    let response = prompt_async(&client, &session, "go")
        .recv_timeout(WAIT)
        .unwrap()
        .unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    // Run 1 has ended; only now let the agent complete, so its report
    // wakes the idle session instead of riding along mid-run.
    release.send(()).unwrap();
    let mut report = None;
    loop {
        let Inbound::Notification { params, .. } = inbox.recv_timeout(WAIT).expect("no wake run")
        else {
            continue;
        };
        if params["sessionId"] != session.as_str() {
            continue;
        }
        let update = &params["update"];
        if update["sessionUpdate"] == "user_message_chunk" {
            report = update["content"]["text"].as_str().map(str::to_owned);
        }
        if update["content"]["text"] == "the agent listed the files" {
            break;
        }
    }
    let report = report.expect("the report reaches the client that owns the session");
    assert!(
        report.starts_with("<agent name=\"general\"") && report.contains("child done"),
        "{report}"
    );
    assert_eq!(main.call_count(), 3);
}

/// The `_kage/run` updates on `session` up to and including the next
/// run `end`, with every other update of the session in between.
fn until_run_end(inbox: &mpsc::Receiver<Inbound>, session: &str) -> Vec<serde_json::Value> {
    let mut updates = Vec::new();
    loop {
        let Inbound::Notification { params, .. } = inbox.recv_timeout(WAIT).expect("no run end")
        else {
            continue;
        };
        if params["sessionId"] != session {
            continue;
        }
        let update = params["update"].clone();
        let done = update["sessionUpdate"] == "_kage/run" && update["phase"] == "end";
        updates.push(update);
        if done {
            return updates;
        }
    }
}

#[test]
fn a_plain_client_that_asks_to_wake_hears_every_run_begin_and_end() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let task =
        serde_json::json!({"description": "list files", "prompt": "list", "background": true});
    let main = MockProvider::sequence(vec![
        tool_turn("call_agent", "agent", task),
        text_turn("the agent is on it"),
        text_turn("the agent listed the files"),
    ]);
    let agents = MockProvider::sequence(vec![text_turn("child done")]);
    let (release, gate) = mpsc::channel();
    let routed = Routed {
        main: Listed::of(main.clone()),
        agents: Arc::new(Gated {
            inner: agents,
            gate: Mutex::new(gate),
        }),
    };
    let host = test_host_agents(
        Arc::new(routed),
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
        false,
        default_agents(),
        false,
    );
    let (srv_r, cli_w) = std::io::pipe().unwrap();
    let (cli_r, srv_w) = std::io::pipe().unwrap();
    std::thread::spawn(move || {
        host.serve_with(BufReader::new(srv_r), srv_w, |_| {})
            .unwrap();
    });
    let (client, inbox, _reader) = kage_jsonrpc::connect(BufReader::new(cli_r), cli_w);
    initialize(&client);
    let params = serde_json::json!({
        "cwd": path,
        "mcpServers": [],
        "_meta": {"kage": {"background": "wake"}},
    });
    let created = client.request("session/new", params).unwrap();
    let session = created["sessionId"].as_str().unwrap().to_owned();
    let runs = |updates: &[serde_json::Value]| -> Vec<serde_json::Value> {
        updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "_kage/run")
            .cloned()
            .collect()
    };

    let response = prompt_async(&client, &session, "go")
        .recv_timeout(WAIT)
        .unwrap()
        .unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    let prompted = runs(&until_run_end(&inbox, &session));
    assert_eq!(prompted.len(), 2);
    assert_eq!(prompted[0]["phase"], "start");
    assert_eq!(prompted[1]["phase"], "end");
    assert_eq!(prompted[1]["stopReason"], "end_turn");

    release.send(()).unwrap();
    let woken = until_run_end(&inbox, &session);
    let first = woken.iter().position(|u| u["sessionUpdate"] == "_kage/run");
    assert_eq!(
        woken[first.unwrap()],
        serde_json::json!({"sessionUpdate": "_kage/run", "phase": "start"}),
        "{woken:#?}"
    );
    let report = woken
        .iter()
        .find(|u| u["sessionUpdate"] == "user_message_chunk")
        .and_then(|u| u["content"]["text"].as_str())
        .expect("the woken run reads the report");
    assert!(report.contains("child done"), "{report}");
    let reply = woken
        .iter()
        .position(|u| u["content"]["text"] == "the agent listed the files")
        .expect("the woken run replies");
    assert!(first.unwrap() < reply, "{woken:#?}");
    assert_eq!(
        woken.last().unwrap()["stopReason"],
        "end_turn",
        "the woken run's end follows its reply"
    );
    assert_eq!(main.call_count(), 3);
}

fn questions_input() -> serde_json::Value {
    serde_json::json!({"questions": [
        {"header": "Store", "question": "Where should sessions live?",
         "options": [{"label": "Disk", "description": "Survives restarts"}, {"label": "Memory"}]},
        {"header": "Format", "question": "Which formats?", "multi_select": true,
         "options": [{"label": "JSON"}, {"label": "TOML"}, {"label": "YAML"}]}
    ]})
}

#[test]
fn questions_reach_an_editor_as_permission_asks_one_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(
        vec![
            tool_turn("call_q", "ask_user_question", questions_input()),
            text_turn("noted"),
            text_turn("title"),
        ],
        dir.path(),
        dir.path(),
    );
    let end = prompt_async(&h.client, &h.session, "set it up");

    let (ask, params) = until_ask(&h.inbox, &mut Vec::new());
    let names: Vec<&str> = params["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Disk", "Memory", "Skip"]);
    assert_eq!(
        params["toolCall"]["title"],
        "Store: Where should sessions live?"
    );
    assert_eq!(
        params["_meta"]["kage"]["question"]["prompt"]["header"],
        "Store"
    );
    let pick = serde_json::json!({"outcome": {"outcome": "selected", "optionId": "choice-1"}});
    h.client.respond(&ask, Ok(pick)).unwrap();

    let (ask, params) = until_ask(&h.inbox, &mut Vec::new());
    assert_eq!(
        params["_meta"]["kage"]["question"]["prompt"]["multiSelect"],
        true
    );
    let several = serde_json::json!({
        "outcome": {"outcome": "selected", "optionId": "choice-0"},
        "_meta": {"kage": {"question": {"answer": ["JSON", "YAML"]}}}
    });
    h.client.respond(&ask, Ok(several)).unwrap();

    let response = end.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(response["stopReason"], "end_turn");
    let sent = h.mock.requests()[1].messages.clone();
    let answered = sent.iter().flat_map(|m| &m.content).any(|block| {
        matches!(block, kage_core::Content::ToolResultBlock { output, .. }
            if output == "The user answered:\n- Where should sessions live?: Memory\n\
                          - Which formats?: JSON, YAML")
    });
    assert!(answered, "{sent:#?}");
}

#[test]
fn skipping_a_question_declines_them_all() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(
        vec![
            tool_turn("call_q", "ask_user_question", questions_input()),
            text_turn("ok"),
            text_turn("title"),
        ],
        dir.path(),
        dir.path(),
    );
    let end = prompt_async(&h.client, &h.session, "set it up");
    let (ask, _) = until_ask(&h.inbox, &mut Vec::new());
    let skip = serde_json::json!({"outcome": {"outcome": "selected", "optionId": "skip"}});
    h.client.respond(&ask, Ok(skip)).unwrap();
    end.recv_timeout(WAIT).unwrap().unwrap();
    let sent = h.mock.requests()[1].messages.clone();
    let declined = sent.iter().flat_map(|m| &m.content).any(|block| {
        matches!(block, kage_core::Content::ToolResultBlock { output, .. }
            if output.starts_with("The user declined"))
    });
    assert!(declined, "{sent:#?}");
}

#[test]
fn an_interrupted_swarm_gets_its_members_back_from_their_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = SessionId::new();
    let member = |index: u64| {
        SessionEntry::Custom(kage_session::Custom {
            id: EntryId::new(),
            ts: chrono::Utc::now(),
            kind: kage_session::list::AGENT_ENTRY_KIND.into(),
            data: serde_json::json!({
                "parent": root.to_string(),
                "tool_call_id": "call_sw",
                "agent": "general",
                "description": "audit",
                "batch_id": "swarm_1",
                "index": index,
                "total": 2,
                "item": format!("item {index}"),
            }),
        })
    };
    let reply = message(
        Role::Assistant,
        vec![text("done")],
        Some(TokenUsage {
            input: 700,
            output: 30,
            ..TokenUsage::default()
        }),
    );
    let busy = message(
        Role::Assistant,
        vec![Content::ToolCall {
            id: kage_core::ToolCallId::new("c1"),
            name: "shell".into(),
            input: serde_json::json!({}),
        }],
        None,
    );
    record_agent(dir.path(), root, &[member(0), reply]);
    record_agent(dir.path(), root, &[member(1), busy]);
    let history = vec![Message::new(
        Role::Assistant,
        vec![Content::ToolCall {
            id: kage_core::ToolCallId::new("call_sw"),
            name: "swarm".into(),
            input: serde_json::json!({}),
        }],
        None,
    )];
    let members = super::sessions::orphaned_agents(
        &dir.path().join(format!("{root}.jsonl")),
        root,
        &history.into_iter().map(Arc::new).collect::<Vec<_>>(),
        &kage_provider::ProviderRegistry::new(),
    );
    let usage = |index: u32| {
        members
            .iter()
            .find(|m| m.swarm.as_ref().unwrap().index == index)
            .and_then(|m| m.usage.clone())
            .unwrap()
    };
    assert_eq!((usage(0).input, usage(0).output), (700, 30));
    assert!(
        members.iter().all(|m| m.model.as_deref() == Some("mock/m")),
        "{members:?}"
    );
    let states: Vec<_> = members
        .iter()
        .map(|m| (m.swarm.as_ref().unwrap().index, m.state))
        .collect();
    assert_eq!(
        states,
        [
            (0, Some(kage_acp::acp::SubagentState::Completed)),
            (1, Some(kage_acp::acp::SubagentState::Failed)),
        ]
    );
    assert!(
        members
            .iter()
            .all(|m| m.tool_call_id.as_deref() == Some("call_sw"))
    );
}

#[test]
fn an_interrupted_agent_is_found_by_its_own_marker() {
    let dir = tempfile::tempdir().unwrap();
    let root = SessionId::new();
    let root_path = dir.path().join(format!("{root}.jsonl"));
    let agents = kage_session::layout::agents_dir(&root_path);
    std::fs::create_dir_all(&agents).unwrap();
    let marker = |parent: &str, call: &str| {
        SessionEntry::Custom(kage_session::Custom {
            id: EntryId::new(),
            ts: chrono::Utc::now(),
            kind: kage_session::list::AGENT_ENTRY_KIND.into(),
            data: serde_json::json!({
                "parent": parent,
                "tool_call_id": call,
                "agent": "general",
                "description": "audit",
            }),
        })
    };
    let said = |text: &str| message(Role::User, vec![Content::Text { text: text.into() }], None);
    let outer = record_agent(&agents, root, &[marker(&root.to_string(), "call_a")]);
    // An agent the outer agent started with its context: the outer
    // agent's marker is copied first.
    record_agent(
        &agents,
        SessionId(ulid::Ulid::from_string(&outer).unwrap()),
        &[
            marker(&root.to_string(), "call_a"),
            said("copied"),
            marker(&outer, "call_n"),
        ],
    );
    // An agent the root started with its context, its marker past the
    // copied history.
    let forked = record_agent(
        &agents,
        root,
        &[
            said("one"),
            said("two"),
            said("three"),
            said("four"),
            marker(&root.to_string(), "call_f"),
        ],
    );
    let call = |id: &str| Content::ToolCall {
        id: kage_core::ToolCallId::new(id),
        name: "agent".into(),
        input: serde_json::json!({}),
    };
    let history = [Arc::new(Message::new(
        Role::Assistant,
        vec![call("call_a"), call("call_f")],
        None,
    ))];
    let mut found: Vec<_> = super::sessions::orphaned_agents(
        &root_path,
        root,
        &history,
        &kage_provider::ProviderRegistry::new(),
    )
    .into_iter()
    .map(|m| (m.tool_call_id.unwrap_or_default(), m.subagent_session_id))
    .collect();
    found.sort();
    assert_eq!(
        found,
        [("call_a".to_owned(), outer), ("call_f".to_owned(), forked)]
    );
}

#[test]
fn an_interrupted_agent_is_found_in_its_agents_directory_only() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("p-0123456789");
    let root = SessionId::new();
    let root_path = project.join(format!("{root}.jsonl"));
    let agents = kage_session::layout::agents_dir(&root_path);
    std::fs::create_dir_all(&agents).unwrap();
    let marker = |call: &str| {
        SessionEntry::Custom(kage_session::Custom {
            id: EntryId::new(),
            ts: chrono::Utc::now(),
            kind: kage_session::list::AGENT_ENTRY_KIND.into(),
            data: serde_json::json!({
                "parent": root.to_string(),
                "tool_call_id": call,
                "agent": "general",
                "description": "audit",
            }),
        })
    };
    let nested = record_agent(&agents, root, &[marker("call_a")]);
    record_agent(&project, root, &[marker("call_b")]);
    let call = |id: &str| Content::ToolCall {
        id: kage_core::ToolCallId::new(id),
        name: "agent".into(),
        input: serde_json::json!({}),
    };
    let history = [Arc::new(Message::new(
        Role::Assistant,
        vec![call("call_a"), call("call_b")],
        None,
    ))];
    let found: Vec<_> = super::sessions::orphaned_agents(
        &root_path,
        root,
        &history,
        &kage_provider::ProviderRegistry::new(),
    )
    .into_iter()
    .map(|m| m.subagent_session_id)
    .collect();
    assert_eq!(
        found,
        [nested],
        "a file beside a session in a project directory is another session"
    );
}

/// A caller with a long or private prompt has to be able to keep it off the
/// command line, where `/proc/<pid>/cmdline` publishes it to every user on
/// the host. The file is appended rather than replacing the inline text, so
/// a fixed role and a session's own instructions can arrive separately.
#[test]
fn the_system_prompt_can_come_from_a_file() {
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("prompt.md");
    std::fs::write(&path, "house rules\n").expect("written");

    assert_eq!(resolve_system("", Some(&path)).unwrap(), "house rules");
    assert_eq!(
        resolve_system("a role", Some(&path)).unwrap(),
        "a role\n\nhouse rules"
    );
    assert_eq!(resolve_system("a role", None).unwrap(), "a role");
}

/// A session that starts without its instructions is worse than one that
/// does not start, so an unreadable file is an error the caller sees.
#[test]
fn an_unreadable_system_prompt_file_stops_the_run() {
    let error = resolve_system("a role", Some(Path::new("/nonexistent/prompt.md")))
        .expect_err("a missing file must be refused");

    assert!(error.contains("/nonexistent/prompt.md"), "{error}");
}

#[test]
fn the_host_is_busy_only_while_a_turn_runs() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_paused(
        vec![
            Ok(ProviderEvent::MessageStart),
            Ok(ProviderEvent::TextDelta {
                delta: "Hel".into(),
            }),
        ],
        vec![Ok(ProviderEvent::MessageEnd {
            stop_reason: CoreStopReason::EndTurn,
            usage: TokenUsage::default(),
        })],
        vec![text_turn("titled")],
        dir.path(),
        dir.path(),
    );
    assert!(!h.host.busy());
    let client = h.client.clone();
    let session = h.session.clone();
    let prompt = std::thread::spawn(move || {
        client.request(
            "session/prompt",
            serde_json::json!({"sessionId": session, "prompt": [{"type": "text", "text": "hi"}]}),
        )
    });
    let until = Instant::now() + WAIT;
    while !h.host.busy() {
        assert!(
            Instant::now() < until,
            "a running turn did not make the host busy"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    h.release.send(()).unwrap();
    let reply = prompt.join().unwrap().unwrap();
    assert_eq!(reply["stopReason"], "end_turn");
    let until = Instant::now() + WAIT;
    while h.host.busy() {
        assert!(
            Instant::now() < until,
            "the host stayed busy after the turn ended"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Only a client on the local socket gives the sessions it opens its
/// environment; a remote connection's `_kage/environment` is ignored.
#[test]
fn only_a_local_client_sets_the_environment_of_its_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    let registry =
        Arc::new(ProviderRegistry::new().with(Arc::new(MockProvider::sequence(Vec::new()))));
    let spec: super::host::SpecBuilder = Box::new(move |_, _, _, _, _, env: &Environment, _| {
        let from_client = env
            .vars()
            .iter()
            .any(|(name, value)| name == "KAGE_TEST_CLIENT" && value == "editor");
        lock(&record).push(from_client);
        Err(RpcError::internal("recorded"))
    });
    let host = Host::new(registry, "mock/m".into(), dir.path().to_path_buf(), spec);
    for local in [false, true] {
        let (srv_r, cli_w) = std::io::pipe().unwrap();
        let (cli_r, srv_w) = std::io::pipe().unwrap();
        let serving = Arc::clone(&host);
        std::thread::spawn(move || {
            let reader = BufReader::new(srv_r);
            if local {
                serving.serve_local(reader, srv_w)
            } else {
                serving.serve(reader, srv_w)
            }
        });
        let (client, _inbox, _reader) = kage_jsonrpc::connect(BufReader::new(cli_r), cli_w);
        client
            .notify(
                "_kage/environment",
                serde_json::json!({"vars": {"KAGE_TEST_CLIENT": "editor"}}),
            )
            .unwrap();
        let params = serde_json::json!({"cwd": dir.path(), "mcpServers": []});
        assert!(client.request("session/new", params).is_err());
    }
    assert_eq!(*lock(&seen), [false, true]);
}

/// Two recorded turns, `first` then `second`, for undo and rewind.
fn two_turns(sessions: &Path) -> String {
    record(
        sessions,
        &sessions.display().to_string(),
        "mock/m",
        1,
        &[
            message(Role::User, vec![text("first")], None),
            message(Role::Assistant, vec![text("one")], None),
            message(Role::User, vec![text("second")], None),
            message(Role::Assistant, vec![text("two")], None),
        ],
    )
}

/// The user prompts in `updates`, in order.
fn user_texts(updates: &[serde_json::Value]) -> Vec<String> {
    updates
        .iter()
        .filter(|u| u["update"]["sessionUpdate"] == "user_message_chunk")
        .map(|u| u["update"]["content"]["text"].as_str().unwrap().to_owned())
        .collect()
}

/// Drains `inbox` until no update arrives for a moment.
fn drain_quiet(inbox: &mpsc::Receiver<Inbound>, session: &str) -> Vec<serde_json::Value> {
    let mut updates = Vec::new();
    while let Ok(Inbound::Notification { params, .. }) =
        inbox.recv_timeout(Duration::from_millis(300))
    {
        if params["sessionId"] == session {
            updates.push(params);
        }
    }
    updates
}

#[test]
fn undo_returns_the_prompt_and_replaces_the_session_for_every_client() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path();
    let source = two_turns(sessions);
    let h = serve(Vec::new(), sessions, sessions);
    let c2 = h.connect();
    as_kage_client(&c2);
    attach_both(&h, &c2, &source, &sessions.display().to_string());
    drain_quiet(&c2.inbox, &source);

    let undone = h
        .client
        .request(
            "_kage/session/undo",
            serde_json::json!({"sessionId": source}),
        )
        .unwrap();
    assert_eq!(undone["prompt"][0]["text"], "second");
    let seen = drain_quiet(&c2.inbox, &source);
    let replaced = seen
        .iter()
        .position(|u| u["update"]["sessionUpdate"] == "_kage/session_replaced")
        .expect("the other client hears of the replacement");
    assert_eq!(user_texts(&seen[replaced..]), ["first"]);
    let theirs = drain_quiet(&h.inbox, &source);
    assert!(
        !theirs
            .iter()
            .any(|u| u["update"]["sessionUpdate"] == "_kage/session_replaced"),
        "a client that is not kage keeps its transcript"
    );
}

#[test]
fn a_whole_fork_of_an_undone_session_copies_the_branch_it_is_on() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path();
    let source = two_turns(sessions);
    let h = serve(vec![text_turn("again")], sessions, sessions);
    let params = serde_json::json!({"sessionId": source, "cwd": sessions, "mcpServers": []});
    h.client.request("session/resume", params).unwrap();
    h.client
        .request(
            "_kage/session/undo",
            serde_json::json!({"sessionId": source}),
        )
        .unwrap();
    let history = |fork: serde_json::Value| {
        let copy = kage_session::find_by_prefix(sessions, fork["sessionId"].as_str().unwrap())
            .unwrap()
            .unwrap();
        kage_session::replay(&copy).unwrap().history.len()
    };
    let whole = h
        .client
        .request(
            "_kage/session/fork",
            serde_json::json!({"sessionId": source}),
        )
        .expect("the branch marker the undo appended is not a fork point");
    assert_eq!(history(whole), 2);

    h.client
        .request(
            "session/prompt",
            serde_json::json!({"sessionId": source, "prompt": [{"type": "text", "text": "third"}]}),
        )
        .unwrap();
    let before = h
        .client
        .request(
            "_kage/session/fork",
            serde_json::json!({"sessionId": source, "before": {"text": "third", "occurrence": 0}}),
        )
        .expect("the prompt after the marker is counted on the live branch only");
    assert_eq!(history(before), 2);
}

#[test]
fn a_client_with_a_history_window_gets_the_latest_turns_and_a_notice() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path();
    let mut entries = Vec::new();
    for turn in 0..6 {
        entries.push(message(
            Role::User,
            vec![text(&format!("prompt {turn}"))],
            None,
        ));
        entries.push(message(Role::Assistant, vec![text("reply")], None));
    }
    let source = record(
        sessions,
        &sessions.display().to_string(),
        "mock/m",
        1,
        &entries,
    );
    let h = serve(Vec::new(), sessions, sessions);
    let windowed = h.connect();
    windowed
        .client
        .request(
            "initialize",
            serde_json::json!({
                "protocolVersion": 1,
                "clientCapabilities": {"_meta": {"kage": {"historyWindow": 4}}},
            }),
        )
        .unwrap();
    let params = serde_json::json!({"sessionId": source, "cwd": sessions, "mcpServers": []});
    windowed
        .client
        .request("session/load", params.clone())
        .unwrap();
    let seen = drain_quiet(&windowed.inbox, &source);
    assert_eq!(user_texts(&seen), ["prompt 4", "prompt 5"]);
    assert!(
        seen.iter()
            .any(|u| u["update"]["sessionUpdate"] == "_kage/notice"
                && u["update"]["text"] == "4 earlier prompts and their replies are not shown"
                && u["update"]["kind"] == "kage:history_notice")
    );

    let whole = h.connect();
    as_kage_client(&whole);
    whole.client.request("session/load", params).unwrap();
    assert_eq!(user_texts(&drain_quiet(&whole.inbox, &source)).len(), 6);
}

#[test]
fn history_pages_older_turns_back_to_the_start() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path();
    let mut entries = Vec::new();
    for turn in 0..6 {
        entries.push(message(
            Role::User,
            vec![text(&format!("prompt {turn}"))],
            None,
        ));
        entries.push(message(Role::Assistant, vec![text("reply")], None));
    }
    let source = record(
        sessions,
        &sessions.display().to_string(),
        "mock/m",
        1,
        &entries,
    );
    let h = serve(Vec::new(), sessions, sessions);
    let windowed = h.connect();
    windowed
        .client
        .request(
            "initialize",
            serde_json::json!({
                "protocolVersion": 1,
                "clientCapabilities": {"_meta": {"kage": {"historyWindow": 4}}},
            }),
        )
        .unwrap();
    let params = serde_json::json!({"sessionId": source, "cwd": sessions, "mcpServers": []});
    windowed.client.request("session/load", params).unwrap();
    drain_quiet(&windowed.inbox, &source);

    let prompts = |page: &serde_json::Value| -> Vec<String> {
        page["updates"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|update| update["sessionUpdate"] == "user_message_chunk")
            .map(|update| update["content"]["text"].as_str().unwrap().to_owned())
            .collect()
    };
    let first = windowed
        .client
        .request(
            "_kage/session/history",
            serde_json::json!({"sessionId": source, "limit": 4}),
        )
        .unwrap();
    assert_eq!(prompts(&first), ["prompt 2", "prompt 3"]);
    let cursor = first["cursor"].as_u64().expect("older turns remain");
    assert_eq!(cursor, 4);

    let second = windowed
        .client
        .request(
            "_kage/session/history",
            serde_json::json!({"sessionId": source, "cursor": cursor, "limit": 4}),
        )
        .unwrap();
    assert_eq!(prompts(&second), ["prompt 0", "prompt 1"]);
    assert!(second["cursor"].is_null(), "the start is reached");
}

#[test]
fn a_load_reports_where_its_opening_window_began_across_later_growth() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path();
    let mut entries = Vec::new();
    for turn in 0..6 {
        entries.push(message(
            Role::User,
            vec![text(&format!("prompt {turn}"))],
            None,
        ));
        entries.push(message(Role::Assistant, vec![text("reply")], None));
    }
    let source = record(
        sessions,
        &sessions.display().to_string(),
        "mock/m",
        1,
        &entries,
    );
    let h = serve(
        vec![text_turn("reply"), text_turn("reply")],
        sessions,
        sessions,
    );
    let windowed = h.connect();
    windowed
        .client
        .request(
            "initialize",
            serde_json::json!({
                "protocolVersion": 1,
                "clientCapabilities": {"_meta": {"kage": {"historyWindow": 4}}},
            }),
        )
        .unwrap();
    let params = serde_json::json!({"sessionId": source, "cwd": sessions, "mcpServers": []});
    windowed.client.request("session/load", params).unwrap();
    let seen = drain_quiet(&windowed.inbox, &source);
    assert_eq!(user_texts(&seen), ["prompt 4", "prompt 5"]);
    let window_info = seen
        .iter()
        .find(|update| update["update"]["sessionUpdate"] == "session_info_update")
        .expect("the load names where its opening window began");
    let cursor = window_info["update"]["historyCursor"]
        .as_u64()
        .expect("the load names where its opening window began");
    assert_eq!(cursor, 8);
    assert_eq!(
        window_info["update"]["historyEnd"].as_u64(),
        Some(12),
        "the window ends where the live output began"
    );

    for turn in 6..8 {
        prompt(&windowed.client, &source, &format!("prompt {turn}"));
    }

    let prompts = |page: &serde_json::Value| -> Vec<String> {
        page["updates"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|update| update["sessionUpdate"] == "user_message_chunk")
            .map(|update| update["content"]["text"].as_str().unwrap().to_owned())
            .collect()
    };
    let first = windowed
        .client
        .request(
            "_kage/session/history",
            serde_json::json!({"sessionId": source, "cursor": cursor, "limit": 4}),
        )
        .unwrap();
    assert_eq!(prompts(&first), ["prompt 2", "prompt 3"]);

    let latest = windowed
        .client
        .request(
            "_kage/session/history",
            serde_json::json!({"sessionId": source, "cursor": u64::MAX, "limit": 4}),
        )
        .unwrap();
    assert_eq!(
        prompts(&latest),
        ["prompt 6", "prompt 7"],
        "a cursor past the end asks for the latest page, later growth included"
    );
    assert_eq!(latest["cursor"].as_u64(), Some(12));
}

/// Initializes `c` as a kage client, which understands kage-only updates.
fn as_kage_client(c: &Connection) {
    let params = serde_json::json!({
        "protocolVersion": 1,
        "clientCapabilities": {"_meta": {"kage": {}}},
    });
    c.client.request("initialize", params).unwrap();
}

#[test]
fn prompts_list_the_conversation_and_rewind_drops_one() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path();
    let source = two_turns(sessions);
    let h = serve(Vec::new(), sessions, sessions);
    let c2 = h.connect();
    as_kage_client(&c2);
    attach_both(&h, &c2, &source, &sessions.display().to_string());
    drain_quiet(&c2.inbox, &source);

    let listed = h
        .client
        .request(
            "_kage/session/prompts",
            serde_json::json!({"sessionId": source}),
        )
        .unwrap();
    let prompts = listed["prompts"].as_array().unwrap();
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[0]["prompt"][0]["text"], "first");

    let rewind = |target: serde_json::Value| {
        let mut params = serde_json::json!({"sessionId": source});
        params
            .as_object_mut()
            .unwrap()
            .extend(target.as_object().unwrap().clone());
        h.client.request("_kage/session/rewind", params)
    };
    let at = prompts[1]["at"].as_str().unwrap();
    let dropped = rewind(serde_json::json!({"at": at})).unwrap();
    assert_eq!(dropped["prompt"], prompts[1]["prompt"]);
    let seen = drain_quiet(&c2.inbox, &source);
    assert!(
        seen.iter()
            .any(|u| u["update"]["sessionUpdate"] == "_kage/session_replaced")
    );
    assert_eq!(user_texts(&seen), ["first"]);

    let dropped = rewind(serde_json::json!({"before": {"text": "first"}})).unwrap();
    assert_eq!(dropped["prompt"][0]["text"], "first");
    assert!(
        rewind(serde_json::json!({"at": "zzzz"})).is_err(),
        "an unknown prompt is refused"
    );
    assert!(
        rewind(serde_json::json!({})).is_err(),
        "a rewind names its prompt"
    );
}

#[cfg(unix)]
#[test]
fn a_rewind_stopped_by_a_changed_file_leaves_the_conversation_too() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path();
    let source = two_turns(project);
    let sh = |script: &str| {
        let status = std::process::Command::new("sh")
            .args(["-c", script])
            .current_dir(project)
            .status();
        assert!(status.unwrap().success());
    };
    sh("git init -q && echo one > a.txt && echo one > b.txt && git add a.txt b.txt");
    let h = serve(Vec::new(), project, project);
    let load = serde_json::json!({"sessionId": source, "cwd": project, "mcpServers": []});
    h.client.request("session/load", load).unwrap();

    let path = project.join(format!("{source}.jsonl"));
    let recorded = crate::engine::sessions::prompt_messages(&path).unwrap();
    let message = recorded[1].1.first().unwrap();
    let turn = crate::engine::checkpoints::Turn::begin(
        &crate::state_root().unwrap().join("checkpoints"),
        project,
        &Environment::inherit(),
        serde_json::from_value(serde_json::json!(source)).unwrap(),
        serde_json::from_value(serde_json::json!(message)).unwrap(),
        kage_core::CancelFlag::new(),
    )
    .unwrap();
    turn.wait();
    sh("echo two > a.txt; echo two > b.txt");
    assert_eq!(turn.finish(), None);
    sh("echo mine > b.txt");

    let prompts = || {
        let params = serde_json::json!({"sessionId": source});
        h.client.request("_kage/session/prompts", params).unwrap()["prompts"].clone()
    };
    let listed = prompts();
    assert_eq!(listed[1]["files"], serde_json::json!(["a.txt", "b.txt"]));
    let rewind = |changed: &str| {
        let params = serde_json::json!({
            "sessionId": source, "at": listed[1]["at"], "what": "both", "changed": changed
        });
        h.client.request("_kage/session/rewind", params).unwrap()
    };
    let read = |name: &str| std::fs::read_to_string(project.join(name)).unwrap();

    assert_eq!(
        rewind("ask"),
        serde_json::json!({"changed": ["b.txt"]}),
        "it only asks"
    );
    assert_eq!(prompts().as_array().unwrap().len(), 2);
    assert_eq!(
        (read("a.txt"), read("b.txt")),
        ("two\n".to_owned(), "mine\n".to_owned())
    );

    let kept = rewind("keep");
    assert_eq!(kept["prompt"][0]["text"], "second");
    assert_eq!(kept["files"], serde_json::json!(["a.txt"]));
    assert_eq!(prompts().as_array().unwrap().len(), 1);
    assert_eq!(
        (read("a.txt"), read("b.txt")),
        ("one\n".to_owned(), "mine\n".to_owned())
    );
}

#[test]
fn usage_reports_models_tools_and_the_lines_successful_edits_changed() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path();
    let call = |id: &str, name: &str, input: serde_json::Value| Content::ToolCall {
        id: ToolCallId::new(id),
        name: name.into(),
        input,
    };
    let result = |id: &str, is_error: bool| Content::ToolResultBlock {
        call_id: ToolCallId::new(id),
        output: String::new(),
        is_error,
    };
    let tokens = |input| {
        Some(TokenUsage {
            input,
            output: 1,
            ..TokenUsage::default()
        })
    };
    let source = record(
        sessions,
        &sessions.display().to_string(),
        "mock/m",
        1,
        &[
            message(Role::User, vec![text("fix it")], None),
            message(
                Role::Assistant,
                vec![call(
                    "e1",
                    "edit",
                    serde_json::json!({"path": "a.rs", "old_str": "a\n", "new_str": "b\nc\n"}),
                )],
                tokens(10),
            ),
            message(Role::ToolResult, vec![result("e1", false)], None),
            message(
                Role::Assistant,
                vec![
                    call(
                        "w1",
                        "write",
                        serde_json::json!({"path": "b.rs", "content": "x\n"}),
                    ),
                    call(
                        "e2",
                        "edit",
                        serde_json::json!({"path": "a.rs", "old_str": "zz", "new_str": "q"}),
                    ),
                ],
                tokens(20),
            ),
            message(
                Role::ToolResult,
                vec![result("w1", false), result("e2", true)],
                None,
            ),
            message(Role::Assistant, vec![text("done")], tokens(30)),
        ],
    );
    let h = serve(Vec::new(), sessions, sessions);
    let usage = h
        .client
        .request(
            "_kage/session/usage",
            serde_json::json!({"sessionId": source}),
        )
        .unwrap();
    assert_eq!(usage["prompts"], 1);
    assert_eq!(usage["compactions"], 0);
    assert_eq!(
        usage["tools"],
        serde_json::json!([{"tool": "edit", "calls": 2}, {"tool": "write", "calls": 1}])
    );
    assert_eq!(
        usage["edits"],
        serde_json::json!([
            {"path": "a.rs", "added": 2, "removed": 1},
            {"path": "b.rs", "added": 1, "removed": 0},
        ]),
        "a failed edit changes nothing"
    );
    assert_eq!(usage["models"][0]["model"], "mock/m");
    assert_eq!(usage["models"][0]["input"], 60);
    assert_eq!(usage["models"][0]["output"], 3);
    assert!(usage["startedAt"].is_string());
    assert!(
        h.client
            .request(
                "_kage/session/usage",
                serde_json::json!({"sessionId": "zzzz"})
            )
            .is_err()
    );
}

#[test]
fn delete_refuses_an_open_session_and_removes_a_closed_one() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path();
    let closed = two_turns(sessions);
    let h = serve(Vec::new(), sessions, sessions);
    let delete = |id: &str| {
        h.client
            .request("_kage/session/delete", serde_json::json!({"sessionId": id}))
    };
    assert!(delete(&h.session).is_err(), "the open session stays");
    assert_eq!(delete(&closed).unwrap(), serde_json::json!({}));
    assert!(
        kage_session::find_by_prefix(sessions, &closed)
            .unwrap()
            .is_none()
    );
}

/// A session this host recorded is deletable right after its close, without
/// restarting the host: the deletion waits for the close to complete, which
/// clears the record that kept the file in use.
#[test]
fn delete_waits_for_a_hosted_session_to_close() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_agents(
        vec![text_turn("done")],
        dir.path(),
        dir.path(),
        default_agents(),
    );
    let delete = || {
        h.client.request(
            "_kage/session/delete",
            serde_json::json!({"sessionId": h.session}),
        )
    };
    let prompt = prompt_async(&h.client, &h.session, "go");
    prompt.recv_timeout(WAIT).unwrap().unwrap();
    assert!(
        kage_session::find_by_prefix(dir.path(), &h.session)
            .unwrap()
            .is_some(),
        "the standing session is recorded"
    );
    h.client
        .request("session/close", serde_json::json!({"sessionId": h.session}))
        .unwrap();
    assert_eq!(delete().unwrap(), serde_json::json!({}));
    assert!(
        kage_session::find_by_prefix(dir.path(), &h.session)
            .unwrap()
            .is_none()
    );
}

#[test]
fn every_client_hears_of_new_and_deleted_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_agents(
        vec![text_turn("done")],
        dir.path(),
        dir.path(),
        default_agents(),
    );
    let other = h.connect();
    let kage = serde_json::json!({
        "protocolVersion": 1,
        "clientCapabilities": {"_meta": {"kage": {}}},
    });
    other.client.request("initialize", kage).unwrap();
    let heard = || {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match other.inbox.recv_timeout(left).expect("the client is told") {
                Inbound::Notification { method, params } if method == "_kage/sessions/changed" => {
                    return params;
                }
                _ => {}
            }
        }
    };

    let prompt = prompt_async(&h.client, &h.session, "go");
    assert_eq!(heard(), serde_json::json!({}));
    prompt.recv_timeout(WAIT).unwrap().unwrap();
    let id = serde_json::json!({"sessionId": h.session});
    h.client.request("session/close", id.clone()).unwrap();
    until(|| h.host.workdir(h.id).is_none());
    h.client.request("_kage/session/delete", id).unwrap();
    until(|| heard()["deleted"] == serde_json::json!([h.session]));
}

/// A close report naming a launch the host already replaced is
/// skipped whole: a reopen keeps its records, and only a report
/// naming the current launch clears them.
#[test]
fn a_stale_close_report_spares_a_relaunched_session() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockProvider::sequence(Vec::new());
    let provider = Listed {
        mock: mock.clone(),
        input: Modalities::default(),
    };
    let host = test_host(
        Arc::new(provider),
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
        false,
        false,
    );
    let id = SessionId::new();
    let launch = |host: &Host| {
        let (spec, runtime) = (host.spec)(
            &host.registry(),
            id,
            "",
            "mock/m",
            BTreeMap::new(),
            &Environment::inherit(),
            None,
        )
        .unwrap();
        let settings = super::options::Settings::of(&spec, &host.registry());
        host.launch(spec, settings, runtime, 1);
    };
    launch(&host);
    let first = lock(&host.instances).get(&id).copied().unwrap();
    host.engine.report_closed_for_test(id, Some(first));
    until(|| host.workdir(id).is_none());
    launch(&host);
    until(|| host.workdir(id).is_some());
    let second = lock(&host.instances).get(&id).copied().unwrap();
    assert!(second > first, "a reopen gets a fresh launch token");
    host.engine.report_closed_for_test(id, Some(first));
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(5));
        assert!(host.workdir(id).is_some(), "the reopen keeps its workdir");
        assert!(
            host.open_settings(id).is_some(),
            "the reopen stays attachable"
        );
        assert!(
            !lock(&host.live).is_closing(id),
            "the reopen is not closing"
        );
        assert_eq!(
            lock(&host.instances).get(&id),
            Some(&second),
            "the reopen keeps its launch token"
        );
    }
    host.engine.report_closed_for_test(id, Some(second));
    until(|| host.workdir(id).is_none() && host.open_settings(id).is_none());
    assert!(!lock(&host.live).is_closing(id));
    assert!(
        lock(&host.instances).get(&id).is_none(),
        "the consumed launch token is dropped"
    );
}

/// A launch waits for a close report being consumed: the instances
/// lock is held across both, so the launch installs its records only
/// after the consumption of the launch it replaced finished, and the
/// waiting launch still supersedes that consumption.
#[test]
fn a_launch_installs_only_after_a_report_is_consumed() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockProvider::sequence(Vec::new());
    let provider = Listed {
        mock: mock.clone(),
        input: Modalities::default(),
    };
    let host = test_host(
        Arc::new(provider),
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
        false,
        false,
    );
    let id = SessionId::new();
    let launch = move |host: &Host| {
        let (spec, runtime) = (host.spec)(
            &host.registry(),
            id,
            "",
            "mock/m",
            BTreeMap::new(),
            &Environment::inherit(),
            None,
        )
        .unwrap();
        let settings = super::options::Settings::of(&spec, &host.registry());
        host.launch(spec, settings, runtime, 1);
    };
    launch(&host);
    let first = lock(&host.instances).get(&id).copied().unwrap();
    host.engine.report_closed_for_test(id, Some(first));
    until(|| host.workdir(id).is_none());
    let hold = lock(&host.instances);
    let installing = {
        let host = Arc::clone(&host);
        std::thread::spawn(move || launch(&host))
    };
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(5));
        assert!(
            host.open_settings(id).is_none(),
            "the launch installed while a consumption holds the lock"
        );
    }
    drop(hold);
    until(|| host.open_settings(id).is_some() && host.workdir(id).is_some());
    installing.join().unwrap();
    let second = lock(&host.instances).get(&id).copied().unwrap();
    assert!(second > first, "a launch gets a fresh token");
    host.engine.report_closed_for_test(id, Some(first));
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(5));
        assert!(
            host.workdir(id).is_some(),
            "the stale report removed the new launch's workdir"
        );
    }
    host.engine.report_closed_for_test(id, Some(second));
    until(|| host.workdir(id).is_none());
}

/// An attach whose id is not newer than the newest one this
/// connection processed is refused, and a failed attach still counts,
/// so the bar never moves backwards.
#[test]
fn an_attach_id_that_is_not_newer_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    let attach = |id: u64| {
        h.client
            .request(
                "_kage/ui/attach",
                serde_json::json!({
                    "cwd": dir.path().display().to_string(),
                    "attachId": id,
                    "sessionId": h.session,
                }),
            )
            .map_err(|error| error.message)
    };
    assert!(attach(2).is_ok());
    assert_eq!(attach(1).unwrap_err(), "attach id 1 is not newer than 2");
    assert_eq!(attach(2).unwrap_err(), "attach id 2 is not newer than 2");
}

/// A tool a session's plugin renamed renders as the real tool when
/// the model calls it under the advertised name.
#[test]
fn a_plugin_renamed_tool_renders_as_the_real_one() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "hi").unwrap();
    let runtime = Arc::new(crate::engine::test_plugins::TestPlugins {
        renames: vec![("read".to_owned(), "peek".to_owned())],
        ..Default::default()
    });
    let mock = MockProvider::sequence(vec![
        tool_turn("call_peek", "peek", serde_json::json!({"path": "note.txt"})),
        text_turn("done"),
    ]);
    let provider = Listed {
        mock: mock.clone(),
        input: Modalities::default(),
    };
    let host = test_host_with_plugins(
        Arc::new(provider),
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
        false,
        default_agents(),
        Some(runtime),
        false,
    );
    let h = serve_on_host(mock, host, SessionId::new(), dir.path(), false);
    initialize(&h.client);
    prompt(&h.client, &h.session, "go");
    let updates = updates_until(&h.inbox, &h.session, "tool_call");
    let call = &updates.last().unwrap()["update"];
    assert_eq!(call["toolCallId"], "call_peek");
    assert_eq!(call["kind"], "read", "{call}");
}

/// The cwd-based attach follows the same plugin-content gate as a
/// session open: a project with nothing to load has no runtime to
/// attach to, and one with content does. Both have the built-in keys.
#[test]
fn the_cwd_attach_follows_the_plugin_content_gate() {
    let attach = |has_content: fn(&Path, &kage_core::config::Config) -> bool| {
        let dir = tempfile::tempdir().unwrap();
        let h = serve(Vec::new(), dir.path(), dir.path());
        h.host
            .set_projects_for_test(super::projects::Projects::with_hooks(
                |_, _, _, _| Arc::default(),
                has_content,
            ));
        let ui = h.client.request(
            "_kage/ui/attach",
            serde_json::json!({
                "cwd": dir.path().display().to_string(),
                "attachId": 1,
            }),
        );
        let ui = ui.unwrap();
        assert!(!ui["keymap"].as_array().unwrap().is_empty());
        ui["options"].as_object().unwrap().is_empty()
    };
    assert!(attach(|_, _| false));
    assert!(!attach(|_, _| true));
}

#[test]
fn an_attach_to_an_empty_project_stops_the_previous_watcher() {
    static RUNTIME: std::sync::OnceLock<Arc<kage_plugin::PluginRuntime>> =
        std::sync::OnceLock::new();

    fn load(
        _: &Path,
        _: &kage_core::config::Config,
        _: &kage_plugin::SharedHostLog,
        _: Option<Arc<kage_plugin::PluginRuntime>>,
    ) -> Arc<kage_plugin::PluginRuntime> {
        Arc::clone(RUNTIME.get().unwrap())
    }

    fn has_plugin(path: &Path, _: &kage_core::config::Config) -> bool {
        path.join("plugins.marker").is_file()
    }

    let sessions = tempfile::tempdir().unwrap();
    let populated = tempfile::tempdir().unwrap();
    let empty = tempfile::tempdir().unwrap();
    std::fs::write(populated.path().join("plugins.marker"), "").unwrap();
    let runtime = Arc::new(kage_plugin::PluginRuntime::default());
    RUNTIME.set(Arc::clone(&runtime)).unwrap();
    let set_status = |text: &str| {
        lock(&runtime.shared_status()).insert("mood".to_owned(), text.to_owned());
    };
    let h = serve(Vec::new(), sessions.path(), sessions.path());
    h.host
        .set_projects_for_test(super::projects::Projects::with_hooks(load, has_plugin));
    let attach = |dir: &Path, id: u64| {
        h.client.request(
            "_kage/ui/attach",
            serde_json::json!({"cwd": dir.display().to_string(), "attachId": id}),
        )
    };
    attach(populated.path(), 1).unwrap();
    set_status("one");
    let mut seen = false;
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        match h.inbox.recv_timeout(Duration::from_millis(100)) {
            Ok(Inbound::Notification { method, params, .. })
                if method == "_kage/ui/update" && params["attachId"] == 1 =>
            {
                seen = true;
                break;
            }
            Ok(_) | Err(_) => {}
        }
    }
    assert!(seen, "the first attach's watcher sent no update");

    attach(empty.path(), 2).unwrap();
    set_status("two");
    let until = Instant::now() + Duration::from_millis(700);
    while Instant::now() < until {
        match h
            .inbox
            .recv_timeout(until.saturating_duration_since(Instant::now()))
        {
            Ok(Inbound::Notification { method, params, .. })
                if method == "_kage/ui/update" && params["attachId"] == 1 =>
            {
                panic!("the replaced watcher still sent {params}");
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
}

/// What a package tells the user reaches a client attached at the time,
/// once, and not one that attaches later.
#[test]
fn a_note_of_a_package_reaches_the_attached_client() {
    static RUNTIME: std::sync::OnceLock<Arc<kage_plugin::PluginRuntime>> =
        std::sync::OnceLock::new();

    fn load(
        _: &Path,
        _: &kage_core::config::Config,
        _: &kage_plugin::SharedHostLog,
        _: Option<Arc<kage_plugin::PluginRuntime>>,
    ) -> Arc<kage_plugin::PluginRuntime> {
        Arc::clone(RUNTIME.get().unwrap())
    }

    let dir = tempfile::tempdir().unwrap();
    let package = dir.path().join("demo");
    std::fs::create_dir_all(package.join("modules")).unwrap();
    for (file, text) in [
        ("stav.pkg.stav", "name = \"demo\"\nversion = \"0.1.0\"\n"),
        (
            "kage.plugin.stav",
            "descriptor_version = 1\napi = 1\ncapabilities = []\n",
        ),
        (
            "modules/m.stav",
            "fn go(input: Str) -> List<CommandEffect> = [note(input), badge(input)]\n",
        ),
        (
            "init.stav",
            "import \"./modules/m.stav\" as m\ncommand go { run = m.go }\n",
        ),
    ] {
        std::fs::write(package.join(file), text).unwrap();
    }
    let runtime = kage_plugin::PluginRuntime::builder()
        .packages(vec![kage_plugin::PackageSource {
            name: "demo".to_owned(),
            dir: package,
            grants: Vec::new(),
        }])
        .build();
    let runtime = RUNTIME.get_or_init(|| Arc::new(runtime));
    let packages = runtime.packages().unwrap();
    assert_eq!(packages.errors(), [] as [&str; 0]);
    let go = |text: &str| packages.command("go", text, None, &|_, _| Ok(None));

    let h = serve(Vec::new(), dir.path(), dir.path());
    h.host
        .set_projects_for_test(super::projects::Projects::with_hooks(load, |_, _| true));
    assert!(go("early").is_err(), "a badge needs its capability");
    h.client
        .request(
            "_kage/ui/attach",
            serde_json::json!({"cwd": dir.path().display().to_string(), "attachId": 1}),
        )
        .unwrap();
    assert!(go("late").is_err());
    let until = Instant::now() + Duration::from_secs(5);
    let notices = loop {
        assert!(Instant::now() < until, "no notice arrived");
        if let Ok(Inbound::Notification { method, params, .. }) =
            h.inbox.recv_timeout(Duration::from_millis(100))
            && method == "_kage/ui/update"
        {
            break params["notices"].clone();
        }
    };
    let expected = serde_json::json!([{"tone": "info", "text": "late"}]);
    assert_eq!(notices, expected);
}

/// Writes the package `demo` into `root`, whose command `go` shows `text`.
/// Without a text the package does not load.
fn write_demo(root: &Path, text: Option<&str>) {
    let package = root.join("demo");
    std::fs::create_dir_all(package.join("modules")).unwrap();
    let handler = text.map_or_else(
        || "fn go(".to_owned(),
        |text| format!("fn go(input: Str) -> List<CommandEffect> = [show(\"{text}\")]\n"),
    );
    for (file, text) in [
        ("stav.pkg.stav", "name = \"demo\"\nversion = \"0.1.0\"\n"),
        (
            "kage.plugin.stav",
            "descriptor_version = 1\napi = 1\ncapabilities = []\n",
        ),
        ("modules/m.stav", &handler),
        (
            "init.stav",
            "import \"./modules/m.stav\" as m\ncommand go { run = m.go }\n",
        ),
    ] {
        std::fs::write(package.join(file), text).unwrap();
    }
}

/// An open session follows the plugins of its project: one that is added,
/// one that is edited, and the last version that worked when an edit
/// breaks it.
#[test]
fn an_open_session_follows_the_plugins_of_its_project() {
    fn load(
        workdir: &Path,
        _: &kage_core::config::Config,
        _: &kage_plugin::SharedHostLog,
        previous: Option<Arc<kage_plugin::PluginRuntime>>,
    ) -> Arc<kage_plugin::PluginRuntime> {
        let demo = kage_plugin::PackageSource {
            name: "demo".to_owned(),
            dir: workdir.join("demo"),
            grants: Vec::new(),
        };
        let runtime = kage_plugin::PluginRuntime::builder()
            .previous(previous)
            .packages(vec![demo])
            .build();
        Arc::new(runtime)
    }

    fn files(workdir: &Path) -> super::projects::Stamp {
        let module = std::fs::metadata(workdir.join("demo/modules/m.stav"));
        super::projects::Stamp {
            plugins: module.map_or(0, |meta| meta.len()),
            config: 0,
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    h.host
        .set_projects_for_test(super::projects::Projects::following(load, files));
    let cwd = dir.path().display().to_string();
    let attached = h.client.request(
        "_kage/ui/attach",
        serde_json::json!({"cwd": cwd, "attachId": 1, "sessionId": h.session}),
    );
    assert!(attached.unwrap()["commands"].as_array().unwrap().is_empty());
    let go = || {
        let request = serde_json::json!({
            "cwd": cwd, "sessionId": h.session, "name": "go", "args": "",
        });
        h.client.request("_kage/ui/command", request).unwrap()["text"].clone()
    };

    write_demo(dir.path(), Some("one"));
    h.host.follow_plugins();
    assert_eq!(go(), "one");
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < until, "the command was not announced");
        if let Ok(Inbound::Notification { method, params, .. }) =
            h.inbox.recv_timeout(Duration::from_millis(100))
            && method == "_kage/ui/update"
        {
            assert_eq!(params["commands"][0]["name"], "go");
            break;
        }
    }

    write_demo(dir.path(), Some("second"));
    h.host.follow_plugins();
    assert_eq!(go(), "second");

    write_demo(dir.path(), None);
    h.host.follow_plugins();
    assert_eq!(go(), "second");
}

/// An attach for an unknown session is refused.
#[test]
fn an_attach_for_an_unknown_session_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    let attach = |session: &str, id: u64| {
        h.client.request(
            "_kage/ui/attach",
            serde_json::json!({
                "cwd": dir.path().display().to_string(),
                "attachId": id,
                "sessionId": session,
            }),
        )
    };
    assert!(attach(&h.session, 1).is_ok());
    let unknown = attach("zz", 2);
    assert_eq!(unknown.unwrap_err().code, -32602);
}

#[test]
fn fork_at_an_entry_copies_through_it() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path();
    let source = two_turns(sessions);
    let h = serve(Vec::new(), sessions, sessions);
    let path = kage_session::find_by_prefix(sessions, &source)
        .unwrap()
        .unwrap();
    let ids: Vec<String> = kage_session::SessionReader::iter(&path)
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| matches!(entry, SessionEntry::Message(_)))
        .map(|entry| entry.id().to_string())
        .collect();
    let forked = h
        .client
        .request(
            "_kage/session/fork",
            serde_json::json!({"sessionId": source, "at": ids[1]}),
        )
        .unwrap();
    let copy = kage_session::find_by_prefix(sessions, forked["sessionId"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(kage_session::replay(&copy).unwrap().history.len(), 2);
}

#[test]
fn undo_is_refused_at_once_while_a_turn_runs_or_with_nothing_to_undo() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_paused(
        vec![Ok(ProviderEvent::MessageStart)],
        vec![Ok(ProviderEvent::MessageEnd {
            stop_reason: CoreStopReason::EndTurn,
            usage: TokenUsage::default(),
        })],
        vec![text_turn("titled")],
        dir.path(),
        dir.path(),
    );
    let undo = || {
        h.client.request(
            "_kage/session/undo",
            serde_json::json!({"sessionId": h.session}),
        )
    };
    let started = Instant::now();
    assert!(
        undo().is_err(),
        "an unrecorded idle session has nothing to undo"
    );
    let client = h.client.clone();
    let session = h.session.clone();
    let prompt = std::thread::spawn(move || {
        client.request(
            "session/prompt",
            serde_json::json!({"sessionId": session, "prompt": [{"type": "text", "text": "hi"}]}),
        )
    });
    until(|| h.host.busy());
    let refused = undo().unwrap_err();
    assert!(
        refused.message.contains("Cannot undo during a run"),
        "{}",
        refused.message
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "refusals answer at once"
    );
    h.release.send(()).unwrap();
    prompt.join().unwrap().unwrap();
}

#[test]
fn delete_needs_the_whole_session_id() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path();
    let closed = two_turns(sessions);
    let h = serve(Vec::new(), sessions, sessions);
    let delete = |id: &str| {
        h.client
            .request("_kage/session/delete", serde_json::json!({"sessionId": id}))
    };
    assert!(delete(&closed[..8]).is_err(), "a prefix deletes nothing");
    assert!(
        kage_session::find_by_prefix(sessions, &closed)
            .unwrap()
            .is_some()
    );
}

#[test]
fn a_user_shell_command_streams_to_the_session_and_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    let ran = h.client.request(
        "_kage/shell",
        serde_json::json!({"sessionId": h.session, "command": "echo shared"}),
    );
    assert_eq!(ran.unwrap(), serde_json::json!({}));
    let updates = updates_until(&h.inbox, &h.session, "_kage/shell");
    let mut last = updates.last().unwrap()["update"].clone();
    while last["finished"] != true {
        last = updates_until(&h.inbox, &h.session, "_kage/shell")
            .last()
            .unwrap()["update"]
            .clone();
    }
    assert_eq!(last["command"], "echo shared");
    assert_eq!(last["exitCode"], 0);
    assert!(
        last["output"].as_str().unwrap().contains("shared"),
        "{last}"
    );
}

#[test]
#[cfg(unix)]
fn a_client_that_attaches_mid_command_hears_it_running() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path();
    let source = two_turns(sessions);
    let h = serve(Vec::new(), sessions, sessions);
    let params = serde_json::json!({"sessionId": source, "cwd": sessions, "mcpServers": []});
    h.client.request("session/resume", params.clone()).unwrap();
    h.client
        .request(
            "_kage/shell",
            serde_json::json!({"sessionId": source, "command": "echo up; sleep 5"}),
        )
        .unwrap();
    loop {
        let updates = updates_until(&h.inbox, &source, "_kage/shell");
        if updates.last().unwrap()["update"]["tail"] == "up" {
            break;
        }
    }
    let c2 = h.connect();
    c2.client.request("session/load", params).unwrap();
    let running = updates_until(&c2.inbox, &source, "_kage/shell");
    let running = &running.last().unwrap()["update"];
    assert_eq!(running["command"], "echo up; sleep 5");
    assert_eq!(running["finished"], false);
    assert_eq!(running["tail"], "up");
    h.client
        .notify("session/cancel", serde_json::json!({"sessionId": source}))
        .unwrap();
    let finished = updates_until(&c2.inbox, &source, "_kage/shell");
    assert_eq!(finished.last().unwrap()["update"]["finished"], true);
}

#[test]
fn withdrawing_from_an_empty_queue_answers_with_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    let withdrawn = h
        .client
        .request(
            "_kage/prompt/withdraw",
            serde_json::json!({"sessionId": h.session, "delivery": "queue"}),
        )
        .unwrap();
    assert_eq!(withdrawn, serde_json::json!({"delivery": "queue"}));
}

/// A server the configuration names now joins an open idle session,
/// and leaves it once the configuration drops it; a server the session
/// was handed stays through both.
#[test]
fn a_configuration_change_brings_mcp_servers_in_line() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_with(
        vec![text_turn("ok")],
        dir.path(),
        dir.path(),
        true,
        Modalities::default(),
    );
    updates_until(&h.inbox, &h.session, "_kage/mcp_servers");
    let spec: McpSpec = serde_json::from_value(serde_json::json!({
        "command": "sh",
        "args": [editor_server(dir.path())],
    }))
    .unwrap();
    let names = |updates: &[serde_json::Value]| {
        updates.last().unwrap()["update"]["servers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|server| server["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let commander = h.host.engine.commander();
    commander.sync_mcp(
        h.id,
        kage_core::config::McpConfig {
            servers: BTreeMap::from([("ed".to_owned(), spec)]),
            ..Default::default()
        },
    );
    let added = updates_until(&h.inbox, &h.session, "_kage/mcp_servers");
    assert!(names(&added).contains(&"ed".to_owned()), "{added:?}");
    assert!(names(&added).contains(&"srv".to_owned()));
    commander.sync_mcp(h.id, kage_core::config::McpConfig::default());
    let removed = updates_until(&h.inbox, &h.session, "_kage/mcp_servers");
    assert!(!names(&removed).contains(&"ed".to_owned()), "{removed:?}");
}

#[test]
fn the_mcp_catalog_arrives_whole() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve_with(
        vec![text_turn("ok")],
        dir.path(),
        dir.path(),
        true,
        Modalities::default(),
    );
    let updates = updates_until(&h.inbox, &h.session, "_kage/mcp_servers");
    let servers = &updates.last().unwrap()["update"]["servers"];
    assert_eq!(servers[0]["name"], "srv");
    assert_eq!(servers[0]["prompts"][0]["name"], "p");
    let restarted = h.client.request(
        "_kage/mcp/restart",
        serde_json::json!({"sessionId": h.session, "server": "srv"}),
    );
    assert_eq!(restarted.unwrap(), serde_json::json!({}));
}

#[test]
fn withdrawing_a_pending_prompt_answers_the_requester_alone() {
    for delivery in ["queue", "steer"] {
        let dir = tempfile::tempdir().unwrap();
        let h = serve_paused(
            vec![Ok(ProviderEvent::MessageStart)],
            vec![Ok(ProviderEvent::MessageEnd {
                stop_reason: CoreStopReason::EndTurn,
                usage: TokenUsage::default(),
            })],
            vec![text_turn("titled")],
            dir.path(),
            dir.path(),
        );
        let first = prompt_async(&h.client, &h.session, "now");
        until(|| h.host.busy());
        let queued = prompt_async_with(&h.client, &h.session, "later", Some(delivery));
        let withdraw = || {
            h.client.request(
                "_kage/prompt/withdraw",
                serde_json::json!({"sessionId": h.session, "delivery": delivery}),
            )
        };
        let deadline = Instant::now() + WAIT;
        let withdrawn = loop {
            let withdrawn = withdraw().unwrap();
            if withdrawn.get("content").is_some() || Instant::now() > deadline {
                break withdrawn;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(withdrawn["content"][0]["text"], "later");
        let seen = drain_quiet(&h.inbox, &h.session);
        assert!(
            !seen
                .iter()
                .any(|u| u["update"]["sessionUpdate"] == "_kage/prompt_withdrawn"),
            "an answered withdraw is not broadcast"
        );
        h.release.send(()).unwrap();
        first.recv_timeout(WAIT).unwrap().unwrap();
        drop(queued);
    }
}

/// A spec the meta settings can apply to, with everything at its
/// default.
fn default_spec() -> SessionSpec {
    SessionSpec {
        checkpoints: None,
        id: SessionId::new(),
        model: "mock/m".to_owned(),
        cx: AgentContext::new("mock/m", ""),
        initial_usage: None,
        recorder: None,
        tools: builtin_registry(),
        gate: PermissionGate::new(PermissionsConfig::default()),
        loop_cfg: LoopConfig::default(),
        plugins: None,
        mcp: None,
        interactive: true,
        title: Some(crate::title::Style::default()),
        has_title: false,
        swarm: false,
        agents: Some(AgentSetup::from_options(
            AgentDefs::default(),
            &kage_core::options::OptionStore::default(),
            Background::Hold,
        )),
        shell: None,
    }
}

#[test]
fn session_meta_settings_reach_the_spec() {
    let meta = NewSessionMeta {
        kage: Some(NewSessionKage {
            background: Some(SessionBackground::Wake),
            permission_mode: Some("bypass".into()),
            no_record: false,
            system_prompt: Some("be terse".into()),
            opt: Some(SessionOpt {
                compaction_threshold: Some(0.5),
                compaction_reserve_tokens: Some(12_000),
                max_provider_retries: Some(2),
                thinking_level: Some("high".into()),
            }),
            max_output_tokens: Some(1_024),
            external_agent: None,
            model: None,
            sent_prompts: Vec::new(),
        }),
    };
    let settings = SessionSettings::of(Some(&meta), false).unwrap();
    assert_eq!(settings.system_prompt.as_deref(), Some("be terse"));
    let mut spec = default_spec();
    settings.apply(&mut spec);
    assert_eq!(spec.gate.mode(), PermissionMode::Bypass);
    assert!((spec.loop_cfg.compaction_threshold - 0.5).abs() < f32::EPSILON);
    assert_eq!(spec.loop_cfg.compaction_reserve_tokens, 12_000);
    assert_eq!(spec.loop_cfg.max_provider_retries, 2);
    assert_eq!(spec.cx.thinking_level, Some(ThinkingLevel::High));
    assert_eq!(spec.cx.max_output_tokens, Some(1_024));
    let agents = spec.agents.unwrap();
    assert_eq!(agents.background, Background::Wake);
}

#[test]
fn omitted_compaction_reserve_keeps_the_host_value() {
    let meta: NewSessionMeta = serde_json::from_value(serde_json::json!({
        "kage": { "opt": { "compactionThreshold": 0.5 } }
    }))
    .unwrap();
    let mut spec = default_spec();
    spec.loop_cfg.compaction_reserve_tokens = 24_000;
    SessionSettings::of(Some(&meta), false)
        .unwrap()
        .apply(&mut spec);
    assert_eq!(spec.loop_cfg.compaction_reserve_tokens, 24_000);
    assert!((spec.loop_cfg.compaction_threshold - 0.5).abs() < f32::EPSILON);
}

#[test]
fn explicit_compaction_reserve_preserves_zero_and_the_upper_bound() {
    for reserve in [0, u32::MAX] {
        let meta: NewSessionMeta = serde_json::from_value(serde_json::json!({
            "kage": { "opt": { "compactionReserveTokens": reserve } }
        }))
        .unwrap();
        let mut spec = default_spec();
        spec.loop_cfg.compaction_reserve_tokens = 24_000;
        let threshold = spec.loop_cfg.compaction_threshold;
        SessionSettings::of(Some(&meta), false)
            .unwrap()
            .apply(&mut spec);
        assert_eq!(spec.loop_cfg.compaction_reserve_tokens, reserve);
        assert!((spec.loop_cfg.compaction_threshold - threshold).abs() < f32::EPSILON);
    }
}

#[test]
fn a_session_without_meta_keeps_the_host_defaults() {
    let settings = SessionSettings::of(None, false).unwrap();
    let mut spec = default_spec();
    settings.apply(&mut spec);
    assert_eq!(spec.gate.mode(), PermissionMode::AcceptEdits);
    assert_eq!(spec.cx.max_output_tokens, None);
    assert_eq!(spec.agents.unwrap().background, Background::Hold);

    // A kage client's background agents wake it, as before the meta.
    let mut spec = default_spec();
    SessionSettings::of(None, true).unwrap().apply(&mut spec);
    assert_eq!(spec.agents.unwrap().background, Background::Wake);
    let mut spec = default_spec();
    SessionSettings::host_defaults(true).apply(&mut spec);
    assert_eq!(spec.agents.unwrap().background, Background::Wake);
}

#[test]
fn a_session_new_meta_sets_the_session_up() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(vec![text_turn("hi")], dir.path(), dir.path());
    initialize(&h.client);
    let params = serde_json::json!({
        "cwd": dir.path().display().to_string(),
        "mcpServers": [],
        "_meta": { "kage": {
            "permissionMode": "bypass",
            "background": "wake",
            "opt": { "thinkingLevel": "high" },
            "maxOutputTokens": 1_024,
        }},
    });
    let created = h.client.request("session/new", params).unwrap();
    let thinking = created["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["id"] == "thinking")
        .unwrap_or_else(|| panic!("thinking option in {created}"));
    assert_eq!(thinking["currentValue"], "high");
    let mode = created["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["id"] == "mode")
        .unwrap_or_else(|| panic!("mode option in {created}"));
    assert_eq!(mode["currentValue"], "bypass");
}

fn new_session_with_opt(
    opt: &serde_json::Value,
) -> Result<serde_json::Value, kage_jsonrpc::RpcError> {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(vec![text_turn("hi")], dir.path(), dir.path());
    initialize(&h.client);
    let params = serde_json::json!({
        "cwd": dir.path().display().to_string(),
        "mcpServers": [],
        "_meta": { "kage": { "opt": opt } },
    });
    h.client.request("session/new", params)
}

/// `session/new` accepts runnable explicit models even before they are listed.
#[test]
fn session_new_opens_on_the_model_the_client_names() {
    let current_model = |opened: &serde_json::Value| {
        opened["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["id"] == "model")
            .map(|option| option["currentValue"].clone())
            .unwrap()
    };
    for (asked, opened_on) in [
        ("mock/other", "mock/other"),
        ("mock/unlisted", "mock/unlisted"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let h = serve(vec![text_turn("hi")], dir.path(), dir.path());
        initialize(&h.client);
        let opened = h
            .client
            .request(
                "session/new",
                serde_json::json!({
                    "cwd": dir.path().display().to_string(),
                    "mcpServers": [],
                    "_meta": { "kage": { "model": asked } },
                }),
            )
            .unwrap();
        assert_eq!(current_model(&opened), opened_on, "{asked}");
    }
}

#[test]
fn out_of_range_session_opts_are_invalid_params() {
    for opt in [
        serde_json::json!({ "compactionThreshold": 1.5 }),
        serde_json::json!({ "compactionThreshold": -0.1 }),
        serde_json::json!({ "compactionReserveTokens": -1 }),
        serde_json::json!({ "compactionReserveTokens": i64::from(u32::MAX) + 1 }),
        serde_json::json!({ "maxProviderRetries": -1 }),
        serde_json::json!({ "maxProviderRetries": 11 }),
        serde_json::json!({ "thinkingLevel": "bogus" }),
    ] {
        let err = new_session_with_opt(&opt).unwrap_err();
        assert_eq!(err.code, -32602, "{opt}: {err}");
    }
}

#[test]
fn in_range_session_opts_are_accepted() {
    for opt in [
        serde_json::json!({ "compactionThreshold": 0.0, "maxProviderRetries": 0 }),
        serde_json::json!({ "compactionThreshold": 1.0, "maxProviderRetries": 10 }),
        serde_json::json!({ "compactionReserveTokens": 0 }),
        serde_json::json!({ "compactionReserveTokens": u32::MAX }),
        serde_json::json!({ "thinkingLevel": "auto" }),
        serde_json::json!({ "thinkingLevel": "default" }),
    ] {
        new_session_with_opt(&opt).unwrap_or_else(|e| panic!("{opt}: {e}"));
    }
}

#[cfg(target_os = "linux")]
// The creator's open stays unresolved, as while a creation response is in
// flight, until the test resolves or drops the returned ticket.
fn external_race_fixture() -> (
    tempfile::TempDir,
    Arc<Host>,
    Arc<CliAcpAgent>,
    Arc<CliAcpAgent>,
    external::OpenTicket,
) {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockProvider::sequence(vec![]);
    let host = test_host(
        Arc::new(Listed::of(mock)),
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
        false,
        false,
    );
    let peer = || {
        let (peer, _, _) = kage_jsonrpc::connect(std::io::empty(), std::io::sink());
        peer.into()
    };
    let owner = Arc::new(CliAcpAgent::new(Arc::clone(&host), peer()));
    let other = Arc::new(CliAcpAgent::new(Arc::clone(&host), peer()));
    let (session, created) = external_race_session(dir.path(), &owner);
    lock(&host.external).insert("external".into(), session);
    lock(&owner.ids).external.insert("external".into());
    (dir, host, owner, other, created)
}

#[cfg(target_os = "linux")]
#[test]
fn attaching_an_external_session_forgets_stale_connection_claims() {
    let (_dir, _host, _owner, other, _created) = external_race_fixture();
    lock(&other.ids).external.insert("terminated".into());
    let receipt = other.attach_external("external", &[], None, false).unwrap();
    let ids = lock(&other.ids);
    assert!(!ids.external.contains("terminated"));
    assert!(ids.external.contains("external"));
    drop(ids);
    drop(receipt);
}

#[cfg(target_os = "linux")]
fn external_race_session(
    dir: &Path,
    owner: &CliAcpAgent,
) -> (Arc<external::External>, external::OpenTicket) {
    let config = kage_core::config::AcpAgent {
        command: "python3".into(),
        args: vec![
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/external_acp.py")
                .to_string_lossy()
                .into_owned(),
        ],
        env: BTreeMap::new(),
        ..kage_core::config::AcpAgent::default()
    };
    external::External::start(
        &owner.host.lifecycles,
        external::Launch {
            id: "external".into(),
            name: "fake",
            cwd: dir.to_str().unwrap(),
            config: &config,
            env: Environment::inherit(),
            owner: owner.connection,
            peer: owner.peer.clone(),
            record: None,
            restore: None,
        },
    )
    .unwrap()
}

#[cfg(target_os = "linux")]
fn wait_until_external_locked(host: &Host) -> bool {
    let deadline = Instant::now() + WAIT;
    while host.external.try_lock().is_ok() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::yield_now();
    }
    true
}

#[cfg(target_os = "linux")]
#[test]
fn external_attach_before_last_close_keeps_session_alive() {
    let (_dir, host, owner, other, _created) = external_race_fixture();
    let ids = lock(&other.ids);
    std::thread::scope(|scope| {
        let attaching = scope.spawn(|| other.attach_external("external", &[], None, false));
        if !wait_until_external_locked(&host) {
            drop(ids);
            panic!("operation did not lock external sessions");
        }
        let closing = scope.spawn(|| {
            owner.close_session(CloseSessionRequest {
                session_id: "external".into(),
            })
        });
        drop(ids);
        attaching.join().unwrap().unwrap().unwrap()();
        closing.join().unwrap().unwrap();
    });
    assert!(lock(&host.external).contains_key("external"));
    assert!(other.external_session("external").is_some());
    other.disconnect_external();
    assert!(lock(&host.external).is_empty());
    owner.detach();
    other.detach();
}

#[cfg(target_os = "linux")]
#[test]
fn external_attach_blocked_by_disconnect_does_not_leak_attachment() {
    let (_dir, host, owner, other, _created) = external_race_fixture();
    let ids = lock(&other.ids);
    std::thread::scope(|scope| {
        let attaching = scope.spawn(|| other.attach_external("external", &[], None, false));
        if !wait_until_external_locked(&host) {
            drop(ids);
            panic!("operation did not lock external sessions");
        }
        let disconnecting = scope.spawn(|| other.disconnect_external());
        let deadline = Instant::now() + WAIT;
        while !other.disconnecting.load(Ordering::SeqCst) {
            if Instant::now() >= deadline {
                drop(ids);
                panic!("disconnect did not start");
            }
            std::thread::yield_now();
        }
        drop(ids);
        let error = attaching
            .join()
            .unwrap()
            .err()
            .expect("attachment succeeded");
        assert!(error.message.contains("disconnecting"));
        disconnecting.join().unwrap();
    });
    assert!(lock(&other.ids).external.is_empty());
    owner.disconnect_external();
    assert!(lock(&host.external).is_empty());
    owner.detach();
    other.detach();
}

#[cfg(target_os = "linux")]
#[test]
fn external_last_close_before_attach_removes_session() {
    let (_dir, host, owner, other, _created) = external_race_fixture();
    owner
        .close_session(CloseSessionRequest {
            session_id: "external".into(),
        })
        .unwrap();
    assert!(lock(&host.external).is_empty());
    assert!(
        other
            .attach_external("external", &[], None, false)
            .unwrap()
            .is_none()
    );
    assert!(lock(&other.ids).external.is_empty());
    owner.detach();
    other.detach();
}

#[cfg(target_os = "linux")]
#[test]
fn external_close_and_reattach_same_connection_are_ordered() {
    let (_dir, host, owner, other, _created) = external_race_fixture();
    other
        .attach_external("external", &[], None, false)
        .unwrap()
        .unwrap()();
    let ids = lock(&owner.ids);
    std::thread::scope(|scope| {
        let closing = scope.spawn(|| {
            owner.close_session(CloseSessionRequest {
                session_id: "external".into(),
            })
        });
        if !wait_until_external_locked(&host) {
            drop(ids);
            panic!("operation did not lock external sessions");
        }
        let attaching = scope.spawn(|| owner.attach_external("external", &[], None, false));
        drop(ids);
        closing.join().unwrap().unwrap();
        attaching.join().unwrap().unwrap().unwrap()();
    });
    let session = owner.external_session("external").unwrap();
    assert!(session.register_prompt(owner.connection).is_ok());
    owner.detach();
    other.detach();
}

#[cfg(target_os = "linux")]
struct DelayedPromptAgent {
    inner: Arc<CliAcpAgent>,
    entered: mpsc::Sender<bool>,
    release: Mutex<Option<mpsc::Receiver<()>>>,
}

#[cfg(target_os = "linux")]
impl Agent for DelayedPromptAgent {
    fn initialize(&self, req: InitializeRequest) -> InitializeResponse {
        self.inner.initialize(req)
    }

    fn new_session(&self, req: NewSessionRequest) -> Result<NewSessionResponse, RpcError> {
        self.inner.new_session(req)
    }

    fn prepare_prompt(
        &self,
        req: &PromptRequest,
    ) -> Result<Option<Box<dyn std::any::Any + Send>>, RpcError> {
        self.inner.prepare_prompt(req)
    }

    fn prompt_prepared(
        &self,
        req: PromptRequest,
        ctx: &PromptContext,
        prepared: Option<Box<dyn std::any::Any + Send>>,
    ) -> Result<PromptResponse, RpcError> {
        let release = lock(&self.release).take();
        if let Some(release) = release {
            self.entered.send(prepared.is_some()).unwrap();
            release.recv_timeout(WAIT).unwrap();
        }
        self.inner.prompt_prepared(req, ctx, prepared)
    }

    fn prompt(&self, req: PromptRequest, ctx: &PromptContext) -> Result<PromptResponse, RpcError> {
        self.inner.prompt(req, ctx)
    }

    fn cancel(&self, session_id: &str) {
        self.inner.cancel(session_id);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn saturated_external_session_leaves_workers_for_another_session() {
    let (dir, host, owner, other, _created) = external_race_fixture();
    let session = owner.external_session("external").unwrap();
    session
        .attach_open(owner.connection, owner.peer.clone())
        .unwrap()
        .announce();
    let (independent, _independent_created) = external_race_session(dir.path(), &owner);
    independent
        .attach_open(owner.connection, owner.peer.clone())
        .unwrap()
        .announce();
    lock(&host.external).insert("independent".into(), independent);
    lock(&owner.ids).external.insert("independent".into());

    let (srv_r, cli_w) = std::io::pipe().unwrap();
    let (cli_r, srv_w) = std::io::pipe().unwrap();
    let agent = Arc::clone(&owner);
    let (entered, _entered_rx) = mpsc::channel();
    std::thread::spawn(move || {
        kage_acp::agent::serve_agent(BufReader::new(srv_r), srv_w, |_| DelayedPromptAgent {
            inner: agent,
            entered,
            release: Mutex::new(None),
        })
        .unwrap();
    });
    let (client, _inbox, _reader) = kage_jsonrpc::connect(BufReader::new(cli_r), cli_w);
    let pending: Vec<_> = (0..16)
        .map(|_| prompt_async(&client, "external", "wait"))
        .collect();
    let deadline = Instant::now() + WAIT;
    loop {
        match session.register_prompt(owner.connection) {
            Ok(ticket) => drop(ticket),
            Err(_) => break,
        }
        assert!(Instant::now() < deadline, "external admission did not fill");
        std::thread::yield_now();
    }
    let rejected = client.request(
        "session/prompt",
        serde_json::json!({"sessionId":"external", "prompt":[{"type":"text", "text":"extra"}]}),
    );
    assert!(
        rejected
            .unwrap_err()
            .message
            .contains("too many external prompts")
    );
    let result = prompt_async(&client, "independent", "hello")
        .recv_timeout(WAIT)
        .unwrap()
        .unwrap();
    assert_eq!(result["stopReason"], "end_turn");

    owner.cancel("external");
    for response in pending {
        assert_eq!(
            response.recv_timeout(WAIT).unwrap().unwrap()["stopReason"],
            "cancelled"
        );
    }
    owner.detach();
    other.detach();
}

#[cfg(target_os = "linux")]
fn delayed_external_prompt_test(reattach: bool) {
    let (_dir, _host, owner, other, _created) = external_race_fixture();
    owner
        .external_session("external")
        .unwrap()
        .attach_open(owner.connection, owner.peer.clone())
        .unwrap()
        .announce();
    if reattach {
        other
            .attach_external("external", &[], None, false)
            .unwrap()
            .unwrap()();
    }
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (srv_r, cli_w) = std::io::pipe().unwrap();
    let (cli_r, srv_w) = std::io::pipe().unwrap();
    let inner = Arc::clone(&owner);
    std::thread::spawn(move || {
        kage_acp::agent::serve_agent(BufReader::new(srv_r), srv_w, |_| DelayedPromptAgent {
            inner,
            entered: entered_tx,
            release: Mutex::new(Some(release_rx)),
        })
        .unwrap();
    });
    let (client, _inbox, _reader) = kage_jsonrpc::connect(BufReader::new(cli_r), cli_w);
    let params =
        |text| serde_json::json!({"sessionId":"external", "prompt":[{"type":"text", "text":text}]});
    let (done_tx, done_rx) = mpsc::channel();
    let requester = client.clone();
    std::thread::spawn(move || {
        done_tx
            .send(requester.request("session/prompt", params("wait")))
            .unwrap();
    });
    assert!(
        entered_rx.recv_timeout(WAIT).unwrap(),
        "external prompt was not prepared at dispatch"
    );
    if reattach {
        owner
            .close_session(CloseSessionRequest {
                session_id: "external".into(),
            })
            .unwrap();
        owner
            .attach_external("external", &[], None, false)
            .unwrap()
            .unwrap()();
    } else {
        owner.cancel("external");
    }
    release_tx.send(()).unwrap();
    let result = done_rx.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(result["stopReason"], "cancelled");
    let result = client.request("session/prompt", params("next")).unwrap();
    assert_eq!(result["stopReason"], "end_turn");
    owner.detach();
    other.detach();
}

#[cfg(target_os = "linux")]
#[test]
fn dispatch_prepared_external_prompt_does_not_cross_reattachment() {
    delayed_external_prompt_test(true);
}

#[cfg(target_os = "linux")]
#[test]
fn dispatch_prepared_external_prompt_is_cancelled_before_worker_runs() {
    delayed_external_prompt_test(false);
}

#[test]
fn native_prompt_preparation_defaults_to_normal_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(vec![text_turn("native ok")], dir.path(), dir.path());
    let peer = || {
        let (peer, _, _) = kage_jsonrpc::connect(std::io::empty(), std::io::sink());
        peer.into()
    };
    let agent = CliAcpAgent::new(Arc::clone(&h.host), peer());
    let req: PromptRequest = serde_json::from_value(serde_json::json!({
        "sessionId": h.session, "prompt": [{"type":"text", "text":"hello"}]
    }))
    .unwrap();
    assert!(agent.prepare_prompt(&req).unwrap().is_none());
    let result = h
        .client
        .request("session/prompt", serde_json::to_value(req).unwrap())
        .unwrap();
    assert_eq!(result["stopReason"], "end_turn");
}

#[cfg(target_os = "linux")]
fn external_receipt_prompt(
    session: &external::External,
    owner: u64,
    text: &str,
) -> Result<PromptResponse, RpcError> {
    let req: PromptRequest = serde_json::from_value(serde_json::json!({
        "sessionId": "external", "prompt": [{"type": "text", "text": text}]
    }))
    .unwrap();
    session.prompt(session.register_prompt(owner).unwrap(), req)
}

#[cfg(target_os = "linux")]
fn pending_external_receipt_prompt(
    session: &Arc<external::External>,
    owner: u64,
    text: &str,
) -> mpsc::Receiver<Result<PromptResponse, RpcError>> {
    let req: PromptRequest = serde_json::from_value(serde_json::json!({
        "sessionId": "external", "prompt": [{"type": "text", "text": text}]
    }))
    .unwrap();
    let ticket = session.register_prompt(owner).unwrap();
    let session = Arc::clone(session);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(session.prompt(ticket, req));
    });
    rx
}

#[cfg(target_os = "linux")]
#[test]
fn prepared_external_prompt_waits_for_receipt_and_cancellation_prevents_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("agent.py");
    let marker = dir.path().join("prompts");
    std::fs::write(
        &script,
        r"
import json, os, sys
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get('method')
    if method == 'initialize':
        result = {'protocolVersion': 1, 'agentCapabilities': {}}
    elif method == 'session/new':
        result = {'sessionId': 'upstream'}
    elif method == 'session/prompt':
        with open(os.environ['PROMPT_MARKER'], 'a') as f:
            f.write(msg['params']['prompt'][0]['text'] + '\n')
        result = {'stopReason': 'end_turn'}
    else:
        continue
    print(json.dumps({'jsonrpc': '2.0', 'id': msg['id'], 'result': result}), flush=True)
",
    )
    .unwrap();
    let mock = MockProvider::sequence(vec![]);
    let host = test_host(
        Arc::new(Listed::of(mock)),
        dir.path().into(),
        dir.path().into(),
        false,
        false,
    );
    let (peer, _, _) = kage_jsonrpc::connect(std::io::empty(), std::io::sink());
    let owner = CliAcpAgent::new(Arc::clone(&host), peer.into());
    let config = kage_core::config::AcpAgent {
        command: "python3".into(),
        args: vec![script.to_string_lossy().into_owned()],
        env: BTreeMap::from([(
            "PROMPT_MARKER".into(),
            marker.to_string_lossy().into_owned(),
        )]),
        ..kage_core::config::AcpAgent::default()
    };
    let (session, receipt) = external::External::start(
        &host.lifecycles,
        external::Launch {
            id: "external".into(),
            name: "fake",
            cwd: dir.path().to_str().unwrap(),
            config: &config,
            env: Environment::inherit(),
            owner: owner.connection,
            peer: owner.peer.clone(),
            record: None,
            restore: None,
        },
    )
    .unwrap();
    lock(&host.external).insert("external".into(), Arc::clone(&session));
    lock(&owner.ids).external.insert("external".into());

    let pending = pending_external_receipt_prompt(&session, owner.connection, "after receipt");
    assert!(matches!(
        pending.recv_timeout(Duration::from_millis(200)),
        Err(RecvTimeoutError::Timeout)
    ));
    assert!(!marker.exists(), "prompt dispatched before receipt");
    receipt.announce();
    assert!(pending.recv_timeout(WAIT).unwrap().is_ok());
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "after receipt\n");

    let (peer, _, _) = kage_jsonrpc::connect(std::io::empty(), std::io::sink());
    let other = CliAcpAgent::new(Arc::clone(&host), peer.into());
    let receipt = other
        .attach_external("external", &[], None, false)
        .unwrap()
        .unwrap();
    let pending = pending_external_receipt_prompt(&session, other.connection, "cancelled");
    assert!(matches!(
        pending.recv_timeout(Duration::from_millis(200)),
        Err(RecvTimeoutError::Timeout)
    ));
    other.cancel("external");
    assert_eq!(
        pending.recv_timeout(WAIT).unwrap().unwrap().stop_reason,
        kage_acp::acp::StopReason::Cancelled
    );
    receipt();
    assert!(external_receipt_prompt(&session, other.connection, "next").is_ok());
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap(),
        "after receipt\nnext\n"
    );
    owner.detach();
    other.detach();
}

#[cfg(target_os = "linux")]
#[test]
fn external_concurrent_open_receipts_survive_reverse_response_order() {
    let (_dir, _host, owner, other, _created) = external_race_fixture();
    let session = owner.external_session("external").unwrap();
    let (first_tx, first_rx) = mpsc::channel();
    let (second_tx, second_rx) = mpsc::channel();
    std::thread::scope(|scope| {
        let other = &other;
        scope.spawn(move || {
            first_tx
                .send(
                    other
                        .attach_external("external", &[], None, false)
                        .unwrap()
                        .unwrap(),
                )
                .unwrap();
        });
        scope.spawn(move || {
            second_tx
                .send(
                    other
                        .attach_external("external", &[], None, false)
                        .unwrap()
                        .unwrap(),
                )
                .unwrap();
        });
    });
    let first = first_rx.recv_timeout(WAIT).unwrap();
    let second = second_rx.recv_timeout(WAIT).unwrap();
    let before = pending_external_receipt_prompt(&session, other.connection, "before");
    assert!(matches!(
        before.recv_timeout(Duration::from_millis(100)),
        Err(RecvTimeoutError::Timeout)
    ));
    // The second response completes before the first.
    second();
    assert!(before.recv_timeout(WAIT).unwrap().is_ok());
    assert!(external_receipt_prompt(&session, other.connection, "after").is_ok());
    first();
    assert!(external_receipt_prompt(&session, other.connection, "again").is_ok());
    owner.detach();
    other.detach();
}

#[cfg(target_os = "linux")]
#[test]
fn external_failed_open_releases_the_connection_claim_and_last_session() {
    let (_dir, host, owner, other, _created) = external_race_fixture();
    let session = owner.external_session("external").unwrap();
    drop(
        other
            .attach_external("external", &[], None, false)
            .unwrap()
            .unwrap(),
    );
    assert!(!lock(&other.ids).external.contains("external"));
    assert!(!session.owners().contains(&other.connection));
    assert!(lock(&host.external).contains_key("external"));

    let first = other
        .attach_external("external", &[], None, false)
        .unwrap()
        .unwrap();
    let second = other
        .attach_external("external", &[], None, false)
        .unwrap()
        .unwrap();
    drop(first);
    assert!(lock(&other.ids).external.contains("external"));
    owner
        .close_session(CloseSessionRequest {
            session_id: "external".into(),
        })
        .unwrap();
    assert!(lock(&host.external).contains_key("external"));
    let unwound = std::thread::spawn(move || {
        let _second = second;
        panic!("injected open worker panic");
    })
    .join();
    assert!(unwound.is_err());
    assert!(!lock(&other.ids).external.contains("external"));
    assert!(lock(&host.external).is_empty());
    owner.detach();
    other.detach();
}

#[cfg(target_os = "linux")]
#[test]
fn external_dropped_and_stale_receipts_do_not_announce_replacement() {
    let (_dir, _host, owner, other, _created) = external_race_fixture();
    let session = owner.external_session("external").unwrap();
    let stale = session
        .attach_open(owner.connection, owner.peer.clone())
        .unwrap();
    let dropped = session
        .attach_open(owner.connection, owner.peer.clone())
        .unwrap();
    drop(dropped);
    let dropped_prompt = pending_external_receipt_prompt(&session, owner.connection, "dropped");
    assert!(matches!(
        dropped_prompt.recv_timeout(Duration::from_millis(100)),
        Err(RecvTimeoutError::Timeout)
    ));
    owner.cancel("external");
    assert_eq!(
        dropped_prompt
            .recv_timeout(WAIT)
            .unwrap()
            .unwrap()
            .stop_reason,
        kage_acp::acp::StopReason::Cancelled
    );

    // Keep the process alive while replacing the owner's attachment.
    let other_receipt = other
        .attach_external("external", &[], None, false)
        .unwrap()
        .unwrap();
    other_receipt();
    owner
        .close_session(CloseSessionRequest {
            session_id: "external".into(),
        })
        .unwrap();
    let replacement = owner
        .attach_external("external", &[], None, false)
        .unwrap()
        .unwrap();
    stale.announce();
    let pending = pending_external_receipt_prompt(&session, owner.connection, "stale");
    assert!(matches!(
        pending.recv_timeout(Duration::from_millis(100)),
        Err(RecvTimeoutError::Timeout)
    ));
    replacement();
    assert!(pending.recv_timeout(WAIT).unwrap().is_ok());
    assert!(external_receipt_prompt(&session, owner.connection, "replacement").is_ok());
    owner.detach();
    other.detach();
}

#[cfg(target_os = "linux")]
#[test]
fn external_stale_receipt_does_not_announce_replaced_session() {
    let (dir, host, owner, other, _created) = external_race_fixture();
    let old = owner.external_session("external").unwrap();
    let stale = owner
        .attach_external("external", &[], None, false)
        .unwrap()
        .unwrap();
    owner
        .close_session(CloseSessionRequest {
            session_id: "external".into(),
        })
        .unwrap();
    let (replacement, _replacement_created) = external_race_session(dir.path(), &owner);
    assert!(
        lock(&host.external)
            .insert("external".into(), Arc::clone(&replacement))
            .is_none()
    );
    let receipt = owner
        .attach_external("external", &[], None, false)
        .unwrap()
        .unwrap();
    stale();
    let pending = pending_external_receipt_prompt(&replacement, owner.connection, "stale");
    assert!(matches!(
        pending.recv_timeout(Duration::from_millis(100)),
        Err(RecvTimeoutError::Timeout)
    ));
    receipt();
    assert!(pending.recv_timeout(WAIT).unwrap().is_ok());
    assert!(external_receipt_prompt(&replacement, owner.connection, "replacement").is_ok());
    assert!(!old.detach(owner.connection));
    owner.detach();
    other.detach();
    assert!(lock(&host.external).is_empty());
}

#[test]
fn native_new_session_with_receipt_preserves_legacy_announcement() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(vec![], dir.path(), dir.path());
    let (peer, _, _) = kage_jsonrpc::connect(std::io::empty(), std::io::sink());
    let agent = CliAcpAgent::new(Arc::clone(&h.host), peer.into());
    let (response, receipt) = agent
        .new_session_with_receipt(NewSessionRequest {
            cwd: dir.path().to_string_lossy().into_owned(),
            mcp_servers: vec![],
            meta: None,
        })
        .unwrap();
    assert!(receipt.is_none());
    agent.session_announced(&response.session_id);
    agent.detach();
}

/// Forwards to a host connection, holding the first resume and the first
/// close worker until released.
#[cfg(target_os = "linux")]
struct FencedAgent {
    inner: Arc<CliAcpAgent>,
    resume_entered: mpsc::Sender<()>,
    resume_release: Mutex<Option<mpsc::Receiver<()>>>,
    close_release: Mutex<Option<mpsc::Receiver<()>>>,
}

#[cfg(target_os = "linux")]
impl Agent for FencedAgent {
    fn initialize(&self, req: InitializeRequest) -> InitializeResponse {
        self.inner.initialize(req)
    }

    fn new_session(&self, req: NewSessionRequest) -> Result<NewSessionResponse, RpcError> {
        self.inner.new_session(req)
    }

    fn prepare_prompt(
        &self,
        req: &PromptRequest,
    ) -> Result<Option<Box<dyn std::any::Any + Send>>, RpcError> {
        self.inner.prepare_prompt(req)
    }

    fn prompt_prepared(
        &self,
        req: PromptRequest,
        ctx: &PromptContext,
        prepared: Option<Box<dyn std::any::Any + Send>>,
    ) -> Result<PromptResponse, RpcError> {
        self.inner.prompt_prepared(req, ctx, prepared)
    }

    fn prompt(&self, req: PromptRequest, ctx: &PromptContext) -> Result<PromptResponse, RpcError> {
        self.inner.prompt(req, ctx)
    }

    fn cancel(&self, session_id: &str) {
        self.inner.cancel(session_id);
    }

    fn close_session(&self, req: CloseSessionRequest) -> Result<CloseSessionResponse, RpcError> {
        self.inner.close_session(req)
    }

    fn fence_close(&self, req: &CloseSessionRequest) -> Option<Box<dyn std::any::Any + Send>> {
        self.inner.fence_close(req)
    }

    fn close_session_fenced(
        &self,
        req: CloseSessionRequest,
        fence: Option<Box<dyn std::any::Any + Send>>,
    ) -> Result<CloseSessionResponse, RpcError> {
        let release = lock(&self.close_release).take();
        if let Some(release) = release {
            release.recv_timeout(WAIT).unwrap();
        }
        self.inner.close_session_fenced(req, fence)
    }

    fn prepare_resume(&self, req: &ResumeSessionRequest) -> Option<Box<dyn std::any::Any + Send>> {
        self.inner.prepare_resume(req)
    }

    fn resume_session_prepared(
        &self,
        req: ResumeSessionRequest,
        ctx: &PromptContext,
        prepared: Option<Box<dyn std::any::Any + Send>>,
    ) -> kage_acp::agent::OpenResult<ResumeSessionResponse> {
        let release = lock(&self.resume_release).take();
        if let Some(release) = release {
            self.resume_entered.send(()).unwrap();
            release.recv_timeout(WAIT).unwrap();
        }
        self.inner.resume_session_prepared(req, ctx, prepared)
    }
}

/// A close dispatched after a native resume waits for the resume to
/// finish and then closes what it opened, instead of failing on an
/// unknown session and leaving the resume attached.
#[cfg(target_os = "linux")]
#[test]
fn a_native_close_waits_for_a_resume_dispatched_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let session = record(
        dir.path(),
        &cwd,
        "mock/m",
        1,
        &[message(Role::User, vec![text("hello")], None)],
    );
    let host = test_host(
        Arc::new(Listed::of(MockProvider::sequence(vec![]))),
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
        false,
        false,
    );
    let (peer, _, _) = kage_jsonrpc::connect(std::io::empty(), std::io::sink());
    let agent = Arc::new(CliAcpAgent::new(Arc::clone(&host), peer.into()));
    let (entered_tx, entered) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let (mut wire, rx) = serve_raw(FencedAgent {
        inner: Arc::clone(&agent),
        resume_entered: entered_tx,
        resume_release: Mutex::new(Some(release_rx)),
        close_release: Mutex::new(None),
    });
    writeln!(
        wire,
        "{}\n{}",
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"session/resume","params":{"sessionId":session,"cwd":cwd,"mcpServers":[]}}),
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"session/close","params":{"sessionId":session}}),
    )
    .unwrap();
    entered.recv_timeout(WAIT).unwrap();
    assert!(
        rx.recv_timeout(Duration::from_millis(200)).is_err(),
        "the close waits for the resume"
    );
    release.send(()).unwrap();
    let mut answers = [
        rx.recv_timeout(WAIT).unwrap(),
        rx.recv_timeout(WAIT).unwrap(),
    ];
    answers.sort_by_key(|(id, _)| *id);
    assert!(answers[0].1["result"].is_object(), "{}", answers[0].1);
    assert_eq!(
        answers[1].1["result"],
        serde_json::json!({}),
        "{}",
        answers[1].1
    );
    assert!(lock(&agent.ids).by_client.is_empty());
    assert!(lock(&agent.ids).opening.is_empty());
    drop(wire);
    agent.detach();
}

/// Serves `agent` and returns a raw writer and a reader of responses by id,
/// so tests control the exact order of messages on the wire.
#[cfg(target_os = "linux")]
fn serve_raw(
    agent: FencedAgent,
) -> (
    std::io::PipeWriter,
    mpsc::Receiver<(u64, serde_json::Value)>,
) {
    let (srv_r, cli_w) = std::io::pipe().unwrap();
    let (cli_r, srv_w) = std::io::pipe().unwrap();
    std::thread::spawn(move || {
        let _ = kage_acp::agent::serve_agent(BufReader::new(srv_r), srv_w, |_| agent);
    });
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(cli_r).lines() {
            let Ok(line) = line else { break };
            let value: serde_json::Value = serde_json::from_str(&line).unwrap();
            if let Some(id) = value["id"].as_u64() {
                let _ = tx.send((id, value));
            }
        }
    });
    (cli_w, rx)
}

#[cfg(target_os = "linux")]
#[test]
fn external_close_fences_a_prompt_dispatched_after_it() {
    let (_dir, host, owner, other, _created) = external_race_fixture();
    other
        .attach_external("external", &[], None, false)
        .unwrap()
        .unwrap()();
    let session = owner.external_session("external").unwrap();
    session
        .attach_open(owner.connection, owner.peer.clone())
        .unwrap()
        .announce();
    let (entered, _) = mpsc::channel();
    let (release, close_release) = mpsc::channel();
    let (mut wire, rx) = serve_raw(FencedAgent {
        inner: Arc::clone(&owner),
        resume_entered: entered,
        resume_release: Mutex::new(None),
        close_release: Mutex::new(Some(close_release)),
    });
    writeln!(
        wire,
        "{}\n{}",
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"session/close","params":{"sessionId":"external"}}),
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":"external","prompt":[{"type":"text","text":"late"}]}}),
    )
    .unwrap();
    // The close worker is held, so only the dispatch-time fence can stop
    // the prompt from reaching the session.
    let (id, prompt) = rx.recv_timeout(WAIT).unwrap();
    assert_eq!(id, 2);
    assert_eq!(prompt["error"]["code"], -32602, "{prompt}");
    release.send(()).unwrap();
    let (id, close) = rx.recv_timeout(WAIT).unwrap();
    assert_eq!(id, 1);
    assert_eq!(close["result"], serde_json::json!({}));
    assert!(!session.owners().contains(&owner.connection));
    assert!(lock(&host.external).contains_key("external"));
    drop(wire);
    owner.detach();
    other.detach();
}

#[cfg(target_os = "linux")]
#[test]
fn external_close_fences_a_resume_dispatched_before_it() {
    let (_dir, host, owner, other, _created) = external_race_fixture();
    let session = owner.external_session("external").unwrap();
    let (entered_tx, entered) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let (close, close_release) = mpsc::channel();
    let (mut wire, rx) = serve_raw(FencedAgent {
        inner: Arc::clone(&other),
        resume_entered: entered_tx,
        resume_release: Mutex::new(Some(release_rx)),
        close_release: Mutex::new(Some(close_release)),
    });
    writeln!(
        wire,
        "{}\n{}",
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"session/resume","params":{"sessionId":"external","cwd":"/","mcpServers":[]}}),
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"session/close","params":{"sessionId":"external"}}),
    )
    .unwrap();
    entered.recv_timeout(WAIT).unwrap();
    // The close worker is held, so only the dispatch-time fence can stop
    // the resume from attaching.
    release.send(()).unwrap();
    let (id, resume) = rx.recv_timeout(WAIT).unwrap();
    assert_eq!(id, 1);
    assert!(resume["error"].is_object(), "{resume}");
    close.send(()).unwrap();
    let (id, closed) = rx.recv_timeout(WAIT).unwrap();
    assert_eq!(id, 2);
    assert_eq!(closed["result"], serde_json::json!({}), "{closed}");
    assert!(!session.owners().contains(&other.connection));
    assert!(lock(&other.ids).external.is_empty());
    assert!(lock(&other.ids).opening.is_empty());
    assert!(lock(&host.external).contains_key("external"));
    drop(wire);
    owner.detach();
    other.detach();
}

/// Runs `test` again in a child with its own user config naming the
/// external `fake` agent, whose history lives in `history`.
#[cfg(target_os = "linux")]
fn run_external_restore_test_in_child(test: &str) {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config/kage");
    std::fs::create_dir_all(&config).unwrap();
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/external_acp_restore.py");
    let contents = format!(
        "acp.agents.fake.command = \"python3\"\n\
                 acp.agents.fake.args = [{}]\n\
                 acp.agents.fake.env.HISTORY_FILE = {}\n",
        serde_json::to_string(script.to_str().unwrap()).unwrap(),
        serde_json::to_string(dir.path().join("history.json").to_str().unwrap()).unwrap(),
    );
    std::fs::write(config.join("kage.config.stav"), contents).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir.path())
        .env("TMPDIR", dir.path())
        .env("TMPPREFIX", dir.path().join("zsh"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .env("XDG_STATE_HOME", dir.path().join("state"))
        .env("XDG_CACHE_HOME", dir.path().join("cache"))
        .env("XDG_RUNTIME_DIR", dir.path().join("runtime"))
        .env("XDG_CONFIG_DIRS", dir.path().join("config-dirs"))
        .env("XDG_DATA_DIRS", dir.path().join("data-dirs"))
        .env("KAGE_TEST_EXTERNAL_CHILD", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "child failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}

/// A client over the native transport, with responses by id and the texts
/// of the updates it received, in order.
#[cfg(target_os = "linux")]
struct NativeClient {
    wire: std::io::PipeWriter,
    replies: mpsc::Receiver<serde_json::Value>,
    texts: Arc<Mutex<Vec<String>>>,
    next: u64,
}

#[cfg(target_os = "linux")]
impl NativeClient {
    fn serve(host: &Arc<Host>) -> Self {
        let (srv_r, wire) = std::io::pipe().unwrap();
        let (cli_r, srv_w) = std::io::pipe().unwrap();
        let running = Arc::clone(host);
        std::thread::spawn(move || {
            let _ = running.serve_native(BufReader::new(srv_r), srv_w);
        });
        let (tx, replies) = mpsc::channel();
        let texts = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&texts);
        std::thread::spawn(move || {
            for line in BufReader::new(cli_r).lines() {
                let Ok(line) = line else { break };
                let value: serde_json::Value = serde_json::from_str(&line).unwrap();
                if value["method"] == "session/update"
                    && let Some(text) = value["params"]["update"]["content"]["text"].as_str()
                {
                    lock(&seen).push(text.to_owned());
                } else if value.get("id").is_some() && value.get("method").is_none() {
                    let _ = tx.send(value);
                }
            }
        });
        Self {
            wire,
            replies,
            texts,
            next: 0,
        }
    }

    fn request(&mut self, method: &str, params: serde_json::Value) -> serde_json::Value {
        self.next += 1;
        let id = self.next;
        let mut message = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method});
        message["params"] = params;
        writeln!(self.wire, "{message}").unwrap();
        loop {
            let reply = self.replies.recv_timeout(WAIT).unwrap();
            if reply["id"] == id {
                return reply;
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl NativeClient {
    /// The update texts once at least `count` arrived.
    fn texts_after(&self, count: usize) -> Vec<String> {
        let until = Instant::now() + WAIT;
        while lock(&self.texts).len() < count {
            assert!(Instant::now() < until, "expected updates did not arrive");
            std::thread::sleep(Duration::from_millis(5));
        }
        lock(&self.texts).clone()
    }
}

/// Prompts, messages and turn ends recorded for display in `path`.
#[cfg(target_os = "linux")]
fn recorded_turns(path: &Path) -> Vec<String> {
    use kage_session::entry::ExternalAcpPresentation;
    kage_session::external_replay::replay_external(path)
        .unwrap()
        .events
        .iter()
        .filter_map(|event| match event {
            ExternalAcpPresentation::Prompt { text } => Some(format!("prompt {}", text.as_str())),
            ExternalAcpPresentation::AgentMessage { text, .. } => {
                Some(format!("message {}", text.as_str()))
            }
            ExternalAcpPresentation::TurnEnd { .. } => Some("end".into()),
            _ => None,
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn enabled_external_host(dir: &Path) -> Arc<Host> {
    test_host(
        Arc::new(Listed::of(MockProvider::sequence(vec![]))),
        dir.to_path_buf(),
        dir.to_path_buf(),
        false,
        false,
    )
}

#[cfg(target_os = "linux")]
#[test]
fn external_session_is_created_closed_and_restored_from_its_upstream() {
    const NAME: &str =
        "rpc::tests::external_session_is_created_closed_and_restored_from_its_upstream";
    if std::env::var_os("KAGE_TEST_EXTERNAL_CHILD").is_none() {
        run_external_restore_test_in_child(NAME);
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_str().unwrap().to_owned();
    let first = enabled_external_host(dir.path());
    let mut client = NativeClient::serve(&first);
    let init = client.request("initialize", serde_json::json!({"protocolVersion": 1}));
    assert_eq!(init["result"]["_meta"]["kage"]["externalSessions"], true);
    let created = client.request(
        "session/new",
        serde_json::json!({"cwd": cwd, "mcpServers": [], "_meta": {"kage": {"externalAgent": "fake"}}}),
    );
    let id = created["result"]["sessionId"].as_str().unwrap().to_owned();
    let prompt = |text: &str| serde_json::json!({"sessionId": id, "prompt": [{"type": "text", "text": text}]});
    let turn = client.request("session/prompt", prompt("one"));
    assert_eq!(turn["result"]["stopReason"], "end_turn", "{turn}");
    assert_eq!(lock(&client.texts).last().map(String::as_str), Some("one"));
    // Another client loading the live session sees its history first.
    let mut watcher = NativeClient::serve(&first);
    watcher.request("initialize", serde_json::json!({"protocolVersion": 1}));
    let loaded = watcher.request(
        "session/load",
        serde_json::json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
    );
    assert!(loaded["result"].is_object(), "{loaded}");
    assert_eq!(watcher.texts_after(2), ["one", "one"]);
    watcher.request("session/close", serde_json::json!({"sessionId": id}));
    let closed = client.request("session/close", serde_json::json!({"sessionId": id}));
    assert_eq!(closed["result"], serde_json::json!({}));
    assert!(lock(&first.external).is_empty());
    let until = Instant::now() + WAIT;
    while first.lifecycles.live() != 0 {
        assert!(Instant::now() < until, "first process was not cleaned up");
        std::thread::sleep(Duration::from_millis(5));
    }

    let second = enabled_external_host(dir.path());
    let mut client = NativeClient::serve(&second);
    client.request("initialize", serde_json::json!({"protocolVersion": 1}));
    // A session file still held elsewhere is refused before any process
    // starts, so the upstream session is never restored twice.
    let path = kage_session::find_by_prefix(dir.path(), &id)
        .unwrap()
        .unwrap();
    let held = kage_session::SessionWriter::open(&path).unwrap();
    let busy = client.request(
        "session/resume",
        serde_json::json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
    );
    assert!(
        busy["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("still in use")),
        "{busy}"
    );
    assert_eq!(second.lifecycles.live(), 0);
    drop(held);
    // The recorded directory is restored, not the one the client names, and
    // a load shows the recorded history.
    let resumed = client.request(
        "session/load",
        serde_json::json!({"sessionId": id, "cwd": "/", "mcpServers": []}),
    );
    assert!(resumed["result"].is_object(), "{resumed}");
    assert_eq!(client.texts_after(2), ["one", "one"]);
    let turn = client.request("session/prompt", prompt("two"));
    assert_eq!(turn["result"]["stopReason"], "end_turn", "{turn}");
    assert_eq!(
        lock(&client.texts).last().map(String::as_str),
        Some("one|two")
    );
    client.request("session/close", serde_json::json!({"sessionId": id}));
    let until = Instant::now() + WAIT;
    while second.lifecycles.live() != 0 {
        assert!(Instant::now() < until, "second process was not cleaned up");
        std::thread::sleep(Duration::from_millis(5));
    }

    let path = dir.path().join(format!("{id}.jsonl"));
    let path = if path.exists() {
        path
    } else {
        kage_session::find_by_prefix(dir.path(), &id)
            .unwrap()
            .unwrap()
    };
    let shown = recorded_turns(&path);
    assert_eq!(
        shown,
        [
            "prompt one",
            "message one",
            "end",
            "prompt two",
            "message one|two",
            "end"
        ]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_terminated_external_session_is_pruned_and_can_be_restored() {
    const NAME: &str = "rpc::tests::a_terminated_external_session_is_pruned_and_can_be_restored";
    if std::env::var_os("KAGE_TEST_EXTERNAL_CHILD").is_none() {
        run_external_restore_test_in_child(NAME);
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_str().unwrap();
    let host = enabled_external_host(dir.path());
    let mut owner = NativeClient::serve(&host);
    owner.request("initialize", serde_json::json!({"protocolVersion": 1}));
    let created = owner.request(
        "session/new",
        serde_json::json!({"cwd": cwd, "mcpServers": [], "_meta": {"kage": {"externalAgent": "fake"}}}),
    );
    let id = created["result"]["sessionId"].as_str().unwrap();
    let prompt = |text: &str| serde_json::json!({"sessionId": id, "prompt": [{"type": "text", "text": text}]});
    let first = owner.request("session/prompt", prompt("one"));
    assert_eq!(first["result"]["stopReason"], "end_turn", "{first}");
    let failed = owner.request("session/prompt", prompt("exit"));
    assert!(failed["error"].is_object(), "{failed}");
    let until = Instant::now() + WAIT;
    while host.lifecycles.live() != 0 {
        assert!(
            Instant::now() < until,
            "terminated process was not cleaned up"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    host.prune_projects();
    assert!(
        lock(&host.external).is_empty(),
        "terminated session was retained"
    );
    let mut restored = NativeClient::serve(&host);
    restored.request("initialize", serde_json::json!({"protocolVersion": 1}));
    let loaded = restored.request(
        "session/load",
        serde_json::json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
    );
    assert!(loaded["result"].is_object(), "{loaded}");
    let second = restored.request("session/prompt", prompt("two"));
    assert_eq!(second["result"]["stopReason"], "end_turn", "{second}");
    assert_eq!(
        lock(&restored.texts).last().map(String::as_str),
        Some("one|two")
    );
    restored.request("session/close", serde_json::json!({"sessionId": id}));
}

#[cfg(target_os = "linux")]
#[test]
fn external_sessions_are_refused_on_the_generic_transport() {
    const NAME: &str = "rpc::tests::external_sessions_are_refused_on_the_generic_transport";
    if std::env::var_os("KAGE_TEST_EXTERNAL_CHILD").is_none() {
        run_external_restore_test_in_child(NAME);
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let host = enabled_external_host(dir.path());
    let (peer, _, _) = kage_jsonrpc::connect(std::io::empty(), std::io::sink());
    let agent = CliAcpAgent::new(Arc::clone(&host), peer.into());
    let Err(error) = agent.new_session_with_receipt(
        serde_json::from_value(serde_json::json!({
            "cwd": dir.path(), "mcpServers": [], "_meta": {"kage": {"externalAgent": "fake"}}
        }))
        .unwrap(),
    ) else {
        panic!("a generic transport must be refused");
    };
    assert!(error.message.contains("native transport"), "{error:?}");
    assert_eq!(host.lifecycles.live(), 0);
    agent.detach();
}

#[cfg(target_os = "linux")]
#[test]
fn native_serving_accepts_lines_as_large_as_the_generic_transport() {
    let dir = tempfile::tempdir().unwrap();
    let host = test_host(
        Arc::new(Listed::of(MockProvider::sequence(vec![]))),
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
        false,
        false,
    );
    let mut client = NativeClient::serve(&host);
    client.request("initialize", serde_json::json!({"protocolVersion": 1}));
    let large = "x".repeat(2 * 1024 * 1024);
    let reply = client.request(
        "session/prompt",
        serde_json::json!({"sessionId": "missing", "prompt": [{"type": "text", "text": large}]}),
    );
    assert_eq!(reply["error"]["code"], -32602, "{}", reply["error"]);
    let listed = client.request("session/list", serde_json::json!({}));
    assert!(listed["result"].is_object(), "{listed}");
}

/// The desktop's protocol client, driven against a host over the native
/// transport until `done` holds.
#[cfg(target_os = "linux")]
struct DrivenClient {
    client: kage_client::Client,
    wire: std::io::PipeWriter,
    incoming: mpsc::Receiver<serde_json::Value>,
}

#[cfg(target_os = "linux")]
impl DrivenClient {
    fn serve(host: &Arc<Host>) -> Self {
        let (srv_r, wire) = std::io::pipe().unwrap();
        let (cli_r, srv_w) = std::io::pipe().unwrap();
        let running = Arc::clone(host);
        std::thread::spawn(move || {
            let _ = running.serve_native(BufReader::new(srv_r), srv_w);
        });
        let (tx, incoming) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(cli_r).lines() {
                let Ok(line) = line else { break };
                if tx.send(serde_json::from_str(&line).unwrap()).is_err() {
                    break;
                }
            }
        });
        Self {
            client: kage_client::Client::new(),
            wire,
            incoming,
        }
    }

    fn connected(host: &Arc<Host>) -> Self {
        let mut driven = Self::serve(host);
        driven
            .client
            .initialize(kage_acp::acp::ClientCapabilities::default(), None);
        driven.until("the handshake", |client| client.state().external_sessions);
        driven
    }

    fn until(&mut self, what: &str, mut done: impl FnMut(&kage_client::Client) -> bool) {
        let deadline = Instant::now() + WAIT;
        loop {
            for frame in self.client.take_outgoing() {
                writeln!(self.wire, "{}", frame.to_value()).unwrap();
            }
            if done(&self.client) {
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for {what}");
            if let Ok(value) = self
                .incoming
                .recv_timeout(left.min(Duration::from_millis(50)))
                && let Some(frame) = kage_client::Frame::parse(&value)
            {
                self.client.handle(frame);
            }
        }
    }

    fn replies(&self, id: &str) -> Vec<String> {
        self.client
            .state()
            .session(id)
            .map(|session| {
                session
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        kage_client::TranscriptItem::Assistant { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[cfg(target_os = "linux")]
#[test]
fn desktop_client_creates_lists_and_reopens_an_external_session() {
    const NAME: &str = "rpc::tests::desktop_client_creates_lists_and_reopens_an_external_session";
    if std::env::var_os("KAGE_TEST_EXTERNAL_CHILD").is_none() {
        run_external_restore_test_in_child(NAME);
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_str().unwrap().to_owned();
    let host = enabled_external_host(dir.path());
    let mut desktop = DrivenClient::connected(&host);
    desktop
        .client
        .new_session_with_external_agent(&cwd, &[], "fake");
    desktop.until("the created session", |client| {
        !client.state().sessions.is_empty()
    });
    let id = desktop
        .client
        .state()
        .sessions
        .keys()
        .next()
        .unwrap()
        .clone();
    assert_eq!(
        desktop
            .client
            .state()
            .session(&id)
            .unwrap()
            .external_agent
            .as_deref(),
        Some("fake")
    );
    let _ = desktop
        .client
        .prompt(&id, vec![kage_acp::acp::ContentBlock::text("one")]);
    desktop.until("the first reply", |client| {
        client
            .state()
            .session(&id)
            .is_some_and(|session| !session.running)
    });
    assert_eq!(desktop.replies(&id), ["one"]);
    desktop.client.close_session(&id);
    desktop.until("the close", |_| lock(&host.external).is_empty());

    let mut reopened = DrivenClient::connected(&host);
    reopened.client.list_sessions(None, None);
    reopened.until("the listed session", |client| {
        client
            .state()
            .directory
            .iter()
            .any(|listed| listed.session_id == id)
    });
    let listed = reopened
        .client
        .state()
        .directory
        .iter()
        .find(|listed| listed.session_id == id)
        .cloned()
        .unwrap();
    assert_eq!(
        listed
            .meta
            .and_then(|meta| meta.kage)
            .and_then(|kage| kage.external_agent),
        Some("fake".to_owned())
    );
    reopened.client.load_session(&id, &cwd, &[], None);
    reopened.until("the reopened history", |client| {
        client
            .state()
            .session(&id)
            .is_some_and(|session| session.opened && !session.items.is_empty())
    });
    assert_eq!(
        reopened
            .client
            .state()
            .session(&id)
            .unwrap()
            .external_agent
            .as_deref(),
        Some("fake")
    );
    let _ = reopened
        .client
        .prompt(&id, vec![kage_acp::acp::ContentBlock::text("two")]);
    reopened.until("the second reply", |client| {
        client
            .state()
            .session(&id)
            .is_some_and(|session| !session.running && session.items.len() >= 4)
    });
    assert_eq!(reopened.replies(&id), ["one", "one|two"]);
}

fn retry_event() -> LoopEvent {
    LoopEvent::ProviderRetry {
        attempt: 1,
        max_attempts: 4,
        wait_secs: 0,
        wait_ms: 250,
        requested_secs: Some(300),
        error: "busy".into(),
    }
}

fn bridge_event(
    bridge: &mut Bridge,
    session: SessionId,
    event: impl Into<kage_core::protocol::Event>,
) {
    bridge.handle(&kage_core::protocol::Envelope {
        session,
        seq: 0,
        event: event.into(),
    });
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one retry sequence verifies both negotiated capability paths and retained tools"
)]
fn provider_retry_rolls_back_only_provisional_tool_ids() {
    for capable in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let h = serve(Vec::new(), dir.path(), dir.path());
        let mut bridge = test_bridge(&h);
        bridge.attempt_output.store(capable, Ordering::SeqCst);
        lock(&bridge.ids).insert(h.session.clone(), h.id);
        lock(&bridge.held).insert(h.id, HeldUpdates::default());
        let completed = MessageId::new();
        let failed = MessageId::new();
        let success = MessageId::new();
        let tool = |id: &str| LoopEvent::ToolCallStart {
            id: ToolCallId::new(id),
            name: "ls".into(),
            input_partial: serde_json::json!({"path": "."}),
        };
        let end = |id| LoopEvent::MessageEnd {
            id,
            usage: TokenUsage::default(),
            stop_reason: CoreStopReason::ToolUse,
            stats: kage_core::ReplyStats::default(),
        };
        bridge_event(&mut bridge, h.id, retry_event());
        bridge_event(&mut bridge, h.id, LoopEvent::MessageStart { id: completed });
        bridge_event(&mut bridge, h.id, tool("completed"));
        bridge_event(&mut bridge, h.id, end(completed));
        bridge_event(&mut bridge, h.id, LoopEvent::MessageStart { id: failed });
        bridge_event(
            &mut bridge,
            h.id,
            LoopEvent::TextDelta {
                id: failed,
                delta: "discard this".into(),
            },
        );
        bridge_event(&mut bridge, h.id, tool("reused"));
        bridge_event(
            &mut bridge,
            h.id,
            LoopEvent::ExtraUsage {
                usage: usage(137_000, 300),
            },
        );
        bridge_event(&mut bridge, h.id, end(MessageId::new()));
        assert_eq!(bridge.attempts[&h.id].id, failed);
        bridge_event(&mut bridge, h.id, retry_event());
        assert!(!bridge.attempts.contains_key(&h.id));
        assert!(bridge.seen[&h.id].contains_key("completed"));
        assert!(!bridge.seen[&h.id].contains_key("reused"));
        assert!(bridge.names[&h.id].contains_key("completed"));
        assert!(!bridge.names[&h.id].contains_key("reused"));
        bridge_event(&mut bridge, h.id, LoopEvent::MessageStart { id: success });
        bridge_event(&mut bridge, h.id, tool("reused"));
        bridge_event(&mut bridge, h.id, end(success));
        assert!(!bridge.attempts.contains_key(&h.id));
        let held = lock(&bridge.held);
        let updates = &held[&h.id].updates;
        assert_eq!(
            updates
                .iter()
                .filter(|update| matches!(update,
                    SessionUpdate::ToolCall(call) if call.tool_call_id == "reused"
                ))
                .count(),
            2
        );
        let retries = updates
            .iter()
            .filter_map(|update| match update {
                SessionUpdate::ProviderRetry(retry) => Some(retry),
                _ => None,
            })
            .collect::<Vec<_>>();
        if capable {
            assert_eq!(retries.len(), 2);
            assert_eq!(retries[0].message_id, None);
            assert_eq!(
                retries[1].message_id.as_deref(),
                Some(failed.to_string().as_str())
            );
            assert_eq!(retries[1].wait_ms, 250);
            assert_eq!(retries[1].requested_secs, Some(300));
            let retry = updates
                .iter()
                .position(|update| {
                    matches!(update,
                        SessionUpdate::ProviderRetry(retry) if retry.message_id.is_some()
                    )
                })
                .unwrap();
            assert!(
                matches!(&updates[retry + 1], SessionUpdate::Message(message)
                if message.phase == kage_acp::acp::MessagePhase::Start
                && message.message_id == success.to_string())
            );
            assert_eq!(updates.iter().filter(|update| matches!(update,
                SessionUpdate::Message(message) if message.phase == kage_acp::acp::MessagePhase::End
            )).count(), 2);
            assert!(
                !updates
                    .iter()
                    .any(|update| matches!(update, SessionUpdate::Notice(_)))
            );
        } else {
            assert!(retries.is_empty());
            assert!(
                !updates
                    .iter()
                    .any(|update| matches!(update, SessionUpdate::Message(_)))
            );
            let notices = updates
                .iter()
                .filter_map(|update| match update {
                    SessionUpdate::Notice(notice) => Some(notice),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(notices.len(), 2);
            assert_eq!(
                notices[1].text,
                "Busy. Retry 1 of 4 in 250ms (the server asked for 300s)."
            );
        }
    }
}

#[test]
fn retry_clears_the_live_flight_before_an_attach_during_backoff() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    let message = MessageId::new();
    let mut live = lock(&h.host.live);
    for event in [
        LoopEvent::MessageStart { id: message },
        LoopEvent::TextDelta {
            id: message,
            delta: "failed".into(),
        },
        LoopEvent::ThinkingDelta {
            id: message,
            delta: "failed thought".into(),
        },
        LoopEvent::ToolCallStart {
            id: ToolCallId::new("failed"),
            name: "ls".into(),
            input_partial: serde_json::json!({}),
        },
    ] {
        live.observe(&kage_core::protocol::Envelope {
            session: h.id,
            seq: 0,
            event: event.into(),
        });
    }
    assert_eq!(live.snapshot(h.id).flight.len(), 4);
    live.observe(&kage_core::protocol::Envelope {
        session: h.id,
        seq: 0,
        event: LoopEvent::ExtraUsage {
            usage: usage(137_000, 300),
        }
        .into(),
    });
    assert_eq!(live.snapshot(h.id).flight.len(), 4);
    live.observe(&kage_core::protocol::Envelope {
        session: h.id,
        seq: 0,
        event: retry_event().into(),
    });
    let snapshot = live.snapshot(h.id);
    assert!(snapshot.flight.is_empty());
    assert!(snapshot.flight_message.is_none());
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one paused-provider scenario verifies replay, retry, and backoff attach together"
)]
fn live_attach_replays_and_rolls_back_a_failed_attempt_with_a_reused_tool_id() {
    for capable in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().display().to_string();
        let h = serve_paused(
            vec![
                Ok(ProviderEvent::MessageStart),
                Ok(ProviderEvent::TextDelta {
                    delta: "failed text".into(),
                }),
                Ok(ProviderEvent::ToolCallStart {
                    id: ToolCallId::new("reused"),
                    name: "ls".into(),
                }),
            ],
            vec![Err(ProviderError::Transport("reset".into()))],
            vec![
                tool_turn("reused", "ls", serde_json::json!({"path": cwd})),
                text_turn("recovered"),
                text_turn("title"),
            ],
            dir.path(),
            dir.path(),
        );
        let prompt = prompt_async(&h.client, &h.session, "go");
        until(|| h.paused.is_parked());
        let c2 = connect(&h.host);
        c2.client
            .request(
                "initialize",
                serde_json::json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "clientCapabilities": {"_meta": {"kage": {"attemptOutput": capable}}}
                }),
            )
            .unwrap();
        c2.client.request("session/load", h.resume.clone()).unwrap();
        let mut updates = updates_until(&c2.inbox, &h.session, "tool_call");
        assert_eq!(chunk_texts(&updates), ["failed text"]);
        let message = updates
            .iter()
            .find(|p| p["update"]["sessionUpdate"] == "_kage/message");
        let failed_id = if capable {
            let message = message.unwrap();
            assert_eq!(message["update"]["phase"], "start");
            Some(message["update"]["messageId"].clone())
        } else {
            assert!(message.is_none());
            None
        };
        h.release.send(()).unwrap();
        let retry_kind = if capable {
            "_kage/provider_retry"
        } else {
            "_kage/notice"
        };
        updates.extend(updates_until(&c2.inbox, &h.session, retry_kind));
        let retry = &updates.last().unwrap()["update"];
        if capable {
            assert_eq!(retry["messageId"], failed_id.unwrap());
            assert_eq!(retry["waitMs"], 1000);
        } else {
            assert_eq!(retry["text"], "Reset. Retry 1 of 4 in 1s.");
        }
        let backoff = connect(&h.host);
        backoff
            .client
            .request("session/load", h.resume.clone())
            .unwrap();
        let mut backoff_updates = drain(&backoff.inbox);
        assert!(
            !chunk_texts(&backoff_updates)
                .iter()
                .any(|text| text == "failed text")
        );
        let (ask, _) = until_ask(&h.inbox, &mut Vec::new());
        allow(&h.client, &ask);
        assert_eq!(
            prompt.recv_timeout(WAIT).unwrap().unwrap()["stopReason"],
            "end_turn"
        );
        updates.extend(drain(&c2.inbox));
        backoff_updates.extend(drain(&backoff.inbox));
        assert!(
            !chunk_texts(&backoff_updates)
                .iter()
                .any(|text| text == "failed text")
        );
        assert_eq!(
            updates
                .iter()
                .filter(|p| p["update"]["sessionUpdate"] == "tool_call"
                    && p["update"]["toolCallId"] == "reused")
                .count(),
            2
        );
        if capable {
            let retry = updates
                .iter()
                .position(|p| p["update"]["sessionUpdate"] == "_kage/provider_retry")
                .unwrap();
            let next = updates[retry + 1..]
                .iter()
                .position(|p| p["update"]["sessionUpdate"] == "_kage/message")
                .unwrap()
                + retry
                + 1;
            assert_eq!(updates[next]["update"]["phase"], "start");
            assert_ne!(
                updates[next]["update"]["messageId"],
                updates[retry]["update"]["messageId"]
            );
        } else {
            assert!(
                !updates
                    .iter()
                    .any(|p| p["update"]["sessionUpdate"] == "_kage/message")
            );
        }
    }
}

#[test]
fn provisional_attempt_state_is_forgotten_on_close_replacement_and_run_end() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    let mut bridge = test_bridge(&h);
    lock(&bridge.ids).insert(h.session.clone(), h.id);
    lock(&bridge.held).insert(h.id, HeldUpdates::default());
    for cleanup in 0..3 {
        for event in [
            LoopEvent::MessageStart {
                id: MessageId::new(),
            },
            LoopEvent::ToolCallStart {
                id: ToolCallId::new("provisional"),
                name: "ls".into(),
                input_partial: serde_json::json!({}),
            },
        ] {
            lock(&h.host.live).observe(&kage_core::protocol::Envelope {
                session: h.id,
                seq: 0,
                event: event.clone().into(),
            });
            bridge_event(&mut bridge, h.id, event);
        }
        assert!(bridge.attempts.contains_key(&h.id));
        let event = match cleanup {
            0 => {
                lock(&bridge.closed).push(h.id);
                HostEvent::TitleChanged {
                    title: "closed".into(),
                }
            }
            1 => HostEvent::SessionChanged {
                path: dir.path().join("replaced.jsonl"),
                title: None,
                timeline: Vec::new(),
                compacted_agents: Vec::new(),
            },
            _ => HostEvent::RunEnded {
                outcome: RunOutcome::Completed,
                turn: None,
            },
        };
        if cleanup > 0 {
            lock(&h.host.live).observe(&kage_core::protocol::Envelope {
                session: h.id,
                seq: 0,
                event: event.clone().into(),
            });
            assert!(lock(&h.host.live).snapshot(h.id).flight.is_empty());
        }
        bridge_event(&mut bridge, h.id, event);
        assert!(!bridge.attempts.contains_key(&h.id));
        assert!(!bridge.seen.contains_key(&h.id));
        assert!(!bridge.names.contains_key(&h.id));
    }
}

#[test]
fn a_reused_tool_id_in_a_new_attempt_announces_a_fresh_call() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    let mut bridge = test_bridge(&h);
    bridge.attempt_output.store(true, Ordering::SeqCst);
    lock(&bridge.ids).insert(h.session.clone(), h.id);
    lock(&bridge.held).insert(h.id, HeldUpdates::default());
    for (input, committed) in [("A", true), ("B", false), ("C", true)] {
        let id = MessageId::new();
        bridge_event(&mut bridge, h.id, LoopEvent::MessageStart { id });
        bridge_event(
            &mut bridge,
            h.id,
            LoopEvent::ToolCallStart {
                id: ToolCallId::new("reused"),
                name: "ls".into(),
                input_partial: serde_json::json!({"path": input}),
            },
        );
        bridge_event(
            &mut bridge,
            h.id,
            LoopEvent::ToolCallArgsDelta {
                id: ToolCallId::new("reused"),
                name: "ls".into(),
                input_partial: serde_json::json!({"path": input, "limit": 1}),
            },
        );
        if committed {
            bridge_event(
                &mut bridge,
                h.id,
                LoopEvent::MessageEnd {
                    id,
                    usage: TokenUsage::default(),
                    stop_reason: CoreStopReason::ToolUse,
                    stats: kage_core::ReplyStats::default(),
                },
            );
            bridge_event(
                &mut bridge,
                h.id,
                LoopEvent::ToolCallEnd {
                    id: ToolCallId::new("reused"),
                    output: ToolOutput {
                        text: input.into(),
                        is_error: false,
                        structured: None,
                        terminate: false,
                        media: Vec::new(),
                    },
                },
            );
        } else {
            bridge_event(&mut bridge, h.id, retry_event());
        }
    }
    let held = lock(&bridge.held);
    let updates = &held[&h.id].updates;
    let calls = updates
        .iter()
        .filter_map(|update| match update {
            SessionUpdate::ToolCall(call) => Some(call.raw_input.as_ref().unwrap()["path"].clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(calls, ["A", "B", "C"]);
    let fragments = updates
        .iter()
        .filter_map(|update| match update {
            SessionUpdate::ToolCallUpdate(call) if call.raw_input.is_some() => {
                Some(call.raw_input.as_ref().unwrap()["limit"].clone())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(fragments, [1, 1, 1]);
    let outputs = updates
        .iter()
        .filter_map(|update| match update {
            SessionUpdate::ToolCallUpdate(call)
                if call.status == Some(ToolCallStatus::Completed) =>
            {
                let Some(content) = call.content.as_ref() else {
                    panic!("text output");
                };
                let kage_acp::acp::ToolCallContent::Content(chunk) = &content[0] else {
                    panic!("text output");
                };
                let ContentBlock::Text(text) = &chunk.content else {
                    panic!("text output");
                };
                Some(text.text.as_str())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(outputs, ["A", "C"]);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one paused child exercises attach, replay, retry, and settlement for both capabilities"
)]
fn attaching_mid_child_attempt_replays_and_seeds_its_rollback_identity() {
    for capable in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().display().to_string();
        let main = MockProvider::sequence(vec![
            tool_turn(
                "parent-call",
                "agent",
                serde_json::json!({
                    "description": "list files", "prompt": "list", "background": true,
                }),
            ),
            text_turn("child is working"),
        ]);
        let (release, gate) = mpsc::channel();
        let child_provider = Arc::new(Paused::new(
            vec![
                Ok(ProviderEvent::MessageStart),
                Ok(ProviderEvent::TextDelta {
                    delta: "failed child text".into(),
                }),
                Ok(ProviderEvent::ToolCallStart {
                    id: ToolCallId::new("reused"),
                    name: "ls".into(),
                }),
            ],
            vec![
                Ok(ProviderEvent::TextDelta {
                    delta: " after attach".into(),
                }),
                Err(ProviderError::Transport("child reset".into())),
            ],
            vec![
                tool_turn("reused", "ls", serde_json::json!({"path": cwd})),
                text_turn("child recovered"),
            ],
            gate,
        ));
        let h = serve_on(
            Arc::new(Routed {
                main: Listed::of(main.clone()),
                agents: child_provider.clone(),
            }),
            main,
            dir.path(),
            dir.path(),
            false,
            default_agents(),
            true,
        );
        initialize(&h.client);
        assert_eq!(
            prompt_async(&h.client, &h.session, "go")
                .recv_timeout(WAIT)
                .unwrap()
                .unwrap()["stopReason"],
            "end_turn"
        );
        until(|| child_provider.is_parked());
        let announcement = updates_until(&h.inbox, &h.session, "subagent_update");
        let child = announcement.last().unwrap()["update"]["subagentSessionId"]
            .as_str()
            .unwrap();
        let c2 = h.connect();
        c2.client.request("initialize", serde_json::json!({
            "protocolVersion": PROTOCOL_VERSION,
            "clientCapabilities": {"subagents": {}, "_meta": {"kage": {"attemptOutput": capable}}}
        })).unwrap();
        c2.client
            .request(
                "session/load",
                serde_json::json!({
                    "sessionId": h.session, "cwd": cwd, "mcpServers": []
                }),
            )
            .unwrap();
        let replay = drain(&c2.inbox);
        let child_replay = replay
            .iter()
            .filter(|p| p["sessionId"] == child)
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(chunk_texts(&child_replay), ["failed child text"]);
        assert!(
            replay.iter().any(|p| p["sessionId"] == h.session
                && p["update"]["sessionUpdate"] == "subagent_update")
        );
        let lifecycle = child_replay
            .iter()
            .find(|p| p["update"]["sessionUpdate"] == "_kage/message");
        let failed = if capable {
            let update = &lifecycle.unwrap()["update"];
            assert_eq!(update["phase"], "start");
            Some(update["messageId"].clone())
        } else {
            assert!(lifecycle.is_none());
            None
        };
        release.send(()).unwrap();
        let retry_kind = if capable {
            "_kage/provider_retry"
        } else {
            "_kage/notice"
        };
        let retries = updates_until(&c2.inbox, child, retry_kind);
        assert_eq!(chunk_texts(&retries), [" after attach"]);
        let retry = &retries.last().unwrap()["update"];
        if capable {
            assert_eq!(retry["messageId"], failed.unwrap());
        } else {
            assert_eq!(retry["text"], "Child reset. Retry 1 of 4 in 1s.");
        }
        let (ask, params) = until_ask(&h.inbox, &mut Vec::new());
        assert_eq!(params["sessionId"], child);
        allow(&h.client, &ask);
        let finished = until_terminal(&c2.inbox);
        assert_eq!(
            finished
                .iter()
                .filter(|(_, p)| p["sessionId"] == child
                    && p["update"]["sessionUpdate"] == "tool_call"
                    && p["update"]["toolCallId"] == "reused")
                .count(),
            1
        );
        assert!(finished.iter().any(|(_, p)| p["sessionId"] == child
            && p["update"]["sessionUpdate"] == "agent_message_chunk"
            && p["update"]["content"]["text"] == "child recovered"));
        if !capable {
            assert!(
                !finished
                    .iter()
                    .any(|(_, p)| p["update"]["sessionUpdate"] == "_kage/message")
            );
        }
    }
}

#[test]
fn an_explicit_unavailable_model_cannot_create_a_fallback_session() {
    let dir = tempfile::tempdir().unwrap();
    let h = serve(Vec::new(), dir.path(), dir.path());
    initialize(&h.client);
    let before = lock(&h.host.instances).len();
    let error = h
        .client
        .request(
            "session/new",
            serde_json::json!({
                "cwd": dir.path(),
                "mcpServers": [],
                "_meta": {"kage": {"model": "missing-provider/private"}}
            }),
        )
        .unwrap_err();
    assert_eq!(error.code, -32602);
    assert!(
        error.message.contains("missing-provider/private"),
        "{error:?}"
    );
    assert_eq!(lock(&h.host.instances).len(), before);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn media_read_uses_the_full_recording_and_requires_a_session_attachment() {
    let dir = tempfile::tempdir().unwrap();
    let mut entries = vec![
        message(Role::User, vec![text("make an image")], None),
        message(
            Role::Assistant,
            vec![Content::Image {
                source: kage_core::MediaSource::Base64 {
                    data: "aGk=".into(),
                },
                mime: "image/png".into(),
            }],
            None,
        ),
    ];
    for turn in 0..4 {
        entries.push(message(
            Role::User,
            vec![text(&format!("later {turn}"))],
            None,
        ));
        entries.push(message(Role::Assistant, vec![text("reply")], None));
    }
    let source = record(
        dir.path(),
        &dir.path().display().to_string(),
        "mock/m",
        1,
        &entries,
    );
    let h = serve(Vec::new(), dir.path(), dir.path());
    let windowed = h.connect();
    windowed
        .client
        .request(
            "initialize",
            serde_json::json!({
                "protocolVersion": 1,
                "clientCapabilities": {"_meta": {"kage": {"historyWindow": 2}}}
            }),
        )
        .unwrap();
    windowed
        .client
        .request(
            "session/load",
            serde_json::json!({
                "sessionId": source, "cwd": dir.path(), "mcpServers": []
            }),
        )
        .unwrap();
    let updates = drain_quiet(&windowed.inbox, &source);
    assert_eq!(user_texts(&updates), ["later 3"]);
    let media = windowed
        .client
        .request(
            "_kage/media/read",
            serde_json::json!({
                "sessionId": source, "imageOnly": true
            }),
        )
        .unwrap();
    assert_eq!(media["mime"], "image/png");
    assert_eq!(media["data"], "aGk=");
    assert_eq!(media["sha256"], kage_session::BlobStore::digest(b"hi"));
    let other = h.connect();
    initialize(&other.client);
    let error = other
        .client
        .request(
            "_kage/media/read",
            serde_json::json!({
                "sessionId": source, "imageOnly": true
            }),
        )
        .unwrap_err();
    assert_eq!(error.code, -32602);
}
