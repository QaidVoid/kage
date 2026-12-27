//! The committed manifest enumerating the harness cases, and the
//! enumeration checks over it. The manifest drives every case walk: the
//! runner fails when a case misses its fixture or its golden, when a
//! case is marked skipped, and when a fixture directory carries no
//! manifest row.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// The fixed clock and entropy the harness injects into both legs.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Inputs {
    /// Fixed instant of the injected clock, in seconds.
    pub epoch_secs: i64,
    /// Fixed zone offset of the injected clock, seconds east of UTC.
    pub offset_secs: i32,
    /// Seed of the injected entropy generator.
    pub seed: u64,
}

/// One harness case: a Lua fixture, a Stav package, and a golden file.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, Deserialize)]
pub struct Case {
    /// Case name in kebab case, also the fixture directory name.
    pub name: String,
    /// `shared` when both legs produce one equal value, `paired` when
    /// the legs produce related pieces. A named `relation` replaces the
    /// built-in comparison of this kind.
    pub expectation: String,
    /// Stav package owner, equal to the materialized directory name.
    pub owner: String,
    /// Lua fixture file name inside the `lua` fixture directory.
    pub lua_fixture: String,
    /// Lua command the harness invokes as the case entry point.
    pub lua_command: String,
    /// Stav command word the harness resolves through the registry
    /// and offers as the case entry point. Empty when the case
    /// delivers no command.
    #[serde(default)]
    pub stav_command: String,
    /// Fixed clock and entropy injected into both legs.
    pub inputs: Inputs,
    /// Delta minutes the paired legs fan out over. Empty for cases
    /// without deltas.
    #[serde(default)]
    pub deltas: Vec<i64>,
    /// Golden file name inside the case fixture directory.
    pub golden: String,
    /// Whether the case is skipped. The runner fails on any skipped
    /// case, so a committed row must never set this.
    #[serde(default)]
    pub skipped: bool,
    /// Name of the frozen relation check the case carries. Empty for
    /// the built-in shared and paired comparisons.
    #[serde(default)]
    pub relation: String,
    /// Raw text the Lua leg hands the entry command instead of the hook
    /// input.
    #[serde(default)]
    pub args: String,
    /// Name and value pairs the rehearsal resolves the Stav entry
    /// command with, parsed against its declared arguments.
    #[serde(default)]
    pub given: Vec<(String, String)>,
    /// Surfaces the legs capture beyond the entry outcome: `commands`
    /// and `hooks` on the Lua leg, `view`, `actions` and `bindings` on
    /// the Stav leg.
    #[serde(default)]
    pub capture: Vec<String>,
    /// Keys both legs answer: the Lua leg reads the keymap mapping, the
    /// Stav leg routes the key through the rehearsal.
    #[serde(default)]
    pub keys: Vec<KeyProbe>,
    /// Key events both legs deliver: the Lua leg feeds the descriptor
    /// to its terminal-input hooks, the Stav leg delivers the key to
    /// the observers.
    #[serde(default)]
    pub events: Vec<KeyEvent>,
    /// Packages under `stav-refuse/` that must fail to check, in order.
    #[serde(default)]
    pub refusals: Vec<String>,
    /// Packages under `stav-extra/` installed ahead of the case
    /// package, in load order.
    #[serde(default)]
    pub extras: Vec<String>,
    /// Whether a second package generation under `stav-reload/`
    /// replaces the case files before one load and merge. The harness
    /// reloads by replacing files, so the sweep of a same-owner
    /// earlier layer is proven by the engine rehearsal tests, not
    /// here.
    #[serde(default)]
    pub reload: bool,
    /// Whether the case package declares a removal: the leg merges it a
    /// second time and the second merge must fail.
    #[serde(default)]
    pub removal: bool,
    /// The leader option value the Lua leg sets before loading its
    /// fixture, so `<leader>` notation expands with it at set time.
    #[serde(default)]
    pub leader: String,
    /// Whether the Lua leg reloads its fixture directory after the
    /// entry command, before the captures run.
    #[serde(default)]
    pub lua_reload: bool,
    /// Hook points both legs dispatch after the entry command, in
    /// order. The Lua leg fires each payload through the runtime
    /// dispatch that matches the point's mode; the Stav leg runs the
    /// merged hook registry over the same payload.
    #[serde(default)]
    pub hook_fires: Vec<HookFire>,
    /// A Stav package under `stav-mid/` merged after the first hook
    /// fire, before the rest. A package named like the case owner
    /// rides the same-owner sweep, so its declarations are that
    /// package's next generation.
    #[serde(default)]
    pub mid_stav: String,
    /// Whether the Lua leg reloads its fixture directory between the
    /// first hook fire and the rest, the same-owner redeclaration the
    /// Stav mid package models.
    #[serde(default)]
    pub lua_reload_mid: bool,
    /// Message delta batches both legs deliver after the hook fires,
    /// in order. The Lua leg pushes every delta through the runtime
    /// dispatch one at a time; the Stav leg folds each batch with the
    /// coalescer and dispatches the folded payload once per batch.
    #[serde(default)]
    pub message_deltas: Vec<MessageDeltas>,
    /// Queued notifications both legs deliver after the delta
    /// batches. The Lua leg queues each payload under its invocation
    /// and lets the owner thread coalesce repeats; the Stav leg
    /// coalesces by the same key rule and dispatches one payload per
    /// surviving key.
    #[serde(default)]
    pub queued: Vec<QueuedNotify>,
    /// Name of the Lua plugin whose deferred and timer callbacks the
    /// Lua leg settles before the captures: the leg pumps the owner
    /// thread until that plugin's `done` flag clears.
    #[serde(default)]
    pub settle_plugin: String,
    /// Which timer choreography both legs run before the captures:
    /// `nested-schedule` queues host jobs around a timer that
    /// schedules a one-shot callback, and `self-reschedule` queues
    /// four jobs around a timer that keeps firing. Empty runs no
    /// choreography. The frozen trace is the agreed observable: on the
    /// Lua owner loop a timer pass can only run while no host job is
    /// queued (the event receive wins over the timer deadline), so the
    /// Lua leg realizes some interleavings by waiting before it queues
    /// the next job, while the Stav scheduler runs one queued job and
    /// then the due timer pass within a single turn and realizes the
    /// same trace from the stricter premise.
    #[serde(default, rename = "timer_case")]
    pub timer: String,
    /// Typed option steps both legs audit, in order. The Stav leg runs
    /// them through the typed options facade; the Lua leg runs the
    /// same steps through `kage.api.option_get` and
    /// `kage.api.option_set`.
    #[serde(default)]
    pub options: Vec<OptionStep>,
    /// Option values both legs preload from the configuration origin
    /// before the audit steps run.
    #[serde(default)]
    pub options_seed: Vec<SeedValue>,
    /// Plugin configuration slices the Lua leg seeds, keyed by plugin
    /// name. Each plugin's `kage.plugin_config()` returns only its own
    /// slice.
    #[serde(default)]
    pub plugin_config: BTreeMap<String, serde_json::Value>,
    /// The mode the Stav leg switches the composition to between the
    /// first hook fire and the rest. Empty runs no switch.
    #[serde(default)]
    pub switch_mode: String,
    /// Whether the Stav leg reloads the composition documents from
    /// `composition-reload/` before the switch.
    #[serde(default)]
    pub composition_reload: bool,
    /// Block payloads both legs render through their registered block
    /// renderers, in order. The Lua leg calls the registered Lua
    /// renderer; the Stav leg renders the merged projection snapshot.
    #[serde(default)]
    pub projections: Vec<ProjectionProbe>,
}

