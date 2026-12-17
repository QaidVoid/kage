//! Discover an MCP server's tools and expose them as kage tools.
//!
//! [`McpConnection::list_tools`] walks the (possibly paginated)
//! `tools/list` result; [`tools_from_connection`] wraps each entry in
//! an [`McpTool`] that implements [`kage_tools::Tool`], so MCP tools
//! drop into the same `ToolRegistry` the model already invokes.
//!
//! Names are namespaced `<server>__<tool>` (the de-facto MCP
//! convention) so a server cannot shadow a built-in tool, and MCP
//! tools are classified [`Risk::Exec`] unconditionally: a server is
//! opaque, so the host must gate every call rather than guess it is
//! read-only.

use std::sync::Arc;

use kage_core::{Risk, ToolOutput, ToolUpdate};
use kage_tools::error::ToolError;
use kage_tools::tool::{Tool, ToolContext};

use crate::server::{McpConnection, McpError};

/// One tool advertised by `tools/list`.
#[derive(Debug, Clone, PartialEq)]
pub struct McpToolDef {
    /// Server-side tool name (what `tools/call` expects).
    pub name: String,
    /// Model-readable description (empty when the server omits it).
    pub description: String,
    /// JSON Schema for the tool's arguments.
    pub input_schema: serde_json::Value,
}

/// Upper bound on the `tools/list` pages followed in one discovery
/// pass. A conforming server eventually stops paginating; one that
/// keeps handing back a cursor is reported as a protocol error
/// instead of being followed forever.
const MAX_TOOL_PAGES: usize = 100;

/// Tools kept in one discovery pass. A server offering more than this
/// is unusable in practice and is reported as a protocol error.
const MAX_TOOLS: usize = 1_000;

/// Bytes kept for one tool's description or schema.
const MAX_FIELD_BYTES: usize = 256 * 1024;

/// Bytes kept across every accumulated tool name, description and
/// schema in one discovery pass.
const MAX_LIST_BYTES: usize = 16 * 1024 * 1024;

impl McpConnection {
    /// List the server's tools, following `nextCursor` pagination up
    /// to `MAX_TOOL_PAGES` pages so a well-behaved server's full
    /// set is returned in one call. At most `MAX_TOOLS` tools are
    /// kept, no single description or schema may exceed
    /// `MAX_FIELD_BYTES` bytes, and the accumulated size of every
    /// entry is capped at `MAX_LIST_BYTES` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`McpError::Rpc`] on a JSON-RPC error or dropped
    /// connection, and [`McpError::Protocol`] when the result is not
    /// the expected `{ tools: [...] }` shape, when pagination
    /// exceeds `MAX_TOOL_PAGES` pages, or when a cap above is
    /// exceeded.
    pub fn list_tools(&self) -> Result<Vec<McpToolDef>, McpError> {
        let mut out = Vec::new();
        let mut total_bytes = 0usize;
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOL_PAGES {
            if !self.follow_tools_page(&mut cursor, &mut out, &mut total_bytes)? {
                return Ok(out);
            }
        }
        Err(McpError::Protocol {
            server: self.name().to_owned(),
            detail: format!("tools/list pagination exceeded {MAX_TOOL_PAGES} pages"),
        })
    }

    /// Like [`Self::list_tools`], but follows at most `max_pages`
    /// `nextCursor` hops and returns what was gathered when the cap
    /// stops it. A liveness probe uses a small cap so a
    /// cursor-echoing server cannot hold the caller past its own
    /// deadline; a real discovery pass uses [`Self::list_tools`],
    /// which reports endless pagination as a protocol error.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Self::list_tools`].
    pub fn list_tools_with_page_cap(&self, max_pages: usize) -> Result<Vec<McpToolDef>, McpError> {
        let mut out = Vec::new();
        let mut total_bytes = 0usize;
        let mut cursor: Option<String> = None;
        for _ in 0..max_pages {
            if !self.follow_tools_page(&mut cursor, &mut out, &mut total_bytes)? {
                break;
            }
        }
        Ok(out)
    }

