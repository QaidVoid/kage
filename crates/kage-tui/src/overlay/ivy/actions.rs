//! Action menu and per-kind action tables for the completion panel.
//!
//! Every candidate kind has a default action and a small set of
//! secondary actions. The menu shows the table for the selected
//! candidate; the first row is the default that Enter runs.

use super::model::{ActionId, ActionSpec, Candidate, CandidateKind};

/// An action a panel can ask the host to perform.
#[repr(u64)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    /// Accept the candidate and close the panel.
    Accept = 1,
    /// Open the candidate file.
    OpenFile = 2,
    /// Insert only the file name.
    InsertBasename = 3,
    /// Copy the candidate path to the clipboard.
    CopyPath = 4,
    /// Reveal the candidate in the file manager.
    RevealFile = 5,
    /// Resume the candidate session.
    ResumeSession = 6,
    /// Fork the current session.
    ForkSession = 7,
    /// Copy the candidate session id.
    CopySessionId = 8,
    /// Delete the candidate session.
    DeleteSession = 9,
    /// Focus the candidate transcript block.
    FocusJump = 10,
    /// Copy the candidate block text.
    CopyBlockText = 11,
    /// Restart or log in to the candidate server.
    RestartMcp = 12,
    /// Show the candidate server status.
    ShowMcpStatus = 13,
    /// Copy the candidate server name.
    CopyServerName = 14,
    /// Switch to the candidate model.
    SwitchModel = 15,
    /// Show the candidate model details.
    ShowModel = 16,
    /// Set the candidate mode.
    SetMode = 17,
    /// Show the candidate mode description.
    ShowMode = 18,
    /// Set the candidate permission.
    SetPermission = 19,
    /// Show what the candidate permission allows.
    ShowPermission = 20,
    /// Run the candidate command.
    RunCommand = 21,
    /// Insert the candidate command text.
    InsertCommand = 22,
    /// Open the candidate agent session.
    OpenAgent = 23,
    /// Stop the candidate agent.
    StopAgent = 24,
    /// Copy the candidate agent id.
    CopyAgentId = 25,
    /// Drop the candidate prompt and everything after it.
    RewindEntry = 26,
    /// Show the candidate entry preview.
    ShowEntry = 27,
    /// Stop every live agent of the session.
    StopAllAgents = 28,
    /// Switch to the candidate theme and save it.
    SetTheme = 29,
    /// Put the candidate prompt in the editor.
    UsePrompt = 30,
    /// Rewind as the row says.
    ChooseRewind = 31,
}

impl Action {
    /// Stable identifier used by [`ActionSpec`].
    #[must_use]
    pub fn id(self) -> ActionId {
        ActionId(self as u64)
    }

    /// Resolve an identifier back to an action.
    #[must_use]
    pub fn from_id(id: u64) -> Option<Self> {
        Some(match id {
            1 => Self::Accept,
            2 => Self::OpenFile,
            3 => Self::InsertBasename,
            4 => Self::CopyPath,
            5 => Self::RevealFile,
            6 => Self::ResumeSession,
            7 => Self::ForkSession,
            8 => Self::CopySessionId,
            9 => Self::DeleteSession,
            10 => Self::FocusJump,
            11 => Self::CopyBlockText,
            12 => Self::RestartMcp,
            13 => Self::ShowMcpStatus,
            14 => Self::CopyServerName,
            15 => Self::SwitchModel,
            16 => Self::ShowModel,
            17 => Self::SetMode,
            18 => Self::ShowMode,
            19 => Self::SetPermission,
            20 => Self::ShowPermission,
            21 => Self::RunCommand,
            22 => Self::InsertCommand,
            23 => Self::OpenAgent,
            24 => Self::StopAgent,
            25 => Self::CopyAgentId,
            26 => Self::RewindEntry,
            27 => Self::ShowEntry,
            28 => Self::StopAllAgents,
            29 => Self::SetTheme,
            30 => Self::UsePrompt,
            31 => Self::ChooseRewind,
            _ => return None,
        })
    }

