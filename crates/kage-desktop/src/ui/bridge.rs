//! The bridge between the transport's events and the smudge signals.
//!
//! The transport hands events to the window thread through a channel. The
//! signal state here is the only place a view reads connection status,
//! session titles, the transcript and the composer draft. Store access goes
//! through one `Rc<StoreCell>`, held by the app and borrowed only in
//! handlers, so no view keeps a borrow across a frame.

use super::StoreCell;
use super::reply::Reply;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use smudge::core::channel::UiSender;
use smudge::core::element::FocusTarget;
use smudge::prelude::*;
use smudge::widgets::Toasts;

use kage_client::TranscriptItem;
use kage_client::wire::NoticeTone;

use crate::gate::Report;
use crate::package_dialog::PackageDialog;
use crate::shortcuts::Shortcuts;
use crate::store::{FoldersRead, Store};
use crate::transport::{Event, State, Transport};
use crate::ui::detail::DetailState;
use crate::ui::find;
use crate::ui::keyboard::Recording;
use crate::ui::overlays::{FADE, GateBanner, Splash, TOAST_LIMIT};
use crate::ui::vim::{self, Command, Outcome, Vim};

/// The share the sidebar starts with, in `0.0 .. 1.0`. Smudge's split
/// holds this against its own minimum, so the pane cannot vanish.
pub const DEFAULT_SIDEBAR_RATIO: f32 = 0.2455;
/// The maximum width of the centered conversation column.
pub const CONTENT_W: f32 = 768.0;
/// The share the transcript starts with in its split with the workbench.
pub const DEFAULT_WORKBENCH_RATIO: f32 = 0.72;

/// Holds `value` between the first pane's minimum share and the share
/// that leaves `total` for the second pane.
///
/// `min_first` is the first pane's smallest share; the upper bound leaves
/// room for the divider and for whatever `total` asks the second pane to
/// keep. A degenerate total returns the lower bound.
#[must_use]
pub fn clamp_ratio(value: f32, min_first: f32, total: f32) -> f32 {
    let lower = min_first.clamp(0.0, 1.0);
    let upper = (1.0 - total).clamp(lower, 1.0);
    if value.is_nan() {
        return lower;
    }
    value.clamp(lower, upper)
}

/// The part of a transport event a status line shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiSnapshot {
    /// The method of the last frame, or the connect state's label.
    pub row: String,
    /// How the connection stands.
    pub connection: String,
}

/// The method named by `frame`, when the frame carries one.
///
/// Requests and notifications name the method they call. Answers carry an
/// id instead, so they read as `None` here.
#[must_use]
pub fn frame_method(frame: &kage_client::Frame) -> Option<String> {
    match frame {
        kage_client::Frame::Request { method, .. }
        | kage_client::Frame::Notification { method, .. } => Some(method.clone()),
        _ => None,
    }
}

/// Projects one event onto the two lines the status bar shows.
///
/// A frame names its method; a state move names its label and is also the
/// connection status. Other events are impossible, but the match stays total
/// so a new variant cannot leave a stale status behind.
#[must_use]
pub fn snapshot_from_event(event: &Event) -> UiSnapshot {
    match event {
        Event::Frame(frame) => UiSnapshot {
            row: frame_method(frame).unwrap_or_else(|| "reply".to_owned()),
            connection: String::new(),
        },
        Event::State(state) => {
            let label = state.label();
            UiSnapshot {
                row: label.clone(),
                connection: label,
            }
        }
    }
}

/// One provider listed on the Model Providers settings page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRow {
    /// The provider id used to qualify models and to save keys.
    pub id: String,
    /// The display name.
    pub name: String,
    /// How many models the provider offers.
    pub model_count: usize,
}

/// One MCP server listed on the MCP Servers settings page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpRow {
    /// The configured name.
    pub name: String,
    /// The transport the server uses: `stdio` or `http`.
    pub transport: String,
    /// The command or URL the server starts with.
    pub target: String,
    /// Whether the config disables the server.
    pub disabled: bool,
    /// The live status the session reported, when it reported one.
    pub status: Option<String>,
}

/// One engine option listed on the Agent and Sessions settings page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OptionRow {
    /// The option's wire name, used to write it back.
    pub name: String,
    /// The label shown in the row.
    pub label: String,
    /// The engine's one-line description.
    pub doc: String,
    /// The value in effect, as display text.
    pub value: String,
    /// The allowed values, when the option is a choice.
    pub choices: Vec<String>,
    /// The smallest integer the option accepts, when the engine bound
    /// it.
    pub min: Option<i64>,
    /// The largest integer the option accepts, when the engine bound
    /// it.
    pub max: Option<i64>,
    /// Whether the value comes from a config file rather than the
    /// default.
    pub configured: bool,
    /// [`Store::options_rev`], so a refused change draws the row again with
    /// the value in effect.
    pub rev: u64,
}

/// One tool rule listed on the Permissions settings page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRuleRow {
    /// The tool the rule is for.
    pub tool: String,
    /// The rule's default action, when the config names one.
    pub default: String,
    /// The globs the rule allows.
    pub allow: Vec<String>,
    /// The globs the rule denies.
    pub deny: Vec<String>,
}

impl ToolRuleRow {
    /// The globs the rule denies or allows.
    pub fn patterns(&mut self, deny: bool) -> &mut Vec<String> {
        if deny {
            &mut self.deny
        } else {
            &mut self.allow
        }
    }
}

/// One plugin listed on the Plugins settings page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginRow {
    /// The plugin's name, its file stem.
    pub name: String,
    /// Whether it loads, when the config or installed list says.
    pub enabled: Option<bool>,
    /// The capabilities kage.config.stav grants it.
    pub grants: Vec<String>,
}

/// One row of the transcript view.
///
/// A user turn, a tool call or a notice is a plain line. Assistant text is
/// a growing Markdown document, so a reply streams as it arrives.
#[derive(Clone)]
pub enum TranscriptRow {
    /// A line shown as-is.
    Plain(String),
    /// Assistant or thinking text shown as Markdown.
    Markdown(Rc<Reply>),
}

/// A message shown for a moment, with its severity.
pub type Flash = Rc<(NoticeTone, String)>;

