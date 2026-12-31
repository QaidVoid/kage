//! Persistent UI state, separate from credentials.
//!
//! [`State`] remembers the last provider-qualified model the user
//! picked, the last binary version seen, and the last authentication
//! failure per provider. The file format is versioned so future entries
//! can land without churn.
//! Persisted at `$XDG_STATE_HOME/kage/kage.state.stav` (default
//! `~/.local/state/kage/kage.state.stav`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use kage_acp::acp::{Marks, MarksSetRequest};
use kage_core::LoopError;
use kage_core::protocol::RunOutcome;
use serde::{Deserialize, Serialize};

const FORMAT_VERSION: u32 = 1;

const SCHEMA: &str = include_str!("state/store.stav");

/// The name of the file.
const FILE: &str = "kage.state.stav";

/// The name of the file an older kage kept the state in.
pub(crate) const LEGACY_FILE: &str = "state.json";

/// Serialised UI state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// Schema version so future bumps can migrate.
    #[serde(default = "default_version")]
    pub version: u32,
    /// Last `provider/model` the user successfully ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_model: Option<String>,
    /// Last `kage` binary version (`kage_core::build::version()`) that opened
    /// the TUI. Compared on startup to detect upgrades.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_version: Option<String>,
    /// Detail of the last authentication failure per provider id.
    /// Cleared by a completed run on that provider or a successful
    /// `:login <provider>`. Startup notices quote an entry only while
    /// the provider still has credentials, so an entry for a provider
    /// since logged out stays dormant.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub auth_failures: BTreeMap<String, String>,
    /// The marks on sessions and models that every client shows.
    #[serde(default, skip_serializing_if = "no_marks")]
    pub marks: Marks,
}

fn no_marks(marks: &Marks) -> bool {
    *marks == Marks::default()
}

fn default_version() -> u32 {
    FORMAT_VERSION
}

impl State {
    /// Construct an empty state.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            version: FORMAT_VERSION,
            last_model: None,
            last_seen_version: None,
            auth_failures: BTreeMap::new(),
            marks: Marks::default(),
        }
    }

    /// Apply a finished run on the provider-qualified `model` to
    /// [`Self::auth_failures`]: an authentication failure is recorded
    /// against its provider and a completed run clears it. Returns
    /// whether anything changed.
    pub fn note_run(&mut self, model: &str, outcome: &RunOutcome) -> bool {
        let provider = kage_core::split_model(model).map_or(model, |(p, _)| p);
        match outcome {
            RunOutcome::Completed => self.auth_failures.remove(provider).is_some(),
            RunOutcome::Failed {
                error: LoopError::Auth { message },
            } if !provider.is_empty() => {
                let prev = self
                    .auth_failures
                    .insert(provider.to_owned(), message.clone());
                prev.as_ref() != Some(message)
            }
            _ => false,
        }
    }

    /// Default on-disk path: `$XDG_STATE_HOME/kage/kage.state.stav`.
    pub fn default_path() -> Result<PathBuf, String> {
        Ok(crate::state_root()?.join(FILE))
    }

    /// Load state from `path`. Returns an empty state when the file
    /// does not exist; surfaces every other I/O or decode error.
    pub fn load_from(path: &Path) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(raw) => kage_core::data::read(SCHEMA, &raw)
                .map_err(|e| format!("state: parse {}: {e}", path.display())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::empty()),
            Err(err) => Err(format!("state: read {}: {err}", path.display())),
        }
    }

    /// Convenience wrapper over [`Self::load_from`] using the default
    /// path. A corrupt or unreadable state file is reported on stderr
    /// before falling back to empty state, so the user knows their
    /// saved preferences were lost rather than silently wiped. A
    /// missing file is not an error ([`Self::load_from`] yields empty).
    pub fn load() -> Self {
        match Self::default_path().and_then(|p| Self::load_from(&p)) {
            Ok(state) => state,
            Err(err) => {
                eprintln!("kage: {err}; starting from empty state");
                Self::empty()
            }
        }
    }

    /// Writes the state to `path`, replacing the file.
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        kage_core::data::update(path, |_| Ok((kage_core::data::render(SCHEMA, self)?, ())))
            .map_err(|error| format!("state: {}: {error}", path.display()))
    }

    /// Changes the state at `path` under a lock every writer shares, so
    /// two changes at once both survive. Writes only what changed, and
    /// leaves a file it cannot read as it is. The file is private like
    /// the credential stores, because it records upstream auth-failure
    /// text verbatim.
    fn update_at<T>(path: &Path, change: impl FnOnce(&mut Self) -> T) -> Result<T, String> {
        kage_core::data::update(path, |raw| {
            let before = if raw.is_empty() {
                Self::empty()
            } else {
                kage_core::data::read(SCHEMA, raw)?
            };
            let mut state = before.clone();
            let output = change(&mut state);
            if state == before {
                return Ok((raw.to_owned(), output));
            }
            Ok((kage_core::data::render(SCHEMA, &state)?, output))
        })
        .map_err(|error| format!("state: {}: {error}", path.display()))
    }

    fn update<T>(change: impl FnOnce(&mut Self) -> T) -> Result<T, String> {
        Self::update_at(&Self::default_path()?, change)
    }
}

