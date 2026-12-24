//! The Stav adapter for the model catalog.
//!
//! [`read_artifact`] reads the published artifact, the Stav data
//! document the catalog producer writes beside the JSON bundle, and
//! [`providers`] converts it to exactly what [`source::parse`] reads
//! from the published JSON for the same data. On top of them,
//! [`refresh`] and [`refresh_if_changed`] run the dormant catalog
//! refresh: they write the Stav catalog cache, a `models.cache.stav`
//! document that also carries the three validator fields today's JSON
//! cache keeps in a separate `.etag` sidecar, and
//! [`catalog_cache_from_legacy`] turns today's JSON cache into that
//! shape for the explicit migration.
//!
//! Every path here is dormant: ordinary startup, the shipped refresh
//! command and the cache loader stay on the JSON cache, and none of
//! this touches the bundled snapshot.
//!
//! The read is strict. Any decode failure fails the whole read with a
//! located error, the way a JSON cache that is not an object fails the
//! whole parse today; no provider or model is ever skipped.

use std::collections::BTreeMap;
use std::path::Path;

use kage_core::{Efforts, Modalities, Modality, Reasoning, ReasoningField};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use stav::{
    Checked, Edition, Host, ImportRoot, Limits, MAX_SOURCE_LEN, MemoryLoader, RootSpec, Source,
    Value,
};

use super::source::{self, SUPPORTED_PROVIDERS, SourceModel, SourceProvider};
use super::{Refreshed, digest, hex};

/// The types of the published artifact and of the Stav catalog cache.
///
/// The artifact types mirror the producer's declaration, and the
/// refinements are byte-equal to it, so a document the producer writes
/// checks against this schema. The two roots at the end are the Stav
/// catalog cache: the catalog models record plus the validator fields
/// the JSON cache keeps in a `.etag` sidecar, and the providers record
/// alone, whose rendering the cache digest covers.
const SCHEMA: &str = r#"
type Text = Str where nonEmpty
type Tokens = Int where 0..
type BudgetTokens = Int where 0..=4294967295
type Price = Float where 0..
type EffortName = Str where matches(r"none|minimal|low|medium|high|xhigh|max")
type PublishedDate = Str where matches(r"[0-9]{4}-(0[1-9]|1[0-2])(-(0[1-9]|[12][0-9]|3[01]))?")
type Modality = text | image | pdf | audio | video
type ReasoningField = reasoning_content | reasoning_details

struct Budget {
  min: Option<BudgetTokens>
  max: Option<BudgetTokens>
}

struct Cost {
  input: Price
  output: Price
  cache_read: Option<Price>
  cache_write: Option<Price>
}

struct Model {
  id: Text
  name: Option<Text>
  context: Option<Tokens>
  input_limit: Option<Tokens>
  output: Option<Tokens>
  input: Set<Modality> = []
  produces: Set<Modality> = []
  thinks: Bool = false
  efforts: List<EffortName> = []
  toggle: Bool = false
  budget: Option<Budget>
  release_date: Option<PublishedDate>
  interleaved: Option<ReasoningField>
  cost: Option<Cost>
}

struct CatalogProvider {
  name: Text
  api: Option<Text>
  models: List<Model>
}

struct Catalog {
  version: Int
  providers: Map<Str, CatalogProvider>
}

struct CatalogCache {
  version: Int
  validator: Str = ""
  digest: Str = ""
  url: Str = ""
  providers: Map<Str, CatalogProvider>
}

struct CatalogRecord {
  providers: Map<Str, CatalogProvider>
}
"#;

/// The root struct of the published artifact.
const CATALOG: &str = "Catalog";

/// The root struct of the Stav catalog cache.
const CACHE: &str = "CatalogCache";

/// The root struct of a providers record alone, the form the cache
/// digest covers.
const RECORD: &str = "CatalogRecord";

/// The schema version [`render_catalog`] writes into an artifact and
/// the newest one [`read_artifact`] and [`read_cache`] read. A document
/// may be older; a newer one is refused, because this reader cannot
/// know what its types mean.
pub const CATALOG_SCHEMA_VERSION: i64 = 1;

/// How much of an offending line an error quotes.
const QUOTED_CHARS: usize = 120;

/// The artifact as decoded: its schema version and every provider, by
/// catalog key.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Artifact {
    /// The schema version the artifact was written with.
    pub version: i64,
    /// Every provider of the artifact, by catalog key.
    pub providers: BTreeMap<String, ArtifactProvider>,
}

/// One provider of the artifact, as decoded.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ArtifactProvider {
    /// Display name.
    pub name: String,
    /// Documented API endpoint, for reference only: no field of the
    /// artifact sets a request destination, so the endpoints kage talks
    /// to stay the ones its own provider impls carry.
    pub api: Option<String>,
    /// The provider's models.
    pub models: Vec<ArtifactModel>,
}

/// One model of the artifact, as decoded. Every model carries tool
/// calling: the producer publishes only models that have it, which is
/// the tool-call filter of the JSON parser answered at the source.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ArtifactModel {
    /// Provider-scoped model id.
    pub id: String,
    /// Display name, absent when it is the id.
    pub name: Option<String>,
    /// Context window in tokens.
    pub context: Option<u64>,
    /// Largest prompt in tokens.
    pub input_limit: Option<u64>,
    /// Maximum output tokens per turn.
    pub output: Option<u64>,
    /// Modalities the model accepts.
    pub input: Vec<Modality>,
    /// Modalities the model produces.
    pub produces: Vec<Modality>,
    /// Whether the model thinks at all.
    pub thinks: bool,
    /// Effort values the model accepts, lowest first.
    pub efforts: Vec<kage_core::Effort>,
    /// Whether the model can switch thinking off.
    pub toggle: bool,
    /// The token budget a model takes instead of an effort level.
    pub budget: Option<ArtifactBudget>,
    /// Release date, when one is published.
    pub release_date: Option<String>,
    /// The field the model reads its reasoning back from.
    pub interleaved: Option<ReasoningField>,
    /// Per-million-token prices in USD.
    pub cost: Option<ArtifactCost>,
}

/// A token-budget thinking range, for a model that takes no effort
/// level.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ArtifactBudget {
    /// Smallest budget in tokens.
    pub min: Option<u32>,
    /// Largest budget in tokens.
    pub max: Option<u32>,
}

