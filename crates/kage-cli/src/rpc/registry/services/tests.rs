use super::*;
use kage_acp::acp::services::negotiate;
use kage_core::config::composition::Environment;
use kage_plugin::registry::PackageDeclarations;
use kage_plugin::typed_input::settings::managed::writer::Writer;
use serde_json::{from_value, json};
use std::os::unix::fs::PermissionsExt;

fn current() -> Negotiated {
    let offer = json!({"schema":1,"writer":true,"credentials":true,"descriptor":1,"handlers":true});
    negotiate(
        &from_value(
            json!({"protocolVersion":1,"clientCapabilities":{"_meta":{"kage":{"services":offer}}}}),
        )
        .unwrap(),
        &from_value(
            json!({"protocolVersion":1,"agentCapabilities":{},"_meta":{"kage":{"services":offer}}}),
        )
        .unwrap(),
    )
}

fn key(scope: &Scope, purpose: Purpose) -> Credential {
    Credential {
        scope: scope.clone(),
        target: "example".into(),
        purpose,
        key: "synthetic-key".into(),
    }
}

#[test]
fn unsupported_and_replaced_peers_cannot_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let session = SessionId::new();
    let mut peer = Peer::new(current());
    peer.attach(session, 1).unwrap();
    let old = peer.review_save("example", &path).unwrap();
    assert_eq!(peer.attach(session, 1), Err(STALE));
    peer.attach(session, 2).unwrap();
    let active = peer.review_save("example", &path).unwrap();
    assert_eq!(peer.save(&key(&old, Purpose::Save)), Err(STALE));
    let mut other = Peer::new(current());
    other.attach(session, 2).unwrap();
    other.review_save("example", &path).unwrap();
    assert_eq!(other.save(&key(&active, Purpose::Save)), Err(STALE));
    let mut legacy = Peer::new(Negotiated::default());
    legacy.attach(session, 2).unwrap();
    assert!(
        legacy
            .review_save("example", &path)
            .unwrap_err()
            .contains("Upgrade")
    );
    assert!(
        legacy
            .save(&key(&active, Purpose::Save))
            .unwrap_err()
            .contains("Upgrade")
    );
    peer.detach();
    assert_eq!(peer.save(&key(&active, Purpose::Save)), Err(STALE));
    assert_eq!(peer.attach(session, 2), Err(STALE));
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}

#[test]
fn credentials_are_bound_to_one_target_and_one_purpose() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let mut peer = Peer::new(current());
    peer.attach(SessionId::new(), 1).unwrap();
    for purpose in [Purpose::Test, Purpose::Directory] {
        let scope = peer.issue(Review::Probe(purpose, "example")).unwrap();
        let mut seen = false;
        peer.probe(&key(&scope, purpose), |action, target, secret| {
            seen = true;
            assert_eq!(purpose, action);
            assert_eq!(target, "example");
            assert_eq!(secret, "synthetic-key");
            true
        })
        .unwrap();
        assert!(seen);
        assert_eq!(peer.save(&key(&scope, Purpose::Save)), Err(STALE));
        let scope = peer.issue(Review::Probe(purpose, "example")).unwrap();
        assert_eq!(peer.save(&key(&scope, Purpose::Save)), Err(DENIED));
        let scope = peer.issue(Review::Probe(purpose, "other")).unwrap();
        assert_eq!(
            peer.probe(&key(&scope, purpose), |_, _, _| panic!("wrong target")),
            Err(DENIED)
        );
        let scope = peer.issue(Review::Probe(purpose, "example")).unwrap();
        assert!(
            !peer
                .probe(&key(&scope, purpose), |_, _, _| false)
                .unwrap_err()
                .contains("synthetic-key")
        );
    }
    let scope = peer.review_save("example", &path).unwrap();
    assert_eq!(peer.save(&key(&scope, Purpose::Test)), Err(DENIED));
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}

