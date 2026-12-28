//! Discover and execute the plugins in a directory.
//!
//! [`load_all`] first evaluates the embedded `_defaults.lua` in its own
//! environment, then every plugin [`crate::package::discover`] finds in
//! the plugins directory (a `<name>.lua` script or a `<name>/` package),
//! in file-name order, then applies the `[keybindings]` table from
//! `config.toml` (see [`crate::PluginRuntimeBuilder::keybindings`]), and
//! finally evaluates the trusted `init.lua` when the runtime has a user
//! dir (see the `user` module). Each later layer overrides the earlier
//! ones. The load ends by firing `color_scheme` for the current theme, so
//! highlight setups written as autocmds apply.
//! Each plugin is loaded independently: a broken plugin, a bad
//! `[keybindings]` entry or a broken `init.lua` logs an error through
//! the runtime's host log and the load proceeds. The function returns a
//! summary the host can surface to the user. Names starting with `@` are
//! reserved for kage's own environments and are rejected, and so are
//! names that are not valid UTF-8: plugins are addressed by name in
//! config, so two entries could not share the fallback name.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use kage_core::sync::lock;
use mlua::Lua;

use crate::acp::{self, SharedAcpAgents, SharedAcpOwners};
use crate::api::LogLevel;
use crate::autocmd;
use crate::autocomplete::RegisteredAutocompleteProviders;
use crate::block_renderers::SharedBlockRenderers;
use crate::commands::RegisteredCommands;
use crate::error::PluginError;
use crate::keymap::Keymaps;
use crate::mcp::{SharedMcpOwners, SharedMcpServers};
use crate::package::{self, Found};
use crate::providers::RegisteredProviders;
use crate::registry::{Registry, SharedRegistry};
use crate::runtime::{EvalState, PluginRuntime};
use crate::schedule;
use crate::slots::{self, Slots};
use crate::status::SharedStatus;
use crate::terminal_input::RegisteredTerminalHooks;
use crate::tools::{RegisteredRenames, RegisteredTools};
use crate::widgets::RegisteredWidgets;

/// Outcome of [`load_dir`]: plugins (script files or package
/// directories) that loaded cleanly and ones that did not.
#[derive(Debug, Default)]
pub struct LoadReport {
    /// Plugins that evaluated without raising.
    pub loaded: Vec<PathBuf>,
    /// Plugins that failed, paired with the error encountered.
    pub failed: Vec<(PathBuf, String)>,
    /// Plugins skipped because `[plugins] disabled` names them or the
    /// deprecated `[plugins] enabled` allowlist leaves them out.
    /// Reported, never silently dropped.
    pub skipped: Vec<PathBuf>,
    /// Outcome of the trusted `init.lua`, or `None` when there was none
    /// to load.
    pub init: Option<Result<(), String>>,
    /// One message per `[keybindings]` entry that could not be applied.
    pub keymap_errors: Vec<String>,
}

impl LoadReport {
    /// True if every plugin file, every `[keybindings]` entry and
    /// `init.lua` loaded successfully.
    #[must_use]
    pub fn all_ok(&self) -> bool {
        self.failed.is_empty()
            && self.keymap_errors.is_empty()
            && !matches!(self.init, Some(Err(_)))
    }
}

/// Evaluate every `*.lua` file in `dir` against `runtime`.
///
/// A script is read and evaluated as one chunk; a package is checked
/// against its manifest and runs its `init.lua` (see
/// [`crate::package`]). A plugin that fails is logged, recorded and
/// skipped.
///
/// The whole directory loads as one job on the runtime's Lua owner
/// thread. Plugins are processed sorted by file name, so a plugin named
/// `a.lua` always loads before `b.lua` or `b/`.
pub fn load_dir(dir: &Path, runtime: &PluginRuntime) -> Result<LoadReport, PluginError> {
    load_all(Some(dir), runtime)
}

/// Run the full load against `runtime`: `_defaults.lua`, the plugins in
/// `plugins_dir` as [`load_dir`] does, the `[keybindings]` table, then
/// the trusted `init.lua` when the runtime has a user dir, then fire
/// `color_scheme`. `None` loads no plugins.
pub fn load_all(
    plugins_dir: Option<&Path>,
    runtime: &PluginRuntime,
) -> Result<LoadReport, PluginError> {
    let eval = Arc::clone(&runtime.eval);
    let registrations = runtime.registrations();
    let dir = plugins_dir.map(Path::to_path_buf);
    runtime
        .host
        .call(move |lua| load_on(lua, dir.as_deref(), &eval, &registrations))?
}

