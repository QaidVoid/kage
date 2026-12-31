//! `OverlayWidget` trait, render context, and action enum.
//!
//! Every overlay surface (model picker, settings
//! dialog, session tree, login, confirmation, single-line input,
//! multi-line editor, custom plugin overlay) is a type that
//! implements [`OverlayWidget`].
//!
//! The trait is deliberately `dyn`-compatible: no generic methods, no
//! `Self` in return positions, no associated types. That lets the App
//! hold a plugin dialog as a `Box<dyn OverlayWidget>`. The dispatch
//! layers in the App route keys to whichever modal is on top.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::KeyEvent;
use ratatui::layout::Rect;
use ratatui::style::Color;

use crate::theme::Theme;
use crate::view::frame::{PANEL_EDGES, PANEL_PAD, Panel};

/// Paint `overlay` in its frame at the bottom of `area`, as tall as its
/// content or as `area`. The last row of `area` is the upper edge of the
/// input box when the overlay is `joined` to it.
pub(crate) fn paint_modal(
    frame: &mut Frame,
    overlay: &mut dyn OverlayWidget,
    area: Rect,
    joined: bool,
) {
    let viewport = frame.area();
    let area = area.intersection(viewport);
    let height = overlay
        .content_rows(area.width.saturating_sub(2 * PANEL_PAD))
        .saturating_add(PANEL_EDGES)
        .min(area.height);
    let panel = Panel {
        area: Rect::new(area.x, area.bottom() - height, area.width, height),
        joined,
    };
    let theme = crate::theme::current();
    let ctx = OverlayCtx {
        theme: &theme,
        viewport,
    };
    paint_in(frame.buffer_mut(), overlay, panel, &ctx);
}

/// Paint `overlay` and its frame into `panel`. The content goes first,
/// because it settles what the upper edge says about it.
pub(crate) fn paint_in(
    buf: &mut Buffer,
    overlay: &mut dyn OverlayWidget,
    panel: Panel,
    ctx: &OverlayCtx<'_>,
) {
    if panel.is_too_small() {
        return;
    }
    panel.clear(buf);
    let inner = panel.inner();
    if !inner.is_empty() {
        overlay.render(inner, buf, ctx);
    }
    let color = overlay.color(ctx.theme);
    let title = panel.title(&overlay.title(), color);
    panel.paint_frame(buf, title, &overlay.aside(), color);
}

/// Read-only context handed to every [`OverlayWidget::render`] call.
///
/// Carries the theme and the size of the screen.
#[derive(Clone, Copy, Debug)]
pub struct OverlayCtx<'a> {
    /// Active theme for color and style lookups.
    pub theme: &'a Theme,
    /// The whole screen, for overlays that lay out by its size.
    pub viewport: Rect,
}

/// Outcome of one keystroke on an overlay.
///
/// `Resolve` carries a JSON payload because the plugin dialog
/// overlays round-trip results to plugin handlers; built-in overlays whose
/// result is a single string still serialize it as
/// `serde_json::Value::String`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayAction {
    /// Key consumed; overlay stays open.
    Stay,
    /// Close the overlay without resolving a value (Esc, Ctrl+C).
    Close,
    /// Close the overlay and resolve the carried value.
    Resolve(serde_json::Value),
    /// Overlay ignored the key; let the parent handle it.
    PropagateKey,
}

/// One overlay surface.
///
/// `dyn`-compatible so overlays stay swappable behind trait objects
/// without enum dispatch at the call sites.
///
/// Implementations own their own input state (cursor, selection,
/// search text) and paint only their content. The host paints the frame
/// around it, with [`Self::title`] and [`Self::aside`] on its upper edge,
/// then calls [`Self::handle_key`] for each key the overlay should see.
pub trait OverlayWidget: Send + Sync {
    /// The title on the upper edge.
    fn title(&self) -> String;

    /// Short facts on the right of the upper edge, such as a count, the
    /// most useful first. Those that do not fit are left out. Asked after
    /// [`Self::render`].
    fn aside(&self) -> Vec<String> {
        Vec::new()
    }

    /// The color of the frame and the title, for a dialog that has to
    /// stand out. By default the frame looks like the input box.
    fn color(&self, _theme: &Theme) -> Option<Color> {
        None
    }

    /// Rows the content wants at `width` columns. It gets fewer on a
    /// short screen.
    fn content_rows(&self, width: u16) -> u16;

    /// Paint the content into `area`, which is blank and never empty.
    ///
    /// `&mut self` (unlike [`crate::view::widget::BlockWidget::lines`])
    /// because interactive overlays persist layout state across
    /// frames (scroll offset, last viewport size, animation cursor).
    /// Blocks paint a content snapshot and have no such state.
    fn render(&mut self, area: Rect, buf: &mut Buffer, ctx: &OverlayCtx<'_>);

    /// Drive the overlay by one key event.
    fn handle_key(&mut self, key: KeyEvent) -> OverlayAction;

    /// Route a bracketed paste into the overlay. The default swallows
    /// the paste: a modal that does not accept text must not let it
    /// fall through to the host's hidden input underneath. Text-entry
    /// overlays override this to insert at their cursor.
    fn handle_paste(&mut self, _text: &str) {}

    /// What the footer says the keys do while the overlay has them.
    fn footer_hint(&self) -> &'static str {
        "enter to confirm \u{b7} esc to cancel"
    }
}

/// The part of a scrolled text below the screen, for [`OverlayWidget::aside`].
pub(crate) fn rows_below(scroll: usize, viewport_rows: u16, line_count: usize) -> Option<String> {
    let below = line_count.saturating_sub(scroll + usize::from(viewport_rows));
    (below > 0).then(|| format!("{below} more below"))
}

/// `overlay` in its frame at the bottom of an empty screen of `width` by
/// `height` cells, one string a row.
#[cfg(test)]
pub(crate) fn snapshot(overlay: &mut dyn OverlayWidget, width: u16, height: u16) -> Vec<String> {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| paint_modal(frame, overlay, frame.area(), false))
        .unwrap();
    let buf = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            let row: String = (0..width).map(|x| buf[(x, y)].symbol()).collect();
            row.trim_end().to_owned()
        })
        .collect()
}
