//! Only read metadata for code, links, special files and existing destinations.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use nix::fcntl::OFlag;

use super::{Error, Kind, Root, Roots};
use crate::typed_input::linux::{Reader, Stamp};

const INPUTS: [&str; 10] = [
    "config.toml",
    "init.lua",
    "lua",
    "plugins",
    "themes",
    "kage.config.stav",
    "kage.managed.stav",
    "modules",
    "plugins-v2",
    "init.stav",
];
const ENTRIES: usize = 512;
const DOCUMENT: usize = 64 * 1024;

#[derive(Eq, PartialEq)]
pub(super) struct Entry {
    pub kind: Kind,
    pub linked: bool,
    pub directory: bool,
    pub regular: bool,
    pub text: Option<String>,
    identity: (u64, u64),
    change: (i64, i64, u64, u32),
}

impl Entry {
    fn new(meta: &Metadata, kind: Kind) -> Self {
        Self {
            kind,
            linked: meta.is_symlink() || (meta.is_file() && meta.nlink() != 1),
            directory: meta.is_dir(),
            regular: meta.is_file(),
            text: None,
            identity: (meta.dev(), meta.ino()),
            change: (meta.ctime(), meta.ctime_nsec(), meta.len(), meta.mode()),
        }
    }
}

#[derive(Default, Eq, PartialEq)]
pub(super) struct Snapshot {
    roots: BTreeMap<Root, (u64, u64)>,
    pub entries: BTreeMap<(Root, PathBuf), Entry>,
}

impl Snapshot {
    /// A palette omitted by exact suffix discovery may still be opened
    /// by name on a folding filesystem. Preserve unrelated entries with
    /// different identities on case-sensitive storage.
    pub(super) fn has_theme_alias(&self, roots: Roots<'_>) -> Result<bool, Error> {
        for (role, root) in [(Root::User, roots.user), (Root::Project, roots.project)] {
            let mut reader = None;
            for ((source, path), entry) in &self.entries {
                if *source != role
                    || local(role, path).parent() != Some(Path::new("themes"))
                    || !matches!(entry.kind, Kind::Unknown | Kind::Directory)
                    || path.extension().is_none_or(|ext| ext.len() < 4)
                {
                    continue;
                }
                let dir = match &reader {
                    Some(dir) => dir,
                    None => reader.insert(
                        Reader::new(root.ok_or(Error::Unreadable)?)
                            .map_err(|_| Error::Unreadable)?,
                    ),
                };
                let toml = path.with_extension("toml");
                for candidate in std::iter::once(toml).chain(folded_theme(path)) {
                    match dir.open(&candidate, OFlag::O_PATH | OFlag::O_NOFOLLOW) {
                        Ok(file) => {
                            let m = file.metadata().map_err(|_| Error::Unreadable)?;
                            if (m.dev(), m.ino()) == entry.identity {
                                return Ok(true);
                            }
                        }
                        Err("source-missing") => {}
                        Err(_) => return Err(Error::Unreadable),
                    }
                }
            }
        }
        Ok(false)
    }
}

