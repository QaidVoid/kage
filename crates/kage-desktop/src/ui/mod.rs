//! The desktop shell for kage.
//!
//! This is the window layer. It builds a real smudge window from the
//! store and transports, and is the entry point the native binary runs.
//!
//! The flags pick the transport, as the deleted `launch.rs` did: stdio over
//! `kage rpc` by default, `kage serve` over WebSocket with `--ws` and
//! `--token`, or the embedded recording with `--replay`. The state is created
//! inside the build closure, so every signal and toast handle the views bind
//! to lives under the app's owner. A handle to the state is kept for the
//! configure step, which runs after the build. A transport writes [`Event`]s
//! into an async channel; a pump thread forwards them into a smudge channel,
//! whose handler applies them to the signals and the store on the next frame.

pub mod agent_card;
pub mod brand;
pub mod bridge;
pub mod composer;
pub mod controls;
pub mod detail;
pub mod dialogs;
pub mod display;
pub mod draft;
pub mod edit_diff;
pub mod find;
pub mod fonts;
pub mod images;
pub mod kage_palette;
pub mod keyboard;
pub mod minimap;
pub mod overlays;
pub mod palette;
pub mod pickers;
pub mod prompt_menu;
mod queue;
mod reading;
pub mod reply;
pub mod settings;
pub mod settings_data;
pub mod setup;
pub mod shell;
pub mod sidebar;
mod syntax;
pub mod theme;
pub mod tool_output;
pub mod topbar;
pub mod transcript;
mod trust;
pub mod vim;
pub mod workbench;

use std::cell::{Cell, OnceCell, Ref, RefCell, RefMut};
use std::rc::Rc;

use kage_client::unquote_and_trim;
use kage_client::wire::NoticeTone;
use smudge::core::app::App;
use smudge::core::channel::channel;
use smudge::prelude::*;

use crate::store::{Command, Store};

pub use self::bridge::{Pump, SharedTransport};
#[cfg(not(target_arch = "wasm32"))]
use crate::transport::stdio::{Config as StdioConfig, StdioTransport};
#[cfg(not(target_arch = "wasm32"))]
use crate::transport::ws::WsTransport;
use crate::transport::{Event, Link, State, Transport};
pub use smudge::core::channel::UiSender;

use self::bridge::AppState;

/// Which transport the shell connects through.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Wire {
    /// Spawn `kage rpc`, with an optional explicit binary.
    #[default]
    Stdio,
    /// Dial `kage serve` over WebSocket.
    WebSocket {
        /// The `ws://` endpoint, path included.
        url: String,
        /// The bearer token of the endpoint.
        token: String,
    },
    /// Play the embedded recording.
    Replay,
}

/// Command line switches for transport choice and automated runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    /// The transport the flags select.
    wire: Wire,
    /// An explicit engine binary, for stdio.
    rpc_bin: Option<String>,
    /// Quit this many milliseconds after launch, for smoke runs.
    smoke_millis: Option<u64>,
    /// Append synthetic transcript text at 30 Hz on open.
    stream: bool,
    /// Why the flags do not fit together, if they do not.
    error: Option<String>,
    /// Raw flags, resolved by [`parse_args`].
    ws_url: Option<String>,
    token: Option<String>,
    replay: bool,
}

