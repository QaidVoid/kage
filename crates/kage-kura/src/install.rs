//! Installing a release into a plugins directory, and reading back what
//! is installed there.

use std::collections::BTreeMap;
use std::path::Path;

use kage_plugin::package::{self, Found, Manifest};
use semver::Version;

use crate::lock::{Lock, Locked, sha256_hex};
use crate::transport::{Reply, Transport};
use crate::{Error, Index, Registry, Release};

/// The most files one package may install.
const MAX_FILES: usize = 256;

/// The most bytes one package may install.
const MAX_BYTES: u64 = 4 * 1024 * 1024;

/// The interprocess lock file in a plugins directory.
const DIR_LOCK: &str = ".kura.lock";

/// What an install did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    /// The package name.
    pub name: String,
    /// The version now installed.
    pub version: Version,
    /// The version it replaced, when one was installed from a registry.
    pub previous: Option<Version>,
    /// Every capability the package may request. None is granted.
    pub capabilities: Vec<String>,
}

/// The interprocess lock held while a plugins directory changes.
struct DirLock {
    file: std::fs::File,
}

impl DirLock {
    fn acquire(plugins_dir: &Path) -> Result<Self, Error> {
        std::fs::create_dir_all(plugins_dir)
            .map_err(|e| Error::Io(format!("create {}: {e}", plugins_dir.display())))?;
        let path = plugins_dir.join(DIR_LOCK);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| Error::Io(format!("open {}: {e}", path.display())))?;
        file.lock()
            .map_err(|e| Error::Io(format!("lock {}: {e}", path.display())))?;
        Ok(Self { file })
    }
}

impl Drop for DirLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn check_update(
    name: &str,
    previous: Option<&Locked>,
    expected: Option<&Locked>,
) -> Result<(), Error> {
    if expected.is_some() && previous != expected {
        return Err(Error::Conflict(format!(
            "{name} changed while fetching the index. Check the installed version and retry."
        )));
    }
    Ok(())
}

