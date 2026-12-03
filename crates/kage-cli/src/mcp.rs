//! MCP wiring for the binary.
//!
//! - [`run_serve`] is the `kage mcp serve` server: builds a registry of
//!   the requested built-in tools and hands stdin/stdout to
//!   [`kage_mcp::serve()`], gated by the layered `[permissions]`.
//! - [`spawn_and_register`] is the client side every run path calls:
//!   it spawns the configured `[mcp.servers.*]` (merged with any a
//!   plugin declared via `kage.mcp.add_server`) and registers their
//!   tools into the loop's [`ToolRegistry`], keeping the returned
//!   [`McpManager`] alive for the session.
//! - [`spawn_and_register_with`] also takes the servers an editor passes
//!   over ACP, which count as the user's own configuration.
//! - `kage mcp login` and `logout` live in [`crate::mcp_auth`].
//!
//! Diagnostics for `serve` go to stderr so they do not corrupt the
//! JSON-RPC stream on stdout.

use std::collections::BTreeMap;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use kage_core::config::{Config, McpConfig, McpServer, ShellConfig, ToolsConfig};
use kage_core::environment::Environment;
use kage_core::permissions::{PermissionAction, PermissionsConfig};
use kage_core::sync::lock;
use kage_mcp::{McpError, McpManager};
use kage_plugin::{LogLevel, PluginRuntime, SharedHostLog, default_host_log};
use kage_tools::ToolRegistry;

/// Serve the built-in `tools` as an MCP server until stdin closes.
/// Calls are checked against the layered `[permissions]`; an `ask`
/// verdict is refused because there is no one to ask.
pub(crate) fn run_serve(tools: &[String]) -> ExitCode {
    kage_core::reaper::start();
    let workdir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let config = match Config::load_layered(&workdir) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("kage: mcp serve: {e}");
            return ExitCode::from(1);
        }
    };
    crate::trust::warn_if_untrusted(&workdir);
    let permissions = config.permissions;
    let shell = config.shell;
    if let Err(e) = permissions.validate() {
        eprintln!("kage: mcp serve: {e}");
        return ExitCode::from(1);
    }
    if let Err(e) = shell.validate() {
        eprintln!("kage: mcp serve: {e}");
        return ExitCode::from(1);
    }
    let registry = match serve_registry(tools, &shell, &config.tools) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("kage: mcp serve: {e}");
            return ExitCode::from(2);
        }
    };
    let gate =
        |name: &str, input: &serde_json::Value| serve_verdict(&permissions, &workdir, name, input);
    match kage_mcp::serve(
        &registry,
        &workdir,
        &gate,
        BufReader::new(std::io::stdin()),
        std::io::stdout(),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("kage: mcp serve: {e}");
            ExitCode::from(1)
        }
    }
}

/// The built-in registry, as `[tools]` and `[shell]` configure it,
/// reduced to `tools`.
///
/// # Errors
///
/// A message naming the first unknown or disabled tool and the known
/// ones.
fn serve_registry(
    tools: &[String],
    shell: &ShellConfig,
    config: &ToolsConfig,
) -> Result<ToolRegistry, String> {
    let registry = kage_tools::configured_registry(config, shell);
    let wanted: Vec<String> = tools.iter().map(|t| t.trim().to_owned()).collect();
    if let Some(off) = wanted.iter().find(|t| registry.is_disabled(t)) {
        // The table is keyed by the real name, which a rename hides.
        let real = registry.real_name(off);
        return Err(format!(
            "tool `{off}` in --tools is disabled ([tools.{real}] enabled = false)"
        ));
    }
    // The known set is the full registry, captured before the
    // narrowing: the message exists to tell the user what they could
    // have written.
    let mut known: Vec<&str> = registry.names().collect();
    known.sort_unstable();
    let (registry, missing) = registry.retain_named(&wanted);
    if let Some(unknown) = missing.first() {
        return Err(format!(
            "unknown tool `{unknown}` in --tools (known: {})",
            known.join(", ")
        ));
    }
    Ok(registry)
}

