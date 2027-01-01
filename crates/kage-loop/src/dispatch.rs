//! Dispatch of tool calls produced by one assistant turn.
//!
//! Walks the [`PendingToolCall`] list from [`crate::stream::collect_turn`],
//! consults [`Hooks::before_tool_call`] for short-circuit, emits a
//! [`LoopEvent::ToolExecutionStart`] and executes the tool through the
//! registry, runs the result through [`Hooks::after_tool_call`],
//! emits a [`LoopEvent::ToolCallEnd`], and produces one tool-result message
//! per call to append to history. Calls run one at a time or, for a
//! parallel batch, on a bounded worker pool. A parallel call is finished
//! as soon as it completes, so its `ToolCallEnd` follows completion
//! order, while the result messages always keep input order.
//!
//! Dispatch is infallible: a call that never produced an output (cancel,
//! or a tool failure the loop cannot recover from) gets a synthesized
//! `is_error` result. The assistant message's `tool_use` blocks are
//! therefore always answered, in memory and in the persisted session, so a
//! resumed run never sends a provider a dangling `tool_use`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use crossbeam_channel::Sender;
use kage_core::environment::Environment;
use kage_core::event::{TOOL_CANCELLED_TEXT, edited_note};
use kage_core::permissions::PermissionAction;
use kage_core::secrets;
use kage_core::{
    CancelFlag, Content, Keep, LoopError, LoopEvent, MAX_STRUCTURED_BYTES, MediaSource, Message,
    MessageId, Modality, OutputLimits, Role, ToolCallId, ToolOutput, ToolUpdate,
};
use kage_tools::{ProgressSink, ToolContext, ToolError, ToolRegistry};

use crate::Hooks;
use crate::context::AgentContext;
use crate::stream::PendingToolCall;

/// What every tool call of a run starts with besides its input: whether
/// file paths stay under the workdir, the environment processes start
/// with, the session the run belongs to, and how much of its result enters
/// the conversation.
#[derive(Clone, Debug, Default)]
pub(crate) struct ToolScope {
    pub(crate) confine_paths: bool,
    pub(crate) env: Environment,
    pub(crate) session: Option<kage_core::SessionId>,
    pub(crate) read_rules: Arc<BTreeMap<String, PermissionAction>>,
    pub(crate) limits: OutputLimits,
    /// Where the whole text of a longer result goes.
    pub(crate) output_dir: Option<PathBuf>,
}

impl ToolScope {
    /// The scope of the run `cx` describes, whose tools keep to
    /// `read_rules` and whose results to `limits`.
    pub(crate) fn of(
        cx: &AgentContext,
        read_rules: BTreeMap<String, PermissionAction>,
        limits: OutputLimits,
    ) -> Self {
        Self {
            confine_paths: cx.confine_paths,
            env: cx.env.clone(),
            session: cx.session,
            read_rules: Arc::new(read_rules),
            limits,
            output_dir: cx.output_dir.clone(),
        }
    }

    /// The finished `output` of `call` as events and history carry it: the
    /// `note` of an edited call first, then the text within the limits.
    fn finish(
        &self,
        tools: &ToolRegistry,
        call: &PendingToolCall,
        note: Option<String>,
        output: ToolOutput,
    ) -> ToolOutput {
        let keep = tools
            .get(&call.name)
            .map_or_else(Keep::default, |tool| tool.keeps());
        let mut output = bound_extras(noted(output, note));
        output.text = self
            .limits
            .apply(output.text, keep, self.output_dir.as_deref(), &call.id.0);
        output
    }
}

/// Maximum worker threads per dispatch batch. Oversized batches run in
/// waves; result placement is index-keyed, so waves never reorder
/// messages.
const MAX_TOOL_WORKERS: usize = 8;

