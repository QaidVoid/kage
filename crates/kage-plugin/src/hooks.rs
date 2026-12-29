//! The dormant typed hook catalog and its dispatch.
//!
//! One [`HookRegistry`] merges the hook declarations of loaded Stav
//! packages, one layer per package in load order, over the same
//! provenance and sweep discipline as the command and key registry
//! ([`crate::registry`]). A hook point is an entry of
//! [`crate::events::KNOWN_EVENTS`]; each point kind maps to a dispatch
//! mode ([`HookMode`]): notification points observe, transform points
//! transform, predicate and veto points guard. `resources_discover`
//! maps to transform because its handlers feed directory sets to the
//! host instead of only reacting: an observe point ignores returns and
//! would erase the feature, and an elect point keeps only the first
//! contributor's paths, so the chained transform over the accumulated
//! directory set is the shape that keeps the documented union
//! semantics. Elect is otherwise a mode of the machinery with no
//! concrete catalog point yet; [`FIXTURE_ELECT_POINT`] exists for the
//! dispatch tests alone and no package can declare it.
//!
//! Declarations are data-only entries of `kage.plugin.stav` joined with
//! checked module addresses at activation, so handlers register when
//! their package loads. There is no run-time registration path: the
//! registry is mutated only by [`HookRegistry::merge_layer`], and a
//! handler cannot register through its return value, because the
//! decoder refuses every output outside the mode's typed effect shape.
//! A guard can only deny or tighten, and a guard that errors, runs out
//! of fuel or times out denies. Dispatch never runs package code
//! itself: the host snapshots a handler set with [`HookRegistry::begin`]
//! and runs it on the bounded workers under [`Fuel`], so no handler
//! performs I/O, runs on the UI thread or runs during paint. The live
//! path is wired by a later task; nothing shipped reaches this module.

use std::fmt;
use std::time::{Duration, Instant};

use crate::events::KNOWN_EVENTS;
use crate::registry::Provenance;

/// The elect point the dispatch tests drive. No host path fires it and
/// the package checker refuses it, because it is not a catalog point.
pub const FIXTURE_ELECT_POINT: &str = "elect_fixture";

/// The delay handler kind the delay tests drive, standing in for the
/// tool and provider handler kinds a later task declares. No package
/// can declare it, no host path fires it, and the package checker
/// refuses it, because no catalog point or entry block selects it; the
/// delay engine alone calls it.
pub const FIXTURE_DELAY_KIND: &str = "delay_fixture";

/// Cap on the delay one handler call may request. Handlers that need to wait longer loop the
/// request so cancellation stays responsive.
pub const DELAY_MS_MAX: i64 = 500;

/// The payload window of one hook call, in UTF-8 bytes. The request
/// path of a later task serializes the point's payload into this
/// window; the rehearsal fixtures stay far below it.
pub const PAYLOAD_BYTES: usize = 4096;

/// How many handlers one dispatch may call: one call per slot of the
/// bounded worker pool (two lanes of four).
pub const HOOK_CALLS: usize = 8;

/// The effect text window of one observe note or guard reason, in
/// UTF-8 bytes, shared with the preview output bound.
pub(crate) const EFFECT_BYTES: usize = 640;

/// The deadline budget one dispatch shares across its handler calls,
/// taken from the bounded worker budget.
#[must_use]
pub fn dispatch_budget() -> Duration {
    crate::typed_input::extension::dispatch::worker_budget()
}

/// How a hook point calls its handlers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum HookMode {
    /// Every matching handler runs; returns are observe effects only.
    Observe,
    /// Every matching handler receives the chained payload and may
    /// replace it.
    Transform,
    /// Every matching handler may deny or tighten; a fault denies.
    Guard,
    /// Handlers are asked in reverse load order and the first nonempty
    /// result wins.
    Elect,
    /// The fixture delay kind the delay engine drives in steps: the
    /// decode admits one positive delay per call and the host performs
    /// it off the worker. No registry point maps here.
    Delay,
}

impl HookMode {
    /// The mode name a view or a rehearsal row writes.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::Transform => "transform",
            Self::Guard => "guard",
            Self::Elect => "elect",
            Self::Delay => "delay",
        }
    }
}

impl fmt::Display for HookMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The mode of one catalog hook point, read from the event's dispatch
/// kind in [`KNOWN_EVENTS`]: notification to observe, transform to
/// transform, predicate and veto to guard. `resources_discover` maps
/// to transform for the reason the module documentation records.
#[must_use]
pub fn point_mode(event: &str) -> Option<HookMode> {
    let (_, kind, _) = KNOWN_EVENTS.iter().find(|(name, _, _)| *name == event)?;
    match *kind {
        "transform" => Some(HookMode::Transform),
        "predicate" | "veto" => Some(HookMode::Guard),
        // The only notification whose handlers feed the host data: the
        // module documentation records why it transforms.
        "notification" if event == "resources_discover" => Some(HookMode::Transform),
        "notification" => Some(HookMode::Observe),
        _ => None,
    }
}

