//! Create one fresh private tree. Never open an existing output for writing.
//! No active root, lock, backup or completion record is touched.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

use kage_core::config::composition::{Environment, Origin, migration::compare};
use nix::fcntl::{OFlag, openat};
use nix::sys::stat::{Mode, major, minor, mkdirat};
use nix::unistd::geteuid;

use super::{Error, Report, Request, Roots, documents::Documents};
use crate::typed_input::{
    linux::{Reader, Stamp},
    settings,
    snapshot::source_revision,
    syntax,
};

fn directory(parent: &File, name: &str) -> Result<File, Error> {
    mkdirat(parent, name, Mode::S_IRWXU).map_err(|_| Error::Storage)?;
    let dir: File = openat(
        parent,
        name,
        OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_RDONLY,
        Mode::empty(),
    )
    .map_err(|_| Error::Storage)?
    .into();
    private(&dir, 0o700)?;
    Ok(dir)
}

fn private(file: &File, mode: u32) -> Result<(), Error> {
    let m = file.metadata().map_err(|_| Error::Storage)?;
    if m.uid() != geteuid().as_raw() || m.mode() & 0o777 != mode {
        return Err(Error::Storage);
    }
    Ok(())
}

fn save(dir: &File, name: &str, text: &str) -> Result<(), Error> {
    let flags =
        OFlag::O_WRONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_CREAT | OFlag::O_EXCL;
    let mut file: File = openat(dir, name, flags, Mode::S_IRUSR | Mode::S_IWUSR)
        .map_err(|_| Error::Storage)?
        .into();
    private(&file, 0o600)?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|_| Error::Storage)
}

fn verify(root: &Path, path: &Path, text: &str) -> Result<(), Error> {
    let reader = Reader::new(root).map_err(|_| Error::Check)?;
    let pin = reader.open(path, OFlag::O_PATH).map_err(|_| Error::Check)?;
    private(&pin, 0o600)?;
    let (read, stamp) = reader
        .read(path, syntax::FILE_BYTES)
        .map_err(|_| Error::Check)?;
    let meta = pin.metadata().map_err(|_| Error::Check)?;
    if read != text || Stamp::from_metadata(&meta).map_err(|_| Error::Check)? != stamp {
        return Err(Error::Check);
    }
    Ok(())
}

/// Discovery compares names exactly even when opening a file would
/// accept a spelling with different case. Fail on the first extra entry.
fn check_directory(path: &Path, mut expected: BTreeSet<OsString>) -> Result<(), Error> {
    let dir = Reader::new(path).map_err(|_| Error::Check)?;
    private(&dir.root, 0o700)?;
    let path = format!("/proc/self/fd/{}", dir.root.as_raw_fd());
    for entry in std::fs::read_dir(path).map_err(|_| Error::Check)? {
        let name = entry.map_err(|_| Error::Check)?.file_name();
        if !expected.remove(&name) {
            return Err(Error::Check);
        }
    }
    if !expected.is_empty() {
        return Err(Error::Check);
    }
    Ok(())
}

fn verify_tree(path: &Path, docs: &Documents<'_>) -> Result<(), Error> {
    let user = path.join("user");
    let project = path.join("project");
    check_directory(path, BTreeSet::from(["user".into(), "project".into()]))?;
    let mut names = BTreeSet::new();
    if docs.user.is_some() {
        names.insert("kage.config.stav".into());
    }
    if !docs.themes.is_empty() {
        names.insert("themes".into());
    }
    check_directory(&user, names)?;
    let mut names = BTreeSet::new();
    if docs.project.is_some() {
        names.insert(".kage".into());
    }
    check_directory(&project, names)?;
    if let Some((_, text)) = &docs.user {
        verify(&user, Path::new("kage.config.stav"), text)?;
    }
    if let Some((_, text)) = &docs.project {
        check_directory(
            &project.join(".kage"),
            BTreeSet::from(["kage.config.stav".into()]),
        )?;
        verify(&project, Path::new(".kage/kage.config.stav"), text)?;
    }
    if !docs.themes.is_empty() {
        let names = docs
            .themes
            .iter()
            .map(|(name, _, _)| OsString::from(format!("{name}.theme.stav")))
            .collect();
        check_directory(&user.join("themes"), names)?;
        for (name, _, text) in &docs.themes {
            verify(
                &user,
                &Path::new("themes").join(format!("{name}.theme.stav")),
                text,
            )?;
        }
    }
    Ok(())
}

