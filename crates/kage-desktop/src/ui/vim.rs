//! The opt-in vim layer for the desktop shell.
//!
//! The pure half of the old layer is kept in [`crate::vim`]: the command
//! parser, the cursor step and the modeline record. This module adds the key
//! state machine the smudge key router drives: normal mode motions, the `g`
//! and `z` prefixes, insert mode, the `:` command line and its Escape
//! behaviour.
//!
//! The state machine never touches a widget. [`Vim::handle`] returns an
//! [`Outcome`], and the shell's router applies it to the signals and the
//! store. That keeps every rule here testable without a window.

use smudge::core::input::{Key, KeyEvent};

pub use crate::vim::{Command, Mode, Modeline, PAGE, mode_label, parse, step};

/// What a handled key asks the shell to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Move the cursor to this row, or to no row when the transcript is empty.
    Cursor(Option<usize>),
    /// Open or close the row under the cursor.
    ToggleFold,
    /// Open every row.
    OpenAll,
    /// Close every row.
    CloseAll,
    /// Take the keys for the composer.
    Insert,
    /// Leave the composer for normal mode.
    LeaveInsert,
    /// Open the find bar.
    Find,
    /// Step to the next find match.
    Next,
    /// Step to the previous find match.
    Prev,
    /// Open the `:` command line.
    CommandLine,
    /// The command line's text changed.
    CommandEdited,
    /// Run the parsed command line.
    CommandRun(Command),
    /// Leave the command line without running it.
    CancelCommand,
    /// The key was consumed but asks for nothing.
    Consumed,
    /// Interrupt the running turn or dismiss a transient layer.
    Escape,
}

/// What an outcome asks of the transcript's fold state.
///
/// The state machine names the fold move; the shell applies it to the
/// shared [`super::detail::DetailState`] so a vim key and a row's own fold
/// button change the same rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldAction {
    /// Open or close the row under the cursor.
    Toggle,
    /// Open every row.
    OpenAll,
    /// Close every row.
    CloseAll,
    /// Leave the folds as they are.
    None,
}

/// The fold action an outcome carries.
#[must_use]
pub fn fold_action(outcome: &Outcome) -> FoldAction {
    match outcome {
        Outcome::ToggleFold => FoldAction::Toggle,
        Outcome::OpenAll => FoldAction::OpenAll,
        Outcome::CloseAll => FoldAction::CloseAll,
        _ => FoldAction::None,
    }
}

/// What an outcome asks of the keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusRequest {
    /// Move the focus into the composer.
    Composer,
    /// Clear the focus so the next key starts at the root.
    Clear,
    /// Leave the focus where it is.
    None,
}

/// The focus request an outcome carries.
///
/// `i` and `a` enter insert mode and name the composer; Escape leaves
/// insert mode and releases the focus so normal-mode keys reach the root
/// router again.
#[must_use]
pub fn focus_request(outcome: &Outcome) -> FocusRequest {
    match outcome {
        Outcome::Insert => FocusRequest::Composer,
        Outcome::LeaveInsert => FocusRequest::Clear,
        _ => FocusRequest::None,
    }
}

/// The prefix the next normal-mode key completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    /// `g`, waiting for `g`.
    G,
    /// `z`, waiting for a fold key.
    Z,
}

/// The vim state machine.
#[derive(Debug, Clone)]
pub struct Vim {
    mode: Mode,
    cursor: Option<usize>,
    pending: Option<Pending>,
    command: String,
    command_open: bool,
}

impl Default for Vim {
    fn default() -> Self {
        Self::new()
    }
}

impl Vim {
    /// A machine in normal mode with no cursor and a closed command line.
    #[must_use]
    pub fn new() -> Self {
        Self {
            mode: Mode::Normal,
            cursor: None,
            pending: None,
            command: String::new(),
            command_open: false,
        }
    }

