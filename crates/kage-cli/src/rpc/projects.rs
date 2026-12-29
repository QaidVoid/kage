//! One plugin runtime per project, shared by every session the host runs
//! there.
//!
//! A project's runtime starts with the project's first session and stays
//! [`GRACE`] after the last one lets go, so reopening a session or
//! restarting a client does not reload every plugin. A session that opens
//! after a plugin, the config or the project's trust changed gets a
//! freshly loaded runtime. Sessions already open keep theirs. A project
//! with nothing to load gets no runtime, for sessions and for the UI
//! attach alike. See [`has_plugin_content`].

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use kage_core::config::{Config, KeybindingsConfig};
use kage_core::options::OptionStore;
use kage_core::sync::lock;
use kage_plugin::{LogLevel, PluginRuntime, SharedHostLog, default_host_log};

use crate::engine::Commander;
use crate::engine::session_effects::EngineSessions;

/// How long a runtime no session holds is kept.
const GRACE: Duration = Duration::from_secs(60);
/// How long a project's fingerprint is trusted before it is read again.
const RECHECK: Duration = Duration::from_secs(1);

struct Entry {
    runtime: Arc<PluginRuntime>,
    /// What the runtime was loaded from; see [`fingerprint`].
    fingerprint: u64,
    /// When the fingerprint was last found unchanged.
    checked: Instant,
    /// When the registry became the runtime's only holder.
    unused_since: Option<Instant>,
}

/// Builds the runtime of the project at a workdir.
type Loader = fn(&Path, &SharedHostLog) -> Arc<PluginRuntime>;

/// The runtimes of the projects the host serves, by workdir.
pub(super) struct Projects {
    entries: Mutex<HashMap<PathBuf, Entry>>,
    /// Held while a runtime loads, so two sessions opening one project at
    /// once load its plugins once.
    loading: Mutex<()>,
    sink: SharedHostLog,
    /// The engine whose sessions packages act on.
    engine: OnceLock<Commander>,
    load: Loader,
    fingerprint: fn(&Path) -> u64,
    /// Whether the project at a workdir has anything to load.
    has_content: fn(&Path) -> bool,
}

impl Default for Projects {
    fn default() -> Self {
        Self::with_log(default_host_log())
    }
}

impl Projects {
    /// Creates a project registry whose runtime and diagnostics use `sink`.
    pub(super) fn with_log(sink: SharedHostLog) -> Self {
        Self {
            sink,
            engine: OnceLock::new(),
            entries: Mutex::default(),
            loading: Mutex::default(),
            load,
            fingerprint,
            has_content: has_plugin_content,
        }
    }

    /// The runtime of the project at `workdir`, loaded when the project has
    /// none or what it loads from changed. What it loads from is read at
    /// most every [`RECHECK`]. `None` when the project has no plugin
    /// content. Sessions then run without plugins.
    pub(super) fn get(&self, workdir: &Path) -> Option<Arc<PluginRuntime>> {
        self.prune();
        let key = workdir
            .canonicalize()
            .unwrap_or_else(|_| workdir.to_path_buf());
        if let Some(entry) = lock(&self.entries)
            .get_mut(&key)
            .filter(|entry| entry.checked.elapsed() < RECHECK)
        {
            entry.unused_since = None;
            return Some(Arc::clone(&entry.runtime));
        }
        let fingerprint = (self.fingerprint)(&key);
        let current = |entries: &mut HashMap<PathBuf, Entry>| {
            let entry = entries
                .get_mut(&key)
                .filter(|entry| entry.fingerprint == fingerprint)?;
            entry.unused_since = None;
            entry.checked = Instant::now();
            Some(Arc::clone(&entry.runtime))
        };
        if let Some(runtime) = current(&mut lock(&self.entries)) {
            return Some(runtime);
        }
        let _loading = lock(&self.loading);
        if let Some(runtime) = current(&mut lock(&self.entries)) {
            return Some(runtime);
        }
        if !(self.has_content)(&key) {
            return None;
        }
        let runtime = (self.load)(&key, &self.sink);
        if let (Some(packages), Some(engine)) = (runtime.packages(), self.engine.get()) {
            packages.attach_sessions(Box::new(EngineSessions(engine.clone())));
        }
        lock(&self.entries).insert(
            key,
            Entry {
                runtime: Arc::clone(&runtime),
                fingerprint,
                checked: Instant::now(),
                unused_since: None,
            },
        );
        Some(runtime)
    }

