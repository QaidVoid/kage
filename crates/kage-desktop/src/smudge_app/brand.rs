//! Brand marks and Lucide icons for the smudge shell.
//!
//! The egui app embedded the same Lucide SVGs from `assets/icons` and the
//! nekomata mark from `assets/brand`. Smudge renders SVG bytes through
//! [`smudge::image::load_svg_bytes`], and the decoded pixels are tinted by
//! [`smudge::widgets::ImageExt::tint`] the way egui tinted its upload.
//!
//! Lucide strokes are `currentColor`. The SVG renderer resolves that to
//! black when the document carries no `color`, so the bytes are rewritten
//! to white once, then the theme token multiplies onto the alpha coverage.

use smudge::image::{ImageSource, load_image_bytes};
use smudge::prelude::{Element, ImageView, image, px};

/// The brand mark's longest side in logical pixels, as the sidebar draws it.
pub const MARK_SIZE: f32 = 16.0;

/// The longest side icons are rasterized at, in logical pixels.
const ICON_RASTER_PX: f32 = 16.0;

/// The white the strokes are set to, so a tint multiplies to the theme color.
const TINT_BASE: &str = "#FFFFFF";

/// The shadow brand mark, embedded from the egui app's asset.
pub const MARK_SHADOW_BYTES: &[u8] = include_bytes!("../../assets/brand/kage-mark-shadow.svg");

/// The white the Lucide strokes are rewritten to before tinting.
fn tinted(bytes: &'static [u8]) -> Vec<u8> {
    let needle = b"currentColor";
    if !bytes.windows(needle.len()).any(|window| window == needle) {
        return bytes.to_vec();
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    while let Some(at) = rest
        .windows(needle.len())
        .position(|window| window == needle)
    {
        out.extend_from_slice(&rest[..at]);
        out.extend_from_slice(TINT_BASE.as_bytes());
        rest = &rest[at + needle.len()..];
    }
    out.extend_from_slice(rest);
    out
}

/// The asset path of one icon, relative to the crate root.
///
/// Kept pure so a headless test can check the mapping without an app.
#[must_use]
pub fn icon_path(name: &str) -> &'static str {
    match name {
        "pencil" => "../../assets/icons/pencil.svg",
        "square-pen" => "../../assets/icons/square-pen.svg",
        "pen-line" => "../../assets/icons/pen-line.svg",
        "search" => "../../assets/icons/search.svg",
        "folder" => "../../assets/icons/folder.svg",
        "folder-open" => "../../assets/icons/folder-open.svg",
        "list" => "../../assets/icons/list.svg",
        "settings" => "../../assets/icons/settings.svg",
        "gear" => "../../assets/icons/settings.svg",
        "plus" => "../../assets/icons/plus.svg",
        "chevron-down" => "../../assets/icons/chevron-down.svg",
        "chevron-right" => "../../assets/icons/chevron-right.svg",
        "check" => "../../assets/icons/check.svg",
        "star" => "../../assets/icons/star.svg",
        "star-fill" => "../../assets/icons/star-fill.svg",
        "arrow-up" => "../../assets/icons/arrow-up.svg",
        "circle" => "../../assets/icons/circle.svg",
        "help" => "../../assets/icons/circle.svg",
        "ellipsis" => "../../assets/icons/ellipsis.svg",
        "panel-left" => "../../assets/icons/panel-left.svg",
        "panel-right" => "../../assets/icons/panel-right.svg",
        "file-text" => "../../assets/icons/file-text.svg",
        "file-diff" => "../../assets/icons/file-diff.svg",
        "users" => "../../assets/icons/users.svg",
        "terminal" => "../../assets/icons/terminal.svg",
        "lightbulb" => "../../assets/icons/lightbulb.svg",
        "git-branch" => "../../assets/icons/git-branch.svg",
        "layers" => "../../assets/icons/layers.svg",
        "download" => "../../assets/icons/download.svg",
        "copy" => "../../assets/icons/copy.svg",
        "x" => "../../assets/icons/x.svg",
        "archive" => "../../assets/icons/archive.svg",
        "list-todo" => "../../assets/icons/list-todo.svg",
        "shield" => "../../assets/icons/shield-question-mark.svg",
        "shield-check" => "../../assets/icons/shield-check.svg",
        "shield-alert" => "../../assets/icons/shield-alert.svg",
        "shield-x" => "../../assets/icons/shield-x.svg",
        "hand" => "../../assets/icons/hand.svg",
        "eye" => "../../assets/icons/eye.svg",
        "eye-off" => "../../assets/icons/eye-off.svg",
        "paperclip" => "../../assets/icons/paperclip.svg",
        "target" => "../../assets/icons/target.svg",
        "star-off" => "../../assets/icons/star-off.svg",
        "square-terminal" => "../../assets/icons/square-terminal.svg",
        "pause" => "../../assets/icons/pause.svg",
        "globe" => "../../assets/icons/globe.svg",
        "waypoints" => "../../assets/icons/waypoints.svg",
        "pin" => "../../assets/icons/pin.svg",
        "pin-off" => "../../assets/icons/pin-off.svg",
        "server" => "../../assets/icons/server.svg",
        "slash" => "../../assets/icons/slash.svg",
        "at-sign" => "../../assets/icons/at-sign.svg",
        _ => "../../assets/icons/circle.svg",
    }
}

