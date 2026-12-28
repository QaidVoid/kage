//! Capped event state for the native lifecycle. The host records finished
//! runs and holds checked proposals here; nothing in this module applies a
//! proposal, runs a package or reads a session. Records carry usage facts,
//! never prompt or proposal text beyond one held proposal per scope.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use kage_core::SessionId;
use kage_core::protocol::Usage;

use crate::typed_input::api::Profile;

use super::Proposal;

/// Stored scopes per package owner, the package budget of one generation.
const PACKAGES: usize = 4;
/// Stored scopes per checked profile, the profiles a native host mounts
/// at once; the descriptor profile records no events.
const PROFILES: usize = 4;
/// Stored scopes per session, the dispatcher's attachment budget.
const SESSIONS: usize = 8;
/// Stored scopes per run ordinal, the dispatcher's outstanding-slot budget.
const RUNS: usize = 8;
/// Stored scopes per binding generation: the current one and the one
/// still draining from a previous install.
const GENERATIONS: usize = 2;

/// The scope one event-state record belongs to. The host builds it from
/// the binding captured at publish time; nothing here looks a session up
/// again later.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Scope {
    /// Package name from the checked registration.
    pub owner: String,
    /// Checked profile the package was read as.
    pub profile: Profile,
    /// Session attached when the scope was captured.
    pub session: SessionId,
    /// Host-supplied run ordinal inside the session.
    pub run: u64,
    /// Binding generation the package was installed in.
    pub generation: u64,
}

impl Scope {
    /// Build the scope of one host observation.
    #[must_use]
    pub fn new(
        owner: impl Into<String>,
        profile: Profile,
        session: SessionId,
        run: u64,
        generation: u64,
    ) -> Self {
        Self {
            owner: owner.into(),
            profile,
            session,
            run,
            generation,
        }
    }
}

/// Host-supplied facts about one finished run. No package can supply or
/// read these, and no field carries conversation content.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Facts {
    /// Wall time the host measured for the run, in milliseconds.
    pub run_ms: Option<u64>,
    /// Usage totals the host measured, when reported.
    pub usage: Option<Usage>,
    /// Model identity the host selected, when known.
    pub model: Option<String>,
}

/// The record of one scope: observed run statistics plus at most one
/// checked proposal held for recovery. The record never applies a
/// proposal and never carries prompt text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Entry {
    /// Finished runs observed in this scope.
    pub runs: u64,
    /// Facts of the most recently observed run in this scope.
    pub facts: Facts,
    /// A checked proposal held unapplied because the draft raced it.
    pub held: Option<Proposal>,
}

/// The bounded event-state store. Records are keyed by
/// [`Scope`]; each key dimension keeps a fixed number of distinct values
/// and the oldest record leaves first, in first-inserted order. Dropping
/// the store drops every record with it; nothing outlives the host that
/// keeps it.
#[derive(Debug, Default)]
pub struct EventState {
    order: VecDeque<Scope>,
    entries: BTreeMap<Scope, Entry>,
}

impl EventState {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of scopes currently stored.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no scope is stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The record of `scope`, when one is stored.
    #[must_use]
    pub fn entry(&self, scope: &Scope) -> Option<&Entry> {
        self.entries.get(scope)
    }

    /// Record one finished run of `scope` with its facts. The first
    /// observation creates the record; later ones count and refresh the
    /// facts without moving the record's eviction age.
    pub fn record(&mut self, scope: Scope, facts: Facts) {
        let entry = self.entries.entry(scope.clone()).or_default();
        entry.runs = entry.runs.saturating_add(1);
        entry.facts = facts;
        if entry.runs == 1 {
            self.order.push_back(scope);
            self.enforce();
        }
    }

    /// Hold one checked proposal unapplied in `scope`, replacing any
    /// proposal held there before. The store applies nothing; recovery
    /// stays with the host that put the proposal here.
    pub fn hold(&mut self, scope: Scope, proposal: Proposal) {
        let fresh = !self.entries.contains_key(&scope);
        let entry = self.entries.entry(scope.clone()).or_default();
        entry.held = Some(proposal);
        if fresh {
            self.order.push_back(scope);
            self.enforce();
        }
    }

    /// Take the proposal held in `scope`, if any, leaving the rest of
    /// the record in place.
    pub fn take_held(&mut self, scope: &Scope) -> Option<Proposal> {
        let entry = self.entries.get_mut(scope)?;
        entry.held.take()
    }

    /// Drop every record of one binding generation, as the dispatcher
    /// retires its pin. Returns the number of dropped scopes.
    pub fn retire(&mut self, generation: u64) -> usize {
        let before = self.entries.len();
        self.order.retain(|scope| scope.generation != generation);
        self.entries
            .retain(|scope, _| scope.generation != generation);
        before - self.entries.len()
    }

