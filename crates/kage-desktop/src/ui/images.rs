//! Provider logos and transcript images for the desktop shell.
//!
//! Smudge decodes images on a worker and delivers the pixels to the frame
//! that follows. A load started under the application owner therefore
//! answers [`LoadState::Loading`] first and [`LoadState::Ready`] once the
//! worker's result reached a frame. [`load_bytes`] reports the pixels only
//! when they are ready, so a caller that needs the image on every frame
//! keeps the [`ImageSource`] and binds the image widget to it.
//!
//! The URL cache fetches a URL at most once per run. The bytes are kept
//! beside the decoded image, so a decode that was still loading on the
//! first call can finish on a later one without another request.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use smudge::core::image::Image;
use smudge::core::reactive::Owner;
use smudge::core::semantics::Role;
use smudge::image::{ImageSource, LoadState};
use smudge::prelude::*;
use smudge::widgets::ImageView;

/// The longest side an SVG is rasterized at, in logical pixels.
const SVG_RENDER_PX: f32 = 512.0;

/// The most bytes one URL fetch keeps.
#[cfg(not(target_arch = "wasm32"))]
const FETCH_CAP: usize = 8 * 1024 * 1024;

/// The tallest an image is shown, in logical pixels.
const IMAGE_MAX_H: f32 = 280.0;

/// The image of `source` at its own size, scaled down to the width of its
/// row and to [`IMAGE_MAX_H`]. It takes no room until its pixels are there.
/// An animated image moves where `plays` is set and otherwise stays on its
/// first frame.
pub(crate) fn fitted(source: &ImageSource, plays: bool) -> Element<ImageView> {
    let first = |source: &ImageSource| match source.state() {
        LoadState::Ready(image) => Some(image),
        _ => None,
    };
    let (shown, sized, awaited) = (source.clone(), source.clone(), source.clone());
    let width = move || {
        px(first(&sized).map_or(1.0, |image| {
            let (width, height) = image.natural_size();
            let scale = (IMAGE_MAX_H / height as f32).min(1.0);
            (width as f32 * scale).max(1.0)
        }))
    };
    image(move || if plays { shown.image() } else { first(&shown) })
        .width(pct(100.0))
        .max_width(width)
        .min_height(px(1.0))
        .max_height(px(IMAGE_MAX_H))
        .hidden(move || first(&awaited).is_none())
        .role(Role::Image)
}

/// Whether `bytes` open an SVG document.
///
/// A byte-order mark, an XML declaration or a comment may stand ahead of
/// the root tag, so the search skips each `<` in turn rather than requiring
/// the document to start with `<svg`.
fn is_svg(bytes: &[u8]) -> bool {
    // A raster signature wins: a metadata block may hold the text `<svg`,
    // and the raster loader would have decoded the file correctly.
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(b"\xff\xd8")
        || bytes.starts_with(b"GIF8")
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
        || bytes.starts_with(b"\x00\x00\x01\x00")
    {
        return false;
    }
    let body = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let head = &body[..body.len().min(1024)];
    let mut from = 0;
    while let Some(offset) = head[from..].iter().position(|byte| *byte == b'<') {
        let tag = &head[from + offset..];
        if tag.starts_with(b"<svg") {
            return true;
        }
        from += offset + 1;
    }
    false
}

/// Starts a load of `bytes` in the current application.
///
/// Raster bytes go through smudge's raster loader and SVG bytes through its
/// SVG renderer. A call outside an application, or one whose decode has not
/// finished, still answers a source that reports the state.
#[must_use]
pub fn source_for_bytes(bytes: impl Into<Vec<u8>>) -> ImageSource {
    let bytes = bytes.into();
    if is_svg(&bytes) {
        smudge::image::load_svg_bytes(bytes, SVG_RENDER_PX)
    } else {
        smudge::image::load_image_bytes(bytes)
    }
}

/// Starts a load for an encoded transcript image.
///
/// The mounted row owns the source. Let Smudge deduplicate decoded bytes;
/// hashing the base64 separately added 45 ms for a 2 MiB image in debug.
///
/// # Errors
///
/// Returns the base64 error if `data` is not valid standard base64.
pub(crate) fn source_for_base64(data: &str) -> Result<ImageSource, base64::DecodeError> {
    use base64::Engine as _;

    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map(source_for_bytes)
}

