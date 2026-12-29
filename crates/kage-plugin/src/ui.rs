//! Dialog requests the host shows for a plugin: a picker, a yes or no
//! question, a one-line input and an editor.

use crate::error::PluginError;

/// One row the host should render in the picker for a `ui.select`.
#[derive(Clone, Debug, PartialEq)]
pub struct SelectItem {
    /// Text shown in the picker list.
    pub label: String,
    /// Value the coroutine is resumed with when this row is chosen.
    /// Defaults to the label when the plugin did not set one.
    pub value: serde_json::Value,
    /// Optional dimmed secondary text.
    pub detail: Option<String>,
}

/// A parsed `ui.select` request: everything the host needs to build
/// and run the picker.
#[derive(Clone, Debug, PartialEq)]
pub struct SelectRequest {
    /// Picker title.
    pub title: String,
    /// Rows to choose from, in plugin-supplied order.
    pub items: Vec<SelectItem>,
}

impl SelectRequest {
    /// Parse the payload of a `kind == "ui.select"` suspend request.
    ///
    /// Accepts each item as either a JSON string (label and value
    /// both that string) or an object `{ label, value?, detail? }`
    /// (`value` defaults to `label`). A malformed payload is a plugin
    /// contract violation and surfaces as
    /// [`PluginError::Dialog`] so the host can fail the call
    /// instead of opening a broken picker.
    pub fn from_payload(payload: &serde_json::Value) -> Result<Self, PluginError> {
        let obj = payload
            .as_object()
            .ok_or_else(|| PluginError::Dialog("ui.select payload is not an object".to_owned()))?;
        let title = obj
            .get("title")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                PluginError::Dialog("ui.select payload has no string `title`".to_owned())
            })?
            .to_owned();
        let raw_items = obj.get("items").and_then(serde_json::Value::as_array);
        let Some(raw_items) = raw_items else {
            return Err(PluginError::Dialog(
                "ui.select payload has no `items` array".to_owned(),
            ));
        };
        let mut items = Vec::with_capacity(raw_items.len());
        for (idx, raw) in raw_items.iter().enumerate() {
            items.push(parse_item(idx, raw)?);
        }
        Ok(Self { title, items })
    }
}

/// A parsed `ui.confirm` request: the title and body the host shows
/// in a yes/no overlay. The coroutine is resumed with a JSON boolean.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmRequest {
    /// Overlay title.
    pub title: String,
    /// Body text explaining what is being confirmed.
    pub message: String,
}

impl ConfirmRequest {
    /// Parse the payload of a `kind == "ui.confirm"` suspend request.
    /// Both `title` and `message` are required strings; anything else
    /// is a plugin contract violation and surfaces as
    /// [`PluginError::Dialog`].
    pub fn from_payload(payload: &serde_json::Value) -> Result<Self, PluginError> {
        let obj = payload
            .as_object()
            .ok_or_else(|| PluginError::Dialog("ui.confirm payload is not an object".to_owned()))?;
        let field = |key: &str| -> Result<String, PluginError> {
            obj.get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| {
                    PluginError::Dialog(format!("ui.confirm payload has no string `{key}`"))
                })
        };
        Ok(Self {
            title: field("title")?,
            message: field("message")?,
        })
    }
}

/// A parsed `ui.input` request: the prompt title and an optional
/// dimmed placeholder. The coroutine is resumed with the entered
/// string, or `nil` if the user cancelled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputRequest {
    /// Prompt title.
    pub title: String,
    /// Placeholder shown while the field is empty. Not part of the
    /// resolved value.
    pub placeholder: Option<String>,
}

impl InputRequest {
    /// Parse the payload of a `kind == "ui.input"` suspend request.
    /// `title` is a required string; `placeholder` is optional (absent
    /// or JSON null means none) but must be a string when present.
    pub fn from_payload(payload: &serde_json::Value) -> Result<Self, PluginError> {
        let obj = payload
            .as_object()
            .ok_or_else(|| PluginError::Dialog("ui.input payload is not an object".to_owned()))?;
        let title = obj
            .get("title")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                PluginError::Dialog("ui.input payload has no string `title`".to_owned())
            })?
            .to_owned();
        let placeholder = match obj.get("placeholder") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) => Some(s.clone()),
            Some(_) => {
                return Err(PluginError::Dialog(
                    "ui.input `placeholder` must be a string".to_owned(),
                ));
            }
        };
        Ok(Self { title, placeholder })
    }
}

/// A parsed `ui.editor` request: the editor title and an optional
/// prefilled body. The coroutine is resumed with the final text, or
/// `nil` if the user cancelled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditorRequest {
    /// Editor title.
    pub title: String,
    /// Initial buffer contents. Empty when the plugin passed none.
    pub prefill: Option<String>,
}

impl EditorRequest {
    /// Parse the payload of a `kind == "ui.editor"` suspend request.
    /// `title` is a required string; `prefill` is optional (absent or
    /// JSON null means none) but must be a string when present.
    pub fn from_payload(payload: &serde_json::Value) -> Result<Self, PluginError> {
        let obj = payload
            .as_object()
            .ok_or_else(|| PluginError::Dialog("ui.editor payload is not an object".to_owned()))?;
        let title = obj
            .get("title")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                PluginError::Dialog("ui.editor payload has no string `title`".to_owned())
            })?
            .to_owned();
        let prefill = match obj.get("prefill") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) => Some(s.clone()),
            Some(_) => {
                return Err(PluginError::Dialog(
                    "ui.editor `prefill` must be a string".to_owned(),
                ));
            }
        };
        Ok(Self { title, prefill })
    }
}

/// Normalise one `items` entry into a [`SelectItem`].
fn parse_item(idx: usize, raw: &serde_json::Value) -> Result<SelectItem, PluginError> {
    if let Some(label) = raw.as_str() {
        return Ok(SelectItem {
            label: label.to_owned(),
            value: serde_json::Value::String(label.to_owned()),
            detail: None,
        });
    }
    let obj = raw.as_object().ok_or_else(|| {
        PluginError::Dialog(format!(
            "ui.select item {idx} is neither a string nor an object"
        ))
    })?;
    let label = obj
        .get("label")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| PluginError::Dialog(format!("ui.select item {idx} has no string `label`")))?
        .to_owned();
    let value = obj
        .get("value")
        .cloned()
        .unwrap_or_else(|| serde_json::Value::String(label.clone()));
    let detail = obj
        .get("detail")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Ok(SelectItem {
        label,
        value,
        detail,
    })
}
