//! Preview loading for the inline completion panel.
//!
//! A preview is read on a worker thread so a large file never blocks
//! the frame that asked for it. Each request carries a generation
//! number; a result from an older generation is discarded when the
//! selection has moved on.

use std::fs::File;
use std::io::{Read, Seek as _, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::Receiver;

use super::model::PreviewSpec;

/// Wait before a stable selection starts loading its preview.
pub const PREVIEW_DELAY: Duration = Duration::from_millis(120);

/// Default byte cap for one preview.
pub const DEFAULT_MAX_BYTES: usize = 65_536;

/// Default line cap for one preview.
pub const DEFAULT_MAX_LINES: usize = 200;

/// Session previews show at most this many trailing entries.
pub const SESSION_PREVIEW_LINES: usize = 20;

/// Caps applied to one preview read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PreviewLimit {
    /// Most bytes the source may read.
    pub max_bytes: usize,
    /// Most lines the preview may keep.
    pub max_lines: usize,
}

impl Default for PreviewLimit {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            max_lines: DEFAULT_MAX_LINES,
        }
    }
}

/// Text a preview pane can paint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Preview {
    /// Preview lines, already capped.
    pub lines: Vec<String>,
    /// Number of bytes the source read.
    pub read_bytes: usize,
    /// Whether the source stopped before the end of the input.
    pub truncated: bool,
}

/// Why a preview could not be produced.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PreviewError {
    /// The source could not be read.
    Read(String),
    /// The source does not support previews.
    Unsupported,
}

impl std::fmt::Display for PreviewError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(message) => write!(formatter, "{message}"),
            Self::Unsupported => write!(formatter, "preview unavailable"),
        }
    }
}

/// A source that can load one candidate preview.
pub trait PreviewSource: Send + Sync {
    /// Load `spec` within `limit`.
    fn load(&self, spec: &PreviewSpec, limit: PreviewLimit) -> Result<Preview, PreviewError>;
}

/// Preview source backed by the filesystem.
#[derive(Clone, Copy, Debug, Default)]
pub struct FsPreviewSource;

impl PreviewSource for FsPreviewSource {
    fn load(&self, spec: &PreviewSpec, limit: PreviewLimit) -> Result<Preview, PreviewError> {
        match spec {
            PreviewSpec::File(path) => load_file(path, limit),
            PreviewSpec::Session(path) => load_session(path, limit),
            PreviewSpec::Text(text) => Ok(preview_text(text, limit)),
        }
    }
}

/// State of the preview for the selected candidate.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum PreviewState {
    /// No preview is selected.
    #[default]
    Idle,
    /// A read is in flight.
    Loading,
    /// The read finished.
    Ready(Preview),
    /// The read failed.
    Failed(String),
}

struct PreviewJob {
    generation: u64,
    receiver: Receiver<(u64, Result<Preview, PreviewError>)>,
}

/// Runs preview reads on worker threads and keeps only the newest.
pub struct PreviewLoader {
    source: Arc<dyn PreviewSource>,
    limit: PreviewLimit,
    generation: u64,
    job: Option<PreviewJob>,
    state: PreviewState,
}

impl PreviewLoader {
    /// Build a loader over `source`.
    #[must_use]
    pub fn new(source: Arc<dyn PreviewSource>, limit: PreviewLimit) -> Self {
        Self {
            source,
            limit,
            generation: 0,
            job: None,
            state: PreviewState::Idle,
        }
    }

    /// The state of the newest request.
    #[must_use]
    pub fn state(&self) -> &PreviewState {
        &self.state
    }

