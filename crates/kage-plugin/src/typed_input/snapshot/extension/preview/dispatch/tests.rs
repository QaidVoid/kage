use std::fmt::Write as _;
use std::path::Path;
use std::thread::ThreadId;

use stav::{HostBuilder, HostFn, ImportRoot, MemoryLoader, RootSpec, Source};

use super::super::tests::{package, with_badge};
use super::*;
use crate::typed_input::api::{EXTENSION, example};

const WAIT: Duration = Duration::from_secs(5);

fn ready(host: &mut Dispatcher, request: &Request) {
    let completion = host.wait(WAIT).unwrap();
    assert!(completion.request.same(request));
    completion.result.unwrap();
}

fn failed(host: &mut Dispatcher, request: &Request, code: &str) {
    let completion = host.wait(WAIT).unwrap();
    assert!(completion.request.same(request));
    assert_eq!(completion.result.unwrap_err().code(), code);
    assert!(
        host.deliver(request, |_, _| panic!("failed batch delivered"))
            .is_err()
    );
}

#[test]
fn command_intent_selects_one_granted_package_and_cannot_be_replayed() {
    let mut host = Dispatcher::start().unwrap();
    host.install(vec![with_badge("one", "one"), with_badge("two", "two")])
        .unwrap();
    let binding = host.bind(SessionId::new()).unwrap();
    for id in [
        "one.finished",
        "summarize",
        "native.exit",
        "two.review.summarize",
    ] {
        assert!(host.user_command(&binding, id, "x").is_err());
    }
    assert!(
        host.user_command(&binding, "one.summarize", &"x".repeat(513))
            .is_err()
    );
    let request = host
        .user_command(&binding, "two.summarize", "/help")
        .unwrap();
    assert!(
        host.deliver(&request, |_, _| panic!("early delivery"))
            .is_err()
    );
    ready(&mut host, &request);
    assert!(host.finish(&binding, 0, Instant::now()).is_err());
    host.deliver(&request, |session, batch| {
        assert_eq!(binding.session(), session);
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].owner, "two");
        assert_eq!(batch[0].kind, Capability::DraftInsert);
        assert_eq!(batch[0].text, "Summarize /help");
    })
    .unwrap();
    let retry = host
        .user_command(&binding, "two.summarize", "again")
        .unwrap();
    ready(&mut host, &retry);
    host.cancel(&request);
    assert!(host.deliver(&request, |_, _| panic!("replay")).is_err());
    host.deliver(&retry, |_, batch| {
        assert_eq!(batch[0].text, "Summarize again");
    })
    .unwrap();
}

#[test]
fn a_bad_later_handler_rejects_every_badge_and_leaves_the_owner_usable() {
    let mut host = Dispatcher::start().unwrap();
    host.install(vec![
        with_badge("one", "ok"),
        with_badge("two", &"x".repeat(641)),
    ])
    .unwrap();
    let binding = host.bind(SessionId::new()).unwrap();
    let request = host.finish(&binding, 1, Instant::now()).unwrap();
    failed(&mut host, &request, "preview-output-limit");
    let retry = host
        .user_command(&binding, "one.summarize", "again")
        .unwrap();
    ready(&mut host, &retry);
    host.deliver(&retry, |_, batch| assert_eq!(batch.len(), 1))
        .unwrap();
}

#[test]
fn revoked_work_stays_charged_until_drained_even_across_rebinding() {
    let mut host = Dispatcher::start().unwrap();
    host.install(vec![with_badge("one", "ok")]).unwrap();
    let bindings: Vec<_> = (0..8)
        .map(|_| host.bind(SessionId::new()).unwrap())
        .collect();
    assert!(host.bind(SessionId::new()).is_err());
    for owner in &bindings {
        host.finish(owner, 0, Instant::now()).unwrap();
    }
    for owner in &bindings {
        host.revoke(owner);
    }
    let replacement = host.bind(SessionId::new()).unwrap();
    assert_eq!(
        host.finish(&replacement, 0, Instant::now())
            .err()
            .unwrap()
            .code(),
        "dispatch-full"
    );
    for _ in &bindings {
        assert!(host.wait(WAIT).unwrap().result.is_err());
    }
    let request = host.finish(&replacement, 1, Instant::now()).unwrap();
    ready(&mut host, &request);
    host.cancel(&request);
    assert!(host.deliver(&request, |_, _| panic!("cancelled")).is_err());
    let retry = host.finish(&replacement, 2, Instant::now()).unwrap();
    ready(&mut host, &retry);
    host.deliver(&retry, |_, batch| assert_eq!(batch[0].text, "ok"))
        .unwrap();
}

