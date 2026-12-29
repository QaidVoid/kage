use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use stav::{Host, ImportRoot, MemoryLoader, RootSpec, Source, Value};

use super::api;
#[cfg(target_os = "linux")]
use super::linux::{Reader, Stamp};
#[cfg(not(target_os = "linux"))]
use super::portable::{Reader, Stamp};
use super::settings::{self, session_group};
use super::syntax::{self, CHAIN, FILE_BYTES, FILES, TOTAL_BYTES};
use super::{CheckedInput, CommandIds, Input, InputError, Role};

pub mod extension;

const ROOTS: usize = 5;
const EXTENSIONS: usize = 4;
// Full palettes can include terminal roles, GUI tokens, and styled groups.
// Keep the larger logical allowance out of batches that capture packages.
const DATA_DECODED_BYTES: usize = 8_192;
// A package's decoded documents: the descriptor plus the evaluated
// entry. Headroom covers the tagged hook's second field per hook
// block and the descriptor's event map.
const PACKAGE_DECODED_BYTES: usize = 16_384;

/// Stav's own package manifest, the only source of a package name and version.
const MANIFEST: &str = stav::manifest::FILE_NAME;
/// Kage's package metadata beside the manifest.
const DESCRIPTOR: &str = "kage.plugin.stav";

type Failure = &'static str;

#[derive(Default)]
struct Budget {
    files: usize,
    bytes: usize,
    tokens: usize,
}

struct Captured {
    text: String,
    /// Absent for text that did not come from a [`Reader`].
    stamp: Option<Stamp>,
    file: usize,
    depth: usize,
}

struct Snapshot<'a> {
    input: &'a Input<'a>,
    number: usize,
    identity: (u64, u64),
    entry: PathBuf,
    files: BTreeMap<PathBuf, Captured>,
    project_group: Result<bool, usize>,
}

/// Managed documents have no imports. Staged siblings use the final name
/// so the checked revision must match a fresh read after publication.
pub(super) fn managed_revision(identity: (u64, u64), text: &str) -> [u8; 32] {
    source_revision(identity, [(b"kage.managed.stav".as_slice(), text)])
}

/// Frame each path and its bytes under the selected directory identity.
pub(super) fn source_revision<'a>(
    identity: (u64, u64),
    files: impl IntoIterator<Item = (&'a [u8], &'a str)>,
) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(identity.0.to_le_bytes());
    hash.update(identity.1.to_le_bytes());
    for (path, text) in files {
        hash.update((path.len() as u64).to_le_bytes());
        hash.update(path);
        hash.update((text.len() as u64).to_le_bytes());
        hash.update(text.as_bytes());
    }
    hash.finalize().into()
}

impl<'a> Snapshot<'a> {
    fn capture(
        input: &'a Input<'a>,
        number: usize,
        budget: &mut Budget,
        project_root: Option<(u64, u64)>,
    ) -> Result<Self, InputError> {
        Self::capture_entry(input, number, budget, project_root, None)
    }

    fn capture_entry(
        input: &'a Input<'a>,
        number: usize,
        budget: &mut Budget,
        project_root: Option<(u64, u64)>,
        managed_entry: Option<&Path>,
    ) -> Result<Self, InputError> {
        let error = |code| InputError::new(code, number, 0, 0);
        let entry = match input.role {
            Role::User => PathBuf::from("kage.config.stav"),
            Role::Managed => managed_entry
                .unwrap_or(Path::new("kage.managed.stav"))
                .to_owned(),
            Role::Project => PathBuf::from(".kage/kage.config.stav"),
            Role::Composition { project } => {
                if project {
                    PathBuf::from(".kage/kage.composition.stav")
                } else {
                    PathBuf::from("kage.composition.stav")
                }
            }
            Role::Theme(name) => {
                if !syntax::name_component(name) {
                    return Err(error("invalid-theme"));
                }
                Path::new("themes").join(format!("{name}.theme.stav"))
            }
            Role::Descriptor => PathBuf::from(DESCRIPTOR),
            Role::Extension { .. } => PathBuf::from("init.stav"),
        };
        let reader = Reader::new(input.root).map_err(error)?;
        let identity = reader.identity().map_err(error)?;
        if matches!(input.role, Role::Project) && project_root.is_some_and(|root| root != identity)
        {
            return Err(error("project-root-changed"));
        }
        let mut snapshot = Self {
            input,
            number,
            identity,
            entry: entry.clone(),
            files: BTreeMap::new(),
            project_group: Ok(false),
        };
        let metadata: &[&str] = match input.role {
            Role::Descriptor => &[MANIFEST],
            Role::Extension { .. } => &[MANIFEST, DESCRIPTOR],
            _ => &[],
        };
        for path in metadata {
            snapshot.visit(
                &reader,
                Role::Descriptor,
                Path::new(path),
                (0, 0),
                budget,
                &mut Vec::new(),
            )?;
        }
        snapshot.visit(&reader, input.role, &entry, (0, 0), budget, &mut Vec::new())?;
        Ok(snapshot)
    }

