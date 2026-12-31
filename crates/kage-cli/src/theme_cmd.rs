//! `kage theme`: tools for writing themes.

use std::path::Path;
use std::process::ExitCode;

use kage_core::config::Config;
use kage_tui::theme::{CheckedTheme, Theme};

use crate::ThemeAction;

const SUFFIX: &str = ".theme.stav";

/// Run one `kage theme` action.
pub(crate) fn run(action: &ThemeAction) -> ExitCode {
    let ThemeAction::Check { theme } = action;
    match check(theme) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("kage: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Print what is hard to read in `theme`. Whether nothing is.
fn check(theme: &str) -> Result<bool, String> {
    let palettes = palettes(theme)?;
    let mut readable = true;
    for palette in &palettes {
        let low = palette.low_contrast();
        if low.is_empty() {
            continue;
        }
        readable = false;
        let background = match (palettes.len(), palette.bg_is_light()) {
            (1, _) => "",
            (_, false) => " on a dark terminal",
            (_, true) => " on a light terminal",
        };
        println!("hard to read{background}:");
        for pair in low {
            println!(
                "  {} on {}: contrast {:.1}, needs {:.1}",
                pair.text, pair.background, pair.ratio, pair.needed
            );
        }
    }
    if readable {
        println!("{theme} loads, and its text is easy to read");
    }
    Ok(readable)
}

fn palettes(theme: &str) -> Result<Vec<Theme>, String> {
    if Theme::bundled_names().contains(&theme) {
        return Ok(vec![Theme::by_name(theme)]);
    }
    let path = Path::new(theme);
    let file = path.file_name().and_then(|name| name.to_str());
    if let Some(name) = file.and_then(|name| name.strip_suffix(SUFFIX)) {
        return read(path.parent().unwrap_or(Path::new("")), name);
    }
    let config = Config::load_default().map_err(|error| error.to_string())?;
    let file = format!("{theme}{SUFFIX}");
    crate::packages::theme_dirs(&config.plugins)
        .iter()
        .find(|dir| dir.join(&file).exists())
        .ok_or_else(|| format!("no theme `{theme}`, and no `{file}` in a themes folder"))
        .and_then(|dir| read(dir, theme))
}

fn read(dir: &Path, name: &str) -> Result<Vec<Theme>, String> {
    CheckedTheme::read(dir, name)
        .map_err(|error| format!("theme `{name}`: {error}"))?
        .palettes()
}