    /// Where the keys go.
    #[must_use]
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The row the normal-mode cursor sits on.
    #[must_use]
    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }

    /// The command line's text.
    #[must_use]
    pub fn command(&self) -> &str {
        &self.command
    }

    /// Whether the command line is open.
    #[must_use]
    pub fn command_open(&self) -> bool {
        self.command_open
    }

    /// Sets the cursor from the shell, for a view that moved it elsewhere.
    pub fn set_cursor(&mut self, cursor: Option<usize>) {
        self.cursor = cursor;
    }

    /// Sets the mode from the shell, for a control that changed it.
    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
    }

    /// Puts the cursor on `total - 1` when the transcript has rows.
    #[must_use]
    pub fn bottom(total: usize) -> Option<usize> {
        total.checked_sub(1)
    }

    /// Puts the cursor on the first row when the transcript has rows.
    #[must_use]
    pub fn top(total: usize) -> Option<usize> {
        (total > 0).then_some(0)
    }

    /// Handles one key event and returns what the shell should do.
    ///
    /// Releases are ignored. In command mode every printable key
    /// is consumed so it cannot leak to a shortcut; Enter runs the line and
    /// Escape closes it. In insert mode only Escape is taken.
    pub fn handle(&mut self, event: &KeyEvent, total: usize) -> Option<Outcome> {
        if !event.pressed {
            return None;
        }
        if self.command_open {
            return Some(self.handle_command(event));
        }
        match self.mode {
            Mode::Insert => {
                if event.key == Key::Escape && event.modifiers == Default::default() {
                    self.mode = Mode::Normal;
                    Some(Outcome::LeaveInsert)
                } else {
                    None
                }
            }
            Mode::Normal => self.handle_normal(event, total),
            Mode::Approval => None,
        }
    }

    /// Handles a key while the `:` line is open.
    fn handle_command(&mut self, event: &KeyEvent) -> Outcome {
        if event.modifiers.control || event.modifiers.alt || event.modifiers.meta {
            return Outcome::Consumed;
        }
        match &event.key {
            Key::Escape => {
                self.command_open = false;
                self.command.clear();
                Outcome::CancelCommand
            }
            Key::Enter => {
                let line = std::mem::take(&mut self.command);
                self.command_open = false;
                Outcome::CommandRun(parse(&line))
            }
            Key::Backspace => {
                self.command.pop();
                Outcome::CommandEdited
            }
            Key::Space => {
                self.command.push(' ');
                Outcome::CommandEdited
            }
            Key::Character(text) => {
                self.command.push_str(text);
                Outcome::CommandEdited
            }
            _ => Outcome::Consumed,
        }
    }

    /// Handles a key in normal mode.
    fn handle_normal(&mut self, event: &KeyEvent, total: usize) -> Option<Outcome> {
        if event.modifiers.alt || event.modifiers.meta {
            self.pending = None;
            return None;
        }
        if event.modifiers.control {
            self.pending = None;
            if event.modifiers.shift {
                return None;
            }
            return match &event.key {
                Key::Character(text) if text.eq_ignore_ascii_case("d") => {
                    self.move_by(total, PAGE as isize)
                }
                Key::Character(text) if text.eq_ignore_ascii_case("u") => {
                    self.move_by(total, -(PAGE as isize))
                }
                _ => None,
            };
        }

        if let Some(pending) = self.pending.take() {
            match (pending, &event.key) {
                (Pending::G, Key::Character(text)) if text == "g" => {
                    self.cursor = Self::top(total);
                    return Some(Outcome::Cursor(self.cursor));
                }
                (Pending::Z, Key::Character(text)) if text == "a" || text == "o" || text == "c" => {
                    return Some(Outcome::ToggleFold);
                }
                (Pending::Z, Key::Character(text)) if text == "R" => {
                    return Some(Outcome::OpenAll);
                }
                (Pending::Z, Key::Character(text)) if text == "M" => {
                    return Some(Outcome::CloseAll);
                }
                _ => return Some(Outcome::Consumed),
            }
        }

        match &event.key {
            Key::Character(text) => match text.as_str() {
                "j" => self.move_by(total, 1),
                "k" => self.move_by(total, -1),
                "g" => {
                    self.pending = Some(Pending::G);
                    Some(Outcome::Consumed)
                }
                "G" => {
                    self.cursor = Self::bottom(total);
                    Some(Outcome::Cursor(self.cursor))
                }
                "z" => {
                    self.pending = Some(Pending::Z);
                    Some(Outcome::Consumed)
                }
                "i" | "a" => {
                    self.mode = Mode::Insert;
                    Some(Outcome::Insert)
                }
                "/" => Some(Outcome::Find),
                "n" => Some(Outcome::Next),
                "N" => Some(Outcome::Prev),
                ":" => {
                    self.command.clear();
                    self.command_open = true;
                    Some(Outcome::CommandLine)
                }
                _ => Some(Outcome::Consumed),
            },
            Key::ArrowDown => self.move_by(total, 1),
            Key::ArrowUp => self.move_by(total, -1),
            Key::Enter => Some(Outcome::ToggleFold),
            Key::Escape => Some(Outcome::Escape),
            Key::Space | Key::Backspace | Key::Delete => Some(Outcome::Consumed),
            _ => None,
        }
    }

    /// Moves the cursor by `delta` and reports its new row.
    fn move_by(&mut self, total: usize, delta: isize) -> Option<Outcome> {
        self.cursor = step(self.cursor, total, delta);
        Some(Outcome::Cursor(self.cursor))
    }
}

/// The modeline's text: the mode, the cursor, then every field that is set,
/// separated by two spaces.
#[must_use]
pub fn modeline_text(modeline: &Modeline) -> String {
    let mut parts = Vec::new();
    if let Some(mode) = modeline.mode {
        parts.push(mode_label(mode).to_owned());
    }
    if let Some((row, total)) = modeline.cursor {
        parts.push(format!("{row}/{total}"));
    }
    if let Some(model) = &modeline.model {
        parts.push(model.clone());
    }
    if modeline.swarm {
        parts.push("swarm".to_owned());
    }
    if modeline.plan {
        parts.push("plan".to_owned());
    }
    if let Some((done, total)) = modeline.todos {
        parts.push(format!("todos {done}/{total}"));
    }
    if let Some(path) = &modeline.path {
        parts.push(path.clone());
    }
    if let Some(usage) = &modeline.usage {
        parts.push(usage.clone());
    }
    if let Some(cost) = &modeline.cost {
        parts.push(cost.clone());
    }
    if !modeline.link.is_empty() {
        parts.push(modeline.link.clone());
    }
    parts.join("  ")
}
