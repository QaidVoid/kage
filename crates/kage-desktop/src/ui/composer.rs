//! The prompt composer below the transcript.
//!
//! The toolbar is one 32px-tall row: the plus button and the mode pill on
//! the left, the context ring, the model pill and the send circle on the
//! right. Each pill opens a popover from [`super::pickers`].

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use kage_client::Draft;
use kage_client::wire::{ChangedFiles, NoticeTone, UiCommand};
use kage_client::{Session, TranscriptItem};
use smudge::core::element::{Layer, Placement, Value};
use smudge::core::input::{ClipboardAction, Handled, Key, Modifiers};
use smudge::core::semantics::Role;
use smudge::core::style::Edges;
use smudge::core::theme::ColorValue;
use smudge::core::window::Cursor;
use smudge::image::ImageSource;
use smudge::prelude::*;
use smudge::text::{Editor, TextAreaExt, text_area_document};

use super::StoreCell;
use super::brand;
use super::bridge::{AppState, Flash};
use super::detail::{TodoRow, TodoState, todos_of_call, todos_of_plan};
use super::kage_palette::{
    KAGE_ACCENT, KAGE_ACCENT_BD, KAGE_BG, KAGE_COMPOSER_BG, KAGE_COMPOSER_FOCUS_LINE,
    KAGE_COMPOSER_LINE, KAGE_DONE, KAGE_DONE_BD, KAGE_DONE_SOFT, KAGE_FAINT, KAGE_FILL,
    KAGE_FILL_HOVER, KAGE_HOVER, KAGE_INK, KAGE_INK_STRONG, KAGE_LINE, KAGE_LINE_STRONG,
    KAGE_MUTED, KAGE_OK, KAGE_RAISED, KAGE_SEND_BG, KAGE_SEND_BG_OFF, KAGE_SEND_ICON,
    KAGE_SEND_ICON_OFF, KAGE_SUBTLE, KAGE_WARN, KAGE_WARN_SOFT,
};
use super::pickers::{
    PICKER_MODE, PICKER_MODEL, PICKER_PLUS, PickerState, mode_picker, model_picker, plus_picker,
    toggle_picker,
};
use super::vim::Mode;
use crate::shortcuts::Shortcuts;
use crate::store::Store;
use crate::transport::State;

/// The text the composer shows while it is empty.
pub const COMPOSER_PLACEHOLDER: &str = "Ask kage anything, @ to mention, / for commands";

/// The key hints under the composer.
pub const COMPOSER_HINT: &str = "Enter send  Shift+Enter newline";

/// The context gauge popover's width.
pub const GAUGE_W: f32 = 400.0;

/// The number of cells the context gauge draws.
pub const GAUGE_CELLS: usize = 20;
/// The cell the engine's 80 percent compaction point falls on.
pub const COMPACT_CELL: usize = 16;
/// The fill at which the engine compacts on its own.
pub const COMPACT_AT: f64 = 0.8;

/// The label on the gauge's compact button.
pub const COMPACT_LABEL: &str = "Compact now";
/// The note under the compact button.
pub const COMPACT_NOTE: &str = "The engine compacts on its own at 80%, summarizing older turns.";
/// The label of a chip while swarm mode is on.
pub const SWARM_CHIP: &str = "Swarm";

/// The composer column's maximum width, matching the egui crop's ~768px.
pub const COMPOSER_MAX_WIDTH: f32 = 768.0;

/// The composer card's border while the field is idle: the theme's muted
/// composer line.
pub const COMPOSER_BORDER_IDLE: ColorToken = KAGE_COMPOSER_LINE;

/// The composer card's border while the field holds the keyboard: the
/// theme's accent-tinted composer focus line.
pub const COMPOSER_BORDER_FOCUS: ColorToken = KAGE_COMPOSER_FOCUS_LINE;

/// The composer card's corner radius, the egui composer's 16px.
const COMPOSER_RADIUS: f32 = 16.0;

/// The prompt field's insets inside the card, as the egui composer
/// frames its text region.
const FIELD_INSETS: Edges<f32> = Edges {
    top: 26.0,
    right: 20.0,
    bottom: 4.0,
    left: 20.0,
};

/// The toolbar row's insets under the field.
const TOOLBAR_INSETS: Edges<f32> = Edges {
    top: 6.0,
    right: 8.0,
    bottom: 8.0,
    left: 8.0,
};

/// The prompt field's height floor, as the egui composer sets it.
const FIELD_MIN_H: f32 = 30.0;
/// The part of the window a long prompt fills before it scrolls.
const FIELD_MAX_SHARE: f32 = 0.35;

/// The toolbar's height, the send circle's diameter.
pub const SEND_D: f32 = 32.0;
/// The side of the round plus button.
pub const SQUARE_BTN: f32 = 30.0;
/// The height of the toolbar's pills.
pub const PILL_H: f32 = 30.0;
/// The gap between the toolbar's pills.
pub const TOOLBAR_GAP: f32 = 4.0;

/// How long the first Escape of an Esc-Esc interrupt stays armed.
pub const ESC_WINDOW: Duration = Duration::from_millis(1500);

/// What one Escape press means to the interrupt gesture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscStep {
    /// Open the window and show the hint.
    Arm,
    /// The second press inside the window: interrupt the run.
    Cancel,
    /// Nothing to interrupt: drop the hint.
    Clear,
}

/// Classifies one Escape press against the armed instant. Idle presses
/// only ever clear the hint.
#[must_use]
pub fn esc_step(
    armed: Option<web_time::Instant>,
    now: web_time::Instant,
    running: bool,
) -> EscStep {
    if !running {
        return EscStep::Clear;
    }
    match armed {
        Some(at) if now.duration_since(at) < ESC_WINDOW => EscStep::Cancel,
        _ => EscStep::Arm,
    }
}

/// The placeholder for the composer's state, as the reference phrases it:
/// queueing while a run is in flight, then swarm, then plan, then an open
/// ask, then the default.
#[must_use]
pub fn composer_placeholder(running: bool, swarm: bool, plan: bool, approval: bool) -> String {
    if running {
        "Queue a follow-up, or Ctrl+Enter to steer the running turn".to_owned()
    } else if swarm {
        "Describe work to split across parallel agents...".to_owned()
    } else if plan {
        "Describe what to plan...".to_owned()
    } else if approval {
        "Answer the open request above to keep going".to_owned()
    } else {
        COMPOSER_PLACEHOLDER.to_owned()
    }
}

/// The key hint under the composer for its state.
#[must_use]
pub fn composer_hint(
    enter_sends: bool,
    running: bool,
    steer_available: bool,
    esc_armed: bool,
) -> String {
    if esc_armed {
        return "Press Esc again to interrupt".to_owned();
    }
    if running {
        return match (enter_sends, steer_available) {
            (true, true) => "Enter queue  Ctrl Enter steer  Esc Esc interrupt".to_owned(),
            (true, false) => "Enter queue  Esc Esc interrupt".to_owned(),
            (false, true) => "Ctrl Enter queue  Esc Esc interrupt".to_owned(),
            (false, false) => "Ctrl Enter queue  Esc Esc interrupt".to_owned(),
        };
    }
    if enter_sends {
        "Enter send  Shift+Enter newline".to_owned()
    } else {
        "Ctrl Enter send  Enter newline".to_owned()
    }
}

