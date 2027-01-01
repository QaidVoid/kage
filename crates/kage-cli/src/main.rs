//! kage CLI binary.
//!
//! Layering: top of the workspace; depends on every library crate it uses.
//!
//! Without a subcommand kage opens the interactive TUI. Print mode (`-p`)
//! runs a single prompt through the agent loop, streams the reply to
//! stdout, and exits. Subcommands:
//!
//! - `list`, `resume`, `fork` and `search` work on the recorded sessions
//!   under `$XDG_DATA_HOME/kage/sessions/`.
//! - `auth` manages saved provider credentials, and `init` is the
//!   first-run setup wizard.
//! - `doctor` diagnoses the install, and `trust` trusts a project config.
//! - `providers` lists the provider ids kage knows and which config
//!   tables may name each.
//! - `models` manages the model catalog, and `plugin` the plugins
//!   directory and installs from kura, the plugin registry.
//! - `rpc` serves the Agent Client Protocol over stdio, and `serve`
//!   serves it over WebSocket behind a token, so editors and ACP
//!   clients drive kage locally or over the network; `serve` also
//!   serves the web client bundle at `/` from `--web-dir`. `mcp` serves
//!   the built-in tools over the Model Context Protocol and logs in to
//!   MCP servers.
//! - `completions` and the hidden `gen-manpage` generate shell and man
//!   page files.

/// mimalloc hands freed memory back to the system. glibc's allocator
/// keeps the peak of a long session's resume for the life of the
/// process, and musl's is slow. It is built not to ask for transparent
/// huge pages, which made each touched arena region resident as a 2 MiB
/// page, several megabytes for an idle process. A kernel that applies
/// huge pages to every mapping still does so.
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod agents;
mod auth;
mod chatgpt;
mod config_cmd;
mod config_watch;
mod custom_models;
mod doctor;
mod engine;
mod file_change;
mod goal;
mod history;
#[cfg(unix)]
mod host_client;
/// The TUI's diagnostics sink where no shared host runs.
#[cfg(not(unix))]
mod host_client {
    use std::sync::{Arc, Mutex};

    use kage_plugin::{HostLog, LogLevel, SharedHostLog};

    /// Drops the TUI's diagnostic lines, since no host log exists here.
    struct NoHostLog;

    impl HostLog for NoHostLog {
        fn notify(&mut self, _message: &str) {}
        fn log(&mut self, _level: LogLevel, _message: &str) {}
    }

    /// A sink for the TUI's own diagnostics, which drops them.
    #[must_use]
    pub(crate) fn diag_log() -> SharedHostLog {
        Arc::new(Mutex::new(Box::new(NoHostLog) as Box<dyn HostLog + Send>))
    }
}
mod init;
mod mcp;
mod mcp_auth;
mod model_refresh;
mod opener;
mod packages;
mod paths;
mod permissions;
mod plugin_cmd;
mod plugins;
mod providers;
mod rpc;
mod runtime_env;
mod serve;
#[cfg(unix)]
mod shared_host;
mod state;
// The Stav caches and the converters an explicit migration runs.
#[allow(dead_code)]
mod stav_cache;
mod theme_cmd;
mod title;
mod trust;
mod tui;

use kage_core::permissions::PermissionMode;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use chrono::Utc;
use clap::{Parser, Subcommand};
use kage_loop::AgentContext;
use kage_session::{EntryId, FORMAT_VERSION, Header, SessionId, SessionSummary, SessionWriter};

pub(crate) use paths::{
    cache_root, checkpoints_dir, config_dir, data_root, models_cache_path, plugins_dir,
    sessions_dir, state_root, themes_dir,
};
pub(crate) use providers::{
    NO_CREDENTIALS_MESSAGE, NO_MODEL_MESSAGE, build_provider_registry,
    build_provider_registry_with_log, configured_default_model, default_model, has_usable_provider,
    validate_providers,
};

use crate::engine::component_catalog::reference::Artifact;

/// The system prompt role when `--system` is not given.
pub(crate) const DEFAULT_SYSTEM: &str = "You are kage, a helpful coding agent.";

/// kage: a fast, hackable coding agent.
#[derive(Parser, Debug)]
#[command(
    name = "kage",
    version = env!("KAGE_VERSION"),
    about = "A fast, hackable coding agent for your terminal, editor and browser",
    long_about = None
)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "flags are naturally flat booleans on the command line"
)]
struct Cli {
    /// Subcommand. With no subcommand, `-p/--print` runs print mode;
    /// with neither, the interactive TUI opens.
    #[command(subcommand)]
    command: Option<Command>,

    /// Run a single prompt through the agent loop and stream the response
    /// to stdout.
    #[arg(short = 'p', long = "print")]
    print: Option<String>,

    /// Provider-qualified model id (`provider/model`). Defaults to
    /// `provider.default_model` when its provider has credentials,
    /// then the last model you used, then the first available
    /// provider's preferred model.
    #[arg(short = 'm', long = "model", value_parser = model_arg)]
    model: Option<String>,

    /// System prompt to prepend.
    #[arg(long = "system", default_value = DEFAULT_SYSTEM)]
    system: String,

    /// Disable session recording. By default every run writes a JSONL
    /// session file under `$XDG_DATA_HOME/kage/sessions/`, in a directory
    /// for its project: `<project>/<session-id>.jsonl`.
    #[arg(long = "no-session")]
    no_session: bool,

    /// Permission mode the session starts in: `ask`, `accept-edits`,
    /// `plan`, `dont-ask` or `bypass`. Without it, `permissions.mode` in
    /// the config decides, else `accept-edits`.
    #[arg(long = "permission-mode", value_name = "MODE", value_parser = PermissionMode::parse)]
    permission_mode: Option<PermissionMode>,

    /// Short for `--permission-mode bypass`: every tool call runs without
    /// asking, MCP servers included. A deny rule still refuses.
    #[arg(long, conflicts_with = "permission_mode")]
    yolo: bool,

    /// Run a private host inside this process instead of sharing the
    /// per-user host. A private host also runs when `host.share =
    /// false`, or where the shared host cannot run on this platform.
    #[arg(long)]
    standalone: bool,

    /// Emit one JSON object per event on stdout instead of plain text.
    /// Only meaningful with `-p/--print`. Each line carries the event's
    /// `type` (such as `text_delta`, `tool_call_start`, `message_appended`,
    /// or `run_ended`) plus the `session` it belongs to and a per-session
    /// `seq` number, so external tools can parse the agent's output
    /// without screen-scraping.
    #[arg(long = "json", requires = "print")]
    json: bool,
}

