//! The keymap a runtime starts with: the built-in keys, then the
//! `[keybindings]` of `config.toml` over them.

use std::sync::{Arc, Mutex};

use kage_core::config::KeybindingsConfig;
use kage_core::keymap::{Keymap, Mapping, Mode, OWNER_DEFAULTS, OWNER_TOML, Rhs, parse_keys};

use crate::registry::defaults::EMBEDDED_DEFAULTS;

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

/// The built-in keys with every `bindings` entry of `config` mapped in
/// the global mode, as a command line or an `action:<Name>`. Also
/// returns one message per entry that could not be applied, including
/// keys written directly under the table.
pub(crate) fn build(config: &KeybindingsConfig, leader: &str) -> (Keymap, Vec<String>) {
    let mut map = default_keymap();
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