/// A different mount of the same device can hide any descendant of a
/// selected root. Directory identity alone only detects an exact alias.
fn mount_id(file: &File) -> Result<u64, Error> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))
        .map_err(|_| Error::Storage)?;
    info.lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .and_then(|id| id.trim().parse().ok())
        .ok_or(Error::Storage)
}

/// A nested filesystem can also be reachable through an unrelated bind
/// mount. Walking upwards from the bind mount misses its original parents.
/// Compare the location within the filesystem against the other mount roots
/// in this namespace. An unrelated subtree on the same device is harmless.
fn check_mount(parent: &File) -> Result<(), Error> {
    const LIMIT: u64 = 8 * 1024 * 1024;
    let mut info = Vec::new();
    File::open("/proc/self/mountinfo")
        .and_then(|f| f.take(LIMIT + 1).read_to_end(&mut info))
        .map_err(|_| Error::Storage)?;
    if info.len() as u64 > LIMIT {
        return Err(Error::Storage);
    }
    let device = identity(parent)?.0;
    let dev = format!("{}:{}", major(device), minor(device));
    let id = mount_id(parent)?.to_string();
    let path = std::fs::read_link(format!("/proc/self/fd/{}", parent.as_raw_fd()))
        .map_err(|_| Error::Storage)?;
    check_location(&info, &id, &dev, &path)
}

fn check_location(info: &[u8], id: &str, dev: &str, path: &Path) -> Result<(), Error> {
    let mut escaped = Vec::new();
    for &byte in path.as_os_str().as_bytes() {
        match byte {
            b' ' => escaped.extend_from_slice(br"\040"),
            b'\t' => escaped.extend_from_slice(br"\011"),
            b'\n' => escaped.extend_from_slice(br"\012"),
            b'\\' => escaped.extend_from_slice(br"\134"),
            _ => escaped.push(byte),
        }
    }
    let path = OsString::from_vec(escaped);
    let mut location = None;
    let mut others = Vec::new();
    for line in info.split(|&c| c == b'\n').filter(|row| !row.is_empty()) {
        let mut fields = line.split(|&c| c == b' ');
        let number = fields.next().ok_or(Error::Storage)?;
        if fields.nth(1) != Some(dev.as_bytes()) {
            continue;
        }
        let root = Path::new(OsStr::from_bytes(fields.next().ok_or(Error::Storage)?));
        if number == id.as_bytes() {
            let point = OsStr::from_bytes(fields.next().ok_or(Error::Storage)?);
            let relative = Path::new(&path)
                .strip_prefix(point)
                .map_err(|_| Error::Storage)?;
            location = Some(root.join(relative));
        } else {
            others.push(root);
        }
    }
    let location = location.ok_or(Error::Storage)?;
    if others.iter().any(|root| location.starts_with(root)) {
        return Err(Error::Storage);
    }
    Ok(())
}

/// Filesystems differ on trailing dots, short names and case folding.
/// Keep the staging parent distinct from the physical directory where
/// the first missing component of a selected input would be created.
fn check_missing(path: &Path, parent: &Reader) -> Result<(), Error> {
    for ancestor in path.ancestors().skip(1) {
        let dir = if ancestor == Path::new("/") {
            File::open(ancestor).map_err(|_| Error::Inventory)?
        } else {
            match Reader::new(ancestor) {
                Err("source-missing") => continue,
                Err(_) => return Err(Error::Inventory),
                Ok(dir) => dir.root,
            }
        };
        if identity(&dir)? == identity(&parent.root)? {
            return Err(Error::Storage);
        }
        return Ok(());
    }
    Err(Error::Inventory)
}