#[derive(Subcommand, Debug)]
pub(crate) enum Command {
    /// List recorded sessions in `$XDG_DATA_HOME/kage/sessions/`.
    List,
    /// Move flat session history into project directories. Stop every Kage
    /// process first, including shared hosts and older versions. Back up
    /// the sessions directory before migrating. Normal commands continue
    /// to discover flat history without moving it.
    MigrateSessions {
        /// Confirm that every Kage process is stopped. Locks cannot make
        /// relocation safe while older versions are running.
        #[arg(long, required = true)]
        offline: bool,
    },
    /// Resume a recorded session, appending new entries to the same file.
    Resume {
        /// Session id or unique prefix. Mutually exclusive with --last.
        id: Option<String>,
        /// Resume the most recently created session of the current
        /// directory.
        #[arg(long = "last", conflicts_with = "id")]
        last: bool,
        /// New user prompt to append in print mode. Without it the
        /// session opens in the interactive TUI.
        #[arg(short = 'p', long = "print")]
        print: Option<String>,
        /// Override the recorded model. Defaults to the model the session
        /// was last using.
        #[arg(short = 'm', long = "model", value_parser = model_arg)]
        model: Option<String>,
        /// Emit one JSON object per event on stdout instead of plain
        /// text. Same format as the top-level `--json` flag.
        #[arg(long = "json", requires = "print")]
        json: bool,
    },
    /// Fork a recorded session at a specific entry into a new session file.
    Fork {
        /// Source session id or unique prefix.
        id: String,
        /// Entry id (or unique prefix) to fork at; everything up through
        /// this entry is copied into the new session.
        #[arg(long = "at")]
        at: String,
    },
    /// Full-text search recorded sessions.
    Search {
        /// Words or quoted phrases; every one must match. A word also
        /// matches longer words it starts, and a phrase matches exactly.
        query: String,
    },
    /// Manage saved provider API credentials.
    Auth {
        /// Auth subcommand.
        #[command(subcommand)]
        action: AuthAction,
    },
    /// First-run setup wizard. Creates `~/.config/kage/kage.config.stav`,
    /// scaffolds the data directories, and offers to save a provider
    /// API key. Idempotent: rerunning without `--force` keeps any
    /// existing config in place.
    Init {
        /// Overwrite an existing `~/.config/kage/kage.config.stav` instead of
        /// keeping it.
        #[arg(long = "force")]
        force: bool,
        /// Skip every prompt. Useful for scripted bootstrap; will
        /// still write a fresh config when one is missing but never
        /// asks for an API key.
        #[arg(long = "non-interactive")]
        non_interactive: bool,
    },
    /// Diagnose the kage install: parses config, lists available
    /// providers, validates plugins, probes each MCP server.
    /// Exit code is `0` when no check fails, `1` otherwise.
    Doctor,
    /// List the provider ids this kage knows: the builtins and the
    /// catalog, with the wire protocol each speaks and whether
    /// `providers.overrides.<id>` may override it or `providers.custom.<id>`
    /// may take its id. Custom providers from the config are not
    /// listed.
    Providers {
        /// Print one JSON object, `{"providers": [...]}`, whose
        /// entries carry `id`, `api`, `override` and `custom`.
        #[arg(long = "json")]
        json: bool,
    },
    /// Render the `kage(1)` manpage from the clap CLI definition and
    /// write it to `--out` (default `man/kage.1`). Hidden because it
    /// is a developer / packager command: end users read the
    /// committed file at `man/kage.1`.
    #[command(hide = true)]
    GenManpage {
        /// Destination path for the generated manpage.
        #[arg(long = "out", default_value = "man/kage.1")]
        out: PathBuf,
        /// Compare the rendered page against the file at `--out` and
        /// fail when they differ, instead of writing. The CI man-page
        /// gate runs this so a CLI change without a page refresh is
        /// caught before it ships.
        #[arg(long = "check")]
        check: bool,
    },
    /// Print a shell completion script for `kage` to stdout.
    ///
    /// Pipe it to `source` (bash, zsh) or redirect it into your
    /// shell's completion directory (fish, elvish), as in these
    /// examples:
    ///
    ///   `source <(kage completions bash)`
    ///
    ///   `kage completions fish > ~/.config/fish/completions/kage.fish`
    Completions {
        /// Target shell.
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Agent Client Protocol server: speak JSON-RPC over stdio so an
    /// editor (Zed, Neovim, ...) can drive kage. Messages are
    /// newline-delimited JSON. Each request is answered, and loop
    /// progress is streamed back as ACP `session/update` notifications.
    Rpc(RpcArgs),
    /// Serve the Agent Client Protocol over WebSocket so remote editors
    /// and ACP clients can drive kage over the network. One endpoint
    /// (`/acp`) behind a bearer token; every connection shares one
    /// engine. The same listener serves the web client bundle at `/`,
    /// so a browser needs only the page URL and the token. The startup
    /// output names the private `connect.txt` file that holds the
    /// connect URL; the token is never logged.
    Serve {
        /// Provider-qualified model id (`provider/model`). Defaults
        /// the same way as the top-level `-m`.
        #[arg(short = 'm', long = "model", value_parser = model_arg)]
        model: Option<String>,
        /// System-prompt role override forwarded to the agent loop.
        #[arg(long = "system", default_value = "")]
        system: String,
        /// Address to bind. Loopback by default; a non-loopback
        /// address prints a warning because kage itself has no TLS.
        #[arg(long = "host", default_value = "127.0.0.1")]
        host: String,
        /// TCP port to bind. `0` picks a free port and the connect
        /// URL shows it.
        #[arg(long = "port", default_value_t = serve::DEFAULT_PORT)]
        port: u16,
        /// Replace the stored token with a fresh one before serving,
        /// so every client holding the old connect URL must be sent
        /// the new one.
        #[arg(long = "rotate-token")]
        rotate_token: bool,
        /// Directory with the web client bundle to serve at `/` (built
        /// from `crates/kage-desktop`). Defaults to
        /// `$XDG_DATA_HOME/kage/web`. A missing or empty directory only
        /// disables the web UI; `/acp` keeps working.
        #[arg(long = "web-dir")]
        web_dir: Option<PathBuf>,
        /// Download the web client bundle matching this kage into the
        /// web directory, replacing what is there, then serve.
        #[arg(long = "fetch-web")]
        fetch_web: bool,
    },
    /// Trust the current directory's `.kage/kage.config.stav`. Until a
    /// project is trusted, only its `ui`, `keybindings`, `loop`,
    /// `agents`, `provider.default_model` and `plugins.disabled`
    /// keys apply; every other key is ignored.
    /// Trust covers the ignored values as they are now, so editing
    /// one of them asks again. Editing a safe key never asks.
    /// The `trust` table of the user config trusts whole
    /// directories up front, so projects under them never prompt.
    Trust {
        /// Forget the trust recorded for this directory.
        #[arg(long)]
        revoke: bool,
    },
    /// Manage the model catalog. kage ships a snapshot of the curated
    /// catalog; `kage models refresh` fetches a newer one into the model
    /// cache, which later runs use in place of the snapshot's model
    /// entries.
    Models {
        /// Models sub-action.
        #[command(subcommand)]
        action: ModelsAction,
    },
    /// Explain where the settings in effect come from, or convert the
    /// `config.toml` of an older kage.
    Config {
        /// Config sub-action.
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Check a theme you are writing.
    Theme {
        /// Theme sub-action.
        #[command(subcommand)]
        action: ThemeAction,
    },
    /// Manage plugins: list them, install and update packages from the
    /// plugin registry (kura unless `plugins.registry` names
    /// another), grant capabilities, and turn plugins on or off.
    Plugin {
        /// Plugin sub-action.
        #[command(subcommand)]
        action: PluginAction,
    },
    /// Model Context Protocol: expose kage's built-in tools to another
    /// agent over stdio (newline-delimited JSON-RPC) with `kage mcp
    /// serve`, or log in to remote MCP servers that need OAuth.
    Mcp {
        /// MCP sub-action.
        #[command(subcommand)]
        action: McpAction,
    },
    /// The shared host: one kage engine per user that local clients
    /// connect to. Clients start it when they need it, and it exits once
    /// it has had no clients and no work for a while.
    Host {
        /// Host sub-action.
        #[command(subcommand)]
        action: HostAction,
    },
}

/// Arguments of `kage rpc`.
#[derive(clap::Args, Debug)]
pub(crate) struct RpcArgs {
    /// Provider-qualified model id (`provider/model`). Defaults
    /// the same way as the top-level `-m`.
    #[arg(short = 'm', long = "model", value_parser = model_arg)]
    pub(crate) model: Option<String>,
    /// System-prompt role override forwarded to the agent loop.
    #[arg(long = "system", default_value = "")]
    pub(crate) system: String,
    /// A file whose contents are appended to the system prompt.
    ///
    /// For a prompt too long or too private to spell out on the
    /// command line, which `/proc/<pid>/cmdline` publishes to every
    /// user on the host. Read once, before any session starts; a
    /// file that cannot be read is an error rather than a session
    /// that starts without its instructions.
    #[arg(long = "system-file", value_name = "PATH")]
    pub(crate) system_file: Option<PathBuf>,
    /// Permission mode every session starts in: `ask`, `accept-edits`,
    /// `plan`, `dont-ask` or `bypass`. A client may still change it.
    #[arg(long = "permission-mode", value_name = "MODE", value_parser = PermissionMode::parse)]
    pub(crate) permission_mode: Option<PermissionMode>,
    /// Short for `--permission-mode bypass`: every tool call runs
    /// without asking, MCP servers included. A deny rule still refuses.
    #[arg(long, conflicts_with = "permission_mode")]
    pub(crate) yolo: bool,
    /// Run a private engine instead of sharing the per-user host.
    /// Implied by `-m`, `--system`, `--system-file`, `--permission-mode`
    /// and `--yolo`, which configure an engine, and by
    /// `KAGE_STANDALONE=1`.
    #[arg(long)]
    pub(crate) standalone: bool,
}

/// Sub-actions of `kage host`.
#[derive(Subcommand, Debug)]
pub(crate) enum HostAction {
    /// Run the shared host in the foreground. Exits at once when another
    /// host is already running.
    Run {
        /// Seconds without clients or work before the host exits.
        /// Defaults to `host.idle_timeout_secs`, 600 unless configured.
        #[arg(long = "idle-secs", value_parser = clap::value_parser!(u64).range(1..))]
        idle_secs: Option<u64>,
        /// Leave the starting process's session. Clients that start the
        /// host pass this.
        #[arg(long, hide = true)]
        detached: bool,
    },
    /// Show whether the shared host runs, with its process id, version,
    /// start time and log file. Exits 1 when no host runs.
    Status,
    /// Stop the shared host: SIGTERM, then SIGKILL if it has not exited
    /// after 10 seconds. Its clients are disconnected, and running turns
    /// are cancelled.
    Stop,
    /// Print the shared host's log.
    Logs,
}

#[derive(Subcommand, Debug)]
pub(crate) enum ModelsAction {
    /// Download the curated model catalog into
    /// `$XDG_CACHE_HOME/kage/models.json`, and with a `ChatGPT` sign-in
    /// the plan's models into `chatgpt-models.json` beside it. It can
    /// add models and update their metadata, never provider endpoints
    /// or credentials. A running kage also refreshes them on its own
    /// unless `models.auto_refresh = false`.
    Refresh {
        /// Read the catalog from here instead of the published feed. A
        /// `file://` URL reads a local file, which is how an offline run
        /// or a test pins a catalog. The `KAGE_CATALOG_URL`
        /// environment variable sets the same thing.
        #[arg(long)]
        source: Option<String>,
        /// Read the source as the published Stav artifact and write the
        /// Stav catalog cache, `models.cache.stav`, instead of the JSON
        /// one. Hidden while the loader reads the JSON cache.
        #[arg(long, hide = true)]
        stav: bool,
    },
    /// List the models a provider endpoint serves. Names a saved
    /// provider to test its saved settings; the flags fill what the
    /// config leaves out, or probe an endpoint that is not configured.
    Fetch {
        /// Provider id: a `providers.overrides.<id>` entry, an override, or a
        /// builtin such as `openai` or `anthropic`.
        provider: String,
        /// Endpoint base URL, when the provider has none saved.
        #[arg(long)]
        base_url: Option<String>,
        /// Wire protocol: openai, anthropic or gemini. Guessed from
        /// the provider when omitted.
        #[arg(long)]
        kind: Option<String>,
        /// API key, used for this request only.
        #[arg(long)]
        api_key: Option<String>,
        /// Environment variable that holds the API key.
        #[arg(long)]
        api_key_env: Option<String>,
        /// The URL the model list is read from, when the endpoint's
        /// own will not do - a models.dev-style directory document,
        /// say. Overrides the provider's saved models URL. A key and
        /// headers are only sent when it shares the base URL's host
        /// and port.
        #[arg(long)]
        models_url: Option<String>,
        /// Save the fetched models for the custom provider `PROVIDER`:
        /// the ids it does not list yet are added, and the listed ones
        /// keep their settings. The provider must be configured already.
        /// Registered providers keep their models in the catalog
        /// instead. A provider with a saved `models_url` keeps its list
        /// in the cache, so `--save` writes that instead.
        #[arg(long)]
        save: bool,
    },
}

/// Sub-actions of `kage config`.
#[derive(Subcommand, Debug)]
pub(crate) enum ConfigAction {
    /// Print the effective settings with their provenance: the layer,
    /// and within it the file and line or the environment variable,
    /// each value came from, plus the values it displaced. Secrets are
    /// redacted. With a dotted path, only that subtree.
    Explain {
        /// Explain only the value at this dotted path, such as
        /// `ui.mouse` or `providers.custom.local`.
        path: Option<String>,
    },
    /// Convert the files of an older kage to Stav: `config.toml`, yours
    /// and the one of the project in the current directory, and your
    /// saved credentials, trusted projects and state. The old files stay
    /// as they are.
    Migrate,
}

#[derive(Subcommand, Debug)]
pub(crate) enum ThemeAction {
    /// Check that a theme loads, and name the text colors that are hard
    /// to read on their background. Exits 1 when there is something to
    /// fix.
    Check {
        /// The name of a theme, or the path of a `.theme.stav` file.
        theme: String,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum PluginAction {
    /// List installed plugins: kind, version, where each came from, and
    /// whether it is disabled, edited or has an update.
    List,
    /// Search the registry by name, description and tags. Without a
    /// query, list every package.
    Search {
        /// Words that must all match.
        query: Vec<String>,
        /// Fetch the index again instead of using the cached one.
        #[arg(long)]
        refresh: bool,
    },
    /// Show a registry package: its releases, capabilities and links.
    Info {
        /// Package name.
        name: String,
        /// Fetch the index again instead of using the cached one.
        #[arg(long)]
        refresh: bool,
    },
    /// Check a package you are writing the way an install does, without
    /// running it. Names the files a release holds.
    Check {
        /// The package's directory.
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// Print what a registry index says about the release, as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Install a package from the registry, checking every file against
    /// the index. Lists the capabilities it asks for and offers to grant
    /// them.
    Install {
        /// `name`, or `name@version` for a given release.
        package: String,
        /// Replace a script or local package of the same name, or
        /// discard local changes to an installed one.
        #[arg(long)]
        force: bool,
        /// Grant what the package asks for without asking.
        #[arg(long)]
        grant: bool,
    },
    /// Update packages installed from the registry to their newest
    /// release this kage can load.
    Update {
        /// Packages to update; every one when none is named.
        names: Vec<String>,
        /// Discard local changes to a package being updated.
        #[arg(long)]
        force: bool,
        /// Grant newly asked-for capabilities without asking.
        #[arg(long)]
        grant: bool,
    },
    /// Remove a plugin with everything you granted it. Asks before its
    /// folder is deleted. A linked package loses only its link.
    Remove {
        /// Plugin name.
        name: String,
        /// Delete the folder without asking.
        #[arg(long)]
        yes: bool,
    },
    /// Grant a plugin capabilities in `plugins.capabilities`. Without
    /// names, grants everything a package's kage.plugin.stav declares.
    Grant {
        /// Plugin name.
        name: String,
        /// Capabilities to grant.
        capabilities: Vec<String>,
    },
    /// Take capabilities back from a plugin; all of them without names.
    Revoke {
        /// Plugin name.
        name: String,
        /// Capabilities to revoke.
        capabilities: Vec<String>,
    },
    /// Let a disabled plugin load again.
    Enable {
        /// Plugin name.
        name: String,
    },
    /// Keep a plugin from loading without removing it, through
    /// `plugins.disabled`.
    Disable {
        /// Plugin name.
        name: String,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum McpAction {
    /// Serve kage's built-in tools as an MCP server over stdio. Calls
    /// are checked against `permissions`, and a tool whose verdict is
    /// `ask` is refused because there is no one to ask.
    Serve {
        /// Comma-separated built-in tools to expose. Unknown names are
        /// an error.
        #[arg(long, value_delimiter = ',', default_value = "read,grep,find,ls")]
        tools: Vec<String>,
    },
    /// Log in to a remote MCP server with OAuth. Prints the
    /// authorization URL, opens it in a browser when one is available,
    /// and waits for the browser to return, or for the redirected URL to
    /// be pasted on a machine without one. The token is stored in
    /// `$XDG_DATA_HOME/kage/kage.mcp-auth.stav` (mode 0600).
    Login {
        /// Server name from `mcp.servers.<name>`.
        server: String,
    },
    /// Forget the stored OAuth token of a remote MCP server.
    Logout {
        /// Server name from `mcp.servers.<name>`.
        server: String,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum AuthAction {
    /// Save an API key for a provider, prompting for it without echo.
    Login {
        /// Provider id, or a media tool name (`generate_image`,
        /// `edit_image`, `generate_speech`) for the key that tool
        /// sends to its `base_url`. Omit to pick from a list.
        provider: Option<String>,
    },
    /// Remove a saved API key.
    Logout {
        /// Provider id.
        provider: String,
    },
    /// Show which known and custom providers have credentials available.
    List,
}

/// Session-wide switches that apply whether the session is new or
/// resumed.
#[derive(Clone, Copy)]
pub(crate) struct SessionFlags {
    /// The permission mode to start in, instead of the configured one.
    pub(crate) mode: Option<PermissionMode>,
    /// Leave the session unrecorded.
    pub(crate) no_session: bool,
}

/// The settings a login reads the known providers from.
fn login_config() -> kage_core::config::Config {
    let mut config = kage_core::config::Config::load_default().unwrap_or_else(|error| {
        eprintln!("kage: config: {error}; custom providers unavailable for login");
        kage_core::config::Config::default()
    });
    packages::add_providers(&mut config);
    config
}

/// Dispatch a parsed subcommand. Lives outside [`main`] so its body
/// doesn't push the entry point past clippy's `too_many_lines`
/// threshold; the print-mode path below still runs from [`main`]
/// directly because it needs every local in scope.
pub(crate) fn run_subcommand(command: Command, standalone: bool, flags: SessionFlags) -> ExitCode {
    match command {
        Command::List => run_list(),
        Command::MigrateSessions { offline: _ } => migrate_sessions(),
        Command::Resume {
            id,
            last,
            print,
            model,
            json,
        } => config_error().unwrap_or_else(|| {
            run_resume(
                id.as_deref(),
                last,
                print.as_deref(),
                model.as_deref(),
                json,
                standalone,
                flags,
            )
        }),
        Command::Fork { id, at } => run_fork(&id, &at),
        Command::Search { query } => run_search(&query),
        Command::Auth { action } => match action {
            AuthAction::Login { provider } => auth::run_login(provider.as_deref(), &login_config()),
            AuthAction::Logout { provider } => auth::run_logout(&provider),
            AuthAction::List => auth::run_list(),
        },
        Command::Init {
            force,
            non_interactive,
        } => init::run(force, non_interactive),
        Command::Doctor => doctor::run(),
        Command::Providers { json } => providers::run_list(json),
        Command::GenManpage { out, check } => run_gen_manpage(&out, check),
        Command::Completions { shell } => run_completions(shell),
        Command::Rpc(args) => config_error().unwrap_or_else(|| run_rpc(&args)),
        Command::Serve {
            model,
            system,
            host,
            port,
            rotate_token,
            web_dir,
            fetch_web,
        } => config_error().unwrap_or_else(|| {
            serve::run(
                model.as_deref(),
                &system,
                &host,
                port,
                rotate_token,
                web_dir.as_deref(),
                fetch_web,
            )
        }),
        Command::Trust { revoke } => trust::run(revoke),
        Command::Models { action } => match action {
            ModelsAction::Refresh { source, stav } => run_models_refresh(source.as_deref(), stav),
            ModelsAction::Fetch {
                provider,
                base_url,
                kind,
                api_key,
                api_key_env,
                models_url,
                save,
            } => run_models_fetch(
                &provider,
                base_url.as_deref(),
                kind.as_deref(),
                api_key.as_deref(),
                api_key_env.as_deref(),
                models_url.as_deref(),
                save,
            ),
        },
        Command::Plugin { action } => plugin_cmd::run(action),
        Command::Config { action } => config_cmd::run(action),
        Command::Theme { action } => theme_cmd::run(&action),
        Command::Host { action } => {
            if matches!(action, HostAction::Run { .. }) {
                config_error().unwrap_or_else(|| run_host(&action))
            } else {
                run_host(&action)
            }
        }
        Command::Mcp { action } => match action {
            McpAction::Serve { tools } => mcp::run_serve(&tools),
            McpAction::Login { server } => mcp_auth::run_login(&server),
            McpAction::Logout { server } => mcp_auth::run_logout(&server),
        },
    }
}

/// Implement `kage models refresh`: download the catalog into the model
/// cache, and with a `ChatGPT` login the plan's model list into its own.
/// `source` overrides the published feed for this run only. With
/// `stav`, the source is read as the published Stav artifact and the
/// Stav catalog cache is written instead of the JSON one; the other
/// legs are unchanged.
fn run_models_refresh(source: Option<&str>, stav: bool) -> ExitCode {
    let dest = match if stav {
        crate::paths::stav_models_cache_path()
    } else {
        models_cache_path()
    } {
        Ok(path) => path,
        Err(e) => {
            eprintln!("kage: {e}");
            return ExitCode::from(1);
        }
    };
    let url = source.map_or_else(kage_provider::catalog::source::catalog_url, str::to_owned);
    let fetched = if stav {
        kage_provider::catalog::stav::refresh(&url, &dest)
    } else {
        kage_provider::catalog::refresh(&url, &dest)
    };
    let mut code = match fetched {
        Ok(count) => {
            println!("wrote {count} models to {}", dest.display());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("kage: models refresh: {e}");
            ExitCode::from(1)
        }
    };
    match chatgpt::refresh_plan_models() {
        Ok(Some((count, cache))) => {
            println!("wrote {count} ChatGPT plan models to {}", cache.display());
        }
        Ok(None) => {}
        Err(e) => {
            eprintln!("kage: models refresh: ChatGPT {e}");
            code = ExitCode::from(1);
        }
    }
    let mut config = match kage_core::config::Config::load_default_raw() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("kage: models refresh: {e}");
            return ExitCode::from(1);
        }
    };
    packages::add_providers(&mut config);
    let store = auth::AuthStore::load().unwrap_or_else(|_| auth::AuthStore::empty());
    for (id, _) in custom_models::listed_providers(&config) {
        match custom_models::refresh(id, &config, &store) {
            Ok(Some(count)) => println!("wrote {count} {id} models"),
            Ok(None) => println!("{id} models are current"),
            Err(e) => {
                eprintln!("kage: models refresh: {id}: {e}");
                code = ExitCode::from(1);
            }
        }
    }
    code
}

/// Implement `kage models fetch`: list the models a provider serves.
/// The user config and saved keys fill what the flags leave out, the
/// same way the settings screen's connection test resolves a provider.
/// With `--save`, the fetched models are merged into the saved custom
/// provider's entry, the way the form's Fetch fills its models table
/// before Save, or cached for a provider with a saved `models_url`.
fn run_models_fetch(
    provider: &str,
    base_url: Option<&str>,
    kind: Option<&str>,
    api_key: Option<&str>,
    api_key_env: Option<&str>,
    models_url: Option<&str>,
    save: bool,
) -> ExitCode {
    let mut config = match kage_core::config::Config::load_default_raw() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("kage: models fetch: {e}");
            return ExitCode::from(1);
        }
    };
    packages::add_providers(&mut config);
    let store = crate::auth::AuthStore::load().unwrap_or_else(|_| crate::auth::AuthStore::empty());
    let probe = kage_acp::acp::ProviderProbe {
        id: provider.to_owned(),
        kind: kind
            .filter(|kind| !kind.trim().is_empty())
            .map(str::to_owned),
        base_url: base_url
            .filter(|base| !base.trim().is_empty())
            .map(str::to_owned),
        api_key_env: api_key_env
            .filter(|env| !env.trim().is_empty())
            .map(str::to_owned),
        api_key: api_key.filter(|key| !key.is_empty()).map(str::to_owned),
        models_url: models_url
            .filter(|url| !url.trim().is_empty())
            .map(str::to_owned),
        ..kage_acp::acp::ProviderProbe::default()
    };
    let result = crate::rpc::probe::probe(&probe, &config, &store);
    println!("{}", result.message);
    if !result.ok {
        return ExitCode::from(1);
    }
    for model in &result.models {
        let name = match &model.name {
            Some(name) if !name.is_empty() && name != &model.id => format!(" ({name})"),
            _ => String::new(),
        };
        let context = model
            .context
            .map_or_else(|| "?".to_owned(), |n| n.to_string());
        let out = model
            .max_output
            .map_or_else(|| "?".to_owned(), |n| n.to_string());
        let input = model.input.join(",");
        let input = if input.is_empty() {
            String::new()
        } else {
            format!("  in {input}")
        };
        println!("{}{name}  ctx {context}  out {out}{input}", model.id);
    }
    let saved_url = config
        .providers
        .custom
        .get(provider)
        .and_then(|p| p.models_url.clone());
    if save && let Some(url) = saved_url {
        if models_url.is_some_and(|flag| flag.trim() != url) {
            eprintln!(
                "kage: models fetch: --save caches the list of the saved models_url; drop --models-url"
            );
            return ExitCode::from(1);
        }
        let cached = custom_models::cache_path(provider)
            .and_then(|path| custom_models::save(&path, &url, &result.models));
        match cached {
            Ok(Some(count)) => println!("cached {count} models; they refresh on their own"),
            Ok(None) => println!("the cached models are current"),
            Err(e) => {
                eprintln!("kage: models fetch: {e}");
                return ExitCode::from(1);
            }
        }
    } else if save {
        let saved = kage_core::config::Config::default_path().map_or_else(
            || Err("no home directory for the config".to_owned()),
            |path| save_fetched_models(&path, provider, &result.models),
        );
        match saved {
            Ok((0, listed)) => {
                println!("nothing to save: all {listed} fetched models are already listed");
            }
            Ok((added, listed)) => {
                println!(
                    "saved {added} new models to providers.custom.{provider} ({listed} already listed)"
                );
            }
            Err(e) => {
                eprintln!("kage: models fetch: {e}");
                return ExitCode::from(1);
            }
        }
    }
    ExitCode::SUCCESS
}

/// Merges the fetched models into the saved custom provider's entry:
/// new ids are appended and listed ones keep their settings. Returns
/// how many were added and how many were already listed.
fn save_fetched_models(
    path: &Path,
    provider: &str,
    fetched: &[kage_acp::acp::ProbeModel],
) -> Result<(usize, usize), String> {
    use serde_json::Value;
    let keys = ["providers", "custom", provider];
    kage_core::config::files::edit(path, |settings| {
        let mut entry = settings.current(&keys).ok_or_else(|| {
            kage_core::Error::ConfigWrite(format!(
                "--save edits providers.custom.{provider}, and the config lists no such \
                 custom provider; registered providers keep their models in the catalog"
            ))
        })?;
        let listed = entry
            .get("models")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let held: Vec<String> = listed
            .iter()
            .filter_map(|model| model.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        let fresh: Vec<Value> = fetched
            .iter()
            .filter(|model| !held.iter().any(|id| id == &model.id))
            .map(custom_models::row)
            .collect();
        let added = fresh.len();
        if added == 0 {
            return Ok((0, listed.len()));
        }
        let mut merged = listed;
        merged.extend(fresh);
        entry["models"] = Value::Array(merged);
        settings.set(&keys, Some(&entry))?;
        Ok((added, held.len()))
    })
    .map_err(|e| match e {
        kage_core::Error::ConfigWrite(message) => message,
        e => e.to_string(),
    })
}

/// Print a shell completion script for `kage` to stdout. The script
/// is generated fresh from the clap definition every invocation, so
/// adding or renaming a subcommand requires no extra checked-in
/// artifacts.
pub(crate) fn run_completions(shell: clap_complete::Shell) -> ExitCode {
    use clap::CommandFactory as _;
    let mut cmd = Cli::command();
    let bin_name = cmd.get_name().to_owned();
    let mut stdout = io::stdout().lock();
    clap_complete::generate(shell, &mut cmd, bin_name, &mut stdout);
    ExitCode::SUCCESS
}

/// The CLI definition the man page renders. The page names the release
/// alone: a commit would make the committed page stale on every commit.
fn manpage_command() -> clap::Command {
    use clap::CommandFactory as _;
    Cli::command().version(env!("CARGO_PKG_VERSION"))
}

/// Render the manpage via `clap_mangen` and write it to `out`, or with
/// `check`, compare the rendered page against the file at `out` and
/// fail when they differ. Creates the parent directory when missing so
/// a fresh checkout can run `kage gen-manpage --out man/kage.1`
/// without a prior `mkdir`.
pub(crate) fn run_gen_manpage(out: &std::path::Path, check: bool) -> ExitCode {
    let buffer = match render_manpage(&manpage_command()) {
        Ok(buffer) => buffer,
        Err(err) => {
            eprintln!("kage: render manpage: {err}");
            return ExitCode::from(1);
        }
    };
    if check {
        return match std::fs::read_to_string(out) {
            Ok(stored) if stored == buffer => {
                eprintln!("kage: gen-manpage --check: {} is current", out.display());
                ExitCode::SUCCESS
            }
            Ok(_) => {
                eprintln!(
                    "kage: gen-manpage --check: {} is stale; run `kage gen-manpage --out {}` and commit the result",
                    out.display(),
                    out.display()
                );
                ExitCode::from(1)
            }
            Err(err) => {
                eprintln!(
                    "kage: gen-manpage --check: cannot read {}: {err}; run `kage gen-manpage --out {}` and commit the result",
                    out.display(),
                    out.display()
                );
                ExitCode::from(1)
            }
        };
    }
    if let Some(parent) = out.parent()
        && !parent.as_os_str().is_empty()
        && let Err(err) = std::fs::create_dir_all(parent)
    {
        eprintln!("kage: mkdir {}: {err}", parent.display());
        return ExitCode::from(1);
    }
    if let Err(err) = std::fs::write(out, &buffer) {
        eprintln!("kage: write {}: {err}", out.display());
        return ExitCode::from(1);
    }
    eprintln!("kage: wrote {}", out.display());
    ExitCode::SUCCESS
}

/// Paths listed in the manpage's FILES section, with what each holds.
const MANPAGE_FILES: &[(&str, &str)] = &[
    (
        "~/.config/kage/kage.config.stav",
        "User config, written by kage init.",
    ),
    (
        "<workdir>/.kage/kage.config.stav",
        "Project config, merged over the user config. Only the safe keys (ui, keybindings, loop, agents, provider.default_model, plugins.disabled) apply before kage trust and the rest after it, except providers, acp, plugins.registry and the media tables under tools, which a project never sets.",
    ),
    (
        "~/.config/kage/{plugins,themes,agents,skills,templates}/",
        "Plugins, user themes, agent definitions, skills and prompt templates.",
    ),
    (
        "~/.local/share/kage/sessions/",
        "Recorded sessions, one JSONL file each.",
    ),
    (
        "~/.local/share/kage/kage.auth.stav",
        "Saved provider credentials (mode 0600).",
    ),
    (
        "~/.local/state/kage/",
        "Session state, input history and trusted projects (kage.trust.stav, trust/blobs/).",
    ),
    (
        "~/.cache/kage/models.json",
        "Model catalog written by kage models refresh.",
    ),
    (
        "~/.cache/kage/chatgpt-models.json",
        "ChatGPT plan models, written at sign-in and by kage models refresh.",
    ),
];

/// Render the manpage for `cmd`. The NAME, SYNOPSIS, OPTIONS and
/// VERSION sections come from `clap_mangen`; DESCRIPTION, COMMANDS and
/// FILES are written here so the page describes the TUI, lists the
/// subcommands as `kage <command>` rather than as separate pages that
/// are not installed, and names the files kage reads and writes.
fn render_manpage(cmd: &clap::Command) -> io::Result<String> {
    use clap_mangen::Man;
    use clap_mangen::roff::{Roff, bold, italic, roman};

    type Section = fn(&Man, &mut dyn Write) -> io::Result<()>;
    let mut built = cmd.clone();
    built.build();
    let cmd = &built;
    let man = Man::new(cmd.clone());
    let preamble = Roff::new().render();
    let mut page = preamble.clone();
    let mut push = |section: String| {
        page.push_str(section.strip_prefix(&preamble).unwrap_or(&section));
    };
    let render = |section: Section| -> io::Result<String> {
        let mut buffer = Vec::new();
        section(&man, &mut buffer)?;
        Ok(String::from_utf8_lossy(&buffer).into_owned())
    };
    push(render(Man::render_title)?);
    push(render(Man::render_name_section)?);
    push(render(Man::render_synopsis_section)?);

    let mut roff = Roff::new();
    roff.control("SH", ["DESCRIPTION"]);
    roff.text([
        roman("With no command and no "),
        bold("-p"),
        roman(", kage opens its interactive TUI in the current directory. Type a prompt and press enter to send it. On an empty prompt, "),
        bold("?"),
        roman(" shows the keys and a prompt starting with "),
        bold("/"),
        roman(" runs a command. "),
        bold("ctrl+q"),
        roman(" quits."),
    ]);
    roff.control("PP", []);
    roff.text([
        roman("With "),
        bold("-p"),
        roman(
            ", kage runs one prompt through the agent loop, streams the reply to stdout and exits.",
        ),
    ]);
    push(roff.render());
    push(render(Man::render_options_section)?);

    let mut roff = Roff::new();
    roff.control("SH", ["COMMANDS"]);
    let listed = |c: &&clap::Command| !c.is_hide_set() && c.get_name() != "help";
    for sub in cmd.get_subcommands().filter(listed) {
        let nested = sub
            .get_subcommands()
            .filter(listed)
            .map(|n| (format!("{} {}", sub.get_name(), n.get_name()), n));
        for (name, page) in std::iter::once((sub.get_name().to_owned(), sub)).chain(nested) {
            roff.control("TP", []);
            roff.text([bold(format!("kage {name}"))]);
            if let Some(about) = page.get_about() {
                roff.text([roman(about.to_string())]);
            }
            // The option blocks belong to this command's `.TP` inside
            // COMMANDS; pushing them to the page here would land them
            // in the still-open OPTIONS section above.
            for (tag, help) in subcommand_args(page) {
                roff.control("TP", []);
                roff.text(tag);
                if !help.is_empty() {
                    roff.text(help);
                }
            }
        }
    }
    roff.control("PP", []);
    roff.text([
        roman("Run "),
        bold("kage "),
        italic("command"),
        bold(" --help"),
        roman(" for the options of a command."),
    ]);

    roff.control("SH", ["FILES"]);
    for (path, what) in MANPAGE_FILES {
        roff.control("TP", []);
        roff.text([italic(*path)]);
        roff.text([roman(*what)]);
    }
    roff.control("PP", []);
    roff.text([roman(
        "XDG_CONFIG_HOME, XDG_DATA_HOME, XDG_STATE_HOME and XDG_CACHE_HOME replace the ~/.config, ~/.local/share, ~/.local/state and ~/.cache roots.",
    )]);
    push(roff.render());
    push(render(Man::render_version_section)?);
    Ok(page)
}

/// Option and positional lines for one command in the COMMANDS
/// section, styled like the OPTIONS section: bold flags, italic
/// `<VALUE>`, roman help. Each entry is a (`tag`, `help`) pair emitted
/// as one `.TP` block. Hidden arguments are skipped;
/// `--help`/`--version` are documented once in OPTIONS.
fn subcommand_args(
    cmd: &clap::Command,
) -> Vec<(
    Vec<clap_mangen::roff::Inline>,
    Vec<clap_mangen::roff::Inline>,
)> {
    use clap_mangen::roff::{bold, italic, roman};
    let mut blocks = Vec::new();
    for arg in cmd.get_arguments() {
        if arg.is_hide_set() || matches!(arg.get_id().as_str(), "help" | "version") {
            continue;
        }
        let mut tag = Vec::new();
        if arg.is_positional() {
            let name = arg
                .get_value_names()
                .map_or_else(|| arg.get_id().as_str().to_owned(), |names| names.join(" "));
            tag.push(italic(name));
        } else {
            match (arg.get_short(), arg.get_long()) {
                (Some(short), Some(long)) => {
                    tag.push(bold(format!("-{short}")));
                    tag.push(roman(", "));
                    tag.push(bold(format!("--{long}")));
                }
                (Some(short), None) => tag.push(bold(format!("-{short}"))),
                (None, Some(long)) => tag.push(bold(format!("--{long}"))),
                (None, None) => continue,
            }
            let takes_values = arg.get_num_args().is_some_and(|range| range.takes_values());
            if takes_values && let Some(names) = arg.get_value_names() {
                for name in names {
                    tag.push(italic(format!(" <{name}>")));
                }
            }
        }
        let help = arg
            .get_help()
            .or_else(|| arg.get_long_help())
            .map(|help| vec![roman(help.to_string())])
            .unwrap_or_default();
        blocks.push((tag, help));
    }
    blocks
}

/// `-p/--print` belongs to print mode, which only runs without a
/// subcommand; a `-p` before a subcommand is always a usage error.
fn subcommand_print_conflict(cli: &Cli) -> Option<ExitCode> {
    (cli.command.is_some() && cli.print.is_some()).then(|| {
        eprintln!(
            "kage: -p/--print cannot be combined with a subcommand; \
             pass it after the subcommand (e.g. `kage resume -p ...`) or drop it"
        );
        ExitCode::from(2)
    })
}

/// Prints a file generated from the built-in components. `cargo xtask`
/// asks for it before the command line is parsed, so it is part of no
/// help, completion or man page and reads nothing of the user's.
fn print_component_reference(artifact: Artifact) -> ExitCode {
    let text = match artifact.render() {
        Ok(text) => text,
        Err(err) => {
            eprintln!("kage: component reference: {err}");
            return ExitCode::from(1);
        }
    };
    match io::stdout().lock().write_all(text.as_bytes()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("kage: component reference: {err}");
            ExitCode::from(1)
        }
    }
}

fn main() -> ExitCode {
    if let Some(artifact) = Artifact::requested(std::env::args_os().skip(1)) {
        return print_component_reference(artifact);
    }
    kage_core::build::set_version(env!("KAGE_VERSION"));
    let cli = Cli::parse();

    if let Some(code) = subcommand_print_conflict(&cli) {
        return code;
    }
    // `kage rpc` loads it once it knows it serves rather than relays.
    if !matches!(cli.command, Some(Command::Rpc(_))) {
        load_model_cache();
    }

    if let Some(command) = cli.command {
        if uses_saved_files(&command)
            && let Some(code) = unconverted_error()
        {
            return code;
        }
        return run_subcommand(
            command,
            cli.standalone,
            SessionFlags {
                mode: starting_mode(cli.permission_mode, cli.yolo),
                no_session: cli.no_session,
            },
        );
    }
    if let Some(code) = config_error() {
        return code;
    }

    if cli.print.is_some() {
        return run_print_mode(cli);
    }

    // No subcommand and no `-p`: drop into the interactive TUI.
    tui::run_tui(
        cli.model.as_deref(),
        &cli.system,
        None,
        starting_mode(cli.permission_mode, cli.yolo),
        cli.standalone,
        cli.no_session,
    )
}

/// Lays the model cache over the bundled catalog. A missing cache just
/// means none was fetched yet; the snapshot serves. One that exists but
/// does not load is drift the user should hear about.
fn load_model_cache() {
    let Ok(path) = models_cache_path() else {
        return;
    };
    if path.exists() {
        match kage_provider::catalog::use_cache(&path) {
            Ok(count) => eprintln!("kage: model cache loaded ({count} models)"),
            Err(reason) => {
                eprintln!("kage: ignoring model cache {}: {reason}", path.display());
            }
        }
    }
}

/// The permission mode the command line asks for, if any.
fn starting_mode(mode: Option<PermissionMode>, yolo: bool) -> Option<PermissionMode> {
    mode.or(yolo.then_some(PermissionMode::Bypass))
}

/// Entry point for `kage rpc`: a relay to the shared host, or a private
/// engine when asked for one, when a flag configures the engine, when
/// the client's `KAGE_*` configuration overrides or `KAGE_HTTP_DUMP`
/// cannot reach the host, or when the shared host cannot be used.
fn run_rpc(args: &RpcArgs) -> ExitCode {
    let private = args.standalone
        || starting_mode(args.permission_mode, args.yolo).is_some()
        || args.model.is_some()
        || !args.system.is_empty()
        || args.system_file.is_some()
        || std::env::var("KAGE_STANDALONE")
            .is_ok_and(|value| !matches!(value.trim(), "" | "0" | "false" | "no" | "off"))
        || kage_provider::dump::active()
        || kage_core::config::Config::env_overrides_active(
            &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
        )
        || !user_host_config().share;
    // A relay only passes bytes along, so it never reads the catalog.
    if !private && let Some(code) = relay_to_shared_host() {
        return code;
    }
    load_model_cache();
    rpc::run(
        args.model.as_deref(),
        &args.system,
        args.system_file.as_deref(),
        starting_mode(args.permission_mode, args.yolo),
    )
}

/// Serves `kage rpc` through the shared host, or returns `None` with a note
/// on stderr so the caller runs its own engine.
fn relay_to_shared_host() -> Option<ExitCode> {
    #[cfg(unix)]
    match host_client::connect() {
        Ok(stream) => Some(host_client::relay(&stream)),
        Err(why) => {
            eprintln!("kage: rpc: {why}; using a private engine");
            None
        }
    }
    #[cfg(not(unix))]
    None
}

/// Entry point for `kage host`.
fn run_host(action: &HostAction) -> ExitCode {
    match action {
        #[cfg(unix)]
        HostAction::Run {
            idle_secs,
            detached,
        } => {
            let host_cfg = user_host_config();
            let idle = idle_secs.unwrap_or(host_cfg.idle_timeout_secs);
            shared_host::run(std::time::Duration::from_secs(idle), *detached, &host_cfg)
        }
        #[cfg(unix)]
        HostAction::Status => shared_host::status(),
        #[cfg(unix)]
        HostAction::Stop => shared_host::stop(),
        #[cfg(unix)]
        HostAction::Logs => host_client::print_log(),
        #[cfg(not(unix))]
        _ => {
            eprintln!("kage: host: the shared host needs a Unix system");
            ExitCode::from(1)
        }
    }
}

/// The `host` table of the user config. A config that does not load
/// gives the defaults, with a warning, since the user's settings are then
/// ignored.
pub(crate) fn user_host_config() -> kage_core::config::HostConfig {
    let Some(path) = kage_core::config::Config::default_path() else {
        return kage_core::config::HostConfig::default();
    };
    match kage_core::config::Config::load(&path) {
        Ok(config) => config.host,
        Err(e) => {
            eprintln!("kage: {e}; using the default host settings");
            kage_core::config::HostConfig::default()
        }
    }
}

/// Load the layered config for the current directory before a run
/// starts. A config that does not load stops kage with the error and
/// the returned exit status, because running on defaults would drop
/// custom providers and could start the first-run wizard.
fn config_error() -> Option<ExitCode> {
    let workdir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if let Err(err) = kage_core::config::Config::load_layered(&workdir) {
        eprintln!("kage: {err}");
        return Some(ExitCode::from(1));
    }
    unconverted_error()
}

/// Whether `command` works on your credentials or on trust, without the
/// checks a run starts with.
fn uses_saved_files(command: &Command) -> bool {
    matches!(
        command,
        Command::Auth { .. } | Command::Mcp { .. } | Command::Trust { .. } | Command::Init { .. }
    )
}

/// Stops a command that would ignore what an older kage saved.
fn unconverted_error() -> Option<ExitCode> {
    let err = config_cmd::check_migrated().err()?;
    eprintln!("kage: {err}");
    Some(ExitCode::from(1))
}

/// Open the print-mode session recorder, unless `no_session`. A failed
/// open is an error for the caller to turn into an exit status:
/// an unrecorded `-p` turn loses its transcript.
fn open_session_writer(
    no_session: bool,
    model: &str,
    system_prompt: &str,
) -> Result<Option<kage_session::SessionWriter>, String> {
    if no_session {
        return Ok(None);
    }
    match open_session(model, system_prompt) {
        Ok(w) => {
            eprintln!("kage: recording session to {}", w.path().display());
            Ok(Some(w))
        }
        Err(e) => Err(format!("failed to open session file: {e}")),
    }
}

/// The configured shell program for `workdir` (`shell.program`),
/// when the layered config loads.
fn configured_shell(workdir: &std::path::Path) -> Option<String> {
    kage_core::config::Config::load_layered(workdir)
        .ok()
        .and_then(|c| c.shell.program)
}

/// One `-p` print-mode run: provider and tool setup, permission gate,
/// session recording, and the exit code.
fn run_print_mode(cli: Cli) -> ExitCode {
    let Some(prompt) = cli.print else {
        return tui::run_tui(
            cli.model.as_deref(),
            &cli.system,
            None,
            starting_mode(cli.permission_mode, cli.yolo),
            cli.standalone,
            cli.no_session,
        );
    };
    let registry = match build_provider_registry() {
        Ok(registry) => registry,
        Err(e) => {
            eprintln!("kage: {e}");
            return ExitCode::from(1);
        }
    };

    let workdir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let shell = configured_shell(&workdir);
    let model = cli.model.unwrap_or_else(|| default_model(&registry));
    if !has_usable_provider(&registry) && registry.resolve(&model).is_err() {
        eprintln!("{NO_CREDENTIALS_MESSAGE}");
        return ExitCode::from(1);
    }
    if model.is_empty() {
        eprintln!("{NO_MODEL_MESSAGE}");
        return ExitCode::from(1);
    }
    let resolved = match registry.resolve(&model) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("kage: cannot resolve model {model}: {e}");
            return ExitCode::from(1);
        }
    };
    let plugin_runtime = packages::print_runtime(&workdir);
    let skills = load_skills(
        &workdir,
        plugin_runtime
            .as_deref()
            .map(|runtime| runtime as &dyn kage_plugin::session_plugins::SessionPlugins),
    );
    let system_prompt =
        runtime_env::build_system_prompt(&cli.system, &workdir, &model, &skills, shell.as_deref());

    let Ok((layered, tools, mcp_manager)) = run_tools(&workdir) else {
        return ExitCode::from(1);
    };
    let cx = print_context(
        AgentContext::new(resolved.model.clone(), &system_prompt).with_workdir(&workdir),
        &registry,
        &model,
        &layered,
        None,
    );
    let writer = match open_session_writer(cli.no_session, &model, &system_prompt) {
        Ok(writer) => writer,
        Err(e) => {
            eprintln!("kage: {e}");
            return ExitCode::from(1);
        }
    };

    let exit = execute_print_run(
        Arc::new(registry),
        &model,
        tools,
        cx,
        None,
        prompt,
        writer,
        plugin_runtime,
        Some(mcp_manager),
        cli.json,
        starting_mode(cli.permission_mode, cli.yolo),
        false,
        false,
    );
    if let Err(err) = state::record_last_model(&model) {
        eprintln!("kage: {err}");
    }
    exit
}

/// `cx` sized for `model` of `registry` (its context window and output
/// ceiling) and seeded with the thinking level a print run starts with:
/// the level a resumed session recorded when `recorded` names one, else
/// the `ui.thinking_level` default of `config`. An unset level stays
/// automatic.
pub(crate) fn print_context(
    mut cx: AgentContext,
    registry: &kage_provider::ProviderRegistry,
    model: &str,
    config: &kage_core::config::Config,
    recorded: Option<&str>,
) -> AgentContext {
    cx.model_instructions = std::sync::Arc::new(config.models.instructions.clone());
    let level = match recorded {
        Some(level) => kage_provider::ThinkingLevel::parse(level),
        None => config
            .ui
            .thinking_level
            .as_deref()
            .and_then(kage_provider::ThinkingLevel::parse),
    };
    if let Some(level) = level {
        cx = cx.with_thinking_level(level);
    }
    if let Some(window) = runtime_env::context_window_for(registry, model) {
        cx = cx.with_context_window(window);
    }
    if let Some(out) = runtime_env::max_output_tokens_for(registry, model) {
        cx = cx.with_max_output_tokens(out);
    }
    cx
}

mod cli_loop_run;
mod cli_printing;
mod cli_query;
mod sigint;

pub(crate) use cli_loop_run::execute_print_run;
pub(crate) use cli_query::{run_fork, run_resume, run_search};

/// Discover and load every skill of packages, then those under the user
/// config dir (`$XDG_CONFIG_HOME/kage/skills/<name>/`) and the
/// project-local `./.kage/skills/<name>/` and `./.agents/skills/<name>/`.
/// Later entries shadow earlier ones with the same skill name. Failing
/// skills are logged to stderr and skipped.
pub(crate) fn load_skills(
    workdir: &std::path::Path,
    plugins: Option<&dyn kage_plugin::session_plugins::SessionPlugins>,
) -> Vec<kage_core::Skill> {
    load_skills_with_log(workdir, plugins, &kage_plugin::default_host_log())
}

/// Discover skills and report invalid definitions through `sink`.
pub(crate) fn load_skills_with_log(
    workdir: &std::path::Path,
    plugins: Option<&dyn kage_plugin::session_plugins::SessionPlugins>,
    sink: &kage_plugin::SharedHostLog,
) -> Vec<kage_core::Skill> {
    let mut out: std::collections::BTreeMap<String, kage_core::Skill> =
        std::collections::BTreeMap::new();
    let mut search = match plugins {
        Some(plugins) => plugins.skill_dirs(),
        None => package_dirs(workdir, |found| found.skills),
    };
    if let Ok(p) = config_dir() {
        search.push(p.join("skills"));
    }
    // Project skills are instructions headed for the system prompt, so
    // they wait for the same first-run trust decision as project
    // agents, each for its own part.
    if kage_core::trust::project_part_trusted(workdir, kage_core::config::TrustPart::Skills) {
        search.push(workdir.join(".kage").join("skills"));
        search.push(workdir.join(".agents").join("skills"));
    }
    for dir in &search {
        for result in kage_core::load_skills_dir(dir) {
            match result {
                Ok(skill) => {
                    out.insert(skill.name.clone(), skill);
                }
                Err(err) => kage_core::sync::lock(sink).log(
                    kage_plugin::LogLevel::Error,
                    &format!("skill load error: {err}"),
                ),
            }
        }
    }
    out.into_values().collect()
}

/// The directories of one kind that the packages of `workdir` declare.
fn package_dirs(
    workdir: &std::path::Path,
    kind: impl Fn(kage_plugin::DiscoveryEntries) -> Vec<std::path::PathBuf>,
) -> Vec<std::path::PathBuf> {
    let config = kage_core::config::Config::load_layered(workdir).unwrap_or_default();
    packages::resource_dirs(&config.plugins, kind)
}

/// The prompt templates of packages, then of the user config directory,
/// then of the project
/// once its skills are trusted. A later one replaces an earlier one of
/// the same name, and files that fail to load are reported to `sink`.
pub(crate) fn load_templates(
    workdir: &std::path::Path,
    sink: &kage_plugin::SharedHostLog,
) -> Vec<kage_core::Template> {
    let mut dirs = package_dirs(workdir, |found| found.templates);
    dirs.extend(config_dir().map(|dir| dir.join("templates")));
    if kage_core::trust::project_part_trusted(workdir, kage_core::config::TrustPart::Skills) {
        dirs.push(workdir.join(".kage").join("templates"));
    }
    let mut out = std::collections::BTreeMap::new();
    for loaded in dirs
        .iter()
        .flat_map(|dir| kage_core::load_templates_dir(dir))
    {
        match loaded {
            Ok(template) => {
                out.insert(template.name.clone(), template);
            }
            Err(error) => kage_core::sync::lock(sink).log(
                kage_plugin::LogLevel::Error,
                &format!("template load error: {error}"),
            ),
        }
    }
    out.into_values().collect()
}

/// Implement `kage list`: print one row per recorded session.
pub(crate) fn run_list() -> ExitCode {
    let dir = match sessions_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("kage: {e}");
            return ExitCode::from(1);
        }
    };
    let mut summaries = match kage_session::list(&dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("kage: failed to list sessions: {e}");
            return ExitCode::from(1);
        }
    };
    summaries.retain(|s| s.agent.is_none());
    if summaries.is_empty() {
        eprintln!("kage: no sessions found in {}", dir.display());
        return ExitCode::SUCCESS;
    }
    print_session_table(&mut io::stdout().lock(), &summaries);
    ExitCode::SUCCESS
}