pub(super) fn scan(roots: Roots<'_>) -> Result<Snapshot, Error> {
    let mut result = Snapshot::default();
    let mut remaining = 1024 * 1024;
    let mut visited = 0;
    for (role, path) in [
        (Root::User, roots.user),
        (Root::Project, roots.project),
        (Root::CustomPlugins, roots.custom_plugins),
        (Root::Data, roots.data),
        (Root::State, roots.state),
    ] {
        let Some(path) = path else { continue };
        let reader = match Reader::new(path) {
            Err("source-missing") => continue,
            other => other.map_err(|_| Error::Unreadable)?,
        };
        let id = reader.identity().map_err(|_| Error::Unreadable)?;
        result.roots.insert(role, id);
        let mut pending: Vec<PathBuf> = match role {
            Root::User => INPUTS.into_iter().map(PathBuf::from).collect(),
            Root::Project => vec![".kage".into()],
            Root::CustomPlugins => vec![PathBuf::from(".")],
            Root::Data | Root::State => vec!["plugin-state".into()],
        };
        while let Some(relative) = pending.pop() {
            let pin = match reader.open(&relative, OFlag::O_PATH | OFlag::O_NOFOLLOW) {
                Err("source-missing") => continue,
                other => other.map_err(|_| Error::Unreadable)?,
            };
            if result.entries.len() >= ENTRIES || relative.components().count() > 16 {
                return Err(Error::Limit);
            }
            let meta = pin.metadata().map_err(|_| Error::Unreadable)?;
            let mut kind = identify(role, &relative, meta.is_dir());
            if kind == Kind::Package && !package_candidate(&reader, &relative)? {
                pending.push(relative.join(crate::package::MODULES));
                kind = Kind::Unknown;
            }
            let mut entry = Entry::new(&meta, kind);
            if entry.directory
                && (matches!(kind, Kind::Directory | Kind::Package)
                    || local(role, &relative).starts_with("themes")
                        && matches!(role, Root::Project | Root::User))
            {
                if role == Root::Project && relative == Path::new(".kage") {
                    pending.extend(INPUTS.map(|s| relative.join(s)));
                } else {
                    let dir = format!("/proc/self/fd/{}", pin.as_raw_fd());
                    for child in fs::read_dir(dir).map_err(|_| Error::Unreadable)? {
                        visited += 1;
                        if visited > ENTRIES {
                            return Err(Error::Limit);
                        }
                        let name = child.map_err(|_| Error::Unreadable)?.file_name();
                        pending.push(relative.join(name));
                    }
                }
            } else if entry.regular
                && !entry.linked
                && matches!(kind, Kind::Config | Kind::Manifest | Kind::Theme)
            {
                let limit = DOCUMENT.min(remaining);
                if meta.len() > limit as u64 {
                    return Err(Error::Limit);
                }
                remaining -= usize::try_from(meta.len()).map_err(|_| Error::Limit)?;
                match reader.read(&relative, limit) {
                    Ok((text, stamp)) if Ok(stamp) == Stamp::from_metadata(&meta) => {
                        entry.text = Some(text);
                    }
                    Err("source-utf8") => {}
                    _ => return Err(Error::Changed),
                }
            }
            result.entries.insert((role, relative), entry);
        }
    }
    Ok(result)
}

fn package_candidate(reader: &Reader, path: &Path) -> Result<bool, Error> {
    for name in [crate::package::MANIFEST, crate::package::ENTRY] {
        match reader.open(&path.join(name), OFlag::O_PATH | OFlag::O_NOFOLLOW) {
            Ok(_) => return Ok(true),
            Err("source-missing") => {}
            Err(_) => return Err(Error::Unreadable),
        }
    }
    Ok(false)
}

fn local(role: Root, path: &Path) -> &Path {
    let prefix = match role {
        Root::User | Root::Data | Root::State => return path,
        Root::Project => ".kage",
        Root::CustomPlugins => ".",
    };
    path.strip_prefix(prefix).unwrap_or(path)
}

pub(super) fn plugin_path(role: Root, path: &Path) -> Option<&Path> {
    let path = local(role, path);
    if role == Root::CustomPlugins {
        Some(path)
    } else {
        path.strip_prefix("plugins").ok()
    }
}

