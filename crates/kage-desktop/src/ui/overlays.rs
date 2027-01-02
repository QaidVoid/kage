//! The layers over the transcript: find bar, toasts, splash, welcome,
//! setup, the gate banner, the vim command line and the modeline.
//!
//! Each view takes the shared [`AppState`] and clones the handles it needs
//! before building, so the smudge closures can live for the whole app. The
//! pure types at the top are what the tests exercise: they hold no widget.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use kage_core::keymap::DESKTOP_COMMANDS;
use smudge::core::element::Placement;
use smudge::core::input::Handled;
use smudge::core::window::Cursor;
use smudge::prelude::*;
use smudge::widgets::toast_host_at;
use web_time::Instant;

use crate::gate::Report;
use crate::shortcuts::Shortcuts;
use crate::transport::State;
use crate::ui::brand;
use crate::ui::bridge::{AppState, project_name_from};
use crate::ui::find;
use crate::ui::keyboard::live_cap;
use crate::ui::settings::{self, Section};
use crate::ui::vim;

/// The most toasts the shell shows at once. A newer toast closes the oldest.
pub const TOAST_LIMIT: usize = 5;

/// Where the shell stacks its toasts.
pub const TOAST_PLACEMENT: Placement = Placement::BottomRight;

/// How long the boot splash takes to fade out.
pub const FADE: Duration = Duration::from_millis(300);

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
        match state {
            State::Connected if answered => Self::Fading(Instant::now()),
            State::Connecting | State::Connected => Self::Showing,
            State::Refused(_) | State::Reconnecting { .. } | State::Closed => Self::Gone,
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

/// The mode `option` of a suggestion card turns on, if what the prompt goes
/// to has it. An external agent gets the text alone.
fn offered(state: &AppState, option: Option<(&'static str, &str)>) -> Option<&'static str> {
    let modes = state.store.borrow().modes();
    let (id, _) = option?;
    let has = if id == "swarm" {
        modes.swarm
    } else {
        modes.plan
    };
    has.map(|_| id)
}

/// Turns on the mode of a pressed suggestion card, which `option` names, in
/// place of the one `suggested` says the card before it turned on. Swarm
/// mode asks first where the user wants that.
fn take_mode(
    state: &AppState,
    suggested: &Cell<Option<&'static str>>,
    option: Option<&'static str>,
) {
    let mut store = state.store.borrow_mut();
    match suggested.take() {
        Some("swarm") => _ = store.set_option("swarm", "off"),
        Some(_) => _ = store.exit_plan(),
        None => {}
    }
    let on = match option {
        Some("swarm") if store.swarm_on() => false,
        Some("swarm") => store.prefs().confirm_swarm || store.set_option("swarm", "on"),
        Some(_) => store.enter_plan(),
        None => false,
    };
    let asks = on && option == Some("swarm") && store.prefs().confirm_swarm;
    drop(store);
    suggested.set(option.filter(|_| on));
    if asks {
        state.swarm_dialog_open.set(true);
    }
}

/// The splash mark's height, the egui design's 44px.
pub const SPLASH_MARK_PX: f32 = 44.0;

/// The word the welcome pane paints beside the mark.
pub const WELCOME_WORDMARK: &str = "kage";

/// The wordmark's size, as the task's target draws it.
pub const WELCOME_WORDMARK_PX: f32 = 60.0;

/// The mark's height, as the egui welcome drew it.
pub const WELCOME_MARK_PX: f32 = 76.0;

/// What the welcome hint says its key cap opens.
pub const WELCOME_HINT_TEXT: &str = "commands and sessions";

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

/// The help page's lines: what `keys` run, the vim keys and the `:`
/// commands.
///
/// The overlay renders these as text, and a headless test can check the
/// page without building a window.
#[must_use]
pub fn help_lines(keys: &Shortcuts) -> Vec<String> {
    let mut lines = vec!["Shortcuts".to_owned()];
    for command in DESKTOP_COMMANDS {
        if let Some(key) = keys.label(command.rhs) {
            lines.push(format!("{key}  {}", command.label));
        }
    }
    lines.push(String::new());
    lines.push("Vim keys".to_owned());
    for row in &settings::VIM_ROWS {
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

/// The folder that holds `path`, when its text names one.
#[must_use]
pub fn parent_folder(path: &str) -> Option<String> {
    let path = path.trim().trim_end_matches(['/', '\\']);
    let cut = path.rfind(['/', '\\'])?;
    Some(path[..cut.max(1)].to_owned())
}

/// The find bar, with its counter and its next and previous buttons.
#[must_use]
pub fn find_bar(state: &AppState) -> Element<Slot> {
    let open = state.find_open.clone();
    let text = state.find_query.clone();
    let matches = state.find_matches.clone();
    let current = state.find_current.clone();
    let (store, tick) = (Rc::clone(&state.store), state.engine_tick.clone());

    let when = open.clone();
    show(
        move || when.get(),
        move || {
            let text = text.clone();
            let searched = text.clone();
            let matches = matches.clone();
            let current = current.clone();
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
                        // Shift+Enter steps back, plain Enter forward.
                        current.set(find::step_match(
                            current.get(),
                            total,
                            event.modifiers.shift,
                        ));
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
                move || {
                    open.set(false);
                    text.set(String::new());
                    matches.set(Vec::new());
                    current.set(0);
                }
            };
            row()
                .width(pct(100.0))
                .justify_content(Justify::End)
                .padding_xy(Size {
                    width: FIND_BAND_PX,
                    height: FIND_BAND_PY,
                })
                .child(
                    column()
                        .width(px(FIND_BAR_W))
                        .max_width(pct(100.0))
                        .background(super::kage_palette::KAGE_MENU)
                        .border(1.0)
                        .border_color(super::kage_palette::KAGE_LINE)
                        .corner_radius(10.0)
                        .child(
                            row()
                                .width(pct(100.0))
                                .height(px(FIND_BAR_H))
                                .align_items(Align::Center)
                                .gap(Size {
                                    width: 8.0,
                                    height: 0.0,
                                })
                                .padding_xy(Size {
                                    width: 8.0,
                                    height: 0.0,
                                })
                                .child(find_icon("search", 14.0))
                                .child(
                                    text_input(text)
                                        .placeholder(find::FIND_LABEL)
                                        .grow(1.0)
                                        .background(Color::TRANSPARENT)
                                        .autofocus()
                                        .on_key_first(enter),
                                )
                                .child(
                                    label(counter)
                                        .font_size(11.0)
                                        .font_family(FontFamily::Monospace)
                                        .text_color(super::kage_palette::KAGE_FAINT),
                                )
                                .child(small_icon_button(
                                    "chevron-up",
                                    "Previous match (Shift+Enter)",
                                    prev,
                                ))
                                .child(small_icon_button(
                                    "chevron-down",
                                    "Next match (Enter)",
                                    next,
                                ))
                                .child(small_icon_button("x", "Close (Esc)", close)),
                        )
                        .child(find_older(searched, &store, tick.clone())),
                )
        },
    )
}

/// The width the welcome composer, cards and hint share.
const WELCOME_W: f32 = 728.0;
/// The room under the wordmark, above the project pill.
const WORDMARK_MB: f32 = 30.0;
/// How far the project pill sits in from the composer's left edge.
const PILL_ML: f32 = 12.0;
/// The room between the project pill and the composer.
const PILL_TO_COMPOSER: f32 = 8.0;
/// The room between the composer and the suggestion cards.
const COMPOSER_TO_CARDS: f32 = 16.0;
/// The welcome project pill's height.
const PILL_H: f32 = 28.0;
/// The project menu's width.
const PROJECT_MENU_W: f32 = 320.0;
/// How many recent projects the menu lists.
const PROJECT_MENU_ROWS: usize = 8;
/// How far the project menu sits in from the pill's left edge.
const PROJECT_MENU_INDENT: f32 = 10.0;
/// How far the project menu drops below the pill.
const PROJECT_MENU_DROP: f32 = 7.0;

/// One row of the project menu: a faint leading icon in a hover-filled
/// row named `name`. The caller adds the text and the press.
fn project_menu_row(name: String, icon: &'static str) -> Element<Panel> {
    panel()
        .row()
        .width(pct(100.0))
        .align_items(Align::Center)
        .gap(Size {
            width: 10.0,
            height: 0.0,
        })
        .padding_xy(Size {
            width: 9.0,
            height: 7.0,
        })
        .corner_radius(8.0)
        .hover(|patch| patch.background(super::kage_palette::KAGE_SELECTED))
        .activate_on_keys()
        .role(smudge::core::semantics::Role::Button)
        .accessible_label(name)
        .cursor(Cursor::Pointer)
        .child(
            image(brand::icon_image(icon))
                .tint(super::kage_palette::KAGE_FAINT)
                .width(px(14.0))
                .height(px(14.0)),
        )
}

/// A suggestion card's tag pill: violet for `swarm`, the accent for
/// `plan`.
fn suggestion_tag_view(tag: &'static str) -> Element<Panel> {
    let (ink, fill) = if tag == "swarm" {
        (
            super::kage_palette::KAGE_DONE,
            super::kage_palette::KAGE_DONE_SOFT,
        )
    } else {
        (
            super::kage_palette::KAGE_ACCENT,
            super::kage_palette::KAGE_ACCENT_SOFT,
        )
    };
    panel()
        .shrink(0.0)
        .padding_xy(Size {
            width: 7.0,
            height: 1.0,
        })
        .background(fill)
        .corner_radius(999.0)
        .child(label(tag).font_size(11.0).text_color(ink))
}

/// The line under the find bar while `query` cannot reach the older
/// messages, since they are not loaded.
fn find_older(
    query: RwSignal<String>,
    store: &Rc<super::StoreCell>,
    tick: RwSignal<u64>,
) -> Element<Slot> {
    let (read, store) = (Rc::clone(store), Rc::clone(store));
    for_each(
        move || {
            tick.get();
            let store = read.borrow();
            let left = query.with(|query| !query.is_empty()) && store.has_older();
            left.then(|| store.loads_all_older()).into_iter().collect()
        },
        |loading| *loading,
        move |loading| {
            let store = Rc::clone(&store);
            let line = row()
                .width(pct(100.0))
                .align_items(Align::Center)
                .gap(Size {
                    width: 8.0,
                    height: 0.0,
                })
                .padding_edges(smudge::core::style::Edges {
                    top: 0.0,
                    right: 8.0,
                    bottom: 8.0,
                    left: 8.0,
                });
            let note = |text: &'static str| {
                label(text)
                    .font_size(12.0)
                    .text_color(super::kage_palette::KAGE_MUTED)
                    .grow(1.0)
            };
            if loading {
                line.child(note("Loading earlier messages\u{2026}"))
            } else {
                line.child(note("Earlier messages are not loaded.")).child(
                    button("")
                        .accessible_label("Search Them Too")
                        .child(
                            label("Search Them Too")
                                .font_size(12.0)
                                .text_color(super::kage_palette::KAGE_ACCENT),
                        )
                        .cursor(Cursor::Pointer)
                        .on_press(move || store.borrow_mut().load_all_older()),
                )
            }
        },
    )
}

/// The find bar's width, height and the band it floats in.
const FIND_BAR_W: f32 = 340.0;
const FIND_BAR_H: f32 = 42.0;
const FIND_BAND_PX: f32 = 10.0;
const FIND_BAND_PY: f32 = 6.0;

/// A muted Lucide icon of the find bar.
fn find_icon(name: &'static str, side: f32) -> Element<ImageView> {
    image(brand::icon_image(name))
        .tint(super::kage_palette::KAGE_FAINT)
        .width(px(side))
        .height(px(side))
}

/// One of the find bar's quiet 20px icon buttons.
pub(super) fn small_icon_button(
    name: &'static str,
    accessible: &'static str,
    on_press: impl FnMut() + 'static,
) -> Element<Panel> {
    panel()
        .width(px(20.0))
        .height(px(20.0))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .corner_radius(4.0)
        .hover(|patch| patch.background(super::kage_palette::KAGE_FILL_HOVER))
        .activate_on_keys()
        .role(smudge::core::semantics::Role::Button)
        .accessible_label(accessible)
        .child(find_icon(name, 14.0))
        .cursor(Cursor::Pointer)
        .on_press(on_press)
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
    let when_visible = splash.clone();
    let when_visible = move || when_visible.get().visible();
    let fade = splash.clone();
    show(
        move || when.get().visible(),
        move || {
            let fade_style = fade.clone();
            // A full-window panel: `absolute` alone keeps the static
            // position after the shell, so every edge is pinned instead.
            // The content stacks in a column, the mark over the wordmark,
            // centered like the egui splash.
            panel()
                .width(pct(100.0))
                .height(pct(100.0))
                .background(ColorToken::SURFACE)
                .opacity(move || {
                    if matches!(fade_style.get(), Splash::Showing) {
                        1.0
                    } else {
                        0.0
                    }
                })
                .transition(Spring::SNAPPY)
                .align_items(Align::Center)
                .justify_content(Justify::Center)
                .child(
                    column()
                        .align_items(Align::Center)
                        .gap(Size {
                            width: 0.0,
                            height: 12.0,
                        })
                        .child(brand::working_mark(SPLASH_MARK_PX))
                        .child(label("kage").font_size(40.0).font_weight(700))
                        .child(label("Connecting\u{2026}").text_color(ColorToken::TEXT_MUTED)),
                )
        },
    )
    // The containing block of the splash is this wrapper, so the wrapper
    // is what must cover the window: an absolute child alone kept the
    // wrapper's static position at the bottom of the shell. Hidden while
    // the splash is gone, because a pinned empty wrapper still takes every
    // press and would leave the shell under it dead.
    .absolute()
    .inset(smudge::core::style::Edges::all(
        smudge::core::style::Length::Px(0.0),
    ))
    .hidden(move || !when_visible())
}

// Smudge does not store a light/dark flag on Theme. Use the active palette's
// surface, not the OS preference, so named themes also pick the right art.
fn welcome_art_is_dark(theme: &Theme) -> bool {
    let Color { r, g, b, .. } = theme.color(ColorToken::SURFACE);
    u16::from(r) + u16::from(g) + u16::from(b) < 3 * 128
}

/// The glow behind the welcome screen. Only the variant the theme draws is
/// decoded, because each one holds 2.25 MiB of pixels.
fn welcome_glow() -> Element<Canvas> {
    let shadow = std::cell::OnceCell::new();
    let dawn = std::cell::OnceCell::new();
    canvas(move |painter| {
        let source = if welcome_art_is_dark(painter.theme()) {
            shadow.get_or_init(|| smudge::image::load_image_bytes(crate::assets::WELCOME_GLOW_PNG))
        } else {
            dawn.get_or_init(|| {
                smudge::image::load_image_bytes(crate::assets::WELCOME_GLOW_DAWN_PNG)
            })
        };
        if let Some(glow) = source.image() {
            // Draw the pane-width square from the top left. Canvas clips
            // the excess at the pane edge, without sizing the pane to it.
            let width = painter.size().width;
            painter.image(&glow, Rect::new(0.0, 0.0, width, width), None);
        }
    })
    .absolute()
    .inset(smudge::core::style::Edges::all(Length::Px(0.0)))
}

fn welcome_wordmark() -> Element<Canvas> {
    use super::kage_palette::{KAGE_ACCENT_SOFT, KAGE_INK_STRONG};

    const MARK_WIDTH: f32 = WELCOME_MARK_PX * (240.0 / 228.0);
    const GAP: f32 = 16.0;
    const SHADOW_OFFSET: f32 = 4.2;

    let source = brand::mark_image_at(MARK_WIDTH);
    let ink = TextStyle {
        family: smudge::text::FontFamily::named("Schibsted Grotesk"),
        size: WELCOME_WORDMARK_PX,
        weight: FontWeight::EXTRA_BOLD,
        italic: false,
        line_height: 1.0,
        color: KAGE_INK_STRONG.into(),
    };
    let shade = TextStyle {
        color: KAGE_ACCENT_SOFT.into(),
        ..ink.clone()
    };
    let name = TextLayout::new(WELCOME_WORDMARK, &ink, None).size();
    canvas(move |painter| {
        let total = MARK_WIDTH + GAP + name.width.ceil();
        let left = ((painter.size().width - total) * 0.5).round();
        if let Some(mark) = source.image() {
            painter.image(
                &mark,
                Rect::new(left, 0.0, left + MARK_WIDTH, WELCOME_MARK_PX),
                None,
            );
        }
        let x = left + MARK_WIDTH + GAP;
        let y = (WELCOME_MARK_PX - name.height) * 0.5;
        painter.text_styled(
            WELCOME_WORDMARK,
            Point {
                x: x + SHADOW_OFFSET,
                y: y + SHADOW_OFFSET,
            },
            &shade,
        );
        painter.text_styled(WELCOME_WORDMARK, Point { x, y }, &ink);
    })
    .width(pct(100.0))
    .height(px(WELCOME_MARK_PX))
    .shrink(0.0)
    .role(smudge::core::semantics::Role::Label)
    .accessible_label(WELCOME_WORDMARK)
}

/// What the welcome pane says instead of its suggestions while there is no
/// model to talk to, with the way to get one.
fn provider_card(app: &Rc<AppState>) -> Element<Panel> {
    let app = Rc::clone(app);
    row()
        .width(pct(100.0))
        .align_items(Align::Center)
        .gap(Size {
            width: 12.0,
            height: 0.0,
        })
        .padding_xy(Size {
            width: 14.0,
            height: 12.0,
        })
        .border(1.0)
        .border_color(super::kage_palette::KAGE_LINE)
        .corner_radius(12.0)
        .child(
            column()
                .grow(1.0)
                .min_width(px(0.0))
                .gap(Size {
                    width: 0.0,
                    height: 2.0,
                })
                .child(
                    label("Add a model provider to begin")
                        .font_size(13.0)
                        .font_weight(600)
                        .text_color(super::kage_palette::KAGE_INK),
                )
                .child(
                    label("Sign in, or use an API key or a server of your own.")
                        .font_size(12.5)
                        .text_color(super::kage_palette::KAGE_MUTED),
                ),
        )
        .child(
            button("Add Provider")
                .primary()
                .cursor(Cursor::Pointer)
                .on_press(move || {
                    app.settings_section.set(Section::Providers as usize);
                    app.open_settings();
                }),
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
            let store = Rc::clone(&app.store);

            let hint_keys = app.keys.clone();

            let toggle = {
                let project_open = project_open.clone();
                move || project_open.update(|open| *open = !*open)
            };
            let pick = {
                let app = Rc::clone(&app);
                move |dir: String| {
                    app.choose_project(dir);
                    app.welcome_project_open.set(false);
                }
            };
            let browse = {
                let app = Rc::clone(&app);
                move || {
                    #[cfg(not(target_arch = "wasm32"))]
                    crate::file_dialog::show(crate::file_dialog::Dialog::Folder, {
                        let app = Rc::clone(&app);
                        move |picked| match picked {
                            Ok(Some(path)) => {
                                app.choose_project(path.to_string_lossy().into_owned());
                            }
                            Ok(None) => {}
                            Err(reason) => {
                                crate::warn(&reason);
                                app.open_folder_browser();
                            }
                        }
                    });
                    #[cfg(target_arch = "wasm32")]
                    app.open_folder_browser();
                }
            };

            let menu = {
                let projects = projects.clone();
                let store = Rc::clone(&store);
                let project_open = project_open.clone();
                move || {
                    let pick = pick.clone();
                    let browse = browse.clone();
                    let project_open = project_open.clone();
                    let current = store.borrow().session_dir().map(str::to_owned);
                    let mut menu = column()
                        .width(px(PROJECT_MENU_W))
                        .padding(px(5.0))
                        .background(super::kage_palette::KAGE_BG)
                        .border(1.0)
                        .border_color(super::kage_palette::KAGE_LINE)
                        .corner_radius(12.0)
                        .child(
                            label("PROJECT")
                                .font_size(11.0)
                                .font_weight(600)
                                .text_color(super::kage_palette::KAGE_FAINT)
                                .padding_edges(smudge::core::style::Edges {
                                    top: 6.0,
                                    right: 9.0,
                                    bottom: 3.0,
                                    left: 9.0,
                                }),
                        );
                    for dir in projects.get().into_iter().take(PROJECT_MENU_ROWS) {
                        let pick = pick.clone();
                        let checked = current.as_deref() == Some(dir.as_str());
                        let name = project_name_from(Some(&dir));
                        let lines = column()
                            .grow(1.0)
                            .min_width(px(0.0))
                            .child(
                                label(name.clone())
                                    .font_size(13.0)
                                    .text_color(super::kage_palette::KAGE_INK)
                                    .max_lines(Some(1)),
                            )
                            .child(
                                label(dir.clone())
                                    .font_size(12.0)
                                    .text_color(super::kage_palette::KAGE_FAINT)
                                    .max_lines(Some(1))
                                    .truncate(Truncate::Start),
                            );
                        let mut row = project_menu_row(name, "folder").child(lines);
                        if checked {
                            row = row.child(
                                image(brand::icon_image("check"))
                                    .tint(super::kage_palette::KAGE_ACCENT)
                                    .width(px(14.0))
                                    .height(px(14.0)),
                            );
                        }
                        menu = menu.child(row.on_press(move || pick(dir.clone())));
                    }
                    menu.child(
                        panel()
                            .width(pct(100.0))
                            .height(px(1.0))
                            .margin(px(4.0))
                            .background(super::kage_palette::KAGE_LINE),
                    )
                    .child(
                        project_menu_row("Open folder\u{2026}".to_owned(), "plus")
                            .child(
                                label("Open folder\u{2026}")
                                    .font_size(13.0)
                                    .text_color(super::kage_palette::KAGE_INK),
                            )
                            .on_press(move || {
                                project_open.set(false);
                                browse();
                            }),
                    )
                }
            };

            let pill = panel()
                .row()
                .height(px(PILL_H))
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
                .activate_on_keys()
                .accessible_label("Project")
                .child(
                    image(brand::icon_image("folder"))
                        .tint(ColorToken::TEXT_MUTED)
                        .width(px(14.0))
                        .height(px(14.0)),
                )
                .child(
                    label(move || project.get())
                        .font_size(13.0)
                        .text_color(ColorToken::TEXT),
                )
                .child(
                    image(brand::icon_image("chevron-down"))
                        .tint(ColorToken::TEXT_MUTED)
                        .width(px(12.0))
                        .height(px(12.0)),
                )
                .cursor(Cursor::Pointer)
                .on_press(toggle)
                .overlay(
                    project_open.clone(),
                    Placement::At(smudge::core::geometry::Point {
                        x: PROJECT_MENU_INDENT,
                        y: PILL_H + PROJECT_MENU_DROP,
                    }),
                    menu,
                );

            let cards = {
                let app = Rc::clone(&app);
                let suggested = Rc::new(Cell::new(None));
                let icons = ["lightbulb", "waypoints", "list-todo", "file-text"];
                move || {
                    let mut cards = grid([Track::Fr(1.0), Track::Fr(1.0)])
                        .width(pct(100.0))
                        .gap(Size {
                            width: 8.0,
                            height: 8.0,
                        });
                    for (index, (text, option)) in SUGGESTIONS.iter().enumerate() {
                        let app = Rc::clone(&app);
                        let suggested = Rc::clone(&suggested);
                        let text = *text;
                        let option = *option;
                        let mut card = panel()
                            .row()
                            .min_width(px(0.0))
                            .align_items(Align::Center)
                            .gap(Size {
                                width: 10.0,
                                height: 0.0,
                            })
                            .padding_xy(Size {
                                width: 13.0,
                                height: 11.0,
                            })
                            .border(1.0)
                            .border_color(super::kage_palette::KAGE_LINE)
                            .corner_radius(12.0)
                            .hover(|patch| {
                                patch
                                    .background(super::kage_palette::KAGE_HOVER)
                                    .border_color(super::kage_palette::KAGE_LINE_STRONG)
                            })
                            .keeps_focus()
                            .role(smudge::core::semantics::Role::Button)
                            .accessible_label(text)
                            .child(
                                image(brand::icon_image(icons[index]))
                                    .tint(super::kage_palette::KAGE_FAINT)
                                    .width(px(14.0))
                                    .height(px(14.0)),
                            )
                            .child(
                                label(text)
                                    .grow(1.0)
                                    .shrink(1.0)
                                    .min_width(px(0.0))
                                    .font_size(13.0)
                                    .text_color(super::kage_palette::KAGE_MUTED),
                            );
                        if let Some(tag) = suggestion_tag(option) {
                            let (app, tick) = (Rc::clone(&app), app.engine_tick.clone());
                            card = card.child(show(
                                move || {
                                    tick.with(|_| ());
                                    offered(&app, option).is_some()
                                },
                                move || suggestion_tag_view(tag),
                            ));
                        }
                        cards = cards.child(card.cursor(Cursor::Pointer).on_press(move || {
                            app.draft.replace(text.into());
                            app.composer_focus.request_focus(None);
                            take_mode(&app, &suggested, offered(&app, option));
                        }));
                    }
                    cards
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
                .child(live_cap(&hint_keys, "action:OpenCommandPalette", |keys| {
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
                            label(keys)
                                .font_size(10.0)
                                .text_color(ColorToken::TEXT_MUTED),
                        )
                }))
                .child(
                    label(WELCOME_HINT_TEXT)
                        .font_size(11.0)
                        .text_color(ColorToken::TEXT_MUTED),
                );

            let content = column()
                .width(pct(100.0))
                .max_width(px(WELCOME_W))
                .child(welcome_wordmark())
                .child(
                    row()
                        .width(pct(100.0))
                        .padding_edges(smudge::core::style::Edges {
                            top: WORDMARK_MB,
                            right: 0.0,
                            bottom: PILL_TO_COMPOSER,
                            left: PILL_ML,
                        })
                        .child(pill),
                )
                .child(
                    panel()
                        .width(pct(100.0))
                        .autofocus_first()
                        .child(super::composer::composer(app.as_ref())),
                )
                .child(
                    column()
                        .width(pct(100.0))
                        .padding_edges(smudge::core::style::Edges {
                            top: COMPOSER_TO_CARDS,
                            right: 0.0,
                            bottom: 0.0,
                            left: 0.0,
                        })
                        .gap(Size {
                            width: 0.0,
                            height: 14.0,
                        })
                        .child(show(
                            {
                                let app = Rc::clone(&app);
                                move || {
                                    app.engine_tick.get();
                                    app.store.borrow().no_model()
                                }
                            },
                            {
                                let app = Rc::clone(&app);
                                move || provider_card(&app)
                            },
                        ))
                        .child(cards().hidden({
                            let app = Rc::clone(&app);
                            move || {
                                app.engine_tick.get();
                                app.store.borrow().no_model()
                            }
                        }))
                        .child(hint),
                );

            let stack = column()
                .padding_edges(move || smudge::core::style::Edges {
                    top: 40.0,
                    right: 24.0,
                    bottom: 16.0 + smudge::core::window::size().height * 0.12,
                    left: 24.0,
                })
                .align_items(Align::Center)
                .child(content);
            // Center the stack when it fits. On short windows its viewport
            // shrinks and scrolls, while the glow stays fixed to the pane.
            column()
                .grow(1.0)
                .min_height(px(0.0))
                .justify_content(Justify::Center)
                .child(welcome_glow())
                .child(scroll(stack).min_height(px(0.0)))
        },
    )
}
/// The setup screen, when the local engine refused to start.
#[cfg(not(target_arch = "wasm32"))]
#[must_use]
pub fn setup_screen(state: &AppState) -> Element<Slot> {
    super::setup::setup_screen(state)
}

/// An empty setup slot in the browser, which cannot install or run a local engine.
#[cfg(target_arch = "wasm32")]
#[must_use]
pub fn setup_screen(_state: &AppState) -> Element<Slot> {
    show(|| false, panel).absolute().hidden(true)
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
                            .font_weight(600),
                    )
                    .child(button("Dismiss").cursor(Cursor::Pointer).on_press(dismiss)),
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
                .child(label(":").font_weight(700))
                .child(label(move || command.get()).grow(1.0))
        },
    )
}

