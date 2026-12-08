# Config reload: design

Status: accepted, not built. Basis: fix 41 in `TODO.md`. Facts below cite the code; a claim marked "inference" is not
yet checked against a running server.

## Summary

The server reads its TOML config once, in `run` in `src/main.rs`, and keeps it in `Hypervisor::config`. A template added
to `[manage.templates]` is invisible until the process restarts, and behind an mcpproxy started with
`--disable-management` the only restart is the whole proxy, which drops every other server's tools.

The server reloads its config file on SIGUSR1. A reload applies the keys that are safe to change under a running
server, which are the templates, the limits and the caps. It keeps every other key at its running value and says in the
log which keys need a restart. A reload that fails validation changes nothing. SIGHUP stays a shutdown signal.

## Decisions

| Decision | Choice | Why |
| -- | -- | -- |
| Trigger | SIGUSR1, handled beside the shutdown signals | Breaks nothing, needs no new file, socket or tool, and reaches a stdio child of a proxy with `kill` |
| SIGHUP | Unchanged: shutdown, unless it started ignored | Keeps the 0.7.0 behaviour that every exit path aborts libvirt streams first |
| What reloads | An allow-list of keys, in the table under Behaviour | A key that is not listed stays at its running value, so a new key is restart-only until someone classifies it |
| Storage | `Hypervisor::config` becomes `RwLock<Arc<Config>>`, read through `hv.config()` | Standard library only; a call holds one snapshot |
| Failure | Fail closed: keep the old config, log the cause | A half-applied file would grant what no one reviewed |
| Command-line flags | Applied again on every reload, so they still win over the file | A reload must not undo `--read-only`, `--allow` or `--share` |
| Adding the first template | Restart-only: a reload that flips `templates::has_source` keeps the running templates and logs that a restart is needed | Showing the template tools needs a new tool list and a `tools/list_changed` notice to every session, which is its own change |
| Grants | Restart-only, now and until an operator asks | A grant change by restart is easier to review, and the goals' safety constraint is about that boundary |
| The sweep without templates | The repeated "not sweeping" error of `sweep_once` drops to `debug`, as `sweep::spawn` logs it at start | A reload can now remove the last template |
| Version | A patch release, with an `Added` entry that lists the live keys | A new signal and a reload break nothing in `CONTRIBUTING.md`'s Versions list |
| Later trigger | A watched modification time may come later on the same apply path, if signalling a stdio child proves awkward | Not needed for fix 41 |

## Behaviour

### Trigger

SIGUSR1 starts a reload on a blocking task. The handler registers in `Signals::register` in `src/main.rs`, before
anything opens a libvirt stream, because the default action of SIGUSR1 is to end the process. The reload listener is a
separate loop and is not part of `Signals::arrived`, which returns to end the server. The test
`the_handlers_are_registered_before_any_libvirt_stream_can_open` extends to cover the new handler. A burst of signals
collapses into one reload, which is harmless because a reload is idempotent. The `sweep` command registers no handlers
and ignores reload, as it does for the other signals.

Options weighed:

- SIGHUP as reload. It breaks 0.7.0 behaviour that the changelog documents, so it is a breaking change and raises the
  minor version. It also changes what a closing terminal or a dying parent session does: the server would survive as an
  orphan with a libvirt connection, where today it ends cleanly. The gain is a conventional signal, which does not
  outweigh that.
- A watched modification time. It needs no process ID, but editors write a file in steps, so the server can read half
  of one and must debounce. It also applies a change nobody asked for. Fix 41 allows this trigger. It can be added
  later on top of the same apply path.
- A `virtmanager-mcp reload` command. A stdio server has no address to reach it, so the command needs a pid file or a
  control socket, which is new surface that no other feature needs.
- A reload tool. An agent would trigger the apply of an operator file. The file is the operator's, but the tool puts a
  new control in the agent's hands and shows up in every tool list. Rejected.

