//! The top-level layout of the smudge shell.

use std::rc::Rc;

use smudge::core::input::{Handled, Key, KeyEvent};
use smudge::prelude::*;

use super::bridge::{AppState, shortcut_for_event};
use super::composer::composer;
use super::controls::{settings_modal, workbench};
use super::find;
use super::overlays;
use super::palette::palette;
use super::topbar::{search_panel, topbar};
use super::transcript::transcript;
use crate::transport::State;

/// Builds the conversation column, with or without the workbench pane.
///
/// The two variants are separate branches in the shell, so hiding a pane
/// releases its minimum width instead of leaving a reserved gap.
fn conversation(state: &Rc<AppState>, with_workbench: bool) -> impl IntoElement {
    let mut body = column()
        .height(pct(100.0))
        .grow(1.0)
        .child(topbar(state))
        .child(overlays::gate_banner(state))
        .child(overlays::find_bar(state))
        .child({
            let search = state.search_open.clone();
            let app = Rc::clone(state);
            show(
                move || search.get(),
                move || search_panel(app.as_ref()).into_any(),
            )
        });
    let welcome = state.welcome_open.clone();
    let show_chat = welcome.clone();

    let chat_app = Rc::clone(state);
    body = body.child(
        show(
            move || !show_chat.get(),
            move || {
                if with_workbench {
                    split(Direction::Row, transcript(&chat_app), workbench(&chat_app))
                        .ratio(chat_app.workbench_ratio.clone())
                        .min_first(360.0)
                        .min_second(240.0)
                        .grow(1.0)
                        .into_any()
                } else {
                    transcript(&chat_app).into_any()
                }
            },
        )
        .grow(1.0),
    );
    let composer_app = Rc::clone(state);
    body = body.child(show(
        move || !welcome.get(),
        move || composer(&composer_app).into_any(),
    ));
    let welcome_app = Rc::clone(state);
    body.child(
        overlays::welcome_pane(&welcome_app)
            .grow(1.0)
            .justify_content(Justify::Center),
    )
}

/// Builds the whole window: a top bar, the split panes and the modal layer.
///
/// The outer split places the sidebar beside the conversation and the
/// workbench. The inner split gives the transcript most of the width and the
/// composer its own row beneath it. Both splits hold their minimum widths so
/// neither pane can be squeezed out of view.
#[must_use]
pub fn shell(state: &Rc<AppState>) -> impl IntoElement {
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

    let picker_open = state.picker_open.clone();
    let capture = move |event: &KeyEvent| {
        if event.pressed && event.key == Key::Escape && picker_open.get().is_some() {
            picker_open.set(None);
            return Handled::Yes;
        }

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
        let palette_open = shortcuts.palette_open.get();
        if event.pressed && event.key == Key::Escape && palette_open {
            shortcuts.run("close");
            return Handled::Yes;
        }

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

        let Some(command) = shortcut_for_event(event, settings_open, palette_open) else {
            return Handled::No;
        };
        shortcuts.run(command);
        Handled::Yes
    };

    let sidebar_open = state.sidebar_open.clone();
    let workbench_open = state.workbench_open.clone();

    column()
        .width(pct(100.0))
        .height(pct(100.0))
        .background(ColorToken::SURFACE)
        .focusable()
        .autofocus()
        .on_key_capture(capture)
        .child({
            let (side_open, bench_open) = (sidebar_open.clone(), workbench_open.clone());
            let app = Rc::clone(state);
            split(
                Direction::Row,
                super::sidebar::sidebar(app.as_ref()),
                conversation(&app, true),
            )
            .ratio(app.sidebar_ratio.clone())
            .min_first(200.0)
            .min_second(600.0)
            .hidden(move || !side_open.get() || !bench_open.get())
            .height(pct(100.0))
            .grow(1.0)
        })
        .child({
            let (side_open, bench_open) = (sidebar_open.clone(), workbench_open.clone());
            let app = Rc::clone(state);
            split(
                Direction::Row,
                super::sidebar::sidebar(app.as_ref()),
                conversation(&app, false),
            )
            .ratio(app.sidebar_ratio.clone())
            .min_first(200.0)
            .min_second(600.0)
            .hidden(move || !side_open.get() || bench_open.get())
            .height(pct(100.0))
            .grow(1.0)
        })
        .child({
            let (side_open, bench_open) = (sidebar_open.clone(), workbench_open.clone());
            let app = Rc::clone(state);
            panel()
                .column()
                .hidden(move || side_open.get() || !bench_open.get())
                .height(pct(100.0))
                .grow(1.0)
                .child(conversation(&app, true))
        })
        .child({
            let (side_open, bench_open) = (sidebar_open.clone(), workbench_open.clone());
            let app = Rc::clone(state);
            panel()
                .column()
                .hidden(move || side_open.get() || bench_open.get())
                .height(pct(100.0))
                .grow(1.0)
                .child(conversation(&app, false))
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
}
