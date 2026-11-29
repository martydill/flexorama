# Permissions, YOLO Mode and Plan Mode

Flexorama checks every shell command and file change the agent wants to make. This page covers
the two permission systems, how to relax them (YOLO mode) and how to forbid changes entirely
(plan mode).

Commands **you** type with `!` are not checked; see the [User Guide](USER_GUIDE.md#shell-commands-with-).
[Hooks](HOOKS.md) can also approve or block tool calls and permission requests.

## Shell command permissions

Each `Bash` call is checked against an allowlist and a denylist stored under `[bash_security]` in
`config.toml`:

1. If any part of the command matches the **denylist**, it is refused.
2. If the command is a single simple command matching the **allowlist**, it runs.
3. Otherwise you are asked (or, with asking turned off, it is refused).

### Patterns

| Pattern | Matches |
| --- | --- |
| `git status` | `git status` exactly, and `git status <anything>` (prefix match on word boundaries) |
| `git *` | Any `git` command (glob; `?` also works) |
| `cargo` | `cargo` and `cargo <anything>` |

### The permission prompt

```
🔒 Security Check
The following command is not in the allowlist:
  cargo test --lib

❯ Allow this time only (don't add to allowlist)
  Allow and add to allowlist
  Allow and add to allowlist with wildcard: 'cargo *'
  Deny this command
```

The wildcard choice appears only when the command has arguments, and always keeps the program
name (`sudo apt install x` gives `sudo *`, never `*`). Allowlist changes are saved to the config
file.

### Compound commands are never auto-allowed

The allowlist only approves one simple command. A command that uses shell control syntax
outside single quotes (`;`, `&`, `&&`, `|`, `||`, newlines, `>`/`<` redirection, `$(...)` or
backticks, `(...)` or `{...}`) always needs your approval, even if its first word is allowlisted,
so `git *` does not approve `git log && rm -rf ~`.

The denylist is checked against **every** simple command in the line, after stripping leading
`VAR=value` assignments, wrappers such as `sudo`, `command`, `env` and `xargs`, and any directory
on the program name, so `ls; /bin/rm -rf x` still matches `rm *`. Treat the denylist as a
best-effort guard; the allowlist plus the prompt is the real control.

### Defaults

- **Allowed:** read-only basics: `ls`, `pwd`, `cd`, `cat`, `head`, `tail`, `grep`, `which`,
  `whereis`, `echo`, `date`, `whoami`, `id`, `uname`, `df`, `du`, `wc`, `uniq`, `cut`,
  `git status|log|diff|show|branch|tag`, and `--version` of `rustc`, `node`, `npm`, `python`,
  `python3`, `pip`, `pip3`.
- **Denied:** `rm *`, `sudo rm *`, `format`, `fdisk`, `mkfs`, `dd`, `shutdown`, `reboot`, `halt`,
  `poweroff`, `passwd`, `su`, `sudo su`, `chmod 777 *`, `chown *`, `mv *`, `cp *`.

`find`, `awk`, `sed`, `sort` and `cargo build/test/check/clippy` are deliberately not allowed by
default, because each can run arbitrary code or write files through its arguments
(`find -exec`, `awk 'BEGIN{system(...)}'`, `sed -i`, `sort --compress-program`, build scripts).
Older configs that already list them keep them until you remove them.

### `/permissions`

| Command | Effect |
| --- | --- |
| `/permissions` | Show the lists and settings |
| `/permissions allow <cmd>` / `remove-allow <cmd>` | Edit the allowlist |
| `/permissions deny <cmd>` / `remove-deny <cmd>` | Edit the denylist |
| `/permissions test <cmd>` | Show whether a command would be allowed |
| `/permissions enable` / `disable` | Turn command checking on or off |
| `/permissions ask-on` / `ask-off` | Ask for unknown commands, or refuse them |

Quote patterns that contain spaces: `/permissions allow 'git *'`.

## File permissions

`Write`, `Edit`, `MultiEdit`, `delete_file`, `create_directory` and `WebFetch` ask before they
run. Reading (`Read`, `list_directory`, `glob`, `search_in_files`) is always allowed. The
prompt offers:

- **Allow this operation only**
- **Allow all file operations this session**
- **Deny this operation**

| Command | Effect |
| --- | --- |
| `/file-permissions` | Show current settings |
| `/file-permissions test <op> <path>` | Check an operation, e.g. `test write_file /tmp/x` |
| `/file-permissions enable` / `disable` | Turn file checking on or off |
| `/file-permissions ask-on` / `ask-off` | Ask, or refuse without asking |
| `/file-permissions reset-session` | Forget "allow all this session" |

File permission settings are not saved; every run starts with checks on and asking enabled.

## YOLO mode

`--yolo` skips every check: shell commands run without allowlist, denylist or prompt, file
changes and fetches run without asking, and MCP tools run unchecked. Flexorama prints a large
warning and pauses for two seconds so you can press `Ctrl+C`.

Use it only where damage is contained: a throwaway container, a scratch checkout, a CI job with
inputs you control. Never combine it with untrusted input, such as piping a web page into
`flexorama --yolo --non-interactive`.

## Plan mode

`--plan-mode` (or `/plan on` during a session) makes the agent produce a Markdown plan
(goals, assumptions, ordered steps, risks, validation) instead of doing the work.

- Only read-only tools are offered: `Read`, `MultiRead`, `list_directory`, `glob`,
  `search_in_files`, `WebFetch`, `BashOutput`, `use_skill`. Any other call is refused. MCP tools
  are withheld; servers may still connect.
- `@file` and `-f` context still work.
- Each finished plan is saved to the project database and the reply ends with
  `_Plan saved with ID: <id>_`. Plans are listed and edited in the web UI's Plans tab.
- `/plan off` restores the normal tools and system prompt. `/plan run <id>` loads a saved plan
  and executes it with plan mode off.

YOLO mode has no effect in plan mode, because the mutating tools are not available.
