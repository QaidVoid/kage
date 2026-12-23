//! A rehearsal host for typed display details, built only for tests.
//!
//! [`serve`] speaks real ACP and offers the display capability, which the
//! ordinary host does not. The host uses prepared results and runs no
//! model or tool.

use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use kage_acp::acp::{
    AgentCapabilities, AgentMeta, InitializeRequest, InitializeResponse, KageAgentInfo,
    NewSessionRequest, NewSessionResponse, PROTOCOL_VERSION, PromptRequest, PromptResponse,
    SessionUpdate, StopReason, ToolCall, ToolCallStatus, ToolKind,
};
use kage_acp::agent::{Agent, PromptContext, serve_agent};
use kage_client::display::encode;
use kage_client::wire::display::{Offer, VERSION, negotiate};
use kage_core::display::Display;
use kage_jsonrpc::RpcError;

/// Serves one connection that answers every prompt with `results`, each
/// as a finished tool call. A client that did not agree to display
/// details receives their canonical text alone.
///
/// # Errors
///
/// Returns an [`RpcError`] for a fatal transport failure.
pub(super) fn serve<R, W>(reader: R, writer: W, results: Vec<Display>) -> Result<(), RpcError>
where
    R: BufRead + Send + 'static,
    W: Write + Send + 'static,
{
    serve_agent(reader, writer, |_| Rehearsal {
        results,
        negotiated: AtomicBool::new(false),
    })
}

struct Rehearsal {
    results: Vec<Display>,
    negotiated: AtomicBool,
}

impl Agent for Rehearsal {
    fn initialize(&self, req: InitializeRequest) -> InitializeResponse {
        let response = InitializeResponse {
            protocol_version: PROTOCOL_VERSION,
            agent_capabilities: AgentCapabilities::default(),
            agent_info: None,
            auth_methods: Vec::new(),
            meta: Some(AgentMeta {
                kage: Some(KageAgentInfo {
                    display: Some(Offer { version: VERSION }),
                    ..KageAgentInfo::default()
                }),
            }),
        };
        self.negotiated
            .store(negotiate(&req, &response), Ordering::SeqCst);
        response
    }

    fn new_session(&self, _req: NewSessionRequest) -> Result<NewSessionResponse, RpcError> {
        Ok(NewSessionResponse {
            session_id: "rehearsal".to_owned(),
            config_options: Vec::new(),
            modes: None,
        })
    }

    fn prompt(&self, _req: PromptRequest, ctx: &PromptContext) -> Result<PromptResponse, RpcError> {
        let negotiated = self.negotiated.load(Ordering::SeqCst);
        for (index, result) in self.results.iter().enumerate() {
            ctx.update(SessionUpdate::ToolCall(ToolCall {
                tool_call_id: format!("result-{index}"),
                title: "result".to_owned(),
                name: None,
                locations: None,
                kind: ToolKind::Other,
                status: ToolCallStatus::Completed,
                content: vec![encode(result.clone(), negotiated)],
                raw_input: None,
                raw_output: None,
                meta: None,
            }))?;
        }
        Ok(PromptResponse {
            stop_reason: StopReason::EndTurn,
        })
    }

    fn cancel(&self, _session_id: &str) {}
}

#[cfg(test)]
mod tests {
    use std::io::{BufReader, Lines, PipeReader, PipeWriter};

    use kage_acp::acp::{ClientCapabilities, ContentBlock};
    use kage_client::wire::{ClientMeta, KageClientCapabilities};
    use kage_client::{Client, Frame, TranscriptItem};
    use kage_core::ToolMedia;
    use kage_core::display::{
        Badge, Body, Count, Details, DiffLine, Exit, Facts, FileDiff, Hunk, KeyValue, LineChange,
        ListItem, Target, Tone, TreeRow,
    };
    use serde_json::{Value, json};

    use super::*;

    /// The shared client on a pipe to a host, with every message the
    /// host sent it.
    struct Connection {
        client: Client,
        to_host: PipeWriter,
        from_host: Lines<BufReader<PipeReader>>,
        received: Vec<Value>,
    }

    impl Connection {
        /// Sends what the client queued and feeds it the host's messages
        /// until `done` holds. An error reply fails the test at once,
        /// because `done` might never hold after one.
        fn until(&mut self, done: impl Fn(&Client) -> bool) {
            for frame in self.client.take_outgoing() {
                writeln!(self.to_host, "{}", frame.to_value()).unwrap();
            }
            while !done(&self.client) {
                let line = self.from_host.next().expect("the host hung up").unwrap();
                let message: Value = serde_json::from_str(&line).unwrap();
                let frame = Frame::parse(&message).unwrap();
                assert!(
                    !matches!(frame, Frame::Failure { .. }),
                    "the host replied with an error {message}"
                );
                self.client.handle(frame);
                self.received.push(message);
            }
        }

        /// The displays of every tool call, in transcript order.
        fn shown(&self) -> Vec<Display> {
            let state = self.client.state();
            state.sessions["rehearsal"]
                .items
                .iter()
                .filter_map(|item| match item {
                    TranscriptItem::ToolCall(call) => Some(state.displays(call)),
                    _ => None,
                })
                .flatten()
                .collect()
        }

