//! The store: the shell's handle on the [`kage_client::Client`].
//!
//! The store owns the client, mirrors transport events into it, runs
//! the initialize gate, and drives the boot flow: handshake first,
//! then one session, then the replay prompt when playing the
//! recording. Commands it cannot carry out itself come back to the
//! shell, which owns the transport. Views read the store and call its
//! command methods; they never see frames.
//!
//! The shell drains the store once per frame, so every take-style
//! accessor ([`Store::take_commands`], [`Store::take_outgoing`],
//! [`Store::take_notes`]) drains without a notify and without
//! re-queuing: a mutation that queues frames leaves them on the client
//! until the next drain, which the shell performs on every frame.

use kage_client::wire::{
    ChangedFiles, ContentBlock, FsEntry, FsListResult, FsOp, FsReadResult, NoticeTone, PastPrompt,
    PermissionOption, PermissionOptionKind, PromptDelivery, PromptRef, RewindWhat,
    SessionConfigOption, SessionConfigSelectOption, UiCommand, UiCompletion,
};
use kage_client::{
    Change, Client, Draft, Frame, PermissionAsk, PromptOutcome, RequestId, Session, SteerError,
    TranscriptItem,
};
use kage_core::keymap::Key;
use kage_core::permissions::PermissionMode;
use kage_core::user_text::{self, UserText};

use crate::gate::{self, Report};
use crate::modes::{PLAN_MODE, active_mode, next_mode_value};
use crate::package_dialog::PackageDialog;
use crate::prefs::{HostPrefs, Prefs, PrefsChange};
use crate::project_trust::{ProjectTrust, TrustAsk};
use crate::put_back::{MadeEdit, PutBack};
use crate::shortcuts::Shortcuts;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use crate::timing::{SessionTimes, Timings};
use crate::transport::{Link, State};

/// What the settings wait for. [`Store::refuse`] tells each what went wrong.
#[derive(Debug)]
enum Wait {
    /// A step of what a form saves.
    Form {
        /// The id the form follows it under.
        form: u64,
        /// The provider whose key is saved after this step, and its key, or
        /// none to remove it.
        key: Option<(String, Option<String>)>,
    },
    /// A change of one setting in the user config.
    Setting,
    /// A change of one engine option.
    EngineOption,
    /// A new key binding.
    Shortcut,
    /// Something whose failure is a note that starts like this.
    Noted(&'static str),
    /// The configuration snapshot.
    Config,
    /// The engine options.
    EngineOptions,
    /// A test of a provider, an MCP server or an agent.
    Test,
    /// A provider directory.
    Directory,
    /// A folder listing.
    Folders,
    /// What the project in `cwd` asks to be trusted with, after trusting
    /// it when `approved`.
    Trust { cwd: String, approved: bool },
    /// The plugin registry.
    Registry,
    /// An install from the plugin registry.
    Install,
}

/// The most transcript items opening a session replays. Older items
/// arrive in pages of [`HISTORY_PAGE`] as the view nears the top, so a
/// long session opens at once and holds only what was scrolled through.
const HISTORY_WINDOW: u32 = 256;

/// The transcript items one older page brings.
const HISTORY_PAGE: u32 = 256;

/// A session whose older pages load one after the other.
#[derive(Debug)]
struct Whole {
    /// The session.
    id: String,
    /// The page on its way, unless someone else asked for it.
    request: Option<u64>,
}

/// How many failed asks for a session's latest window the store makes
/// before it says so and waits for the user to come back to the session.
const RELOAD_TRIES: u8 = 2;

/// The name of a session with neither a title nor a prompt to name it by.
const UNTITLED: &str = "untitled session";

/// The modes of a session besides its permissions, and whether each is on.
/// `None` for one the session does not have.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modes {
    /// Whether a goal is set.
    pub goal: Option<bool>,
    /// Whether plan mode is on.
    pub plan: Option<bool>,
    /// Whether swarm mode is on.
    pub swarm: Option<bool>,
}

/// What the user hears once a project is trusted.
const TRUSTED: &str = "Project trusted. New sessions here use all its settings.";

/// The `thinking` option's value that leaves the level to kage.
const AUTO_THINKING: &str = "default";

/// A directory read's answer: the providers it lists, or why it failed.
pub type DirectoryRead = Result<Vec<kage_client::wire::DirectoryProvider>, String>;

/// The folders one folder holds, as the engine listed them, or why it
/// could not.
pub type FoldersRead = Result<kage_client::wire::FoldersResult, String>;

/// A plugin registry read's answer: the registry's packages, or why it
/// could not be read.
pub type RegistryRead = Result<kage_client::wire::RegistrySearchResult, String>;

/// A registry install's answer: what was installed, or why not.
pub type RegistryInstall = Result<kage_client::wire::RegistryInstallResult, kage_client::RpcError>;

/// The package UI the store last attached to.
#[derive(Debug, PartialEq, Eq)]
struct Attachment {
    /// The attach request, whose id its snapshot carries.
    request: u64,
    /// The project whose packages it shows.
    cwd: String,
    /// The session whose packages it shows, or `None` for the project's
    /// latest ones.
    session: Option<String>,
}

/// What packages offer to follow the draft.
#[derive(Debug, Default)]
struct Completion {
    /// The request under way, and the draft it asks about.
    asked: Option<(u64, String)>,
    /// The latest draft typed since, asked about next.
    waiting: Option<String>,
    /// The draft last answered, and the offers for it.
    answered: Option<(String, Vec<UiCompletion>)>,
}

/// What the store asks the shell to carry out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Run the handshake: `initialize`, and `session/load` for every
    /// session already open when the link came back.
    Handshake {
        /// True when this is a reconnect, so open sessions replay.
        replay_sessions: bool,
    },
    /// Open the first session of a fresh connection.
    NewSession,
    /// Send the prompt the recording expects, once its session is
    /// open.
    ReplayPrompt,
}

/// The longest message that shows only for a moment. A longer one stays in
/// the conversation, so nobody has to read against the clock.
const SHORT_NOTE: usize = 100;

/// A message for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// Severity.
    pub tone: NoticeTone,
    /// The message.
    pub text: String,
    /// Whether the message stays in the conversation instead of showing
    /// for a moment.
    pub stays: bool,
    /// The archived session a click on the message restores.
    pub undo_archive: Option<String>,
}

impl Note {
    fn new(tone: NoticeTone, text: String) -> Self {
        Self {
            tone,
            stays: tone == NoticeTone::Error || text.chars().count() > SHORT_NOTE,
            text,
            undo_archive: None,
        }
    }
}

/// The tool whose open ask is the plan mode review.
pub(crate) const EXIT_PLAN_TOOL: &str = "exit_plan";

/// The open plan review of a session: the exit plan ask and the
/// options it offers for each answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlanReviewState {
    /// The id the decision answers.
    pub request_id: RequestId,
    /// The `exit_plan` call under review.
    pub call_id: String,
    /// The offered approve option, when the ask offers one.
    pub approve: Option<String>,
    /// The offered revise option, when the ask offers one.
    pub revise: Option<String>,
    /// The offered reject option, when the ask offers one.
    pub reject: Option<String>,
}

/// The Markdown file to offer for a conversation called `title`: its
/// letters and digits, with a dash for everything between them.
fn file_name(title: &str) -> String {
    let words = title.split(|c: char| !c.is_alphanumeric());
    let words: Vec<String> = words
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect();
    let stem: String = words.join("-").chars().take(60).collect();
    let stem = stem.trim_end_matches('-');
    if stem.is_empty() {
        "conversation.md".to_owned()
    } else {
        format!("{stem}.md")
    }
}

/// The first offered option whose id or name is `name`, case
/// insensitively. A review ask carries two reject-kind options, so
/// the kind alone cannot tell revise from reject; the option ids the
/// agent reads decisions from can.
fn option_named(options: &[PermissionOption], name: &str) -> Option<String> {
    options
        .iter()
        .find(|option| {
            option.option_id.eq_ignore_ascii_case(name) || option.name.eq_ignore_ascii_case(name)
        })
        .map(|option| option.option_id.clone())
}

/// The first few of `files`, and how many more there are.
fn listed(files: &[String]) -> String {
    const SHOWN: usize = 5;
    let shown = files[..files.len().min(SHOWN)].join(", ");
    match files.len().saturating_sub(SHOWN) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

/// What `command` did: the `files` it wrote and the `changed` ones it
/// left.
fn put_back(command: &str, files: &[String], changed: &[String]) -> String {
    let written = if files.is_empty() {
        "nothing".to_owned()
    } else {
        listed(files)
    };
    let mut text = format!("{command} put back {written}");
    if !changed.is_empty() {
        text = format!("{text}, and left {} alone", listed(changed));
    }
    text
}

/// An earlier prompt being edited.
#[derive(Debug)]
struct PromptEdit {
    /// The prompt as the transcript showed it when the edit began.
    before: PromptRef,
    /// The request whose answer names its entry.
    lookup: u64,
    /// Its entry, which stays the same whatever else is sent.
    at: Option<String>,
    /// What the composer held before, for when the edit is over.
    draft: Draft,
}

/// A prompt on its way to take the place of an earlier one.
#[derive(Debug)]
struct Resend {
    /// The rewind that makes room for it.
    request: u64,
    session: String,
    prompt: Draft,
    /// The edit it ends, without the draft, which the composer shows again.
    edit: PromptEdit,
}

/// Where `named` is among the `prompts` of a session.
fn find_prompt(prompts: &[PastPrompt], named: &PromptRef) -> Option<usize> {
    let is_named = |prompt: &PastPrompt| {
        let text = prompt.prompt.iter().find_map(ContentBlock::as_text);
        text == named.text.as_deref()
            || text.is_some_and(|text| {
                let parts = user_text::split(text);
                let Some(UserText::Typed(words)) = parts.first() else {
                    return false;
                };
                named.text.as_ref() == Some(words)
            })
    };
    let later = usize::try_from(named.later.unwrap_or(0)).unwrap_or(usize::MAX);
    (0..prompts.len())
        .rev()
        .filter(|at| is_named(&prompts[*at]))
        .nth(later)
}

/// What the rewind dialog asks about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindAsk {
    session: String,
    before: PromptRef,
    /// The files the turns from the prompt on changed that the host can
    /// put back.
    pub files: Vec<String>,
    /// What the user chose to take back.
    pub what: RewindWhat,
    /// The files that changed since, which stopped that rewind.
    pub changed: Vec<String>,
}

/// The open plan review of a session, when one is pending.
#[must_use]
pub(crate) fn plan_review(session: &Session) -> Option<PlanReviewState> {
    let ask = session
        .permissions
        .iter()
        .find(|ask| ask.tool_call.title.as_deref() == Some(EXIT_PLAN_TOOL))?;
    let approve = match ask.option_of(PermissionOptionKind::AllowOnce) {
        Some(id) => Some(id.to_owned()),
        None => option_named(&ask.options, "approve"),
    };
    Some(PlanReviewState {
        request_id: ask.request_id.clone(),
        call_id: ask.tool_call.tool_call_id.clone(),
        approve,
        revise: option_named(&ask.options, "revise"),
        reject: option_named(&ask.options, "reject"),
    })
}

/// An answer to a plan review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanChoice {
    /// Build with the plan.
    Approve,
    /// Rework the plan with the given text.
    Revise,
    /// Drop the plan and leave plan mode.
    Reject,
}

/// A session the user asked for that did not open yet.
#[derive(Debug, Default)]
struct Opening {
    /// The id of its `session/new` request.
    request: u64,
    /// The model and thinking level on screen when it was asked for, which
    /// it opens with.
    shown: Vec<(String, String)>,
    /// What was chosen on the welcome pane for it until the user left.
    held: Held,
    /// Whether an external agent runs it.
    external: bool,
    /// The prompt that goes out once it is open.
    prompt: Option<Draft>,
}

impl Opening {
    fn new(request: u64, prompt: Option<Draft>) -> Self {
        Self {
            request,
            prompt,
            ..Self::default()
        }
    }
}

/// What the welcome pane holds for the session its prompt opens.
#[derive(Debug, Default)]
struct Held {
    /// The options that were chosen.
    options: Vec<(String, String)>,
    /// Plan mode. It is held apart from the permission mode, which plan
    /// mode returns to.
    plan: bool,
}

impl Held {
    /// The permission mode that was chosen.
    fn mode(&self) -> Option<String> {
        let (_, value) = self.options.iter().find(|(option, _)| option == "mode")?;
        Some(value.clone())
    }
}

/// The client state plus everything the shell and views read around
/// it.
#[derive(Debug)]
pub struct Store {
    client: Client,
    /// Where the connection stands, as the transport last reported.
    connect: State,
    /// What the last initialize answer fell short of.
    gate: Report,
    /// Whether the user dismissed the gate banner for this answer.
    gate_dismissed: bool,
    /// Whether a Connected was seen before, so the next one is a
    /// reconnect.
    had_link: bool,
    /// Whether the boot flow already opened its first session.
    booted: bool,
    /// Whether the connection plays the recording, which wants the
    /// scripted prompt.
    replay: bool,
    /// Whether the scripted prompt already went out.
    prompted: bool,
    /// The directory sessions open in.
    cwd: String,
    /// The project the user picked for the next new session, over
    /// [`Store::cwd`].
    project: Option<String>,
    /// The folders picked as projects since the start, the latest first.
    picks: Vec<String>,
    /// What this client timed itself as frames arrived.
    timings: Timings,
    /// What the transport connects to.
    link: Link,
    /// The session the transcript view follows. `None` is the welcome
    /// state, where the next prompt opens the session it rides on.
    active: Option<String>,
    /// The session the user asked for and waits to see, until it opens.
    /// Only that one becomes active; a session that opens on its own
    /// leaves the welcome pane where it is.
    opening: Option<Opening>,
    /// The sessions the user asked for but left before they opened. They
    /// open in the background.
    left: Vec<Opening>,
    /// A welcome prompt whose session failed to open, for the composer
    /// to take back.
    returned_prompt: Option<Draft>,
    /// An edited prompt the host did not take, for the composer to show
    /// again.
    refused_prompt: Option<Draft>,
    /// The session whose draft the composer shows, `None` for the welcome
    /// pane.
    drafted: Option<String>,
    /// The unsent prompt of the welcome pane while a session is open.
    welcome_draft: Draft,
    /// The session that last opened from the welcome pane. What was typed
    /// while it opened belongs to it.
    opened: Option<String>,
    /// What was chosen on the welcome pane for the session its prompt opens.
    held: Held,
    /// Whether Bypass Permissions was in use, which adds it to the cycle.
    bypass_used: bool,
    /// The main session the welcome template last came from, whose
    /// commands the welcome slash menu offers.
    template_session: Option<String>,
    /// Sessions whose transcript moved while another one showed.
    unread: std::collections::HashSet<String>,
    /// The first-prompt name of each untitled session whose transcript
    /// was let go, which the name was read from.
    prompt_names: HashMap<String, String>,
    /// The client's own preferences.
    prefs: Prefs,
    /// Bumped on every preferences change, so the shell stores each
    /// change once.
    prefs_rev: u64,
    /// The preferences the host keeps, once it said so on this
    /// connection.
    host_prefs: Option<HostPrefs>,
    /// The preference changes sent and not answered yet, by request id.
    prefs_sent: BTreeMap<u64, PrefsChange>,
    /// What the host confirmed of the changes sent together. It counts
    /// once the last of them is answered, because an answer made before
    /// another change may arrive after it.
    prefs_saved: PrefsChange,
    /// Whether the changes in flight share this client's own preferences.
    sharing: bool,
    /// Whether the user is to say what becomes of this client's own
    /// preferences.
    share_asked: Option<bool>,
    /// Per session, the permission mode under plan mode. The wire shows
    /// only `plan` while plan mode is on; the engine keeps the
    /// permission mode underneath, and leaving plan mode restores it.
    permissions: HashMap<String, String>,
    /// The last `_kage/fs` listing answer, held with the session it
    /// ran against for the picker that asked. A later answer replaces
    /// it.
    fs_listing: Option<(String, FsListResult)>,
    /// How many answers changed the listing or the preview.
    fs_rev: u64,
    /// The `_kage/fs` read in flight: its request id with the session
    /// and path it asked, until it answers or fails. One at a time, so
    /// an answer cannot land under another read's path.
    fs_reading: Option<(u64, String, String)>,
    /// The last file read: the session, the path and the answer.
    fs_preview: Option<(String, String, FsReadResult)>,
    /// The `session/load` requests this store issued, by request id,
    /// with the session they loaded and whether a retry was spent. A
    /// failed load is retried once, then reported.
    loads: HashMap<u64, (String, bool)>,
    /// The `_kage/session/history` requests bringing back the latest
    /// window of a session that let go of its transcript, by request id.
    reloads: HashMap<u64, String>,
    /// How many times in a row bringing back a session's window failed.
    /// The store stops asking after [`RELOAD_TRIES`] until the user
    /// comes back to the session.
    reload_failures: HashMap<String, u8>,
    /// How many times the active session's items were replaced in place,
    /// by a window brought back, a load or an undo or rewind from any
    /// client, so a view keyed by item index starts over as it does for
    /// another session.
    transcript_epoch: u64,
    /// The last `_kage/config/get` answer, raw as the wire carried it.
    config: Option<serde_json::Value>,
    /// The last `_kage/options` answer: the engine options in effect.
    engine_options: Option<Vec<kage_client::wire::OptionEntry>>,
    /// The file name and text of an exported conversation to save.
    exported: Option<(String, String)>,
    /// Moves when a change was refused, so the control that made it shows
    /// the value in effect again.
    options_rev: u64,
    /// Whether [`Store::ask_at_boot`] asked on this connection.
    boot_asked: bool,
    /// Why the last options ask failed, until a fresh answer arrives.
    options_error: Option<String>,
    /// Why the last configuration snapshot could not be read.
    config_error: Option<String>,
    /// The models the engine can run, from `_kage/models/list`.
    models: Option<Vec<kage_client::wire::ModelProvider>>,
    /// What the settings wait for, by request id. See [`Store::wait`].
    waiting: BTreeMap<u64, Wait>,
    /// Whether the engine took each answered write of a form, by request id.
    writes: HashMap<u64, Result<(), String>>,
    /// The writes on their way whose form does not follow them any more.
    left_writes: HashSet<u64>,
    /// The write of the mode new sessions start in, until the engine sent
    /// what a new session starts with after it.
    mode_write: Option<u64>,
    /// The keys as the host last sent them.
    shortcuts: Shortcuts,
    /// Moves when [`Store::shortcuts`] is worth reading again.
    shortcuts_rev: u64,
    /// The results of provider, MCP and agent tests by request id, a failed
    /// one when the engine refused.
    tests: HashMap<u64, kage_client::wire::ConfigTestResult>,
    /// The answers to directory reads by request id.
    directories: HashMap<u64, DirectoryRead>,
    /// The answers to folder listings by request id.
    folders: HashMap<u64, FoldersRead>,
    /// What the project in view asks to be trusted with.
    trust: ProjectTrust,
    /// The answers to plugin registry reads by request id.
    registry_reads: HashMap<u64, RegistryRead>,
    /// The answers to registry installs by request id.
    registry_installs: HashMap<u64, RegistryInstall>,
    /// The user themes on the engine's machine, once listed.
    themes: Vec<kage_client::wire::UserTheme>,
    /// Sources of the forks waiting for their copy.
    forking: HashSet<String>,
    /// Copies waiting to open, with their source, by copy.
    forked: HashMap<String, String>,
    /// The package UI in use, once the link is initialized.
    attachment: Option<Attachment>,
    /// What to say when a request the user made fails, by request id. A
    /// request that shows its own failure, such as the one of a form, is
    /// not in here.
    asked: HashMap<u64, &'static str>,
    /// The commands of the attached packages that still run. Only they
    /// open dialogs, so one that arrives without any comes from a session
    /// or project the user left.
    package_runs: HashSet<u64>,
    /// What the attached packages offer to follow the draft.
    completion: Completion,
    /// The earlier prompt being edited in a session, which the next one
    /// sent there replaces, by session id.
    edits: HashMap<String, PromptEdit>,
    /// The prompt that goes out once the conversation went back to before
    /// the one it replaces.
    resending: Option<Resend>,
    /// The rewind the user is asked about.
    rewind: Option<RewindAsk>,
    /// Whether [`Self::rewind`] has a question the shell has not shown.
    rewind_asks: bool,
    /// How many times the host said something new about [`Self::rewind`].
    rewind_rev: u64,
    /// The sessions to delete once they are closed, by the request that
    /// closes them.
    closing: HashMap<u64, String>,
    /// The sessions being deleted, by request id.
    deleting: HashMap<u64, String>,
    /// The session whose whole transcript is being loaded.
    whole: Option<Whole>,
    /// The edits whose files a restore put back.
    put_back: PutBack,
    /// The last rewind of files that was asked for, and the edits of the
    /// turns it takes back.
    rewinding: Option<(u64, Vec<MadeEdit>)>,
    /// What package commands inserted, for the composer to take.
    inserted: String,
    /// Messages for the user the shell has not shown yet.
    notes: Vec<Note>,
    /// Messages waiting to join the conversation of the session they name.
    kept_notes: Vec<(String, Note)>,
    /// Commands waiting for the shell.
    commands: Vec<Command>,
}

impl Store {
    /// A store with no client, no link and no sessions, for a slot the
    /// frame hands out and takes back. It answers nothing and sends
    /// nothing, so it is never left in place for a whole frame.
    #[must_use]
    pub fn empty() -> Self {
        Self::new(String::new(), false).with_link(Link::serve(""))
    }

    /// A store for a connection that opens sessions in `cwd`; `replay`
    /// selects the scripted prompt of the recording.
    #[must_use]
    pub fn new(cwd: impl Into<String>, replay: bool) -> Self {
        Self {
            client: Client::new(),
            connect: State::Connecting,
            gate: Report::default(),
            gate_dismissed: false,
            had_link: false,
            booted: false,
            replay,
            prompted: false,
            cwd: cwd.into(),
            project: None,
            picks: Vec::new(),
            timings: Timings::default(),
            link: Link::serve(""),
            active: None,
            opening: None,
            left: Vec::new(),
            returned_prompt: None,
            refused_prompt: None,
            drafted: None,
            welcome_draft: Draft::default(),
            opened: None,
            held: Held::default(),
            bypass_used: false,
            template_session: None,
            permissions: HashMap::new(),
            prefs: Prefs::default(),
            prefs_rev: 0,
            host_prefs: None,
            prefs_sent: BTreeMap::new(),
            prefs_saved: PrefsChange::default(),
            sharing: false,
            share_asked: None,
            unread: std::collections::HashSet::new(),
            prompt_names: HashMap::new(),
            fs_listing: None,
            fs_rev: 0,
            fs_reading: None,
            fs_preview: None,
            loads: HashMap::new(),
            reloads: HashMap::new(),
            reload_failures: HashMap::new(),
            transcript_epoch: 0,
            config: None,
            engine_options: None,
            exported: None,
            options_rev: 0,
            boot_asked: false,
            options_error: None,
            config_error: None,
            waiting: BTreeMap::new(),
            writes: HashMap::new(),
            left_writes: HashSet::new(),
            mode_write: None,
            shortcuts: Shortcuts::default(),
            shortcuts_rev: 0,
            tests: HashMap::new(),
            directories: HashMap::new(),
            folders: HashMap::new(),
            trust: ProjectTrust::default(),
            registry_reads: HashMap::new(),
            registry_installs: HashMap::new(),
            themes: Vec::new(),
            models: None,
            forking: HashSet::new(),
            forked: HashMap::new(),
            attachment: None,
            asked: HashMap::new(),
            package_runs: HashSet::new(),
            completion: Completion::default(),
            edits: HashMap::new(),
            resending: None,
            rewind: None,
            rewind_asks: false,
            rewind_rev: 0,
            closing: HashMap::new(),
            deleting: HashMap::new(),
            whole: None,
            put_back: PutBack::default(),
            rewinding: None,
            inserted: String::new(),
            notes: Vec::new(),
            kept_notes: Vec::new(),
            commands: Vec::new(),
        }
    }

    /// Names what the transport connects to.
    #[must_use]
    pub fn with_link(mut self, link: Link) -> Self {
        self.link = link;
        self
    }

    /// Follows the transport's link, which changes when the engine does.
    pub fn set_link(&mut self, link: Link) {
        self.link = link;
    }

    /// What the transport connects to.
    #[must_use]
    pub fn link(&self) -> &Link {
        &self.link
    }

    /// The directory a new session opens in: the project the user
    /// picked, else the shell's own. A browser has none, so it takes the
    /// engine's, or the one of the newest session when the engine runs
    /// for every project.
    #[must_use]
    pub fn session_dir(&self) -> Option<&str> {
        if let Some(project) = &self.project {
            return Some(project);
        }
        if !self.cwd.is_empty() {
            return Some(&self.cwd);
        }
        let newest = || {
            let listed = self.state().directory.iter();
            listed
                .filter(|info| !info.cwd.is_empty())
                .max_by(|a, b| a.updated_at.cmp(&b.updated_at))
                .map(|info| info.cwd.as_str())
        };
        self.state().agent_cwd.as_deref().or_else(newest)
    }

    /// What session `id` and every agent under it have spent, as far
    /// as this client heard: each agent's reported usage, or its
    /// session's own usage updates, adds to the session's. One entry
    /// per currency heard; a tree that mixes currencies has several.
    #[must_use]
    pub fn tree_costs(&self, id: &str) -> Vec<kage_client::wire::Cost> {
        let mut totals: Vec<kage_client::wire::Cost> = Vec::new();
        for (cost, _) in self.tree_usage(id) {
            let Some(cost) = cost else {
                continue;
            };
            match totals.iter_mut().find(|sum| sum.currency == cost.currency) {
                Some(sum) => sum.amount += cost.amount,
                None => totals.push(cost),
            }
        }
        totals
    }

    /// The least complete pricing quality in the session's agent tree.
    /// Reported agent usage takes precedence over its session updates,
    /// including when an unpriced session has no monetary amount.
    #[must_use]
    pub fn tree_cost_status(&self, id: &str) -> kage_client::wire::CostStatus {
        self.tree_usage(id).fold(
            kage_client::wire::CostStatus::default(),
            |status, (_, next)| status.merge(next),
        )
    }

