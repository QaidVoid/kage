//! Expand MCP prompt commands and resource mentions in a user prompt.
//!
//! The engine calls [`expand`] on the run thread before a prompt enters
//! history, so the TUI, ACP and print mode share one implementation and
//! the recorded message is exactly what the model receives. Two rules
//! apply, both only to servers in the session's catalog:
//!
//! - A first text block that starts with `/<server>:<prompt>` naming a
//!   prompt of a live server is replaced by that prompt's messages, with
//!   the rest of the text bound to its arguments ([`bind_arguments`]).
//! - Every `@<server>:<uri>` token is read with `resources/read`, once
//!   per distinct URI, and appended to the message as a
//!   [`kage_core::resource_block`]. The typed text stays as it is. A URI
//!   that still holds a `{name}` template placeholder is refused before
//!   any request.
//!
//! Resource text is capped at [`MAX_RESOURCE_TEXT`] per resource and
//! [`MAX_PROMPT_TEXT`] per prompt, with a line saying what was cut.

use std::sync::Arc;

use base64::Engine as _;
use kage_core::protocol::{McpPrompt, McpServerInfo, McpServerStatus};
use kage_core::{Content, MediaSource, Role, resource_block};
use serde_json::{Map, Value};

use crate::catalog::{PromptMessage, ResourceContents};
use crate::server::{McpConnection, McpError};

/// Bytes of text kept from one resource.
pub const MAX_RESOURCE_TEXT: usize = 64 * 1024;

/// Bytes of resource text kept across one prompt.
pub const MAX_PROMPT_TEXT: usize = 256 * 1024;

/// The most parts one resource may contribute to a prompt or a read.
pub const MAX_RESOURCE_PARTS: usize = 64;

/// Decoded bytes of image and audio media kept across one expansion.
pub const MAX_RESOURCE_MEDIA_BYTES: usize = 16 * 1024 * 1024;

/// Why a prompt could not be expanded. Nothing reaches the model.
#[derive(Debug, thiserror::Error)]
pub enum ExpandError {
    /// A required prompt argument was not given.
    #[error("mcp {server}:{prompt}: missing argument {argument}")]
    MissingArgument {
        /// Server name.
        server: String,
        /// Prompt name.
        prompt: String,
        /// The first missing argument.
        argument: String,
    },
    /// `prompts/get` failed.
    #[error("mcp {server}:{prompt}: {reason}")]
    Prompt {
        /// Server name.
        server: String,
        /// Prompt name.
        prompt: String,
        /// What the server or transport reported.
        reason: String,
    },
    /// A mention named a configured server that is not live.
    #[error("mcp {server}: {status}")]
    NotConnected {
        /// Server name.
        server: String,
        /// Why it is not live: `failed: <error>`, `needs login` or `not
        /// connected`.
        status: String,
    },
    /// A mentioned URI still holds a template placeholder.
    #[error("mcp {server}: {uri}: fill in {placeholder} first")]
    Placeholder {
        /// Server name.
        server: String,
        /// The mentioned URI.
        uri: String,
        /// The first placeholder, braces included.
        placeholder: String,
    },
    /// `resources/read` failed.
    #[error("mcp {server}: read {uri}: {reason}")]
    Read {
        /// Server name.
        server: String,
        /// The mentioned URI.
        uri: String,
        /// What the server or transport reported.
        reason: String,
    },
}

/// Split `text` into `(server, prompt, rest)` when, after leading
/// whitespace, it starts with `/<server>:<prompt>`. `rest` is the
/// trimmed text after the command.
#[must_use]
pub fn parse_prompt_command(text: &str) -> Option<(&str, &str, &str)> {
    let command = text.trim_start().strip_prefix('/')?;
    let (token, rest) = command
        .split_once(char::is_whitespace)
        .unwrap_or((command, ""));
    let (server, prompt) = token.split_once(':')?;
    (!server.is_empty() && !prompt.is_empty()).then_some((server, prompt, rest.trim()))
}