/// The decoded pixels of `bytes`, when the load is ready.
///
/// Returns `None` while a decode is still running, when no application is
/// running, and when the bytes are not a format this build enables. Read
/// [`ImageSource::state`] from [`source_for_bytes`] to tell those apart.
///
/// The first call starts a load and keeps its source alive until the worker
/// answers, because smudge delivers pixels to a source that outlives the
/// call. A caller that reads this inside a binding is woken by the delivery
/// and reads the pixels on the next run. A caller that reads it once gets
/// `None` and has to read again after the frame that applied the delivery.
#[must_use]
pub fn load_bytes(bytes: &[u8]) -> Option<Image> {
    match image_state(bytes)? {
        LoadState::Ready(image) => Some(image),
        _ => None,
    }
}

/// The source for `bytes`, kept alive until it answers.
fn pending_source(bytes: &[u8]) -> Option<(String, ImageSource)> {
    let key = content_key(bytes);
    if let Some(source) = PENDING.with(|pending| pending.borrow().get(&key).cloned()) {
        return Some((key, source));
    }
    let root = Owner::app_root()?;
    let source = source_for_bytes(bytes.to_vec());
    PENDING.with(|pending| pending.borrow_mut().insert(key.clone(), source.clone()));
    // A decode still in flight when the application closes never
    // delivers, so the entry is dropped with the app rather than
    // blocking a later load of the same bytes on this thread.
    let cleanup_key = key.clone();
    root.with(|| {
        Owner::on_cleanup(move || {
            PENDING.with(|pending| pending.borrow_mut().remove(&cleanup_key));
        });
    });
    Some((key, source))
}

/// The state of the load for `bytes`, forgetting the source once it has
/// answered so a decoded image does not outlive the app's own cache.
fn image_state(bytes: &[u8]) -> Option<LoadState> {
    let (key, source) = pending_source(bytes)?;
    let state = source.state();
    if matches!(state, LoadState::Ready(_) | LoadState::Failed(_)) {
        PENDING.with(|pending| pending.borrow_mut().remove(&key));
    }
    Some(state)
}

thread_local! {
    /// Sources whose decode has not answered yet, keyed by content. A
    /// source must outlive the call that started it or smudge drops the
    /// delivery, so the wrapper keeps it until the worker answers.
    static PENDING: RefCell<HashMap<String, ImageSource>> = RefCell::new(HashMap::new());
}

/// A key that identifies one blob by its content, for a cache of sources.
#[must_use]
pub fn content_key(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};

    hex::encode(Sha256::digest(bytes))
}

/// One run's URL image cache.
///
/// The decoded images live in a `HashMap<String, Image>` keyed by URL, as
/// the shell reads them. The fetched bytes live beside it, so a URL whose
/// decode was still loading is not fetched again. A failed fetch is stored
/// as `None`, and a decode that failed is named in a set; neither is
/// retried within the run.
#[derive(Clone, Default)]
pub struct ImageCache {
    images: Rc<RefCell<HashMap<String, Image>>>,
    fetched: Rc<RefCell<HashMap<String, Option<Vec<u8>>>>>,
    failed: Rc<RefCell<HashSet<String>>>,
}

impl ImageCache {
    /// Creates an empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The decoded image for `url`, when it is already cached.
    #[must_use]
    pub fn get(&self, url: &str) -> Option<Image> {
        self.images.borrow().get(url).cloned()
    }

    /// Whether `url` was fetched during this run, whether or not it decoded.
    #[must_use]
    pub fn fetched(&self, url: &str) -> bool {
        self.fetched.borrow().contains_key(url)
    }

    /// Forgets every fetched URL, decoded image and decode failure.
    pub fn clear(&self) {
        self.images.borrow_mut().clear();
        self.fetched.borrow_mut().clear();
        self.failed.borrow_mut().clear();
    }

