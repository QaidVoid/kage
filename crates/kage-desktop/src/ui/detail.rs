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
use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash as _, Hasher as _};
use std::rc::Rc;

use kage_client::wire::{
    ApprovalMeta, PermissionOptionKind, QuestionChoice, QuestionPrompt, SubagentState,
};
use kage_client::{
    PermissionAsk, PermissionDecision, RequestId, SUBJECT_KEYS, Session, Subagent, ToolCallItem,
    TranscriptItem,
};
use kage_core::permissions::RuleSet;
use serde_json::Value;
use smudge::core::element::FocusTarget;
use smudge::core::style::Edges;
use smudge::core::window::Cursor;
use smudge::markdown::{MarkdownSource, markdown_blocks};
use smudge::prelude::*;
use smudge::text::{Span, SpanStyle, rich_text, text_area};

use super::edit_diff::{Changes, ask_change, change_view};
use super::kage_palette::{
    KAGE_ACCENT, KAGE_DANGER, KAGE_FILL, KAGE_GHOST, KAGE_INK, KAGE_INK_STRONG, KAGE_MUTED, KAGE_OK,
};

use crate::store::{EXIT_PLAN_TOOL, PlanChoice, Store, plan_review};

use super::AppState;
use super::overlays::small_icon_button;
use super::tool_output::{DETAIL_LINE, OUTPUT_MAX_H, detail_box};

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

/// The `Updated todos` row's icon: a small list glyph.
fn todo_icon() -> impl IntoElement {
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
            image(move || image_source.image())
                .tint(ColorToken::TEXT_MUTED)
                .width(px(14.0))
                .height(px(14.0))
        }
    };
    row()
        .width(px(14.0))
        .height(px(14.0))
        .align_items(Align::Center)
        .justify_content(Justify::Center)
        .child(make())
}

/// A flat, borderless 14x14 fold chevron in `tint`, pointing down while
/// `open` holds and right otherwise. It has no button chrome; the caller
/// adds the press.
pub(super) fn fold_icon(open: impl Fn() -> bool + 'static, tint: ColorToken) -> impl IntoElement {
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
        .child(image(source).tint(tint).width(px(14.0)).height(px(14.0)))
}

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
    runs: HashSet<usize>,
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

    /// Whether the run of exploring calls that starts at `key` shows them.
    #[must_use]
    pub fn is_run_open(&self, key: usize) -> bool {
        self.all_open || self.runs.contains(&key)
    }

    /// Opens or closes the run of exploring calls that starts at `key`.
    pub fn toggle_run(&mut self, key: usize) {
        if self.all_open {
            self.fold_all();
        } else if !self.runs.remove(&key) {
            self.runs.insert(key);
        }
    }

    /// Moves every opened row down by `count`, for an older page that
    /// landed before the rows.
    fn shift(&mut self, count: usize) {
        for rows in [&mut self.expanded, &mut self.runs] {
            *rows = rows.drain().map(|key| key + count).collect();
        }
    }

    /// Forgets the rows opened one by one, keeping whether every row is
    /// open, which names no row.
    fn forget_rows(&mut self) {
        self.expanded.clear();
        self.runs.clear();
    }

    /// Closes every row.
    pub fn fold_all(&mut self) {
        self.all_open = false;
        self.forget_rows();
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
    /// The approval the card shows while it is open. The card falls back to
    /// the first open one.
    pub shown_ask: RwSignal<Option<RequestId>>,
    /// What was typed and picked for each open approval.
    ask_drafts: Rc<RefCell<HashMap<RequestId, AskDraft>>>,
    /// Whether one of the detail fields holds the keyboard.
    pub typing: RwSignal<bool>,
    /// The row the vim cursor rail points at.
    pub cursor: RwSignal<Option<usize>>,
    /// The workbench signals an agent card opens a member through.
    pub agent_jump: AgentJump,
    /// The prompt box, which gets the keyboard back from the approval card.
    prompt: FocusTarget,
}

/// What the user typed or picked for an approval without answering it yet.
#[derive(Clone)]
pub struct AskDraft {
    /// The text of the own-words field.
    pub answer: RwSignal<String>,
    /// The field that shows below the options.
    pub field: RwSignal<Option<ApprovalField>>,
    /// The text of that field.
    pub text: RwSignal<String>,
    /// Why the text of that field was not taken.
    pub error: RwSignal<Option<String>>,
    /// The choices toggled on a multi-select question.
    pub picks: RwSignal<Vec<usize>>,
}

impl AskDraft {
    fn new() -> Self {
        Self {
            answer: RwSignal::new(String::new()),
            field: RwSignal::new(None),
            text: RwSignal::new(String::new()),
            error: RwSignal::new(None),
            picks: RwSignal::new(Vec::new()),
        }
    }
}

