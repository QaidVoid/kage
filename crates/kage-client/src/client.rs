//! The sans-IO client.
//!
//! A host feeds every frame the transport receives into
//! [`Client::handle`] and drains [`Client::take_outgoing`] to send
//! what the client produced. The client owns the request ids and the
//! pending requests, so answers land on the session that asked, and
//! it keeps [`State`] exactly as the frames delivered it. There is no
//! thread, no clock and no IO here, which makes the client testable
//! from recorded transcripts and usable on wasm.

use kage_acp_wire::ShellUpdate;
use kage_core::message::ShellRun;
use kage_core::user_text::{self, Injected, UserText};
use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use kage_acp_wire::{
    ApprovalMeta, CancelNotification, ChangedFiles, ClientCapabilities, CloseSessionRequest,
    CompactionPhase, CompactionUpdate, ConfigGetRequest, ContentBlock, FsOp, FsRequest,
    Implementation, InitializeRequest, KageMeta, ListSessionsRequest, LoadSessionRequest,
    McpRestartRequest, McpServer, MessagePhase, ModelsResponse, NewSessionKage, NewSessionMeta,
    NewSessionRequest, NoticeUpdate, OptionSetRequest, OptionsResponse, PROTOCOL_VERSION,
    PermissionOptionKind, PermissionOutcome, PlanReview, PromptDelivery, PromptRef, PromptRequest,
    PromptResponse, PromptWithdrawn, QuestionMeta, RequestMeta, RequestPermissionRequest,
    RequestPermissionResult, RestoreFilesRequest, RestoreFilesResponse, ResumeSessionRequest,
    RewindWhat, RunUpdate, SESSION_BUSY, SelectedOption, SessionExportResponse, SessionForkRequest,
    SessionForkResponse, SessionHistoryRequest, SessionHistoryResponse, SessionNotification,
    SessionPromptsResponse, SessionRenameRequest, SessionRequest, SessionRewindRequest,
    SessionUndoResponse, SessionUpdate, SessionUsageResponse, SessionsChanged,
    SetSessionConfigOptionRequest, ShellRequest, SubagentState, SubagentUpdate, SwarmResumeRequest,
    UiCommandRequest, UiCompleteRequest, UiCompletions, UiDialogRequest, UiNotice, UiSnapshot,
    UiUpdate,
};

use crate::change::Change;
use crate::display::discard_details;
use crate::frame::{Frame, RequestId, RpcError};
use crate::state::{
    DialogAsk, Draft, PermissionAsk, PluginUi, QueuedPrompt, SentPrompt, Session, State,
    ToolCallItem, TranscriptItem, Usage,
};

/// The method an agent calls to ask for a tool call's verdict.
const ASK_METHOD: &str = "session/request_permission";

/// JSON-RPC's code for a request whose parameters are not valid.
const INVALID_PARAMS: i64 = -32_602;

/// The method an agent calls to show a plugin dialog on this client.
const DIALOG_METHOD: &str = "_kage/ui/dialog";

/// Why a steer did not go out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerError {
    /// No run is in flight, or the parent announced a final child
    /// state. An idle root session can start a run with a plain prompt.
    NotRunning,
    /// The agent did not advertise the steering capability, so the
    /// wire cannot join a run in flight. The prompt queues instead.
    NotAdvertised,
}

/// What [`Client::prompt`] did with a prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptOutcome {
    /// Sent plain: the session was idle, so the run starts now.
    Sent {
        /// The id the stop reason comes back on.
        request_id: u64,
    },
    /// Sent with the steer marker to join the run already in flight
    /// at its next turn boundary. Only when the agent advertised the
    /// steering capability.
    Steered {
        /// The id the stop reason comes back on.
        request_id: u64,
    },
    /// Held in the session's queue because a run was in flight and
    /// the agent cannot steer. The client sends it itself, plain,
    /// when the run ends.
    Queued,
}

/// The verdict a user makes on a permission ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionDecision {
    /// Pick the ask's `allow_once` option.
    Allow,
    /// Pick the ask's `allow_always` option.
    AllowAlways,
    /// Pick the ask's `reject_once` option.
    Reject,
    /// Pick the option with this id and carry `feedback` as the
    /// user's own words through the `_meta.kage.planReview` channel:
    /// the revise and reject-with-feedback answers of a plan review
    /// ride it.
    Feedback {
        /// The offered option the verdict picks, verbatim.
        option_id: String,
        /// The text the user typed.
        feedback: String,
    },
    /// Answer with the cancelled outcome, as when the dialog is
    /// dismissed without a choice.
    Cancel,
    /// Pick the option with this id verbatim, for asks whose options
    /// a host shows by id.
    Option(String),
    /// Pick the option with this id and carry what goes with it, such as
    /// a changed command, the rules to save or a message to the model,
    /// through `_meta.kage.approval`.
    Approval {
        /// The offered option the answer picks, verbatim.
        option_id: String,
        /// What goes with it.
        approval: ApprovalMeta,
    },
    /// Answer a question: pick the option with this id and carry the
    /// whole answer, several choices or the user's own words, through
    /// `_meta.kage.question`.
    Answer {
        /// The offered option the answer picks, verbatim.
        option_id: String,
        /// The labels picked, or the user's own words.
        answer: Vec<String>,
    },
}

/// What the client is still waiting to hear back about a request.
#[derive(Debug, Clone, PartialEq)]
enum Pending {
    /// Holds the request, because the optional capabilities need both
    /// initialization messages.
    Initialize(Box<InitializeRequest>),
    NewSession {
        cwd: String,
        external_agent: Option<String>,
    },
    Open {
        session_id: String,
        /// The session the open replaced, put back when it fails.
        snapshot: Box<Session>,
    },
    List {
        /// The directory filter of the first page, kept for the next.
        cwd: Option<String>,
        /// Every cursor this listing has already requested, so an agent
        /// that hands an earlier one back cannot make it page forever.
        seen: BTreeSet<String>,
        /// Whether the pages after this one are asked for too.
        whole: bool,
    },
    WithdrawPrompt {
        session_id: String,
    },
    Prompt {
        session_id: String,
        /// Whether the answer ends the run: false for a prompt that
        /// only steered the run another request owns.
        owns_run: bool,
        /// What was sent, kept to give it back when it never arrived.
        sent: SentPrompt,
    },
    SetConfigOption {
        session_id: String,
        config_id: String,
        /// The value shown before the change, restored if the agent
        /// refuses it.
        previous: Option<String>,
    },
    Close {
        session_id: String,
    },
    ConfigGet,
    Fs {
        session_id: String,
        /// The path asked for.
        path: String,
    },
    SwarmResume {
        session_id: String,
    },
    Fork {
        session_id: String,
    },
    Restore {
        session_id: String,
        redo: bool,
        asked: ChangedFiles,
    },
    Undo {
        session_id: String,
    },
    Prompts {
        session_id: String,
    },
    Usage {
        session_id: String,
    },
    History {
        session_id: String,
        cursor: Option<u64>,
        /// Whether the page lands in the session's items, as pages
        /// [`Client::load_older`] and [`Client::reload`] ask for do.
        lands: bool,
    },
    Rewind {
        session_id: String,
        at: Option<String>,
        what: RewindWhat,
        asked: ChangedFiles,
    },
    Delete {
        session_id: String,
    },
    /// A request whose success moves nothing: what it starts reports
    /// through the session's updates.
    Started,
    Export {
        session_id: String,
    },
    Compact {
        session_id: String,
    },
    Rename {
        session_id: String,
    },
    Models,
    Options,
    ConfigTest,
    AuthSet {
        provider: String,
    },
    Directory,
    Folders,
    Trust,
    Themes,
    Marks,
    Plugins,
    Registry,
    RegistryInstall,
    ImageSave,
    MediaRead {
        session_id: String,
    },
    UiAttach {
        /// The attachment's id, the request id this attach went out
        /// under, which its updates carry back.
        attach_id: u64,
        cwd: String,
        /// The updates that arrived between the request and its
        /// answer, replayed on the snapshot in arrival order.
        buffered: Vec<UiUpdate>,
    },
    UiCommand {
        cwd: String,
    },
    UiComplete,
}

/// Output indices created by one uncommitted provider message.
#[derive(Debug)]
struct Attempt {
    message_id: String,
    items: BTreeSet<usize>,
}

/// The client side of an ACP connection.
#[derive(Debug, Default)]
pub struct Client {
    state: State,
    attempts: BTreeMap<String, Attempt>,
    next_id: u64,
    pending: BTreeMap<RequestId, Pending>,
    outgoing: Vec<Frame>,
    /// The request id of the `_kage/ui/attach` answer that landed
    /// last. Only a newer answer may replace the UI the state holds,
    /// so a slow answer cannot overwrite the UI of an attach issued
    /// after it: a newer attach that failed spent its id without
    /// landing, and an older attach that already succeeded may still
    /// land under it.
    landed_attach: u64,
    /// The newest load or resume of each session. Only it may apply its
    /// answer, so an older open landing late cannot overwrite a newer
    /// one's replay or put a replaced session back when it fails. A
    /// successful answer keeps the id, so a close sent before the open
    /// cannot remove the session it reopened.
    latest_open: BTreeMap<String, u64>,
    /// The newest config change of each session and option. Only it may
    /// roll its shown value back, so an older failure cannot overwrite
    /// a newer choice.
    latest_option_change: BTreeMap<(String, String), u64>,
    /// The newest config change of each session. Only its answer may
    /// replace the whole option snapshot.
    latest_config_change: BTreeMap<String, u64>,
    /// The newest config answer that replaced the options of each
    /// session. An open issued before it must not replace them again.
    applied_config: BTreeMap<String, u64>,
    /// Sessions this client closed, with the subagents under them, so
    /// a late update, answer or reverse request does not bring one
    /// back. A subagent announced under a closed session joins them.
    /// A successful open lets one in again.
    closed: BTreeSet<String>,
}

/// The session a pending request mutates, when it names one.
fn pending_session(pending: &Pending) -> Option<&str> {
    match pending {
        Pending::Open { session_id, .. }
        | Pending::WithdrawPrompt { session_id }
        | Pending::Prompt { session_id, .. }
        | Pending::SetConfigOption { session_id, .. }
        | Pending::Close { session_id }
        | Pending::Fs { session_id, .. }
        | Pending::SwarmResume { session_id }
        | Pending::Fork { session_id }
        | Pending::Undo { session_id }
        | Pending::Restore { session_id, .. }
        | Pending::Prompts { session_id }
        | Pending::Usage { session_id }
        | Pending::History { session_id, .. }
        | Pending::Rewind { session_id, .. }
        | Pending::Delete { session_id }
        | Pending::Export { session_id }
        | Pending::Compact { session_id }
        | Pending::Rename { session_id }
        | Pending::MediaRead { session_id } => Some(session_id),
        _ => None,
    }
}

/// Every view of `session_id` an open replaces at once.
fn opened_changes(session_id: &str) -> Vec<Change> {
    let id = || session_id.to_owned();
    vec![
        Change::Session { id: id() },
        Change::Transcript { id: id() },
        Change::Permission { id: id() },
        Change::Agents { id: id() },
    ]
}

impl Client {
    /// A client that has sent nothing and heard nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The state as the handled frames left it.
    #[must_use]
    pub fn state(&self) -> &State {
        &self.state
    }

    /// The frames to send, in the order they were produced, drained
    /// by the call.
    pub fn take_outgoing(&mut self) -> Vec<Frame> {
        std::mem::take(&mut self.outgoing)
    }

    /// Takes back `request`, unless [`Client::take_outgoing`] handed it out.
    /// It is never sent and never answered.
    pub fn unsend(&mut self, request: u64) {
        let taken = RequestId::Number(request);
        let before = self.outgoing.len();
        self.outgoing
            .retain(|frame| !matches!(frame, Frame::Request { id, .. } if *id == taken));
        if self.outgoing.len() < before {
            self.pending.remove(&taken);
        }
    }

    /// Stores the composer draft of `session_id`. See
    /// [`State::set_draft`].
    pub fn set_draft(&mut self, session_id: &str, draft: Draft) -> bool {
        self.state.set_draft(session_id, draft)
    }

    /// Applies one incoming message and reports what moved. Server
    /// requests are answered here too: an unknown method is refused
    /// with a method-not-found error, and a malformed permission ask
    /// with an invalid-params error, both into the outgoing queue.
    pub fn handle(&mut self, frame: Frame) -> Vec<Change> {
        match frame {
            Frame::Request { id, method, params } => {
                self.handle_server_request(id, &method, params)
            }
            Frame::Notification { method, params } => self.handle_notification(&method, params),
            Frame::Success { id, result } => self.handle_success(&id, result),
            Frame::Failure { id, error } => self.handle_failure(&id, error),
        }
    }

    /// Starts the handshake. The answer carries the protocol version,
    /// the agent identity and the capabilities every later command
    /// checks, steering among them. Initializing again starts a new
    /// connection: every session, transcript and pending request from
    /// the previous one is discarded first, except what only this
    /// client holds: each session's draft and held prompts, and the
    /// prompts the previous connection left without an answer. Opening
    /// the session again tells whether those arrived, and one that did
    /// not comes back as [`Change::PromptReturned`]. The request id counter
    /// keeps counting, so an id the previous connection used is never
    /// handed out again and a late answer cannot land on a new request.
    pub fn initialize(
        &mut self,
        client_capabilities: ClientCapabilities,
        client_info: Option<Implementation>,
    ) -> u64 {
        let next_id = self.next_id;
        self.leave_unconfirmed();
        let unsent: Vec<_> = std::mem::take(&mut self.state.sessions)
            .into_values()
            .filter(|session| {
                session.draft.is_some()
                    || !session.queue.is_empty()
                    || !session.unconfirmed.is_empty()
            })
            .collect();
        *self = Self::default();
        self.next_id = next_id;
        for held in unsent {
            let session = self.session_mut(&held.id);
            session.draft = held.draft;
            session.queue = held.queue;
            session.unconfirmed = held.unconfirmed;
        }
        let request = InitializeRequest {
            protocol_version: PROTOCOL_VERSION,
            client_capabilities,
            client_info,
        };
        self.request(
            "initialize",
            params(&request),
            Pending::Initialize(Box::new(request)),
        )
    }

    /// Requests a new session using a configured external agent by name.
    ///
    /// This only sends the kage extension. The server must support it
    /// for the selection to have an effect.
    pub fn new_session_with_external_agent(
        &mut self,
        cwd: &str,
        mcp_servers: &[McpServer],
        agent_name: &str,
    ) -> u64 {
        let meta = NewSessionMeta {
            kage: Some(NewSessionKage {
                external_agent: Some(agent_name.to_owned()),
                ..NewSessionKage::default()
            }),
        };
        self.new_session(cwd, mcp_servers, Some(meta))
    }

    /// Opens a new session in `cwd`. `meta` carries what a kage client
    /// asks of the session, such as the `_meta.kage` settings of the
    /// wire's `NewSessionRequest`.
    pub fn new_session(
        &mut self,
        cwd: &str,
        mcp_servers: &[McpServer],
        meta: Option<NewSessionMeta>,
    ) -> u64 {
        let external_agent = meta
            .as_ref()
            .and_then(|meta| meta.kage.as_ref()?.external_agent.clone());
        self.request(
            "session/new",
            params(&NewSessionRequest {
                cwd: cwd.to_owned(),
                mcp_servers: mcp_servers.to_vec(),
                meta,
            }),
            Pending::NewSession {
                cwd: cwd.to_owned(),
                external_agent,
            },
        )
    }

    /// Opens a recorded session and replays its transcript, which
    /// streams as updates before this answer arrives. Returns the
    /// request id and the change the reset of the local session made.
    /// `meta` carries what a kage client asks of the session, read the
    /// same way a `session/new`'s is.
    pub fn load_session(
        &mut self,
        session_id: &str,
        cwd: &str,
        mcp_servers: &[McpServer],
        meta: Option<NewSessionMeta>,
    ) -> (u64, Vec<Change>) {
        self.open("session/load", session_id, cwd, mcp_servers, meta)
    }

    /// Opens a recorded session without replaying its history. Returns
    /// the request id and the change the reset of the local session
    /// made. `meta` carries what a kage client asks of the session,
    /// read the same way a `session/new`'s is.
    pub fn resume_session(
        &mut self,
        session_id: &str,
        cwd: &str,
        mcp_servers: &[McpServer],
        meta: Option<NewSessionMeta>,
    ) -> (u64, Vec<Change>) {
        self.open("session/resume", session_id, cwd, mcp_servers, meta)
    }

    /// Asks for one page of recorded sessions. Pages land in
    /// [`State::directory`], entries a page repeats are refreshed.
    /// A page that names a next cursor asks for that page itself, so
    /// the directory ends up whole.
    pub fn list_sessions(&mut self, cwd: Option<&str>, cursor: Option<&str>) -> u64 {
        let mut seen = BTreeSet::new();
        if let Some(cursor) = cursor {
            seen.insert(cursor.to_owned());
        }
        self.list_sessions_page(cwd, cursor, seen, true)
    }

    /// Asks for the newest page of recorded sessions alone, which brings
    /// [`State::directory`] up to date after [`Change::SessionsChanged`].
    pub fn list_newest_sessions(&mut self) -> u64 {
        self.list_sessions_page(None, None, BTreeSet::new(), false)
    }

    /// Takes the session `id`, which is not recorded any more, out of
    /// [`State::directory`].
    fn unlist_session(&mut self, id: &str) {
        self.state.directory.retain(|it| it.session_id != id);
    }

