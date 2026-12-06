//! Content and headless rendering checks for the welcome pane.

use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

use kage_desktop::smudge_app::brand::MARK_SHADOW_BYTES;
use kage_desktop::smudge_app::overlays::{
    SUGGESTIONS, WELCOME_HINT, WELCOME_HINT_KEYS, WELCOME_HINT_TEXT, WELCOME_MARK_PX,
    WELCOME_WORDMARK, WELCOME_WORDMARK_PX, suggestion_tag, welcome_pane,
};
use kage_desktop::smudge_app::{bridge::AppState, fonts, theme};
use kage_desktop::store::Store;
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::input::{InputEvent, PointerButton};
use smudge::core::paint::{DisplayItem, PaintOp};
use smudge::core::semantics::Role;
use smudge::core::window::WindowState;
use smudge::prelude::*;
use smudge_cpu::CpuRenderer;

#[test]
fn the_four_suggestions_keep_the_egui_text_and_order() {
    let texts: Vec<&str> = SUGGESTIONS.iter().map(|(text, _)| *text).collect();
    assert_eq!(
        texts,
        [
            "Find the failing tests and fix them",
            "Review every module for unhandled errors",
            "Plan the next change before touching code",
            "Delegate a docs check to subagents",
        ]
    );
}

#[test]
fn only_the_swarm_and_plan_cards_hold_options() {
    assert_eq!(SUGGESTIONS[0].1, None);
    assert_eq!(SUGGESTIONS[1].1, Some(("swarm", "on")));
    assert_eq!(SUGGESTIONS[2].1, Some(("mode", "plan")));
    assert_eq!(SUGGESTIONS[3].1, None);
}

#[test]
fn the_tag_chips_read_swarm_and_plan() {
    let tags: Vec<Option<&str>> = SUGGESTIONS
        .iter()
        .map(|(_, option)| suggestion_tag(*option))
        .collect();
    assert_eq!(tags, [None, Some("swarm"), Some("plan"), None]);
}

#[test]
fn the_wordmark_is_kage_at_the_target_size() {
    assert_eq!(WELCOME_WORDMARK, "kage");
    assert_eq!(WELCOME_WORDMARK_PX, 60.0);
}

#[test]
fn the_hint_strip_names_the_ctrl_k_command() {
    assert_eq!(WELCOME_HINT_KEYS, "Ctrl K");
    assert_eq!(WELCOME_HINT_TEXT, "commands and sessions");
    assert_eq!(WELCOME_HINT, "Ctrl K commands and sessions");
}

#[test]
fn the_mark_is_a_non_empty_svg() {
    assert!(!MARK_SHADOW_BYTES.is_empty(), "the mark has no bytes");
    let text = String::from_utf8_lossy(MARK_SHADOW_BYTES);
    assert!(text.contains("<svg"), "the mark is not an SVG");
}

#[test]
fn the_mark_is_drawn_at_the_egui_height() {
    assert_eq!(WELCOME_MARK_PX, 76.0);
}

#[test]
fn every_suggestion_text_is_unique_and_non_empty() {
    for (index, (text, _)) in SUGGESTIONS.iter().enumerate() {
        assert!(!text.trim().is_empty(), "suggestion {index} is empty");
        assert!(
            SUGGESTIONS
                .iter()
                .enumerate()
                .all(|(other, (other_text, _))| other == index || other_text != text),
            "suggestion {index} repeats another card"
        );
    }
}

const WIDTH: u32 = 1100;
const HEIGHT: u32 = 640;
const CANVAS: Size = Size::new(WIDTH as f32, HEIGHT as f32);
const BACKGROUND: Color = Color::rgb(80, 80, 80);
const PANE: Rect = Rect::new(32.0, 32.0, 1056.0, 464.0);

fn welcome_app(pane_height: f32) -> (App, Rc<AppState>) {
    TextSystem::bundled_only().install();
    fonts::register_kage_fonts().expect("the bundled wordmark face registers");
    let state = Rc::new(AppState::new(Store::empty()));
    state.welcome_open.set(true);
    let mounted = Rc::clone(&state);
    let mut app = App::new(
        AppConfig {
            viewport: CANVAS,
            scale: 1.0,
            clear_color: BACKGROUND,
            repaint: RepaintMode::Damage,
        },
        move || {
            column().padding(px(32.0)).child(
                column()
                    .width(px(PANE.width()))
                    .height(px(pane_height))
                    .child(
                        welcome_pane(&mounted)
                            .column()
                            .grow(1.0)
                            .min_height(px(0.0)),
                    ),
            )
        },
    );
    app.set_window_state(WindowState::default().with_size(CANVAS));
    (app, state)
}

