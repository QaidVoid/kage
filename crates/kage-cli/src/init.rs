//! `kage init`: first-run setup wizard.
//!
//! Detects existing config and credentials, optionally writes a
//! starter `~/.config/kage/config.toml`, and offers to save a provider API
//! key so the user can run `kage` without exporting env vars.
//!
//! Idempotent: rerunning is safe. Without `--force` an existing config
//! is left untouched and the wizard only tops up missing pieces (auth
//! credentials, plugin / session directories).

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::process::ExitCode;

use kage_core::config::Config;

use crate::auth::{self, AuthStore, KNOWN_PROVIDERS};

/// Default starter `config.toml` body. Written verbatim when the
/// wizard is asked to create a fresh config; mirrors the Rust
/// [`Config::default`] so the `[provider] default_model =
/// "anthropic:claude-sonnet-4-6"` line stays in sync as a documented
/// starting point even though `figment` would synthesize it from the
/// struct default.
const STARTER_CONFIG: &str = r#"# kage configuration. See `kage doctor` for diagnostics.

[provider]
# Default `provider/model` to start each session with. Override per
# session with `kage -m <provider/model> ...` or with the in-TUI
# model picker (ctrl+p).
default_model = "anthropic:claude-sonnet-4-6"

[ui]
# Bundled themes: "default" (kage-shadow or kage-dawn, following the
# terminal background), "kage-shadow", "kage-dawn", "kimi-dark",
# "kimi-light".
theme = "default"
# The themes "default" picks on a dark and on a light background.
# theme_dark = "kimi-dark"
# theme_light = "kimi-light"
# Capture mouse events (drag-to-select, click-to-focus). Set to false
# if you prefer your terminal's native selection.
mouse = true
# Prompt editing style: "modeless" (always editable, readline keys)
# or "vim" (modal: normal, insert and visual modes). Also in the
# /settings dialog, which applies it at once.
editor = "modeless"

[plugins]
# Defaults: `~/.config/kage/plugins/`. Set `dir` to an absolute path
# to point elsewhere. Every plugin in the dir loads except the ones
# `disabled` names, such as `disabled = ["foo"]`.
disabled = []

[shell]
# Program the shell tool and user `!` commands run with: `bash` (the
# default on Linux and macOS), `pwsh` (the default on Windows), `fish`,
# `zsh`, or an absolute path. Known Windows shells get their own command
# flag; every other program is driven with `-c`.
# program = "fish"
# Glob patterns of environment variables to hide from shell commands
# (case-sensitive, matched against the whole name). By default the
# "*_KEY", "*_TOKEN", "*_SECRET" and "*_PASSWORD" families are hidden,
# so provider keys stay out of every command. Set an explicit empty
# list to inherit the whole environment instead.
# scrub_env = []

[keybindings]
# `bindings` maps a key to a command line, or to `action:<Name>` for a
# built-in action. See the keybindings guide.
bindings = {}
"#;

/// Run the `kage init` wizard. `force` overwrites any existing
/// config; `non_interactive` skips every prompt (writes the config if
/// missing, never asks for an API key).
pub fn run(force: bool, non_interactive: bool) -> ExitCode {
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "kage init: first-run setup");
    let _ = writeln!(stdout);

    if let Err(err) = ensure_directories(&mut stdout) {
        let _ = writeln!(stdout, "FAILED: {err}");
        return ExitCode::from(1);
    }

    match handle_config(&mut stdout, force) {
        Ok(()) => {}
        Err(err) => {
            let _ = writeln!(stdout, "FAILED: {err}");
            return ExitCode::from(1);
        }
    }

    if non_interactive {
        let _ = writeln!(stdout, "skipping credential prompt (--non-interactive)");
    } else if let Err(err) = handle_auth(&mut stdout) {
        let _ = writeln!(stdout, "WARN: credential setup skipped: {err}");
    }

    let _ = writeln!(stdout);
    let _ = writeln!(stdout, "Done. Try `kage doctor` to verify the install.");
    ExitCode::SUCCESS
}