impl Options {
    /// The transport the flags select. Stdio runs `--rpc-bin`, else the
    /// engine the setup screen saved, else `kage` from the path.
    fn transport(&self, saved: Option<&str>) -> Box<dyn Transport> {
        match &self.wire {
            Wire::Stdio => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let config = match self.rpc_bin.as_deref() {
                        Some(program) => StdioConfig {
                            program: program.to_owned(),
                            args: vec!["rpc".to_owned()],
                        },
                        None => StdioConfig::engine(saved),
                    };
                    Box::new(StdioTransport::new(config))
                }
                #[cfg(target_arch = "wasm32")]
                {
                    let _ = saved;
                    Box::new(crate::transport::replay::ReplayTransport::new())
                }
            }
            Wire::WebSocket { url, token } => {
                #[cfg(target_arch = "wasm32")]
                {
                    crate::web::transport(url.clone(), token.clone())
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    Box::new(WsTransport::new(url.clone(), token.clone()))
                }
            }
            Wire::Replay => Box::new(crate::transport::replay::ReplayTransport::new()),
        }
    }

    /// Whether the recording's scripted prompt is in play.
    fn replay(&self) -> bool {
        self.wire == Wire::Replay
    }

    /// Whether the synthetic 30 Hz stream is on.
    fn stream(&self) -> bool {
        self.stream
    }

    /// The timed quit, in milliseconds, when `--smoke` was passed.
    fn smoke_millis(&self) -> Option<u64> {
        self.smoke_millis
    }

    /// Why the flags do not fit together, when they do not.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Whether the flags selected the embedded recording.
    #[must_use]
    pub fn is_replay(&self) -> bool {
        self.replay()
    }

    /// Whether the flags selected a WebSocket endpoint.
    #[must_use]
    pub fn is_ws(&self) -> bool {
        matches!(self.wire, Wire::WebSocket { .. })
    }

    /// The endpoint and token selected by `--ws` and `--token`.
    #[must_use]
    pub fn ws(&self) -> Option<(&str, &str)> {
        match &self.wire {
            Wire::WebSocket { url, token } => Some((url, token)),
            _ => None,
        }
    }

    /// The explicit engine binary selected by `--rpc-bin`.
    #[must_use]
    pub fn rpc_bin(&self) -> Option<&str> {
        self.rpc_bin.as_deref()
    }

    /// Whether `--stream` was passed.
    #[must_use]
    pub fn stream_enabled(&self) -> bool {
        self.stream
    }

    /// The timed quit in milliseconds selected by `--smoke`.
    #[must_use]
    pub fn smoke(&self) -> Option<u64> {
        self.smoke_millis
    }

    /// The link the transport will report, for the store's footer.
    fn link(&self, saved: Option<&str>) -> Link {
        match &self.wire {
            Wire::Stdio => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let program = self
                        .rpc_bin
                        .clone()
                        .unwrap_or_else(|| crate::transport::stdio::engine_program(saved));
                    Link {
                        name: "kage rpc",
                        detail: program,
                    }
                }
                #[cfg(target_arch = "wasm32")]
                {
                    let _ = saved;
                    Link {
                        name: "kage rpc",
                        detail: String::new(),
                    }
                }
            }
            Wire::WebSocket { url, .. } => Link::serve(url),
            Wire::Replay => Link {
                name: "replay",
                detail: "recorded session".to_owned(),
            },
        }
    }
}

/// Parses the flags, keeping every problem in one error message.
///
/// The forms match the deleted launcher: `--ws` needs `--token`, and
/// `--token` cannot stand alone. `--replay` selects the embedded recording.
/// The value flags take a separate argument, never `=`.
#[must_use]
pub fn parse_args(args: impl Iterator<Item = String>) -> Options {
    let mut options = Options::default();
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--smoke" => {
                let millis = args.peek().and_then(|value| value.parse::<u64>().ok());
                if millis.is_some() {
                    args.next();
                }
                options.smoke_millis = Some(millis.unwrap_or(0));
            }
            "--stream" => options.stream = true,
            "--replay" => options.replay = true,
            "--ws" => match args.next() {
                Some(url) => options.ws_url = Some(url),
                None => options.error = Some("--ws needs a ws:// URL".to_owned()),
            },
            "--token" => match args.next() {
                Some(token) => options.token = Some(token),
                None => options.error = Some("--token needs a value".to_owned()),
            },
            "--rpc-bin" => match args.next().as_deref().map(unquote_and_trim) {
                Some("") => {}
                Some(program) => options.rpc_bin = Some(program.to_owned()),
                None => options.error = Some("--rpc-bin needs a path".to_owned()),
            },
            other => {
                let known = other.split_once('=').is_some_and(|(name, _)| {
                    matches!(name, "--ws" | "--token" | "--rpc-bin" | "--smoke")
                });
                let problem = if known {
                    format!("{other} is not a flag form here; pass the value after a space")
                } else {
                    format!("unknown flag: {other}")
                };
                match &mut options.error {
                    Some(error) => {
                        error.push_str("; ");
                        error.push_str(&problem);
                    }
                    None => options.error = Some(problem),
                }
            }
        }
    }
    if options.error.is_some() {
        return options;
    }
    if let Some(url) = options.ws_url.take() {
        match options.token.take() {
            Some(token) => options.wire = Wire::WebSocket { url, token },
            None => {
                options.error =
                    Some("--ws needs --token; the token never rides the URL".to_owned());
                return options;
            }
        }
    } else if options.token.take().is_some() {
        options.error = Some("--token needs --ws".to_owned());
        return options;
    } else if options.replay {
        options.wire = Wire::Replay;
    }
    options
}