#[test]
fn the_welcome_art_fills_and_clips_to_the_pane_and_follows_live_theme_changes() {
    let (mut app, _) = welcome_app(PANE.height());
    let mut renderer = CpuRenderer::new(WIDTH, HEIGHT);
    let mut composer = None;
    let mut glow_samples = Vec::new();
    for (name, body) in [("kage-shadow", [28, 25, 36]), ("kage-dawn", [21, 18, 28])] {
        app.set_theme(theme::theme_for_name(name));
        let ink_color = theme::role(name, "ink_strong");
        let shade_color = theme::role(name, "accent_soft");
        let deadline = Instant::now() + Duration::from_secs(3);
        let (glow, mark, shade, ink) = loop {
            let frame = app.frame();
            renderer.render(&frame);
            let (mut glow, mut mark, mut shade, mut ink) = (None, None, None, None);
            for item in frame.list.items() {
                match item {
                    DisplayItem::Op(PaintOp::Image { rect, image, .. }) => {
                        if image.width() == 768 && image.height() == 768 {
                            glow = Some(*rect);
                        } else if rect.height() == 76.0 {
                            mark = Some(*rect);
                        }
                    }
                    DisplayItem::Op(PaintOp::Glyphs(run)) if run.size == 60.0 => {
                        if run.color == shade_color {
                            shade = Some(run.clone());
                        } else if run.color == ink_color {
                            ink = Some(run.clone());
                        }
                    }
                    _ => {}
                }
            }
            if let (Some(glow), Some(mark), Some(shade), Some(ink)) = (glow, mark, shade, ink) {
                let at = ((mark.y0 as u32 + 55) * WIDTH + mark.x0 as u32 + 40) as usize * 4;
                // On a theme switch, wait for the matching cat's pixels, not
                // merely an image operation left from the previous frame.
                if renderer.pixels()[at..at + 3] == body {
                    break (glow, mark, shade, ink);
                }
            }
            assert!(
                Instant::now() < deadline,
                "{name} welcome art never painted"
            );
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(
            glow,
            Rect::new(PANE.x0, PANE.y0, PANE.x1, PANE.y0 + PANE.width())
        );
        assert_eq!((mark.width(), mark.height()), (80.0, 76.0));
        assert!((ink.glyphs[0].x - mark.x1 - 16.0).abs() < 0.1);
        assert!((shade.glyphs[0].x - ink.glyphs[0].x - 4.2).abs() < 0.1);
        assert!((shade.glyphs[0].y - ink.glyphs[0].y - 4.2).abs() < 0.1);
        assert!(
            ink.font.data.as_ref().as_ref()
                == include_bytes!("../assets/fonts/SchibstedGrotesk-ExtraBold.ttf"),
            "the renderer uses the bundled extrabold face",
        );

        let pixel = |x, y| {
            let at = ((y * WIDTH + x) * 4) as usize;
            <[u8; 4]>::try_from(&renderer.pixels()[at..at + 4]).unwrap()
        };
        let contains_color = |rect: Rect, rgba| {
            (rect.y0 as u32..rect.y1 as u32)
                .any(|y| (rect.x0 as u32..rect.x1 as u32).any(|x| pixel(x, y) == rgba))
        };
        assert!(
            contains_color(mark, [242, 166, 90, 255]),
            "the SVG's lantern eyes paint at the mark"
        );
        assert!(
            contains_color(ink.ink_bounds, [ink_color.r, ink_color.g, ink_color.b, 255]),
            "the solid wordmark paints above its shadow"
        );
        // Sample the gap between the cards and a pixel below the pane.
        let sample = pixel(490, 423);
        assert_ne!(
            sample,
            [80, 80, 80, 255],
            "the glow reaches past the header"
        );
        assert_eq!(
            pixel(544, 464),
            [80, 80, 80, 255],
            "the square is clipped at the pane bottom"
        );
        glow_samples.push(sample);

        let input = app
            .semantics_nodes()
            .into_iter()
            .find(|node| matches!(node.role, Role::TextInput | Role::MultilineTextInput))
            .expect("the welcome composer is visible");
        if let Some(previous) = composer.replace(input.bounds) {
            assert_eq!(
                previous, input.bounds,
                "switching art cannot move the stack"
            );
        }
    }
    assert_ne!(
        glow_samples[0], glow_samples[1],
        "a theme switch changes the glow pixels"
    );
}

#[test]
fn a_short_welcome_pane_scrolls_to_reveal_the_last_suggestion() {
    let (mut app, state) = welcome_app(300.0);
    app.set_theme(theme::theme_for(false));
    // At a height smaller than the stack, the last card starts below the
    // fold. Wheel to it and click rather than just inspecting layout boxes.
    for _ in 0..3 {
        app.frame();
    }
    let suggestion = SUGGESTIONS[3].0;
    let card = |app: &App| {
        app.semantics_nodes()
            .into_iter()
            .find(|node| node.label.as_deref() == Some(suggestion))
            .map(|node| node.bounds)
    };
    let bottom = PANE.y0 + 300.0;
    assert!(
        card(&app).is_none_or(|rect| rect.y0 >= bottom),
        "the fixture should need scrolling"
    );
    app.handle_event(InputEvent::PointerMoved {
        position: Point { x: 50.0, y: 200.0 },
    });
    app.handle_event(InputEvent::Wheel {
        delta: Point { x: 0.0, y: 1000.0 },
    });
    for _ in 0..3 {
        app.frame();
    }
    let card = card(&app).expect("the last suggestion is visible after scrolling");
    assert!(
        card.y0 >= PANE.y0 && card.y1 <= bottom,
        "the last card scrolls into view: {card:?}"
    );
    let position = Point {
        x: (card.x0 + card.x1) * 0.5,
        y: (card.y0 + card.y1) * 0.5,
    };
    app.handle_event(InputEvent::PointerMoved { position });
    app.handle_event(InputEvent::PointerDown {
        position,
        button: PointerButton::Primary,
    });
    app.handle_event(InputEvent::PointerUp {
        position,
        button: PointerButton::Primary,
    });
    app.frame();
    assert_eq!(
        state.composer_text.with(|text| text.to_string()),
        suggestion
    );
}
