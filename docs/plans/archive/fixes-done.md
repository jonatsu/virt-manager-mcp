# Closed fixes

The fixes and defects closed so far, by number, so that the commits and documents that cite one still find what it was.
Open work is in [`TODO.md`](../../../TODO.md), whose entries carry titles rather than numbers, and the direction is in
the [roadmap](../../../ROADMAP.md). Older commits and the changelog call fixes follow-ups.

## Fixes

- **01: A stale console session can be replaced.** `force: true` replaces this server's own session too, and a
  session whose reader has stopped counts as closed. `console-reopen.json` shows it.
- **02: The README says file writes need `guest-exec`.** On Linux guests, `write_file` and `copy_to_vm` run
  `test`, `chmod` and `rm` through it.
- **03: An overwrite with `mode` no longer truncates first.** An existing file gets its mode before it is opened,
  so a failed `chmod` leaves it intact.
- **04: Unit tests cover `write_from`'s ordering.** A scripted guest behind the `Channel` trait shows that a failed
  `chmod` never opens an existing file, and that a new file gets its mode before any data or is removed unwritten.
- **05: `console_read` with `wait_ms: 0` right after `stop_vm` reports the console closed.** `stop_vm` waits up to
  2 s for the reader to record the stream's end, and records it itself otherwise.
  `console-closed-on-power-off.json` reads with `wait_ms: 0`.
- **06: The documents use the short, plain style.** This roadmap, the test-bed README and the research notes' own
  prose follow it, and the research notes keep their copied text. The disposable-VMs brainstorm draft was removed,
  because the design and the plan carry its decisions and this roadmap its parked ideas.
- **07: An expiry no longer hides a failed volume deletion.** The domain stays, the sweep exits non-zero, and the
  next sweep retries. Producing the failure needs root, so it is a manual check in `tests/testbed/cases.md`.
- **08: A refused `reset_vm` keeps the console open.** `reset_vm` closes the console only after every check has
  passed. `templates-reset-saved.json` and `templates-reset-uefi.json` show both sides.
- **09: Reset and expiry leave a disk outside `disk_pool` alone.** `templates-outside-disk.json` attaches a
  user-owned file, and its owner and checksum survive both. A reset reports such a disk as no pool volume.
- **10: A slow `console_open` no longer stalls every wait.** Opening and closing hold the sessions lock only to
  check and swap entries. A separate lock, which waits never take, runs opens one at a time.
- **11: An unterminated OSC sequence no longer hides the output after it.** CAN or SUB aborts an OSC sequence,
  and a newline, another escape sequence or 4 KiB of body ends it.
- **12: Console conditions share one stripped scan.** A poll strips its scan once, and each condition matches from
  its own start. A unit test checks that, from every start at a sequence boundary, this matches stripping the span
  alone. From a start inside a sequence, the sequence's tail no longer counts as text.
- **13: An expiry kept after a failed deletion keeps the boot disk.** The sweep deletes disks boot disk last and
  stops at the first failure. A disk attached after the failed one may already be gone.
- **14: The apparent console stall was a race in `owrt-pacing.json`.** The case wrote before the guest's shell
  left raw, no-echo mode, and the server delivered every byte. The case now waits, and `console_write`'s
  description and the README tell agents to wait for the prompt. Evidence:
  [`2026-11-10-owrt-pacing-stall.md`](../../research/2026-11-10-owrt-pacing-stall.md).
- **15: `exec` returns PowerShell errors on Windows as plain text.** `powershell.exe` 5.1 writes error records
  as CLIXML whenever it runs `-EncodedCommand`, whatever `-OutputFormat` says. An agent's command now runs through
  `-Command -OutputFormat Text` as a script block decoded from base64, which keeps the command line ASCII, and a
  last line keeps the exit status `-Command` gives. On `t-win11`, ten probe commands kept their exit codes, and
  `win-exec.json` checks a failing command's text ([run record](followups-run-2-implementation-plan.md)).
- **17: `exec` refuses `args` given with `command`.** It ran the command line without the arguments and reported
  no error, so `sha256sum` with `args` hashed empty input
  ([probe note](../../research/2026-11-11-transfer-probe.md)). It now refuses the combination before any guest call
  ([plan](transfer-followups-implementation-plan.md)).
