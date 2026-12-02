//! Inline completion band rendering.

use super::*;

use crate::overlay::{IvyPanel, OverlayCtx, OverlayWidget};

/// Paint the inline completion band into its reserved layout row.
pub(crate) fn render_band(frame: &mut Frame, area: Rect, panel: &mut IvyPanel) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let viewport = frame.area();
    let theme = crate::theme::current();
    let ctx = OverlayCtx {
        theme: &theme,
        viewport,
    };
    panel.render(area, frame.buffer_mut(), &ctx);
}
