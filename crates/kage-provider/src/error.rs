//! Error type returned by [`Provider`](crate::Provider) implementations.

use std::time::Duration;

/// The text as `Some`, or `None` when it is empty apart from
/// whitespace, so an absent upstream body renders the fallback phrase
/// instead of an empty tail.
pub(crate) fn nonempty(text: &str) -> Option<String> {
    (!text.trim().is_empty()).then(|| text.to_owned())
}

/// The most characters of an error body that a server gives no message in.
const BODY_MAX_CHARS: usize = 300;

/// What a server says in the `body` of a refusal: its own message where the
/// body is JSON, the title of a web page, as a proxy in between answers
/// with, or else the start of the body. A gateway such as `OpenRouter`
/// passes on the answer of the server behind it, which then follows the
/// gateway's message.
#[must_use]
pub fn server_says(body: &str) -> String {
    let json = serde_json::from_str::<serde_json::Value>(body).ok();
    if let Some(message) = json.as_ref().and_then(message_in).and_then(nonempty) {
        let message = message.trim();
        return match json.as_ref().and_then(passed_on).as_deref() {
            None | Some("") => message.to_owned(),
            Some(behind) => format!("{message}: {behind}"),
        };
    }
    if let Some(title) = page_title(body).and_then(nonempty) {
        return title.trim().to_owned();
    }
    let body = body.trim();
    match body.char_indices().nth(BODY_MAX_CHARS) {
        Some((end, _)) => format!("{}...", &body[..end]),
        None => body.to_owned(),
    }
}

/// The server's own message in an error body: the `OpenAI` shape
/// `error.message`, which Gemini puts in a list, a top-level `message`,
/// `detail` or `error`, or `errors.message`, which some image servers send.
pub(crate) fn message_in(json: &serde_json::Value) -> Option<&str> {
    [
        "/error/message",
        "/0/error/message",
        "/message",
        "/errors/message",
        "/detail",
        "/error",
    ]
    .iter()
    .find_map(|path| json.pointer(path)?.as_str())
}

/// What the server behind a gateway says, in `error.metadata.raw`.
fn passed_on(json: &serde_json::Value) -> Option<String> {
    let raw = json.pointer("/error/metadata/raw")?;
    Some(match raw.as_str() {
        Some(text) => server_says(text),
        None => server_says(&raw.to_string()),
    })
}

fn page_title(body: &str) -> Option<&str> {
    let lower = body
        .trim_start()
        .starts_with('<')
        .then(|| body.to_ascii_lowercase())?;
    let start = lower.find("<title>")? + "<title>".len();
    let end = start + lower[start..].find("</title>")?;
    body.get(start..end)
}

fn http_text(status: u16, body: &str) -> String {
    match server_says(body).as_str() {
        "" => format!("HTTP {status}"),
        says => format!("HTTP {status}: {says}"),
    }
}

/// What a rate limit says, for a `body` that may be absent or empty.
#[must_use]
pub fn limit_text(body: Option<&str>) -> String {
    body.map(server_says)
        .filter(|says| !says.is_empty())
        .unwrap_or_else(|| "too many requests".to_owned())
}

/// Failure modes shared by all providers.
#[derive(Clone, Debug, thiserror::Error)]
pub enum ProviderError {
    /// Authentication failed: the provider rejected the credentials
    /// (HTTP 401, or a bad or missing API key). Carries a short
    /// detail rather than the raw response body.
    #[error("authentication failed: {0}")]
    Auth(String),

    /// Provider rate limited the request. Carries the provider's
    /// response text when one came back, so quota details and stream
    /// error messages reach the user instead of a canned phrase.
    #[error("rate limited: {}", limit_text(body.as_deref()))]
    RateLimited {
        /// Hint from the provider about when to retry.
        retry_after: Option<Duration>,
        /// The provider's response text, when the upstream sent one.
        body: Option<String>,
    },

    /// HTTP error returned by the provider. It shows what the server says
    /// in the body (see [`server_says`]).
    #[error("{}", http_text(*status, body))]
    Http {
        /// HTTP status code.
        status: u16,
        /// Response body (truncated).
        body: String,
    },

