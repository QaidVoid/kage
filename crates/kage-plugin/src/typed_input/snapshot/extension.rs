//! Checks a package and prepares it for calls. Handler addresses are
//! meaningful only in the checked revision.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Instant;

use stav::ast::{Attr, Expr, FnDecl, Item, Key, Stmt, Type, TypeDecl};
use stav::{
    Arg, CallOptions, Checked, NodeKind, Param, Program, Signature, SourceSpan, Span, SyntaxNode,
    Value,
};

use super::api::{About, Capability, Descriptor};
use super::{
    Budget, CommandIds, DESCRIPTOR, Input, InputError, PACKAGE_DECODED_BYTES, Role, Snapshot, api,
    limits,
};
use crate::host::tools::{self, ToolDecl};
use crate::package::check_name;
use kage_core::Risk;
use kage_core::config::{AcpAgent, CustomProviderConfig, McpServer};

const DESCRIPTOR_VERSION: i64 = 1;

fn signature(kind: &Capability) -> Signature {
    let parameter = match kind {
        Capability::SessionStatus => Param::of::<i64>(),
        // Hook handlers come in both domains: `run` takes the plain
        // payload text, `run_event` takes the tagged input variant.
        // The check pins each address's domain, so the lookup stays
        // dynamic and the host passes the shape the domain takes.
        Capability::HookEvents => Param::Dynamic,
        _ => Param::of::<String>(),
    };
    Signature::new().param(parameter)
}

/// Inspect a complete local package without evaluating the extension entry.
///
/// The returned digest binds its directory, manifest, descriptor, entry and
/// transitive imports. It identifies the bytes offered for review and conveys
/// no grant.
///
/// # Errors
///
/// Returns a bounded diagnostic for invalid sources, metadata, or owner.
pub fn inspect(root: &Path, owner: &str) -> Result<(Descriptor, [u8; 32]), InputError> {
    check_metadata(
        &Input {
            root,
            role: Role::Extension {
                approved_revision: None,
            },
            schema: api::EXTENSION,
        },
        owner,
    )
}

/// Read the manifest and descriptor alone. The entry may be absent.
pub(in crate::typed_input) fn read_metadata(
    root: &Path,
    owner: &str,
) -> Result<Descriptor, InputError> {
    let input = Input {
        root,
        role: Role::Descriptor,
        schema: api::DESCRIPTOR,
    };
    check_metadata(&input, owner).map(|(descriptor, _)| descriptor)
}

fn check_metadata(input: &Input<'_>, owner: &str) -> Result<(Descriptor, [u8; 32]), InputError> {
    let snapshot = Snapshot::capture(input, 0, &mut Budget::default(), None)?;
    let mut remaining = PACKAGE_DECODED_BYTES;
    let (descriptor, _) = metadata(&snapshot, owner, &mut remaining)?;
    snapshot.verify()?;
    Ok((descriptor, snapshot.revision()))
}

/// Host-provided facts for the V1 contract check. This is not a grant or
/// a record to persist. No package input can supply these facts.
pub struct ConsentV1<'a> {
    /// Absolute package directory selected by the native host.
    pub root: &'a Path,
    /// Expected owner. Must match both the directory and the manifest name.
    pub owner: &'a str,
    /// Approved snapshot revision binding directory, manifest, descriptor, entry
    /// and imports.
    pub revision: [u8; 32],
    /// Exact set of approved requests.
    pub grants: &'a [Capability],
}

/// Inert, package-scoped registration data. No callable or authority is
/// retained. A mutable copy of this data cannot authorize anything.
pub struct Registration {
    /// Package name. A command ID is this owner, a dot and a local name.
    pub owner: String,
    /// Semantic package version from the manifest.
    pub version: semver::Version,
    /// Exact immutable source identity.
    pub revision: [u8; 32],
    /// Unique declared capabilities, verified against native grants.
    pub capabilities: BTreeSet<Capability>,
    /// Local command names to checked module addresses.
    pub commands: BTreeMap<String, String>,
    /// Optional automatic finish handler, never a command.
    pub on_finish: Option<String>,
    /// Registry declarations joined from the descriptor and the entry,
    /// with handler addresses already checked. The host validates them
    /// once more against the merged registry when it applies the layer.
    pub declarations: crate::registry::PackageDeclarations,
    /// Checked hook handler addresses by mode and local name, read
    /// from the entry's block declarations. Identifies where a joined
    /// hook handler runs, without granting access.
    pub hook_handlers: BTreeMap<crate::hooks::HookMode, BTreeMap<String, String>>,
    /// Hook declarations joined from the descriptor and the entry,
    /// with handler addresses already checked. The host validates them
    /// once more against the merged hook registry when it applies the
    /// layer.
    pub hooks: crate::hooks::HookDeclarations,
    /// Declared resource directories per class, joined from the
    /// descriptor. The host chains them onto the `resources_discover`
    /// result in load order.
    pub resources: crate::events::DiscoveryEntries,
    /// Declared settings fields by name, joined from the descriptor.
    /// The host validates values against these shapes before it hands
    /// them to the package.
    pub settings: BTreeMap<String, SettingField>,
    /// Checked projection handler addresses by local kind name, read
    /// from the entry's block declarations.
    pub projection_handlers: BTreeMap<String, String>,
    /// Projection declarations joined from the descriptor and the
    /// entry, with handler addresses already checked. The host
    /// validates them once more against the merged registry when it
    /// applies the layer.
    pub projections: crate::projections::ProjectionDeclarations,
    /// Checked timer handler addresses by entry key, read from the
    /// entry's block declarations. Timers are entry-only: the key is
    /// the whole declaration and doubles as the request handle.
    pub timers: BTreeMap<String, String>,
    /// Custom events the descriptor declares, `owner:local` to summary.
    /// The host merges them into the composition's event set, which
    /// makes the names other packages may subscribe to.
    pub events: BTreeMap<String, String>,
    /// Local hook handler names whose block takes the tagged input
    /// domain: a `run_event` block. The delivery engine reads this to
    /// pass the tagged variant instead of the plain payload text.
    pub tagged_hooks: BTreeSet<String>,
    /// Checked completion source addresses by name.
    pub completions: BTreeMap<String, String>,
    /// The tools the package gives the model.
    pub tools: Vec<ToolDecl>,
    /// Checked tool handler addresses by tool name.
    pub tool_handlers: BTreeMap<String, String>,
}