#[test]
fn save_checks_storage_and_concurrent_edits_without_returning_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let mut peer = Peer::new(current());
    peer.attach(SessionId::new(), 1).unwrap();
    let scope = peer.review_save("example", &path).unwrap();
    peer.save(&key(&scope, Purpose::Save)).unwrap();
    assert_eq!(peer.save(&key(&scope, Purpose::Save)), Err(STALE));
    assert_eq!(
        AuthStore::load_from(&path)
            .unwrap()
            .credential("example")
            .unwrap()
            .raw_token(),
        "synthetic-key"
    );
    let scope = peer.review_save("example", &path).unwrap();
    AuthStore::update_at(&path, |store| store.set_api_key("example", "newer")).unwrap();
    assert_eq!(peer.save(&key(&scope, Purpose::Save)), Err(STALE));
    assert_eq!(
        AuthStore::load_from(&path)
            .unwrap()
            .credential("example")
            .unwrap()
            .raw_token(),
        "newer"
    );
    let scope = peer.review_save("example", &path).unwrap();
    std::fs::write(&path, "private-malformed-file").unwrap();
    assert_eq!(peer.save(&key(&scope, Purpose::Save)), Err(STORAGE));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "private-malformed-file"
    );
}

#[test]
fn edits_use_a_registered_path_on_the_inspected_settings_only() {
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let root = dir.path();
    let env = Environment::default();
    let writer = Writer {
        root,
        project: None,
        environment: &env,
        commands: kage_plugin::typed_input::CommandIds::default(),
        builtin: &[],
        overridable: &[],
    };
    let inspection = writer.inspect().unwrap();
    let option = super::super::lookup("mouse").unwrap();
    let mut peer = Peer::new(current());
    peer.attach(SessionId::new(), 1).unwrap();
    let request = |scope| Edit {
        scope,
        path: vec!["ui".into(), "mouse".into()],
        value: json!(false),
    };
    let stale = peer.issue(Review::Option(&inspection, option)).unwrap();
    let scope = peer.issue(Review::Option(&inspection, option)).unwrap();
    assert_eq!(peer.edit(request(stale)), Err(STALE));
    let mut wrong = request(scope);
    wrong.path = vec!["ui.mouse".into()];
    assert_eq!(peer.edit(wrong), Err(DENIED));
    assert!(!root.join("kage.managed.stav").exists());
    let scope = peer.issue(Review::Option(&inspection, option)).unwrap();
    let saved = peer.edit(request(scope)).unwrap();
    assert_eq!(
        serde_json::to_value(saved).unwrap(),
        json!({"optionPath":["ui","mouse"],"origin":"managed"})
    );
    assert!(root.join("kage.managed.stav").exists());
    let prior = std::fs::read(root.join("kage.managed.stav")).unwrap();
    let scope = peer.issue(Review::Option(&inspection, option)).unwrap();
    assert!(peer.edit(request(scope)).is_err());
    assert_eq!(
        std::fs::read(root.join("kage.managed.stav")).unwrap(),
        prior
    );
    assert!(!root.join("kage.config.stav").exists());
}

#[test]
fn handler_identity_expires_with_its_registration_or_attachment() {
    let registration = |revision| Registration {
        owner: "example".into(),
        version: "1.0.0".parse().unwrap(),
        revision: [revision; 32],
        capabilities: std::collections::BTreeSet::new(),
        commands: [("append".into(), "private.handler".into())].into(),
        on_finish: None,
        declarations: PackageDeclarations::default(),
        hook_handlers: std::collections::BTreeMap::new(),
        hooks: kage_plugin::hooks::HookDeclarations::default(),
        resources: kage_plugin::events::DiscoveryEntries::default(),
        settings: std::collections::BTreeMap::new(),
        projection_handlers: std::collections::BTreeMap::new(),
        projections: kage_plugin::projections::ProjectionDeclarations::default(),
        tools: Vec::new(),
        tool_handlers: std::collections::BTreeMap::new(),
        timers: std::collections::BTreeMap::new(),
        events: std::collections::BTreeMap::new(),
        tagged_hooks: std::collections::BTreeSet::new(),
    };
    let original = registration(1);
    let mut peer = Peer::new(current());
    peer.attach(SessionId::new(), 1).unwrap();
    let command = |scope| Handler {
        scope,
        owner: "example".into(),
        command: "append".into(),
    };
    let scope = peer.issue(Review::Handler(&original, "append")).unwrap();
    assert_eq!(peer.handler(&command(scope), &registration(2)), Err(STALE));
    let scope = peer.issue(Review::Handler(&original, "append")).unwrap();
    let mut wrong = command(scope);
    wrong.owner = "other".into();
    assert_eq!(peer.handler(&wrong, &original), Err(STALE));
    let scope = peer.issue(Review::Handler(&original, "append")).unwrap();
    let id = command(scope);
    assert_eq!(peer.handler(&id, &original), Ok(()));
    assert_eq!(peer.handler(&id, &original), Err(STALE));
    assert!(!serde_json::to_string(&id).unwrap().contains("private"));
}

