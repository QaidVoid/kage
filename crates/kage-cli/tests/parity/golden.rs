//! Golden files: the observed outcomes of a case frozen as committed
//! data together with the commit that produced them. The golden is the
//! Lua oracle; the comparison logic only ever reads frozen expectations
//! and live outcomes, never a fixture source.

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::lua_leg::LuaOutcome;
use crate::manifest::{self, Case};
use crate::stav_leg::StavOutcome;

/// One frozen golden file.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Golden {
    /// Case name the golden belongs to.
    pub case: String,
    /// Expectation kind the case carries.
    pub expectation: String,
    /// Echo of the fixed clock and entropy the recording run injected.
    pub inputs: crate::manifest::Inputs,
    /// Echo of the deltas the recording run handed both legs.
    pub deltas: Vec<i64>,
    /// Commit stamp of the build that recorded the golden. Provenance
    /// only: no check may assert it against the current commit.
    pub commit: Option<String>,
    /// The frozen Lua outcome.
    pub lua: LuaOutcome,
    /// The frozen Stav outcome.
    pub stav: StavOutcome,
}

/// The commit stamp of this build, when the build script knew one.
#[must_use]
pub fn commit_stamp() -> Option<String> {
    option_env!("KAGE_COMMIT").map(str::to_owned)
}

/// The absolute path of the golden of `case`.
#[must_use]
pub fn golden_path(case: &Case) -> PathBuf {
    manifest::fixture_dir(case).join(&case.golden)
}

/// Load the golden of `case`.
///
/// # Errors
///
/// Returns a case-named error on read or parse failure.
pub fn load(case: &Case) -> Result<Golden, String> {
    let path = golden_path(case);
    let text =
        fs::read_to_string(&path).map_err(|e| format!("case {}: golden read: {e}", case.name))?;
    serde_json::from_str(&text).map_err(|e| format!("case {}: golden parse: {e}", case.name))
}

/// Write the golden of `case` from the outcomes both legs observed.
/// Recording mode only: the caller reaches this through the test-only
/// environment variable.
///
/// # Errors
///
/// Returns a case-named error on render or write failure.
pub fn record(case: &Case, lua: &LuaOutcome, stav: &StavOutcome) -> Result<(), String> {
    let golden = Golden {
        case: case.name.clone(),
        expectation: case.expectation.clone(),
        inputs: case.inputs.clone(),
        deltas: case.deltas.clone(),
        commit: commit_stamp(),
        lua: lua.clone(),
        stav: stav.clone(),
    };
    let mut text = serde_json::to_string_pretty(&golden)
        .map_err(|e| format!("case {}: golden render: {e}", case.name))?;
    text.push('\n');
    fs::write(golden_path(case), text).map_err(|e| format!("case {}: golden write: {e}", case.name))
}

/// The failures of the input echo: the golden must repeat the clock,
/// entropy and deltas the manifest carries for the case.
#[must_use]
pub fn echo_failures(case: &Case, golden: &Golden) -> Vec<String> {
    let mut out = Vec::new();
    if golden.inputs != case.inputs {
        out.push(format!(
            "case {}: the golden inputs do not echo the manifest inputs",
            case.name
        ));
    }
    if golden.case != case.name {
        out.push(format!(
            "case {}: the golden names case {:?}, not this case",
            case.name, golden.case
        ));
    }
    if golden.expectation != case.expectation {
        out.push(format!(
            "case {}: the golden expectation {:?} does not echo the manifest",
            case.name, golden.expectation
        ));
    }
    if golden.deltas != case.deltas {
        out.push(format!(
            "case {}: the golden deltas do not echo the manifest deltas",
            case.name
        ));
    }
    out
}