/// The marks on sessions and models, or `None` when the state cannot be
/// read.
pub fn marks() -> Option<Marks> {
    let state = State::load_from(&State::default_path().ok()?).ok()?;
    Some(state.marks)
}

/// Makes the change `request` asks for and returns every mark after it.
pub fn set_marks(request: &MarksSetRequest) -> Result<Marks, String> {
    State::update(|state| {
        request.apply(&mut state.marks);
        state.marks.clone()
    })
}

/// Update the saved last-used model. Returns `Ok(true)` if the file
/// was written, `Ok(false)` if `model` already matched the saved
/// value, or an error string on I/O failure. Callers decide how to
/// surface failures: print mode logs to stderr, the TUI pushes a
/// `kage:error` block (stderr would corrupt the alt screen).
pub fn record_last_model(model: &str) -> Result<bool, String> {
    State::update(|state| {
        let changed = state.last_model.as_deref() != Some(model);
        state.last_model = Some(model.to_owned());
        changed
    })
}

/// Record the running binary version into [`State::last_seen_version`]
/// and report whether it changed since the last run.
///
/// Returns `Ok(Some(previous))` when the saved version differed from
/// `current` (the caller can surface a "kage updated from X to Y"
/// notice), `Ok(None)` when this is the first run or the version
/// matches. The state file is rewritten on a real change; first-run
/// also writes so subsequent launches do not all look like upgrades.
pub fn record_version_seen(current: &str) -> Result<Option<String>, String> {
    State::update(|state| {
        let previous = state.last_seen_version.replace(current.to_owned());
        previous.filter(|previous| previous != current)
    })
}

/// Apply a finished run to the saved auth failures (see
/// [`State::note_run`]), writing the file only when it changed.
pub fn record_run_outcome(model: &str, outcome: &RunOutcome) -> Result<(), String> {
    State::update(|state| state.note_run(model, outcome)).map(drop)
}

