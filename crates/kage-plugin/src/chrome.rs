//! Styled text for the chrome.
//!
//! Styles stay strings the client resolves when it paints, so a span
//! never depends on the theme. `hl` names a highlight group whose colors
//! and attributes apply first. `fg` and `bg` take a group name, a theme
//! role name (`muted_fg`) or a color (`"red"`, `"#1f1f28"`).

use serde::{Deserialize, Serialize};

/// One styled run of text. An absent color means "inherit the row
/// default".
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors the independent style flags of a highlight group"
)]
pub struct ChromeSpan {
    /// Display text.
    pub text: String,
    /// Highlight group applied before the other fields.
    pub hl: Option<String>,
    /// Foreground: a group name, a theme role or a color.
    pub fg: Option<String>,
    /// Background: a group name, a theme role or a color.
    pub bg: Option<String>,
    /// Bold text.
    pub bold: bool,
    /// Dim text.
    pub dim: bool,
    /// Italic text.
    pub italic: bool,
    /// Underlined text.
    pub underline: bool,
}
