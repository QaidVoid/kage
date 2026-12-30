//! Changes files under a lock that every writer of the same file shares.

use std::path::Path;

use crate::error::{Error, Result};

/// The suffix of the sibling lock file that serializes edits of one
/// file.
const LOCK_SUFFIX: &str = ".lock";

/// Runs `change` on the text of the file at `path`, or on an empty text
/// when there is none, then replaces the file atomically with what
/// `change` returns. Only the owner can read the file afterwards,
/// because settings can hold secrets. An unchanged text writes nothing.
///
/// The lock is held across the read, the change and the write, across
/// threads and processes, so two edits of different settings survive.
///
/// # Errors
///
/// The lock cannot be taken, the file cannot be read or written, or
/// `change` fails. An edit also fails when the file changed on disk
/// while it ran, which a writer that does not take the lock could do.
pub(super) fn update<T>(
    path: &Path,
    change: impl FnOnce(&str) -> Result<(String, T)>,
) -> Result<T> {
    let _lock = lock(path)?;
    let original = text(path)?;
    let (changed, output) = change(&original)?;
    if text(path)? != original {
        return Err(Error::ConfigWrite(
            "the file changed while it was being edited".to_owned(),
        ));
    }
    if changed != original {
        crate::fsutil::atomic_write_private(path, changed.as_bytes())?;
    }
    Ok(output)
}

fn text(path: &Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e.into()),
    }
}

/// Takes the exclusive sibling lock of the file at `path`, held until
/// the returned file is dropped. A symbolic link locks the target's
/// directory, so every path to one config shares the lock.
fn lock(path: &Path) -> Result<std::fs::File> {
    let target = crate::fsutil::resolve_symlinks(path)?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut lock_path = target.into_os_string();
    lock_path.push(LOCK_SUFFIX);
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)?;
    lock.lock()?;
    Ok(lock)
}
