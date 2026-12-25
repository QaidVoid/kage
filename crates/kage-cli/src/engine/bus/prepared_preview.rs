use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, TrySendError, bounded};
use kage_core::protocol::{HostEvent, RunOutcome};
use kage_plugin::typed_input::api::{Capability, example};
use kage_plugin::typed_input::extension::dispatch::{Binding, Dispatcher, Request};
use kage_plugin::typed_input::extension::{ConsentV1, Prepared, inspect};

use super::{Bus, Event, SessionId};

const WAIT: Duration = Duration::from_secs(20);
const INGRESS: usize = 8;

struct Ticket {
    binding: Binding,
    published: Instant,
    seq: u64,
}

fn subscribe(
    bus: &Bus,
    owners: &[&Binding],
) -> (super::SubscriptionId, Receiver<Ticket>, Arc<AtomicUsize>) {
    let (tx, rx) = bounded(INGRESS);
    let lost = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&lost);
    let owners: Vec<_> = owners.iter().copied().cloned().collect();
    let subscription = bus.subscribe(Box::new(move |envelope| {
        if matches!(
            envelope.event,
            Event::Host(HostEvent::RunEnded {
                outcome: RunOutcome::Completed
            })
        ) && let Some(binding) = owners
            .iter()
            .find(|owner| owner.session() == envelope.session)
            && let Err(TrySendError::Full(_)) = tx.try_send(Ticket {
                binding: binding.clone(),
                published: Instant::now(),
                seq: envelope.seq,
            })
        {
            count.fetch_add(1, Ordering::Relaxed);
        }
    }));
    (subscription, rx, lost)
}

fn finish(bus: &Bus, id: SessionId) {
    bus.publish(
        id,
        HostEvent::RunEnded {
            outcome: RunOutcome::Completed,
        },
    );
}

pub(super) fn package(prefix: &str) -> Prepared {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("local-review");
    fs::create_dir_all(root.join("modules")).unwrap();
    let mut files = example(false);
    files[2].1 = files[2].1.replace("Finished ", prefix);
    for (name, body) in files {
        fs::write(root.join(name), body).unwrap();
    }
    let (descriptor, revision) = inspect(&root, "local-review").unwrap();
    let grants = descriptor.requests.iter().copied().collect::<Vec<_>>();
    let consent = ConsentV1 {
        root: &root,
        owner: &descriptor.owner,
        revision,
        grants: &grants,
    };
    Prepared::new(&consent, &[]).unwrap()
}

fn validate(host: &mut Dispatcher, rx: &Receiver<Ticket>) -> Request {
    let ticket = rx.recv_timeout(WAIT).unwrap();
    let request = host
        .finish(
            &ticket.binding,
            i64::try_from(ticket.seq).unwrap(),
            ticket.published,
        )
        .unwrap();
    let reply = host.wait(WAIT).unwrap();
    assert!(reply.request.same(&request));
    reply.result.unwrap();
    request
}

fn badge(host: &mut Dispatcher, request: &Request, owner: &Binding, text: &str) {
    let mut delivered = false;
    host.deliver(request, |session, batch| {
        assert_eq!(session, owner.session());
        let [badge] = batch else {
            panic!("expected exactly one badge");
        };
        assert_eq!(badge.owner, "local-review");
        assert_eq!(badge.kind, Capability::SessionStatus);
        assert_eq!(badge.text, text);
        delivered = true;
    })
    .unwrap();
    assert!(delivered);
}