pub(crate) fn install(
    registry: &Registry,
    plugins_dir: &Path,
    index: &Index,
    name: &str,
    release: &Release,
    force: bool,
    expected: Option<&Locked>,
) -> Result<Installed, Error> {
    package::check_name(name).map_err(Error::Integrity)?;
    check_commit(&release.commit)?;
    let _dir_lock = DirLock::acquire(plugins_dir)?;
    let mut lock = Lock::load(plugins_dir)?;
    let previous = lock.plugins.get(name);
    check_update(name, previous, expected)?;
    let replacing = check_target(plugins_dir, name, previous, force)?;
    let files = download(registry.transport.as_ref(), index, name, release)?;
    let capabilities = check_manifest(name, release, &files)?;

    let io = |what: &str, path: &Path, err: std::io::Error| {
        Error::Io(format!("{what} {}: {err}", path.display()))
    };
    let proposed = Locked {
        version: release.version.clone(),
        registry: registry.url().to_owned(),
        commit: release.commit.clone(),
        files: files
            .iter()
            .map(|(rel, bytes)| (rel.clone(), sha256_hex(bytes)))
            .collect(),
    };
    let target = plugins_dir.join(name);
    let staging = plugins_dir.join(format!(".{name}.kura-new-{}", std::process::id()));
    let old = plugins_dir.join(format!(".{name}.kura-old-{}", std::process::id()));
    let script = plugins_dir.join(format!("{name}.lua"));
    let script_old = plugins_dir.join(format!(".{name}.lua.kura-old-{}", std::process::id()));
    let retained = |err| {
        Error::Conflict(format!(
            "{err}. Check for retained files at {}, {} and {} before retrying",
            old.display(),
            staging.display(),
            script_old.display()
        ))
    };
    check_backups([&old, &script_old, &staging])?;
    std::fs::create_dir(&staging).map_err(|e| io("create", &staging, e))?;
    let mut script_moved = false;
    let attempt = (|| {
        stage(&staging, &files).map_err(|e| io("stage", &staging, e))?;
        verify_publication(&staging, name, Some(&proposed))?;
        if check_target(plugins_dir, name, previous, force)? != replacing {
            return Err(Error::Conflict(format!("{name} changed during download")));
        }
        if force && metadata(&script)?.is_some() {
            absent(&script_old)?;
            move_exclusive(&script, &script_old).map_err(|e| io("move aside", &script, e))?;
            script_moved = true;
            check_parked_script(&script_old)?;
        }
        if replacing {
            absent(&old)?;
            move_exclusive(&target, &old).map_err(|e| io("move aside", &target, e))?;
            check_parked(&old, &target, name, previous, force)?;
        }
        let parked = replacing.then_some(old.as_path());
        publish(&staging, &target, &script, parked)
    })();
    if let Err(err) = attempt {
        let cleanup = remove_dir(&staging);
        let restored = restore_script(&script, &script_old, script_moved);
        if cleanup.is_err() || restored.is_err() {
            return Err(retained(err));
        }
        return Err(err);
    }

    let displaced = lock.plugins.insert(name.to_owned(), proposed);
    let parked = replacing.then_some(old.as_path());
    let save = (|| {
        verify_publication(&target, name, lock.plugins.get(name))?;
        absent(&script)?;
        lock.save(plugins_dir)
    })();
    if let Err(err) = save {
        let result = rollback_package(&target, &staging, parked, name, lock.plugins.get(name));
        let script_result = restore_script(&script, &script_old, script_moved);
        if result.is_err() || script_result.is_err() {
            return Err(retained(err));
        }
        return Err(err);
    }
    let retired = parked
        .map(|path| retire(path, name, displaced.as_ref(), force))
        .transpose();
    if script_moved
        && (check_parked_script(&script_old).is_err() || std::fs::remove_file(&script_old).is_err())
    {
        return Err(retained(Error::Conflict(format!(
            "{name} was installed but cleanup failed"
        ))));
    }
    retired?;
    Ok(Installed {
        name: name.to_owned(),
        version: release.version.clone(),
        previous: displaced.map(|entry| entry.version),
        capabilities,
    })
}

fn check_backups(paths: [&Path; 3]) -> Result<(), Error> {
    for saved in paths {
        if metadata(saved)?.is_some() {
            return Err(Error::Conflict(format!(
                "recover the previous installation at {} before retrying",
                saved.display()
            )));
        }
    }
    Ok(())
}

fn stage(staging: &Path, files: &BTreeMap<String, Vec<u8>>) -> std::io::Result<()> {
    use std::io::Write as _;
    for (rel, bytes) in files {
        let path = staging.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::File::create_new(&path)?.write_all(bytes)?;
    }
    Ok(())
}

fn verify_publication(target: &Path, name: &str, installed: Option<&Locked>) -> Result<(), Error> {
    if !check_package(target, name, installed, false)? {
        return Err(Error::Conflict(format!(
            "{name} disappeared during installation"
        )));
    }
    Ok(())
}

/// Move the failed publication out of service before restoring the
/// previous tree. Keep the failed package if an editor changed it.
fn rollback_package(
    target: &Path,
    staging: &Path,
    parked: Option<&Path>,
    name: &str,
    installed: Option<&Locked>,
) -> Result<(), Error> {
    verify_publication(target, name, installed)?;
    absent(staging)?;
    move_exclusive(target, staging).map_err(|e| Error::Io(e.to_string()))?;
    if let Err(err) = verify_publication(staging, name, installed) {
        restore(staging, target)?;
        return Err(err);
    }
    if let Some(backup) = parked {
        restore(backup, target)?;
    }
    remove_dir(staging).map_err(|e| Error::Io(e.to_string()))
}

/// A writer that still holds a descriptor can change a moved file during
/// publication. Leave this tree available for recovery if it no longer
/// matches the displaced generation, even after a successful lock update.
fn retire(old: &Path, name: &str, prior: Option<&Locked>, force: bool) -> Result<(), Error> {
    if !matches!(check_package(old, name, prior, force), Ok(true)) || remove_dir(old).is_err() {
        return Err(Error::Conflict(format!(
            "{name} was installed. Check the previous package at {} before retrying.",
            old.display()
        )));
    }
    Ok(())
}

