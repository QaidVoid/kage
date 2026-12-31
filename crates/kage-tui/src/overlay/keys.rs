//! The `/keybindings` editor: every action and command with its key,
//! changed by pressing the new one.
//!
//! A change is an edit of `keybindings.bindings`, which the App saves.
//! The host then sends the new keymap, and [`KeysOverlay::refresh`]
//! shows it.

use kage_core::keymap::{
    ACTIONS, Entry, Key, KeyCode as Code, Keymap, Mode, Mods, OWNER_CONFIG, OWNER_DEFAULTS, Rhs,
    display_keys, find_action,
};
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget, Wrap};

use crate::keymap::{describe, key_from_event, key_labels};
use crate::overlay::widget::{OverlayAction, OverlayCtx, OverlayWidget};
use crate::view::frame::{NO_POINTER, POINTER, selected_style};
use crate::view::{UnicodeWidthStr as _, pad_to_width, scroll_offset_centered, truncate_to_width};

/// Rows below the list: a gap and what the selected row or the pressed
/// keys do.
const NOTE_ROWS: u16 = 3;
/// Most rows of the list.
const LIST_ROWS: u16 = 16;
/// Cells of the column with the keys.
const KEYS_WIDTH: usize = 18;

/// One change of `keybindings.bindings`: the keys, and what they run now
/// or `None` to remove the binding.
pub type BindingEdit = (String, Option<String>);

/// Something a key can run, with one of its keys.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Row {
    name: String,
    rhs: Rhs,
    keys: Vec<Key>,
    modes: Vec<Mode>,
    owner: String,
}

impl Row {
    /// Who set the key, when kage did not.
    fn tag(&self) -> &str {
        match self.owner.as_str() {
            OWNER_DEFAULTS => "",
            OWNER_CONFIG => "yours",
            package => package,
        }
    }

    fn about(&self) -> String {
        if self.keys.is_empty() {
            return "No key yet.".to_owned();
        }
        let owner = match self.owner.as_str() {
            OWNER_DEFAULTS => "Built into kage.".to_owned(),
            OWNER_CONFIG => "Set by you.".to_owned(),
            package => format!("Set by the package {package}."),
        };
        let place = |mode: &Mode| match mode {
            Mode::Normal => Some("normal mode"),
            Mode::Buffer => Some("normal mode in the conversation"),
            Mode::Insert => Some("the prompt"),
            Mode::Visual => Some("visual mode"),
            Mode::Global => None,
        };
        let places: Option<Vec<&str>> = self.modes.iter().map(place).collect();
        match places {
            Some(places) => format!("{owner} Works in {}.", places.join(" and ")),
            None => owner,
        }
    }
}

/// The `/keybindings` overlay.
#[derive(Debug)]
pub struct KeysOverlay {
    keymap: Keymap,
    defaults: Keymap,
    rows: Vec<Row>,
    modes: Vec<Mode>,
    commands: Vec<String>,
    search: String,
    selected: usize,
    /// The keys pressed for the selected row, while a new key is chosen.
    pressed: Option<Vec<Key>>,
    /// Why the last key press changed nothing.
    refusal: Option<String>,
}

impl KeysOverlay {
    /// The editor over `keymap`. `modes` are the modes whose keys work in
    /// the editor style in use, and `commands` the commands that run
    /// without an argument.
    #[must_use]
    pub fn new(keymap: &Keymap, modes: Vec<Mode>, commands: Vec<String>) -> Self {
        let mut overlay = Self {
            keymap: Keymap::new(),
            defaults: kage_plugin::keymap::default_keymap(),
            rows: Vec::new(),
            modes,
            commands,
            search: String::new(),
            selected: 0,
            pressed: None,
            refusal: None,
        };
        overlay.refresh(keymap);
        overlay
    }

    /// Show the keys of `keymap`, keeping the selection on what it was
    /// on.
    pub fn refresh(&mut self, keymap: &Keymap) {
        let selected = self.row().map(|row| (row.name.clone(), row.keys.clone()));
        self.keymap = keymap.clone();
        self.rows = rows(keymap, &self.modes, &self.commands);
        let Some((name, keys)) = selected else {
            return;
        };
        let shown = self.shown();
        let find = |exact: bool| {
            shown.iter().position(|&at| {
                self.rows[at].name == name && (!exact || self.rows[at].keys == keys)
            })
        };
        let at = find(true).or_else(|| find(false));
        self.selected = at.unwrap_or(self.selected.min(shown.len().saturating_sub(1)));
    }

