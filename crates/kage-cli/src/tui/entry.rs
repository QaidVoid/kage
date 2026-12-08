//! Interactive TUI entry point: `run_tui`.

use std::collections::HashMap;
use std::io::Write as _;

use super::*;

use kage_core::ThinkingLevel;
use kage_core::options::{OptionStore, OptionValue};
use kage_core::protocol::{Envelope, NoticeLevel};

use kage_tui::TranscriptScope;

/// Drop into the interactive TUI, on the recorded session at `resume`
/// when given, the way the session picker resumes one. The TUI speaks
/// ACP: by default to the user's shared host, started when it is not
/// running, with `--standalone` or where the shared host cannot be used
/// to a private host in this process, and with `KAGE_LINK=acp` to a
/// `kage rpc` child. Returns the appropriate process exit code once the
/// user quits.
pub fn run_tui(
    model: Option<&str>,
    system: &str,
    resume: Option<&std::path::Path>,
    yolo: bool,
    standalone: bool,
    no_session: bool,
) -> ExitCode {
    if std::env::var_os("KAGE_LINK").is_some_and(|link| link == "acp") {
        return super::acp::run(
            model,
            system,
            resume,
            yolo,
            no_session,
            super::acp::Upstream::Child,
        );
    }
    let workdir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    crate::trust::confirm_project_trust(&workdir);
    super::acp::run(
        model,
        system,
        resume,
        yolo,
        no_session,
        super::acp::Upstream::Decide { standalone },
    )
}

/// Load the layered config for `workdir` and seed the options from it
/// before any Lua runs, so `init.lua` overrides them. Option values
/// that do not apply are shown in `buffer` and keep their defaults.
/// `None` once a config error that must stop kage is printed.
pub(super) fn startup_config(
    workdir: &std::path::Path,
    buffer: &kage_tui::SharedBuffer,
) -> Option<(kage_core::config::Config, kage_plugin::SharedOptions)> {
    let config = match kage_core::config::Config::load_layered(workdir) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("kage: {e}");
            return None;
        }
    };
    // Structurally broken permission rules are a hard error: kage
    // would silently misapply them otherwise. Mirrors the providers
    // validation in `build_provider_registry`.
    if let Err(e) = config.permissions.validate() {
        eprintln!("kage: {e}");
        return None;
    }
    if let Err(e) = config.shell.validate() {
        eprintln!("kage: {e}");
        return None;
    }
    let (store, option_errors) = OptionStore::from_config(&config);
    for err in option_errors {
        let mut buf = lock(buffer);
        buf.push_custom("kage:error", format!("config: {err}"), false);
    }
    Some((config, Arc::new(Mutex::new(store))))
}

/// What the App runs with, whichever engine it drives.
pub(super) struct Frontend {
    pub(super) buffer: kage_tui::SharedBuffer,
    pub(super) toasts: kage_tui::SharedToasts,
    pub(super) options: kage_plugin::SharedOptions,
    pub(super) config: kage_core::config::Config,
    pub(super) workdir: PathBuf,
    pub(super) plugins: Option<Arc<PluginRuntime>>,
    pub(super) mirror: Arc<Mutex<Mirror>>,
    /// App child session id to the wire id the child's transcript is
    /// recorded under, kept by the ACP pump for the agent loader.
    pub(super) child_files: Arc<Mutex<HashMap<kage_core::SessionId, String>>>,
    pub(super) requests: mpsc::Sender<RunRequest>,
    pub(super) events: mpsc::Receiver<Envelope>,
    pub(super) dialogs: mpsc::Receiver<PluginDialog>,
    pub(super) refresh: mpsc::Receiver<PluginRefresh>,
    /// The feed an ACP connection's pump fills.
    pub(super) acp_feed: Arc<dyn kage_tui::AcpFeed>,
    /// The App's wake channel, shared with the connection that feeds it.
    pub(super) wake: (
        crossbeam_channel::Sender<()>,
        crossbeam_channel::Receiver<()>,
    ),
    /// The model the status line shows until the engine reports one.
    pub(super) model: String,
    pub(super) model_choices: Vec<PickItem>,
    /// Fresh model lists after the model lists were refreshed.
    pub(super) model_updates: mpsc::Receiver<Vec<PickItem>>,
    pub(super) plugin_commands: Vec<kage_tui::command::PluginCommand>,
    pub(super) skills: Vec<kage_core::Skill>,
    /// Lines the start card shows.
    pub(super) notices: Vec<(NoticeLevel, String)>,
    /// The session the TUI starts on.
    pub(super) session: kage_core::SessionId,
    /// Whether this run records the session it opens.
    pub(super) recorded: bool,
}

