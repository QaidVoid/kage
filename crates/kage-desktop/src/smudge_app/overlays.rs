//! The layers over the transcript: find bar, toasts, splash, welcome,
//! setup, the gate banner, the vim command line and the modeline.
//!
//! Each view takes the shared [`AppState`] and clones the handles it needs
//! before building, so the smudge closures can live for the whole app. The
//! pure types at the top are what the tests exercise: they hold no widget.

use std::rc::Rc;
use std::time::Duration;

use smudge::core::element::Placement;
use smudge::core::input::{Handled, Key};
use smudge::core::style::Edges;
use smudge::prelude::*;
use smudge::widgets::{Toast, toast_host_at};
use web_time::Instant;

use crate::gate::Report;
use crate::smudge_app::brand;
use crate::smudge_app::bridge::{AppState, project_name_from};
use crate::smudge_app::find;
use crate::smudge_app::settings;
use crate::smudge_app::vim;
use crate::transport::State;

/// The most toasts the shell shows at once. A newer toast closes the oldest.
pub const TOAST_LIMIT: usize = 5;

/// Where the shell stacks its toasts.
pub const TOAST_PLACEMENT: Placement = Placement::BottomRight;

/// How long the boot splash takes to fade out.
pub const FADE: Duration = Duration::from_millis(300);

/// What a notice reports, which decides the kind of toast that shows it.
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
    /// The library toast kind that draws this tone's colors.
    #[must_use]
    pub fn toast_kind(self) -> ToastKind {
        match self {
            Self::Success => ToastKind::Success,
            Self::Info => ToastKind::Info,
            Self::Warning => ToastKind::Warning,
            Self::Error => ToastKind::Error,
        }
    }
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

/// The word the welcome pane paints beside the mark.
pub const WELCOME_WORDMARK: &str = "kage";

/// The wordmark's size, as the task's target draws it.
pub const WELCOME_WORDMARK_PX: f32 = 52.0;

/// The mark's height, as the egui welcome drew it.
pub const WELCOME_MARK_PX: f32 = 76.0;

/// The key cap the welcome hint shows.
pub const WELCOME_HINT_KEYS: &str = "Ctrl K";

/// What the welcome hint says the key cap opens.
pub const WELCOME_HINT_TEXT: &str = "commands and sessions";

/// The whole welcome hint, key cap and words, for the accessible label.
pub const WELCOME_HINT: &str = "Ctrl K commands and sessions";

/// The chip a suggestion card trails, from the option it holds.
///
/// A `mode` option labels the chip with its value (`plan`); any other
/// option labels it with its own id (`swarm`).
#[must_use]
pub fn suggestion_tag(option: Option<(&'static str, &'static str)>) -> Option<&'static str> {
    option.map(|(id, value)| if id == "mode" { value } else { id })
}

/// The commands the setup screen offers when no engine starts.
pub const INSTALL_COMMANDS: [&str; 2] = [
    "cargo install --locked --git https://github.com/QaidVoid/kage kage-cli",
    "nix profile install github:QaidVoid/kage",
];

/// The release page the setup screen points at.
pub const RELEASE_URL: &str = "https://github.com/QaidVoid/kage/releases/latest";

/// The `:` commands the help page lists, with what each one does.
pub const VIM_COMMANDS: [(&str, &str); 12] = [
    (
        ":q",
        "Close the active session and return to the welcome pane",
    ),
    (":help", "Show this page"),
    (":new", "Open the welcome pane for a new session"),
    (":settings", "Open the settings dialog"),
    (":theme <name>", "Switch the theme"),
    (":model <name>", "Pick a model"),
    (":swarm on|off", "Turn swarm mode on or off"),
    (":plan on|off", "Enter or leave plan mode"),
    (":goal <text>", "Set the goal; :goal clears it"),
    (":compact", "Summarize older turns now"),
    (":noh", "Clear the find highlight"),
    (":vim on|off", "Turn vim mode on or off"),
];

