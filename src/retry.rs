//! Retry support for LLM provider requests.
//!
//! Providers report non-success HTTP responses as [`ApiStatusError`] so that
//! [`with_retry`] can tell transient failures (rate limits, overloaded or
//! briefly unavailable servers, dropped connections) from permanent ones and
//! retry the former with exponential backoff.

use anyhow::{anyhow, Result};
use log::warn;
use reqwest::header::HeaderMap;
use reqwest::StatusCode;
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// A non-success HTTP response from a provider API.
#[derive(Debug, Clone)]
pub struct ApiStatusError {
    /// Message prefix, e.g. "OpenAI API error". Kept so error text is unchanged.
    pub prefix: String,
    pub status: StatusCode,
    pub retry_after: Option<Duration>,
    pub body: String,
}

impl fmt::Display for ApiStatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {} - {}", self.prefix, self.status, self.body)
    }
}

impl std::error::Error for ApiStatusError {}

/// Build an error for a non-success response, capturing any `Retry-After` hint.
pub fn api_error(
    prefix: impl Into<String>,
    status: StatusCode,
    headers: &HeaderMap,
    body: impl Into<String>,
) -> anyhow::Error {
    anyhow::Error::new(ApiStatusError {
        prefix: prefix.into(),
        status,
        retry_after: parse_retry_after(headers),
        body: body.into(),
    })
}

/// Parse `retry-after-ms` or `retry-after` (delta-seconds form) headers.
pub fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    if let Some(ms) = headers
        .get("retry-after-ms")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
    {
        return Some(Duration::from_millis(ms as u64));
    }
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(Duration::from_secs_f64)
}

fn is_retryable_status(status: StatusCode) -> bool {
    matches!(
        status.as_u16(),
        408 | 409 | 425 | 429 | 500 | 502 | 503 | 504 | 529
    )
}

/// Whether an error is transient. Returns the server's suggested delay, if any.
pub fn classify(err: &anyhow::Error) -> Option<Option<Duration>> {
    for cause in err.chain() {
        if let Some(api) = cause.downcast_ref::<ApiStatusError>() {
            return is_retryable_status(api.status).then_some(api.retry_after);
        }
        if let Some(req) = cause.downcast_ref::<reqwest::Error>() {
            if let Some(status) = req.status() {
                return is_retryable_status(status).then_some(None);
            }
            if req.is_connect() || req.is_timeout() {
                return Some(None);
            }
        }
    }
    None
}

/// Whether an error is a client-side error other than "not found", which
/// would fail the same way on every endpoint.
pub fn is_definitive_api_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ApiStatusError>()
        .map(|api| !matches!(api.status.as_u16(), 404 | 405))
        .unwrap_or(false)
}

#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// Retries after the first attempt.
    pub max_retries: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 4,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(60),
        }
    }
}

impl RetryPolicy {
    /// Delay before retry number `retry` (0-based): the server's hint if given,
    /// otherwise exponential backoff with up to 25% jitter. Capped at `max_delay`.
    pub fn delay_for(&self, retry: u32, hint: Option<Duration>) -> Duration {
        let delay = hint.unwrap_or_else(|| {
            let exp = self
                .base_delay
                .saturating_mul(2u32.saturating_pow(retry.min(16)));
            let jitter = exp.mul_f64(rand::random::<f64>() * 0.25);
            exp.saturating_add(jitter)
        });
        delay.min(self.max_delay)
    }
}

/// Sleep for `duration`, waking early (with a "CANCELLED" error) if the flag is set.
async fn cancellable_sleep(duration: Duration, cancellation_flag: &AtomicBool) -> Result<()> {
    let step = Duration::from_millis(100);
    let mut remaining = duration;
    while !remaining.is_zero() {
        if cancellation_flag.load(Ordering::SeqCst) {
            return Err(anyhow!("CANCELLED"));
        }
        let chunk = remaining.min(step);
        tokio::time::sleep(chunk).await;
        remaining = remaining.saturating_sub(chunk);
    }
    if cancellation_flag.load(Ordering::SeqCst) {
        return Err(anyhow!("CANCELLED"));
    }
    Ok(())
}

