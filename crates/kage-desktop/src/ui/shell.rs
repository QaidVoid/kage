//! The top-level layout of the desktop shell.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use super::kage_palette;
use smudge::core::element::Placement;
use smudge::core::input::{Handled, Key, KeyEvent};
use smudge::core::style::Edges;
use smudge::core::timer;
use smudge::prelude::*;

use super::bridge::AppState;
use super::composer::{EscStep, composer, esc_step, submit_handler};
use super::controls::{
    WORKBENCH_WIDTH, pane_overlay, settings_modal, wb_pane, workbench_overlay, workbench_overlays,
};
use super::dialogs;
use super::find;
use super::keyboard;
use super::overlays;
use super::palette::palette;
use super::topbar::{search_panel, topbar};
use super::transcript::transcript;
use crate::transport::State;

/// Builds the conversation column: the top bar over the chat, or the
/// welcome pane when no session is open.
///
/// The chat is one column that fills the pane: the transcript takes every
/// pixel between the chrome and the composer, and the composer sits on the
/// bottom edge, as the egui shell laid it out.
fn conversation(state: &Rc<AppState>) -> impl IntoElement + use<> {
    let welcome = state.welcome_open.clone();
    let hide_chat = welcome.clone();
    let chat_show = welcome.clone();
    let search_app = Rc::clone(state);
    let chat_app = Rc::clone(state);
    column()
        .width(pct(100.0))
        .height(pct(100.0))
        .grow(1.0)
        .child(topbar(state))
        .child(overlays::gate_banner(state))
        .child(overlays::find_bar(state))
        .child({
            let search = state.search_open.clone();
            show(
                move || search.get(),
                move || search_panel(search_app.as_ref()).into_any(),
            )
        })
        .child(
            show(
                move || !chat_show.get(),
                move || {
                    column()
                        .grow(1.0)
                        .min_height(px(0.0))
                        .child(transcript(&chat_app))
                        .child(
                            column()
                                .shrink(0.0)
                                .padding(px(12.0))
                                .child(super::detail::approval_dock(&chat_app))
                                .child(composer(&chat_app)),
                        )
                },
            )
            .hidden(move || hide_chat.get())
            .column()
            .min_height(px(0.0))
            .grow(1.0),
        )
        .child(
            overlays::welcome_pane(state)
                .hidden(move || !welcome.get())
                .column()
                .min_height(px(0.0))
                .grow(1.0),
        )
}

/// Gives the keyboard to the prompt whenever nothing in the window holds
/// it, a layer over the window closes or another session shows, so typing
/// goes on there. In vim's normal mode the keys belong to vim, and an
/// approval card that comes up takes them before the prompt does.
///
/// `layer_open` says whether something over the window wants the keyboard.
/// The returned signal is set while anything in the window holds it.
fn keep_prompt_focused(
    state: &Rc<AppState>,
    layer_open: impl Fn() -> bool + 'static,
) -> RwSignal<bool> {
    let held = RwSignal::new(false);
    let holds = held.clone();
    let keys = Rc::clone(state);
    let taken = Rc::new(move || layer_open() || keys.vim_keys());
    let session = state.active_session.clone();
    let (prompt, store) = (state.composer_focus.clone(), Rc::clone(&state.store));
    let seen = RefCell::new(None);
    RenderEffect::new(move || {
        let (held, shut) = (holds.get(), taken());
        let screen = Some((shut, session.get()));
        let before = seen.replace(screen.clone());
        let moved = before.is_some() && before != screen;
        if shut {
            return;
        }
        if moved && store.borrow().active_asks().is_empty() {
            prompt.request_focus(None);
        } else if !held {
            let (prompt, holds) = (prompt.clone(), holds.clone());
            let taken = Rc::clone(&taken);
            timer::after(Duration::ZERO, move || {
                if !holds.get() && !taken() {
                    prompt.request_focus(None);
                }
            });
        }
    });
    held
}

/// Types `event` into the prompt when it is text that nothing took, so a
/// button or a selection that holds the keyboard does not swallow it.
fn type_in_prompt(state: &AppState, event: &KeyEvent) -> Handled {
    let modifiers = event.modifiers;
    let text = event.text.as_deref().unwrap_or_default();
    if !event.pressed
        || text.is_empty()
        || text.contains(char::is_control)
        || modifiers.control
        || modifiers.meta
        || modifiers.alt
    {
        return Handled::No;
    }
    let caret = state.draft.at_caret().1;
    state.draft.splice(caret..caret, text);
    state.composer_focus.request_focus(None);
    Handled::Yes
}

