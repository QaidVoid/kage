//! Buffer write-side: block construction, streaming, and fold ops.

use super::*;
use kage_client::reply;

use chrono::{DateTime, Local};
use kage_core::event::TOOL_CANCELLED_TEXT;

use crate::view::turn::{done_at, turn_text};

impl Buffer {
    /// Append `block`, first finishing a live assistant or thinking
    /// block it follows: a stream ends when anything else begins, and
    /// only the last block's throttled render cache is ever refreshed.
    fn push_block(&mut self, block: Block) {
        if self.last_is_live_assistant() || self.last_is_live_thinking() {
            self.finish_streaming();
        }
        if matches!(
            block,
            Block::Assistant { .. } | Block::Thinking { .. } | Block::ToolCall { .. }
        ) && let Some(attempt) = &mut self.attempt
        {
            attempt.blocks.push(self.blocks.len());
        }
        self.total_text_bytes += block.text_bytes();
        self.blocks.push(Arc::new(block));
        self.push_block_caches();
    }

    /// Put older `blocks` in front of the conversation, keeping a pinned
    /// viewport on the content it showed. Every index-bearing cache
    /// shifts with the blocks. The block cap is relaxed until the
    /// viewport follows the newest output again, so a loaded page is not
    /// trimmed before it can be read.
    pub(crate) fn prepend_blocks(&mut self, blocks: Vec<Arc<Block>>) {
        if blocks.is_empty() {
            return;
        }
        let added_bytes: usize = blocks.iter().map(|block| block.text_bytes()).sum();
        let shift = blocks.len();
        self.blocks.splice(0..0, blocks);
        for _ in 0..shift {
            self.block_heights.insert(0, None);
            self.block_render_lines.insert(0, None);
        }
        let added_rows = self.prepended_rows(shift);
        self.total_text_bytes += added_bytes;
        if let Some(attempt) = &mut self.attempt {
            for index in &mut attempt.blocks {
                *index += shift;
            }
        }
        if let Some(short) = &mut self.short_turn {
            short.at += shift;
        }
        self.focus = self.focus.map(|index| index + shift);
        self.last_drawn_focus = self.last_drawn_focus.map(|index| index + shift);
        self.last_user_focus = self.last_user_focus.map(|index| index + shift);
        renumber_after_prepend(&mut self.last_block_screen_rows, shift);
        renumber_after_prepend(&mut self.last_block_virtual_rows, shift);
        if let Some(top) = self.scroll {
            if let Some(anchor) = &mut self.prepend_anchor {
                anchor.0 += shift;
            } else {
                self.prepend_anchor = Some((shift, top));
            }
            self.scroll = Some(top + added_rows);
            self.history_paging = true;
        }
        self.bump_epoch();
        self.bump_version();
    }

    /// Record a history page just put at the front, so a trim can
    /// move the cursor to the page's start or back to the opening
    /// window's.
    pub(crate) fn note_history_page(&mut self, blocks: usize, start: Option<u64>) {
        self.history_seeded = true;
        self.history_pages.push_front((blocks, start));
    }

    /// Seed the cursor where the opening window began and the cursor
    /// just after it, so a trim that drops the whole window can move
    /// the next page to the window's end. A replay of a fresh window
    /// drops the pages of the transcript it replaced.
    pub(crate) fn seed_history(&mut self, cursor: Option<u64>, end: Option<u64>) {
        self.history_base = cursor;
        self.history_window_blocks = self.blocks.len();
        self.history_window_end = end;
        self.history_pages.clear();
        self.history_seeded = true;
    }

    /// Virtual rows the `k` blocks just put at the front occupy,
    /// separators included, up to and including the separator before
    /// the first old displayed block. Blocks the renderer has not
    /// measured yet count their logical lines.
    fn prepended_rows(&mut self, k: usize) -> usize {
        let topology = self.tool_topology();
        let mut rows = 0usize;
        let mut above: Option<usize> = None;
        for idx in 0..self.blocks.len() {
            if topology.is_hidden(idx) {
                continue;
            }
            if let Some(prev) = above {
                rows += gap_between(&self.blocks[prev], &self.blocks[idx]);
            }
            if idx >= k {
                break;
            }
            rows += self.blocks[idx].line_count();
            above = Some(idx);
        }
        rows
    }

    /// Begin a provisional provider message, separating it from earlier streams.
    pub fn start_attempt(&mut self, id: impl Into<String>) {
        self.finish_streaming();
        self.attempt = Some(Attempt {
            id: id.into(),
            blocks: Vec::new(),
        });
    }

    /// Finish the displayed stream and commit output only for the matching message.
    /// Display-only endings with another id leave the provider attempt provisional.
    pub fn end_attempt(&mut self, id: &str) {
        self.finish_streaming();
        if self
            .attempt
            .as_ref()
            .is_some_and(|attempt| attempt.id == id)
        {
            self.attempt = None;
        }
    }

    /// Finish the active attempt without removing output, including an incomplete
    /// reply retained after a terminal error or run ending.
    pub fn finish_attempt(&mut self) {
        self.finish_streaming();
        self.attempt = None;
    }

