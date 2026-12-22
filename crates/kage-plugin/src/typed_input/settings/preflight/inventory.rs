//! Capture both project homes, not just the winner chosen by a later loader.
//! Directory scans and text reads use the same no-link policy. Missing homes
//! are optional. Incomplete enumeration or a broken candidate is not absence.

use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use kage_core::config::TrustPart;
use kage_core::config::composition::project::Files;
use nix::errno::Errno;
use nix::fcntl::{AT_FDCWD, OFlag, OpenHow, ResolveFlag, openat2};
use sha2::{Digest, Sha256};

use super::Error;
use crate::typed_input::linux::Reader;
use crate::typed_input::syntax::{FILE_BYTES, FILES, TOTAL_BYTES};

#[derive(Eq, PartialEq)]
pub(super) struct Inventory {
    pub(super) root: (u64, u64),
    pub(super) config: bool,
    pub(super) files: Files,
}

fn pin(root: &File, path: &Path) -> Result<Option<File>, Error> {
    let how = OpenHow::new()
        .flags(OFlag::O_PATH | OFlag::O_CLOEXEC)
        .resolve(
            ResolveFlag::RESOLVE_BENEATH
                | ResolveFlag::RESOLVE_NO_SYMLINKS
                | ResolveFlag::RESOLVE_NO_XDEV,
        );
    match openat2(root, path, how) {
        Ok(fd) => Ok(Some(fd.into())),
        Err(Errno::ENOENT) => Ok(None),
        Err(_) => Err(Error::Inventory),
    }
}

/// Project texts have a separate, bounded inventory, never fed into Stav.
pub(super) fn capture(workdir: &Path) -> Result<Inventory, Error> {
    capture_with(workdir, |reader, path, limit| {
        reader.read(path, limit).map(|(text, _)| text)
    })
}

fn capture_with(
    workdir: &Path,
    read_text: impl Fn(&Reader, &Path, usize) -> Result<String, &'static str>,
) -> Result<Inventory, Error> {
    let reader = Reader::new(workdir).map_err(|_| Error::Inventory)?;
    let root = reader.identity().map_err(|_| Error::Inventory)?;
    let how = OpenHow::new()
        .flags(OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC)
        .resolve(ResolveFlag::RESOLVE_NO_SYMLINKS);
    let dir: File = openat2(AT_FDCWD, workdir, how)
        .map_err(|_| Error::Inventory)?
        .into();
    let meta = dir.metadata().map_err(|_| Error::Inventory)?;
    if root != (meta.dev(), meta.ino()) {
        return Err(Error::Inventory);
    }
    let config = pin(&dir, Path::new(".kage/kage.config.stav"))?.is_some();
    let mut files = Files::new();
    let mut count = 0;
    let mut remaining = TOTAL_BYTES;
    let mut add = |kind, path: &Path, optional| {
        if count == FILES {
            if optional && pin(&dir, path)?.is_none() {
                return Ok(());
            }
            return Err(Error::Inventory);
        }
        let text = match read_text(&reader, path, FILE_BYTES.min(remaining)) {
            Ok(text) => text,
            Err("source-missing") if optional => return Ok(()),
            Err(_) => return Err(Error::Inventory),
        };
        count += 1;
        remaining -= text.len();
        if files
            .entry(kind)
            .or_default()
            .insert(path.to_owned(), Sha256::digest(text.as_bytes()).into())
            .is_some()
        {
            return Err(Error::Inventory);
        }
        Ok(())
    };
    let mut visited = 0;
    for home in [".kage", ".agents"].map(Path::new) {
        add(TrustPart::Instructions, &home.join("AGENTS.md"), true)?;
        for kind in [TrustPart::Agents, TrustPart::Skills] {
            let base = home.join(kind.as_str());
            let Some(directory) = pin(&dir, &base)? else {
                continue;
            };
            let pinned = format!("/proc/self/fd/{}", directory.as_raw_fd());
            for entry in fs::read_dir(pinned).map_err(|_| Error::Inventory)? {
                visited += 1;
                if visited > FILES {
                    return Err(Error::Inventory);
                }
                let entry = entry.map_err(|_| Error::Inventory)?;
                let path = base.join(entry.file_name());
                if kind == TrustPart::Agents {
                    if path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                    {
                        add(kind, &path, false)?;
                    }
                } else {
                    let ty = entry.file_type().map_err(|_| Error::Inventory)?;
                    if ty.is_symlink() {
                        return Err(Error::Inventory);
                    }
                    if ty.is_dir() {
                        add(kind, &path.join("SKILL.md"), true)?;
                    }
                }
            }
        }
    }
    Ok(Inventory {
        root,
        config,
        files,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn present_file_after_capacity_is_never_read_but_optional_absence_is_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let agents = root.join(".kage/agents");
        fs::create_dir_all(&agents).unwrap();
        fs::write(root.join(".kage/AGENTS.md"), "fixture").unwrap();
        for n in 1..FILES {
            fs::write(agents.join(format!("{n}.md")), "fixture").unwrap();
        }
        let read_count = Cell::new(0);
        let read = |reader: &Reader, path: &Path, limit| {
            read_count.set(read_count.get() + 1);
            reader.read(path, limit).map(|(text, _)| text)
        };
        let captured = capture_with(root, read).unwrap();
        assert_eq!(
            captured
                .files
                .values()
                .map(std::collections::BTreeMap::len)
                .sum::<usize>(),
            FILES
        );
        assert_eq!(read_count.get(), FILES);
        fs::create_dir_all(root.join(".agents")).unwrap();
        fs::write(root.join(".agents/AGENTS.md"), "fixture").unwrap();
        read_count.set(0);
        assert!(matches!(capture_with(root, read), Err(Error::Inventory)));
        assert_eq!(read_count.get(), FILES);
        fs::remove_file(root.join(".agents/AGENTS.md")).unwrap();
        fs::write(agents.join("one-more.md"), "fixture").unwrap();
        read_count.set(0);
        assert!(matches!(capture_with(root, read), Err(Error::Inventory)));
        assert_eq!(read_count.get(), FILES);
    }
}
