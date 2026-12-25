//! `kage` Lua module: small surface plugins use to ask the host for
//! anything they cannot do safely on their own.
//!
//! It provides:
//! * `kage.now_ms()` returns wall-clock milliseconds since the Unix epoch.
//! * `kage.ui.notify(message, level?)` surfaces a one-line user-visible
//!   notification; `level` is `"info"` (default), `"warning"`, or
//!   `"error"`. Each notification is delivered once with its severity.
//!   `kage.notify` is a back-compat alias for the same function (the
//!   older name).
//! * `kage.log(level, message)` records a structured log line; `level` is
//!   one of `"trace"`, `"debug"`, `"info"`, `"warn"`, `"error"`.
//! * `kage.config()` returns a fresh copy of the host-supplied
//!   configuration table; `kage.plugin_config()` returns the calling
//!   plugin's own `[plugins.config.<stem>]` slice (empty on the base
//!   surface). Both are non-persistent copies: mutating the returned
//!   table does not write back to the host config or to disk. For state
//!   that must survive a turn, reload, or restart, use `kage.store`.
//! * `kage.api_version()` returns the integer surface generation and
//!   `kage.host_version()` the host crate version string;
//!   `kage.requires{ api = N }` raises at load time when the host is
//!   older than the generation the plugin needs.
//! * `kage.json.decode(text)` / `kage.json.encode(value)` convert
//!   between JSON text and Lua tables. Both directions cap table
//!   nesting at 128 levels and raise past it. Encoding also caps the
//!   expanded node count, so shared sub-tables cannot blow it up.
//! * `kage.api` holds the low-level primitives (autocmds today) that the
//!   embedded Lua stdlib builds its friendlier aliases on.

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use kage_core::sync::lock;

use mlua::{Lua, Table, Value};
use serde_json::json;

use crate::capabilities::{Capability, CapabilityRegistry};
use crate::error::PluginError;

/// Generation of the `kage` plugin API surface.
///
/// Bumped whenever a binding is added or removed so a plugin can guard
/// with `kage.requires` and fail loudly at load against an
/// incompatible host instead of erroring deep inside a missing binding.
/// Exposed to Lua as `kage.api_version()`.
pub const API_VERSION: i64 = 3;

/// Severity tier for [`HostLog::log`] and [`HostLog::notify_level`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogLevel {
    /// Tracing-grade verbosity.
    Trace,
    /// Debug-grade information.
    Debug,
    /// Routine progress messages.
    Info,
    /// Recoverable concerns the user might want to know about.
    Warn,
    /// Failures the host should surface prominently.
    Error,
}

impl LogLevel {
    /// Parse a Lua-supplied level string. Unknown values map to
    /// [`LogLevel::Info`] so a typo never silently drops a log line.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw {
            "trace" => Self::Trace,
            "debug" => Self::Debug,
            "warn" | "warning" => Self::Warn,
            "error" => Self::Error,
            _ => Self::Info,
        }
    }
}

/// Host sink for plugin notifications and log lines.
pub trait HostLog: Send {
    /// Show a short user-visible message.
    fn notify(&mut self, message: &str);
    /// Record a structured log line.
    fn log(&mut self, level: LogLevel, message: &str);
    /// Show a short user-visible message with its severity.
    ///
    /// By default, trace, debug, and info messages call [`Self::notify`],
    /// while warnings and errors call [`Self::log`] once. Hosts can override
    /// this method to preserve severity in their notification display.
    fn notify_level(&mut self, level: LogLevel, message: &str) {
        match level {
            LogLevel::Trace | LogLevel::Debug | LogLevel::Info => self.notify(message),
            LogLevel::Warn | LogLevel::Error => self.log(level, message),
        }
    }
}

/// Default sink that writes notifications and log lines to stderr.
#[derive(Debug, Default)]
pub struct StderrHostLog;

/// The exact stderr line of one notification, shared by print mode and
/// [`StderrHostLog`], so a notice reaches the terminal with the same
/// shape whether `kage.notify` or the engine wrote it.
#[must_use]
pub fn stderr_notice(message: &str) -> String {
    format!("kage: {message}")
}