/// One part of the key hint row: a key cap or a plain word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintPart {
    /// A key cap naming one key chord, drawn with a hairline border.
    Cap(&'static str),
    /// A plain word after the caps, drawn faint.
    Word(&'static str),
    /// A word drawn in the warning tone, as the interrupt hint is.
    Alert(&'static str),
}

/// The hint row's parts for the composer's state, in the egui hint line's
/// order: the key caps and words of the key table, or the interrupt alert.
#[must_use]
pub fn hint_row(
    enter_sends: bool,
    running: bool,
    steer_available: bool,
    esc_armed: bool,
) -> Vec<HintPart> {
    if esc_armed {
        return vec![HintPart::Alert("Press Esc again to interrupt")];
    }
    if !enter_sends {
        return vec![
            HintPart::Cap("Ctrl Enter"),
            HintPart::Word(if running { "queue" } else { "send" }),
            HintPart::Cap("Enter"),
            HintPart::Word("newline"),
        ];
    }
    if running {
        let mut parts = vec![HintPart::Cap("Enter"), HintPart::Word("queue")];
        if steer_available {
            parts.push(HintPart::Cap("Ctrl Enter"));
            parts.push(HintPart::Word("steer"));
        } else {
            parts.push(HintPart::Word("steering not advertised"));
        }
        parts.push(HintPart::Cap("Esc Esc"));
        parts.push(HintPart::Word("interrupt"));
        return parts;
    }
    vec![
        HintPart::Cap("Enter"),
        HintPart::Word("send"),
        HintPart::Cap("Shift Enter"),
        HintPart::Word("newline"),
    ]
}

/// `parts` without the keys that a shortcut of `keys` runs instead of the
/// prompt, and without the word after each of them.
fn without_taken(parts: Vec<HintPart>, keys: &Shortcuts) -> Vec<HintPart> {
    let mut taken = false;
    parts
        .into_iter()
        .filter(|part| {
            taken = match part {
                HintPart::Cap(cap) => keys.has(cap),
                HintPart::Word(_) => taken,
                HintPart::Alert(_) => false,
            };
            !taken
        })
        .collect()
}

/// One key cap of the hint row: a 16px bordered chip around mono text, as
/// the egui hint line draws its caps.
fn hint_cap(text: &'static str) -> Element<Panel> {
    panel()
        .row()
        .height(px(16.0))
        .align_items(Align::Center)
        .padding_xy(Size {
            width: 5.0,
            height: 0.0,
        })
        .margin(px(2.0))
        .border(1.0)
        .border_color(KAGE_LINE)
        .corner_radius(5.0)
        .accessible_label(text)
        .child(
            label(text)
                .font_size(10.0)
                .font_family(FontFamily::Monospace)
                .text_color(KAGE_FAINT),
        )
}

/// One word of the hint row, on the hint's own line, in `tone`.
fn hint_word(text: &'static str, tone: ColorToken) -> Element<Panel> {
    panel()
        .row()
        .height(px(18.0))
        .align_items(Align::Center)
        .accessible_label(text)
        .child(label(text).font_size(11.0).text_color(tone))
}

/// The message that takes the hint row's place for a moment, in the tone
/// it was sent with.
fn flash_line(message: &Flash) -> Element<Panel> {
    let (tone, text) = &**message;
    let color = match tone {
        NoticeTone::Error => ColorToken::ERROR,
        NoticeTone::Warn => KAGE_WARN,
        NoticeTone::Success => ColorToken::SUCCESS,
        NoticeTone::Info => KAGE_MUTED,
    };
    panel()
        .row()
        .min_height(px(18.0))
        .align_items(Align::Center)
        .accessible_label(text.clone())
        .child(label(text.clone()).font_size(11.0).text_color(color))
}

/// The slash command line `text` holds, as its name and arguments.
fn slash_line(text: &str) -> Option<(&str, &str)> {
    let rest = text.trim_start().strip_prefix('/')?;
    Some(match rest.split_once(char::is_whitespace) {
        Some((name, args)) => (name, args.trim()),
        None => (rest, ""),
    })
}

/// The built-in slash command `text` names, as its name and arguments.
///
/// A command with no arguments is a command with empty arguments, so a
/// bare `/goal` names the goal command rather than falling through to
/// the agent.
#[must_use]
pub fn builtin_command(text: &str) -> Option<(&str, &str)> {
    slash_line(text).filter(|(name, _)| is_builtin(name))
}

/// The built-in slash commands, as name, arguments and what they do, ahead
/// of the packages' and the agent's own in the menu.
pub const BUILTIN_ROWS: [(&str, &str, &str); 6] = [
    (
        "swarm",
        "on | off | <task>",
        "Turn swarm mode on or off, or run one task as a swarm",
    ),
    ("plan", "on | off", "Turn plan mode on or off"),
    (
        "goal",
        "<text> | clear",
        "Say what done looks like, and kage works until it is met",
    ),
    ("new", "", "Start a new session"),
    (
        "restore",
        "keep | overwrite",
        "Put back the files the last turn changed",
    ),
    ("redo", "keep | overwrite", "Take back the last restore"),
];

/// Whether `name` is a built-in slash command.
fn is_builtin(name: &str) -> bool {
    BUILTIN_ROWS.iter().any(|(builtin, ..)| *builtin == name)
}

/// Whether the built-in `name` runs in the session on screen. An external
/// agent's session leaves out the file restores, which kage keeps only for
/// its own sessions, so the agent can have commands of those names.
fn runs_here(store: &Store, name: &str) -> bool {
    let external = store.active_external_agent().is_some();
    is_builtin(name) && !(external && matches!(name, "restore" | "redo"))
}

/// The commands of the attached packages under the names they run by here.
/// One that shares a name with a built-in and does not override it goes by
/// its other names, and one without any left is not offered.
fn package_commands(store: &Store) -> Vec<UiCommand> {
    let mut commands = store.package_commands().to_vec();
    commands.retain_mut(|command| {
        command.aliases.retain(|alias| !is_builtin(alias));
        if command.overrides || !is_builtin(&command.name) {
            return true;
        }
        let kept = !command.aliases.is_empty();
        if kept {
            command.name = command.aliases.remove(0);
        }
        kept
    });
    commands
}

/// The package command `text` runs, by the name the package gave it, and
/// its arguments.
fn package_command<'a>(store: &Store, text: &'a str) -> Option<(String, &'a str)> {
    let (name, args) = slash_line(text)?;
    package_commands(store)
        .into_iter()
        .find(|command| command.name == name || command.aliases.iter().any(|alias| alias == name))
        .map(|command| (command.name, args))
}

/// Whether `text` starts with the name of a command that runs here or that
/// the agent takes.
fn names_command(store: &Store, text: &str) -> bool {
    slash_line(text).is_some_and(|(name, _)| {
        package_command(store, text).is_some()
            || slash_commands(store)
                .iter()
                .any(|command| command.name == name)
    })
}

/// Where an offered slash command comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandOrigin {
    /// This client runs it.
    Builtin,
    /// A package of the project runs it.
    Package,
    /// The agent takes it as a prompt.
    Agent,
}

/// One slash command the composer and the palette offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommand {
    /// The name, without the leading slash.
    pub name: String,
    /// The arguments a built-in takes.
    pub arguments: &'static str,
    /// What it does.
    pub detail: String,
    /// Where it comes from.
    pub origin: CommandOrigin,
}

/// Every slash command `store` offers, one per name: the built-ins no
/// package overrides, then the packages' and then the agent's.
#[must_use]
pub fn slash_commands(store: &Store) -> Vec<SlashCommand> {
    let packages = package_commands(store);
    let mut offered: Vec<SlashCommand> = BUILTIN_ROWS
        .iter()
        .filter(|(name, ..)| runs_here(store, name))
        .filter(|(name, ..)| !packages.iter().any(|command| command.name == *name))
        .map(|(name, arguments, does)| SlashCommand {
            name: (*name).to_owned(),
            arguments,
            detail: (*does).to_owned(),
            origin: CommandOrigin::Builtin,
        })
        .collect();
    offered.extend(packages.iter().map(|command| SlashCommand {
        name: command.name.clone(),
        arguments: "",
        detail: command.description.clone(),
        origin: CommandOrigin::Package,
    }));
    for command in store.composer_commands() {
        let text = |key| command.get(key).and_then(serde_json::Value::as_str);
        let Some(name) = text("name") else {
            continue;
        };
        let taken = runs_here(store, name)
            || packages.iter().any(|command| {
                command.name == name || command.aliases.iter().any(|alias| alias == name)
            });
        if !taken {
            offered.push(SlashCommand {
                name: name.to_owned(),
                arguments: "",
                detail: text("description").unwrap_or_default().to_owned(),
                origin: CommandOrigin::Agent,
            });
        }
    }
    offered
}

/// A Lucide icon tinted with a theme token or a computed color, held in a
/// fixed square box.
pub(super) fn icon(
    name: &'static str,
    tint: impl Into<Value<ColorValue>>,
    side: f32,
) -> impl IntoElement {
    let source: Rc<RefCell<Option<ImageSource>>> = Rc::new(RefCell::new(None));
    let make = {
        let source = Rc::clone(&source);
        move || {
            let mut slot = source.borrow_mut();
            let image_source = slot.get_or_insert_with(|| brand::icon_image(name)).clone();
            image(move || image_source.image())
                .tint(tint)
                .width(px(side))
                .height(px(side))
        }
    };
    row()
        .width(px(side))
        .height(px(side))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .child(make())
}

