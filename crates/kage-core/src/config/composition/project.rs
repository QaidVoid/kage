//! Decide which parts of one checked, inert project snapshot can contribute
//! to settings. No prompt, file loading or trust store access takes place here.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{Config, Environment, Error, Fields, Layers, Resolved, fields};
use crate::config::TrustPart;
use crate::trust::{StandingTrust, standing_for};

/// Every captured project text by kind and relative path, including shadows.
/// Values are SHA-256 of the bytes. File names are private, not prompt labels.
pub type Files = BTreeMap<TrustPart, BTreeMap<PathBuf, [u8; 32]>>;

type Parts = BTreeMap<TrustPart, [u8; 32]>;

/// The exact nonstanding remainder accepted for one spelling of a workdir.
/// An in-memory record only. Legacy settings records are not interchangeable.
#[derive(Clone, Eq, PartialEq)]
pub struct Approval {
    key: PathBuf,
    parts: Parts,
}

/// Pending consent to this whole snapshot, including the state it replaces.
/// Unlike a stored approval this also binds safe data and standing parts.
#[derive(Eq, PartialEq)]
pub struct Challenge {
    current: Approval,
    previous: Option<Approval>,
    standing: StandingTrust,
    revision: [u8; 32],
    trusted: [u8; 32],
}

/// An answer from the native caller, never from a document.
#[derive(Clone, Copy, Default)]
pub enum Decision<'a> {
    /// Check standing and stored trust and prepare any remaining request.
    #[default]
    Inspect,
    /// Withhold all nonstanding project data. Do not modify any record.
    Decline,
    /// Compare a prior request against a fresh capture before accepting it.
    Accept(&'a Challenge),
}

/// Per-part redacted differences. Never quote values, names or file text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Change {
    /// Newly requested part.
    Added,
    /// A previously recorded part is no longer present.
    Removed,
    /// Setting, inherited meaning, file identity or bytes changed.
    Changed,
}

/// Resolution of the whole remaining request, not independent grants.
#[derive(Default)]
pub enum Status {
    /// The host excluded the project before capture.
    #[default]
    Excluded,
    /// No gated part remains after standing trust.
    Covered,
    /// The entire current remainder matches the previous approval.
    Reused,
    /// The nonstanding parts were withheld until a decision is made.
    Pending(Challenge),
    /// The user declined. Only safe data and standing trust apply.
    Declined,
    /// Consent matched the fresh snapshot. Nothing was persisted.
    Accepted(Approval),
}

/// A review result. Only fixed section names and change kinds are suitable
/// for display. No part authorizes reading a file again by path.
#[derive(Default)]
pub struct Report {
    /// The outcome and, if applicable, an opaque challenge or record.
    pub status: Status,
    /// Fixed explanation when a supplied project was excluded before capture.
    pub excluded_source: Option<&'static str>,
    /// Permanently user-only keys found in the project. Not a conversion
    /// receipt. Preserve restrictive enable lists in user policy or block
    /// conversion instead of treating their removal as approval.
    pub user_only: BTreeSet<&'static str>,
    /// Gated parts of this project already covered by user policy.
    pub standing: BTreeSet<TrustPart>,
    /// All withheld gated parts, including unchanged ones on a mismatch.
    pub withheld: BTreeSet<TrustPart>,
    /// Differences from the prior approval, excluding standing parts.
    pub changes: BTreeMap<TrustPart, Change>,
    /// Identities of the specific project texts admitted, never their contents.
    pub admitted_files: Files,
}

impl Report {
    /// Fixed labels and repair guidance for settings ignored even with trust.
    /// No authored value, file path or extension name appears in these notes.
    pub fn filtered_settings(&self) -> impl Iterator<Item = (&'static str, &'static str)> + '_ {
        self.user_only.iter().map(|&key| {
            let reason = match key {
                "sessions" => "Choose session grouping and directory selection in user settings.",
                "plugins.enabled" => {
                    "Keep any extension allowlist in user settings before converting this project."
                }
                "plugins.dir" | "plugins.registry" => "Choose extension sources in user settings.",
                "models" => "Configure model refresh in user settings.",
                "trust" => "Only user policy can grant standing project trust.",
                _ => "Only user settings can supply this option.",
            };
            (key, reason)
        })
    }
}

