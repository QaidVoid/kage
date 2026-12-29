//! Checked, inert theme data for host-side terminal and RPC projections.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::Path;

use kage_client::wire::{ThemesResult, UserTheme};
use kage_core::highlight::HlSpec;
use kage_plugin::SharedOptions;
use kage_plugin::typed_input::{
    CheckedInput, CommandIds, Input, InputError, Role, check_inputs, check_theme,
};
use serde::Deserialize;

use super::groups::{compile_palette, default_groups};
use super::{Theme, ThemeGroups, groups_for};

const SCHEMA: &str = kage_plugin::typed_input::THEME_SCHEMA;
const SUFFIX: &str = ".theme.stav";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Palette {
    base: Option<String>,
    transparent: Option<bool>,
    colors: BTreeMap<String, String>,
    groups: BTreeMap<String, HlSpec>,
    gui: BTreeMap<String, String>,
}

/// One checked theme file before the terminal and wire projections diverge.
#[derive(Debug)]
pub struct CheckedTheme {
    name: String,
    palette: Palette,
    revision: [u8; 32],
}

/// A theme could not be captured or had an incompatible checked shape.
#[derive(Debug, thiserror::Error)]
pub enum ThemeReadError {
    /// Bounded capture, type checking or evaluation failed.
    #[error(transparent)]
    Input(#[from] InputError),
    /// The checked value did not match the native palette shape.
    #[error("invalid checked palette shape")]
    Shape,
}

impl ThemeReadError {
    fn skip_reason(&self) -> &'static str {
        match self {
            Self::Input(error) if error.is_source_unavailable() => "unreadable",
            _ => "invalid",
        }
    }
}

impl CheckedTheme {
    /// Read one named theme from `themes_dir/<name>.theme.stav`. The file
    /// or the directory may be a link.
    ///
    /// # Errors
    ///
    /// Returns a bounded capture or shape error. A non-string GUI entry
    /// invalidates the document rather than being silently omitted.
    pub fn read(themes_dir: &Path, name: &str) -> Result<Self, ThemeReadError> {
        let path = themes_dir.join(format!("{name}{SUFFIX}"));
        Self::from_checked(name, &check_theme(&path, name)?)
    }

    fn from_checked(name: &str, checked: &CheckedInput) -> Result<Self, ThemeReadError> {
        let palette = Palette::deserialize(&checked.value).map_err(|_| ThemeReadError::Shape)?;
        Ok(Self {
            name: name.to_owned(),
            palette,
            revision: checked.revision,
        })
    }

    /// Read `root/themes/<name>.theme.stav` with the revision that binds
    /// the file to its directory.
    pub(crate) fn read_revision(
        theme_root: &Path,
        name: &str,
    ) -> Result<(Self, [u8; 32]), ThemeReadError> {
        let input = Input {
            root: theme_root,
            role: Role::Theme(name),
            schema: SCHEMA,
        };
        let checked = check_inputs(&[input], CommandIds::default())?;
        let [checked] = checked.as_slice() else {
            return Err(ThemeReadError::Shape);
        };
        Ok((Self::from_checked(name, checked)?, checked.revision))
    }

    /// The checked revision of the captured theme source: directory
    /// identity, path and bytes. It identifies the document this theme
    /// was checked from, the way a package revision identifies a
    /// package.
    #[must_use]
    pub fn revision(&self) -> [u8; 32] {
        self.revision
    }

    /// Project the palette tokens and raw base to the existing wire DTO.
    ///
    /// The wire does not carry terminal errors, groups or executable data.
    #[must_use]
    pub fn user_theme(&self) -> UserTheme {
        UserTheme {
            name: self.name.clone(),
            base: self.palette.base.clone(),
            gui: self.palette.gui.clone(),
        }
    }

    /// Resolve the checked terminal fields using the current background
    /// and bundled base. Group overrides apply after role overrides.
    ///
    /// # Errors
    ///
    /// Returns a terminal validation error for malformed colors, roles or
    /// groups. The wire projection remains independent of these errors.
    pub fn terminal_groups(&self) -> Result<ThemeGroups, String> {
        let payload = &self.palette;
        compile_palette(
            payload.base.as_deref(),
            payload.transparent,
            &payload.colors,
            payload.groups.clone(),
        )
        .map(|(_, groups)| groups)
        .map_err(|error| format!("theme `{}`: {error}", self.name))
    }
}

/// Terminal selection names and the RPC projection of a single scan.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TypedThemeListing {
    /// Bundled names, then sorted user stems, including failed reads.
    pub names: Vec<String>,
    /// Sorted admitted user documents and skipped filename reasons.
    pub rpc: ThemesResult,
}