/// Every `@<server>:<uri>` token in `text` as `(server, uri)`, in order.
/// A token starts after whitespace or at the start of the text, the URI
/// runs to the next whitespace, and one trailing `.`, `,` or `;` is
/// dropped.
#[must_use]
pub fn find_mentions(text: &str) -> Vec<(&str, &str)> {
    text.split_whitespace()
        .filter_map(|word| {
            let (server, uri) = word.strip_prefix('@')?.split_once(':')?;
            let uri = uri.strip_suffix(['.', ',', ';']).unwrap_or(uri);
            (!server.is_empty() && !uri.is_empty()).then_some((server, uri))
        })
        .collect()
}

/// The first `{name}` template placeholder left in `uri`, braces
/// included.
#[must_use]
pub fn find_placeholder(uri: &str) -> Option<&str> {
    let start = uri.find('{')?;
    let len = uri[start..].find('}')?;
    (len > 1).then(|| &uri[start..=start + len])
}

/// Bind `rest` to `prompt`'s arguments: whitespace separated words in
/// declared order, with the last declared argument taking the
/// remainder. Absent optional arguments are left out.
///
/// # Errors
///
/// Returns the name of the first required argument without a value.
pub fn bind_arguments(prompt: &McpPrompt, rest: &str) -> Result<Map<String, Value>, String> {
    let mut arguments = Map::new();
    let mut rest = rest.trim();
    let last = prompt.arguments.len().saturating_sub(1);
    for (i, argument) in prompt.arguments.iter().enumerate() {
        let value = if i == last {
            std::mem::take(&mut rest)
        } else {
            let (word, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            rest = tail.trim_start();
            word
        };
        if value.is_empty() {
            if argument.required {
                return Err(argument.name.clone());
            }
            continue;
        }
        arguments.insert(argument.name.clone(), Value::String(value.to_owned()));
    }
    Ok(arguments)
}

/// Expand the prompt command and the resource mentions in `content`,
/// using the live connections in `clients` and the prompts listed in
/// `catalog`. Content without either comes back unchanged.
///
/// # Errors
///
/// Fails when a prompt command misses a required argument, `prompts/get`
/// fails, a mention names a configured server that is not live or a URI
/// with a template placeholder, or a mentioned resource cannot be read.
pub fn expand(
    content: Vec<Content>,
    clients: &[(String, Arc<McpConnection>)],
    catalog: &[McpServerInfo],
) -> Result<Vec<Content>, ExpandError> {
    let live = |server: &str| {
        clients
            .iter()
            .find(|(name, _)| name == server)
            .map(|(_, conn)| conn)
    };
    let mut budget = MAX_PROMPT_TEXT;
    let mut media_budget = MAX_RESOURCE_MEDIA_BYTES;
    let mut out = Vec::with_capacity(content.len());
    let mut mentions: Vec<(String, String, Arc<McpConnection>)> = Vec::new();
    let mut first_text = true;
    for block in content {
        let Content::Text { text } = block else {
            out.push(block);
            continue;
        };
        if std::mem::take(&mut first_text)
            && let Some((server, name, rest)) = parse_prompt_command(&text)
            && let Some(conn) = live(server)
            && let Some(prompt) = find_prompt(catalog, server, name)
        {
            let arguments =
                bind_arguments(prompt, rest).map_err(|argument| ExpandError::MissingArgument {
                    server: server.to_owned(),
                    prompt: name.to_owned(),
                    argument,
                })?;
            let messages = conn
                .get_prompt(name, arguments)
                .map_err(|err| ExpandError::Prompt {
                    server: server.to_owned(),
                    prompt: name.to_owned(),
                    reason: reason(&err),
                })?;
            out.extend(
                messages
                    .iter()
                    .map(|message| prompt_content(message, server, &mut budget, &mut media_budget)),
            );
            if !rest.is_empty() {
                // A prompt with no arguments bound none of the typed
                // words; keep them after the prompt messages.
                out.push(Content::Text {
                    text: rest.to_owned(),
                });
            }
            continue;
        }
        for (server, uri) in find_mentions(&text) {
            let Some(info) = catalog.iter().find(|info| info.name == server) else {
                continue;
            };
            if let Some(placeholder) = find_placeholder(uri) {
                return Err(ExpandError::Placeholder {
                    server: server.to_owned(),
                    uri: uri.to_owned(),
                    placeholder: placeholder.to_owned(),
                });
            }
            let conn = live(server).ok_or_else(|| ExpandError::NotConnected {
                server: server.to_owned(),
                status: not_live(&info.status),
            })?;
            if !mentions.iter().any(|(s, u, _)| s == server && u == uri) {
                mentions.push((server.to_owned(), uri.to_owned(), Arc::clone(conn)));
            }
        }
        out.push(Content::Text { text });
    }
    for (server, uri, conn) in mentions {
        let parts = conn
            .read_resource(&uri)
            .map_err(|err| read_error(&server, &uri, &err))?;
        let total = parts.len();
        let mut kept = 0;
        for part in parts.into_iter().take(MAX_RESOURCE_PARTS) {
            out.extend(image_label(&server, &part));
            out.push(resource_content(
                &server,
                part,
                &mut budget,
                &mut media_budget,
            ));
            kept += 1;
        }
        if total > kept {
            out.push(Content::Text {
                text: format!("[{} resource parts omitted: part limit]", total - kept),
            });
        }
    }
    Ok(out)
}

fn find_prompt<'a>(
    catalog: &'a [McpServerInfo],
    server: &str,
    name: &str,
) -> Option<&'a McpPrompt> {
    catalog
        .iter()
        .find(|info| info.name == server)?
        .prompts
        .iter()
        .find(|prompt| prompt.name == name)
}

