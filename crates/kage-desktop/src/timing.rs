//! What the app measures itself about each session's runs.
//!
//! A live thinking block, tool call and run end arrive without a clock. A
//! call counts from the moment its tool starts, after any approval.
//! The store stamps them as their frames arrive, so a row can say how
//! long it took. A loaded history carries the durations the engine
//! recorded instead, and those seed the same spans.

use std::collections::HashMap;
use std::time::Duration;

use kage_client::wire::{SubagentState, ToolCallStatus, TurnReason};
use kage_client::{Session, TranscriptItem};
use web_time::Instant;

/// When something began: the moment this app saw it, and how long it had
/// gone by then. Both are kept, because it may have begun before the clock
/// did, which starts with the page in a browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Start {
    seen: Instant,
    gone: Duration,
}

impl Start {
    /// Something that had gone for `gone` at `now`.
    fn ago(now: Instant, gone: Duration) -> Self {
        Self { seen: now, gone }
    }

    /// Something that begins at `now`.
    fn at(now: Instant) -> Self {
        Self::ago(now, Duration::ZERO)
    }

    /// How long it has gone at `now`.
    fn until(self, now: Instant) -> Duration {
        self.gone + now.saturating_duration_since(self.seen)
    }
}

/// Starts `held` at `now` unless it runs already. What the host says about
/// how long it has gone, in `told`, comes after the news that it runs and
/// replaces the guess.
fn start(held: Option<Start>, now: Instant, told: Option<u64>) -> Start {
    match (held, told.map(Duration::from_millis)) {
        (Some(held), None) => held,
        (Some(held), Some(gone)) if held.gone == gone => held,
        (_, gone) => Start::ago(now, gone.unwrap_or_default()),
    }
}

/// One measured span: when it began and, once it ended, how long it
/// took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    start: Start,
    took: Option<Duration>,
}

impl Span {
    /// A span that begins with `start`.
    fn open(start: Start) -> Self {
        Self { start, took: None }
    }

    /// How long the span took, once it ended.
    #[must_use]
    pub fn took(&self) -> Option<Duration> {
        self.took
    }
}

/// The end of one watched run: the wall clock it ended at and how long
/// it ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunEnd {
    /// Seconds since the Unix epoch when the run ended.
    pub at: i64,
    /// How long the run took from the prompt to its end.
    pub took: Duration,
}

/// The measured times of one session.
#[derive(Debug, Default)]
pub struct SessionTimes {
    /// When the run in flight began, while one runs.
    run_started: Option<Start>,
    /// Per thinking item index.
    thinking: HashMap<usize, Span>,
    /// Per tool call item index.
    tools: HashMap<usize, Span>,
    /// Per turn-end item index that closed a run.
    run_ends: HashMap<usize, RunEnd>,
    /// Per subagent session id.
    agents: HashMap<String, Span>,
    /// How many items the last observation saw.
    seen: usize,
}

impl SessionTimes {
    /// How long the run in flight has gone, while one runs.
    #[must_use]
    pub fn running_for(&self) -> Option<Duration> {
        self.run_started
            .map(|started| started.until(Instant::now()))
    }

    /// How long the thinking item at `ix` streamed, once it stopped.
    #[must_use]
    pub fn thinking(&self, ix: usize) -> Option<Duration> {
        self.thinking.get(&ix).and_then(Span::took)
    }

    /// How long the tool call at `ix` ran, once it ended.
    #[must_use]
    pub fn tool(&self, ix: usize) -> Option<Duration> {
        self.tools.get(&ix).and_then(Span::took)
    }

    /// How long subagent `id` has run, or ran once it ended.
    #[must_use]
    pub fn agent(&self, id: &str) -> Option<Duration> {
        let span = self.agents.get(id)?;
        let now = Instant::now();
        Some(span.took.unwrap_or_else(|| span.start.until(now)))
    }

    /// The end of the run the turn-end item at `ix` closed.
    #[must_use]
    pub fn run_end(&self, ix: usize) -> Option<RunEnd> {
        self.run_ends.get(&ix).copied()
    }

    /// Drops removed spans and moves retained spans to their new indices.
    fn discard_attempt(&mut self, removed: &[usize]) {
        remap(&mut self.thinking, removed);
        remap(&mut self.run_ends, removed);
        remap(&mut self.tools, removed);
        self.seen -= removed.partition_point(|&ix| ix < self.seen);
    }

    /// Moves every span up by `count`, for an older page that landed
    /// before the items.
    fn prepend(&mut self, count: usize) {
        for values in [&mut self.thinking, &mut self.tools] {
            *values = values
                .drain()
                .map(|(ix, span)| (ix + count, span))
                .collect();
        }
        self.run_ends = self
            .run_ends
            .drain()
            .map(|(ix, end)| (ix + count, end))
            .collect();
        self.seen += count;
    }