- **18: `VIRTMANAGER_OCR_DOWNLOAD=1` downloads the OCR models.** While `display.ocr_models` is unset, the server
  downloads the models after startup, with `curl`, into `$XDG_DATA_HOME/virtmanager-mcp/ocr-models`. It runs in
  the background so that the client's handshake never waits for it, and a failure never stops the server.
  `screen_text` replies that the models are still downloading, or names the failure. The pinned sums are those of
  `scripts/fetch-ocr-models.sh`, which stays for offline hosts and a directory of the operator's choice, and a test
  keeps the two equal. `curl` avoids a TLS library in the dependency tree
  ([how-to](../../how-to/ocr-models.md)).
- **19: A Windows push unpacks into a staging directory that only `SYSTEM` and `Administrators` can write.**
  `tar.exe` unpacks through a junction, so a guest user who could add entries to `.vmm-<id>.d` could have made the
  push write anywhere. The push creates the directory with a protected access list, checks it, and gives the tree
  its inherited list back after the unpack
  ([probe note](../../research/2026-11-13-windows-followups-probe.md),
  [plan](transfer-followups-implementation-plan.md)). Fix 23 holds what stays open.
- **20: Windows directory transfers work with paths that are not ASCII.** Pushes to `C:\Windows\Temp\vmm-日本`
  and `vmm-été` already worked. Pulls from them failed, because the guest agent fails a `guest-exec` whose arguments
  are not ASCII, so such a pull now runs `tar.exe` from PowerShell. A pull of a tree holding a name outside the
  guest's ANSI code page fails with a message naming that cause
  ([probe note](../../research/2026-11-13-windows-followups-probe.md),
  [plan](transfer-followups-implementation-plan.md)).
- **21: A Windows push retries its cleanup after a timed-out unpack.** A timeout is now an error type of its own,
  and after a timed-out unpack or inherit step the cleanup tries again every second for up to 10 s, as the pull
  retries removing its archive ([plan](transfer-followups-implementation-plan.md)).
- **22: `exec` refuses text the Windows guest agent cannot pass.** The guest agent fails a `guest-exec` whose
  program path or arguments are not ASCII, and libvirt reports only `failed to parse JSON: invalid utf-8 string`
  ([probe note](../../research/2026-11-13-windows-followups-probe.md)). On `t-win11`, a non-ASCII `env` entry fails
  the same way, with `program` and with `command` alike. `exec` now refuses all three on Windows, before any
  `guest-exec`, and suggests `command`, which passes any text. `win-exec.json` checks both refusals and an `echo été`
  through `command`.
- **23: A guest user who may delete or rename entries in a Windows push's parent can no longer redirect it.**
  Such a user, the owner of `C:\Users\alice` for example, could replace the staging directory or the archive
  directory with a junction between two guest calls, and so make the push write elsewhere as `SYSTEM`. A push now
  writes its archive and unpacks it in `%SystemRoot%\Temp`, where no other user may delete or rename its entries.
  One `Place` step then runs a C# helper that PowerShell compiles with `Add-Type`: it opens each directory of the
  target's path without following reparse points, moves the tree into place, or copies it when the target is on
  another drive, gives it the parent's access list, and deletes a replaced tree, all on open handles
  ([design](../../design/windows-push-staging.md),
  [plan and run record](windows-push-staging-implementation-plan.md)). Refusing such parents would have
  blocked pushes into a user's own folders. `win-push-place.json` and `win-push-volume.json` cover user-owned parents,
  junctions and a second volume.
- **24: The Windows transfer scripts write their error text as UTF-8.** Every script in `src/winsteps/` that
  writes to stderr does so through a UTF-8 writer with `AutoFlush`, as `pull-pack.ps1` did, so a non-ASCII path in
  a message arrives intact. `pull-prepare.ps1` writes no error text. `win-transfer.json` checks one such message
  under code page 437 ([run record](followups-run-2-implementation-plan.md)).
- **25: A Windows push's archive no longer inherits its parent's access list.** The guest agent wrote
  `.vmm-<id>.tar` beside the target before the staging directory existed. Under `C:\Users\Public`, files that
  `SYSTEM` creates inherit `INTERACTIVE:(M,DC)`, so an interactive user could rewrite the archive before `tar.exe`
  unpacked it as `SYSTEM`. A probe on `t-win11` confirmed that list, and found that `tar.exe -x -o` keeps crafted
  symbolic-link, hard-link, `..` and absolute entries inside the staging directory
  ([probe note](../../research/2026-11-23-windows-archive-probe.md)); a rewritten archive could still change what the
  push delivers. The push now creates a second directory, `.vmm-<id>.a`, beside the target with `push-mkdir.ps1`,
  which grants access only to `SYSTEM` and `Administrators` and checks the result, and writes `push.tar` inside it;
  the cleanup removes it. `win-transfer.json` sees both access lists while a push to `C:\Users\Public` runs.
