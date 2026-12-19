//! Explicit, offline inventory for migration. This is never a startup loader.
//! A report cannot authorize conversion, grant access or attest to a later read.

use std::path::Path;

mod capture;
mod classify;
pub mod conversion;
#[cfg(test)]
mod tests;

/// Directories chosen by the caller. No environment lookup or path from a
/// document can add a directory to the scan.
#[derive(Clone, Copy, Default)]
pub struct Roots<'a> {
    /// User configuration directory, including the default plugins directory.
    pub user: Option<&'a Path>,
    /// Selected working directory. Only its .kage inputs are inventoried.
    pub project: Option<&'a Path>,
    /// Separately authorized legacy plugins directory. A configured override
    /// remains a manual decision even when this directory is supplied.
    pub custom_plugins: Option<&'a Path>,
    /// Selected Kage data root. Only plugin-state metadata is inspected.
    pub data: Option<&'a Path>,
    /// Selected older Kage state root. Only plugin-state metadata is inspected.
    pub state: Option<&'a Path>,
}

/// Input namespace, independent of directory names.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Root {
    /// User configuration.
    User,
    /// Selected project data, without trust.
    Project,
    /// Separately selected plugin installation.
    CustomPlugins,
    /// Current data location of private plugin state.
    Data,
    /// Older state location of private plugin state.
    State,
}

/// What the reviewer needs to account for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    /// A legacy settings document.
    Config,
    /// A setting or an explicit empty collection.
    Setting,
    /// A requested elevation, never a new grant.
    Grant,
    /// Arbitrary private plugin data.
    PluginData,
    /// An explicit installation path.
    CustomPath,
    /// A theme document.
    Theme,
    /// An installed directory.
    Package,
    /// A package descriptor.
    Manifest,
    /// An entry script or single-file plugin.
    Script,
    /// A library under lua/.
    Module,
    /// Registry bookkeeping, never installation authority.
    Lock,
    /// Private plugin state. No JSON data is read or transferred.
    PluginState,
    /// A destination or other new-generation input already exists.
    Destination,
    /// A search directory or an alias of one.
    Directory,
    /// Unrecognized input to preserve.
    Unknown,
}

/// Required disposition. Even a candidate needs validation and an explicit
/// choice before conversion. No disposition permits activation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    /// Validate the sparse value in its role before proposing conversion.
    Validate,
    /// Compare the GUI and terminal projections before converting.
    ComparePalette,
    /// A theme path cannot name a checked theme. Resolve it manually.
    ReviewThemePath,
    /// Review commands, hooks, vetoes, providers and policy manually.
    /// Port supported features or explicitly accept their loss.
    ReviewCode,
    /// Keep the original and resolve the incomplete or malformed input.
    Repair,
    /// Compare conflicting installs, preserving local edits.
    ResolveConflict,
    /// Leave the link or hard link intact and review its target separately.
    ReviewAlias,
    /// Keep unrelated data and unknown fields for manual review.
    Preserve,
    /// Choose a separate authorized directory. Never follow this value.
    SelectRoot,
    /// Review the old policy or provider and require fresh approval.
    ReviewPolicy,
    /// Keep the positive restriction, including for future packages.
    KeepAllowlist,
    /// Move restrictions to user control or block the migration.
    UserOnly,
    /// Replace command text with a checked, permitted binding or remove it.
    Rebind,
    /// Reassess capabilities independently. Old grants are retired.
    RetireGrant,
    /// Inspect the existing generation without overwriting anything.
    CheckGeneration,
}

impl Action {
    /// Operator guidance suitable for a private dry run. Never embeds input.
    #[must_use]
    pub fn guidance(self) -> &'static str {
        match self {
            Self::Validate => {
                "Check the sparse value and compare effective settings before conversion."
            }
            Self::ReviewThemePath => {
                "Inspect the theme separately and choose a simple theme name without a path."
            }
            Self::ComparePalette => {
                "Validate terminal groups and GUI colors before proposing a theme."
            }
            Self::ReviewCode => {
                "Lua will not run. Review commands, skills, UI, tools, providers, transforms, hooks, vetoes and policy. Port supported behavior or explicitly accept its loss."
            }
            Self::Repair => {
                "Keep the original. Resolve malformed, unknown or incomplete inputs before retrying."
            }
            Self::ResolveConflict => {
                "Check for a name conflict and preserve local edits before choosing an installation."
            }
            Self::ReviewAlias => "Keep the link untouched. Review its target separately.",
            Self::Preserve => {
                "Leave the original in place. Review any unrecognized or private data manually."
            }
            Self::SelectRoot => {
                "Select the custom plugin directory explicitly for a separate inventory."
            }
            Self::ReviewPolicy => {
                "Block use until the policy or service is reviewed and approved again."
            }
            Self::KeepAllowlist => {
                "Preserve the positive allowlist, including its restriction on future installs."
            }
            Self::UserOnly => "Resolve this in user settings. Project data cannot authorize it.",
            Self::Rebind => "Choose a permitted checked command or explicitly retire the binding.",
            Self::RetireGrant => {
                "Discard legacy authority. Review requested capabilities independently."
            }
            Self::CheckGeneration => {
                "Inspect the existing generation and its completion record before attempting migration."
            }
        }
    }
}

/// Redacted item. A source number identifies a path in component order
/// within its root. Children of a document share its number. Their order
/// follows sorted TOML keys depth first, with arrays in source order.
/// No path, dynamic key, source text, content digest or value is returned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Item {
    /// Selected namespace.
    pub root: Root,
    /// One-based source number in this snapshot only.
    pub source: usize,
    /// One-based leaf number within a config. None for whole sources.
    pub field: Option<usize>,
    /// Category of input.
    pub kind: Kind,
    /// Known section name for a setting, never a user-defined key.
    pub section: Option<&'static str>,
    /// Whether any selected document's disable or nonempty allowlist
    /// would exclude this installation independently of project trust.
    /// False never implies that it can load.
    pub restricted: bool,
    /// Next step for the operator.
    pub action: Action,
}

/// Why the entire inventory must be repeated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// A root or entry could not be inspected safely.
    Unreadable,
    /// Inconsistent snapshots. Stop writers and try again.
    Changed,
    /// Split the inventory or review oversized inputs separately.
    Limit,
}

/// Inspect explicit absolute roots twice, returning only a stable dry run.
/// Missing inputs are optional. A linked root must be selected separately
/// by its real path. Only TOML configuration, themes and manifests are read.
/// Code and lock files are identified by metadata alone.
///
/// # Errors
///
/// Fails closed on incomplete enumeration, changes, or more than 512
/// entries, 16 directory levels, 64 KiB per document, 1 MiB of text
/// or 8192 report items per pass. Settings permit 24 levels and a
/// cumulative 4 MiB of key paths across all leaves.
pub fn inspect(roots: Roots<'_>) -> Result<Vec<Item>, Error> {
    inspect_between(roots, || {})
}

fn inspect_between(roots: Roots<'_>, between: impl FnOnce()) -> Result<Vec<Item>, Error> {
    let snapshot = capture::scan(roots)?;
    between();
    if snapshot != capture::scan(roots)? {
        return Err(Error::Changed);
    }
    classify::report(&snapshot)
}