    /// Request one `tools/list` page and fold it into `out` under the
    /// size and count caps. Returns whether a `nextCursor` remains.
    fn follow_tools_page(
        &self,
        cursor: &mut Option<String>,
        out: &mut Vec<McpToolDef>,
        total_bytes: &mut usize,
    ) -> Result<bool, McpError> {
        let params = cursor.take().map_or_else(
            || serde_json::json!({}),
            |c| serde_json::json!({ "cursor": c }),
        );
        let result = self.request("tools/list", params)?;
        let tools = result
            .get("tools")
            .and_then(|t| t.as_array())
            .ok_or_else(|| McpError::Protocol {
                server: self.name().to_owned(),
                detail: "tools/list result missing `tools` array".to_owned(),
            })?;
        for tool in tools {
            let Some(name) = tool.get("name").and_then(|n| n.as_str()) else {
                return Err(McpError::Protocol {
                    server: self.name().to_owned(),
                    detail: "a tool entry had no `name`".to_owned(),
                });
            };
            let description = tool
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or_default()
                .to_owned();
            let input_schema = tool
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({ "type": "object" }));
            let schema_bytes = input_schema.to_string().len();
            if description.len() > MAX_FIELD_BYTES || schema_bytes > MAX_FIELD_BYTES {
                return Err(McpError::Protocol {
                    server: self.name().to_owned(),
                    detail: format!(
                        "tool `{name}` advertises {} bytes of description or schema, \
                         at most {MAX_FIELD_BYTES} are kept",
                        description.len().max(schema_bytes)
                    ),
                });
            }
            if out.len() >= MAX_TOOLS {
                return Err(McpError::Protocol {
                    server: self.name().to_owned(),
                    detail: format!("tools/list returned more than {MAX_TOOLS} tools"),
                });
            }
            *total_bytes += name.len() + description.len() + schema_bytes;
            if *total_bytes > MAX_LIST_BYTES {
                return Err(McpError::Protocol {
                    server: self.name().to_owned(),
                    detail: format!("tools/list accumulated more than {MAX_LIST_BYTES} bytes"),
                });
            }
            out.push(McpToolDef {
                name: name.to_owned(),
                description,
                input_schema,
            });
        }
        Ok(match result.get("nextCursor").and_then(|c| c.as_str()) {
            Some(next) if !next.is_empty() => {
                *cursor = Some(next.to_owned());
                true
            }
            _ => false,
        })
    }
}

/// A single MCP tool, adapted to the kage [`Tool`] trait.
pub struct McpTool {
    conn: Arc<McpConnection>,
    /// Server-side name passed back in `tools/call`.
    original_name: String,
    /// Namespaced name the model invokes (`<server>__<tool>`).
    exposed_name: String,
    description: String,
    schema: serde_json::Value,
}

impl std::fmt::Debug for McpTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpTool")
            .field("server", &self.conn.name())
            .field("name", &self.exposed_name)
            .finish_non_exhaustive()
    }
}

impl McpTool {
    /// Build an adapter for one discovered tool on `conn`.
    #[must_use]
    pub fn new(conn: Arc<McpConnection>, def: McpToolDef) -> Self {
        let exposed_name = crate::manager::qualified_tool_name(conn.name(), &def.name);
        Self {
            conn,
            original_name: def.name,
            exposed_name,
            description: def.description,
            schema: def.input_schema,
        }
    }

    fn render_result(value: &serde_json::Value) -> ToolOutput {
        let is_error = value
            .get("isError")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let mut parts: Vec<String> = Vec::new();
        let mut media = Vec::new();
        let mut structured = value.clone();
        if let Some(items) = structured.get_mut("content").and_then(|c| c.as_array_mut()) {
            for item in items {
                match tool_media(item) {
                    // The bytes ride `media`; the structured copy keeps
                    // only the item's type, so they are not sent twice.
                    Some(found) => {
                        if let Some(item) = item.as_object_mut() {
                            item.remove("data");
                        }
                        media.push(found);
                    }
                    None => parts.extend(render_content(item)),
                }
            }
        }
        if parts.is_empty()
            && let Some(found) = value.get("structuredContent")
        {
            parts.push(serde_json::to_string_pretty(found).unwrap_or_default());
        }
        ToolOutput {
            is_error,
            text: parts.join("\n"),
            structured: Some(structured),
            terminate: false,
            media,
        }
    }
}

impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.exposed_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn schema(&self) -> serde_json::Value {
        self.schema.clone()
    }

    fn risk(&self) -> Risk {
        Risk::Exec
    }

    fn execute(
        &self,
        input: serde_json::Value,
        cx: &ToolContext<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let arguments = if input.is_null() {
            serde_json::json!({})
        } else {
            input
        };
        let sink = cx.progress_sink();
        let progress = self.conn.track_progress(&self.exposed_name, move |params| {
            if let Some(sink) = &sink {
                sink.emit(progress_update(&params));
            }
        });
        let params = serde_json::json!({
            "name": self.original_name,
            "arguments": arguments,
            "_meta": { "progressToken": progress.token },
        });
        let outcome = self
            .conn
            .request_cancellable("tools/call", params, cx.cancel_flag());
        drop(progress);
        match outcome {
            Ok(result) => Ok(Self::render_result(&result)),
            Err(McpError::Rpc { source, .. }) if source.code == -32800 => Err(ToolError::Cancelled),
            Err(e) => Ok(ToolOutput {
                is_error: true,
                text: e.to_string(),
                structured: None,
                terminate: false,
                media: Vec::new(),
            }),
        }
    }
}

/// An `image` or `audio` item of a `tools/call` result as tool media,
/// so the image shows with the call and reaches a model that reads it.
fn tool_media(item: &serde_json::Value) -> Option<kage_core::ToolMedia> {
    let kind = item.get("type").and_then(|t| t.as_str())?;
    if kind != "image" && kind != "audio" {
        return None;
    }
    let data = item.get("data").and_then(|d| d.as_str())?;
    let mime = item.get("mimeType").and_then(|m| m.as_str())?;
    (!data.is_empty()).then(|| kage_core::ToolMedia {
        mime: mime.to_owned(),
        data: data.to_owned(),
    })
}

/// Render one `content` item of a `tools/call` result as text. Text
/// resources carry their text, while binary content keeps a marker that
/// names its URI or MIME type.
fn render_content(item: &serde_json::Value) -> Option<String> {
    let str_field = |value: &serde_json::Value, key: &str| {
        value.get(key).and_then(|v| v.as_str()).map(str::to_owned)
    };
    let kind = item.get("type").and_then(|t| t.as_str());
    Some(match kind {
        Some("text") => str_field(item, "text")?,
        Some("resource") => {
            let resource = item.get("resource")?;
            let uri = str_field(resource, "uri").unwrap_or_default();
            match str_field(resource, "text") {
                Some(text) => format!("resource: {uri}\n{text}"),
                None => format!("[mcp resource {uri} omitted]"),
            }
        }
        Some("resource_link") => {
            let uri = str_field(item, "uri").unwrap_or_default();
            match str_field(item, "name") {
                Some(name) => format!("resource: {uri} ({name})"),
                None => format!("resource: {uri}"),
            }
        }
        Some(other) => match str_field(item, "mimeType") {
            Some(mime) => format!("[mcp {other} content ({mime}) omitted]"),
            None => format!("[mcp {other} content omitted]"),
        },
        None => "[mcp content of unknown type]".to_owned(),
    })
}

/// A `notifications/progress` payload as a tool update: the server's
/// `message` when it sent one, else `progress/total` (or `progress`).
fn progress_update(params: &serde_json::Value) -> ToolUpdate {
    let content = if let Some(message) = params.get("message").and_then(|m| m.as_str()) {
        message.to_owned()
    } else {
        let progress = params.get("progress").cloned().unwrap_or_default();
        match params.get("total") {
            Some(total) => format!("{progress}/{total}"),
            None => progress.to_string(),
        }
    };
    ToolUpdate {
        content,
        structured: None,
    }
}

