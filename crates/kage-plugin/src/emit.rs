//! The emit effect: a package dispatches a named event to handlers.
//!
//! A handler proposes `emit(event, pattern, payload)` through its
//! return, in any of the three effect unions. The host decodes it
//! ([`decode_emit_variant`]), validates the payload JSON once, and a
//! delivery engine ([`EmitEngine`]) dispatches it to every registered
//! handler of the event that accepts the match value, the way a host
//! observe fire runs. An emitted delivery carries the emitter's
//! payload under the `emitted` tag of [`hook_input_value`], so a
//! handler reading a host field of a tagged input cannot read a field
//! an emission did not supply; a host delivery carries the event's
//! own payload under its own tag. Deliveries nest at most
//! [`MAX_EMIT_DEPTH`] deep, and a
//! faulting handler is logged and skipped while the outer chain
//! continues.
//!
//! No shipped engine path constructs an [`EmitEngine`] yet.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

use kage_core::sync::lock;
use stav::Value;

use crate::api::{LogLevel, SharedHostLog};
use crate::capabilities::Capability as GateCapability;
use crate::events::{KNOWN_EVENTS, required_capability};
use crate::hooks::{self, Fuel, HookRegistry};
use crate::typed_input::api::Capability;
use crate::typed_input::extension::Prepared;

/// Deepest allowed nesting of emit deliveries.
pub const MAX_EMIT_DEPTH: usize = 16;

/// The origin value an emitted delivery carries in its tag.
pub const EMITTED_ORIGIN: &str = "emitted";

/// Which side of one tagged delivery a value represents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryOrigin {
    /// A real host dispatch of the event.
    Host,
    /// An emit effect's delivery.
    Emitted,
}

/// One emit effect a handler proposed. The field names and defaults
/// are the interface's; the host validates every text at decode time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmitAction {
    /// The event name: a known host event or a custom event the
    /// emitting package declares.
    pub event: String,
    /// The match value: it filters handler patterns and is delivered
    /// as the match. Empty matches only patternless registrations.
    pub pattern: String,
    /// The plain-data JSON text, delivered unchanged to every
    /// handler.
    pub payload: String,
}

/// One emit action with the package that proposed it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedEmitAction {
    /// The package that proposed the emit.
    pub owner: String,
    /// The emit it proposed.
    pub action: EmitAction,
}

/// Decode one `emit` variant of the interface's effect unions. The
/// unions `emit` appears in are accepted by `ty`; a `ty` outside them,
/// or another variant name, is [`Ok(None)`] so the caller's own decode
/// falls through. A non-string field, a field outside the shape, a
/// text over its window, or a text carrying a control character is
/// the generic emit fault.
pub(crate) fn decode_emit_variant(
    ty: &str,
    name: &str,
    fields: &[(String, Value)],
) -> Result<Option<EmitAction>, hooks::Fault> {
    if !matches!(ty, "CommandEffect" | "ObserveEffect" | "TimerEffect") || name != "emit" {
        return Ok(None);
    }
    let malformed = || hooks::Fault::Raised("emit effect".to_owned());
    let field = |name: &str| -> Result<String, hooks::Fault> {
        match fields.iter().find(|(key, _)| key == name) {
            Some((_, Value::Str(text))) if text.len() <= window(name) => {
                if text.contains(|c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')) {
                    return Err(malformed());
                }
                Ok(text.clone())
            }
            None if name == "pattern" => Ok(String::new()),
            None if name == "payload" => Ok("{}".to_owned()),
            _ => Err(malformed()),
        }
    };
    Ok(Some(EmitAction {
        event: field("event")?,
        pattern: field("pattern")?,
        payload: field("payload")?,
    }))
}

/// The text window of one emit field: the effect text window for the
/// event name and pattern, the payload window for the payload.
fn window(field: &str) -> usize {
    if field == "payload" {
        hooks::PAYLOAD_BYTES
    } else {
        hooks::EFFECT_BYTES
    }
}

/// Whether `event` is a name the emit effect accepts: a known host
/// event or a custom event some package of the composition declares.
#[must_use]
pub fn emit_accepts(event: &str, declared: &BTreeSet<String>) -> bool {
    KNOWN_EVENTS.iter().any(|(name, _, _)| *name == event) || declared.contains(event)
}

