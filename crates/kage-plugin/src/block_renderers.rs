//! `kage.register_block_renderer(kind, fn)`: plugin-owned rendering
//! for a custom conversation block.
//!
//! A plugin that pushes `Block::Custom { kind = "myplugin:card" }`
//! entries (via `kage.session.append_entry` or a tool that emits a
//! custom block) can fully own how that kind draws. The renderer
//! function receives `{ kind, text, width }` and returns the same
//! styled-line shape as [`crate::chrome`] (`kage.ui.set_header`): a
//! string, a span table, or an array of either. The host bridges the
//! result through the `BlockWidget` registry, so a plugin can
//! re-skin a block in pure Lua - the Emacs-style overhaul seam.
//!
//! This deliberately reuses [`ChromeLine`] / [`crate::chrome`]'s
//! parser so authors learn one return shape for every plugin-drawn
//! surface (header, footer, block).
//!
//! One renderer paints every block of its kind, so output is retained
//! per distinct payload. The host's render call never runs Lua: a
//! payload seen before returns its retained lines at once. A new
//! payload is computed on the Lua owner thread, waiting briefly only
//! when the owner is idle; while the owner is busy it yields no lines
//! and the redraw flag is raised once the owner frees up. A renderer is
//! a pure function of its payload, so retained lines are never
//! refreshed on a timer.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use kage_core::sync::lock;

use mlua::{Function, Lua, RegistryKey, Table, Value};

use crate::api::{LogLevel, SharedHostLog, json_to_lua};
use crate::capabilities::{self, Capability, Ceilings, CurrentPlugin, Grants, OwnerScope};
use crate::chrome::{ChromeLine, parse_lines};
use crate::error::PluginError;
use crate::host::{self, LuaHost, WeakHost};
use crate::retained::COLD_WAIT;
use crate::watchdog;

/// Payloads retained per generation. Two generations are kept, so a
/// renderer holds at most twice this many outputs.
const GENERATION: usize = 256;

/// Shared map of custom block kind -> its Lua renderer. The host
/// snapshots this after load and registers each into the TUI's
/// block-renderer registry.
pub type SharedBlockRenderers = Arc<Mutex<BTreeMap<String, Arc<LuaBlockRenderer>>>>;

/// Construct an empty block-renderer map.
#[must_use]
pub fn shared_block_renderers() -> SharedBlockRenderers {
    Arc::new(Mutex::new(BTreeMap::new()))
}

/// A custom-block renderer defined in Lua.
pub struct LuaBlockRenderer {
    kind: String,
    host: LuaHost,
    sink: SharedHostLog,
    handler_key: Arc<RegistryKey>,
    /// The plugin that registered the renderer.
    scope: OwnerScope,
    /// The grants in force, so a reload that revokes `context` stops
    /// the renderer at the next invocation.
    grants: Grants,
    cache: Arc<Mutex<BlockCache>>,
}

