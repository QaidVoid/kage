//! The preferences of this client: the theme choice, the toggles the
//! settings dialog writes, and the marks the user puts on sessions.
//!
//! The host keeps most of them, so every client of it shows the same:
//! the settings of [`Prefs::settings`] in its `desktop` settings, and
//! the marks in its own state. What the client stores itself is what it
//! shows until the host answers, or with a host too old to keep them,
//! and what belongs to this device alone: the engine path, the release
//! checks and the last session's options.
//!
//! The stored copy is one JSON document: `desktop.json` in the kage
//! config directory natively, and one `localStorage` entry in the
//! browser. A document that is missing reads as the defaults, and a
//! field it lacks takes its default, so older documents keep loading. A
//! document that does not parse also reads as the defaults, but not
//! quietly: the unreadable file is copied to `desktop.json.corrupt`
//! before the next save can overwrite it, and the reset is reported.

use std::collections::BTreeSet;

use kage_client::wire::{Marks, MarksSetRequest, SessionConfigOption};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::theme::ThemeChoice;

/// Everything the client remembers about itself across launches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Prefs {
    /// The theme: one of the kage themes, or the platform's choice.
    pub theme: ThemeChoice,
    /// Whether Enter sends. Off, Enter adds a newline and Ctrl+Enter
    /// sends.
    pub enter_sends: bool,
    /// Whether the sidebar groups sessions under their project.
    pub group_by_project: bool,
    /// Whether turning swarm mode on asks first.
    pub confirm_swarm: bool,
    /// Lab: swarm cards draw one star per worker.
    pub constellation: bool,
    /// Lab: the context ring opens the gauge with a Compact action.
    pub fuel: bool,
    /// Lab: the turn timeline rail beside the transcript.
    pub rail: bool,
    /// Whether a reply that arrives in bursts shows at a steady pace.
    pub smooth_stream: bool,
    /// Vim mode: normal-mode motions over the transcript, a `:` line
    /// and a modeline. Off by default.
    pub vim: bool,
    /// Sessions pinned to the top of the sidebar.
    pub pinned: BTreeSet<String>,
    /// Models starred in the model picker, as `provider/model`.
    pub starred_models: BTreeSet<String>,
    /// Sessions left out of the sidebar until restored.
    pub archived: BTreeSet<String>,
    /// The `kage` binary the setup screen chose, run when none ships
    /// beside this client.
    pub kage_path: Option<String>,
    /// Unix seconds of the last completed release check, which runs
    /// at most once a day.
    pub update_checked_at: Option<i64>,
    /// The newest release the last check saw, without the `v`. The
    /// engine, this client and the web client share it.
    pub latest_version: Option<String>,
    /// Which release line updates follow: tagged stable releases or
    /// the rolling nightly built from main. One choice governs both
    /// the engine and this client's checks.
    pub channel: Channel,
    /// The newest nightly the last check saw, when the channel is
    /// nightly.
    pub latest_nightly: Option<NightlyBuild>,
    /// Why the last release check failed, when it did. The next
    /// successful check clears it.
    pub check_error: Option<String>,
    /// Whether a release check saw a newer engine or client, raised
    /// as a toast and a badge on the settings entry, and cleared
    /// when the Updates row is looked at.
    pub update_badge: bool,
    /// The model, thinking and mode options the last session showed,
    /// which the welcome pane offers before a session exists.
    pub template: Vec<SessionConfigOption>,
    /// Whether the user has settled what becomes of the preferences this
    /// client had before the host kept them. From then on the host's are
    /// the ones that count.
    pub shared: bool,
    /// The changes the host has not confirmed yet. They outlive a lost
    /// connection and a restart.
    #[serde(skip_serializing_if = "PrefsChange::is_empty")]
    pub unsent: PrefsChange,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            theme: ThemeChoice::System,
            enter_sends: true,
            group_by_project: true,
            confirm_swarm: true,
            constellation: true,
            fuel: true,
            rail: true,
            smooth_stream: true,
            vim: false,
            pinned: BTreeSet::new(),
            starred_models: BTreeSet::new(),
            archived: BTreeSet::new(),
            kage_path: None,
            update_checked_at: None,
            latest_version: None,
            channel: Channel::default(),
            latest_nightly: None,
            check_error: None,
            update_badge: false,
            template: Vec::new(),
            shared: false,
            unsent: PrefsChange::default(),
        }
    }
}

