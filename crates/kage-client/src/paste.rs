//! Pasted text on its way into a prompt.
//!
//! Every client cleans a paste with [`clean`] first. A long one is held
//! out of the prompt as a [`Paste`], whose [`placeholder`](Paste::placeholder)
//! stands in the text. One above [`FILE_BYTES`] is sent as a block of its
//! own, and a kage host saves it as a file the agent reads in parts.

use std::sync::Arc;

use kage_acp_wire::{ContentBlock, EmbeddedResource, TextContent};
use kage_core::image::human_bytes;
use kage_core::resource_block;

/// The size in bytes above which a paste is sent as a file: 64 KiB,
/// about 16,000 tokens.
pub const FILE_BYTES: usize = 64 * 1024;

/// The line count from which a paste is described by its lines.
const COUNTED_LINES: usize = 10;

const SCHEME: &str = "paste:";
const MIME: &str = "text/plain";

/// One pasted text held out of the prompt it belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paste {
    /// Its number in the prompt.
    pub id: u32,
    /// The whole pasted text.
    pub text: Arc<str>,
    size: String,
}

impl Paste {
    /// Holds `text` as paste number `id`.
    #[must_use]
    pub fn new(id: u32, text: impl Into<Arc<str>>) -> Self {
        let text = text.into();
        let lines = text.lines().count();
        let size = if text.len() > FILE_BYTES {
            format!("{} file", human_bytes(text.len()))
        } else if lines >= COUNTED_LINES {
            format!("{lines} lines")
        } else {
            format!("{} chars", text.chars().count())
        };
        Self { id, text, size }
    }

    /// The text that stands for this paste in the prompt, such as
    /// `[paste #1: 40 lines]` or `[paste #1: 2.0 MB file]`. It is matched verbatim, so a prompt whose
    /// placeholder was edited no longer carries the paste.
    #[must_use]
    pub fn placeholder(&self) -> String {
        format!("[paste #{}: {}]", self.id, self.size)
    }

    /// Whether this paste is sent as a file instead of in the prompt.
    #[must_use]
    pub fn is_file(&self) -> bool {
        self.text.len() > FILE_BYTES
    }

    /// The size of the text for people, such as `2.0 MB`.
    #[must_use]
    pub fn human_size(&self) -> String {
        human_bytes(self.text.len())
    }

    /// This paste as the prompt block a client sends.
    #[must_use]
    pub fn block(&self) -> ContentBlock {
        ContentBlock::Resource(EmbeddedResource {
            resource: serde_json::json!({
                "uri": self.uri(),
                "mimeType": MIME,
                "text": &*self.text,
            }),
        })
    }

    /// The paste in a block that [`Self::block`] made.
    #[must_use]
    pub fn from_block(block: &ContentBlock) -> Option<Self> {
        let ContentBlock::Resource(embedded) = block else {
            return None;
        };
        let field = |name: &str| embedded.resource.get(name)?.as_str();
        Some(Self::new(id_of(field("uri")?)?, field("text")?))
    }

    /// This paste as the text of a message, for a model or a client that
    /// takes no file.
    #[must_use]
    pub fn inline(&self) -> String {
        resource_block::render(&self.uri(), None, Some(MIME), &self.text)
    }

    /// The paste in a text that [`Self::inline`] made.
    #[must_use]
    pub fn from_inline(text: &str) -> Option<Self> {
        let id = id_of(&resource_block::parse(text)?.uri)?;
        Some(Self::new(id, resource_block::body(text)?))
    }

    fn uri(&self) -> String {
        format!("{SCHEME}{}", self.id)
    }
}

fn id_of(uri: &str) -> Option<u32> {
    uri.strip_prefix(SCHEME)?.parse().ok()
}

/// `text` with every placeholder of `pastes` replaced by the paste it
/// stands for. The text of a paste is not searched again, so one that
/// quotes the placeholder of another stays as it is.
#[must_use]
pub fn expand(text: &str, pastes: &[Paste]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((at, paste)) = next_placeholder(rest, pastes) {
        out.push_str(&rest[..at]);
        out.push_str(&paste.text);
        rest = &rest[at + paste.placeholder().len()..];
    }
    out.push_str(rest);
    out
}

