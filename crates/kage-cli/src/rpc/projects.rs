//! One plugin runtime per project, shared by every session the host runs
//! there.
//!
//! A project's runtime starts with the project's first session and stays
//! [`GRACE`] after the last one lets go, so reopening a session or
//! restarting a client does not reload every plugin. After the plugins or
//! the settings they load with changed, the next [`Projects::get`] loads a
//! fresh runtime, and the host moves the open sessions to it. Other
//! settings leave the plugins at work, with their timers and what they
//! show. While the config cannot be read, everything stays. A project with
//! nothing to load gets no runtime, for sessions and for the UI attach
//! alike. See [`has_plugin_content`].

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use kage_core::config::{Config, KeybindingsConfig, PluginsConfig};
use kage_core::options::{OPTIONS, OptionStore};
use kage_core::sync::lock;
use kage_plugin::{LogLevel, PluginRuntime, SharedHostLog, default_host_log};

use crate::engine::Commander;
use crate::engine::session_effects::EngineSessions;

/// How long a runtime no session holds is kept.
const GRACE: Duration = Duration::from_secs(60);
/// How long a project's stamp is trusted before it is read again.
const RECHECK: Duration = Duration::from_secs(1);

/// A hash of what a project loads from, by path, size and modification
/// time.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Stamp {
    /// Every file under the plugins directory.
    pub(super) plugins: u64,
    /// The user and project config files and the trust store.
    pub(super) config: u64,
}

/// What a runtime is loaded with. A change to it loads the plugins again.
#[derive(PartialEq)]
struct Inputs {
    /// [`Stamp::plugins`] as it was.
    files: u64,
    plugins: PluginsConfig,
    keybindings: KeybindingsConfig,
    hidden_env: Vec<String>,
}

impl Inputs {
    fn of(config: &Config, files: u64) -> Self {
        Self {
            files,
            plugins: config.plugins.clone(),
            keybindings: config.keybindings.clone(),
            hidden_env: crate::packages::shell(config).scrub_env,
        }
    }
}

struct Entry {
    /// `None` when the project has nothing to load.
    runtime: Option<Arc<PluginRuntime>>,
    inputs: Inputs,
    /// The options the config files set.
    options: OptionStore,
    stamp: Stamp,
    /// When the stamp was last found unchanged.
    checked: Instant,
    /// When the registry became the runtime's only holder.
    unused_since: Option<Instant>,
}

