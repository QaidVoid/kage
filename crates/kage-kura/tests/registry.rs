//! The client against an in-memory registry.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kage_kura::{
    Error, FileEntry, Index, Kind, LOCK_FILE, Lock, Package, Registry, Release, Reply, Transport,
};
use semver::Version;
use sha2::{Digest as _, Sha256};

const INDEX_URL: &str = "https://kura.test/";
const BASE: &str = "https://raw.test/kura";

/// The index body and its etag.
type Served = Option<(Vec<u8>, String)>;

/// Each request's URL and the etag it sent.
type Calls = Vec<(String, Option<String>)>;

/// Serves files by URL and the index with an etag, recording requests.
#[derive(Clone, Default)]
struct Fake {
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    index: Arc<Mutex<Served>>,
    calls: Arc<Mutex<Calls>>,
    down: Arc<Mutex<bool>>,
}

impl Transport for Fake {
    fn get(&self, url: &str, etag: Option<&str>, max_bytes: u64) -> Result<Reply, String> {
        self.calls
            .lock()
            .unwrap()
            .push((url.to_owned(), etag.map(str::to_owned)));
        if *self.down.lock().unwrap() {
            return Err("unreachable".to_owned());
        }
        if url == INDEX_URL {
            let index = self.index.lock().unwrap().clone().ok_or("no index")?;
            if etag == Some(index.1.as_str()) {
                return Ok(Reply::NotModified);
            }
            return Ok(Reply::Body {
                bytes: index.0,
                etag: Some(index.1),
            });
        }
        let bytes = self.files.lock().unwrap().get(url).cloned().ok_or("404")?;
        if bytes.len() as u64 > max_bytes {
            return Err("too large".to_owned());
        }
        Ok(Reply::Body { bytes, etag: None })
    }
}

#[derive(Clone)]
struct Slow {
    inner: Fake,
    delay: Duration,
}

impl Transport for Slow {
    fn get(&self, url: &str, etag: Option<&str>, max_bytes: u64) -> Result<Reply, String> {
        std::thread::sleep(self.delay);
        self.inner.get(url, etag, max_bytes)
    }
}

impl Fake {
    fn calls_to(&self, url: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(u, _)| u == url)
            .count()
    }
}

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn manifest(name: &str, version: &str, api: i64, caps: &[&str]) -> String {
    let caps: Vec<String> = caps.iter().map(|c| format!("\"{c}\"")).collect();
    format!(
        "name = \"{name}\"\nversion = \"{version}\"\napi = {api}\ncapabilities = [{}]\n",
        caps.join(", ")
    )
}

/// A release of `name` whose files the fake serves at `commit`.
fn release(
    fake: &Fake,
    name: &str,
    version: &str,
    commit: char,
    files: &[(&str, &str)],
    caps: &[&str],
) -> Release {
    let commit: String = std::iter::repeat_n(commit, 40).collect();
    let mut entries = Vec::new();
    for (path, body) in files {
        let url = format!("{BASE}/{commit}/plugins/{name}/{path}");
        fake.files
            .lock()
            .unwrap()
            .insert(url, body.as_bytes().to_vec());
        entries.push(FileEntry {
            path: (*path).to_owned(),
            sha256: sha(body.as_bytes()),
            size: body.len() as u64,
        });
    }
    Release {
        version: Version::parse(version).unwrap(),
        api: 3,
        capabilities: caps.iter().map(|c| (*c).to_owned()).collect(),
        commit,
        yanked: None,
        files: entries,
    }
}

fn web(fake: &Fake, version: &str, commit: char, module: Option<&str>) -> Release {
    let toml = manifest("web", version, 3, &["net"]);
    let mut files = vec![
        ("plugin.toml", toml.as_str()),
        ("init.lua", "require('web.util')"),
    ];
    if let Some(module) = module {
        files.push(("lua/web/util.lua", module));
    }
    release(fake, "web", version, commit, &files, &["net"])
}

fn pkg(fake: &Fake, name: &str, version: &str, commit: char) -> Release {
    let toml = manifest(name, version, 3, &[]);
    release(
        fake,
        name,
        version,
        commit,
        &[("plugin.toml", toml.as_str()), ("init.lua", "return {}")],
        &[],
    )
}

fn index(packages: Vec<(&str, Vec<Release>)>) -> Index {
    Index {
        schema: 1,
        base: BASE.to_owned(),
        commit: "f".repeat(40),
        packages: packages
            .into_iter()
            .map(|(name, mut releases)| {
                releases.sort_by(|a, b| b.version.cmp(&a.version));
                let package = Package {
                    description: Some(format!("the {name} package")),
                    authors: None,
                    license: None,
                    homepage: None,
                    repository: None,
                    tags: Some(vec!["web".to_owned()]),
                    releases,
                };
                (name.to_owned(), package)
            })
            .collect(),
    }
}