/// The value kinds one declared settings field accepts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingKind {
    /// A boolean.
    Bool,
    /// A signed integer.
    Int,
    /// A finite number.
    Float,
    /// A string.
    Str,
    /// One of the declared strings.
    Choice,
}

/// One declared settings field of a package, read from the descriptor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettingField {
    /// The kind of value the field accepts.
    pub kind: SettingKind,
    /// Accepted strings for [`SettingKind::Choice`], empty otherwise.
    pub values: Vec<String>,
}

impl SettingField {
    /// Whether `value` fits the declared kind.
    #[must_use]
    pub fn accepts(&self, value: &stav::Value) -> bool {
        match self.kind {
            SettingKind::Bool => matches!(value, stav::Value::Bool(_)),
            SettingKind::Int => matches!(value, stav::Value::Int(_)),
            SettingKind::Float => matches!(value, stav::Value::Float(_) | stav::Value::Int(_)),
            SettingKind::Str => matches!(value, stav::Value::Str(_)),
            SettingKind::Choice => {
                matches!(value, stav::Value::Str(s) if self.values.contains(s))
            }
        }
    }

    /// What the field accepts, as used in error messages.
    #[must_use]
    pub fn expected(&self) -> String {
        match self.kind {
            SettingKind::Bool => "a boolean".to_owned(),
            SettingKind::Int => "an integer".to_owned(),
            SettingKind::Float => "a number".to_owned(),
            SettingKind::Str => "a string".to_owned(),
            SettingKind::Choice => {
                let quoted: Vec<String> = self.values.iter().map(|v| format!("\"{v}\"")).collect();
                format!("one of {}", quoted.join(", "))
            }
        }
    }
}

/// A checked package with the program its handlers run in.
pub struct Prepared {
    registration: Registration,
    program: Program,
}

impl Prepared {
    /// Check the package as [`check`] does and keep its program.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`check`].
    pub fn new(consent: &ConsentV1<'_>, reserved: &[&str]) -> Result<Self, InputError> {
        let (registration, program) = prepare(consent, reserved)?;
        Ok(Self {
            registration,
            program,
        })
    }

    /// What the package declares.
    #[must_use]
    pub fn registration(&self) -> &Registration {
        &self.registration
    }

    /// Call the handler at `address`, one the registration names.
    ///
    /// # Errors
    ///
    /// Returns why the call failed: an error the handler raised, a limit
    /// it hit, or the passed `deadline`.
    pub fn call(&self, address: &str, input: Value, deadline: Instant) -> Result<Value, String> {
        self.call_with(address, vec![input], deadline)
    }

    /// [`Self::call`] for a function that takes any number of `inputs`.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::call`].
    pub fn call_with(
        &self,
        address: &str,
        inputs: Vec<Value>,
        deadline: Instant,
    ) -> Result<Value, String> {
        let signature = inputs.iter().fold(Signature::new(), |signature, _| {
            signature.param(Param::Dynamic)
        });
        let handler = self
            .program
            .function_dyn(address, &signature)
            .map_err(|_| format!("no handler `{address}`"))?;
        let mut options = CallOptions::default();
        options.limits = limits();
        options.deadline = Some(deadline);
        handler
            .call(&options, inputs.into_iter().map(Arg::Value).collect())
            .map_err(|error| error.to_string())
    }
}

/// Validate every document from the same captured bytes. Native command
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

/// Read what the descriptor says about the tool `name`.
fn tool_decl(name: &str, meta: &Value, handler: String) -> Result<ToolDecl, InputError> {
    let legal = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let hinted = |hint| {
        let mut failure = invalid("declaration-tool");
        failure.hint = Some(hint);
        failure
    };
    if name.is_empty() || name.len() > 64 || !name.chars().all(legal) {
        return Err(hinted(
            "A tool name has at most 64 letters, digits, underscores and hyphens.",
        ));
    }
    let risk = match text(meta.get("risk")) {
        Some("read") => Risk::Read,
        Some("write") => Risk::Write,
        Some("exec") => Risk::Exec,
        Some("network") => Risk::Network,
        _ => return Err(hinted("A tool's risk is read, write, exec or network.")),
    };
    let flag = |field| matches!(meta.get(field), Some(Value::Bool(true)));
    let written = text(meta.get("schema")).unwrap_or_default();
    let schema = if written.is_empty() {
        tools::schema(&tool_params(meta)?)
    } else {
        serde_json::from_str(written)
            .ok()
            .filter(serde_json::Value::is_object)
            .ok_or_else(|| hinted("A tool's schema is a JSON object."))?
    };
    Ok(ToolDecl {
        name: name.to_owned(),
        description: text(meta.get("description")).unwrap_or_default().to_owned(),
        schema,
        risk,
        parallel: flag("parallel"),
        replaces: flag("replaces"),
        handler,
    })
}