/// Print one row per session: short id, local creation time, model and
/// the title, or the last prompt for a session without one.
pub(crate) fn print_session_table<W: Write>(out: &mut W, summaries: &[SessionSummary]) {
    let id_h = "ID";
    let created_h = "CREATED";
    let model_h = "MODEL";
    let title_h = "TITLE";
    let _ = writeln!(out, "{id_h:<8}  {created_h:<16}  {model_h:<32}  {title_h}");
    for s in summaries {
        let id = s.id.to_string();
        // Eight chars, matching the prefixes engine notices and the
        // TUI show, so the id can be pasted where those are expected.
        let id_short: String = id.chars().take(8).collect();
        let created = s
            .created_at
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M")
            .to_string();
        let model = &s.model;
        let title = s
            .title
            .as_deref()
            .or(s.first_user_prompt.as_deref())
            .or(s.last_user_prompt.as_deref())
            .map_or_else(
                || "(untitled session)".to_owned(),
                |text| truncate_one_line(text, 60),
            );
        let _ = writeln!(out, "{id_short:<8}  {created:<16}  {model:<32}  {title}");
    }
}

pub(crate) fn truncate_one_line(text: &str, max: usize) -> String {
    let single_line = text.lines().next().unwrap_or("").trim();
    if single_line.chars().count() <= max {
        return single_line.to_owned();
    }
    let head: String = single_line.chars().take(max - 3).collect();
    format!("{head}...")
}

