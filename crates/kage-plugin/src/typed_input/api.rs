//! Versioned, offline Stav interfaces. All profiles use the Stav config
//! language. A successful editor check is not an approval or a registration.

use std::collections::BTreeSet;
use std::path::Path;

use stav::{Host, ImportRoot, MemoryLoader, RootSpec, Source, Value};

use super::{CommandIds, Input, InputError, Role, check_inputs, settings};
use crate::package::check_name;

const DESCRIPTOR_VERSION: i64 = 1;
const EXTENSION_API: i64 = 1;

pub(super) const DESCRIPTOR: &str = r"## Capabilities are requests, never grants.
type Capability = draft_insert | session_status
struct Root {
    descriptor_version: Int
    id: Str
    version: Str
    api: Int
    capabilities: List<Capability>
}
";

pub(super) const EXTENSION: &str = r"# Handler addresses name module functions directly.
# Their input is unrefined Str or Int, possibly through a plain type alias.
# Kage must check these address and domain rules separately before use.
## Explicit commands may propose a draft insertion.
type CommandEffect = insert(text: Str)
## Automatic handlers may propose quiet status only.
type StatusEffect = badge(text: Str)
struct Command {
    run: FnName<Fn(Str) -> List<CommandEffect>>
}
struct Root {
    commands: Map<Str, Command> = {} block command
    on_finish: Option<FnName<Fn(Int) -> List<StatusEffect>>>
}
";

/// Host-selected schema identity, independent of the Stav interface format.
/// Settings cannot choose their own role. The descriptor names the API for
/// the fixed extension entry, not a runtime or a source path.
#[derive(Clone, Copy)]
pub enum Profile {
    /// Authored settings with checked command references.
    UserV1,
    /// Data-only host-managed settings.
    ManagedV1,
    /// Data-only project settings with restricted native actions.
    ProjectV1,
    /// Data-only package metadata.
    DescriptorV1,
    /// Command and finish event signatures for the fixed init.stav entry.
    ExtensionV1,
}

impl Profile {
    /// Render and read back the compiler interface from the host declarations.
    /// This does not check source boundaries, grants or native policy.
    /// Command and event signatures describe the contract only. Even a
    /// successful compiler check does not prove that addresses are direct
    /// or that handler inputs accept the full domain.
    ///
    /// # Errors
    ///
    /// Returns a source-safe failure if the declarations cannot be exported
    /// and read by the pinned compiler.
    pub fn interface(self) -> Result<String, InputError> {
        let (role, schema, label) = match self {
            Self::UserV1 => (Role::User, settings::USER, "# Kage user/v1\n"),
            Self::ManagedV1 => (Role::Managed, settings::MANAGED, "# Kage managed/v1\n"),
            Self::ProjectV1 => (Role::Project, settings::PROJECT, "# Kage project/v1\n"),
            Self::DescriptorV1 => (Role::Descriptor, DESCRIPTOR, "# Kage descriptor/v1\n"),
            Self::ExtensionV1 => (
                Role::Extension {
                    approved_revision: None,
                },
                EXTENSION,
                "# Kage extension/v1\n",
            ),
        };
        let (compiler, spec) = host(
            role,
            schema,
            MemoryLoader::new(),
            Path::new("input"),
            Path::new("entry.stav"),
        );
        let invalid = || InputError::new("invalid-interface", 0, 0, 0);
        let mut text = compiler.interface(&spec).map_err(|_| invalid())?;
        text.push_str(label);
        Host::from_interface("api.stav", &text, MemoryLoader::new()).map_err(|_| invalid())?;
        Ok(text)
    }

    /// Refuse any drift, including a valid but obsolete compiler interface.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid host declarations or a byte mismatch.
    pub fn check_interface(self, text: &str) -> Result<(), InputError> {
        if self.interface()? == text {
            Ok(())
        } else {
            Err(InputError::new("stale-interface", 0, 0, 0))
        }
    }
}

pub(super) fn host(
    role: Role<'_>,
    schema: &str,
    loader: MemoryLoader,
    root: &Path,
    entry: &Path,
) -> (Host, RootSpec) {
    let mut host = Host::new(loader);
    host.prelude.push(Source::new("schema", schema));
    if matches!(role, Role::User | Role::Project) {
        host.symbols.push(stav::SymbolType {
            name: "CommandId".into(),
            words: false,
            strings: true,
            constructor: "command_id".into(),
            parse: |text| Ok(text.to_owned()),
            values: Vec::new(),
            complete: false,
            values_from: None,
        });
    }
    let mut spec = RootSpec::new("Root", vec![root.join(entry)], vec![ImportRoot::new(root)]);
    if role == Role::Managed {
        spec.editions = stav::Edition::FIRST..=stav::Edition::FIRST;
    }
    spec.unique_attributes = true;
    (host, spec)
}

