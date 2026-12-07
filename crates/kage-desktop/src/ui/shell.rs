//! The top-level layout of the desktop shell.

use std::cell::Cell;
use std::rc::Rc;

use super::kage_palette;
use smudge::core::input::{Handled, Key, KeyEvent};
use smudge::prelude::*;

use super::bridge::{AppState, shortcut_for_event};
use super::composer::{EscStep, composer, esc_step, submit_handler};
use super::controls::{
    WORKBENCH_WIDTH, settings_modal, wb_pane, workbench_overlay, workbench_overlays,
};
use super::dialogs;
use super::find;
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

/// Builds the conversation with a docked workbench only on wide windows.
fn main_pane(state: &Rc<AppState>) -> impl IntoElement + use<> {
    let docked = {
        let open = state.workbench_open.clone();
        move || open.get() && !workbench_overlays()
    };
    let chat_only = docked.clone();
    let hide_chat = docked.clone();
    let hide_dock = docked.clone();
    let chat = Rc::clone(state);
    let workbench = Rc::clone(state);
    column()
        .grow(1.0)
        .min_width(px(0.0))
        .min_height(px(0.0))
        .child(
            show(move || !chat_only(), move || conversation(&chat))
                .hidden(hide_chat)
                .column()
                .grow(1.0)
                .min_height(px(0.0)),
        )
        .child(
            show(docked, move || {
                split(
                    Direction::Row,
                    conversation(&workbench),
                    wb_pane(
                        workbench.workbench_handles(),
                        workbench.workbench_open.clone(),
                    ),
                )
                .ratio(workbench.workbench_ratio.clone())
                .min_first(360.0)
                .min_second(240.0)
                .grow(1.0)
            })
            .hidden(move || !hide_dock())
            .column()
            .grow(1.0)
            .min_height(px(0.0)),
        )
}

/// Default logical width of the session sidebar.
const SIDEBAR_WIDTH: f32 = 270.0;
/// Space occupied by Smudge's split handle.
const SPLITTER_WIDTH: f32 = 6.0;

/// Retains the pane widths in logical pixels as the window or its sidebar
/// changes size. The split still writes its ratio while its divider is dragged.
fn size_split_panes(state: &AppState) {
    let sidebar = state.sidebar_ratio.clone();
    let sidebar_visible = state.sidebar_open.clone();
    let workbench = state.workbench_ratio.clone();
    let sidebar_span = Cell::new(0.0);
    let workbench_span = Cell::new(0.0);
    RenderEffect::new(move || {
        let width = smudge::core::window::size().width;
        if width <= 0.0 {
            return;
        }
        let current_sidebar = sidebar.get();
        let previous_width = sidebar_span.replace(width);
        let sidebar_px = if previous_width == 0.0 {
            SIDEBAR_WIDTH
        } else {
            current_sidebar * previous_width
        }
        .clamp(200.0, (width - SPLITTER_WIDTH - 360.0).max(200.0));
        let next_sidebar = sidebar_px / width;
        if (next_sidebar - current_sidebar).abs() > f32::EPSILON {
            sidebar.set(next_sidebar);
        }

        if workbench_overlays() {
            return;
        }
        let span = if sidebar_visible.get() {
            width - sidebar_px - SPLITTER_WIDTH
        } else {
            width
        };
        let previous_span = workbench_span.replace(span);
        let current_workbench = workbench.get();
        let workbench_px = if previous_span == 0.0 {
            WORKBENCH_WIDTH
        } else {
            (1.0 - current_workbench) * previous_span - SPLITTER_WIDTH
        }
        .clamp(240.0, (span - SPLITTER_WIDTH - 360.0).max(240.0));
        let next_workbench = 1.0 - (workbench_px + SPLITTER_WIDTH) / span;
        if (next_workbench - current_workbench).abs() > f32::EPSILON {
            workbench.set(next_workbench);
        }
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
    let effect_lines = state.transcript_lines.clone();
    let effect_query = state.find_query.clone();
    let effect_matches = state.find_matches.clone();
    let effect_current = state.find_current.clone();
    RenderEffect::new(move || {
        let query = effect_query.get();
        let found = if query.is_empty() {
            Vec::new()
        } else {
            effect_lines.with(|lines| find::find_matches(lines, &query))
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

    let picker_open = state.picker_open.clone();
    let picker_focus = state.composer_focus.clone();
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
                || state.picker_open.get().is_some()
                || state.gauge_open.get()
                || state.goal_dialog_open.get()
                || state.swarm_dialog_open.get()
                || state.rewind_dialog_open.get()
                || state.folder_browser_open.get()
                || state.welcome_project_open.get()
        }
    };
    let capture_layer_open = layer_open.clone();
    let capture = move |event: &KeyEvent| {
        if !event.pressed {
            return Handled::No;
        }
        let escape = event.key == Key::Escape && event.modifiers == Default::default();
        if escape && event.repeat {
            return Handled::Yes;
        }
        if escape && picker_open.get().is_some() {
            picker_open.set(None);
            picker_focus.request_focus(None);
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
                .is_some_and(|session| session.running || session.in_turn);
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
            let total = rows.get().len();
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

        let shortcut = if cfg!(target_os = "macos") && event.modifiers.meta {
            let mut command_key = event.clone();
            command_key.modifiers.control = true;
            shortcut_for_event(&command_key, settings_open, palette_open)
        } else {
            shortcut_for_event(event, settings_open, palette_open)
        };
        let Some(command) = shortcut else {
            return Handled::No;
        };
        shortcuts.run(command);
        Handled::Yes
    };

    let submit = submit_handler(state);
    let submit_state = Rc::clone(state);
    let submit_unhandled = move |event: &KeyEvent| {
        let modifiers = event.modifiers;
        if event.pressed
            && !event.repeat
            && event.key == Key::Enter
            && (modifiers.control || modifiers.meta)
            && !modifiers.shift
            && !modifiers.alt
            && !layer_open()
            && !submit_state.welcome_open.get()
        {
            let steer = submit_state.store.borrow().prefs().enter_sends;
            submit(steer);
            return Handled::Yes;
        }
        Handled::No
    };

    let sidebar_open = state.sidebar_open.clone();

    column()
        .width(pct(100.0))
        .height(pct(100.0))
        .background(kage_palette::KAGE_BG)
        .focusable()
        .autofocus()
        .on_key_capture(capture)
        .on_key(submit_unhandled)
        .child({
            let open = sidebar_open.clone();
            let hide = sidebar_open.clone();
            let app = Rc::clone(state);
            show(
                move || open.get(),
                move || {
                    split(
                        Direction::Row,
                        super::sidebar::sidebar(&app),
                        main_pane(&app),
                    )
                    .ratio(app.sidebar_ratio.clone())
                    .min_first(200.0)
                    .min_second(360.0)
                    // The session list scrolls inside the viewport, not the split's intrinsic height.
                    .basis(px(0.0))
                    .min_height(px(0.0))
                    .grow(1.0)
                },
            )
            .hidden(move || !hide.get())
            .column()
            .grow(1.0)
            .min_height(px(0.0))
        })
        .child({
            let app = Rc::clone(state);
            let hide = sidebar_open.clone();
            show(move || !sidebar_open.get(), move || main_pane(&app))
                .hidden(move || hide.get())
                .column()
                .grow(1.0)
                .min_height(px(0.0))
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
        .child(dialogs::dialogs(state))
}
