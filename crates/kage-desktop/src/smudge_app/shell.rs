//! The top-level layout of the smudge shell.

use std::rc::Rc;

use smudge::core::input::{Handled, Key, KeyEvent};
use smudge::prelude::*;

use super::bridge::{AppState, shortcut_for_event};
use super::composer::composer;
use super::controls::{settings_modal, workbench};
use super::find;
use super::overlays;
use super::sidebar::sidebar;
use super::transcript::transcript;
use crate::transport::State;

/// Builds the whole window: a top bar, the split panes and the modal layer.
///
/// The outer split places the sidebar beside the conversation and the
/// workbench. The inner split gives the transcript most of the width and the
/// composer its own row beneath it. Both splits hold their minimum widths so
/// neither pane can be squeezed out of view.
#[must_use]
pub fn shell(state: &AppState) -> impl IntoElement {
    let open = state.settings_open.clone();
    let row_titles = state.session_titles.clone();
    let selected = state.selected_session.clone();

    let effect_lines = state.transcript_lines.clone();
    let effect_query = state.find_query.clone();
    let effect_matches = state.find_matches.clone();
    let effect_current = state.find_current.clone();
    RenderEffect::new(move || {
        let found = find::find_matches(&effect_lines.get(), &effect_query.get());
        let total = found.len();
        effect_matches.set(found);
        if effect_current.get() >= total {
            effect_current.set(total.saturating_sub(1));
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

    let capture = move |event: &KeyEvent| {
        if event.pressed && event.key == Key::Escape && find_open.get() {
            find_open.set(false);
            legacy_find.set(false);
            find_text.set(String::new());
            legacy_text.set(String::new());
            find_matches.set(Vec::new());
            find_current.set(0);
            return Handled::Yes;
        }

        let settings_open = shortcuts.settings_open.get();
        if event.pressed && event.key == Key::Escape && settings_open {
            shortcuts.run("close");
            return Handled::Yes;
        }

        if event.pressed && event.key == Key::Escape && help_open.get() {
            help_open.set(false);
            return Handled::Yes;
        }

        if vim_enabled.get() && !settings_open && !matches!(connect.get(), State::Refused(_)) {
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

        let Some(command) = shortcut_for_event(event, settings_open) else {
            return Handled::No;
        };
        shortcuts.run(command);
        Handled::Yes
    };

    let conversation = column()
        .grow(1.0)
        .child(overlays::find_bar(state))
        .child(
            split(Direction::Row, transcript(state), workbench(state))
                .ratio(state.workbench_ratio.clone())
                .min_first(360.0)
                .min_second(240.0)
                .grow(1.0),
        )
        .child(composer(state))
        .child(overlays::welcome_pane(state));

    column()
        .width(pct(100.0))
        .height(pct(100.0))
        .on_key_capture(capture)
        .child(
            row()
                .gap(Size {
                    width: 12.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .padding(px(10.0))
                .child(label("kage").weight(FontWeight::BOLD))
                .child(
                    label(move || {
                        let at = selected.get();
                        row_titles
                            .get()
                            .get(at)
                            .cloned()
                            .unwrap_or_else(|| String::new())
                    })
                    .text_color(ColorToken::TEXT_MUTED),
                )
                .child(spacer().grow(1.0))
                .child(button("New session"))
                .child({
                    let open = open.clone();
                    button("Settings").on_press(move || open.set(true))
                }),
        )
        .child(overlays::gate_banner(state))
        .child(
            split(Direction::Row, sidebar(state), conversation)
                .ratio(state.sidebar_ratio.clone())
                .min_first(200.0)
                .min_second(600.0)
                .grow(1.0),
        )
        .child(overlays::command_line(state))
        .child(overlays::vim_modeline(state))
        .child(overlays::setup_screen(state))
        .child(overlays::help_overlay(state))
        .child(overlays::folder_browser(state))
        .child(overlays::toast_host(state))
        .child(overlays::splash_overlay(state))
        .child(settings_modal(state))
}