fn tool_params(meta: &Value) -> Result<Vec<tools::Param>, InputError> {
    const KINDS: &[&str] = &["string", "integer", "number", "boolean", "list"];
    let Some(Value::List(params)) = meta.get("params") else {
        return Ok(Vec::new());
    };
    params
        .iter()
        .map(|param| {
            let field = |name| text(param.get(name)).unwrap_or_default().to_owned();
            let kind = field("kind");
            if !KINDS.contains(&kind.as_str()) {
                let mut failure = invalid("declaration-tool");
                failure.hint =
                    Some("A parameter's kind is string, integer, number, boolean or list.");
                return Err(failure);
            }
            Ok(tools::Param {
                name: field("name"),
                kind,
                description: field("description"),
                values: text_list(param.get("values")).unwrap_or_default(),
                optional: matches!(param.get("optional"), Some(Value::Bool(true))),
            })
        })
        .collect()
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
    let (descriptor, descriptor_value) = metadata(&snapshot, consent.owner, &mut remaining)?;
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
    )?;
    check_handler_domains(&checked, entry.file, &handlers)?;
    let mut registration = Registration {
        owner: consent.owner.to_owned(),
        version: descriptor.version,
        revision,
        capabilities,
        commands: BTreeMap::new(),
        on_finish: None,
        declarations: crate::registry::PackageDeclarations {
            owner: consent.owner.to_owned(),
            ..crate::registry::PackageDeclarations::default()
        },
        hook_handlers: BTreeMap::new(),
        hooks: crate::hooks::HookDeclarations {
            owner: consent.owner.to_owned(),
            groups: Vec::new(),
            hooks: Vec::new(),
            events: BTreeMap::new(),
        },
        resources: crate::events::DiscoveryEntries::default(),
        settings: BTreeMap::new(),
        projection_handlers: BTreeMap::new(),
        projections: crate::projections::ProjectionDeclarations {
            owner: consent.owner.to_owned(),
            kinds: Vec::new(),
        },
        timers: BTreeMap::new(),
        events: BTreeMap::new(),
        tagged_hooks: BTreeSet::new(),
        tools: Vec::new(),
        tool_handlers: BTreeMap::new(),
        completions: BTreeMap::new(),
    };
    registration.join_events(&descriptor_value)?;
    check_emit_literals(&checked, &registration.events)?;
    let program = checked
        .prepare(&limits())
        .map_err(|_| invalid("extension-prepare"))?;
    registration.handlers(&value, &program, reserved)?;
    registration.join_declarations(&descriptor_value)?;
    registration.settings = settings_shape(&descriptor_value)?;
    registration
        .projections
        .check()
        .map_err(|_| invalid("declaration-projection"))?;
    registration
        .hooks
        .check()
        .map_err(|_| invalid("declaration-hook"))?;
    // The check runs against the built-in layer alone: the actions and
    // the embedded default keys. Other packages and the host's live
    // built-in commands do not exist yet, so a removal or a command
    // reference that only load time can decide re-runs against the
    // merged registry when the host applies the layer.
    crate::registry::Registry::builtin()
        .check_package(&registration.declarations, crate::registry::DEFAULT_LEADER)
        .map_err(|_| {
            let mut failure = invalid("declaration-check");
            failure.hint = Some(
                "Run the registry check on Registration.declarations for the named \
                 binding or argument.",
            );
            failure
        })?;
    snapshot.verify()?;
    Ok((registration, program))
}

/// The manifest alone supplies the owner and version. The descriptor holds
/// only what Kage adds, so neither document can stand in for the other.
/// Returns the whole descriptor document with its metadata, so the
/// registry declarations can be read from the same evaluation.
fn metadata(
    snapshot: &Snapshot<'_>,
    owner: &str,
    remaining: &mut usize,
) -> Result<(Descriptor, Value), InputError> {
    let manifest = snapshot.manifest(remaining)?;
    let (descriptor, _) = snapshot
        .document(
            &Input {
                root: snapshot.input.root,
                role: Role::Descriptor,
                schema: api::DESCRIPTOR,
            },
            Path::new(DESCRIPTOR),
            CommandIds::default(),
            remaining,
        )
        .map_err(|mut error| {
            if error.code == "eval" && error.locations.iter().any(|location| location.0 == "E0801")
            {
                error.hint = Some(
                    "Static checking passed, but descriptor evaluation found a missing field. \
                 Set descriptor_version, api and capabilities explicitly.",
                );
            }
            error
        })?;
    if descriptor.get("descriptor_version") != Some(&Value::Int(DESCRIPTOR_VERSION)) {
        return Err(invalid("descriptor-version"));
    }
    if descriptor.get("api") != Some(&Value::Int(crate::package::API)) {
        return Err(invalid("extension-api"));
    }
    let name = manifest.name;
    if name != owner
        || snapshot.input.root.file_name() != Some(name.as_ref())
        || check_name(&name).is_err()
        || name.eq_ignore_ascii_case("native")
        || name.eq_ignore_ascii_case("kage")
        || name.eq_ignore_ascii_case("builtin")
    {
        return Err(invalid("extension-owner"));
    }
    let version = manifest
        .version
        .parse()
        .map_err(|_| invalid("package-version"))?;
    let requests = requests(&descriptor)?;
    let field = |key| text(descriptor.get(key)).filter(|text| !text.is_empty());
    let about = About {
        description: field("description").map(str::to_owned),
        authors: text_list(descriptor.get("authors")).unwrap_or_default(),
        license: field("license").map(str::to_owned),
        homepage: field("homepage").map(str::to_owned),
        repository: field("repository").map(str::to_owned),
        tags: text_list(descriptor.get("tags")).unwrap_or_default(),
    };
    let metadata = Descriptor {
        about,
        owner: name,
        version,
        providers: providers(&descriptor, &requests)?,
        mcp_servers: mcp_servers(&descriptor, &requests)?,
        acp_agents: acp_agents(&descriptor, &requests)?,
        resources: resources(&descriptor, &requests)?,
        requests,
    };
    Ok((metadata, descriptor.clone()))
}

fn host_of(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    url.host_str().map(str::to_owned)
}

/// The MCP servers of `descriptor`, which run and reach only what
/// `requests` says.
fn mcp_servers(
    descriptor: &Value,
    requests: &BTreeSet<Capability>,
) -> Result<BTreeMap<String, McpServer>, InputError> {
    let refused = |hint| {
        let mut failure = invalid("declaration-mcp-server");
        failure.hint = Some(hint);
        failure
    };
    let Some(Value::Map(entries)) = descriptor.get("mcp_servers") else {
        return Ok(BTreeMap::new());
    };
    let mut servers = BTreeMap::new();
    for (name, server) in entries {
        let server: McpServer = serde_json::from_value(kage_core::data::json(server))
            .map_err(|_| refused("startup_timeout_secs is a number of seconds."))?;
        let allowed = match (&server.command, &server.url) {
            (Some(command), None) => requests.contains(&Capability::Run(command.clone())),
            (None, Some(url)) => {
                let host = host_of(url).ok_or_else(|| refused("The url is a web address."))?;
                requests.contains(&Capability::Net(host))
            }
            _ => return Err(refused("An MCP server has either a command or a url.")),
        };
        if !allowed {
            return Err(refused(
                "List the command of an MCP server in programs, or the server of its url in hosts.",
            ));
        }
        servers.insert(name.clone(), server);
    }
    Ok(servers)
}

