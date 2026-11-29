# MCP (Model Context Protocol) Servers

MCP servers give the agent extra tools: filesystems, databases, issue trackers, internal APIs.
Flexorama connects to them over **stdio** (a local command), **WebSocket**, or **HTTP**
(JSON-RPC over POST, with optional SSE responses), and adds their tools next to the built-in
ones as `mcp_<server>_<tool>`.

Enabled servers are connected at startup. Servers can also be managed from the web UI's MCP
tab.

## Commands

| Command | Effect |
| --- | --- |
| `/mcp list` | Servers, their status and tool counts |
| `/mcp add <name> stdio <command> [args...]` | Add a local server |
| `/mcp add <name> ws <url>` | Add a WebSocket server |
| `/mcp add <name> http <url>` | Add an HTTP server |
| `/mcp remove <name>` | Remove a server |
| `/mcp connect <name>` / `disconnect <name>` / `reconnect <name>` | Manage one connection |
| `/mcp connect-all` / `disconnect-all` | All enabled servers |
| `/mcp tools` | List the tools that connected servers provide |
| `/mcp test <command>` | Check that a command (e.g. `npx`) can be found before adding it |
| `/mcp help` | Command help |

```
/mcp test npx
/mcp add fs stdio npx -y @modelcontextprotocol/server-filesystem /home/me/notes
/mcp connect fs
> List the Markdown files in my notes
```

## Configuration

Servers are stored in `config.toml` (see the [User Guide](USER_GUIDE.md#configuration-file))
under `[mcp.servers.<name>]`:

```toml
[mcp.servers.fs]
name = "fs"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/home/me/notes"]
env = { LOG_LEVEL = "info" }   # optional
enabled = true

[mcp.servers.events]
name = "events"
url = "ws://localhost:8080"
enabled = true

[mcp.servers.linear]
name = "linear"
url = "https://mcp.linear.app/mcp"
enabled = false                # kept, but not connected at startup
```

A stdio server needs `command` (and optional `args`, `env`); a WebSocket or HTTP server needs
`url`.

## OAuth

Add an `auth` table to a server that needs OAuth.

### Authorization code with PKCE (default)

For servers that need you to sign in. On connect, Flexorama starts a local callback server,
opens the authorization page in your browser, and exchanges the returned code for a token. The
sign-in must finish within 5 minutes.

```toml
[mcp.servers.linear.auth]
type = "oauth"
grant_type = "authorization_code"                       # default
authorization_url = "https://linear.app/oauth/authorize"
token_url = "https://api.linear.app/oauth/token"        # optional, derived from the server URL
client_id = "your-client-id"
client_secret = "..."                                   # optional for public PKCE clients
scope = "read write"
```

### Client credentials

For machine-to-machine access without a browser. Requires a client secret.

```toml
[mcp.servers.internal.auth]
type = "oauth"
grant_type = "client_credentials"
token_url = "https://auth.example.com/oauth/token"
client_id = "your-client-id"
client_secret = "..."
scope = "mcp.read mcp.write"
audience = "https://api.example.com"
client_auth = "basic"     # "basic" (HTTP Basic header) or "body" (form fields, default)
```

| Option | Required | Notes |
| --- | --- | --- |
| `type` | yes | `"oauth"` |
| `grant_type` | no | `authorization_code` (default) or `client_credentials` |
| `authorization_url` | for `authorization_code` | |
| `token_url` | no | Derived from the server URL when omitted |
| `client_id` | yes | |
| `client_secret` | for `client_credentials` | |
| `scope`, `audience` | no | |
| `client_auth` | no | `body` (default) or `basic` |
| `extra_params` | no | Extra parameters for the token request |

Treat a config file that contains client secrets like any other credential.

## Behaviour worth knowing

- Tool calls time out after 30 seconds, and loading a server's tool list after 10 seconds.
- Before each call Flexorama checks that a stdio server process is still running; a crashed
  server gives an error naming the server instead of hanging.
- A tool without an `input_schema` is accepted and treated as taking no arguments, so
  slightly non-compliant servers still work.
- The tool list is only rebuilt when a server reports a change or you run an `/mcp` command,
  not on every message.
- In plan mode MCP tools are withheld. In YOLO mode they run without any checks.

## Security

- A stdio server is a program running with your permissions; only add commands you trust.
- WebSocket and HTTP servers are remote endpoints that see whatever the model sends them.
- Tool results from a server go straight into the conversation, so an untrusted server can try
  to steer the model.

## Troubleshooting

| Symptom | Try |
| --- | --- |
| Server will not connect | `/mcp test <command>`; check the command or URL; on Windows check that Node.js (`npx`) is on `PATH` |
| Tools missing | `/mcp list`, then `/mcp reconnect <name>` and `/mcp tools` |
| Calls fail or time out | Check that the server is running; run `RUST_LOG=debug flexorama` to see the MCP traffic |