/// The server's own message for an RPC error, else the whole error.
fn reason(err: &McpError) -> String {
    match err {
        McpError::Rpc { source, .. } => source.message.clone(),
        other => other.to_string(),
    }
}

/// A failed `resources/read` of `uri` on `server`.
pub(crate) fn read_error(server: &str, uri: &str, err: &McpError) -> ExpandError {
    ExpandError::Read {
        server: server.to_owned(),
        uri: uri.to_owned(),
        reason: reason(err),
    }
}

/// Why a server with `status` has no live connection.
fn not_live(status: &McpServerStatus) -> String {
    match status {
        McpServerStatus::Failed { error } => format!("failed: {error}"),
        McpServerStatus::NeedsAuth => "needs login".to_owned(),
        McpServerStatus::Starting => "still starting".to_owned(),
        McpServerStatus::Connected => "not connected".to_owned(),
    }
}

/// One prompt message as content. Assistant text is labelled and kept in
/// the user message, because providers disagree on role sequences.
fn prompt_content(
    message: &PromptMessage,
    server: &str,
    budget: &mut usize,
    media: &mut usize,
) -> Content {
    let content = mcp_content(&message.content, server, budget, media);
    match (message.role, content) {
        (Role::Assistant, Content::Text { text }) => Content::Text {
            text: format!("Assistant: {text}"),
        },
        (_, content) => content,
    }
}

/// An MCP content block (`text`, `image`, `audio`, `resource` or
/// `resource_link`) as kage content.
fn mcp_content(value: &Value, server: &str, budget: &mut usize, media: &mut usize) -> Content {
    let field = |key: &str| value.get(key).and_then(Value::as_str);
    let text = |text: String| Content::Text { text };
    match field("type") {
        Some("text") => text(field("text").unwrap_or_default().to_owned()),
        Some("image") => match field("data") {
            Some(data) => image(data, field("mimeType").unwrap_or("image/png"), media),
            None => text("[image omitted]".to_owned()),
        },
        Some("audio") => match field("data") {
            Some(data) => audio(data, field("mimeType").unwrap_or("audio/wav"), media),
            None => text("[audio omitted]".to_owned()),
        },
        Some("resource") => match embedded_resource(value.get("resource")) {
            Some(part) => resource_content(server, part, budget, media),
            None => text("[resource omitted]".to_owned()),
        },
        Some("resource_link") => {
            let uri = field("uri").unwrap_or_default();
            match field("name") {
                Some(name) => text(format!("Referenced resource: {uri} ({name})")),
                None => text(format!("Referenced resource: {uri}")),
            }
        }
        other => text(format!("[{} content omitted]", other.unwrap_or("unknown"))),
    }
}