/// The user themes in `themes_dir`, for a client that draws its own
/// palette. A missing directory holds none.
#[must_use]
pub fn user_themes(themes_dir: &Path) -> ThemesResult {
    let filenames = std::fs::read_dir(themes_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name());
    scan_typed(themes_dir, filenames, |_, _| ()).rpc
}

/// Stream checked user themes from names in an authorized host listing.
///
/// Pass filenames, not paths. Treat an unavailable directory as an empty
/// listing. Names are only hints: each file must independently pass
/// bounded capture before it reaches either projection. The visitor
/// sees each admitted theme once in stem order and may compile a selected
/// palette without reopening it. This retains only the name list and
/// wire projection, not a registry of terminal palettes. Files can change
/// between captures; this is not an atomic whole-directory reload.
pub fn scan_typed(
    themes_dir: &Path,
    filenames: impl IntoIterator<Item = OsString>,
    mut visit: impl FnMut(&str, &CheckedTheme),
) -> TypedThemeListing {
    let mut stems = BTreeSet::new();
    let mut non_utf8 = BTreeSet::new();
    for filename in filenames {
        let named = filename
            .as_encoded_bytes()
            .strip_suffix(SUFFIX.as_bytes())
            .is_some_and(|stem| !stem.is_empty());
        if !named || Path::new(&filename).file_name() != Some(filename.as_os_str()) {
            continue;
        }
        if let Some(stem) = filename.to_str().and_then(|s| s.strip_suffix(SUFFIX)) {
            stems.insert(stem.to_owned());
        } else {
            non_utf8.insert(filename);
        }
    }

    let mut names = Theme::bundled_names()
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    let mut skipped = non_utf8
        .iter()
        .map(|filename| format!("{}: non-utf8", display_filename(filename)))
        .collect::<Vec<_>>();
    let mut themes = Vec::new();
    for stem in stems {
        match CheckedTheme::read(themes_dir, &stem) {
            Ok(theme) => {
                visit(&stem, &theme);
                themes.push(theme.user_theme());
            }
            Err(error) => {
                let filename = OsString::from(format!("{stem}{SUFFIX}"));
                skipped.push(format!(
                    "{}: {}",
                    display_filename(&filename),
                    error.skip_reason()
                ));
            }
        }
        if !Theme::bundled_names().contains(&stem.as_str()) {
            names.push(stem);
        }
    }
    skipped.sort_unstable();
    TypedThemeListing {
        names,
        rpc: ThemesResult { themes, skipped },
    }
}

fn display_filename(filename: &OsStr) -> String {
    let text = filename.to_string_lossy();
    if !text.chars().any(char::is_control) {
        return text.into_owned();
    }
    let mut escaped = String::new();
    for ch in text.chars() {
        if ch.is_control() {
            escaped.extend(ch.escape_default());
        } else {
            escaped.push(ch);
        }
    }
    escaped
}

/// Select a checked terminal palette without changing its source of data.
///
/// `default` follows the terminal and the configured dark/light options.
/// A missing or invalid System pick falls back to the matching kage
/// palette. A bundled name always wins over a user file. The supplied
/// lookup is used only for a custom name, and can project an already
/// captured document rather than reading its source again.
///
/// # Errors
///
/// Returns the lookup error for a custom name selected explicitly.
pub fn resolve_typed(
    name: &str,
    options: Option<&SharedOptions>,
    load: impl FnOnce(&str) -> Result<ThemeGroups, String>,
) -> Result<ThemeGroups, String> {
    let pick = |name: &str| {
        if Theme::bundled_names().contains(&name) {
            groups_for(name, None)
        } else {
            load(name)
        }
    };
    if name == "default" {
        Ok(default_groups(options, pick))
    } else {
        pick(name)
    }
}

/// Compare a staged checked theme with a captured legacy palette during
/// explicit migration. Match the checked revision to the expected staged
/// document before comparing GUI tokens and terminal groups.
/// The caller only receives a decision, never source-bearing parser errors.
#[cfg(target_os = "linux")]
#[must_use]
pub fn verify_converted_theme(root: &Path, name: &str, legacy: &str, expected: [u8; 32]) -> bool {
    #[derive(Deserialize)]
    struct Gui {
        base: Option<String>,
        #[serde(default)]
        gui: BTreeMap<String, String>,
    }
    let Ok(before) = toml::from_str::<Gui>(legacy) else {
        return false;
    };
    let Ok((_, groups)) = super::groups::parse_theme_file(legacy) else {
        return false;
    };
    let Ok((checked, revision)) = CheckedTheme::read_revision(root, name) else {
        return false;
    };
    revision == expected
        && checked.palette.base == before.base
        && checked.palette.gui == before.gui
        && checked
            .terminal_groups()
            .is_ok_and(|candidate| candidate == groups)
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
