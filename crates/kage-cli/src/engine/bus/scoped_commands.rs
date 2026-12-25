//! Bus-driven scoped commands and capped event state. The harness
//! subscribes to the engine bus, offers `user_command` at a host gesture,
//! validates the whole batch, and delivers it synchronously outside
//! engine locks. A delivered proposal is held unapplied in the event
//! state for the attached editor, and one notice goes out through the
//! engine notice helper, so print mode keeps its stderr routing. Nothing
//! here sends a prompt, approves anything, or records a transcript line.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossbeam_channel::{Receiver, TrySendError, bounded};
use kage_core::SessionId;
use kage_core::protocol::{Event, HostEvent, NoticeLevel, RunOutcome, Usage};
use kage_plugin::typed_input::InputError;
use kage_plugin::typed_input::api::{Capability, Profile};
use kage_plugin::typed_input::extension::dispatch::{Binding, Dispatcher, Request};
use kage_plugin::typed_input::extension::state::{EventState, Facts, Scope};
use kage_plugin::typed_input::extension::{Prepared, Proposal};

use super::super::notice;
use super::prepared_preview::package;
use super::{Bus, SubscriptionId};

const WAIT: Duration = Duration::from_secs(20);
const INGRESS: usize = 8;

/// Usage facts gathered per session by one bus subscription.
type UsageFeed = Arc<Mutex<BTreeMap<SessionId, Usage>>>;

/// One finished run of an attached session, as the bus published it.
struct Ticket {
    binding: Binding,
    seq: u64,
}

/// Subscribe the run and usage feed of `owners`. Run tickets keep the
/// bus sequence number; usage facts accumulate per session for the
/// host to attach to its next record. Subscribers run under the bus
/// lock and only fill bounded channels and a small map.
fn subscribe(bus: &Bus, owners: &[&Binding]) -> (SubscriptionId, Receiver<Ticket>, UsageFeed) {
    let (tx, rx) = bounded(INGRESS);
    let facts: UsageFeed = Arc::new(Mutex::new(BTreeMap::new()));
    let recording = Arc::clone(&facts);
    let owners: Vec<_> = owners.iter().copied().cloned().collect();
    let subscription = bus.subscribe(Box::new(move |envelope| match &envelope.event {
        Event::Host(HostEvent::UsageUpdated { usage }) => {
            recording
                .lock()
                .expect("usage facts")
                .insert(envelope.session, *usage);
        }
        Event::Host(HostEvent::RunEnded {
            outcome: RunOutcome::Completed,
        }) => {
            if let Some(binding) = owners
                .iter()
                .find(|owner| owner.session() == envelope.session)
                && let Err(TrySendError::Full(_)) = tx.try_send(Ticket {
                    binding: binding.clone(),
                    seq: envelope.seq,
                })
            {
                // A full ingress drops the statistics of this run; it
                // never blocks the publishing thread.
            }
        }
        _ => {}
    }));
    (subscription, rx, facts)
}

/// Record one finished bus run of `owner` with the usage facts the
/// subscriber gathered, as the host would at a run boundary.
fn observe(scoped: &mut Scoped, usage: &UsageFeed, ticket: &Ticket) {
    let facts = Facts {
        run_ms: None,
        usage: usage
            .lock()
            .expect("usage facts")
            .get(&ticket.binding.session())
            .copied(),
        model: None,
    };
    scoped.observe_run("local-review", ticket.binding.session(), facts);
}

/// The engine-side host of scoped commands for one process.
struct Scoped {
    host: Dispatcher,
    state: EventState,
    generation: u64,
    runs: BTreeMap<SessionId, u64>,
}

impl Scoped {
    fn start(packages: Vec<Prepared>) -> Result<Self, String> {
        let mut host = Dispatcher::start().map_err(|error| error.to_string())?;
        host.install(packages)
            .map_err(|error| error.code().to_owned())?;
        Ok(Self {
            host,
            state: EventState::new(),
            generation: 1,
            runs: BTreeMap::new(),
        })
    }

