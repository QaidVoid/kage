//! Detect plugin and user config changes between turn boundaries.
//!
//! [`PluginWatcher`] uses the `notify` crate's recommended OS-level
//! watcher (`inotify` on Linux, `FSEvents` on macOS, `ReadDirectoryChangesW`
//! on Windows) so changes are observed instantly and atomic-rename writes
//! are picked up reliably. The host calls [`PluginWatcher::poll`] at safe
//! points (typically the start of a new turn). If anything changed since
//! the last poll, the caller drives a reload through
//! [`crate::PluginRuntime::reload_all`].

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use notify::event::ModifyKind;
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::error::PluginError;

/// Filesystem watcher that flips a flag whenever a watched file is
/// added, modified, or removed: a script directly in the plugins
/// directory, a package directory there, a `*.lua` file or `plugin.toml`
/// anywhere inside one, the user `init.lua`, or a `*.lua` file anywhere
/// under the user `lua/` directory. A checked theme document directly
/// under the user `themes` directory counts too. Entries whose name
/// starts with `.` are ignored, so a package staged there reloads only
/// once it is renamed into place.
pub struct PluginWatcher {
    scope: Scope,
    dirty: Arc<AtomicBool>,
    /// Watched directories that did not exist when the watcher started.
    /// [`PluginWatcher::poll`] retries them and starts watching each
    /// one the moment it appears.
    pending: Mutex<Vec<PendingRoot>>,
    // The watcher's worker thread is owned by this field; dropping it
    // stops the thread. Behind a mutex so a poll can attach a watch
    // for a directory that appeared after startup.
    watcher: Mutex<RecommendedWatcher>,
}

impl std::fmt::Debug for PluginWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginWatcher")
            .field("scope", &self.scope)
            .field("dirty", &self.dirty.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// Paths whose changes count.
#[derive(Clone, Debug, Default)]
struct Scope {
    plugins: Option<PathBuf>,
    init: Option<PathBuf>,
    modules: Option<PathBuf>,
    themes: Option<PathBuf>,
}

impl Scope {
    fn matches(&self, kind: EventKind, path: &Path) -> bool {
        let lua = path.extension().is_some_and(|ext| ext == "lua");
        self.init.as_deref() == Some(path)
            || self
                .plugins
                .as_deref()
                .is_some_and(|dir| in_plugins(dir, path, lua, kind))
            || lua
                && self
                    .modules
                    .as_deref()
                    .is_some_and(|dir| path.starts_with(dir))
            || self
                .themes
                .as_deref()
                .is_some_and(|dir| in_themes(dir, path))
    }
}

/// Whether `path` under the plugins directory `dir` belongs to a plugin:
/// a script, a package directory, a manifest, or a Lua file inside a
/// directory that holds one.
fn in_plugins(dir: &Path, path: &Path, lua: bool, kind: EventKind) -> bool {
    let Ok(rest) = path.strip_prefix(dir) else {
        return false;
    };
    let mut parts = rest.components();
    let Some(top) = parts.next() else {
        return false;
    };
    if top.as_os_str().as_encoded_bytes().starts_with(b".") {
        return false;
    }
    if parts.clone().next().is_none() {
        // A package directory counts when it appears, goes, or is
        // renamed. Windows also reports it changed whenever a file in
        // it is written, which that file's own event already decides.
        let touched = matches!(
            kind,
            EventKind::Modify(ModifyKind::Any | ModifyKind::Data(_) | ModifyKind::Metadata(_))
        );
        return lua || path.extension().is_none() && !touched;
    }
    let manifest = crate::package::MANIFEST;
    path.file_name().is_some_and(|name| name == manifest)
        || lua && dir.join(top).join(manifest).is_file()
}

/// Whether `path` under the checked themes directory `dir` counts: the
/// directory's own events decide nothing, a `.theme.stav` document
/// directly inside it counts, and anything deeper does not. Dot
/// entries never count.
fn in_themes(dir: &Path, path: &Path) -> bool {
    let Ok(rest) = path.strip_prefix(dir) else {
        return false;
    };
    let mut parts = rest.components();
    let Some(top) = parts.next() else {
        return false;
    };
    if top.as_os_str().as_encoded_bytes().starts_with(b".") || parts.next().is_some() {
        return false;
    }
    path.is_file()
        && path
            .file_name()
            .is_some_and(|name| name.as_encoded_bytes().ends_with(b".theme.stav"))
}

/// A watched directory that did not exist at startup.
struct PendingRoot {
    dir: PathBuf,
    recursive: bool,
}

impl PendingRoot {
    /// Whether the directory appeared and holds relevant content: any
    /// entry outside a dot directory for a plugins root, a checked
    /// theme document for the themes root. An empty directory starts
    /// being watched without flipping the flag, because there is
    /// nothing in it to reload.
    fn appeared_with_content(&self, themes: Option<&Path>) -> bool {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return false;
        };
        let visible = entries
            .flatten()
            .filter(|entry| !entry.file_name().as_encoded_bytes().starts_with(b"."))
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        if themes == Some(self.dir.as_path()) {
            visible.iter().any(|path| in_themes(&self.dir, path))
        } else {
            !visible.is_empty()
        }
    }
}

