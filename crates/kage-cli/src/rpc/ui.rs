//! The plugin UI of a project or a session, for clients that draw it.
//!
//! Plugins run on the host, in a project's runtime. A
//! client that draws their keymaps, commands, highlights, options and
//! status asks for them with `_kage/ui/attach`, which also keeps the
//! runtime loaded while the client is attached. An attach that names a
//! session follows the session's runtime. When something changes, the
//! client gets the parts that did as a `_kage/ui/update` tagged with the attachment's id, at most every 200 ms.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use kage_acp::acp::{
    NoticeTone, UiCommand, UiCommandArg, UiDialogRequest, UiNotice, UiSnapshot, UiUpdate,
};
use kage_acp::agent::AgentPeer;
use kage_core::SessionId;
use kage_core::keymap::{Keymap, desktop_keymap};
use kage_core::options::{OPTIONS, option_to_json};
use kage_core::sync::lock;
use kage_plugin::keymap::default_keymap;
use kage_plugin::registry::{ArgKind, ArgSpec};
use kage_plugin::slots::PackageSlots;
use kage_plugin::{LogLevel, PackageHost, PluginRuntime};

use super::host::Host;

/// How often a watcher looks for a change to send.
const WATCH: Duration = Duration::from_millis(200);
/// Every this many looks, a watcher also asks whether the project's
/// plugins or config changed, which loads them again.
const RELOAD_EVERY: u32 = 5;

/// What moves whenever the snapshot would change, cheap to read.
#[derive(PartialEq)]
pub(super) struct Marker {
    keymap: u64,
    highlights: u64,
    options: u64,
    status: BTreeMap<String, String>,
    slots: PackageSlots,
    /// How many notices there were.
    notices: u64,
}

/// The marker of `runtime` as it stands now. Each table is locked on its
/// own, never two at once.
fn marker(runtime: &PluginRuntime) -> Marker {
    let keymap = lock(&runtime.keymap()).generation();
    let highlights = lock(&runtime.highlights()).generation();
    let options = lock(&runtime.options()).generation();
    let status = lock(&runtime.shared_status()).clone();
    Marker {
        keymap,
        highlights,
        options,
        status,
        slots: runtime.slots().packages(),
        notices: runtime.notices().total(),
    }
}

/// What a watcher needs to follow one plugin runtime for one client.
pub(super) struct Watch {
    pub(super) host: Arc<Host>,
    pub(super) cwd: String,
    /// The session to follow the runtime of, so what the UI advertises
    /// is what handles the session's commands and mappings. Without one
    /// the watcher follows the project's.
    pub(super) session: Option<SessionId>,
    /// The runtime, or `None` while there are no plugins.
    pub(super) runtime: Option<Arc<PluginRuntime>>,
    /// The attachment id this watcher's updates carry.
    pub(super) attach_id: u64,
    pub(super) marker: Option<Marker>,
    pub(super) sent: UiSnapshot,
    pub(super) peer: AgentPeer,
    pub(super) stop: Arc<AtomicBool>,
}

/// What `runtime` shows now, with the marker to compare later ones to.
pub(super) fn begin(runtime: Option<&PluginRuntime>) -> (Option<Marker>, UiSnapshot) {
    let marker = runtime.map(marker);
    (marker, snapshot_of(runtime))
}

/// What a project shows: the built-in keys without a runtime.
fn snapshot_of(runtime: Option<&PluginRuntime>) -> UiSnapshot {
    runtime.map_or_else(
        || UiSnapshot {
            keymap: mappings(&default_keymap()),
            desktop_keymap: mappings(&desktop_keymap()),
            ..UiSnapshot::default()
        },
        snapshot,
    )
}

/// Send `watch.peer` what changes in the project's plugin UI after
/// `watch.sent`, as `_kage/ui/update`, until `watch.stop` is set or the
/// peer is gone. The watcher holds the runtime, so it stays loaded, and
/// moves to a freshly loaded one when the project's plugins change.
pub(super) fn watch(watch: Watch) {
    let _ = thread::Builder::new()
        .name("kage-rpc-ui".to_owned())
        .spawn(move || run_watch(watch));
}