/// One composed projection. All layers and role restrictions were validated
/// before the native resolver sees this read-only view.
#[derive(Clone, Copy)]
pub struct FactRequest<'a> {
    /// Sparse, role-filtered project data admitted in this projection.
    pub project: &'a Fields,
    /// Native settings with the project data in this projection.
    pub effective: &'a Config,
    /// Native settings without any project data.
    pub trusted: &'a Config,
    /// Whether the host-only route is needed for environment comparison.
    pub compare_host: bool,
}

/// Opaque configured authority from the native consumers. No execution or
/// registration with a live host is authorized by these facts.
#[derive(Default)]
pub struct AuthorityFacts {
    /// One meaningful configured fingerprint per declared gated section.
    pub parts: BTreeMap<TrustPart, [u8; 32]>,
    /// The configured default comparison, when known. It never implies
    /// a host route is available. Unknown comparison is conservative.
    pub host_default: Option<[u8; 32]>,
}

/// An inert native authority resolver. Unavailable or incomplete facts must
/// be refused, including when standing policy or stored approval exists.
pub type ProjectFacts<'a> = dyn Fn(FactRequest<'_>) -> Result<AuthorityFacts, Error> + 'a;

/// Inputs from one trusted native capture. A partial scan must be an error
/// at the capture boundary, not represented as an empty collection.
pub struct Review<'a> {
    /// Selected absolute workdir. Its normalized spelling keys exact approvals.
    pub workdir: &'a Path,
    /// Identity of the selected roots, document revisions and command catalogs.
    pub revision: [u8; 32],
    /// Entire checked project document after binding extraction.
    pub project: Fields,
    /// Complete inventory from the same root.
    pub files: Files,
    /// Prior exact approval, if any.
    pub stored: Option<&'a Approval>,
    /// Host decision about the requested data.
    pub decision: Decision<'a>,
}