/// Forget the saved auth failure for `provider`, writing the file only
/// when one was recorded.
pub fn clear_auth_failure(provider: &str) -> Result<(), String> {
    State::update(|state| state.auth_failures.remove(provider)).map(drop)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn a_saved_state_reads_back() {
        let mut state = State::empty();
        state.last_model = Some("zai-coding:glm-4.6".into());
        let dir = tempdir().unwrap();
        let path = dir.path().join(FILE);
        state.save_to(&path).unwrap();
        let read = State::load_from(&path).unwrap();
        assert_eq!(read, state);
    }

    /// Where the platform has modes: the state file records upstream
    /// auth-failure text, so it must not be group- or world-readable.
    #[test]
    #[cfg(unix)]
    fn the_state_file_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempdir().unwrap();
        let path = dir.path().join(FILE);
        State::empty().save_to(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn changes_made_at_once_all_survive() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(FILE);
        std::thread::scope(|scope| {
            for n in 0..8 {
                let path = &path;
                scope.spawn(move || {
                    State::update_at(path, |state| state.marks.pinned.insert(format!("s{n}")))
                });
            }
        });
        assert_eq!(State::load_from(&path).unwrap().marks.pinned.len(), 8);
    }

    #[test]
    fn a_change_leaves_an_unreadable_file_as_it_is() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(FILE);
        fs::write(&path, "version = ").unwrap();
        assert!(State::update_at(&path, |state| state.last_model.take()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "version = ");
    }

    #[test]
    fn missing_file_loads_as_empty() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nope.json");
        let state = State::load_from(&path).unwrap();
        assert!(state.last_model.is_none());
    }

    #[test]
    fn skip_serializing_none_keeps_file_clean() {
        let state = State::empty();
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.json");
        state.save_to(&path).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("last_model"), "raw was: {raw}");
        assert!(!raw.contains("last_seen_version"), "raw was: {raw}");
        assert!(!raw.contains("auth_failures"), "raw was: {raw}");
    }

    #[test]
    fn last_seen_version_round_trips() {
        let mut state = State::empty();
        state.last_seen_version = Some("0.2.0".into());
        let dir = tempdir().unwrap();
        let path = dir.path().join(FILE);
        state.save_to(&path).unwrap();
        let read = State::load_from(&path).unwrap();
        assert_eq!(read.last_seen_version.as_deref(), Some("0.2.0"));
    }

    #[test]
    fn state_files_missing_last_seen_version_load_as_none() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(FILE);
        fs::write(&path, "version = 1\nlast_model = \"x:y\"\n").unwrap();
        let state = State::load_from(&path).unwrap();
        assert!(state.last_seen_version.is_none());
        assert_eq!(state.last_model.as_deref(), Some("x:y"));
    }

    fn auth_failed(message: &str) -> RunOutcome {
        RunOutcome::Failed {
            error: LoopError::Auth {
                message: message.into(),
            },
        }
    }

    #[test]
    fn auth_failure_is_recorded_per_provider_and_persists() {
        let mut state = State::empty();
        assert!(state.note_run("zai-coding-plan:glm-4.6", &auth_failed("status 401")));
        assert!(!state.note_run("zai-coding-plan:glm-4.6", &auth_failed("status 401")));
        let dir = tempdir().unwrap();
        let path = dir.path().join(FILE);
        state.save_to(&path).unwrap();
        let read = State::load_from(&path).unwrap();
        assert_eq!(
            read.auth_failures
                .get("zai-coding-plan")
                .map(String::as_str),
            Some("status 401")
        );
    }

    #[test]
    fn completed_run_clears_only_its_provider() {
        let mut state = State::empty();
        state.note_run("zai:glm-4.6", &auth_failed("bad key"));
        state.note_run("openai:gpt-4o", &auth_failed("bad key"));
        assert!(state.note_run("zai:glm-4.6", &RunOutcome::Completed));
        assert!(!state.auth_failures.contains_key("zai"));
        assert!(state.auth_failures.contains_key("openai"));
        assert!(!state.note_run("zai:glm-4.6", &RunOutcome::Completed));
    }

    #[test]
    fn other_outcomes_leave_failures_alone() {
        let mut state = State::empty();
        state.note_run("zai:glm-4.6", &auth_failed("bad key"));
        let provider_error = RunOutcome::Failed {
            error: LoopError::Provider {
                message: "boom".into(),
            },
        };
        assert!(!state.note_run("zai:glm-4.6", &provider_error));
        assert!(!state.note_run("zai:glm-4.6", &RunOutcome::Cancelled));
        assert!(state.auth_failures.contains_key("zai"));
    }
}
