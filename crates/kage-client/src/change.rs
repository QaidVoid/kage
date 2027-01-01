//! What one incoming frame changed, for hosts redrawing from events.
//!
//! [`Client::handle`](crate::Client::handle) returns the scopes that
//! moved, in the order the frame applied them. A host redraws exactly
//! those and nothing else.

use serde_json::Value;

use crate::frame::{RequestId, RpcError};
use kage_acp_wire::{
    ChangedFiles, ContentBlock, FsResult, ModelProvider, OptionEntry, PastPrompt, RewindWhat,
    SessionUpdate, SessionUsageResponse,
};

/// The scopes and one-shot answers a handled frame produced.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// The `initialize` handshake answered: protocol version, agent
    /// identity and capabilities are known.
    Connection,
    /// A session was created, opened, released, or its metadata,
    /// config options, usage, queue or run state changed.
    Session {
        /// The session that moved.
        id: String,
    },
    /// The kage process that recorded the read-only session `id` let
    /// it go, so loading it again hosts it for this client.
    Released {
        /// The session that was let go.
        id: String,
    },
    /// An older page of session `id`'s transcript landed before its
    /// items, so every index a host keeps for it moved up by `count`.
    Prepended {
        /// The session the page belongs to.
        id: String,
        /// How many items the page added at the front.
        count: usize,
    },
    /// Provisional provider output was removed. Hosts must remap
    /// transcript-indexed state before handling the following transcript change.
    AttemptDiscarded {
        /// The session whose provisional output was removed.
        id: String,
        /// Removed indices in the original transcript, sorted ascending.
        removed: Vec<usize>,
    },
    /// A session's transcript items changed.
    Transcript {
        /// The session whose transcript moved.
        id: String,
    },
    /// A session's permission asks changed: one arrived, was answered
    /// or was withdrawn.
    Permission {
        /// The session whose ask queue moved.
        id: String,
    },
    /// An open ask was withdrawn through `$/cancel_request`: another
    /// client answered it, or the agent took it back. The ask left
    /// this client's queue without a reply of ours and no decision
    /// was recorded. A host closes the card on this and may toast
    /// that the ask was answered elsewhere.
    AnsweredElsewhere {
        /// The session whose ask was withdrawn.
        id: String,
        /// The request id that was withdrawn.
        request_id: RequestId,
    },
    /// A `session/update` the client could not read: its payload did
    /// not parse, or its update kind is one this build does not know.
    /// The state is unchanged; a host may tell the user the agent sent
    /// something this build cannot show, instead of failing silently.
    Unknown {
        /// The session the update named, when the payload carried one.
        session_id: Option<String>,
        /// The wire method the frame arrived on.
        method: String,
    },
    /// Session `id`'s conversation was replaced in place, by an undo or
    /// a rewind from any client: its items were dropped and the replay
    /// that follows rebuilds them, so every index a host keeps for them
    /// names another item now.
    Replaced {
        /// The session whose conversation was replaced.
        id: String,
    },
    /// A session's agent tree changed.
    Agents {
        /// The session whose subagents moved.
        id: String,
    },
    /// The recorded-session directory moved: a `session/list` page
    /// landed.
    Directory,
    /// A `_kage/config/get` answer arrived. The read-only
    /// configuration is delivered here and not kept in state, because
    /// the wire carries it raw.
    Config {
        /// The id of the request answered: a `_kage/config/get`, or the
        /// `_kage/config/set` whose write this snapshot follows.
        request: u64,
        /// The configuration sections as the wire answered.
        config: Value,
    },
    /// A `_kage/fs` answer arrived for a session. The result is
    /// delivered here and not kept in state, because a listing or a
    /// file is a one-shot answer to one picker.
    Fs {
        /// The session the operation ran against.
        session_id: String,
        /// The path that was asked for.
        path: String,
        /// The listing or file read.
        result: FsResult,
    },
    /// A host withdrawal answered. Empty content means the prompt was consumed.
    PromptWithdrawn {
        /// The withdrawal request answered.
        request: u64,
        /// The session whose pending prompt was recalled.
        session_id: String,
        /// The queue the host checked.
        delivery: kage_acp_wire::PromptDelivery,
        /// The original prompt, including its attachments.
        content: Vec<ContentBlock>,
    },
    /// A prompt or steer this client sent never reached the model: the run
    /// was stopped before it read the steer, or the connection was lost on
    /// the way. It is out of the transcript, so the user can send it again.
    /// Of several, the newest comes first.
    PromptReturned {
        /// The session it was sent to.
        session_id: String,
        /// The prompt, including its attachments.
        content: Vec<ContentBlock>,
    },
    /// A `_kage/session/fork` answer arrived: `to` is a new recorded
    /// session copied from `from`, ready to open.
    Forked {
        /// The session that was copied.
        from: String,
        /// The copy.
        to: String,
    },
    /// A `_kage/session/undo` or `_kage/session/rewind` answer arrived:
    /// the dropped prompt and everything after it are gone. The
    /// conversation as it now stands arrives as the session's
    /// replacement updates.
    Undone {
        /// The session that was undone.
        session_id: String,
        /// The dropped prompt, for the editor.
        prompt: Vec<ContentBlock>,
    },
    /// A `_kage/session/rewind` that takes files back was answered.
    Rewound {
        /// The session that was rewound.
        session_id: String,
        /// The entry id the request named the prompt by, if it did.
        at: Option<String>,
        /// What the request said to take back.
        what: RewindWhat,
        /// Whether nothing was rewound yet, because the files in
        /// `changed` changed since and the request said to ask.
        asks: bool,
        /// The files written or removed.
        files: Vec<String>,
        /// The files left alone because they changed since.
        changed: Vec<String>,
        /// Why the files stayed as they were, when the conversation went
        /// back without them.
        error: Option<String>,
    },
    /// A `_kage/session/restore` answer arrived.
    Restored {
        /// The session whose turn was restored.
        session_id: String,
        /// Whether it took back a restore instead.
        redo: bool,
        /// What the request said to do with files that changed since.
        asked: ChangedFiles,
        /// The files written or removed.
        files: Vec<String>,
        /// The files left alone because they changed since. Without any
        /// `files`, nothing was written because of them.
        changed: Vec<String>,
    },
    /// A `_kage/session/history` answer arrived: one older page of the
    /// session's transcript, oldest first.
    HistoryPage {
        /// The request that asked for the page, so an answer the session
        /// no longer wants can be told apart from the current one.
        request: u64,
        /// The session asked about.
        session_id: String,
        /// The page's updates, oldest first.
        updates: Vec<SessionUpdate>,
        /// The cursor of the next older page, `None` at the start of
        /// the session.
        cursor: Option<u64>,
    },
    /// A `_kage/session/prompts` answer arrived.
    Prompts {
        /// The session asked about.
        session_id: String,
        /// Every prompt of the conversation, oldest first.
        prompts: Vec<PastPrompt>,
    },
    /// A `_kage/session/usage` answer arrived.
    Usage {
        /// The session asked about.
        session_id: String,
        /// What the session spent and did.
        report: Box<SessionUsageResponse>,
    },
    /// The recorded sessions changed, through whichever client, so a
    /// client that shows them asks with [`Client::list_newest_sessions`].
    /// Deleted ones are out of the directory already.
    ///
    /// [`Client::list_newest_sessions`]: crate::Client::list_newest_sessions
    SessionsChanged,
    /// The user's config or marks changed, through whichever client, so a
    /// client that shows them asks for them again.
    ConfigChanged,
    /// A `_kage/session/delete` answer arrived: the recorded session is
    /// gone.
    Deleted {
        /// The deleted session.
        session_id: String,
    },
    /// A `_kage/session/export` answer arrived. The Markdown is
    /// delivered here and not kept in state.
    Exported {
        /// The session that was rendered.
        session_id: String,
        /// The transcript as Markdown.
        markdown: String,
    },
    /// Produced media read from the full session recording, delivered once
    /// without retaining its bytes in client state.
    MediaRead {
        /// The id of the request answered.
        request: u64,
        /// The session whose output was read.
        session: String,
        /// The media's MIME type.
        mime: String,
        /// The media's bytes encoded as standard base64, or empty for metadata only.
        data: String,
        /// The sha256 of the decoded bytes, lowercase hex.
        sha256: String,
    },
    /// A `_kage/models/list` answer arrived: every model the engine can
    /// run now, by provider.
    Models {
        /// The providers with their models.
        providers: Vec<ModelProvider>,
    },
    /// The host read its configuration again, so an earlier answer about
    /// it may be out of date. The models are already asked for again.
    Reloaded,
    /// A `_kage/options` answer arrived: every engine option a client
    /// can change, with its value in effect.
    Options {
        /// The list or the write this answers.
        request: u64,
        /// The options, in the engine's order.
        options: Vec<OptionEntry>,
    },
    /// A `_kage/config/test` answer arrived: whether the provider's
    /// model list answered, and what it listed.
    Tested {
        /// The id of the test request, so a form matches its answer.
        request: u64,
        /// What the engine found.
        result: kage_acp_wire::ConfigTestResult,
    },
    /// A `_kage/providers/directory` answer arrived.
    ProviderDirectory {
        /// The id of the request, so a picker matches its answer.
        request: u64,
        /// The providers the directory lists.
        providers: Vec<kage_acp_wire::DirectoryProvider>,
    },
    /// A `_kage/folders` answer arrived.
    Folders {
        /// The id of the request, so a browser matches its answer.
        request: u64,
        /// The folder listed and the folders inside it.
        result: kage_acp_wire::FoldersResult,
    },
    /// A `_kage/trust` answer arrived.
    Trust {
        /// The id of the request, which names the project.
        request: u64,
        /// What the project still asks to be trusted with, if anything.
        asks: Option<kage_acp_wire::ProjectAsks>,
    },
    /// A `_kage/themes` answer arrived: the user themes on the engine's
    /// machine.
    Themes {
        /// The themes, sorted by name.
        themes: Vec<kage_acp_wire::UserTheme>,
    },
    /// A `_kage/marks/set` answer arrived.
    Marks {
        /// The id of the request answered.
        request: u64,
        /// Every mark after the change.
        marks: kage_acp_wire::Marks,
    },
    /// A plugin was installed or removed.
    Plugins {
        /// The id of the request answered.
        request: u64,
    },
    /// A `_kage/registry/search` answer arrived.
    Registry {
        /// The id of the request answered.
        request: u64,
        /// The registry and its matching packages.
        result: kage_acp_wire::RegistrySearchResult,
    },
    /// A `_kage/registry/install` answer arrived: a package was installed.
    RegistryInstalled {
        /// The id of the request answered.
        request: u64,
        /// What was installed and what it may ask for.
        result: kage_acp_wire::RegistryInstallResult,
    },
    /// A `_kage/auth/set` answer arrived: the provider's key was saved
    /// or removed.
    KeySaved {
        /// The provider the key is for.
        provider: String,
    },
    /// A request the client sent was answered with an error. The
    /// client keeps no error log; a host surfaces this where it fits.
    Failed {
        /// The id of the request that failed.
        request: u64,
        /// The error the agent answered with.
        error: RpcError,
    },
    /// The plugin UI of the attached project changed: a
    /// `_kage/ui/attach` snapshot or a `_kage/ui/update` landed.
    Ui,
    /// Packages of the attached project told the user something, or
    /// failed.
    UiNotices {
        /// The messages, oldest first.
        notices: Vec<kage_acp_wire::UiNotice>,
    },
    /// A `_kage/ui/complete` answer arrived.
    UiCompletions {
        /// The id of the request answered.
        request: u64,
        /// What packages offer, best first.
        items: Vec<kage_acp_wire::UiCompletion>,
    },
    /// A `_kage/ui/command` answer arrived. The
    /// output is delivered here and not kept in state, because a
    /// client shows it where the command was started.
    UiOutput {
        /// The project whose plugins ran it.
        cwd: String,
        /// What the command or mapping returned.
        output: kage_acp_wire::UiOutput,
    },
    /// A `_kage/ui/dialog` arrived: a plugin asked this connection to
    /// show it, or one was answered and the queue moved. The open
    /// dialogs live in [`State::dialogs`](crate::State::dialogs).
    Dialog,
}

