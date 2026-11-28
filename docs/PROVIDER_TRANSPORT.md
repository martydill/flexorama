# Provider Transport Layer

All LLM provider clients (`anthropic.rs`, `openai.rs`, `ollama.rs`,
`gemini.rs`, `openrouter.rs`) share their HTTP plumbing through `src/transport.rs`.
Provider modules only build their request bodies and map responses.

Mistral has no module of its own: its API is OpenAI-compatible, so it is served
by `OpenAIClient::mistral`, which uses a `Dialect` that sends `max_tokens`
(instead of `max_completion_tokens`) and never sends `reasoning_effort`.

## What lives where

| Concern | Location |
| --- | --- |
| Shared `reqwest::Client` (connection pool, timeouts) | `transport::client()` |
| Send + cancellation check + non-2xx → `ApiStatusError` | `transport::send`, `send_for_text`, `send_for_json` |
| Server-Sent Events parsing | `transport::SseDecoder`, `for_each_sse_event` |
| NDJSON line parsing (Ollama) | `transport::LineDecoder`, `for_each_line` |
| Retry classification and backoff | `src/retry.rs` (`with_retry`, applied once in `llm.rs`) |

## Timeouts

- **Connect timeout:** 30s (`transport::CONNECT_TIMEOUT`).
- **Read (idle) timeout:** 10 min between received bytes (`transport::READ_TIMEOUT`).
  It is not a total timeout, so long streams are unaffected; it is generous because
  local models can take minutes before replying to a non-streaming request.

A timed-out or refused connection is classified as transient by `retry::classify`
and retried with backoff.

## Streaming

`for_each_sse_event` and `for_each_line` check the cancellation flag before each
network chunk (returning the `CANCELLED` error) and call a handler per event or
line; the handler returns `ControlFlow::Break(())` to stop early.

The decoders buffer raw bytes and decode only complete lines, so multi-byte
UTF-8 characters split across chunks are preserved. The SSE decoder accepts LF
and CRLF, `event:` names, comments, multi-line `data:`, and a final event
without a trailing blank line. Lines that are not SSE fields are returned as
"unparsed" text, which the Anthropic client uses to fall back to a plain JSON
body when a server ignores `stream: true`.

## Adding a provider

1. Build a `reqwest::RequestBuilder` from `transport::client()` with the provider's
   auth headers and JSON body.
2. Non-streaming: `transport::send_for_json::<YourResponse>(req, "Name API error", &cancel)`.
3. Streaming: `transport::send(...)`, then `for_each_sse_event` (or `for_each_line`)
   to accumulate content and call `on_content` for text deltas.
4. Do not add retries in the provider; `llm.rs` wraps every call in `retry::with_retry`.