    /// Remove the active attempt's provisional output, preserving notices and
    /// tool calls that have begun execution. An absent id names the active attempt.
    /// An unknown or completed message id leaves the buffer unchanged.
    pub fn discard_attempt(&mut self, id: Option<&str>) {
        let Some(attempt) = self.attempt.as_ref() else {
            return;
        };
        if id.is_some_and(|id| attempt.id != id) {
            return;
        }
        let attempt = self.attempt.take().expect("active attempt");
        self.unshown.clear();
        let mut removed = vec![false; self.blocks.len()];
        for index in attempt.blocks {
            removed[index] = !matches!(self.blocks[index].as_ref(), Block::ToolCall { phase, .. }
                if !matches!(phase, ToolPhase::Streaming | ToolPhase::Queued));
        }
        if !removed.iter().any(|removed| *removed) {
            return;
        }
        let topology = self.tool_topology();
        if let Some(top) = self.scroll {
            let mut old_row = 0usize;
            let mut new_row = 0usize;
            let mut old_above: Option<usize> = None;
            let mut new_above: Option<usize> = None;
            let mut mapped = None;
            for index in (0..self.blocks.len()).filter(|&i| !topology.is_hidden(i)) {
                if let Some(above) = old_above {
                    old_row += gap_between(&self.blocks[above], &self.blocks[index]);
                }
                let height = self.block_heights[index].map_or(1, |(_, h)| usize::from(h));
                if !removed[index] {
                    if let Some(above) = new_above {
                        new_row += gap_between(&self.blocks[above], &self.blocks[index]);
                    }
                    if mapped.is_none() && top < old_row + height {
                        mapped = Some(new_row + top.saturating_sub(old_row));
                    }
                    new_above = Some(index);
                    new_row += height;
                } else if mapped.is_none() && top < old_row + height {
                    mapped = Some(new_row);
                }
                old_above = Some(index);
                old_row += height;
            }
            self.scroll = Some(mapped.unwrap_or(new_row));
        }
        let mut indices = vec![None; self.blocks.len()];
        let mut kept = 0;
        for (index, removed) in removed.iter().enumerate() {
            if !removed {
                indices[index] = Some(kept);
                kept += 1;
            }
        }
        if let Some(short) = &mut self.short_turn {
            short.at -= removed[..short.at]
                .iter()
                .filter(|removed| **removed)
                .count();
        }
        let mut index = 0;
        self.blocks.retain(|_| {
            let keep = !removed[index];
            index += 1;
            keep
        });
        self.total_text_bytes = self.blocks.iter().map(|block| block.text_bytes()).sum();
        self.focus = self.focus.and_then(|index| indices[index]);
        self.last_drawn_focus = self.last_drawn_focus.and_then(|index| indices[index]);
        self.last_user_focus = self.last_user_focus.and_then(|index| indices[index]);
        self.last_block_screen_rows.clear();
        self.last_block_virtual_rows.clear();
        self.last_mark_hit = None;
        self.stream_dirty_since = None;
        self.clear_block_caches();
        self.block_heights.resize(self.blocks.len(), None);
        self.block_render_lines.resize(self.blocks.len(), None);
        self.cache_clears = self.cache_clears.wrapping_add(1);
    }

    /// Add media emitted by the provider, subject to the active attempt's rollback.
    pub fn push_provider_media(&mut self, text: impl Into<String>) {
        let index = self.blocks.len();
        self.push_custom("kage:image", text, false);
        if let Some(attempt) = &mut self.attempt {
            attempt.blocks.push(index);
        }
    }

    /// Push a fully-formed user prompt.
    pub fn push_user(&mut self, text: impl Into<String>) {
        self.push_block(Block::User { text: text.into() });
    }

    /// Begin a streaming assistant block. Subsequent deltas append to it
    /// via [`Self::append_assistant_delta`].
    pub fn begin_assistant(&mut self) {
        self.push_block(Block::Assistant {
            text: String::new(),
            live: true,
        });
    }

    /// Append text to the most recent assistant block. If no live
    /// assistant block exists, a fresh one is started.
    pub fn append_assistant_delta(&mut self, delta: &str) {
        if !self.last_is_live_assistant() {
            self.begin_assistant();
        }
        if let Some(Block::Assistant { text, .. }) = self.blocks.last_mut().map(Arc::make_mut) {
            text.push_str(delta);
        }
        self.total_text_bytes += delta.len();
        self.mark_stream_dirty();
    }

    /// Append text of a reply that streams in. In a provider message, a
    /// burst is shown over several steps, see [`Self::show_more`].
    pub fn stream_assistant_delta(&mut self, delta: &str, now: Instant) {
        if self.attempt.is_none() || !crate::view::motion() {
            self.append_assistant_delta(delta);
            return;
        }
        if !self.last_is_live_assistant() {
            self.begin_assistant();
        }
        if self.unshown.is_empty() {
            self.next_step = Some(self.next_step.map_or(now, |at| at.max(now)));
        }
        self.unshown.push_str(delta);
        self.show_more(now);
    }

    /// Show the next part of a paced reply when it is due. Returns
    /// whether anything was shown.
    pub(crate) fn show_more(&mut self, now: Instant) -> bool {
        let Some(due) = self.next_step.filter(|at| *at <= now) else {
            return false;
        };
        if self.unshown.is_empty() {
            return false;
        }
        let step = reply::next_characters(self.unshown.chars().count(), now - due);
        let end = self.unshown.char_indices().nth(step);
        let rest = self
            .unshown
            .split_off(end.map_or(self.unshown.len(), |(at, _)| at));
        let shown = std::mem::replace(&mut self.unshown, rest);
        self.append_assistant_delta(&shown);
        self.invalidate_last_block_caches();
        self.stream_dirty_since = None;
        self.next_step = Some(now + reply::STEP);
        true
    }

    /// When [`Self::show_more`] has more to show.
    pub(crate) fn show_more_at(&self) -> Option<Instant> {
        self.next_step.filter(|_| !self.unshown.is_empty())
    }

    /// Begin a streaming thinking block. It starts folded, showing only
    /// its last lines while it streams.
    pub fn begin_thinking(&mut self) {
        self.push_block(Block::Thinking {
            text: String::new(),
            folded: true,
            live: true,
            started_at: Instant::now(),
            duration_ms: None,
            pinned: false,
        });
    }

    /// Ages the live thinking block's start instant, so a test can
    /// record a known duration without sleeping.
    #[cfg(test)]
    pub(crate) fn age_live_thinking(&mut self, age: Duration) {
        for block in &mut self.blocks {
            if let Block::Thinking {
                live: true,
                started_at,
                ..
            } = Arc::make_mut(block)
                && let Some(aged) = started_at.checked_sub(age)
            {
                *started_at = aged;
            }
        }
    }

    /// Ages the pending streaming-edit marker past any reparse
    /// throttle, so a test's next render must rebuild without
    /// sleeping.
    #[cfg(test)]
    pub(crate) fn age_stream_edits(&mut self, age: Duration) {
        if let Some(since) = self.stream_dirty_since {
            self.stream_dirty_since = since.checked_sub(age).or(self.stream_dirty_since);
        }
    }

    /// Installs small scrollback caps so tests drive compaction at
    /// kilobyte scale. Production sizing never sees this.
    #[cfg(test)]
    pub(crate) fn set_cap_overrides(&mut self, max_blocks: usize, max_bytes: usize) {
        self.cap_overrides = Some((max_blocks, max_bytes));
    }

    /// Append text to the most recent thinking block.
    pub fn append_thinking_delta(&mut self, delta: &str) {
        if !self.last_is_live_thinking() {
            self.begin_thinking();
        }
        if let Some(Block::Thinking { text, .. }) = self.blocks.last_mut().map(Arc::make_mut) {
            text.push_str(delta);
        }
        self.total_text_bytes += delta.len();
        self.mark_stream_dirty();
    }

