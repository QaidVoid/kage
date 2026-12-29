//! The highlight table and the themes behind it.
//!
//! The table is shared with the host, which recompiles its palette
//! whenever the table's generation moves. This crate cannot read theme
//! files, so the host injects a [`ThemeResolver`].

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use kage_core::highlight::{Highlights, HlSpec};
use kage_core::sync::lock;

/// Highlight table shared by the host and the runtime.
pub type SharedHighlights = Arc<Mutex<Highlights>>;

/// The base groups of one theme.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThemeBase {
    /// Whether the theme leaves the terminal background showing.
    pub transparent: bool,
    /// Group specs by name.
    pub groups: BTreeMap<String, HlSpec>,
}

/// The host's theme registry.
pub trait ThemeResolver: Send + Sync {
    /// Theme names the `theme` option accepts, in display order.
    fn names(&self) -> Vec<String>;

    /// The base groups of theme `name`.
    ///
    /// # Errors
    ///
    /// Returns a message when the theme is unknown or fails to load.
    fn groups(&self, name: &str) -> Result<ThemeBase, String>;
}

/// Shared handle to the injected [`ThemeResolver`].
pub type SharedThemeResolver = Arc<dyn ThemeResolver>;

/// Replace the base groups with those of `theme`.
pub(crate) fn set_base(highlights: &SharedHighlights, theme: &str, base: ThemeBase) {
    lock(highlights).set_base(theme.to_owned(), base.transparent, base.groups);
}