fn metadata(path: &Path) -> Result<Option<std::fs::Metadata>, Error> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(Error::Io(format!("inspect {}: {err}", path.display()))),
    }
}

fn check_target(
    plugins_dir: &Path,
    name: &str,
    locked: Option<&Locked>,
    force: bool,
) -> Result<bool, Error> {
    let script = plugins_dir.join(format!("{name}.lua"));
    if let Some(meta) = metadata(&script)?
        && (!force || !meta.is_file())
    {
        return Err(Error::Conflict(format!(
            "a script named {name}.lua is installed; remove it, or force the install to replace a regular file"
        )));
    }
    check_package(&plugins_dir.join(name), name, locked, force)
}

fn check_package(
    path: &Path,
    name: &str,
    locked: Option<&Locked>,
    force: bool,
) -> Result<bool, Error> {
    let Some(meta) = metadata(path)? else {
        return Ok(false);
    };
    if meta.is_symlink() {
        return Err(Error::Conflict(format!(
            "{name} is a link to a local checkout; remove the link to install from the registry"
        )));
    }
    if !meta.is_dir() {
        return Err(Error::Conflict(format!(
            "{} is not a package directory",
            path.display()
        )));
    }
    if !force {
        let Some(locked) = locked else {
            return Err(Error::Conflict(format!(
                "a local package named {name} is installed; force the install to replace it"
            )));
        };
        let changed = locked.changed_files(path);
        if !changed.is_empty() {
            return Err(Error::Conflict(format!(
                "{name} has local changes ({}); force the install to discard them",
                changed.join(", ")
            )));
        }
    }
    Ok(true)
}

/// Recheck the actual tree taken out of service. A new occupant must
/// survive a failed restoration alongside the parked local edits.
fn check_parked(
    old: &Path,
    target: &Path,
    name: &str,
    locked: Option<&Locked>,
    force: bool,
) -> Result<(), Error> {
    let validated = check_package(old, name, locked, force);
    let err = match validated {
        Ok(true) => return Ok(()),
        Ok(false) => {
            return Err(Error::Conflict(format!(
                "the parked {name} directory disappeared"
            )));
        }
        Err(err) => err,
    };
    restore(old, target)?;
    Err(err)
}

fn absent(path: &Path) -> Result<(), Error> {
    if metadata(path)?.is_some() {
        return Err(Error::Conflict(format!(
            "{} appeared during installation",
            path.display()
        )));
    }
    Ok(())
}

/// A separate presence check cannot protect a name reclaimed by an
/// editor between the check and the move.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn move_exclusive(from: &Path, to: &Path) -> std::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(Into::into)
}

/// The standard Windows rename can retry with replacement enabled.
/// Use MoveFileExW without that flag for both scripts and directories.
#[cfg(windows)]
fn move_exclusive(from: &Path, to: &Path) -> std::io::Result<()> {
    if [from, to]
        .iter()
        .any(|p| p.as_os_str().as_encoded_bytes().contains(&0))
    {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    atomicwrites::move_atomic(from, to)
}

#[cfg(not(any(
    windows,
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple"
)))]
fn move_exclusive(_from: &Path, _to: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

fn restore(backup: &Path, target: &Path) -> Result<(), Error> {
    if absent(target).is_err() || move_exclusive(backup, target).is_err() {
        return Err(Error::Conflict(format!(
            "recover local changes at {} before retrying",
            backup.display()
        )));
    }
    Ok(())
}

fn check_parked_script(path: &Path) -> Result<(), Error> {
    if !metadata(path)?.is_some_and(|m| m.is_file()) {
        return Err(Error::Conflict(
            "the script changed during replacement".into(),
        ));
    }
    Ok(())
}

fn place_package(staging: &Path, target: &Path) -> Result<(), Error> {
    move_exclusive(staging, target).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists || target.symlink_metadata().is_ok() {
            Error::Conflict(format!("{} appeared during installation", target.display()))
        } else {
            Error::Io(format!("move into place {}: {e}", target.display()))
        }
    })
}