    /// Push a finished, folded thinking block as replayed from history,
    /// with the duration the session recorded for it, if any.
    pub fn push_thinking(&mut self, text: impl Into<String>, duration_ms: Option<u64>) {
        self.push_block(Block::Thinking {
            text: text.into(),
            folded: true,
            live: false,
            started_at: Instant::now(),
            duration_ms,
            pinned: false,
        });
    }

    /// Record that the live last block grew without dropping its
    /// render caches: the stale lines keep serving until
    /// [`STREAM_REPARSE_THROTTLE`] elapses, then the cache readers
    /// force one rebuild. Version still bumps so the render loop
    /// wakes and repaints from the (possibly stale) cache.
    pub(crate) fn mark_stream_dirty(&mut self) {
        self.stream_dirty_since.get_or_insert_with(Instant::now);
        self.output_serial += 1;
        self.bump_version();
    }

    /// Add a tool-call block in [`ToolPhase::Streaming`]. The header
    /// summary and the pretty-printed input are derived from `input`.
    pub fn push_tool_call(
        &mut self,
        call_id: impl Into<String>,
        name: impl Into<String>,
        input: serde_json::Value,
    ) {
        let name = name.into();
        self.push_block(Block::ToolCall {
            call_id: call_id.into(),
            input_summary: crate::events::summarize_input(&name, &input),
            input_pretty: pretty_input(&input),
            name,
            input: Arc::new(input),
            folded: true,
            phase: ToolPhase::Streaming,
            progress: String::new(),
            started_at: Instant::now(),
            diff: None,
            diff_page: 0,
        });
    }

    /// Insert a tool-call block, or refresh the input of the open one
    /// (no result yet) with the same `call_id` in place. Used for progressive
    /// argument streaming: the placeholder created from the first
    /// [`kage_core::LoopEvent::ToolCallArgsDelta`] is updated as more
    /// arguments arrive and finalized by the authoritative
    /// [`kage_core::LoopEvent::ToolCallStart`]. The fold state, phase
    /// and start time of an existing block are preserved.
    pub fn upsert_tool_call(
        &mut self,
        call_id: impl Into<String>,
        name: impl Into<String>,
        input: serde_json::Value,
    ) {
        let call_id = call_id.into();
        let name = name.into();
        if self.attempt.as_ref().is_some_and(|attempt| {
            !self.blocks.iter().enumerate().rev().find(|(_, block)| {
                matches!(block.as_ref(), Block::ToolCall { call_id: id, .. } | Block::ToolResult { call_id: id, .. } if id == &call_id)
            }).is_some_and(|(index, _)| attempt.blocks.contains(&index))
        }) {
            self.push_tool_call(call_id, name, input);
            return;
        }
        let before = self.tool_call_text_bytes(&call_id);
        let Some(Block::ToolCall {
            name: n,
            input_summary,
            input_pretty,
            input: i,
            ..
        }) = self.open_tool_call_mut(&call_id)
        else {
            self.push_tool_call(call_id, name, input);
            return;
        };
        *input_summary = crate::events::summarize_input(&name, &input);
        *input_pretty = pretty_input(&input);
        *n = name;
        *i = Arc::new(input);
        self.reaccount(&call_id, before);
        self.invalidate_pair_height(&call_id);
        self.bump_version();
    }

    /// Refresh the input of the call `call_id`, keeping its name. An
    /// update that carries input but no title, as kage's own streamed
    /// fragments do, must not blank the header. No-op for an unknown
    /// id.
    pub fn refresh_tool_input(&mut self, call_id: impl Into<String>, input: serde_json::Value) {
        let call_id = call_id.into();
        let before = self.tool_call_text_bytes(&call_id);
        let Some(Block::ToolCall {
            name,
            input_summary,
            input_pretty,
            input: i,
            ..
        }) = self.open_tool_call_mut(&call_id)
        else {
            return;
        };
        *input_summary = crate::events::summarize_input(name, &input);
        *input_pretty = pretty_input(&input);
        *i = Arc::new(input);
        self.reaccount(&call_id, before);
        self.invalidate_pair_height(&call_id);
        self.bump_version();
    }

    /// Move the call `call_id` to `phase`. Entering
    /// [`ToolPhase::Running`] restarts its timer. No-op for an unknown
    /// id.
    pub fn set_tool_phase(&mut self, call_id: &str, phase: ToolPhase) {
        let Some(Block::ToolCall {
            phase: p,
            started_at,
            ..
        }) = self.open_tool_call_mut(call_id)
        else {
            return;
        };
        *p = phase;
        if phase == ToolPhase::Running {
            *started_at = Instant::now();
        }
        self.invalidate_pair_height(call_id);
        self.bump_version();
    }

    /// The phase of the open tool call `call_id`, if it is still
    /// shown.
    #[must_use]
    pub fn tool_phase(&self, call_id: &str) -> Option<ToolPhase> {
        match self.open_tool_call(call_id) {
            Some(Block::ToolCall { phase, .. }) => Some(*phase),
            _ => None,
        }
    }

    /// Show `diff` as the change of the open call `call_id`. No-op for an
    /// unknown id.
    pub fn set_tool_diff(&mut self, call_id: &str, diff: EditDiff) {
        let before = self.tool_call_text_bytes(call_id);
        let Some(Block::ToolCall { diff: d, .. }) = self.open_tool_call_mut(call_id) else {
            return;
        };
        *d = Some(Arc::new(diff));
        self.reaccount(call_id, before);
        self.invalidate_pair_height(call_id);
        self.bump_version();
    }

    /// Show the change the result of the open `edit` call `call_id` reports
    /// in its `structured` value. No-op for another tool or a result
    /// without one.
    pub fn set_edit_result(&mut self, call_id: &str, structured: Option<&serde_json::Value>) {
        let edit = matches!(
            self.open_tool_call(call_id),
            Some(Block::ToolCall { name, .. }) if name == "edit"
        );
        if let Some(diff) = structured.filter(|_| edit).and_then(EditDiff::from_result) {
            self.set_tool_diff(call_id, diff);
        }
    }

