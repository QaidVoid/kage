//! The shared option audit both legs run. The Stav leg executes the
//! manifest's steps through the typed options facade over its own
//! store; the Lua leg runs the same steps through
//! `kage.api.option_get` and `kage.api.option_set` in its fixture.
//! Both produce rows of one shape, and the case relation holds the
//! frozen rows against each other.

use std::collections::BTreeMap;
use std::sync::Arc;

use kage_core::highlight::HlSpec;
use kage_core::options::{OptionSource, OptionStore, OptionValue};
use kage_plugin::TypedOptions;
use kage_plugin::highlight::{ThemeBase, ThemeResolver};

use crate::manifest::{Case, OptionStep};

/// The harness themes both legs validate theme picks against: `default`
/// and `tokyo-night`, each carrying one muted group.
pub(crate) struct HarnessThemes;

impl ThemeResolver for HarnessThemes {
    fn names(&self) -> Vec<String> {
        vec!["default".to_owned(), "tokyo-night".to_owned()]
    }

    fn groups(&self, name: &str) -> Result<ThemeBase, String> {
        let fg = match name {
            "default" => "#000001",
            "tokyo-night" => "#000002",
            _ => {
                return Err(format!(
                    "unknown theme `{name}` (valid: default, tokyo-night)"
                ));
            }
        };
        let mut groups = BTreeMap::new();
        groups.insert(
            "KageMuted".to_owned(),
            HlSpec {
                fg: Some(fg.to_owned()),
                ..HlSpec::default()
            },
        );
        Ok(ThemeBase {
            transparent: false,
            groups,
        })
    }
}

/// The shared themes handle both legs inject.
pub(crate) fn themes() -> Arc<dyn ThemeResolver> {
    Arc::new(HarnessThemes)
}

/// The JSON value of one option value, as audit rows spell it.
#[must_use]
pub(crate) fn value_json(value: &OptionValue) -> serde_json::Value {
    match value {
        OptionValue::Bool(b) => serde_json::json!(b),
        OptionValue::Int(n) => serde_json::json!(n),
        OptionValue::Float(x) => serde_json::json!(x),
        OptionValue::Str(s) => serde_json::json!(s),
    }
}

/// The option value one JSON manifest value carries, or `None` when
/// the JSON value has no option form.
#[must_use]
pub(crate) fn value_of(value: &serde_json::Value) -> Option<OptionValue> {
    Some(match value {
        serde_json::Value::Bool(b) => OptionValue::Bool(*b),
        serde_json::Value::Number(n) if n.is_i64() => OptionValue::Int(n.as_i64()?),
        serde_json::Value::Number(n) => OptionValue::Float(n.as_f64()?),
        serde_json::Value::String(s) => OptionValue::Str(s.clone()),
        _ => return None,
    })
}

/// A fresh store with `seed` preloaded from the configuration origin.
#[must_use]
pub(crate) fn seeded_store(case: &Case) -> kage_plugin::SharedOptions {
    let store: kage_plugin::SharedOptions = Arc::new(std::sync::Mutex::new(OptionStore::default()));
    {
        let mut guard = kage_core::sync::lock(&store);
        for seeded in &case.options_seed {
            if let Some(value) = value_of(&seeded.value) {
                guard
                    .set(&seeded.name, value, OptionSource::Toml)
                    .expect("the seed value is one the store accepts");
            }
        }
    }
    store
}

/// Run the option steps of `case` through the typed facade and return
/// the audit rows.
///
/// # Errors
///
/// Returns a case-named error when a step names an op the protocol
/// does not carry, or a `set` step without a value.
pub(crate) fn audit(case: &Case) -> Result<Vec<serde_json::Value>, String> {
    let store = seeded_store(case);
    let typed = TypedOptions::new(store, Some(themes()));
    case.options
        .iter()
        .map(|step| step_row(&typed, step))
        .collect()
}

/// The audit row of one typed step.
fn step_row(typed: &TypedOptions, step: &OptionStep) -> Result<serde_json::Value, String> {
    let step_value = step.value.as_ref().and_then(value_of);
    match step.op.as_str() {
        "get" => {
            let (value, source) = typed
                .get(&step.name)
                .map_err(|e| format!("step get {}: {e}", step.name))?;
            Ok(serde_json::json!({
                "step": "get",
                "name": step.name,
                "value": value_json(&value),
                "source": source.as_str(),
            }))
        }
        "set" => {
            let value = step_value
                .ok_or_else(|| format!("step set {}: the manifest carries no value", step.name))?;
            let change = typed
                .set(&step.name, value)
                .map_err(|e| format!("step set {}: {e}", step.name))?;
            Ok(serde_json::json!({
                "step": "set",
                "name": step.name,
                "value": value_json(&change.new),
                "source": change.source.as_str(),
            }))
        }
        "refused" => {
            let value = step_value.ok_or_else(|| {
                format!("step refused {}: the manifest carries no value", step.name)
            })?;
            let error = typed
                .set(&step.name, value)
                .err()
                .ok_or_else(|| format!("step refused {}: the write must be refused", step.name))?;
            Ok(serde_json::json!({
                "step": "refused",
                "name": step.name,
                "value": step.value.clone().unwrap_or(serde_json::Value::Null),
                "refusal": error.to_string(),
            }))
        }
        other => Err(format!("unknown option step op {other}")),
    }
}