    fn visit(
        &mut self,
        reader: &Reader,
        role: Role<'_>,
        path: &Path,
        site: (usize, usize),
        budget: &mut Budget,
        stack: &mut Vec<PathBuf>,
    ) -> Result<usize, InputError> {
        let at = |code| InputError::new(code, self.number, site.0, site.1);
        if stack.iter().any(|name| name == path) {
            return Err(at("import-cycle"));
        }
        if stack.len() == CHAIN {
            return Err(at("import-depth"));
        }
        if let Some(captured) = self.files.get(path) {
            if captured.depth + stack.len() > CHAIN {
                return Err(at("import-depth"));
            }
            return Ok(captured.depth);
        }
        if budget.files == FILES {
            return Err(at("file-limit"));
        }
        let limit = FILE_BYTES.min(TOTAL_BYTES - budget.bytes);
        let (text, stamp) = reader.read(path, limit).map_err(|code| {
            at(if code == "byte-limit" && limit < FILE_BYTES {
                "total-byte-limit"
            } else {
                code
            })
        })?;
        if self
            .files
            .values()
            .any(|item| item.stamp.map(Stamp::identity) == Some(stamp.identity()))
        {
            return Err(at("source-alias"));
        }
        budget.bytes += text.len();
        budget.files += 1;
        let file = budget.files;
        if role == Role::Managed && self.input.schema == settings::MANAGED {
            syntax::version(&text, 1, None).map_err(|e| match e {
                super::data_document::Error::Newer => at("newer-document"),
                super::data_document::Error::Invalid(d) => {
                    InputError::from_stav(self.number, "invalid-document", &d, |_| file)
                }
                _ => at("invalid-document"),
            })?;
        }
        let edges = syntax::imports(
            role,
            stack.is_empty(),
            path,
            &text,
            &mut budget.tokens,
            &mut self.project_group,
        )
        .map_err(|(code, offset)| {
            let error = InputError::new(code, self.number, file, offset);
            if !role.package() {
                return error;
            }
            let parsed = stav::parse(&text);
            let problem = parsed.diagnostics.first().map(|d| d.message.as_str());
            error.at_source(path, &text, offset, problem.unwrap_or(code))
        })?;
        self.files.insert(
            path.to_owned(),
            Captured {
                text,
                stamp: Some(stamp),
                file,
                depth: 0,
            },
        );

        stack.push(path.to_owned());
        let mut height = 1;
        for edge in edges {
            let depth = self.visit(reader, role, &edge.path, (file, edge.offset), budget, stack)?;
            height = height.max(depth + 1);
        }
        stack.pop();
        self.files
            .get_mut(path)
            .expect("captured source is present")
            .depth = height;
        Ok(height)
    }

    fn revision(&self) -> [u8; 32] {
        if self.input.role == Role::Managed {
            return managed_revision(self.identity, &self.files[&self.entry].text);
        }
        source_revision(
            self.identity,
            self.files.iter().map(|(path, captured)| {
                (path.as_os_str().as_encoded_bytes(), captured.text.as_str())
            }),
        )
    }