    /// Text shown when the action is offered.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Accept => "Insert path",
            Self::OpenFile => "Open",
            Self::InsertBasename => "Insert basename",
            Self::CopyPath => "Copy path",
            Self::RevealFile => "Reveal in file manager",
            Self::ResumeSession => "Resume session",
            Self::ForkSession => "Fork",
            Self::CopySessionId | Self::CopyAgentId => "Copy id",
            Self::DeleteSession => "Delete",
            Self::FocusJump => "Focus block",
            Self::UsePrompt => "Edit prompt",
            Self::CopyBlockText => "Copy block text",
            Self::RestartMcp => "Restart or log in",
            Self::ShowMcpStatus => "Show status",
            Self::CopyServerName => "Copy server name",
            Self::SwitchModel => "Switch model",
            Self::ShowModel => "Show provider and context window",
            Self::SetMode => "Set mode",
            Self::ShowMode => "Show mode description",
            Self::SetPermission => "Set permission",
            Self::ShowPermission => "Show what the mode allows",
            Self::RunCommand => "Run command",
            Self::InsertCommand => "Insert command text",
            Self::OpenAgent => "Open agent session",
            Self::StopAgent => "Stop agent",
            Self::RewindEntry => "Rewind before prompt",
            Self::ChooseRewind => "Rewind",
            Self::ShowEntry => "Show entry preview",
            Self::StopAllAgents => "Stop every live agent",
            Self::SetTheme => "Use theme",
        }
    }

    /// The key that runs the action on the selected row of a keyed
    /// list, see [`super::IvyPanel::set_keyed`].
    #[must_use]
    pub fn key(self) -> Option<char> {
        match self {
            Self::StopAgent => Some('x'),
            Self::StopAllAgents => Some('X'),
            Self::CopyAgentId => Some('y'),
            _ => None,
        }
    }

    /// Whether running the action changes durable state and must be
    /// confirmed first.
    #[must_use]
    pub fn is_destructive(self) -> bool {
        matches!(
            self,
            Self::DeleteSession | Self::StopAgent | Self::StopAllAgents
        )
    }
}

fn spec(action: Action, label: &str) -> ActionSpec {
    ActionSpec {
        id: action.id(),
        label: label.to_owned(),
        key: action.key(),
        enabled: true,
    }
}

fn disabled_spec(action: Action, label: &str) -> ActionSpec {
    ActionSpec {
        enabled: false,
        ..spec(action, label)
    }
}

/// The default action for `kind`.
#[must_use]
pub fn default_action(kind: CandidateKind) -> Action {
    match kind {
        CandidateKind::ExactFile | CandidateKind::File | CandidateKind::Usage => Action::Accept,
        CandidateKind::Session => Action::ResumeSession,
        CandidateKind::Jump => Action::FocusJump,
        CandidateKind::Mcp => Action::RestartMcp,
        CandidateKind::Model => Action::SwitchModel,
        CandidateKind::Mode => Action::SetMode,
        CandidateKind::Permission => Action::SetPermission,
        CandidateKind::Theme => Action::SetTheme,
        CandidateKind::Command => Action::RunCommand,
        CandidateKind::Agent => Action::OpenAgent,
        CandidateKind::Rewind => Action::RewindEntry,
        CandidateKind::RewindChoice => Action::ChooseRewind,
        CandidateKind::History => Action::UsePrompt,
    }
}

