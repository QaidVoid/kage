//! Slots: the fixed chrome regions and the components that fill them.
//!
//! Six slots exist: `header` (the top row, collapsed while empty),
//! `input_pill` (the upper edge of the input box), `activity` (what the
//! run is doing, after `input_pill` on the same edge), `input_status`
//! (the lower edge of the input box), `footer` (the bottom row,
//! stackable into several rows) and `start` (the start card above the
//! input while the conversation is empty). An item is a built-in
//! component the host paints from its own state on every frame, or a
//! fixed span. A package can replace the spec of a slot.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, Mutex};

use kage_core::protocol::{SessionState, Usage};
use kage_core::sync::lock;
use serde::{Deserialize, Serialize};

use crate::chrome::ChromeSpan;

/// Width components see before the host reports one.
const DEFAULT_WIDTH: u16 = 80;

/// A named chrome region.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SlotName {
    /// The top row, collapsed while it paints nothing.
    Header,
    /// The bottom row, stackable into several rows via `rows`.
    Footer,
    /// The upper edge of the input box.
    InputPill,
    /// The start card above the input while the conversation is empty.
    Start,
    /// What the run is doing: on the upper edge of the input box, or on
    /// a row of its own while there is no input.
    Activity,
    /// The lower edge of the input box, around the context meter.
    InputStatus,
}

/// Number of slots.
const SLOTS: usize = SlotName::ALL.len();

impl SlotName {
    /// Every slot, in index order.
    pub const ALL: [SlotName; 6] = [
        SlotName::Header,
        SlotName::Footer,
        SlotName::InputPill,
        SlotName::Start,
        SlotName::Activity,
        SlotName::InputStatus,
    ];

    /// The name documents use for this slot.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            SlotName::Header => "header",
            SlotName::Footer => "footer",
            SlotName::InputPill => "input_pill",
            SlotName::Start => "start",
            SlotName::Activity => "activity",
            SlotName::InputStatus => "input_status",
        }
    }

    /// The slot called `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|slot| slot.name() == name)
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// Names of the built-in components the host implements. `mark`,
/// `sessions` and `notices` paint only in `start`. `breadcrumb` paints
/// the agent on screen and nothing in the main view, where `title`
/// paints instead.
pub const BUILTIN_COMPONENTS: &[&str] = &[
    "mark",
    "eyes",
    "brand",
    "breadcrumb",
    "title",
    "model",
    "widgets",
    "search",
    "session",
    "working",
    "activity",
    "context",
    "tokens",
    "thinking",
    "permission",
    "plan",
    "swarm",
    "agents",
    "tasks",
    "mode",
    "hint",
    "cwd",
    "version",
    "sessions",
    "notices",
];

/// The name of a built-in component, one of [`BUILTIN_COMPONENTS`].
pub type BuiltinName = &'static str;

/// The built-in component called `name`.
#[must_use]
pub fn builtin(name: &str) -> Option<BuiltinName> {
    BUILTIN_COMPONENTS.iter().copied().find(|b| *b == name)
}

/// One entry of a [`SlotSpec`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SlotItem {
    /// A built-in component.
    #[serde(rename = "segment")]
    Builtin(#[serde(deserialize_with = "read_builtin")] BuiltinName),
    /// A fixed span.
    #[serde(rename = "span")]
    Text(ChromeSpan),
}

fn read_builtin<'de, D: serde::Deserializer<'de>>(source: D) -> Result<BuiltinName, D::Error> {
    let name = String::deserialize(source)?;
    builtin(&name)
        .ok_or_else(|| serde::de::Error::custom(format!("no built-in component `{name}`")))
}

