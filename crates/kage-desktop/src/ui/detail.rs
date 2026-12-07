//! Transcript detail rows built from smudge widgets.
//!
//! A transcript row that carries more than text gets a detail body here:
//! the unified diff of a file change, the plan card with its todos and
//! review answers, the card of each subagent, and the approval card for
//! the oldest open ask of the active session.
//!
//! The rows are pure views. A press borrows the store for one call and
//! updates the signals the row reads, so no borrow survives a frame. The
//! fold state, the revise and answer fields, the multi-select picks and
//! the cursor rail are signals owned by [`DetailState`], which the
//! transcript builds once and passes to each row.

use super::StoreCell;
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};
use std::rc::Rc;
use std::time::Duration;

use kage_client::wire::{PermissionOptionKind, QuestionPrompt, SubagentState, ToolCallContent};
use kage_client::{
    PermissionAsk, PermissionDecision, RequestId, SUBJECT_KEYS, Session, Subagent, ToolCallItem,
    TranscriptItem,
};
use serde_json::Value;
use smudge::core::window::Cursor;
use smudge::markdown::{
    DiffParseError, DiffView, MarkdownSource, diff_view, diff_view_from_unified, markdown_blocks,
};
use smudge::prelude::*;

use crate::store::{EXIT_PLAN_TOOL, PlanChoice, Store, plan_review};

use super::bridge::{TranscriptRow, transcript_lines_from_store, transcript_rows_from_store};

/// The icon name of a fold chevron: down when open, right when closed.
#[must_use]
pub fn fold_icon_name(open: bool) -> &'static str {
    if open {
        "chevron-down"
    } else {
        "chevron-right"
    }
}

/// The `Updated todos` row's icon: a small list glyph, as egui draws it.
fn todo_icon(_open: impl Fn() -> bool + 'static) -> impl IntoElement {
    use std::cell::RefCell;
    use std::rc::Rc;

    let source: Rc<RefCell<Option<smudge::image::ImageSource>>> = Rc::new(RefCell::new(None));
    let make = {
        let source = Rc::clone(&source);
        move || {
            let mut slot = source.borrow_mut();
            let image_source = slot
                .get_or_insert_with(|| super::brand::icon_image("list-todo"))
                .clone();
            image(move || image_source.image()).tint(ColorToken::TEXT_MUTED)
        }
    };
    row()
        .width(px(14.0))
        .height(px(14.0))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .child(make())
}

/// A flat, borderless 14x14 fold chevron, centered in its box.
///
/// The egui todo row is a plain row with a subtle chevron at its left, so
/// the control has no button chrome, no padding and no background. Pressing
/// it still toggles the row through the handler the caller adds.
fn fold_icon(open: impl Fn() -> bool + 'static) -> impl IntoElement {
    use std::cell::RefCell;
    use std::rc::Rc;

    // One source per state, loaded on first use. The image binding reads
    // `open`, so a fold toggle flips the chevron without a remount.
    let sources: Rc<
        RefCell<(
            Option<smudge::image::ImageSource>,
            Option<smudge::image::ImageSource>,
        )>,
    > = Rc::new(RefCell::new((None, None)));
    let source = {
        let sources = Rc::clone(&sources);
        move || {
            let is_open = open();
            let name = fold_icon_name(is_open);
            let mut slot = sources.borrow_mut();
            let held = if is_open { &mut slot.0 } else { &mut slot.1 };
            held.get_or_insert_with(|| super::brand::icon_image(name))
                .image()
        }
    };
    row()
        .width(px(14.0))
        .height(px(14.0))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .child(image(source).tint(ColorToken::TEXT_MUTED))
}

/// The height a diff view gets before it scrolls inside itself.
const DIFF_HEIGHT: f32 = 320.0;
/// The height a plan document gets before it scrolls inside itself.
const PLAN_HEIGHT: f32 = 420.0;
/// The gap between the parts of one detail card.
const CARD_GAP: Size = Size {
    width: 0.0,
    height: 8.0,
};
/// The gap between the items of one row.
const ROW_GAP: Size = Size {
    width: 8.0,
    height: 0.0,
};

/// Whether a row's body is open, across the whole transcript.
///
/// `all_open` is the state the fold-all control writes. A row toggled
/// while every row is open leaves only that row open, so the control
/// and the row's own head cannot disagree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FoldState {
    expanded: HashSet<usize>,
    all_open: bool,
}

impl FoldState {
    /// Whether the row at `key` shows its body.
    #[must_use]
    pub fn is_open(&self, key: usize) -> bool {
        self.all_open || self.expanded.contains(&key)
    }

    /// Opens or closes the row at `key`.
    pub fn toggle(&mut self, key: usize) {
        if self.all_open {
            self.all_open = false;
            self.expanded.clear();
            self.expanded.insert(key);
        } else if !self.expanded.remove(&key) {
            self.expanded.insert(key);
        }
    }

    /// Closes every row.
    pub fn fold_all(&mut self) {
        self.all_open = false;
        self.expanded.clear();
    }

    /// Opens every row.
    pub fn unfold_all(&mut self) {
        self.all_open = true;
        self.expanded.clear();
    }

    /// Opens every row when any is closed, else closes every row.
    pub fn toggle_all(&mut self) {
        if self.all_open {
            self.fold_all();
        } else {
            self.unfold_all();
        }
    }

    /// Whether every row is open.
    #[must_use]
    pub fn all_open(&self) -> bool {
        self.all_open
    }
}

/// The signals one transcript's detail rows share.
#[derive(Clone)]
pub struct DetailState {
    /// Which rows show their body.
    pub fold: RwSignal<FoldState>,
    /// The plan card whose revise field shows.
    pub revise_open: RwSignal<Option<usize>>,
    /// The text typed into the revise field.
    pub revise_text: RwSignal<String>,
    /// The text typed into an approval's own-words field.
    pub answer_text: RwSignal<String>,
    /// The choices toggled on a multi-select question.
    pub picks: RwSignal<Vec<usize>>,
    /// Whether one of the detail fields holds the keyboard.
    pub typing: RwSignal<bool>,
    /// The row the vim cursor rail points at.
    pub cursor: RwSignal<Option<usize>>,
}

impl DetailState {
    /// Creates the signals one transcript's detail rows read.
    #[must_use]
    pub fn new() -> Self {
        Self {
            fold: RwSignal::new(FoldState::default()),
            revise_open: RwSignal::new(None),
            revise_text: RwSignal::new(String::new()),
            answer_text: RwSignal::new(String::new()),
            picks: RwSignal::new(Vec::new()),
            typing: RwSignal::new(false),
            cursor: RwSignal::new(None),
        }
    }

    /// Creates the signals with `cursor` shared with the shell's modeline.
    ///
    /// The vim cursor and the detail rail must name the same row, so the
    /// app owns one cursor signal and hands it to both readers.
    #[must_use]
    pub fn with_cursor(cursor: RwSignal<Option<usize>>) -> Self {
        Self {
            cursor,
            ..Self::new()
        }
    }

    /// The row the cursor rail marks.
    #[must_use]
    pub fn cursor(&self) -> Option<usize> {
        self.cursor.get()
    }

    /// Puts the cursor on `row`, or on no row.
    pub fn set_cursor(&self, row: Option<usize>) {
        self.cursor.set(row);
    }

