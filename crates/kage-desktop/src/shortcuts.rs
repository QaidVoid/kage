//! The keys of the app: what each one runs and who chose it.
//!
//! The host works the keys out from the built-in ones, the packages and
//! the user's `keybindings`, and sends them with the plugin UI. A client
//! without them uses the built-in keys.

use kage_client::PluginUi;
use kage_core::keymap::{
    DESKTOP_ACTIONS, DESKTOP_COMMANDS, Key, KeyCode, Keymap, MappingData, Mods, OWNER_CONFIG,
    OWNER_DEFAULTS, RhsData, desktop_keymap, find_action, parse_key, parse_keys,
};
use serde::Deserialize;
use serde_json::Value;
use smudge::core::input::{self, KeyEvent};

/// One key and what it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcut {
    /// The key press.
    pub key: Key,
    /// What it runs, as a binding in the settings says it.
    pub rhs: String,
    /// Who chose the key.
    pub owner: String,
    /// What it does, when the host said.
    pub about: Option<String>,
}

impl Shortcut {
    /// Whether the user chose this key.
    #[must_use]
    pub fn is_yours(&self) -> bool {
        self.owner == OWNER_CONFIG
    }

    /// The package that chose this key.
    #[must_use]
    pub fn package(&self) -> Option<&str> {
        let package = ![OWNER_CONFIG, OWNER_DEFAULTS].contains(&self.owner.as_str());
        package.then_some(self.owner.as_str())
    }
}

/// The keys of the app, and those of the terminal to tell the user what a
/// new key does there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcuts {
    keys: Vec<Shortcut>,
    terminal: Vec<Shortcut>,
}

impl Default for Shortcuts {
    fn default() -> Self {
        Self {
            keys: built_in(),
            terminal: Vec::new(),
        }
    }
}

fn built_in() -> Vec<Shortcut> {
    read(Keymap::to_data(&desktop_keymap()).into_iter())
}

/// The single keys among `mappings`.
fn read(mappings: impl Iterator<Item = MappingData>) -> Vec<Shortcut> {
    mappings
        .filter_map(|mapping| {
            let [key] = parse_keys(&mapping.lhs, "").ok()?[..] else {
                return None;
            };
            let rhs = match mapping.rhs {
                RhsData::Action { name, arg: None } => format!("action:{name}"),
                RhsData::Action {
                    name,
                    arg: Some(arg),
                } => format!("action:{name}({arg})"),
                RhsData::Command { line } => line,
                RhsData::Nop => return None,
            };
            Some(Shortcut {
                key,
                rhs,
                owner: mapping.owner,
                about: mapping.desc,
            })
        })
        .collect()
}

impl Shortcuts {
    /// The keys `ui` carries, or `None` for a host that sends none.
    #[must_use]
    pub fn from_host(ui: &PluginUi) -> Option<Self> {
        let parse = |mappings: &[Value]| {
            let known = mappings.iter().map(MappingData::deserialize);
            read(known.filter_map(Result::ok))
        };
        (!ui.desktop_keymap.is_empty()).then(|| Self {
            keys: parse(&ui.desktop_keymap),
            terminal: parse(&ui.keymap),
        })
    }

    /// What `event` runs.
    #[must_use]
    pub fn pressed(&self, event: &KeyEvent) -> Option<&str> {
        if !event.pressed || event.repeat {
            return None;
        }
        let key = key_of(event)?;
        self.holder(key).map(|shortcut| shortcut.rhs.as_str())
    }

    /// The keys that run `rhs`.
    pub fn of(&self, rhs: &str) -> impl Iterator<Item = &Shortcut> {
        self.keys.iter().filter(move |shortcut| shortcut.rhs == rhs)
    }

    /// The first key that runs `rhs`, as a key cap reads.
    #[must_use]
    pub fn label(&self, rhs: &str) -> Option<String> {
        self.of(rhs).next().map(|shortcut| key_label(shortcut.key))
    }