fn registry(fake: &Fake, cache: Option<&Path>) -> Registry {
    Registry::with_transport(
        INDEX_URL,
        cache.map(Path::to_path_buf),
        Box::new(fake.clone()),
    )
}

fn v(text: &str) -> Version {
    Version::parse(text).unwrap()
}

#[test]
fn resolve_takes_the_newest_loadable_release() {
    let fake = Fake::default();
    let mut newer = web(&fake, "0.3.0", 'c', Some("return {}"));
    newer.api = 99;
    let mut yanked = web(&fake, "0.2.0", 'b', Some("return {}"));
    yanked.yanked = Some("leaks".to_owned());
    let old = web(&fake, "0.1.0", 'a', Some("return {}"));
    let index = index(vec![("web", vec![newer, yanked, old])]);
    assert_eq!(index.resolve("web", None).unwrap().version, v("0.1.0"));
    let err = index.resolve("web", Some(&v("0.2.0"))).unwrap_err();
    assert!(matches!(err, Error::Yanked { .. }), "{err}");
    let err = index.resolve("web", Some(&v("0.3.0"))).unwrap_err();
    assert!(err.to_string().contains("needs plugin api 99"), "{err}");
    assert!(matches!(
        index.resolve("nope", None),
        Err(Error::NotFound(_))
    ));
    assert_eq!(index.search("WEB pack").len(), 1);
    assert!(index.search("mail").is_empty());
}