/// The mode of `event` over the catalog points plus the fixture elect
/// point. Only the dispatch tests and the dormant rehearsal reach for
/// the fixture point; the package checker reads [`point_mode`] alone.
#[must_use]
pub fn point_mode_or_fixture(event: &str) -> Option<HookMode> {
    if event == FIXTURE_ELECT_POINT {
        return Some(HookMode::Elect);
    }
    point_mode(event)
}

/// Payload field each event matches patterns against.
const MATCH_FIELDS: &[(&str, &str)] = &[
    ("tool_call", "name"),
    ("tool_result", "name"),
    ("model_select", "next"),
    ("thinking_level_select", "next"),
    ("option_set", "name"),
    ("color_scheme", "name"),
    ("user", "match"),
];

/// The payload field an event matches patterns against.
#[must_use]
pub fn match_field(event: &str) -> Option<&'static str> {
    let (_, field) = MATCH_FIELDS.iter().find(|(name, _)| *name == event)?;
    Some(field)
}

/// The value a payload for `event` matches patterns against.
#[must_use]
pub fn match_value<'a>(event: &str, payload: &'a serde_json::Value) -> Option<&'a str> {
    payload
        .get(match_field(event)?)
        .and_then(serde_json::Value::as_str)
}

/// Whether `pattern` accepts `match_value`: `*` or the empty pattern
/// accepts everything, an exact pattern accepts its own string.
#[must_use]
pub fn pattern_accepts(pattern: &str, match_value: Option<&str>) -> bool {
    pattern.is_empty() || pattern == "*" || match_value.is_some_and(|m| m == pattern)
}

/// Whether `pattern` is a legal declaration for `event`. An event
/// without a match field accepts only the every-payload patterns.
#[must_use]
pub fn pattern_is_legal(event: &str, pattern: &str) -> bool {
    pattern_accepts(pattern, None)
        || (match_field(event).is_some() && !pattern.is_empty() && pattern != "*")
}

/// One named hook group of a package layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookGroupDecl {
    /// Group name, unique within its layer.
    pub name: String,
    /// Whether declaring the group clears the handlers it already
    /// holds. True by default, so a re-declared group replaces its
    /// handlers.
    pub clear: bool,
}

/// One hook handler declaration of a package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookDecl {
    /// Local handler name; the registry keys the entry as `owner.name`.
    /// On a removal this is the qualified id of the handler to remove.
    pub name: String,
    /// The hook point the handler subscribes to. A removal carries none.
    pub event: String,
    /// The checked module address the handler runs at. Present exactly
    /// when the declaration is not a removal.
    pub handler: Option<String>,
    /// The named group the handler joins, or empty for no group.
    pub group: String,
    /// The match pattern over the point's match value; empty or `*`
    /// accepts every payload of the point.
    pub pattern: String,
    /// Whether the handler is removed before its first call.
    pub once: bool,
    /// Run order within one point: a larger priority runs or is asked
    /// first.
    pub priority: i64,
    /// Whether the declaration removes an earlier handler of this id.
    pub remove: bool,
}

impl HookDecl {
    /// A removal of the handler `owner.name`.
    #[must_use]
    pub fn removal(qualified: impl Into<String>) -> Self {
        Self {
            name: qualified.into(),
            event: String::new(),
            handler: None,
            group: String::new(),
            pattern: String::new(),
            once: false,
            priority: 0,
            remove: true,
        }
    }
}

/// The hook declarations of one package: one layer, applied in load
/// order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HookDeclarations {
    /// Package owner the ids are qualified with.
    pub owner: String,
    /// Group declarations, in declaration order.
    pub groups: Vec<HookGroupDecl>,
    /// Handler declarations, in declaration order.
    pub hooks: Vec<HookDecl>,
    /// Custom events the package declares, `owner:local` to summary, so
    /// later layers may subscribe to them.
    pub events: std::collections::BTreeMap<String, String>,
}

/// Whether the event a declaration subscribes to is a known hook
/// point, a custom event the composition declares, or nothing the
/// host knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EventAdmission {
    /// A built-in hook point with this mode.
    Known(HookMode),
    /// A custom event: declared by a package of the composition at
    /// merge time, or a candidate the per-package check admits for
    /// the merge to decide. The emitted payload carries the match
    /// string, so any pattern is legal.
    Custom,
    /// Not a hook point and not declared.
    Unknown,
}

