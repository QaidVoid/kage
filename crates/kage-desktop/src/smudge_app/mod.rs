//! The smudge shell for kage.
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

pub mod brand;
pub mod bridge;
pub mod composer;
pub mod controls;
pub mod detail;
pub mod dialogs;
pub mod find;
pub mod fonts;
pub mod images;
pub mod overlays;
pub mod palette;
pub mod pickers;
pub mod settings;
pub mod shell;
pub mod sidebar;
pub mod theme;
pub mod topbar;
pub mod transcript;
pub mod vim;
pub mod workbench;

use std::cell::{OnceCell, RefCell};
use std::rc::Rc;

use kage_client::unquote_and_trim;
use kage_client::wire::NoticeTone;
use smudge::core::app::App;
use smudge::core::channel::channel;
use smudge::prelude::*;

use crate::store::{Command, Store};
#[cfg(not(target_arch = "wasm32"))]
use crate::transport::stdio::{Config as StdioConfig, StdioTransport};
#[cfg(not(target_arch = "wasm32"))]
use crate::transport::ws::WsTransport;
use crate::transport::{Event, Link, State, Transport};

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
    let dark = match &prefs.theme {
        crate::theme::ThemeChoice::Named(name) if name == "kage-dawn" => false,
        crate::theme::ThemeChoice::Named(name) if name == "kage-shadow" => true,
        crate::theme::ThemeChoice::System => true,
        crate::theme::ThemeChoice::Named(_) => true,
    };
    let clear_color = theme::theme_for(dark).color(ColorToken::SURFACE);
    let store = Store::new(&cwd, options.replay())
        .with_prefs(prefs)
        .with_link(options.link(saved_engine.as_deref()));
    let tick_options = options.clone();
    let launch = Launch {
        options,
        cwd,
        saved_engine,
    };
    // The build closure creates the state under the window's owner and
    // leaves a handle here. The configure step runs after the build and
    // reads the same state.
    let held: Rc<OnceCell<Rc<AppState>>> = Rc::new(OnceCell::new());
    let build_held = Rc::clone(&held);
    let configure_held = Rc::clone(&held);

    smudge::window::run_with(
        smudge::window::WindowOptions {
            title: String::from("kage"),
            size: Size {
                width: 1100.0,
                height: 760.0,
            },
            min_size: Some(Size {
                width: 960.0,
                height: 640.0,
            }),
            clear_color,
            ..smudge::window::WindowOptions::default()
        },
        move || {
            let state = Rc::new(AppState::new(store));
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
    let ui_family = match fonts::register_kage_fonts() {
        Ok(fonts) => fonts.ui.unwrap_or_else(|| "Inter".to_owned()),
        Err(error) => {
            eprintln!("kage-desktop: could not register the bundled fonts: {error}");
            "Inter".to_owned()
        }
    };
    match theme::code_theme() {
        Ok(theme) => smudge::markdown::provide_code_theme(theme),
        Err(error) => eprintln!("kage-desktop: could not build the code theme: {error}"),
    }

    let apply = Rc::clone(&state);
    let sender = channel(move |event: Event| apply.apply_event(&event));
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
    provide_text_style(TextStyle {
        family: smudge::text::FontFamily::named(&ui_family).into_owned(),
        size: 13.0,
        line_height: 1.45,
        ..TextStyle::default()
    });
    panel().child(root_view(&state))
}

/// One frame of store work: run the commands the store queued and forward
/// the frames those commands produced to the transport.
///
/// The channel handler applies each event before the pump runs, so a frame
/// absorbed in this frame's drain produces its commands and outgoing frames
/// in the same frame. The pump also runs on frames with no event, for
/// commands raised by a view.
fn pump_frame(store: &Rc<RefCell<Store>>, transport: &Rc<RefCell<Box<dyn Transport>>>) {
    let mut store = store.borrow_mut();
    run_commands(&mut store);
    for frame in store.take_outgoing() {
        transport.borrow().send(frame);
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
pub fn root_view(state: &Rc<AppState>) -> impl IntoElement {
    shell::shell(state)
}

/// Installs the theme and the per-frame store pump.
///
/// Transport events wake the window through the channel's own waker, so the
/// tick only runs when the app asks for a frame; it does not keep the window
/// awake on its own.
fn configure(app: &mut App, state: &AppState, options: &Options) {
    use crate::theme::ThemeChoice;

    let theme_store = Rc::clone(&state.store);
    let dark_at_start = theme_store.borrow().prefs().theme.clone();
    let system_dark = state.system_dark_theme.clone();
    let system_light = state.system_light_theme.clone();
    app.bind_theme(move || {
        let choice = theme_store.borrow().prefs().theme.clone();
        let dark = match choice {
            ThemeChoice::Named(name) if name == "kage-dawn" => false,
            ThemeChoice::Named(name) if name == "kage-shadow" => true,
            ThemeChoice::System => true,
            ThemeChoice::Named(_) => true,
        };
        let _ = (&system_dark, &system_light, &dark_at_start);
        theme::theme_for(dark)
    });
    let pump = Rc::clone(&state.pump);
    let store = Rc::clone(&state.store);
    let toasts = state.toasts.clone();
    let stream_lines = state.stream_lines.clone();

    let stream = options.stream();
    let mut last_append = web_time::Instant::now();
    let mut streamed = 0usize;
    let started = web_time::Instant::now();
    let deadline = options
        .smoke_millis()
        .map(|millis| started + std::time::Duration::from_millis(millis));

    app.set_tick(move |now| {
        if let Some(run) = pump.borrow_mut().as_mut() {
            run();
        }
        let notes = store.borrow_mut().take_notes();
        for note in notes {
            use smudge::widgets::{Toast, ToastKind};
            let mut toast = Toast::new(note.text.clone()).kind(match note.tone {
                NoticeTone::Error => ToastKind::Error,
                NoticeTone::Warn => ToastKind::Warning,
                NoticeTone::Success => ToastKind::Success,
                NoticeTone::Info => ToastKind::Info,
            });
            if let Some(id) = note.undo_archive.clone() {
                let restore_store = Rc::clone(&store);
                toast = toast.action("Undo", move || {
                    restore_store.borrow_mut().restore(&id);
                });
            }
            toasts.show_toast(toast);
        }
        if stream && now.duration_since(last_append) >= std::time::Duration::from_millis(33) {
            last_append = now;
            streamed += 1;
            stream_lines.update(|lines| lines.push(format!("stream chunk {streamed}")));
        }
        if let Some(at) = deadline
            && now >= at
        {
            let data = store.borrow();
            let state = data.state();
            let sessions = state.sessions.len();
            let items: usize = state
                .sessions
                .values()
                .map(|session| session.items.len())
                .sum();
            println!(
                "smoke: connect={} sessions={sessions} items={items} streamed={streamed}",
                data.connect().label()
            );
            drop(data);
            std::process::exit(0);
        }
    });
}
