//! Installed packages.
//!
//! The plugins directory holds one directory per package, named after
//! it: a [`PACKAGE`] with its name and version, a [`MANIFEST`] with what
//! it requests, and an [`ENTRY`] with its handlers. [`discover`] is the
//! one place that decides what the directory holds. Entries whose name
//! starts with `.` are skipped, so an installer can stage a package in a
//! dot directory and rename it into place.

use std::path::{Path, PathBuf};

use crate::typed_input::api::Descriptor;

/// The file naming a package and its version.
pub const PACKAGE: &str = "stav.pkg.stav";

/// The file declaring what a package requests and contributes.
pub const MANIFEST: &str = "kage.plugin.stav";

/// The file holding a package's handlers.
pub const ENTRY: &str = "init.stav";

/// The package interface version this kage serves.
pub const API: i64 = 1;

/// Checks that `name` can name a package: ASCII letters, digits, `-`
/// and `_`.
///
/// # Errors
///
/// The name is empty or holds another character.
pub fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "`{name}` is not a plugin name: use letters, digits, dashes or underscores"
        ));
    }
    Ok(())
}

/// The version and requested capabilities of the package at `dir`, read
/// from its [`PACKAGE`] and [`MANIFEST`] without running its entry.
///
/// # Errors
///
/// Either file is missing or invalid, or the package is not named like
/// its directory.
pub fn describe(dir: &Path) -> Result<Descriptor, String> {
    let name = dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let dir = std::path::absolute(dir).map_err(|e| e.to_string())?;
    Descriptor::read(&dir, name).map_err(|e| e.to_string())
}

/// Whether `dir` holds a package.
#[must_use]
pub fn is_package(dir: &Path) -> bool {
    dir.join(MANIFEST).is_file()
}

/// One package of the plugins directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// The directory name.
    pub name: String,
    /// The directory.
    pub dir: PathBuf,
}

/// The packages in `dir`, in name order. A missing directory holds
/// none, and entries whose name is not a plugin name are skipped.
///
/// # Errors
///
/// The directory exists but cannot be read.
pub fn discover(dir: &Path) -> std::io::Result<Vec<Found>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let dir = entry.path();
        if check_name(&name).is_ok() && is_package(&dir) {
            found.push(Found { name, dir });
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn discover_lists_packages_and_skips_staged_and_stray_entries() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["radio", "alarm", ".radio-staged", "empty"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        for name in ["radio", "alarm", ".radio-staged"] {
            fs::write(dir.path().join(name).join(MANIFEST), "").unwrap();
        }
        fs::write(dir.path().join("old.lua"), "").unwrap();

        let names: Vec<String> = discover(dir.path())
            .unwrap()
            .into_iter()
            .map(|found| found.name)
            .collect();
        assert_eq!(names, ["alarm", "radio"]);
        assert!(discover(&dir.path().join("missing")).unwrap().is_empty());
    }
}
