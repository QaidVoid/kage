//! Scripted [`MockProvider`] for tests.
//!
//! Available under `#[cfg(test)]` automatically, or for downstream crates
//! by enabling the `testing` feature on `kage-provider`.

use std::sync::{Arc, Mutex};

use kage_core::{CancelFlag, Content, Message, Role, sync::lock};

use crate::{EventStream, Provider, ProviderError, ProviderEvent, ProviderMetadata, StreamRequest};

/// Provider implementation that returns a fixed sequence of events.
///
/// Two construction modes:
/// - [`MockProvider::replaying`]: every call to [`Provider::stream`] returns
///   a fresh iterator over the same event list. Use this for "the model
///   always says X" scenarios.
/// - [`MockProvider::sequence`]: each call consumes one entry from a queue
///   of scripts. Use this for multi-turn replay where each turn yields
///   different events.
///
/// Requests are recorded so tests can assert what the loop sent.
#[derive(Clone, Debug)]
pub struct MockProvider {
    metadata: ProviderMetadata,
    requests: Arc<Mutex<Vec<StreamRequest>>>,
    mode: Arc<Mutex<ReplayMode>>,
}

#[derive(Debug)]
enum ReplayMode {
    Constant(Vec<Result<ProviderEvent, ProviderError>>),
    Sequence(Vec<Vec<Result<ProviderEvent, ProviderError>>>),
    /// Requests matching `route` consume `routed` scripts; every other
    /// request consumes `scripts`. Two order-protected queues, so a
    /// side-channel call interleaves with the main one without
    /// stealing its script.
    Routed(
        RouteFn,
        Vec<Vec<Result<ProviderEvent, ProviderError>>>,
        Vec<Vec<Result<ProviderEvent, ProviderError>>>,
    ),
}

/// Route predicate of [`ReplayMode::Routed`]. Wrapped in a newtype so
/// the mode stays `Debug`.
#[derive(Clone)]
struct RouteFn(Arc<dyn Fn(&StreamRequest) -> bool + Send + Sync>);

impl std::fmt::Debug for RouteFn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RouteFn(..)")
    }
}

impl MockProvider {
    /// Construct a mock that returns the same script on every call.
    #[must_use]
    pub fn replaying(events: Vec<Result<ProviderEvent, ProviderError>>) -> Self {
        Self::with_mode(ReplayMode::Constant(events))
    }

    /// Construct a mock with a per-call queue of scripts.
    ///
    /// Once the queue is empty, further calls yield an empty iterator.
    #[must_use]
    pub fn sequence(scripts: Vec<Vec<Result<ProviderEvent, ProviderError>>>) -> Self {
        Self::with_mode(ReplayMode::Sequence(scripts))
    }

    /// Construct a mock whose requests split by `route`: matching
    /// requests consume `routed` scripts in order, the rest consume
    /// `scripts` in order. An exhausted queue yields an empty iterator,
    /// like [`MockProvider::sequence`].
    #[must_use]
    pub fn routed(
        route: impl Fn(&StreamRequest) -> bool + Send + Sync + 'static,
        routed: Vec<Vec<Result<ProviderEvent, ProviderError>>>,
        scripts: Vec<Vec<Result<ProviderEvent, ProviderError>>>,
    ) -> Self {
        Self::with_mode(ReplayMode::Routed(
            RouteFn(Arc::new(route)),
            routed,
            scripts,
        ))
    }

    fn with_mode(mode: ReplayMode) -> Self {
        Self {
            metadata: ProviderMetadata {
                id: "mock".into(),
                display_name: "Mock".into(),
                supports_caching: false,
                supports_thinking: true,
                supports_tool_use: true,
            },
            requests: Arc::new(Mutex::new(Vec::new())),
            mode: Arc::new(Mutex::new(mode)),
        }
    }

    /// Number of times [`Provider::stream`] has been invoked.
    #[must_use]
    pub fn call_count(&self) -> usize {
        lock(&self.requests).len()
    }