/// What the text of an approval's field is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalField {
    /// The command to run instead.
    Command,
    /// The rules to save, of this kind.
    Rules(RuleSet),
}

/// The workbench signals that show one subagent's transcript.
#[derive(Clone)]
pub struct AgentJump {
    /// Whether the workbench pane shows.
    pub open: RwSignal<bool>,
    /// The open workbench tab.
    pub tab: RwSignal<usize>,
    /// The subagent the workbench pins.
    pub agent: RwSignal<Option<String>>,
}

impl DetailState {
    /// Moves every row index these signals hold down by `count`, for an
    /// older page of `count` items that landed before the rows.
    pub fn shift(&self, count: usize) {
        self.fold.update(|fold| fold.shift(count));
        let down = |row: &mut Option<usize>| {
            if let Some(row) = row {
                *row += count;
            }
        };
        self.revise_open.update(down);
        self.cursor.update(down);
    }

    /// Forgets every row index these signals hold, for a transcript
    /// that is not the one they were set on.
    pub fn start_over(&self) {
        self.fold.update(FoldState::forget_rows);
        self.revise_open.set(None);
        self.cursor.set(None);
    }

    /// What was typed and picked for the approval `id` so far. It is kept
    /// until the approval is answered, also while the card shows another.
    #[must_use]
    pub fn ask_draft(&self, id: &RequestId) -> AskDraft {
        let mut drafts = self.ask_drafts.borrow_mut();
        drafts
            .entry(id.clone())
            .or_insert_with(AskDraft::new)
            .clone()
    }