- **26: An agent installs a VM from scratch.** A recorded run installed CachyOS from its ISO through
  `create_vm`, the screen, mouse, keyboard and wait tools, and `set_cdrom`, then logged in to the installed desktop
  and ran a command there ([run record](../../research/2026-11-23-cachyos-install-from-scratch.md)). It needed
  `firmware: "bios"`; fixes 29 and 30 hold the gaps it found.
- **28: `job_stop` on Windows no longer fails when the tree is already going.** `taskkill /T /F` exits 255 when
  the root exits while it walks the tree, and 128 when the root is gone before it starts, which can leave a child
  running ([probe note](../../research/2026-11-23-taskkill-race-probe.md)). `stop.ps1` lists the tree first and, after
  a failed `taskkill`, ends what is left of the list itself; `job_stop` then reports the job ended and names the
  status.
- **29: `create_vm` can make a UEFI VM without Secure Boot.** libvirt picks the `secure-enrolled` firmware
  descriptor, so an unsigned installer such as CachyOS's was refused at boot
  ([run record](../../research/2026-11-23-cachyos-install-from-scratch.md)). `create_vm` and template entries take a
  `secure_boot` flag, true by default; false writes the `secure-boot` and `enrolled-keys` firmware features off
  and asks for a flash loader, because with the features alone libvirt picked the stateless `OVMF.amdsev.fd`.
  `create_vm` and the config refuse `secure_boot: false` with BIOS. `firmware-secure-boot.json` boots both kinds.
- **30: The tools refuse unknown arguments.** A `screenshot` given `x`, `y`, `width` and `height` instead of
  `region` returned the whole screen without an error, so an agent did not learn its mistake. Every tool's
  parameters now use `deny_unknown_fields`, so the error names the field and the published schemas declare
  `additionalProperties: false`; tools that take no arguments still ignore any they are sent. A unit test checks
  every listed tool's schema.
- **31: `templates-reset-saved.json` waits for the login prompt.** In the last full run of the second fixes run, the
  Enter sent to `t-u`'s serial console just after a refused reset got no answer within the case's 3 s
  `console_read` wait. The case now waits up to 30 s with `wait_for` for a `login:` printed after the Enter.
- **33: A cap on the memory of all the server's VMs together.** A Windows test VM needs 12 GiB, 6 vCPUs and an 80
  GiB disk, and the 30 GiB host also runs builds and has run out of memory before, so `max_vms` times `max_memory_mib`
  is a poor guard. `max_total_memory_mib` caps the memory of every VM the server created, checked at `create_vm`,
  `create_vm_from_template`, `start_vm` and `configure_vm`, and a refusal names the numbers. Once it lands, the live
  config sets `max_total_memory_mib = 16384`, `max_memory_mib = 12288`, `max_vcpus = 6`, `max_disk_gib = 80` and
  `max_vms = 2`: one Windows VM and one small Linux VM fit together, and two desktop VMs do not. `memory-cap.json`
  shows a second VM's start refused while the first runs, and allowed once it stops.
- **34: A console log that outlives its VM.** The console captured from boot lives in the server's memory, at most
  `limits.console_buffer_bytes` (256 KiB), and goes with `delete_vm`, so an agent that tears a VM down after a failed
  boot loses the log before anyone reads it. The server writes each run's console output to a file in
  `host_pull_dirs` as well, and the result of the boot names the file. Each file is named by VM and run, a later run
  never overwrites an earlier one, and a file stays until someone deletes it. The log goes to
  `console/<vm>/<UTC start>-g<generation>.log` in the first pull directory, up to `limits.console_log_bytes`, and
  `console-log.json` shows a boot's log still readable after `delete_vm`.
- **35: Windows guests with networking are proven.** A Windows 11 guest that `create_vm` installed on the `default`
  network, with virtio-win and an answer file merged into one driver ISO (`tests/testbed/win11/build-net-iso.sh`),
  showed its address in `vm_addresses`, accepted SSH from the host with a key, ran WSL 2 nested inside it, and
  reverted from a snapshot of the shut-off VM with its TPM still present
  ([probe note](../../research/2026-11-24-windows-network-probe.md)). `win-network.json` and a unit in `run-all.sh` keep
  the address and SSH checks on `t-win11net`, which stays shut off for the test bed.