/// Build the tagged `HookInput` value one delivery carries. A host
/// delivery of `turn_end` or `agent_end` spells the event's host
/// payload fields when the payload JSON carries them and falls back to
/// the whole-payload `host` tag when it does not; every other host
/// delivery takes the `host` tag. An emitted delivery takes the
/// `emitted` tag.
#[must_use]
pub fn hook_input_value(
    event: &str,
    matched: Option<&str>,
    payload: &str,
    origin: DeliveryOrigin,
    emitter: Option<&str>,
) -> Value {
    let json: serde_json::Value = serde_json::from_str(payload).unwrap_or_default();
    let matched = matched.unwrap_or_default().to_owned();
    if origin == DeliveryOrigin::Host {
        let typed = match event {
            "turn_end" => {
                let index = json.get("index").and_then(serde_json::Value::as_i64);
                let had = json
                    .get("had_tool_calls")
                    .and_then(serde_json::Value::as_bool);
                index.zip(had).map(|(index, had_tool_calls)| {
                    (
                        "turn_end",
                        vec![
                            ("index".to_owned(), Value::Int(index)),
                            ("had_tool_calls".to_owned(), Value::Bool(had_tool_calls)),
                        ],
                    )
                })
            }
            "agent_end" => json
                .get("ok")
                .and_then(serde_json::Value::as_bool)
                .map(|ok| ("agent_end", vec![("ok".to_owned(), Value::Bool(ok))])),
            _ => None,
        };
        if let Some((name, fields)) = typed {
            return variant(name, fields);
        }
        return variant(
            "host",
            vec![
                ("event".to_owned(), Value::Str(event.to_owned())),
                ("matched".to_owned(), Value::Str(matched)),
                ("payload".to_owned(), Value::Str(payload.to_owned())),
            ],
        );
    }
    variant(
        "emitted",
        vec![
            ("origin".to_owned(), Value::Str(EMITTED_ORIGIN.to_owned())),
            (
                "emitter".to_owned(),
                Value::Str(emitter.unwrap_or_default().to_owned()),
            ),
            ("event".to_owned(), Value::Str(event.to_owned())),
            ("matched".to_owned(), Value::Str(matched)),
            ("data".to_owned(), Value::Str(payload.to_owned())),
        ],
    )
}

/// One `HookInput` variant value.
fn variant(name: &str, fields: Vec<(String, Value)>) -> Value {
    Value::Variant {
        ty: "HookInput".into(),
        name: name.into(),
        fields: Some(fields),
    }
}

/// The shared emit depth counter. One count serves the whole composition so option-set
/// and theme re-entries of a later task can enter the same counter.
pub type SharedEmitDepth = Arc<std::sync::Mutex<usize>>;

/// Construct an empty shared emit depth.
#[must_use]
pub fn shared_emit_depth() -> SharedEmitDepth {
    Arc::new(std::sync::Mutex::new(0))
}

/// Enter one emit delivery level, or refuse with the rule when the
/// nesting is already at [`MAX_EMIT_DEPTH`]. The returned guard
/// decrements on every drop, so a faulting delivery cannot leak the
/// level.
///
/// # Errors
///
/// Refuses when nested deeper than [`MAX_EMIT_DEPTH`].
pub fn enter_depth(depth: &SharedEmitDepth) -> Result<EmitDepthGuard, String> {
    let mut current = lock(depth);
    if *current >= MAX_EMIT_DEPTH {
        return Err(format!("emit: nested deeper than {MAX_EMIT_DEPTH}"));
    }
    *current += 1;
    Ok(EmitDepthGuard {
        depth: Arc::clone(depth),
    })
}

/// Reset the shared depth to zero, the way a generation install or a
/// registry clear does.
pub fn reset_depth(depth: &SharedEmitDepth) {
    *lock(depth) = 0;
}

/// The drop guard one entered delivery level holds.
pub struct EmitDepthGuard {
    depth: SharedEmitDepth,
}

impl Drop for EmitDepthGuard {
    fn drop(&mut self) {
        let mut depth = lock(&self.depth);
        *depth = depth.saturating_sub(1);
    }
}

/// The verdict of the pre-delivery checks one emit passes.
enum DeliveryCheck {
    /// The delivery may run.
    Ok,
    /// The delivery is refused, naming its rule.
    Refuse {
        /// The refusal text, logged at Error and frozen in the
        /// outcome.
        refusal: String,
    },
    /// A context-gated delivery from an ungranted package: nothing
    /// is delivered, and the first attempt per package and event
    /// carries the warning text.
    Warn {
        /// The warning text; empty past the first attempt.
        warning: String,
    },
}

