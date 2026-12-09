//! kage's embedded font faces, registered with smudge's text system.
//!
//! Every face under `assets/fonts` is included in the binary. A face joins
//! the family named in its own metadata, so the five files of a family need
//! no naming here. Registering a family and then preferring it for a generic
//! family makes it the first choice for text that asks for that generic,
//! while the host's fonts still answer for characters these faces lack.

use smudge::prelude::TextSystem;
use smudge::text::{FontError, GenericFamily};

/// The five weights of each of kage's three families.
const FACES: [&[u8]; 15] = [
    include_bytes!("../../assets/fonts/Inter-Regular.ttf"),
    include_bytes!("../../assets/fonts/Inter-Medium.ttf"),
    include_bytes!("../../assets/fonts/Inter-SemiBold.ttf"),
    include_bytes!("../../assets/fonts/Inter-Bold.ttf"),
    include_bytes!("../../assets/fonts/Inter-ExtraBold.ttf"),
    include_bytes!("../../assets/fonts/JetBrainsMono-Regular.ttf"),
    include_bytes!("../../assets/fonts/JetBrainsMono-Medium.ttf"),
    include_bytes!("../../assets/fonts/JetBrainsMono-SemiBold.ttf"),
    include_bytes!("../../assets/fonts/JetBrainsMono-Bold.ttf"),
    include_bytes!("../../assets/fonts/JetBrainsMono-ExtraBold.ttf"),
    include_bytes!("../../assets/fonts/SchibstedGrotesk-Regular.ttf"),
    include_bytes!("../../assets/fonts/SchibstedGrotesk-Medium.ttf"),
    include_bytes!("../../assets/fonts/SchibstedGrotesk-SemiBold.ttf"),
    include_bytes!("../../assets/fonts/SchibstedGrotesk-Bold.ttf"),
    include_bytes!("../../assets/fonts/SchibstedGrotesk-ExtraBold.ttf"),
];

/// The family names kage's views use after registration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KageFonts {
    /// The family used for the interface and ordinary prose.
    pub body: Option<String>,
    /// The family used for headings and display text.
    pub display: Option<String>,
    /// The family used for code and other monospaced text.
    pub mono: Option<String>,
}

/// Registers all of kage's faces on this thread and selects their families.
///
/// Schibsted Grotesk becomes the first choice of sans serif and system UI,
/// with Inter behind it, and JetBrains Mono of monospace. Register on the
/// thread that runs the window, once: the text system keeps the font data
/// for the thread's lifetime.
///
/// # Errors
///
/// Returns [`FontError::NoFace`] when an embedded file holds no readable
/// face, or [`FontError::UnknownFamily`] when a registered family cannot be
/// selected for a generic family.
pub fn register_kage_fonts() -> Result<KageFonts, FontError> {
    TextSystem::with(|system| {
        let mut fonts = KageFonts::default();
        let mut inter = None;
        for bytes in FACES {
            for family in system.register_font(bytes)? {
                if family.starts_with("Inter") && inter.is_none() {
                    inter = Some(family.clone());
                } else if family.starts_with("JetBrains") && fonts.mono.is_none() {
                    fonts.mono = Some(family.clone());
                } else if family.starts_with("Schibsted") && fonts.body.is_none() {
                    fonts.body = Some(family.clone());
                    fonts.display = Some(family.clone());
                }
            }
        }
        if let Some(body) = fonts.body.as_deref() {
            for generic in [GenericFamily::SansSerif, GenericFamily::SystemUi] {
                if let Some(inter) = inter.as_deref() {
                    system.prefer_family(generic, inter)?;
                }
                system.prefer_family(generic, body)?;
            }
        }
        if let Some(mono) = fonts.mono.as_deref() {
            system.prefer_family(GenericFamily::Monospace, mono)?;
        }
        Ok(fonts)
    })
}