    /// Whether the next key is recorded instead of acted on.
    #[must_use]
    pub fn recording(&self) -> bool {
        self.pressed.is_some()
    }

    fn shown(&self) -> Vec<usize> {
        let search = self.search.to_lowercase();
        let found = |row: &Row| {
            row.name.to_lowercase().contains(&search) || key_labels(&row.keys).contains(&search)
        };
        (0..self.rows.len())
            .filter(|&at| found(&self.rows[at]))
            .collect()
    }

    fn row(&self) -> Option<&Row> {
        self.shown().get(self.selected).map(|&at| &self.rows[at])
    }

    fn running(&self, keys: &[Key]) -> Vec<Entry<'_>> {
        let mut entries = self.keymap.entries();
        entries.retain(|entry| entry.lhs == keys);
        entries
    }

    /// What happens to the key of `row` once it has another, or none: your binding goes, and a key of kage or a package is
    /// turned off.
    fn release(row: &Row) -> Option<BindingEdit> {
        if row.keys.is_empty() {
            return None;
        }
        let keys = display_keys(&row.keys);
        let turned_off = (row.owner != OWNER_CONFIG).then(|| Rhs::Nop.to_string());
        Some((keys, turned_off))
    }

    /// The edits that give the selected row the keys `pressed`.
    fn rebind(&self, pressed: &[Key]) -> Vec<BindingEdit> {
        let Some(row) = self.row().filter(|row| row.keys != pressed) else {
            return Vec::new();
        };
        let new = (display_keys(pressed), Some(row.rhs.to_string()));
        Self::release(row).into_iter().chain([new]).collect()
    }

    /// The edits that take the key from the selected row. Without your
    /// binding, what kage had for the row works again.
    fn unbind(&self) -> Vec<BindingEdit> {
        let Some(row) = self.row() else {
            return Vec::new();
        };
        let turned_off = |entry: &Entry<'_>| {
            row.owner == OWNER_CONFIG
                && entry.mapping.rhs == row.rhs
                && self
                    .running(entry.lhs)
                    .iter()
                    .any(|now| now.mapping.user_owned() && now.mapping.rhs == Rhs::Nop)
        };
        let mut edits: Vec<BindingEdit> = Self::release(row).into_iter().collect();
        for entry in self.defaults.entries().iter().filter(|e| turned_off(e)) {
            let edit = (display_keys(entry.lhs), None);
            if !edits.contains(&edit) {
                edits.push(edit);
            }
        }
        edits
    }

    /// What the pressed keys do now, or why they cannot be used.
    fn note(&self, pressed: &[Key]) -> Result<String, String> {
        let Some(first) = pressed.first() else {
            return Ok("Press the new key. Press more keys for a sequence.".to_owned());
        };
        if first.edits_text() {
            return Err(format!(
                "{} is typed into the prompt. Start with ctrl, alt or a function key.",
                key_labels(&[*first])
            ));
        }
        let keys = key_labels(pressed);
        let mut now: Vec<String> = Vec::new();
        for entry in self.running(pressed) {
            let what = match entry.mapping.rhs {
                Rhs::Action { name, arg: None } => action_name(name),
                _ => sentence(&describe(entry.mapping)),
            };
            if entry.mapping.rhs != Rhs::Nop && !now.contains(&what) {
                now.push(what);
            }
        }
        if now.is_empty()
            && let [key] = pressed
        {
            now.extend(editor_key(*key).map(str::to_owned));
        }
        let mut notes = Vec::new();
        if now.is_empty() {
            notes.push(format!("{keys} is free."));
        } else {
            notes.push(format!(
                "{keys} is taken: {}. Saving replaces it.",
                now.join(", ")
            ));
        }
        let longer = self.keymap.entries().iter().any(|entry| {
            let (short, long) = if entry.lhs.len() < pressed.len() {
                (entry.lhs, pressed)
            } else {
                (pressed, entry.lhs)
            };
            short.len() < long.len() && long.starts_with(short) && entry.mapping.rhs != Rhs::Nop
        });
        if longer {
            notes
                .push("Another key sequence starts the same, so the shorter one waits.".to_owned());
        }
        Ok(notes.join(" "))
    }

    fn record(&mut self, key: &KeyEvent) -> OverlayAction {
        let pressed = self.pressed.clone().unwrap_or_default();
        let plain = key.modifiers.is_empty();
        match key.code {
            KeyCode::Esc if plain => self.pressed = None,
            KeyCode::Enter if plain && pressed.is_empty() => {}
            KeyCode::Enter if plain => {
                if self.note(&pressed).is_ok() {
                    let edits = self.rebind(&pressed);
                    self.pressed = None;
                    return resolve(&edits);
                }
            }
            KeyCode::Backspace if plain && !pressed.is_empty() => {
                self.pressed = Some(Vec::new());
            }
            _ => {
                if let Some(key) = key_from_event(key) {
                    let mut keys = match self.note(&pressed) {
                        Ok(_) => pressed,
                        Err(_) => Vec::new(),
                    };
                    keys.push(key);
                    self.pressed = Some(keys);
                }
            }
        }
        OverlayAction::Stay
    }

    fn select(&mut self, delta: isize) {
        let last = self.shown().len().saturating_sub(1);
        self.selected = self.selected.saturating_add_signed(delta).min(last);
    }

    fn row_line(&self, row: &Row, selected: bool, width: usize, ctx: &OverlayCtx<'_>) -> Line<'_> {
        let (lead, base) = if selected {
            (POINTER, selected_style())
        } else {
            (NO_POINTER, Style::default().fg(ctx.theme.overlay_fg))
        };
        let quiet = if selected {
            base
        } else {
            base.fg(ctx.theme.muted_fg)
        };
        let keys = match self.pressed.as_deref().filter(|_| selected) {
            Some([]) => "press a key".to_owned(),
            Some(pressed) => format!("{} ...", key_labels(pressed)),
            None => key_labels(&row.keys),
        };
        let owners = self.rows.iter().map(|row| row.tag().width()).max();
        let owner = pad_to_width(row.tag(), owners.unwrap_or(0));
        let room = width.saturating_sub(lead.width() + KEYS_WIDTH + owner.width() + 2);
        let name = pad_to_width(&truncate_to_width(&row.name, room, "..."), room);
        let keys = pad_to_width(&truncate_to_width(&keys, KEYS_WIDTH, "..."), KEYS_WIDTH);
        Line::from(vec![
            Span::styled(format!("{lead}{name}  "), base),
            Span::styled(keys, base),
            Span::styled(owner, quiet),
        ])
    }
}