fn embedded_resource(resource: Option<&Value>) -> Option<ResourceContents> {
    let resource = resource?;
    let field = |key: &str| resource.get(key).and_then(Value::as_str).map(str::to_owned);
    let uri = field("uri").unwrap_or_default();
    let mime_type = field("mimeType");
    if let Some(text) = field("text") {
        Some(ResourceContents::Text {
            uri,
            mime_type,
            text,
        })
    } else {
        field("blob").map(|data| ResourceContents::Blob {
            uri,
            mime_type,
            data,
        })
    }
}

/// The binary resource block naming a mentioned image blob, sent before
/// the image so the model and clients know where it came from.
fn image_label(server: &str, part: &ResourceContents) -> Option<Content> {
    match part {
        ResourceContents::Blob {
            uri,
            mime_type: Some(mime),
            data,
        } if mime.starts_with("image/") => Some(Content::Text {
            text: binary_block(uri, Some(server), mime, data),
        }),
        _ => None,
    }
}

/// A binary resource block, or a labelled error when `data` is not
/// valid base64.
fn binary_block(uri: &str, server: Option<&str>, mime: &str, data: &str) -> String {
    match decoded_len(data) {
        Some(bytes) => resource_block::render_binary(uri, server, mime, bytes),
        None => match server {
            Some(server) => format!("[binary resource {server}:{uri}: {mime}, invalid base64]"),
            None => format!("[binary resource {uri}: {mime}, invalid base64]"),
        },
    }
}

/// One part of a resource as content: text in a resource block, an image
/// blob as an image, and any other blob as an empty binary block.
fn resource_content(
    server: &str,
    part: ResourceContents,
    budget: &mut usize,
    media: &mut usize,
) -> Content {
    match part {
        ResourceContents::Text {
            uri,
            mime_type,
            text,
        } => Content::Text {
            text: resource_block::render(
                &uri,
                Some(server),
                mime_type.as_deref(),
                &cap(&text, budget),
            ),
        },
        ResourceContents::Blob {
            mime_type: Some(mime),
            data,
            ..
        } if mime.starts_with("image/") => image(&data, &mime, media),
        ResourceContents::Blob {
            uri,
            mime_type,
            data,
        } => Content::Text {
            text: binary_block(
                &uri,
                Some(server),
                mime_type.as_deref().unwrap_or("application/octet-stream"),
                &data,
            ),
        },
    }
}

fn image(data: &str, mime: &str, budget: &mut usize) -> Content {
    match take_media(data, budget) {
        MediaFit::Fits(_) => Content::Image {
            source: MediaSource::Base64 {
                data: data.to_owned(),
            },
            mime: mime.to_owned(),
        },
        MediaFit::Exceeds => Content::Text {
            text: "[image omitted: media budget reached]".to_owned(),
        },
        MediaFit::Invalid => Content::Text {
            text: "[image omitted: invalid base64]".to_owned(),
        },
    }
}

fn audio(data: &str, mime: &str, budget: &mut usize) -> Content {
    match take_media(data, budget) {
        MediaFit::Fits(_) => Content::Audio {
            source: MediaSource::Base64 {
                data: data.to_owned(),
            },
            mime: mime.to_owned(),
        },
        MediaFit::Exceeds => Content::Text {
            text: "[audio omitted: media budget reached]".to_owned(),
        },
        MediaFit::Invalid => Content::Text {
            text: "[audio omitted: invalid base64]".to_owned(),
        },
    }
}

/// Whether a media payload fits the remaining budget.
pub(crate) enum MediaFit {
    /// Valid base64 that fits, with its decoded size reserved.
    Fits(usize),
    /// Valid base64 larger than what is left of the budget.
    Exceeds,
    /// Not valid base64.
    Invalid,
}

/// Reserve `data`'s decoded size from `budget`, or report why it did
/// not fit.
pub(crate) fn take_media(data: &str, budget: &mut usize) -> MediaFit {
    let Some(bytes) = decoded_len(data) else {
        return MediaFit::Invalid;
    };
    if bytes > *budget {
        return MediaFit::Exceeds;
    }
    *budget -= bytes;
    MediaFit::Fits(bytes)
}