impl Review<'_> {
    /// Validate trusted settings independently, then evaluate without effects.
    /// The caller supplies only user and managed layers here. The project has
    /// its own checked input, never a flag on the ordinary safe-only resolver.
    ///
    /// # Errors
    ///
    /// Refuses incomplete input, malformed policy, invalid effective settings
    /// and stale consent. A failure supplies no settings or approval.
    pub fn resolve(
        mut self,
        layers: &Layers,
        environment: &Environment,
        builtin: &[&str],
        overridable: &[&str],
        authority: &ProjectFacts<'_>,
    ) -> Result<(Resolved, Report), Error> {
        if !layers.filtered_project.is_empty()
            || !self.workdir.is_absolute()
            || !self.workdir.is_dir()
        {
            return Err(Error::Incomplete);
        }
        let compose = |project: &Fields| layers.compose(project, environment, builtin, overridable);
        let (trusted, before_trusted) = compose(&layers.filtered_project)?;
        let standing = standing_for(self.workdir, &trusted.config.trust);
        let files = file_material(&self.files)?;
        let user_only = filter(&mut self.project)?;
        let (candidate, before_full) = compose(&self.project)?;
        let proposed = Context {
            project: &self.project,
            config: &candidate.config,
            trusted: &trusted.config,
        };
        let compare_host = !environment.0.is_empty();
        let proposed_facts = proposed.facts(authority, compare_host)?;
        let parts = material(&self.project, &proposed_facts, &files)?;
        let mut report = self.report(&parts, &standing, || {
            digest((
                &layers.user,
                &layers.managed,
                &environment.0,
                builtin,
                overridable,
            ))
        })?;
        let effective = admitted_config(&self.project, &report.withheld);
        let (mut resolved, before_filtered) = if matches!(effective, Cow::Borrowed(_)) {
            (candidate, None)
        } else {
            compose(&effective)?
        };
        let current = Context {
            project: &effective,
            config: &resolved.config,
            trusted: &trusted.config,
        };
        let actual_facts = if matches!(effective, Cow::Owned(_)) {
            current.facts(authority, compare_host)?
        } else {
            proposed_facts
        };
        if compare_host {
            let baseline = NoEnvironment {
                trusted: before_trusted.as_ref(),
                full: before_full.as_ref(),
                same_admission: if matches!(effective, Cow::Borrowed(_)) {
                    before_full.as_ref()
                } else {
                    before_filtered.as_ref()
                },
            };
            resolved.env_changes = self
                .differs_without_environment(
                    (&report, &standing),
                    &current,
                    (&actual_facts, authority),
                    &baseline,
                    &files,
                    |fields| {
                        layers
                            .compose(fields, &Environment::default(), builtin, overridable)
                            .map(|(resolved, _)| resolved.config)
                    },
                )
                .unwrap_or(true);
        }
        report.admitted_files = self
            .files
            .into_iter()
            .filter(|(kind, _)| !report.withheld.contains(kind))
            .collect();
        report.user_only = user_only;
        Ok((resolved, report))
    }

    fn report(
        &self,
        parts: &Parts,
        standing: &StandingTrust,
        trusted_digest: impl FnOnce() -> Result<[u8; 32], Error>,
    ) -> Result<Report, Error> {
        let key = self.workdir.components().collect::<PathBuf>();
        let previous = self.stored.filter(|prior| prior.key == key);
        let prior = previous
            .map(|record| nonstanding(&record.parts, standing))
            .unwrap_or_default();
        let requested = nonstanding(parts, standing);
        let challenge = || -> Result<Challenge, Error> {
            Ok(Challenge {
                current: Approval {
                    key: key.clone(),
                    parts: parts.clone(),
                },
                previous: previous.cloned(),
                standing: standing.clone(),
                revision: self.revision,
                trusted: trusted_digest()?,
            })
        };
        let status = match self.decision {
            Decision::Accept(shown) => {
                if requested.is_empty() || requested == prior || &challenge()? != shown {
                    return Err(Error::Stale);
                }
                Status::Accepted(Approval {
                    key,
                    parts: requested.clone(),
                })
            }
            _ if requested.is_empty() => Status::Covered,
            Decision::Decline => Status::Declined,
            Decision::Inspect if requested == prior => Status::Reused,
            Decision::Inspect => Status::Pending(challenge()?),
        };
        let withheld = if matches!(status, Status::Pending(_) | Status::Declined) {
            requested.keys().copied().collect()
        } else {
            BTreeSet::new()
        };
        Ok(Report {
            status,
            standing: parts
                .keys()
                .filter(|part| covered(standing, **part))
                .copied()
                .collect(),
            changes: differences(&prior, &requested),
            withheld,
            ..Report::default()
        })
    }

    /// Compare the effective projections after independently applying the
    /// same standing and exact-record rules. A valid current Accept supplies
    /// its actual record, not a new challenge or a grant in this hypothetical.
    fn differs_without_environment(
        &self,
        (report, current_standing): (&Report, &StandingTrust),
        current: &Context<'_>,
        (actual, authority): (&AuthorityFacts, &ProjectFacts<'_>),
        no_env: &NoEnvironment<'_>,
        files: &Parts,
        compose: impl FnOnce(&Fields) -> Result<Config, Error>,
    ) -> Result<bool, Error> {
        let trusted = no_env.trusted.ok_or(Error::Invalid)?;
        let full = no_env.full.ok_or(Error::Invalid)?;
        let before = Context {
            project: &self.project,
            config: full,
            trusted,
        };
        let before_standing;
        let standing = if current.trusted.trust == trusted.trust {
            current_standing
        } else {
            before_standing = standing_for(self.workdir, &trusted.trust);
            &before_standing
        };
        let before_facts = before.facts(authority, true)?;
        let requested = nonstanding(&material(before.project, &before_facts, files)?, standing);
        let record = match &report.status {
            Status::Accepted(record) => Some(record),
            _ => self
                .stored
                .filter(|prior| prior.key == self.workdir.components().collect::<PathBuf>()),
        };
        let reuse = !matches!(self.decision, Decision::Decline)
            && record.is_some_and(|prior| nonstanding(&prior.parts, standing) == requested);
        let withheld: BTreeSet<_> = if reuse {
            BTreeSet::new()
        } else {
            requested.into_keys().collect()
        };
        if files
            .keys()
            .any(|kind| report.withheld.contains(kind) != withheld.contains(kind))
        {
            return Ok(true);
        }
        let same_config_parts = GATED
            .iter()
            .all(|part| report.withheld.contains(part) == withheld.contains(part));
        let before_project = if same_config_parts {
            Cow::Borrowed(current.project)
        } else {
            admitted_config(&self.project, &withheld)
        };
        let filtered;
        let effective = if same_config_parts {
            no_env.same_admission.ok_or(Error::Invalid)?
        } else if matches!(before_project, Cow::Borrowed(_)) {
            full
        } else {
            filtered = compose(&before_project)?;
            &filtered
        };
        let baseline_facts = if GATED.iter().any(|part| withheld.contains(part)) {
            Context {
                project: &before_project,
                config: effective,
                trusted,
            }
            .facts(authority, true)?
        } else {
            before_facts
        };
        Ok(current.config != effective
            || actual
                .host_default
                .zip(baseline_facts.host_default)
                .is_none_or(|(a, b)| a != b))
    }
}