/// What one emit delivery produced.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EmitOutcome {
    /// The event the delivery dispatched.
    pub event: String,
    /// The package whose emit was delivered.
    pub emitter: String,
    /// The match value the delivery carried.
    pub matched: String,
    /// The qualified handler ids the delivery ran, in run order.
    pub ran: Vec<String>,
    /// The notes the handlers returned, in run order.
    pub notes: Vec<hooks::Note>,
    /// The session effects the handlers proposed, in run order.
    pub session: Vec<crate::stav_sessions::OwnedSessionAction>,
    /// The handler calls that failed, in run order.
    pub failures: Vec<hooks::HandlerFault>,
    /// The refusals the delivery or its nested emits produced, in
    /// order, each naming its rule.
    pub refusals: Vec<String>,
    /// Whether the context-gated warn-once fired for this delivery's
    /// emitter and event.
    pub warned: bool,
    /// The outcomes of the emits this level's handlers proposed, in
    /// the order they were delivered.
    pub nested: Vec<EmitOutcome>,
}

impl EmitOutcome {
    /// Every nested outcome, this one included, in delivery order.
    #[must_use]
    pub fn flatten(&self) -> Vec<&EmitOutcome> {
        let mut out = vec![self];
        for nested in &self.nested {
            out.extend(nested.flatten());
        }
        out
    }
}

/// The emit delivery engine over one merged hook registry and its
/// checked packages.
pub struct EmitEngine {
    registry: Arc<std::sync::Mutex<HookRegistry>>,
    packages: Vec<Arc<Prepared>>,
    sink: SharedHostLog,
    depth: SharedEmitDepth,
    warned: std::sync::Mutex<BTreeSet<(String, String)>>,
}

impl EmitEngine {
    /// Build an engine over the shared registry, its checked packages
    /// in load order, and the host log the notes and faults go to.
    #[must_use]
    pub fn new(
        registry: Arc<std::sync::Mutex<HookRegistry>>,
        packages: Vec<Arc<Prepared>>,
        sink: SharedHostLog,
    ) -> Self {
        Self {
            registry,
            packages,
            sink,
            depth: shared_emit_depth(),
            warned: std::sync::Mutex::new(BTreeSet::new()),
        }
    }

    /// The engine's shared depth, so a driver can reset it on a
    /// generation install.
    #[must_use]
    pub fn depth(&self) -> &SharedEmitDepth {
        &self.depth
    }

    /// Join one more checked package at the end of the load order,
    /// the way a mid-generation merge extends the leg's package set.
    /// Its declared events and handlers take part from the next
    /// delivery on.
    pub fn push_package(&mut self, package: Arc<Prepared>) {
        self.packages.push(package);
    }

    /// Every custom event name the engine's packages declare.
    #[must_use]
    pub fn declared_events(&self) -> BTreeSet<String> {
        self.packages
            .iter()
            .flat_map(|package| package.registration().events.keys().cloned())
            .collect()
    }

    /// Whether the package `owner` of this engine holds `context`.
    fn granted(&self, owner: &str) -> bool {
        self.packages
            .iter()
            .find(|package| package.registration().owner == owner)
            .is_some_and(|package| {
                package
                    .registration()
                    .capabilities
                    .contains(&Capability::Context)
            })
    }

    /// The pre-delivery checks one emit passes: the event name, the
    /// payload JSON, and the context gate of a conversation-bearing
    /// event. The warn-once state lives here, so a gated emitter is
    /// warned once per package and event however many deliveries it
    /// attempts.
    fn check_delivery(&self, owner: &str, action: &EmitAction) -> DeliveryCheck {
        if !emit_accepts(&action.event, &self.declared_events()) {
            return DeliveryCheck::Refuse {
                refusal: format!("emit: unknown event '{}'", action.event),
            };
        }
        if serde_json::from_str::<serde_json::Value>(&action.payload).is_err() {
            return DeliveryCheck::Refuse {
                refusal: "emit: payload is not valid JSON".to_owned(),
            };
        }
        if required_capability(&action.event) == Some(GateCapability::Context)
            && !self.granted(owner)
        {
            let warned = lock(&self.warned).insert((owner.to_owned(), action.event.clone()));
            return DeliveryCheck::Warn {
                warning: if warned {
                    format!(
                        "emit: event '{}' carries conversation text, so emitting it \
                         needs the context capability",
                        action.event
                    )
                } else {
                    String::new()
                },
            };
        }
        DeliveryCheck::Ok
    }

