//! Project trust: the TUI prompt, the non-interactive warning and
//! `kage trust`.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use kage_acp::acp::{ProjectAsks, ProjectChange};
use kage_core::config::{Config, files};
use kage_core::trust::{self, StandingTrust, TrustChange, TrustSummary};

/// The change lines of a summary that differs from the approved
/// record, each followed by its unified diff, indented for the
/// prompt and the warning.
fn changes_text(changes: &[TrustChange]) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for change in changes {
        let _ = writeln!(out, "  - {}", change.line);
        if let Some(diff) = &change.diff {
            for line in diff.lines() {
                let _ = writeln!(out, "    {line}");
            }
        }
    }
    out
}

/// The line `kage trust` prints for a project a `trust.paths` entry
/// already fully trusts: which entry matched. Nothing is written.
fn paths_trust_message(workdir: &Path, standing: &StandingTrust) -> String {
    format!(
        "kage: {} is already trusted by trust.paths ({})",
        workdir.display(),
        standing.entries.join(", ")
    )
}

/// The line `kage trust` prints when `trust.parts` entries cover
/// some parts of the project: which parts and which entries matched.
/// The parts still waiting for trust follow in the normal flow.
fn parts_trust_message(standing: &StandingTrust) -> String {
    format!(
        "kage: trust.parts already cover {} here ({})",
        standing.part_list(),
        standing.entries.join(", ")
    )
}

/// The line `kage trust --revoke` prints when the trust comes from
/// the user config, which no command can revoke.
fn revoke_from_config_message(workdir: &Path, standing: &StandingTrust) -> String {
    if standing.full {
        format!(
            "kage: {} is trusted by trust.paths ({}); edit your user config to change it",
            workdir.display(),
            standing.entries.join(", ")
        )
    } else {
        format!(
            "kage: trust.parts cover {} here ({}); edit your user config to change it",
            standing.part_list(),
            standing.entries.join(", ")
        )
    }
}

/// Trusts the project at `workdir` with what `digest` names, if that is
/// still what it asks for, and returns what it asks for after that.
///
/// # Errors
///
/// When the trust store cannot be written.
pub(crate) fn approve(
    workdir: &Path,
    digest: Option<&str>,
) -> kage_core::Result<Option<ProjectAsks>> {
    let mut waiting = trust::untrusted_project(workdir);
    if let Some(shown) = waiting.take_if(|now| Some(now.digest.as_str()) == digest) {
        trust::trust_project(workdir, &shown)?;
        waiting = trust::untrusted_project(workdir);
    }
    Ok(waiting.map(|summary| ProjectAsks {
        items: summary.items,
        changes: summary
            .changes
            .into_iter()
            .map(|TrustChange { line, diff }| ProjectChange { line, diff })
            .collect(),
        digest: summary.digest,
    }))
}

/// Before the TUI starts, ask whether to trust `workdir`'s project
/// when it has untrusted settings or project files. Yes records
/// trust, and anything else runs with those settings and files ignored.
/// Without a terminal on stdin this only prints the warning.
pub(crate) fn confirm_project_trust(workdir: &Path) {
    if let Some(note) = unconverted(workdir) {
        eprintln!("kage: {note}");
    }
    let Some(summary) = trust::untrusted_project(workdir) else {
        return;
    };
    if !std::io::stdin().is_terminal() {
        eprintln!("{}", warning(workdir, &summary));
        return;
    }
    let mut err = std::io::stderr().lock();
    if summary.changes.is_empty() {
        let _ = writeln!(
            err,
            "kage: {} wants to enable settings you have not trusted:",
            summary.path.display()
        );
        for item in &summary.items {
            let _ = writeln!(err, "  - {item}");
        }
    } else {
        let _ = writeln!(
            err,
            "kage: {} has settings that changed since you trusted it:",
            summary.path.display()
        );
        let _ = write!(err, "{}", changes_text(&summary.changes));
    }
    let _ = write!(err, "Trust this project? [y/N] ");
    let _ = err.flush();
    drop(err);
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        eprintln!("kage: continuing without them. Run `kage trust` later to allow them.");
        return;
    }
    if let Err(e) = trust::trust_project(workdir, &summary) {
        eprintln!("kage: trust: {e}");
    }
}

/// Print one stderr line when `workdir`'s project has untrusted risky
/// settings or project files that this run ignores.
pub(crate) fn warn_if_untrusted(workdir: &Path) {
    warn_if_untrusted_with_log(workdir, &kage_plugin::default_host_log());
}

/// Says that the project at `workdir` still keeps its settings in a
/// `config.toml`, which kage ignores.
pub(crate) fn unconverted(workdir: &Path) -> Option<String> {
    files::check_migrated(&Config::project_path(workdir))
        .err()
        .map(|err| err.to_string())
}

