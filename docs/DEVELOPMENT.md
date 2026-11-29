# Development Notes

Internals that matter when changing Flexorama. User-facing behaviour is described in the other
guides; see the [index](README.md).

Build, test and format with `cargo build`, `cargo test` and `cargo fmt` (CI checks formatting).

## Source map

| Area | Files |
| --- | --- |
| CLI flags, startup | `src/cli.rs`, `src/main.rs`, `src/setup.rs` |
| Interactive loop, slash commands, help text | `src/interactive.rs`, `src/commands.rs`, `src/help.rs`, `src/input.rs`, `src/autocomplete.rs` |
| Agent loop and tool dispatch | `src/agent.rs`, `src/processing.rs` |
| Conversation state, `@file` parsing, AGENTS.md | `src/conversation.rs`, `src/image.rs` |
| Tools | `src/tools/` (`builtin.rs` lists them, `registry.rs` holds read-only flags and display metadata) |
| Permissions | `src/security.rs`, `src/tools/security_utils.rs` |
| Providers | `src/llm.rs`, `src/transport.rs`, `src/retry.rs`, `src/anthropic.rs`, `src/openai.rs`, `src/gemini.rs`, `src/ollama.rs`, `src/openrouter.rs` |
| MCP | `src/mcp.rs`, `src/tools/mcp.rs` |
| Hooks, skills, subagents, custom commands | `src/hooks.rs`, `src/skill.rs`, `src/subagent.rs`, `src/custom_commands.rs` |
| Persistence | `src/database.rs` (SQLite via sqlx) |
| Web UI | `src/web.rs`, `src/csrf.rs`, `web/` |
| ACP server | `src/acp/` |

When you add a slash command or flag, update `src/help.rs`, `AGENTS.md` and the relevant guide in
`docs/`.

## Adding a tool

1. Implement it in `src/tools/<name>.rs` and add it to `get_builtin_tools()` in `builtin.rs`.
2. Register its metadata in `ToolRegistry::with_builtin_tools()` (`registry.rs`). The
   `readonly` flag decides whether it is offered in plan mode and whether it may run
   concurrently with neighbouring calls; unknown tools default to not read-only.
3. If it mutates files or runs commands, route it through the security managers.

Consecutive read-only calls in one model response run concurrently; every other call is a
barrier (`tool_call_segments` in `agent.rs`).

## Provider transport layer

All provider clients share their HTTP plumbing through `src/transport.rs`; provider modules
only build request bodies and map responses.

| Concern | Location |
| --- | --- |
| Shared `reqwest::Client` (connection pool, timeouts) | `transport::client()` |
| Send, cancellation check, non-2xx to `ApiStatusError` | `transport::send`, `send_for_text`, `send_for_json` |
| Server-Sent Events parsing | `transport::SseDecoder`, `for_each_sse_event` |
| NDJSON line parsing (Ollama) | `transport::LineDecoder`, `for_each_line` |
| Retry classification and backoff | `src/retry.rs` (`with_retry`, applied once in `llm.rs`) |

**Timeouts.** Connect timeout 30 s (`CONNECT_TIMEOUT`); read (idle) timeout 10 min between
received bytes (`READ_TIMEOUT`). The read timeout is not a total limit, so long streams are
unaffected. Timed-out or refused connections are classified as transient by `retry::classify`.

**Streaming.** `for_each_sse_event` and `for_each_line` check the cancellation flag before each
network chunk (returning the `CANCELLED` error) and call a handler per event or line; the
handler returns `ControlFlow::Break(())` to stop early. The decoders buffer raw bytes and decode
only complete lines, so multi-byte UTF-8 split across chunks survives. The SSE decoder accepts
LF and CRLF, `event:` names, comments, multi-line `data:`, and a final event without a trailing
blank line. Non-SSE lines are returned as "unparsed" text, which the Anthropic client uses to
fall back to a plain JSON body when a server ignores `stream: true`.

