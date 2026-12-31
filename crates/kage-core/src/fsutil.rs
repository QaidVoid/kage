//! Filesystem helpers shared by tools, stores, the TUI, and
//! credential files: crash-safe writes, tilde expansion and the
//! `/`-separated form of relative paths.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Component, Path, PathBuf};

/// The most symbolic links [`resolve_symlinks`] follows before it
/// reports a cycle.
const MAX_SYMLINK_HOPS: usize = 40;

/// `path` with `/` between its components on every platform: the form
/// tool output and `@` mentions use. On Unix a `\` is a valid file name
/// character, so only Windows paths change.
#[must_use]
pub fn slashed(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.into_owned()
    }
}

/// Atomically replace the contents of `target` with `content`.
///
/// Writes to a sibling temp file in the same directory, syncs it, then
/// renames it onto the target. A symbolic link is resolved first, so the
/// write reaches the link's target and the link itself is left in place.
/// The target's parent must exist. Partial writes never become visible:
/// either the rename succeeds and the file is fully updated, or the temp
/// file is removed and the original is untouched.
///
/// When `target` already exists, its permissions are copied onto the temp
/// file before the rename, so replacing an executable or private file does
/// not silently reset its mode to the umask default.
///
/// # Errors
///
/// - The target has no parent directory.
/// - I/O failure opening, writing, syncing, or renaming the temp file.
/// - An existing target's permissions could not be preserved.
/// - A symbolic link chain is longer than [`MAX_SYMLINK_HOPS`].
pub fn atomic_write(target: &Path, content: &[u8]) -> io::Result<()> {
    write_via_temp(target, content, WriteMode::Preserve)
}

/// What [`atomic_write_over`] may replace.
#[derive(Clone, Copy, Debug)]
pub enum Over<'a> {
    /// Whatever is there.
    Anything,
    /// Nothing: a file that exists by then stays as it is.
    Nothing,
    /// A file that still holds exactly these bytes.
    Content(&'a [u8]),
}

impl Over<'_> {
    /// Whether `file`, the target as it is now, still holds the bytes the
    /// write expects.
    ///
    /// # Errors
    ///
    /// The file holds something else, or cannot be read.
    pub fn check(self, file: impl FnOnce() -> io::Result<fs::File>) -> io::Result<()> {
        let Self::Content(expected) = self else {
            return Ok(());
        };
        let mut found = Vec::with_capacity(expected.len() + 1);
        file()?
            .take(expected.len() as u64 + 1)
            .read_to_end(&mut found)?;
        if found == expected {
            return Ok(());
        }
        Err(io::Error::other(
            "it changed since it was read, so it was left as it is. Read it again first",
        ))
    }
}

/// [`atomic_write`] that replaces only what `over` allows.
///
/// [`Over::Nothing`] holds against every other program, because the file
/// gets its name only while nothing has it. [`Over::Content`] is checked
/// right before the replace, so only a change in that last moment is missed:
/// no platform offers a replace that depends on the content.
///
/// # Errors
///
/// Same as [`atomic_write`], an [`io::ErrorKind::AlreadyExists`] error when
/// [`Over::Nothing`] finds a file, and an error when the content differs.
pub fn atomic_write_over(target: &Path, content: &[u8], over: Over<'_>) -> io::Result<()> {
    write_entry(
        &resolve_symlinks(target)?,
        content,
        WriteMode::Preserve,
        over,
    )
}

/// Like [`atomic_write`], for files holding secrets.
///
/// On Unix the temp file is created with mode `0600` before any byte is
/// written, so the secret is never readable by other users, and the
/// target ends up `0600` whatever its previous mode was.
///
/// On Windows `private` has no effect yet: the file inherits the parent
/// directory's default ACL instead of a DACL restricted to the current
/// user, SYSTEM, and Administrators.
///
/// # Errors
///
/// Same as [`atomic_write`].
pub fn atomic_write_private(target: &Path, content: &[u8]) -> io::Result<()> {
    write_via_temp(target, content, WriteMode::Private)
}

/// Publish private bytes at a host-resolved directory entry without a
/// second symlink resolution. The caller must pin and verify the directory.
/// A symbolic link in the final component is replaced, never followed.
///
/// # Errors
///
/// Returns any temporary file creation, writing, syncing or rename failure.
#[cfg(target_os = "linux")]
pub fn atomic_write_private_entry(target: &Path, content: &[u8]) -> io::Result<()> {
    write_entry(target, content, WriteMode::PinnedPrivate, Over::Anything)
}

