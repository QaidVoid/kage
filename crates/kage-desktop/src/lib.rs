//! The kage client: one window over one engine link.
//!
//! The crate holds the framework-free spine (preferences, the launch
//! gate, clocks, timings and the transports that front `kage-client`)
//! and the desktop shell in [`ui`] that draws them.

/// The desktop's light or dark preference, on Linux through the
/// settings portal.
pub mod appearance;
mod assets;
#[cfg(not(target_arch = "wasm32"))]
mod background;
pub mod clock;
mod cost;
mod external;
#[cfg(not(target_arch = "wasm32"))]
mod file_dialog;
/// Frame-time instrumentation behind `KAGE_FRAME_TIMES`, for the
/// streaming frame budget.
pub mod frame_times;
pub mod gate;
mod modes;
mod package_dialog;
pub mod prefs;
mod project_trust;
mod put_back;
pub mod shortcuts;
pub mod store;
pub mod theme;
pub mod themes;
pub mod timing;
pub mod transport;
/// The desktop shell: every view, built on smudge.
pub mod ui;
pub mod update;
/// The vim layer's pure key router and modeline.
pub mod vim;
#[cfg(target_arch = "wasm32")]
pub mod web;

/// The allocator of the static Linux build. With the one of musl a typed
/// letter took 1.5 ms in a session of 1,000 turns, and with this one 0.55 ms
/// (`tests/speed.rs`).
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Reports a problem on stderr, or on the console of the browser, where
/// stderr goes nowhere.
pub(crate) fn warn(message: &str) {
    let message = format!("kage-desktop: {message}");
    #[cfg(target_arch = "wasm32")]
    web_sys::console::error_1(&message.into());
    #[cfg(not(target_arch = "wasm32"))]
    eprintln!("{message}");
}