/// The signals and store handle the smudge views share.
pub struct AppState {
    /// The last event, as a status line.
    pub row: RwSignal<String>,
    /// The connection label.
    pub connection: RwSignal<String>,
    /// The titles of the sessions in the sidebar.
    pub session_titles: RwSignal<Vec<String>>,
    /// The index of the session the transcript follows.
    pub selected_session: RwSignal<usize>,
    /// The composer's draft, shared as a revisioned document so a long
    /// prompt does not copy its whole text on every keystroke.
    pub composer_text: RwSignal<smudge::text::TextDocument>,
    /// The same draft with the pastes it sends as files.
    pub draft: super::draft::ComposerDraft,
    /// Which composer picker popover shows: none, the plus menu, the
    /// permission mode list or the model list.
    pub picker_open: RwSignal<Option<&'static str>>,
    /// The query shared by the mode and model picker search fields.
    pub picker_query: RwSignal<String>,
    /// Whether the find bar shows.
    pub find_open: RwSignal<bool>,
    /// Whether the chrome's search panel shows. The Search action sets this
    /// beside the transcript's find bar so the keycap and the panel agree.
    pub search_open: RwSignal<bool>,
    /// Whether the session action menu is open. The menu widget keeps its
    /// own open signal; this handle lets the shell close it from a shortcut.
    pub session_menu_open: RwSignal<bool>,
    /// Whether the topbar's inline rename field shows.
    pub rename_open: RwSignal<bool>,
    /// The title the inline rename field edits.
    pub rename_text: RwSignal<String>,
    /// The theme System draws on a dark desktop, as an index into
    /// [`super::settings::SYSTEM_THEME_CHOICES`].
    pub system_dark_theme: RwSignal<usize>,
    /// The theme System draws on a light desktop, as an index into
    /// [`super::settings::SYSTEM_THEME_CHOICES`].
    pub system_light_theme: RwSignal<usize>,
    /// Whether the desktop's appearance is dark, as the portal reports
    /// it. The theme binding reads it for a System choice.
    pub system_dark: RwSignal<bool>,
    /// Whether the sidebar pane is visible. The topbar's panel toggle sets
    /// it, and the shell swaps the split for one without the sidebar.
    pub sidebar_open: RwSignal<bool>,
    /// Whether the workbench pane is visible. The topbar's panel toggle sets
    /// it, and the shell swaps the split for one without the workbench.
    pub workbench_open: RwSignal<bool>,
    /// The text the find bar filters by.
    pub find_text: RwSignal<String>,
    /// The query this shell's find bar searches with. Kept apart from
    /// `find_text` so the transcript's own filter does not hide rows.
    pub find_query: RwSignal<String>,
    /// Whether this shell's find bar shows.
    pub find_panel_open: RwSignal<bool>,
    /// The rows of the transcript that match the find text.
    pub find_matches: RwSignal<Vec<usize>>,
    /// The index into `find_matches` the find bar is on.
    pub find_current: RwSignal<usize>,
    /// The lines of the active transcript.
    pub transcript_lines: RwSignal<Vec<String>>,
    /// The rows the transcript view draws, with assistant text as Markdown.
    pub transcript_rows: RwSignal<Vec<TranscriptRow>>,
    /// How many items older pages had put before the active session's
    /// loaded ones when the rows were last drawn, so the next refresh
    /// moves what it keeps by row past the pages that landed since.
    pub(super) transcript_prepended: Rc<Cell<usize>>,
    /// The store's transcript epoch when the rows were last drawn, so a
    /// refresh after the active session's items were replaced in place
    /// draws them as another session's.
    transcript_epoch: Cell<u64>,
    /// Synthetic lines appended by `--stream`, shown beneath the rows.
    pub stream_lines: RwSignal<Vec<String>>,
    /// The index of the open workbench tab.
    pub workbench_tab: RwSignal<usize>,
    /// The first pane's share of the sidebar's split.
    pub sidebar_ratio: RwSignal<f32>,
    /// The first pane's share of the transcript/workbench split.
    pub workbench_ratio: RwSignal<f32>,
    /// Call ids whose diff row is folded open.
    pub workbench_folds: RwSignal<HashSet<String>>,
    /// The call id of the selected change row.
    pub workbench_selected: RwSignal<Option<String>>,
    /// The page the selected change is open at.
    pub workbench_diff_page: super::edit_diff::DiffPage,
    /// The session whose workdir listing was already asked for.
    pub workbench_listing_asked: RwSignal<Option<String>>,
    /// The subagent whose transcript the workbench pins, if any.
    pub workbench_agent: RwSignal<Option<String>>,
    /// Whether the goal dialog shows.
    pub goal_dialog_open: RwSignal<bool>,
    /// Whether the swarm confirmation shows.
    pub swarm_dialog_open: RwSignal<bool>,
    /// Whether the rewind confirmation shows.
    pub rewind_dialog_open: RwSignal<bool>,
    /// The transcript item index the rewind confirmation asks about.
    pub rewind_index: RwSignal<usize>,
    /// The [`Store::rewind_rev`] the rewind confirmation shows.
    pub rewind_rev: RwSignal<u64>,
    /// The dialog of a package command that shows, if any.
    pub(super) package_dialog: RwSignal<Option<PackageDialog>>,
    /// What this client has that the host lacks, while the user is asked
    /// what becomes of it. Empty for nothing to ask.
    pub(super) share_offer: RwSignal<String>,
    /// Whether the context gauge popover shows.
    pub gauge_open: RwSignal<bool>,
    /// Whether the settings dialog shows.
    pub settings_open: RwSignal<bool>,
    /// Whether the command palette shows.
    pub palette_open: RwSignal<bool>,
    /// The query the command palette filters its rows by.
    pub palette_query: RwSignal<String>,
    /// The index of the highlighted row in the palette.
    pub palette_highlight: RwSignal<usize>,
    /// The index of the settings section showing in the dialog's nav.
    pub settings_section: RwSignal<usize>,
    /// The agent and session options, as the engine last answered `options/list`.
    pub engine_options: RwSignal<Vec<OptionRow>>,
    /// Why the last engine-options ask failed, when it did. The
    /// settings pages show it with a retry.
    pub engine_options_error: RwSignal<Option<String>>,
    /// The fetched provider catalog logos, by provider id.
    pub provider_logos: RwSignal<HashMap<String, crate::ui::settings::ProviderLogo>>,
    /// The provider list, as the engine last answered `models/list`.
    pub providers: RwSignal<Vec<ProviderRow>>,
    /// The configured MCP servers, with the status the session reported.
    pub mcp_servers: RwSignal<Vec<McpRow>>,
    /// The permission mode of the active session, when the engine names one.
    pub permission_mode: RwSignal<Option<String>>,
    /// The configured tool rules, by tool name.
    pub tool_rules: RwSignal<Vec<ToolRuleRow>>,
    /// The installed plugins and the grants kage.config.stav gives them.
    pub plugins: RwSignal<Vec<PluginRow>>,
    /// Counts the engine events applied to the store and the preference
    /// changes. A view that reads store data with no signal of its own
    /// tracks this to redraw.
    pub engine_tick: RwSignal<u64>,
    /// The keys of the shell.
    pub keys: RwSignal<Shortcuts>,
    keys_seen: Cell<u64>,
    /// The command whose new key the Keyboard page waits for.
    pub recording: RwSignal<Option<Recording>>,
    /// The plugin directory the engine uses.
    pub plugin_dir: RwSignal<Option<String>>,
    /// Whether the engine's config snapshot has arrived yet.
    pub config_ready: RwSignal<bool>,
    /// The connection state, kept beside its label for the setup screen.
    pub connect: RwSignal<State>,
    /// What the last initialize answer fell short of.
    pub gate_report: RwSignal<Report>,
    /// Whether the gate banner was dismissed.
    pub gate_banner: RwSignal<GateBanner>,
    /// The boot splash's stage.
    pub splash: RwSignal<Splash>,
    /// The message under the prompt, which hides the key hints for a moment.
    pub flash: RwSignal<Option<Flash>>,
    /// The toast handle for messages with a button and those that arrive
    /// while a page covers the conversation.
    pub toasts: Toasts,
    /// The id of the active session, or none at the welcome pane.
    pub active_session: RwSignal<Option<String>>,
    /// Whether the welcome pane covers the conversation.
    pub welcome_open: RwSignal<bool>,
    /// Whether the welcome pane's project menu is open.
    pub welcome_project_open: RwSignal<bool>,
    /// The project the next session opens in, as a short name.
    pub project_name: RwSignal<String>,
    /// The projects the welcome pane offers.
    pub projects: RwSignal<Vec<String>>,
    /// Whether vim mode is on.
    pub vim_enabled: RwSignal<bool>,
    /// The vim mode the modeline shows.
    pub vim_mode: RwSignal<vim::Mode>,
    /// The vim cursor row, when it sits on one.
    pub vim_cursor: RwSignal<Option<usize>>,
    /// Whether the vim `:` line is open.
    pub vim_command_open: RwSignal<bool>,
    /// The vim `:` line's text.
    pub vim_command: RwSignal<String>,
    /// The vim state machine the root key router drives.
    pub vim: Rc<RefCell<Vim>>,
    /// The detail rows' folds and the rail the vim cursor marks.
    ///
    /// The app owns this so a vim outcome changes the transcript the
    /// detail rows already draw, instead of a copy that is rebuilt each
    /// frame.
    pub detail: DetailState,
    /// The destination the composer attaches, so `i` and `a` can focus it.
    pub composer_focus: FocusTarget,
    /// Whether the help page shows.
    pub help_open: RwSignal<bool>,
    /// When the first Escape of an Esc-Esc interrupt was pressed, while
    /// it is armed.
    pub esc_armed: RwSignal<Option<web_time::Instant>>,
    /// The session whose workdir listing the composer's mention menu
    /// already asked for.
    pub mention_asked: RwSignal<Option<String>>,
    /// Whether the in-app folder browser shows.
    pub folder_browser_open: RwSignal<bool>,
    /// The folder the browser is listing.
    pub folder_browser_path: RwSignal<String>,
    /// The answer to the browser's listing ask.
    pub folder_browser_listing: RwSignal<Option<FoldersRead>>,
    /// The listing ask in flight, until it answers.
    pub folder_browser_asked: RwSignal<Option<u64>>,
    /// The engine path the setup screen edits.
    pub setup_path: RwSignal<String>,
    /// The store behind the views.
    pub store: Rc<StoreCell>,
    /// The channel's sender, kept alive for the run. Dropping it on window
    /// close is enough: a transport thread's later send returns `Closed`.
    pub sender: Rc<RefCell<Option<UiSender<Event>>>>,
    /// The transport, kept until the window closes so its `Drop` ends the
    /// worker threads and child process.
    pub transport: Rc<RefCell<Option<SharedTransport>>>,
    /// The per-frame pump that runs store commands and sends outgoing frames.
    /// Held here only for the lifetime of the app.
    pub pump: Rc<RefCell<Option<Pump>>>,
}