/// The first placeholder of `pastes` in `text`: where it starts and the
/// paste it stands for.
#[must_use]
pub fn next_placeholder<'a>(text: &str, pastes: &'a [Paste]) -> Option<(usize, &'a Paste)> {
    pastes
        .iter()
        .filter_map(|paste| Some((text.find(&paste.placeholder())?, paste)))
        .min_by_key(|(at, _)| *at)
}

/// The part of `new` that was put into `old` in one edit, as a byte range
/// of `new`, when it is above [`FILE_BYTES`].
#[must_use]
pub fn large_insert(old: &str, new: &str) -> Option<std::ops::Range<usize>> {
    if new.len() <= old.len() + FILE_BYTES {
        return None;
    }
    let before = common(old.chars(), new.chars());
    let after = common(old[before..].chars().rev(), new[before..].chars().rev());
    let range = before..new.len() - after;
    (range.len() > FILE_BYTES).then_some(range)
}

/// The length in bytes of what two texts have in common from their start.
fn common(left: impl Iterator<Item = char>, right: impl Iterator<Item = char>) -> usize {
    left.zip(right)
        .take_while(|(left, right)| left == right)
        .map(|(left, _)| left.len_utf8())
        .sum()
}

/// `blocks` as the transcript shows them: a paste is one short line
/// instead of its text.
pub(crate) fn shown(blocks: &[ContentBlock]) -> Vec<ContentBlock> {
    blocks
        .iter()
        .map(|block| match Paste::from_block(block) {
            Some(paste) => ContentBlock::Text(TextContent {
                text: format!(
                    "[paste #{}] sent as a file, {}",
                    paste.id,
                    paste.human_size()
                ),
            }),
            None => block.clone(),
        })
        .collect()
}

/// Pasted text with `\n` for every line break and without terminal
/// control sequences or other non-printing characters, tabs aside. CSI,
/// OSC, DCS, SOS, PM and APC sequences go as a whole, so their payload
/// does not stay behind as text.
#[must_use]
pub fn clean(text: &str) -> String {
    strip_controls(&text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// Remove terminal control sequences and non-printing controls from
/// `text`, keeping newlines and tabs. CSI, OSC, DCS, SOS, PM and APC
/// sequences are consumed whole so their payload cannot leak into the
/// text.
#[must_use]
pub fn strip_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => skip_escape(&mut chars),
            '\n' | '\t' => out.push(c),
            '\u{80}'..='\u{9f}' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Consume one escape sequence, leaving the iterator after its final
/// byte. A lone ESC is dropped.
fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.next() {
        Some('[') => {
            for c in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&c) {
                    break;
                }
            }
        }
        Some(']' | 'P' | 'X' | '^' | '_') => skip_string_sequence(chars),
        Some('(' | ')' | '*' | '+' | '#' | '%') => {
            chars.next();
        }
        Some(_) | None => {}
    }
}

/// Consume an OSC or other string sequence up to BEL or ST.
fn skip_string_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(c) = chars.next() {
        match c {
            '\u{7}' => break,
            '\u{1b}' => {
                if chars.peek() == Some(&'\\') {
                    chars.next();
                }
                break;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paste_keeps_its_lines_and_loses_its_control_sequences() {
        let pasted = "a\r\nb\rc\td\u{1b}[31mred\u{1b}[0m\u{1b}]0;title\u{7}\u{1b}[201~!\u{8}";
        assert_eq!(clean(pasted), "a\nb\nc\tdred!");
    }

    #[test]
    fn a_paste_comes_back_out_of_its_block_and_its_inline_text() {
        let paste = Paste::new(3, "one </resource>\ntwo\n");
        assert_eq!(Paste::from_block(&paste.block()), Some(paste.clone()));
        assert_eq!(Paste::from_inline(&paste.inline()), Some(paste));
        let other = resource_block::render("file:///a", None, None, "text");
        assert_eq!(Paste::from_inline(&other), None);
    }

    #[test]
    fn only_a_large_insert_is_found_and_where_it_went() {
        let big = "x".repeat(FILE_BYTES + 1);
        let new = format!("see {big} please");
        assert_eq!(large_insert("see  please", &new), Some(4..4 + big.len()));
        assert_eq!(large_insert("see ", &format!("see {}", &big[1..])), None);
        let accents = "\u{e9}".repeat(FILE_BYTES);
        let new = format!("\u{e9}{accents}");
        let range = large_insert("\u{e9}", &new).unwrap();
        assert_eq!(&new[range], accents);
    }
}