/// The bytes of one icon, with its strokes set to white for tinting.
#[must_use]
pub fn icon_bytes(name: &str) -> Vec<u8> {
    match name {
        "pencil" => tinted(include_bytes!("../../assets/icons/pencil.svg")),
        "square-pen" => tinted(include_bytes!("../../assets/icons/square-pen.svg")),
        "pen-line" => tinted(include_bytes!("../../assets/icons/pen-line.svg")),
        "search" => tinted(include_bytes!("../../assets/icons/search.svg")),
        "folder" => tinted(include_bytes!("../../assets/icons/folder.svg")),
        "folder-open" => tinted(include_bytes!("../../assets/icons/folder-open.svg")),
        "list" => tinted(include_bytes!("../../assets/icons/list.svg")),
        "settings" | "gear" => tinted(include_bytes!("../../assets/icons/settings.svg")),
        "plus" => tinted(include_bytes!("../../assets/icons/plus.svg")),
        "chevron-down" => tinted(include_bytes!("../../assets/icons/chevron-down.svg")),
        "chevron-right" => tinted(include_bytes!("../../assets/icons/chevron-right.svg")),
        "check" => tinted(include_bytes!("../../assets/icons/check.svg")),
        "star" => tinted(include_bytes!("../../assets/icons/star.svg")),
        "star-fill" => tinted(include_bytes!("../../assets/icons/star-fill.svg")),
        "arrow-up" => tinted(include_bytes!("../../assets/icons/arrow-up.svg")),
        "circle" | "help" => tinted(include_bytes!("../../assets/icons/circle.svg")),
        "ellipsis" => tinted(include_bytes!("../../assets/icons/ellipsis.svg")),
        "panel-left" => tinted(include_bytes!("../../assets/icons/panel-left.svg")),
        "panel-right" => tinted(include_bytes!("../../assets/icons/panel-right.svg")),
        "file-text" => tinted(include_bytes!("../../assets/icons/file-text.svg")),
        "file-diff" => tinted(include_bytes!("../../assets/icons/file-diff.svg")),
        "users" => tinted(include_bytes!("../../assets/icons/users.svg")),
        "terminal" => tinted(include_bytes!("../../assets/icons/terminal.svg")),
        "lightbulb" => tinted(include_bytes!("../../assets/icons/lightbulb.svg")),
        "git-branch" => tinted(include_bytes!("../../assets/icons/git-branch.svg")),
        "layers" => tinted(include_bytes!("../../assets/icons/layers.svg")),
        "download" => tinted(include_bytes!("../../assets/icons/download.svg")),
        "copy" => tinted(include_bytes!("../../assets/icons/copy.svg")),
        "x" => tinted(include_bytes!("../../assets/icons/x.svg")),
        "archive" => tinted(include_bytes!("../../assets/icons/archive.svg")),
        "list-todo" => tinted(include_bytes!("../../assets/icons/list-todo.svg")),
        "shield" => tinted(include_bytes!(
            "../../assets/icons/shield-question-mark.svg"
        )),
        "shield-check" => tinted(include_bytes!("../../assets/icons/shield-check.svg")),
        "shield-alert" => tinted(include_bytes!("../../assets/icons/shield-alert.svg")),
        "shield-x" => tinted(include_bytes!("../../assets/icons/shield-x.svg")),
        "hand" => tinted(include_bytes!("../../assets/icons/hand.svg")),
        "eye" => tinted(include_bytes!("../../assets/icons/eye.svg")),
        "eye-off" => tinted(include_bytes!("../../assets/icons/eye-off.svg")),
        "paperclip" => tinted(include_bytes!("../../assets/icons/paperclip.svg")),
        "target" => tinted(include_bytes!("../../assets/icons/target.svg")),
        "star-off" => tinted(include_bytes!("../../assets/icons/star-off.svg")),
        "square-terminal" => tinted(include_bytes!("../../assets/icons/square-terminal.svg")),
        "pause" => tinted(include_bytes!("../../assets/icons/pause.svg")),
        "globe" => tinted(include_bytes!("../../assets/icons/globe.svg")),
        "waypoints" => tinted(include_bytes!("../../assets/icons/waypoints.svg")),
        "pin" => tinted(include_bytes!("../../assets/icons/pin.svg")),
        "pin-off" => tinted(include_bytes!("../../assets/icons/pin-off.svg")),
        "server" => tinted(include_bytes!("../../assets/icons/server.svg")),
        "slash" => tinted(include_bytes!("../../assets/icons/slash.svg")),
        "at-sign" => tinted(include_bytes!("../../assets/icons/at-sign.svg")),
        _ => tinted(include_bytes!("../../assets/icons/circle.svg")),
    }
}

