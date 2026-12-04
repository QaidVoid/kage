//! The browser entry: boots the shell once `web/boot.js` has drawn its
//! connection form.
//!
//! `boot.js` owns the page. It renders the server URL and token form,
//! reads the `?ws=` developer override, and only then loads this bundle.
//! It hands both values over through `window.__kageConnect`, so the token
//! never rides a URL. This module reads that handoff, dials the WebSocket
//! subprotocol with it, and starts the same shell the native binary runs,
//! drawing into the page's canvas by id.
//!
//! The pure helpers at the top are compiled on every target so the native
//! tests in `tests/smudge_web.rs` can exercise them without a browser.
//! Everything that reaches the browser API lives in [`wasm`].

/// The id of the canvas the page hands to the window.
pub(crate) const CANVAS_ID: &str = "kage-canvas";

/// The prefix of the subprotocol entry kage's own client sends.
const TOKEN_SUBPROTOCOL_PREFIX: &str = "kage.";

/// What `boot.js` hands over once the connection form is submitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handshake {
    /// The `ws://` endpoint of a `kage serve`.
    pub server: String,
    /// The token the endpoint expects, carried as a subprotocol.
    pub token: String,
}

/// Why a submitted server and token cannot form a handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandshakeError {
    /// The form submitted no server URL.
    EmptyServer,
    /// The form submitted no token.
    EmptyToken,
    /// The server URL is not a `ws://` or `wss://` endpoint.
    NotWebSocket,
}

impl Handshake {
    /// Validates the two values the form submits.
    ///
    /// Surrounding whitespace is dropped. The server must name a host on
    /// the `ws://` or `wss://` scheme, and the token must not be empty.
    /// A value that fails is reported rather than dialed, so the page can
    /// show why instead of a client that never connects.
    ///
    /// # Errors
    ///
    /// Returns [`HandshakeError::EmptyServer`] or
    /// [`HandshakeError::EmptyToken`] when a value is blank, and
    /// [`HandshakeError::NotWebSocket`] when the server is not a
    /// WebSocket URL.
    pub fn parse(server: &str, token: &str) -> Result<Self, HandshakeError> {
        let server = server.trim();
        let token = token.trim();
        if server.is_empty() {
            return Err(HandshakeError::EmptyServer);
        }
        if token.is_empty() {
            return Err(HandshakeError::EmptyToken);
        }
        let Some(rest) = websocket_rest(server) else {
            return Err(HandshakeError::NotWebSocket);
        };
        if rest.is_empty()
            || rest.starts_with('/')
            || rest.starts_with('?')
            || rest.starts_with('#')
        {
            return Err(HandshakeError::NotWebSocket);
        }
        Ok(Self {
            server: server.to_owned(),
            token: token.to_owned(),
        })
    }
}

impl std::fmt::Display for HandshakeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyServer => formatter.write_str("enter the server URL"),
            Self::EmptyToken => formatter.write_str("enter the token"),
            Self::NotWebSocket => {
                formatter.write_str("the server URL must start with ws:// or wss://")
            }
        }
    }
}

/// The part of `server` after its WebSocket scheme, when it has one.
///
/// URL schemes are case-insensitive, so `WS://` is accepted and keeps the
/// rest of the string as typed.
fn websocket_rest(server: &str) -> Option<&str> {
    for scheme in ["ws://", "wss://"] {
        if server.len() >= scheme.len() && server[..scheme.len()].eq_ignore_ascii_case(scheme) {
            return Some(&server[scheme.len()..]);
        }
    }
    None
}

/// The `kage.<token>` subprotocol entry for `token`.
pub(crate) fn token_subprotocol(token: &str) -> String {
    format!("{TOKEN_SUBPROTOCOL_PREFIX}{token}")
}

/// The wasm transport for a validated handshake.
///
/// `smudge_app::Options` keeps the native `Wire::WebSocket` arm on
/// `WsTransport`; on wasm it calls this helper instead, because the
/// browser owns the socket. See the report for the two-line patch that
/// selects it.
#[cfg(target_arch = "wasm32")]
pub(crate) fn transport(
    server: impl Into<String>,
    token: impl Into<String>,
) -> Box<dyn crate::transport::Transport> {
    Box::new(crate::transport::web::WebTransport::new(server, token))
}

#[cfg(target_arch = "wasm32")]
mod wasm {
    use std::cell::RefCell;
    use std::rc::Rc;

    use smudge::core::app::App;
    use smudge::core::channel::channel;
    use smudge::prelude::*;
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen::prelude::*;

    use crate::smudge_app::bridge::AppState;
    use crate::smudge_app::{fonts, root_view, run_commands, theme};
    use crate::store::Store;
    use crate::transport::{Event, Link, State, Transport};

    use super::{CANVAS_ID, Handshake};

    /// The wasm entry the generated glue calls after `boot.js` submits
    /// the form. It finds or creates the page canvas, reads the handoff,
    /// and starts the shell on it.
    #[wasm_bindgen(start)]
    pub fn boot() {
        let Some(handshake) = handshake() else {
            crate::warn("the page handed over no connection details");
            return;
        };
        if ensure_canvas().is_none() {
            crate::warn("the page has no canvas and none could be created");
            return;
        }
        if let Err(error) = start(handshake) {
            crate::warn(&format!("the browser window did not start: {error}"));
        }
    }

