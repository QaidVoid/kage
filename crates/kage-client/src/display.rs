//! Typed display details on tool content, for both ends of a connection.
//!
//! The text block of the content is the canonical text. The details ride
//! on the same block under `_meta.kage.display`, only when both peers
//! agreed to them, and never replace the text.

use kage_acp_wire::{
    ChunkMeta, ContentBlock, KageMeta, MessageChunk, SessionUpdate, ToolCallContent,
};
use kage_core::display::{Details, Display};

use crate::state::ToolCallItem;

const _: () = assert!(
    kage_core::display::VERSION == kage_acp_wire::display::VERSION,
    "the negotiated version is the version of the encoded details"
);

/// The tool content that sends `display`. Without the capability in
/// `negotiated`, as [`kage_acp_wire::display::negotiate`] reports it,
/// this is the plain text block every ACP client reads.
#[must_use]
pub fn encode(display: Display, negotiated: bool) -> ToolCallContent {
    let Display { text, details } = display;
    let meta = details.filter(|_| negotiated).map(|details| ChunkMeta {
        kage: KageMeta {
            display: Some(Box::new(details.to_record())),
            ..KageMeta::default()
        },
    });
    ToolCallContent::Content(MessageChunk {
        content: ContentBlock::text(text),
        meta,
    })
}

/// Removes the display details from the tool content `update` brings, for
/// peers that have not agreed to them. A later agreement must not reveal
/// details that arrived before it, so they are dropped on arrival. The
/// text and all other metadata stay as they are.
pub(crate) fn discard_details(update: &mut SessionUpdate) {
    let content = match update {
        SessionUpdate::ToolCall(call) => Some(&mut call.content),
        SessionUpdate::ToolCallUpdate(update) => update.content.as_mut(),
        _ => None,
    };
    for piece in content.into_iter().flatten() {
        if let ToolCallContent::Content(chunk) = piece
            && let Some(meta) = &mut chunk.meta
        {
            meta.kage.display = None;
        }
    }
}

/// The display a piece of tool content carries, or `None` for content
/// that contributes no text. The text always comes from the block itself.
pub(crate) fn decode(content: &ToolCallContent, negotiated: bool) -> Option<Display> {
    let ToolCallContent::Content(chunk) = content else {
        return None;
    };
    let details = chunk
        .meta
        .as_ref()
        .filter(|_| negotiated && chunk.content.as_text().is_some())
        .and_then(|meta| meta.kage.display.as_deref())
        .and_then(Details::from_record);
    Some(Display {
        text: ToolCallItem::block_text(&chunk.content)?,
        details,
    })
}