    /// Opens or closes the row under the cursor, when it sits on one.
    pub fn toggle_fold_at_cursor(&self) {
        let Some(row) = self.cursor.get() else {
            return;
        };
        self.fold.update(|state| state.toggle(row));
    }

    /// Opens every row.
    pub fn open_all_folds(&self) {
        self.fold.update(FoldState::unfold_all);
    }

    /// Closes every row.
    pub fn close_all_folds(&self) {
        self.fold.update(FoldState::fold_all);
    }

    /// Whether the row at `row` is open.
    #[must_use]
    pub fn is_fold_open(&self, row: usize) -> bool {
        self.fold.get().is_open(row)
    }
}

impl Default for DetailState {
    fn default() -> Self {
        Self::new()
    }
}

/// One todo entry a plan update or a `todo_list` call carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TodoRow {
    /// The todo's text.
    pub text: String,
    /// Where the todo stands.
    pub state: TodoState,
}

/// Where a todo stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TodoState {
    /// Not started.
    Pending,
    /// In progress.
    Running,
    /// Finished.
    Done,
    /// Could not finish.
    Failed,
}

impl TodoState {
    /// The marker the row shows.
    #[must_use]
    pub fn marker(self) -> &'static str {
        match self {
            Self::Pending => "[ ]",
            Self::Running => "[~]",
            Self::Done => "[x]",
            Self::Failed => "[!]",
        }
    }
}

/// The todos an ACP plan update carries: `content` and `status` per entry.
#[must_use]
pub fn todos_of_plan(entries: &[Value]) -> Vec<TodoRow> {
    entries
        .iter()
        .map(|entry| TodoRow {
            text: entry
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            state: match entry.get("status").and_then(Value::as_str) {
                Some("completed" | "done") => TodoState::Done,
                Some("in_progress" | "running") => TodoState::Running,
                Some("failed") => TodoState::Failed,
                _ => TodoState::Pending,
            },
        })
        .collect()
}

/// The todos a `todo_list` call wrote: `title` and `status` per entry.
#[must_use]
pub fn todos_of_call(call: &ToolCallItem) -> Option<Vec<TodoRow>> {
    if call.title != "todo_list" {
        return None;
    }
    let todos = call.input.as_ref()?.get("todos")?.as_array()?;
    Some(
        todos
            .iter()
            .map(|todo| TodoRow {
                text: todo
                    .get("title")
                    .or_else(|| todo.get("content"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                state: match todo.get("status").and_then(Value::as_str) {
                    Some("done" | "completed") => TodoState::Done,
                    Some("in_progress" | "running") => TodoState::Running,
                    Some("failed") => TodoState::Failed,
                    _ => TodoState::Pending,
                },
            })
            .collect(),
    )
}

/// The title a plan document shows: its first level-one heading, else
/// `Plan`.
#[must_use]
pub fn plan_title(doc: &str) -> String {
    doc.lines()
        .find_map(|line| line.strip_prefix("# "))
        .map_or_else(|| "Plan".to_owned(), str::to_owned)
}

/// The decision recorded after the plan at `ix`, when one is.
#[must_use]
pub fn plan_decision(session: &Session, ix: usize) -> Option<PlanChoice> {
    session.items.get(ix..)?.iter().find_map(|item| match item {
        TranscriptItem::Decision { subject, label, .. } if subject == EXIT_PLAN_TOOL => {
            Some(match label.to_lowercase().as_str() {
                "approve" => PlanChoice::Approve,
                "revise" => PlanChoice::Revise,
                _ => PlanChoice::Reject,
            })
        }
        _ => None,
    })
}

/// Whether `text` looks like a unified patch this viewer can parse.
///
/// A hunk heading is required; a plain old/new file pair with no hunk is
/// not enough for the viewer to place a line.
#[must_use]
pub fn is_unified_diff(text: &str) -> bool {
    text.lines()
        .any(|line| line.starts_with("@@ -") && line.contains(" +"))
}

/// Parses `text` as a unified patch.
///
/// # Errors
///
/// Returns the parser's error when a hunk is malformed or truncated.
pub fn parse_unified(text: &str) -> Result<DiffView, DiffParseError> {
    diff_view_from_unified(text)
}

/// What a 1-based digit does to `ask`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DigitAction {
    /// Toggle the choice at this zero-based index.
    Toggle(usize),
    /// Answer with the option at this zero-based index.
    Answer(usize),
}

/// Decides what the 1-based `digit` does to `ask`, bounded by the
/// options or choices the ask actually offers.
#[must_use]
pub fn digit_action(digit: usize, ask: &PermissionAsk) -> Option<DigitAction> {
    let multi = ask.question.as_ref().is_some_and(|q| q.multi_select);
    let len = match &ask.question {
        Some(question) => question.options.len(),
        None => ask.options.len(),
    };
    if digit == 0 || digit > len || digit > 9 {
        return None;
    }
    let index = digit - 1;
    if multi {
        Some(DigitAction::Toggle(index))
    } else {
        Some(DigitAction::Answer(index))
    }
}

/// The 1-based digit an event types, when it types one from 1 to 9.
#[must_use]
pub fn digit_from_key(event: &smudge::core::input::KeyEvent) -> Option<usize> {
    use smudge::core::input::Key;

    if !event.pressed || event.modifiers.control || event.modifiers.alt || event.modifiers.meta {
        return None;
    }
    let Key::Character(text) = &event.key else {
        return None;
    };
    let digit = text.chars().next()?.to_digit(10)? as usize;
    (1..=9).contains(&digit).then_some(digit)
}

/// The labels of an ask's options, every one of them, numbered `1`
/// through `9` where a digit key reaches them.
#[must_use]
pub fn numbered_options(ask: &PermissionAsk) -> Vec<String> {
    ask.options
        .iter()
        .enumerate()
        .map(|(index, option)| option_label(index, &option.name))
        .collect()
}

/// One option's label: its number when a digit key reaches it, else the
/// name alone. Every option draws, but only the first nine have keys.
#[must_use]
pub fn option_label(index: usize, name: &str) -> String {
    if index < 9 {
        format!("{}. {name}", index + 1)
    } else {
        name.to_owned()
    }
}

/// Whether an option rejects the ask, so its row reads as a refusal.
#[must_use]
pub fn is_reject_option(kind: PermissionOptionKind) -> bool {
    matches!(
        kind,
        PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways
    )
}

/// The id of the ask's first reject option.
#[must_use]
pub fn reject_option_id(ask: &PermissionAsk) -> Option<&str> {
    ask.options
        .iter()
        .find(|option| is_reject_option(option.kind))
        .map(|option| option.option_id.as_str())
}

/// The subject an ask is about.
#[must_use]
pub fn subject_of(ask: &PermissionAsk) -> Option<String> {
    let input = ask.tool_call.raw_input.as_ref()?;
    SUBJECT_KEYS
        .iter()
        .find_map(|key| input.get(*key).and_then(Value::as_str))
        .map(str::to_owned)
        .or_else(|| Some(input.to_string()))
}

/// The rest of the input the subject line does not already show.
#[must_use]
pub fn reason_of(ask: &PermissionAsk) -> Option<String> {
    let input = ask.tool_call.raw_input.as_ref()?.as_object()?;
    let subject_key = SUBJECT_KEYS
        .iter()
        .find(|key| input.contains_key(**key))
        .copied()?;
    let entries: Vec<String> = input
        .iter()
        .filter(|(key, _)| key.as_str() != subject_key)
        .map(|(key, value)| {
            let text = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned);
            format!("{key}: {text}")
        })
        .collect();
    (!entries.is_empty()).then(|| entries.join(", "))
}

