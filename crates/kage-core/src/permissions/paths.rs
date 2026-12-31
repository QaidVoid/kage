//! Rules for files (`permissions.edit` and `permissions.read`).
//!
//! A rule names a file or a folder, and one for a folder covers everything
//! in it. It is an absolute path, a `~` path, or a path from the project's
//! folder, and `*`, `?`, `[...]` and `**` work as globs. Symlinks are
//! followed: a rule that asks or denies looks at the path as written and at
//! the file it leads to, and one that allows only at the file.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf, is_separator};

use globset::{GlobBuilder, GlobMatcher};

use super::{PermissionAction, strongest};
use crate::fsutil::{expand_tilde, normalize, real_path};

/// The characters that make a component of a rule a glob.
const GLOB: [char; 4] = ['*', '?', '[', '{'];

/// Checks that `rule` is a path a rule can cover.
///
/// # Errors
///
/// A sentence that says what is wrong with the rule.
pub fn check(rule: &str) -> Result<(), String> {
    if rule.trim().is_empty() {
        return Err("a rule must name a file or a folder".to_owned());
    }
    if Path::new(rule)
        .components()
        .any(|part| part == Component::ParentDir)
    {
        return Err(format!(
            "`{rule}` must not contain `..`; write a path in the project, or an absolute or `~` path"
        ));
    }
    glob(rule)
        .map(drop)
        .map_err(|e| format!("`{rule}` does not compile: {e}"))
}

/// Rules for files, anchored to one working directory.
#[derive(Debug)]
pub struct PathRules {
    root: PathBuf,
    rules: Vec<(GlobMatcher, PermissionAction)>,
}

impl PathRules {
    /// `rules` for a session that works in `workdir`. A rule that
    /// [`check`] refuses is left out.
    #[must_use]
    pub fn new(rules: &BTreeMap<String, PermissionAction>, workdir: &Path) -> Self {
        let root = workdir
            .canonicalize()
            .unwrap_or_else(|_| workdir.to_owned());
        let rules = rules
            .iter()
            .filter(|(rule, _)| check(rule).is_ok())
            .flat_map(|(rule, action)| {
                anchored(rule, *action, &root)
                    .into_iter()
                    .map(|matcher| (matcher, *action))
            })
            .collect();
        Self { root, rules }
    }

    /// Whether there is no rule at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// What the rules say about the file or folder a call names as `path`.
    /// Denying wins over asking, and asking over allowing. `None` when no
    /// rule covers it.
    #[must_use]
    pub fn judge(&self, path: &Path) -> Option<PermissionAction> {
        if self.is_empty() {
            return None;
        }
        let written = normalize(&self.root.join(expand_tilde(path)));
        let real = real_path(&written).ok();
        let written = self
            .action(&written)
            .filter(|action| *action != PermissionAction::Allow);
        strongest(
            written
                .into_iter()
                .chain(real.and_then(|real| self.action(&real))),
        )
    }

    /// As [`Self::judge`], for an absolute path without symlinks.
    #[must_use]
    pub fn action(&self, path: &Path) -> Option<PermissionAction> {
        strongest(
            self.rules
                .iter()
                .filter(|(matcher, _)| path.ancestors().any(|part| matcher.is_match(part)))
                .map(|(_, action)| *action),
        )
    }
}

/// The rule for the folder of the file `path`, or for `path` itself when it
/// is a folder. A file directly in the project's folder, in the home
/// directory or in the root is named itself, so the rule stays narrow.
#[must_use]
pub fn suggest(workdir: &Path, path: &Path) -> Option<String> {
    let root = workdir.canonicalize().ok()?;
    let real = real_path(&normalize(&root.join(expand_tilde(path)))).ok()?;
    let home = expand_tilde(Path::new("~")).canonicalize().ok();
    let wide = |dir: &Path| dir.parent().is_none() || dir == root || home.as_deref() == Some(dir);
    let covered = match real.parent() {
        Some(parent) if !real.is_dir() && !wide(parent) => parent,
        _ => real.as_path(),
    };
    let from_home = home.and_then(|home| covered.strip_prefix(home).ok());
    Some(match from_home {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => format!("~/{}", globset::escape(rest.to_str()?)),
        None => globset::escape(&plain(covered)?),
    })
}

/// The absolute `path` as people write it. Windows resolves a path to one
/// that starts with `\\?\`, and a rule would read that `?` as a glob.
fn plain(path: &Path) -> Option<String> {
    let text = path.to_str()?;
    Some(match text.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => text.strip_prefix(r"\\?\").unwrap_or(text).to_owned(),
    })
}

/// The patterns that `rule` matches as in a project at `root`: the rule as
/// written, and where it leads through symlinks. The project's own symlinks
/// never widen a rule that allows.
fn anchored(rule: &str, action: PermissionAction, root: &Path) -> Vec<GlobMatcher> {
    let expanded = expand_tilde(Path::new(rule));
    let mut folder = if expanded.is_absolute() {
        PathBuf::new()
    } else {
        root.to_owned()
    };
    let mut rest = PathBuf::new();
    for part in expanded
        .components()
        .filter(|part| *part != Component::CurDir)
    {
        let is_glob = part.as_os_str().to_string_lossy().contains(GLOB);
        if is_glob || !rest.as_os_str().is_empty() {
            rest.push(part);
        } else {
            folder.push(part);
        }
    }
    let mut folders = vec![folder.clone()];
    if (expanded.is_absolute() || action != PermissionAction::Allow)
        && let Ok(real) = real_path(&folder)
        && real != folder
    {
        folders.push(real);
    }
    folders
        .iter()
        .filter_map(|folder| {
            let folder = globset::escape(folder.to_str()?);
            let rest = rest.to_str()?;
            let pattern = if rest.is_empty() {
                folder
            } else {
                format!("{}/{rest}", folder.trim_end_matches(is_separator))
            };
            glob(&pattern).ok()
        })
        .collect()
}