/// Why a package failed to check against the hook catalog or registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookCheckError {
    /// The declaration names an event that is not a hook point.
    UnknownEvent {
        /// The rejected event name.
        event: String,
        /// The package that declared it.
        owner: String,
    },
    /// The pattern is not legal for its point: an exact pattern on an
    /// event without a match field.
    BadPattern {
        /// The point the pattern was declared for.
        event: String,
        /// The rejected pattern.
        pattern: String,
        /// The package that declared it.
        owner: String,
    },
    /// A non-removal declaration carries no checked handler address.
    HandlerMissing {
        /// The local handler name.
        name: String,
        /// The package that declares the handler.
        owner: String,
    },
    /// Two declarations of one layer claim one handler id.
    DuplicateName {
        /// The contested id.
        name: String,
        /// The package that owns both declarations.
        owner: String,
    },
    /// A removal names a handler that does not exist.
    RemoveMissing {
        /// The qualified id the removal asks for.
        id: String,
    },
    /// Two removals of one handler inside one layer.
    DuplicateRemoval {
        /// The qualified id both removals name.
        id: String,
        /// The package that declares both removals.
        owner: String,
    },
    /// A handler joins a group its layer does not declare and that
    /// holds no handlers.
    UnknownGroup {
        /// The group name.
        group: String,
        /// The package that declares the handler.
        owner: String,
    },
    /// Two group declarations of one layer claim one group name.
    DuplicateGroup {
        /// The contested group name.
        group: String,
        /// The package that owns both declarations.
        owner: String,
    },
}

impl fmt::Display for HookCheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownEvent { event, owner } => {
                write!(
                    f,
                    "package {owner} declares a hook on the unknown event {event:?}"
                )
            }
            Self::BadPattern {
                event,
                pattern,
                owner,
            } => write!(
                f,
                "package {owner} declares the pattern {pattern:?} on {event}, \
                 which has no match key, so only '*' matches"
            ),
            Self::HandlerMissing { name, owner } => {
                write!(f, "hook handler {owner}.{name} declares no address")
            }
            Self::DuplicateName { name, owner } => write!(
                f,
                "package {owner} declares the hook handler {name:?} twice in one layer"
            ),
            Self::RemoveMissing { id } => {
                write!(
                    f,
                    "the removal of hook handler {id:?} names no declared handler"
                )
            }
            Self::DuplicateRemoval { id, owner } => write!(
                f,
                "package {owner} removes the hook handler {id:?} twice in one layer"
            ),
            Self::UnknownGroup { group, owner } => write!(
                f,
                "package {owner} joins the hook group {group:?}, \
                 which it does not declare and which holds no handlers"
            ),
            Self::DuplicateGroup { group, owner } => write!(
                f,
                "package {owner} declares the hook group {group:?} twice in one layer"
            ),
        }
    }
}

impl std::error::Error for HookCheckError {}

impl HookDeclarations {
    /// Check every declaration structurally: every addition carries a
    /// handler, every pattern is legal for its point, every group it
    /// joins is declared in this layer, and no id or group is claimed
    /// twice. A name outside the catalog points is a custom-event
    /// candidate the composition decides, so this per-package check
    /// admits it and the layered merge refuses a name no package of
    /// the composition declares.
    ///
    /// # Errors
    ///
    /// Returns the first failing declaration.
    pub fn check(&self) -> Result<(), HookCheckError> {
        self.check_against(&|event| {
            point_mode(event).map_or(EventAdmission::Custom, EventAdmission::Known)
        })
    }