    /// Fetches `url` at most once, then decodes the bytes it carried.
    ///
    /// Returns the image when its pixels are ready. A later call retries the
    /// decode from the bytes kept from the first fetch, so an image that was
    /// still loading on the first call becomes available without a second
    /// request. Returns `None` when the fetch failed, when no application is
    /// running, or when the format is not one this build decodes; a decode
    /// that failed is remembered so it is not retried every frame.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn fetch_and_load(&self, url: &str) -> Option<Image> {
        if let Some(image) = self.get(url) {
            return Some(image);
        }
        if self.failed.borrow().contains(url) {
            return None;
        }
        let bytes = {
            let mut fetched = self.fetched.borrow_mut();
            match fetched.get(url) {
                Some(bytes) => bytes.clone(),
                None => {
                    let bytes = fetch_bytes(url);
                    fetched.insert(url.to_owned(), bytes.clone());
                    bytes
                }
            }
        }?;
        match image_state(&bytes)? {
            LoadState::Ready(image) => {
                self.images
                    .borrow_mut()
                    .insert(url.to_owned(), image.clone());
                Some(image)
            }
            LoadState::Failed(_) => {
                self.failed.borrow_mut().insert(url.to_owned());
                None
            }
            _ => None,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
thread_local! {
    /// The URL cache the module-level [`fetch_and_load`] uses.
    static DEFAULT_CACHE: ImageCache = ImageCache::new();
}

/// Fetches `url` at most once per run and returns its pixels when ready.
///
/// This is the module-level form of [`ImageCache::fetch_and_load`], backed
/// by one cache on the calling thread.
#[cfg(not(target_arch = "wasm32"))]
#[must_use]
pub fn fetch_and_load(url: &str) -> Option<Image> {
    DEFAULT_CACHE.with(|cache| cache.fetch_and_load(url))
}

/// Fetches `url`'s body as bytes, for callers that decode themselves.
/// Blocked past [`FETCH_CAP`], native only.
#[cfg(not(target_arch = "wasm32"))]
#[must_use]
pub fn fetch_url_bytes(url: &str) -> Option<Vec<u8>> {
    fetch_bytes(url)
}

/// Gets a URL's body as bytes, refusing past [`FETCH_CAP`].
///
/// Any failure, including a non-2xx status, reads as `None`.
#[cfg(not(target_arch = "wasm32"))]
fn fetch_bytes(url: &str) -> Option<Vec<u8>> {
    use std::io::Read as _;

    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(10))
        .user_agent(concat!("kage-desktop/", env!("CARGO_PKG_VERSION")))
        .build();
    let response = agent.get(url).call().ok()?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(FETCH_CAP as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    (!bytes.is_empty()).then_some(bytes)
}

/// The module `rfd` logs its last fallback's failure from.
#[cfg(not(target_arch = "wasm32"))]
const FALLBACK_TARGET: &str = "rfd::backend::xdg_desktop_portal";

/// Set when `rfd` logged that no platform folder picker answered.
#[cfg(not(target_arch = "wasm32"))]
static PICKER_FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Prints errors, and notes the one `rfd` logs when no picker answers.
#[cfg(not(target_arch = "wasm32"))]
struct PickerWatch;

#[cfg(not(target_arch = "wasm32"))]
impl log::Log for PickerWatch {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Error
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        if record.target() == FALLBACK_TARGET {
            PICKER_FAILED.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        eprintln!("kage-desktop: {}: {}", record.target(), record.args());
    }

    fn flush(&self) {}
}

#[cfg(not(target_arch = "wasm32"))]
static PICKER_WATCH: PickerWatch = PickerWatch;

/// Installs the picker logger once. Another logger already installed means
/// the failure record cannot be seen, and a cancel and a failure look alike.
#[cfg(not(target_arch = "wasm32"))]
fn install_picker_watch() {
    use std::sync::Once;

    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        if log::set_logger(&PICKER_WATCH).is_ok() {
            log::set_max_level(log::LevelFilter::Error);
        }
    });
}

/// Opens the platform's folder picker, parented to the window when one is
/// open, and blocks until it answers.
///
/// `Ok(None)` is a cancel.
///
/// # Errors
///
/// Returns why no picker could be shown: no window to parent it to, or the
/// record `rfd` logs when no platform picker answers. The caller then
/// offers the in-app browser instead.
///
/// Native only. A headless test has no window to parent the dialog to, so
/// this function is not called from tests.
#[cfg(not(target_arch = "wasm32"))]
pub fn pick_folder() -> Result<Option<String>, String> {
    install_picker_watch();
    PICKER_FAILED.store(false, std::sync::atomic::Ordering::Relaxed);
    let dialog = rfd::FileDialog::new().set_title("Open folder");
    let picked = smudge::window::handle::with_window_handles(|handles| {
        dialog.set_parent(handles).pick_folder()
    })
    .map_err(|error| format!("the folder picker has no window to parent to: {error}"))?;
    match picked {
        Some(path) => Ok(Some(path.to_string_lossy().into_owned())),
        None if PICKER_FAILED.load(std::sync::atomic::Ordering::Relaxed) => {
            Err("the folder picker failed: no platform dialog answered".to_owned())
        }
        None => Ok(None),
    }
}