    fn tree_usage<'a>(
        &'a self,
        id: &'a str,
    ) -> impl Iterator<
        Item = (
            Option<kage_client::wire::Cost>,
            kage_client::wire::CostStatus,
        ),
    > + 'a {
        let state = self.state();
        state
            .sessions
            .iter()
            .filter_map(move |(session_id, session)| {
                if session_id != id {
                    let mut parent = session.parent.as_deref();
                    while let Some(at) = parent {
                        if at == id {
                            break;
                        }
                        parent = state.session(at).and_then(|s| s.parent.as_deref());
                    }
                    parent?;
                }
                let reported = session.parent.as_deref().and_then(|parent| {
                    state
                        .session(parent)?
                        .agents
                        .get(session_id)?
                        .usage
                        .as_ref()
                });
                Some(match reported {
                    Some(usage) => (
                        Some(kage_client::wire::Cost {
                            amount: usage.cost,
                            currency: "USD".to_owned(),
                        }),
                        usage.cost_status,
                    ),
                    None => (session.usage.cost.clone(), session.usage.cost_status()),
                })
            })
    }

    /// What session `id` and every agent under it have spent, when it
    /// is all one currency. `None` while nothing is priced or the
    /// tree mixes currencies; [`Store::tree_costs`] has the
    /// per-currency truth.
    #[must_use]
    pub fn tree_cost(&self, id: &str) -> Option<kage_client::wire::Cost> {
        match self.tree_costs(id).as_slice() {
            [one] => Some(one.clone()),
            _ => None,
        }
    }

    /// Picks the directory the next new session opens in; `None` goes
    /// back to the default.
    pub fn set_project(&mut self, dir: Option<String>) {
        self.project = dir.filter(|dir| !dir.trim().is_empty());
        if let Some(dir) = &self.project {
            self.picks.retain(|pick| pick != dir);
            self.picks.insert(0, dir.clone());
        }
    }

    /// The projects to choose from: the directory the next session opens
    /// in, the ones picked since the start, and every directory a recorded
    /// or open session works in, most recently used first.
    #[must_use]
    pub fn projects(&self) -> Vec<String> {
        let state = self.state();
        let mut seen: Vec<(String, Option<String>)> = Vec::new();
        let dirs =
            state
                .directory
                .iter()
                .map(|info| (info.cwd.clone(), info.updated_at.clone()))
                .chain(state.sessions.values().filter_map(|session| {
                    Some((session.cwd.clone()?, session.updated_at.clone()))
                }));
        for (dir, at) in dirs.filter(|(dir, _)| !dir.is_empty() && dir != ".") {
            match seen.iter_mut().find(|(known, _)| *known == dir) {
                Some((_, latest)) => {
                    if at > *latest {
                        *latest = at;
                    }
                }
                None => seen.push((dir, at)),
            }
        }
        seen.sort_by(|a, b| b.1.cmp(&a.1));
        let mut projects: Vec<String> = Vec::new();
        for dir in self
            .session_dir()
            .into_iter()
            .chain(self.picks.iter().map(String::as_str))
            .chain(seen.iter().map(|(dir, _)| dir.as_str()))
        {
            if !projects.iter().any(|known| known == dir) {
                projects.push(dir.to_owned());
            }
        }
        projects
    }

    /// When the last run of session `id` ended, in seconds since the Unix
    /// epoch, once this client saw one.
    #[must_use]
    pub fn last_run_end(&self, id: &str) -> Option<i64> {
        self.timings.last_end(id)
    }

    /// What this client timed of session `id` as its frames arrived.
    #[must_use]
    pub fn timings(&self, id: &str) -> Option<&SessionTimes> {
        self.timings.session(id)
    }

    /// The client state as the frames left it.
    #[must_use]
    pub fn state(&self) -> &kage_client::State {
        self.client.state()
    }

    /// Where the connection stands.
    #[must_use]
    pub fn connect(&self) -> &State {
        &self.connect
    }

    /// Whether a live link has booted: connected and initialized, not
    /// playing a recording.
    #[must_use]
    pub fn live(&self) -> bool {
        self.booted && !self.replay
    }

    /// What the last initialize answer fell short of.
    #[must_use]
    pub fn gate(&self) -> &Report {
        &self.gate
    }

    /// Whether the banner for the current gate report was dismissed.
    #[must_use]
    pub fn gate_dismissed(&self) -> bool {
        self.gate_dismissed
    }

    /// The session the transcript follows.
    #[must_use]
    pub fn active_session(&self) -> Option<&Session> {
        let id = self.active.as_deref()?;
        self.state().session(id)
    }

    /// The open asks of the active session and the subagents under it,
    /// oldest session first. Asks of other sessions wait for the user
    /// to open those.
    #[must_use]
    pub fn active_asks(&self) -> Vec<(&str, &PermissionAsk)> {
        let active = self.active.as_deref();
        active.map_or_else(Vec::new, |id| self.asks_under(id))
    }

    /// The open asks of the session `root` and the subagents under it,
    /// oldest session first.
    #[must_use]
    pub fn asks_under(&self, root: &str) -> Vec<(&str, &PermissionAsk)> {
        let state = self.state();
        state
            .open_asks()
            .into_iter()
            .filter(|(id, _)| {
                let mut at = Some(*id);
                // A parent chain is short; the bound only guards a cycle.
                for _ in 0..32 {
                    match at {
                        Some(id) if id == root => return true,
                        Some(id) => {
                            at = state
                                .session(id)
                                .and_then(|session| session.parent.as_deref());
                        }
                        None => return false,
                    }
                }
                false
            })
            .collect()
    }

    /// The id of the session the transcript follows.
    #[must_use]
    pub fn active_id(&self) -> Option<&str> {
        self.active.as_deref()
    }

    /// Follows another session. A session the state only knows from
    /// the directory is loaded first, so clicking a recorded row
    /// actually opens it.
    pub fn set_active(&mut self, id: impl Into<String>) {
        let id = id.into();
        // An agent's session belongs to its parent's card: it is read
        // there, never followed on its own.
        if self
            .state()
            .session(&id)
            .is_some_and(|s| s.parent.is_some())
        {
            return;
        }
        if self.active.as_deref() != Some(id.as_str()) {
            self.leave_active();
            self.leave_opening();
            self.leave_packages();
        }
        if self.state().session(&id).is_none() {
            let cwd = self
                .state()
                .directory
                .iter()
                .find(|info| info.session_id == id)
                .map(|info| info.cwd.clone())
                .unwrap_or_else(|| self.cwd.clone());
            self.load(&id, &cwd, false);
        }
        self.unread.remove(&id);
        self.reload_failures.remove(&id);
        self.active = Some(id);
        self.bring_back_active();
    }

    /// Lets go of the active session's transcript when the user leaves
    /// it idle, so a session in the background holds only what its
    /// sidebar row shows and keeps taking updates. Coming back to it
    /// asks for its latest window again, which also holds what happened
    /// in it meanwhile. An untitled session keeps the name its prompt
    /// gave it while its transcript is gone.
    fn leave_active(&mut self) {
        if let Some(id) = self.active.clone() {
            self.let_go(&id);
        }
    }

    /// Asks for the latest window of the active session when it let go
    /// of its transcript and nothing in it is under way, unless that ask
    /// is on its way. A session the user comes back to while a run goes
    /// on shows that run's turn and gets its window when the run ends.
    fn bring_back_active(&mut self) {
        if let Some(id) = self.active.clone()
            && self.reload_failures.get(&id).copied().unwrap_or(0) < RELOAD_TRIES
            && let Some(request) = self.client.reload(&id, HISTORY_WINDOW)
        {
            self.reloads.insert(request, id);
        }
    }

    /// Counts a failed ask for session `id`'s latest window, and says
    /// so with the engine's `reason` once the store stops asking.
    fn reload_failed(&mut self, id: &str, reason: &str) {
        let failures = self.reload_failures.entry(id.to_owned()).or_default();
        *failures += 1;
        if *failures == RELOAD_TRIES {
            let title = self.display_title(id);
            self.notes.push(Note::new(
                NoticeTone::Warn,
                format!(
                    "Loading \"{title}\" failed: {}.",
                    reason.trim_end_matches('.')
                ),
            ));
        }
    }

    /// How many times the active session's items were replaced in place,
    /// so a view that keeps state by item index can tell to start over.
    #[must_use]
    pub fn transcript_epoch(&self) -> u64 {
        self.transcript_epoch
    }

    /// Lets go of session `id`'s transcript when nothing in it is under
    /// way, as [`Self::leave_active`] describes.
    fn let_go(&mut self, id: &str) {
        let name = self.display_title(id);
        if self.client.unload(id) {
            self.timings.forget(id);
            if self.session_title(id).is_none() && name != UNTITLED {
                self.prompt_names.insert(id.to_owned(), name);
            }
        }
    }

    /// Whether session `id` moved since the user last looked at it.
    #[must_use]
    pub fn is_unread(&self, id: &str) -> bool {
        self.unread.contains(id)
    }

    /// Leaves the active session: the welcome pane shows, and the
    /// next prompt opens the session it rides on. This is what the
    /// New session control does, as the web client's does.
    pub fn show_welcome(&mut self) {
        self.leave_active();
        self.leave_opening();
        self.active = None;
        self.held = Held::default();
    }

    /// Stops waiting for the session that is opening, which then opens in
    /// the background and runs its prompt there.
    fn leave_opening(&mut self) {
        if let Some(opening) = self.opening.take() {
            let held = std::mem::take(&mut self.held);
            self.left.push(Opening { held, ..opening });
        }
    }

    /// Puts `prompt`, whose session did not open, back where the user can
    /// send it again: in the composer on the welcome pane, else into the
    /// draft the welcome pane keeps.
    fn give_back(&mut self, prompt: Option<Draft>) {
        let Some(prompt) = prompt else {
            return;
        };
        let kept = if self.active.is_none() {
            self.returned_prompt.get_or_insert_default()
        } else {
            &mut self.welcome_draft
        };
        *kept = prompt.above(std::mem::take(kept));
    }

    /// Puts `prompt`, which never reached the model of `session`, back
    /// into that session's composer, above what was typed there since.
    fn return_prompt(&mut self, session: &str, prompt: &[ContentBlock]) {
        self.put_above(session, Draft::from_blocks(prompt));
        self.note(
            NoticeTone::Info,
            "Your message did not reach the model, so it is back in the prompt box.",
        );
    }

    /// Puts `prompt` into the composer of `session`, above what it holds, or
    /// on the start screen when that session is gone.
    fn put_above(&mut self, session: &str, prompt: Draft) {
        if self.active.as_deref() == Some(session) {
            let kept = self.returned_prompt.take().unwrap_or_default();
            self.returned_prompt = Some(prompt.above(kept));
        } else if self.state().session(session).is_none() {
            self.give_back(Some(prompt));
        } else {
            let kept = self.state().session(session).and_then(|s| s.draft.clone());
            let draft = prompt.above(kept.unwrap_or_default());
            self.client.set_draft(session, draft);
        }
    }

    /// Whether kage can be reached. When it cannot, says so, and the prompt
    /// stays where it was typed.
    pub fn reachable(&mut self) -> bool {
        let live = self.connect.is_connected();
        if !live {
            self.note(
                NoticeTone::Warn,
                "kage is not connected right now. Send this again once it is back.",
            );
        }
        live
    }

    /// Attaches to the packages of what is on screen when that changed:
    /// the open session's own, else the project's. A session that is still
    /// loading, read-only here or run by an external agent has none of its
    /// own on this connection. Leaving a session or project dismisses the
    /// dialogs its commands opened. The pump calls this after every change
    /// to the store, once the handshake went out.
    pub fn follow_packages(&mut self) {
        if self.replay || !self.connect.is_connected() || self.state().capabilities.is_none() {
            return;
        }
        let session = self.active_session();
        let Some(cwd) = session
            .and_then(|session| session.cwd.as_deref())
            .filter(|cwd| !cwd.is_empty())
            .or_else(|| self.session_dir())
            .map(str::to_owned)
        else {
            return;
        };
        let session = session
            .filter(|session| {
                session.opened && session.read_only.is_none() && session.external_agent.is_none()
            })
            .map(|session| session.id.clone());
        if let Some(held) = &self.attachment {
            if held.cwd == cwd && held.session == session {
                return;
            }
            if held.cwd != cwd || held.session.is_some() {
                self.leave_packages();
            }
        }
        self.completion = Completion::default();
        let request = self.client.ui_attach(&cwd, session.as_deref());
        self.attachment = Some(Attachment {
            request,
            cwd,
            session,
        });
    }

    /// Dismisses every open dialog and forgets the commands behind them, so
    /// what they still insert stays out of the next session's draft.
    fn leave_packages(&mut self) {
        for run in self.package_runs.drain() {
            self.asked.remove(&run);
        }
        let open: Vec<RequestId> = self
            .state()
            .dialogs
            .iter()
            .map(|ask| ask.request_id.clone())
            .collect();
        for id in open {
            self.client.reply_dialog(id, serde_json::Value::Null);
        }
    }

    /// What the attached packages set, once it arrived.
    fn package_ui(&self) -> Option<&kage_client::PluginUi> {
        let held = self.attachment.as_ref()?;
        let ui = self.state().plugin_ui.as_ref()?;
        (held.request == ui.attach_id).then_some(ui)
    }

    /// The commands of the attached packages, as the host offers them.
    /// Empty until the packages of what is on screen arrived.
    #[must_use]
    pub fn package_commands(&self) -> &[UiCommand] {
        self.package_ui().map_or(&[], |ui| &ui.commands)
    }

    /// What the attached packages offer to follow `draft`. Empty until
    /// they answered about exactly this text.
    #[must_use]
    pub fn completions(&self, draft: &str) -> &[UiCompletion] {
        match &self.completion.answered {
            Some((text, offers)) if text == draft => offers,
            _ => &[],
        }
    }

    /// Whether the attached packages complete drafts and were not asked
    /// about `draft` yet. A slash command is completed without them.
    #[must_use]
    pub fn wants_completions(&self, draft: &str) -> bool {
        let Completion {
            asked,
            waiting,
            answered,
        } = &self.completion;
        let latest = waiting
            .as_ref()
            .or(asked.as_ref().map(|(_, text)| text))
            .or(answered.as_ref().map(|(text, _)| text));
        !draft.trim().is_empty()
            && !draft.starts_with('/')
            && latest.is_none_or(|text| text != draft)
            && self.package_ui().is_some_and(|ui| ui.autocomplete)
    }

    /// Asks the attached packages what could follow `draft`. While they
    /// work on an earlier text, only the latest one waits.
    pub fn complete(&mut self, draft: &str) {
        if self.completion.asked.is_some() {
            self.completion.waiting = Some(draft.to_owned());
            return;
        }
        let Some(held) = &self.attachment else {
            return;
        };
        let session = held.session.as_deref();
        let request = self.client.ui_complete(&held.cwd, draft, session);
        self.completion.asked = Some((request, draft.to_owned()));
    }

    /// Keeps the `offers` that answer `request`, or asks about the text
    /// typed since.
    fn settle_completion(&mut self, request: u64, offers: &[UiCompletion]) {
        let asked = self.completion.asked.take_if(|(id, _)| *id == request);
        let Some((_, text)) = asked else {
            return;
        };
        self.completion.answered = Some((text, offers.to_vec()));
        if let Some(draft) = self.completion.waiting.take() {
            self.complete(&draft);
        }
    }

    /// Runs the package command `name` with the argument line `args`. Its
    /// text comes back as a note and what it inserts through
    /// [`Store::take_inserted`].
    pub fn run_package_command(&mut self, name: &str, args: &str) {
        let Some(held) = &self.attachment else {
            return;
        };
        let session = held.session.as_deref();
        let request = self.client.ui_command(&held.cwd, name, args, session);
        self.package_runs.insert(request);
        self.expect(request, "The command failed");
    }

    /// The text package commands inserted since the last call.
    pub fn take_inserted(&mut self) -> String {
        std::mem::take(&mut self.inserted)
    }

    /// The package dialog to show: the oldest one open.
    pub(crate) fn package_dialog(&self) -> Option<PackageDialog> {
        self.state().dialogs.first().and_then(PackageDialog::read)
    }

    /// Answers the package dialog `id`, with null when the user dismissed
    /// it. A dialog that was answered already takes no second answer.
    pub(crate) fn answer_dialog(&mut self, id: RequestId, answer: serde_json::Value) {
        self.client.reply_dialog(id, answer);
    }

    /// Dismisses the dialogs nobody can answer: one this client cannot
    /// show, and one of a command the user left behind.
    fn sort_dialogs(&mut self) {
        if self.package_runs.is_empty() {
            self.leave_packages();
            return;
        }
        let unknown: Vec<RequestId> = self
            .state()
            .dialogs
            .iter()
            .filter(|ask| PackageDialog::read(ask).is_none())
            .map(|ask| ask.request_id.clone())
            .collect();
        for id in unknown {
            self.answer_dialog(id, serde_json::Value::Null);
        }
    }

    /// Puts back the files the active session's last turn changed, or
    /// takes back the last restore with `redo`. Reports whether a request
    /// went out.
    pub fn restore_files(&mut self, redo: bool, changed: ChangedFiles) -> bool {
        if self.refuse_external() {
            return false;
        }
        let Some(id) = self.active.clone() else {
            return false;
        };
        let request = self.client.restore_files(&id, redo, changed);
        self.expect(request, "The files were not put back");
        true
    }

    /// Whether a restore put back what the edit call `id` changed.
    #[must_use]
    pub fn was_put_back(&self, id: &str) -> bool {
        self.put_back.has(id)
    }

    /// Says what a restore wrote, or which files keep it from writing.
    fn settle_restore(
        &mut self,
        redo: bool,
        asked: ChangedFiles,
        files: &[String],
        changed: &[String],
    ) {
        let command = if redo { "/redo" } else { "/restore" };
        if asked == ChangedFiles::Ask && !changed.is_empty() {
            self.note(
                NoticeTone::Warn,
                format!(
                    "Nothing was written, because these files may hold other changes: {}. \
                     `{command} overwrite` replaces them and `{command} keep` leaves them out.",
                    listed(changed)
                ),
            );
            return;
        }
        self.note(NoticeTone::Info, put_back(command, files, changed));
    }

    /// Holds config option `id` at `value` for the session the welcome
    /// prompt opens. A later hold of the same option replaces it.
    pub fn hold_option(&mut self, id: &str, value: &str) {
        if id == "mode" && value == PLAN_MODE {
            self.held.plan = true;
            return;
        }
        self.held.options.retain(|(held, _)| held != id);
        self.held.options.push((id.to_owned(), value.to_owned()));
    }

    /// Accepts one incoming frame and reports what moved. The gate is
    /// rechecked on every initialize answer, a live connection lists
    /// the directory again, and the boot flow reacts to the changes it
    /// has been waiting for.
    pub fn absorb(&mut self, frame: Frame) -> Vec<Change> {
        let answered = match &frame {
            Frame::Success { id, .. } | Frame::Failure { id, .. } => id.as_number(),
            _ => None,
        };
        let failure = match &frame {
            Frame::Failure { error, .. } => Some(error.message.clone()),
            _ => None,
        };
        let refused = match &frame {
            Frame::Failure { id, .. } => self.client.prompted(id).map(str::to_owned),
            _ => None,
        };
        let changes = self.client.handle(frame);
        let failed = changes.iter().any(
            |change| matches!(change, Change::Failed { request, .. } if Some(*request) == answered),
        );
        if let (Some(id), Some(why)) = (refused.filter(|_| failed), &failure) {
            self.say_refused(&id, why);
        }
        let ran = answered.is_some_and(|id| self.package_runs.remove(&id));
        let asked = answered.and_then(|id| self.asked.remove(&id));
        let mut waited = answered.and_then(|id| self.waiting.remove(&id));
        let failure = failure.or_else(|| {
            changes.iter().find_map(|change| match change {
                Change::Failed { request, error } if Some(*request) == answered => {
                    Some(error.message.clone())
                }
                _ => None,
            })
        });
        if let Some(answered) = answered {
            self.go_on_deleting(answered, failure.as_deref());
        }
        let reloaded = answered.and_then(|id| self.reloads.remove(&id));
        let loaded = answered.and_then(|id| self.settle_load(id, failure.as_deref()));
        let replaced = reloaded
            .as_ref()
            .filter(|id| changes.contains(&Change::Transcript { id: (*id).clone() }));
        if let (Some(id), Some(reason)) = (&reloaded, &failure) {
            self.reload_failed(id, reason);
        }
        if let Some(id) = replaced {
            self.reload_failures.remove(id);
            self.timings.forget(id);
        }
        let rewound = changes.iter().find_map(|change| match change {
            Change::Replaced { id } => Some(id),
            _ => None,
        });
        if self.active.is_some() && [replaced, rewound].contains(&self.active.as_ref()) {
            self.transcript_epoch += 1;
        }
        let landed = reloaded.or(loaded);
        if let Some(answered) = answered {
            self.settle_opening(answered, &changes);
        }
        if changes.contains(&Change::Connection) {
            self.boot_asked = false;
            self.trust.ask_again();
            self.leave_host_prefs();
            self.gate = gate::check(self.client.state());
            self.gate_dismissed = false;
            if !self.booted {
                self.booted = true;
                if self.replay {
                    // The recording opens its session itself and its
                    // frame ids are fixed, so nothing else rides the
                    // link.
                    self.commands.push(Command::NewSession);
                }
            }
            if !self.replay {
                self.client.list_sessions(None, None);
            }
        }
        let mut touched: Vec<&str> = changes.iter().filter_map(Change::session_id).collect();
        touched.sort_unstable();
        touched.dedup();
        for change in &changes {
            if let Change::AttemptDiscarded { id, removed } = change {
                self.timings.discard_attempt(id, removed);
            }
            if let Change::Prepended { id, count } = change {
                self.timings.prepend(id, *count);
                if self.whole.as_ref().is_some_and(|whole| whole.id == *id) {
                    self.load_whole(id);
                }
            }
            if let Change::Released { id } = change {
                self.reopen_released(id);
            }
            if let Change::Replaced { id } = change {
                self.check_edit(id);
                self.whole.take_if(|whole| whole.id == *id);
            }
            if let Change::Transcript { id } = change
                && self.active.as_deref() != Some(id.as_str())
                && landed.as_deref() != Some(id.as_str())
                && self
                    .state()
                    .session(id)
                    .is_some_and(|session| session.parent.is_none() && session.opened)
            {
                self.unread.insert(id.clone());
            }
        }
        let mut background = Vec::new();
        for id in touched {
            if self.active.as_deref() != Some(id) {
                background.push(id.to_owned());
            }
            match self.client.state().session(id) {
                Some(session) => {
                    self.timings.observe(session);
                    if let Some(mode) = active_mode(session).filter(|mode| mode != PLAN_MODE) {
                        self.permissions.insert(id.to_owned(), mode);
                    }
                }
                None => {
                    // The session closed, on the menu's ask or the
                    // engine's: its measured times and unread mark go
                    // with it instead of leaking.
                    self.timings.forget(id);
                    self.unread.remove(id);
                    self.prompt_names.remove(id);
                    self.edits.remove(id);
                    self.reload_failures.remove(id);
                }
            }
        }
        for id in background {
            self.let_go(&id);
        }
        self.bring_back_active();
        if let Some(active) = self.active.clone()
            && changes.contains(&Change::Session { id: active.clone() })
        {
            self.keep_template(&active);
        }
        for change in &changes {
            if let Change::Session { id } = change {
                let opened = self.state().session(id).is_some_and(|s| s.opened);
                if self.replay && !self.prompted && opened && self.active.as_deref() == Some(id) {
                    self.prompted = true;
                    self.commands.push(Command::ReplayPrompt);
                }
            }
            match change {
                Change::Forked { from, to } => self.open_fork(from, to),
                Change::Undone { session_id, prompt } => {
                    let resend = self.resending.take_if(|it| it.session == *session_id);
                    if let Some(resend) = resend {
                        let _ = self.client.prompt(session_id, resend.prompt.blocks());
                    } else {
                        self.settle_prompt(session_id, prompt);
                    }
                }
                Change::Prompts {
                    session_id,
                    prompts,
                } => {
                    self.settle_edit(session_id, prompts);
                    self.settle_prompts(session_id, prompts);
                }
                Change::Rewound {
                    session_id,
                    what,
                    asks,
                    files,
                    changed,
                    error,
                    ..
                } => {
                    if *asks {
                        if let Some(ask) = &mut self.rewind
                            && ask.session == *session_id
                        {
                            ask.what = *what;
                            ask.changed.clone_from(changed);
                            self.rewind_asks = true;
                            self.rewind_rev += 1;
                        }
                    } else if let Some(error) = error {
                        self.note(
                            NoticeTone::Error,
                            format!(
                                "The conversation went back, but its files did not: {error}. \
                                 `/restore` puts them back one turn at a time."
                            ),
                        );
                    } else if !files.is_empty() || !changed.is_empty() {
                        self.note(NoticeTone::Info, put_back("Rewind", files, changed));
                    }
                    let asked = self
                        .rewinding
                        .take_if(|(asked, _)| Some(*asked) == answered);
                    if !*asks && !files.is_empty() {
                        let edits = asked.map(|(_, edits)| edits).unwrap_or_default();
                        self.put_back.rewound(session_id, edits, files);
                    }
                }
                Change::Ui => self.read_shortcuts(),
                Change::Deleted { session_id } => self.forget_marks(session_id),
                Change::Config { request, config } => {
                    self.config = Some(config.clone());
                    self.config_error = None;
                    if let Some(Wait::Form { form, key }) = waited.take() {
                        self.go_on_saving(form, key);
                    }
                    if let Some(host) = HostPrefs::read(config) {
                        self.follow_host_prefs(host);
                    }
                    self.prefs_answered(*request, None);
                }
                Change::Marks { request, marks } => {
                    if let Some(host) = self.host_prefs.clone() {
                        self.follow_host_prefs(HostPrefs {
                            marks: marks.clone(),
                            ..host
                        });
                    }
                    self.prefs_answered(*request, None);
                }
                Change::UiCompletions { request, items } => {
                    self.settle_completion(*request, items);
                }
                Change::Exported {
                    session_id,
                    markdown,
                } => {
                    let name = file_name(&self.display_title(session_id));
                    self.exported = Some((name, markdown.clone()));
                }
                Change::SessionsChanged => {
                    self.client.list_newest_sessions();
                }
                Change::ConfigChanged => {
                    self.trust.ask_again();
                    self.read_settings_again();
                }
                Change::PromptReturned {
                    session_id,
                    content,
                } => self.return_prompt(session_id, content),
                Change::Failed { request, error } => {
                    self.settle_completion(*request, &[]);
                    self.whole.take_if(|whole| {
                        whole.request.is_none_or(|waits_for| waits_for == *request)
                    });
                    self.prefs_answered(*request, Some(&error.message));
                    if let Some(failed) = asked {
                        self.say_failed(failed, &error.message);
                    }
                    if let Some(wait) = waited.take() {
                        self.refuse(*request, wait, error);
                    }
                    let refused = self.resending.take_if(|it| it.request == *request);
                    if let Some(refused) = refused {
                        self.edit_again(refused);
                    }
                    let lost = self
                        .edits
                        .iter()
                        .find(|(_, edit)| edit.lookup == *request && edit.at.is_none());
                    if let Some(id) = lost.map(|(id, _)| id.clone()) {
                        self.end_edit(&id);
                    }
                    if self
                        .fs_reading
                        .as_ref()
                        .is_some_and(|(id, ..)| id == request)
                    {
                        self.fs_reading = None;
                    }
                }
                Change::UiNotices { notices } => {
                    for notice in notices {
                        self.notes.push(Note {
                            stays: true,
                            ..Note::new(notice.tone, notice.text.clone())
                        });
                    }
                }
                Change::UiOutput { output, .. } => {
                    let tone = if output.is_error {
                        NoticeTone::Error
                    } else {
                        NoticeTone::Info
                    };
                    if !output.text.is_empty() {
                        self.notes.push(Note {
                            stays: true,
                            ..Note::new(tone, output.text.clone())
                        });
                    }
                    if ran {
                        self.inserted.push_str(&output.insert);
                    }
                }
                Change::Dialog => self.sort_dialogs(),
                Change::Restored {
                    session_id,
                    redo,
                    asked,
                    files,
                    changed,
                } => {
                    let state = self.client.state();
                    if !files.is_empty() && *redo {
                        self.put_back.redone(session_id);
                    } else if !files.is_empty()
                        && let Some(session) = state.session(session_id)
                    {
                        self.put_back.restored(state, session, files);
                    }
                    self.settle_restore(*redo, *asked, files, changed);
                }
                Change::Folders { request, result } => {
                    self.folders.insert(*request, Ok(result.clone()));
                }
                Change::Trust { asks, .. } => {
                    if let Some(Wait::Trust { cwd, approved }) = waited.take() {
                        if approved && asks.is_none() {
                            self.note(NoticeTone::Info, TRUSTED);
                        }
                        self.trust.answered(&cwd, asks.clone());
                    }
                }
                Change::Themes { themes } => self.themes.clone_from(themes),
                Change::ProviderDirectory { request, providers } => {
                    self.directories.insert(*request, Ok(providers.clone()));
                }
                Change::Plugins { .. } => self.ask_config(),
                Change::Registry { request, result } => {
                    self.registry_reads.insert(*request, Ok(result.clone()));
                }
                Change::RegistryInstalled { request, result } => {
                    self.registry_installs.insert(*request, Ok(result.clone()));
                    self.ask_config();
                }
                Change::Tested { request, result } => {
                    self.tests.insert(*request, result.clone());
                }
                Change::KeySaved { .. } => {
                    let asked = self.request_config();
                    if let Some(form @ Wait::Form { .. }) = waited.take() {
                        self.wait(asked, form);
                    }
                }
                Change::Reloaded => {
                    self.trust.ask_again();
                    self.read_settings_again();
                }
                Change::Options { options, .. } => {
                    self.engine_options = Some(options.clone());
                    self.options_error = None;
                }
                Change::Models { providers } => {
                    self.models = Some(providers.clone());
                    let waiting = &self.waiting;
                    self.mode_write
                        .take_if(|write| !waiting.contains_key(write));
                }
                Change::Session { id } => self.settle_fork(id),
                Change::Fs {
                    session_id,
                    path,
                    result: kage_client::wire::FsResult::List(listing),
                } => self.merge_listing(session_id, path, listing),
                Change::Fs {
                    result: kage_client::wire::FsResult::Read(read),
                    ..
                } => {
                    if let Some((_, session, path)) = self.fs_reading.take() {
                        self.fs_preview = Some((session, path, read.clone()));
                        self.fs_rev += 1;
                    }
                }
                _ => {}
            }
        }
        self.settle_kept_notes();
        changes
    }

    /// Loads session `id` from `cwd` and watches the load, `retried` once
    /// a failed load of it was issued again. Loading the session on
    /// screen replaces its items in place, so views keyed by item index
    /// start over.
    fn load(&mut self, id: &str, cwd: &str, retried: bool) {
        let (request, _) = self.client.load_session(id, cwd, &[], None);
        self.loads.insert(request, (id.to_owned(), retried));
        if self.active.as_deref() == Some(id) {
            self.transcript_epoch += 1;
        }
    }

    /// Settles the store's watch on a `session/load` it issued: a
    /// success stops watching, a first failure re-issues the load
    /// once, and a second failure says the transcript could not be
    /// restored, with the engine's reason, instead of leaving an empty
    /// transcript silently. A session that is not recorded any more leaves
    /// the list and the screen, and what was written there and not sent
    /// moves to the start screen. `failure` is the engine's message when
    /// the load failed.
    ///
    /// Returns the session a successful load brought back.
    fn settle_load(&mut self, id: u64, failure: Option<&str>) -> Option<String> {
        let (session, retried) = self.loads.remove(&id)?;
        let Some(reason) = failure else {
            return Some(session);
        };
        if reason.starts_with("unknown session") {
            let title = self.display_title(&session);
            let gone = self.client.forget_session(&session);
            let edit = self.edits.remove(&session);
            if self.active.as_deref() == Some(session.as_str()) {
                self.show_welcome();
            }
            self.move_unsent(&session, gone, edit.map(|edit| edit.draft));
            self.note(
                NoticeTone::Warn,
                format!("\"{title}\" does not exist any more. It was probably deleted."),
            );
            return None;
        }
        if retried {
            let title = self.display_title(&session);
            self.notes.push(Note::new(
                NoticeTone::Warn,
                format!(
                    "Loading \"{title}\" failed: {}.",
                    reason.trim_end_matches('.')
                ),
            ));
            return None;
        }
        let cwd = self
            .state()
            .directory
            .iter()
            .find(|info| info.session_id == session)
            .map(|info| info.cwd.clone())
            .unwrap_or_else(|| self.cwd.clone());
        self.load(&session, &cwd, true);
        None
    }

    /// Moves the prompts of `id` that were not sent, and the one being
    /// written, to the start screen. `gone` is what was held for the
    /// session, and `set_aside` what was written before an edit of an
    /// earlier prompt began.
    fn move_unsent(&mut self, id: &str, gone: Option<Session>, set_aside: Option<Draft>) {
        let Some(gone) = gone else {
            return;
        };
        let mut unsent: Vec<_> = gone
            .queue
            .iter()
            .map(|held| Draft::from_blocks(&held.prompt))
            .collect();
        if self.drafted.as_deref() == Some(id) {
            self.drafted = None;
            unsent.push(std::mem::take(&mut self.welcome_draft));
        } else {
            unsent.extend(gone.draft);
        }
        unsent.extend(set_aside);
        unsent.retain(|draft| *draft != Draft::default());
        let moved = unsent
            .into_iter()
            .rev()
            .reduce(|below, draft| draft.above(below));
        self.give_back(moved);
    }

    /// Loads session `id` again once the kage process that recorded it
    /// let it go, so it is hosted here and takes prompts, and says so.
    fn reopen_released(&mut self, id: &str) {
        let cwd = self
            .state()
            .session(id)
            .and_then(|session| session.cwd.clone())
            .unwrap_or_else(|| self.cwd.clone());
        self.load(id, &cwd, false);
        let title = self.display_title(id);
        self.notes.push(Note::new(
            NoticeTone::Info,
            format!("The other kage process closed \"{title}\", so it is open here now."),
        ));
    }

    /// Sets the options a new session `id` opens with: `shown`, under
    /// everything `held` for it. The model goes first, because it decides
    /// which thinking levels there are.
    fn open_with(&mut self, id: &str, shown: Vec<(String, String)>, held: Vec<(String, String)>) {
        let mut options = shown;
        options.retain(|(option, _)| held.iter().all(|(picked, _)| picked != option));
        options.extend(held);
        options.sort_by_key(|(option, _)| option != "model");
        let mut model = None;
        for (option, value) in options {
            if self.accepts(id, &option, &value, model.as_deref()) {
                let (request, _) = self.client.set_config_option(id, &option, &value);
                self.expect(request, "A setting of the session was not changed");
                if option == "model" {
                    model = Some(value);
                }
            }
        }
    }

    /// Whether setting `option` of session `id` to `value` changes it to
    /// something it offers. The session still lists the thinking levels of
    /// its old model when it was just told to use `model`, so those come
    /// from the model list.
    fn accepts(&self, id: &str, option: &str, value: &str, model: Option<&str>) -> bool {
        let Some(offer) = self
            .state()
            .session(id)
            .and_then(|session| session.config_options.iter().find(|it| it.id == option))
            .filter(|offer| offer.current_value != value)
        else {
            return false;
        };
        let listed = offer.options.is_empty() || offer.options.iter().any(|it| it.value == value);
        let switched = model.filter(|_| option == "thinking").and_then(|model| {
            let mut models = self.models()?.iter().flat_map(|provider| &provider.models);
            models.find(|entry| entry.id == model)
        });
        match switched {
            Some(entry) => value == AUTO_THINKING || entry.thinking.iter().any(|it| it == value),
            None => listed,
        }
    }

    /// Lands the answer to a `session/new` of the user: the session takes
    /// its prompt and becomes active, unless the user left meanwhile. When
    /// it failed, the prompt goes back to the user.
    fn settle_opening(&mut self, answered: u64, changes: &[Change]) {
        let waited = self.opening.take_if(|it| it.request == answered);
        let follow = waited.is_some();
        let opening = waited.or_else(|| {
            let at = self.left.iter().position(|it| it.request == answered)?;
            Some(self.left.remove(at))
        });
        let Some(mut opening) = opening else {
            return;
        };
        let opened = changes.iter().find_map(|change| match change {
            Change::Session { id } => Some(id.clone()),
            _ => None,
        });
        let Some(id) = opened else {
            self.give_back(opening.prompt);
            return;
        };
        if follow {
            opening.held = std::mem::take(&mut self.held);
        }
        if !opening.external {
            self.set_up(&id, opening.shown, opening.held);
        }
        if let Some(prompt) = opening.prompt {
            let _ = self.client.prompt(&id, prompt.blocks());
        }
        if follow {
            self.opened = Some(id.clone());
            self.leave_active();
            self.active = Some(id);
        }
    }

    /// Gives the new session `id` the options that were on screen when it
    /// was asked for, and what was chosen for it since.
    fn set_up(&mut self, id: &str, shown: Vec<(String, String)>, held: Held) {
        let mode = held.mode();
        self.open_with(id, shown, held.options);
        if held.plan {
            let mode = mode.or_else(|| self.state().session(id).and_then(active_mode));
            if let Some(mode) = mode {
                self.permissions.insert(id.to_owned(), mode);
            }
            self.client.set_config_option(id, "mode", PLAN_MODE);
        }
    }

    /// The prompt that goes back to the composer, taken once: one whose
    /// session failed to open, or one a rewind dropped.
    pub fn take_returned_prompt(&mut self) -> Option<Draft> {
        self.returned_prompt.take()
    }

    /// Records a connect-state move and returns what the shell must
    /// carry out for it. A link that lands somewhere final while a
    /// run was in flight notes the loss: the answer that would have
    /// ended the run died with the link.
    pub fn set_connect(&mut self, state: State) {
        if state.is_connected() && !self.connect.is_connected() {
            let replay_sessions = self.had_link;
            self.had_link = true;
            self.commands.push(Command::Handshake { replay_sessions });
        }
        let dropping = matches!(
            self.connect,
            State::Connected | State::Connecting | State::Reconnecting { .. }
        );
        if dropping
            && matches!(state, State::Closed | State::Refused(_))
            && self
                .state()
                .sessions
                .values()
                .any(|session| session.running)
        {
            self.notes.push(Note::new(
                NoticeTone::Warn,
                "The link closed; the run in flight was lost with it.".to_owned(),
            ));
        }
        if !state.is_connected() {
            self.leave_packages();
            self.leave_host_prefs();
            self.attachment = None;
            self.completion = Completion::default();
            self.asked.clear();
            self.end_waits();
            self.closing.clear();
            self.deleting.clear();
        }
        self.connect = state;
    }

    /// Runs the handshake: `initialize` always, `session/load` for
    /// every open session when the link came back. The pending new
    /// session and loads died with the old link, so they are forgotten
    /// before the new ones are used. Request ids keep counting across
    /// the initialize, so an id the old link used is never handed out
    /// again.
    pub fn handshake(&mut self, replay_sessions: bool) {
        self.end_waits();
        for lost in self
            .left
            .drain(..)
            .chain(self.opening.take())
            .collect::<Vec<_>>()
        {
            self.give_back(lost.prompt);
        }
        self.loads.clear();
        self.reloads.clear();
        self.whole = None;
        let open: Vec<(String, Option<String>)> = if replay_sessions {
            self.state()
                .sessions
                .values()
                .filter(|session| session.opened)
                .map(|session| (session.id.clone(), session.cwd.clone()))
                .collect()
        } else {
            Vec::new()
        };
        self.client.initialize(
            kage_client::wire::ClientCapabilities {
                subagents: Some(serde_json::json!({})),
                meta: Some(kage_client::wire::ClientMeta {
                    kage: Some(kage_client::wire::KageClientCapabilities {
                        services: None,
                        display: None,
                        plugin_host: false,
                        attempt_output: true,
                        history_window: Some(HISTORY_WINDOW),
                    }),
                }),
                ..kage_client::wire::ClientCapabilities::default()
            },
            Some(kage_client::wire::Implementation {
                name: env!("CARGO_PKG_NAME").to_owned(),
                title: None,
                version: Some(env!("KAGE_VERSION").to_owned()),
            }),
        );
        for (id, cwd) in open {
            let cwd = cwd.unwrap_or_else(|| self.cwd.clone());
            self.load(&id, &cwd, false);
        }
        if let Some(lost) = self.resending.take() {
            self.edit_again(lost);
        }
        let unnamed = self.edits.iter().filter(|(_, edit)| edit.at.is_none());
        let unnamed: Vec<String> = unnamed.map(|(id, _)| id.clone()).collect();
        for id in unnamed {
            self.end_edit(&id);
        }
    }

    /// Opens a fresh session in the store's directory.
    pub fn new_session(&mut self) {
        self.open_new(None);
    }

    /// Opens a fresh session in the store's directory, which `prompt`
    /// starts once it is open.
    fn open_new(&mut self, prompt: Option<Draft>) {
        let dir = self.session_dir().unwrap_or_default().to_owned();
        let selected = self
            .held
            .options
            .iter()
            .find(|(id, _)| id == "model")
            .map(|(_, value)| value.clone());
        let displayed = self
            .composer_option("model")
            .map(|option| option.current_value);
        let external = selected
            .as_deref()
            .and_then(|value| value.strip_prefix("acp:"));
        if external.is_none()
            && displayed
                .as_deref()
                .is_some_and(|value| value.starts_with("acp:"))
        {
            self.note(NoticeTone::Warn, "Select the external agent explicitly for this new session. Backends cannot be changed after creation.");
            self.give_back(prompt);
            return;
        }
        if let Some(name) = external {
            if name.is_empty() || !self.state().external_sessions {
                self.note(NoticeTone::Warn, "This host has not advertised external session creation, or the agent name is empty. Select another model or connect to a supported host.");
                self.give_back(prompt);
                return;
            }
            let request = self.client.new_session_with_external_agent(&dir, &[], name);
            self.expect(request, "The session did not start");
            self.opening = Some(Opening {
                external: true,
                ..Opening::new(request, prompt)
            });
        } else {
            let shown = ["model", "thinking"]
                .into_iter()
                .filter_map(|id| Some((id.to_owned(), self.composer_option(id)?.current_value)))
                .collect();
            let request = self.client.new_session(&dir, &[], None);
            self.expect(request, "The session did not start");
            self.opening = Some(Opening {
                shown,
                ..Opening::new(request, prompt)
            });
        }
    }

    /// Opens a fresh session to carry `prompt`, which a welcome
    /// pane took. The prompt goes out the moment the session is live;
    /// until then [`Store::pending_prompt`] tells whether one waits.
    pub fn open_with_prompt(&mut self, prompt: impl Into<Draft>) {
        self.open_new(Some(prompt.into()));
    }

    /// Whether a welcome-typed prompt waits for its session.
    #[must_use]
    pub fn pending_prompt(&self) -> bool {
        self.opening.as_ref().is_some_and(|it| it.prompt.is_some())
    }

    /// Sends one text prompt to the session the transcript follows.
    /// Returns false when there is no session to prompt.
    pub fn prompt(&mut self, text: &str) -> bool {
        let Some(id) = self.active.clone() else {
            return false;
        };
        let _ = self.client.prompt(&id, vec![ContentBlock::text(text)]);
        true
    }

    /// Sends or queues `prompt` on the active session: plain when idle,
    /// queued while a run is in flight. Reports what became of it.
    #[must_use]
    pub fn submit(&mut self, prompt: impl Into<Draft>) -> Option<PromptOutcome> {
        let id = self.active.clone()?;
        let outcome = self.client.prompt(&id, prompt.into().blocks());
        Some(outcome)
    }

    /// Steers the run in flight on the active session with `prompt`.
    /// Reports why nothing went out: no session, no run, or the agent
    /// never advertised steering.
    pub fn steer(&mut self, prompt: impl Into<Draft>) -> Result<u64, SteerError> {
        let Some(id) = self.active.clone() else {
            return Err(SteerError::NotRunning);
        };
        // External agents cannot steer a running turn.
        if self.active_external_agent().is_some() {
            return Err(SteerError::NotAdvertised);
        }
        self.client.steer(&id, prompt.into().blocks())
    }

    /// Cancels the run of the active session. Reports whether there
    /// was a session to cancel.
    pub fn cancel(&mut self) -> bool {
        let Some(id) = self.active.clone() else {
            return false;
        };
        self.client.cancel(&id);
        true
    }

    /// Loads subagent `id`'s transcript when this client holds none of
    /// it: a child that ran before this client attached replays through
    /// `session/load`, while a live one already streams here.
    pub fn load_child(&mut self, id: &str) {
        if self
            .state()
            .session(id)
            .is_some_and(|session| !session.items.is_empty())
        {
            return;
        }
        let cwd = self
            .active_session()
            .and_then(|session| session.cwd.clone())
            .unwrap_or_else(|| self.cwd.clone());
        self.load(id, &cwd, false);
    }

    /// Stops session `id`: a subagent's stop button.
    pub fn cancel_session(&mut self, id: &str) {
        self.client.cancel(id);
    }

    /// Continues the given swarm children of the active session with
    /// their own task. Reports whether a request went out.
    pub fn resume_swarm(&mut self, members: &[String]) -> bool {
        let Some(session) = self.active.clone() else {
            return false;
        };
        if self.refuse_external() {
            return false;
        }
        if members.is_empty() {
            return false;
        }
        let members = members
            .iter()
            .map(|id| (id.clone(), String::new()))
            .collect();
        let request = self.client.swarm_resume(&session, members);
        self.expect(request, "The agents did not start again");
        true
    }

    /// Copies the active session into a new one and opens it. With
    /// `through`, the copy keeps the transcript up to the end of that
    /// item's turn; without, all of it. A `through` past the
    /// transcript's end is refused with a note: the row the click
    /// named is gone. Reports whether a request went out.
    /// Asks the engine to save the `nth` image or clip of transcript
    /// item `ix` of the active session (the model's, or one a tool
    /// produced) into the session's directory, under `generated/`. The
    /// engine says where it went as a notice on the session.
    pub fn save_media(&mut self, ix: usize, nth: usize) {
        use base64::Engine as _;
        use sha2::Digest as _;

        let Some(id) = self.active.clone() else {
            return;
        };
        let Some((_, data)) = self.media_at(&id, ix, nth) else {
            return;
        };
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else {
            return;
        };
        let sha256 = hex::encode(sha2::Sha256::digest(&bytes));
        let request = self.client.image_save(&id, &sha256, None);
        self.expect(request, "The image was not saved");
    }

    /// Plays the `nth` clip of transcript item `ix` of the active
    /// session, here rather than on the engine's host.
    pub fn play_media(&mut self, ix: usize, nth: usize) {
        let Some(id) = self.active.clone() else {
            return;
        };
        if let Some((mime, data)) = self.media_at(&id, ix, nth) {
            crate::external::play(&mime, &data);
        }
    }

    /// The image and audio chunks a tool call carries, as
    /// `(mime, base64 data)` pairs.
    fn tool_media(call: &kage_client::ToolCallItem) -> Vec<(&str, &str)> {
        call.content
            .iter()
            .filter_map(|content| match content {
                kage_client::wire::ToolCallContent::Content(chunk) => match &chunk.content {
                    kage_client::wire::ContentBlock::Image(blob)
                    | kage_client::wire::ContentBlock::Audio(blob) => {
                        Some((blob.mime_type.as_str(), blob.data.as_str()))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    /// The type and base64 bytes of the `nth` image or clip of item
    /// `ix` of session `id`: a model's media item, or a tool call's.
    fn media_at(&self, id: &str, ix: usize, nth: usize) -> Option<(String, String)> {
        match self.state().session(id)?.items.get(ix)? {
            kage_client::TranscriptItem::Media { mime, data } if nth == 0 => {
                Some((mime.clone(), data.clone()))
            }
            kage_client::TranscriptItem::ToolCall(call) => {
                let (mime, data) = *Self::tool_media(call).get(nth)?;
                Some((mime.to_owned(), data.to_owned()))
            }
            _ => None,
        }
    }

    /// Asks for the active session's next older page of transcript,
    /// unless its items start at the session's start or a page is on
    /// its way.
    pub fn load_older(&mut self) {
        if let Some(id) = self.active.clone() {
            self.client.load_older(&id, HISTORY_PAGE);
        }
    }

    /// Loads every older page of the active session's transcript, one
    /// after the other.
    pub fn load_all_older(&mut self) {
        if let Some(id) = self.active.clone() {
            self.load_whole(&id);
        }
    }

    /// Whether the active session has older messages that are not loaded.
    #[must_use]
    pub fn has_older(&self) -> bool {
        self.active_session()
            .is_some_and(|session| session.older.is_some())
    }

    /// Whether [`Store::load_all_older`] still loads the active session.
    #[must_use]
    pub fn loads_all_older(&self) -> bool {
        self.whole
            .as_ref()
            .is_some_and(|whole| Some(&whole.id) == self.active.as_ref())
    }

    /// Asks for the next older page of session `id` and remembers that the
    /// pages before it follow, or forgets it at the session's start.
    fn load_whole(&mut self, id: &str) {
        let left = self
            .state()
            .session(id)
            .is_some_and(|session| session.older.is_some());
        self.whole = left.then(|| Whole {
            id: id.to_owned(),
            request: self.client.load_older(id, HISTORY_PAGE),
        });
    }

    /// Forks the active session, through item `through` when one is named.
    pub fn fork(&mut self, through: Option<usize>) -> bool {
        if self.refuse_external() {
            return false;
        }
        let Some(session) = self.active_session() else {
            return false;
        };
        let before = match through {
            None => None,
            Some(index) => {
                let Some(window) = index
                    .checked_add(1)
                    .and_then(|next| session.items.get(next..))
                else {
                    self.notes.push(Note::new(
                        NoticeTone::Warn,
                        "That fork point is gone; the transcript moved on.".to_owned(),
                    ));
                    return false;
                };
                window
                    .iter()
                    .position(|item| matches!(item, TranscriptItem::User { .. }))
                    .and_then(|next| session.prompt_ref(index + 1 + next))
            }
        };
        let id = session.id.clone();
        self.forking.insert(id.clone());
        let request = self.client.fork_session(&id, before, None);
        self.expect(request, "The session was not forked");
        true
    }

    /// Starts editing the prompt at item `prompt` of the active session
    /// and returns its text for the composer, which holds `draft`. The next
    /// prompt sent there takes its place. An external agent cannot go back,
    /// so its session only gets the text. `None` while an edited prompt is
    /// still on its way.
    pub fn edit_prompt(&mut self, prompt: usize, draft: Draft) -> Option<Draft> {
        let session = self.active_session()?;
        let resent = self.resending.as_ref();
        if resent.is_some_and(|resend| resend.session == session.id) {
            return None;
        }
        let TranscriptItem::User { content, .. } = session.items.get(prompt)? else {
            return None;
        };
        let text = Draft::from_blocks(content);
        if session.external_agent.is_none() {
            let (id, before) = (session.id.clone(), session.prompt_ref(prompt)?);
            let draft = match self.edits.remove(&id) {
                Some(edit) => edit.draft,
                None => draft,
            };
            let lookup = self.client.session_prompts(&id);
            self.expect(lookup, "Your earlier message cannot be replaced");
            let edit = PromptEdit {
                before,
                lookup,
                at: None,
                draft,
            };
            self.edits.insert(id, edit);
        }
        Some(text)
    }

    /// Goes on with the edit that `refused` was to end, in the session it
    /// belongs to.
    fn edit_again(&mut self, refused: Resend) {
        let Resend {
            session,
            prompt,
            mut edit,
            ..
        } = refused;
        edit.lookup = self.client.session_prompts(&session);
        if self.drafted.as_ref() == Some(&session) {
            self.refused_prompt = Some(prompt);
        } else {
            edit.draft = self.state().draft(&session).cloned().unwrap_or_default();
            self.client.set_draft(&session, prompt);
        }
        self.edits.insert(session, edit);
    }

    /// The edited prompt the host did not take, to show in the composer
    /// again. What the composer shows until then, `shown`, comes back once
    /// the edit is over. Call it before [`Self::follow_draft`].
    pub fn take_refused_prompt(&mut self, shown: impl FnOnce() -> Draft) -> Option<Draft> {
        let prompt = self.refused_prompt.take()?;
        let session = self.drafted.as_ref();
        let Some(edit) = session.and_then(|id| self.edits.get_mut(id)) else {
            return Some(prompt.above(shown()));
        };
        edit.draft = shown();
        Some(prompt)
    }

    /// Names the entry of the prompt being edited in `session`, or ends the
    /// edit when that prompt is no longer among its `prompts`.
    fn settle_edit(&mut self, session: &str, prompts: &[PastPrompt]) {
        let Some(edit) = self.edits.get_mut(session) else {
            return;
        };
        let found = match &edit.at {
            Some(at) => prompts.iter().position(|prompt| prompt.at == *at),
            None => find_prompt(prompts, &edit.before),
        };
        edit.at = found.map(|found| prompts[found].at.clone());
        if edit.at.is_none() {
            self.end_edit(session);
        }
    }

    /// Checks that the prompt being edited in `session` is still there,
    /// after its conversation was replaced.
    fn check_edit(&mut self, session: &str) {
        let Some(edit) = self.edits.get(session) else {
            return;
        };
        if edit.at.is_none() {
            self.end_edit(session);
            return;
        }
        let lookup = self.client.session_prompts(session);
        if let Some(edit) = self.edits.get_mut(session) {
            edit.lookup = lookup;
        }
    }

    /// Ends the edit in `session` because its prompt cannot be found, and
    /// puts what the composer held before above the edited text.
    fn end_edit(&mut self, session: &str) {
        let Some(edit) = self.edits.remove(session) else {
            return;
        };
        self.put_above(session, edit.draft);
        self.note(
            NoticeTone::Info,
            "kage cannot find the message you were editing any more. Sending adds a new one.",
        );
    }

    /// The prompt of the active session with `newer` later ones, where the
    /// same words count once and images without words not at all.
    #[must_use]
    pub fn sent_prompt(&self, newer: usize) -> Option<Draft> {
        let mut seen = HashSet::new();
        let items = self.active_session()?.items.iter().rev();
        items
            .filter_map(|item| match item {
                TranscriptItem::User { content, .. } => Some(content),
                _ => None,
            })
            .filter(|content| {
                let words: Vec<&str> = content.iter().filter_map(ContentBlock::as_text).collect();
                words.iter().any(|part| !part.trim().is_empty()) && seen.insert(words)
            })
            .nth(newer)
            .map(|content| Draft::from_blocks(content))
    }

    /// The session whose draft the composer shows, `None` for the welcome
    /// pane.
    #[must_use]
    pub fn drafted(&self) -> Option<&str> {
        self.drafted.as_deref()
    }

    /// Whether the next prompt sent to the active session takes the place
    /// of an earlier one.
    #[must_use]
    pub fn edits_prompt(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|id| self.edits.contains_key(id))
    }

    /// Stops editing an earlier prompt of the active session and returns
    /// what the composer held before.
    pub fn cancel_edit(&mut self) -> Option<Draft> {
        let edit = self.edits.remove(self.active.as_ref()?)?;
        Some(edit.draft)
    }

    /// Takes the conversation of the active session back to before the
    /// prompt being edited, and sends `prompt` in its place. The files stay
    /// as they are. Returns what the composer held before the edit, or
    /// `None` when that cannot be done yet, which the user is told.
    pub fn resend(&mut self, prompt: Draft) -> Option<Draft> {
        let running = self.active_session().is_some_and(Session::in_flight);
        if running || self.resending.is_some() {
            self.note(
                NoticeTone::Info,
                "Stop the run first, then send this to replace your earlier message.",
            );
            return None;
        }
        let session = self.active.clone()?;
        let Some(at) = self.edits.get(&session)?.at.clone() else {
            self.note(
                NoticeTone::Info,
                "kage is still looking up your earlier message. Send this again in a moment.",
            );
            return None;
        };
        let mut edit = self.edits.remove(&session)?;
        let request = self.client.rewind_session(
            &session,
            None,
            Some(at),
            RewindWhat::Conversation,
            ChangedFiles::Ask,
        );
        self.expect(request, "The conversation did not go back");
        let earlier = std::mem::take(&mut edit.draft);
        self.resending = Some(Resend {
            request,
            session,
            prompt,
            edit,
        });
        Some(earlier)
    }

    /// Starts asking about a rewind of the active session to just before
    /// the prompt at item `prompt`, and asks the host which files it can
    /// put back.
    pub fn ask_rewind(&mut self, prompt: usize) {
        self.rewind = None;
        self.rewind_asks = false;
        let asked = self
            .active_session()
            .filter(|_| self.active_external_agent().is_none())
            .and_then(|session| Some((session.id.clone(), session.prompt_ref(prompt)?)));
        if let Some((session, before)) = asked {
            let request = self.client.session_prompts(&session);
            self.expect(request, "The messages could not be listed");
            self.rewind = Some(RewindAsk {
                session,
                before,
                files: Vec::new(),
                what: RewindWhat::Both,
                changed: Vec::new(),
            });
        }
    }

    /// What the rewind dialog of the active session asks about.
    #[must_use]
    pub fn rewind_ask(&self) -> Option<&RewindAsk> {
        self.rewind
            .as_ref()
            .filter(|ask| self.active.as_ref() == Some(&ask.session))
    }

    /// A number that changes when the host said something new about
    /// [`Self::rewind_ask`].
    #[must_use]
    pub fn rewind_rev(&self) -> u64 {
        self.rewind_rev
    }

    /// Whether files that changed since stopped a rewind, once per time.
    pub fn take_rewind_asks(&mut self) -> bool {
        std::mem::take(&mut self.rewind_asks) && self.rewind_ask().is_some()
    }

    /// Finds the files of the prompts the asked rewind drops.
    fn settle_prompts(&mut self, session: &str, prompts: &[PastPrompt]) {
        let Some(ask) = self.rewind.as_mut().filter(|ask| ask.session == session) else {
            return;
        };
        let files: BTreeSet<&String> = find_prompt(prompts, &ask.before)
            .map_or(&[][..], |first| &prompts[first..])
            .iter()
            .flat_map(|prompt| &prompt.files)
            .collect();
        ask.files = files.into_iter().cloned().collect();
        self.rewind_rev += 1;
    }

    /// Rewinds the active session to just before the prompt at item
    /// `prompt`. Of the conversation, the prompt and what followed leave,
    /// and the prompt text comes back to the composer once the engine
    /// answers. Of the files, those the turns from the prompt on changed
    /// go back, and `changed` says what happens to the ones that changed
    /// since. Refused while a run is in flight. Reports whether a request
    /// went out.
    pub fn rewind(&mut self, prompt: usize, what: RewindWhat, changed: ChangedFiles) -> bool {
        if self.refuse_external() {
            return false;
        }
        let Some(session) = self.active_session() else {
            return false;
        };
        if session.in_flight() {
            return false;
        }
        let Some(before) = session.prompt_ref(prompt) else {
            return false;
        };
        let id = session.id.clone();
        let edits = self
            .put_back
            .edits(self.state(), session, &session.items[prompt..]);
        let request = self
            .client
            .rewind_session(&id, Some(before), None, what, changed);
        if what != RewindWhat::Conversation {
            self.rewinding = Some((request, edits));
        }
        self.expect(request, "The conversation did not go back");
        true
    }

    /// Opens the copy a fork made, refreshing the directory so it nests
    /// under its source.
    fn open_fork(&mut self, from: &str, to: &str) {
        self.forking.remove(from);
        self.forked.insert(to.to_owned(), from.to_owned());
        self.client.list_sessions(None, None);
        let cwd = self
            .state()
            .session(from)
            .and_then(|session| session.cwd.clone())
            .unwrap_or_else(|| self.cwd.clone());
        self.load(to, &cwd, false);
        self.unread.remove(to);
        self.leave_active();
        self.leave_opening();
        self.active = Some(to.to_owned());
    }

    /// Announces a fork once its copy opened.
    fn settle_fork(&mut self, id: &str) {
        if !self
            .state()
            .session(id)
            .is_some_and(|session| session.opened)
        {
            return;
        }
        let Some(from) = self.forked.remove(id) else {
            return;
        };
        let source = self.display_title(&from);
        self.notes.push(Note::new(
            NoticeTone::Success,
            format!("Forked \"{source}\""),
        ));
    }

    /// Puts the prompt a rewind dropped back into the composer of `session`.
    fn settle_prompt(&mut self, session: &str, prompt: &[kage_client::wire::ContentBlock]) {
        self.put_above(session, Draft::from_blocks(prompt));
        self.notes
            .push(Note::new(NoticeTone::Success, "Rewound".to_owned()));
    }

    /// Names the active session. Blank titles are ignored. Reports
    /// whether a request went out.
    pub fn rename(&mut self, title: &str) -> bool {
        let title = title.trim();
        let Some(id) = self.active.clone().filter(|_| !title.is_empty()) else {
            return false;
        };
        if self.refuse_external() {
            return false;
        }
        let request = self.client.rename_session(&id, title);
        self.expect(request, "The session was not renamed");
        true
    }

    /// Summarizes the active session's older turns now. Refused while a
    /// run is in flight. Reports whether a request went out.
    pub fn compact(&mut self) -> bool {
        if self.refuse_external() {
            return false;
        }
        let Some(session) = self.active_session() else {
            return false;
        };
        if session.in_flight() {
            return false;
        }
        let id = session.id.clone();
        let request = self.client.compact_session(&id);
        self.expect(request, "The conversation was not compacted");
        true
    }

    /// Asks for the active session as Markdown; the text arrives as
    /// [`Change::Exported`]. Reports whether a request went out.
    pub fn export(&mut self) -> bool {
        let Some(id) = self.active.clone() else {
            return false;
        };
        if self.refuse_external() {
            return false;
        }
        let request = self.client.export_session(&id);
        self.expect(request, "The conversation was not exported");
        true
    }

    /// The exported conversation to save, with the name to offer for its
    /// file, once.
    pub fn take_exported(&mut self) -> Option<(String, String)> {
        self.exported.take()
    }

    /// Releases the active session and shows the welcome pane. The
    /// session stays recorded and listed.
    pub fn close_active(&mut self) {
        let Some(id) = self.active.clone() else {
            return;
        };
        let request = self.client.close_session(&id);
        self.expect(request, "The session was not closed");
        self.client.list_sessions(None, None);
        self.show_welcome();
    }

    /// The session `id` was forked from, as the directory lists it.
    #[must_use]
    pub fn fork_parent(&self, id: &str) -> Option<&str> {
        self.state()
            .directory
            .iter()
            .find(|info| info.session_id == id)?
            .meta
            .as_ref()?
            .kage
            .as_ref()?
            .parent_session_id
            .as_deref()
    }

    /// Asks for the configuration snapshot, the models and the themes once
    /// per connection, after the handshake, so settings kept in
    /// kage.config.stav such as the System theme picks apply from the
    /// start and the model picker knows every model. Options that could not
    /// be read before are asked for again. A recording is never asked.
    pub fn ask_at_boot(&mut self) {
        if self.replay || self.boot_asked || self.state().capabilities.is_none() {
            return;
        }
        self.boot_asked = true;
        self.ask_config();
        self.ask_models();
        self.ask_themes();
        if self.options_error.is_some() {
            self.ask_engine_options();
        }
    }

    /// Asks the engine for its configuration snapshot, read for the
    /// active session's directory; the answer replaces
    /// [`Store::config`].
    pub fn ask_config(&mut self) {
        self.request_config();
    }

    /// [`Store::ask_config`], returning the id of the request.
    fn request_config(&mut self) -> u64 {
        let request = match self.active.clone() {
            Some(id) => self.client.config_get_for(&id),
            None => self.client.config_get(),
        };
        self.wait(request, Wait::Config)
    }

    /// Asks the engine for the models it can run; the answer lands in
    /// [`Store::models`].
    pub fn ask_models(&mut self) {
        self.client.models_list();
    }

    /// The models the engine can run, by provider, once asked.
    #[must_use]
    pub fn models(&self) -> Option<&[kage_client::wire::ModelProvider]> {
        self.models.as_deref()
    }

    /// Stars `model` in the model picker, or unstars it.
    pub fn toggle_star(&mut self, model: &str) {
        self.update_prefs(|prefs| {
            if !prefs.starred_models.remove(model) {
                prefs.starred_models.insert(model.to_owned());
            }
        });
    }

    /// Asks the engine for its options, read for the active session's
    /// directory; the answer replaces [`Store::engine_options`].
    pub fn ask_engine_options(&mut self) {
        let request = match self.active.clone() {
            Some(id) => self.client.options_list_for(&id),
            None => self.client.options_list(),
        };
        self.wait(request, Wait::EngineOptions);
    }

    /// Moves when kage refused to save an engine option.
    #[must_use]
    pub fn options_rev(&self) -> u64 {
        self.options_rev
    }

    /// Why the settings could not be read the last time, if so. An answer
    /// to the next [`Store::ask_settings`] clears it.
    #[must_use]
    pub fn settings_error(&self) -> Option<&str> {
        self.config_error
            .as_deref()
            .or(self.options_error.as_deref())
    }

    /// Asks for everything the settings show: the configuration, the models
    /// and the options of the engine.
    pub fn ask_settings(&mut self) {
        self.ask_config();
        self.ask_models();
        self.ask_engine_options();
    }

    /// Reads the configuration again after it changed, and the engine
    /// options once something asked for them, also when that failed.
    fn read_settings_again(&mut self) {
        self.ask_config();
        if self.engine_options.is_some() || self.options_error.is_some() {
            self.ask_engine_options();
        }
    }

    /// The engine options as the engine last answered.
    #[must_use]
    pub fn engine_options(&self) -> Option<&[kage_client::wire::OptionEntry]> {
        self.engine_options.as_deref()
    }

    /// Stores engine option `name` in the user config, or goes back to its
    /// default with a null `value`; the answer refreshes
    /// [`Store::engine_options`], a refusal toasts.
    pub fn set_engine_option(&mut self, name: &str, value: serde_json::Value) {
        let id = self.client.set_engine_option(name, value);
        self.wait(id, Wait::EngineOption);
    }

    /// Whether the engine answered every [`Store::set_engine_option`], so
    /// [`Store::engine_options`] is not behind what the user picked.
    #[must_use]
    pub fn options_settled(&self) -> bool {
        let mut waiting = self.waiting.values();
        !waiting.any(|wait| matches!(wait, Wait::EngineOption))
    }

    /// Replaces the user config entry at `path` with `value`, or removes
    /// it when `value` is `None`. The answer refreshes
    /// [`Store::config`], and a refusal is a note for the user.
    pub fn config_set(&mut self, path: &[&str], value: Option<serde_json::Value>) {
        let request = self.client.config_set(self.active.as_deref(), path, value);
        self.wait(request, Wait::Setting);
    }

    /// Puts `entries` on the user's own list at `path`, or takes them off
    /// it when `on` is false. Lists are changed this way and never written
    /// whole, because [`Store::config`] also holds what a project adds. It
    /// is answered like [`Store::config_set`].
    pub fn config_list(&mut self, path: &[&str], entries: &[String], on: bool) {
        let active = self.active.as_deref();
        let request = self.client.config_list(active, path, entries, on);
        self.wait(request, Wait::Setting);
    }

    /// Saves `mode` as the one new sessions start in.
    pub fn set_starting_mode(&mut self, mode: String) {
        let (path, mode) = (["permissions", "mode"], Some(mode.into()));
        let request = self.client.config_set(self.active.as_deref(), &path, mode);
        self.mode_write = Some(request);
        self.wait(request, Wait::Setting);
    }

    /// Whether the engine answered every change of the user config, so
    /// [`Store::config`] is not behind what the user picked.
    #[must_use]
    pub fn config_settled(&self) -> bool {
        let mut waiting = self.waiting.values();
        !waiting.any(|wait| matches!(wait, Wait::Setting))
    }

    /// Whether what a new session starts with shows the last
    /// [`Store::set_starting_mode`].
    #[must_use]
    pub fn starting_mode_settled(&self) -> bool {
        self.mode_write.is_none()
    }

    /// Has the settings wait for the answer to `request`, which is returned.
    /// Everything they wait for goes through here, so that an answer, a
    /// refusal or a lost link ends it. Without a link `request` is not sent,
    /// and fails at once.
    fn wait(&mut self, request: u64, wait: Wait) -> u64 {
        if self.connect.is_connected() {
            self.waiting.insert(request, wait);
        } else {
            self.client.unsend(request);
            self.refuse(request, wait, &self.no_link());
        }
        request
    }

    /// Why a request of the settings fails without a link.
    fn no_link(&self) -> kage_client::RpcError {
        let why = if self.had_link {
            "The connection was lost"
        } else {
            "There is no connection yet"
        };
        kage_client::RpcError::new(-32000, why)
    }

    /// Ends everything the settings wait for, as the link that would have
    /// brought the answers is gone.
    fn end_waits(&mut self) {
        for (request, wait) in std::mem::take(&mut self.waiting) {
            self.refuse(request, wait, &self.no_link());
        }
        self.mode_write = None;
    }

    /// Tells what waited for `request` that it failed with `error`.
    fn refuse(&mut self, request: u64, wait: Wait, error: &kage_client::RpcError) {
        let why = error.message.clone();
        match wait {
            Wait::Form { form, .. } => {
                if self.left_writes.remove(&form) {
                    self.say_failed("The settings were not saved", &why);
                }
                self.writes.insert(form, Err(why));
            }
            Wait::Setting => {
                self.mode_write.take_if(|write| *write == request);
                self.say_failed("The setting was not saved", &why);
            }
            Wait::EngineOption => self.say_failed("The setting was not saved", &why),
            Wait::Shortcut => {
                self.shortcuts_rev += 1;
                self.say_failed("The shortcut was not saved", &why);
            }
            Wait::Noted(failed) => self.say_failed(failed, &why),
            Wait::Config => {
                let news = self.config_error.as_ref() != Some(&why);
                if news && self.connect.is_connected() {
                    self.say_failed("The settings could not be read", &why);
                }
                self.config_error = Some(why);
            }
            Wait::EngineOptions => self.options_error = Some(why),
            Wait::Test => {
                let failed = kage_client::wire::ConfigTestResult {
                    message: why,
                    ..Default::default()
                };
                self.tests.insert(request, failed);
            }
            Wait::Directory => {
                self.directories.insert(request, Err(why));
            }
            Wait::Folders => {
                self.folders.insert(request, Err(why));
            }
            Wait::Trust { approved, .. } => {
                if approved {
                    self.say_failed("The project was not trusted", &why);
                }
            }
            Wait::Registry => {
                self.registry_reads.insert(request, Err(why));
            }
            Wait::Install => {
                self.registry_installs.insert(request, Err(error.clone()));
            }
        }
    }

    /// Notes that something the user asked for failed: `failed` starts the
    /// sentence and `why` ends it.
    fn say_failed(&mut self, failed: &str, why: &str) {
        self.note(NoticeTone::Error, format!("{failed}: {why}"));
        self.options_rev += 1;
    }

    /// Writes the user config like [`Store::config_set`], for a form that
    /// says itself what became of it: [`Store::write_outcome`] reports it
    /// under the returned id.
    pub fn config_submit(&mut self, path: &[&str], value: Option<serde_json::Value>) -> u64 {
        self.write_form(path, value, None)
    }

    fn write_form(
        &mut self,
        path: &[&str],
        value: Option<serde_json::Value>,
        key: Option<(String, Option<String>)>,
    ) -> u64 {
        let form = self.client.config_set(self.active.as_deref(), path, value);
        self.wait(form, Wait::Form { form, key })
    }

    /// Goes on with what `form` saves, now that a step of it landed: with
    /// `key`, or else with the end.
    fn go_on_saving(&mut self, form: u64, key: Option<(String, Option<String>)>) {
        if let Some((provider, key)) = key {
            let request = self.client.auth_set(&provider, key);
            self.wait(request, Wait::Form { form, key: None });
        } else {
            self.left_writes.remove(&form);
            self.writes.insert(form, Ok(()));
        }
    }

    /// Writes the user config like [`Store::config_submit`]. Once that
    /// landed, and not before, it saves `key` as `provider`'s API key, or
    /// removes the saved one when `key` is `None`. The write has landed
    /// when [`Store::config`] shows both.
    pub fn provider_submit(
        &mut self,
        path: &[&str],
        value: Option<serde_json::Value>,
        provider: &str,
        key: Option<String>,
    ) -> u64 {
        self.write_form(path, value, Some((provider.to_owned(), key)))
    }

    /// The keys as the host last sent them, or the built-in ones.
    #[must_use]
    pub fn shortcuts(&self) -> &Shortcuts {
        &self.shortcuts
    }

    /// Moves when the host sent other keys, or refused to save some.
    #[must_use]
    pub fn shortcuts_rev(&self) -> u64 {
        self.shortcuts_rev
    }

    fn read_shortcuts(&mut self) {
        let sent = self.package_ui().and_then(Shortcuts::from_host);
        if let Some(sent) = sent.filter(|sent| *sent != self.shortcuts) {
            self.shortcuts = sent;
            self.shortcuts_rev += 1;
        }
    }

    /// Saves changes of the user's key bindings: each key with what it
    /// runs from now on, or `None` to free it.
    pub fn save_shortcuts(&mut self, edits: &[(Key, Option<String>)]) {
        for (key, rhs) in edits {
            let path = ["keybindings", "bindings", &key.to_string()];
            let value = rhs.clone().map(serde_json::Value::from);
            let request = self.client.config_set(self.active.as_deref(), &path, value);
            self.wait(request, Wait::Shortcut);
        }
    }

    /// Whether the config write `id` of [`Store::config_submit`] landed,
    /// once the engine answered: the engine's refusal on failure.
    #[must_use]
    pub fn write_outcome(&self, id: u64) -> Option<&Result<(), String>> {
        self.writes.get(&id)
    }

    /// Makes a note say when the write `id` fails, because its form does not
    /// say it any more.
    pub fn leave_write(&mut self, id: u64) {
        if !self.writes.contains_key(&id) {
            self.left_writes.insert(id);
        }
    }

    /// Asks the engine to list `provider`'s models; the answer lands
    /// under the returned id in [`Store::test_result`].
    pub fn config_test(&mut self, provider: kage_client::wire::ProviderProbe) -> u64 {
        let id = self.client.config_test(provider);
        self.wait(id, Wait::Test)
    }

    /// Asks the engine to connect to an MCP server or start an ACP
    /// agent; the answer lands under the returned id in
    /// [`Store::test_result`].
    pub fn config_probe(&mut self, request: &kage_client::wire::ConfigTestRequest) -> u64 {
        let id = self.client.test(request);
        self.wait(id, Wait::Test)
    }

    /// Asks the engine for a provider directory: models.dev without
    /// `url`. The answer lands under the returned id in
    /// [`Store::directory`].
    pub fn ask_directory(&mut self, url: Option<&str>, api_key: Option<&str>) -> u64 {
        let id = self.client.providers_directory(url, api_key);
        self.wait(id, Wait::Directory)
    }

    /// Asks the engine for the folders inside `path`, the home folder
    /// without one. The answer lands under the returned id in
    /// [`Store::folders`].
    pub fn ask_folders(&mut self, path: Option<&str>) -> u64 {
        let id = self.client.folders(path);
        self.wait(id, Wait::Folders)
    }

    /// Asks what the project in view wants to be trusted with, when another
    /// project or session came into view or something changed. The pump
    /// calls this after every change to the store.
    pub fn follow_trust(&mut self) {
        if !self.boot_asked {
            return;
        }
        let Some(cwd) = self.trust_dir().map(str::to_owned) else {
            return;
        };
        if self.trust.needs_asking(self.active.as_deref(), &cwd) {
            let id = self.client.trust(&cwd, None);
            self.wait(
                id,
                Wait::Trust {
                    cwd,
                    approved: false,
                },
            );
        }
    }

    /// The directory of the project in view, unless an external agent, which
    /// reads no settings of kage, works there.
    fn trust_dir(&self) -> Option<&str> {
        if self.composer_agent().is_some() {
            return None;
        }
        self.active_session()
            .and_then(|session| session.cwd.as_deref())
            .filter(|cwd| !cwd.is_empty())
            .or_else(|| self.session_dir())
    }

    /// What the project in view asks to be trusted with, unless the user
    /// put it off.
    #[must_use]
    pub fn trust_ask(&self) -> Option<&TrustAsk> {
        self.trust.of(self.trust_dir()?)
    }

    /// Trusts a project with `read`, which the user read. If the project
    /// asks for something else by now, that shows next.
    pub fn approve_trust(&mut self, read: &TrustAsk) {
        let id = self.client.trust(&read.cwd, Some(&read.asks.digest));
        self.wait(
            id,
            Wait::Trust {
                cwd: read.cwd.clone(),
                approved: true,
            },
        );
    }

    /// Hides `ask` until its project changes or the next start.
    pub fn put_off_trust(&mut self, ask: &TrustAsk) {
        self.trust.put_off(&ask.asks.digest);
    }

    /// The answer to folder listing `id`, once it arrived.
    #[must_use]
    pub fn folders(&self, id: u64) -> Option<&FoldersRead> {
        self.folders.get(&id)
    }

    /// The answer to directory read `id`, once it arrived.
    #[must_use]
    pub fn directory(&self, id: u64) -> Option<&DirectoryRead> {
        self.directories.get(&id)
    }

    /// Removes the installed plugin `name`.
    pub fn remove_plugin(&mut self, name: &str) {
        let request = self.client.plugin_remove(name);
        self.wait(request, Wait::Noted("The plugin was not removed"));
    }

    /// Asks the engine for the plugin registry's packages; `refresh`
    /// fetches the index again. The answer lands under the returned id
    /// in [`Store::registry`].
    pub fn ask_registry(&mut self, refresh: bool) -> u64 {
        let id = self.client.registry_search("", refresh);
        self.wait(id, Wait::Registry)
    }

    /// The answer to registry read `id`, once it arrived.
    #[must_use]
    pub fn registry(&self, id: u64) -> Option<&RegistryRead> {
        self.registry_reads.get(&id)
    }

    /// Installs package `name` from the plugin registry, its newest
    /// release that fits; `force` replaces what is in the way. The
    /// answer lands under the returned id in [`Store::registry_install`],
    /// and the config snapshot refreshes.
    pub fn install_package(&mut self, name: &str, force: bool) -> u64 {
        let id = self.client.registry_install(name, None, force);
        self.wait(id, Wait::Install)
    }

    /// The answer to registry install `id`, once it arrived.
    #[must_use]
    pub fn registry_install(&self, id: u64) -> Option<&RegistryInstall> {
        self.registry_installs.get(&id)
    }

    /// The answer to provider test `id`, once it arrived. An engine that
    /// refused the test answers a failed result carrying its reason.
    #[must_use]
    pub fn test_result(&self, id: u64) -> Option<&kage_client::wire::ConfigTestResult> {
        self.tests.get(&id)
    }

    /// Saves `key` as `provider`'s API key in the engine's credential
    /// store, or removes it when `key` is `None`. The snapshot refreshes
    /// once the engine saved it.
    pub fn save_key(&mut self, provider: &str, key: Option<String>) {
        let request = self.client.auth_set(provider, key);
        self.wait(request, Wait::Noted("The key was not saved"));
    }

    /// The last configuration snapshot the engine answered with.
    #[must_use]
    pub fn config(&self) -> Option<&serde_json::Value> {
        self.config.as_ref()
    }

    /// Configured external agent names from the host's settings snapshot.
    #[must_use]
    pub fn external_agent_names(&self) -> Vec<String> {
        let Some(config) = &self.config else {
            return Vec::new();
        };
        let mine = config["acp"]["agents"].as_object().into_iter();
        let packaged = config["packageAgents"].as_array().into_iter();
        let mut names: Vec<String> = mine
            .flat_map(|agents| agents.keys().cloned())
            .chain(
                packaged
                    .flatten()
                    .filter_map(|name| name.as_str().map(str::to_owned)),
            )
            .collect();
        names.sort();
        names
    }

    /// The user themes on the engine's machine.
    #[must_use]
    pub fn themes(&self) -> &[kage_client::wire::UserTheme] {
        &self.themes
    }

    /// Asks the engine for its user themes, on connecting and each time the
    /// settings open.
    pub fn ask_themes(&mut self) {
        self.client.themes();
    }

    /// The theme the config names for a System choice on a dark or a
    /// light desktop (`ui.theme_dark` / `theme_light`), when it names
    /// one.
    #[must_use]
    pub fn system_theme(&self, dark: bool) -> Option<&str> {
        let key = if dark { "theme_dark" } else { "theme_light" };
        self.config.as_ref()?.get("ui")?.get(key)?.as_str()
    }

    /// Names `name` as the theme a System choice draws on a dark or a
    /// light desktop, or clears the pick back to the kage theme.
    pub fn set_system_theme(&mut self, dark: bool, name: Option<&str>) {
        let key = if dark { "theme_dark" } else { "theme_light" };
        self.config_set(&["ui", key], name.map(serde_json::Value::from));
    }

    /// The config options the composer shows for `id`: the active
    /// session's, or on the welcome pane the last session's, or before
    /// any the ones a new session opens with, with the choices held for
    /// the next session applied.
    #[must_use]
    pub fn composer_option(&self, id: &str) -> Option<SessionConfigOption> {
        if let Some(session) = self.active_session() {
            return session
                .config_options
                .iter()
                .find(|option| option.id == id)
                .cloned();
        }
        if id != "model" && self.composer_agent().is_some() {
            return None;
        }
        let mut option = self
            .prefs
            .template
            .iter()
            .filter(|option| option.id != "mode" && !self.lost_model(option))
            .chain(&self.state().agent_defaults)
            .find(|option| option.id == id)
            .cloned()?;
        if let Some((_, value)) = self.held.options.iter().find(|(held, _)| held == id) {
            option.current_value.clone_from(value);
        }
        if id == "model" && self.state().external_sessions {
            let agents = self.external_agent_names().into_iter();
            option
                .options
                .extend(agents.map(|name| SessionConfigSelectOption {
                    value: format!("acp:{name}"),
                    name,
                    description: Some("External ACP agents".to_owned()),
                }));
        }
        Some(option)
    }

    /// Whether the engine said that there is no model to talk to, nor an
    /// external agent.
    #[must_use]
    pub fn no_model(&self) -> bool {
        self.composer_option("model")
            .is_some_and(|option| option.options.is_empty())
            && self.models().is_none_or(<[_]>::is_empty)
    }

    /// Whether `option` holds a model no provider offers any more.
    fn lost_model(&self, option: &SessionConfigOption) -> bool {
        option.id == "model"
            && !option.current_value.starts_with("acp:")
            && self.models().is_some_and(|providers| {
                !providers
                    .iter()
                    .flat_map(|provider| &provider.models)
                    .any(|model| model.id == option.current_value)
            })
    }

    /// The slash commands the composer offers: the active session's, or
    /// on the welcome pane the last main session's.
    #[must_use]
    pub fn composer_commands(&self) -> &[serde_json::Value] {
        self.active
            .as_deref()
            .or(self.template_session.as_deref())
            .and_then(|id| self.state().session(id))
            .map_or(&[], |session| &session.commands)
    }

    /// Remembers the model and thinking options of session `id` for the
    /// welcome pane to offer. The permission mode is left out, so a new
    /// session starts in the configured one. What an external agent offers
    /// is its own and not for a session of kage.
    fn keep_template(&mut self, id: &str) {
        let Some(session) = self
            .state()
            .session(id)
            .filter(|s| s.opened && s.parent.is_none() && s.external_agent.is_none())
        else {
            return;
        };
        let mut template: Vec<SessionConfigOption> = session
            .config_options
            .iter()
            .filter(|option| matches!(option.id.as_str(), "model" | "thinking" | "swarm"))
            .cloned()
            .collect();
        for option in &mut template {
            if option.id == "swarm" {
                option.current_value = "off".to_owned();
            }
        }
        self.template_session = Some(id.to_owned());
        if !template.is_empty() {
            self.update_prefs(|prefs| prefs.template = template);
        }
    }

    /// The messages for the user since the last call, oldest first.
    pub fn take_notes(&mut self) -> Vec<Note> {
        std::mem::take(&mut self.notes)
    }

    /// Adds `note` to the conversation of the active session, once the
    /// answer that streams there is complete. Reports whether a session is
    /// open to take it.
    pub fn keep_note(&mut self, note: Note) -> bool {
        let Some(id) = self.active.clone() else {
            return false;
        };
        self.kept_notes.push((id, note));
        self.settle_kept_notes();
        true
    }

    /// Moves the kept notes into their conversations. A session whose last
    /// item is text of a running turn keeps waiting, because a message in
    /// the middle would split that text in two.
    fn settle_kept_notes(&mut self) {
        for (id, note) in std::mem::take(&mut self.kept_notes) {
            let streams = self.state().session(&id).is_some_and(|session| {
                session.in_flight()
                    && matches!(
                        session.items.last(),
                        Some(TranscriptItem::Assistant { .. } | TranscriptItem::Thinking { .. })
                    )
            });
            if streams {
                self.kept_notes.push((id, note));
            } else {
                self.client.add_notice(&id, note.tone, note.text);
            }
        }
    }

    /// Adds why the last prompt of session `id` was refused, unless the run
    /// it started told already.
    fn say_refused(&mut self, id: &str, why: &str) {
        let why = kage_client::wire::sentence(why);
        let told = self.state().session(id).is_some_and(|session| {
            let since_prompt = session.items.iter().rev();
            since_prompt
                .take_while(|item| !matches!(item, TranscriptItem::User { .. }))
                .any(|item| matches!(item, TranscriptItem::Notice { text, .. } if *text == why))
        });
        if !told {
            self.client.add_notice(id, NoticeTone::Error, why);
        }
    }

    /// Has the failure of `request` say `failed`, the start of a sentence
    /// that the reason ends.
    fn expect(&mut self, request: u64, failed: &'static str) {
        self.asked.insert(request, failed);
    }

    /// Queues a message for the user. An error and a long message stay in
    /// the conversation, and any other shows for a moment.
    pub fn note(&mut self, tone: NoticeTone, text: impl Into<String>) {
        self.notes.push(Note::new(tone, text.into()));
    }

    /// The title session `id` shows under, from its state or the
    /// directory.
    #[must_use]
    pub fn session_title(&self, id: &str) -> Option<&str> {
        self.state()
            .session(id)
            .and_then(|session| session.title.as_deref())
            .or_else(|| {
                self.state()
                    .directory
                    .iter()
                    .find(|info| info.session_id == id)?
                    .title
                    .as_deref()
            })
    }

    /// The name session `id` shows under: its title, else its first
    /// prompt until the engine titles it, else "untitled session". While
    /// the loaded items do not reach back to the session's start, the
    /// first prompt is the one seen when the session last let go of its
    /// transcript, so the name holds across a window brought back.
    #[must_use]
    pub fn display_title(&self, id: &str) -> String {
        if let Some(title) = self.session_title(id) {
            return title.to_owned();
        }
        if self
            .state()
            .session(id)
            .is_some_and(|session| session.unloaded || session.older.is_some())
            && let Some(name) = self.prompt_names.get(id)
        {
            return name.clone();
        }
        self.state()
            .session(id)
            .and_then(|session| {
                session.items.iter().find_map(|item| match item {
                    TranscriptItem::User { content, .. } => {
                        content.iter().find_map(ContentBlock::as_text)
                    }
                    _ => None,
                })
            })
            .map(|text| {
                let line = text.lines().next().unwrap_or_default().trim();
                let mut short: String = line.chars().take(60).collect();
                if line.chars().count() > 60 {
                    short.push('\u{2026}');
                }
                short
            })
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| UNTITLED.to_owned())
    }

    /// Pins session `id` to the top of the sidebar, or unpins it.
    pub fn toggle_pin(&mut self, id: &str) {
        self.update_prefs(|prefs| {
            if !prefs.pinned.remove(id) {
                prefs.pinned.insert(id.to_owned());
            }
        });
    }

    /// Takes session `id` out of the sidebar until it is restored; the
    /// welcome shows when it was the active one. The message that says
    /// so restores it on click.
    pub fn archive(&mut self, id: &str) {
        let title = self.display_title(id);
        self.update_prefs(|prefs| {
            prefs.archived.insert(id.to_owned());
        });
        if self.active.as_deref() == Some(id) {
            self.show_welcome();
        }
        self.notes.push(Note {
            tone: NoticeTone::Info,
            text: format!("Archived \"{title}\""),
            stays: false,
            undo_archive: Some(id.to_owned()),
        });
    }

    /// Brings archived session `id` back to the sidebar.
    pub fn restore(&mut self, id: &str) {
        self.update_prefs(|prefs| {
            prefs.archived.remove(id);
        });
    }

    /// Deletes the recorded session `id` for good. One that is open here is
    /// closed first, and one that works stays. What keeps a session from
    /// being deleted comes back as a note.
    pub fn delete_session(&mut self, id: &str) {
        let session = self.state().session(id);
        if session.is_some_and(|session| session.running || session.in_run) {
            let title = self.display_title(id);
            self.note(
                NoticeTone::Warn,
                format!("\"{title}\" is working. Stop it before you delete it."),
            );
            return;
        }
        let opened = session.is_some_and(|session| session.opened);
        if self.active.as_deref() == Some(id) {
            self.show_welcome();
        }
        if opened {
            let request = self.client.close_session(id);
            self.closing.insert(request, id.to_owned());
        } else {
            let request = self.client.delete_session(id);
            self.deleting.insert(request, id.to_owned());
        }
    }

    /// Takes the next step of a deletion `request` was part of: the session
    /// it closed is deleted now, and a deletion that failed with `failure`
    /// says so.
    fn go_on_deleting(&mut self, request: u64, failure: Option<&str>) {
        if let Some(id) = self.closing.remove(&request) {
            let request = self.client.delete_session(&id);
            self.deleting.insert(request, id);
        }
        let Some(id) = self.deleting.remove(&request) else {
            return;
        };
        if let Some(why) = failure {
            let title = self.display_title(&id);
            self.note(
                NoticeTone::Error,
                format!("\"{title}\" was not deleted: {why}"),
            );
        }
    }

    /// Forgets that session `id`, which is gone, was archived or pinned.
    fn forget_marks(&mut self, id: &str) {
        if self.prefs.archived.contains(id) || self.prefs.pinned.contains(id) {
            self.update_prefs(|prefs| {
                prefs.archived.remove(id);
                prefs.pinned.remove(id);
            });
        }
    }

    /// Answers the open permission ask of `session`, by request id.
    /// Reports whether the ask was found and the answer queued.
    pub fn reply_permission(
        &mut self,
        session: &str,
        request_id: RequestId,
        decision: &kage_client::PermissionDecision,
    ) -> bool {
        !self
            .client
            .reply_permission(session, request_id, decision)
            .is_empty()
    }

    /// Follows the active session with the composer: when another one, or
    /// the welcome pane, is on screen than the last time, `shown`, the draft
    /// the composer shows, is kept for the one that was left, and the draft
    /// of the new one is returned. Text typed on the welcome pane while its
    /// session opened stays where it is.
    pub fn follow_draft(&mut self, shown: impl FnOnce() -> Draft) -> Option<Draft> {
        if self.drafted == self.active {
            return None;
        }
        let left = std::mem::replace(&mut self.drafted, self.active.clone());
        let opened = self.opened.take();
        if left.is_none() && opened == self.active {
            return None;
        }
        self.keep_draft(left.as_deref(), shown());
        Some(match &self.active {
            Some(id) => self.state().draft(id).cloned().unwrap_or_default(),
            None => std::mem::take(&mut self.welcome_draft),
        })
    }

    /// The draft kept for `session`, or for the welcome pane, while the
    /// composer shows another one.
    #[must_use]
    pub fn kept_draft(&self, session: Option<&str>) -> Draft {
        match session {
            Some(id) => self.state().draft(id).cloned().unwrap_or_default(),
            None => self.welcome_draft.clone(),
        }
    }

    /// Keeps `draft` for `session`, or for the welcome pane, until the
    /// composer shows it.
    pub fn keep_draft(&mut self, session: Option<&str>, draft: Draft) {
        match session {
            Some(id) => {
                self.client.set_draft(id, draft);
            }
            None => self.welcome_draft = draft,
        }
    }

    /// Why the active session is read-only here, when another kage
    /// process records it.
    #[must_use]
    pub fn active_read_only(&self) -> Option<&str> {
        self.active_session()?.read_only.as_deref()
    }

    /// The external ACP agent that owns the active session, if any.
    pub fn active_external_agent(&self) -> Option<&str> {
        self.active_session()?.external_agent.as_deref()
    }

    /// The external agent that gets the next prompt: the one of the active
    /// session, or the one picked for the next session.
    #[must_use]
    pub fn composer_agent(&self) -> Option<&str> {
        if self.active.is_some() {
            return self.active_external_agent();
        }
        let (_, model) = self.held.options.iter().find(|(id, _)| id == "model")?;
        model.strip_prefix("acp:")
    }

    /// Says that the agent of an external session owns its history and
    /// files, so that kage cannot change them.
    fn refuse_external(&mut self) -> bool {
        let Some(agent) = self.active_external_agent().map(str::to_owned) else {
            return false;
        };
        self.note(
            NoticeTone::Warn,
            format!("{agent} is an external agent. It keeps its own history, files and settings, so kage cannot do this here."),
        );
        true
    }

    /// Whether the active session is read-only here, saying why when it
    /// is: another kage process records it and owns its settings.
    fn refuse_read_only(&mut self) -> bool {
        let Some(reason) = self.active_read_only().map(str::to_owned) else {
            return false;
        };
        self.note(NoticeTone::Warn, reason);
        true
    }

    /// Sets one config option of the active session, by option id. An
    /// external agent takes those it offers itself. Reports whether a
    /// session is open to carry it.
    pub fn set_option(&mut self, id: &str, value: &str) -> bool {
        let Some(session) = self.active.clone() else {
            self.hold_option(id, value);
            return true;
        };
        let offered = self.composer_option(id).is_some();
        if (!offered && self.refuse_external()) || self.refuse_read_only() {
            return false;
        }
        if id == "model" && value.starts_with("acp:") {
            self.note(NoticeTone::Warn, "An external agent must be selected on the new session screen. A session's backend cannot be changed.");
            return false;
        }
        if id == "mode" && value != PLAN_MODE {
            self.permissions.insert(session.clone(), value.to_owned());
        }
        let (request, _) = self.client.set_config_option(&session, id, value);
        self.expect(request, "The setting was not changed");
        true
    }

    /// Answers the active session's plan review with the offered option
    /// `choice` names, exactly the id the ask offered. A revise carries
    /// its text through the client's feedback channel, and a reject turns
    /// plan mode off, which the answer alone does not. Reports whether an
    /// answer went out.
    pub fn review_plan(&mut self, choice: PlanChoice, revision: Option<&str>) -> bool {
        let Some(session_id) = self.active.clone() else {
            return false;
        };
        let Some(review) = self.active_session().and_then(plan_review) else {
            return false;
        };
        let offered = match choice {
            PlanChoice::Approve => review.approve,
            PlanChoice::Revise => review.revise,
            PlanChoice::Reject => review.reject,
        };
        let Some(option_id) = offered else {
            return false;
        };
        let decision = match revision.map(str::trim).filter(|text| !text.is_empty()) {
            Some(feedback) => kage_client::PermissionDecision::Feedback {
                option_id,
                feedback: feedback.to_owned(),
            },
            None => kage_client::PermissionDecision::Option(option_id),
        };
        let sent = !self
            .client
            .reply_permission(&session_id, review.request_id, &decision)
            .is_empty();
        if sent && choice == PlanChoice::Reject {
            self.exit_plan();
        }
        sent
    }

    /// Whether swarm cards draw the constellation.
    #[must_use]
    pub fn constellation(&self) -> bool {
        self.prefs.constellation
    }

    /// Starts from stored preferences.
    #[must_use]
    pub fn with_prefs(mut self, prefs: Prefs) -> Self {
        self.prefs = prefs;
        self
    }

    /// The client's own preferences.
    #[must_use]
    pub fn prefs(&self) -> &Prefs {
        &self.prefs
    }

    /// Changes the preferences. The shell stores the result, and the host
    /// is told of what it keeps, as soon as it can be. A client whose own
    /// preferences are still to be shared or dropped keeps a change to
    /// itself until the host has answered.
    pub fn update_prefs(&mut self, change: impl FnOnce(&mut Prefs)) {
        let before = self.prefs.clone();
        change(&mut self.prefs);
        if self.prefs == before {
            return;
        }
        self.prefs_rev += 1;
        if self.prefs.shared || self.host_prefs.is_some() {
            let change = PrefsChange::between(&before, &self.prefs);
            self.prefs.unsent.merge(change);
            self.send_prefs();
        }
    }

    /// Sends the host the changes it has not confirmed, each setting on
    /// its own and the marks together. While earlier ones are in flight
    /// they wait, because the host may handle requests in any order.
    fn send_prefs(&mut self) {
        if self.host_prefs.is_none() || !self.prefs_sent.is_empty() {
            return;
        }
        let PrefsChange { settings, marks } = self.prefs.unsent.clone();
        for (name, value) in settings {
            let path = ["desktop", name.as_str()];
            let id = self
                .client
                .config_set(self.active.as_deref(), &path, Some(value.clone()));
            let change = PrefsChange {
                settings: [(name, value)].into_iter().collect(),
                ..PrefsChange::default()
            };
            self.prefs_sent.insert(id, change);
        }
        if !marks.is_empty() {
            let id = self.client.marks_set(&marks);
            let change = PrefsChange {
                marks,
                ..PrefsChange::default()
            };
            self.prefs_sent.insert(id, change);
        }
    }

    /// Settles the preference change `request` sent, if it sent one. A
    /// refused change is reported and taken back, and the client's own
    /// preferences are asked about again on the next start.
    fn prefs_answered(&mut self, request: u64, refused: Option<&str>) {
        let Some(change) = self.prefs_sent.remove(&request) else {
            return;
        };
        if let Some(reason) = refused {
            self.prefs.unsent.settle(&change);
            self.prefs_rev += 1;
            self.sharing = false;
            self.note(
                NoticeTone::Error,
                format!("The preference was not saved: {reason}"),
            );
        } else {
            self.prefs_saved.merge(change);
        }
        if !self.prefs_sent.is_empty() {
            return;
        }
        let saved = std::mem::take(&mut self.prefs_saved);
        self.prefs.unsent.settle(&saved);
        self.prefs.shared |= std::mem::take(&mut self.sharing);
        self.prefs_rev += 1;
        if let Some(host) = self.host_prefs.clone() {
            self.follow_host_prefs(host.with(&saved));
        }
        self.send_prefs();
    }

    /// Forgets what the host said, as its connection is gone. Changes it
    /// has not confirmed stay in the preferences.
    fn leave_host_prefs(&mut self) {
        self.host_prefs = None;
        self.prefs_sent.clear();
        self.prefs_saved = PrefsChange::default();
        self.sharing = false;
    }

    /// Shows the preferences `host` keeps, with the changes it has not
    /// confirmed on top.
    fn follow_host_prefs(&mut self, host: HostPrefs) {
        let before = self.prefs.clone();
        let ahead = host.clone().with(&self.prefs.unsent);
        if !self.prefs.shared && self.share_asked.is_none() {
            let missing = ahead.missing(&self.prefs);
            self.prefs.shared = missing.is_empty();
            self.share_asked = Some(!missing.is_empty());
        }
        ahead.show_in(&mut self.prefs);
        if self.prefs != before {
            self.prefs_rev += 1;
        }
        self.host_prefs = Some(host);
        self.send_prefs();
    }

    /// What this client has that the host lacks, while the user is to say
    /// what becomes of it.
    #[must_use]
    pub fn share_offer(&self) -> Option<PrefsChange> {
        if self.share_asked != Some(true) {
            return None;
        }
        let ahead = self.host_prefs.clone()?.with(&self.prefs.unsent);
        Some(ahead.missing(&self.prefs)).filter(|missing| !missing.is_empty())
    }

    /// Answers [`Self::share_offer`]: `Some(true)` adds this client's own
    /// preferences to those of the host, `Some(false)` drops them, and
    /// `None` leaves the question for the next start.
    pub fn answer_share(&mut self, share: Option<bool>) {
        let offer = self.share_offer();
        self.share_asked = Some(false);
        match (share, offer) {
            (Some(true), Some(missing)) => {
                self.prefs.unsent.merge(missing);
                self.prefs_rev += 1;
                self.sharing = true;
                self.send_prefs();
            }
            (Some(false), _) => {
                self.prefs.shared = true;
                self.prefs_rev += 1;
                if let Some(host) = self.host_prefs.clone() {
                    self.follow_host_prefs(host);
                }
            }
            _ => {}
        }
    }

    /// Whether the store plays back a recording, which leaves the user's
    /// stored preferences alone.
    #[must_use]
    pub fn is_replay(&self) -> bool {
        self.replay
    }

    /// The preferences revision, bumped on every change.
    #[must_use]
    pub fn prefs_rev(&self) -> u64 {
        self.prefs_rev
    }

    /// Whether the active session is in plan mode, or on the welcome
    /// pane whether the next session opens in it.
    #[must_use]
    pub fn plan_on(&self) -> bool {
        match self.active_session() {
            Some(session) => active_mode(session).is_some_and(|mode| mode == PLAN_MODE),
            None => self.held.plan && self.composer_agent().is_none(),
        }
    }

    /// The modes what the composer sends to has, for the menus that offer
    /// them. An external agent has those it offers options for.
    #[must_use]
    pub fn modes(&self) -> Modes {
        let own = self.composer_agent().is_none();
        let has = |id: &str, value: &str| {
            own || self.composer_option(id).is_some_and(|option| {
                option.options.is_empty()
                    || option.options.iter().any(|choice| choice.value == value)
            })
        };
        Modes {
            goal: has("goal", "").then(|| self.goal().is_some()),
            plan: has("mode", PLAN_MODE).then(|| self.plan_on()),
            swarm: has("swarm", "on").then(|| self.swarm_on()),
        }
    }

    /// Whether swarm mode is on for what the composer sends to: the
    /// active session, or the session the welcome prompt opens.
    #[must_use]
    pub fn swarm_on(&self) -> bool {
        self.composer_option("swarm")
            .is_some_and(|option| option.current_value == "on")
    }

    /// The goal of the active session, or the one the welcome screen holds
    /// for the next session.
    #[must_use]
    pub fn goal(&self) -> Option<String> {
        let goal = self.composer_option("goal")?.current_value;
        (!goal.trim().is_empty()).then_some(goal)
    }

    /// Has the composer's session work toward `goal`, or toward none, and
    /// says so.
    pub fn set_goal(&mut self, goal: Option<&str>) {
        let goal = goal.map(str::trim).unwrap_or_default();
        let had = self.goal().is_some();
        if !self.set_option("goal", goal) {
            return;
        }
        let said = match (goal.is_empty(), had) {
            (false, _) => {
                "Goal set. kage checks it after each turn and keeps going until it is met."
            }
            (true, true) => "Goal cleared",
            (true, false) => "No goal is set",
        };
        self.note(NoticeTone::Info, said);
    }

    /// The permission mode of the active session, or the one the welcome
    /// screen holds for the next session.
    #[must_use]
    pub fn permission_mode(&self) -> Option<String> {
        if self.plan_on() {
            return Some(PLAN_MODE.to_owned());
        }
        match self.active_session() {
            Some(session) => active_mode(session),
            None => self.mode_under_plan(),
        }
    }

    /// The mode plan mode returns to: the last other mode of the active
    /// session, or the one the welcome screen holds.
    fn mode_under_plan(&self) -> Option<String> {
        match &self.active {
            Some(id) => self.permissions.get(id).cloned(),
            None => self.held.mode().or_else(|| {
                self.composer_option("mode")
                    .map(|option| option.current_value)
            }),
        }
    }

    /// Sets the permission mode of the active session, or of the session
    /// the welcome prompt opens.
    pub fn set_permission(&mut self, value: &str) -> bool {
        self.bypass_used |= value == PermissionMode::Bypass.id();
        if self.active.is_none() {
            self.held.plan = false;
            self.hold_option("mode", value);
            return true;
        }
        self.set_option("mode", value)
    }

    /// Moves to the next permission mode of the cycle.
    pub fn cycle_permission(&mut self) -> bool {
        let current = self.permission_mode().unwrap_or_default();
        self.bypass_used |= current == PermissionMode::Bypass.id();
        let next = self
            .composer_option("mode")
            .and_then(|option| next_mode_value(&option, &current, self.bypass_used));
        next.is_some_and(|next| self.set_permission(&next))
    }

    /// Turns plan mode on for the active session.
    pub fn enter_plan(&mut self) -> bool {
        if self.plan_on() {
            return false;
        }
        if self.active.is_none() {
            self.held.plan = true;
            return true;
        }
        self.set_option("mode", PLAN_MODE)
    }

    /// Turns plan mode off, back to the permission mode it held.
    pub fn exit_plan(&mut self) -> bool {
        if !self.plan_on() {
            return false;
        }
        if self.active.is_none() {
            self.held.plan = false;
            return true;
        }
        let mode = self
            .mode_under_plan()
            .unwrap_or_else(|| PermissionMode::default().id().to_owned());
        self.set_option("mode", &mode)
    }

    /// Lists the active session's workdir through `_kage/fs`. The
    /// answer lands in [`Store::fs_listing`]. Reports whether a
    /// session is open to ask.
    pub fn fs_list(&mut self, path: &str) -> bool {
        let Some(session) = self.active.clone() else {
            return false;
        };
        if self.refuse_external() {
            return false;
        }
        self.client.fs(&session, FsOp::List, path);
        true
    }

    /// The workdir entries `_kage/fs` listed for `session` so far, every
    /// answer merged, for the mention menu and the files pane. Truncated
    /// while a listed subtree was cut short and not yet continued.
    #[must_use]
    pub fn fs_listing(&self, session: &str) -> Option<&FsListResult> {
        let (id, listing) = self.fs_listing.as_ref()?;
        (id == session).then_some(listing)
    }

    /// A number that changes with [`Store::fs_listing`] and
    /// [`Store::fs_preview`].
    #[must_use]
    pub fn fs_rev(&self) -> u64 {
        self.fs_rev
    }

    /// Puts the listing of `folder` in the place of what was known below
    /// it. Of a listing that was cut short, that goes only as far as it
    /// came.
    fn merge_listing(&mut self, session: &str, folder: &str, listing: &FsListResult) {
        let order =
            |entry: &FsEntry| -> Vec<String> { entry.path.split('/').map(str::to_owned).collect() };
        let merged = match &mut self.fs_listing {
            Some((id, merged)) if id == session => merged,
            other => {
                &mut other
                    .insert((session.to_owned(), FsListResult::default()))
                    .1
            }
        };
        let root = matches!(folder, "" | ".");
        let end = listing.entries.last().filter(|_| listing.truncated);
        let end = end.map(order);
        merged.entries.retain(|known| {
            let below = root || Path::new(&known.path).starts_with(folder) && known.path != folder;
            !below || end.as_ref().is_some_and(|end| order(known) > *end)
        });
        merged.entries.extend(listing.entries.iter().cloned());
        merged.entries.sort_by_cached_key(order);
        merged.truncated = listing.truncated || !root && merged.truncated;
        self.fs_rev += 1;
    }

    /// Reads `path` under the active session's workdir through
    /// `_kage/fs`; the answer lands in [`Store::fs_preview`] under the
    /// session and path that asked. One read at a time: a second read
    /// while one waits is refused, so an answer can never land under
    /// another read's path. Reports whether the read was asked.
    pub fn fs_read(&mut self, path: &str) -> bool {
        if self.fs_reading.is_some() {
            return false;
        }
        let Some(session) = self.active.clone() else {
            return false;
        };
        if self.refuse_external() {
            return false;
        }
        let request = self.client.fs(&session, FsOp::Read, path);
        self.fs_reading = Some((request, session, path.to_owned()));
        true
    }

    /// The last file `_kage/fs` read for `session`: its path and the
    /// answer.
    #[must_use]
    pub fn fs_preview(&self, session: &str) -> Option<(&str, &FsReadResult)> {
        let (id, path, read) = self.fs_preview.as_ref()?;
        (id == session).then_some((path.as_str(), read))
    }

    /// Removes the queued prompt at `index` of the active session
    /// before it went on the wire. Reports whether there was one.
    pub fn withdraw_queued(&mut self, index: usize) -> bool {
        let Some(session) = self.active.clone() else {
            return false;
        };
        !self.client.withdraw_queued(&session, index).is_empty()
    }

    /// Takes the queued prompt at `index` of the active session back
    /// into the composer. Reports whether there was one.
    pub fn edit_queued(&mut self, index: usize) -> bool {
        let Some(draft) = self
            .active_session()
            .and_then(|session| session.queue.get(index))
            .map(|queued| Draft::from_blocks(&queued.prompt))
        else {
            return false;
        };
        self.returned_prompt = Some(draft);
        self.withdraw_queued(index)
    }

    /// Takes the newest steer the run did not read yet back into the
    /// composer, once the host confirms that it still waits there.
    pub fn edit_steer(&mut self) {
        if let Some(session) = self.active.clone() {
            let request = self.client.withdraw_prompt(&session, PromptDelivery::Steer);
            self.expect(request, "The message was not taken back");
        }
    }

    /// Sends the queued prompt at `index` of the active session as a
    /// steer on the run in flight.
    pub fn steer_queued(&mut self, index: usize) -> Result<u64, SteerError> {
        let Some(session) = self.active.clone() else {
            return Err(SteerError::NotRunning);
        };
        if self.active_external_agent().is_some() {
            return Err(SteerError::NotAdvertised);
        }
        self.client.steer_queued(&session, index)
    }

    /// Whether a run of the active session can be steered. An external
    /// agent cannot.
    #[must_use]
    pub fn can_steer(&self) -> bool {
        self.state().steer_available() && self.active_external_agent().is_none()
    }

    /// Dismisses the gate banner until the next initialize answer.
    pub fn dismiss_gate(&mut self) {
        self.gate_dismissed = true;
    }

    /// The commands the shell must carry out, drained.
    pub fn take_commands(&mut self) -> Vec<Command> {
        std::mem::take(&mut self.commands)
    }

    /// The frames to send, in order, drained from the client.
    pub fn take_outgoing(&mut self) -> Vec<Frame> {
        self.client.take_outgoing()
    }
}

#[cfg(test)]
mod tests {
    use super::{Command, PLAN_MODE, PlanChoice, Store};
    use crate::prefs::{Prefs, PrefsChange};
    use crate::transport::State;
    use kage_client::wire::{ChangedFiles, FsEntry, FsKind, FsListResult, NoticeTone, RewindWhat};
    use kage_client::{Draft, Frame, PromptOutcome, RequestId, SteerError, TranscriptItem};

    /// An initialize answer with the given version and capabilities.
    fn init_answer(version: Option<&str>, steer: bool, close: bool) -> Frame {
        init_answer_on(1, version, steer, close)
    }

    /// A connected store that starts from `prefs`.
    fn connected(prefs: Prefs) -> Store {
        let mut store = Store::new("/w", false).with_prefs(prefs);
        store.set_connect(State::Connected);
        let commands = store.take_commands();
        run(&mut store, commands);
        store.absorb(init_answer(Some("0.1.0"), true, true));
        store.take_outgoing();
        store
    }

    /// Hands `store` a config snapshot with these shared preferences.
    fn snapshot(store: &mut Store, desktop: serde_json::Value, pinned: &[&str]) {
        store.ask_config();
        let (id, ..) = asked(store).pop().unwrap();
        let marks = serde_json::json!({ "pinned": pinned, "archived": [], "starred": [] });
        store.absorb(Frame::Success {
            id,
            result: serde_json::json!({ "desktop": desktop, "marks": marks }),
        });
    }

    /// The requests `store` queued, as id, method and params.
    fn asked(store: &mut Store) -> Vec<(RequestId, String, serde_json::Value)> {
        let frames = store.take_outgoing();
        let request = |frame| match frame {
            Frame::Request { id, method, params } => Some((id, method, params)),
            _ => None,
        };
        frames.into_iter().filter_map(request).collect()
    }

    #[test]
    fn preferences_of_a_client_are_added_to_the_host_only_when_the_user_shares_them() {
        let mut own = Prefs {
            enter_sends: false,
            vim: true,
            ..Prefs::default()
        };
        own.pinned.insert("mine".into());
        let mut store = connected(own);
        snapshot(&mut store, serde_json::json!({ "vim": false }), &["theirs"]);
        assert!(asked(&mut store).is_empty(), "nothing goes out unasked");
        assert!(!store.prefs().vim, "what the host has set counts");
        assert_eq!(store.prefs().pinned.len(), 2, "no pin is lost meanwhile");
        let offer = store.share_offer().unwrap();
        assert_eq!(offer.summary(), "1 setting and 1 pinned session");

        store.answer_share(Some(true));
        let sent = asked(&mut store);
        assert_eq!(sent.len(), 2);
        assert_eq!(
            sent[0].2["path"],
            serde_json::json!(["desktop", "enter_sends"])
        );
        assert_eq!(sent[0].2["value"], false);
        assert_eq!(sent[1].2, serde_json::json!({ "pinned": { "mine": true } }));
        store.absorb(Frame::Success {
            id: sent[0].0.clone(),
            result: serde_json::json!({
                "desktop": { "vim": false, "enter_sends": false },
                "marks": { "pinned": ["theirs"] },
            }),
        });
        assert!(!store.prefs().shared, "one answer is still missing");
        store.absorb(Frame::Success {
            id: sent[1].0.clone(),
            result: serde_json::json!({ "pinned": ["mine", "theirs"] }),
        });
        assert!(store.prefs().shared);
        assert_eq!(store.prefs().pinned.len(), 2);
        assert!(!store.prefs().enter_sends);
    }

    #[test]
    fn discarded_preferences_give_way_to_those_of_the_host() {
        let mut store = connected(Prefs {
            enter_sends: false,
            pinned: ["mine".to_owned()].into(),
            ..Prefs::default()
        });
        snapshot(&mut store, serde_json::json!({}), &["theirs"]);
        store.answer_share(Some(false));
        assert!(asked(&mut store).is_empty());
        assert!(store.prefs().enter_sends);
        assert_eq!(store.prefs().pinned, ["theirs".to_owned()].into());
        assert!(store.share_offer().is_none());
    }

    fn sharing(prefs: Prefs) -> Store {
        connected(Prefs {
            shared: true,
            ..prefs
        })
    }

    #[test]
    fn a_refused_change_is_reported_and_taken_back() {
        let mut store = sharing(Prefs::default());
        snapshot(&mut store, serde_json::json!({}), &["theirs"]);
        store.toggle_pin("mine");
        let sent = asked(&mut store);
        assert_eq!(sent[0].2, serde_json::json!({ "pinned": { "mine": true } }));
        store.absorb(Frame::Failure {
            id: sent[0].0.clone(),
            error: kage_client::RpcError::new(-32603, "disk full"),
        });
        let notes = store.take_notes();
        assert!(notes.iter().any(|note| note.text.contains("disk full")));
        assert_eq!(store.prefs().pinned, ["theirs".to_owned()].into());
        assert!(asked(&mut store).is_empty(), "it is not tried again");
    }

    #[test]
    fn a_change_the_host_never_confirmed_survives_a_lost_link_and_a_restart() {
        let mut store = sharing(Prefs::default());
        snapshot(&mut store, serde_json::json!({}), &["theirs"]);
        store.toggle_pin("in-flight");
        store.set_connect(State::Closed);
        store.toggle_pin("offline");
        store.update_prefs(|prefs| prefs.vim = true);
        asked(&mut store);

        let mut store = connected(Prefs::parse(&store.prefs().to_json()));
        snapshot(&mut store, serde_json::json!({ "vim": false }), &["theirs"]);
        assert!(store.prefs().vim);
        assert_eq!(store.prefs().pinned.len(), 3);
        let sent = asked(&mut store);
        assert_eq!(sent[0].2["path"], serde_json::json!(["desktop", "vim"]));
        let pins = serde_json::json!({ "pinned": { "in-flight": true, "offline": true } });
        assert_eq!(sent[1].2, pins);
    }

    #[test]
    fn a_change_made_before_the_question_is_not_sent_unasked() {
        let mut store = connected(Prefs::default());
        store.update_prefs(|prefs| prefs.vim = true);
        store.toggle_pin("mine");
        snapshot(&mut store, serde_json::json!({ "vim": false }), &[]);
        assert!(asked(&mut store).is_empty());
        assert_eq!(store.share_offer().unwrap().summary(), "1 pinned session");
    }

    #[test]
    fn quick_changes_of_one_preference_reach_the_host_in_order() {
        let mut store = sharing(Prefs::default());
        snapshot(&mut store, serde_json::json!({}), &[]);
        store.toggle_pin("s1");
        store.toggle_pin("s1");
        store.toggle_pin("s2");
        let sent = asked(&mut store);
        assert_eq!(sent.len(), 1, "the rest waits for the first answer");
        store.absorb(Frame::Success {
            id: sent[0].0.clone(),
            result: serde_json::json!({ "pinned": ["s1"] }),
        });
        let sent = asked(&mut store);
        let rest = serde_json::json!({ "pinned": { "s1": false, "s2": true } });
        assert_eq!(sent[0].2, rest);
        assert_eq!(store.prefs().pinned, ["s2".to_owned()].into());
    }

    #[test]
    fn answers_out_of_order_do_not_undo_a_change() {
        let mut store = sharing(Prefs {
            unsent: PrefsChange {
                settings: serde_json::from_str(r#"{ "timeline": false, "vim": true }"#).unwrap(),
                ..PrefsChange::default()
            },
            ..Prefs::default()
        });
        snapshot(&mut store, serde_json::json!({}), &[]);
        let sent = asked(&mut store);
        let before_the_other = serde_json::json!({ "timeline": false });
        let both = serde_json::json!({ "timeline": false, "vim": true });
        for (id, desktop) in [(&sent[1].0, both), (&sent[0].0, before_the_other)] {
            store.absorb(Frame::Success {
                id: id.clone(),
                result: serde_json::json!({ "desktop": desktop, "marks": {} }),
            });
        }
        store.toggle_pin("s1");
        let (id, ..) = asked(&mut store).pop().unwrap();
        store.absorb(Frame::Success {
            id,
            result: serde_json::json!({ "pinned": ["s1"] }),
        });
        assert!(store.prefs().vim && !store.prefs().rail);
        assert!(store.prefs().unsent.is_empty());
    }

    #[test]
    fn a_host_that_keeps_no_preferences_leaves_them_with_the_client() {
        let mut store = connected(Prefs {
            enter_sends: false,
            ..Prefs::default()
        });
        store.ask_config();
        let (id, ..) = asked(&mut store).pop().unwrap();
        store.absorb(Frame::Success {
            id,
            result: serde_json::json!({ "ui": {} }),
        });
        store.toggle_pin("s1");
        assert!(asked(&mut store).is_empty());
        assert!(store.share_offer().is_none());
        assert!(!store.prefs().enter_sends && store.prefs().pinned.contains("s1"));
    }

    /// The same answer under an explicit id, for a re-handshake whose
    /// initialize id has moved past one.
    fn init_answer_on(id: u64, version: Option<&str>, steer: bool, close: bool) -> Frame {
        let agent = version.map(|version| {
            serde_json::json!({
                "name": "kage", "version": version,
            })
        });
        let mut capabilities = serde_json::json!({ "steer": steer });
        if close {
            capabilities["sessionCapabilities"] = serde_json::json!({ "close": {} });
        }
        Frame::Success {
            id: RequestId::Number(id),
            result: serde_json::json!({
                "protocolVersion": 1,
                "agentCapabilities": capabilities,
                "agentInfo": agent,
            }),
        }
    }

    /// Carries out `commands` the way the shell does, so the
    /// client's requests are actually sent.
    fn run(store: &mut Store, commands: Vec<Command>) {
        for command in commands {
            match command {
                Command::Handshake { replay_sessions } => store.handshake(replay_sessions),
                Command::NewSession => store.new_session(),
                Command::ReplayPrompt => {
                    store.prompt("fix the null check");
                }
            }
        }
    }

    /// Drains and carries out the store's pending commands the way
    /// the shell does.
    fn run_commands(store: &mut Store) {
        let commands = store.take_commands();
        run(store, commands);
    }

    #[test]
    fn configured_external_names_come_from_the_host_snapshot() {
        let mut store = Store::new("/w", false);
        assert!(store.external_agent_names().is_empty());
        store.config = Some(serde_json::json!({
            "acp": {"agents": {"reviewer": {"command": "agent"}, "claude": {"command": "claude"}}},
            "packageAgents": ["helper"],
        }));
        assert_eq!(
            store.external_agent_names(),
            ["claude", "helper", "reviewer"]
        );
    }

    #[test]
    fn an_external_default_requires_explicit_reselection() {
        let mut store = Store::new("/w", false);
        store.handshake(false);
        store.take_outgoing();
        let mut answer = init_answer(Some("0.1.0"), false, false);
        if let Frame::Success { result, .. } = &mut answer {
            result["_meta"] = serde_json::json!({"kage": {"externalSessions": true, "configOptions": [{"id":"model", "name":"Model", "type":"select", "currentValue":"acp:claude", "options": []}]}});
        }
        store.absorb(answer);
        store.take_outgoing();
        store.open_with_prompt("draft");
        assert!(store.take_outgoing().is_empty());
        assert_eq!(
            store
                .take_returned_prompt()
                .map(|prompt| prompt.text)
                .as_deref(),
            Some("draft")
        );
        store.hold_option("model", "acp:claude");
        store.open_with_prompt("draft");
        assert_eq!(
            store.take_outgoing()[0].to_value()["params"]["_meta"]["kage"]["externalAgent"],
            "claude"
        );
    }

    #[test]
    fn external_selection_requires_advertisement_and_precedes_prompt() {
        let mut store = Store::new("/w", false);
        store.hold_option("model", "acp:claude");
        store.open_with_prompt("hello");
        assert!(store.take_outgoing().is_empty());
        assert_eq!(
            store
                .take_returned_prompt()
                .map(|prompt| prompt.text)
                .as_deref(),
            Some("hello")
        );
        assert!(!store.take_notes().is_empty());

        store.handshake(false);
        store.take_outgoing();
        let mut answer = init_answer(Some("0.1.0"), false, false);
        if let Frame::Success { result, .. } = &mut answer {
            result["_meta"] = serde_json::json!({"kage": {"externalSessions": true}});
        }
        store.absorb(answer);
        store.take_outgoing();
        store.hold_option("mode", "plan");
        store.open_with_prompt("hello again");
        let outgoing = store.take_outgoing();
        let Frame::Request { id, method, params } = &outgoing[0] else {
            panic!("expected creation")
        };
        assert_eq!(method, "session/new");
        assert_eq!(params["_meta"]["kage"]["externalAgent"], "claude");
        assert_eq!(params["cwd"], "/w");
        store.absorb(Frame::Success {
            id: id.clone(),
            result: serde_json::json!({"sessionId": "external"}),
        });
        let outgoing = store.take_outgoing();
        assert_eq!(outgoing.len(), 1);
        assert!(
            matches!(&outgoing[0], Frame::Request { method, .. } if method == "session/prompt")
        );
        assert!(!store.set_option("model", "acp:other"));
        assert!(store.take_outgoing().is_empty());

        assert_eq!(store.active_external_agent(), Some("claude"));
        store.take_notes();
        assert!(!store.set_option("mode", "accept-edits"));
        assert!(!store.fork(None));
        assert!(!store.compact());
        assert!(!store.export());
        assert!(!store.rename("renamed"));
        assert!(!store.fs_list("."));
        assert!(!store.fs_read("README.md"));
        assert!(!store.resume_swarm(&["member".to_owned()]));
        assert!(!store.rewind(0, RewindWhat::Conversation, ChangedFiles::Ask));
        assert_eq!(store.steer("faster"), Err(SteerError::NotAdvertised));
        assert!(store.take_outgoing().is_empty());
        assert_eq!(store.take_notes().len(), 9);

        store.absorb(Frame::Notification {
            method: "session/update".to_owned(),
            params: serde_json::json!({"sessionId": "external", "update": {
                "sessionUpdate": "config_option_update",
                "configOptions": [{
                    "id": "model", "name": "Model", "type": "select", "currentValue": "opus",
                    "options": [
                        {"value": "opus", "name": "Opus"}, {"value": "haiku", "name": "Haiku"},
                    ],
                }],
            }}),
        });
        assert!(store.set_option("model", "haiku"), "the agent offers it");
        request_of(&store.take_outgoing(), "session/set_config_option");
        store.new_session();
        assert!(store.held.options.is_empty());
        let kept = &store.prefs().template;
        assert!(kept.is_empty(), "no model of the agent: {kept:?}");
    }

    #[test]
    fn the_first_connect_handshakes_and_lands_on_the_welcome() {
        let mut store = Store::new("/w", false);
        store.set_connect(State::Connecting);
        assert!(store.take_commands().is_empty());
        store.set_connect(State::Connected);
        assert_eq!(
            store.take_commands(),
            vec![Command::Handshake {
                replay_sessions: false
            }]
        );
        store.handshake(false);
        let outgoing = store.take_outgoing();
        assert_eq!(outgoing.len(), 1, "only initialize goes out first");
        assert!(matches!(&outgoing[0], Frame::Request { method, .. } if method == "initialize"));

        store.absorb(init_answer(Some("0.1.0"), true, true));
        assert!(store.gate().is_clean());
        assert!(
            store.take_commands().is_empty(),
            "a live connection boots into the welcome, no session"
        );
        assert_eq!(store.active_id(), None);
        let outgoing = store.take_outgoing();
        assert_eq!(outgoing.len(), 1, "the directory page is asked");
        assert!(matches!(&outgoing[0], Frame::Request { method, .. } if method == "session/list"));
        assert_eq!(store.take_outgoing(), vec![]);
    }

    #[test]
    fn a_browser_without_a_directory_lists_every_session() {
        let mut store = Store::new("", false);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        let _ = store.take_outgoing();
        store.absorb(init_answer(Some("0.1.0"), true, true));
        let outgoing = store.take_outgoing();
        let Frame::Request { method, params, .. } = &outgoing[0] else {
            panic!("expected the list, got {:?}", outgoing[0]);
        };
        assert_eq!(method, "session/list");
        assert!(params.get("cwd").is_none(), "no cwd filter: {params}");
    }

    #[test]
    fn every_project_is_listed_and_one_can_be_picked() {
        let mut store = Store::new("/w", false);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        let _ = store.take_outgoing();
        store.absorb(init_answer(Some("0.1.0"), true, true));
        let outgoing = store.take_outgoing();
        let Frame::Request { id, method, params } = &outgoing[0] else {
            panic!("expected the list, got {:?}", outgoing[0]);
        };
        assert_eq!(method, "session/list");
        assert!(
            params.get("cwd").is_none(),
            "a shell with a directory lists all: {params}"
        );
        store.absorb(Frame::Success {
            id: id.clone(),
            result: serde_json::json!({ "sessions": [
                { "sessionId": "a", "cwd": "/a", "updatedAt": "2026-10-01T10:00:00Z" },
                { "sessionId": "b", "cwd": "/b", "updatedAt": "2026-10-01T11:00:00Z" },
                { "sessionId": "c", "cwd": ".", "updatedAt": "2026-10-01T12:00:00Z" },
            ]}),
        });
        let _ = store.take_outgoing();
        assert_eq!(
            store.projects(),
            ["/w", "/b", "/a"],
            "newest first, no relative dirs"
        );

        store.set_project(Some("/empty".into()));
        store.set_project(Some("/a".into()));
        assert_eq!(
            store.projects(),
            ["/a", "/empty", "/b"],
            "a picked folder stays in the list without a session"
        );
        assert_eq!(store.session_dir(), Some("/a"));
        store.new_session();
        let outgoing = store.take_outgoing();
        let Frame::Request { method, params, .. } = &outgoing[0] else {
            panic!("expected session/new, got {:?}", outgoing[0]);
        };
        assert_eq!(method, "session/new");
        assert_eq!(params["cwd"], "/a");
    }

    /// Opens a session the way the shell does, answering its
    /// `session/new`, so the tests have one to work with.
    fn open_session(store: &mut Store, reply_id: u64, id: &str) {
        store.new_session();
        let _ = store.take_outgoing();
        store.absorb(Frame::Success {
            id: RequestId::Number(reply_id),
            result: serde_json::json!({ "sessionId": id }),
        });
        let _ = store.take_outgoing();
    }

    #[test]
    fn deleting_a_session_closes_it_first_and_forgets_it_was_archived() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        store.archive("s1");
        let _ = store.take_outgoing();
        let next = |store: &mut Store| {
            let about_it = |(_, _, params): &(RequestId, String, serde_json::Value)| {
                params["sessionId"] == "s1"
            };
            requests(store.take_outgoing()).into_iter().find(about_it)
        };

        store.delete_session("s1");
        let (close, method, _) = next(&mut store).unwrap();
        assert_eq!(method, "session/close");
        store.absorb(Frame::Success {
            id: close,
            result: serde_json::json!({}),
        });
        let (delete, method, _) = next(&mut store).unwrap();
        assert_eq!(method, "_kage/session/delete");
        store.absorb(Frame::Failure {
            id: delete,
            error: kage_client::RpcError::new(-32602, "the session is in use"),
        });
        assert!(store.prefs().archived.contains("s1"));
        let notes = store.take_notes();
        let why = notes.last().unwrap();
        assert!(why.text.contains("the session is in use"), "{}", why.text);

        store.delete_session("s1");
        let (delete, method, _) = next(&mut store).unwrap();
        assert_eq!(method, "_kage/session/delete");
        store.absorb(Frame::Success {
            id: delete,
            result: serde_json::json!({}),
        });
        assert!(!store.prefs().archived.contains("s1"));
    }

    #[test]
    fn a_reconnect_ends_the_loading_of_a_whole_session() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        store.absorb(Frame::Notification {
            method: "session/update".to_owned(),
            params: serde_json::json!({"sessionId": "s1", "update": {
                "sessionUpdate": "session_info_update", "historyCursor": 10}}),
        });
        store.load_all_older();
        assert!(store.loads_all_older());
        store.handshake(true);
        assert!(!store.loads_all_older(), "the page will never come");
    }

    #[test]
    fn a_replaced_conversation_ends_the_loading_of_its_older_messages() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        store.absorb(session_update(
            "s1",
            serde_json::json!({"sessionUpdate": "session_info_update", "historyCursor": 10}),
        ));
        store.load_all_older();
        let asked = history_asks(&mut store, "s1").remove(0);
        store.absorb(session_update(
            "s1",
            serde_json::json!({"sessionUpdate": "_kage/session_replaced"}),
        ));
        store.absorb(Frame::Success {
            id: asked,
            result: serde_json::json!({"updates": []}),
        });
        assert!(!store.loads_all_older());
    }

    #[test]
    fn a_reconnect_handshakes_again_and_replays_open_sessions() {
        let mut store = Store::new("/w", false);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        let _ = store.take_outgoing();
        store.absorb(init_answer(Some("0.1.0"), true, true));
        let _ = store.take_outgoing();
        open_session(&mut store, 3, "s1");

        store.set_connect(State::Closed);
        store.set_connect(State::Connecting);
        store.set_connect(State::Connected);
        assert_eq!(
            store.take_commands(),
            vec![Command::Handshake {
                replay_sessions: true
            }]
        );
        store.handshake(true);
        let outgoing = store.take_outgoing();
        assert_eq!(outgoing.len(), 2, "initialize then session/load");
        assert!(matches!(&outgoing[0], Frame::Request { method, .. } if method == "initialize"));
        assert!(matches!(&outgoing[1], Frame::Request { method, .. } if method == "session/load"));
        match &outgoing[1] {
            Frame::Request { params, .. } => {
                assert_eq!(params["sessionId"], "s1");
            }
            other => panic!("expected the load, got {other:?}"),
        }

        let init_id = outgoing[0].to_value()["id"]
            .as_u64()
            .expect("the initialize carries a numeric id");
        store.absorb(init_answer_on(init_id, Some("0.1.0"), true, true));
        let outgoing = store.take_outgoing();
        assert!(
            matches!(&outgoing[0], Frame::Request { method, .. } if method == "session/list"),
            "the handshake reset listed the directory again: {outgoing:?}"
        );
    }

    fn history_asks(store: &mut Store, id: &str) -> Vec<RequestId> {
        requests(store.take_outgoing())
            .into_iter()
            .filter(|(_, method, params)| {
                method == "_kage/session/history" && params["sessionId"] == id
            })
            .map(|(request, ..)| request)
            .collect()
    }

    fn session_update(id: &str, update: serde_json::Value) -> Frame {
        Frame::Notification {
            method: "session/update".to_owned(),
            params: serde_json::json!({"sessionId": id, "update": update}),
        }
    }

    #[test]
    fn a_window_landing_after_the_user_moved_on_lets_go_again_and_reads_as_seen() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        open_session(&mut store, 4, "s2");
        store.set_active("s1");
        let asked = history_asks(&mut store, "s1");
        store.set_active("s2");
        let _ = store.take_outgoing();
        store.absorb(Frame::Success {
            id: asked[0].clone(),
            result: serde_json::json!({"updates": [
                {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "old"}},
            ]}),
        });
        let session = store.state().session("s1").unwrap();
        assert!(session.unloaded && session.items.is_empty());
        assert!(!store.is_unread("s1"), "nothing happened in it");
    }

    #[test]
    fn a_reconnect_lets_go_of_the_sessions_in_the_background() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        open_session(&mut store, 4, "s2");
        store.handshake(true);
        let sent = requests(store.take_outgoing());
        let init = sent[0].0.as_number().expect("a numeric initialize id");
        store.absorb(init_answer_on(init, Some("0.1.0"), true, true));
        for (request, method, params) in sent {
            if method != "session/load" {
                continue;
            }
            let id = params["sessionId"].as_str().unwrap().to_owned();
            store.absorb(session_update(
                &id,
                serde_json::json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "replayed"}}),
            ));
            store.absorb(Frame::Success {
                id: request,
                result: serde_json::json!({}),
            });
        }
        let background = store.state().session("s1").unwrap();
        assert!(background.unloaded && background.items.is_empty());
        assert!(!store.state().session("s2").unwrap().unloaded);
    }

    #[test]
    fn a_window_dropped_for_a_run_that_began_leaves_the_rows_alone() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        open_session(&mut store, 4, "s2");
        store.set_active("s1");
        let asked = history_asks(&mut store, "s1");
        store.absorb(session_update(
            "s1",
            serde_json::json!({"sessionUpdate": "_kage/run", "phase": "start"}),
        ));
        let epoch = store.transcript_epoch();
        store.absorb(Frame::Success {
            id: asked[0].clone(),
            result: serde_json::json!({"updates": []}),
        });
        assert_eq!(store.transcript_epoch(), epoch);
        assert!(store.state().session("s1").unwrap().unloaded);
        store.absorb(session_update(
            "s1",
            serde_json::json!({"sessionUpdate": "_kage/run", "phase": "end", "stopReason": "end_turn"}),
        ));
        assert_eq!(
            history_asks(&mut store, "s1").len(),
            1,
            "the window is asked for again once the run is over"
        );
    }

    #[test]
    fn a_window_that_fails_twice_says_so_and_waits_for_the_user_to_return() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        open_session(&mut store, 4, "s2");
        store.set_active("s1");
        for _ in 0..2 {
            let asked = history_asks(&mut store, "s1");
            assert_eq!(asked.len(), 1);
            store.absorb(Frame::Failure {
                id: asked[0].clone(),
                error: kage_client::RpcError::new(-32603, "disk gone"),
            });
        }
        assert!(history_asks(&mut store, "s1").is_empty(), "no more asks");
        let notes = store.take_notes();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].text.contains("disk gone"), "{:?}", notes[0].text);

        store.set_active("s2");
        let _ = store.take_outgoing();
        store.set_active("s1");
        assert_eq!(
            history_asks(&mut store, "s1").len(),
            1,
            "coming back tries again"
        );
    }

    #[test]
    fn a_window_that_cannot_be_read_counts_as_a_failed_try() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        open_session(&mut store, 4, "s2");
        store.set_active("s1");
        for _ in 0..2 {
            let asked = history_asks(&mut store, "s1");
            assert_eq!(asked.len(), 1);
            store.absorb(Frame::Success {
                id: asked[0].clone(),
                result: serde_json::json!({"updates": 5}),
            });
        }
        assert!(
            history_asks(&mut store, "s1").is_empty(),
            "an answer this client cannot read is not asked for forever"
        );
        assert_eq!(store.take_notes().len(), 1);
    }

    #[test]
    fn a_closed_session_forgets_its_failed_tries() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        open_session(&mut store, 4, "s2");
        store.set_active("s1");
        let asked = history_asks(&mut store, "s1");
        store.absorb(Frame::Failure {
            id: asked[0].clone(),
            error: kage_client::RpcError::new(-32603, "disk gone"),
        });
        assert_eq!(store.reload_failures.get("s1"), Some(&1));
        store.close_active();
        let (close, ..) = requests(store.take_outgoing())
            .into_iter()
            .find(|(_, method, _)| method == "session/close")
            .expect("the close went out");
        store.absorb(Frame::Success {
            id: close,
            result: serde_json::json!({}),
        });
        assert!(!store.reload_failures.contains_key("s1"));
    }

    #[test]
    fn a_rewind_from_any_client_starts_the_shown_view_over() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        open_session(&mut store, 4, "s2");
        let epoch = store.transcript_epoch();
        store.absorb(session_update(
            "s1",
            serde_json::json!({"sessionUpdate": "_kage/session_replaced"}),
        ));
        assert_eq!(store.transcript_epoch(), epoch, "s1 is not on screen");
        store.absorb(session_update(
            "s2",
            serde_json::json!({"sessionUpdate": "_kage/session_replaced"}),
        ));
        assert_eq!(store.transcript_epoch(), epoch + 1);
    }

    #[test]
    fn a_reconnect_starts_the_shown_view_over_as_it_loads_again() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        let epoch = store.transcript_epoch();
        store.handshake(true);
        assert_eq!(store.transcript_epoch(), epoch + 1);
    }

    #[test]
    fn coming_back_while_a_run_streams_shows_its_turn_and_waits_for_the_end() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        open_session(&mut store, 4, "s2");
        for update in [
            serde_json::json!({"sessionUpdate": "_kage/turn", "phase": "start"}),
            serde_json::json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "go"}}),
            serde_json::json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "streaming"}}),
        ] {
            store.absorb(session_update("s1", update));
        }
        store.set_active("s1");
        assert!(history_asks(&mut store, "s1").is_empty());
        assert_eq!(store.state().session("s1").unwrap().items.len(), 2);
        store.absorb(session_update(
            "s1",
            serde_json::json!({"sessionUpdate": "_kage/turn", "phase": "end"}),
        ));
        let asked = history_asks(&mut store, "s1");
        assert_eq!(asked.len(), 1);
        let epoch = store.transcript_epoch();
        store.absorb(Frame::Success {
            id: asked[0].clone(),
            result: serde_json::json!({"updates": [
                {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "go"}},
                {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "streamed"}},
            ]}),
        });
        assert_eq!(
            store.transcript_epoch(),
            epoch + 1,
            "views keyed by item index start over on the replaced items"
        );
    }

    /// A `session/new` that was in flight when the link died is gone.
    /// Its late answer must not land as the replay's load and take the
    /// waiting prompt.
    #[test]
    fn a_reconnect_forgets_a_new_session_that_died_with_the_link() {
        let mut store = Store::new("/w", false);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        let _ = store.take_outgoing();
        store.absorb(init_answer(Some("0.1.0"), true, true));
        let _ = store.take_outgoing();
        open_session(&mut store, 3, "s1");
        store.show_welcome();
        store.open_with_prompt("draft");
        let dead = store
            .take_outgoing()
            .iter()
            .find_map(|frame| match frame {
                Frame::Request { id, method, .. } if method == "session/new" => id.as_number(),
                _ => None,
            })
            .expect("the new session went out");
        assert_eq!(store.opening.as_ref().map(|it| it.request), Some(dead));

        store.set_connect(State::Closed);
        store.set_connect(State::Connecting);
        store.set_connect(State::Connected);
        let _ = store.take_commands();
        store.handshake(true);
        let outgoing = store.take_outgoing();
        assert_eq!(outgoing.len(), 2, "initialize then session/load");
        let load = outgoing[1].to_value()["id"]
            .as_u64()
            .expect("the load carries a numeric id");
        assert_ne!(
            load, dead,
            "the new link never reuses the dead request's id"
        );

        store.absorb(Frame::Success {
            id: RequestId::Number(dead),
            result: serde_json::json!({}),
        });
        assert_eq!(
            store.active_id(),
            None,
            "the dead new session is not the replay's load"
        );
        assert_eq!(
            store.take_returned_prompt(),
            Some("draft".into()),
            "the prompt of the dead session goes back to the composer"
        );
    }

    #[test]
    fn the_replay_flow_prompts_once_when_the_session_opens() {
        let mut store = Store::new("/w", true);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        store.absorb(init_answer(Some("0.1.0"), true, true));
        let commands = store.take_commands();
        assert_eq!(commands, vec![Command::NewSession]);
        run(&mut store, commands);
        let _ = store.take_outgoing();
        store.absorb(Frame::Success {
            id: RequestId::Number(2),
            result: serde_json::json!({"sessionId": "s1"}),
        });
        assert_eq!(store.take_commands(), vec![Command::ReplayPrompt]);
        assert!(store.prompt("fix the null check"));
        let outgoing = store.take_outgoing();
        assert_eq!(outgoing.len(), 1);
        match &outgoing[0] {
            Frame::Request { method, params, .. } => {
                assert_eq!(method, "session/prompt");
                assert_eq!(params["prompt"][0]["text"], "fix the null check");
            }
            other => panic!("expected the prompt, got {other:?}"),
        }
        assert_eq!(store.take_commands(), vec![], "the prompt goes out once");
    }

    #[test]
    fn a_too_old_agent_raises_the_gate_but_not_the_boot() {
        let mut store = Store::new("/w", false);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        let _ = store.take_outgoing();
        store.absorb(init_answer(Some("0.0.9"), false, false));
        assert!(!store.gate().is_clean());
        assert_eq!(store.gate().too_old.as_deref(), Some("0.0.9"));
        assert_eq!(store.gate().missing.len(), 2);
        assert!(!store.gate_dismissed());
        store.dismiss_gate();
        assert!(store.gate_dismissed());
        let _ = store.take_outgoing();
        assert_eq!(
            store.take_commands(),
            vec![],
            "a dirty gate still boots into the welcome, no session"
        );

        store.set_connect(State::Closed);
        store.set_connect(State::Connecting);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        let frames = store.take_outgoing();
        let init_id = frames
            .iter()
            .find_map(|frame| match frame {
                Frame::Request { id, method, .. } if method == "initialize" => id.as_number(),
                _ => None,
            })
            .expect("a re-handshake sends initialize");
        store.absorb(init_answer_on(init_id, Some("0.1.0"), true, true));
        assert!(store.gate().is_clean(), "a new answer rechecks the gate");
        assert!(!store.gate_dismissed());
    }

    #[test]
    fn a_running_enter_queues_and_ctrl_enter_steers_with_the_capability() {
        let mut store = Store::new("/w", false);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        let _ = store.take_outgoing();
        store.absorb(init_answer(Some("0.1.0"), true, true));
        let _ = store.take_outgoing();
        open_session(&mut store, 3, "s1");

        assert_eq!(
            store.submit("hello"),
            Some(PromptOutcome::Sent { request_id: 4 })
        );
        let outgoing = store.take_outgoing();
        assert!(matches!(&outgoing[0], Frame::Request { method, params, .. }
            if method == "session/prompt" && params.get("delivery").is_none()));

        assert_eq!(
            store.submit("later"),
            Some(PromptOutcome::Queued),
            "a running turn holds plain submits in the queue"
        );
        assert!(store.take_outgoing().is_empty(), "queuing sends no frame");
        assert_eq!(store.state().session("s1").unwrap().queue.len(), 1);

        assert_eq!(store.steer("hurry"), Ok(5), "ctrl-enter steers the run");
        let outgoing = store.take_outgoing();
        assert!(matches!(&outgoing[0], Frame::Request { method, params, .. }
            if method == "session/prompt" && params["delivery"] == "steer"));
    }

    #[test]
    fn ctrl_enter_without_the_capability_and_double_esc_send_the_wire_frames() {
        let mut store = Store::new("/w", false);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        let _ = store.take_outgoing();
        store.absorb(init_answer(Some("0.1.0"), false, true));
        let _ = store.take_outgoing();
        open_session(&mut store, 3, "s1");

        assert_eq!(
            store.submit("hello"),
            Some(PromptOutcome::Sent { request_id: 4 })
        );
        let _ = store.take_outgoing();
        assert_eq!(
            store.steer("hurry"),
            Err(SteerError::NotAdvertised),
            "no capability, no steer"
        );
        assert!(store.take_outgoing().is_empty());

        assert!(store.cancel());
        let outgoing = store.take_outgoing();
        assert!(matches!(&outgoing[0], Frame::Notification { method, .. }
            if method == "session/cancel"));
    }

    #[test]
    fn leaving_an_idle_session_drops_its_transcript_until_it_is_shown_again() {
        let mut store = Store::new("/w", false);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        let _ = store.take_outgoing();
        store.absorb(init_answer(Some("0.1.0"), true, true));
        let _ = store.take_outgoing();
        open_session(&mut store, 3, "s1");
        open_session(&mut store, 4, "s2");
        for id in ["s1", "s2"] {
            store.absorb(Frame::Notification {
                method: "session/update".to_owned(),
                params: serde_json::json!({"sessionId": id, "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "reply"},
                }}),
            });
        }
        let items = |store: &Store, id: &str| store.state().session(id).unwrap().items.len();
        let loads = |outgoing: &[Frame], id: &str| {
            outgoing.iter().any(|frame| {
                matches!(frame, Frame::Request { method, params, .. }
                    if method == "_kage/session/history" && params["sessionId"] == id)
            })
        };

        store.set_active("s1");
        assert_eq!(
            items(&store, "s2"),
            0,
            "the idle session let go of its rows"
        );
        assert!(store.prompt("keep working"));
        let _ = store.take_outgoing();
        let running = items(&store, "s1");

        store.set_active("s2");
        assert!(
            loads(&store.take_outgoing(), "s2"),
            "coming back asks for the latest window"
        );
        assert_eq!(
            items(&store, "s1"),
            running,
            "a session with a run under way stays"
        );

        store.set_active("s1");
        assert!(
            !loads(&store.take_outgoing(), "s1"),
            "a session that stayed needs no load"
        );
    }

    #[test]
    fn mode_cycles_exactly_the_advertised_values() {
        let mut store = Store::new("/w", false);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        let _ = store.take_outgoing();
        store.absorb(init_answer(Some("0.1.0"), true, true));
        let _ = store.take_outgoing();
        open_session(&mut store, 3, "s1");
        store.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "config_option_update",
                    "configOptions": [{
                        "id": "mode", "name": "Mode", "category": "mode",
                        "type": "select", "currentValue": "accept-edits",
                        "options": [
                            {"value": "ask", "name": "Ask First"},
                            {"value": "accept-edits", "name": "Accept Edits"},
                            {"value": "plan", "name": "Plan"},
                            {"value": "dont-ask", "name": "Don't Ask"},
                            {"value": "bypass", "name": "Bypass Permissions"}
                        ]
                    }]
                },
            }),
        });

        let sent_mode = |store: &mut Store| -> Vec<String> {
            store
                .take_outgoing()
                .into_iter()
                .filter_map(|frame| match frame {
                    Frame::Request { method, params, .. }
                        if method == "session/set_config_option"
                            && params["configId"] == "mode" =>
                    {
                        params["value"].as_str().map(str::to_owned)
                    }
                    _ => None,
                })
                .collect()
        };
        for expected in ["plan", "ask", "accept-edits"] {
            assert!(store.cycle_permission());
            assert_eq!(sent_mode(&mut store), [expected], "one frame per step");
        }
        assert!(store.set_permission("bypass"));
        assert!(store.enter_plan());
        assert_eq!(sent_mode(&mut store), ["bypass", "plan"]);
        assert_eq!(store.permission_mode().as_deref(), Some("plan"));
        assert!(store.exit_plan());
        assert_eq!(sent_mode(&mut store), ["bypass"], "back to the mode before");
        assert!(store.enter_plan());
        assert!(store.cycle_permission());
        assert_eq!(
            sent_mode(&mut store),
            ["plan", "bypass"],
            "bypass joins the cycle once it was used"
        );
    }

    #[test]
    fn the_fs_listing_holds_for_the_mention_menu() {
        let mut store = Store::new("/w", false);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        let _ = store.take_outgoing();
        store.absorb(init_answer(Some("0.1.0"), true, true));
        let _ = store.take_outgoing();
        open_session(&mut store, 3, "s1");

        assert!(store.fs_listing("s1").is_none(), "nothing asked yet");
        assert!(store.fs_list(""));
        store.absorb(Frame::Success {
            id: RequestId::Number(4),
            result: serde_json::json!({
                "op": "list",
                "entries": [
                    {"path": "src", "kind": "directory", "size": 0},
                    {"path": "src/main.rs", "kind": "file", "size": 12}
                ],
                "truncated": false
            }),
        });
        let listing = store.fs_listing("s1").unwrap();
        assert_eq!(listing.entries.len(), 2);
        assert!(
            store.fs_listing("other").is_none(),
            "the listing is per session"
        );
    }

    #[test]
    fn a_listing_cut_short_replaces_only_what_it_covers() {
        let mut store = Store::new("/w", false);
        let listing = |paths: &[&str], truncated| FsListResult {
            entries: paths
                .iter()
                .map(|path| FsEntry {
                    path: (*path).to_owned(),
                    kind: FsKind::File,
                    size: 1,
                })
                .collect(),
            truncated,
        };
        store.merge_listing("s1", ".", &listing(&["a", "b", "c", "c.rs", "d"], false));
        store.merge_listing("s1", ".", &listing(&["a", "c"], true));
        store.merge_listing("s1", "c", &listing(&["c/new.rs"], false));
        let known = store.fs_listing("s1").unwrap();
        let paths: Vec<&str> = known.entries.iter().map(|it| it.path.as_str()).collect();
        assert_eq!(paths, ["a", "c", "c/new.rs", "c.rs", "d"]);
        assert!(known.truncated, "the rest is still not known");
    }

    /// A welcome prompt that opens its session queues the session/new
    /// frame on the store, where the shell's per-frame drain collects
    /// it; the drain does not notify or re-queue, so a second drain
    /// finds nothing.
    #[test]
    fn a_welcome_prompt_queues_its_frame_for_the_per_frame_drain() {
        let mut store = Store::new("/w", false);
        store.open_with_prompt("fix the flake");
        let flushed = store.take_outgoing();
        assert_eq!(flushed.len(), 1, "the session/new reached the store");
        assert!(matches!(&flushed[0], Frame::Request { method, .. } if method == "session/new"));
        assert!(
            store.take_outgoing().is_empty(),
            "the drain does not re-queue what it took"
        );
    }

    #[test]
    fn handshake_advertises_provisional_attempt_output() {
        let mut store = Store::new("/w", false);
        store.handshake(false);
        let frames = store.take_outgoing();
        let params = frames
            .iter()
            .find_map(|frame| match frame {
                Frame::Request { method, params, .. } if method == "initialize" => Some(params),
                _ => None,
            })
            .expect("initialize was sent");
        assert_eq!(
            params["clientCapabilities"]["_meta"]["kage"]["attemptOutput"],
            true
        );
    }

    #[test]
    fn handshake_does_not_ask_for_display_details() {
        let mut store = Store::new("/w", false);
        store.handshake(false);
        let (id, params) = store
            .take_outgoing()
            .into_iter()
            .find_map(|frame| match frame {
                Frame::Request { id, method, params } if method == "initialize" => {
                    Some((id, params))
                }
                _ => None,
            })
            .expect("initialize was sent");
        assert_eq!(
            params["clientCapabilities"]["_meta"]["kage"],
            serde_json::json!({
                "attemptOutput": true,
                "historyWindow": super::HISTORY_WINDOW,
            })
        );
        store.absorb(Frame::Success {
            id,
            result: serde_json::json!({
                "protocolVersion": 1,
                "agentCapabilities": {},
                "_meta": {"kage": {"display": {"version": 1}}},
            }),
        });
        assert!(store.state().capabilities.is_some());
        assert!(!store.state().display_details);
    }

    /// Every store method that queues a frame leaves exactly its
    /// frames on the store for the shell's per-frame drain: one
    /// mutation, one batch, with no unrelated redraw needed.
    #[test]
    fn every_frame_queuing_method_leaves_exactly_its_frames() {
        let mut store = Store::new("/w", false);

        // A live store with one open session, the way the shell answers
        // the boot frames.
        store.set_connect(State::Connected);
        store.handshake(false);
        let mut flushed: Vec<Frame> = store.take_outgoing();
        let init_id = flushed
            .iter()
            .find_map(|frame| match frame {
                Frame::Request { id, method, .. } if method == "initialize" => id.as_number(),
                _ => None,
            })
            .expect("the handshake went out");
        store.absorb(init_answer_on(init_id, Some("0.1.0"), true, true));
        store.new_session();
        flushed.clear();
        flushed.extend(store.take_outgoing());
        let new_id = flushed
            .iter()
            .rev()
            .find_map(|frame| match frame {
                Frame::Request { id, method, .. } if method == "session/new" => Some(id.clone()),
                _ => None,
            })
            .expect("the session/new went out");
        store.absorb(Frame::Success {
            id: new_id,
            result: serde_json::json!({ "sessionId": "s1" }),
        });
        assert_eq!(store.active_id(), Some("s1"));

        type FlushCase<'a> = (&'a str, Vec<&'a str>, Box<dyn Fn(&mut Store) + 'a>);
        let cases: Vec<FlushCase> = vec![
            (
                "new_session",
                vec!["session/new"],
                Box::new(|store| store.new_session()),
            ),
            (
                "prompt",
                vec!["session/prompt"],
                Box::new(|store| assert!(store.prompt("a plain prompt"))),
            ),
            (
                "steer",
                vec!["session/prompt"],
                Box::new(|store| assert!(store.steer("join me here").is_ok())),
            ),
            (
                "config_set",
                vec!["_kage/config/set"],
                Box::new(|store| {
                    store.config_set(&["theme"], Some(serde_json::json!("dark")));
                }),
            ),
            (
                "close_active",
                vec!["session/close", "session/list"],
                Box::new(|store| store.close_active()),
            ),
            (
                "handshake",
                vec!["initialize"],
                Box::new(|store| store.handshake(false)),
            ),
        ];
        for (name, expected, run) in cases {
            flushed.clear();
            run(&mut store);
            flushed.extend(store.take_outgoing());
            let methods: Vec<&str> = flushed
                .iter()
                .filter_map(|frame| match frame {
                    Frame::Request { method, .. } => Some(method.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(methods, expected, "{name} leaves exactly its frames");
            if name == "steer" {
                let Frame::Request { params, .. } = &flushed[0] else {
                    panic!("expected the steer request, got {:?}", flushed[0]);
                };
                assert_eq!(params["delivery"], "steer");
                assert_eq!(params["prompt"][0]["text"], "join me here");
            }
        }
    }

    #[test]
    fn a_prompt_without_a_session_sends_nothing() {
        let mut store = Store::new("/w", false);
        assert!(!store.prompt("hello"));
        assert!(store.take_outgoing().is_empty());
    }

    #[test]
    fn a_welcome_prompt_opens_its_session_and_sends_when_live() {
        let mut store = Store::new("/w", false);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        let _ = store.take_outgoing();
        store.absorb(init_answer(Some("0.1.0"), true, true));
        let _ = store.take_outgoing();
        assert_eq!(store.active_id(), None, "the welcome state");

        store.open_with_prompt("fix the flake");
        assert!(store.pending_prompt(), "the prompt waits for its session");
        let outgoing = store.take_outgoing();
        assert_eq!(outgoing.len(), 1);
        let Frame::Request { id, method, .. } = &outgoing[0] else {
            panic!("expected a request, got {:?}", outgoing[0]);
        };
        assert_eq!(method, "session/new");

        store.absorb(Frame::Success {
            id: id.clone(),
            result: serde_json::json!({"sessionId": "s9"}),
        });
        assert_eq!(store.active_id(), Some("s9"));
        assert!(!store.pending_prompt(), "the held prompt went out");
        let outgoing = store.take_outgoing();
        assert!(matches!(&outgoing[0], Frame::Request { method, params, .. }
            if method == "session/prompt" && params["prompt"][0]["text"] == "fix the flake"));
    }

    #[test]
    fn the_welcome_clears_and_a_second_prompt_waits_again() {
        let mut store = Store::new("/w", false);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        let _ = store.take_outgoing();
        store.absorb(init_answer(Some("0.1.0"), true, true));
        let _ = store.take_outgoing();
        open_session(&mut store, 3, "s1");

        store.show_welcome();
        assert_eq!(store.active_id(), None, "New session shows the welcome");

        store.open_with_prompt("again");
        let outgoing = store.take_outgoing();
        let Frame::Request { id, .. } = &outgoing[0] else {
            panic!("expected a request, got {:?}", outgoing[0]);
        };
        store.absorb(Frame::Success {
            id: id.clone(),
            result: serde_json::json!({"sessionId": "s2"}),
        });
        assert_eq!(store.active_id(), Some("s2"));
        assert!(
            matches!(&store.take_outgoing()[0], Frame::Request { method, .. } if method == "session/prompt")
        );
    }

    #[test]
    fn following_a_directory_session_loads_it() {
        let mut store = Store::new("/w", false);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        let _ = store.take_outgoing();
        store.absorb(init_answer(Some("0.1.0"), true, true));
        let _ = store.take_outgoing();

        store.set_active("rec-1");
        let outgoing = store.take_outgoing();
        assert_eq!(outgoing.len(), 1, "an unknown row is loaded, not assumed");
        let Frame::Request { method, params, .. } = &outgoing[0] else {
            panic!("expected a request, got {:?}", outgoing[0]);
        };
        assert_eq!(method, "session/load");
        assert_eq!(params["sessionId"], "rec-1");
        assert_eq!(params["cwd"], "/w", "the store's directory carries it");
        assert_eq!(store.active_id(), Some("rec-1"));
    }

    /// A connected store on the welcome pane.
    fn welcome_store() -> Store {
        let mut store = Store::new("/w", false);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        let _ = store.take_outgoing();
        store.absorb(init_answer(Some("0.1.0"), true, true));
        let _ = store.take_outgoing();
        store
    }

    #[test]
    fn a_provider_test_answer_lands_under_its_id() {
        let mut store = welcome_store();
        let id = store.config_test(kage_client::wire::ProviderProbe {
            id: "lab".into(),
            ..Default::default()
        });
        let _ = store.take_outgoing();
        store.absorb(Frame::Success {
            id: RequestId::Number(id),
            result: serde_json::json!({"ok": false, "message": "refused", "millis": 1, "models": []}),
        });
        assert_eq!(
            store.test_result(id).map(|r| r.message.as_str()),
            Some("refused")
        );
    }

    #[test]
    fn a_fresh_welcome_offers_the_options_a_new_session_opens_with() {
        let mut store = Store::new("/w", false);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        let _ = store.take_outgoing();
        let Frame::Success { id, mut result } = init_answer(Some("0.1.0"), true, true) else {
            unreachable!()
        };
        result["_meta"] = serde_json::json!({ "kage": { "configOptions": [{
            "id": "model", "name": "Model", "type": "select",
            "currentValue": "demo/script", "options": [],
        }] } });
        store.absorb(Frame::Success { id, result });
        let model = store.composer_option("model").expect("the default model");
        assert_eq!(model.current_value, "demo/script");
        assert!(store.composer_option("mode").is_none());
    }

    #[test]
    fn a_session_moving_in_the_background_leaves_the_welcome_alone() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        store.show_welcome();
        // A reconnect reopens every open session behind the welcome.
        store.handshake(true);
        let load = store
            .take_outgoing()
            .into_iter()
            .find_map(|frame| match frame {
                Frame::Request { id, method, .. } if method == "session/load" => Some(id.clone()),
                _ => None,
            })
            .expect("the open session reloads");
        store.absorb(Frame::Success {
            id: load,
            result: serde_json::json!({}),
        });
        assert!(store.state().session("s1").unwrap().opened);
        assert_eq!(store.active_id(), None, "the welcome stays up");
    }

    /// Sends `prompt` from the welcome pane and returns the id of the
    /// request that opens its session.
    fn ask_for_session(store: &mut Store, prompt: &str) -> RequestId {
        store.open_with_prompt(prompt);
        store
            .take_outgoing()
            .into_iter()
            .find_map(|frame| match frame {
                Frame::Request { id, method, .. } if method == "session/new" => Some(id),
                _ => None,
            })
            .expect("the session is asked for")
    }

    #[test]
    fn a_prompt_still_runs_when_the_user_leaves_before_its_session_opens() {
        for stays_on in [None, Some("s1")] {
            let mut store = welcome_store();
            open_session(&mut store, 3, "s1");
            store.show_welcome();
            store.hold_option("mode", PLAN_MODE);
            let id = ask_for_session(&mut store, "fix the flake");
            match stays_on {
                Some(session) => store.set_active(session),
                None => store.show_welcome(),
            }
            assert!(!store.pending_prompt(), "the composer takes another prompt");
            assert!(!store.plan_on(), "plan mode went with the prompt");
            let _ = store.take_outgoing();

            store.absorb(Frame::Success {
                id,
                result: serde_json::json!({"sessionId": "s2"}),
            });
            assert_eq!(store.active_id(), stays_on, "the user is not pulled away");
            let sent: Vec<_> = store
                .take_outgoing()
                .iter()
                .map(Frame::to_value)
                .filter(|frame| frame["params"]["sessionId"] == "s2")
                .map(|frame| {
                    let params = &frame["params"];
                    let what = params["value"]
                        .as_str()
                        .or(params["prompt"][0]["text"].as_str());
                    what.unwrap_or_default().to_owned()
                })
                .collect();
            assert_eq!(sent, [PLAN_MODE, "fix the flake"]);
        }
    }

    #[test]
    fn a_failed_open_in_the_background_keeps_its_prompt_for_the_welcome_pane() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        store.show_welcome();
        let id = ask_for_session(&mut store, "fix the flake");
        store.set_active("s1");
        let _ = store.follow_draft(Draft::default);
        store.absorb(Frame::Failure {
            id,
            error: kage_client::RpcError::new(-32603, "no provider".to_owned()),
        });
        assert!(
            store.take_returned_prompt().is_none(),
            "s1 keeps its own draft"
        );
        store.show_welcome();
        let draft = store.follow_draft(Draft::default);
        assert_eq!(draft, Some("fix the flake".into()));
    }

    #[test]
    fn a_failed_open_hands_the_welcome_prompt_back() {
        let mut store = welcome_store();
        store.open_with_prompt("fix the flake");
        let outgoing = store.take_outgoing();
        let Frame::Request { id, .. } = &outgoing[0] else {
            panic!("expected a request, got {:?}", outgoing[0]);
        };
        store.absorb(Frame::Failure {
            id: id.clone(),
            error: kage_client::RpcError {
                code: -32603,
                message: "no provider".into(),
                data: None,
            },
        });
        assert!(!store.pending_prompt(), "nothing waits on a failed open");
        assert_eq!(store.active_id(), None);
        assert_eq!(
            store
                .take_returned_prompt()
                .map(|prompt| prompt.text)
                .as_deref(),
            Some("fix the flake")
        );
        assert!(store.take_outgoing().is_empty(), "no prompt went out");
    }

    #[test]
    fn the_cost_counts_every_agent_under_the_session() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        let update = |session: &str, update: serde_json::Value| Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({ "sessionId": session, "update": update }),
        };
        let usage = |amount: f64| {
            serde_json::json!({
                "sessionUpdate": "usage_update",
                "used": 10,
                "size": 100,
                "cost": { "amount": amount, "currency": "USD" },
            })
        };
        store.absorb(update(
            "s1",
            serde_json::json!({"sessionUpdate": "subagent_update", "subagentSessionId": "c1"}),
        ));
        store.absorb(update(
            "c1",
            serde_json::json!({"sessionUpdate": "subagent_update", "subagentSessionId": "g1"}),
        ));
        store.absorb(update("s1", usage(1.0)));
        store.absorb(update("c1", usage(0.5)));
        store.absorb(update("g1", usage(0.25)));
        let total = store.tree_cost("s1").expect("priced");
        assert!((total.amount - 1.75).abs() < 1e-9, "{}", total.amount);
        assert!((store.tree_cost("c1").unwrap().amount - 0.75).abs() < 1e-9);
        store.absorb(update(
            "c1",
            serde_json::json!({
                "sessionUpdate": "subagent_update",
                "subagentSessionId": "g1",
                "usage": { "input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0, "cost": 2.0 },
            }),
        ));
        let total = store.tree_cost("s1").expect("priced");
        assert!((total.amount - 3.5).abs() < 1e-9, "{}", total.amount);
    }

    #[test]
    fn cost_status_defaults_to_recorded_and_preserves_known_free_usage() {
        use kage_client::wire::CostStatus;

        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        assert_eq!(store.tree_cost_status("missing"), CostStatus::Recorded);
        assert_eq!(store.tree_cost_status("s1"), CostStatus::Recorded);
        assert!(store.tree_cost("s1").is_none());
        store.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({
                "sessionId": "s1",
                "update": usage_cost(0.0, "USD"),
            }),
        });
        assert_eq!(store.tree_cost_status("s1"), CostStatus::Recorded);
        assert_eq!(store.tree_cost("s1").unwrap().amount, 0.0);
        assert_eq!(
            crate::cost::tree_label(&store, "s1", 2).as_deref(),
            Some("USD 0.00")
        );
    }

    #[test]
    fn cost_status_includes_unpriced_descendants_but_not_unrelated_sessions() {
        use kage_client::wire::CostStatus;

        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        open_session(&mut store, 4, "other");
        let update = |session: &str, update: serde_json::Value| Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({ "sessionId": session, "update": update }),
        };
        store.absorb(update(
            "s1",
            usage_with_status(Some(1.2), "USD", CostStatus::Estimated),
        ));
        store.absorb(update(
            "other",
            usage_with_status(None, "USD", CostStatus::Incomplete),
        ));
        assert_eq!(store.tree_cost_status("s1"), CostStatus::Estimated);
        assert_eq!(
            crate::cost::tree_label(&store, "s1", 2).as_deref(),
            Some("~USD 1.20")
        );
        store.absorb(update(
            "s1",
            serde_json::json!({
                "sessionUpdate": "subagent_update", "subagentSessionId": "c1",
            }),
        ));
        store.absorb(update(
            "c1",
            serde_json::json!({
                "sessionUpdate": "subagent_update", "subagentSessionId": "g1",
            }),
        ));
        store.absorb(update(
            "g1",
            usage_with_status(None, "USD", CostStatus::Incomplete),
        ));
        assert_eq!(store.tree_cost_status("s1"), CostStatus::Incomplete);
        assert_eq!(store.tree_cost_status("c1"), CostStatus::Incomplete);
        assert_eq!(store.tree_cost_status("g1"), CostStatus::Incomplete);
        assert_eq!(store.tree_cost("s1").unwrap().amount, 1.2);
        assert!(store.tree_cost("c1").is_none());
        assert_eq!(
            crate::cost::tree_label(&store, "s1", 2).as_deref(),
            Some("USD 1.20 (partial)")
        );
        assert_eq!(
            crate::cost::tree_label(&store, "c1", 2).as_deref(),
            Some("cost unknown")
        );
    }

    #[test]
    fn reported_cost_status_and_amount_override_the_child_together() {
        use kage_client::wire::CostStatus;

        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        let update = |session: &str, update: serde_json::Value| Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({ "sessionId": session, "update": update }),
        };
        let reported = |amount: f64, status: CostStatus| {
            serde_json::json!({
                "sessionUpdate": "subagent_update", "subagentSessionId": "c1",
                "usage": { "input": 1, "output": 1, "cost": amount, "costStatus": status },
            })
        };
        store.absorb(update("s1", usage_cost(1.0, "USD")));
        store.absorb(update(
            "s1",
            serde_json::json!({
                "sessionUpdate": "subagent_update", "subagentSessionId": "c1",
            }),
        ));
        store.absorb(update(
            "c1",
            usage_with_status(None, "EUR", CostStatus::Incomplete),
        ));
        assert_eq!(store.tree_cost_status("s1"), CostStatus::Incomplete);
        store.absorb(update("s1", reported(2.0, CostStatus::Recorded)));
        assert_eq!(store.tree_cost_status("s1"), CostStatus::Recorded);
        assert_eq!(store.tree_cost_status("c1"), CostStatus::Recorded);
        assert_eq!(store.tree_cost("s1").unwrap().amount, 3.0);
        store.absorb(update("c1", usage_cost(9.0, "EUR")));
        store.absorb(update("s1", reported(2.0, CostStatus::Estimated)));
        assert_eq!(store.tree_cost_status("s1"), CostStatus::Estimated);
        assert_eq!(store.tree_costs("s1").len(), 1);
        assert_eq!(store.tree_cost("s1").unwrap().amount, 3.0);
        store.absorb(update("s1", reported(0.0, CostStatus::Incomplete)));
        assert_eq!(store.tree_cost_status("s1"), CostStatus::Incomplete);
        assert_eq!(store.tree_cost_status("c1"), CostStatus::Incomplete);
        assert_eq!(store.tree_cost("s1").unwrap().amount, 1.0);
        assert_eq!(store.tree_cost("c1").unwrap().amount, 0.0);
        assert_eq!(
            crate::cost::tree_label(&store, "c1", 2).as_deref(),
            Some("cost unknown")
        );
    }

    fn usage_with_status(
        amount: Option<f64>,
        currency: &str,
        status: kage_client::wire::CostStatus,
    ) -> serde_json::Value {
        serde_json::json!({
            "sessionUpdate": "usage_update", "used": 10, "size": 100,
            "cost": amount.map(|amount| serde_json::json!({ "amount": amount, "currency": currency })),
            "_meta": { "kage": {
                "input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0, "costStatus": status,
            } },
        })
    }

    #[test]
    fn the_card_sees_the_asks_of_the_active_tree_only() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        open_session(&mut store, 4, "s2");
        store.set_active("s1");
        store.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({
                "sessionId": "s1",
                "update": {"sessionUpdate": "subagent_update", "subagentSessionId": "c1", "state": "running"},
            }),
        });
        let ask = |id: u64, session: &str| Frame::Request {
            id: RequestId::Number(id),
            method: "session/request_permission".into(),
            params: serde_json::json!({
                "sessionId": session,
                "toolCall": {"toolCallId": format!("call_{id}"), "title": "shell"},
                "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}],
            }),
        };
        store.absorb(ask(70, "s2"));
        store.absorb(ask(71, "c1"));
        store.absorb(ask(72, "s1"));
        let mut asked: Vec<&str> = store.active_asks().into_iter().map(|(id, _)| id).collect();
        asked.sort_unstable();
        assert_eq!(asked, ["c1", "s1"], "a child's ask shows on its parent");
        store.show_welcome();
        assert!(store.active_asks().is_empty(), "the welcome shows no card");
    }

    #[test]
    fn rejecting_a_plan_turns_plan_mode_off() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        let mode = |value: &str| Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "s1", "update": {
                "sessionUpdate": "config_option_update",
                "configOptions": [{
                    "id": "mode", "name": "Mode", "type": "select", "currentValue": value,
                    "options": [
                        {"value": "ask", "name": "Ask First"},
                        {"value": "plan", "name": "Plan"},
                    ],
                }],
            }}),
        };
        store.absorb(mode("ask"));
        store.absorb(mode("plan"));
        store.absorb(Frame::Request {
            id: RequestId::Number(70),
            method: "session/request_permission".into(),
            params: serde_json::json!({
                "sessionId": "s1",
                "toolCall": {"toolCallId": "call_p", "title": "exit_plan"},
                "options": [
                    {"optionId": "approve", "name": "Approve", "kind": "allow_once"},
                    {"optionId": "revise", "name": "Revise", "kind": "reject_once"},
                    {"optionId": "reject", "name": "Reject", "kind": "reject_once"},
                ],
            }),
        });
        let _ = store.take_outgoing();
        assert!(store.review_plan(PlanChoice::Reject, None));
        assert_eq!(store.permission_mode().as_deref(), Some("ask"));
        let sent = store.take_outgoing();
        assert_eq!(
            sent[0].to_value()["result"]["outcome"]["optionId"],
            "reject"
        );
        assert_eq!(sent[1].to_value()["params"]["value"], "ask");
    }

    /// The id of the request for `wanted` among `frames`.
    fn request_of(frames: &[Frame], wanted: &str) -> u64 {
        let asked = frames.iter().find_map(|frame| match frame {
            Frame::Request {
                id: RequestId::Number(id),
                method,
                ..
            } if method == wanted => Some(*id),
            _ => None,
        });
        asked.expect("the request went out")
    }

    #[test]
    fn the_list_follows_what_other_clients_do() {
        let mut store = welcome_store();
        let listed = |ids: &[&str]| {
            let sessions: Vec<_> = ids
                .iter()
                .map(|id| serde_json::json!({"sessionId": id, "cwd": "/w"}))
                .collect();
            serde_json::json!({"sessions": sessions, "nextCursor": "50"})
        };
        let ids = |store: &Store| {
            let directory = store.state().directory.iter();
            directory
                .map(|info| info.session_id.clone())
                .collect::<Vec<_>>()
        };
        let id = store.client.list_newest_sessions();
        let _ = store.take_outgoing();
        store.absorb(Frame::Success {
            id: RequestId::Number(id),
            result: listed(&["a", "b"]),
        });
        assert!(
            store.take_outgoing().is_empty(),
            "the older pages are there"
        );

        store.absorb(Frame::Notification {
            method: "_kage/sessions/changed".into(),
            params: serde_json::json!({"deleted": ["a"]}),
        });
        assert_eq!(ids(&store), ["b"]);
        let asked = request_of(&store.take_outgoing(), "session/list");
        store.absorb(Frame::Success {
            id: RequestId::Number(asked),
            result: listed(&["c", "b"]),
        });
        assert_eq!(ids(&store), ["b", "c"]);
    }

    #[test]
    fn what_the_settings_wait_for_ends_with_the_connection() {
        let ask = |store: &mut Store| {
            store.remove_plugin("web");
            store.ask_engine_options();
            let probe = kage_client::wire::ProviderProbe::default();
            [
                store.config_submit(&["mcp", "servers", "web"], None),
                store.config_test(probe),
                store.ask_directory(None, None),
                store.ask_folders(None),
                store.ask_registry(false),
                store.install_package("web", false),
            ]
        };
        let failures = |store: &mut Store, ids: [u64; 6]| {
            let [form, test, directory, folders, registry, install] = ids;
            let mut said = vec![
                store.write_outcome(form).cloned().map(Result::unwrap_err),
                store.test_result(test).map(|test| test.message.clone()),
                store.directory(directory).cloned().map(Result::unwrap_err),
                store.folders(folders).cloned().map(Result::unwrap_err),
                store.registry(registry).cloned().map(Result::unwrap_err),
                store.registry_install(install).map(|read| {
                    let why = read.as_ref().unwrap_err();
                    why.message.clone()
                }),
                store.settings_error().map(str::to_owned),
            ];
            said.extend(store.take_notes().into_iter().map(|note| Some(note.text)));
            said
        };
        let mut lost = vec![Some("The connection was lost".to_owned()); 7];
        lost.push(Some(
            "The plugin was not removed: The connection was lost".to_owned(),
        ));

        let mut store = welcome_store();
        let asked = ask(&mut store);
        assert_eq!(failures(&mut store, asked), vec![None; 7]);
        let _ = store.take_outgoing();
        store.set_connect(State::Closed);
        assert_eq!(failures(&mut store, asked), lost);

        let asked = ask(&mut store);
        assert_eq!(failures(&mut store, asked), lost, "no link, no wait");
        assert!(store.take_outgoing().is_empty(), "nothing is sent later");

        store.set_connect(State::Connected);
        run_commands(&mut store);
        let started = request_of(&store.take_outgoing(), "initialize");
        store.absorb(init_answer_on(started, Some("0.1.0"), true, true));
        let _ = store.take_outgoing();
        store.ask_at_boot();
        let options = request_of(&store.take_outgoing(), "_kage/options/list");
        store.absorb(Frame::Success {
            id: RequestId::Number(options),
            result: serde_json::json!({"options": []}),
        });
        assert_eq!(store.settings_error(), None, "asked for again by itself");
        let again = store.ask_folders(None);
        let _ = store.take_outgoing();
        assert!(store.folders(again).is_none());
        store.absorb(Frame::Success {
            id: RequestId::Number(again),
            result: serde_json::json!({"path": "/w", "folders": []}),
        });
        assert!(store.folders(again).is_some_and(Result::is_ok));
    }

    #[test]
    fn what_kage_refuses_says_why() {
        let mut store = welcome_store();
        let broken = "/c/kage.config.stav:3:9: expected a value";
        let refuse = |store: &mut Store, method: &str| {
            let id = request_of(&store.take_outgoing(), method);
            store.absorb(Frame::Failure {
                id: RequestId::Number(id),
                error: kage_client::RpcError::new(-32603, broken),
            });
            let notes = store.take_notes();
            notes.into_iter().map(|note| note.text).collect::<Vec<_>>()
        };
        store.open_with_prompt("hello");
        assert_eq!(
            refuse(&mut store, "session/new"),
            [format!("The session did not start: {broken}")]
        );
        let shown = store.options_rev();
        store.set_engine_option("max_retries", serde_json::json!(5));
        assert_eq!(
            refuse(&mut store, "_kage/options/set"),
            [format!("The setting was not saved: {broken}")]
        );
        assert_ne!(store.options_rev(), shown, "the control goes back");

        store.config_set(&["permissions", "mode"], Some("plan".into()));
        assert_eq!(
            refuse(&mut store, "_kage/config/set"),
            [format!("The setting was not saved: {broken}")]
        );
        let write = store.config_submit(&["mcp", "servers", "web"], None);
        assert!(refuse(&mut store, "_kage/config/set").is_empty());
        assert_eq!(
            store.write_outcome(write),
            Some(&Err(broken.to_owned())),
            "the form says it"
        );
    }

    #[test]
    fn the_start_screen_follows_the_models_and_agents_of_the_config() {
        let mut store = welcome_store();
        store.client.models_list();
        let id = request_of(&store.take_outgoing(), "_kage/models/list");
        store.absorb(Frame::Success {
            id: RequestId::Number(id),
            result: serde_json::json!({
                "providers": [{"id": "p", "name": "P", "models": [
                    {"id": "p/m", "name": "M", "thinking": [], "images": false},
                ]}],
                "configOptions": [{
                    "id": "model", "name": "Model", "type": "select", "currentValue": "p/m",
                    "options": [{"value": "p/m", "name": "M"}],
                }],
            }),
        });
        let model = store.composer_option("model").unwrap();
        assert_eq!(
            model.current_value, "p/m",
            "the first provider gave a model"
        );

        store.config = Some(serde_json::json!({"acp": {"agents": {"helper": {}}}}));
        let offers = |store: &Store| {
            let model = store.composer_option("model").unwrap();
            model
                .options
                .iter()
                .any(|choice| choice.value == "acp:helper")
        };
        assert!(!offers(&store), "this host runs no outside agents");
        store.handshake(false);
        let id = request_of(&store.take_outgoing(), "initialize");
        store.absorb(Frame::Success {
            id: RequestId::Number(id),
            result: serde_json::json!({
                "protocolVersion": 1, "agentCapabilities": {},
                "_meta": {"kage": {"externalSessions": true, "configOptions": [model]}},
            }),
        });
        assert!(offers(&store));
    }

    #[test]
    fn a_config_that_cannot_be_read_is_told_once_until_it_can() {
        let mut store = welcome_store();
        let read = |store: &mut Store, answer: Option<&str>| {
            store.take_outgoing();
            store.ask_config();
            let id = RequestId::Number(request_of(&store.take_outgoing(), "_kage/config/get"));
            store.absorb(match answer {
                Some(why) => Frame::Failure {
                    id,
                    error: kage_client::RpcError::new(-32603, why),
                },
                None => Frame::Success {
                    id,
                    result: serde_json::json!({ "config": {} }),
                },
            });
            (
                store.take_notes().len(),
                store.settings_error().map(str::to_owned),
            )
        };
        let broken = Some("line 8".to_owned());
        assert_eq!(read(&mut store, broken.as_deref()), (1, broken.clone()));
        assert_eq!(read(&mut store, broken.as_deref()), (0, broken.clone()));
        assert_eq!(read(&mut store, None), (0, None));
        assert_eq!(read(&mut store, broken.as_deref()), (1, broken));
    }

    #[test]
    fn a_refused_prompt_says_why_once() {
        let mut store = welcome_store();
        store.new_session();
        let id = request_of(&store.take_outgoing(), "session/new");
        store.absorb(Frame::Success {
            id: RequestId::Number(id),
            result: serde_json::json!({ "sessionId": "s" }),
        });
        let refuse = |store: &mut Store, told: bool| {
            let _ = store.submit("go");
            let id = request_of(&store.take_outgoing(), "session/prompt");
            if told {
                let text = "No model is set".to_owned();
                store.client.add_notice("s", NoticeTone::Error, text);
            }
            store.absorb(Frame::Failure {
                id: RequestId::Number(id),
                error: kage_client::RpcError::new(-32603, "no model is set"),
            });
            let items = &store.state().session("s").unwrap().items;
            let notices = items.iter().filter(
                |item| matches!(item, TranscriptItem::Notice { text, .. } if text == "No model is set"),
            );
            notices.count()
        };
        assert_eq!(refuse(&mut store, false), 1);
        assert_eq!(refuse(&mut store, true), 2, "the run told already");
    }

    #[test]
    fn a_prompt_that_waits_for_another_window_shows_no_error() {
        let mut store = welcome_store();
        store.new_session();
        let id = request_of(&store.take_outgoing(), "session/new");
        store.absorb(Frame::Success {
            id: RequestId::Number(id),
            result: serde_json::json!({ "sessionId": "s" }),
        });
        let _ = store.submit("go");
        let id = request_of(&store.take_outgoing(), "session/prompt");
        let busy = kage_client::wire::SESSION_BUSY;
        store.absorb(Frame::Failure {
            id: RequestId::Number(id),
            error: kage_client::RpcError::new(busy, "session is busy"),
        });
        let session = store.state().session("s").unwrap();
        assert_eq!(session.queue.len(), 1);
        assert!(session.items.is_empty());
    }

    #[test]
    fn a_browser_starts_in_the_folder_of_the_newest_session() {
        let mut store = Store::new("", false);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        store.absorb(init_answer(Some("0.1.0"), true, true));
        let id = request_of(&store.take_outgoing(), "session/list");
        store.absorb(Frame::Success {
            id: RequestId::Number(id),
            result: serde_json::json!({"sessions": [
                {"sessionId": "a", "cwd": "/old", "updatedAt": "2026-12-30T10:00:00Z"},
                {"sessionId": "b", "cwd": "/new", "updatedAt": "2026-12-31T10:00:00Z"},
            ]}),
        });
        assert_eq!(store.session_dir(), Some("/new"));
        store.new_session();
        let asked = store.take_outgoing();
        let new = asked.iter().map(Frame::to_value);
        let new = new.filter(|frame| frame["method"] == "session/new");
        let cwds: Vec<_> = new.map(|frame| frame["params"]["cwd"].clone()).collect();
        assert_eq!(cwds, ["/new"]);
    }

    #[test]
    fn opening_a_deleted_session_says_so_and_leaves_it() {
        let mut store = welcome_store();
        store.set_active("gone");
        let load = request_of(&store.take_outgoing(), "session/load");
        store.absorb(Frame::Failure {
            id: RequestId::Number(load),
            error: kage_client::RpcError::new(-32602, "unknown session gone"),
        });
        assert!(store.active.is_none(), "the start screen is back");
        assert!(store.take_outgoing().is_empty(), "no second try");
        let notes = store.take_notes();
        assert!(notes.iter().any(|note| note.text.contains("deleted")));
        assert!(store.state().sessions.is_empty(), "it left the sidebar");
    }

    #[test]
    fn a_deleted_session_leaves_what_was_written_in_it_on_the_start_screen() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        open_session(&mut store, 4, "s2");
        store.set_active("s1");
        store.follow_draft(Draft::default);
        let _ = store.submit("go");
        let _ = store.submit("then this");
        store.keep_draft(Some("s2"), "for the other".into());
        let prompt = store.active_session().unwrap().items.len() - 1;
        store.edit_prompt(prompt, Draft::from("set aside")).unwrap();

        store.set_connect(State::Connecting);
        store.set_connect(State::Connected);
        run_commands(&mut store);
        let asked = store.take_outgoing();
        let loads = asked.iter().map(Frame::to_value);
        for load in loads.filter(|frame| frame["method"] == "session/load") {
            store.absorb(Frame::Failure {
                id: RequestId::Number(load["id"].as_u64().unwrap()),
                error: kage_client::RpcError::new(-32602, "unknown session"),
            });
        }
        assert!(store.active.is_none());
        let shown = || panic!("what the box shows stays there");
        assert!(store.follow_draft(shown).is_none());
        let moved = store.take_returned_prompt().expect("the box gets them");
        for text in ["go", "then this", "for the other", "set aside"] {
            assert!(moved.text.contains(text), "{text}: {}", moved.text);
        }
    }

    #[test]
    fn an_exported_conversation_is_named_after_its_title() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        store.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "s1", "update": {
                "sessionUpdate": "session_info_update",
                "title": "Fix: the ../login page!",
            }}),
        });
        assert!(store.export());
        let id = request_of(&store.take_outgoing(), "_kage/session/export");
        store.absorb(Frame::Success {
            id: RequestId::Number(id),
            result: serde_json::json!({"markdown": "# hi"}),
        });
        let (name, text) = store.take_exported().expect("there is a file to save");
        assert_eq!(
            (name.as_str(), text.as_str()),
            ("fix-the-login-page.md", "# hi")
        );
        assert!(store.take_exported().is_none(), "it is saved once");
    }

    #[test]
    fn a_message_the_model_never_read_returns_to_its_own_session() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        open_session(&mut store, 4, "s2");
        store.set_active("s1");
        let _ = store.submit("go");
        store.steer("also the docs").expect("the run takes a steer");
        let stopped = Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "s1", "update": {
                "sessionUpdate": "_kage/prompt_withdrawn", "delivery": "steer",
                "content": [{"type": "text", "text": "also the docs"}],
            }}),
        };
        store.set_active("s2");
        store.absorb(stopped);
        assert!(store.take_returned_prompt().is_none(), "s2 is on screen");
        let draft = store.state().session("s1").unwrap().draft.clone();
        assert_eq!(draft.unwrap().text, "also the docs");
    }

    #[test]
    fn a_fork_past_the_end_of_the_transcript_is_refused_not_a_panic() {
        let mut store = three_prompts();
        let count = store.active_session().unwrap().items.len();
        assert!(count < 5, "the fixture is short");

        assert!(!store.fork(Some(count + 2)), "a stale index refuses");
        assert!(!store.fork(Some(usize::MAX)), "no overflow, no panic");
        assert!(
            store.take_outgoing().is_empty(),
            "a refused fork sends nothing"
        );
        let notes = store.take_notes();
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].tone, NoticeTone::Warn);

        assert!(
            store.fork(Some(count - 1)),
            "the last item still forks whole"
        );
        assert!(!store.take_outgoing().is_empty());
    }

    #[test]
    fn a_second_fs_read_waits_and_answers_land_under_their_own_path() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        open_session(&mut store, 4, "s2");
        store.set_active("s1");
        let _ = store.take_outgoing();

        assert!(store.fs_read("a.rs"));
        assert!(
            !store.fs_read("b.rs"),
            "one read at a time, so answers cannot swap paths"
        );
        let sent = requests(store.take_outgoing());
        assert_eq!(sent.len(), 1, "only the first read went out");
        let (id, method, params) = &sent[0];
        assert_eq!(method, "_kage/fs");
        assert_eq!(params["op"], "read");
        assert_eq!(params["path"], "a.rs");

        store.absorb(Frame::Failure {
            id: id.clone(),
            error: kage_client::RpcError {
                code: -32603,
                message: "gone".into(),
                data: None,
            },
        });
        assert!(store.fs_read("b.rs"), "a failed read frees the slot");
        let sent = requests(store.take_outgoing());
        let (id, ..) = sent.first().expect("the second read went out").clone();
        store.absorb(Frame::Success {
            id,
            result: serde_json::json!({"op": "read", "content": "b", "truncated": false, "binary": false}),
        });
        let (path, read) = store.fs_preview("s1").expect("the answer landed");
        assert_eq!(path, "b.rs");
        assert_eq!(read.content, "b");
        assert!(
            store.fs_preview("s2").is_none(),
            "the answer carries the session that asked"
        );
    }

    #[test]
    fn a_session_another_kage_records_reads_until_released_then_reloads() {
        let mut store = welcome_store();
        store.set_active("rec-1");
        let (load, ..) = requests(store.take_outgoing()).remove(0);
        let notice = |kind: &str| Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({
                "sessionId": "rec-1",
                "update": {
                    "sessionUpdate": "_kage/notice",
                    "tone": "warn",
                    "text": "held elsewhere",
                    "kind": kind,
                },
            }),
        };
        store.absorb(notice(kage_client::wire::READ_ONLY_NOTICE_KIND));
        store.absorb(Frame::Success {
            id: load,
            result: serde_json::json!({}),
        });
        assert_eq!(store.active_read_only(), Some("held elsewhere"));
        assert!(!store.set_option("model", "other/m"), "settings stay put");
        assert!(requests(store.take_outgoing()).is_empty());
        let _ = store.take_notes();

        store.absorb(notice(kage_client::wire::RELEASED_NOTICE_KIND));
        assert_eq!(store.active_read_only(), None);
        let sent = requests(store.take_outgoing());
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].1, "session/load");
        assert_eq!(sent[0].2["sessionId"], "rec-1");
        assert!(
            store
                .take_notes()
                .iter()
                .any(|note| note.text.contains("open here now"))
        );
    }

    #[test]
    fn a_failed_load_retries_once_and_then_says_so() {
        let mut store = welcome_store();
        store.set_active("rec-1");
        let (id, method, params) = requests(store.take_outgoing()).remove(0);
        assert_eq!(method, "session/load");
        assert_eq!(params["sessionId"], "rec-1");

        store.absorb(Frame::Failure {
            id,
            error: kage_client::RpcError {
                code: -32603,
                message: "engine hiccup".into(),
                data: None,
            },
        });
        let sent = requests(store.take_outgoing());
        assert_eq!(sent.len(), 1, "the load is retried once");
        let (retry, method, params) = &sent[0];
        assert_eq!(method, "session/load");
        assert_eq!(params["sessionId"], "rec-1");
        store.absorb(Frame::Success {
            id: retry.clone(),
            result: serde_json::json!({}),
        });
        assert!(store.take_notes().is_empty(), "the retry landed quietly");

        store.set_active("rec-2");
        let (first, ..) = requests(store.take_outgoing()).remove(0);
        store.absorb(Frame::Failure {
            id: first,
            error: kage_client::RpcError {
                code: -32603,
                message: "down".into(),
                data: None,
            },
        });
        let (retry, ..) = requests(store.take_outgoing()).remove(0);
        store.absorb(Frame::Failure {
            id: retry,
            error: kage_client::RpcError {
                code: -32603,
                message: "still down".into(),
                data: None,
            },
        });
        assert!(requests(store.take_outgoing()).is_empty(), "no third try");
        let notes = store.take_notes();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].tone, NoticeTone::Warn);
        assert!(
            notes[0].text.ends_with("failed: still down."),
            "the note gives the engine's reason: {}",
            notes[0].text
        );
    }

    #[test]
    fn a_final_link_loss_notes_the_run_it_lost() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        store.prompt("busy");
        let _ = store.take_outgoing();

        store.set_connect(State::Reconnecting {
            attempt: 1,
            delay: std::time::Duration::from_secs(1),
        });
        assert!(
            store.take_notes().is_empty(),
            "a reconnect may resume the run"
        );
        store.set_connect(State::Closed);
        let notes = store.take_notes();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].tone, NoticeTone::Warn);

        store.set_connect(State::Closed);
        assert!(store.take_notes().is_empty(), "the loss is reported once");
    }

    #[test]
    fn retry_discards_tool_timing_even_when_the_notice_keeps_the_length() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        store.prompt("busy");
        let send = |store: &mut Store, update| {
            store.absorb(Frame::Notification {
                method: "session/update".into(),
                params: serde_json::json!({"sessionId": "s1", "update": update}),
            });
        };
        send(
            &mut store,
            serde_json::json!({"sessionUpdate": "_kage/message", "messageId": "m", "phase": "start"}),
        );
        send(
            &mut store,
            serde_json::json!({"sessionUpdate": "tool_call", "toolCallId": "reused", "title": "read", "kind": "read", "status": "in_progress"}),
        );
        send(
            &mut store,
            serde_json::json!({"sessionUpdate": "tool_call_update", "toolCallId": "reused", "status": "completed"}),
        );
        assert!(store.timings("s1").unwrap().tool(1).is_some());
        send(
            &mut store,
            serde_json::json!({"sessionUpdate": "tool_call", "toolCallId": "reused", "title": "read", "kind": "read", "status": "pending"}),
        );
        let before = store.state().session("s1").unwrap().items.len();
        send(
            &mut store,
            serde_json::json!({"sessionUpdate": "_kage/provider_retry", "messageId": "m", "attempt": 1, "maxAttempts": 3, "waitSecs": 0, "waitMs": 250, "error": "busy"}),
        );
        assert_eq!(store.state().session("s1").unwrap().items.len(), before);
        assert!(store.timings("s1").unwrap().tool(1).is_some());
        send(
            &mut store,
            serde_json::json!({"sessionUpdate": "_kage/message", "messageId": "next", "phase": "start"}),
        );
        send(
            &mut store,
            serde_json::json!({"sessionUpdate": "tool_call", "toolCallId": "reused", "title": "read", "kind": "read", "status": "completed"}),
        );
        assert_eq!(store.timings("s1").unwrap().tool(3), None);
    }

    #[test]
    fn a_closed_session_leaves_no_timings_behind() {
        let mut store = three_prompts();
        assert!(store.timings("s1").is_some(), "the run left measured times");

        store.close_active();
        let sent = requests(store.take_outgoing());
        let (close, ..) = sent
            .iter()
            .find(|(_, method, _)| method == "session/close")
            .expect("the close went out");
        store.absorb(Frame::Success {
            id: close.clone(),
            result: serde_json::json!({}),
        });
        assert!(
            store.timings("s1").is_none(),
            "the closed session's times go with it"
        );
    }

    #[test]
    fn the_cost_reports_per_currency_never_one_mixed_total() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        let update = |session: &str, update: serde_json::Value| Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({ "sessionId": session, "update": update }),
        };
        store.absorb(update(
            "s1",
            serde_json::json!({"sessionUpdate": "subagent_update", "subagentSessionId": "c1"}),
        ));
        store.absorb(update("s1", usage_cost(1.0, "USD")));
        store.absorb(update("c1", usage_cost(2.0, "EUR")));

        let costs = store.tree_costs("s1");
        assert_eq!(costs.len(), 2, "two currencies, two subtotals");
        assert!(
            costs
                .iter()
                .any(|cost| cost.currency == "USD" && (cost.amount - 1.0).abs() < 1e-9)
        );
        assert!(
            costs
                .iter()
                .any(|cost| cost.currency == "EUR" && (cost.amount - 2.0).abs() < 1e-9)
        );
        assert!(
            store.tree_cost("s1").is_none(),
            "a mixed tree is not silently one total"
        );
    }

    /// A usage update carrying a cost in `currency`.
    fn usage_cost(amount: f64, currency: &str) -> serde_json::Value {
        serde_json::json!({
            "sessionUpdate": "usage_update",
            "used": 10,
            "size": 100,
            "cost": { "amount": amount, "currency": currency },
        })
    }

    #[test]
    fn a_prompt_sent_during_a_dip_survives_the_handshake() {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        store.set_connect(State::Reconnecting {
            attempt: 1,
            delay: std::time::Duration::from_secs(1),
        });

        assert!(store.prompt("mid-dip"));
        let outgoing = store.take_outgoing();
        assert!(
            matches!(&outgoing[0], Frame::Request { method, .. } if method == "session/prompt"),
            "the prompt frame is produced for the shell to buffer"
        );

        store.set_connect(State::Connected);
        assert_eq!(
            store.take_commands(),
            vec![Command::Handshake {
                replay_sessions: true
            }]
        );
        store.handshake(true);
        let mut methods: Vec<String> = requests(store.take_outgoing())
            .into_iter()
            .map(|(_, method, _)| method)
            .collect();
        methods.sort();
        assert_eq!(
            methods,
            ["initialize", "session/load"],
            "the session replays"
        );
    }

    /// The requests in `frames` as (id, method, params).
    fn requests(frames: Vec<Frame>) -> Vec<(RequestId, String, serde_json::Value)> {
        frames
            .into_iter()
            .filter_map(|frame| match frame {
                Frame::Request { id, method, params } => Some((id, method, params)),
                _ => None,
            })
            .collect()
    }

    /// A store on session `s1`, titled "Parser", that ran the prompts
    /// "again", "next" and "again".
    fn three_prompts() -> Store {
        let mut store = welcome_store();
        open_session(&mut store, 3, "s1");
        store.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({
                "sessionId": "s1",
                "update": {"sessionUpdate": "session_info_update", "title": "Parser"},
            }),
        });
        for text in ["again", "next", "again"] {
            store.prompt(text);
            let (id, ..) = requests(store.take_outgoing()).remove(0);
            store.absorb(Frame::Success {
                id,
                result: serde_json::json!({"stopReason": "end_turn"}),
            });
        }
        let _ = store.take_outgoing();
        store
    }

    /// Answers the fork request in `frames` with copy `to`, then the
    /// copy's load, and returns what the store sent meanwhile.
    fn land_fork(
        store: &mut Store,
        frames: Vec<Frame>,
        to: &str,
    ) -> Vec<(RequestId, String, serde_json::Value)> {
        let (fork, ..) = requests(frames)
            .into_iter()
            .find(|(_, method, _)| method == "_kage/session/fork")
            .expect("a fork request");
        store.absorb(Frame::Success {
            id: fork,
            result: serde_json::json!({"sessionId": to}),
        });
        let mut sent = requests(store.take_outgoing());
        let load = sent
            .iter()
            .find(|(_, method, _)| method == "session/load")
            .map(|(id, ..)| id.clone())
            .expect("the copy loads");
        store.absorb(Frame::Success {
            id: load,
            result: serde_json::json!({}),
        });
        sent.extend(requests(store.take_outgoing()));
        sent
    }

    #[test]
    fn a_fork_keeps_the_turn_it_starts_from_and_opens_the_copy() {
        let mut store = three_prompts();
        let first = store
            .active_session()
            .unwrap()
            .items
            .iter()
            .position(|item| matches!(item, TranscriptItem::User { .. }))
            .unwrap();

        assert!(store.fork(Some(first)));
        let frames = store.take_outgoing();
        let (_, _, params) = requests(frames.clone()).remove(0);
        assert_eq!(
            params["before"],
            serde_json::json!({"text": "next", "occurrence": 0, "later": 0})
        );
        let sent = land_fork(&mut store, frames, "s2");
        assert!(sent.iter().any(|(_, method, _)| method == "session/list"));
        assert_eq!(store.active_id(), Some("s2"));
        let notes = store.take_notes();
        assert_eq!(notes.len(), 1);
        assert_eq!(
            (notes[0].tone, notes[0].text.as_str()),
            (NoticeTone::Success, "Forked \"Parser\"")
        );
    }

    #[test]
    fn a_rewind_drops_the_prompt_in_place_and_returns_it() {
        let mut store = three_prompts();
        let last = store
            .active_session()
            .unwrap()
            .items
            .iter()
            .rposition(|item| matches!(item, TranscriptItem::User { .. }))
            .unwrap();

        assert!(store.rewind(last, RewindWhat::Conversation, ChangedFiles::Ask));
        let (id, method, params) = requests(store.take_outgoing()).remove(0);
        assert_eq!(method, "_kage/session/rewind");
        assert_eq!(params["sessionId"], "s1");
        assert_eq!(
            params["before"],
            serde_json::json!({"text": "again", "occurrence": 1, "later": 0})
        );
        store.absorb(Frame::Success {
            id,
            result: serde_json::json!({"prompt": [{"type": "text", "text": "again"}]}),
        });
        assert_eq!(store.active_id(), Some("s1"), "no copy opens");
        assert_eq!(
            store
                .take_returned_prompt()
                .map(|prompt| prompt.text)
                .as_deref(),
            Some("again")
        );
    }

    #[test]
    fn a_rewind_lists_the_files_from_its_prompt_on_and_asks_about_changed_ones() {
        let mut store = three_prompts();
        let last = store
            .active_session()
            .unwrap()
            .items
            .iter()
            .rposition(|item| matches!(item, TranscriptItem::User { .. }))
            .unwrap();
        store.ask_rewind(last);
        let (id, method, _) = requests(store.take_outgoing()).remove(0);
        assert_eq!(method, "_kage/session/prompts");
        let text = |text| serde_json::json!([{"type": "text", "text": text}]);
        store.absorb(Frame::Success {
            id,
            result: serde_json::json!({"prompts": [
                {"at": "1", "prompt": text("again"), "files": ["old.rs"]},
                {"at": "2", "prompt": text("again"), "files": ["new.rs"]},
            ]}),
        });
        assert_eq!(store.rewind_ask().unwrap().files, ["new.rs"]);

        assert!(store.rewind(last, RewindWhat::Both, ChangedFiles::Ask));
        let (id, _, params) = requests(store.take_outgoing()).remove(0);
        assert_eq!(params["what"], "both");
        store.absorb(Frame::Success {
            id,
            result: serde_json::json!({"changed": ["new.rs"]}),
        });
        assert!(store.take_rewind_asks());
        assert_eq!(store.rewind_ask().unwrap().changed, ["new.rs"]);
        assert!(
            store.take_returned_prompt().is_none(),
            "nothing was rewound"
        );
    }

    /// Answers the listing of the prompts that was asked for, with entry ids
    /// from 0 on.
    fn list_prompts(store: &mut Store, texts: &[&str]) {
        let asked = requests(store.take_outgoing()).into_iter();
        let (id, ..) = asked
            .into_iter()
            .find(|(_, method, _)| method == "_kage/session/prompts")
            .expect("the prompts are asked for");
        let prompts: Vec<_> = texts
            .iter()
            .enumerate()
            .map(|(at, text)| {
                serde_json::json!({
                    "at": at.to_string(), "prompt": [{"type": "text", "text": text}],
                })
            })
            .collect();
        store.absorb(Frame::Success {
            id,
            result: serde_json::json!({ "prompts": prompts }),
        });
    }

    #[test]
    fn a_rewound_prompt_returns_to_its_own_session() {
        let mut store = three_prompts();
        let last = store.active_session().unwrap().items.len() - 1;
        assert!(store.rewind(last, RewindWhat::Conversation, ChangedFiles::Ask));
        let (id, ..) = requests(store.take_outgoing()).remove(0);
        store.show_welcome();
        let _ = store.follow_draft(Draft::default);
        store.absorb(Frame::Success {
            id,
            result: serde_json::json!({"prompt": [{"type": "text", "text": "again"}]}),
        });
        assert!(store.take_returned_prompt().is_none());
        assert_eq!(store.state().draft("s1").unwrap().text, "again");
    }

    /// Tells the store that the conversation of `s1` was replaced.
    fn replace(store: &mut Store) {
        store.absorb(Frame::Notification {
            method: "session/update".to_owned(),
            params: serde_json::json!({"sessionId": "s1", "update":
                {"sessionUpdate": "_kage/session_replaced"}}),
        });
    }

    #[test]
    fn an_edit_replaces_its_own_prompt_though_the_same_text_was_sent_since() {
        let mut store = three_prompts();
        let last = store.active_session().unwrap().items.len() - 1;
        let edited = store.edit_prompt(last, Draft::from("held")).unwrap();
        assert!(
            store.resend(edited.clone()).is_none(),
            "nothing names the prompt yet"
        );
        list_prompts(&mut store, &["again", "next", "again"]);
        replace(&mut store);
        list_prompts(&mut store, &["again", "next", "again", "again"]);
        assert_eq!(store.resend(edited).unwrap().text, "held");
        let (_, method, params) = requests(store.take_outgoing()).remove(0);
        assert_eq!(method, "_kage/session/rewind");
        assert_eq!(params["at"], "2");
    }

    #[test]
    fn an_edit_ends_once_its_prompt_is_gone() {
        let mut store = three_prompts();
        let _ = store.follow_draft(Draft::default);
        let last = store.active_session().unwrap().items.len() - 1;
        store.edit_prompt(last, Draft::from("held")).unwrap();
        list_prompts(&mut store, &["again", "next", "again"]);
        replace(&mut store);
        assert!(store.edits_prompt());
        list_prompts(&mut store, &["again"]);
        assert!(!store.edits_prompt());
        assert_eq!(store.take_returned_prompt().unwrap().text, "held");
    }

    #[test]
    fn a_refused_edit_goes_on_in_its_own_session() {
        let mut store = three_prompts();
        let _ = store.follow_draft(Draft::default);
        let edited = store.edit_prompt(1, Draft::default()).unwrap();
        list_prompts(&mut store, &["again", "next", "again"]);
        let _ = store.resend(edited.clone()).unwrap();
        let (rewind, ..) = requests(store.take_outgoing()).remove(0);
        store.show_welcome();
        let _ = store.follow_draft(|| Draft::from("typed since"));
        store.absorb(Frame::Failure {
            id: rewind,
            error: kage_client::RpcError::new(-32603, "a run is in flight"),
        });
        assert!(store.take_returned_prompt().is_none());
        assert!(store.take_refused_prompt(Draft::default).is_none());
        assert_eq!(store.state().draft("s1"), Some(&edited));
        store.set_active("s1");
        assert!(store.edits_prompt());
        assert_eq!(store.cancel_edit().unwrap().text, "typed since");
    }

    #[test]
    fn compact_and_rewind_wait_for_the_run_and_close_keeps_the_listing() {
        let mut store = three_prompts();
        store.prompt("busy");
        let _ = store.take_outgoing();
        assert!(!store.compact(), "compact waits for the run");
        assert!(
            !store.rewind(0, RewindWhat::Conversation, ChangedFiles::Ask),
            "a rewind waits for the run"
        );

        store.close_active();
        let methods: Vec<String> = requests(store.take_outgoing())
            .into_iter()
            .map(|(_, method, _)| method)
            .collect();
        assert_eq!(methods, ["session/close", "session/list"]);
        assert_eq!(store.active_id(), None);
    }

    #[test]
    fn the_welcome_offers_the_last_sessions_options_and_holds_a_choice() {
        let mut store = welcome_store();
        store.new_session();
        let (id, ..) = requests(store.take_outgoing()).remove(0);
        store.absorb(Frame::Success {
            id,
            result: serde_json::json!({
                "sessionId": "s1",
                "configOptions": [
                    {"id": "model", "name": "Model", "type": "select", "currentValue": "a:one",
                     "options": [{"value": "a:one", "name": "One"}, {"value": "a:two", "name": "Two"}]},
                    {"id": "swarm", "name": "Swarm", "type": "select", "currentValue": "on",
                     "options": [{"value": "off", "name": "Off"}, {"value": "on", "name": "On"}]},
                    {"id": "goal", "name": "Goal", "type": "select", "currentValue": "",
                     "options": []},
                ],
            }),
        });
        let ids: Vec<&str> = store
            .prefs()
            .template
            .iter()
            .map(|o| o.id.as_str())
            .collect();
        assert_eq!(
            ids,
            ["model", "swarm"],
            "only the options a new session starts from"
        );

        store.show_welcome();
        assert_eq!(
            store.composer_option("model").unwrap().current_value,
            "a:one"
        );
        assert!(
            store.set_option("model", "a:two"),
            "the welcome holds the choice"
        );
        assert_eq!(
            store.composer_option("model").unwrap().current_value,
            "a:two"
        );
        assert!(!store.swarm_on(), "a new session starts with swarm off");
        assert!(
            requests(store.take_outgoing()).is_empty(),
            "nothing goes out yet"
        );
    }

    #[test]
    fn errors_and_long_messages_stay_in_the_conversation() {
        let mut store = Store::new("/w", false);
        store.note(NoticeTone::Warn, "There is no session to compact.");
        store.note(NoticeTone::Error, "The preference was not saved.");
        store.note(NoticeTone::Info, "word ".repeat(30));
        let stays: Vec<bool> = store.take_notes().iter().map(|note| note.stays).collect();
        assert_eq!(stays, [false, true, true]);
    }

    #[test]
    fn a_kept_message_waits_for_the_streaming_answer() {
        let mut store = three_prompts();
        let id = store.active_id().unwrap().to_owned();
        assert!(store.submit("go on").is_some());
        store.take_outgoing();
        let answer = |text: &str| Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({
                "sessionId": id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": text}
                },
            }),
        };
        store.absorb(answer("one "));
        store.note(NoticeTone::Error, "The preference was not saved.");
        let note = store.take_notes().remove(0);
        assert!(store.keep_note(note));
        store.absorb(answer("two"));
        let items = &store.active_session().unwrap().items;
        assert!(
            matches!(items.last(), Some(TranscriptItem::Assistant { text }) if text == "one two"),
            "{items:?}"
        );
        store.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({
                "sessionId": id,
                "update": {
                    "sessionUpdate": "tool_call", "toolCallId": "t1",
                    "title": "read", "kind": "read", "status": "in_progress"
                },
            }),
        });
        let items = &store.active_session().unwrap().items;
        assert!(
            matches!(items.last(), Some(TranscriptItem::Notice { text, .. }) if text.contains("not saved")),
            "{items:?}"
        );
    }

    #[test]
    fn opening_a_session_leaves_its_row_where_it_was() {
        let mut store = welcome_store();
        store.client.list_sessions(None, None);
        let asked = requests(store.take_outgoing());
        let (request, ..) = asked
            .into_iter()
            .rfind(|(_, method, _)| method == "session/list")
            .unwrap();
        store.absorb(Frame::Success {
            id: request,
            result: serde_json::json!({ "sessions": [
                { "sessionId": "old", "cwd": "/a", "updatedAt": "2026-10-01T10:00:00Z" },
                { "sessionId": "new", "cwd": "/a", "updatedAt": "2026-10-01T11:00:00Z" },
            ]}),
        });
        let rows = |store: &Store| {
            crate::ui::sidebar::sidebar_entries(store)
                .into_iter()
                .map(|entry| (entry.id, entry.updated_at.is_some()))
                .collect::<Vec<_>>()
        };
        let before = rows(&store);
        store.load_child("old");
        store.absorb(Frame::Notification {
            method: "session/update".into(),
            params: serde_json::json!({
                "sessionId": "old",
                "update": { "sessionUpdate": "session_info_update", "title": "Old" },
            }),
        });
        assert!(store.state().sessions.contains_key("old"));
        assert_eq!(rows(&store), before);
        assert_eq!(before[0].0, "new");
    }

    #[test]
    fn the_models_are_asked_for_once_the_host_answers() {
        let mut store = welcome_store();
        store.ask_at_boot();
        let mut asked = || {
            let sent = requests(store.take_outgoing());
            store.ask_at_boot();
            sent.iter()
                .filter(|(_, method, _)| method == "_kage/models/list")
                .count()
        };
        assert_eq!(asked(), 1);
        assert_eq!(asked(), 0, "once per connection");
    }

    #[test]
    fn a_new_session_opens_with_the_model_the_welcome_shows() {
        let mut store = welcome_store();
        let mut open = |id: &str, model: &str| {
            store.show_welcome();
            store.new_session();
            let asked = requests(store.take_outgoing());
            let (request, ..) = asked
                .into_iter()
                .find(|(_, method, _)| method == "session/new")
                .unwrap();
            store.absorb(Frame::Success {
                id: request,
                result: serde_json::json!({
                    "sessionId": id,
                    "configOptions": [
                        {"id": "model", "name": "Model", "type": "select", "currentValue": model,
                         "options": [{"value": "a/one", "name": "One"}, {"value": "a/two", "name": "Two"}]},
                    ],
                }),
            });
            requests(store.take_outgoing())
                .into_iter()
                .filter(|(_, method, _)| method == "session/set_config_option")
                .map(|(.., params)| params["value"].clone())
                .collect::<Vec<_>>()
        };
        assert!(open("s1", "a/two").is_empty());
        assert_eq!(open("s2", "a/one"), ["a/two"], "the last session's model");
    }

    #[test]
    fn a_new_session_takes_what_was_shown_when_it_was_asked_for() {
        let mut store = welcome_store();
        let level = |model: &str, level: &str| serde_json::json!({"id": model, "name": model, "thinking": [level]});
        store.models = serde_json::from_value(serde_json::json!([
            {"id": "a", "name": "A", "models": [level("a/one", "low"), level("a/two", "xhigh")]},
        ]))
        .unwrap();
        let ask = |store: &mut Store| {
            store.show_welcome();
            store.new_session();
            requests(store.take_outgoing())
                .into_iter()
                .find(|(_, method, _)| method == "session/new")
                .unwrap()
                .0
        };
        let answer = |store: &mut Store, request, id: &str, model: &str, thinking: &str, level| {
            store.absorb(Frame::Success {
                id: request,
                result: serde_json::json!({
                    "sessionId": id,
                    "configOptions": [
                        {"id": "model", "name": "Model", "type": "select", "currentValue": model,
                         "options": [{"value": "a/one", "name": "One"}, {"value": "a/two", "name": "Two"}]},
                        {"id": "thinking", "name": "Thinking", "type": "select", "currentValue": thinking,
                         "options": [{"value": "default", "name": "auto"}, {"value": level, "name": level}]},
                    ],
                }),
            });
            requests(store.take_outgoing())
                .into_iter()
                .filter(|(_, method, _)| method == "session/set_config_option")
                .map(|(.., params)| params["value"].clone())
                .collect::<Vec<_>>()
        };
        let request = ask(&mut store);
        answer(&mut store, request, "s1", "a/one", "low", "low");
        let request = ask(&mut store);
        answer(&mut store, request, "s2", "a/two", "xhigh", "xhigh");

        let request = ask(&mut store);
        store.set_active("s2");
        assert_eq!(
            answer(&mut store, request, "s3", "a/two", "default", "xhigh"),
            ["a/one", "low"],
            "not the model of the session looked at meanwhile"
        );
    }

    #[test]
    fn plan_on_the_welcome_keeps_the_permission_mode() {
        let mut store = welcome_store();
        store.set_permission("accept-edits");
        assert!(store.enter_plan());
        assert!(store.plan_on());
        assert_eq!(store.permission_mode().as_deref(), Some("plan"));
        assert_eq!(store.held.mode().as_deref(), Some("accept-edits"));
        assert!(store.exit_plan());
        assert_eq!(store.permission_mode().as_deref(), Some("accept-edits"));
        store.enter_plan();

        store.new_session();
        let (id, ..) = requests(store.take_outgoing()).remove(0);
        store.absorb(Frame::Success {
            id,
            result: serde_json::json!({
                "sessionId": "s1",
                "configOptions": [
                    {"id": "mode", "name": "Mode", "type": "select", "currentValue": "ask",
                     "options": [{"value": "ask", "name": "Ask First"},
                                 {"value": "accept-edits", "name": "Accept Edits"},
                                 {"value": "plan", "name": "Plan"}]},
                ],
            }),
        });
        let sent: Vec<serde_json::Value> = requests(store.take_outgoing())
            .into_iter()
            .filter(|(_, method, _)| method == "session/set_config_option")
            .map(|(_, _, params)| params["value"].clone())
            .collect();
        assert_eq!(
            sent,
            ["accept-edits", "plan"],
            "the mode, then plan over it"
        );
        assert_eq!(
            store.permissions.get("s1").map(String::as_str),
            Some("accept-edits")
        );
    }
}
