use super::{Ctx, Lock, Registry, parse_spec};
use crossbeam_channel::{Receiver, Sender, bounded};
use kage_kura::{Reply, Transport};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use std::path::Path;

const SOURCE: &str = "https://registry.invalid/";

fn digest(body: &str) -> String {
    use std::fmt::Write as _;
    let mut hash = String::new();
    for byte in Sha256::digest(body) {
        write!(hash, "{byte:02x}").unwrap();
    }
    hash
}

struct Fixture {
    name: &'static str,
    version: u8,
    pause: Option<(Sender<()>, Receiver<()>)>,
}

impl Transport for Fixture {
    fn get(&self, url: &str, _: Option<&str>, _: u64) -> Result<Reply, String> {
        let name = self.name;
        let version = format!("{}.0.0", self.version);
        let manifest = format!("name = \"{name}\"\nversion = \"{version}\"\n");
        let files = [
            ("stav.pkg.stav", manifest.as_str()),
            (
                "kage.plugin.stav",
                "descriptor_version = 1\napi = 1\ncapabilities = []\n",
            ),
            ("init.stav", "# nothing yet\n"),
        ];
        let bytes = if url.ends_with('/') {
            if let Some((started, resume)) = &self.pause {
                started.send(()).unwrap();
                resume
                    .recv_timeout(std::time::Duration::from_secs(15))
                    .unwrap();
            }
            let entries = files.map(|(path, body)| {
                json!({
                    "path": path, "size": body.len(), "sha256": digest(body)
                })
            });
            json!({
                "schema":2, "base":"https://raw.invalid", "commit":"a".repeat(40),
                "packages":{(name):{"releases":[{
                    "version":version, "api":1, "commit":"b".repeat(40), "files":entries
                }]}}
            })
            .to_string()
            .into_bytes()
        } else {
            files
                .iter()
                .find(|(path, _)| url.ends_with(path))
                .unwrap()
                .1
                .as_bytes()
                .to_vec()
        };
        Ok(Reply::Body { bytes, etag: None })
    }
}

fn install(dir: &Path, source: &str, name: &'static str, version: u8) {
    let registry = Registry::with_transport(
        source,
        None,
        Box::new(Fixture {
            name,
            version,
            pause: None,
        }),
    );
    let index = registry.index(true).unwrap().index;
    registry
        .install(dir, &index, name, index.resolve(name, None).unwrap(), false)
        .unwrap();
}

#[test]
fn update_rechecks_the_selected_package_after_fetching_the_index() {
    for force in [false, true] {
        for change in [
            "remove",
            "upgrade",
            "source",
            "commit",
            "files",
            "unrelated",
        ] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path();
            install(dir, SOURCE, "web", 1);
            let (started, fetching) = bounded(0);
            let (resume, paused) = bounded(0);
            let ctx = Ctx {
                plugins_dir: dir.to_owned(),
                config_path: dir.join("kage.config.stav"),
                user: super::PluginsConfig::default(),
                registry: Registry::with_transport(
                    SOURCE,
                    None,
                    Box::new(Fixture {
                        name: "web",
                        version: 2,
                        pause: Some((started, paused)),
                    }),
                ),
            };
            std::thread::scope(move |scope| {
                let updating = scope.spawn(move || ctx.update(&[], force, false).unwrap());
                fetching
                    .recv_timeout(std::time::Duration::from_secs(15))
                    .unwrap();
                match change {
                    "remove" => assert!(kage_kura::remove(dir, "web").unwrap()),
                    "upgrade" => install(dir, SOURCE, "web", 3),
                    "source" => install(dir, "https://mirror.invalid/", "web", 1),
                    "unrelated" => install(dir, SOURCE, "other", 1),
                    _ => {
                        let mut lock = Lock::load(dir).unwrap();
                        let web = lock.plugins.get_mut("web").unwrap();
                        if change == "commit" {
                            web.commit = "c".repeat(40);
                        } else {
                            let body = "# changed\n";
                            std::fs::write(dir.join("web/init.stav"), body).unwrap();
                            web.files.insert("init.stav".into(), digest(body));
                        }
                        lock.save(dir).unwrap();
                    }
                }
                let before = Lock::load(dir).unwrap();
                resume.send(()).unwrap();
                let ok = updating.join().unwrap();
                let after = Lock::load(dir).unwrap();
                assert_eq!(ok, change == "unrelated", "{change} force={force}");
                if ok {
                    assert_eq!(after.plugins["other"], before.plugins["other"]);
                    assert_eq!(after.plugins["web"].version.major, 2);
                } else {
                    assert_eq!(after, before);
                }
                if let Some(web) = after.plugins.get("web") {
                    assert!(web.changed_files(&dir.join("web")).is_empty());
                } else {
                    assert!(!dir.join("web").exists());
                }
            });
        }
    }
}