    /// Attach one session. Rebinding revokes the previous attachment.
    fn attach(&mut self, session: SessionId) -> Result<Binding, String> {
        self.host
            .bind(session)
            .map_err(|error| error.code().to_owned())
    }

    /// Offer one gesture on a binding captured at publish time. The
    /// offer never waits for a worker.
    fn gesture(&mut self, binding: &Binding, id: &str, input: &str) -> Result<Request, InputError> {
        self.host.user_command(binding, id, input)
    }

    /// Stop one request. Cancelled work keeps its slot until drained.
    fn cancel(&mut self, request: &Request) {
        self.host.cancel(request);
    }

    /// Record one finished run of `owner` with host-supplied facts.
    /// The run ordinal is the session's own counter of finished runs,
    /// consumed at the run boundary, so the run's usage facts and a
    /// settle during that run land in one scope.
    fn observe_run(&mut self, owner: &str, session: SessionId, facts: Facts) {
        let run = {
            let run = self.runs.entry(session).or_default();
            let current = *run;
            *run += 1;
            current
        };
        let scope = Scope::new(owner, Profile::ExtensionV1, session, run, self.generation);
        self.state.record(scope, facts);
    }

    /// Validate and deliver one finished request synchronously. The
    /// dispatcher's replies arrive across sessions in completion order,
    /// so a reply of another session is left validated and ready in its
    /// own pending slot for its own settle call. The proposal lands in
    /// the event state of its own scope, unapplied for the attached
    /// editor, and one notice is published. Returns the delivered
    /// proposal, if the handler proposed one.
    ///
    /// # Errors
    ///
    /// Returns the dispatcher's wait, validation or delivery failure.
    fn settle(
        &mut self,
        bus: &Bus,
        request: &Request,
        id: &str,
        facts: Facts,
    ) -> Result<Option<Proposal>, String> {
        let mut session = None;
        let mut batch = Vec::new();
        loop {
            let delivered = self.host.deliver(request, |delivered, proposals| {
                session = Some(delivered);
                batch = proposals.to_vec();
            });
            match delivered {
                Ok(()) => break,
                Err(error) if error.code() == "dispatch-pending" => {
                    let completion = self.host.wait(WAIT).map_err(|error| error.to_string())?;
                    if completion.request.same(request) {
                        completion.result.map_err(|error| error.code().to_owned())?;
                    }
                }
                Err(error) => return Err(error.code().to_owned()),
            }
        }
        let session = session.expect("delivery names its session");
        let proposal = batch
            .iter()
            .find(|proposal| proposal.kind == Capability::DraftInsert)
            .cloned();
        let owner = id.split_once('.').map_or(id, |(owner, _)| owner);
        // The ordinal is the counter of already finished runs, so the
        // settle and the run-end facts share one scope.
        let run = *self.runs.entry(session).or_default();
        let scope = Scope::new(owner, Profile::ExtensionV1, session, run, self.generation);
        self.state.record(scope.clone(), facts);
        if let Some(proposal) = &proposal {
            self.state.hold(scope, proposal.clone());
        }
        if proposal.is_some() {
            notice(
                bus,
                session,
                NoticeLevel::Info,
                format!("{id} proposed a draft insertion for the attached editor"),
            );
        }
        Ok(proposal)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    /// Publish the usage of `session` and finish its run, then drain the
    /// subscriber the way a run boundary does.
    fn finish_run(bus: &Bus, session: SessionId, usage: Usage) {
        bus.publish(session, HostEvent::UsageUpdated { usage });
        bus.publish(
            session,
            HostEvent::RunEnded {
                outcome: RunOutcome::Completed,
            },
        );
    }

    fn recorder(bus: &Bus) -> mpsc::Receiver<kage_core::protocol::Envelope> {
        let (tx, rx) = mpsc::channel();
        bus.subscribe(Box::new(move |envelope| {
            let _ = tx.send(envelope.clone());
        }));
        rx
    }

    #[test]
    fn a_gesture_holds_its_proposal_publishes_one_notice_and_sends_nothing() {
        let bus = Bus::new();
        let mut scoped = Scoped::start(vec![package("Counted ")]).unwrap();
        let session = SessionId::new();
        let binding = scoped.attach(session).unwrap();
        let events = recorder(&bus);
        let request = scoped
            .gesture(&binding, "local-review.summarize", "draft prompt text")
            .unwrap();
        let proposal = scoped
            .settle(&bus, &request, "local-review.summarize", Facts::default())
            .unwrap()
            .expect("the handler proposed an insertion");
        assert_eq!(proposal.text, "Summarize draft prompt text");
        let scope = Scope::new("local-review", Profile::ExtensionV1, session, 0, 1);
        let entry = scoped.state.entry(&scope).unwrap();
        assert_eq!(entry.runs, 1);
        assert_eq!(entry.facts, Facts::default());
        assert_eq!(
            entry.held.as_ref().unwrap().text,
            "Summarize draft prompt text"
        );
        assert_eq!(
            scoped.state.take_held(&scope).unwrap().text,
            "Summarize draft prompt text"
        );
        let published: Vec<_> = events.try_iter().map(|envelope| envelope.event).collect();
        assert_eq!(published.len(), 1, "{published:?}");
        let kage_core::protocol::Event::Host(HostEvent::Notice {
            level,
            text,
            transient,
        }) = &published[0]
        else {
            panic!("only a notice may leave this path: {published:?}")
        };
        assert_eq!(*level, NoticeLevel::Info);
        assert!(!*transient);
        assert!(text.contains("local-review.summarize"), "{text}");
        assert!(!text.contains("Summarize"), "{text}");
        assert!(!text.contains("draft prompt text"), "{text}");
        // The record itself carries no prompt text.
        let rendered = format!("{:?}", scoped.state.entry(&scope).map(|e| e.runs));
        assert!(!rendered.contains("prompt"), "{rendered}");
    }

    #[test]
    fn usage_facts_and_overlapping_scopes_stay_in_their_own_summaries() {
        let bus = Bus::new();
        let mut scoped = Scoped::start(vec![package("Counted ")]).unwrap();
        let parent = SessionId::new();
        let child = SessionId::new();
        let parent_binding = scoped.attach(parent).unwrap();
        let child_binding = scoped.attach(child).unwrap();
        let (subscription, runs, usage) = subscribe(&bus, &[&parent_binding, &child_binding]);
        let mut totals = Usage::default();
        totals.total.input = 11;
        totals.total.output = 7;
        finish_run(&bus, parent, totals);
        bus.publish(
            child,
            HostEvent::RunEnded {
                outcome: RunOutcome::Completed,
            },
        );
        let parent_ticket = runs.recv_timeout(WAIT).unwrap();
        let child_ticket = runs.recv_timeout(WAIT).unwrap();
        assert_eq!(parent_ticket.seq, 2);
        assert_eq!(child_ticket.seq, 1);
        observe(&mut scoped, &usage, &parent_ticket);
        observe(&mut scoped, &usage, &child_ticket);
        // Each observe consumed the session's run counter: both usage
        // records sit at run 0, and the settles below land at run 1.
        let parent_scope = Scope::new("local-review", Profile::ExtensionV1, parent, 0, 1);
        let child_scope = Scope::new("local-review", Profile::ExtensionV1, child, 0, 1);
        assert_eq!(
            scoped.state.entry(&parent_scope).unwrap().facts.usage,
            Some(totals)
        );
        assert_eq!(scoped.state.entry(&child_scope).unwrap().facts.usage, None);
        assert_eq!(scoped.state.entry(&parent_scope).unwrap().runs, 1);
        assert_eq!(scoped.state.entry(&child_scope).unwrap().runs, 1);
        // Two overlapping gestures keep their held proposals apart.
        let parent_request = scoped
            .gesture(&parent_binding, "local-review.summarize", "parent input")
            .unwrap();
        let child_request = scoped
            .gesture(&child_binding, "local-review.summarize", "child input")
            .unwrap();
        let parent_held = scoped
            .settle(
                &bus,
                &parent_request,
                "local-review.summarize",
                Facts::default(),
            )
            .unwrap();
        let child_held = scoped
            .settle(
                &bus,
                &child_request,
                "local-review.summarize",
                Facts::default(),
            )
            .unwrap();
        assert_eq!(parent_held.unwrap().text, "Summarize parent input");
        assert_eq!(child_held.unwrap().text, "Summarize child input");
        let parent_held_scope = Scope::new("local-review", Profile::ExtensionV1, parent, 1, 1);
        let child_held_scope = Scope::new("local-review", Profile::ExtensionV1, child, 1, 1);
        assert_eq!(
            scoped
                .state
                .entry(&parent_held_scope)
                .unwrap()
                .held
                .as_ref()
                .unwrap()
                .text,
            "Summarize parent input"
        );
        assert_eq!(
            scoped
                .state
                .entry(&child_held_scope)
                .unwrap()
                .held
                .as_ref()
                .unwrap()
                .text,
            "Summarize child input"
        );
        assert_eq!(scoped.state.entry(&parent_held_scope).unwrap().runs, 1);
        assert_eq!(scoped.state.entry(&child_held_scope).unwrap().runs, 1);
        bus.unsubscribe(subscription);
    }

    #[test]
    fn a_cancelled_command_keeps_its_slot_until_drained_and_records_nothing() {
        let bus = Bus::new();
        let mut scoped = Scoped::start(vec![package("Counted ")]).unwrap();
        let session = SessionId::new();
        let binding = scoped.attach(session).unwrap();
        let events = recorder(&bus);
        let request = scoped
            .gesture(&binding, "local-review.summarize", "cancelled input")
            .unwrap();
        scoped.cancel(&request);
        assert_eq!(
            scoped
                .settle(&bus, &request, "local-review.summarize", Facts::default())
                .unwrap_err(),
            "preview-cancelled"
        );
        let scope = Scope::new("local-review", Profile::ExtensionV1, session, 0, 1);
        assert!(scoped.state.entry(&scope).is_none());
        assert!(events.try_iter().next().is_none());
        // The drained slot takes new work.
        let retry = scoped
            .gesture(&binding, "local-review.summarize", "later input")
            .unwrap();
        let proposal = scoped
            .settle(&bus, &retry, "local-review.summarize", Facts::default())
            .unwrap()
            .unwrap();
        assert_eq!(proposal.text, "Summarize later input");
        assert_eq!(scoped.state.entry(&scope).unwrap().runs, 1);
    }

    #[test]
    fn engine_notices_carry_levels_for_print_mode() {
        let bus = Bus::new();
        let session = SessionId::new();
        let events = recorder(&bus);
        notice(&bus, session, NoticeLevel::Info, "scoped info".into());
        notice(&bus, session, NoticeLevel::Warning, "scoped warning".into());
        notice(&bus, session, NoticeLevel::Error, "scoped error".into());
        let mut levels = Vec::new();
        for envelope in events.try_iter() {
            let kage_core::protocol::Event::Host(HostEvent::Notice {
                level,
                text,
                transient,
            }) = envelope.event
            else {
                panic!("a notice path published {:?}", envelope.event);
            };
            assert!(!transient);
            // Print mode renders every notice with the kage.notify shape.
            assert_eq!(
                kage_plugin::api::stderr_notice(&text),
                format!("kage: {text}")
            );
            levels.push(level);
        }
        assert_eq!(
            levels,
            [NoticeLevel::Info, NoticeLevel::Warning, NoticeLevel::Error]
        );
    }

    #[test]
    fn only_a_granted_command_id_can_be_offered() {
        let mut scoped = Scoped::start(vec![package("Counted ")]).unwrap();
        let binding = scoped.attach(SessionId::new()).unwrap();
        let refused = |scoped: &mut Scoped, id: &str| {
            scoped
                .gesture(&binding, id, "x")
                .err()
                .expect("the offer must refuse")
                .code()
        };
        assert_eq!(
            refused(&mut scoped, "local-review.finished"),
            "dispatch-command"
        );
        assert_eq!(refused(&mut scoped, "other.summarize"), "dispatch-command");
    }
}