    /// Show the page of a large unfolded diff that is `delta` pages from the
    /// one on screen, in the focused block, else in the newest block that
    /// has pages. The view moves to its top. Returns whether a page turned.
    pub fn turn_diff_page(&mut self, delta: isize) -> bool {
        let pages = |block: &Block| match block {
            Block::ToolCall {
                folded: false,
                diff: Some(diff),
                diff_page,
                ..
            } => Some((*diff_page, diff.pages())).filter(|(_, pages)| *pages > 1),
            _ => None,
        };
        let has_pages = |at: &usize| {
            self.blocks
                .get(*at)
                .is_some_and(|block| pages(block).is_some())
        };
        let newest = || (0..self.blocks.len()).rev().find(has_pages);
        let Some(at) = self.focus.filter(has_pages).or_else(newest) else {
            return false;
        };
        let Some((page, count)) = pages(&self.blocks[at]) else {
            return false;
        };
        let turned = page.saturating_add_signed(delta).min(count - 1);
        if turned == page {
            return false;
        }
        if let Block::ToolCall { diff_page, .. } = Arc::make_mut(&mut self.blocks[at]) {
            *diff_page = turned;
        }
        self.invalidate_height(at);
        self.focus = Some(at);
        self.last_user_focus = None;
        self.bump_fold_generation();
        self.bump_version();
        true
    }

    /// Replace the progress text of the call `call_id` with the latest
    /// tool update. No-op for an unknown id.
    pub fn set_tool_progress(&mut self, call_id: &str, text: impl Into<String>) {
        let before = self.tool_call_text_bytes(call_id);
        let Some(Block::ToolCall { progress, .. }) = self.open_tool_call_mut(call_id) else {
            return;
        };
        *progress = text.into();
        self.reaccount(call_id, before);
        self.invalidate_pair_height(call_id);
        self.bump_version();
    }

    /// Set how long the call `call_id` took, once its result is in.
    /// No-op while the newest call with that id has no result.
    pub fn set_tool_duration(&mut self, call_id: &str, ms: u64) {
        let newest = self.blocks.iter_mut().rev().find(|b| match b.as_ref() {
            Block::ToolCall { call_id: cid, .. } | Block::ToolResult { call_id: cid, .. } => {
                cid == call_id
            }
            _ => false,
        });
        let Some(Block::ToolResult { duration_ms, .. }) = newest.map(Arc::make_mut) else {
            return;
        };
        if *duration_ms == Some(ms) {
            return;
        }
        *duration_ms = Some(ms);
        self.invalidate_pair_height(call_id);
        self.bump_version();
    }

    /// Mark every call that has not finished as
    /// [`ToolPhase::Interrupted`], so nothing keeps animating after a
    /// run ends.
    pub fn interrupt_running_tools(&mut self) {
        let mut changed = Vec::new();
        for (i, block) in self.blocks.iter_mut().enumerate() {
            if !matches!(
                block.as_ref(),
                Block::ToolCall {
                    phase: ToolPhase::Streaming
                        | ToolPhase::Queued
                        | ToolPhase::Waiting
                        | ToolPhase::Approved
                        | ToolPhase::Running,
                    ..
                }
            ) {
                continue;
            }
            if let Block::ToolCall { phase, .. } = Arc::make_mut(block) {
                *phase = ToolPhase::Interrupted;
                changed.push(i);
            }
        }
        for i in changed {
            self.invalidate_height(i);
        }
    }

    /// Settle every call the agent never confirmed as
    /// [`ToolPhase::Done`], leaving permission-gated rows (waiting,
    /// approved) alone: the run ended on its own, so a call it
    /// announced but never closed out finished with it. An agent that
    /// reports no terminal status for a call would otherwise read as
    /// interrupted on a run that completed.
    pub fn settle_run_tools(&mut self) {
        let mut changed = Vec::new();
        for (i, block) in self.blocks.iter_mut().enumerate() {
            if !matches!(
                block.as_ref(),
                Block::ToolCall {
                    phase: ToolPhase::Streaming | ToolPhase::Queued | ToolPhase::Running,
                    ..
                }
            ) {
                continue;
            }
            if let Block::ToolCall { phase, .. } = Arc::make_mut(block) {
                *phase = ToolPhase::Done;
                changed.push(i);
            }
        }
        for i in changed {
            self.invalidate_height(i);
        }
    }

    /// Give every finished `edit` call without a line diff one, from
    /// its file as `read` returns it by path. Each file is read once.
    /// A call whose file does not hold its new text shows the change
    /// its input describes.
    pub fn annotate_edits(&mut self, read: impl Fn(&str) -> Option<String>) {
        use kage_core::diff::EditSide;
        let mut files: HashMap<String, Option<String>> = HashMap::new();
        let mut changed = Vec::new();
        let mut added_bytes = 0usize;
        for (i, block) in self.blocks.iter_mut().enumerate() {
            let Block::ToolCall {
                name,
                input,
                phase: ToolPhase::Done,
                diff: None,
                ..
            } = &**block
            else {
                continue;
            };
            if name != "edit" {
                continue;
            }
            let path = input.get("path").and_then(serde_json::Value::as_str);
            let content = path.and_then(|path| {
                files
                    .entry(path.to_owned())
                    .or_insert_with(|| read(path))
                    .as_deref()
            });
            let diff = content
                .and_then(|content| EditDiff::from_file(input, content, EditSide::After))
                .unwrap_or_else(|| EditDiff::from_input(input));
            added_bytes += diff.text_bytes();
            let Block::ToolCall { diff: slot, .. } = Arc::make_mut(block) else {
                continue;
            };
            *slot = Some(Arc::new(diff));
            changed.push(i);
        }
        self.total_text_bytes += added_bytes;
        for i in changed {
            self.invalidate_height(i);
        }
    }

    /// The newest call `call_id` that has no result yet. Providers may
    /// reuse ids across turns, so a call already answered never matches.
    /// The returned block is uniquely owned by this buffer, so writes
    /// never disturb a snapshot's copy.
    fn open_tool_call_mut(&mut self, call_id: &str) -> Option<&mut Block> {
        let idx = self.blocks.iter().rposition(|b| match b.as_ref() {
            Block::ToolCall { call_id: cid, .. } | Block::ToolResult { call_id: cid, .. } => {
                cid == call_id
            }
            _ => false,
        })?;
        if !matches!(self.blocks[idx].as_ref(), Block::ToolCall { .. }) {
            return None;
        }
        Some(Arc::make_mut(&mut self.blocks[idx]))
    }