    /// Every key.
    #[must_use]
    pub fn all(&self) -> &[Shortcut] {
        &self.keys
    }

    /// Whether a shortcut has the key that caps show as `label`.
    #[must_use]
    pub fn has(&self, label: &str) -> bool {
        self.keys
            .iter()
            .any(|shortcut| key_label(shortcut.key) == label)
    }

    fn holder(&self, key: Key) -> Option<&Shortcut> {
        self.keys.iter().find(|shortcut| shortcut.key == key)
    }

    /// What giving `key` to `rhs` changes. `enter_sends` is whether Enter
    /// alone sends the prompt.
    ///
    /// # Errors
    ///
    /// Why the key cannot be used.
    pub fn check(&self, key: Key, rhs: &str, enter_sends: bool) -> Result<String, String> {
        let label = key_label(key);
        if key.edits_text() {
            return Err(format!(
                "{label} is typed into the prompt. Hold Ctrl or Alt, or use a function key."
            ));
        }
        let mut notes = Vec::new();
        match self.holder(key) {
            Some(held) if held.rhs == rhs => notes.push(format!("{label} runs this already.")),
            Some(held) => notes.push(format!(
                "{label} is taken: {}. Saving replaces it.",
                name_of(held)
            )),
            None => notes.push(match in_prompt(key, enter_sends) {
                Some(does) => format!("{label} {does}. Saving replaces it."),
                None => format!("{label} is free."),
            }),
        }
        let shared = !DESKTOP_ACTIONS
            .iter()
            .any(|action| rhs.strip_prefix("action:") == Some(action.name));
        let there = self.terminal.iter().find(|shortcut| shortcut.key == key);
        if let Some(there) = there.filter(|there| shared && there.rhs != rhs) {
            notes.push(format!(
                "The terminal shares this key and loses: {}.",
                name_of(there)
            ));
        }
        Ok(notes.join(" "))
    }

    /// The edits of the user's bindings that make `key` the only key they
    /// chose for `rhs`, each a key and what it runs from now on. The
    /// built-in key of `rhs` needs no binding.
    #[must_use]
    pub fn rebind(&self, key: Key, rhs: &str) -> Vec<(Key, Option<String>)> {
        let built_in = built_in()
            .iter()
            .any(|shortcut| shortcut.key == key && shortcut.rhs == rhs);
        let mut edits = vec![(key, (!built_in).then(|| rhs.to_owned()))];
        edits.extend(self.reset(rhs).into_iter().filter(|(old, _)| *old != key));
        edits
    }

    /// The edits that take the user's keys for `rhs` away, so the key kage
    /// or a package had for it works again.
    #[must_use]
    pub fn reset(&self, rhs: &str) -> Vec<(Key, Option<String>)> {
        let yours = self.of(rhs).filter(|shortcut| shortcut.is_yours());
        yours.map(|shortcut| (shortcut.key, None)).collect()
    }

    /// Makes `edits` here, until the host sends the keys they lead to.
    pub fn apply(&mut self, edits: &[(Key, Option<String>)]) {
        for (key, rhs) in edits {
            self.keys.retain(|shortcut| shortcut.key != *key);
            if let Some(rhs) = rhs {
                self.keys
                    .retain(|shortcut| shortcut.rhs != *rhs || shortcut.owner != OWNER_DEFAULTS);
                self.keys.push(Shortcut {
                    key: *key,
                    rhs: rhs.clone(),
                    owner: OWNER_CONFIG.to_owned(),
                    about: None,
                });
            }
        }
        for shortcut in built_in() {
            let free = self.holder(shortcut.key).is_none();
            if free && self.of(&shortcut.rhs).next().is_none() {
                self.keys.push(shortcut);
            }
        }
    }
}

