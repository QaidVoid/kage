//! The dialogs package commands open, read from what the host sent.

use kage_client::{DialogAsk, RequestId};
use serde_json::Value;

/// One open dialog of a package command.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PackageDialog {
    /// The request the answer completes.
    pub id: RequestId,
    /// The card's title.
    pub title: String,
    /// What the dialog asks for.
    pub body: DialogBody,
}

/// What a package dialog asks for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DialogBody {
    /// One of these rows. The answer is the row's value.
    Select(Vec<SelectChoice>),
    /// Yes or no, answered with a boolean.
    Confirm {
        /// The question under the title.
        message: String,
    },
    /// One line of text.
    Input {
        /// The hint an empty field shows.
        placeholder: String,
    },
    /// Text of several lines.
    Editor {
        /// The text the editor opens with.
        text: String,
    },
}

/// One row of a select dialog.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SelectChoice {
    /// The row's text.
    pub label: String,
    /// The muted line under it, empty for none.
    pub detail: String,
    /// What picking the row answers.
    pub value: Value,
}

impl PackageDialog {
    /// Reads `ask`, or `None` for a dialog this client cannot show: an
    /// unknown kind, a malformed payload or a list without rows.
    pub fn read(ask: &DialogAsk) -> Option<Self> {
        let text = |key: &str| Some(ask.payload.get(key)?.as_str()?.to_owned());
        let body = match ask.kind.as_str() {
            "ui.select" => {
                let items = ask.payload.get("items")?.as_array()?;
                let choices: Vec<_> = items.iter().map(choice).collect::<Option<_>>()?;
                if choices.is_empty() {
                    return None;
                }
                DialogBody::Select(choices)
            }
            "ui.confirm" => DialogBody::Confirm {
                message: text("message")?,
            },
            "ui.input" => DialogBody::Input {
                placeholder: text("placeholder").unwrap_or_default(),
            },
            "ui.editor" => DialogBody::Editor {
                text: text("prefill").unwrap_or_default(),
            },
            _ => return None,
        };
        Some(Self {
            id: ask.request_id.clone(),
            title: text("title")?,
            body,
        })
    }
}

/// A select row: a bare string, or an object whose `value` defaults to its
/// `label`.
fn choice(item: &Value) -> Option<SelectChoice> {
    let label = item.as_str().or_else(|| item.get("label")?.as_str())?;
    let detail = item.get("detail").and_then(Value::as_str);
    Some(SelectChoice {
        label: label.to_owned(),
        detail: detail.unwrap_or_default().to_owned(),
        value: item.get("value").cloned().unwrap_or_else(|| label.into()),
    })
}