/// Report ignored project settings through `sink`.
pub(crate) fn warn_if_untrusted_with_log(workdir: &Path, sink: &kage_plugin::SharedHostLog) {
    if let Some(note) = unconverted(workdir) {
        kage_core::sync::lock(sink).log(kage_plugin::LogLevel::Warn, &note);
    }
    if let Some(summary) = trust::untrusted_project(workdir) {
        kage_core::sync::lock(sink).log(
            kage_plugin::LogLevel::Warn,
            warning(workdir, &summary).trim_start_matches("kage: "),
        );
    }
}

fn warning(workdir: &Path, summary: &TrustSummary) -> String {
    let settings: Vec<&str> = summary
        .keys
        .iter()
        .filter(|key| !matches!(key.as_str(), "agents" | "skills" | "instructions"))
        .map(String::as_str)
        .collect();
    let mut parts = Vec::new();
    if !settings.is_empty() {
        parts.push(format!(
            ".kage/kage.config.stav settings ({})",
            settings.join(", ")
        ));
    }
    if !summary.agents.is_empty() {
        parts.push(format!("project agents ({})", summary.agents.join(", ")));
    }
    if !summary.skills.is_empty() {
        parts.push(format!("project skills ({})", summary.skills.join(", ")));
    }
    if !summary.instructions.is_empty() {
        parts.push(format!(
            "project instructions ({})",
            summary.instructions.join(", ")
        ));
    }
    let head = format!(
        "kage: ignoring untrusted {} in {}",
        parts.join(" and "),
        workdir.display()
    );
    if summary.changes.is_empty() {
        return format!("{head}. Run `kage trust` in that directory to allow them.");
    }
    format!(
        "{head}, changed since you trusted it:\n{}Run `kage trust` in that directory \
         to review the diff and allow them.",
        changes_text(&summary.changes)
    )
}