- **40: VNC and RDP for VMs.** A desktop client such as DeskVNC must reach a VM during an OS install and after it.
  `create_vm` takes `display`: `"spice"` (default), `"vnc"` or `"both"`; VNC listens on 127.0.0.1 with an automatic
  port and no password, as SPICE already does, and `describe_vm` and `start_vm` report the port. `set_display` makes
  the same choice for a shut-off VM. libvirt on this host offers no RDP display, so RDP comes from the guest: the
  guest setup guide shows how to enable it in Windows through `exec` and in GNOME, and a test-bed check reaches port
  3389 at the address `vm_addresses` reports. Built after unit 9 of outcome 5 and released as 0.5.1.
- **38: The test bed runs beside owned VMs.** VMs that carry the server's owner element before a run, such as the kept
  `t-win11net` and other sessions' VMs, count toward `manage.max_vms`. `run-all.sh` names them at the start and runs
  each case from copies of its config and case file whose `max_vms` values are raised by their count, so the capped
  cases still check exact refusals; `memory-cap.json` is skipped while one of them runs. Refusing to start was the
  first plan, but it would block every run while other sessions keep VMs.
- **39: Delete keeps UEFI variables outside the pool.** `delete_vm` and expiry undefine with
  `VIR_DOMAIN_UNDEFINE_KEEP_NVRAM` when a VM's `<nvram>` names a file outside the pool directory, or no file, and the
  reply names it, as TPM state already worked. `uefi-vars-outside.json` deletes a UEFI VM whose variables file is in
  libvirt's own nvram directory.
- **42: A Windows guest uses every vCPU.** QEMU's default gave one socket per vCPU, and Windows client editions use at
  most two sockets. VMs the server creates now have `<topology sockets='1' cores='N' threads='1'/>` in `<cpu>`, and
  `configure_vm` rewrites a topology to match a new count, because libvirt refuses a maximum the topology does not
  multiply out to. A Windows 11 VM from a template with 4 vCPUs reported `NumberOfProcessors` 1 and
  `NumberOfLogicalProcessors` 4, and `cpu-topology.json` checks a Linux guest and `configure_vm`. VMs created before
  keep their definition, `reset_vm` included, until they are created again.
- **44: Making a template from a VM is called capturing.** The design first called it sealing, but sealing a Windows
  image means generalizing it with sysprep, which the server does not do, and "convert to template" in Proxmox and
  VMware implies the VM becomes the template. Capture, as in capturing a VM image, copies the VM and leaves it in place.
  The design, the plan and the code use it: `template_create` captures a VM, the owner element's mark is `capturing`,
  a captured template's origin is `captured` with a `capture_id`, and the module is `src/capture.rs`. Pair it with
  "template" in prose, because the screen tools also take screenshots.
- **45: The documentation is rewritten for a newcomer.** The audit in
  [`2026-11-30-docs-audit.md`](../../research/2026-11-30-docs-audit.md) found the docs accurate but hard for a newcomer
  to use. The goals, layout, README, landing files, changelog, example config and every user page are rewritten;
  `docs/limitations.md` is dissolved into the pages that own each subject, RDP has its own guide, and the test-bed
  README is split into running, cases and guests. The release tarball ships `docs/`. A subagent given only the docs
  reached both goal 3 tasks by guessing; the gaps it found are fixed, and what the rewrite left is fix 46.
- **49: A capture abandons its copy only at real limits.** The capture's estimate of the boot disk undercounted a
  fresh VM on a compressed template, and the copy was abandoned although it fit. The estimate still sets the start
  checks and the reservation, but the copy is abandoned only when it passes `disk_copy_limit` or the room left under
  `manage.max_template_gib`, checked once the copy has finished (`453b44b`, `018b3ec`).
- **50: The server aborts its libvirt streams before it exits.** libvirt before 12.8.0 deadlocks its main loop when a
  client closes with a stream still delivering events (upstream commit `9eb741a439`), and a test-bed run that ended
  mid-import froze libvirtd for the whole host. At stdin EOF, at the end of the HTTP transport and on SIGINT, SIGTERM
  or SIGHUP, the server now cancels imports and `disk_image` uploads, aborts their streams and the console streams,
  deletes what the cancelled copies made and waits up to 10 s (`f1f6b73`). `template-import-eof.json` closes the
  server mid-import on libvirt 12.0.0, and libvirtd keeps answering with no partial template left.
