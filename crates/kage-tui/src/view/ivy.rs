//! Inline completion band rendering.

use super::*;

use super::frame::Panel;
use crate::overlay::{IvyPanel, OverlayCtx};

/// Paint the inline completion band into its reserved rows.
pub(crate) fn render_band(frame: &mut Frame, band: Panel, panel: &mut IvyPanel) {
    let viewport = frame.area();
    let theme = crate::theme::current();
    let ctx = OverlayCtx {
        theme: &theme,
        viewport,
    };
    crate::overlay::widget::paint_in(frame.buffer_mut(), panel, band, &ctx);
}
