//! `kura.lock.stav`: what the client installed into a plugins directory.
//!
//! The lock lives beside the plugins it describes, so a plugins
//! directory synced between machines carries it along. Each entry
//! records the release and the sha256 of every file written, which is
//! how the client tells its own packages from local ones and an
//! untouched package from one edited in place.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::Error;

/// The lock file's name in the plugins directory.
pub const LOCK_FILE: &str = "kura.lock.stav";

/// The TOML lock older versions of kage wrote. It is read when there is
/// no [`LOCK_FILE`], and the next save replaces it.
const LEGACY_LOCK_FILE: &str = "kura.lock";

const SCHEMA: &str = "
struct Locked {
  version: Str
  registry: Str
  commit: Str
  files: Map<Str, Str>
}

struct Root {
  version: Int
  plugins: Map<Str, Locked> = {}
}
";

/// The lock format this client writes.
const FORMAT: u32 = 1;

const HEADER: &str = "# Written by kage: the plugins installed from a registry.\n\
                      # Edit with `kage plugin`, not by hand.\n";

/// The lock of one plugins directory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lock {
    /// The lock format.
    pub version: u32,
    /// Installed packages, by name.
    #[serde(default)]
    pub plugins: BTreeMap<String, Locked>,
}

/// One installed package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Locked {
    /// The installed release.
    pub version: Version,
    /// The index URL it came from.
    pub registry: String,
    /// The registry commit that held its files.
    pub commit: String,
    /// The sha256 of every file written, by path.
    pub files: BTreeMap<String, String>,
}

impl Lock {
    /// The lock of `plugins_dir`, empty when there is none.
    ///
    /// # Errors
    ///
    /// The file cannot be read, does not parse, or has a newer format.
    pub fn load(plugins_dir: &Path) -> Result<Self, Error> {
        let mut path = plugins_dir.join(LOCK_FILE);
        let mut text = read(&path)?;
        let legacy = text.is_none();
        if legacy {
            path = plugins_dir.join(LEGACY_LOCK_FILE);
            text = read(&path)?;
        }
        let Some(text) = text else {
            return Ok(Self {
                version: FORMAT,
                ..Self::default()
            });
        };
        let lock: Self = if legacy {
            toml::from_str(&text).map_err(|error| error.to_string())
        } else {
            kage_core::data::read(SCHEMA, &text)
        }
        .map_err(|error| Error::Lock(format!("{}: {error}", path.display())))?;
        if lock.version > FORMAT {
            return Err(Error::Lock(format!(
                "{} has format {}, newer than this kage writes; update kage",
                path.display(),
                lock.version
            )));
        }
        Ok(lock)
    }

    /// Writes the lock into `plugins_dir`, or removes the file when the
    /// lock is empty.
    ///
    /// # Errors
    ///
    /// The file cannot be written or removed.
    pub fn save(&self, plugins_dir: &Path) -> Result<(), Error> {
        let path = plugins_dir.join(LOCK_FILE);
        if self.plugins.is_empty() {
            remove(&path)?;
            return remove(&plugins_dir.join(LEGACY_LOCK_FILE));
        }
        let lock = Self {
            version: FORMAT,
            plugins: self.plugins.clone(),
        };
        let body = kage_core::data::render(SCHEMA, &lock).map_err(Error::Lock)?;
        kage_core::fsutil::atomic_write(&path, format!("{HEADER}{body}").as_bytes())
            .map_err(|e| Error::Lock(format!("{}: {e}", path.display())))?;
        remove(&plugins_dir.join(LEGACY_LOCK_FILE))
    }

    /// Drops `name` from the lock of `plugins_dir`, if it is there.
    ///
    /// # Errors
    ///
    /// The lock cannot be read or written.
    pub fn forget(plugins_dir: &Path, name: &str) -> Result<(), Error> {
        let mut lock = Self::load(plugins_dir)?;
        if lock.plugins.remove(name).is_some() {
            lock.save(plugins_dir)?;
        }
        Ok(())
    }
}

fn read(path: &Path) -> Result<Option<String>, Error> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(Error::Lock(format!("{}: {err}", path.display()))),
    }
}

fn remove(path: &Path) -> Result<(), Error> {
    match std::fs::remove_file(path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            Err(Error::Lock(format!("{}: {err}", path.display())))
        }
        _ => Ok(()),
    }
}

impl Locked {
    /// The entries of the package at `dir` that differ from what was
    /// installed: changed or missing files, and anything added under
    /// `dir` that the install did not create. An incomplete scan is always
    /// reported as a change, even if every file checked so far matched.
    #[must_use]
    pub fn changed_files(&self, dir: &Path) -> Vec<String> {
        let Ok(actual) = package_entries(dir) else {
            return vec!["<incomplete directory scan>".to_owned()];
        };
        let mut changed = Vec::new();
        for (path, sha) in &self.files {
            if actual.binary_search(path).is_err()
                || sha256_of(&dir.join(path)).as_ref() != Some(sha)
            {
                changed.push(path.clone());
            }
        }
        let owned = self.owned_directories();
        for path in actual {
            if !self.files.contains_key(&path)
                && (!owned.contains(&path)
                    || !dir.join(&path).symlink_metadata().is_ok_and(|m| m.is_dir()))
            {
                changed.push(path);
            }
        }
        changed.sort();
        changed
    }

    /// The directories the installed files live in, relative to the
    /// package directory.
    fn owned_directories(&self) -> HashSet<String> {
        let mut owned = HashSet::new();
        for path in self.files.keys() {
            let mut rest = path.as_str();
            while let Some((parent, _)) = rest.rsplit_once('/') {
                owned.insert(parent.to_owned());
                rest = parent;
            }
        }
        owned
    }
}