/// Builds the detail row for transcript item `index`, when it has one.
///
/// A tool call that carries a diff, a plan, todos or subagents gets its
/// own row; a plan update gets a todo row unless a `todo_list` call just
/// produced it. Every other item returns `None`, and the caller draws
/// its ordinary text row.
pub fn row_for_item(
    store: &Rc<StoreCell>,
    rows: &RwSignal<Vec<TranscriptRow>>,
    lines: &RwSignal<Vec<String>>,
    view: &DetailState,
    index: usize,
) -> Option<AnyElement> {
    {
        let data = store.borrow();
        let session = data.active_session()?;
        let item = session.items.get(index)?;
        if !has_detail(session, item) {
            return None;
        }
    }

    let signature_store = Rc::clone(store);
    let signature_rows = rows.clone();
    let signature = move || {
        // A refresh writes new rows; recompute the item's shape then.
        let _ = signature_rows.get();
        let data = signature_store.borrow();
        let session = data.active_session()?;
        let item = session.items.get(index)?;
        Some(detail_signature(session, index, item))
    };

    let build_store = Rc::clone(store);
    let build_rows = rows.clone();
    let build_lines = lines.clone();
    let build_view = view.clone();
    Some(
        for_each(
            move || vec![signature()],
            |signature| *signature,
            move |_| build_detail(&build_store, &build_rows, &build_lines, &build_view, index),
        )
        .into_any(),
    )
}

/// Whether an item has a detail row of its own.
fn has_detail(session: &Session, item: &TranscriptItem) -> bool {
    match item {
        TranscriptItem::ToolCall(call) => match call.title.as_str() {
            EXIT_PLAN_TOOL => true,
            "todo_list" => todos_of_call(call).is_some(),
            "agent" | "swarm" => session
                .agents
                .values()
                .any(|agent| agent.tool_call_id.as_deref() == Some(call.tool_call_id.as_str())),
            _ => {
                call.content
                    .iter()
                    .any(|content| matches!(content, ToolCallContent::Diff(_)))
                    || (is_unified_diff(&call.text()) && parse_unified(&call.text()).is_ok())
            }
        },
        TranscriptItem::Plan { .. } => true,
        _ => false,
    }
}

/// The shape of a detail row, so a change in its data remounts it while
/// an unchanged row keeps its widgets across a refresh.
fn detail_signature(session: &Session, index: usize, item: &TranscriptItem) -> u64 {
    let mut hasher = DefaultHasher::new();
    format!("{item:?}").hash(&mut hasher);
    if let TranscriptItem::ToolCall(call) = item {
        match call.title.as_str() {
            "agent" | "swarm" => format!("{:?}", session.agents).hash(&mut hasher),
            EXIT_PLAN_TOOL => {
                format!("{:?}", plan_review(session)).hash(&mut hasher);
                format!("{:?}", plan_decision(session, index)).hash(&mut hasher);
                format!("{:?}", session.plan).hash(&mut hasher);
            }
            _ => {}
        }
    }
    hasher.finish()
}

/// Builds the detail row for `index` from the current store.
fn build_detail(
    store: &Rc<StoreCell>,
    rows: &RwSignal<Vec<TranscriptRow>>,
    lines: &RwSignal<Vec<String>>,
    view: &DetailState,
    index: usize,
) -> AnyElement {
    let data = store.borrow();
    let Some(session) = data.active_session() else {
        return column().into_any();
    };
    let Some(item) = session.items.get(index) else {
        return column().into_any();
    };
    let body = match item {
        TranscriptItem::ToolCall(call) => {
            tool_detail(&data, session, store, rows, lines, view, index, call)
                .unwrap_or_else(|| column().into_any())
        }
        TranscriptItem::Plan { entries } => {
            if plan_comes_from_todo_tool(session, index) {
                column().into_any()
            } else {
                todo_row(view, index, &todos_of_plan(entries))
            }
        }
        _ => column().into_any(),
    };
    // The rail marks the row the vim cursor points at. Detail rows are the
    // rows that take focus, so the marker lives beside their body.
    let cursor = view.cursor.clone();
    row()
        .gap(Size {
            width: 4.0,
            height: 0.0,
        })
        .align_items(Align::Start)
        .child(
            label(move || {
                if cursor.get() == Some(index) {
                    "\u{258c}".to_owned()
                } else {
                    " ".to_owned()
                }
            })
            .text_color(ColorToken::ACCENT),
        )
        .child(body)
        .into_any()
}

/// Whether the plan update at `ix` was just produced by a `todo_list`
/// call, which already renders the same entries.
fn plan_comes_from_todo_tool(session: &Session, ix: usize) -> bool {
    session.items[..ix]
        .iter()
        .rev()
        .find(|item| {
            !matches!(
                item,
                TranscriptItem::TurnEnd {
                    reason: Some(kage_client::wire::TurnReason::ToolCalls),
                    ..
                }
            )
        })
        .is_some_and(
            |item| matches!(item, TranscriptItem::ToolCall(call) if call.title == "todo_list"),
        )
}

#[allow(clippy::too_many_arguments)]
fn tool_detail(
    data: &Store,
    session: &Session,
    store: &Rc<StoreCell>,
    rows: &RwSignal<Vec<TranscriptRow>>,
    lines: &RwSignal<Vec<String>>,
    view: &DetailState,
    index: usize,
    call: &ToolCallItem,
) -> Option<AnyElement> {
    match call.title.as_str() {
        EXIT_PLAN_TOOL => Some(plan_card(
            data, session, store, rows, lines, view, index, call,
        )),
        "todo_list" => todos_of_call(call).map(|todos| todo_row(view, index, &todos)),
        "agent" | "swarm" => agent_cards(data, session, store, view, index, call),
        _ => diff_row(view, index, call),
    }
}