/// The help page's lines: the shortcut table, the vim keys and the `:`
/// commands, read from the same tables the settings dialog shows.
///
/// The overlay renders these as text, and a headless test can check the
/// page without building a window.
#[must_use]
pub fn help_lines() -> Vec<String> {
    let mut lines = vec!["Shortcuts".to_owned()];
    for row in &settings::SHORTCUTS {
        lines.push(format!("{}  {}", row.keys, row.label));
    }
    lines.push(String::new());
    lines.push("Vim keys".to_owned());
    for row in &settings::VIM_SHORTCUTS {
        lines.push(format!("{}  {}", row.keys, row.label));
    }
    lines.push(String::new());
    lines.push("Vim commands".to_owned());
    for (command, description) in VIM_COMMANDS {
        lines.push(format!("{command}  {description}"));
    }
    lines
}

/// Joins a folder name onto the folder that holds it.
///
/// The separator follows the base: a base with a backslash is a Windows
/// path, everything else uses a slash. A trailing separator on the base is
/// dropped first so a listing's own path and a typed one agree.
#[must_use]
pub fn join_folder(base: &str, name: &str) -> String {
    let base = base.trim_end_matches(['/', '\\']);
    let separator = if base.contains('\\') { '\\' } else { '/' };
    format!("{base}{separator}{name}")
}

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
                .child(
                    text_input(text)
                        .placeholder(find::FIND_LABEL)
                        .width(px(180.0))
                        .on_key_first(enter),
                )
                .child(label(counter).text_color(ColorToken::TEXT_MUTED))
                .child(button("Prev").on_press(prev))
                .child(button("Next").on_press(next))
                .child(button("Close").on_press(close))
        },
    )
}

