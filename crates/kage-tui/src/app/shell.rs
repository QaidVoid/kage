//! Inactive native shell assembled from checked settings and retained data.
//! No package runs while building a frame. Shortcut resolution records
//! extension identity without invoking the command or forwarding a line.

mod commands;
mod reload;

pub(super) use commands::Commands;
pub use reload::{SelectedTheme, StagedReload};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use kage_core::config::composition::Origin;
use kage_core::highlight::Highlights;
use kage_core::keymap::{Key, KeyCode, Keymap, Lookup, Mapping, Mode, Mods, Rhs, parse_keys};
use kage_core::options::OptionStore;
use kage_plugin::typed_input::extension::Prepared;
use kage_plugin::typed_input::settings::Settings;
use kage_plugin::{SharedOptions, SlotSpecs};

use super::{App, RunRequest, Sender, SharedBuffer, SlotSource};
use crate::theme::{ThemeGroups, resolve_typed};

pub(super) const USER: &str = "kage.config.stav";
const PROJECT: &str = ".kage/kage.config.stav";

/// Host-approved default shortcuts for one checked package. Only local
/// commands in this program can be named. Supplying the package without
/// defaults keeps it available for explicit user bindings.
pub struct PackageKeys<'a> {
    /// Program with the exact reviewed grants.
    pub program: &'a Prepared,
    /// Key notation and local command name, from trusted host declarations.
    pub defaults: &'a [(&'a str, &'a str)],
}

/// A compact diagnostic for a skipped mapping or package. Never includes
/// source text or a command line.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Issue {
    /// Duplicate, disabled or excessive package input.
    Package,
    /// Unknown, missing or out-of-scope command.
    Command,
    /// Invalid or protected shortcut.
    Key,
    /// A lower-priority suggestion would hide or delay another binding.
    Conflict,
}

/// Native shell state before attachment to a new TUI.
pub struct Shell {
    keys: Keymap,
    options: SharedOptions,
    highlights: Highlights,
    slots: SlotSpecs,
    issues: Vec<Issue>,
}