/// `text` cut to [`MAX_RESOURCE_TEXT`] and to what is left of `budget`,
/// with a line saying how much was kept.
pub(crate) fn cap(text: &str, budget: &mut usize) -> String {
    let limit = MAX_RESOURCE_TEXT.min(*budget);
    if text.len() <= limit {
        *budget -= text.len();
        return text.to_owned();
    }
    let mut kept = limit;
    while !text.is_char_boundary(kept) {
        kept -= 1;
    }
    *budget -= kept;
    format!(
        "{}\n[truncated: kept {kept} of {} bytes]",
        &text[..kept],
        text.len()
    )
}

/// Decoded size of a base64 string, or `None` when it is not valid
/// base64.
pub(crate) fn decoded_len(data: &str) -> Option<usize> {
    base64::engine::general_purpose::STANDARD
        .decode(data.trim_end())
        .ok()
        .map(|bytes| bytes.len())
}

#[cfg(test)]
mod tests {
    use kage_core::protocol::McpPromptArgument;
    use kage_jsonrpc::RpcError;
    use serde_json::json;

    use super::*;
    use crate::test_support::{Seen, scripted};

    fn text(text: &str) -> Content {
        Content::Text { text: text.into() }
    }

    fn argument(name: &str, required: bool) -> McpPromptArgument {
        McpPromptArgument {
            name: name.into(),
            description: None,
            required,
        }
    }

    fn prompt(name: &str, arguments: Vec<McpPromptArgument>) -> McpPrompt {
        McpPrompt {
            name: name.into(),
            description: None,
            arguments,
        }
    }

    fn info(name: &str, prompts: Vec<McpPrompt>) -> McpServerInfo {
        McpServerInfo {
            name: name.into(),
            status: McpServerStatus::Connected,
            tools: 0,
            resources: Vec::new(),
            templates: Vec::new(),
            prompts,
        }
    }

    type Clients = Vec<(String, Arc<McpConnection>)>;

    /// A live server `srv` with prompt `p(a, b, c)` whose `prompts/get`
    /// echoes its arguments, and resources whose text is their URI,
    /// except `test://missing` (an error), `test://big` (70 KiB) and
    /// `test://img` and `test://bin` (blobs).
    fn server() -> (Clients, Vec<McpServerInfo>, Seen) {
        let caps = json!({ "resources": {}, "prompts": {} });
        let (conn, _peer, seen) = scripted("srv", caps, |method, params| {
            let uri = params["uri"].as_str().unwrap_or_default();
            Ok(match (method, uri) {
                ("prompts/get", _) => json!({ "messages": [
                    { "role": "user", "content": { "type": "text", "text": params["arguments"].to_string() } },
                ] }),
                ("resources/read", "test://missing") => {
                    return Err(RpcError::new(-32002, "resource not found"));
                }
                ("resources/read", "test://big") => json!({ "contents": [
                    { "uri": uri, "text": "x".repeat(70 * 1024) },
                ] }),
                ("resources/read", "test://img") => json!({ "contents": [
                    { "uri": uri, "mimeType": "image/png", "blob": "aGk=" },
                ] }),
                ("resources/read", "test://bin") => json!({ "contents": [
                    { "uri": uri, "mimeType": "application/zip", "blob": "aGk=" },
                ] }),
                ("resources/read", "test://many") => {
                    let contents: Vec<Value> = (0..100)
                        .map(|n| {
                            json!({
                                "uri": format!("{uri}#{n}"),
                                "mimeType": "text/plain",
                                "text": "part",
                            })
                        })
                        .collect();
                    json!({ "contents": contents })
                }
                ("resources/read", _) => json!({ "contents": [
                    { "uri": uri, "mimeType": "text/plain", "text": uri },
                ] }),
                (other, _) => return Err(RpcError::method_not_found(other)),
            })
        });
        let catalog = vec![info(
            "srv",
            vec![prompt(
                "p",
                vec![
                    argument("a", true),
                    argument("b", false),
                    argument("c", false),
                ],
            )],
        )];
        (vec![("srv".into(), conn)], catalog, seen)
    }