    /// Snapshot of all requests received, in order.
    #[must_use]
    pub fn requests(&self) -> Vec<StreamRequest> {
        lock(&self.requests).clone()
    }

    /// Most recent request, if any.
    #[must_use]
    pub fn last_request(&self) -> Option<StreamRequest> {
        lock(&self.requests).last().cloned()
    }

    /// Append one script to the sequence queue, for scripts that need
    /// runtime values such as session ids from an earlier turn.
    pub fn push_script(&self, script: Vec<Result<ProviderEvent, ProviderError>>) {
        if let ReplayMode::Sequence(scripts) = &mut *lock(&self.mode) {
            scripts.push(script);
        }
    }
}

impl Provider for MockProvider {
    fn metadata(&self) -> &ProviderMetadata {
        &self.metadata
    }

    fn stream(
        &self,
        req: StreamRequest,
        _cancel: &CancelFlag,
    ) -> Result<EventStream, ProviderError> {
        let events: Vec<Result<ProviderEvent, ProviderError>> = {
            let mut mode = lock(&self.mode);
            match &mut *mode {
                ReplayMode::Constant(events) => events.clone(),
                ReplayMode::Sequence(scripts) => {
                    if scripts.is_empty() {
                        Vec::new()
                    } else {
                        scripts.remove(0)
                    }
                }
                ReplayMode::Routed(route, routed, scripts) => {
                    let scripts = if route.0(&req) { routed } else { scripts };
                    if scripts.is_empty() {
                        Vec::new()
                    } else {
                        scripts.remove(0)
                    }
                }
            }
        };
        lock(&self.requests).push(req);
        Ok(Box::new(events.into_iter()))
    }
}

/// A user message holding `text`.
#[must_use]
pub fn user_msg(text: &str) -> Message {
    Message::new(
        Role::User,
        vec![Content::Text {
            text: text.to_owned(),
        }],
        None,
    )
}

/// Collect every event of `stream`, panicking on the first error.
pub fn collect_ok(
    stream: impl Iterator<Item = Result<ProviderEvent, ProviderError>>,
) -> Vec<ProviderEvent> {
    stream.map(|r| r.expect("stream item is Ok")).collect()
}

/// Read one HTTP request from `conn`: the head, then as many body
/// bytes as its `content-length` names. Mock servers call this before
/// answering, because Windows resets a connection that closes with
/// unread data and the client then loses the answer.
#[cfg(test)]
pub(crate) fn read_request(conn: &mut std::net::TcpStream) -> String {
    String::from_utf8(read_request_bytes(conn)).unwrap()
}

/// [`read_request`] as raw bytes, for a multipart body, which is not
/// UTF-8. The connection is made blocking first: on Windows one
/// accepted from a non-blocking listener is non-blocking too.
#[cfg(test)]
pub(crate) fn read_request_bytes(conn: &mut std::net::TcpStream) -> Vec<u8> {
    conn.set_nonblocking(false).unwrap();
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = std::io::Read::read(conn, &mut buf).unwrap();
        raw.extend_from_slice(&buf[..n]);
    }
    let head = String::from_utf8_lossy(&raw).to_lowercase();
    let length: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .map_or(0, |v| v.trim().parse().unwrap());
    let body_start = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    while raw.len() < body_start + length {
        let n = std::io::Read::read(conn, &mut buf).unwrap();
        raw.extend_from_slice(&buf[..n]);
    }
    raw
}

