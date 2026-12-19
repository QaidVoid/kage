//! Reviewed, inactive file conversion. No runtime selection or publication.
//! The native host retains the plan while the operator decides on every row.

use std::path::Path;

use kage_core::config::composition::{Environment, migration::Differences};

use super::{Action, Item, Kind, Roots, capture, classify};

mod documents;
mod stage;
#[cfg(test)]
mod tests;

/// One explicit decision for a row in the private inventory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    /// Retain supported sparse settings, restrictions or palette data.
    Convert,
    /// Retain policy data for fresh review, without approving its use.
    ReviewPolicy,
    /// Preserve private state or unrelated inputs at their original location.
    LeaveOriginal,
    /// Leave a configured custom plugin directory and all of its contents
    /// outside the conversion. Any separately selected root still requires
    /// a decision for each item. No path from a document is opened.
    LeaveCustomRoot,
    /// Acknowledge a lost workflow, command, private setting or old grant.
    AcceptLoss,
}

/// Safe reasons for refusing a candidate. Never contains source text or paths.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// The selected inputs changed or could not be inspected completely.
    Inventory,
    /// A row has no valid disposition or requires manual repair.
    Unresolved,
    /// Provider-mode permission requests will be denied without the old hook.
    ProviderPolicy,
    /// Check the original data, restrictions, types and size limits.
    Unsupported,
    /// Inspect the palette manually, including any non-string GUI tokens.
    /// No substitute palette or default colors have been selected.
    Palette,
    /// The private staging location is invalid, occupied or unavailable.
    Storage,
    /// Validation or comparison failed. Leave the staged tree inactive.
    Check,
}

/// A private, bounded capture. A new inspection discards all choices.
pub struct Plan<'a> {
    roots: Roots<'a>,
    snapshot: capture::Snapshot,
    items: Vec<Item>,
    decisions: Vec<Option<Decision>>,
}

impl<'a> Plan<'a> {
    /// Read the exact inputs to review, without executing any code.
    ///
    /// # Errors
    ///
    /// Requires two matching inventory captures.
    pub fn inspect(roots: Roots<'a>) -> Result<Self, Error> {
        let snapshot = capture::scan(roots).map_err(|_| Error::Inventory)?;
        if snapshot != capture::scan(roots).map_err(|_| Error::Inventory)? {
            return Err(Error::Inventory);
        }
        let items = classify::report(&snapshot).map_err(|_| Error::Inventory)?;
        let decisions = vec![None; items.len()];
        Ok(Self {
            roots,
            snapshot,
            items,
            decisions,
        })
    }

    /// The ordered, redacted rows for this capture.
    #[must_use]
    pub fn items(&self) -> &[Item] {
        &self.items
    }

    /// Set the disposition at a zero-based position in this plan.
    ///
    /// # Errors
    ///
    /// Rejects out-of-range positions and unsafe decisions. A failed
    /// replacement leaves the row undecided.
    pub fn decide(&mut self, index: usize, decision: Decision) -> Result<(), Error> {
        let item = self.items.get(index).ok_or(Error::Unresolved)?;
        self.decisions[index] = None;
        if Some(decision) != disposition(item) {
            return Err(Error::Unresolved);
        }
        self.decisions[index] = Some(decision);
        Ok(())
    }

    /// Write a new private candidate beneath the selected staging parent.
    /// The caller supplies a trusted validator comparing legacy theme text
    /// against the staged terminal and GUI projections. No files are opened
    /// from a path named by configuration. In provider mode permissioned
    /// upstream tools will be denied. This loss must be acknowledged explicitly.
    ///
    /// # Errors
    ///
    /// Refuses missing decisions, changed sources, ambiguous layouts, policy
    /// widening or failed round trips. An interrupted or rejected staging
    /// tree must remain inactive. A successful result confers no authority.
    pub fn stage(self, request: &Request<'_>) -> Result<Report, Error> {
        if !request.accept_provider_denial {
            return Err(Error::ProviderPolicy);
        }
        if self.decisions.iter().any(Option::is_none) {
            return Err(Error::Unresolved);
        }
        self.verify()?;
        let docs = documents::prepare(&self.snapshot)?;
        let result = stage::write(self.roots, &docs, request)?;
        self.verify()?;
        Ok(result)
    }

    fn verify(&self) -> Result<(), Error> {
        if self
            .snapshot
            .has_theme_alias(self.roots)
            .map_err(|_| Error::Inventory)?
        {
            return Err(Error::Unresolved);
        }
        if self.snapshot != capture::scan(self.roots).map_err(|_| Error::Inventory)? {
            return Err(Error::Inventory);
        }
        Ok(())
    }
}

fn disposition(item: &Item) -> Option<Decision> {
    Some(match item.action {
        Action::Validate | Action::ComparePalette | Action::KeepAllowlist => Decision::Convert,
        Action::ReviewPolicy => Decision::ReviewPolicy,
        Action::Preserve
            if matches!(item.kind, Kind::Directory | Kind::PluginState | Kind::Lock) =>
        {
            Decision::LeaveOriginal
        }
        Action::Preserve
        | Action::Rebind
        | Action::ReviewCode
        | Action::RetireGrant
        | Action::UserOnly => Decision::AcceptLoss,
        Action::SelectRoot => Decision::LeaveCustomRoot,
        Action::ReviewAlias
        | Action::CheckGeneration
        | Action::ResolveConflict
        | Action::Repair
        | Action::ReviewThemePath => return None,
    })
}

/// Inputs selected directly by the native host.
pub struct Request<'a> {
    /// Existing absolute private directory outside every selected root.
    /// Choose a dedicated location distinct from the nearest existing
    /// ancestor of every missing input. Alternate mount views are refused.
    pub parent: &'a Path,
    /// One snapshot of any overrides for comparison only.
    pub environment: &'a Environment,
    /// Native provider registry for both projections.
    pub builtin: &'a [&'a str],
    /// Native providers with overridable settings.
    pub overridable: &'a [&'a str],
    /// Explicit acceptance of denied upstream permission requests. A
    /// legacy policy hook cannot be inferred from the presence or absence
    /// of ACP settings, so this acknowledgement is independent of them.
    pub accept_provider_denial: bool,
    /// The same inert native policy resolver used for project preflight.
    /// No credential or live tool access is permitted during comparison.
    pub authority: &'a kage_core::config::composition::project::ProjectFacts<'a>,
    /// Trusted native validator receiving the staged user root, theme
    /// stem, captured legacy text and expected checked revision. No client
    /// or extension callback.
    pub verify_theme: fn(&Path, &str, &str, [u8; 32]) -> bool,
}

/// Redacted projections of the staged documents, without a completion receipt.
#[derive(Debug, Eq, PartialEq)]
pub struct Report {
    /// Differences without transient environment overrides.
    pub baseline: Differences,
    /// Differences under the selected environment.
    pub effective: Differences,
    /// Number of validated user themes.
    pub themes: usize,
}
