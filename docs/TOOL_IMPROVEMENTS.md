# Tool improvements: WebFetch, background shells, MultiEdit, read-before-edit

## WebFetch

`WebFetch { url, max_chars? }` downloads an `http`/`https` URL and returns its content.

- HTML is converted to readable text: scripts, styles and `<head>` are dropped; headings become `#` lines,
  list items `- `, links `[text](href)`, and `<pre>` blocks are kept verbatim in code fences.
- JSON, XML, plain text and other textual types are returned as-is; binary content types are refused.
- Limits: 30 s timeout, 10 redirects, 5 MB download, `max_chars` default 50 000 (max 200 000).
- A non-2xx status is returned with `is_error: true`, but the body is still included.
- Each fetch goes through the file permission check (operation `WebFetch`), because a URL can carry data
  to any host. YOLO mode and "allow all this session" skip the prompt as for file operations.
- Marked read-only, so it is available in plan mode.

## Background shells

`Bash { command, run_in_background: true }` starts the command and returns at once with a shell id
(`bash_1`, `bash_2`, ...). The usual Bash permission checks apply before it starts.

- `BashOutput { shell_id?, wait_ms? }` returns the output (stdout and stderr interleaved) produced since the
  previous call, plus the status: running, exited with code N, or killed. `wait_ms` (max 60 000) waits for
  new output or exit before returning, e.g. until a dev server prints its URL. Without `shell_id` it lists
  every background shell.
- `KillShell { shell_id }` kills the command's whole process group.
- Up to 16 shells may run at once. Each keeps the last 2 MB of output; one read returns at most the last
  30 000 bytes of new output and says how much was skipped or discarded.
- Shells are killed when Flexorama exits normally (the runtime drops the tasks that own them).

## MultiEdit

`MultiEdit { path, edits: [{ old_text, new_text, replace_all? }, ...] }` applies the edits in order to an
in-memory copy of the file; each edit sees the result of the previous ones. If any edit fails (text not
found, ambiguous match without `replace_all`, empty `old_text`, or `old_text == new_text`), nothing is
written and the error names the failing edit. Line endings follow the file, as with `Edit`.

## Read before edit

The agent keeps a per-conversation record of the files it has read (`Read`, `MultiRead`) along with a
SHA-256 of their contents. `Edit`, `MultiEdit` and `Write` to an existing file are refused when:

- the file has not been read in this conversation, or
- its contents changed since the last read (by a command, another tool or the user).

The refusal tells the model to read the file again. A successful `Edit`/`MultiEdit`/`Write` records the
new contents, so consecutive edits do not need a re-read. Creating a new file with `Write` needs no read.
The record is cleared on `/clear`, when starting or resuming a conversation, and when switching subagent.

The check is applied in the agent's tool dispatch, so editor-initiated ACP requests (`edit/applyEdit`,
`fs/writeFile`) are not affected.