/// What the prompt does with `key` while no shortcut has it, for a
/// sentence that starts with the key.
fn in_prompt(key: Key, enter_sends: bool) -> Option<&'static str> {
    let ctrl = key.mods() == Mods::CTRL;
    let shift = key.mods() == Mods::SHIFT;
    match key.code() {
        KeyCode::Enter if ctrl && enter_sends => Some("steers a running turn"),
        KeyCode::Enter if ctrl => Some("sends the prompt"),
        KeyCode::Tab if shift => Some("picks the next permission mode in the prompt"),
        KeyCode::Char('a' | 'c' | 'v' | 'x' | 'y' | 'z') if ctrl => {
            Some("edits text in the prompt")
        }
        KeyCode::Backspace | KeyCode::Delete if ctrl => Some("edits text in the prompt"),
        KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End if ctrl || shift => {
            Some("moves in the text of the prompt")
        }
        KeyCode::Up | KeyCode::Down if shift => Some("moves in the text of the prompt"),
        _ => None,
    }
}

/// What `shortcut` does, for a sentence.
fn name_of(shortcut: &Shortcut) -> String {
    let command = DESKTOP_COMMANDS
        .iter()
        .find(|command| command.rhs == shortcut.rhs);
    let about = || shortcut.about.clone();
    let action = || {
        let name = shortcut.rhs.strip_prefix("action:")?;
        find_action(name).map(|action| action.doc.to_owned())
    };
    command
        .map(|command| command.label.to_owned())
        .or_else(about)
        .or_else(action)
        .map_or_else(
            || format!("/{}", shortcut.rhs),
            |name| name.trim_end_matches('.').to_owned(),
        )
}

/// The key press `event` stands for, or `None` for a key no binding can
/// name, such as a modifier alone. Command counts as Ctrl on a Mac.
#[must_use]
pub fn key_of(event: &KeyEvent) -> Option<Key> {
    let modifiers = event.modifiers;
    let mac = cfg!(target_os = "macos");
    let held = [
        (modifiers.control || (mac && modifiers.meta), Mods::CTRL),
        (modifiers.alt, Mods::ALT),
        (modifiers.shift, Mods::SHIFT),
        (modifiers.meta && !mac, Mods::SUPER),
    ];
    let mods = held
        .into_iter()
        .filter(|(held, _)| *held)
        .fold(Mods::default(), |mods, (_, held)| mods | held);
    let code = match &event.key {
        input::Key::Character(text) => {
            let mut chars = text.chars();
            let (Some(char), None) = (chars.next(), chars.next()) else {
                return None;
            };
            KeyCode::Char(char.to_ascii_lowercase())
        }
        input::Key::Space => KeyCode::Char(' '),
        input::Key::Enter => KeyCode::Enter,
        input::Key::Tab => KeyCode::Tab,
        input::Key::Escape => KeyCode::Esc,
        input::Key::Backspace => KeyCode::Backspace,
        input::Key::Delete => KeyCode::Delete,
        input::Key::ArrowLeft => KeyCode::Left,
        input::Key::ArrowRight => KeyCode::Right,
        input::Key::ArrowUp => KeyCode::Up,
        input::Key::ArrowDown => KeyCode::Down,
        input::Key::Home => KeyCode::Home,
        input::Key::End => KeyCode::End,
        input::Key::PageUp => KeyCode::PageUp,
        input::Key::PageDown => KeyCode::PageDown,
        input::Key::Function(number @ 1..=12) => KeyCode::F(*number),
        _ => return None,
    };
    let key = Key::new(code, mods);
    parse_key(&key.to_string()).is_ok().then_some(key)
}