/// The full action table for `kind`, default first.
#[must_use]
pub fn actions_for(kind: CandidateKind) -> Vec<ActionSpec> {
    let default = default_action(kind);
    let mut actions = vec![spec(default, default.label())];
    let secondary: &[(Action, &str)] = match kind {
        CandidateKind::ExactFile | CandidateKind::File => &[
            (Action::OpenFile, "Open"),
            (Action::InsertBasename, "Insert basename"),
            (Action::CopyPath, "Copy path"),
            (Action::RevealFile, "Reveal in file manager"),
        ],
        CandidateKind::Session => &[
            (Action::ForkSession, "Fork"),
            (Action::OpenAgent, "Open in new agent"),
            (Action::CopySessionId, "Copy id"),
            (Action::DeleteSession, "Delete"),
        ],
        CandidateKind::Jump => &[(Action::CopyBlockText, "Copy block text")],
        CandidateKind::Mcp => &[
            (Action::ShowMcpStatus, "Show status"),
            (Action::CopyServerName, "Copy server name"),
        ],
        CandidateKind::Model => &[(Action::ShowModel, "Show provider and context window")],
        CandidateKind::Mode => &[(Action::ShowMode, "Show mode description")],
        CandidateKind::Permission => &[(Action::ShowPermission, "Show what the mode allows")],
        CandidateKind::Command => &[(Action::InsertCommand, "Insert command text")],
        CandidateKind::Agent => &[
            (Action::StopAgent, "Stop agent"),
            (Action::StopAllAgents, "Stop every live agent"),
            (Action::CopyAgentId, "Copy id"),
        ],
        CandidateKind::Rewind => &[(Action::ShowEntry, "Show entry preview")],
        CandidateKind::Usage
        | CandidateKind::Theme
        | CandidateKind::History
        | CandidateKind::RewindChoice => &[],
    };
    actions.extend(secondary.iter().map(|(action, label)| {
        if kind == CandidateKind::Session && *action == Action::OpenAgent {
            disabled_spec(*action, label)
        } else {
            spec(*action, label)
        }
    }));
    actions
}

/// The actions offered for one candidate.
///
/// The candidate's own table wins when it has one. A disabled
/// candidate keeps its rows visible but every row refuses to run.
#[must_use]
pub fn actions_for_candidate(candidate: &Candidate) -> Vec<ActionSpec> {
    let mut actions = if candidate.actions.is_empty() {
        actions_for(candidate.kind)
    } else {
        candidate.actions.clone()
    };
    if candidate.disabled.is_some() {
        for action in &mut actions {
            action.enabled = false;
        }
    }
    actions
}

/// State of the open action menu.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActionMenu {
    candidate: Candidate,
    actions: Vec<ActionSpec>,
    selected: usize,
}

impl ActionMenu {
    /// Build a menu for `candidate`, or `None` when it offers no
    /// actions at all.
    #[must_use]
    pub fn new(candidate: &Candidate) -> Option<Self> {
        let actions = actions_for_candidate(candidate);
        if actions.is_empty() {
            return None;
        }
        Some(Self {
            candidate: candidate.clone(),
            actions,
            selected: 0,
        })
    }

    /// The candidate the menu belongs to.
    #[must_use]
    pub fn candidate(&self) -> &Candidate {
        &self.candidate
    }

    /// The action rows, default first.
    #[must_use]
    pub fn actions(&self) -> &[ActionSpec] {
        &self.actions
    }

    /// The highlighted row.
    #[must_use]
    pub fn selected(&self) -> usize {
        self.selected
    }

    /// The highlighted action row.
    #[must_use]
    pub fn selected_spec(&self) -> Option<&ActionSpec> {
        self.actions.get(self.selected)
    }

    /// Move the highlight down one row.
    pub fn next(&mut self) {
        if !self.actions.is_empty() {
            self.selected = (self.selected + 1).min(self.actions.len() - 1);
        }
    }

