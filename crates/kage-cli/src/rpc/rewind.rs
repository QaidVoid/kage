//! Undo, rewind and the prompts they target, withdrawing a pending prompt,
//! and deleting a recorded session: the session operations the engine
//! answers with an event.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use kage_acp::acp::{
    ChangedFiles, ContentBlock, PastPrompt, PromptDelivery, PromptWithdrawn, RestoreFilesRequest,
    RestoreFilesResponse, RewindWhat, SessionPromptsResponse, SessionRewindRequest,
    SessionUndoResponse, WithdrawRequest,
};
use kage_core::environment::Environment;
use kage_core::protocol::{Command, CommandKind, Delivery, Event, HostEvent, NoticeLevel};
use kage_core::sync::lock;
use kage_core::{Content, SessionId};
use kage_jsonrpc::RpcError;

use super::CliAcpAgent;
use super::content::source_block;
use crate::engine::checkpoints::{self, Changed};
use crate::engine::sessions::prompt_messages;

// How long a request waits for the engine to answer its command.
const ENGINE_ANSWER: Duration = Duration::from_secs(30);

impl CliAcpAgent {
    /// Drops the session's last prompt and what followed it, answering
    /// with the dropped prompt.
    pub(super) fn undo(&self, client_id: &str) -> Result<SessionUndoResponse, RpcError> {
        let id = self.engine_id(client_id)?;
        let prompt = self.ask_engine(id, CommandKind::Undo, |event| match event {
            HostEvent::Undone { prompt } => Some(prompt.clone().unwrap_or_default()),
            _ => None,
        })?;
        Ok(SessionUndoResponse {
            prompt: blocks(&prompt),
            ..SessionUndoResponse::default()
        })
    }

    /// Goes back to before the prompt `req.before` or `req.at` names: the
    /// conversation, the files its turns changed, or both. The files are
    /// checked first, so one that changed since stops all of it. They are
    /// written last, so a crash in between leaves them for a restore.
    pub(super) fn rewind(
        &self,
        req: SessionRewindRequest,
    ) -> Result<SessionUndoResponse, RpcError> {
        let id = self.engine_id(&req.session_id)?;
        let at = match (req.before, req.at) {
            (Some(before), _) => {
                let path = self.recorded_path(&id.to_string())?;
                super::sessions::prompt_entry(&path, &before)?.to_string()
            }
            (None, Some(at)) => at,
            (None, None) => {
                return Err(RpcError::new(-32602, "name a prompt with `at` or `before`"));
            }
        };
        let files = match req.what {
            RewindWhat::Conversation => None,
            RewindWhat::Files | RewindWhat::Both => {
                self.check_files(id, &at, changed(req.changed))?
            }
        };
        if let Some(changed) = files.as_ref().and_then(checkpoints::Rewind::asks) {
            return Ok(SessionUndoResponse {
                changed,
                ..SessionUndoResponse::default()
            });
        }
        let prompt = if req.what == RewindWhat::Files {
            if files.is_none() {
                return Err(RpcError::new(
                    -32602,
                    "no turn from that prompt on changed files kage can put back",
                ));
            }
            Vec::new()
        } else {
            self.ask_engine(id, CommandKind::Rewind { at }, |event| match event {
                HostEvent::Undone { prompt } => Some(prompt.clone().unwrap_or_default()),
                _ => None,
            })?
        };
        let mut response = SessionUndoResponse {
            prompt: blocks(&prompt),
            ..SessionUndoResponse::default()
        };
        match files.map(checkpoints::Rewind::write).transpose() {
            Ok(restored) => {
                let restored = restored.unwrap_or_default();
                (response.files, response.changed) = (restored.files, restored.changed);
            }
            Err(error) if req.what == RewindWhat::Files => {
                return Err(RpcError::internal(error));
            }
            Err(error) => response.files_error = Some(error),
        }
        Ok(response)
    }