/// The layout of one slot. Row slots use `left`, `right` and `sep`;
/// `start` uses `lines`; `footer` may set `rows` to stack several
/// row specs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SlotSpec {
    /// Items painted from the left edge.
    pub left: Vec<SlotItem>,
    /// Items painted against the right edge.
    pub right: Vec<SlotItem>,
    /// Painted between two adjacent items that both produced output.
    pub sep: String,
    /// One line per item, for `start`.
    pub lines: Vec<SlotItem>,
    /// The footer's rows, top to bottom. Setting `rows` replaces the
    /// whole footer: each entry is a row spec carrying only `left`,
    /// `right` and `sep`, and the region grows to the rows that paint
    /// something (one row minimum, four at most). Absent, the footer is
    /// the single row `left`/`right`/`sep` describe.
    pub rows: Vec<SlotSpec>,
}

/// The spec a slot paints when none is set: kage's built-in chrome.
#[must_use]
pub fn default_spec(slot: SlotName) -> Arc<SlotSpec> {
    Arc::clone(&DEFAULT_SPECS[slot.index()])
}

static DEFAULT_SPECS: LazyLock<[Arc<SlotSpec>; SLOTS]> = LazyLock::new(|| {
    let items = |names: &[&'static str]| names.iter().copied().map(SlotItem::Builtin).collect();
    [
        Arc::new(SlotSpec {
            left: items(&["breadcrumb", "title"]),
            right: items(&["widgets", "search"]),
            ..SlotSpec::default()
        }),
        Arc::new(SlotSpec {
            rows: vec![SlotSpec {
                left: items(&["hint"]),
                right: items(&["cwd", "tokens"]),
                sep: " \u{B7} ".to_owned(),
                ..SlotSpec::default()
            }],
            ..SlotSpec::default()
        }),
        Arc::new(SlotSpec {
            left: items(&["eyes", "mode"]),
            sep: "  ".to_owned(),
            ..SlotSpec::default()
        }),
        Arc::new(SlotSpec {
            lines: start_lines(),
            ..SlotSpec::default()
        }),
        Arc::new(SlotSpec {
            left: items(&["activity"]),
            ..SlotSpec::default()
        }),
        // A tight edge drops items from the front of the right side, so
        // the model and the context share stay longest.
        Arc::new(SlotSpec {
            left: items(&["permission", "plan", "swarm", "agents", "tasks"]),
            right: items(&["thinking", "model", "context"]),
            sep: " \u{B7} ".to_owned(),
            ..SlotSpec::default()
        }),
    ]
});

/// The default start card: the mark over the brand, the labeled rows,
/// recent sessions, notices and a tip, with blank lines between the
/// groups.
fn start_lines() -> Vec<SlotItem> {
    let text = |text: &str, hl: Option<&str>| {
        SlotItem::Text(ChromeSpan {
            text: text.to_owned(),
            hl: hl.map(str::to_owned),
            ..ChromeSpan::default()
        })
    };
    let blank = || text("", None);
    vec![
        SlotItem::Builtin("mark"),
        SlotItem::Builtin("brand"),
        blank(),
        SlotItem::Builtin("model"),
        SlotItem::Builtin("cwd"),
        SlotItem::Builtin("permission"),
        SlotItem::Builtin("thinking"),
        blank(),
        SlotItem::Builtin("sessions"),
        SlotItem::Builtin("notices"),
        text(
            "Tip: While kage works, enter queues a message and ctrl+x stops the run to send it now.",
            Some("KageMuted"),
        ),
    ]
}

/// Every slot's spec at one point in time. The default value holds no
/// spec, so every slot paints its [`default_spec`].
#[derive(Clone, Debug, Default)]
pub struct SlotSpecs([Option<Arc<SlotSpec>>; SLOTS]);

impl SlotSpecs {
    /// The spec to paint for `slot`: the one set, or [`default_spec`].
    #[must_use]
    pub fn get(&self, slot: SlotName) -> Arc<SlotSpec> {
        self.0[slot.index()]
            .clone()
            .unwrap_or_else(|| default_spec(slot))
    }

    /// Replace the spec for `slot`, or `None` to restore
    /// [`default_spec`]. Hosts assemble chrome through this.
    pub fn set_spec(&mut self, slot: SlotName, spec: Option<Arc<SlotSpec>>) {
        self.0[slot.index()] = spec;
    }
}

/// The UI state the host keeps current for components.
#[derive(Clone, Debug, PartialEq)]
pub struct UiState {
    /// Terminal width in columns.
    pub width: u16,
    /// Model, thinking level, permission override and whether a run is
    /// in flight.
    pub state: SessionState,
    /// Token and cost totals, once the engine reported any.
    pub usage: Option<Usage>,
    /// Active session id.
    pub session_id: String,
    /// Active session title, if any.
    pub session_title: Option<String>,
    /// Working directory.
    pub cwd: String,
    /// Editor mode (`normal`, `insert` or `visual`).
    pub mode: String,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            width: DEFAULT_WIDTH,
            state: SessionState::default(),
            usage: None,
            session_id: String::new(),
            session_title: None,
            cwd: String::new(),
            mode: String::new(),
        }
    }
}

