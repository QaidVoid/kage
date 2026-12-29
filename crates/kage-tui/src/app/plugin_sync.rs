//! Plugin output, requests and dialogs the App picks up between
//! frames.

use super::*;

impl App {
    /// Recompile the palette when the highlight table changed since the
    /// last compile. Returns whether it did.
    pub(crate) fn refresh_highlights(&mut self) -> bool {
        let Some(shared) = self.highlights.as_ref() else {
            return false;
        };
        let hl = {
            let hl = lock(shared);
            if hl.generation() == self.highlights_generation {
                return false;
            }
            hl.clone()
        };
        self.highlights_generation = hl.generation();
        crate::theme::set_current(crate::theme::Theme::from_groups(&hl));
        let buffers = std::iter::once(&self.root_buffer).chain(self.agent_buffers.values());
        for buffer in buffers {
            lock(buffer).invalidate_all_heights();
        }
        true
    }

    /// Drain one pending blocking [`PluginDialog`] and open its
    /// overlay. Skipped while any modal (an approval, the inline
    /// band's action menu, an earlier plugin dialog, ...) or the
    /// context menu is up: the worker stays parked and the request is
    /// taken on a later tick once the screen is free (the bridge is
    /// single-slot, so at most one is queued). An empty item list
    /// resolves immediately to "cancelled" rather than opening a dead
    /// picker.
    pub(crate) fn drain_plugin_dialog(&mut self) -> bool {
        if self.modal_open() || self.context_menu.is_some() {
            return false;
        }
        let Some(rx) = self.dialog_rx.as_ref() else {
            return false;
        };
        let Ok(dialog) = rx.try_recv() else {
            return false;
        };
        match dialog {
            PluginDialog::Select {
                title,
                items,
                reply,
            } => {
                if items.is_empty() {
                    let _ = reply.send(None);
                    return false;
                }
                let picks = items
                    .iter()
                    .enumerate()
                    .map(|(idx, item)| PickItem {
                        value: idx.to_string(),
                        label: item.label.clone(),
                        badge: None,
                        group: None,
                        right: None,
                    })
                    .collect();
                self.close_ivy();
                self.plugin_overlay =
                    Some(Box::new(crate::overlay::OverlayPicker::new(title, picks)));
                self.active_dialog = Some(PluginDialogState::Select { reply, items });
            }
            PluginDialog::Confirm {
                title,
                message,
                reply,
            } => {
                self.close_ivy();
                self.plugin_overlay = Some(Box::new(crate::overlay::ConfirmOverlay::new(
                    title, message,
                )));
                self.active_dialog = Some(PluginDialogState::Confirm { reply });
            }
            PluginDialog::Input {
                title,
                placeholder,
                reply,
            } => {
                let mut overlay = crate::overlay::InputOverlay::new(title);
                if let Some(hint) = placeholder {
                    overlay = overlay.with_placeholder(hint);
                }
                self.close_ivy();
                self.plugin_overlay = Some(Box::new(overlay));
                self.active_dialog = Some(PluginDialogState::Input { reply });
            }
            PluginDialog::Editor {
                title,
                prefill,
                reply,
            } => {
                let mut overlay = crate::overlay::EditorOverlay::new(title);
                if let Some(text) = prefill {
                    overlay = overlay.with_prefill(text);
                }
                self.close_ivy();
                self.plugin_overlay = Some(Box::new(overlay));
                self.active_dialog = Some(PluginDialogState::Editor { reply });
            }
        }
        true
    }
}