    /// The open tool call `call_id`, if it is still shown.
    fn open_tool_call(&self, call_id: &str) -> Option<&Block> {
        let idx = self.blocks.iter().rposition(|b| match b.as_ref() {
            Block::ToolCall { call_id: cid, .. } | Block::ToolResult { call_id: cid, .. } => {
                cid == call_id
            }
            _ => false,
        })?;
        let block = self.blocks[idx].as_ref();
        matches!(block, Block::ToolCall { .. }).then_some(block)
    }

    /// Add a tool-result block. Looks up the open tool call with the
    /// same id to copy its name, record how long it ran, and move it to
    /// its final phase: done, failed, denied or interrupted. A call
    /// that never started running records no duration.
    pub fn push_tool_result(
        &mut self,
        call_id: impl Into<String>,
        output: impl Into<String>,
        is_error: bool,
    ) {
        let call_id = call_id.into();
        let duration_ms = match self.open_tool_call(&call_id) {
            Some(Block::ToolCall {
                phase: ToolPhase::Running,
                started_at,
                ..
            }) => Some(elapsed_ms(*started_at)),
            _ => None,
        };
        self.push_tool_result_with_duration(call_id, output, is_error, duration_ms);
    }

    /// Add a tool-result block with an explicit duration (or `None` if
    /// timing was not recorded, e.g. during session replay where the
    /// original timing is not preserved on disk).
    pub fn push_tool_result_with_duration(
        &mut self,
        call_id: impl Into<String>,
        output: impl Into<String>,
        is_error: bool,
        duration_ms: Option<u64>,
    ) {
        let call_id = call_id.into();
        let output = truncate_tool_output(output.into());
        let name = match self.open_tool_call_mut(&call_id) {
            Some(Block::ToolCall { name, phase, .. }) => {
                *phase = result_phase(*phase, &output, is_error);
                name.clone()
            }
            _ => String::new(),
        };
        self.push_block(Block::ToolResult {
            call_id: call_id.clone(),
            name,
            output,
            is_error,
            folded: true,
            duration_ms,
        });
        // The matching ToolCall now renders as a merged composite, so
        // its previously-cached unmerged height is wrong.
        self.invalidate_pair_height(&call_id);
    }

    /// Add a plugin-defined custom block.
    pub fn push_custom(&mut self, kind: impl Into<String>, text: impl Into<String>, folded: bool) {
        self.push_block(Block::Custom {
            kind: kind.into(),
            text: text.into(),
            folded,
        });
    }

    /// Close `turn`, the one since the last prompt, which was done `at`, with a
    /// line on its time and the files it changed. A short turn that
    /// changed nothing gets none.
    pub fn close_turn(&mut self, turn: Option<String>, took_ms: u64, at: DateTime<Local>) {
        const WORTH_A_LINE_MS: u64 = 30_000;
        let mut files = HashSet::new();
        let (mut added, mut removed) = (0, 0);
        for block in self.blocks.iter().rev() {
            match block.as_ref() {
                Block::User { .. } => break,
                Block::ToolCall {
                    name,
                    input,
                    phase: ToolPhase::Done,
                    diff,
                    ..
                } if matches!(name.as_str(), "edit" | "write") => {
                    let Some(path) = input.get("path").and_then(serde_json::Value::as_str) else {
                        continue;
                    };
                    files.insert(path.to_owned());
                    if name == "write" {
                        let content = input.get("content").and_then(serde_json::Value::as_str);
                        added += content.map_or(0, |text| text.lines().count());
                        continue;
                    }
                    let parsed;
                    let diff = if let Some(diff) = diff {
                        diff.as_ref()
                    } else {
                        parsed = EditDiff::from_input(input);
                        &parsed
                    };
                    added += diff.added;
                    removed += diff.removed;
                }
                _ => {}
            }
        }
        let done = done_at(at, Local::now().date_naive());
        let text = turn_text(took_ms, &done, files.len(), (added, removed));
        self.short_turn = None;
        if took_ms >= WORTH_A_LINE_MS || !files.is_empty() {
            let fields = Vec::new();
            self.push_block(Block::Turn { turn, text, fields });
        } else if let Some(turn) = turn {
            let at = self.blocks.len();
            self.short_turn = Some(ShortTurn { turn, text, at });
        }
    }

    /// Show a field on the line that closes `turn`, or remove it. A turn too
    /// short for a line gets one. A turn that is not here stays out.
    pub fn set_turn_field(&mut self, turn: &str, field: TurnField) {
        let line = self.blocks.iter().rposition(
            |block| matches!(block.as_ref(), Block::Turn { turn: Some(name), .. } if name == turn),
        );
        if let Some(idx) = line {
            let block = Arc::make_mut(&mut self.blocks[idx]);
            self.total_text_bytes -= block.text_bytes();
            if let Block::Turn { fields, .. } = block {
                field.put(fields);
            }
            self.total_text_bytes += block.text_bytes();
            self.invalidate_height(idx);
            return;
        }
        if field.text.is_empty() {
            return;
        }
        if let Some(short) = self.short_turn.take_if(|short| short.turn == turn) {
            let line = Block::Turn {
                turn: Some(short.turn),
                text: short.text,
                fields: vec![field],
            };
            self.insert_block(short.at, line);
        }
    }

    /// Put `block` in front of the one at `at`, or at the end.
    fn insert_block(&mut self, at: usize, block: Block) {
        if at >= self.blocks.len() {
            self.push_block(block);
            return;
        }
        let moved = |index: usize| index + usize::from(index >= at);
        self.total_text_bytes += block.text_bytes();
        self.blocks.insert(at, Arc::new(block));
        self.block_heights.insert(at, None);
        self.block_render_lines.insert(at, None);
        if let Some(attempt) = &mut self.attempt {
            for index in &mut attempt.blocks {
                *index = moved(*index);
            }
        }
        self.focus = self.focus.map(moved);
        self.last_drawn_focus = self.last_drawn_focus.map(moved);
        self.last_user_focus = self.last_user_focus.map(moved);
        for (index, ..) in &mut self.last_block_screen_rows {
            *index = moved(*index);
        }
        for (index, ..) in &mut self.last_block_virtual_rows {
            *index = moved(*index);
        }
        self.bump_epoch();
        self.bump_version();
    }

