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
        "a-large-small" => tinted(include_bytes!("../../assets/icons/a-large-small.svg")),
        "archive" => tinted(include_bytes!("../../assets/icons/archive.svg")),
        "arrow-down" => tinted(include_bytes!("../../assets/icons/arrow-down.svg")),
        "arrow-left" => tinted(include_bytes!("../../assets/icons/arrow-left.svg")),
        "arrow-right" => tinted(include_bytes!("../../assets/icons/arrow-right.svg")),
        "arrow-up" => tinted(include_bytes!("../../assets/icons/arrow-up.svg")),
        "asterisk" => tinted(include_bytes!("../../assets/icons/asterisk.svg")),
        "at-sign" => tinted(include_bytes!("../../assets/icons/at-sign.svg")),
        "ban" => tinted(include_bytes!("../../assets/icons/ban.svg")),
        "battery" => tinted(include_bytes!("../../assets/icons/battery.svg")),
        "battery-charging" => tinted(include_bytes!("../../assets/icons/battery-charging.svg")),
        "battery-full" => tinted(include_bytes!("../../assets/icons/battery-full.svg")),
        "battery-low" => tinted(include_bytes!("../../assets/icons/battery-low.svg")),
        "battery-medium" => tinted(include_bytes!("../../assets/icons/battery-medium.svg")),
        "battery-warning" => tinted(include_bytes!("../../assets/icons/battery-warning.svg")),
        "bell" => tinted(include_bytes!("../../assets/icons/bell.svg")),
        "book-open" => tinted(include_bytes!("../../assets/icons/book-open.svg")),
        "bot" => tinted(include_bytes!("../../assets/icons/bot.svg")),
        "building-2" => tinted(include_bytes!("../../assets/icons/building-2.svg")),
        "calendar" => tinted(include_bytes!("../../assets/icons/calendar.svg")),
        "case-sensitive" => tinted(include_bytes!("../../assets/icons/case-sensitive.svg")),
        "chart-pie" => tinted(include_bytes!("../../assets/icons/chart-pie.svg")),
        "check" => tinted(include_bytes!("../../assets/icons/check.svg")),
        "chevron-down" => tinted(include_bytes!("../../assets/icons/chevron-down.svg")),
        "chevron-left" => tinted(include_bytes!("../../assets/icons/chevron-left.svg")),
        "chevron-right" => tinted(include_bytes!("../../assets/icons/chevron-right.svg")),
        "chevron-up" => tinted(include_bytes!("../../assets/icons/chevron-up.svg")),
        "chevrons-up-down" => tinted(include_bytes!("../../assets/icons/chevrons-up-down.svg")),
        "circle" | "help" => tinted(include_bytes!("../../assets/icons/circle.svg")),
        "circle-alert" => tinted(include_bytes!("../../assets/icons/circle-alert.svg")),
        "circle-check" => tinted(include_bytes!("../../assets/icons/circle-check.svg")),
        "circle-pause" => tinted(include_bytes!("../../assets/icons/circle-pause.svg")),
        "circle-slash" => tinted(include_bytes!("../../assets/icons/circle-slash.svg")),
        "circle-user" => tinted(include_bytes!("../../assets/icons/circle-user.svg")),
        "circle-x" => tinted(include_bytes!("../../assets/icons/circle-x.svg")),
        "close" => tinted(include_bytes!("../../assets/icons/close.svg")),
        "command" => tinted(include_bytes!("../../assets/icons/command.svg")),
        "copy" => tinted(include_bytes!("../../assets/icons/copy.svg")),
        "corner-down-left" => tinted(include_bytes!("../../assets/icons/corner-down-left.svg")),
        "corner-down-right" => tinted(include_bytes!("../../assets/icons/corner-down-right.svg")),
        "cpu" => tinted(include_bytes!("../../assets/icons/cpu.svg")),
        "dash" => tinted(include_bytes!("../../assets/icons/dash.svg")),
        "delete" => tinted(include_bytes!("../../assets/icons/delete.svg")),
        "download" => tinted(include_bytes!("../../assets/icons/download.svg")),
        "ellipsis" => tinted(include_bytes!("../../assets/icons/ellipsis.svg")),
        "ellipsis-vertical" => tinted(include_bytes!("../../assets/icons/ellipsis-vertical.svg")),
        "external-link" => tinted(include_bytes!("../../assets/icons/external-link.svg")),
        "eye" => tinted(include_bytes!("../../assets/icons/eye.svg")),
        "eye-off" => tinted(include_bytes!("../../assets/icons/eye-off.svg")),
        "file" => tinted(include_bytes!("../../assets/icons/file.svg")),
        "file-diff" => tinted(include_bytes!("../../assets/icons/file-diff.svg")),
        "file-plus" => tinted(include_bytes!("../../assets/icons/file-plus.svg")),
        "file-text" => tinted(include_bytes!("../../assets/icons/file-text.svg")),
        "folder" => tinted(include_bytes!("../../assets/icons/folder.svg")),
        "folder-closed" => tinted(include_bytes!("../../assets/icons/folder-closed.svg")),
        "folder-lock" => tinted(include_bytes!("../../assets/icons/folder-lock.svg")),
        "folder-open" => tinted(include_bytes!("../../assets/icons/folder-open.svg")),
        "folder-up" => tinted(include_bytes!("../../assets/icons/folder-up.svg")),
        "frame" => tinted(include_bytes!("../../assets/icons/frame.svg")),
        "gallery-vertical-end" => tinted(include_bytes!(
            "../../assets/icons/gallery-vertical-end.svg"
        )),
        "git-branch" => tinted(include_bytes!("../../assets/icons/git-branch.svg")),
        "git-fork" => tinted(include_bytes!("../../assets/icons/git-fork.svg")),
        "github" => tinted(include_bytes!("../../assets/icons/github.svg")),
        "globe" => tinted(include_bytes!("../../assets/icons/globe.svg")),
        "hand" => tinted(include_bytes!("../../assets/icons/hand.svg")),
        "hard-drive" => tinted(include_bytes!("../../assets/icons/hard-drive.svg")),
        "heart" => tinted(include_bytes!("../../assets/icons/heart.svg")),
        "heart-off" => tinted(include_bytes!("../../assets/icons/heart-off.svg")),
        "house" => tinted(include_bytes!("../../assets/icons/house.svg")),
        "inbox" => tinted(include_bytes!("../../assets/icons/inbox.svg")),
        "info" => tinted(include_bytes!("../../assets/icons/info.svg")),
        "inspector" => tinted(include_bytes!("../../assets/icons/inspector.svg")),
        "layers" => tinted(include_bytes!("../../assets/icons/layers.svg")),
        "layout-dashboard" => tinted(include_bytes!("../../assets/icons/layout-dashboard.svg")),
        "lightbulb" => tinted(include_bytes!("../../assets/icons/lightbulb.svg")),
        "list" => tinted(include_bytes!("../../assets/icons/list.svg")),
        "list-todo" => tinted(include_bytes!("../../assets/icons/list-todo.svg")),
        "list-tree" => tinted(include_bytes!("../../assets/icons/list-tree.svg")),
        "loader" => tinted(include_bytes!("../../assets/icons/loader.svg")),
        "loader-circle" => tinted(include_bytes!("../../assets/icons/loader-circle.svg")),
        "map" => tinted(include_bytes!("../../assets/icons/map.svg")),
        "maximize" => tinted(include_bytes!("../../assets/icons/maximize.svg")),
        "memory-stick" => tinted(include_bytes!("../../assets/icons/memory-stick.svg")),
        "menu" => tinted(include_bytes!("../../assets/icons/menu.svg")),
        "message-square" => tinted(include_bytes!("../../assets/icons/message-square.svg")),
        "minimize" => tinted(include_bytes!("../../assets/icons/minimize.svg")),
        "minus" => tinted(include_bytes!("../../assets/icons/minus.svg")),
        "moon" => tinted(include_bytes!("../../assets/icons/moon.svg")),
        "network" => tinted(include_bytes!("../../assets/icons/network.svg")),
        "palette" => tinted(include_bytes!("../../assets/icons/palette.svg")),
        "panel-bottom" => tinted(include_bytes!("../../assets/icons/panel-bottom.svg")),
        "panel-bottom-open" => tinted(include_bytes!("../../assets/icons/panel-bottom-open.svg")),
        "panel-left" => tinted(include_bytes!("../../assets/icons/panel-left.svg")),
        "panel-left-close" => tinted(include_bytes!("../../assets/icons/panel-left-close.svg")),
        "panel-left-open" => tinted(include_bytes!("../../assets/icons/panel-left-open.svg")),
        "panel-right" => tinted(include_bytes!("../../assets/icons/panel-right.svg")),
        "panel-right-close" => tinted(include_bytes!("../../assets/icons/panel-right-close.svg")),
        "panel-right-open" => tinted(include_bytes!("../../assets/icons/panel-right-open.svg")),
        "paperclip" => tinted(include_bytes!("../../assets/icons/paperclip.svg")),
        "pause" => tinted(include_bytes!("../../assets/icons/pause.svg")),
        "pen-line" => tinted(include_bytes!("../../assets/icons/pen-line.svg")),
        "pencil" => tinted(include_bytes!("../../assets/icons/pencil.svg")),
        "pin" => tinted(include_bytes!("../../assets/icons/pin.svg")),
        "pin-off" => tinted(include_bytes!("../../assets/icons/pin-off.svg")),
        "play" => tinted(include_bytes!("../../assets/icons/play.svg")),
        "plus" => tinted(include_bytes!("../../assets/icons/plus.svg")),
        "redo" => tinted(include_bytes!("../../assets/icons/redo.svg")),
        "redo-2" => tinted(include_bytes!("../../assets/icons/redo-2.svg")),
        "refresh-cw" => tinted(include_bytes!("../../assets/icons/refresh-cw.svg")),
        "replace" => tinted(include_bytes!("../../assets/icons/replace.svg")),
        "resize-corner" => tinted(include_bytes!("../../assets/icons/resize-corner.svg")),
        "rotate-cw" => tinted(include_bytes!("../../assets/icons/rotate-cw.svg")),
        "search" => tinted(include_bytes!("../../assets/icons/search.svg")),
        "server" => tinted(include_bytes!("../../assets/icons/server.svg")),
        "settings" | "gear" => tinted(include_bytes!("../../assets/icons/settings.svg")),
        "settings-2" => tinted(include_bytes!("../../assets/icons/settings-2.svg")),
        "shield-alert" => tinted(include_bytes!("../../assets/icons/shield-alert.svg")),
        "shield-check" => tinted(include_bytes!("../../assets/icons/shield-check.svg")),
        "shield" => tinted(include_bytes!(
            "../../assets/icons/shield-question-mark.svg"
        )),
        "shield-x" => tinted(include_bytes!("../../assets/icons/shield-x.svg")),
        "slash" => tinted(include_bytes!("../../assets/icons/slash.svg")),
        "sort-ascending" => tinted(include_bytes!("../../assets/icons/sort-ascending.svg")),
        "sort-descending" => tinted(include_bytes!("../../assets/icons/sort-descending.svg")),
        "square" => tinted(include_bytes!("../../assets/icons/square.svg")),
        "square-pen" => tinted(include_bytes!("../../assets/icons/square-pen.svg")),
        "square-terminal" => tinted(include_bytes!("../../assets/icons/square-terminal.svg")),
        "star" => tinted(include_bytes!("../../assets/icons/star.svg")),
        "star-fill" => tinted(include_bytes!("../../assets/icons/star-fill.svg")),
        "star-off" => tinted(include_bytes!("../../assets/icons/star-off.svg")),
        "sun" => tinted(include_bytes!("../../assets/icons/sun.svg")),
        "target" => tinted(include_bytes!("../../assets/icons/target.svg")),
        "terminal" => tinted(include_bytes!("../../assets/icons/terminal.svg")),
        "thumbs-down" => tinted(include_bytes!("../../assets/icons/thumbs-down.svg")),
        "thumbs-up" => tinted(include_bytes!("../../assets/icons/thumbs-up.svg")),
        "trash" => tinted(include_bytes!("../../assets/icons/trash.svg")),
        "triangle-alert" => tinted(include_bytes!("../../assets/icons/triangle-alert.svg")),
        "undo" => tinted(include_bytes!("../../assets/icons/undo.svg")),
        "undo-2" => tinted(include_bytes!("../../assets/icons/undo-2.svg")),
        "user" => tinted(include_bytes!("../../assets/icons/user.svg")),
        "users" => tinted(include_bytes!("../../assets/icons/users.svg")),
        "waypoints" => tinted(include_bytes!("../../assets/icons/waypoints.svg")),
        "window-close" => tinted(include_bytes!("../../assets/icons/window-close.svg")),
        "window-maximize" => tinted(include_bytes!("../../assets/icons/window-maximize.svg")),
        "window-minimize" => tinted(include_bytes!("../../assets/icons/window-minimize.svg")),
        "window-restore" => tinted(include_bytes!("../../assets/icons/window-restore.svg")),
        "x" => tinted(include_bytes!("../../assets/icons/x.svg")),
        "zap" => tinted(include_bytes!("../../assets/icons/zap.svg")),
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