/// The exact stderr line of one log entry, shared by print mode and
/// [`StderrHostLog`].
#[must_use]
pub fn stderr_log(level: LogLevel, message: &str) -> String {
    format!("kage [{level:?}] {message}")
}

impl HostLog for StderrHostLog {
    fn notify(&mut self, message: &str) {
        eprintln!("{}", stderr_notice(message));
    }
    fn log(&mut self, level: LogLevel, message: &str) {
        eprintln!("{}", stderr_log(level, message));
    }
}

/// Shared, mutable handle to a [`HostLog`] used by Lua callbacks.
pub type SharedHostLog = Arc<Mutex<Box<dyn HostLog + Send>>>;

/// Construct a default shared host log backed by [`StderrHostLog`].
#[must_use]
pub fn default_host_log() -> SharedHostLog {
    Arc::new(Mutex::new(
        Box::new(StderrHostLog) as Box<dyn HostLog + Send>
    ))
}

/// Register the `context` installer that exposes `kage.config()`
/// including `system_prompt` on a granted plugin's proxy.
///
/// The shared binding from [`install`] hides the prompt, so reading it
/// is an explicit capability rather than something every plugin gets.
pub(crate) fn register(registry: &CapabilityRegistry, config: serde_json::Value) {
    let mut reg = lock(registry);
    reg.entry(Capability::Context)
        .or_default()
        .push(Box::new(move |lua: &Lua, pkage: &Table| {
            let config_for_lua = config.clone();
            pkage.set(
                "config",
                lua.create_function(move |lua, ()| json_to_lua(lua, &config_for_lua))?,
            )?;
            Ok(())
        }));
}

/// Install the `kage` table on `lua`'s globals, wired to `sink` for
/// plugin-driven notifications and to `config` for `kage.config()`.
pub fn install(
    lua: &Lua,
    sink: SharedHostLog,
    config: serde_json::Value,
) -> Result<(), PluginError> {
    let kage = lua.create_table()?;

    kage.set("now_ms", lua.create_function(now_ms)?)?;
    kage.set("sleep_ms", lua.create_async_function(sleep_ms)?)?;
    kage.set("api_version", lua.create_function(|_, ()| Ok(API_VERSION))?)?;
    kage.set(
        "host_version",
        lua.create_function(|_, ()| Ok(env!("CARGO_PKG_VERSION")))?,
    )?;
    // `kage.requires{ api = N }` asserts host compatibility at load
    // time: when the host's API_VERSION is older than the generation the
    // plugin needs, raise so a stale plugin fails loudly up front.
    kage.set(
        "requires",
        lua.create_function(|_, spec: Table| {
            if let Some(required) = spec.get::<Option<i64>>("api")?
                && required > API_VERSION
            {
                return Err(mlua::Error::external(format!(
                    "kage.requires: plugin needs api_version >= {required}, \
                     host provides {API_VERSION}"
                )));
            }
            Ok(())
        })?,
    )?;

    let notify_sink = sink.clone();
    let notify = lua.create_function(move |_, (msg, level): (String, Option<String>)| {
        let level = match level.as_deref().unwrap_or("info") {
            "info" => LogLevel::Info,
            "warning" | "warn" => LogLevel::Warn,
            "error" => LogLevel::Error,
            other => {
                return Err(mlua::Error::external(format!(
                    "kage.ui.notify: level must be \"info\", \"warning\", or \"error\", \
                     got \"{other}\""
                )));
            }
        };
        let mut s = lock(&notify_sink);
        s.notify_level(level, &msg);
        Ok(())
    })?;
    let ui = lua.create_table()?;
    ui.set("notify", notify.clone())?;
    kage.set("ui", ui)?;
    // Back-compat: `kage.notify(message)` predates the `kage.ui.*`
    // grouping. Same function; the optional level arg is additive.
    kage.set("notify", notify)?;

    let log_sink = sink;
    kage.set(
        "log",
        lua.create_function(move |_, (level, msg): (String, String)| {
            let mut s = lock(&log_sink);
            s.log(LogLevel::parse(&level), &msg);
            Ok(())
        })?,
    )?;

    // `system_prompt` is conversation text: the shared binding hides it
    // and the `context` capability installer (see [`register`]) exposes
    // the full value on granted plugins' proxies.
    let mut public_config = config;
    if let Some(object) = public_config.as_object_mut() {
        object.remove("system_prompt");
    }
    kage.set(
        "config",
        lua.create_function(move |lua, ()| json_to_lua(lua, &public_config))?,
    )?;

    // Base `kage.plugin_config()` returns an empty table: only a loaded
    // plugin has per-plugin settings, attached on its proxy in
    // `plugin_env`. This base binding keeps the path resolvable for the
    // host eval surface and the anti-drift spec check.
    kage.set(
        "plugin_config",
        lua.create_function(|lua, ()| lua.create_table())?,
    )?;

    let json = lua.create_table()?;
    json.set(
        "decode",
        lua.create_function(|lua, raw: String| {
            let value: serde_json::Value = serde_json::from_str(&raw)
                .map_err(|e| mlua::Error::external(format!("kage.json.decode: {e}")))?;
            json_to_lua(lua, &value)
        })?,
    )?;
    json.set(
        "encode",
        lua.create_function(|_, value: Value| {
            let v = lua_to_json(value)?;
            serde_json::to_string(&v)
                .map_err(|e| mlua::Error::external(format!("kage.json.encode: {e}")))
        })?,
    )?;
    kage.set("json", json)?;
    kage.set("api", lua.create_table()?)?;

    lua.globals().set("kage", kage)?;
    Ok(())
}