#[test]
fn a_new_direct_credential_invalidates_an_alias_review() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let alias = "commandcode-claude";
    AuthStore::update_at(&path, |s| s.set_api_key("commandcode", "shared")).unwrap();
    let mut peer = Peer::new(current());
    peer.attach(SessionId::new(), 1).unwrap();
    let scope = peer.review_save(alias, &path).unwrap();
    AuthStore::update_at(&path, |s| s.set_api_key(alias, "shared")).unwrap();
    let mut req = key(&scope, Purpose::Save);
    req.target = alias.into();
    assert_eq!(peer.save(&req), Err(STALE));
    assert_eq!(
        AuthStore::load_from(&path).unwrap().access_token(alias),
        Some("shared")
    );
}

#[test]
fn retargeting_a_credential_link_invalidates_the_review() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let first = dir.path().join("first");
    let second = dir.path().join("second");
    for target in [&first, &second] {
        std::fs::write(target, b"{}").unwrap();
    }
    symlink("first", &path).unwrap();
    let mut peer = Peer::new(current());
    peer.attach(SessionId::new(), 1).unwrap();
    let scope = peer.review_save("example", &path).unwrap();
    std::fs::remove_file(&path).unwrap();
    symlink("second", &path).unwrap();
    assert_eq!(peer.save(&key(&scope, Purpose::Save)), Err(STALE));
    for target in [&first, &second] {
        assert_eq!(std::fs::read(target).unwrap(), b"{}");
    }
}

#[test]
fn a_stable_relative_credential_link_keeps_its_target_and_private_mode() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let target = dir.path().join("private");
    symlink("private", &path).unwrap();
    let mut peer = Peer::new(current());
    peer.attach(SessionId::new(), 1).unwrap();
    let scope = peer.review_save("example", &path).unwrap();
    peer.save(&key(&scope, Purpose::Save)).unwrap();
    assert!(path.is_symlink());
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        AuthStore::load_from(&target)
            .unwrap()
            .access_token("example"),
        Some("synthetic-key")
    );
}

#[test]
fn swapping_the_storage_directory_does_not_redirect_a_save() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("data");
    let moved = dir.path().join("moved");
    std::fs::create_dir(&parent).unwrap();
    let path = parent.join("auth.json");
    let mut peer = Peer::new(current());
    peer.attach(SessionId::new(), 1).unwrap();
    let scope = peer.review_save("example", &path).unwrap();
    std::fs::rename(&parent, &moved).unwrap();
    std::fs::create_dir(&parent).unwrap();
    assert_eq!(peer.save(&key(&scope, Purpose::Save)), Err(STALE));
    assert!(!path.exists());
    assert!(!moved.join("auth.json").exists());
}

#[test]
fn directory_only_link_spellings_never_create_a_credential_file() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let mut peer = Peer::new(current());
    peer.attach(SessionId::new(), 1).unwrap();
    symlink("private", &path).unwrap();
    let scope = peer.review_save("example", &path).unwrap();
    std::fs::remove_file(&path).unwrap();
    symlink("private/", &path).unwrap();
    assert!(peer.save(&key(&scope, Purpose::Save)).is_err());
    assert!(peer.review_save("example", &path).is_err());
    assert!(!dir.path().join("private").exists());
}