/// A transport shared between the app state and the per-frame pump.
pub type SharedTransport = Rc<RefCell<Box<dyn Transport>>>;

/// The per-frame callback that runs store commands and sends outgoing frames.
pub type Pump = Box<dyn FnMut()>;

impl AppState {
    /// Creates the signals and puts `store` behind the shared handle.
    #[must_use]
    pub fn new(store: Store) -> Self {
        let vim_on = store.prefs().vim;
        let engine_path = store.prefs().kage_path.clone().unwrap_or_default();
        let connect = store.connect().clone();
        let gate_report = store.gate().clone();
        let gate_dismissed = store.gate_dismissed();
        let active_session = store.active_session().map(|session| session.id.clone());
        let welcome_open = active_session.is_none();
        let project_name = project_name_from(store.session_dir());
        let projects = store.projects();
        let shortcuts = store.shortcuts().clone();
        let shortcuts_rev = store.shortcuts_rev();
        let vim_cursor = RwSignal::new(None);
        let workbench_open = RwSignal::new(false);
        let workbench_tab = RwSignal::new(0);
        let workbench_agent = RwSignal::new(None);
        let composer_focus = FocusTarget::default();
        let agent_jump = super::detail::AgentJump {
            open: workbench_open.clone(),
            tab: workbench_tab.clone(),
            agent: workbench_agent.clone(),
        };
        let composer_text = RwSignal::new(smudge::text::TextDocument::default());
        Self {
            row: RwSignal::new(String::new()),
            connection: RwSignal::new(String::new()),
            session_titles: RwSignal::new(Vec::new()),
            selected_session: RwSignal::new(0),
            draft: super::draft::ComposerDraft::new(composer_text.clone()),
            composer_text,
            picker_open: RwSignal::new(None),
            picker_query: RwSignal::new(String::new()),
            find_open: RwSignal::new(false),
            search_open: RwSignal::new(false),
            session_menu_open: RwSignal::new(false),
            rename_open: RwSignal::new(false),
            rename_text: RwSignal::new(String::new()),
            system_dark_theme: RwSignal::new(0),
            system_light_theme: RwSignal::new(1),
            system_dark: RwSignal::new(true),
            sidebar_open: RwSignal::new(true),
            workbench_open,
            find_text: RwSignal::new(String::new()),
            find_query: RwSignal::new(String::new()),
            find_panel_open: RwSignal::new(false),
            find_matches: RwSignal::new(Vec::new()),
            find_current: RwSignal::new(0),
            transcript_lines: RwSignal::new(Vec::new()),
            transcript_rows: RwSignal::new(Vec::new()),
            transcript_prepended: Rc::new(Cell::new(0)),
            transcript_epoch: Cell::new(0),
            stream_lines: RwSignal::new(Vec::new()),
            workbench_tab,
            sidebar_ratio: RwSignal::new(DEFAULT_SIDEBAR_RATIO),
            workbench_ratio: RwSignal::new(DEFAULT_WORKBENCH_RATIO),
            workbench_folds: RwSignal::new(HashSet::new()),
            workbench_selected: RwSignal::new(None),
            workbench_diff_page: RwSignal::new((String::new(), 0)),
            workbench_listing_asked: RwSignal::new(None),
            workbench_agent,
            goal_dialog_open: RwSignal::new(false),
            swarm_dialog_open: RwSignal::new(false),
            rewind_dialog_open: RwSignal::new(false),
            rewind_index: RwSignal::new(0),
            rewind_rev: RwSignal::new(0),
            package_dialog: RwSignal::new(None),
            share_offer: RwSignal::new(String::new()),
            gauge_open: RwSignal::new(false),
            settings_open: RwSignal::new(false),
            palette_open: RwSignal::new(false),
            palette_query: RwSignal::new(String::new()),
            palette_highlight: RwSignal::new(0),
            settings_section: RwSignal::new(0),
            engine_options: RwSignal::new(Vec::new()),
            engine_options_error: RwSignal::new(None),
            provider_logos: RwSignal::new(HashMap::new()),
            providers: RwSignal::new(Vec::new()),
            mcp_servers: RwSignal::new(Vec::new()),
            permission_mode: RwSignal::new(None),
            tool_rules: RwSignal::new(Vec::new()),
            plugins: RwSignal::new(Vec::new()),
            engine_tick: RwSignal::new(0),
            keys: RwSignal::new(shortcuts),
            keys_seen: Cell::new(shortcuts_rev),
            recording: RwSignal::new(None),
            plugin_dir: RwSignal::new(None),
            config_ready: RwSignal::new(false),
            connect: RwSignal::new(connect),
            gate_report: RwSignal::new(gate_report),
            gate_banner: RwSignal::new(if gate_dismissed {
                GateBanner::dismissed()
            } else {
                GateBanner::new()
            }),
            splash: RwSignal::new(Splash::Showing),
            flash: RwSignal::new(None),
            toasts: Toasts::with_limit(TOAST_LIMIT),
            active_session: RwSignal::new(active_session),
            welcome_open: RwSignal::new(welcome_open),
            welcome_project_open: RwSignal::new(false),
            project_name: RwSignal::new(project_name),
            projects: RwSignal::new(projects),
            vim_enabled: RwSignal::new(vim_on),
            vim_mode: RwSignal::new(vim::Mode::Normal),
            vim_cursor: vim_cursor.clone(),
            vim_command_open: RwSignal::new(false),
            vim_command: RwSignal::new(String::new()),
            vim: Rc::new(RefCell::new(Vim::new())),
            detail: DetailState::with_cursor(vim_cursor)
                .with_agent_jump(agent_jump)
                .with_prompt(composer_focus.clone()),
            composer_focus,
            help_open: RwSignal::new(false),
            esc_armed: RwSignal::new(None),
            mention_asked: RwSignal::new(None),
            folder_browser_open: RwSignal::new(false),
            folder_browser_path: RwSignal::new(String::new()),
            folder_browser_listing: RwSignal::new(None),
            folder_browser_asked: RwSignal::new(None),
            setup_path: RwSignal::new(engine_path),
            store: Rc::new(StoreCell::new(store)),
            sender: Rc::new(RefCell::new(None)),
            transport: Rc::new(RefCell::new(None)),
            pump: Rc::new(RefCell::new(None)),
        }
    }

    /// Applies one event to the signals and to the store.
    ///
    /// A state move updates the connection label; a frame goes through the
    /// store's client as well as the status line, so session titles and the
    /// transcript follow the engine. The store's commands and outgoing frames
    /// are run by the pump on this frame.
    pub fn apply_event(&self, event: &Event) {
        let snapshot = snapshot_from_event(event);
        self.row.set(snapshot.row);
        if let Event::State(state) = event {
            self.connect.set(state.clone());
        }
        if !snapshot.connection.is_empty() {
            self.connection.set(snapshot.connection);
        }
        {
            let mut store = self.store.borrow_mut();
            apply_event_to_store(&mut store, event);
            store.ask_at_boot();
        }
        self.refresh_all();
    }

    /// Runs the pump's work for packages: attaching to those of what is on
    /// screen, then showing what they ask and insert. Lets a headless test
    /// drive them without a transport.
    pub fn pump_packages(&self) {
        self.store.borrow_mut().follow_packages();
        show_packages(&self.store, &self.package_dialog, &self.composer_text);
        show_share_offer(&self.store, &self.share_offer);
    }

    /// Reads the titles of the store's sessions, oldest first.
    #[must_use]
    pub fn titles(&self) -> Vec<String> {
        session_titles_from_store(&self.store.borrow())
    }