    /// Forgets the session `id`, which is not recorded any more, and returns
    /// what was held for it, such as a draft and prompts that were not sent.
    pub fn forget_session(&mut self, id: &str) -> Option<Session> {
        self.unlist_session(id);
        self.attempts.remove(id);
        self.latest_open.remove(id);
        self.state.sessions.remove(id)
    }

    /// Asks for one page of a listing that already requested `seen`.
    fn list_sessions_page(
        &mut self,
        cwd: Option<&str>,
        cursor: Option<&str>,
        seen: BTreeSet<String>,
        whole: bool,
    ) -> u64 {
        self.request(
            "session/list",
            params(&ListSessionsRequest {
                cwd: cwd.map(str::to_owned),
                cursor: cursor.map(str::to_owned),
            }),
            Pending::List {
                cwd: cwd.map(str::to_owned),
                seen,
                whole,
            },
        )
    }

    /// Notes, for each session, the prompts and steers that wait for an
    /// answer this connection no longer brings.
    fn leave_unconfirmed(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        for pending in pending.into_values() {
            if let Pending::Prompt {
                session_id, sent, ..
            } = pending
                && let Some(session) = self.state.sessions.get_mut(&session_id)
            {
                session.unconfirmed.push(sent);
            }
        }
        for session in self.state.sessions.values_mut() {
            session.unconfirmed.append(&mut session.steers);
            session.unconfirmed.sort_by_key(|sent| sent.request);
            session.unconfirmed.dedup_by_key(|sent| sent.request);
        }
    }

    /// Gives back the prompts of `session_id` that are still unconfirmed
    /// once the session is open again or cannot be.
    fn return_lost(&mut self, session_id: &str) -> Vec<Change> {
        let lost = std::mem::take(&mut self.session_mut(session_id).unconfirmed);
        lost.into_iter()
            .rev()
            .map(|sent| Change::PromptReturned {
                session_id: session_id.to_owned(),
                content: sent.prompt,
            })
            .collect()
    }

    /// Runs one prompt on `session_id`. A prompt that arrives while a
    /// run is in flight, whichever client started it, is held in the
    /// session's queue and sent plain when the run ends. Joining a run in
    /// flight on purpose goes through [`Client::steer`].
    pub fn prompt(&mut self, session_id: &str, prompt: Vec<ContentBlock>) -> PromptOutcome {
        let running = self
            .state
            .sessions
            .get(session_id)
            .is_some_and(|session| session.running || session.in_run);
        if running {
            self.session_mut(session_id)
                .queue
                .push(QueuedPrompt { prompt });
            return PromptOutcome::Queued;
        }
        let request_id = self.send_prompt(session_id, prompt, None, true);
        PromptOutcome::Sent { request_id }
    }

    /// [`Client::prompt`], held ahead of every prompt already queued
    /// when a run is in flight, so it is the next to run once that run
    /// ends, as after a cancel.
    pub fn prompt_first(&mut self, session_id: &str, prompt: Vec<ContentBlock>) -> PromptOutcome {
        let running = self
            .state
            .sessions
            .get(session_id)
            .is_some_and(|session| session.running || session.in_run);
        if running {
            self.session_mut(session_id)
                .queue
                .insert(0, QueuedPrompt { prompt });
            return PromptOutcome::Queued;
        }
        let request_id = self.send_prompt(session_id, prompt, None, true);
        PromptOutcome::Sent { request_id }
    }

    /// Stops the run in flight on `session_id` and runs `prompt` next,
    /// ahead of anything the agent queued, in one request, so nothing
    /// starts between the stop and the prompt. Idle it starts a run as
    /// [`Client::prompt`] does. Only a kage host knows this delivery;
    /// an external agent's session takes [`Client::prompt_first`] and a
    /// cancel instead.
    pub fn interrupt(&mut self, session_id: &str, prompt: Vec<ContentBlock>) -> u64 {
        self.send_prompt(session_id, prompt, Some(PromptDelivery::Interrupt), true)
    }

    /// Steers the run in flight on `session_id` with `prompt`, joining
    /// it at its next turn boundary. Requires the advertised steering
    /// capability and either a client-owned run or a child announced
    /// by its parent as running or paused. A child announced without
    /// a lifecycle state is also considered running. Child steering
    /// stays available between provider turns, but not after a final
    /// lifecycle update.
    pub fn steer(
        &mut self,
        session_id: &str,
        prompt: Vec<ContentBlock>,
    ) -> Result<u64, SteerError> {
        let running = self.state.sessions.get(session_id).is_some_and(|session| {
            if let Some(parent) = &session.parent {
                self.state
                    .sessions
                    .get(parent)
                    .and_then(|parent| parent.agents.get(session_id))
                    .is_some_and(|agent| {
                        matches!(
                            agent.state,
                            None | Some(
                                SubagentState::Queued
                                    | SubagentState::Running
                                    | SubagentState::Paused
                            )
                        )
                    })
            } else {
                session.running
            }
        });
        if !running {
            return Err(SteerError::NotRunning);
        }
        if !self.state.steer_available() {
            return Err(SteerError::NotAdvertised);
        }
        let request_id = self.send_prompt(session_id, prompt, Some(PromptDelivery::Steer), false);
        Ok(request_id)
    }

    /// Takes back the newest prompt of `delivery` still waiting on the host.
    /// The answer arrives as [`Change::PromptWithdrawn`]; empty content means
    /// the host has already consumed it.
    pub fn withdraw_prompt(
        &mut self,
        session_id: &str,
        delivery: kage_acp_wire::PromptDelivery,
    ) -> u64 {
        self.request(
            "_kage/prompt/withdraw",
            params(&kage_acp_wire::WithdrawRequest {
                session_id: session_id.to_owned(),
                delivery,
            }),
            Pending::WithdrawPrompt {
                session_id: session_id.to_owned(),
            },
        )
    }

    /// Removes the queued prompt at `index` of `session_id` before it
    /// ever went on the wire, reporting the change the emptied queue
    /// made. An empty report names no such prompt.
    ///
    /// This removes a locally held prompt without contacting the host.
    /// Prompts already sent use [`Self::withdraw_prompt`] instead.
    pub fn withdraw_queued(&mut self, session_id: &str, index: usize) -> Vec<Change> {
        let Some(session) = self.state.sessions.get_mut(session_id) else {
            return Vec::new();
        };
        let queue = &mut session.queue;
        if index >= queue.len() {
            return Vec::new();
        }
        queue.remove(index);
        vec![Change::Session {
            id: session_id.to_owned(),
        }]
    }

    /// Sends the queued prompt at `index` of `session_id` as a steer
    /// on the run in flight, removing it from the queue. The same wire
    /// limits as [`Client::steer`] apply, and a rejected steer leaves
    /// the queue untouched.
    pub fn steer_queued(&mut self, session_id: &str, index: usize) -> Result<u64, SteerError> {
        let Some(prompt) = self
            .state
            .session(session_id)
            .and_then(|session| session.queue.get(index).map(|queued| queued.prompt.clone()))
        else {
            return Err(SteerError::NotRunning);
        };
        let sent = self.steer(session_id, prompt);
        if sent.is_ok() {
            self.withdraw_queued(session_id, index);
        }
        sent
    }

    /// Asks the agent to stop the run of `session_id`.
    pub fn cancel(&mut self, session_id: &str) {
        self.outgoing.push(Frame::Notification {
            method: "session/cancel".into(),
            params: params(&CancelNotification {
                session_id: session_id.to_owned(),
            }),
        });
    }