- **51: A panic during an import deletes its record and volume.** `virt`'s `Stream` panics on drop when freeing an
  unfinished stream fails, and the transfer caught such a panic without cleaning up, so the `building` record and the
  volume stayed and held the name. `run_steps` in `src/manage/import.rs` now catches a panic in the upload, deletes the
  disk volume by its name, which the import claimed while it was free, and then the record. A unit test with a panicking
  copy shows both deleted.
- **48: A template copy no longer blocks UEFI, TPM and `disk_image` creates.** libvirt refuses a pool rescan while a
  volume copy runs, and these creates rescanned only to find a leftover state file or disk. `check_no_leftover` in
  `src/manage.rs` now answers a busy pool from the file in the pool's directory, as the first start of a UEFI VM
  already did, through the shared `listed_after_rescan`. `template-capture-busy.json` makes a UEFI VM while a capture
  copies.
- **41: The server reloads its config on SIGUSR1.** A template added to `[manage.templates]` needed a restart, and
  behind an mcpproxy that refuses upstream restarts that meant restarting the whole proxy. `src/reload.rs` reloads the
  file on SIGUSR1 and applies only the templates, the `manage` caps, `on_crash` and the limits, as
  [`config-reload.md`](../../design/config-reload.md) decides; every grant needs a restart, and a file that fails
  its checks changes nothing. A live server given a new template, a lower `max_vms` and a longer `allowed_vms` listed
  the template in the same session, applied the cap and logged that `allowed_vms` needs a restart.

## Done before the outcomes

### Baseline

None of these items changes the server's behaviour.

1. **Done: a build and test gate.** `CLAUDE.md` lists the gate, and every commit passes it.
2. **Done: default rustfmt.** Upstream did not use default settings. The fork reformatted once, in a commit of its
   own, and `cargo fmt --check` passes.
3. **Done: a project `AGENTS.md`, with `CLAUDE.md` as a symlink to it.** It states the build gate, the guardrails a
   change must not weaken, and the rule that tests touch only test-bed VMs. It marks the two `examples/global-*.md`
   files as templates for the server's users.
4. **Done: the README matches the code.** It names the real template files and builds with `--locked`. A paragraph
   under the title names the fork, its upstream and this roadmap, in place of upstream's joke first line. To undo
   that, restore the first line from commit `f47d3c3`.
5. **Done: hygiene files.** `.editorconfig`, `.gitattributes`, `.pre-commit-config.yaml` and the hook configs come
   from the `repo-management` baseline, adapted to Rust. Node hooks use the host's Node.js, because nodeenv in
   pre-commit 4.7.0 crashed while choosing a download. Betterleaks stays on its stable `v1.10.0` rather than a
   release candidate. The Markdown formatters skip `docs/research/` and the `examples/global-*.md` templates.
6. **Done: GitHub settings and CI.** Issues are the inbox for outside reports, and accepted work moves into this
   roadmap. CI runs the build gate on stable, the tests on the minimum supported Rust version (1.94, which the OCR
   engine needs), the pre-commit hooks, and `cargo deny check advisories`.

### Defects

1. **Done: serial console reads appeared to stall.** The stream never stalled: `console_read` ignored `wait_ms` when
   bytes existed after `since`, so the trial's reads returned before the guest answered. A waiting read now waits for
   output no earlier read returned, then until the output pauses for 500 ms. `console-stall.json` shows a full login.
   Evidence: [`2026-11-09-console-read-wait.md`](../../research/2026-11-09-console-read-wait.md).
2. **Done: `console_read` reports a console closed by a power-off.** A forced `stop_vm` deleted the session, so the
   next read said "no console open". `stop_vm` now keeps the session, and its reader records the stream's end. In
   `console-closed-on-power-off.json`, a guest power-off and a forced `stop_vm` both read as closed.
3. **Done: `write_file` no longer creates world-writable files.** The guest agent creates files with mode 666. On
   Linux guests, a new file now gets mode 644, or the optional octal `mode`, before any data is written. An existing
   file keeps its mode unless `mode` is given. New files from `copy_to_vm` get 644 too. `write-file-mode.json` shows
   it.
4. **Dropped: `start_vm` on a running VM does wait for the guest agent.** The trial's guest had no agent.
   `start-vm-waits-for-agent.json` restarts the agent after 20 s, and `start_vm` waits for it.