/// Run `stream` against a server that answers non-success headers and
/// then stalls mid-body, cancel the request, and require both prompt
/// cancellation and a server-side disconnect.
///
/// `stream` receives the server origin and the cancel flag, and is
/// expected to issue the request synchronously. Without a cancel watch
/// on the error-body read it would block until the idle deadline.
#[cfg(test)]
pub(crate) fn assert_cancelled_stalled_error_body<F>(stream: F)
where
    F: FnOnce(&str, &CancelFlag) -> Result<(), ProviderError> + Send + 'static,
{
    use std::io::{Read as _, Write as _};
    use std::time::{Duration, Instant};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let origin = format!("http://{}", listener.local_addr().expect("addr"));
    let server = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().expect("accept");
        read_request(&mut conn);
        conn.write_all(
            b"HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\n\
              content-length: 4096\r\n\r\n{\"error\":",
        )
        .expect("write partial body");
        conn.flush().expect("flush");
        let mut buf = [0u8; 16];
        match conn.read(&mut buf) {
            Ok(0) | Err(_) => true,
            Ok(_) => false,
        }
    });

    let cancel = CancelFlag::new();
    let trigger = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        trigger.cancel();
    });

    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let started = Instant::now();
        let result = stream(&origin, &cancel);
        let _ = tx.send((result, started.elapsed()));
    });
    let (result, elapsed) = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("a stalled error body must not hold a cancel");
    assert!(
        matches!(result, Err(ProviderError::Cancelled)),
        "expected Cancelled, got {result:?}"
    );
    assert!(elapsed < Duration::from_secs(5), "cancel took {elapsed:?}");
    let saw_disconnect = server.join().expect("server thread");
    assert!(saw_disconnect, "server must see the disconnect");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StopReason;
    use kage_core::TokenUsage;

    fn end_event() -> ProviderEvent {
        ProviderEvent::MessageEnd {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        }
    }

    #[test]
    fn replaying_returns_same_events_each_call() {
        let mock = MockProvider::replaying(vec![Ok(ProviderEvent::MessageStart), Ok(end_event())]);
        for _ in 0..3 {
            let stream = mock
                .stream(StreamRequest::new("m", vec![]), &CancelFlag::new())
                .unwrap();
            let events: Vec<_> = stream.collect();
            assert_eq!(events.len(), 2);
        }
        assert_eq!(mock.call_count(), 3);
    }

    #[test]
    fn sequence_consumes_scripts_in_order() {
        let mock = MockProvider::sequence(vec![
            vec![Ok(ProviderEvent::TextDelta { delta: "a".into() })],
            vec![Ok(ProviderEvent::TextDelta { delta: "b".into() })],
        ]);
        let first: Vec<_> = mock
            .stream(StreamRequest::new("m", vec![]), &CancelFlag::new())
            .unwrap()
            .collect();
        let second: Vec<_> = mock
            .stream(StreamRequest::new("m", vec![]), &CancelFlag::new())
            .unwrap()
            .collect();
        let third: Vec<_> = mock
            .stream(StreamRequest::new("m", vec![]), &CancelFlag::new())
            .unwrap()
            .collect();
        assert!(
            matches!(first[0].as_ref().unwrap(), ProviderEvent::TextDelta { delta } if delta == "a")
        );
        assert!(
            matches!(second[0].as_ref().unwrap(), ProviderEvent::TextDelta { delta } if delta == "b")
        );
        assert!(third.is_empty());
    }

    #[test]
    fn requests_are_recorded() {
        let mock = MockProvider::replaying(vec![]);
        let _ = mock.stream(StreamRequest::new("m1", vec![]), &CancelFlag::new());
        let _ = mock.stream(StreamRequest::new("m2", vec![]), &CancelFlag::new());
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].model, "m1");
        assert_eq!(reqs[1].model, "m2");
        assert_eq!(mock.last_request().unwrap().model, "m2");
    }

    #[test]
    fn errors_in_script_propagate() {
        let mock = MockProvider::replaying(vec![Err(ProviderError::Auth("nope".into()))]);
        let stream = mock
            .stream(StreamRequest::new("m", vec![]), &CancelFlag::new())
            .unwrap();
        let events: Vec<_> = stream.collect();
        assert!(matches!(events[0], Err(ProviderError::Auth(_))));
    }
}