/// The failures of the Lua oracle: every captured channel of the live
/// outcome must match the frozen expectation, naming the case.
#[must_use]
pub fn lua_failures(case_name: &str, live: &LuaOutcome, frozen: &LuaOutcome) -> Vec<String> {
    let mut out = Vec::new();
    if live.text != frozen.text {
        out.push(format!(
            "case {case_name}: lua text is {:?} but the golden froze {:?}",
            live.text, frozen.text
        ));
    }
    if live.structured != frozen.structured {
        out.push(format!(
            "case {case_name}: lua structured payload is {} but the golden froze {}",
            live.structured, frozen.structured
        ));
    }
    if live.is_error != frozen.is_error {
        out.push(format!(
            "case {case_name}: lua is_error is {} but the golden froze {}",
            live.is_error, frozen.is_error
        ));
    }
    if live.notifies != frozen.notifies {
        out.push(format!(
            "case {case_name}: lua notifies are {:?} but the golden froze {:?}",
            live.notifies, frozen.notifies
        ));
    }
    if live.logs != frozen.logs {
        out.push(format!(
            "case {case_name}: lua logs are {:?} but the golden froze {:?}",
            live.logs, frozen.logs
        ));
    }
    if live.messages != frozen.messages {
        out.push(format!(
            "case {case_name}: lua messages are {:?} but the golden froze {:?}",
            live.messages, frozen.messages
        ));
    }
    if live.session_ops != frozen.session_ops {
        out.push(format!(
            "case {case_name}: lua session operations are {:?} but the golden froze {:?}",
            live.session_ops, frozen.session_ops
        ));
    }
    if live.commands != frozen.commands {
        out.push(format!(
            "case {case_name}: lua command registrations drifted from the golden"
        ));
    }
    if live.keymap != frozen.keymap {
        out.push(format!(
            "case {case_name}: lua keymap captures drifted from the golden"
        ));
    }
    if live.hooks != frozen.hooks {
        out.push(format!(
            "case {case_name}: lua hook verdicts drifted from the golden"
        ));
    }
    out
}

/// The failures of the Stav side: the live proposals and every captured
/// surface must match the frozen expectation, naming the case.
#[must_use]
pub fn stav_failures(case_name: &str, live: &StavOutcome, frozen: &StavOutcome) -> Vec<String> {
    let mut out = Vec::new();
    if live.proposals != frozen.proposals {
        out.push(format!(
            "case {case_name}: stav proposals are {:?} but the golden froze {:?}",
            live.proposals, frozen.proposals
        ));
    }
    if !frozen.routes.is_empty() && live.routes != frozen.routes {
        out.push(format!(
            "case {case_name}: stav key routes drifted from the golden"
        ));
    }
    if !frozen.observations.is_empty() && live.observations != frozen.observations {
        out.push(format!(
            "case {case_name}: stav observations drifted from the golden"
        ));
    }
    if !frozen.resolved.is_empty() && live.resolved != frozen.resolved {
        out.push(format!(
            "case {case_name}: stav resolution drifted from the golden"
        ));
    }
    if live.refusals != frozen.refusals {
        out.push(format!(
            "case {case_name}: stav refusals are {:?} but the golden froze {:?}",
            live.refusals, frozen.refusals
        ));
    }
    if !frozen.view.is_empty() && live.view != frozen.view {
        out.push(format!(
            "case {case_name}: stav slash view drifted from the golden"
        ));
    }
    if !frozen.actions.is_empty() && live.actions != frozen.actions {
        out.push(format!(
            "case {case_name}: stav action view drifted from the golden"
        ));
    }
    if !frozen.bindings.is_empty() && live.bindings != frozen.bindings {
        out.push(format!(
            "case {case_name}: stav binding view drifted from the golden"
        ));
    }
    out
}

/// The paired relation over the two frozen expectations alone: the
/// coalesced Stav text carries the piece count in front and its body
/// equals the concatenation of the frozen Lua pieces, so the count is
/// preserved and no piece was lost or reordered.
#[must_use]
pub fn relation_failures(golden: &Golden) -> Vec<String> {
    let case = golden.case.as_str();
    let mut out = Vec::new();
    let Some(pieces) = golden
        .lua
        .structured
        .get("pieces")
        .and_then(serde_json::Value::as_array)
    else {
        out.push(format!(
            "case {case}: the frozen lua expectation carries no pieces list"
        ));
        return out;
    };
    if pieces.is_empty() {
        out.push(format!(
            "case {case}: the frozen lua expectation carries no pieces"
        ));
    }
    let mut concat = String::new();
    for piece in pieces {
        match piece.as_str() {
            Some(text) => concat.push_str(text),
            None => out.push(format!("case {case}: a frozen piece is not a string")),
        }
    }
    if golden.stav.proposals.is_empty() {
        out.push(format!(
            "case {case}: the frozen stav expectation carries no proposals"
        ));
    }
    for proposal in &golden.stav.proposals {
        let Some((count, body)) = proposal.split_once('|') else {
            out.push(format!(
                "case {case}: the coalesced text {proposal:?} carries no piece count"
            ));
            continue;
        };
        let Ok(stated) = count.parse::<usize>() else {
            out.push(format!(
                "case {case}: the coalesced text {proposal:?} carries a count that is not a number"
            ));
            continue;
        };
        if stated != pieces.len() {
            out.push(format!(
                "case {case}: the coalesced count {stated} does not preserve the frozen piece count",
            ));
        }
        if body != concat {
            out.push(format!(
                "case {case}: the coalesced text does not equal the concatenation of the frozen pieces",
            ));
        }
    }
    out
}