#[test]
fn unsupported_auth_documents_are_preserved_at_review_and_at_save() {
    for document in [
        r#"{"version":3,"providers":{},"other":{"keep":true}}"#,
        r#"{"version":2,"providers":{},"other":{"keep":true}}"#,
        r#"{"version":2,"providers":{"unrelated":{"type":"api_key","key":"a","future":true}}}"#,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let mut peer = Peer::new(current());
        peer.attach(SessionId::new(), 1).unwrap();
        let scope = peer.review_save("example", &path).unwrap();
        std::fs::write(&path, document).unwrap();
        assert_eq!(peer.save(&key(&scope, Purpose::Save)), Err(STORAGE));
        assert_eq!(peer.review_save("example", &path), Err(STORAGE));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), document);
    }
}

#[test]
fn a_reviewed_save_keeps_unrelated_legacy_and_oauth_records() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    std::fs::write(&path,r#"{"version":1,"providers":{"one":"legacy","two":{"type":"oauth","access_token":"test","scope":"read"}}}"#).unwrap();
    let mut peer = Peer::new(current());
    peer.attach(SessionId::new(), 1).unwrap();
    let scope = peer.review_save("example", &path).unwrap();
    peer.save(&key(&scope, Purpose::Save)).unwrap();
    let store = AuthStore::load_from(&path).unwrap();
    assert_eq!(store.version, 2);
    assert_eq!(store.access_token("one"), Some("legacy"));
    assert_eq!(store.access_token("two"), Some("test"));
    assert!(store.credential("two").unwrap().is_oauth());
}

#[test]
fn duplicate_fields_at_any_store_level_never_discard_credentials() {
    for document in [
        r#"{"version":2,"providers":{"other":"keep"},"providers":{}}"#,
        r#"{"version":3,"version":2,"providers":{}}"#,
        r#"{"providers":{"other":"keep","other":"new"}}"#,
        r#"{"providers":{"other":{"type":"api_key","key":"keep","key":"new"}}}"#,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let mut peer = Peer::new(current());
        peer.attach(SessionId::new(), 1).unwrap();
        let scope = peer.review_save("example", &path).unwrap();
        std::fs::write(&path, document).unwrap();
        assert_eq!(peer.save(&key(&scope, Purpose::Save)), Err(STORAGE));
        assert_eq!(peer.review_save("example", &path), Err(STORAGE));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), document);
    }
}

#[test]
fn a_logical_auth_path_must_be_reachable_across_all_parent_links() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    std::fs::create_dir(p.join("data")).unwrap();
    symlink("data", p.join("alias")).unwrap();
    let target = p.join("data/40");
    std::fs::write(&target, "{}").unwrap();
    for n in 0..40 {
        symlink((n + 1).to_string(), p.join("data").join(n.to_string())).unwrap();
    }
    let logical = p.join("alias/0");
    assert!(std::fs::metadata(&logical).is_err());
    let mut peer = Peer::new(current());
    peer.attach(SessionId::new(), 1).unwrap();
    assert_eq!(peer.review_save("example", &logical), Err(STORAGE));
    assert_eq!(std::fs::read_to_string(target).unwrap(), "{}");
}

#[test]
fn a_lock_link_cannot_create_the_credential_store() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let mut peer = Peer::new(current());
    peer.attach(SessionId::new(), 1).unwrap();
    let scope = peer.review_save("example", &path).unwrap();
    symlink("auth.json", dir.path().join("auth.json.lock")).unwrap();
    assert_eq!(peer.save(&key(&scope, Purpose::Save)), Err(STORAGE));
    assert!(!path.exists());
}

#[test]
fn the_store_cannot_be_its_own_lock() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    symlink("auth.json.lock", &path).unwrap();
    let mut peer = Peer::new(current());
    peer.attach(SessionId::new(), 1).unwrap();
    let scope = peer.review_save("example", &path).unwrap();
    assert_eq!(peer.save(&key(&scope, Purpose::Save)), Err(STORAGE));
    assert!(!path.exists());
}

#[test]
fn a_fifo_is_never_a_credential_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let lock = dir.path().join("auth.json.lock");
    std::fs::write(&path, b"{}").unwrap();
    let mut peer = Peer::new(current());
    peer.attach(SessionId::new(), 1).unwrap();
    let scope = peer.review_save("example", &path).unwrap();
    nix::unistd::mkfifo(&lock, nix::sys::stat::Mode::S_IRWXU).unwrap();
    assert_eq!(peer.save(&key(&scope, Purpose::Save)), Err(STORAGE));
    assert_eq!(std::fs::read(&path).unwrap(), b"{}");
}