/// Per-million-token prices in USD.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ArtifactCost {
    /// Price per million input tokens.
    pub input: f64,
    /// Price per million output tokens.
    pub output: f64,
    /// Price per million cache-read tokens.
    pub cache_read: Option<f64>,
    /// Price per million cache-write tokens.
    pub cache_write: Option<f64>,
}

/// The Stav catalog cache as decoded: the catalog models record and the
/// validator fields, all in one document.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct CacheDocument {
    /// The schema version the cache was written with.
    pub version: i64,
    /// The entity tag the source served the catalog with, empty when
    /// none was recorded.
    pub validator: String,
    /// Digest of the providers record as this writer renders it, so a
    /// replaced record is told from the one written with the validator.
    pub digest: String,
    /// The URL the catalog was read from, empty when none was recorded.
    pub url: String,
    /// The catalog models record, by catalog key.
    pub providers: BTreeMap<String, ArtifactProvider>,
}

/// Read the published artifact.
///
/// The artifact is data only: comments, names, functions and imports
/// are refused, and nothing in it names a request destination. Its
/// version may be older than [`CATALOG_SCHEMA_VERSION`], never newer.
///
/// # Errors
///
/// The text is larger than a Stav source file may be, is not plain
/// data, does not fit the schema, or carries a schema version newer
/// than this reader reads. One malformed entry fails the whole read:
/// nothing is skipped. The message gives the line and the column.
pub fn read_artifact(text: &str) -> Result<Artifact, String> {
    let artifact: Artifact = bounded_read(CATALOG, text)?;
    if artifact.version > CATALOG_SCHEMA_VERSION {
        return Err(format!(
            "the artifact carries schema version {}, newer than {} which this reader reads",
            artifact.version, CATALOG_SCHEMA_VERSION
        ));
    }
    Ok(artifact)
}

/// Read the Stav catalog cache.
///
/// Strict like [`read_artifact`]: one malformed entry fails the whole
/// read.
///
/// # Errors
///
/// As [`read_artifact`].
pub fn read_cache(text: &str) -> Result<CacheDocument, String> {
    let cache: CacheDocument = bounded_read(CACHE, text)?;
    if cache.version > CATALOG_SCHEMA_VERSION {
        return Err(format!(
            "the cache carries schema version {}, newer than {} which this reader reads",
            cache.version, CATALOG_SCHEMA_VERSION
        ));
    }
    Ok(cache)
}

/// `text` decoded into `T` under the schema root `root`, refused past
/// the Stav source size bound and located on failure.
fn bounded_read<T: DeserializeOwned>(root: &str, text: &str) -> Result<T, String> {
    if text.len() > MAX_SOURCE_LEN {
        return Err(format!("the document exceeds {MAX_SOURCE_LEN} bytes"));
    }
    let reader = schema(root)?
        .data_reader(Edition::FIRST)
        .map_err(|e| format!("catalog schema: {e}"))?;
    reader
        .read(text)
        .map_err(|e| located(text, e.span().range().start, e.message()))
}

/// The checked schema of `root`. The host serves no files, functions or
/// modules, and the program has no entries.
fn schema(root: &str) -> Result<Checked, String> {
    let mut host = Host::new(MemoryLoader::new());
    host.prelude.push(Source::new("schema.stav", SCHEMA));
    let spec = RootSpec::new(root, Vec::new(), vec![ImportRoot::new("catalog")]);
    stav::check(&host, &spec).map_err(|e| format!("catalog schema: {e}"))
}

/// `message` with its line, its column and the line it is about.
fn located(text: &str, offset: usize, message: &str) -> String {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &text[..offset];
    let line = before.matches('\n').count() + 1;
    let start = before.rfind('\n').map_or(0, |at| at + 1);
    let column = before[start..].chars().count() + 1;
    let quoted: String = text[start..]
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .chars()
        .take(QUOTED_CHARS)
        .collect();
    format!("line {line}, column {column}: {message} in `{quoted}`")
}

/// The supported providers of `artifact`, in [`SUPPORTED_PROVIDERS`]
/// order: what [`source::parse`] produces from the published JSON for
/// the same data.
///
/// Providers the artifact lacks are left out, and so are the ones
/// outside kage's supported set. Every model is kept and sorted by id:
/// the tool-call filter of the JSON parser is answered at the source,
/// where the producer publishes only tool-calling models, and the read
/// is strict, so no model is skipped here.
///
/// The reasoning values are the JSON parser's view, not the artifact's:
/// the parser folds a budget's bounds to the open form `{min: 0,
/// max: none}` because the published JSON carries them in a nested
/// `bounds` object the parser does not read, and it forces the toggle
/// on for a budget model on the anthropic endpoint, because Anthropic
/// runs a budget model without thinking when the request leaves
/// `thinking` out. The artifact carries the true bounds; this
/// conversion folds them the same way, so a Stav cache and a JSON cache
/// hold exactly the same models with no behavior change.
#[must_use]
pub fn providers(artifact: &Artifact) -> Vec<SourceProvider> {
    SUPPORTED_PROVIDERS
        .iter()
        .filter_map(|map| {
            let raw = artifact.providers.get(map.api_id)?;
            Some(provider(map, raw))
        })
        .collect()
}

fn provider(map: &source::ProviderMap, raw: &ArtifactProvider) -> SourceProvider {
    let mut models: Vec<SourceModel> = raw.models.iter().map(|m| model(m, map.api_id)).collect();
    models.sort_by(|a, b| a.id.cmp(&b.id));
    SourceProvider {
        id: map.kage_id.to_owned(),
        name: raw.name.clone(),
        api: raw.api.clone(),
        models,
    }
}

fn model(entry: &ArtifactModel, api_id: &str) -> SourceModel {
    let reasoning = if !entry.thinks {
        Reasoning::None
    } else if entry.budget.is_some() {
        // A budget wins over efforts, and efforts over a bare toggle,
        // because a budget works on every model that lists one.
        Reasoning::Budget {
            min: 0,
            max: None,
            toggle: entry.toggle || api_id == "anthropic",
        }
    } else if !entry.efforts.is_empty() {
        Reasoning::Effort {
            efforts: Efforts::of(&entry.efforts),
            toggle: entry.toggle,
        }
    } else if entry.toggle {
        Reasoning::Toggle
    } else {
        Reasoning::Fixed
    };
    SourceModel {
        id: entry.id.clone(),
        name: entry.name.clone().unwrap_or_else(|| entry.id.clone()),
        context: entry.context,
        input_limit: entry.input_limit,
        output: entry.output,
        reasoning,
        input: Modalities::of(&entry.input),
        produces: Modalities::of(&entry.produces),
        interleaved: entry.interleaved,
        release_date: entry.release_date.clone(),
        cost: entry.cost.clone().map(|c| kage_core::ModelCost {
            input: c.input,
            output: c.output,
            cache_read: c.cache_read,
            cache_write: c.cache_write,
        }),
    }
}

