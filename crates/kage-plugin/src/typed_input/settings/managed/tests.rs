use std::fs;
use std::path::Path;

use kage_core::config::composition::Environment;
use serde_json::json;

use super::*;

fn roots(dir: &Path) -> Roots<'_> {
    Roots {
        user: dir.join("kage.config.stav").exists().then_some(dir),
        managed: dir.join("kage.managed.stav").exists().then_some(dir),
        project: dir.join(".kage/kage.config.stav").exists().then_some(dir),
    }
}

fn patch(dir: &Path) -> Patch {
    roots(dir).managed_patch(CommandIds::default()).unwrap()
}

fn load(dir: &Path) -> super::super::Settings {
    roots(dir)
        .resolve(
            &Environment::default(),
            CommandIds::default(),
            &["native"],
            &["native"],
        )
        .unwrap()
}

fn set<'a>(path: &'a [&'a str], value: &'a Data) -> Edit<'a> {
    Edit {
        path,
        change: Change::Set(value),
    }
}

fn round_trip(dir: &Path, edits: &[Edit<'_>]) -> String {
    let base = patch(dir);
    let bytes = base.encode(base.revision(), edits).unwrap();
    fs::write(dir.join("kage.managed.stav"), &bytes).unwrap();
    let updated = patch(dir);
    assert_eq!(updated.encode(updated.revision(), &[]).unwrap(), bytes);
    bytes
}

#[test]
fn literals_and_map_keys_survive_checking_and_native_extraction() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let key = "dotted.\\\"#{field}\n\u{3b4}";
    let text = "a \\\"quote\\\" #{} #{not.code}\nnext\r\n\t\0\u{1b}\u{1f4ab}";
    let user = r#"mcp = { servers = { "s.one" = { command = "fixture" } } }
providers = { custom = { demo = { base_url = "https://example.invalid" } } }"#;
    fs::write(dir.join("kage.config.stav"), user).unwrap();
    let models = json!([{"id":"m.1", "cost":{"input": 0.125, "output": 1.0}}]);
    let encoded = round_trip(
        dir,
        &[
            set(&["ui", "mouse"], &json!(false)),
            set(&["ui", "input_min_lines"], &json!(2)),
            set(&["mcp", "servers", "s.one", "args"], &json!([text, ""])),
            set(&["mcp", "servers", "s.one", "env", key], &json!(text)),
            set(&["providers", "custom", "demo", "models"], &models),
            set(
                &["providers", "overrides", "native", "image_generation"],
                &json!(true),
            ),
            set(
                &["tools", "other", "svc.one__tool", "enabled"],
                &json!(false),
            ),
        ],
    );
    assert!(encoded.contains("\\#{not.code}"));
    assert!(!encoded.contains("fixture"));
    let checked = load(dir).resolved;
    let server = &checked.config.mcp.servers["s.one"];
    assert_eq!(server.args, [text, ""]);
    assert_eq!(server.env[key], text);
    assert_eq!(
        checked.origin(&["mcp", "servers", "s.one", "env", key]),
        Origin::Managed
    );
    assert_eq!(
        checked.origin(&["mcp", "servers", "s.one", "command"]),
        Origin::User
    );
    assert_eq!(checked.config.ui.input_min_lines, 2);
    assert!(!checked.config.ui.mouse);
    let model = &checked.config.providers.custom["demo"].models[0];
    assert_eq!(model.id, "m.1");
    assert_eq!(model.cost.unwrap().input.to_bits(), 0.125f64.to_bits());
    assert!(checked.config.providers.overrides["native"].image_generation);
    assert!(checked.config.tools.disabled().contains("svc.one__tool"));
    assert_eq!(
        fs::read_to_string(dir.join("kage.config.stav")).unwrap(),
        user
    );
}

#[test]
fn edits_are_sparse_even_when_shadowed_and_order_does_not_affect_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::write(dir.join("kage.config.stav"), "ui = { editor = \"vim\" }").unwrap();
    fs::create_dir(dir.join(".kage")).unwrap();
    fs::write(
        dir.join(".kage/kage.config.stav"),
        "ui = { theme = \"project\" }",
    )
    .unwrap();

    let base = patch(dir);
    let first = base
        .encode(
            base.revision(),
            &[
                set(&["ui", "theme"], &json!("night")),
                set(&["ui", "mouse"], &json!(true)),
            ],
        )
        .unwrap();
    assert!(!dir.join("kage.managed.stav").exists());
    let other = round_trip(
        dir,
        &[
            set(&["ui", "mouse"], &json!(true)),
            set(&["ui", "theme"], &json!("night")),
        ],
    );
    assert_eq!(first, other);
    assert_eq!(
        first,
        "ui { theme = \"night\", mouse = true }\nschema = 1\n"
    );
    assert_eq!(load(dir).resolved.config.ui.theme, "project");
    let mut env = Fields::new();
    env.insert("ui".into(), json!({"theme":"environment"}));
    let checked = roots(dir)
        .resolve(
            &Environment::from_fields(env),
            CommandIds::default(),
            &[],
            &[],
        )
        .unwrap();
    assert_eq!(checked.resolved.config.ui.theme, "environment");
    assert_eq!(checked.resolved.origin(&["ui", "mouse"]), Origin::Managed);
    assert_eq!(checked.resolved.origin(&["ui", "editor"]), Origin::User);
    assert_eq!(round_trip(dir, &[]), other);
}

