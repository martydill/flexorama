# Time Travel: Replay, Fork and Restore

Flexorama records every request it sends to the model. You can scrub back to any
of those requests, see exactly what the model saw, change something (a message,
a tool result, the model's own response, the system prompt or the model) and
replay forward from there. Your file changes can be rolled back to match.

The original conversation is never modified: rewinding always creates a **fork**,
a new conversation linked to the step it came from.

## What is recorded

Recording is on whenever the conversation database is in use (the default). Set
`FLEXORAMA_TRACE=0` to turn it off.

Each request to the model becomes a **step**:

| Recorded | Notes |
| --- | --- |
| System prompt as sent | Includes active skills; the base prompt is kept separately |
| Tool definitions offered | Names, descriptions and input schemas |
| Full message list | Exactly what was sent, including tool calls, tool results and images |
| Sampling parameters | Model, provider, max tokens, temperature, effort |
| Response | Every content block, including tool calls and provider signatures |
| Usage and timing | Input/output tokens, latency, or the error if the request failed |

Steps that belong to one user message share a **turn**.

File tools (`Write`, `Edit`, `MultiEdit`, `delete_file`, `create_directory`)
also record a before/after snapshot of every path they change, tied to the step
whose response requested them. Directories are captured recursively (up to
2,000 files), binary files are kept as base64, and files over 5 MB are marked
"too large" and cannot be restored.

### Storage

Content is stored once in a content-addressed table (`trace_blobs`, keyed by
SHA-256). A step stores only the hashes of its messages, so a long conversation
grows linearly, not quadratically. The tables are:

- `trace_blobs`: messages, prompts, tool lists, responses, file contents
- `trace_steps`: one row per model request
- `trace_file_changes`: before/after snapshots per path
- `conversation_heads`: the exact message list each conversation currently ends
  with. `/resume` and the web UI use this, so a resumed conversation keeps
  images, tool-call pairing and context files intact. Conversations recorded
  before this feature fall back to the old reconstruction.
- `conversations.parent_conversation_id`, `forked_from_step`, `forked_from_step_id`:
  fork lineage

## Web UI

Open a chat and click **⏱ Timeline**.

- **Scrubber**: one tick per step. Orange ticks are tool calls, green ones are
  final replies and red ones are errors. An orange underline means files
  changed; a purple dot means the step has forks. Drag the slider, click a tick,
  or use ← / →.
- **Step list**: steps grouped by turn, with badges for files changed (✎),
  shell/MCP side effects (⚠), forks (⑂), errors and token counts.
- **Request tab**: the exact system prompt, tools and messages sent. Every text
  block, tool result and tool call can be edited or removed.
- **Response tab**: what the model answered. Editing it switches the fork mode
  to *Keep response, re-run tools*.
- **Files tab**: a diff for every file the step's tools changed, plus a preview
  of what restoring would do.
- **Details tab**: model, parameters, tokens, latency, ids.

At the bottom:

- **Re-ask model**: the fork ends with the step's (edited) input; replay sends
  it to the model again.
- **Keep response, re-run tools**: the fork ends with the step's (edited)
  response; replay runs its tool calls, then continues.
- **Model**: replay with a different model from the same provider.
- **Restore files**: put every file the conversation changed at or after this
  step back the way it was before the step. If a file was changed by something
  else since the agent last touched it, the restore stops unless you tick
  **Overwrite outside changes**.
- **Fork** creates the fork and opens it. **Fork & Replay** also starts the
  replay, streamed like a normal response.

Forks show ⑂ in the conversation list and a "Fork of …" link under the chat
title. A fork's timeline links back to its parent.

## Terminal

```
/timeline                 List the steps of the current conversation
/timeline <step>          Show what the model saw and did at a step
/rewind <step>            Fork at a step and switch to the fork
    --files               Also restore files to their state before the step
    --force               Restore even files changed outside this conversation
    --response            Keep the step's response; /replay re-runs its tool calls
    --retype              Drop the turn's user message so you can type a new one
    --model <name>        Use a different model in the fork
/replay                   Continue from where the conversation stands
/timeline help            Show this help
```

Typical uses:

```
# The agent went wrong three steps ago: go back and let it try again
/timeline
/rewind 7 --files
/replay

# Ask the same thing differently
/rewind 12 --retype
> (type the new message)

# See how another model would have handled the same point
/rewind 4 --model claude-opus-5-5
/replay
```

## HTTP API

| Method | Path | Purpose |
| --- | --- | --- |
| GET | `/api/conversations/{id}/trace` | Step summaries, lineage, forks |
| GET | `/api/trace/steps/{id}` | Full step: prompt, tools, messages, response, file diffs |
| GET | `/api/trace/steps/{id}/restore-plan` | What restoring to before this step would do |
| POST | `/api/trace/steps/{id}/restore-files` | `{ "force": bool }`: restore without forking |
| POST | `/api/trace/steps/{id}/fork` | Create a fork (see below) |
| POST | `/api/conversations/{id}/replay/stream` | Continue a conversation; NDJSON events like `/message/stream` |

Fork request body:

```json
{
  "mode": "request",            // or "response"
  "edits": [
    { "message_index": 3, "block_index": 0, "content": "Error: disk full", "is_error": true },
    { "message_index": 1, "block_index": 1, "input": { "path": "a.txt" } },
    { "message_index": 2, "block_index": 0, "remove": true }
  ],
  "system_prompt": "optional replacement base prompt",
  "model": "optional model name",
  "truncate_to": null,          // keep only the first N messages
  "restore_files": false,
  "force": false
}
```

`message_index` indexes the step's input messages. In `response` mode the
response is appended at index `messages.length`. `text` edits text blocks,
`content` and `is_error` edit tool results, and `input` edits tool-call
arguments.

## Limits

- **Shell and MCP side effects are not recorded.** Steps that ran `bash` or an
  MCP tool are flagged (⚠) and their effects cannot be restored. Use git for
  those.
- Restoring removes a directory only when it is empty.
- Tool calls that a fork re-runs before its first new model request are applied,
  but they are recorded before the fork's step 0. To undo them, restore from the
  parent conversation's timeline.
- Replay is live: it calls the model again and may answer differently. It is not
  a cached playback.
- A model override must belong to the current provider.
- When a turn is cancelled while its tool calls are still pending, the next
  message you send closes them out with "cancelled" error results, because
  providers reject a tool call that has no result. `/replay` runs them instead.
