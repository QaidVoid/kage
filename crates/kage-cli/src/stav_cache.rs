//! The Stav caches of the custom providers' model lists and of the
//! `ChatGPT` plan's list, and the conversion of today's JSON caches
//! into them.
//!
//! [`provider_cache_from_legacy`] turns a `providers/<id>.json` cache
//! into a `providers/<id>.cache.stav` document, and
//! [`chatgpt_cache_from_legacy`] turns `chatgpt-models.json` into
//! `chatgpt.cache.stav`; [`migrate_provider_cache`] and
//! [`migrate_chatgpt_cache`] do the same between files, carrying the
//! legacy cache's modification time over. Each converted cache loads
//! exactly the models its legacy bytes load, through the same parse
//! the JSON loaders use today, and carries its validator field (the
//! `models_url` or nothing) inside the document instead of beside it.
//!
//! Every path here is dormant: the loaders and the refresh paths stay
//! on the JSON caches, and the converted caches are written only by an
//! explicit migration or a rehearsal run.
//!
//! The read is strict. Any decode failure fails the whole read with a
//! located error; no model is ever skipped, and a field the schema
//! does not declare is refused even where the JSON loader would drop
//! it.

use std::path::Path;

use kage_core::Modalities;
use kage_core::config::CustomProviderModel;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use stav::{
    Edition, Host, ImportRoot, Limits, MAX_SOURCE_LEN, MemoryLoader, RootSpec, Source, Value,
};

/// The types of the two Stav caches this module writes.
const SCHEMA: &str = r#"
type Text = Str where nonEmpty
type Tokens = Int where 0..
type OutputTokens = Int where 0..=4294967295
type Price = Float where 0..
type EffortName = Str where matches(r"none|minimal|low|medium|high|xhigh|max|ultra")
type Modality = text | image | pdf | audio | video
type ReasoningField = reasoning_content | reasoning_details

struct Cost {
  input: Price
  output: Price
  cache_read: Option<Price>
  cache_write: Option<Price>
}

struct CachedModel {
  id: Text
  name: Str = ""
  context: Option<Tokens>
  max_output: Option<OutputTokens>
  reasoning: Option<Bool>
  efforts: List<EffortName> = []
  input: Set<Modality> = []
  produces: Set<Modality> = []
  interleaved: Option<ReasoningField>
  cost: Option<Cost>
}

struct ProviderCache {
  url: Text
  models: List<CachedModel>
}

struct PlanModel {
  slug: Text
  display_name: Option<Text>
  context_window: Option<Tokens>
  max_context_window: Option<Tokens>
  supported_reasoning_levels: List<Str> = []
  input_modalities: List<Str> = []
}

struct ChatGptCache {
  models: List<PlanModel>
}
"#;

/// The root struct of a custom provider's cache.
const PROVIDER_CACHE: &str = "ProviderCache";

/// The root struct of the `ChatGPT` plan's cache.
const CHATGPT_CACHE: &str = "ChatGptCache";

/// How much of an offending line an error quotes.
const QUOTED_CHARS: usize = 120;

/// A custom provider's cache as decoded: the `models_url` it was read
/// from, and the models it listed.
#[derive(Debug, PartialEq, Deserialize)]
pub(crate) struct ProviderCache {
    /// The URL the list was read from.
    pub(crate) url: String,
    /// The listed models.
    pub(crate) models: Vec<CustomProviderModel>,
}

/// The `ChatGPT` plan's cache as decoded: the fields of
/// [`crate::chatgpt::MODEL_FIELDS`] per model. The effort and modality
/// names stay strings here, exactly as the JSON cache carries them;
/// whether kage knows a name is decided when the cache is read, so a
/// plan listing an effort kage does not know yet keeps it.
#[derive(Debug, PartialEq, Deserialize)]
pub(crate) struct ChatGptCache {
    /// The plan's models.
    pub(crate) models: Vec<PlanModel>,
}

