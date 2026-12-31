//! Installing a release into a plugins directory, and reading back what
//! is installed there.

use std::collections::BTreeMap;
use std::path::Path;

use kage_plugin::package;
use semver::Version;

use crate::lock::{Lock, Locked, sha256_hex};
use crate::transport::{Reply, Transport};
use crate::{Error, Index, Registry, Release};

/// The most files one package may install.
pub(crate) const MAX_FILES: usize = 256;

/// The most bytes one package may install.
pub(crate) const MAX_BYTES: u64 = 4 * 1024 * 1024;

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
    let holder = plugins_dir.join(format!(".{name}.kura-new-{}", std::process::id()));
    let staging = holder.join(name);
    let old = plugins_dir.join(format!(".{name}.kura-old-{}", std::process::id()));
    let retained = |err| {
        Error::Conflict(format!(
            "{err}. Check for retained files at {} and {} before retrying",
            old.display(),
            holder.display()
        ))
    };
    check_backups(&[&old, &holder])?;
    std::fs::create_dir_all(&staging).map_err(|e| io("create", &staging, e))?;
    let attempt = (|| {
        stage(&staging, &files).map_err(|e| io("stage", &staging, e))?;
        verify_publication(&staging, name, Some(&proposed))?;
        let capabilities = check_manifest(&staging, name, release)?;
        if check_target(plugins_dir, name, previous, force)? != replacing {
            return Err(Error::Conflict(format!("{name} changed during download")));
        }
        if replacing {
            absent(&old)?;
            move_exclusive(&target, &old).map_err(|e| io("move aside", &target, e))?;
            check_parked(&old, &target, name, previous, force)?;
        }
        let parked = replacing.then_some(old.as_path());
        publish(&staging, &target, parked)?;
        Ok(capabilities)
    })();
    let capabilities = match attempt {
        Ok(capabilities) => capabilities,
        Err(err) => {
            return Err(match remove_dir(&holder) {
                Ok(()) => err,
                Err(_) => retained(err),
            });
        }
    };

    let displaced = lock.plugins.insert(name.to_owned(), proposed);
    let parked = replacing.then_some(old.as_path());
    let save = (|| {
        verify_publication(&target, name, lock.plugins.get(name))?;
        lock.save(plugins_dir)
    })();
    if let Err(err) = save {
        let result = rollback_package(&target, &staging, parked, name, lock.plugins.get(name));
        if result
            .and_then(|()| remove_dir(&holder).map_err(|e| Error::Io(e.to_string())))
            .is_err()
        {
            return Err(retained(err));
        }
        return Err(err);
    }
    remove_dir(&holder).map_err(|e| io("remove", &holder, e))?;
    if let Some(path) = parked {
        retire(path, name, displaced.as_ref(), force)?;
    }
    Ok(Installed {
        name: name.to_owned(),
        version: release.version.clone(),
        previous: displaced.map(|entry| entry.version),
        capabilities,
    })
}

fn check_backups(paths: &[&Path]) -> Result<(), Error> {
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

pub(crate) fn stage(staging: &Path, files: &BTreeMap<String, Vec<u8>>) -> std::io::Result<()> {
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
/// Use MoveFileExW without that flag.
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

fn place_package(staging: &Path, target: &Path) -> Result<(), Error> {
    move_exclusive(staging, target).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists || target.symlink_metadata().is_ok() {
            Error::Conflict(format!("{} appeared during installation", target.display()))
        } else {
            Error::Io(format!("move into place {}: {e}", target.display()))
        }
    })
}