/// One block payload both legs render through their block renderers.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ProjectionProbe {
    /// The block kind the probe renders.
    pub kind: String,
    /// The block payload both legs render (a custom block's shape,
    /// without the width).
    pub payload: serde_json::Value,
    /// The width the leg injects when the projection declares
    /// `exact_width`. Defaults to 80, the width the TUI frame uses.
    #[serde(default = "default_probe_width")]
    pub width: u16,
    /// Whether the leg unregisters the Lua renderer between the two
    /// renders, the `nil` unregister the decline pairs with.
    #[serde(default)]
    pub unregister: bool,
    /// Whether the leg revokes the owner's `context` grant before the
    /// probe, so the stav leg must answer nothing. The Lua leg cannot
    /// revoke a grant in place, so it skips these probes.
    #[serde(default)]
    pub revoke: bool,
    /// Whether the probe renders on the Lua leg only: the stav side
    /// refuses the registration at check time instead.
    #[serde(default)]
    pub lua_only: bool,
    /// Whether the probe's handler faults: the stav frame fails and
    /// the Lua leg carries the visible failure marker.
    #[serde(default)]
    pub fails: bool,
}

/// The frame width the legs render probes at when the row names none.
fn default_probe_width() -> u16 {
    80
}

/// One typed option audit step.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct OptionStep {
    /// `get`, `set` or `refused`: the audit reads, writes, or expects
    /// the write to be refused naming what is valid.
    pub op: String,
    /// The option name the step addresses.
    pub name: String,
    /// The value `set` and `refused` write. `get` carries none.
    #[serde(default)]
    pub value: Option<serde_json::Value>,
}