/// The shared expectation: every Stav proposal the live leg delivered
/// must equal the value the golden froze from the Lua leg.
#[must_use]
pub fn shared_failures(golden: &Golden, stav_live: &StavOutcome) -> Vec<String> {
    let case = golden.case.as_str();
    let Some(value) = golden
        .lua
        .structured
        .get("value")
        .and_then(serde_json::Value::as_str)
    else {
        return vec![format!(
            "case {case}: the frozen lua expectation carries no shared value"
        )];
    };
    if stav_live.proposals.is_empty() {
        return vec![format!("case {case}: the stav leg delivered no proposals")];
    }
    stav_live
        .proposals
        .iter()
        .filter(|proposal| proposal.as_str() != value)
        .map(|proposal| {
            format!(
                "case {case}: the stav proposal {proposal:?} does not equal the frozen lua value {value:?}"
            )
        })
        .collect()
}

/// The named relation a case pins, evaluated over the frozen
/// expectations and the manifest probes alone. Returns one message per
/// violated clause, each naming the case.
#[must_use]
pub fn relation_check(case: &Case, golden: &Golden) -> Vec<String> {
    match case.relation.as_str() {
        "" => Vec::new(),
        "commands-match-view" => commands_match_view(golden),
        "routes-match-keymap" => key_link_failures(case, golden),
        "hatch-keys-reach-zero-observers" => hatch_keys_reach_zero_observers(golden),
        "choice-refused-before-the-handler" => choice_refused_before_the_handler(golden),
        "alias-resolves-to-the-handler" => alias_resolves_to_the_handler(golden),
        "handler-failure-refused-both" => handler_failure_refused_both(golden),
        "verdicts-stop-at-the-first-consume" => verdicts_stop_at_the_first_consume(golden),
        "off-removes-exactly-its-own" => off_removes_exactly_its_own(case, golden),
        "a-late-or-slow-verdict-passes-through" => a_late_or_slow_verdict_passes_through(golden),
        "removal-refused-the-second-time" => removal_refused_the_second_time(golden),
        "replace-refused-in-layer" => replace_refused_in_layer(case, golden),
        "the-action-surface-is-pinned" => the_action_surface_is_pinned(golden),
        "the-default-layers-match" => the_default_layers_match(golden),
        other => vec![format!(
            "case {}: the manifest names the unknown relation {other}",
            case.name
        )],
    }
}

/// Pair the frozen Lua keymap answer of every probed key with the
/// frozen registry route of the same key, under the expectation the
/// manifest states for the probe.
#[must_use]
fn key_link_failures(case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = case.name.as_str();
    let mut out = Vec::new();
    if golden.lua.keymap.len() != golden.stav.routes.len() {
        out.push(format!(
            "case {case_name}: the frozen legs hold {} lua keymap rows and {} stav routes",
            golden.lua.keymap.len(),
            golden.stav.routes.len()
        ));
        return out;
    }
    for (index, probe) in case.keys.iter().enumerate() {
        let lua = &golden.lua.keymap[index];
        let route = &golden.stav.routes[index];
        if lua.get("lhs") != route.get("lhs") {
            out.push(format!(
                "case {case_name}: probe {} pairs lua lhs {:?} with stav lhs {:?}",
                probe.lhs,
                lua.get("lhs"),
                route.get("lhs")
            ));
            continue;
        }
        out.extend(probe_link_failures(case_name, probe, lua, route));
    }
    out
}