/// Render `providers` as the published artifact, the document
/// [`read_artifact`] reads.
///
/// Providers go under their catalog key in key order, so one catalog
/// always renders to the same bytes. This is the staging form of the
/// dormant paths and of the fixture the offline checks read.
///
/// # Errors
///
/// A value does not fit the schema. The message names the provider.
pub fn render_catalog(version: i64, providers: &[SourceProvider]) -> Result<String, String> {
    let (map, _) = source_map(providers)?;
    document(
        CATALOG,
        &[("version", Value::Int(version)), ("providers", map)],
    )
}

/// Render the Stav catalog cache holding `providers`, the validator
/// fields of `url` and `etag`, and the digest of the record.
///
/// The document is what [`read_cache`] reads, what the dormant refresh
/// writes instead of a cache body plus a `.etag` sidecar, and what
/// [`catalog_cache_from_legacy`] produces from today's JSON cache.
///
/// # Errors
///
/// A value does not fit the schema. The message names the provider.
pub fn render_cache(
    providers: &[SourceProvider],
    url: &str,
    etag: Option<&str>,
) -> Result<String, String> {
    let (map, digest) = source_map(providers)?;
    document(
        CACHE,
        &[
            ("version", Value::Int(CATALOG_SCHEMA_VERSION)),
            ("validator", Value::Str(etag.unwrap_or_default().to_owned())),
            ("digest", Value::Str(digest)),
            ("url", Value::Str(url.to_owned())),
            ("providers", map),
        ],
    )
}