/// Opens the smudge window and runs it until it closes.
///
/// # Errors
///
/// Returns the platform's error when the window or its renderer cannot be
/// opened. Bad flags exit with code 2, as the earlier launcher did.
pub fn run() -> Result<(), smudge::window::PlatformError> {
    let options = parse_args(std::env::args().skip(1));
    if let Some(error) = &options.error {
        eprintln!("kage-desktop: {error}");
        std::process::exit(2);
    }
    let prefs = crate::prefs::load();
    let cwd = std::env::current_dir()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_owned());
    let saved_engine = prefs.kage_path.clone();
    // The desktop's appearance decides a System choice; the window is not
    // open yet, so the portal's first answer is read here, and the
    // configure step follows its later changes.
    let system_dark = crate::appearance::system_dark_now();
    let store = Store::new(&cwd, options.replay())
        .with_prefs(prefs)
        .with_link(options.link(saved_engine.as_deref()));
    let tick_options = options.clone();
    let launch = Launch {
        options,
        cwd,
        saved_engine,
        system_dark,
    };
    // The build closure creates the state under the window's owner and
    // leaves a handle here. The configure step runs after the build and
    // reads the same state.
    let held: Rc<OnceCell<Rc<AppState>>> = Rc::new(OnceCell::new());
    let build_held = Rc::clone(&held);
    let configure_held = Rc::clone(&held);

    smudge::window::run_with(
        smudge::window::WindowOptions {
            window: WindowAttributes::new()
                .title("kage")
                .app_id("kage")
                .size(Size::new(1100.0, 760.0))
                .min_size(Size::new(960.0, 640.0))
                .clear_color(ColorToken::WINDOW),
            ..smudge::window::WindowOptions::default()
        },
        move || {
            let state = Rc::new(AppState::new(store));
            state.system_dark.set(launch.system_dark);
            let _ = build_held.set(Rc::clone(&state));
            build(state, launch)
        },
        move |app| {
            let state = configure_held
                .get()
                .expect("the window builds before it configures");
            configure(app, state, &tick_options);
        },
    )
}

/// The values the build closure owns: the flags, the working directory and
/// the engine path saved by the setup screen.
struct Launch {
    options: Options,
    cwd: String,
    saved_engine: Option<String>,
    /// Whether the desktop's appearance is dark, read before the window.
    system_dark: bool,
}

/// Builds the root tree, starts the transport and installs the channel.
///
/// The channel must be created inside the build closure, where an app is
/// current. The sender stays in [`AppState`] for the whole run, so a send
/// after the window closes returns `Closed` rather than writing to a dropped
/// signal. The transport writes into its own async channel; the pump thread
/// forwards each event into the smudge channel, whose handler applies it to
/// the signals and the store.
fn build(state: Rc<AppState>, launch: Launch) -> impl IntoElement {
    // Fonts and syntax colors are installed under this build's owner, so
    // every view mounted below reads them at mount. A failed registration is
    // visible in the log instead of silently falling back to bundled faces.
    if let Err(error) = fonts::register_kage_fonts() {
        eprintln!("kage-desktop: could not register the bundled fonts: {error}");
    }
    #[cfg(not(target_arch = "wasm32"))]
    brand::install_window_icon();
    match theme::code_theme() {
        Ok(theme) => smudge::markdown::provide_code_theme(theme),
        Err(error) => eprintln!("kage-desktop: could not build the code theme: {error}"),
    }

    let apply = Rc::clone(&state);
    let sender = channel(move |event: Event| apply.take_event(&event));
    *state.sender.borrow_mut() = Some(sender.clone());

    let mut transport = launch.options.transport(launch.saved_engine.as_deref());
    state.store.borrow_mut().set_link(transport.link());
    state.store.borrow_mut().set_connect(State::Connecting);

    let (events, incoming) = async_channel::unbounded::<Event>();
    transport.start(events);
    let forwarder = sender.clone();
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::Builder::new()
        .name("kage-events".to_owned())
        .spawn(move || {
            while let Ok(event) = incoming.recv_blocking() {
                if forwarder.send(event).is_err() {
                    break;
                }
            }
        })
        .expect("the event pump thread starts");
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        while let Ok(event) = incoming.recv().await {
            if forwarder.send(event).is_err() {
                break;
            }
        }
    });

    let store = Rc::clone(&state.store);
    let transport = Rc::new(RefCell::new(transport));
    let pump_transport = Rc::clone(&transport);
    *state.pump.borrow_mut() = Some(Box::new(move || pump_frame(&store, &pump_transport)));
    *state.transport.borrow_mut() = Some(transport);

    let _ = launch.cwd;
    root_view(&state)
}