impl Frontend {
    /// Run the App until the user quits, call `stop` once the screen is
    /// restored, and print the exit summary.
    pub(super) fn run(self, stop: impl FnOnce()) -> ExitCode {
        let mut tui = match Tui::enter() {
            Ok(t) => t,
            Err(e) => {
                eprintln!("kage: failed to enter raw mode: {e}");
                return ExitCode::from(1);
            }
        };
        let recorded = self.recorded;
        let options = Arc::clone(&self.options);
        let mirror = Arc::clone(&self.mirror);
        let mut app = self.into_app();
        let result = app.run(&mut tui);
        let width = tui.terminal().size().map_or(80, |size| size.width);
        let buffer = app.root_buffer();
        drop(tui);
        drop(app);
        stop();
        match result {
            Ok(_) => {
                print_exit_summary(&buffer, width, &options, lock(&mirror).path(), recorded);
                ExitCode::SUCCESS
            }
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "kage: tui error: {e}");
                ExitCode::from(1)
            }
        }
    }

    fn into_app(self) -> App {
        let mut app = App::new(self.buffer.clone(), self.requests);
        app.set_host_log(crate::host_client::diag_log());
        app.set_model_choices(self.model_choices);
        app.set_model_choices_source(self.model_updates);
        app.set_history(crate::history::load(&notification_host_log(
            self.toasts.clone(),
        )));
        app.set_status_model(Arc::new(Mutex::new(self.model)));
        app.set_engine_events(self.events);
        app.set_plugin_commands(self.plugin_commands);
        app.set_skills(self.skills);
        // `:login` runs the interactive credential flow in the real
        // terminal (the App suspends itself around the call) and then
        // refreshes providers through the worker.
        {
            let config_for_login = self.config.clone();
            app.set_login_runner(std::sync::Arc::new(move |provider| {
                let ok = crate::auth::run_login(provider, &config_for_login) == ExitCode::SUCCESS;
                if ok && let Some(provider) = provider {
                    let _ = crate::state::clear_auth_failure(provider);
                }
                ok
            }));
        }
        // `/mcp login` runs the flow of `kage mcp login` the same way, and
        // the App restarts the server once it succeeds.
        {
            let mut servers = self.config.mcp.servers.clone();
            if let Some(rt) = self.plugins.as_ref() {
                servers.extend(rt.registered_mcp_servers());
            }
            app.set_mcp_login_runner(std::sync::Arc::new(move |server| {
                crate::mcp_auth::tui_login(server, &servers)
            }));
        }
        app.set_workdir(self.workdir.clone());
        if let Ok(dir) = crate::themes_dir() {
            app.set_themes_dir(dir);
        }
        let setter = self.plugins.clone().map(|rt| {
            Box::new(move |name: &str, value: OptionValue| {
                rt.set_option(name, value).map_err(|e| e.to_string())
            }) as kage_tui::OptionSetter
        });
        app.set_options(Arc::clone(&self.options), setter);
        if let Some(rt) = self.plugins.as_ref() {
            app.attach_plugins(rt);
        }
        app.set_plugin_dialog(self.dialogs);
        app.set_plugin_refresh(self.refresh);
        app.set_acp_feed(self.acp_feed);
        app.set_wake(self.wake);
        app.set_toasts(self.toasts.clone());
        app.set_session_usage(shared_session_usage());
        app.set_status_session_id(self.session.to_string().chars().take(8).collect());
        let permissions = if self.config.permissions.is_default() {
            "built-in tools run without asking"
        } else {
            "configured rules"
        };
        let start = kage_tui::StartInfo {
            sessions: Vec::new(),
            notices: self.notices,
            permissions: permissions.to_owned(),
        };
        wire_sessions(&mut app, &self.workdir, &self.mirror, &self.child_files);
        app.set_start_info(start);
        app
    }
}

/// Sets its flag when dropped: the startup scan is done, or panicked,
/// and the App's listings need not wait on it any more.
struct Warmed(Arc<std::sync::atomic::AtomicBool>);