fn separate(roots: Roots<'_>, parent: &Reader, selected: &Path) -> Result<(), Error> {
    check_mount(&parent.root)?;
    let mut sources = Vec::new();
    let (device, _) = parent.identity().map_err(|_| Error::Storage)?;
    for path in [
        roots.user,
        roots.project,
        roots.custom_plugins,
        roots.data,
        roots.state,
    ]
    .into_iter()
    .flatten()
    {
        let source = match Reader::new(path) {
            Err("source-missing") => {
                check_missing(path, parent)?;
                continue;
            }
            result => result.map_err(|_| Error::Inventory)?,
        };
        let source_id = source.identity().map_err(|_| Error::Inventory)?;
        sources.push(source_id);
        if source_id.0 == device && mount_id(&source.root)? != mount_id(&parent.root)? {
            return Err(Error::Storage);
        }
    }
    let mut current = parent.root.try_clone().map_err(|_| Error::Storage)?;
    for ancestor in selected.ancestors() {
        if sources.contains(&identity(&current)?) {
            return Err(Error::Storage);
        }
        if ancestor.parent().is_some() {
            current = openat(
                &current,
                "..",
                OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
                Mode::empty(),
            )
            .map_err(|_| Error::Storage)?
            .into();
        }
    }
    if let (Some(user), Some(project)) = (roots.user, roots.project) {
        let (user, project) = match (Reader::new(user), Reader::new(project)) {
            (Err("source-missing"), _) | (_, Err("source-missing")) => return Ok(()),
            (Ok(u), Ok(p)) => (u.identity().map_err(|_| Error::Inventory)?, p),
            _ => return Err(Error::Inventory),
        };
        let selected = match project.open(Path::new(".kage"), OFlag::O_PATH | OFlag::O_DIRECTORY) {
            Ok(f) => f,
            Err("source-missing") => return Ok(()),
            Err(_) => return Err(Error::Inventory),
        };
        let meta = selected.metadata().map_err(|_| Error::Inventory)?;
        if user == (meta.dev(), meta.ino()) {
            return Err(Error::Inventory);
        }
    }
    Ok(())
}

fn identity(dir: &File) -> Result<(u64, u64), Error> {
    let m = dir.metadata().map_err(|_| Error::Check)?;
    Ok((m.dev(), m.ino()))
}

fn verify_directory(path: &Path, dir: &File) -> Result<(), Error> {
    let current = Reader::new(path)
        .and_then(|r| r.identity())
        .map_err(|_| Error::Check)?;
    if current != identity(dir)? {
        return Err(Error::Check);
    }
    Ok(())
}

/// Discovery sees exact suffixes. Also ask the original filesystem if
/// each generated spelling would encounter an existing directory entry.
fn check_theme_destinations(roots: Roots<'_>, docs: &Documents<'_>) -> Result<(), Error> {
    if docs.themes.is_empty() {
        return Ok(());
    }
    let user = Reader::new(roots.user.ok_or(Error::Inventory)?).map_err(|_| Error::Inventory)?;
    for (name, _, _) in &docs.themes {
        let entry = Path::new("themes").join(format!("{name}.theme.stav"));
        match user.open(&entry, OFlag::O_PATH | OFlag::O_NOFOLLOW) {
            Err("source-missing") => {}
            Ok(_) => return Err(Error::Unresolved),
            Err(_) => return Err(Error::Inventory),
        }
    }
    Ok(())
}

