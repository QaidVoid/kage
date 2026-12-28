use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::symlink;

use nix::sys::stat::Mode;

use super::*;
use crate::typed_input::check_inputs as native_check_inputs;
use crate::typed_input::linux::read_bounded;

fn check_inputs(inputs: &[Input<'_>], user: &[&str]) -> Result<Vec<CheckedInput>, InputError> {
    native_check_inputs(inputs, CommandIds { user, project: &[] })
}

const SETTINGS: &str = r#"
struct Binding { command: CommandId }
struct Root {
    name: Str = "fallback"
    bindings: Map<Str, Binding> = {} block binding
}
"#;
const DATA: &str = r#"struct Root { name: Str = "fallback" }"#;
const EXTENSION: &str = "struct Root { on_start: FnName<Fn(Int) -> Int> }";
// Charges 43 decoded units ahead of the descriptor.
const PACKAGE: &str = "name = \"package\"\nversion = \"1.0.0\"\n";

fn fixture() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn write(root: &Path, name: &str, text: impl AsRef<[u8]>) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn input<'a>(root: &'a Path, role: Role<'a>) -> Input<'a> {
    let schema = match role {
        Role::User => SETTINGS,
        Role::Extension { .. } => EXTENSION,
        _ => DATA,
    };
    Input { root, role, schema }
}

fn code(result: Result<Vec<CheckedInput>, InputError>) -> &'static str {
    result.err().expect("the source should be rejected").code
}

#[test]
fn typed_config_resolves_nested_modules_and_checked_command_ids() {
    let dir = fixture();
    let root = dir.path();
    write(
        root,
        "kage.config.stav",
        "import \"./modules/nested/rules.stav\" as r\nname = r.title\nbinding x { command = \"local.summarize\" }\n",
    );
    write(
        root,
        "modules/nested/rules.stav",
        "import \"../text.stav\" as t\nlet title = t.title\n",
    );
    write(root, "modules/text.stav", "let title = \"worked\"\n");
    let data = check_inputs(&[input(root, Role::User)], &["local.summarize"]).unwrap();
    assert_eq!(
        data[0].value.get("name"),
        Some(&Value::Str("worked".into()))
    );
    let rejected = check_inputs(&[input(root, Role::User)], &[]);
    assert_eq!(code(rejected), "command-not-approved");
}

#[test]
fn four_data_roles_are_independent_and_cannot_import_or_execute() {
    let dir = fixture();
    let root = dir.path();
    write(root, "stav.pkg.stav", PACKAGE);
    for (role, path) in [
        (Role::Managed, "kage.managed.stav"),
        (Role::Project, ".kage/kage.config.stav"),
        (Role::Theme("blue"), "themes/blue.theme.stav"),
        (Role::Theme("deep.blue"), "themes/deep.blue.theme.stav"),
        (Role::Descriptor, "kage.plugin.stav"),
    ] {
        write(root, path, "name = \"data\"\n");
        let loaded = check_inputs(&[input(root, role)], &[]).unwrap();
        assert_eq!(
            loaded[0].value.get("name"),
            Some(&Value::Str("data".into()))
        );
        write(root, path, "import \"./modules/missing.stav\" as m\n");
        assert_eq!(
            code(check_inputs(&[input(root, role)], &[])),
            "imports-denied"
        );
        write(root, path, "name = \"#{\"data\"}\"\n");
        assert_eq!(code(check_inputs(&[input(root, role)], &[])), "data-only");
    }
    assert_eq!(
        code(check_inputs(&[input(root, Role::Theme("../blue"))], &[])),
        "invalid-theme"
    );
}

#[test]
fn earlier_file_names_never_supply_a_role() {
    let dir = fixture();
    let root = dir.path();
    for path in [
        "config.stav",
        "managed.stav",
        ".kage/config.stav",
        "themes/blue.stav",
        "plugin.stav",
    ] {
        write(root, path, "name = \"earlier\"\n");
    }
    write(root, "stav.pkg.stav", PACKAGE);
    for role in [
        Role::User,
        Role::Managed,
        Role::Project,
        Role::Theme("blue"),
        Role::Descriptor,
        Role::Extension {
            approved_revision: Some([0; 32]),
        },
    ] {
        assert_eq!(
            code(check_inputs(&[input(root, role)], &[])),
            "source-missing",
            "{role:?}"
        );
    }
}

