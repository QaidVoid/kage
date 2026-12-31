//! Path resolution for tools.
//!
//! Three entry points, sharing canonicalization machinery:
//!
//! - [`resolve`] normalizes a candidate path against `workdir` and
//!   canonicalizes it (resolving symlinks; preserving any non-existent
//!   tail). `.` and `..` are resolved lexically before any filesystem
//!   interaction, and a traversal that leaves the workdir is returned
//!   as-is. A leading `~` expands to the home directory.
//! - [`resolve_reachable`] is what the built-in file tools use: it
//!   wraps [`resolve`] and refuses a relative path that leaves the
//!   workdir, so reaching outside takes an absolute or `~` path.
//! - [`resolve_under`] wraps [`resolve`] with a `starts_with(workdir)`
//!   check, returning [`ToolError::Path`] on escape. Used by
//!   agents working in their own worktree.
//!
//! [`is_sensitive`] names the files holding secrets (`.env`, SSH
//! private keys, cloud credentials) that the file tools refuse.

use std::path::{Path, PathBuf};

use kage_core::fsutil::{Over, normalize, real_path};

use crate::ToolError;

/// Resolve `candidate` against `workdir` without an escape check.
///
/// Behavior:
/// - A leading `~` expands to the home directory before the
///   relative/absolute decision: `~` is home itself and `~/...` is
///   home joined with the rest, like a shell's unquoted word. On Unix
///   `~user` takes that user's home (see
///   [`kage_core::fsutil::expand_tilde`]). Environment variables are
///   left untouched; the `bash` tool's shell handles those.
/// - Relative `candidate` is joined onto `workdir`.
/// - Absolute `candidate` is taken as-is.
/// - `.` and `..` components are resolved lexically (the way the kernel
///   resolves them for directory lookup) before any filesystem
///   interaction, so `a/../b` resolves identically whether or not `a`
///   exists, and `/..` clamps at the root.
/// - The longest existing ancestor of the result is canonicalized
///   (resolving symlinks); any unresolved tail (for paths that do not
///   yet exist, e.g. the target of a `write` tool) is appended verbatim,
///   except that a dangling symlink on the way is followed to its
///   target, where a write through it would create the file.
/// - No escape check: a traversal that leaves the workdir is returned
///   as-is. See [`resolve_reachable`] and [`resolve_under`] for the
///   checked variants.
///
/// # Errors
///
/// - `workdir` does not exist or is not canonicalizable.
/// - The candidate has no existing ancestor at all (every component up
///   to the root is missing).
pub fn resolve(workdir: &Path, candidate: &Path) -> Result<PathBuf, ToolError> {
    let canonical_root = workdir.canonicalize().map_err(|e| ToolError::Path {
        path: workdir.to_owned(),
        reason: format!("canonicalize workdir: {e}"),
    })?;

    let candidate = kage_core::fsutil::expand_tilde(candidate);
    let absolute = if candidate.is_absolute() {
        candidate
    } else {
        canonical_root.join(candidate)
    };

    canonicalize_with_missing_tail(&normalize(&absolute))
}

/// Resolve `candidate` against `workdir` like [`resolve`], refusing a
/// relative path that leaves the workdir. An absolute or `~` path may
/// point anywhere: naming it is the deliberate step a stray `../`
/// is not.
///
/// Whether a relative path leaves is decided from its own components,
/// not from where symlinks lead, so `shared/notes.md` is reachable
/// even when `shared` links outside the workdir.
///
/// # Errors
///
/// - Any error from [`resolve`].
/// - A relative candidate whose `..` components climb out of the
///   workdir.
pub fn resolve_reachable(workdir: &Path, candidate: &Path) -> Result<PathBuf, ToolError> {
    let resolved = resolve(workdir, candidate)?;
    let expanded = kage_core::fsutil::expand_tilde(candidate);
    if expanded.is_absolute() {
        return Ok(resolved);
    }
    let canonical_root = workdir.canonicalize().map_err(|e| ToolError::Path {
        path: workdir.to_owned(),
        reason: format!("canonicalize workdir: {e}"),
    })?;
    if !normalize(&canonical_root.join(&expanded)).starts_with(&canonical_root) {
        return Err(ToolError::Path {
            path: candidate.to_owned(),
            reason: format!(
                "leaves the working directory {}; use an absolute path to reach outside it",
                canonical_root.display()
            ),
        });
    }
    Ok(resolved)
}

