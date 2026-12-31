//! Syntax colors for code that kage lays out itself.
//!
//! The code views of the toolkit color their own text. A diff mixes the
//! syntax colors with the marks of its changed words, so it needs them line
//! by line. Both follow [`CODE_RULES`].

use std::sync::LazyLock;

use smudge::core::theme::ColorToken;
use smudge::markdown::syntect::highlighting::ScopeSelectors;
use smudge::markdown::syntect::parsing::{ParseState, ScopeStack, SyntaxSet};

use super::theme::CODE_RULES;

/// Longest line that is colored. A longer one is rarely written by hand and
/// takes long to parse.
const MAX_LINE: usize = 2000;

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);
static RULES: LazyLock<Vec<(ScopeSelectors, ColorToken)>> = LazyLock::new(|| {
    CODE_RULES
        .iter()
        .filter_map(|(selector, token)| Some((selector.parse().ok()?, *token)))
        .collect()
});

/// The end of a part of a line, and its color when a rule names one.
pub(super) type Part = (usize, Option<ColorToken>);

/// Colors the lines of one file from top to bottom.
pub(super) struct Highlighter(Option<(ParseState, ScopeStack)>);

impl Highlighter {
    /// A highlighter for the file at `path`. It colors nothing when no
    /// grammar knows the name or the extension of the file.
    pub(super) fn new(path: &str) -> Self {
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let extension = name.rsplit_once('.').map(|(_, extension)| extension);
        let grammar = SYNTAXES
            .find_syntax_by_extension(name)
            .or_else(|| SYNTAXES.find_syntax_by_extension(extension?))
            .filter(|grammar| grammar.name != "Plain Text");
        Self(grammar.map(|grammar| (ParseState::new(grammar), ScopeStack::new())))
    }

    /// The parts of the next line, which has no line ending. Empty when it
    /// is not colored.
    pub(super) fn line(&mut self, text: &str) -> Vec<Part> {
        let Some((parser, scopes)) = self.0.as_mut().filter(|_| text.len() <= MAX_LINE) else {
            return Vec::new();
        };
        let Ok(changes) = parser.parse_line(&format!("{text}\n"), &SYNTAXES) else {
            return Vec::new();
        };
        let mut parts: Vec<Part> = Vec::new();
        for (at, change) in changes {
            push(&mut parts, at.min(text.len()), scopes);
            if scopes.apply(&change).is_err() {
                return Vec::new();
            }
        }
        push(&mut parts, text.len(), scopes);
        parts
    }
}

/// Ends the part under `scopes` at `end`.
fn push(parts: &mut Vec<Part>, end: usize, scopes: &ScopeStack) {
    if parts.last().map_or(0, |(last, _)| *last) >= end {
        return;
    }
    let matching = RULES
        .iter()
        .filter_map(|(rule, token)| Some((rule.does_match(scopes.as_slice())?, *token)));
    let color = matching
        .max_by(|(one, _), (other, _)| one.cmp(other))
        .map(|(_, token)| token);
    match parts.last_mut() {
        Some((last, same)) if *same == color => *last = end,
        _ => parts.push((end, color)),
    }
}