    /// Reads `window.__kageConnect`, or `None` while the form still shows.
    ///
    /// The handoff is a plain object literal from `boot.js`, so it is read
    /// by key through `Reflect` rather than bound to a struct: a missing or
    /// non-string key refuses the dial instead of panicking in the browser.
    fn handshake() -> Option<Handshake> {
        let value: JsValue = web_sys::window()?.get("__kageConnect").map(JsValue::from)?;
        if value.is_null() || value.is_undefined() {
            return None;
        }
        let field = |name: &str| {
            let key: JsValue = name.into();
            js_sys::Reflect::get(&value, &key)
                .ok()
                .filter(|found| !found.is_null() && !found.is_undefined())
                .and_then(|found| found.as_string())
        };
        let server = field("server")?;
        let token = field("token")?;
        match Handshake::parse(&server, &token) {
            Ok(handshake) => Some(handshake),
            Err(error) => {
                crate::warn(&format!(
                    "the connection form sent an invalid handshake: {error}"
                ));
                None
            }
        }
    }

    /// The canvas the shell draws on: the one `boot.js` left in the page,
    /// or one this module creates. The page styles it to fill the viewport,
    /// and the window follows the size the page gives it.
    fn ensure_canvas() -> Option<web_sys::HtmlCanvasElement> {
        let document = web_sys::window()?.document()?;
        if let Some(found) = document.get_element_by_id(CANVAS_ID) {
            return found.dyn_into().ok();
        }
        let element = document.create_element("canvas").ok()?;
        element.set_id(CANVAS_ID);
        let canvas: web_sys::HtmlCanvasElement = element.dyn_into().ok()?;
        let style = canvas.style();
        let _ = style.set_property("position", "absolute");
        let _ = style.set_property("inset", "0");
        let _ = style.set_property("width", "100%");
        let _ = style.set_property("height", "100%");
        document.body()?.append_child(&canvas).ok()?;
        Some(canvas)
    }

    /// Starts the shell on the page canvas. The call returns once the
    /// browser's event loop owns the window.
    fn start(handshake: Handshake) -> Result<(), smudge::window::PlatformError> {
        let state = Rc::new(AppState::new(
            Store::new(String::new(), false).with_link(Link::serve(&handshake.server)),
        ));
        let build_state = Rc::clone(&state);
        let configure_state = Rc::clone(&state);
        smudge::window::run_with(
            smudge::window::WindowOptions {
                title: String::from("kage"),
                clear_color: Color::rgb(15, 14, 19),
                web_canvas: Some(String::from(CANVAS_ID)),
                ..smudge::window::WindowOptions::default()
            },
            move || build(build_state, handshake),
            move |app| configure(app, &configure_state),
        )
    }

    /// Builds the same root tree as `smudge_app::build`, with the browser
    /// transport. The native build is private, so this mirrors its setup
    /// and ends on the shared [`root_view`].
    fn build(state: Rc<AppState>, handshake: Handshake) -> impl IntoElement {
        let ui_family = match fonts::register_kage_fonts() {
            Ok(fonts) => fonts.ui.unwrap_or_else(|| "Inter".to_owned()),
            Err(error) => {
                crate::warn(&format!("could not register the bundled fonts: {error}"));
                "Inter".to_owned()
            }
        };
        match theme::code_theme() {
            Ok(theme) => smudge::markdown::provide_code_theme(theme),
            Err(error) => crate::warn(&format!("could not build the code theme: {error}")),
        }

        let apply = Rc::clone(&state);
        let sender = channel(move |event: Event| apply.apply_event(&event));
        *state.sender.borrow_mut() = Some(sender.clone());

        let mut transport = super::transport(handshake.server, handshake.token);
        state.store.borrow_mut().set_link(transport.link());
        state.store.borrow_mut().set_connect(State::Connecting);

        // No worker thread exists in the browser, so the event pump runs as
        // a local task. The smudge channel still applies each event on the
        // application's thread, in order.
        let (events, incoming) = async_channel::unbounded::<Event>();
        transport.start(events);
        wasm_bindgen_futures::spawn_local(async move {
            while let Ok(event) = incoming.recv().await {
                if sender.send(event).is_err() {
                    break;
                }
            }
        });

        let store = Rc::clone(&state.store);
        let transport = Rc::new(RefCell::new(transport));
        let pump_transport = Rc::clone(&transport);
        *state.pump.borrow_mut() = Some(Box::new(move || pump_frame(&store, &pump_transport)));
        *state.transport.borrow_mut() = Some(transport);

        provide_text_style(TextStyle {
            family: smudge::text::FontFamily::named(&ui_family).into_owned(),
            line_height: 1.618,
            ..TextStyle::default()
        });
        panel().child(root_view(&state))
    }

    /// One frame of store work: run the commands the store queued and send
    /// the frames those commands produced to the transport.
    fn pump_frame(store: &Rc<RefCell<Store>>, transport: &Rc<RefCell<Box<dyn Transport>>>) {
        let mut store = store.borrow_mut();
        run_commands(&mut store);
        for frame in store.take_outgoing() {
            transport.borrow().send(frame);
        }
    }

    /// Installs the theme and the per-frame store pump.
    fn configure(app: &mut App, state: &AppState) {
        app.set_theme(theme::theme_for(true));
        let pump = Rc::clone(&state.pump);
        app.set_tick(move |_now| {
            if let Some(run) = pump.borrow_mut().as_mut() {
                run();
            }
        });
    }
}