/// A count that moves once a second while the view that asked for it is
/// on screen, for text that tells how long something has run.
fn every_second() -> RwSignal<u32> {
    let beat = RwSignal::new(0_u32);
    let count = beat.clone();
    smudge::core::timer::every(std::time::Duration::from_secs(1), move || {
        count.update(|count| *count = count.wrapping_add(1));
    })
    .detach();
    beat
}

/// UI-owned store whose writes wake the transport pump once per batch.
///
/// The pump then brings the signals the views follow up to date, so a
/// change the user makes shows without waiting for the engine to answer.
pub struct StoreCell {
    inner: RefCell<Store>,
    wake: OnceCell<UiSender<()>>,
    pending: Cell<bool>,
    /// Whether the store changed since the signals last followed it.
    stale: Cell<bool>,
}

impl StoreCell {
    fn new(store: Store) -> Self {
        Self {
            inner: RefCell::new(store),
            wake: OnceCell::new(),
            pending: Cell::new(false),
            stale: Cell::new(false),
        }
    }

    /// Reads the last state without scheduling work.
    pub fn borrow(&self) -> Ref<'_, Store> {
        self.inner.borrow()
    }

    /// Schedules the pump to drain any work this mutation queues and to
    /// refresh the views.
    pub fn borrow_mut(&self) -> RefMut<'_, Store> {
        let store = self.inner.borrow_mut();
        self.stale.set(true);
        if let Some(wake) = self.wake.get()
            && !self.pending.replace(true)
            && wake.send(()).is_err()
        {
            self.pending.set(false);
        }
        store
    }
}

/// Drains commands and frames without asking the window for another wake.
pub(crate) fn pump_frame(store: &StoreCell, transport: &SharedTransport) {
    let mut store = store.inner.borrow_mut();
    run_commands(&mut store);
    store.follow_packages();
    for frame in store.take_outgoing() {
        transport.borrow().send(frame);
    }
}

