//! A rehearsal host for typed display details, built only for tests.
//!
//! [`serve`] speaks real ACP and offers the display capability, which the
//! ordinary host does not. Its updates come from loop events or a recorded
//! timeline through the bridge the ordinary host uses. A client that
//! agreed to the details gets them beside the text of each finished tool
//! call, and every other client gets the ordinary updates.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use kage_acp::acp::{
    AgentCapabilities, AgentMeta, InitializeRequest, InitializeResponse, KageAgentInfo,
    NewSessionRequest, NewSessionResponse, PROTOCOL_VERSION, PromptRequest, PromptResponse,
    SessionUpdate, StopReason,
};
use kage_acp::agent::{Agent, PromptContext, serve_agent};
use kage_client::display::encode;
use kage_client::wire::display::{Offer, VERSION, negotiate};
use kage_core::display::{Body, Display};
use kage_core::protocol::{Envelope, Event, TimelineItem, with_canonical_tool_names};
use kage_core::{LoopEvent, SessionId};
use kage_jsonrpc::RpcError;
use kage_tools::ToolRegistry;
use serde::Serialize;

use super::bridge::{SeenCall, event_updates, to_update};
use super::sessions::replay_with;

mod tool;

#[cfg(test)]
mod tests;

/// Serves one connection that answers every prompt with `updates`, which
/// is told whether the client agreed to display details.
///
/// # Errors
///
/// Returns an [`RpcError`] for a fatal transport failure.
fn serve<R, W, U>(reader: R, writer: W, updates: U) -> Result<(), RpcError>
where
    R: BufRead + Send + 'static,
    W: Write + Send + 'static,
    U: Fn(bool) -> Vec<SessionUpdate> + Send + Sync + 'static,
{
    serve_agent(reader, writer, |_| Rehearsal {
        updates,
        negotiated: AtomicBool::new(false),
    })
}

struct Rehearsal<U> {
    updates: U,
    negotiated: AtomicBool,
}

impl<U> Agent for Rehearsal<U>
where
    U: Fn(bool) -> Vec<SessionUpdate> + Send + Sync + 'static,
{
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
        for update in (self.updates)(self.negotiated.load(Ordering::SeqCst)) {
            ctx.update(update)?;
        }
        Ok(PromptResponse {
            stop_reason: StopReason::EndTurn,
        })
    }

    fn cancel(&self, _session_id: &str) {}
}

/// The most bytes a tool call update may have with its details. A reader
/// drops the connection on a line over 8 MiB, and the message around the
/// update needs a little of that.
const MAX_UPDATE_BYTES: usize = 8 * 1024 * 1024 - 64 * 1024;

/// The updates of a live run that emitted `events` and called `tools`. A
/// call of a renamed tool shows the real name, as on the ordinary host.
fn live_updates(
    events: &[LoopEvent],
    tools: &ToolRegistry,
    negotiated: bool,
) -> Vec<SessionUpdate> {
    let aliases = tools.alias_map();
    let session = SessionId::new();
    let mut seen = HashMap::new();
    let mut sent = Vec::new();
    for event in events {
        let envelope = Envelope {
            session,
            seq: 0,
            event: event.clone().into(),
        };
        let Event::Loop(event) = with_canonical_tool_names(envelope, &aliases).event else {
            continue;
        };
        let ended = ended_call(&seen, &event).map(|call| call.name.clone());
        let mut updates = event_updates(&mut seen, ended.as_deref(), &event);
        if negotiated && let Some(update) = updates.first_mut() {
            add_details(update, ended_call(&seen, &event), &event);
        }
        sent.extend(updates);
    }
    sent
}

/// The updates that replay a recorded `timeline`. A recording does not
/// say what tool a name stood for, so only the built-in names are known.
fn replayed_updates(timeline: &[TimelineItem], negotiated: bool) -> Vec<SessionUpdate> {
    replay_with(timeline, None, |seen, event| {
        let mut update = to_update(seen, event)?;
        if negotiated {
            add_details(&mut update, ended_call(seen, event), event);
        }
        Some(update)
    })
}

/// The call `event` ends, when its start was seen.
fn ended_call<'a>(seen: &'a HashMap<String, SeenCall>, event: &LoopEvent) -> Option<&'a SeenCall> {
    match event {
        LoopEvent::ToolCallEnd { id, .. } => seen.get(&id.to_string()),
        _ => None,
    }
}

/// Puts the display details of the call `event` ends on the text block of
/// `update`. Details that do not fit in one message give way to their
/// facts, and those to the plain text.
fn add_details(update: &mut SessionUpdate, call: Option<&SeenCall>, event: &LoopEvent) {
    let LoopEvent::ToolCallEnd { output, .. } = event else {
        return;
    };
    let shown = tool::project(call.map(|call| (call.name.as_str(), &call.input)), output);
    let Some(mut details) = shown.details else {
        return;
    };
    let plain = kage_client::wire::SessionUpdate::from(update.clone());
    let room = MAX_UPDATE_BYTES.saturating_sub(json_len(&plain));
    if json_len(&details) > room {
        details.body = Body::Text { language: None };
    }
    if json_len(&details) <= room
        && let SessionUpdate::ToolCallUpdate(ended) = update
        && let Some(text) = ended.content.as_mut().and_then(|all| all.first_mut())
    {
        let shown = Display {
            text: shown.text,
            details: Some(details),
        };
        *text = encode(shown, true);
    }
}

/// How many bytes `value` takes on the wire.
fn json_len(value: &impl Serialize) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}
