//! The bridge between the transport's events and the smudge signals.
//!
//! The transport hands events to the window thread through a channel. The
//! signal state here is the only place a view reads connection status,
//! session titles, the transcript and the composer draft. Store access goes
//! through one `Rc<RefCell<Store>>`, held by the app and borrowed only in
//! handlers, so no view keeps a borrow across a frame.

use std::cell::RefCell;
use std::rc::Rc;

use smudge::core::channel::UiSender;
use smudge::core::input::{Key, KeyEvent, Modifiers};
use smudge::markdown::MarkdownSource;
use smudge::prelude::*;

use crate::gate::Report;
use crate::smudge_app::find;
use crate::smudge_app::overlays::{self, GateBanner, NoticeTone, Splash, ToastStack};
use crate::smudge_app::vim::{self, Command, Outcome, Vim};
use crate::store::Store;
use crate::transport::{Event, State, Transport};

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

/// One plugin listed on the Plugins settings page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginRow {
    /// The plugin's name, its file stem.
    pub name: String,
    /// Whether it loads, when the config or installed list says.
    pub enabled: Option<bool>,
    /// The capabilities config.toml grants it.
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
    Markdown(MarkdownSource),
}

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
    /// Whether the find bar shows.
    pub find_open: RwSignal<bool>,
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
    /// Synthetic lines appended by `--stream`, shown beneath the rows.
    pub stream_lines: RwSignal<Vec<String>>,
    /// The index of the open workbench tab.
    pub workbench_tab: RwSignal<usize>,
    /// Whether the settings dialog shows.
    pub settings_open: RwSignal<bool>,
    /// The index of the settings section showing in the dialog's nav.
    pub settings_section: RwSignal<usize>,
    /// The agent and session options, as the engine last answered `options/list`.
    pub engine_options: RwSignal<Vec<OptionRow>>,
    /// The provider list, as the engine last answered `models/list`.
    pub providers: RwSignal<Vec<ProviderRow>>,
    /// The configured MCP servers, with the status the session reported.
    pub mcp_servers: RwSignal<Vec<McpRow>>,
    /// The permission mode of the active session, when the engine names one.
    pub permission_mode: RwSignal<Option<String>>,
    /// The configured tool rules, by tool name.
    pub tool_rules: RwSignal<Vec<ToolRuleRow>>,
    /// The installed plugins and the grants config.toml gives them.
    pub plugins: RwSignal<Vec<PluginRow>>,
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
    /// The toast stack this shell draws.
    pub toasts: RwSignal<ToastStack>,
    /// Smudge's own toast host, kept for widgets that show through it.
    pub native_toasts: smudge::widgets::Toasts,
    /// A signal that stays true, for overlays that must stay mounted.
    pub toast_layer_open: RwSignal<bool>,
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
    /// The engine path the setup screen edits.
    pub setup_path: RwSignal<String>,
    /// The store behind the views.
    pub store: Rc<RefCell<Store>>,
    /// The channel's sender, kept alive for the run. Dropping it on window
    /// close is enough: a transport thread's later send returns `Closed`.
    pub sender: Rc<RefCell<Option<UiSender<Event>>>>,
    /// The transport, kept until the window closes so its `Drop` ends the
    /// worker threads and child process.
    pub transport: Rc<RefCell<Option<Rc<RefCell<Box<dyn Transport>>>>>>,
    /// The per-frame pump that runs store commands and sends outgoing frames.
    /// Held here only for the lifetime of the app.
    pub pump: Rc<RefCell<Option<Box<dyn FnMut()>>>>,
}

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
        Self {
            row: RwSignal::new(String::new()),
            connection: RwSignal::new(String::new()),
            session_titles: RwSignal::new(Vec::new()),
            selected_session: RwSignal::new(0),
            composer_text: RwSignal::new(smudge::text::TextDocument::default()),
            find_open: RwSignal::new(false),
            find_text: RwSignal::new(String::new()),
            find_query: RwSignal::new(String::new()),
            find_panel_open: RwSignal::new(false),
            find_matches: RwSignal::new(Vec::new()),
            find_current: RwSignal::new(0),
            transcript_lines: RwSignal::new(Vec::new()),
            transcript_rows: RwSignal::new(Vec::new()),
            stream_lines: RwSignal::new(Vec::new()),
            workbench_tab: RwSignal::new(0),
            settings_open: RwSignal::new(false),
            settings_section: RwSignal::new(0),
            engine_options: RwSignal::new(Vec::new()),
            providers: RwSignal::new(Vec::new()),
            mcp_servers: RwSignal::new(Vec::new()),
            permission_mode: RwSignal::new(None),
            tool_rules: RwSignal::new(Vec::new()),
            plugins: RwSignal::new(Vec::new()),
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
            toasts: RwSignal::new(ToastStack::new()),
            native_toasts: smudge::widgets::Toasts::new(),
            toast_layer_open: RwSignal::new(true),
            active_session: RwSignal::new(active_session),
            welcome_open: RwSignal::new(welcome_open),
            welcome_project_open: RwSignal::new(false),
            project_name: RwSignal::new(project_name),
            projects: RwSignal::new(projects),
            vim_enabled: RwSignal::new(vim_on),
            vim_mode: RwSignal::new(vim::Mode::Normal),
            vim_cursor: RwSignal::new(None),
            vim_command_open: RwSignal::new(false),
            vim_command: RwSignal::new(String::new()),
            vim: Rc::new(RefCell::new(Vim::new())),
            setup_path: RwSignal::new(engine_path),
            store: Rc::new(RefCell::new(store)),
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
        apply_event_to_store(&mut self.store.borrow_mut(), event);
        self.refresh_all();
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
                    label: option.name.replace('_', " "),
                    doc: option.doc.clone(),
                    value: option_value(&option.value),
                    choices: option.values.clone(),
                })
                .collect(),
        );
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
        self.refresh();
        self.refresh_settings();
    }

    /// Refreshes the sidebar and transcript from the store. Called after a
    /// store mutation, outside any view's layout.
    pub fn refresh(&self) {
        let store = self.store.borrow();
        self.session_titles.set(session_titles_from_store(&store));
        self.transcript_lines
            .set(transcript_lines_from_store(&store));
        self.transcript_rows.set(transcript_rows_from_store(&store));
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
                smudge::core::timer::after(overlays::FADE, move || splash.set(Splash::Gone));
            }
        }
    }

    /// Pushes one toast onto the shell's stack.
    pub fn push_toast(&self, tone: NoticeTone, text: impl Into<String>) {
        overlays::push_toast(&self.toasts, tone, text);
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
    use kage_client::TranscriptItem;

    let Some(session) = store.active_session() else {
        return Vec::new();
    };
    session
        .items
        .iter()
        .map(|item| match item {
            TranscriptItem::User { content, .. } => text_of(content),
            TranscriptItem::Assistant { text } | TranscriptItem::Thinking { text, .. } => {
                text.clone()
            }
            TranscriptItem::ToolCall(call) => {
                if call.title.is_empty() {
                    call.tool_call_id.clone()
                } else {
                    call.title.clone()
                }
            }
            TranscriptItem::Notice { text, .. } => text.clone(),
            other => format!("{other:?}"),
        })
        .collect()
}

