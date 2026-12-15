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
