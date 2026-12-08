# Connect an MCP client

The server speaks the Model Context Protocol (MCP). A client either starts it as a child process and talks to it over
stdio, which is the default, or connects to it over streamable HTTP. The commands on this page assume that
`virtmanager-mcp` is on your `PATH`, as the README's Install section sets it up. Otherwise give its full path.

## Claude Code over stdio

Register the server with Claude Code:

```sh
claude mcp add virtmanager -- virtmanager-mcp
```

`--` separates Claude Code's own options from the server command. Everything after it goes to the server. To read a
config file other than the default one, add `--config` after the command. To set an environment variable for the
server, add `-e KEY=value` before `--`:

```sh
claude mcp add virtmanager -e VIRTMANAGER_OCR_DOWNLOAD=1 -- virtmanager-mcp --config /path/to/config.toml
```

If a server named `virtmanager` is already registered in the same scope, `claude mcp add` fails. Run
`claude mcp remove virtmanager` first, then add it again.
[Configuration](../reference/configuration.md) lists the flags and environment variables the server reads.

## Other clients over stdio

A client that reads the `mcpServers` JSON format, such as Claude Desktop, takes the same command, arguments and
environment:

```json
{
  "mcpServers": {
    "virtmanager": {
      "command": "/path/to/virtmanager-mcp",
      "args": [
        "--config",
        "/path/to/config.toml"
      ],
      "env": {
        "VIRTMANAGER_OCR_DOWNLOAD": "1"
      }
    }
  }
}
```

Use absolute paths for the command and the config file. Leave out `args` and `env` to run with the defaults.

## Streamable HTTP

> [!CAUTION]
> The server sends the token over plain `http://`, so keep the default `127.0.0.1` bind or put the server behind a TLS
> proxy. The token on the `claude mcp add` command line can show in the process list to other users on the machine
> while the command runs. Claude Code keeps the header in its configuration: in `~/.claude.json` by default, and in
> `.mcp.json`, which version control shares, with `--scope project`.

The HTTP transport needs a bearer token. Make one, and use the same value in both commands below, in place of
`YOUR_TOKEN`:

```sh
openssl rand -hex 32
```

1. Start the server in a terminal and leave it running. It listens on `http://127.0.0.1:8765/mcp`:

   ```sh
   VIRTMANAGER_MCP_TOKEN=YOUR_TOKEN virtmanager-mcp --transport http
   ```

2. In another terminal, register the server with Claude Code:

   ```sh
   claude mcp add --transport http virtmanager http://127.0.0.1:8765/mcp \
     --header "Authorization: Bearer YOUR_TOKEN"
   ```

3. Check the connection:

   ```sh
   claude mcp list
   ```

   The `virtmanager` line shows it connected. If it fails to connect, check that the server still runs. A `401` in the
   server's terminal means the two tokens differ.

HTTP mode refuses to start without a token. Requests without a matching `Authorization: Bearer` header get `401`.

## Give your agents instructions

Two example instruction files tell an agent to install and test software in a development VM through this server
instead of on the host. They also tell it to keep an inventory of what each VM contains, and to use snapshots and
disposable VMs when the management tools are enabled:

- [`examples/global-CLAUDE.md`](../../examples/global-CLAUDE.md) is for Claude Code. Copy it into `~/.claude/CLAUDE.md`.
- [`examples/global-AGENTS.md`](../../examples/global-AGENTS.md) is for agents that read `AGENTS.md`, for example Codex
  with `~/.codex/AGENTS.md`.

Adjust the VM name in them to yours. The inventory directory is where the agent writes one Markdown note per VM, listing
the software installed in it. It is `~/.local/share/vm-inventory/`, or `$XDG_DATA_HOME/vm-inventory/` when
`XDG_DATA_HOME` is set. Both files use the same directory, so agents share the notes.

The instructions mention snapshots and disposable VMs, which work only after you enable them in the config.
[How the server decides what an agent can reach](../concepts.md) explains what each setting grants.
