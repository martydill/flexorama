# Flexorama User Guide

Flexorama is a terminal (and optional web) coding agent written in Rust. This guide covers
installing it, running it, giving it context, and using the interactive prompt.

Related guides: [Providers](PROVIDERS.md) · [Tools](TOOLS.md) · [Security](SECURITY.md) ·
[MCP](MCP.md) · [Hooks](HOOKS.md) · [ACP](ACP_USAGE.md)

## Installation

Flexorama is a Cargo project. With a recent Rust toolchain:

```bash
git clone https://github.com/martydill/flexorama.git
cd flexorama
cargo build --release          # binary at target/release/flexorama
cargo install --path .         # or install it on your PATH
```

During development you can run it with `cargo run -- <args>`.

## First run

On first run an interactive wizard asks for a provider, explains how to supply the API key,
and lets you pick a default model. Re-run it at any time with `flexorama --setup`.

API keys are read from environment variables (or `-k/--api-key`) and are **never** written to
the config file. See [PROVIDERS.md](PROVIDERS.md) for the variable each provider uses.

## Modes

| Mode | Command |
| --- | --- |
| Interactive | `flexorama` |
| Single message | `flexorama -m "Explain this repo"` |
| Non-interactive (stdin) | `echo "Summarize @README.md" \| flexorama --non-interactive` |
| Web UI | `flexorama --web [--web-port 3000]` (serves `http://127.0.0.1:<port>`; `-m` and `--non-interactive` are ignored) |
| ACP server for editors | `flexorama --acp` (see [ACP_USAGE.md](ACP_USAGE.md)) |
| Plan only | `flexorama --plan-mode "Add OAuth login"` (see [SECURITY.md](SECURITY.md#plan-mode)) |

## Command-line options

| Option | Description |
| --- | --- |
| `-m, --message <TEXT>` | Send one message and exit |
| `-n, --non-interactive` | Read the message from stdin |
| `-f, --file <FILE>` | Add a file as context (repeatable) |
| `-s, --system <PROMPT>` | Set the system prompt |
| `-k, --api-key <KEY>` | API key (overrides the environment) |
| `--provider <NAME>` | `anthropic`, `gemini`, `mistral`, `openai`, `openrouter`, `z.ai`, `ollama` |
| `--model <MODEL>` | Model to use |
| `--effort <LEVEL>` | Reasoning effort: `low`, `medium` (default), `high` |
| `-c, --config <PATH>` | Use a different config file |
| `--no-stream` | Disable streaming (shows a spinner, then the formatted response) |
| `--yolo` | Skip all permission checks ([SECURITY.md](SECURITY.md#yolo-mode)) |
| `--plan-mode` | Read-only planning mode |
| `--continue` | Resume the most recent conversation |
| `--resume <ID>` | Resume a specific conversation |
| `--web`, `--web-port <PORT>` | Start the web UI |
| `--acp`, `--acp-debug` | Start the ACP server (and log its JSON-RPC traffic to stderr) |
| `--setup` | Run the setup wizard |
| `-v, --verbose` | Show info/debug logging during startup |

## Configuration file

The config file lives at `<config dir>/flexorama/config.toml` (`~/.config/flexorama/config.toml`
on Linux). Flexorama creates and updates it; for example `/permissions allow` saves there.

```toml
provider = "anthropic"
base_url = "https://api.anthropic.com/v1"
default_model = "claude-opus-5"
max_tokens = 4096
temperature = 0.7
effort = "medium"
# default_system_prompt = "You are a Rust expert"

[bash_security]          # see SECURITY.md
[mcp.servers.example]    # see MCP.md
```

Other per-user data lives in `~/.flexorama/`:

| Path | Contents |
| --- | --- |
| `~/.flexorama/<project-slug>.db` | SQLite conversation history and plans, one per working directory |
| `~/.flexorama/AGENTS.md` | Global instructions loaded into every conversation |
| `~/.flexorama/agents/` | Subagent definitions |
| `~/.flexorama/skills/` | Skills (`SKILL.md` files) |
| `~/.flexorama/commands/` | Custom slash commands (override with `FLEXORAMA_COMMANDS_DIR`) |
| `~/.flexorama/hooks.json` | Global hooks ([HOOKS.md](HOOKS.md)) |

## Giving the agent context

### AGENTS.md

`~/.flexorama/AGENTS.md` and `./AGENTS.md` are added to every new conversation when they exist.
`/clear` keeps them.

### Files on the command line

```bash
flexorama -f Cargo.toml -f src/main.rs "Explain this project"
```

### `@file` references

Write `@path` anywhere in a message to attach that file. The reference is removed from the text
before it is sent.

```bash
flexorama "What does @Cargo.toml contain?"
flexorama "Compare @src/main.rs and @src/lib.rs"
```

- A reference is `@` followed by everything up to the next whitespace or `@`, so
  `@file.txt.` includes the trailing dot. Paths may be relative, absolute, or start with `~`.
- Missing files print `✗ Failed to add context file ...`; the remaining files are still added.
- **Context-only messages make no API call.** A message that is nothing but `@file`
  references (and whitespace) just loads the files, which lets you build up context before
  asking a question:

  ```
  > @src/main.rs @src/lib.rs
  ✓ Added context file: src/main.rs
  ✓ Added context file: src/lib.rs
  > How do these fit together?
  ```

- Press `Tab` to autocomplete paths after `@`.

### Images

PNG, JPEG, GIF and WebP files (up to 20 MB) are sent as images rather than text, with either
syntax: `flexorama "What's in this screenshot? @shot.png"` or `-f diagram.jpg`. The model
must support image input. In the web UI you can paste images into the message box.

### System prompts

`-s/--system` (or `default_system_prompt` in the config) sets the system prompt for the whole
conversation:

```bash
flexorama -s "Act as a strict code reviewer" -f src/auth.rs "Review this file"
```

## Interactive mode

### Slash commands

| Command | Purpose |
| --- | --- |
| `/help` | List commands |
| `/stats`, `/usage`, `/reset-stats` | Show or reset token usage |
| `/context` | Show the system prompt and every message, tool call and tool result in context |
| `/clear` | Start a fresh conversation (AGENTS.md files are re-added) |
| `/provider` | Show the active provider, model and base URL |
| `/model [list\|pick\|filter] [term]` | Show, list, pick or set the model |
| `/effort low\|medium\|high` | Set reasoning effort |
| `/search <query>` | Full-text search of past conversations |
| `/resume` | Pick a previous conversation to continue |
| `/export` | Export the conversation to Markdown and open it in your editor |
| `/plan on\|off`, `/plan run <id>` | Toggle plan mode, or execute a saved plan |
| `/permissions ...`, `/file-permissions ...` | Manage command and file permissions ([SECURITY.md](SECURITY.md)) |
| `/mcp ...` | Manage MCP servers ([MCP.md](MCP.md)) |
| `/hooks ...` | Inspect and trust hooks ([HOOKS.md](HOOKS.md)) |
| `/agent ...` | Manage and switch subagents |
| `/skill ...` | Manage skills |
| `/exit`, `/quit` | Exit |

Each command group has its own help, e.g. `/mcp help`, `/permissions help`.

### Keys

| Key | Action |
| --- | --- |
| `↑` / `↓` | Previous / next history entry (duplicates and empty lines are not stored) |
| `Tab` | Complete file paths and commands |
| `Ctrl+R` | Reverse incremental history search |
| `ESC` | Cancel the running request |
| `Ctrl+C` | Exit immediately |

**Reverse search.** `Ctrl+R` shows `(reverse-i-search)`; type to find the most recent entry
containing the text (case-insensitive). `Ctrl+R` again or `↓` moves to the next match, `↑` to
the previous one, `Enter` accepts, `ESC` restores your original input. `(failed)` means no
match.

**Cancelling.** `ESC` while the agent is working stops the API call, the stream, or the tool
loop and prints `🛑 Cancelled conversation`. Earlier messages, loaded context and settings are
kept, so you can carry on. Direct `!` shell commands cannot be cancelled this way.

### Shell commands with `!`

`!<command>` runs a command in your shell (`bash -c`, or `cmd /C` on Windows) and prints its
output, e.g. `!git status`. These run **without** any permission check, because you typed them;
they are not added to the conversation. Commands the *agent* runs go through the permission
system instead.

### Streaming

Responses stream by default in every mode. With `--no-stream` you get a spinner and then the
whole response with syntax highlighting.

### Subagents, skills and custom commands

- **Subagents** (`/agent create <name> <prompt>`, `/agent use <name>`, `/agent exit`) are named
  configurations with their own system prompt, model and tool allow/deny lists.
- **Skills** are `SKILL.md` files under `~/.flexorama/skills/` that the model can load with the
  `use_skill` tool; manage them with `/skill list|create|update|delete|deactivate`.
- **Custom slash commands** are Markdown files in `~/.flexorama/commands/`; `name.md` becomes
  `/name`. Optional frontmatter sets `description`, `argument-hint`, `allowed-tools` and `model`,
  and `$ARGUMENTS` (or `$1`, `$2`, ...) in the body is replaced with what you type after the
  command.

## Web UI

`flexorama --web` serves a browser UI over the same SQLite data as the CLI, with tabs for
chats (streaming toggle, agent switcher, context viewer), plans, MCP servers, agents, skills and
usage stats.

### Themes

Pick a theme from the selector at the top right. The choice is saved in your browser and applied
before the page draws, so there is no flash of the default theme on reload.

| Theme | Look |
| --- | --- |
| Classic Dark (default) | The original dark UI with an orange accent |
| Classic Light | The original UI on a light background |
| Mission Control | Dark and flat: full-width panes separated by thin lines, lime accent, Geist and Geist Mono type, messages in one centred column |
| Editorial | Warm paper and ink with a vermilion accent: serif reading type, your prompt shown as a pull quote, tool calls as quiet notes |

Themes change colours, type, corner rounding and some spacing; every theme has the same tabs and
controls. The Stats charts and code highlighting follow the active theme.

## Logging and troubleshooting

Startup is quiet by default (warnings and errors only). Use `-v/--verbose`, or set `RUST_LOG`
(`error`, `warn`, `info`, `debug`, `trace`), for more detail:

```bash
RUST_LOG=debug flexorama -m "test"
```

| Problem | Check |
| --- | --- |
| Authentication error | The provider's key variable is set (`/provider` shows what is active), or pass `-k` |
| `Failed to add context file` | The path, relative to the current directory |
| Network errors or timeouts | `base_url` / `*_BASE_URL`; transient failures are retried automatically |
| A command keeps asking for permission | Allowlist it, or a wildcard of it, with `/permissions allow` ([SECURITY.md](SECURITY.md)) |
| MCP tools missing | `/mcp list` and [MCP.md](MCP.md#troubleshooting) |
