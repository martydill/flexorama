//! Shared HTTP transport for the LLM provider clients.
//!
//! Every provider talks to its API the same way: a JSON POST, a status check
//! that turns failures into [`crate::retry::ApiStatusError`] (so
//! [`crate::retry::with_retry`] can tell transient errors from permanent
//! ones), and for streaming either Server-Sent Events or newline-delimited
//! JSON. This module holds that plumbing once, so the provider modules only
//! deal with their own request and response shapes.
//!
//! - [`client`]: one process-wide `reqwest::Client` with connect and read
//!   timeouts, so connections are pooled across providers.
//! - [`send`], [`send_for_text`], [`send_for_json`]: send a request, honour
//!   the cancellation flag, and map non-success responses to API errors.
//! - [`for_each_sse_event`] / [`SseDecoder`]: parse an SSE body.
//! - [`for_each_line`] / [`LineDecoder`]: parse an NDJSON body.
//!
//! The decoders work on bytes and only decode complete lines, so a multi-byte
//! UTF-8 character split across two network chunks is never lost.

use anyhow::{anyhow, Result};
use futures_util::StreamExt;
use log::{debug, error};
use reqwest::{Client, RequestBuilder, Response};
use serde::de::DeserializeOwned;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

/// How long to wait for a TCP/TLS connection to be established.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a response may go without sending any bytes. This is an idle
/// timeout, not a total one, so long streams are fine; it is generous because
/// a local model can take minutes before it sends a non-streaming reply.
pub const READ_TIMEOUT: Duration = Duration::from_secs(600);

/// The shared HTTP client used by all providers.
pub fn client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .build()
            .unwrap_or_else(|e| {
                error!(
                    "Failed to build HTTP client with timeouts ({}); using defaults",
                    e
                );
                Client::new()
            })
    })
}

/// Error returned when the user cancels a request.
pub fn cancelled_error() -> anyhow::Error {
    anyhow!("CANCELLED")
}

/// Fail with [`cancelled_error`] if the cancellation flag is set.
pub fn check_cancelled(cancellation_flag: &AtomicBool) -> Result<()> {
    if cancellation_flag.load(Ordering::SeqCst) {
        Err(cancelled_error())
    } else {
        Ok(())
    }
}

/// A URL safe to log: scheme, host and path, without the query string
/// (which may carry an API key).
fn loggable_url(url: &reqwest::Url) -> String {
    format!("{}{}", url.origin().ascii_serialization(), url.path())
}

/// Send `request` and return the response if its status is a success.
///
/// A non-success status is returned as an [`crate::retry::ApiStatusError`]
/// whose message starts with `error_prefix` (e.g. "OpenAI API error").
pub async fn send(
    request: RequestBuilder,
    error_prefix: &str,
    cancellation_flag: &AtomicBool,
) -> Result<Response> {
    check_cancelled(cancellation_flag)?;
    let response = request.send().await?;
    let status = response.status();
    if status.is_success() {
        debug!("{} -> {}", loggable_url(response.url()), status);
        return Ok(response);
    }

    let url = loggable_url(response.url());
    let headers = response.headers().clone();
    let body = response.text().await?;
    error!(
        "{}: request to {} failed with {}",
        error_prefix, url, status
    );
    error!("Response: {}", body);
    Err(crate::retry::api_error(
        error_prefix,
        status,
        &headers,
        body,
    ))
}

/// [`send`], then read the whole body as text.
pub async fn send_for_text(
    request: RequestBuilder,
    error_prefix: &str,
    cancellation_flag: &AtomicBool,
) -> Result<String> {
    let response = send(request, error_prefix, cancellation_flag).await?;
    let text = response.text().await?;
    debug!("Response body: {}", text);
    Ok(text)
}

/// [`send_for_text`], then parse the body as JSON.
pub async fn send_for_json<T: DeserializeOwned>(
    request: RequestBuilder,
    error_prefix: &str,
    cancellation_flag: &AtomicBool,
) -> Result<T> {
    let text = send_for_text(request, error_prefix, cancellation_flag).await?;
    serde_json::from_str(&text).map_err(|e| {
        error!("Failed to parse response: {}", e);
        error!("Response text: {}", text);
        e.into()
    })
}

/// Feed every chunk of `response` to `on_chunk`, checking for cancellation
/// before each one. Stops early when `on_chunk` returns `Break`.
async fn for_each_chunk(
    response: Response,
    cancellation_flag: &AtomicBool,
    mut on_chunk: impl FnMut(&[u8]) -> ControlFlow<()>,
) -> Result<ControlFlow<()>> {
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        check_cancelled(cancellation_flag)?;
        let chunk = chunk.map_err(|e| anyhow!("Stream error: {}", e))?;
        if on_chunk(&chunk).is_break() {
            return Ok(ControlFlow::Break(()));
        }
    }
    Ok(ControlFlow::Continue(()))
}

