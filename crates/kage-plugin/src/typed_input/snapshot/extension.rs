//! Check one inactive package. No registry or event source sees the
//! result. Addresses are meaningful only in this exact revision.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use stav::ast::{Attr, Expr, FnDecl, Item, Key, Stmt, Type, TypeDecl};
use stav::{Checked, NodeKind, Param, Program, Signature, SourceSpan, Span, SyntaxNode, Value};

use super::api::{Capability, Descriptor};
use super::{
    Budget, CommandIds, Input, InputError, PACKAGE_DECODED_BYTES, Role, Snapshot, api, limits,
};
use crate::package::check_name;

mod preview;

pub use preview::{Prepared, Proposal, dispatch};
pub use stav::CancelToken;

fn signature(kind: Capability) -> Signature {
    let parameter = match kind {
        Capability::DraftInsert => Param::of::<String>(),
        Capability::SessionStatus => Param::of::<i64>(),
    };
    Signature::new().param(parameter)
}

/// Inspect a complete local package without evaluating the extension entry.
///
/// The returned digest binds its directory, descriptor, entry and transitive
/// imports. It identifies the bytes offered for review and conveys no grant.
///
/// # Errors
///
/// Returns a bounded diagnostic for invalid sources, metadata, or owner.
pub fn inspect(root: &Path, owner: &str) -> Result<(Descriptor, [u8; 32]), InputError> {
    let input = Input {
        root,
        role: Role::Extension {
            approved_revision: None,
        },
        schema: api::EXTENSION,
    };
    let snapshot = Snapshot::capture(&input, 0, &mut Budget::default(), None)?;
    let mut remaining = PACKAGE_DECODED_BYTES;
    let descriptor = metadata(&snapshot, owner, &mut remaining)?;
    snapshot.verify()?;
    Ok((descriptor, snapshot.revision()))
}

/// Host-provided facts for the V1 contract check. This is not a grant or
/// a record to persist. No package input can supply these facts.
pub struct ConsentV1<'a> {
    /// Absolute package directory selected by the native host.
    pub root: &'a Path,
    /// Expected owner. Must match both the directory and the descriptor.
    pub owner: &'a str,
    /// Approved snapshot revision binding directory, descriptor, entry and imports.
    pub revision: [u8; 32],
    /// Exact set of approved requests.
    pub grants: &'a [Capability],
}

/// Inert, package-scoped registration data. No callable or authority is
/// retained. A mutable copy of this data cannot authorize anything.
pub struct Registration {
    /// Package ID. A command ID is this owner, a dot and a local name.
    pub owner: String,
    /// Semantic package version.
    pub version: semver::Version,
    /// Exact immutable source identity.
    pub revision: [u8; 32],
    /// Unique declared capabilities, verified against native grants.
    pub capabilities: BTreeSet<Capability>,
    /// Local command names to checked module addresses.
    pub commands: BTreeMap<String, String>,
    /// Optional automatic finish handler, never a command.
    pub on_finish: Option<String>,
}

/// Validate both documents from the same captured bytes. Native command
/// names and qualified IDs in the reserved list cannot be claimed. No
/// function handle, effect or partial registration escapes this check.
///
/// # Errors
///
/// Refuses missing or changed sources, incorrect metadata or grants, invalid
/// names and all compiler, preparation and lookup failures.
pub fn check(consent: &ConsentV1<'_>, reserved: &[&str]) -> Result<Registration, InputError> {
    prepare(consent, reserved).map(|(registration, _)| registration)
}

fn invalid(code: &'static str) -> InputError {
    InputError::unlocated(code, 0)
}