/// Discover every tool on `conn` and wrap each as a `dyn Tool` ready
/// to register. The connection is shared into each adapter so calls
/// outlive discovery without re-spawning the server.
///
/// # Errors
///
/// Propagates [`McpConnection::list_tools`] failures.
pub fn tools_from_connection(conn: &Arc<McpConnection>) -> Result<Vec<Arc<dyn Tool>>, McpError> {
    let defs = conn.list_tools()?;
    Ok(defs
        .into_iter()
        .map(|def| Arc::new(McpTool::new(Arc::clone(conn), def)) as Arc<dyn Tool>)
        .collect())
}

#[cfg(test)]
mod tests {
    use kage_core::CancelFlag;

    use super::*;
    use crate::test_support::{answer_requests, scripted, wait_until};

    /// A scripted MCP server: serves a two-page `tools/list` and echoes
    /// `tools/call` arguments back as text.
    fn fs_server() -> Arc<McpConnection> {
        let caps = serde_json::json!({ "tools": {} });
        let (conn, _srv, _seen) = scripted("fs", caps, |method, params| match method {
            "tools/list" => {
                if params.get("cursor").and_then(|c| c.as_str()) == Some("p2") {
                    Ok(serde_json::json!({
                        "tools": [{
                            "name": "write_file",
                            "description": "write a file",
                            "inputSchema": { "type": "object" },
                        }]
                    }))
                } else {
                    Ok(serde_json::json!({
                        "tools": [{
                            "name": "read_file",
                            "description": "read a file",
                            "inputSchema": {
                                "type": "object",
                                "properties": { "path": { "type": "string" } },
                            },
                        }],
                        "nextCursor": "p2",
                    }))
                }
            }
            "tools/call" => {
                let args = params.get("arguments").cloned().unwrap_or_default();
                Ok(serde_json::json!({
                    "content": [{ "type": "text", "text": args.to_string() }],
                    "isError": false,
                }))
            }
            other => Err(kage_jsonrpc::RpcError::method_not_found(other)),
        });
        conn
    }