fn run_watch(mut watch: Watch) {
    let mut looks = 0u32;
    while !watch.stop.load(Ordering::SeqCst) {
        thread::sleep(WATCH);
        looks += 1;
        let mut moved = false;
        let mut notices = Vec::new();
        if looks.is_multiple_of(RELOAD_EVERY) {
            let current = match watch.session {
                Some(session) => watch.host.session_runtime(session),
                None => watch.host.project(Path::new(&watch.cwd)),
            };
            if current.as_ref().map(Arc::as_ptr) != watch.runtime.as_ref().map(Arc::as_ptr) {
                if let (Some(runtime), Some(marker)) = (&watch.runtime, &watch.marker) {
                    notices = unread(runtime, marker.notices);
                }
                watch.runtime = current;
                moved = true;
            }
        }
        let runtime = watch.runtime.as_deref();
        let now = runtime.map(marker);
        if !moved && now == watch.marker {
            continue;
        }
        let seen = match &watch.marker {
            Some(marker) if !moved => marker.notices,
            _ => 0,
        };
        notices.extend(runtime.map(|rt| unread(rt, seen)).into_iter().flatten());
        let mut fresh = snapshot_of(runtime);
        watch.marker = now;
        fresh.generation = watch.sent.generation + 1;
        let Some(update) = changes(&watch.cwd, watch.attach_id, &watch.sent, &fresh, notices)
        else {
            continue;
        };
        let Ok(params) = serde_json::to_value(&update) else {
            continue;
        };
        // A client that attached again has a new watcher; this one stops
        // without sending what it computed for the old attachment.
        if watch.stop.load(Ordering::SeqCst) {
            return;
        }
        if watch.peer.notify("_kage/ui/update", params).is_err() {
            return;
        }
        watch.sent = fresh;
    }
}

/// The notices of `runtime` after the first `seen`.
fn unread(runtime: &PluginRuntime, seen: u64) -> Vec<UiNotice> {
    let notices = runtime.notices().since(seen).into_iter();
    notices
        .map(|(level, text)| UiNotice {
            tone: match level {
                LogLevel::Trace | LogLevel::Debug | LogLevel::Info => NoticeTone::Info,
                LogLevel::Warn => NoticeTone::Warn,
                LogLevel::Error => NoticeTone::Error,
            },
            text,
        })
        .collect()
}

/// What differs between `sent` and `fresh` and the `notices` since, or
/// `None` when there is nothing to tell.
/// The update names `attach_id`, the attachment that started the
/// watcher that measured it.
fn changes(
    cwd: &str,
    attach_id: u64,
    sent: &UiSnapshot,
    fresh: &UiSnapshot,
    notices: Vec<UiNotice>,
) -> Option<UiUpdate> {
    fn changed<T: PartialEq + Clone>(sent: &T, fresh: &T) -> Option<T> {
        (sent != fresh).then(|| fresh.clone())
    }
    let update = UiUpdate {
        cwd: cwd.to_owned(),
        attach_id,
        generation: fresh.generation,
        keymap: changed(&sent.keymap, &fresh.keymap),
        desktop_keymap: changed(&sent.desktop_keymap, &fresh.desktop_keymap),
        highlights: changed(&sent.highlights, &fresh.highlights),
        options: changed(&sent.options, &fresh.options),
        option_sources: changed(&sent.option_sources, &fresh.option_sources),
        commands: changed(&sent.commands, &fresh.commands),
        status: changed(&sent.status, &fresh.status),
        slots: changed(&sent.slots, &fresh.slots),
        block_kinds: changed(&sent.block_kinds, &fresh.block_kinds),
        autocomplete: changed(&sent.autocomplete, &fresh.autocomplete),
        terminal_hooks: changed(&sent.terminal_hooks, &fresh.terminal_hooks),
        notices,
    };
    let unchanged = UiUpdate {
        cwd: update.cwd.clone(),
        attach_id: update.attach_id,
        generation: update.generation,
        ..UiUpdate::default()
    };
    (update != unchanged).then_some(update)
}