#[test]
fn extension_needs_exact_prior_consent_and_typed_own_module_reference() {
    let dir = fixture();
    let root = dir.path();
    let descriptor = "name = \"package\"\n";
    write(root, "stav.pkg.stav", PACKAGE);
    write(root, "kage.plugin.stav", descriptor);
    write(
        root,
        "init.stav",
        "import \"./modules/handlers.stav\" as h\non_start = h.start\n",
    );
    write(
        root,
        "modules/handlers.stav",
        "fn start(n: Int) -> Int = n + 1\n",
    );
    let dormant = input(
        root,
        Role::Extension {
            approved_revision: None,
        },
    );
    assert_eq!(
        code(check_inputs(
            &[input(&root.join("missing-root"), dormant.role)],
            &[]
        )),
        "extension-not-approved"
    );
    let frozen = Snapshot::capture(&dormant, 0, &mut Budget::default(), None).unwrap();
    let active = |rev| {
        input(
            root,
            Role::Extension {
                approved_revision: Some(rev),
            },
        )
    };
    let result = check_inputs(&[active(frozen.revision())], &[]).unwrap();
    assert_eq!(
        result[0].value.get("on_start"),
        Some(&Value::Str("h.start".into()))
    );

    write(root, "kage.plugin.stav", "name = \"changed\"\n");
    assert_eq!(
        code(check_inputs(&[active(frozen.revision())], &[])),
        "extension-not-approved"
    );
    write(root, "kage.plugin.stav", descriptor);

    write(
        root,
        "modules/handlers.stav",
        "fn start(n: Str) -> Str = n\n",
    );
    let frozen = Snapshot::capture(&dormant, 0, &mut Budget::default(), None).unwrap();
    assert_eq!(
        code(check_inputs(&[active(frozen.revision())], &[])),
        "check"
    );

    write(
        root,
        "init.stav",
        "fn start(n: Int) -> Int = n\non_start = start\n",
    );
    assert_eq!(
        code(check_inputs(&[active([0; 32])], &[])),
        "entry-function"
    );
    let user = Input {
        schema: EXTENSION,
        ..input(root, Role::User)
    };
    write(root, "kage.config.stav", "");
    assert_eq!(code(check_inputs(&[user], &[])), "handler-role");
}

#[test]
fn rejects_paths_that_are_not_local_imports_under_modules() {
    let dir = fixture();
    let root = dir.path();
    for path in [
        "./private.stav",
        "./modules/../../outside.stav",
        "../other/modules/content.stav",
        "pkg/stolen",
        "std/ops",
        "C:/Windows/system.ini",
        "./modules/foo:alternate.stav",
        r"./modules/foo\\outside.stav",
    ] {
        write(
            root,
            "kage.config.stav",
            format!("import \"{path}\" as r\n"),
        );
        assert_eq!(
            code(check_inputs(&[input(root, Role::User)], &[])),
            "import-outside-modules",
            "path case {path}"
        );
    }
    write(root, "kage.config.stav", "include \"./modules/r.stav\"\n");
    assert_eq!(
        code(check_inputs(&[input(root, Role::User)], &[])),
        "include-denied"
    );
}

#[test]
fn alias_cycle_missing_and_shared_module_have_distinct_outcomes() {
    let dir = fixture();
    let root = dir.path();
    let one = "import \"./modules/a.stav\" as r\nname = r.name\n";
    write(root, "kage.config.stav", one);
    assert_eq!(
        code(check_inputs(&[input(root, Role::User)], &[])),
        "source-missing"
    );

    write(
        root,
        "modules/a.stav",
        "import \"./b.stav\" as b\nlet name = b.name\n",
    );
    write(
        root,
        "modules/b.stav",
        "import \"./a.stav\" as a\nlet name = a.name\n",
    );
    assert_eq!(
        code(check_inputs(&[input(root, Role::User)], &[])),
        "import-cycle"
    );
    write(root, "modules/b.stav", "let name = \"ok\"\n");
    write(
        root,
        "kage.config.stav",
        "import \"./modules/a.stav\" as r\nimport \"./modules/b.stav\" as r\nname = r.name\n",
    );
    assert_eq!(
        code(check_inputs(&[input(root, Role::User)], &[])),
        "duplicate-import-alias"
    );
    write(
        root,
        "kage.config.stav",
        "import \"./modules/a.stav\" as r\nimport \"./modules/b.stav\" as b\nname = r.name\n",
    );
    assert!(check_inputs(&[input(root, Role::User)], &[]).is_ok());
}