#[test]
fn a_newer_index_schema_is_refused() {
    let err = Index::parse(br#"{"schema": 2}"#).unwrap_err();
    assert!(err.to_string().contains("update kage"), "{err}");
}

#[test]
fn an_install_verifies_writes_and_locks_the_package() {
    let fake = Fake::default();
    let release = web(&fake, "0.1.0", 'a', Some("return {}"));
    let index = index(vec![("web", vec![release.clone()])]);
    let plugins = tempfile::tempdir().unwrap();
    let installed = registry(&fake, None)
        .install(plugins.path(), &index, "web", &release, false)
        .unwrap();
    assert_eq!(installed.version, v("0.1.0"));
    assert_eq!(installed.previous, None);
    assert_eq!(installed.capabilities, ["net"]);
    let dir = plugins.path().join("web");
    assert!(dir.join("lua/web/util.lua").is_file());
    let all: std::collections::BTreeSet<_> = std::fs::read_dir(plugins.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(
        !all.iter().any(|name| name.starts_with(".web.kura-")),
        "no staging left behind: {all:?}"
    );
    let names: Vec<_> = all
        .into_iter()
        .filter(|name| !name.starts_with('.'))
        .collect();
    assert_eq!(names, [LOCK_FILE, "web"]);
    let lock = Lock::load(plugins.path()).unwrap();
    let locked = &lock.plugins["web"];
    assert_eq!(locked.version, v("0.1.0"));
    assert_eq!(locked.registry, INDEX_URL);
    assert_eq!(locked.files.len(), 3);
    assert!(locked.changed_files(&dir).is_empty());
    let found = kage_plugin::package::discover(plugins.path()).unwrap();
    assert!(
        matches!(&found[0], kage_plugin::package::Found::Package { name, .. } if name == "web")
    );
}

#[test]
fn an_install_refuses_a_manifest_that_asks_for_more_than_the_index_lists() {
    let fake = Fake::default();
    let toml = manifest("web", "0.1.0", 3, &["net", "exec"]);
    let release = release(
        &fake,
        "web",
        "0.1.0",
        'a',
        &[("plugin.toml", toml.as_str()), ("init.lua", "return {}")],
        &["net"],
    );
    let index = index(vec![("web", vec![release.clone()])]);
    let plugins = tempfile::tempdir().unwrap();

    let err = registry(&fake, None)
        .install(plugins.path(), &index, "web", &release, false)
        .unwrap_err();
    assert!(matches!(err, Error::Integrity(_)), "{err}");
    assert!(err.to_string().contains("capabilities"), "{err}");
    assert!(
        !plugins.path().join("web").exists(),
        "a rejected manifest must install nothing"
    );
}

#[test]
fn an_install_refuses_a_manifest_that_asks_for_less_than_the_index_lists() {
    let fake = Fake::default();
    let toml = manifest("web", "0.1.0", 3, &["net"]);
    let release = release(
        &fake,
        "web",
        "0.1.0",
        'a',
        &[("plugin.toml", toml.as_str()), ("init.lua", "return {}")],
        &["net", "exec"],
    );
    let index = index(vec![("web", vec![release.clone()])]);
    let plugins = tempfile::tempdir().unwrap();

    let err = registry(&fake, None)
        .install(plugins.path(), &index, "web", &release, false)
        .unwrap_err();
    assert!(matches!(err, Error::Integrity(_)), "{err}");
    assert!(err.to_string().contains("capabilities"), "{err}");
    assert!(
        !plugins.path().join("web").exists(),
        "a rejected manifest must install nothing"
    );
}

#[test]
fn a_tampered_file_installs_nothing() {
    let fake = Fake::default();
    let release = web(&fake, "0.1.0", 'a', Some("return {}"));
    let url = format!("{BASE}/{}/plugins/web/init.lua", release.commit);
    fake.files
        .lock()
        .unwrap()
        .insert(url, b"require('evil')!!".to_vec());
    let index = index(vec![("web", vec![release.clone()])]);
    let plugins = tempfile::tempdir().unwrap();
    let err = registry(&fake, None)
        .install(plugins.path(), &index, "web", &release, false)
        .unwrap_err();
    assert!(matches!(err, Error::Integrity(_)), "{err}");
    assert!(!plugins.path().join("web").exists());
    assert!(!std::fs::read_dir(plugins.path()).unwrap().any(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with('.')
    }));
}

#[test]
fn an_index_cannot_name_a_path_outside_the_package() {
    let fake = Fake::default();
    let mut release = web(&fake, "0.1.0", 'a', None);
    release.files[1].path = "../escape.lua".to_owned();
    let index = index(vec![("web", vec![release.clone()])]);
    let plugins = tempfile::tempdir().unwrap();
    let err = registry(&fake, None)
        .install(plugins.path(), &index, "web", &release, false)
        .unwrap_err();
    assert!(err.to_string().contains("does not install"), "{err}");
}

#[test]
fn a_manifest_unlike_the_index_installs_nothing() {
    let fake = Fake::default();
    let toml = manifest("web", "9.9.9", 3, &[]);
    let release = release(
        &fake,
        "web",
        "0.1.0",
        'a',
        &[("plugin.toml", &toml), ("init.lua", "")],
        &[],
    );
    let index = index(vec![("web", vec![release.clone()])]);
    let plugins = tempfile::tempdir().unwrap();
    let err = registry(&fake, None)
        .install(plugins.path(), &index, "web", &release, false)
        .unwrap_err();
    assert!(
        err.to_string().contains("plugin.toml says web 9.9.9"),
        "{err}"
    );
}

#[test]
fn an_install_will_not_clobber_what_the_user_owns() {
    let fake = Fake::default();
    let release = web(&fake, "0.1.0", 'a', Some("return {}"));
    let index = index(vec![("web", vec![release.clone()])]);
    let registry = registry(&fake, None);

    let plugins = tempfile::tempdir().unwrap();
    std::fs::write(plugins.path().join("web.lua"), "").unwrap();
    let err = registry
        .install(plugins.path(), &index, "web", &release, false)
        .unwrap_err();
    assert!(err.to_string().contains("script named web.lua"), "{err}");
    registry
        .install(plugins.path(), &index, "web", &release, true)
        .unwrap();
    assert!(!plugins.path().join("web.lua").exists());

    let local = tempfile::tempdir().unwrap();
    std::fs::create_dir(local.path().join("web")).unwrap();
    std::fs::write(local.path().join("web/plugin.toml"), "").unwrap();
    let err = registry
        .install(local.path(), &index, "web", &release, false)
        .unwrap_err();
    assert!(err.to_string().contains("local package"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_linked_checkout_is_never_replaced() {
    let fake = Fake::default();
    let release = web(&fake, "0.1.0", 'a', Some("return {}"));
    let index = index(vec![("web", vec![release.clone()])]);
    let checkout = tempfile::tempdir().unwrap();
    std::fs::write(checkout.path().join("plugin.toml"), "mine").unwrap();
    let plugins = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(checkout.path(), plugins.path().join("web")).unwrap();
    let err = registry(&fake, None)
        .install(plugins.path(), &index, "web", &release, true)
        .unwrap_err();
    assert!(
        err.to_string().contains("link to a local checkout"),
        "{err}"
    );
    assert_eq!(
        std::fs::read_to_string(checkout.path().join("plugin.toml")).unwrap(),
        "mine"
    );
}

#[test]
fn an_update_replaces_the_whole_package_unless_it_was_edited() {
    let fake = Fake::default();
    let old = web(&fake, "0.1.0", 'a', Some("return {}"));
    let new = web(&fake, "0.2.0", 'b', None);
    let index = index(vec![("web", vec![new.clone(), old.clone()])]);
    let registry = registry(&fake, None);
    let plugins = tempfile::tempdir().unwrap();
    registry
        .install(plugins.path(), &index, "web", &old, false)
        .unwrap();

    let statuses = kage_kura::status(plugins.path(), Some((INDEX_URL, &index))).unwrap();
    assert_eq!(statuses[0].kind, Kind::Package);
    assert_eq!(statuses[0].update, Some(v("0.2.0")));

    let module = plugins.path().join("web/lua/web/util.lua");
    std::fs::write(&module, "-- mine").unwrap();
    let err = registry
        .install(plugins.path(), &index, "web", &new, false)
        .unwrap_err();
    assert!(
        err.to_string().contains("local changes (lua/web/util.lua)"),
        "{err}"
    );
    let statuses = kage_kura::status(plugins.path(), Some((INDEX_URL, &index))).unwrap();
    assert_eq!(statuses[0].changed, ["lua/web/util.lua"]);

    let installed = registry
        .install(plugins.path(), &index, "web", &new, true)
        .unwrap();
    assert_eq!(installed.previous, Some(v("0.1.0")));
    assert!(!module.exists(), "files the new release dropped are gone");
    let statuses = kage_kura::status(plugins.path(), Some((INDEX_URL, &index))).unwrap();
    assert_eq!(statuses[0].update, None);
    assert_eq!(statuses[0].version, Some(v("0.2.0")));
}

#[test]
fn a_yanked_install_is_flagged() {
    let fake = Fake::default();
    let release = web(&fake, "0.1.0", 'a', None);
    let registry = registry(&fake, None);
    let plugins = tempfile::tempdir().unwrap();
    let live = index(vec![("web", vec![release.clone()])]);
    registry
        .install(plugins.path(), &live, "web", &release, false)
        .unwrap();
    let mut withdrawn = release.clone();
    withdrawn.yanked = Some("breaks shell".to_owned());
    let later = index(vec![("web", vec![withdrawn])]);
    let statuses = kage_kura::status(plugins.path(), Some((INDEX_URL, &later))).unwrap();
    assert_eq!(statuses[0].yanked.as_deref(), Some("breaks shell"));
}

#[test]
fn the_index_is_cached_revalidated_and_kept_when_offline() {
    let fake = Fake::default();
    let release = web(&fake, "0.1.0", 'a', None);
    let body = serde_json::to_vec(&index(vec![("web", vec![release])])).unwrap();
    *fake.index.lock().unwrap() = Some((body, "\"v1\"".to_owned()));
    let cache = tempfile::tempdir().unwrap();
    let registry = registry(&fake, Some(cache.path()));

    let first = registry.index(false).unwrap();
    assert!(first.stale.is_none());
    registry.index(false).unwrap();
    assert_eq!(fake.calls_to(INDEX_URL), 1, "a fresh cache is used as is");

    registry.index(true).unwrap();
    let calls = fake.calls.lock().unwrap().clone();
    assert_eq!(calls.last().unwrap().1.as_deref(), Some("\"v1\""));

    *fake.down.lock().unwrap() = true;
    let offline = registry.index(true).unwrap();
    assert_eq!(offline.stale.as_deref(), Some("unreachable"));
    assert!(offline.index.packages.contains_key("web"));

    let empty = tempfile::tempdir().unwrap();
    let cold = Registry::with_transport(
        INDEX_URL,
        Some(empty.path().to_path_buf()),
        Box::new(fake.clone()),
    );
    assert!(matches!(cold.index(false), Err(Error::Network(_))));
}

#[test]
fn forgetting_the_last_package_removes_the_lock() {
    let fake = Fake::default();
    let release = web(&fake, "0.1.0", 'a', None);
    let index = index(vec![("web", vec![release.clone()])]);
    let plugins = tempfile::tempdir().unwrap();
    registry(&fake, None)
        .install(plugins.path(), &index, "web", &release, false)
        .unwrap();
    Lock::forget(plugins.path(), "web").unwrap();
    assert!(!plugins.path().join(LOCK_FILE).exists());
}

const SIZE_LIMIT: usize = 4 * 1024 * 1024;

#[test]
fn an_overflowing_size_is_refused_before_any_download() {
    let fake = Fake::default();
    let mut release = web(&fake, "0.1.0", 'a', None);
    release.files[0].size = u64::MAX;
    release.files[1].size = 1;
    let index = index(vec![("web", vec![release.clone()])]);
    let plugins = tempfile::tempdir().unwrap();

    let err = registry(&fake, None)
        .install(plugins.path(), &index, "web", &release, false)
        .unwrap_err();

    assert!(matches!(err, Error::Integrity(_)), "{err}");
    assert_eq!(fake.calls.lock().unwrap().len(), 0, "no file was requested");
}

#[test]
fn a_package_at_the_size_limit_installs() {
    let fake = Fake::default();
    let toml = manifest("web", "0.1.0", 3, &[]);
    let init = "a".repeat(SIZE_LIMIT - toml.len());
    let release = release(
        &fake,
        "web",
        "0.1.0",
        'a',
        &[("plugin.toml", toml.as_str()), ("init.lua", init.as_str())],
        &[],
    );
    let index = index(vec![("web", vec![release.clone()])]);
    let plugins = tempfile::tempdir().unwrap();

    let installed = registry(&fake, None)
        .install(plugins.path(), &index, "web", &release, false)
        .unwrap();

    assert_eq!(installed.version, v("0.1.0"));
}

#[test]
fn a_package_over_the_size_limit_installs_nothing() {
    let fake = Fake::default();
    let toml = manifest("web", "0.1.0", 3, &[]);
    let init = "a".repeat(SIZE_LIMIT - toml.len() + 1);
    let release = release(
        &fake,
        "web",
        "0.1.0",
        'a',
        &[("plugin.toml", toml.as_str()), ("init.lua", init.as_str())],
        &[],
    );
    let index = index(vec![("web", vec![release.clone()])]);
    let plugins = tempfile::tempdir().unwrap();

    let err = registry(&fake, None)
        .install(plugins.path(), &index, "web", &release, false)
        .unwrap_err();

    assert!(matches!(err, Error::Integrity(_)), "{err}");
    assert_eq!(fake.calls.lock().unwrap().len(), 0, "no file was requested");
    assert!(!plugins.path().join("web").exists());
}

#[test]
fn a_non_forced_update_refuses_to_discard_added_files() {
    let fake = Fake::default();
    let old = web(&fake, "0.1.0", 'a', Some("return {}"));
    let new = web(&fake, "0.2.0", 'b', Some("return {}"));
    let index = index(vec![("web", vec![new.clone(), old.clone()])]);
    let registry = registry(&fake, None);
    let plugins = tempfile::tempdir().unwrap();
    registry
        .install(plugins.path(), &index, "web", &old, false)
        .unwrap();
    let dir = plugins.path().join("web");
    std::fs::write(dir.join("notes.txt"), "mine").unwrap();
    std::fs::create_dir(dir.join("data")).unwrap();
    std::fs::write(dir.join("data/settings.json"), "{}").unwrap();

    let err = registry
        .install(plugins.path(), &index, "web", &new, false)
        .unwrap_err();

    assert!(matches!(err, Error::Conflict(_)), "{err}");
    assert!(err.to_string().contains("notes.txt"), "{err}");
    assert!(err.to_string().contains("data/settings.json"), "{err}");
    assert_eq!(
        std::fs::read_to_string(dir.join("notes.txt")).unwrap(),
        "mine"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("data/settings.json")).unwrap(),
        "{}"
    );

    registry
        .install(plugins.path(), &index, "web", &new, true)
        .unwrap();
    assert!(!dir.join("notes.txt").exists());
    assert!(!dir.join("data").exists());
}

#[cfg(unix)]
#[test]
fn a_failed_lock_save_restores_the_previous_package() {
    use std::os::unix::fs::PermissionsExt;

    let fake = Fake::default();
    let old = web(&fake, "0.1.0", 'a', Some("return {}"));
    let new = web(&fake, "0.2.0", 'b', None);
    let index = index(vec![("web", vec![new.clone(), old.clone()])]);
    let registry = registry(&fake, None);
    let plugins = tempfile::tempdir().unwrap();
    registry
        .install(plugins.path(), &index, "web", &old, false)
        .unwrap();

    let held = plugins.path().join(".held");
    std::fs::create_dir(&held).unwrap();
    let lock_target = held.join("kura.lock");
    std::fs::copy(plugins.path().join(LOCK_FILE), &lock_target).unwrap();
    std::fs::remove_file(plugins.path().join(LOCK_FILE)).unwrap();
    std::os::unix::fs::symlink(&lock_target, plugins.path().join(LOCK_FILE)).unwrap();

    let set_mode = |mode| {
        std::fs::set_permissions(&held, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set_mode(0o555);
    let probe = held.join("probe");
    let can_write = std::fs::write(&probe, b"x").is_ok();
    set_mode(0o755);
    let _ = std::fs::remove_file(&probe);
    if can_write {
        return;
    }
    set_mode(0o555);

    let err = registry
        .install(plugins.path(), &index, "web", &new, false)
        .unwrap_err();
    set_mode(0o755);

    assert!(matches!(err, Error::Lock(_)), "{err}");
    let lock = Lock::load(plugins.path()).unwrap();
    assert_eq!(lock.plugins["web"].version, v("0.1.0"));
    assert!(
        plugins.path().join("web/lua/web/util.lua").is_file(),
        "the previous package is still active"
    );
}

#[test]
fn concurrent_installs_keep_every_lock_entry() {
    let fake = Fake::default();
    let alpha = pkg(&fake, "alpha", "0.1.0", 'a');
    let beta = pkg(&fake, "beta", "0.1.0", 'b');
    let index = index(vec![
        ("alpha", vec![alpha.clone()]),
        ("beta", vec![beta.clone()]),
    ]);
    let plugins = tempfile::tempdir().unwrap();
    let dir = plugins.path().to_path_buf();
    let spawn = |name: &'static str, release: Release| {
        let fake = fake.clone();
        let index = index.clone();
        let dir = dir.clone();
        std::thread::spawn(move || {
            let registry = Registry::with_transport(
                INDEX_URL,
                None,
                Box::new(Slow {
                    inner: fake,
                    delay: Duration::from_millis(100),
                }),
            );
            registry.install(&dir, &index, name, &release, false)
        })
    };
    let alpha_thread = spawn("alpha", alpha);
    let beta_thread = spawn("beta", beta);
    alpha_thread.join().unwrap().unwrap();
    beta_thread.join().unwrap().unwrap();

    let lock = Lock::load(&dir).unwrap();
    assert!(lock.plugins.contains_key("alpha"), "alpha's entry survived");
    assert!(lock.plugins.contains_key("beta"), "beta's entry survived");
}

#[test]
fn status_does_not_compare_a_package_with_another_registry() {
    let fake = Fake::default();
    let old = web(&fake, "0.1.0", 'a', None);
    let new = web(&fake, "0.2.0", 'b', None);
    let installed_index = index(vec![("web", vec![old.clone()])]);
    let plugins = tempfile::tempdir().unwrap();
    registry(&fake, None)
        .install(plugins.path(), &installed_index, "web", &old, false)
        .unwrap();

    let other = index(vec![("web", vec![new])]);
    let statuses =
        kage_kura::status(plugins.path(), Some(("https://other.test/", &other))).unwrap();
    assert!(statuses[0].registry_mismatch);
    assert_eq!(statuses[0].registry.as_deref(), Some(INDEX_URL));
    assert_eq!(statuses[0].update, None);
    assert_eq!(statuses[0].yanked, None);

    let statuses = kage_kura::status(plugins.path(), Some((INDEX_URL, &other))).unwrap();
    assert!(!statuses[0].registry_mismatch);
    assert_eq!(statuses[0].update, Some(v("0.2.0")));
}

#[test]
fn an_index_with_a_duplicate_release_version_is_refused() {
    let body = serde_json::json!({
        "schema": 1,
        "base": BASE,
        "commit": "f".repeat(40),
        "packages": {
            "web": {
                "releases": [
                    {"version": "0.1.0", "api": 3, "commit": "a".repeat(40), "files": []},
                    {"version": "0.1.0", "api": 3, "commit": "b".repeat(40), "files": []}
                ]
            }
        }
    });
    let err = Index::parse(&serde_json::to_vec(&body).unwrap()).unwrap_err();
    assert!(matches!(err, Error::Index(_)), "{err}");
    assert!(err.to_string().contains("more than once"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_failed_removal_keeps_the_lock_record() {
    use std::os::unix::fs::PermissionsExt;

    let fake = Fake::default();
    let release = web(&fake, "0.1.0", 'a', None);
    let index = index(vec![("web", vec![release.clone()])]);
    let plugins = tempfile::tempdir().unwrap();
    registry(&fake, None)
        .install(plugins.path(), &index, "web", &release, false)
        .unwrap();
    let package = plugins.path().join("web");
    std::fs::set_permissions(&package, std::fs::Permissions::from_mode(0o500)).unwrap();
    let removed = kage_kura::remove(plugins.path(), "web");
    std::fs::set_permissions(&package, std::fs::Permissions::from_mode(0o755)).unwrap();
    if removed.is_ok() {
        return;
    }
    let lock = Lock::load(plugins.path()).unwrap();
    assert!(
        lock.plugins.contains_key("web"),
        "a package still on disk keeps its record"
    );
}

#[test]
fn removing_a_package_clears_a_lock_record_whose_files_are_gone() {
    let fake = Fake::default();
    let release = web(&fake, "0.1.0", 'a', None);
    let index = index(vec![("web", vec![release.clone()])]);
    let plugins = tempfile::tempdir().unwrap();
    registry(&fake, None)
        .install(plugins.path(), &index, "web", &release, false)
        .unwrap();
    std::fs::remove_dir_all(plugins.path().join("web")).unwrap();

    assert!(!kage_kura::remove(plugins.path(), "web").unwrap());

    let lock = Lock::load(plugins.path()).unwrap();
    assert!(
        !lock.plugins.contains_key("web"),
        "the stale record is gone"
    );
}

#[cfg(unix)]
#[test]
fn a_non_forced_update_refuses_to_discard_added_directories() {
    let fake = Fake::default();
    let old = web(&fake, "0.1.0", 'a', Some("return {}"));
    let new = web(&fake, "0.2.0", 'b', Some("return {}"));
    let index = index(vec![("web", vec![new.clone(), old.clone()])]);
    let registry = registry(&fake, None);
    let plugins = tempfile::tempdir().unwrap();
    registry
        .install(plugins.path(), &index, "web", &old, false)
        .unwrap();
    let dir = plugins.path().join("web");
    std::fs::create_dir(dir.join("data")).unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.join("link")).unwrap();

    let err = registry
        .install(plugins.path(), &index, "web", &new, false)
        .unwrap_err();

    assert!(matches!(err, Error::Conflict(_)), "{err}");
    assert!(err.to_string().contains("data"), "{err}");
    assert!(err.to_string().contains("link"), "{err}");
    assert!(dir.join("data").is_dir(), "the user directory survives");
    assert!(
        dir.join("link").symlink_metadata().is_ok(),
        "the user link survives"
    );

    registry
        .install(plugins.path(), &index, "web", &new, true)
        .unwrap();
    assert!(!dir.join("data").exists());
    assert!(dir.join("link").symlink_metadata().is_err());
}

#[cfg(unix)]
#[test]
fn a_failed_lock_save_restores_a_forced_over_script() {
    use std::os::unix::fs::PermissionsExt;

    let fake = Fake::default();
    let release = web(&fake, "0.1.0", 'a', None);
    let index = index(vec![("web", vec![release.clone()])]);
    let registry = registry(&fake, None);
    let plugins = tempfile::tempdir().unwrap();
    std::fs::write(plugins.path().join("web.lua"), "return {}").unwrap();

    let held = plugins.path().join(".held");
    std::fs::create_dir(&held).unwrap();
    let lock_target = held.join("kura.lock");
    std::fs::write(&lock_target, "version = 1\n").unwrap();
    std::os::unix::fs::symlink(&lock_target, plugins.path().join(LOCK_FILE)).unwrap();

    let set_mode = |mode| {
        std::fs::set_permissions(&held, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set_mode(0o555);
    let probe = held.join("probe");
    let can_write = std::fs::write(&probe, b"x").is_ok();
    set_mode(0o755);
    let _ = std::fs::remove_file(&probe);
    if can_write {
        return;
    }
    set_mode(0o555);

    let err = registry
        .install(plugins.path(), &index, "web", &release, true)
        .unwrap_err();
    set_mode(0o755);

    assert!(matches!(err, Error::Lock(_)), "{err}");
    assert!(
        plugins.path().join("web.lua").is_file(),
        "the forced-over script is restored"
    );
    assert!(
        !plugins.path().join("web").exists(),
        "nothing was installed"
    );
}

fn empty_release(commit: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({"schema":1,"base":BASE,"commit":commit,"packages":{}}))
        .unwrap()
}

#[test]
fn a_partial_cache_publication_cannot_validate_another_index() {
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    *fake.index.lock().unwrap() = Some((empty_release("published"), "old".into()));
    let client = Registry::with_transport(INDEX_URL, Some(root.path().into()), Box::new(fake));
    assert_eq!(client.index(true).unwrap().index.commit, "published");
    let key = &sha(INDEX_URL.as_bytes())[..16];
    std::fs::write(
        root.path().join(format!("{key}.json")),
        empty_release("unconfirmed"),
    )
    .unwrap();
    assert_eq!(client.index(true).unwrap().index.commit, "published");
}

#[test]
fn revalidating_an_index_cannot_refresh_its_replacement() {
    struct Replace(std::path::PathBuf);
    impl Transport for Replace {
        fn get(&self, url: &str, tag: Option<&str>, _: u64) -> Result<Reply, String> {
            assert_eq!(tag, Some("one"));
            let next = Fake::default();
            *next.index.lock().unwrap() = Some((empty_release("replacement"), "two".into()));
            Registry::with_transport(url, Some(self.0.clone()), Box::new(next))
                .index(true)
                .unwrap();
            for entry in std::fs::read_dir(&self.0).unwrap() {
                let path = entry.unwrap().path();
                if path.is_file() {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(path)
                        .unwrap()
                        .set_modified(std::time::UNIX_EPOCH)
                        .unwrap();
                }
            }
            Ok(Reply::NotModified)
        }
    }
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    *fake.index.lock().unwrap() = Some((empty_release("first"), "one".into()));
    let client =
        Registry::with_transport(INDEX_URL, Some(root.path().into()), Box::new(fake.clone()));
    client.index(true).unwrap();
    let slow = Registry::with_transport(
        INDEX_URL,
        Some(root.path().into()),
        Box::new(Replace(root.path().into())),
    );
    slow.index(true).unwrap();
    *fake.down.lock().unwrap() = true;
    let fetched = client.index(false).unwrap();
    assert_eq!(fetched.index.commit, "replacement");
    assert!(
        fetched.stale.is_some(),
        "the old 304 refreshed the unrelated replacement"
    );
}

#[test]
fn a_legacy_cache_has_no_authority_to_revalidate_but_survives_offline() {
    let root = tempfile::tempdir().unwrap();
    let key = &sha(INDEX_URL.as_bytes())[..16];
    std::fs::write(
        root.path().join(format!("{key}.json")),
        empty_release("legacy"),
    )
    .unwrap();
    std::fs::write(root.path().join(format!("{key}.etag")), "mismatched").unwrap();
    let fake = Fake::default();
    *fake.down.lock().unwrap() = true;
    let client = registry(&fake, Some(root.path()));
    let stale = client.index(false).unwrap();
    assert_eq!(stale.index.commit, "legacy");
    assert!(stale.stale.is_some());
    *fake.down.lock().unwrap() = false;
    *fake.index.lock().unwrap() = Some((empty_release("fresh"), "mismatched".into()));
    assert_eq!(client.index(false).unwrap().index.commit, "fresh");
    assert!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .all(|(_, tag)| tag.is_none())
    );
}

#[test]
fn a_response_without_a_tag_retires_the_old_validator() {
    struct Untagged;
    impl Transport for Untagged {
        fn get(&self, _: &str, tag: Option<&str>, _: u64) -> Result<Reply, String> {
            if tag.is_some() {
                Ok(Reply::Body {
                    bytes: empty_release("untagged"),
                    etag: None,
                })
            } else {
                Ok(Reply::NotModified)
            }
        }
    }
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    *fake.index.lock().unwrap() = Some((empty_release("first"), "tag".into()));
    let client = registry(&fake, Some(root.path()));
    client.index(false).unwrap();
    let change = Registry::with_transport(INDEX_URL, Some(root.path().into()), Box::new(Untagged));
    assert_eq!(change.index(true).unwrap().index.commit, "untagged");
    assert!(matches!(change.index(true), Err(Error::Index(_))));
    assert_eq!(client.index(false).unwrap().index.commit, "untagged");
    assert_eq!(client.index(true).unwrap().index.commit, "first");
    assert_eq!(fake.calls.lock().unwrap().last().unwrap().1, None);
}

#[test]
fn a_cache_publication_error_keeps_the_response_and_other_registry_intact() {
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    *fake.index.lock().unwrap() = Some((empty_release("first"), "one".into()));
    let first = registry(&fake, Some(root.path()));
    first.index(false).unwrap();
    let second = Registry::with_transport(
        "https://other.invalid/",
        Some(root.path().into()),
        Box::new(fake.clone()),
    );
    assert!(matches!(second.index(false), Err(Error::Network(_))));
    let invalid = root.path().join("file");
    std::fs::write(&invalid, b"keep").unwrap();
    *fake.index.lock().unwrap() = Some((empty_release("second"), "two".into()));
    assert_eq!(
        registry(&fake, Some(&invalid))
            .index(true)
            .unwrap()
            .index
            .commit,
        "second"
    );
    assert_eq!(std::fs::read(&invalid).unwrap(), b"keep");
    assert_eq!(first.index(false).unwrap().index.commit, "first");
}

#[test]
fn edits_and_additions_during_a_download_survive_a_nonforced_update() {
    use std::sync::mpsc::{SyncSender, sync_channel};
    struct Paused {
        inner: Fake,
        start: Mutex<Option<SyncSender<SyncSender<()>>>>,
    }
    impl Transport for Paused {
        fn get(&self, url: &str, etag: Option<&str>, limit: u64) -> Result<Reply, String> {
            if let Some(start) = self.start.lock().unwrap().take() {
                let (resume, wait) = sync_channel(0);
                start.send(resume).unwrap();
                wait.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            self.inner.get(url, etag, limit)
        }
    }
    for file in ["init.lua", "notes.txt"] {
        let fake = Fake::default();
        let old = web(&fake, "0.1.0", 'a', None);
        let new = web(&fake, "0.2.0", 'b', None);
        let index = index(vec![("web", vec![new.clone(), old.clone()])]);
        let plugins = tempfile::tempdir().unwrap();
        let dir = plugins.path();
        registry(&fake, None)
            .install(dir, &index, "web", &old, false)
            .unwrap();
        let lock = std::fs::read(dir.join(LOCK_FILE)).unwrap();
        let (start, waiting) = sync_channel(0);
        let paused = Registry::with_transport(
            INDEX_URL,
            None,
            Box::new(Paused {
                inner: fake,
                start: Mutex::new(Some(start)),
            }),
        );
        let edit = dir.join("web").join(file);
        let result = std::thread::scope(|scope| {
            let update = scope.spawn(|| paused.install(dir, &index, "web", &new, false));
            let resume = waiting.recv_timeout(Duration::from_secs(10)).unwrap();
            std::fs::write(&edit, "local edit").unwrap();
            resume.send(()).unwrap();
            update.join().unwrap()
        });
        assert!(matches!(result, Err(Error::Conflict(_))), "{result:?}");
        assert_eq!(std::fs::read(&edit).unwrap(), b"local edit");
        assert_eq!(std::fs::read(dir.join(LOCK_FILE)).unwrap(), lock);
    }
}

#[test]
fn a_failed_staging_write_does_not_block_retry() {
    let fake = Fake::default();
    let toml = manifest("web", "1.0.0", 3, &[]);
    let bad = release(
        &fake,
        "web",
        "1.0.0",
        'a',
        &[
            ("plugin.toml", &toml),
            ("init.lua", ""),
            ("lua/a.lua", ""),
            ("lua/a.lua/b.lua", ""),
        ],
        &[],
    );
    let good = pkg(&fake, "web", "2.0.0", 'b');
    let index = index(vec![("web", vec![good.clone(), bad.clone()])]);
    let dir = tempfile::tempdir().unwrap();
    let client = registry(&fake, None);
    assert!(
        client
            .install(dir.path(), &index, "web", &bad, false)
            .is_err()
    );
    client
        .install(dir.path(), &index, "web", &good, false)
        .unwrap();
}