/// Atomically replace the directory entry `target` with a file that holds
/// `content`, without following a symbolic link there.
///
/// An existing file keeps its permissions, and a new one gets the default
/// permissions of the process. A link that appears after the entry was
/// inspected is replaced, so its target stays as it is. The directories that
/// lead to `target` are resolved as usual, so a caller that does not trust
/// them must pin them first.
///
/// # Errors
///
/// - The entry exists and is not a regular file, such as a symbolic link.
/// - I/O failure inspecting the entry, or creating, writing, syncing or
///   renaming the temp file. The entry is then unchanged.
pub fn atomic_write_entry(target: &Path, content: &[u8]) -> io::Result<()> {
    let permissions = match fs::symlink_metadata(target) {
        Ok(meta) if meta.is_file() => Some(meta.permissions()),
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", target.display()),
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    let temp = temp_sibling(target);
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let result = fill_entry(file, permissions, content).and_then(|()| replace_file(&temp, target));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
        return result;
    }
    #[cfg(unix)]
    sync_parent_entry(target);
    Ok(())
}

fn fill_entry(
    mut file: fs::File,
    permissions: Option<fs::Permissions>,
    content: &[u8],
) -> io::Result<()> {
    file.write_all(content)?;
    if let Some(permissions) = permissions {
        file.set_permissions(permissions)?;
    }
    file.sync_all()
}

/// Enforce owner access even when the process umask removes owner bits.
/// Only use this with a file just created exclusively in a trusted directory.
///
/// # Errors
///
/// Fails if the descriptor cannot be set to or verified as mode 0600.
#[cfg(target_os = "linux")]
pub fn set_new_file_private(file: &fs::File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    if file.metadata()?.permissions().mode() & 0o7777 != 0o600 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "private mode unavailable",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum WriteMode {
    Preserve,
    Private,
    #[cfg(target_os = "linux")]
    PinnedPrivate,
}

fn write_via_temp(target: &Path, content: &[u8], mode: WriteMode) -> io::Result<()> {
    write_entry(&resolve_symlinks(target)?, content, mode, Over::Anything)
}

fn write_entry(target: &Path, content: &[u8], mode: WriteMode, over: Over<'_>) -> io::Result<()> {
    if target.parent().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no parent directory", target.display()),
        ));
    }

    let private = !matches!(mode, WriteMode::Preserve);
    let (mut file, temp) = create_temp(target, private)?;
    let result = fill_and_replace(&mut file, &temp, target, content, mode, over);
    drop(file);
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// The final target of `path` after following its symbolic links.
///
/// A relative link resolves against the link's own parent, so the result
/// is the path an ordinary open would reach. A path that does not exist
/// is returned as given, and a chain longer than [`MAX_SYMLINK_HOPS`] is
/// reported as an invalid input error instead of looping.
pub fn resolve_symlinks(path: &Path) -> io::Result<PathBuf> {
    let mut current = path.to_owned();
    let mut hops = 0;
    loop {
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if hops == MAX_SYMLINK_HOPS {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("too many levels of symbolic links: {}", path.display()),
                    ));
                }
                hops += 1;
                let link = fs::read_link(&current)?;
                current = if link.is_absolute() {
                    link
                } else {
                    current
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join(link)
                };
            }
            Ok(_) => return Ok(current),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(current),
            Err(err) => return Err(err),
        }
    }
}

/// Create the temp sibling for `target` with its final permissions
/// before any content is written: `0600` for a private write, otherwise
/// the existing target's mode. On Windows a non-private write still
/// inherits the parent's default ACL.
fn create_temp(target: &Path, private: bool) -> io::Result<(fs::File, PathBuf)> {
    #[cfg(not(unix))]
    let _ = private;
    let temp = temp_sibling(target);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        if private {
            options.mode(0o600);
        } else if let Ok(meta) = fs::metadata(target) {
            use std::os::unix::fs::PermissionsExt as _;
            options.mode(meta.permissions().mode() & 0o777);
        }
    }
    let file = options.open(&temp)?;
    Ok((file, temp))
}