impl Shell {
    /// Stage defaults, typed theme and scoped shortcuts in one pass. The
    /// host selects one of eight tips by index and supplies captured theme
    /// groups for non-bundled names. No callbacks are retained.
    ///
    /// User bindings replace an exact default in all modes. The checked
    /// IDs `native.unbind` and `native.nop` respectively restore grammar
    /// handling and consume the keys. Other native IDs name an action
    /// without arguments, except `native.scroll` which scrolls one line.
    /// A project may suggest only that scroll. Package suggestions name
    /// only their own commands. Suggestions use otherwise free keys in
    /// project then lexicographic package order. Suggestions must use a
    /// single function key so a sequence mismatch cannot replay a disabled
    /// key into the editor. Explicit user bindings retain full sequences.
    /// At most four packages can supply 64 suggestions each, with 512
    /// bytes each for key notation and name. Invalid suggestions leave
    /// earlier mappings intact and are counted in [`Self::issues`].
    /// A sequence containing Ctrl+Q, Ctrl+C or Ctrl+G also needs an
    /// explicit user binding for that individual chord.
    ///
    /// # Errors
    ///
    /// Rejects invalid options or a failed terminal palette projection.
    pub fn build(
        settings: &Settings,
        packages: &[PackageKeys<'_>],
        tip: usize,
        load_theme: impl FnOnce(&str) -> Result<ThemeGroups, String>,
    ) -> Result<Self, String> {
        let config = &settings.resolved.config;
        let (store, errors) = OptionStore::from_config(config);
        if !errors.is_empty() {
            return Err("invalid shell options".into());
        }
        let options = Arc::new(Mutex::new(store));
        let theme = &config.ui.theme;
        let base = resolve_typed(theme, Some(&options), load_theme)?;
        let mut highlights = Highlights::new();
        highlights.set_base(theme.clone(), base.transparent, base.groups);
        highlights
            .check_links()
            .map_err(|_| "invalid theme links")?;
        let mut shell = Self {
            keys: kage_plugin::keymap::default_keymap(),
            options,
            highlights,
            slots: kage_plugin::slots::default_specs(tip),
            issues: Vec::new(),
        };
        shell.customize(settings, packages);
        Ok(shell)
    }

    /// The complete native keymap, including inert extension identities.
    #[must_use]
    pub fn keys(&self) -> &Keymap {
        &self.keys
    }

    /// Stable diagnostics in category order, one per skipped input.
    #[must_use]
    pub fn issues(&self) -> &[Issue] {
        &self.issues
    }

    fn customize(&mut self, settings: &Settings, packages: &[PackageKeys<'_>]) {
        let mut admitted = BTreeMap::new();
        let config = &settings.resolved.config;
        if packages.len() > 4 {
            self.issues.push(Issue::Package);
        } else {
            for package in packages {
                let name = &package.program.registration().owner;
                if !config.plugins.loads(name)
                    || packages
                        .iter()
                        .filter(|other| {
                            other
                                .program
                                .registration()
                                .owner
                                .eq_ignore_ascii_case(name)
                        })
                        .count()
                        != 1
                {
                    self.issues.push(Issue::Package);
                    continue;
                }
                admitted.insert(name.as_str(), package);
            }
        }

        let mut reserved = Vec::new();
        let user = settings.bindings.user.iter().flatten();
        for (keys, binding) in user
            .clone()
            .filter(|(keys, _)| keys.len() == 1)
            .chain(user.filter(|(keys, _)| keys.len() != 1))
        {
            reserved.push(keys.as_slice());
            if binding.origin != Origin::User
                || keys.is_empty()
                || (keys.len() > 1 && keys.iter().any(|key| self.unclaimed_hatch(*key)))
            {
                self.issues.push(Issue::Key);
                continue;
            }
            let id = &binding.command;
            let target = match id.as_str() {
                "native.unbind" => None,
                "native.nop" => Some(Rhs::Nop),
                _ => {
                    let Some(rhs) = target(id, &admitted) else {
                        self.issues.push(Issue::Command);
                        continue;
                    };
                    Some(rhs)
                }
            };
            for mode in Mode::ALL {
                let _ = self.keys.del(mode, keys);
            }
            if let Some(rhs) = target {
                self.map(keys, rhs, USER);
            }
        }
        for (keys, binding) in settings.bindings.project.iter().flatten() {
            if binding.origin != Origin::Project || binding.command != "native.scroll" {
                self.issues.push(Issue::Command);
                continue;
            }
            self.suggest(keys, scroll(), PROJECT, &reserved);
        }
        for (owner, package) in &admitted {
            if package.defaults.len() > 64 {
                self.issues.push(Issue::Package);
                continue;
            }
            let mut entries = package.defaults.to_vec();
            entries.retain(|(lhs, name)| {
                if lhs.len() > 512 || name.len() > 512 {
                    self.issues.push(Issue::Key);
                    false
                } else {
                    true
                }
            });
            entries.sort_unstable();
            for (lhs, name) in entries {
                let Ok(keys) = parse_keys(lhs, &config.keybindings.leader) else {
                    self.issues.push(Issue::Key);
                    continue;
                };
                let Some(rhs) = target(&format!("{owner}.{name}"), &admitted) else {
                    self.issues.push(Issue::Command);
                    continue;
                };
                self.suggest(&keys, rhs, &format!("package:{owner}"), &reserved);
            }
        }
        self.issues.sort_unstable();
    }

    fn unclaimed_hatch(&self, key: Key) -> bool {
        key.mods().contains(Mods::CTRL)
            && matches!(key.code(), KeyCode::Char('q' | 'c' | 'g'))
            && !matches!(self.keys.lookup(&[Mode::Global], &[key]),
                Lookup::Exact(mapping) | Lookup::Prefix {exact:Some(mapping)} if mapping.owner == USER)
    }

    fn suggest(&mut self, keys: &[Key], rhs: Rhs, owner: &str, reserved: &[&[Key]]) {
        if !matches!(keys, [key] if matches!(key.code(), KeyCode::F(_))) {
            self.issues.push(Issue::Key);
            return;
        }
        let collides = |other: &[Key]| keys.starts_with(other) || other.starts_with(keys);
        if reserved.iter().any(|other| collides(other))
            || self.keys.entries().iter().any(|entry| collides(entry.lhs))
        {
            self.issues.push(Issue::Conflict);
            return;
        }
        self.map(keys, rhs, owner);
    }

    fn map(&mut self, keys: &[Key], rhs: Rhs, owner: &str) {
        self.keys.set(
            Mode::Global,
            keys.to_vec(),
            Mapping {
                rhs,
                desc: None,
                group: None,
                owner: owner.into(),
            },
        );
    }
}

fn scroll() -> Rhs {
    Rhs::Action {
        name: "Scroll",
        arg: Some(1),
    }
}

fn target(id: &str, packages: &BTreeMap<&str, &PackageKeys<'_>>) -> Option<Rhs> {
    let (owner, command) = id.split_once('.')?;
    if owner == "native" {
        return if command == "scroll" {
            Some(scroll())
        } else {
            Rhs::action(command, None).ok()
        };
    }
    let registration = packages.get(owner)?.program.registration();
    registration
        .commands
        .contains_key(command)
        .then(|| Rhs::Extension {
            id: id.into(),
            revision: registration.revision,
        })
}

impl App {
    /// Mount a native shell on a fresh screen without loading a plugin
    /// runtime. Only built-in actions execute. Checked command IDs require
    /// a separate host invocation path and remain unavailable here.
    /// The host must open and drive managed settings with its inspection.
    /// The legacy settings dialog and runtime slots are unavailable.
    #[must_use]
    pub fn from_shell(
        buffer: SharedBuffer,
        requests: Sender<RunRequest>,
        shell: Shell,
        ui: kage_plugin::SharedUiState,
    ) -> Self {
        let mut app = Self::new(buffer, requests);
        app.set_options(shell.options, None);
        app.set_highlights(Arc::new(Mutex::new(shell.highlights)));
        app.set_keymap(Arc::new(Mutex::new(shell.keys)));
        app.slots = Some(SlotSource::Retained {
            specs: Box::new(shell.slots),
            ui,
        });
        app
    }
}

#[cfg(test)]
mod tests;
