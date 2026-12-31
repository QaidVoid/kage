//! Headless PNG snapshots of the smudge frame the kage shell draws.
//!
//! The text system is bundled-only, so a frame lays out the same way on
//! every machine. No baseline file is stored: the tests assert the
//! invariants a snapshot would guard, namely a non-empty surface of the
//! expected size, a stable hash across two runs, and a damage repaint that
//! agrees with a full repaint.

use kage_desktop::ui::theme::theme_for;
use sha2::{Digest as _, Sha256};
use smudge::core::app::{App, AppConfig, FrameOutput, RepaintMode};
use smudge::core::geometry::PixelRect;
use smudge::prelude::*;
use smudge_cpu::CpuRenderer;

/// The logical viewport of every test frame.
const WIDTH: f32 = 320.0;
/// The logical height of every test frame.
const HEIGHT: f32 = 200.0;

/// Installs the bundled-only text system and builds the small tree the
/// snapshots render.
fn build_app(dark: bool) -> App {
    TextSystem::bundled_only().install();
    let mut app = App::new(
        AppConfig {
            viewport: Size::new(WIDTH, HEIGHT),
            scale: 1.0,
            clear_color: if dark {
                Color::rgb(15, 14, 19)
            } else {
                Color::rgb(250, 249, 252)
            }
            .into(),
            repaint: RepaintMode::Damage,
        },
        || {
            column()
                .padding(px(16.0))
                .gap(Size::new(0.0, 8.0))
                .child(label("kage").font_weight(700))
                .child(label("A headless frame"))
                .child(button("Send"))
        },
    );
    theme_for(dark).install(&mut app);
    app
}

/// Renders `frames` frames of a fresh app and returns the surface and its
/// PNG encoding.
fn render_run(dark: bool, frames: usize) -> (Vec<u8>, Vec<u8>) {
    let mut app = build_app(dark);
    let mut renderer = CpuRenderer::new(WIDTH as u32, HEIGHT as u32);
    for _ in 0..frames {
        let output = app.frame();
        renderer.render(&output);
    }
    (renderer.pixels().to_vec(), renderer.encode_png())
}

/// The SHA-256 of `bytes`, as lowercase hex.
fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Whether `rect` contains the physical pixel at `x`, `y`.
fn contains(rect: &PixelRect, x: u32, y: u32) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}

/// The four premultiplied RGBA bytes of one pixel.
fn pixel(pixels: &[u8], x: u32, y: u32) -> [u8; 4] {
    let at = ((y * WIDTH as u32 + x) * 4) as usize;
    [pixels[at], pixels[at + 1], pixels[at + 2], pixels[at + 3]]
}

#[test]
fn a_dark_frame_is_non_empty_and_stable_across_two_runs() {
    let (pixels, png) = render_run(true, 3);
    assert_eq!(
        pixels.len(),
        (WIDTH as usize) * (HEIGHT as usize) * 4,
        "the surface holds one RGBA pixel per physical pixel"
    );
    assert!(
        pixels.as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 0),
        "the frame painted something opaque"
    );
    assert!(!png.is_empty(), "the frame encodes to a PNG");

    let (again, again_png) = render_run(true, 3);
    assert_eq!(
        hash(&pixels),
        hash(&again),
        "two runs of the same tree produce the same pixels"
    );
    assert_eq!(png, again_png, "and the same PNG bytes");
}

#[test]
fn a_light_frame_is_non_empty_and_differs_from_the_dark_one() {
    let (dark, _) = render_run(true, 3);
    let (light, light_png) = render_run(false, 3);
    assert_eq!(
        light.len(),
        (WIDTH as usize) * (HEIGHT as usize) * 4,
        "the light surface holds one RGBA pixel per physical pixel"
    );
    assert!(
        light.as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 0),
        "the light frame painted something opaque"
    );
    assert!(!light_png.is_empty());
    assert_ne!(
        hash(&dark),
        hash(&light),
        "the light theme changes the surface"
    );
}

#[test]
fn a_damage_repaint_keeps_every_pixel_a_full_repaint_keeps() {
    let count = RwSignal::new(0_u32);
    let shown = count.clone();
    let mut app = App::new(
        AppConfig {
            viewport: Size::new(WIDTH, HEIGHT),
            scale: 1.0,
            clear_color: Color::rgb(15, 14, 19).into(),
            repaint: RepaintMode::Damage,
        },
        move || {
            column()
                .padding(px(16.0))
                .gap(Size::new(0.0, 8.0))
                .child(
                    panel()
                        .width(pct(100.0))
                        .height(px(120.0))
                        .background(ColorToken::SURFACE),
                )
                .child(label(move || format!("value {}", shown.get())))
        },
    );
    theme_for(true).install(&mut app);

    let mut incremental = CpuRenderer::new(WIDTH as u32, HEIGHT as u32);
    let mut full = CpuRenderer::new(WIDTH as u32, HEIGHT as u32);
    let before = {
        let first = app.frame();
        incremental.render(&first);
        full.render(&first);
        incremental.pixels().to_vec()
    };

    count.set(1);
    let (damage, was_full) = {
        let second = app.frame();
        let damage = second.damage.to_vec();
        let was_full = second.full;
        let full_rect = PixelRect {
            x: 0,
            y: 0,
            width: WIDTH as u32,
            height: HEIGHT as u32,
        };
        incremental.render(&second);
        full.render(&FrameOutput {
            list: second.list,
            externals: second.externals,
            damage: std::slice::from_ref(&full_rect),
            full: false,
            clear_color: second.clear_color,
            scale: second.scale,
        });
        (damage, was_full)
    };
    let damage_pixels = app.stats().damage_pixels;

    assert!(
        !was_full,
        "the second frame is a damage frame, not a full one"
    );
    assert!(
        damage_pixels < (WIDTH as u64) * (HEIGHT as u64),
        "the damage covers less than the whole surface: {damage_pixels} pixels"
    );
    assert!(
        incremental.pixels() != before,
        "the changed label repainted something"
    );
    assert_eq!(
        incremental.pixels(),
        full.pixels(),
        "the damaged rectangles cover every pixel the change moved"
    );

    let after = incremental.pixels();
    for y in 0..HEIGHT as u32 {
        for x in 0..WIDTH as u32 {
            if damage.iter().any(|rect| contains(rect, x, y)) {
                continue;
            }
            assert_eq!(
                pixel(&before, x, y),
                pixel(after, x, y),
                "pixel ({x}, {y}) lies outside the damage and keeps its value"
            );
        }
    }
}

#[test]
fn encode_png_writes_a_valid_png_header_and_size() {
    let (_, png) = render_run(true, 1);
    assert!(png.len() > 33, "a PNG holds a signature and an IHDR");
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n", "the PNG signature");
    assert_eq!(&png[12..16], b"IHDR", "the first chunk is IHDR");
    let width = u32::from_be_bytes(png[16..20].try_into().expect("four bytes"));
    let height = u32::from_be_bytes(png[20..24].try_into().expect("four bytes"));
    assert_eq!(width, WIDTH as u32);
    assert_eq!(height, HEIGHT as u32);
}
