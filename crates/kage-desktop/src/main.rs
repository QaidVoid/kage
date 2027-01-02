//! The native binary of the kage client. The application lives in the
//! library, in [`kage_desktop::ui`].

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() {
    kage_core::build::name_process("kage-desktop");
    if let Err(error) = kage_desktop::ui::run() {
        eprintln!("kage-desktop: {error}");
        std::process::exit(1);
    }
}
