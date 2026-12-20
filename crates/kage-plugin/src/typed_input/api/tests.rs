use super::*;

type Files = [(&'static str, String); 3];

fn sources(files: &Files) -> MemoryLoader {
    files
        .iter()
        .fold(MemoryLoader::new(), |loader, (path, source)| {
            loader.with_file(Path::new("pkg").join(path), source)
        })
}

fn compiler(profile: Profile, files: &Files, entry: &str) -> Result<(), stav::Diagnostics> {
    let interface = profile.interface().unwrap();
    let (host, mut spec) = Host::from_interface("api.stav", &interface, sources(files))?;
    spec.entries.push(Path::new("pkg").join(entry));
    spec.import_roots.push(ImportRoot::new("pkg"));
    stav::check(&host, &spec).map(|_| ())
}

#[test]
fn valid_but_outdated_interfaces_fail_closed() {
    for profile in [
        Profile::UserV1,
        Profile::ProjectV1,
        Profile::ManagedV1,
        Profile::DescriptorV1,
        Profile::ExtensionV1,
    ] {
        let text = profile.interface().unwrap();
        profile.check_interface(&text).unwrap();
        let stale = text.replace("#! unique-attributes\n", "");
        Host::from_interface("stale.stav", &stale, MemoryLoader::new()).unwrap();
        assert_eq!(
            profile.check_interface(&stale).unwrap_err().code(),
            "stale-interface"
        );
    }
    let profile = Profile::ExtensionV1;
    let stale = profile
        .interface()
        .unwrap()
        .replace("List<StatusEffect>", "List<CommandEffect>");
    Host::from_interface("stale.stav", &stale, MemoryLoader::new()).unwrap();
    assert_eq!(
        profile.check_interface(&stale).unwrap_err().code(),
        "stale-interface"
    );
}

#[test]
fn editor_and_host_declarations_agree_on_static_signatures() {
    let good = example(false);
    compiler(Profile::DescriptorV1, &good, "plugin.stav").unwrap();
    let mut arity = example(false);
    arity[2].1 = arity[2].1.replace("scope: Str", "scope: Str, extra: Int");
    let mut finish_arity = example(false);
    finish_arity[2].1 = finish_arity[2]
        .1
        .replace("count: Int", "count: Int, extra: Int");
    let mut missing = example(false);
    missing[1]
        .1
        .push_str("command second { run = review.missing }\n");
    let mut variant = example(false);
    variant[2].1 = variant[2].1.replace("insert(", "badge(");
    for (files, valid) in [
        (good, true),
        (example(true), false),
        (arity, false),
        (finish_arity, false),
        (missing, false),
        (variant, false),
    ] {
        for (_, source) in &files {
            assert!(stav::parse(source).diagnostics.is_empty());
        }
        let (host, spec) = host(
            Role::Extension {
                approved_revision: None,
            },
            EXTENSION,
            sources(&files),
            Path::new("pkg"),
            Path::new("init.stav"),
        );
        assert_eq!(stav::check(&host, &spec).is_ok(), valid);
        assert_eq!(
            compiler(Profile::ExtensionV1, &files, "init.stav").is_ok(),
            valid
        );
    }
}

#[test]
fn settings_and_package_declarations_cannot_stand_in_for_one_another() {
    let mut files = example(false);
    for profile in [Profile::UserV1, Profile::ManagedV1, Profile::ProjectV1] {
        assert!(compiler(profile, &files, "init.stav").is_err());
        assert!(compiler(profile, &files, "plugin.stav").is_err());
    }
    files[1].1 = "ui = { mouse = true }\n".to_owned();
    compiler(Profile::UserV1, &files, "init.stav").unwrap();
    assert!(compiler(Profile::ExtensionV1, &files, "init.stav").is_err());
    assert!(compiler(Profile::DescriptorV1, &files, "init.stav").is_err());
}

#[cfg(target_os = "linux")]
mod metadata {
    use std::fs;

    use super::*;

    const OWNER: &str = "local-review";

    fn read(text: &str, directory: &str, owner: &str) -> Result<Descriptor, InputError> {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(directory);
        fs::create_dir(&root).unwrap();
        fs::write(root.join("plugin.stav"), text).unwrap();
        Descriptor::read(&root, owner)
    }

    #[test]
    fn metadata_alone_describes_requests_without_an_entry() {
        let [(name, text), (entry, _), _] = example(false);
        assert_eq!((name, entry), ("plugin.stav", "init.stav"));
        let parsed = read(&text, OWNER, OWNER).unwrap();
        assert_eq!(parsed.owner, OWNER);
        assert_eq!(parsed.version, semver::Version::new(0, 1, 0));
        assert_eq!(
            parsed.requests,
            BTreeSet::from([Capability::DraftInsert, Capability::SessionStatus])
        );
        let no_requests = text.replace("draft_insert, session_status", "");
        assert!(
            read(&no_requests, OWNER, OWNER)
                .unwrap()
                .requests
                .is_empty()
        );
    }

    #[test]
    fn owner_must_agree_with_both_host_and_directory_and_not_claim_reserved_names() {
        let text = &example(false)[0].1;
        for (name, directory, owner) in [
            (OWNER, "different", OWNER),
            (OWNER, OWNER, "different"),
            ("NaTiVe", "NaTiVe", "NaTiVe"),
            ("KAGE", "KAGE", "KAGE"),
            ("not.valid", "not.valid", "not.valid"),
        ] {
            let error = read(&text.replace(OWNER, name), directory, owner)
                .err()
                .unwrap();
            assert_eq!(error.code(), "extension-owner");
            assert!(!error.to_string().contains(name));
        }
    }

    #[test]
    fn descriptor_version_and_api_are_not_negotiated_by_the_type_checker() {
        for (old, new, code) in [
            (
                "descriptor_version = 1",
                "descriptor_version = 2",
                "descriptor-version",
            ),
            ("api = 1", "api = 0", "extension-api"),
            ("0.1.0", "latest", "package-version"),
            ("draft_insert", "session_status", "duplicate-capability"),
            ("capabilities = [draft_insert, session_status]", "", "eval"),
        ] {
            let mut files = example(false);
            files[0].1 = files[0].1.replace(old, new);
            compiler(Profile::DescriptorV1, &files, "plugin.stav").unwrap();
            assert_eq!(read(&files[0].1, OWNER, OWNER).err().unwrap().code(), code);
        }
    }

    #[test]
    fn a_descriptor_cannot_choose_an_entry_import_or_add_a_capability() {
        let text = &example(false)[0].1;
        for (old, new, code) in [
            ("draft_insert", "unknown_request", "check"),
            ("api = 1", "api = 1\nentry = \"other.stav\"", "check"),
            ("api = 1", "api = 1 + 0", "data-only"),
            (
                "descriptor_version",
                "import \"./modules/review.stav\" as r\ndescriptor_version",
                "imports-denied",
            ),
        ] {
            let error = read(&text.replace(old, new), OWNER, OWNER).err().unwrap();
            assert_eq!(error.code(), code, "{new}");
        }
    }

    #[test]
    fn exporting_a_command_symbol_does_not_extend_its_settings_role() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join(".kage")).unwrap();
        let binding = r#"keybindings = { bindings = { "r" = "local-review.summarize" } }"#;
        let mut files = example(false);
        files[1] = ("config.stav", binding.to_owned());
        compiler(Profile::UserV1, &files, "config.stav").unwrap();
        compiler(Profile::ProjectV1, &files, "config.stav").unwrap();
        assert!(compiler(Profile::ManagedV1, &files, "config.stav").is_err());
        for path in ["config.stav", ".kage/config.stav"] {
            fs::write(root.join(path), binding).unwrap();
        }
        let ids = CommandIds {
            user: &["local-review.summarize"],
            project: &["native.scroll"],
        };
        let input = |role, schema| Input { root, role, schema };
        check_inputs(&[input(Role::User, settings::USER)], ids).unwrap();
        let project = check_inputs(&[input(Role::Project, settings::PROJECT)], ids);
        assert_eq!(project.err().unwrap().code(), "command-not-approved");
        fs::write(root.join("managed.stav"), format!("schema = 1\n{binding}")).unwrap();
        let managed = check_inputs(&[input(Role::Managed, settings::MANAGED)], ids);
        assert_eq!(managed.err().unwrap().code(), "check");
    }

    #[test]
    fn descriptor_decode_limit_charges_metadata_as_well_as_version_text() {
        let text = example(false)[0]
            .1
            .replace("draft_insert, session_status", "");
        // Root and fields cost 80 units with this ID, empty list and no version payload.
        for size in [943, 944, 945, 944] {
            let version = format!("0.1.0+{}", "v".repeat(size - 6));
            let result = read(&text.replace("0.1.0", &version), OWNER, OWNER);
            if size <= 944 {
                assert_eq!(result.unwrap().version.to_string(), version);
            } else {
                assert_eq!(result.err().unwrap().code(), "decoded-limit");
            }
        }
    }
}
