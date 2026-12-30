//! End-to-end MCP: drive the real `kage mcp serve` subprocess
//! through the client (spawn -> initialize -> tools/list -> call).

use std::collections::BTreeMap;

use kage_core::CancelFlag;
use kage_core::config::{McpConfig, McpServer};
use kage_mcp::{McpManager, McpServerHandle, tools_from_connection};
use kage_tools::ToolRegistry;
use kage_tools::tool::ToolContext;

/// `mcp.servers.kage` pointed at this test binary's `kage mcp serve`,
/// with every kage directory under `home`, so the subprocess never reads
/// or writes the developer's own config and sessions.
fn kage_serve_config(home: &std::path::Path) -> McpServer {
    McpServer {
        withheld: kage_core::config::WithheldEnv::default(),
        startup_timeout_secs: None,
        command: Some(env!("CARGO_BIN_EXE_kage").to_owned()),
        args: vec!["mcp".to_owned(), "serve".to_owned()],
        env: [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
        ]
        .into_iter()
        .map(|key| (key.to_owned(), home.join(key).display().to_string()))
        .collect(),
        url: None,
        headers: BTreeMap::new(),
        disabled: false,
        oauth: None,
        disabled_tools: Vec::new(),
    }
}

#[test]
fn spawn_kage_mcp_serve_and_round_trip_a_builtin_tool() {
    let home = tempfile::tempdir().unwrap();
    let cfg = kage_serve_config(home.path());

    let handle = McpServerHandle::spawn("kage", &cfg, &[], None).expect("spawn kage mcp serve");
    let conn = handle.connection();

    let defs = conn.list_tools().expect("tools/list");
    let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
    assert!(names.contains(&"ls"), "builtin `ls` exposed: {names:?}");
    assert!(names.contains(&"read"), "builtin `read` exposed: {names:?}");
    assert!(
        !names.contains(&"shell"),
        "`bash` is not served by default: {names:?}"
    );

    let tools = tools_from_connection(conn).expect("adapt tools");
    let ls = tools
        .iter()
        .find(|t| t.name() == "kage__ls")
        .expect("namespaced ls adapter");

    let cancel = CancelFlag::new();
    let cx = ToolContext::new(std::path::Path::new("."), &cancel);
    let out = ls
        .execute(serde_json::json!({}), &cx)
        .expect("ls executes over MCP");
    assert!(!out.is_error, "ls reported success: {}", out.text);
    let structured = out.structured.expect("the raw MCP result is preserved");
    let content = structured
        .get("content")
        .and_then(serde_json::Value::as_array)
        .expect("structuredContent carries the content array");
    let text = content
        .first()
        .and_then(|item| item.get("text"))
        .and_then(serde_json::Value::as_str)
        .expect("the first content item is a text block");
    assert_eq!(text, out.text, "the structured text is the server's own");
}

#[test]
fn manager_restart_respawns_and_keeps_tools_registered() {
    let home = tempfile::tempdir().unwrap();
    let mut cfg = McpConfig::default();
    cfg.servers
        .insert("kage".to_owned(), kage_serve_config(home.path()));

    let (mut manager, errors) = McpManager::spawn_all(&cfg, vec![], None);
    assert!(errors.is_empty(), "spawn errors: {errors:?}");
    assert_eq!(manager.len(), 1);

    let mut reg = ToolRegistry::new();
    let reg_errors = manager.register_into(&mut reg);
    assert!(reg_errors.is_empty(), "register errors: {reg_errors:?}");
    assert!(
        reg.get("kage__ls").is_some(),
        "ls registered before restart"
    );
    let before = reg.len();
    let pid_before = manager
        .server_pid("kage")
        .expect("the stdio server runs as a child process");

    manager
        .restart("kage", &mut reg)
        .expect("restart spawns a fresh server");

    assert!(
        reg.get("kage__ls").is_some(),
        "ls re-registered after restart"
    );
    assert_eq!(reg.len(), before, "tool set is identical after restart");
    let pid_after = manager
        .server_pid("kage")
        .expect("restart left a server running");
    assert_ne!(
        pid_before, pid_after,
        "restart must respawn, not keep the old process"
    );
}