/// Handles to every surface a plugin can register into, so a plugin
/// that fails partway through can have those registrations removed
/// without touching anything an earlier plugin added.
pub(crate) struct Registrations {
    pub(crate) tools: RegisteredTools,
    pub(crate) tool_overrides: RegisteredTools,
    pub(crate) renames: RegisteredRenames,
    pub(crate) commands: RegisteredCommands,
    pub(crate) command_overrides: RegisteredCommands,
    pub(crate) providers: RegisteredProviders,
    pub(crate) widgets: RegisteredWidgets,
    pub(crate) status: SharedStatus,
    pub(crate) block_renderers: SharedBlockRenderers,
    pub(crate) autocomplete: RegisteredAutocompleteProviders,
    pub(crate) terminal_hooks: RegisteredTerminalHooks,
    pub(crate) acp_agents: SharedAcpAgents,
    pub(crate) acp_owners: SharedAcpOwners,
    pub(crate) mcp_servers: SharedMcpServers,
    pub(crate) mcp_owners: SharedMcpOwners,
    pub(crate) keymaps: Keymaps,
    pub(crate) slots: Slots,
    /// The dormant command and key registry, joined into the snapshot.
    pub(crate) registry: SharedRegistry,
    /// The dormant hook registry, joined into the snapshot.
    pub(crate) hooks: crate::hooks::SharedHookRegistry,
}

struct Snapshot {
    tools: Vec<Arc<dyn kage_tools::Tool>>,
    tool_overrides: Vec<Arc<dyn kage_tools::Tool>>,
    renames: Vec<(String, String)>,
    commands: Vec<Arc<crate::commands::LuaCommand>>,
    command_overrides: Vec<Arc<crate::commands::LuaCommand>>,
    providers: Vec<Arc<crate::providers::LuaProvider>>,
    widgets: Vec<Arc<crate::widgets::LuaWidget>>,
    status: std::collections::BTreeMap<String, String>,
    block_renderers:
        std::collections::BTreeMap<String, Arc<crate::block_renderers::LuaBlockRenderer>>,
    autocomplete: Vec<Arc<crate::autocomplete::LuaAutocompleteProvider>>,
    terminal_hooks: Vec<Arc<crate::terminal_input::LuaTerminalHook>>,
    acp_agents: std::collections::BTreeMap<String, kage_core::config::AcpAgent>,
    acp_owners: std::collections::BTreeMap<String, String>,
    mcp_servers: std::collections::BTreeMap<String, kage_core::config::McpServer>,
    mcp_owners: std::collections::BTreeMap<String, String>,
    acp_permission: acp::PermissionSnapshot,
    autocmds: autocmd::Snapshot,
    keymap: crate::keymap::Snapshot,
    slots: slots::Snapshot,
    schedule: schedule::Snapshot,
    registry: Registry,
    hooks: crate::hooks::HookRegistry,
}

impl Registrations {
    fn snapshot(&self, lua: &Lua) -> Result<Snapshot, PluginError> {
        Ok(Snapshot {
            tools: lock(&self.tools).clone(),
            tool_overrides: lock(&self.tool_overrides).clone(),
            renames: lock(&self.renames).clone(),
            commands: lock(&self.commands).clone(),
            command_overrides: lock(&self.command_overrides).clone(),
            providers: lock(&self.providers).clone(),
            widgets: lock(&self.widgets).clone(),
            status: lock(&self.status).clone(),
            block_renderers: lock(&self.block_renderers).clone(),
            autocomplete: lock(&self.autocomplete).clone(),
            terminal_hooks: lock(&self.terminal_hooks).clone(),
            acp_agents: lock(&self.acp_agents).clone(),
            acp_owners: lock(&self.acp_owners).clone(),
            mcp_servers: lock(&self.mcp_servers).clone(),
            mcp_owners: lock(&self.mcp_owners).clone(),
            acp_permission: acp::snapshot_permission(lua)?,
            autocmds: autocmd::snapshot(lua)?,
            keymap: self.keymaps.snapshot(lua)?,
            slots: self.slots.snapshot(lua),
            schedule: schedule::snapshot(lua)?,
            registry: lock(&self.registry).clone(),
            hooks: lock(&self.hooks).clone(),
        })
    }