/// The rows of the active session's transcript, with assistant text as a
/// `MarkdownSource` the markdown view streams.
///
/// The source is rebuilt on each refresh from the text the store holds. A
/// reply that grows token by token therefore re-parses its own document,
/// while every other row keeps its plain label.
#[must_use]
pub fn transcript_rows_from_store(store: &Store) -> Vec<TranscriptRow> {
    use kage_client::TranscriptItem;

    let Some(session) = store.active_session() else {
        return Vec::new();
    };
    session
        .items
        .iter()
        .map(|item| match item {
            TranscriptItem::Assistant { text } | TranscriptItem::Thinking { text, .. } => {
                let source = MarkdownSource::new();
                source.push(text);
                source.finish();
                TranscriptRow::Markdown(source)
            }
            TranscriptItem::User { content, .. } => TranscriptRow::Plain(text_of(content)),
            TranscriptItem::ToolCall(call) => TranscriptRow::Plain(if call.title.is_empty() {
                call.tool_call_id.clone()
            } else {
                call.title.clone()
            }),
            TranscriptItem::Notice { text, .. } => TranscriptRow::Plain(text.clone()),
            other => TranscriptRow::Plain(format!("{other:?}")),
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

/// Names a pressed key the way [`command_for_shortcut`] reads it.
///
/// Ctrl+N, Ctrl+F and Ctrl+, are named with the `Ctrl+` prefix on every
/// platform; Escape has none. A key that is not one of ours returns `None`,
/// so the helper doubles as the capture handler's filter.
#[must_use]
pub fn shortcut_for_event(event: &KeyEvent, settings_open: bool) -> Option<&'static str> {
    if !event.pressed || event.repeat {
        return None;
    }
    let command = match (&event.key, event.modifiers) {
        (Key::Character(c), Modifiers { control: true, .. }) if c.eq_ignore_ascii_case("n") => {
            Some("new")
        }
        (Key::Character(c), Modifiers { control: true, .. }) if c.eq_ignore_ascii_case("f") => {
            Some("find")
        }
        (Key::Character(c), Modifiers { control: true, .. }) if c == "," => Some("settings"),
        (
            Key::Escape,
            Modifiers {
                control: false,
                alt: false,
                meta: false,
                ..
            },
        ) => Some("close").filter(|_| settings_open),
        _ => None,
    };
    command
}

/// The command a shortcut key runs, or `None` when it is not one of ours.
///
/// `settings_open` decides what Escape closes: the settings dialog when it
/// is up, otherwise the welcome pane's transient state.
#[must_use]
pub fn command_for_shortcut(key: &str, settings_open: bool) -> Option<&'static str> {
    match key {
        "Ctrl+N" => Some("new"),
        "Ctrl+F" => Some("find"),
        "Ctrl+," => Some("settings"),
        "Escape" if settings_open => Some("close"),
        _ => None,
    }
}

/// The signal handles a settings dialog needs, owned so the handlers can
/// live for the whole app.
#[derive(Clone)]
pub struct SettingsState {
    /// The store behind every settings page.
    pub store: Rc<RefCell<Store>>,
    /// Whether the dialog shows.
    pub settings_open: RwSignal<bool>,
    /// The section showing in the nav.
    pub settings_section: RwSignal<usize>,
    /// The agent and session options the engine answered.
    pub engine_options: RwSignal<Vec<OptionRow>>,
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
    /// The engine's plugin directory, when the snapshot names one.
    pub plugin_dir: RwSignal<Option<String>>,
    /// Whether the config snapshot has arrived.
    pub config_ready: RwSignal<bool>,
}

/// The signal handles a root key handler needs, owned so the handler can
/// live for the whole app.
#[derive(Clone)]
pub struct ShortcutState {
    /// The store, for the New command.
    pub store: Rc<RefCell<Store>>,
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
    /// Whether the welcome pane covers the conversation.
    pub welcome_open: RwSignal<bool>,
    /// The active session id.
    pub active_session: RwSignal<Option<String>>,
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
            providers: self.providers.clone(),
            mcp_servers: self.mcp_servers.clone(),
            permission_mode: self.permission_mode.clone(),
            tool_rules: self.tool_rules.clone(),
            plugins: self.plugins.clone(),
            plugin_dir: self.plugin_dir.clone(),
            config_ready: self.config_ready.clone(),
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
            welcome_open: self.welcome_open.clone(),
            active_session: self.active_session.clone(),
            toasts: self.toasts.clone(),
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
            welcome_open: self.welcome_open.clone(),
            active_session: self.active_session.clone(),
        }
    }
}

