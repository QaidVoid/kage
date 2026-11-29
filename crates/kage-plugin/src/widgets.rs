//! `kage.register_widget` and the [`LuaWidget`] adapter that renders
//! plugin-defined status-bar widgets.
//!
//! Plugins call
//! ```lua
//! kage.register_widget({
//!     key = "git_branch",
//!     render = function(width) return "main *" end,
//! })
//! ```
//! and the host pulls a list of [`LuaWidget`]s via
//! [`crate::PluginRuntime::registered_widgets`].
//!
//! `render(width)` returns a string that the TUI paints onto the
//! status bar. The width hint lets a widget abbreviate (`main *`
//! when room is tight, `branch: main (dirty)` when there's space).
//! A nil render is empty text. Any other non-string value renders as
//! its debug representation, and a string that is not valid UTF-8
//! renders as empty.
//!
//! The host's render call never runs Lua: it returns the last output
//! computed on the Lua owner thread and queues a recompute when the
//! width changed or the output is older than half a second.

use std::sync::{Arc, Mutex};

use kage_core::sync::lock;

use mlua::{Function, Lua, RegistryKey, Table};

use crate::api::{LogLevel, SharedHostLog};
use crate::capabilities::{CurrentPlugin, OwnerScope};
use crate::error::PluginError;
use crate::host::{self, LuaHost, WeakHost};
use crate::retained::Retained;
use crate::watchdog;

/// Shared collection of widgets registered by plugins.
pub type RegisteredWidgets = Arc<Mutex<Vec<Arc<LuaWidget>>>>;

/// Construct an empty widget collection.
#[must_use]
pub fn registered_widgets() -> RegisteredWidgets {
    Arc::new(Mutex::new(Vec::new()))
}

/// A status-bar widget defined in Lua.
pub struct LuaWidget {
    key: String,
    host: LuaHost,
    sink: SharedHostLog,
    handler_key: Arc<RegistryKey>,
    /// The plugin that registered the widget.
    scope: OwnerScope,
    output: Retained<String>,
}

impl std::fmt::Debug for LuaWidget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LuaWidget")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl LuaWidget {
    /// Identifier the host uses to deduplicate widgets and to surface
    /// the source of any render error.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The widget's painted text for a status bar of `width` columns.
    /// Returns the retained text at once and queues a recompute when it
    /// is stale; a Lua error is logged and keeps the previous text.
    /// Before the first result lands the text is empty.
    #[must_use]
    pub fn render(&self, width: u16) -> String {
        let key = self.key.clone();
        let sink = Arc::clone(&self.sink);
        let handler = Arc::clone(&self.handler_key);
        let scope = self.scope.clone();
        self.output.get(&self.host, width, move |lua, width| {
            render_widget(lua, &key, &sink, &handler, &scope, width)
        })
    }
}

fn render_widget(
    lua: &Lua,
    key: &str,
    sink: &SharedHostLog,
    handler_key: &RegistryKey,
    scope: &OwnerScope,
    width: u16,
) -> Option<String> {
    let fail = |e: &dyn std::fmt::Display| {
        let mut s = lock(sink);
        s.log(LogLevel::Error, &format!("plugin widget '{key}': {e}"));
        None
    };
    let func: Function = match lua.registry_value(handler_key) {
        Ok(f) => f,
        Err(e) => return fail(&e),
    };
    match scope.run(|| {
        watchdog::run(lua, watchdog::RENDER_BUDGET, || {
            func.call::<mlua::Value>(width)
        })
    }) {
        Ok(mlua::Value::String(s)) => Some(s.to_str().map(|s| s.to_owned()).unwrap_or_default()),
        Ok(mlua::Value::Nil) => Some(String::new()),
        Ok(other) => Some(format!("{other:?}")),
        Err(e) => fail(&e),
    }
}

