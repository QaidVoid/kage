//! The confined file operations behind `_kage/fs`.
//!
//! Every path resolves under the session workdir through
//! [`resolve_under`], so traversal, absolute escapes and symlink
//! escapes are refused before anything is touched. Reads are capped
//! and refuse files whose configured `read` deny globs match, and a
//! list prunes the paths those globs deny.

use std::fs;
use std::io::Read as _;
use std::path::Path;

use ignore::WalkBuilder;
use kage_acp::acp::{FsEntry, FsKind, FsListResult, FsOp, FsReadResult, FsRequest, FsResult};
use kage_core::permissions::{PermissionAction, PermissionsConfig};
use kage_jsonrpc::RpcError;
use kage_tools::resolve_under;

/// The literal permission consumed by native filesystem list and read.
pub(crate) const READ_RULE: &str = "read";

/// Entries one list returns before it reports `truncated`.
const MAX_ENTRIES: usize = 2_000;
/// Deepest level a list descends to, relative to the asked root.
const MAX_DEPTH: usize = 8;
/// Most bytes one read returns.
const READ_CAP: usize = 512 * 1024;

/// Runs `_kage/fs` for one session: `list` or `read`, confined to
/// `workdir`. A path that escapes the workdir and a read whose
/// configured `read` deny glob matches are both refused.
///
/// # Errors
///
/// Returns an [`RpcError`] when the path escapes the workdir, the read
/// is denied, or the file cannot be read.
pub(crate) fn handle(
    workdir: &Path,
    permissions: &PermissionsConfig,
    req: &FsRequest,
) -> Result<FsResult, RpcError> {
    let workdir = workdir
        .canonicalize()
        .map_err(|e| RpcError::new(-32602, format!("workdir {}: {e}", workdir.display())))?;
    let relative = if req.path.is_empty() { "." } else { &req.path };
    let target = resolve_under(&workdir, Path::new(relative))
        .map_err(|e| RpcError::new(-32602, e.to_string()))?;
    match req.op {
        FsOp::List => Ok(FsResult::List(list(&workdir, &target, permissions))),
        FsOp::Read => read(permissions, &workdir, &req.path, &target).map(FsResult::Read),
    }
}

/// Every subject a `read` deny may match for `path`: the canonical
/// input JSON for the requested spelling and the workdir-relative
/// spelling, plus the bare requested, relative and absolute paths for
/// rules written that way. Directories also match as `path/`.
fn read_subjects(workdir: &Path, requested: &str, path: &Path, is_dir: bool) -> Vec<String> {
    let mut subjects = vec![
        PermissionsConfig::read_subject(requested),
        requested.to_owned(),
    ];
    if let Ok(relative) = path.strip_prefix(workdir) {
        let relative = kage_core::fsutil::slashed(relative);
        subjects.push(PermissionsConfig::read_subject(&relative));
        subjects.push(relative);
    }
    let absolute = kage_core::fsutil::slashed(path);
    subjects.push(PermissionsConfig::read_subject(&absolute));
    subjects.push(absolute);
    if is_dir {
        let dirs: Vec<String> = subjects
            .iter()
            .filter(|subject| !subject.ends_with('/'))
            .map(|subject| format!("{subject}/"))
            .collect();
        subjects.extend(dirs);
    }
    subjects
}

/// Whether any subject of a path matches a configured `read` deny.
fn read_denied(permissions: &PermissionsConfig, subjects: &[String]) -> bool {
    subjects
        .iter()
        .any(|subject| permissions.check(READ_RULE, subject) == PermissionAction::Deny)
}