/// The card of a plan call: its title, document, todos and answers.
#[allow(clippy::too_many_arguments)]
fn plan_card(
    _data: &Store,
    session: &Session,
    store: &Rc<StoreCell>,
    rows: &RwSignal<Vec<TranscriptRow>>,
    lines: &RwSignal<Vec<String>>,
    view: &DetailState,
    index: usize,
    call: &ToolCallItem,
) -> AnyElement {
    let doc = call
        .input
        .as_ref()
        .and_then(|input| input.get("plan"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let title = plan_title(&doc);
    let pending = plan_review(session).is_some_and(|review| review.call_id == call.tool_call_id);
    let decision = plan_decision(session, index);
    let todos = session
        .plan
        .as_deref()
        .map(todos_of_plan)
        .unwrap_or_default();

    let fold = view.fold.clone();
    let fold_open = view.fold.clone();
    let cursor = view.cursor.clone();
    let open = move || fold_open.get().is_open(index);

    let mut card = panel()
        .column()
        .gap(CARD_GAP)
        .padding(px(10.0))
        .background(ColorToken::SURFACE)
        .corner_radius(6.0)
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .child(
            row()
                .gap(ROW_GAP)
                .align_items(Align::Center)
                .child(
                    button("")
                        .child(fold_icon(open.clone()))
                        .cursor(Cursor::Pointer)
                        .on_press(move || {
                            cursor.set(Some(index));
                            fold.update(|state| state.toggle(index));
                        }),
                )
                .child(label(title).weight(FontWeight::SEMI_BOLD))
                .child(spacer().grow(1.0))
                .child(
                    label(plan_state_label(pending, decision)).text_color(if pending {
                        ColorToken::ACCENT
                    } else {
                        ColorToken::TEXT_MUTED
                    }),
                ),
        );

    let fold_doc = view.fold.clone();
    let doc_source = MarkdownSource::new();
    doc_source.push(&doc);
    doc_source.finish();
    card = card.child(show(
        move || fold_doc.get().is_open(index),
        move || {
            markdown_blocks(&doc_source, super::transcript::markdown_options())
                .height(px(PLAN_HEIGHT))
        },
    ));

    if !todos.is_empty() {
        card = card.child(todo_list(&todos));
    }

    if pending {
        let approve = {
            let store = Rc::clone(store);
            let rows = rows.clone();
            let lines = lines.clone();
            let view = view.clone();
            button("Approve plan")
                .primary()
                .cursor(Cursor::Pointer)
                .on_press(move || {
                    store.borrow_mut().review_plan(PlanChoice::Approve, None);
                    refresh(&store, &rows, &lines);
                    view.revise_open.set(None);
                    view.typing.set(false);
                })
        };
        let reject = {
            let store = Rc::clone(store);
            let rows = rows.clone();
            let lines = lines.clone();
            let view = view.clone();
            button("Reject and exit")
                .cursor(Cursor::Pointer)
                .on_press(move || {
                    store.borrow_mut().review_plan(PlanChoice::Reject, None);
                    refresh(&store, &rows, &lines);
                    view.revise_open.set(None);
                    view.typing.set(false);
                })
        };
        let revise = {
            let view = view.clone();
            button("Revise").cursor(Cursor::Pointer).on_press(move || {
                let next = if view.revise_open.get() == Some(index) {
                    None
                } else {
                    Some(index)
                };
                view.revise_open.set(next);
                view.revise_text.set(String::new());
                view.typing.set(false);
            })
        };
        card = card.child(
            row()
                .gap(ROW_GAP)
                .align_items(Align::Center)
                .child(label("Ready to build with this plan?"))
                .child(spacer().grow(1.0))
                .child(approve)
                .child(revise)
                .child(reject),
        );
    }

    let revise_visible = view.revise_open.clone();
    let revise_store = Rc::clone(store);
    let revise_rows = rows.clone();
    let revise_lines = lines.clone();
    let revise_view = view.clone();
    card = card.child(show(
        move || revise_visible.get() == Some(index),
        move || {
            let store_text = Rc::clone(&revise_store);
            let rows_text = revise_rows.clone();
            let lines_text = revise_lines.clone();
            let view_text = revise_view.clone();
            let field_text = view_text.revise_text.clone();
            let typing = view_text.typing.clone();
            let submit = move || {
                let text = view_text.revise_text.get();
                if text.trim().is_empty() {
                    return;
                }
                store_text
                    .borrow_mut()
                    .review_plan(PlanChoice::Revise, Some(text.trim()));
                view_text.revise_open.set(None);
                view_text.revise_text.set(String::new());
                view_text.typing.set(false);
                refresh(&store_text, &rows_text, &lines_text);
            };
            let submit_button = Rc::new(submit);
            let submit_enter = Rc::clone(&submit_button);
            let field = text_input(field_text)
                .placeholder("What should change?")
                .grow(1.0)
                .autofocus()
                .on_focus(move |focused| typing.set(focused))
                .on_key_first(move |event| {
                    use smudge::core::input::{Handled, Key};
                    if event.pressed && event.key == Key::Enter {
                        submit_enter();
                        Handled::Yes
                    } else {
                        Handled::No
                    }
                });
            row()
                .gap(ROW_GAP)
                .align_items(Align::Center)
                .child(field)
                .child(
                    button("Send revision")
                        .cursor(Cursor::Pointer)
                        .on_press(move || submit_button()),
                )
                .into_any()
        },
    ));

    card.into_any()
}

/// The word a plan card's state chip shows.
fn plan_state_label(pending: bool, decision: Option<PlanChoice>) -> String {
    if pending {
        return "Pending review".to_owned();
    }
    match decision {
        Some(PlanChoice::Approve) => "Approved".to_owned(),
        Some(PlanChoice::Revise) => "Revising".to_owned(),
        Some(PlanChoice::Reject) => "Rejected".to_owned(),
        None => "Plan".to_owned(),
    }
}

/// A todo row: a flat chevron, the verb and the muted count in one plain
/// row, with the entries shown while open.
fn todo_row(view: &DetailState, index: usize, todos: &[TodoRow]) -> AnyElement {
    let done = todos
        .iter()
        .filter(|todo| todo.state == TodoState::Done)
        .count();
    let fold = view.fold.clone();
    let fold_open = view.fold.clone();
    let cursor = view.cursor.clone();
    let open = move || fold_open.get().is_open(index);
    // The egui row places a 14px chevron with a small gap before the verb:
    // [chevron] Updated todos 1/3. No button chrome and no extra padding.
    let mut card = column().width(pct(100.0)).gap(CARD_GAP).child(
        row()
            .width(pct(100.0))
            .gap(Size {
                width: 4.0,
                height: 0.0,
            })
            .align_items(Align::Center)
            .child({
                let toggle = fold.clone();
                let fold_cursor = cursor.clone();
                panel()
                    .width(px(14.0))
                    .height(px(14.0))
                    .align_items(Align::Center)
                    .justify_content(Justify::Center)
                    .focusable()
                    .accessible_label("Toggle todos")
                    .child(todo_icon(open.clone()))
                    .cursor(Cursor::Pointer)
                    .on_press(move || {
                        fold_cursor.set(Some(index));
                        toggle.update(|state| state.toggle(index));
                    })
            })
            .child(label("Updated todos"))
            .child(
                label("Patch")
                    .text_size(11.0)
                    .text_color(ColorToken::TEXT_MUTED),
            )
            .child(spacer().grow(1.0))
            .child(
                panel()
                    .padding_xy(Size {
                        width: 6.0,
                        height: 2.0,
                    })
                    .corner_radius(6.0)
                    .background(ColorToken::SURFACE_HOVER)
                    .child(
                        label(format!("{done}/{}", todos.len()))
                            .text_size(11.0)
                            .text_color(ColorToken::TEXT_MUTED),
                    ),
            ),
    );
    let fold_list = view.fold.clone();
    let entries = todos.to_vec();
    card = card.child(show(
        move || fold_list.get().is_open(index),
        move || todo_list(&entries),
    ));
    card.into_any()
}

/// The entries of a todo list, one line each.
fn todo_list(todos: &[TodoRow]) -> AnyElement {
    let mut list = column().gap(Size {
        width: 0.0,
        height: 4.0,
    });
    for todo in todos {
        let color = match todo.state {
            TodoState::Done => ColorToken::TEXT_MUTED,
            TodoState::Running => ColorToken::ACCENT,
            TodoState::Failed => ColorToken::ERROR,
            TodoState::Pending => ColorToken::TEXT,
        };
        list =
            list.child(label(format!("{} {}", todo.state.marker(), todo.text)).text_color(color));
    }
    list.into_any()
}

/// The card an `agent` or `swarm` call renders as, once the engine
/// announced the children it started; a head with the live counts and a
/// progress bar (or the constellation dots), and while it is open the
/// member rows and a footer with the prompt template, the summary and a
/// retry for the failed members.
#[allow(clippy::too_many_arguments)]
fn agent_cards(
    data: &Store,
    session: &Session,
    store: &Rc<StoreCell>,
    view: &DetailState,
    index: usize,
    call: &ToolCallItem,
) -> Option<AnyElement> {
    let mut children: Vec<(&String, &Subagent)> = session
        .agents
        .iter()
        .filter(|(_, agent)| agent.tool_call_id.as_deref() == Some(call.tool_call_id.as_str()))
        .collect();
    if children.is_empty() {
        return None;
    }
    children.sort_by_key(|(_, agent)| agent.swarm.as_ref().map(|swarm| swarm.index));

    let total = children.len();
    let phases: Vec<AgentPhase> = children
        .iter()
        .map(|(_, agent)| AgentPhase::of(agent))
        .collect();
    let done = phases
        .iter()
        .filter(|phase| **phase == AgentPhase::Done)
        .count();
    let failed = phases
        .iter()
        .filter(|phase| **phase == AgentPhase::Failed)
        .count();
    let cancelled = phases
        .iter()
        .filter(|phase| **phase == AgentPhase::Cancelled)
        .count();
    let running = phases
        .iter()
        .filter(|phase| **phase == AgentPhase::Running)
        .count();
    let paused = phases
        .iter()
        .filter(|phase| **phase == AgentPhase::Paused)
        .count();
    let ended = done + failed + cancelled;

    let description = call
        .input
        .as_ref()
        .and_then(|input| input.get("description"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let title = if description.is_empty() {
        super::transcript::tool_card_title(call)
    } else {
        description
    };

    let head_line = row()
        .gap(ROW_GAP)
        .align_items(Align::Center)
        .child(label("\u{2726}").text_color(ColorToken::ACCENT))
        .child(
            label(title)
                .weight(FontWeight::SEMI_BOLD)
                .max_lines(Some(1))
                .text_color(ColorToken::TEXT),
        )
        .child(spacer().grow(1.0))
        .child(label(format!("{total} agents")).text_color(ColorToken::TEXT_MUTED));

    let mut tally = vec![format!("{ended} / {total}")];
    if running > 0 {
        tally.push(format!("{running} running"));
    }
    if paused > 0 {
        tally.push(format!("{paused} limited"));
    }
    let tally_line = label(tally.join(", "))
        .text_size(11.0)
        .text_color(ColorToken::TEXT_MUTED);

    let progress = if data.constellation() {
        let dots = row()
            .gap(Size {
                width: 3.0,
                height: 0.0,
            })
            .align_items(Align::Center);
        let dots = children.iter().zip(&phases).fold(dots, |dots, (_, phase)| {
            dots.child(
                panel()
                    .width(px(6.0))
                    .height(px(6.0))
                    .corner_radius(3.0)
                    .background(phase_color(*phase)),
            )
        });
        dots.into_any()
    } else {
        #[allow(clippy::cast_precision_loss)]
        let fraction = if total == 0 {
            0.0
        } else {
            ended as f32 / total as f32
        };
        panel()
            .grow(1.0)
            .height(px(4.0))
            .corner_radius(2.0)
            .background(ColorToken::SURFACE_HOVER)
            .child(
                panel()
                    .width(pct(fraction * 100.0))
                    .height(pct(100.0))
                    .corner_radius(2.0)
                    .background(phase_color(AgentPhase::Done)),
            )
            .into_any()
    };

    // The member rows and the footer show while the card is open, folded
    // like the other detail rows.
    let fold = view.fold.clone();
    let fold_toggle = view.fold.clone();
    let open = move || fold.get().is_open(index);
    let head_press = {
        let fold_toggle = fold_toggle.clone();
        move || fold_toggle.update(|state| state.toggle(index))
    };

    let cursor = view.cursor.clone();
    struct MemberRowData {
        number: u32,
        item: String,
        phase: AgentPhase,
        meta: String,
        latest: Option<String>,
    }
    let member_rows: Vec<MemberRowData> = children
        .iter()
        .zip(&phases)
        .map(|((id, agent), phase)| {
            let item = agent
                .swarm
                .as_ref()
                .map(|swarm| swarm.item.clone())
                .or_else(|| agent.name.clone())
                .unwrap_or_else(|| "agent".to_owned());
            let latest = member_latest_line(data, id).map(|line| truncate_chars(&line, 72));
            let elapsed = data
                .timings(&session.id)
                .and_then(|times| times.agent(id))
                .or_else(|| {
                    agent
                        .usage
                        .as_ref()
                        .and_then(|usage| usage.run_ms)
                        .map(std::time::Duration::from_millis)
                });
            let tokens = agent
                .usage
                .as_ref()
                .map(|usage| usage.input + usage.output)
                .or_else(|| data.state().session(id).map(|child| child.usage.used))
                .filter(|used| *used > 0);
            let mut meta = vec![phase.label().to_owned()];
            if let Some(elapsed) = elapsed {
                meta.push(crate::clock::span(elapsed));
            }
            if let Some(tokens) = tokens {
                meta.push(format!("{} tok", short_tokens(tokens)));
            }
            MemberRowData {
                number: agent
                    .swarm
                    .as_ref()
                    .map(|swarm| swarm.index + 1)
                    .unwrap_or(0),
                item,
                phase: *phase,
                meta: meta.join(" \u{b7} "),
                latest,
            }
        })
        .collect();
    let failed_ids: Vec<String> = children
        .iter()
        .zip(&phases)
        .filter(|(_, phase)| **phase == AgentPhase::Failed)
        .map(|((id, _), _)| (*id).clone())
        .collect();
    let template = call
        .swarm
        .as_ref()
        .and_then(|swarm| swarm.template.as_ref())
        .filter(|template| !template.trim().is_empty())
        .cloned();
    let mut summary = vec![];
    if done > 0 {
        summary.push(format!("{done} finished"));
    }
    if failed > 0 {
        summary.push(format!("{failed} failed"));
    }
    if cancelled > 0 {
        summary.push(format!("{cancelled} aborted"));
    }
    if let Some(took) = call.took_ms {
        summary.push(crate::clock::span(Duration::from_millis(took)));
    }
    if summary.is_empty() {
        summary.push("no member has ended yet".to_owned());
    }
    let summary = summary.join(", ");

    let mut card = panel()
        .column()
        .gap(CARD_GAP)
        .padding(px(10.0))
        .background(ColorToken::SURFACE)
        .corner_radius(6.0)
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .focusable()
        .cursor(Cursor::Pointer)
        .accessible_label(format!("{total} agents"))
        .on_press(head_press)
        .child(head_line.into_any())
        .child(tally_line)
        .child(progress);
    card = card.child(show(open, {
        let cursor = cursor.clone();
        let retry_store = Rc::clone(store);
        move || {
            let mut members = column().gap(Size {
                width: 0.0,
                height: 2.0,
            });
            for member in &member_rows {
                let row_cursor = cursor.clone();
                let mut line = row()
                    .gap(ROW_GAP)
                    .align_items(Align::Center)
                    .child(
                        panel()
                            .width(px(6.0))
                            .height(px(6.0))
                            .corner_radius(3.0)
                            .background(phase_color(member.phase)),
                    )
                    .child(label(format!("{}.", member.number)))
                    .child(
                        label(member.item.clone())
                            .max_lines(Some(1))
                            .text_color(ColorToken::TEXT),
                    )
                    .child(spacer().grow(1.0))
                    .child(label(member.meta.clone()).text_color(ColorToken::TEXT_MUTED));
                if let Some(latest) = &member.latest {
                    line = line.child(
                        label(latest.clone())
                            .max_lines(Some(1))
                            .text_size(11.0)
                            .text_color(ColorToken::TEXT_MUTED),
                    );
                }
                members = members.child(
                    panel()
                        .column()
                        .gap(Size {
                            width: 0.0,
                            height: 2.0,
                        })
                        .padding(px(8.0))
                        .background(ColorToken::SURFACE)
                        .corner_radius(6.0)
                        .border(1.0)
                        .border_color(ColorToken::BORDER)
                        .focusable()
                        .on_focus(move |focused| {
                            if focused {
                                row_cursor.set(Some(index));
                            }
                        })
                        .child(line),
                );
            }

            let mut footer = column().gap(Size {
                width: 0.0,
                height: 6.0,
            });
            if let Some(template) = &template {
                footer = footer
                    .child(
                        label("Prompt template")
                            .text_size(11.0)
                            .weight(FontWeight::SEMI_BOLD)
                            .text_color(ColorToken::TEXT_MUTED),
                    )
                    .child(
                        label(template.clone())
                            .text_size(11.5)
                            .text_color(ColorToken::TEXT_MUTED),
                    );
            }
            footer = footer.child(
                row()
                    .gap(ROW_GAP)
                    .align_items(Align::Center)
                    .child(label(summary.clone()).text_color(ColorToken::TEXT_MUTED))
                    .child(spacer().grow(1.0))
                    .child(show(move || failed > 0, {
                        let retry_store = Rc::clone(&retry_store);
                        let failed_ids = failed_ids.clone();
                        move || {
                            let retry_store = Rc::clone(&retry_store);
                            let failed_ids = failed_ids.clone();
                            button(format!("Retry {failed}"))
                                .cursor(Cursor::Pointer)
                                .on_press(move || {
                                    retry_store.borrow_mut().resume_swarm(&failed_ids);
                                })
                        }
                    })),
            );
            column()
                .gap(CARD_GAP)
                .child(members)
                .child(footer)
                .into_any()
        }
    }));
    Some(card.into_any())
}

/// The fill a member's phase paints: the running and finished members in
/// the progress green, the stuck and failed ones in the warning and danger
/// tones, and the waiting ones muted.
fn phase_color(phase: AgentPhase) -> smudge::core::theme::ColorValue {
    use smudge::core::theme::ColorValue;
    match phase {
        AgentPhase::Queued => ColorValue::from(Color::rgb(122, 122, 134)),
        AgentPhase::Running => ColorValue::from(Color::rgb(120, 190, 130)),
        AgentPhase::Paused => ColorValue::from(Color::rgb(210, 160, 70)),
        AgentPhase::Done => ColorValue::from(Color::rgb(120, 190, 130)),
        AgentPhase::Failed => ColorValue::from(Color::rgb(210, 90, 80)),
        AgentPhase::Cancelled => ColorValue::from(Color::rgb(122, 122, 134)),
    }
}

/// The last thing member session `id` said: its latest assistant line or
/// the tool it last ran, for the member row's preview.
fn member_latest_line(data: &Store, id: &str) -> Option<String> {
    let session = data.state().session(id)?;
    let last = session.items.last()?;
    match last {
        TranscriptItem::Assistant { text, .. } => {
            let line = text.lines().next().unwrap_or(text);
            Some(line.to_owned())
        }
        TranscriptItem::ToolCall(call) => Some(super::transcript::tool_card_title(call)),
        _ => None,
    }
}

/// Cuts `text` to `max` characters with an ellipsis.
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let cut: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}\u{2026}")
}

/// The phase a subagent stands in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentPhase {
    /// Waiting for a free slot.
    Queued,
    /// Working.
    Running,
    /// Waiting out a rate limit.
    Paused,
    /// Finished.
    Done,
    /// Could not finish.
    Failed,
    /// Stopped.
    Cancelled,
}

impl AgentPhase {
    /// The phase `agent` stands in.
    #[must_use]
    pub fn of(agent: &Subagent) -> Self {
        match agent.state {
            Some(SubagentState::Queued) => Self::Queued,
            None | Some(SubagentState::Running) => Self::Running,
            Some(SubagentState::Paused) => Self::Paused,
            Some(SubagentState::Completed) => Self::Done,
            Some(SubagentState::Failed | SubagentState::Unknown) => Self::Failed,
            Some(SubagentState::Cancelled) => Self::Cancelled,
        }
    }

    /// The word the card shows.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Running => "Running",
            Self::Paused => "Rate limited",
            Self::Done => "Finished",
            Self::Failed => "Error",
            Self::Cancelled => "Cancelled",
        }
    }
}