pub(super) struct Context<'a> {
    pub(super) project: &'a Fields,
    pub(super) config: &'a Config,
    pub(super) trusted: &'a Config,
}

impl Context<'_> {
    pub(super) fn facts(
        &self,
        authority: &ProjectFacts<'_>,
        compare_host: bool,
    ) -> Result<AuthorityFacts, Error> {
        let facts = authority(FactRequest {
            project: self.project,
            effective: self.config,
            trusted: self.trusted,
            compare_host,
        })?;
        if facts.parts.keys().any(|part| !GATED.contains(part))
            || GATED.iter().any(|part| {
                self.project.contains_key(part.as_str()) != facts.parts.contains_key(part)
            })
            || (!compare_host && facts.host_default.is_some())
        {
            return Err(Error::ProjectAuthority);
        }
        Ok(facts)
    }
}

/// Already-extracted valid configurations. Only a new filtered projection
/// needs another compose pass. A failed no-env validation remains unknown.
struct NoEnvironment<'a> {
    trusted: Option<&'a Config>,
    full: Option<&'a Config>,
    same_admission: Option<&'a Config>,
}

fn covered(standing: &StandingTrust, part: TrustPart) -> bool {
    standing.full || standing.parts.contains(&part)
}

fn nonstanding(parts: &Parts, standing: &StandingTrust) -> Parts {
    parts
        .iter()
        .filter(|(part, _)| !covered(standing, **part))
        .map(|(part, data)| (*part, *data))
        .collect()
}

#[cfg(target_os = "linux")]
pub(super) fn standing_config<'a>(
    project: &'a Fields,
    standing: &StandingTrust,
) -> Cow<'a, Fields> {
    let withheld = GATED
        .into_iter()
        .filter(|part| !covered(standing, *part))
        .collect();
    admitted_config(project, &withheld)
}

fn admitted_config<'a>(project: &'a Fields, withheld: &BTreeSet<TrustPart>) -> Cow<'a, Fields> {
    if GATED.iter().any(|part| withheld.contains(part)) {
        let mut filtered = project.clone();
        for part in GATED {
            if withheld.contains(&part) {
                filtered.remove(part.as_str());
            }
        }
        Cow::Owned(filtered)
    } else {
        Cow::Borrowed(project)
    }
}

fn differences(old: &Parts, new: &Parts) -> BTreeMap<TrustPart, Change> {
    old.keys()
        .chain(new.keys())
        .filter_map(|key| {
            let change = match (old.get(key), new.get(key)) {
                (None, Some(_)) => Change::Added,
                (Some(_), None) => Change::Removed,
                (Some(a), Some(b)) if a != b => Change::Changed,
                _ => return None,
            };
            Some((*key, change))
        })
        .collect()
}

