//! Append-only session writer.
//!
//! [`SessionWriter::create`] starts a new file by writing the header line.
//! [`SessionWriter::open`] reopens an existing file for further appends.
//! Each [`SessionWriter::append`] writes one JSON line and `fsync`s the file
//! before returning, so a successful return implies the entry has reached
//! disk.
//!
//! One writer at a time holds a session file. On Unix it takes an exclusive
//! advisory `flock` on the file itself, so every path to the file shares
//! the lock, and checks the path still names that file. On Windows it opens
//! the file sharing only reads: a second writer, a rename or a delete is
//! refused by the system, while readers still open it. Both belong to the
//! open file. Legacy paths also hold the `.jsonl.lock` sidecar used by
//! older builds for the entire operation. Sidecars are never unlinked, so
//! waiting processes cannot acquire different lock files for one path.
//! Other platforms fail closed.
//!
//! Entries written by this writer end with `\n`. On reopening, a valid
//! unterminated final entry is preserved and terminated, while an invalid
//! trailing fragment is truncated only when incomplete. Corrupt or incompatible
//! tails and an invalid header are refused.
//!
//! A failed write or flush may leave part of a line on disk, so the writer
//! refuses every later append until the file is reopened. Appending an entry
//! that needs a newer format first raises the header's version in place,
//! overwriting only its digits.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kage_core::Content;

use crate::blobs::BlobStore;
use crate::entry::{FORMAT_VERSION, Header, MessageEntry, SessionEntry};
use crate::error::SessionError;
use crate::reader::{Line, classify_line};

/// Writes one [`SessionEntry`] per line, fsyncing on every append.
#[derive(Debug)]
pub struct SessionWriter {
    path: PathBuf,
    inner: BufWriter<File>,
    /// Version recorded in the header, raised before appending an entry
    /// that needs a newer format.
    version: u32,
    /// Whether a write or flush failed after it may have left a partial
    /// line, which makes every later append unsafe.
    poisoned: bool,
    /// Held for the writer's lifetime; released when the writer drops.
    #[cfg(any(unix, windows))]
    #[expect(
        dead_code,
        reason = "held only so the lock lives as long as the writer"
    )]
    lock: Claim,
}

impl SessionWriter {
    /// Create a new session file at `path` and write the header line.
    ///
    /// Fails if the file already exists; callers that want to append to an
    /// existing session should use [`Self::open`]. For an external backend,
    /// canonicalizes the working directory before creating any destination
    /// paths. The directory must exist and be accessible. Versions outside
    /// the supported range are rejected before creating destination paths.
    /// Supported headers are written with the current format version because
    /// appended entries may use the current format. This also prevents older
    /// readers from treating external sessions as native sessions.
    pub fn create(path: impl Into<PathBuf>, mut header: Header) -> Result<Self, SessionError> {
        let path = path.into();
        if header.version == 0 || header.version > FORMAT_VERSION {
            return Err(SessionError::UnsupportedVersion {
                path,
                found: header.version,
                supported: FORMAT_VERSION,
            });
        }
        header.version = FORMAT_VERSION;
        if header.backend.is_some() {
            header.cwd = std::fs::canonicalize(&header.cwd).map_err(|source| SessionError::Io {
                path: header.cwd.clone(),
                source,
            })?;
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|err| SessionError::Io {
                path: parent.to_path_buf(),
                source: err,
            })?;
        }
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Session logs carry full conversations; keep them owner-only.
            opts.mode(0o600);
        }
        let (file, lock) = claim(&mut opts, &path, Use::Create)?;
        let mut writer = Self {
            path,
            inner: BufWriter::new(file),
            version: FORMAT_VERSION,
            poisoned: false,
            #[cfg(any(unix, windows))]
            lock,
        };
        writer.append(&SessionEntry::Header(header))?;
        // Entries are fsynced per append, but the file's own directory
        // entry needs a dir fsync or a power cut can take the whole
        // newly created session with it.
        #[cfg(unix)]
        kage_core::fsutil::sync_parent_entry(&writer.path);
        Ok(writer)
    }

    /// Reopen an existing session file for further appends.
    ///
    /// Writes seek to the end while the exclusive lock is held. A valid
    /// unterminated final entry is terminated first, while a torn trailing
    /// line is truncated away. The advisory lock is taken before repair so
    /// a second appender never truncates a concurrent writer's in-flight entry.
    /// An empty file or a file whose first line is not a parseable header is
    /// refused rather than repaired into a headerless file.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, SessionError> {
        let path = path.into();
        let (file, lock) = open_locked(&path, true, Use::Write)?;
        let header = check_version(&file, &path)?;
        let mut writer = Self {
            path,
            inner: BufWriter::new(file),
            version: header.version,
            poisoned: false,
            #[cfg(any(unix, windows))]
            lock,
        };
        repair_torn_tail(writer.inner.get_mut(), &writer.path)?;
        Ok(writer)
    }

    /// Open and replay a native session under one exclusive lock.
    ///
    /// Returns `None` for an external session without modifying its file.
    /// The returned writer appends to the same open file that was replayed.
    pub fn open_native_replay(
        path: impl Into<PathBuf>,
    ) -> Result<Option<(Self, crate::resume::ReplayResult)>, SessionError> {
        Self::open_native_with(path.into(), |path, file| {
            let mut reader = crate::reader::SessionReader::from_file(path.to_path_buf(), file)?;
            let tree = crate::tree::SessionTree::read_reader(path, &mut reader)?;
            crate::resume::replay_tree(path, tree)
        })
    }

    /// [`Self::open_native_replay`] that leaves the timeline in the file.
    pub fn open_native_outline(
        path: impl Into<PathBuf>,
    ) -> Result<Option<(Self, crate::Outline)>, SessionError> {
        Self::open_native_with(path.into(), crate::Outline::of_file)
    }

    /// Opens the native session at `path` for appends, with what `read`
    /// makes of it under the same lock.
    fn open_native_with<T>(
        path: PathBuf,
        read: impl FnOnce(&Path, File) -> Result<T, SessionError>,
    ) -> Result<Option<(Self, T)>, SessionError> {
        let (mut file, lock) = open_locked(&path, true, Use::Write)?;
        let header = check_version(&file, &path)?;
        if header.backend.is_some() {
            return Ok(None);
        }
        file.rewind().map_err(|source| SessionError::Io {
            path: path.clone(),
            source,
        })?;
        let replay = read(
            &path,
            file.try_clone().map_err(|source| SessionError::Io {
                path: path.clone(),
                source,
            })?,
        )?;
        repair_torn_tail(&mut file, &path)?;
        Ok(Some((
            Self {
                path,
                inner: BufWriter::new(file),
                version: header.version,
                poisoned: false,
                #[cfg(any(unix, windows))]
                lock,
            },
            replay,
        )))
    }

    /// Append one entry: serialize, write `<json>\n`, flush, fsync. A
    /// message's large media go to the blob store first and the line
    /// names them (see [`crate::blobs`]).
    pub fn append(&mut self, entry: &SessionEntry) -> Result<(), SessionError> {
        self.append_many(std::slice::from_ref(entry))
    }

    /// Append entries in order with one flush and fsync for the batch.
    ///
    /// Large message media are externalized as with [`Self::append`]. An
    /// entry whose line would exceed [`crate::MAX_ENTRY_BYTES`] is recorded
    /// with its longest strings cut to fit, each ending in a note of how
    /// much was dropped, so readers can still load the session. The
    /// writer retains its exclusive lock throughout. A failed append can
    /// leave a partial batch; annotations must precede their usage targets
    /// so an interrupted batch cannot create a standalone charge.
    pub fn append_many(&mut self, entries: &[SessionEntry]) -> Result<(), SessionError> {
        if entries.is_empty() {
            return Ok(());
        }
        self.check_usable()?;
        let needed = entries
            .iter()
            .map(entry_version)
            .max()
            .unwrap_or(self.version);
        let mut lines = Vec::with_capacity(entries.len());
        for entry in entries {
            let stored = match entry {
                SessionEntry::Message(message) => BlobStore::beside(&self.path)
                    .externalize(&message.message)
                    .map_err(|err| self.io_err(err))?
                    .map(|moved| {
                        SessionEntry::Message(MessageEntry {
                            message: Arc::new(moved),
                            ..message.clone()
                        })
                    }),
                _ => None,
            };
            lines.push(self.encode_line(stored.as_ref().unwrap_or(entry))?);
        }
        self.upgrade_version(needed)?;
        self.inner
            .seek(SeekFrom::End(0))
            .map_err(|err| self.write_err(err))?;
        for line in lines {
            self.inner
                .write_all(&line)
                .map_err(|err| self.write_err(err))?;
            self.inner
                .write_all(b"\n")
                .map_err(|err| self.write_err(err))?;
        }
        self.inner.flush().map_err(|err| self.write_err(err))?;
        self.inner
            .get_ref()
            .sync_all()
            .map_err(|err| self.io_err(err))?;
        Ok(())
    }

    /// Append entry lines already encoded by another writer, with one
    /// flush and one fsync for all of them. A buffer that does not end
    /// in `\n` gets one appended, so the next append cannot join it.
    /// Copies a session's entries without re-encoding them one by one.
    pub fn append_lines(&mut self, lines: &[u8]) -> Result<(), SessionError> {
        self.check_usable()?;
        if lines.is_empty() {
            return Ok(());
        }
        let needed = self.lines_version(lines);
        self.upgrade_version(needed)?;
        self.inner
            .seek(SeekFrom::End(0))
            .map_err(|err| self.write_err(err))?;
        self.inner
            .write_all(lines)
            .map_err(|err| self.write_err(err))?;
        if !lines.ends_with(b"\n") {
            self.inner
                .write_all(b"\n")
                .map_err(|err| self.write_err(err))?;
        }
        self.inner.flush().map_err(|err| self.write_err(err))?;
        self.inner
            .get_ref()
            .sync_all()
            .map_err(|err| self.io_err(err))?;
        Ok(())
    }

    /// Encodes `entry` as a line that fits [`crate::MAX_ENTRY_BYTES`] with
    /// its newline, cutting its longest strings when it would not.
    fn encode_line(&self, entry: &SessionEntry) -> Result<Vec<u8>, SessionError> {
        let encode_err = |source| SessionError::Encode {
            path: self.path.clone(),
            source,
        };
        let line = serde_json::to_vec(entry).map_err(encode_err)?;
        if fits_line(&line) {
            return Ok(line);
        }
        let size = line.len();
        let mut value = serde_json::to_value(entry).map_err(encode_err)?;
        let mut excess = size + 1 - line_limit();
        loop {
            let mut freed = 0;
            while freed < excess {
                let longest = longest_string(&value);
                if longest <= CUT_NOTE_MAX {
                    return Err(SessionError::EntryTooLarge {
                        path: self.path.clone(),
                        offset: self.inner.get_ref().metadata().map_or(0, |meta| meta.len()),
                        size: u64::try_from(size).unwrap_or(u64::MAX),
                        limit: crate::MAX_ENTRY_BYTES,
                    });
                }
                freed += cut_first_string(&mut value, longest, excess - freed + CUT_NOTE_MAX)
                    .expect("a string of the longest length exists");
            }
            let line = serde_json::to_vec(&value).map_err(encode_err)?;
            if fits_line(&line) {
                return Ok(line);
            }
            excess = line.len() + 1 - line_limit();
        }
    }

    /// Path of the file this writer is appending to.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn io_err(&self, source: std::io::Error) -> SessionError {
        SessionError::Io {
            path: self.path.clone(),
            source,
        }
    }

    fn write_err(&mut self, source: std::io::Error) -> SessionError {
        self.poisoned = true;
        self.io_err(source)
    }

    fn check_usable(&self) -> Result<(), SessionError> {
        if self.poisoned {
            return Err(SessionError::Poisoned {
                path: self.path.clone(),
            });
        }
        Ok(())
    }

    fn lines_version(&self, lines: &[u8]) -> u32 {
        if self.version >= FORMAT_VERSION {
            return self.version;
        }
        lines
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .filter_map(|line| serde_json::from_slice::<SessionEntry>(line).ok())
            .map(|entry| entry_version(&entry))
            .max()
            .unwrap_or(self.version)
    }

    /// Raises the header's format version to `needed`, capped at
    /// [`FORMAT_VERSION`], by overwriting only its digits. No other byte
    /// of the file moves, so a crash cannot cost the entries after the
    /// header. Versions of different widths are refused rather than
    /// shifting the file.
    fn upgrade_version(&mut self, needed: u32) -> Result<(), SessionError> {
        if needed <= self.version {
            return Ok(());
        }
        let version = needed.min(FORMAT_VERSION);
        let path = self.path.clone();
        let io = |source: std::io::Error| SessionError::Io {
            path: path.clone(),
            source,
        };
        self.inner.flush().map_err(|err| self.write_err(err))?;
        let file = self.inner.get_mut();
        file.seek(SeekFrom::Start(0)).map_err(io)?;
        let mut first = Vec::new();
        {
            let mut reader = BufReader::new(&mut *file);
            let mut limited = (&mut reader).take(crate::MAX_ENTRY_BYTES.saturating_add(1));
            limited.read_until(b'\n', &mut first).map_err(io)?;
        }
        if u64::try_from(first.len()).unwrap_or(u64::MAX) > crate::MAX_ENTRY_BYTES {
            return Err(SessionError::EntryTooLarge {
                path,
                offset: 0,
                size: u64::try_from(first.len()).unwrap_or(u64::MAX),
                limit: crate::MAX_ENTRY_BYTES,
            });
        }
        if first.is_empty() {
            return Err(SessionError::Empty { path });
        }
        let Ok(SessionEntry::Header(header)) = serde_json::from_slice::<SessionEntry>(&first)
        else {
            return Err(SessionError::MissingHeader { path });
        };
        let digits = version_digits(&first)
            .filter(|digits| first[digits.clone()] == *header.version.to_string().as_bytes())
            .ok_or_else(|| SessionError::MissingHeader { path: path.clone() })?;
        let raised = version.to_string();
        if raised.len() != digits.len() {
            return Err(io(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!(
                    "raising the header from format {} to {version} would move every entry",
                    header.version
                ),
            )));
        }
        file.seek(SeekFrom::Start(
            u64::try_from(digits.start).unwrap_or(u64::MAX),
        ))
        .map_err(io)?;
        if let Err(source) = file.write_all(raised.as_bytes()) {
            self.poisoned = true;
            return Err(io(source));
        }
        file.sync_all().map_err(io)?;
        file.seek(SeekFrom::End(0)).map_err(io)?;
        self.version = version;
        Ok(())
    }
}

