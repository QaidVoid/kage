//! Headless checks for the provider-logo and transcript-image helpers.
//!
//! The PNG tests load through smudge's worker, so each waits a bounded
//! number of frames for the delivery. The URL tests serve a local socket,
//! which keeps the at-most-once rule observable without the network.

use std::cell::RefCell;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use base64::Engine as _;
use kage_desktop::ui::images::{self, ImageCache};
use smudge::core::app::{App, AppConfig, RepaintMode};
use smudge::core::image::Image;
use smudge::image::{ImageError, LoadState};
use smudge::prelude::*;

/// A 4 by 4 opaque red PNG.
const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAYAAACp8Z5+AAAAEklEQVR4nGM4ISf3HxkzkC4AAEG4IDH7NXtmAAAAAElFTkSuQmCC";

/// A small SVG with the root tag after an XML declaration.
const SVG: &[u8] = br##"<?xml version="1.0"?><svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8" fill="#ff0000"/></svg>"##;

/// The app config every load test uses.
fn config() -> AppConfig {
    AppConfig {
        viewport: Size::new(240.0, 120.0),
        scale: 1.0,
        clear_color: Color::WHITE.into(),
        repaint: RepaintMode::Damage,
    }
}

/// The 4 by 4 PNG the tests load.
fn png() -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(PNG_BASE64)
        .expect("the embedded PNG base64 is valid")
}

/// Serves one body on a local socket and counts the requests it answers.
fn serve(status: &'static str, body: Vec<u8>) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("the test socket binds");
    let address = listener.local_addr().expect("the socket has an address");
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&requests);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                break;
            };
            seen.fetch_add(1, Ordering::SeqCst);
            let mut buffer = [0_u8; 2048];
            let _ = stream.read(&mut buffer);
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        }
    });
    (format!("http://{address}/logo.png"), requests)
}

/// Starts one load under an app and waits, bounded, for it to leave
/// `Loading`.
fn wait_for_source(bytes: Vec<u8>) -> LoadState {
    TextSystem::bundled_only().install();
    let slot = Rc::new(RefCell::new(None::<smudge::image::ImageSource>));
    let stored = Rc::clone(&slot);
    let mut app = App::new(config(), move || {
        // The view builder runs every frame; a source made each time would
        // replace the one whose delivery is still in flight.
        let needs_source = stored.borrow().is_none();
        if needs_source {
            *stored.borrow_mut() = Some(images::source_for_bytes(bytes.clone()));
        }
        column().child(label("image"))
    });

    let mut state = LoadState::Loading;
    for _ in 0..400 {
        app.frame();
        let source = slot.borrow().clone().expect("the build stored a source");
        state = source.state();
        if !matches!(state, LoadState::Loading) {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    state
}

#[test]
fn load_bytes_returns_the_pixels_once_the_worker_delivers() {
    TextSystem::bundled_only().install();
    let bytes = png();
    let slot = Rc::new(RefCell::new(None::<Image>));
    let written = Rc::clone(&slot);
    let mut app = App::new(config(), move || {
        column().child(label(move || {
            let loaded = images::load_bytes(&bytes);
            if let Some(image) = &loaded {
                *written.borrow_mut() = Some(image.clone());
            }
            if loaded.is_some() {
                String::from("ready")
            } else {
                String::from("loading")
            }
        }))
    });

    for _ in 0..400 {
        app.frame();
        if slot.borrow().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    let image = slot.borrow().clone().expect("the PNG decodes");
    assert_eq!((image.width(), image.height()), (4, 4));
}

#[test]
fn an_unsupported_format_reports_the_loader_error() {
    match wait_for_source(b"not an image".to_vec()) {
        LoadState::Failed(error) => assert_eq!(error, ImageError::UnsupportedFormat),
        other => panic!("expected a failed load, got {other:?}"),
    }
}

#[test]
fn a_valid_jpeg_loads_with_the_jpeg_feature() {
    const JPEG: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAMCAgICAgMCAgIDAwMDBAYEBAQEBAgGBgUGCQgKCgkICQkKDA8MCgsOCwkJDRENDg8QEBEQCgwSExIQEw8QEBD/2wBDAQMDAwQDBAgEBAgQCwkLEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBD/wAARCAACAAIDAREAAhEBAxEB/8QAFAABAAAAAAAAAAAAAAAAAAAACP/EABQQAQAAAAAAAAAAAAAAAAAAAAD/xAAVAQEBAAAAAAAAAAAAAAAAAAAHCf/EABQRAQAAAAAAAAAAAAAAAAAAAAD/2gAMAwEAAhEDEQA/ADoDFU3/2Q==";
    let jpeg = base64::engine::general_purpose::STANDARD
        .decode(JPEG)
        .expect("the fixture is base64");
    match wait_for_source(jpeg) {
        LoadState::Ready(image) => {
            assert!(image.width() > 0 && image.height() > 0);
        }
        other => panic!("the JPEG did not load: {other:?}"),
    }
}

#[test]
fn an_unknown_format_is_reported_as_unsupported() {
    let unknown = b"KAGE-IMAGE-UNKNOWN-FORMAT".to_vec();
    match wait_for_source(unknown) {
        LoadState::Failed(ImageError::UnsupportedFormat) => {}
        other => panic!("expected an unsupported format, got {other:?}"),
    }
}

#[test]
fn an_svg_logo_loads_through_the_svg_renderer() {
    match wait_for_source(SVG.to_vec()) {
        LoadState::Ready(image) => {
            assert!(image.width() > 0 && image.height() > 0);
        }
        other => panic!("the SVG did not render: {other:?}"),
    }
}

#[test]
fn a_url_is_fetched_once_and_the_decoded_image_is_reused() {
    TextSystem::bundled_only().install();
    let (url, requests) = serve("200 OK", png());
    let cache = ImageCache::new();
    let in_app = cache.clone();
    let url_for_app = url.clone();
    let slot = Rc::new(RefCell::new(None::<Image>));
    let written = Rc::clone(&slot);
    let mut app = App::new(config(), move || {
        let cache = in_app.clone();
        let url = url_for_app.clone();
        column().child(label(move || match cache.fetch_and_load(&url) {
            Some(image) => {
                *written.borrow_mut() = Some(image);
                String::from("ready")
            }
            None => String::from("loading"),
        }))
    });

    for _ in 0..400 {
        app.frame();
        if slot.borrow().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    assert!(slot.borrow().is_some(), "the served PNG decodes");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "one request fills the cache"
    );
    assert!(cache.get(&url).is_some(), "the decoded image is cached");
    assert!(cache.fetched(&url), "the URL is marked fetched");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "reading the cache does not fetch again"
    );
}

#[test]
fn a_failed_url_is_not_fetched_again() {
    let (url, requests) = serve("404 Not Found", Vec::new());
    let cache = ImageCache::new();
    assert!(cache.fetch_and_load(&url).is_none());
    assert!(cache.fetch_and_load(&url).is_none());
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "a failed fetch is remembered for the run"
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn the_folder_picker_is_native_only_and_not_called() {
    let _picker: fn() -> Result<Option<String>, String> = images::pick_folder;
}