pub(super) fn write(
    roots: Roots<'_>,
    docs: &Documents<'_>,
    req: &Request<'_>,
) -> Result<Report, Error> {
    let path = req.parent.join("candidate");
    let clean = |p: &Path| p.is_absolute() && !p.components().any(|c| c == Component::ParentDir);
    if !clean(&path)
        || [
            roots.user,
            roots.project,
            roots.custom_plugins,
            roots.data,
            roots.state,
        ]
        .into_iter()
        .flatten()
        .any(|p| !clean(p) || path.starts_with(p) || p.starts_with(&path))
    {
        return Err(Error::Storage);
    }
    let parent = Reader::new(req.parent).map_err(|_| Error::Storage)?;
    private(&parent.root, 0o700)?;
    separate(roots, &parent, req.parent)?;
    check_theme_destinations(roots, docs)?;
    let dir = directory(&parent.root, "candidate")?;
    let user = directory(&dir, "user")?;
    let project = directory(&dir, "project")?;
    let user_path = path.join("user");
    let project_path = path.join("project");
    let mut expected = BTreeMap::new();
    if let Some((_, text)) = &docs.user {
        expected.insert(
            Origin::User,
            source_revision(
                identity(&user)?,
                [(b"kage.config.stav".as_slice(), text.as_str())],
            ),
        );
        save(&user, "kage.config.stav", text)?;
    }
    if let Some((_, text)) = &docs.project {
        expected.insert(
            Origin::Project,
            source_revision(
                identity(&project)?,
                [(b".kage/kage.config.stav".as_slice(), text.as_str())],
            ),
        );
        save(&directory(&project, ".kage")?, "kage.config.stav", text)?;
    }
    if !docs.themes.is_empty() {
        let themes = directory(&user, "themes")?;
        for (name, _, text) in &docs.themes {
            save(&themes, &format!("{name}.theme.stav"), text)?;
        }
    }
    for (name, legacy, text) in &docs.themes {
        let entry = format!("themes/{name}.theme.stav");
        let expected_theme = source_revision(identity(&user)?, [(entry.as_bytes(), text.as_str())]);
        if !(req.verify_theme)(&user_path, name, legacy, expected_theme) {
            return Err(Error::Palette);
        }
    }
    let inputs = settings::Roots {
        user: docs.user.as_ref().map(|_| user_path.as_path()),
        project: docs.project.as_ref().map(|_| project_path.as_path()),
        managed: None,
    };
    let layers = inputs
        .converted_layers(&expected)
        .map_err(|_| Error::Check)?;
    let user_text = docs.user.as_ref().map_or("", |(text, _)| *text);
    let project_text = roots
        .project
        .zip(docs.project.as_ref().map(|(text, _)| *text));
    let compare_env = |env: &Environment| {
        compare(
            user_text,
            project_text,
            &layers,
            env,
            req.builtin,
            req.overridable,
            req.authority,
        )
        .map_err(|_| Error::Check)
    };
    let report = Report {
        baseline: compare_env(&Environment::default())?,
        effective: compare_env(req.environment)?,
        themes: docs.themes.len(),
    };
    verify_directory(&path, &dir)?;
    verify_directory(&user_path, &user)?;
    verify_directory(&project_path, &project)?;
    verify_tree(&path, docs)?;
    check_theme_destinations(roots, docs)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_view_of_a_nested_mount_cannot_hide_output_under_a_source() {
        let mounts = br"42 1 0:1 / /project rw - tmpfs tmpfs rw
43 42 0:2 / /project/nested rw - tmpfs tmpfs rw
44 1 0:2 /private /scratch\040dir rw - tmpfs tmpfs rw
45 1 0:2 /unrelated /other rw - tmpfs tmpfs rw
";
        assert_eq!(
            check_location(mounts, "44", "0:2", Path::new("/scratch dir/out")),
            Err(Error::Storage)
        );
        assert_eq!(
            check_location(mounts, "43", "0:2", Path::new("/project/nested/private")),
            Err(Error::Storage)
        );
        assert_eq!(
            check_location(
                mounts,
                "43",
                "0:2",
                Path::new("/project/nested/private-other")
            ),
            Ok(())
        );
    }
}
