//! Host-selected admission of safe project settings before any capture.

use kage_core::config::composition::Environment;

use super::{CommandIds, Error, Roots, Settings};

/// Whether the host includes a project settings source in its checked batch.
/// This does not confer trust, admit protected parts or install a binding.
#[derive(Clone, Copy)]
pub enum ProjectSourceSelection {
    /// Use the ordinary project schema and all of its checks.
    EvaluateSafeData,
    /// Do not open the project settings source.
    Exclude,
}

impl Roots<'_> {
    /// Resolve the selected settings in one batch. Deliberate exclusion of
    /// a supplied project is reported without opening it. A missing project
    /// selection needs no explanation. User and managed sources are unchanged.
    ///
    /// # Errors
    ///
    /// Returns the same source-safe errors as [`Self::resolve`]. A failed
    /// selected document never becomes an omitted source.
    pub fn resolve_selected_project(
        &self,
        selection: ProjectSourceSelection,
        environment: &Environment,
        commands: CommandIds<'_>,
        builtin: &[&str],
        overridable: &[&str],
    ) -> Result<(Settings, Option<&'static str>), Error> {
        let (roots, notice) = self.selected_project(selection);
        let settings = roots.resolve(environment, commands, builtin, overridable)?;
        Ok((settings, notice))
    }

    /// Choose whether to include the project before permitting any session
    /// grouping report. Exclusion produces only the source-selection reason.
    ///
    /// # Errors
    ///
    /// Returns a source-safe error for any failed selected document. It
    /// never treats an invalid selected project as an excluded source.
    pub fn resolve_selected_project_with_report(
        &self,
        selection: ProjectSourceSelection,
        environment: &Environment,
        commands: CommandIds<'_>,
        builtin: &[&str],
        overridable: &[&str],
    ) -> Result<(Settings, Option<&'static str>), Error> {
        let (roots, notice) = self.selected_project(selection);
        if notice.is_some() {
            return roots
                .resolve(environment, commands, builtin, overridable)
                .map(|settings| (settings, notice));
        }
        roots.resolve_with_report(environment, commands, builtin, overridable)
    }

    pub(super) fn selected_project(
        &self,
        selection: ProjectSourceSelection,
    ) -> (Self, Option<&'static str>) {
        let (project, notice) = match selection {
            ProjectSourceSelection::EvaluateSafeData => (self.project, None),
            ProjectSourceSelection::Exclude => (
                None,
                self.project.is_some().then_some(
                    "Project settings were not selected. Include this project to read its safe settings.",
                ),
            ),
        };
        (
            Self {
                user: self.user,
                managed: self.managed,
                project,
            },
            notice,
        )
    }
}