/// The bytes of the version number in a header line, after its
/// `"version":` key. A JSON string escapes its quotes, so the key cannot
/// match text inside a string value.
fn version_digits(line: &[u8]) -> Option<std::ops::Range<usize>> {
    const KEY: &[u8] = b"\"version\":";
    let mut start = line.windows(KEY.len()).position(|window| window == KEY)? + KEY.len();
    while line.get(start).is_some_and(u8::is_ascii_whitespace) {
        start += 1;
    }
    let len = line[start..]
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    (len > 0).then_some(start..start + len)
}

fn entry_version(entry: &SessionEntry) -> u32 {
    match entry {
        SessionEntry::Header(header) => header.version,
        SessionEntry::Branch(_) => 2,
        SessionEntry::Message(message)
            if message
                .message
                .content
                .iter()
                .any(|content| matches!(content, Content::Audio { .. })) =>
        {
            3
        }
        _ => 1,
    }
}

/// What a claim on a session file is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Use {
    /// Writing a file this process just created, which nobody else can
    /// be writing yet: on Unix the lock is waited for, so a brief probe
    /// by another process does not fail the creation.
    Create,
    /// Writing, or probing whether anyone writes.
    Write,
    /// Renaming or deleting the file, which on Windows must share
    /// deletion with itself. A writer shares only reads, so nothing
    /// renames or deletes a live session.
    Remove,
}

/// Opens the session file at `path` for writing as its one writer:
/// `opts` gets the share mode that claims it on Windows, and on Unix the
/// file is `flock`ed. Another writer holding it is
/// [`SessionError::Locked`].
#[cfg(any(unix, windows))]
fn claim(opts: &mut OpenOptions, path: &Path, use_: Use) -> Result<(File, Claim), SessionError> {
    let io = |source: std::io::Error| SessionError::Io {
        path: path.to_path_buf(),
        source,
    };
    let legacy = claim_legacy(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 0x1;
        const FILE_SHARE_DELETE: u32 = 0x4;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        opts.share_mode(if use_ == Use::Remove {
            FILE_SHARE_READ | FILE_SHARE_DELETE
        } else {
            FILE_SHARE_READ
        });
        let file = opts.open(path).map_err(|source| {
            if source.raw_os_error() == Some(ERROR_SHARING_VIOLATION) {
                SessionError::Locked {
                    path: path.to_path_buf(),
                }
            } else {
                io(source)
            }
        })?;
        Ok((file, legacy))
    }
    #[cfg(unix)]
    {
        use nix::fcntl::{Flock, FlockArg};
        use std::os::unix::fs::MetadataExt;
        let file = opts.open(path).map_err(io)?;
        let arg = if use_ == Use::Create {
            FlockArg::LockExclusive
        } else {
            FlockArg::LockExclusiveNonblock
        };
        let lock = Flock::lock(file.try_clone().map_err(io)?, arg).map_err(|(_, err)| {
            if err == nix::errno::Errno::EWOULDBLOCK {
                SessionError::Locked {
                    path: path.to_path_buf(),
                }
            } else {
                io(std::io::Error::from_raw_os_error(err as i32))
            }
        })?;
        // The lock is on the file the path named when it was opened. A
        // delete or move in between leaves this process holding a file
        // the path no longer names, which nothing must be written to.
        let held = file.metadata().map_err(io)?;
        let named = std::fs::metadata(path).ok();
        if held.nlink() == 0
            || named.is_none_or(|named| (named.dev(), named.ino()) != (held.dev(), held.ino()))
        {
            return Err(SessionError::Locked {
                path: path.to_path_buf(),
            });
        }
        Ok((file, (lock, legacy)))
    }
}

/// Opens the existing session file at `path` under its one writer's
/// lock, for `use_`. The file is opened for writing even when `writable`
/// is false, since on Windows the write access is what claims it.
#[cfg(any(unix, windows))]
fn open_locked(path: &Path, writable: bool, use_: Use) -> Result<(File, Claim), SessionError> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(writable || cfg!(windows));
    claim(&mut opts, path, use_)
}