        /// The content of every tool call as the host wrote it.
        fn blocks(&self) -> Vec<Value> {
            self.received
                .iter()
                .map(|message| &message["params"]["update"])
                .filter(|update| update["sessionUpdate"] == "tool_call")
                .map(|update| update["content"].clone())
                .collect()
        }
    }

    /// Runs one prompt against a host that has `results`, as a client
    /// that makes `offer`.
    fn rehearse(offer: Option<Offer>, results: Vec<Display>) -> Connection {
        let (host_reader, to_host) = std::io::pipe().unwrap();
        let (from_host, host_writer) = std::io::pipe().unwrap();
        std::thread::spawn(move || serve(BufReader::new(host_reader), host_writer, results));
        let mut connection = Connection {
            client: Client::new(),
            to_host,
            from_host: BufReader::new(from_host).lines(),
            received: Vec::new(),
        };
        let meta = offer.map(|offer| ClientMeta {
            kage: Some(KageClientCapabilities {
                display: Some(offer),
                ..KageClientCapabilities::default()
            }),
        });
        let capabilities = ClientCapabilities {
            meta,
            ..ClientCapabilities::default()
        };
        connection.client.initialize(capabilities, None);
        connection.until(|client| client.state().capabilities.is_some());
        connection.client.new_session("/w", &[], None);
        connection.until(|client| client.state().session("rehearsal").is_some());
        let _ = connection
            .client
            .prompt("rehearsal", vec![ContentBlock::text("go")]);
        connection.until(|client| !client.state().sessions["rehearsal"].running);
        connection
    }

    fn facts() -> Facts {
        Facts {
            title: Some("Result".into()),
            target: Some(Target::Path {
                path: "src/main.rs".into(),
                line: Some(3),
            }),
            counts: vec![Count {
                label: "lines".into(),
                value: 2,
            }],
            badges: vec![Badge {
                label: "partial".into(),
                tone: Tone::Warning,
            }],
            exit: Some(Exit::Exited { code: 1 }),
        }
    }

    /// One result of every body kind, each with its own canonical text.
    fn every_kind() -> Vec<Display> {
        let site = Target::Url {
            url: "https://example.invalid/".into(),
        };
        let bodies = [
            Body::Text {
                language: Some("rust".into()),
            },
            Body::Diff {
                files: vec![FileDiff {
                    path: "new.rs".into(),
                    old_path: Some("old.rs".into()),
                    hunks: vec![Hunk {
                        old_start: 4,
                        new_start: 5,
                        lines: vec![
                            DiffLine {
                                change: LineChange::Context,
                                text: "same".into(),
                            },
                            DiffLine {
                                change: LineChange::Removed,
                                text: "before".into(),
                            },
                            DiffLine {
                                change: LineChange::Added,
                                text: "after".into(),
                            },
                        ],
                    }],
                }],
            },
            Body::Run {
                command: "make check".into(),
                cwd: Some("/w".into()),
            },
            Body::List {
                items: vec![ListItem {
                    text: "site".into(),
                    target: Some(site),
                }],
            },
            Body::Table {
                columns: vec!["name".into(), "size".into()],
                rows: vec![vec!["a".into(), "1".into()], vec!["b".into(), "2".into()]],
            },
            Body::Tree {
                rows: vec![
                    TreeRow {
                        depth: 0,
                        text: "src".into(),
                        target: None,
                    },
                    TreeRow {
                        depth: 1,
                        text: "main.rs".into(),
                        target: None,
                    },
                ],
            },
            Body::Image(ToolMedia {
                mime: "image/png".into(),
                data: "aGk=".into(),
            }),
            Body::KeyValue {
                entries: vec![KeyValue {
                    key: "branch".into(),
                    value: "main".into(),
                }],
            },
        ];
        bodies
            .into_iter()
            .enumerate()
            .map(|(index, body)| Display {
                text: format!("  result {index}\n\tsecond line \u{2713}\n"),
                details: Some(Details {
                    facts: facts(),
                    body,
                }),
            })
            .collect()
    }

    #[test]
    fn a_capable_client_receives_every_fact_and_body_kind() {
        let sent = every_kind();
        let connection = rehearse(Some(Offer { version: VERSION }), sent.clone());
        assert_eq!(connection.shown(), sent);
        for (block, display) in connection.blocks().iter().zip(&sent) {
            assert_eq!(block[0]["content"]["text"], display.text);
        }
    }

    #[test]
    fn other_clients_receive_the_existing_plain_text_block() {
        let sent = every_kind();
        let plain: Vec<Value> = sent
            .iter()
            .map(|display| {
                json!([{
                    "type": "content",
                    "content": {"type": "text", "text": display.text},
                }])
            })
            .collect();
        let texts: Vec<Display> = sent
            .iter()
            .map(|display| Display {
                text: display.text.clone(),
                details: None,
            })
            .collect();
        for version in [None, Some(0), Some(2)] {
            let offer = version.map(|version| Offer { version });
            let connection = rehearse(offer, sent.clone());
            assert_eq!(connection.blocks(), plain, "{version:?}");
            assert_eq!(connection.shown(), texts, "{version:?}");
        }
    }
}