/// One option value preloaded from the configuration origin.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct SeedValue {
    /// The option name to preload.
    pub name: String,
    /// The value to preload.
    pub value: serde_json::Value,
}

/// One message's delta batches: the id the deltas belong to and the
/// ordered batches the legs deliver.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct MessageDeltas {
    /// The message id the deltas belong to.
    pub id: String,
    /// Ordered batches of deltas. Each batch delivers as one
    /// coalesced payload; the deltas inside it are delivered one at a
    /// time on the Lua leg.
    pub batches: Vec<Vec<String>>,
}

/// One queued notification: the event, its payload, and the
/// invocation that queues it. Repeats of one key coalesce into the
/// newest payload.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct QueuedNotify {
    /// The event the runtime queues.
    pub event: String,
    /// The payload the queued dispatch delivers.
    pub payload: serde_json::Value,
    /// The session the invocation names. Empty queues an invocation
    /// with no session.
    #[serde(default)]
    pub session: String,
    /// The client the invocation names.
    #[serde(default)]
    pub client: Option<u64>,
}

/// One hook point both legs dispatch.
#[derive(Clone, Debug, Deserialize)]
pub struct HookFire {
    /// The hook point the legs dispatch.
    pub event: String,
    /// The payload both legs deliver: a JSON string payload is the
    /// text both handlers read, any other value is serialized.
    pub payload: serde_json::Value,
    /// How many handler calls the dispatch may make. Zero means the
    /// default budget.
    #[serde(default)]
    pub calls: usize,
    /// Whether the dispatch starts with a spent deadline.
    #[serde(default)]
    pub late: bool,
    /// For guard fires: the deny reason the Stav verdict must carry.
    /// Empty means no denial is expected.
    #[serde(default)]
    pub denies: String,
    /// For guard fires: the first verdict stops the point.
    #[serde(default)]
    pub stops: bool,
    /// For guard fires: the tightened target the verdict must carry.
    #[serde(default)]
    pub tightens: String,
}

/// What the case expects of one probed key on both legs.
#[derive(Clone, Debug, Deserialize)]
pub struct KeyProbe {
    /// The mode letter the key is answered in.
    pub mode: String,
    /// The key notation, with the default leader written out.
    pub lhs: String,
    /// `both` when both legs must answer the key with the same rhs
    /// kind, `action` when both must answer with the same action and
    /// count, `live` when both must answer but the rhs forms may
    /// differ, `lua-only` when only the Lua keymap answers, and `none`
    /// when neither answers.
    #[serde(default)]
    pub expect: String,
}

/// One key event the harness delivers on both legs.
#[derive(Clone, Debug, Deserialize)]
pub struct KeyEvent {
    /// The key the Stav observer reads.
    pub key: String,
    /// The descriptor table the Lua terminal-input hook reads.
    pub descriptor: serde_json::Value,
    /// The key source class: `user`, `approval`, `recovery` or
    /// `confidential`. Empty means `user`.
    #[serde(default)]
    pub source: String,
    /// Whether the delivery deadline has already passed, so a late
    /// observer or a slow hook must pass the key through.
    #[serde(default)]
    pub late: bool,
    /// How long the Lua hook may take to answer, in milliseconds.
    #[serde(default = "default_deadline_ms")]
    pub deadline_ms: u64,
    /// Whether the event is delivered on the Stav leg only: the Lua
    /// fixture registers no hook for it.
    #[serde(default)]
    pub stav_only: bool,
}

/// The default Lua hook deadline.
#[must_use]
fn default_deadline_ms() -> u64 {
    5_000
}

/// The committed enumeration of the harness cases.
#[derive(Debug, Deserialize)]
pub struct Manifest {
    /// One row per case.
    pub cases: Vec<Case>,
}

/// The fixture subdirectory that carries the frozen composition
/// snapshot the check reads, not a case directory.
pub const COMPOSITION_SNAPSHOT: &str = "composition";

/// Absolute path of the fixture root.
#[must_use]
pub fn fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("parity")
        .join("fixtures")
}

/// Absolute path of the fixture directory of `case`.
#[must_use]
pub fn fixture_dir(case: &Case) -> PathBuf {
    fixtures_root().join(&case.name)
}