/// Which release line the update checks follow.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    /// Tagged stable releases, the default.
    #[default]
    Latest,
    /// The rolling `nightly` pre-release built from main.
    Nightly,
}

/// One nightly build the last check saw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NightlyBuild {
    /// The full commit sha the nightly was built from.
    pub commit: String,
    /// The UTC date it was published, `YYYY-MM-DD`.
    pub date: String,
}

impl Prefs {
    /// The stored preferences, or `None` when the document does not
    /// parse; the caller warns and backs the file up.
    #[must_use]
    pub fn try_parse(text: &str) -> Option<Self> {
        serde_json::from_str(text).ok()
    }

    /// Reads a stored document; anything unreadable is the defaults.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        Self::try_parse(text).unwrap_or_default()
    }

    /// The document to store.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("prefs serialize")
    }
}

impl Prefs {
    /// The preferences the host keeps among its settings, by their name
    /// in its `desktop` section.
    #[must_use]
    pub fn settings(&self) -> Map<String, Value> {
        let settings = serde_json::json!({
            "theme": self.theme,
            "enter_sends": self.enter_sends,
            "group_by_project": self.group_by_project,
            "confirm_swarm": self.confirm_swarm,
            "constellation": self.constellation,
            "context_gauge": self.fuel,
            "timeline": self.rail,
            "smooth_stream": self.smooth_stream,
            "vim": self.vim,
            "channel": self.channel,
        });
        match settings {
            Value::Object(settings) => settings,
            _ => Map::new(),
        }
    }

    /// Takes over `settings`, in the shape [`Self::settings`] gives. An
    /// unknown name or a value that does not fit is left out.
    pub fn set_settings(&mut self, settings: &Map<String, Value>) {
        fn take<T: DeserializeOwned>(slot: &mut T, value: &Value) {
            if let Ok(value) = T::deserialize(value) {
                *slot = value;
            }
        }
        for (name, value) in settings {
            match name.as_str() {
                "theme" => take(&mut self.theme, value),
                "enter_sends" => take(&mut self.enter_sends, value),
                "group_by_project" => take(&mut self.group_by_project, value),
                "confirm_swarm" => take(&mut self.confirm_swarm, value),
                "constellation" => take(&mut self.constellation, value),
                "context_gauge" => take(&mut self.fuel, value),
                "timeline" => take(&mut self.rail, value),
                "smooth_stream" => take(&mut self.smooth_stream, value),
                "vim" => take(&mut self.vim, value),
                "channel" => take(&mut self.channel, value),
                _ => {}
            }
        }
    }

    /// The marks on sessions and models.
    #[must_use]
    pub fn marks(&self) -> Marks {
        Marks {
            pinned: self.pinned.clone(),
            archived: self.archived.clone(),
            starred: self.starred_models.clone(),
        }
    }

    fn set_marks(&mut self, marks: Marks) {
        self.pinned = marks.pinned;
        self.archived = marks.archived;
        self.starred_models = marks.starred;
    }
}

/// The preferences the host keeps, as it last sent them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostPrefs {
    /// The settings that are set, by name.
    pub settings: Map<String, Value>,
    /// The marks on sessions and models.
    pub marks: Marks,
}

impl HostPrefs {
    /// Reads them from a `_kage/config/get` snapshot, or `None` for a
    /// host that does not keep them.
    #[must_use]
    pub fn read(config: &Value) -> Option<Self> {
        Some(Self {
            settings: config.get("desktop")?.as_object()?.clone(),
            marks: Marks::deserialize(config.get("marks")?).ok()?,
        })
    }

    /// Makes `change` in them.
    #[must_use]
    pub fn with(mut self, change: &PrefsChange) -> Self {
        self.settings.extend(change.settings.clone());
        change.marks.apply(&mut self.marks);
        self
    }

    /// Makes `prefs` what the host keeps. Before the user has settled
    /// what becomes of the client's own ones, those the host lacks stay.
    pub fn show_in(&self, prefs: &mut Prefs) {
        let mut marks = self.marks.clone();
        if prefs.shared {
            prefs.set_settings(&Prefs::default().settings());
        } else {
            marks.pinned.extend(prefs.pinned.iter().cloned());
            marks.archived.extend(prefs.archived.iter().cloned());
            marks.starred.extend(prefs.starred_models.iter().cloned());
        }
        prefs.set_settings(&self.settings);
        prefs.set_marks(marks);
    }