    fn verify(&self) -> Result<(), InputError> {
        let changed = |file| InputError::new("source-changed", self.number, file, 0);
        let reader = Reader::new(self.input.root).map_err(|_| changed(0))?;
        if reader.identity().map_err(|_| changed(0))? != self.identity {
            return Err(changed(0));
        }
        for (path, captured) in &self.files {
            let (now, stamp) = reader
                .read(path, captured.text.len())
                .map_err(|_| changed(captured.file))?;
            if now != captured.text || Some(stamp) != captured.stamp {
                return Err(changed(captured.file));
            }
        }
        Ok(())
    }

    fn evaluate(
        &self,
        command_ids: CommandIds<'_>,
        decoded_remaining: &mut usize,
        project_report: Option<&mut bool>,
    ) -> Result<CheckedInput, InputError> {
        let revision = self.approved_revision()?;
        if self.input.role.package() {
            self.manifest(decoded_remaining)?;
        }
        let (value, _) = self.document(
            self.input,
            &self.entry,
            command_ids,
            decoded_remaining,
            project_report,
        )?;
        if self.input.role == Role::Managed && self.input.schema == settings::MANAGED {
            settings::managed::canonical(&self.files[&self.entry].text, &value)
                .map_err(|_| InputError::unlocated("managed-format", self.number))?;
        }
        Ok(CheckedInput { value, revision })
    }

    /// Name the source of the first error in `errors` for a package whose
    /// files were checked under `root`.
    fn locate(&self, error: InputError, root: &Path, errors: &stav::Diagnostics) -> InputError {
        if !self.input.role.package() {
            return error;
        }
        let first = errors
            .iter()
            .find(|entry| entry.diagnostic.severity == stav::Severity::Error);
        let source = first.and_then(|entry| {
            let (_, name) = errors.files().find(|(id, _)| Some(*id) == entry.file)?;
            let path = Path::new(name).strip_prefix(root).ok()?;
            Some((path, &self.files.get(path)?.text, &entry.diagnostic))
        });
        match source {
            Some((path, text, d)) => error.at_source(path, text, d.span.start, &d.message),
            None => error,
        }
    }

    fn approved_revision(&self) -> Result<[u8; 32], InputError> {
        let revision = self.revision();
        if let Role::Extension { approved_revision } = self.input.role
            && approved_revision != Some(revision)
        {
            return Err(InputError::new("extension-not-approved", self.number, 0, 0));
        }
        Ok(revision)
    }

    /// Check the captured manifest with Stav's own parser. No dependency is
    /// admitted, so nothing outside the captured package is ever resolved.
    fn manifest(&self, decoded_remaining: &mut usize) -> Result<stav::Manifest, InputError> {
        let item = &self.files[Path::new(MANIFEST)];
        let manifest = stav::manifest::check(&item.text).map_err(|errors| {
            let mut error = InputError::from_stav(self.number, "check", &errors, |_| item.file);
            if errors.iter().any(|entry| entry.diagnostic.code == "E0803") {
                error.hint = Some("A package name must match [a-z][a-z0-9-]{0,63}.");
            }
            error
        })?;
        if !manifest.deps.is_empty() {
            return Err(InputError {
                hint: Some("Remove deps. A Kage package cannot declare dependencies."),
                locations: vec![("manifest-dependencies", item.file, 0)],
                ..InputError::unlocated("check", self.number)
            });
        }
        self.charge_manifest(item, decoded_remaining)?;
        Ok(manifest)
    }

