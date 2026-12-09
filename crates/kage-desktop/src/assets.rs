//! The embedded brand art: logos and welcome art, included from
//! `assets/brand/`.

/// The nekomata mark, dark palette.
pub(crate) static MARK_SHADOW: &[u8] = include_bytes!("../assets/brand/kage-mark-shadow.svg");
/// The nekomata mark, light palette.
pub(crate) static MARK_DAWN: &[u8] = include_bytes!("../assets/brand/kage-mark-dawn.svg");
/// The welcome screen's glow backdrop, dark palette.
pub(crate) static WELCOME_GLOW_PNG: &[u8] = include_bytes!("../assets/brand/welcome-glow.png");
/// The welcome screen's glow backdrop, light palette.
pub(crate) static WELCOME_GLOW_DAWN_PNG: &[u8] =
    include_bytes!("../assets/brand/welcome-glow-dawn.png");
/// The window icon: the 256 pixel app icon of the freedesktop icon set.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) static WINDOW_ICON_PNG: &[u8] =
    include_bytes!("../assets/icons/hicolor/256x256/apps/kage.png");