/// The external ACP agents of `descriptor`, which run only what `requests`
/// says.
fn acp_agents(
    descriptor: &Value,
    requests: &BTreeSet<Capability>,
) -> Result<BTreeMap<String, AcpAgent>, InputError> {
    let Some(Value::Map(entries)) = descriptor.get("acp_agents") else {
        return Ok(BTreeMap::new());
    };
    let mut agents = BTreeMap::new();
    for (name, agent) in entries {
        let agent: AcpAgent = serde_json::from_value(kage_core::data::json(agent))
            .map_err(|_| invalid("declaration-acp-agent"))?;
        if !requests.contains(&Capability::Run(agent.command.clone())) {
            let mut failure = invalid("declaration-acp-agent");
            failure.hint = Some("List the command of an ACP agent in programs.");
            return Err(failure);
        }
        agents.insert(name.clone(), agent);
    }
    Ok(agents)
}

/// The resource directories of `descriptor`. Every path stays inside the
/// package, and all but themes need the context capability, because
/// their text is for the model.
fn resources(
    descriptor: &Value,
    requests: &BTreeSet<Capability>,
) -> Result<crate::events::DiscoveryEntries, InputError> {
    let mut resources = crate::events::DiscoveryEntries::default();
    let Some(Value::Struct { fields, .. }) = descriptor.get("resources") else {
        return Ok(resources);
    };
    for (key, list) in fields {
        let paths = text_list(Some(list)).ok_or_else(|| invalid("declaration-resources"))?;
        if key != "themes" && !paths.is_empty() && !requests.contains(&Capability::Context) {
            return Err(invalid("declaration-resources-capability"));
        }
        let target = match key.as_str() {
            "skills" => &mut resources.skills,
            "templates" => &mut resources.templates,
            "themes" => &mut resources.themes,
            "agents" => &mut resources.agents,
            _ => return Err(invalid("declaration-resources")),
        };
        for path in paths {
            let path = Path::new(&path);
            let inside = path
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)));
            if path.as_os_str().is_empty() || !inside {
                return Err(invalid("declaration-resources"));
            }
            target.push(path.to_owned());
        }
    }
    Ok(resources)
}

/// The providers of `descriptor`, which send requests and a key only
/// where `requests` says.
fn providers(
    descriptor: &Value,
    requests: &BTreeSet<Capability>,
) -> Result<BTreeMap<String, CustomProviderConfig>, InputError> {
    let refused = |hint| {
        let mut failure = invalid("declaration-provider");
        failure.hint = Some(hint);
        failure
    };
    let Some(Value::Map(entries)) = descriptor.get("providers") else {
        return Ok(BTreeMap::new());
    };
    let mut providers = BTreeMap::new();
    for (id, provider) in entries {
        let provider: CustomProviderConfig =
            serde_json::from_value(kage_core::data::json(provider)).map_err(|_| {
                refused(
                    "A provider is of kind openai, anthropic or gemini, and its models use the \
                     names of providers.custom in the settings.",
                )
            })?;
        for url in [Some(&provider.base_url), provider.models_url.as_ref()] {
            let Some(url) = url else { continue };
            let host =
                host_of(url).ok_or_else(|| refused("The URLs of a provider are web addresses."))?;
            if !requests.contains(&Capability::Net(host)) {
                return Err(refused("List the servers of a provider in hosts."));
            }
        }
        let key = provider.key_env(id);
        if !key.is_empty() && key != format!("{}_API_KEY", id.to_uppercase()) {
            return Err(refused(
                "The api_key_env of a package's provider is <ID>_API_KEY, or empty for no key.",
            ));
        }
        if !key.is_empty() && !requests.contains(&Capability::Env(key)) {
            return Err(refused("List the api_key_env of a provider in env."));
        }
        providers.insert(id.clone(), provider);
    }
    Ok(providers)
}

fn requests(descriptor: &Value) -> Result<BTreeSet<Capability>, InputError> {
    let Some(Value::List(requests)) = descriptor.get("capabilities") else {
        return Err(invalid("descriptor-shape"));
    };
    let mut capabilities = BTreeSet::new();
    for request in requests {
        let Value::Variant { name, .. } = request else {
            return Err(invalid("extension-capability"));
        };
        let capability = Capability::parse(name).ok_or_else(|| invalid("extension-capability"))?;
        if !capabilities.insert(capability) {
            return Err(invalid("duplicate-capability"));
        }
    }
    for (field, kind) in [("hosts", "net"), ("env", "env"), ("programs", "run")] {
        for scope in text_list(descriptor.get(field)).unwrap_or_default() {
            let capability = Capability::parse(&format!("{kind}:{scope}")).ok_or_else(|| {
                let mut failure = invalid("extension-capability");
                failure.hint = Some(
                    "`hosts` takes host names without a port or path, `env` variable names, \
                     and `programs` names on the PATH or full paths.",
                );
                failure
            })?;
            capabilities.insert(capability);
        }
    }
    Ok(capabilities)
}

