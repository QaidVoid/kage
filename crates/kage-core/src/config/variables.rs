//! The settings in `KAGE_*` environment variables.
//!
//! `__` in a name separates the parts of a setting, so `KAGE_UI__THEME`
//! sets `ui.theme`. A value that is JSON, such as `true`, `300` or
//! `["a", "b"]`, counts as that value, and any other value is text.

use serde_json::{Map, Value as Json};
use serde_path_to_error::{Path, Segment};

use super::files::{Fields, overlay};

/// One variable and the setting it names.
pub(crate) struct Variable {
    /// The name as the environment has it.
    pub(crate) name: String,
    /// The path of the setting, in lower case.
    pub(crate) keys: Vec<String>,
    value: Json,
}

/// The `KAGE_*` variables of this process. Some name no setting, such as
/// `KAGE_STANDALONE`.
pub(crate) fn read() -> Vec<Variable> {
    std::env::vars_os()
        .filter_map(|(name, value)| variable(&name.to_string_lossy(), &value.to_string_lossy()))
        .collect()
}

fn variable(name: &str, value: &str) -> Option<Variable> {
    let lower = name.to_ascii_lowercase();
    let keys: Vec<String> = lower
        .strip_prefix("kage_")?
        .split("__")
        .map(str::to_owned)
        .collect();
    let value = value.trim();
    keys.iter().all(|key| !key.is_empty()).then(|| Variable {
        name: name.to_owned(),
        keys,
        value: serde_json::from_str(value).unwrap_or_else(|_| value.into()),
    })
}

impl Variable {
    /// Whether this sets the value at `path` or a table around it.
    pub(crate) fn sets(&self, path: &Path) -> bool {
        let mut segments = path.iter();
        self.keys
            .iter()
            .all(|key| matches!(segments.next(), Some(Segment::Map { key: at }) if at == key))
    }
}

/// What `variables` set together.
pub(crate) fn fields<'a>(variables: impl IntoIterator<Item = &'a Variable>) -> Fields {
    let mut fields = Fields::new();
    for variable in variables {
        let nested = variable
            .keys
            .iter()
            .rev()
            .fold(variable.value.clone(), |value, key| {
                Map::from_iter([(key.clone(), value)]).into()
            });
        if let Json::Object(nested) = nested {
            overlay(&mut fields, &nested);
        }
    }
    fields
}