    /// Replace the text of the last block when it is an unfolded
    /// custom block of `kind`, otherwise push a new one. Keeps a burst
    /// of status notices, such as provider retries, to one line.
    pub fn replace_or_push_custom(&mut self, kind: &str, text: impl Into<String>) {
        if let Some(last) = self.blocks.last_mut()
            && matches!(
                last.as_ref(),
                Block::Custom {
                    kind: k,
                    ..
                } if k == kind
            )
        {
            let Block::Custom { text: t, .. } = Arc::make_mut(last) else {
                unreachable!("just matched a custom block");
            };
            let text = text.into();
            self.total_text_bytes += text.len();
            self.total_text_bytes -= t.len();
            *t = text;
            self.invalidate_last_block_caches();
        } else {
            self.push_custom(kind, text, false);
        }
    }

    /// Replace the text of the newest custom block of `kind` that `pick`
    /// accepts, otherwise push a new one. Keeps a block that is still
    /// live, such as a running shell command, in one place.
    pub fn replace_custom_where(
        &mut self,
        kind: &str,
        pick: impl Fn(&str) -> bool,
        text: impl Into<String>,
    ) {
        let found = self.blocks.iter().rposition(
            |b| matches!(b.as_ref(), Block::Custom { kind: k, text: t, .. } if k == kind && pick(t)),
        );
        if let Some(idx) = found {
            let Block::Custom { text: t, .. } = Arc::make_mut(&mut self.blocks[idx]) else {
                unreachable!("matched a custom block above");
            };
            let text = text.into();
            self.total_text_bytes += text.len();
            self.total_text_bytes -= t.len();
            *t = text;
            self.invalidate_height(idx);
        } else {
            self.push_custom(kind, text, false);
        }
    }

    /// Mark the most recent live (assistant or thinking) block as
    /// finished, showing what is left of it. No-op if there is no
    /// streaming block.
    pub fn finish_streaming(&mut self) {
        let unshown = std::mem::take(&mut self.unshown);
        if !unshown.is_empty() {
            self.append_assistant_delta(&unshown);
        }
        self.next_step = None;
        if let Some(last) = self.blocks.last_mut() {
            Arc::make_mut(last).finish();
        }
        // Finishing folds a thinking block and drops the live markdown
        // renderer, so the cached lines are stale.
        self.invalidate_last_block_caches();
        self.stream_dirty_since = None;
    }

    /// Toggle the fold state of the block at `index`. Returns whether
    /// the toggle had any effect (false if `index` is out of range or
    /// the block is not foldable).
    ///
    /// When the toggled block is one half of a tool-call/result pair,
    /// the matching half is set to the same fold state, so one `zo`
    /// collapses or expands the visible composite. A call grouped into
    /// an `Explored` row toggles the row's first call: unfolding it
    /// shows the group's calls individually, folding it groups them
    /// again.
    pub fn toggle_fold(&mut self, index: usize) -> bool {
        let index = self
            .tool_topology()
            .head_of_member
            .get(&index)
            .copied()
            .unwrap_or(index);
        let Some(block) = self.blocks.get_mut(index) else {
            return false;
        };
        if !block.is_foldable() {
            return false;
        }
        Arc::make_mut(block).toggle_fold();
        self.invalidate_height(index);
        if let Block::ToolCall {
            call_id, folded, ..
        }
        | Block::ToolResult {
            call_id, folded, ..
        } = self.blocks[index].as_ref()
        {
            let (call_id, folded) = (call_id.clone(), *folded);
            self.set_call_folded(&call_id, folded);
        }
        self.bump_fold_generation();
        true
    }

    /// Fold or unfold both halves of the tool call `call_id`.
    fn set_call_folded(&mut self, call_id: &str, folded: bool) {
        for block in &mut self.blocks {
            let hit = matches!(
                block.as_ref(),
                Block::ToolCall {
                    call_id: cid,
                    ..
                }
                | Block::ToolResult {
                    call_id: cid,
                    ..
                } if cid == call_id
            );
            if !hit {
                continue;
            }
            match Arc::make_mut(block) {
                Block::ToolCall { folded: f, .. } | Block::ToolResult { folded: f, .. } => {
                    *f = folded;
                }
                _ => {}
            }
        }
        self.invalidate_pair_height(call_id);
        self.bump_version();
    }

    /// Set the fold state on every foldable block.
    pub fn set_all_folded(&mut self, folded: bool) {
        let mut invalidated: Vec<usize> = Vec::new();
        for (i, block) in self.blocks.iter_mut().enumerate() {
            if !matches!(
                block.as_ref(),
                Block::Thinking { .. }
                    | Block::ToolCall { .. }
                    | Block::ToolResult { .. }
                    | Block::Custom { .. }
            ) {
                continue;
            }
            match Arc::make_mut(block) {
                Block::Thinking { folded: f, .. }
                | Block::ToolCall { folded: f, .. }
                | Block::ToolResult { folded: f, .. }
                | Block::Custom { folded: f, .. } => {
                    *f = folded;
                    invalidated.push(i);
                }
                _ => {}
            }
        }
        for i in invalidated {
            self.invalidate_height(i);
        }
        self.bump_fold_generation();
    }

    fn bump_fold_generation(&mut self) {
        self.fold_generation = self.fold_generation.wrapping_add(1);
    }

    /// Drop a leading custom block of `kind`, if the buffer starts with
    /// one. An opening-window notice becomes wrong once an older page
    /// is prepended in front of the content it described.
    pub(crate) fn remove_leading_custom(&mut self, kind: &str) -> bool {
        let leading = matches!(
            self.blocks.first().map(Arc::as_ref),
            Some(Block::Custom { kind: k, .. }) if k == kind
        );
        if !leading {
            return false;
        }
        let removed = self.compact_frontier(1) > 0;
        if removed && self.history_window_blocks > 0 {
            self.history_window_blocks -= 1;
        }
        removed
    }

    /// Drain the buffer's blocks, resetting scroll and focus to zero.
    /// Useful for `kage resume` and tests. Focus must go too: a stale
    /// index past the (now empty) block list would panic the next
    /// render, and `set_focus`'s range check never sees this path.
    pub fn clear(&mut self) {
        self.blocks.clear();
        self.short_turn = None;
        self.attempt = None;
        self.unshown.clear();
        self.total_text_bytes = 0;
        self.clear_block_caches();
        self.scroll = None;
        self.history_paging = false;
        self.history_base = None;
        self.history_pages.clear();
        self.history_window_blocks = 0;
        self.history_window_end = None;
        self.history_seeded = false;
        self.prepend_anchor = None;
        self.focus = None;
        self.last_drawn_focus = None;
        self.last_user_focus = None;
        self.stream_dirty_since = None;
    }

