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

    /// Validate and set option `name` with source `runtime`.
    pub(crate) fn set(&self, name: &str, value: OptionValue) -> Result<(), PluginError> {
        let value = self.check(name, value)?;
        let base = self
            .theme_switch(name, &value)
            .map_err(PluginError::Theme)?;
        let change = lock(&self.store).set(name, value, OptionSource::Runtime)?;
        let switch = match (base, &change.new) {
            (Some(base), OptionValue::Str(theme)) => Some((theme.as_str(), base)),
            _ => self.default_switch(&change).map(|base| ("default", base)),
        };
        if let Some((theme, base)) = switch {
            highlight::set_base(&self.highlights, theme, base);
        }
        Ok(())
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

/// Typed option access for the checked host surfaces: the same
/// validation, sources and refusal texts the host's own sets use. A set validates the value, records its source and returns
/// the change for the host to fire `option_set` with; firing stays the
/// caller's job, because handlers belong to the surface that carries
/// them. This is reachable from the typed check pipeline and the
/// rehearsal entry points only.
#[derive(Clone)]
pub struct TypedOptions {
    store: SharedOptions,
    themes: Option<SharedThemeResolver>,
}

impl TypedOptions {
    /// Read and write `store`, checking theme picks against `themes`.
    #[must_use]
    pub fn new(store: SharedOptions, themes: Option<SharedThemeResolver>) -> Self {
        Self { store, themes }
    }

    /// The current value of option `name` and the source it came
    /// from, or the refusal naming what is valid.
    ///
    /// # Errors
    ///
    /// Refuses an unknown option name.
    pub fn get(&self, name: &str) -> Result<(OptionValue, OptionSource), OptionError> {
        let def = options::lookup(name)?;
        let store = lock(&self.store);
        let value = store
            .get(def.name)
            .cloned()
            .unwrap_or_else(|| def.default_value());
        let source = store.source(def.name).unwrap_or(OptionSource::Default);
        Ok((value, source))
    }

    /// Validate `value` for option `name` without setting it.
    ///
    /// # Errors
    ///
    /// Refuses an unknown name, a value of the wrong kind and a theme
    /// pick outside the resolver's names, naming what is valid.
    fn check(&self, name: &str, value: OptionValue) -> Result<OptionValue, OptionError> {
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

    /// Validate and set option `name`, recording the typed source.
    ///
    /// # Errors
    ///
    /// Returns the same refusals as `check`.
    pub fn set(&self, name: &str, value: OptionValue) -> Result<OptionChange, OptionError> {
        let value = self.check(name, value)?;
        lock(&self.store).set(name, value, OptionSource::Typed)
    }
}