/// The serve gate's answer for one call: `[permissions.tools.<name>]`
/// decides, and `ask` is refused since `kage mcp serve` cannot prompt.
/// So is a `write` or `edit` outside `workdir`, which asks in a session,
/// unless the tool's entry writes out `default = "allow"`.
fn serve_verdict(
    permissions: &PermissionsConfig,
    workdir: &Path,
    name: &str,
    input: &serde_json::Value,
) -> Option<String> {
    match permissions.check_input(name, input) {
        PermissionAction::Allow
            if !permissions.allows_by_default(name)
                && crate::permissions::writes_outside(
                    workdir,
                    &permissions.extra_roots(),
                    name,
                    input,
                ) =>
        {
            Some(format!(
                "`{name}` outside the working directory asks and `kage mcp serve` cannot \
                 prompt; denied (add the directory to [permissions] extra_dirs to allow it)"
            ))
        }
        PermissionAction::Allow => None,
        PermissionAction::Ask => Some(format!(
            "`{name}`: permission is `ask` ([permissions.tools.{name}]) and \
             `kage mcp serve` cannot prompt; denied"
        )),
        PermissionAction::Deny => Some(format!(
            "`{name}`: permission denied by [permissions.tools.{name}]"
        )),
    }
}

/// The MCP servers to spawn: `[mcp.servers.*]` from layered config,
/// then any a plugin declared via `kage.mcp.add_server` (a plugin
/// entry overrides a config entry of the same name, matching the
/// "plugins configure, core spawns" model used for ACP agents). A
/// malformed config warns through `sink` and degrades to just the
/// plugin-declared set rather than failing the run.
fn merged_config(
    workdir: &Path,
    runtime: Option<&PluginRuntime>,
    sink: &SharedHostLog,
) -> McpConfig {
    let mut merged = match Config::load_layered(workdir) {
        Ok(c) => c.mcp,
        Err(e) => {
            lock(sink).log(
                LogLevel::Warn,
                &format!("mcp: {e}; spawning only plugin-declared servers"),
            );
            McpConfig::default()
        }
    };
    if let Some(rt) = runtime {
        for (name, server) in rt.registered_mcp_servers() {
            merged.servers.insert(name, server);
        }
    }
    merged
}

/// The MCP policy and servers configured for `workdir`, including the
/// servers `runtime`'s plugins declare. `None` when the configuration does
/// not load, as while a file is half edited, so the running servers
/// stay instead of all going down.
pub(crate) fn configured_servers(
    workdir: &Path,
    runtime: Option<&PluginRuntime>,
) -> Option<McpConfig> {
    let mut config = Config::load_layered(workdir).ok()?.mcp;
    if let Some(rt) = runtime {
        config.servers.extend(rt.registered_mcp_servers());
    }
    Some(config)
}

/// Spawn every enabled MCP server and register its tools into
/// `tools`. HTTP servers get their stored OAuth tokens from
/// `mcp-auth.json`. The caller must keep the returned [`McpManager`] alive
/// for the session: dropping it kills the child processes. Spawn and
/// discovery failures are returned as `(server, error)` for the
/// caller to surface (never swallowed).
pub(crate) fn spawn_and_register(
    tools: &mut ToolRegistry,
    workdir: &Path,
    runtime: Option<&PluginRuntime>,
) -> (McpManager, Vec<(String, McpError)>) {
    spawn_and_register_with(
        tools,
        workdir,
        runtime,
        BTreeMap::new(),
        Environment::inherit(),
    )
}

