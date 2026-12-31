//! Syntect-backed syntax highlighting for the TUI.
//!
//! [`highlight_extension`] renders an entire blob (typically a `read`
//! tool result) using a syntax inferred from the file extension, and
//! [`highlight_with_lang`] renders a fenced body whose info string
//! names the language; [`crate::markdown::render`] uses it for
//! ```` ```lang ... ``` ```` fences. [`plain_lines_styled`] is the
//! shared plain fallback.
//!
//! They share a single global [`SyntaxSet`] loaded once via
//! [`std::sync::OnceLock`] - syntect's default loader takes ~10ms and
//! brings in ~150 syntaxes, so we deliberately avoid re-init per call.
//! Code takes its colors from the `KageCode*` groups of the active
//! theme, and the per-thread cache keys on their styles so a theme
//! switch re-highlights instead of serving stale colors.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use syntect::easy::HighlightLines;
use syntect::highlighting::{Color as SynColor, StyleModifier, Theme, ThemeItem};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;

static SYNTAX_SET: OnceLock<SyntaxSet> = OnceLock::new();
static RULES: OnceLock<Theme> = OnceLock::new();

/// Cache caps. Holds at most this many distinct highlight results and
/// at most [`CACHE_BYTE_CAP`] bytes of styled text, whichever binds
/// first; older entries get evicted in FIFO order. The count keeps a
/// session's worth of assistant blocks plus their tool reads cheap;
/// the byte bound stops a run of large `read` results from pinning
/// unbounded memory.
const CACHE_CAP: usize = 256;
/// See [`CACHE_CAP`].
const CACHE_BYTE_CAP: usize = 8 * 1024 * 1024;

/// Skip syntect entirely for inputs above this many bytes. Even with
/// the result cache, the first render of a huge file would block the
/// UI for a noticeable beat; over this threshold we just emit plain
/// styled lines (still readable, just not highlighted). Sized to keep
/// worst-case syntect work under a few milliseconds on a typical
/// development machine.
const HIGHLIGHT_BYTE_LIMIT: usize = 64 * 1024;

thread_local! {
    /// Per-thread cache of highlight results keyed by a 64-bit hash
    /// of `(text, marker, code styles, fallback style)` where
    /// `marker` distinguishes fenced-text vs extension-keyed renders.
    /// Rendering happens on the main thread so a `RefCell` is
    /// sufficient; we deliberately avoid a Mutex to keep the per-frame
    /// cost minimal.
    static HIGHLIGHT_CACHE: RefCell<HighlightCache> = RefCell::new(HighlightCache::new());
}

struct HighlightCache {
    entries: std::collections::HashMap<u64, Arc<Vec<Line<'static>>>>,
    order: VecDeque<(u64, usize)>,
    bytes: usize,
}

impl HighlightCache {
    fn new() -> Self {
        Self {
            entries: std::collections::HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
        }
    }

    fn get(&self, key: u64) -> Option<Arc<Vec<Line<'static>>>> {
        self.entries.get(&key).cloned()
    }

    fn insert(&mut self, key: u64, lines: Arc<Vec<Line<'static>>>, size: usize) {
        if self.entries.contains_key(&key) {
            return;
        }
        while self.bytes + size > CACHE_BYTE_CAP || self.order.len() >= CACHE_CAP {
            let Some((stale, stale_size)) = self.order.pop_front() else {
                break;
            };
            if self.entries.remove(&stale).is_some() {
                self.bytes -= stale_size;
            }
        }
        self.order.push_back((key, size));
        self.entries.insert(key, lines);
        self.bytes += size;
    }
}

/// The cached text bytes of a highlight result: the span contents,
/// which is what grows with the highlighted input.
fn lines_size(lines: &[Line<'static>]) -> usize {
    lines
        .iter()
        .map(|l| l.spans.iter().map(|s| s.content.len()).sum::<usize>())
        .sum()
}

fn cache_key(text: &str, marker: &str, look: &CodeLook, fallback: Style) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    marker.hash(&mut h);
    look.hash(&mut h);
    fallback.hash(&mut h);
    h.finish()
}

fn cached_or<F>(key: u64, build: F) -> Arc<Vec<Line<'static>>>
where
    F: FnOnce() -> Vec<Line<'static>>,
{
    HIGHLIGHT_CACHE.with(|c| {
        if let Some(hit) = c.borrow().get(key) {
            return hit;
        }
        let computed = Arc::new(build());
        let size = lines_size(&computed);
        c.borrow_mut().insert(key, Arc::clone(&computed), size);
        computed
    })
}

fn syntax_set() -> &'static SyntaxSet {
    SYNTAX_SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

/// The highlight groups code is painted with.
const CODE_GROUPS: [&str; 7] = [
    "KageCodeComment",
    "KageCodeString",
    "KageCodeNumber",
    "KageCodeKeyword",
    "KageCodeFunction",
    "KageCodeType",
    "KageCodeParameter",
];