/// Create the per-user data and plugin directories so subsequent
/// commands don't trip over a missing parent. Skipped silently when
/// the home directory cannot be resolved (the wizard moves on; the
/// auth / config paths will surface their own errors later).
fn ensure_directories<W: Write>(out: &mut W) -> Result<(), String> {
    let mut created = Vec::new();
    if let Ok(dir) = crate::data_root()
        && !dir.exists()
    {
        fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        created.push(dir);
    }
    if let Ok(dir) = crate::sessions_dir()
        && !dir.exists()
    {
        fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        created.push(dir);
    }
    if let Some(config_path) = Config::default_path()
        && let Some(parent) = config_path.parent()
        && !parent.exists()
    {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        created.push(parent.to_path_buf());
    }
    for path in &created {
        let _ = writeln!(out, "  created {}", path.display());
    }
    Ok(())
}

/// Write the starter [`STARTER_CONFIG`] when no config exists, or
/// when `force` is set. Reports the action through `out`.
fn handle_config<W: Write>(out: &mut W, force: bool) -> Result<(), String> {
    let Some(path) = Config::default_path() else {
        return Err("cannot resolve home directory".into());
    };
    let exists = path.exists();
    if exists && !force {
        let _ = writeln!(out, "  config:  {} (kept)", path.display());
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    write_config(&path)?;
    let label = if exists { "overwrote" } else { "wrote" };
    let _ = writeln!(out, "  config:  {label} {}", path.display());
    Ok(())
}

fn write_config(path: &Path) -> Result<(), String> {
    // Atomic, like every other config writer: an interrupted or
    // full-disk `--force` must not truncate an existing config.
    kage_core::config_edit::update(path, |_| Ok((STARTER_CONFIG.to_owned(), ())))
        .map_err(|e| format!("write {}: {e}", path.display()))
}

/// Show the current credential state. If no provider has a saved key
/// or env var, ask whether to add one now and run the same prompt
/// flow as `kage auth login`.
fn handle_auth<W: Write>(out: &mut W) -> Result<(), String> {
    let store = AuthStore::load()?;
    let workdir = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
    let config = Config::load_layered(&workdir).unwrap_or_default();
    let keys = auth::provider_keys(&config);
    let state = credential_state(&store, &keys, |env| {
        std::env::var(env).is_ok_and(|v| !v.is_empty())
    });
    let custom_env: Vec<String> = state
        .env_keys
        .iter()
        .filter(|(id, _)| config.providers.custom.contains_key(id))
        .map(|(id, env)| format!("{id} via {env}"))
        .collect();
    let _ = writeln!(out, "  {}", credential_line(&state, &custom_env));
    if state.any() {
        return Ok(());
    }

    let _ = write!(out, "  no provider credentials found. Add one now? [Y/n] ");
    let _ = out.flush();
    if !confirm_default_yes()? {
        return Ok(());
    }

    let Some(provider) = prompt_provider()? else {
        let _ = writeln!(out, "  no provider chosen, skipping");
        return Ok(());
    };
    let key = read_secret(&format!("  {provider} API key: "))?;
    if key.is_empty() {
        let _ = writeln!(out, "  empty key, skipping");
        return Ok(());
    }
    AuthStore::update(|store| store.set_api_key(&provider, key))?;
    let _ = writeln!(out, "  saved {provider} key to auth.json");
    Ok(())
}

/// The credential state the auth step reports and gates on.
struct CredentialState {
    /// Entries in the auth store.
    stored: usize,
    /// Providers with a key in the environment, as `(id, env var)`.
    env_keys: Vec<(String, String)>,
}

impl CredentialState {
    /// `true` when the user already has some way to authenticate, so
    /// the wizard must not walk them into adding an irrelevant key.
    fn any(&self) -> bool {
        self.stored > 0 || !self.env_keys.is_empty()
    }
}

/// Summarize the store and the shared provider-key list against
/// `env_set`, so the count works for custom providers and does not
/// depend on the process env in tests.
fn credential_state(
    store: &AuthStore,
    keys: &[auth::ProviderKey],
    env_set: impl Fn(&str) -> bool,
) -> CredentialState {
    CredentialState {
        stored: store.providers.len(),
        env_keys: keys
            .iter()
            .filter(|key| !key.env.is_empty() && env_set(&key.env))
            .map(|key| (key.id.clone(), key.env.clone()))
            .collect(),
    }
}

/// The `auth:` summary line, naming the custom providers whose env
/// var carries a key so a custom-only setup is never mistaken for a
/// missing one.
fn credential_line(state: &CredentialState, custom_env: &[String]) -> String {
    let mut line = format!(
        "auth:    {} stored, {} via env",
        state.stored,
        state.env_keys.len()
    );
    if !custom_env.is_empty() {
        line.push_str(" (custom: ");
        line.push_str(&custom_env.join(", "));
        line.push(')');
    }
    line
}

/// Prompt the user to pick a provider id from [`KNOWN_PROVIDERS`].
fn prompt_provider() -> Result<Option<String>, String> {
    let items: Vec<kage_tui::PickItem> = KNOWN_PROVIDERS
        .iter()
        .map(|p| {
            let label = match kage_provider::catalog::provider(p) {
                Some(info) => format!("{} ({}, {} models)", info.name, p, info.models.len()),
                None => (*p).to_owned(),
            };
            kage_tui::PickItem::simple(*p).with_label(label)
        })
        .collect();
    kage_tui::pick("Select a provider", &items).map_err(|e| format!("picker failed: {e}"))
}

fn confirm_default_yes() -> Result<bool, String> {
    let mut line = String::new();
    io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| format!("read stdin: {e}"))?;
    let trimmed = line.trim().to_ascii_lowercase();
    Ok(matches!(trimmed.as_str(), "" | "y" | "yes"))
}