const MAX_TOOL_MEDIA_COUNT: usize = 8;
const MAX_TOOL_MEDIA_BYTES: usize = 32 * 1024 * 1024;
const MAX_UNKNOWN_NAME_BYTES: usize = 128;
const MAX_LISTED_TOOLS: usize = 20;
/// Capacity of the progress channel from tool threads to the loop
/// thread. A chattier tool blocks on its own emit (backpressure)
/// instead of growing the queue without bound while a slow host sink
/// consumes the events.
const PROGRESS_CAPACITY: usize = 256;

/// How long a cancelled batch waits for in-flight tools to report their
/// real results before the unreported calls are answered with
/// `Cancelled`. Tools that honor the cancel flag finish well inside
/// this window; a tool that ignores it only delays the batch by this
/// much, never blocks it.
const CANCEL_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// One recv slice inside the grace window, so the overall deadline is
/// checked often.
const GRACE_SLICE: std::time::Duration = std::time::Duration::from_millis(50);

/// Message from a tool thread to the dispatching loop thread.
enum Progress {
    Update(ToolCallId, ToolUpdate),
    Done(usize, Result<ToolOutput, LoopError>),
}

/// Progress sink handed to one tool call. Forwards each update to the loop
/// thread, which emits it as a [`LoopEvent::ToolUpdate`] while the tool is
/// still running.
struct ChannelSink {
    id: ToolCallId,
    tx: Sender<Progress>,
}

impl ProgressSink for ChannelSink {
    fn emit(&self, mut update: ToolUpdate) {
        update.content = secrets::redact(update.content);
        if let Some(structured) = &mut update.structured {
            secrets::redact_json(structured);
        }
        let _ = self.tx.send(Progress::Update(self.id.clone(), update));
    }
}

/// Reports the result of the call at `index`. When dropped without a
/// report, as on panic, it reports an error for that call instead.
struct DoneOnDrop {
    index: usize,
    tx: Sender<Progress>,
    reported: bool,
}

impl DoneOnDrop {
    fn report(mut self, result: Result<ToolOutput, LoopError>) {
        self.reported = true;
        let _ = self.tx.send(Progress::Done(self.index, result));
    }
}

impl Drop for DoneOnDrop {
    fn drop(&mut self) {
        if !self.reported {
            let _ = self.tx.send(Progress::Done(
                self.index,
                Err(LoopError::Other {
                    message: "tool thread panicked".into(),
                }),
            ));
        }
    }
}

/// One queued tool call handed to a pool worker.
struct Job {
    index: usize,
    call: PendingToolCall,
}