impl PluginWatcher {
    /// Begin watching the plugins directory `dir`, package directories
    /// included. Returns an error if the OS watcher could not start
    /// (permission denied, dir does not exist, etc.).
    ///
    /// # Errors
    ///
    /// Returns a not-found error when `dir` does not exist, or the
    /// watcher start or watch error.
    pub fn new(dir: PathBuf) -> Result<Self, PluginError> {
        let dir = canonical(dir);
        if !dir.is_dir() {
            return Err(PluginError::Io {
                path: dir.clone(),
                source: std::io::Error::from(std::io::ErrorKind::NotFound),
            });
        }
        let scope = Scope {
            plugins: Some(dir.clone()),
            ..Scope::default()
        };
        Self::start(scope, &[(dir, true)])
    }

    /// Watch the plugins directory, when given, plus the trusted user
    /// config in `user_dir`: its `init.lua`, its `lua/` directory and
    /// its checked `themes/` directory. `user_dir` is watched
    /// recursively as a whole, so a `lua/` directory created later is
    /// seen. The plugins and themes directories are watched when they
    /// exist; when they do not, [`PluginWatcher::poll`] starts
    /// watching each one the moment it is created. Dot-named
    /// directories are never watched.
    pub fn for_config(
        plugins_dir: Option<PathBuf>,
        user_dir: Option<PathBuf>,
    ) -> Result<Self, PluginError> {
        let plugins_dir = plugins_dir.map(canonical);
        let user_dir = user_dir.map(canonical);
        let modules = user_dir.as_ref().map(|dir| dir.join("lua"));
        let themes = user_dir.as_ref().map(|dir| dir.join("themes"));
        let scope = Scope {
            plugins: plugins_dir.clone(),
            init: user_dir.as_ref().map(|dir| dir.join("init.lua")),
            modules,
            themes: themes.clone(),
        };
        let plugins_root = plugins_dir.filter(|dir| {
            !user_dir
                .as_deref()
                .is_some_and(|user| dir.starts_with(user))
        });
        let roots: Vec<(PathBuf, bool)> = [
            plugins_root.map(|dir| (dir, true)),
            themes.map(|dir| (dir, false)),
            user_dir.map(|dir| (dir, true)),
        ]
        .into_iter()
        .flatten()
        .collect();
        Self::start(scope, &roots)
    }