Streamed tool calls arrive as `content_block_start` (`tool_use`, with id and name), a series of
`partial_json` delta fragments, and `content_block_stop`, at which point the
accumulated JSON is parsed into the tool input.

**Mistral** has no module of its own: it is `OpenAIClient::mistral`, an OpenAI client whose
`Dialect` sends `max_tokens` (instead of `max_completion_tokens`) and never sends
`reasoning_effort`.

### Adding a provider

1. Add a `Provider` variant and its default key variable, base URL, model and model list in
   `src/config.rs`.
2. Build a `reqwest::RequestBuilder` from `transport::client()` with the provider's auth headers
   and JSON body.
3. Non-streaming: `transport::send_for_json::<YourResponse>(req, "Name API error", &cancel)`.
4. Streaming: `transport::send(...)`, then `for_each_sse_event` (or `for_each_line`) to
   accumulate content and call `on_content` for text deltas.
5. Map image blocks to the provider's format if it supports images.
6. Dispatch to it from `src/llm.rs`. Do not add retries in the provider: `llm.rs` wraps every
   call in `retry::with_retry`.
7. Update `extract_provider_from_model` in `src/web.rs` (and `extractProvider` in `web/app.js`)
   so usage stats group it correctly.

## Cancellation

`ESC` sets a shared `Arc<AtomicBool>`. It is checked before each API call, between stream
chunks (in the transport layer), before each tool call, and between iterations of the tool
loop; the `CANCELLED` error unwinds to the prompt without touching the conversation history.
Running `Bash` commands are killed with their process group.

## MCP internals

- Each connection keeps a `tools_version` that increments when its tools are loaded or a
  change notification arrives; the agent refreshes MCP tools only when the summed version
  changes, and `/mcp` commands force a refresh.
- `McpTool.input_schema` defaults to an empty object schema (`inputSchema` is accepted as an
  alias), and tools that fail to parse are kept with that default when their name can be read.
- Tool calls time out after 30 s; tool loading after 10 s. Stdio processes are checked with
  `try_wait()` before each call.

## Logging

Logging goes through the `log` crate and `output::init_logger`. The default level is `Warn`;
`--verbose` or `RUST_LOG` raises it. Use `debug!` for internal detail and `app_println!` for
user-facing output, and never print raw API traffic at the default level. In ACP mode stdout
carries JSON-RPC, so logs go to stderr.

## Web UI themes

Themes live in two places:

- `web/theme.js` holds the theme registry (`id`, display `name`, `scheme` of `light` or
  `dark`). It loads synchronously from `<head>` and sets `data-theme` and `data-scheme` on
  `<html>` before the first paint. `app.js` reaches it through `window.FlexoramaThemes` to
  fill the theme selector, switch themes and read tokens.
- `web/index.html` holds each theme's CSS. The defaults (Classic Dark) are on
  `:root, :root[data-theme="dark"]`. Every other theme is a `:root[data-theme="<id>"]` block
  that overrides the custom properties it needs, plus optional `[data-theme="<id>"] …` rules
  for structural changes.

The tokens are colours (`--bg`, `--surface`, `--panel`, `--border`, `--accent`, `--text` and
friends), `--accent-contrast` (text on accent fills), `--font-sans`, `--font-mono`,
`--font-display`, `--font-reading`, `--radius-sm`, `--radius` and `--radius-lg`, chart colours
(`--chart-text`, `--chart-muted`, `--chart-grid`, `--chart-tooltip-*`, `--chart-slice-border`,
`--chart-1` … `--chart-7`, read by `app.js` when charts are drawn) and syntax colours
(`--code-bg`, `--code-text`, `--syn-*`, which override the vendored highlight.js stylesheet).

To add a theme: add an entry to `THEMES` in `web/theme.js`, add a
`:root[data-theme="<id>"]` block in `web/index.html` (and a narrow-screen rule if it changes
the grid layout), and add the id to `theme_registry_matches_stylesheet` in `src/web.rs`. Any
font it uses must come from Google Fonts, which is the only font host the Content Security
Policy allows.