    fn restore(&self, lua: &Lua, snapshot: Snapshot) -> Result<(), PluginError> {
        *lock(&self.tools) = snapshot.tools;
        *lock(&self.tool_overrides) = snapshot.tool_overrides;
        *lock(&self.renames) = snapshot.renames;
        *lock(&self.commands) = snapshot.commands;
        *lock(&self.command_overrides) = snapshot.command_overrides;
        *lock(&self.providers) = snapshot.providers;
        *lock(&self.widgets) = snapshot.widgets;
        *lock(&self.status) = snapshot.status;
        *lock(&self.block_renderers) = snapshot.block_renderers;
        *lock(&self.autocomplete) = snapshot.autocomplete;
        *lock(&self.terminal_hooks) = snapshot.terminal_hooks;
        *lock(&self.acp_agents) = snapshot.acp_agents;
        *lock(&self.acp_owners) = snapshot.acp_owners;
        *lock(&self.mcp_servers) = snapshot.mcp_servers;
        *lock(&self.mcp_owners) = snapshot.mcp_owners;
        acp::restore_permission(lua, snapshot.acp_permission)?;
        autocmd::restore(lua, snapshot.autocmds)?;
        self.keymaps.restore(lua, snapshot.keymap)?;
        self.slots.restore(lua, snapshot.slots);
        schedule::restore(lua, snapshot.schedule)?;
        *lock(&self.registry) = snapshot.registry;
        *lock(&self.hooks) = snapshot.hooks;
        Ok(())
    }
}

/// Body of [`load_all`], run on the owner thread.
pub(crate) fn load_on(
    lua: &Lua,
    dir: Option<&Path>,
    eval: &EvalState,
    registrations: &Registrations,
) -> Result<LoadReport, PluginError> {
    if let Err(err) = eval.eval_defaults(lua) {
        lock(eval.sink()).log(LogLevel::Error, &format!("_defaults.lua: {err}"));
    }
    let mut report = match dir {
        Some(dir) => load_plugins(lua, dir, eval, registrations)?,
        None => LoadReport::default(),
    };
    report.keymap_errors = eval.keymaps.apply_toml(lua, &eval.keybindings)?;
    for err in &report.keymap_errors {
        lock(eval.sink()).log(LogLevel::Error, err);
    }
    report.init = crate::user::load(lua, eval);
    let theme = eval.options.theme();
    if let Err(err) = crate::highlight::fire_color_scheme(lua, eval.sink(), &theme) {
        lock(eval.sink()).log(LogLevel::Error, &format!("color_scheme: {err}"));
    }
    Ok(report)
}

