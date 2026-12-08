# Configuration

The server reads one TOML file, a few environment variables and its command-line flags. Every setting is optional,
and every default grants nothing. [`config.example.toml`](../../config.example.toml) documents every key in the file
with its default.

## Where the config file lives

With `--config <file>`, that file must exist. Without it, the server reads
`$XDG_CONFIG_HOME/virtmanager-mcp/config.toml`, or `~/.config/virtmanager-mcp/config.toml` when `XDG_CONFIG_HOME` is
unset. If the default file is missing, the server logs a warning and runs with defaults, which make no VM accessible.
The server refuses a file with an unknown key.

## What the file holds

- top-level keys: `uri`, `allowed_vms`, `power_vms`, `host_share_dirs`, `share_project_dir`, `host_pull_dirs` and
  `read_only`;
- `[manage]`: VM management, which is off by default, and `[manage.templates.<name>]` for VMs made from templates,
  which may also record `memory_mib`, `vcpus`, `tpm`, `hibernate` and `seed`; `manage.agent_templates` is the switch for
  templates that agents make, and it needs `manage.create`, while `manage.delete` lets agents delete them again;
  `manage.max_templates` and `manage.max_template_gib` cap
  how many agent-made templates the pool holds and how much space they occupy;
- `[limits]`: timeouts and size caps, such as `exec_timeout_secs`, `max_output_bytes`, `max_wait_secs` and
  `max_pull_bytes`, `max_disk_image_gib` for the data a `create_vm` `disk_image` may copy, and `console_log_bytes` for
  the console logs written to the first pull directory;
- `[display]`: `ocr_models`, the directory of text recognition models for the `screen_text` wait condition;
- `[http]`: `bind`, which defaults to `127.0.0.1:8765`, and `token`, which the HTTP transport requires.

Only `qemu:///system` is tested as the `uri`.

## Environment variables

- `VIRTMANAGER_MCP_TOKEN`: the HTTP bearer token. It replaces `http.token` from the file.
- `VIRTMANAGER_OCR_DOWNLOAD=1`: downloads the OCR models in the background, unless `display.ocr_models` is set.
- `XDG_CONFIG_HOME`, `XDG_DATA_HOME` and `HOME`: the locations of the config file and the downloaded OCR models.
  `HOME` also places the lock file `~/.cache/virtmanager-mcp/manage.lock`.
- `RUST_LOG`: the log verbosity, `info` by default. Logs go to stderr.

## Command-line flags

- `-c, --config <file>` and `-t, --transport <stdio|http>` choose the file and the transport. Stdio is the default.
- `--uri <uri>` and `--bind <address>` replace `uri` and `http.bind` from the file.
- `--allow <vm>`, `--allow-power <vm>` and `--share <dir>` add to `allowed_vms`, `power_vms` and `host_share_dirs`.
  Each repeats.
- `--share-project-dir` and `--read-only` switch their setting on. No flag switches either one off when the file
  turns it on.
- The `sweep` command deletes expired VMs made from templates once, then exits. It needs `manage.create` and either a
  template in the config or `manage.agent_templates`.
- `-V, --version` prints the version.

## Reloading the config file

A running server reloads its config file when it receives SIGUSR1, so you can add a template without restarting it:

```sh
pkill -USR1 -x virtmanager-mcp
```

`pkill` signals every process with that name. SIGUSR1 ends a process that does not handle it, so send it only to this
server. SIGHUP is not a reload signal: it still ends the server.

A reload reads the file the server started with, which is the `--config` file or the default file. The server does not
read the environment again and does not look for another file. A reload fails when that file is missing, even if the
server started with defaults because the default file did not exist. The command-line flags apply again, so a flag
still wins over the file: `--read-only` holds after a reload of a file that sets `read_only = false`.

A reload applies only these keys:

| Key | Notes |
| -- | -- |
| `[manage.templates.<name>]` | Not when the change adds the first template or removes the last, which needs a restart |
| `manage.max_vms`, `max_vcpus`, `max_memory_mib`, `max_total_memory_mib`, `max_disk_gib` | Lowering a cap leaves existing VMs as they are |
| `manage.max_lifetime_minutes`, `max_templates`, `max_template_gib`, `on_crash` | Lowering a cap leaves existing templates as they are |
| `[limits]` except `max_events` | `console_buffer_bytes` and `console_log_bytes` reach consoles opened afterwards |

Every other key keeps its running value until you restart the server. They are the keys that grant access
(`allowed_vms`, `power_vms`, `manage_vms`, the directory lists, `manage.networks` and `manage.disk_pool`), the switches
(`read_only` and the `manage` operations), and what the server builds once at start (`uri`, `[http]`,
`display.ocr_models` and `limits.max_events`).

The tool list and the instruction text that a client received at the start of its session stay as they were. An agent
learns of a new template through `list_templates`, not through `get_info`.

A reload that fails changes nothing. The server keeps the whole running config when the file does not parse, has an
unknown key or fails a check, and it logs the cause at `error` and ends the line with `keeping the running config`.
Signals have no reply, so read the server's log (standard error) after you send one:

- `config reloaded from <file>: applied <keys>` at `info` names the keys that changed.
- `needs a restart: <key> is <running value> while running and <file value> in the file` at `warn` names a restart-only
  key whose value in the file differs. The value of `http.token` is never logged.
- After a reload that changed templates, the server logs each template that fails its checks, as it does at start.

## The HTTP transport has no TLS

The HTTP transport sends its bearer token over plain `http://`, because the server has no TLS of its own. Keep the
default `127.0.0.1` bind, or put the server behind a TLS proxy. Requests without the matching token get `401`.