/// Asks where to save a file, offering `name`, parented to the window when
/// one is open, and blocks until the user answers.
///
/// `Ok(None)` is a cancel.
///
/// # Errors
///
/// Returns why no picker could be shown, as [`pick_folder`] does.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn pick_target(title: &str, name: &str) -> Result<Option<std::path::PathBuf>, String> {
    install_picker_watch();
    PICKER_FAILED.store(false, std::sync::atomic::Ordering::Relaxed);
    let dialog = rfd::FileDialog::new().set_title(title).set_file_name(name);
    let picked = smudge::window::handle::with_window_handles(|handles| {
        dialog.set_parent(handles).save_file()
    })
    .map_err(|error| format!("the file picker has no window to parent to: {error}"))?;
    if picked.is_none() && PICKER_FAILED.load(std::sync::atomic::Ordering::Relaxed) {
        return Err("the file picker failed: no platform dialog answered".to_owned());
    }
    Ok(picked)
}

/// Opens the platform's file picker for an executable, parented to the
/// window when one is open, and blocks until it answers.
///
/// `None` covers both a cancel and a picker that could not open, told
/// apart in the log by the record `rfd` logs when no picker answers. Native only.
#[cfg(not(target_arch = "wasm32"))]
#[must_use]
pub fn pick_program() -> Option<String> {
    install_picker_watch();
    PICKER_FAILED.store(false, std::sync::atomic::Ordering::Relaxed);
    let dialog = rfd::FileDialog::new()
        .set_title("Choose kage")
        .add_filter("Program", &["exe", ""]);
    let picked = smudge::window::handle::with_window_handles(|handles| {
        dialog.set_parent(handles).pick_file()
    });
    match picked {
        Ok(Some(path)) => Some(path.to_string_lossy().into_owned()),
        Ok(None) if PICKER_FAILED.load(std::sync::atomic::Ordering::Relaxed) => {
            crate::warn("the program picker failed: no platform dialog answered");
            None
        }
        Ok(None) => None,
        Err(error) => {
            crate::warn(&format!(
                "the program picker has no window to parent to: {error}"
            ));
            None
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::{FALLBACK_TARGET, PICKER_FAILED, PICKER_WATCH, is_svg};
    use log::Log;
    use std::sync::atomic::Ordering;

    fn record(target: &str, level: log::Level) {
        PICKER_WATCH.log(
            &log::Record::builder()
                .target(target)
                .level(level)
                .args(format_args!("x"))
                .build(),
        );
    }

    #[test]
    fn only_the_last_fallback_failing_marks_the_picker_failed() {
        PICKER_FAILED.store(false, Ordering::Relaxed);
        record(
            "rfd::backend::xdg_desktop_portal::portal",
            log::Level::Error,
        );
        record(FALLBACK_TARGET, log::Level::Warn);
        assert!(!PICKER_FAILED.load(Ordering::Relaxed));
        record(FALLBACK_TARGET, log::Level::Error);
        assert!(PICKER_FAILED.load(Ordering::Relaxed));
    }

    #[test]
    fn an_svg_is_recognized_past_a_declaration_or_a_comment() {
        assert!(is_svg(b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>"));
        assert!(is_svg(b"<?xml version=\"1.0\"?><svg/>"));
        assert!(is_svg(b"\xef\xbb\xbf<svg/>"));
        assert!(!is_svg(b"<!DOCTYPE html><html></html>"));
        assert!(!is_svg(b"\x89PNG\r\n\x1a\n"));
        assert!(!is_svg(b"\x89PNG\r\n\x1a\n<svg/>"));
        assert!(!is_svg(b"\xff\xd8\xff\xe0<svg/>"));
        assert!(!is_svg(b"GIF89a<svg/>"));
        assert!(!is_svg(b"RIFF\x00\x00\x00\x00WEBP<svg/>"));
        assert!(!is_svg(b"\x00\x00\x01\x00<svg/>"));
    }
}