    /// Checks putting back what the turns from the prompt `at` on
    /// changed.
    fn check_files(
        &self,
        id: SessionId,
        at: &str,
        changed: Changed,
    ) -> Result<Option<checkpoints::Rewind>, RpcError> {
        let refused = |error: String| RpcError::new(-32602, error);
        let path = self.recorded_path(&id.to_string())?;
        let prompts = prompt_messages(&path).map_err(RpcError::internal)?;
        let first = prompts
            .iter()
            .position(|(entry, _)| entry.starts_with(at))
            .ok_or_else(|| refused(format!("no user prompt matches `{at}`")))?;
        let messages = prompts[first..]
            .iter()
            .flat_map(|(_, messages)| messages.iter().cloned())
            .collect();
        let (dir, workdir, env) = self.checkpoints_of(id)?;
        checkpoints::Rewind::check(&dir, &workdir, &env, id, &messages, changed).map_err(refused)
    }

    /// Where the file snapshots are, and the project of session `id`.
    fn checkpoints_of(&self, id: SessionId) -> Result<(PathBuf, PathBuf, Environment), RpcError> {
        let workdir = self
            .host
            .workdir(id)
            .ok_or_else(|| RpcError::new(-32602, format!("unknown session {id}")))?;
        let dir = crate::state_root().map_err(RpcError::internal)?;
        Ok((dir.join("checkpoints"), workdir, lock(&self.env).clone()))
    }

    /// Puts back the files the session's last turn changed, or takes
    /// back the last restore.
    pub(super) fn restore_files(
        &self,
        req: &RestoreFilesRequest,
    ) -> Result<RestoreFilesResponse, RpcError> {
        let id = self.engine_id(&req.session_id)?;
        let (dir, workdir, env) = self.checkpoints_of(id)?;
        let restored =
            checkpoints::restore(&dir, &workdir, &env, id, req.redo, changed(req.changed))
                .map_err(|error| RpcError::new(-32602, error))?;
        Ok(RestoreFilesResponse {
            files: restored.files,
            changed: restored.changed,
        })
    }

    /// Every prompt of the conversation, oldest first, with the files its
    /// turns changed.
    pub(super) fn prompts(&self, client_id: &str) -> Result<SessionPromptsResponse, RpcError> {
        let id = self.engine_id(client_id)?;
        let prompts = self.ask_engine(id, CommandKind::ListPrompts, |event| match event {
            HostEvent::PromptList { prompts } => Some(prompts.clone()),
            _ => None,
        })?;
        let mut files = self.files_by_prompt(id).unwrap_or_default();
        Ok(SessionPromptsResponse {
            prompts: prompts
                .into_iter()
                .map(|prompt| PastPrompt {
                    files: files
                        .remove(&prompt.at)
                        .unwrap_or_default()
                        .into_iter()
                        .collect(),
                    at: prompt.at,
                    prompt: blocks(&prompt.prompt),
                })
                .collect(),
        })
    }

    /// The files the turns of each prompt changed, by the prompt's entry
    /// id.
    fn files_by_prompt(
        &self,
        id: SessionId,
    ) -> Result<BTreeMap<String, BTreeSet<String>>, RpcError> {
        let path = self.recorded_path(&id.to_string())?;
        let prompts = prompt_messages(&path).map_err(RpcError::internal)?;
        let (dir, workdir, env) = self.checkpoints_of(id)?;
        let turns = checkpoints::turns(&dir, &workdir, &env, id).map_err(RpcError::internal)?;
        let mut files: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for turn in turns {
            let owner = prompts
                .iter()
                .find(|(_, messages)| !messages.is_disjoint(&turn.messages));
            if let Some((at, _)) = owner {
                files.entry(at.clone()).or_default().extend(turn.files);
            }
        }
        Ok(files)
    }