/// The folder of the open session, or the one a new session opens in.
fn shown_dir(store: &crate::store::Store) -> Option<String> {
    match store.active_session() {
        Some(session) => session.cwd.clone(),
        None => store.session_dir().map(str::to_owned),
    }
}

/// The vim modeline, when vim mode is on.
#[must_use]
pub fn vim_modeline(state: &AppState) -> Element<Slot> {
    let enabled = state.vim_enabled.clone();
    let mode = state.vim_mode.clone();
    let cursor = state.vim_cursor.clone();
    let rows = state.transcript_rows.clone();
    let command_open = state.vim_command_open.clone();
    let command = state.vim_command.clone();
    let store = Rc::clone(&state.store);

    let when = enabled.clone();
    show(
        move || when.get(),
        move || {
            let mode = mode.clone();
            let cursor = cursor.clone();
            let rows = rows.clone();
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
                            let total = rows.with(Vec::len);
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
                                path: shown_dir(&store.borrow()),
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
            .child(label(title).font_size(18.0).font_weight(600))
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
    let keys = state.keys.clone();
    modal(open, move || {
        let close = close.clone();
        let mut lines = column().gap(Size {
            width: 0.0,
            height: 2.0,
        });
        for line in keys.with(help_lines) {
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
                    .child(label("Help").font_size(18.0).font_weight(700))
                    .child(spacer().grow(1.0))
                    .child(
                        button("Close")
                            .cursor(Cursor::Pointer)
                            .on_press(move || close.set(false)),
                    ),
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
pub fn folder_browser(state: &Rc<AppState>) -> impl IntoElement + use<> {
    let state = Rc::clone(state);
    modal(state.folder_browser_open.clone(), move || {
        let close = state.folder_browser_open.clone();
        let path = state.folder_browser_path.clone();
        let listing = state.folder_browser_listing.clone();
        let on = |press: fn(&AppState)| {
            let state = Rc::clone(&state);
            move || press(&state)
        };
        let go: fn(&AppState) =
            |state| state.browse_folder(Some(state.folder_browser_path.read(Clone::clone)));

        let go_key = on(go);
        let path_input = text_input(path).grow(1.0).on_key_first(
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
        let row_state = Rc::clone(&state);
        let folders = for_each(
            move || match key_listing.get() {
                Some(Ok(listing)) => listing.folders,
                _ => Vec::new(),
            },
            |name| name.clone(),
            move |name| {
                let state = Rc::clone(&row_state);
                let listing = row_listing.clone();
                let name_for_press = name.clone();
                button(name).cursor(Cursor::Pointer).on_press(move || {
                    if let Some(Ok(listing)) = listing.get() {
                        state.browse_folder(Some(join_folder(&listing.path, &name_for_press)));
                    }
                })
            },
        )
        .column()
        .gap(Size {
            width: 0.0,
            height: 2.0,
        });

        column()
            .width(px(520.0))
            .max_width(pct(92.0))
            .max_height(pct(88.0))
            .padding(px(16.0))
            .gap(Size {
                width: 0.0,
                height: 8.0,
            })
            .background(ColorToken::SURFACE)
            .border(1.0)
            .border_color(ColorToken::BORDER)
            .corner_radius(RadiusToken::LARGE)
            .accessible_label("Open folder")
            .child(
                row()
                    .gap(Size {
                        width: 6.0,
                        height: 0.0,
                    })
                    .align_items(Align::Center)
                    .child(
                        label("Open folder")
                            .font_size(18.0)
                            .font_weight(700)
                            .grow(1.0),
                    )
                    .child(
                        button("Home")
                            .cursor(Cursor::Pointer)
                            .on_press(on(|state| state.browse_folder(None))),
                    )
                    .child(
                        button("Up")
                            .cursor(Cursor::Pointer)
                            .on_press(on(AppState::browse_up)),
                    ),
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
                    .child(path_input)
                    .child(button("Go").cursor(Cursor::Pointer).on_press(on(go))),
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
            .child(scroll(folders).height(px(260.0)).min_height(px(0.0)))
            .child(show(
                move || matches!(truncated.get(), Some(Ok(listing)) if listing.truncated),
                || {
                    label("More folders than shown; type a path to go further.")
                        .text_color(ColorToken::TEXT_MUTED)
                },
            ))
            .child(
                row()
                    .shrink(0.0)
                    .justify_content(Justify::End)
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .child(
                        button("Cancel")
                            .cursor(Cursor::Pointer)
                            .on_press(move || close.set(false)),
                    )
                    .child(
                        button("Open")
                            .primary()
                            .cursor(Cursor::Pointer)
                            .on_press(on(AppState::open_browser_folder)),
                    ),
            )
    })
}