/// The sha256 of the file at `path`, lowercase hex.
pub(crate) fn sha256_of(path: &Path) -> Option<String> {
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    std::fs::read(path).ok().map(|bytes| sha256_hex(&bytes))
}

/// The sha256 of `bytes`, lowercase hex.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Every entry under `dir`, relative to it, with `/` separators. A
/// symlinked directory is not followed, so a cycle cannot hang the
/// scan, and the link itself is reported.
fn package_entries(dir: &Path) -> std::io::Result<Vec<String>> {
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        if !next.symlink_metadata()?.is_dir() || !visited.insert(std::fs::canonicalize(&next)?) {
            return Err(std::io::Error::other("package directory changed"));
        }
        add_entries(dir, std::fs::read_dir(&next)?, &mut stack, &mut out)?;
    }
    out.sort();
    Ok(out)
}

fn add_entries(
    dir: &Path,
    entries: impl Iterator<Item = std::io::Result<std::fs::DirEntry>>,
    stack: &mut Vec<PathBuf>,
    out: &mut Vec<String>,
) -> std::io::Result<()> {
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let relative = path.strip_prefix(dir).map_err(std::io::Error::other)?;
        let relative = relative
            .to_str()
            .ok_or_else(|| std::io::Error::other("unrepresentable package path"))?;
        out.push(relative.replace(std::path::MAIN_SEPARATOR, "/"));
        if entry.file_type()?.is_dir() {
            stack.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{LEGACY_LOCK_FILE, LOCK_FILE, Lock};

    #[cfg(unix)]
    use super::package_entries;

    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_cycle_does_not_hang_the_scan() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkg");
        fs::create_dir_all(pkg.join("lib/sub")).unwrap();
        fs::write(pkg.join("lib/a.stav"), "x = 1").unwrap();
        fs::write(pkg.join("lib/sub/b.stav"), "x = 1").unwrap();
        std::os::unix::fs::symlink(pkg.join("lib"), pkg.join("lib/loop")).unwrap();

        assert_eq!(
            package_entries(&pkg).unwrap(),
            ["lib", "lib/a.stav", "lib/loop", "lib/sub", "lib/sub/b.stav"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_file_is_listed() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkg");
        fs::create_dir_all(pkg.join("lib")).unwrap();
        fs::write(pkg.join("lib/a.stav"), "x = 1").unwrap();
        std::os::unix::fs::symlink(pkg.join("lib/a.stav"), pkg.join("lib/link.stav")).unwrap();

        assert_eq!(
            package_entries(&pkg).unwrap(),
            ["lib", "lib/a.stav", "lib/link.stav"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_modules_directory_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkg");
        let modules = dir.path().join("modules");
        fs::create_dir_all(&pkg).unwrap();
        fs::create_dir_all(&modules).unwrap();
        fs::write(modules.join("a.stav"), "x = 1").unwrap();
        std::os::unix::fs::symlink(&modules, pkg.join("lib")).unwrap();

        assert_eq!(package_entries(&pkg).unwrap(), ["lib"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkg");
        fs::create_dir_all(pkg.join("lib")).unwrap();
        fs::create_dir_all(pkg.join("shared")).unwrap();
        fs::write(pkg.join("lib/a.stav"), "x = 1").unwrap();
        fs::write(pkg.join("shared/b.stav"), "x = 1").unwrap();
        std::os::unix::fs::symlink(pkg.join("shared"), pkg.join("lib/linked")).unwrap();

        assert_eq!(
            package_entries(&pkg).unwrap(),
            ["lib", "lib/a.stav", "lib/linked", "shared", "shared/b.stav"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_directory_open_is_never_a_clean_empty_package() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let locked = super::Locked {
            version: "1.0.0".parse().unwrap(),
            registry: String::new(),
            commit: String::new(),
            files: std::collections::BTreeMap::new(),
        };
        let path = dir.path();
        fs::set_permissions(path, fs::Permissions::from_mode(0o100)).unwrap();
        assert!(path.symlink_metadata().unwrap().is_dir());
        let probe = fs::read_dir(path);
        let entries = package_entries(path);
        let changed = locked.changed_files(path);
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        if let Err(e) = probe {
            assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
            assert_eq!(entries.unwrap_err().kind(), e.kind());
            assert!(!changed.is_empty());
        }
    }

    #[test]
    fn a_directory_failure_after_the_last_known_file_invalidates_the_scan() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("init.lua"), "x = 1").unwrap();
        let iter = fs::read_dir(dir.path()).unwrap().chain(std::iter::once(Err(
            std::io::ErrorKind::PermissionDenied.into(),
        )));
        let mut files = Vec::new();
        let err = super::add_entries(dir.path(), iter, &mut Vec::new(), &mut files).unwrap_err();
        assert_eq!(files, ["init.lua"]);
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn a_toml_lock_is_read_and_the_next_save_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join(LEGACY_LOCK_FILE);
        let toml = "version = 1\n\n[plugins.web]\nversion = \"1.2.0\"\n\
                    registry = \"https://kura.example/\"\ncommit = \"c0ffee\"\n\n\
                    [plugins.web.files]\n\"lib/a.stav\" = \"ab12\"\n";
        fs::write(&legacy, toml).unwrap();

        let lock = Lock::load(dir.path()).unwrap();
        lock.save(dir.path()).unwrap();

        assert!(!legacy.exists());
        assert!(dir.path().join(LOCK_FILE).exists());
        assert_eq!(Lock::load(dir.path()).unwrap(), lock);
        assert_eq!(lock.plugins["web"].files["lib/a.stav"], "ab12");
    }
}
