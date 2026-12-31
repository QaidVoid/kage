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
        self.theme_preview = None;
        self.show_palette(crate::theme::Theme::from_groups(&hl));
        true
    }

    /// Keep the theme selected in the open theme list on screen, and the
    /// active one once the list is closed. A theme that does not load
    /// leaves the active one. Returns whether the palette changed.
    pub(crate) fn preview_selected_theme(&mut self) -> bool {
        let selected = self
            .ivy
            .as_ref()
            .filter(|panel| self.ivy_surface == Some(IvySurface::Theme) && panel.is_open())
            .and_then(|panel| panel.selected_candidate())
            .map(super::ivy::candidate_value);
        if selected == self.theme_preview {
            return false;
        }
        self.theme_preview = selected;
        let active = match lock(&self.options).get("theme") {
            Some(OptionValue::Str(name)) => name.clone(),
            _ => "default".to_owned(),
        };
        if let Some(name) = self.theme_preview.clone().filter(|name| *name != active) {
            match self.palette_of(&name) {
                Ok(palette) => {
                    self.show_palette(palette);
                    return true;
                }
                Err(error) => self.notify(error),
            }
        }
        let palette = match &self.highlights {
            Some(shared) => Ok(crate::theme::Theme::from_groups(&lock(shared))),
            None => self.palette_of(&active),
        };
        if let Ok(palette) = palette {
            self.show_palette(palette);
        }
        true
    }

    fn palette_of(&self, name: &str) -> Result<crate::theme::Theme, String> {
        use kage_plugin::ThemeResolver as _;
        let themes =
            crate::theme::Themes::new(self.theme_dirs.clone()).with_options(self.options.clone());
        let base = themes.groups(name)?;
        let mut table = kage_core::highlight::Highlights::new();
        table.set_base(name.to_owned(), base.transparent, base.groups);
        Ok(crate::theme::Theme::from_groups(&table))
    }

    fn show_palette(&self, palette: crate::theme::Theme) {
        crate::theme::set_current(palette);
        let buffers = std::iter::once(&self.root_buffer).chain(self.agent_buffers.values());
        for buffer in buffers {
            lock(buffer).invalidate_all_heights();
        }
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
