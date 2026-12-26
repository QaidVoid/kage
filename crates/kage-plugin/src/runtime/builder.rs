//! `PluginRuntimeBuilder`: configuration setters and `build`.

use super::*;

impl PluginRuntimeBuilder {
    /// Replace the default [`crate::api::HostLog`] sink.
    #[must_use]
    pub fn sink(mut self, sink: SharedHostLog) -> Self {
        self.sink = sink;
        self
    }

    /// Replace the value returned by `kage.config()` in plugins.
    #[must_use]
    pub fn config(mut self, config: serde_json::Value) -> Self {
        self.config = config;
        self
    }

    /// Set the workdir that `kage.fs.*` helpers anchor at. All paths the
    /// plugin passes are resolved through `kage_tools::resolve_under` with
    /// this root.
    #[must_use]
    pub fn workdir(mut self, workdir: PathBuf) -> Self {
        self.workdir = workdir;
        self
    }

    /// Set the environment `kage.exec` starts processes with. Defaults to
    /// this process's own.
    #[must_use]
    pub fn env(mut self, env: kage_core::environment::Environment) -> Self {
        self.env = env;
        self
    }

    /// Set the per-plugin capability grants (from
    /// `[plugins.capabilities]`), keyed by plugin file stem. Unknown
    /// capability names are rejected by [`build`](Self::build).
    #[must_use]
    pub fn capabilities(mut self, capabilities: BTreeMap<String, Vec<String>>) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Set the live lookup of stored provider credentials behind
    /// `kage.credential`. Read on every call, so a credential saved
    /// mid-session applies at once. Empty by default.
    #[must_use]
    pub fn credential_lookup(mut self, credential_lookup: env::CredentialLookup) -> Self {
        self.credential_lookup = credential_lookup;
        self
    }

    /// Set the deprecated load allowlist (from `[plugins] enabled`),
    /// by plugin name. Empty (the default) loads every discovered
    /// plugin; non-empty loads only the named plugins, and each load
    /// warns that the list is deprecated.
    #[must_use]
    pub fn enabled(mut self, enabled: Vec<String>) -> Self {
        self.enabled = enabled;
        self
    }

    /// Set the plugins that do not load (from `[plugins] disabled`), by
    /// plugin name.
    #[must_use]
    pub fn disabled(mut self, disabled: Vec<String>) -> Self {
        self.disabled = disabled;
        self
    }

    /// Set per-plugin settings (from `[plugins.config.<stem>]`), keyed
    /// by plugin file stem. Each plugin reads only its own slice through
    /// `kage.plugin_config()`.
    #[must_use]
    pub fn plugin_config(mut self, plugin_config: BTreeMap<String, serde_json::Value>) -> Self {
        self.plugin_config = plugin_config;
        self
    }

    /// Set the store directory backing `kage.store`. Each plugin persists to
    /// `<dir>/<stem>.json`. Unset, `kage.store` raises rather than
    /// silently dropping writes.
    #[must_use]
    pub fn state_dir(mut self, state_dir: Option<PathBuf>) -> Self {
        self.state_dir = state_dir;
        self
    }

    /// Set the VM instruction budget one host-driven plugin entry may
    /// execute before the watchdog aborts it. Defaults to
    /// [`crate::watchdog::BUDGET`].
    #[must_use]
    pub fn script_budget(mut self, script_budget: u64) -> Self {
        self.script_budget = script_budget;
        self
    }

    /// Set the Lua memory ceiling in bytes. Zero disables the limit.
    /// Defaults to [`crate::runtime::DEFAULT_MEMORY_LIMIT`].
    #[must_use]
    pub fn memory_limit(mut self, memory_limit: usize) -> Self {
        self.memory_limit = memory_limit;
        self
    }

    /// Set the trusted user config directory. Every load then ends by
    /// evaluating `<dir>/init.lua` in the user environment, with
    /// `require` confined to `<dir>/lua/`. Unset (the default), no user
    /// config is loaded.
    #[must_use]
    pub fn user_dir(mut self, user_dir: Option<PathBuf>) -> Self {
        self.user_dir = user_dir;
        self
    }

    /// Share `options` with the runtime. The host seeds it from config
    /// before [`build`](Self::build), so every Lua layer sees the
    /// configured values and `init.lua` can override them. Defaults to
    /// a store holding the registry defaults.
    #[must_use]
    pub fn options(mut self, options: SharedOptions) -> Self {
        self.options = options;
        self
    }

    /// Set the host's theme registry. The `theme` option then accepts
    /// only its names, the build loads the base highlight groups of the
    /// configured theme, and every theme switch loads new ones. Unset,
    /// any non-empty name is accepted and the highlight table starts
    /// empty.
    #[must_use]
    pub fn themes(mut self, themes: SharedThemeResolver) -> Self {
        self.themes = Some(themes);
        self
    }

