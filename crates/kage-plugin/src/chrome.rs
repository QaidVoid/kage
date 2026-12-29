//! Styled lines for the chrome.
//!
//! Styles stay strings the host resolves when it paints, so a line never
//! depends on the theme. `hl` names a highlight group whose colors and
//! attributes apply first. `fg` and `bg` take a group name, a theme role
//! name (`muted_fg`) or a color (`"red"`, `"#1f1f28"`).

/// Text attributes for a [`ChromeSpan`], packed into a bitset so the
/// span struct stays narrow and the host can map the whole set to
/// terminal modifiers in one pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChromeAttrs(u8);

impl ChromeAttrs {
    /// Bold weight.
    pub const BOLD: ChromeAttrs = ChromeAttrs(1 << 0);
    /// Dim / faint.
    pub const DIM: ChromeAttrs = ChromeAttrs(1 << 1);
    /// Italic slant.
    pub const ITALIC: ChromeAttrs = ChromeAttrs(1 << 2);
    /// Underline.
    pub const UNDERLINE: ChromeAttrs = ChromeAttrs(1 << 3);

    /// An empty attribute set.
    #[must_use]
    pub const fn empty() -> Self {
        ChromeAttrs(0)
    }

    /// `true` if every bit in `other` is set in `self`.
    #[must_use]
    pub const fn contains(self, other: ChromeAttrs) -> bool {
        self.0 & other.0 == other.0
    }

    /// Set the bits in `other`.
    pub const fn insert(&mut self, other: ChromeAttrs) {
        self.0 |= other.0;
    }

    /// Bold is set.
    #[must_use]
    pub const fn bold(self) -> bool {
        self.contains(Self::BOLD)
    }

    /// Dim is set.
    #[must_use]
    pub const fn dim(self) -> bool {
        self.contains(Self::DIM)
    }

    /// Italic is set.
    #[must_use]
    pub const fn italic(self) -> bool {
        self.contains(Self::ITALIC)
    }

    /// Underline is set.
    #[must_use]
    pub const fn underline(self) -> bool {
        self.contains(Self::UNDERLINE)
    }
}

/// One styled run of text within a chrome row. Colors are host-resolved
/// strings; an absent color means "inherit the row default".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChromeSpan {
    /// Display text.
    pub text: String,
    /// Highlight group applied before `fg`, `bg` and `attrs`.
    pub hl: Option<String>,
    /// Foreground: a group name, a theme role or a color; host resolves it.
    pub fg: Option<String>,
    /// Background: a group name, a theme role or a color; host resolves it.
    pub bg: Option<String>,
    /// Text attributes (bold, dim, italic, underline).
    pub attrs: ChromeAttrs,
}

/// One rendered chrome row: an ordered list of styled spans painted
/// left to right.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChromeLine {
    /// Spans painted left to right on this row.
    pub spans: Vec<ChromeSpan>,
}