/// Which group of [`CODE_GROUPS`] each syntect scope takes. The desktop
/// client gives them the same roles.
const CODE_SCOPES: [(&str, u8); 7] = [
    ("comment", 0),
    (
        "string, punctuation.definition.string, constant.character.escape",
        1,
    ),
    ("constant.numeric, storage.type.numeric", 2),
    ("keyword, constant.language, storage", 3),
    ("entity.name.function, support.function", 4),
    (
        "entity.name.type, entity.name.class, entity.name.tag, support.type, support.class",
        5,
    ),
    ("variable.parameter", 6),
];

/// The styles of [`CODE_GROUPS`] in the active theme.
type CodeLook = [Style; CODE_GROUPS.len()];

fn code_look() -> CodeLook {
    let theme = crate::theme::current();
    CODE_GROUPS.map(|group| theme.group_style(group))
}

/// A syntect theme that marks each scope with its place in
/// [`CODE_GROUPS`] instead of a color: syntect has no color that stands
/// for one of the terminal's own. The place is the red channel, and only
/// a marked scope is opaque.
fn rules() -> &'static Theme {
    RULES.get_or_init(|| {
        let mark = |r, a| SynColor { r, g: 0, b: 0, a };
        let mut theme = Theme::default();
        theme.settings.foreground = Some(mark(0, 0));
        theme.scopes = CODE_SCOPES
            .into_iter()
            .map(|(scopes, group)| ThemeItem {
                scope: scopes.parse().expect("the scope selectors are valid"),
                style: StyleModifier {
                    foreground: Some(mark(group, u8::MAX)),
                    ..StyleModifier::default()
                },
            })
            .collect();
        theme
    })
}

/// Render `code` using the syntax for the given file extension (no
/// leading dot). Falls back to plain text styled with `fallback` when
/// the extension is unknown. Each input line becomes one [`Line`].
///
/// Results are cached per-thread on `(code, extension, code styles,
/// fallback style)`; identical inputs reuse a previous render rather
/// than re-running syntect each frame, and hits share one [`Arc`]
/// instead of copying the lines. The cache holds at most
/// [`CACHE_CAP`] entries and [`CACHE_BYTE_CAP`] bytes, evicting in
/// FIFO order.
#[must_use]
pub fn highlight_extension(
    code: &str,
    extension: &str,
    fallback: Style,
) -> Arc<Vec<Line<'static>>> {
    if code.len() > HIGHLIGHT_BYTE_LIMIT {
        return Arc::new(plain_lines(code, fallback));
    }
    let look = code_look();
    let key = cache_key(code, extension, &look, fallback);
    cached_or(key, || {
        let ss = syntax_set();
        match ss.find_syntax_by_extension(extension) {
            Some(syntax) => highlight_with_syntax(code, syntax, &look, fallback),
            None => plain_lines(code, fallback),
        }
    })
}

/// Highlight `code` using the syntect grammar matching `lang`
/// (by token, then by name; e.g. `"rust"` or `"Rust"`). Falls back to
/// `plain_lines_styled` when the language is unknown or the input
/// exceeds `HIGHLIGHT_BYTE_LIMIT`. Used by [`crate::markdown::render`]
/// for fenced code blocks.
#[must_use]
pub fn highlight_with_lang(code: &str, lang: &str, fallback: Style) -> Vec<Line<'static>> {
    if code.len() > HIGHLIGHT_BYTE_LIMIT {
        return plain_lines_styled(code, fallback);
    }
    let ss = syntax_set();
    let syntax = ss
        .find_syntax_by_token(lang)
        .or_else(|| ss.find_syntax_by_name(lang));
    match syntax {
        Some(s) => highlight_with_syntax(code, s, &code_look(), fallback),
        None => plain_lines_styled(code, fallback),
    }
}

/// One-line-per-`\n` plain styled lines. Used as a fallback when
/// syntect cannot match a language and as a building block for the
/// markdown renderer's plain text path.
#[must_use]
pub fn plain_lines_styled(text: &str, style: Style) -> Vec<Line<'static>> {
    plain_lines(text, style)
}

fn highlight_with_syntax(
    code: &str,
    syntax: &SyntaxReference,
    look: &CodeLook,
    fallback: Style,
) -> Vec<Line<'static>> {
    let mut h = HighlightLines::new(syntax, rules());
    let mut out: Vec<Line<'static>> = Vec::new();
    for line in LinesWithEndings::from(code) {
        let Ok(regions) = h.highlight_line(line, syntax_set()) else {
            return plain_lines(code, fallback);
        };
        let mut spans: Vec<Span<'static>> = Vec::with_capacity(regions.len());
        for (mark, piece) in regions {
            let group = (mark.foreground.a > 0).then(|| look[usize::from(mark.foreground.r)]);
            let style = group.map_or(fallback, |group| fallback.patch(group));
            spans.push(Span::styled(piece.trim_end_matches('\n').to_owned(), style));
        }
        out.push(Line::from(spans));
    }
    out
}