/// The failures one probed key produces under its expectation.
fn probe_link_failures(
    case_name: &str,
    probe: &crate::manifest::KeyProbe,
    lua: &serde_json::Value,
    route: &serde_json::Value,
) -> Vec<String> {
    let found = lua.get("found").and_then(serde_json::Value::as_bool);
    let lua_kind = lua
        .get("rhs")
        .and_then(|rhs| rhs.get("kind"))
        .and_then(serde_json::Value::as_str);
    let route_kind = route
        .get("route")
        .and_then(|route| route.get("kind"))
        .and_then(serde_json::Value::as_str);
    let same_kind = lua_kind.is_some_and(|kind| Some(kind) == route_kind);
    let mut out = Vec::new();
    match probe.expect.as_str() {
        "both" => {
            if found != Some(true) || !same_kind {
                out.push(format!(
                    "case {case_name}: probe {} expects both legs to answer with one kind, \
                     found {found:?}, lua kind {lua_kind:?}, stav kind {route_kind:?}",
                    probe.lhs
                ));
            }
        }
        "action" => {
            let name_equal = lua
                .get("rhs")
                .and_then(|rhs| rhs.get("name"))
                .zip(route.get("route").and_then(|r| r.get("name")))
                .is_some_and(|(a, b)| a == b);
            let count_equal = lua
                .get("rhs")
                .and_then(|rhs| rhs.get("count"))
                .zip(route.get("route").and_then(|r| r.get("count")))
                .is_some_and(|(a, b)| a == b);
            if lua_kind != Some("action")
                || route_kind != Some("action")
                || !name_equal
                || !count_equal
            {
                out.push(format!(
                    "case {case_name}: probe {} expects one action on both legs, \
                     lua kind {lua_kind:?}, stav kind {route_kind:?}",
                    probe.lhs
                ));
            }
        }
        "command" => {
            if lua_kind != Some("command") || route_kind != Some("command") {
                out.push(format!(
                    "case {case_name}: probe {} expects one command on both legs, \
                     lua kind {lua_kind:?}, stav kind {route_kind:?}",
                    probe.lhs
                ));
            }
        }
        "live" => {
            if found != Some(true) || route_kind.is_none_or(|kind| kind == "unbound") {
                out.push(format!(
                    "case {case_name}: probe {} expects both legs to answer, \
                     found {found:?}, stav kind {route_kind:?}",
                    probe.lhs
                ));
            }
        }
        "lua-only" => {
            if found != Some(true) || route_kind != Some("unbound") {
                out.push(format!(
                    "case {case_name}: probe {} expects only the lua keymap to answer, \
                     found {found:?}, stav kind {route_kind:?}",
                    probe.lhs
                ));
            }
        }
        "none" => {
            if found != Some(false) || route_kind != Some("unbound") {
                out.push(format!(
                    "case {case_name}: probe {} expects neither leg to answer, \
                     found {found:?}, stav kind {route_kind:?}",
                    probe.lhs
                ));
            }
        }
        other => out.push(format!(
            "case {case_name}: probe {} names the unknown expectation {other}",
            probe.lhs
        )),
    }
    out
}

/// The command declarations one leg froze, keyed by command name.
fn command_shapes(
    case_name: &str,
    rows: &[serde_json::Value],
    side: &str,
) -> Result<Vec<(String, serde_json::Value)>, Vec<String>> {
    let mut out = Vec::new();
    for row in rows {
        let Some(name) = row.get("name").and_then(serde_json::Value::as_str) else {
            return Err(vec![format!(
                "case {case_name}: a frozen {side} command row carries no name"
            )]);
        };
        out.push((name.to_owned(), row.clone()));
    }
    Ok(out)
}

/// Every command the Stav package declares must reach the Lua registry
/// with the same description, aliases and typed argument schema.
#[must_use]
fn commands_match_view(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let lua = match command_shapes(case_name, &golden.lua.commands, "lua") {
        Ok(map) => map,
        Err(failures) => return failures,
    };
    let mut out = Vec::new();
    if golden.stav.view.is_empty() {
        out.push(format!(
            "case {case_name}: the frozen stav view carries no commands"
        ));
    }
    for row in &golden.stav.view {
        let Some(id) = row.get("id").and_then(serde_json::Value::as_str) else {
            out.push(format!(
                "case {case_name}: a frozen stav view row carries no id"
            ));
            continue;
        };
        let Some((_, name)) = id.rsplit_once('.') else {
            out.push(format!(
                "case {case_name}: the stav id {id} is not qualified"
            ));
            continue;
        };
        let Some(lua_row) = lua
            .iter()
            .find(|(name_l, _)| name_l == name)
            .map(|(_, row)| row)
        else {
            out.push(format!(
                "case {case_name}: the lua registry holds no command {name}"
            ));
            continue;
        };
        for field in ["description", "aliases"] {
            if lua_row.get(field) != row.get(field) {
                out.push(format!(
                    "case {case_name}: command {name} disagrees on {field}: \
                     lua {:?}, stav {:?}",
                    lua_row.get(field),
                    row.get(field)
                ));
            }
        }
        match (lua_row.get("args"), row.get("args")) {
            (Some(lua_args), Some(stav_args)) => {
                if !args_match(lua_args, stav_args) {
                    out.push(format!(
                        "case {case_name}: command {name} declares different argument schemas: \
                         lua {lua_args}, stav {stav_args}"
                    ));
                }
            }
            (lua_args, stav_args) => out.push(format!(
                "case {case_name}: command {name} carries mismatched argument lists: \
                 lua {lua_args:?}, stav {stav_args:?}"
            )),
        }
    }
    out
}