    /// Let packages act on the sessions of `engine`.
    pub(super) fn attach_engine(&self, engine: Commander) {
        let _ = self.engine.set(engine);
    }

    /// The sink used by project runtimes and session setup diagnostics.
    pub(super) fn sink(&self) -> &SharedHostLog {
        &self.sink
    }

    /// A registry that loads with `load` where `has_content` allows.
    #[cfg(test)]
    pub(super) fn with_hooks(load: Loader, has_content: fn(&Path) -> bool) -> Self {
        Self {
            load,
            has_content,
            ..Self::default()
        }
    }

    /// Drop the runtimes no session has held for [`GRACE`].
    pub(super) fn prune(&self) {
        self.prune_at(Instant::now());
    }

    fn prune_at(&self, now: Instant) {
        lock(&self.entries).retain(|_, entry| {
            if Arc::strong_count(&entry.runtime) > 1 {
                entry.unused_since = None;
                return true;
            }
            let since = *entry.unused_since.get_or_insert(now);
            now.duration_since(since) < GRACE
        });
    }
}

/// Builds the runtime of the project at `workdir` from its config.
pub(crate) fn load(workdir: &Path, sink: &SharedHostLog) -> Arc<PluginRuntime> {
    let config = Config::load_layered(workdir).unwrap_or_else(|e| {
        lock(sink).log(
            LogLevel::Warn,
            &format!("plugins: {e}; loading with the defaults"),
        );
        Config::default()
    });
    let (store, errors) = OptionStore::from_config(&config);
    for err in errors {
        lock(sink).log(LogLevel::Warn, &format!("config: {err}"));
    }
    let packages = crate::plugins_dir()
        .map(|dir| crate::packages::sources(&dir, &config.plugins, sink))
        .unwrap_or_default();
    crate::plugins::setup_user_runtime(
        config.keybindings,
        Arc::new(Mutex::new(store)),
        packages,
        Arc::clone(sink),
    )
}

/// A hash of what a project's runtime loads from: every file under the
/// plugins directory, the user and project config files and the trust
/// store, by path, size and modification time.
fn fingerprint(workdir: &Path) -> u64 {
    let mut hasher = DefaultHasher::new();
    let mut add = |path: &Path| {
        let meta = std::fs::metadata(path).ok();
        path.hash(&mut hasher);
        meta.as_ref().map(std::fs::Metadata::len).hash(&mut hasher);
        meta.and_then(|meta| meta.modified().ok()).hash(&mut hasher);
    };
    let mut files = Vec::new();
    if let Ok(dir) = crate::plugins_dir() {
        walk(&dir, &mut files);
    }
    files.extend(Config::default_path());
    files.push(Config::project_path(workdir));
    files.extend(Config::state_dir().map(|dir| dir.join("trust.json")));
    for file in &files {
        add(file);
    }
    hasher.finish()
}

/// Whether anything would load into the runtime of the project at
/// `workdir`: an entry under the plugins directory, or a `[keybindings]`
/// table that maps a chord or carries keys the loader reports. When none does,
/// nothing a session consumes would register in one, so no runtime is
/// built. `[keybindings]` `leader` and `timeoutlen` alone do not count:
/// they only shape mappings.
pub(super) fn has_plugin_content(workdir: &Path) -> bool {
    let keybindings = Config::load_layered(workdir)
        .map(|config| config.keybindings)
        .unwrap_or_default();
    has_plugin_content_in(crate::plugins_dir().ok().as_deref(), &keybindings)
}

/// [`has_plugin_content`] over given directories and keybindings, so
/// tests need no environment isolation.
fn has_plugin_content_in(plugins_dir: Option<&Path>, keybindings: &KeybindingsConfig) -> bool {
    let occupied = |dir: &Path| {
        std::fs::read_dir(dir).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        })
    };
    !keybindings.bindings.is_empty()
        || !keybindings.unknown.is_empty()
        || plugins_dir.is_some_and(occupied)
}