/// Both names must still be free after the parked tree was scanned.
/// A new occupant prevents restoration without concealing the backup.
fn publish(
    staging: &Path,
    target: &Path,
    script: &Path,
    parked: Option<&Path>,
) -> Result<(), Error> {
    let result = absent(script).and_then(|()| place_package(staging, target));
    if result.is_err()
        && let Some(old) = parked
    {
        restore(old, target)?;
    }
    result
}

/// Every file of `release`, downloaded and checked against the index.
fn download(
    transport: &dyn Transport,
    index: &Index,
    name: &str,
    release: &Release,
) -> Result<BTreeMap<String, Vec<u8>>, Error> {
    if release.files.len() > MAX_FILES {
        return Err(Error::Integrity(format!(
            "{name} {} lists {} files; the limit is {MAX_FILES}",
            release.version,
            release.files.len()
        )));
    }
    let mut total: u64 = 0;
    for file in &release.files {
        if file.size > MAX_BYTES {
            return Err(Error::Integrity(format!(
                "{name} {}: {} is {} bytes; the limit is {MAX_BYTES}",
                release.version, file.path, file.size
            )));
        }
        total = total.checked_add(file.size).ok_or_else(|| {
            Error::Integrity(format!(
                "{name} {} lists sizes that overflow a byte count",
                release.version
            ))
        })?;
        if total > MAX_BYTES {
            return Err(Error::Integrity(format!(
                "{name} {} is {total} bytes; the limit is {MAX_BYTES}",
                release.version
            )));
        }
    }
    let base = index.base.trim_end_matches('/');
    let mut files = BTreeMap::new();
    for entry in &release.files {
        check_path(&entry.path)?;
        let url = format!("{base}/{}/plugins/{name}/{}", release.commit, entry.path);
        let bytes = match transport
            .get(&url, None, entry.size)
            .map_err(Error::Network)?
        {
            Reply::Body { bytes, .. } => bytes,
            Reply::NotModified => {
                return Err(Error::Network(format!("{url}: unexpected 304")));
            }
        };
        if bytes.len() as u64 != entry.size || sha256_hex(&bytes) != entry.sha256 {
            return Err(Error::Integrity(format!(
                "{name} {}: {} does not match the index; nothing was installed",
                release.version, entry.path
            )));
        }
        if files.insert(entry.path.clone(), bytes).is_some() {
            return Err(Error::Integrity(format!(
                "{name} {} lists {} twice",
                release.version, entry.path
            )));
        }
    }
    Ok(files)
}

/// The downloaded manifest must be the release the index describes,
/// declare exactly the capabilities the index lists, and be loadable
/// by this kage. Returns the installed manifest's capability list, the
/// one the user approves.
fn check_manifest(
    name: &str,
    release: &Release,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<Vec<String>, Error> {
    if !files.contains_key(package::ENTRY) {
        return Err(Error::Integrity(format!(
            "{name} {} has no {}",
            release.version,
            package::ENTRY
        )));
    }
    let text = files
        .get(package::MANIFEST)
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .ok_or_else(|| {
            Error::Integrity(format!(
                "{name} {} has no readable {}",
                release.version,
                package::MANIFEST
            ))
        })?;
    let manifest = Manifest::parse(text).map_err(Error::Integrity)?;
    if manifest.name != name || manifest.version != release.version {
        return Err(Error::Integrity(format!(
            "{name} {}: its plugin.toml says {} {}",
            release.version, manifest.name, manifest.version
        )));
    }
    if manifest.api > kage_plugin::api::API_VERSION {
        return Err(Error::NeedsNewerKage {
            release: format!("{name}@{}", release.version),
            api: manifest.api,
        });
    }
    let mut declared = manifest.capabilities.clone();
    let mut listed = release.capabilities.clone();
    declared.sort();
    listed.sort();
    if declared != listed {
        return Err(Error::Integrity(format!(
            "{name} {}: its plugin.toml declares capabilities [{}], but the index lists [{}]",
            release.version,
            manifest.capabilities.join(", "),
            release.capabilities.join(", ")
        )));
    }
    Ok(manifest.capabilities)
}

/// A path the index may name: `plugin.toml`, `init.lua`, or a `.lua`
/// module under `lua/`, with plain segments only.
fn check_path(path: &str) -> Result<(), Error> {
    let plain = path.split('/').all(|segment| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    });
    let shipped = path == package::MANIFEST
        || path == package::ENTRY
        || path.starts_with("lua/") && Path::new(path).extension().is_some_and(|ext| ext == "lua");
    if plain && shipped {
        Ok(())
    } else {
        Err(Error::Integrity(format!(
            "the index names a file kage does not install: {path}"
        )))
    }
}