#[test]
fn masks_hide_an_entry_and_reset_reveals_the_authored_value() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::write(
        dir.join("kage.config.stav"),
        r#"mcp = { servers = {
        "s.one" = { command = "first", env = { x = "old", y = "unchanged" } },
        "s" = { command = "other" }
    } }"#,
    )
    .unwrap();
    let name = &["mcp", "servers", "s.one"];
    let field = &["mcp", "servers", "s.one", "env", "x"];
    round_trip(dir, &[set(field, &json!(""))]);
    let checked = load(dir).resolved;
    let env = &checked.config.mcp.servers["s.one"].env;
    assert_eq!(env["x"], "");
    assert_eq!(env["y"], "unchanged");
    let masked = round_trip(
        dir,
        &[Edit {
            path: field,
            change: Change::Mask,
        }],
    );
    assert_eq!(
        masked,
        "schema = 1\nmasked = [[\"mcp\", \"servers\", \"s.one\", \"env\", \"x\"]]\n"
    );
    assert!(
        !load(dir).resolved.config.mcp.servers["s.one"]
            .env
            .contains_key("x")
    );
    assert!(patch(dir).reference(field).is_err());
    round_trip(
        dir,
        &[Edit {
            path: name,
            change: Change::Mask,
        }],
    );
    let settings = load(dir).resolved;
    assert!(!settings.config.mcp.servers.contains_key("s.one"));
    assert!(settings.config.mcp.servers.contains_key("s"));
    let base = patch(dir);
    assert!(
        base.encode(base.revision(), &[set(field, &json!("changed"))])
            .is_err()
    );
    assert_eq!(
        round_trip(
            dir,
            &[Edit {
                path: name,
                change: Change::Reset
            }]
        ),
        "schema = 1\n"
    );
    let after = load(dir).resolved;
    assert_eq!(after.config.mcp.servers["s.one"].env["x"], "old");
    assert_eq!(after.origin(field), Origin::User);
}

#[test]
fn keep_binds_the_exact_user_field_without_copying_or_moving_it() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let user = r#"acp = { agents = { "a.env.b" = { command = "fixture", env = { c = "private-fixture" } },
                                  a = { command = "example", env = { "b.env.c" = "second" } } } }"#;
    fs::write(dir.join("kage.config.stav"), user).unwrap();
    let path = &["acp", "agents", "a.env.b", "env", "c"];
    let other = &["acp", "agents", "a", "env", "b.env.c"];
    assert_eq!(path.join("."), other.join("."));
    let base = patch(dir);
    let token = base.reference(path).unwrap();
    assert!(
        base.reference(&["acp", "agents", "a", "env", "missing"])
            .is_err()
    );
    assert!(base.reference(&["acp", "agents", "a", "command"]).is_err());
    for target in [&other[..], &["acp", "agents", "a", "env", "missing"]] {
        let moved = Edit {
            path: target,
            change: Change::Keep(&token),
        };
        let error = base.encode(base.revision(), &[moved]).unwrap_err();
        assert!(!format!("{error:?} {error}").contains("private-fixture"));
    }
    let bytes = round_trip(
        dir,
        &[
            set(&["acp", "agents", "a.env.b", "args"], &json!([])),
            Edit {
                path,
                change: Change::Keep(&token),
            },
        ],
    );
    assert!(!bytes.contains("private-fixture"));
    assert_eq!(
        load(dir).resolved.config.acp.agents["a.env.b"].env["c"],
        "private-fixture"
    );
    let stored = round_trip(dir, &[set(path, &json!("managed-fixture"))]);
    let latest = patch(dir);
    let refreshed = latest.reference(path).unwrap();
    let keep = Edit {
        path,
        change: Change::Keep(&refreshed),
    };
    assert_eq!(latest.encode(latest.revision(), &[keep]).unwrap(), stored);
    let stale = Edit {
        path,
        change: Change::Keep(&token),
    };
    assert!(latest.encode(latest.revision(), &[stale]).is_err());
    assert!(matches!(
        latest.encode(base.revision(), &[]),
        Err(Error::Stale)
    ));
}