/// Execute `calls` on a bounded worker pool and emit their progress live.
///
/// Emits a [`LoopEvent::ToolExecutionStart`] per call first. The calls are
/// queued in input order to at most [`MAX_TOOL_WORKERS`] worker threads;
/// the calling thread forwards every update as a
/// [`LoopEvent::ToolUpdate`] and hands each result to `done` with the
/// call's index in `calls` as soon as that call completes, so `emit` and
/// `done` stay on the loop thread. A panicking tool yields an error for
/// its own call.
///
/// The wait selects on both the progress channel and `cancel`'s watch, so
/// a tool that ignores cancellation cannot park the loop: on cancel the
/// batch stops waiting, gives in-flight tools a short grace to report,
/// answers every still-unfinished index with a synthesized
/// [`LoopError::Cancelled`] through `done`, and leaves the workers to
/// finish in the background (their late results land in a dropped
/// receiver and are ignored). The batch keeps a cancel flag of its own, so
/// its calls stay cancelled when the host resets `cancel` for the next run.
#[expect(
    clippy::too_many_arguments,
    reason = "the loop hands over its run state unbundled"
)]
fn execute_live<F, D>(
    calls: &[&PendingToolCall],
    tools: &ToolRegistry,
    workdir: &Path,
    cancel: &CancelFlag,
    scope: &ToolScope,
    history: &[Arc<Message>],
    grace_deadline: &mut Option<Instant>,
    emit: &mut F,
    mut done: D,
) -> bool
where
    F: FnMut(LoopEvent),
    D: FnMut(&mut F, usize, Result<ToolOutput, LoopError>),
{
    if calls.is_empty() {
        return false;
    }
    for call in calls {
        emit(LoopEvent::ToolExecutionStart {
            id: call.id.clone(),
        });
    }
    let (tx, rx) = crossbeam_channel::bounded(PROGRESS_CAPACITY);
    let (job_tx, job_rx) = crossbeam_channel::unbounded::<Job>();
    for (index, call) in calls.iter().enumerate() {
        let _ = job_tx.send(Job {
            index,
            call: (*call).clone(),
        });
    }
    drop(job_tx);

    // Workers own their state so a cancelled batch can return while a
    // straggler tool finishes in the background.
    let owned_tools = tools.clone();
    let owned_workdir = workdir.to_path_buf();
    let batch_cancel = cancel.child();
    let owned_history: Arc<[Arc<Message>]> = history.into();
    let worker_count = calls.len().min(MAX_TOOL_WORKERS);
    for _ in 0..worker_count {
        let job_rx = job_rx.clone();
        let tx = tx.clone();
        let tools = owned_tools.clone();
        let workdir = owned_workdir.clone();
        let cancel = batch_cancel.clone();
        let scope = scope.clone();
        let history = Arc::clone(&owned_history);
        std::thread::spawn(move || {
            for job in job_rx {
                // Work queued behind a cancel never starts: the batch
                // has already been answered with synthesized results.
                if cancel.is_cancelled() {
                    break;
                }
                let sink = Arc::new(ChannelSink {
                    id: job.call.id.clone(),
                    tx: tx.clone(),
                });
                let reporter = DoneOnDrop {
                    index: job.index,
                    tx: tx.clone(),
                    reported: false,
                };
                // A panicking tool must not kill the worker and strand
                // the jobs queued behind it.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    execute(
                        &tools,
                        &job.call,
                        &workdir,
                        &cancel,
                        &scope,
                        &history,
                        Some(sink),
                    )
                }));
                reporter.report(result.unwrap_or_else(|_| {
                    Err(LoopError::Other {
                        message: "tool thread panicked".into(),
                    })
                }));
            }
        });
    }
    drop(tx);

    let cancelled = wait_for_calls(&rx, calls.len(), cancel, grace_deadline, emit, &mut done);
    if cancelled {
        batch_cancel.cancel();
    }
    cancelled
}

/// Wait for the batch's results or cancellation, then answer whatever is
/// left. Returns whether cancellation ended the wait.
fn wait_for_calls<F, D>(
    rx: &crossbeam_channel::Receiver<Progress>,
    total: usize,
    cancel: &CancelFlag,
    grace_deadline: &mut Option<Instant>,
    emit: &mut F,
    done: &mut D,
) -> bool
where
    F: FnMut(LoopEvent),
    D: FnMut(&mut F, usize, Result<ToolOutput, LoopError>),
{
    let cancel_watch = cancel.watch();
    let mut finished = vec![false; total];
    let mut remaining = total;
    let cancelled = loop {
        if cancel.is_cancelled() {
            break true;
        }
        crossbeam_channel::select! {
            recv(cancel_watch.receiver()) -> _ => break true,
            recv(rx) -> message => match message {
                Ok(Progress::Update(id, update)) => {
                    emit(LoopEvent::ToolUpdate { id, update });
                }
                Ok(Progress::Done(index, result)) => {
                    finished[index] = true;
                    remaining -= 1;
                    if cancel.is_cancelled() {
                        done(emit, index, post_cancel_result(result));
                        break true;
                    }
                    done(emit, index, result);
                    if remaining == 0 {
                        break false;
                    }
                }
                Err(_) => break true,
            },
        }
    };
    if cancelled {
        let deadline = *grace_deadline.get_or_insert_with(|| Instant::now() + CANCEL_GRACE);
        drain_cancel_grace(rx, deadline, &mut finished, &mut remaining, emit, done);
    }
    cancelled
}

