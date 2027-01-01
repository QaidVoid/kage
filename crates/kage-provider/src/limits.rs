//! Usage limits read from the headers of a provider's reply.
//!
//! Anthropic, `OpenAI` and the `ChatGPT` backend each name their headers
//! differently. Gateways pass these families on or copy them, so a reply
//! is searched for all of them whichever provider sent it.

use chrono::{DateTime, TimeDelta, Utc};
use kage_core::RateLimit;
use ureq::http::HeaderMap;

use crate::{EventStream, ProviderEvent};

/// The limits `headers` report at `now`, without those that are missing
/// a part or make no sense. The `ChatGPT` backend describes a window the
/// plan does not have as all zeros, which is no limit either.
pub(crate) fn rate_limits(headers: &HeaderMap, now: DateTime<Utc>) -> Vec<RateLimit> {
    let text = |name: &str| headers.get(name)?.to_str().ok().map(str::trim);
    let number = |name: &str| text(name)?.parse::<f64>().ok().filter(|n| n.is_finite());
    let counted = |limit: &str, remaining: &str| {
        let limit = number(limit).filter(|limit| *limit > 0.0)?;
        Some((100.0 - number(remaining)? / limit * 100.0).clamp(0.0, 100.0))
    };
    let mut limits = Vec::new();
    for kind in ["requests", "tokens", "input-tokens", "output-tokens"] {
        let header = |part: &str| format!("anthropic-ratelimit-{kind}-{part}");
        if let Some(used_percent) = counted(&header("limit"), &header("remaining")) {
            limits.push(RateLimit {
                name: kind.replace('-', "_"),
                used_percent,
                resets_at: text(&header("reset"))
                    .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                    .map(|at| at.to_utc()),
            });
        }
    }
    for kind in ["requests", "tokens", "project-tokens"] {
        let header = |part: &str| format!("x-ratelimit-{part}-{kind}");
        if let Some(used_percent) = counted(&header("limit"), &header("remaining")) {
            limits.push(RateLimit {
                name: kind.replace('-', "_"),
                used_percent,
                resets_at: text(&header("reset"))
                    .and_then(duration)
                    .and_then(|wait| now.checked_add_signed(wait)),
            });
        }
    }
    for window in ["primary", "secondary"] {
        let header = |part: &str| format!("x-codex-{window}-{part}");
        let length = text(&header("window-minutes"))
            .and_then(|minutes| minutes.parse().ok())
            .and_then(window_name);
        let resets_at = text(&header("reset-at"))
            .and_then(|at| at.parse().ok())
            .and_then(|at| DateTime::from_timestamp(at, 0));
        if let Some(used_percent) = number(&header("used-percent"))
            && (used_percent > 0.0 || length.is_some() || resets_at.is_some())
        {
            limits.push(RateLimit {
                name: length.unwrap_or_else(|| window.to_owned()),
                used_percent: used_percent.clamp(0.0, 100.0),
                resets_at,
            });
        }
    }
    limits
}

/// `events` with the limits `headers` report in front of them.
pub(crate) fn with_limits(events: EventStream, headers: &HeaderMap) -> EventStream {
    let limits = rate_limits(headers, Utc::now());
    if limits.is_empty() {
        return events;
    }
    Box::new(std::iter::once(Ok(ProviderEvent::RateLimits { limits })).chain(events))
}

/// A window of `minutes` as people call it, such as `5h` or `7d`.
fn window_name(minutes: u32) -> Option<String> {
    match minutes {
        0 => None,
        m if m % 1440 == 0 => Some(format!("{}d", m / 1440)),
        m if m % 60 == 0 => Some(format!("{}h", m / 60)),
        m => Some(format!("{m}m")),
    }
}

/// A wait such as `6m0s`, `23h47m36.648s` or `12ms`.
fn duration(text: &str) -> Option<TimeDelta> {
    let mut rest = text;
    let mut millis = 0.0;
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let (number, tail) = rest.split_at(digits);
        let unit = tail
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(tail.len());
        let (unit, tail) = tail.split_at(unit);
        let scale = match unit {
            "ms" => 1.0,
            "s" => 1_000.0,
            "m" => 60_000.0,
            "h" => 3_600_000.0,
            "d" => 86_400_000.0,
            _ => return None,
        };
        millis += number.parse::<f64>().ok()? * scale;
        rest = tail;
    }
    let wait = std::time::Duration::try_from_secs_f64(millis / 1_000.0).ok()?;
    TimeDelta::from_std(wait).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(headers: &[(&'static str, &'static str)]) -> Vec<(String, f64, Option<i64>)> {
        let headers = headers
            .iter()
            .map(|(name, value)| (name.parse().unwrap(), value.parse().unwrap()))
            .collect();
        rate_limits(&headers, DateTime::from_timestamp(1_000, 0).unwrap())
            .into_iter()
            .map(|limit| {
                let at = limit.resets_at.map(|at| at.timestamp_millis());
                (limit.name, limit.used_percent, at)
            })
            .collect()
    }

    #[test]
    fn each_provider_s_headers_become_the_share_used_and_the_reset_time() {
        assert_eq!(
            read(&[
                ("anthropic-ratelimit-input-tokens-limit", "40000"),
                ("anthropic-ratelimit-input-tokens-remaining", "30000"),
                (
                    "anthropic-ratelimit-input-tokens-reset",
                    "1970-01-01T00:20:00Z"
                ),
            ]),
            [("input_tokens".to_owned(), 25.0, Some(1_200_000))]
        );
        assert_eq!(
            read(&[
                ("x-ratelimit-limit-requests", "60"),
                ("x-ratelimit-remaining-requests", "15"),
                ("x-ratelimit-reset-requests", "12ms"),
                ("x-ratelimit-limit-tokens", "1000"),
                ("x-ratelimit-remaining-tokens", "1000"),
                ("x-ratelimit-reset-tokens", "1h6m0.5s"),
            ]),
            [
                ("requests".to_owned(), 75.0, Some(1_000_012)),
                ("tokens".to_owned(), 0.0, Some(4_960_500)),
            ]
        );
        assert_eq!(
            read(&[
                ("x-codex-primary-used-percent", "12.5"),
                ("x-codex-primary-window-minutes", "300"),
                ("x-codex-primary-reset-at", "1200"),
                ("x-codex-secondary-used-percent", "80"),
                ("x-codex-secondary-window-minutes", "10080"),
            ]),
            [
                ("5h".to_owned(), 12.5, Some(1_200_000)),
                ("7d".to_owned(), 80.0, None),
            ]
        );
    }

    #[test]
    fn headers_that_make_no_sense_are_left_out() {
        assert!(
            read(&[
                ("x-ratelimit-limit-tokens", "-1"),
                ("x-ratelimit-remaining-tokens", "-1"),
                ("x-ratelimit-limit-requests", "60"),
                ("x-codex-primary-used-percent", "NaN"),
                ("x-codex-secondary-used-percent", "0"),
                ("x-codex-secondary-window-minutes", "0"),
            ])
            .is_empty()
        );
        assert_eq!(
            read(&[
                ("x-ratelimit-limit-tokens", "10"),
                ("x-ratelimit-remaining-tokens", "5"),
                ("x-ratelimit-reset-tokens", "99999999999999999999h"),
            ]),
            [("tokens".to_owned(), 50.0, None)]
        );
    }
}