fn fill_and_replace(
    file: &mut fs::File,
    temp: &Path,
    target: &Path,
    content: &[u8],
    mode: WriteMode,
    over: Over<'_>,
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    if matches!(mode, WriteMode::PinnedPrivate) {
        set_new_file_private(file)?;
    }
    file.write_all(content)?;
    file.sync_all()?;
    if matches!(mode, WriteMode::Preserve)
        && let Ok(meta) = fs::metadata(target)
    {
        fs::set_permissions(temp, meta.permissions())?;
    }
    over.check(|| fs::File::open(target))?;
    if matches!(over, Over::Nothing) {
        publish_new(temp, target)?;
    } else {
        replace_file(temp, target)?;
    }
    #[cfg(unix)]
    sync_parent_entry(target);
    Ok(())
}

/// Give `temp` the name `target`, which nothing may have yet.
///
/// A hard link does that in one step. On a filesystem without hard links,
/// an empty file claims the name first, and `temp` replaces that file.
fn publish_new(temp: &Path, target: &Path) -> io::Result<()> {
    match fs::hard_link(temp, target) {
        Ok(()) => {
            let _ = fs::remove_file(temp);
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(err),
        Err(_) => {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(target)?;
            replace_file(temp, target).inspect_err(|_| {
                let _ = fs::remove_file(target);
            })
        }
    }
}

/// How long a replace on Windows keeps retrying while access is denied.
#[cfg(windows)]
const REPLACE_RETRY: std::time::Duration = std::time::Duration::from_millis(500);

/// The pause between those retries.
#[cfg(windows)]
const REPLACE_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// `ERROR_SHARING_VIOLATION`, which std does not map to an error kind.
#[cfg(windows)]
const SHARING_VIOLATION: i32 = 32;

/// Replace `target` with `temp` through [`replace_once`]. On Windows a
/// replace refused with access denied or a sharing violation is retried
/// for up to [`REPLACE_RETRY`], because a virus scanner or indexer
/// briefly holds a freshly written file open.
fn replace_file(temp: &Path, target: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let deadline = std::time::Instant::now() + REPLACE_RETRY;
        loop {
            match replace_once(temp, target) {
                Err(err)
                    if (err.kind() == io::ErrorKind::PermissionDenied
                        || err.raw_os_error() == Some(SHARING_VIOLATION))
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(REPLACE_POLL);
                }
                result => return result,
            }
        }
    }
    #[cfg(not(windows))]
    replace_once(temp, target)
}

/// Replace `target` with `temp`, including when the platform's rename
/// refuses an existing file.
///
/// Unix and current Windows rename calls replace an existing file. On
/// Windows, if the platform still reports the target as in the way, move
/// it aside, rename the temp file into place, and restore the old file
/// when that rename fails. A directory target is never moved aside, so a
/// write over one keeps failing.
fn replace_once(temp: &Path, target: &Path) -> io::Result<()> {
    let err = match fs::rename(temp, target) {
        Ok(()) => return Ok(()),
        Err(err) => err,
    };
    #[cfg(windows)]
    if matches!(
        err.kind(),
        io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
    ) && fs::symlink_metadata(target).is_ok_and(|meta| meta.is_file())
    {
        let aside = temp_sibling(target);
        fs::rename(target, &aside)?;
        return match fs::rename(temp, target) {
            Ok(()) => {
                let _ = fs::remove_file(&aside);
                Ok(())
            }
            Err(rename_err) => {
                let _ = fs::rename(&aside, target);
                Err(rename_err)
            }
        };
    }
    Err(err)
}

/// Best-effort durability for a file's directory entry: `fsync`s the
/// parent directory so a just-completed create or rename survives a
/// power cut. The file's own bytes are already synced by the caller;
/// without this the rename itself can still vanish. Unix only (there
/// is no std directory fsync on Windows) and errors are swallowed:
/// the file is on disk either way, and a failed dir-sync must not
/// report the whole write as failed.
#[cfg(unix)]
pub fn sync_parent_entry(target: &Path) {
    let Some(parent) = target.parent() else {
        return;
    };
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
}

fn temp_sibling(target: &Path) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let suffix = ulid::Ulid::generate().to_string();
    let name = match target.file_name() {
        Some(n) => format!(".{}.{suffix}.tmp", n.to_string_lossy()),
        None => format!(".kage-{suffix}.tmp"),
    };
    parent.join(name)
}

/// Collapse `.` and `..` components lexically, matching how the kernel
/// resolves them for directory lookup: `..` pops the previous normal
/// component, and traversal past the root clamps at the root (`/..`
/// stays at `/`).
///
/// The input must be absolute. Symlinks are not consulted, see
/// [`real_path`].
#[must_use]
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if out.file_name().is_some() {
                    out.pop();
                }
            }
            component => out.push(component),
        }
    }
    out
}

