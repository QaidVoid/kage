//! The kage client: one window over one engine link.
//!
//! This commit carries the framework-free spine: preferences, the
//! launch gate, clocks, timings, the paced text reveal, the transports
//! that front `kage-client`, and the smudge shell that draws them.

// The brand art callers return with their views; until then the embeds
// are carried but unreferenced, and CI denies dead code.
/// The desktop's light or dark preference, on Linux through the
/// settings portal.
pub mod appearance;
#[allow(dead_code)]
mod assets;
pub mod clock;
#[allow(dead_code)]
mod cost;
mod external;
/// Frame-time instrumentation behind `KAGE_FRAME_TIMES`, for the
/// NFR-01 budget.
pub mod frame_times;
pub mod gate;
mod modes;
#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
mod picker;
pub mod prefs;
// The views that call the paced reveal return later; until then its
// API is carried but unreferenced, and CI denies dead code.
#[allow(dead_code)]
pub mod reveal;
/// The smudge shell.
pub mod smudge_app;
#[allow(dead_code)]
pub mod store;
pub mod theme;
pub mod themes;
pub mod timing;
pub mod transport;
#[allow(dead_code)]
pub mod update;
#[cfg(target_arch = "wasm32")]
pub mod web;
// The vim layer's key router is carried but unreferenced for now, and
// CI denies dead code.
#[allow(dead_code)]
pub mod vim;

/// Reports a problem on stderr.
pub(crate) fn warn(message: &str) {
    eprintln!("kage-desktop: {message}");
}
