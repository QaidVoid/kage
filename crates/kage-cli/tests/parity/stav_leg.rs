//! The Stav leg: the case package through the real Stav host. The
//! harness materializes the package under its owner name, inspects it,
//! prepares it against the descriptor's own requests, and runs the
//! entry command through a dispatcher with the delivery loop the
//! engine's scoped commands use.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use kage_core::SessionId;
use kage_plugin::typed_input::extension::dispatch::{Dispatcher, Request};
use kage_plugin::typed_input::extension::{ConsentV1, Prepared, Proposal, inspect};
use serde::{Deserialize, Serialize};

use crate::manifest::{self, Case};

/// How long one delivery wait may hold the host before the leg gives
/// up, matching the engine's scoped command window.
const WAIT: Duration = Duration::from_secs(20);

/// The outcome the Stav leg observed for one case.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct StavOutcome {
    /// Texts of the proposals the dispatcher delivered, in order.
    pub proposals: Vec<String>,
}

/// Run the Stav leg of `case`: materialize, inspect, prepare, bind and
/// deliver the entry command.
///
/// # Errors
///
/// Returns a case-named error for any materialization, check, dispatch
/// or delivery failure.
pub fn run_case(case: &Case) -> Result<StavOutcome, String> {
    let case_name = case.name.as_str();
    let dir = tempfile::tempdir().map_err(|e| format!("case {case_name}: tempdir: {e}"))?;
    let root = materialize(case, dir.path())?;
    let owner = case.owner.as_str();
    let (descriptor, revision) =
        inspect(&root, owner).map_err(|e| format!("case {case_name}: package inspect: {e}"))?;
    let grants: Vec<_> = descriptor.requests.iter().copied().collect();
    let consent = ConsentV1 {
        root: &root,
        owner,
        revision,
        grants: &grants,
    };
    let prepared = Prepared::new(&consent, &[])
        .map_err(|e| format!("case {case_name}: package prepare: {e}"))?;
    let mut host =
        Dispatcher::start().map_err(|e| format!("case {case_name}: dispatcher start: {e}"))?;
    host.install(vec![prepared])
        .map_err(|e| format!("case {case_name}: package install: {e}"))?;
    let binding = host
        .bind(SessionId::new())
        .map_err(|e| format!("case {case_name}: session bind: {e}"))?;
    let request = host
        .user_command(&binding, &case.stav_command, &manifest::hook_input(case))
        .map_err(|e| format!("case {case_name}: command offer: {e}"))?;
    let proposals = settle(&mut host, &request)
        .map_err(|e| format!("case {case_name}: command delivery: {e}"))?;
    Ok(StavOutcome {
        proposals: proposals
            .iter()
            .map(|proposal| proposal.text.clone())
            .collect(),
    })
}

/// Validate and deliver one finished request. The delivery fails with
/// the dispatcher wait code until the worker reports, so the loop
/// drains one completion per pass and retries; this mirrors the
/// delivery loop of the engine's scoped commands against the public
/// dispatcher API alone.
fn settle(host: &mut Dispatcher, request: &Request) -> Result<Vec<Proposal>, String> {
    let mut batch = Vec::new();
    loop {
        let delivered = host.deliver(request, |_session, proposals| {
            batch = proposals.to_vec();
        });
        match delivered {
            Ok(()) => return Ok(batch),
            Err(error) if error.code() == "dispatch-pending" => {
                let completion = host.wait(WAIT).map_err(|error| error.to_string())?;
                if completion.request.same(request) {
                    completion.result.map_err(|error| error.code().to_owned())?;
                }
            }
            Err(error) => return Err(error.code().to_owned()),
        }
    }
}

/// Copy the fixture package of `case` into a directory named after the
/// owner under `base`, preserving the relative layout, so the package
/// check sees an owner whose directory name it matches.
fn materialize(case: &Case, base: &Path) -> Result<PathBuf, String> {
    let root = base.join(&case.owner);
    copy_tree(&package_fixture_dir(case), &root)?;
    Ok(root)
}

/// Recursively copy every entry of `src` into `dst`.
fn copy_tree(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("copy {}: {e}", dst.display()))?;
    for entry in fs::read_dir(src).map_err(|e| format!("read {}: {e}", src.display()))? {
        let entry = entry.map_err(|e| format!("entry {}: {e}", src.display()))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_tree(&from, &to)?;
        } else {
            fs::copy(&from, &to).map_err(|e| format!("copy {}: {e}", from.display()))?;
        }
    }
    Ok(())
}

/// The package fixture directory the Stav leg materializes for `case`.
#[must_use]
fn package_fixture_dir(case: &Case) -> PathBuf {
    manifest::fixture_dir(case).join("stav")
}
