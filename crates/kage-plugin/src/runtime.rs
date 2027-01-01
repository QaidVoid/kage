//! The host state behind the packages of a project.
//!
//! [`PluginRuntime`] holds what packages contribute and what the host
//! shares with them: the command, key and hook registries, the keymap,
//! the options and highlights, the slots, and the queues a session
//! drains between turns. Its [`PackageHost`] runs the package code.
//! Render and input paths read this state under short locks and never
//! wait on a handler.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use kage_core::SessionId;
use kage_core::config::KeybindingsConfig;
use kage_core::highlight::HlSpec;
use kage_core::keymap::Keymap;
use kage_core::options::{OptionSource, OptionValue};
use kage_core::sync::lock;

use crate::api::{SharedHostLog, default_host_log};
use crate::error::PluginError;
use crate::highlight::{SharedHighlights, SharedThemeResolver};
use crate::host::{PackageHost, PackageSource, Paths, Tables};
use crate::invocation::drain_for;
use crate::keymap::{self, SharedKeymap};
use crate::lifecycle::{SharedCompactRequest, SharedUsage};
use crate::mcp::SharedMcpRestart;
use crate::messages::{PendingMessage, SharedPendingMessages};
use crate::notices::Notices;
use crate::options::{Options, SharedOptions};
use crate::registry::{Registry, SharedRegistry};
use crate::session_write::{SharedSessionEntries, SharedSwitchRequest, SwitchTarget};
use crate::sessions::{PendingSessionOp, SharedForkRequest, SharedSessionList, SharedSessionOps};
use crate::slots::{PackageSlots, Slots};
use crate::status::SharedStatus;

/// The state plugins and the host.share. See the module docs.
pub struct PluginRuntime {
    sink: SharedHostLog,
    notices: Notices,
    options: Options,
    keymap: SharedKeymap,
    desktop_keymap: Keymap,
    keymap_errors: Vec<String>,
    slots: Slots,
    registry: SharedRegistry,
    status: SharedStatus,
    mcp_restart: SharedMcpRestart,
    usage: SharedUsage,
    compact_request: SharedCompactRequest,
    session_list: SharedSessionList,
    session_entries: SharedSessionEntries,
    fork_request: SharedForkRequest,
    switch_request: SharedSwitchRequest,
    session_ops: SharedSessionOps,
    pending_messages: SharedPendingMessages,
    packages: Option<PackageHost>,
}

impl std::fmt::Debug for PluginRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginRuntime").finish_non_exhaustive()
    }
}

/// Builder for [`PluginRuntime`].
#[derive(Default)]
pub struct PluginRuntimeBuilder {
    sink: Option<SharedHostLog>,
    options: SharedOptions,
    themes: Option<SharedThemeResolver>,
    keybindings: KeybindingsConfig,
    slots: Slots,
    registry: Option<Registry>,
    packages: Vec<PackageSource>,
    previous: Option<Arc<PluginRuntime>>,
    paths: Paths,
    hidden_env: Vec<String>,
}

impl std::fmt::Debug for PluginRuntimeBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginRuntimeBuilder")
            .finish_non_exhaustive()
    }
}

impl PluginRuntimeBuilder {
    /// Send notifications and log lines to `sink` instead of stderr.
    #[must_use]
    pub fn sink(mut self, sink: SharedHostLog) -> Self {
        self.sink = Some(sink);
        self
    }

    /// Share `options`, seeded by the host, instead of a store holding
    /// the defaults.
    #[must_use]
    pub fn options(mut self, options: SharedOptions) -> Self {
        self.options = options;
        self
    }

    /// Resolve the `theme` option through `themes`. Without it the
    /// option takes any name and the highlight table keeps no base.
    #[must_use]
    pub fn themes(mut self, themes: SharedThemeResolver) -> Self {
        self.themes = Some(themes);
        self
    }

    /// Map the configured `keybindings` over the built-in keys.
    #[must_use]
    pub fn keybindings(mut self, keybindings: KeybindingsConfig) -> Self {
        self.keybindings = keybindings;
        self
    }

    /// Paint `slots` instead of the built-in specs.
    #[must_use]
    pub fn slots(mut self, slots: Slots) -> Self {
        self.slots = slots;
        self
    }

    /// Merge packages over `registry` instead of over the built-in
    /// actions and keys alone.
    #[must_use]
    pub fn registry(mut self, registry: Registry) -> Self {
        self.registry = Some(registry);
        self
    }

    /// Let packages work with the directories `paths` names.
    #[must_use]
    pub fn paths(mut self, paths: Paths) -> Self {
        self.paths = paths;
        self
    }

    /// Start the programs of packages without the environment variables
    /// these globs match, unless a package was granted one by name.
    #[must_use]
    pub fn hidden_env(mut self, globs: Vec<String>) -> Self {
        self.hidden_env = globs;
        self
    }