    /// Network or transport-level error.
    #[error("{0}")]
    Transport(String),

    /// Could not decode the provider's response.
    #[error("malformed response: {0}")]
    Decode(String),

    /// Request was cancelled by the caller before completion.
    #[error("cancelled")]
    Cancelled,

    /// The requested model id is not supported by this provider.
    #[error("model not supported: {0}")]
    UnknownModel(String),

    /// kage's own machinery failed, such as a provider worker thread
    /// panicking. Neither the provider's fault nor a cancel, and never
    /// retried as a pipe problem.
    #[error("internal error: {0}")]
    Internal(String),
}

impl ProviderError {
    /// Whether re-issuing the identical request might succeed.
    ///
    /// True for failures that are about the pipe, not the request:
    /// any transport error (timeouts, resets, a stream that dropped
    /// mid-body), rate limiting, and server-side 5xx / 408 / 429. A
    /// stalled stream surfaces here as [`Self::Transport`], so this is
    /// the gate the loop's auto-retry consults. Auth, decode,
    /// unknown-model, an internal failure, an explicit cancel, and
    /// other 4xx are the request's fault and never retried - resending
    /// only repeats the failure. Context-window refusals are not transient,
    /// even when the provider sends them with a 5xx status.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        if self.is_context_overflow() {
            return false;
        }
        match self {
            Self::Transport(_) | Self::RateLimited { .. } => true,
            Self::Http { status, .. } => {
                *status == 408 || *status == 429 || (500..=599).contains(status)
            }
            Self::Auth(_)
            | Self::Decode(_)
            | Self::Cancelled
            | Self::UnknownModel(_)
            | Self::Internal(_) => false,
        }
    }

    /// A provider-supplied backoff hint, when one exists. Only
    /// [`Self::RateLimited`] carries one; everything else lets the
    /// caller pick its own backoff.
    #[must_use]
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::RateLimited { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    /// Whether the provider rejected the request because it exceeds the
    /// model's context window. Best-effort: providers phrase the refusal
    /// differently and none of them tag it with a stable code, so this
    /// matches the phrases they actually send, on the statuses a size
    /// rejection arrives with, including gateways that return 5xx. A false
    /// positive costs one bounded compaction retry before the error surfaces;
    /// a false negative costs the retry the loop would have attempted anyway.
    #[must_use]
    pub fn is_context_overflow(&self) -> bool {
        let (Self::Http {
            status: 400 | 413 | 422 | 500..=599,
            body: text,
        }
        | Self::Decode(text)) = self
        else {
            return false;
        };
        is_context_overflow_text(text)
    }

    /// Classify an in-band provider error event (kind + message) so a
    /// mid-stream failure gets the same retryability treatment as the
    /// equivalent HTTP status: rate limits, 5xx-class kinds, and a stream
    /// the upstream cut off are transient, everything else stays a
    /// permanent decode failure.
    pub(crate) fn from_stream_error(kind: &str, message: &str) -> Self {
        let kind = kind.trim().to_ascii_lowercase();
        if kind.contains("rate_limit") || kind.contains("resource_exhausted") || kind == "429" {
            return Self::RateLimited {
                retry_after: None,
                body: nonempty(message),
            };
        }
        if kind.contains("overloaded")
            || kind.contains("server_error")
            || kind.contains("unavailable")
            || kind.contains("internal")
            || kind.contains("deadline_exceeded")
            || kind.contains("interrupted")
            || kind == "api_error"
            || kind
                .parse::<u16>()
                .is_ok_and(|status| (500..=599).contains(&status))
        {
            return Self::Transport(format!("provider stream error ({kind}): {message}"));
        }
        Self::Decode(format!("provider stream error ({kind}): {message}"))
    }
}