fn now_ms(_: &Lua, (): ()) -> mlua::Result<i64> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| mlua::Error::external(e.to_string()))?;
    let ms = u128::from(now.as_secs()) * 1000 + u128::from(now.subsec_millis());
    i64::try_from(ms).map_err(|_| mlua::Error::external("timestamp overflows i64"))
}

/// Cap on one [`sleep_ms`] call. Plugins that need to wait longer loop
/// the sleep so the agent thread checks its own state between naps and
/// a host-side cancel never blocks behind a multi-second sleep.
const SLEEP_MS_MAX: i64 = 500;

/// Inside a driven coroutine (see [`crate::tasks`]) the wait yields the
/// owner thread to other work. Anywhere else it raises instead of
/// sleeping, because the owner thread has no coroutine to suspend and
/// a blocking wait would stall every other plugin call.
async fn sleep_ms(lua: Lua, ms: i64) -> mlua::Result<()> {
    if ms < 0 {
        return Err(mlua::Error::external(
            "kage.sleep_ms: duration must be non-negative",
        ));
    }
    if ms > SLEEP_MS_MAX {
        return Err(mlua::Error::external(format!(
            "kage.sleep_ms: duration {ms} exceeds cap of {SLEEP_MS_MAX} ms; \
             loop the sleep instead so cancellation stays responsive"
        )));
    }
    if ms > 0 {
        if !crate::tasks::is_driven(&lua) {
            return Err(mlua::Error::external(
                "kage.sleep_ms: only a tool or provider handler can sleep without \
                 blocking the plugin runtime",
            ));
        }
        let duration = u64::try_from(ms).map_err(|e| mlua::Error::external(e.to_string()))?;
        crate::tasks::sleep(std::time::Duration::from_millis(duration)).await;
    }
    Ok(())
}

/// Convert a `serde_json::Value` into the equivalent Lua [`Value`].
///
/// JSON arrays become 1-indexed Lua tables. Object keys are stringified.
/// Numeric values that fit in `i64` are returned as integers; anything
/// else falls through to `f64`. Values nested deeper than
/// [`DECODE_DEPTH_MAX`] raise instead of recursing, mirroring the
/// encode-side cap.
pub fn json_to_lua(lua: &Lua, value: &serde_json::Value) -> mlua::Result<Value> {
    json_to_lua_at(lua, value, 0)
}

/// Cap on [`json_to_lua`] nesting, matching `serde_json`'s own recursion
/// limit. Current inputs all come from serde parsers; the cap is
/// defense in depth for a future caller passing a programmatically
/// built deep value.
const DECODE_DEPTH_MAX: usize = 128;