/// The providers of a source catalog as the sorted map an artifact or
/// cache document carries, together with the digest of that record: the
/// same record always renders to the same bytes, so a record that was
/// replaced is told from the one written with the validator.
fn source_map(providers: &[SourceProvider]) -> Result<(Value, String), String> {
    let mut entries: Vec<(String, Value)> = Vec::with_capacity(providers.len());
    for provider in providers {
        let key = SUPPORTED_PROVIDERS
            .iter()
            .find(|map| map.kage_id == provider.id)
            .map_or(provider.id.as_str(), |map| map.api_id);
        let models = provider
            .models
            .iter()
            .map(source_model_value)
            .collect::<Result<Vec<_>, String>>()
            .map_err(|e| format!("provider '{}': {e}", provider.id))?;
        entries.push((
            key.to_owned(),
            record(
                "CatalogProvider",
                vec![
                    ("name", text_value(&provider.name)),
                    ("api", optional(provider.api.as_deref(), text_value)),
                    ("models", Value::List(models)),
                ],
            ),
        ));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let map = Value::Map(entries);
    let digest = record_digest(&map)?;
    Ok((map, digest))
}

/// The digest of a providers record: its canonical rendering as a
/// `CatalogRecord` document, hashed.
fn record_digest(providers: &Value) -> Result<String, String> {
    let text = schema(RECORD)?
        .render_stav(
            Path::new("catalog/record.stav"),
            &record(RECORD, vec![("providers", providers.clone())]),
            &Limits::default(),
            Edition::FIRST,
        )
        .map_err(|e| e.to_string())?;
    Ok(super::hex(&super::digest(text.as_bytes())))
}

/// The document text of root `root` holding `fields`.
fn document(root: &str, fields: &[(&str, Value)]) -> Result<String, String> {
    schema(root)?
        .render_stav(
            Path::new("catalog/document.stav"),
            &record(root, fields.to_vec()),
            &Limits::default(),
            Edition::FIRST,
        )
        .map_err(|e| e.to_string())
}

/// One model of a source provider as the artifact carries it: the JSON
/// parser's view, with the budget bounds the parser folds and the
/// toggle it forces already in their folded shape.
fn source_model_value(m: &SourceModel) -> Result<Value, String> {
    let (thinks, toggle, efforts, budget) = match m.reasoning {
        // `Unknown` only arises from a hand-written catalog entry; a
        // model the catalog lists either thinks or does not.
        Reasoning::None | Reasoning::Unknown => (false, false, Vec::new(), None),
        Reasoning::Fixed => (true, false, Vec::new(), None),
        Reasoning::Toggle => (true, true, Vec::new(), None),
        Reasoning::Effort { efforts, toggle } => (
            true,
            toggle,
            efforts
                .iter()
                .map(|e| text_value(e.as_str()))
                .collect::<Vec<_>>(),
            None,
        ),
        Reasoning::Budget { min, max, toggle } => (
            true,
            toggle,
            Vec::new(),
            Some(record(
                "Budget",
                vec![
                    ("min", Value::Int(i64::from(min))),
                    ("max", optional(max.map(i64::from), Value::Int)),
                ],
            )),
        ),
    };
    Ok(record(
        "Model",
        vec![
            ("id", text_value(&m.id)),
            (
                "name",
                optional((m.name != m.id).then_some(m.name.as_str()), text_value),
            ),
            ("context", tokens_value(m.context)?),
            ("input_limit", tokens_value(m.input_limit)?),
            ("output", tokens_value(m.output)?),
            ("input", modalities_value(m.input)),
            ("produces", modalities_value(m.produces)),
            ("thinks", Value::Bool(thinks)),
            ("efforts", Value::List(efforts)),
            ("toggle", Value::Bool(toggle)),
            ("budget", budget.unwrap_or(Value::None)),
            (
                "release_date",
                optional(m.release_date.as_deref(), text_value),
            ),
            (
                "interleaved",
                optional(m.interleaved, |field| {
                    variant("ReasoningField", field.as_str())
                }),
            ),
            ("cost", optional(m.cost, cost_value)),
        ],
    ))
}

/// One provider of a decoded document as the record the artifact and
/// cache documents carry it under.
fn artifact_record(key: &str, provider: &ArtifactProvider) -> Result<Value, String> {
    let models = provider
        .models
        .iter()
        .map(artifact_model_value)
        .collect::<Result<Vec<_>, String>>()
        .map_err(|e| format!("provider '{key}': {e}"))?;
    Ok(record(
        "CatalogProvider",
        vec![
            ("name", text_value(&provider.name)),
            ("api", optional(provider.api.as_deref(), text_value)),
            ("models", Value::List(models)),
        ],
    ))
}

/// One model of a decoded document as the artifact document carries it.
fn artifact_model_value(entry: &ArtifactModel) -> Result<Value, String> {
    Ok(record(
        "Model",
        vec![
            ("id", text_value(&entry.id)),
            ("name", optional(entry.name.as_deref(), text_value)),
            ("context", tokens_value(entry.context)?),
            ("input_limit", tokens_value(entry.input_limit)?),
            ("output", tokens_value(entry.output)?),
            ("input", modalities_value(Modalities::of(&entry.input))),
            (
                "produces",
                modalities_value(Modalities::of(&entry.produces)),
            ),
            ("thinks", Value::Bool(entry.thinks)),
            (
                "efforts",
                Value::List(
                    entry
                        .efforts
                        .iter()
                        .map(|e| text_value(e.as_str()))
                        .collect(),
                ),
            ),
            ("toggle", Value::Bool(entry.toggle)),
            (
                "budget",
                optional(entry.budget.clone(), |budget| {
                    record(
                        "Budget",
                        vec![
                            ("min", optional(budget.min.map(i64::from), Value::Int)),
                            ("max", optional(budget.max.map(i64::from), Value::Int)),
                        ],
                    )
                }),
            ),
            (
                "release_date",
                optional(entry.release_date.as_deref(), text_value),
            ),
            (
                "interleaved",
                optional(entry.interleaved, |field| {
                    variant("ReasoningField", field.as_str())
                }),
            ),
            ("cost", optional(entry.cost.clone(), cost_value)),
        ],
    ))
}

fn cost_value(cost: impl Into<CostValue>) -> Value {
    let cost = cost.into();
    record(
        "Cost",
        vec![
            ("input", Value::Float(cost.input)),
            ("output", Value::Float(cost.output)),
            ("cache_read", optional(cost.cache_read, Value::Float)),
            ("cache_write", optional(cost.cache_write, Value::Float)),
        ],
    )
}

/// The price fields [`cost_value`] renders, from either cost type.
struct CostValue {
    input: f64,
    output: f64,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
}

impl From<kage_core::ModelCost> for CostValue {
    fn from(cost: kage_core::ModelCost) -> Self {
        Self {
            input: cost.input,
            output: cost.output,
            cache_read: cost.cache_read,
            cache_write: cost.cache_write,
        }
    }
}

impl From<ArtifactCost> for CostValue {
    fn from(cost: ArtifactCost) -> Self {
        Self {
            input: cost.input,
            output: cost.output,
            cache_read: cost.cache_read,
            cache_write: cost.cache_write,
        }
    }
}

fn tokens_value(tokens: Option<u64>) -> Result<Value, String> {
    tokens.map_or(Ok(Value::None), |tokens| {
        i64::try_from(tokens)
            .map(Value::Int)
            .map_err(|_| format!("{tokens} tokens do not fit a 64-bit integer"))
    })
}

fn modalities_value(kinds: Modalities) -> Value {
    Value::Set(
        kinds
            .iter()
            .map(|kind| variant("Modality", kind.as_str()))
            .collect(),
    )
}

fn text_value(text: &str) -> Value {
    Value::Str(text.to_owned())
}

fn variant(ty: &str, name: &str) -> Value {
    Value::Variant {
        ty: ty.to_owned(),
        name: name.to_owned(),
        fields: None,
    }
}

fn optional<T>(value: Option<T>, convert: impl FnOnce(T) -> Value) -> Value {
    value.map_or(Value::None, convert)
}

fn record(name: &str, fields: Vec<(&str, Value)>) -> Value {
    Value::Struct {
        name: name.to_owned(),
        fields: fields
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    }
}

/// Load the Stav catalog cache at `path`: the supported providers of
/// its record, the same shape [`source::parse`] produces.
///
/// # Errors
///
/// The file cannot be read, or [`read_cache`] refuses it.
pub fn load_cache(path: &Path) -> Result<Vec<SourceProvider>, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let cache = read_cache(&text)?;
    Ok(providers(&Artifact {
        version: cache.version,
        providers: cache.providers,
    }))
}

/// Read the catalog at `url` as the published artifact, check it
/// converts to at least one of kage's providers, and write the Stav
/// catalog cache to `dest`, replacing it atomically. A `file://` URL
/// reads a local file, which is how a rehearsal run or a test stages an
/// artifact. Returns the number of models kage's providers expose.
///
/// No validator file is written beside `dest`: the entity tag, its
/// digest and the source URL travel inside the document.
///
/// # Errors
///
/// The download fails, the body exceeds the fetch limit,
/// [`read_artifact`] refuses it, it names none of kage's providers, or
/// `dest` cannot be written.
pub fn refresh(url: &str, dest: &Path) -> Result<usize, String> {
    let (body, etag) = super::fetch(url, None)?.ok_or("the catalog server answered 304 unasked")?;
    store(url, &body, etag.as_deref(), dest)
}

/// [`refresh`], asking the server for the catalog only when it differs
/// from the one cached at `dest`, by the validator stored inside the
/// document. The validator is only used while the cache is the record
/// `url` served with it. An unchanged catalog keeps its file, whose
/// modification time is set to now so the next check counts from this
/// one.
///
/// # Errors
///
/// As [`refresh`], and when the unchanged cache cannot be touched.
pub fn refresh_if_changed(url: &str, dest: &Path) -> Result<Refreshed, String> {
    if let Some((body, etag)) = super::fetch(url, cached_validator(url, dest).as_deref())? {
        return store(url, &body, etag.as_deref(), dest).map(Refreshed::Changed);
    }
    std::fs::File::options()
        .write(true)
        .open(dest)
        .and_then(|file| file.set_modified(std::time::SystemTime::now()))
        .map_err(|e| format!("touch {}: {e}", dest.display()))?;
    Ok(Refreshed::Unchanged)
}

