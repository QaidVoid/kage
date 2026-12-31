//! Brand marks and Lucide icons for the desktop shell.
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

/// The longest side icons are rasterized at, in logical pixels.
const ICON_RASTER_PX: f32 = 16.0;

/// The white the strokes are set to, so a tint multiplies to the theme color.
const TINT_BASE: &str = "#FFFFFF";

/// The brand mark: the whole nekomata, for 32 pixels and up.
pub const MARK_BYTES: &[u8] = include_bytes!("../../assets/brand/kage-mark.svg");

/// The head of the nekomata between its two flames, for smaller places.
pub const HEAD_BYTES: &[u8] = include_bytes!("../../assets/brand/kage-head.svg");

/// Gives the window the kage icon once its pixels decode, for the title
/// bar and the window switcher. The executable's embedded icon reaches
/// only the file manager and the taskbar on Windows. Call it under the
/// app, from the build.
#[cfg(not(target_arch = "wasm32"))]
pub fn install_window_icon() {
    let icon = load_image_bytes(crate::assets::WINDOW_ICON_PNG);
    let _ = smudge::prelude::RenderEffect::new(move || {
        if let Some(pixels) = icon.image() {
            smudge::core::window::set_icon(Some(pixels));
        }
    });
}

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
        "a-large-small" => "../../assets/icons/a-large-small.svg",
        "archive" => "../../assets/icons/archive.svg",
        "arrow-down" => "../../assets/icons/arrow-down.svg",
        "arrow-left" => "../../assets/icons/arrow-left.svg",
        "arrow-right" => "../../assets/icons/arrow-right.svg",
        "arrow-up" => "../../assets/icons/arrow-up.svg",
        "asterisk" => "../../assets/icons/asterisk.svg",
        "at-sign" => "../../assets/icons/at-sign.svg",
        "ban" => "../../assets/icons/ban.svg",
        "battery" => "../../assets/icons/battery.svg",
        "battery-charging" => "../../assets/icons/battery-charging.svg",
        "battery-full" => "../../assets/icons/battery-full.svg",
        "battery-low" => "../../assets/icons/battery-low.svg",
        "battery-medium" => "../../assets/icons/battery-medium.svg",
        "battery-warning" => "../../assets/icons/battery-warning.svg",
        "bell" => "../../assets/icons/bell.svg",
        "book-open" => "../../assets/icons/book-open.svg",
        "bot" => "../../assets/icons/bot.svg",
        "building-2" => "../../assets/icons/building-2.svg",
        "calendar" => "../../assets/icons/calendar.svg",
        "case-sensitive" => "../../assets/icons/case-sensitive.svg",
        "chart-pie" => "../../assets/icons/chart-pie.svg",
        "check" => "../../assets/icons/check.svg",
        "chevron-down" => "../../assets/icons/chevron-down.svg",
        "chevron-left" => "../../assets/icons/chevron-left.svg",
        "chevron-right" => "../../assets/icons/chevron-right.svg",
        "chevron-up" => "../../assets/icons/chevron-up.svg",
        "chevrons-up-down" => "../../assets/icons/chevrons-up-down.svg",
        "circle" | "help" => "../../assets/icons/circle.svg",
        "circle-alert" => "../../assets/icons/circle-alert.svg",
        "circle-check" => "../../assets/icons/circle-check.svg",
        "circle-pause" => "../../assets/icons/circle-pause.svg",
        "circle-slash" => "../../assets/icons/circle-slash.svg",
        "circle-user" => "../../assets/icons/circle-user.svg",
        "circle-x" => "../../assets/icons/circle-x.svg",
        "close" => "../../assets/icons/close.svg",
        "command" => "../../assets/icons/command.svg",
        "copy" => "../../assets/icons/copy.svg",
        "corner-down-left" => "../../assets/icons/corner-down-left.svg",
        "corner-down-right" => "../../assets/icons/corner-down-right.svg",
        "cpu" => "../../assets/icons/cpu.svg",
        "dash" => "../../assets/icons/dash.svg",
        "delete" => "../../assets/icons/delete.svg",
        "download" => "../../assets/icons/download.svg",
        "ellipsis" => "../../assets/icons/ellipsis.svg",
        "ellipsis-vertical" => "../../assets/icons/ellipsis-vertical.svg",
        "external-link" => "../../assets/icons/external-link.svg",
        "eye" => "../../assets/icons/eye.svg",
        "eye-off" => "../../assets/icons/eye-off.svg",
        "file" => "../../assets/icons/file.svg",
        "file-diff" => "../../assets/icons/file-diff.svg",
        "file-plus" => "../../assets/icons/file-plus.svg",
        "file-text" => "../../assets/icons/file-text.svg",
        "folder" => "../../assets/icons/folder.svg",
        "folder-closed" => "../../assets/icons/folder-closed.svg",
        "folder-lock" => "../../assets/icons/folder-lock.svg",
        "folder-open" => "../../assets/icons/folder-open.svg",
        "folder-up" => "../../assets/icons/folder-up.svg",
        "frame" => "../../assets/icons/frame.svg",
        "gallery-vertical-end" => "../../assets/icons/gallery-vertical-end.svg",
        "git-branch" => "../../assets/icons/git-branch.svg",
        "git-fork" => "../../assets/icons/git-fork.svg",
        "github" => "../../assets/icons/github.svg",
        "globe" => "../../assets/icons/globe.svg",
        "hand" => "../../assets/icons/hand.svg",
        "hard-drive" => "../../assets/icons/hard-drive.svg",
        "heart" => "../../assets/icons/heart.svg",
        "heart-off" => "../../assets/icons/heart-off.svg",
        "house" => "../../assets/icons/house.svg",
        "inbox" => "../../assets/icons/inbox.svg",
        "info" => "../../assets/icons/info.svg",
        "inspector" => "../../assets/icons/inspector.svg",
        "layers" => "../../assets/icons/layers.svg",
        "layout-dashboard" => "../../assets/icons/layout-dashboard.svg",
        "lightbulb" => "../../assets/icons/lightbulb.svg",
        "list" => "../../assets/icons/list.svg",
        "list-todo" => "../../assets/icons/list-todo.svg",
        "list-tree" => "../../assets/icons/list-tree.svg",
        "loader" => "../../assets/icons/loader.svg",
        "loader-circle" => "../../assets/icons/loader-circle.svg",
        "map" => "../../assets/icons/map.svg",
        "maximize" => "../../assets/icons/maximize.svg",
        "memory-stick" => "../../assets/icons/memory-stick.svg",
        "menu" => "../../assets/icons/menu.svg",
        "message-square" => "../../assets/icons/message-square.svg",
        "minimize" => "../../assets/icons/minimize.svg",
        "minus" => "../../assets/icons/minus.svg",
        "moon" => "../../assets/icons/moon.svg",
        "network" => "../../assets/icons/network.svg",
        "palette" => "../../assets/icons/palette.svg",
        "panel-bottom" => "../../assets/icons/panel-bottom.svg",
        "panel-bottom-open" => "../../assets/icons/panel-bottom-open.svg",
        "panel-left" => "../../assets/icons/panel-left.svg",
        "panel-left-close" => "../../assets/icons/panel-left-close.svg",
        "panel-left-open" => "../../assets/icons/panel-left-open.svg",
        "panel-right" => "../../assets/icons/panel-right.svg",
        "panel-right-close" => "../../assets/icons/panel-right-close.svg",
        "panel-right-open" => "../../assets/icons/panel-right-open.svg",
        "paperclip" => "../../assets/icons/paperclip.svg",
        "pause" => "../../assets/icons/pause.svg",
        "pen-line" => "../../assets/icons/pen-line.svg",
        "pencil" => "../../assets/icons/pencil.svg",
        "pin" => "../../assets/icons/pin.svg",
        "pin-off" => "../../assets/icons/pin-off.svg",
        "play" => "../../assets/icons/play.svg",
        "plus" => "../../assets/icons/plus.svg",
        "redo" => "../../assets/icons/redo.svg",
        "redo-2" => "../../assets/icons/redo-2.svg",
        "refresh-cw" => "../../assets/icons/refresh-cw.svg",
        "replace" => "../../assets/icons/replace.svg",
        "resize-corner" => "../../assets/icons/resize-corner.svg",
        "rotate-cw" => "../../assets/icons/rotate-cw.svg",
        "search" => "../../assets/icons/search.svg",
        "server" => "../../assets/icons/server.svg",
        "settings" | "gear" => "../../assets/icons/settings.svg",
        "settings-2" => "../../assets/icons/settings-2.svg",
        "shield-alert" => "../../assets/icons/shield-alert.svg",
        "shield-check" => "../../assets/icons/shield-check.svg",
        "shield" => "../../assets/icons/shield-question-mark.svg",
        "shield-x" => "../../assets/icons/shield-x.svg",
        "slash" => "../../assets/icons/slash.svg",
        "sort-ascending" => "../../assets/icons/sort-ascending.svg",
        "sort-descending" => "../../assets/icons/sort-descending.svg",
        "square" => "../../assets/icons/square.svg",
        "square-pen" => "../../assets/icons/square-pen.svg",
        "square-terminal" => "../../assets/icons/square-terminal.svg",
        "star" => "../../assets/icons/star.svg",
        "star-fill" => "../../assets/icons/star-fill.svg",
        "star-off" => "../../assets/icons/star-off.svg",
        "sun" => "../../assets/icons/sun.svg",
        "target" => "../../assets/icons/target.svg",
        "terminal" => "../../assets/icons/terminal.svg",
        "thumbs-down" => "../../assets/icons/thumbs-down.svg",
        "thumbs-up" => "../../assets/icons/thumbs-up.svg",
        "trash" => "../../assets/icons/trash.svg",
        "triangle-alert" => "../../assets/icons/triangle-alert.svg",
        "undo" => "../../assets/icons/undo.svg",
        "undo-2" => "../../assets/icons/undo-2.svg",
        "user" => "../../assets/icons/user.svg",
        "users" => "../../assets/icons/users.svg",
        "waypoints" => "../../assets/icons/waypoints.svg",
        "window-close" => "../../assets/icons/window-close.svg",
        "window-maximize" => "../../assets/icons/window-maximize.svg",
        "window-minimize" => "../../assets/icons/window-minimize.svg",
        "window-restore" => "../../assets/icons/window-restore.svg",
        "x" => "../../assets/icons/x.svg",
        "zap" => "../../assets/icons/zap.svg",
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