    /// Stamps what moved in `session` since the last observation, at
    /// `now` on the monotonic clock and `unix` on the wall clock.
    fn observe(&mut self, session: &Session, now: Instant, unix: i64) {
        let items = &session.items;
        if items.len() < self.seen {
            // A reload replays the history from scratch: the indices
            // name other items now.
            self.thinking.clear();
            self.run_ends.clear();
            self.tools.clear();
        }
        let joined = self.run_started.is_none() || session.run_gone_ms.is_some();
        if session.in_flight() || session.compacting {
            self.run_started = Some(start(self.run_started, now, session.run_gone_ms));
        }
        let last = items.len().checked_sub(1);
        for (ix, item) in items.iter().enumerate() {
            match item {
                TranscriptItem::Thinking {
                    took_ms: Some(ms), ..
                } => {
                    self.thinking.entry(ix).or_insert(recorded(now, *ms));
                }
                TranscriptItem::Thinking { .. } => {
                    if Some(ix) == last && session.in_flight() {
                        let span = Span::open(Start::at(now));
                        self.thinking.entry(ix).or_insert(span);
                    } else {
                        close(self.thinking.get_mut(&ix), now);
                    }
                }
                TranscriptItem::ToolCall(call) => match call.status {
                    ToolCallStatus::Pending => {}
                    ToolCallStatus::InProgress => {
                        if session.in_flight() {
                            let held = self.tools.get(&ix).map(|span| span.start);
                            let span = Span::open(start(held, now, call.took_ms));
                            self.tools.insert(ix, span);
                        }
                    }
                    _ => match call.took_ms {
                        Some(ms) => {
                            self.tools.entry(ix).or_insert(recorded(now, ms));
                        }
                        None => close(self.tools.get_mut(&ix), now),
                    },
                },
                TranscriptItem::User { steered: false, .. } if ix >= self.seen && !joined => {
                    self.run_started = Some(Start::at(now));
                }
                TranscriptItem::TurnEnd {
                    at: Some(at),
                    took_ms: Some(ms),
                    ..
                } => {
                    let took = Duration::from_millis(*ms);
                    self.run_ends.insert(ix, RunEnd { at: *at, took });
                }
                TranscriptItem::TurnEnd { reason, .. } if ix >= self.seen => {
                    if *reason != Some(TurnReason::ToolCalls)
                        && let Some(started) = self.run_started
                    {
                        self.run_ends.insert(
                            ix,
                            RunEnd {
                                at: unix,
                                took: started.until(now),
                            },
                        );
                    }
                }
                _ => {}
            }
        }
        for (id, agent) in &session.agents {
            let live = matches!(
                agent.state,
                None | Some(SubagentState::Running | SubagentState::Paused)
            );
            if live {
                if session.in_flight() {
                    let span = Span::open(Start::at(now));
                    self.agents.entry(id.clone()).or_insert(span);
                }
            } else {
                close(self.agents.get_mut(id), now);
            }
        }
        if !session.in_flight() && !session.compacting {
            self.run_started = None;
        }
        self.seen = items.len();
    }
}

/// Removes entries and shifts retained indices by the number removed before them.
fn remap<T>(values: &mut HashMap<usize, T>, removed: &[usize]) {
    *values = values
        .drain()
        .filter_map(|(ix, value)| {
            removed
                .binary_search(&ix)
                .err()
                .map(|before| (ix - before, value))
        })
        .collect();
}

/// A span that took `ms` milliseconds, as recorded, seen at `now`.
fn recorded(now: Instant, ms: u64) -> Span {
    Span {
        start: Start::at(now),
        took: Some(Duration::from_millis(ms)),
    }
}

/// Freezes an open span at `now`.
fn close(span: Option<&mut Span>, now: Instant) {
    if let Some(span) = span
        && span.took.is_none()
    {
        span.took = Some(span.start.until(now));
    }
}

/// The measured times of every session the store watched.
#[derive(Debug, Default)]
pub struct Timings {
    sessions: HashMap<String, SessionTimes>,
    /// When the last run of each session ended.
    last_ends: HashMap<String, i64>,
}

impl Timings {
    /// Stamps what moved in `session`.
    pub fn observe(&mut self, session: &Session) {
        let times = self.sessions.entry(session.id.clone()).or_default();
        times.observe(session, Instant::now(), crate::clock::unix_seconds());
        if let Some(end) = times.run_ends.values().map(|end| end.at).max() {
            self.last_ends.insert(session.id.clone(), end);
        }
    }

