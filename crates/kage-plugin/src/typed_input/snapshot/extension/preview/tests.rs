use std::fs;
use std::time::Duration;

use super::super::{api::example, inspect};
use super::*;

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

/// The example package extended with the `hook_events` capability, three
/// declared hooks over the catalog modes and the matching entry blocks.
fn hook_files() -> [(&'static str, String); 4] {
    let mut files = example(false);
    files[0].1 = files[0].1.replace(
        "capabilities = [draft_insert, session_status]",
        "capabilities = [draft_insert, session_status, hook_events, context]",
    );
    files[0].1 = files[0].1.replace(
        "api = 1",
        r#"api = 1
hooks = {
  grow = { event = "before_provider_request" },
  spy = { event = "tool_call" },
  gate = { event = "session_before_switch" },
  allow = { event = "session_before_fork" },
  tighten = { event = "should_stop_after_turn" },
}
"#,
    );
    files[1].1.push_str(
        "transform grow { run = review.grow }\n\
         hook spy { run = review.spy }\n\
         guard gate { run = review.gate }\n\
         guard allow { run = review.allow }\n\
         guard tighten { run = review.narrow }\n",
    );
    files[2].1.push_str(
        "fn grow(text: Str) -> Str = \"#{text}!\"\n\
         fn spy(text: Str) -> List<ObserveEffect> = [note(\"saw #{text}\")]\n\
         fn gate(text: Str) -> Option<GuardEffect> = deny(\"no\")\n\
         fn allow(text: Str) -> Option<GuardEffect> = none\n\
         fn narrow(text: Str) -> Option<GuardEffect> = tighten(\"main\")\n",
    );
    files
}

fn hook_package(owner: &str) -> Prepared {
    let mut files = hook_files();
    files[3].1 = files[3].1.replace("local-review", owner);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join(owner);
    fs::create_dir_all(root.join("modules")).unwrap();
    for (name, body) in &files {
        fs::write(root.join(name), body).unwrap();
    }
    let (_, revision) = inspect(&root, owner).unwrap();
    let consent = ConsentV1 {
        owner,
        root: &root,
        revision,
        grants: &[
            Capability::SessionStatus,
            Capability::DraftInsert,
            Capability::HookEvents,
            Capability::Context,
        ],
    };
    Prepared::new(&consent, &[]).unwrap()
}

fn hook_address(package: &Prepared, name: &str) -> String {
    package
        .registration()
        .hooks
        .hooks
        .iter()
        .find(|decl| decl.name == name)
        .unwrap()
        .handler
        .clone()
        .unwrap()
}

pub(super) fn package(owner: &str, files: [(&str, String); 4]) -> Prepared {
    checked_package(owner, files, &[]).unwrap()
}

fn checked_package(
    owner: &str,
    mut files: [(&str, String); 4],
    reserved: &[&str],
) -> Result<Prepared, InputError> {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join(owner);
    fs::create_dir_all(root.join("modules")).unwrap();
    files[3].1 = files[3].1.replace("local-review", owner);
    for (name, body) in files {
        fs::write(root.join(name), body).unwrap();
    }
    let (_, revision) = inspect(&root, owner).unwrap();
    let consent = ConsentV1 {
        owner,
        root: &root,
        revision,
        grants: &[Capability::SessionStatus, Capability::DraftInsert],
    };
    Prepared::new(&consent, reserved)
}

#[test]
fn preview_preparation_preserves_the_registration_checks() {
    let result = checked_package("sample", example(false), &["sample.summarize"]);
    assert_eq!(result.err().unwrap().code(), "reserved-command");
    let invalid = checked_package("sample", example(true), &[]);
    assert_eq!(invalid.err().unwrap().code(), "check");
}

pub(super) fn with_badge(owner: &str, text: &str) -> Prepared {
    let mut files = example(false);
    files[2].1 = files[2].1.replace("Finished #{count} runs", text);
    package(owner, files)
}

#[test]
fn only_the_registered_commands_and_finish_addresses_are_previewed() {
    let package = package("sample", example(false));
    let token = CancelToken::new();
    let command = |name| package.preview_command(name, "changes", deadline(), &token);
    for name in [
        "review.finished",
        "review.summarize",
        "sample.summarize",
        "missing",
    ] {
        assert_eq!(command(name).err().unwrap().code(), "preview-command");
    }
    let insert = command("summarize").unwrap().unwrap();
    assert_eq!(insert.owner, "sample");
    assert_eq!(insert.kind, Capability::DraftInsert);
    assert_eq!(insert.text, "Summarize changes");
    let result = Prepared::preview_finish(&[&package], 2, deadline(), &token).unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].revision, insert.revision);
    assert_eq!(result[0].owner, "sample");
    assert_eq!(result[0].kind, Capability::SessionStatus);
    assert_eq!(result[0].text, "Finished 2 runs");
}