/// Relocate legacy history after the user has confirmed an offline migration.
fn migrate_sessions() -> ExitCode {
    let root = match sessions_dir() {
        Ok(root) => root,
        Err(err) => {
            eprintln!("kage: {err}");
            return ExitCode::from(1);
        }
    };
    let config = match kage_core::config::Config::load_default() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("kage: config: {err}");
            return ExitCode::from(1);
        }
    };
    eprintln!(
        "kage: offline session migration. Keep all Kage processes stopped until it finishes."
    );
    eprintln!(
        "kage: a backup of {} is recommended before migrating",
        root.display()
    );
    let report = match kage_session::migrate::migrate(&root, config.sessions.group) {
        Ok(report) => report,
        Err(err) => {
            eprintln!("kage: could not migrate sessions: {err}");
            return ExitCode::from(1);
        }
    };
    eprintln!(
        "kage: migrated {} older session files into project directories under {}",
        report.moved.len(),
        root.display()
    );
    if !report.held.is_empty() {
        eprintln!(
            "kage: {} sessions are locked. Stop every Kage process before retrying",
            report.held.len()
        );
    }
    for (path, why) in &report.failed {
        eprintln!("kage: could not migrate {}: {why}", path.display());
    }
    for (path, why) in &report.refused {
        eprintln!(
            "kage: left {} in place ({} lists it): {why}",
            path.display(),
            root.join(kage_session::migrate::SKIP_FILE).display()
        );
    }
    if report.held.is_empty() && report.failed.is_empty() && report.refused.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