/// Builds the conversation beside the docked workbench, which collapses
/// and leaves while it is closed or floats over a narrow window.
///
/// The conversation mounts once, so opening the workbench keeps the
/// transcript's place.
fn main_pane(state: &Rc<AppState>) -> impl IntoElement + use<> {
    let undocked = {
        let open = state.workbench_open.clone();
        move || !open.get() || workbench_overlays()
    };
    let docked = {
        let undocked = undocked.clone();
        let (handles, open) = (state.workbench_handles(), state.workbench_open.clone());
        show(
            move || !undocked(),
            move || wb_pane(handles.clone(), open.clone()),
        )
        .width(pct(100.0))
        .height(pct(100.0))
    };
    split(Direction::Row, conversation(state), docked)
        .ratio(state.workbench_ratio.clone())
        .min_first(CONVERSATION_MIN)
        .min_second(WORKBENCH_MIN)
        .collapse_second(undocked)
        .grow(1.0)
}

/// Default logical width of the session sidebar.
const SIDEBAR_WIDTH: f32 = 270.0;
/// The narrowest the sidebar is dragged to.
const SIDEBAR_MIN: f32 = 200.0;
/// The narrowest the workbench is dragged to.
const WORKBENCH_MIN: f32 = 240.0;
/// The narrowest the conversation gets beside another pane.
const CONVERSATION_MIN: f32 = 360.0;
/// Space occupied by Smudge's split handle.
const SPLITTER_WIDTH: f32 = 6.0;

/// Whether the sidebar lies over the conversation, in a window that has no
/// room for both. Outside a live window the size reads zero, which counts
/// as wide.
pub(super) fn sidebar_floats() -> bool {
    let width = smudge::core::window::size().width;
    width > 0.0 && width < SIDEBAR_WIDTH + SPLITTER_WIDTH + CONVERSATION_MIN
}

/// The sidebar over the left edge of a window without room for a column.
fn sidebar_overlay(state: &Rc<AppState>) -> impl IntoElement + use<> {
    let open = state.sidebar_open.clone();
    let state = Rc::clone(state);
    pane_overlay(open, sidebar_floats, Placement::TopLeft, move || {
        panel()
            .width(px(SIDEBAR_WIDTH))
            .height(move || px(smudge::core::window::size().height))
            .border_edges(Edges {
                top: 0.0,
                right: 1.0,
                bottom: 0.0,
                left: 0.0,
            })
            .border_color(kage_palette::KAGE_LINE_STRONG)
            .child(super::sidebar::sidebar(&state))
    })
}

/// Closes the sidebar when the window gets too narrow for it, and opens it
/// again when there is room.
fn fold_sidebar(state: &AppState) {
    let open = state.sidebar_open.clone();
    let floats = Memo::new(sidebar_floats);
    let before = Cell::new(None);
    RenderEffect::new(move || {
        if floats.get() {
            before.set(Some(open.read(|open| *open)));
            open.set(false);
        } else if let Some(was_open) = before.take() {
            open.set(was_open);
        }
    });
}

/// The width of a pane beside a divider, in logical pixels. A window that
/// has no room for it narrows the pane, and only a drag of the divider
/// changes the width it goes back to.
struct PaneWidth {
    wanted: Cell<f32>,
    min: f32,
    /// The span and the ratio of the last fit.
    fitted: Cell<(f32, f32)>,
    /// The width a ratio of a span stands for.
    width_of: fn(f32, f32) -> f32,
    /// The ratio that gives a width in a span.
    ratio_of: fn(f32, f32) -> f32,
}

impl PaneWidth {
    fn fit(&self, ratio: &RwSignal<f32>, span: f32) {
        let current = ratio.read(|ratio| *ratio);
        let (before, fitted) = self.fitted.get();
        if before > 0.0 && (current - fitted).abs() > f32::EPSILON {
            self.wanted.set((self.width_of)(current, before));
        }
        let most = (span - SPLITTER_WIDTH - CONVERSATION_MIN).max(self.min);
        let next = (self.ratio_of)(self.wanted.get().clamp(self.min, most), span);
        self.fitted.set((span, next));
        if (next - current).abs() > f32::EPSILON {
            ratio.set(next);
        }
    }
}

/// Retains the width of the sidebar in logical pixels as the window changes
/// size, and that of the workbench as the window or the sidebar does. Each
/// split still writes its ratio while its divider is dragged.
fn size_split_panes(state: &AppState) {
    let sidebar = state.sidebar_ratio.clone();
    let width = PaneWidth {
        wanted: Cell::new(SIDEBAR_WIDTH),
        min: SIDEBAR_MIN,
        fitted: Cell::default(),
        width_of: |ratio, span| ratio * span,
        ratio_of: |width, span| width / span,
    };
    RenderEffect::new(move || {
        let span = smudge::core::window::size().width;
        if span > 0.0 && !sidebar_floats() {
            width.fit(&sidebar, span);
        }
    });

    let sidebar = state.sidebar_ratio.clone();
    let sidebar_visible = state.sidebar_open.clone();
    let workbench = state.workbench_ratio.clone();
    let pane = PaneWidth {
        wanted: Cell::new(WORKBENCH_WIDTH),
        min: WORKBENCH_MIN,
        fitted: Cell::default(),
        width_of: |ratio, span| (1.0 - ratio) * span - SPLITTER_WIDTH,
        ratio_of: |width, span| 1.0 - (width + SPLITTER_WIDTH) / span,
    };
    RenderEffect::new(move || {
        let width = smudge::core::window::size().width;
        if width <= 0.0 || workbench_overlays() {
            return;
        }
        let span = if sidebar_visible.get() {
            width * (1.0 - sidebar.get()) - SPLITTER_WIDTH
        } else {
            width
        };
        pane.fit(&workbench, span);
    });
}