    /// Changes one config option of a session. The value shows at
    /// once, ahead of the agent's answer, and the answer replaces the
    /// session's config options. Returns the request id and the change
    /// the shown value made; an empty report means nothing was shown
    /// because the session or the option is not known yet.
    pub fn set_config_option(
        &mut self,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> (u64, Vec<Change>) {
        let previous = self.set_shown_option(session_id, config_id, value);
        let shown = previous.is_some().then(|| Change::Session {
            id: session_id.to_owned(),
        });
        let id = self.request(
            "session/set_config_option",
            params(&SetSessionConfigOptionRequest {
                session_id: session_id.to_owned(),
                config_id: config_id.to_owned(),
                value: value.to_owned(),
            }),
            Pending::SetConfigOption {
                session_id: session_id.to_owned(),
                config_id: config_id.to_owned(),
                previous,
            },
        );
        self.latest_option_change
            .insert((session_id.to_owned(), config_id.to_owned()), id);
        self.latest_config_change.insert(session_id.to_owned(), id);
        (id, shown.into_iter().collect())
    }

    /// Applies a set answer: options the answer names replace the shown
    /// ones, and a mode switch yields the mode it showed ahead of the
    /// answer to the answer's word. An answer naming no options confirms
    /// nothing, so the value shown ahead of it reverts. A request a
    /// newer one replaced neither replaces the snapshot nor reverts its
    /// own option, so a late answer cannot overwrite the newer choice.
    fn apply_set_config_answer(
        &mut self,
        id: u64,
        session_id: &str,
        config_id: &str,
        previous: Option<String>,
        response: kage_acp_wire::SetSessionConfigOptionResponse,
    ) -> Vec<Change> {
        let Some(config_options) = response.config_options else {
            if !self.is_latest_option(id, session_id, config_id) {
                return Vec::new();
            }
            let Some(previous) = previous else {
                return Vec::new();
            };
            let restored = self
                .set_shown_option(session_id, config_id, &previous)
                .is_some();
            return restored
                .then(|| Change::Session {
                    id: session_id.to_owned(),
                })
                .into_iter()
                .collect();
        };
        if !self.is_latest_config(id, session_id) {
            return Vec::new();
        }
        self.session_mut(session_id)
            .replace_config_options(config_options);
        self.applied_config.insert(session_id.to_owned(), id);
        vec![Change::Session {
            id: session_id.to_owned(),
        }]
    }

    /// Whether `id` is still the newest change of `config_id` in
    /// `session_id`.
    fn is_latest_option(&self, id: u64, session_id: &str, config_id: &str) -> bool {
        self.latest_option_change
            .get(&(session_id.to_owned(), config_id.to_owned()))
            == Some(&id)
    }

    /// Whether `id` is still the newest config change of `session_id`.
    fn is_latest_config(&self, id: u64, session_id: &str) -> bool {
        self.latest_config_change.get(session_id) == Some(&id)
    }

    /// Shows `value` for option `config_id` of `session_id` at once,
    /// ahead of the agent's answer, and returns the value it replaced.
    /// The mode option moves the current mode with it.
    fn set_shown_option(
        &mut self,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Option<String> {
        let session = self.state.sessions.get_mut(session_id)?;
        let option = session
            .config_options
            .iter_mut()
            .find(|option| option.id == config_id)?;
        let previous = std::mem::replace(&mut option.current_value, value.to_owned());
        if config_id == "mode" {
            session.mode = Some(value.to_owned());
        }
        Some(previous)
    }

    /// Answers the ask `request_id` of `session_id`. The ask leaves
    /// the queue once answered, a decision record joins the session's
    /// transcript so a redraw shows what was chosen, and the answer
    /// goes out. A [`PermissionDecision::Feedback`] verdict rides the
    /// `_meta.kage.planReview` channel. Returns the changes the reply
    /// made: the ask left the queue and the record joined the
    /// transcript. An empty report means no such ask was open, in
    /// which case nothing is sent.
    pub fn reply_permission(
        &mut self,
        session_id: &str,
        request_id: RequestId,
        decision: &PermissionDecision,
    ) -> Vec<Change> {
        let (outcome, meta) = {
            let Some(session) = self.state.sessions.get_mut(session_id) else {
                return Vec::new();
            };
            let Some(index) = session
                .permissions
                .iter()
                .position(|ask| ask.request_id == request_id)
            else {
                return Vec::new();
            };
            let ask = &session.permissions[index];
            let mut meta = None;
            let option_id = match decision {
                PermissionDecision::Cancel => None,
                PermissionDecision::Option(option_id) => Some(option_id.clone()),
                PermissionDecision::Allow => ask
                    .option_of(PermissionOptionKind::AllowOnce)
                    .map(str::to_owned),
                PermissionDecision::AllowAlways => ask
                    .option_of(PermissionOptionKind::AllowAlways)
                    .map(str::to_owned),
                PermissionDecision::Reject => ask
                    .option_of(PermissionOptionKind::RejectOnce)
                    .map(str::to_owned),
                PermissionDecision::Approval {
                    option_id,
                    approval,
                } => {
                    meta = Some(RequestMeta {
                        kage: KageMeta {
                            approval: Some(Box::new(approval.clone())),
                            ..KageMeta::default()
                        },
                    });
                    Some(option_id.clone())
                }
                PermissionDecision::Answer { option_id, answer } => {
                    meta = Some(RequestMeta {
                        kage: KageMeta {
                            question: Some(Box::new(QuestionMeta {
                                prompt: None,
                                answer: Some(answer.clone()),
                            })),
                            ..KageMeta::default()
                        },
                    });
                    Some(option_id.clone())
                }
                PermissionDecision::Feedback {
                    option_id,
                    feedback,
                } => {
                    meta = Some(RequestMeta {
                        kage: KageMeta {
                            plan_review: Some(PlanReview {
                                revision: Some(feedback.clone()),
                                plan: None,
                            }),
                            ..KageMeta::default()
                        },
                    });
                    Some(option_id.clone())
                }
            };
            let outcome = if let Some(ref option_id) = option_id {
                PermissionOutcome::Selected(SelectedOption {
                    option_id: option_id.clone(),
                })
            } else {
                if *decision != PermissionDecision::Cancel {
                    return Vec::new();
                }
                PermissionOutcome::Cancelled
            };
            let record = decision_record(ask, decision, option_id.as_deref());
            session.permissions.remove(index);
            session.items.push(record);
            (outcome, meta)
        };
        self.outgoing.push(Frame::Success {
            id: request_id,
            result: params(&RequestPermissionResult { outcome, meta }),
        });
        vec![
            Change::Permission {
                id: session_id.to_owned(),
            },
            Change::Transcript {
                id: session_id.to_owned(),
            },
        ]
    }

    /// Attaches this connection to the plugin UI of the project at
    /// `cwd`, which keeps that project's plugins loaded while it
    /// lasts. With `session_id`, the UI pins to the runtime that
    /// session opened with, so what it advertises is what handles the
    /// session's commands and mappings; without one it follows the
    /// project's latest loaded runtime. The snapshot arrives as
    /// [`Change::Ui`], and every later `_kage/ui/update` moves
    /// [`State::plugin_ui`](crate::State::plugin_ui) from then on.
    /// Attaching again replaces the attachment held: every request
    /// carries a fresh attachment id, the host refuses one that is not
    /// newer, and only an attachment newer than the one that landed
    /// last replaces the UI, whatever order the answers arrive in.
    /// Updates are routed by attachment id: the held attachment's
    /// updates apply even while another attach is in flight, and one
    /// in flight buffers only its own.
    pub fn ui_attach(&mut self, cwd: &str, session_id: Option<&str>) -> u64 {
        let id = self.take_id();
        self.pending.insert(
            RequestId::Number(id),
            Pending::UiAttach {
                attach_id: id,
                cwd: cwd.to_owned(),
                buffered: Vec::new(),
            },
        );
        self.outgoing.push(Frame::Request {
            id: RequestId::Number(id),
            method: "_kage/ui/attach".to_owned(),
            params: params(&kage_acp_wire::UiAttachRequest {
                cwd: cwd.to_owned(),
                attach_id: id,
                session_id: session_id.map(str::to_owned),
            }),
        });
        id
    }

    /// Runs the plugin command `name` (or one of its aliases) of the
    /// project at `cwd` with the argument line `args`, for the
    /// client's session `session_id` when it has one open. Dialogs
    /// the command opens arrive as [`Change::Dialog`], and the
    /// command's output as [`Change::UiOutput`].
    pub fn ui_command(
        &mut self,
        cwd: &str,
        name: &str,
        args: &str,
        session_id: Option<&str>,
    ) -> u64 {
        self.request(
            "_kage/ui/command",
            params(&UiCommandRequest {
                cwd: cwd.to_owned(),
                session_id: session_id.map(str::to_owned),
                name: name.to_owned(),
                args: args.to_owned(),
            }),
            Pending::UiCommand {
                cwd: cwd.to_owned(),
            },
        )
    }

    /// Asks the packages of the project at `cwd` what could follow
    /// `text`, the draft before the cursor. The answer arrives as
    /// [`Change::UiCompletions`]. Returns the request's id.
    pub fn ui_complete(&mut self, cwd: &str, text: &str, session_id: Option<&str>) -> u64 {
        self.request(
            "_kage/ui/complete",
            params(&UiCompleteRequest {
                cwd: cwd.to_owned(),
                session_id: session_id.map(str::to_owned),
                text: text.to_owned(),
            }),
            Pending::UiComplete,
        )
    }

    /// Answers the dialog `request_id` with `answer`, the value the
    /// parked plugin call resumes with, or `Value::Null` when the user
    /// dismissed it. What a kind expects: `ui.select` the chosen
    /// item's `value`, which defaults to its label; `ui.confirm` a
    /// boolean; `ui.input` the typed string; `ui.editor` the edited
    /// text. Removes the ask; answering an unknown or already answered
    /// id sends nothing, so a double answer cannot reach the agent.
    pub fn reply_dialog(&mut self, request_id: RequestId, answer: Value) -> Vec<Change> {
        let Some(index) = self
            .state
            .dialogs
            .iter()
            .position(|dialog| dialog.request_id == request_id)
        else {
            return Vec::new();
        };
        self.state.dialogs.remove(index);
        self.outgoing.push(Frame::Success {
            id: request_id,
            result: answer,
        });
        vec![Change::Dialog]
    }

    /// Answers the reverse request `id` with `result`, for the surfaces
    /// the client serves itself, such as the `_kage/plugin/*` requests
    /// of a session whose plugins it hosts. Nothing checks that `id`
    /// is still open: the agent ignores a late answer.
    pub fn reply(&mut self, id: RequestId, result: Value) {
        self.outgoing.push(Frame::Success { id, result });
    }

    /// Fails the reverse request `id` with `error`.
    pub fn fail(&mut self, id: RequestId, error: RpcError) {
        self.outgoing.push(Frame::Failure { id, error });
    }

    /// Releases the session: the answer removes it from the state.
    pub fn close_session(&mut self, session_id: &str) -> u64 {
        self.request(
            "session/close",
            params(&CloseSessionRequest {
                session_id: session_id.to_owned(),
            }),
            Pending::Close {
                session_id: session_id.to_owned(),
            },
        )
    }

    /// Asks for the running process's read-only configuration. The
    /// answer arrives as [`Change::Config`].
    pub fn config_get(&mut self) -> u64 {
        self.request(
            "_kage/config/get",
            params(&ConfigGetRequest::default()),
            Pending::ConfigGet,
        )
    }

    /// Asks for the read-only configuration as `session_id`'s workdir
    /// layers it. The answer arrives as [`Change::Config`].
    pub fn config_get_for(&mut self, session_id: &str) -> u64 {
        self.request(
            "_kage/config/get",
            params(&ConfigGetRequest {
                session_id: Some(session_id.to_owned()),
            }),
            Pending::ConfigGet,
        )
    }

    /// Replaces the user config entry at `path`, such as
    /// `["mcp", "servers", "github"]`, with `value`, or removes it when
    /// `value` is `None`. The snapshot after the write arrives as
    /// [`Change::Config`], read for `session_id`'s workdir when given; a
    /// refused edit arrives as [`Change::Failed`].
    pub fn config_set(
        &mut self,
        session_id: Option<&str>,
        path: &[&str],
        value: Option<serde_json::Value>,
    ) -> u64 {
        self.request(
            "_kage/config/set",
            params(&kage_acp_wire::ConfigSetRequest {
                session_id: session_id.map(str::to_owned),
                path: path.iter().map(|key| (*key).to_owned()).collect(),
                value,
                listed: None,
            }),
            Pending::ConfigGet,
        )
    }

    /// Puts `entries` on the user's own list at `path`, such as
    /// `["plugins", "disabled"]`, or takes them off it when `on` is false,
    /// and leaves the rest of the list alone. It is answered like
    /// [`Self::config_set`].
    pub fn config_list(
        &mut self,
        session_id: Option<&str>,
        path: &[&str],
        entries: &[String],
        on: bool,
    ) -> u64 {
        self.request(
            "_kage/config/set",
            params(&kage_acp_wire::ConfigSetRequest {
                session_id: session_id.map(str::to_owned),
                path: path.iter().map(|key| (*key).to_owned()).collect(),
                value: Some(serde_json::json!(entries)),
                listed: Some(on),
            }),
            Pending::ConfigGet,
        )
    }

    /// Asks the engine to list the models of `provider`, as saved or as
    /// a form holds it. The answer arrives as [`Change::Tested`] under
    /// the returned request id.
    pub fn config_test(&mut self, provider: kage_acp_wire::ProviderProbe) -> u64 {
        self.test(&kage_acp_wire::ConfigTestRequest {
            provider: Some(provider),
            ..Default::default()
        })
    }

    /// Asks the engine to connect to an MCP server or start an ACP agent
    /// as `request` describes, or to list a provider's models. The
    /// answer arrives as [`Change::Tested`] under the returned id.
    pub fn test(&mut self, request: &kage_acp_wire::ConfigTestRequest) -> u64 {
        self.request("_kage/config/test", params(request), Pending::ConfigTest)
    }

    /// Asks the engine for the providers of a directory in the
    /// models.dev `api.json` shape: models.dev itself without `url`. The
    /// answer arrives as [`Change::ProviderDirectory`] under the returned id.
    pub fn providers_directory(&mut self, url: Option<&str>, api_key: Option<&str>) -> u64 {
        self.request(
            "_kage/providers/directory",
            params(&kage_acp_wire::DirectoryRequest {
                url: url.map(str::to_owned),
                api_key: api_key.map(str::to_owned),
            }),
            Pending::Directory,
        )
    }

    /// Asks the engine for the folders inside `path` on its machine, the
    /// home folder without one. The answer arrives as
    /// [`Change::Folders`] under the returned id.
    pub fn folders(&mut self, path: Option<&str>) -> u64 {
        self.request(
            "_kage/folders",
            params(&kage_acp_wire::FoldersRequest {
                path: path.map(str::to_owned),
            }),
            Pending::Folders,
        )
    }

    /// Asks what the project in `cwd` wants to be trusted with, after
    /// trusting it with what `approve` names if that is still what it
    /// wants. The answer arrives as [`Change::Trust`] under the returned
    /// id.
    pub fn trust(&mut self, cwd: &str, approve: Option<&str>) -> u64 {
        self.request(
            "_kage/trust",
            params(&kage_acp_wire::TrustRequest {
                cwd: cwd.to_owned(),
                approve: approve.map(str::to_owned),
            }),
            Pending::Trust,
        )
    }

    /// Asks the engine for the user themes on its machine. The answer
    /// arrives as [`Change::Themes`].
    pub fn themes(&mut self) -> u64 {
        self.request(
            "_kage/themes",
            params(&kage_acp_wire::ThemesRequest {}),
            Pending::Themes,
        )
    }

    /// Sets and takes off marks on sessions and models. The answer
    /// arrives as [`Change::Marks`].
    pub fn marks_set(&mut self, marks: &kage_acp_wire::MarksSetRequest) -> u64 {
        self.request("_kage/marks/set", params(marks), Pending::Marks)
    }

    /// Removes the installed plugin `name`. The answer arrives as
    /// [`Change::Plugins`].
    pub fn plugin_remove(&mut self, name: &str) -> u64 {
        self.request(
            "_kage/plugins/remove",
            params(&kage_acp_wire::PluginRemoveRequest {
                name: name.to_owned(),
            }),
            Pending::Plugins,
        )
    }

    /// Reads the newest produced image or audio clip from the full session
    /// recording, restricting to images when `image_only` is true. The
    /// answer arrives as [`Change::MediaRead`] without entering client state.
    pub fn media_read(&mut self, session_id: &str, image_only: bool) -> u64 {
        self.request_media(session_id, image_only, false)
    }

    /// Reads the newest produced media's MIME type and digest without
    /// transferring its bytes. The answer arrives as [`Change::MediaRead`]
    /// with empty data, suitable for a subsequent [`Self::image_save`].
    pub fn media_metadata(&mut self, session_id: &str, image_only: bool) -> u64 {
        self.request_media(session_id, image_only, true)
    }

    fn request_media(&mut self, session_id: &str, image_only: bool, metadata_only: bool) -> u64 {
        self.request(
            "_kage/media/read",
            params(&kage_acp_wire::MediaReadRequest {
                session_id: session_id.to_owned(),
                image_only,
                metadata_only,
            }),
            Pending::MediaRead {
                session_id: session_id.to_owned(),
            },
        )
    }

    /// Asks the engine to save the image or audio clip whose bytes hash
    /// to `sha256` into session `session_id`'s directory, at `path` or under
    /// `generated/`. The outcome arrives as a notice on the session.
    pub fn image_save(&mut self, session_id: &str, sha256: &str, path: Option<&str>) -> u64 {
        self.request(
            "_kage/image/save",
            params(&kage_acp_wire::ImageSaveRequest {
                session_id: session_id.to_owned(),
                sha256: sha256.to_owned(),
                path: path.map(str::to_owned),
            }),
            Pending::ImageSave,
        )
    }

    /// Lists the plugin registry's packages whose name, description or
    /// tags contain every word of `query`; `refresh` fetches the index
    /// again. The answer arrives as [`Change::Registry`].
    pub fn registry_search(&mut self, query: &str, refresh: bool) -> u64 {
        self.request(
            "_kage/registry/search",
            params(&kage_acp_wire::RegistrySearchRequest {
                query: query.to_owned(),
                refresh,
            }),
            Pending::Registry,
        )
    }

    /// Installs package `name` from the plugin registry: `version`, or
    /// the newest that fits the engine. `force` replaces what is in the
    /// way. The answer arrives as [`Change::RegistryInstalled`].
    pub fn registry_install(&mut self, name: &str, version: Option<&str>, force: bool) -> u64 {
        self.request(
            "_kage/registry/install",
            params(&kage_acp_wire::RegistryInstallRequest {
                name: name.to_owned(),
                version: version.map(str::to_owned),
                force,
            }),
            Pending::RegistryInstall,
        )
    }

    /// Saves `key` as `provider`'s API key in the engine's credential
    /// store, or removes the saved one when `key` is `None`. The answer
    /// arrives as [`Change::KeySaved`].
    pub fn auth_set(&mut self, provider: &str, key: Option<String>) -> u64 {
        self.request(
            "_kage/auth/set",
            params(&kage_acp_wire::AuthSetRequest {
                provider: provider.to_owned(),
                key,
            }),
            Pending::AuthSet {
                provider: provider.to_owned(),
            },
        )
    }

    /// Frees the transcript items of `session_id`, keeping the rest of
    /// its state: for a finished subagent whose transcript the caller
    /// already handed on, so it is not held for the whole session.
    /// Items that arrive later collect from empty.
    pub fn drop_items(&mut self, session_id: &str) {
        self.attempts.remove(session_id);
        if let Some(session) = self.state.sessions.get_mut(session_id) {
            session.items = crate::Items::default();
        }
    }

    /// Asks the engine to rebuild its providers from the config and the
    /// credential store, as after a login saved here. A failure arrives
    /// as [`Change::Failed`].
    pub fn providers_reload(&mut self) -> u64 {
        self.request(
            "_kage/providers/reload",
            serde_json::json!({}),
            Pending::Started,
        )
    }

    /// Continues swarm children of `session_id`: each member id maps to
    /// a follow-up prompt, and an empty prompt continues the child's
    /// task. The children report back through `subagent_update`.
    pub fn swarm_resume(
        &mut self,
        session_id: &str,
        members: std::collections::BTreeMap<String, String>,
    ) -> u64 {
        self.request(
            "_kage/swarm/resume",
            params(&SwarmResumeRequest {
                session_id: session_id.to_owned(),
                members,
            }),
            Pending::SwarmResume {
                session_id: session_id.to_owned(),
            },
        )
    }

    /// Copies `session_id` into a new recorded session: up to the
    /// prompt `before` names, else through the entry whose id starts
    /// with `at`, else whole. The copy's id arrives as
    /// [`Change::Forked`]; the copy is not opened.
    pub fn fork_session(
        &mut self,
        session_id: &str,
        before: Option<PromptRef>,
        at: Option<String>,
    ) -> u64 {
        self.request(
            "_kage/session/fork",
            params(&SessionForkRequest {
                session_id: session_id.to_owned(),
                before,
                at,
            }),
            Pending::Fork {
                session_id: session_id.to_owned(),
            },
        )
    }

    /// Runs the user shell command `command` in `session_id`. Its
    /// progress arrives as the session's shell updates.
    pub fn shell(&mut self, session_id: &str, command: &str) -> u64 {
        self.request(
            "_kage/shell",
            params(&ShellRequest {
                session_id: session_id.to_owned(),
                command: command.to_owned(),
            }),
            Pending::Started,
        )
    }

    /// Drops the last prompt of `session_id` and everything after it.
    /// The dropped prompt arrives as [`Change::Undone`].
    pub fn undo_session(&mut self, session_id: &str) -> u64 {
        self.request(
            "_kage/session/undo",
            params(&SessionRequest {
                session_id: session_id.to_owned(),
            }),
            Pending::Undo {
                session_id: session_id.to_owned(),
            },
        )
    }

    /// Puts back the files the last turn of `session_id` changed, or
    /// with `redo` takes back the last restore. What was written arrives
    /// as [`Change::Restored`].
    pub fn restore_files(&mut self, session_id: &str, redo: bool, changed: ChangedFiles) -> u64 {
        self.request(
            "_kage/session/restore",
            params(&RestoreFilesRequest {
                session_id: session_id.to_owned(),
                redo,
                changed,
            }),
            Pending::Restore {
                session_id: session_id.to_owned(),
                redo,
                asked: changed,
            },
        )
    }

    /// Asks for every prompt of `session_id` it can be rewound to. The
    /// list arrives as [`Change::Prompts`].
    pub fn session_prompts(&mut self, session_id: &str) -> u64 {
        self.request(
            "_kage/session/prompts",
            params(&SessionRequest {
                session_id: session_id.to_owned(),
            }),
            Pending::Prompts {
                session_id: session_id.to_owned(),
            },
        )
    }

    /// Asks what the recorded session `session_id` spent and did. The
    /// report arrives as [`Change::Usage`].
    pub fn session_usage(&mut self, session_id: &str) -> u64 {
        self.request(
            "_kage/session/usage",
            params(&SessionRequest {
                session_id: session_id.to_owned(),
            }),
            Pending::Usage {
                session_id: session_id.to_owned(),
            },
        )
    }

    /// Asks for one older page of `session_id`'s transcript, ending
    /// before `cursor` or at the tail when `cursor` is `None`. The page
    /// arrives as [`Change::HistoryPage`].
    ///
    /// The session's items stay as they are, for a host that keeps its
    /// own pages.
    pub fn session_history(&mut self, session_id: &str, cursor: Option<u64>, limit: u32) -> u64 {
        self.ask_history(session_id, cursor, limit, false)
    }

    fn ask_history(
        &mut self,
        session_id: &str,
        cursor: Option<u64>,
        limit: u32,
        lands: bool,
    ) -> u64 {
        self.request(
            "_kage/session/history",
            params(&SessionHistoryRequest {
                session_id: session_id.to_owned(),
                cursor,
                limit: Some(limit),
            }),
            Pending::History {
                session_id: session_id.to_owned(),
                cursor,
                lands,
            },
        )
    }

    /// Drops the transcript of the top-level session `session_id` while
    /// nothing in it is under way: no run, no turn, no ask, no queued
    /// prompt, no working agent and no request of this client. A session
    /// of an external agent keeps its transcript, since only kage records
    /// pages to bring it back from. The session stays open and keeps
    /// taking updates, and [`Client::reload`] brings the transcript back.
    /// Items a run collected after an earlier unload drop the same way
    /// once that run is over. Returns whether it dropped anything.
    pub fn unload(&mut self, session_id: &str) -> bool {
        let busy = self
            .pending
            .values()
            .any(|pending| pending_session(pending) == Some(session_id));
        let Some(session) = self.state.sessions.get_mut(session_id) else {
            return false;
        };
        let idle = !busy
            && session.parent.is_none()
            && session.external_agent.is_none()
            && is_idle(session)
            && session.permissions.is_empty()
            && session.queue.is_empty()
            && session.steers.is_empty()
            && session.agents.values().all(|agent| {
                matches!(
                    agent.state,
                    Some(
                        SubagentState::Completed | SubagentState::Failed | SubagentState::Cancelled
                    )
                )
            });
        if !idle || (session.unloaded && session.items.is_empty()) {
            return false;
        }
        session.items = crate::Items::default();
        session.older = None;
        session.prepended = 0;
        session.unloaded = true;
        self.attempts.remove(session_id);
        true
    }

    /// Asks for the latest window of `limit` items of `session_id`, which
    /// [`Client::unload`] let go of, unless one is on its way or a run is
    /// under way. The window replaces the items and reports
    /// [`Change::Transcript`], while the rest of the session's state,
    /// kept current all along, stays as it is. A window that lands while
    /// a run goes on is dropped, since the engine records a message only
    /// once it ends, so the host asks again when the run is over. Returns
    /// the request's id when it asked.
    pub fn reload(&mut self, session_id: &str, limit: u32) -> Option<u64> {
        let session = self.state.sessions.get(session_id)?;
        let unloaded = session.unloaded && is_idle(session);
        let asked = self.pending.values().any(|pending| {
            matches!(pending, Pending::History { session_id: id, .. } if id == session_id)
        });
        (unloaded && !asked).then(|| self.ask_history(session_id, Some(TAIL), limit, true))
    }

    /// Asks for the next older page of `session_id`'s transcript, the
    /// `limit` items before the oldest one shown, unless the session
    /// starts at its first item or a page is on its way. The page lands
    /// before the items and reports [`Change::Prepended`]. Returns the
    /// request's id when it asked.
    pub fn load_older(&mut self, session_id: &str, limit: u32) -> Option<u64> {
        let cursor = self.state.sessions.get(session_id)?.older?;
        let asked = self.pending.values().any(|pending| {
            matches!(pending, Pending::History { session_id: id, .. } if id == session_id)
        });
        (!asked).then(|| self.ask_history(session_id, Some(cursor), limit, true))
    }

    /// Goes back to before the prompt that `before` names by its text or
    /// `at` by its entry id. `what` says whether the conversation goes
    /// back, the files or both, and `changed` what to do with files that
    /// changed since. The dropped prompt arrives as [`Change::Undone`],
    /// and what became of the files as [`Change::Rewound`].
    pub fn rewind_session(
        &mut self,
        session_id: &str,
        before: Option<PromptRef>,
        at: Option<String>,
        what: RewindWhat,
        changed: ChangedFiles,
    ) -> u64 {
        self.request(
            "_kage/session/rewind",
            params(&SessionRewindRequest {
                session_id: session_id.to_owned(),
                at: at.clone(),
                before,
                what,
                changed,
            }),
            Pending::Rewind {
                session_id: session_id.to_owned(),
                at,
                what,
                asked: changed,
            },
        )
    }

    /// Deletes the recorded `session_id`, which must not be in use. The
    /// answer arrives as [`Change::Deleted`].
    pub fn delete_session(&mut self, session_id: &str) -> u64 {
        self.request(
            "_kage/session/delete",
            params(&SessionRequest {
                session_id: session_id.to_owned(),
            }),
            Pending::Delete {
                session_id: session_id.to_owned(),
            },
        )
    }

    /// Restarts the MCP server `server` of `session_id`. Its state
    /// arrives as the session's MCP status updates.
    pub fn restart_mcp(&mut self, session_id: &str, server: &str) -> u64 {
        self.request(
            "_kage/mcp/restart",
            params(&McpRestartRequest {
                session_id: session_id.to_owned(),
                server: server.to_owned(),
            }),
            Pending::Started,
        )
    }

    /// Renders the recorded `session_id` as Markdown. The text arrives
    /// as [`Change::Exported`].
    pub fn export_session(&mut self, session_id: &str) -> u64 {
        self.request(
            "_kage/session/export",
            params(&SessionRequest {
                session_id: session_id.to_owned(),
            }),
            Pending::Export {
                session_id: session_id.to_owned(),
            },
        )
    }

    /// Asks the agent to summarize the older turns of `session_id` now.
    /// The result arrives as the session's compaction update.
    pub fn compact_session(&mut self, session_id: &str) -> u64 {
        self.request(
            "_kage/session/compact",
            params(&SessionRequest {
                session_id: session_id.to_owned(),
            }),
            Pending::Compact {
                session_id: session_id.to_owned(),
            },
        )
    }

    /// Names `session_id`. The title arrives as the session's
    /// `session_info_update`, for every client.
    pub fn rename_session(&mut self, session_id: &str, title: &str) -> u64 {
        self.request(
            "_kage/session/rename",
            params(&SessionRenameRequest {
                session_id: session_id.to_owned(),
                title: title.to_owned(),
            }),
            Pending::Rename {
                session_id: session_id.to_owned(),
            },
        )
    }

    /// Asks for every model the engine can run now. The answer arrives
    /// as [`Change::Models`]. The client asks again by itself whenever the
    /// host says the models changed.
    pub fn models_list(&mut self) -> u64 {
        self.request("_kage/models/list", serde_json::json!({}), Pending::Models)
    }

    /// Asks for the engine options a client can change. The answer
    /// arrives as [`Change::Options`].
    pub fn options_list(&mut self) -> u64 {
        self.request(
            "_kage/options/list",
            params(&ConfigGetRequest::default()),
            Pending::Options,
        )
    }

    /// Asks for the engine options as `session_id`'s workdir config
    /// sets them. The answer arrives as [`Change::Options`].
    pub fn options_list_for(&mut self, session_id: &str) -> u64 {
        self.request(
            "_kage/options/list",
            params(&ConfigGetRequest {
                session_id: Some(session_id.to_owned()),
            }),
            Pending::Options,
        )
    }

    /// Stores engine option `name` as `value` in the user config, or takes
    /// it out of there with a null `value`, which is its default. The
    /// options after the write arrive as [`Change::Options`]; a refused
    /// value arrives as [`Change::Failed`] with the engine's reason.
    pub fn set_engine_option(&mut self, name: &str, value: Value) -> u64 {
        self.request(
            "_kage/options/set",
            params(&OptionSetRequest {
                name: name.to_owned(),
                value,
            }),
            Pending::Options,
        )
    }

    /// Lists or reads a path under the session workdir. The answer
    /// arrives as [`Change::Fs`].
    pub fn fs(&mut self, session_id: &str, op: FsOp, path: &str) -> u64 {
        self.request(
            "_kage/fs",
            params(&FsRequest {
                session_id: session_id.to_owned(),
                op,
                path: path.to_owned(),
            }),
            Pending::Fs {
                session_id: session_id.to_owned(),
                path: path.to_owned(),
            },
        )
    }

    fn request(&mut self, method: &str, params: Value, pending: Pending) -> u64 {
        let id = self.take_id();
        self.pending.insert(RequestId::Number(id), pending);
        self.outgoing.push(Frame::Request {
            id: RequestId::Number(id),
            method: method.to_owned(),
            params,
        });
        id
    }

    fn take_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn open(
        &mut self,
        method: &str,
        session_id: &str,
        cwd: &str,
        mcp_servers: &[McpServer],
        mut meta: Option<NewSessionMeta>,
    ) -> (u64, Vec<Change>) {
        let unconfirmed = &self.session_mut(session_id).unconfirmed;
        if !unconfirmed.is_empty() {
            let asked = unconfirmed.iter().map(|sent| sent.message_id.clone());
            let kage = meta.get_or_insert_default().kage.get_or_insert_default();
            kage.sent_prompts = asked.collect();
        }
        let request = if method == "session/load" {
            params(&LoadSessionRequest {
                session_id: session_id.to_owned(),
                cwd: cwd.to_owned(),
                mcp_servers: mcp_servers.to_vec(),
                meta,
            })
        } else {
            params(&ResumeSessionRequest {
                session_id: session_id.to_owned(),
                cwd: cwd.to_owned(),
                mcp_servers: mcp_servers.to_vec(),
                meta,
            })
        };
        // The replay that follows streams the history again, or its
        // latest window, so what it carries starts over; what only
        // this client holds (the draft, the held queue, the place in
        // the forest) stays. A run
        // that was in flight answers on the old connection, which is
        // gone, so the session reads idle until the replay says
        // otherwise. A failed open puts the replaced session back,
        // reading idle with it, in the directory the open named when
        // the replaced one had none.
        self.attempts.remove(session_id);
        let session = self.session_mut(session_id);
        let snapshot = Box::new(session.clone());
        let kept = Session {
            id: session_id.to_owned(),
            cwd: if cwd.is_empty() {
                session.cwd.take()
            } else {
                Some(cwd.to_owned())
            },
            title: session.title.take(),
            parent: session.parent.take(),
            external_agent: session.external_agent.take(),
            draft: session.draft.take(),
            queue: std::mem::take(&mut session.queue),
            steers: std::mem::take(&mut session.steers),
            unconfirmed: std::mem::take(&mut session.unconfirmed),
            ..Session::default()
        };
        *session = kept;
        let id = self.request(
            method,
            request,
            Pending::Open {
                session_id: session_id.to_owned(),
                snapshot,
            },
        );
        self.latest_open.insert(session_id.to_owned(), id);
        (id, opened_changes(session_id))
    }

    fn send_prompt(
        &mut self,
        session_id: &str,
        prompt: Vec<ContentBlock>,
        delivery: Option<PromptDelivery>,
        owns_run: bool,
    ) -> u64 {
        let id = self.take_id();
        let sent = SentPrompt {
            request: id,
            message_id: kage_core::MessageId::new().to_string(),
            prompt,
        };
        self.pending.insert(
            RequestId::Number(id),
            Pending::Prompt {
                session_id: session_id.to_owned(),
                owns_run,
                sent: sent.clone(),
            },
        );
        let session = self.session_mut(session_id);
        if owns_run {
            session.running = true;
        }
        // The agent echoes a prompt only to the other clients, so the
        // transcript gets its own copy here.
        if delivery == Some(PromptDelivery::Steer) {
            session.steers.push(sent.clone());
        } else {
            session.items.push(TranscriptItem::User {
                content: crate::paste::shown(&sent.prompt),
                steered: false,
            });
        }
        self.outgoing.push(Frame::Request {
            id: RequestId::Number(id),
            method: "session/prompt".into(),
            params: params(&PromptRequest {
                session_id: session_id.to_owned(),
                prompt: sent.prompt,
                message_id: Some(sent.message_id),
                delivery,
            }),
        });
        id
    }

    /// Sends the oldest queued prompt, if there is one and no run goes on,
    /// and returns whether it did: the prompt is in the transcript then.
    fn flush_queue(&mut self, session_id: &str) -> bool {
        let session = self.session_mut(session_id);
        if session.running || session.in_run || session.queue.is_empty() {
            return false;
        }
        let queued = session.queue.remove(0);
        self.send_prompt(session_id, queued.prompt, None, true);
        true
    }

    /// Marks the run of `session_id` ended, sends the oldest queued
    /// prompt, and returns the changes that makes.
    fn end_run(&mut self, session_id: &str) -> Vec<Change> {
        let session = self.session_mut(session_id);
        session.running = false;
        session.in_turn = false;
        session.compacting = false;
        if !session.in_run {
            session.end_calls();
        }
        let mut changes = vec![Change::Session {
            id: session_id.to_owned(),
        }];
        if self.flush_queue(session_id) {
            changes.push(Change::Transcript {
                id: session_id.to_owned(),
            });
        }
        changes
    }

    fn session_mut(&mut self, session_id: &str) -> &mut Session {
        self.state
            .sessions
            .entry(session_id.to_owned())
            .or_insert_with(|| Session::new(session_id))
    }

    fn handle_server_request(&mut self, id: RequestId, method: &str, params: Value) -> Vec<Change> {
        if method == DIALOG_METHOD {
            return self.open_dialog(id, params);
        }
        if method != ASK_METHOD {
            self.outgoing.push(Frame::Failure {
                id,
                error: RpcError::method_not_found(method),
            });
            return Vec::new();
        }
        let Ok(request) = serde_json::from_value::<RequestPermissionRequest>(params) else {
            self.outgoing.push(Frame::Failure {
                id,
                error: RpcError::invalid_params(ASK_METHOD),
            });
            return Vec::new();
        };
        let session_id = request.session_id;
        if self.closed.contains(&session_id) && !self.latest_open.contains_key(&session_id) {
            self.cancel_ask(id);
            return Vec::new();
        }
        let session = self.session_mut(&session_id);
        let kage = request.meta.map(|meta| meta.kage).unwrap_or_default();
        let ask = PermissionAsk {
            request_id: id,
            tool_call: request.tool_call,
            options: request.options,
            plan: kage.plan_review.and_then(|review| review.plan),
            question: kage.question.and_then(|question| question.prompt),
        };
        // A re-attach makes the agent raise its open asks again, so a
        // frame whose id is already queued replaces its echo instead
        // of joining it: one ask per request id, in the latest offer's
        // shape, position kept.
        match session
            .permissions
            .iter()
            .position(|open| open.request_id == ask.request_id)
        {
            Some(index) => session.permissions[index] = ask,
            None => session.permissions.push(ask),
        }
        vec![Change::Permission { id: session_id }]
    }

    /// Opens a plugin dialog the agent asked this connection to show,
    /// replacing the echo of an id it already holds. The ask waits in
    /// [`State::dialogs`](crate::State::dialogs) for
    /// [`Client::reply_dialog`].
    fn open_dialog(&mut self, id: RequestId, params: Value) -> Vec<Change> {
        let Ok(request) = serde_json::from_value::<UiDialogRequest>(params) else {
            self.outgoing.push(Frame::Failure {
                id,
                error: RpcError::invalid_params(DIALOG_METHOD),
            });
            return Vec::new();
        };
        let ask = DialogAsk {
            request_id: id,
            kind: request.kind,
            payload: request.payload,
        };
        match self
            .state
            .dialogs
            .iter()
            .position(|open| open.request_id == ask.request_id)
        {
            Some(index) => self.state.dialogs[index] = ask,
            None => self.state.dialogs.push(ask),
        }
        vec![Change::Dialog]
    }

    fn handle_notification(&mut self, method: &str, params: Value) -> Vec<Change> {
        match method {
            "session/update" => {
                let session_id = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                match serde_json::from_value::<SessionNotification>(params) {
                    Ok(note)
                        if self.closed.contains(&note.session_id)
                            && !self.latest_open.contains_key(&note.session_id) =>
                    {
                        if let SessionUpdate::SubagentUpdate(update) = &note.update {
                            self.closed.insert(update.subagent_session_id.clone());
                        }
                        Vec::new()
                    }
                    Ok(mut note) => {
                        if !self.state.display_details {
                            discard_details(&mut note.update);
                        }
                        self.apply_update(&note.session_id, note.update)
                    }
                    Err(error) => {
                        log::debug!("an unreadable session/update arrived: {error}");
                        vec![Change::Unknown {
                            session_id,
                            method: method.to_owned(),
                        }]
                    }
                }
            }
            "$/cancel_request" => {
                let Some(request_id) = params.get("requestId").and_then(RequestId::from_value)
                else {
                    return Vec::new();
                };
                self.withdraw_ask(&request_id)
            }
            "_kage/ui/update" => self.apply_ui_update(params),
            "_kage/models/changed" => {
                self.models_list();
                vec![Change::Reloaded]
            }
            "_kage/config/changed" => vec![Change::ConfigChanged],
            "_kage/sessions/changed" => {
                let changed: SessionsChanged = serde_json::from_value(params).unwrap_or_default();
                for id in &changed.deleted {
                    self.unlist_session(id);
                }
                vec![Change::SessionsChanged]
            }
            _ => Vec::new(),
        }
    }

    /// Applies a `_kage/ui/update` to the plugin UI this connection
    /// holds. The update's attachment id routes it: the held
    /// attachment's updates apply whether or not another attach is in
    /// flight, an in-flight attach buffers its own updates to replay
    /// on its snapshot, and anything else belongs to an attachment
    /// this connection replaced or never made, and is dropped. An
    /// unreadable one is dropped without changing the held UI.
    fn apply_ui_update(&mut self, params: Value) -> Vec<Change> {
        let Ok(update) = serde_json::from_value::<UiUpdate>(params) else {
            log::debug!("an unreadable _kage/ui/update arrived");
            return Vec::new();
        };
        if let Some(ui) = &mut self.state.plugin_ui
            && ui.attach_id == update.attach_id
        {
            // An update applies only on top of the generation one
            // before it, the contract the wire states. An older one is
            // a stray of a watcher this connection left behind; a
            // newer one would leave a hole the following updates can
            // never fill.
            if ui.cwd != update.cwd || update.generation != ui.generation + 1 {
                return Vec::new();
            }
            apply_update_fields(ui, &update);
            let mut moved = vec![Change::Ui];
            if !update.notices.is_empty() {
                let notices = update.notices;
                moved.push(Change::UiNotices { notices });
            }
            return moved;
        }
        if let Some(Pending::UiAttach { buffered, .. }) = self
            .pending
            .values_mut()
            .find(|pending| matches!(pending, Pending::UiAttach { attach_id, .. } if *attach_id == update.attach_id))
        {
            buffered.push(update);
        }
        Vec::new()
    }

    /// Removes the open ask `request_id`: it was answered elsewhere
    /// or the agent withdrew it through `$/cancel_request`. The ask
    /// leaves the queue with no reply of ours and no decision record;
    /// [`Change::AnsweredElsewhere`] is the host's cue to close the
    /// card. A withdrawn plugin dialog leaves the same way.
    fn withdraw_ask(&mut self, request_id: &RequestId) -> Vec<Change> {
        let mut moved = Vec::new();
        let sessions = self.state.sessions.keys().cloned().collect::<Vec<_>>();
        for session_id in sessions {
            let Some(session) = self.state.sessions.get_mut(&session_id) else {
                continue;
            };
            let Some(index) = session
                .permissions
                .iter()
                .position(|ask| &ask.request_id == request_id)
            else {
                continue;
            };
            session.permissions.remove(index);
            moved.push(Change::Permission {
                id: session_id.clone(),
            });
            moved.push(Change::AnsweredElsewhere {
                id: session_id,
                request_id: request_id.clone(),
            });
        }
        if let Some(index) = self
            .state
            .dialogs
            .iter()
            .position(|ask| &ask.request_id == request_id)
        {
            self.state.dialogs.remove(index);
            moved.push(Change::Dialog);
        }
        moved
    }

    fn handle_success(&mut self, id: &RequestId, result: Value) -> Vec<Change> {
        let Some((RequestId::Number(id), pending)) = self.pending.remove_entry(id) else {
            return Vec::new();
        };
        match pending {
            Pending::Initialize(request) => self.apply_initialize(id, &request, result),
            Pending::NewSession {
                cwd,
                external_agent,
            } => self.apply_new_session(id, cwd, external_agent, result),
            Pending::Open { session_id, .. } => self.apply_open_if_latest(id, session_id, result),
            Pending::List { cwd, seen, whole } => {
                self.apply_list_page(id, cwd.as_deref(), seen, whole, result)
            }
            Pending::Prompt {
                session_id,
                owns_run,
                ..
            } => self.apply_prompt_answer(id, &session_id, owns_run, result),
            Pending::SetConfigOption {
                session_id,
                config_id,
                previous,
            } => match answer::<kage_acp_wire::SetSessionConfigOptionResponse>(
                id,
                result,
                "session/set_config_option result",
            ) {
                Err(failed) => failed,
                Ok(response) => {
                    self.apply_set_config_answer(id, &session_id, &config_id, previous, response)
                }
            },
            Pending::Close { session_id } => self.apply_close(&session_id, id),
            Pending::History {
                session_id,
                cursor,
                lands,
            } => match answer::<SessionHistoryResponse>(id, result, "_kage/session/history result")
            {
                Err(failed) => failed,
                Ok(page) => self.apply_history_page(id, session_id, cursor, lands, page),
            },
            Pending::Delete { session_id } => {
                self.unlist_session(&session_id);
                vec![Change::Directory, Change::Deleted { session_id }]
            }
            pending @ (Pending::ConfigGet
            | Pending::ConfigTest
            | Pending::AuthSet { .. }
            | Pending::Directory
            | Pending::Folders
            | Pending::Trust
            | Pending::Themes
            | Pending::Marks
            | Pending::Plugins
            | Pending::Registry
            | Pending::RegistryInstall
            | Pending::ImageSave
            | Pending::Options) => settings_answer(id, pending, result),
            Pending::Models => self.apply_models(id, result),
            Pending::SwarmResume { session_id }
            | Pending::Compact { session_id }
            | Pending::Rename { session_id } => vec![Change::Session { id: session_id }],
            pending @ (Pending::Started
            | Pending::Undo { .. }
            | Pending::Restore { .. }
            | Pending::Prompts { .. }
            | Pending::Usage { .. }
            | Pending::Rewind { .. }
            | Pending::Fork { .. }
            | Pending::Export { .. }
            | Pending::MediaRead { .. }
            | Pending::WithdrawPrompt { .. }) => session_op_answer(id, pending, result),
            Pending::Fs { session_id, path } => {
                match answer::<kage_acp_wire::FsResult>(id, result, "_kage/fs result") {
                    Err(failed) => failed,
                    Ok(fs_result) => vec![Change::Fs {
                        session_id,
                        path,
                        result: fs_result,
                    }],
                }
            }
            Pending::UiAttach {
                attach_id,
                cwd,
                buffered,
            } => self.land_attach(id, attach_id, result, cwd, buffered),
            Pending::UiCommand { cwd } => Self::land_ui_output(id, result, cwd),
            Pending::UiComplete => {
                match answer::<UiCompletions>(id, result, "_kage/ui/complete result") {
                    Err(failed) => failed,
                    Ok(UiCompletions { items }) => {
                        vec![Change::UiCompletions { request: id, items }]
                    }
                }
            }
        }
    }

    /// Lands the `_kage/ui/attach` answer: the snapshot becomes the
    /// plugin UI this connection holds, and the updates that beat it
    /// replay on it. An answer whose attachment already landed newer
    /// is dropped with its buffered updates: the attach issued after
    /// it took over, whatever a failed attach in between spent.
    fn land_attach(
        &mut self,
        id: u64,
        attach_id: u64,
        result: Value,
        cwd: String,
        buffered: Vec<UiUpdate>,
    ) -> Vec<Change> {
        if id <= self.landed_attach {
            log::debug!("a stale _kage/ui/attach answer arrived and was dropped");
            return Vec::new();
        }
        match answer::<UiSnapshot>(id, result, "_kage/ui/attach result") {
            Err(failed) => failed,
            Ok(snapshot) => {
                self.landed_attach = id;
                let (ui, notices) = fresh_plugin_ui(attach_id, cwd, buffered, snapshot);
                self.state.plugin_ui = Some(ui);
                let mut moved = vec![Change::Ui];
                if !notices.is_empty() {
                    moved.push(Change::UiNotices { notices });
                }
                moved
            }
        }
    }

    /// Lands a `_kage/ui/command` answer: the
    /// output is handed to the host to show where it started.
    fn land_ui_output(id: u64, result: Value, cwd: String) -> Vec<Change> {
        match answer::<kage_acp_wire::UiOutput>(id, result, "_kage/ui command result") {
            Err(failed) => failed,
            Ok(output) => vec![Change::UiOutput { cwd, output }],
        }
    }

    /// Records what the agent said of itself in its answer to the
    /// `initialize` `request`, and what the two agreed on.
    fn apply_initialize(
        &mut self,
        id: u64,
        request: &InitializeRequest,
        result: Value,
    ) -> Vec<Change> {
        match answer::<kage_acp_wire::InitializeResponse>(id, result, "initialize result") {
            Err(failed) => failed,
            Ok(response) => {
                self.state.display_details = kage_acp_wire::display::negotiate(request, &response);
                self.state.protocol_version = Some(response.protocol_version);
                self.state.capabilities = Some(response.agent_capabilities);
                self.state.agent = response.agent_info;
                let kage = response.meta.and_then(|meta| meta.kage).unwrap_or_default();
                self.state.agent_cwd = kage.cwd;
                self.state.agent_defaults = kage.config_options;
                self.state.external_sessions = kage.external_sessions;
                vec![Change::Connection]
            }
        }
    }

    /// Merges a `session/list` page into the directory and asks for
    /// the next one. An empty cursor is the end of the list, not a
    /// page to fetch. A cursor this listing already requested would
    /// ask for an earlier page forever, so paging stops there with an
    /// error.
    fn apply_list_page(
        &mut self,
        id: u64,
        cwd: Option<&str>,
        mut seen: BTreeSet<String>,
        whole: bool,
        result: Value,
    ) -> Vec<Change> {
        let page = match answer::<kage_acp_wire::ListSessionsResponse>(
            id,
            result,
            "session/list result",
        ) {
            Err(failed) => return failed,
            Ok(page) => page,
        };
        for info in page.sessions {
            if let Some(listed) = self
                .state
                .directory
                .iter_mut()
                .find(|listed| listed.session_id == info.session_id)
            {
                *listed = info;
            } else {
                self.state.directory.push(info);
            }
        }
        let next = page
            .next_cursor
            .filter(|cursor| whole && !cursor.is_empty());
        let Some(cursor) = next else {
            return vec![Change::Directory];
        };
        if seen.contains(&cursor) {
            return vec![
                Change::Directory,
                Change::Failed {
                    request: id,
                    error: RpcError::new(-32603, "session/list repeated a cursor"),
                },
            ];
        }
        seen.insert(cursor.clone());
        self.list_sessions_page(cwd, Some(&cursor), seen, true);
        vec![Change::Directory]
    }

    /// Applies an open answer only when it belongs to the newest open
    /// of its session, so an older answer changes nothing.
    fn apply_open_if_latest(&mut self, id: u64, session_id: String, result: Value) -> Vec<Change> {
        if self.latest_open.get(&session_id) != Some(&id) {
            return Vec::new();
        }
        self.apply_open(id, session_id, result)
    }

    /// Records the answer to a `session/load` or `session/resume`. A
    /// session the directory lists as external stays marked as such.
    /// The open's answer replaces whatever config answers were still
    /// in flight from before it, so only a later change may move the
    /// options again. A config answer that already landed after the
    /// open was sent stays in place. A queued prompt whose run ended while
    /// the connection was gone is sent now, unless a prompt from before it
    /// comes back to the user.
    fn apply_open(&mut self, id: u64, session_id: String, result: Value) -> Vec<Change> {
        match answer::<kage_acp_wire::LoadSessionResponse>(id, result, "session open result") {
            Err(failed) => {
                self.latest_open.remove(&session_id);
                failed
            }
            Ok(response) => {
                self.closed.remove(&session_id);
                self.forget_config_before(&session_id, id);
                let external_agent = self
                    .state
                    .directory
                    .iter()
                    .find(|listed| listed.session_id == session_id)
                    .and_then(|listed| listed.meta.as_ref()?.kage.as_ref()?.external_agent.clone());
                let stale_options = self
                    .applied_config
                    .get(&session_id)
                    .is_some_and(|applied| *applied > id);
                let session = self.session_mut(&session_id);
                session.opened = true;
                if !stale_options {
                    session.replace_config_options(response.config_options);
                }
                if external_agent.is_some() {
                    session.external_agent = external_agent;
                }
                self.settle_calls(&session_id);
                let mut changes = self.return_lost(&session_id);
                if changes.is_empty()
                    && self.session_mut(&session_id).read_only.is_none()
                    && self.flush_queue(&session_id)
                {
                    changes.push(Change::Transcript {
                        id: session_id.clone(),
                    });
                }
                changes.push(Change::Session { id: session_id });
                changes
            }
        }
    }

    /// Ends a close answer. Each closed session leaves the state and is
    /// marked closed, unless a newer open was sent for it: a pending
    /// open keeps it so its replay can land, and one that already
    /// answered keeps it open. A session under a newer open of the
    /// closed session or of one of its subagents stays too, since the
    /// replay rebuilding that subtree may report its updates before
    /// announcing it again.
    fn apply_close(&mut self, session_id: &str, before: u64) -> Vec<Change> {
        let mut gone = self.descendants(session_id);
        gone.push(session_id.to_owned());
        self.forget_sessions(&gone, before);
        let mut changes = Vec::new();
        for gone_id in gone {
            self.attempts.remove(&gone_id);
            let reopened = self.latest_open.contains_key(&gone_id);
            if !reopened && self.reopened_in(&gone_id, session_id) {
                self.closed.remove(&gone_id);
                continue;
            }
            let settled = reopened
                && self
                    .state
                    .sessions
                    .get(&gone_id)
                    .is_some_and(|session| session.opened);
            if settled {
                continue;
            }
            self.closed.insert(gone_id.clone());
            if !reopened {
                self.state.sessions.remove(&gone_id);
                changes.push(Change::Session { id: gone_id });
            }
        }
        changes
    }

    /// Whether `id` or an ancestor up to `target` has a newer open, so
    /// a replay of that session may still report `id`'s updates.
    fn reopened_in(&self, id: &str, target: &str) -> bool {
        let mut current = Some(id);
        for _ in 0..=self.state.sessions.len() {
            let Some(id) = current else {
                return false;
            };
            if self.latest_open.contains_key(id) {
                return true;
            }
            if id == target {
                return false;
            }
            current = self
                .state
                .sessions
                .get(id)
                .and_then(|session| session.parent.as_deref());
        }
        false
    }

    /// Records the session a `session/new` answer created.
    fn apply_new_session(
        &mut self,
        id: u64,
        cwd: String,
        external_agent: Option<String>,
        result: Value,
    ) -> Vec<Change> {
        match answer::<kage_acp_wire::NewSessionResponse>(id, result, "session/new result") {
            Err(failed) => failed,
            Ok(response) => {
                let mut session = Session::new(&response.session_id);
                session.opened = true;
                // An empty cwd ran in the agent's own directory.
                session.cwd = if cwd.is_empty() {
                    self.state.agent_cwd.clone()
                } else {
                    Some(cwd)
                };
                session.replace_config_options(response.config_options);
                session.external_agent = external_agent;
                let session_id = session.id.clone();
                self.attempts.remove(&session_id);
                self.state.sessions.insert(session_id.clone(), session);
                vec![Change::Session { id: session_id }]
            }
        }
    }

    /// Records a prompt answer and, when it ended the run, sends the
    /// oldest queued prompt. A stop-and-send owns the run it starts
    /// while the run it stopped is still answering, so the session stays
    /// running, and keeps its last stop, until the last run this client
    /// owns ends. An answer that does not decode still ends the run.
    fn apply_prompt_answer(
        &mut self,
        id: u64,
        session_id: &str,
        owns_run: bool,
        result: Value,
    ) -> Vec<Change> {
        let decoded = answer::<PromptResponse>(id, result, "prompt response");
        if !owns_run || self.owns_a_run(session_id) {
            return decoded.err().unwrap_or_default();
        }
        self.session_mut(session_id).last_stop =
            decoded.as_ref().ok().map(|response| response.stop_reason);
        let mut changes = self.end_run(session_id);
        if let Err(failed) = decoded {
            changes.extend(failed);
        }
        changes
    }

    /// The session whose run request `id` started, when that is a prompt
    /// still to be answered.
    #[must_use]
    pub fn prompted(&self, id: &RequestId) -> Option<&str> {
        match self.pending.get(id)? {
            Pending::Prompt {
                session_id,
                owns_run: true,
                ..
            } => Some(session_id),
            _ => None,
        }
    }

    /// Whether a prompt of this client that owns a run on `session_id`
    /// is still unanswered.
    fn owns_a_run(&self, session_id: &str) -> bool {
        self.pending.values().any(|pending| {
            matches!(pending, Pending::Prompt { session_id: id, owns_run: true, .. } if id == session_id)
        })
    }

    fn handle_failure(&mut self, id: &RequestId, error: RpcError) -> Vec<Change> {
        let Some((RequestId::Number(id), pending)) = self.pending.remove_entry(id) else {
            return Vec::new();
        };
        let mut changes = Vec::new();
        match pending {
            Pending::Prompt {
                session_id,
                owns_run: true,
                sent,
            } if error.code == SESSION_BUSY => return self.wait_again(&session_id, sent.prompt),
            Pending::Prompt {
                session_id,
                owns_run: true,
                sent,
            } => {
                if error.code == INVALID_PARAMS {
                    changes = self.return_refused(&session_id, sent.prompt);
                }
                if !self.owns_a_run(&session_id) {
                    changes.extend(self.end_run(&session_id));
                }
            }
            Pending::Prompt {
                session_id,
                owns_run: false,
                sent,
            } => changes.extend(self.return_steer(&session_id, &sent.prompt)),
            Pending::SetConfigOption {
                session_id,
                config_id,
                previous: Some(previous),
            } if self.is_latest_option(id, &session_id, &config_id) => {
                let restored = self
                    .set_shown_option(&session_id, &config_id, &previous)
                    .is_some();
                if restored {
                    changes.push(Change::Session { id: session_id });
                }
            }
            Pending::Open {
                session_id,
                snapshot,
            } if self.latest_open.get(&session_id) == Some(&id) => {
                self.latest_open.remove(&session_id);
                self.attempts.remove(&session_id);
                if self.closed.contains(&session_id) {
                    let mut gone = self.descendants(&session_id);
                    gone.push(session_id);
                    self.forget_sessions(&gone, id);
                    for gone_id in gone {
                        self.attempts.remove(&gone_id);
                        if !self.has_pending_open(&gone_id) {
                            self.latest_open.remove(&gone_id);
                        }
                        self.closed.insert(gone_id.clone());
                        if let Some(session) = self.state.sessions.remove(&gone_id) {
                            for ask in session.permissions {
                                self.cancel_ask(ask.request_id);
                            }
                        }
                        changes.extend(opened_changes(&gone_id));
                    }
                } else {
                    let session = self.session_mut(&session_id);
                    let draft = session.draft.take();
                    let queue = std::mem::take(&mut session.queue);
                    let steers = std::mem::take(&mut session.steers);
                    let unconfirmed = std::mem::take(&mut session.unconfirmed);
                    let asked_cwd = session.cwd.take();
                    *session = *snapshot;
                    if session.cwd.is_none() {
                        session.cwd = asked_cwd;
                    }
                    session.draft = draft;
                    session.queue = queue;
                    session.steers = steers;
                    session.unconfirmed = unconfirmed;
                    session.running = false;
                    session.in_run = false;
                    session.in_turn = false;
                    session.compacting = false;
                    changes.extend(opened_changes(&session_id));
                    changes.extend(self.return_lost(&session_id));
                }
            }
            _ => {}
        }
        changes.push(Change::Failed { request: id, error });
        changes
    }

    /// Records the models kage can run now, and what a new session starts
    /// with.
    fn apply_models(&mut self, id: u64, result: Value) -> Vec<Change> {
        match answer::<ModelsResponse>(id, result, "_kage/models result") {
            Err(failed) => failed,
            Ok(answer) => {
                if !answer.config_options.is_empty() {
                    self.state.agent_defaults = answer.config_options;
                }
                vec![Change::Models {
                    providers: answer.providers,
                }]
            }
        }
    }

    /// Marks a turn of `session_id` begun, or records its end.
    fn apply_turn(&mut self, session_id: &str, turn: kage_acp_wire::TurnUpdate) -> Vec<Change> {
        if turn.phase == kage_acp_wire::TurnPhase::End {
            self.attempts.remove(session_id);
        }
        let session = self.session_mut(session_id);
        session.in_turn = turn.phase == kage_acp_wire::TurnPhase::Start;
        let joined = session.in_turn && session.take_steers();
        let mut changes = vec![Change::Session {
            id: session_id.into(),
        }];
        if apply_item(session, SessionUpdate::Turn(turn), true) || joined {
            changes.push(Change::Transcript {
                id: session_id.into(),
            });
        }
        changes
    }

    /// Adds a command the user ran in `session_id` from another client to
    /// its transcript, once it ended.
    fn shell_moved(&mut self, session_id: &str, shell: ShellUpdate) -> Vec<Change> {
        if !shell.finished {
            return Vec::new();
        }
        let run = Injected::Shell(ShellRun {
            command: shell.command,
            exit_code: shell.exit_code,
            output: shell.output.unwrap_or_default(),
        });
        let session = self.session_mut(session_id);
        session.items.push(TranscriptItem::Injected(run));
        vec![Change::Transcript {
            id: session_id.to_owned(),
        }]
    }

    /// Marks that a run of `session_id` began or ended. The end of one
    /// another client started sends the oldest queued prompt; this client's
    /// own ends with the answer to its prompt.
    fn run_marked(&mut self, session_id: &str, run: RunUpdate) -> Vec<Change> {
        let closes_turn = run.turn.is_some();
        let session = self.session_mut(session_id);
        session.mark_run(run);
        let mut changes = vec![Change::Session {
            id: session_id.into(),
        }];
        let sent = self.flush_queue(session_id);
        if sent || closes_turn {
            changes.push(Change::Transcript {
                id: session_id.into(),
            });
        }
        changes
    }

    /// Applies a prompt the host took out of a queue of `session_id`.
    /// Prompts for the end of a run wait here and not with the host, so
    /// only a steer can be one of this client's.
    fn prompt_withdrawn(&mut self, session_id: &str, taken: &PromptWithdrawn) -> Vec<Change> {
        match taken.delivery {
            PromptDelivery::Steer => self.return_steer(session_id, &taken.content),
            PromptDelivery::Queue | PromptDelivery::Interrupt => Vec::new(),
        }
    }

    /// Gives back a steer this client sent that the run never read. Every
    /// client hears of it, and the others know no such steer.
    fn return_steer(&mut self, session_id: &str, prompt: &[ContentBlock]) -> Vec<Change> {
        let Some(content) = self.session_mut(session_id).withdraw_steer(prompt) else {
            return Vec::new();
        };
        vec![
            Change::Transcript {
                id: session_id.to_owned(),
            },
            Change::PromptReturned {
                session_id: session_id.to_owned(),
                content,
            },
        ]
    }

    /// Gives back `prompt`, which the host refused before a run took it,
    /// and takes the copy it left in the transcript of `session_id` out.
    fn return_refused(&mut self, session_id: &str, prompt: Vec<ContentBlock>) -> Vec<Change> {
        self.remove_shown(session_id, &prompt);
        vec![
            Change::Transcript {
                id: session_id.to_owned(),
            },
            Change::PromptReturned {
                session_id: session_id.to_owned(),
                content: prompt,
            },
        ]
    }

    /// Puts `prompt` back at the head of the queue of `session_id`, because
    /// the prompt of another client reached the host first. The end of that
    /// client's run sends it again. Its start may still be on the way here,
    /// so nothing is sent now.
    fn wait_again(&mut self, session_id: &str, prompt: Vec<ContentBlock>) -> Vec<Change> {
        self.remove_shown(session_id, &prompt);
        let owns_a_run = self.owns_a_run(session_id);
        let session = self.session_mut(session_id);
        session.queue.insert(0, QueuedPrompt { prompt });
        session.running = owns_a_run;
        vec![
            Change::Session {
                id: session_id.to_owned(),
            },
            Change::Transcript {
                id: session_id.to_owned(),
            },
        ]
    }

    /// Takes the newest copy of `prompt` out of the transcript of
    /// `session_id`.
    fn remove_shown(&mut self, session_id: &str, prompt: &[ContentBlock]) {
        let shown = crate::paste::shown(prompt);
        let items = &mut self.session_mut(session_id).items;
        let copy = items.iter().rposition(
            |item| matches!(item, TranscriptItem::User { content, .. } if *content == shown),
        );
        if let Some(at) = copy {
            items.remove(at);
        }
    }

    /// Applies an update that lands in the transcript, reporting the
    /// views it moved: a plan or a compaction moves the session too,
    /// and a compaction that only starts or stops moves nothing else.
    fn apply_transcript_update(&mut self, session_id: &str, update: SessionUpdate) -> Vec<Change> {
        let (moves_session, moves_transcript) = match &update {
            SessionUpdate::Plan(_) => (true, true),
            SessionUpdate::Compaction(compaction) => {
                (true, compaction.phase == CompactionPhase::Complete)
            }
            _ => (false, true),
        };
        let before = self.session_mut(session_id).items.len();
        let merge = self.attempts.get(session_id).is_none_or(|attempt| {
            before
                .checked_sub(1)
                .is_some_and(|ix| attempt.items.contains(&ix))
        });
        let session = self.session_mut(session_id);
        if !apply_item(session, update, merge) {
            return Vec::new();
        }
        if let Some(attempt) = self.attempts.get_mut(session_id) {
            let items = &self.state.sessions[session_id].items;
            attempt
                .items
                .extend((before..items.len()).filter(|&ix| provisional(&items[ix])));
            attempt
                .items
                .retain(|&ix| items.get(ix).is_some_and(provisional));
        }
        let id = || session_id.to_owned();
        let mut changes = Vec::new();
        if moves_session {
            changes.push(Change::Session { id: id() });
        }
        if moves_transcript {
            changes.push(Change::Transcript { id: id() });
        }
        changes
    }

    /// Adds a message of this client to the transcript of `session_id`.
    /// Only this client shows it, and a reload drops it.
    pub fn add_notice(&mut self, session_id: &str, tone: kage_acp_wire::NoticeTone, text: String) {
        if let Some(session) = self.state.sessions.get_mut(session_id) {
            session.items.push(TranscriptItem::Notice { tone, text });
        }
    }

    /// Applies a notice: the read-only notice also marks the session
    /// read-only, and the released one clears the mark and reports
    /// [`Change::Released`] instead of joining the transcript.
    fn apply_notice(&mut self, session_id: &str, notice: NoticeUpdate) -> Vec<Change> {
        let id = || session_id.to_owned();
        match notice.kind.as_deref() {
            Some(kage_acp_wire::READ_ONLY_NOTICE_KIND) => {
                self.session_mut(session_id).read_only = Some(notice.text.clone());
                let mut changes =
                    self.apply_transcript_update(session_id, SessionUpdate::Notice(notice));
                changes.push(Change::Session { id: id() });
                changes
            }
            Some(kage_acp_wire::RELEASED_NOTICE_KIND) => {
                self.session_mut(session_id).read_only = None;
                vec![Change::Session { id: id() }, Change::Released { id: id() }]
            }
            Some(kage_acp_wire::HISTORY_NOTICE_KIND) => vec![Change::Session { id: id() }],
            _ => self.apply_transcript_update(session_id, SessionUpdate::Notice(notice)),
        }
    }

    fn apply_update(&mut self, session_id: &str, update: SessionUpdate) -> Vec<Change> {
        match update {
            SessionUpdate::Notice(notice) => self.apply_notice(session_id, notice),
            SessionUpdate::UserMessageChunk(_)
            | SessionUpdate::AgentMessageChunk(_)
            | SessionUpdate::AgentThoughtChunk(_)
            | SessionUpdate::ToolCall(_)
            | SessionUpdate::ToolCallUpdate(_)
            | SessionUpdate::Plan(_)
            | SessionUpdate::TurnField(_)
            | SessionUpdate::Compaction(_) => self.apply_transcript_update(session_id, update),
            SessionUpdate::AvailableCommandsUpdate(update) => {
                self.session_mut(session_id).commands = update.available_commands;
                vec![Change::Session {
                    id: session_id.into(),
                }]
            }
            SessionUpdate::CurrentModeUpdate(update) => {
                self.session_mut(session_id)
                    .set_mode(update.current_mode_id);
                vec![Change::Session {
                    id: session_id.into(),
                }]
            }
            SessionUpdate::UsageUpdate(update) => {
                self.session_mut(session_id).report_usage(Usage {
                    used: update.used,
                    size: update.size,
                    cost: update.cost,
                    tokens: update.meta.and_then(|meta| meta.kage),
                });
                vec![Change::Session {
                    id: session_id.into(),
                }]
            }
            SessionUpdate::SessionInfoUpdate(update) => {
                let session = self.session_mut(session_id);
                if update.title.is_some() {
                    session.title = update.title;
                }
                if let Some(cursor) = update.history_cursor {
                    session.older = (cursor > 0).then_some(cursor);
                }
                if update.updated_at.is_some() {
                    session.updated_at = update.updated_at;
                }
                vec![Change::Session {
                    id: session_id.into(),
                }]
            }
            SessionUpdate::ConfigOptionUpdate(update) => {
                self.session_mut(session_id)
                    .replace_config_options(update.config_options);
                vec![Change::Session {
                    id: session_id.into(),
                }]
            }
            SessionUpdate::SubagentUpdate(update) => {
                self.apply_subagent_update(session_id, &update)
            }
            SessionUpdate::Turn(turn) => self.apply_turn(session_id, turn),
            SessionUpdate::Message(message) => {
                self.apply_message(session_id, &message);
                Vec::new()
            }
            SessionUpdate::ProviderRetry(retry) => self.apply_retry(session_id, &retry),
            SessionUpdate::McpStatus(status) => {
                self.session_mut(session_id)
                    .mcp
                    .insert(status.name, status.status);
                vec![Change::Session {
                    id: session_id.into(),
                }]
            }
            SessionUpdate::SessionReplaced(replaced) => self.replace_session(session_id, replaced),
            SessionUpdate::Run(run) => self.run_marked(session_id, run),
            SessionUpdate::PromptWithdrawn(taken) => self.prompt_withdrawn(session_id, &taken),
            SessionUpdate::SentPrompts(sent) => {
                self.session_mut(session_id).account_for(&sent);
                vec![Change::Session {
                    id: session_id.into(),
                }]
            }
            SessionUpdate::Shell(shell) => self.shell_moved(session_id, shell),
            // Not shown: the desktop reads MCP status per server.
            SessionUpdate::McpServers(_) => Vec::new(),
            SessionUpdate::Unknown => {
                log::debug!("a session/update of an unknown kind arrived");
                vec![Change::Unknown {
                    session_id: Some(session_id.to_owned()),
                    method: "session/update".to_owned(),
                }]
            }
        }
    }
}

impl Client {
    /// Reports the page `page` of `session_id`, which request `id` asked
    /// for before `cursor`, as [`Change::HistoryPage`]. A page that
    /// `lands` goes ahead of the session's items when the session still
    /// starts at `cursor`, or replaces the items of an unloaded session
    /// when it is the latest one.
    fn apply_history_page(
        &mut self,
        id: u64,
        session_id: String,
        cursor: Option<u64>,
        lands: bool,
        mut page: SessionHistoryResponse,
    ) -> Vec<Change> {
        if !self.state.display_details {
            page.updates.iter_mut().for_each(discard_details);
        }
        let mut changes = Vec::new();
        if let Some(session) = self.state.sessions.get_mut(&session_id)
            && lands
            && cursor.is_some()
            && session.older == cursor
        {
            let mut older = Session::new(&session_id);
            for update in page.updates.iter().cloned() {
                apply_item(&mut older, update, true);
            }
            let count = older.items.len();
            session.items.prepend(older.items);
            session.older = page.cursor;
            session.prepended += count;
            if let Some(attempt) = self.attempts.get_mut(&session_id) {
                attempt.items = attempt.items.iter().map(|ix| ix + count).collect();
            }
            changes.push(Change::Prepended {
                id: session_id.clone(),
                count,
            });
            changes.push(Change::Transcript {
                id: session_id.clone(),
            });
        } else if let Some(session) = self.state.sessions.get_mut(&session_id)
            && lands
            && cursor == Some(TAIL)
            && session.unloaded
            && is_idle(session)
        {
            let mut latest = Session::new(&session_id);
            for update in page.updates.iter().cloned() {
                apply_item(&mut latest, update, true);
            }
            session.items = latest.items;
            session.older = page.cursor;
            session.unloaded = false;
            self.attempts.remove(&session_id);
            changes.push(Change::Transcript {
                id: session_id.clone(),
            });
        }
        if lands {
            self.settle_calls(&session_id);
        }
        changes.push(Change::HistoryPage {
            request: id,
            session_id,
            updates: page.updates,
            cursor: page.cursor,
        });
        changes
    }

    fn apply_message(&mut self, session_id: &str, message: &kage_acp_wire::MessageUpdate) {
        match message.phase {
            MessagePhase::Start => {
                self.session_mut(session_id);
                self.attempts.insert(
                    session_id.to_owned(),
                    Attempt {
                        message_id: message.message_id.clone(),
                        items: BTreeSet::new(),
                    },
                );
            }
            MessagePhase::End => {
                if self
                    .attempts
                    .get(session_id)
                    .is_some_and(|attempt| attempt.message_id == message.message_id)
                {
                    self.attempts.remove(session_id);
                }
            }
        }
    }

    /// Drops what the failed attempt streamed and says when the next one
    /// starts, in the place of the row about the retry before it.
    fn apply_retry(
        &mut self,
        session_id: &str,
        retry: &kage_acp_wire::ProviderRetryUpdate,
    ) -> Vec<Change> {
        let mut changes = Vec::new();
        if let Some(received) = &mut self.session_mut(session_id).incoming {
            received.discard();
        }
        let matched = self
            .attempts
            .get(session_id)
            .is_some_and(|attempt| retry.message_id.as_ref() == Some(&attempt.message_id));
        let mut gone = match matched.then(|| self.attempts.remove(session_id)).flatten() {
            Some(attempt) => attempt.items,
            None => BTreeSet::new(),
        };
        let session = self.session_mut(session_id);
        let mut rows = session.items.iter().enumerate().rev();
        let last = rows.find(|(ix, _)| !gone.contains(ix));
        if let Some((ix, TranscriptItem::Notice { text, .. })) = last
            && session.retried.as_ref() == Some(text)
        {
            gone.insert(ix);
        }
        if !gone.is_empty() {
            session.items.retain(|ix| !gone.contains(&ix));
            changes.push(Change::AttemptDiscarded {
                id: session_id.into(),
                removed: gone.into_iter().collect(),
            });
        }
        let text = retry.text();
        session.retried = Some(text.clone());
        session.items.push(TranscriptItem::Notice {
            tone: kage_acp_wire::NoticeTone::Info,
            text,
        });
        changes.push(Change::Transcript {
            id: session_id.into(),
        });
        changes
    }

    /// Drops the pending requests and open or config markers bound to
    /// `sessions`, so an answer issued before the close `before`
    /// cannot mutate state the close removed. A reopen sent after the
    /// close is kept, so its answer may bring the session back.
    /// Answers the permission ask `id` as cancelled, for a session this
    /// connection closed, so the agent stops waiting on it.
    fn cancel_ask(&mut self, id: RequestId) {
        self.outgoing.push(Frame::Success {
            id,
            result: serde_json::to_value(RequestPermissionResult {
                outcome: PermissionOutcome::Cancelled,
                meta: None,
            })
            .unwrap_or(Value::Null),
        });
    }

    fn forget_sessions(&mut self, sessions: &[String], before: u64) {
        let gone = |session: &str| sessions.iter().any(|closed| closed == session);
        self.pending
            .retain(|request, pending| match pending_session(pending) {
                Some(session) if gone(session) => {
                    matches!(pending, Pending::Open { .. })
                        && request.as_number().is_some_and(|id| id > before)
                }
                _ => true,
            });
        self.latest_open
            .retain(|id, latest| !sessions.contains(id) || *latest > before);
        self.latest_config_change
            .retain(|id, latest| !sessions.contains(id) || *latest > before);
        self.latest_option_change
            .retain(|(id, _), latest| !sessions.contains(id) || *latest > before);
        self.applied_config
            .retain(|id, latest| !sessions.contains(id) || *latest > before);
    }

    /// Drops the config answers and their markers for `session_id`
    /// that were issued before `before`, such as an open that replaced
    /// the options they were answered against.
    fn forget_config_before(&mut self, session_id: &str, before: u64) {
        self.pending.retain(|request, pending| {
            let Pending::SetConfigOption {
                session_id: target, ..
            } = pending
            else {
                return true;
            };
            target != session_id || request.as_number().is_some_and(|id| id > before)
        });
        self.latest_config_change
            .retain(|id, latest| id != session_id || *latest > before);
        self.latest_option_change
            .retain(|(id, _), latest| id != session_id || *latest > before);
    }

    /// Merges a subagent announcement into its parent, unless the child
    /// was closed and no replay is bringing it back.
    fn apply_subagent_update(&mut self, session_id: &str, update: &SubagentUpdate) -> Vec<Change> {
        let child = update.subagent_session_id.clone();
        if self.closed.contains(&child) {
            if !self.replaying(session_id) {
                return Vec::new();
            }
            self.closed.remove(&child);
        }
        let session = self.session_mut(session_id);
        let agent = session.agents.entry(child.clone()).or_default();
        agent.merge(update);
        self.session_mut(&child).parent = Some(session_id.to_owned());
        self.settle_calls(&child);
        vec![Change::Agents {
            id: session_id.into(),
        }]
    }

    /// Ends the open calls of `session_id` when nothing works on it. An
    /// agent's session follows the state its parent reports.
    fn settle_calls(&mut self, session_id: &str) {
        let Some(session) = self.state.sessions.get(session_id) else {
            return;
        };
        let over = match &session.parent {
            None => is_idle(session),
            Some(parent) => self
                .state
                .sessions
                .get(parent)
                .and_then(|parent| parent.agents.get(session_id))
                .is_some_and(|agent| {
                    matches!(
                        agent.state,
                        Some(
                            SubagentState::Completed
                                | SubagentState::Failed
                                | SubagentState::Cancelled
                        )
                    )
                }),
        };
        if over {
            self.session_mut(session_id).end_calls();
        }
    }

    /// Whether an open of `session_id` is still unanswered.
    fn has_pending_open(&self, session_id: &str) -> bool {
        self.pending.values().any(
            |pending| matches!(pending, Pending::Open { session_id: id, .. } if id == session_id),
        )
    }

    /// Whether `session_id` or one of its ancestors has a pending open,
    /// so a replay may announce its subtree again.
    fn replaying(&self, session_id: &str) -> bool {
        let mut current = Some(session_id);
        for _ in 0..=self.state.sessions.len() {
            let Some(id) = current else {
                return false;
            };
            if self.has_pending_open(id) {
                return true;
            }
            current = self
                .state
                .sessions
                .get(id)
                .and_then(|session| session.parent.as_deref());
        }
        false
    }

    /// The subagent sessions under `session_id`, at any depth.
    fn descendants(&self, session_id: &str) -> Vec<String> {
        self.state
            .sessions
            .values()
            .filter(|session| self.is_under(session, session_id))
            .map(|session| session.id.clone())
            .collect()
    }

    /// Whether `session` hangs under `ancestor`. The walk is bounded by
    /// the session count, so a malformed parent cycle ends it.
    fn is_under(&self, session: &Session, ancestor: &str) -> bool {
        let mut parent = session.parent.as_deref();
        for _ in 0..self.state.sessions.len() {
            match parent {
                Some(id) if id == ancestor => return true,
                Some(id) => {
                    parent = self
                        .state
                        .sessions
                        .get(id)
                        .and_then(|s| s.parent.as_deref());
                }
                None => return false,
            }
        }
        false
    }

    /// An undo or rewind replaced the session's conversation: drop the
    /// transcript and agents, which the replay that follows rebuilds.
    fn replace_session(
        &mut self,
        session_id: &str,
        replaced: kage_acp_wire::SessionReplacedUpdate,
    ) -> Vec<Change> {
        for child in self.descendants(session_id) {
            self.state.sessions.remove(&child);
            self.attempts.remove(&child);
        }
        self.attempts.remove(session_id);
        let session = self.session_mut(session_id);
        session.items.clear();
        session.unloaded = false;
        session.older = None;
        session.prepended = 0;
        session.agents.clear();
        session.plan = None;
        session.last_stop = None;
        session.compacting = false;
        if replaced.title.is_some() {
            session.title = replaced.title;
        }
        vec![
            Change::Replaced {
                id: session_id.into(),
            },
            Change::Transcript {
                id: session_id.into(),
            },
            Change::Session {
                id: session_id.into(),
            },
            Change::Agents {
                id: session_id.into(),
            },
        ]
    }
}

/// A history cursor past every item, which asks for the latest page.
const TAIL: u64 = u64::MAX;

/// Whether no run, turn or compaction of `session` is under way, so its
/// recorded file holds everything it shows.
fn is_idle(session: &Session) -> bool {
    !session.in_flight() && !session.compacting
}

/// Whether an item can still be withdrawn with a failed provider message.
fn provisional(item: &TranscriptItem) -> bool {
    matches!(
        item,
        TranscriptItem::Assistant { .. }
            | TranscriptItem::Thinking { .. }
            | TranscriptItem::Media { .. }
    ) || matches!(item, TranscriptItem::ToolCall(call) if call.status == kage_acp_wire::ToolCallStatus::Pending)
}

/// Applies transcript updates, allowing chunks to extend the trailing item
/// only when it belongs to the same provider attempt.
fn apply_item(session: &mut Session, update: SessionUpdate, merge: bool) -> bool {
    match update {
        SessionUpdate::UserMessageChunk(chunk) => {
            // A prompt arrives as one chunk per block, text first, and
            // the wire names no message: a text chunk starts a prompt,
            // and an image or resource chunk belongs to the prompt
            // before it.
            let prompt = |content| TranscriptItem::User {
                content: vec![content],
                steered: false,
            };
            if let Some(text) = chunk.content.as_text() {
                let parts = user_text::split(text).into_iter();
                session.items.extend(parts.map(|part| match part {
                    UserText::Typed(words) => prompt(ContentBlock::text(words)),
                    UserText::Injected(part) => TranscriptItem::Injected(part),
                }));
            } else if matches!(session.items.last(), Some(TranscriptItem::User { .. }))
                && let Some(TranscriptItem::User { content, .. }) =
                    session.items.last_mut_where(|_| true)
            {
                content.push(chunk.content);
            } else {
                session.items.push(prompt(chunk.content));
            }
            true
        }
        SessionUpdate::AgentMessageChunk(chunk) => {
            session.receive_text(&chunk.content);
            session.append_chunk(&chunk.content, true, merge);
            true
        }
        SessionUpdate::AgentThoughtChunk(chunk) => {
            session.receive_text(&chunk.content);
            session.append_chunk(&chunk.content, false, merge);
            if let Some(ms) = chunk.meta.and_then(|meta| meta.kage.duration_ms)
                && let Some(TranscriptItem::Thinking { took_ms, .. }) =
                    session.items.last_mut_where(|_| true)
            {
                *took_ms = Some(ms);
            }
            true
        }
        SessionUpdate::ToolCall(call) => {
            let kage = call.meta.map(|meta| meta.kage).unwrap_or_default();
            if let Some(received) = &mut session.incoming {
                received.call(&call.tool_call_id, call.raw_input.as_ref());
            }
            session.items.push(TranscriptItem::ToolCall(ToolCallItem {
                tool_call_id: call.tool_call_id,
                title: call.title,
                name: call.name,
                locations: call.locations,
                kind: call.kind,
                status: call.status,
                input: call.raw_input,
                swarm: kage.swarm,
                content: call.content,
                raw_output: call.raw_output,
                took_ms: kage.duration_ms,
            }));
            true
        }
        SessionUpdate::ToolCallUpdate(update) => {
            let call_id = update.tool_call_id.clone();
            if let (Some(received), Some(input)) = (&mut session.incoming, &update.raw_input) {
                received.grow_call(&call_id, input);
            }
            let call = session.items.last_mut_where(
                |item| matches!(item, TranscriptItem::ToolCall(call) if call.tool_call_id == call_id),
            );
            let Some(TranscriptItem::ToolCall(call)) = call else {
                return false;
            };
            call.merge(&update);
            true
        }
        SessionUpdate::Plan(plan) => {
            session.set_plan(plan.entries);
            true
        }
        SessionUpdate::Notice(notice) => {
            session.items.push(TranscriptItem::Notice {
                tone: notice.tone,
                text: notice.text,
            });
            true
        }
        SessionUpdate::Compaction(compaction) => {
            apply_compaction(session, compaction);
            true
        }
        SessionUpdate::Turn(turn) if turn.phase == kage_acp_wire::TurnPhase::End => {
            session.items.push(TranscriptItem::TurnEnd {
                reason: turn.reason,
                at: turn.at,
                took_ms: turn.took_ms,
                turn: turn.turn,
                fields: Vec::new(),
            });
            true
        }
        SessionUpdate::TurnField(update) => session.set_turn_field(update),
        _ => false,
    }
}

/// Marks a compaction as running or over, and adds the record of one that
/// finished.
fn apply_compaction(session: &mut Session, compaction: CompactionUpdate) {
    session.compacting = compaction.phase == CompactionPhase::Started;
    if compaction.phase == CompactionPhase::Complete {
        session.items.push(TranscriptItem::Compaction {
            kept: compaction.kept.unwrap_or(0),
            before: compaction.before,
            after: compaction.after,
            summarized: compaction.summarized,
            summary: compaction.summary,
        });
    }
}

/// The transcript record of a decision: the subject the ask named,
/// the chosen option's label as offered, whether it lets the call
/// proceed, and any feedback text. An answer without a chosen option
/// records `cancelled`. A label for an option id the ask never
/// offered is the id itself, never a made-up name.
fn decision_record(
    ask: &PermissionAsk,
    decision: &PermissionDecision,
    option_id: Option<&str>,
) -> TranscriptItem {
    let subject = ask.subject();
    let chosen = option_id.and_then(|option_id| {
        ask.options
            .iter()
            .find(|option| option.option_id == option_id)
    });
    if let PermissionDecision::Answer { answer, .. } = decision {
        return TranscriptItem::Decision {
            subject,
            label: answer.join(", "),
            allowed: true,
            feedback: None,
        };
    }
    let label = match chosen {
        Some(option) => option.name.clone(),
        None => option_id.map_or_else(|| "cancelled".to_owned(), str::to_owned),
    };
    let allowed = chosen.is_some_and(|option| {
        matches!(
            option.kind,
            PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways
        )
    });
    let feedback = match decision {
        PermissionDecision::Feedback { feedback, .. } => Some(feedback.clone()),
        PermissionDecision::Approval { approval, .. } => approval.message.clone(),
        _ => None,
    };
    TranscriptItem::Decision {
        subject,
        label,
        allowed,
        feedback,
    }
}

/// Decodes a request answer, or the change that reports it undecodable.
fn answer<T: serde::de::DeserializeOwned>(
    id: u64,
    result: Value,
    what: &str,
) -> Result<T, Vec<Change>> {
    serde_json::from_value(result).map_err(|_| {
        vec![Change::Failed {
            request: id,
            error: RpcError::invalid_params(what),
        }]
    })
}

/// The plugin UI a snapshot carries, with the updates that beat it
/// replayed on it, in arrival order, and the notices they carried. Only an update of this
/// attachment, chaining on the generation before it, replays, so the
/// stray of a watcher this connection left behind dies here.
fn fresh_plugin_ui(
    attach_id: u64,
    cwd: String,
    buffered: Vec<UiUpdate>,
    snapshot: UiSnapshot,
) -> (PluginUi, Vec<UiNotice>) {
    let mut ui = PluginUi {
        attach_id,
        cwd,
        generation: snapshot.generation,
        keymap: snapshot.keymap,
        desktop_keymap: snapshot.desktop_keymap,
        highlights: snapshot.highlights,
        options: snapshot.options,
        option_sources: snapshot.option_sources,
        commands: snapshot.commands,
        status: snapshot.status,
        slots: snapshot.slots,
        block_kinds: snapshot.block_kinds,
        autocomplete: snapshot.autocomplete,
        terminal_hooks: snapshot.terminal_hooks,
    };
    let mut notices = Vec::new();
    for update in buffered {
        if update.cwd == ui.cwd && update.generation == ui.generation + 1 {
            apply_update_fields(&mut ui, &update);
            notices.extend(update.notices);
        }
    }
    (ui, notices)
}

/// Applies an update's present fields over `ui`. A field the update
/// omits did not change.
fn apply_update_fields(ui: &mut PluginUi, update: &UiUpdate) {
    ui.generation = update.generation;
    if let Some(keymap) = &update.keymap {
        ui.keymap.clone_from(keymap);
    }
    if let Some(keymap) = &update.desktop_keymap {
        ui.desktop_keymap.clone_from(keymap);
    }
    if let Some(highlights) = &update.highlights {
        ui.highlights.clone_from(highlights);
    }
    if let Some(options) = &update.options {
        ui.options.clone_from(options);
    }
    if let Some(option_sources) = &update.option_sources {
        ui.option_sources.clone_from(option_sources);
    }
    if let Some(commands) = &update.commands {
        ui.commands.clone_from(commands);
    }
    if let Some(status) = &update.status {
        ui.status.clone_from(status);
    }
    if let Some(slots) = &update.slots {
        ui.slots.clone_from(slots);
    }
    if let Some(block_kinds) = &update.block_kinds {
        ui.block_kinds.clone_from(block_kinds);
    }
    if let Some(autocomplete) = update.autocomplete {
        ui.autocomplete = autocomplete;
    }
    if let Some(terminal_hooks) = update.terminal_hooks {
        ui.terminal_hooks = terminal_hooks;
    }
}

/// The parameters of an outgoing frame. Every wire type serializes
/// infallibly, so a failure here is a bug in the schema, not in a
/// caller's input.
fn params<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("wire type serializes")
}

/// What the answer to a rewind changed: the conversation, unless files
/// that changed since stopped it, and the files, unless it left them out.
fn rewound(
    session_id: String,
    at: Option<String>,
    what: RewindWhat,
    asked: ChangedFiles,
    answer: SessionUndoResponse,
) -> Vec<Change> {
    let asks = asked == ChangedFiles::Ask && !answer.changed.is_empty();
    let mut changes = Vec::new();
    if what != RewindWhat::Files && !asks {
        changes.push(Change::Undone {
            session_id: session_id.clone(),
            prompt: answer.prompt,
        });
    }
    if what != RewindWhat::Conversation {
        changes.push(Change::Rewound {
            session_id,
            at,
            what,
            asks,
            files: answer.files,
            changed: answer.changed,
            error: answer.files_error,
        });
    }
    changes
}

/// Lands the answer to a session operation: the change it makes, or
/// the failure of a malformed answer.
fn session_op_answer(id: u64, pending: Pending, result: Value) -> Vec<Change> {
    match pending {
        Pending::WithdrawPrompt { session_id } => {
            match answer::<kage_acp_wire::PromptWithdrawn>(
                id,
                result,
                "_kage/prompt/withdraw result",
            ) {
                Err(failed) => failed,
                Ok(withdrawn) => vec![Change::PromptWithdrawn {
                    request: id,
                    session_id,
                    delivery: withdrawn.delivery,
                    content: withdrawn.content,
                }],
            }
        }
        Pending::MediaRead { session_id } => {
            match answer::<kage_acp_wire::MediaReadResponse>(id, result, "_kage/media/read result")
            {
                Err(failed) => failed,
                Ok(media) => vec![Change::MediaRead {
                    request: id,
                    session: session_id,
                    mime: media.mime,
                    data: media.data,
                    sha256: media.sha256,
                }],
            }
        }
        Pending::Rewind {
            session_id,
            at,
            what,
            asked,
        } => match answer::<SessionUndoResponse>(id, result, "_kage/session/rewind result") {
            Err(failed) => failed,
            Ok(answer) => rewound(session_id, at, what, asked, answer),
        },
        Pending::Undo { session_id } => {
            match answer::<SessionUndoResponse>(id, result, "_kage/session/undo result") {
                Err(failed) => failed,
                Ok(undone) => vec![Change::Undone {
                    session_id,
                    prompt: undone.prompt,
                }],
            }
        }
        Pending::Restore {
            session_id,
            redo,
            asked,
        } => match answer::<RestoreFilesResponse>(id, result, "_kage/session/restore result") {
            Err(failed) => failed,
            Ok(restored) => vec![Change::Restored {
                session_id,
                redo,
                asked,
                files: restored.files,
                changed: restored.changed,
            }],
        },
        Pending::Prompts { session_id } => {
            match answer::<SessionPromptsResponse>(id, result, "_kage/session/prompts result") {
                Err(failed) => failed,
                Ok(listed) => vec![Change::Prompts {
                    session_id,
                    prompts: listed.prompts,
                }],
            }
        }
        Pending::Usage { session_id } => {
            match answer::<SessionUsageResponse>(id, result, "_kage/session/usage result") {
                Err(failed) => failed,
                Ok(report) => vec![Change::Usage {
                    session_id,
                    report: Box::new(report),
                }],
            }
        }
        Pending::Fork { session_id } => {
            match answer::<SessionForkResponse>(id, result, "_kage/session/fork result") {
                Err(failed) => failed,
                Ok(fork) => vec![Change::Forked {
                    from: session_id,
                    to: fork.session_id,
                }],
            }
        }
        Pending::Export { session_id } => {
            match answer::<SessionExportResponse>(id, result, "_kage/session/export result") {
                Err(failed) => failed,
                Ok(export) => vec![Change::Exported {
                    session_id,
                    markdown: export.markdown,
                }],
            }
        }
        // A shell command or MCP restart answers nothing: what it
        // started reports through the session's updates.
        _ => Vec::new(),
    }
}

/// The change a settings answer makes: a config snapshot, a provider
/// test, a saved key, the model list or the engine options.
fn settings_answer(id: u64, pending: Pending, result: Value) -> Vec<Change> {
    match pending {
        Pending::ConfigGet => vec![Change::Config {
            request: id,
            config: result,
        }],
        Pending::ConfigTest => {
            match answer::<kage_acp_wire::ConfigTestResult>(id, result, "_kage/config/test result")
            {
                Err(failed) => failed,
                Ok(result) => vec![Change::Tested {
                    request: id,
                    result,
                }],
            }
        }
        Pending::AuthSet { provider } => vec![Change::KeySaved { provider }],
        Pending::Directory => match answer::<kage_acp_wire::DirectoryResult>(
            id,
            result,
            "_kage/providers/directory result",
        ) {
            Err(failed) => failed,
            Ok(result) => vec![Change::ProviderDirectory {
                request: id,
                providers: result.providers,
            }],
        },
        Pending::Folders => {
            match answer::<kage_acp_wire::FoldersResult>(id, result, "_kage/folders result") {
                Err(failed) => failed,
                Ok(result) => vec![Change::Folders {
                    request: id,
                    result,
                }],
            }
        }
        Pending::Trust => {
            match answer::<kage_acp_wire::TrustResult>(id, result, "_kage/trust result") {
                Err(failed) => failed,
                Ok(result) => vec![Change::Trust {
                    request: id,
                    asks: result.asks,
                }],
            }
        }
        Pending::Themes => {
            match answer::<kage_acp_wire::ThemesResult>(id, result, "_kage/themes result") {
                Err(failed) => failed,
                Ok(result) => vec![Change::Themes {
                    themes: result.themes,
                }],
            }
        }
        Pending::Marks => match answer(id, result, "_kage/marks/set result") {
            Err(failed) => failed,
            Ok(marks) => vec![Change::Marks { request: id, marks }],
        },
        Pending::Plugins => vec![Change::Plugins { request: id }],
        Pending::Registry => match answer::<kage_acp_wire::RegistrySearchResult>(
            id,
            result,
            "_kage/registry/search result",
        ) {
            Err(failed) => failed,
            Ok(result) => vec![Change::Registry {
                request: id,
                result,
            }],
        },
        Pending::RegistryInstall => match answer::<kage_acp_wire::RegistryInstallResult>(
            id,
            result,
            "_kage/registry/install result",
        ) {
            Err(failed) => failed,
            Ok(result) => vec![Change::RegistryInstalled {
                request: id,
                result,
            }],
        },
        Pending::Options => match answer::<OptionsResponse>(id, result, "_kage/options result") {
            Err(failed) => failed,
            Ok(answer) => vec![Change::Options {
                request: id,
                options: answer.options,
            }],
        },
        // `_kage/image/save` answers nothing: the engine reports where the
        // image went as a session notice.
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn tool_call_metadata_survives_initial_and_partial_updates() {
        fn get_call(session: &Session) -> &ToolCallItem {
            match &session.items[0] {
                TranscriptItem::ToolCall(call) => call,
                _ => panic!("expected tool call"),
            }
        }

        let mut session = Session::new("s");
        let initial = json!({
            "sessionUpdate": "tool_call", "toolCallId": "c", "title": "Read",
            "name": "read_file", "locations": [{"path": "/a", "line": 42}, {"path": "/b", "line": null}],
            "rawInput": {"path": "/a"}, "rawOutput": {"result": true}
        });
        let update: SessionUpdate = serde_json::from_value(initial.clone()).unwrap();
        let encoded = serde_json::to_value(&update).unwrap();
        assert_eq!(encoded["name"], initial["name"]);
        assert_eq!(encoded["rawOutput"], initial["rawOutput"]);
        assert_eq!(encoded["locations"][0], initial["locations"][0]);
        assert_eq!(encoded["locations"][1], json!({"path": "/b"}));
        assert!(apply_item(&mut session, update, true));

        let call = get_call(&session);
        assert_eq!(call.name.as_deref(), Some("read_file"));
        assert_eq!(call.locations.as_ref().unwrap()[0].line, Some(42));
        assert_eq!(call.raw_output, Some(json!({"result": true})));

        for update in [
            json!({"sessionUpdate":"tool_call_update", "toolCallId":"c"}),
            json!({"sessionUpdate":"tool_call_update", "toolCallId":"c", "name": null,
                   "locations": null, "rawInput": null, "rawOutput": null}),
        ] {
            assert!(apply_item(
                &mut session,
                serde_json::from_value(update).unwrap(),
                true,
            ));
        }
        let call = get_call(&session);
        assert_eq!(call.name.as_deref(), Some("read_file"));
        assert_eq!(call.locations.as_ref().unwrap().len(), 2);
        assert_eq!(call.input, Some(json!({"path": "/a"})));
        assert_eq!(call.raw_output, Some(json!({"result": true})));

        let update = json!({"sessionUpdate":"tool_call_update", "toolCallId":"c",
            "name":"read", "locations":[], "rawOutput":[1, 2]});
        assert!(apply_item(
            &mut session,
            serde_json::from_value(update).unwrap(),
            true,
        ));
        let call = get_call(&session);
        assert_eq!(call.name.as_deref(), Some("read"));
        assert_eq!(call.locations, Some(vec![]));
        assert_eq!(call.raw_output, Some(json!([1, 2])));
    }

    #[test]
    fn new_session_sends_cwd_and_mcp_servers() {
        let mut client = Client::new();
        client.new_session("/project", &[], None);
        let outgoing = client.take_outgoing();
        assert_eq!(outgoing.len(), 1);
        assert_eq!(outgoing[0].to_value()["method"], json!("session/new"));
        assert_eq!(
            outgoing[0].to_value()["params"],
            json!({ "cwd": "/project", "mcpServers": [] })
        );
    }

    #[test]
    fn load_session_sends_the_meta_a_kage_client_asks_with() {
        let mut client = Client::new();
        let meta = NewSessionMeta {
            kage: Some(kage_acp_wire::NewSessionKage {
                permission_mode: Some("bypass".to_owned()),
                ..kage_acp_wire::NewSessionKage::default()
            }),
        };
        client.load_session("s1", "/project", &[], Some(meta));
        let outgoing = client.take_outgoing();
        assert_eq!(outgoing[0].to_value()["method"], json!("session/load"));
        assert_eq!(
            outgoing[0].to_value()["params"],
            json!({
                "sessionId": "s1",
                "cwd": "/project",
                "mcpServers": [],
                "_meta": { "kage": { "permissionMode": "bypass" } },
            })
        );
        // A load without a meta sends none, so agents that do not
        // know the field see nothing.
        let mut client = Client::new();
        client.load_session("s1", "/project", &[], None);
        let params = client.take_outgoing()[0].to_value()["params"].clone();
        assert!(params.get("_meta").is_none(), "{params}");
    }

    #[test]
    fn external_session_capability_requires_current_handshake() {
        let mut client = Client::new();
        assert!(!client.state().external_sessions);
        for (advertised, expected) in [(Some(true), true), (Some(false), false), (None, false)] {
            let id = client.initialize(ClientCapabilities::default(), None);
            assert!(!client.state().external_sessions);
            let mut result = json!({"protocolVersion": 1, "agentCapabilities": {}});
            if let Some(value) = advertised {
                result["_meta"] = json!({"kage": {"externalSessions": value}});
            }
            client.handle(Frame::Success {
                id: RequestId::Number(id),
                result,
            });
            assert_eq!(client.state().external_sessions, expected);
        }
    }

    #[test]
    fn external_sessions_are_marked_when_created_or_opened_from_the_list() {
        let mut client = Client::new();
        let created = client.new_session_with_external_agent("/project", &[], "reviewer");
        client.handle(Frame::Success {
            id: RequestId::Number(created),
            result: json!({"sessionId": "made"}),
        });
        assert_eq!(
            client
                .state()
                .session("made")
                .unwrap()
                .external_agent
                .as_deref(),
            Some("reviewer")
        );
        let listed = client.list_sessions(None, None);
        client.handle(Frame::Success {
            id: RequestId::Number(listed),
            result: json!({"sessions": [
                {"sessionId": "kept", "cwd": "/project", "_meta": {"kage": {"externalAgent": "claude"}}},
                {"sessionId": "native", "cwd": "/project"}
            ]}),
        });
        for (id, expected) in [("kept", Some("claude")), ("native", None)] {
            let (opened, _) = client.load_session(id, "/project", &[], None);
            client.handle(Frame::Success {
                id: RequestId::Number(opened),
                result: json!({}),
            });
            assert_eq!(
                client
                    .state()
                    .session(id)
                    .unwrap()
                    .external_agent
                    .as_deref(),
                expected
            );
        }
    }

    #[test]
    fn new_session_can_request_a_configured_external_agent() {
        let mut client = Client::new();
        client.new_session("/project", &[], None);
        client.new_session_with_external_agent("/project", &[], "reviewer");
        let outgoing = client.take_outgoing();
        assert_eq!(outgoing.len(), 2);
        assert_eq!(outgoing[0].to_value()["method"], json!("session/new"));
        assert_eq!(
            outgoing[0].to_value()["params"],
            json!({
                "cwd": "/project", "mcpServers": []
            })
        );
        assert_eq!(outgoing[1].to_value()["method"], json!("session/new"));
        assert_eq!(
            outgoing[1].to_value()["params"],
            json!({
                "cwd": "/project", "mcpServers": [],
                "_meta": {"kage": {"externalAgent": "reviewer"}}
            })
        );
    }

    /// A permission ask whose request id is a string, as agents that
    /// assign string ids send.
    fn string_id_ask() -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": "abc",
            "method": "session/request_permission",
            "params": {
                "sessionId": "s1",
                "toolCall": { "toolCallId": "c1" },
                "options": [
                    { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
                    { "optionId": "reject", "name": "Reject", "kind": "reject_once" }
                ]
            }
        })
    }