const GATED: [TrustPart; 4] = [
    TrustPart::Mcp,
    TrustPart::Permissions,
    TrustPart::Tools,
    TrustPart::Shell,
];
const MEDIA: [&str; 4] = [
    "generate_image",
    "edit_image",
    "generate_music",
    "generate_speech",
];

/// Use the safe resolver's closed list for everything not explicitly gated.
/// Only fixed schema keys, not arbitrary document strings, enter the report.
pub(super) fn filter(project: &mut Fields) -> Result<BTreeSet<&'static str>, Error> {
    if project
        .get("permissions")
        .and_then(|table| table.get("extra_dirs"))
        .and_then(Value::as_array)
        .is_some_and(|dirs| !dirs.is_empty())
    {
        return Err(Error::ProjectExtraDirs);
    }
    let mut removed = BTreeSet::new();
    for key in ["providers", "acp", "trust", "models", "host", "sessions"] {
        if project.remove(key).is_some() {
            removed.insert(key);
        }
    }
    for (name, keys) in [
        (
            "plugins",
            &[
                ("enabled", "plugins.enabled"),
                ("registry", "plugins.registry"),
                ("dir", "plugins.dir"),
            ][..],
        ),
        (
            "keybindings",
            &[
                ("leader", "keybindings.leader"),
                ("timeoutlen", "keybindings.timeoutlen"),
            ][..],
        ),
    ] {
        if let Some(Value::Object(table)) = project.get_mut(name) {
            for (key, label) in keys {
                if table.remove(*key).is_some() {
                    removed.insert(*label);
                }
            }
            if table.is_empty() {
                project.remove(name);
            }
        }
    }
    if let Some(Value::Object(tools)) = project.get_mut("tools") {
        for key in MEDIA {
            if tools.remove(key).is_some() {
                removed.insert(key);
            }
        }
        if let Some(Value::Object(rename)) = tools.get_mut("rename") {
            rename.retain(|from, to| {
                let media = MEDIA.contains(&from.as_str())
                    || to.as_str().is_some_and(|s| MEDIA.contains(&s));
                if media {
                    removed.insert("tools.rename (media)");
                }
                !media
            });
            if rename.is_empty() {
                tools.remove("rename");
            }
        }
    }
    for part in GATED {
        if project
            .get(part.as_str())
            .and_then(Value::as_object)
            .is_some_and(Fields::is_empty)
        {
            project.remove(part.as_str());
        }
    }
    if project.iter().any(|(key, value)| {
        !GATED.iter().any(|part| key == part.as_str()) && !fields::safe_project(key, value)
    }) {
        return Err(Error::Project);
    }
    Ok(removed)
}

fn digest(input: impl Serialize) -> Result<[u8; 32], Error> {
    let mut value = serde_json::to_value(input).map_err(|_| Error::Invalid)?;
    value.sort_all_objects();
    Ok(Sha256::digest(serde_json::to_vec(&value).map_err(|_| Error::Invalid)?).into())
}

fn file_material(files: &Files) -> Result<Parts, Error> {
    let mut parts = Parts::new();
    for (part, entries) in files {
        if !matches!(
            part,
            TrustPart::Instructions | TrustPart::Agents | TrustPart::Skills
        ) || entries.is_empty()
        {
            return Err(Error::Incomplete);
        }
        let mut hash = Sha256::new();
        for (path, bytes) in entries {
            let path = path.as_os_str().as_encoded_bytes();
            hash.update((path.len() as u64).to_le_bytes());
            hash.update(path);
            hash.update(bytes);
        }
        parts.insert(*part, hash.finalize().into());
    }
    Ok(parts)
}

fn material(project: &Fields, facts: &AuthorityFacts, files: &Parts) -> Result<Parts, Error> {
    let mut parts = files.clone();
    for (part, authority) in &facts.parts {
        parts.insert(*part, digest((&project[part.as_str()], authority))?);
    }
    Ok(parts)
}
