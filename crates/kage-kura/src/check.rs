//! Checking a package the way an install does, before it is published.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kage_plugin::host::{self, PackageSource};
use kage_plugin::{About, package};
use semver::Version;
use serde::Serialize;

use crate::install::{MAX_BYTES, MAX_FILES, check_path, is_shipped, stage};
use crate::lock::sha256_hex;
use crate::{Error, FileEntry};

/// The directory of a package that stays out of its releases.
const TESTS: &str = "tests";

/// A package that an install accepts, as the registry index describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Checked {
    /// The package name.
    pub name: String,
    /// The package version.
    pub version: Version,
    /// The package interface version it needs.
    pub api: i64,
    /// Every capability it may request.
    pub capabilities: Vec<String>,
    /// What it says about itself.
    #[serde(flatten)]
    pub about: About,
    /// The files a release holds, in path order.
    pub files: Vec<FileEntry>,
}

/// Checks the package at `dir`: that a copy with only the files of a
/// release loads. A release holds every Stav and Markdown file but the
/// hidden ones and those in `tests/`. Nothing of the package runs.
///
/// # Errors
///
/// The package cannot be read, or an install would refuse it.
pub fn check(dir: &Path) -> Result<Checked, Error> {
    let failed = |e: std::io::Error| Error::Io(format!("{}: {e}", dir.display()));
    let dir = dir.canonicalize().map_err(failed)?;
    let name = dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    package::check_name(name).map_err(Error::Integrity)?;
    let mut files = BTreeMap::new();
    collect(&dir, "", &mut files)?;
    let bytes: u64 = files.values().map(|file| file.len() as u64).sum();
    if files.len() > MAX_FILES || bytes > MAX_BYTES {
        return Err(Error::Integrity(format!(
            "{name} has {} files with {bytes} bytes; the limit is {MAX_FILES} files with \
             {MAX_BYTES} bytes",
            files.len()
        )));
    }

    let scratch = Scratch::new().map_err(failed)?;
    let staged = scratch.0.join(name);
    stage(&staged, &files).map_err(failed)?;
    let refused = |why| Error::Integrity(format!("{name}: {why}"));
    let descriptor = package::describe(&staged).map_err(refused)?;
    host::check(&PackageSource {
        name: name.to_owned(),
        dir: staged,
        grants: descriptor.requests.iter().cloned().collect(),
    })
    .map_err(refused)?;
    Ok(Checked {
        name: name.to_owned(),
        version: descriptor.version,
        api: package::API,
        capabilities: descriptor
            .requests
            .iter()
            .map(kage_plugin::Capability::name)
            .collect(),
        about: descriptor.about,
        files: files
            .into_iter()
            .map(|(path, bytes)| FileEntry {
                path,
                sha256: sha256_hex(&bytes),
                size: bytes.len() as u64,
            })
            .collect(),
    })
}

/// Reads the files of a release under `dir`, which is at `prefix` in the
/// package.
fn collect(dir: &Path, prefix: &str, files: &mut BTreeMap<String, Vec<u8>>) -> Result<(), Error> {
    let failed = |path: &Path, e: std::io::Error| Error::Io(format!("{}: {e}", path.display()));
    for entry in std::fs::read_dir(dir).map_err(|e| failed(dir, e))? {
        let entry = entry.map_err(|e| failed(dir, e))?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = entry.file_type().map_err(|e| failed(&path, e))?;
        if name.starts_with('.') || (prefix.is_empty() && name == TESTS) {
            continue;
        }
        let relative = format!("{prefix}{name}");
        if kind.is_symlink() && (path.is_dir() || is_shipped(&relative)) {
            return Err(Error::Integrity(format!(
                "{relative} is a symlink, which a release cannot hold"
            )));
        }
        if kind.is_dir() {
            collect(&path, &format!("{relative}/"), files)?;
        } else if kind.is_file() && is_shipped(&relative) {
            check_path(&relative)?;
            files.insert(
                relative,
                std::fs::read(&path).map_err(|e| failed(&path, e))?,
            );
        }
    }
    Ok(())
}

/// A directory of its own that is removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> std::io::Result<Self> {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        let dir = format!("kage-check-{}-{nonce}", std::process::id());
        let dir = std::env::temp_dir().join(dir);
        std::fs::create_dir(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, files: &[(&str, &str)]) {
        for (path, text) in files {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    #[test]
    fn a_package_is_checked_with_only_the_files_a_release_holds() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("hello");
        let module = "fn hi(input: Str) -> List<CommandEffect> = [show(input)]\n";
        write(
            &dir,
            &[
                ("stav.pkg.stav", "name = \"hello\"\nversion = \"0.2.0\"\n"),
                (
                    "kage.plugin.stav",
                    "descriptor_version = 1\napi = 1\nlicense = \"MIT\"\n\
                     capabilities = [context]\ncommands = { hi = {} }\n",
                ),
                (
                    "init.stav",
                    "import \"./modules/hi.stav\" as m\ncommand hi { run = m.hi }\n",
                ),
                ("modules/hi.stav", module),
                ("tests/hi.stav", "not even Stav"),
                ("logo.svg", "<svg/>"),
                (".draft.md", "later"),
            ],
        );
        let found = check(&dir).unwrap();
        let paths: Vec<_> = found.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "init.stav",
                "kage.plugin.stav",
                "modules/hi.stav",
                "stav.pkg.stav"
            ]
        );
        assert_eq!(found.version, Version::new(0, 2, 0));
        assert_eq!(found.capabilities, ["context"]);
        assert_eq!(found.about.license.as_deref(), Some("MIT"));

        write(
            &dir,
            &[
                (
                    "init.stav",
                    "import \"./tests/hi.stav\" as m\ncommand hi { run = m.hi }\n",
                ),
                ("tests/hi.stav", module),
            ],
        );
        assert!(check(&dir).is_err(), "an install would lack the module");
    }
}