    /// The shared structural check with the event lookup supplied, so
    /// the layered merge can admit the fixture elect point and the
    /// custom events the composition declares.
    fn check_against(&self, point: &dyn Fn(&str) -> EventAdmission) -> Result<(), HookCheckError> {
        let mut names: Vec<&str> = Vec::new();
        let mut removed: Vec<&str> = Vec::new();
        for (index, group) in self.groups.iter().enumerate() {
            if self.groups[..index]
                .iter()
                .any(|earlier| earlier.name == group.name)
            {
                return Err(HookCheckError::DuplicateGroup {
                    group: group.name.clone(),
                    owner: self.owner.clone(),
                });
            }
        }
        for decl in &self.hooks {
            if decl.remove {
                if removed.contains(&decl.name.as_str()) {
                    return Err(HookCheckError::DuplicateRemoval {
                        id: decl.name.clone(),
                        owner: self.owner.clone(),
                    });
                }
                removed.push(&decl.name);
                continue;
            }
            if names.contains(&decl.name.as_str()) {
                return Err(HookCheckError::DuplicateName {
                    name: decl.name.clone(),
                    owner: self.owner.clone(),
                });
            }
            names.push(&decl.name);
            if decl.handler.is_none() {
                return Err(HookCheckError::HandlerMissing {
                    name: decl.name.clone(),
                    owner: self.owner.clone(),
                });
            }
            let admission = point(&decl.event);
            if admission == EventAdmission::Unknown {
                return Err(HookCheckError::UnknownEvent {
                    event: decl.event.clone(),
                    owner: self.owner.clone(),
                });
            }
            let pattern_legal = match admission {
                EventAdmission::Known(_) => pattern_is_legal(&decl.event, &decl.pattern),
                EventAdmission::Custom => true,
                EventAdmission::Unknown => false,
            };
            if !pattern_legal {
                return Err(HookCheckError::BadPattern {
                    event: decl.event.clone(),
                    pattern: decl.pattern.clone(),
                    owner: self.owner.clone(),
                });
            }
            if !decl.group.is_empty() && !self.groups.iter().any(|group| group.name == decl.group) {
                return Err(HookCheckError::UnknownGroup {
                    group: decl.group.clone(),
                    owner: self.owner.clone(),
                });
            }
        }
        Ok(())
    }
}

/// One handler in the merged hook registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookEntry {
    /// Qualified id, `owner.name`.
    pub id: String,
    /// The hook point the handler subscribes to.
    pub event: String,
    /// The mode the point's kind maps to.
    pub mode: HookMode,
    /// The checked module address the handler runs at.
    pub handler: String,
    /// The named group the handler joined, if any.
    pub group: Option<String>,
    /// The match pattern over the point's match value.
    pub pattern: String,
    /// Whether the handler is removed before its first call.
    pub once: bool,
    /// Run order within one point: a larger priority runs first.
    pub priority: i64,
    /// Load position: the order the merge assigned the entry in, so a
    /// dispatch runs package load order, then declaration order within
    /// a package.
    pub order: u64,
    /// Where the entry came from.
    pub provenance: Provenance,
}

impl HookEntry {
    /// Whether the entry accepts `match_value`.
    #[must_use]
    pub fn accepts(&self, match_value: Option<&str>) -> bool {
        pattern_accepts(&self.pattern, match_value)
    }

    /// Whether `entry` runs before `other` at a point of this mode: a
    /// larger priority first, and among equal priorities the earlier
    /// load order first, except that an elect point asks the latest
    /// load order first.
    #[must_use]
    pub fn runs_before(&self, other: &Self) -> bool {
        if self.priority != other.priority {
            return self.priority > other.priority;
        }
        match self.mode {
            HookMode::Elect => self.order > other.order,
            _ => self.order < other.order,
        }
    }
}

/// The merged hook registry. The built-in layer sits at layer zero and
/// every package takes the next layer in load order. There is no
/// built-in hook layer today, so an empty registry starts every host.
#[derive(Clone, Debug, Default)]
pub struct HookRegistry {
    hooks: std::collections::BTreeMap<String, HookEntry>,
    events: std::collections::BTreeMap<String, String>,
    order: u64,
}

/// Shared handle to the hook registry a runtime and its loader hold.
pub type SharedHookRegistry = std::sync::Arc<std::sync::Mutex<HookRegistry>>;

/// Construct an empty shared hook registry.
#[must_use]
pub fn shared_hook_registry() -> SharedHookRegistry {
    std::sync::Arc::default()
}

impl HookRegistry {
    /// Every entry, in id order.
    pub fn entries(&self) -> impl Iterator<Item = &HookEntry> {
        self.hooks.values()
    }

    /// The entry with this qualified id.
    #[must_use]
    pub fn entry(&self, id: &str) -> Option<&HookEntry> {
        self.hooks.get(id)
    }

    /// The declared custom events, `owner:local` to summary.
    #[must_use]
    pub fn events(&self) -> &std::collections::BTreeMap<String, String> {
        &self.events
    }

    /// Whether `event` is a known hook point or a declared custom
    /// event, so a subscription may name it.
    #[must_use]
    pub fn has_event(&self, event: &str) -> bool {
        point_mode(event).is_some() || self.events.contains_key(event)
    }

    /// Declare the custom events the composition's descriptors list,
    /// `owner:local` to summary, before any layer merges, so a layer may
    /// subscribe to another package's event regardless of load order.
    /// The first summary declared for a name stands.
    pub fn declare_events(&mut self, events: &std::collections::BTreeMap<String, String>) {
        for (name, summary) in events {
            self.events
                .entry(name.clone())
                .or_insert_with(|| summary.clone());
        }
    }