fn prepare(
    consent: &ConsentV1<'_>,
    reserved: &[&str],
) -> Result<(Registration, Program), InputError> {
    let input = Input {
        root: consent.root,
        role: Role::Extension {
            approved_revision: Some(consent.revision),
        },
        schema: api::EXTENSION,
    };
    let snapshot = Snapshot::capture(&input, 0, &mut Budget::default(), None)?;
    let revision = snapshot.approved_revision()?;
    let mut remaining = PACKAGE_DECODED_BYTES;
    let descriptor = metadata(&snapshot, consent.owner, &mut remaining)?;
    let capabilities = descriptor.requests;
    if capabilities.len() != consent.grants.len()
        || !capabilities.iter().all(|cap| consent.grants.contains(cap))
    {
        return Err(invalid("extension-grants"));
    }
    let entry = snapshot
        .files
        .get(&snapshot.entry)
        .ok_or_else(|| invalid("extension-entry"))?;
    let handlers = entry_handlers(&entry.text, entry.file)?;
    let (value, checked) = snapshot.document(
        &input,
        &snapshot.entry,
        CommandIds::default(),
        &mut remaining,
        None,
    )?;
    check_handler_domains(&checked, entry.file, &handlers)?;
    let program = checked
        .prepare(&limits())
        .map_err(|_| invalid("extension-prepare"))?;
    let mut registration = Registration {
        owner: consent.owner.to_owned(),
        version: descriptor.version,
        revision,
        capabilities,
        commands: BTreeMap::new(),
        on_finish: None,
    };
    registration.handlers(&value, &program, reserved)?;
    snapshot.verify()?;
    Ok((registration, program))
}

fn metadata(
    snapshot: &Snapshot<'_>,
    owner: &str,
    remaining: &mut usize,
) -> Result<Descriptor, InputError> {
    let (descriptor, _) = snapshot
        .document(
            &Input {
                root: snapshot.input.root,
                role: Role::Descriptor,
                schema: api::DESCRIPTOR,
            },
            Path::new("plugin.stav"),
            CommandIds::default(),
            remaining,
            None,
        )
        .map_err(|mut error| {
            if error.code == "eval" && error.locations.iter().any(|location| location.0 == "E0801")
            {
                error.hint = Some(
                    "Static checking passed, but descriptor evaluation found a missing field. \
                 Set descriptor_version, id, version, api and capabilities explicitly.",
                );
            }
            error
        })?;
    Descriptor::decode(snapshot.input.root, owner, &descriptor)
}

/// Keep registrations literal. Computed maps, loops and merge strengths
/// could otherwise hide duplicate names before the host sees the result.
fn entry_handlers(text: &str, file: usize) -> Result<Vec<(Span, Capability)>, InputError> {
    fn direct(attr: Attr<'_>, key: &str) -> Option<Span> {
        let Expr::Field(field) = attr.value()? else {
            return None;
        };
        (attr.path()?.syntax().text() == key && matches!(field.base(), Some(Expr::Name(_))))
            .then(|| field.syntax().span())
    }

    let mut handlers = Vec::new();
    for item in stav::parse(text).file().items() {
        let invalid = || InputError::new("extension-entry", 0, file, item.syntax().span().start);
        let handler = match item {
            Item::Import(_) => continue,
            Item::Stmt(Stmt::Attr(attr)) => (direct(attr, "on_finish"), Capability::SessionStatus),
            Item::Stmt(Stmt::Block(block))
                if block.kind().is_some_and(|name| name.text() == "command")
                    && matches!(block.label(), Some(Key::Name(_))) =>
            {
                let mut fields = block.body().ok_or_else(invalid)?.statements();
                let Some(Stmt::Attr(attr)) = fields.next() else {
                    return Err(invalid());
                };
                if fields.next().is_some() {
                    return Err(invalid());
                }
                (direct(attr, "run"), Capability::DraftInsert)
            }
            _ => return Err(invalid()),
        };
        handlers.push((handler.0.ok_or_else(invalid)?, handler.1));
    }
    Ok(handlers)
}

fn definition(checked: &Checked, node: SyntaxNode<'_>) -> Option<SourceSpan> {
    checked.describe(node)?.definition
}