fn read_secret(prompt: &str) -> Result<String, String> {
    rpassword::prompt_password(prompt).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starter_config_round_trips_through_config_loader() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        write_config(&path).unwrap();
        // The shipped starter file must round-trip through Config::load
        // so users editing it as a starting point get the documented
        // defaults rather than a parse error or unexpected drift.
        let cfg = Config::load(&path).expect("starter config parses");
        assert_eq!(cfg.provider.default_model, "anthropic:claude-sonnet-4-6");
        assert_eq!(cfg.ui.theme, "default");
        assert!(cfg.ui.mouse);
        assert_eq!(cfg.ui.editor, kage_core::config::EditorMode::Modeless);
        assert!(cfg.plugins.disabled.is_empty());
        assert!(cfg.keybindings.bindings.is_empty());
    }

    #[test]
    fn write_config_creates_file_with_starter_body() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        write_config(&path).unwrap();
        let body = fs::read_to_string(&path).unwrap();
        assert_eq!(body, STARTER_CONFIG);
    }

    /// The F2 regression: a custom provider whose `api_key_env` is set
    /// is a credential, so the wizard reports it and never prompts.
    #[test]
    fn a_custom_env_key_counts_as_a_credential_and_is_named() {
        let config: Config = toml::from_str(
            "[providers.custom.lab]\nbase_url = \"http://lab:1/v1\"\napi_key_env = \"MY_KEY\"\n\
             [[providers.custom.lab.models]]\nid = \"m\"\nname = \"M\"\n",
        )
        .unwrap();
        let state = credential_state(&AuthStore::empty(), &auth::provider_keys(&config), |env| {
            env == "MY_KEY"
        });
        assert!(state.any(), "the env key means no credential prompt");
        assert_eq!(
            state.env_keys,
            vec![("lab".to_owned(), "MY_KEY".to_owned())]
        );
        let line = credential_line(&state, &["lab via MY_KEY".to_owned()]);
        assert!(line.contains("custom: lab via MY_KEY"), "{line}");
    }

    #[test]
    fn with_no_credentials_the_wizard_gates_on_a_prompt() {
        let state = credential_state(
            &AuthStore::empty(),
            &auth::provider_keys(&Config::default()),
            |_| false,
        );
        assert!(!state.any());
        assert_eq!(credential_line(&state, &[]), "auth:    0 stored, 0 via env");
    }
}