    /// Reads the lines of the store's active transcript.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        transcript_lines_from_store(&self.store.borrow())
    }

    /// Reads the settings pages the store already holds into their signals.
    ///
    /// Kept separate from [`AppState::refresh`] so a settings mutation can
    /// redraw just the dialog. The config snapshot is read once the engine
    /// answers `_kage/config/get`; until then the pages show their waiting
    /// state.
    pub fn refresh_settings(&self) {
        let store = self.store.borrow();
        self.permission_mode.set(store.permission_mode());
        self.engine_options.set(
            store
                .engine_options()
                .unwrap_or_default()
                .iter()
                .map(|option| OptionRow {
                    name: option.name.clone(),
                    label: super::settings::option_label(&option.name),
                    doc: option.doc.clone(),
                    value: option_value(&option.value),
                    choices: option.values.clone(),
                    min: option.min,
                    max: option.max,
                    configured: option.configured,
                    rev: store.options_rev(),
                })
                .collect(),
        );
        self.engine_options_error
            .set(store.options_error().map(str::to_owned));
        self.providers.set(
            store
                .models()
                .unwrap_or_default()
                .iter()
                .map(|provider| ProviderRow {
                    id: provider.id.clone(),
                    name: provider.name.clone(),
                    model_count: provider.models.len(),
                })
                .collect(),
        );
        for (dark, pick) in [
            (true, &self.system_dark_theme),
            (false, &self.system_light_theme),
        ] {
            let index = super::settings::system_theme_index(dark, store.system_theme(dark));
            if pick.get() != index {
                pick.set(index);
            }
        }
        let config = store.config();
        self.config_ready.set(config.is_some());
        let Some(config) = config else {
            self.mcp_servers.set(Vec::new());
            self.tool_rules.set(Vec::new());
            self.plugins.set(Vec::new());
            self.plugin_dir.set(None);
            return;
        };
        let live = store.active_session().map(|session| &session.mcp);
        let mcp = config.get("mcp").and_then(serde_json::Value::as_object);
        self.mcp_servers.set(
            mcp.map(|servers| {
                servers
                    .get("servers")
                    .and_then(serde_json::Value::as_object)
                    .map(|servers| {
                        servers
                            .iter()
                            .filter_map(|(name, entry)| {
                                let entry = entry.as_object()?;
                                let transport = if entry.contains_key("url") {
                                    "http"
                                } else {
                                    "stdio"
                                };
                                Some(McpRow {
                                    name: name.clone(),
                                    transport: transport.to_owned(),
                                    target: entry
                                        .get("url")
                                        .and_then(serde_json::Value::as_str)
                                        .or_else(|| {
                                            entry.get("command").and_then(serde_json::Value::as_str)
                                        })
                                        .unwrap_or("no command or url")
                                        .to_owned(),
                                    disabled: entry
                                        .get("disabled")
                                        .and_then(serde_json::Value::as_bool)
                                        .unwrap_or(false),
                                    status: live
                                        .and_then(|live| live.get(name))
                                        .map(mcp_status_label),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default(),
        );
        let rules = config
            .get("permissions")
            .and_then(|permissions| permissions.get("tools"))
            .and_then(serde_json::Value::as_object);
        self.tool_rules.set(
            rules
                .map(|rules| {
                    rules
                        .iter()
                        .map(|(tool, rule)| ToolRuleRow {
                            tool: tool.clone(),
                            default: rule
                                .get("default")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            allow: string_list(rule.get("allow")),
                            deny: string_list(rule.get("deny")),
                        })
                        .collect()
                })
                .unwrap_or_default(),
        );
        let plugins = config.get("plugins").and_then(serde_json::Value::as_object);
        self.plugin_dir.set(
            plugins
                .and_then(|plugins| plugins.get("dir"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
        );
        let capabilities = plugins
            .and_then(|plugins| plugins.get("capabilities"))
            .and_then(serde_json::Value::as_object);
        let disabled = plugins
            .and_then(|plugins| plugins.get("disabled"))
            .and_then(serde_json::Value::as_array);
        let mut plugins: Vec<PluginRow> = store
            .external_agent_names()
            .into_iter()
            .map(|name| PluginRow {
                name,
                enabled: None,
                grants: Vec::new(),
            })
            .collect();
        if let Some(capabilities) = capabilities {
            for (name, grants) in capabilities {
                let row = match plugins.iter_mut().find(|row| row.name == *name) {
                    Some(row) => row,
                    None => {
                        plugins.push(PluginRow {
                            name: name.clone(),
                            enabled: None,
                            grants: Vec::new(),
                        });
                        plugins.last_mut().expect("just pushed")
                    }
                };
                row.grants = string_list(Some(grants));
            }
        }
        if let Some(disabled) = disabled {
            for name in disabled.iter().filter_map(serde_json::Value::as_str) {
                if let Some(row) = plugins.iter_mut().find(|row| row.name == name) {
                    row.enabled = Some(false);
                } else {
                    plugins.push(PluginRow {
                        name: name.to_owned(),
                        enabled: Some(false),
                        grants: Vec::new(),
                    });
                }
            }
        }
        plugins.sort_by(|left, right| left.name.cmp(&right.name));
        self.plugins.set(plugins);
    }

    /// Refreshes the sidebar, transcript and settings from the store.
    pub fn refresh_all(&self) {
        self.store.stale.set(false);
        self.refresh_keys();
        self.refresh();
        self.refresh_rewind();
        self.refresh_settings();
        self.poll_folder_browser();
        self.engine_tick.update(|tick| *tick = tick.wrapping_add(1));
    }

    /// Shows what the host said about the rewind the user is asked about,
    /// and asks again when files that changed since stopped it.
    fn refresh_rewind(&self) {
        let mut store = self.store.inner.borrow_mut();
        let rev = store.rewind_rev();
        if self.rewind_rev.get() != rev {
            self.rewind_rev.set(rev);
        }
        if store.take_rewind_asks() {
            self.rewind_dialog_open.set(true);
        }
    }

    fn refresh_keys(&self) {
        let store = self.store.borrow();
        let rev = store.shortcuts_rev();
        if self.keys_seen.replace(rev) != rev {
            self.keys.set(store.shortcuts().clone());
        }
    }

    /// Refreshes the sidebar and transcript from the store. Called after a
    /// store mutation, outside any view's layout.
    pub fn refresh(&self) {
        let store = self.store.borrow();
        self.session_titles.set(session_titles_from_store(&store));
        let lines = transcript_lines_from_store(&store);
        let epoch = store.transcript_epoch();
        let same_epoch = self.transcript_epoch.replace(epoch) == epoch;
        let same_session = same_epoch
            && self.active_session.read(|active| {
                active.as_deref() == store.active_session().map(|session| session.id.as_str())
            });
        if !same_session {
            self.detail.start_over();
            self.vim.borrow_mut().set_cursor(None);
            self.rewind_dialog_open.set(false);
        }
        let prepended = store
            .active_session()
            .map_or(0, |session| session.prepended);
        let shift = prepended.saturating_sub(self.transcript_prepended.replace(prepended));
        let landed_matches =
            if same_session && shift > 0 && self.find_matches.read(|matches| !matches.is_empty()) {
                let query = self.find_query.read(Clone::clone);
                find::find_matches(&lines[..shift.min(lines.len())], &query).len()
            } else {
                0
            };
        let rows = if same_session {
            if shift > 0 {
                self.detail.shift(shift);
                self.vim.borrow_mut().set_cursor(self.detail.cursor());
                self.rewind_index.update(|index| *index += shift);
            }
            self.transcript_lines.read(|old_lines| {
                self.transcript_rows.read(|old_rows| {
                    project_transcript_rows(&store, &lines, old_lines, old_rows, shift)
                })
            })
        } else {
            project_transcript_rows(&store, &lines, &[], &[], 0)
        };
        if self.transcript_lines.read(|previous| *previous != lines) {
            self.transcript_lines.set(lines);
        }
        if landed_matches > 0 {
            self.find_current
                .update(|current| *current += landed_matches);
        }
        self.transcript_rows.set(rows);
        self.active_session
            .set(store.active_session().map(|session| session.id.clone()));
        self.welcome_open.set(store.active_session().is_none());
        self.project_name
            .set(project_name_from(store.session_dir()));
        self.projects.set(store.projects());
        self.gate_report.set(store.gate().clone());
        self.gate_banner.set(if store.gate_dismissed() {
            GateBanner::dismissed()
        } else {
            GateBanner::new()
        });
        let answered = store.state().capabilities.is_some();
        drop(store);

        let next = self.splash.get().follow(&self.connect.get(), answered);
        if next != self.splash.get() {
            self.splash.set(next);
            if matches!(next, Splash::Fading(_)) {
                let splash = self.splash.clone();
                smudge::core::timer::after(FADE, move || splash.set(Splash::Gone));
            }
        }
    }

    /// Opens the in-app folder browser at `start`, or at the session's own
    /// folder when the caller names none.
    pub fn open_folder_browser(&self, start: Option<String>) {
        let start = start.or_else(|| self.store.borrow().session_dir().map(str::to_owned));
        self.folder_browser_path
            .set(start.clone().unwrap_or_default());
        self.folder_browser_listing.set(None);
        let id = self.store.borrow_mut().ask_folders(start.as_deref());
        self.folder_browser_asked.set(Some(id));
        self.folder_browser_open.set(true);
    }

    /// Asks the engine for the folders inside `path`; `None` lists the
    /// home folder.
    pub fn browse_folder(&self, path: Option<String>) {
        self.folder_browser_listing.set(None);
        if let Some(path) = &path {
            self.folder_browser_path.set(path.clone());
        }
        let id = self.store.borrow_mut().ask_folders(path.as_deref());
        self.folder_browser_asked.set(Some(id));
        self.folder_browser_open.set(true);
    }

    /// Records the browser's listing answer once it arrives.
    ///
    /// Called from [`AppState::refresh_all`], which runs after each event,
    /// so an answer that landed in the store reaches the signals.
    pub fn poll_folder_browser(&self) {
        let Some(id) = self.folder_browser_asked.get() else {
            return;
        };
        let Some(read) = self.store.borrow().folders(id).cloned() else {
            return;
        };
        self.folder_browser_asked.set(None);
        if let Ok(listing) = &read {
            self.folder_browser_path.set(listing.path.clone());
        }
        self.folder_browser_listing.set(Some(read));
    }

    /// Opens the browser's current path as the next session's project.
    pub fn open_browser_folder(&self) {
        let path = self.folder_browser_path.get();
        if path.trim().is_empty() {
            return;
        }
        self.store.borrow_mut().set_project(Some(path.clone()));
        self.project_name.set(project_name_from(Some(&path)));
        self.projects.set(self.store.borrow().projects());
        self.folder_browser_open.set(false);
    }
}

/// The short name of the project at `dir`, for the welcome pane's pill.
#[must_use]
pub(crate) fn project_name_from(dir: Option<&str>) -> String {
    let Some(dir) = dir else {
        return "No project".to_owned();
    };
    std::path::Path::new(dir)
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .map_or_else(|| dir.to_owned(), str::to_owned)
}

/// One engine option's value as a single display line.
fn option_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// A JSON array of strings, read when the entry holds one.
fn string_list(value: Option<&serde_json::Value>) -> Vec<String> {
    value
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The word shown for one live MCP server status.
fn mcp_status_label(status: &kage_client::wire::McpServerStatus) -> String {
    use kage_client::wire::McpServerStatus;
    match status {
        McpServerStatus::Connected => "connected",
        McpServerStatus::Starting => "starting",
        McpServerStatus::Failed { .. } => "failed",
        McpServerStatus::NeedsAuth => "needs auth",
        McpServerStatus::Unknown => "status unknown",
    }
    .to_owned()
}

/// Shows the package dialog that is open in `store` as `shown`, and appends
/// what package commands inserted to `draft`. The pump calls this after
/// every change to the store.
pub(super) fn show_packages(
    store: &StoreCell,
    shown: &RwSignal<Option<PackageDialog>>,
    draft: &RwSignal<smudge::text::TextDocument>,
) {
    let dialog = store.borrow().package_dialog();
    if shown.read(|shown| *shown != dialog) {
        shown.set(dialog);
    }
    let inserted = store.inner.borrow_mut().take_inserted();
    if inserted.is_empty() {
        return;
    }
    let mut text = draft.read(ToString::to_string);
    if !text.is_empty() && !text.ends_with(char::is_whitespace) {
        text.push(' ');
    }
    text.push_str(&inserted);
    draft.set(smudge::text::TextDocument::from(text));
}

/// Shows what the store asks about sharing this client's preferences.
pub(super) fn show_share_offer(store: &StoreCell, shown: &RwSignal<String>) {
    let offer = store
        .borrow()
        .share_offer()
        .map(|offer| offer.summary())
        .unwrap_or_default();
    if shown.read(|shown| *shown != offer) {
        shown.set(offer);
    }
}

/// Mirrors one event into the client store.
///
/// This is the store half of [`AppState::apply_event`], kept as a free
/// function so a headless test can check the client's state without a
/// window.
pub fn apply_event_to_store(store: &mut Store, event: &Event) {
    match event {
        Event::State(state) => store.set_connect(state.clone()),
        Event::Frame(frame) => {
            store.absorb(frame.clone());
        }
    }
}

/// The titles of every session the store knows, in state order.
///
/// The store exposes its sessions through the client state, which owns them.
/// The state is read rather than mutated, so this is safe to call from a
/// signal reader. Sessions archived by preferences are not hidden here: the
/// store's own view owns that choice.
#[must_use]
pub fn session_titles_from_store(store: &Store) -> Vec<String> {
    store
        .state()
        .sessions
        .values()
        .map(|session| store.display_title(&session.id))
        .collect()
}

/// One line per item of the active session's transcript.
///
/// A user turn shows its text; an agent turn shows its text; a tool call
/// shows its title. A welcome pane with no active session has no lines.
#[must_use]
pub fn transcript_lines_from_store(store: &Store) -> Vec<String> {
    store.active_session().map_or_else(Vec::new, |session| {
        session.items.iter().map(transcript_line).collect()
    })
}

fn transcript_line(item: &TranscriptItem) -> String {
    match item {
        TranscriptItem::User { content, .. } => text_of(content),
        TranscriptItem::Injected(part) => part.to_text(),
        TranscriptItem::Assistant { text }
        | TranscriptItem::Thinking { text, .. }
        | TranscriptItem::Notice { text, .. } => text.clone(),
        TranscriptItem::ToolCall(call) if call.title.is_empty() => call.tool_call_id.clone(),
        TranscriptItem::ToolCall(call) => call.title.clone(),
        TranscriptItem::Media { mime, .. } => format!("Media ({mime})"),
        other => format!("{other:?}"),
    }
}

/// The rows of the active session's transcript, with assistant text as a
/// [`Reply`] that streams.
#[must_use]
pub fn transcript_rows_from_store(store: &Store) -> Vec<TranscriptRow> {
    let lines = transcript_lines_from_store(store);
    project_transcript_rows(store, &lines, &[], &[], 0)
}

/// Keeps history parsed and pushes only the new text of a streaming reply.
/// A debug-build refresh with 60 historical replies and a 2 MiB media row
/// took about 47 ms when it rebuilt the transcript on each token. The
/// `old_lines` and `old_rows` sit `shift` rows higher than `lines`, by the
/// older pages that landed since they were drawn.
fn project_transcript_rows(
    store: &Store,
    lines: &[String],
    old_lines: &[String],
    old_rows: &[TranscriptRow],
    shift: usize,
) -> Vec<TranscriptRow> {
    let Some(session) = store.active_session() else {
        return Vec::new();
    };
    let writing = session
        .items
        .len()
        .checked_sub(1)
        .filter(|_| session.in_flight());
    session
        .items
        .iter()
        .zip(lines)
        .enumerate()
        .map(|(index, (item, line))| match item {
            TranscriptItem::Assistant { text } => {
                let live = writing == Some(index);
                let old = index.checked_sub(shift);
                if let Some(old_line) = old.and_then(|old| old_lines.get(old))
                    && let Some(more) = text.strip_prefix(old_line)
                    && let Some(TranscriptRow::Markdown(reply)) =
                        old.and_then(|old| old_rows.get(old))
                {
                    reply.follow(more, live);
                    return TranscriptRow::Markdown(Rc::clone(reply));
                }
                if old_rows.is_empty() {
                    return TranscriptRow::Markdown(Reply::new(text, live));
                }
                let reply = Reply::new("", live);
                reply.follow(text, live);
                TranscriptRow::Markdown(reply)
            }
            _ => TranscriptRow::Plain(line.clone()),
        })
        .collect()
}

/// Joins the text blocks of `content` with line feeds.
fn text_of(content: &[kage_client::wire::ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            kage_client::wire::ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// One app command the command palette offers.
///
/// The palette names what runs; the shell carries each action out against
/// the store and the panel signals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteAction {
    /// Show the welcome pane for a fresh session.
    NewSession,
    /// Turn swarm mode on or off.
    Swarm,
    /// Turn plan mode on or off.
    Plan,
    /// Set or clear the goal.
    Goal,
    /// Show or hide the workbench.
    Workbench,
    /// Show or hide the sidebar.
    Sidebar,
    /// Show the agents list.
    Agents,
    /// Show the files the session changed.
    Changes,
    /// Open the settings.
    Settings,
    /// Open the theme cards.
    Theme,
}

impl PaletteAction {
    /// Every action, in the order of the palette.
    pub const ALL: [Self; 10] = [
        Self::NewSession,
        Self::Swarm,
        Self::Plan,
        Self::Goal,
        Self::Workbench,
        Self::Sidebar,
        Self::Agents,
        Self::Changes,
        Self::Settings,
        Self::Theme,
    ];

    /// What a key binding to this action says.
    #[must_use]
    pub fn binding(self) -> &'static str {
        match self {
            Self::NewSession => "new",
            Self::Swarm => "swarm",
            Self::Plan => "action:TogglePlanMode",
            Self::Goal => "goal",
            Self::Workbench => "action:ToggleWorkbench",
            Self::Sidebar => "action:ToggleSidebar",
            Self::Agents => "action:OpenAgents",
            Self::Changes => "action:ReviewChanges",
            Self::Settings => "settings",
            Self::Theme => "theme",
        }
    }

    /// The built-in slash command that does the same, which a package's
    /// override replaces along with this action.
    #[must_use]
    pub fn slash_name(self) -> Option<&'static str> {
        match self {
            Self::NewSession => Some("new"),
            Self::Swarm => Some("swarm"),
            Self::Plan => Some("plan"),
            Self::Goal => Some("goal"),
            _ => None,
        }
    }
}

/// One command palette action row: what runs and its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaletteCommand {
    /// What running the row does.
    pub action: PaletteAction,
    /// The text the row shows.
    pub label: &'static str,
}

/// The app commands the palette lists, in display order.
///
/// Session commands appear only while a session shows; the label names the
/// state the row flips so a query can find both spellings.
#[must_use]
pub fn palette_commands(session: bool, plan_on: bool, swarm_on: bool) -> Vec<PaletteCommand> {
    let mut rows = vec![PaletteCommand {
        action: PaletteAction::NewSession,
        label: "New session",
    }];
    if session {
        rows.push(PaletteCommand {
            action: PaletteAction::Swarm,
            label: if swarm_on {
                "Turn swarm mode off"
            } else {
                "Turn swarm mode on"
            },
        });
        rows.push(PaletteCommand {
            action: PaletteAction::Plan,
            label: if plan_on {
                "Turn plan mode off"
            } else {
                "Turn plan mode on"
            },
        });
        rows.push(PaletteCommand {
            action: PaletteAction::Goal,
            label: "Set goal",
        });
    }
    rows.extend([
        PaletteCommand {
            action: PaletteAction::Workbench,
            label: "Toggle workbench",
        },
        PaletteCommand {
            action: PaletteAction::Sidebar,
            label: "Toggle sidebar",
        },
    ]);
    if session {
        rows.extend([
            PaletteCommand {
                action: PaletteAction::Agents,
                label: "Show agents",
            },
            PaletteCommand {
                action: PaletteAction::Changes,
                label: "Review changes",
            },
        ]);
    }
    rows.extend([
        PaletteCommand {
            action: PaletteAction::Settings,
            label: "Settings",
        },
        PaletteCommand {
            action: PaletteAction::Theme,
            label: "Change theme",
        },
    ]);
    rows
}

/// The signal handles a settings dialog needs, owned so the handlers can
/// live for the whole app.
#[derive(Clone)]
pub struct SettingsState {
    /// The store behind every settings page.
    pub store: Rc<StoreCell>,
    /// Whether the dialog shows.
    pub settings_open: RwSignal<bool>,
    /// The section showing in the nav.
    pub settings_section: RwSignal<usize>,
    /// The agent and session options the engine answered.
    pub engine_options: RwSignal<Vec<OptionRow>>,
    /// Why the last engine-options ask failed, when it did.
    pub engine_options_error: RwSignal<Option<String>>,
    /// The fetched provider catalog logos, by provider id.
    pub provider_logos: RwSignal<HashMap<String, crate::ui::settings::ProviderLogo>>,
    /// The providers the engine answered.
    pub providers: RwSignal<Vec<ProviderRow>>,
    /// The configured MCP servers with their live status.
    pub mcp_servers: RwSignal<Vec<McpRow>>,
    /// The active session's permission mode.
    pub permission_mode: RwSignal<Option<String>>,
    /// The tool rules in the config snapshot.
    pub tool_rules: RwSignal<Vec<ToolRuleRow>>,
    /// The installed plugins and their grants.
    pub plugins: RwSignal<Vec<PluginRow>>,
    /// Counts the engine events applied to the store and the preference
    /// changes.
    pub engine_tick: RwSignal<u64>,
    /// The engine's plugin directory, when the snapshot names one.
    pub plugin_dir: RwSignal<Option<String>>,
    /// Whether the config snapshot has arrived.
    pub config_ready: RwSignal<bool>,
    /// The theme System draws on a dark desktop.
    pub system_dark_theme: RwSignal<usize>,
    /// The theme System draws on a light desktop.
    pub system_light_theme: RwSignal<usize>,
    /// The keys of the shell.
    pub keys: RwSignal<Shortcuts>,
    /// The command whose new key the Keyboard page waits for.
    pub recording: RwSignal<Option<Recording>>,
}

/// The signal handles a workbench body needs, owned so a body can be
/// built inside a `show` closure that lives for the whole app.
#[derive(Clone)]
pub struct WorkbenchHandles {
    /// The store behind every pane.
    pub store: Rc<StoreCell>,
    /// The draft receiving a file mention from the workbench.
    pub composer_draft: RwSignal<smudge::text::TextDocument>,
    /// The input to focus after inserting a file mention.
    pub composer_focus: FocusTarget,
    /// The index of the open tab.
    pub tab: RwSignal<usize>,
    /// Call ids whose diff row is folded open.
    pub folds: RwSignal<HashSet<String>>,
    /// The call id of the selected change row.
    pub selected: RwSignal<Option<String>>,
    /// The page the selected change is open at.
    pub diff_page: super::edit_diff::DiffPage,
    /// The session whose workdir listing was already asked for.
    pub listing_asked: RwSignal<Option<String>>,
    /// The subagent whose transcript the workbench pins, if any.
    pub agent_pinned: RwSignal<Option<String>>,
    /// The titles of the sessions in the sidebar.
    pub session_titles: RwSignal<Vec<String>>,
    /// The lines of the active transcript.
    pub transcript_lines: RwSignal<Vec<String>>,
    /// The rows of the active transcript.
    pub transcript_rows: RwSignal<Vec<TranscriptRow>>,
    /// The id of the active session.
    pub active_session: RwSignal<Option<String>>,
    /// Whether the welcome pane covers the conversation.
    pub welcome_open: RwSignal<bool>,
    /// Whether the in-app folder browser should show.
    pub folder_browser_open: RwSignal<bool>,
    /// The in-app folder browser's current path.
    pub folder_browser_path: RwSignal<String>,
}

/// The signal handles a root key handler needs, owned so the handler can
/// live for the whole app.
#[derive(Clone)]
pub struct ShortcutState {
    /// The store, for the New command.
    pub store: Rc<StoreCell>,
    /// The sidebar titles, refreshed when New shows the welcome pane.
    pub session_titles: RwSignal<Vec<String>>,
    /// The transcript lines, refreshed with the titles.
    pub transcript_lines: RwSignal<Vec<String>>,
    /// The transcript rows, refreshed with the lines.
    pub transcript_rows: RwSignal<Vec<TranscriptRow>>,
    /// The find bar's visibility.
    pub find_open: RwSignal<bool>,
    /// This shell's find bar visibility.
    pub find_panel_open: RwSignal<bool>,
    /// The find text.
    pub find_text: RwSignal<String>,
    /// This shell's find query.
    pub find_query: RwSignal<String>,
    /// The matching rows.
    pub find_matches: RwSignal<Vec<usize>>,
    /// The current match.
    pub find_current: RwSignal<usize>,
    /// The settings dialog's visibility.
    pub settings_open: RwSignal<bool>,
    /// The section showing in the dialog's nav.
    pub settings_section: RwSignal<usize>,
    /// Whether the command palette shows.
    pub palette_open: RwSignal<bool>,
    /// The palette query, cleared when the palette opens.
    pub palette_query: RwSignal<String>,
    /// The palette highlight, reset when the palette opens.
    pub palette_highlight: RwSignal<usize>,
    /// The sidebar's visibility.
    pub sidebar_open: RwSignal<bool>,
    /// The workbench's visibility.
    pub workbench_open: RwSignal<bool>,
    /// Whether the welcome pane covers the conversation.
    pub welcome_open: RwSignal<bool>,
    /// The active session id.
    pub active_session: RwSignal<Option<String>>,
}

/// Opens the settings dialog and asks the engine for a fresh snapshot
/// when the showing section reads one, so every opening path fills the
/// pages the way a nav press fills them.
fn open_settings_dialog(store: &Rc<StoreCell>, open: &RwSignal<bool>, section: &RwSignal<usize>) {
    open.set(true);
    if crate::ui::settings::Section::at(section.get()).reads_config() {
        let mut store = store.borrow_mut();
        store.ask_config();
        store.ask_models();
        store.ask_engine_options();
    }
}

impl AppState {
    /// The handles the settings dialog needs.
    #[must_use]
    pub fn settings_handles(&self) -> SettingsState {
        SettingsState {
            store: Rc::clone(&self.store),
            settings_open: self.settings_open.clone(),
            settings_section: self.settings_section.clone(),
            engine_options: self.engine_options.clone(),
            engine_options_error: self.engine_options_error.clone(),
            provider_logos: self.provider_logos.clone(),
            providers: self.providers.clone(),
            mcp_servers: self.mcp_servers.clone(),
            permission_mode: self.permission_mode.clone(),
            tool_rules: self.tool_rules.clone(),
            plugins: self.plugins.clone(),
            keys: self.keys.clone(),
            recording: self.recording.clone(),
            engine_tick: self.engine_tick.clone(),
            plugin_dir: self.plugin_dir.clone(),
            config_ready: self.config_ready.clone(),
            system_dark_theme: self.system_dark_theme.clone(),
            system_light_theme: self.system_light_theme.clone(),
        }
    }

    /// Opens the settings dialog, asking the engine for a fresh
    /// snapshot when the showing section reads one. Every opening path
    /// goes through here, so the pages fill the way a nav press fills
    /// them.
    pub fn open_settings(&self) {
        open_settings_dialog(&self.store, &self.settings_open, &self.settings_section);
    }

    /// The handles the workbench panes need.
    #[must_use]
    pub fn workbench_handles(&self) -> WorkbenchHandles {
        WorkbenchHandles {
            store: Rc::clone(&self.store),
            composer_draft: self.composer_text.clone(),
            composer_focus: self.composer_focus.clone(),
            tab: self.workbench_tab.clone(),
            folds: self.workbench_folds.clone(),
            selected: self.workbench_selected.clone(),
            diff_page: self.workbench_diff_page.clone(),
            listing_asked: self.workbench_listing_asked.clone(),
            agent_pinned: self.workbench_agent.clone(),
            session_titles: self.session_titles.clone(),
            transcript_lines: self.transcript_lines.clone(),
            transcript_rows: self.transcript_rows.clone(),
            active_session: self.active_session.clone(),
            welcome_open: self.welcome_open.clone(),
            folder_browser_open: self.folder_browser_open.clone(),
            folder_browser_path: self.folder_browser_path.clone(),
        }
    }

    /// The handles the vim router needs.
    #[must_use]
    pub fn vim_handles(&self) -> VimHandles {
        VimHandles {
            store: Rc::clone(&self.store),
            find_panel_open: self.find_panel_open.clone(),
            find_open: self.find_open.clone(),
            find_text: self.find_text.clone(),
            find_query: self.find_query.clone(),
            find_matches: self.find_matches.clone(),
            find_current: self.find_current.clone(),
            vim_enabled: self.vim_enabled.clone(),
            vim_mode: self.vim_mode.clone(),
            vim_cursor: self.vim_cursor.clone(),
            vim_command_open: self.vim_command_open.clone(),
            vim_command: self.vim_command.clone(),
            session_titles: self.session_titles.clone(),
            transcript_lines: self.transcript_lines.clone(),
            transcript_rows: self.transcript_rows.clone(),
            settings_open: self.settings_open.clone(),
            settings_section: self.settings_section.clone(),
            welcome_open: self.welcome_open.clone(),
            active_session: self.active_session.clone(),
            detail: self.detail.clone(),
            composer_focus: self.composer_focus.clone(),
            help_open: self.help_open.clone(),
        }
    }

    /// The handles the root key capture handler needs.
    #[must_use]
    pub fn shortcuts(&self) -> ShortcutState {
        ShortcutState {
            store: Rc::clone(&self.store),
            session_titles: self.session_titles.clone(),
            transcript_lines: self.transcript_lines.clone(),
            transcript_rows: self.transcript_rows.clone(),
            find_open: self.find_open.clone(),
            find_panel_open: self.find_panel_open.clone(),
            find_text: self.find_text.clone(),
            find_query: self.find_query.clone(),
            find_matches: self.find_matches.clone(),
            find_current: self.find_current.clone(),
            settings_open: self.settings_open.clone(),
            settings_section: self.settings_section.clone(),
            palette_open: self.palette_open.clone(),
            palette_query: self.palette_query.clone(),
            palette_highlight: self.palette_highlight.clone(),
            sidebar_open: self.sidebar_open.clone(),
            workbench_open: self.workbench_open.clone(),
            welcome_open: self.welcome_open.clone(),
            active_session: self.active_session.clone(),
        }
    }
}

impl ShortcutState {
    /// Runs one shortcut command.
    ///
    /// New shows the welcome pane, Find opens the find bar, Palette opens
    /// the command list, the panel keys flip their pane, Settings opens the
    /// dialog and Close dismisses whatever transient layer is up.
    pub fn run(&self, command: &str) {
        match command {
            "palette" => {
                self.palette_query.set(String::new());
                self.palette_highlight.set(0);
                self.palette_open.set(true);
            }
            "workbench" => {
                let open = !self.workbench_open.get();
                self.workbench_open.set(open);
            }
            "sidebar" => {
                let open = !self.sidebar_open.get();
                self.sidebar_open.set(open);
            }
            "new" => {
                self.store.borrow_mut().show_welcome();
                self.welcome_open.set(true);
                self.active_session.set(None);
                self.session_titles
                    .set(session_titles_from_store(&self.store.borrow()));
                self.transcript_lines
                    .set(transcript_lines_from_store(&self.store.borrow()));
                self.transcript_rows
                    .set(transcript_rows_from_store(&self.store.borrow()));
            }
            "find" => {
                self.find_panel_open.set(true);
                self.find_open.set(false);
                self.find_query.set(String::new());
                self.find_matches.set(Vec::new());
                self.find_current.set(0);
            }
            "settings" => {
                open_settings_dialog(&self.store, &self.settings_open, &self.settings_section);
            }
            "quit" => smudge::commands::close(),
            "cycle-mode" => {
                self.store.borrow_mut().cycle_permission();
            }
            "close" => {
                self.settings_open.set(false);
                self.palette_open.set(false);
                self.find_open.set(false);
                self.find_panel_open.set(false);
                self.find_text.set(String::new());
                self.find_query.set(String::new());
                self.find_matches.set(Vec::new());
                self.find_current.set(0);
            }
            _ => {}
        }
    }
}

/// The signal handles the vim router needs, owned so the handler can live
/// for the whole app.
#[derive(Clone)]
pub struct VimHandles {
    /// The store, for motions that change session state.
    pub store: Rc<StoreCell>,
    /// This shell's find bar visibility.
    pub find_panel_open: RwSignal<bool>,
    /// The transcript's own find bar, kept off.
    pub find_open: RwSignal<bool>,
    /// The find text.
    pub find_text: RwSignal<String>,
    /// This shell's find query.
    pub find_query: RwSignal<String>,
    /// The matching rows.
    pub find_matches: RwSignal<Vec<usize>>,
    /// The current match.
    pub find_current: RwSignal<usize>,
    /// Whether vim mode is on.
    pub vim_enabled: RwSignal<bool>,
    /// The mode the modeline shows.
    pub vim_mode: RwSignal<vim::Mode>,
    /// The vim cursor row.
    pub vim_cursor: RwSignal<Option<usize>>,
    /// Whether the `:` line is open.
    pub vim_command_open: RwSignal<bool>,
    /// The `:` line's text.
    pub vim_command: RwSignal<String>,
    /// The sidebar titles, refreshed by `:new`.
    pub session_titles: RwSignal<Vec<String>>,
    /// The transcript lines, refreshed by `:new`.
    pub transcript_lines: RwSignal<Vec<String>>,
    /// The transcript rows, refreshed by `:new`.
    pub transcript_rows: RwSignal<Vec<TranscriptRow>>,
    /// The settings dialog's visibility.
    pub settings_open: RwSignal<bool>,
    /// The section showing in the dialog's nav.
    pub settings_section: RwSignal<usize>,
    /// Whether the welcome pane covers the conversation.
    pub welcome_open: RwSignal<bool>,
    /// The active session id.
    pub active_session: RwSignal<Option<String>>,
    /// The detail rows' folds and the rail the vim cursor marks.
    pub detail: DetailState,
    /// The destination `i` and `a` move the keyboard focus into.
    pub composer_focus: FocusTarget,
    /// Whether the help page shows.
    pub help_open: RwSignal<bool>,
}

/// What a `:` command asks of the shell beyond the transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellRequest {
    /// Close the active session and return to the welcome pane.
    CloseSession,
    /// Open the help page.
    Help,
    /// The command is handled elsewhere, or does nothing.
    None,
}

/// The shell request a parsed command carries.
#[must_use]
pub fn shell_request(command: &Command) -> ShellRequest {
    match command {
        Command::Quit => ShellRequest::CloseSession,
        Command::Help => ShellRequest::Help,
        _ => ShellRequest::None,
    }
}

impl VimHandles {
    /// Applies one outcome from the vim state machine.
    pub fn apply(&self, outcome: Outcome) {
        match vim::fold_action(&outcome) {
            vim::FoldAction::Toggle => self.detail.toggle_fold_at_cursor(),
            vim::FoldAction::OpenAll => self.detail.open_all_folds(),
            vim::FoldAction::CloseAll => self.detail.close_all_folds(),
            vim::FoldAction::None => {}
        }
        match vim::focus_request(&outcome) {
            vim::FocusRequest::Composer => self.composer_focus.request_focus(None),
            vim::FocusRequest::Clear => smudge::core::element::clear_focus(),
            vim::FocusRequest::None => {}
        }
        match outcome {
            Outcome::Cursor(row) => {
                self.vim_cursor.set(row);
                self.detail.set_cursor(row);
            }
            Outcome::ToggleFold | Outcome::OpenAll | Outcome::CloseAll | Outcome::Consumed => {}
            Outcome::Insert => self.vim_mode.set(vim::Mode::Insert),
            Outcome::LeaveInsert => self.vim_mode.set(vim::Mode::Normal),
            Outcome::Find => {
                self.find_panel_open.set(true);
                self.find_open.set(false);
                self.find_query.set(String::new());
                self.find_matches.set(Vec::new());
                self.find_current.set(0);
            }
            Outcome::Next => self.step(false),
            Outcome::Prev => self.step(true),
            Outcome::CommandLine => {
                self.vim_command_open.set(true);
                self.vim_command.set(String::new());
            }
            Outcome::CommandEdited => {}
            Outcome::CommandRun(command) => {
                self.vim_command_open.set(false);
                self.vim_command.set(String::new());
                self.run(command);
            }
            Outcome::CancelCommand => {
                self.vim_command_open.set(false);
                self.vim_command.set(String::new());
            }
            Outcome::Escape => {
                self.store.borrow_mut().cancel();
            }
        }
    }

    /// Steps the find bar through its matches.
    fn step(&self, back: bool) {
        let total = self.find_matches.get().len();
        self.find_current
            .set(find::step_match(self.find_current.get(), total, back));
    }

    /// Runs one `:` command.
    fn run(&self, command: Command) {
        match shell_request(&command) {
            ShellRequest::CloseSession => {
                self.close_session();
                return;
            }
            ShellRequest::Help => {
                self.help_open.set(true);
                return;
            }
            ShellRequest::None => {}
        }
        match command {
            Command::Theme(Some(choice)) => {
                let mut store = self.store.borrow_mut();
                store.update_prefs(|prefs| prefs.theme = choice);
            }
            Command::Theme(None) => {
                self.note("Name a theme: theme dawn or theme shadow");
            }
            Command::Model(name) if name.is_empty() => {
                self.note("Name a model: model <name>");
            }
            Command::Model(name) => {
                let changed = self.store.borrow_mut().set_option("model", &name);
                if !changed {
                    self.note("The active session cannot change models");
                }
            }
            Command::Swarm(on) => {
                let value = if on { "on" } else { "off" };
                self.store.borrow_mut().set_option("swarm", value);
            }
            Command::Plan(on) => {
                let mut store = self.store.borrow_mut();
                if on {
                    store.enter_plan();
                } else {
                    store.exit_plan();
                }
            }
            Command::Goal(text) => {
                self.store.borrow_mut().set_goal(text.as_deref());
            }
            Command::New => {
                self.store.borrow_mut().show_welcome();
                self.welcome_open.set(true);
                self.active_session.set(None);
                self.session_titles
                    .set(session_titles_from_store(&self.store.borrow()));
                self.transcript_lines
                    .set(transcript_lines_from_store(&self.store.borrow()));
                self.transcript_rows
                    .set(transcript_rows_from_store(&self.store.borrow()));
            }
            Command::Settings => {
                open_settings_dialog(&self.store, &self.settings_open, &self.settings_section);
            }
            Command::Compact => {
                if !self.store.borrow_mut().compact() {
                    self.note("There is no session to compact");
                }
            }
            Command::NoHighlight => {
                self.find_panel_open.set(false);
                self.find_text.set(String::new());
                self.find_query.set(String::new());
                self.find_matches.set(Vec::new());
                self.find_current.set(0);
            }
            Command::Quit | Command::Help => {}
            Command::Vim(on) => {
                self.vim_enabled.set(on);
                let mut store = self.store.borrow_mut();
                store.update_prefs(|prefs| prefs.vim = on);
                drop(store);
                if !on {
                    self.vim_mode.set(vim::Mode::Normal);
                    self.vim_command_open.set(false);
                }
            }
            Command::Nothing => {}
            Command::Unknown(word) => self.note(&format!("Unknown command: {word}")),
        }
    }

    /// Closes the active session through the store and shows the welcome
    /// pane. `:q` uses this; it reports nothing.
    fn close_session(&self) {
        self.store.borrow_mut().close_active();
        self.welcome_open.set(true);
        self.active_session.set(None);
        self.detail.set_cursor(None);
        self.session_titles
            .set(session_titles_from_store(&self.store.borrow()));
        self.transcript_lines
            .set(transcript_lines_from_store(&self.store.borrow()));
        self.transcript_rows
            .set(transcript_rows_from_store(&self.store.borrow()));
    }

    /// Warns the user with `text`.
    fn note(&self, text: &str) {
        self.store.borrow_mut().note(NoticeTone::Warn, text);
    }
}