fn check_commit(commit: &str) -> Result<(), Error> {
    let hex = commit.bytes().all(|b| b.is_ascii_hexdigit());
    if hex && matches!(commit.len(), 40 | 64) {
        Ok(())
    } else {
        Err(Error::Integrity(format!(
            "the index names a commit that is not a hash: {commit}"
        )))
    }
}

fn remove_dir(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// Puts a script moved aside by a forced install back when it fails.
fn restore_script(script: &Path, script_old: &Path, moved: bool) -> Result<(), Error> {
    if moved {
        restore(script_old, script)?;
    }
    Ok(())
}

/// Removes plugin `name` from `plugins_dir`: its script, its package
/// directory, or both, and its lock entry. A symlinked package loses
/// only its link, never the checkout it points at. Returns whether
/// anything was there.
///
/// # Errors
///
/// A file cannot be removed, or the lock cannot be updated.
pub fn remove(plugins_dir: &Path, name: &str) -> Result<bool, Error> {
    package::check_name(name).map_err(Error::Conflict)?;
    if !plugins_dir.exists() {
        return Ok(false);
    }
    let _dir_lock = DirLock::acquire(plugins_dir)?;
    let io =
        |path: &Path, err: std::io::Error| Error::Io(format!("remove {}: {err}", path.display()));
    let script = plugins_dir.join(format!("{name}.lua"));
    let dir = plugins_dir.join(name);
    let is_package = dir.join(package::MANIFEST).is_file() || dir.join(package::ENTRY).is_file();
    let mut found = false;
    if script.is_file() {
        std::fs::remove_file(&script).map_err(|e| io(&script, e))?;
        found = true;
    }
    if is_package {
        let linked = dir
            .symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_symlink());
        if linked {
            std::fs::remove_file(&dir)
                .or_else(|_| std::fs::remove_dir(&dir))
                .map_err(|e| io(&dir, e))?;
        } else {
            std::fs::remove_dir_all(&dir).map_err(|e| io(&dir, e))?;
        }
        found = true;
    }
    Lock::forget(plugins_dir, name)?;
    Ok(found)
}

/// A plugin's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A `<name>.lua` file.
    Script,
    /// A `<name>/` package.
    Package,
}

/// One installed plugin as the registry sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginStatus {
    /// The plugin name.
    pub name: String,
    /// Script or package.
    pub kind: Kind,
    /// The package's own version, from its manifest.
    pub version: Option<Version>,
    /// Its lock entry, when it came from a registry.
    pub locked: Option<Locked>,
    /// The registry URL recorded in the lock, when it came from one.
    pub registry: Option<String>,
    /// Whether that registry differs from the one this status was asked
    /// about, so its releases were not compared.
    pub registry_mismatch: bool,
    /// Files changed since it was installed from a registry.
    pub changed: Vec<String>,
    /// A newer release this kage can load, when the index has one.
    pub update: Option<Version>,
    /// Why the installed release was withdrawn, when it was.
    pub yanked: Option<String>,
}