    /// Charge the whole evaluated `Package` of an accepted manifest. Stav's
    /// parser does not return the minimum release or the defaults, but both
    /// count as decoded data. The evaluator limits match those of the parser.
    fn charge_manifest(
        &self,
        item: &Captured,
        decoded_remaining: &mut usize,
    ) -> Result<(), InputError> {
        let entry = PathBuf::from("package.stav");
        let loader = MemoryLoader::new().with_file(entry.clone(), item.text.clone());
        let mut host = Host::new(loader);
        host.prelude
            .push(Source::new("schema", stav::manifest::SCHEMA));
        let spec = RootSpec::new("Package", vec![entry], vec![ImportRoot::new("")]);
        let diagnose = |errors: stav::Diagnostics| {
            InputError::from_stav(self.number, "check", &errors, |_| item.file)
        };
        let checked = stav::check(&host, &spec).map_err(diagnose)?;
        let eval = checked.eval(&stav::Limits::default()).map_err(diagnose)?;
        check_value(eval.value(), decoded_remaining)
            .map_err(|code| InputError::unlocated(code, self.number))
    }

    fn document(
        &self,
        input: &Input<'_>,
        entry: &Path,
        command_ids: CommandIds<'_>,
        decoded_remaining: &mut usize,
        project_report: Option<&mut bool>,
    ) -> Result<(Value, stav::Checked), InputError> {
        let schema = input.schema;
        syntax::check_schema(schema, input.role.extension())
            .map_err(|(code, offset)| InputError::new(code, self.number, 0, offset))?;

        let root = Path::new("input");
        let loader = self
            .files
            .iter()
            .fold(MemoryLoader::new(), |loader, (path, item)| {
                loader.with_file(root.join(path), item.text.clone())
            });
        let (host, mut spec) = api::host(input.role, schema, loader, root, entry);
        if let Some(report) = project_report.filter(|_| input.role == Role::Project) {
            *report = self.project_group.map_err(|offset| {
                InputError::new(
                    "project-session-group",
                    self.number,
                    self.files[&self.entry].file,
                    offset,
                )
            })?;
            spec.opaque.push(stav::FieldName::new("Root", "sessions"));
        }
        let file_number = |name: &str| {
            Path::new(name)
                .strip_prefix(root)
                .ok()
                .and_then(|path| self.files.get(path))
                .map_or(0, |file| file.file)
        };
        let diagnose = |code, errors: &stav::Diagnostics| {
            let error = InputError::from_stav(self.number, code, errors, file_number);
            self.locate(error, root, errors)
        };
        let checked = stav::check(&host, &spec).map_err(|e| diagnose("check", &e))?;
        let limits = match input.role {
            Role::User
            | Role::Managed
            | Role::Project
            | Role::Theme(_)
            | Role::Composition { .. } => data_limits(),
            Role::Descriptor | Role::Extension { .. } => limits(),
        };
        let eval = if spec.opaque.is_empty() {
            checked.eval(&limits)
        } else {
            session_group::safe_values(&checked, &limits)
        }
        .map_err(|e| diagnose("eval", &e))?;
        let value = eval.value();
        let invalid = |code| InputError::unlocated(code, self.number);
        if matches!(input.role, Role::User | Role::Project)
            && let Some(bindings) = value.get("bindings")
            && !checked_bindings(bindings)
        {
            return Err(invalid("command-not-approved"));
        }
        let allowed = match input.role {
            Role::User => command_ids.user,
            Role::Project => command_ids.project,
            _ => &[],
        };
        if let Some((_, source)) = eval
            .symbols("CommandId")
            .find(|(command, _)| !allowed.contains(command))
        {
            let code = "command-not-approved";
            if let Some((_, name)) = checked.files().find(|(file, _)| *file == source.file) {
                let file = file_number(name);
                if file != 0 {
                    return Err(InputError::new(code, self.number, file, source.span.start));
                }
            }
            return Err(invalid(code));
        }
        check_value(value, decoded_remaining).map_err(invalid)?;
        Ok((value.clone(), checked))
    }
}