#[test]
fn invalid_install_and_pinned_retirement_preserve_the_current_generation() {
    let mut host = Dispatcher::start().unwrap();
    host.install(vec![with_badge("sample", "old")]).unwrap();
    let old = host.bind(SessionId::new()).unwrap();
    let retired = Arc::downgrade(&host.current);
    assert!(
        host.install(vec![with_badge("one", "a"), with_badge("ONE", "b")])
            .is_err()
    );
    let five = ["a", "b", "c", "d", "e"].map(|name| with_badge(name, "test"));
    assert!(host.install(Vec::from(five)).is_err());
    assert!(Arc::ptr_eq(&retired.upgrade().unwrap(), &host.current));
    host.install(vec![with_badge("sample", "new")]).unwrap();
    assert!(host.install(Vec::new()).is_err());
    let new = host.bind(SessionId::new()).unwrap();
    for (binding, value) in [(&old, "old"), (&new, "new")] {
        let request = host.finish(binding, 1, Instant::now()).unwrap();
        ready(&mut host, &request);
        host.deliver(&request, |_, batch| assert_eq!(batch[0].text, value))
            .unwrap();
    }
    let held = host.finish(&old, 1, Instant::now()).unwrap();
    ready(&mut host, &held);
    host.revoke(&old);
    assert!(retired.upgrade().is_none());
    assert!(host.deliver(&held, |_, _| panic!("retired")).is_err());
    host.install(Vec::new()).unwrap();
}

#[test]
fn publication_and_delivery_share_one_absolute_deadline() {
    let mut host = Dispatcher::start().unwrap();
    host.install(vec![with_badge("sample", "ok")]).unwrap();
    let owner = host.bind(SessionId::new()).unwrap();
    let now = Instant::now();
    for stamp in [now.checked_sub(BUDGET).unwrap(), now + WAIT] {
        assert!(host.finish(&owner, 1, stamp).is_err());
    }
    let call = host.finish(&owner, 1, now).unwrap();
    ready(&mut host, &call);
    thread::sleep(BUDGET);
    assert_eq!(
        host.deliver(&call, |_, _| panic!("late"))
            .unwrap_err()
            .code(),
        "preview-deadline"
    );
    let retry = host.finish(&owner, 1, Instant::now()).unwrap();
    ready(&mut host, &retry);
}

/// Only this test program can rendezvous inside the interpreter. The second
/// marker detects evaluation continuing after cancellation of the first.
fn marked_program(entered: Sender<ThreadId>, resume: Receiver<()>) -> Prepared {
    let mut prepared = package("sample", example(false));
    let mut files = example(false);
    files[2].1 = format!(
        "import \"fixture/probe\" as probe\n{}",
        files[2]
            .1
            .replace("#{count}", "#{probe.mark(probe.mark(count))}")
    );
    let root = Path::new("input");
    let loader = MemoryLoader::new()
        .with_file(root.join(files[1].0), files[1].1.clone())
        .with_file(root.join(files[2].0), files[2].1.clone());
    let mut builder = HostBuilder::new(loader);
    builder.module("fixture/probe").function(
        "mark",
        HostFn::new(move |value: i64| {
            entered.send_timeout(thread::current().id(), WAIT).unwrap();
            if value == 1 {
                resume.recv_timeout(WAIT).unwrap();
            }
            Ok(value)
        }),
    );
    let mut host = builder.build().unwrap();
    host.prelude.push(Source::new("schema", EXTENSION));
    let spec = RootSpec::new(
        "Root",
        vec![root.join("init.stav")],
        vec![ImportRoot::new(root)],
    );
    prepared.program = stav::check(&host, &spec)
        .unwrap()
        .prepare(&super::super::limits())
        .unwrap();
    prepared
}