fn glob(pattern: &str) -> Result<GlobMatcher, globset::Error> {
    let glob = GlobBuilder::new(pattern).literal_separator(true).build()?;
    Ok(glob.compile_matcher())
}

#[cfg(test)]
mod tests {
    use super::PermissionAction::{Allow, Ask, Deny};
    use super::*;

    fn rules(rules: &[(&str, PermissionAction)]) -> BTreeMap<String, PermissionAction> {
        rules
            .iter()
            .map(|(rule, action)| ((*rule).to_owned(), *action))
            .collect()
    }

    #[test]
    fn a_rule_covers_a_file_or_everything_in_a_folder() {
        let project = tempfile::tempdir().unwrap();
        let judge = |rule: &str, path: &str| {
            PathRules::new(&rules(&[(rule, Allow)]), project.path())
                .judge(Path::new(path))
                .is_some()
        };
        for (rule, path) in [
            ("docs", "docs/guide/a.md"),
            ("docs/", "docs"),
            ("./docs", "docs/a.md"),
            ("docs/**", "docs/guide/a.md"),
            ("docs/*.md", "docs/a.md"),
            ("**/*.lock", "a/b/c.lock"),
            ("*.toml", "a.toml"),
            (".", "anything/at/all"),
            ("/srv/shared", "/srv/shared/a/b"),
            ("docs", "src/../docs/a.md"),
        ] {
            assert!(judge(rule, path), "{rule} must cover {path}");
        }
        for (rule, path) in [
            ("docs", "docs2/a.md"),
            ("docs", "src/docs/a.md"),
            ("docs", "docs/../src/a.rs"),
            ("docs/*.md", "docs/guide/a.md"),
            ("*.toml", "crates/a.toml"),
            ("/srv/shared", "srv/shared/a"),
            (".", "/etc/passwd"),
        ] {
            assert!(!judge(rule, path), "{rule} must not cover {path}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_rule_covers_files_on_any_drive() {
        let project = tempfile::tempdir().unwrap();
        for (rule, path) in [
            (r"C:\**\*.pem", r"C:\keys\a.pem"),
            ("C:/**/*.pem", r"C:\keys\a.pem"),
            (r"C:\*.pem", r"C:\a.pem"),
            (r"C:\keys", r"C:\keys\a.pem"),
        ] {
            let set = PathRules::new(&rules(&[(rule, Deny)]), project.path());
            assert_eq!(set.judge(Path::new(path)), Some(Deny), "{rule}");
        }
        let windows = Path::new(r"C:\Windows\System32\drivers");
        let rule = suggest(project.path(), &windows.join("a.sys")).unwrap();
        assert_eq!(rule, windows.to_str().unwrap());
        let set = PathRules::new(&rules(&[(&rule, Allow)]), project.path());
        assert_eq!(set.judge(&windows.join("b.sys")), Some(Allow));
    }

    #[test]
    fn denying_wins_over_asking_and_asking_over_allowing() {
        let project = tempfile::tempdir().unwrap();
        let set = rules(&[("**", Allow), ("src", Ask), ("src/gen", Deny)]);
        let set = PathRules::new(&set, project.path());
        for (path, expected) in [("a", Allow), ("src/a", Ask), ("src/gen/a", Deny)] {
            assert_eq!(set.judge(Path::new(path)), Some(expected), "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_cannot_widen_what_is_allowed_or_get_around_what_is_denied() {
        use std::os::unix::fs::symlink;

        let project = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let at = |name: &str| project.path().join(name);
        std::fs::create_dir_all(at("secret")).unwrap();
        std::fs::create_dir_all(at("docs")).unwrap();
        symlink(outside.path(), at("docs/out")).unwrap();
        symlink(at("secret"), at("open")).unwrap();
        symlink(outside.path(), at("linked")).unwrap();

        let set = rules(&[("docs", Allow), ("linked", Allow), ("secret", Deny)]);
        let set = PathRules::new(&set, project.path());
        let judge = |path: &str| set.judge(Path::new(path));
        assert_eq!(judge("docs/a.md"), Some(Allow));
        assert_eq!(judge("docs/out/a.md"), None);
        assert_eq!(judge("linked/a.md"), None);
        assert_eq!(judge("open/a.md"), Some(Deny));

        let set = rules(&[("linked", Deny)]);
        let set = PathRules::new(&set, project.path());
        assert_eq!(set.judge(&outside.path().join("a.md")), Some(Deny));
    }

    #[test]
    fn a_suggested_rule_covers_the_folder_and_not_the_whole_project() {
        let project = tempfile::tempdir().unwrap();
        let folder = project.path().join("src/[id]");
        std::fs::create_dir_all(&folder).unwrap();
        for (path, sibling, other) in [
            ("src/[id]/a.rs", "src/[id]/b.rs", "src/i/a.rs"),
            ("top.rs", "top.rs", "other.rs"),
        ] {
            let rule = suggest(project.path(), Path::new(path)).unwrap();
            check(&rule).unwrap();
            let set = PathRules::new(&rules(&[(&rule, Allow)]), project.path());
            assert_eq!(set.judge(Path::new(path)), Some(Allow), "{rule}");
            assert_eq!(set.judge(Path::new(sibling)), Some(Allow), "{rule}");
            assert_eq!(set.judge(Path::new(other)), None, "{rule}");
        }
    }
}
