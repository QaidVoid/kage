//! Content and headless rendering checks for the welcome pane.

use std::rc::Rc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use kage_desktop::store::Store;
use kage_desktop::ui::brand::MARK_BYTES;
use kage_desktop::ui::kage_palette::{KAGE_ACCENT_SOFT, KAGE_INK_STRONG};
use kage_desktop::ui::overlays::{
    SUGGESTIONS, WELCOME_MARK_PX, WELCOME_WORDMARK, WELCOME_WORDMARK_PX, suggestion_tag,
    welcome_pane,
};
use kage_desktop::ui::{bridge::AppState, fonts, theme};
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::input::{InputEvent, PointerButton};
use smudge::core::paint::{DisplayItem, GlyphRun, PaintOp};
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
fn the_mark_is_a_non_empty_svg() {
    assert!(!MARK_BYTES.is_empty(), "the mark has no bytes");
    let text = String::from_utf8_lossy(MARK_BYTES);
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
            clear_color: BACKGROUND.into(),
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
    for name in ["kage-shadow", "kage-dawn"] {
        let palette = theme::theme_for_name(name);
        palette.install(&mut app);
        let ink_color = palette.color(KAGE_INK_STRONG).expect("an ink");
        let shade_color = palette.color(KAGE_ACCENT_SOFT).expect("a shade");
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
                    DisplayItem::Op(PaintOp::Glyphs { origin, brush, run }) if run.size == 60.0 => {
                        if brush.color() == Some(shade_color) {
                            shade = Some((*origin, run.clone()));
                        } else if brush.color() == Some(ink_color) {
                            ink = Some((*origin, run.clone()));
                        }
                    }
                    _ => {}
                }
            }
            if let (Some(glow), Some(mark), Some(shade), Some(ink)) = (glow, mark, shade, ink) {
                let at = ((mark.y0 as u32 + 55) * WIDTH + mark.x0 as u32 + 40) as usize * 4;
                if renderer.pixels()[at..at + 3] == [35, 30, 46] {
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
        let first = |(origin, run): &(Point, Arc<GlyphRun>)| Point {
            x: origin.x + run.glyphs[0].x,
            y: origin.y + run.glyphs[0].y,
        };
        let (ink_at, shade_at) = (first(&ink), first(&shade));
        assert!((ink_at.x - mark.x1 - 16.0).abs() < 0.1);
        assert!((shade_at.x - ink_at.x - 4.2).abs() < 0.1);
        assert!((shade_at.y - ink_at.y - 4.2).abs() < 0.1);
        assert!(
            ink.1.font.data.as_ref().as_ref()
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
        let eye = pixel(mark.x0 as u32 + 30, mark.y0 as u32 + 31);
        assert!(
            eye[0] > 200 && (120..200).contains(&eye[1]) && eye[2] < 130,
            "the cat's lantern eyes paint at the mark: {eye:?}"
        );
        assert!(
            contains_color(
                ink.1.ink_bounds.translated(ink.0),
                [ink_color.r, ink_color.g, ink_color.b, 255]
            ),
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
    theme::theme_for(false).install(&mut app);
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
        pointer: smudge::core::input::Pointer::MOUSE,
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
    app.handle_event(InputEvent::PointerMoved {
        pointer: smudge::core::input::Pointer::MOUSE,
        position,
    });
    app.handle_event(InputEvent::PointerDown {
        pointer: smudge::core::input::Pointer::MOUSE,
        position,
        button: PointerButton::Primary,
    });
    app.handle_event(InputEvent::PointerUp {
        pointer: smudge::core::input::Pointer::MOUSE,
        position,
        button: PointerButton::Primary,
    });
    app.frame();
    assert_eq!(
        state.composer_text.with(|text| text.to_string()),
        suggestion
    );
}
