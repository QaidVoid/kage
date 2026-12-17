#[cfg(not(target_os = "linux"))]
#[test]
fn unsupported_host_refuses_nonempty_sources() {
    use super::{CommandIds, Input, Role, check_inputs};
    let error = check_inputs(
        &[Input {
            root: std::path::Path::new("does-not-exist"),
            role: Role::User,
            schema: "struct Root {}",
        }],
        CommandIds::default(),
    )
    .err()
    .unwrap();
    assert_eq!(error.code, "unsupported-platform");
}

#[test]
fn capture_failure_categories_do_not_conflate_unreadable_and_invalid() {
    use super::InputError;

    let unavailable = [
        "invalid-root",
        "root-open",
        "root-stat",
        "not-regular",
        "source-alias",
        "source-changed",
        "project-root-changed",
        "source-missing",
        "source-open",
        "source-outside-root",
        "source-read",
        "source-stat",
        "source-utf8",
        "unsupported-open",
        "unsupported-platform",
        "unsupported-procfs",
    ];
    let invalid = [
        "byte-limit",
        "total-byte-limit",
        "file-limit",
        "root-limit",
        "decoded-limit",
        "token-limit",
        "nesting-limit",
        "invalid-theme",
        "schema-limit",
        "schema-root",
        "schema-declaration",
        "data-only",
        "imports-denied",
        "E0210",
        "check",
        "eval",
    ];
    let mismatch = unavailable
        .into_iter()
        .map(|code| (code, true))
        .chain(invalid.into_iter().map(|code| (code, false)))
        .filter(|&(code, expected)| {
            InputError::new(code, 0, 0, 0).is_source_unavailable() != expected
        })
        .collect::<Vec<_>>();
    assert!(mismatch.is_empty(), "{mismatch:?}");
}