/// Builds the runtime of the project at a workdir from its config, in place
/// of the one it had.
type Loader = fn(&Path, &Config, &SharedHostLog, Option<Arc<PluginRuntime>>) -> Arc<PluginRuntime>;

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
    stamp: fn(&Path) -> Stamp,
    /// How long a stamp is trusted, [`RECHECK`] outside tests.
    recheck: Duration,
    /// Whether the project at a workdir has anything to load.
    has_content: fn(&Path, &Config) -> bool,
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
            stamp,
            recheck: RECHECK,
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
            .filter(|entry| entry.checked.elapsed() < self.recheck)
        {
            entry.unused_since = None;
            return entry.runtime.clone();
        }
        let stamp = (self.stamp)(&key);
        let unchanged = |entries: &mut HashMap<PathBuf, Entry>| {
            let entry = entries.get_mut(&key).filter(|entry| entry.stamp == stamp)?;
            entry.unused_since = None;
            entry.checked = Instant::now();
            Some(entry.runtime.clone())
        };
        if let Some(runtime) = unchanged(&mut lock(&self.entries)) {
            return runtime;
        }
        let _loading = lock(&self.loading);
        if let Some(runtime) = unchanged(&mut lock(&self.entries)) {
            return runtime;
        }
        let held = lock(&self.entries).remove(&key);
        let entry = self.load_entry(&key, stamp, held);
        let runtime = entry.runtime.clone();
        lock(&self.entries).insert(key, entry);
        runtime
    }

    /// The entry of the project at `workdir` after `held`, for the files
    /// `stamp` was taken of.
    fn load_entry(&self, workdir: &Path, stamp: Stamp, held: Option<Entry>) -> Entry {
        let kept = |entry: Entry| Entry {
            stamp,
            checked: Instant::now(),
            unused_since: None,
            ..entry
        };
        let (config, held) = match (Config::load_layered(workdir), held) {
            (Ok(config), held) => (config, held),
            (Err(e), Some(entry)) => {
                self.warn(&format!("plugins: {e}; the loaded ones stay in use"));
                return kept(entry);
            }
            (Err(e), None) => {
                self.warn(&format!("plugins: {e}; loading with the defaults"));
                (Config::default(), None)
            }
        };
        let (options, errors) = OptionStore::from_config(&config);
        let inputs = Inputs::of(&config, stamp.plugins);
        let held = match held {
            Some(entry) if entry.inputs == inputs => {
                for error in errors {
                    self.warn(&format!("config: {error}"));
                }
                if let Some(runtime) = &entry.runtime {
                    self.update_options(runtime, &entry.options, &options);
                }
                return kept(Entry { options, ..entry });
            }
            held => held,
        };
        let previous = held.as_ref().and_then(|entry| entry.runtime.clone());
        let runtime = (self.has_content)(workdir, &config)
            .then(|| (self.load)(workdir, &config, &self.sink, previous));
        if let (Some(runtime), Some(held)) = (&runtime, &held) {
            self.update_options(runtime, &held.options, &options);
        }
        if let (Some(packages), Some(engine)) = (
            runtime.as_deref().and_then(PluginRuntime::packages),
            self.engine.get(),
        ) {
            packages.attach_sessions(Box::new(EngineSessions(engine.clone())));
        }
        Entry {
            runtime,
            inputs,
            options,
            stamp,
            checked: Instant::now(),
            unused_since: None,
        }
    }

    /// Gives `runtime` the options that the config files set differently
    /// `before` and `now`. One a package or the user set meanwhile stays
    /// when the files still say the same about it.
    fn update_options(&self, runtime: &PluginRuntime, before: &OptionStore, now: &OptionStore) {
        for def in OPTIONS {
            let (Some(value), Some(source)) = (now.get(def.name), now.source(def.name)) else {
                continue;
            };
            if before.get(def.name) == Some(value) {
                continue;
            }
            if let Err(error) = runtime.set_option_from(def.name, value.clone(), source) {
                self.warn(&format!("config: {error}"));
            }
        }
    }

    fn warn(&self, message: &str) {
        lock(&self.sink).log(LogLevel::Warn, message);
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
    pub(super) fn with_hooks(load: Loader, has_content: fn(&Path, &Config) -> bool) -> Self {
        Self {
            load,
            has_content,
            ..Self::default()
        }
    }

    /// A registry that loads with `load` whenever `stamp` changes.
    #[cfg(test)]
    pub(super) fn following(load: Loader, stamp: fn(&Path) -> Stamp) -> Self {
        Self {
            load,
            stamp,
            recheck: Duration::ZERO,
            has_content: |_, _| true,
            ..Self::default()
        }
    }

    /// Drop the runtimes no session has held for [`GRACE`].
    pub(super) fn prune(&self) {
        self.prune_at(Instant::now());
    }

    fn prune_at(&self, now: Instant) {
        lock(&self.entries).retain(|_, entry| {
            if entry
                .runtime
                .as_ref()
                .is_some_and(|rt| Arc::strong_count(rt) > 1)
            {
                entry.unused_since = None;
                return true;
            }
            let since = *entry.unused_since.get_or_insert(now);
            now.duration_since(since) < GRACE
        });
    }
}

/// Builds the runtime of the project at `workdir` from its `config`.
pub(crate) fn load(
    workdir: &Path,
    config: &Config,
    sink: &SharedHostLog,
    previous: Option<Arc<PluginRuntime>>,
) -> Arc<PluginRuntime> {
    let (store, errors) = OptionStore::from_config(config);
    for error in errors {
        lock(sink).log(LogLevel::Warn, &format!("config: {error}"));
    }
    let sources = crate::plugins_dir()
        .map(|dir| crate::packages::sources(&dir, &config.plugins, sink))
        .unwrap_or_default();
    let packages = crate::plugins::Packages {
        sources,
        hidden_env: crate::packages::shell(config).scrub_env,
        previous,
    };
    crate::plugins::setup_user_runtime(
        config.keybindings.clone(),
        Arc::new(Mutex::new(store)),
        packages,
        Some(workdir),
        crate::packages::theme_dirs(&config.plugins),
        Arc::clone(sink),
    )
}