    /// Every entry, in load order.
    #[must_use]
    pub fn in_load_order(&self) -> Vec<&HookEntry> {
        let mut out: Vec<&HookEntry> = self.hooks.values().collect();
        out.sort_unstable_by_key(|entry| entry.order);
        out
    }

    /// How many handlers subscribe to `event`.
    #[must_use]
    pub fn count(&self, event: &str) -> usize {
        self.hooks.values().filter(|e| e.event == event).count()
    }

    /// Apply `declarations` as layer `layer` after checking them. A
    /// later layer's handler replaces the same id silently. A reload
    /// drops the package's own earlier-layer handlers that this layer
    /// does not restate, so the layer's declarations are the package's
    /// whole contribution; layers of other owners keep everything. A
    /// declared group with `clear` drops every handler it holds
    /// before the layer's handlers join. Nothing is applied when the
    /// check fails.
    ///
    /// # Errors
    ///
    /// Returns the first failing declaration, named by its notation.
    pub fn merge_layer(
        &mut self,
        declarations: &HookDeclarations,
        layer: u64,
    ) -> Result<(), HookCheckError> {
        let declared = &self.events;
        declarations.check_against(&|event| {
            if let Some(mode) = point_mode_or_fixture(event) {
                return EventAdmission::Known(mode);
            }
            if declared.contains_key(event) {
                return EventAdmission::Custom;
            }
            EventAdmission::Unknown
        })?;
        Self::check_removals_exist(declarations, &self.hooks)?;
        Self::check_groups_joinable(declarations, &self.hooks, layer)?;
        for (name, summary) in &declarations.events {
            self.events
                .entry(name.clone())
                .or_insert_with(|| summary.clone());
        }
        let provenance = Provenance {
            layer,
            owner: declarations.owner.clone(),
            source: "kage.plugin.stav",
        };
        let restated: std::collections::BTreeSet<String> = declarations
            .hooks
            .iter()
            .filter(|decl| !decl.remove)
            .map(|decl| format!("{}.{}", declarations.owner, decl.name))
            .collect();
        let stale: Vec<String> = self
            .hooks
            .iter()
            .filter(|(id, entry)| {
                entry.provenance.owner == declarations.owner
                    && entry.provenance.layer < layer
                    && !restated.contains(*id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.hooks.remove(&id);
        }
        for group in &declarations.groups {
            if !group.clear {
                continue;
            }
            let dropped: Vec<String> = self
                .hooks
                .iter()
                .filter(|(_, entry)| entry.group.as_deref() == Some(group.name.as_str()))
                .map(|(id, _)| id.clone())
                .collect();
            for id in dropped {
                self.hooks.remove(&id);
            }
        }
        for decl in &declarations.hooks {
            let id = if decl.remove {
                decl.name.clone()
            } else {
                format!("{}.{}", declarations.owner, decl.name)
            };
            if decl.remove {
                self.hooks.remove(&id);
                continue;
            }
            let order = self.order;
            self.order += 1;
            self.hooks.insert(
                id.clone(),
                HookEntry {
                    id,
                    event: decl.event.clone(),
                    // A custom event dispatches as observe: handlers
                    // see the plain emitted payload.
                    mode: point_mode_or_fixture(&decl.event).unwrap_or(HookMode::Observe),
                    handler: decl.handler.clone().unwrap_or_default(),
                    group: (!decl.group.is_empty()).then(|| decl.group.clone()),
                    pattern: decl.pattern.clone(),
                    once: decl.once,
                    priority: decl.priority,
                    order,
                    provenance: provenance.clone(),
                },
            );
        }
        Ok(())
    }

    /// Whether every removal names a live handler or one the layer
    /// restates. Refused removals abort the whole merge.
    fn check_removals_exist(
        declarations: &HookDeclarations,
        hooks: &std::collections::BTreeMap<String, HookEntry>,
    ) -> Result<(), HookCheckError> {
        for decl in &declarations.hooks {
            if !decl.remove {
                continue;
            }
            let restated = declarations.hooks.iter().any(|other| {
                !other.remove && format!("{}.{}", declarations.owner, other.name) == decl.name
            });
            if !hooks.contains_key(&decl.name) && !restated {
                return Err(HookCheckError::RemoveMissing {
                    id: decl.name.clone(),
                });
            }
        }
        Ok(())
    }

    /// Whether every handler's group is declared in its layer or holds
    /// live entries from an earlier layer.
    fn check_groups_joinable(
        declarations: &HookDeclarations,
        hooks: &std::collections::BTreeMap<String, HookEntry>,
        layer: u64,
    ) -> Result<(), HookCheckError> {
        for decl in &declarations.hooks {
            if decl.remove || decl.group.is_empty() {
                continue;
            }
            let declared = declarations
                .groups
                .iter()
                .any(|group| group.name == decl.group);
            let live = hooks.values().any(|entry| {
                entry.group.as_deref() == Some(decl.group.as_str())
                    && entry.provenance.layer < layer
            });
            if !declared && !live {
                return Err(HookCheckError::UnknownGroup {
                    group: decl.group.clone(),
                    owner: declarations.owner.clone(),
                });
            }
        }
        Ok(())
    }

    /// Snapshot the handlers of `event` that accept `match_value`, in
    /// the run order of the point's mode, and remove the once handlers
    /// from the registry before their first call. A removal applied
    /// while this dispatch runs waits for the next dispatch.
    #[must_use]
    pub fn begin(&mut self, event: &str, match_value: Option<&str>) -> HookDispatch {
        let mode = point_mode_or_fixture(event).unwrap_or(HookMode::Observe);
        let mut entries: Vec<HookEntry> = self
            .hooks
            .values()
            .filter(|entry| entry.event == event && entry.accepts(match_value))
            .cloned()
            .collect();
        entries.sort_by(|a, b| {
            if a.runs_before(b) {
                std::cmp::Ordering::Less
            } else if b.runs_before(a) {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        });
        let once: Vec<String> = entries
            .iter()
            .filter(|entry| entry.once)
            .map(|entry| entry.id.clone())
            .collect();
        for id in once {
            self.hooks.remove(&id);
        }
        HookDispatch {
            event: event.to_owned(),
            mode,
            entries,
        }
    }
}

/// The handler set one dispatch runs over, captured by
/// [`HookRegistry::begin`]. The set is owned, so a registry change
/// that lands while the dispatch runs waits for the next dispatch.
#[derive(Clone, Debug)]
pub struct HookDispatch {
    event: String,
    mode: HookMode,
    entries: Vec<HookEntry>,
}

impl HookDispatch {
    /// The point's mode.
    #[must_use]
    pub fn mode(&self) -> HookMode {
        self.mode
    }

    /// The point's event name.
    #[must_use]
    pub fn event(&self) -> &str {
        &self.event
    }

    /// How many handlers the dispatch runs or asks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no handler matched.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Run the snapshot over `payload` under `fuel`, calling each
    /// handler through `call`. `default` is the built-in answer an
    /// elect point applies when no handler returns a result, and
    /// `turn` names the turn the provenance of a transform point
    /// records. No handler observes or changes the registry: a removal
    /// during this dispatch waits for the next one.
    #[must_use]
    pub fn run(
        &self,
        payload: &str,
        default: Option<&str>,
        turn: u64,
        fuel: Fuel,
        mut call: impl FnMut(&HookEntry, &str, &Fuel) -> Result<CallOutput, Fault>,
    ) -> Outcome {
        let mut outcome = Outcome {
            payload: payload.to_owned(),
            ..Outcome::default()
        };
        let mut remaining = fuel.calls;
        for entry in &self.entries {
            if remaining == 0 {
                outcome.record_exhausted(entry, Fault::OutOfFuel, self.mode);
                break;
            }
            if Instant::now() >= fuel.deadline {
                outcome.record_exhausted(entry, Fault::TimedOut, self.mode);
                break;
            }
            remaining -= 1;
            match call(entry, &outcome.payload, &fuel) {
                Ok(output) => {
                    if outcome.absorb(entry, output, turn, self.mode) {
                        break;
                    }
                }
                Err(fault) => {
                    outcome.failures.push(HandlerFault {
                        owner: entry.provenance.owner.clone(),
                        handler: entry.id.clone(),
                        fault,
                    });
                    if self.mode == HookMode::Guard {
                        outcome.verdict = Some(GuardOutcome {
                            owner: entry.provenance.owner.clone(),
                            verdict: GuardVerdict::Deny {
                                reason: "handler fault".to_owned(),
                            },
                        });
                        break;
                    }
                }
            }
        }
        if self.mode == HookMode::Elect && outcome.winner.is_none() {
            outcome.default_used = true;
            if let Some(default) = default {
                default.clone_into(&mut outcome.payload);
            }
        }
        outcome
    }
}

/// The fuel one dispatch spends: the deadline its handler calls share
/// and how many calls it may make.
#[derive(Clone, Copy, Debug)]
pub struct Fuel {
    /// Absolute deadline. A call the dispatch reaches after it counts
    /// as timed out.
    pub deadline: Instant,
    /// How many handler calls the dispatch may make.
    pub calls: usize,
}

impl Fuel {
    /// Fuel over the existing bounded worker budget: one shared
    /// deadline of 100 ms and one call per worker slot.
    #[must_use]
    pub fn budget() -> Self {
        Self {
            deadline: Instant::now() + dispatch_budget(),
            calls: HOOK_CALLS,
        }
    }
}

/// The typed output one handler call decodes into. The host validates
/// and applies these; no other shape crosses the boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallOutput {
    /// Observe effects the host applies: notes it may log, session
    /// effects it performs after the dispatch ends, and events the
    /// handlers emitted.
    Observe {
        /// Notes the host may log.
        notes: Vec<String>,
        /// Session effects the host performs after the call.
        session: Vec<crate::stav_sessions::SessionAction>,
        /// Events the handler emitted.
        emits: Vec<crate::emit::EmitAction>,
    },
    /// The replacement payload of a transform handler, unchanged when
    /// it equals its input.
    Replaced(String),
    /// The guard verdict; none allows the point.
    Verdict(Option<GuardVerdict>),
    /// The elect result; none counts as empty and asks the next
    /// handler.
    Result(Option<String>),
    /// One delay request the host performs off the worker before it
    /// asks the handler again; the notes decoded alongside it are
    /// logged before the wait starts. Only the fixture delay kind
    /// decodes to this.
    Delay(Duration, Vec<String>),
}

/// How one handler call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The handler raised, or its output failed validation.
    Raised(String),
    /// The dispatch ran out of fuel before the handler was asked.
    OutOfFuel,
    /// The deadline passed before the handler finished.
    TimedOut,
}

impl Fault {
    /// The fault name a view or a rehearsal row writes.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Raised(_) => "raised",
            Self::OutOfFuel => "fuel",
            Self::TimedOut => "timeout",
        }
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Raised(message) => write!(f, "raised: {message}"),
            Self::OutOfFuel => f.write_str("out of fuel"),
            Self::TimedOut => f.write_str("timed out"),
        }
    }
}

