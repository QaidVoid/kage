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

use crate::store::Store;
use crate::transport::{Event, Transport};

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
    /// The composer's draft.
    pub composer_text: RwSignal<String>,
    /// Whether the find bar shows.
    pub find_open: RwSignal<bool>,
    /// The text the find bar filters by.
    pub find_text: RwSignal<String>,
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
        Self {
            row: RwSignal::new(String::new()),
            connection: RwSignal::new(String::new()),
            session_titles: RwSignal::new(Vec::new()),
            selected_session: RwSignal::new(0),
            composer_text: RwSignal::new(String::new()),
            find_open: RwSignal::new(false),
            find_text: RwSignal::new(String::new()),
            transcript_lines: RwSignal::new(Vec::new()),
            transcript_rows: RwSignal::new(Vec::new()),
            stream_lines: RwSignal::new(Vec::new()),
            workbench_tab: RwSignal::new(0),
            settings_open: RwSignal::new(false),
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
        if !snapshot.connection.is_empty() {
            self.connection.set(snapshot.connection);
        }
        apply_event_to_store(&mut self.store.borrow_mut(), event);
        self.refresh();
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

    /// Refreshes the sidebar and transcript from the store. Called after a
    /// store mutation, outside any view's layout.
    pub fn refresh(&self) {
        let store = self.store.borrow();
        self.session_titles.set(session_titles_from_store(&store));
        self.transcript_lines
            .set(transcript_lines_from_store(&store));
        self.transcript_rows
            .set(transcript_rows_from_store(&store));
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
    use kage_client::TranscriptItem;

    let Some(session) = store.active_session() else {
        return Vec::new();
    };
    session
        .items
        .iter()
        .map(|item| match item {
            TranscriptItem::User { content, .. } => text_of(content),
            TranscriptItem::Assistant { text }
            | TranscriptItem::Thinking { text, .. } => text.clone(),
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
        (Key::Escape, Modifiers { control: false, alt: false, meta: false, .. }) => {
            Some("close").filter(|_| settings_open)
        }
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
    /// The settings dialog's visibility.
    pub settings_open: RwSignal<bool>,
}

impl AppState {
    /// The handles the root key capture handler needs.
    #[must_use]
    pub fn shortcuts(&self) -> ShortcutState {
        ShortcutState {
            store: Rc::clone(&self.store),
            session_titles: self.session_titles.clone(),
            transcript_lines: self.transcript_lines.clone(),
            transcript_rows: self.transcript_rows.clone(),
            find_open: self.find_open.clone(),
            settings_open: self.settings_open.clone(),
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
                self.session_titles
                    .set(session_titles_from_store(&self.store.borrow()));
                self.transcript_lines
                    .set(transcript_lines_from_store(&self.store.borrow()));
                self.transcript_rows
                    .set(transcript_rows_from_store(&self.store.borrow()));
            }
            "find" => self.find_open.set(true),
            "settings" => self.settings_open.set(true),
            "close" => {
                self.settings_open.set(false);
                self.find_open.set(false);
            }
            _ => {}
        }
    }
}