/// Answer a cancelled batch: give in-flight tools until `deadline` to land
/// their real results, then answer every unreported call with
/// [`LoopError::Cancelled`]. The return happens without joining:
/// stragglers finish in the background.
///
/// A result that lands after cancellation keeps the tool's own output but
/// is marked as an error, so a cancelled call is never recorded as a
/// success.
fn drain_cancel_grace<F, D>(
    rx: &crossbeam_channel::Receiver<Progress>,
    deadline: Instant,
    finished: &mut [bool],
    remaining: &mut usize,
    emit: &mut F,
    done: &mut D,
) where
    F: FnMut(LoopEvent),
    D: FnMut(&mut F, usize, Result<ToolOutput, LoopError>),
{
    while *remaining > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match rx.recv_timeout(left.min(GRACE_SLICE)) {
            Ok(Progress::Update(id, update)) => {
                emit(LoopEvent::ToolUpdate { id, update });
            }
            Ok(Progress::Done(index, result)) => {
                if !finished[index] {
                    finished[index] = true;
                    *remaining -= 1;
                    done(emit, index, post_cancel_result(result));
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
    }
    for (index, reported) in finished.iter().enumerate() {
        if !reported {
            done(emit, index, Err(LoopError::Cancelled));
        }
    }
}

/// Mark a result that arrived after cancellation as an error without
/// discarding what the tool produced. An empty output gets the standard
/// cancellation text so the result still says why it is an error.
fn post_cancel_result(result: Result<ToolOutput, LoopError>) -> Result<ToolOutput, LoopError> {
    match result {
        Ok(mut output) => {
            output.is_error = true;
            if output.text.is_empty() {
                output.text.push_str(TOOL_CANCELLED_TEXT);
            }
            Ok(output)
        }
        Err(kind) => Err(kind),
    }
}

/// Asks the host about `call`, which it may change. Returns the output
/// that answers the call without running it, and the note its result
/// starts with when the host changed it.
fn consult<F: FnMut(LoopEvent)>(
    hooks: &mut dyn Hooks,
    call: &mut PendingToolCall,
    emit: &mut F,
) -> (Option<ToolOutput>, Option<String>) {
    let before = call.input.clone();
    let output = hooks.before_tool_call(&call.id, &call.name, &mut call.input);
    if output.is_some() || call.input == before {
        return (output, None);
    }
    emit(LoopEvent::ToolCallEdited {
        id: call.id.clone(),
        input: call.input.clone(),
    });
    (None, Some(edited_note(&before, &call.input)))
}

/// Outcome of [`Hooks::before_tool_call`] for one entry: either a
/// short-circuit output the host produced, or run the real tool.
enum Slot {
    Short(ToolOutput),
    Run,
}

/// Result of one batch of tool dispatch.
///
/// `results` is the message list to append to history, one per call, real
/// or synthesized; `all_terminate` is `true` when every tool in the batch
/// returned `ToolOutput::terminate` so the loop can stop cleanly after
/// appending the results. `error` carries the first unrecoverable failure
/// (cancel, or a tool error the loop cannot convert to an output); when it
/// is set, the trailing synthesized results explain the abort.
pub(crate) struct DispatchOutcome {
    pub results: Vec<Message>,
    pub all_terminate: bool,
    pub error: Option<LoopError>,
}

/// Tool output standing in for a call that never produced one because the
/// batch aborted (cancel or unrecoverable error). `is_error` so the model
/// sees the call did not run; the text says why.
///
/// A cancellation carries `terminate` so it does not clear the batch's
/// aggregate flag when a sibling failure ends the run.
fn synthesized_output(error: &LoopError) -> ToolOutput {
    let text = match error {
        LoopError::Cancelled => TOOL_CANCELLED_TEXT.to_owned(),
        other => format!("tool did not run: {other}"),
    };
    ToolOutput {
        is_error: true,
        text,
        structured: None,
        terminate: matches!(error, LoopError::Cancelled),
        media: Vec::new(),
    }
}

/// `output` with the `note` of an edited call before its text.
fn noted(mut output: ToolOutput, note: Option<String>) -> ToolOutput {
    if let Some(note) = note {
        output.text.insert_str(0, &note);
    }
    output
}

/// A finished output with what comes beside its text bounded. A structured
/// value whose serialized form exceeds [`MAX_STRUCTURED_BYTES`] is replaced
/// by a marker carrying the dropped byte count, so a multi-megabyte value
/// can neither bloat memory nor travel in the `ToolCallEnd` event without a
/// record. Media are limited to [`MAX_TOOL_MEDIA_COUNT`] items and
/// [`MAX_TOOL_MEDIA_BYTES`] encoded bytes in total. The text says what was
/// left out.
fn bound_extras(mut output: ToolOutput) -> ToolOutput {
    let mut text = output.text;
    let structured = match output.structured {
        Some(value) => match serde_json::to_string(&value) {
            Ok(json) if json.len() <= MAX_STRUCTURED_BYTES => Some(value),
            Ok(json) => {
                let omitted = json.len();
                let _ = std::fmt::Write::write_fmt(
                    &mut text,
                    format_args!(
                        "\n[structured output truncated: {omitted} bytes omitted; the {MAX_STRUCTURED_BYTES}-byte limit was exceeded]"
                    ),
                );
                Some(serde_json::json!({
                    "truncated": true,
                    "bytes_omitted": omitted,
                }))
            }
            Err(_) => {
                text.push_str("\n[structured output could not be recorded]");
                None
            }
        },
        None => None,
    };
    let mut media = Vec::new();
    let mut media_bytes = 0usize;
    let mut dropped = 0usize;
    for part in std::mem::take(&mut output.media) {
        let bytes = part.data.len();
        if media.len() < MAX_TOOL_MEDIA_COUNT
            && media_bytes.saturating_add(bytes) <= MAX_TOOL_MEDIA_BYTES
        {
            media_bytes = media_bytes.saturating_add(bytes);
            if !kept_in_history(&part.mime) {
                let _ = std::fmt::Write::write_fmt(
                    &mut text,
                    format_args!("\n[{} output is not kept]", part.mime),
                );
            }
            media.push(part);
        } else {
            dropped += 1;
        }
    }
    if dropped > 0 {
        let _ = std::fmt::Write::write_fmt(
            &mut text,
            format_args!("\n[{dropped} media omitted: tool output limit]"),
        );
    }
    ToolOutput {
        text,
        structured,
        media,
        ..output
    }
}

/// Truncate `text` to at most `limit` bytes on a character boundary,
/// marking the cut.
fn clip(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

/// Output for a call whose tool must own its message, refused because
/// the batch holds other calls alongside it.
fn alone_output(name: &str) -> ToolOutput {
    ToolOutput {
        is_error: true,
        text: format!(
            "a {name} call must be the only tool call in the message; \
             move it to a message of its own"
        ),
        structured: None,
        terminate: false,
        media: Vec::new(),
    }
}

/// Whether `call`'s tool refuses to share its message, and the batch
/// actually holds something else.
fn runs_alone_in_batch(tools: &ToolRegistry, call: &PendingToolCall, batch: usize) -> bool {
    batch > 1 && tools.get(&call.name).is_some_and(|tool| tool.runs_alone())
}

/// Answer every call in `pending` without running it, so history never
/// carries a dangling tool use when the run stops after a turn.
pub(crate) fn unrun_results<F: FnMut(LoopEvent)>(
    pending: Vec<PendingToolCall>,
    parent: MessageId,
    emit: &mut F,
) -> Vec<Message> {
    pending
        .into_iter()
        .map(|call| {
            let output = ToolOutput {
                is_error: true,
                text: "tool did not run: the run stopped after this turn".to_owned(),
                structured: None,
                terminate: false,
                media: Vec::new(),
            };
            emit(LoopEvent::ToolCallEnd {
                id: call.id.clone(),
                output: output.clone(),
            });
            Message::new(
                Role::ToolResult,
                vec![Content::ToolResultBlock {
                    call_id: call.id,
                    output: output.text,
                    is_error: true,
                }],
                Some(parent),
            )
        })
        .collect()
}

/// Whether history holds media of this type. The text of a result names
/// those it does not.
fn kept_in_history(mime: &str) -> bool {
    matches!(
        Modality::of_mime(mime),
        Some(Modality::Image | Modality::Audio)
    )
}

/// The history message holding `call_id`'s `output`: its result block,
/// then each image and audio clip the tool produced, so it is stored,
/// shown and sent with the result. A kind of media history cannot hold
/// yet ([`kept_in_history`]) is left out. A call that ran did so since
/// `started`.
fn result_message(
    call_id: ToolCallId,
    output: ToolOutput,
    parent: MessageId,
    started: Option<Instant>,
) -> Message {
    let mut media = Vec::new();
    for part in output.media {
        match Modality::of_mime(&part.mime) {
            Some(Modality::Image) => media.push(Content::Image {
                source: MediaSource::Base64 { data: part.data },
                mime: part.mime,
            }),
            Some(Modality::Audio) => media.push(Content::Audio {
                source: MediaSource::Base64 { data: part.data },
                mime: part.mime,
            }),
            _ => {}
        }
    }
    let mut content = vec![Content::ToolResultBlock {
        call_id,
        output: output.text,
        is_error: output.is_error,
    }];
    content.extend(media);
    let took = started.map(|started| started.elapsed().as_millis());
    Message {
        took_ms: took.map(|ms| u64::try_from(ms).unwrap_or(u64::MAX)),
        ..Message::new(Role::ToolResult, content, Some(parent))
    }
}

/// Record the batch-level failure worth surfacing to the caller.
///
/// `Cancelled` wins because the run is aborting by user request; otherwise
/// the first error sticks.
fn record_batch_error(slot: &mut Option<LoopError>, kind: &LoopError) {
    let cancelled = matches!(kind, LoopError::Cancelled);
    if matches!(slot, Some(LoopError::Cancelled)) && !cancelled {
        return;
    }
    if slot.is_none() || cancelled {
        *slot = Some(kind.clone());
    }
}

/// Dispatch every pending tool call sequentially.
///
/// Returns one tool-result [`Message`] per call, in input order. The caller
/// appends them to history before continuing the inner loop.
///
/// Cancellation: polled before every call. On cancel, or on a tool error
/// the loop cannot recover from, the failing call and every remaining call
/// get synthesized `is_error` results, the completed results are kept, and
/// the failure is carried in [`DispatchOutcome::error`].
#[expect(
    clippy::too_many_arguments,
    reason = "the loop hands over its run state unbundled"
)]
pub(crate) fn dispatch_tool_calls<F: FnMut(LoopEvent)>(
    pending: Vec<PendingToolCall>,
    tools: &ToolRegistry,
    workdir: &Path,
    cancel: &CancelFlag,
    scope: &ToolScope,
    history: &[Arc<Message>],
    parent: MessageId,
    hooks: &mut dyn Hooks,
    emit: &mut F,
) -> DispatchOutcome {
    let batch = pending.len();
    let mut results = Vec::with_capacity(pending.len());
    let mut all_terminate = !pending.is_empty();
    let mut error: Option<LoopError> = None;
    let mut grace_deadline = None;
    for mut call in pending {
        let mut note = None;
        let mut started = None;
        let raw = if error.is_none() && !cancel.is_cancelled() {
            let (pre, edited) = consult(hooks, &mut call, emit);
            note = edited;
            if let Some(out) = pre {
                Some(out)
            } else if runs_alone_in_batch(tools, &call, batch) {
                Some(alone_output(&call.name))
            } else {
                let mut result = None;
                started = Some(Instant::now());
                let cancelled = execute_live(
                    &[&call],
                    tools,
                    workdir,
                    cancel,
                    scope,
                    history,
                    &mut grace_deadline,
                    emit,
                    |_, _, done| result = Some(done),
                );
                if cancelled {
                    record_batch_error(&mut error, &LoopError::Cancelled);
                }
                match result.expect("one call yields one result") {
                    Ok(out) => Some(out),
                    Err(kind) => {
                        record_batch_error(&mut error, &kind);
                        None
                    }
                }
            }
        } else {
            // The call did not run because the batch already failed or
            // the run was cancelled. Record the cancel only when it is
            // the actual cause: the synthetic bookkeeping entry must not
            // overwrite a concrete error from an earlier call.
            if error.is_none() {
                record_batch_error(&mut error, &LoopError::Cancelled);
            }
            None
        };

        let output = match raw {
            Some(out) => hooks.after_tool_call(&call.name, out),
            None => hooks.after_tool_call(
                &call.name,
                synthesized_output(error.as_ref().unwrap_or(&LoopError::Cancelled)),
            ),
        };
        let output = scope.finish(tools, &call, note, output);
        all_terminate &= output.terminate;

        emit(LoopEvent::ToolCallEnd {
            id: call.id.clone(),
            output: output.clone(),
        });

        results.push(result_message(call.id, output, parent, started));
    }
    DispatchOutcome {
        results,
        all_terminate,
        error,
    }
}

/// Dispatch tool calls in parallel on the bounded worker pool.
///
/// Hooks (`before_tool_call`, `after_tool_call`) stay on the calling thread;
/// only the tool's `execute` runs concurrently. Each call is finished on
/// the calling thread as soon as it completes: `after_tool_call` runs and
/// its [`LoopEvent::ToolCallEnd`] is emitted and its result message built in
/// completion order, so each message carries its own call's end time. Result
/// message order is preserved to match the input order, regardless of
/// completion order.
///
/// Calls that get short-circuited by `before_tool_call` skip thread
/// dispatch entirely and are finished before the others start. The
/// remaining calls queue onto at most [`MAX_TOOL_WORKERS`] worker
/// threads and run in waves; the function blocks until the last one
/// completes.
///
/// A call whose thread reports cancel or panic gets a synthesized
/// `is_error` result; every call that did produce an output keeps it. The
/// batch-level failure (cancel preferred over panic, first otherwise) is
/// carried in [`DispatchOutcome::error`]. On cancel the batch returns as
/// soon as the cancel is observed, with synthesized results for every
/// unfinished call, while straggler tools finish in the background.
#[expect(clippy::too_many_arguments, reason = "matches dispatch_tool_calls")]
pub(crate) fn dispatch_tool_calls_parallel<F: FnMut(LoopEvent)>(
    mut pending: Vec<PendingToolCall>,
    tools: &ToolRegistry,
    workdir: &Path,
    cancel: &CancelFlag,
    scope: &ToolScope,
    history: &[Arc<Message>],
    parent: MessageId,
    hooks: &mut dyn Hooks,
    emit: &mut F,
) -> DispatchOutcome {
    let batch = pending.len();
    let mut notes: Vec<Option<String>> = vec![None; batch];
    // Resolve hook short-circuits up front, single-threaded. Skipped
    // entirely when the batch is already cancelled: nothing will run.
    let entry_cancelled = cancel.is_cancelled();
    let mut slots: Vec<Slot> = Vec::with_capacity(pending.len());
    if !entry_cancelled {
        for (call, note) in pending.iter_mut().zip(&mut notes) {
            let (output, edited) = consult(hooks, call, emit);
            *note = edited;
            match output {
                Some(out) => slots.push(Slot::Short(out)),
                None if runs_alone_in_batch(tools, call, batch) => {
                    slots.push(Slot::Short(alone_output(&call.name)));
                }
                None => slots.push(Slot::Run),
            }
        }
    }

    let mut error = entry_cancelled.then_some(LoopError::Cancelled);
    let mut all_terminate = !pending.is_empty();
    let mut results: Vec<Option<Message>> = std::iter::repeat_with(|| None)
        .take(pending.len())
        .collect();
    let mut finish = |emit: &mut F,
                      index: usize,
                      started: Option<Instant>,
                      raw: Result<ToolOutput, LoopError>| {
        let call = &pending[index];
        let output = match raw {
            Ok(out) => hooks.after_tool_call(&call.name, out),
            Err(kind) => {
                record_batch_error(&mut error, &kind);
                hooks.after_tool_call(&call.name, synthesized_output(&kind))
            }
        };
        let output = scope.finish(tools, call, notes[index].take(), output);
        all_terminate &= output.terminate;
        emit(LoopEvent::ToolCallEnd {
            id: call.id.clone(),
            output: output.clone(),
        });
        results[index] = Some(result_message(call.id.clone(), output, parent, started));
    };

    if entry_cancelled {
        for index in 0..pending.len() {
            finish(emit, index, None, Err(LoopError::Cancelled));
        }
    } else {
        let mut to_run = Vec::new();
        for (index, slot) in slots.into_iter().enumerate() {
            match slot {
                Slot::Short(out) => finish(emit, index, None, Ok(out)),
                Slot::Run => to_run.push(index),
            }
        }
        let calls: Vec<&PendingToolCall> = to_run.iter().map(|&index| &pending[index]).collect();
        let mut grace_deadline = None;
        let started = Some(Instant::now());
        let cancelled = execute_live(
            &calls,
            tools,
            workdir,
            cancel,
            scope,
            history,
            &mut grace_deadline,
            emit,
            |emit, index, raw| finish(emit, to_run[index], started, raw),
        );
        if cancelled {
            record_batch_error(&mut error, &LoopError::Cancelled);
        }
    }

    DispatchOutcome {
        results: results
            .into_iter()
            .map(|result| result.expect("every call is finished"))
            .collect(),
        all_terminate,
        error,
    }
}

/// Execute a single tool through the registry, mapping errors to outputs.
///
/// Cancellation surfaces as `Err(LoopError::Cancelled)`; every other tool
/// error is converted to `Ok(ToolOutput { is_error: true, ... })` so the
/// model can observe the failure and adapt rather than terminating the run.
fn execute(
    tools: &ToolRegistry,
    call: &PendingToolCall,
    workdir: &Path,
    cancel: &CancelFlag,
    scope: &ToolScope,
    history: &[Arc<Message>],
    progress: Option<Arc<dyn ProgressSink>>,
) -> Result<ToolOutput, LoopError> {
    let Some(tool) = tools.get(&call.name) else {
        // Name the alternatives: models reach for tools from their
        // training data (`bash`, `todowrite`, `websearch`), and a bare
        // refusal leaves them retrying the same unknown name.
        let total = tools.len();
        let listed = tools
            .names()
            .take(MAX_LISTED_TOOLS)
            .collect::<Vec<_>>()
            .join(", ");
        let more = if total > MAX_LISTED_TOOLS {
            format!(
                " and {} more (use the tool picker)",
                total - MAX_LISTED_TOOLS
            )
        } else {
            String::new()
        };
        return Ok(ToolOutput {
            is_error: true,
            text: format!(
                "tool '{}' is not registered. Available tools: {listed}{more}",
                clip(&call.name, MAX_UNKNOWN_NAME_BYTES)
            ),
            structured: None,
            terminate: false,
            media: Vec::new(),
        });
    };

    let mut cx = ToolContext::new(workdir, cancel)
        .with_call_id(&call.id)
        .with_history(history)
        .with_env(scope.env.clone())
        .with_session(scope.session)
        .with_read_rules(&scope.read_rules)
        .with_output(scope.limits, scope.output_dir.as_deref())
        .with_caller(tools.caller());
    if scope.confine_paths {
        cx = cx.with_confine();
    }
    if let Some(sink) = progress {
        cx = cx.with_progress(sink);
    }
    match tool.execute(call.input.clone(), &cx) {
        Ok(mut out) => {
            out.text = secrets::redact(out.text);
            if let Some(structured) = &mut out.structured {
                secrets::redact_json(structured);
            }
            Ok(out)
        }
        Err(ToolError::Cancelled) => Err(LoopError::Cancelled),
        Err(err) => Ok(ToolOutput {
            is_error: true,
            text: secrets::redact(err.to_string()),
            structured: None,
            terminate: false,
            media: Vec::new(),
        }),
    }
}

#[cfg(test)]
mod tests;