/// The stamp of the project at `workdir` as its files stand now.
fn stamp(workdir: &Path) -> Stamp {
    let hash = |files: &[PathBuf]| {
        let mut hasher = DefaultHasher::new();
        for path in files {
            let meta = std::fs::metadata(path).ok();
            path.hash(&mut hasher);
            meta.as_ref().map(std::fs::Metadata::len).hash(&mut hasher);
            meta.and_then(|meta| meta.modified().ok()).hash(&mut hasher);
        }
        hasher.finish()
    };
    let mut plugins = Vec::new();
    if let Ok(dir) = crate::plugins_dir() {
        walk(&dir, &mut plugins);
    }
    let mut config = Config::user_files();
    config.extend(kage_core::config::files::with_imports(
        &Config::project_path(workdir),
    ));
    config.extend(kage_core::trust::store_path());
    Stamp {
        plugins: hash(&plugins),
        config: hash(&config),
    }
}

/// Whether anything would load into the runtime of a project with
/// `config`: an entry under the plugins directory, or a `keybindings` table
/// that maps a chord. When none does, nothing a session consumes would
/// register in one, so no runtime is built. `keybindings` `leader` and
/// `timeoutlen` alone do not count: they only shape mappings.
fn has_plugin_content(_: &Path, config: &Config) -> bool {
    has_plugin_content_in(crate::plugins_dir().ok().as_deref(), &config.keybindings)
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
    !keybindings.bindings.is_empty() || plugins_dir.is_some_and(occupied)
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
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    /// A `keybindings` mapping loads a runtime, but a lone leader does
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
        let none = KeybindingsConfig::default();
        std::fs::write(empty.path().join(".DS_Store"), "").unwrap();
        assert!(!has_plugin_content_in(Some(empty.path()), &none));
        std::fs::write(empty.path().join("greet"), "").unwrap();
        assert!(has_plugin_content_in(Some(empty.path()), &none));
    }

    fn projects(stamp: fn(&Path) -> Stamp, load: Loader, content: bool) -> Projects {
        Projects {
            stamp,
            load,
            has_content: if content { |_, _| true } else { |_, _| false },
            ..Projects::default()
        }
    }

    fn empty(
        _: &Path,
        _: &Config,
        _: &SharedHostLog,
        _: Option<Arc<PluginRuntime>>,
    ) -> Arc<PluginRuntime> {
        Arc::default()
    }

    /// A project with nothing to load gets no runtime from `get`, whichever
    /// path asks, and the loader never runs.
    #[test]
    fn a_project_without_content_loads_no_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let projects = projects(
            |_| Stamp::default(),
            |_, _, _, _| panic!("nothing to load"),
            false,
        );
        assert!(projects.get(dir.path()).is_none());
    }

    /// Sessions in one project share its runtime, another project gets its
    /// own, and a runtime nothing holds goes after the grace period.
    #[test]
    fn a_project_runtime_is_shared_and_dropped_once_unused() {
        let one = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let projects = projects(|_| Stamp::default(), empty, true);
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

    /// A change to the plugins gives a fresh runtime. One to the config that
    /// the plugins do not load with, such as a saved approval, keeps the
    /// runtime, so their timers and badges stay.
    #[test]
    fn only_a_change_to_the_plugins_loads_them_again() {
        static PLUGINS: AtomicU64 = AtomicU64::new(0);
        static CONFIG: AtomicU64 = AtomicU64::new(0);
        let dir = tempfile::tempdir().unwrap();
        let now = |_: &Path| Stamp {
            plugins: PLUGINS.load(Ordering::SeqCst),
            config: CONFIG.load(Ordering::SeqCst),
        };
        let projects = Projects::following(empty, now);
        let get = || projects.get(dir.path()).unwrap();
        let open = get();
        CONFIG.store(1, Ordering::SeqCst);
        assert!(Arc::ptr_eq(&open, &get()));
        PLUGINS.store(1, Ordering::SeqCst);
        let fresh = get();
        assert!(!Arc::ptr_eq(&open, &fresh));
        assert!(Arc::ptr_eq(&fresh, &get()));
    }
}