/// `key` as key caps read, one word per cap: `Ctrl Shift K`.
#[must_use]
pub fn key_label(key: Key) -> String {
    let (code, shifted) = match key.code() {
        KeyCode::Char(char) if char.is_ascii_uppercase() => (KeyCode::Char(char), true),
        code => (code, key.mods().contains(Mods::SHIFT)),
    };
    let held = [
        (key.mods().contains(Mods::CTRL), "Ctrl"),
        (key.mods().contains(Mods::ALT), "Alt"),
        (key.mods().contains(Mods::SUPER), "Super"),
        (shifted, "Shift"),
    ];
    let name = match code {
        KeyCode::Char(' ') => "Space".to_owned(),
        KeyCode::Char(char) => char.to_uppercase().to_string(),
        KeyCode::F(number) => format!("F{number}"),
        code => format!("{code:?}"),
    };
    let held = held.iter().filter(|(held, _)| *held).map(|(_, name)| *name);
    held.chain([name.as_str()]).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use smudge::core::input::Modifiers;

    use super::*;

    fn key(notation: &str) -> Key {
        parse_key(notation).unwrap()
    }

    fn control(character: &str) -> KeyEvent {
        KeyEvent {
            key: input::Key::Character(character.to_owned()),
            pressed: true,
            repeat: false,
            modifiers: Modifiers {
                control: true,
                ..Modifiers::default()
            },
            text: None,
        }
    }

    #[test]
    fn a_new_key_replaces_the_built_in_one_and_a_reset_brings_it_back() {
        let mut shortcuts = Shortcuts::default();
        assert_eq!(shortcuts.pressed(&control("n")), Some("new"));
        assert_eq!(shortcuts.pressed(&control("N")), Some("new"), "caps lock");

        let edits = shortcuts.rebind(key("<C-j>"), "new");
        assert_eq!(edits, [(key("<C-j>"), Some("new".to_owned()))]);
        shortcuts.apply(&edits);
        assert_eq!(shortcuts.pressed(&control("j")), Some("new"));
        assert_eq!(shortcuts.pressed(&control("n")), None);

        let back = shortcuts.rebind(key("<C-n>"), "new");
        assert_eq!(back, [(key("<C-n>"), None), (key("<C-j>"), None)]);
        shortcuts.apply(&back);
        assert_eq!(shortcuts, {
            let mut built_in = Shortcuts::default();
            built_in.keys.rotate_left(1);
            built_in
        });
    }

    #[test]
    fn a_taken_key_is_named_before_it_is_replaced() {
        let mapping = |lhs: &str, name: &str| {
            serde_json::json!({
                "mode": "g", "lhs": lhs, "owner": OWNER_DEFAULTS,
                "rhs": { "kind": "action", "name": name }
            })
        };
        let shortcuts = Shortcuts::from_host(&PluginUi {
            keymap: vec![mapping("<C-b>", "FoldAll")],
            desktop_keymap: vec![mapping("<C-b>", "ToggleWorkbench")],
            ..PluginUi::default()
        })
        .unwrap();
        assert_eq!(
            shortcuts.check(key("<C-b>"), "new", true).unwrap(),
            "Ctrl B is taken: Toggle workbench. Saving replaces it. \
             The terminal shares this key and loses: Close every foldable block."
        );
        assert_eq!(
            shortcuts
                .check(key("<C-b>"), "action:ToggleSidebar", true)
                .unwrap(),
            "Ctrl B is taken: Toggle workbench. Saving replaces it."
        );
        assert_eq!(
            shortcuts.check(key("<C-j>"), "new", true).unwrap(),
            "Ctrl J is free."
        );
        assert!(shortcuts.check(key("x"), "new", true).is_err());
    }
    #[test]
    fn a_key_the_prompt_uses_is_not_called_free() {
        let shortcuts = Shortcuts::default();
        for (notation, enter_sends, said) in [
            (
                "<C-CR>",
                false,
                "Ctrl Enter sends the prompt. Saving replaces it.",
            ),
            (
                "<C-CR>",
                true,
                "Ctrl Enter steers a running turn. Saving replaces it.",
            ),
            (
                "<S-Tab>",
                true,
                "Shift Tab picks the next permission mode in the prompt. Saving replaces it.",
            ),
        ] {
            let note = shortcuts.check(key(notation), "action:ToggleSidebar", enter_sends);
            assert_eq!(note.unwrap(), said);
        }
    }
}
