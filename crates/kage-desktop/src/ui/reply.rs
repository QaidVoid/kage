//! An assistant message in the transcript, which grows while it is written.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use kage_client::reply;
use smudge::core::timer::{TimerHandle, after_cancellable, now};
use smudge::markdown::{MarkdownSource, markdown_blocks};
use smudge::prelude::*;
use web_time::Instant;

use super::controls::ends_selection;
use super::tool_output::ToolJumps;
use super::transcript::markdown_options;

/// An assistant message.
///
/// While the model writes it, a burst of text appears over a few steps and
/// a line counts the rows of a table that is not complete. The rest shows
/// at once when the message ends.
pub struct Reply {
    source: MarkdownSource,
    /// Everything that arrived.
    text: RefCell<String>,
    writing: RwSignal<Option<String>>,
    live: RefCell<Option<Live>>,
}

/// What a message that is still being written keeps.
struct Live {
    /// How much of the text its pace has reached, in bytes.
    reached: usize,
    /// How much of the text is on screen, in bytes. An open table stays off.
    shown: usize,
    /// When the next step may run.
    due: Instant,
    /// The step that is scheduled, while there is more to show.
    step: Option<TimerHandle>,
    /// Whether a burst appears over a few steps rather than at once.
    paced: bool,
}

impl Reply {
    /// A message that says `text` so far, all of it reached by its pace.
    /// `live` is whether the model is still writing it.
    #[must_use]
    pub fn new(text: &str, live: bool) -> Rc<Self> {
        let reply = Rc::new(Self {
            source: MarkdownSource::new(),
            text: RefCell::new(text.to_owned()),
            writing: RwSignal::new(None),
            live: RefCell::new(None),
        });
        if live {
            *reply.live.borrow_mut() = Some(Live {
                reached: text.len(),
                shown: 0,
                due: now(),
                step: None,
                paced: true,
            });
            reply.show_reached();
        } else {
            reply.source.push(text);
            reply.source.finish();
        }
        reply
    }

    /// Shows `text`, which starts with what arrived before. The first call
    /// with `live` false shows the whole message. `paced` is whether a burst
    /// appears over a few steps rather than at once. Returns `false`, and
    /// leaves the message as it is, when `text` starts otherwise.
    pub fn follow(self: &Rc<Self>, text: &str, live: bool, paced: bool) -> bool {
        let before = self.text.borrow().len();
        let Some(more) = text.strip_prefix(self.text.borrow().as_str()) else {
            return false;
        };
        self.text.borrow_mut().push_str(more);
        if live {
            self.write(before, paced);
        } else {
            self.end(more);
        }
        true
    }

    /// Goes on with the text after `before`, what the last call held.
    fn write(self: &Rc<Self>, before: usize, paced: bool) {
        if self.live.borrow().is_none() {
            *self.live.borrow_mut() = Some(Live {
                reached: before,
                shown: before,
                due: now(),
                step: None,
                paced,
            });
        }
        if self.text.borrow().len() == before {
            return;
        }
        let wait = {
            let mut live = self.live.borrow_mut();
            let Some(live) = live.as_mut() else { return };
            live.paced = paced;
            if live.step.is_some() {
                return;
            }
            let now = now();
            live.due = live.due.max(now);
            if paced {
                live.due - now
            } else {
                Duration::ZERO
            }
        };
        if wait.is_zero() {
            self.step();
        } else {
            self.schedule(wait);
        }
    }

    /// Shows the next part and schedules the one after it.
    fn step(self: &Rc<Self>) {
        let waits = {
            let mut live = self.live.borrow_mut();
            let Some(live) = live.as_mut() else { return };
            let now = now();
            let text = self.text.borrow();
            let rest = &text[live.reached..];
            let still = smudge::core::window::try_reduced_motion() == Some(true);
            let characters = if live.paced && !still {
                reply::next_characters(rest.chars().count(), now - live.due)
            } else {
                usize::MAX
            };
            live.reached += rest
                .char_indices()
                .nth(characters)
                .map_or(rest.len(), |(at, _)| at);
            live.due = now + reply::STEP;
            live.step = None;
            live.reached < text.len()
        };
        self.show_reached();
        if waits {
            self.schedule(reply::STEP);
        }
    }

    /// Runs [`Self::step`] after `wait`, unless the message goes away.
    fn schedule(self: &Rc<Self>, wait: Duration) {
        let reply = Rc::downgrade(self);
        let step = after_cancellable(wait, move || {
            if let Some(reply) = reply.upgrade() {
                reply.step();
            }
        });
        if let Some(live) = self.live.borrow_mut().as_mut() {
            live.step = Some(step);
        }
    }

    /// Puts what the pace has reached on screen, up to an open table.
    fn show_reached(&self) {
        let (more, note) = {
            let mut live = self.live.borrow_mut();
            let Some(live) = live.as_mut() else { return };
            let text = self.text.borrow();
            let reached = &text[..live.reached];
            let table = reply::open_table(reached);
            let end = table.unwrap_or(live.reached).max(live.shown);
            let more = reached[live.shown..end].to_owned();
            live.shown = end;
            (more, table.map(|at| reply::table_note(&reached[at..])))
        };
        if !more.is_empty() {
            self.source.push(&more);
        }
        if self.writing.read(|writing| *writing != note) {
            self.writing.set(note);
        }
    }

    /// Shows everything, of which `more` came last.
    fn end(&self, more: &str) {
        let live = self.live.borrow_mut().take();
        if live.is_none() && more.is_empty() {
            return;
        }
        match live {
            Some(live) => self.source.push(&self.text.borrow()[live.shown..]),
            None => self.source.push(more),
        }
        self.source.finish();
        if self.writing.read(Option::is_some) {
            self.writing.set(None);
        }
    }

    /// The Markdown that arrived so far.
    #[must_use]
    pub fn text(&self) -> String {
        self.text.borrow().trim_end().to_owned()
    }

    /// The message as Markdown, over the line about a table to come. A
    /// link to a file opens through `jumps`.
    #[must_use]
    pub fn view(&self, jumps: Option<&ToolJumps>) -> Element<Panel> {
        let (writing, note) = (self.writing.clone(), self.writing.clone());
        let (source, jumps) = (self.source.clone(), jumps.cloned());
        column()
            .width(pct(100.0))
            .child(
                ends_selection(move || markdown_blocks(&source, markdown_options(jumps.as_ref())))
                    .width(pct(100.0)),
            )
            .child(show(
                move || writing.get().is_some(),
                move || {
                    let note = note.clone();
                    label(move || note.get().unwrap_or_default())
                        .font_size(13.0)
                        .text_color(ColorToken::TEXT_MUTED)
                },
            ))
    }
}
