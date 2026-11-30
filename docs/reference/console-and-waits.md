# Console and waits

This page covers `console_open`, `console_read`, `console_write`, `console_close` and `wait_for`.

## How a console session works

A VM's serial console is a text stream, the one `virsh console` attaches to. A console session is the server's open
connection to that stream. The server reads the stream into a buffer in memory and numbers every byte of the output
from 0. That number is the byte's offset. Each new session gets a new number of its own, its generation.

A run is the time from a VM's start to its stop. Each VM keeps the console output of its current run and of one
earlier run, the previous run. A restart, `console_close`, `reset_vm` or `snapshot_revert` ends a session. Its output
then moves to the previous run, and a second move drops what the previous run held. The previous run has its own
generation and offsets. The output of the server's console sessions goes with the VM when `delete_vm` removes it.

Only one client can hold a VM's console. If virt-manager's serial console view is open when the server boots a VM, the
reply says the console could not be captured. Then `console_open` fails unless you pass `force: true`, which
disconnects the other client.

## Open a console

When the server boots a VM, through `start_vm`, `create_vm_from_template` or `reset_vm`, it starts the VM paused, opens
its console, then resumes it. So `console_read` from offset 0 holds the boot from its first byte. While a boot runs, a
second `start_vm` of that VM is refused.

A console that you open on a VM the server did not boot holds output from the open on. A Windows guest writes nothing
to its serial console, so its boot shows only through the [screen tools](screen-and-input.md).

`console_open` on a console that the server holds open attaches to it and replies with its generation. With
`force: true` it opens a new session instead and drops the old one's output.

## Read output

Every offset that a console tool returns comes with its `generation`. A `console_read` or console wait from an offset
above 0 must pass that generation back, so the server refuses an offset from an earlier session instead of misreading
it.

`console_read` also works on a stopped VM. With `run: "previous"` it reads the previous run as closed, with the reason
it ended. After a guest panic, the panic text is in the current run while a preserved crash keeps the VM in place. Once
the VM has started again, the text is in the previous run.

### Console logs

When `host_pull_dirs` is set, every session also writes its output to
`console/<vm>/<UTC start>-g<generation>.log` in the first pull directory. The UTC start is written as
`YYYYMMDDTHHMMSSZ`. These logs outlive the VM. Each log stops growing at `limits.console_log_bytes`. Nothing deletes a
log, so clear old ones yourself. Read-only mode writes none.

## Write to a console

`console_write` can pause between bytes (`inter_char_delay_ms`) or between chunks (`chunk_size` with `chunk_delay_ms`),
up to 1000 ms each. Use it for firmware and bootloaders that drop input sent back to back. The server refuses a write
whose pauses would add up to more than `limits.max_wait_secs`.

Input can go astray when you send it before the guest program that should read it is waiting. Right after a command
line, the shell may still hold the terminal in its own raw, no-echo mode. Input that arrives before the command starts
is then not echoed, and a Ctrl-D in it is read as data. Wait for the program's prompt with `wait_for`, or pause, before
you send its input.

## Wait for conditions

`wait_for` waits until the first of up to 16 conditions holds on a VM, and returns which one. When several hold at
once, the lowest index wins.

### Conditions

| Condition (`kind`) | Holds when | Notes |
| -- | -- | -- |
| `console` | The console session's output matches a regular expression. | Rust `regex` syntax. Escape sequences are stripped by default. |
| `agent` | The guest agent answers. |  |
| `command` | A command run through the guest agent exits 0. | Not in read-only mode. Runs with `exec`'s default shell. |
| `job_done` | A job from `job_start` has ended. | Works in read-only mode. |
| `job_output` | A job's output from `since` matches a regular expression. | Works in read-only mode. |
| `screen_settled` | The screen has stopped changing. | Not in read-only mode. See [Screen conditions](screen-and-input.md#screen-conditions). |
| `screen_text` | OCR of the screen or a region matches a regular expression. | Not in read-only mode. Needs the OCR models. |
| `transfer_done` | A background copy has ended. | Must be the only condition. Takes no screenshot, and needs no `vm`. |
| `event` | A record of one of the given `kinds` lands in the VM's event log. | Works on a VM in any state. |

A `command` condition runs again after a non-zero exit. It may also run again when a slow agent's reply to the start is
lost, and the server never kills it.

On Windows a `command` runs in PowerShell. Its exit code is the one passed to `exit`. It is 1 after an uncaught error
or when the last command is a failing native program or cmdlet, and 0 otherwise. `$false` is not a failure, so a bare
`Test-Path` exits 0 either way. Write `exit [int](-not (Test-Path C:\ready))` instead.

A `transfer_done` condition reports how a copy that replied with a transfer ID ended. The result carries the copy's own
reply as `text`, or its failure as `error`. It answers even after the VM stopped. The transfer ID finds the copy, so
`vm` may be left out; a `vm` that is given must be the copy's VM, by name or UUID, or for a template import the
template's name. [File transfer](file-transfer.md#background-copies) describes background copies.

An `event` condition without `since` counts only records that arrive after the call began. Pass `next` from
`vm_events` as `since` when an event could land between two calls. The server checks event conditions before it checks
for a stopped VM, so a crash wins over the stop.

### Timing and results

`limits.max_wait_secs` caps every wait. Its default stays below the 60 seconds at which some MCP clients cut a call off.
A wait returns within its timeout plus 2 seconds.

A wait ends with one of three results:

- `matched`, with the condition's index and the matched text.
- `closed`, when the VM stops or restarts, or the console session ends.
- `timed_out`, with a resume point per console, `job_output` and event condition. Pass it back as `since`, with
  `generation` for a console, and the next call still finds output that arrived in between. The result also gives each
  `command`'s running PID, and each `screen_text` condition's last OCR text, so you can loosen a pattern that missed.

### Console conditions and the wait cursor

A console condition without `since` starts where the last `console_write` began, so write first, then wait. A match
moves that starting point past the match.

On a console the server captured from boot, the starting point is offset 0 until the first write. A wait then also sees
a prompt printed before the call. A wait never changes what `console_read` returns.
