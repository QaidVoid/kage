//! What the text of a user message is. Besides what the user typed, kage
//! hands the model its own text as user messages: notes about a mode or a
//! goal, the reports and messages of agents, and the commands the user ran
//! with `!`. A client shows each of those as what it is, and a title or a
//! prompt list leaves them out.

use crate::agent_report::{AgentMail, AgentReport, AgentText, split_agent_text};
use crate::message::{COMPACTION_SUMMARY_PREFIX, ShellRun};

/// One part of the text of a user message.
#[derive(Debug, Clone, PartialEq)]
pub enum UserText {
    /// Words the user typed.
    Typed(String),
    /// Text kage wrote.
    Injected(Injected),
}

/// Text kage put in a user message for the model.
#[derive(Debug, Clone, PartialEq)]
pub enum Injected {
    /// A mode that was switched, a goal, or what became of a swarm.
    Note {
        /// The line that says it to the user.
        label: String,
        /// The instructions as the model reads them.
        text: String,
    },
    /// The report of an agent.
    Report(AgentReport),
    /// A message from another session.
    Mail(AgentMail),
    /// A command the user ran with `!`.
    Shell(ShellRun),
}

impl Injected {
    /// The text as the model reads it.
    #[must_use]
    pub fn to_text(&self) -> String {
        match self {
            Self::Note { text, .. } => text.clone(),
            Self::Report(report) => report.to_text(),
            Self::Mail(mail) => mail.to_text(),
            Self::Shell(run) => run.to_text(),
        }
    }
}

/// Splits the text of a user message into its parts: the words in front of
/// what agents sent, then what they sent, then the words between and after.
/// Text kage did not write comes back whole, even when it is empty.
#[must_use]
pub fn split(text: &str) -> Vec<UserText> {
    if let Some(run) = ShellRun::parse(text) {
        return vec![UserText::Injected(Injected::Shell(run))];
    }
    if let Some(label) = note_label(text) {
        let text = text.to_owned();
        return vec![UserText::Injected(Injected::Note { label, text })];
    }
    let Some(burst) = split_agent_text(text) else {
        return vec![UserText::Typed(text.to_owned())];
    };
    let typed = |words: &str| UserText::Typed(words.to_owned());
    let mut parts = Vec::new();
    parts.extend((!burst.words.is_empty()).then(|| typed(burst.words)));
    parts.extend(burst.parts.into_iter().map(|part| {
        UserText::Injected(match part {
            AgentText::Report(report) => Injected::Report(report),
            AgentText::Mail(mail) => Injected::Mail(mail),
        })
    }));
    parts.extend(burst.prose.into_iter().map(typed));
    parts
}

/// Whether the text of a user message holds words the user typed. The
/// summary a compaction leaves holds none.
#[must_use]
pub fn is_typed(text: &str) -> bool {
    !text.starts_with(COMPACTION_SUMMARY_PREFIX)
        && split(text)
            .iter()
            .any(|part| matches!(part, UserText::Typed(_)))
}

/// What a note kage adds to the conversation says, in one line, or `None`
/// when `text` is no such note.
fn note_label(text: &str) -> Option<String> {
    const TAGS: [(&str, &str); 5] = [
        ("[plan mode on]", "Plan mode is on."),
        ("[plan mode off]", "Plan mode is off."),
        ("[swarm mode on]", "Swarm mode is on."),
        ("[swarm mode off]", "Swarm mode is off."),
        ("[swarm resume]", "Resumed swarm members reported back"),
    ];
    let text = text.trim_start();
    if let Some((_, label)) = TAGS.iter().find(|(tag, _)| text.starts_with(tag)) {
        return Some((*label).to_owned());
    }
    let goal = text.strip_prefix("[goal]")?.trim_start();
    let first = |text: &str| {
        let sentence = text.split_inclusive(". ").next().unwrap_or(text);
        sentence.trim().to_owned()
    };
    Some(match goal.strip_prefix("Work toward this goal: ") {
        Some(set) => format!("Goal: {}", first(set)),
        None => format!("Goal check: {}", first(goal)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(text: &str) -> Option<String> {
        match split(text).pop() {
            Some(UserText::Injected(Injected::Note { label, .. })) => Some(label),
            _ => None,
        }
    }

    #[test]
    fn what_kage_wrote_is_told_from_what_the_user_typed() {
        assert_eq!(
            label("[swarm mode on] Split the work early.").as_deref(),
            Some("Swarm mode is on.")
        );
        assert_eq!(
            label("[goal] The goal is not met yet: tests pass. Keep working.").as_deref(),
            Some("Goal check: The goal is not met yet: tests pass.")
        );
        let report = "<agent name=\"general\" session=\"01ARZ3NDEKTSV4RRFFQ69G5FAV\" \
            state=\"completed\">\ndone\n</agent>";
        let run = ShellRun {
            command: "ls".to_owned(),
            exit_code: Some(0),
            output: "a.rs".to_owned(),
        };
        let summary = format!("{COMPACTION_SUMMARY_PREFIX}## Goal");
        for text in [report, &run.to_text(), &summary, "[plan mode on] Plan."] {
            assert!(!is_typed(text), "{text}");
        }
        for text in ["swarm mode on please", "say <agent name=\"x\"> inline", ""] {
            assert!(is_typed(text), "{text}");
        }

        let both = format!("stop after this\n\n{report}");
        assert!(is_typed(&both));
        let parts = split(&both);
        assert_eq!(parts[0], UserText::Typed("stop after this".to_owned()));
        assert!(
            matches!(&parts[1], UserText::Injected(part @ Injected::Report(_)) if part.to_text() == report)
        );
    }
}