Cost of SIGUSR1: the operator must find the process, for example `pkill -USR1 -x virtmanager-mcp` (inference: the
process name `virtmanager-mcp` has 15 characters, which fits the kernel's name limit, but check it on a host). A signal
sent to the wrong program may kill it, since SIGUSR1 ends a process by default. The how-to documents the command.

### Which file

A reload reads the path the server started with: `--config`, or the default path from `Config::default_path`. It does
not re-read the environment or the working directory, except that `validate` runs `share_project_dir` against the
running directory as at start. A reload with no file at that path fails, even when the start used defaults for a missing
default file.

### What a reload applies

A reload parses the file and runs the start-up steps again: `Config::load`, the flag overlay in `run`, then
`Config::validate`. It then takes the keys below from the new config and the rest from the running one.

| Key | On reload | Reason |
| -- | -- | -- |
| `manage.templates` | Live, unless it flips `templates::has_source` | Read per call through `templates::resolve` and `manage::list_templates`. A flip changes `hidden_tools`, which `VirtServer::new` applies once per server, and decides whether `sweep::spawn` starts the sweep thread |
| `manage.max_vms`, `max_vcpus`, `max_memory_mib`, `max_total_memory_mib`, `max_disk_gib`, `max_lifetime_minutes`, `max_templates`, `max_template_gib`, `on_crash` | Live | Checked when a call starts. Lowering a cap does not touch a VM or template that exists. |
| `limits.*` except `max_events` | Live | Read per call, for example `limits.max_wait_secs` and `limits.agent_timeout_secs` in `src/server.rs`. `console_buffer_bytes` and `console_log_bytes` reach consoles opened afterwards |
| `limits.max_events` | Restart | `events::Events::new` takes it once in `run` |
| `allowed_vms`, `power_vms`, `manage.manage_vms` | Restart | They are the grant. The event worker caches each VM's visibility in `src/events/worker.rs`, and consoles and logs of a VM that turns hidden would stay |
| `manage.create`, `delete`, `reconfigure`, `snapshots`, `agent_templates`, `read_only` | Restart | They set the tool list in `hidden_tools` and the text of `get_info`, both built once per server, and `Manage::enabled` decides visibility |
| `host_share_dirs`, `share_project_dir`, `host_pull_dirs`, `manage.iso_dirs`, `manage.networks` | Restart | They are grants. The pull directories also pass `config::refuse_overlaps` against the pools and `pulldir::prepare` once, in `run` |
| `manage.disk_pool` | Restart | A capture or an import reads `hv.config.manage` at each step (`src/manage/template_capture.rs`, `src/manage/import.rs`), so a change would split one operation across two pools |
| `uri`, `http.bind`, `http.token`, the transport | Restart | `Hypervisor::reconnect` and `open_private` read `uri`; `serve_http` builds the listener and the token once |
| `display.ocr_models` | Restart | `ocr_download` in `src/main.rs` rewrites it, and `State::ocr` caches the loaded models |

The merge destructures `Config` and each section struct without a `..` rest pattern, so a new key does not compile
until someone puts it in a column. This is the only mechanism that keeps the allow-list honest.

### Reporting

One reload logs `config reloaded from <path>: applied <keys>` at `info`. For each restart-only key whose file value
differs from the running one, it logs `needs a restart:` with the key and both values at `warn`. A reload that changes
nothing says so. A failed reload logs at `error` with the file and the cause, such as the message `validate` gives, and
ends with `keeping the running config`.

After a reload that changed templates, the server runs `manage::log_template_problems`, so a template that names a
missing volume shows in the log at once. It opens libvirt streams, so the reload skips it once `Shutdown::is_triggered`
is true, and the call registers its streams with `hold` as at start.

### Callers

Every reader takes a snapshot, `let config = hv.config()`, and uses it for the whole call. Operations of several steps,
such as `prepare_capture`, the import in `src/manage/import.rs` and the transfer, take one snapshot at their start and
pass it down, where today they read `hv.config` again at each step.

The sweep thread reads the config at each tick through `sweep_once`. When it was not spawned at start, a reload does
not start it, which is why a flip of `has_source` is restart-only. A reload that removes the last template makes
`sweep_once` fail with "not sweeping" every minute; the change makes that case quiet (see open questions).

## Invariants

- A failed or partial reload leaves the running config byte for byte as it was.
- No key that grants access changes without a restart: `allowed_vms`, `power_vms`, `manage_vms`, the directory lists,
  `manage.networks`, `disk_pool` and the switches. `Config::is_allowed`, `Hypervisor::can_manage` and `is_owned` keep
  their meaning, and `can_manage` and deletion limited to `disk_pool` read keys that cannot change.
- A reload never adds the owner metadata to a VM or touches a libvirt object. It only replaces the config snapshot.
- A call sees one config from start to end.
- The tool list and the instruction text stay as they were when the session began. An agent learns of a new template
  through `list_templates`, not through `get_info`.

A refusal test shows each: a reload that changes `allowed_vms`, `disk_pool` or `read_only` leaves the running value, a
reload of a file with an unknown key or a failing check keeps the old config, and `--read-only` still holds after a
reload of a file that sets `read_only = false`.

## Risks

- The change touches about 130 matching lines in 13 files, where `hv.config` becomes `hv.config()`. Most are mechanical.
  The multi-step operations need care to use one snapshot. Inference: the borrow checker finds each missed site.
- A signal can arrive while the server shuts down. The listener stops when `shutdown` triggers, and a reload that is
  running finishes without opening a stream.
- Limits in `manage_instructions` and `get_info` are fixed at session start, so an agent may quote an old cap. Only the
  error text of a refusal always carries the current number. Inference: MCP clients read instructions once.
- A lowered cap leaves VMs and templates above it in place. The next create is refused, which is how a restart behaves.
- The operator edits a file and signals later than they think, or not at all. The log line is the only feedback, so it
  names every applied and every pending key.
- Fail-closed reload hides a typo until the operator reads the log. A signal has no reply channel. The how-to says to
  watch the log.

## Documentation

`docs/reference/configuration.md` gets a section on reloading with the table of live keys.
`docs/reference/vm-management.md` names the signal beside the shutdown signals.
`docs/how-to/create-a-template-by-hand.md` replaces "restart the server" with `pkill -USR1 -x virtmanager-mcp`, and
`config.example.toml` notes which keys reload.

## Goals

`docs/goals.md` does not constrain this change. Goal 3 (easy for operators to set up) favours it. The safety and
operator-control constraints hold because no grant reloads, so the design needs no change to the goals.
