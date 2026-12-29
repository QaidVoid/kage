//! The keymap of a runtime: the built-in keys, then the keys of the
//! packages, then the `[keybindings]` of `config.toml` over both.

use std::sync::{Arc, Mutex};

use kage_core::config::KeybindingsConfig;
use kage_core::keymap::{Keymap, Mapping, Mode, OWNER_DEFAULTS, OWNER_TOML, Rhs, parse_keys};

use crate::registry::defaults::EMBEDDED_DEFAULTS;
use crate::registry::{Client, Registry, RhsTarget};

/// Keymap table shared by the host and the runtime.
pub type SharedKeymap = Arc<Mutex<Keymap>>;

/// The built-in keys.
///
/// # Panics
///
/// Panics when a row of the built-in table names no action or holds
/// invalid notation, which the registry tests rule out.
#[must_use]
pub fn default_keymap() -> Keymap {
    let mut map = Keymap::new();
    for row in EMBEDDED_DEFAULTS {
        map.set(
            row.mode,
            parse_keys(row.lhs, "\\").expect("built-in key notation is valid"),
            Mapping {
                rhs: Rhs::action(row.action, row.count)
                    .expect("built-in keys name an action of the catalog"),
                desc: Some(row.desc.into()),
                group: Some(row.group.into()),
                owner: OWNER_DEFAULTS.into(),
            },
        );
    }
    map
}

/// Map the terminal keys packages declare in `registry`, and drop the
/// built-in keys they removed. Keys `config` maps stay the user's.
fn apply_packages(map: &mut Keymap, registry: &Registry, config: &KeybindingsConfig, leader: &str) {
    let removed: Vec<_> = EMBEDDED_DEFAULTS
        .iter()
        .filter_map(|row| Some((row.mode, parse_keys(row.lhs, "\\").ok()?)))
        .filter(|(mode, keys)| registry.binding(*mode, Client::Terminal, keys).is_none())
        .collect();
    for (mode, keys) in removed {
        let _ = map.del(mode, &keys);
    }
    let taken: Vec<_> = config
        .bindings
        .keys()
        .filter_map(|lhs| parse_keys(lhs, leader).ok())
        .collect();
    for binding in registry.bindings_for(Client::Terminal) {
        if binding.provenance.layer == 0 || taken.contains(&binding.key.keys) {
            continue;
        }
        let (rhs, desc) = match &binding.rhs {
            RhsTarget::Command { id } => {
                let command = registry.command(id);
                let builtin = command.is_some_and(|c| c.provenance.layer == 0);
                let line = if builtin {
                    id.replace('.', " ")
                } else {
                    id.clone()
                };
                let desc = command.map(|c| c.description.clone());
                (Rhs::Command(line), desc.filter(|text| !text.is_empty()))
            }
            RhsTarget::Action { name, count } => {
                let action = registry.action(name).map(|a| a.doc.to_owned());
                (Rhs::Action { name, arg: *count }, action)
            }
            RhsTarget::Nop => (Rhs::Nop, None),
        };
        map.set(
            binding.key.mode,
            binding.key.keys.clone(),
            Mapping {
                rhs,
                desc,
                group: Some(binding.provenance.owner.clone()),
                owner: binding.provenance.owner.clone(),
            },
        );
    }
}

/// The built-in keys, the package keys of `registry`, and every
/// `bindings` entry of `config` mapped in the global mode, as a command
/// line or an `action:<Name>`. Also returns one message per entry that
/// could not be applied, including keys written directly under the
/// table.
pub(crate) fn build(
    config: &KeybindingsConfig,
    leader: &str,
    registry: &Registry,
) -> (Keymap, Vec<String>) {
    let mut map = default_keymap();
    apply_packages(&mut map, registry, config, leader);
    let mut errors: Vec<String> = config
        .unknown
        .keys()
        .map(|key| {
            format!(
                "keybindings: unknown key `{key}`; mappings go in the `bindings` table, \
                 as in `bindings = {{ \"{key}\" = \"...\" }}`"
            )
        })
        .collect();
    for (lhs, value) in &config.bindings {
        let rhs = match value.strip_prefix("action:") {
            Some(name) => Rhs::action(name, None),
            None => Ok(Rhs::Command(value.clone())),
        };
        match parse_keys(lhs, leader).and_then(|keys| Ok((keys, rhs?))) {
            Ok((keys, rhs)) => {
                map.set(
                    Mode::Global,
                    keys,
                    Mapping {
                        rhs,
                        desc: None,
                        group: None,
                        owner: OWNER_TOML.to_owned(),
                    },
                );
            }
            Err(err) => errors.push(format!("keybindings: `{lhs}` = \"{value}\": {err}")),
        }
    }
    (map, errors)
}