    /// What `prefs` has that the host lacks: the settings that differ
    /// from the defaults, and the marks.
    #[must_use]
    pub fn missing(&self, prefs: &Prefs) -> PrefsChange {
        let mut change = PrefsChange::between(&Prefs::default(), prefs);
        change
            .settings
            .retain(|name, _| !self.settings.contains_key(name));
        change
            .marks
            .pinned
            .retain(|id, _| !self.marks.pinned.contains(id));
        change
            .marks
            .archived
            .retain(|id, _| !self.marks.archived.contains(id));
        change
            .marks
            .starred
            .retain(|id, _| !self.marks.starred.contains(id));
        change
    }
}

/// A change of the preferences the host keeps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrefsChange {
    /// The settings that change, by name.
    pub settings: Map<String, Value>,
    /// The marks that change.
    pub marks: MarksSetRequest,
}

impl PrefsChange {
    /// The change that turns `before` into `after`.
    #[must_use]
    pub fn between(before: &Prefs, after: &Prefs) -> Self {
        let old = before.settings();
        let mut settings = after.settings();
        settings.retain(|name, value| old.get(name) != Some(value));
        Self {
            settings,
            marks: MarksSetRequest::between(&before.marks(), &after.marks()),
        }
    }

    /// Whether nothing changes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.settings.is_empty() && self.marks.is_empty()
    }

    /// Adds `later`, which wins where both change the same.
    pub fn merge(&mut self, later: Self) {
        self.settings.extend(later.settings);
        self.marks.pinned.extend(later.marks.pinned);
        self.marks.archived.extend(later.marks.archived);
        self.marks.starred.extend(later.marks.starred);
    }

    /// Drops what `settled` holds too. A value that has changed since
    /// stays.
    pub fn settle(&mut self, settled: &Self) {
        self.settings
            .retain(|name, value| settled.settings.get(name) != Some(value));
        for (marks, settled) in [
            (&mut self.marks.pinned, &settled.marks.pinned),
            (&mut self.marks.archived, &settled.marks.archived),
            (&mut self.marks.starred, &settled.marks.starred),
        ] {
            marks.retain(|id, on| settled.get(id) != Some(on));
        }
    }

    /// What it holds, such as `3 settings and 1 pinned session`.
    #[must_use]
    pub fn summary(&self) -> String {
        let parts: Vec<String> = [
            (self.settings.len(), "setting"),
            (self.marks.pinned.len(), "pinned session"),
            (self.marks.archived.len(), "archived session"),
            (self.marks.starred.len(), "starred model"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| format!("{count} {what}{}", if count == 1 { "" } else { "s" }))
        .collect();
        match parts.split_last() {
            Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
            _ => parts.concat(),
        }
    }
}

/// The stored preferences, or the defaults when none are stored. A
/// document that is present but unreadable warns and is copied aside
/// as `desktop.json.corrupt`, so nothing silently eats it.
#[must_use]
pub fn load() -> Prefs {
    let Some(text) = storage::read() else {
        return Prefs::default();
    };
    match Prefs::try_parse(&text) {
        Some(prefs) => prefs,
        None => {
            storage::backup(&text);
            crate::warn(
                "the saved preferences did not parse; the defaults are in use and the file is kept as desktop.json.corrupt",
            );
            Prefs::default()
        }
    }
}

/// Stores `prefs`. The write lands through a sibling temporary file
/// and a rename, so a crash mid-write leaves the old document, never
/// a torn one. A failed write is reported on stderr and otherwise
/// ignored: the running app keeps its state either way.
pub fn save(prefs: &Prefs) {
    if let Err(error) = storage::write(&prefs.to_json()) {
        crate::warn(&format!("saving preferences failed: {error}"));
    }
}