/// One Server-Sent Event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// The `event:` field, if the server sent one.
    pub event: Option<String>,
    /// The `data:` lines, joined with `\n`.
    pub data: String,
}

impl SseEvent {
    /// Whether this is the OpenAI-style `[DONE]` end-of-stream marker.
    pub fn is_done(&self) -> bool {
        self.data.trim() == "[DONE]"
    }
}

/// Incremental Server-Sent Events parser.
///
/// Accepts LF and CRLF line endings. Lines that are not SSE fields (for
/// example a plain JSON body returned by a server that ignored
/// `stream: true`) are kept and available from [`SseDecoder::unparsed`].
#[derive(Debug, Default)]
pub struct SseDecoder {
    lines: LineSplitter,
    event: Option<String>,
    data: Vec<String>,
    unparsed: String,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add bytes and return the events they complete.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        let mut events = Vec::new();
        for line in self.lines.feed(chunk) {
            self.handle_line(&line, &mut events);
        }
        events
    }

    /// End of input: return any event still pending (a final event without
    /// the trailing blank line is accepted).
    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        if let Some(line) = self.lines.finish() {
            self.handle_line(&line, &mut events);
        }
        self.dispatch(&mut events);
        events
    }

    /// Text that was not part of any SSE field.
    pub fn unparsed(&self) -> &str {
        &self.unparsed
    }

    fn handle_line(&mut self, line: &str, events: &mut Vec<SseEvent>) {
        if line.is_empty() {
            self.dispatch(events);
            return;
        }
        if line.starts_with(':') {
            return; // comment / keep-alive
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "data" => self.data.push(value.to_string()),
            "event" => self.event = Some(value.to_string()),
            "id" | "retry" => {}
            _ => {
                self.unparsed.push_str(line);
                self.unparsed.push('\n');
            }
        }
    }

    fn dispatch(&mut self, events: &mut Vec<SseEvent>) {
        let event = self.event.take();
        if self.data.is_empty() {
            return;
        }
        let data = std::mem::take(&mut self.data).join("\n");
        debug!("SSE event: {}", data);
        events.push(SseEvent { event, data });
    }
}

/// Read an SSE response, calling `on_event` for each event until the stream
/// ends or `on_event` returns `Break`. Returns the text that was not SSE.
pub async fn for_each_sse_event(
    response: Response,
    cancellation_flag: &AtomicBool,
    mut on_event: impl FnMut(SseEvent) -> ControlFlow<()>,
) -> Result<String> {
    let mut decoder = SseDecoder::new();
    let flow = for_each_chunk(response, cancellation_flag, |chunk| {
        for event in decoder.feed(chunk) {
            on_event(event)?;
        }
        ControlFlow::Continue(())
    })
    .await?;
    if flow.is_continue() {
        for event in decoder.finish() {
            if on_event(event).is_break() {
                break;
            }
        }
    }
    Ok(decoder.unparsed().to_string())
}

/// Splits a byte stream into lines, decoding each complete line as UTF-8.
/// A trailing `\r` is removed from each line.
#[derive(Debug, Default)]
struct LineSplitter {
    buffer: Vec<u8>,
}

impl LineSplitter {
    fn feed(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(chunk);
        let mut lines = Vec::new();
        let mut start = 0;
        while let Some(pos) = self.buffer[start..].iter().position(|&b| b == b'\n') {
            let end = start + pos;
            lines.push(decode_line(&self.buffer[start..end]));
            start = end + 1;
        }
        self.buffer.drain(..start);
        lines
    }

    fn finish(&mut self) -> Option<String> {
        if self.buffer.is_empty() {
            return None;
        }
        let line = decode_line(&self.buffer);
        self.buffer.clear();
        Some(line)
    }
}

fn decode_line(bytes: &[u8]) -> String {
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

/// Incremental newline-delimited JSON (NDJSON) line reader. Yields trimmed,
/// non-empty lines.
#[derive(Debug, Default)]
pub struct LineDecoder {
    lines: LineSplitter,
}

impl LineDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add bytes and return the lines they complete.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<String> {
        self.lines
            .feed(chunk)
            .into_iter()
            .filter_map(non_empty_trimmed)
            .collect()
    }

    /// End of input: return the last line if it had no trailing newline.
    pub fn finish(&mut self) -> Option<String> {
        self.lines.finish().and_then(non_empty_trimmed)
    }
}