/// Basenames that hold secrets whatever directory they are in.
const SENSITIVE_NAMES: &[&str] = &[
    ".env",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "credentials",
    "kage.auth.stav",
    "kage.mcp-auth.stav",
    "mcp-auth.json",
    "remote-token",
];

/// Templates of `.env` files, which hold no secrets by convention.
const ENV_TEMPLATES: &[&str] = &[".env.example", ".env.sample", ".env.template"];

/// Suffixes of copies of a private key that still hold it.
const KEY_COPY_SUFFIXES: &[&str] = &[
    ".bak",
    ".backup",
    ".copy",
    ".disabled",
    ".key",
    ".old",
    ".orig",
    ".pem",
    ".save",
    ".tmp",
];

/// Whether `path` names a file that holds secrets: `.env` and its
/// variants other than templates, an SSH private key or a copy of one,
/// or a `credentials` file such as `~/.aws/credentials`. Public keys
/// (`id_ed25519.pub`) are not secrets. Compared case-insensitively.
#[must_use]
pub fn is_sensitive(path: &Path) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let name = name.to_string_lossy().to_lowercase();
    if ENV_TEMPLATES.contains(&name.as_str())
        || path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pub"))
    {
        return false;
    }
    if SENSITIVE_NAMES.contains(&name.as_str()) || name.starts_with(".env.") {
        return true;
    }
    ["id_rsa", "id_ed25519", "id_ecdsa", "credentials"]
        .iter()
        .filter_map(|prefix| name.strip_prefix(prefix))
        .any(|rest| {
            rest.starts_with(['-', '_'])
                || (rest.starts_with('.') && KEY_COPY_SUFFIXES.contains(&rest))
        })
}

/// Resolve `candidate` against `workdir` and refuse anything that
/// escapes the canonical workdir: via `..` (normalized lexically before
/// resolution, so it is caught whether or not the intermediate
/// components exist), an absolute path outside, or a symlink in the
/// existing ancestor chain that resolves outside.
///
/// Components that do not exist yet are only checked lexically, past
/// any dangling symlink, which is followed. Callers that create parent
/// directories must re-verify containment afterwards, since a symlink
/// can appear in between (see the plugin fs helpers).
///
/// Used by the plugin filesystem helpers and by agents in a worktree;
/// the other tools call [`resolve_reachable`].
///
/// # Errors
///
/// - Any error from [`resolve`].
/// - The resolved path falls outside the canonical workdir.
pub fn resolve_under(workdir: &Path, candidate: &Path) -> Result<PathBuf, ToolError> {
    let canonical_root = workdir.canonicalize().map_err(|e| ToolError::Path {
        path: workdir.to_owned(),
        reason: format!("canonicalize workdir: {e}"),
    })?;
    let resolved = resolve(workdir, candidate)?;
    if !resolved.starts_with(&canonical_root) {
        return Err(ToolError::Path {
            path: candidate.to_owned(),
            reason: format!("escapes workdir {}", canonical_root.display()),
        });
    }
    Ok(resolved)
}

/// Open `path`, which must already be resolved under `workdir`, with the
/// kernel refusing any component that escapes the root.
///
/// On Linux the open goes through `openat2` with `RESOLVE_BENEATH` and
/// `RESOLVE_NO_MAGICLINKS`, so replacing an ancestor with a symlink to
/// an outside directory after resolution makes the open fail instead of
/// reading the outside file. Other platforms, and kernels or seccomp
/// filters that refuse `openat2`, fall back to an ordinary open of the
/// resolved path.
pub(crate) fn open_confined(workdir: &Path, path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(target_os = "linux")]
    {
        match anchored::open_read(workdir, path) {
            Err(err) if anchored::unsupported(&err) => std::fs::File::open(path),
            opened => opened,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = workdir;
        std::fs::File::open(path)
    }
}