    fn start(scope: Scope, roots: &[(PathBuf, bool)]) -> Result<Self, PluginError> {
        let dirty = Arc::new(AtomicBool::new(false));
        let dirty_for_handler = Arc::clone(&dirty);
        let filter = scope.clone();
        let io_error = |path: &Path, err: notify::Error| PluginError::Io {
            path: path.to_path_buf(),
            source: std::io::Error::other(err.to_string()),
        };
        let mut watcher = RecommendedWatcher::new(
            move |res: notify::Result<Event>| {
                let Ok(event) = res else { return };
                if is_meaningful_kind(event.kind)
                    && event.paths.iter().any(|p| filter.matches(event.kind, p))
                {
                    dirty_for_handler.store(true, Ordering::Relaxed);
                }
            },
            Config::default(),
        )
        .map_err(|err| io_error(Path::new(""), err))?;
        let mut pending = Vec::new();
        for (dir, recursive) in roots {
            let mode = recursive.then_some(RecursiveMode::Recursive);
            match watcher.watch(dir, mode.unwrap_or(RecursiveMode::NonRecursive)) {
                Ok(()) => {}
                // A not-yet-existing directory is retried by `poll`.
                Err(_) if !dir.exists() => pending.push(PendingRoot {
                    dir: dir.clone(),
                    recursive: *recursive,
                }),
                Err(err) => return Err(io_error(dir, err)),
            }
        }
        Ok(Self {
            scope,
            dirty,
            pending: Mutex::new(pending),
            watcher: Mutex::new(watcher),
        })
    }

    /// Return whether any watched change has been observed since the
    /// last poll, then reset the flag. Also starts watching any
    /// watched directory that was missing at startup and has since
    /// been created. The flag flips for such a directory only when it
    /// already holds relevant content, and never for a dot directory.
    /// Cheap to call: an atomic swap plus, until nothing is pending, a
    /// directory existence check.
    #[must_use]
    pub fn poll(&self) -> bool {
        self.watch_pending();
        self.dirty.swap(false, Ordering::Relaxed)
    }

    /// Start watching pending directories that have appeared, flipping
    /// the dirty flag for the ones that already hold relevant content.
    fn watch_pending(&self) {
        let Ok(mut pending) = self.pending.lock() else {
            return;
        };
        if pending.iter().all(|root| !root.dir.is_dir()) {
            return;
        }
        let Ok(mut watcher) = self.watcher.lock() else {
            return;
        };
        pending.retain(|root| {
            if !root.dir.is_dir() {
                return true;
            }
            let mode = if root.recursive {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            match watcher.watch(&root.dir, mode) {
                Ok(()) => {
                    if root.appeared_with_content(self.scope.themes.as_deref()) {
                        self.dirty.store(true, Ordering::Relaxed);
                    }
                    false
                }
                // A vanished race or a backend limit: retry next poll.
                Err(_) => true,
            }
        });
    }
}

/// Canonicalize `dir` when it exists, so event paths from backends that
/// report resolved paths still match. A missing dir is kept as given.
fn canonical(dir: PathBuf) -> PathBuf {
    dir.canonicalize().unwrap_or(dir)
}

fn is_meaningful_kind(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    )
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    use tempfile::tempdir;

    use super::*;
    use crate::test_support::wait_until;

    /// Wait up to `timeout` for the watcher to flip dirty. Returns the
    /// final value the watcher reported. The OS-level events propagate
    /// asynchronously; a short window is needed even on Linux inotify.
    fn wait_for_change(w: &PluginWatcher, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if w.poll() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn detects_new_lua_file() {
        let dir = tempdir().unwrap();
        let w = PluginWatcher::new(dir.path().to_path_buf()).unwrap();
        fs::write(dir.path().join("a.lua"), "-- hi").unwrap();
        assert!(wait_for_change(&w, Duration::from_secs(2)));
    }

    #[test]
    fn detects_modification_via_overwrite() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.lua"), "v1").unwrap();
        let w = PluginWatcher::new(dir.path().to_path_buf()).unwrap();
        // Drain any spurious initial-event the watcher might emit while
        // settling the watch.
        let _ = wait_for_change(&w, Duration::from_millis(50));
        fs::write(dir.path().join("a.lua"), "v2").unwrap();
        assert!(wait_for_change(&w, Duration::from_secs(2)));
    }