/// Run `attempt` until it succeeds, fails with a non-transient error, or the
/// retry budget is spent. `can_retry` is consulted before each retry, so a
/// caller can refuse once partial output has already been shown.
pub async fn with_retry<T, F, Fut>(
    policy: RetryPolicy,
    cancellation_flag: Arc<AtomicBool>,
    can_retry: impl Fn() -> bool,
    mut attempt: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut retry = 0;
    loop {
        match attempt().await {
            Ok(value) => return Ok(value),
            Err(err) => {
                if retry >= policy.max_retries
                    || cancellation_flag.load(Ordering::SeqCst)
                    || !can_retry()
                {
                    return Err(err);
                }
                let Some(hint) = classify(&err) else {
                    return Err(err);
                };
                let delay = policy.delay_for(retry, hint);
                warn!(
                    "LLM request failed ({}); retrying in {:.1}s (attempt {}/{})",
                    err,
                    delay.as_secs_f64(),
                    retry + 1,
                    policy.max_retries
                );
                cancellable_sleep(delay, &cancellation_flag).await?;
                retry += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;
    use std::sync::atomic::AtomicU32;

    fn status_err(code: u16) -> anyhow::Error {
        anyhow::Error::new(ApiStatusError {
            prefix: "API error".to_string(),
            status: StatusCode::from_u16(code).unwrap(),
            retry_after: None,
            body: "body".to_string(),
        })
    }

    fn fast_policy() -> RetryPolicy {
        RetryPolicy {
            max_retries: 3,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(5),
        }
    }

    #[test]
    fn display_matches_previous_error_format() {
        assert_eq!(
            status_err(429).to_string(),
            "API error: 429 Too Many Requests - body"
        );
    }

    #[test]
    fn classifies_transient_statuses() {
        for code in [429, 500, 502, 503, 504, 529] {
            assert!(classify(&status_err(code)).is_some(), "{code}");
        }
        for code in [400, 401, 403, 404, 422] {
            assert!(classify(&status_err(code)).is_none(), "{code}");
        }
        assert!(classify(&anyhow!("some other failure")).is_none());
    }

    #[test]
    fn parses_retry_after_headers() {
        let mut headers = HeaderMap::new();
        assert_eq!(parse_retry_after(&headers), None);
        headers.insert("retry-after", HeaderValue::from_static("3"));
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(3)));
        headers.insert("retry-after-ms", HeaderValue::from_static("250"));
        assert_eq!(
            parse_retry_after(&headers),
            Some(Duration::from_millis(250))
        );
    }

    #[test]
    fn delay_uses_hint_and_caps() {
        let policy = RetryPolicy {
            max_retries: 4,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(10),
        };
        assert_eq!(
            policy.delay_for(0, Some(Duration::from_secs(2))),
            Duration::from_secs(2)
        );
        assert_eq!(
            policy.delay_for(0, Some(Duration::from_secs(600))),
            Duration::from_secs(10)
        );
        let d = policy.delay_for(2, None);
        assert!(d >= Duration::from_secs(4) && d <= Duration::from_secs(5));
    }

    #[tokio::test]
    async fn retries_transient_errors_until_success() {
        let calls = AtomicU32::new(0);
        let result = with_retry(
            fast_policy(),
            Arc::new(AtomicBool::new(false)),
            || true,
            || {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n < 2 {
                        Err(status_err(529))
                    } else {
                        Ok("done")
                    }
                }
            },
        )
        .await;
        assert_eq!(result.unwrap(), "done");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn does_not_retry_permanent_errors() {
        let calls = AtomicU32::new(0);
        let result: Result<()> = with_retry(
            fast_policy(),
            Arc::new(AtomicBool::new(false)),
            || true,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(status_err(400)) }
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn gives_up_after_max_retries() {
        let calls = AtomicU32::new(0);
        let result: Result<()> = with_retry(
            fast_policy(),
            Arc::new(AtomicBool::new(false)),
            || true,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(status_err(503)) }
            },
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("503"));
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn respects_can_retry_and_cancellation() {
        let calls = AtomicU32::new(0);
        let _: Result<()> = with_retry(
            fast_policy(),
            Arc::new(AtomicBool::new(false)),
            || false,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(status_err(503)) }
            },
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let calls = AtomicU32::new(0);
        let _: Result<()> = with_retry(
            fast_policy(),
            Arc::new(AtomicBool::new(true)),
            || true,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(status_err(503)) }
            },
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
