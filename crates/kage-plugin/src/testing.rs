//! Test helpers: a host log that records what plugins send to it.

use std::sync::{Arc, Mutex};

use kage_core::sync::lock;

use crate::api::{HostLog, LogLevel, SharedHostLog};

/// Notifications and log lines a plugin emitted through the host sink.
#[derive(Debug, Default, Clone)]
pub struct RecordedOutput {
    /// Notifications, in order.
    pub notifications: Vec<String>,
    /// Log lines as `(level, message)`, in order.
    pub logs: Vec<(LogLevel, String)>,
}

/// A shareable [`HostLog`] that records everything a plugin emits.
///
/// Clones share the same buffer, so the handle returned alongside the
/// runtime reads what the plugin emitted after evaluation.
#[derive(Clone, Default)]
pub struct RecordingSink(Arc<Mutex<RecordedOutput>>);

impl RecordingSink {
    /// Snapshot what the plugin has emitted so far.
    #[must_use]
    pub fn snapshot(&self) -> RecordedOutput {
        lock(&self.0).clone()
    }
}

impl HostLog for RecordingSink {
    fn notify(&mut self, message: &str) {
        lock(&self.0).notifications.push(message.to_owned());
    }

    fn log(&mut self, level: LogLevel, message: &str) {
        lock(&self.0).logs.push((level, message.to_owned()));
    }
}

/// Build a [`SharedHostLog`] backed by a [`RecordingSink`], returning the
/// readable handle and the sink to hand to
/// [`crate::PluginRuntimeBuilder::sink`].
#[must_use]
pub fn recording_sink() -> (RecordingSink, SharedHostLog) {
    let sink = RecordingSink::default();
    let shared: SharedHostLog =
        Arc::new(Mutex::new(Box::new(sink.clone()) as Box<dyn HostLog + Send>));
    (sink, shared)
}