    fn requests(seen: &Seen) -> Vec<(String, Value)> {
        seen.lock().unwrap().clone()
    }

    #[test]
    fn prompt_commands_parse_after_leading_whitespace() {
        assert_eq!(
            parse_prompt_command("  /srv:p one  two "),
            Some(("srv", "p", "one  two"))
        );
        assert_eq!(parse_prompt_command("/srv:p"), Some(("srv", "p", "")));
        assert_eq!(parse_prompt_command("/help"), None);
        assert_eq!(parse_prompt_command("/:p x"), None);
        assert_eq!(parse_prompt_command("say /srv:p"), None);
    }

    #[test]
    fn arguments_bind_in_order_and_the_last_takes_the_remainder() {
        let p = prompt(
            "p",
            vec![
                argument("a", true),
                argument("b", false),
                argument("c", false),
            ],
        );
        let bound = bind_arguments(&p, "one two three  four").unwrap();
        assert_eq!(
            Value::Object(bound),
            json!({ "a": "one", "b": "two", "c": "three  four" })
        );
        let bound = bind_arguments(&p, "one").unwrap();
        assert_eq!(Value::Object(bound), json!({ "a": "one" }));
        assert_eq!(bind_arguments(&p, "  "), Err("a".to_owned()));
        let bound = bind_arguments(&prompt("none", Vec::new()), "ignored").unwrap();
        assert!(bound.is_empty());
    }