/// A short token count: `840`, `2.3k`, `1.2M`.
fn short_tokens(n: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1_000.0),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

/// The diff row of a tool call, when it carries or shows a diff.
fn diff_row(view: &DetailState, index: usize, call: &ToolCallItem) -> Option<AnyElement> {
    let mut entries: Vec<(String, String, String)> = Vec::new();
    for content in &call.content {
        if let ToolCallContent::Diff(diff) = content {
            entries.push((
                diff.path.clone(),
                diff.old_text.clone().unwrap_or_default(),
                diff.new_text.clone(),
            ));
        }
    }
    let text = if entries.is_empty() {
        let text = call.text();
        if !is_unified_diff(&text) {
            return None;
        }
        Some(text)
    } else {
        None
    };

    let fold = view.fold.clone();
    let fold_open = view.fold.clone();
    let cursor = view.cursor.clone();
    let open = move || fold_open.get().is_open(index);
    let title = diff_title(call);
    let mut card = panel()
        .column()
        .gap(CARD_GAP)
        .padding(px(8.0))
        .background(ColorToken::SURFACE)
        .corner_radius(6.0)
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .child(
            row()
                .gap(ROW_GAP)
                .align_items(Align::Center)
                .child(
                    button("")
                        .child(fold_icon(open.clone()))
                        .cursor(Cursor::Pointer)
                        .on_press(move || {
                            cursor.set(Some(index));
                            fold.update(|state| state.toggle(index));
                        }),
                )
                .child(label(title).weight(FontWeight::SEMI_BOLD)),
        );
    let fold_body = view.fold.clone();
    card = card.child(show(
        move || fold_body.get().is_open(index),
        move || diff_bodies(&entries, text.as_deref()),
    ));
    Some(card.into_any())
}

