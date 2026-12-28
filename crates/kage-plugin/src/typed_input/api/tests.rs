use super::*;

type Files = [(&'static str, String); 4];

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
fn invalid_declarations_are_refused_with_their_location() {
    let check = |source: &str| check_declarations("fixture.stav", source, "Root");
    check("struct Root { size: Int = 1 }\n").unwrap();
    for source in [
        "struct Root { size: }\n",
        "struct Root { size: Option<> }\n",
        "struct Root { size: Missing }\n",
        "struct Root { size: Int = \"1\" }\n",
        "struct Root {}\nstruct Root {}\n",
        "type Size = small | small\nstruct Root { size: Size }\n",
    ] {
        let reason = check(source).unwrap_err();
        assert!(reason.contains("fixture.stav:"), "{source}{reason}");
    }
    assert!(check("struct Other {}\n").is_err());
}

#[test]
fn editor_and_host_declarations_agree_on_static_signatures() {
    let good = example(false);
    compiler(Profile::DescriptorV1, &good, "kage.plugin.stav").unwrap();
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
        assert!(compiler(profile, &files, "kage.plugin.stav").is_err());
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
    use crate::typed_input::{CommandIds, Input, check_inputs};

    const OWNER: &str = "local-review";

    fn read_from(files: &Files, directory: &str, owner: &str) -> Result<Descriptor, InputError> {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(directory);
        fs::create_dir(&root).unwrap();
        for (name, text) in [&files[0], &files[3]] {
            fs::write(root.join(name), text).unwrap();
        }
        Descriptor::read(&root, owner)
    }

    fn read(files: &Files) -> Result<Descriptor, InputError> {
        read_from(files, OWNER, OWNER)
    }

    #[test]
    fn metadata_alone_describes_requests_without_an_entry() {
        let mut files = example(false);
        assert_eq!(
            files.each_ref().map(|(name, _)| *name),
            [
                "kage.plugin.stav",
                "init.stav",
                "modules/review.stav",
                "stav.pkg.stav"
            ]
        );
        let parsed = read(&files).unwrap();
        assert_eq!(parsed.owner, OWNER);
        assert_eq!(parsed.version, semver::Version::new(0, 1, 0));
        assert_eq!(
            parsed.requests,
            BTreeSet::from([Capability::DraftInsert, Capability::SessionStatus])
        );
        files[0].1 = files[0].1.replace("draft_insert, session_status", "");
        assert!(read(&files).unwrap().requests.is_empty());
    }

    #[test]
    fn descriptive_metadata_is_optional_and_typed() {
        let mut files = example(false);
        files[0].1.push_str(
            r#"description = "Summarize a review"
authors = ["Example Author"]
license = "MIT"
homepage = "https://example.invalid"
repository = "https://example.invalid/source"
tags = ["review"]
"#,
        );
        compiler(Profile::DescriptorV1, &files, "kage.plugin.stav").unwrap();
        assert_eq!(read(&files).unwrap().owner, OWNER);
        files[0].1 = files[0].1.replace("[\"review\"]", "\"review\"");
        assert_eq!(read(&files).err().unwrap().code(), "check");
    }

    #[test]
    fn metadata_needs_both_documents_under_their_current_names() {
        for index in [0, 3] {
            let mut files = example(false);
            files[index].0 = "plugin.stav";
            let error = read(&files).err().unwrap();
            assert_eq!(error.code(), "source-missing");
        }
    }

    #[test]
    fn the_descriptor_cannot_name_or_version_the_package() {
        for field in ["id = \"local-review\"\n", "version = \"0.1.0\"\n"] {
            let mut files = example(false);
            files[0].1.push_str(field);
            assert_eq!(read(&files).err().unwrap().code(), "check", "{field}");
        }
        for field in ["name = \"local-review\"\n", "version = \"0.1.0\"\n"] {
            let mut files = example(false);
            files[3].1 = files[3].1.replace(field, "");
            assert_eq!(read(&files).err().unwrap().code(), "check", "{field}");
        }
    }

    #[test]
    fn owner_must_agree_with_both_host_and_directory_and_not_claim_reserved_names() {
        for (name, directory, owner) in [
            (OWNER, "different", OWNER),
            (OWNER, OWNER, "different"),
            ("native", "native", "native"),
            ("kage", "kage", "kage"),
            ("builtin", "builtin", "builtin"),
        ] {
            let mut files = example(false);
            files[3].1 = files[3].1.replace(OWNER, name);
            let error = read_from(&files, directory, owner).err().unwrap();
            assert_eq!(error.to_string(), "extension-owner input 0");
        }
    }

    #[test]
    fn an_invalid_package_name_reports_the_rule_and_not_the_name() {
        let long = "a".repeat(65);
        for name in ["NaTiVe", "not.valid", "snake_case", "1st", "", &long] {
            let mut files = example(false);
            files[3].1 = files[3].1.replace(OWNER, name);
            let error = read(&files).err().unwrap();
            assert_eq!(error.code(), "check");
            let text = error.to_string();
            assert!(text.contains("E0803:1:"), "{text}");
            assert!(text.contains("[a-z][a-z0-9-]{0,63}"), "{text}");
            assert!(name.is_empty() || !text.contains(name), "{text}");
        }
    }

    #[test]
    fn a_manifest_cannot_declare_any_dependency() {
        for dependency in [
            "path = \"../private-canary\"",
            "url = \"https://example.invalid/private-canary.tar.gz\"",
        ] {
            let mut files = example(false);
            let deps = format!("deps = {{ helper = {{ {dependency} }} }}\n");
            files[3].1.push_str(&deps);
            let error = read(&files).err().unwrap();
            assert_eq!(error.code(), "check");
            let text = error.to_string();
            assert!(text.contains("manifest-dependencies:1:0"), "{text}");
            assert!(!text.contains("private-canary"), "{text}");
        }
        let mut files = example(false);
        files[3].1.push_str("deps = {}\n");
        assert!(read(&files).is_ok());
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
            for index in [0, 3] {
                files[index].1 = files[index].1.replace(old, new);
            }
            compiler(Profile::DescriptorV1, &files, "kage.plugin.stav").unwrap();
            assert_eq!(read(&files).err().unwrap().code(), code);
        }
    }

    #[test]
    fn a_descriptor_cannot_choose_an_entry_import_or_add_a_capability() {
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
            let mut files = example(false);
            files[0].1 = files[0].1.replace(old, new);
            assert_eq!(read(&files).err().unwrap().code(), code, "{new}");
        }
    }

    #[test]
    fn exporting_a_command_symbol_does_not_extend_its_settings_role() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join(".kage")).unwrap();
        let binding = r#"keybindings = { bindings = { "r" = "local-review.summarize" } }"#;
        let mut files = example(false);
        files[1] = ("kage.config.stav", binding.to_owned());
        compiler(Profile::UserV1, &files, "kage.config.stav").unwrap();
        compiler(Profile::ProjectV1, &files, "kage.config.stav").unwrap();
        assert!(compiler(Profile::ManagedV1, &files, "kage.config.stav").is_err());
        for path in ["kage.config.stav", ".kage/kage.config.stav"] {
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
        let managed = format!("schema = 1\n{binding}");
        fs::write(root.join("kage.managed.stav"), managed).unwrap();
        let managed = check_inputs(&[input(Role::Managed, settings::MANAGED)], ids);
        assert_eq!(managed.err().unwrap().code(), "check");
    }

    #[test]
    fn descriptor_decode_limit_charges_every_manifest_field() {
        // Both documents cost 239 units with this name and no version
        // payload: the bookkeeping of the hook map fields, the tagged
        // hook's second field, the settings field, the optional
        // resources field and the empty projections map.
        for (size, field, accepted) in [
            (912, "", true),
            (913, "", false),
            (912, "deps = {}\n", true),
            (909, "stav = \"0.6\"\n", true),
            (910, "stav = \"0.6\"\n", false),
            (909, "stav = (\"0.6\")\n", true),
            (910, "stav = (\"0.6\")\n", false),
        ] {
            let version = format!("0.1.0+{}", "v".repeat(size - 6));
            let mut files = example(false);
            files[0].1 = files[0].1.replace("draft_insert, session_status", "");
            files[3].1 = files[3].1.replace("0.1.0", &version);
            files[3].1.push_str(field);
            let result = read(&files);
            if accepted {
                assert_eq!(result.unwrap().version.to_string(), version);
            } else {
                let error = result.err().expect("the package exceeds the limit");
                assert_eq!(error.to_string(), "decoded-limit input 0");
            }
        }
    }
}