fn non_empty_trimmed(line: String) -> Option<String> {
    let trimmed = line.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Read an NDJSON response, calling `on_line` for each non-empty line until
/// the stream ends or `on_line` returns `Break`.
pub async fn for_each_line(
    response: Response,
    cancellation_flag: &AtomicBool,
    mut on_line: impl FnMut(&str) -> ControlFlow<()>,
) -> Result<()> {
    let mut decoder = LineDecoder::new();
    let flow = for_each_chunk(response, cancellation_flag, |chunk| {
        for line in decoder.feed(chunk) {
            on_line(&line)?;
        }
        ControlFlow::Continue(())
    })
    .await?;
    if flow.is_continue() {
        if let Some(line) = decoder.finish() {
            let _ = on_line(&line);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::Router;
    use tokio::net::TcpListener;

    fn data(events: &[SseEvent]) -> Vec<&str> {
        events.iter().map(|e| e.data.as_str()).collect()
    }

    #[test]
    fn sse_parses_events_split_across_chunks() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.feed(b"data: {\"a\"").is_empty());
        let events = decoder.feed(b":1}\n\ndata: two\n");
        assert_eq!(data(&events), vec!["{\"a\":1}"]);
        let events = decoder.feed(b"\n");
        assert_eq!(data(&events), vec!["two"]);
        assert!(decoder.finish().is_empty());
        assert_eq!(decoder.unparsed(), "");
    }

    #[test]
    fn sse_handles_crlf_event_names_comments_and_multiline_data() {
        let mut decoder = SseDecoder::new();
        let events = decoder.feed(
            b": keep-alive\r\nevent: message_start\r\ndata: line1\r\ndata:line2\r\nid: 7\r\n\r\n",
        );
        assert_eq!(
            events,
            vec![SseEvent {
                event: Some("message_start".to_string()),
                data: "line1\nline2".to_string(),
            }]
        );
    }

    #[test]
    fn sse_keeps_utf8_split_across_chunks() {
        let text = "data: héllo 🌍\n\n".as_bytes();
        let split = text.len() - 4; // inside the emoji
        let mut decoder = SseDecoder::new();
        assert!(decoder.feed(&text[..split]).is_empty());
        let events = decoder.feed(&text[split..]);
        assert_eq!(data(&events), vec!["héllo 🌍"]);
    }

    #[test]
    fn sse_flushes_final_event_and_detects_done() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.feed(b"data: [DONE]").is_empty());
        let events = decoder.finish();
        assert_eq!(events.len(), 1);
        assert!(events[0].is_done());
    }

    #[test]
    fn sse_collects_non_sse_text() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.feed(b"{\"content\": []}\n").is_empty());
        assert!(decoder.finish().is_empty());
        assert_eq!(decoder.unparsed(), "{\"content\": []}\n");
    }

    #[test]
    fn lines_split_trim_and_flush() {
        let mut decoder = LineDecoder::new();
        assert_eq!(decoder.feed(b"{\"a\":1}\n\n  {\"b\""), vec!["{\"a\":1}"]);
        assert_eq!(decoder.feed(b":2}\r\n{\"c\":3}"), vec!["{\"b\":2}"]);
        assert_eq!(decoder.finish().as_deref(), Some("{\"c\":3}"));
        assert_eq!(decoder.finish(), None);
    }

    async fn spawn_server(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{}", addr)
    }

    #[tokio::test]
    async fn send_maps_failures_to_api_errors() {
        let base = spawn_server(Router::new().route(
            "/fail",
            post(|| async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("retry-after", "2")],
                    "slow down",
                )
                    .into_response()
            }),
        ))
        .await;

        let err = send(
            client().post(format!("{}/fail?key=secret", base)),
            "Test API error",
            &AtomicBool::new(false),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Test API error: 429 Too Many Requests - slow down"
        );
        assert_eq!(
            crate::retry::classify(&err),
            Some(Some(Duration::from_secs(2)))
        );
    }

    #[tokio::test]
    async fn send_honours_cancellation_before_sending() {
        let err = send(
            client().post("http://127.0.0.1:9/unused"),
            "Test API error",
            &AtomicBool::new(true),
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "CANCELLED");
    }

    #[tokio::test]
    async fn streams_sse_and_lines_from_a_server() {
        let base = spawn_server(
            Router::new()
                .route(
                    "/sse",
                    get(|| async { "data: one\n\ndata: [DONE]\n\ndata: ignored\n\n" }),
                )
                .route("/lines", get(|| async { "{\"n\":1}\n{\"n\":2}" })),
        )
        .await;
        let no_cancel = AtomicBool::new(false);

        let mut seen = Vec::new();
        let response = send(client().get(format!("{}/sse", base)), "e", &no_cancel)
            .await
            .unwrap();
        let unparsed = for_each_sse_event(response, &no_cancel, |event| {
            if event.is_done() {
                return ControlFlow::Break(());
            }
            seen.push(event.data);
            ControlFlow::Continue(())
        })
        .await
        .unwrap();
        assert_eq!(seen, vec!["one"]);
        assert_eq!(unparsed, "");

        let mut lines = Vec::new();
        let response = send(client().get(format!("{}/lines", base)), "e", &no_cancel)
            .await
            .unwrap();
        for_each_line(response, &no_cancel, |line| {
            lines.push(line.to_string());
            ControlFlow::Continue(())
        })
        .await
        .unwrap();
        assert_eq!(lines, vec!["{\"n\":1}", "{\"n\":2}"]);
    }
}