/// Atomically write `content` to `path`, which must already be resolved
/// under `workdir`, replacing only what `over` allows.
///
/// On Linux the parent directory is opened with `openat2` beneath the
/// root, and the temporary file is created and renamed through that
/// handle. A swapped ancestor therefore cannot redirect the write
/// outside the root. Other platforms, and kernels or seccomp filters
/// that refuse `openat2`, fall back to [`atomic_write_over`].
///
/// [`atomic_write_over`]: kage_core::fsutil::atomic_write_over
pub(crate) fn atomic_write_confined(
    workdir: &Path,
    path: &Path,
    content: &[u8],
    over: Over<'_>,
) -> std::io::Result<()> {
    let path = kage_core::fsutil::resolve_symlinks(path)?;
    #[cfg(target_os = "linux")]
    {
        match anchored::atomic_write(workdir, &path, content, over) {
            Err(err) if anchored::unsupported(&err) => {
                kage_core::fsutil::atomic_write_over(&path, content, over)
            }
            written => written,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = workdir;
        kage_core::fsutil::atomic_write_over(&path, content, over)
    }
}

#[cfg(target_os = "linux")]
mod anchored {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io::{self, Write as _};
    use std::os::fd::OwnedFd;
    use std::path::{Path, PathBuf};

    use nix::errno::Errno;
    use nix::fcntl::{AtFlags, OFlag, OpenHow, ResolveFlag, open, openat, openat2, renameat};
    use nix::sys::stat::{Mode, SFlag, fchmod, fstatat};
    use nix::unistd::{UnlinkatFlags, fsync, linkat, unlinkat};

    use super::Over;

    fn invalid(message: String) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput, message)
    }

    /// Whether `err` may mean `openat2` itself is unavailable: `ENOSYS`
    /// on kernels before 5.6, or `EPERM` from a seccomp filter that
    /// does not know the call. A real `EPERM` later in a write only
    /// repeats an atomic replace, which then fails the same way.
    pub(super) fn unsupported(err: &io::Error) -> bool {
        matches!(
            err.raw_os_error(),
            Some(code) if code == nix::libc::ENOSYS || code == nix::libc::EPERM
        )
    }

    fn beneath() -> ResolveFlag {
        ResolveFlag::RESOLVE_BENEATH | ResolveFlag::RESOLVE_NO_MAGICLINKS
    }

    fn root_and_relative(workdir: &Path, path: &Path) -> io::Result<(OwnedFd, PathBuf)> {
        let root = workdir.canonicalize()?;
        let relative = path
            .strip_prefix(&root)
            .map_err(|_| invalid(format!("{} is outside {}", path.display(), root.display())))?;
        if relative.as_os_str().is_empty() {
            return Err(invalid("path is the workdir itself".into()));
        }
        let fd = open(
            &root,
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        Ok((fd, relative.to_owned()))
    }

    pub(super) fn open_read(workdir: &Path, path: &Path) -> io::Result<File> {
        let (root, relative) = root_and_relative(workdir, path)?;
        let how = OpenHow::new()
            .flags(OFlag::O_RDONLY | OFlag::O_CLOEXEC)
            .resolve(beneath());
        let fd = openat2(&root, &relative, how)?;
        Ok(File::from(fd))
    }

    fn sync_dir(dir: &OwnedFd) {
        let Ok(readable) = openat(
            dir,
            ".",
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) else {
            return;
        };
        let _ = fsync(&readable);
    }

    /// Give `temp` the name `target` in `parent`, which nothing may have
    /// yet. Without hard links, an empty file claims the name first.
    fn publish_new(parent: &OwnedFd, temp: &Path, target: &OsStr) -> io::Result<()> {
        match linkat(parent, temp, parent, target, AtFlags::empty()) {
            Ok(()) => {
                let _ = unlinkat(parent, temp, UnlinkatFlags::NoRemoveDir);
                Ok(())
            }
            Err(Errno::EEXIST) => Err(Errno::EEXIST.into()),
            Err(_) => {
                openat(
                    parent,
                    target,
                    OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC,
                    Mode::from_bits_truncate(0o600),
                )?;
                renameat(parent, temp, parent, target).map_err(|err| {
                    let _ = unlinkat(parent, target, UnlinkatFlags::NoRemoveDir);
                    err.into()
                })
            }
        }
    }

    pub(super) fn atomic_write(
        workdir: &Path,
        path: &Path,
        content: &[u8],
        over: Over<'_>,
    ) -> io::Result<()> {
        let (root, relative) = root_and_relative(workdir, path)?;
        let target = relative
            .file_name()
            .ok_or_else(|| invalid(format!("{} has no file name", path.display())))?;
        let parent_path = match relative.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let how = OpenHow::new()
            .flags(OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC)
            .resolve(beneath());
        let parent = openat2(&root, parent_path, how)?;

        let existing_mode = fstatat(&parent, target, AtFlags::AT_SYMLINK_NOFOLLOW)
            .ok()
            .filter(|stat| SFlag::from_bits_truncate(stat.st_mode).contains(SFlag::S_IFREG))
            .map(|stat| Mode::from_bits_truncate(stat.st_mode & 0o777));

        let suffix = ulid::Ulid::generate().to_string();
        let temp = PathBuf::from(format!(".{}.{suffix}.tmp", target.to_string_lossy()));
        let create_mode = existing_mode.unwrap_or_else(|| Mode::from_bits_truncate(0o666));
        let fd = openat(
            &parent,
            &temp,
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC,
            create_mode,
        )?;
        let mut file = File::from(fd);
        let result = (|| {
            file.write_all(content)?;
            file.sync_all()?;
            if let Some(mode) = existing_mode {
                fchmod(&file, mode)?;
            }
            over.check(|| {
                let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
                Ok(File::from(openat(&parent, target, flags, Mode::empty())?))
            })?;
            if matches!(over, Over::Nothing) {
                publish_new(&parent, &temp, target)?;
            } else {
                renameat(&parent, &temp, &parent, target)?;
            }
            sync_dir(&parent);
            Ok(())
        })();
        if result.is_err() {
            let _ = unlinkat(&parent, &temp, UnlinkatFlags::NoRemoveDir);
        }
        result
    }
}