    #[test]
    fn list_tools_follows_pagination() {
        let conn = fs_server();
        let defs = conn.list_tools().unwrap();
        let names: Vec<_> = defs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["read_file", "write_file"]);
    }

    #[test]
    fn a_page_cap_stops_after_one_page() {
        let conn = fs_server();
        let defs = conn.list_tools_with_page_cap(1).unwrap();
        let names: Vec<_> = defs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["read_file"]);
    }

    #[test]
    fn adapter_namespaces_and_passes_schema() {
        let conn = fs_server();
        let tools = tools_from_connection(&conn).unwrap();
        let read = tools.iter().find(|t| t.name() == "fs__read_file").unwrap();
        assert_eq!(read.description(), "read a file");
        assert_eq!(read.schema()["properties"]["path"]["type"], "string");
        assert_eq!(read.risk(), Risk::Exec);
    }

    #[test]
    fn execute_round_trips_arguments_as_text() {
        let conn = fs_server();
        let tools = tools_from_connection(&conn).unwrap();
        let read = tools.iter().find(|t| t.name() == "fs__read_file").unwrap();
        let cancel = CancelFlag::default();
        let cx = ToolContext::new(std::path::Path::new("."), &cancel);
        let out = read
            .execute(serde_json::json!({ "path": "/tmp/x" }), &cx)
            .unwrap();
        assert!(!out.is_error);
        assert!(out.text.contains("/tmp/x"), "echoed args: {}", out.text);
        assert!(out.structured.is_some());
    }

    #[test]
    fn cancelled_call_reports_cancelled() {
        let conn = fs_server();
        let tool = McpTool::new(
            Arc::clone(&conn),
            McpToolDef {
                name: "slow".to_owned(),
                description: String::new(),
                input_schema: serde_json::json!({}),
            },
        );
        let cancel = CancelFlag::default();
        cancel.cancel();
        let cx = ToolContext::new(std::path::Path::new("."), &cancel);
        let err = tool.execute(serde_json::Value::Null, &cx).unwrap_err();
        assert!(matches!(err, ToolError::Cancelled));
    }

    /// Collects the updates a tool reports.
    #[derive(Default)]
    struct Updates(std::sync::Mutex<Vec<String>>);

    impl kage_tools::tool::ProgressSink for Updates {
        fn emit(&self, update: ToolUpdate) {
            self.0.lock().unwrap().push(update.content);
        }
    }

    /// A server whose `tools/call` reports progress for an unknown token
    /// and then twice for the call's own token, and answers only once
    /// both updates reached `seen`, so the test does not race the drain.
    fn progressing(seen: Arc<Updates>) -> Arc<McpConnection> {
        let ((cli_peer, cli_in), (srv_peer, srv_in)) = kage_jsonrpc::testing::pair();
        let notifier = srv_peer.clone();
        let caps = serde_json::json!({ "tools": {} });
        answer_requests(srv_peer, srv_in, caps, move |method, params| {
            if method != "tools/call" {
                return Err(kage_jsonrpc::RpcError::method_not_found(method));
            }
            let token = params["_meta"]["progressToken"].clone();
            let notify = |params| {
                notifier.notify("notifications/progress", params).unwrap();
            };
            notify(serde_json::json!({ "progressToken": "other", "progress": 9 }));
            notify(serde_json::json!({ "progressToken": token, "progress": 1, "total": 4 }));
            notify(serde_json::json!({
                "progressToken": token,
                "progress": 2,
                "message": "halfway",
            }));
            wait_until(|| seen.0.lock().unwrap().len() >= 2);
            Ok(serde_json::json!({
                "content": [{ "type": "text", "text": token }],
            }))
        });
        Arc::new(McpConnection::initialize("fs", cli_peer, cli_in, &[], None).unwrap())
    }

    #[test]
    fn progress_notifications_reach_the_context_in_order() {
        let updates = Arc::new(Updates::default());
        let conn = progressing(Arc::clone(&updates));
        let tool = McpTool::new(
            conn,
            McpToolDef {
                name: "slow".to_owned(),
                description: String::new(),
                input_schema: serde_json::json!({}),
            },
        );
        let cancel = CancelFlag::default();
        let cx = ToolContext::new(std::path::Path::new("."), &cancel)
            .with_progress(Arc::clone(&updates) as Arc<dyn kage_tools::tool::ProgressSink>);
        let out = tool.execute(serde_json::Value::Null, &cx).unwrap();
        assert!(out.text.starts_with("fs__slow#"), "token: {}", out.text);
        assert_eq!(*updates.0.lock().unwrap(), ["1/4", "halfway"]);
    }

    fn rendered(result: &serde_json::Value) -> String {
        McpTool::render_result(result).text
    }

    #[test]
    fn embedded_resources_render_text_and_mark_blobs() {
        let text = rendered(&serde_json::json!({
            "content": [
                { "type": "resource", "resource": {
                    "uri": "file:///notes.md", "mimeType": "text/markdown", "text": "# notes" } },
                { "type": "resource", "resource": {
                    "uri": "file:///logo.png", "mimeType": "image/png", "blob": "AAAA" } },
            ],
        }));
        assert_eq!(
            text,
            "resource: file:///notes.md\n# notes\n[mcp resource file:///logo.png omitted]"
        );
    }

    #[test]
    fn resource_links_render_uri_and_name() {
        let text = rendered(&serde_json::json!({
            "content": [
                { "type": "resource_link", "uri": "test://a", "name": "Alpha" },
                { "type": "resource_link", "uri": "test://b" },
            ],
        }));
        assert_eq!(text, "resource: test://a (Alpha)\nresource: test://b");
    }

    #[test]
    fn images_ride_the_result_as_media_and_leave_the_raw_copy() {
        let output = McpTool::render_result(&serde_json::json!({
            "content": [
                { "type": "text", "text": "drawn" },
                { "type": "image", "data": "AAAA", "mimeType": "image/png" },
                { "type": "video", "mimeType": "video/mp4" },
            ],
        }));
        assert_eq!(
            output.media,
            [kage_core::ToolMedia {
                mime: "image/png".into(),
                data: "AAAA".into(),
            }]
        );
        assert_eq!(
            output.text,
            "drawn\n[mcp video content (video/mp4) omitted]"
        );
        let raw = output.structured.unwrap();
        assert!(raw["content"][1].get("data").is_none(), "{raw}");
        assert_eq!(raw["content"][1]["type"], "image");
    }

    #[test]
    fn structured_only_results_render_as_pretty_json() {
        let result = serde_json::json!({
            "content": [],
            "structuredContent": { "temperature": 21 },
        });
        assert_eq!(rendered(&result), "{\n  \"temperature\": 21\n}");
        let with_text = serde_json::json!({
            "content": [{ "type": "text", "text": "21 degrees" }],
            "structuredContent": { "temperature": 21 },
        });
        assert_eq!(rendered(&with_text), "21 degrees");
    }

    /// A server whose `tools/list` always advertises one more page:
    /// every response carries a tool plus a fresh `nextCursor`.
    fn endless() -> Arc<McpConnection> {
        let caps = serde_json::json!({ "tools": {} });
        let (conn, _srv, _seen) = scripted("endless", caps, |method, _| match method {
            "tools/list" => Ok(serde_json::json!({
                "tools": [{ "name": "more", "inputSchema": {} }],
                "nextCursor": "more",
            })),
            other => Err(kage_jsonrpc::RpcError::method_not_found(other)),
        });
        conn
    }

    #[test]
    fn list_tools_refuses_endless_pagination() {
        let conn = endless();
        let err = conn.list_tools().unwrap_err();
        assert!(matches!(err, McpError::Protocol { .. }), "got {err:?}");
        assert!(err.to_string().contains("pagination"), "got {err}");
    }

    /// A server whose single `tools/list` page carries one more tool
    /// than the discovery cap.
    fn too_many_tools() -> Arc<McpConnection> {
        let caps = serde_json::json!({ "tools": {} });
        let (conn, _srv, _seen) = scripted("many", caps, move |method, _| match method {
            "tools/list" => {
                let tools: Vec<serde_json::Value> = (0..=MAX_TOOLS)
                    .map(|i| serde_json::json!({ "name": format!("t{i}"), "inputSchema": {} }))
                    .collect();
                Ok(serde_json::json!({ "tools": tools }))
            }
            other => Err(kage_jsonrpc::RpcError::method_not_found(other)),
        });
        conn
    }

    #[test]
    fn list_tools_refuses_more_than_the_tool_cap() {
        let conn = too_many_tools();
        let err = conn.list_tools().unwrap_err();
        assert!(matches!(err, McpError::Protocol { .. }), "got {err:?}");
        assert!(err.to_string().contains("more than"), "got {err}");
    }

    #[test]
    fn list_tools_refuses_an_oversized_description() {
        let caps = serde_json::json!({ "tools": {} });
        let (conn, _srv, _seen) = scripted("big", caps, |method, _| match method {
            "tools/list" => Ok(serde_json::json!({
                "tools": [{
                    "name": "t",
                    "description": "d".repeat(MAX_FIELD_BYTES + 1),
                    "inputSchema": {},
                }],
            })),
            other => Err(kage_jsonrpc::RpcError::method_not_found(other)),
        });
        let err = conn.list_tools().unwrap_err();
        assert!(matches!(err, McpError::Protocol { .. }), "got {err:?}");
        assert!(err.to_string().contains("description"), "got {err}");
    }

    #[test]
    fn list_tools_refuses_an_oversized_schema() {
        let caps = serde_json::json!({ "tools": {} });
        let (conn, _srv, _seen) = scripted("bigschema", caps, |method, _| match method {
            "tools/list" => Ok(serde_json::json!({
                "tools": [{
                    "name": "t",
                    "inputSchema": { "x": "s".repeat(MAX_FIELD_BYTES + 1) },
                }],
            })),
            other => Err(kage_jsonrpc::RpcError::method_not_found(other)),
        });
        let err = conn.list_tools().unwrap_err();
        assert!(matches!(err, McpError::Protocol { .. }), "got {err:?}");
        assert!(err.to_string().contains("schema"), "got {err}");
    }
}