/// Ask the client at `peer` to show a dialog and wait for the answer. A
/// client that cannot show it dismisses it.
///
/// # Errors
///
/// Returns an error when the client is gone.
pub(super) fn show_dialog(
    peer: &AgentPeer,
    kind: &str,
    payload: serde_json::Value,
) -> Result<Option<serde_json::Value>, String> {
    let request = UiDialogRequest {
        kind: kind.to_owned(),
        payload,
    };
    let params = serde_json::to_value(&request).map_err(|error| error.to_string())?;
    match peer.request("_kage/ui/dialog", params) {
        Ok(answer) => Ok((!answer.is_null()).then_some(answer)),
        Err(error) if error.is_connection_closed() => Err("the client went away".to_owned()),
        Err(_) => Ok(None),
    }
}

/// The slots packages lay out, as clients read them.
fn slots(runtime: &PluginRuntime) -> BTreeMap<String, serde_json::Value> {
    let packages = runtime.slots().packages();
    packages
        .iter()
        .filter_map(|(slot, spec)| {
            let spec = serde_json::to_value(&**spec).ok()?;
            Some((slot.name().to_owned(), spec))
        })
        .collect()
}

fn mappings(keymap: &Keymap) -> Vec<serde_json::Value> {
    keymap
        .to_data()
        .iter()
        .filter_map(|mapping| serde_json::to_value(mapping).ok())
        .collect()
}

/// What `runtime` declares for a client to draw, as it stands now.
fn snapshot(runtime: &PluginRuntime) -> UiSnapshot {
    let keymap = mappings(&lock(&runtime.keymap()));
    let desktop_keymap = mappings(runtime.desktop_keymap());
    let highlights = serde_json::to_value(&*lock(&runtime.highlights())).unwrap_or_default();
    let (options, option_sources) = {
        let store = runtime.options();
        let store = lock(&store);
        let options = OPTIONS
            .iter()
            .filter_map(|def| {
                let value = store.get(def.name)?;
                Some((def.name.to_owned(), option_to_json(value)))
            })
            .collect();
        let sources = OPTIONS
            .iter()
            .filter_map(|def| {
                let source = store.source(def.name)?;
                Some((def.name.to_owned(), source.as_str().to_owned()))
            })
            .collect();
        (options, sources)
    };
    UiSnapshot {
        generation: 0,
        keymap,
        desktop_keymap,
        highlights,
        options,
        option_sources,
        status: lock(&runtime.shared_status()).clone(),
        slots: slots(runtime),
        commands: commands(runtime),
        autocomplete: runtime.packages().is_some_and(PackageHost::completes),
        ..UiSnapshot::default()
    }
}

/// The commands the packages of `runtime` declare, under the shortest
/// name that runs each.
fn commands(runtime: &PluginRuntime) -> Vec<UiCommand> {
    let registry = runtime.registered_registry();
    let packaged = registry
        .commands()
        .filter(|command| command.provenance.layer > 0);
    packaged
        .map(|command| {
            let mut names = registry.names(command).map(str::to_owned);
            let name = names.next().unwrap_or_default();
            UiCommand {
                overrides: command.replaces && command.local_name() == Some(name.as_str()),
                name,
                aliases: names.collect(),
                description: command.description.clone(),
                args: command.args.iter().map(argument).collect(),
            }
        })
        .collect()
}

fn argument(spec: &ArgSpec) -> UiCommandArg {
    let name = spec.name.clone();
    let optional = spec.optional;
    match spec.kind {
        ArgKind::Text => UiCommandArg::Text {
            name,
            optional,
            hint: String::new(),
        },
        ArgKind::Choice => UiCommandArg::Choice {
            name,
            values: spec.values.clone(),
            optional,
        },
        ArgKind::Path => UiCommandArg::Path { name, optional },
        ArgKind::Session => UiCommandArg::Session { name, optional },
        ArgKind::Flag => UiCommandArg::Flag { name },
    }
}