#[test]
fn command_limits_count_utf8_bytes_before_and_after_the_call() {
    let mut files = example(false);
    files[2].1 = files[2].1.replace("Summarize ", &"x".repeat(128));
    let package = package("sample", files);
    let invoke =
        |text: &str| package.preview_command("summarize", text, deadline(), &CancelToken::new());
    let exact = "\u{e9}".repeat(256);
    assert_eq!(
        invoke(&exact).unwrap().unwrap().text,
        format!("{}{exact}", "x".repeat(128))
    );
    assert_eq!(
        invoke(&format!("{exact}!")).err().unwrap().code(),
        "preview-input-limit"
    );
    assert!(invoke("retry").is_ok());
}

#[test]
fn rejected_batches_do_not_return_earlier_results_or_prevent_retry() {
    let token = CancelToken::new();
    let mut packages = [
        with_badge("one", &"a".repeat(640)),
        with_badge("two", &"b".repeat(641)),
    ];
    let preview = |items: &[&Prepared]| Prepared::preview_finish(items, 0, deadline(), &token);
    let error = preview(&packages.each_ref()).err().unwrap();
    assert_eq!(error.code(), "preview-output-limit");
    assert_eq!(error.input, 1);
    assert!(!error.to_string().contains("bbbb"));
    packages[1] = with_badge("two", "new");
    let badges = preview(&packages.each_ref()).unwrap();
    assert_eq!(badges.len(), 2);
    assert_eq!(badges[0].text, "a".repeat(640));
    assert_eq!(badges[1].text, "new");
    packages[1] = with_badge("two", "loud\\ntext");
    assert_eq!(
        preview(&packages.each_ref()).err().unwrap().code(),
        "preview-output"
    );
}

#[test]
fn every_package_can_return_zero_or_one_proposal_only() {
    let token = CancelToken::new();
    let mut files = example(false);
    files[2].1 = files[2].1.replace("[insert(\"Summarize #{scope}\")]", "[]");
    files[1].1 = files[1].1.replace("on_finish = review.finished", "");
    let empty = package("empty", files);
    assert!(
        empty
            .preview_command("summarize", "", deadline(), &token)
            .unwrap()
            .is_none()
    );
    let mut files = example(false);
    files[2].1 = files[2].1.replace(
        "[insert(\"Summarize #{scope}\")]",
        "[insert(\"one\"), insert(\"two\")]",
    );
    let multiple = package("multiple", files);
    assert_eq!(
        multiple
            .preview_command("summarize", "", deadline(), &token)
            .err()
            .unwrap()
            .code(),
        "preview-output"
    );
    let result = Prepared::preview_finish(&[&empty, &multiple], 2, deadline(), &token).unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].owner, "multiple");
}

