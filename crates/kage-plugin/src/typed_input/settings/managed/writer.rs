//! Publish reviewed managed settings without editing authored settings or activating them.

mod disk;
mod persistence;

use std::collections::BTreeMap;
use std::path::Path;

use self::disk::{Directory, PrivateFile};
use super::super::{Documents, Environment, PROJECT, Settings};
use super::{Change, CommandIds, Edit, Error, Origin, Patch, Roots};
use crate::typed_input::snapshot::managed_revision;

/// Host-selected sources and validators for one user-level write workflow.
/// The project, if selected, may supply only the ordinary safe settings.
pub struct Writer<'a> {
    /// An existing user-owned configuration directory.
    pub root: &'a Path,
    /// Project workdir only when the native host selected its settings.
    pub project: Option<&'a Path>,
    /// The same environment snapshot for reading and validating a write.
    pub environment: &'a Environment,
    /// The host's checked command IDs.
    pub commands: CommandIds<'a>,
    /// Native provider IDs.
    pub builtin: &'a [&'a str],
    /// Native provider IDs that support user overrides.
    pub overridable: &'a [&'a str],
}

/// A capture against which the host can authorize exact managed operations.
/// Pins the original user directory until the inspection is dropped, so
/// deletion and inode reuse cannot redirect a later save.
pub struct Inspection<'a> {
    writer: &'a Writer<'a>,
    directory: Directory,
    position: Position,
    patch: Patch,
}

/// A source-safe refusal. The diagnostics do not contain paths or values.
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    /// At least one operation was not authorized by the native caller.
    #[error("Authorize each managed setting path explicitly before saving.")]
    Scope,
    /// A source or the managed root no longer matches the inspected revision.
    #[error("Settings or their directory changed. Refresh them before saving.")]
    Changed,
    /// The directory or a managed file is not private, owned and unambiguous.
    #[error("Use a user-owned settings directory and private regular managed files without links.")]
    Private,
    /// A filesystem operation failed before replacement.
    #[error("Could not write the private managed settings. Check permissions and available space.")]
    Storage,
    /// The kernel or filesystem cannot safely create a new managed entry.
    #[error(
        "This filesystem cannot publish a new managed file without overwriting an existing name."
    )]
    Unsupported,
    /// Checking, composing or encoding failed.
    #[error(transparent)]
    Settings(#[from] Error),
}

#[derive(Eq, PartialEq)]
struct Position {
    current: Option<PrivateFile>,
    revisions: BTreeMap<Origin, [u8; 32]>,
}

impl Writer<'_> {
    /// Capture user-level edit intent and the selected source revisions. No file
    /// is written or created during inspection.
    ///
    /// # Errors
    ///
    /// Refuses inaccessible, unsupported, changed or nonprivate inputs.
    pub fn inspect(&self) -> Result<Inspection<'_>, WriteError> {
        let dir = Directory::open(self.root)?;
        let (position, data) = self.capture(&dir, None)?;
        Ok(Inspection {
            writer: self,
            directory: dir,
            position,
            patch: Patch::from_documents(data)?,
        })
    }

    fn capture(
        &self,
        dir: &Directory,
        candidate: Option<&Path>,
    ) -> Result<(Position, Documents), WriteError> {
        let current = dir.current()?;
        let roots = Roots {
            user: dir.authored()?.then_some(self.root),
            managed: (candidate.is_some() || current.is_some()).then_some(self.root),
            project: self.project,
        };
        let documents = roots.capture_entry(self.commands, PROJECT, None, None, candidate)?;
        dir.verify(self.root)?;
        if dir.current()? != current || dir.authored()? != roots.user.is_some() {
            return Err(WriteError::Changed);
        }
        let position = Position {
            current,
            revisions: documents.revisions.clone(),
        };
        Ok((position, documents))
    }
}

impl Inspection<'_> {
    /// Obtain revision-bound preservation references without seeing stored values.
    #[must_use]
    pub fn patch(&self) -> &Patch {
        &self.patch
    }

    /// Serialize writers and publish one validated, private managed document.
    /// The caller identifies each authorized path explicitly; no ancestor or
    /// sibling implied by a matching string or prefix is authorized. Returned
    /// origins show what won. No action is carried out with the settings.
    ///
    /// # Errors
    ///
    /// Refuses unauthorized or stale edits, invalid settings, and unusable
    /// sources or directories. On ordinary errors before replacement the
    /// managed file is unchanged. An external editor that ignores the lock
    /// can still change files after the final verification. A crash before
    /// replacement may leave an inert, private temporary sibling.
    pub fn publish(
        &self,
        authorized: &[&[&str]],
        edits: &[Edit<'_>],
    ) -> Result<Settings, WriteError> {
        self.publish_at_barrier(authorized, edits, |_| {})
    }

    fn publish_at_barrier(
        &self,
        authorized: &[&[&str]],
        edits: &[Edit<'_>],
        mut barrier: impl FnMut(Boundary),
    ) -> Result<Settings, WriteError> {
        if edits.iter().any(|edit| !authorized.contains(&edit.path)) {
            return Err(WriteError::Scope);
        }
        let writer = self.writer;
        let dir = &self.directory;
        dir.verify(writer.root)?;
        let lock = dir.lock()?;
        let (before, data) = writer.capture(dir, None)?;
        if before != self.position {
            return Err(WriteError::Changed);
        }
        let text = self.patch.encode(self.patch.revision(), edits)?;
        let previous = data.compose_ready()?.layers.managed;
        let mut expected = before.revisions.clone();
        if before.current.is_some()
            || edits
                .iter()
                .any(|edit| !matches!(edit.change, Change::Keep(_)))
        {
            expected.insert(Origin::Managed, managed_revision(dir.identity()?, &text));
        }
        let changed = before.revisions != expected;
        let temp = changed
            .then(|| dir.stage(&text, before.current))
            .transpose()?;
        if temp.is_some() {
            barrier(Boundary::Staged);
        }
        let candidate = temp.as_ref().map(disk::Pending::name);
        let (check, proposed) = writer.capture(dir, candidate)?;
        if check.current != before.current || check.revisions != expected {
            return Err(WriteError::Changed);
        }
        let mut proposed = proposed.compose_ready()?;
        proposed.layers.filtered_project = std::mem::take(&mut proposed.project);
        let (resolved, revealed) = proposed
            .layers
            .resolve_managed_update(
                &previous,
                writer.environment,
                writer.builtin,
                writer.overridable,
            )
            .map_err(Error::from)?;
        if let Some(revealed) = revealed
            && revealed.config.keybindings.leader != resolved.config.keybindings.leader
        {
            proposed.bindings(&revealed.config.keybindings.leader)?;
        }
        let result = proposed.finish(resolved)?;
        barrier(Boundary::Ready);
        let (now, _) = writer.capture(dir, None)?;
        if now != before {
            return Err(WriteError::Changed);
        }
        dir.verify_lock(&lock)?;
        if let Some(temp) = temp {
            temp.replace(before.current, &text, || {})?;
            barrier(Boundary::Published);
        }
        Ok(result)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Boundary {
    Staged,
    Ready,
    Published,
}

#[cfg(test)]
mod tests;