/// Absolute path of the optional Lua plugin directory of `case`, loaded
/// through `load_all` ahead of the user init.
#[must_use]
pub fn lua_plugins_dir(case: &Case) -> PathBuf {
    fixture_dir(case).join("lua-plugins")
}

/// Absolute path of the optional Lua user directory of `case`, whose
/// `init.lua` loads last.
#[must_use]
pub fn lua_user_dir(case: &Case) -> PathBuf {
    fixture_dir(case).join("lua-user")
}

/// Absolute path of the refused package variants of `case`.
#[must_use]
pub fn refuse_root(case: &Case) -> PathBuf {
    fixture_dir(case).join("stav-refuse")
}

/// Absolute path of the extra packages of `case`.
#[must_use]
pub fn extra_root(case: &Case) -> PathBuf {
    fixture_dir(case).join("stav-extra")
}

/// Absolute path of the second package generation of `case`.
#[must_use]
pub fn reload_dir(case: &Case) -> PathBuf {
    fixture_dir(case).join("stav-reload")
}

/// Absolute path of the mid-load package of `case`.
#[must_use]
pub fn mid_dir(case: &Case) -> PathBuf {
    fixture_dir(case).join("stav-mid")
}

/// Absolute path of the capability grants of `case`, mapping plugin
/// names to the capabilities the runtime grants them.
#[must_use]
pub fn capabilities_path(case: &Case) -> PathBuf {
    fixture_dir(case).join("capabilities.json")
}

/// Absolute path of the manifest fixture.
#[must_use]
pub fn manifest_path() -> PathBuf {
    fixtures_root().join("manifest.json")
}

/// Load the manifest fixture, failing the test on read or parse errors.
#[must_use]
pub fn load_manifest() -> Manifest {
    let path = manifest_path();
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).expect("parse the parity harness manifest")
}

/// Every fixture directory under the fixtures root, by name.
#[must_use]
pub fn fixture_dirs() -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Ok(entries) = fs::read_dir(fixtures_root()) else {
        return out;
    };
    for entry in entries.flatten() {
        if entry.path().is_dir()
            && let Some(name) = entry.file_name().to_str()
        {
            out.insert(name.to_owned());
        }
    }
    out
}

/// The input line the harness hands both legs: the clock and entropy
/// values, then the deltas joined with commas, or a dash when the case
/// carries none.
#[must_use]
pub fn hook_input(case: &Case) -> String {
    let deltas = if case.deltas.is_empty() {
        "-".to_owned()
    } else {
        case.deltas
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",")
    };
    format!(
        "{} {} {} {deltas}",
        case.inputs.epoch_secs, case.inputs.offset_secs, case.inputs.seed
    )
}

/// The enumeration failures of `manifest`. Golden files are only
/// required when `goldens` is set, so a recording run can create them.
#[must_use]
pub fn enumeration_failures(manifest: &Manifest, goldens: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut rows = BTreeSet::new();
    for case in &manifest.cases {
        if !rows.insert(case.name.clone()) {
            out.push(format!("manifest case {} is listed twice", case.name));
        }
        if case.skipped {
            out.push(format!("case {} is marked skipped", case.name));
        }
        for probe in &case.projections {
            if probe.revoke && probe.lua_only {
                out.push(format!(
                    "case {} probe {} is both revoke and lua_only, which no leg can answer",
                    case.name, probe.kind
                ));
            }
        }
        let dir = fixture_dir(case);
        if !dir.is_dir() {
            out.push(format!(
                "case {} has no fixture directory {}",
                case.name,
                dir.display()
            ));
            continue;
        }
        let lua = dir.join("lua").join(&case.lua_fixture);
        if !lua.is_file() {
            out.push(format!(
                "case {} has no lua fixture {}",
                case.name,
                lua.display()
            ));
        }
        let stav = dir.join("stav");
        if !stav.is_dir() {
            out.push(format!(
                "case {} has no stav fixture directory {}",
                case.name,
                stav.display()
            ));
        }
        let golden = dir.join(&case.golden);
        if goldens && !golden.is_file() {
            out.push(format!(
                "case {} has no golden file {}",
                case.name,
                golden.display()
            ));
        }
    }
    for dir in fixture_dirs() {
        if dir == COMPOSITION_SNAPSHOT {
            continue;
        }
        if !rows.contains(&dir) {
            out.push(format!("fixture directory {dir} has no manifest row"));
        }
    }
    out
}
