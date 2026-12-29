//! The host log: where plugin notifications and log lines go.

use std::sync::{Arc, Mutex};

/// Severity tier for [`HostLog::log`] and [`HostLog::notify_level`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogLevel {
    /// Tracing-grade verbosity.
    Trace,
    /// Debug-grade information.
    Debug,
    /// Routine progress messages.
    Info,
    /// Recoverable concerns the user might want to know about.
    Warn,
    /// Failures the host should surface prominently.
    Error,
}

impl LogLevel {
    /// Parse a level name. Unknown values map to
    /// [`LogLevel::Info`] so a typo never silently drops a log line.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw {
            "trace" => Self::Trace,
            "debug" => Self::Debug,
            "warn" | "warning" => Self::Warn,
            "error" => Self::Error,
            _ => Self::Info,
        }
    }
}

/// Host sink for plugin notifications and log lines.
pub trait HostLog: Send {
    /// Show a short user-visible message.
    fn notify(&mut self, message: &str);
    /// Record a structured log line.
    fn log(&mut self, level: LogLevel, message: &str);
    /// Show a short user-visible message with its severity.
    ///
    /// By default, trace, debug, and info messages call [`Self::notify`],
    /// while warnings and errors call [`Self::log`] once. Hosts can override
    /// this method to preserve severity in their notification display.
    fn notify_level(&mut self, level: LogLevel, message: &str) {
        match level {
            LogLevel::Trace | LogLevel::Debug | LogLevel::Info => self.notify(message),
            LogLevel::Warn | LogLevel::Error => self.log(level, message),
        }
    }
}

/// Default sink that writes notifications and log lines to stderr.
#[derive(Debug, Default)]
pub struct StderrHostLog;

/// The exact stderr line of one notification, shared by print mode and
/// [`StderrHostLog`], so a notice reaches the terminal with the same
/// shape whether a plugin or the engine wrote it.
#[must_use]
pub fn stderr_notice(message: &str) -> String {
    format!("kage: {message}")
}

/// The exact stderr line of one log entry, shared by print mode and
/// [`StderrHostLog`].
#[must_use]
pub fn stderr_log(level: LogLevel, message: &str) -> String {
    format!("kage [{level:?}] {message}")
}

impl HostLog for StderrHostLog {
    fn notify(&mut self, message: &str) {
        eprintln!("{}", stderr_notice(message));
    }
    fn log(&mut self, level: LogLevel, message: &str) {
        eprintln!("{}", stderr_log(level, message));
    }
}

/// Shared, mutable handle to a [`HostLog`] the host and its plugins write to.
pub type SharedHostLog = Arc<Mutex<Box<dyn HostLog + Send>>>;

/// Construct a default shared host log backed by [`StderrHostLog`].
#[must_use]
pub fn default_host_log() -> SharedHostLog {
    Arc::new(Mutex::new(
        Box::new(StderrHostLog) as Box<dyn HostLog + Send>
    ))
}