/// Most dangling symlinks [`real_path`] follows in a row, as the kernel
/// bounds a lookup.
const MAX_LINK_HOPS: usize = 40;

/// The absolute `path` with every symlink followed. The parts that do not
/// exist yet are kept as they are, except that a dangling symlink on the
/// way is followed to its target, since a write through it creates the
/// file there.
///
/// # Errors
///
/// No part of the path exists, or a symlink on it cannot be followed.
pub fn real_path(path: &Path) -> io::Result<PathBuf> {
    let mut tail: Vec<OsString> = Vec::new();
    let mut current = path.to_owned();
    let mut hops = 0;
    let missing = || io::Error::new(io::ErrorKind::NotFound, "no existing ancestor");
    loop {
        if !current.exists() && current.is_symlink() {
            hops += 1;
            let target = fs::read_link(&current)
                .ok()
                .filter(|_| hops <= MAX_LINK_HOPS)
                .ok_or_else(|| io::Error::other("a symlink on the path cannot be followed"))?;
            current.pop();
            current.push(target);
            continue;
        }
        if current.exists() {
            let mut result = current
                .canonicalize()
                .map_err(|e| io::Error::new(e.kind(), format!("canonicalize: {e}")))?;
            result.extend(tail.iter().rev());
            return Ok(result);
        }
        let name = current.file_name().ok_or_else(missing)?;
        tail.push(name.to_owned());
        if !current.pop() {
            return Err(missing());
        }
    }
}

/// Expand a leading `~` the way a shell does for an unquoted word:
/// `~` is the home directory itself and `~/...` is home joined with
/// the rest. The home directory is `$HOME` when set, so an exported
/// home wins on Windows too, and the platform home otherwise. On Unix
/// `~user` and `~user/...` take that user's home directory. A user
/// that does not exist, `~user` on Windows, and any other tilde use
/// are left alone, and so is the candidate when the home directory
/// cannot be determined.
#[must_use]
pub fn expand_tilde(candidate: &Path) -> PathBuf {
    let Some(std::path::Component::Normal(first)) = candidate.components().next() else {
        return candidate.to_owned();
    };
    let Some(user) = first.to_str().and_then(|first| first.strip_prefix('~')) else {
        return candidate.to_owned();
    };
    let home = if user.is_empty() {
        std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .or_else(dirs::home_dir)
    } else {
        home_of(user)
    };
    let (Some(home), Ok(rest)) = (home, candidate.strip_prefix(first)) else {
        return candidate.to_owned();
    };
    if rest.as_os_str().is_empty() {
        home
    } else {
        home.join(rest)
    }
}

/// The home directory of the user named `user`, from the user database,
/// when it is an absolute path.
#[cfg(unix)]
fn home_of(user: &str) -> Option<PathBuf> {
    nix::unistd::User::from_name(user)
        .ok()
        .flatten()
        .map(|user| user.dir)
        .filter(|dir| dir.is_absolute())
}

/// Windows has no `~user` to expand.
#[cfg(not(unix))]
fn home_of(_user: &str) -> Option<PathBuf> {
    None
}

/// `value` ready to use as a path: trimmed, then one layer of
/// matching surrounding quotes stripped (a shell-quoted word or an
/// Explorer "Copy as path" paste), then trimmed again. Unmatched
/// quotes, interior quotes, and a lone quote character are kept,
/// and a value that cleans to the empty string stays empty so
/// callers keep their empty-input behavior.
#[must_use]
pub fn unquote_and_trim(value: &str) -> &str {
    let trimmed = value.trim();
    let first = trimmed.as_bytes().first().copied();
    let quoted = trimmed.len() >= 2
        && matches!(first, Some(b'"' | b'\''))
        && first == trimmed.as_bytes().last().copied();
    if !quoted {
        return trimmed;
    }
    trimmed[1..trimmed.len() - 1].trim()
}