    /// When the last run of session `id` ended, in seconds since the Unix
    /// epoch. It outlives [`Timings::forget`], so the list of sessions can
    /// name it after the transcript is gone.
    #[must_use]
    pub fn last_end(&self, id: &str) -> Option<i64> {
        self.last_ends.get(id).copied()
    }

    /// Removes spans at the sorted original transcript indices in `removed`
    /// and remaps retained spans, preserving the active run clock.
    pub fn discard_attempt(&mut self, session_id: &str, removed: &[usize]) {
        if let Some(times) = self.sessions.get_mut(session_id) {
            times.discard_attempt(removed);
        }
    }

    /// Moves session `session_id`'s spans up by `count`, for an older
    /// page of `count` items that landed before its items.
    pub fn prepend(&mut self, session_id: &str, count: usize) {
        if let Some(times) = self.sessions.get_mut(session_id) {
            times.prepend(count);
        }
    }

    /// Forgets session `id`: the session was closed, so its measured
    /// times go with it instead of leaking. A later observation of
    /// the same id starts fresh.
    pub fn forget(&mut self, id: &str) {
        self.sessions.remove(id);
    }

    /// The measured times of session `id`, when any were taken.
    #[must_use]
    pub fn session(&self, id: &str) -> Option<&SessionTimes> {
        self.sessions.get(id)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use kage_client::wire::{ToolCallStatus, ToolKind, TurnReason};
    use kage_client::{Session, ToolCallItem, TranscriptItem};
    use web_time::Instant;

    use super::{SessionTimes, Start, Timings};

    fn call(id: &str, status: ToolCallStatus) -> TranscriptItem {
        TranscriptItem::ToolCall(ToolCallItem {
            tool_call_id: id.to_owned(),
            name: None,
            locations: None,
            title: "read".to_owned(),
            kind: ToolKind::Read,
            status,
            input: None,
            swarm: None,
            content: Vec::new(),
            raw_output: None,
            took_ms: None,
        })
    }

    #[test]
    fn a_watched_run_times_its_thinking_tools_and_end() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut session = Session::new("s1");
        let mut times = SessionTimes::default();

        session.running = true;
        session.items.push(TranscriptItem::Thinking {
            text: "hm".into(),
            took_ms: None,
        });
        times.observe(&session, at(0), 100);
        session.items.push(call("c1", ToolCallStatus::Pending));
        times.observe(&session, at(1_500), 101);
        session.items[1] = call("c1", ToolCallStatus::InProgress);
        times.observe(&session, at(3_000), 103);
        session.items[1] = call("c1", ToolCallStatus::Completed);
        session.items.push(TranscriptItem::TurnEnd {
            reason: Some(TurnReason::ToolCalls),
            at: None,
            took_ms: None,
            fields: Vec::new(),
            turn: None,
        });
        session.items.push(TranscriptItem::Assistant {
            text: "done".into(),
        });
        session.items.push(TranscriptItem::TurnEnd {
            reason: Some(TurnReason::NoToolCalls),
            at: None,
            took_ms: None,
            fields: Vec::new(),
            turn: None,
        });
        times.observe(&session, at(4_000), 104);
        session.running = false;
        times.observe(&session, at(4_100), 104);

        assert_eq!(times.thinking(0), Some(Duration::from_millis(1_500)));
        assert_eq!(
            times.tool(1),
            Some(Duration::from_millis(1_000)),
            "the wait before the tool started does not count"
        );
        assert_eq!(times.run_end(2), None, "tools followed that turn");
        let end = times.run_end(4).expect("the run end was watched");
        assert_eq!(end.at, 104);
        assert_eq!(end.took, Duration::from_millis(4_000));
    }

    #[test]
    fn a_queued_prompt_is_timed_from_its_own_start() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let prompt = || TranscriptItem::User {
            content: Vec::new(),
            steered: false,
        };
        let end = || TranscriptItem::TurnEnd {
            reason: Some(TurnReason::NoToolCalls),
            at: None,
            took_ms: None,
            fields: Vec::new(),
            turn: None,
        };
        let mut session = Session::new("s1");
        let mut times = SessionTimes::default();
        session.running = true;
        session.items.push(prompt());
        times.observe(&session, at(0), 100);
        session.items.push(end());
        times.observe(&session, at(25_000), 125);
        session.items.push(prompt());
        times.observe(&session, at(25_000), 125);
        session.items.push(end());
        times.observe(&session, at(26_000), 126);

