use kage_core::config::composition::Origin;
use kage_core::options::{OPTIONS, OptionEdit, OptionValue};
use kage_plugin::typed_input::settings::managed::writer::{Inspection, WriteError};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::{App, RunRequest};
use crate::overlay::{OverlayAction, OverlayWidget};

impl App {
    /// Open the staged dialog with the user values from this inspection.
    /// Keep this inspection until the dialog closes. Use the host listing
    /// from the same typed input selection. Failed captures are diagnostic
    /// entries only and cannot be selected for a new save.
    ///
    /// # Errors
    ///
    /// Refuses a stale or invalid user snapshot before opening the dialog.
    pub fn open_managed_settings(
        &mut self,
        inspection: &Inspection<'_>,
        listing: &crate::theme::TypedThemeListing,
    ) -> Result<(), WriteError> {
        let store = inspection.user_options()?;
        let mut themes: Vec<_> = crate::theme::Theme::bundled_names()
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        themes.extend(
            listing
                .rpc
                .themes
                .iter()
                .filter(|theme| {
                    !crate::theme::Theme::bundled_names().contains(&theme.name.as_str())
                })
                .map(|theme| theme.name.clone()),
        );
        self.invalidate_draft_bindings();
        self.settings_overlay = Some(crate::overlay::SettingsOverlay::new(&store, themes));
        Ok(())
    }

    /// Drive a staged settings dialog against the inspection taken at open.
    /// The native host must route the whole dialog through this entry point,
    /// including cancellation. Edits remain in the overlay until publication.
    /// Failed saves leave the dialog open and live values untouched.
    pub fn dispatch_managed_settings_key(&mut self, key: KeyEvent, inspection: &Inspection<'_>) {
        let Some(overlay) = self.settings_overlay.as_mut() else {
            return;
        };
        if key.kind == KeyEventKind::Press
            && overlay.invalid_draft()
            && (matches!(
                key.code,
                KeyCode::Enter
                    | KeyCode::Char(' ')
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Left
                    | KeyCode::Right
            ) || key.code == KeyCode::Char('s')
                && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            self.push_error("settings: correct the invalid number before saving");
            return;
        }
        match overlay.handle_key(key) {
            OverlayAction::Stay | OverlayAction::PropagateKey => {}
            OverlayAction::Close => self.settings_overlay = None,
            OverlayAction::Resolve(value) => {
                if let Err(error) = self.apply_managed_settings(&value, inspection) {
                    self.push_error(format!("settings: save failed: {error}"));
                } else {
                    self.settings_overlay = None;
                }
            }
        }
    }

    fn apply_managed_settings(
        &mut self,
        value: &serde_json::Value,
        inspection: &Inspection<'_>,
    ) -> Result<(), WriteError> {
        let fields = value
            .as_object()
            .filter(|entries| entries.len() <= OPTIONS.len())
            .ok_or(WriteError::Scope)?;
        let edits = fields
            .iter()
            .map(|(name, value)| OptionEdit::parse(name, value).map_err(|_| WriteError::Scope))
            .collect::<Result<Vec<_>, _>>()?;
        if edits.is_empty() {
            self.notify("settings: nothing changed");
            return Ok(());
        }
        let origins = inspection.save_options(&edits)?;
        let mut shadowed = Vec::new();
        let mut reload_theme = false;
        for (edit, origin) in edits.iter().zip(origins) {
            let (def, value) = edit.parts();
            if origin != Origin::Managed {
                shadowed.push(def.name);
                continue;
            }
            if self.native_shell() && def.name == "theme" {
                if let OptionValue::Str(name) = value {
                    self.apply_checked_theme(name);
                }
                continue;
            }
            if self.native_shell() && matches!(def.name, "theme_dark" | "theme_light") {
                reload_theme = true;
                continue;
            }
            if def.live || def.name == "thinking_level" {
                self.update_option(def.name, value.clone());
            }
            if def.name == "thinking_level"
                && let OptionValue::Str(level) = value
                && !level.is_empty()
                && self
                    .send_request(RunRequest::SetThinkingLevel(level.clone()))
                    .is_err()
            {
                self.push_error(
                    "settings: saved but could not send the thinking level to this session",
                );
            }
        }
        if reload_theme {
            self.notify("Reload the checked settings to apply the saved theme.");
        }
        if shadowed.is_empty() {
            self.notify("settings saved");
        } else {
            self.notify(format!(
                "settings saved, overridden by project or environment: {}",
                shadowed.join(", ")
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
