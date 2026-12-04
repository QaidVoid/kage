//! The layers over the transcript: find bar, toasts, splash, welcome,
//! setup, the gate banner, the vim command line and the modeline.
//!
//! Each view takes the shared [`AppState`] and clones the handles it needs
//! before building, so the smudge closures can live for the whole app. The
//! pure types at the top are what the tests exercise: they hold no widget.

use std::rc::Rc;
use std::time::Duration;

use smudge::core::element::{Layer, Placement};
use smudge::core::input::Handled;
use smudge::core::timer;
use smudge::prelude::*;
use web_time::Instant;

use crate::gate::Report;
use crate::smudge_app::bridge::{AppState, project_name_from};
use crate::smudge_app::find;
use crate::smudge_app::vim;
use crate::transport::State;

/// How long a toast stays before it closes.
pub const TOAST_TTL: Duration = Duration::from_secs(4);

/// The most toasts shown at once. A push past this drops the oldest.
pub const TOAST_MAX: usize = 5;

/// How long the boot splash takes to fade out.
pub const FADE: Duration = Duration::from_millis(300);

/// What a toast reports, which decides its color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeTone {
    /// Something worked.
    Success,
    /// Something worth knowing.
    Info,
    /// Something may go wrong.
    Warning,
    /// Something failed.
    Error,
}

impl NoticeTone {
    /// The border and text color.
    #[must_use]
    pub fn color(self) -> ColorToken {
        match self {
            Self::Success => ColorToken::SUCCESS,
            Self::Info => ColorToken::INFO,
            Self::Warning => ColorToken::WARNING,
            Self::Error => ColorToken::ERROR,
        }
    }

    /// The background color.
    #[must_use]
    pub fn surface(self) -> ColorToken {
        match self {
            Self::Success => ColorToken::SUCCESS_SURFACE,
            Self::Info => ColorToken::INFO_SURFACE,
            Self::Warning => ColorToken::WARNING_SURFACE,
            Self::Error => ColorToken::ERROR_SURFACE,
        }
    }
}

/// One notice in the stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    /// Stable identity, so the view can key the row.
    pub id: u64,
    /// What it reports.
    pub tone: NoticeTone,
    /// The line shown.
    pub text: String,
    /// When it was pushed.
    pub at: Instant,
}

/// The notices the shell shows, oldest first.
#[derive(Debug, Clone, Default)]
pub struct ToastStack {
    items: Vec<Toast>,
    next: u64,
}

impl ToastStack {
    /// An empty stack.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Pushes one notice and returns its id. Past [`TOAST_MAX`] the oldest
    /// notice drops, so the cap holds whatever the caller does.
    pub fn push(&mut self, tone: NoticeTone, text: impl Into<String>, now: Instant) -> u64 {
        self.next += 1;
        let id = self.next;
        self.items.push(Toast {
            id,
            tone,
            text: text.into(),
            at: now,
        });
        while self.items.len() > TOAST_MAX {
            self.items.remove(0);
        }
        id
    }

    /// Removes the notice `id`, if it is still showing.
    pub fn remove(&mut self, id: u64) {
        self.items.retain(|toast| toast.id != id);
    }

    /// Removes every notice older than [`TOAST_TTL`].
    pub fn expire(&mut self, now: Instant) {
        self.items.retain(|toast| !expired(toast.at, now));
    }

    /// The notices showing, oldest first.
    #[must_use]
    pub fn snapshot(&self) -> Vec<Toast> {
        self.items.clone()
    }

    /// How many notices are showing.
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether no notice is showing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The text of every notice, oldest first.
    #[must_use]
    pub fn texts(&self) -> Vec<String> {
        self.items.iter().map(|toast| toast.text.clone()).collect()
    }
}

/// Whether a notice pushed at `at` has outlived its time at `now`.
#[must_use]
pub fn expired(at: Instant, now: Instant) -> bool {
    now.duration_since(at) >= TOAST_TTL
}

/// Pushes a toast and schedules its removal.
///
/// The app's clock runs the removal through [`timer::after`]. The view
/// also expires the stack on every build, so a missed timer cannot leave a
/// stale notice on screen.
pub fn push_toast(toasts: &RwSignal<ToastStack>, tone: NoticeTone, text: impl Into<String>) {
    let id = toasts.update(|stack| stack.push(tone, text, timer::now()));
    let handle = toasts.clone();
    timer::after(TOAST_TTL, move || {
        handle.update(|stack| stack.remove(id));
    });
}

/// The gate banner's own state, kept beside the report the store holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GateBanner {
    dismissed: bool,
}