    #[test]
    fn a_prompt_command_is_replaced_by_the_prompt_messages() {
        let (clients, catalog, seen) = server();
        let image = Content::Image {
            source: MediaSource::Base64 {
                data: "aGk=".into(),
            },
            mime: "image/png".into(),
        };
        let out = expand(
            vec![text(" /srv:p 0.7 terse and short"), image.clone()],
            &clients,
            &catalog,
        )
        .unwrap();
        assert_eq!(
            out,
            [
                text(r#"{"a":"0.7","b":"terse","c":"and short"}"#),
                text("0.7 terse and short"),
                image
            ]
        );
        assert_eq!(
            requests(&seen),
            [(
                "prompts/get".to_owned(),
                json!({ "name": "p", "arguments": { "a": "0.7", "b": "terse", "c": "and short" } })
            )]
        );
    }

    #[test]
    fn a_missing_required_argument_fails_before_any_request() {
        let (clients, catalog, seen) = server();
        let err = expand(vec![text("/srv:p")], &clients, &catalog).unwrap_err();
        assert_eq!(err.to_string(), "mcp srv:p: missing argument a");
        assert!(requests(&seen).is_empty());
    }

    #[test]
    fn a_zero_argument_prompt_keeps_the_typed_text() {
        let (clients, mut catalog, seen) = server();
        catalog[0].prompts.push(prompt("z", Vec::new()));
        let out = expand(vec![text("/srv:z hello world")], &clients, &catalog).unwrap();
        assert_eq!(out, [text("{}"), text("hello world")]);
        assert_eq!(
            requests(&seen),
            [(
                "prompts/get".to_owned(),
                json!({ "name": "z", "arguments": {} })
            )]
        );
        let out = expand(vec![text("/srv:z")], &clients, &catalog).unwrap();
        assert_eq!(out, [text("{}")]);
    }

    #[test]
    fn an_unknown_server_or_prompt_leaves_the_text_alone() {
        let (clients, catalog, seen) = server();
        for input in ["/nope:p x", "/srv:other x", "/help", "hi @nope:test://a"] {
            let out = expand(vec![text(input)], &clients, &catalog).unwrap();
            assert_eq!(out, [text(input)]);
        }
        assert!(requests(&seen).is_empty());
    }

    #[test]
    fn mentions_drop_trailing_punctuation_and_need_a_word_start() {
        assert_eq!(
            find_mentions("see @srv:test://a, @srv:test://b. and @srv:c;; me@srv:x @:y @srv:"),
            [("srv", "test://a"), ("srv", "test://b"), ("srv", "c;")]
        );
    }

    #[test]
    fn mentions_read_each_uri_once_and_append_blocks() {
        let (clients, catalog, seen) = server();
        let typed = "compare @srv:test://a with @srv:test://b; and @srv:test://a.";
        let out = expand(vec![text(typed)], &clients, &catalog).unwrap();
        assert_eq!(
            out,
            [
                text(typed),
                text(&resource_block::render(
                    "test://a",
                    Some("srv"),
                    Some("text/plain"),
                    "test://a"
                )),
                text(&resource_block::render(
                    "test://b",
                    Some("srv"),
                    Some("text/plain"),
                    "test://b"
                )),
            ]
        );
        let uris: Vec<Value> = requests(&seen)
            .into_iter()
            .map(|(_, p)| p["uri"].clone())
            .collect();
        assert_eq!(uris, [json!("test://a"), json!("test://b")]);
    }

    #[test]
    fn a_failing_read_or_a_dead_server_is_an_error() {
        let (clients, mut catalog, _seen) = server();
        let err = expand(vec![text("@srv:test://missing")], &clients, &catalog).unwrap_err();
        assert_eq!(
            err.to_string(),
            "mcp srv: read test://missing: resource not found"
        );
        catalog.push(McpServerInfo {
            status: McpServerStatus::Failed {
                error: "gone".into(),
            },
            ..info("down", Vec::new())
        });
        let err = expand(vec![text("@down:test://a")], &clients, &catalog).unwrap_err();
        assert_eq!(err.to_string(), "mcp down: failed: gone");
        catalog.push(McpServerInfo {
            status: McpServerStatus::NeedsAuth,
            ..info("remote", Vec::new())
        });
        let err = expand(vec![text("@remote:test://a")], &clients, &catalog).unwrap_err();
        assert_eq!(err.to_string(), "mcp remote: needs login");
    }

    #[test]
    fn a_mention_with_a_template_placeholder_is_refused_before_any_request() {
        let (clients, catalog, seen) = server();
        let err = expand(
            vec![text("@srv:test://a and @srv:test://item/{id}/{part}")],
            &clients,
            &catalog,
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "mcp srv: test://item/{id}/{part}: fill in {id} first"
        );
        assert!(requests(&seen).is_empty());
        assert_eq!(find_placeholder("test://a/{}"), None);
        assert_eq!(find_placeholder("test://a/{x"), None);
        assert_eq!(find_placeholder("test://a/x}{y}"), Some("{y}"));
    }

    #[test]
    fn resource_text_is_capped_with_a_line() {
        let (clients, catalog, _seen) = server();
        let out = expand(vec![text("@srv:test://big")], &clients, &catalog).unwrap();
        let Content::Text { text: block } = &out[1] else {
            panic!("{out:?}");
        };
        assert!(block.contains("\n[truncated: kept 65536 of 71680 bytes]\n</resource>"));
        let body = block.split_once('\n').unwrap().1;
        assert_eq!(body.matches('x').count(), MAX_RESOURCE_TEXT);

        let mut budget = 10;
        assert_eq!(cap("abcdef", &mut budget), "abcdef");
        assert_eq!(
            cap("ghijkl", &mut budget),
            "ghij\n[truncated: kept 4 of 6 bytes]"
        );
        assert_eq!(cap("m", &mut budget), "\n[truncated: kept 0 of 1 bytes]");
    }

    #[test]
    fn blobs_become_images_or_binary_blocks() {
        let (clients, catalog, _seen) = server();
        let out = expand(
            vec![text("@srv:test://img @srv:test://bin")],
            &clients,
            &catalog,
        )
        .unwrap();
        assert_eq!(
            out[1..],
            [
                text(&resource_block::render_binary(
                    "test://img",
                    Some("srv"),
                    "image/png",
                    2
                )),
                Content::Image {
                    source: MediaSource::Base64 {
                        data: "aGk=".into()
                    },
                    mime: "image/png".into(),
                },
                text(&resource_block::render_binary(
                    "test://bin",
                    Some("srv"),
                    "application/zip",
                    2
                )),
            ]
        );
    }

    #[test]
    fn a_resource_past_the_part_limit_is_truncated() {
        let (clients, catalog, _seen) = server();
        let out = expand(vec![text("@srv:test://many")], &clients, &catalog).unwrap();
        let blocks = out[1..]
            .iter()
            .filter(|block| matches!(block, Content::Text { text } if text.contains("<resource")))
            .count();
        assert_eq!(blocks, MAX_RESOURCE_PARTS);
        assert_eq!(
            out.last(),
            Some(&text(&format!(
                "[{} resource parts omitted: part limit]",
                100 - MAX_RESOURCE_PARTS
            )))
        );
    }

    #[test]
    fn media_past_the_budget_is_replaced_with_a_marker() {
        let mut budget = MAX_PROMPT_TEXT;
        let mut media = 3;
        let blob = ResourceContents::Blob {
            uri: "test://i".into(),
            mime_type: Some("image/png".into()),
            data: "aGk=".into(),
        };
        assert!(matches!(
            resource_content("srv", blob.clone(), &mut budget, &mut media),
            Content::Image { .. }
        ));
        assert_eq!(
            resource_content("srv", blob, &mut budget, &mut media),
            text("[image omitted: media budget reached]")
        );

        let mut media = 2;
        let audio = json!({ "type": "audio", "data": "aGk=", "mimeType": "audio/mpeg" });
        assert!(matches!(
            mcp_content(&audio, "srv", &mut budget, &mut media),
            Content::Audio { .. }
        ));
        assert_eq!(
            mcp_content(&audio, "srv", &mut budget, &mut media),
            text("[audio omitted: media budget reached]")
        );

        let mut media = 2;
        assert!(matches!(take_media("aGk=", &mut media), MediaFit::Fits(2)));
        assert_eq!(media, 0);
        assert!(matches!(take_media("aGk=", &mut media), MediaFit::Exceeds));
    }

    #[test]
    fn invalid_base64_is_labelled_instead_of_sized() {
        let mut budget = MAX_PROMPT_TEXT;
        let mut media = MAX_RESOURCE_MEDIA_BYTES;
        assert!(matches!(
            take_media("not base64!", &mut media),
            MediaFit::Invalid
        ));
        let blob = ResourceContents::Blob {
            uri: "test://bin".into(),
            mime_type: Some("application/zip".into()),
            data: "not base64!".into(),
        };
        assert_eq!(
            resource_content("srv", blob, &mut budget, &mut media),
            text("[binary resource srv:test://bin: application/zip, invalid base64]")
        );
    }

    #[test]
    fn prompt_results_map_every_content_kind() {
        let mut budget = MAX_PROMPT_TEXT;
        let mut media = MAX_RESOURCE_MEDIA_BYTES;
        let message = |role: Role, content: Value| PromptMessage { role, content };
        let contents: Vec<Content> = [
            message(Role::Assistant, json!({ "type": "text", "text": "sure" })),
            message(
                Role::User,
                json!({ "type": "image", "data": "aGk=", "mimeType": "image/jpeg" }),
            ),
            message(
                Role::User,
                json!({ "type": "resource", "resource": { "uri": "test://r", "text": "body" } }),
            ),
            message(
                Role::User,
                json!({ "type": "resource_link", "uri": "test://l", "name": "L" }),
            ),
            message(
                Role::User,
                json!({ "type": "audio", "data": "SUQz", "mimeType": "audio/mpeg" }),
            ),
            message(Role::User, json!({ "type": "audio" })),
        ]
        .iter()
        .map(|m| prompt_content(m, "srv", &mut budget, &mut media))
        .collect();
        assert_eq!(
            contents,
            [
                text("Assistant: sure"),
                Content::Image {
                    source: MediaSource::Base64 {
                        data: "aGk=".into()
                    },
                    mime: "image/jpeg".into(),
                },
                text(&resource_block::render(
                    "test://r",
                    Some("srv"),
                    None,
                    "body"
                )),
                text("Referenced resource: test://l (L)"),
                Content::Audio {
                    source: MediaSource::Base64 {
                        data: "SUQz".into()
                    },
                    mime: "audio/mpeg".into(),
                },
                text("[audio omitted]"),
            ]
        );
    }
}
