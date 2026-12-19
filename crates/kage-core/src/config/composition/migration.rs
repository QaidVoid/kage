//! Inert comparisons of the legacy and candidate settings. No trust store,
//! service construction or extension loading. Standing trust uses the same
//! directory canonicalization and home expansion as native project review.

use std::path::Path;

use figment::Figment;
use figment::providers::{Format, Serialized, Toml};

use super::{Config, Environment, Error, Fields, Layers, fields, project, retain_disabled};
use crate::trust::{StandingTrust, project_table_from, retain_trusted, standing_for};

/// Redacted effective differences for one environment. Each list contains
/// fixed section names only. Even the fully approved comparison grants nothing.
#[derive(Debug, Eq, PartialEq)]
pub struct Differences {
    /// Without a project layer.
    pub user: Vec<&'static str>,
    /// With only the safe project settings.
    pub safe: Vec<&'static str>,
    /// With only the parts covered by the proposed standing trust policy
    /// at the original project location. No previous approvals are used.
    pub standing: Vec<&'static str>,
    /// If all permitted project parts were approved independently.
    pub approved: Vec<&'static str>,
}

/// Compare sparse settings after conversion and round-trip validation.
/// Supply empty user text for an absent source and pair any project text
/// with the original selected directory. Compare safe, standing and fully
/// approved projections after validating configured native routes. Matching
/// standing trust consults path metadata only. No approval store is accessed.
///
/// # Errors
///
/// Refuses invalid settings, an invalid legacy baseline or a candidate that
/// still contains disallowed project data. Returns no source values.
pub fn compare(
    user: &str,
    project_input: Option<(&Path, &str)>,
    candidate: &Layers,
    env: &Environment,
    builtin: &[&str],
    overridable: &[&str],
    authority: &project::ProjectFacts<'_>,
) -> Result<Differences, Error> {
    let project_text = project_input.map_or("", |(_, text)| text);
    let (mut old, _) = project_table_from(project_text).ok_or(Error::Invalid)?;
    let mut proposed = candidate.filtered_project.clone();
    if !candidate.managed.is_empty() || !project::filter(&mut proposed)?.is_empty() {
        return Err(Error::Project);
    }
    let base = Figment::from(Serialized::defaults(Config::default())).merge(Toml::string(user));
    let disabled = base
        .extract::<Config>()
        .map_err(|_| Error::Invalid)?
        .plugins
        .disabled;
    let trusted = candidate
        .compose(&Fields::new(), env, builtin, overridable)?
        .0
        .config;
    let diff = |legacy: &toml::Table, project: &Fields| {
        let text = toml::to_string(legacy).map_err(|_| Error::Invalid)?;
        let mut before: Config = base
            .clone()
            .merge(Toml::string(&text))
            .merge(Serialized::defaults(&env.0))
            .extract()
            .map_err(|_| Error::Invalid)?;
        for name in &disabled {
            retain_disabled(&mut before, name);
        }
        before.validate().map_err(|_| Error::Validation)?;
        let after = candidate
            .compose(project, env, builtin, overridable)?
            .0
            .config;
        if !project.is_empty() {
            project::Context {
                project,
                config: &after,
                trusted: &trusted,
            }
            .facts(authority, !env.0.is_empty())?;
        }
        if after
            .permissions
            .extra_dirs
            .iter()
            .any(|path| !before.permissions.extra_dirs.contains(path))
        {
            return Err(Error::ProjectExtraDirs);
        }
        if !before.plugins.enabled.is_empty()
            && (after.plugins.enabled.is_empty()
                || after
                    .plugins
                    .enabled
                    .iter()
                    .any(|n| !before.plugins.enabled.contains(n)))
        {
            return Err(Error::Restriction(super::Origin::Project));
        }
        Ok(changed(&before, &after))
    };
    let approved = diff(&old, &proposed)?;
    let standing = if let Some((workdir, _)) = project_input {
        let policy = standing_for(workdir, &trusted.trust);
        if policy.full {
            approved.clone()
        } else {
            let mut legacy = old.clone();
            retain_trusted(&mut legacy, &policy);
            let admitted = project::standing_config(&proposed, &policy);
            diff(&legacy, &admitted)?
        }
    } else {
        approved.clone()
    };
    retain_trusted(&mut old, &StandingTrust::default());
    proposed.retain(|k, v| fields::safe_project(k, v));
    Ok(Differences {
        user: diff(&toml::Table::new(), &Fields::new())?,
        safe: diff(&old, &proposed)?,
        standing,
        approved,
    })
}

fn changed(before: &Config, after: &Config) -> Vec<&'static str> {
    let mut changes = Vec::new();
    macro_rules! section {
        ($key:literal,$member:ident) => {
            if before.$member != after.$member {
                changes.push($key);
            }
        };
    }
    section!("provider", provider);
    section!("ui", ui);
    section!("plugins", plugins);
    section!("keybindings", keybindings);
    section!("loop", loop_settings);
    section!("agents", agents);
    section!("acp", acp);
    section!("mcp", mcp);
    section!("providers", providers);
    section!("permissions", permissions);
    section!("shell", shell);
    section!("tools", tools);
    section!("trust", trust);
    section!("host", host);
    section!("sessions", sessions);
    section!("models", models);
    changes
}