/// Every plugin in `plugins_dir`, with what the registry and its index
/// say about the ones a registry installed. `registry` pairs the index
/// URL with the index itself; a package the lock records from another
/// registry is not compared against this one.
///
/// # Errors
///
/// The directory or its lock cannot be read.
pub fn status(
    plugins_dir: &Path,
    registry: Option<(&str, &Index)>,
) -> Result<Vec<PluginStatus>, Error> {
    let lock = Lock::load(plugins_dir)?;
    let found = package::discover(plugins_dir)
        .map_err(|e| Error::Io(format!("{}: {e}", plugins_dir.display())))?;
    let (registry_url, index) = match registry {
        Some((url, index)) => (Some(url), Some(index)),
        None => (None, None),
    };
    let mut out = Vec::new();
    for entry in found {
        let (name, kind, dir) = match entry {
            Found::Script { name, .. } => (name, Kind::Script, None),
            Found::Package { name, dir } => (name, Kind::Package, Some(dir)),
            Found::Invalid { .. } => continue,
        };
        let version = dir
            .as_deref()
            .and_then(|dir| Manifest::read(dir).ok())
            .map(|manifest| manifest.version);
        let locked = dir.as_ref().and_then(|_| lock.plugins.get(&name).cloned());
        let registry_mismatch = match (&locked, registry_url) {
            (Some(locked), Some(url)) => locked.registry != url,
            _ => false,
        };
        let changed = match (&locked, &dir) {
            (Some(locked), Some(dir)) => locked.changed_files(dir),
            _ => Vec::new(),
        };
        let package = if registry_mismatch {
            None
        } else {
            locked.as_ref().and_then(|_| index?.packages.get(&name))
        };
        let update = package
            .and_then(|_| index?.resolve(&name, None).ok())
            .filter(|release| locked.as_ref().is_some_and(|l| release.version > l.version))
            .map(|release| release.version.clone());
        let yanked = package.and_then(|package| {
            let installed = &locked.as_ref()?.version;
            let release = package.releases.iter().find(|r| &r.version == installed)?;
            release.yanked.clone()
        });
        let registry = locked.as_ref().map(|locked| locked.registry.clone());
        out.push(PluginStatus {
            name,
            kind,
            version,
            locked,
            registry,
            registry_mismatch,
            changed,
            update,
            yanked,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_between_precheck_and_parking_are_restored_or_retained_for_recovery() {
        for occupied in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let live = root.path().join("notes");
            let old = root.path().join(".notes.kura-old");
            let expected = Locked {
                version: "1.0.0".parse().unwrap(),
                registry: String::new(),
                commit: String::new(),
                files: BTreeMap::from([("init.lua".into(), sha256_hex(b"original"))]),
            };
            std::fs::create_dir(&live).unwrap();
            std::fs::write(live.join("init.lua"), "original").unwrap();
            assert!(check_target(root.path(), "notes", Some(&expected), false).unwrap());
            std::fs::write(live.join("init.lua"), "local").unwrap();
            std::fs::rename(&live, &old).unwrap();
            if occupied {
                std::fs::create_dir(&live).unwrap();
                std::fs::write(live.join("init.lua"), "replacement").unwrap();
            }
            let err = check_parked(&old, &live, "notes", Some(&expected), false).unwrap_err();
            assert!(matches!(err, Error::Conflict(_)));
            let preserved = if occupied {
                assert!(err.to_string().contains(&old.display().to_string()));
                assert_eq!(
                    std::fs::read(live.join("init.lua")).unwrap(),
                    b"replacement"
                );
                &old
            } else {
                &live
            };
            assert_eq!(std::fs::read(preserved.join("init.lua")).unwrap(), b"local");
        }
    }

    #[test]
    fn a_new_script_or_directory_at_publication_preserves_both_generations() {
        for add_script in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let live = root.path().join("web");
            let script = root.path().join("web.lua");
            let old = root.path().join(".old");
            let staging = root.path().join(".new");
            std::fs::create_dir(&staging).unwrap();
            std::fs::create_dir(&old).unwrap();
            std::fs::write(old.join("init.lua"), "original").unwrap();
            if add_script {
                std::fs::write(&script, "script").unwrap();
            } else {
                std::fs::create_dir(&live).unwrap();
                std::fs::write(live.join("notes.txt"), "new").unwrap();
            }
            let err = publish(&staging, &live, &script, Some(&old)).unwrap_err();
            assert!(matches!(err, Error::Conflict(_)));
            if add_script {
                assert_eq!(std::fs::read(script).unwrap(), b"script");
                assert_eq!(std::fs::read(live.join("init.lua")).unwrap(), b"original");
            } else {
                assert!(err.to_string().contains(&old.display().to_string()));
                assert_eq!(std::fs::read(old.join("init.lua")).unwrap(), b"original");
                assert_eq!(std::fs::read(live.join("notes.txt")).unwrap(), b"new");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn rollback_does_not_displace_a_new_checkout() {
        let root = tempfile::tempdir().unwrap();
        let live = root.path().join("web");
        let staged = root.path().join("staged");
        let old = root.path().join("old");
        std::fs::create_dir(&old).unwrap();
        std::os::unix::fs::symlink("checkout", &live).unwrap();
        assert!(rollback_package(&live, &staged, Some(&old), "web", None).is_err());
        assert_eq!(std::fs::read_link(live).unwrap(), Path::new("checkout"));
        assert!(old.is_dir());
        assert!(!staged.is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn a_parked_script_link_must_be_restored() {
        let root = tempfile::tempdir().unwrap();
        let live = root.path().join("web.lua");
        let saved = root.path().join(".script");
        std::fs::write(root.path().join("checkout"), "local").unwrap();
        std::os::unix::fs::symlink("checkout", &saved).unwrap();
        assert!(matches!(
            check_parked_script(&saved),
            Err(Error::Conflict(_))
        ));
        restore_script(&live, &saved, true).unwrap();
        assert!(live.is_symlink());
        assert_eq!(std::fs::read(live).unwrap(), b"local");
    }

    #[test]
    fn exclusive_moves_preserve_a_reclaimed_name() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("backup");
        let to = dir.path().join("live");
        absent(&to).unwrap();
        std::fs::create_dir(&from).unwrap();
        std::fs::create_dir(&to).unwrap();
        assert!(matches!(place_package(&from, &to), Err(Error::Conflict(_))));
        assert!(from.is_dir() && to.is_dir());
        std::fs::remove_dir(&from).unwrap();
        std::fs::remove_dir(&to).unwrap();
        absent(&to).unwrap();
        std::fs::write(&from, "original").unwrap();
        std::fs::write(&to, "edit").unwrap();
        assert!(move_exclusive(&from, &to).is_err());
        assert_eq!(std::fs::read(&from).unwrap(), b"original");
        assert_eq!(std::fs::read(&to).unwrap(), b"edit");
    }

    #[test]
    fn an_open_editor_can_modify_the_old_generation_during_publication() {
        use std::io::Write;
        let root = tempfile::tempdir().unwrap();
        let live = root.path().join("notes");
        let old = root.path().join(".notes.kura-old");
        std::fs::create_dir(&live).unwrap();
        let mut file = std::fs::File::create(live.join("init.lua")).unwrap();
        file.write_all(b"old").unwrap();
        #[cfg(windows)]
        drop(file);
        let stamp = Locked {
            version: "1.0.0".parse().unwrap(),
            registry: String::new(),
            commit: String::new(),
            files: BTreeMap::from([("init.lua".into(), sha256_hex(b"old"))]),
        };
        std::fs::rename(&live, &old).unwrap();
        check_parked(&old, &live, "notes", Some(&stamp), false).unwrap();
        std::fs::create_dir(&live).unwrap();
        #[cfg(windows)]
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(old.join("init.lua"))
            .unwrap();
        file.write_all(b" edit").unwrap();
        drop(file);
        let err = retire(&old, "notes", Some(&stamp), false).unwrap_err();
        assert!(err.to_string().contains(&old.display().to_string()));
        assert_eq!(std::fs::read(old.join("init.lua")).unwrap(), b"old edit");
        assert!(live.is_dir());
    }
}