    /// The generation of the newest request.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Start a read for `spec`, discarding any earlier request.
    pub fn request(&mut self, spec: PreviewSpec) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let source = Arc::clone(&self.source);
        let limit = self.limit;
        let (sender, receiver) = crossbeam_channel::unbounded();
        std::thread::spawn(move || {
            let result = source.load(&spec, limit);
            let _ = sender.send((generation, result));
        });
        self.job = Some(PreviewJob {
            generation,
            receiver,
        });
        self.state = PreviewState::Loading;
    }

    /// Show literal `text` at once, dropping any read in flight. Text
    /// needs no read.
    pub fn show_text(&mut self, text: &str) {
        self.cancel();
        self.state = PreviewState::Ready(preview_text(text, self.limit));
    }

    /// Drop the current request and its result.
    pub fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.job = None;
        self.state = PreviewState::Idle;
    }

    /// Take a finished result without blocking. Returns whether the
    /// visible state changed.
    pub fn poll(&mut self) -> bool {
        let Some(job) = self.job.as_ref() else {
            return false;
        };
        let generation = job.generation;
        match job.receiver.try_recv() {
            Ok((generation, result)) => self.finish(generation, result),
            Err(crossbeam_channel::TryRecvError::Empty) => false,
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                self.job = None;
                if generation == self.generation {
                    self.state = PreviewState::Failed("preview stopped".to_owned());
                    true
                } else {
                    false
                }
            }
        }
    }

    fn finish(&mut self, generation: u64, result: Result<Preview, PreviewError>) -> bool {
        if generation != self.generation {
            return false;
        }
        self.job = None;
        self.state = match result {
            Ok(preview) => PreviewState::Ready(preview),
            Err(error) => PreviewState::Failed(error.to_string()),
        };
        true
    }
}

fn load_file(path: &Path, limit: PreviewLimit) -> Result<Preview, PreviewError> {
    let file = File::open(path).map_err(|error| PreviewError::Read(error.to_string()))?;
    read_file_preview(file, limit)
}

fn read_file_preview(reader: impl Read, limit: PreviewLimit) -> Result<Preview, PreviewError> {
    let max_bytes = u64::try_from(limit.max_bytes).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| PreviewError::Read(error.to_string()))?;
    let byte_truncated = bytes.len() > limit.max_bytes;
    bytes.truncate(limit.max_bytes);
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<String> = text.lines().map(ToOwned::to_owned).collect();
    let line_truncated = lines.len() > limit.max_lines;
    lines.truncate(limit.max_lines);
    Ok(Preview {
        lines,
        read_bytes: bytes.len(),
        truncated: byte_truncated || line_truncated,
    })
}

fn load_session(path: &Path, limit: PreviewLimit) -> Result<Preview, PreviewError> {
    let mut file = File::open(path).map_err(|error| PreviewError::Read(error.to_string()))?;
    let length = file
        .metadata()
        .map_err(|error| PreviewError::Read(error.to_string()))?
        .len();
    let max_bytes = u64::try_from(limit.max_bytes).unwrap_or(u64::MAX);
    let start = length.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start))
        .map_err(|error| PreviewError::Read(error.to_string()))?;
    let mut bytes = Vec::new();
    file.take(max_bytes)
        .read_to_end(&mut bytes)
        .map_err(|error| PreviewError::Read(error.to_string()))?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<String> = text.lines().map(ToOwned::to_owned).collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    let keep = limit.max_lines.min(SESSION_PREVIEW_LINES);
    let line_truncated = lines.len() > keep;
    let lines = if line_truncated {
        lines.split_off(lines.len() - keep)
    } else {
        lines
    };
    Ok(Preview {
        lines,
        read_bytes: bytes.len(),
        truncated: start > 0 || line_truncated,
    })
}