/// Lists `root` as a subtree of `workdir`, parents directly before
/// their children, sorted by name, until the entry or depth cap cuts
/// it short. Hidden entries are listed, but `.git` and paths the
/// ignore files exclude are not, and paths whose configured `read`
/// deny globs match are pruned with their subtree, matching the
/// read gate. Only denies apply: an allow never makes a path visible.
fn list(workdir: &Path, root: &Path, permissions: &PermissionsConfig) -> FsListResult {
    let mut result = FsListResult::default();
    let permissions = permissions.clone();
    let workdir = workdir.to_path_buf();
    let filter_workdir = workdir.clone();
    let walker = WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .add_custom_ignore_filename(".kageignore")
        .filter_entry(move |entry| {
            if entry.file_name() == ".git" {
                return false;
            }
            let path = entry.path();
            let requested = path.strip_prefix(&filter_workdir).map_or_else(
                |_| kage_core::fsutil::slashed(path),
                kage_core::fsutil::slashed,
            );
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            !read_denied(
                &permissions,
                &read_subjects(&filter_workdir, &requested, path, is_dir),
            )
        })
        .sort_by_file_name(std::ffi::OsStr::cmp)
        .max_depth(Some(MAX_DEPTH + 1))
        .build();
    for entry in walker {
        let Ok(entry) = entry else {
            result.truncated = true;
            continue;
        };
        if entry.depth() == 0 {
            continue;
        }
        if result.entries.len() >= MAX_ENTRIES {
            result.truncated = true;
            break;
        }
        if entry.depth() > MAX_DEPTH {
            result.truncated = true;
            continue;
        }
        let Ok(path) = entry.path().strip_prefix(&workdir) else {
            result.truncated = true;
            break;
        };
        let file_type = entry.file_type();
        let kind = if file_type.is_some_and(|t| t.is_dir()) {
            FsKind::Directory
        } else if file_type.is_some_and(|t| t.is_file()) {
            FsKind::File
        } else {
            FsKind::Other
        };
        let size = if kind == FsKind::File {
            entry.metadata().map_or(0, |meta| meta.len())
        } else {
            0
        };
        result.entries.push(FsEntry {
            path: kage_core::fsutil::slashed(path),
            kind,
            size,
        });
    }
    result
}

/// Reads `file` as UTF-8 text capped at [`READ_CAP`] bytes. A file
/// that is not valid UTF-8 comes back as a `binary` marker with no
/// content; a cut inside a trailing multi-byte character is trimmed
/// instead of calling the file binary.
fn read(
    permissions: &PermissionsConfig,
    workdir: &Path,
    requested: &str,
    file: &Path,
) -> Result<FsReadResult, RpcError> {
    if read_denied(permissions, &read_subjects(workdir, requested, file, false)) {
        return Err(RpcError::new(
            -32602,
            format!("denied by permissions: {}", file.display()),
        ));
    }
    let failed = |e: std::io::Error| RpcError::new(-32602, format!("{}: {e}", file.display()));
    let handle = open_regular(file)?;
    let len = handle.metadata().map_err(failed)?.len();
    let mut bytes = Vec::new();
    let taken = handle
        .take(READ_CAP as u64)
        .read_to_end(&mut bytes)
        .map_err(failed)?;
    let truncated = taken >= READ_CAP && len > taken as u64;
    let (content, binary) = match String::from_utf8(bytes) {
        Ok(text) => (text, false),
        Err(err) => {
            let valid = err.utf8_error().valid_up_to();
            let bytes = err.into_bytes();
            if truncated && bytes.len() - valid <= 3 {
                (String::from_utf8_lossy(&bytes[..valid]).into_owned(), false)
            } else {
                (String::new(), true)
            }
        }
    };
    Ok(FsReadResult {
        content,
        truncated,
        binary,
    })
}

