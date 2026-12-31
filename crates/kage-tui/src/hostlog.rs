//! The sink for what plugins and the host report in the terminal UI.
//!
//! Plugins and embedded hosts share it, so startup and background
//! messages use the same notifications as the App's own.

use std::sync::{Arc, Mutex};

use kage_core::protocol::NoticeLevel;
use kage_core::sync::lock;
use kage_plugin::{HostLog, LogLevel, SharedHostLog};

use crate::notifications::SharedNotifications;

const SOURCE: &str = "runtime";

/// Build a host sink that adds a line to the conversation for every
/// notification and for warnings and errors that are logged. Other log
/// lines only enter the notification history.
#[must_use]
pub fn notification_host_log(notifications: SharedNotifications) -> SharedHostLog {
    Arc::new(Mutex::new(Box::new(NotificationHostLog { notifications })))
}

struct NotificationHostLog {
    notifications: SharedNotifications,
}

impl HostLog for NotificationHostLog {
    fn notify(&mut self, message: &str) {
        self.notify_level(LogLevel::Info, message);
    }

    fn notify_level(&mut self, level: LogLevel, message: &str) {
        let mut notifications = lock(&self.notifications);
        match level {
            LogLevel::Trace | LogLevel::Debug => {
                notifications.record(NoticeLevel::Info, SOURCE, message);
            }
            LogLevel::Info => notifications.announce(NoticeLevel::Info, SOURCE, message),
            LogLevel::Warn => notifications.announce(NoticeLevel::Warning, SOURCE, message),
            LogLevel::Error => notifications.announce(NoticeLevel::Error, SOURCE, message),
        }
    }

    fn log(&mut self, level: LogLevel, message: &str) {
        if level == LogLevel::Info {
            lock(&self.notifications).record(NoticeLevel::Info, SOURCE, message);
        } else {
            self.notify_level(level, message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared_notifications;

    #[test]
    fn notifications_and_problems_become_lines_and_other_logs_do_not() {
        let notifications = shared_notifications();
        let sink = notification_host_log(notifications.clone());
        lock(&sink).log(LogLevel::Debug, "debug detail");
        lock(&sink).log(LogLevel::Info, "routine detail");
        lock(&sink).notify("build finished");
        lock(&sink).log(LogLevel::Warn, "startup warning");
        lock(&sink).log(LogLevel::Error, "live error");
        let mut state = lock(&notifications);
        assert_eq!(
            state.take_lines(),
            [
                (NoticeLevel::Info, "build finished".to_owned()),
                (NoticeLevel::Warning, "startup warning".to_owned()),
                (NoticeLevel::Error, "live error".to_owned()),
            ]
        );
        assert_eq!(state.history.len(), 5);
        assert_eq!(state.unread_count(), 2);
    }
}