#[test]
fn cancellation_inside_a_call_stops_the_next_step_and_reuses_the_worker() {
    let (entered, marker) = bounded(4);
    let (resume, release) = bounded(1);
    let mut host = Dispatcher::start().unwrap();
    host.install(vec![marked_program(entered, release)])
        .unwrap();
    let owner = host.bind(SessionId::new()).unwrap();
    let call = host.finish(&owner, 1, Instant::now()).unwrap();
    let original = marker.recv_timeout(WAIT).unwrap();
    assert!(host.wait(Duration::ZERO).is_err());
    host.cancel(&call);
    assert!(host.finish(&owner, 2, Instant::now()).is_err());
    resume.send(()).unwrap();
    failed(&mut host, &call, "preview-cancelled");
    assert!(marker.is_empty());
    let retry = host.finish(&owner, 2, Instant::now()).unwrap();
    ready(&mut host, &retry);
    assert_eq!(marker.recv_timeout(WAIT).unwrap(), original);
    assert_eq!(marker.recv_timeout(WAIT).unwrap(), original);
    host.deliver(&retry, |_, batch| {
        assert_eq!(batch[0].text, "Finished 2 runs");
    })
    .unwrap();
}

#[test]
fn evaluator_fuel_overrun_does_not_strand_the_worker() {
    let mut files = example(false);
    files[2].1 = files[2].1.replace("#{count}", "#{w6(count)}");
    let source = &mut files[2].1;
    source.push_str("fn w0(n: Int) -> Int = n + 1\n");
    source
        .push_str("fn add(a: Int,b: Int,c: Int,d: Int,e: Int,f: Int) -> Int = (a+b)+(c+d)+(e+f)\n");
    for i in 1..=6 {
        let j = i - 1;
        writeln!(
            source,
            "fn w{i}(n: Int) -> Int = add(w{j}(n),w{j}(n),w{j}(n),w{j}(n),w{j}(n),w{j}(n))"
        )
        .unwrap();
    }
    let mut host = Dispatcher::start().unwrap();
    let prepared = package("sample", files);
    let mut options = stav::CallOptions::default();
    options.limits = super::super::limits();
    let error = prepared
        .program
        .function::<(i64,), i64>("review.w6")
        .unwrap()
        .call(&options, (1,))
        .unwrap_err();
    assert_eq!(error.iter().next().unwrap().diagnostic.code, "E0611");
    host.install(vec![prepared]).unwrap();
    let owner = host.bind(SessionId::new()).unwrap();
    let call = host.finish(&owner, 1, Instant::now()).unwrap();
    let completion = host.wait(WAIT).unwrap();
    assert!(completion.request.same(&call));
    assert!(matches!(
        completion.result.unwrap_err().code(),
        "preview-call" | "preview-deadline"
    ));
    let retry = host.user_command(&owner, "sample.summarize", "ok").unwrap();
    ready(&mut host, &retry);
    host.deliver(&retry, |_, batch| assert_eq!(batch[0].text, "Summarize ok"))
        .unwrap();
}

#[test]
fn last_running_call_releases_the_retired_program_before_its_reply() {
    let (entered, marker) = bounded(2);
    let (resume, release) = bounded(1);
    let mut host = Dispatcher::start().unwrap();
    host.install(vec![marked_program(entered, release)])
        .unwrap();
    let old = host.bind(SessionId::new()).unwrap();
    let retired = Arc::downgrade(&host.current);
    let next = with_badge("sample", "replacement");
    let call = host.finish(&old, 1, Instant::now()).unwrap();
    marker.recv_timeout(WAIT).unwrap();
    host.install(vec![next]).unwrap();
    let new = host.bind(old.session()).unwrap();
    assert!(retired.upgrade().is_some());
    assert!(host.finish(&new, 2, Instant::now()).is_err());
    let other = host.bind(SessionId::new()).unwrap();
    let healthy = host.finish(&other, 2, Instant::now()).unwrap();
    ready(&mut host, &healthy);
    host.deliver(&healthy, |id, batch| {
        assert_eq!(other.session(), id);
        assert_eq!(batch[0].text, "replacement");
    })
    .unwrap();
    resume.send(()).unwrap();
    failed(&mut host, &call, "preview-cancelled");
    assert!(retired.upgrade().is_none());
    let retry = host.finish(&new, 3, Instant::now()).unwrap();
    ready(&mut host, &retry);
    host.deliver(&retry, |id, batch| {
        assert_eq!(old.session(), id);
        assert_eq!(batch[0].text, "replacement");
    })
    .unwrap();
}