/// Collect every file under `dir`, at most a few thousand, in a stable
/// order.
fn walk(dir: &Path, files: &mut Vec<PathBuf>) {
    const LIMIT: usize = 4096;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        if files.len() >= LIMIT {
            return;
        }
        if path.is_dir() {
            walk(&path, files);
        } else {
            files.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `[keybindings]` mapping loads a runtime, but a lone leader does
    /// not, and a stray dotfile does not make a directory occupied.
    #[test]
    fn keybindings_count_and_dotfiles_do_not() {
        let mut keys = KeybindingsConfig::default();
        let empty = tempfile::tempdir().unwrap();
        assert!(!has_plugin_content_in(None, &keys));
        keys.leader = ",".to_owned();
        assert!(!has_plugin_content_in(None, &keys));
        keys.bindings.insert("<leader>x".into(), "quit".into());
        assert!(has_plugin_content_in(None, &keys));
        let stray = KeybindingsConfig {
            unknown: [("<leader>y".to_owned(), serde_json::json!("quit"))].into(),
            ..KeybindingsConfig::default()
        };
        assert!(has_plugin_content_in(None, &stray));

        let none = KeybindingsConfig::default();
        std::fs::write(empty.path().join(".DS_Store"), "").unwrap();
        assert!(!has_plugin_content_in(Some(empty.path()), &none));
        std::fs::write(empty.path().join("greet"), "").unwrap();
        assert!(has_plugin_content_in(Some(empty.path()), &none));
    }

    fn projects(fingerprint: fn(&Path) -> u64, load: Loader, content: bool) -> Projects {
        Projects {
            fingerprint,
            load,
            has_content: if content { |_| true } else { |_| false },
            ..Projects::default()
        }
    }

    fn empty(_: &Path, _: &SharedHostLog) -> Arc<PluginRuntime> {
        Arc::default()
    }

    /// A project with nothing to load gets no runtime from `get`, whichever
    /// path asks, and the loader never runs.
    #[test]
    fn a_project_without_content_loads_no_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let projects = projects(|_| 0, |_, _| panic!("nothing to load"), false);
        assert!(projects.get(dir.path()).is_none());
    }

    /// Sessions in one project share its runtime, another project gets its
    /// own, and a runtime nothing holds goes after the grace period.
    #[test]
    fn a_project_runtime_is_shared_and_dropped_once_unused() {
        let one = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let projects = projects(|_| 0, empty, true);
        let first = projects.get(one.path()).unwrap();
        assert!(Arc::ptr_eq(&first, &projects.get(one.path()).unwrap()));
        let elsewhere = projects.get(other.path()).unwrap();
        assert!(!Arc::ptr_eq(&first, &elsewhere));
        let count = || lock(&projects.entries).len();
        assert_eq!(count(), 2);

        projects.prune_at(Instant::now() + GRACE + Duration::from_secs(1));
        assert_eq!(count(), 2, "runtimes a session holds stay");
        drop((first, elsewhere));
        projects.prune();
        assert_eq!(count(), 2, "unused runtimes stay for the grace period");
        projects.prune_at(Instant::now() + GRACE + Duration::from_secs(1));
        assert_eq!(count(), 0);
    }

    /// A change to what a project's runtime loads from gives the next
    /// session a fresh runtime, while sessions already open keep theirs.
    #[test]
    fn a_changed_project_loads_again_for_the_next_session() {
        static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = tempfile::tempdir().unwrap();
        let projects = projects(
            |_| GENERATION.load(std::sync::atomic::Ordering::SeqCst),
            empty,
            true,
        );
        let get = || projects.get(dir.path()).unwrap();
        let open = get();
        assert!(Arc::ptr_eq(&open, &get()));
        GENERATION.store(1, std::sync::atomic::Ordering::SeqCst);
        let key = dir.path().canonicalize().unwrap();
        lock(&projects.entries).get_mut(&key).unwrap().checked =
            Instant::now().checked_sub(RECHECK).unwrap();
        let fresh = get();
        assert!(!Arc::ptr_eq(&open, &fresh));
        assert!(Arc::ptr_eq(&fresh, &get()));
    }
}
