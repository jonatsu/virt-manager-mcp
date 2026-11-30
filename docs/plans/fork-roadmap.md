# Fork roadmap

This fork, `jonatsu/virt-manager-mcp`, adapts
[`KubeRl/MCP-Server-For-VirtManager-AI`](https://github.com/KubeRl/MCP-Server-For-VirtManager-AI) so that AI
agents can manage and control VMs on a libvirt host. It branched from upstream commit `f47d3c3` and takes no upstream
change by default, only a good feature case by case. The project's purpose, goals, constraints, success signals and
scope are in the [project goals](../goals.md). The evidence behind the plan is
in [`2026-11-09-vm-management-mcp-evaluation.md`](../research/2026-11-09-vm-management-mcp-evaluation.md), and the
test bed is in [`tests/testbed/`](../../tests/testbed/README.md).

The roadmap holds two kinds of item. An outcome is a planned feature, named by what it lets an agent do, and needs an
approved design before it is built. A fix is a smaller item: a defect or gap found in use or in review. Each item keeps
its number as an ID that commits and documents cite; older commits and the changelog call fixes follow-ups. An item is
done when its evidence holds.

```mermaid
flowchart LR
  B[Baseline and defects: done] --> O1[1. Clean VM in seconds: done]
  O1 --> O2[2. Reliable interaction: done]
  O2 --> O3[3. Code and results in and out: done]
  O3 --> O4[4. Seeing what happened: done]
  O4 --> O5[5. Custom templates and images]
  O5 --> O6[6. Several VMs together]
  O6 --> O7[7. Operator trust and control]
  O1 -. builds on .-> O5
  O5 -. builds on .-> O6
  B --> A[Tool annotations: done]
  B --> IT[Integration tests: done]
```

## Up next

Work runs in this order, top to bottom.

1. **Build units 16 to 26 of custom templates and images (outcome 5).** Units 1 to 9 shipped in 0.5.0 and 0.5.1, and
   units 10 to 15 are committed as 0.6.0, which waits for its push and tag. Its
   [plan](custom-templates-implementation-plan.md) ships units 9 and 16 to 21 as its next release, and 22 to 26 last.
2. **Design several VMs together (outcome 6).** The design settles the open question under Outcomes.

### Waiting

Every other open item, grouped by what it waits on:

- On a change outside the project: the Windows agent restart (fix 16) waits on a newer `virtio-win`, and the `chrono`
  advisory (fix 27) on `rmcp` and `schemars`.
- On a short design: host devices (fix 36), and snapshots that protect any granted VM (fix 43), after outcome 5.
- On a trigger: the event worker's gaps (fix 32) land with its next change, and the ISO import (fix 37) when an agent
  without a shell needs it.
- On a decision to schedule them: reloading the config without a restart (fix 41), the documentation the rewrite
  left (fix 46) and the two test-bed cases that fail now and then (fix 47).
- On their turn: outcome 7, operator trust and control, after outcome 6.

## Outcomes

1. **Done: a clean VM in seconds, not minutes.** `create_vm_from_template` gives an agent a disposable VM from an
   operator-prepared template: a qcow2 overlay with a NoCloud seed. Its guest agent answered 11.9 s after the call on
   the test bed. `reset_vm` returns a VM to its template's state, and VMs with a lifetime expire through a sweep.
   `scripts/make-template.sh` builds a Debian 13 template. Design:
   [`disposable-vms-design.md`](disposable-vms-design.md). Evidence:
   [`disposable-vms-implementation-plan.md`](archive/disposable-vms-implementation-plan.md), whose execution record
   holds each unit's commits, test-bed results and reviews, and
   [`2026-11-10-fatfs-seed-boot.md`](../research/2026-11-10-fatfs-seed-boot.md).
2. **Done: reliable interaction with a live guest.** An agent knows when a guest is ready and does not lose input, with
   or without a guest agent: installers, bootloaders, kernels, Windows and appliances. `wait_for` waits on console
   text, screen text, a settled screen, the guest agent, a command or a job. The server also has the mouse, region
   screenshots, paced console input, and background jobs on Linux and Windows. Design:
   [`live-interaction-design.md`](live-interaction-design.md). It was built in three runs, and each plan's execution
   record holds the commits, test-bed results and reviews:
   - [run 1](archive/live-interaction-run-1-implementation-plan.md): console, guest-agent, command and job waits, paced
     `console_write`, and Linux jobs, with the OpenWrt guest `t-owrt`;
   - [run 2](archive/live-interaction-run-2-implementation-plan.md): screen waits through `ocrs` 0.14, region
     screenshots and the `mouse` tool, with the guests `t-inst` and `t-win`;
   - [run 3](archive/live-interaction-run-3-implementation-plan.md): Windows jobs, started through WMI and run as
     `SYSTEM`, and the command and job conditions on Windows, with the Windows 11 guest `t-win11`
     ([probe note](../research/2026-11-11-windows-jobs-probe.md)).
3. **Done: moving code and results in and out.** An agent pushes a checkout in and pulls artifacts or logs back
   without passing them through its context, and reaches services in the guest at its address. Design:
   [`guest-transfer-design.md`](guest-transfer-design.md), accepted. It covers pulling files and directories into
   operator-set pull directories, pushing directories, background copies, and `vm_addresses`, in two runs. Port
   forwarding is left to outcomes 6 and 7, where the host cannot route to a guest.
   - Done: [run 1](archive/guest-transfer-run-1-implementation-plan.md) built `copy_from_vm`, `copy_dir_to_vm`,
     `copy_dir_from_vm`, background copies with `transfer_done`, and `vm_addresses`, for Linux guests. On `t-win11`
     the file tools work, and `vm_addresses` returns an empty list because that guest has no network interface. Its
     execution record holds the commits, test-bed results and reviews.
   - Done: [run 2](archive/guest-transfer-run-2-implementation-plan.md) built `copy_dir_to_vm` and `copy_dir_from_vm`
     for Windows guests through the guest's own `tar.exe`, tested on `t-win11`
     ([probe note](../research/2026-11-12-windows-tar-probe.md)). Its execution record holds the commits, test-bed
     results and reviews.
4. **Done: seeing what happened.** When something fails in the guest, an agent can find out why. A VM this server
   boots has its console captured from the first byte, and each VM keeps one earlier run's output. `vm_events` lists
   starts, stops, crashes, reboots and similar events with what caused each, a reply that names the VM announces one
   that happened outside any tool call, and `wait_for` can wait on them. `vm_stats` reports CPU, memory, disk, network
   and filesystem use. Created VMs get a panic device, balloon statistics and the crash action `manage.on_crash`.
   Design: [`seeing-what-happened-design.md`](seeing-what-happened-design.md). Its
   [plan](archive/seeing-what-happened-implementation-plan.md)'s execution record holds each unit's commits, test-bed
   results and reviews, with the [crash and events probe](../research/2026-11-23-crash-and-events-probe.md).
5. **Custom templates and images.** An agent tests images built anywhere, such as installer ISOs and disk images from
   a Nix build, and keeps a prepared VM as a template: a fully updated Windows 11 with WSL, or a desktop to compare
   settings against. A template is a VM's disk together with its UEFI variables, so a Secure Boot certificate update
   carries into every VM made from it and survives `reset_vm`. Behind `manage.agent_templates`, agents capture a
   shut-off VM the server created as a template or import a disk image from `host_share_dirs`, and delete the
   templates agents made. `create_vm` boots a built image with `disk_image` and takes `extra_isos`; `secure_boot` gains
   a setup mode with no keys enrolled, for enrolling one's own keys; snapshots of a shut-off UEFI VM keep its variables;
   and a VM may hibernate. It takes in the parked idea of agents promoting a VM to a template. Design:
   [`custom-templates-design.md`](custom-templates-design.md), accepted. Plan:
   [`custom-templates-implementation-plan.md`](custom-templates-implementation-plan.md), approved; units 1 to 9
   are built and released in 0.5.0 and 0.5.1, and units 10 to 26 remain.
6. **Several VMs together.** An agent can test small networks, such as a client and a server, including mDNS between
   guests. It builds on outcomes 1 and 5. The server creates and deletes networks of its own, owned and capped like
   VMs, limited to a configured name prefix and address range, as NAT or isolated networks with multicast between
   guests; only networks listed in `manage.networks` are usable today. Guests on one network reach each other, and
   mDNS on UDP port 5353 is the multicast case its checks test.
7. **Operator trust and control.** An operator can let agents run with less supervision. This covers an audit log of
   mutating calls (following `akarasulu/nested-mcp-server`), network policies for each VM, scoping per session, and
   tested `qemu:///session` support. The survey rates session scope as the strongest guardrail, because VMs there
   cannot reach the system VMs at all. Session mode runs as a second server beside the `qemu:///system` one, which
   stays the main mode: the Windows and Nix tests need guests the host reaches by address and multicast between
   guests, and on this host passt gave a Windows guest no address and AppArmor kept libvirt from stopping it, while
   user-mode networking broke a nixos-anywhere install after its kexec. `uri` is already a config key, but untested.
   Done ahead of the rest: `max_vms` holds across every server process of one account through a lock file, and
   `manage-lock.json` shows a create waiting on another process.

Two items stand outside the outcomes:

- **Done: MCP tool annotations.** Every tool sets `readOnlyHint`, `destructiveHint` and `idempotentHint`, so clients
  can gate destructive tools apart from reads. Tools that send input to the guest count as destructive, and so does
  `wait_for`, whose command condition runs a shell command. Tools that replace state, such as `set_cdrom`, count as
  destructive too. A unit test checks every tool's hints and the tools that read-only mode hides.
- **Done: integration tests against real libvirt.** Every test-bed case carries expectations that
  `mcp_call.py --check` enforces. `tests/testbed/run-all.sh` runs every case, and skips cleanly without the test bed.
  Only the root-only expiry check stays manual.

Open question for the designs: should outcome 6 bring its own network policy, or wait for outcome 7?

Parked ideas, which no outcome includes yet:

- **The server builds templates from a cloud image URL and checksum.** It means trusting outside images, and the first
  boot needs network access.
- **PCI device passthrough.** Fix 36 covers serial and USB devices only.
- **Remote libvirt hosts, such as `qemu+ssh://`.** The goals leave them out until an outcome takes them up, because
  host share and pull directories assume the server runs on the VM host, so file transfer needs a redesign first.
  [DeskVNC](https://github.com/psmux/DeskVNC) already reaches displays over SSH tunnels.

[DeskVNC](https://github.com/psmux/DeskVNC), an open-source Rust VNC client with MCP support, has served as the
display client for these VMs. Read its implementation before designing display, input or remote-host work, rather than
inventing those parts from scratch. Read it from a local clone under `.scratch/`, not through the GitHub API, and pin
the commit the design cites. Two notes record what it does at commit `a7176e6`:
[display, input and RDP](../research/2026-11-30-deskvnc-display-and-input.md) and
[SSH tunnels](../research/2026-11-30-deskvnc-ssh-tunnels.md). Its SSH crates link `russh`, which is Apache-2.0 only and
cannot join a GPL-2.0-only build; its own crates are MIT OR Apache-2.0, so the MIT option applies to them.

## Fixes

### Open fixes

- **16: A restart of `QEMU-GA` can leave a Windows guest's agent unreachable.** With `virtio-win` 0.1.302, 4 of about 22
  restarts left libvirt reporting the channel disconnected until a power cycle
  ([probe note](../research/2026-11-11-windows-jobs-probe.md)). Retry with a newer `virtio-win`, and report it
  upstream if it persists. `win-jobs-restart.json` reproduces it.
- **27: `deny.toml` ignores the unmaintained-`chrono` advisory.** RUSTSEC-2026-0543 marks `chrono` unmaintained, and
  `rmcp` 3.9.0 and `schemars` 1.2.3 depend on it; this crate does not use it. Once neither depends on `chrono`,
  remove the entry, and `cargo deny check advisories` must still pass.
- **32: The event worker has three narrow gaps.** The final code review of outcome 4 approved the worker and found them,
  each optional. First, a batch the worker has taken is not yet in flight for a few microseconds, so a reconnect from
  a tool call in that window records a `during_gap` stop beside the real one. Second, a VM that libvirt reports as
  not found is cached as hidden, and only its `undefined` event clears that entry; when that event is lost to a queue
  overflow or a reconnect, a VM defined again under the same UUID and name records nothing until the server
  restarts. Third, no test covers a waiting event from an earlier pass followed by its VM's undefine. The fixes are
  to publish the batch as in flight under the queue's lock, to drop a not-found event without caching it, and to add
  the test. They land with the next change to `src/events/worker.rs`, after the 0.3.0 release.
- **36: Host devices for VMs.** An agent testing hardware needs a USB-to-serial adapter or a whole USB device in a
  guest. The operator names each allowed device under `[manage.devices.<name>]`, either `serial` (a host serial
  device path such as `/dev/serial/by-id/…`, shown to the guest as a serial port and attached while the VM is shut
  off) or `usb` (vendor, product and an optional serial number, resolved to the device's bus address at each attach).
  `list_devices`, `attach_device` and `detach_device` act on owned VMs with `manage.reconfigure`; one VM holds a
  device at a time across the host; templates never carry devices. It needs a short design and a USB-to-serial
  adapter and a spare USB device on the test bed. PCI passthrough stays a parked idea.
- **37: Importing an ISO for agents without a shell.** libvirt gives an ISO to `libvirt-qemu:kvm` at first use and keeps
  it, so it cannot be overwritten, but the owner of the ISO directory can delete it and copy the new file under the
  same name once no VM holds it in a CD-ROM; the how-to guide says so. An agent that reaches the host only through
  MCP has no way to do that, and a tool that copies an ISO from `host_share_dirs` into an ISO directory would give it
  one. Low priority.
- **41: A config change needs the whole proxy restarted.** The server reads its config only at start, so a template
  added to `[manage.templates]` stays hidden from `list_templates` until the process restarts. Behind an mcpproxy
  started with `--disable-management`, `mcpproxy upstream restart` is refused, and the only way to restart the
  server is to restart the proxy, which drops every other server's tools for every session. This happened on
  2026-11-30 while the dotfiles repository added its Windows test-bed template. Let the server pick up a config
  change without a restart, such as on `SIGHUP` or a changed modification time, at least for templates and limits,
  and name in the log what it applied and what still needs a restart.
- **43: Snapshots that protect any granted VM.** The goals prefer recovery, such as snapshots, over refusal, but the
  snapshot tools fall short of that in four ways. A running UEFI VM cannot be snapshotted on this host, because its
  OVMF has no qcow2 variables variant. Only internal qcow2 snapshots exist, so an existing VM with a raw disk has
  none. An existing VM keeps its UEFI variables in libvirt's root-owned directory, so its snapshots leave them out
  (see fix 39). And nothing snapshots a granted existing VM before an operation that cannot be undone. External
  snapshots would cover the first two; an automatic snapshot before such an operation, when `manage.snapshots` is
  on, covers the last. Needs a short design after outcome 5. Done when a running UEFI VM and a raw-disk VM can each
  be snapshotted and reverted on the test bed.
- **46: Documentation left after the rewrite.** The rewrite under fix 45 left several small items.
  `tests/testbed/cases.md` needs a one-line purpose per case and shorter cells, with failed attempts, version pins
  and dated stamps moved to `docs/research/`. `docs/reference/tools.md` may get a generated page of each tool's
  parameters, which today live only in the tool schemas. `virtmanager-mcp sweep` needs an operations page with a
  systemd timer unit. `docs/how-to/connect-an-mcp-client.md` should name the MCP clients the project has exercised,
  and the Windows limit on non-English text needs its end condition, or a note that nothing is planned. `AGENTS.md`
  should point at `tests/testbed/guests.md`, which lists the guests kept between runs, rather than the test-bed
  README. Last, the reader test runs again on the fixed text, and a person tries it. Done when each item is done or
  recorded as declined.
- **47: Two test-bed cases fail now and then.** In one full run, `diag-crash-preserve` read the console before the
  `Kernel panic - not syncing` line reached it, and `win-transfer`'s copy into a path held by a file failed with
  `unpacking the archive in the guest failed: exit status 1` instead of the reply that names the file. Both passed on
  the rerun. The first is likely a race between the crash event and the console capture; the second is a reply that
  depends on timing, which an agent would see too. Done when each cause is found and fixed, or the case waits for the
  text it needs, and five full runs pass both.

### Done fixes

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
  [`2026-11-10-owrt-pacing-stall.md`](../research/2026-11-10-owrt-pacing-stall.md).
- **15: `exec` returns PowerShell errors on Windows as plain text.** `powershell.exe` 5.1 writes error records
  as CLIXML whenever it runs `-EncodedCommand`, whatever `-OutputFormat` says. An agent's command now runs through
  `-Command -OutputFormat Text` as a script block decoded from base64, which keeps the command line ASCII, and a
  last line keeps the exit status `-Command` gives. On `t-win11`, ten probe commands kept their exit codes, and
  `win-exec.json` checks a failing command's text ([run record](archive/followups-run-2-implementation-plan.md)).
- **17: `exec` refuses `args` given with `command`.** It ran the command line without the arguments and reported
  no error, so `sha256sum` with `args` hashed empty input
  ([probe note](../research/2026-11-11-transfer-probe.md)). It now refuses the combination before any guest call
  ([plan](archive/transfer-followups-implementation-plan.md)).
- **18: `VIRTMANAGER_OCR_DOWNLOAD=1` downloads the OCR models.** While `display.ocr_models` is unset, the server
  downloads the models after startup, with `curl`, into `$XDG_DATA_HOME/virtmanager-mcp/ocr-models`. It runs in
  the background so that the client's handshake never waits for it, and a failure never stops the server.
  `screen_text` replies that the models are still downloading, or names the failure. The pinned sums are those of
  `scripts/fetch-ocr-models.sh`, which stays for offline hosts and a directory of the operator's choice, and a test
  keeps the two equal. `curl` avoids a TLS library in the dependency tree
  ([how-to](../how-to/ocr-models.md)).
- **19: A Windows push unpacks into a staging directory that only `SYSTEM` and `Administrators` can write.**
  `tar.exe` unpacks through a junction, so a guest user who could add entries to `.vmm-<id>.d` could have made the
  push write anywhere. The push creates the directory with a protected access list, checks it, and gives the tree
  its inherited list back after the unpack
  ([probe note](../research/2026-11-13-windows-followups-probe.md),
  [plan](archive/transfer-followups-implementation-plan.md)). Fix 23 holds what stays open.
- **20: Windows directory transfers work with paths that are not ASCII.** Pushes to `C:\Windows\Temp\vmm-日本`
  and `vmm-été` already worked. Pulls from them failed, because the guest agent fails a `guest-exec` whose arguments
  are not ASCII, so such a pull now runs `tar.exe` from PowerShell. A pull of a tree holding a name outside the
  guest's ANSI code page fails with a message naming that cause
  ([probe note](../research/2026-11-13-windows-followups-probe.md),
  [plan](archive/transfer-followups-implementation-plan.md)).
- **21: A Windows push retries its cleanup after a timed-out unpack.** A timeout is now an error type of its own,
  and after a timed-out unpack or inherit step the cleanup tries again every second for up to 10 s, as the pull
  retries removing its archive ([plan](archive/transfer-followups-implementation-plan.md)).
- **22: `exec` refuses text the Windows guest agent cannot pass.** The guest agent fails a `guest-exec` whose
  program path or arguments are not ASCII, and libvirt reports only `failed to parse JSON: invalid utf-8 string`
  ([probe note](../research/2026-11-13-windows-followups-probe.md)). On `t-win11`, a non-ASCII `env` entry fails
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
  ([design](windows-push-staging-design.md),
  [plan and run record](archive/windows-push-staging-implementation-plan.md)). Refusing such parents would have
  blocked pushes into a user's own folders. `win-push-place.json` and `win-push-volume.json` cover user-owned parents,
  junctions and a second volume.
- **24: The Windows transfer scripts write their error text as UTF-8.** Every script in `src/winsteps/` that
  writes to stderr does so through a UTF-8 writer with `AutoFlush`, as `pull-pack.ps1` did, so a non-ASCII path in
  a message arrives intact. `pull-prepare.ps1` writes no error text. `win-transfer.json` checks one such message
  under code page 437 ([run record](archive/followups-run-2-implementation-plan.md)).
- **25: A Windows push's archive no longer inherits its parent's access list.** The guest agent wrote
  `.vmm-<id>.tar` beside the target before the staging directory existed. Under `C:\Users\Public`, files that
  `SYSTEM` creates inherit `INTERACTIVE:(M,DC)`, so an interactive user could rewrite the archive before `tar.exe`
  unpacked it as `SYSTEM`. A probe on `t-win11` confirmed that list, and found that `tar.exe -x -o` keeps crafted
  symbolic-link, hard-link, `..` and absolute entries inside the staging directory
  ([probe note](../research/2026-11-23-windows-archive-probe.md)); a rewritten archive could still change what the
  push delivers. The push now creates a second directory, `.vmm-<id>.a`, beside the target with `push-mkdir.ps1`,
  which grants access only to `SYSTEM` and `Administrators` and checks the result, and writes `push.tar` inside it;
  the cleanup removes it. `win-transfer.json` sees both access lists while a push to `C:\Users\Public` runs.
- **26: An agent installs a VM from scratch.** A recorded run installed CachyOS from its ISO through
  `create_vm`, the screen, mouse, keyboard and wait tools, and `set_cdrom`, then logged in to the installed desktop
  and ran a command there ([run record](../research/2026-11-23-cachyos-install-from-scratch.md)). It needed
  `firmware: "bios"`; fixes 29 and 30 hold the gaps it found.
- **28: `job_stop` on Windows no longer fails when the tree is already going.** `taskkill /T /F` exits 255 when
  the root exits while it walks the tree, and 128 when the root is gone before it starts, which can leave a child
  running ([probe note](../research/2026-11-23-taskkill-race-probe.md)). `stop.ps1` lists the tree first and, after
  a failed `taskkill`, ends what is left of the list itself; `job_stop` then reports the job ended and names the
  status.
- **29: `create_vm` can make a UEFI VM without Secure Boot.** libvirt picks the `secure-enrolled` firmware
  descriptor, so an unsigned installer such as CachyOS's was refused at boot
  ([run record](../research/2026-11-23-cachyos-install-from-scratch.md)). `create_vm` and template entries take a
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
  ([probe note](../research/2026-11-24-windows-network-probe.md)). `win-network.json` and a unit in `run-all.sh` keep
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
  [`2026-11-30-docs-audit.md`](../research/2026-11-30-docs-audit.md) found the docs accurate but hard for a newcomer
  to use. The goals, layout, README, landing files, changelog, example config and every user page are rewritten;
  `docs/limitations.md` is dissolved into the pages that own each subject, RDP has its own guide, and the test-bed
  README is split into running, cases and guests. The release tarball ships `docs/`. A subagent given only the docs
  reached both goal 3 tasks by guessing; the gaps it found are fixed, and what the rewrite left is fix 46.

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
   Evidence: [`2026-11-09-console-read-wait.md`](../research/2026-11-09-console-read-wait.md).
2. **Done: `console_read` reports a console closed by a power-off.** A forced `stop_vm` deleted the session, so the
   next read said "no console open". `stop_vm` now keeps the session, and its reader records the stream's end. In
   `console-closed-on-power-off.json`, a guest power-off and a forced `stop_vm` both read as closed.
3. **Done: `write_file` no longer creates world-writable files.** The guest agent creates files with mode 666. On
   Linux guests, a new file now gets mode 644, or the optional octal `mode`, before any data is written. An existing
   file keeps its mode unless `mode` is given. New files from `copy_to_vm` get 644 too. `write-file-mode.json` shows
   it.
4. **Dropped: `start_vm` on a running VM does wait for the guest agent.** The trial's guest had no agent.
   `start-vm-waits-for-agent.json` restarts the agent after 20 s, and `start_vm` waits for it.
