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
    out
}

/// The failures of the Stav side: the live proposals must match the
/// frozen expectation, naming the case.
#[must_use]
pub fn stav_failures(case_name: &str, live: &StavOutcome, frozen: &StavOutcome) -> Vec<String> {
    (live.proposals != frozen.proposals)
        .then(|| {
            format!(
                "case {case_name}: stav proposals are {:?} but the golden froze {:?}",
                live.proposals, frozen.proposals
            )
        })
        .into_iter()
        .collect()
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