#[test]
fn a_busy_native_lock_prevents_the_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let mut peer = Peer::new(current());
    peer.attach(SessionId::new(), 1).unwrap();
    let scope = peer.review_save("example", &path).unwrap();
    let lock = crate::auth::store_lock(&path).unwrap();
    assert_eq!(peer.save(&key(&scope, Purpose::Save)), Err(STORAGE));
    assert!(!path.exists());
    drop(lock);
    let scope = peer.review_save("example", &path).unwrap();
    peer.save(&key(&scope, Purpose::Save)).unwrap();
}

#[test]
fn a_restrictive_umask_keeps_both_the_new_lock_and_store_usable() {
    use nix::sys::stat::{Mode, umask};
    let dir = tempfile::tempdir().unwrap();
    if std::env::var_os("KAGE_TEST_PRIVATE_UMASK").is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "rpc::registry::services::tests::a_restrictive_umask_keeps_both_the_new_lock_and_store_usable"])
            .env_clear()
            .env("KAGE_TEST_PRIVATE_UMASK", "1")
            .env("HOME", dir.path())
            .env("TMPDIR", dir.path())
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_CACHE_HOME", dir.path().join("cache"))
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .env("XDG_STATE_HOME", dir.path().join("state"))
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("XDG_DATA_DIRS", dir.path().join("dirs"))
            .env("XDG_CONFIG_DIRS", dir.path().join("configs"))
            .output().unwrap();
        let log = String::from_utf8_lossy(&result.stdout);
        assert!(result.status.success() && log.contains("1 passed"), "{log}");
        return;
    }
    let path = dir.path().join("auth.json");
    std::fs::write(&path, b"{}").unwrap();
    let mut peer = Peer::new(current());
    peer.attach(SessionId::new(), 1).unwrap();
    umask(Mode::S_IRUSR | Mode::S_IWUSR);
    for _ in 0..2 {
        let scope = peer.review_save("example", &path).unwrap();
        peer.save(&key(&scope, Purpose::Save)).unwrap();
        for entry in ["auth.json", "auth.json.lock"] {
            assert_eq!(
                std::fs::metadata(dir.path().join(entry))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert_eq!(
            AuthStore::load_from(&path).unwrap().access_token("example"),
            Some("synthetic-key")
        );
    }
}

#[test]
fn proc_descriptor_links_never_publish_to_a_different_inode() {
    use std::os::{fd::AsRawFd, unix::fs::symlink};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let target = dir.path().join("private");
    std::fs::write(&target, b"{}").unwrap();
    let pinned = std::fs::File::open(&target).unwrap();
    symlink(format!("/proc/self/fd/{}", pinned.as_raw_fd()), &path).unwrap();
    let mut peer = Peer::new(current());
    peer.attach(SessionId::new(), 1).unwrap();
    let result = peer
        .review_save("example", &path)
        .and_then(|scope| peer.save(&key(&scope, Purpose::Save)));
    assert_eq!(result, Err(STORAGE));
    assert_eq!(std::fs::read(&path).unwrap(), b"{}");
    assert_eq!(std::fs::read(&target).unwrap(), b"{}");
    assert!(!dir.path().join("auth.json.lock").exists());
}

#[test]
fn descriptor_directory_links_cannot_authorize_an_absent_store() {
    use std::os::{fd::AsRawFd, unix::fs::symlink};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let pinned = std::fs::File::open(dir.path()).unwrap();
    symlink(
        format!("/proc/self/fd/{}/private", pinned.as_raw_fd()),
        &path,
    )
    .unwrap();
    let mut peer = Peer::new(current());
    peer.attach(SessionId::new(), 1).unwrap();
    assert_eq!(peer.review_save("example", &path), Err(STORAGE));
    assert!(!dir.path().join("private").exists());
    assert!(!dir.path().join("auth.json.lock").exists());
}