/// Probes `program` with `--version`: the version it reports, or why it
/// cannot be used.
///
/// A binary written moments ago can still be held open for write by
/// another thread; ETXTBSY clears at once, so the run retries briefly.
#[cfg(not(target_arch = "wasm32"))]
pub fn probe_engine(program: &str) -> Result<String, String> {
    let run = || {
        std::process::Command::new(program)
            .arg("--version")
            .output()
    };
    let mut output = run();
    for _ in 0..4 {
        if !matches!(&output, Err(error) if error.raw_os_error() == Some(26)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        output = run();
    }
    let output = output.map_err(|error| format!("cannot run {program}: {error}"))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let version = text
        .trim()
        .strip_prefix("kage ")
        .ok_or_else(|| format!("{program} is not kage"))?
        .to_owned();
    if !crate::gate::meets_minimum(&version) {
        return Err(format!(
            "That kage is {version}; this app needs {} or newer.",
            crate::gate::MINIMUM_KAGE_VERSION
        ));
    }
    Ok(version)
}

/// Probes `program` in the browser, which cannot run a local process.
#[cfg(target_arch = "wasm32")]
pub fn probe_engine(program: &str) -> Result<String, String> {
    Err(format!("cannot run {program} in the browser"))
}

/// The handles that carry a transport's events into the window, shared so a
/// view opened later can restart the link.
///
/// The setup screen keeps a clone: after the user fixes the engine path it
/// swaps in a fresh transport, and the old one drops, which ends its worker
/// and child process. The sender stays, because the channel outlives a
/// transport.
#[derive(Clone)]
pub struct LinkSlot {
    /// The channel's sender, kept alive for the run.
    pub sender: Rc<RefCell<Option<UiSender<Event>>>>,
    /// The live transport.
    pub transport: Rc<RefCell<Option<SharedTransport>>>,
    /// The per-frame pump that runs store commands and sends frames.
    pub pump: Rc<RefCell<Option<Pump>>>,
    /// The store behind the link.
    pub store: Rc<StoreCell>,
}

impl LinkSlot {
    /// The slot of `state`.
    #[must_use]
    pub fn of(state: &AppState) -> Self {
        Self {
            sender: Rc::clone(&state.sender),
            transport: Rc::clone(&state.transport),
            pump: Rc::clone(&state.pump),
            store: Rc::clone(&state.store),
        }
    }

    /// Whether the link still waits for an engine that can run. Work that
    /// looked for one asks this before [`Self::rearm`], because the user may
    /// have connected another way meanwhile.
    #[must_use]
    pub fn refused(&self) -> bool {
        matches!(self.store.borrow().connect(), State::Refused(_))
    }

    /// Replaces the transport with `transport` and re-arms the pump.
    pub fn rearm(&self, mut transport: impl Transport + 'static) {
        let Some(sender) = self.sender.borrow().clone() else {
            return;
        };
        *self.transport.borrow_mut() = None;
        let (events, incoming) = async_channel::unbounded::<Event>();
        transport.start(events);
        let forwarder = sender;
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::Builder::new()
            .name("kage-events".to_owned())
            .spawn(move || {
                while let Ok(event) = incoming.recv_blocking() {
                    if forwarder.send(event).is_err() {
                        break;
                    }
                }
            })
            .expect("the event pump thread starts");
        #[cfg(target_arch = "wasm32")]
        wasm_bindgen_futures::spawn_local(async move {
            while let Ok(event) = incoming.recv().await {
                if forwarder.send(event).is_err() {
                    break;
                }
            }
        });
        let transport = Rc::new(RefCell::new(Box::new(transport) as Box<dyn Transport>));
        let pump_transport = Rc::clone(&transport);
        let store = Rc::clone(&self.store);
        *self.pump.borrow_mut() = Some(Box::new(move || pump_frame(&store, &pump_transport)));
        *self.transport.borrow_mut() = Some(transport);
        self.store.borrow_mut().set_connect(State::Connecting);
    }
}

/// Runs the commands a store queue produced, in the order it queued them.
///
/// Kept separate from the pump so a headless test can drive the same boot
/// flow without a transport. The recording's prompt is the one its fixture
/// expects, as in the earlier launcher.
pub fn run_commands(store: &mut Store) {
    for command in store.take_commands() {
        match command {
            Command::Handshake { replay_sessions } => store.handshake(replay_sessions),
            Command::NewSession => {
                if store.active_id().is_none() {
                    store.new_session();
                }
            }
            Command::ReplayPrompt => {
                store.prompt("fix the null check");
            }
        }
    }
}

/// The root element, exposed for headless builds of the tree.
#[must_use]
pub fn root_view(state: &Rc<AppState>) -> impl IntoElement + use<> {
    shell::shell(state)
}

/// How long a short message shows: 5 seconds, or longer when `text` takes
/// longer to read.
fn reading_time(text: &str) -> std::time::Duration {
    std::time::Duration::from_millis((60 * text.chars().count() as u64).max(5000))
}

/// Shows `note` where its reader looks: a message with a button, or one
/// that arrives while the settings cover the conversation, pops up over
/// the window. One that stays joins the conversation, and any other shows
/// under the prompt for a moment.
fn show_note(shown: &NoteViews, store: &Rc<StoreCell>, note: crate::store::Note) {
    use smudge::widgets::{Toast, ToastKind};

    if note.undo_archive.is_none() && !shown.settings_open.get() {
        if note.stays && store.borrow_mut().keep_note(note.clone()) {
            return;
        }
        let reading = reading_time(&note.text);
        let message = Rc::new((note.tone, note.text));
        shown.flash.set(Some(Rc::clone(&message)));
        let flash = shown.flash.clone();
        smudge::core::timer::after(reading, move || {
            if flash.get().is_some_and(|now| Rc::ptr_eq(&now, &message)) {
                flash.set(None);
            }
        });
        return;
    }
    let reading = reading_time(&note.text);
    let mut toast = Toast::new(note.text).kind(match note.tone {
        NoticeTone::Error => ToastKind::Error,
        NoticeTone::Warn => ToastKind::Warning,
        NoticeTone::Success => ToastKind::Success,
        NoticeTone::Info => ToastKind::Info,
    });
    if let Some(id) = note.undo_archive {
        let store = Rc::clone(store);
        toast = toast.action("Undo", move || store.borrow_mut().restore(&id));
    }
    if reading > smudge::widgets::TOAST_ACTION_DURATION {
        toast = toast.duration(reading);
    }
    shown.toasts.show_toast(toast);
}

/// The places a message can show in.
struct NoteViews {
    flash: RwSignal<Option<bridge::Flash>>,
    settings_open: RwSignal<bool>,
    toasts: Toasts,
}

/// Runs the transport and message queues on demand. A frame tick would keep
/// the native window rendering even when all its queues were empty.
pub(crate) fn install_pump(state: &Rc<AppState>) -> RwSignal<crate::theme::ThemeChoice> {
    let views = Rc::downgrade(state);
    let pump = Rc::downgrade(&state.pump);
    let store = Rc::clone(&state.store);
    let note_views = NoteViews {
        flash: state.flash.clone(),
        settings_open: state.settings_open.clone(),
        toasts: state.toasts.clone(),
    };
    let weak_store = Rc::downgrade(&store);
    let theme = RwSignal::new(store.borrow().prefs().theme.clone());
    let theme_update = theme.clone();
    let tick = state.engine_tick.clone();
    let package_dialog = state.package_dialog.clone();
    let share_offer = state.share_offer.clone();
    let (trust_ask, trust_open) = (state.trust_ask.clone(), state.trust_open.clone());
    let vim_enabled = state.vim_enabled.clone();
    let draft = state.draft.clone();
    let prefs_seen = Cell::new(store.borrow().prefs_rev());
    let sender = channel(move |()| {
        let Some(store) = weak_store.upgrade() else {
            return;
        };
        store.pending.set(false);
        if let Some(pump) = pump.upgrade()
            && let Some(run) = pump.borrow_mut().as_mut()
        {
            run();
        }
        bridge::show_packages(&store, &package_dialog, &draft);
        bridge::show_share_offer(&store, &share_offer);
        bridge::show_trust(&store, &trust_ask, &trust_open);
        let choice = store.borrow().prefs().theme.clone();
        if theme_update.get() != choice {
            theme_update.set(choice);
        }
        let prefs_rev = store.borrow().prefs_rev();
        if prefs_seen.replace(prefs_rev) != prefs_rev {
            if !store.borrow().is_replay() {
                crate::prefs::save(store.borrow().prefs());
            }
            let vim = store.borrow().prefs().vim;
            if vim_enabled.get() != vim {
                vim_enabled.set(vim);
            }
            tick.update(|tick| *tick = tick.wrapping_add(1));
        }
        if let Some(state) = views.upgrade()
            && store.stale.get()
        {
            state.refresh_all();
        }
        let exported = store.inner.borrow_mut().take_exported();
        if let Some((name, text)) = exported {
            save_exported(&store, name, text);
        }
        let notes = store.inner.borrow_mut().take_notes();
        for note in notes {
            show_note(&note_views, &store, note);
        }
    });
    let _ = store.wake.set(sender);
    drop(store.borrow_mut());
    theme
}

/// Saves an exported conversation as `name` and says where it went.
fn save_exported(store: &Rc<StoreCell>, name: String, text: String) {
    let store = Rc::clone(store);
    crate::external::save(name, text, move |saved| {
        let (tone, text) = match saved {
            Ok(None) => return,
            Ok(Some(path)) => (NoticeTone::Success, format!("Saved to {path}")),
            Err(error) => (
                NoticeTone::Error,
                format!("The conversation was not saved: {error}"),
            ),
        };
        store.borrow_mut().note(tone, text);
    });
}

/// Draws the app in the theme `choice` names, following later changes.
pub(crate) fn bind_theme(
    app: &mut App,
    state: &AppState,
    choice: RwSignal<crate::theme::ThemeChoice>,
) {
    use crate::theme::ThemeChoice;

    let appearance_dark = state.system_dark.clone();
    let dark_pick = state.system_dark_theme.clone();
    let light_pick = state.system_light_theme.clone();
    let themes = state.user_themes.clone();
    let palette = move || {
        let dark = appearance_dark.get();
        let name = match choice.get() {
            ThemeChoice::Named(name) => name,
            ThemeChoice::System if dark => dark_pick.get(),
            ThemeChoice::System => light_pick.get(),
        };
        themes.with(|user| theme::theme_named(&name, dark, user))
    };
    let scheme = palette.clone();
    app.bind_color_scheme(move || Some(scheme().scheme()));
    app.bind_stylesheet(move || palette().sheet());
}

/// Installs the theme, transport pump, and optional smoke timers.
fn configure(app: &mut App, state: &Rc<AppState>, options: &Options) {
    use smudge::core::timer::{after, now};
    use std::time::Duration;

    let theme_choice = install_pump(state);
    #[cfg(not(target_arch = "wasm32"))]
    pump_update_check(state);
    #[cfg(target_os = "linux")]
    crate::appearance::follow(state.system_dark.clone());
    bind_theme(app, state, theme_choice);

    let streamed = Rc::new(Cell::new(0));
    if options.stream() {
        schedule_stream(
            crate::frame_times::Ticker::hz30(now()),
            Rc::clone(&streamed),
            state.stream_lines.clone(),
        );
    }
    if let Some(millis) = options.smoke_millis() {
        let store = Rc::clone(&state.store);
        after(Duration::from_millis(millis), move || {
            let data = store.borrow();
            let state = data.state();
            let sessions = state.sessions.len();
            let items: usize = state
                .sessions
                .values()
                .map(|session| session.items.len())
                .sum();
            println!(
                "smoke: connect={} sessions={sessions} items={items} streamed={}",
                data.connect().label(),
                streamed.get()
            );
            smudge::core::window::close();
        });
    }
}

/// Schedules synthetic appends against a fixed clock so late wakes do not
/// shift the next sample and make the smoke rate drift.
fn schedule_stream(
    ticker: crate::frame_times::Ticker,
    count: Rc<Cell<usize>>,
    lines: RwSignal<Vec<String>>,
) {
    use smudge::core::timer::{after, now};

    let due = ticker.due_in(now());
    let mut scheduled = Some(ticker);
    after(due, move || {
        let Some(mut ticker) = scheduled.take() else {
            return;
        };
        if ticker.tick(now()) {
            count.set(ticker.fired());
            lines.set(vec![format!("stream chunk {}", ticker.fired())]);
        }
        schedule_stream(ticker, Rc::clone(&count), lines.clone());
    });
}

/// Arms the daily release check while the app runs. The first ask
/// waits a day from launch and later ones repeat daily; the check
/// itself also stays quiet until the last persisted check ages past a
/// day. Native only: the browser never checks.
#[cfg(not(target_arch = "wasm32"))]
fn pump_update_check(state: &AppState) {
    schedule_update_check(Rc::clone(&state.store), state.toasts.clone());
}

/// Waits a day, runs one check, and re-arms itself.
#[cfg(not(target_arch = "wasm32"))]
fn schedule_update_check(store: Rc<StoreCell>, toasts: Toasts) {
    use smudge::core::timer::after;
    use std::time::Duration;

    after(Duration::from_secs(24 * 60 * 60), move || {
        announce_update_check(&store, &toasts);
        schedule_update_check(Rc::clone(&store), toasts.clone());
    });
}

/// Runs one throttled check on its own thread. The channel handler
/// applies the outcome to the preferences and, when a newer release
/// is pending, raises an Info toast whose action opens the releases
/// page and clears the badge.
#[cfg(not(target_arch = "wasm32"))]
fn announce_update_check(store: &Rc<StoreCell>, toasts: &Toasts) {
    use smudge::widgets::{Toast, ToastKind};

    let apply_store = Rc::clone(store);
    let apply_toasts = toasts.clone();
    let prefs = store.borrow().prefs().clone();
    let apply = channel(move |outcome: Option<crate::update::CheckOutcome>| {
        let Some(outcome) = outcome else {
            return;
        };
        let engine = apply_store
            .borrow()
            .state()
            .agent
            .as_ref()
            .and_then(|agent| agent.version.clone());
        apply_store.borrow_mut().update_prefs(|current| {
            crate::update::apply_outcome(current, outcome, engine.as_deref());
        });
        let text = crate::update::pending_update(apply_store.borrow().prefs(), engine.as_deref());
        let Some(text) = text else {
            return;
        };
        let releases = Rc::clone(&apply_store);
        apply_toasts.show_toast(Toast::new(text).kind(ToastKind::Info).action(
            "Releases",
            move || {
                crate::update::open_releases();
                releases
                    .borrow_mut()
                    .update_prefs(|current| current.update_badge = false);
            },
        ));
    });
    let _ = std::thread::Builder::new()
        .name("kage-update-check".to_owned())
        .spawn(move || {
            let _ = apply.send(crate::update::run_check(&prefs, false));
        })
        .expect("the check thread starts");
}

#[cfg(test)]
mod tests {
    use kage_client::Frame;
    use serde_json::json;
    use smudge::core::app::AppConfig;
    use smudge::core::input::InputEvent;
    use smudge::text::TextDocument;

    use super::*;

    /// A desktop on an idle session of a scripted host, with its message
    /// queue running.
    fn idle_session() -> (App, Rc<AppState>) {
        TextSystem::bundled_only().install();
        let mut store = Store::new("/project", true);
        store.set_connect(State::Connected);
        store.handshake(false);
        let mut answer = |method: &str, result: serde_json::Value| {
            let asked = store
                .take_outgoing()
                .into_iter()
                .find_map(|frame| match frame {
                    Frame::Request {
                        id, method: sent, ..
                    } if sent == method => Some(id),
                    _ => None,
                });
            let id = asked.unwrap_or_else(|| panic!("no {method}"));
            store.absorb(Frame::Success { id, result });
            store.new_session();
        };
        answer(
            "initialize",
            json!({ "protocolVersion": 1, "agentInfo": { "name": "kage", "version": "0.7.0" } }),
        );
        answer("session/new", json!({ "sessionId": "one" }));
        let state = Rc::new(AppState::new(store));
        state.splash.set(overlays::Splash::Gone);
        let mounted = Rc::clone(&state);
        let config = AppConfig {
            viewport: Size::new(1100.0, 760.0),
            scale: 1.0,
            clear_color: Color::WHITE.into(),
            repaint: smudge::core::app::RepaintMode::Damage,
        };
        let mut app = App::new(config, move || {
            install_pump(&mounted);
            root_view(&mounted).into_any()
        });
        theme::theme_for(true).install(&mut app);
        for _ in 0..3 {
            app.frame();
        }
        (app, state)
    }

    #[test]
    fn an_error_shows_in_an_idle_conversation_at_once() {
        let (mut app, state) = idle_session();
        let text = "The model is not available.";
        state.store.borrow_mut().note(NoticeTone::Error, text);
        for _ in 0..3 {
            app.frame();
        }
        let nodes = app.semantics_nodes();
        let shown = |part: &Option<String>| part.as_ref().is_some_and(|it| it.contains(text));
        assert!(
            nodes.iter().any(|it| shown(&it.label) || shown(&it.value)),
            "the message waits for the next answer"
        );
    }

    fn shows(app: &App, text: &str) -> bool {
        app.semantics_nodes()
            .iter()
            .any(|node| node.label.as_deref() == Some(text) || node.value.as_deref() == Some(text))
    }

    fn press(app: &mut App, name: &str) {
        let nodes = app.semantics_nodes();
        let found = nodes
            .iter()
            .find(|node| node.label.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("nothing is named {name:?}"));
        let position = smudge::core::geometry::Point {
            x: f32::midpoint(found.bounds.x0, found.bounds.x1),
            y: f32::midpoint(found.bounds.y0, found.bounds.y1),
        };
        let pointer = smudge::core::input::Pointer::MOUSE;
        app.handle_event(InputEvent::PointerMoved { pointer, position });
        let button = smudge::core::input::PointerButton::Primary;
        app.handle_event(InputEvent::PointerDown {
            pointer,
            position,
            button,
        });
        app.handle_event(InputEvent::PointerUp {
            pointer,
            position,
            button,
        });
        for _ in 0..3 {
            app.frame();
        }
    }

    #[test]
    fn prompts_sent_during_a_run_show_until_they_are_taken_back_or_removed() {
        let (mut app, state) = idle_session();
        let send = composer::submit_handler(&state);
        for text in ["start", "then the docs", "then the tests"] {
            state.composer_text.set(TextDocument::from(text));
            send(false);
        }
        for _ in 0..3 {
            app.frame();
        }
        assert!(shows(&app, "then the docs") && shows(&app, "then the tests"));

        press(&mut app, "Remove");
        assert!(!shows(&app, "then the docs"));
        press(&mut app, "Edit");
        assert_eq!(state.draft.get().text, "then the tests");
        assert!(!shows(&app, "Edit"), "nothing waits any more");
    }

    #[test]
    fn a_second_prompt_waits_in_the_composer_while_a_session_opens() {
        let (mut app, state) = idle_session();
        state.store.borrow_mut().show_welcome();
        state.refresh();
        app.frame();
        let _ = state.store.borrow_mut().take_outgoing();
        let send = composer::submit_handler(&state);
        for text in ["the first", "the second"] {
            state.composer_text.set(TextDocument::from(text));
            send(false);
            app.frame();
        }
        assert_eq!(state.draft.get().text, "the second");

        let sent = state.store.borrow_mut().take_outgoing();
        let [Frame::Request { id, method, .. }] = &sent[..] else {
            panic!("only the open went out: {sent:?}");
        };
        assert_eq!(method, "session/new");
        state.store.borrow_mut().absorb(Frame::Success {
            id: id.clone(),
            result: json!({ "sessionId": "two" }),
        });
        state.refresh();
        for _ in 0..3 {
            app.frame();
        }
        assert_eq!(state.store.borrow().active_id(), Some("two"));
        assert_eq!(state.draft.get().text, "the second");
    }
}
