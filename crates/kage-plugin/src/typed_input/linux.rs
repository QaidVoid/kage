use std::fs::{File, Metadata};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use nix::fcntl::{OFlag, OpenHow, ResolveFlag, open, openat, openat2};
use nix::sys::stat::Mode;
use nix::sys::statfs::{PROC_SUPER_MAGIC, fstatfs};

type Failure = &'static str;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Stamp {
    pub(super) fn identity(self) -> (u64, u64) {
        (self.dev, self.ino)
    }

    fn of(file: &File) -> Result<Self, Failure> {
        Self::from_metadata(&file.metadata().map_err(|_| "source-stat")?)
    }

    pub(super) fn from_metadata(meta: &Metadata) -> Result<Self, Failure> {
        if !meta.is_file() {
            return Err("not-regular");
        }
        if meta.nlink() != 1 {
            return Err("source-alias");
        }
        Ok(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
        })
    }
}

/// Open paths relative to a pinned directory rather than measuring a pathname
/// and opening it again. The root is selected by the trusted native caller.
pub(super) struct Reader {
    pub(super) root: File,
    proc_fds: File,
}

impl Reader {
    pub(super) fn new(root: &Path) -> Result<Self, Failure> {
        let relative = root.strip_prefix("/").map_err(|_| "invalid-root")?;
        if relative.as_os_str().is_empty() {
            return Err("invalid-root");
        }
        let dirs = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        let slash = open("/", dirs, Mode::empty()).map_err(|_| "root-open")?;
        let how = OpenHow::new()
            .flags(dirs)
            .resolve(ResolveFlag::RESOLVE_BENEATH | ResolveFlag::RESOLVE_NO_SYMLINKS);
        let root = openat2(&slash, relative, how).map_err(open_error)?.into();
        let proc_fds: File = open("/proc/self/fd", dirs, Mode::empty())
            .map_err(|_| "unsupported-procfs")?
            .into();
        if fstatfs(&proc_fds)
            .map_err(|_| "unsupported-procfs")?
            .filesystem_type()
            != PROC_SUPER_MAGIC
        {
            return Err("unsupported-procfs");
        }
        Ok(Self { root, proc_fds })
    }

    pub(super) fn identity(&self) -> Result<(u64, u64), Failure> {
        let root = self.root.metadata().map_err(|_| "root-stat")?;
        Ok((root.dev(), root.ino()))
    }

    pub(super) fn read(&self, relative: &Path, limit: usize) -> Result<(String, Stamp), Failure> {
        self.read_after_pin(relative, limit, || {})
    }

    pub(super) fn open(&self, relative: &Path, flags: OFlag) -> Result<File, Failure> {
        let how = OpenHow::new().flags(flags | OFlag::O_CLOEXEC).resolve(
            ResolveFlag::RESOLVE_BENEATH
                | ResolveFlag::RESOLVE_NO_SYMLINKS
                | ResolveFlag::RESOLVE_NO_XDEV,
        );
        openat2(&self.root, relative, how)
            .map_err(open_error)
            .map(Into::into)
    }

    pub(super) fn reopen(&self, pin: &File, flags: OFlag) -> Result<File, Failure> {
        openat(
            &self.proc_fds,
            pin.as_raw_fd().to_string().as_str(),
            flags | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY,
            Mode::empty(),
        )
        .map_err(|_| "source-open")
        .map(Into::into)
    }

    pub(super) fn read_after_pin(
        &self,
        relative: &Path,
        limit: usize,
        after_pin: impl FnOnce(),
    ) -> Result<(String, Stamp), Failure> {
        let pin = self.open(relative, OFlag::O_PATH)?;
        let stamp = Stamp::of(&pin)?;
        if stamp.len > limit as u64 {
            return Err("byte-limit");
        }
        after_pin();

        let readable = self.reopen(&pin, OFlag::O_RDONLY)?;

        if Stamp::of(&readable)? != stamp {
            return Err("source-changed");
        }
        let body = read_bounded(&readable, limit)?;
        if Stamp::of(&readable)? != stamp || stamp.len != body.len() as u64 {
            return Err("source-changed");
        }
        let text = String::from_utf8(body).map_err(|_| "source-utf8")?;
        Ok((text, stamp))
    }
}

fn open_error(error: nix::errno::Errno) -> Failure {
    use nix::errno::Errno as E;
    match error {
        E::ENOSYS => "unsupported-open",
        E::ENOENT => "source-missing",
        E::ELOOP | E::EXDEV => "source-outside-root",
        E::EAGAIN => "source-changed",
        _ => "source-open",
    }
}

pub(super) fn read_bounded(input: impl Read, limit: usize) -> Result<Vec<u8>, Failure> {
    let mut body = Vec::new();
    input
        .take((limit + 1) as u64)
        .read_to_end(&mut body)
        .map_err(|_| "source-read")?;
    if body.len() > limit {
        return Err("byte-limit");
    }
    Ok(body)
}