/// The toast layer: smudge's own host in the top right corner.
#[must_use]
pub fn toast_host(state: &AppState) -> Element<Panel> {
    toast_host_at(&state.toasts, TOAST_PLACEMENT)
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
///
/// It mirrors the egui welcome: the mark and wordmark over a soft glow,
/// the project pill and its menu, the hosted composer, the suggestion
/// grid and the Ctrl K hint. The conversation column centers the pane,
/// so the content stays in flow instead of covering the chrome.
#[must_use]
pub fn welcome_pane(state: &Rc<AppState>) -> Element<Slot> {
    let app = Rc::clone(state);
    let open = state.welcome_open.clone();
    show(
        move || open.get(),
        move || {
            let project_open = app.welcome_project_open.clone();
            let project = app.project_name.clone();
            let projects = app.projects.clone();
            let composer_text = app.composer_text.clone();
            let store = Rc::clone(&app.store);
            let picker_open = app.folder_browser_open.clone();
            let picker_path = app.folder_browser_path.clone();
            let picker_listing = app.folder_browser_listing.clone();
            let picker_asked = app.folder_browser_asked.clone();

            // The welcome pane is built in each of the shell's four
            // conversation branches, and they share the app's composer
            // focus target, so the hidden branches' composers mount last
            // and take it. This pane's own target is mounted on the
            // composer host below and only ever points into this branch,
            // so a card press focuses the text area the user can see.
            let welcome_focus = smudge::core::element::FocusTarget::default();

            let toggle = {
                let project_open = project_open.clone();
                move || project_open.update(|open| *open = !*open)
            };
            let pick = {
                let project = project.clone();
                let project_open = project_open.clone();
                let store = Rc::clone(&store);
                move |dir: String| {
                    project.set(project_name_from(Some(&dir)));
                    store.borrow_mut().set_project(Some(dir));
                    project_open.set(false);
                }
            };
            let browse = {
                let store = Rc::clone(&store);
                #[cfg(not(target_arch = "wasm32"))]
                let project = project.clone();
                #[cfg(target_arch = "wasm32")]
                let _ = &project;
                let picker_open = picker_open.clone();
                let picker_path = picker_path.clone();
                let picker_listing = picker_listing.clone();
                let picker_asked = picker_asked.clone();
                move || {
                    #[cfg(not(target_arch = "wasm32"))]
                    if let Some(picked) = crate::smudge_app::images::pick_folder() {
                        project.set(project_name_from(Some(&picked)));
                        store.borrow_mut().set_project(Some(picked));
                        return;
                    }
                    let start = store.borrow().session_dir().map(str::to_owned);
                    picker_path.set(start.clone().unwrap_or_default());
                    picker_listing.set(None);
                    let id = store.borrow_mut().ask_folders(start.as_deref());
                    picker_asked.set(Some(id));
                    picker_open.set(true);
                }
            };

            // The hosted composer calls `Store::prompt`, which needs an
            // active session. On the welcome pane there is none, so the
            // welcome's own send opens the session with `open_with_prompt`
            // and clears the draft, as the egui pane did.
            let submit = {
                let composer_text = composer_text.clone();
                let store = Rc::clone(&store);
                move || {
                    let text = composer_text.get().to_string();
                    if text.trim().is_empty() {
                        return;
                    }
                    let mut store = store.borrow_mut();
                    store.open_with_prompt(&text);
                    // A refused session hands the prompt back; keep it in
                    // the composer instead of dropping what the user typed.
                    match store.take_returned_prompt() {
                        Some(returned) => {
                            composer_text.set(smudge::text::TextDocument::from(returned.as_str()));
                        }
                        None => {
                            composer_text.set(smudge::text::TextDocument::default());
                        }
                    }
                }
            };

            // The menu hangs under the pill: the recent projects, a
            // divider, then the folder picker the egui pane called
            // "Open folder".
            let menu = {
                let projects = projects.clone();
                let pick = pick.clone();
                let browse = browse.clone();
                let project_open = project_open.clone();
                move || {
                    let pick = pick.clone();
                    let browse = browse.clone();
                    let project_open = project_open.clone();
                    let items = projects.clone();
                    column()
                        .width(px(300.0))
                        .padding(px(8.0))
                        .gap(Size {
                            width: 0.0,
                            height: 4.0,
                        })
                        .background(ColorToken::SURFACE)
                        .border(1.0)
                        .border_color(ColorToken::BORDER)
                        .corner_radius(RadiusToken::MEDIUM)
                        .child(for_each(
                            move || items.get(),
                            |dir: &String| dir.clone(),
                            move |dir: String| {
                                let pick = pick.clone();
                                let name = project_name_from(Some(&dir));
                                button(name).on_press(move || pick(dir.clone()))
                            },
                        ))
                        .child(separator())
                        .child(button("Browse...").on_press(move || {
                            project_open.set(false);
                            browse();
                        }))
                }
            };

            let pill = panel()
                .row()
                .height(px(28.0))
                .gap(Size {
                    width: 6.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .padding_xy(Size {
                    width: 10.0,
                    height: 0.0,
                })
                .background(ColorToken::SURFACE)
                .corner_radius(14.0)
                .focusable()
                .accessible_label("Project")
                .child(
                    image(brand::icon_image("folder"))
                        .tint(ColorToken::TEXT_MUTED)
                        .width(px(14.0))
                        .height(px(14.0)),
                )
                .child(
                    label(move || project.get())
                        .text_size(13.0)
                        .text_color(ColorToken::TEXT),
                )
                .child(
                    image(brand::icon_image("chevron-down"))
                        .tint(ColorToken::TEXT_MUTED)
                        .width(px(12.0))
                        .height(px(12.0)),
                )
                .on_press(toggle)
                .overlay(project_open.clone(), Placement::Below, menu);

            // The mark and wordmark over a soft rounded wash. `stack`
            // stretches both children to the header box, so the glow sits
            // behind the centered pair without a paint API.
            let header = stack()
                .width(pct(100.0))
                .height(px(190.0))
                .child(
                    row()
                        .width(pct(100.0))
                        .height(pct(100.0))
                        .align_items(Align::Center)
                        .justify_content(Justify::Center)
                        .child(
                            panel()
                                .width(px(560.0))
                                .height(px(170.0))
                                .background(ColorToken::SURFACE_HOVER)
                                .opacity(0.12)
                                .corner_radius(85.0),
                        ),
                )
                .child(
                    row()
                        .width(pct(100.0))
                        .height(pct(100.0))
                        .align_items(Align::Center)
                        .justify_content(Justify::Center)
                        .gap(Size {
                            width: 14.0,
                            height: 0.0,
                        })
                        .child(
                            image(brand::mark_image_at(WELCOME_MARK_PX))
                                .width(px(WELCOME_MARK_PX))
                                .height(px(WELCOME_MARK_PX)),
                        )
                        .child(
                            label(WELCOME_WORDMARK)
                                .text_size(WELCOME_WORDMARK_PX)
                                .weight(FontWeight::BOLD)
                                .text_color(ColorToken::TEXT),
                        ),
                );

            let cards = {
                let composer_text = composer_text.clone();
                let welcome_focus = welcome_focus.clone();
                let store = Rc::clone(&store);
                let icons = ["lightbulb", "waypoints", "list-todo", "file-text"];
                move || {
                    let mut grid = column().width(pct(100.0)).gap(Size {
                        width: 0.0,
                        height: 8.0,
                    });
                    for (row_index, pair) in SUGGESTIONS.chunks(2).enumerate() {
                        let mut card_row = row()
                            .width(pct(100.0))
                            .gap(Size {
                                width: 8.0,
                                height: 0.0,
                            })
                            .align_items(Align::Stretch);
                        for (col_index, (text, option)) in pair.iter().enumerate() {
                            let composer_text = composer_text.clone();
                            let welcome_focus = welcome_focus.clone();
                            let store = Rc::clone(&store);
                            let text = *text;
                            let option = *option;
                            let tag = suggestion_tag(option);
                            let icon = icons[row_index * 2 + col_index];
                            let mut card = panel()
                                .row()
                                .grow(1.0)
                                .min_width(px(0.0))
                                .min_height(px(56.0))
                                .align_items(Align::Center)
                                .gap(Size {
                                    width: 10.0,
                                    height: 0.0,
                                })
                                .padding(px(12.0))
                                .background(ColorToken::SURFACE)
                                .border(1.0)
                                .border_color(ColorToken::BORDER)
                                .corner_radius(RadiusToken::MEDIUM)
                                .keeps_focus()
                                .accessible_label(text)
                                .child(
                                    image(brand::icon_image(icon))
                                        .tint(ColorToken::TEXT_MUTED)
                                        .width(px(14.0))
                                        .height(px(14.0)),
                                )
                                .child(
                                    label(text)
                                        .grow(1.0)
                                        .text_size(13.0)
                                        .text_color(ColorToken::TEXT_MUTED),
                                );
                            if let Some(tag) = tag {
                                card = card.child(
                                    panel()
                                        .padding_xy(Size {
                                            width: 7.0,
                                            height: 2.0,
                                        })
                                        .background(ColorToken::SURFACE_SELECTED)
                                        .corner_radius(9.0)
                                        .child(
                                            label(tag)
                                                .text_size(10.0)
                                                .text_color(ColorToken::ACCENT),
                                        ),
                                );
                            }
                            card_row = card_row.child(card.on_press(move || {
                                composer_text.set(smudge::text::TextDocument::from(text));
                                if let Some((id, value)) = option {
                                    store.borrow_mut().hold_option(id, value);
                                }
                                welcome_focus.request_focus(None);
                            }));
                        }
                        grid = grid.child(card_row);
                    }
                    grid
                }
            };

            let hint = row()
                .width(pct(100.0))
                .align_items(Align::Center)
                .justify_content(Justify::Center)
                .gap(Size {
                    width: 6.0,
                    height: 0.0,
                })
                .child(
                    panel()
                        .padding_xy(Size {
                            width: 6.0,
                            height: 2.0,
                        })
                        .background(ColorToken::SURFACE_HOVER)
                        .border(1.0)
                        .border_color(ColorToken::BORDER)
                        .corner_radius(5.0)
                        .child(
                            label(WELCOME_HINT_KEYS)
                                .text_size(10.0)
                                .text_color(ColorToken::TEXT_MUTED),
                        ),
                )
                .child(
                    label(WELCOME_HINT_TEXT)
                        .text_size(11.0)
                        .text_color(ColorToken::TEXT_MUTED),
                )
                .accessible_label(WELCOME_HINT);

            let content = column()
                .width(pct(100.0))
                .max_width(px(760.0))
                .gap(Size {
                    width: 0.0,
                    height: 14.0,
                })
                .child(header)
                .child(
                    row()
                        .width(pct(100.0))
                        .padding_xy(Size {
                            width: 12.0,
                            height: 0.0,
                        })
                        .child(pill),
                )
                .child({
                    let key_submit = submit.clone();
                    let picker_open = picker_open.clone();
                    panel()
                        .width(pct(100.0))
                        .focus_target(&welcome_focus)
                        .autofocus_first()
                        .on_key_capture(move |event| {
                            if event.pressed
                                && event.key == Key::Enter
                                && !event.modifiers.shift
                                && !picker_open.get()
                            {
                                key_submit();
                                return Handled::Yes;
                            }
                            Handled::No
                        })
                        .child(super::composer::composer(app.as_ref()))
                        .child(
                            panel()
                                .absolute()
                                .width(px(28.0))
                                .height(px(28.0))
                                .inset(Edges {
                                    top: Length::Auto,
                                    right: px(22.0),
                                    bottom: px(44.0),
                                    left: Length::Auto,
                                })
                                .corner_radius(14.0)
                                .focusable()
                                .accessible_label("Send")
                                .on_press(submit),
                        )
                })
                .child(cards())
                .child(hint);

            panel()
                .width(pct(100.0))
                .height(pct(100.0))
                .padding(px(24.0))
                .align_items(Align::Center)
                .justify_content(Justify::Center)
                .child(content)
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
                    toasts.show_toast(
                        Toast::new("Engine path saved.").kind(NoticeTone::Success.toast_kind()),
                    );
                }
            };
            let check_again = {
                let toasts = toasts.clone();
                move || {
                    toasts.show_toast(
                        Toast::new("Restart kage-desktop after changing the engine path.")
                            .kind(NoticeTone::Info.toast_kind()),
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

/// The help page, opened by `:help`.
///
/// It shows the same shortcut and vim tables the settings dialog reads,
/// plus the `:` commands, so the page cannot drift from the bindings.
#[must_use]
pub fn help_overlay(state: &AppState) -> impl IntoElement {
    let open = state.help_open.clone();
    let close = open.clone();
    modal(open, move || {
        let close = close.clone();
        let mut lines = column().gap(Size {
            width: 0.0,
            height: 2.0,
        });
        for line in help_lines() {
            let color = if line.is_empty() {
                ColorToken::TEXT_MUTED
            } else {
                ColorToken::TEXT
            };
            lines = lines.child(label(line).text_color(color));
        }
        column()
            .width(px(560.0))
            .max_width(pct(92.0))
            .max_height(pct(88.0))
            .padding(px(20.0))
            .gap(Size {
                width: 0.0,
                height: 12.0,
            })
            .background(ColorToken::SURFACE)
            .border(1.0)
            .border_color(ColorToken::BORDER)
            .corner_radius(RadiusToken::LARGE)
            .child(
                row()
                    .align_items(Align::Center)
                    .child(label("Help").text_size(18.0).weight(FontWeight::BOLD))
                    .child(spacer().grow(1.0))
                    .child(button("Close").on_press(move || close.set(false))),
            )
            .child(separator())
            .child(scroll(lines).grow(1.0))
    })
}

/// The in-app folder browser, the fallback when the platform dialog
/// answers nothing.
///
/// It reads the folders of one directory through `store.ask_folders` and
/// `store.folders`, walks home and up, and opens the typed path as the next
/// session's project. The rows are plain buttons, so the same view works
/// without a native dialog.
#[must_use]
pub fn folder_browser(state: &AppState) -> impl IntoElement {
    let open = state.folder_browser_open.clone();
    let close = open.clone();
    let path = state.folder_browser_path.clone();
    let listing = state.folder_browser_listing.clone();
    let asked = state.folder_browser_asked.clone();
    let store = Rc::clone(&state.store);
    let project = state.project_name.clone();
    let projects = state.projects.clone();

    modal(open, move || {
        let close = close.clone();
        let path = path.clone();
        let listing = listing.clone();
        let asked = asked.clone();
        let store = Rc::clone(&store);
        let project = project.clone();
        let projects = projects.clone();

        let browse: Rc<dyn Fn(Option<String>)> = {
            let store = Rc::clone(&store);
            let listing = listing.clone();
            let path = path.clone();
            let asked = asked.clone();
            Rc::new(move |target: Option<String>| {
                listing.set(None);
                if let Some(target) = &target {
                    path.set(target.clone());
                }
                let id = store.borrow_mut().ask_folders(target.as_deref());
                asked.set(Some(id));
            })
        };
        let go: Rc<dyn Fn()> = {
            let browse = Rc::clone(&browse);
            let path = path.clone();
            Rc::new(move || browse(Some(path.get())))
        };
        let open_folder: Rc<dyn Fn()> = {
            let store = Rc::clone(&store);
            let path = path.clone();
            let project = project.clone();
            let projects = projects.clone();
            let close = close.clone();
            Rc::new(move || {
                let value = path.get();
                if value.trim().is_empty() {
                    return;
                }
                store.borrow_mut().set_project(Some(value.clone()));
                project.set(project_name_from(Some(&value)));
                projects.set(store.borrow().projects());
                close.set(false);
            })
        };
        let home: Rc<dyn Fn()> = {
            let browse = Rc::clone(&browse);
            let listing = listing.clone();
            Rc::new(move || {
                if let Some(Ok(listing)) = listing.get()
                    && let Some(home) = listing.home
                {
                    browse(Some(home));
                }
            })
        };
        let up: Rc<dyn Fn()> = {
            let browse = Rc::clone(&browse);
            let listing = listing.clone();
            Rc::new(move || {
                if let Some(Ok(listing)) = listing.get()
                    && let Some(parent) = listing.parent
                {
                    browse(Some(parent));
                }
            })
        };

        let go_key = Rc::clone(&go);
        let path_input = text_input(path.clone()).grow(1.0).on_key_first(
            move |event: &smudge::core::input::KeyEvent| {
                if event.pressed && event.key == smudge::core::input::Key::Enter {
                    go_key();
                    Handled::Yes
                } else {
                    Handled::No
                }
            },
        );

        let waiting = listing.clone();
        let error = listing.clone();
        let empty = listing.clone();
        let truncated = listing.clone();
        let row_listing = listing.clone();
        let key_listing = listing.clone();
        let row_browse = Rc::clone(&browse);
        let folders = for_each(
            move || match key_listing.get() {
                Some(Ok(listing)) => listing.folders,
                _ => Vec::new(),
            },
            |name| name.clone(),
            move |name| {
                let browse = Rc::clone(&row_browse);
                let listing = row_listing.clone();
                let name_for_press = name.clone();
                button(name).on_press(move || {
                    if let Some(Ok(listing)) = listing.get() {
                        browse(Some(join_folder(&listing.path, &name_for_press)));
                    }
                })
            },
        )
        .column()
        .gap(Size {
            width: 0.0,
            height: 2.0,
        });

        let home_press = Rc::clone(&home);
        let up_press = Rc::clone(&up);
        let go_press = Rc::clone(&go);
        let open_press = Rc::clone(&open_folder);
        let close_press = close.clone();
        column()
            .width(px(520.0))
            .max_width(pct(92.0))
            .max_height(pct(88.0))
            .padding(px(20.0))
            .gap(Size {
                width: 0.0,
                height: 10.0,
            })
            .background(ColorToken::SURFACE)
            .border(1.0)
            .border_color(ColorToken::BORDER)
            .corner_radius(RadiusToken::LARGE)
            .child(
                row()
                    .align_items(Align::Center)
                    .child(
                        label("Open folder")
                            .text_size(18.0)
                            .weight(FontWeight::BOLD),
                    )
                    .child(spacer().grow(1.0))
                    .child(button("Cancel").on_press(move || close_press.set(false))),
            )
            .child(
                label("A folder on the machine kage runs on. The next session opens there.")
                    .text_color(ColorToken::TEXT_MUTED),
            )
            .child(
                row()
                    .gap(Size {
                        width: 6.0,
                        height: 0.0,
                    })
                    .align_items(Align::Center)
                    .child(button("Home").on_press(move || home_press()))
                    .child(button("Up").on_press(move || up_press()))
                    .child(path_input)
                    .child(button("Go").on_press(move || go_press()))
                    .child(button("Open").primary().on_press(move || open_press())),
            )
            .child(show(
                move || waiting.get().is_none(),
                || label("Listing...").text_color(ColorToken::TEXT_MUTED),
            ))
            .child(for_each(
                move || match error.get() {
                    Some(Err(why)) => vec![why],
                    _ => Vec::new(),
                },
                |why| why.clone(),
                |why| label(why).text_color(ColorToken::ERROR),
            ))
            .child(show(
                move || matches!(empty.get(), Some(Ok(listing)) if listing.folders.is_empty()),
                || label("No folders inside.").text_color(ColorToken::TEXT_MUTED),
            ))
            .child(scroll(folders).height(px(260.0)))
            .child(show(
                move || matches!(truncated.get(), Some(Ok(listing)) if listing.truncated),
                || {
                    label("More folders than shown; type a path to go further.")
                        .text_color(ColorToken::TEXT_MUTED)
                },
            ))
    })
}