    /// Load `packages`, in order.
    #[must_use]
    pub fn packages(mut self, packages: Vec<PackageSource>) -> Self {
        self.packages = packages;
        self
    }

    /// Keep the version of a package that `previous` ran when its new one
    /// does not load.
    #[must_use]
    pub fn previous(mut self, previous: Option<Arc<PluginRuntime>>) -> Self {
        self.previous = previous;
        self
    }

    /// Build the runtime. Binding entries that cannot be applied are
    /// logged and kept in [`PluginRuntime::keymap_errors`].
    #[must_use]
    pub fn build(self) -> PluginRuntime {
        let sink = self.sink.unwrap_or_else(default_host_log);
        let notices = Notices::default();
        let options = Options {
            store: self.options,
            themes: self.themes,
            highlights: SharedHighlights::default(),
            sink: notices.recording(Arc::clone(&sink)),
        };
        options.load_theme();
        let leader = lock(&options.store)
            .get("leader")
            .and_then(OptionValue::as_str)
            .unwrap_or("\\")
            .to_owned();
        let registry = crate::registry::shared_registry();
        *lock(&registry) = self.registry.unwrap_or_else(Registry::builtin);
        let hooks = crate::hooks::shared_hook_registry();
        let status = crate::status::shared_status();
        let mcp_restart = crate::mcp::shared_mcp_restart();
        let packages = if self.packages.is_empty() {
            None
        } else {
            let tables = Tables {
                registry: Arc::clone(&registry),
                hooks,
                status: Arc::clone(&status),
                slots: self.slots.clone(),
                options: options.clone(),
                mcp_restarts: Arc::clone(&mcp_restart),
                paths: self.paths,
                hidden_env: self.hidden_env,
            };
            let previous = self.previous.as_deref().and_then(PluginRuntime::packages);
            PackageHost::load(&self.packages, tables, &leader, previous)
                .inspect_err(|error| {
                    let error = format!("packages: {error}");
                    lock(&options.sink).log(crate::api::LogLevel::Error, &error);
                })
                .ok()
        };
        let (keymap, keymap_errors, desktop_keymap) = {
            let registry = lock(&registry);
            let (keymap, errors) = keymap::build(&self.keybindings, &leader, &registry);
            let desktop = keymap::build_desktop(&self.keybindings, &leader, &registry);
            (keymap, errors, desktop)
        };
        for error in &keymap_errors {
            lock(&sink).log(crate::api::LogLevel::Error, error);
        }
        PluginRuntime {
            sink,
            notices,
            options,
            keymap: Arc::new(Mutex::new(keymap)),
            desktop_keymap,
            keymap_errors,
            slots: self.slots,
            registry,
            status,
            packages,
            mcp_restart,
            usage: crate::lifecycle::shared_usage(),
            compact_request: crate::lifecycle::shared_compact_request(),
            session_list: crate::sessions::shared_session_list(),
            session_entries: crate::session_write::shared_session_entries(),
            fork_request: crate::sessions::shared_fork_request(),
            switch_request: crate::session_write::shared_switch_request(),
            session_ops: crate::sessions::shared_session_ops(),
            pending_messages: crate::messages::shared_pending_messages(),
        }
    }
}

impl Default for PluginRuntime {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl PluginRuntime {
    /// Start building a runtime.
    #[must_use]
    pub fn builder() -> PluginRuntimeBuilder {
        PluginRuntimeBuilder::default()
    }

    /// The host log plugin output goes to.
    #[must_use]
    pub fn sink(&self) -> SharedHostLog {
        Arc::clone(&self.sink)
    }

    /// The option store. The host drains its queued changes with
    /// `take_changes` and applies them.
    #[must_use]
    pub fn options(&self) -> SharedOptions {
        Arc::clone(&self.options.store)
    }

    /// Take over what the packages of another runtime set: `options` with
    /// their values, the highlight styles over the theme, and the slots.
    /// A client calls this with what its host reports. An option or a
    /// style this runtime refuses is logged and left out.
    pub fn adopt(
        &self,
        options: Vec<(String, OptionValue)>,
        styles: BTreeMap<String, HlSpec>,
        slots: PackageSlots,
    ) {
        for (name, value) in options {
            if let Err(error) = self.options.set(&name, value, OptionSource::Package) {
                let error = format!("option `{name}` of a package: {error}");
                lock(&self.sink).log(crate::api::LogLevel::Warn, &error);
            }
        }
        let mut highlights = lock(&self.options.highlights);
        if *highlights.overrides() != styles {
            highlights.set_overrides(styles);
        }
        drop(highlights);
        self.slots.adopt(slots);
    }