impl ShortcutState {
    /// Runs one shortcut command.
    ///
    /// New shows the welcome pane, Find opens the find bar, Settings opens
    /// the dialog and Close dismisses whatever transient layer is up.
    pub fn run(&self, command: &str) {
        match command {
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
            "settings" => self.settings_open.set(true),
            "close" => {
                self.settings_open.set(false);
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
    pub store: Rc<RefCell<Store>>,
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
    /// Whether the welcome pane covers the conversation.
    pub welcome_open: RwSignal<bool>,
    /// The active session id.
    pub active_session: RwSignal<Option<String>>,
    /// The toast stack, for commands with no other place to report.
    pub toasts: RwSignal<ToastStack>,
}

impl VimHandles {
    /// Applies one outcome from the vim state machine.
    pub fn apply(&self, outcome: Outcome) {
        match outcome {
            Outcome::Cursor(row) => self.vim_cursor.set(row),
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
        match command {
            Command::Theme(Some(choice)) => {
                let mut store = self.store.borrow_mut();
                store.update_prefs(|prefs| prefs.theme = choice);
                crate::prefs::save(store.prefs());
            }
            Command::Theme(None) => {
                self.note("name a theme: theme dawn or theme shadow");
            }
            Command::Model(name) if name.is_empty() => {
                self.note("name a model: model <name>");
            }
            Command::Model(name) => {
                let changed = self.store.borrow_mut().set_option("model", &name);
                if !changed {
                    self.note("the active session cannot change models");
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
                self.store
                    .borrow_mut()
                    .set_option("goal", text.as_deref().unwrap_or(""));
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
            Command::Settings => self.settings_open.set(true),
            Command::Compact => {
                if !self.store.borrow_mut().compact() {
                    self.note("there is no session to compact");
                }
            }
            Command::NoHighlight => {
                self.find_panel_open.set(false);
                self.find_text.set(String::new());
                self.find_query.set(String::new());
                self.find_matches.set(Vec::new());
                self.find_current.set(0);
            }
            Command::Quit => self.note("the workbench has no close control in this shell yet"),
            Command::Help => {
                self.note("Ctrl+F finds, :settings opens settings, :q closes the session");
            }
            Command::Vim(on) => {
                self.vim_enabled.set(on);
                let mut store = self.store.borrow_mut();
                store.update_prefs(|prefs| prefs.vim = on);
                crate::prefs::save(store.prefs());
                drop(store);
                if !on {
                    self.vim_mode.set(vim::Mode::Normal);
                    self.vim_command_open.set(false);
                }
            }
            Command::Nothing => {}
            Command::Unknown(word) => self.note(&format!("unknown command: {word}")),
        }
    }

    /// Pushes a warning toast with `text`.
    fn note(&self, text: &str) {
        overlays::push_toast(&self.toasts, NoticeTone::Warning, text);
    }
}
