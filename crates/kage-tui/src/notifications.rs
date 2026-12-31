//! What kage tells the user outside a turn, and where it shows.
//!
//! A flash answers what the user just did, such as a copy, for a moment
//! in the prompt's top rule. A line stays in the conversation, for what
//! the user may want to find later. Both also enter the history that
//! `/notifications` lists. Any thread may add one, and the App moves
//! the lines into the conversation when it draws.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kage_core::protocol::NoticeLevel;

/// How long a flash stays in the prompt's rule.
pub const FLASH_DURATION: Duration = Duration::from_secs(5);

/// Maximum number of grouped notifications retained for this session.
pub const MAX_NOTIFICATION_HISTORY: usize = 100;

const DEDUP_WINDOW: Duration = Duration::from_secs(5);

/// The message the prompt's rule shows for a moment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Flash {
    /// Severity or intent of the message.
    pub level: NoticeLevel,
    /// The whole message.
    pub text: String,
    /// When the message leaves the rule.
    pub until: Instant,
}

/// A group of identical notifications retained in session history.
#[derive(Clone, Debug)]
pub struct Notification {
    /// Complete, untruncated message text.
    pub text: String,
    /// Severity or intent of the message.
    pub level: NoticeLevel,
    /// Component or plugin that produced the message.
    pub source: String,
    /// Number of events represented by this group.
    pub count: u64,
    /// Monotonic time of the first event in this group.
    pub first_seen: Instant,
    /// Monotonic time of the most recent event in this group.
    pub last_seen: Instant,
    /// Whether this group is a warning or error the user has not
    /// reviewed yet. Never set for a flash, which answers something the
    /// user just did.
    pub unread: bool,
}

/// The current flash, the lines waiting for the conversation, and the
/// history of both.
#[derive(Debug, Default)]
pub struct Notifications {
    /// Notification groups ordered by their most recent occurrence.
    pub history: VecDeque<Notification>,
    flash: Option<Flash>,
    lines: VecDeque<(NoticeLevel, String)>,
    revision: u64,
}

impl Notifications {
    /// A number that changes whenever something the screen shows does.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Count unread warning and error groups, not individual repeats.
    #[must_use]
    pub fn unread_count(&self) -> usize {
        self.history.iter().filter(|entry| entry.unread).count()
    }

    /// The flash on screen, if any.
    #[must_use]
    pub const fn current_flash(&self) -> Option<&Flash> {
        self.flash.as_ref()
    }

    /// Show the answer to something the user just did in the prompt's
    /// rule. It replaces the flash before it.
    pub fn flash(&mut self, level: NoticeLevel, source: &str, text: impl Into<String>) {
        let text = text.into();
        self.remember(level, source, &text, false);
        self.flash = Some(Flash {
            level,
            text,
            until: Instant::now() + FLASH_DURATION,
        });
    }

    /// Add a line to the conversation for something the user asked for
    /// that did not work. Each failure gets its line, repeated or not.
    pub fn report(&mut self, level: NoticeLevel, source: &str, text: impl Into<String>) {
        let text = text.into();
        self.remember(level, source, &text, needs_attention(level));
        self.queue(level, text);
    }

    /// Add a line to the conversation for something that happened in the
    /// background. A repeat only counts in the history: within five
    /// seconds, and for a warning or an error until it is reviewed.
    pub fn announce(&mut self, level: NoticeLevel, source: &str, text: impl Into<String>) {
        let text = text.into();
        if self.remember(level, source, &text, needs_attention(level)) {
            self.queue(level, text);
        }
    }

    /// Keep a message in the history only.
    pub fn record(&mut self, level: NoticeLevel, source: &str, text: &str) {
        self.remember(level, source, text, false);
    }

    /// Move the flash into the conversation unless `fits` accepts it,
    /// and drop it once its time is over.
    pub fn settle_flash(&mut self, now: Instant, fits: impl Fn(&str) -> bool) {
        let Some(flash) = self
            .flash
            .take_if(|flash| flash.until <= now || !fits(&flash.text))
        else {
            return;
        };
        self.revision = self.revision.wrapping_add(1);
        if flash.until > now {
            self.queue(flash.level, flash.text);
        }
    }

    /// The lines that wait for the conversation, oldest first.
    pub fn take_lines(&mut self) -> VecDeque<(NoticeLevel, String)> {
        std::mem::take(&mut self.lines)
    }