fn load_plugins(
    lua: &Lua,
    dir: &Path,
    eval: &EvalState,
    registrations: &Registrations,
) -> Result<LoadReport, PluginError> {
    let found = package::discover(dir).map_err(|err| PluginError::Io {
        path: dir.to_path_buf(),
        source: err,
    })?;
    let sink = eval.sink();
    if !eval.enabled.is_empty() {
        lock(sink).log(
            LogLevel::Warn,
            "[plugins] enabled is deprecated: list the plugins to leave out in \
             [plugins] disabled instead",
        );
    }
    let mut report = LoadReport::default();
    for entry in found {
        let (path, name, result, snapshot) = match entry {
            Found::Invalid { path, error } => {
                lock(sink).log(
                    LogLevel::Error,
                    &format!("plugin '{}': {error}", path.display()),
                );
                report.failed.push((path, error));
                continue;
            }
            Found::Script { name, path } if eval.is_enabled(&name) => {
                let snapshot = registrations.snapshot(lua)?;
                let result = std::fs::read_to_string(&path)
                    .map_err(|err| format!("read failed: {err}"))
                    .and_then(|source| {
                        eval.eval_plugin(lua, &name, &source)
                            .map(drop)
                            .map_err(|err| err.to_string())
                    });
                (path, name, result, Some(snapshot))
            }
            Found::Package { name, dir } if eval.is_enabled(&name) => {
                let snapshot = registrations.snapshot(lua)?;
                let result = package::eval_package(lua, eval, &name, &dir);
                (dir, name, result, Some(snapshot))
            }
            Found::Script { name, path } | Found::Package { name, dir: path } => {
                lock(sink).log(
                    LogLevel::Info,
                    &format!("plugin '{name}' is disabled in [plugins]; skipped"),
                );
                report.skipped.push(path);
                continue;
            }
        };
        match result {
            Ok(()) => report.loaded.push(path),
            Err(err) => {
                if let Some(snapshot) = snapshot {
                    registrations.restore(lua, snapshot)?;
                    eval.forget_plugin(lua, &name);
                }
                lock(sink).log(
                    LogLevel::Error,
                    &format!("plugin '{}': {err}", path.display()),
                );
                report.failed.push((path, err));
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn loads_every_lua_file() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("a.lua"),
            "kage.register_command({ name='a', description='', handler=function() end })",
        )
        .unwrap();
        fs::write(
            dir.path().join("b.lua"),
            "kage.register_command({ name='b', description='', handler=function() end })",
        )
        .unwrap();
        fs::write(dir.path().join("notes.txt"), "skipped").unwrap();

        let rt = PluginRuntime::new().unwrap();
        let report = load_dir(dir.path(), &rt).unwrap();
        assert_eq!(report.loaded.len(), 2);
        assert!(report.failed.is_empty());
        assert_eq!(rt.registered_commands().len(), 2);
    }

    #[test]
    fn loads_files_sorted_by_name() {
        let dir = tempdir().unwrap();
        for name in ["z", "a", "m"] {
            fs::write(dir.path().join(format!("{name}.lua")), "").unwrap();
        }
        let rt = PluginRuntime::new().unwrap();
        let report = load_dir(dir.path(), &rt).unwrap();
        let names: Vec<_> = report
            .loaded
            .iter()
            .map(|p| p.file_stem().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, ["a", "m", "z"]);
    }

    #[test]
    fn defaults_run_before_plugins() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("a.lua"),
            "kage.on('agent_start', function() kage.notify('a') end)",
        )
        .unwrap();
        let (rec, sink) = crate::testing::recording_sink();
        let rt = PluginRuntime::builder()
            .sink(sink)
            .defaults("kage.on('agent_start', function() kage.notify('defaults') end)")
            .build()
            .unwrap();
        let report = load_dir(dir.path(), &rt).unwrap();
        assert_eq!(report.loaded.len(), 1);
        rt.dispatch_event("agent_start", &serde_json::json!({}))
            .unwrap();
        assert_eq!(rec.snapshot().notifications, ["defaults", "a"]);

        rt.reload_dir(dir.path()).unwrap();
        assert_eq!(rt.handler_count("agent_start"), 2);
    }

    #[test]
    fn embedded_defaults_load_cleanly() {
        let (rec, rt) = crate::testing::runtime_with_recording(PathBuf::from("."));
        load_dir(Path::new("/nonexistent/here"), &rt).unwrap();
        assert!(rec.snapshot().logs.is_empty());
    }

    #[test]
    fn enabled_allowlist_skips_unlisted_plugins() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("trusted.lua"),
            "kage.register_command({ name='t', description='', handler=function() end })",
        )
        .unwrap();
        fs::write(
            dir.path().join("other.lua"),
            "kage.register_command({ name='o', description='', handler=function() end })",
        )
        .unwrap();

        let rt = PluginRuntime::builder()
            .enabled(vec!["trusted".to_owned()])
            .build()
            .unwrap();
        let report = load_dir(dir.path(), &rt).unwrap();
        assert_eq!(report.loaded.len(), 1);
        assert_eq!(report.skipped.len(), 1);
        assert!(report.skipped[0].ends_with("other.lua"));
        let commands = rt.registered_commands();
        assert_eq!(commands.len(), 1);
        assert!(rt.registered_commands().iter().any(|c| c.name() == "t"));
        assert!(!rt.registered_commands().iter().any(|c| c.name() == "o"));
    }

    #[test]
    fn disabled_plugins_are_skipped_and_the_rest_load() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("on.lua"), "").unwrap();
        fs::write(dir.path().join("off.lua"), "").unwrap();
        let (rec, sink) = crate::testing::recording_sink();
        let rt = PluginRuntime::builder()
            .sink(sink)
            .disabled(vec!["off".to_owned()])
            .build()
            .unwrap();
        let report = load_dir(dir.path(), &rt).unwrap();
        assert_eq!(report.loaded.len(), 1);
        assert!(report.skipped[0].ends_with("off.lua"));
        assert!(
            !rec.snapshot()
                .logs
                .iter()
                .any(|(_, msg)| msg.contains("deprecated"))
        );
    }

    #[test]
    fn the_deprecated_allowlist_still_applies_and_warns() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.lua"), "").unwrap();
        fs::write(dir.path().join("b.lua"), "").unwrap();
        let (rec, sink) = crate::testing::recording_sink();
        let rt = PluginRuntime::builder()
            .sink(sink)
            .enabled(vec!["a".to_owned(), "b".to_owned()])
            .disabled(vec!["b".to_owned()])
            .build()
            .unwrap();
        let report = load_dir(dir.path(), &rt).unwrap();
        assert_eq!(report.loaded.len(), 1);
        assert!(report.loaded[0].ends_with("a.lua"));
        assert!(rec.snapshot().logs.iter().any(|(level, msg)| {
            *level == LogLevel::Warn && msg.contains("[plugins] enabled is deprecated")
        }));
    }

    #[test]
    fn empty_allowlist_loads_everything() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("a.lua"),
            "kage.register_command({ name='a', description='', handler=function() end })",
        )
        .unwrap();
        let rt = PluginRuntime::builder().enabled(vec![]).build().unwrap();
        let report = load_dir(dir.path(), &rt).unwrap();
        assert_eq!(report.loaded.len(), 1);
        assert!(report.skipped.is_empty());
    }

    #[test]
    fn one_broken_plugin_does_not_abort_the_rest() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.lua"), "this is not valid lua = =").unwrap();
        fs::write(
            dir.path().join("b.lua"),
            "kage.register_command({ name='b', description='', handler=function() end })",
        )
        .unwrap();

        let rt = PluginRuntime::new().unwrap();
        let report = load_dir(dir.path(), &rt).unwrap();
        assert_eq!(report.loaded.len(), 1);
        assert_eq!(report.failed.len(), 1);
        assert!(!report.all_ok());
        assert_eq!(rt.registered_commands().len(), 1);
    }

    #[test]
    fn a_failing_plugin_rolls_back_its_registrations() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("a.lua"),
            r"
            kage.register_command({ name = 'stale', description = '', handler = function() end })
            kage.register_tool({ name = 'stale_tool', description = '',
                execute = function() end })
            kage.register_widget({ key = 'stale_widget', render = function() return 'x' end })
            kage.rename_tool({ from = 'shell', to = 'stale_alias' })
            kage.on('agent_start', function() end)
            error('boom')
            ",
        )
        .unwrap();
        fs::write(
            dir.path().join("b.lua"),
            "kage.register_command({ name = 'kept', description = '', handler = function() end })",
        )
        .unwrap();

        let rt = PluginRuntime::new().unwrap();
        let report = load_dir(dir.path(), &rt).unwrap();
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.loaded.len(), 1);
        let commands = rt.registered_commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].name(), "kept");
        assert!(
            rt.registered_tools().is_empty(),
            "a failed plugin's tool survived"
        );
        assert!(
            rt.registered_widgets().is_empty(),
            "a failed plugin's widget survived"
        );
        assert!(
            rt.registered_renames().is_empty(),
            "a failed plugin's tool alias survived"
        );
        assert_eq!(
            rt.handler_count("agent_start"),
            0,
            "a failed plugin's autocmd survived"
        );
    }

    #[test]
    fn a_failing_plugin_restores_the_previous_acp_permission_handler() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("a.lua"),
            "kage.on_acp_permission(function() return true end)",
        )
        .unwrap();
        fs::write(
            dir.path().join("b.lua"),
            "kage.on_acp_permission(function() return false end) error('boom')",
        )
        .unwrap();
        let caps = BTreeMap::from([
            ("a".to_owned(), vec!["exec".to_owned()]),
            ("b".to_owned(), vec!["exec".to_owned()]),
        ]);
        let rt = PluginRuntime::builder().capabilities(caps).build().unwrap();
        let report = load_dir(dir.path(), &rt).unwrap();
        assert_eq!(report.loaded.len(), 1);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(
            rt.acp_permission(&serde_json::json!({})),
            Some(true),
            "the failed plugin's permission handler replaced the loaded plugin's"
        );
    }

    #[test]
    fn a_failing_plugin_leaves_no_acp_permission_handler() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("a.lua"),
            "kage.on_acp_permission(function() return true end) error('boom')",
        )
        .unwrap();
        let caps = BTreeMap::from([("a".to_owned(), vec!["exec".to_owned()])]);
        let rt = PluginRuntime::builder().capabilities(caps).build().unwrap();
        let report = load_dir(dir.path(), &rt).unwrap();
        assert_eq!(report.failed.len(), 1);
        assert_eq!(
            rt.acp_permission(&serde_json::json!({})),
            None,
            "a failed plugin's permission handler survived"
        );
    }

    #[test]
    fn a_failing_plugin_restores_the_slot_hooks() {
        use std::time::Duration;

        use crate::slots::{LuaComponent, SlotItem, SlotName};

        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("a.lua"),
            r"
            local n = 0
            kage.ui.set_slot('header', { left = { {
                interval = 50,
                render = function() n = n + 1 return 'a' .. n end,
            } } })
            ",
        )
        .unwrap();
        fs::write(
            dir.path().join("b.lua"),
            r"
            kage.ui.set_slot('header', { left = { {
                render = function() return 'b' end,
            } } })
            error('boom')
            ",
        )
        .unwrap();
        let rt = PluginRuntime::new().unwrap();
        let report = load_dir(dir.path(), &rt).unwrap();
        assert_eq!(report.failed.len(), 1);

        let spec = rt.slots().spec(SlotName::Header).expect("header restored");
        let SlotItem::Lua(component) = &spec.left[0] else {
            panic!("expected the earlier plugin's component");
        };
        let component = Arc::clone(component);
        let text = |component: &LuaComponent| {
            component
                .lines()
                .iter()
                .flat_map(|line| line.spans.iter().map(|span| span.text.clone()))
                .collect::<String>()
        };

        let initial = text(&component);
        crate::test_support::wait_until(|| text(&component) != initial);

        rt.eval(
            "kage.ui.set_slot('header', { left = { { render = function() return 'c' end } } })",
        )
        .unwrap();
        let stopped = text(&component);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            text(&component),
            stopped,
            "the replaced component's timer kept running"
        );
    }

    #[test]
    fn a_failing_plugin_restores_a_deleted_lua_keybinding() {
        use kage_core::keymap::{Lookup, Mode, Rhs, parse_keys};

        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("a.lua"),
            "kage.keymap.set('g', '<C-g>', function() return 'a' end)",
        )
        .unwrap();
        fs::write(
            dir.path().join("b.lua"),
            "kage.keymap.del('g', '<C-g>') error('boom')",
        )
        .unwrap();

        let rt = PluginRuntime::new().unwrap();
        let report = load_dir(dir.path(), &rt).unwrap();
        assert_eq!(report.loaded.len(), 1);
        assert_eq!(report.failed.len(), 1);

        let keys = parse_keys("<C-g>", "\\").unwrap();
        let mapping = match lock(&rt.keymap()).lookup(&[Mode::Global], &keys) {
            Lookup::Exact(mapping)
            | Lookup::Prefix {
                exact: Some(mapping),
            } => mapping.clone(),
            _ => panic!("expected the earlier mapping"),
        };
        let id = match mapping.rhs {
            Rhs::Lua(id) => id,
            other => panic!("expected a Lua rhs, got {other:?}"),
        };
        assert!(
            rt.keymap_handler(id).is_ok(),
            "the deleted mapping's handler was not restored"
        );
        assert_eq!(
            rt.keymap_owner(id).unwrap().as_deref(),
            Some("a"),
            "the deleted mapping's handler owner was not restored"
        );
    }

    #[test]
    fn duplicate_mcp_declarations_fail_the_second_plugin() {
        let dir = tempdir().unwrap();
        for name in ["a", "b"] {
            fs::write(
                dir.path().join(format!("{name}.lua")),
                "kage.request_capabilities({'exec'}) \
                 kage.mcp.add_server({ name = 'shared', command = 'server' })",
            )
            .unwrap();
        }
        let caps = BTreeMap::from([
            ("a".to_owned(), vec!["exec".to_owned()]),
            ("b".to_owned(), vec!["exec".to_owned()]),
        ]);
        let rt = PluginRuntime::builder().capabilities(caps).build().unwrap();
        let report = load_dir(dir.path(), &rt).unwrap();
        assert_eq!(report.loaded.len(), 1);
        assert_eq!(report.failed.len(), 1);
        assert!(
            report.failed[0].1.contains("already declared by a")
                && report.failed[0].1.contains("declared by b"),
            "{}",
            report.failed[0].1
        );
        assert_eq!(rt.registered_mcp_servers().len(), 1);
    }

    #[test]
    fn a_plugin_may_declare_its_own_server_and_agent_again() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("a.lua"),
            "kage.request_capabilities({'exec'}) \
             kage.mcp.add_server({ name = 'own', command = 'old' }) \
             kage.mcp.add_server({ name = 'own', command = 'new' }) \
             kage.acp.add_agent({ name = 'own', command = 'old' }) \
             kage.acp.add_agent({ name = 'own', command = 'new' })",
        )
        .unwrap();
        let caps = BTreeMap::from([("a".to_owned(), vec!["exec".to_owned()])]);
        let rt = PluginRuntime::builder().capabilities(caps).build().unwrap();
        let report = load_dir(dir.path(), &rt).unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert_eq!(rt.registered_mcp_servers().len(), 1);
        assert_eq!(rt.registered_acp_agents().len(), 1);
    }

    #[test]
    fn duplicate_acp_declarations_fail_the_second_plugin() {
        let dir = tempdir().unwrap();
        for name in ["a", "b"] {
            fs::write(
                dir.path().join(format!("{name}.lua")),
                "kage.request_capabilities({'exec'}) \
                 kage.acp.add_agent({ name = 'shared', command = 'agent' })",
            )
            .unwrap();
        }
        let caps = BTreeMap::from([
            ("a".to_owned(), vec!["exec".to_owned()]),
            ("b".to_owned(), vec!["exec".to_owned()]),
        ]);
        let rt = PluginRuntime::builder().capabilities(caps).build().unwrap();
        let report = load_dir(dir.path(), &rt).unwrap();
        assert_eq!(report.loaded.len(), 1);
        assert_eq!(report.failed.len(), 1);
        assert!(
            report.failed[0].1.contains("already declared by a")
                && report.failed[0].1.contains("declared by b"),
            "{}",
            report.failed[0].1
        );
        assert_eq!(rt.registered_acp_agents().len(), 1);
    }

    #[test]
    fn init_lua_overrides_plugin_exec_declarations() {
        let plugins = tempdir().unwrap();
        fs::write(
            plugins.path().join("a.lua"),
            "kage.request_capabilities({'exec'}) \
             kage.mcp.add_server({ name = 'shared', command = 'plugin' }) \
             kage.acp.add_agent({ name = 'shared', command = 'plugin' })",
        )
        .unwrap();
        let user = tempdir().unwrap();
        fs::write(
            user.path().join("init.lua"),
            "kage.mcp.add_server({ name = 'shared', command = 'user' }) \
             kage.acp.add_agent({ name = 'shared', command = 'user' })",
        )
        .unwrap();
        let caps = BTreeMap::from([("a".to_owned(), vec!["exec".to_owned()])]);
        let rt = PluginRuntime::builder()
            .user_dir(Some(user.path().to_path_buf()))
            .capabilities(caps)
            .build()
            .unwrap();
        let report = load_all(Some(plugins.path()), &rt).unwrap();
        assert_eq!(report.loaded.len(), 1);
        assert_eq!(report.init, Some(Ok(())));
        let servers = rt.registered_mcp_servers();
        let server = servers.iter().find(|(name, _)| name == "shared").unwrap();
        assert_eq!(server.1.command.as_deref(), Some("user"));
        let agents = rt.registered_acp_agents();
        let agent = agents.iter().find(|(name, _)| name == "shared").unwrap();
        assert_eq!(agent.1.command, "user");
    }

    #[test]
    fn missing_dir_is_treated_as_empty() {
        let rt = PluginRuntime::new().unwrap();
        let report = load_dir(Path::new("/nonexistent/here"), &rt).unwrap();
        assert!(report.loaded.is_empty());
        assert!(report.failed.is_empty());
    }

    #[test]
    fn a_failed_reload_leaves_the_registry_untouched() {
        use crate::registry::{
            Availability, BindingDecl, ClientScope, CommandDecl, PackageDeclarations, RhsDecl,
        };
        use kage_core::keymap::Mode;

        let rt = PluginRuntime::new().unwrap();
        let declarations = PackageDeclarations {
            owner: "acme".to_owned(),
            commands: vec![CommandDecl {
                name: "summarize".to_owned(),
                description: "summarize".to_owned(),
                aliases: vec!["sum".to_owned()],
                args: Vec::new(),
                availability: Availability::always(),
            }],
            bindings: Vec::new(),
            observers: Vec::new(),
        };
        rt.merge_registry_layer(&declarations, 1).unwrap();
        assert!(rt.registered_registry().command("acme.summarize").is_some());

        let dir = tempdir().unwrap();
        fs::write(dir.path().join("broken.lua"), "this is not lua = =").unwrap();
        let report = rt.reload_dir(dir.path()).unwrap();
        assert_eq!(report.failed.len(), 1);
        assert!(
            rt.registered_registry().command("acme.summarize").is_some(),
            "the failed reload rolled the registry back to the merged layer"
        );

        let bad = PackageDeclarations {
            owner: "beta".to_owned(),
            commands: Vec::new(),
            bindings: vec![BindingDecl {
                lhs: "<C-g>".to_owned(),
                mode: Mode::Global,
                client: ClientScope::Both,
                rhs: RhsDecl::Command("beta.missing".to_owned()),
                availability: Availability::always(),
            }],
            observers: Vec::new(),
        };
        assert!(rt.merge_registry_layer(&bad, 2).is_err());
        assert!(
            rt.registered_registry().command("beta.summarize").is_none(),
            "a refused layer must not land"
        );
    }

    #[test]
    fn a_failed_reload_leaves_the_hook_registry_untouched() {
        use crate::hooks::{HookDecl, HookDeclarations};

        let declared = |owner: &str, name: &str, event: &str| HookDeclarations {
            owner: owner.to_owned(),
            groups: Vec::new(),
            hooks: vec![HookDecl {
                name: name.to_owned(),
                event: event.to_owned(),
                handler: Some(format!("handlers.{name}")),
                group: String::new(),
                pattern: String::new(),
                once: false,
                priority: 0,
                remove: false,
            }],
            events: BTreeMap::default(),
        };

        let rt = PluginRuntime::new().unwrap();
        let declarations = declared("acme", "watch", "turn_end");
        rt.merge_hook_layer(&declarations, 1).unwrap();
        assert!(rt.registered_hooks().entry("acme.watch").is_some());

        let dir = tempdir().unwrap();
        fs::write(dir.path().join("broken.lua"), "this is not lua = =").unwrap();
        let report = rt.reload_dir(dir.path()).unwrap();
        assert_eq!(report.failed.len(), 1);
        assert!(
            rt.registered_hooks().entry("acme.watch").is_some(),
            "the failed reload rolled the hook registry back to the merged layer"
        );

        let bad = declared("beta", "ghost", "no_such_point");
        assert!(rt.merge_hook_layer(&bad, 2).is_err());
        assert!(
            rt.registered_hooks().entry("beta.ghost").is_none(),
            "a refused layer must not land"
        );
    }

    #[test]
    fn ignores_non_lua_extensions() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "not a plugin").unwrap();
        fs::write(dir.path().join("README.md"), "# nope").unwrap();
        let rt = PluginRuntime::new().unwrap();
        let report = load_dir(dir.path(), &rt).unwrap();
        assert!(report.loaded.is_empty());
        assert!(report.failed.is_empty());
    }

    // APFS and NTFS reject non-UTF-8 names, so the fixture only
    // exists on Linux.
    #[cfg(target_os = "linux")]
    #[test]
    fn non_utf8_stems_fail_instead_of_colliding() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempdir().unwrap();
        for stem in [&b"bad\xff1"[..], &b"bad\xff2"[..]] {
            let mut path = dir.path().join(OsStr::from_bytes(stem));
            path.set_extension("lua");
            fs::write(path, "kage.register_command({})").unwrap();
        }
        let rt = PluginRuntime::new().unwrap();
        let report = load_dir(dir.path(), &rt).unwrap();
        assert_eq!(report.loaded.len(), 0);
        assert_eq!(report.failed.len(), 2);
        assert!(rt.registered_commands().is_empty());
        for (path, err) in &report.failed {
            assert!(
                err.contains("not valid UTF-8"),
                "{path:?}: expected a UTF-8 error, got {err}"
            );
        }
    }
}