/// Read the declared settings fields from the descriptor. The field
/// names and their kinds stay literal, so the host can validate values
/// before it hands them to the package.
fn settings_shape(descriptor: &Value) -> Result<BTreeMap<String, SettingField>, InputError> {
    let Some(Value::Map(entries)) = descriptor.get("settings") else {
        return Ok(BTreeMap::new());
    };
    let mut settings = BTreeMap::new();
    for (name, value) in entries {
        let Value::Struct { fields, .. } = value else {
            return Err(invalid("descriptor-settings"));
        };
        let kind = match fields.iter().find(|(key, _)| key == "kind") {
            Some((_, Value::Str(kind))) => kind.clone(),
            _ => return Err(invalid("descriptor-setting-kind")),
        };
        let mut values = Vec::new();
        for (key, value) in fields {
            if key != "values" {
                continue;
            }
            let Value::List(list) = value else {
                return Err(invalid("descriptor-setting-choice"));
            };
            for item in list {
                match item {
                    Value::Str(text) => values.push(text.clone()),
                    _ => return Err(invalid("descriptor-setting-choice")),
                }
            }
        }
        let kind = match kind.as_str() {
            "bool" => SettingKind::Bool,
            "int" => SettingKind::Int,
            "float" => SettingKind::Float,
            "string" => SettingKind::Str,
            "choice" => {
                if values.is_empty() {
                    return Err(invalid("descriptor-setting-choice"));
                }
                SettingKind::Choice
            }
            _ => return Err(invalid("descriptor-setting-kind")),
        };
        settings.insert(name.clone(), SettingField { kind, values });
    }
    Ok(settings)
}

/// The input domain one entry block's handler takes, read from the
/// block kind and its `run` attribute. The capability the signature
/// lookup uses never grants anything: timer and projection handlers
/// pass address and signature checks alone, like every other
/// grant-free surface.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HandlerDomain {
    /// Unrefined text.
    Text,
    /// The tagged event input.
    Event,
    /// The number of runs so far.
    Count,
}

impl HandlerDomain {
    /// The input type the compiler-resolved function must take.
    fn input(self) -> &'static str {
        match self {
            Self::Text => "Str",
            Self::Event => "HookInput",
            Self::Count => "Int",
        }
    }
}

/// Keep registrations literal. Computed maps, loops and merge strengths
/// could otherwise hide duplicate names before the host sees the result.
fn entry_handlers(text: &str, file: usize) -> Result<Vec<(Span, HandlerDomain)>, InputError> {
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
            Item::Stmt(Stmt::Attr(attr)) => (direct(attr, "on_finish"), HandlerDomain::Count),
            Item::Stmt(Stmt::Block(block))
                if matches!(
                    block.kind().map(stav::SyntaxToken::text),
                    Some(
                        "command"
                            | "hook"
                            | "transform"
                            | "completion"
                            | "guard"
                            | "projection"
                            | "timer"
                            | "tool",
                    )
                ) && match block.label() {
                    Some(Key::Name(_)) => true,
                    // A projection targets a block kind, which a host
                    // may name beyond identifier characters.
                    Some(Key::Str(_)) => {
                        block.kind().map(stav::SyntaxToken::text) == Some("projection")
                    }
                    _ => false,
                } =>
            {
                let kind = block
                    .kind()
                    .map(stav::SyntaxToken::text)
                    .unwrap_or_default();
                let mut fields = block.body().ok_or_else(invalid)?.statements();
                let Some(Stmt::Attr(attr)) = fields.next() else {
                    return Err(invalid());
                };
                if fields.next().is_some() {
                    return Err(invalid());
                }
                let text = direct(attr, "run").map(|span| (span, HandlerDomain::Text));
                let domain = text.or_else(|| {
                    let span = direct(attr, "run_event").filter(|_| kind == "hook")?;
                    Some((span, HandlerDomain::Event))
                });
                let (span, domain) = domain.ok_or_else(invalid)?;
                (Some(span), domain)
            }
            _ => return Err(invalid()),
        };
        handlers.push((handler.0.ok_or_else(invalid)?, handler.1));
    }
    Ok(handlers)
}

/// The handler value of one entry hook block and whether its
/// attribute takes the tagged input domain. An absent block
/// attribute evaluates to `none`, so exactly one of `run` and
/// `run_event` must be a value.
fn hook_entry_domain(hook: &Value) -> Result<(&Value, bool), InputError> {
    let set = |key: &str| match hook.get(key) {
        Some(Value::None) | None => None,
        Some(value) => Some(value),
    };
    match (set("run"), set("run_event")) {
        (Some(run), None) => Ok((run, false)),
        (None, Some(run)) => Ok((run, true)),
        _ => Err(invalid("declaration-hook")),
    }
}

fn definition(checked: &Checked, node: SyntaxNode<'_>) -> Option<SourceSpan> {
    checked.describe(node)?.definition
}

/// The text of a Str field.
fn text(value: Option<&Value>) -> Option<&str> {
    match value {
        Some(Value::Str(text)) => Some(text),
        _ => None,
    }
}

/// The texts of a List<Str> field.
fn text_list(value: Option<&Value>) -> Option<Vec<String>> {
    let Some(Value::List(items)) = value else {
        return None;
    };
    items
        .iter()
        .map(|item| match item {
            Value::Str(text) => Ok(text.clone()),
            _ => Err(invalid("declaration-list")),
        })
        .collect::<Result<_, _>>()
        .ok()
}

/// The typed arguments of a List<Arg> field. A choice argument carries
/// its values here; the registry check refuses an empty list.
fn args(value: Option<&Value>) -> Option<Vec<crate::registry::ArgSpec>> {
    let Some(Value::List(items)) = value else {
        return None;
    };
    let mut out = Vec::new();
    for item in items {
        let name = text(item.get("name"))?.to_owned();
        let kind = crate::registry::ArgKind::parse(text(item.get("kind"))?)?;
        let values = text_list(item.get("values"))?;
        let optional = matches!(item.get("optional"), Some(Value::Bool(true)));
        out.push(crate::registry::ArgSpec {
            name,
            kind,
            values,
            optional,
        });
    }
    Some(out)
}

/// The mode of a declared binding: the host letters and their full words.
/// The descriptor default is the word `global`.
fn mode_declared(name: &str) -> Option<kage_core::keymap::Mode> {
    match name {
        "normal" => Some(kage_core::keymap::Mode::Normal),
        "buffer" => Some(kage_core::keymap::Mode::Buffer),
        "insert" => Some(kage_core::keymap::Mode::Insert),
        "visual" => Some(kage_core::keymap::Mode::Visual),
        "global" => Some(kage_core::keymap::Mode::Global),
        name => kage_core::keymap::Mode::parse(name),
    }
}