fn identify(role: Root, path: &Path, directory: bool) -> Kind {
    if matches!(role, Root::Data | Root::State) {
        return if path == Path::new("plugin-state") {
            Kind::Directory
        } else if path.extension().is_some_and(|e| e == "json") {
            Kind::PluginState
        } else {
            Kind::Unknown
        };
    }
    let local = local(role, path);
    if let Some(plugin) = plugin_path(role, path) {
        let mut parts = plugin.iter();
        let Some(first) = parts.next() else {
            return Kind::Directory;
        };
        let Some(second) = parts.next() else {
            return if directory {
                Kind::Package
            } else if first == "kura.lock" {
                Kind::Lock
            } else if plugin.extension().is_some_and(|e| e == "lua") || script_backup(plugin) {
                Kind::Script
            } else {
                Kind::Unknown
            };
        };
        if second == "lua" {
            return module(plugin, directory);
        }
        if parts.next().is_none() {
            if second == "plugin.toml" {
                return Kind::Manifest;
            }
            if second == "init.lua" {
                return Kind::Script;
            }
        }
        return Kind::Unknown;
    }
    if local.starts_with("lua") {
        return module(local, directory);
    }
    if local.starts_with("themes") && local != Path::new("themes") {
        return match local.extension().and_then(|e| e.to_str()) {
            Some("toml") => Kind::Theme,
            _ if theme_destination(local) => Kind::Destination,
            _ if directory => Kind::Directory,
            _ => Kind::Unknown,
        };
    }
    let Some(name) = local.to_str() else {
        return Kind::Unknown;
    };
    match name {
        "config.toml" => Kind::Config,
        "init.lua" => Kind::Script,
        "" | "themes" => Kind::Directory,
        "kage.config.stav" | "kage.managed.stav" | "modules" | "plugins-v2" | "init.stav" => {
            Kind::Destination
        }
        _ => Kind::Unknown,
    }
}

/// The name before the suffix can contain dots or bytes outside UTF-8.
fn theme_destination(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.as_bytes().strip_suffix(b".theme.stav"))
        .is_some_and(|name| !name.is_empty())
}

/// The current theme spelling that a folding filesystem could open as this
/// path. Both parts of the suffix must fold to it, so an unrelated file never
/// causes a lookup, and the result is never longer than the original name.
fn folded_theme(path: &Path) -> Option<PathBuf> {
    let stem = path.with_extension("");
    (may_fold_to(path.extension()?, "stav") && may_fold_to(stem.extension()?, "theme"))
        .then(|| stem.with_extension("theme.stav"))
}

/// ASCII letters fold only by case. Other characters can fold to several
/// ASCII letters or to none, but never to more letters than their own bytes.
fn may_fold_to(part: &OsStr, text: &str) -> bool {
    if part.is_ascii() {
        part.eq_ignore_ascii_case(text)
    } else {
        part.len() >= text.len()
    }
}

/// Kura may have moved a script aside before publishing its replacement.
/// Its leading dot keeps the backup out of the installed name table.
fn script_backup(path: &Path) -> bool {
    let Some((name, pid)) = path
        .to_str()
        .and_then(|s| s.strip_prefix('.'))
        .and_then(|s| s.rsplit_once(".lua.kura-old-"))
    else {
        return false;
    };
    crate::package::check_name(name).is_ok()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && pid.parse::<u32>().is_ok_and(|n| n > 0)
}

fn module(path: &Path, directory: bool) -> Kind {
    if directory || path.ends_with("lua") {
        Kind::Directory
    } else if path.extension().is_some_and(|e| e == "lua") {
        Kind::Module
    } else {
        Kind::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_foldable_spellings_of_the_full_suffix_lead_to_a_theme_lookup() {
        let theme = |name: &[u8]| Path::new("themes").join(OsStr::from_bytes(name));
        let lookup = |name: &[u8]| folded_theme(&theme(name));
        let dusk = Some(theme(b"dusk.theme.stav"));
        assert_eq!(lookup(b"dusk.theme.STAV"), dusk);
        assert_eq!(lookup(b"dusk.THEME.stav"), dusk);
        assert_eq!(lookup("dusk.theme.\u{17f}tav".as_bytes()), dusk);
        assert_eq!(lookup("dusk.the\u{200d}me.stav".as_bytes()), dusk);
        assert_eq!(
            lookup(b"deep.dusk.Theme.Stav"),
            Some(theme(b"deep.dusk.theme.stav"))
        );
        assert_eq!(
            lookup(b"caf\xe9.theme.STAV"),
            Some(theme(b"caf\xe9.theme.stav"))
        );
        for name in [
            "dusk.stav",
            "dusk.v2.stav",
            "dusk.theme.toml",
            "theme.stav",
            ".theme.stav",
        ] {
            assert_eq!(lookup(name.as_bytes()), None, "{name}");
        }
    }
}