#[test]
fn refuses_symlinks_hardlinks_nonregular_files_and_dangling_aliases() {
    let inside = fixture();
    let outside = fixture();
    let root = inside.path();
    let other = outside.path();
    write(
        root,
        "kage.config.stav",
        "import \"./modules/a.stav\" as a\nname = a.name\n",
    );
    write(other, "outside.stav", "let name = \"OUTSIDE\"\n");
    let a = root.join("modules/a.stav");
    fs::create_dir(a.parent().unwrap()).unwrap();
    symlink(other.join("outside.stav"), &a).unwrap();
    assert_eq!(
        code(check_inputs(&[input(root, Role::User)], &[])),
        "source-outside-root"
    );
    fs::remove_file(&a).unwrap();
    symlink(other.join("does-not-exist"), &a).unwrap();
    assert_eq!(
        code(check_inputs(&[input(root, Role::User)], &[])),
        "source-outside-root"
    );
    fs::remove_file(&a).unwrap();
    fs::hard_link(other.join("outside.stav"), &a).unwrap();
    assert_eq!(
        code(check_inputs(&[input(root, Role::User)], &[])),
        "source-alias"
    );
    fs::remove_file(&a).unwrap();
    nix::unistd::mkfifo(&a, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    assert_eq!(
        code(check_inputs(&[input(root, Role::User)], &[])),
        "not-regular"
    );
    fs::remove_file(&a).unwrap();
    fs::remove_dir(a.parent().unwrap()).unwrap();
    symlink(other, a.parent().unwrap()).unwrap();
    assert_eq!(
        code(check_inputs(&[input(root, Role::User)], &[])),
        "source-outside-root"
    );
}

#[test]
fn confined_reader_never_opens_replaced_leaf_after_pin() {
    let inside = fixture();
    let outside = fixture();
    let root = inside.path();
    write(root, "kage.config.stav", "name = \"safe\"\n");
    write(outside.path(), "outside.stav", "name = \"NOT SAFE\"\n");
    let reader = Reader::new(root).unwrap();
    let result = reader.read_after_pin(Path::new("kage.config.stav"), FILE_BYTES, || {
        fs::rename(root.join("kage.config.stav"), root.join("saved.stav")).unwrap();
        symlink(
            outside.path().join("outside.stav"),
            root.join("kage.config.stav"),
        )
        .unwrap();
    });
    match result {
        Ok((text, _)) => assert_eq!(text, "name = \"safe\"\n"),
        Err(error) => assert_eq!(error, "source-changed"),
    }
}

#[test]
fn discards_batch_after_captured_source_changes() {
    let dir = fixture();
    let root = dir.path();
    write(
        root,
        "kage.config.stav",
        "import \"./modules/a.stav\" as a\nname = a.name\n",
    );
    let flags = [input(root, Role::User)];
    for variant in 0..4 {
        write(root, "modules/a.stav", "let name = \"old\"\n");
        let changed = check_at_barrier(&flags, CommandIds::default(), None, || match variant {
            0 => write(root, "modules/a.stav", "let name = \"new\"\n"),
            1 => {
                write(root, "modules/other.stav", "let name = \"old\"\n");
                fs::rename(root.join("modules/other.stav"), root.join("modules/a.stav")).unwrap();
            }
            2 => fs::remove_file(root.join("modules/a.stav")).unwrap(),
            _ => {
                fs::rename(root.join("modules"), root.join("old-modules")).unwrap();
                symlink(root.join("old-modules"), root.join("modules")).unwrap();
            }
        });
        assert_eq!(code(changed), "source-changed");
    }
}

#[test]
fn byte_caps_cover_actual_file_and_batch_reads() {
    let dir = fixture();
    let root = dir.path();
    let user = || [input(root, Role::User)];
    write(root, "kage.config.stav", " ".repeat(FILE_BYTES));
    assert!(check_inputs(&user(), &[]).is_ok());
    write(root, "kage.config.stav", " ".repeat(FILE_BYTES + 1));
    assert_eq!(code(check_inputs(&user(), &[])), "byte-limit");
    write(root, "kage.config.stav", "name = \"a\"\n");
    let mut batch = vec![input(root, Role::User)];
    for index in 0..4 {
        let theme = ["zero", "one", "two", "three"][index];
        write(
            root,
            &format!("themes/{theme}.theme.stav"),
            " ".repeat(FILE_BYTES),
        );
        batch.push(input(root, Role::Theme(theme)));
    }
    assert_eq!(code(check_inputs(&batch, &[])), "total-byte-limit");
    assert!(check_inputs(&batch[1..], &[]).is_ok());

    let regular = Reader::new(root).unwrap();
    let result = regular.read_after_pin(Path::new("kage.config.stav"), FILE_BYTES, || {
        write(root, "kage.config.stav", " ".repeat(FILE_BYTES + 1));
    });
    assert_eq!(result.err().unwrap(), "source-changed");
}

#[test]
fn file_token_edge_chain_and_delimiter_limits_reject_before_compile() {
    let dir = fixture();
    let root = dir.path();
    let user = || [input(root, Role::User)];
    write(root, "kage.config.stav", "\n".repeat(syntax::TOKENS + 1));
    assert_eq!(code(check_inputs(&user(), &[])), "token-limit");
    write(
        root,
        "kage.config.stav",
        format!("name = {}\"value\"{}\n", "(".repeat(25), ")".repeat(25)),
    );
    assert_eq!(code(check_inputs(&user(), &[])), "nesting-limit");
    let mut imports = String::new();
    for n in 0..9 {
        writeln!(imports, "import \"./modules/a{n}.stav\" as a{n}").unwrap();
    }
    write(root, "kage.config.stav", imports);
    assert_eq!(code(check_inputs(&user(), &[])), "import-limit");
    write(
        root,
        "kage.config.stav",
        "import \"./modules/a0.stav\" as a\nname = a.name\n",
    );
    for n in 0..4 {
        write(
            root,
            &format!("modules/a{n}.stav"),
            format!("import \"./a{}.stav\" as a\nlet name = a.name\n", n + 1),
        );
    }
    write(root, "modules/a4.stav", "let name = \"a\"\n");
    assert_eq!(code(check_inputs(&user(), &[])), "import-depth");
    write(root, "modules/a2.stav", "let name = \"a\"\n");
    assert!(check_inputs(&user(), &[]).is_ok());
}

#[test]
fn formatted_diagnostics_do_not_leak_paths_values_or_flood_details() {
    let dir = fixture();
    let root = dir.path();
    let mut invalid = String::new();
    for n in 0..100 {
        writeln!(invalid, "PRIVATE_FIELD{n} = \"PRIVATE_VALUE\"").unwrap();
    }
    write(root, "kage.config.stav", invalid);
    let err = check_inputs(&[input(root, Role::User)], &[]).err().unwrap();
    let display = err.to_string();
    assert_eq!(err.code, "check");
    assert_eq!(err.locations.len(), 4);
    assert!(display.contains("E03"));
    assert!(display.len() <= 128);
    for rendered in [display, format!("{err:?}")] {
        assert!(!rendered.contains("PRIVATE_"));
        assert!(!rendered.contains(root.to_str().unwrap()));
    }
}

#[test]
fn project_does_not_inherit_extension_command_ids_from_user_settings() {
    let dir = fixture();
    let root = dir.path();
    let input = [Input {
        schema: SETTINGS,
        ..input(root, Role::Project)
    }];
    write(
        root,
        ".kage/kage.config.stav",
        "binding x { command = \"local.summarize\" }\n",
    );
    assert_eq!(
        code(check_inputs(&input, &["local.summarize"])),
        "command-not-approved"
    );

    write(
        root,
        ".kage/kage.config.stav",
        "binding x { command = \"help\" }\n",
    );
    let commands = CommandIds {
        user: &["local.summarize"],
        project: &["help"],
    };
    assert!(native_check_inputs(&input, commands).is_ok());
}

#[test]
fn a_bounded_read_limits_bytes_even_without_file_metadata() {
    let mut source = std::io::Cursor::new(vec![b'x'; 256]);
    assert_eq!(read_bounded(&mut source, 64).err().unwrap(), "byte-limit");
    assert_eq!(source.position(), 65);
    assert_eq!(read_bounded(&b"exact"[..], 5).unwrap(), b"exact");
}

#[test]
fn actual_graph_cannot_load_more_than_twenty_files() {
    let dir = fixture();
    let root = dir.path();
    let module_imports = |start: usize, end: usize, prefix: &str| {
        let mut text = String::new();
        for n in start..end {
            writeln!(text, "import \"./{prefix}m{n}.stav\" as m{n}").unwrap();
        }
        text
    };
    write(root, "kage.config.stav", module_imports(0, 4, "modules/"));
    for hub in 0..4 {
        let start = 4 + 4 * hub;
        write(
            root,
            &format!("modules/m{hub}.stav"),
            module_imports(start, start + 4, ""),
        );
    }
    for leaf in 4..20 {
        write(root, &format!("modules/m{leaf}.stav"), "let value = 2\n");
    }
    assert_eq!(
        code(check_inputs(&[input(root, Role::User)], &[])),
        "file-limit"
    );
    write(root, "modules/m3.stav", module_imports(16, 19, ""));
    assert!(check_inputs(&[input(root, Role::User)], &[]).is_ok());
}

#[test]
fn data_decode_budget_is_shared_and_refuses_without_a_partial_result() {
    const SCHEMA: &str = "struct Root { parts: List<Str>, unused_padding: Option<Str> }";
    let dir = fixture();
    let root = dir.path();
    let names = ["first", "second", "third", "fourth", "fifth"];
    // Root node/name, both field names, the list and the omitted field.
    let empty_charge = 5 + "parts".len() + "unused_padding".len() + 2;
    for (position, name) in names.iter().enumerate() {
        for limit in [8_191, 8_192, 8_193] {
            for earlier in &names[..position] {
                write(root, &format!("themes/{earlier}.theme.stav"), "parts = []");
            }
            let payload = limit - (position + 1) * empty_charge - 4;
            let parts: Vec<_> = (0..4)
                .map(|n| "r".repeat(payload / 4 + usize::from(n < payload % 4)))
                .collect();
            let source = format!("parts = {parts:?}");
            write(root, &format!("themes/{name}.theme.stav"), source);
            let inputs: Vec<_> = names[..=position]
                .iter()
                .map(|name| Input {
                    root,
                    role: Role::Theme(name),
                    schema: SCHEMA,
                })
                .collect();
            let result = check_inputs(&inputs, &[]);
            if limit <= 8_192 {
                let docs = result.unwrap();
                assert_eq!(docs.len(), position + 1);
                assert_eq!(
                    docs[position].value.get("parts"),
                    Some(&Value::List(parts.into_iter().map(Value::Str).collect()))
                );
            } else {
                let error = result.err().unwrap();
                assert_eq!(error.code, "decoded-limit");
                assert_eq!(error.input, position);
                write(root, &format!("themes/{name}.theme.stav"), "parts = []");
                assert_eq!(check_inputs(&inputs, &[]).unwrap().len(), position + 1);
            }
        }
    }
}

#[test]
fn descriptor_and_mixed_batches_keep_the_original_decode_budget() {
    let dir = fixture();
    let root = dir.path();
    write(root, "stav.pkg.stav", PACKAGE);
    let descriptor = || input(root, Role::Descriptor);
    for size in [1098, 1099, 1100] {
        write(
            root,
            "kage.plugin.stav",
            format!("name = {:?}", "d".repeat(size)),
        );
        let result = check_inputs(&[descriptor()], &[]);
        if size <= 1099 {
            assert_eq!(
                result.unwrap()[0].value.get("name"),
                Some(&Value::Str("d".repeat(size)))
            );
        } else {
            assert_eq!(code(result), "decoded-limit");
        }
    }
    write(root, "kage.plugin.stav", "");
    let user = || Input {
        root,
        role: Role::User,
        schema: DATA,
    };
    // The manifest charges 43 and the "fallback" descriptor 18, leaving 1091.
    for size in [1080, 1081, 1082] {
        write(
            root,
            "kage.config.stav",
            format!("name = {:?}", "u".repeat(size)),
        );
        assert!(check_inputs(&[user()], &[]).is_ok());
        for inputs in [[user(), descriptor()], [descriptor(), user()]] {
            let result = check_inputs(&inputs, &[]);
            if size <= 1081 {
                assert_eq!(result.unwrap().len(), 2);
            } else {
                let error = result.err().unwrap();
                assert_eq!((error.code, error.input), ("decoded-limit", 1));
            }
        }
    }
    write(root, "kage.config.stav", r#"name = "valid""#);
    assert_eq!(check_inputs(&[user(), descriptor()], &[]).unwrap().len(), 2);
}

#[test]
fn evaluator_limits_are_distinct_from_source_budgets() {
    let dir = fixture();
    let root = dir.path();
    let user = || [input(root, Role::User)];
    write(
        root,
        "kage.config.stav",
        format!("name = \"{}\"\n", "a".repeat(2049)),
    );
    let error = check_inputs(&user(), &[]).err().unwrap();
    assert_eq!(error.code, "eval");
    assert!(error.to_string().contains("E0612"));

    write(
        root,
        "kage.config.stav",
        "import \"./modules/a.stav\" as a\nname = \"#{a.value}\"\n",
    );
    write(
        root,
        "modules/a.stav",
        format!("let items = [1{}]\nlet value = 1\n", ", 1".repeat(512)),
    );
    let error = check_inputs(&user(), &[]).err().unwrap();
    assert!(error.to_string().contains("E0612"), "{error}");

    let mut allocation = format!("let base = \"{}\"\nlet value = 1\n", "x".repeat(2000));
    let list = "= [for n in range(0, 200) -> \"#{base}#{n}\"]";
    writeln!(allocation, "let first {list}").unwrap();
    write(root, "modules/a.stav", &allocation);
    check_inputs(&user(), &[]).unwrap();
    writeln!(allocation, "let second {list}\nlet third {list}").unwrap();
    write(root, "modules/a.stav", allocation);
    let error = check_inputs(&user(), &[]).err().unwrap();
    assert!(error.to_string().contains("E0612"), "{error}");

    let mut functions = String::from("fn f0() -> Int = 0\n");
    for n in 1..42 {
        writeln!(functions, "fn f{n}() -> Int = f{}()", n - 1).unwrap();
    }
    functions.push_str("let value = f41()\n");
    write(root, "modules/a.stav", functions);
    let error = check_inputs(&user(), &[]).err().unwrap();
    assert!(error.to_string().contains("E0617"), "{error}");

    let mut functions = String::from(
        "fn w0(n: Int) -> Int = n + 1\nfn add(a: Int,b: Int,c: Int,d: Int,e: Int,f: Int) -> Int = a+b+c+d+e+f\n",
    );
    for n in 1..8 {
        let p = n - 1;
        writeln!(
            functions,
            "fn w{n}(n: Int) -> Int = add(w{p}(n),w{p}(n),w{p}(n),w{p}(n),w{p}(n),w{p}(n))"
        )
        .unwrap();
    }
    functions.push_str("let value = w7(1)\n");
    write(root, "modules/a.stav", functions);
    let error = check_inputs(&user(), &[]).err().unwrap();
    assert!(error.to_string().contains("E0611"), "{error}");
}

fn styled_groups(count: usize) -> String {
    let groups: Vec<_> = (0..count)
        .map(|n| format!("g{n:03} = {{ bold = true }}"))
        .collect();
    format!("groups = {{ {} }}\n", groups.join(", "))
}

#[test]
fn the_decoded_budget_decides_how_many_groups_a_theme_can_style() {
    let dir = fixture();
    let root = dir.path();
    let theme = [Input {
        root,
        role: Role::Theme("dense"),
        schema: crate::typed_input::THEME_SCHEMA,
    }];
    write(root, "themes/dense.theme.stav", styled_groups(148));
    let checked = check_inputs(&theme, &[]).unwrap();
    let Some(Value::Map(groups)) = checked[0].value.get("groups") else {
        panic!("the theme should have groups");
    };
    assert_eq!(groups.len(), 148);
    assert!(
        groups
            .iter()
            .all(|(_, group)| group.get("bold") == Some(&Value::Bool(true)))
    );
    write(root, "themes/dense.theme.stav", styled_groups(149));
    assert_eq!(code(check_inputs(&theme, &[])), "decoded-limit");
}

#[test]
fn packages_keep_a_smaller_allocation_limit_than_settings_and_themes() {
    let dir = fixture();
    let root = dir.path();
    write(root, "stav.pkg.stav", PACKAGE);
    write(root, "kage.plugin.stav", styled_groups(148));
    let descriptor = Input {
        root,
        role: Role::Descriptor,
        schema: crate::typed_input::THEME_SCHEMA,
    };
    let error = check_inputs(&[descriptor], &[]).err().unwrap();
    assert_eq!(error.code, "eval");
    assert!(error.to_string().contains("E0612"), "{error}");

    let mut module = format!(
        "fn start(n: Int) -> Int = n\nlet base = \"{}\"\nlet value = 1\n",
        "x".repeat(1536)
    );
    for n in 0..100 {
        writeln!(module, "let v{n} = \"#{{base}}{n}\"").unwrap();
    }
    write(root, "modules/a.stav", module);
    write(
        root,
        "kage.config.stav",
        "import \"./modules/a.stav\" as a\nname = \"#{a.value}\"\n",
    );
    check_inputs(&[input(root, Role::User)], &[]).unwrap();

    write(root, "kage.plugin.stav", "name = \"package\"\n");
    write(
        root,
        "init.stav",
        "import \"./modules/a.stav\" as a\non_start = a.start\n",
    );
    let extension = |approved_revision| input(root, Role::Extension { approved_revision });
    let dormant = extension(None);
    let revision = Snapshot::capture(&dormant, 0, &mut Budget::default(), None)
        .unwrap()
        .revision();
    let error = check_inputs(&[extension(Some(revision))], &[])
        .err()
        .unwrap();
    assert_eq!(error.code, "eval");
    assert!(error.to_string().contains("E0612"), "{error}");
}

#[test]
fn root_and_extension_caps_are_distinct_and_checked_before_reads() {
    let dir = fixture();
    let root = dir.path();
    let missing = root.join("not-opened");
    let unopened_six: Vec<_> = (0..6).map(|_| input(&missing, Role::User)).collect();
    assert_eq!(code(check_inputs(&unopened_six, &[])), "root-limit");
    let dirs: Vec<_> = ["a", "b", "c", "d"]
        .iter()
        .map(|name| root.join(name))
        .collect();
    let mut accepted = Vec::new();
    write(root, "kage.config.stav", "name = \"user\"\n");
    accepted.push(input(root, Role::User));
    for package in &dirs {
        write(package, "stav.pkg.stav", PACKAGE);
        write(package, "kage.plugin.stav", "name = \"extension\"\n");
        write(
            package,
            "init.stav",
            "import \"./modules/a.stav\" as a\non_start = a.start\n",
        );
        write(package, "modules/a.stav", "fn start(n: Int) -> Int = n\n");
        let unapproved = input(
            package,
            Role::Extension {
                approved_revision: None,
            },
        );
        let snapshot = Snapshot::capture(&unapproved, 0, &mut Budget::default(), None).unwrap();
        accepted.push(input(
            package,
            Role::Extension {
                approved_revision: Some(snapshot.revision()),
            },
        ));
    }
    assert_eq!(check_inputs(&accepted, &[]).unwrap().len(), 5);
}

#[test]
fn fifth_extension_fails_before_even_opening_its_root() {
    let dir = fixture();
    let missing = dir.path().join("not-opened");
    let unopened_extensions: Vec<_> = (0..5)
        .map(|_| {
            input(
                &missing,
                Role::Extension {
                    approved_revision: Some([0; 32]),
                },
            )
        })
        .collect();
    assert_eq!(
        code(check_inputs(&unopened_extensions, &[])),
        "extension-limit"
    );
}

#[test]
fn decoded_imports_require_stav_suffix_and_no_trailing_slash_before_open() {
    let dir = fixture();
    let root = dir.path();
    write(root, "modules/nested/readme.txt", "\"unterminated\n");
    write(root, "modules/nested/real.stav", "let name = \"yes\"\n");
    for import in [
        "./modules/nested/readme.txt",
        "./modules/nested/absent",
        "./modules/nested/real.stav/",
        r"./modules/nested/real.stav\u{2f}",
    ] {
        write(
            root,
            "kage.config.stav",
            format!("import \"{import}\" as module\n"),
        );
        assert_eq!(
            code(check_inputs(&[input(root, Role::User)], &[])),
            "import-extension"
        );
    }

    write(
        root,
        "kage.config.stav",
        "import \"./modules/nested/real.stav\" as module\nname = module.name\n",
    );
    assert!(check_inputs(&[input(root, Role::User)], &[]).is_ok());
}

#[test]
fn entry_cannot_supply_root_when_trusted_schema_omits_it() {
    let dir = fixture();
    let root = dir.path();
    write(
        root,
        "kage.config.stav",
        "struct Root { name: Str = \"source-owned\" }\n",
    );
    write(root, "stav.pkg.stav", PACKAGE);
    write(root, "kage.plugin.stav", "name = \"descriptor\"\n");
    write(
        root,
        "init.stav",
        "import \"./modules/a.stav\" as a\nstruct Root { on_start: FnName<Fn(Int) -> Int> = a.start }\n",
    );
    write(root, "modules/a.stav", "fn start(n: Int) -> Int = n\n");

    let approved = |schema| {
        let mut package = Input {
            schema,
            ..input(
                root,
                Role::Extension {
                    approved_revision: None,
                },
            )
        };
        let source = Snapshot::capture(&package, 0, &mut Budget::default(), None).unwrap();
        package.role = Role::Extension {
            approved_revision: Some(source.revision()),
        };
        package
    };
    for schema in ["", "struct Another {}", "struct Root {}\nstruct Root {}"] {
        let user = Input {
            schema,
            ..input(root, Role::User)
        };
        let user = check_inputs(&[user], &[]).err().map(|error| error.code);
        let extension = check_inputs(&[approved(schema)], &[])
            .err()
            .map(|error| error.code);
        assert_eq!(
            (user, extension),
            (Some("schema-root"), Some("schema-root"))
        );
    }

    write(
        root,
        "kage.config.stav",
        "struct Root { arbitrary: Bool }\narbitrary = true\n",
    );
    assert_eq!(code(check_inputs(&[input(root, Role::User)], &[])), "check");
    write(root, "kage.config.stav", "name = \"native\"\n");
    assert!(check_inputs(&[input(root, Role::User)], &[]).is_ok());
    write(
        root,
        "init.stav",
        "import \"./modules/a.stav\" as a\non_start = a.start\n",
    );
    assert!(check_inputs(&[approved(EXTENSION)], &[]).is_ok());
}

#[test]
fn warning_flood_cannot_hide_the_rejecting_module_diagnostic() {
    let dir = fixture();
    let root = dir.path();
    write(
        root,
        "kage.config.stav",
        "import \"./modules/PRIVATE_MODULE.stav\" as m\nname = m.name\n",
    );
    let doc_comments = "## PRIVATE_WARNING\n\n".repeat(6);
    let broken = format!("{doc_comments}let name: Str = 47\n");
    write(root, "modules/PRIVATE_MODULE.stav", &broken);
    let err = check_inputs(&[input(root, Role::User)], &[]).err().unwrap();
    assert_eq!(err.locations[0], ("E0401", 2, broken.find("47").unwrap()));
    assert_eq!(err.locations.len(), 4);
    let output = err.to_string();
    assert!(output.len() <= 128);
    assert!(!output.contains("PRIVATE_"));
    assert!(!output.contains(root.to_str().unwrap()));
}

#[test]
fn rejected_command_id_points_to_its_redacted_module_source() {
    let dir = fixture();
    let root = dir.path();
    write(
        root,
        "kage.config.stav",
        "import \"./modules/PRIVATE_MODULE.stav\" as m\nbinding b { command = m.id }\n",
    );
    let source = "# comment before declaration\nlet id: CommandId = \"PRIVATE_ID\"\n";
    write(root, "modules/PRIVATE_MODULE.stav", source);
    let err = check_inputs(&[input(root, Role::User)], &[]).err().unwrap();
    assert_eq!(err.code, "command-not-approved");
    assert_eq!(
        err.locations[0],
        ("command-not-approved", 2, source.find('"').unwrap())
    );
    let output = err.to_string();
    assert!(!output.contains("PRIVATE_"));
    assert!(!output.contains(root.to_str().unwrap()));
    assert!(check_inputs(&[input(root, Role::User)], &["PRIVATE_ID"]).is_ok());
}