/// The full size of `file` in bytes.
/// Opens `file` for reading when it is a regular file, judged by the
/// opened handle. On Unix the open does not wait, so a FIFO fails here
/// instead of blocking until something writes to it.
fn open_regular(file: &Path) -> Result<fs::File, RpcError> {
    let failed = |e: std::io::Error| RpcError::new(-32602, format!("{}: {e}", file.display()));
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits());
    }
    let handle = options.open(file).map_err(failed)?;
    if !handle.metadata().map_err(failed)?.is_file() {
        return Err(RpcError::new(
            -32602,
            format!("{}: not a regular file", file.display()),
        ));
    }
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kage_acp::acp::FsOp;
    use kage_core::permissions::ToolPermissionRules;

    fn request(op: FsOp, path: &str) -> FsRequest {
        FsRequest {
            session_id: "s1".into(),
            op,
            path: path.into(),
        }
    }

    fn deny_read(paths: &[&str]) -> PermissionsConfig {
        let mut permissions = PermissionsConfig::default();
        permissions.tools.insert(
            "read".into(),
            ToolPermissionRules {
                default: Some(PermissionAction::Allow),
                allow: Vec::new(),
                deny: paths.iter().map(|p| (*p).to_owned()).collect(),
            },
        );
        permissions
    }

    /// A FIFO in the workdir fails at once instead of blocking the
    /// request until something writes to it.
    #[cfg(unix)]
    #[test]
    fn a_fifo_is_refused_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let err = read(&PermissionsConfig::default(), dir.path(), "pipe", &fifo).unwrap_err();
        assert!(
            err.message.contains("not a regular file"),
            "{}",
            err.message
        );
    }
    #[test]
    fn list_walks_the_tree_parents_before_children() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src/deep")).unwrap();
        fs::write(dir.path().join("src/b.rs"), "b").unwrap();
        fs::write(dir.path().join("src/deep/c.txt"), "c").unwrap();
        fs::write(dir.path().join("a.md"), "a").unwrap();

        let out = handle(
            dir.path(),
            &PermissionsConfig::default(),
            &request(FsOp::List, ""),
        )
        .unwrap();
        let FsResult::List(list) = out else {
            panic!("expected a list result");
        };
        assert!(!list.truncated);
        let paths: Vec<&str> = list.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            ["a.md", "src", "src/b.rs", "src/deep", "src/deep/c.txt"]
        );
        let src = &list.entries[1];
        assert_eq!(src.kind, FsKind::Directory);
        assert_eq!(src.size, 0);
        assert_eq!(list.entries[2].size, 1);
    }

    #[test]
    fn list_skips_git_and_gitignored_paths() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".git/objects")).unwrap();
        fs::write(dir.path().join(".git/HEAD"), "ref").unwrap();
        fs::write(dir.path().join(".gitignore"), "target/\n").unwrap();
        fs::create_dir_all(dir.path().join("target/debug")).unwrap();
        fs::write(dir.path().join("target/debug/kage"), "bin").unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/lib.rs"), "lib").unwrap();

        let out = handle(
            dir.path(),
            &PermissionsConfig::default(),
            &request(FsOp::List, ""),
        )
        .unwrap();
        let FsResult::List(list) = out else {
            panic!("expected a list result");
        };
        let paths: Vec<&str> = list.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, [".gitignore", "src", "src/lib.rs"]);
    }

    #[test]
    fn list_stops_at_the_entry_cap_and_reports_truncated() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..(MAX_ENTRIES + 10) {
            fs::write(dir.path().join(format!("f{i:05}")), "x").unwrap();
        }
        let out = handle(
            dir.path(),
            &PermissionsConfig::default(),
            &request(FsOp::List, ""),
        )
        .unwrap();
        let FsResult::List(list) = out else {
            panic!("expected a list result");
        };
        assert_eq!(list.entries.len(), MAX_ENTRIES);
        assert!(list.truncated);
    }

    #[test]
    fn list_stops_at_the_depth_cap_instead_of_hanging() {
        let dir = tempfile::tempdir().unwrap();
        let mut deep = dir.path().to_path_buf();
        for i in 0..40 {
            deep = deep.join(format!("d{i}"));
        }
        fs::create_dir_all(&deep).unwrap();
        let out = handle(
            dir.path(),
            &PermissionsConfig::default(),
            &request(FsOp::List, ""),
        )
        .unwrap();
        let FsResult::List(list) = out else {
            panic!("expected a list result");
        };
        assert!(list.truncated);
        assert_eq!(list.entries.len(), MAX_DEPTH);
    }

    #[test]
    fn read_returns_text_and_the_truncation_flag() {
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small.txt");
        fs::write(&small, "hello").unwrap();
        let big = dir.path().join("big.txt");
        fs::write(&big, "x".repeat(READ_CAP + 10)).unwrap();

        let out = handle(
            dir.path(),
            &PermissionsConfig::default(),
            &request(FsOp::Read, "small.txt"),
        )
        .unwrap();
        let FsResult::Read(file) = out else {
            panic!("expected a read result");
        };
        assert_eq!(file.content, "hello");
        assert!(!file.truncated && !file.binary);

        let out = handle(
            dir.path(),
            &PermissionsConfig::default(),
            &request(FsOp::Read, "big.txt"),
        )
        .unwrap();
        let FsResult::Read(file) = out else {
            panic!("expected a read result");
        };
        assert_eq!(file.content.len(), READ_CAP);
        assert!(file.truncated && !file.binary);
    }

    #[test]
    fn read_reports_binary_files_without_content() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("blob.bin"), [0xff, 0xfe, 0x00, 0x01]).unwrap();
        let out = handle(
            dir.path(),
            &PermissionsConfig::default(),
            &request(FsOp::Read, "blob.bin"),
        )
        .unwrap();
        let FsResult::Read(file) = out else {
            panic!("expected a read result");
        };
        assert!(file.binary);
        assert!(file.content.is_empty());
        assert!(!file.truncated);
    }

    #[test]
    fn read_trims_a_cut_character_instead_of_calling_the_file_binary() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!("{}{}", "x".repeat(READ_CAP - 1), "\u{00e9}");
        fs::write(dir.path().join("utf.txt"), &text).unwrap();
        let out = handle(
            dir.path(),
            &PermissionsConfig::default(),
            &request(FsOp::Read, "utf.txt"),
        )
        .unwrap();
        let FsResult::Read(file) = out else {
            panic!("expected a read result");
        };
        assert!(file.truncated);
        assert!(!file.binary);
        assert_eq!(file.content.len(), READ_CAP - 1);
    }

    #[test]
    fn a_deny_glob_refuses_the_read() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("secrets")).unwrap();
        fs::write(dir.path().join("secrets/key.txt"), "k").unwrap();
        let permissions = deny_read(&["**/secrets/**"]);
        let out = handle(
            dir.path(),
            &permissions,
            &request(FsOp::Read, "secrets/key.txt"),
        );
        let err = out.unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("denied by permissions"));
    }

    #[test]
    fn a_deny_glob_hides_the_subtree_from_the_list() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("secrets")).unwrap();
        fs::write(dir.path().join("secrets/key.txt"), "k").unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/b.rs"), "b").unwrap();
        fs::write(dir.path().join("a.md"), "a").unwrap();
        let permissions = deny_read(&["**/secrets/**"]);

        let out = handle(dir.path(), &permissions, &request(FsOp::List, "")).unwrap();
        let FsResult::List(list) = out else {
            panic!("expected a list result");
        };
        let paths: Vec<&str> = list.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["a.md", "src", "src/b.rs"]);

        let out = handle(dir.path(), &permissions, &request(FsOp::List, "secrets")).unwrap();
        let FsResult::List(list) = out else {
            panic!("expected a list result");
        };
        assert!(list.entries.is_empty(), "{:?}", list.entries);
    }

    #[test]
    fn a_deny_on_a_plain_file_hides_just_that_entry() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("secret.md"), "s").unwrap();
        fs::write(dir.path().join("open.md"), "o").unwrap();
        let permissions = deny_read(&["**/secret.md"]);

        let out = handle(dir.path(), &permissions, &request(FsOp::List, "")).unwrap();
        let FsResult::List(list) = out else {
            panic!("expected a list result");
        };
        let paths: Vec<&str> = list.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["open.md"]);
    }

    #[test]
    fn an_allow_does_not_make_a_denied_path_visible() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("secret.md"), "s").unwrap();
        let mut permissions = deny_read(&["**/secret.md"]);
        let rules = permissions.tools.get_mut("read").unwrap();
        rules.allow.push("**/secret.md".into());

        let out = handle(dir.path(), &permissions, &request(FsOp::List, "")).unwrap();
        let FsResult::List(list) = out else {
            panic!("expected a list result");
        };
        assert!(list.entries.is_empty());
    }

    #[test]
    fn a_path_outside_the_workdir_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let file = outside.path().join("secret.txt");
        fs::write(&file, "s").unwrap();
        let err = handle(
            dir.path(),
            &PermissionsConfig::default(),
            &request(FsOp::Read, &file.display().to_string()),
        )
        .unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("escapes workdir"));
    }

    #[test]
    fn dot_dot_traversal_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let err = handle(
            dir.path(),
            &PermissionsConfig::default(),
            &request(FsOp::List, "../.."),
        )
        .unwrap_err();
        assert!(err.message.contains("escapes workdir"));
    }

    #[test]
    fn an_empty_path_lists_the_workdir_itself() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("only.txt"), "o").unwrap();
        let out = handle(
            dir.path(),
            &PermissionsConfig::default(),
            &request(FsOp::List, ""),
        )
        .unwrap();
        let FsResult::List(list) = out else {
            panic!("expected a list result");
        };
        assert_eq!(list.entries[0].path, "only.txt");
    }

    #[test]
    fn a_json_read_deny_applies_to_reads_and_listing() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("secret.txt"), "s").unwrap();
        fs::write(dir.path().join("open.txt"), "o").unwrap();
        let permissions = deny_read(&[r#"*"path":"secret.txt"*"#]);
        let absolute = dir.path().join("secret.txt").display().to_string();

        for path in ["secret.txt", absolute.as_str()] {
            let err = handle(dir.path(), &permissions, &request(FsOp::Read, path)).unwrap_err();
            assert!(
                err.message.contains("denied by permissions"),
                "{}",
                err.message
            );
        }

        let out = handle(dir.path(), &permissions, &request(FsOp::List, "")).unwrap();
        let FsResult::List(list) = out else {
            panic!("expected a list result");
        };
        let paths: Vec<&str> = list
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(paths, ["open.txt"]);
    }

    #[test]
    fn a_relative_read_deny_applies_to_reads_and_listing() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("secret.txt"), "s").unwrap();
        fs::write(dir.path().join("open.txt"), "o").unwrap();
        let permissions = deny_read(&["secret.txt"]);

        let err = handle(dir.path(), &permissions, &request(FsOp::Read, "secret.txt")).unwrap_err();
        assert!(
            err.message.contains("denied by permissions"),
            "{}",
            err.message
        );

        let out = handle(dir.path(), &permissions, &request(FsOp::List, "")).unwrap();
        let FsResult::List(list) = out else {
            panic!("expected a list result");
        };
        let paths: Vec<&str> = list
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(paths, ["open.txt"]);
    }

    use kage_core::config::TrustPart;
    use kage_core::config::composition::project::{
        Approval, Decision, Files, Report, Review, Status,
    };
    use kage_core::config::composition::{Environment, Fields, Layers};
    use serde_json::{Value, json};

    fn fixture_fields(value: &Value) -> Fields {
        value.as_object().unwrap().clone()
    }

    fn project_fs_review(
        root: &Path,
        layers: &Layers,
        env: &Environment,
        project: &Value,
        stored: Option<&Approval>,
        decision: Decision<'_>,
    ) -> (PermissionsConfig, Report) {
        let (resolved, report) = Review {
            workdir: root,
            revision: [0; 32],
            project: fixture_fields(project),
            files: Files::new(),
            stored,
            decision,
        }
        .resolve(layers, env, &[], &[], &crate::project_review::facts)
        .unwrap();
        (resolved.config.permissions, report)
    }

    fn project_fs_approve(
        root: &Path,
        layers: &Layers,
        env: &Environment,
        project: &Value,
    ) -> Approval {
        let (_, pending) = project_fs_review(root, layers, env, project, None, Decision::Inspect);
        let Status::Pending(challenge) = pending.status else {
            panic!("expected challenge");
        };
        let (_, accepted) = project_fs_review(
            root,
            layers,
            env,
            project,
            None,
            Decision::Accept(&challenge),
        );
        let Status::Accepted(record) = accepted.status else {
            panic!("expected native permission approval");
        };
        record
    }

    fn disabled_tool_policy_layers() -> Layers {
        Layers {
            user: fixture_fields(&json!({
                "tools":{"read":{"enabled":false},"write":{"enabled":false}},
                "permissions":{"tools":{
                    "read":{"default":"deny","deny":["*fixture-note*"]},
                    "write":{"default":"deny","deny":["*fixture-note*"]}
                }}
            })),
            ..Layers::default()
        }
    }

    #[test]
    fn project_review_native_fs_literal_remains_material_with_model_read_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let empty = Environment::default();
        let subjects = [PermissionsConfig::read_subject("fixture-note.txt")];
        let project = json!({"permissions":{"tools":{"read":{"allow":["*fixture-note*"]}}}});
        let unmask = json!({"permissions":{"tools":{"read":{"deny":["*fixture-other*"]}}}});
        let mut observed = Vec::new();
        for source in ["user", "managed", "env"] {
            let mut layers = disabled_tool_policy_layers();
            let cfg = layers.resolve(&empty, &[], &[]).unwrap().config;
            assert!(
                kage_tools::configured_registry(&cfg.tools, &cfg.shell)
                    .get("read")
                    .is_none()
            );

            let record = project_fs_approve(root, &layers, &empty, &project);
            let (rules, report) = project_fs_review(
                root,
                &layers,
                &empty,
                &project,
                Some(&record),
                Decision::Inspect,
            );
            assert!(matches!(report.status, Status::Reused));
            assert!(read_denied(&rules, &subjects));

            let mut env = Environment::default();
            match source {
                "user" => {
                    layers.user.get_mut("permissions").unwrap()["tools"]["read"]["deny"] =
                        unmask["permissions"]["tools"]["read"]["deny"].clone();
                }
                "managed" => layers.managed = fixture_fields(&unmask),
                _ => env = Environment::from_fields(fixture_fields(&unmask)),
            }
            let (rules, report) = project_fs_review(
                root,
                &layers,
                &env,
                &project,
                Some(&record),
                Decision::Inspect,
            );
            observed.push((
                source,
                matches!(report.status, Status::Pending(_)),
                report.withheld.contains(&TrustPart::Permissions),
                read_denied(&rules, &subjects),
            ));
            let replacement = project_fs_approve(root, &layers, &env, &project);
            let (rules, report) = project_fs_review(
                root,
                &layers,
                &env,
                &project,
                Some(&replacement),
                Decision::Inspect,
            );
            assert!(matches!(report.status, Status::Reused));
            assert!(!read_denied(&rules, &subjects));
        }
        assert_eq!(
            observed,
            ["user", "managed", "env"].map(|source| (source, true, true, true))
        );
    }

    #[test]
    fn project_review_native_fs_literal_does_not_join_unowned_or_dormant_policy() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let empty = Environment::default();
        let subjects = [PermissionsConfig::read_subject("fixture-note.txt")];
        let mut layers = disabled_tool_policy_layers();
        let pair = json!({"permissions":{"tools":{
            "read":{"allow":["*fixture-note*"]},
            "write":{"allow":["*fixture-note*"]}
        }}});
        let record = project_fs_approve(root, &layers, &empty, &pair);
        layers.user.get_mut("permissions").unwrap()["tools"]["write"]["deny"] =
            json!(["*fixture-other*"]);
        let (rules, report) = project_fs_review(
            root,
            &layers,
            &empty,
            &pair,
            Some(&record),
            Decision::Inspect,
        );
        assert!(matches!(report.status, Status::Reused));
        assert!(read_denied(&rules, &subjects));

        let mask = Environment::from_fields(fixture_fields(&json!({
            "permissions":{"tools":{"read":{"deny":["*fixture-note*"]}}}
        })));
        let record = project_fs_approve(root, &layers, &mask, &pair);
        layers.user.get_mut("permissions").unwrap()["tools"]["read"]["deny"] =
            json!(["*fixture-other*"]);
        let (rules, report) = project_fs_review(
            root,
            &layers,
            &mask,
            &pair,
            Some(&record),
            Decision::Inspect,
        );
        assert!(matches!(report.status, Status::Reused));
        assert!(read_denied(&rules, &subjects));

        let mut layers = disabled_tool_policy_layers();
        let write = json!({"permissions":{"tools":{"write":{"allow":["*fixture-note*"]}}}});
        layers.user.get_mut("permissions").unwrap()["tools"]["read"]["default"] = json!("allow");
        let record = project_fs_approve(root, &layers, &empty, &write);
        let (before, _) = project_fs_review(
            root,
            &layers,
            &empty,
            &write,
            Some(&record),
            Decision::Inspect,
        );
        assert!(read_denied(&before, &subjects));
        layers.user.get_mut("permissions").unwrap()["tools"]["read"]["deny"] =
            json!(["*fixture-other*"]);
        let (after, report) = project_fs_review(
            root,
            &layers,
            &empty,
            &write,
            Some(&record),
            Decision::Inspect,
        );
        assert!(matches!(report.status, Status::Reused));
        assert!(!read_denied(&after, &subjects));
    }
}