/// What a guard decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuardVerdict {
    /// Refuse the point's action with a human-facing reason.
    Deny {
        /// Why the action is refused.
        reason: String,
    },
    /// Run the action against a tightened target instead.
    Tighten {
        /// The tightened target.
        target: String,
    },
}

/// One observe note a handler returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    /// The package that returned the note.
    pub owner: String,
    /// The note text.
    pub text: String,
}

/// One guard decision with its owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuardOutcome {
    /// The package that decided.
    pub owner: String,
    /// What it decided.
    pub verdict: GuardVerdict,
}

/// One elect winner with its owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElectOutcome {
    /// The package that won.
    pub owner: String,
    /// The result that won.
    pub result: String,
}

/// One payload change of a transform point, with the turn it belongs
/// to. This is the request-change provenance the indicator reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerChange {
    /// The turn the change happened in.
    pub turn: u64,
    /// The package that changed the payload.
    pub owner: String,
    /// The qualified handler that changed it.
    pub handler: String,
    /// Payload size before the change, in bytes.
    pub before_bytes: usize,
    /// Payload size after the change, in bytes.
    pub after_bytes: usize,
}

/// One handler call that failed, with its owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandlerFault {
    /// The package that owns the handler.
    pub owner: String,
    /// The qualified handler.
    pub handler: String,
    /// How it failed.
    pub fault: Fault,
}

