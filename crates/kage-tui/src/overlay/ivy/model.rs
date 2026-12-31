//! Candidate types for the inline completion panel.
//!
//! A [`Candidate`] keeps the stable identifier and the host payload
//! apart from the display fields. The adapters convert the rows the
//! existing pickers and the autocomplete popup already produce, so the
//! panel can be introduced without changing the surfaces that feed it.

use std::path::PathBuf;

use crate::overlay::completion::AutocompleteItem;

use crate::picker::PickItem;

/// Stable identifier of one candidate within a panel session.
///
/// Selection restoration compares ids, so an id must not change while
/// the panel is open.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct CandidateId(pub u64);

/// What a candidate represents.
///
/// The kind selects the display treatment, the default action, and the
/// ordering rank.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum CandidateKind {
    /// A file whose path matches the query exactly.
    ExactFile,
    /// A file or directory.
    File,
    /// A saved session.
    Session,
    /// A position in the conversation.
    Jump,
    /// An MCP server or resource.
    Mcp,
    /// A model.
    Model,
    /// An agent mode.
    Mode,
    /// A permission level.
    Permission,
    /// A theme.
    Theme,
    /// A command.
    Command,
    /// A running agent.
    Agent,
    /// A point in the session history.
    Rewind,
    /// What a rewind takes back.
    RewindChoice,
    /// A fact or a model of the usage band.
    Usage,
    /// An earlier prompt. The filter matches whole words of it, or parts
    /// of words, in any order.
    History,
}

impl CandidateKind {
    /// Ordering rank used to break equal scores.
    ///
    /// Lower ranks sort first. The values are data, so the order stays
    /// explicit even when the enum is reordered.
    #[must_use]
    pub fn rank(self) -> u8 {
        match self {
            Self::ExactFile => 0,
            Self::File => 1,
            Self::Session => 2,
            Self::Command => 3,
            Self::Model => 4,
            Self::Mode => 5,
            Self::Permission => 6,
            Self::Theme => 7,
            Self::Mcp => 8,
            Self::Jump => 9,
            Self::Agent => 10,
            Self::Rewind => 11,
            Self::RewindChoice => 12,
            Self::Usage => 13,
            Self::History => 14,
        }
    }
}

/// One row the panel can show and act on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Candidate {
    /// Stable identifier within one panel session.
    pub id: CandidateId,
    /// What the candidate represents.
    pub kind: CandidateKind,
    /// Text the user reads and the matcher scores.
    pub label: String,
    /// Optional annotation shown beside the label.
    pub detail: Option<String>,
    /// Optional right-aligned trailing column.
    pub right: Option<String>,
    /// Optional section this row belongs to.
    pub group: Option<String>,
    /// Optional one-character status marker.
    pub badge: Option<char>,
    /// Optional preview source for this row.
    pub preview: Option<PreviewSpec>,
    /// Actions this row offers. The first action is the default.
    pub actions: Vec<ActionSpec>,
    /// Reason the row cannot be accepted, when it cannot be.
    pub disabled: Option<String>,
    /// The value the host acts on.
    pub payload: CandidatePayload,
    /// Byte range of the input that accepting this candidate replaces.
    ///
    /// `None` when the source does not state one, in which case the
    /// host computes the span itself.
    pub range: Option<(usize, usize)>,
}

/// The value a host acts on when a candidate is accepted.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum CandidatePayload {
    /// A filesystem path.
    Path(PathBuf),
    /// A session directory.
    Session(PathBuf),
    /// Replacement text.
    Text(String),
    /// An index into the source list.
    Index(usize),
    /// The name of an action to run.
    Action(String),
}

/// Where a preview comes from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PreviewSpec {
    /// Preview a file.
    File(PathBuf),
    /// Preview a session transcript.
    Session(PathBuf),
    /// Preview literal text.
    Text(String),
}

/// Stable identifier of one action within a candidate.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ActionId(pub u64);

/// One secondary action a candidate offers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActionSpec {
    /// Identifier the host uses to dispatch the action.
    pub id: ActionId,
    /// Text shown in the action menu.
    pub label: String,
    /// Optional direct key for the action.
    pub key: Option<char>,
    /// Whether the action can run now.
    pub enabled: bool,
}

/// Convert picker rows into candidates, numbering them in input order.
///
/// The picker row has no kind and no identifier of its own, so the
/// caller states the kind and this adapter assigns sequential ids.
#[must_use]
pub fn from_pick_items(
    kind: CandidateKind,
    items: impl IntoIterator<Item = PickItem>,
) -> Vec<Candidate> {
    items
        .into_iter()
        .enumerate()
        .map(|(index, item)| {
            let PickItem {
                value,
                label,
                badge,
                group,
                right,
            } = item;
            Candidate {
                id: CandidateId(u64::try_from(index).unwrap_or(u64::MAX)),
                kind,
                label,
                detail: None,
                right,
                group,
                badge,
                preview: None,
                actions: Vec::new(),
                disabled: None,
                payload: CandidatePayload::Text(value),
                range: None,
            }
        })
        .collect()
}