/// Creates a local open flag mirrored from the shared picker signal.
///
/// The flag lives on the pill for `overlay_in` to read. The shared
/// `picker_open` signal stays the single source of truth: a `RenderEffect`
/// copies it into the flag, and a press outside writes `false` back to it.
#[must_use]
fn open_signal_for(picker: RwSignal<Option<&'static str>>, name: &'static str) -> RwSignal<bool> {
    let open = RwSignal::new(false);
    let flag = open.clone();
    let mirror = picker.clone();
    let _ = RenderEffect::new(move || flag.set(mirror.get() == Some(name)));
    let write = picker.clone();
    let flag_write = open.clone();
    let was_open = std::cell::Cell::new(false);
    let _ = RenderEffect::new(move || {
        let now = flag_write.get();
        let was = was_open.replace(now);
        if was && !now && write.read(|picker| *picker == Some(name)) {
            write.set(None);
        }
    });
    open
}

/// Clears the shared picker query as a picker closes, so a reopened
/// picker never keeps the query that closed it. Clearing on the close
/// edge rather than the open one keeps the just-unmounted search field
/// from writing its text back over the clear.
fn clear_query_on_open(picker: &RwSignal<Option<&'static str>>, query: &RwSignal<String>) {
    let watch = picker.clone();
    let clear = query.clone();
    let was_open = std::cell::Cell::new(false);
    let _ = RenderEffect::new(move || {
        let now = watch.get().is_some();
        let was = was_open.replace(now);
        if was && !now {
            clear.set(String::new());
        }
    });
}

/// Mirrors a shared open signal into a local flag that closes on a press
/// outside the overlay, the way [`open_signal_for`] does for a picker.
#[must_use]
pub(crate) fn open_signal_from(shared: RwSignal<bool>) -> RwSignal<bool> {
    let open = RwSignal::new(false);
    let flag = open.clone();
    let mirror = shared.clone();
    let _ = RenderEffect::new(move || flag.set(mirror.get()));
    let write = shared.clone();
    let flag_write = open.clone();
    let was_open = std::cell::Cell::new(false);
    let _ = RenderEffect::new(move || {
        let now = flag_write.get();
        let was = was_open.replace(now);
        if was && !now && write.get() {
            write.set(false);
        }
    });
    open
}

