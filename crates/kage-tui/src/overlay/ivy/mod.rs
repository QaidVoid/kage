//! Candidate model and scored matcher for the inline completion panel.
//!
//! The panel is built from a stable candidate model that keeps the
//! value the host acts on separate from the label the user reads, and
//! from a scored subsequence matcher that highlights the matched
//! positions. This module is the foundation only: it has no widget,
//! no rendering, and no key handling yet.

pub mod r#match;
pub mod model;

pub use r#match::{Match, Scheme, highlight_ranges, score, sort_candidates};
pub use model::{
    ActionId, ActionSpec, Candidate, CandidateId, CandidateKind, CandidatePayload, PreviewSpec,
    from_autocomplete_items, from_pick_items,
};
