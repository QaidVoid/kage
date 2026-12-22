use std::fs::{File, Permissions};
use std::io::Write as _;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use nix::errno::Errno;
use nix::fcntl::{OFlag, openat, renameat};
use nix::sys::stat::Mode;
use nix::unistd::{UnlinkatFlags, geteuid, unlinkat};
use rustix::fs::{RenameFlags, renameat_with};
use rustix::io::Errno as RenameError;

use crate::typed_input::linux::{Reader, Stamp};
use crate::typed_input::syntax::FILE_BYTES;

use super::WriteError;

const ENTRY: &str = "kage.managed.stav";
const LOCK: &str = "kage.managed.stav.lock";

pub(super) struct Directory(Reader);

impl Directory {
    pub(super) fn open(path: &Path) -> Result<Self, WriteError> {
        let reader = Reader::new(path).map_err(|_| WriteError::Private)?;
        let info = reader.root.metadata().map_err(|_| WriteError::Storage)?;
        let mode = info.mode();
        if info.uid() != geteuid().as_raw() || mode & 0o700 != 0o700 || mode & 0o022 != 0 {
            return Err(WriteError::Private);
        }
        Ok(Self(reader))
    }

    pub(super) fn identity(&self) -> Result<(u64, u64), WriteError> {
        self.0.identity().map_err(|_| WriteError::Storage)
    }

    pub(super) fn verify(&self, path: &Path) -> Result<(), WriteError> {
        if Self::open(path)?.identity()? != self.identity()? {
            return Err(WriteError::Changed);
        }
        Ok(())
    }

    pub(super) fn authored(&self) -> Result<bool, WriteError> {
        Ok(self.pin("kage.config.stav")?.is_some())
    }

    pub(super) fn current(&self) -> Result<Option<PrivateFile>, WriteError> {
        self.private(ENTRY)
    }

    pub(super) fn lock(&self) -> Result<File, WriteError> {
        if self.private(LOCK)?.is_none() {
            match self.create(Path::new(LOCK), 0o600) {
                Ok(file) => file
                    .set_permissions(Permissions::from_mode(0o600))
                    .map_err(|_| WriteError::Storage)?,
                Err(Errno::EEXIST) => {}
                Err(_) => return Err(WriteError::Storage),
            }
        }
        let pin = self.pin(LOCK)?.ok_or(WriteError::Changed)?;
        let expected = PrivateFile::of(&pin)?;
        let file = self
            .0
            .reopen(&pin, OFlag::O_RDWR)
            .map_err(|_| WriteError::Storage)?;
        if PrivateFile::of(&file)? != expected {
            return Err(WriteError::Changed);
        }
        file.lock().map_err(|_| WriteError::Storage)?;
        self.verify_lock(&file)?;
        Ok(file)
    }

    pub(super) fn verify_lock(&self, file: &File) -> Result<(), WriteError> {
        if self.private(LOCK)? != Some(PrivateFile::of(file)?) {
            return Err(WriteError::Changed);
        }
        Ok(())
    }

    pub(super) fn stage(
        &self,
        text: &str,
        old: Option<PrivateFile>,
    ) -> Result<Pending<'_>, WriteError> {
        let mut suffix = [0; 16];
        getrandom::fill(&mut suffix).map_err(|_| WriteError::Storage)?;
        let path = PathBuf::from(format!(".{ENTRY}.{}.tmp", hex::encode(suffix)));
        let mode = old.map_or(0o600, |file| file.mode);
        let file = self.create(&path, mode).map_err(|_| WriteError::Storage)?;
        let mut pending = Pending {
            dir: self,
            path,
            file,
            sealed: None,
        };
        pending
            .file
            .set_permissions(Permissions::from_mode(mode))
            .and_then(|()| pending.file.write_all(text.as_bytes()))
            .and_then(|()| pending.file.sync_all())
            .map_err(|_| WriteError::Storage)?;
        pending.sealed = Some(PrivateFile::of(&pending.file)?);
        Ok(pending)
    }

    fn private(&self, name: impl AsRef<Path>) -> Result<Option<PrivateFile>, WriteError> {
        self.pin(name)?.as_ref().map(PrivateFile::of).transpose()
    }

    fn pin(&self, name: impl AsRef<Path>) -> Result<Option<File>, WriteError> {
        match self.0.open(name.as_ref(), OFlag::O_PATH) {
            Ok(file) => Ok(Some(file)),
            Err("source-missing") => Ok(None),
            Err(_) => Err(WriteError::Private),
        }
    }

    fn create(&self, name: &Path, mode: u32) -> Result<File, Errno> {
        openat(
            &self.0.root,
            name,
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(mode),
        )
        .map(Into::into)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct PrivateFile {
    stamp: Stamp,
    mode: u32,
}

impl PrivateFile {
    fn of(file: &File) -> Result<Self, WriteError> {
        let info = file.metadata().map_err(|_| WriteError::Storage)?;
        let mode = info.mode() & 0o7777;
        if info.uid() != geteuid().as_raw() || mode & !0o600 != 0 || mode & 0o400 == 0 {
            return Err(WriteError::Private);
        }
        let stamp = Stamp::from_metadata(&info).map_err(|_| WriteError::Private)?;
        Ok(Self { stamp, mode })
    }
}

pub(super) struct Pending<'a> {
    dir: &'a Directory,
    path: PathBuf,
    file: File,
    sealed: Option<PrivateFile>,
}

impl Pending<'_> {
    pub(super) fn name(&self) -> &Path {
        &self.path
    }

    pub(super) fn replace(
        self,
        current: Option<PrivateFile>,
        text: &str,
        before_rename: impl FnOnce(),
    ) -> Result<(), WriteError> {
        let sealed = self.sealed.ok_or(WriteError::Storage)?;
        let (verified, stamp) = self
            .dir
            .0
            .read(&self.path, FILE_BYTES)
            .map_err(|_| WriteError::Changed)?;
        if stamp != sealed.stamp
            || verified != text
            || self.dir.current()? != current
            || self.dir.private(&self.path)? != Some(sealed)
        {
            return Err(WriteError::Changed);
        }
        let root = &self.dir.0.root;
        before_rename();
        if current.is_some() {
            renameat(root, &self.path, root, ENTRY).map_err(|_| WriteError::Storage)?;
        } else {
            renameat_with(
                root,
                self.path.as_path(),
                root,
                ENTRY,
                RenameFlags::NOREPLACE,
            )
            .map_err(|error| match error {
                RenameError::EXIST => WriteError::Changed,
                RenameError::INVAL | RenameError::NOSYS | RenameError::NOTSUP => {
                    WriteError::Unsupported
                }
                _ => WriteError::Storage,
            })?;
        }
        if let Ok(dir) = self
            .dir
            .0
            .open(Path::new("."), OFlag::O_RDONLY | OFlag::O_DIRECTORY)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if let Ok(Some(found)) = self.dir.private(&self.path)
            && let Ok(held) = PrivateFile::of(&self.file)
            && found.stamp.identity() == held.stamp.identity()
        {
            let _ = unlinkat(&self.dir.0.root, &self.path, UnlinkatFlags::NoRemoveDir);
        }
    }
}