/// The entity tag `url` served the cache at `dest` with, when the
/// document records one for this very record from this very URL: a
/// record another process or a hand edit replaced, or one another
/// source served, is fetched whole.
fn cached_validator(url: &str, dest: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dest).ok()?;
    let cache = read_cache(&text).ok()?;
    let rendered = record_digest(&Value::Map(
        cache
            .providers
            .iter()
            .map(|(key, provider)| {
                artifact_record(key, provider).map(|record| (key.clone(), record))
            })
            .collect::<Result<Vec<_>, _>>()
            .ok()?,
    ))
    .ok()?;
    (cache.digest == rendered && cache.url == url && !cache.validator.is_empty())
        .then_some(cache.validator)
}

/// Checks `body`, served by `url`, reads as the artifact and converts
/// to at least one of kage's providers, writes the Stav catalog cache
/// to `dest`, and returns how many models those providers expose.
fn store(url: &str, body: &str, etag: Option<&str>, dest: &Path) -> Result<usize, String> {
    let artifact = read_artifact(body)?;
    let providers = providers(&artifact);
    if providers.is_empty() {
        return Err("catalog has none of kage's providers".to_owned());
    }
    let count: usize = providers.iter().map(|p| p.models.len()).sum();
    let text = render_cache(&providers, url, etag)?;
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    kage_core::fsutil::atomic_write(dest, text.as_bytes())
        .map_err(|e| format!("write {}: {e}", dest.display()))?;
    Ok(count)
}

/// Convert today's JSON catalog cache into the Stav catalog cache.
///
/// `body` is the cached catalog body, `sidecar` the content of the
/// `.etag` file beside it when one exists. The three validator fields
/// the sidecar carries (entity tag, body digest, source URL) move into
/// the document, so no validator file remains beside the Stav cache;
/// the digest field is recomputed over the converted record, which is
/// what the conditional request check covers it against.
///
/// The converted cache loads the same models: the body goes through the
/// same parser the JSON cache loader uses today. The legacy bytes are
/// not touched.
///
/// # Errors
///
/// `body` is not a catalog naming one of kage's providers, or `sidecar`
/// exists but is not the three-line record the JSON refresh writes.
pub fn catalog_cache_from_legacy(body: &str, sidecar: Option<&str>) -> Result<String, String> {
    let providers = source::parse(body)?;
    if providers.is_empty() {
        return Err("catalog has none of kage's providers".to_owned());
    }
    let validator = sidecar
        .map(validator_of)
        .transpose()?
        // The entity tag only counts for the body it was served with:
        // a body the record's digest does not cover converts with no
        // validator, the way the JSON check fetches such a cache whole.
        .filter(|v| v.digest == hex(&digest(body.as_bytes())));
    let etag = validator
        .as_ref()
        .filter(|v| !v.etag.is_empty())
        .map(|v| v.etag.as_str());
    let url = validator.as_ref().map_or("", |v| v.url.as_str());
    render_cache(&providers, url, etag)
}

/// The three lines of a `.etag` record: the entity tag, the digest of
/// the body it was served with, and the URL that served it.
fn validator_of(sidecar: &str) -> Result<Validator, String> {
    let mut lines = sidecar.lines();
    let (Some(validator), Some(of), Some(from)) = (lines.next(), lines.next(), lines.next()) else {
        return Err("the validator record does not hold its three lines".to_owned());
    };
    if lines.next().is_some() {
        return Err("the validator record holds more than its three lines".to_owned());
    }
    Ok(Validator {
        etag: validator.to_owned(),
        digest: of.to_owned(),
        url: from.to_owned(),
    })
}

/// The validator fields a converted cache carries.
#[derive(Default)]
struct Validator {
    etag: String,
    digest: String,
    url: String,
}

/// Convert the legacy JSON catalog cache at `legacy`, with its `.etag`
/// record beside it when one exists, into the Stav catalog cache at
/// `dest`.
///
/// The legacy bytes are never modified, and no validator file is
/// written beside `dest`. `dest` takes the modification time of
/// `legacy`, so a refresh that was not due before the conversion is not
/// due after it: a due check at a fixed clock gives the same answer
/// before and after.
///
/// # Errors
///
/// As [`catalog_cache_from_legacy`], and when a file cannot be read,
/// `dest` cannot be written, or the modification time cannot be
/// carried.
pub fn migrate_catalog_cache(legacy: &Path, dest: &Path) -> Result<(), String> {
    let body =
        std::fs::read_to_string(legacy).map_err(|e| format!("read {}: {e}", legacy.display()))?;
    let sidecar = std::fs::read_to_string(super::etag_path(legacy)).ok();
    let text = catalog_cache_from_legacy(&body, sidecar.as_deref())?;
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    kage_core::fsutil::atomic_write(dest, text.as_bytes())
        .map_err(|e| format!("write {}: {e}", dest.display()))?;
    let modified = std::fs::metadata(legacy)
        .and_then(|meta| meta.modified())
        .map_err(|e| format!("read {}: {e}", legacy.display()))?;
    std::fs::File::options()
        .write(true)
        .open(dest)
        .and_then(|file| file.set_modified(modified))
        .map_err(|e| format!("touch {}: {e}", dest.display()))?;
    Ok(())
}

#[cfg(test)]
mod rehearsal {
    //! The dormant refresh run in process, against staged artifacts and
    //! a local server, the way the shipped JSON refresh is rehearsed.

    use std::io::{Read as _, Write as _};
    use std::time::Duration;

    use super::*;

    fn artifact() -> String {
        render_catalog(
            CATALOG_SCHEMA_VERSION,
            &[SourceProvider {
                id: "anthropic".to_owned(),
                name: "Anthropic".to_owned(),
                api: None,
                models: vec![SourceModel {
                    id: "a".to_owned(),
                    name: "A".to_owned(),
                    context: Some(200_000),
                    input_limit: None,
                    output: Some(64_000),
                    reasoning: Reasoning::Budget {
                        min: 0,
                        max: None,
                        toggle: true,
                    },
                    input: Modalities::of(&[Modality::Text]),
                    produces: Modalities::of(&[]),
                    interleaved: None,
                    release_date: Some("2026-01-02".to_owned()),
                    cost: Some(kage_core::ModelCost {
                        input: 3.0,
                        output: 15.0,
                        cache_read: Some(0.3),
                        cache_write: None,
                    }),
                }],
            }],
        )
        .expect("the artifact renders")
    }

    fn staged(dir: &std::path::Path, text: &str) -> String {
        let path = dir.join("catalog.stav");
        std::fs::write(&path, text).expect("the artifact is staged");
        format!("file://{}", path.display())
    }