#[test]
fn a_finish_event_has_a_finite_unique_package_budget() {
    let mut packages =
        ["one", "two", "three", "four", "five"].map(|name| with_badge(name, &"b".repeat(640)));
    let preview =
        |items: &[&Prepared]| Prepared::preview_finish(items, 0, deadline(), &CancelToken::new());
    let batch = preview(&packages.each_ref()[..4]).unwrap();
    assert_eq!(batch.iter().map(|p| p.text.len()).sum::<usize>(), 2560);
    assert_eq!(
        preview(&packages.each_ref()).err().unwrap().code(),
        "preview-package-limit"
    );
    packages[1] = with_badge("one", "duplicate");
    assert_eq!(
        preview(&packages.each_ref()[..2]).err().unwrap().code(),
        "preview-duplicate-owner"
    );
}

#[test]
fn cancellation_deadlines_and_evaluator_failures_leave_the_program_reusable() {
    let mut files = example(false);
    files[2].1 = files[2]
        .1
        .replace("Summarize #{scope}", &"#{scope}".repeat(5));
    let package = package("sample", files);
    let stopped = CancelToken::new();
    stopped.cancel();
    let token = CancelToken::new();
    let invoke = |input: &str, deadline, cancel: &CancelToken| {
        package.preview_command("summarize", input, deadline, cancel)
    };
    assert_eq!(
        invoke("test", deadline(), &stopped).err().unwrap().code(),
        "preview-cancelled"
    );
    assert_eq!(
        invoke("test", Instant::now(), &token).err().unwrap().code(),
        "preview-deadline"
    );
    assert_eq!(
        invoke(&"a".repeat(512), deadline(), &token)
            .err()
            .unwrap()
            .code(),
        "preview-call"
    );
    assert_eq!(
        invoke("a", deadline(), &token).unwrap().unwrap().text,
        "aaaaa"
    );
    assert_eq!(
        Prepared::preview_finish(&[], 1, deadline(), &stopped)
            .err()
            .unwrap()
            .code(),
        "preview-cancelled"
    );
}

#[test]
fn a_641_byte_command_result_is_not_truncated() {
    let mut files = example(false);
    files[2].1 = files[2].1.replace("Summarize #{scope}", &"a".repeat(641));
    let prepared = package("long", files);
    let result = prepared.preview_command("summarize", "short", deadline(), &CancelToken::new());
    assert_eq!(result.err().unwrap().code(), "preview-output-limit");
}

#[test]
fn the_output_decoder_rejects_unexpected_kinds_and_fields() {
    let check = |ty: &str, name: &str, fields: Vec<(String, Value)>| {
        let value = Value::List(vec![Value::Variant {
            ty: ty.into(),
            name: name.into(),
            fields: Some(fields),
        }]);
        assert_eq!(
            decode(&value, Capability::SessionStatus)
                .unwrap_err()
                .code(),
            "preview-output"
        );
    };
    let field = || ("text".into(), Value::Str("a".into()));
    check("CommandEffect", "insert", vec![field()]);
    check("CommandEffect", "badge", vec![field()]);
    check("StatusEffect", "insert", vec![field()]);
    check("StatusEffect", "badge", vec![field(), field()]);
    check(
        "StatusEffect",
        "badge",
        vec![("text".into(), Value::Int(1))],
    );
}

#[test]
fn call_hook_decodes_each_modes_typed_output() {
    let package = hook_package("hooked");
    let token = CancelToken::new();
    let call = |name: &str, mode, payload: &str| {
        package
            .call_hook(
                &hook_address(&package, name),
                mode,
                payload,
                deadline(),
                &token,
            )
            .unwrap()
    };
    let notes = call("spy", crate::hooks::HookMode::Observe, "grep");
    assert_eq!(
        notes,
        crate::hooks::CallOutput::Observe {
            notes: vec!["saw grep".into()],
            session: Vec::new(),
            emits: Vec::new()
        }
    );
    let next = call("grow", crate::hooks::HookMode::Transform, "base");
    assert_eq!(next, crate::hooks::CallOutput::Replaced("base!".into()));
    let denied = call("gate", crate::hooks::HookMode::Guard, "");
    assert_eq!(
        denied,
        crate::hooks::CallOutput::Verdict(Some(crate::hooks::GuardVerdict::Deny {
            reason: "no".into(),
        }))
    );
    let tightened = call("tighten", crate::hooks::HookMode::Guard, "");
    assert_eq!(
        tightened,
        crate::hooks::CallOutput::Verdict(Some(crate::hooks::GuardVerdict::Tighten {
            target: "main".into(),
        }))
    );
    let allowed = call("allow", crate::hooks::HookMode::Guard, "");
    assert_eq!(allowed, crate::hooks::CallOutput::Verdict(None));
}

