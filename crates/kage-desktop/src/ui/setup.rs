//! The setup screen, shown when no engine answers.
//!
//! It probes the binary the user names before adopting it, offers the
//! platform's file picker, downloads the newest engine release, and copies
//! the install commands. "Check Again" restarts the transport with the
//! saved path, so a corrected install reconnects without a restart.

#![cfg(not(target_arch = "wasm32"))]

use std::rc::Rc;

use smudge::core::input::{Handled, Key};
use smudge::core::window::Cursor;
use smudge::prelude::*;
use smudge::widgets::{Toast, ToastKind};

use super::LinkSlot;
use super::bridge::AppState;
use super::controls::framed_in_row;
use super::overlays::INSTALL_COMMANDS;
use crate::transport::State;
use crate::transport::stdio::StdioTransport;

/// The setup screen, when the engine refused to start.
#[must_use]
pub fn setup_screen(state: &AppState) -> Element<Slot> {
    let connect = state.connect.clone();
    let path = state.setup_path.clone();
    let store = Rc::clone(&state.store);
    let link = LinkSlot::of(state);

    let toasts = state.toasts.clone();
    let error = RwSignal::new(None::<String>);
    let installing = RwSignal::new(false);
    let copied = RwSignal::new(None::<usize>);

    // Adopts `program` only after the probe approves it, then saves it and
    // swaps the transport for one that runs it.
    let adopt = {
        let store = Rc::clone(&store);
        let error = error.clone();
        let link = link.clone();
        let toasts = toasts.clone();
        move |program: String| {
            let program = program.trim().to_owned();
            if program.is_empty() {
                error.set(Some("Enter the path to a kage binary.".to_owned()));
                return;
            }
            let probed = program.clone();
            let store = Rc::clone(&store);
            let error = error.clone();
            let link = link.clone();
            let toasts = toasts.clone();
            crate::background::run(
                "kage-setup-probe",
                move || super::probe_engine(&probed),
                move |answer| match answer {
                    Ok(_) if !link.refused() => {}
                    Ok(version) => {
                        error.set(None);
                        store
                            .borrow_mut()
                            .update_prefs(|prefs| prefs.kage_path = Some(program.clone()));
                        link.rearm(StdioTransport::new(crate::transport::stdio::Config {
                            program,
                            args: vec!["rpc".to_owned()],
                        }));
                        toasts.show_toast(
                            Toast::new(format!("Using kage {version}.")).kind(ToastKind::Success),
                        );
                    }
                    Err(why) => error.set(Some(why)),
                },
            );
        }
    };

    let link_check = link.clone();
    let when = connect.clone();
    let when_refused = connect.clone();
    let refused = move || matches!(when_refused.get(), State::Refused(_));
    show(
        move || matches!(when.get(), State::Refused(_)),
        {
            let path = path.clone();
            let store = Rc::clone(&store);
            let adopt = adopt.clone();
            let adopt_enter = adopt.clone();
            let installing = installing.clone();
            let copied = copied.clone();
            move || {
                let path = path.clone();
                let store = Rc::clone(&store);
                let adopt = adopt.clone();
                let adopt_button = adopt_enter.clone();
                let installing = installing.clone();
                let copied = copied.clone();

                let use_path = move |value: String| adopt_button(value);
                let browse = {
                    let path = path.clone();
                    let error = error.clone();
                    move || {
                        let path = path.clone();
                        let error = error.clone();
                        crate::file_dialog::show(
                            crate::file_dialog::Dialog::Program,
                            move |picked| match picked {
                                Ok(Some(picked)) => path.set(picked.to_string_lossy().into_owned()),
                                Ok(None) => {}
                                Err(reason) => error.set(Some(reason)),
                            },
                        );
                    }
                };
                let check_again = {
                    let store = Rc::clone(&store);
                    let link = link_check.clone();
                    move || {
                        // Look for kage again from the PATH and the saved
                        // path, the way the launch did.
                        let saved = store.borrow().prefs().kage_path.clone();
                        link.rearm(StdioTransport::new(
                            crate::transport::stdio::Config::engine(saved.as_deref()),
                        ));
                    }
                };
                let download = {
                    let installing = installing.clone();
                    let error = error.clone();
                    let link = link_check.clone();
                    let toasts = toasts.clone();
                    move || {
                        if installing.get() {
                            return;
                        }
                        installing.set(true);
                        let installing = installing.clone();
                        let error = error.clone();
                        let link = link.clone();
                        let toasts = toasts.clone();
                        crate::background::run(
                            "kage-engine-download",
                            crate::update::install_latest,
                            move |answer| {
                                installing.set(false);
                                match answer {
                                    Ok(path) => {
                                        let path = path.display().to_string();
                                        toasts.show_toast(
                                            Toast::new(format!("Installed {path}"))
                                                .kind(ToastKind::Success),
                                        );
                                        if link.refused() {
                                            let engine = crate::transport::stdio::Config::engine(
                                                Some(&path),
                                            );
                                            link.rearm(StdioTransport::new(engine));
                                        }
                                    }
                                    Err(why) => error.set(Some(why)),
                                }
                            },
                        );
                    }
                };

                let mut installs = column().gap(Size {
                    width: 0.0,
                    height: 4.0,
                });
                for (index, command) in INSTALL_COMMANDS.iter().enumerate() {
                    let copied = copied.clone();
                    installs = installs.child(
                        row()
                            .width(pct(100.0))
                            .align_items(Align::Center)
                            .gap(Size {
                                width: 8.0,
                                height: 0.0,
                            })
                            .child(label(*command).grow(1.0).text_color(ColorToken::TEXT_MUTED))
                            .child({
                                let copied = copied.clone();
                                button("Copy").cursor(Cursor::Pointer).on_press(move || {
                                    smudge::core::clipboard::with(move |clipboard| {
                                        clipboard.set((*command).to_owned());
                                    });
                                    copied.set(Some(index));
                                })
                            })
                            .child(show(
                                {
                                    let copied = copied.clone();
                                    move || copied.get() == Some(index)
                                },
                                || {
                                    label("Copied")
                                        .font_size(10.0)
                                        .text_color(ColorToken::SUCCESS)
                                },
                            )),
                    );
                }

                let form = column()
                    .width(pct(100.0))
                    .max_width(px(620.0))
                    .padding_xy(Size {
                        width: 20.0,
                        height: 32.0,
                    })
                    .gap(Size {
                        width: 0.0,
                        height: 12.0,
                    })
                    .child(
                        label("kage is not installed or could not start")
                            .font_size(20.0)
                            .font_weight(700),
                    )
                    .child(
                        label(format!(
                            "This app runs kage rpc from your machine. It needs kage {} or newer.",
                            crate::gate::MINIMUM_KAGE_VERSION
                        ))
                        .text_color(ColorToken::TEXT_MUTED),
                    )
                    .child(label("Use a kage you already have").font_weight(600))
                    .child(
                        row()
                            .gap(Size {
                                width: 8.0,
                                height: 0.0,
                            })
                            .child(
                                framed_in_row(
                                    text_input(path.clone()).placeholder("/path/to/kage"),
                                )
                                    .on_key_first({
                                let path = path.clone();
                                move |event| {
                                    if event.pressed && event.key == Key::Enter {
                                        use_path(path.get());
                                        return Handled::Yes;
                                    }
                                    Handled::No
                                }
                            }),
                            )
                            .child(button("Browse\u{2026}").cursor(Cursor::Pointer).on_press(browse))
                            .child(button("Use").primary().cursor(Cursor::Pointer).on_press({
                                let path = path.clone();
                                let adopt = adopt.clone();
                                move || adopt(path.get())
                            })),
                    )
                    .child(show(
                        {
                            let error = error.clone();
                            move || error.get().is_some()
                        },
                        {
                            let error = error.clone();
                            move || {
                                let error = error.clone();
                                label(move || error.get().unwrap_or_default())
                                    .font_size(11.0)
                                    .text_color(ColorToken::ERROR)
                            }
                        },
                    ))
                    .child(label("Or download it here").font_weight(600))
                    .child(
                        row()
                            .gap(Size {
                                width: 8.0,
                                height: 0.0,
                            })
                            .align_items(Align::Center)
                            .child(
                                label("The newest release for this system")
                                    .grow(1.0)
                                    .text_color(ColorToken::TEXT_MUTED),
                            )
                            .child(
                                button(move || {
                                    let label = if installing.get() {
                                        "Downloading\u{2026}"
                                    } else {
                                        "Download"
                                    };
                                    label.to_owned()
                                })
                                .cursor(Cursor::Pointer)
                                .on_press(download),
                            ),
                    )
                    .child(label("Or install it yourself").font_weight(600))
                    .child(installs)
                    .child(
                        row()
                            .gap(Size {
                                width: 8.0,
                                height: 0.0,
                            })
                            .align_items(Align::Center)
                            .child(
                                label("Installed it? Check your PATH again.")
                                    .grow(1.0)
                                    .text_color(ColorToken::TEXT_MUTED),
                            )
                            .child(button("Check Again").cursor(Cursor::Pointer).on_press(check_again)),
                    )
                    .child(
                        label(crate::ui::overlays::RELEASE_URL)
                            .text_color(ColorToken::LINK),
                    )
                    .child(
                        label(
                            "kage runs as its own program and updates on its own, so this app and kage never have to ship together.",
                        )
                        .font_size(11.0)
                        .text_color(ColorToken::TEXT_MUTED),
                    );
                scroll(column().align_items(Align::Center).child(form))
                    .width(pct(100.0))
                    .height(pct(100.0))
                    .background(ColorToken::SURFACE)
            }
        },
    )
    // The wrapper is the containing block, so it covers the window.
    // Hidden while the screen is gone, because a pinned empty wrapper
    // still takes every press and would leave the shell under it dead.
    .absolute()
    .inset(smudge::core::style::Edges::all(smudge::core::style::Length::Px(0.0)))
    .hidden(move || !refused())
}