    /// Answers one request on `listener` with `status`, `headers` and
    /// `body`, returning the request it read.
    fn answer_once(
        listener: &std::net::TcpListener,
        status: &str,
        headers: &str,
        body: &str,
    ) -> String {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut byte = [0u8; 1];
        while !request.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() == 1 {
            request.push(byte[0]);
        }
        write!(
            stream,
            "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        String::from_utf8(request).unwrap()
    }

    #[test]
    fn refresh_reads_a_staged_artifact_and_writes_the_stav_cache() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("models.cache.stav");
        let url = staged(dir.path(), &artifact());
        let count = refresh(&url, &dest).expect("the refresh reads the artifact");
        assert_eq!(count, 1);
        let text = std::fs::read_to_string(&dest).unwrap();
        let cache = read_cache(&text).unwrap();
        assert_eq!(load_cache(&dest).unwrap()[0].models.len(), 1);
        assert_eq!(cache.validator, "", "a staged artifact carries no tag");
        assert_eq!(cache.url, url);
        assert_eq!(cache.digest.len(), 64, "the digest is sha-256 hex");
        assert!(
            !dest.with_file_name("models.cache.stav.etag").exists(),
            "no validator file remains"
        );
    }

    #[test]
    fn refresh_refuses_an_artifact_without_kages_providers() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("cache").join("models.cache.stav");
        let artifact = render_catalog(CATALOG_SCHEMA_VERSION, &[]).unwrap();
        let url = staged(dir.path(), &artifact);
        let err = refresh(&url, &dest).unwrap_err();
        assert!(err.contains("none of kage's providers"), "{err}");
        assert!(!dest.parent().unwrap().exists(), "nothing written");
    }

    #[test]
    fn an_unchanged_catalog_is_not_downloaded_again() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("models.cache.stav");
        let body = artifact();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let first = answer_once(&listener, "200 OK", "etag: \"v1\"\r\n", &body);
            let second = answer_once(&listener, "304 Not Modified", "", "");
            let third = answer_once(&listener, "200 OK", "etag: \"v1\"\r\n", &body);
            (first, second, third)
        });

        assert_eq!(refresh_if_changed(&url, &dest), Ok(Refreshed::Changed(1)));
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&dest)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(refresh_if_changed(&url, &dest), Ok(Refreshed::Unchanged));
        let touched = std::fs::metadata(&dest).unwrap().modified().unwrap();

        // A replaced record is told from the one written with the
        // validator: its digest no longer matches the record in the
        // document, so the next check fetches whole and writes the
        // document again, with the digest of the record it now holds.
        {
            let mut text = std::fs::read_to_string(&dest).unwrap();
            let key = text.find("digest").expect("the digest field");
            let open = text[key..].find('"').expect("the digest value") + key + 1;
            text.replace_range(open..open + 64, &"0".repeat(64));
            std::fs::write(&dest, &text).unwrap();
        }
        assert_eq!(
            refresh_if_changed(&url, &dest),
            Ok(Refreshed::Changed(1)),
            "a hand-edited cache is fetched whole"
        );

        let (first, second, third) = server.join().unwrap();
        assert!(!first.to_lowercase().contains("if-none-match"), "{first}");
        assert!(
            second.to_lowercase().contains("if-none-match: \"v1\""),
            "{second}"
        );
        assert!(
            !third.to_lowercase().contains("if-none-match"),
            "a record that is not the tagged one is fetched whole: {third}"
        );
        assert!(touched > old, "the check counts from now");
        assert!(
            cached_validator("http://elsewhere.example/", &dest).is_none(),
            "a validator never goes to another source"
        );
        assert!(cached_validator(&url, &dest).is_some());
    }

    #[test]
    fn a_changed_source_url_forces_a_full_fetch() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("models.cache.stav");
        let body = artifact();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/");
        let server = std::thread::spawn(move || {
            let first = answer_once(&listener, "200 OK", "etag: \"v1\"\r\n", &body);
            let second = answer_once(&listener, "200 OK", "etag: \"v2\"\r\n", &body);
            (first, second)
        });
        assert_eq!(refresh_if_changed(&url, &dest), Ok(Refreshed::Changed(1)));
        let elsewhere = format!("http://{addr}/mirror");
        assert_eq!(
            refresh_if_changed(&elsewhere, &dest),
            Ok(Refreshed::Changed(1)),
            "the same record from another source is fetched whole"
        );
        let (first, second) = server.join().unwrap();
        assert!(!first.to_lowercase().contains("if-none-match"), "{first}");
        assert!(!second.to_lowercase().contains("if-none-match"), "{second}");
    }

    #[test]
    fn a_failed_refresh_keeps_the_cached_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("models.cache.stav");
        let body = artifact();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let _ = answer_once(&listener, "200 OK", "etag: \"v1\"\r\n", &body);
            let _ = answer_once(&listener, "500 Internal Server Error", "", "no");
        });

        assert_eq!(refresh_if_changed(&url, &dest), Ok(Refreshed::Changed(1)));
        let cached = std::fs::read(&dest).unwrap();
        let modified = std::fs::metadata(&dest).unwrap().modified().unwrap();

        let error = refresh_if_changed(&url, &dest).unwrap_err();
        assert!(error.contains("500"), "{error}");
        assert_eq!(std::fs::read(&dest).unwrap(), cached);
        assert_eq!(
            std::fs::metadata(&dest).unwrap().modified().unwrap(),
            modified
        );

        server.join().unwrap();
    }

    #[test]
    fn the_cache_digest_covers_the_record_it_was_written_with() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("models.cache.stav");
        let url = staged(dir.path(), &artifact());
        refresh(&url, &dest).unwrap();
        let cache = read_cache(&std::fs::read_to_string(&dest).unwrap()).unwrap();
        let rendered = record_digest(&Value::Map(
            cache
                .providers
                .iter()
                .map(|(key, provider)| {
                    artifact_record(key, provider).map(|record| (key.clone(), record))
                })
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
        ))
        .unwrap();
        assert_eq!(cache.digest, rendered);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARTIFACT: &str = r#"