/// One model of the `ChatGPT` plan's cache, as decoded.
#[derive(Debug, PartialEq, Deserialize)]
pub(crate) struct PlanModel {
    /// The model's slug.
    pub(crate) slug: String,
    /// Display name, when the backend publishes one.
    pub(crate) display_name: Option<String>,
    /// The backend's default context window.
    pub(crate) context_window: Option<u64>,
    /// The largest context window the backend accepts.
    pub(crate) max_context_window: Option<u64>,
    /// Reasoning levels the backend names for the model, as the
    /// strings the JSON cache carries.
    pub(crate) supported_reasoning_levels: Vec<String>,
    /// Input kinds the backend names for the model, as strings.
    pub(crate) input_modalities: Vec<String>,
}

/// Read a custom provider's Stav cache.
///
/// # Errors
///
/// The text is larger than a Stav source file may be, or does not fit
/// the schema. The message gives the line and the column.
pub(crate) fn read_provider_cache(text: &str) -> Result<ProviderCache, String> {
    bounded_read(PROVIDER_CACHE, text)
}

/// Read the `ChatGPT` plan's Stav cache.
///
/// # Errors
///
/// As [`read_provider_cache`].
pub(crate) fn read_chatgpt_cache(text: &str) -> Result<ChatGptCache, String> {
    bounded_read(CHATGPT_CACHE, text)
}