    /// Deliver one emit. The event must be known or declared, the
    /// payload must be JSON, and a context-gated event needs the
    /// emitter to hold `context` or the delivery warns once and
    /// delivers nothing. Nested emits the handlers propose are
    /// delivered under the same rules before the outcome returns, and
    /// the whole chain shares one time budget.
    pub fn emit(&mut self, owner: &str, action: &EmitAction) -> EmitOutcome {
        self.emit_until(owner, action, Fuel::budget().deadline)
    }

    #[allow(clippy::too_many_lines)]
    fn emit_until(&mut self, owner: &str, action: &EmitAction, deadline: Instant) -> EmitOutcome {
        let mut outcome = EmitOutcome {
            event: action.event.clone(),
            emitter: owner.to_owned(),
            matched: action.pattern.clone(),
            ..EmitOutcome::default()
        };
        match self.check_delivery(owner, action) {
            DeliveryCheck::Refuse { refusal } => {
                lock(&self.sink).log(LogLevel::Error, &refusal);
                outcome.refusals.push(refusal);
                return outcome;
            }
            DeliveryCheck::Warn { warning } => {
                if !warning.is_empty() {
                    lock(&self.sink).log(LogLevel::Warn, &warning);
                }
                outcome.warned = true;
                return outcome;
            }
            DeliveryCheck::Ok => {}
        }
        let guard = match enter_depth(&self.depth) {
            Ok(guard) => guard,
            Err(refusal) => {
                lock(&self.sink).log(LogLevel::Error, &refusal);
                outcome.refusals.push(refusal);
                return outcome;
            }
        };
        let matched = (!action.pattern.is_empty()).then_some(action.pattern.as_str());
        let dispatch = lock(&self.registry).begin(&action.event, matched);
        let fuel = Fuel {
            deadline,
            ..Fuel::budget()
        };
        let cancel = crate::typed_input::extension::CancelToken::new();
        let engine_packages = self.packages.clone();
        let sink = Arc::clone(&self.sink);
        let mut ran = Vec::new();
        let hook_outcome = dispatch.run(&action.payload, None, 1, fuel, |entry, payload, fuel| {
            ran.push(entry.id.clone());
            let package = engine_packages
                .iter()
                .find(|package| package.registration().owner == entry.provenance.owner)
                .ok_or_else(|| hooks::Fault::Raised("no package for this handler".to_owned()))?;
            let local = entry.id.rsplit('.').next().unwrap_or(entry.id.as_str());
            if package.registration().tagged_hooks.contains(local) {
                let value = hook_input_value(
                    &action.event,
                    matched,
                    payload,
                    DeliveryOrigin::Emitted,
                    Some(owner),
                );
                package.call_hook_tagged(
                    &entry.handler,
                    dispatch.mode(),
                    value,
                    fuel.deadline,
                    &cancel,
                )
            } else {
                package.call_hook(
                    &entry.handler,
                    dispatch.mode(),
                    payload,
                    fuel.deadline,
                    &cancel,
                )
            }
        });
        outcome.ran = ran;
        outcome.notes.clone_from(&hook_outcome.notes);
        outcome.session.clone_from(&hook_outcome.session);
        outcome.failures.clone_from(&hook_outcome.failures);
        for fault in &outcome.failures {
            lock(&sink).log(
                LogLevel::Error,
                &format!(
                    "plugin handler for '{}' raised: {}",
                    action.event, fault.fault
                ),
            );
        }
        for owned in hook_outcome.emits.clone() {
            let next = self.emit_until(&owned.owner, &owned.action, deadline);
            outcome.nested.push(next);
        }
        drop(guard);
        outcome
    }
}

/// The emit delivery one timer-driving host attaches to its
/// scheduler, so a timer handler's emit reaches the hook registry.
/// [`EmitEngine`] implements it.
pub trait EmitPerformer {
    /// Dispatch one emission proposed by `owner`'s timer handler.
    ///
    /// # Errors
    ///
    /// Returns the refusal text of the emission itself, which faults
    /// the raising entry like a raise inside the callback body.
    fn emit(&mut self, owner: &str, action: &EmitAction) -> Result<(), String>;

    /// Clear any nesting depth a retired generation left, so a fresh
    /// install starts at zero.
    fn reset(&mut self);
}

impl EmitPerformer for EmitEngine {
    fn emit(&mut self, owner: &str, action: &EmitAction) -> Result<(), String> {
        let outcome = EmitEngine::emit(self, owner, action);
        outcome.refusals.first().cloned().map_or(Ok(()), Err)
    }

    fn reset(&mut self) {
        reset_depth(&self.depth);
    }
}

#[cfg(test)]
mod tests;