/// The name must still be free after the parked tree was scanned. A
/// new occupant prevents restoration without concealing the backup.
fn publish(staging: &Path, target: &Path, parked: Option<&Path>) -> Result<(), Error> {
    let result = place_package(staging, target);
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

/// The staged package must be the release the index describes and
/// declare exactly the capabilities the index lists. Returns those, the
/// list the user approves.
fn check_manifest(staging: &Path, name: &str, release: &Release) -> Result<Vec<String>, Error> {
    let version = &release.version;
    if !staging.join(package::ENTRY).is_file() {
        return Err(Error::Integrity(format!(
            "{name} {version} has no {}",
            package::ENTRY
        )));
    }
    let descriptor = package::describe(staging)
        .map_err(|e| Error::Integrity(format!("{name} {version}: {e}")))?;
    if descriptor.version != *version {
        return Err(Error::Integrity(format!(
            "{name} {version}: its {} says {}",
            package::PACKAGE,
            descriptor.version
        )));
    }
    let mut declared: Vec<String> = descriptor
        .requests
        .iter()
        .map(kage_plugin::Capability::name)
        .collect();
    let mut listed = release.capabilities.clone();
    declared.sort();
    listed.sort();
    if declared != listed {
        return Err(Error::Integrity(format!(
            "{name} {version}: its {} declares capabilities [{}], but the index lists [{}]",
            package::MANIFEST,
            declared.join(", "),
            listed.join(", ")
        )));
    }
    Ok(declared)
}

/// A path the index may name: Stav and Markdown files, with plain
/// segments only and none hidden.
pub(crate) fn check_path(path: &str) -> Result<(), Error> {
    let plain = path.split('/').all(|segment| {
        !segment.starts_with('.')
            && !segment.is_empty()
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    });
    if plain && is_shipped(path) {
        Ok(())
    } else {
        Err(Error::Integrity(format!(
            "the index names a file kage does not install: {path}"
        )))
    }
}

/// Whether kage installs a file of this kind.
pub(crate) fn is_shipped(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|ext| ext == "stav" || ext == "md")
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

/// Removes package `name` from `plugins_dir` and its lock entry. A
/// symlinked package loses only its link, never the checkout it points
/// at. Returns whether anything was there. The package stays in place
/// when the lock cannot be updated.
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
    let dir = plugins_dir.join(name);
    let locked = Lock::load(plugins_dir)?.plugins.contains_key(name);
    let is_link = match metadata(&dir)? {
        Some(meta) if locked || package::is_package(&dir) => meta.is_symlink(),
        _ => {
            Lock::forget(plugins_dir, name)?;
            return Ok(false);
        }
    };
    let parked = plugins_dir.join(format!(".{name}.kura-old-{}", std::process::id()));
    check_backups(&[&parked])?;
    move_exclusive(&dir, &parked)
        .map_err(|e| Error::Io(format!("remove {}: {e}", dir.display())))?;
    if let Err(err) = Lock::forget(plugins_dir, name) {
        restore(&parked, &dir)?;
        return Err(err);
    }
    let deleted = if is_link {
        std::fs::remove_file(&parked).or_else(|_| std::fs::remove_dir(&parked))
    } else {
        std::fs::remove_dir_all(&parked)
    };
    deleted.map_err(|e| {
        Error::Io(format!(
            "{name} is removed, but its files are still at {}: {e}",
            parked.display()
        ))
    })?;
    Ok(true)
}

/// One installed plugin as the registry sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginStatus {
    /// The plugin name.
    pub name: String,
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
    for package::Found { name, dir } in found {
        let version = package::describe(&dir).ok().map(|found| found.version);
        let locked = lock.plugins.get(&name).cloned();
        let registry_mismatch = match (&locked, registry_url) {
            (Some(locked), Some(url)) => locked.registry != url,
            _ => false,
        };
        let changed = locked
            .as_ref()
            .map(|locked| locked.changed_files(&dir))
            .unwrap_or_default();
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
                files: BTreeMap::from([("init.stav".into(), sha256_hex(b"original"))]),
            };
            std::fs::create_dir(&live).unwrap();
            std::fs::write(live.join("init.stav"), "original").unwrap();
            assert!(check_target(root.path(), "notes", Some(&expected), false).unwrap());
            std::fs::write(live.join("init.stav"), "local").unwrap();
            std::fs::rename(&live, &old).unwrap();
            if occupied {
                std::fs::create_dir(&live).unwrap();
                std::fs::write(live.join("init.stav"), "replacement").unwrap();
            }
            let err = check_parked(&old, &live, "notes", Some(&expected), false).unwrap_err();
            assert!(matches!(err, Error::Conflict(_)));
            let preserved = if occupied {
                assert!(err.to_string().contains(&old.display().to_string()));
                assert_eq!(
                    std::fs::read(live.join("init.stav")).unwrap(),
                    b"replacement"
                );
                &old
            } else {
                &live
            };
            assert_eq!(
                std::fs::read(preserved.join("init.stav")).unwrap(),
                b"local"
            );
        }
    }

    #[test]
    fn a_new_directory_at_publication_preserves_both_generations() {
        let root = tempfile::tempdir().unwrap();
        let live = root.path().join("web");
        let old = root.path().join(".old");
        let staging = root.path().join(".new");
        for dir in [&staging, &old, &live] {
            std::fs::create_dir(dir).unwrap();
        }
        std::fs::write(old.join("init.stav"), "original").unwrap();
        std::fs::write(live.join("notes.txt"), "new").unwrap();
        let err = publish(&staging, &live, Some(&old)).unwrap_err();
        assert!(matches!(err, Error::Conflict(_)));
        assert!(err.to_string().contains(&old.display().to_string()));
        assert_eq!(std::fs::read(old.join("init.stav")).unwrap(), b"original");
        assert_eq!(std::fs::read(live.join("notes.txt")).unwrap(), b"new");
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
        let mut file = std::fs::File::create(live.join("init.stav")).unwrap();
        file.write_all(b"old").unwrap();
        #[cfg(windows)]
        drop(file);
        let stamp = Locked {
            version: "1.0.0".parse().unwrap(),
            registry: String::new(),
            commit: String::new(),
            files: BTreeMap::from([("init.stav".into(), sha256_hex(b"old"))]),
        };
        std::fs::rename(&live, &old).unwrap();
        check_parked(&old, &live, "notes", Some(&stamp), false).unwrap();
        std::fs::create_dir(&live).unwrap();
        #[cfg(windows)]
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(old.join("init.stav"))
            .unwrap();
        file.write_all(b" edit").unwrap();
        drop(file);
        let err = retire(&old, "notes", Some(&stamp), false).unwrap_err();
        assert!(err.to_string().contains(&old.display().to_string()));
        assert_eq!(std::fs::read(old.join("init.stav")).unwrap(), b"old edit");
        assert!(live.is_dir());
    }
}