    /// Mark every message reviewed without removing any.
    pub fn mark_reviewed(&mut self) {
        for entry in &mut self.history {
            entry.unread = false;
        }
        self.revision = self.revision.wrapping_add(1);
    }

    fn queue(&mut self, level: NoticeLevel, text: String) {
        if self.lines.len() >= MAX_NOTIFICATION_HISTORY {
            self.lines.pop_front();
        }
        self.lines.push_back((level, text));
    }

    /// Adds a message to the history. Returns whether it is new, rather
    /// than one more of a group.
    fn remember(&mut self, level: NoticeLevel, source: &str, text: &str, unread: bool) -> bool {
        let now = Instant::now();
        self.revision = self.revision.wrapping_add(1);
        let group = self.history.iter().rposition(|entry| {
            entry.text == text
                && entry.level == level
                && entry.source == source
                && (entry.unread
                    || (!unread && now.saturating_duration_since(entry.last_seen) <= DEDUP_WINDOW))
        });
        if let Some(mut entry) = group.and_then(|index| self.history.remove(index)) {
            entry.count = entry.count.saturating_add(1);
            entry.last_seen = now;
            self.history.push_back(entry);
            return false;
        }
        if self.history.len() >= MAX_NOTIFICATION_HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(Notification {
            text: text.to_owned(),
            level,
            source: source.to_owned(),
            count: 1,
            first_seen: now,
            last_seen: now,
            unread,
        });
        true
    }
}

/// Notifications shared by the App and the sinks of other threads.
pub type SharedNotifications = Arc<Mutex<Notifications>>;

/// Construct empty shared notifications.
#[must_use]
pub fn shared_notifications() -> SharedNotifications {
    Arc::new(Mutex::new(Notifications::default()))
}

/// The kind of the conversation block that shows a notice of `level`.
#[must_use]
pub(crate) const fn block_kind(level: NoticeLevel) -> &'static str {
    match level {
        NoticeLevel::Error => "kage:error",
        NoticeLevel::Warning => "kage:warning",
        NoticeLevel::Info | NoticeLevel::Success => "kage:notify",
    }
}

const fn needs_attention(level: NoticeLevel) -> bool {
    matches!(level, NoticeLevel::Warning | NoticeLevel::Error)
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn fits(_: &str) -> bool {
        true
    }

    #[test]
    fn a_repeated_background_warning_adds_one_line_until_reviewed() {
        let mut notes = Notifications::default();
        for _ in 0..8 {
            notes.announce(NoticeLevel::Warning, "runtime", "plugin failed");
        }
        assert_eq!(notes.take_lines().len(), 1);
        assert_eq!(notes.history.len(), 1);
        assert_eq!(notes.history[0].count, 8);
        assert_eq!(notes.unread_count(), 1);

        notes.mark_reviewed();
        notes.announce(NoticeLevel::Warning, "runtime", "plugin failed");
        assert_eq!(notes.take_lines().len(), 1);
        assert_eq!(notes.unread_count(), 1);
    }

    #[test]
    fn a_failure_the_user_repeats_adds_a_line_each_time() {
        let mut notes = Notifications::default();
        notes.report(NoticeLevel::Error, "kage", "fork: no such file");
        notes.report(NoticeLevel::Error, "kage", "fork: no such file");
        assert_eq!(notes.take_lines().len(), 2);
        assert_eq!(notes.unread_count(), 1);
    }

    #[test]
    fn a_flash_is_replaced_expires_and_never_asks_for_review() {
        let mut notes = Notifications::default();
        notes.flash(NoticeLevel::Warning, "kage", "no thinking levels");
        notes.flash(NoticeLevel::Info, "kage", "copied");
        assert_eq!(notes.current_flash().unwrap().text, "copied");
        assert_eq!(notes.unread_count(), 0);
        assert_eq!(notes.history.len(), 2);

        notes.settle_flash(Instant::now() + FLASH_DURATION, fits);
        assert!(notes.current_flash().is_none());
        assert!(notes.take_lines().is_empty());
    }

    #[test]
    fn history_and_waiting_lines_are_bounded() {
        let mut notes = Notifications::default();
        for index in 0..MAX_NOTIFICATION_HISTORY + 5 {
            notes.announce(NoticeLevel::Info, "runtime", format!("message {index}"));
        }
        assert_eq!(notes.history.len(), MAX_NOTIFICATION_HISTORY);
        assert_eq!(notes.history[0].text, "message 5");
        assert_eq!(notes.take_lines().len(), MAX_NOTIFICATION_HISTORY);
    }
}