/// [`spawn_and_register`] plus `extra`, the servers an editor passed
/// for this session. They are user level, so no trust prompt applies,
/// and each replaces a configured or plugin server of the same name.
/// Stdio servers start with `env`.
pub(crate) fn spawn_and_register_with(
    tools: &mut ToolRegistry,
    workdir: &Path,
    runtime: Option<&PluginRuntime>,
    extra: BTreeMap<String, McpServer>,
    env: Environment,
) -> (McpManager, Vec<(String, McpError)>) {
    let sink = runtime.map_or_else(default_host_log, PluginRuntime::sink);
    let mut cfg = merged_config(workdir, runtime, &sink);
    merge_extra(&mut cfg, extra, &sink);
    let handler = sampling_handler(workdir, &env, &sink);
    let (mut manager, mut errors) = McpManager::spawn_all_with(
        &cfg,
        vec![workdir.to_path_buf()],
        handler,
        crate::mcp_auth::token_source(),
        env,
    );
    errors.extend(manager.register_into(tools));
    (manager, errors)
}

/// The MCP servers a session gets from the config, its plugins and
/// `extra`, configured but not started: the engine brings them up once
/// the session is open, so opening one never waits on a server.
pub(crate) fn unstarted_with(
    workdir: &Path,
    runtime: Option<&PluginRuntime>,
    extra: BTreeMap<String, McpServer>,
    env: Environment,
    sink: &SharedHostLog,
) -> McpManager {
    let handed: Vec<String> = extra.keys().cloned().collect();
    let mut cfg = merged_config(workdir, runtime, sink);
    merge_extra(&mut cfg, extra, sink);
    let handler = sampling_handler(workdir, &env, sink);
    McpManager::unstarted(
        &cfg,
        vec![workdir.to_path_buf()],
        handler,
        crate::mcp_auth::token_source(),
        env,
    )
    .handed_over(handed)
}

/// Adds `extra` to `cfg`. An entry replaces the server of the same name,
/// and the configured sink reports the replacement.
fn merge_extra(cfg: &mut McpConfig, extra: BTreeMap<String, McpServer>, sink: &SharedHostLog) {
    for (name, server) in extra {
        if cfg.servers.insert(name.clone(), server).is_some() {
            lock(sink).log(
                LogLevel::Warn,
                &format!("mcp `{name}`: the editor's server replaces the configured one"),
            );
        }
    }
}

/// Build the server-request handler backed by the host's default model.
/// The manager gates acceptance and capability advertisement. The
/// handler answers with the session's `workdir` and `env`, since the
/// ACP client launches the model subprocess with them.
fn sampling_handler(
    workdir: &Path,
    env: &Environment,
    sink: &SharedHostLog,
) -> Option<std::sync::Arc<dyn kage_mcp::ServerRequestHandler>> {
    let registry = match crate::providers::build_provider_registry_with_log(sink) {
        Ok(registry) => registry,
        Err(e) => {
            lock(sink).log(LogLevel::Error, &format!("mcp sampling: {e}"));
            return None;
        }
    };
    let model = crate::default_model(&registry);
    Some(std::sync::Arc::new(SamplingHandler {
        registry,
        model,
        workdir: workdir.to_path_buf(),
        env: env.clone(),
    }))
}

/// Answers `sampling/createMessage` by running the request through the
/// host's default model. Other server requests are declined (`None`).
struct SamplingHandler {
    registry: kage_provider::ProviderRegistry,
    model: String,
    workdir: PathBuf,
    env: Environment,
}

impl kage_mcp::ServerRequestHandler for SamplingHandler {
    fn capabilities(&self) -> serde_json::Value {
        serde_json::json!({ "sampling": {} })
    }

    fn handle(
        &self,
        method: &str,
        params: &serde_json::Value,
    ) -> Option<Result<serde_json::Value, kage_jsonrpc::RpcError>> {
        if method != "sampling/createMessage" {
            return None;
        }
        Some(self.create_message(params))
    }
}