version = 1
providers = exact({
  "anthropic" = {
    name = "Anthropic"
    models = [
      {
        id = "claude-x"
        name = "Claude X"
        context = 1000000
        output = 128000
        input = [text, image, pdf]
        produces = [text]
        thinks = true
        efforts = ["low", "medium", "high", "xhigh", "max"]
        cost = { input = 5.0, output = 25.0, cache_read = 0.5 }
      },
      {
        id = "claude-b"
        thinks = true
        toggle = true
        budget = { min = 1024, max = 32768 }
        release_date = "2026-01-02"
        interleaved = reasoning_content
      },
      {
        id = "claude-fixed"
        thinks = true
      },
    ]
  },
  "unrelated" = { name = "Other", models = [] },
  "zai" = {
    name = "Z.AI"
    api = "https://api.z.ai/api/paas/v4"
    models = [
      {
        id = "glm"
        name = "GLM"
        context = 400000
        input_limit = 272000
        output = 32000
        input = [text]
        thinks = true
        toggle = true
        interleaved = reasoning_content
      },
    ]
  },
})
"#;

    #[test]
    fn the_artifact_reads_and_converts_like_the_json_parser() {
        let artifact = read_artifact(ARTIFACT).unwrap();
        assert_eq!(artifact.version, 1);
        let providers = providers(&artifact);
        let ids: Vec<&str> = providers.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["anthropic", "zai"], "supported order, others dropped");

        let anthropic = &providers[0];
        let models: Vec<&str> = anthropic.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(models, ["claude-b", "claude-fixed", "claude-x"], "sorted");
        let x = &anthropic.models[2];
        assert_eq!(
            x.reasoning,
            Reasoning::Effort {
                efforts: Efforts::of(&[
                    kage_core::Effort::Low,
                    kage_core::Effort::Medium,
                    kage_core::Effort::High,
                    kage_core::Effort::XHigh,
                    kage_core::Effort::Max,
                ]),
                toggle: false,
            }
        );
        assert_eq!(x.input.label(), "text image pdf");
        assert_eq!(x.produces.label(), "text");
        assert_eq!(x.cost.map(|c| c.output), Some(25.0));
        assert_eq!(x.context, Some(1_000_000));
        assert_eq!(x.output, Some(128_000));

        // The budget bounds the artifact carries are folded to the open
        // form the JSON parser reads, and the toggle is forced on the
        // anthropic endpoint.
        let b = &anthropic.models[0];
        assert_eq!(
            b.reasoning,
            Reasoning::Budget {
                min: 0,
                max: None,
                toggle: true,
            }
        );
        assert_eq!(b.release_date.as_deref(), Some("2026-01-02"));
        assert_eq!(b.interleaved, Some(ReasoningField::ReasoningContent));
        assert_eq!(
            anthropic.models[1].reasoning,
            Reasoning::Fixed,
            "a thinker with no level and no switch"
        );

        let glm = &providers[1].models[0];
        assert_eq!(glm.reasoning, Reasoning::Toggle);
        assert_eq!(glm.input, Modalities::of(&[Modality::Text]));
        assert!(glm.produces.is_empty());
        assert_eq!(glm.input_limit, Some(272_000));
        assert_eq!(glm.interleaved, Some(ReasoningField::ReasoningContent));
        assert_eq!(
            providers[1].api.as_deref(),
            Some("https://api.z.ai/api/paas/v4")
        );
    }

    #[test]
    fn a_budget_model_keeps_its_own_toggle_off_anthropic() {
        let read = |body: &str| {
            providers(&read_artifact(body).unwrap())
                .remove(0)
                .models
                .remove(0)
                .reasoning
        };
        let with_toggle = read(
            "version = 1\nproviders = exact({ \"zai\" = { name = \"Z\", models = [{ id = \"m\", thinks = true, toggle = true, budget = { min = 1024 } }] } })\n",
        );
        assert_eq!(
            with_toggle,
            Reasoning::Budget {
                min: 0,
                max: None,
                toggle: true,
            }
        );
        let without_toggle = read(
            "version = 1\nproviders = exact({ \"zai\" = { name = \"Z\", models = [{ id = \"m\", thinks = true, budget = { min = 1024 } }] } })\n",
        );
        assert_eq!(
            without_toggle,
            Reasoning::Budget {
                min: 0,
                max: None,
                toggle: false,
            }
        );
    }

    #[test]
    fn a_non_thinking_model_is_none_even_with_settings() {
        let artifact = read_artifact(
            "version = 1\nproviders = exact({ \"zai\" = { name = \"Z\", models = [{ id = \"m\", thinks = false, efforts = [\"low\"], toggle = true }] } })\n",
        )
        .unwrap();
        assert_eq!(providers(&artifact)[0].models[0].reasoning, Reasoning::None);
    }

    #[test]
    fn a_newer_schema_version_is_refused_and_an_older_one_reads() {
        let newer = render_catalog(CATALOG_SCHEMA_VERSION + 1, &[]).unwrap();
        let err = read_artifact(&newer).unwrap_err();
        assert!(err.contains("schema version"), "{err}");
        let older = render_catalog(CATALOG_SCHEMA_VERSION - 1, &[]).unwrap();
        assert_eq!(
            read_artifact(&older).unwrap().version,
            CATALOG_SCHEMA_VERSION - 1
        );
    }

    #[test]
    fn a_malformed_entry_is_refused_with_its_place() {
        let text = "version = 1\nproviders = exact({\n  \"zai\" = {\n    name = \"Z\",\n    models = [\n      {\n        id = \"m\",\n        colour = \"red\",\n      },\n    ],\n  },\n})\n";
        let err = read_artifact(text).unwrap_err();
        assert!(err.contains("line 8, column 9"), "{err}");
        assert!(err.contains("there is no field `colour` here"), "{err}");
        assert!(err.contains("in `colour = \"red\",`"), "{err}");
    }

    #[test]
    fn one_bad_model_fails_the_whole_read() {
        let broken = ARTIFACT.replace("id = \"glm\"", "id = \"glm\",\n        context = \"oops\"");
        let err = read_artifact(&broken).unwrap_err();
        assert!(err.contains("line"), "{err}");
        assert!(
            read_artifact(ARTIFACT).is_ok(),
            "the same document without the fault reads whole"
        );
    }

    #[test]
    fn an_oversized_document_is_refused() {
        let text = " ".repeat(MAX_SOURCE_LEN + 1);
        assert!(read_artifact(&text).unwrap_err().contains("exceeds"));
    }

    #[test]
    fn a_document_that_is_not_plain_data_is_refused() {
        for text in [
            "# a comment\nversion = 1\nproviders = exact({})\n",
            "import \"other.stav\" as other\nversion = 1\nproviders = exact({})\n",
            "let x = 1\nversion = 1\nproviders = exact({})\n",
        ] {
            assert!(read_artifact(text).is_err(), "accepted {text}");
        }
    }

    #[test]
    fn the_artifact_round_trips_through_its_own_document() {
        let converted = providers(&read_artifact(ARTIFACT).unwrap());
        let text = render_catalog(CATALOG_SCHEMA_VERSION, &converted).unwrap();
        let again = providers(&read_artifact(&text).unwrap());
        assert_eq!(again, converted, "{text}");
    }

    #[test]
    fn the_converted_cache_loads_the_same_models() {
        let json = r#"{
            "anthropic": {
                "name": "Anthropic",
                "models": {
                    "claude-b": {"id": "claude-b", "tool_call": true, "reasoning": true,
                        "interleaved": true,
                        "reasoning_options": [{"type": "toggle"}, {"type": "budget_tokens", "bounds": {"min": 1024}}]},
                    "claude-x": {"id": "claude-x", "name": "Claude X", "tool_call": true,
                        "limit": {"context": 1000000, "output": 128000},
                        "cost": {"input": 5, "output": 25}}
                }
            },
            "unrelated": {"name": "Other", "models": {}}
        }"#;
        let etag = format!(
            "\"v1\"\n{}\nhttps://catalog.example/catalog.json\n",
            hex(&digest(json.as_bytes()))
        );
        let text = catalog_cache_from_legacy(json, Some(&etag)).unwrap();
        let cache = read_cache(&text).unwrap();
        let loaded = providers(&Artifact {
            version: cache.version,
            providers: cache.providers,
        });
        assert_eq!(loaded, source::parse(json).unwrap());
        let cache = read_cache(&text).unwrap();
        assert_eq!(cache.validator, "\"v1\"");
        assert_eq!(cache.url, "https://catalog.example/catalog.json");
        assert_eq!(cache.digest.len(), 64, "the digest is sha-256 hex");
        assert!(!text.contains(".etag"), "no validator file is named");

        // The rendered document is stable, so the same cache always
        // carries the same digest.
        let again = catalog_cache_from_legacy(json, Some(&etag)).unwrap();
        assert_eq!(again, text);
    }

    #[test]
    fn the_converted_cache_without_a_validator_record_reads_the_same_models() {
        let json = r#"{"anthropic": {"name": "Anthropic", "models": {
            "a": {"id": "a", "name": "A", "tool_call": true}}}}"#;
        let text = catalog_cache_from_legacy(json, None).unwrap();
        let cache = read_cache(&text).unwrap();
        assert_eq!(cache.validator, "");
        assert_eq!(cache.url, "");
        assert_eq!(
            providers(&Artifact {
                version: cache.version,
                providers: cache.providers,
            }),
            source::parse(json).unwrap()
        );
    }

    #[test]
    fn the_converter_refuses_unknown_shapes() {
        assert!(
            catalog_cache_from_legacy("not json", None)
                .unwrap_err()
                .contains("parse catalog"),
        );
        assert!(
            catalog_cache_from_legacy(r#"{"unrelated": {}}"#, None)
                .unwrap_err()
                .contains("none of kage's providers"),
        );
        let json = r#"{"anthropic": {"name": "Anthropic", "models": {}}}"#;
        for sidecar in [
            "",
            "one line only\n",
            "two\nlines\n",
            "\"v\"\nabc\nurl\nextra\n",
        ] {
            let err = catalog_cache_from_legacy(json, Some(sidecar)).unwrap_err();
            assert!(err.contains("validator record"), "{sidecar:?}: {err}");
        }
    }

    #[test]
    fn a_validator_record_for_another_body_converts_without_it() {
        let json = r#"{"anthropic": {"name": "Anthropic", "models": {
            "a": {"id": "a", "name": "A", "tool_call": true}}}}"#;
        let stale = "\"v1\"\nabc123\nhttps://catalog.example/catalog.json\n";
        let text = catalog_cache_from_legacy(json, Some(stale)).unwrap();
        let cache = read_cache(&text).unwrap();
        assert_eq!(
            cache.validator, "",
            "a tag never counts for a body it did not serve"
        );
        assert_eq!(cache.url, "");
    }

    #[test]
    fn the_migrated_cache_carries_the_legacy_mtime_and_leaves_it_alone() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("models.json");
        std::fs::write(
            &legacy,
            r#"{"anthropic": {"name": "Anthropic", "models": {
                "a": {"id": "a", "name": "A", "tool_call": true}}}}"#,
        )
        .unwrap();
        let legacy_body = std::fs::read(&legacy).unwrap();
        let sidecar = dir.path().join("models.json.etag");
        std::fs::write(
            &sidecar,
            format!(
                "\"v1\"\n{}\nhttps://catalog.example/catalog.json\n",
                hex(&digest(&legacy_body))
            ),
        )
        .unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&legacy)
            .unwrap()
            .set_modified(old)
            .unwrap();

        let dest = dir.path().join("models.cache.stav");
        migrate_catalog_cache(&legacy, &dest).unwrap();
        assert_eq!(
            std::fs::metadata(&dest).unwrap().modified().unwrap(),
            old,
            "the converted cache takes the legacy modification time"
        );
        assert_eq!(
            std::fs::read(&legacy).unwrap(),
            legacy_body,
            "the legacy bytes are never modified"
        );
        assert_eq!(
            load_cache(&dest).unwrap(),
            source::parse(&std::fs::read_to_string(&legacy).unwrap()).unwrap()
        );
        assert!(
            !dest.with_file_name("models.cache.stav.etag").exists(),
            "no validator file remains beside the Stav cache"
        );
    }

    #[test]
    fn the_migrated_cache_without_an_etag_record_still_converts() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("models.json");
        std::fs::write(
            &legacy,
            r#"{"anthropic": {"name": "Anthropic", "models": {
                "a": {"id": "a", "name": "A", "tool_call": true}}}}"#,
        )
        .unwrap();
        let dest = dir.path().join("models.cache.stav");
        migrate_catalog_cache(&legacy, &dest).unwrap();
        let cache = read_cache(&std::fs::read_to_string(&dest).unwrap()).unwrap();
        assert_eq!(cache.validator, "");
        assert_eq!(cache.url, "");
    }
}
