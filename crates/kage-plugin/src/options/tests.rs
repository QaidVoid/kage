use std::sync::{Arc, Mutex};

use kage_core::config::{Config, EditorMode};
use kage_core::options::{OptionSource, OptionStore, OptionValue};
use kage_core::sync::lock;

use crate::highlight::FakeThemes;
use crate::{PluginRuntime, SharedOptions, TypedOptions};

fn runtime(store: &SharedOptions) -> PluginRuntime {
    PluginRuntime::builder()
        .options(Arc::clone(store))
        .themes(Arc::new(FakeThemes))
        .build()
        .unwrap()
}

fn eval_str(rt: &PluginRuntime, source: &str) -> String {
    rt.eval(source)
        .unwrap()
        .as_string()
        .map(mlua::LuaString::to_string_lossy)
        .unwrap_or_default()
}

#[test]
fn unknown_theme_raises_with_the_valid_names() {
    let store = SharedOptions::default();
    let rt = runtime(&store);
    let err = rt.eval("kage.opt.theme = 'nope'").unwrap_err().to_string();
    assert!(err.contains("\"default\", \"tokyo-night\""), "{err}");
    rt.eval("kage.opt.theme = 'tokyo-night'").unwrap();
    assert_eq!(
        lock(&store).get("theme"),
        Some(&OptionValue::Str("tokyo-night".into()))
    );
}

#[test]
fn unknown_names_and_bad_values_raise() {
    let store = SharedOptions::default();
    let rt = runtime(&store);
    let err = rt.eval("return kage.opt.nope").unwrap_err().to_string();
    assert!(
        err.contains("theme, theme_dark, theme_light, mouse"),
        "{err}"
    );
    let err = rt
        .eval("kage.opt.editor = 'emacs'")
        .unwrap_err()
        .to_string();
    assert!(err.contains("\"vim\", \"modeless\""), "{err}");
    let err = rt.eval("kage.opt.mouse = {}").unwrap_err().to_string();
    assert!(err.contains("a boolean"), "{err}");
    assert!(lock(&store).take_changes().is_empty());
}

#[test]
fn option_set_fires_with_payload_and_pattern_filters() {
    let store = SharedOptions::default();
    let rt = runtime(&store);
    let seen = eval_str(
        &rt,
        r#"
        local seen = {}
        kage.api.autocmd_create("option_set", {
          pattern = "editor",
          callback = function(ev)
            local d = ev.data
            seen[#seen + 1] = table.concat({ ev.match, d.name, d.old, d.new, d.source }, " ")
          end,
        })
        kage.opt.mouse = false
        kage.api.option_set("editor", "vim")
        return table.concat(seen, ";")
        "#,
    );
    assert_eq!(seen, "editor editor modeless vim lua");
    let names: Vec<&str> = lock(&store).take_changes().iter().map(|c| c.name).collect();
    assert_eq!(names, ["mouse", "editor"]);
}

#[test]
fn toml_values_appear_with_source_toml() {
    let mut cfg = Config::default();
    cfg.ui.editor = EditorMode::Vim;
    let (store, errors) = OptionStore::from_config(&cfg);
    assert!(errors.is_empty());
    let store = Arc::new(Mutex::new(store));
    let rt = runtime(&store);
    let got = eval_str(
        &rt,
        r#"
        local v, src = kage.api.option_get("editor")
        local m, msrc = kage.api.option_get("mouse")
        return table.concat({ kage.opt.editor, v, src, tostring(m), msrc }, " ")
        "#,
    );
    assert_eq!(got, "vim vim toml true default");
}

#[test]
fn plugins_and_user_config_share_the_store() {
    let store = SharedOptions::default();
    let rt = runtime(&store);
    rt.eval_plugin("p", "kage.opt.input_max_lines = 12")
        .unwrap();
    let read = rt
        .eval_plugin("q", "return kage.opt.input_max_lines")
        .unwrap();
    assert_eq!(read.as_integer(), Some(12));
    assert_eq!(
        lock(&store).source("input_max_lines"),
        Some(OptionSource::Lua)
    );
}

#[test]
fn host_set_validates_at_once_and_fires_on_the_owner_thread() {
    let store = SharedOptions::default();
    let rt = runtime(&store);
    rt.eval(
        r#"
        seen = {}
        kage.api.autocmd_create("option_set", {
          callback = function(ev) seen[#seen + 1] = ev.data.source end,
        })
        "#,
    )
    .unwrap();
    assert!(
        rt.set_option("theme", OptionValue::Str("nope".into()))
            .is_err()
    );
    assert!(rt.set_option("mouse", OptionValue::Int(1)).is_err());
    rt.set_option("mouse", OptionValue::Bool(false)).unwrap();
    assert_eq!(eval_str(&rt, "return table.concat(seen, ' ')"), "runtime");
    let changes = lock(&store).take_changes();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].new, OptionValue::Bool(false));
    assert_eq!(changes[0].source, OptionSource::Runtime);
}

#[test]
fn an_option_set_handler_that_loops_is_capped() {
    let store = SharedOptions::default();
    let rt = runtime(&store);
    rt.eval(
        r#"
        kage.api.autocmd_create("option_set", {
          callback = function(ev) kage.opt.mouse = not ev.data.new end,
        })
        kage.opt.mouse = false
        "#,
    )
    .unwrap();
    let sets = lock(&store).take_changes().len();
    assert!((2..=17).contains(&sets), "{sets} sets");
}

fn typed(store: &SharedOptions) -> TypedOptions {
    TypedOptions::new(Arc::clone(store), Some(Arc::new(FakeThemes)))
}

#[test]
fn a_typed_set_validates_and_records_the_typed_source() {
    let store = SharedOptions::default();
    let typed = typed(&store);
    let change = typed.set("input_max_lines", OptionValue::Int(12)).unwrap();
    assert_eq!(change.new, OptionValue::Int(12));
    assert_eq!(change.source, OptionSource::Typed);
    let (value, source) = typed.get("input_max_lines").unwrap();
    assert_eq!(value, OptionValue::Int(12));
    assert_eq!(source, OptionSource::Typed);
    assert_eq!(lock(&store).take_changes().len(), 1);
}

#[test]
fn typed_refusals_name_what_is_valid() {
    let store = SharedOptions::default();
    let typed = typed(&store);
    let error = typed.get("nope").unwrap_err().to_string();
    assert!(
        error.contains("theme, theme_dark, theme_light, mouse"),
        "{error}"
    );
    let error = typed
        .set("editor", OptionValue::Str("emacs".into()))
        .unwrap_err()
        .to_string();
    assert!(error.contains("\"vim\", \"modeless\""), "{error}");
    let error = typed
        .set("theme", OptionValue::Str("nope".into()))
        .unwrap_err()
        .to_string();
    assert!(error.contains("\"default\", \"tokyo-night\""), "{error}");
    assert!(lock(&store).take_changes().is_empty());
}

#[test]
fn a_typed_read_sees_the_host_resolution() {
    let mut cfg = Config::default();
    cfg.ui.editor = EditorMode::Vim;
    let (store, errors) = OptionStore::from_config(&cfg);
    assert!(errors.is_empty());
    let store = Arc::new(Mutex::new(store));
    let typed = typed(&store);
    let (value, source) = typed.get("editor").unwrap();
    assert_eq!(value, OptionValue::Str("vim".into()));
    assert_eq!(source, OptionSource::Toml);
    let (value, source) = typed.get("mouse").unwrap();
    assert_eq!(value, OptionValue::Bool(true));
    assert_eq!(source, OptionSource::Default);
}