#[test]
fn a_hook_call_outside_its_bounds_is_a_raised_fault() {
    let package = hook_package("hooked");
    let token = CancelToken::new();
    let fault = |name: &str, mode, payload: &str| {
        package
            .call_hook(
                &hook_address(&package, name),
                mode,
                payload,
                deadline(),
                &token,
            )
            .unwrap_err()
    };
    let raised = |text: &str| crate::hooks::Fault::Raised(text.to_owned());
    assert_eq!(
        fault("grow", crate::hooks::HookMode::Observe, "base"),
        raised("hook output"),
        "a transform result is not a note list"
    );
    assert_eq!(
        fault("spy", crate::hooks::HookMode::Transform, "base"),
        raised("hook output"),
        "a note list is not a replacement payload"
    );
    assert_eq!(
        package
            .call_hook(
                "review.missing",
                crate::hooks::HookMode::Transform,
                "base",
                deadline(),
                &token
            )
            .unwrap_err(),
        raised("hook handler signature")
    );
    let oversized = "a".repeat(crate::hooks::PAYLOAD_BYTES + 1);
    assert_eq!(
        fault("grow", crate::hooks::HookMode::Transform, &oversized),
        raised("hook payload limit")
    );
}

#[test]
fn an_expired_deadline_times_out_and_a_stopped_token_raises() {
    let package = hook_package("hooked");
    let address = hook_address(&package, "grow");
    let fault = package
        .call_hook(
            &address,
            crate::hooks::HookMode::Transform,
            "base",
            Instant::now(),
            &CancelToken::new(),
        )
        .unwrap_err();
    assert_eq!(fault, crate::hooks::Fault::TimedOut);
    let stopped = CancelToken::new();
    stopped.cancel();
    let fault = package
        .call_hook(
            &address,
            crate::hooks::HookMode::Transform,
            "base",
            deadline(),
            &stopped,
        )
        .unwrap_err();
    assert_eq!(fault, crate::hooks::Fault::Raised("cancelled".to_owned()));
    assert!(
        package
            .call_hook(
                &address,
                crate::hooks::HookMode::Transform,
                "base",
                deadline(),
                &CancelToken::new()
            )
            .is_ok()
    );
}

/// A timer entry block prepares with no grants at all: like
/// projections, timers are grant-free and only the handler signature
/// (one `Str` input, `List<TimerEffect>` output) is checked.
#[test]
fn a_timer_prepares_without_any_capability() {
    let owner = "timer-sample";
    let mut files = example(false);
    files[0].1 = files[0].1.replace(
        "capabilities = [draft_insert, session_status]",
        "capabilities = []",
    );
    files[1].1 =
        "import \"./modules/review.stav\" as review\ntimer tick { run = review.tick }\n".to_owned();
    files[2].1 =
        "fn tick(payload: Str) -> List<TimerEffect> = [note(\"tick #{payload}\")]\n".to_owned();
    files[3].1 = files[3].1.replace("local-review", owner);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join(owner);
    fs::create_dir_all(root.join("modules")).unwrap();
    for (name, body) in &files {
        fs::write(root.join(name), body).unwrap();
    }
    let (_, revision) = inspect(&root, owner).unwrap();
    let consent = ConsentV1 {
        owner,
        root: &root,
        revision,
        grants: &[],
    };
    let package = Prepared::new(&consent, &[]).unwrap();
    assert!(
        package.registration().timers.contains_key("tick"),
        "the timer entry is registered grant-free"
    );
}