/// The brand mark as a loadable smudge source at `size` logical pixels on
/// its longest side. The SVG renderer keeps the mark's own colors.
#[must_use]
pub fn mark_image_at(size: f32) -> ImageSource {
    smudge::image::load_svg_bytes(MARK_BYTES.to_vec(), size)
}

/// The head of the nekomata as a loadable smudge source at `size` logical
/// pixels on its longest side, for places under 32 pixels.
#[must_use]
pub fn head_image_at(size: f32) -> ImageSource {
    smudge::image::load_svg_bytes(HEAD_BYTES.to_vec(), size)
}

/// One Lucide icon as a loadable smudge source.
///
/// Call inside a view builder or handler: the load needs a live app owner.
/// The strokes render white, so tint the returned source with a theme token.
#[must_use]
pub fn icon_image(name: &str) -> ImageSource {
    smudge::image::load_svg_bytes(icon_bytes(name), ICON_RASTER_PX)
}

/// The head of the nekomata at work, sized to the given logical width. Its
/// eyes follow a line of text and its two flames flicker.
///
/// Mount only while busy. Smudge plays the embedded APNG on the app's clock,
/// cancels its timer when unmounted, and shows the still under reduced motion.
/// `scripts/brand_art.py` draws the frames along with the rest of the art.
#[must_use]
pub fn working_mark(size: f32) -> Element<ImageView> {
    image(load_image_bytes(
        include_bytes!("../../assets/brand/kage-mark-working.png").as_slice(),
    ))
    .width(px(size))
    .height(px(size * 84.0 / 88.0))
    .shrink(0.0)
}