/// `kage trust [--revoke]` for the current directory.
pub(crate) fn run(revoke: bool) -> ExitCode {
    let workdir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let standing = trust::standing_trust(&workdir);
    if revoke {
        return match trust::revoke_project(&workdir) {
            Ok(removed) => {
                if standing.full || !standing.parts.is_empty() {
                    eprintln!("{}", revoke_from_config_message(&workdir, &standing));
                    if removed {
                        eprintln!("kage: removed the trust recorded for {}", workdir.display());
                    }
                    return ExitCode::SUCCESS;
                }
                if removed {
                    eprintln!("kage: revoked trust for {}", workdir.display());
                } else {
                    eprintln!("kage: {} was not trusted", workdir.display());
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("kage: trust: {e}");
                ExitCode::from(1)
            }
        };
    }
    if standing.full {
        eprintln!("{}", paths_trust_message(&workdir, &standing));
        return ExitCode::SUCCESS;
    }
    if !standing.parts.is_empty() {
        eprintln!("{}", parts_trust_message(&standing));
    }
    let Some(presented) = trust::untrusted_project(&workdir) else {
        eprintln!(
            "kage: {} has no settings waiting for trust and no agents, skills or instructions to trust",
            workdir.join(".kage").display()
        );
        return ExitCode::SUCCESS;
    };
    if !presented.changes.is_empty() {
        eprintln!(
            "kage: {} changed since you trusted it:",
            presented.path.display()
        );
        eprint!("{}", changes_text(&presented.changes));
    }
    match trust::trust_project(&workdir, &presented) {
        Ok(Some(summary)) => {
            eprintln!("kage: trusted {}:", summary.path.display());
            for item in &summary.items {
                eprintln!("  - {item}");
            }
            ExitCode::SUCCESS
        }
        Ok(None) => {
            eprintln!("kage: nothing left to trust in {}", workdir.display());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("kage: trust: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(keys: &[&str], agents: &[&str], skills: &[&str]) -> TrustSummary {
        TrustSummary {
            path: PathBuf::from("/p/.kage"),
            keys: keys.iter().map(|key| (*key).to_owned()).collect(),
            items: Vec::new(),
            agents: agents.iter().map(|a| (*a).to_owned()).collect(),
            skills: skills.iter().map(|s| (*s).to_owned()).collect(),
            instructions: Vec::new(),
            digest: String::new(),
            changes: Vec::new(),
        }
    }

    fn standing(
        full: bool,
        parts: &[kage_core::config::TrustPart],
        entries: &[&str],
    ) -> StandingTrust {
        StandingTrust {
            full,
            parts: parts.iter().copied().collect(),
            entries: entries.iter().map(|e| (*e).to_owned()).collect(),
        }
    }

    #[test]
    fn trust_in_a_path_trusted_project_says_so_without_writing() {
        let dir = Path::new("/dev/project");
        let standing = standing(true, &[], &["~/dev", "~/other"]);
        assert_eq!(
            paths_trust_message(dir, &standing),
            "kage: /dev/project is already trusted by trust.paths (~/dev, ~/other)"
        );
    }

    #[test]
    fn trust_lists_the_parts_the_config_covers() {
        let standing = standing(
            false,
            &[
                kage_core::config::TrustPart::Instructions,
                kage_core::config::TrustPart::Skills,
            ],
            &["~/work/client"],
        );
        assert_eq!(
            parts_trust_message(&standing),
            "kage: trust.parts already cover instructions, skills here (~/work/client)"
        );
    }

    #[test]
    fn revoke_in_a_config_trusted_project_points_at_the_config() {
        let dir = Path::new("/dev/project");
        let full = standing(true, &[], &["~/dev"]);
        assert_eq!(
            revoke_from_config_message(dir, &full),
            "kage: /dev/project is trusted by trust.paths (~/dev); \
             edit your user config to change it"
        );
        let parts = standing(false, &[kage_core::config::TrustPart::Instructions], &["/"]);
        assert_eq!(
            revoke_from_config_message(dir, &parts),
            "kage: trust.parts cover instructions here (/); \
             edit your user config to change it"
        );
    }

    #[test]
    fn warning_names_settings_and_agents() {
        let dir = Path::new("/p");
        assert_eq!(
            warning(
                dir,
                &summary(&["mcp", "agents"], &["reviewer", "auditor"], &[])
            ),
            "kage: ignoring untrusted .kage/kage.config.stav settings (mcp) and project agents \
             (reviewer, auditor) in /p. Run `kage trust` in that directory to allow them."
        );
        assert_eq!(
            warning(dir, &summary(&["agents"], &["reviewer"], &[])),
            "kage: ignoring untrusted project agents (reviewer) in /p. \
             Run `kage trust` in that directory to allow them."
        );
        assert_eq!(
            warning(dir, &summary(&["skills"], &[], &["helper"])),
            "kage: ignoring untrusted project skills (helper) in /p. \
             Run `kage trust` in that directory to allow them."
        );
    }

    #[test]
    fn warning_names_instruction_files_not_config_settings() {
        let mut summary = summary(&["instructions"], &[], &[]);
        summary.instructions = vec![".kage/AGENTS.md".to_owned(), ".agents/AGENTS.md".to_owned()];
        assert_eq!(
            warning(Path::new("/p"), &summary),
            "kage: ignoring untrusted project instructions (.kage/AGENTS.md, .agents/AGENTS.md) \
             in /p. Run `kage trust` in that directory to allow them."
        );
        summary.changes.push(TrustChange {
            line: "project instructions `.agents/AGENTS.md` content changed".to_owned(),
            diff: Some("--- approved\n+++ current\n-old\n+new".to_owned()),
        });
        let warning = warning(Path::new("/p"), &summary);
        assert!(warning.contains("project instructions `.agents/AGENTS.md` content changed"));
        assert!(warning.contains("    -old\n    +new"));
        assert!(!warning.contains("kage.config.stav"));
    }

    /// A summary whose project was trusted before and has changed,
    /// with one config change and one file change with a diff.
    fn changed_summary() -> TrustSummary {
        TrustSummary {
            path: PathBuf::from("/p/.kage"),
            keys: vec!["mcp".to_owned(), "skills".to_owned()],
            items: Vec::new(),
            agents: Vec::new(),
            skills: vec!["helper".to_owned()],
            instructions: Vec::new(),
            digest: String::new(),
            changes: vec![
                TrustChange {
                    line: "mcp.servers.evil.command changed: \"sh\" -> \"curl\"".to_owned(),
                    diff: None,
                },
                TrustChange {
                    line: "project skill `helper` content changed".to_owned(),
                    diff: Some(
                        "--- approved\n+++ current\n@@ -1,1 +1,1 @@\n-Do the thing.\n+Do the task."
                            .to_owned(),
                    ),
                },
            ],
        }
    }

    #[test]
    fn warning_lists_what_changed_since_trust_with_the_diff() {
        let dir = Path::new("/p");
        assert_eq!(
            warning(dir, &changed_summary()),
            "kage: ignoring untrusted .kage/kage.config.stav settings (mcp) and project skills \
             (helper) in /p, changed since you trusted it:\n  \
             - mcp.servers.evil.command changed: \"sh\" -> \"curl\"\n  \
             - project skill `helper` content changed\n    --- approved\n    +++ current\n    \
             @@ -1,1 +1,1 @@\n    -Do the thing.\n    +Do the task.\n\
             Run `kage trust` in that directory to review the diff and allow them."
        );
    }
}