    /// Evict oldest records until every key dimension is within its
    /// cap. Pops run from the global insertion front and stop only once
    /// no dimension is over its cap, so a record whose value an
    /// already-within-cap dimension loses may drop as collateral.
    fn enforce(&mut self) {
        while self.over_capacity() {
            let victim = self
                .order
                .pop_front()
                .expect("over capacity implies a stored record");
            self.entries.remove(&victim);
        }
    }

    /// Whether any key dimension holds more distinct values than its cap.
    fn over_capacity(&self) -> bool {
        let mut owners = BTreeSet::new();
        let mut profiles = BTreeSet::new();
        let mut sessions = BTreeSet::new();
        let mut runs = BTreeSet::new();
        let mut generations = BTreeSet::new();
        for scope in &self.order {
            owners.insert(&scope.owner);
            profiles.insert(scope.profile);
            sessions.insert(scope.session);
            runs.insert(scope.run);
            generations.insert(scope.generation);
            if owners.len() > PACKAGES
                || profiles.len() > PROFILES
                || sessions.len() > SESSIONS
                || runs.len() > RUNS
                || generations.len() > GENERATIONS
            {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(owner: &str, session: SessionId, run: u64, generation: u64) -> Scope {
        Scope::new(owner, Profile::ExtensionV1, session, run, generation)
    }

    fn facts(ms: u64) -> Facts {
        Facts {
            run_ms: Some(ms),
            usage: None,
            model: Some("test-model".into()),
        }
    }

    #[test]
    fn runs_count_and_refresh_without_resetting_the_first_observation_age() {
        let session = SessionId::new();
        let mut state = EventState::new();
        let first = scope("alpha", session, 1, 1);
        state.record(first.clone(), facts(10));
        state.record(first.clone(), facts(20));
        state.record(first.clone(), Facts::default());
        let entry = state.entry(&first).unwrap();
        assert_eq!(entry.runs, 3);
        assert_eq!(entry.facts, Facts::default());
        // The refreshed record is still the oldest and leaves first.
        state.record(scope("beta", session, 1, 1), facts(1));
        state.record(scope("gamma", session, 1, 1), facts(1));
        state.record(scope("delta", session, 1, 1), facts(1));
        assert_eq!(state.len(), 4);
        state.record(scope("epsilon", session, 1, 1), facts(1));
        assert!(state.entry(&first).is_none(), "alpha left first");
        assert_eq!(state.len(), 4);
        for owner in ["beta", "gamma", "delta", "epsilon"] {
            assert!(state.entry(&scope(owner, session, 1, 1)).is_some());
        }
    }

    #[test]
    fn omitting_usage_records_absence_without_error() {
        let session = SessionId::new();
        let mut state = EventState::new();
        let scope = scope("alpha", session, 1, 1);
        state.record(scope.clone(), Facts::default());
        let entry = state.entry(&scope).unwrap();
        assert_eq!(entry.runs, 1);
        assert_eq!(entry.facts.run_ms, None);
        assert_eq!(entry.facts.usage, None);
        assert_eq!(entry.facts.model, None);
    }

    #[test]
    fn a_zero_duration_run_is_recorded_as_a_fact() {
        let session = SessionId::new();
        let mut state = EventState::new();
        let scope = scope("alpha", session, 1, 1);
        state.record(scope.clone(), facts(0));
        assert_eq!(state.entry(&scope).unwrap().facts.run_ms, Some(0));
    }

    #[test]
    fn prompt_text_never_enters_a_record() {
        let session = SessionId::new();
        let mut state = EventState::new();
        let prompt = "secret prompt text";
        state.record(
            scope("alpha", session, 1, 1),
            Facts {
                run_ms: Some(0),
                usage: Some(kage_core::protocol::Usage::default()),
                model: Some("test-model".into()),
            },
        );
        let held_scope = scope("alpha", session, 2, 1);
        state.hold(
            held_scope.clone(),
            Proposal {
                owner: "alpha".into(),
                revision: [0; 32],
                kind: crate::typed_input::api::Capability::DraftInsert,
                text: "inserted text".into(),
                session: Vec::new(),
                emits: Vec::new(),
            },
        );
        for (stored, entry) in &state.entries {
            let rendered = format!("{stored:?} {entry:?}");
            assert!(!rendered.contains(prompt), "{rendered}");
        }
        assert_eq!(
            state
                .entry(&held_scope)
                .unwrap()
                .held
                .as_ref()
                .unwrap()
                .text,
            "inserted text"
        );
    }

    #[test]
    fn evicting_one_dimension_leaves_other_scopes_alone() {
        let session = SessionId::new();
        let other = SessionId::new();
        let mut state = EventState::new();
        // Four packages fill the owner cap for `session`; one more evicts
        // only that session's oldest owner.
        for owner in ["alpha", "beta", "gamma", "delta"] {
            state.record(scope(owner, session, 1, 1), facts(1));
        }
        state.record(scope("epsilon", other, 1, 1), facts(1));
        state.record(scope("epsilon", session, 1, 1), facts(1));
        assert!(state.entry(&scope("alpha", session, 1, 1)).is_none());
        for owner in ["beta", "gamma", "delta"] {
            assert!(state.entry(&scope(owner, session, 1, 1)).is_some());
        }
        assert!(state.entry(&scope("epsilon", other, 1, 1)).is_some());
    }

    #[test]
    fn each_key_dimension_evicts_its_own_oldest_first() {
        // Owner dimension.
        let session = SessionId::new();
        let mut state = EventState::new();
        for owner in ["a1", "a2", "a3", "a4", "a5"] {
            state.record(scope(owner, session, 1, 1), facts(1));
        }
        assert!(state.entry(&scope("a1", session, 1, 1)).is_none());
        for owner in ["a2", "a3", "a4", "a5"] {
            assert!(state.entry(&scope(owner, session, 1, 1)).is_some());
        }
        // Profile dimension: all five checked profiles, one scope each.
        let mut state = EventState::new();
        let profiles = [
            Profile::UserV1,
            Profile::ManagedV1,
            Profile::ProjectV1,
            Profile::DescriptorV1,
            Profile::ExtensionV1,
        ];
        for profile in profiles {
            state.record(Scope::new("alpha", profile, session, 1, 1), facts(1));
        }
        assert!(
            state
                .entry(&Scope::new("alpha", Profile::UserV1, session, 1, 1))
                .is_none()
        );
        assert_eq!(state.len(), 4);
        // Run dimension.
        let mut state = EventState::new();
        for run in 1..=9 {
            state.record(scope("alpha", session, run, 1), facts(1));
        }
        assert!(state.entry(&scope("alpha", session, 1, 1)).is_none());
        assert!(state.entry(&scope("alpha", session, 2, 1)).is_some());
        assert_eq!(state.len(), 8);
        // Session dimension.
        let mut state = EventState::new();
        let sessions: Vec<_> = (0..9).map(|_| SessionId::new()).collect();
        for session in &sessions {
            state.record(scope("alpha", *session, 1, 1), facts(1));
        }
        assert!(state.entry(&scope("alpha", sessions[0], 1, 1)).is_none());
        assert!(state.entry(&scope("alpha", sessions[1], 1, 1)).is_some());
        assert_eq!(state.len(), 8);
        // Generation dimension.
        let mut state = EventState::new();
        for generation in 1..=3 {
            state.record(scope("alpha", session, 1, generation), facts(1));
        }
        assert!(state.entry(&scope("alpha", session, 1, 1)).is_none());
        assert!(state.entry(&scope("alpha", session, 1, 2)).is_some());
        assert!(state.entry(&scope("alpha", session, 1, 3)).is_some());
    }

    #[test]
    fn held_proposals_are_recoverable_once_and_per_scope() {
        let session = SessionId::new();
        let mut state = EventState::new();
        let raced = scope("alpha", session, 1, 1);
        let other = scope("beta", session, 1, 1);
        let proposal = Proposal {
            owner: "alpha".into(),
            revision: [7; 32],
            kind: crate::typed_input::api::Capability::DraftInsert,
            text: "held".into(),
            session: Vec::new(),
            emits: Vec::new(),
        };
        state.hold(raced.clone(), proposal);
        state.record(other.clone(), facts(1));
        assert_eq!(
            state.entry(&raced).unwrap().held.as_ref().unwrap().text,
            "held"
        );
        assert!(state.entry(&other).unwrap().held.is_none());
        let taken = state.take_held(&raced).unwrap();
        assert_eq!(taken.text, "held");
        assert!(state.take_held(&raced).is_none());
        assert_eq!(state.entry(&raced).unwrap().runs, 0);
    }

    #[test]
    fn retirement_drops_every_record_of_one_generation() {
        let session = SessionId::new();
        let mut state = EventState::new();
        state.record(scope("alpha", session, 1, 1), facts(1));
        state.record(scope("alpha", session, 2, 1), facts(1));
        state.record(scope("beta", session, 1, 2), facts(1));
        assert_eq!(state.retire(1), 2);
        assert_eq!(state.len(), 1);
        assert!(state.entry(&scope("alpha", session, 1, 1)).is_none());
        assert!(state.entry(&scope("beta", session, 1, 2)).is_some());
        assert_eq!(state.retire(1), 0);
    }
}