/// Check the text of one theme. A theme has no imports, so the text is the
/// whole document and the reader's rules about links do not apply to it.
pub(super) fn check_theme(input: &Input<'_>, text: String) -> Result<CheckedInput, InputError> {
    let Role::Theme(name) = input.role else {
        return Err(InputError::new("invalid-theme", 0, 0, 0));
    };
    if !syntax::name_component(name) {
        return Err(InputError::new("invalid-theme", 0, 0, 0));
    }
    let entry = Path::new("themes").join(format!("{name}.theme.stav"));
    syntax::imports(input.role, true, &entry, &text, &mut 0, &mut Ok(false))
        .map_err(|(code, offset)| InputError::new(code, 0, 1, offset))?;
    let captured = Captured {
        text,
        stamp: None,
        file: 1,
        depth: 1,
    };
    let snapshot = Snapshot {
        input,
        number: 0,
        identity: (0, 0),
        entry: entry.clone(),
        files: BTreeMap::from([(entry, captured)]),
        project_group: Ok(false),
    };
    snapshot.evaluate(CommandIds::default(), &mut DATA_DECODED_BYTES.clone(), None)
}

pub(super) fn read_bounded(input: impl Read, limit: usize) -> Result<Vec<u8>, Failure> {
    let mut body = Vec::new();
    input
        .take((limit + 1) as u64)
        .read_to_end(&mut body)
        .map_err(|_| "source-read")?;
    if body.len() > limit {
        return Err("byte-limit");
    }
    Ok(body)
}

pub(super) fn check_generated(text: &str) -> Result<Value, settings::Error> {
    let root = Path::new("input");
    let entry = Path::new("kage.managed.stav");
    syntax::imports(Role::Managed, true, entry, text, &mut 0, &mut Ok(false))
        .map_err(|_| settings::Error::Managed)?;
    let loader = MemoryLoader::new().with_file(root.join(entry), text);
    let (host, spec) = api::host(Role::Managed, settings::MANAGED, loader, root, entry);
    let checked = stav::check(&host, &spec).map_err(|_| settings::Error::Managed)?;
    let eval = checked
        .eval(&data_limits())
        .map_err(|_| settings::Error::Managed)?;
    let mut remaining = DATA_DECODED_BYTES;
    check_value(eval.value(), &mut remaining).map_err(|_| settings::Error::Managed)?;
    Ok(eval.value().clone())
}

/// Evaluator limits for descriptors and extension code.
/// Evaluator limits of a package. A handler may receive a whole tool
/// output, so they bound a runaway handler, not ordinary work.
fn limits() -> stav::Limits {
    let mut limits = stav::Limits::default();
    limits.steps = 5_000_000;
    limits.value_bytes = 64 * 1024 * 1024;
    limits.string_bytes = 8 * 1024 * 1024;
    limits.collection_len = 100_000;
    limits.depth = 128;
    limits
}

/// Evaluator limits for settings and themes, with 1 MiB of built values.
///
/// Stav charges bookkeeping for every field, including defaults. A
/// theme of 148 groups that each set one style uses 8,180 of the
/// [`DATA_DECODED_BYTES`] units and is charged 969,786 bytes.
/// Settings with 80 models are charged 268,478 bytes. This limit
/// lets the decoded budget decide the size of such documents.
fn data_limits() -> stav::Limits {
    let mut limits = stav::Limits::default();
    limits.steps = 100_000;
    limits.value_bytes = 1_048_576;
    limits.string_bytes = 2_048;
    limits.collection_len = 512;
    limits.depth = 32;
    limits
}

fn checked_bindings(value: &Value) -> bool {
    if let Value::Map(entries) = value {
        entries.iter().all(|(_, binding)| {
            matches!(binding.get("command"), Some(Value::Symbol { ty, .. }) if ty == "CommandId")
        })
    } else {
        false
    }
}