/// Claims the sidecar used by older builds for sessions outside project directories.
#[cfg(any(unix, windows))]
fn claim_legacy(path: &Path) -> Result<Option<LegacyClaim>, SessionError> {
    if crate::layout::is_project_dir(&crate::layout::project_of(path)) {
        return Ok(None);
    }
    let mut sidecar = path.as_os_str().to_os_string();
    sidecar.push(".lock");
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(sidecar).map_err(|source| SessionError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    file.try_lock().map_err(|err| match err {
        std::fs::TryLockError::WouldBlock => SessionError::Locked {
            path: path.to_path_buf(),
        },
        std::fs::TryLockError::Error(source) => SessionError::Io {
            path: path.to_path_buf(),
            source,
        },
    })?;
    Ok(Some(LegacyClaim(file)))
}

/// Explicit unlocking prevents a concurrently forked child from prolonging a claim.
#[cfg(any(unix, windows))]
#[derive(Debug)]
struct LegacyClaim(File);

#[cfg(any(unix, windows))]
impl Drop for LegacyClaim {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// What a writer holds while it writes: the `flock` on Unix; on Windows
/// the share mode of the file handle itself.
#[cfg(unix)]
type Claim = (nix::fcntl::Flock<File>, Option<LegacyClaim>);
#[cfg(windows)]
type Claim = Option<LegacyClaim>;

#[cfg(not(any(unix, windows)))]
fn claim(_opts: &mut OpenOptions, path: &Path, _use: Use) -> Result<(File, ()), SessionError> {
    Err(SessionError::Io {
        path: path.to_path_buf(),
        source: std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "session locking is unsupported",
        ),
    })
}
#[cfg(not(any(unix, windows)))]
fn open_locked(path: &Path, _writable: bool, use_: Use) -> Result<(File, ()), SessionError> {
    claim(&mut OpenOptions::new(), path, use_)
}

/// Refuse to append to a file that is not a session this build can
/// extend. An empty file has no header to append behind; a first line
/// that does not parse as a header can only be a torn or foreign
/// line, and appending behind it would orphan everything this writer
/// adds. A parseable header must declare a format version this build
/// interprets: any version whose entries it all knows, so a version 1
/// file stays appendable.
fn check_version(file: &File, path: &Path) -> Result<Header, SessionError> {
    let mut reader = std::io::BufReader::new(file);
    let mut line = String::new();
    let read = {
        let mut limited = (&mut reader).take(crate::MAX_ENTRY_BYTES.saturating_add(1));
        limited
            .read_line(&mut line)
            .map_err(|err| SessionError::Io {
                path: path.to_path_buf(),
                source: err,
            })?
    };
    if u64::try_from(line.len()).unwrap_or(u64::MAX) > crate::MAX_ENTRY_BYTES {
        return Err(SessionError::EntryTooLarge {
            path: path.to_path_buf(),
            offset: 0,
            size: u64::try_from(line.len()).unwrap_or(u64::MAX),
            limit: crate::MAX_ENTRY_BYTES,
        });
    }
    if read == 0 {
        return Err(SessionError::Empty {
            path: path.to_path_buf(),
        });
    }
    match serde_json::from_str::<SessionEntry>(&line) {
        Ok(SessionEntry::Header(header)) => {
            if header.version == 0 || header.version > FORMAT_VERSION {
                return Err(SessionError::UnsupportedVersion {
                    path: path.to_path_buf(),
                    found: header.version,
                    supported: FORMAT_VERSION,
                });
            }
            Ok(header)
        }
        _ => Err(SessionError::MissingHeader {
            path: path.to_path_buf(),
        }),
    }
}

/// Bytes read at a time while looking back for the start of the last line.
const TAIL_BYTES: u64 = 64 * 1024;

/// The last line of `file`, with its newline when it has one, and where it
/// starts. It is read back from the end, so the length of the session does
/// not matter. The search stops once the line is longer than any entry.
fn last_line(file: &mut File) -> std::io::Result<(u64, Vec<u8>)> {
    let mut start = file.metadata()?.len();
    let mut line = Vec::new();
    while start > 0 && u64::try_from(line.len()).unwrap_or(u64::MAX) <= crate::MAX_ENTRY_BYTES {
        let take = TAIL_BYTES.min(start);
        start -= take;
        let mut chunk = Vec::new();
        file.seek(SeekFrom::Start(start))?;
        (&mut *file).take(take).read_to_end(&mut chunk)?;
        let before_end = chunk.len() - usize::from(line.is_empty());
        let newline = chunk[..before_end].iter().rposition(|&byte| byte == b'\n');
        if let Some(at) = newline {
            chunk.drain(..=at);
            start += u64::try_from(at + 1).unwrap_or(u64::MAX);
        }
        chunk.append(&mut line);
        line = chunk;
        if newline.is_some() {
            break;
        }
    }
    Ok((start, line))
}

/// Terminate a valid final line or remove an incomplete trailing fragment.
fn repair_torn_tail(file: &mut File, path: &Path) -> Result<(), SessionError> {
    let io = |err: std::io::Error| SessionError::Io {
        path: path.to_path_buf(),
        source: err,
    };
    let (offset, line) = last_line(file).map_err(io)?;
    let size = u64::try_from(line.len()).unwrap_or(u64::MAX);
    if size > crate::MAX_ENTRY_BYTES {
        return Err(SessionError::EntryTooLarge {
            path: path.to_path_buf(),
            offset,
            size,
            limit: crate::MAX_ENTRY_BYTES,
        });
    }
    if line.is_empty() || line.ends_with(b"\n") {
        return Ok(());
    }
    match classify_line(&line, false) {
        Line::Entry(_) | Line::Blank => {
            file.seek(SeekFrom::End(0)).map_err(io)?;
            file.write_all(b"\n").map_err(io)?;
            return file.sync_all().map_err(io);
        }
        Line::Torn => {}
        Line::Decode(source) => {
            return Err(SessionError::DecodeAt {
                path: path.to_path_buf(),
                offset,
                source,
            });
        }
        Line::InvalidUtf8(source) => {
            return Err(io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                source,
            )));
        }
    }
    if offset == 0 {
        return Err(SessionError::TornHeader {
            path: path.to_path_buf(),
        });
    }
    file.set_len(offset).map_err(io)?;
    file.sync_all().map_err(io)
}

/// Move a session file to `dst` while holding its writer's lock, so no
/// writer appends to it mid-move or opens it at `dst` before it lands. A
/// session
/// another process holds fails with [`SessionError::Locked`], and an
/// existing distinct `dst` is never replaced. If an interrupted hard-link
/// move left both names for one file, the source name is removed under the
/// same locks. Filesystems without a safe rename or hard links fail closed.
/// Empty directories made for `dst` are removed when the move fails.
pub fn move_locked(path: &Path, dst: &Path) -> Result<(), SessionError> {
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| SessionError::Io { path, source }
    };
    // The writer's lock is on the file, so it moves with it: a writer at
    // either path is refused until the move is done.
    let (_file, _lock) = open_locked(path, false, Use::Remove)?;
    if path == dst {
        return Ok(());
    }
    if same_file(path, dst) {
        #[cfg(any(unix, windows))]
        let _destination_lock = claim_legacy(dst)?;
        return std::fs::remove_file(path).map_err(io(path));
    }
    // The directories this move makes, deepest first, to remove again if
    // it fails.
    let made: Vec<&Path> = dst
        .ancestors()
        .skip(1)
        .take_while(|dir| !dir.as_os_str().is_empty() && !dir.exists())
        .collect();
    if let Some(dir) = dst.parent() {
        std::fs::create_dir_all(dir).map_err(io(dir))?;
    }
    #[cfg(any(unix, windows))]
    let _destination_lock = claim_legacy(dst)?;
    if let Err(source) = place(path, dst) {
        for dir in made {
            let _ = std::fs::remove_dir(dir);
        }
        return Err(io(path)(source));
    }
    Ok(())
}

/// Whether both paths name the same file, including an interrupted hard-link move.
pub(crate) fn same_file(path: &Path, dst: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
        && std::fs::symlink_metadata(dst).is_ok_and(|metadata| metadata.is_file())
        && same_file::is_same_file(path, dst).unwrap_or(false)
}

/// Moves without replacing a destination. A hard-link fallback may leave
/// both names after interruption; the next locked move recovers that state.
fn place(path: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        use nix::fcntl::{AT_FDCWD, RenameFlags, renameat2};
        match renameat2(AT_FDCWD, path, AT_FDCWD, dst, RenameFlags::RENAME_NOREPLACE) {
            Ok(()) => return Ok(()),
            Err(
                nix::errno::Errno::ENOSYS
                | nix::errno::Errno::EINVAL
                | nix::errno::Errno::EOPNOTSUPP,
            ) => {}
            Err(err) => return Err(std::io::Error::from_raw_os_error(err as i32)),
        }
    }
    #[cfg(any(unix, windows))]
    {
        std::fs::hard_link(path, dst)?;
        std::fs::remove_file(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, dst);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "safe session moves are unsupported",
        ))
    }
}

