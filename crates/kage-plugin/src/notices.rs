//! What packages told the user, for the clients that show it.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use kage_core::sync::lock;

use crate::api::{HostLog, LogLevel, SharedHostLog};

/// How many notices are kept for clients that have not read them yet.
const KEPT: usize = 100;

/// The latest notices of a runtime. Clones share them.
#[derive(Clone, Default)]
pub struct Notices(Arc<Mutex<Kept>>);

#[derive(Default)]
struct Kept {
    latest: VecDeque<(LogLevel, String)>,
    total: u64,
}

impl Notices {
    /// How many notices there were so far.
    #[must_use]
    pub fn total(&self) -> u64 {
        lock(&self.0).total
    }

    /// The notices after the first `seen`, as far as they are kept.
    #[must_use]
    pub fn since(&self, seen: u64) -> Vec<(LogLevel, String)> {
        let kept = lock(&self.0);
        let unread = usize::try_from(kept.total.saturating_sub(seen)).unwrap_or(usize::MAX);
        let skipped = kept.latest.len().saturating_sub(unread);
        kept.latest.iter().skip(skipped).cloned().collect()
    }

    /// A log that keeps what it is told here and passes it on to `sink`.
    pub(crate) fn recording(&self, sink: SharedHostLog) -> SharedHostLog {
        Arc::new(Mutex::new(Box::new(Recording {
            notices: self.clone(),
            sink,
        })))
    }

    fn push(&self, level: LogLevel, message: &str) {
        let mut kept = lock(&self.0);
        if kept.latest.len() == KEPT {
            kept.latest.pop_front();
        }
        kept.latest.push_back((level, message.to_owned()));
        kept.total += 1;
    }
}

struct Recording {
    notices: Notices,
    sink: SharedHostLog,
}

impl HostLog for Recording {
    fn notify(&mut self, message: &str) {
        self.notices.push(LogLevel::Info, message);
        lock(&self.sink).notify(message);
    }

    fn log(&mut self, level: LogLevel, message: &str) {
        self.notices.push(level, message);
        lock(&self.sink).log(level, message);
    }

    fn notify_level(&mut self, level: LogLevel, message: &str) {
        self.notices.push(level, message);
        lock(&self.sink).notify_level(level, message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reader_gets_each_notice_once_and_misses_only_the_oldest() {
        let notices = Notices::default();
        notices.push(LogLevel::Info, "early");
        let seen = notices.total();
        notices.push(LogLevel::Error, "late");
        assert_eq!(notices.since(seen), [(LogLevel::Error, "late".to_owned())]);
        assert!(notices.since(notices.total()).is_empty());
        for count in 0..KEPT + 5 {
            notices.push(LogLevel::Info, &count.to_string());
        }
        let unread = notices.since(seen);
        assert_eq!(unread.len(), KEPT);
        assert_eq!(unread[0].1, "5");
    }
}