/// Convert autocomplete items into candidates, numbering them in input
/// order.
///
/// The autocomplete item has no kind, so the caller states whether the
/// source produces commands or files.
#[must_use]
pub fn from_autocomplete_items(
    kind: CandidateKind,
    items: impl IntoIterator<Item = AutocompleteItem>,
) -> Vec<Candidate> {
    items
        .into_iter()
        .enumerate()
        .map(|(index, item)| {
            let AutocompleteItem {
                label,
                detail,
                value,
                range,
            } = item;
            Candidate {
                id: CandidateId(u64::try_from(index).unwrap_or(u64::MAX)),
                kind,
                label,
                detail,
                right: None,
                group: None,
                badge: None,
                preview: None,
                actions: Vec::new(),
                disabled: None,
                payload: CandidatePayload::Text(value),
                range,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn pick_item(value: &str, label: &str) -> PickItem {
        PickItem::simple(value)
            .with_label(label)
            .with_badge('*')
            .with_group("group")
            .with_right("right")
    }

    #[test]
    fn pick_adapter_preserves_fields_and_numbers_ids() {
        let candidates = from_pick_items(
            CandidateKind::File,
            vec![
                pick_item("a", "alpha"),
                pick_item("b", "beta"),
                pick_item("c", "gamma"),
            ],
        );
        assert_eq!(candidates.len(), 3);
        assert_eq!(
            candidates.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![CandidateId(0), CandidateId(1), CandidateId(2)]
        );
        assert_eq!(
            candidates
                .iter()
                .map(|c| c.id)
                .collect::<HashSet<_>>()
                .len(),
            3
        );
        let first = &candidates[0];
        assert_eq!(first.kind, CandidateKind::File);
        assert_eq!(first.label, "alpha");
        assert_eq!(first.badge, Some('*'));
        assert_eq!(first.group.as_deref(), Some("group"));
        assert_eq!(first.right.as_deref(), Some("right"));
        assert_eq!(first.payload, CandidatePayload::Text("a".to_owned()));
    }

    #[test]
    fn autocomplete_adapter_preserves_label_detail_value_and_range() {
        let candidates = from_autocomplete_items(
            CandidateKind::Command,
            vec![AutocompleteItem {
                label: "help".to_owned(),
                detail: Some("show help".to_owned()),
                value: "help".to_owned(),
                range: Some((3, 7)),
            }],
        );
        assert_eq!(candidates.len(), 1);
        let candidate = &candidates[0];
        assert_eq!(candidate.id, CandidateId(0));
        assert_eq!(candidate.kind, CandidateKind::Command);
        assert_eq!(candidate.label, "help");
        assert_eq!(candidate.detail.as_deref(), Some("show help"));
        assert_eq!(candidate.payload, CandidatePayload::Text("help".to_owned()));
        assert_eq!(candidate.range, Some((3, 7)));
    }

    #[test]
    fn pick_adapter_leaves_range_unset() {
        let candidates = from_pick_items(CandidateKind::File, vec![pick_item("a", "alpha")]);
        assert_eq!(candidates[0].range, None);
    }

    #[test]
    fn disabled_candidate_keeps_its_reason() {
        let mut candidate = from_pick_items(CandidateKind::File, vec![pick_item("a", "alpha")])
            .pop()
            .expect("one candidate");
        candidate.disabled = Some("already open".to_owned());
        assert_eq!(candidate.disabled.as_deref(), Some("already open"));
    }

    #[test]
    fn kind_rank_orders_surfaces() {
        let ranks = [
            CandidateKind::ExactFile,
            CandidateKind::File,
            CandidateKind::Session,
            CandidateKind::Command,
            CandidateKind::Model,
            CandidateKind::Mode,
            CandidateKind::Permission,
            CandidateKind::Theme,
            CandidateKind::Mcp,
            CandidateKind::Jump,
            CandidateKind::Agent,
            CandidateKind::Rewind,
            CandidateKind::RewindChoice,
            CandidateKind::Usage,
            CandidateKind::History,
        ]
        .map(CandidateKind::rank);
        assert!(ranks.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn exact_file_ranks_before_file() {
        assert!(CandidateKind::ExactFile.rank() < CandidateKind::File.rank());
        assert_eq!(CandidateKind::ExactFile.rank(), 0);
        assert_eq!(CandidateKind::File.rank(), 1);
    }
}