/// Phrases providers use to refuse a request that exceeds the model's
/// context window, matched case-insensitively. Anthropic: "prompt is
/// too long", and "input length and `max_tokens` exceed context limit"
/// when the output ceiling is what tips the request over. `OpenAI`:
/// "maximum context length". Gemini: "input token count exceeds".
/// Anthropic-compatible gateways: "against a 262,144-token window".
const OVERFLOW_MARKERS: [&str; 7] = [
    "prompt is too long",
    "prompt too long",
    "context length",
    "context window",
    "context limit",
    "token window",
    "input token count",
];

/// Whether an error text reads as a context-window size rejection.
fn is_context_overflow_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    OVERFLOW_MARKERS.iter().any(|marker| lower.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_message_includes_detail() {
        let err = ProviderError::Auth("missing api key".into());
        assert!(err.to_string().contains("missing api key"));
    }

    #[test]
    fn http_message_includes_status_and_body() {
        let err = ProviderError::Http {
            status: 503,
            body: "service unavailable".into(),
        };
        let s = err.to_string();
        assert!(s.contains("503"));
        assert!(s.contains("service unavailable"));
    }

    #[test]
    fn an_error_shows_what_the_server_says_instead_of_its_body() {
        let shown = |body: &str| {
            ProviderError::Http {
                status: 502,
                body: body.to_owned(),
            }
            .to_string()
        };
        assert_eq!(
            shown(r#"{"error": {"message": "the model is loading", "code": "busy"}}"#),
            "HTTP 502: the model is loading"
        );
        assert_eq!(
            shown(r#"{"error": "no such model"}"#),
            "HTTP 502: no such model"
        );
        let gateway = r#"{"error": {"message": "Provider returned error",
            "metadata": {"raw": "{\"error\": {\"message\": \"prompt is too long\"}}"}}}"#;
        assert_eq!(
            shown(gateway),
            "HTTP 502: Provider returned error: prompt is too long"
        );
        assert_eq!(
            shown("<!DOCTYPE html>\n<html><head><TITLE>Bad Gateway</TITLE></head></html>"),
            "HTTP 502: Bad Gateway"
        );
        assert_eq!(shown("  \n"), "HTTP 502");
        let long = shown(&"x".repeat(9_000));
        assert!(long.ends_with("x..."), "{long}");
        assert!(long.len() < 400);
        let limited = ProviderError::RateLimited {
            retry_after: None,
            body: Some(r#"[{"error": {"message": "the quota is used up"}}]"#.to_owned()),
        };
        assert_eq!(limited.to_string(), "rate limited: the quota is used up");
        let silent = ProviderError::RateLimited {
            retry_after: None,
            body: None,
        };
        assert_eq!(silent.to_string(), "rate limited: too many requests");
    }

    #[test]
    fn cancelled_displays_cleanly() {
        assert_eq!(ProviderError::Cancelled.to_string(), "cancelled");
    }

    #[test]
    fn transient_classification_targets_the_pipe_not_the_request() {
        assert!(ProviderError::Transport("timeout: receive response".into()).is_transient());
        assert!(
            ProviderError::RateLimited {
                retry_after: None,
                body: None
            }
            .is_transient()
        );
        for status in [408, 429, 500, 502, 503, 504] {
            assert!(
                ProviderError::Http {
                    status,
                    body: String::new()
                }
                .is_transient(),
                "{status} should be transient"
            );
        }
        for status in [400, 401, 403, 404, 422] {
            assert!(
                !ProviderError::Http {
                    status,
                    body: String::new()
                }
                .is_transient(),
                "{status} must not be transient"
            );
        }
        assert!(!ProviderError::Auth("no key".into()).is_transient());
        assert!(!ProviderError::Decode("bad json".into()).is_transient());
        assert!(!ProviderError::Cancelled.is_transient());
        assert!(!ProviderError::UnknownModel("m".into()).is_transient());
        assert!(!ProviderError::Internal("worker panicked".into()).is_transient());
    }

    #[test]
    fn retry_after_only_from_rate_limit() {
        assert_eq!(
            ProviderError::RateLimited {
                retry_after: Some(Duration::from_secs(7)),
                body: None,
            }
            .retry_after(),
            Some(Duration::from_secs(7))
        );
        assert_eq!(ProviderError::Transport("x".into()).retry_after(), None);
    }

    #[test]
    fn context_overflow_classification_matches_provider_phrases() {
        for body in [
            "prompt is too long: 210000 tokens > 200000 maximum",
            "This model's maximum context length is 8192 tokens",
            "input token count (250000) exceeds the maximum (1000000)",
            "conversation exceeds the model context window",
            "input length and `max_tokens` exceed context limit: 158005 + 128000 > 200000",
            "This session is too large to send: about 158,005 input tokens plus a \
             128,000-token output ceiling against a 262,144-token window.",
        ] {
            assert!(
                ProviderError::Http {
                    status: 400,
                    body: body.into()
                }
                .is_context_overflow(),
                "{body} should classify as overflow"
            );
            assert!(
                ProviderError::Decode(format!(
                    "provider stream error (invalid_request_error): {body}"
                ))
                .is_context_overflow(),
                "{body} should classify as overflow"
            );
        }
        for (status, body) in [
            (500, "internal server error"),
            (400, "invalid role in messages"),
            (401, "context length"),
        ] {
            assert!(
                !ProviderError::Http {
                    status,
                    body: body.into()
                }
                .is_context_overflow(),
                "{status}: {body} must not classify as overflow"
            );
        }
        assert!(!ProviderError::Transport("context length".into()).is_context_overflow());
        assert!(!is_context_overflow_text("all quiet"));
    }

    #[test]
    fn context_overflow_on_server_errors_is_not_transient() {
        for status in 500..=599 {
            let overflow = ProviderError::Http {
                status,
                body: "prompt is too long: 1113807 tokens > 1000000 maximum".into(),
            };
            assert!(overflow.is_context_overflow(), "{status}: {overflow}");
            assert!(!overflow.is_transient(), "{status}: {overflow}");

            let unavailable = ProviderError::Http {
                status,
                body: "service unavailable".into(),
            };
            assert!(
                !unavailable.is_context_overflow(),
                "{status}: {unavailable}"
            );
            assert!(unavailable.is_transient(), "{status}: {unavailable}");
        }
    }

    #[test]
    fn stream_error_classifier_carries_the_rate_limit_message() {
        let err = ProviderError::from_stream_error("rate_limit_error", "slow down");
        assert!(
            matches!(
                &err,
                ProviderError::RateLimited {
                    retry_after: None,
                    body: Some(body)
                } if body == "slow down"
            ),
            "lost the message: {err:?}"
        );
        assert_eq!(err.to_string(), "rate limited: slow down");
    }

    #[test]
    fn stream_error_classifier_maps_rate_limit_kinds() {
        for kind in [
            "rate_limit_error",
            "rate_limit_exceeded",
            "RESOURCE_EXHAUSTED",
            "429",
        ] {
            assert!(
                matches!(
                    ProviderError::from_stream_error(kind, "slow down"),
                    ProviderError::RateLimited {
                        retry_after: None,
                        ..
                    }
                ),
                "{kind} should classify as RateLimited"
            );
        }
    }

    #[test]
    fn stream_error_classifier_maps_transient_kinds_to_transport() {
        for kind in [
            "overloaded_error",
            "server_error",
            "api_error",
            "UNAVAILABLE",
            "INTERNAL",
            "DEADLINE_EXCEEDED",
            "stream_interrupted",
            "500",
            "503",
        ] {
            let err = ProviderError::from_stream_error(kind, "upstream trouble");
            assert!(err.is_transient(), "{kind} should be transient");
            assert!(
                err.to_string().contains("upstream trouble"),
                "{kind} should keep the provider message"
            );
        }
    }

    #[test]
    fn stream_error_classifier_keeps_other_kinds_permanent() {
        for kind in [
            "invalid_request_error",
            "authentication_error",
            "permission_error",
            "not_found",
        ] {
            let err = ProviderError::from_stream_error(kind, "the request is bad");
            assert!(!err.is_transient(), "{kind} must not be transient");
            assert!(
                matches!(err, ProviderError::Decode(_)),
                "{kind} stays Decode"
            );
        }
    }
}