    /// The approval of `asks` the card shows, and its place among them.
    fn shown<'a>(
        &self,
        asks: Vec<(&'a str, &'a PermissionAsk)>,
    ) -> Option<(usize, &'a str, &'a PermissionAsk)> {
        let shown = self.shown_ask.get();
        let at = asks
            .iter()
            .position(|(_, ask)| Some(&ask.request_id) == shown.as_ref())
            .unwrap_or(0);
        let (session, ask) = asks.into_iter().nth(at)?;
        Some((at, session, ask))
    }

    /// Creates the signals one transcript's detail rows read.
    #[must_use]
    pub fn new() -> Self {
        Self {
            fold: RwSignal::new(FoldState::default()),
            revise_open: RwSignal::new(None),
            revise_text: RwSignal::new(String::new()),
            shown_ask: RwSignal::new(None),
            ask_drafts: Rc::default(),
            typing: RwSignal::new(false),
            cursor: RwSignal::new(None),
            agent_jump: AgentJump {
                open: RwSignal::new(false),
                tab: RwSignal::new(0),
                agent: RwSignal::new(None),
            },
            prompt: FocusTarget::default(),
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

    /// Gives the keyboard to `prompt` once the last approval is answered.
    #[must_use]
    pub fn with_prompt(self, prompt: FocusTarget) -> Self {
        Self { prompt, ..self }
    }

    /// Opens agent members in the app's own workbench.
    #[must_use]
    pub fn with_agent_jump(self, agent_jump: AgentJump) -> Self {
        Self { agent_jump, ..self }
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

/// What a digit or letter key does to `ask`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DigitAction {
    /// Toggle the choice at this zero-based index.
    Toggle(usize),
    /// Answer with the option at this zero-based index.
    Answer(usize),
    /// Edit the command before answering.
    Edit,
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

/// Whether an answer to `ask` may carry a changed command.
fn can_edit(ask: &PermissionAsk) -> bool {
    ask.approval().is_some_and(|approval| approval.editable)
}

/// Decides what `letter` does to `ask`, with the letters the approval
/// panel of the terminal has. Only the asks of kage have them.
#[must_use]
pub fn letter_action(letter: char, ask: &PermissionAsk) -> Option<DigitAction> {
    ask.approval()?;
    let id = match letter {
        'y' => "allow",
        's' => "allow_session",
        'a' => "allow_always",
        'n' => "reject",
        'e' if can_edit(ask) => return Some(DigitAction::Edit),
        _ => return None,
    };
    let index = ask
        .options
        .iter()
        .position(|option| option.option_id == id)?;
    Some(DigitAction::Answer(index))
}

/// The letter an event types without a modifier.
fn letter_from_key(event: &smudge::core::input::KeyEvent) -> Option<char> {
    use smudge::core::input::Key;

    let held = event.modifiers;
    let Key::Character(text) = &event.key else {
        return None;
    };
    let plain = event.pressed && !held.control && !held.alt && !held.meta;
    plain.then(|| text.chars().next()).flatten()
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

/// What an approval card asks: whether kage may do what its call says, or
/// the title another agent gave its call.
#[must_use]
pub fn ask_title(ask: &PermissionAsk) -> String {
    let call = &ask.tool_call;
    let title = call.title.as_ref().unwrap_or(&call.tool_call_id);
    if ask.question.is_some() {
        return "A question for you".to_owned();
    }
    if ask.approval().is_none() {
        return title.clone();
    }
    let input = call.raw_input.as_ref().unwrap_or(&Value::Null);
    kage_client::tool_label::question(title, input, ask.change().is_some())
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
        .column()
        .width(pct(100.0))
        .into_any(),
    )
}

/// Whether the item at `index` of the active session has a detail row now.
/// An `agent` call gets one only once the engine announced its child.
pub(super) fn has_row(store: &Store, index: usize) -> bool {
    store.active_session().is_some_and(|session| {
        let item = session.items.get(index);
        item.is_some_and(|item| has_detail(session, item))
    })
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
            _ => false,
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
            "agent" | "swarm" => {
                for (id, agent) in &session.agents {
                    if agent.tool_call_id.as_deref() == Some(call.tool_call_id.as_str()) {
                        (id, format!("{:?}{:?}", agent.state, agent.reason)).hash(&mut hasher);
                    }
                }
            }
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
    row()
        .width(pct(100.0))
        .gap(Size {
            width: 4.0,
            height: 0.0,
        })
        .align_items(Align::Start)
        .child(cursor_rail(view.cursor.clone(), index))
        .child(column().grow(1.0).min_width(px(0.0)).child(body))
        .into_any()
}

/// The rail beside a transcript row, marked while the vim cursor points
/// at row `index`. Unmarked it keeps its width but takes no height, so a
/// row that draws nothing stays empty.
pub(super) fn cursor_rail(cursor: RwSignal<Option<usize>>, index: usize) -> impl IntoElement {
    panel().width(px(RAIL_W)).shrink(0.0).child(show(
        move || cursor.get() == Some(index),
        || label("\u{258c}").text_color(ColorToken::ACCENT),
    ))
}

/// The width the vim cursor rail keeps beside every row.
pub(super) const RAIL_W: f32 = 6.0;

/// Whether the plan update at `ix` was just produced by a `todo_list`
/// call, which already renders the same entries.
pub(super) fn plan_comes_from_todo_tool(session: &Session, ix: usize) -> bool {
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
        "agent" | "swarm" => {
            super::agent_card::agent_card(data, session, store, rows, view, index, call)
        }
        _ => None,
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
                        .child(fold_icon(open.clone(), ColorToken::TEXT_MUTED))
                        .cursor(Cursor::Pointer)
                        .on_press(move || fold.update(|state| state.toggle(index))),
                )
                .child(label(title).font_weight(600))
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
                .on_focus_within(move |focused| typing.set(focused))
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
    let complete = done == todos.len() && !todos.is_empty();
    let current = todos
        .iter()
        .find(|todo| todo.state == TodoState::Running)
        .map(|todo| todo.text.clone());
    let fold = view.fold.clone();
    let fold_open = view.fold.clone();
    let open = move || fold_open.get().is_open(index);
    let count = format!("{done}/{}", todos.len());
    let mut card = column().width(pct(100.0)).child(
        super::transcript::row_head(super::transcript::RowHead {
            lead: todo_icon().into_any(),
            verb: "Updated todos".to_owned(),
            target: if complete {
                Some("all done".to_owned())
            } else {
                current
            },
            meta: vec![if complete {
                super::transcript::Meta::Good(count)
            } else {
                super::transcript::Meta::Chip(count)
            }],
            open: Some(Rc::new(open)),
        })
        .activate_on_keys()
        .accessible_label("Toggle todos")
        .on_press(move || fold.update(|state| state.toggle(index))),
    );
    let fold_list = view.fold.clone();
    let entries = todos.to_vec();
    card = card.child(
        show(
            move || fold_list.get().is_open(index),
            move || todo_list(&entries),
        )
        .width(pct(100.0)),
    );
    card.into_any()
}

/// The todos in a framed well under their row head.
fn todo_list(todos: &[TodoRow]) -> AnyElement {
    super::tool_output::under_head(super::tool_output::detail_box(
        None,
        todo_checklist(todos).into_any(),
    ))
}

/// A progress bar across the top, then one line per todo with its state
/// glyph. Done todos read struck through and muted, and the running one
/// stands out.
pub(super) fn todo_checklist(todos: &[TodoRow]) -> Element<Panel> {
    let done = todos
        .iter()
        .filter(|todo| todo.state == TodoState::Done)
        .count();
    let share = if todos.is_empty() {
        0.0
    } else {
        done as f32 / todos.len() as f32 * 100.0
    };
    let fill = if done == todos.len() {
        KAGE_OK
    } else {
        KAGE_ACCENT
    };
    let bar = row()
        .width(pct(100.0))
        .height(px(3.0))
        .corner_radius(1.5)
        .background(KAGE_FILL)
        .child(
            panel()
                .width(pct(share))
                .height(pct(100.0))
                .corner_radius(1.5)
                .background(fill),
        );
    let mut list = column()
        .width(pct(100.0))
        .padding_edges(Edges {
            top: 12.0,
            right: 12.0,
            bottom: 8.0,
            left: 12.0,
        })
        .child(bar)
        .child(panel().height(px(6.0)));
    for todo in todos {
        let (glyph, tint) = match todo.state {
            TodoState::Done => ("circle-check", KAGE_OK),
            TodoState::Running => ("loader-circle", KAGE_ACCENT),
            TodoState::Failed => ("circle-x", KAGE_DANGER),
            TodoState::Pending => ("circle", KAGE_GHOST),
        };
        let style = SpanStyle {
            color: Some(
                match todo.state {
                    TodoState::Done => KAGE_MUTED,
                    TodoState::Running => KAGE_INK_STRONG,
                    TodoState::Failed => KAGE_DANGER,
                    TodoState::Pending => KAGE_INK,
                }
                .into(),
            ),
            weight: (todo.state == TodoState::Running).then_some(FontWeight::MEDIUM),
            strikethrough: todo.state == TodoState::Done,
            ..SpanStyle::default()
        };
        list = list.child(
            row()
                .width(pct(100.0))
                .min_height(px(26.0))
                .gap(Size {
                    width: 10.0,
                    height: 0.0,
                })
                .align_items(Align::Center)
                .child(state_glyph(glyph, tint))
                .child(
                    rich_text(Rc::from([Span::new(todo.text.clone(), style)]))
                        .font_size(13.0)
                        .grow(1.0)
                        .min_width(px(0.0)),
                ),
        );
    }
    list
}

/// A 14px state glyph in `tint`.
fn state_glyph(name: &'static str, tint: ColorToken) -> impl IntoElement {
    let source = super::brand::icon_image(name);
    image(move || source.image())
        .tint(tint)
        .width(px(14.0))
        .height(px(14.0))
        .shrink(0.0)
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

/// The grammar name for a path's extension.
pub(super) fn language_for(path: &str) -> String {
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

/// How long the options of a new approval card answer nothing, so that a key
/// meant for the prompt or a click meant for the card before it does not pick
/// one.
const ANSWER_GUARD: std::time::Duration = std::time::Duration::from_millis(400);

/// The window height the approval card leaves to the top bar, the prompt
/// box and some of the conversation.
const APPROVAL_LEAVES: f32 = 260.0;

/// The tallest a command or a change grows in an approval card before it
/// scrolls, so that the answers stay in view under it.
fn approval_detail_height() -> f32 {
    let window = smudge::core::window::size().height;
    if window > 0.0 {
        (window * 0.3).clamp(DETAIL_LINE * 3.0, OUTPUT_MAX_H)
    } else {
        OUTPUT_MAX_H
    }
}

/// The place of the approval card over the prompt box. Answering one ask
/// shows the next, and nothing shows while none is open. Another ask that
/// comes in does not take the place of the one on the card.
pub(super) fn approval_dock(state: &AppState) -> impl IntoElement + use<> {
    let (asks, tick) = (Rc::clone(&state.store), state.transcript_rows.clone());
    let store = Rc::clone(&state.store);
    let rows = state.transcript_rows.clone();
    let lines = state.transcript_lines.clone();
    let detail = state.detail.clone();
    let shown = state.detail.clone();
    let draft = state.composer_text.clone();
    for_each(
        move || {
            tick.with(|_| ());
            let data = asks.borrow();
            shown
                .shown(data.active_asks())
                .map(|(_, _, ask)| (ask.request_id.clone(), format!("{ask:?}")))
                .into_iter()
                .collect::<Vec<_>>()
        },
        Clone::clone,
        move |_| {
            let idle = draft.read(|text| text.to_string().is_empty());
            let Some(card) = approval_card(&store, &rows, &lines, &detail, idle) else {
                return column().into_any();
            };
            column()
                .width(pct(100.0))
                .align_items(Align::Center)
                .child(
                    scroll(card)
                        .width(pct(100.0))
                        .max_width(px(super::composer::COMPOSER_MAX_WIDTH))
                        .max_height(move || {
                            let window = smudge::core::window::size().height;
                            px((window - APPROVAL_LEAVES).max(APPROVAL_LEAVES))
                        }),
                )
                .child(spacer().height(px(8.0)))
                .into_any()
        },
    )
    .column()
    .width(pct(100.0))
}

/// The approval card of one open ask of the active session: the one the
/// user is at, else the oldest.
///
/// Draws nothing while no ask is open. A plain ask offers its options as
/// buttons and the number keys 1 to 9; a question offers its choices,
/// an own-words field and Skip, with choices toggling on a multi-select
/// question until Done sends them. With several asks open, the card counts
/// them and moves between them with its buttons or the left and right keys.
/// The card takes the keyboard when `takes_focus` is set, and its options
/// answer nothing in its first moments.
pub fn approval_card(
    store: &Rc<StoreCell>,
    rows: &RwSignal<Vec<TranscriptRow>>,
    lines: &RwSignal<Vec<String>>,
    view: &DetailState,
    takes_focus: bool,
) -> Option<AnyElement> {
    let data = store.borrow();
    let (_, session, ask) = view.shown(data.active_asks())?;
    let (session_id, ask) = (session.to_owned(), ask.clone());
    let byline = data.state().asker_byline(&session_id);
    let open_asks: HashSet<RequestId> = data
        .active_asks()
        .into_iter()
        .map(|(_, ask)| ask.request_id.clone())
        .collect();
    drop(data);

    view.ask_drafts
        .borrow_mut()
        .retain(|id, _| open_asks.contains(id));
    view.shown_ask.set(Some(ask.request_id.clone()));
    view.typing.set(false);
    let title = ask_title(&ask);
    let subject = subject_of(&ask).filter(|subject| !title.contains(subject.as_str()));
    let reason = reason_of(&ask);

    let open = OpenAsk {
        store: Rc::clone(store),
        rows: rows.clone(),
        lines: lines.clone(),
        view: view.clone(),
        draft: view.ask_draft(&ask.request_id),
        session: session_id,
        ask: ask.clone(),
        opened: smudge::core::timer::now(),
    };
    let keyed = open.clone();
    let key_handler = move |event: &smudge::core::input::KeyEvent| {
        use smudge::core::input::{Handled, Key};
        if keyed.view.typing.get() {
            return Handled::No;
        }
        if event.pressed && matches!(event.key, Key::ArrowLeft | Key::ArrowRight) {
            keyed.step(event.key == Key::ArrowRight);
            return Handled::Yes;
        }
        if event.repeat || !keyed.ready() {
            return Handled::No;
        }
        let action = match digit_from_key(event) {
            Some(digit) => digit_action(digit, &keyed.ask),
            None => letter_from_key(event).and_then(|letter| letter_action(letter, &keyed.ask)),
        };
        match action {
            Some(DigitAction::Toggle(index)) => {
                keyed.draft.picks.update(|picks| toggle_pick(picks, index));
            }
            Some(DigitAction::Answer(index)) => keyed.press(index),
            Some(DigitAction::Edit) => keyed.edit_command(),
            None => return Handled::No,
        }
        Handled::Yes
    };

    let mut card = panel()
        .column()
        .width(pct(100.0))
        .gap(CARD_GAP)
        .padding(px(10.0))
        .background(ColorToken::SURFACE)
        .corner_radius(6.0)
        .border(1.0)
        .border_color(ColorToken::BORDER)
        .focusable()
        .on_key_capture(key_handler)
        .child(
            row()
                .gap(ROW_GAP)
                .align_items(Align::Center)
                .child(label(title).font_weight(600))
                .child(spacer().grow(1.0))
                .child(label(byline.unwrap_or_default()).text_color(ColorToken::TEXT_MUTED))
                .child(ask_steps(&open)),
        );

    if takes_focus {
        card = card.autofocus();
    }
    if let Some(question) = &ask.question {
        card = card.child(question_body(&open, question));
    } else {
        card = card.child(ask_body(&open, subject, reason));
    }

    Some(card.into_any())
}

/// Which of the open asks the card shows, with buttons to the ones beside
/// it. Takes no room while only one is open.
fn ask_steps(open: &OpenAsk) -> impl IntoElement + use<> {
    let place = {
        let open = open.clone();
        Memo::new(move || open.place())
    };
    let several = place.clone();
    let step = |icon, name, forward| {
        let open = open.clone();
        small_icon_button(icon, name, move || open.step(forward))
    };
    let (previous, next) = (
        step("chevron-left", "Previous approval", false),
        step("chevron-right", "Next approval", true),
    );
    row()
        .gap(ROW_GAP)
        .align_items(Align::Center)
        .hidden(move || several.get().1 < 2)
        .child(previous)
        .child(
            label(move || {
                let (at, count) = place.get();
                format!("{} of {count}", at + 1)
            })
            .text_color(ColorToken::TEXT_MUTED),
        )
        .child(next)
}

/// The ask an approval card shows, with what an answer needs.
#[derive(Clone)]
struct OpenAsk {
    store: Rc<StoreCell>,
    rows: RwSignal<Vec<TranscriptRow>>,
    lines: RwSignal<Vec<String>>,
    view: DetailState,
    draft: AskDraft,
    session: String,
    ask: PermissionAsk,
    /// When the card came up.
    opened: web_time::Instant,
}

impl OpenAsk {
    /// Whether the card was up for long enough to be answered.
    fn ready(&self) -> bool {
        smudge::core::timer::now().saturating_duration_since(self.opened) >= ANSWER_GUARD
    }

    /// The place of this ask among the open ones, and how many there are.
    fn place(&self) -> (usize, usize) {
        self.rows.with(|_| ());
        let data = self.store.borrow();
        let asks = data.active_asks();
        let id = &self.ask.request_id;
        let at = asks.iter().position(|(_, ask)| ask.request_id == *id);
        (at.unwrap_or(0), asks.len())
    }

    /// Shows the next open ask, or the one before, round and round.
    fn step(&self, forward: bool) {
        let (at, count) = self.place();
        if count < 2 {
            return;
        }
        let to = (at + if forward { 1 } else { count - 1 }) % count;
        let next = {
            let data = self.store.borrow();
            let asks = data.active_asks();
            asks.get(to).map(|(_, ask)| ask.request_id.clone())
        };
        self.view.shown_ask.set(next);
    }

    /// Sends an answer that took one press, unless the card only just came
    /// up.
    fn answer(&self, decision: &PermissionDecision) {
        if self.ready() {
            self.reply(decision);
        }
    }

    /// Sends the answer and refreshes the rows the transcript reads.
    fn reply(&self, decision: &PermissionDecision) {
        let id = self.ask.request_id.clone();
        self.store
            .borrow_mut()
            .reply_permission(&self.session, id, decision);
        self.view.typing.set(false);
        if self.store.borrow().active_asks().is_empty() {
            self.view.prompt.request_focus(None);
        }
        refresh(&self.store, &self.rows, &self.lines);
    }

    /// Answers with the option or choice at `index`. The option that saves
    /// command rules shows them first.
    fn press(&self, index: usize) {
        let rules = self
            .ask
            .options
            .get(index)
            .filter(|option| option.option_id == "allow_always")
            .and(self.ask.approval())
            .and_then(|approval| {
                let set = RuleSet::from_key(approval.table.as_deref()?)?;
                Some((set, approval.rules.as_deref()?))
            });
        if let Some((set, rules)) = rules {
            self.open_field(ApprovalField::Rules(set), &RuleSet::joined(rules));
        } else if let Some(decision) = choice_decision(&self.ask, index) {
            self.answer(&decision);
        }
    }

    fn command(&self) -> &str {
        let input = self.ask.tool_call.raw_input.as_ref();
        input
            .and_then(|input| input.get("command")?.as_str())
            .unwrap_or("")
    }

    fn edit_command(&self) {
        self.open_field(ApprovalField::Command, self.command());
    }

    /// Shows the field for `what`, or closes it when it shows already.
    fn open_field(&self, what: ApprovalField, text: &str) {
        self.draft.error.set(None);
        if self.draft.field.get() == Some(what) {
            self.draft.field.set(None);
            self.view.typing.set(false);
            return;
        }
        self.draft.text.set(text.to_owned());
        self.draft.field.set(Some(what));
    }

    /// Answers with the text of the open field.
    fn send_field(&self) {
        let text = self.draft.text.get().trim().to_owned();
        let Some(what) = self.draft.field.get() else {
            return;
        };
        if text.is_empty() {
            return;
        }
        let (option_id, approval) = match what {
            ApprovalField::Command => {
                let changed = text != self.command().trim();
                (
                    "allow",
                    ApprovalMeta {
                        command: changed.then_some(text),
                        ..ApprovalMeta::default()
                    },
                )
            }
            ApprovalField::Rules(set) => match set.parse_allowed(&text) {
                Ok(rules) => (
                    "allow_always",
                    ApprovalMeta {
                        rules: Some(rules),
                        ..ApprovalMeta::default()
                    },
                ),
                Err(why) => {
                    self.draft.error.set(Some(why));
                    return;
                }
            },
        };
        self.reply(&PermissionDecision::Approval {
            option_id: option_id.to_owned(),
            approval,
        });
    }

    /// Refuses with the text of the own-words field, for the model.
    fn send_words(&self) {
        let text = self.draft.answer.get().trim().to_owned();
        let Some(option_id) = reject_option_id(&self.ask).map(str::to_owned) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        let decision = if self.ask.approval().is_some() {
            PermissionDecision::Approval {
                option_id,
                approval: ApprovalMeta {
                    message: Some(text),
                    ..ApprovalMeta::default()
                },
            }
        } else {
            PermissionDecision::Feedback {
                option_id,
                feedback: text,
            }
        };
        self.reply(&decision);
    }
}

/// A plain permission ask: its subject, reason, numbered options, the
/// field an option opens and the feedback field a reject option allows.
fn ask_body(open: &OpenAsk, subject: Option<String>, reason: Option<String>) -> AnyElement {
    let ask = &open.ask;
    let mut body = column().gap(CARD_GAP);
    if let Some(subject) = subject {
        body = body.child(
            panel()
                .padding(px(8.0))
                .background(ColorToken::SURFACE_HOVER)
                .corner_radius(4.0)
                .child(scroll(label(subject)).max_height(px(approval_detail_height()))),
        );
    }
    if let Some(change) = ask_change(ask) {
        let page = RwSignal::new((String::new(), 0));
        let call = &ask.tool_call;
        let view = change_view(
            Changes::of_file(change, &ask.subject()),
            approval_detail_height(),
            &call.tool_call_id,
            &page,
        );
        body = body.child(detail_box(None, view));
    } else if let Some(reason) = reason {
        body = body.child(label(reason).text_color(ColorToken::TEXT_MUTED));
    }

    // Every option draws. The first nine also carry their digit, and a
    // reject option reads as a refusal in the danger tone.
    let mut options = row().wrap(true).gap(CARD_GAP).align_items(Align::Center);
    for (index, option) in ask.options.iter().enumerate() {
        let text = option_label(index, &option.name);
        let pressed = open.clone();
        let button = if is_reject_option(option.kind) {
            button("").child(label(text).text_color(ColorToken::ERROR))
        } else if index == 0 {
            button(text).primary()
        } else {
            button(text)
        }
        .cursor(Cursor::Pointer)
        .on_press(move || pressed.press(index));
        options = options.child(button);
    }
    if can_edit(ask) {
        let pressed = open.clone();
        options = options.child(
            button("Edit the command first")
                .cursor(Cursor::Pointer)
                .on_press(move || pressed.edit_command()),
        );
    }
    body = body.child(options);

    let shown = open.draft.field.clone();
    let field = open.clone();
    body = body.child(for_each(
        move || shown.get().into_iter().collect(),
        |what| format!("{what:?}"),
        move |what| approval_field(&field, what),
    ));

    if reject_option_id(ask).is_some() {
        let pressed = open.clone();
        let entered = open.clone();
        let typing = open.view.typing.clone();
        let field = text_input(open.draft.answer.clone())
            .placeholder("Reject with feedback...")
            .grow(1.0)
            .on_focus_within(move |focused| typing.set(focused))
            .on_key_first(move |event| {
                use smudge::core::input::{Handled, Key};
                if event.pressed && event.key == Key::Enter {
                    entered.send_words();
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
                        .on_press(move || pressed.send_words()),
                ),
        );
    }

    body.into_any()
}

/// The field an approval's option opened: the command to run instead, or
/// the rules to save. Enter sends it and Shift with Enter starts a line.
fn approval_field(open: &OpenAsk, what: ApprovalField) -> AnyElement {
    let (help, send) = match what {
        ApprovalField::Rules(set) => (set.help(), "Save and run"),
        ApprovalField::Command => ("Change the command before it runs.", "Run it"),
    };
    let typing = open.view.typing.clone();
    let entered = open.clone();
    let pressed = open.clone();
    let field = text_area(open.draft.text.clone())
        .min_lines(1)
        .grow(1.0)
        .padding(px(8.0))
        .background(ColorToken::SURFACE_HOVER)
        .corner_radius(4.0)
        .autofocus()
        .on_focus_within(move |focused| typing.set(focused))
        .on_key_first(move |event| {
            use smudge::core::input::{Handled, Key};
            if event.pressed && event.key == Key::Enter && !event.modifiers.shift {
                entered.send_field();
                Handled::Yes
            } else {
                Handled::No
            }
        });
    let failed = open.draft.error.clone();
    let reason = open.draft.error.clone();
    column()
        .gap(CARD_GAP)
        .child(label(help).text_color(ColorToken::TEXT_MUTED))
        .child(
            row()
                .gap(ROW_GAP)
                .align_items(Align::Center)
                .child(field)
                .child(
                    button(send)
                        .primary()
                        .cursor(Cursor::Pointer)
                        .on_press(move || pressed.send_field()),
                ),
        )
        .child(show(
            move || failed.get().is_some(),
            move || {
                label(reason.get().unwrap_or_default())
                    .text_color(ColorToken::ERROR)
                    .into_any()
            },
        ))
        .into_any()
}

/// A question ask: the header, the question, its choices, an own-words
/// field, Done for a multi-select question and Skip.
fn question_body(open: &OpenAsk, question: &QuestionPrompt) -> AnyElement {
    let mut body = column().gap(CARD_GAP);
    if !question.header.is_empty() {
        body = body.child(
            label(question.header.clone())
                .font_weight(600)
                .text_color(ColorToken::ACCENT),
        );
    }
    body = body.child(label(question.question.clone()).font_weight(600));
    for (index, choice) in question.options.iter().enumerate() {
        body = body.child(question_choice(open, question, index, choice));
    }

    let typing = open.view.typing.clone();
    let entered = open.clone();
    let field = text_input(open.draft.answer.clone())
        .placeholder("Answer in your own words...")
        .grow(1.0)
        .on_focus_within(move |focused| typing.set(focused))
        .on_key_first(move |event| {
            use smudge::core::input::{Handled, Key};
            if !event.pressed || event.key != Key::Enter {
                return Handled::No;
            }
            let text = entered.draft.answer.get();
            if text.trim().is_empty() {
                return Handled::No;
            }
            entered.reply(&PermissionDecision::Answer {
                option_id: "choice-0".to_owned(),
                answer: vec![text.trim().to_owned()],
            });
            Handled::Yes
        });
    let mut actions = row().gap(ROW_GAP).align_items(Align::Center).child(field);

    if question.multi_select {
        let count = open.draft.picks.clone();
        let pressed = open.clone();
        let choices = question.options.clone();
        let done = button(move || format!("Done ({})", count.get().len()))
            .primary()
            .cursor(Cursor::Pointer)
            .on_press(move || {
                let picks = pressed.draft.picks.get();
                let labels: Vec<String> = picks
                    .iter()
                    .filter_map(|index| choices.get(*index))
                    .map(|choice| choice.label.clone())
                    .collect();
                if labels.is_empty() {
                    return;
                }
                let first = picks.first().copied().unwrap_or(0);
                pressed.reply(&PermissionDecision::Answer {
                    option_id: format!("choice-{first}"),
                    answer: labels,
                });
            });
        actions = actions.child(done);
    }

    if let Some(skip) = reject_option_id(&open.ask).map(str::to_owned) {
        let pressed = open.clone();
        actions = actions.child(
            button("Skip")
                .cursor(Cursor::Pointer)
                .on_press(move || pressed.answer(&PermissionDecision::Option(skip.clone()))),
        );
    }

    body.child(actions).into_any()
}

/// One choice of a question. The whole row takes a press, the description
/// included, and the leading number is the digit key that does the same. A
/// choice of a multi-select question toggles, any other answers.
fn question_choice(
    open: &OpenAsk,
    question: &QuestionPrompt,
    index: usize,
    choice: &QuestionChoice,
) -> impl IntoElement + use<> {
    let number = if index < 9 {
        format!("{}. ", index + 1)
    } else {
        String::new()
    };
    let text = choice.label.clone();
    let multi = question.multi_select;
    let named = if multi {
        text.clone()
    } else {
        format!("{number}{text}")
    };
    let pressed = open.clone();
    let picks = open.draft.picks.clone();
    panel()
        .column()
        .gap(Size {
            width: 0.0,
            height: 2.0,
        })
        .padding(px(4.0))
        .corner_radius(4.0)
        .hover(|patch| patch.background(ColorToken::SURFACE_HOVER))
        .activate_on_keys()
        .accessible_label(named)
        .cursor(Cursor::Pointer)
        .on_press(move || {
            if multi {
                pressed
                    .draft
                    .picks
                    .update(|picks| toggle_pick(picks, index));
            } else {
                pressed.answer(&PermissionDecision::Option(format!("choice-{index}")));
            }
        })
        .child(label(move || {
            let mark = match (multi, picks.get().contains(&index)) {
                (false, _) => "",
                (true, true) => "[x] ",
                (true, false) => "[ ] ",
            };
            format!("{number}{mark}{text}")
        }))
        .child(label(choice.description.clone()).text_color(ColorToken::TEXT_MUTED))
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

/// Reads the active session's rows and lines into their signals.
pub(super) fn refresh(
    store: &Rc<StoreCell>,
    rows: &RwSignal<Vec<TranscriptRow>>,
    lines: &RwSignal<Vec<String>>,
) {
    let data = store.borrow();
    rows.set(transcript_rows_from_store(&data));
    lines.set(transcript_lines_from_store(&data));
}