fn plain_lines(text: &str, style: Style) -> Vec<Line<'static>> {
    text.split('\n')
        .map(|line| Line::from(Span::styled(line.to_owned(), style)))
        .collect()
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color;

    use super::*;

    #[test]
    fn highlight_extension_falls_back_for_unknown_ext() {
        let lines = highlight_extension("hello", "xyzz", Style::default());
        assert_eq!(lines.len(), 1);
    }

    #[test]
    fn the_fallback_style_is_part_of_the_cache_key() {
        let red = Style::default().fg(Color::Red);
        let blue = Style::default().fg(Color::Blue);
        let code = "fallback cache probe";
        let first = highlight_extension(code, "xyzz", red);
        let second = highlight_extension(code, "xyzz", blue);
        assert_eq!(first[0].spans[0].style.fg, Some(Color::Red));
        assert_eq!(second[0].spans[0].style.fg, Some(Color::Blue));
    }

    #[test]
    fn highlight_extension_uses_known_syntax() {
        let lines = highlight_extension("fn main() {}", "rs", Style::default());
        assert_eq!(lines.len(), 1);
        // Highlighted spans should split into multiple pieces (kw, name, etc).
        assert!(lines[0].spans.len() > 1, "expected multiple spans");
    }

    #[test]
    fn code_takes_the_colors_of_the_theme_on_screen() {
        let text = Style::default().fg(Color::White);
        let keyword = |theme: crate::theme::Theme| {
            let groups = crate::theme::ThemeGroups::from_theme(&theme);
            crate::theme::set_current(crate::theme::Theme::from_groups(
                &groups.into_highlights("test"),
            ));
            let lines = highlight_extension("let x = 1;\n", "rs", text);
            let look = |word: &str| {
                let mut spans = lines[0].spans.iter();
                spans
                    .find(|span| span.content.contains(word))
                    .unwrap()
                    .style
            };
            assert_eq!(look("x"), text);
            assert_eq!(look("1").fg, Some(theme.md_h2_fg));
            lines[0].spans[0].style.fg
        };
        let kimi = crate::theme::Theme::kimi_dark();
        assert_eq!(keyword(kimi.clone()), Some(kimi.tool_error_rule));
        let terminal = crate::theme::Theme::terminal_colors();
        assert_eq!(keyword(terminal), Some(Color::Red));
        crate::theme::reset_current_for_tests();
    }

    #[test]
    fn the_highlight_cache_evicts_by_bytes_in_fifo_order() {
        let mut cache = HighlightCache::new();
        let lines = Arc::new(vec![Line::from("x".repeat(3 * 1024 * 1024))]);
        let size = lines_size(&lines);
        cache.insert(1, Arc::clone(&lines), size);
        cache.insert(2, Arc::clone(&lines), size);
        assert!(cache.get(1).is_some());
        assert!(cache.get(2).is_some());
        cache.insert(3, Arc::clone(&lines), size);
        assert!(cache.get(1).is_none(), "the oldest entry goes first");
        assert!(cache.get(2).is_some());
        assert!(cache.get(3).is_some());
        assert_eq!(cache.bytes, 2 * size);
    }

    #[test]
    fn the_highlight_cache_evicts_by_count_in_fifo_order() {
        let mut cache = HighlightCache::new();
        let lines = Arc::new(vec![Line::from("x")]);
        let cap = CACHE_CAP as u64;
        for key in 0..cap {
            cache.insert(key, Arc::clone(&lines), lines_size(&lines));
        }
        assert!(cache.get(0).is_some());
        cache.insert(cap, Arc::clone(&lines), lines_size(&lines));
        assert!(cache.get(0).is_none());
        assert!(cache.get(cap).is_some());
    }

    #[test]
    fn a_duplicate_highlight_insert_keeps_the_cached_lines() {
        let mut cache = HighlightCache::new();
        let lines = Arc::new(vec![Line::from("a")]);
        cache.insert(7, Arc::clone(&lines), lines_size(&lines));
        cache.insert(7, Arc::new(vec![Line::from("b")]), lines_size(&lines));
        assert_eq!(cache.get(7).unwrap()[0].spans[0].content, "a");
    }

    #[test]
    fn the_byte_cap_bounds_the_real_highlight_cache() {
        let blob = "x".repeat(HIGHLIGHT_BYTE_LIMIT - 1);
        let rendered: usize = (0..160)
            .map(|i| highlight_extension(&format!("{blob}\n{i}"), "xyzz", Style::default()).len())
            .sum();
        assert!(rendered > 0);
        HIGHLIGHT_CACHE.with(|c| assert!(c.borrow().bytes <= CACHE_BYTE_CAP));
    }

    #[test]
    fn a_highlight_hit_shares_one_line_allocation() {
        let code = "fn main() {}";
        let first = highlight_extension(code, "rs", Style::default());
        let second = highlight_extension(code, "rs", Style::default());
        assert!(
            Arc::ptr_eq(&first, &second),
            "a cache hit must not rebuild or copy the lines"
        );
    }
}