/// Create a fresh session file under [`sessions_dir`].
pub(crate) fn open_session(model: &str, system_prompt: &str) -> Result<SessionWriter, String> {
    let (path, header) = plan_session(model, system_prompt)?;
    SessionWriter::create(path, header).map_err(|e| e.to_string())
}

/// Plan a fresh session: build the path and header without touching
/// the filesystem. The TUI uses this to defer file creation until the
/// first real prompt actually lands, so launching the TUI and
/// quitting (or resuming a different session) doesn't litter the
/// sessions directory with empty header-only stubs.
pub(crate) fn plan_session(model: &str, system_prompt: &str) -> Result<(PathBuf, Header), String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    Ok(plan_session_in(
        &sessions_dir()?,
        &cwd,
        model,
        system_prompt,
    ))
}

/// [`plan_session`] under the sessions directory `dir`, for a session
/// started in `cwd`, which names its project directory.
pub(crate) fn plan_session_in(
    dir: &Path,
    cwd: &Path,
    model: &str,
    system_prompt: &str,
) -> (PathBuf, Header) {
    let session = SessionId::new();
    let path = crate::paths::new_session_path(dir, cwd, session);
    let cwd = cwd.to_path_buf();
    let header = Header {
        version: FORMAT_VERSION,
        session,
        id: EntryId::new(),
        ts: Utc::now(),
        cwd,
        model: model.to_owned(),
        backend: None,
        system_prompt: system_prompt.to_owned(),
        parent_session: None,
        parent_entry: None,
    };
    (path, header)
}