    /// Set the `[keybindings]` table from `config.toml`. Its `bindings`
    /// map in mode `g` after the plugins and before `init.lua` on every
    /// load, and every entry that cannot be applied, including keys
    /// written directly under the table, lands in
    /// [`crate::LoadReport::keymap_errors`].
    #[must_use]
    pub fn keybindings(mut self, keybindings: kage_core::config::KeybindingsConfig) -> Self {
        self.keybindings = keybindings;
        self
    }

    /// Replace the embedded `_defaults.lua` source.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn defaults(mut self, defaults: &'static str) -> Self {
        self.defaults = defaults;
        self
    }

    /// Finalize the runtime: build the Lua state, apply sandbox removals,
    /// install the `kage` API table with its `kage.api` primitives, wire
    /// `kage.register_tool`, `kage.register_command`,
    /// `kage.register_provider`, `kage.fs.*`, `kage.opt`, `kage.action`, and
    /// `kage.schedule`, `kage.defer` and `kage.timer`, evaluate the embedded stdlib
    /// (which defines `kage.on`), freeze the shared tables, then hand
    /// the state to its owner thread.
    #[expect(
        clippy::too_many_lines,
        reason = "one linear install sequence over the Lua state"
    )]
    pub fn build(self) -> Result<PluginRuntime, PluginError> {
        let lua = Lua::new();
        lua.set_memory_limit(self.memory_limit)?;
        apply_sandbox(&lua, self.sink.clone())?;
        watchdog::install(&lua)?;
        api::install(&lua, self.sink.clone(), self.config.clone())?;
        plugin_fs::install_fs(&lua, &self.workdir)?;
        http::install_http(&lua)?;
        crypto::install_crypto(&lua)?;
        store::install_base(&lua)?;
        let (host, owner) = LuaHost::new();
        let weak_host = host.downgrade();
        let tool_registry = registered_tools();
        let tool_override_registry = registered_tools();
        let rename_registry = registered_renames();
        let command_registry = registered_commands();
        let command_override_registry = registered_commands();
        let provider_registry = registered_providers();
        let widget_registry = registered_widgets();
        let status_map = shared_status();
        let acp_agents = shared_acp_agents();
        let acp_owners = shared_acp_owners();
        let mcp_servers = shared_mcp_servers();
        let mcp_owners = shared_mcp_owners();
        let mcp_restart = shared_mcp_restart();
        let usage_snapshot = shared_usage();
        let compact_slot = shared_compact_request();
        let session_list_slot = shared_session_list();
        let fork_slot = shared_fork_request();
        let session_ops_slot = shared_session_ops();
        let pending_messages_slot = shared_pending_messages();
        let bridge_slot = shared_bridge();
        let block_renderer_map = shared_block_renderers();
        let autocomplete_registry = registered_autocomplete_providers();
        let terminal_hook_registry = registered_terminal_hooks();
        let registry_slot = shared_registry();
        let hook_slot = crate::hooks::shared_hook_registry();
        let plugin_envs: Arc<Mutex<HashMap<String, RegistryKey>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let current_plugin: CurrentPlugin = Arc::new(Mutex::new(None));
        let capability_config = Arc::new(Mutex::new(self.capabilities.clone()));
        let grants: capabilities::Grants =
            Arc::new(Mutex::new(capabilities::parse_grants(&self.capabilities)?));
        let ceilings: capabilities::Ceilings = Arc::default();
        let autocmds = autocmd::install(
            &lua,
            self.sink.clone(),
            Arc::clone(&current_plugin),
            Arc::clone(&grants),
            Arc::clone(&ceilings),
        )?;
        schedule::install(
            &lua,
            self.sink.clone(),
            Arc::clone(&current_plugin),
            self.script_budget,
        )?;
        let keymaps = Keymaps::new(
            Arc::clone(&self.options),
            Arc::clone(&current_plugin),
            self.sink.clone(),
        );
        keymap::install(&lua, &keymaps)?;
        let options = Options {
            store: self.options,
            themes: self.themes,
            highlights: SharedHighlights::default(),
            sink: self.sink.clone(),
        };
        options.load_theme();
        options::install(&lua, &options)?;
        highlight::install(&lua, &options.highlights)?;
        let cap_registry = capabilities::capability_registry();
        // Capability installers first: `mcp`/`acp` attach their
        // declaring functions under `exec`, and every granted plugin
        // needs the registry complete before `request_capabilities`.
        let environments = Environments::new(self.env.clone());
        exec::register(&cap_registry, self.workdir.clone(), environments.clone());
        env::register(
            &cap_registry,
            self.credential_lookup.clone(),
            environments.clone(),
        );
        http::register(&cap_registry);
        crypto::register(&cap_registry);
        mcp::register(
            &cap_registry,
            Arc::clone(&mcp_servers),
            Arc::clone(&mcp_owners),
            Arc::clone(&mcp_restart),
            Arc::clone(&current_plugin),
        );
        acp::register(
            &cap_registry,
            Arc::clone(&acp_agents),
            Arc::clone(&acp_owners),
            Arc::clone(&current_plugin),
        );
        let session_entries = session_write::shared_session_entries();
        let switch_request = session_write::shared_switch_request();
        let pending_notifies = shared_pending_notifies();
        session_write::register(
            &cap_registry,
            Arc::clone(&session_entries),
            Arc::clone(&switch_request),
            Arc::clone(&session_ops_slot),
        );
        messages::register(&cap_registry, Arc::clone(&pending_messages_slot));
        plugin_fs::register(&cap_registry, self.workdir.clone());
        providers::register(
            &cap_registry,
            weak_host.clone(),
            self.sink.clone(),
            Arc::clone(&current_plugin),
            &provider_registry,
        );
        api::register(&cap_registry, self.config);
        bridge::install_suspend(&lua)?;
        capabilities::install_request_capabilities(
            &lua,
            Arc::clone(&current_plugin),
            Arc::clone(&grants),
            Arc::clone(&ceilings),
            Arc::clone(&plugin_envs),
            Arc::clone(&cap_registry),
        )?;
        ui::install_ui(&lua)?;
        tools::install_register_tool(
            &lua,
            weak_host.clone(),
            self.sink.clone(),
            Arc::clone(&current_plugin),
            &tool_registry,
        )?;
        tools::install_override_tool(
            &lua,
            weak_host.clone(),
            self.sink.clone(),
            Arc::clone(&current_plugin),
            &tool_override_registry,
        )?;
        tools::install_rename_tool(&lua, &rename_registry)?;
        commands::install_register_command(
            &lua,
            weak_host.clone(),
            self.sink.clone(),
            Arc::clone(&current_plugin),
            &command_registry,
        )?;
        commands::install_override_command(
            &lua,
            weak_host.clone(),
            self.sink.clone(),
            Arc::clone(&current_plugin),
            &command_override_registry,
        )?;
        widgets::install_register_widget(
            &lua,
            weak_host.clone(),
            self.sink.clone(),
            Arc::clone(&current_plugin),
            &widget_registry,
        )?;
        status::install_status(&lua, Arc::clone(&status_map))?;
        acp::install_acp(
            &lua,
            Arc::clone(&current_plugin),
            Arc::clone(&grants),
            Arc::clone(&ceilings),
        )?;
        mcp::install_mcp(&lua, Arc::clone(&mcp_servers))?;
        lifecycle::install_lifecycle(&lua, Arc::clone(&usage_snapshot), Arc::clone(&compact_slot))?;
        sessions::install_sessions(
            &lua,
            Arc::clone(&session_list_slot),
            Arc::clone(&fork_slot),
            Arc::clone(&session_ops_slot),
        )?;
        theme::install_theme(&lua, &options)?;
        let slots = slots::install(&lua, &host, self.sink.clone(), Arc::clone(&current_plugin))?;
        block_renderers::install_block_renderers(
            &lua,
            weak_host.clone(),
            self.sink.clone(),
            Arc::clone(&current_plugin),
            Arc::clone(&grants),
            Arc::clone(&ceilings),
            &block_renderer_map,
        )?;
        autocomplete::install_add_autocomplete_provider(
            &lua,
            weak_host.clone(),
            self.sink.clone(),
            Arc::clone(&current_plugin),
            &autocomplete_registry,
        )?;
        terminal_input::install_on_terminal_input(
            &lua,
            weak_host,
            self.sink.clone(),
            Arc::clone(&current_plugin),
            &terminal_hook_registry,
        )?;
        stdlib::install(&lua)?;
        // Last: lock down the shared tables. Everything above runs
        // build-time writes through plain `Table::set`, which would
        // trip the read-only `__newindex` guards.
        freeze_shared_tables(&lua)?;
        owner.spawn(lua)?;
        let eval = Arc::new(EvalState {
            sink: self.sink.clone(),
            plugin_envs,
            current_plugin,
            ceilings,
            grants,
            capability_config,
            enabled: self.enabled,
            disabled: self.disabled,
            plugin_config: self.plugin_config,
            state_dir: self.state_dir,
            script_budget: self.script_budget,
            defaults: self.defaults,
            user_dir: self.user_dir,
            capabilities: cap_registry,
            keymaps,
            keybindings: self.keybindings,
            options: options.clone(),
        });
        Ok(PluginRuntime {
            host,
            eval,
            sink: self.sink,
            tools: tool_registry,
            tool_overrides: tool_override_registry,
            renames: rename_registry,
            commands: command_registry,
            command_overrides: command_override_registry,
            providers: provider_registry,
            widgets: widget_registry,
            status: status_map,
            acp_agents,
            acp_owners,
            mcp_servers,
            mcp_owners,
            mcp_restart,
            usage: usage_snapshot,
            compact_request: compact_slot,
            session_list: session_list_slot,
            fork_request: fork_slot,
            session_ops: session_ops_slot,
            pending_messages: pending_messages_slot,
            bridge: bridge_slot,
            slots,
            block_renderers: block_renderer_map,
            autocomplete: autocomplete_registry,
            terminal_hooks: terminal_hook_registry,
            registry: registry_slot,
            hooks: hook_slot,
            autocmds,
            options,
            session_entries,
            switch_request,
            pending_notifies,
            notify_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            environments,
        })
    }
}