    /// Takes back the session's newest pending prompt of `req.delivery`.
    pub(super) fn withdraw(&self, req: &WithdrawRequest) -> Result<PromptWithdrawn, RpcError> {
        let id = self.engine_id(&req.session_id)?;
        let delivery = match req.delivery {
            PromptDelivery::Steer => Delivery::Steer,
            PromptDelivery::Queue => Delivery::Queue,
            PromptDelivery::Interrupt => Delivery::Interrupt,
        };
        let content = self.ask_engine(
            id,
            CommandKind::WithdrawPrompt { delivery },
            move |event| match event {
                HostEvent::PromptWithdrawn {
                    delivery: from,
                    content,
                    ..
                } if *from == delivery => Some(content.clone().unwrap_or_default()),
                _ => None,
            },
        )?;
        Ok(PromptWithdrawn {
            delivery: req.delivery,
            content: blocks(&content),
        })
    }

    /// Deletes the recorded session `client_id` names in full, which must
    /// not be open, running, an agent of a live session, or held by any
    /// other kage process. One that is just closing is waited for.
    pub(super) fn delete(&self, client_id: &str) -> Result<serde_json::Value, RpcError> {
        let id = client_id
            .parse::<ulid::Ulid>()
            .map(SessionId)
            .map_err(|_| RpcError::new(-32602, format!("unknown session {client_id}")))?;
        let path = self.recorded_path(client_id)?;
        if path.file_stem().and_then(|stem| stem.to_str()) != Some(client_id) {
            return Err(RpcError::new(
                -32602,
                format!("unknown session {client_id}"),
            ));
        }
        self.host.wait_closed(id);
        let in_use = self.host.workdir(id).is_some()
            || lock(&self.host.live).in_use(id)
            || kage_session::is_locked(&path);
        if in_use {
            return Err(RpcError::new(-32602, "the session is in use"));
        }
        kage_session::delete_with_agents(&path).map_err(|e| match e {
            kage_session::SessionError::Locked { .. } => {
                RpcError::new(-32602, "the session is in use")
            }
            other => RpcError::internal(format!("{}: {other}", path.display())),
        })?;
        self.host.news.session_deleted(client_id);
        Ok(serde_json::json!({}))
    }

    /// Sends `kind` to engine session `id` and waits for the first event
    /// `answer` accepts among those the engine publishes while handling
    /// this very command. A warning or error notice among them is the
    /// command's refusal; events from anything else are never taken.
    fn ask_engine<T: Send + 'static>(
        &self,
        id: SessionId,
        kind: CommandKind,
        answer: impl Fn(&HostEvent) -> Option<T> + Send + 'static,
    ) -> Result<T, RpcError> {
        let command = self.host.command_id();
        let (tx, rx) = mpsc::channel();
        let subscription = self.host.engine.subscribe(Box::new(move |envelope| {
            if crate::engine::answering() != Some(command) {
                return;
            }
            let Event::Host(event) = &envelope.event else {
                return;
            };
            let reply = match event {
                HostEvent::Notice {
                    level: NoticeLevel::Warning | NoticeLevel::Error,
                    text,
                    ..
                } => Some(Err(text.clone())),
                event => answer(event).map(Ok),
            };
            if let Some(reply) = reply {
                let _ = tx.send(reply);
            }
        }));
        self.host
            .engine
            .send(Command::to(id, kind).with_id(command));
        let reply = rx.recv_timeout(ENGINE_ANSWER);
        self.host.engine.unsubscribe(subscription);
        match reply {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(refused)) => Err(RpcError::new(-32603, refused)),
            Err(_) => Err(RpcError::internal("the engine did not answer")),
        }
    }
}

fn changed(files: ChangedFiles) -> Changed {
    match files {
        ChangedFiles::Ask => Changed::Ask,
        ChangedFiles::Keep => Changed::Keep,
        ChangedFiles::Overwrite => Changed::Overwrite,
    }
}

/// A prompt's text, images and clips as ACP blocks.
pub(super) fn blocks(content: &[Content]) -> Vec<ContentBlock> {
    content
        .iter()
        .filter_map(|block| match block {
            Content::Text { text } => Some(ContentBlock::text(text)),
            Content::Image { source, mime } => {
                Some(source_block(source, mime, ContentBlock::Image))
            }
            Content::Audio { source, mime } => {
                Some(source_block(source, mime, ContentBlock::Audio))
            }
            _ => None,
        })
        .collect()
}