    /// Set option `name` from the host UI, with source `runtime`, and
    /// fire `option_set` when it changed. A theme change replaces the
    /// base highlight groups.
    ///
    /// # Errors
    ///
    /// The option is unknown, the value is refused, or the theme does
    /// not load.
    pub fn set_option(&self, name: &str, value: OptionValue) -> Result<(), PluginError> {
        self.set_option_from(name, value, OptionSource::Runtime)
    }

    /// Like [`Self::set_option`], with the `source` the value came from.
    ///
    /// # Errors
    ///
    /// The option is unknown, the value is refused, or the theme does
    /// not load.
    pub fn set_option_from(
        &self,
        name: &str,
        value: OptionValue,
        source: OptionSource,
    ) -> Result<(), PluginError> {
        let change = self.options.set(name, value, source)?;
        if let (Some(change), Some(packages)) = (change, &self.packages) {
            packages.notify("option_set", &crate::options::event(&change), None);
        }
        Ok(())
    }

    /// The highlight table the host compiles its palette from.
    #[must_use]
    pub fn highlights(&self) -> SharedHighlights {
        Arc::clone(&self.options.highlights)
    }

    /// The keymap: the built-in keys with `keybindings` over them.
    #[must_use]
    pub fn keymap(&self) -> SharedKeymap {
        Arc::clone(&self.keymap)
    }

    /// The keys of the desktop app: its built-in keys, then those of the
    /// packages, then `keybindings`. It holds only single keys that the
    /// app can run.
    #[must_use]
    pub fn desktop_keymap(&self) -> &Keymap {
        &self.desktop_keymap
    }

    /// One message per `keybindings` entry that could not be applied.
    #[must_use]
    pub fn keymap_errors(&self) -> &[String] {
        &self.keymap_errors
    }

    /// The slot specs and the UI state the host reports.
    #[must_use]
    pub fn slots(&self) -> Slots {
        self.slots.clone()
    }

    /// A copy of the command and key registry.
    #[must_use]
    pub fn registered_registry(&self) -> Registry {
        lock(&self.registry).clone()
    }

    /// The loaded packages, or `None` when the project has none.
    #[must_use]
    pub fn packages(&self) -> Option<&PackageHost> {
        self.packages.as_ref()
    }

    /// Take the MCP restarts the current invocation's session asked for.
    #[must_use]
    pub fn take_mcp_restarts(&self) -> Vec<String> {
        drain_for(
            &mut lock(&self.mcp_restart),
            crate::Invocation::current().session,
        )
    }

    /// What packages told the user, and what went wrong in them.
    #[must_use]
    pub fn notices(&self) -> Notices {
        self.notices.clone()
    }

    /// The status-bar labels, by key.
    #[must_use]
    pub fn shared_status(&self) -> SharedStatus {
        Arc::clone(&self.status)
    }

    /// The token usage snapshot the host keeps current.
    #[must_use]
    pub fn shared_usage(&self) -> SharedUsage {
        Arc::clone(&self.usage)
    }

    /// The pending compaction request.
    #[must_use]
    pub fn shared_compact_request(&self) -> SharedCompactRequest {
        Arc::clone(&self.compact_request)
    }

    /// The session list the host keeps current.
    #[must_use]
    pub fn shared_session_list(&self) -> SharedSessionList {
        Arc::clone(&self.session_list)
    }

    /// The entries of the current session the host keeps current.
    #[must_use]
    pub fn shared_session_entries(&self) -> SharedSessionEntries {
        Arc::clone(&self.session_entries)
    }

    /// Replace the entries of the current session.
    pub fn set_session_entries(&self, entries: Vec<serde_json::Value>) {
        *lock(&self.session_entries) = entries;
    }

    /// The pending fork request.
    #[must_use]
    pub fn shared_fork_request(&self) -> SharedForkRequest {
        Arc::clone(&self.fork_request)
    }

    /// Take the pending fork request.
    #[must_use]
    pub fn take_fork_request(&self) -> Option<String> {
        lock(&self.fork_request).take()
    }

    /// The pending session switch.
    #[must_use]
    pub fn shared_switch_request(&self) -> SharedSwitchRequest {
        Arc::clone(&self.switch_request)
    }

    /// Take the pending session switch.
    #[must_use]
    pub fn take_switch_request(&self) -> Option<SwitchTarget> {
        lock(&self.switch_request).take()
    }

    /// The queue of session writes.
    #[must_use]
    pub fn shared_session_ops(&self) -> SharedSessionOps {
        Arc::clone(&self.session_ops)
    }

    /// Take every queued session write.
    #[must_use]
    pub fn take_pending_session_ops(&self) -> Vec<PendingSessionOp> {
        drain_for(&mut lock(&self.session_ops), None)
    }

