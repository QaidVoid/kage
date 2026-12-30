//! kage's plugin layer: Stav packages, the registries they fill, and the
//! state they share with the host.

pub mod api;

/// Checks that `name` is a capability `plugins.capabilities` may
/// grant.
///
/// # Errors
///
/// The name is unknown; the message lists the known ones.
pub fn check_capability(name: &str) -> Result<(), String> {
    if Capability::parse(name).is_some() {
        return Ok(());
    }
    let mut known: Vec<_> = Capability::PLAIN.map(|cap| cap.name()).to_vec();
    known.extend(Capability::SCOPED.map(str::to_owned));
    Err(format!(
        "unknown capability `{name}`; known: {}",
        known.join(", ")
    ))
}

/// What capability `name` lets a package do, in a few words, or `None`
/// for a name kage does not know.
#[must_use]
pub fn capability_summary(name: &str) -> Option<String> {
    Capability::parse(name).map(|cap| cap.summary())
}

pub mod chrome;
pub mod coalesce;
pub mod effects;
pub mod error;
pub mod events;
pub mod highlight;
pub mod hooks;
pub mod host;
pub mod invocation;
pub mod keymap;
pub mod lifecycle;
pub mod mcp;
pub mod messages;
pub mod notices;
pub(crate) mod options;
pub mod package;
pub mod projections;
pub mod registry;
pub mod runtime;
pub mod session_effects;
pub mod session_plugins;
pub(crate) mod session_write;
pub mod sessions;
pub mod slots;
pub mod status;
#[cfg(test)]
mod testing;
pub mod typed_input;
pub mod ui;
pub mod watcher;

pub use api::{HostLog, LogLevel, SharedHostLog, StderrHostLog, default_host_log};
pub use chrome::ChromeSpan;
pub use error::PluginError;
pub use events::{DiscoveryEntries, KNOWN_EVENTS, SessionOpDecision};
pub use highlight::{SharedHighlights, SharedThemeResolver, ThemeBase, ThemeResolver};
pub use host::{CommandReply, PackageHost, PackageSource, Paths};
pub use invocation::Invocation;
pub use keymap::SharedKeymap;
pub use lifecycle::{SharedCompactRequest, SharedUsage};
pub use messages::{PendingMessage, PendingRole, SharedPendingMessages};
pub use options::SharedOptions;
pub use runtime::{PluginRuntime, PluginRuntimeBuilder};
pub use session_write::{SharedSessionEntries, SharedSwitchRequest, SwitchTarget};
pub use sessions::{PendingSessionOp, SharedForkRequest, SharedSessionList, SharedSessionOps};
pub use slots::{SharedUiState, SlotItem, SlotName, SlotSpec, SlotSpecs, Slots, UiState};
pub use status::SharedStatus;
pub use typed_input::api::{About, Capability, Descriptor};
pub use ui::{ConfirmRequest, EditorRequest, InputRequest, SelectItem, SelectRequest};
pub use watcher::PluginWatcher;