/// Builds the whole window: a top bar, the sidebar/conversation split,
/// the workbench overlay and the modal layer.
///
/// The outer split places the sidebar beside the conversation. The
/// workbench is an overlay anchored to the window's right edge, full
/// height, so it covers the right part of the transcript when open and
/// releases all its width when closed.
#[must_use]
pub fn shell(state: &Rc<AppState>) -> impl IntoElement + use<> {
    size_split_panes(state);
    fold_sidebar(state);
    let (effect_rows, effect_store) = (state.transcript_rows.clone(), Rc::clone(&state.store));
    let effect_query = state.find_query.clone();
    let effect_matches = state.find_matches.clone();
    let effect_current = state.find_current.clone();
    RenderEffect::new(move || {
        let query = effect_query.get();
        let found = if query.is_empty() {
            Vec::new()
        } else {
            effect_rows.with(|_| ());
            let lines = super::bridge::transcript_lines_from_store(&effect_store.borrow());
            find::find_matches(&lines, &query)
        };
        let clamped = found.len().saturating_sub(1);
        if effect_matches.with(|previous| *previous != found) {
            effect_matches.set(found);
        }
        let current = effect_current.get();
        if current > clamped {
            effect_current.set(clamped);
        }
    });

    let shortcuts = state.shortcuts();
    let vim_handles = state.vim_handles();
    let vim = Rc::clone(&state.vim);
    let rows = state.transcript_rows.clone();
    let vim_enabled = state.vim_enabled.clone();
    let vim_mode = state.vim_mode.clone();
    let vim_cursor = state.vim_cursor.clone();
    let vim_command = state.vim_command.clone();
    let vim_command_open = state.vim_command_open.clone();
    let connect = state.connect.clone();
    let help_open = state.help_open.clone();
    let find_open = state.find_panel_open.clone();
    let find_text = state.find_query.clone();
    let legacy_text = state.find_text.clone();
    let find_matches = state.find_matches.clone();
    let find_current = state.find_current.clone();
    let legacy_find = state.find_open.clone();

    let package_dialog = state.package_dialog.clone();
    let share_offer = state.share_offer.clone();
    let picker_open = state.picker_open.clone();
    let esc_armed = state.esc_armed.clone();
    let esc_store = Rc::clone(&state.store);
    let layer_open = {
        let state = Rc::clone(state);
        move || {
            state.settings_open.get()
                || state.palette_open.get()
                || state.find_panel_open.get()
                || state.search_open.get()
                || state.rename_open.get()
                || state.help_open.get()
                || state.session_menu_open.get()
                || state.picker_open.get().is_some()
                || state.gauge_open.get()
                || state.goal_dialog_open.get()
                || state.swarm_dialog_open.get()
                || state.rewind_dialog_open.get()
                || state.package_dialog.read(Option::is_some)
                || state.share_offer.read(|offer| !offer.is_empty())
                || state.folder_browser_open.get()
                || state.welcome_project_open.get()
        }
    };
    let held = keep_prompt_focused(state, layer_open.clone());
    let capture_layer_open = layer_open.clone();
    let submit_layer_open = layer_open.clone();
    let submit = submit_handler(state);
    let submit_state = Rc::clone(state);
    let submit_unhandled = Rc::new(move |event: &KeyEvent| {
        let modifiers = event.modifiers;
        if event.pressed
            && !event.repeat
            && event.key == Key::Enter
            && (modifiers.control || modifiers.meta)
            && !modifiers.shift
            && !modifiers.alt
            && !submit_layer_open()
            && !submit_state.welcome_open.get()
        {
            let steer = submit_state.store.borrow().prefs().enter_sends;
            submit(steer);
            return Handled::Yes;
        }
        Handled::No
    });
    let (unheld_submit, holds) = (Rc::clone(&submit_unhandled), held.clone());
    let key_state = Rc::clone(state);
    let capture = move |event: &KeyEvent| {
        if !event.pressed {
            return Handled::No;
        }
        let escape = event.key == Key::Escape && event.modifiers == Default::default();
        if escape && event.repeat {
            return Handled::Yes;
        }
        if package_dialog.read(Option::is_some) || share_offer.read(|offer| !offer.is_empty()) {
            return Handled::No;
        }
        if escape && picker_open.get().is_some() {
            picker_open.set(None);
            return Handled::Yes;
        }

        if escape && find_open.get() {
            find_open.set(false);
            legacy_find.set(false);
            find_text.set(String::new());
            legacy_text.set(String::new());
            find_matches.set(Vec::new());
            find_current.set(0);
            return Handled::Yes;
        }

        let settings_open = shortcuts.settings_open.get();
        let palette_open = shortcuts.palette_open.get();
        if escape && (palette_open || settings_open) {
            shortcuts.run("close");
            return Handled::Yes;
        }

        if escape && help_open.get() {
            help_open.set(false);
            return Handled::Yes;
        }

        if capture_layer_open() {
            return Handled::No;
        }

        if escape && key_state.menu.close() {
            return Handled::Yes;
        }

        if !holds.get() && unheld_submit(event) == Handled::Yes {
            return Handled::Yes;
        }

        // Esc-Esc interrupts a running turn, as it did in the egui shell.
        // In vim insert mode the first Escape belongs to vim, which leaves
        // the composer; the next one arms and the one after cancels.
        if escape
            && !vim_command_open.get()
            && !(vim_enabled.get() && vim_mode.get() == super::vim::Mode::Insert)
        {
            let running = esc_store
                .borrow()
                .active_session()
                .is_some_and(|session| session.in_flight());
            let now = web_time::Instant::now();
            match esc_step(esc_armed.get(), now, running) {
                EscStep::Arm => {
                    esc_armed.set(Some(now));
                    return Handled::Yes;
                }
                EscStep::Cancel => {
                    esc_armed.set(None);
                    esc_store.borrow_mut().cancel();
                    return Handled::Yes;
                }
                EscStep::Clear => {
                    if esc_armed.get().is_some() {
                        esc_armed.set(None);
                    }
                }
            }
        }

        if vim_enabled.get() && !matches!(connect.get(), State::Refused(_)) {
            let total = rows.with(Vec::len);
            let outcome = {
                let mut machine = vim.borrow_mut();
                machine.handle(event, total)
            };
            if let Some(outcome) = outcome {
                let (mode, cursor, command, command_open) = {
                    let machine = vim.borrow();
                    (
                        machine.mode(),
                        machine.cursor(),
                        machine.command().to_owned(),
                        machine.command_open(),
                    )
                };
                vim_mode.set(mode);
                vim_cursor.set(cursor);
                vim_command.set(command);
                vim_command_open.set(command_open);
                vim_handles.apply(outcome);
                return Handled::Yes;
            }
        }

        let command = key_state
            .keys
            .read(|keys| keys.pressed(event).map(str::to_owned));
        match command {
            Some(command) => keyboard::run(&key_state, &command),
            None if !holds.get() => {
                return match key_state.reading.page_key(event) {
                    Handled::No => type_in_prompt(&key_state, event),
                    handled => handled,
                };
            }
            None => return Handled::No,
        }
        Handled::Yes
    };

    let typing = Rc::clone(state);
    column()
        .width(pct(100.0))
        .height(pct(100.0))
        .background(kage_palette::KAGE_BG)
        .on_focus_within(move |within| held.set(within))
        .on_key_capture(capture)
        .on_file_drop({
            let (draft, store) = (state.draft.clone(), Rc::clone(&state.store));
            move |files, _| draft.drop_files(files, &store)
        })
        .on_unhandled_key(move |event| match submit_unhandled(event) {
            Handled::No if !layer_open() => type_in_prompt(&typing, event),
            handled => handled,
        })
        .child({
            let open = state.sidebar_open.clone();
            split(
                Direction::Row,
                super::sidebar::sidebar(state),
                main_pane(state),
            )
            .ratio(state.sidebar_ratio.clone())
            .min_first(SIDEBAR_MIN)
            .min_second(CONVERSATION_MIN)
            .collapse_first(move || !open.get() || sidebar_floats())
            // The session list scrolls inside the viewport, not the split's intrinsic height.
            .basis(px(0.0))
            .min_height(px(0.0))
            .grow(1.0)
        })
        .child(overlays::command_line(state))
        .child(overlays::vim_modeline(state))
        .child(overlays::setup_screen(state))
        .child(overlays::help_overlay(state))
        .child(overlays::folder_browser(state))
        .child(overlays::toast_host(state))
        .child(overlays::splash_overlay(state))
        .child(settings_modal(state))
        .child(palette(state))
        .child(workbench_overlay(state))
        .child(sidebar_overlay(state))
        .child(dialogs::dialogs(state))
}