/// One declared binding, with exactly one rhs.
fn binding_decl(value: &Value) -> Result<crate::registry::BindingDecl, InputError> {
    let lhs = text(value.get("lhs"))
        .ok_or_else(|| invalid("declaration-binding"))?
        .to_owned();
    let mode = text(value.get("mode"))
        .and_then(mode_declared)
        .ok_or_else(|| invalid("declaration-mode"))?;
    let client = text(value.get("client"))
        .and_then(crate::registry::ClientScope::parse)
        .ok_or_else(|| invalid("declaration-client"))?;
    let command = text(value.get("command")).unwrap_or_default();
    let action = text(value.get("action")).unwrap_or_default();
    let nop = matches!(value.get("nop"), Some(Value::Bool(true)));
    let remove = matches!(value.get("remove"), Some(Value::Bool(true)));
    let set = [
        (!command.is_empty()).then(|| command.to_owned()),
        (!action.is_empty()).then(|| action.to_owned()),
        nop.then(|| "nop".to_owned()),
        remove.then(|| "remove".to_owned()),
    ];
    if set.iter().filter(|rhs| rhs.is_some()).count() != 1 {
        return Err(invalid("declaration-rhs"));
    }
    // A count of 0 means unset, like an absent count; Scroll then
    // refuses the declaration as a missing count.
    let count = match value.get("count") {
        Some(Value::Int(count)) if *count != 0 => Some(*count),
        _ => None,
    };
    let rhs = match set {
        [Some(_), None, None, None] => crate::registry::RhsDecl::Command(command.to_owned()),
        [None, Some(_), None, None] => crate::registry::RhsDecl::Action {
            name: action.to_owned(),
            count,
        },
        [None, None, Some(_), None] => crate::registry::RhsDecl::Nop,
        [None, None, None, Some(_)] => crate::registry::RhsDecl::Remove,
        _ => return Err(invalid("declaration-rhs")),
    };
    Ok(crate::registry::BindingDecl {
        lhs,
        mode,
        client,
        rhs,
    })
}

/// Check the exact function the compiler resolved, not a spelling match or
/// a trial invocation. Stav checks the nominal signature without refinements
/// but enforces input refinements at call time.
fn check_handler_domains(
    checked: &Checked,
    file: usize,
    handlers: &[(Span, HandlerDomain)],
) -> Result<(), InputError> {
    if handlers.is_empty() {
        return Ok(());
    }
    let root = checked
        .files()
        .find(|(_, name)| Path::new(name) == Path::new("input/init.stav"))
        .and_then(|(id, _)| checked.syntax(id))
        .ok_or_else(|| invalid("extension-entry"))?;
    for &(span, domain) in handlers {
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
        let expected = domain.input();
        if !full_domain(checked, ty, expected) {
            let mut error = InputError::new("handler-input-domain", 0, file, span.start);
            error.hint = Some(
                "Use an unrefined Str input, an Int for on_finish, or HookInput for \
                 run_event, directly or through a plain type alias.",
            );
            return Err(error);
        }
    }
    Ok(())
}

/// Walk every checked file for `emit` calls and refuse the ones the
/// host cannot deliver. The event name must be a plain string
/// literal, and it must be a known hook point or an event the
/// package's own descriptor declares, so a typo or an undeclared name
/// fails at check time instead of failing a delivery later.
fn check_emit_literals(
    checked: &Checked,
    declared: &BTreeMap<String, String>,
) -> Result<(), InputError> {
    let files: Vec<_> = checked.files().map(|(id, _)| id).collect();
    for id in files {
        let Some(root) = checked.syntax(id) else {
            continue;
        };
        for node in descendants(root) {
            if node.kind() != NodeKind::Call {
                continue;
            }
            let Some(call) = stav::ast::Call::cast(node) else {
                continue;
            };
            let Some(callee) = call.callee() else {
                continue;
            };
            if callee.syntax().text() != "emit" {
                continue;
            }
            let event = call
                .args()
                .and_then(|args| args.args().next())
                .and_then(stav::ast::Arg::value);
            let event = match event {
                Some(Expr::Str(string)) => string.value(),
                _ => None,
            };
            let Some(event) = event else {
                let mut failure = invalid("declaration-emit");
                failure.hint = Some(
                    "the event name must be a plain string literal, not an interpolated \
                     or computed value",
                );
                return Err(failure);
            };
            let known = crate::hooks::point_mode(&event) == Some(crate::hooks::HookMode::Observe);
            if !known && !declared.contains_key(&event) {
                let mut failure = invalid("declaration-emit");
                failure.hint = Some(
                    "the event is not a known hook point and this package declares no \
                     such event; add it to the descriptor's events map first",
                );
                return Err(failure);
            }
        }
    }
    Ok(())
}