/// [`delete_locked`], then the session's own directory, which holds its
/// agents (`<id>/agents/`) and its whole tool outputs (`<id>/output/`). The
/// `agents` directory of a deleted agent, and the session directory above
/// it, go when the agent was the last one there. Every agent is attempted,
/// and the first one that cannot be removed is returned.
pub fn delete_with_agents(path: &Path) -> Result<(), SessionError> {
    if path
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == crate::layout::AGENTS_DIR)
    {
        delete_locked(path)?;
        delete_outputs(path);
        if let Some(agents) = path.parent()
            && std::fs::remove_dir(agents).is_ok()
            && let Some(home) = agents.parent()
        {
            let _ = std::fs::remove_dir(home);
        }
        return Ok(());
    }
    let home = match (path.parent(), path.file_stem()) {
        (Some(dir), Some(stem)) => dir.join(stem),
        _ => return delete_locked(path),
    };
    // Every agent is claimed before anything goes, so an agent another
    // process writes refuses the whole delete instead of leaving it half
    // done.
    let agents_dir = home.join(crate::layout::AGENTS_DIR);
    let agent_files: Vec<PathBuf> = std::fs::read_dir(&agents_dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|file| file.extension().is_some_and(|ext| ext == "jsonl"))
                .collect()
        })
        .unwrap_or_default();
    let claims = agent_files
        .iter()
        .map(|file| open_locked(file, false, Use::Remove))
        .collect::<Result<Vec<_>, _>>()?;
    delete_locked(path)?;
    delete_outputs(path);
    let mut failure = None;
    for file in &agent_files {
        match std::fs::remove_file(file) {
            Ok(()) => delete_outputs(file),
            Err(source) => {
                failure.get_or_insert_with(|| SessionError::Io {
                    path: file.clone(),
                    source,
                });
            }
        }
    }
    drop(claims);
    if std::fs::remove_dir(&agents_dir).is_ok() {
        let _ = std::fs::remove_dir(&home);
    }
    match failure {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Removes the whole tool outputs of the deleted session or agent at `path`,
/// and the directory named for it when nothing else is there.
fn delete_outputs(path: &Path) {
    let outputs = crate::layout::output_dir(path);
    let _ = std::fs::remove_dir_all(&outputs);
    if let Some(home) = outputs.parent() {
        let _ = std::fs::remove_dir(home);
    }
}

/// Delete a session while holding its writer's lock and its legacy
/// sidecar lock, if applicable. Lock sidecars remain in place.
///
/// The file is opened but not repaired. A session another writer holds is
/// not deleted.
pub fn delete_locked(path: &Path) -> Result<(), SessionError> {
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
    {
        return Err(SessionError::Io {
            path: path.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to delete a lock sidecar",
            ),
        });
    }
    let (_file, _lock) = open_locked(path, false, Use::Remove)?;
    std::fs::remove_file(path).map_err(|source| SessionError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(())
}

/// Whether a session appears to be locked by another writer.
///
/// This is only a display hint. Errors return false, and callers must use
/// [`delete_locked`] rather than relying on this probe for synchronization.
#[must_use]
pub fn is_locked(path: &Path) -> bool {
    #[cfg(any(unix, windows))]
    {
        matches!(
            open_locked(path, false, Use::Write),
            Err(SessionError::Locked { .. })
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        false
    }
}

/// [`crate::MAX_ENTRY_BYTES`] as a length.
fn line_limit() -> usize {
    usize::try_from(crate::MAX_ENTRY_BYTES).unwrap_or(usize::MAX)
}

/// The most bytes [`cut_note`] adds to a string, as JSON.
const CUT_NOTE_MAX: usize = 64;

/// Whether `line` fits [`crate::MAX_ENTRY_BYTES`] once its newline is added.
fn fits_line(line: &[u8]) -> bool {
    line.len() < line_limit()
}

/// The note that ends a string cut by `dropped` bytes.
fn cut_note(dropped: usize) -> String {
    format!(" [kage: {dropped} bytes cut to fit the session file]")
}

/// Byte length of the longest string in `value`.
fn longest_string(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::String(text) => text.len(),
        serde_json::Value::Array(items) => items.iter().map(longest_string).max().unwrap_or(0),
        serde_json::Value::Object(map) => map.values().map(longest_string).max().unwrap_or(0),
        _ => 0,
    }
}

/// Cuts at least `drop` bytes off the first string of `len` bytes in
/// `value`, at a character boundary, and ends it with [`cut_note`].
/// Returns how many bytes shorter the string became, or `None` when no
/// string has that length.
fn cut_first_string(value: &mut serde_json::Value, len: usize, drop: usize) -> Option<usize> {
    match value {
        serde_json::Value::String(text) if text.len() == len => {
            let mut keep = len.saturating_sub(drop);
            while !text.is_char_boundary(keep) {
                keep -= 1;
            }
            text.truncate(keep);
            text.push_str(&cut_note(len - keep));
            Some(len - text.len())
        }
        serde_json::Value::Array(items) => items
            .iter_mut()
            .find_map(|item| cut_first_string(item, len, drop)),
        serde_json::Value::Object(map) => map
            .values_mut()
            .find_map(|item| cut_first_string(item, len, drop)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use chrono::Utc;
    use kage_core::{Content, Message, Role};
    use tempfile::tempdir;

    use super::*;
    use crate::entry::{
        EntryId, FORMAT_VERSION, Header, Label, MessageEntry, SessionEntry, SessionId,
    };

    fn fresh_header() -> Header {
        Header {
            version: FORMAT_VERSION,
            session: SessionId::new(),
            id: EntryId::new(),
            ts: Utc::now(),
            cwd: PathBuf::from("/tmp"),
            model: "anthropic:claude".into(),
            system_prompt: "sys".into(),
            parent_session: None,
            backend: None,
            parent_entry: None,
        }
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn interrupted_move_recovers_the_same_inode() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        drop(SessionWriter::create(&path, fresh_header()).unwrap());
        let dst = dir.path().join("project-0123456789/s.jsonl");
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        std::fs::hard_link(&path, &dst).unwrap();
        let before = std::fs::read(&dst).unwrap();
        move_locked(&path, &dst).unwrap();
        assert!(!path.exists());
        assert_eq!(std::fs::read(&dst).unwrap(), before);
    }

    #[test]
    fn legacy_process_lock_helper() {
        let Some(path) = std::env::var_os("KAGE_TEST_LEGACY_LOCK") else {
            return;
        };
        let path = PathBuf::from(path);
        let probe = std::env::var_os("KAGE_TEST_LEGACY_PROBE").is_some();
        let _transcript = (!probe).then(|| OpenOptions::new().append(true).open(&path).unwrap());
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(".lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(sidecar)
            .unwrap();
        if probe {
            assert!(matches!(
                lock.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
            return;
        }
        lock.try_lock().unwrap();
        std::fs::write(path.with_extension("ready"), b"").unwrap();
        let mut release = String::new();
        std::io::stdin().read_line(&mut release).unwrap();
    }

    #[test]
    fn legacy_writer_holds_its_sidecar_until_drop() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let header = Header {
            version: 3,
            ..fresh_header()
        };
        std::fs::write(
            &path,
            format!(
                "{}\n",
                serde_json::to_string(&SessionEntry::Header(header)).unwrap()
            ),
        )
        .unwrap();
        let writer = SessionWriter::open(&path).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "writer::tests::legacy_process_lock_helper"])
            .env("KAGE_TEST_LEGACY_LOCK", &path)
            .env("KAGE_TEST_LEGACY_PROBE", "1")
            .status()
            .unwrap();
        assert!(status.success());
        drop(writer);
        let sidecar = OpenOptions::new()
            .write(true)
            .open(dir.path().join("s.jsonl.lock"))
            .unwrap();
        sidecar.try_lock().unwrap();
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn interrupted_move_waits_for_a_writer_at_the_destination() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("s.jsonl");
        drop(SessionWriter::create(&source, fresh_header()).unwrap());
        let dst = dir.path().join("project-0123456789/s.jsonl");
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        std::fs::hard_link(&source, &dst).unwrap();
        let writer = SessionWriter::open(&dst).unwrap();
        assert!(matches!(
            move_locked(&source, &dst),
            Err(SessionError::Locked { .. })
        ));
        assert!(source.exists() && dst.exists());
        drop(writer);
        move_locked(&source, &dst).unwrap();
        assert!(!source.exists());
        assert!(dst.exists());
    }

    #[test]
    #[cfg(unix)]
    fn a_symlink_destination_is_not_interrupted_move_recovery() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("s.jsonl");
        drop(SessionWriter::create(&source, fresh_header()).unwrap());
        let dst = dir.path().join("alias.jsonl");
        std::os::unix::fs::symlink(&source, &dst).unwrap();
        assert!(
            matches!(move_locked(&source, &dst), Err(SessionError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::AlreadyExists)
        );
        assert!(source.exists() && dst.exists());
    }

    #[test]
    fn legacy_process_lock_blocks_writes_moves_and_deletes() {
        use std::process::{Command, Stdio};
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let header = Header {
            version: 3,
            ..fresh_header()
        };
        std::fs::write(
            &path,
            format!(
                "{}\n",
                serde_json::to_string(&SessionEntry::Header(header)).unwrap()
            ),
        )
        .unwrap();
        let before = std::fs::read(&path).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "writer::tests::legacy_process_lock_helper"])
            .env("KAGE_TEST_LEGACY_LOCK", &path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let ready = path.with_extension("ready");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !ready.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let observed = ready.exists();
        let write = SessionWriter::open(&path);
        let replay = SessionWriter::open_native_replay(&path);
        let moved = move_locked(&path, &dir.path().join("project-0123456789/s.jsonl"));
        let deleted = delete_locked(&path);
        writeln!(child.stdin.take().unwrap()).unwrap();
        assert!(child.wait().unwrap().success());
        assert!(observed, "legacy process acquired its sidecar");
        assert!(matches!(write, Err(SessionError::Locked { .. })));
        assert!(matches!(replay, Err(SessionError::Locked { .. })));
        assert!(matches!(moved, Err(SessionError::Locked { .. })));
        assert!(matches!(deleted, Err(SessionError::Locked { .. })));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn locked_delete_refuses_active_writer_and_preserves_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let writer = SessionWriter::create(&path, fresh_header()).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(matches!(
            delete_locked(&path),
            Err(SessionError::Locked { .. })
        ));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        drop(writer);
        delete_locked(&path).unwrap();
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn locked_delete_accepts_a_read_only_session() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        std::fs::write(&path, b"not a session").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        delete_locked(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn locked_delete_does_not_open_or_repair_session() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        std::fs::write(&path, b"not a session").unwrap();
        delete_locked(&path).unwrap();
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn aliases_cannot_bypass_a_live_writer() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let writer = SessionWriter::create(&path, fresh_header()).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(
            dir.path().join("session.jsonl.lock").exists(),
            "legacy paths also hold the stable-compatible sidecar"
        );
        for alias in [
            dir.path().join("symlink.jsonl"),
            dir.path().join("hardlink.jsonl"),
        ] {
            if alias.file_name().unwrap() == "symlink.jsonl" {
                symlink(&path, &alias).unwrap();
            } else {
                std::fs::hard_link(&path, &alias).unwrap();
            }
            assert!(matches!(
                SessionWriter::open(&alias),
                Err(SessionError::Locked { .. })
            ));
            assert!(matches!(
                SessionWriter::open_native_replay(&alias),
                Err(SessionError::Locked { .. })
            ));
            assert!(matches!(
                delete_locked(&alias),
                Err(SessionError::Locked { .. })
            ));
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert!(is_locked(&alias));
        }
        assert_eq!(std::fs::read(&path).unwrap(), before);
        drop(writer);
    }

    #[test]
    fn deleting_and_moving_preserve_legacy_lock_identity() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        drop(SessionWriter::create(&path, fresh_header()).unwrap());
        let sidecar = dir.path().join("s.jsonl.lock");
        std::fs::write(&sidecar, b"").unwrap();
        let moved = dir.path().join("moved/s.jsonl");
        move_locked(&path, &moved).unwrap();
        assert!(sidecar.exists(), "a move preserves the sidecar identity");
        let moved_sidecar = dir.path().join("moved/s.jsonl.lock");
        std::fs::write(&moved_sidecar, b"").unwrap();
        delete_locked(&moved).unwrap();
        assert!(
            moved_sidecar.exists(),
            "a delete preserves the sidecar identity"
        );
    }

    #[test]
    fn a_move_refused_by_a_live_writer_leaves_no_directory() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let _writer = SessionWriter::create(&path, fresh_header()).unwrap();
        let dst = dir.path().join("project/01ROOT/agents/s.jsonl");
        assert!(matches!(
            move_locked(&path, &dst),
            Err(SessionError::Locked { .. })
        ));
        assert!(
            !dir.path().join("project").exists(),
            "every level it would have made is gone"
        );
        assert!(path.exists());
    }

    #[test]
    fn a_move_never_replaces_a_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let taken = dir.path().join("t.jsonl");
        std::fs::write(&path, b"mine").unwrap();
        std::fs::write(&taken, b"theirs").unwrap();
        assert!(place(&path, &taken).is_err());
        assert_eq!(std::fs::read(&taken).unwrap(), b"theirs");
        assert_eq!(std::fs::read(&path).unwrap(), b"mine");
    }

    #[test]
    fn a_delete_waits_for_every_agent_to_be_free() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("root.jsonl");
        drop(SessionWriter::create(&path, fresh_header()).unwrap());
        let agent = dir.path().join("root/agents/kid.jsonl");
        let held = SessionWriter::create(&agent, fresh_header()).unwrap();
        assert!(matches!(
            delete_with_agents(&path),
            Err(SessionError::Locked { .. })
        ));
        assert!(path.exists() && agent.exists(), "nothing went");
        drop(held);
        delete_with_agents(&path).unwrap();
        assert!(!path.exists());
        assert!(dir.path().join("root/agents/kid.jsonl.lock").exists());
    }

    #[test]
    fn deleting_a_session_removes_its_saved_outputs_and_those_of_its_agents() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("root.jsonl");
        let agents = crate::layout::agents_dir(&path);
        let sessions = [&path, &agents.join("one.jsonl"), &agents.join("two.jsonl")].map(|path| {
            drop(SessionWriter::create(path, fresh_header()).unwrap());
            let outputs = crate::layout::output_dir(path);
            std::fs::create_dir_all(&outputs).unwrap();
            std::fs::write(outputs.join("call_1.txt"), "everything").unwrap();
            (path.clone(), outputs)
        });
        let [(_, root), (one, of_one), (_, of_two)] = &sessions;

        delete_with_agents(one).unwrap();
        assert!(!of_one.exists());
        assert!(root.exists() && of_two.exists(), "the others stay");

        delete_with_agents(&path).unwrap();
        assert!(!root.exists() && !of_two.exists());
    }

    #[cfg(unix)]
    #[test]
    fn deleting_a_session_reports_an_agent_it_cannot_remove() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempdir().unwrap();
        let project = dir.path().join("kage-test-0123456789");
        let path = project.join("root.jsonl");
        drop(SessionWriter::create(&path, fresh_header()).unwrap());
        let agent = crate::layout::agents_dir(&path).join("kid.jsonl");
        drop(SessionWriter::create(&agent, fresh_header()).unwrap());
        let agents = agent.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&agents, std::fs::Permissions::from_mode(0o500)).unwrap();
        let result = delete_with_agents(&path);
        std::fs::set_permissions(&agents, std::fs::Permissions::from_mode(0o700)).unwrap();

        if result.is_ok() {
            assert!(!path.exists());
            assert!(!agent.exists());
            return;
        }
        let Err(SessionError::Io { path: reported, .. }) = result else {
            panic!("{result:?}");
        };
        assert_eq!(reported, agent);
        assert!(!path.exists(), "the session is still deleted");
        assert!(agent.exists(), "the agent it could not remove stays");
    }

    /// An older build deletes or renames by path, with no lock of ours:
    /// a live writer must refuse that. Run on a Windows CI leg.
    #[cfg(windows)]
    #[test]
    fn a_live_session_cannot_be_deleted_or_renamed_under_its_writer() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let writer = SessionWriter::create(&path, fresh_header()).unwrap();
        assert!(std::fs::remove_file(&path).is_err());
        assert!(std::fs::rename(&path, dir.path().join("t.jsonl")).is_err());
        assert!(std::fs::read(&path).is_ok(), "readers still open it");
        drop(writer);
        std::fs::rename(&path, dir.path().join("t.jsonl")).unwrap();
    }

    #[test]
    fn native_replay_locks_and_includes_latest_history() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut first = SessionWriter::create(&path, fresh_header()).unwrap();
        first
            .append(&SessionEntry::Message(MessageEntry {
                id: EntryId::new(),
                ts: Utc::now(),
                message: Arc::new(Message::new(
                    Role::User,
                    vec![Content::Text {
                        text: "latest".into(),
                    }],
                    None,
                )),
                usage: None,
            }))
            .unwrap();
        assert!(matches!(
            SessionWriter::open_native_replay(&path),
            Err(SessionError::Locked { .. })
        ));
        drop(first);
        let (mut writer, replay) = SessionWriter::open_native_replay(&path).unwrap().unwrap();
        assert_eq!(replay.history.len(), 1);
        assert!(
            matches!(&replay.history[0].content[0], Content::Text { text } if text == "latest")
        );
        assert!(matches!(
            SessionWriter::open(&path),
            Err(SessionError::Locked { .. })
        ));
        writer
            .append(&SessionEntry::Label(Label {
                id: EntryId::new(),
                ts: Utc::now(),
                text: "after".into(),
                anchor: replay.header.id,
            }))
            .unwrap();
        drop(writer);
        assert!(std::fs::read_to_string(path).unwrap().contains("after"));
    }

    fn user_entry(content: Vec<Content>) -> SessionEntry {
        SessionEntry::Message(MessageEntry {
            id: EntryId::new(),
            ts: Utc::now(),
            message: Arc::new(Message::new(Role::User, content, None)),
            usage: None,
        })
    }

    fn texts(path: &Path) -> Vec<String> {
        crate::resume::replay(path)
            .unwrap()
            .history
            .iter()
            .flat_map(|message| message.content.clone())
            .filter_map(|content| match content {
                Content::Text { text } => Some(text),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn an_entry_over_the_line_limit_is_recorded_cut_and_the_session_still_loads() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut writer = SessionWriter::create(&path, fresh_header()).unwrap();
        let huge = "\u{e9}".repeat(usize::try_from(crate::MAX_ENTRY_BYTES).unwrap() / 2 + 7);
        writer
            .append_many(&[
                user_entry(vec![Content::Text { text: huge }]),
                user_entry(vec![Content::Text {
                    text: "after".into(),
                }]),
            ])
            .unwrap();
        drop(writer);

        let texts = texts(&path);
        assert_eq!(texts.len(), 2);
        assert!(texts[0].starts_with("\u{e9}\u{e9}"));
        assert!(
            texts[0].ends_with("cut to fit the session file]"),
            "{}",
            &texts[0][texts[0].len() - 80..]
        );
        assert_eq!(texts[1], "after");
        assert!(SessionWriter::open(&path).is_ok());
    }

    #[test]
    fn an_entry_too_large_to_cut_is_refused_before_anything_is_written() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut writer = SessionWriter::create(&path, fresh_header()).unwrap();
        let blocks = usize::try_from(crate::MAX_ENTRY_BYTES).unwrap() / 40;
        let many = (0..blocks)
            .map(|_| Content::Text {
                text: "x".repeat(40),
            })
            .collect();
        let refused = writer.append_many(&[
            user_entry(vec![Content::Text {
                text: "before".into(),
            }]),
            user_entry(many),
        ]);
        assert!(
            matches!(refused, Err(SessionError::EntryTooLarge { .. })),
            "{refused:?}"
        );
        writer
            .append(&user_entry(vec![Content::Text {
                text: "next".into(),
            }]))
            .unwrap();
        drop(writer);
        assert_eq!(texts(&path), vec!["next".to_owned()]);
    }

    #[test]
    fn native_replay_reads_multiple_entries_and_repairs_torn_tail() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut writer = SessionWriter::create(&path, fresh_header()).unwrap();
        for text in ["one", "two", "three"] {
            writer
                .append(&SessionEntry::Message(MessageEntry {
                    id: EntryId::new(),
                    ts: Utc::now(),
                    message: Arc::new(Message::new(
                        Role::User,
                        vec![Content::Text { text: text.into() }],
                        None,
                    )),
                    usage: None,
                }))
                .unwrap();
        }
        drop(writer);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(b"{\"broken");
        std::fs::write(&path, &bytes).unwrap();
        let (writer, replay) = SessionWriter::open_native_replay(&path).unwrap().unwrap();
        assert_eq!(replay.history.len(), 3);
        assert!(!std::fs::read_to_string(&path).unwrap().contains("broken"));
        drop(writer);
    }

    #[cfg(unix)]
    #[test]
    fn native_replay_appends_to_replayed_inode_after_replacement() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let old = dir.path().join("old.jsonl");
        drop(SessionWriter::create(&path, fresh_header()).unwrap());
        let (mut writer, replay) = SessionWriter::open_native_replay(&path).unwrap().unwrap();
        std::fs::rename(&path, &old).unwrap();
        std::fs::write(&path, b"replacement").unwrap();
        writer
            .append(&SessionEntry::Label(Label {
                id: EntryId::new(),
                ts: Utc::now(),
                text: "original".into(),
                anchor: replay.header.id,
            }))
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
        assert!(std::fs::read_to_string(old).unwrap().contains("original"));
    }

    #[test]
    fn native_replay_refuses_external_before_repair() {
        use crate::entry::{ExternalAcpSession, SessionBackend};
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut header = fresh_header();
        header.cwd = dir.path().into();
        header.backend = Some(SessionBackend::ExternalAcp(ExternalAcpSession {
            agent_name: "agent".into(),
            protocol_version: 1,
            upstream_session_id: "secret".into(),
        }));
        drop(SessionWriter::create(&path, header).unwrap());
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(b"{broken");
        std::fs::write(&path, &bytes).unwrap();
        assert!(SessionWriter::open_native_replay(&path).unwrap().is_none());
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn create_writes_header_then_appends_one_line_per_entry() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let mut w = SessionWriter::create(&path, fresh_header()).unwrap();
        w.append(&SessionEntry::Message(MessageEntry {
            id: EntryId::new(),
            ts: Utc::now(),
            message: Arc::new(Message::new(
                Role::User,
                vec![Content::Text { text: "hi".into() }],
                None,
            )),
            usage: None,
        }))
        .unwrap();
        drop(w);

        let raw = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = raw.split_terminator('\n').collect();
        assert_eq!(lines.len(), 2);
        let first: SessionEntry = serde_json::from_str(lines[0]).unwrap();
        assert!(matches!(first, SessionEntry::Header(_)));
        let second: SessionEntry = serde_json::from_str(lines[1]).unwrap();
        assert!(matches!(second, SessionEntry::Message(_)));
    }

    #[test]
    fn external_header_persists_canonical_cwd_and_minimal_identity() {
        use crate::entry::{ExternalAcpSession, SessionBackend};
        let dir = tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let mut header = fresh_header();
        header.cwd = dir.path().join(".");
        header.version = 3;
        header.model = String::new();
        header.system_prompt = String::new();
        header.backend = Some(SessionBackend::ExternalAcp(ExternalAcpSession {
            agent_name: "configured".into(),
            protocol_version: 1,
            upstream_session_id: "id".into(),
        }));
        drop(SessionWriter::create(&path, header).unwrap());
        let raw = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["version"], 4);
        // A version 3 reader rejects this header before replay or fork.
        assert!(value["version"].as_u64().unwrap() > 3);
        assert_eq!(
            value["cwd"],
            std::fs::canonicalize(dir.path()).unwrap().to_str().unwrap()
        );
        assert_eq!(
            value["backend"],
            serde_json::json!({"kind": "external_acp", "agent_name": "configured", "protocol_version": 1, "upstream_session_id": "id"})
        );
        assert!(!raw.contains("command") && !raw.contains("env") && !raw.contains("secret"));
        drop(SessionWriter::open(&path).unwrap());
        let header = crate::reader::SessionReader::iter(&path)
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert!(matches!(
            header,
            SessionEntry::Header(Header {
                backend: Some(SessionBackend::ExternalAcp(_)),
                ..
            })
        ));
    }

    #[test]
    fn ambiguous_legacy_external_header_is_rejected_on_read_and_open() {
        use crate::entry::{ExternalAcpSession, SessionBackend};
        let dir = tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let mut header = fresh_header();
        header.version = 3;
        header.backend = Some(SessionBackend::ExternalAcp(ExternalAcpSession {
            agent_name: "agent".into(),
            protocol_version: 1,
            upstream_session_id: "id".into(),
        }));
        let bytes = format!(
            "{}\n",
            serde_json::to_string(&SessionEntry::Header(header)).unwrap()
        );
        std::fs::write(&path, &bytes).unwrap();
        assert!(
            crate::reader::SessionReader::iter(&path)
                .unwrap()
                .next()
                .unwrap()
                .is_err()
        );
        assert!(SessionWriter::open(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
    }

    #[test]
    fn external_header_with_missing_cwd_creates_nothing() {
        use crate::entry::{ExternalAcpSession, SessionBackend};
        let dir = tempdir().unwrap();
        let path = dir.path().join("new/session.jsonl");
        let mut header = fresh_header();
        header.cwd = dir.path().join("missing");
        header.backend = Some(SessionBackend::ExternalAcp(ExternalAcpSession {
            agent_name: "agent".into(),
            protocol_version: 1,
            upstream_session_id: "id".into(),
        }));
        assert!(SessionWriter::create(&path, header).is_err());
        assert!(!path.parent().unwrap().exists());
    }

    #[test]
    fn create_refuses_existing_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        std::fs::write(&path, b"").unwrap();
        let err = SessionWriter::create(&path, fresh_header()).unwrap_err();
        assert!(matches!(err, SessionError::Io { .. }));
    }

    #[test]
    fn open_appends_after_existing_content() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let mut w = SessionWriter::create(&path, fresh_header()).unwrap();
        w.append(&SessionEntry::Label(Label {
            id: EntryId::new(),
            ts: Utc::now(),
            text: "first".into(),
            anchor: EntryId::new(),
        }))
        .unwrap();
        drop(w);

        let mut w = SessionWriter::open(&path).unwrap();
        w.append(&SessionEntry::Label(Label {
            id: EntryId::new(),
            ts: Utc::now(),
            text: "second".into(),
            anchor: EntryId::new(),
        }))
        .unwrap();
        drop(w);

        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(raw.split_terminator('\n').count(), 3);
        assert!(raw.contains("\"first\""));
        assert!(raw.contains("\"second\""));
    }

    #[test]
    fn open_fails_when_missing() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("does-not-exist.jsonl");
        let err = SessionWriter::open(&path).unwrap_err();
        assert!(matches!(err, SessionError::Io { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn created_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        SessionWriter::create(&path, fresh_header()).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "group/other must have no access");
        assert_ne!(mode & 0o200, 0, "owner must be able to write");
    }

    #[test]
    fn open_rejects_unsupported_format_version() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let header = Header {
            version: FORMAT_VERSION + 1,
            ..fresh_header()
        };
        std::fs::write(
            &path,
            format!(
                "{}\n",
                serde_json::to_string(&SessionEntry::Header(header)).unwrap()
            ),
        )
        .unwrap();
        match SessionWriter::open(&path) {
            Err(SessionError::UnsupportedVersion {
                found, supported, ..
            }) => {
                assert_eq!(found, FORMAT_VERSION + 1);
                assert_eq!(supported, FORMAT_VERSION);
            }
            other => panic!("expected UnsupportedVersion, got {other:?}"),
        }
    }

    #[test]
    fn open_rejects_a_first_line_past_the_cap() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let mut raw = vec![b'x'; usize::try_from(crate::MAX_ENTRY_BYTES).unwrap() + 1];
        raw.push(b'\n');
        std::fs::write(&path, raw).unwrap();
        match SessionWriter::open(&path) {
            Err(SessionError::EntryTooLarge {
                offset,
                size,
                limit,
                ..
            }) => {
                assert_eq!(offset, 0);
                assert_eq!(size, crate::MAX_ENTRY_BYTES + 1);
                assert_eq!(limit, crate::MAX_ENTRY_BYTES);
            }
            other => panic!("expected EntryTooLarge, got {other:?}"),
        }
    }

    #[test]
    fn open_rejects_a_tail_line_past_the_cap() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let header = serde_json::to_string(&SessionEntry::Header(fresh_header())).unwrap();
        let mut raw = format!("{header}\n").into_bytes();
        let header_len = u64::try_from(raw.len()).unwrap();
        raw.extend(std::iter::repeat_n(
            b'x',
            usize::try_from(crate::MAX_ENTRY_BYTES).unwrap() + 1,
        ));
        raw.push(b'\n');
        std::fs::write(&path, raw).unwrap();
        match SessionWriter::open(&path) {
            Err(SessionError::EntryTooLarge { offset, .. }) => {
                assert_eq!(offset, header_len);
            }
            other => panic!("expected EntryTooLarge, got {other:?}"),
        }
    }

    #[test]
    fn open_appends_to_a_version_one_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("old.jsonl");
        let header = Header {
            version: 1,
            ..fresh_header()
        };
        std::fs::write(
            &path,
            format!(
                "{}\n",
                serde_json::to_string(&SessionEntry::Header(header)).unwrap()
            ),
        )
        .unwrap();
        let mut w = SessionWriter::open(&path).unwrap();
        w.append(&SessionEntry::Label(Label {
            id: EntryId::new(),
            ts: Utc::now(),
            text: "appended".into(),
            anchor: EntryId::new(),
        }))
        .unwrap();
        drop(w);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(raw.split_terminator('\n').count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn open_fails_while_another_writer_holds_the_lock() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let w = SessionWriter::create(&path, fresh_header()).unwrap();
        let err = SessionWriter::open(&path).unwrap_err();
        assert!(matches!(err, SessionError::Locked { .. }));
        drop(w);
        SessionWriter::open(&path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn is_locked_while_a_writer_holds_the_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        assert!(!is_locked(&path), "a missing file is not locked");
        let w = SessionWriter::create(&path, fresh_header()).unwrap();
        assert!(is_locked(&path));
        assert!(is_locked(&path), "the probe must not keep a lock");
        drop(w);
        assert!(!is_locked(&path));
        let _w = SessionWriter::open(&path).unwrap();
    }

    /// Windows mirror of
    /// `open_fails_while_another_writer_holds_the_lock`. Run on a
    /// Windows CI leg.
    #[cfg(windows)]
    #[test]
    fn open_fails_while_another_writer_holds_the_lock_windows() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let w = SessionWriter::create(&path, fresh_header()).unwrap();
        let err = SessionWriter::open(&path).unwrap_err();
        assert!(matches!(err, SessionError::Locked { .. }));
        drop(w);
        SessionWriter::open(&path).unwrap();
    }

    /// Windows mirror of `is_locked_while_a_writer_holds_the_file`.
    /// Run on a Windows CI leg.
    #[cfg(windows)]
    #[test]
    fn is_locked_while_a_writer_holds_the_file_windows() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        assert!(!is_locked(&path), "a missing file is not locked");
        let w = SessionWriter::create(&path, fresh_header()).unwrap();
        assert!(is_locked(&path));
        drop(w);
        assert!(!is_locked(&path));
        let _w = SessionWriter::open(&path).unwrap();
    }

    /// The lock must be taken before the torn-tail repair: a second
    /// opener that loses the lock must leave the tail alone. Run on a
    /// Windows CI leg.
    #[cfg(windows)]
    #[test]
    fn lock_is_taken_before_repair_on_windows() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let header = serde_json::to_string(&SessionEntry::Header(fresh_header())).unwrap();
        let kept = serde_json::to_string(&SessionEntry::Label(Label {
            id: EntryId::new(),
            ts: Utc::now(),
            text: "kept".into(),
            anchor: EntryId::new(),
        }))
        .unwrap();
        let torn = format!("{header}\n{kept}\n{{\"type\":\"label\",\"id\":\"01");
        std::fs::write(&path, torn).unwrap();

        // A foreign writer holding the file, exactly as another kage
        // process would: open with the writer's share mode.
        let holder = claim(OpenOptions::new().read(true).write(true), &path, Use::Write).unwrap();
        let err = SessionWriter::open(&path).unwrap_err();
        assert!(matches!(err, SessionError::Locked { .. }), "{err:?}");
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .ends_with("\"id\":\"01"),
            "the loser truncated while a writer held the lock"
        );
        drop(holder);

        let mut w = SessionWriter::open(&path).unwrap();
        w.append(&SessionEntry::Label(Label {
            id: EntryId::new(),
            ts: Utc::now(),
            text: "after".into(),
            anchor: EntryId::new(),
        }))
        .unwrap();
        drop(w);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("01{"), "torn fragment was not truncated");
    }

    /// The lock must outlive the torn-tail repair, which truncates
    /// through the writer's own handle. Run on a Windows CI leg.
    #[cfg(windows)]
    #[test]
    fn lock_survives_the_repair_on_windows() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let header = serde_json::to_string(&SessionEntry::Header(fresh_header())).unwrap();
        let torn = format!("{header}\n{{\"type\":\"label\",\"id\":\"01");
        std::fs::write(&path, torn).unwrap();
        let _w = SessionWriter::open(&path).unwrap();
        let err = SessionWriter::open(&path).unwrap_err();
        assert!(matches!(err, SessionError::Locked { .. }), "{err:?}");
    }

    #[test]
    fn open_refuses_an_empty_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        std::fs::write(&path, b"").unwrap();
        let err = SessionWriter::open(&path).unwrap_err();
        assert!(matches!(err, SessionError::Empty { .. }), "{err:?}");
    }

    #[test]
    fn open_refuses_a_partial_header_and_keeps_the_bytes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let partial = b"{\"type\":\"header\",\"vers";
        std::fs::write(&path, partial).unwrap();
        let err = SessionWriter::open(&path).unwrap_err();
        assert!(matches!(err, SessionError::MissingHeader { .. }), "{err:?}");
        assert_eq!(std::fs::read(&path).unwrap(), partial, "bytes stay put");
    }

    #[test]
    fn open_preserves_a_header_that_never_ended() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let header = serde_json::to_string(&SessionEntry::Header(fresh_header())).unwrap();
        std::fs::write(&path, &header).unwrap();
        let mut writer = SessionWriter::open(&path).unwrap();
        writer.append_lines(b"\n").unwrap();
        drop(writer);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{header}\n\n")
        );
    }

    #[test]
    fn open_preserves_valid_unterminated_entry_before_append() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let header = serde_json::to_string(&SessionEntry::Header(fresh_header())).unwrap();
        let entry = SessionEntry::Label(Label {
            id: EntryId::new(),
            ts: Utc::now(),
            text: "preserved".into(),
            anchor: EntryId::new(),
        });
        let tail = serde_json::to_string(&entry).unwrap();
        std::fs::write(&path, format!("{header}\n{tail}")).unwrap();
        assert_eq!(
            crate::reader::SessionReader::iter(&path).unwrap().count(),
            2
        );
        let mut writer = SessionWriter::open(&path).unwrap();
        writer.append(&entry).unwrap();
        drop(writer);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(raw, format!("{header}\n{tail}\n{tail}\n"));
        assert_eq!(
            crate::reader::SessionReader::iter(&path)
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .len(),
            3
        );
    }

    #[test]
    fn open_repairs_invalid_tails_and_preserves_complete_lines() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let header = serde_json::to_string(&SessionEntry::Header(fresh_header())).unwrap();
        for tail in [&b"{\"type\":\"label\""[..], &b"{\"text\":\"\xe2\x82"[..]] {
            let mut bytes = format!("{header}\n").into_bytes();
            bytes.extend_from_slice(tail);
            std::fs::write(&path, bytes).unwrap();
            drop(SessionWriter::open(&path).unwrap());
            assert_eq!(
                std::fs::read(&path).unwrap(),
                format!("{header}\n").as_bytes()
            );
        }
        let complete = format!("{header}\nnot json\n");
        std::fs::write(&path, &complete).unwrap();
        drop(SessionWriter::open(&path).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), complete);
    }

    #[test]
    fn open_preserves_blank_tail_and_rejects_invalid_utf8() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let header = serde_json::to_string(&SessionEntry::Header(fresh_header())).unwrap();
        let blank = format!("{header}\n \t\r");
        std::fs::write(&path, &blank).unwrap();
        drop(SessionWriter::open(&path).unwrap());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            format!("{blank}\n").as_bytes()
        );

        for tail in [&b"\xff"[..], &b"{\"text\":\"\xff"[..], &b"null\xe2\x82"[..]] {
            let mut bytes = format!("{header}\n").into_bytes();
            bytes.extend_from_slice(tail);
            std::fs::write(&path, &bytes).unwrap();
            let err = SessionWriter::open(&path).unwrap_err();
            assert!(
                matches!(err, SessionError::Io { ref source, .. } if source.kind() == std::io::ErrorKind::InvalidData),
                "{err:?}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn open_rejects_complete_incompatible_unterminated_json_without_changes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let header = serde_json::to_string(&SessionEntry::Header(fresh_header())).unwrap();
        for tail in [
            r#"{"type":"future_entry","data":1}"#,
            r#"{"type":"label","id":42}"#,
            r#"{"type":]"#,
            r#"{"type":"label",}"#,
            "null",
        ] {
            let bytes = format!("{header}\n{tail}");
            std::fs::write(&path, &bytes).unwrap();
            let err = SessionWriter::open(&path).unwrap_err();
            assert!(matches!(err, SessionError::DecodeAt { .. }), "{err:?}");
            assert_eq!(std::fs::read(&path).unwrap(), bytes.as_bytes());
        }
    }

    #[test]
    fn create_checks_version_boundaries_before_touching_paths() {
        use crate::entry::{ExternalAcpSession, SessionBackend};

        let dir = tempdir().unwrap();
        for external in [false, true] {
            for version in [0, FORMAT_VERSION + 1] {
                let path = dir
                    .path()
                    .join(format!("{external}-{version}/session.jsonl"));
                let mut header = fresh_header();
                header.version = version;
                if external {
                    header.backend = Some(SessionBackend::ExternalAcp(ExternalAcpSession {
                        agent_name: "agent".into(),
                        protocol_version: 1,
                        upstream_session_id: "id".into(),
                    }));
                    header.cwd = dir.path().join("missing-cwd");
                }
                let err = SessionWriter::create(&path, header).unwrap_err();
                assert!(
                    matches!(err, SessionError::UnsupportedVersion { path: ref error_path, found, supported } if error_path == &path && found == version && supported == FORMAT_VERSION)
                );
                assert!(!path.parent().unwrap().exists());
            }
        }
    }

    #[test]
    fn create_accepts_supported_version_boundaries() {
        use crate::entry::{ExternalAcpSession, SessionBackend};

        let dir = tempdir().unwrap();
        for external in [false, true] {
            for version in [1, FORMAT_VERSION] {
                let path = dir.path().join(format!("{external}-{version}.jsonl"));
                let mut header = fresh_header();
                header.version = version;
                header.cwd = dir.path().to_path_buf();
                if external {
                    header.backend = Some(SessionBackend::ExternalAcp(ExternalAcpSession {
                        agent_name: "agent".into(),
                        protocol_version: 1,
                        upstream_session_id: "id".into(),
                    }));
                }
                drop(SessionWriter::create(&path, header).unwrap());
                let file = File::open(&path).unwrap();
                let written = check_version(&file, &path).unwrap();
                assert_eq!(written.version, FORMAT_VERSION);
                drop(file);
                drop(SessionWriter::open(&path).unwrap());
            }
        }
    }

    #[test]
    fn create_rejects_future_external_version_without_changes() {
        use crate::entry::{ExternalAcpSession, SessionBackend};
        let dir = tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let bytes = b"existing data";
        std::fs::write(&path, bytes).unwrap();
        let mut header = fresh_header();
        header.version = FORMAT_VERSION + 1;
        header.backend = Some(SessionBackend::ExternalAcp(ExternalAcpSession {
            agent_name: "agent".into(),
            protocol_version: 1,
            upstream_session_id: "id".into(),
        }));
        let err = SessionWriter::create(&path, header).unwrap_err();
        assert!(
            matches!(err, SessionError::UnsupportedVersion { found, supported, .. } if found == FORMAT_VERSION + 1 && supported == FORMAT_VERSION)
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn append_lines_after_valid_unterminated_entry() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let header = serde_json::to_string(&SessionEntry::Header(fresh_header())).unwrap();
        let line = format!("{header}\n");
        std::fs::write(&path, &header).unwrap();
        let mut writer = SessionWriter::open(&path).unwrap();
        writer.append_lines(line.as_bytes()).unwrap();
        drop(writer);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{header}\n{line}")
        );
    }

    #[test]
    fn open_repairs_torn_tail_before_appending() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let mut w = SessionWriter::create(&path, fresh_header()).unwrap();
        w.append(&SessionEntry::Label(Label {
            id: EntryId::new(),
            ts: Utc::now(),
            text: "kept".into(),
            anchor: EntryId::new(),
        }))
        .unwrap();
        drop(w);
        // Simulate a crashed appender: a partial line with no terminator.
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(b"{\"type\":\"label\",\"id\":\"01").unwrap();
        drop(f);

        let mut w = SessionWriter::open(&path).unwrap();
        w.append(&SessionEntry::Label(Label {
            id: EntryId::new(),
            ts: Utc::now(),
            text: "after".into(),
            anchor: EntryId::new(),
        }))
        .unwrap();
        drop(w);

        // Without repair the new entry glues onto the fragment and the
        // merged line fails to parse as an interior line.
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("01{"), "torn fragment was not truncated");
        let entries: Vec<_> = crate::reader::SessionReader::iter(&path)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(entries.len(), 3);
        assert!(matches!(entries[2], SessionEntry::Label(_)));
    }

    #[test]
    fn each_line_ends_with_newline() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let mut w = SessionWriter::create(&path, fresh_header()).unwrap();
        w.append(&SessionEntry::Label(Label {
            id: EntryId::new(),
            ts: Utc::now(),
            text: "x".into(),
            anchor: EntryId::new(),
        }))
        .unwrap();
        drop(w);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.ends_with('\n'));
    }

    fn label(text: &str) -> SessionEntry {
        SessionEntry::Label(Label {
            id: EntryId::new(),
            ts: Utc::now(),
            text: text.into(),
            anchor: EntryId::new(),
        })
    }

    #[test]
    fn append_lines_terminates_a_buffer_without_a_newline() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let mut writer = SessionWriter::create(&path, fresh_header()).unwrap();
        writer
            .append_lines(&serde_json::to_vec(&label("first")).unwrap())
            .unwrap();
        let mut second = serde_json::to_vec(&label("second")).unwrap();
        second.push(b'\n');
        writer.append_lines(&second).unwrap();
        drop(writer);

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.ends_with('\n'));
        let entries: Vec<_> = crate::reader::SessionReader::iter(&path)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(entries.len(), 3);
        assert!(matches!(&entries[1], SessionEntry::Label(l) if l.text == "first"));
        assert!(matches!(&entries[2], SessionEntry::Label(l) if l.text == "second"));
    }

    #[test]
    fn append_lines_leaves_an_empty_buffer_alone() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let mut writer = SessionWriter::create(&path, fresh_header()).unwrap();
        writer.append_lines(b"").unwrap();
        drop(writer);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_flush_poisons_the_writer_until_reopened() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let mut writer = SessionWriter::create(&path, fresh_header()).unwrap();
        writer.inner = BufWriter::new(OpenOptions::new().write(true).open("/dev/full").unwrap());
        let entry = label("poisoned");
        assert!(matches!(
            writer.append(&entry),
            Err(SessionError::Io { .. })
        ));
        assert!(matches!(
            writer.append(&entry),
            Err(SessionError::Poisoned { .. })
        ));
        assert!(matches!(
            writer.append_lines(b"{}\n"),
            Err(SessionError::Poisoned { .. })
        ));
        drop(writer);

        let mut reopened = SessionWriter::open(&path).unwrap();
        reopened.append(&entry).unwrap();
    }

    fn version_one_file(path: &Path) -> Header {
        let header = Header {
            version: 1,
            ..fresh_header()
        };
        std::fs::write(
            path,
            format!(
                "{}\n",
                serde_json::to_string(&SessionEntry::Header(header.clone())).unwrap()
            ),
        )
        .unwrap();
        header
    }

    fn written_header(path: &Path) -> Header {
        let entries: Vec<_> = crate::reader::SessionReader::iter(path)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        match &entries[0] {
            SessionEntry::Header(header) => header.clone(),
            other => panic!("expected a header, got {other:?}"),
        }
    }

    #[test]
    fn appending_a_branch_upgrades_a_version_one_header() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("old.jsonl");
        version_one_file(&path);
        let mut writer = SessionWriter::open(&path).unwrap();
        writer
            .append(&SessionEntry::Branch(crate::entry::BranchEntry {
                id: EntryId::new(),
                ts: Utc::now(),
                at: EntryId::new(),
            }))
            .unwrap();
        drop(writer);

        assert_eq!(written_header(&path).version, 2);
        let entries: Vec<_> = crate::reader::SessionReader::iter(&path)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(matches!(&entries[1], SessionEntry::Branch(_)));
    }

    #[test]
    fn appending_audio_upgrades_a_version_one_header() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("old.jsonl");
        version_one_file(&path);
        let mut writer = SessionWriter::open(&path).unwrap();
        writer
            .append(&SessionEntry::Message(MessageEntry {
                id: EntryId::new(),
                ts: Utc::now(),
                message: Arc::new(Message::new(
                    Role::User,
                    vec![Content::Audio {
                        source: kage_core::MediaSource::Url {
                            url: "https://example.com/a.mp3".into(),
                        },
                        mime: "audio/mpeg".into(),
                    }],
                    None,
                )),
                usage: None,
            }))
            .unwrap();
        drop(writer);

        assert_eq!(written_header(&path).version, 3);
    }

    #[test]
    fn raising_the_version_rewrites_only_its_digits() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("old.jsonl");
        let header = Header {
            version: 1,
            system_prompt: "say \"version\":7 back".into(),
            ..fresh_header()
        };
        let line = serde_json::to_string(&SessionEntry::Header(header)).unwrap();
        std::fs::write(&path, format!("{line}\n")).unwrap();
        let mut writer = SessionWriter::open(&path).unwrap();
        writer
            .append(&SessionEntry::Branch(crate::entry::BranchEntry {
                id: EntryId::new(),
                ts: Utc::now(),
                at: EntryId::new(),
            }))
            .unwrap();
        drop(writer);

        let written = std::fs::read_to_string(&path).unwrap();
        let (first, _) = written.split_once('\n').unwrap();
        assert_eq!(first, line.replacen("\"version\":1", "\"version\":2", 1));
        assert_eq!(
            written_header(&path).system_prompt,
            "say \"version\":7 back"
        );
    }

    #[test]
    fn appending_a_version_one_entry_keeps_an_older_header() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("old.jsonl");
        version_one_file(&path);
        let mut writer = SessionWriter::open(&path).unwrap();
        writer.append(&label("plain")).unwrap();
        drop(writer);
        assert_eq!(written_header(&path).version, 1);
    }
}