    /// Take ownership of the blocks, leaving the buffer empty. Focus
    /// and scroll reset for the same reason as [`Self::clear`].
    pub fn take(&mut self) -> Vec<Arc<Block>> {
        self.short_turn = None;
        self.attempt = None;
        self.scroll = None;
        self.history_paging = false;
        self.history_base = None;
        self.history_pages.clear();
        self.history_window_blocks = 0;
        self.history_window_end = None;
        self.history_seeded = false;
        self.prepend_anchor = None;
        self.focus = None;
        self.last_drawn_focus = None;
        self.last_user_focus = None;
        self.stream_dirty_since = None;
        self.total_text_bytes = 0;
        self.clear_block_caches();
        mem::take(&mut self.blocks)
    }

    /// Enforce [`MAX_BLOCKS`] and [`MAX_BYTES`]. Returns the number of
    /// blocks dropped (zero when under both caps). Both caps resolve
    /// into one drop frontier in a single pass, then the blocks drain
    /// once: the count cap starts the frontier at `len - max_blocks`
    /// and the byte cap walks it forward while the kept text still
    /// exceeds the byte cap, never below the newest block, so one
    /// oversized block is retained rather than erased. UI-
    /// thread only: it shifts every block index, so it must run before a
    /// draw snapshots the buffer; the version bump it performs makes
    /// index-bearing caches elsewhere (the search-match list) rebuild
    /// themselves.
    ///
    /// Not to be confused with the agent loop's context compaction:
    /// that compacts the *session history* against the token budget;
    /// this only trims *rendered scrollback*. A viewport browsing an
    /// older page keeps every block until it follows the newest output
    /// again, so the page just loaded is not the first thing dropped;
    /// the byte cap still applies. When the frontier reaches the
    /// opening window, the whole window drops at once and the cursor
    /// moves to its end, so the next page fetches what was dropped
    /// instead of skipping it.
    pub(crate) fn trim_scrollback(&mut self) -> usize {
        let (mut max_blocks, max_bytes) = cap_limits(self);
        if self.history_paging {
            max_blocks = usize::MAX;
        }
        let k = self.drop_frontier(max_blocks, max_bytes);
        if k == 0 {
            return 0;
        }
        let page_blocks: usize = self.history_pages.iter().map(|(blocks, _)| *blocks).sum();
        if self.history_window_blocks > 0
            && k > page_blocks
            && let Some(end) = self.history_window_end
        {
            let window_end = page_blocks + self.history_window_blocks;
            let mut total = self.compact_frontier(k.max(window_end));
            self.history_pages.clear();
            self.history_window_blocks = 0;
            self.history_window_end = None;
            self.history_base = (end > 0).then_some(end);
            total += self.compact_frontier(self.drop_frontier(max_blocks, max_bytes));
            return total;
        }
        let mut total = self.compact_frontier(k);
        let mut dropped = total;
        while dropped > 0 {
            let Some(&(blocks, _)) = self.history_pages.front() else {
                break;
            };
            if dropped >= blocks {
                dropped -= blocks;
                self.history_pages.pop_front();
                continue;
            }
            let rest = blocks - dropped;
            let extra = self.compact_frontier(rest);
            total += extra;
            self.history_pages.pop_front();
            dropped = extra.saturating_sub(rest);
        }
        total
    }

    /// The prefix length [`Self::trim_scrollback`] must drop to keep
    /// the newest blocks under both caps. The count cap starts the
    /// frontier and the byte cap walks it forward while the kept text
    /// still exceeds the byte cap, never below the newest block, so
    /// one oversized block is retained rather than erased.
    fn drop_frontier(&self, max_blocks: usize, max_bytes: usize) -> usize {
        let len = self.blocks.len();
        let mut k = len.saturating_sub(max_blocks);
        let mut kept_bytes: usize = self.blocks[k..].iter().map(|b| b.text_bytes()).sum();
        while len - k > 1 && kept_bytes > max_bytes {
            kept_bytes -= self.blocks[k].text_bytes();
            k += 1;
        }
        k
    }

    /// The kept text bytes of the newest open call `call_id`, captured
    /// before an in-place text replacement.
    fn tool_call_text_bytes(&self, call_id: &str) -> usize {
        self.open_tool_call(call_id).map_or(0, Block::text_bytes)
    }

    /// Re-account the open call `call_id` after an in-place text
    /// change; `before` is what [`Self::tool_call_text_bytes`] read
    /// beforehand.
    fn reaccount(&mut self, call_id: &str, before: usize) {
        self.total_text_bytes += self.tool_call_text_bytes(call_id);
        self.total_text_bytes -= before;
    }

    /// Drop the oldest blocks so at most `cap` remain, keeping every
    /// [`Block::ToolResult`] with its call. A result always sits
    /// after its call (calls are pushed before their results), so
    /// the only pair a frontier can split is a dropped call whose
    /// result is still kept; the frontier extends past such results
    /// until none remain, preventing a merged composite from losing
    /// its call half (which would render as running forever). This
    /// can leave fewer than `cap` blocks. A pinned scroll anchor
    /// shifts up by the virtual rows the dropped blocks occupied so
    /// the viewport keeps showing the same content; uncached heights
    /// count one row (never measured). A pending prepend anchor is
    /// dropped because the drain renumbers its block. Following state
    /// is untouched.
    /// Production compaction goes through [`Self::trim_scrollback`];
    /// this arbitrary-cap form is the test seam for the frontier.
    #[cfg(test)]
    pub(crate) fn compact_to(&mut self, cap: usize) -> usize {
        let len = self.blocks.len();
        if len <= cap {
            return 0;
        }
        self.compact_frontier(len - cap)
    }