impl Drop for Warmed {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

/// Give the App the recorded sessions of `workdir` for its start card,
/// picker and tree, and a loader for agent transcripts beside the
/// session file `mirror` points at. Child transcripts are recorded
/// under their wire id, which `child_files` maps the App's own child
/// session ids onto.
fn wire_sessions(
    app: &mut App,
    workdir: &std::path::Path,
    mirror: &Arc<Mutex<Mirror>>,
    child_files: &Arc<Mutex<HashMap<kage_core::SessionId, String>>>,
) {
    if let Ok(dir) = crate::sessions_dir() {
        let sessions_cache = Arc::new(Mutex::new(kage_session::SessionCache::default()));
        // The first paint must not wait on the scan: the start card's
        // recent sessions arrive on this channel once the thread is
        // done, and the warmed cache makes the first Ctrl+S quick.
        let (sessions_tx, sessions_rx) = mpsc::channel();
        let scan_dir = dir.clone();
        let scan_workdir = workdir.to_path_buf();
        let scan_cache = Arc::clone(&sessions_cache);
        let scan_warmed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let warmed = Warmed(Arc::clone(&scan_warmed));
        thread::spawn(move || {
            // The scan holds the shared cache, so a picker opened
            // meanwhile waits for it rather than reading every file
            // again; the App defers its own listings until `warmed`.
            let choices =
                list_session_choices(&scan_dir, &scan_workdir, false, &mut lock(&scan_cache));
            drop(warmed);
            let _ = sessions_tx.send(choices);
        });
        let tree_dir = dir.clone();
        let tree_mirror = Arc::clone(mirror);
        let lister_workdir = workdir.to_path_buf();
        app.set_session_lister(Box::new(move |all| {
            list_session_choices(&dir, &lister_workdir, all, &mut lock(&sessions_cache))
        }));
        app.set_session_tree_source(Box::new(move || {
            list_session_nodes(&tree_dir, lock(&tree_mirror).path())
        }));
        app.set_start_sessions(sessions_rx);
        app.set_sessions_warmed(scan_warmed);
    }
    let loader_mirror = Arc::clone(mirror);
    let loader_children = Arc::clone(child_files);
    app.set_agent_loader(Box::new(move |session| {
        let wire = lock(&loader_children).get(&session).cloned()?;
        let root = lock(&loader_mirror).path()?.to_path_buf();
        let replay = kage_session::replay(&kage_session::layout::agent_file(&root, &wire)).ok()?;
        Some(kage_tui::StoredAgent {
            messages: replay.history,
            compacted_agents: replay.compacted_agents,
        })
    }));
}

/// Print what stays in the terminal once the alt screen is gone: the
/// transcript `transcript_on_exit` asks for at `width`, then the
/// session file when this run recorded one. Nothing runs any more, so
/// live text is finished and unfinished tool calls and agent cards read
/// as interrupted. Write errors are dropped, so a terminal that went
/// away or turned non-blocking cannot panic the exit.
fn print_exit_summary(
    buffer: &kage_tui::SharedBuffer,
    width: u16,
    options: &kage_plugin::SharedOptions,
    session: Option<&std::path::Path>,
    recorded: bool,
) {
    let scope = lock(options)
        .get("transcript_on_exit")
        .and_then(OptionValue::as_str)
        .and_then(TranscriptScope::parse)
        .unwrap_or(TranscriptScope::Full);
    let transcript = {
        let mut buffer = lock(buffer);
        buffer.finish_streaming();
        buffer.interrupt_running_tools();
        kage_tui::transcript::render(&mut buffer, width, scope)
    };
    let mut out = std::io::stdout().lock();
    if !transcript.is_empty() {
        let _ = writeln!(out, "{transcript}\n");
    }
    if let Some(path) = saved_session(session, recorded) {
        let _ = writeln!(out, "session saved to {}", path.display());
        if let Some(id) = crate::engine::session_id_of(path) {
            let _ = writeln!(out, "resume it with `kage resume {id}`");
        }
    }
}

/// The session file the exit summary names: the mirror's path when this
/// run recorded it and the file exists.
fn saved_session(session: Option<&std::path::Path>, recorded: bool) -> Option<&std::path::Path> {
    session.filter(|path| recorded && path.exists())
}

/// Read the options that apply when a session starts: the loop config
/// and the thinking level. Called after the runtime loaded `init.lua`,
/// so values set there reach the first session.
pub(crate) fn startup_options(
    options: &kage_plugin::SharedOptions,
) -> (LoopConfig, Option<ThinkingLevel>) {
    let store = lock(options);
    let mut loop_cfg = LoopConfig::default();
    if let Some(threshold) = store
        .get("compaction_threshold")
        .and_then(OptionValue::as_float)
    {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "the threshold is a fraction that f32 holds"
        )]
        {
            loop_cfg.compaction_threshold = threshold as f32;
        }
    }
    if let Some(reserve) = store
        .get("compaction_reserve_tokens")
        .and_then(OptionValue::as_int)
    {
        loop_cfg.compaction_reserve_tokens = u32::try_from(reserve).unwrap_or(0);
    }
    if let Some(retries) = store
        .get("max_provider_retries")
        .and_then(OptionValue::as_int)
    {
        loop_cfg.max_provider_retries = u32::try_from(retries).unwrap_or(0);
    }
    let thinking = store
        .get("thinking_level")
        .and_then(OptionValue::as_str)
        .and_then(ThinkingLevel::parse);
    (loop_cfg, thinking)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_session_requires_a_recorded_run_and_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, b"").unwrap();
        assert_eq!(saved_session(Some(&path), true), Some(path.as_path()));
        assert_eq!(saved_session(Some(&path), false), None);
        let missing = dir.path().join("missing.jsonl");
        assert_eq!(saved_session(Some(&missing), true), None);
        assert_eq!(saved_session(None, true), None);
    }
}