/// Check the exact function the compiler resolved, not a spelling match or
/// a trial invocation. Stav checks the nominal signature without refinements
/// but enforces input refinements at call time.
fn check_handler_domains(
    checked: &Checked,
    file: usize,
    handlers: &[(Span, Capability)],
) -> Result<(), InputError> {
    if handlers.is_empty() {
        return Ok(());
    }
    let root = checked
        .files()
        .find(|(_, name)| *name == "input/init.stav")
        .and_then(|(id, _)| checked.syntax(id))
        .ok_or_else(|| invalid("extension-entry"))?;
    for &(span, capability) in handlers {
        let decl = root.cover(span.start).and_then(|node| {
            let field = node
                .ancestors()
                .find(|n| n.kind() == NodeKind::FieldExpr && n.span() == span)?;
            let target = definition(checked, field)?;
            checked
                .syntax(target.file)?
                .cover(target.span.start)?
                .ancestors()
                .find_map(FnDecl::cast)
        });
        let Some(function) = decl else {
            let mut error = InputError::new("handler-direct", 0, file, span.start);
            error.hint = Some("Name a module function directly, not a value holding its address.");
            return Err(error);
        };
        let Some(ty) = function
            .params()
            .and_then(|list| list.params().next()?.ty())
        else {
            return Err(invalid("handler-signature"));
        };
        let expected = match capability {
            Capability::DraftInsert => "Str",
            Capability::SessionStatus => "Int",
        };
        if !full_domain(checked, ty, expected) {
            let mut error = InputError::new("handler-input-domain", 0, file, span.start);
            error.hint = Some(
                "Use an unrefined Str command input or Int finish input, directly or through a plain type alias.",
            );
            return Err(error);
        }
    }
    Ok(())
}

/// Resolve only the simple aliases allowed at this boundary. Nominal
/// checking, name resolution and type validity still belong to Stav.
fn full_domain<'a>(checked: &'a Checked, mut ty: Type<'a>, primitive: &str) -> bool {
    let mut seen = BTreeSet::new();
    loop {
        let Type::Named(named) = ty else {
            return false;
        };
        let Some(path) = named.path().filter(|_| named.args().next().is_none()) else {
            return false;
        };
        if path.syntax().text() == primitive {
            return true;
        }
        let Some(alias) = definition(checked, path.syntax()) else {
            return false;
        };
        if !seen.insert((alias.file, alias.span)) {
            return false;
        }
        let resolved = checked
            .syntax(alias.file)
            .and_then(|root| root.cover(alias.span.start))
            .and_then(|node| node.ancestors().find_map(TypeDecl::cast))
            .filter(|decl| decl.type_params().is_none())
            .and_then(TypeDecl::aliased);
        let Some(resolved) = resolved else {
            return false;
        };
        ty = resolved;
    }
}

impl Registration {
    fn handlers(
        &mut self,
        value: &Value,
        program: &Program,
        reserved: &[&str],
    ) -> Result<(), InputError> {
        let Some(Value::Map(commands)) = value.get("commands") else {
            return Err(invalid("extension-commands"));
        };
        for (name, command) in commands {
            let qualified = format!("{}.{name}", self.owner);
            if check_name(name).is_err()
                || reserved
                    .iter()
                    .any(|id| id.eq_ignore_ascii_case(name) || id.eq_ignore_ascii_case(&qualified))
            {
                return Err(invalid("reserved-command"));
            }
            let address = self.handler(program, command.get("run"), Capability::DraftInsert)?;
            if self.commands.insert(name.clone(), address).is_some() {
                return Err(invalid("duplicate-command"));
            }
        }
        if let Some(event) = value.get("on_finish")
            && !matches!(event, Value::None)
        {
            self.on_finish = Some(self.handler(program, Some(event), Capability::SessionStatus)?);
        }
        Ok(())
    }

    /// The prelude's nominal `FnName` checks the exact return type. Stav
    /// cannot name a program-defined type in a host signature. Recheck the
    /// address and input against the prepared program, not a second load.
    fn handler(
        &self,
        program: &Program,
        address: Option<&Value>,
        required: Capability,
    ) -> Result<String, InputError> {
        if !self.capabilities.contains(&required) {
            return Err(invalid("undeclared-handler"));
        }
        let Some(Value::Str(address)) = address else {
            return Err(invalid("handler-address"));
        };
        program
            .function_dyn(address, &signature(required))
            .map_err(|_| invalid("handler-signature"))?;
        Ok(address.clone())
    }
}

#[cfg(test)]
mod tests;