/// What one dispatch produced.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// The transform chain's final payload, or an elect point's
    /// winning result or built-in default. Every other mode leaves the
    /// payload as given.
    pub payload: String,
    /// Observe notes, in run order.
    pub notes: Vec<Note>,
    /// Session effects, in run order, each with its proposing
    /// package.
    pub session: Vec<crate::stav_sessions::OwnedSessionAction>,
    /// Emits, in run order, each with its proposing package.
    pub emits: Vec<crate::emit::OwnedEmitAction>,
    /// The guard decision, when one handler denied or tightened or a
    /// fault denied.
    pub verdict: Option<GuardOutcome>,
    /// The elect winner, when one handler returned a result.
    pub winner: Option<ElectOutcome>,
    /// Whether no elect handler returned a result and the built-in
    /// default applies.
    pub default_used: bool,
    /// Transform provenance: who changed the payload, in change order.
    pub changes: Vec<OwnerChange>,
    /// The handler calls that failed, in run order.
    pub failures: Vec<HandlerFault>,
}

impl Outcome {
    /// Absorb one handler output. Returns whether the dispatch stops
    /// here: a guard decision ends it, everything else continues.
    fn absorb(&mut self, entry: &HookEntry, output: CallOutput, turn: u64, mode: HookMode) -> bool {
        match (mode, output) {
            (
                HookMode::Observe,
                CallOutput::Observe {
                    notes,
                    session,
                    emits,
                },
            ) => {
                self.notes.extend(notes.into_iter().map(|text| Note {
                    owner: entry.provenance.owner.clone(),
                    text,
                }));
                self.session.extend(session.into_iter().map(|action| {
                    crate::stav_sessions::OwnedSessionAction {
                        owner: entry.provenance.owner.clone(),
                        action,
                    }
                }));
                self.emits.extend(
                    emits
                        .into_iter()
                        .map(|action| crate::emit::OwnedEmitAction {
                            owner: entry.provenance.owner.clone(),
                            action,
                        }),
                );
            }
            (HookMode::Transform, CallOutput::Replaced(next)) => {
                if next != self.payload {
                    self.changes.push(OwnerChange {
                        turn,
                        owner: entry.provenance.owner.clone(),
                        handler: entry.id.clone(),
                        before_bytes: self.payload.len(),
                        after_bytes: next.len(),
                    });
                    self.payload = next;
                }
            }
            (HookMode::Guard, CallOutput::Verdict(Some(verdict))) => {
                self.verdict = Some(GuardOutcome {
                    owner: entry.provenance.owner.clone(),
                    verdict,
                });
                return true;
            }
            (HookMode::Guard, CallOutput::Verdict(None))
            | (HookMode::Elect, CallOutput::Result(None)) => {}
            (HookMode::Elect, CallOutput::Result(Some(result))) => {
                self.winner = Some(ElectOutcome {
                    owner: entry.provenance.owner.clone(),
                    result,
                });
                self.payload = self.winner.as_ref().expect("just set").result.clone();
                return true;
            }
            (_, output) => {
                self.failures.push(HandlerFault {
                    owner: entry.provenance.owner.clone(),
                    handler: entry.id.clone(),
                    fault: Fault::Raised(format!("{} cannot absorb {output:?}", mode.as_str())),
                });
                if mode == HookMode::Guard {
                    self.verdict = Some(GuardOutcome {
                        owner: entry.provenance.owner.clone(),
                        verdict: GuardVerdict::Deny {
                            reason: "wrong output shape".to_owned(),
                        },
                    });
                    return true;
                }
            }
        }
        false
    }