/// The kage config directory the way the engine resolves it, for
/// display: `$XDG_CONFIG_HOME/kage` when set, else `%APPDATA%\\kage`
/// on Windows, else `~/.config/kage`.
#[must_use]
pub fn display_config_dir() -> String {
    let env = |key: &str| {
        std::env::var_os(key)
            .map(|value| value.to_string_lossy().into_owned())
            .filter(|value| !value.trim().is_empty())
    };
    if let Some(dir) = env("XDG_CONFIG_HOME") {
        return std::path::PathBuf::from(dir)
            .join("kage")
            .to_string_lossy()
            .into_owned();
    }
    if cfg!(windows) {
        return env("APPDATA")
            .map(|dir| std::path::PathBuf::from(dir).join("kage"))
            .unwrap_or_else(|| std::path::PathBuf::from("%APPDATA%").join("kage"))
            .to_string_lossy()
            .into_owned();
    }
    match env("HOME") {
        Some(home) => std::path::PathBuf::from(home).join(".config").join("kage"),
        None => std::path::PathBuf::from("~/.config/kage"),
    }
    .to_string_lossy()
    .into_owned()
}

#[cfg(not(target_arch = "wasm32"))]
mod storage {
    use std::path::{Path, PathBuf};

    use kage_client::unquote_and_trim;

    /// The config base directory from the environment values, in the
    /// platform's order: `XDG_CONFIG_HOME` first, then `%APPDATA%` on
    /// Windows, then `HOME/.config`, with `%USERPROFILE%` standing in
    /// for an unset `HOME` on Windows. Quoted and spaced values are
    /// cleaned, and a value that cleans to empty falls through to the
    /// next source.
    fn config_base(
        xdg: Option<&str>,
        home: Option<&str>,
        appdata: Option<&str>,
        userprofile: Option<&str>,
    ) -> Option<PathBuf> {
        fn clean(value: Option<&str>) -> Option<&str> {
            value
                .map(unquote_and_trim)
                .filter(|value| !value.is_empty())
        }
        let home_config =
            |value: Option<&str>| clean(value).map(|home| PathBuf::from(home).join(".config"));
        if cfg!(windows) {
            clean(xdg)
                .map(PathBuf::from)
                .or_else(|| clean(appdata).map(PathBuf::from))
                .or_else(|| home_config(home))
                .or_else(|| clean(userprofile).map(|user| PathBuf::from(user).join(".config")))
        } else {
            clean(xdg).map(PathBuf::from).or_else(|| home_config(home))
        }
    }

    /// `desktop.json` in the kage config directory: `$XDG_CONFIG_HOME/kage`,
    /// else the platform's own base, else `~/.config/kage`.
    fn path() -> Option<PathBuf> {
        let env =
            |key: &str| std::env::var_os(key).map(|value| value.to_string_lossy().into_owned());
        let base = config_base(
            env("XDG_CONFIG_HOME").as_deref(),
            env("HOME").as_deref(),
            env("APPDATA").as_deref(),
            env("USERPROFILE").as_deref(),
        )?;
        Some(base.join("kage").join("desktop.json"))
    }

    /// The unreadable document's sibling, kept for diagnosis.
    fn corrupt_path(path: &Path) -> PathBuf {
        path.with_extension("json.corrupt")
    }

    /// Writes `text` to a sibling temporary file and renames it over
    /// `path`, so `path` holds either the old document or the new one,
    /// never a torn half.
    fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub(super) fn read() -> Option<String> {
        std::fs::read_to_string(path()?).ok()
    }

    pub(super) fn write(text: &str) -> Result<(), String> {
        let path = path().ok_or("no config directory")?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        write_atomic(&path, text)
    }

    /// Copies `text` to the document's `.corrupt` sibling, so a save
    /// cannot be what erases it. Best effort: the reset is already
    /// reported.
    pub(super) fn backup(text: &str) {
        let Some(path) = path() else {
            return;
        };
        let _ = std::fs::write(corrupt_path(&path), text);
    }
    #[cfg(test)]
    mod tests {
        use super::{config_base, corrupt_path, write_atomic};
        use std::path::PathBuf;

        #[test]
        fn quoted_and_spaced_values_clean_to_the_real_path() {
            assert_eq!(
                config_base(Some(" \"/cfg/kage\" "), None, None, None),
                Some(PathBuf::from("/cfg/kage"))
            );
        }

        #[test]
        fn an_empty_value_falls_through_to_the_next_source() {
            assert_eq!(
                config_base(Some("   "), Some("/home/u"), None, None),
                Some(PathBuf::from("/home/u/.config"))
            );
            assert_eq!(config_base(None, None, None, None), None);
        }

