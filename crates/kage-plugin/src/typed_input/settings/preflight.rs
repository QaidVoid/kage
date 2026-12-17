//! Capture the project and all selected settings anew for each trust decision.
//! A review does not apply settings, load files into a session or start tools.

use kage_core::config::composition::project::{Approval, Decision, ProjectFacts, Report};
#[cfg(target_os = "linux")]
use sha2::{Digest, Sha256};

use super::{CommandIds, Environment, Error, Roots, Settings};

#[cfg(target_os = "linux")]
mod inventory;

/// Whether the host selected the project's data sources. This is not trust.
#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub enum Source {
    /// Do not open any project source, even for discovery.
    #[default]
    Excluded,
    /// Check data only. Prohibited keys are not eligible for consent.
    Selected,
}

/// Native inputs for one review. Stored and fresh approval are distinct.
#[derive(Default)]
pub struct Request<'a> {
    /// Project selection policy.
    pub source: Source,
    /// Candidate command catalogs. The project list is further restricted.
    pub commands: CommandIds<'a>,
    /// Registered provider IDs.
    pub builtin: &'a [&'a str],
    /// Provider IDs with user-overridable settings.
    pub overridable: &'a [&'a str],
    /// Existing in-memory record for this project, if any.
    pub stored: Option<&'a Approval>,
    /// The host's answer to a previous review, or an inspection.
    pub decision: Decision<'a>,
}

impl Roots<'_> {
    /// Capture process overrides and one batch of selected settings. For a
    /// selected project, supply its workdir even when no config exists.
    /// A missing config does not exclude instructions, agents or skills.
    /// Accepting a challenge always repeats capture, never trusting a cached
    /// result. Inventory is hashed once before and once after document
    /// checking to detect edits across the batch, even without a project
    /// config. This is a preflight, not a transaction with other writers.
    ///
    /// # Errors
    ///
    /// Rejects changed challenges, unsupported platforms, incomplete captures
    /// and invalid settings. Never substitute defaults on a review error.
    pub fn review(
        &self,
        request: &Request<'_>,
        authority: &ProjectFacts<'_>,
    ) -> Result<(Settings, Report), Error> {
        self.review_in_environment(request, &Environment::capture()?, authority)
    }

    /// Review in an already captured or explicitly supplied environment.
    /// Selected inputs require a complete native authority projection.
    ///
    /// # Errors
    ///
    /// Refuses unavailable authority and invalid, incomplete or changed inputs.
    pub fn review_in_environment(
        &self,
        request: &Request<'_>,
        env: &Environment,
        authority: &ProjectFacts<'_>,
    ) -> Result<(Settings, Report), Error> {
        if request.source == Source::Excluded {
            if matches!(request.decision, Decision::Accept(_)) {
                return Err(Error::Composition(
                    kage_core::config::composition::Error::Stale,
                ));
            }
            let (roots, excluded_source) =
                self.selected_project(super::ProjectSourceSelection::Exclude);
            let settings =
                roots.resolve(env, request.commands, request.builtin, request.overridable)?;
            return Ok((
                settings,
                Report {
                    excluded_source,
                    ..Report::default()
                },
            ));
        }
        self.selected(request, env, authority)
    }

    #[cfg(not(target_os = "linux"))]
    fn selected(
        &self,
        _: &Request<'_>,
        _: &Environment,
        _: &ProjectFacts<'_>,
    ) -> Result<(Settings, Report), Error> {
        Err(Error::Inventory)
    }

    #[cfg(target_os = "linux")]
    fn selected(
        &self,
        request: &Request<'_>,
        env: &Environment,
        authority: &ProjectFacts<'_>,
    ) -> Result<(Settings, Report), Error> {
        use kage_core::config::composition::project::Review;

        let workdir = self.project.ok_or(Error::Inventory)?;
        let inventory = inventory::capture(workdir)?;
        let selected = Roots {
            project: inventory.config.then_some(workdir),
            ..*self
        };
        let mut documents =
            selected.check(request.commands, super::USER, Some(inventory.root), None)?;
        let mut hash = Sha256::new();
        for (root, origin) in [
            (self.user, super::Origin::User),
            (self.managed, super::Origin::Managed),
            (self.project, super::Origin::Project),
        ] {
            let path = root.map_or(&[][..], |p| p.as_os_str().as_encoded_bytes());
            hash.update((path.len() as u64).to_le_bytes());
            hash.update(path);
            let revision = documents.revisions.get(&origin);
            hash.update([u8::from(revision.is_some())]);
            if let Some(revision) = revision {
                hash.update(revision);
            }
        }
        hash.update(inventory.root.0.to_le_bytes());
        hash.update(inventory.root.1.to_le_bytes());
        hash.update(
            serde_json::to_vec(&(request.commands.user, request.commands.project))
                .map_err(|_| Error::Shape)?,
        );
        let review = Review {
            workdir,
            revision: hash.finalize().into(),
            project: std::mem::take(&mut documents.project),
            files: inventory.files.clone(),
            stored: request.stored,
            decision: request.decision,
        };
        let (resolved, report) = review.resolve(
            &documents.layers,
            env,
            request.builtin,
            request.overridable,
            authority,
        )?;
        if inventory != inventory::capture(workdir)? {
            return Err(Error::Inventory);
        }
        Ok((documents.finish(resolved)?, report))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