impl SamplingHandler {
    fn create_message(
        &self,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, kage_jsonrpc::RpcError> {
        use kage_core::{CancelFlag, Content, Message, Role};
        use kage_provider::{ProviderEvent, StreamRequest};

        let mut history = Vec::new();
        if let Some(messages) = params.get("messages").and_then(|m| m.as_array()) {
            for msg in messages {
                let role = match msg.get("role").and_then(serde_json::Value::as_str) {
                    Some("assistant") => Role::Assistant,
                    _ => Role::User,
                };
                let text = msg
                    .get("content")
                    .and_then(|c| c.get("text"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                history.push(Arc::new(Message::new(
                    role,
                    vec![Content::Text { text }],
                    None,
                )));
            }
        }

        let resolved = self
            .registry
            .resolve(&self.model)
            .map_err(|e| kage_jsonrpc::RpcError::internal(format!("sampling: {e}")))?;
        let mut req = StreamRequest::new(resolved.model.clone(), history);
        req.system = params
            .get("systemPrompt")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        req.max_output_tokens = params
            .get("maxTokens")
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        req.workdir = Some(self.workdir.clone());
        req.env = self.env.clone();

        let cancel = CancelFlag::new();
        let stream = resolved
            .provider
            .stream(req, &cancel)
            .map_err(|e| kage_jsonrpc::RpcError::internal(format!("sampling stream: {e}")))?;
        let mut text = String::new();
        for event in stream {
            match event {
                Ok(ProviderEvent::TextDelta { delta }) => text.push_str(&delta),
                Ok(ProviderEvent::MessageEnd { .. }) => break,
                Ok(_) => {}
                Err(e) => {
                    return Err(kage_jsonrpc::RpcError::internal(format!("sampling: {e}")));
                }
            }
        }

        Ok(serde_json::json!({
            "role": "assistant",
            "content": { "type": "text", "text": text },
            "model": self.model,
            "stopReason": "endTurn",
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::Arc;

    use kage_core::environment::Environment;
    use kage_mcp::ServerRequestHandler;
    use kage_provider::testing::MockProvider;
    use kage_provider::{ProviderEvent, ProviderRegistry, StopReason};

    use kage_core::permissions::{PermissionAction, PermissionsConfig, ToolPermissionRules};

    use kage_core::config::{ShellConfig, ToolsConfig};

    use super::{SamplingHandler, merge_extra, serve_registry, serve_verdict};

    fn names(tools: &[&str]) -> Vec<String> {
        tools.iter().map(|t| (*t).to_owned()).collect()
    }

    fn stdio(command: &str) -> kage_core::config::McpServer {
        kage_core::config::McpServer {
            startup_timeout_secs: None,
            command: Some(command.to_owned()),
            args: Vec::new(),
            env: std::collections::BTreeMap::new(),
            url: None,
            headers: std::collections::BTreeMap::new(),
            disabled: false,
            oauth: None,
            disabled_tools: Vec::new(),
        }
    }

    #[test]
    #[expect(
        clippy::result_large_err,
        reason = "figment's jail uses its error type"
    )]
    fn configuration_fallbacks_and_server_replacements_use_the_ui_sink() {
        figment::Jail::expect_with(|jail| {
            let root = jail.directory().to_path_buf();
            jail.set_env(
                "XDG_CONFIG_HOME",
                root.join("config").to_string_lossy().as_ref(),
            );
            std::fs::create_dir_all(root.join("config/kage")).unwrap();
            std::fs::write(root.join("config/kage/config.toml"), "[invalid").unwrap();
            let toasts = kage_tui::toast::shared_toasts();
            let sink = kage_tui::hostlog::notification_host_log(toasts.clone());
            let mut config = super::merged_config(&root, None, &sink);
            assert!(config.servers.is_empty());
            config.servers.insert("both".into(), stdio("configured"));
            merge_extra(
                &mut config,
                [("both".into(), stdio("editor"))].into(),
                &sink,
            );
            assert!(super::sampling_handler(&root, &Environment::inherit(), &sink).is_none());
            let notifications = kage_core::sync::lock(&toasts);
            let logs = &notifications.history;
            assert_eq!(logs.len(), 3, "{logs:?}");
            assert_eq!(logs[0].kind, kage_tui::toast::ToastKind::Warning);
            assert!(logs[0].text.starts_with("mcp:"));
            assert_eq!(logs[1].kind, kage_tui::toast::ToastKind::Warning);
            assert!(logs[1].text.starts_with("mcp `both`:"));
            assert_eq!(logs[2].kind, kage_tui::toast::ToastKind::Error);
            assert!(logs[2].text.starts_with("mcp sampling:"));
            Ok(())
        });
    }

    #[test]
    fn extra_servers_join_and_win_a_name_clash() {
        let mut cfg = kage_core::config::McpConfig::default();
        cfg.servers.insert("both".into(), stdio("configured"));
        cfg.servers.insert("kept".into(), stdio("kept"));
        let extra = [("both", "editor"), ("new", "new")]
            .map(|(name, command)| (name.to_owned(), stdio(command)))
            .into();
        merge_extra(&mut cfg, extra, &kage_plugin::default_host_log());
        let commands: Vec<_> = cfg
            .servers
            .iter()
            .map(|(name, s)| (name.as_str(), s.command.as_deref().unwrap()))
            .collect();
        assert_eq!(
            commands,
            [("both", "editor"), ("kept", "kept"), ("new", "new")]
        );
    }

    fn renamed(rename: BTreeMap<String, String>) -> ToolsConfig {
        ToolsConfig {
            rename,
            ..ToolsConfig::default()
        }
    }

    #[test]
    fn serve_registry_refuses_a_disabled_tool_and_applies_limits() {
        let config: ToolsConfig =
            toml::from_str("[grep]\nenabled = false\n[read]\ndescription = \"Read it.\"\n")
                .unwrap();
        let err = serve_registry(&names(&["read", "grep"]), &ShellConfig::default(), &config)
            .unwrap_err();
        assert!(
            err.contains("`grep`") && err.contains("enabled = false"),
            "{err}"
        );
        let reg = serve_registry(&names(&["read"]), &ShellConfig::default(), &config).unwrap();
        assert_eq!(reg.list_for_provider()[0].description, "Read it.");
    }

    #[test]
    fn serve_registry_keeps_only_listed_tools() {
        let reg = serve_registry(
            &names(&["read", "ls"]),
            &ShellConfig::default(),
            &ToolsConfig::default(),
        )
        .unwrap();
        let mut listed: Vec<&str> = reg.names().collect();
        listed.sort_unstable();
        assert_eq!(listed, vec!["ls", "read"]);
        assert!(reg.get("shell").is_none());
    }

    #[test]
    fn serve_registry_applies_renames_to_the_advertised_names() {
        let renames = BTreeMap::from([("shell".to_owned(), "run_command".to_owned())]);
        let reg = serve_registry(
            &names(&["shell"]),
            &ShellConfig::default(),
            &renamed(renames),
        )
        .unwrap();
        let listed: Vec<String> = reg
            .list_for_provider()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(listed, vec!["run_command".to_owned()]);
    }

    #[test]
    fn serve_registry_keeps_a_tool_named_by_its_advertised_name() {
        let renames = BTreeMap::from([("shell".to_owned(), "run_command".to_owned())]);
        let reg = serve_registry(
            &names(&["run_command"]),
            &ShellConfig::default(),
            &renamed(renames),
        )
        .unwrap();
        let listed: Vec<String> = reg
            .list_for_provider()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(listed, vec!["run_command".to_owned()]);
    }

    #[test]
    fn serve_registry_rejects_unknown_tools() {
        let err = serve_registry(
            &names(&["read", "nope"]),
            &ShellConfig::default(),
            &ToolsConfig::default(),
        )
        .unwrap_err();
        assert!(err.contains("`nope`"), "{err}");
        // The known list names the whole registry, not just what the
        // caller asked for and kept.
        assert!(err.contains("grep"), "{err}");
        assert!(err.contains("write"), "{err}");
    }

    #[test]
    fn serve_verdict_refuses_ask_and_deny() {
        let mut permissions = PermissionsConfig::default();
        for (tool, default) in [
            ("shell", PermissionAction::Ask),
            ("write", PermissionAction::Deny),
        ] {
            permissions.tools.insert(
                tool.to_owned(),
                ToolPermissionRules {
                    default: Some(default),
                    ..ToolPermissionRules::default()
                },
            );
        }
        let workdir = tempfile::tempdir().unwrap();
        let workdir = workdir.path();
        let input = serde_json::json!({});
        assert!(serve_verdict(&permissions, workdir, "read", &input).is_none());
        let ask = serve_verdict(&permissions, workdir, "shell", &input).unwrap();
        assert!(ask.contains("cannot prompt"), "{ask}");
        let deny = serve_verdict(&permissions, workdir, "write", &input).unwrap();
        assert!(
            deny.contains("denied by [permissions.tools.write]"),
            "{deny}"
        );
    }

    #[test]
    fn serve_verdict_refuses_an_edit_outside_the_workdir_unless_allowed() {
        let outside = tempfile::tempdir().unwrap();
        let workdir = tempfile::tempdir().unwrap();
        let workdir = workdir.path();
        let target = outside.path().join("notes.txt");
        let input = serde_json::json!({ "path": target, "old_str": "a", "new_str": "b" });
        let mut permissions = PermissionsConfig::default();
        let refused = serve_verdict(&permissions, workdir, "edit", &input).unwrap();
        assert!(
            refused.contains("outside the working directory"),
            "{refused}"
        );
        let inside = serde_json::json!({ "path": "notes.txt", "old_str": "a", "new_str": "b" });
        assert!(serve_verdict(&permissions, workdir, "edit", &inside).is_none());
        permissions.tools.insert(
            "edit".to_owned(),
            ToolPermissionRules {
                default: Some(PermissionAction::Allow),
                ..ToolPermissionRules::default()
            },
        );
        assert!(serve_verdict(&permissions, workdir, "edit", &input).is_none());
    }

    #[test]
    fn sampling_runs_the_prompt_through_the_model() {
        let mock = MockProvider::replaying(vec![
            Ok(ProviderEvent::TextDelta {
                delta: "pong".into(),
            }),
            Ok(ProviderEvent::MessageEnd {
                stop_reason: StopReason::EndTurn,
                usage: kage_core::TokenUsage::default(),
            }),
        ]);
        let registry = ProviderRegistry::new().with(Arc::new(mock.clone()));
        let handler = SamplingHandler {
            registry,
            model: "mock:m".to_owned(),
            workdir: PathBuf::from("/work/project"),
            env: Environment::captured(vec![("CLIENT".into(), "editor".into())]),
        };

        let params = serde_json::json!({
            "messages": [
                { "role": "user", "content": { "type": "text", "text": "ping" } }
            ],
            "systemPrompt": "be brief",
            "maxTokens": 100,
        });
        let result = handler
            .handle("sampling/createMessage", &params)
            .expect("sampling is handled")
            .expect("sampling succeeds");
        assert_eq!(result["role"], "assistant");
        assert_eq!(result["content"]["text"], "pong");
        assert_eq!(result["model"], "mock:m");
        let req = mock.last_request().unwrap();
        assert_eq!(
            req.workdir.as_deref(),
            Some(std::path::Path::new("/work/project"))
        );
        assert_eq!(
            req.env.var("CLIENT").as_deref(),
            Some(std::ffi::OsStr::new("editor"))
        );
    }

    #[test]
    fn non_sampling_request_is_declined() {
        let registry = ProviderRegistry::new();
        let handler = SamplingHandler {
            registry,
            model: "mock:m".to_owned(),
            workdir: PathBuf::from("."),
            env: Environment::inherit(),
        };
        assert!(
            handler
                .handle("elicitation/create", &serde_json::Value::Null)
                .is_none()
        );
        assert!(handler.capabilities()["sampling"].is_object());
    }
}