    #[test]
    fn detects_deletion() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.lua"), "x").unwrap();
        let w = PluginWatcher::new(dir.path().to_path_buf()).unwrap();
        let _ = wait_for_change(&w, Duration::from_millis(50));
        fs::remove_file(dir.path().join("a.lua")).unwrap();
        assert!(wait_for_change(&w, Duration::from_secs(2)));
    }

    #[test]
    fn ignores_non_lua_files() {
        let dir = tempdir().unwrap();
        let w = PluginWatcher::new(dir.path().to_path_buf()).unwrap();
        fs::write(dir.path().join("notes.txt"), "y").unwrap();
        // Wait the same window we'd allow for a real event; if we don't
        // see one, the filter is doing its job.
        assert!(!wait_for_change(&w, Duration::from_millis(300)));
    }

    #[test]
    fn errors_on_missing_directory() {
        let res = PluginWatcher::new(PathBuf::from("/nonexistent/here"));
        assert!(res.is_err());
    }

    #[test]
    fn detects_user_init_and_nested_modules() {
        let user = tempdir().unwrap();
        fs::create_dir_all(user.path().join("lua/a")).unwrap();
        let w = PluginWatcher::for_config(None, Some(user.path().to_path_buf())).unwrap();
        let _ = wait_for_change(&w, Duration::from_millis(50));
        fs::write(user.path().join("lua/a/b.lua"), "return 1").unwrap();
        assert!(wait_for_change(&w, Duration::from_secs(2)));
        fs::write(user.path().join("init.lua"), "-- hi").unwrap();
        assert!(wait_for_change(&w, Duration::from_secs(2)));
        sleep(Duration::from_millis(200));
        let _ = w.poll();
        fs::write(user.path().join("other.lua"), "-- not init").unwrap();
        fs::write(user.path().join("lua/a/notes.txt"), "x").unwrap();
        assert!(!wait_for_change(&w, Duration::from_millis(300)));
    }

    #[test]
    fn detects_modules_in_a_lua_dir_created_later() {
        let user = tempdir().unwrap();
        let w = PluginWatcher::for_config(None, Some(user.path().to_path_buf())).unwrap();
        fs::create_dir(user.path().join("lua")).unwrap();
        wait_until(|| {
            fs::write(user.path().join("lua/x.lua"), "return 1").unwrap();
            w.poll()
        });
    }

    #[test]
    fn detects_plugins_inside_the_user_dir() {
        let user = tempdir().unwrap();
        let plugins = user.path().join("plugins");
        fs::create_dir(&plugins).unwrap();
        let w = PluginWatcher::for_config(Some(plugins.clone()), Some(user.path().to_path_buf()))
            .unwrap();
        let _ = wait_for_change(&w, Duration::from_millis(50));
        fs::write(plugins.join("p.lua"), "-- hi").unwrap();
        assert!(wait_for_change(&w, Duration::from_secs(2)));
        sleep(Duration::from_millis(200));
        let _ = w.poll();
        fs::create_dir(plugins.join("nested")).unwrap();
        sleep(Duration::from_millis(200));
        let _ = w.poll();
        fs::write(plugins.join("nested/q.lua"), "-- nested").unwrap();
        assert!(!wait_for_change(&w, Duration::from_millis(300)));
    }

    #[test]
    fn detects_changes_inside_a_package() {
        let dir = tempdir().unwrap();
        let pkg = dir.path().join("p");
        fs::create_dir_all(pkg.join("lua/p")).unwrap();
        fs::write(pkg.join("plugin.toml"), "").unwrap();
        let w = PluginWatcher::new(dir.path().to_path_buf()).unwrap();
        let _ = wait_for_change(&w, Duration::from_millis(50));
        fs::write(pkg.join("lua/p/m.lua"), "return 1").unwrap();
        assert!(wait_for_change(&w, Duration::from_secs(2)));
        sleep(Duration::from_millis(200));
        let _ = w.poll();
        fs::write(pkg.join("README.md"), "docs").unwrap();
        assert!(!wait_for_change(&w, Duration::from_millis(300)));
    }

    #[test]
    fn ignores_a_package_staged_in_a_dot_dir_until_renamed() {
        let dir = tempdir().unwrap();
        let w = PluginWatcher::new(dir.path().to_path_buf()).unwrap();
        let _ = wait_for_change(&w, Duration::from_millis(50));
        let staged = dir.path().join(".p.tmp");
        fs::create_dir_all(staged.join("lua")).unwrap();
        fs::write(staged.join("plugin.toml"), "").unwrap();
        fs::write(staged.join("init.lua"), "").unwrap();
        assert!(!wait_for_change(&w, Duration::from_millis(300)));
        fs::rename(&staged, dir.path().join("p")).unwrap();
        assert!(wait_for_change(&w, Duration::from_secs(2)));
    }

    #[test]
    fn config_watch_skips_missing_dirs() {
        let user = tempdir().unwrap();
        let w = PluginWatcher::for_config(
            Some(user.path().join("plugins")),
            Some(user.path().to_path_buf()),
        )
        .unwrap();
        fs::write(user.path().join("init.lua"), "-- hi").unwrap();
        assert!(wait_for_change(&w, Duration::from_secs(2)));
    }

    #[test]
    fn a_themes_directory_created_after_startup_starts_being_watched() {
        let user = tempdir().unwrap();
        let w = PluginWatcher::for_config(None, Some(user.path().to_path_buf())).unwrap();
        let _ = wait_for_change(&w, Duration::from_millis(50));
        // The directory appears without content: watched, but nothing
        // to reload, so the flag stays down.
        fs::create_dir(user.path().join("themes")).unwrap();
        fs::write(user.path().join("themes/notes.txt"), "not a theme").unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(!w.poll(), "an empty themes directory is not content");
        fs::write(user.path().join("themes/ember.theme.stav"), "groups = {}").unwrap();
        assert!(wait_for_change(&w, Duration::from_secs(2)));
        sleep(Duration::from_millis(200));
        let _ = w.poll();
        fs::write(user.path().join("themes/other.toml"), "").unwrap();
        assert!(!wait_for_change(&w, Duration::from_millis(300)));
    }

    #[test]
    fn a_plugins_directory_created_after_startup_flips_only_for_real_content() {
        let user = tempdir().unwrap();
        let w = PluginWatcher::for_config(
            Some(user.path().join("plugins")),
            Some(user.path().to_path_buf()),
        )
        .unwrap();
        let _ = wait_for_change(&w, Duration::from_millis(50));
        fs::create_dir(user.path().join("plugins")).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(!w.poll(), "an empty plugins directory is not content");
        fs::write(user.path().join("plugins/p.lua"), "-- hi").unwrap();
        assert!(wait_for_change(&w, Duration::from_secs(2)));
    }

    #[test]
    fn a_themes_directory_that_appears_with_content_flips_at_once() {
        let user = tempdir().unwrap();
        let w = PluginWatcher::for_config(None, Some(user.path().to_path_buf())).unwrap();
        let _ = wait_for_change(&w, Duration::from_millis(50));
        fs::create_dir(user.path().join("themes")).unwrap();
        fs::write(user.path().join("themes/ember.theme.stav"), "groups = {}").unwrap();
        // The poll that first sees the new directory reports its
        // content, even though the watch itself starts too late for
        // the file's own event.
        assert!(wait_for_change(&w, Duration::from_secs(2)));
    }

    #[test]
    fn a_dot_named_themes_directory_stays_ignored() {
        let user = tempdir().unwrap();
        let w = PluginWatcher::for_config(None, Some(user.path().to_path_buf())).unwrap();
        let _ = wait_for_change(&w, Duration::from_millis(50));
        fs::create_dir(user.path().join(".themes")).unwrap();
        fs::write(user.path().join(".themes/ember.theme.stav"), "groups = {}").unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let _ = w.poll();
        fs::write(user.path().join(".themes/dawn.theme.stav"), "groups = {}").unwrap();
        assert!(!wait_for_change(&w, Duration::from_millis(300)));
    }
}