/// The shadow brand mark as a loadable smudge source at `size` logical
/// pixels on its longest side.
///
/// The SVG renderer keeps the mark's own colors; no tint is applied. The
/// welcome pane asks for a larger raster than the sidebar's [`MARK_SIZE`].
#[must_use]
pub fn mark_image_at(size: f32) -> ImageSource {
    smudge::image::load_svg_bytes(MARK_SHADOW_BYTES.to_vec(), size)
}

/// The shadow brand mark as a loadable smudge source.
///
/// The SVG renderer keeps the mark's own colors; no tint is applied.
#[must_use]
pub fn mark_image() -> ImageSource {
    mark_image_at(MARK_SIZE)
}

/// One Lucide icon as a loadable smudge source.
///
/// Call inside a view builder or handler: the load needs a live app owner.
/// The strokes render white, so tint the returned source with a theme token.
#[must_use]
pub fn icon_image(name: &str) -> ImageSource {
    smudge::image::load_svg_bytes(icon_bytes(name), ICON_RASTER_PX)
}

/// The nekomata with a circling lantern, sized to the given logical width.
///
/// Mount only while busy. Smudge plays the embedded APNG on the app's clock,
/// cancels its timer when unmounted, and shows the still under reduced motion.
/// `scripts/working_mark.py` derives the orbit from the shadow SVG.
#[must_use]
pub fn working_mark(size: f32) -> Element<ImageView> {
    image(load_image_bytes(
        include_bytes!("../../assets/brand/kage-mark-working.png").as_slice(),
    ))
    .width(px(size))
    .height(px(size * 84.0 / 88.0))
    .shrink(0.0)
}