/// A `--model` value in the `provider/model` form, an older
/// `provider/model` value rewritten.
#[expect(
    clippy::unnecessary_wraps,
    reason = "clap value parsers return a Result"
)]
fn model_arg(value: &str) -> Result<String, String> {
    Ok(kage_core::canonical_model(value))
}

/// The config and the tool registry a host runs with: `tools` and
/// `shell` applied and MCP servers registered. The engine session the
/// run opens reports `tools.<name>` tables that name no tool, once the
/// media tools are in too.
///
/// A config that does not load exits rather than falling back to the
/// defaults: a broken `tools.*` key would otherwise silently drop
/// `permissions` and `shell` too.
fn run_tools(
    workdir: &Path,
) -> Result<
    (
        kage_core::config::Config,
        kage_tools::ToolRegistry,
        kage_mcp::McpManager,
    ),
    ExitCode,
> {
    let layered = match kage_core::config::Config::load_layered(workdir) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("kage: {e}");
            return Err(ExitCode::from(1));
        }
    };
    let mut tools = kage_tools::configured_registry(&layered.tools, &packages::shell(&layered));
    let (mcp_manager, mcp_errors) = mcp::spawn_and_register(&mut tools, workdir);
    for (server, err) in mcp_errors {
        eprintln!("kage: mcp `{server}`: {err}");
    }
    Ok((layered, tools, mcp_manager))
}