impl std::fmt::Debug for LuaBlockRenderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LuaBlockRenderer")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl LuaBlockRenderer {
    /// The custom block kind this renderer paints.
    #[must_use]
    pub fn kind(&self) -> &str {
        &self.kind
    }

    /// Whether the owner still holds the capability a renderer needs to
    /// receive conversation content.
    #[must_use]
    pub fn permitted(&self) -> bool {
        capabilities::granted(
            &self.grants,
            self.scope.owner.as_deref(),
            Capability::Context,
        )
    }

    /// Styled lines for a host-built `block` payload (a JSON object the
    /// host shapes per block variant: always `kind` + `width`, plus
    /// `text` / `name` / `output` / `folded` / ... as relevant).
    ///
    /// Returns retained lines for a payload rendered before, or `None`
    /// while the payload is not computed yet because the owner thread is
    /// busy. Empty lines mean the Lua renderer raised (logged to the
    /// sink) or returned a non-conforming value, so the host can make the
    /// failure visible.
    #[must_use]
    pub fn render(&self, payload: &serde_json::Value) -> Option<Vec<ChromeLine>> {
        if !self.permitted() {
            return None;
        }
        let key = payload.to_string();
        let mut cache = lock(&self.cache);
        if let Some(lines) = cache.get(&key) {
            return Some(lines);
        }
        if cache.pending.contains(&key) {
            return None;
        }
        if !self.host.is_idle() {
            self.host.note_missed_render();
            return None;
        }
        cache.pending.insert(key.clone());
        drop(cache);

        let target = Arc::clone(&self.cache);
        let redraw = self.host.redraw_flag();
        let blocks = self.host.blocks_flag();
        let kind = self.kind.clone();
        let sink = Arc::clone(&self.sink);
        let handler = Arc::clone(&self.handler_key);
        let scope = self.scope.clone();
        let payload = payload.clone();
        let job_key = key.clone();
        let queued = self.host.queue(move |lua| {
            let lines = render_block(lua, &kind, &sink, &handler, &scope, &payload);
            let mut cache = lock(&target);
            cache.pending.remove(&job_key);
            cache.insert(job_key, lines);
            blocks.store(true, Ordering::SeqCst);
            redraw.store(true, Ordering::SeqCst);
        });
        let Ok(done) = queued else {
            lock(&self.cache).pending.remove(&key);
            return None;
        };
        let _ = done.recv_timeout(COLD_WAIT);
        lock(&self.cache).get(&key)
    }
}

fn render_block(
    lua: &Lua,
    kind: &str,
    sink: &SharedHostLog,
    handler_key: &RegistryKey,
    scope: &OwnerScope,
    payload: &serde_json::Value,
) -> Vec<ChromeLine> {
    let fail = |e: &dyn std::fmt::Display| {
        let mut s = lock(sink);
        s.log(
            LogLevel::Error,
            &format!("plugin block renderer `{kind}`: {e}"),
        );
        Vec::new()
    };
    let func: Function = match lua.registry_value(handler_key) {
        Ok(f) => f,
        Err(e) => return fail(&e),
    };
    let block = match json_to_lua(lua, payload) {
        Ok(v) => v,
        Err(e) => return fail(&e),
    };
    match scope.run(|| watchdog::run(lua, watchdog::RENDER_BUDGET, || func.call::<Value>(block))) {
        Ok(value) => parse_lines(&value),
        Err(e) => fail(&e),
    }
}

/// Retained lines by serialized payload, bounded by dropping the older
/// of two generations when the current one fills up. The full payload
/// string is the key, so distinct payloads can never collide.
#[derive(Default)]
struct BlockCache {
    current: HashMap<String, Vec<ChromeLine>>,
    previous: HashMap<String, Vec<ChromeLine>>,
    pending: HashSet<String>,
}

impl BlockCache {
    fn get(&mut self, key: &str) -> Option<Vec<ChromeLine>> {
        if let Some(lines) = self.current.get(key) {
            return Some(lines.clone());
        }
        let lines = self.previous.remove(key)?;
        self.insert(key.to_owned(), lines.clone());
        Some(lines)
    }

    fn insert(&mut self, key: String, lines: Vec<ChromeLine>) {
        if self.current.len() >= GENERATION {
            self.previous = std::mem::take(&mut self.current);
        }
        self.current.insert(key, lines);
    }
}