        let took = |ix| times.run_end(ix).map(|end| end.took);
        assert_eq!(took(1), Some(Duration::from_secs(25)));
        assert_eq!(took(3), Some(Duration::from_secs(1)));
    }

    #[test]
    fn a_run_joined_midway_is_timed_from_its_own_start() {
        let before_the_clock = Duration::from_secs(10 * 365 * 24 * 3600);
        let gone = u64::try_from(before_the_clock.as_millis()).ok();
        let start = Instant::now();
        let mut session = Session::new("s1");
        session.running = true;
        let mut times = SessionTimes::default();
        times.observe(&session, start, 100);

        session.in_run = true;
        session.run_gone_ms = gone;
        times.observe(&session, start, 100);
        let prompt = TranscriptItem::User {
            content: Vec::new(),
            steered: false,
        };
        session.items =
            kage_client::Items::from(vec![prompt, call("c1", ToolCallStatus::InProgress)]);
        times.observe(&session, start, 100);
        if let TranscriptItem::ToolCall(call) = &mut session.items[1] {
            call.took_ms = gone;
        }
        times.observe(&session, start, 100);

        session.items[1] = call("c1", ToolCallStatus::Completed);
        session.items.push(TranscriptItem::TurnEnd {
            reason: Some(TurnReason::NoToolCalls),
            at: None,
            took_ms: None,
            fields: Vec::new(),
            turn: None,
        });
        times.observe(&session, start + Duration::from_secs(5), 105);
        let took = Some(before_the_clock + Duration::from_secs(5));
        assert_eq!(times.tool(1), took);
        assert_eq!(times.run_end(2).map(|end| end.took), took);
    }

    #[test]
    fn a_history_without_records_is_not_timed() {
        let mut session = Session::new("s1");
        session.items = kage_client::Items::from(vec![
            TranscriptItem::Thinking {
                text: "old".into(),
                took_ms: None,
            },
            call("c1", ToolCallStatus::Completed),
            TranscriptItem::TurnEnd {
                reason: Some(TurnReason::NoToolCalls),
                at: None,
                took_ms: None,
                fields: Vec::new(),
                turn: None,
            },
        ]);
        let mut times = SessionTimes::default();
        times.observe(&session, Instant::now(), 100);
        assert_eq!(times.thinking(0), None);
        assert_eq!(times.tool(1), None);
        assert_eq!(times.run_end(2), None);
    }

    #[test]
    fn the_end_of_the_last_run_outlives_the_transcript() {
        let mut session = Session::new("s1");
        session.items = kage_client::Items::from(vec![TranscriptItem::TurnEnd {
            reason: Some(TurnReason::NoToolCalls),
            at: Some(90),
            took_ms: Some(6_000),
            fields: Vec::new(),
            turn: None,
        }]);
        let mut timings = Timings::default();
        timings.observe(&session);
        timings.forget("s1");
        session.items.clear();
        timings.observe(&session);
        assert_eq!(timings.last_end("s1"), Some(90));
    }

    #[test]
    fn a_loaded_history_shows_the_recorded_times() {
        let mut session = Session::new("s1");
        let mut done = call("c1", ToolCallStatus::Completed);
        if let TranscriptItem::ToolCall(call) = &mut done {
            call.took_ms = Some(2_000);
        }
        session.items = kage_client::Items::from(vec![
            TranscriptItem::Thinking {
                text: "old".into(),
                took_ms: Some(2_400),
            },
            done,
            TranscriptItem::TurnEnd {
                reason: Some(TurnReason::NoToolCalls),
                at: Some(90),
                took_ms: Some(6_000),
                fields: Vec::new(),
                turn: None,
            },
        ]);
        let mut times = SessionTimes::default();
        times.observe(&session, Instant::now(), 100);
        assert_eq!(times.thinking(0), Some(Duration::from_millis(2_400)));
        assert_eq!(times.tool(1), Some(Duration::from_millis(2_000)));
        let end = times.run_end(2).expect("recorded");
        assert_eq!(end.at, 90);
        assert_eq!(end.took, Duration::from_millis(6_000));
    }

    #[test]
    fn discarding_later_output_preserves_live_measured_thinking_and_run_ends() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut session = Session::new("s1");
        session.running = true;
        let mut times = SessionTimes::default();
        times.observe(&session, at(0), 100);
        session.items.push(TranscriptItem::Thinking {
            text: "kept".into(),
            took_ms: None,
        });
        times.observe(&session, at(10), 100);
        session.items.push(TranscriptItem::Assistant {
            text: "done".into(),
        });
        times.observe(&session, at(30), 100);
        session.items.push(TranscriptItem::TurnEnd {
            reason: None,
            at: None,
            took_ms: None,
            fields: Vec::new(),
            turn: None,
        });
        times.observe(&session, at(60), 101);
        session.running = false;
        times.observe(&session, at(60), 101);
        let end = times.run_end(2).expect("measured run end");
        assert_eq!(end.took, Duration::from_millis(60));
        session.running = true;
        session.items.push(TranscriptItem::Thinking {
            text: "failed".into(),
            took_ms: None,
        });
        times.observe(&session, at(100), 102);
        session.items[3] = TranscriptItem::Notice {
            tone: kage_client::wire::NoticeTone::Info,
            text: "retry".into(),
        };
        times.discard_attempt(&[3]);
        times.observe(&session, at(150), 102);
        assert_eq!(times.thinking(0), Some(Duration::from_millis(20)));
        assert_eq!(times.run_end(2), Some(end));
        assert_eq!(times.thinking(3), None);
        assert_eq!(
            times.run_started,
            Some(Start::at(at(100))),
            "retry preserves the run clock"
        );
        assert_eq!(times.seen, session.items.len());
    }

    #[test]
    fn same_id_tools_have_independent_spans_across_discard_and_replacement() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut session = Session::new("s1");
        session.running = true;
        session.items.push(call("same", ToolCallStatus::InProgress));
        let mut times = SessionTimes::default();
        times.observe(&session, at(0), 100);
        session.items[0] = call("same", ToolCallStatus::Completed);
        times.observe(&session, at(10), 100);
        session.items.push(call("same", ToolCallStatus::InProgress));
        times.observe(&session, at(20), 100);
        session.items.push(TranscriptItem::Notice {
            tone: kage_client::wire::NoticeTone::Info,
            text: "retained".into(),
        });
        session
            .items
            .push(call("retained", ToolCallStatus::InProgress));
        times.observe(&session, at(30), 100);
        session.items.remove(1);
        session.items.push(TranscriptItem::Notice {
            tone: kage_client::wire::NoticeTone::Info,
            text: "retry".into(),
        });
        times.discard_attempt(&[1]);
        times.observe(&session, at(40), 100);
        assert_eq!(times.tool(0), Some(Duration::from_millis(10)));
        assert!(!times.tools.contains_key(&1));
        assert_eq!(times.tools[&2].start, Start::at(at(30)));
        assert!(!times.tools.contains_key(&3));
        session.items.push(call("same", ToolCallStatus::InProgress));
        times.observe(&session, at(50), 100);
        session.items[2] = call("retained", ToolCallStatus::Completed);
        session.items[4] = call("same", ToolCallStatus::Completed);
        times.observe(&session, at(80), 100);
        assert_eq!(times.tool(0), Some(Duration::from_millis(10)));
        assert_eq!(times.tool(2), Some(Duration::from_millis(50)));
        assert_eq!(times.tool(4), Some(Duration::from_millis(30)));
        assert_eq!(times.run_started, Some(Start::at(at(0))));
    }

    #[test]
    fn remapping_preserves_thinking_and_run_end_spans_after_removed_indices() {
        let start = Instant::now();
        let mut session = Session::new("s1");
        session.items = kage_client::Items::from(vec![
            call("removed", ToolCallStatus::Pending),
            TranscriptItem::Thinking {
                text: "retained".into(),
                took_ms: Some(25),
            },
            call("also removed", ToolCallStatus::Pending),
            TranscriptItem::TurnEnd {
                reason: None,
                at: Some(100),
                took_ms: Some(50),
                fields: Vec::new(),
                turn: None,
            },
        ]);
        let mut times = SessionTimes::default();
        times.observe(&session, start, 100);
        let end = times.run_end(3);
        times.discard_attempt(&[0, 2]);
        assert_eq!(times.thinking(0), Some(Duration::from_millis(25)));
        assert_eq!(times.thinking(1), None);
        assert_eq!(times.run_end(1), end);
        assert_eq!(times.run_end(3), None);
        assert_eq!(times.seen, 2);
    }

    #[test]
    fn a_forgotten_session_leaves_nothing_and_can_be_watched_again() {
        let mut session = Session::new("s1");
        session.items = kage_client::Items::from(vec![TranscriptItem::Thinking {
            text: "hm".into(),
            took_ms: Some(10),
        }]);
        let mut timings = super::Timings::default();
        timings.observe(&session);
        assert!(timings.session("s1").is_some());
        timings.forget("s1");
        assert!(timings.session("s1").is_none(), "the close prunes");
        timings.forget("never-seen");
        timings.observe(&session);
        assert!(
            timings.session("s1").is_some(),
            "a later observation starts fresh"
        );
    }
}