/// Whether the frozen argument lists agree on name, kind, values and
/// optionality, order included. The stav side has no hint text, so a
/// hint only has to agree when the stav row carries one.
#[must_use]
fn args_match(lua_args: &serde_json::Value, stav_args: &serde_json::Value) -> bool {
    let (Some(lua_args), Some(stav_args)) = (lua_args.as_array(), stav_args.as_array()) else {
        return false;
    };
    if lua_args.len() != stav_args.len() {
        return false;
    }
    lua_args.iter().zip(stav_args.iter()).all(|(lua, stav)| {
        lua.get("name") == stav.get("name")
            && lua.get("kind") == stav.get("kind")
            && lua.get("values") == stav.get("values")
            && lua.get("optional") == stav.get("optional")
    })
}

/// The hatch keys warn on the Lua side, answer in the Lua keymap only,
/// never reach a single observer, and the plain key still runs on both
/// legs.
#[must_use]
fn hatch_keys_reach_zero_observers(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let warnings = golden
        .lua
        .logs
        .iter()
        .filter(|(_, message)| message.contains("never fires"))
        .count();
    if warnings != 2 {
        out.push(format!(
            "case {case_name}: the lua leg logged {warnings} hatch warnings, not 2"
        ));
    }
    out.extend(key_link_failures_hatch(golden));
    for row in &golden.stav.observations {
        let Some(key) = row.get("key").and_then(serde_json::Value::as_str) else {
            out.push(format!(
                "case {case_name}: a frozen stav observation carries no key"
            ));
            continue;
        };
        let observed = row
            .get("observed")
            .and_then(serde_json::Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let consumed_any = observed
            .iter()
            .any(|verdict| verdict.get("consumed") == Some(&serde_json::Value::Bool(true)));
        if key == "x" {
            if observed.is_empty() || !consumed_any {
                out.push(format!(
                    "case {case_name}: the delivered key x reached no consuming observer"
                ));
            }
        } else if !observed.is_empty() {
            out.push(format!(
                "case {case_name}: the undelivered key {key} reached observers: {observed:?}"
            ));
        }
    }
    let lua_events = golden
        .lua
        .hooks
        .iter()
        .filter(|row| row.get("key").is_some());
    for row in lua_events {
        let verdicts = row
            .get("verdicts")
            .and_then(serde_json::Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let Some(last) = verdicts.last() else {
            out.push(format!(
                "case {case_name}: the lua hooks hold no verdict for the delivered key"
            ));
            continue;
        };
        if last != &serde_json::Value::Bool(true) {
            out.push(format!(
                "case {case_name}: the lua consuming hook did not consume the delivered key: \
                 verdicts {verdicts:?}"
            ));
        }
    }
    out
}

/// The hatch probes themselves: the quit and interrupt keys answer in
/// the Lua keymap only.
#[must_use]
fn key_link_failures_hatch(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    for lua in &golden.lua.keymap {
        let lhs = lua
            .get("lhs")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let found = lua.get("found").and_then(serde_json::Value::as_bool);
        if found != Some(true) {
            out.push(format!(
                "case {case_name}: the hatch key {lhs} holds no lua mapping"
            ));
        }
    }
    for row in &golden.stav.routes {
        let kind = row
            .get("route")
            .and_then(|route| route.get("kind"))
            .and_then(serde_json::Value::as_str);
        if kind != Some("unbound") {
            out.push(format!(
                "case {case_name}: the registry answers a hatch key: {row}"
            ));
        }
    }
    out
}

/// The out-of-values argument is refused before any handler runs on
/// both legs: the registry refuses the typed resolution, the Lua
/// command reports an error naming the value, and no proposal reaches
/// the host.
#[must_use]
fn choice_refused_before_the_handler(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let refused = golden
        .stav
        .resolved
        .first()
        .and_then(|entry| entry.get("refused"))
        .and_then(serde_json::Value::as_str);
    if refused != Some("not-in-choices") {
        out.push(format!(
            "case {case_name}: the stav leg did not refuse the choice: {refused:?}"
        ));
    }
    if !golden.stav.proposals.is_empty() {
        out.push(format!(
            "case {case_name}: the refused command still delivered {:?}",
            golden.stav.proposals
        ));
    }
    if !golden.lua.is_error {
        out.push(format!(
            "case {case_name}: the lua leg reported no error for the refused choice"
        ));
    }
    if !golden.lua.text.contains("east") {
        out.push(format!(
            "case {case_name}: the lua refusal text does not name the value: {:?}",
            golden.lua.text
        ));
    }
    if !golden.lua.notifies.is_empty() {
        out.push(format!(
            "case {case_name}: the lua handler ran despite the refusal: {:?}",
            golden.lua.notifies
        ));
    }
    out
}

/// The alias resolves to the same handler the plain name serves, and
/// the delivered proposal equals the Lua command output.
#[must_use]
fn alias_resolves_to_the_handler(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let resolved = golden.stav.resolved.first();
    let id = resolved
        .and_then(|entry| entry.get("id"))
        .and_then(serde_json::Value::as_str);
    let Some(id) = id else {
        out.push(format!(
            "case {case_name}: the alias did not resolve: {resolved:?}"
        ));
        return out;
    };
    if id.rsplit('.').next() != Some("greet") {
        out.push(format!("case {case_name}: the alias resolved to {id}"));
    }
    if resolved
        .and_then(|entry| entry.get("input"))
        .and_then(serde_json::Value::as_str)
        != Some("name=sam")
    {
        out.push(format!(
            "case {case_name}: the alias input is not the serialized text argument: {resolved:?}"
        ));
    }
    if golden.stav.proposals.len() != 1 {
        out.push(format!(
            "case {case_name}: the aliased command delivered {:?}",
            golden.stav.proposals
        ));
    } else if golden.stav.proposals[0] != golden.lua.text {
        out.push(format!(
            "case {case_name}: the aliased proposal {:?} differs from the lua text {:?}",
            golden.stav.proposals[0], golden.lua.text
        ));
    }
    out
}

/// A handler that fails is refused on both legs: the Lua command
/// reports an error and the delivery reaches no proposal.
#[must_use]
fn handler_failure_refused_both(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if !golden.lua.is_error {
        out.push(format!(
            "case {case_name}: the lua leg reported no error for the failing handler"
        ));
    }
    if !golden.stav.proposals.is_empty() {
        out.push(format!(
            "case {case_name}: the failing handler still delivered {:?}",
            golden.stav.proposals
        ));
    }
    if !golden
        .stav
        .refusals
        .iter()
        .any(|code| code == "preview-call")
    {
        out.push(format!(
            "case {case_name}: the stav leg did not record the refused delivery: {:?}",
            golden.stav.refusals
        ));
    }
    out
}

/// Every delivered key stops at the first consuming verdict on both
/// legs: within one list of verdicts at most one consumes and a
/// consuming verdict is the last one seen.
#[must_use]
fn verdicts_stop_at_the_first_consume(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    for row in &golden.stav.observations {
        let key = row
            .get("key")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let observed = row
            .get("observed")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let consumed: Vec<bool> = observed
            .iter()
            .filter_map(|verdict| verdict.get("consumed").and_then(serde_json::Value::as_bool))
            .collect();
        let trues = consumed.iter().filter(|consumed| **consumed).count();
        if trues > 1 || (trues == 1 && consumed.last() != Some(&true)) {
            out.push(format!(
                "case {case_name}: the observers of key {key} did not stop at the first consume: \
                 consumed {consumed:?}"
            ));
        }
    }
    for row in &golden.lua.hooks {
        let Some(verdicts) = row.get("verdicts").and_then(serde_json::Value::as_array) else {
            continue;
        };
        let consumed: Vec<bool> = verdicts
            .iter()
            .filter_map(serde_json::Value::as_bool)
            .collect();
        let trues = consumed.iter().filter(|consumed| **consumed).count();
        if trues > 1 || (trues == 1 && consumed.last() != Some(&true)) {
            out.push(format!(
                "case {case_name}: the lua hooks did not stop at the first consume: \
                 verdicts {verdicts:?}"
            ));
        }
    }
    out
}

/// The `off` returned by one registration removes exactly its own
/// hook: one hook remains on the Lua side, and the reload removed the
/// package's own observer so only the surviving observer answers.
#[must_use]
fn off_removes_exactly_its_own(case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let remaining = golden
        .lua
        .hooks
        .iter()
        .find_map(|row| row.get("remaining").and_then(serde_json::Value::as_u64));
    if remaining != Some(1) {
        out.push(format!(
            "case {case_name}: the lua leg holds {remaining:?} hooks after the offs, not 1"
        ));
    }
    for row in &golden.lua.hooks {
        let Some(verdicts) = row.get("verdicts").and_then(serde_json::Value::as_array) else {
            continue;
        };
        let matches = verdicts.len() == 1 && verdicts[0] == serde_json::Value::Bool(true);
        if !matches {
            out.push(format!(
                "case {case_name}: the delivered key reached {verdicts:?}, not exactly the \
                 surviving hook"
            ));
        }
    }
    for row in &golden.stav.observations {
        let key = row
            .get("key")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let observed = row
            .get("observed")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let owner = serde_json::Value::String(case.owner.clone());
        let foreign = observed
            .iter()
            .any(|verdict| verdict.get("owner") != Some(&owner));
        if foreign {
            out.push(format!(
                "case {case_name}: the removed observer of key {key} still answers: {observed:?}"
            ));
        }
        if observed.len() != 1 {
            out.push(format!(
                "case {case_name}: the delivered key {key} reached {} observers, not exactly the \
                 surviving one",
                observed.len()
            ));
        }
    }
    out
}

/// A late or slow verdict passes the key through on both legs: the Lua
/// hook times out once with exactly one warning, and the observer with
/// an expired deadline consumes nothing.
#[must_use]
fn a_late_or_slow_verdict_passes_through(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let warnings = golden
        .lua
        .logs
        .iter()
        .filter(|(_, message)| message.contains("no verdict within"))
        .count();
    if warnings != 1 {
        out.push(format!(
            "case {case_name}: the lua leg warned {warnings} times about slow hooks, not once"
        ));
    }
    let mut saw_pass = false;
    for row in &golden.lua.hooks {
        let Some(verdicts) = row.get("verdicts").and_then(serde_json::Value::as_array) else {
            continue;
        };
        let consumed: Vec<bool> = verdicts
            .iter()
            .filter_map(serde_json::Value::as_bool)
            .collect();
        if consumed.contains(&true) {
            saw_pass = true;
        }
    }
    if !saw_pass {
        out.push(format!(
            "case {case_name}: no lua hook consumed the key it answered in time"
        ));
    }
    for row in &golden.stav.observations {
        let key = row
            .get("key")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let observed = row
            .get("observed")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let consumed = observed
            .iter()
            .any(|verdict| verdict.get("consumed") == Some(&serde_json::Value::Bool(true)));
        if consumed {
            out.push(format!(
                "case {case_name}: the late observer of key {key} still consumed the key"
            ));
        }
    }
    out
}

/// The removal must be refused the second time: the first merge
/// removes the binding, the second names a binding that no longer
/// exists, and neither leg answers the removed key afterwards.
#[must_use]
fn removal_refused_the_second_time(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if golden.stav.refusals != ["remove-missing"] {
        out.push(format!(
            "case {case_name}: the second merge was not refused: {:?}",
            golden.stav.refusals
        ));
    }
    let first = golden
        .lua
        .structured
        .get("first")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let second = golden
        .lua
        .structured
        .get("second")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if !first.is_empty() {
        out.push(format!(
            "case {case_name}: the first lua deletion failed: {first}"
        ));
    }
    if second.is_empty() || !second.contains("no mapping") {
        out.push(format!(
            "case {case_name}: the second lua deletion did not report a missing mapping: {second}"
        ));
    }
    for row in &golden.stav.routes {
        let kind = row
            .get("route")
            .and_then(|route| route.get("kind"))
            .and_then(serde_json::Value::as_str);
        if kind != Some("unbound") {
            out.push(format!(
                "case {case_name}: the registry still answers the removed key: {row}"
            ));
        }
    }
    out
}

/// Replacing a binding inside one layer is refused, while a later
/// layer replaces the same key silently.
#[must_use]
fn replace_refused_in_layer(case: &Case, golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    if !golden
        .stav
        .refusals
        .iter()
        .any(|code| code == "declaration-check")
    {
        out.push(format!(
            "case {case_name}: the double binding was not refused at declaration check: {:?}",
            golden.stav.refusals
        ));
    }
    let second = golden
        .lua
        .structured
        .get("notes")
        .and_then(|notes| notes.get("del_error"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if !second.contains("no mapping") {
        out.push(format!(
            "case {case_name}: the lua leg froze no refusal for the double delete: {second}"
        ));
    }
    out.extend(key_link_failures(case, golden));
    out
}

/// The action surface is pinned: the Lua action count equals the
/// registry action count, the surface is read-only from Lua, the
/// scroll action is a callable, and a plain action is not.
#[must_use]
fn the_action_surface_is_pinned(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let count = golden
        .lua
        .structured
        .get("count")
        .and_then(serde_json::Value::as_u64);
    if count != Some(golden.stav.actions.len() as u64) {
        out.push(format!(
            "case {case_name}: the lua action count {count:?} differs from the registry table \
             len {}",
            golden.stav.actions.len()
        ));
    }
    if golden.stav.actions.is_empty() {
        out.push(format!(
            "case {case_name}: the registry froze no action rows"
        ));
    }
    for field in ["readonly", "scroll_callable", "openhelp_not_callable"] {
        match golden.lua.structured.get(field) {
            Some(serde_json::Value::Bool(true)) => {}
            other => out.push(format!(
                "case {case_name}: the lua surface pin {field} froze as {other:?}"
            )),
        }
    }
    out
}

/// The built-in default layers agree: every embedded default the Lua
/// keymap holds exists in the registry with the same mode, lhs, action
/// and count, and every registry built-in default exists in the Lua
/// keymap. Each Lua default carries a description and a help group.
#[must_use]
fn the_default_layers_match(golden: &Golden) -> Vec<String> {
    let case_name = golden.case.as_str();
    let mut out = Vec::new();
    let mut lua_defaults = std::collections::BTreeMap::new();
    for row in &golden.lua.keymap {
        if row.get("owner").and_then(serde_json::Value::as_str) != Some("defaults") {
            continue;
        }
        let Some((mode, lhs, rhs)) = row_shape(row) else {
            out.push(format!(
                "case {case_name}: a frozen default lua row carries no shape: {row}"
            ));
            continue;
        };
        if row
            .get("desc")
            .and_then(serde_json::Value::as_str)
            .is_none_or(str::is_empty)
            || row
                .get("group")
                .and_then(serde_json::Value::as_str)
                .is_none_or(str::is_empty)
        {
            out.push(format!(
                "case {case_name}: the lua default {mode} {lhs} carries no description or group"
            ));
        }
        let action = rhs
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let count = rhs.get("count").cloned();
        lua_defaults.insert((mode, lhs), (action, count));
    }
    if lua_defaults.is_empty() {
        out.push(format!(
            "case {case_name}: the lua leg froze no default mappings"
        ));
    }
    let mut stav_defaults = std::collections::BTreeMap::new();
    for row in &golden.stav.bindings {
        if row.get("layer").and_then(serde_json::Value::as_u64) != Some(0) {
            continue;
        }
        let Some(mode) = row.get("mode").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let Some(lhs) = row.get("lhs").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let rhs = row.get("rhs").cloned().unwrap_or(serde_json::Value::Null);
        let action = rhs
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let count = rhs.get("count").cloned();
        stav_defaults.insert((mode.to_owned(), lhs.to_owned()), (action, count));
    }
    if stav_defaults.is_empty() {
        out.push(format!(
            "case {case_name}: the registry froze no built-in default bindings"
        ));
    }
    for (key, (action, count)) in &lua_defaults {
        match stav_defaults.get(key) {
            Some((stav_action, stav_count)) => {
                if action != stav_action || *count != *stav_count {
                    out.push(format!(
                        "case {case_name}: the default {} {} disagrees: \
                         lua {action:?} {count:?}, stav {stav_action:?} {stav_count:?}",
                        key.0, key.1
                    ));
                }
            }
            None => out.push(format!(
                "case {case_name}: the lua default {} {} holds no registry binding",
                key.0, key.1
            )),
        }
    }
    for key in stav_defaults.keys() {
        if !lua_defaults.contains_key(key) {
            out.push(format!(
                "case {case_name}: the registry default {} {} holds no lua mapping",
                key.0, key.1
            ));
        }
    }
    out
}

/// The (mode, lhs, rhs) shape of one frozen Lua keymap row.
#[must_use]
fn row_shape(row: &serde_json::Value) -> Option<(String, String, serde_json::Value)> {
    let mode = row.get("mode").and_then(serde_json::Value::as_str)?;
    let lhs = row.get("lhs").and_then(serde_json::Value::as_str)?;
    let rhs = row.get("rhs")?.clone();
    Some((mode.to_owned(), lhs.to_owned(), rhs))
}