/// A small round pill, centered vertically, in the egui toolbar's style:
/// 30px tall, transparent until hovered, with no border.
fn pill(child: impl IntoElement, accessible: &'static str) -> Element<Panel> {
    panel()
        .row()
        .height(px(PILL_H))
        .gap(Size {
            width: 6.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .padding_xy(Size {
            width: 9.0,
            height: 0.0,
        })
        .corner_radius(PILL_H / 2.0)
        .hover(|patch| patch.background(KAGE_HOVER))
        .role(Role::Button)
        .accessible_label(accessible)
        .child(child)
}

/// Creates a handler for submitting the draft from the composer or shell.
pub(super) fn submit_handler(state: &AppState) -> impl Fn(bool) + use<> {
    let draft = state.draft.clone();
    let lines = state.transcript_lines.clone();
    let rows = state.transcript_rows.clone();
    let store = Rc::clone(&state.store);
    let goal_open = state.goal_dialog_open.clone();
    let swarm_open = state.swarm_dialog_open.clone();
    let welcome = state.welcome_open.clone();
    let reading = state.reading.clone();
    // Sends the draft, or steers the running turn when `steer` is set and
    // the agent advertises it. A package's or a built-in slash command runs
    // instead of prompting, and takes its pastes as text while the images
    // wait for the next prompt. The text stays when
    // nothing took it: while a session opens for an earlier prompt, when a
    // command needs a session that is missing or got arguments it does not
    // take, and when another kage process records the session. The
    // transcript goes to its end to show what was sent.
    move |steer: bool| {
        let mut prompt = draft.get();
        if names_command(&store.borrow(), &prompt.text) {
            prompt.text = kage_client::paste::expand(&prompt.text, &prompt.pastes);
            prompt.pastes.clear();
        }
        let trimmed = prompt.text.trim().to_owned();
        prompt.text.clone_from(&trimmed);
        if draft.is_empty()
            || store.borrow().active_read_only().is_some()
            || !store.borrow_mut().reachable()
        {
            return;
        }
        let mut cleared = true;
        let mut next = Draft::default();
        {
            let mut store = store.borrow_mut();
            if let Some((name, args)) = package_command(&store, &trimmed) {
                next.images = prompt.images;
                store.run_package_command(&name, args);
            } else if let Some((name, args)) =
                builtin_command(&trimmed).filter(|(name, _)| runs_here(&store, name))
            {
                next.images = prompt.images;
                match (name, args) {
                    ("new", _) => {
                        store.show_welcome();
                        welcome.set(true);
                    }
                    _ if store.active_session().is_none() => {
                        store.note(
                            NoticeTone::Info,
                            format!("/{name} needs a session. Open one first"),
                        );
                        cleared = false;
                    }
                    ("plan", "on") => {
                        store.enter_plan();
                    }
                    ("plan", "off") => {
                        store.exit_plan();
                    }
                    ("plan", _) => {
                        if store.plan_on() {
                            store.exit_plan();
                        } else {
                            store.enter_plan();
                        }
                    }
                    ("goal", "") => goal_open.set(true),
                    ("goal", "clear") => store.set_goal(None),
                    ("goal", goal) => store.set_goal(Some(goal)),
                    ("swarm", "off") => {
                        store.set_option("swarm", "off");
                    }
                    ("swarm", "on" | "") => {
                        if store.prefs().confirm_swarm {
                            swarm_open.set(true);
                        } else {
                            store.set_option("swarm", "on");
                        }
                    }
                    ("swarm", task) => {
                        store.set_option("swarm", "on");
                        let _ = store.submit(task);
                    }
                    ("restore" | "redo", args) => {
                        let changed = match args {
                            "" => Some(ChangedFiles::Ask),
                            "keep" => Some(ChangedFiles::Keep),
                            "overwrite" => Some(ChangedFiles::Overwrite),
                            _ => None,
                        };
                        if let Some(changed) = changed {
                            store.restore_files(name == "redo", changed);
                        } else {
                            store.note(
                                NoticeTone::Warn,
                                format!("/{name} takes keep or overwrite, not {args}"),
                            );
                            cleared = false;
                        }
                    }
                    _ => {}
                }
            } else {
                let running = store
                    .active_session()
                    .is_some_and(|session| session.in_flight());
                let steer_ok = store.state().steer_available();
                if store.active_id().is_none() {
                    if store.pending_prompt() {
                        store.note(
                            NoticeTone::Info,
                            "Your session is still opening. Send this once it is open.",
                        );
                        cleared = false;
                    } else {
                        store.open_with_prompt(prompt);
                    }
                } else if store.edits_prompt() {
                    match store.resend(prompt) {
                        Some(earlier) => next = earlier,
                        None => cleared = false,
                    }
                } else if steer && running && steer_ok {
                    // An external session cannot steer, so the text
                    // queues as a plain prompt instead.
                    if store.steer(prompt.clone()).is_err() {
                        let _ = store.submit(prompt);
                    }
                } else {
                    let _ = store.submit(prompt);
                }
            }
            lines.set(super::bridge::transcript_lines_from_store(&store));
            rows.set(super::bridge::transcript_rows_from_store(&store));
        }
        if cleared {
            draft.set(next);
            reading.show_end();
        }
    }
}

/// Puts vim into insert mode when the prompt gets the keyboard by another way
/// than vim's own keys, such as a click.
fn type_with_vim(state: &AppState) -> impl Fn(bool) + use<> {
    let (machine, mode) = (Rc::clone(&state.vim), state.vim_mode.clone());
    move |focused| {
        if focused {
            machine.borrow_mut().set_mode(Mode::Insert);
            mode.set(Mode::Insert);
        }
    }
}

/// Moves the caret a line up, or down, and reports whether there was none to
/// move to, which leaves the caret where it was.
fn on_last_line(editor: &Editor, up: bool) -> bool {
    let line = || editor.cursor_geometry(1.0).map(|caret| caret.y0);
    let (caret, before) = (editor.caret_range(), line());
    if up {
        editor.move_up();
    } else {
        editor.move_down();
    }
    let stays = line() == before;
    if stays {
        editor.set_caret_range(caret);
    }
    stays
}

/// Builds the composer: a progress chip, the bordered prompt box with its
/// toolbar, and the key hint strip. The column is centered in the chat pane
/// and never wider than [`COMPOSER_MAX_WIDTH`].
#[must_use]
pub fn composer(state: &AppState) -> impl IntoElement {
    let text = state.composer_text.clone();
    let rows = state.transcript_rows.clone();
    let store = Rc::clone(&state.store);
    state.draft.keep(&store, {
        let (rows, active) = (rows.clone(), state.active_session.clone());
        move || {
            rows.with(|_| ());
            active.with(|_| ());
        }
    });

    let send = Rc::new(submit_handler(state));

    let placeholder_store = Rc::clone(&store);
    let placeholder_rows = rows.clone();
    let placeholder = move || {
        let _ = placeholder_rows.get();
        let data = placeholder_store.borrow();
        if let Some(reason) = data.active_read_only() {
            return reason.to_owned();
        }
        let running = data
            .active_session()
            .is_some_and(|session| session.in_flight());
        let approval = !data.active_asks().is_empty();
        composer_placeholder(running, data.swarm_on(), data.plan_on(), approval)
    };

    let input_send = Rc::clone(&send);
    let input_store = Rc::clone(&store);
    let shortcuts = state.shortcuts();
    let refresh_modes = rows.clone();
    let draft = state.draft.clone();
    let (menu, reading) = (state.menu.clone(), state.reading.clone());
    menu.ask(state);
    let input = text_area_document(text.clone())
        .selection(draft.caret.clone())
        .focus_target(&state.composer_focus)
        .placeholder(placeholder)
        .min_height(px(FIELD_MIN_H))
        .max_height(|| {
            let window = smudge::core::window::size().height;
            px((window * FIELD_MAX_SHARE).max(FIELD_MIN_H * 2.0))
        })
        .on_editor_key(move |editor, event| {
            if !event.pressed {
                return Handled::No;
            }
            if menu.key(event) == Handled::Yes || reading.page_key(event) == Handled::Yes {
                return Handled::Yes;
            }
            let modifiers = event.modifiers;
            let up = event.key == Key::ArrowUp;
            if modifiers == Modifiers::default() && (up || event.key == Key::ArrowDown) {
                if !on_last_line(editor, up) {
                    return Handled::Yes;
                }
                let sent = input_store.borrow().sent_prompts();
                let recalled = draft.recall(&sent, up);
                if recalled {
                    menu.close();
                }
                return if recalled { Handled::Yes } else { Handled::No };
            }
            if ClipboardAction::from_key(event) == Some(ClipboardAction::Paste) && !event.repeat {
                draft.paste_image(&input_store);
                return Handled::No;
            }
            let secondary = modifiers.control || modifiers.meta;
            let undo = matches!(&event.key, Key::Character(key) if key.eq_ignore_ascii_case("z"));
            if undo && secondary && !modifiers.shift && !modifiers.alt {
                draft.undo(editor, &input_store);
                return Handled::Yes;
            }
            if event.key == Key::Tab && modifiers.shift && !secondary && !modifiers.alt {
                if !event.repeat {
                    shortcuts.run("cycle-mode");
                    refresh_modes.set(super::bridge::transcript_rows_from_store(
                        &input_store.borrow(),
                    ));
                }
                return Handled::Yes;
            }
            if event.key != Key::Enter || modifiers.shift || modifiers.alt {
                return Handled::No;
            }
            let enter_sends = input_store.borrow().prefs().enter_sends;
            if secondary || enter_sends {
                if !event.repeat {
                    input_send(secondary && enter_sends);
                }
                return Handled::Yes;
            }
            Handled::No
        });

    let input = if state.vim_keys() {
        input
    } else {
        input.autofocus()
    };

    // The progress chip reads the newest todo list, or the session plan when
    // it has no todo call.
    let progress_store = Rc::clone(&store);
    let progress_rows = rows.clone();
    let progress_text = move || {
        let _ = progress_rows.get();
        let data = progress_store.borrow();
        let session = data.active_session()?;
        let (done, total) = latest_todos(session).map_or((0, 0), |todos| todo_counts(&todos));
        progress_chip_text(done, total)
    };
    let progress_when = progress_text.clone();
    let goal_store = Rc::clone(&store);
    let goal_rows = rows.clone();
    let goal_text = move || {
        let _ = goal_rows.get();
        goal_store.borrow().goal()
    };
    let progress_open = RwSignal::new(false);
    let checklist_store = Rc::clone(&store);
    let checklist_rows = rows.clone();
    let checklist_todos = move || {
        let _ = checklist_rows.get();
        checklist_store
            .borrow()
            .active_session()
            .and_then(latest_todos)
            .unwrap_or_default()
    };

    // The toolbar's labels read the store on each refresh, like the progress
    // chip, so a permission or model change shows without a rebuild.
    let mode_store = Rc::clone(&store);
    let mode_rows = rows.clone();
    let mode_text = move || {
        let _ = mode_rows.get();
        let data = mode_store.borrow();
        super::pickers::mode_pill_label(
            data.composer_option("mode").as_ref(),
            data.permission_mode().as_deref(),
        )
    };
    let tint_store = Rc::clone(&store);
    let tint_rows = rows.clone();
    let mode_value = move || {
        let _ = tint_rows.get();
        tint_store.borrow().permission_mode().unwrap_or_default()
    };
    let mode_tint = {
        let mode_value = mode_value.clone();
        move || ColorValue::from(super::pickers::mode_ink(&mode_value()).unwrap_or(KAGE_MUTED))
    };
    let model_store = Rc::clone(&store);
    let model_rows = rows.clone();
    let model_text = move || {
        let _ = model_rows.get();
        let data = model_store.borrow();
        let catalog = data.models();
        let thinking = data
            .composer_option("thinking")
            .map(|option| option.current_value);
        super::pickers::model_pill_label(
            data.composer_option("model").as_ref(),
            catalog,
            thinking.as_deref(),
        )
    };
    let cost_store = Rc::clone(&store);
    let cost_rows = rows.clone();
    let cost_text = move || {
        let _ = cost_rows.get();
        let fill = cost_store
            .borrow()
            .active_session()
            .map_or(0.0, |session| session.usage.fill());
        cost_gauge_label(fill)
    };

    // The gauge hangs off its ring. A local flag mirrors the shared signal
    // so a press outside the card closes it, as a picker's flag does.
    let gauge_open = open_signal_from(state.gauge_open.clone());
    let fuel_store = {
        let store = Rc::clone(&store);
        let rows = rows.clone();
        move || {
            let _ = rows.get();
            store.borrow().prefs().fuel
        }
    };
    let gauge_view_store = Rc::clone(&store);
    let gauge_view_rows = rows.clone();
    let gauge_view = move || gauge_view(&gauge_view_store, &gauge_view_rows).into_any();

    let picker = state.picker_open.clone();
    let query = state.picker_query.clone();

    // Each pill toggles its own picker by writing one shared signal, so a
    // second pill switches the menu rather than stacking two of them.
    let plus_state = picker.clone();
    let plus_query = query.clone();
    let plus_toggle = move || {
        let next = toggle_picker(plus_state.get(), PICKER_PLUS);
        plus_state.set(next);
        plus_query.set(String::new());
    };
    let mode_state = picker.clone();
    let mode_query = query.clone();
    let mode_toggle = move || {
        let next = toggle_picker(mode_state.get(), PICKER_MODE);
        mode_state.set(next);
        mode_query.set(String::new());
    };
    let model_state = picker.clone();
    let model_query = query.clone();
    let model_toggle = move || {
        let next = toggle_picker(model_state.get(), PICKER_MODEL);
        model_state.set(next);
        model_query.set(String::new());
    };

    // The picker handles and one local open flag per pill. Each overlay
    // hangs off its own pill, so `Above` and `AboveEnd` anchor the card to
    // the pill rather than to a zero-sized panel at the window's root.
    let handles = PickerState::of(state);

    clear_query_on_open(&picker, &query);

    let plus_open = open_signal_for(picker.clone(), PICKER_PLUS);
    let plus_close = plus_open.clone();
    let plus_handles = handles.clone();
    let plus_view = move || plus_picker(&plus_handles, plus_close.clone()).into_any();

    let mode_open = open_signal_for(picker.clone(), PICKER_MODE);
    let mode_close = mode_open.clone();
    let mode_handles = handles.clone();
    let mode_view = move || mode_picker(&mode_handles, mode_close.clone()).into_any();

    let model_open = open_signal_for(picker.clone(), PICKER_MODEL);
    let model_close = model_open.clone();
    let model_handles = handles.clone();
    let model_view = move || model_picker(&model_handles, model_close.clone()).into_any();

    let button_send = Rc::clone(&send);
    let button_store = Rc::clone(&store);
    let button_rows = rows.clone();
    let button_running = {
        let store = button_store.clone();
        let rows = button_rows.clone();
        move || {
            let _ = rows.get();
            store
                .borrow()
                .active_session()
                .is_some_and(|session| session.in_flight())
        }
    };
    let button_empty = {
        let draft = state.draft.clone();
        let store = button_store.clone();
        let rows = button_rows.clone();
        move || {
            let _ = rows.get();
            draft.is_empty() || store.borrow().active_read_only().is_some()
        }
    };
    let stop_running = button_running.clone();
    let stop_empty = button_empty.clone();
    let stop_store = Rc::clone(&store);
    let send_running = button_running.clone();
    let send_empty = button_empty.clone();

    // The border names the card's state, as the egui composer does: plan,
    // then swarm, then focus, then rest.
    let focused = RwSignal::new(false);
    let border = {
        let focused = focused.clone();
        let store = Rc::clone(&store);
        let tick = rows.clone();
        move || {
            let _ = tick.get();
            let data = store.borrow();
            let token = if data.plan_on() {
                KAGE_ACCENT_BD
            } else if data.swarm_on() {
                KAGE_DONE_BD
            } else if focused.get() {
                COMPOSER_BORDER_FOCUS
            } else {
                COMPOSER_BORDER_IDLE
            };
            ColorValue::from(token)
        }
    };

    // The pills light while hovered or open, as the egui toolbar's do.
    let mode_lit = mode_open.clone();
    let model_lit = model_open.clone();

    // The context ring warms to the warning tone at the engine's compaction
    // point, as the egui ring does.
    let ring_tint = {
        let store = Rc::clone(&store);
        let tick = rows.clone();
        move || {
            let _ = tick.get();
            let data = store.borrow();
            let fill = data
                .active_session()
                .map_or(0.0, |session| session.usage.fill());
            ColorValue::from(if compacts_soon(fill) {
                KAGE_WARN
            } else {
                KAGE_ACCENT
            })
        }
    };

    // The send circle colors by its draft: the interrupt square while a run
    // is in flight over an empty field, the dim arrow over an empty draft or
    // a read-only session, and the accent circle over text.
    let send_bg = {
        let running = stop_running.clone();
        let empty = send_empty.clone();
        move || {
            if running() && empty() {
                ColorValue::from(KAGE_FILL_HOVER)
            } else if empty() {
                ColorValue::from(KAGE_SEND_BG_OFF)
            } else {
                ColorValue::from(KAGE_SEND_BG)
            }
        }
    };

    let toolbar = row()
        .width(pct(100.0))
        .height(px(SEND_D))
        .gap(Size {
            width: TOOLBAR_GAP,
            height: 0.0,
        })
        .align_items(Align::Center)
        .child(
            panel()
                .width(px(SQUARE_BTN))
                .height(px(SQUARE_BTN))
                .align_items(Align::Center)
                .justify_content(Justify::Center)
                .corner_radius(SQUARE_BTN / 2.0)
                .hover(|patch| patch.background(KAGE_HOVER))
                .activate_on_keys()
                .role(Role::Button)
                .accessible_label("Attach")
                .child(icon("plus", KAGE_MUTED, 16.0))
                .cursor(Cursor::Pointer)
                .on_press(plus_toggle.clone())
                .overlay_in(Layer::Popup, plus_open, Placement::Above, plus_view),
        )
        .child(
            panel()
                .row()
                .height(px(PILL_H))
                .gap(Size {
                    width: 6.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .padding_xy(Size {
                    width: 9.0,
                    height: 0.0,
                })
                .background(move || {
                    if mode_lit.get() {
                        ColorValue::from(KAGE_HOVER)
                    } else {
                        ColorValue::from(Color::rgba(0, 0, 0, 0))
                    }
                })
                .corner_radius(PILL_H / 2.0)
                .hover(|patch| patch.background(KAGE_HOVER))
                .activate_on_keys()
                .role(Role::Button)
                .accessible_label("Permission mode")
                .child(
                    for_each(
                        move || vec![mode_value()],
                        String::clone,
                        |mode| {
                            let ink = super::pickers::mode_ink(&mode).unwrap_or(KAGE_MUTED);
                            row()
                                .gap(Size {
                                    width: 6.0,
                                    height: 0.0,
                                })
                                .align_items(Align::Center)
                                .child(icon(super::pickers::mode_icon_name(&mode), ink, 14.0))
                        },
                    )
                    .row(),
                )
                .child(
                    label(mode_text)
                        .font_size(13.0)
                        .text_color(mode_tint)
                        .max_lines(Some(1)),
                )
                .child(icon("chevron-down", KAGE_MUTED, 12.0))
                .cursor(Cursor::Pointer)
                .on_press(mode_toggle.clone())
                .overlay_in(Layer::Popup, mode_open, Placement::Above, mode_view),
        )
        .child(spacer().grow(1.0))
        .child(
            panel()
                .row()
                .height(px(PILL_H))
                .gap(Size {
                    width: 6.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .padding_xy(Size {
                    width: 6.0,
                    height: 0.0,
                })
                .corner_radius(PILL_H / 2.0)
                .hover(|patch| patch.background(KAGE_HOVER))
                .hidden({
                    let store = Rc::clone(&store);
                    let rows = rows.clone();
                    move || {
                        let _ = rows.get();
                        store.borrow().active_session().is_none()
                    }
                })
                .role(Role::Button)
                .accessible_label("Context")
                .disabled({
                    let fuel = fuel_store.clone();
                    move || !fuel()
                })
                .activate_on_keys()
                .child(icon("circle", ring_tint, 16.0))
                .child(
                    label(cost_text)
                        .font_size(11.0)
                        .font_family(FontFamily::Monospace)
                        .text_color(KAGE_FAINT),
                )
                .cursor(Cursor::Pointer)
                .on_press({
                    let gauge = gauge_open.clone();
                    move || gauge.set(!gauge.get())
                })
                .overlay_in(
                    Layer::Popup,
                    gauge_open.clone(),
                    Placement::AboveEnd,
                    gauge_view,
                ),
        )
        .child(
            pill(
                row()
                    .gap(Size {
                        width: 4.0,
                        height: 0.0,
                    })
                    .align_items(Align::Center)
                    .child(
                        label(model_text)
                            .font_size(13.0)
                            .text_color(KAGE_MUTED)
                            .max_lines(Some(1)),
                    )
                    .child(icon("chevron-down", KAGE_MUTED, 12.0)),
                "Model",
            )
            .background(move || {
                if model_lit.get() {
                    ColorValue::from(KAGE_HOVER)
                } else {
                    ColorValue::from(Color::rgba(0, 0, 0, 0))
                }
            })
            .cursor(Cursor::Pointer)
            .on_press(model_toggle.clone())
            .activate_on_keys()
            .overlay_in(Layer::Popup, model_open, Placement::AboveEnd, model_view),
        )
        .child(
            panel()
                .width(px(SEND_D))
                .height(px(SEND_D))
                .shrink(0.0)
                .align_items(Align::Center)
                .justify_content(Justify::Center)
                .background(send_bg)
                .corner_radius(SEND_D / 2.0)
                .activate_on_keys()
                .role(smudge::core::semantics::Role::Button)
                .accessible_label("Send or interrupt")
                .child(show(move || stop_running() && stop_empty(), {
                    let store = Rc::clone(&stop_store);
                    move || {
                        panel()
                            .width(px(14.0))
                            .height(px(14.0))
                            .activate_on_keys()
                            .accessible_label("Interrupt")
                            .child(icon("pause", KAGE_INK, 14.0))
                            .cursor(Cursor::Pointer)
                            .on_press({
                                let store = Rc::clone(&store);
                                move || {
                                    store.borrow_mut().cancel();
                                }
                            })
                            .into_any()
                    }
                }))
                .child(show(
                    {
                        let running = send_running.clone();
                        let empty = send_empty.clone();
                        move || !(running() && empty())
                    },
                    {
                        let empty = send_empty.clone();
                        move || {
                            let empty = empty.clone();
                            icon(
                                "arrow-up",
                                move || {
                                    ColorValue::from(if empty() {
                                        KAGE_SEND_ICON_OFF
                                    } else {
                                        KAGE_SEND_ICON
                                    })
                                },
                                14.0,
                            )
                            .into_any()
                        }
                    },
                ))
                .cursor(Cursor::Pointer)
                .on_press(move || button_send(false)),
        );

    let hint_store = Rc::clone(&store);
    let hint_rows = rows.clone();
    let hint_armed = state.esc_armed.clone();
    let hint_flash = state.flash.clone();
    let hint_connect = state.connect.clone();
    let hint_keys = state.keys.clone();
    let hint_parts = move || {
        if hint_flash.get().is_some() {
            return Vec::new();
        }
        if let Some(lost) = lost_link(&hint_connect.get()) {
            return vec![HintPart::Alert(lost)];
        }
        let _ = hint_rows.get();
        let data = hint_store.borrow();
        let running = data
            .active_session()
            .is_some_and(|session| session.in_flight());
        let steer_available = data.state().steer_available();
        let enter_sends = data.prefs().enter_sends;
        let armed = hint_armed.get().is_some_and(|at| at.elapsed() < ESC_WINDOW);
        let parts = hint_row(enter_sends, running, steer_available, armed);
        hint_keys.with(|keys| without_taken(parts, keys))
    };

    column()
        .width(pct(100.0))
        .align_items(Align::Center)
        .gap(Size {
            width: 0.0,
            height: 6.0,
        })
        .child(
            column()
                .width(pct(100.0))
                .max_width(px(COMPOSER_MAX_WIDTH))
                .align_items(Align::Start)
                .child(active_chips(state, &rows))
                .child(super::queue::queue_view(
                    &state.store,
                    state.engine_tick.clone(),
                    &state.reading,
                ))
                .child(state.draft.edit_view(&state.store, rows.clone()))
                .child(state.draft.files_view())
                .child(state.draft.images_view())
                .child(show(
                    {
                        let goal = goal_text.clone();
                        move || progress_when().is_some() || goal().is_some()
                    },
                    {
                        let progress_text = progress_text.clone();
                        let open = progress_open.clone();
                        let goal_open = state.goal_dialog_open.clone();
                        move || {
                            let progress_when = progress_text.clone();
                            let goal_when = goal_text.clone();
                            let progress_text = progress_text.clone();
                            let open = open.clone();
                            let checklist_todos = checklist_todos.clone();
                            let goal_text = goal_text.clone();
                            let goal_open = goal_open.clone();
                            above_card(
                                row()
                                    .gap(Size {
                                        width: 6.0,
                                        height: 0.0,
                                    })
                                    .child(show(
                                        move || progress_when().is_some(),
                                        move || {
                                            progress_chip(
                                                progress_text.clone(),
                                                open.clone(),
                                                checklist_todos.clone(),
                                            )
                                        },
                                    ))
                                    .child(show(
                                        move || goal_when().is_some(),
                                        move || goal_chip(goal_text.clone(), goal_open.clone()),
                                    )),
                            )
                        }
                    },
                ))
                .child(
                    panel()
                        .column()
                        .width(pct(100.0))
                        .background(KAGE_COMPOSER_BG)
                        .border(1.0)
                        .border_color(border)
                        .corner_radius(COMPOSER_RADIUS)
                        .on_focus_within(move |inside| focused.set(inside))
                        .child(state.menu.view())
                        .child(
                            panel()
                                .column()
                                .padding_edges(FIELD_INSETS)
                                .on_focus_within(type_with_vim(state))
                                .child(input),
                        )
                        .child(panel().row().padding_edges(TOOLBAR_INSETS).child(toolbar)),
                )
                .child(
                    row()
                        .width(pct(100.0))
                        .align_items(Align::Center)
                        .padding_edges(Edges {
                            top: 0.0,
                            right: 6.0,
                            bottom: 0.0,
                            left: 6.0,
                        })
                        .child(for_each(
                            {
                                let flash = state.flash.clone();
                                move || flash.get().into_iter().collect::<Vec<_>>()
                            },
                            |message: &Flash| format!("{message:?}"),
                            |message: Flash| flash_line(&message),
                        ))
                        .child(for_each(
                            hint_parts,
                            |part: &HintPart| format!("{part:?}"),
                            |part: HintPart| match part {
                                HintPart::Cap(text) => hint_cap(text).into_any(),
                                HintPart::Word(text) => hint_word(text, KAGE_FAINT).into_any(),
                                HintPart::Alert(text) => hint_word(text, KAGE_WARN).into_any(),
                            },
                        )),
                ),
        )
}

/// What the line under the prompt says while nothing typed can reach kage.
fn lost_link(link: &State) -> Option<&'static str> {
    match link {
        State::Connected | State::Connecting => None,
        State::Reconnecting { .. } => Some("kage is not connected. Trying again\u{2026}"),
        State::Refused(_) | State::Closed => {
            Some("kage is not connected. Look at Connection in Settings.")
        }
    }
}

/// The text of the progress chip, or none while the session keeps no todo
/// list.
#[must_use]
pub fn progress_chip_text(done: usize, total: usize) -> Option<String> {
    (total > 0).then(|| format!("Progress {done}/{total}"))
}

/// The model name beside the gauge, empty when the store names none.
#[must_use]
pub fn model_name_label(current: Option<&str>) -> String {
    current
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or_default()
        .to_owned()
}

/// The context fill fraction, zero when no window was reported.
#[must_use]
pub fn fill_fraction(used: u64, size: u64) -> f64 {
    if size == 0 {
        0.0
    } else {
        #[allow(clippy::cast_precision_loss)]
        let used = used as f64;
        #[allow(clippy::cast_precision_loss)]
        let size = size as f64;
        (used / size).clamp(0.0, 1.0)
    }
}

/// The fill as a whole percent.
#[must_use]
pub fn fill_percent(used: u64, size: u64) -> i64 {
    (fill_fraction(used, size) * 100.0).round() as i64
}

/// The twenty gauge cells and whether each is lit at `fill`.
#[must_use]
pub fn gauge_cells(fill: f64) -> Vec<(usize, bool)> {
    (0..GAUGE_CELLS)
        .map(|cell| {
            let mid = (cell as f64 + 0.5) / GAUGE_CELLS as f64;
            (cell, mid <= fill)
        })
        .collect()
}

/// Whether the fill reached the engine's compaction point.
#[must_use]
pub fn compacts_soon(fill: f64) -> bool {
    fill >= COMPACT_AT
}

/// Tokens in the same short form the old shell used: 1.2k, 3.4M.
#[must_use]
pub fn tokens(used: u64) -> String {
    if used >= 1_000_000 {
        #[allow(clippy::cast_precision_loss)]
        let amount = used as f64 / 1_000_000.0;
        format!("{amount:.1}M")
    } else if used >= 1_000 {
        #[allow(clippy::cast_precision_loss)]
        let amount = used as f64 / 1_000.0;
        format!("{amount:.1}k")
    } else {
        used.to_string()
    }
}

/// One row of gauge statistics: a label and its value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GaugeStat {
    pub label: &'static str,
    pub value: String,
}

/// The stats the gauge shows, three to a row: spent, model, turns,
/// messages and, when the agent reported totals, the input/output/cache
/// token counts and the share of the prompt the provider served from its
/// cache.
#[must_use]
pub fn gauge_stats(
    turns: usize,
    messages: usize,
    cost: Option<String>,
    model: Option<String>,
    totals: Option<kage_client::wire::UsageTokens>,
) -> Vec<GaugeStat> {
    let mut stats = vec![
        GaugeStat {
            label: "Spent",
            value: cost.unwrap_or_else(|| "unknown".to_owned()),
        },
        GaugeStat {
            label: "Model",
            value: model.unwrap_or_else(|| "unknown".to_owned()),
        },
        GaugeStat {
            label: "Turns",
            value: turns.to_string(),
        },
        GaugeStat {
            label: "Messages",
            value: messages.to_string(),
        },
    ];
    if let Some(totals) = totals {
        let prompt = totals.input + totals.cache_read + totals.cache_write;
        let hits = if prompt == 0 {
            "none".to_owned()
        } else {
            #[allow(clippy::cast_precision_loss)]
            let read = totals.cache_read as f64;
            #[allow(clippy::cast_precision_loss)]
            let prompt = prompt as f64;
            format!("{:.0}%", read * 100.0 / prompt)
        };
        stats.push(GaugeStat {
            label: "Input",
            value: tokens(totals.input),
        });
        stats.push(GaugeStat {
            label: "Output",
            value: tokens(totals.output),
        });
        stats.push(GaugeStat {
            label: "Cache read",
            value: tokens(totals.cache_read),
        });
        stats.push(GaugeStat {
            label: "Cache write",
            value: tokens(totals.cache_write),
        });
        stats.push(GaugeStat {
            label: "Cache hits",
            value: hits,
        });
    }
    stats
}

/// The context gauge's percentage, clamped to its window.
#[must_use]
pub fn cost_gauge_label(fill: f64) -> String {
    let fill = if fill.is_nan() {
        0.0
    } else {
        fill.clamp(0.0, 1.0)
    };
    format!("{:.0}%", fill * 100.0)
}

/// The newest todo list of a session: its last todo call's, else the
/// session plan's.
fn latest_todos(session: &Session) -> Option<Vec<TodoRow>> {
    let from_call = session.items.iter().rev().find_map(|item| match item {
        TranscriptItem::ToolCall(call) => todos_of_call(call).filter(|todos| !todos.is_empty()),
        _ => None,
    });
    from_call
        .or_else(|| Some(todos_of_plan(session.plan.as_deref()?)))
        .filter(|todos| !todos.is_empty())
}

/// How many of `todos` are done, and how many there are.
fn todo_counts(todos: &[TodoRow]) -> (usize, usize) {
    let done = todos
        .iter()
        .filter(|todo| todo.state == TodoState::Done)
        .count();
    (done, todos.len())
}

/// The width of the progress chip's mini bar.
const TODO_BAR_W: f32 = 36.0;

/// The most width the goal pill takes.
const GOAL_CHIP_W: f32 = 420.0;

/// The progress pill over the composer: the count, a mini bar of the done
/// share, and a press that opens the checklist of `todos` in a popup above
/// it, over the transcript rather than pushing it up. The checklist closes
/// when the pill goes, so a later pill does not open with it.
fn progress_chip(
    text: impl Fn() -> Option<String> + Clone + 'static,
    open: RwSignal<bool>,
    todos: impl Fn() -> Vec<TodoRow> + Clone + 'static,
) -> Element<Panel> {
    Owner::on_cleanup({
        let open = open.clone();
        move || open.set(false)
    });
    let share = {
        let text = text.clone();
        move || {
            let fraction = text()
                .and_then(|text| {
                    let (done, total) = text.rsplit_once(' ')?.1.split_once('/')?;
                    let done: f32 = done.parse().ok()?;
                    let total: f32 = total.parse().ok()?;
                    (total > 0.0).then(|| done / total)
                })
                .unwrap_or(0.0);
            px(TODO_BAR_W * fraction)
        }
    };
    let toggle = open.clone();
    let shown = open.clone();
    row().child(
        panel()
            .row()
            .gap(Size {
                width: 6.0,
                height: 0.0,
            })
            .align_items(Align::Center)
            .padding_xy(Size {
                width: 10.0,
                height: 4.0,
            })
            .background(ColorToken::SURFACE)
            .border(1.0)
            .border_color(move || {
                ColorValue::from(if open.get() {
                    KAGE_LINE_STRONG
                } else {
                    ColorToken::BORDER
                })
            })
            .corner_radius(12.0)
            .hover(|patch| patch.background(KAGE_HOVER))
            .role(Role::Button)
            .accessible_label("Show progress")
            .activate_on_keys()
            .cursor(Cursor::Pointer)
            .on_press(move || toggle.update(|open| *open = !*open))
            .overlay_in(Layer::Popup, shown, Placement::Above, move || {
                above_card(progress_card(todos.clone())).into_any()
            })
            .child(icon("list-todo", ColorToken::ACCENT, 14.0))
            .child(label(move || text().unwrap_or_default()).font_size(12.0))
            .child(
                row()
                    .width(px(TODO_BAR_W))
                    .height(px(4.0))
                    .background(KAGE_FILL_HOVER)
                    .corner_radius(2.0)
                    .child(
                        panel()
                            .width(share)
                            .height(pct(100.0))
                            .background(KAGE_OK)
                            .corner_radius(2.0),
                    ),
            ),
    )
}

/// The goal pill beside the progress pill: what the session works toward,
/// on one line. A press opens it to read, change or clear.
fn goal_chip(goal: impl Fn() -> Option<String> + 'static, open: RwSignal<bool>) -> Element<Panel> {
    panel()
        .row()
        .gap(Size {
            width: 6.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .padding_xy(Size {
            width: 10.0,
            height: 4.0,
        })
        .max_width(px(GOAL_CHIP_W))
        .background(ColorToken::SURFACE)
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .corner_radius(12.0)
        .hover(|patch| patch.background(KAGE_HOVER))
        .role(Role::Button)
        .accessible_label("Show the goal")
        .activate_on_keys()
        .cursor(Cursor::Pointer)
        .on_press(move || open.set(true))
        .child(icon("target", ColorToken::ACCENT, 14.0))
        .child(
            label(move || format!("Goal: {}", goal().unwrap_or_default()))
                .font_size(12.0)
                .max_lines(Some(1))
                .min_width(px(0.0))
                .shrink(1.0),
        )
}

/// The checklist the progress chip opens: the session's newest todos in a
/// raised card above the chip.
fn progress_card(todos: impl Fn() -> Vec<TodoRow> + 'static) -> Element<Slot> {
    for_each(
        move || vec![todos()],
        |todos| format!("{todos:?}"),
        |todos: Vec<TodoRow>| {
            panel()
                .column()
                .width(px(PROGRESS_CARD_W))
                .max_width(pct(100.0))
                .background(KAGE_RAISED)
                .border(1.0)
                .border_color(KAGE_LINE)
                .corner_radius(12.0)
                .clip(true)
                .child(super::detail::todo_checklist(&todos))
        },
    )
    .column()
}

/// The width of the progress chip's checklist card.
const PROGRESS_CARD_W: f32 = 420.0;

/// One active-mode chip, in the egui shell's tones: a 26px pill on the
/// mode's soft tint with its icon, label and tone-colored text, that
/// turns the mode off when pressed.
fn mode_chip(
    label_text: &'static str,
    glyph: &'static str,
    tip: &'static str,
    off: impl Fn() + 'static,
    tone: ColorToken,
    surface: ColorToken,
) -> Element<Panel> {
    panel()
        .row()
        .height(px(26.0))
        .gap(Size {
            width: 5.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .padding_xy(Size {
            width: 9.0,
            height: 0.0,
        })
        .background(surface)
        .corner_radius(13.0)
        .activate_on_keys()
        .accessible_label(tip)
        .child(icon(glyph, tone, 12.0))
        .child(
            label(label_text)
                .font_size(12.0)
                .font_weight(600)
                .text_color(tone),
        )
        .cursor(Cursor::Pointer)
        .on_press(off)
}

/// The compact pill: shown once the context fill reaches the engine's
/// compaction point, so it does not sit on an empty composer.
#[must_use]
pub fn compact_visible(fill: f64, running: bool) -> bool {
    !running && compacts_soon(fill)
}

/// The compact pill's label.
#[must_use]
pub fn compact_pill_label() -> &'static str {
    "Compact"
}

/// The chips above the composer: a compact pill once the context is high,
/// then Swarm while that mode is active.
#[must_use]
pub fn active_chips(
    state: &AppState,
    rows: &RwSignal<Vec<super::bridge::TranscriptRow>>,
) -> AnyElement {
    let store = Rc::clone(&state.store);
    let refresh = rows.clone();

    // The store has no signal for swarm, so the transcript rows
    // signal is the refresh tick: every mutation that can change a chip
    // refreshes it, and the condition below re-reads the store on that tick.
    let condition_store = Rc::clone(&store);
    let condition_rows = refresh.clone();
    let changed = move || {
        let _ = condition_rows.get();
        let data = condition_store.borrow();
        let fill = data
            .active_session()
            .map_or(0.0, |session| session.usage.fill());
        let running = data
            .active_session()
            .is_some_and(|session| session.in_flight());
        compact_visible(fill, running) || data.swarm_on()
    };
    let build_store = Rc::clone(&store);
    let build = move || {
        let data = build_store.borrow();
        let fill = data
            .active_session()
            .map_or(0.0, |session| session.usage.fill());
        let running = data
            .active_session()
            .is_some_and(|session| session.in_flight());
        let swarm = data.swarm_on();
        drop(data);

        let mut line = row().gap(Size {
            width: 6.0,
            height: 0.0,
        });
        if compact_visible(fill, running) {
            let compact_store = Rc::clone(&build_store);
            line = line.child(mode_chip(
                compact_pill_label(),
                "layers",
                "Compact the context",
                move || {
                    compact_store.borrow_mut().compact();
                },
                KAGE_WARN,
                KAGE_WARN_SOFT,
            ));
        }
        if swarm {
            let swarm_store = Rc::clone(&build_store);
            line = line.child(mode_chip(
                SWARM_CHIP,
                "waypoints",
                "Turn swarm mode off",
                move || {
                    swarm_store.borrow_mut().set_option("swarm", "off");
                },
                KAGE_DONE,
                KAGE_DONE_SOFT,
            ));
        }
        above_card(line)
    };
    show(changed, build).into_any()
}

/// `child` on its own line over the composer card, with the gap under it.
/// The gap travels with the line, so a line that is not shown leaves none.
pub(super) fn above_card(child: impl IntoElement) -> Element<Panel> {
    column()
        .padding_edges(smudge::core::style::Edges {
            top: 0.0,
            right: 0.0,
            bottom: 6.0,
            left: 0.0,
        })
        .child(child)
}

/// The context gauge popover: twenty usage cells, honest token and cost
/// stats, and a Compact now button. When the agent sent no usage the cells
/// are all dark and the stats say `unknown` instead of a fabricated zero.
#[must_use]
pub fn gauge_view(
    store: &Rc<StoreCell>,
    rows: &RwSignal<Vec<super::bridge::TranscriptRow>>,
) -> Element<Slot> {
    let (read, rows) = (Rc::clone(store), rows.clone());
    let store = Rc::clone(store);
    for_each(
        move || {
            rows.with(|_| ());
            vec![GaugeFacts::of(&read.borrow())]
        },
        Clone::clone,
        move |facts| gauge_card(&store, &facts),
    )
}

/// What the context popover shows, so it follows a run while it is open.
#[derive(Clone, PartialEq, Eq, Hash)]
struct GaugeFacts {
    used: u64,
    size: u64,
    stats: Vec<GaugeStat>,
    /// Why the context cannot be compacted now, when it cannot.
    busy: Option<&'static str>,
}

impl GaugeFacts {
    fn of(data: &Store) -> Self {
        let session = data.active_session();
        let (used, size) =
            session.map_or((0, 0), |session| (session.usage.used, session.usage.size));
        let model = session
            .and_then(|session| {
                session
                    .config_options
                    .iter()
                    .find(|option| option.id == "model")
                    .and_then(|option| {
                        option
                            .options
                            .iter()
                            .find(|choice| choice.value == option.current_value)
                            .map(|choice| choice.name.clone())
                    })
            })
            .unwrap_or_else(|| "unknown".to_owned());
        let cost = data
            .active_id()
            .and_then(|id| crate::cost::tree_label(data, id, 2))
            .unwrap_or_else(|| "unknown".to_owned());
        let turns = session.map_or(0, |session| {
            session
                .items
                .iter()
                .filter(|item| matches!(item, kage_client::TranscriptItem::User { .. }))
                .count()
        });
        let messages = session.map_or(0, |session| {
            session
                .items
                .iter()
                .filter(|item| {
                    matches!(
                        item,
                        kage_client::TranscriptItem::User { .. }
                            | kage_client::TranscriptItem::Assistant { .. }
                    )
                })
                .count()
        });
        let stats = gauge_stats(
            turns,
            messages,
            Some(cost),
            Some(model),
            session.and_then(|session| session.usage.tokens),
        );
        let busy = session.and_then(|session| match session {
            session if session.compacting => Some("Compacting now."),
            session if session.in_flight() => Some("Wait until the run ends to compact."),
            _ => None,
        });
        Self {
            used,
            size,
            stats,
            busy,
        }
    }
}

fn gauge_card(store: &Rc<StoreCell>, facts: &GaugeFacts) -> Element<Panel> {
    let &GaugeFacts { used, size, .. } = facts;
    let fill = fill_fraction(used, size);
    let hot = compacts_soon(fill);
    let percent = fill_percent(used, size);
    let tint = if hot {
        ColorToken::WARNING
    } else {
        ColorToken::ACCENT
    };

    let mut cells = row().width(pct(100.0)).gap(Size {
        width: 3.0,
        height: 0.0,
    });
    for (index, lit) in gauge_cells(fill) {
        let cell = panel()
            .height(px(14.0))
            .grow(1.0)
            .basis(px(0.0))
            .background(if lit { tint } else { ColorToken::SURFACE_HOVER })
            .corner_radius(3.0);
        cells = cells.child(if index == COMPACT_CELL {
            cell.child(
                panel()
                    .width(px(2.0))
                    .height(pct(100.0))
                    .background(KAGE_INK_STRONG),
            )
        } else {
            cell
        });
    }

    let mut grid = grid([Track::Fr(1.0), Track::Fr(1.0), Track::Fr(1.0)])
        .width(pct(100.0))
        .gap(Size {
            width: 8.0,
            height: 10.0,
        });
    for stat in facts.stats.clone() {
        grid = grid.child(
            column()
                .gap(Size {
                    width: 0.0,
                    height: 2.0,
                })
                .child(label(stat.label).font_size(11.0).text_color(KAGE_FAINT))
                .child(label(stat.value).font_size(13.0).max_lines(Some(1))),
        );
    }
    let (chip_fill, chip_ink) = if hot {
        (KAGE_WARN_SOFT, KAGE_WARN)
    } else {
        (KAGE_FILL, KAGE_MUTED)
    };
    let compact_store = Rc::clone(store);
    let compact = button("")
        .padding_xy(Size {
            width: 9.0,
            height: 5.0,
        })
        .background(KAGE_FILL)
        .border(1.0)
        .border_color(KAGE_LINE)
        .corner_radius(8.0)
        .accessible_label(COMPACT_LABEL)
        .child(
            row()
                .gap(Size {
                    width: 6.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .child(icon("layers", KAGE_INK, 12.0))
                .child(label(COMPACT_LABEL).font_size(12.0)),
        )
        .disabled(facts.busy.is_some())
        .opacity(if facts.busy.is_some() { 0.5 } else { 1.0 })
        .cursor(Cursor::Pointer)
        .on_press(move || {
            compact_store.borrow_mut().compact();
        });

    column()
        .width(px(GAUGE_W))
        .max_width(pct(92.0))
        .padding_xy(Size {
            width: 14.0,
            height: 12.0,
        })
        .gap(Size {
            width: 0.0,
            height: 10.0,
        })
        .background(KAGE_BG)
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .corner_radius(12.0)
        .role(Role::Button)
        .accessible_label("Context")
        .child(
            row()
                .width(pct(100.0))
                .align_items(Align::Center)
                .gap(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .child(
                    label("Context")
                        .font_size(13.0)
                        .font_weight(600)
                        .text_color(KAGE_INK_STRONG),
                )
                .child(spacer().grow(1.0))
                .child(
                    label(if size == 0 {
                        "no usage reported".to_owned()
                    } else {
                        format!("{} / {}", tokens(used), tokens(size))
                    })
                    .font_size(12.0)
                    .font_family(FontFamily::Monospace)
                    .text_color(KAGE_MUTED),
                )
                .child(
                    panel()
                        .padding_xy(Size {
                            width: 7.0,
                            height: 2.0,
                        })
                        .background(chip_fill)
                        .corner_radius(999.0)
                        .child(
                            label(format!("{percent}%"))
                                .font_size(11.0)
                                .text_color(chip_ink),
                        ),
                ),
        )
        .child(cells)
        .child(
            row()
                .width(pct(100.0))
                .child(label("0").font_size(11.0).text_color(KAGE_FAINT))
                .child(spacer().grow(1.0))
                .child(
                    label("compacts at 80%")
                        .font_size(11.0)
                        .text_color(KAGE_FAINT),
                )
                .child(spacer().grow(1.0))
                .child(label(tokens(size)).font_size(11.0).text_color(KAGE_FAINT)),
        )
        .child(separator().background(KAGE_SUBTLE))
        .child(grid)
        .child(
            row()
                .width(pct(100.0))
                .align_items(Align::Center)
                .gap(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .child(
                    label(facts.busy.unwrap_or(COMPACT_NOTE))
                        .font_size(11.0)
                        .text_color(KAGE_FAINT)
                        .grow(1.0)
                        .shrink(1.0)
                        .basis(px(0.0)),
                )
                .child(compact),
        )
}