impl OverlayWidget for KeysOverlay {
    fn title(&self) -> String {
        "Keybindings".to_owned()
    }

    fn aside(&self) -> Vec<String> {
        vec![match self.shown().len() {
            0 => "No matches".to_owned(),
            shown => format!("{} of {shown}", self.selected + 1),
        }]
    }

    fn content_rows(&self, _width: u16) -> u16 {
        let rows = u16::try_from(self.rows.len()).unwrap_or(u16::MAX);
        rows.min(LIST_ROWS) + 1 + NOTE_ROWS
    }

    fn render(&mut self, area: Rect, buf: &mut Buffer, ctx: &OverlayCtx<'_>) {
        let [search, list, note] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(NOTE_ROWS),
        ])
        .areas(area);
        let quiet = Style::default().fg(ctx.theme.muted_fg);
        let text = Style::default().fg(ctx.theme.overlay_fg);
        Line::from(vec![
            Span::styled("/ ", quiet),
            Span::styled(self.search.as_str(), text),
        ])
        .render(search, buf);

        let shown = self.shown();
        let offset = scroll_offset_centered(self.selected, shown.len(), usize::from(list.height));
        for (y, at) in (list.y..list.bottom()).zip(offset..shown.len()) {
            let row = &self.rows[shown[at]];
            let line = self.row_line(row, at == self.selected, usize::from(list.width), ctx);
            buf.set_line(list.x, y, &line, list.width);
        }

        let (text, style) = match (&self.refusal, &self.pressed) {
            (Some(refusal), _) => (refusal.clone(), quiet.fg(ctx.theme.warning_fg)),
            (None, Some(pressed)) => match self.note(pressed) {
                Ok(note) => (note, quiet),
                Err(why) => (why, quiet.fg(ctx.theme.warning_fg)),
            },
            (None, None) => (self.row().map(Row::about).unwrap_or_default(), quiet),
        };
        let lead = 2.min(note.width);
        let note = Rect {
            x: note.x + lead,
            y: note.y + 1.min(note.height),
            width: note.width - lead,
            height: note.height.saturating_sub(1),
        };
        Paragraph::new(text)
            .style(style)
            .wrap(Wrap { trim: true })
            .render(note, buf);
    }

    fn footer_hint(&self) -> &'static str {
        match self.pressed.as_deref() {
            None => {
                "type to filter \u{b7} enter to change \u{b7} del to turn off or reset \u{b7} esc to close"
            }
            Some([]) => "esc to cancel",
            Some(_) => "enter to save \u{b7} backspace to press again \u{b7} esc to cancel",
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> OverlayAction {
        if key.kind != KeyEventKind::Press {
            return OverlayAction::Stay;
        }
        self.refusal = None;
        if self.recording() {
            return self.record(&key);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return OverlayAction::Close,
            KeyCode::Char('c') if ctrl => return OverlayAction::Close,
            KeyCode::Up => self.select(-1),
            KeyCode::Down => self.select(1),
            KeyCode::PageUp => self.select(-8),
            KeyCode::PageDown => self.select(8),
            KeyCode::Enter => match self.row() {
                Some(row) if row.rhs == Rhs::Nop => {
                    self.refusal =
                        Some("This key is turned off. Press del to reset it.".to_owned());
                }
                Some(_) => self.pressed = Some(Vec::new()),
                None => {}
            },
            KeyCode::Delete => {
                let edits = self.unbind();
                if !edits.is_empty() {
                    return resolve(&edits);
                }
            }
            KeyCode::Backspace => {
                self.search.pop();
                self.selected = 0;
            }
            KeyCode::Char(c) if !ctrl => {
                self.search.push(c);
                self.selected = 0;
            }
            _ => {}
        }
        OverlayAction::Stay
    }
}