/// [`UiState`] shared by the host and the runtime.
pub type SharedUiState = Arc<Mutex<UiState>>;

/// Start card tips.
const TIPS: [&str; 8] = [
    "While kage works, enter queues a message and ctrl+x stops the run to send it now.",
    "Press up to pull a sent prompt back out of the queue and edit it.",
    "Press ctrl+f to search the conversation, then up and down to walk the matches.",
    "Press shift+enter for a newline, or ctrl+g to edit the prompt in $EDITOR.",
    "Press ctrl+o to fold the focused block, and alt+p or alt+n to move the focus.",
    "Start a prompt with ! to run a shell command. Type @ to complete a file path.",
    "Press ctrl+v to attach an image from the clipboard.",
    "/settings changes the theme, the editor style and more.",
];

/// The built-in slots with start tip number `tip`, counted around.
#[must_use]
pub fn default_specs(tip: usize) -> SlotSpecs {
    let mut slots = SlotSpecs::default();
    let mut start = (*slots.get(SlotName::Start)).clone();
    if let Some(SlotItem::Text(span)) = start.lines.last_mut() {
        span.text = format!("Tip: {}", TIPS[tip % TIPS.len()]);
    }
    slots.set_spec(SlotName::Start, Some(start.into()));
    slots
}

/// The specs packages set, by slot.
pub type PackageSlots = BTreeMap<SlotName, Arc<SlotSpec>>;

/// The slot specs in force and the UI state the host reports. Clones
/// share both.
#[derive(Clone, Debug, Default)]
pub struct Slots {
    base: SlotSpecs,
    packages: Arc<Mutex<PackageSlots>>,
    ui: SharedUiState,
}

impl Slots {
    /// Every slot's spec, for one frame.
    #[must_use]
    pub fn specs(&self) -> SlotSpecs {
        let mut specs = self.base.clone();
        for (slot, spec) in &*lock(&self.packages) {
            specs.set_spec(*slot, Some(Arc::clone(spec)));
        }
        specs
    }

    /// The specs packages set.
    #[must_use]
    pub fn packages(&self) -> PackageSlots {
        lock(&self.packages).clone()
    }

    /// Set what a package paints in `slot`, or restore the slot's own
    /// spec with `None`.
    pub fn set_package(&self, slot: SlotName, spec: Option<SlotSpec>) {
        let mut packages = lock(&self.packages);
        match spec {
            Some(spec) => packages.insert(slot, Arc::new(spec)),
            None => packages.remove(&slot),
        };
    }

    /// Replace every spec packages set.
    pub fn adopt(&self, packages: PackageSlots) {
        *lock(&self.packages) = packages;
    }

    /// The UI state the host reports.
    #[must_use]
    pub fn ui_state(&self) -> SharedUiState {
        Arc::clone(&self.ui)
    }

    /// Record the terminal width and editor mode.
    pub fn report(&self, width: u16, mode: &str) {
        let mut ui = lock(&self.ui);
        if ui.mode != mode {
            mode.clone_into(&mut ui.mode);
        }
        ui.width = width.max(1);
    }
}

impl From<SlotSpecs> for Slots {
    fn from(specs: SlotSpecs) -> Self {
        Self {
            base: specs,
            ..Self::default()
        }
    }
}