#[test]
fn removing_a_package_takes_its_grants_and_its_disabled_entry_along() {
    let root = tempfile::tempdir().unwrap();
    let (plugins, config) = (
        root.path().join("plugins"),
        root.path().join("kage.config.stav"),
    );
    install(&plugins, SOURCE, "web", 1);
    std::fs::write(
        &config,
        "plugins.disabled = [\"other\", \"web\"]\n\
         plugins.capabilities = { \"web\" = [\"tools\"], \"other\" = [\"mcp\"] }\n",
    )
    .unwrap();

    assert!(super::remove(&plugins, &config, "web").unwrap());

    assert!(!plugins.join("web").exists());
    let saved = super::Config::load(&config).unwrap().plugins;
    assert_eq!(saved.disabled, ["other"]);
    assert_eq!(saved.capabilities.keys().collect::<Vec<_>>(), ["other"]);
    assert!(!super::remove(&plugins, &config, "web").unwrap());

    let left = super::remove(&plugins, &config, "other").unwrap();
    assert!(left, "its folder is gone, but its settings were not");
    let saved = super::Config::load(&config).unwrap().plugins;
    assert!(saved.disabled.is_empty() && saved.capabilities.is_empty());
}

#[test]
fn a_plugin_whose_grants_cannot_be_taken_back_stays() {
    let root = tempfile::tempdir().unwrap();
    let (plugins, config) = (
        root.path().join("plugins"),
        root.path().join("kage.config.stav"),
    );
    install(&plugins, SOURCE, "web", 1);
    std::fs::write(&config, "plugins.capabilities = {").unwrap();
    assert!(super::remove(&plugins, &config, "web").is_err());
    assert!(plugins.join("web").exists());
}

#[test]
fn removing_asks_about_every_folder_it_would_delete() {
    let root = tempfile::tempdir().unwrap();
    let plugins = root.path().join("plugins");
    install(&plugins, SOURCE, "web", 1);
    let ctx = Ctx {
        plugins_dir: plugins.clone(),
        config_path: root.path().join("kage.config.stav"),
        user: super::PluginsConfig::default(),
        registry: Registry::new(SOURCE.to_owned(), None),
    };
    let asked = |name: &str| ctx.removal_question(name).unwrap();
    assert!(asked("web").unwrap().contains("brings it back"));

    std::fs::remove_file(plugins.join("web/kage.plugin.stav")).unwrap();
    std::fs::write(plugins.join("web/notes.txt"), "mine").unwrap();
    assert!(asked("web").unwrap().contains("Your changes"));

    std::fs::create_dir(plugins.join("folder")).unwrap();
    assert_eq!(asked("folder"), None, "it is no plugin, so it stays");
    #[cfg(unix)]
    {
        std::fs::rename(plugins.join("web"), root.path().join("checkout")).unwrap();
        std::os::unix::fs::symlink(root.path().join("checkout"), plugins.join("web")).unwrap();
        assert_eq!(asked("web"), None, "only the link goes");
    }
}

#[test]
fn a_spec_names_a_package_and_maybe_a_version() {
    assert_eq!(parse_spec("web").unwrap(), ("web", None));
    let (name, version) = parse_spec("web@1.2.3").unwrap();
    assert_eq!(
        (name, version.unwrap().to_string()),
        ("web", "1.2.3".into())
    );
    assert!(parse_spec("web@latest").is_err());
    assert!(parse_spec("../web").is_err());
}

#[test]
fn repeated_package_names_request_one_update() {
    struct Once {
        files: std::sync::Mutex<std::collections::HashSet<String>>,
    }
    impl Transport for Once {
        fn get(&self, url: &str, tag: Option<&str>, limit: u64) -> Result<Reply, String> {
            if !url.ends_with('/') {
                assert!(
                    self.files.lock().unwrap().insert(url.to_owned()),
                    "duplicate download of {url}"
                );
            }
            Fixture {
                name: "web",
                version: 2,
                pause: None,
            }
            .get(url, tag, limit)
        }
    }
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    install(dir, SOURCE, "web", 1);
    let ctx = Ctx {
        plugins_dir: dir.to_owned(),
        config_path: dir.join("kage.config.stav"),
        user: super::PluginsConfig::default(),
        registry: Registry::with_transport(
            SOURCE,
            None,
            Box::new(Once {
                files: std::sync::Mutex::new(std::collections::HashSet::new()),
            }),
        ),
    };
    assert!(
        ctx.update(&["web".into(), "web".into()], false, false)
            .unwrap()
    );
    assert_eq!(Lock::load(dir).unwrap().plugins["web"].version.major, 2);
}