    /// Take the session writes queued for `session` and those no
    /// session owns.
    #[must_use]
    pub fn take_pending_session_ops_for(&self, session: SessionId) -> Vec<PendingSessionOp> {
        drain_for(&mut lock(&self.session_ops), Some(session))
    }

    /// The queue of steering messages.
    #[must_use]
    pub fn shared_pending_messages(&self) -> SharedPendingMessages {
        Arc::clone(&self.pending_messages)
    }

    /// Take the steering messages queued for the current invocation's
    /// session.
    #[must_use]
    pub fn take_pending_messages(&self) -> Vec<PendingMessage> {
        drain_for(
            &mut lock(&self.pending_messages),
            crate::Invocation::current().session,
        )
    }
}

#[cfg(test)]
mod tests {
    use kage_core::keymap::{OWNER_CONFIG, OWNER_DEFAULTS, RhsData};

    use super::*;
    use crate::testing::recording_sink;

    #[test]
    fn a_bad_binding_is_reported_and_leaves_the_others_mapped() {
        let (recording, sink) = recording_sink();
        let mut keybindings = KeybindingsConfig::default();
        keybindings
            .bindings
            .insert("<F9>".to_owned(), "action:NoSuchAction".to_owned());
        keybindings
            .bindings
            .insert("<F10>".to_owned(), "help".to_owned());
        let runtime = PluginRuntime::builder()
            .sink(sink)
            .keybindings(keybindings)
            .build();

        assert_eq!(runtime.keymap_errors().len(), 1);
        assert!(runtime.keymap_errors()[0].contains("<F9>"));
        assert_eq!(recording.snapshot().logs.len(), 1);
        let keys = lock(&runtime.keymap()).to_data();
        assert!(keys.iter().any(|mapping| mapping.lhs == "<F10>"));
        assert!(keys.iter().any(|mapping| mapping.lhs == "<C-p>"));
    }

    #[test]
    fn the_desktop_and_the_terminal_each_take_the_bindings_they_can_run() {
        let mut keybindings = KeybindingsConfig::default();
        for (keys, value) in [
            ("ctrl+j", "action:OpenCommandPalette"),
            ("ctrl+o", "action:ToggleSidebar"),
            ("ctrl+b", "action:FoldAll"),
            ("ctrl+f", "<Nop>"),
            ("<C-x>n", "new"),
            ("x", "quit"),
        ] {
            keybindings
                .bindings
                .insert(keys.to_owned(), value.to_owned());
        }
        let runtime = PluginRuntime::builder().keybindings(keybindings).build();
        let shown = |keymap: &Keymap, lhs: &str| {
            let keys = keymap.to_data();
            let found = keys.iter().find(|mapping| mapping.lhs == lhs);
            found.map(|mapping| (mapping.rhs.clone(), mapping.owner.clone()))
        };
        let action = |name: &str, owner: &str| {
            let name = name.to_owned();
            Some((RhsData::Action { name, arg: None }, owner.to_owned()))
        };

        let desktop = runtime.desktop_keymap();
        let palette = action("OpenCommandPalette", OWNER_CONFIG);
        assert_eq!(shown(desktop, "<C-j>"), palette);
        assert_eq!(shown(desktop, "<C-k>"), None, "your key replaces it");
        assert_eq!(
            shown(desktop, "<C-b>"),
            action("ToggleWorkbench", OWNER_DEFAULTS)
        );
        assert_eq!(
            shown(desktop, "<C-f>"),
            action("BeginSearch", OWNER_DEFAULTS)
        );
        assert_eq!(shown(desktop, "x"), None, "it is typed into the prompt");

        let terminal = runtime.keymap();
        let terminal = lock(&terminal);
        assert_eq!(shown(&terminal, "<C-j>"), palette);
        assert_eq!(
            shown(&terminal, "<C-o>"),
            action("ToggleFold", OWNER_DEFAULTS)
        );
        assert!(runtime.keymap_errors().is_empty());
    }

    #[test]
    fn your_binding_takes_its_key_from_every_mode() {
        let mut keybindings = KeybindingsConfig::default();
        for (keys, value) in [("ctrl+x", "settings"), ("tab", "<Nop>")] {
            keybindings
                .bindings
                .insert(keys.to_owned(), value.to_owned());
        }
        let runtime = PluginRuntime::builder().keybindings(keybindings).build();
        let keys = lock(&runtime.keymap()).to_data();
        for lhs in ["<C-x>", "<Tab>"] {
            let owners: Vec<_> = keys
                .iter()
                .filter(|mapping| mapping.lhs == lhs)
                .map(|mapping| (mapping.mode.as_str(), mapping.owner.as_str()))
                .collect();
            assert_eq!(owners, [("g", "kage.config.stav")], "{lhs}");
        }
    }
}