#[cfg(test)]
#[expect(
    clippy::result_large_err,
    reason = "figment::Jail closures must return figment::Error"
)]
mod tests {
    use super::*;

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_new_file_never_replaces_one_that_appeared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        atomic_write_over(&path, b"first", Over::Nothing).unwrap();
        let err = atomic_write_over(&path, b"second", Over::Nothing).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"first");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn writes_and_replaces_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.txt");
        atomic_write(&p, b"hello").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "hello");
        atomic_write(&p, b"replaced").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "replaced");
    }

    #[cfg(unix)]
    #[test]
    fn replacing_a_symlink_writes_through_to_its_target() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.txt");
        fs::write(&real, b"old").unwrap();
        let first = dir.path().join("first.txt");
        let second = dir.path().join("second.txt");
        symlink("real.txt", &first).unwrap();
        symlink("first.txt", &second).unwrap();

        atomic_write(&second, b"new").unwrap();

        assert_eq!(fs::read(&real).unwrap(), b"new");
        assert_eq!(fs::read(&first).unwrap(), b"new");
        assert!(
            fs::symlink_metadata(&second)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            fs::symlink_metadata(&first)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_entry_write_keeps_the_mode_and_refuses_a_link() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("page.md");
        atomic_write_entry(&file, b"old").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        atomic_write_entry(&file, b"new").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"new");
        let mode = fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);

        let link = dir.path().join("link.md");
        for target in ["page.md", "missing.md"] {
            symlink(target, &link).unwrap();
            let err = atomic_write_entry(&link, b"other").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(fs::read_link(&link).unwrap(), Path::new(target));
            fs::remove_file(&link).unwrap();
        }
        assert_eq!(fs::read(&file).unwrap(), b"new");
        assert_eq!(entries(dir.path()), ["page.md"]);
    }

    #[cfg(unix)]
    #[test]
    fn replacing_a_dangling_symlink_creates_its_target() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link.txt");
        symlink("created.txt", &link).unwrap();

        atomic_write(&link, b"new").unwrap();

        assert_eq!(fs::read(dir.path().join("created.txt")).unwrap(), b"new");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_cycle_is_refused_without_writing() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.txt");
        let second = dir.path().join("second.txt");
        symlink("second.txt", &first).unwrap();
        symlink("first.txt", &second).unwrap();

        let err = atomic_write(&first, b"new").unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(entries(dir.path()), ["first.txt", "second.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_chain_at_the_hop_limit_resolves_and_one_more_is_refused() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        fs::write(&target, b"x").unwrap();
        let mut previous = target.clone();
        for hop in 0..MAX_SYMLINK_HOPS {
            let link = dir.path().join(format!("link{hop}.txt"));
            symlink(previous.file_name().unwrap(), &link).unwrap();
            previous = link;
        }

        assert_eq!(resolve_symlinks(&previous).unwrap(), target);

        let extra = dir.path().join("extra.txt");
        symlink(previous.file_name().unwrap(), &extra).unwrap();
        let err = resolve_symlinks(&extra).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[cfg(unix)]
    #[test]
    fn parent_entry_sync_tolerates_missing_and_real_dirs() {
        // A real directory: must not error or panic.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.txt");
        atomic_write(&p, b"x").unwrap();
        sync_parent_entry(&p);
        // A target whose parent is gone: swallow, don't panic.
        sync_parent_entry(&dir.path().join("gone").join("b.txt"));
    }

    #[test]
    fn no_temp_files_left_behind() {
        let dir = tempfile::tempdir().unwrap();
        atomic_write(&dir.path().join("x.txt"), b"x").unwrap();
        atomic_write_private(&dir.path().join("y.txt"), b"y").unwrap();
        assert_eq!(entries(dir.path()), ["x.txt", "y.txt"]);
    }

    #[test]
    fn failed_rename_removes_the_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("occupied");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep"), b"old").unwrap();

        assert!(atomic_write_private(&target, b"new").is_err());
        assert_eq!(entries(dir.path()), ["occupied"]);
        assert_eq!(fs::read(target.join("keep")).unwrap(), b"old");
    }

    #[cfg(unix)]
    #[test]
    fn replacement_temp_is_private_before_content() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("secret.json");
        fs::write(&target, b"old").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();

        let (file, temp) = create_temp(&target, false).unwrap();
        let mode = file.metadata().unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "temp exposed before content was written"
        );
        drop(file);
        fs::remove_file(temp).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn replacing_preserves_existing_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("script.sh");
        fs::write(&p, b"old").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        atomic_write(&p, b"new").unwrap();
        let mode = fs::metadata(&p).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755, "mode reset by atomic_write");
    }

    #[cfg(unix)]
    #[test]
    fn private_write_is_0600_for_new_and_widened_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("fresh.json");
        atomic_write_private(&fresh, b"{}").unwrap();
        let mode = fs::metadata(&fresh).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let widened = dir.path().join("widened.json");
        fs::write(&widened, b"{}").unwrap();
        fs::set_permissions(&widened, fs::Permissions::from_mode(0o644)).unwrap();
        atomic_write_private(&widened, b"{}").unwrap();
        let mode = fs::metadata(&widened).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn failed_write_leaves_the_old_file_intact() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        let target = locked.join("auth.json");
        atomic_write_private(&target, b"old").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();

        let probe = locked.join("probe");
        if fs::write(&probe, b"").is_ok() {
            // Privileged users ignore directory modes, so there is no failure to observe.
            let _ = fs::remove_file(&probe);
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }
        let result = atomic_write_private(&target, b"new");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();

        assert!(result.is_err());
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert_eq!(entries(&locked), ["auth.json"]);
    }

    #[test]
    fn tilde_expands_to_home_and_an_unknown_user_stays() {
        figment::Jail::expect_with(|jail| {
            let root = jail.directory().to_string_lossy().into_owned();
            jail.set_env("HOME", root);
            let home = jail.directory().to_path_buf();
            assert_eq!(expand_tilde(Path::new("~")), home);
            assert_eq!(expand_tilde(Path::new("~/a/b")), home.join("a/b"));
            assert_eq!(
                expand_tilde(Path::new("~kage-no-such-user/a")),
                PathBuf::from("~kage-no-such-user/a")
            );
            assert_eq!(expand_tilde(Path::new("a/~b")), PathBuf::from("a/~b"));
            assert_eq!(expand_tilde(Path::new("/tmp/x")), PathBuf::from("/tmp/x"));
            Ok(())
        });
    }

    #[cfg(unix)]
    #[test]
    fn tilde_user_expands_to_that_users_home() {
        let user = nix::unistd::User::from_uid(nix::unistd::getuid())
            .unwrap()
            .unwrap();
        let named = format!("~{}", user.name);
        assert_eq!(expand_tilde(Path::new(&named)), user.dir);
        assert_eq!(
            expand_tilde(&Path::new(&named).join("a/b")),
            user.dir.join("a/b")
        );
    }

    #[test]
    fn unquote_and_trim_cleans_plain_quoted_and_spaced_values() {
        assert_eq!(unquote_and_trim("/opt/kage"), "/opt/kage");
        assert_eq!(unquote_and_trim("  /opt/my dir  "), "/opt/my dir");
        assert_eq!(unquote_and_trim("\"/opt/my dir\""), "/opt/my dir");
        assert_eq!(unquote_and_trim("'/opt/my dir'"), "/opt/my dir");
        assert_eq!(unquote_and_trim(" \"a b\" "), "a b");
        assert_eq!(unquote_and_trim("'a b'"), "a b");
    }

    #[test]
    fn unquote_and_trim_keeps_unmatched_mismatched_and_interior_quotes() {
        assert_eq!(unquote_and_trim("\"a b"), "\"a b");
        assert_eq!(unquote_and_trim("\"mismatched'"), "\"mismatched'");
        assert_eq!(unquote_and_trim("'a b\""), "'a b\"");
        assert_eq!(unquote_and_trim("\"quoted 'inside'\""), "quoted 'inside'");
    }

    #[test]
    fn unquote_and_trim_handles_unicode_and_empty_inputs() {
        assert_eq!(unquote_and_trim("  \"caf\u{e9}.png\"  "), "caf\u{e9}.png");
        assert_eq!(unquote_and_trim(""), "");
        assert_eq!(unquote_and_trim("   "), "");
        assert_eq!(unquote_and_trim("\"\""), "");
        assert_eq!(unquote_and_trim("''"), "");
        assert_eq!(unquote_and_trim("'"), "'");
        assert_eq!(unquote_and_trim("\""), "\"");
    }

    #[test]
    fn unquote_and_trim_feeds_tilde_expansion() {
        figment::Jail::expect_with(|jail| {
            let root = jail.directory().to_string_lossy().into_owned();
            jail.set_env("HOME", root);
            let home = jail.directory().to_path_buf();
            assert_eq!(unquote_and_trim(" ~/x "), "~/x");
            assert_eq!(
                expand_tilde(Path::new(unquote_and_trim(" \"~/x\" "))),
                home.join("x")
            );
            assert_eq!(expand_tilde(Path::new(unquote_and_trim("~"))), home);
            assert_eq!(
                expand_tilde(Path::new(unquote_and_trim("~user/x"))),
                PathBuf::from("~user/x")
            );
            Ok(())
        });
    }
}