/// Every node in `root`, depth first.
fn descendants(node: SyntaxNode<'_>) -> impl Iterator<Item = SyntaxNode<'_>> {
    let mut stack = vec![node];
    std::iter::from_fn(move || {
        let next = stack.pop()?;
        stack.extend(next.children());
        Some(next)
    })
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
            let address = Self::plain_handler(program, command.get("run"))?;
            if self.commands.insert(name.clone(), address).is_some() {
                return Err(invalid("duplicate-command"));
            }
        }
        for (mode, key) in [
            (crate::hooks::HookMode::Observe, "hooks"),
            (crate::hooks::HookMode::Transform, "transforms"),
            (crate::hooks::HookMode::Guard, "guards"),
        ] {
            let Some(Value::Map(entries)) = value.get(key) else {
                continue;
            };
            let mut checked = Vec::new();
            for (name, hook) in entries {
                if checked
                    .iter()
                    .any(|(seen, _): &(String, String)| seen == name)
                {
                    return Err(invalid("duplicate-hook"));
                }
                let (run, tagged) = hook_entry_domain(hook)?;
                let address = self.handler(program, Some(run), &Capability::HookEvents)?;
                if tagged {
                    self.tagged_hooks.insert(name.clone());
                }
                checked.push((name.clone(), address));
            }
            let addresses = self.hook_handlers.entry(mode).or_default();
            for (name, address) in checked {
                if addresses.insert(name.clone(), address).is_some() {
                    return Err(invalid("duplicate-hook"));
                }
            }
        }
        if let Some(Value::Map(entries)) = value.get("projections") {
            for (name, projection) in entries {
                if check_name(name).is_err() {
                    return Err(invalid("reserved-projection"));
                }
                let address = Self::plain_handler(program, projection.get("run"))?;
                if self
                    .projection_handlers
                    .insert(name.clone(), address)
                    .is_some()
                {
                    return Err(invalid("duplicate-projection"));
                }
            }
        }
        if let Some(Value::Map(entries)) = value.get("timers") {
            for (key, timer) in entries {
                if check_name(key).is_err() {
                    return Err(invalid("reserved-timer"));
                }
                let address = Self::plain_handler(program, timer.get("run"))?;
                if self.timers.insert(key.clone(), address).is_some() {
                    return Err(invalid("duplicate-timer"));
                }
            }
        }
        if let Some(Value::Map(entries)) = value.get("completions") {
            for (name, source) in entries {
                let address = self.handler(program, source.get("run"), &Capability::Context)?;
                self.completions.insert(name.clone(), address);
            }
        }
        if let Some(Value::Map(entries)) = value.get("tools") {
            for (name, tool) in entries {
                let address = Self::plain_handler(program, tool.get("run"))?;
                if self.tool_handlers.insert(name.clone(), address).is_some() {
                    return Err(invalid("duplicate-tool"));
                }
            }
        }
        if let Some(event) = value.get("on_finish")
            && !matches!(event, Value::None)
        {
            self.on_finish =
                Some(self.handler(program, Some(event), &Capability::SessionStatus)?);
        }
        Ok(())
    }

    /// Join the descriptor's data-only declarations with the entry
    /// handlers `handlers` already checked: command metadata must name a
    /// checked command, and a binding carries exactly one rhs.
    fn join_declarations(&mut self, descriptor: &Value) -> Result<(), InputError> {
        self.join_commands(descriptor)?;
        if let Some(Value::List(bindings)) = descriptor.get("keybindings") {
            for binding in bindings {
                self.declarations.bindings.push(binding_decl(binding)?);
            }
        }
        self.join_hooks(descriptor)?;
        self.resources = resources(descriptor, &self.capabilities)?;
        self.join_projections(descriptor)?;
        self.join_tools(descriptor)
    }

    /// Join the declared tools with the functions the entry names.
    fn join_tools(&mut self, descriptor: &Value) -> Result<(), InputError> {
        let undescribed = || {
            let mut failure = invalid("declaration-tool");
            failure.hint = Some(
                "Describe each tool block in kage.plugin.stav, and give each tool there a block.",
            );
            failure
        };
        let Some(Value::Map(declared)) = descriptor.get("tools") else {
            return Ok(());
        };
        if !declared.is_empty() && !self.capabilities.contains(&Capability::Tools) {
            let mut failure = invalid("declaration-tool-capability");
            failure.hint = Some("Declare the tools capability too.");
            return Err(failure);
        }
        for (name, meta) in declared {
            let Some(handler) = self.tool_handlers.get(name) else {
                return Err(undescribed());
            };
            self.tools.push(tool_decl(name, meta, handler.clone())?);
        }
        if self.tools.len() == self.tool_handlers.len() {
            return Ok(());
        }
        Err(undescribed())
    }

    /// Join the descriptor's command metadata with the checked command
    /// addresses: every descriptor command must name a checked one and
    /// every checked command must be described.
    fn join_commands(&mut self, descriptor: &Value) -> Result<(), InputError> {
        let mut meta = BTreeMap::new();
        if let Some(Value::Map(commands)) = descriptor.get("commands") {
            for (name, command) in commands {
                if !self.commands.contains_key(name) {
                    return Err(invalid("declaration-command"));
                }
                meta.insert(name.clone(), command);
            }
        }
        for name in self.commands.keys() {
            let meta = meta.get(name.as_str());
            let args = match meta.map(|meta| args(meta.get("args"))) {
                None => Vec::new(),
                Some(parsed) => parsed.ok_or_else(|| invalid("declaration-list"))?,
            };
            let replaces = meta.and_then(|meta| meta.get("replaces")) == Some(&Value::Bool(true));
            if replaces && crate::registry::PROTECTED_COMMANDS.contains(&name.as_str()) {
                let mut failure = invalid("declaration-command-protected");
                failure.hint = Some(
                    "No package replaces login, mcp, permission or quit, or their short names.",
                );
                return Err(failure);
            }
            self.declarations
                .commands
                .push(crate::registry::CommandDecl {
                    name: name.clone(),
                    description: meta
                        .and_then(|meta| text(meta.get("description")))
                        .unwrap_or_default()
                        .to_owned(),
                    aliases: meta
                        .and_then(|meta| text_list(meta.get("aliases")))
                        .unwrap_or_default(),
                    args,
                    replaces,
                });
        }
        Ok(())
    }

    /// Join the descriptor's declared events. A key is this package's
    /// owner, a colon and the local event name. Emits and subscriptions
    /// use the whole key, and owner names are unique per composition,
    /// so events of two packages never mix.
    fn join_events(&mut self, descriptor: &Value) -> Result<(), InputError> {
        if let Some(Value::Map(events)) = descriptor.get("events") {
            for (key, meta) in events {
                let Some((owner, local)) = key.split_once(':') else {
                    let mut failure = invalid("declaration-event");
                    failure.hint = Some("Name the event `owner:local` under this package's owner.");
                    return Err(failure);
                };
                if owner != self.owner {
                    let mut failure = invalid("declaration-event");
                    failure.hint = Some("Name the event under this package's own owner.");
                    return Err(failure);
                }
                if check_name(local).is_err() {
                    return Err(invalid("declaration-event"));
                }
                let Some(summary) = text(meta.get("summary")) else {
                    let mut failure = invalid("declaration-event");
                    failure.hint = Some("Give the event a string summary.");
                    return Err(failure);
                };
                self.events.insert(key.clone(), summary.to_owned());
            }
        }
        Ok(())
    }

    /// Join the descriptor's hook groups and hooks with the checked
    /// block addresses: a hook needs its event's mode address, a
    /// removal names the qualified id to drop. An event the catalog
    /// does not know is a custom event: any name is subscribable, the
    /// dispatch is observe, and because a custom payload is plain
    /// data the carrier cannot vouch for, subscribing needs the
    /// context grant.
    fn join_hooks(&mut self, descriptor: &Value) -> Result<(), InputError> {
        if let Some(Value::Map(groups)) = descriptor.get("hook_groups") {
            for (name, meta) in groups {
                self.hooks.groups.push(crate::hooks::HookGroupDecl {
                    name: name.clone(),
                    clear: !matches!(meta.get("clear"), Some(Value::Bool(false))),
                });
            }
        }
        if let Some(Value::Map(hooks)) = descriptor.get("hooks") {
            for (name, meta) in hooks {
                if matches!(meta.get("remove"), Some(Value::Bool(true))) {
                    self.hooks
                        .hooks
                        .push(crate::hooks::HookDecl::removal(name.clone()));
                    continue;
                }
                let Some(event) = text(meta.get("event")) else {
                    return Err(invalid("declaration-hook"));
                };
                let mode = crate::hooks::point_mode(event);
                let context_gated = crate::events::carries_context(event);
                let custom = mode.is_none();
                let mode = mode.unwrap_or(crate::hooks::HookMode::Observe);
                let Some(run) = self
                    .hook_handlers
                    .get(&mode)
                    .and_then(|addresses| addresses.get(name))
                else {
                    return Err(invalid("declaration-hook"));
                };
                if (context_gated || custom) && !self.capabilities.contains(&Capability::Context) {
                    let mut failure = invalid("declaration-hook-capability");
                    failure.hint = Some(if context_gated {
                        "the event carries conversation text, so declare the context \
                         capability too"
                    } else {
                        "the event is a custom event, so declare the context capability \
                         too"
                    });
                    return Err(failure);
                }
                let Value::Int(priority) = meta.get("priority").unwrap_or(&Value::Int(0)) else {
                    return Err(invalid("declaration-hook"));
                };
                let pattern = text(meta.get("pattern")).unwrap_or("*");
                let group = text(meta.get("group")).unwrap_or_default();
                self.hooks.hooks.push(crate::hooks::HookDecl {
                    name: name.clone(),
                    event: event.to_owned(),
                    handler: Some(run.clone()),
                    group: group.to_owned(),
                    pattern: pattern.to_owned(),
                    once: matches!(meta.get("once"), Some(Value::Bool(true))),
                    priority: *priority,
                    remove: false,
                });
            }
        }
        // The layer carries the events the package itself declares, so
        // a merge registers them even when its driver skips the
        // registry-level declaration.
        self.hooks.events = self.events.clone();
        Ok(())
    }

    /// Join the descriptor's declared projections with the checked
    /// block addresses: each key names a block kind the projection
    /// paints, and a projection reads block text, so it needs the
    /// context grant. One projection per kind per package: a later
    /// declaration replaces it, a removal drops it, and a removed or
    /// swept declaration restores the built-in body.
    fn join_projections(&mut self, descriptor: &Value) -> Result<(), InputError> {
        let Some(Value::Map(entries)) = descriptor.get("projections") else {
            return self.refuse_unjoined_projections();
        };
        for (kind, meta) in entries {
            if kind.is_empty() {
                let mut failure = invalid("declaration-projection");
                failure.hint = Some("the empty kind does not name a block kind");
                return Err(failure);
            }
            if matches!(meta.get("remove"), Some(Value::Bool(true))) {
                self.projections
                    .kinds
                    .push(crate::projections::ProjectionDecl::removal(kind.clone()));
                continue;
            }
            if !self.capabilities.contains(&Capability::Context) {
                let mut failure = invalid("declaration-projection-capability");
                failure.hint =
                    Some("a projection reads block text, so declare the context capability too");
                return Err(failure);
            }
            let Some(run) = self.projection_handlers.get(kind) else {
                return Err(invalid("declaration-projection"));
            };
            self.projections
                .kinds
                .push(crate::projections::ProjectionDecl {
                    kind: kind.clone(),
                    handler: Some(run.clone()),
                    exact_width: matches!(meta.get("exact_width"), Some(Value::Bool(true))),
                    remove: false,
                });
        }
        self.refuse_unjoined_projections()
    }

    /// Refuse an entry projection block whose kind the descriptor does
    /// not declare: the descriptor is the whole projection surface, so
    /// an entry-only declaration is the one a package cannot register.
    fn refuse_unjoined_projections(&self) -> Result<(), InputError> {
        if self
            .projection_handlers
            .keys()
            .any(|kind| !self.projections.kinds.iter().any(|decl| &decl.kind == kind))
        {
            let mut failure = invalid("declaration-projection");
            failure.hint = Some("the entry declares a projection the descriptor does not");
            return Err(failure);
        }
        Ok(())
    }

    /// Resolve an entry block address without a capability gate. The
    /// projection grant is checked when the descriptor joins it.
    fn plain_handler(program: &Program, address: Option<&Value>) -> Result<String, InputError> {
        let Some(Value::Str(address)) = address else {
            return Err(invalid("handler-address"));
        };
        let signature = Signature::new().param(Param::of::<String>());
        program
            .function_dyn(address, &signature)
            .map_err(|_| invalid("handler-signature"))?;
        Ok(address.clone())
    }

    /// The prelude's nominal `FnName` checks the exact return type. Stav
    /// cannot name a program-defined type in a host signature. Recheck the
    /// address and input against the prepared program, not a second load.
    fn handler(
        &self,
        program: &Program,
        address: Option<&Value>,
        required: &Capability,
    ) -> Result<String, InputError> {
        if !self.capabilities.contains(required) {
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