/// Bound the aggregate logical size before cloning values out of the evaluator.
/// This does not measure allocator overhead or the evaluator's transient memory.
fn check_value(value: &Value, remaining: &mut usize) -> Result<(), Failure> {
    fn charge(remaining: &mut usize, bytes: usize) -> Result<(), Failure> {
        *remaining = remaining.checked_sub(bytes).ok_or("decoded-limit")?;
        Ok(())
    }
    fn check_fields(fields: &[(String, Value)], remaining: &mut usize) -> Result<(), Failure> {
        for (name, child) in fields {
            charge(remaining, name.len())?;
            check_value(child, remaining)?;
        }
        Ok(())
    }
    charge(remaining, 1)?;
    match value {
        Value::None | Value::Bool(_) => Ok(()),
        Value::Int(_) | Value::Float(_) => charge(remaining, 8),
        Value::Str(text) | Value::Ref(text) => charge(remaining, text.len()),
        Value::Bytes(bytes) => charge(remaining, bytes.len()),
        Value::Path { .. } => Err("path-literal"),
        Value::Symbol { ty, text } => charge(remaining, ty.len() + text.len()),
        Value::List(children) | Value::Set(children) => {
            for child in children {
                check_value(child, remaining)?;
            }
            Ok(())
        }
        Value::Map(fields) => check_fields(fields, remaining),
        Value::Struct { name, fields } => {
            charge(remaining, name.len())?;
            check_fields(fields, remaining)
        }
        Value::Variant { ty, name, fields } => {
            charge(remaining, ty.len() + name.len())?;
            if let Some(fields) = fields {
                check_fields(fields, remaining)?;
            }
            Ok(())
        }
    }
}

pub(super) fn check(
    inputs: &[Input<'_>],
    command_ids: CommandIds<'_>,
    project_root: Option<(u64, u64)>,
) -> Result<Vec<CheckedInput>, InputError> {
    check_at_barrier(inputs, command_ids, project_root, || {})
}

fn check_at_barrier(
    inputs: &[Input<'_>],
    command_ids: CommandIds<'_>,
    project_root: Option<(u64, u64)>,
    after_capture: impl FnOnce(),
) -> Result<Vec<CheckedInput>, InputError> {
    check_batch(inputs, command_ids, None, project_root, None, after_capture)
}

/// Only the settings schema declares an opaque session grouping. Generic
/// project schemas keep normal checking and evaluation of every field.
pub(super) fn check_settings(
    inputs: &[Input<'_>],
    command_ids: CommandIds<'_>,
    ignored: &mut bool,
) -> Result<Vec<CheckedInput>, InputError> {
    check_batch(inputs, command_ids, Some(ignored), None, None, || {})
}

pub(super) fn check_managed_candidate(
    inputs: &[Input<'_>],
    command_ids: CommandIds<'_>,
    entry: &Path,
) -> Result<Vec<CheckedInput>, InputError> {
    check_batch(inputs, command_ids, None, None, Some(entry), || {})
}

fn check_batch(
    inputs: &[Input<'_>],
    command_ids: CommandIds<'_>,
    mut project_report: Option<&mut bool>,
    project_root: Option<(u64, u64)>,
    managed_entry: Option<&Path>,
    after_capture: impl FnOnce(),
) -> Result<Vec<CheckedInput>, InputError> {
    if inputs.len() > ROOTS {
        return Err(InputError::unlocated("root-limit", ROOTS));
    }
    if let Some((index, _)) = inputs
        .iter()
        .enumerate()
        .filter(|(_, input)| input.role.extension())
        .nth(EXTENSIONS)
    {
        return Err(InputError::unlocated("extension-limit", index));
    }
    let mut budget = Budget::default();
    let mut snapshots = Vec::with_capacity(inputs.len());
    for (index, input) in inputs.iter().enumerate() {
        if matches!(
            input.role,
            Role::Extension {
                approved_revision: None
            }
        ) {
            return Err(InputError::new("extension-not-approved", index, 0, 0));
        }
        snapshots.push(Snapshot::capture_entry(
            input,
            index,
            &mut budget,
            project_root,
            managed_entry,
        )?);
    }
    after_capture();
    let captures_package = inputs.iter().any(|input| input.role.package());
    let mut decoded_remaining = if captures_package {
        PACKAGE_DECODED_BYTES
    } else {
        DATA_DECODED_BYTES
    };
    let results = snapshots
        .iter()
        .map(|snapshot| {
            snapshot.evaluate(
                command_ids,
                &mut decoded_remaining,
                project_report.as_deref_mut(),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    for snapshot in &snapshots {
        snapshot.verify()?;
    }
    Ok(results)
}

#[cfg(test)]
mod tests;
