//! The hooks packages declare and the points they hook into.
//!
//! One [`HookRegistry`] holds the hook declarations of the loaded
//! packages, one layer per package in load order. A hook point is an
//! entry of [`crate::events::KNOWN_EVENTS`] or an event a package
//! declares. The kind of the point sets how handlers are called
//! ([`HookMode`]). `resources_discover` is a notification that
//! transforms, because each handler adds to the directories the ones
//! before it returned.
//!
//! The registry only holds data. [`crate::host`] calls the handlers.

use std::fmt;

use crate::events::KNOWN_EVENTS;
use crate::registry::Provenance;

/// How a hook point calls its handlers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum HookMode {
    /// Every matching handler runs; returns are observe effects only.
    Observe,
    /// Every matching handler receives the chained payload and may
    /// replace it.
    Transform,
    /// Every matching handler may deny or tighten.
    Guard,
}

impl HookMode {
    /// The mode name a view writes.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::Transform => "transform",
            Self::Guard => "guard",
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

    /// Whether this entry runs before `other`: a larger priority first,
    /// then the earlier load order.
    #[must_use]
    pub fn runs_before(&self, other: &Self) -> bool {
        if self.priority != other.priority {
            return self.priority > other.priority;
        }
        self.order < other.order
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
            if let Some(mode) = point_mode(event) {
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
                    mode: point_mode(&decl.event).unwrap_or(HookMode::Observe),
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
    pub fn begin(&mut self, event: &str, match_value: Option<&str>) -> Vec<HookEntry> {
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
        entries
    }
}

#[cfg(test)]
mod tests;