#[test]
fn identical_values_after_an_import_edit_still_invalidate_an_old_request() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::create_dir(dir.join("modules")).unwrap();
    let module = dir.join("modules/theme.stav");
    fs::write(&module, "let title = \"night\"").unwrap();
    fs::write(
        dir.join("kage.config.stav"),
        "import \"./modules/theme.stav\" as t\nui = { theme = t.title }",
    )
    .unwrap();
    let original = patch(dir).revision();
    fs::write(&module, "let title = \"night\"\n").unwrap();
    let later = patch(dir);
    assert!(matches!(
        later.encode(original, &[set(&["ui", "theme"], &json!("day"))]),
        Err(Error::Stale)
    ));
    assert!(!dir.join("kage.managed.stav").exists());
}

#[test]
fn invalid_shapes_manual_operations_and_conflicts_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::write(
        dir.join("kage.config.stav"),
        r#"plugins = { enabled = ["one"], disabled = ["two"] }
ui = { mouse = true }"#,
    )
    .unwrap();
    let base = patch(dir);
    let rev = base.revision();
    for (path, value) in [
        (&["ui", "mouse"][..], json!("true")),
        (&["ui", "theme"], Data::Null),
        (&["ui", "theme"], json!("<redacted>")),
        (&["ui", "theme"], json!("#".repeat(syntax::FILE_BYTES))),
        (&["ui", "missing"], json!("x")),
        (&["ui.theme"], json!("x")),
        (&["ui", ""], json!("x")),
        (&["plugins", "capabilities", "x"], json!(["y"])),
        (&["plugins", "enabled"], json!([])),
        (&["plugins", "disabled"], json!([])),
        (&["plugins", "disabled", "0"], json!("item")),
        (&["masked", "0"], json!(["ui", "mouse"])),
        (
            &["providers", "overrides", "custom", "base_url"],
            json!("x"),
        ),
        (&["tools", "other", "read", "enabled"], json!(true)),
        (&["acp", "agents", "demo"], json!({"command":"nested"})),
    ] {
        assert!(base.encode(rev, &[set(path, &value)]).is_err(), "{path:?}");
    }
    for path in [
        ["plugins", "enabled"],
        ["plugins", "disabled"],
        ["ui", "missing"],
    ] {
        assert!(
            base.encode(
                rev,
                &[Edit {
                    path: &path,
                    change: Change::Mask
                }]
            )
            .is_err()
        );
    }
    let mouse = &["ui", "mouse"];
    let value = json!(false);
    assert!(
        base.encode(rev, &[set(mouse, &value), set(mouse, &value)])
            .is_err()
    );
    assert_eq!(base.encode(rev, &[]).unwrap(), "schema = 1\n");
    for text in [
        "schema = 1\nmasked = [[\"ui\", \"mouse\"], [\"ui\", \"mouse\"]]\n",
        "schema = 1\nmasked = [[\"plugins\", \"enabled\"]]\n",
        "ui { mouse = false }\nschema = 1\nmasked = [[\"ui\", \"mouse\"]]\n",
        "schema = 1\nmasked = [[\"ui\", \"unknown\"]]\n",
        "ui { theme = \"<redacted>\" }\nschema = 1\n",
        "ui { mouse = true } # manual\nschema = 1\n",
        "ui { mouse = (true) }\nschema = 1\n",
        "ui { theme = \"#{1}\" }\nschema = 1\n",
        "ui { mouse = true, mouse = false }\nschema = 1\n",
    ] {
        fs::write(dir.join("kage.managed.stav"), text).unwrap();
        let roles = roots(dir);
        assert!(
            roles.managed_patch(CommandIds::default()).is_err(),
            "{text}"
        );
        assert!(
            roles
                .resolve(&Environment::default(), CommandIds::default(), &[], &[])
                .is_err(),
            "{text}"
        );
    }
}

#[test]
fn resetting_a_whole_entry_cannot_also_edit_a_child_in_either_order() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let command = &["acp", "agents", "demo", "command"];
    let before = round_trip(dir, &[set(command, &json!("old"))]);
    let base = patch(dir);
    let reset = || Edit {
        path: &["acp", "agents", "demo"],
        change: Change::Reset,
    };
    let value = json!("updated");
    assert_eq!(
        base.encode(base.revision(), &[reset()]).unwrap(),
        "schema = 1\n"
    );
    assert_ne!(
        base.encode(base.revision(), &[set(command, &value)])
            .unwrap(),
        before
    );
    for batch in [
        [set(command, &value), reset()],
        [reset(), set(command, &value)],
    ] {
        assert!(base.encode(base.revision(), &batch).is_err());
    }
    assert_eq!(base.encode(base.revision(), &[]).unwrap(), before);
}