/// `path` with every symlink followed, up to the parts that do not exist.
fn canonicalize_with_missing_tail(path: &Path) -> Result<PathBuf, ToolError> {
    real_path(path).map_err(|e| ToolError::Path {
        path: path.to_owned(),
        reason: e.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    use super::*;

    fn workdir() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_link_resolves_to_where_a_write_would_land() {
        let root = workdir();
        let work = root.path().join("work");
        fs::create_dir(&work).unwrap();
        symlink("../away.txt", work.join("notes.md")).unwrap();
        symlink(root.path().join("x/.env"), work.join("plain.txt")).unwrap();
        fs::create_dir(root.path().join("x")).unwrap();
        let outside = root.path().canonicalize().unwrap();
        assert_eq!(
            resolve_reachable(&work, Path::new("notes.md")).unwrap(),
            outside.join("away.txt")
        );
        let secret = resolve_reachable(&work, Path::new("plain.txt")).unwrap();
        assert!(is_sensitive(&secret), "{}", secret.display());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_loop_is_refused_instead_of_followed_forever() {
        let dir = workdir();
        symlink("b", dir.path().join("a")).unwrap();
        symlink("a", dir.path().join("b")).unwrap();
        assert!(resolve_reachable(dir.path(), Path::new("a")).is_err());
    }

    /// The root `/` means from `dir`: on Windows, the root of its drive.
    fn root_of(dir: &Path) -> PathBuf {
        dir.ancestors().last().unwrap().canonicalize().unwrap()
    }

    #[test]
    fn resolve_relative_existing_file() {
        let dir = workdir();
        let file = dir.path().join("hello.txt");
        fs::write(&file, b"x").unwrap();
        let resolved = resolve(dir.path(), Path::new("hello.txt")).unwrap();
        assert_eq!(resolved, file.canonicalize().unwrap());
    }

    #[test]
    fn resolve_relative_new_file_under_workdir() {
        let dir = workdir();
        let resolved = resolve(dir.path(), Path::new("new.txt")).unwrap();
        assert_eq!(resolved, dir.path().canonicalize().unwrap().join("new.txt"));
    }

    #[test]
    fn resolve_relative_in_existing_subdir() {
        let dir = workdir();
        let subdir = dir.path().join("sub");
        fs::create_dir(&subdir).unwrap();
        let resolved = resolve(dir.path(), Path::new("sub/new.txt")).unwrap();
        assert_eq!(resolved, subdir.canonicalize().unwrap().join("new.txt"));
    }

    #[test]
    fn resolve_accepts_dot_dot_escape() {
        let dir = workdir();
        let outside = dir.path().parent().unwrap();
        let resolved = resolve(dir.path(), Path::new("../")).unwrap();
        assert_eq!(resolved, outside.canonicalize().unwrap());
    }

    #[test]
    fn resolve_accepts_absolute_outside_workdir() {
        let dir = workdir();
        let resolved = resolve(dir.path(), Path::new("/")).unwrap();
        assert_eq!(resolved, root_of(dir.path()));
    }

    #[test]
    fn resolve_workdir_itself() {
        let dir = workdir();
        let resolved = resolve(dir.path(), Path::new(".")).unwrap();
        assert_eq!(resolved, dir.path().canonicalize().unwrap());
    }

    #[test]
    fn resolve_nonexistent_workdir_fails() {
        let err = resolve(
            Path::new("/this/path/does/not/exist/anywhere"),
            Path::new("x"),
        )
        .unwrap_err();
        assert!(matches!(err, ToolError::Path { .. }));
    }

    #[test]
    fn resolve_expands_leading_tilde_to_home() {
        let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
            return;
        };
        let dir = workdir();
        let resolved = resolve(dir.path(), Path::new("~/new.txt")).unwrap();
        assert_eq!(
            resolved,
            Path::new(&home).canonicalize().unwrap().join("new.txt")
        );
    }

    #[test]
    fn resolve_expands_bare_tilde_to_home() {
        let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
            return;
        };
        let dir = workdir();
        let resolved = resolve(dir.path(), Path::new("~")).unwrap();
        assert_eq!(resolved, Path::new(&home).canonicalize().unwrap());
    }

    #[test]
    fn resolve_leaves_tilde_names_of_no_user_alone() {
        let dir = workdir();
        let resolved = resolve(dir.path(), Path::new("~kage-no-such-user")).unwrap();
        assert_eq!(
            resolved,
            dir.path()
                .canonicalize()
                .unwrap()
                .join("~kage-no-such-user")
        );
    }

    #[test]
    fn resolve_under_expanded_tilde_outside_workdir_is_rejected() {
        let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
            return;
        };
        if Path::new(&home).starts_with(std::env::temp_dir()) {
            return;
        }
        let dir = workdir();
        let err = resolve_under(dir.path(), Path::new("~/x")).unwrap_err();
        assert!(
            matches!(err, ToolError::Path { ref reason, .. } if reason.contains("escapes workdir"))
        );
    }

    #[test]
    fn resolve_under_dot_dot_traversal_is_rejected() {
        let dir = workdir();
        let err = resolve_under(dir.path(), Path::new("../escape")).unwrap_err();
        assert!(matches!(err, ToolError::Path { .. }), "got {err:?}");
    }

    #[test]
    fn resolve_under_deep_dot_dot_traversal_is_rejected() {
        let dir = workdir();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let err = resolve_under(dir.path(), Path::new("sub/../../etc/passwd")).unwrap_err();
        assert!(matches!(err, ToolError::Path { .. }));
    }

    #[test]
    fn resolve_under_absolute_outside_workdir_is_rejected() {
        let dir = workdir();
        let err = resolve_under(dir.path(), Path::new("/etc/passwd")).unwrap_err();
        assert!(matches!(err, ToolError::Path { .. }));
    }

    #[test]
    fn resolve_under_absolute_inside_workdir_is_accepted() {
        let dir = workdir();
        let file = dir.path().join("inside.txt");
        fs::write(&file, b"x").unwrap();
        let resolved = resolve_under(dir.path(), &file).unwrap();
        assert_eq!(resolved, file.canonicalize().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_under_symlink_that_escapes_is_rejected() {
        let outer = workdir();
        let inner = workdir();
        let target = outer.path().join("secret");
        fs::write(&target, b"shh").unwrap();
        symlink(&target, inner.path().join("escape")).unwrap();
        let err = resolve_under(inner.path(), Path::new("escape")).unwrap_err();
        assert!(matches!(err, ToolError::Path { .. }));
    }

    #[test]
    fn resolve_under_dot_dot_over_missing_component_is_rejected_cleanly() {
        let dir = workdir();
        // `a` does not exist; the traversal still resolves outside and
        // must be rejected with the escape error, not a resolution
        // failure.
        match resolve_under(dir.path(), Path::new("a/../../evil")) {
            Err(ToolError::Path { reason, .. }) => {
                assert!(reason.contains("escapes workdir"), "got {reason:?}");
            }
            other => panic!("expected path error, got {other:?}"),
        }
    }

    #[test]
    fn resolve_under_dot_dot_over_missing_component_staying_inside_resolves() {
        let dir = workdir();
        let resolved = resolve_under(dir.path(), Path::new("missing/../ok.txt")).unwrap();
        assert_eq!(resolved, dir.path().canonicalize().unwrap().join("ok.txt"));
    }

    #[test]
    fn resolve_traversal_past_workdir_via_missing_component_is_returned() {
        let dir = workdir();
        let outside = dir.path().parent().unwrap();
        let resolved = resolve(dir.path(), Path::new("a/../../x")).unwrap();
        assert_eq!(resolved, outside.canonicalize().unwrap().join("x"));
    }

    #[test]
    fn resolve_absolute_traversal_clamps_at_root() {
        let dir = workdir();
        let resolved = resolve(dir.path(), Path::new("/../")).unwrap();
        assert_eq!(resolved, root_of(dir.path()));
    }

    #[test]
    fn resolve_under_absolute_traversal_is_rejected() {
        let dir = workdir();
        let err = resolve_under(dir.path(), Path::new("/../etc/passwd")).unwrap_err();
        assert!(matches!(err, ToolError::Path { .. }));
    }

    #[test]
    fn resolve_normalizes_intermediate_dot_components() {
        let dir = workdir();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let resolved = resolve(dir.path(), Path::new("./sub/../new.txt")).unwrap();
        assert_eq!(resolved, dir.path().canonicalize().unwrap().join("new.txt"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn confined_read_opens_a_file_inside_the_workdir() {
        use std::io::Read as _;

        let dir = workdir();
        fs::write(dir.path().join("inside.txt"), b"inside").unwrap();
        let resolved = resolve_under(dir.path(), Path::new("inside.txt")).unwrap();

        let mut file = open_confined(dir.path(), &resolved).unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "inside");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn confined_read_refuses_an_ancestor_swapped_to_an_outside_symlink() {
        let dir = workdir();
        let outside = workdir();
        fs::write(outside.path().join("secret.txt"), b"outside").unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("secret.txt"), b"inside").unwrap();
        let resolved = resolve_under(dir.path(), Path::new("sub/secret.txt")).unwrap();

        fs::rename(&sub, dir.path().join("moved")).unwrap();
        symlink(outside.path(), &sub).unwrap();

        let err = open_confined(dir.path(), &resolved).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::CrossesDevices);
    }

    #[test]
    fn a_write_leaves_a_file_another_program_wrote_meanwhile() {
        let dir = workdir();
        let resolved = resolve_under(dir.path(), Path::new("file.txt")).unwrap();
        let write = |content, over| atomic_write_confined(dir.path(), &resolved, content, over);

        write(b"first", Over::Nothing).unwrap();
        let err = write(b"second", Over::Nothing).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&resolved).unwrap(), b"first");

        fs::write(&resolved, b"first and more").unwrap();
        let err = write(b"edited", Over::Content(b"first")).unwrap_err();
        assert!(err.to_string().contains("changed since it was read"));
        assert_eq!(fs::read(&resolved).unwrap(), b"first and more");
        write(b"edited", Over::Content(b"first and more")).unwrap();
        assert_eq!(fs::read(&resolved).unwrap(), b"edited");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn confined_write_replaces_inside_the_workdir_and_keeps_the_mode() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = workdir();
        let target = dir.path().join("file.txt");
        fs::write(&target, b"old").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        let resolved = resolve_under(dir.path(), Path::new("file.txt")).unwrap();

        atomic_write_confined(dir.path(), &resolved, b"new", Over::Anything).unwrap();

        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn confined_write_through_a_dangling_symlink_creates_its_target() {
        let dir = workdir();
        let link = dir.path().join("link.txt");
        symlink("created.txt", &link).unwrap();
        let resolved = resolve_under(dir.path(), Path::new("link.txt")).unwrap();

        atomic_write_confined(dir.path(), &resolved, b"new", Over::Anything).unwrap();

        assert_eq!(fs::read(dir.path().join("created.txt")).unwrap(), b"new");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn confined_write_refuses_an_ancestor_swapped_to_an_outside_symlink() {
        let dir = workdir();
        let outside = workdir();
        fs::write(outside.path().join("victim.txt"), b"outside").unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("victim.txt"), b"inside").unwrap();
        let resolved = resolve_under(dir.path(), Path::new("sub/victim.txt")).unwrap();

        fs::rename(&sub, dir.path().join("moved")).unwrap();
        symlink(outside.path(), &sub).unwrap();

        let err =
            atomic_write_confined(dir.path(), &resolved, b"changed", Over::Anything).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::CrossesDevices);
        assert_eq!(
            fs::read(outside.path().join("victim.txt")).unwrap(),
            b"outside"
        );
        assert_eq!(
            fs::read(dir.path().join("moved/victim.txt")).unwrap(),
            b"inside"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_under_refuses_a_dangling_link_out_of_the_workdir() {
        let dir = workdir();
        symlink("../escape-target", dir.path().join("dangling")).unwrap();
        let err = resolve_under(dir.path(), Path::new("dangling/x")).unwrap_err();
        assert!(err.to_string().contains("escapes workdir"), "{err}");
        symlink("inside-target", dir.path().join("pointer")).unwrap();
        assert_eq!(
            resolve_under(dir.path(), Path::new("pointer")).unwrap(),
            dir.path().canonicalize().unwrap().join("inside-target")
        );
    }

    #[test]
    fn resolve_reachable_takes_absolute_and_tilde_paths_but_not_a_relative_escape() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let err = resolve_reachable(&work, Path::new("../x")).unwrap_err();
        assert!(err.to_string().contains("use an absolute path"), "{err}");
        let outside = root.path().join("x");
        assert_eq!(
            resolve_reachable(&work, &outside).unwrap(),
            root.path().canonicalize().unwrap().join("x")
        );
        assert!(resolve_reachable(&work, Path::new("~")).is_ok());
        assert_eq!(
            resolve_reachable(&work, Path::new("sub/../y")).unwrap(),
            work.canonicalize().unwrap().join("y")
        );
    }

    #[test]
    fn is_sensitive_names_secrets_but_not_templates_or_public_keys() {
        for secret in [
            ".env",
            ".env.local",
            "/home/u/.ssh/id_ed25519",
            "id_rsa.bak",
            "id_rsa-old",
            "/home/u/.aws/credentials",
            "credentials_prod",
            ".ENV",
            "/data/kage/kage.auth.stav",
            "/data/kage/kage.mcp-auth.stav",
            "/data/kage/remote-token",
        ] {
            assert!(is_sensitive(Path::new(secret)), "{secret}");
        }
        for plain in [
            ".env.example",
            ".envrc",
            "id_ed25519.pub",
            "credentials.rs",
            "id_rsa.txt",
            "src/main.rs",
        ] {
            assert!(!is_sensitive(Path::new(plain)), "{plain}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_reachable_follows_a_link_inside_the_workdir_that_leads_out() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        let shared = root.path().join("shared");
        std::fs::create_dir(&work).unwrap();
        std::fs::create_dir(&shared).unwrap();
        std::os::unix::fs::symlink(&shared, work.join("shared")).unwrap();
        assert_eq!(
            resolve_reachable(&work, Path::new("shared/notes.md")).unwrap(),
            shared.canonicalize().unwrap().join("notes.md")
        );
        assert!(resolve_reachable(&work, Path::new("shared/../../x")).is_err());
    }
}