        #[test]
        fn the_backup_sits_beside_the_document() {
            assert_eq!(
                corrupt_path(&PathBuf::from("/cfg/kage/desktop.json")),
                PathBuf::from("/cfg/kage/desktop.json.corrupt")
            );
        }

        #[test]
        fn an_atomic_write_leaves_no_temporary_file_and_lands_whole() {
            let dir = std::env::temp_dir().join(format!(
                "kage-desktop-prefs-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|since| since.subsec_nanos())
                    .unwrap_or(0)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("desktop.json");
            write_atomic(&path, "first").unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
            write_atomic(&path, "second").unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
            assert_eq!(
                std::fs::read_dir(&dir).unwrap().count(),
                1,
                "no temporary file survives a save"
            );
            let _ = std::fs::remove_dir_all(dir);
        }

        #[cfg(not(windows))]
        #[test]
        fn the_unix_order_is_xdg_then_home_and_windows_bases_are_ignored() {
            assert_eq!(
                config_base(
                    None,
                    Some("/home/u"),
                    Some("/appdata"),
                    Some("C:\\Users\\u")
                ),
                Some(PathBuf::from("/home/u/.config"))
            );
            assert_eq!(
                config_base(Some("/cfg"), Some("/home/u"), Some("/appdata"), None),
                Some(PathBuf::from("/cfg"))
            );
        }

        #[cfg(windows)]
        #[test]
        fn the_windows_order_is_xdg_appdata_home_userprofile() {
            assert_eq!(
                config_base(Some(""), None, Some("C:\\App\\Roaming"), None),
                Some(PathBuf::from("C:\\App\\Roaming"))
            );
            assert_eq!(
                config_base(Some(""), Some("C:\\Users\\u"), Some("C:\\App"), None),
                Some(PathBuf::from("C:\\App"))
            );
            assert_eq!(
                config_base(Some(""), None, None, Some("C:\\Users\\u")),
                Some(PathBuf::from("C:\\Users\\u\\.config"))
            );
            assert_eq!(
                config_base(
                    Some("C:\\cfg"),
                    Some("C:\\Users\\u"),
                    Some("C:\\App"),
                    Some("C:\\Users\\u")
                ),
                Some(PathBuf::from("C:\\cfg"))
            );
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod storage {
    /// The `localStorage` key the document lives under, and the key
    /// the unreadable document is copied to.
    const KEY: &str = "kage.desktop";
    const CORRUPT: &str = "kage.desktop.corrupt";

    fn local() -> Option<web_sys::Storage> {
        web_sys::window()?.local_storage().ok().flatten()
    }

    pub(super) fn read() -> Option<String> {
        local()?.get_item(KEY).ok().flatten()
    }

    pub(super) fn write(text: &str) -> Result<(), String> {
        local()
            .ok_or("no local storage")?
            .set_item(KEY, text)
            .map_err(|_| "local storage refused the write".to_owned())
    }

    /// Copies the unreadable document aside under its own key, so the
    /// next save cannot be what erases it. Best effort.
    pub(super) fn backup(text: &str) {
        if let Some(storage) = local() {
            let _ = storage.set_item(CORRUPT, text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Prefs;
    use crate::theme::ThemeChoice;

    #[test]
    fn a_document_round_trips_and_missing_fields_take_defaults() {
        let mut prefs = Prefs {
            theme: ThemeChoice::Named("kimi-light".into()),
            enter_sends: false,
            ..Prefs::default()
        };
        prefs.pinned.insert("s1".into());
        assert_eq!(Prefs::parse(&prefs.to_json()), prefs);

        let old = Prefs::parse(r#"{"theme": "shadow"}"#);
        assert_eq!(
            old.theme,
            ThemeChoice::Named("kage-shadow".into()),
            "an older client's name still reads"
        );
        assert!(
            old.enter_sends && old.constellation,
            "absent fields default"
        );
        assert_eq!(Prefs::parse("not json"), Prefs::default());
    }

    #[test]
    fn a_corrupt_document_reports_and_a_partial_one_does_not() {
        assert!(
            Prefs::try_parse("{not json").is_none(),
            "the caller learns the document is unreadable"
        );
        assert!(
            Prefs::try_parse(r#"{"theme": "kage-shadow"}"#).is_some(),
            "a valid document with absent fields still parses"
        );
    }
}