#[test]
fn full_ingress_does_not_block_two_bus_publishers_and_recovers_after_drain() {
    let bus = Bus::new();
    let mut host = Dispatcher::start().unwrap();
    host.install(vec![package("Healthy ")]).unwrap();
    let a = host.bind(SessionId::new()).unwrap();
    let b = host.bind(SessionId::new()).unwrap();
    let (_, rx, lost) = subscribe(&bus, &[&a, &b]);
    thread::scope(|scope| {
        let (done, published) = bounded(2);
        for session in [a.session(), b.session()] {
            let done = done.clone();
            let bus = &bus;
            scope.spawn(move || {
                for _ in 0..512 {
                    finish(bus, session);
                }
                done.try_send(session).unwrap();
            });
        }
        published.recv_timeout(WAIT).unwrap();
        published.recv_timeout(WAIT).unwrap();
        assert_eq!(rx.len(), INGRESS);
        assert_eq!(lost.load(Ordering::Relaxed), 1024 - INGRESS);
        let mut seen = [0; 2];
        for ticket in rx.try_iter() {
            let index = usize::from(ticket.binding.session() == b.session());
            seen[index] += 1;
            assert_eq!(ticket.seq, seen[index]);
        }
    });
    bus.publish(a.session(), HostEvent::RunStarted);
    assert!(rx.is_empty());
    finish(&bus, b.session());
    let request = validate(&mut host, &rx);
    badge(&mut host, &request, &b, "Healthy 513 runs");
}

#[test]
fn queued_ticket_cannot_be_admitted_to_a_replacement_binding() {
    let bus = Bus::new();
    let mut host = Dispatcher::start().unwrap();
    host.install(vec![package("Stable ")]).unwrap();
    let session = SessionId::new();
    let old = host.bind(session).unwrap();
    let (subscription, rx, _) = subscribe(&bus, &[&old]);
    finish(&bus, session);
    bus.unsubscribe(subscription);
    bus.forget(session);
    let replacement = host.bind(session).unwrap();
    let stale = rx.recv_timeout(WAIT).unwrap();
    assert_eq!(stale.seq, 1);
    assert_eq!(
        host.finish(&stale.binding, 1, stale.published)
            .err()
            .unwrap()
            .code(),
        "dispatch-revoked"
    );
    host.revoke(&old);
    let (_, rx, _) = subscribe(&bus, &[&replacement]);
    finish(&bus, session);
    let request = validate(&mut host, &rx);
    badge(&mut host, &request, &replacement, "Stable 1 runs");
}

#[test]
fn a_held_mock_effect_cannot_cross_a_rebind_while_another_session_remains_pinned() {
    let bus = Bus::new();
    let mut host = Dispatcher::start().unwrap();
    host.install(vec![package("Old ")]).unwrap();
    let new = package("New ");
    let first = host.bind(SessionId::new()).unwrap();
    let other = host.bind(SessionId::new()).unwrap();
    let (subscription, rx, _) = subscribe(&bus, &[&first, &other]);
    finish(&bus, first.session());
    let held = validate(&mut host, &rx);
    thread::scope(|scope| {
        let (release, blocked) = bounded(0);
        let (started, parked) = bounded(0);
        let effect = scope.spawn(move || {
            started.send_timeout((), WAIT).unwrap();
            blocked.recv_timeout(WAIT).unwrap();
            held
        });
        parked.recv_timeout(WAIT).unwrap();
        host.install(vec![new]).unwrap();
        finish(&bus, other.session());
        let request = validate(&mut host, &rx);
        badge(&mut host, &request, &other, "Old 1 runs");
        bus.unsubscribe(subscription);
        host.revoke(&first);
        bus.forget(first.session());
        let replacement = host.bind(first.session()).unwrap();
        let (_, rx, _) = subscribe(&bus, &[&replacement, &other]);
        finish(&bus, replacement.session());
        let replacement_work = validate(&mut host, &rx);
        release.send_timeout((), WAIT).unwrap();
        let stale = effect.join().unwrap();
        assert_eq!(
            host.deliver(&stale, |_, _| panic!("stale effect"))
                .unwrap_err()
                .code(),
            "dispatch-stale"
        );
        badge(&mut host, &replacement_work, &replacement, "New 1 runs");
        finish(&bus, other.session());
        let request = validate(&mut host, &rx);
        badge(&mut host, &request, &other, "Old 2 runs");
    });
}