    /// Move the highlight up one row.
    pub fn previous(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    /// Move the highlight to the first row.
    pub fn first(&mut self) {
        self.selected = 0;
    }

    /// Move the highlight to the last row.
    pub fn last(&mut self) {
        self.selected = self.actions.len().saturating_sub(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::ivy::model::CandidatePayload;

    fn candidate(kind: CandidateKind) -> Candidate {
        Candidate {
            id: super::super::model::CandidateId(1),
            kind,
            label: "row".to_owned(),
            detail: None,
            right: None,
            group: None,
            badge: None,
            preview: None,
            actions: Vec::new(),
            disabled: None,
            payload: CandidatePayload::Text("row".to_owned()),
            range: None,
        }
    }

    #[test]
    fn every_kind_has_a_default_action_and_a_nonempty_table() {
        let kinds = [
            CandidateKind::ExactFile,
            CandidateKind::File,
            CandidateKind::Session,
            CandidateKind::Jump,
            CandidateKind::Mcp,
            CandidateKind::Model,
            CandidateKind::Mode,
            CandidateKind::Permission,
            CandidateKind::Theme,
            CandidateKind::Command,
            CandidateKind::Agent,
            CandidateKind::Rewind,
            CandidateKind::RewindChoice,
            CandidateKind::History,
        ];
        for kind in kinds {
            let actions = actions_for(kind);
            assert!(!actions.is_empty(), "{kind:?}");
            assert_eq!(actions[0].id, default_action(kind).id(), "{kind:?}");
        }
    }

    #[test]
    fn every_action_id_round_trips() {
        let actions = [
            Action::Accept,
            Action::OpenFile,
            Action::InsertBasename,
            Action::CopyPath,
            Action::RevealFile,
            Action::ResumeSession,
            Action::ForkSession,
            Action::CopySessionId,
            Action::DeleteSession,
            Action::FocusJump,
            Action::CopyBlockText,
            Action::RestartMcp,
            Action::ShowMcpStatus,
            Action::CopyServerName,
            Action::SwitchModel,
            Action::ShowModel,
            Action::SetMode,
            Action::ShowMode,
            Action::SetPermission,
            Action::ShowPermission,
            Action::RunCommand,
            Action::InsertCommand,
            Action::OpenAgent,
            Action::StopAgent,
            Action::CopyAgentId,
            Action::RewindEntry,
            Action::ShowEntry,
            Action::StopAllAgents,
            Action::SetTheme,
            Action::ChooseRewind,
        ];
        for action in actions {
            assert_eq!(Action::from_id(action.id().0), Some(action));
        }
        assert_eq!(Action::from_id(0), None);
    }

    #[test]
    fn a_disabled_candidate_keeps_its_actions_but_refuses_them() {
        let mut row = candidate(CandidateKind::File);
        row.disabled = Some("already open".to_owned());
        let actions = actions_for_candidate(&row);
        assert!(!actions.is_empty());
        assert!(actions.iter().all(|action| !action.enabled));
    }

    #[test]
    fn the_session_table_keeps_open_in_new_agent_visible_but_disabled() {
        let actions = actions_for(CandidateKind::Session);
        let open_agent = actions
            .iter()
            .find(|action| action.id == Action::OpenAgent.id())
            .expect("the session table lists open in new agent");
        assert_eq!(open_agent.label, "Open in new agent");
        assert!(!open_agent.enabled);
        assert!(
            actions
                .iter()
                .filter(|action| action.id != Action::OpenAgent.id())
                .all(|action| action.enabled)
        );
    }

    #[test]
    fn destructive_actions_are_marked() {
        assert!(Action::DeleteSession.is_destructive());
        assert!(Action::StopAgent.is_destructive());
        assert!(Action::StopAllAgents.is_destructive());
        assert!(!Action::Accept.is_destructive());
        assert!(!Action::CopyPath.is_destructive());
    }

    #[test]
    fn the_menu_highlight_stays_inside_the_table() {
        let row = candidate(CandidateKind::File);
        let mut menu = ActionMenu::new(&row).expect("file actions");
        menu.previous();
        assert_eq!(menu.selected(), 0);
        for _ in 0..20 {
            menu.next();
        }
        assert_eq!(menu.selected(), menu.actions().len() - 1);
        menu.first();
        assert_eq!(menu.selected(), 0);
        menu.last();
        assert_eq!(menu.selected(), menu.actions().len() - 1);
    }

    #[test]
    fn a_candidates_own_table_wins() {
        let mut row = candidate(CandidateKind::File);
        row.actions = vec![ActionSpec {
            id: Action::CopyPath.id(),
            label: "Copy".to_owned(),
            key: Some('c'),
            enabled: true,
        }];
        let menu = ActionMenu::new(&row).expect("one action");
        assert_eq!(menu.actions().len(), 1);
        assert_eq!(menu.actions()[0].label, "Copy");
    }
}