    /// Drop the oldest `k` blocks, extending the frontier past any
    /// kept result whose call is being dropped (see
    /// [`Self::compact_to`]), then apply the anchor, focus and cache
    /// shifts a single time. Every skipped block is counted toward
    /// the dropped bytes so [`Self::total_text_bytes`] stays equal
    /// to the survivors' byte sum.
    fn compact_frontier(&mut self, mut k: usize) -> usize {
        if k == 0 {
            return 0;
        }
        let mut dropped_bytes: usize = self.blocks[..k].iter().map(|b| b.text_bytes()).sum();
        loop {
            let dropped_calls: HashSet<&str> = self.blocks[..k]
                .iter()
                .filter_map(|b| match b.as_ref() {
                    Block::ToolCall { call_id, .. } => Some(call_id.as_str()),
                    _ => None,
                })
                .collect();
            let Some(next) = self.blocks[k..].iter().position(|b| match b.as_ref() {
                Block::ToolResult { call_id, .. } => dropped_calls.contains(call_id.as_str()),
                _ => false,
            }) else {
                break;
            };
            let old_k = k;
            k += next + 1;
            dropped_bytes += self.blocks[old_k..k]
                .iter()
                .map(|b| b.text_bytes())
                .sum::<usize>();
        }

        // Shift a pinned viewport anchor up by the virtual rows the
        // dropped blocks occupied so it keeps pointing at the same
        // content. Reads the height cache, so must precede the drain.
        self.prepend_anchor = None;
        if let Some(top) = self.scroll {
            let dropped_rows = self.dropped_block_rows(k);
            self.scroll = Some(top.saturating_sub(dropped_rows));
        }

        if let Some(attempt) = &mut self.attempt {
            attempt.blocks = attempt
                .blocks
                .iter()
                .filter_map(|index| index.checked_sub(k))
                .collect();
        }
        if let Some(short) = &mut self.short_turn {
            short.at = short.at.saturating_sub(k);
        }
        self.blocks.drain(0..k);
        self.block_heights.drain(0..k);
        self.block_render_lines.drain(0..k);
        self.total_text_bytes -= dropped_bytes;
        self.focus = self.focus.and_then(|f| f.checked_sub(k));
        self.last_drawn_focus = self.last_drawn_focus.and_then(|f| f.checked_sub(k));
        self.last_user_focus = self.last_user_focus.and_then(|f| f.checked_sub(k));
        renumber_after_compact(&mut self.last_block_screen_rows, k);
        renumber_after_compact(&mut self.last_block_virtual_rows, k);
        self.bump_epoch();
        self.bump_version();
        k
    }

    /// Virtual rows the `k` blocks dropped by [`Self::compact_to`]
    /// occupied, gaps included, best effort from the renderer's height
    /// cache. Must run before the cache drain.
    fn dropped_block_rows(&mut self, k: usize) -> usize {
        let topology = self.tool_topology();
        let mut rows = 0usize;
        let mut above: Option<usize> = None;
        for idx in (0..self.blocks.len()).filter(|&i| !topology.is_hidden(i)) {
            if let Some(prev) = above {
                rows += gap_between(&self.blocks[prev], &self.blocks[idx]);
            }
            if idx >= k {
                break;
            }
            rows += self.block_heights[idx].map_or(1, |(_, h)| usize::from(h));
            above = Some(idx);
        }
        rows
    }

    pub(crate) fn last_is_live_assistant(&self) -> bool {
        matches!(
            self.blocks.last().map(Arc::as_ref),
            Some(Block::Assistant { live: true, .. })
        )
    }

    pub(crate) fn last_is_live_thinking(&self) -> bool {
        matches!(
            self.blocks.last().map(Arc::as_ref),
            Some(Block::Thinking { live: true, .. })
        )
    }
}

/// Oldest bytes of a tool result kept verbatim when the result is
/// pushed.
const TOOL_OUTPUT_HEAD_BYTES: usize = 64 * 1024;
/// Newest bytes of a tool result kept verbatim when the result is
/// pushed.
const TOOL_OUTPUT_TAIL_BYTES: usize = 16 * 1024;

/// Bound a tool result's stored output: past the first
/// [`TOOL_OUTPUT_HEAD_BYTES`] plus the last [`TOOL_OUTPUT_TAIL_BYTES`]
/// bytes, one elision marker line replaces the middle. Rendering caps
/// a body at 500 lines and 256 KB anyway, so only extremely long tails
/// change what is shown. Cut points move back and forward to UTF-8
/// character boundaries, so multi-byte text never splits.
fn truncate_tool_output(output: String) -> String {
    if output.len() <= TOOL_OUTPUT_HEAD_BYTES + TOOL_OUTPUT_TAIL_BYTES {
        return output;
    }
    let head_end = floor_boundary(&output, TOOL_OUTPUT_HEAD_BYTES);
    let tail_start = ceil_boundary(&output, output.len() - TOOL_OUTPUT_TAIL_BYTES);
    format!(
        "{}\n[{} bytes elided]\n{}",
        &output[..head_end],
        tail_start - head_end,
        &output[tail_start..]
    )
}

/// The largest character boundary of `s` at or before `at`.
fn floor_boundary(s: &str, mut at: usize) -> usize {
    while !s.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// The smallest character boundary of `s` at or after `at`.
fn ceil_boundary(s: &str, mut at: usize) -> usize {
    while !s.is_char_boundary(at) {
        at += 1;
    }
    at
}

/// The phase a call in `phase` moves to when its result arrives. A
/// denied call stays denied. A call the loop cancelled, or whose
/// approval ended without an answer, reads as interrupted.
fn result_phase(phase: ToolPhase, output: &str, is_error: bool) -> ToolPhase {
    match phase {
        ToolPhase::Denied => ToolPhase::Denied,
        _ if is_error && output == TOOL_CANCELLED_TEXT => ToolPhase::Interrupted,
        ToolPhase::Waiting if is_error => ToolPhase::Interrupted,
        _ if is_error => ToolPhase::Failed,
        _ => ToolPhase::Done,
    }
}

/// Pretty-printed JSON for a tool input.
fn pretty_input(input: &serde_json::Value) -> String {
    serde_json::to_string_pretty(input).unwrap_or_else(|_| input.to_string())
}

/// Reindex a block-keyed row cache after `k` leading blocks were
/// dropped: entries for dropped blocks go, surviving indices shift.
fn renumber_after_prepend<T, U>(rows: &mut [(usize, T, U)], shift: usize) {
    for (index, ..) in rows.iter_mut() {
        *index += shift;
    }
}

fn renumber_after_compact<T, U>(rows: &mut Vec<(usize, T, U)>, k: usize) {
    rows.retain(|(i, ..)| *i >= k);
    for (i, ..) in rows.iter_mut() {
        *i -= k;
    }
}

/// The effective scrollback caps: the production constants, or the
/// override the cap tests install so compaction is driven at
/// kilobyte scale.
#[cfg(not(test))]
fn cap_limits(_: &Buffer) -> (usize, usize) {
    (MAX_BLOCKS, MAX_BYTES)
}

#[cfg(test)]
fn cap_limits(buffer: &Buffer) -> (usize, usize) {
    buffer.cap_overrides.unwrap_or((MAX_BLOCKS, MAX_BYTES))
}