fn preview_text(text: &str, limit: PreviewLimit) -> Preview {
    let mut lines: Vec<String> = text.lines().map(ToOwned::to_owned).collect();
    let line_truncated = lines.len() > limit.max_lines;
    lines.truncate(limit.max_lines);
    Preview {
        lines,
        read_bytes: text.len().min(limit.max_bytes),
        truncated: line_truncated,
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use crossbeam_channel::{Receiver, Sender, unbounded};

    use super::*;

    struct GateSource {
        started: Sender<()>,
        release: Receiver<()>,
        lines: Vec<String>,
    }

    impl PreviewSource for GateSource {
        fn load(&self, _spec: &PreviewSpec, _limit: PreviewLimit) -> Result<Preview, PreviewError> {
            let _ = self.started.send(());
            let _ = self.release.recv();
            Ok(Preview {
                lines: self.lines.clone(),
                read_bytes: 0,
                truncated: false,
            })
        }
    }

    fn wait_for_ready(loader: &mut PreviewLoader) -> Preview {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            loader.poll();
            if let PreviewState::Ready(preview) = loader.state() {
                return preview.clone();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "preview did not finish: {:?}",
                loader.state()
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn a_stale_result_never_replaces_the_newest_state() {
        let source = Arc::new(FsPreviewSource);
        let mut loader = PreviewLoader::new(source, PreviewLimit::default());
        loader.generation = 2;
        let stale = Preview {
            lines: vec!["old".to_owned()],
            read_bytes: 3,
            truncated: false,
        };
        assert!(!loader.finish(1, Ok(stale)));
        assert_eq!(loader.state(), &PreviewState::Idle);

        let fresh = Preview {
            lines: vec!["new".to_owned()],
            read_bytes: 3,
            truncated: false,
        };
        assert!(loader.finish(2, Ok(fresh)));
        assert_eq!(
            loader.state(),
            &PreviewState::Ready(Preview {
                lines: vec!["new".to_owned()],
                read_bytes: 3,
                truncated: false,
            })
        );
    }

    struct CountingReader<R> {
        inner: R,
        read: usize,
    }

    impl<R: std::io::Read> std::io::Read for CountingReader<R> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let count = self.inner.read(buffer)?;
            self.read += count;
            Ok(count)
        }
    }

    #[test]
    fn a_file_preview_reads_at_most_the_byte_cap() {
        let mut reader = CountingReader {
            inner: std::io::repeat(b'x').take(1 << 30),
            read: 0,
        };
        let preview = read_file_preview(&mut reader, PreviewLimit::default()).unwrap();
        assert!(
            reader.read <= DEFAULT_MAX_BYTES + 1,
            "read {} bytes",
            reader.read
        );
        assert_eq!(preview.read_bytes, DEFAULT_MAX_BYTES);
        assert!(preview.truncated);
        assert!(preview.lines.len() <= DEFAULT_MAX_LINES);
    }

    #[test]
    fn a_file_preview_stops_at_the_line_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("many.txt");
        let mut body = String::new();
        for index in 0..20 {
            writeln!(body, "line {index}").unwrap();
        }
        std::fs::write(&path, body).unwrap();
        let limit = PreviewLimit {
            max_bytes: DEFAULT_MAX_BYTES,
            max_lines: 5,
        };
        let preview = FsPreviewSource
            .load(&PreviewSpec::File(path), limit)
            .unwrap();
        assert_eq!(preview.lines.len(), 5);
        assert_eq!(preview.lines[4], "line 4");
        assert!(preview.truncated);
    }

    #[test]
    fn a_session_preview_keeps_the_last_twenty_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let mut body = String::new();
        for index in 0..30 {
            writeln!(body, "entry {index}").unwrap();
        }
        std::fs::write(&path, body).unwrap();
        let preview = FsPreviewSource
            .load(&PreviewSpec::Session(path), PreviewLimit::default())
            .unwrap();
        assert_eq!(preview.lines.len(), SESSION_PREVIEW_LINES);
        assert_eq!(preview.lines[0], "entry 10");
        assert_eq!(preview.lines[19], "entry 29");
        assert!(preview.truncated);
    }

    #[test]
    fn a_text_preview_is_bounded_by_the_line_cap() {
        let preview = preview_text(
            "one\ntwo\nthree\n",
            PreviewLimit {
                max_bytes: DEFAULT_MAX_BYTES,
                max_lines: 2,
            },
        );
        assert_eq!(preview.lines, vec!["one", "two"]);
        assert!(preview.truncated);
    }

    #[test]
    fn a_request_returns_before_the_source_finishes() {
        let (started_tx, started_rx) = unbounded();
        let (release_tx, release_rx) = unbounded();
        let source = Arc::new(GateSource {
            started: started_tx,
            release: release_rx,
            lines: vec!["ready".to_owned()],
        });
        let mut loader = PreviewLoader::new(source, PreviewLimit::default());
        loader.request(PreviewSpec::Text("text".to_owned()));
        started_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("worker started");
        assert_eq!(loader.state(), &PreviewState::Loading);
        let _ = release_tx.send(());
        let preview = wait_for_ready(&mut loader);
        assert_eq!(preview.lines, vec!["ready"]);
    }

    #[test]
    fn cancelling_drops_the_pending_result() {
        let (started_tx, started_rx) = unbounded();
        let (release_tx, release_rx) = unbounded();
        let source = Arc::new(GateSource {
            started: started_tx,
            release: release_rx,
            lines: vec!["late".to_owned()],
        });
        let mut loader = PreviewLoader::new(source, PreviewLimit::default());
        loader.request(PreviewSpec::Text("text".to_owned()));
        started_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("worker started");
        loader.cancel();
        let _ = release_tx.send(());
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(!loader.poll());
        assert_eq!(loader.state(), &PreviewState::Idle);
    }
}