impl GateBanner {
    /// A banner that has not been dismissed.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A banner already dismissed, for a store that says so.
    #[must_use]
    pub fn dismissed() -> Self {
        Self { dismissed: true }
    }

    /// Whether the banner should show for `report`.
    #[must_use]
    pub fn shows(&self, report: &Report) -> bool {
        !self.dismissed && !report.is_clean()
    }

    /// Hides the banner until the next report.
    pub fn dismiss(&mut self) {
        self.dismissed = true;
    }

    /// Shows the banner again, after a new gate report.
    pub fn reset(&mut self) {
        self.dismissed = false;
    }

    /// Whether the banner was dismissed.
    #[must_use]
    pub fn is_dismissed(&self) -> bool {
        self.dismissed
    }
}

/// The lines a gate banner shows: the heading, then the report's own lines.
#[must_use]
pub fn gate_banner_text(report: &Report) -> Vec<String> {
    let mut lines = vec!["this agent is newer than the shell expects".to_owned()];
    lines.extend(report.lines());
    lines
}

/// The boot splash's stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Splash {
    /// The splash covers the window.
    Showing,
    /// The splash is fading out from `Instant`.
    Fading(Instant),
    /// The splash has left.
    Gone,
}

impl Splash {
    /// Follows the connection state and whether the engine has answered
    /// initialize. A refused or closed link hides the splash at once; an
    /// answered one starts the fade.
    #[must_use]
    pub fn follow(self, state: &State, answered: bool) -> Self {
        if matches!(self, Self::Gone) {
            return Self::Gone;
        }
        if let Self::Fading(at) = self {
            if at.elapsed() >= FADE {
                return Self::Gone;
            }
            return self;
        }
        if answered || matches!(state, State::Connected) {
            Self::Fading(Instant::now())
        } else if matches!(state, State::Refused(_) | State::Closed) {
            Self::Gone
        } else {
            Self::Showing
        }
    }

    /// Whether the splash still draws.
    #[must_use]
    pub fn visible(self) -> bool {
        !matches!(self, Self::Gone)
    }

    /// The splash's opacity at `now`.
    #[must_use]
    pub fn opacity(self, now: Instant) -> f32 {
        match self {
            Self::Showing => 1.0,
            Self::Fading(at) => {
                let gone = now.duration_since(at).as_secs_f32() / FADE.as_secs_f32();
                (1.0 - gone).clamp(0.0, 1.0)
            }
            Self::Gone => 0.0,
        }
    }
}

/// The suggestion cards the welcome pane offers, with the option each holds
/// for the session its prompt opens.
pub const SUGGESTIONS: [(&str, Option<(&str, &str)>); 4] = [
    ("Find the failing tests and fix them", None),
    (
        "Review every module for unhandled errors",
        Some(("swarm", "on")),
    ),
    (
        "Plan the next change before touching code",
        Some(("mode", "plan")),
    ),
    ("Delegate a docs check to subagents", None),
];

/// The commands the setup screen offers when no engine starts.
pub const INSTALL_COMMANDS: [&str; 2] = [
    "cargo install --locked --git https://github.com/QaidVoid/kage kage-cli",
    "nix profile install github:QaidVoid/kage",
];

/// The release page the setup screen points at.
pub const RELEASE_URL: &str = "https://github.com/QaidVoid/kage/releases/latest";