    /// Record that the dispatch stopped before `entry` because the
    /// fuel or the deadline ran out. A guard point denies fail-closed.
    fn record_exhausted(&mut self, entry: &HookEntry, fault: Fault, mode: HookMode) {
        let name = fault.as_str().to_owned();
        self.failures.push(HandlerFault {
            owner: entry.provenance.owner.clone(),
            handler: entry.id.clone(),
            fault,
        });
        if mode == HookMode::Guard {
            self.verdict = Some(GuardOutcome {
                owner: entry.provenance.owner.clone(),
                verdict: GuardVerdict::Deny { reason: name },
            });
        }
    }
}

/// One compact expandable request-change indicator for a turn: a
/// summary line naming every contributing package once, and one detail
/// row per change to show when the indicator expands. An unchanged
/// turn produces none. The live surface that renders it folds on the
/// summary arrives with the request path; this is the fixture-level
/// shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestChangeIndicator {
    /// The turn the changes belong to.
    pub turn: u64,
    /// Package names, in first-change order, each once.
    pub owners: Vec<String>,
    /// One row per change, in change order.
    pub details: Vec<String>,
}

impl RequestChangeIndicator {
    /// The indicator for one turn's transform provenance, or `None`
    /// for a turn that changed nothing.
    #[must_use]
    pub fn for_changes(turn: u64, changes: &[OwnerChange]) -> Option<Self> {
        if changes.is_empty() {
            return None;
        }
        let mut owners: Vec<String> = Vec::new();
        for change in changes {
            if !owners.contains(&change.owner) {
                owners.push(change.owner.clone());
            }
        }
        let details = changes
            .iter()
            .map(|change| {
                format!(
                    "{}: {} -> {} bytes",
                    change.handler, change.before_bytes, change.after_bytes
                )
            })
            .collect();
        Some(Self {
            turn,
            owners,
            details,
        })
    }

    /// The compact folded line: every contributing package once.
    #[must_use]
    pub fn summary(&self) -> String {
        let count = self.details.len();
        let plural = if count == 1 { "" } else { "s" };
        format!(
            "request changed by {} ({count} change{plural})",
            self.owners.join(", ")
        )
    }
}

#[cfg(test)]
mod tests;