    #[test]
    fn string_id_asks_open_a_card_and_take_an_answer() {
        let mut client = Client::new();
        let frame = Frame::parse(&string_id_ask()).unwrap();
        assert_eq!(
            client.handle(frame),
            vec![Change::Permission { id: "s1".into() }]
        );
        assert_eq!(
            client.state().session("s1").unwrap().permissions.len(),
            1,
            "the ask is queued under its string id"
        );
        let answered = client.reply_permission(
            "s1",
            RequestId::String("abc".into()),
            &PermissionDecision::Allow,
        );
        assert!(!answered.is_empty());
        let outgoing = client.take_outgoing();
        assert_eq!(outgoing.len(), 1);
        match &outgoing[0] {
            Frame::Success { id, result } => {
                assert_eq!(*id, RequestId::String("abc".into()));
                let result = result.to_string();
                assert!(result.contains("allow"), "the allow option was picked");
            }
            other => panic!("expected a success answer, got {other:?}"),
        }
        assert_eq!(outgoing[0].to_value()["id"], json!("abc"));
    }

    #[test]
    fn a_compaction_started_flags_the_session_until_the_compaction_lands() {
        let mut client = Client::new();
        let frame = |update: Value| {
            Frame::parse(&json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {"sessionId": "s1", "update": update}
            }))
            .unwrap()
        };
        client.handle(frame(json!({
            "sessionUpdate": "_kage/compaction",
            "phase": "started",
            "kept": 4,
            "summarized": 12
        })));
        assert!(client.state().session("s1").unwrap().compacting);

        client.handle(frame(json!({
            "sessionUpdate": "_kage/compaction",
            "phase": "complete",
            "kept": 4,
            "before": 1200,
            "after": 300,
            "summarized": 12,
            "summary": "framed"
        })));
        let session = client.state().session("s1").unwrap();
        assert!(!session.compacting, "the compaction closes the flag");
        match &session.items[..] {
            [
                TranscriptItem::Compaction {
                    kept,
                    before,
                    after,
                    summarized,
                    summary,
                },
            ] => {
                assert_eq!(*kept, 4);
                assert_eq!((*before, *after), (Some(1200), Some(300)));
                assert_eq!(*summarized, Some(12));
                assert_eq!(summary.as_deref(), Some("framed"));
            }
            other => panic!("expected one compaction item, got {other:?}"),
        }
    }

    #[test]
    fn a_replaced_session_drops_its_transcript_and_takes_the_title() {
        let mut client = Client::new();
        let frame = |update: Value| {
            Frame::parse(&json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {"sessionId": "s1", "update": update}
            }))
            .unwrap()
        };
        client.handle(frame(json!({
            "sessionUpdate": "user_message_chunk",
            "content": {"type": "text", "text": "gone"}
        })));
        client.handle(frame(json!({
            "sessionUpdate": "_kage/session_replaced",
            "title": "Kept"
        })));
        let session = client.state().session("s1").unwrap();
        assert!(session.items.is_empty());
        assert_eq!(session.title.as_deref(), Some("Kept"));
    }

    #[test]
    fn an_aborted_compaction_closes_the_flag_without_a_card() {
        let mut client = Client::new();
        let frame = |update: Value| {
            Frame::parse(&json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {"sessionId": "s1", "update": update}
            }))
            .unwrap()
        };
        client.handle(frame(json!({
            "sessionUpdate": "_kage/compaction",
            "phase": "started",
            "kept": 4,
            "summarized": 12
        })));
        client.handle(frame(json!({
            "sessionUpdate": "_kage/compaction",
            "phase": "aborted"
        })));
        let session = client.state().session("s1").unwrap();
        assert!(!session.compacting);
        assert!(session.items.is_empty(), "an abort leaves no card");
    }

    #[test]
    fn a_compaction_without_a_phase_is_the_older_complete_shape() {
        let mut client = Client::new();
        client
            .handle(
                Frame::parse(&json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": "s1",
                        "update": {
                            "sessionUpdate": "_kage/compaction",
                            "kept": 4,
                            "before": 1200,
                            "after": 300
                        }
                    }
                }))
                .unwrap(),
            )
            .first()
            .unwrap();
        let session = client.state().session("s1").unwrap();
        assert!(!session.compacting);
        match &session.items[..] {
            [
                TranscriptItem::Compaction {
                    kept,
                    before,
                    after,
                    summarized,
                    summary,
                },
            ] => {
                assert_eq!(*kept, 4);
                assert_eq!((*before, *after), (Some(1200), Some(300)));
                assert_eq!(*summarized, None);
                assert_eq!(*summary, None);
            }
            other => panic!("expected one compaction item, got {other:?}"),
        }
    }

    #[test]
    fn a_string_request_id_cancel_withdraws_the_ask() {
        let mut client = Client::new();
        client.handle(Frame::parse(&string_id_ask()).unwrap());
        let cancel = json!({
            "jsonrpc": "2.0",
            "method": "$/cancel_request",
            "params": { "requestId": "abc" }
        });
        let changes = client.handle(Frame::parse(&cancel).unwrap());
        assert!(changes.iter().any(|change| matches!(
            change,
            Change::AnsweredElsewhere {
                request_id: RequestId::String(id),
                ..
            } if id == "abc"
        )));
        assert!(client.state().session("s1").unwrap().permissions.is_empty());
    }

    #[test]
    fn an_empty_cursor_ends_the_paging() {
        let mut client = Client::new();
        client.list_sessions(None, None);
        let _ = client.take_outgoing();

        let changes = client.handle(Frame::Success {
            id: RequestId::Number(1),
            result: json!({"sessions": [], "nextCursor": ""}),
        });
        assert_eq!(changes, vec![Change::Directory]);
        assert!(
            client.take_outgoing().is_empty(),
            "an empty cursor is the end of the list"
        );
    }

    #[test]
    fn a_non_empty_cursor_still_pages() {
        let mut client = Client::new();
        client.list_sessions(None, None);
        let _ = client.take_outgoing();

        client.handle(Frame::Success {
            id: RequestId::Number(1),
            result: json!({"sessions": [], "nextCursor": "50"}),
        });
        let outgoing = client.take_outgoing();
        assert_eq!(outgoing.len(), 1);
        assert_eq!(
            outgoing[0].to_value()["params"]["cursor"],
            json!("50"),
            "the named page is fetched"
        );
    }

    #[test]
    fn a_missing_cursor_ends_the_paging() {
        let mut client = Client::new();
        client.list_sessions(None, None);
        let _ = client.take_outgoing();

        client.handle(Frame::Success {
            id: RequestId::Number(1),
            result: json!({"sessions": []}),
        });
        assert!(client.take_outgoing().is_empty());
    }

    #[test]
    fn numeric_id_flows_are_unchanged() {
        let mut client = Client::new();
        let request_id = client.initialize(ClientCapabilities::default(), None);
        let outgoing = client.take_outgoing();
        let Frame::Request { id, .. } = &outgoing[0] else {
            panic!("expected a request");
        };
        assert_eq!(*id, RequestId::Number(request_id));
        client.handle(Frame::Success {
            id: RequestId::Number(request_id),
            result: json!({
                "protocolVersion": 1,
                "agentCapabilities": {},
                "agentInfo": { "name": "agent" }
            }),
        });
        assert_eq!(client.state().protocol_version, Some(1));
    }

    #[test]
    fn a_failed_load_restores_the_transcript_it_replaced() {
        let mut client = Client::new();
        let sent = client.prompt("s1", vec![ContentBlock::text("first ask")]);
        assert!(matches!(sent, PromptOutcome::Sent { .. }));
        let held = client.prompt("s1", vec![ContentBlock::text("second ask")]);
        assert_eq!(held, PromptOutcome::Queued);

        let (load_id, _) = client.load_session("s1", "", &[], None);
        assert!(
            client.state().session("s1").unwrap().items.is_empty(),
            "the open replaced the transcript"
        );

        let changes = client.handle(Frame::Failure {
            id: RequestId::Number(load_id),
            error: RpcError::new(-32000, "no such session"),
        });
        let session = client.state().session("s1").unwrap();
        assert_eq!(session.items.len(), 1, "the prior transcript came back");
        assert!(matches!(session.items[0], TranscriptItem::User { .. }));
        assert_eq!(session.queue.len(), 1, "the held prompt came back");
        assert!(!session.running, "the session reads idle");
        assert!(changes.contains(&Change::Session { id: "s1".into() }));
        assert!(
            changes
                .iter()
                .any(|change| matches!(change, Change::Failed { .. }))
        );
    }

    #[test]
    fn a_failed_load_removes_its_pending_entry() {
        let mut client = Client::new();
        let (load_id, _) = client.load_session("s1", "", &[], None);
        let failure = Frame::Failure {
            id: RequestId::Number(load_id),
            error: RpcError::new(-32000, "no such session"),
        };
        assert!(!client.handle(failure.clone()).is_empty());
        assert!(
            client.handle(failure).is_empty(),
            "the pending entry is gone"
        );
    }

    #[test]
    fn a_failed_open_does_not_restore_a_session_closed_meanwhile() {
        let mut client = Client::new();
        let (open_id, _) = client.load_session("s1", "", &[], None);
        let close_id = client.close_session("s1");
        client.handle(Frame::Success {
            id: RequestId::Number(close_id),
            result: json!({}),
        });
        client.handle(Frame::Failure {
            id: RequestId::Number(open_id),
            error: RpcError::new(-32000, "no such session"),
        });
        assert!(
            client.state().session("s1").is_none(),
            "the completed close keeps the session gone"
        );
    }

    #[test]
    fn a_failed_open_after_a_close_does_not_restore_the_session() {
        let mut client = Client::new();
        client.load_session("s1", "", &[], None);
        let close_id = client.close_session("s1");
        client.handle(Frame::Success {
            id: RequestId::Number(close_id),
            result: json!({}),
        });
        let (reopen_id, _) = client.load_session("s1", "", &[], None);
        client.handle(Frame::Failure {
            id: RequestId::Number(reopen_id),
            error: RpcError::new(-32000, "no such session"),
        });
        assert!(
            client.state().session("s1").is_none(),
            "a failed reopen leaves the closed session gone"
        );
    }

    #[test]
    fn the_models_are_asked_for_again_when_the_host_says_they_changed() {
        let mut client = Client::new();
        client.handle(Frame::Notification {
            method: "_kage/models/changed".to_owned(),
            params: serde_json::json!({}),
        });
        let asked = client.take_outgoing();
        assert!(
            matches!(&asked[..], [Frame::Request { method, .. }] if method == "_kage/models/list"),
            "{asked:?}"
        );
    }

    #[test]
    fn a_subagent_update_does_not_recreate_a_closed_child() {
        let mut client = Client::new();
        let close_id = client.close_session("child");
        client.handle(Frame::Success {
            id: RequestId::Number(close_id),
            result: json!({}),
        });
        let changes = client.handle(Frame::Notification {
            method: "session/update".into(),
            params: json!({
                "sessionId": "parent",
                "update": {
                    "sessionUpdate": "subagent_update",
                    "subagentSessionId": "child",
                    "state": "running"
                }
            }),
        });
        assert!(changes.is_empty(), "the closed child is not announced");
        assert!(
            client.state().session("child").is_none(),
            "the closed child stays gone"
        );
    }
}
