//! The kage client: one window over one engine link.
//!
//! The crate holds the framework-free spine (preferences, the launch
//! gate, clocks, timings and the transports that front `kage-client`)
//! and the desktop shell in [`ui`] that draws them.

/// The desktop's light or dark preference, on Linux through the
/// settings portal.
pub mod appearance;
mod assets;
pub mod clock;
mod cost;
mod external;
/// Frame-time instrumentation behind `KAGE_FRAME_TIMES`, for the
/// streaming frame budget.
pub mod frame_times;
pub mod gate;
mod modes;
mod package_dialog;
pub mod prefs;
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

/// Reports a problem on stderr.
pub(crate) fn warn(message: &str) {
    eprintln!("kage-desktop: {message}");
}