fn resolve(edits: &[BindingEdit]) -> OverlayAction {
    if edits.is_empty() {
        return OverlayAction::Stay;
    }
    OverlayAction::Resolve(serde_json::json!(edits))
}

/// Every mapping of `keymap` in `modes`, a mapping of several modes once,
/// then the actions and `commands` no key runs.
fn rows(keymap: &Keymap, modes: &[Mode], commands: &[String]) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    for entry in keymap.entries() {
        let mapping = entry.mapping;
        if !modes.contains(&entry.mode) || (mapping.rhs == Rhs::Nop && !mapping.user_owned()) {
            continue;
        }
        let same = rows
            .iter_mut()
            .find(|row| row.keys == entry.lhs && row.rhs == mapping.rhs);
        if let Some(row) = same {
            row.modes.push(entry.mode);
            continue;
        }
        rows.push(Row {
            name: match &mapping.rhs {
                Rhs::Nop => "Turned off".to_owned(),
                Rhs::Action { name, arg: None } => action_name(name),
                _ => sentence(&describe(mapping)),
            },
            rhs: mapping.rhs.clone(),
            keys: entry.lhs.to_vec(),
            modes: vec![entry.mode],
            owner: mapping.owner.clone(),
        });
    }
    let actions = ACTIONS.iter().filter(|action| !action.arg).map(|action| {
        let rhs = Rhs::Action {
            name: action.name,
            arg: None,
        };
        (action_name(action.name), rhs)
    });
    let commands = commands
        .iter()
        .map(|name| (format!("/{name}"), Rhs::Command(name.clone())));
    let all = keymap.entries();
    for (name, rhs) in actions.chain(commands) {
        if all.iter().all(|entry| entry.mapping.rhs != rhs) {
            rows.push(Row {
                name,
                rhs,
                keys: Vec::new(),
                modes: Vec::new(),
                owner: String::new(),
            });
        }
    }
    rows
}

/// What the action `name` does, in one sentence. It reads the same
/// whoever maps the action.
fn action_name(name: &str) -> String {
    let doc = find_action(name).map_or(name, |action| action.doc);
    let first = doc.split_once(". ").map_or(doc, |(first, _)| first);
    first.trim_end_matches('.').to_owned()
}

fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// What a key outside the keymap does.
fn editor_key(key: Key) -> Option<&'static str> {
    if key.mods() != Mods::CTRL {
        return None;
    }
    match key.code() {
        Code::Char('c') => Some("Stop the turn, or quit"),
        Code::Char('q') => Some("Quit"),
        Code::Char('g') => Some("Edit the prompt in your editor"),
        Code::Char('a' | 'e' | 'w' | 'u' | 'k' | 'y') => Some("Edit the prompt"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use kage_core::keymap::parse_keys;

    use super::*;
    use crate::keymap::event_from_key;

    fn overlay(bindings: &[(&str, &str)]) -> KeysOverlay {
        let keybindings = kage_core::config::KeybindingsConfig {
            bindings: bindings
                .iter()
                .map(|(keys, value)| ((*keys).to_owned(), (*value).to_owned()))
                .collect(),
            ..Default::default()
        };
        let runtime = kage_plugin::PluginRuntime::builder()
            .keybindings(keybindings)
            .build();
        let keymap = runtime.keymap();
        let keymap = keymap.lock().unwrap();
        let modes = vec![Mode::Insert, Mode::Global];
        KeysOverlay::new(&keymap, modes, vec!["settings".to_owned()])
    }

    fn press(overlay: &mut KeysOverlay, keys: &str) -> OverlayAction {
        let mut last = OverlayAction::Stay;
        for key in parse_keys(keys, "\\").unwrap() {
            last = overlay.handle_key(event_from_key(key));
        }
        last
    }

    fn edits(action: OverlayAction) -> Vec<(String, Option<String>)> {
        match action {
            OverlayAction::Resolve(value) => serde_json::from_value(value).unwrap(),
            other => panic!("nothing was saved: {other:?}"),
        }
    }

    fn edit(keys: &str, value: Option<&str>) -> (String, Option<String>) {
        (keys.to_owned(), value.map(str::to_owned))
    }

    #[test]
    fn a_new_key_replaces_the_built_in_one_and_del_brings_it_back() {
        let mut fresh = overlay(&[]);
        press(&mut fresh, "model");
        press(&mut fresh, "<CR><C-x>m");
        assert_eq!(
            edits(press(&mut fresh, "<CR>")),
            [
                edit("<C-p>", Some("<Nop>")),
                edit("<C-x>m", Some("action:OpenModelPicker")),
            ]
        );

        let mut moved = overlay(&[("ctrl+p", "<Nop>"), ("<C-x>m", "action:OpenModelPicker")]);
        press(&mut moved, "model");
        assert_eq!(
            edits(press(&mut moved, "<Del>")),
            [edit("<C-x>m", None), edit("<C-p>", None)]
        );
    }

    #[test]
    fn turning_off_a_vim_key_leaves_it_to_the_prompt() {
        let keymap = kage_plugin::PluginRuntime::builder()
            .keybindings(kage_core::config::KeybindingsConfig {
                bindings: [("/".to_owned(), "<Nop>".to_owned())].into(),
                ..Default::default()
            })
            .build()
            .keymap();
        let keymap = keymap.lock().unwrap();
        let slash = parse_keys("/", "\\").unwrap();
        let typed = keymap.lookup(&[Mode::Insert, Mode::Global], &slash);
        assert_eq!(typed, kage_core::keymap::Lookup::None);
        let normal = keymap.lookup(&[Mode::Normal, Mode::Global], &slash);
        assert!(matches!(normal, kage_core::keymap::Lookup::Exact(now) if now.rhs == Rhs::Nop));
    }

    #[test]
    fn a_taken_key_names_what_it_runs_before_it_is_saved() {
        let mut overlay = overlay(&[]);
        press(&mut overlay, "/settings");
        press(&mut overlay, "<CR><C-s>");
        let note = overlay.note(overlay.pressed.as_deref().unwrap()).unwrap();
        assert!(
            note.contains("ctrl+s is taken: Open the session picker"),
            "{note}"
        );
        assert_eq!(
            edits(press(&mut overlay, "<CR>")),
            [edit("<C-s>", Some("settings"))]
        );
    }

    #[test]
    fn a_key_that_types_text_is_refused_and_esc_changes_nothing() {
        let mut overlay = overlay(&[]);
        press(&mut overlay, "model<CR>x");
        assert!(overlay.note(overlay.pressed.as_deref().unwrap()).is_err());
        assert!(matches!(press(&mut overlay, "<CR>"), OverlayAction::Stay));
        press(&mut overlay, "<C-l>");
        assert_eq!(
            overlay.pressed.as_deref().map(key_labels).unwrap(),
            "ctrl+l"
        );
        assert!(matches!(press(&mut overlay, "<Esc>"), OverlayAction::Stay));
        assert!(!overlay.recording());
    }
}
