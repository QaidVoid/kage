//! Check host-selected typed documents without activating them or looking up packages.

pub mod api;
pub mod data_document;

/// Native palette declarations shared by the theme reader and configuration conversion.
pub const THEME_SCHEMA: &str = include_str!("typed_input/theme.stav");

/// Composition documents: the layered, data-only component selection.
pub mod composition;

pub use snapshot::extension;

mod syntax;

mod snapshot;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(any(test, not(target_os = "linux")))]
#[cfg_attr(
    target_os = "linux",
    expect(dead_code, reason = "only its tests run on Linux")
)]
mod portable;

#[cfg(test)]
mod tests;

use std::fmt;
use std::path::Path;

use stav::Value;

/// The role of a host-selected document.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role<'a> {
    /// Authored configuration, with imports confined to its own modules directory.
    User,
    /// Data-only settings under the selected project root.
    Project,
    /// A data-only composition document: the authored user layer, or
    /// the restricted project layer.
    Composition {
        /// Whether the document is the project layer.
        project: bool,
    },
    /// A single data-only theme name, without a path or the `.theme.stav` suffix.
    Theme(&'a str),
    /// The data-only package metadata under the selected package root. Both the
    /// Stav manifest and the Kage descriptor are captured and required.
    Descriptor,
    /// The selected package entry, admitted only for the approved snapshot revision.
    Extension {
        /// The native host's prior consent for this exact package snapshot.
        approved_revision: Option<[u8; 32]>,
    },
}

impl Role<'_> {
    fn imports(self) -> bool {
        matches!(self, Self::User | Self::Extension { .. })
    }

    fn extension(self) -> bool {
        matches!(self, Self::Extension { .. })
    }

    fn package(self) -> bool {
        matches!(self, Self::Descriptor | Self::Extension { .. })
    }
}

impl Role<'_> {
    /// The role a composition document takes. Its schema differs by
    /// layer, so callers name the layer they select.
    #[must_use]
    pub fn composition(project: bool) -> Self {
        Self::Composition { project }
    }
}

/// A document selected by the native host, never by a source file.
pub struct Input<'a> {
    /// The host-selected absolute directory. Links are not followed when opening it.
    pub root: &'a Path,
    /// Chooses the fixed entry path and source restrictions.
    pub role: Role<'a>,
    /// Native, trusted declarations for the role, defining a struct named `Root`.
    ///
    /// Config bindings use `CommandId` for their command field. Only an extension
    /// schema may use `FnName` fields. The schema must not supply functions.
    pub schema: &'static str,
}

/// Command authority provided by the native host. A project never inherits the
/// authored configuration's extension command IDs.
#[derive(Clone, Copy, Default)]
pub struct CommandIds<'a> {
    /// Checked action IDs available to authored settings.
    pub user: &'a [&'a str],
    /// Safe compiled-in action IDs available to data-only project settings.
    pub project: &'a [&'a str],
}

/// One evaluated document and the revision of the exact inputs used by its checker.
pub struct CheckedInput {
    /// Typed output. It can contain private user settings and must not be logged.
    pub value: Value,
    /// Snapshot identity. A matching revision is not an authorization grant.
    pub revision: [u8; 32],
}

/// A bounded failure report. For settings and themes it carries no source
/// text and no path. For packages it names the file, the line and the
/// problem, because their author has to find it.
#[derive(Debug, Eq, PartialEq)]
pub struct InputError {
    code: &'static str,
    input: usize,
    hint: Option<&'static str>,
    locations: Vec<(&'static str, usize, usize)>,
    detail: Option<String>,
}

impl InputError {
    /// The bounded headline diagnostic code, without input content.
    #[must_use]
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// Whether a source could not be captured as readable UTF-8.
    ///
    /// This includes unavailable host support and missing, changed or
    /// unusable paths. Invalid input names, size limits and document
    /// validation errors are not availability failures.
    #[must_use]
    pub fn is_source_unavailable(&self) -> bool {
        matches!(
            self.code,
            "invalid-root"
                | "not-regular"
                | "root-open"
                | "root-stat"
                | "source-alias"
                | "source-changed"
                | "project-root-changed"
                | "source-missing"
                | "source-open"
                | "source-outside-root"
                | "source-read"
                | "source-stat"
                | "source-utf8"
                | "unsupported-open"
                | "unsupported-platform"
                | "unsupported-procfs"
        )
    }

    fn new(code: &'static str, input: usize, file: usize, offset: usize) -> Self {
        Self {
            code,
            input,
            hint: None,
            locations: vec![(code, file, offset)],
            detail: None,
        }
    }

    fn unlocated(code: &'static str, input: usize) -> Self {
        Self {
            code,
            input,
            hint: None,
            locations: Vec::new(),
            detail: None,
        }
    }

    fn from_stav(
        input: usize,
        code: &'static str,
        diagnostics: &stav::Diagnostics,
        file_number: impl Fn(&str) -> usize,
    ) -> Self {
        Self {
            code,
            input,
            hint: None,
            locations: diagnostics
                .iter()
                .filter(|item| item.diagnostic.severity == stav::Severity::Error)
                .chain(
                    diagnostics
                        .iter()
                        .filter(|item| item.diagnostic.severity == stav::Severity::Warning),
                )
                .take(4)
                .map(|entry| {
                    (
                        entry.diagnostic.code,
                        entry
                            .file
                            .and_then(|id| diagnostics.files().find(|(file, _)| *file == id))
                            .map_or(0, |(_, name)| file_number(name)),
                        entry.diagnostic.span.start,
                    )
                })
                .collect(),
            detail: None,
        }
    }