/// Install `kage.register_block_renderer(kind, fn|nil)` on the
/// running Lua state. A function registers (or replaces) the
/// renderer for `kind`; `nil` removes it.
///
/// Every renderer receives conversation content, including builtin
/// overrides, so registering one requires the `context` capability.
/// The check runs at call time, so a revoked grant refuses the next
/// registration.
///
/// # Errors
///
/// Returns [`PluginError`] if the `kage` global is missing.
pub(crate) fn install_block_renderers(
    lua: &Lua,
    host: WeakHost,
    sink: SharedHostLog,
    current: CurrentPlugin,
    grants: Grants,
    ceilings: Ceilings,
    registered: &SharedBlockRenderers,
) -> Result<(), PluginError> {
    let registered = Arc::downgrade(registered);
    let kage: Table = lua.globals().get("kage")?;
    kage.set(
        "register_block_renderer",
        lua.create_function(move |lua, (kind, handler): (String, Value)| {
            if kind.is_empty() {
                return Err(mlua::Error::external(
                    "kage.register_block_renderer: `kind` is required",
                ));
            }
            let owner = capabilities::current_owner(&current);
            if !capabilities::granted(&grants, owner.as_deref(), Capability::Context) {
                return Err(mlua::Error::external(
                    "kage.register_block_renderer requires the context capability",
                ));
            }
            if let Some(plugin) = owner.as_deref()
                && !capabilities::declared(&ceilings, plugin, Capability::Context)
            {
                return Err(mlua::Error::external(format!(
                    "kage.register_block_renderer: {plugin} does not declare the context \
                     capability in its plugin.toml"
                )));
            }
            let registered = host::upgrade(&registered)?;
            let mut map = registered
                .lock()
                .map_err(|_| mlua::Error::external("plugin block renderers map poisoned"))?;
            match handler {
                Value::Nil => {
                    map.remove(&kind);
                    Ok(())
                }
                Value::Function(f) => {
                    let key = lua.create_registry_value(f)?;
                    map.insert(
                        kind.clone(),
                        Arc::new(LuaBlockRenderer {
                            kind,
                            host: host.upgrade()?,
                            sink: sink.clone(),
                            handler_key: Arc::new(key),
                            scope: OwnerScope::grab(&current),
                            grants: Arc::clone(&grants),
                            cache: Arc::default(),
                        }),
                    );
                    Ok(())
                }
                _ => Err(mlua::Error::external(
                    "kage.register_block_renderer: expected a function or nil",
                )),
            }
        })?,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::PluginRuntime;

    fn context_grants() -> BTreeMap<String, Vec<String>> {
        BTreeMap::from([("p".to_owned(), vec!["context".to_owned()])])
    }

    #[test]
    fn an_ungranted_plugin_cannot_register_a_renderer() {
        let rt = PluginRuntime::new().unwrap();
        let err = rt
            .eval_plugin(
                "p",
                r#"kage.register_block_renderer("k", function(b) return b.text end)"#,
            )
            .unwrap_err();
        assert!(err.to_string().contains("context capability"), "{err}");
        assert!(rt.registered_block_renderers().is_empty());
    }

    #[test]
    fn a_package_cannot_register_a_renderer_it_did_not_declare() {
        let rt = PluginRuntime::builder()
            .capabilities(context_grants())
            .build()
            .unwrap();
        rt.eval.set_ceiling("p", std::collections::HashSet::new());
        let err = rt
            .eval_plugin(
                "p",
                r#"kage.register_block_renderer("k", function(b) return b.text end)"#,
            )
            .unwrap_err();
        assert!(err.to_string().contains("does not declare"), "{err}");
        assert!(rt.registered_block_renderers().is_empty());
    }

    #[test]
    fn a_granted_plugin_registers_and_a_revocation_stops_rendering() {
        let rt = PluginRuntime::builder()
            .capabilities(context_grants())
            .build()
            .unwrap();
        rt.eval_plugin(
            "p",
            r#"kage.register_block_renderer("k", function(b) return b.text end)"#,
        )
        .unwrap();
        let map = rt.registered_block_renderers();
        assert_eq!(map.len(), 1);
        let renderer = &map[0];
        let payload = serde_json::json!({ "kind": "k", "text": "secret" });
        assert!(renderer.permitted());
        assert_eq!(
            renderer.render(&payload).unwrap()[0].spans[0].text,
            "secret"
        );

        rt.set_capabilities(BTreeMap::new()).unwrap();
        assert!(!renderer.permitted());
        assert_eq!(
            renderer.render(&payload),
            None,
            "a revoked renderer must not reach Lua or its cache"
        );
    }

    #[test]
    fn register_block_renderer_records_and_renders() {
        let rt = PluginRuntime::new().unwrap();
        rt.eval(
            r#"
            kage.register_block_renderer("demo:card", function(b)
                return "[" .. b.kind .. "] " .. b.text .. " @" .. b.width
            end)
            "#,
        )
        .unwrap();
        let map = rt.registered_block_renderers();
        assert_eq!(map.len(), 1);
        let r = &map[0];
        assert_eq!(r.kind(), "demo:card");
        let lines = r
            .render(&serde_json::json!({
                "kind": "demo:card", "text": "hello", "width": 42
            }))
            .unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].spans[0].text, "[demo:card] hello @42");
    }

    #[test]
    fn nil_unregisters_a_renderer() {
        let rt = PluginRuntime::new().unwrap();
        rt.eval(
            r#"
            kage.register_block_renderer("k", function() return "x" end)
            kage.register_block_renderer("k", nil)
            "#,
        )
        .unwrap();
        assert!(rt.registered_block_renderers().is_empty());
    }

    #[test]
    fn empty_kind_is_rejected() {
        let rt = PluginRuntime::new().unwrap();
        assert!(
            rt.eval(r#"kage.register_block_renderer("", function() end)"#)
                .is_err()
        );
    }

    #[test]
    fn plugin_can_reskin_the_usage_panel() {
        let rt = PluginRuntime::new().unwrap();
        rt.eval(
            r#"
            kage.register_block_renderer("kage:usage", function(b)
                return { { text = "used " .. b.width, fg = "green", bold = true } }
            end)
            "#,
        )
        .unwrap();
        let map = rt.registered_block_renderers();
        assert_eq!(map.len(), 1);
        let lines = map[0]
            .render(&serde_json::json!({ "kind": "kage:usage", "text": "Usage", "width": 60 }))
            .unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].spans[0].text, "used 60");
        assert_eq!(lines[0].spans[0].fg.as_deref(), Some("green"));
    }

    #[test]
    fn broken_renderer_yields_no_lines_not_a_panic() {
        let rt = PluginRuntime::new().unwrap();
        rt.eval(r#"kage.register_block_renderer("b", function() error("boom") end)"#)
            .unwrap();
        let map = rt.registered_block_renderers();
        assert!(
            map[0]
                .render(&serde_json::json!({ "kind": "b", "text": "t" }))
                .is_some_and(|lines| lines.is_empty())
        );
    }

    /// A renderer that reads `width` must degrade to no lines when
    /// the payload omits it, not panic the host.
    #[test]
    fn a_payload_without_width_renders_empty_not_a_panic() {
        let rt = PluginRuntime::new().unwrap();
        rt.eval(
            r#"
            kage.register_block_renderer("w", function(b)
                return { { text = "wide " .. b.width } }
            end)
            "#,
        )
        .unwrap();
        let map = rt.registered_block_renderers();
        assert!(
            map[0]
                .render(&serde_json::json!({ "kind": "w", "text": "t" }))
                .is_some_and(|lines| lines.is_empty()),
            "concatenating a missing width errors in Lua and yields no lines"
        );
    }

    #[test]
    fn distinct_payloads_render_distinct_lines_and_cache_hit_skips_rerun() {
        let rt = PluginRuntime::new().unwrap();
        rt.eval(
            r#"
            renders = 0
            kage.register_block_renderer("k", function(b)
                renders = renders + 1
                return "line:" .. b.text
            end)
            "#,
        )
        .unwrap();
        let map = rt.registered_block_renderers();
        let a = serde_json::json!({ "kind": "k", "text": "a" });
        let b = serde_json::json!({ "kind": "k", "text": "b" });
        let la = map[0].render(&a).unwrap();
        let lb = map[0].render(&b).unwrap();
        assert_eq!(la[0].spans[0].text, "line:a");
        assert_eq!(lb[0].spans[0].text, "line:b");
        let again = map[0].render(&a).unwrap();
        assert_eq!(again[0].spans[0].text, "line:a");
        let renders = rt.eval("return renders").unwrap();
        assert_eq!(
            renders.as_integer(),
            Some(2),
            "re-render must hit the cache"
        );
    }
}
