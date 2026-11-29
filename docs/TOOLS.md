# Built-in Tools

These are the tools the model can call. Tools from MCP servers are added alongside them
([MCP.md](MCP.md)). Read-only tools are the only ones available in plan mode, and consecutive
read-only calls in one response run concurrently; any other call waits for the calls before it.

| Tool | Read-only | Purpose |
| --- | --- | --- |
| `Read` | ✓ | Read a file (`path`) |
| `MultiRead` | ✓ | Read several files at once (`paths`) |
| `list_directory` | ✓ | List a directory (`path`) |
| `glob` | ✓ | Find paths by glob pattern |
| `search_in_files` | ✓ | ripgrep-style content search |
| `WebFetch` | ✓ | Fetch an http(s) URL as text |
| `BashOutput` | ✓ | Read output from a background shell |
| `use_skill` | ✓ | Load a skill's instructions |
| `create_todo`, `complete_todo`, `list_todos` | | The agent's own task list |
| `Write` | | Create or overwrite a file (`path`, `content`) |
| `Edit` | | Replace text in a file |
| `MultiEdit` | | Several replacements in one file, all or none |
| `delete_file` | | Delete a file or directory |
| `create_directory` | | Create a directory and its parents |
| `Bash` | | Run a shell command |
| `KillShell` | | Stop a background shell |

Mutating tools go through the permission checks in [SECURITY.md](SECURITY.md). `WebFetch` is
read-only but still asks for permission, because a URL can send data to any host.

## Reading and searching

### `glob`

`{ pattern, base_path?, max_results?, include_hidden?, no_ignore? }`. Standard glob syntax:
`*.rs`, `src/**/*.rs`, `tests/**/*_test.rs`, `src/[abc]*.rs`. Results show files and directories
with sizes. It respects `.gitignore` and skips hidden entries unless the pattern names them (e.g.
`.github/**`) or `include_hidden` is set; `no_ignore` disables `.gitignore`.

### `search_in_files`

`{ query, path?, literal?, case_insensitive?, glob?, file_type?, context?, before_context?,
after_context?, output_mode?, max_results?, include_hidden?, no_ignore? }`.
`query` is a regex unless `literal` is true. `output_mode` is `content` (matching lines, the
default), `files_with_matches`, or `count`. Like `glob`, it respects `.gitignore` and skips
hidden files, `.git` and binary files unless told otherwise.

### `WebFetch`

`{ url, max_chars? }` downloads an http or https URL.

- HTML becomes readable text: scripts, styles and `<head>` are dropped, headings become `#`
  lines, list items `- `, links `[text](href)`, and `<pre>` blocks are kept in code fences.
- JSON, XML, plain text and other text types are returned as-is; binary types are refused.
- Limits: 30 s timeout, 10 redirects, 5 MB download, `max_chars` 50 000 by default (at most
  200 000).
- A non-2xx status is returned as an error, with the body included.

## Editing files

### Read before edit

`Edit`, `MultiEdit`, and `Write` to an **existing** file are refused unless the agent has read
that file in the current conversation (`Read` or `MultiRead`) and it has not changed since. The
agent keeps a SHA-256 of each file it reads, so a change by a command, another tool or you is
detected and the model is told to read the file again. A successful edit records the new
contents, so consecutive edits need no re-read, and creating a new file with `Write` needs no
read at all.

The record is cleared on `/clear`, when a conversation is started or resumed, and when you
switch subagent. Editor requests over ACP (`edit/applyEdit`, `fs/writeFile`) are not subject to
it.

### `Edit`

`{ path, old_text, new_text, replace_all? }`. `old_text` must match exactly once unless
`replace_all` is true; an ambiguous match is refused rather than guessed. Line endings follow
the file.

### `MultiEdit`

`{ path, edits: [{ old_text, new_text, replace_all? }, ...] }` applies the edits in order to an
in-memory copy, each seeing the result of the previous one. If any edit fails (text not found,
ambiguous match, empty `old_text`, or `old_text == new_text`) nothing is written, and the error
names the failing edit.

## Shell commands

### `Bash`

`{ command, timeout_ms?, run_in_background? }` runs the command with `bash -c` (or `cmd /C` on
Windows) and returns the exit code, stdout and stderr. The default timeout is 2 minutes, at most
10 minutes; on timeout or `ESC` the command's whole process group is killed.

### Background shells

With `run_in_background: true`, `Bash` returns at once with a shell id (`bash_1`, `bash_2`, ...),
which suits dev servers and long test runs. The usual permission checks apply first.

- `BashOutput { shell_id?, wait_ms? }` returns the output (stdout and stderr interleaved)
  produced since the last call, and the status: running, exited with code N, or killed.
  `wait_ms` (at most 60 000) waits for new output or exit first, e.g. until a server prints its
  URL. Without `shell_id` it lists every background shell.
- `KillShell { shell_id }` kills the command's process group.
- Up to 16 shells may run at once. Each keeps its last 2 MB of output; one read returns at most
  the last 30 000 bytes of new output and says how much was skipped.
- Background shells are killed when Flexorama exits.

## Todo list

The agent can keep a task list for multi-step work:

- `create_todo { description }` returns the new item, e.g.
  `{"id": "todo-1767888578", "description": "Write tests", "completed": false}`.
- `complete_todo { id }` marks an item done.
- `list_todos` returns every item with its status.

Todos live in memory for the current session only. They cannot be edited or deleted, and they
have no priorities or due dates. You can steer the agent with requests like "make a todo list
for this refactor, then work through it".

## How tool calls are shown

In a terminal each call is shown with an icon, the key arguments (path, command, ...) and,
when it finishes, a short summary of the result with its duration. When output is piped,
a plain-text form is used instead. `/context` shows full tool inputs and results.