    /// Point at `offset` of a package file.
    fn at_source(mut self, path: &Path, text: &str, offset: usize, problem: &str) -> Self {
        let before = text.get(..offset).unwrap_or(text);
        let line = before.matches('\n').count() + 1;
        let column = before.chars().rev().take_while(|c| *c != '\n').count() + 1;
        self.detail = Some(format!("{}:{line}:{column}: {problem}", path.display()));
        self
    }
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(detail) = &self.detail {
            f.write_str(detail)?;
        } else {
            write!(f, "{} input {}", self.code, self.input)?;
            for &(code, file, offset) in &self.locations {
                write!(f, " {code}:{file}:{offset}")?;
            }
        }
        if let Some(hint) = self.hint.or_else(|| explain(self.code)) {
            write!(f, ". {hint}")?;
        }
        Ok(())
    }
}

impl std::error::Error for InputError {}

/// What a package author can do about `code`, for the codes that carry
/// no hint of their own.
fn explain(code: &str) -> Option<&'static str> {
    Some(match code {
        "entry-function" => {
            "init.stav declares no functions. Put them in a file under modules/ and import it."
        }
        "extension-entry" => {
            "init.stav holds imports, on_finish and the blocks command, completion, hook, transform, guard, projection, timer and tool."
        }
        "descriptor-version" => "Set descriptor_version = 1 in kage.plugin.stav.",
        "extension-api" => "This kage does not know the api number kage.plugin.stav names.",
        "package-version" => "The version in stav.pkg.stav has the form 1.2.3.",
        "extension-owner" => {
            "The package, its directory and the name in stav.pkg.stav share one name, which is not kage, native or builtin."
        }
        "duplicate-capability" => "kage.plugin.stav asks for a capability twice.",
        "undeclared-handler" => {
            "A block in init.stav needs a capability that kage.plugin.stav does not ask for."
        }
        "handler-signature" => {
            "A function named in init.stav does not take or return what its block calls for."
        }
        "reserved-command" => {
            "A command is named like one of kage, or not in letters, digits, - and _."
        }
        "reserved-timer" => "A timer is not named in letters, digits, - and _.",
        "reserved-projection" => "A projection is not named in letters, digits, - and _.",
        "declaration-command" => {
            "kage.plugin.stav describes a command that has no block in init.stav."
        }
        "declaration-list" => "A list in kage.plugin.stav holds something other than text.",
        "declaration-binding" => "A key binding needs its keys in lhs.",
        "declaration-mode" => "A key binding names an unknown mode.",
        "declaration-client" => "A key binding names an unknown client.",
        "declaration-rhs" => "A key binding sets exactly one of command, action, nop and remove.",
        "declaration-hook" => {
            "Each hook needs an event in kage.plugin.stav, and a block of the matching kind with one function in init.stav."
        }
        "declaration-event" => "An event name is not in letters, digits, - and _.",
        "declaration-resources" => {
            "skills, templates, agents and themes list directories inside the package."
        }
        "declaration-resources-capability" => {
            "Skills, templates and agents are text for the model, so ask for the context capability."
        }
        "declaration-projection" => {
            "Each projection needs a declaration in kage.plugin.stav and a block in init.stav."
        }
        "descriptor-setting-kind" => "A setting is of kind bool, int, float, string or choice.",
        "descriptor-setting-choice" => "A setting of kind choice lists its values as text.",
        _ => return None,
    })
}

/// Capture and check a batch in isolation, in input order.
///
/// The host supplies the accepted command IDs for each settings role. Source files have no host
/// functions, package resolver, standard modules or access to the filesystem
/// through the checker. No returned value is activated. Source revisions are
/// rechecked after evaluation; this is not an atomic transaction with editors.
/// One isolated batch can check at most five roots, of which at most four can
/// be extension entries. This does not limit the number of installed packages.
///
/// # Errors
///
/// Rejects inaccessible or changed sources, sources
/// outside their role or resource limits, and invalid typed values. Errors
/// report a safe code, input ordinal, and when available a file number and byte
/// offset. Input source text and path names are never formatted.
pub fn check_inputs(
    inputs: &[Input<'_>],
    command_ids: CommandIds<'_>,
) -> Result<Vec<CheckedInput>, InputError> {
    check_inputs_in_project(inputs, command_ids, None)
}

/// The text of a theme file with the fields of `theme`, which are those
/// of the theme schema.
///
/// # Errors
///
/// Names the field that the schema does not have or that has the wrong
/// type.
pub fn render_theme(theme: &serde_json::Value) -> Result<String, String> {
    kage_core::data::render(THEME_SCHEMA, theme)
}

/// Check the theme `name` in the file at `path`, which may be a link.
///
/// # Errors
///
/// Returns a bounded code for an unreadable, oversized or invalid file.
pub fn check_theme(path: &Path, name: &str) -> Result<CheckedInput, InputError> {
    let error = |code| InputError::new(code, 0, 0, 0);
    let regular = path
        .metadata()
        .map_err(|_| error("source-missing"))?
        .is_file();
    if !regular {
        return Err(error("not-regular"));
    }
    let file = std::fs::File::open(path).map_err(|_| error("source-open"))?;
    let body = snapshot::read_bounded(file, syntax::FILE_BYTES).map_err(error)?;
    let text = String::from_utf8(body).map_err(|_| error("source-utf8"))?;
    let input = Input {
        root: path,
        role: Role::Theme(name),
        schema: THEME_SCHEMA,
    };
    snapshot::check_theme(&input, text)
}

fn check_inputs_in_project(
    inputs: &[Input<'_>],
    command_ids: CommandIds<'_>,
    project_root: Option<(u64, u64)>,
) -> Result<Vec<CheckedInput>, InputError> {
    if inputs.is_empty() {
        return Ok(Vec::new());
    }
    snapshot::check(inputs, command_ids, project_root)
}