/// `text` decoded into `T` under the schema root `root`, refused past
/// the Stav source size bound and located on failure.
fn bounded_read<T: DeserializeOwned>(root: &str, text: &str) -> Result<T, String> {
    if text.len() > MAX_SOURCE_LEN {
        return Err(format!("the document exceeds {MAX_SOURCE_LEN} bytes"));
    }
    let mut host = Host::new(MemoryLoader::new());
    host.prelude.push(Source::new("schema.stav", SCHEMA));
    let spec = RootSpec::new(root, Vec::new(), vec![ImportRoot::new("cache")]);
    let checked = stav::check(&host, &spec).map_err(|e| format!("cache schema: {e}"))?;
    let reader = checked
        .data_reader(Edition::FIRST)
        .map_err(|e| format!("cache schema: {e}"))?;
    reader
        .read(text)
        .map_err(|e| located(text, e.span().range().start, e.message()))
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

/// Render a custom provider's cache: the `models_url` the list was
/// read from, and the listed models. The document is what
/// [`read_provider_cache`] reads and what the JSON cache's loader
/// would hand back for the same list.
///
/// # Errors
///
/// A value does not fit the schema.
pub(crate) fn render_provider_cache(
    url: &str,
    models: &[CustomProviderModel],
) -> Result<String, String> {
    let entries = models
        .iter()
        .map(model_value)
        .collect::<Result<Vec<_>, String>>()?;
    document(
        PROVIDER_CACHE,
        &[("url", text_value(url)), ("models", Value::List(entries))],
    )
}

/// Render the `ChatGPT` plan's cache. The document is what
/// [`read_chatgpt_cache`] reads, with the same visible models and the
/// same per-model fields the JSON cache keeps.
///
/// # Errors
///
/// A value does not fit the schema.
pub(crate) fn render_chatgpt_cache(models: &[PlanModel]) -> Result<String, String> {
    let entries = models
        .iter()
        .map(|m| {
            Ok(record(
                "PlanModel",
                vec![
                    ("slug", text_value(&m.slug)),
                    (
                        "display_name",
                        optional(m.display_name.as_deref(), text_value),
                    ),
                    ("context_window", int_value(m.context_window)?),
                    ("max_context_window", int_value(m.max_context_window)?),
                    (
                        "supported_reasoning_levels",
                        Value::List(
                            m.supported_reasoning_levels
                                .iter()
                                .map(|s| text_value(s))
                                .collect(),
                        ),
                    ),
                    (
                        "input_modalities",
                        Value::List(m.input_modalities.iter().map(|s| text_value(s)).collect()),
                    ),
                ],
            ))
        })
        .collect::<Result<Vec<_>, String>>()?;
    document(CHATGPT_CACHE, &[("models", Value::List(entries))])
}

/// Convert today's JSON cache of a custom provider into the Stav
/// cache: the same `Cached` document the JSON loader reads, rendered
/// as Stav. The converted cache loads exactly the models the JSON
/// bytes load.
///
/// # Errors
///
/// `body` is not a `{"url": ..., "models": [...]}` document the JSON
/// loader would read, or a value does not fit the schema.
pub(crate) fn provider_cache_from_legacy(body: &str) -> Result<String, String> {
    let cached: crate::custom_models::Cached = serde_json::from_str(body)
        .map_err(|e| format!("the provider cache does not parse: {e}"))?;
    render_provider_cache(&cached.url, &cached.models)
}

/// The per-model fields the JSON plan cache carries, as the JSON
/// loader's serde reads them before it skips rows without a slug.
#[derive(Deserialize)]
struct LegacyPlan {
    models: Vec<serde_json::Value>,
}

/// Convert today's JSON cache of the `ChatGPT` plan into the Stav
/// cache: the same visible models, with the rows without a slug the
/// loader skips skipped here too, and the effort and modality names
/// carried as the strings the loader reads them as.
///
/// # Errors
///
/// `body` is not JSON, or has no `models` list, or a value does not
/// fit the schema.
pub(crate) fn chatgpt_cache_from_legacy(body: &str) -> Result<String, String> {
    let legacy: LegacyPlan =
        serde_json::from_str(body).map_err(|e| format!("the plan cache does not parse: {e}"))?;
    let models = legacy
        .models
        .iter()
        .filter_map(|entry| {
            let slug = entry["slug"].as_str()?.to_owned();
            let names = |key: &str, pick: &str| -> Vec<String> {
                entry[key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|item| {
                        if pick.is_empty() {
                            item.as_str()
                        } else {
                            item[pick].as_str()
                        }
                        .map(str::to_owned)
                    })
                    .collect()
            };
            Some(PlanModel {
                slug,
                display_name: entry["display_name"].as_str().map(str::to_owned),
                context_window: entry["context_window"].as_u64(),
                max_context_window: entry["max_context_window"].as_u64(),
                supported_reasoning_levels: names("supported_reasoning_levels", "effort"),
                input_modalities: names("input_modalities", ""),
            })
        })
        .collect::<Vec<_>>();
    render_chatgpt_cache(&models)
}

/// Convert the legacy JSON cache at `legacy` into the Stav cache at
/// `dest`, replacing it atomically. The legacy bytes are never
/// modified, and `dest` takes the modification time of `legacy`, so a
/// refresh that was not due before the conversion is not due after it.
///
/// # Errors
///
/// As the converter, and when a file cannot be read, `dest` cannot be
/// written, or the modification time cannot be carried.
pub(crate) fn migrate_provider_cache(legacy: &Path, dest: &Path) -> Result<(), String> {
    migrate(legacy, dest, provider_cache_from_legacy)
}

/// [`migrate_provider_cache`] for the `ChatGPT` plan's cache.
///
/// # Errors
///
/// As [`chatgpt_cache_from_legacy`], and as
/// [`migrate_provider_cache`].
pub(crate) fn migrate_chatgpt_cache(legacy: &Path, dest: &Path) -> Result<(), String> {
    migrate(legacy, dest, chatgpt_cache_from_legacy)
}

/// `convert` the legacy document at `legacy` and write it to `dest`
/// atomically, with `legacy`'s modification time.
fn migrate(
    legacy: &Path,
    dest: &Path,
    convert: impl Fn(&str) -> Result<String, String>,
) -> Result<(), String> {
    let body =
        std::fs::read_to_string(legacy).map_err(|e| format!("read {}: {e}", legacy.display()))?;
    let text = convert(&body)?;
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

/// One custom provider model as the document carries it.
fn model_value(m: &CustomProviderModel) -> Result<Value, String> {
    Ok(record(
        "CachedModel",
        vec![
            ("id", text_value(&m.id)),
            ("name", Value::Str(m.name.clone())),
            ("context", int_value(m.context)?),
            (
                "max_output",
                optional(m.max_output, |out| Value::Int(i64::from(out))),
            ),
            ("reasoning", optional(m.reasoning, Value::Bool)),
            (
                "efforts",
                Value::List(m.efforts.iter().map(|e| text_value(e.as_str())).collect()),
            ),
            ("input", modalities_value(m.input)),
            ("produces", modalities_value(m.produces)),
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

fn cost_value(cost: kage_core::ModelCost) -> Value {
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

fn int_value(tokens: Option<u64>) -> Result<Value, String> {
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

/// The document text of root `root` holding `fields`.
fn document(root: &str, fields: &[(&str, Value)]) -> Result<String, String> {
    let mut host = Host::new(MemoryLoader::new());
    host.prelude.push(Source::new("schema.stav", SCHEMA));
    let spec = RootSpec::new(root, Vec::new(), vec![ImportRoot::new("cache")]);
    let checked = stav::check(&host, &spec).map_err(|e| format!("cache schema: {e}"))?;
    checked
        .render_stav(
            Path::new("cache/document.stav"),
            &record(root, fields.to_vec()),
            &Limits::default(),
            Edition::FIRST,
        )
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use kage_core::config::CustomProviderModel;
    use kage_core::{Efforts, Modalities, Modality, ModelCost, ReasoningField};

    use super::*;

    fn model(id: &str, context: u64) -> CustomProviderModel {
        CustomProviderModel {
            id: id.to_owned(),
            name: format!("Model {id}"),
            context: Some(context),
            max_output: Some(8_192),
            reasoning: Some(true),
            efforts: Efforts::of(&[kage_core::Effort::Low, kage_core::Effort::Ultra]),
            input: Modalities::of(&[Modality::Text, Modality::Image]),
            produces: Modalities::of(&[Modality::Text]),
            interleaved: Some(ReasoningField::ReasoningContent),
            cost: Some(ModelCost {
                input: 1.5,
                output: 6.0,
                cache_read: Some(0.15),
                cache_write: None,
            }),
        }
    }

    /// The converted cache decodes to the same list the JSON cache's
    /// loader reads, and the same conversion always renders to the
    /// same bytes.
    #[test]
    fn the_converted_provider_cache_loads_the_same_models() {
        let url = "https://lab.example/models.json";
        let cached = crate::custom_models::Cached {
            url: url.to_owned(),
            models: vec![model("a", 100_000), model("b", 1_000_000)],
        };
        let legacy = serde_json::to_string(&cached).unwrap();
        let text = provider_cache_from_legacy(&legacy).unwrap();
        let loaded = read_provider_cache(&text).unwrap();
        assert_eq!(loaded.url, cached.url);
        assert_eq!(loaded.models, cached.models);
        assert_eq!(provider_cache_from_legacy(&legacy).unwrap(), text);
    }

    #[test]
    fn a_minimal_custom_model_converts_with_its_defaults() {
        let cached = crate::custom_models::Cached {
            url: "https://lab.example/models.json".to_owned(),
            models: vec![CustomProviderModel {
                id: "bare".to_owned(),
                ..CustomProviderModel::default()
            }],
        };
        let text = provider_cache_from_legacy(&serde_json::to_string(&cached).unwrap()).unwrap();
        let loaded = read_provider_cache(&text).unwrap();
        assert_eq!(loaded.url, cached.url);
        assert_eq!(loaded.models, cached.models);
    }

    #[test]
    fn the_provider_converter_refuses_unknown_shapes() {
        for body in [
            "not json",
            r#"{"models": []}"#,
            r#"{"url": "https://lab.example/"}"#,
            r#"[{"url": "x", "models": []}]"#,
        ] {
            let err = provider_cache_from_legacy(body).unwrap_err();
            assert!(err.contains("does not parse"), "{body}: {err}");
        }
    }

    /// A malformed entry anywhere fails the whole read, with the line,
    /// the column and the line text of the fault.
    #[test]
    fn one_bad_model_fails_the_whole_provider_read_with_its_place() {
        let text =
            render_provider_cache("https://lab.example/models.json", &[model("good", 1_000)])
                .unwrap();
        assert!(read_provider_cache(&text).is_ok());
        let broken = text.replace("\"good\"", "\"good\", colour = \"red\"");
        assert_ne!(broken, text);
        let err = read_provider_cache(&broken).unwrap_err();
        assert!(err.contains("there is no field `colour` here"), "{err}");
        assert!(err.contains("line"), "{err}");
        assert!(err.contains("colour = \"red\""), "{err}");
    }

    #[test]
    fn the_converted_plan_cache_loads_the_same_models() {
        let legacy = r#"{"models": [
            {
                "slug": "gpt-6-sol",
                "display_name": "GPT-6-Sol",
                "context_window": 272000,
                "max_context_window": 872000,
                "supported_reasoning_levels": [
                    {"effort": "low", "description": "fast"},
                    {"effort": "ultra"}
                ],
                "input_modalities": ["text", "image"]
            },
            {"slug": "plain", "context_window": 128000},
            {"display_name": "no slug"}
        ]}"#;
        let text = chatgpt_cache_from_legacy(legacy).unwrap();
        let loaded = read_chatgpt_cache(&text).unwrap();
        assert_eq!(loaded.models.len(), 2, "the row without a slug is skipped");
        let sol = &loaded.models[0];
        assert_eq!(sol.slug, "gpt-6-sol");
        assert_eq!(sol.display_name.as_deref(), Some("GPT-6-Sol"));
        assert_eq!(sol.context_window, Some(272_000));
        assert_eq!(sol.max_context_window, Some(872_000));
        assert_eq!(sol.supported_reasoning_levels, ["low", "ultra"]);
        assert_eq!(sol.input_modalities, ["text", "image"]);
        let plain = &loaded.models[1];
        assert_eq!(plain.slug, "plain");
        assert_eq!(plain.display_name, None);
        assert_eq!(plain.supported_reasoning_levels, [] as [String; 0]);
        assert_eq!(chatgpt_cache_from_legacy(legacy).unwrap(), text);

        // The names a plan lists survive the cache even when kage does
        // not know them yet, as the JSON cache carries them.
        assert!(
            loaded.models[0]
                .supported_reasoning_levels
                .contains(&"ultra".to_owned())
        );
    }

    #[test]
    fn the_plan_converter_refuses_unknown_shapes() {
        for body in ["not json", "[]", r#"{"entries": []}"#] {
            let err = chatgpt_cache_from_legacy(body).unwrap_err();
            assert!(err.contains("does not parse"), "{body}: {err}");
        }
    }

    #[test]
    fn the_migrated_caches_carry_the_legacy_mtime_and_leave_it_alone() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("providers").join("lab.json");
        let cached = crate::custom_models::Cached {
            url: "https://lab.example/models.json".to_owned(),
            models: vec![model("a", 100_000)],
        };
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, serde_json::to_string(&cached).unwrap()).unwrap();
        let legacy_body = std::fs::read(&legacy).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&legacy)
            .unwrap()
            .set_modified(old)
            .unwrap();

        let dest = dir.path().join("providers").join("lab.cache.stav");
        migrate_provider_cache(&legacy, &dest).unwrap();
        assert_eq!(
            std::fs::metadata(&dest).unwrap().modified().unwrap(),
            old,
            "the converted cache takes the legacy modification time"
        );
        assert_eq!(std::fs::read(&legacy).unwrap(), legacy_body);
        let loaded = read_provider_cache(&std::fs::read_to_string(&dest).unwrap()).unwrap();
        assert_eq!(loaded.url, cached.url);
        assert_eq!(loaded.models, cached.models);

        let plan = dir.path().join("chatgpt-models.json");
        std::fs::write(&plan, r#"{"models": [{"slug": "gpt-6-sol"}]}"#).unwrap();
        let plan_body = std::fs::read(&plan).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&plan)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let plan_dest = dir.path().join("chatgpt.cache.stav");
        migrate_chatgpt_cache(&plan, &plan_dest).unwrap();
        assert_eq!(
            std::fs::metadata(&plan_dest).unwrap().modified().unwrap(),
            old
        );
        assert_eq!(std::fs::read(&plan).unwrap(), plan_body);
        let loaded = read_chatgpt_cache(&std::fs::read_to_string(&plan_dest).unwrap()).unwrap();
        assert_eq!(loaded.models.len(), 1);
    }
}