#[test]
fn canonical_plugin_edits_are_refused_on_both_read_routes() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::write(
        dir.join("kage.config.stav"),
        r#"plugins = { disabled = ["authored"] }"#,
    )
    .unwrap();
    assert_eq!(load(dir).resolved.config.plugins.disabled, ["authored"]);
    for text in [
        "plugins { disabled = [\"one\"] }\nschema = 1\n",
        "plugins { enabled = [\"one\"] }\nschema = 1\n",
    ] {
        fs::write(dir.join("kage.managed.stav"), text).unwrap();
        let selected = roots(dir);
        let resolve_rejected = selected
            .resolve(&Environment::default(), CommandIds::default(), &[], &[])
            .is_err();
        let patch_rejected = selected.managed_patch(CommandIds::default()).is_err();
        assert_eq!((resolve_rejected, patch_rejected), (true, true), "{text}");
    }
}

#[test]
fn media_voice_is_supported_only_for_the_native_speech_tool() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    for tool in ["generate_image", "edit_image", "generate_music"] {
        let base = patch(dir);
        let encoded = base.encode(
            base.revision(),
            &[set(&["tools", tool, "voice"], &json!("fixture"))],
        );
        let document = format!("tools {{ {tool} {{ voice = \"fixture\" }} }}\nschema = 1\n");
        fs::write(dir.join("kage.managed.stav"), document).unwrap();
        let selected = roots(dir);
        let resolve_rejected = selected
            .resolve(&Environment::default(), CommandIds::default(), &[], &[])
            .is_err();
        let patch_rejected = selected.managed_patch(CommandIds::default()).is_err();
        assert_eq!(
            (encoded.is_err(), resolve_rejected, patch_rejected),
            (true, true, true),
            "{tool}"
        );
        fs::remove_file(dir.join("kage.managed.stav")).unwrap();
    }
    assert_eq!(
        round_trip(
            dir,
            &[set(
                &["tools", "generate_speech", "voice"],
                &json!("fixture")
            )]
        ),
        "tools { generate_speech { voice = \"fixture\" } }\nschema = 1\n"
    );
    assert_eq!(
        load(dir)
            .resolved
            .config
            .tools
            .generate_speech
            .voice
            .as_deref(),
        Some("fixture")
    );
}

#[test]
fn set_edits_count_repeated_path_segments_toward_the_input_limit() {
    let temp = tempfile::tempdir().unwrap();
    let base = patch(temp.path());
    let server = "s".repeat(1700);
    let keys: Vec<_> = (0..40).map(|n| format!("k{n}")).collect();
    let paths: Vec<_> = keys
        .iter()
        .map(|key| ["mcp", "servers", &server, "env", key])
        .collect();
    let value = json!("v");
    let edits: Vec<_> = paths.iter().map(|path| set(path, &value)).collect();
    assert!(base.encode(base.revision(), &edits[..36]).is_ok());
    assert!(matches!(
        base.encode(base.revision(), &edits),
        Err(Error::Managed)
    ));
}

#[test]
fn keep_edits_count_repeated_path_segments_toward_the_input_limit() {
    let temp = tempfile::tempdir().unwrap();
    let server = "s".repeat(1700);
    let keys: Vec<_> = (0..40).map(|n| format!("k{n}")).collect();
    let env: Vec<_> = keys.iter().map(|key| format!("{key} = \"v\"")).collect();
    let user = format!(
        r#"mcp = {{ servers = {{ "{server}" = {{ command = "cmd", env = {{ {} }} }} }} }}"#,
        env.join(", ")
    );
    fs::write(temp.path().join("kage.config.stav"), user).unwrap();
    let base = patch(temp.path());
    let paths: Vec<_> = keys
        .iter()
        .map(|key| ["mcp", "servers", &server, "env", key])
        .collect();
    let refs: Vec<_> = paths
        .iter()
        .map(|path| base.reference(path).unwrap())
        .collect();
    let edits: Vec<_> = paths
        .iter()
        .zip(&refs)
        .map(|(path, reference)| Edit {
            path,
            change: Change::Keep(reference),
        })
        .collect();
    assert!(base.encode(base.revision(), &edits[..36]).is_ok());
    assert!(matches!(
        base.encode(base.revision(), &edits),
        Err(Error::Managed)
    ));
}