#[cfg(test)]
#[expect(
    clippy::result_large_err,
    reason = "figment::Jail closures must return figment::Error"
)]
mod tests {
    use super::*;

    fn summary(title: Option<&str>, prompt: Option<&str>) -> SessionSummary {
        let created_at = Utc::now();
        SessionSummary {
            id: SessionId::new(),
            path: PathBuf::from("/s.jsonl"),
            created_at,
            updated_at: created_at,
            cwd: PathBuf::from("/p"),
            model: "mock:m".to_owned(),
            parent_session: None,
            last_user_prompt: None,
            first_user_prompt: prompt.map(str::to_owned),
            title: title.map(str::to_owned),
            agent: None,
            external_agent: None,
        }
    }

    #[test]
    fn session_table_shows_local_time_and_prefers_the_title() {
        let rows = [
            summary(Some("Fix the parser"), Some("last prompt")),
            summary(None, Some("only a prompt\nsecond line")),
            summary(None, None),
        ];
        let mut out = Vec::new();
        print_session_table(&mut out, &rows);
        let text = String::from_utf8(out).expect("utf-8");
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].ends_with("TITLE"), "{text}");
        let id = rows[0].id.to_string();
        let prefix8: String = id.chars().take(8).collect();
        assert!(
            lines[1].starts_with(&format!("{prefix8}  ")),
            "the id column shows the 8-char prefix the engine notices and the TUI use: {text}"
        );
        let prefix10: String = id.chars().take(10).collect();
        assert!(!lines[1].contains(&prefix10), "{text}");
        let local = rows[0]
            .created_at
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M")
            .to_string();
        assert!(lines[1].contains(&local), "{text}");
        assert!(lines[1].ends_with("Fix the parser"), "{text}");
        assert!(lines[2].ends_with("only a prompt"), "{text}");
        assert!(lines[3].ends_with("(untitled session)"), "{text}");
    }

    #[test]
    fn manpage_lists_commands_inline_and_has_files() {
        use clap::CommandFactory as _;
        let page = render_manpage(&Cli::command()).unwrap();
        assert_eq!(page.matches(".ds Aq").count(), 2, "one preamble");
        assert!(!page.contains("kage \\- kage"), "NAME repeats the name");
        assert!(!page.contains("(1)"), "no references to missing pages");
        assert!(!page.contains("For example:"));
        assert!(page.contains("\\fBkage auth list\\fR"));
        assert!(page.contains(".SH FILES"));
    }

    #[test]
    fn manpage_lists_per_command_options_and_positionals() {
        use clap::CommandFactory as _;
        let page = render_manpage(&Cli::command()).unwrap();
        assert!(
            page.contains("\\fB\\-\\-non\\-interactive\\fR"),
            "per-command options missing"
        );
        assert!(
            page.contains("\\fISESSION\\fR") || page.contains("\\fIID\\fR"),
            "positional arguments missing"
        );
    }

    /// Subcommand-only flags must sit after `.SH COMMANDS`: roff
    /// sections extend to the next `.SH`, so a block pushed earlier
    /// documents a subcommand flag as a top-level one.
    #[test]
    fn manpage_keeps_subcommand_options_out_of_the_options_section() {
        use clap::CommandFactory as _;
        let page = render_manpage(&Cli::command()).unwrap();
        let commands = page.find(".SH COMMANDS").expect("a COMMANDS section");
        for flag in ["\\-\\-last", "\\-\\-port", "\\-\\-tools", "\\-\\-revoke"] {
            assert!(
                !page[..commands].contains(flag),
                "{flag} is documented before .SH COMMANDS"
            );
        }
    }

    #[test]
    fn gen_manpage_check_fails_on_drift_and_passes_on_current() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("kage.1");
        assert_eq!(run_gen_manpage(&out, true), ExitCode::from(1), "missing");
        std::fs::write(&out, "stale\n").unwrap();
        assert_eq!(run_gen_manpage(&out, true), ExitCode::from(1), "stale");
        let page = render_manpage(&manpage_command()).unwrap();
        std::fs::write(&out, &page).unwrap();
        assert_eq!(run_gen_manpage(&out, true), ExitCode::SUCCESS, "current");
    }

    #[test]
    #[expect(
        clippy::result_large_err,
        reason = "figment's jail uses its error type"
    )]
    fn skill_and_trust_diagnostics_use_the_ui_sink() {
        figment::Jail::expect_with(|jail| {
            let root = jail.directory().to_path_buf();
            for (key, dir) in [
                ("HOME", "home"),
                ("XDG_CONFIG_HOME", "config"),
                ("XDG_STATE_HOME", "state"),
            ] {
                jail.set_env(key, root.join(dir).to_string_lossy().as_ref());
            }
            let skills = root.join("config/kage/skills");
            std::fs::create_dir_all(skills.join("valid")).unwrap();
            std::fs::create_dir_all(skills.join("broken")).unwrap();
            std::fs::write(
                skills.join("valid/SKILL.md"),
                "---\ndescription: Valid skill\n---\nBody.",
            )
            .unwrap();
            std::fs::write(
                skills.join("broken/SKILL.md"),
                "---\nname: mismatched\n---\nInvalid skill.",
            )
            .unwrap();
            let project = root.join("project");
            std::fs::create_dir_all(project.join(".kage")).unwrap();
            std::fs::write(
                project.join(".kage/kage.config.stav"),
                "permissions.edit.\"/srv\" = \"allow\"\n",
            )
            .unwrap();
            let notes = kage_tui::shared_notifications();
            let sink = kage_tui::hostlog::notification_host_log(notes.clone());
            let loaded = load_skills_with_log(&project, None, &sink);
            assert_eq!(loaded.len(), 1);
            assert_eq!(loaded[0].name, "valid");
            crate::trust::warn_if_untrusted_with_log(&project, &sink);
            let notifications = kage_core::sync::lock(&notes);
            assert_eq!(notifications.history.len(), 2);
            assert_eq!(
                notifications.history[0].level,
                kage_core::protocol::NoticeLevel::Error
            );
            assert!(notifications.history[0].text.contains("skill load error:"));
            assert_eq!(
                notifications.history[1].level,
                kage_core::protocol::NoticeLevel::Warning
            );
            assert!(
                notifications.history[1]
                    .text
                    .starts_with("ignoring untrusted")
            );
            Ok(())
        });
    }

    #[test]
    fn a_skill_of_mine_wins_over_one_of_a_package() {
        figment::Jail::expect_with(|jail| {
            let root = jail.directory().to_path_buf();
            for (key, dir) in [("HOME", "home"), ("XDG_CONFIG_HOME", "config")] {
                jail.set_env(key, root.join(dir).to_string_lossy().as_ref());
            }
            let config = root.join("config").join("kage");
            let package = config.join("plugins").join("kit");
            for (dir, text) in [(&config, "mine"), (&package, "theirs")] {
                let dir = dir.join("skills").join("lint");
                std::fs::create_dir_all(&dir).unwrap();
                let text = format!("---\ndescription: lint\n---\n{text}");
                std::fs::write(dir.join("SKILL.md"), text).unwrap();
            }
            for (file, text) in [
                ("plugins/kit/init.stav", ""),
                (
                    "plugins/kit/stav.pkg.stav",
                    "name = \"kit\"\nversion = \"0.1.0\"\n",
                ),
                (
                    "plugins/kit/kage.plugin.stav",
                    "descriptor_version = 1\napi = 1\ncapabilities = [context]\n\
                     resources = { skills = [\"skills\"] }\n",
                ),
                (
                    "kage.config.stav",
                    "plugins.capabilities.kit = [\"context\"]\n",
                ),
            ] {
                std::fs::write(config.join(file), text).unwrap();
            }
            assert_eq!(package_dirs(&root, |found| found.skills).len(), 1);
            assert_eq!(load_skills(&root, None)[0].body, "mine");
            Ok(())
        });
    }

    #[test]
    fn project_skills_wait_for_trust_then_dot_agents_shadows_dot_kage() {
        figment::Jail::expect_with(|jail| {
            let root = jail.directory().to_path_buf();
            for (key, dir) in [
                ("HOME", "home"),
                ("XDG_CONFIG_HOME", "config"),
                ("XDG_STATE_HOME", "state"),
            ] {
                jail.set_env(key, root.join(dir).to_string_lossy().as_ref());
            }
            let project = root.join("project");
            let kage_skills = project.join(".kage").join("skills").join("lint");
            let agents_skills = project.join(".agents").join("skills").join("lint");
            for dir in [&kage_skills, &agents_skills] {
                std::fs::create_dir_all(dir).unwrap();
            }
            std::fs::write(
                kage_skills.join("SKILL.md"),
                "---\ndescription: Kage lint\n---\nKage body.",
            )
            .unwrap();
            std::fs::write(
                agents_skills.join("SKILL.md"),
                "---\ndescription: Shared lint\n---\nShared body.",
            )
            .unwrap();

            // Cloned project: skill instructions stay out of the prompt
            // until the first-run trust decision.
            assert!(load_skills(&project, None).is_empty());
            let presented =
                kage_core::trust::untrusted_project(&project).expect("shared skill asks for trust");
            kage_core::trust::trust_project(&project, &presented).unwrap();

            let skills = load_skills(&project, None);
            let lint = skills
                .iter()
                .find(|s| s.name == "lint")
                .expect("lint skill");
            assert_eq!(lint.body, "Shared body.");
            assert_eq!(lint.description, "Shared lint");
            Ok(())
        });
    }

    #[test]
    fn save_fetched_models_appends_new_ids_and_drops_unknown_values() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("kage.config.stav");
        std::fs::write(
            &path,
            r#"
providers.custom.lab.base_url = "https://lab.example.com/v1"
providers.custom.lab.kind = "anthropic"
providers.custom.lab.models = [{ id = "held", name = "Held", efforts = ["max"] }]
"#,
        )
        .unwrap();
        let fetched = [
            kage_acp::acp::ProbeModel {
                id: "held".into(),
                ..kage_acp::acp::ProbeModel::default()
            },
            kage_acp::acp::ProbeModel {
                id: "fresh".into(),
                name: Some("Fresh".into()),
                context: Some(1024),
                max_output: Some(64),
                reasoning: Some(true),
                input: vec!["text".into(), "image".into(), "hologram".into()],
                produces: vec!["text".into(), "image".into()],
                efforts: vec!["low".into(), "xhigh".into(), "madeup".into()],
            },
        ];
        let (added, listed) = save_fetched_models(&path, "lab", &fetched).unwrap();
        assert_eq!((added, listed), (1, 1));
        let config = kage_core::config::Config::load_raw(&path).unwrap();
        let models = serde_json::to_value(&config.providers.custom["lab"].models).unwrap();
        assert_eq!(
            models,
            serde_json::json!([
                { "id": "held", "name": "Held", "efforts": ["max"] },
                {
                    "id": "fresh",
                    "name": "Fresh",
                    "context": 1024,
                    "max_output": 64,
                    "reasoning": true,
                    "input": ["text", "image"],
                    "produces": ["text", "image"],
                    "efforts": ["low", "xhigh"],
                },
            ])
        );
    }

    #[test]
    fn save_fetched_models_writes_nothing_when_all_ids_are_listed() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("kage.config.stav");
        std::fs::write(
            &path,
            r#"
providers.custom.lab.base_url = "https://lab.example.com/v1"
providers.custom.lab.models = [{ id = "held", name = "Held" }]
"#,
        )
        .unwrap();
        let fetched = [kage_acp::acp::ProbeModel {
            id: "held".into(),
            ..kage_acp::acp::ProbeModel::default()
        }];
        let before = std::fs::read_to_string(&path).unwrap();
        let (added, listed) = save_fetched_models(&path, "lab", &fetched).unwrap();
        assert_eq!((added, listed), (0, 1));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn save_fetched_models_refuses_a_provider_the_config_lacks() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("kage.config.stav");
        std::fs::write(
            &path,
            "providers.custom.other.base_url = \"https://x\"\nproviders.custom.other.models = []\n",
        )
        .unwrap();
        let err = save_fetched_models(&path, "lab", &[]).unwrap_err();
        assert!(err.contains("providers.custom.lab"), "{err}");
    }
}