impl Change {
    /// The session this change is about, when it is about one.
    #[must_use]
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::Session { id }
            | Self::Transcript { id }
            | Self::AttemptDiscarded { id, .. }
            | Self::Permission { id }
            | Self::AnsweredElsewhere { id, .. }
            | Self::Agents { id }
            | Self::Released { id }
            | Self::Replaced { id }
            | Self::Prepended { id, .. } => Some(id),
            Self::Unknown { session_id, .. } => session_id.as_deref(),
            Self::Fs { session_id, .. }
            | Self::Exported { session_id, .. }
            | Self::PromptWithdrawn { session_id, .. }
            | Self::PromptReturned { session_id, .. }
            | Self::Undone { session_id, .. }
            | Self::Restored { session_id, .. }
            | Self::Rewound { session_id, .. }
            | Self::Prompts { session_id, .. }
            | Self::Usage { session_id, .. }
            | Self::HistoryPage { session_id, .. }
            | Self::Deleted { session_id } => Some(session_id),
            Self::Forked { from, .. } => Some(from),
            Self::MediaRead { session, .. } => Some(session),
            Self::Connection
            | Self::UiNotices { .. }
            | Self::UiCompletions { .. }
            | Self::Directory
            | Self::Config { .. }
            | Self::Models { .. }
            | Self::Reloaded
            | Self::Options { .. }
            | Self::Tested { .. }
            | Self::ProviderDirectory { .. }
            | Self::Folders { .. }
            | Self::Trust { .. }
            | Self::Themes { .. }
            | Self::Marks { .. }
            | Self::Plugins { .. }
            | Self::Registry { .. }
            | Self::RegistryInstalled { .. }
            | Self::KeySaved { .. }
            | Self::Failed { .. }
            | Self::Ui
            | Self::UiOutput { .. }
            | Self::Dialog
            | Self::SessionsChanged
            | Self::ConfigChanged => None,
        }
    }
}