/// The diff views of one row: one per structured change, else the one
/// unified patch the call carried as text.
fn diff_bodies(entries: &[(String, String, String)], text: Option<&str>) -> AnyElement {
    let mut bodies = column().gap(CARD_GAP);
    if entries.is_empty() {
        if let Some(text) = text
            && let Ok(parsed) = parse_unified(text)
        {
            bodies = bodies.child(parsed.wrap(true).height(px(DIFF_HEIGHT)));
        }
        return bodies.into_any();
    }
    for (path, old, new) in entries {
        bodies = bodies.child(
            column()
                .gap(Size {
                    width: 0.0,
                    height: 4.0,
                })
                .child(
                    label(path.clone())
                        .weight(FontWeight::SEMI_BOLD)
                        .text_color(ColorToken::TEXT_MUTED),
                )
                .child(
                    diff_view(old, new)
                        .language(language_for(path))
                        .wrap(true)
                        .height(px(DIFF_HEIGHT)),
                ),
        );
    }
    bodies.into_any()
}

/// The title of a diff row.
fn diff_title(call: &ToolCallItem) -> String {
    let path = call
        .input
        .as_ref()
        .and_then(|input| input.get("path"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if path.is_empty() {
        if call.title.is_empty() {
            "Change".to_owned()
        } else {
            call.title.clone()
        }
    } else {
        format!("{} {path}", call.title)
    }
}

/// The grammar name for a path's extension.
fn language_for(path: &str) -> String {
    let extension = path.rsplit_once('.').map(|(_, extension)| extension);
    match extension {
        Some("rs") => "rust",
        Some("py") => "python",
        Some("js" | "mjs" | "cjs") => "javascript",
        Some("ts" | "tsx") => "typescript",
        Some("go") => "go",
        Some("json") => "json",
        Some("toml") => "toml",
        Some("md") => "markdown",
        Some("sh" | "bash") => "bash",
        Some("c" | "h") => "c",
        Some("cc" | "cpp" | "hpp") => "cpp",
        Some("css") => "css",
        Some("html") => "html",
        Some("yaml" | "yml") => "yaml",
        _ => "",
    }
    .to_owned()
}

/// The approval card of the oldest open ask of the active session.
///
/// Draws nothing while no ask is open. A plain ask offers its options as
/// buttons and the number keys 1 to 9; a question offers its choices,
/// an own-words field and Skip, with choices toggling on a multi-select
/// question until Done sends them.
pub fn approval_card(
    store: &Rc<StoreCell>,
    rows: &RwSignal<Vec<TranscriptRow>>,
    lines: &RwSignal<Vec<String>>,
    view: &DetailState,
) -> Option<AnyElement> {
    let data = store.borrow();
    let (session_id, ask) = data
        .active_asks()
        .into_iter()
        .next()
        .map(|(session, ask)| (session.to_owned(), ask.clone()))?;
    let byline = data.state().asker_byline(&session_id);
    drop(data);

    let title = ask
        .tool_call
        .title
        .clone()
        .unwrap_or_else(|| ask.tool_call.tool_call_id.clone());
    let subject = subject_of(&ask);
    let reason = reason_of(&ask);

    let key_ask = ask.clone();
    let key_store = Rc::clone(store);
    let key_rows = rows.clone();
    let key_lines = lines.clone();
    let key_view = view.clone();
    let key_session = session_id.clone();
    let key_handler = move |event: &smudge::core::input::KeyEvent| {
        use smudge::core::input::Handled;
        if key_view.typing.get() {
            return Handled::No;
        }
        let Some(digit) = digit_from_key(event) else {
            return Handled::No;
        };
        match digit_action(digit, &key_ask) {
            Some(DigitAction::Toggle(index)) => {
                key_view.picks.update(|picks| toggle_pick(picks, index));
                Handled::Yes
            }
            Some(DigitAction::Answer(index)) => {
                let Some(decision) = choice_decision(&key_ask, index) else {
                    return Handled::No;
                };
                reply(
                    &key_store,
                    &key_rows,
                    &key_lines,
                    &key_view,
                    &key_session,
                    key_ask.request_id.clone(),
                    decision,
                );
                Handled::Yes
            }
            None => Handled::No,
        }
    };

    let mut card = panel()
        .column()
        .gap(CARD_GAP)
        .padding(px(10.0))
        .background(ColorToken::SURFACE)
        .corner_radius(6.0)
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .focusable()
        .autofocus()
        .on_key_capture(key_handler)
        .child(
            row()
                .gap(ROW_GAP)
                .align_items(Align::Center)
                .child(label(title).weight(FontWeight::SEMI_BOLD))
                .child(spacer().grow(1.0))
                .child(label(byline.unwrap_or_default()).text_color(ColorToken::TEXT_MUTED)),
        );

    if let Some(question) = &ask.question {
        card = card.child(question_body(
            store,
            rows,
            lines,
            view,
            &session_id,
            &ask,
            question,
        ));
    } else {
        card = card.child(ask_body(
            store,
            rows,
            lines,
            view,
            &session_id,
            &ask,
            subject,
            reason,
        ));
    }

    Some(card.into_any())
}

/// A plain permission ask: its subject, reason, numbered options and
/// the feedback field a reject option allows.
#[allow(clippy::too_many_arguments)]
fn ask_body(
    store: &Rc<StoreCell>,
    rows: &RwSignal<Vec<TranscriptRow>>,
    lines: &RwSignal<Vec<String>>,
    view: &DetailState,
    session_id: &str,
    ask: &PermissionAsk,
    subject: Option<String>,
    reason: Option<String>,
) -> AnyElement {
    let mut body = column().gap(CARD_GAP);
    if let Some(subject) = subject {
        body = body.child(
            panel()
                .padding(px(8.0))
                .background(ColorToken::SURFACE_HOVER)
                .corner_radius(4.0)
                .child(label(subject)),
        );
    }
    if let Some(reason) = reason {
        body = body.child(label(reason).text_color(ColorToken::TEXT_MUTED));
    }

    // Every option draws. The first nine also carry their digit, and a
    // reject option reads as a refusal in the danger tone.
    let mut options = row().wrap(true).gap(CARD_GAP).align_items(Align::Center);
    for (index, option) in ask.options.iter().enumerate() {
        let decision = PermissionDecision::Option(option.option_id.clone());
        let store = Rc::clone(store);
        let rows = rows.clone();
        let lines = lines.clone();
        let view = view.clone();
        let session = session_id.to_owned();
        let request = ask.request_id.clone();
        let text = option_label(index, &option.name);
        let reject = is_reject_option(option.kind);
        let ink = if reject {
            ColorToken::ERROR
        } else {
            ColorToken::TEXT
        };
        let mut button = button("")
            .child(label(text).text_color(ink))
            .cursor(Cursor::Pointer)
            .on_press(move || {
                reply(
                    &store,
                    &rows,
                    &lines,
                    &view,
                    &session,
                    request.clone(),
                    decision.clone(),
                );
            });
        if index == 0 && !reject {
            button = button.primary();
        }
        options = options.child(button);
    }
    body = body.child(options);

    if let Some(reject) = reject_option_id(ask).map(str::to_owned) {
        let store_text = Rc::clone(store);
        let rows_text = rows.clone();
        let lines_text = lines.clone();
        let view_text = view.clone();
        let session_text = session_id.to_owned();
        let request_text = ask.request_id.clone();
        let submit = move || {
            let text = view_text.answer_text.get();
            if text.trim().is_empty() {
                return;
            }
            reply(
                &store_text,
                &rows_text,
                &lines_text,
                &view_text,
                &session_text,
                request_text.clone(),
                PermissionDecision::Feedback {
                    option_id: reject.clone(),
                    feedback: text.trim().to_owned(),
                },
            );
        };
        let submit_button = Rc::new(submit);
        let submit_enter = Rc::clone(&submit_button);
        let typing = view.typing.clone();
        let field = text_input(view.answer_text.clone())
            .placeholder("Reject with feedback...")
            .grow(1.0)
            .on_focus(move |focused| typing.set(focused))
            .on_key_first(move |event| {
                use smudge::core::input::{Handled, Key};
                if event.pressed && event.key == Key::Enter {
                    submit_enter();
                    Handled::Yes
                } else {
                    Handled::No
                }
            });
        body = body.child(
            row()
                .gap(ROW_GAP)
                .align_items(Align::Center)
                .child(field)
                .child(
                    button("Send feedback")
                        .cursor(Cursor::Pointer)
                        .on_press(move || submit_button()),
                ),
        );
    }

    body.into_any()
}

/// A question ask: the header, the question, its choices, an own-words
/// field, Done for a multi-select question and Skip.
#[allow(clippy::too_many_arguments)]
fn question_body(
    store: &Rc<StoreCell>,
    rows: &RwSignal<Vec<TranscriptRow>>,
    lines: &RwSignal<Vec<String>>,
    view: &DetailState,
    session_id: &str,
    ask: &PermissionAsk,
    question: &QuestionPrompt,
) -> AnyElement {
    let mut body = column().gap(CARD_GAP);
    if !question.header.is_empty() {
        body = body.child(
            label(question.header.clone())
                .weight(FontWeight::SEMI_BOLD)
                .text_color(ColorToken::ACCENT),
        );
    }
    body = body.child(label(question.question.clone()).weight(FontWeight::SEMI_BOLD));

    for (index, choice) in question.options.iter().enumerate() {
        let number = if index < 9 {
            format!("{}. ", index + 1)
        } else {
            String::new()
        };
        if question.multi_select {
            // The whole row toggles, the description included, and the
            // leading number is the digit key that toggles it too.
            let picked = view.picks.clone();
            let reads = view.picks.clone();
            let text = choice.label.clone();
            let description = choice.description.clone();
            body = body.child(
                panel()
                    .column()
                    .gap(Size {
                        width: 0.0,
                        height: 2.0,
                    })
                    .padding(px(4.0))
                    .corner_radius(4.0)
                    .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
                    .focusable()
                    .accessible_label(text.clone())
                    .cursor(Cursor::Pointer)
                    .on_press(move || {
                        picked.update(|picks| toggle_pick(picks, index));
                    })
                    .child(label(move || {
                        format!(
                            "{number}{} {text}",
                            if reads.get().contains(&index) {
                                "[x]"
                            } else {
                                "[ ]"
                            },
                        )
                    }))
                    .child(label(description).text_color(ColorToken::TEXT_MUTED)),
            );
            continue;
        }
        let choice_label = format!("{number}{}", choice.label);
        let store = Rc::clone(store);
        let rows = rows.clone();
        let lines = lines.clone();
        let view = view.clone();
        let session = session_id.to_owned();
        let request = ask.request_id.clone();
        let description = choice.description.clone();
        body = body.child(
            panel()
                .column()
                .gap(Size {
                    width: 0.0,
                    height: 2.0,
                })
                .padding(px(4.0))
                .corner_radius(4.0)
                .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
                .focusable()
                .accessible_label(choice_label.clone())
                .cursor(Cursor::Pointer)
                .on_press(move || {
                    reply(
                        &store,
                        &rows,
                        &lines,
                        &view,
                        &session,
                        request.clone(),
                        PermissionDecision::Option(format!("choice-{index}")),
                    );
                })
                .child(label(choice_label))
                .child(label(description).text_color(ColorToken::TEXT_MUTED)),
        );
    }

    let mut actions = row().gap(ROW_GAP).align_items(Align::Center);
    let typing = view.typing.clone();
    let field = text_input(view.answer_text.clone())
        .placeholder("Answer in your own words...")
        .grow(1.0)
        .on_focus(move |focused| typing.set(focused))
        .on_key_first({
            let store = Rc::clone(store);
            let rows = rows.clone();
            let lines = lines.clone();
            let view = view.clone();
            let session = session_id.to_owned();
            let request = ask.request_id.clone();
            move |event| {
                use smudge::core::input::{Handled, Key};
                if !event.pressed || event.key != Key::Enter {
                    return Handled::No;
                }
                let text = view.answer_text.get();
                if text.trim().is_empty() {
                    return Handled::No;
                }
                reply(
                    &store,
                    &rows,
                    &lines,
                    &view,
                    &session,
                    request.clone(),
                    PermissionDecision::Answer {
                        option_id: "choice-0".to_owned(),
                        answer: vec![text.trim().to_owned()],
                    },
                );
                Handled::Yes
            }
        });
    actions = actions.child(field);

    if question.multi_select {
        let store = Rc::clone(store);
        let rows = rows.clone();
        let lines = lines.clone();
        let view_done = view.clone();
        let done_picks = view_done.picks.clone();
        let session = session_id.to_owned();
        let request = ask.request_id.clone();
        let choices = question.options.clone();
        let done = button(move || format!("Done ({})", done_picks.get().len()))
            .primary()
            .cursor(Cursor::Pointer)
            .on_press(move || {
                let picks = view_done.picks.get();
                let labels: Vec<String> = picks
                    .iter()
                    .filter_map(|index| choices.get(*index))
                    .map(|choice| choice.label.clone())
                    .collect();
                if labels.is_empty() {
                    return;
                }
                let first = picks.first().copied().unwrap_or(0);
                reply(
                    &store,
                    &rows,
                    &lines,
                    &view_done,
                    &session,
                    request.clone(),
                    PermissionDecision::Answer {
                        option_id: format!("choice-{first}"),
                        answer: labels,
                    },
                );
            });
        actions = actions.child(done);
    }

    if let Some(skip) = reject_option_id(ask).map(str::to_owned) {
        let store = Rc::clone(store);
        let rows = rows.clone();
        let lines = lines.clone();
        let view = view.clone();
        let session = session_id.to_owned();
        let request = ask.request_id.clone();
        actions = actions.child(button("Skip").cursor(Cursor::Pointer).on_press(move || {
            reply(
                &store,
                &rows,
                &lines,
                &view,
                &session,
                request.clone(),
                PermissionDecision::Option(skip.clone()),
            );
        }));
    }

    body.child(actions).into_any()
}

/// The decision a choice at `index` answers with.
fn choice_decision(ask: &PermissionAsk, index: usize) -> Option<PermissionDecision> {
    if ask.question.is_some() {
        Some(PermissionDecision::Option(format!("choice-{index}")))
    } else {
        ask.options
            .get(index)
            .map(|option| PermissionDecision::Option(option.option_id.clone()))
    }
}

/// Toggles `index` in a set of picks.
fn toggle_pick(picks: &mut Vec<usize>, index: usize) {
    if let Some(at) = picks.iter().position(|pick| *pick == index) {
        picks.remove(at);
    } else {
        picks.push(index);
        picks.sort_unstable();
    }
}

/// Answers `request` and refreshes the rows the transcript reads.
fn reply(
    store: &Rc<StoreCell>,
    rows: &RwSignal<Vec<TranscriptRow>>,
    lines: &RwSignal<Vec<String>>,
    view: &DetailState,
    session: &str,
    request: RequestId,
    decision: PermissionDecision,
) {
    store
        .borrow_mut()
        .reply_permission(session, request, &decision);
    view.answer_text.set(String::new());
    view.picks.set(Vec::new());
    view.typing.set(false);
    refresh(store, rows, lines);
}

/// Reads the active session's rows and lines into their signals.
fn refresh(
    store: &Rc<StoreCell>,
    rows: &RwSignal<Vec<TranscriptRow>>,
    lines: &RwSignal<Vec<String>>,
) {
    let data = store.borrow();
    rows.set(transcript_rows_from_store(&data));
    lines.set(transcript_lines_from_store(&data));
}