/// The find bar, with its counter and its next and previous buttons.
#[must_use]
pub fn find_bar(state: &AppState) -> Element<Slot> {
    let open = state.find_panel_open.clone();
    let text = state.find_query.clone();
    let legacy_text = state.find_text.clone();
    let matches = state.find_matches.clone();
    let current = state.find_current.clone();
    let legacy_open = state.find_open.clone();

    let when = open.clone();
    show(
        move || when.get(),
        move || {
            let text = text.clone();
            let matches = matches.clone();
            let current = current.clone();
            let legacy_open = legacy_open.clone();
            let legacy_text = legacy_text.clone();
            let counter = {
                let matches = matches.clone();
                let current = current.clone();
                move || find::counter_text(current.get(), matches.get().len())
            };
            let enter = {
                let matches = matches.clone();
                let current = current.clone();
                move |event: &smudge::core::input::KeyEvent| {
                    if event.pressed && event.key == smudge::core::input::Key::Enter {
                        let total = matches.get().len();
                        current.set(find::step_match(current.get(), total, false));
                        Handled::Yes
                    } else {
                        Handled::No
                    }
                }
            };
            let prev = {
                let matches = matches.clone();
                let current = current.clone();
                move || {
                    let total = matches.get().len();
                    current.set(find::step_match(current.get(), total, true));
                }
            };
            let next = {
                let matches = matches.clone();
                let current = current.clone();
                move || {
                    let total = matches.get().len();
                    current.set(find::step_match(current.get(), total, false));
                }
            };
            let close = {
                let open = open.clone();
                let text = text.clone();
                let matches = matches.clone();
                let current = current.clone();
                let legacy_open = legacy_open.clone();
                let legacy_text = legacy_text.clone();
                move || {
                    open.set(false);
                    legacy_open.set(false);
                    text.set(String::new());
                    legacy_text.set(String::new());
                    matches.set(Vec::new());
                    current.set(0);
                }
            };
            row()
                .width(pct(100.0))
                .padding(px(8.0))
                .gap(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .background(ColorToken::SURFACE)
                .border(1.0)
                .border_color(ColorToken::BORDER)
                .child(label("Find").text_color(ColorToken::TEXT_MUTED))
                .child(
                    text_input(text)
                        .placeholder(find::FIND_LABEL)
                        .grow(1.0)
                        .on_key_first(enter),
                )
                .child(label(counter).text_color(ColorToken::TEXT_MUTED))
                .child(button("Prev").on_press(prev))
                .child(button("Next").on_press(next))
                .child(button("Close").on_press(close))
        },
    )
}

/// The toast layer: smudge's own host plus the stack this shell owns.
#[must_use]
pub fn toast_stack(state: &AppState) -> Element<Panel> {
    let open = state.toast_layer_open.clone();
    let stack = state.toasts.clone();
    panel()
        .absolute()
        .width(px(0.0))
        .height(px(0.0))
        .child(toast_host(&state.native_toasts))
        .overlay_in(Layer::Toast, open, Placement::BottomRight, move || {
            let shown = stack.clone();
            let remove = stack.clone();
            for_each(
                move || shown.with(ToastStack::snapshot),
                |toast: &Toast| toast.id,
                move |toast| {
                    let remove = remove.clone();
                    let id = toast.id;
                    row()
                        .padding(px(12.0))
                        .gap(Size {
                            width: 12.0,
                            height: 0.0,
                        })
                        .background(toast.tone.surface())
                        .border(1.0)
                        .border_color(toast.tone.color())
                        .corner_radius(RadiusToken::MEDIUM)
                        .margin(px(8.0))
                        .child(label(toast.text).grow(1.0))
                        .child(button("x").on_press(move || {
                            remove.update(|stack| stack.remove(id));
                        }))
                },
            )
            .column()
            .align_items(Align::End)
            .gap(Size {
                width: 0.0,
                height: 8.0,
            })
            .margin(px(16.0))
        })
}

/// The boot splash, over everything until the engine answers.
#[must_use]
pub fn splash_overlay(state: &AppState) -> Element<Slot> {
    let splash = state.splash.clone();
    let when = splash.clone();
    show(
        move || when.get().visible(),
        move || {
            panel()
                .absolute()
                .width(pct(100.0))
                .height(pct(100.0))
                .background(ColorToken::SURFACE)
                .align_items(Align::Center)
                .justify_content(Justify::Center)
                .gap(Size {
                    width: 0.0,
                    height: 12.0,
                })
                .enter(Spring::SMOOTH)
                .exit(Spring::SNAPPY)
                .child(label("kage").text_size(40.0).weight(FontWeight::BOLD))
                .child(label("Connecting...").text_color(ColorToken::TEXT_MUTED))
        },
    )
}

/// The welcome pane, over the conversation when no session is open.
#[must_use]
pub fn welcome_pane(state: &AppState) -> Element<Slot> {
    let open = state.welcome_open.clone();
    let project_open = state.welcome_project_open.clone();
    let project = state.project_name.clone();
    let projects = state.projects.clone();
    let composer = state.composer_text.clone();
    let store = Rc::clone(&state.store);
    let store_for_project = Rc::clone(&state.store);

    let when = open.clone();
    show(
        move || when.get(),
        move || {
            let project_open = project_open.clone();
            let project = project.clone();
            let projects = projects.clone();
            let composer = composer.clone();
            let store = Rc::clone(&store);
            let store_for_project = Rc::clone(&store_for_project);

            let toggle = {
                let project_open = project_open.clone();
                move || project_open.update(|open| *open = !*open)
            };
            let pick = {
                let store_for_project = Rc::clone(&store_for_project);
                let project_open = project_open.clone();
                let project = project.clone();
                move |dir: String| {
                    project.set(project_name_from(Some(&dir)));
                    store_for_project.borrow_mut().set_project(Some(dir));
                    project_open.set(false);
                }
            };
            let menu = {
                let projects = projects.clone();
                let pick = pick.clone();
                move || {
                    let projects = projects.clone();
                    let pick = pick.clone();
                    for_each(
                        move || projects.get(),
                        |dir: &String| dir.clone(),
                        move |dir| {
                            let pick = pick.clone();
                            let label_text = dir.clone();
                            button(label_text).on_press(move || pick(dir.clone()))
                        },
                    )
                    .column()
                    .gap(Size {
                        width: 0.0,
                        height: 4.0,
                    })
                    .padding(px(8.0))
                    .background(ColorToken::SURFACE)
                    .border(1.0)
                    .border_color(ColorToken::BORDER)
                    .corner_radius(RadiusToken::MEDIUM)
                }
            };
            let cards = {
                let composer = composer.clone();
                let store = Rc::clone(&store);
                move || {
                    let composer = composer.clone();
                    let store = Rc::clone(&store);
                    column()
                        .gap(Size {
                            width: 0.0,
                            height: 8.0,
                        })
                        .children(SUGGESTIONS.iter().map(|(text, option)| {
                            let composer = composer.clone();
                            let store = Rc::clone(&store);
                            let text = *text;
                            let option = *option;
                            button(text).on_press(move || {
                                composer.set(smudge::text::TextDocument::from(text));
                                if let Some((id, value)) = option {
                                    store.borrow_mut().hold_option(id, value);
                                }
                            })
                        }))
                }
            };
            column()
                .absolute()
                .width(pct(100.0))
                .height(pct(100.0))
                .padding(px(24.0))
                .gap(Size {
                    width: 0.0,
                    height: 16.0,
                })
                .align_items(Align::Center)
                .justify_content(Justify::Center)
                .child(
                    label("What are we building?")
                        .text_size(24.0)
                        .weight(FontWeight::BOLD),
                )
                .child(
                    row()
                        .gap(Size {
                            width: 8.0,
                            height: 0.0,
                        })
                        .child(button(move || project.get()).on_press(toggle))
                        .child(show(move || project_open.get(), menu)),
                )
                .child(cards())
        },
    )
}

/// The setup screen, when the engine refused to start.
#[must_use]
pub fn setup_screen(state: &AppState) -> Element<Slot> {
    let connect = state.connect.clone();
    let path = state.setup_path.clone();
    let store = Rc::clone(&state.store);
    let toasts = state.toasts.clone();

    let when = connect.clone();
    show(
        move || matches!(when.get(), State::Refused(_)),
        move || {
            let path = path.clone();
            let store = Rc::clone(&store);
            let toasts = toasts.clone();

            let use_path = {
                let path = path.clone();
                let store = Rc::clone(&store);
                let toasts = toasts.clone();
                move || {
                    let value = path.get();
                    store
                        .borrow_mut()
                        .update_prefs(|prefs| prefs.kage_path = Some(value.clone()));
                    crate::prefs::save(store.borrow().prefs());
                    push_toast(&toasts, NoticeTone::Success, "Engine path saved.");
                }
            };
            let check_again = {
                let toasts = toasts.clone();
                move || {
                    push_toast(
                        &toasts,
                        NoticeTone::Info,
                        "Restart kage-desktop after changing the engine path.",
                    );
                }
            };
            let mut installs = column().gap(Size {
                width: 0.0,
                height: 4.0,
            });
            for command in INSTALL_COMMANDS {
                installs = installs.child(label(command).text_color(ColorToken::TEXT_MUTED));
            }
            column()
                .absolute()
                .width(pct(100.0))
                .height(pct(100.0))
                .padding(px(32.0))
                .gap(Size {
                    width: 0.0,
                    height: 12.0,
                })
                .background(ColorToken::SURFACE)
                .child(
                    label("kage is not installed or could not start")
                        .text_size(20.0)
                        .weight(FontWeight::BOLD),
                )
                .child(
                    label("Point this client at the engine binary, or install it.")
                        .text_color(ColorToken::TEXT_MUTED),
                )
                .child(
                    row()
                        .gap(Size {
                            width: 8.0,
                            height: 0.0,
                        })
                        .child(text_input(path).grow(1.0))
                        .child(button("Use path").on_press(use_path))
                        .child(button("Check again").on_press(check_again)),
                )
                .child(label("Install").weight(FontWeight::SEMI_BOLD))
                .child(installs)
                .child(label(RELEASE_URL).text_color(ColorToken::LINK))
        },
    )
}

/// The gate banner, shown when the engine is older or misses a capability.
#[must_use]
pub fn gate_banner(state: &AppState) -> Element<Slot> {
    let report = state.gate_report.clone();
    let banner = state.gate_banner.clone();
    let store = Rc::clone(&state.store);

    let when_report = report.clone();
    let when_banner = banner.clone();
    show(
        move || when_banner.get().shows(&when_report.get()),
        move || {
            let report = report.clone();
            let banner = banner.clone();
            let store = Rc::clone(&store);
            let lines = {
                let report = report.clone();
                move || gate_banner_text(&report.get())
            };
            let dismiss = {
                let banner = banner.clone();
                let store = Rc::clone(&store);
                move || {
                    store.borrow_mut().dismiss_gate();
                    banner.update(GateBanner::dismiss);
                }
            };
            let heading = lines()
                .first()
                .cloned()
                .unwrap_or_else(|| "the agent needs attention".to_owned());
            let mut column = column()
                .width(pct(100.0))
                .padding(px(10.0))
                .gap(Size {
                    width: 0.0,
                    height: 4.0,
                })
                .background(ColorToken::WARNING_SURFACE)
                .border(1.0)
                .border_color(ColorToken::WARNING);
            column = column.child(
                row()
                    .justify_content(Justify::SpaceBetween)
                    .child(
                        label(heading)
                            .text_color(ColorToken::WARNING)
                            .weight(FontWeight::SEMI_BOLD),
                    )
                    .child(button("Dismiss").on_press(dismiss)),
            );
            for line in lines().into_iter().skip(1) {
                column = column.child(label(line).text_color(ColorToken::TEXT));
            }
            column
        },
    )
}

/// The vim command line, above the modeline while `:` is open.
#[must_use]
pub fn command_line(state: &AppState) -> Element<Slot> {
    let open = state.vim_command_open.clone();
    let command = state.vim_command.clone();
    let when = open.clone();
    show(
        move || when.get(),
        move || {
            let command = command.clone();
            row()
                .width(pct(100.0))
                .padding(px(6.0))
                .background(ColorToken::SURFACE)
                .border(1.0)
                .border_color(ColorToken::BORDER)
                .child(label(":").weight(FontWeight::BOLD))
                .child(label(move || command.get()).grow(1.0))
        },
    )
}

/// The vim modeline, when vim mode is on.
#[must_use]
pub fn vim_modeline(state: &AppState) -> Element<Slot> {
    let enabled = state.vim_enabled.clone();
    let mode = state.vim_mode.clone();
    let cursor = state.vim_cursor.clone();
    let lines = state.transcript_lines.clone();
    let command_open = state.vim_command_open.clone();
    let command = state.vim_command.clone();
    let store = Rc::clone(&state.store);

    let when = enabled.clone();
    show(
        move || when.get(),
        move || {
            let mode = mode.clone();
            let cursor = cursor.clone();
            let lines = lines.clone();
            let command_open = command_open.clone();
            let command = command.clone();
            let store = Rc::clone(&store);
            row()
                .width(pct(100.0))
                .padding(px(4.0))
                .background(ColorToken::SURFACE)
                .border(1.0)
                .border_color(ColorToken::BORDER)
                .child(
                    label(move || {
                        if command_open.get() {
                            format!("-- COMMAND --  :{}", command.get())
                        } else {
                            let total = lines.get().len();
                            let modeline = crate::vim::Modeline {
                                mode: Some(mode.get()),
                                cursor: cursor
                                    .get()
                                    .filter(|_| total > 0)
                                    .map(|row| (row + 1, total)),
                                model: None,
                                swarm: store.borrow().swarm_on(),
                                plan: store.borrow().plan_on(),
                                todos: None,
                                path: store.borrow().session_dir().map(str::to_owned),
                                usage: None,
                                cost: None,
                                link: store.borrow().link().name.to_owned(),
                            };
                            vim::modeline_text(&modeline)
                        }
                    })
                    .text_color(ColorToken::TEXT_MUTED),
                )
        },
    )
}

/// A modal dialog helper, for the shell's settings and confirmations.
#[must_use]
pub fn dialog<E: IntoElement + 'static>(
    open: RwSignal<bool>,
    title: &str,
    body: impl Fn() -> E + 'static,
) -> Modal<Panel> {
    let title = title.to_owned();
    modal(open, move || {
        let title = title.clone();
        panel()
            .padding(px(20.0))
            .gap(Size {
                width: 0.0,
                height: 12.0,
            })
            .background(ColorToken::SURFACE)
            .border(1.0)
            .border_color(ColorToken::BORDER)
            .corner_radius(RadiusToken::LARGE)
            .child(label(title).text_size(18.0).weight(FontWeight::SEMI_BOLD))
            .child(body())
    })
    .fade(Spring::SMOOTH)
}