/// Generate the local-review package sources for static compiler checks.
/// The negative example sends a command effect to an automatic event and
/// must fail checking. Neither package enables itself or installs anything.
#[must_use]
pub fn example(wrong_effect: bool) -> [(&'static str, String); 3] {
    let descriptor = r#"descriptor_version = 1
id = "local-review"
version = "0.1.0"
api = 1
capabilities = [draft_insert, session_status]
"#;
    let entry = r#"import "./modules/review.stav" as review
command summarize { run = review.summarize }
on_finish = review.finished
"#;
    let module = if wrong_effect {
        r#"fn summarize(scope: Str) -> List<CommandEffect> = [insert("Summarize #{scope}")]
fn finished(count: Int) -> List<CommandEffect> = [insert("unexpected")]
"#
    } else {
        r#"fn summarize(scope: Str) -> List<CommandEffect> = [insert("Summarize #{scope}")]
fn finished(count: Int) -> List<StatusEffect> = [badge("Finished #{count} runs")]
"#
    };
    [
        ("plugin.stav", descriptor.to_owned()),
        ("init.stav", entry.to_owned()),
        ("modules/review.stav", module.to_owned()),
    ]
}

/// Requests supported by this API. Legacy package grants do not apply.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Capability {
    /// An explicit command may propose a draft insertion.
    DraftInsert,
    /// A finish event may propose a quiet session badge.
    SessionStatus,
}

/// Checked package metadata only. This is not an approval, a package
/// revision or evidence that the extension entry exists or type checks.
pub struct Descriptor {
    /// Package ID matched to the expected owner and directory name.
    pub owner: String,
    /// Semantic package version.
    pub version: semver::Version,
    /// Requested capabilities. The descriptor cannot grant them.
    pub requests: BTreeSet<Capability>,
}

impl Descriptor {
    /// Read only plugin.stav under an absolute, host-selected directory.
    /// The caller supplies the expected owner independently of the document.
    /// This never opens init.stav or resolves any handlers.
    ///
    /// # Errors
    ///
    /// Refuses unavailable or invalid data, unknown versions, mismatched
    /// owners, reserved package names and duplicate or unsupported requests.
    pub fn read(root: &Path, expected_owner: &str) -> Result<Self, InputError> {
        let input = Input {
            root,
            role: Role::Descriptor,
            schema: DESCRIPTOR,
        };
        let checked = check_inputs(&[input], CommandIds::default())?;
        let invalid = |code| InputError::unlocated(code, 0);
        let [checked] = checked.as_slice() else {
            return Err(invalid("descriptor-shape"));
        };
        Self::decode(root, expected_owner, &checked.value)
    }

    pub(super) fn decode(
        root: &Path,
        expected_owner: &str,
        value: &Value,
    ) -> Result<Self, InputError> {
        let invalid = |code| InputError::unlocated(code, 0);
        if value.get("descriptor_version") != Some(&Value::Int(DESCRIPTOR_VERSION)) {
            return Err(invalid("descriptor-version"));
        }
        if value.get("api") != Some(&Value::Int(EXTENSION_API)) {
            return Err(invalid("extension-api"));
        }
        let (Some(Value::Str(owner)), Some(Value::Str(version)), Some(Value::List(requests))) = (
            value.get("id"),
            value.get("version"),
            value.get("capabilities"),
        ) else {
            return Err(invalid("descriptor-shape"));
        };
        if owner != expected_owner
            || root.file_name() != Some(owner.as_ref())
            || check_name(owner).is_err()
            || owner.eq_ignore_ascii_case("native")
            || owner.eq_ignore_ascii_case("kage")
        {
            return Err(invalid("extension-owner"));
        }
        let version = version.parse().map_err(|_| invalid("package-version"))?;
        let mut capabilities = BTreeSet::new();
        for request in requests {
            let Value::Variant { name, .. } = request else {
                return Err(invalid("extension-capability"));
            };
            let capability = match name.as_str() {
                "draft_insert" => Capability::DraftInsert,
                "session_status" => Capability::SessionStatus,
                _ => return Err(invalid("extension-capability")),
            };
            if !capabilities.insert(capability) {
                return Err(invalid("duplicate-capability"));
            }
        }
        Ok(Self {
            owner: owner.clone(),
            version,
            requests: capabilities,
        })
    }
}

#[cfg(test)]
mod tests;
