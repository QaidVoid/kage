//! Option access for the host and its packages.
//!
//! Options live in the store the host seeds from its config. A set
//! validates the value, and setting the theme replaces the base
//! highlight groups through the injected theme resolver.

use std::sync::{Arc, Mutex};

use kage_core::options::{self, OptionChange, OptionError, OptionSource, OptionStore, OptionValue};
use kage_core::sync::lock;

use crate::api::{LogLevel, SharedHostLog};
use crate::error::PluginError;
use crate::highlight::{self, SharedHighlights, SharedThemeResolver, ThemeBase};

/// Option store shared by the host and the runtime.
pub type SharedOptions = Arc<Mutex<OptionStore>>;

/// Options naming the theme `default` picks on a dark and on a light
/// background.
const DEFAULT_PICKS: [&str; 2] = ["theme_dark", "theme_light"];

/// The option store plus what a set needs besides it.
#[derive(Clone)]
pub(crate) struct Options {
    pub(crate) store: SharedOptions,
    pub(crate) themes: Option<SharedThemeResolver>,
    pub(crate) highlights: SharedHighlights,
    pub(crate) sink: SharedHostLog,
}

impl Options {
    /// Validate `value` for option `name` without setting it.
    pub(crate) fn check(&self, name: &str, value: OptionValue) -> Result<OptionValue, OptionError> {
        let def = options::lookup(name)?;
        let value = def.validate(value)?;
        if let (Some(themes), OptionValue::Str(theme)) = (&self.themes, &value)
            && (def.name == "theme" || DEFAULT_PICKS.contains(&def.name))
        {
            let names = themes.names();
            if !names.contains(theme) {
                let quoted: Vec<String> = names.iter().map(|n| format!("\"{n}\"")).collect();
                return Err(OptionError::Invalid {
                    name: def.name,
                    expected: format!("one of {}", quoted.join(", ")),
                });
            }
        }
        Ok(value)
    }

    /// Validate and set option `name`, and return the change unless the
    /// option already had that value.
    pub(crate) fn set(
        &self,
        name: &str,
        value: OptionValue,
        source: OptionSource,
    ) -> Result<Option<OptionChange>, PluginError> {
        let value = self.check(name, value)?;
        let base = self
            .theme_switch(name, &value)
            .map_err(PluginError::Theme)?;
        let change = lock(&self.store).set(name, value, source)?;
        let switch = match (base, &change.new) {
            (Some(base), OptionValue::Str(theme)) => Some((theme.as_str(), base)),
            _ => self.default_switch(&change).map(|base| ("default", base)),
        };
        if let Some((theme, base)) = switch {
            highlight::set_base(&self.highlights, theme, base);
        }
        Ok((change.old != change.new).then_some(change))
    }

    /// The base groups to switch to when setting `name` to `value`
    /// picks a theme other than the one the groups came from. A theme
    /// `default` picks must load as well, but switches nothing here.
    fn theme_switch(&self, name: &str, value: &OptionValue) -> Result<Option<ThemeBase>, String> {
        let (Some(themes), OptionValue::Str(theme)) = (&self.themes, value) else {
            return Ok(None);
        };
        if DEFAULT_PICKS.contains(&name) {
            return themes.groups(theme).map(|_| None);
        }
        if name != "theme" || lock(&self.highlights).theme() == theme {
            return Ok(None);
        }
        themes.groups(theme).map(Some)
    }

    /// The base groups of `default` after `change` gave it a different
    /// pick while the groups come from `default`.
    fn default_switch(&self, change: &OptionChange) -> Option<ThemeBase> {
        if !DEFAULT_PICKS.contains(&change.name)
            || change.old == change.new
            || lock(&self.highlights).theme() != "default"
        {
            return None;
        }
        self.themes.as_ref()?.groups("default").ok()
    }

    /// The current value of the `theme` option.
    pub(crate) fn theme(&self) -> String {
        lock(&self.store)
            .get("theme")
            .and_then(OptionValue::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    /// Load the base groups of the current theme. When that fails the
    /// error is logged and the `default` theme is loaded instead. A
    /// theme `default` picks that fails to load is logged too.
    pub(crate) fn load_theme(&self) {
        let Some(themes) = &self.themes else {
            return;
        };
        for name in DEFAULT_PICKS {
            let pick = {
                let store = lock(&self.store);
                if store.source(name) == Some(OptionSource::Default) {
                    continue;
                }
                store
                    .get(name)
                    .and_then(OptionValue::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            if let Err(err) = themes.groups(&pick) {
                lock(&self.sink).log(LogLevel::Error, &format!("{name}: {err}"));
            }
        }
        let theme = self.theme();
        let loaded = themes
            .groups(&theme)
            .map(|base| (theme, base))
            .or_else(|err| {
                lock(&self.sink).log(LogLevel::Error, &format!("theme: {err}"));
                themes
                    .groups("default")
                    .map(|base| ("default".to_owned(), base))
            });
        if let Ok((theme, base)) = loaded {
            highlight::set_base(&self.highlights, &theme, base);
        }
    }
}

/// The payload of the `option_set` event for `change`.
pub(crate) fn event(change: &OptionChange) -> serde_json::Value {
    serde_json::json!({
        "name": change.name,
        "old": options::option_to_json(&change.old),
        "new": options::option_to_json(&change.new),
        "source": change.source.as_str(),
    })
}
