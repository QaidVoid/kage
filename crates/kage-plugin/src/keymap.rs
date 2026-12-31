//! The keymap of a runtime: the built-in keys, then the keys of the
//! packages, then the `keybindings` of `kage.config.stav` over both.

use std::sync::{Arc, Mutex};

use kage_core::config::KeybindingsConfig;
use kage_core::keymap::{
    DESKTOP_ACTIONS, DESKTOP_COMMANDS, Key, Keymap, Mapping, Mode, OWNER_CONFIG, OWNER_DEFAULTS,
    Rhs, desktop_keymap, parse_keys,
};

use crate::registry::defaults::EMBEDDED_DEFAULTS;
use crate::registry::{Binding, Client, Registry, RhsTarget};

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
        map.set(
            binding.key.mode,
            binding.key.keys.clone(),
            package_mapping(registry, binding),
        );
    }
}

fn package_mapping(registry: &Registry, binding: &Binding) -> Mapping {
    let (rhs, desc) = match &binding.rhs {
        RhsTarget::Command { id } => {
            let command = registry.command(id);
            let line = match command {
                Some(command) if command.provenance.layer > 0 => {
                    registry.names(command).next().unwrap_or(id).to_owned()
                }
                _ => id.replace('.', " "),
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
    Mapping {
        rhs,
        desc,
        group: Some(binding.provenance.owner.clone()),
        owner: binding.provenance.owner.clone(),
    }
}

/// The built-in keys, the package keys of `registry`, and every
/// `bindings` entry of `config`, see [`Rhs::parse`]. An entry applies in
/// every mode and takes its keys from whatever had them. One that turns off
/// a key that types text applies only in the modes that used the key, so
/// the prompt still takes it. An entry for the desktop app alone leaves the
/// terminal's key as it is. Also returns one message per entry that could
/// not be applied.
pub(crate) fn build(
    config: &KeybindingsConfig,
    leader: &str,
    registry: &Registry,
) -> (Keymap, Vec<String>) {
    let mut map = default_keymap();
    apply_packages(&mut map, registry, config, leader);
    let mut errors = Vec::new();
    for (lhs, value) in &config.bindings {
        match parse_keys(lhs, leader).and_then(|keys| Ok((keys, Rhs::parse(value)?))) {
            Ok((_, Rhs::Action { name, .. }))
                if DESKTOP_ACTIONS.iter().any(|action| action.name == name) => {}
            Ok((keys, rhs)) => {
                let mut modes = Mode::ALL.to_vec();
                modes.retain(|mode| map.del(*mode, &keys).is_ok());
                let typed = keys.first().is_some_and(|key| key.edits_text());
                if rhs != Rhs::Nop || !typed || modes.is_empty() {
                    modes = vec![Mode::Global];
                }
                for mode in modes {
                    map.set(
                        mode,
                        keys.clone(),
                        Mapping {
                            rhs: rhs.clone(),
                            desc: None,
                            group: None,
                            owner: OWNER_CONFIG.to_owned(),
                        },
                    );
                }
            }
            Err(err) => errors.push(format!("keybindings: `{lhs}` = \"{value}\": {err}")),
        }
    }
    (map, errors)
}

/// The keys of the desktop app: its built-in keys, the package keys of
/// `registry`, then `config`. A binding applies when it is one key that
/// types no text and runs something the app has. The others are for the
/// terminal, and what the app has on their keys stays. Your key for a
/// command of the app replaces the built-in one.
pub(crate) fn build_desktop(
    config: &KeybindingsConfig,
    leader: &str,
    registry: &Registry,
) -> Keymap {
    let runs = |rhs: &Rhs| match rhs {
        Rhs::Command(line)
            if registry
                .command(line.split_whitespace().next().unwrap_or(line))
                .is_some_and(|command| command.provenance.layer > 0) =>
        {
            true
        }
        rhs => {
            let rhs = rhs.to_string();
            DESKTOP_COMMANDS.iter().any(|command| command.rhs == rhs)
        }
    };
    let usable = |keys: &[Key], rhs: &Rhs| matches!(keys, [key] if !key.edits_text()) && runs(rhs);
    let mut map = desktop_keymap();
    for binding in registry.bindings_for(Client::Desktop) {
        let mapping = package_mapping(registry, binding);
        let global = binding.provenance.layer > 0 && binding.key.mode == Mode::Global;
        if global && usable(&binding.key.keys, &mapping.rhs) {
            map.set(Mode::Global, binding.key.keys.clone(), mapping);
        }
    }
    let yours: Vec<(Vec<Key>, Rhs)> = config
        .bindings
        .iter()
        .filter_map(|(lhs, value)| Some((parse_keys(lhs, leader).ok()?, Rhs::parse(value).ok()?)))
        .filter(|(keys, rhs)| usable(keys, rhs))
        .collect();
    let replaced: Vec<Vec<Key>> = map
        .entries()
        .iter()
        .filter(|entry| entry.mapping.owner == OWNER_DEFAULTS)
        .filter(|entry| yours.iter().any(|(_, rhs)| *rhs == entry.mapping.rhs))
        .map(|entry| entry.lhs.to_vec())
        .collect();
    for keys in replaced {
        let _ = map.del(Mode::Global, &keys);
    }
    for (keys, rhs) in yours {
        let desc = DESKTOP_COMMANDS
            .iter()
            .find(|command| command.rhs == rhs.to_string())
            .map(|command| command.label.to_owned());
        map.set(
            Mode::Global,
            keys,
            Mapping {
                rhs,
                desc,
                group: None,
                owner: OWNER_CONFIG.to_owned(),
            },
        );
    }
    map
}