fn json_to_lua_at(lua: &Lua, value: &serde_json::Value, depth: usize) -> mlua::Result<Value> {
    if depth >= DECODE_DEPTH_MAX {
        return Err(mlua::Error::external(format!(
            "kage.json.decode: nesting exceeds cap of {DECODE_DEPTH_MAX}"
        )));
    }
    Ok(match value {
        serde_json::Value::Null => Value::Nil,
        serde_json::Value::Bool(b) => Value::Boolean(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Integer(i)
            } else {
                Value::Number(n.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(s) => Value::String(lua.create_string(s)?),
        serde_json::Value::Array(items) => {
            let table = lua.create_table()?;
            for (idx, item) in items.iter().enumerate() {
                table.set(idx + 1, json_to_lua_at(lua, item, depth + 1)?)?;
            }
            Value::Table(table)
        }
        serde_json::Value::Object(map) => {
            let table = lua.create_table()?;
            for (k, v) in map {
                table.set(k.as_str(), json_to_lua_at(lua, v, depth + 1)?)?;
            }
            Value::Table(table)
        }
    })
}

/// Convert a Lua [`Value`] back into `serde_json::Value`. Functions,
/// userdata, light userdata, threads, and errors are unsupported and
/// surface as `serde_json::Value::Null`.
///
/// Tables nested deeper than `ENCODE_DEPTH_MAX` raise instead of
/// recursing, so a self-referential table cannot overflow the stack.
/// A table graph that expands past `ENCODE_NODES_MAX` values raises
/// too, so a small table that shares sub-tables at every level cannot
/// turn into an unbounded Rust allocation.
pub fn lua_to_json(value: Value) -> mlua::Result<serde_json::Value> {
    let mut budget = EncodeBudget::new();
    encode_value(value, 0, &mut budget)
}

/// Cap on [`lua_to_json`] table nesting.
const ENCODE_DEPTH_MAX: usize = 128;

/// Cap on the expanded values one [`lua_to_json`] call may produce.
/// Shared sub-tables are counted once per reference, which is what
/// bounds an acyclic graph that doubles at every level.
const ENCODE_NODES_MAX: usize = 1_000_000;

struct EncodeBudget {
    remaining: usize,
}

impl EncodeBudget {
    fn new() -> Self {
        Self {
            remaining: ENCODE_NODES_MAX,
        }
    }

    fn spend(&mut self) -> mlua::Result<()> {
        if self.remaining == 0 {
            return Err(mlua::Error::external(format!(
                "plugin value conversion: value expands past {ENCODE_NODES_MAX} nodes"
            )));
        }
        self.remaining -= 1;
        Ok(())
    }
}

fn encode_value(
    value: Value,
    depth: usize,
    budget: &mut EncodeBudget,
) -> mlua::Result<serde_json::Value> {
    budget.spend()?;
    Ok(match value {
        Value::Boolean(b) => json!(b),
        Value::Integer(i) => json!(i),
        Value::Number(n) => json!(n),
        Value::String(s) => json!(s.to_str()?.to_owned()),
        Value::Table(t) => table_to_json(&t, depth, budget)?,
        Value::Error(err) => json!(err.to_string()),
        Value::Nil
        | Value::Function(_)
        | Value::Thread(_)
        | Value::UserData(_)
        | Value::LightUserData(_)
        | Value::Other(_) => serde_json::Value::Null,
    })
}

fn table_to_json(
    table: &Table,
    depth: usize,
    budget: &mut EncodeBudget,
) -> mlua::Result<serde_json::Value> {
    if depth >= ENCODE_DEPTH_MAX {
        return Err(mlua::Error::external(format!(
            "kage.json.encode: table nesting exceeds cap of {ENCODE_DEPTH_MAX}"
        )));
    }
    // A Lua table encodes as an array only when its keys are exactly
    // the dense run 1..=N and nothing else; a table that also carries
    // hash-part keys encodes as an object so no entry is dropped.
    let len = table.raw_len();
    if len > 0 && is_dense_array(table, len)? {
        let mut arr = Vec::with_capacity(len);
        for i in 1..=len {
            let item: Value = table.raw_get(i)?;
            arr.push(encode_value(item, depth + 1, budget)?);
        }
        return Ok(serde_json::Value::Array(arr));
    }
    let mut map = serde_json::Map::new();
    for pair in table.clone().pairs::<Value, Value>() {
        let (k, v) = pair?;
        let key = match k {
            Value::String(s) => s.to_str()?.to_owned(),
            Value::Integer(i) => i.to_string(),
            Value::Number(n) => n.to_string(),
            other => format!("{other:?}"),
        };
        let encoded = encode_value(v, depth + 1, budget)?;
        if map.insert(key.clone(), encoded).is_some() {
            return Err(mlua::Error::external(format!(
                "kage.json.encode: table has both an integer and a string key `{key}`"
            )));
        }
    }
    Ok(serde_json::Value::Object(map))
}

fn is_dense_array(table: &Table, len: usize) -> mlua::Result<bool> {
    for i in 1..=len {
        let v: Value = table.raw_get(i)?;
        if matches!(v, Value::Nil) {
            return Ok(false);
        }
    }
    for pair in table.clone().pairs::<Value, Value>() {
        let (k, _) = pair?;
        let in_run = match k {
            Value::Integer(i) => i >= 1 && usize::try_from(i).is_ok_and(|u| u <= len),
            _ => false,
        };
        if !in_run {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;

    use mlua::Lua;
    use serde_json::json;

    use super::*;

    #[derive(Default)]
    struct Recording {
        notifies: Vec<String>,
        logs: Vec<(LogLevel, String)>,
    }
    impl HostLog for Recording {
        fn notify(&mut self, message: &str) {
            self.notifies.push(message.to_owned());
        }
        fn log(&mut self, level: LogLevel, message: &str) {
            self.logs.push((level, message.to_owned()));
        }
    }

    fn install_recording(lua: &Lua) -> Arc<Mutex<Recording>> {
        let rec = Arc::new(Mutex::new(Recording::default()));
        let sink: SharedHostLog = {
            #[derive(Clone)]
            struct Forwarder(Arc<Mutex<Recording>>);
            impl HostLog for Forwarder {
                fn notify(&mut self, message: &str) {
                    self.0.lock().unwrap().notify(message);
                }
                fn log(&mut self, level: LogLevel, message: &str) {
                    self.0.lock().unwrap().log(level, message);
                }
                fn notify_level(&mut self, level: LogLevel, message: &str) {
                    self.0.lock().unwrap().notify_level(level, message);
                }
            }
            Arc::new(Mutex::new(
                Box::new(Forwarder(rec.clone())) as Box<dyn HostLog + Send>
            ))
        };
        install(
            lua,
            sink,
            json!({"model": "anthropic:claude", "cwd": "/work"}),
        )
        .unwrap();
        rec
    }

    #[test]
    fn now_ms_returns_recent_timestamp() {
        let lua = Lua::new();
        install(&lua, default_host_log(), json!({})).unwrap();
        let ms: i64 = lua.load("return kage.now_ms()").eval().unwrap();
        // After 2020-01-01.
        assert!(ms > 1_577_836_800_000);
    }

    #[test]
    fn api_version_is_exposed() {
        let lua = Lua::new();
        install(&lua, default_host_log(), json!({})).unwrap();
        let v: i64 = lua.load("return kage.api_version()").eval().unwrap();
        assert_eq!(v, API_VERSION);
        let host: String = lua.load("return kage.host_version()").eval().unwrap();
        assert!(!host.is_empty());
    }

    #[test]
    fn requires_passes_for_current_or_older_api() {
        let lua = Lua::new();
        install(&lua, default_host_log(), json!({})).unwrap();
        lua.load("kage.requires({ api = 1 })").exec().unwrap();
        lua.load("kage.requires({})").exec().unwrap();
    }

    #[test]
    fn requires_raises_for_newer_api() {
        let lua = Lua::new();
        install(&lua, default_host_log(), json!({})).unwrap();
        let res = lua.load("kage.requires({ api = 999 })").exec();
        assert!(res.is_err());
    }

    #[test]
    fn sleep_ms_outside_a_driven_handler_raises_instead_of_blocking() {
        let lua = Lua::new();
        install(&lua, default_host_log(), json!({})).unwrap();
        let start = std::time::Instant::now();
        let err = lua.load("kage.sleep_ms(400)").exec().unwrap_err();
        assert!(
            err.to_string().contains("blocking the plugin runtime"),
            "{err}"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_millis(100),
            "the rejected sleep blocked for {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn sleep_ms_rejects_negative_duration() {
        let lua = Lua::new();
        install(&lua, default_host_log(), json!({})).unwrap();
        assert!(lua.load("kage.sleep_ms(-1)").exec().is_err());
    }

    #[test]
    fn sleep_ms_rejects_above_cap() {
        let lua = Lua::new();
        install(&lua, default_host_log(), json!({})).unwrap();
        assert!(lua.load("kage.sleep_ms(10000)").exec().is_err());
    }

    #[test]
    fn sleep_ms_zero_is_a_noop() {
        let lua = Lua::new();
        install(&lua, default_host_log(), json!({})).unwrap();
        lua.load("kage.sleep_ms(0)").exec().unwrap();
    }

    #[test]
    fn notify_and_log_route_to_sink() {
        let lua = Lua::new();
        let rec = install_recording(&lua);
        lua.load("kage.notify('hello'); kage.log('warn', 'careful')")
            .exec()
            .unwrap();
        let r = rec.lock().unwrap();
        assert_eq!(r.notifies, vec!["hello".to_owned()]);
        assert_eq!(r.logs, vec![(LogLevel::Warn, "careful".to_owned())]);
    }

    #[test]
    fn notify_level_default_routes_each_message_once() {
        let mut recording = Recording::default();
        for (level, message) in [
            (LogLevel::Trace, "trace"),
            (LogLevel::Debug, "debug"),
            (LogLevel::Info, "info"),
            (LogLevel::Warn, "warning"),
            (LogLevel::Error, "error"),
        ] {
            recording.notify_level(level, message);
        }
        assert_eq!(recording.notifies, ["trace", "debug", "info"]);
        assert_eq!(
            recording.logs,
            [
                (LogLevel::Warn, "warning".to_owned()),
                (LogLevel::Error, "error".to_owned()),
            ]
        );
    }

    #[test]
    fn lua_notify_delivers_once_through_severity_override() {
        struct TypedNotifications(Arc<Mutex<Vec<(LogLevel, String)>>>);

        impl HostLog for TypedNotifications {
            fn notify(&mut self, _: &str) {
                panic!("notification must use notify_level");
            }

            fn log(&mut self, _: LogLevel, _: &str) {
                panic!("notification must not use log");
            }

            fn notify_level(&mut self, level: LogLevel, message: &str) {
                self.0.lock().unwrap().push((level, message.to_owned()));
            }
        }

        let lua = Lua::new();
        let notifications = Arc::new(Mutex::new(Vec::new()));
        let sink: SharedHostLog = Arc::new(Mutex::new(Box::new(TypedNotifications(
            notifications.clone(),
        ))));
        install(&lua, sink, json!({})).unwrap();
        for function in ["kage.ui.notify", "kage.notify"] {
            lua.load(format!(
                "{function}('default'); {function}('info', 'info'); \
                 {function}('warning', 'warning'); {function}('warn', 'warn'); \
                 {function}('error', 'error')"
            ))
            .exec()
            .unwrap();
        }
        let expected = [
            (LogLevel::Info, "default".to_owned()),
            (LogLevel::Info, "info".to_owned()),
            (LogLevel::Warn, "warning".to_owned()),
            (LogLevel::Warn, "warn".to_owned()),
            (LogLevel::Error, "error".to_owned()),
        ];
        assert_eq!(
            *notifications.lock().unwrap(),
            [expected.clone(), expected].concat()
        );
    }

    #[test]
    fn ui_notify_info_only_notifies() {
        let lua = Lua::new();
        let rec = install_recording(&lua);
        lua.load("kage.ui.notify('hi'); kage.ui.notify('explicit', 'info')")
            .exec()
            .unwrap();
        let r = rec.lock().unwrap();
        assert_eq!(r.notifies, vec!["hi".to_owned(), "explicit".to_owned()]);
        assert!(r.logs.is_empty());
    }

    #[test]
    fn ui_notify_warning_and_error_log_once() {
        let lua = Lua::new();
        let rec = install_recording(&lua);
        lua.load("kage.ui.notify('careful', 'warning'); kage.ui.notify('boom', 'error')")
            .exec()
            .unwrap();
        let r = rec.lock().unwrap();
        assert!(r.notifies.is_empty());
        assert_eq!(
            r.logs,
            vec![
                (LogLevel::Warn, "careful".to_owned()),
                (LogLevel::Error, "boom".to_owned()),
            ]
        );
    }

    #[test]
    fn ui_notify_rejects_unknown_level() {
        let lua = Lua::new();
        let rec = install_recording(&lua);
        for function in ["kage.ui.notify", "kage.notify"] {
            for level in ["loud", "trace", "debug"] {
                let err = lua
                    .load(format!("{function}('x', '{level}')"))
                    .exec()
                    .unwrap_err();
                assert!(
                    err.to_string().contains(&format!(
                        "kage.ui.notify: level must be \"info\", \"warning\", or \"error\", \
                         got \"{level}\""
                    )),
                    "{err}"
                );
            }
        }
        let r = rec.lock().unwrap();
        assert!(r.notifies.is_empty());
        assert!(r.logs.is_empty());
    }

    #[test]
    fn an_unknown_log_level_is_written_once_at_info() {
        let lua = Lua::new();
        let rec = install_recording(&lua);
        assert_eq!(LogLevel::parse("loud"), LogLevel::Info);
        lua.load("kage.log('loud', 'careful')").exec().unwrap();
        let r = rec.lock().unwrap();
        assert_eq!(r.logs, vec![(LogLevel::Info, "careful".to_owned())]);
        assert!(r.notifies.is_empty());
    }

    #[test]
    fn print_mode_lines_match_the_default_sink_shapes() {
        assert_eq!(stderr_notice("hello"), "kage: hello");
        assert_eq!(
            stderr_log(LogLevel::Info, "one line"),
            "kage [Info] one line"
        );
        assert_eq!(
            stderr_log(LogLevel::Warn, "one line"),
            "kage [Warn] one line"
        );
        assert_eq!(
            stderr_log(LogLevel::Error, "one line"),
            "kage [Error] one line"
        );
    }

    #[test]
    fn notify_alias_matches_ui_notify() {
        let lua = Lua::new();
        let rec = install_recording(&lua);
        lua.load("kage.notify('legacy'); kage.notify('warned', 'warning')")
            .exec()
            .unwrap();
        let r = rec.lock().unwrap();
        assert_eq!(r.notifies, vec!["legacy".to_owned()]);
        assert_eq!(r.logs, vec![(LogLevel::Warn, "warned".to_owned())]);
    }

    #[test]
    fn config_returns_table_view_of_host_config() {
        let lua = Lua::new();
        install_recording(&lua);
        let model: String = lua.load("return kage.config().model").eval().unwrap();
        assert_eq!(model, "anthropic:claude");
        let cwd: String = lua.load("return kage.config().cwd").eval().unwrap();
        assert_eq!(cwd, "/work");
    }

    #[test]
    fn config_round_trips_nested_structures() {
        let lua = Lua::new();
        install(
            &lua,
            default_host_log(),
            json!({"nested": {"flags": [true, false]}}),
        )
        .unwrap();
        let v: bool = lua
            .load("return kage.config().nested.flags[1]")
            .eval()
            .unwrap();
        assert!(v);
    }

    #[test]
    fn unknown_log_level_falls_back_to_info() {
        assert_eq!(LogLevel::parse("zzz"), LogLevel::Info);
        assert_eq!(LogLevel::parse("warning"), LogLevel::Warn);
    }

    #[test]
    fn lua_table_round_trips_through_json_helpers() {
        let lua = Lua::new();
        let table: mlua::Table = lua
            .load("return { name = 'kage', tags = { 'rust', 'lua' } }")
            .eval()
            .unwrap();
        let json = lua_to_json(mlua::Value::Table(table)).unwrap();
        assert_eq!(json["name"], "kage");
        assert_eq!(json["tags"][0], "rust");
        let back = json_to_lua(&lua, &json).unwrap();
        if let mlua::Value::Table(t) = back {
            let name: String = t.get("name").unwrap();
            assert_eq!(name, "kage");
        } else {
            panic!("expected table");
        }
    }

    #[test]
    fn integer_looking_object_keys_stay_object_keys() {
        let lua = Lua::new();
        install(&lua, default_host_log(), json!({})).unwrap();
        let encoded: String = lua
            .load("return kage.json.encode(kage.json.decode('{\"1\":\"x\"}'))")
            .eval()
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert!(value.is_object(), "{encoded}");
        assert_eq!(value["1"], "x");

        let encoded: String = lua
            .load("return kage.json.encode({ ['1'] = 'x' })")
            .eval()
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert!(value.is_object(), "{encoded}");
        assert_eq!(value["1"], "x");
    }

    #[test]
    fn integer_and_string_keys_that_spell_the_same_are_rejected() {
        let lua = Lua::new();
        let table: mlua::Table = lua
            .load("return { [1] = 'a', ['1'] = 'b' }")
            .eval()
            .unwrap();
        let err = lua_to_json(mlua::Value::Table(table)).unwrap_err();
        assert!(err.to_string().contains("both an integer and a string key"));
    }

    #[test]
    fn mixed_array_and_object_table_keeps_all_keys() {
        let lua = Lua::new();
        let table: mlua::Table = lua
            .load("return { [1] = 'a', [2] = 'b', name = 'kage' }")
            .eval()
            .unwrap();
        let json = lua_to_json(mlua::Value::Table(table)).unwrap();
        assert_eq!(json["1"], "a");
        assert_eq!(json["2"], "b");
        assert_eq!(json["name"], "kage");
    }

    #[test]
    fn a_shared_subtable_graph_errors_at_the_node_budget() {
        let lua = Lua::new();
        let table: mlua::Table = lua
            .load("local v = 'x' for _ = 1, 30 do v = { v, v } end return v")
            .eval()
            .unwrap();
        let err = lua_to_json(mlua::Value::Table(table)).unwrap_err();
        assert!(err.to_string().contains("nodes"), "{err}");
    }

    #[test]
    fn repeated_references_within_the_node_budget_encode() {
        let lua = Lua::new();
        let table: mlua::Table = lua
            .load("local v = 'x' for _ = 1, 10 do v = { v, v } end return v")
            .eval()
            .unwrap();
        let json = lua_to_json(mlua::Value::Table(table)).unwrap();
        assert!(json.is_array());
    }

    #[test]
    fn cyclic_table_errors_instead_of_overflowing() {
        let lua = Lua::new();
        let table: mlua::Table = lua
            .load("local t = {} t.inner = t return t")
            .eval()
            .unwrap();
        let err = lua_to_json(mlua::Value::Table(table)).unwrap_err();
        assert!(err.to_string().contains("nesting"), "{err}");
    }

    #[test]
    fn deeply_nested_json_errors_instead_of_overflowing() {
        let lua = Lua::new();
        let mut deep = serde_json::json!(1);
        for _ in 0..200 {
            deep = serde_json::json!({ "n": deep });
        }
        let err = json_to_lua(&lua, &deep).unwrap_err();
        assert!(err.to_string().contains("nesting"), "{err}");
    }

    #[test]
    fn json_nesting_under_the_cap_still_decodes() {
        let lua = Lua::new();
        let mut nested = serde_json::json!(1);
        for _ in 0..100 {
            nested = serde_json::json!({ "n": nested });
        }
        let value = json_to_lua(&lua, &nested).unwrap();
        assert!(matches!(value, mlua::Value::Table(_)));
    }
}