/// Install `kage.register_widget` on the running Lua state. Each call
/// pushes a [`LuaWidget`] into `registered`; later registrations with
/// the same `key` replace earlier ones in place so a plugin can
/// hot-reload its widget definition.
pub(crate) fn install_register_widget(
    lua: &Lua,
    host: WeakHost,
    sink: SharedHostLog,
    current: CurrentPlugin,
    registered: &RegisteredWidgets,
) -> Result<(), PluginError> {
    let registered = Arc::downgrade(registered);
    let kage: Table = lua.globals().get("kage")?;
    kage.set(
        "register_widget",
        lua.create_function(move |lua, spec: Table| {
            let key: String = spec.get("key")?;
            let render: Function = spec.get("render")?;
            let handler_key = lua.create_registry_value(render)?;
            let widget = Arc::new(LuaWidget {
                key: key.clone(),
                host: host.upgrade()?,
                sink: sink.clone(),
                handler_key: Arc::new(handler_key),
                scope: OwnerScope::grab(&current),
                output: Retained::new(),
            });
            let registered = host::upgrade(&registered)?;
            let mut list = registered
                .lock()
                .map_err(|_| mlua::Error::external("plugin widgets registry poisoned"))?;
            if let Some(slot) = list.iter_mut().find(|w| w.key == key) {
                *slot = widget;
            } else {
                list.push(widget);
            }
            Ok(())
        })?,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::PluginRuntime;

    #[test]
    fn register_widget_appends_to_registry() {
        let rt = PluginRuntime::new().unwrap();
        rt.eval(
            r"
            kage.register_widget({
                key = 'git',
                render = function(_w) return 'main' end,
            })
            ",
        )
        .unwrap();
        let widgets = rt.registered_widgets();
        assert_eq!(widgets.len(), 1);
        assert_eq!(widgets[0].key(), "git");
    }

    #[test]
    fn widget_render_returns_lua_string() {
        let rt = PluginRuntime::new().unwrap();
        rt.eval(
            r"
            kage.register_widget({
                key = 'clock',
                render = function(_w) return 'tick' end,
            })
            ",
        )
        .unwrap();
        let w = &rt.registered_widgets()[0];
        assert_eq!(w.render(80), "tick");
    }

    #[test]
    fn widget_render_receives_width_argument() {
        let rt = PluginRuntime::new().unwrap();
        rt.eval(
            r"
            kage.register_widget({
                key = 'echo_width',
                render = function(w) return tostring(w) end,
            })
            ",
        )
        .unwrap();
        let w = &rt.registered_widgets()[0];
        assert_eq!(w.render(123), "123");
    }

    #[test]
    fn second_registration_replaces_first() {
        let rt = PluginRuntime::new().unwrap();
        rt.eval(
            r"
            kage.register_widget({ key='x', render=function() return 'a' end })
            kage.register_widget({ key='x', render=function() return 'b' end })
            ",
        )
        .unwrap();
        let widgets = rt.registered_widgets();
        assert_eq!(widgets.len(), 1);
        assert_eq!(widgets[0].render(80), "b");
    }

    #[test]
    fn widget_render_of_a_non_string_uses_its_debug_form() {
        let rt = PluginRuntime::new().unwrap();
        rt.eval(
            r"
            kage.register_widget({ key='number', render=function() return 42 end })
            kage.register_widget({ key='nothing', render=function() return nil end })
            kage.register_widget({ key='bytes', render=function() return string.char(255) end })
            ",
        )
        .unwrap();
        let widgets = rt.registered_widgets();
        let number = widgets.iter().find(|w| w.key() == "number").unwrap();
        assert_eq!(number.render(80), format!("{:?}", mlua::Value::Integer(42)));
        let nothing = widgets.iter().find(|w| w.key() == "nothing").unwrap();
        assert_eq!(nothing.render(80), "");
        let bytes = widgets.iter().find(|w| w.key() == "bytes").unwrap();
        assert_eq!(bytes.render(80), "");
    }

    #[test]
    fn widget_render_error_returns_empty_string() {
        let rt = PluginRuntime::new().unwrap();
        rt.eval(
            r"
            kage.register_widget({ key='oops', render=function() error('boom') end })
            ",
        )
        .unwrap();
        let w = &rt.registered_widgets()[0];
        assert_eq!(w.render(80), "");
    }
}
