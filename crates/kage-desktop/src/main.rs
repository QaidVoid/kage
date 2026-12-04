//! The native binary of the kage client. The application lives in the
//! library, in [`kage_desktop::smudge_app`].

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() {
    if let Err(error) = kage_desktop::smudge_app::run() {
        eprintln!("kage-desktop: {error}");
        std::process::exit(1);
    }
}
