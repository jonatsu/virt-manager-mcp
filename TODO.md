# TODO

Open work on this repository. Ready holds the work that can start now, in the order I take it up. Waiting holds the work
that waits on something else, such as an outside release, another change or a need, and each entry names what. An
entry leaves in the commit that closes it, and the CHANGELOG or the document the work changed keeps what a later reader
needs. The [roadmap](ROADMAP.md) lists the features, and
[`docs/plans/archive/fixes-done.md`](docs/plans/archive/fixes-done.md) lists the numbered fixes that older commits cite.

## Ready

- **Design several VMs together.** An agent can test small networks, such as a client and a server, including mDNS
  between guests. It builds on disposable VMs and custom templates. The server creates and deletes networks of its own,
  owned and capped like VMs, limited to a configured name prefix and address range, as NAT or isolated networks with
  multicast between guests. Today only networks listed in `manage.networks` are usable. Guests on one network reach
  each other, and mDNS on UDP port 5353 is the multicast case its checks test. The design settles whether this feature
  brings its own network policy or leaves it to operator trust and control. Done when the design is approved.

- **Restructure the documentation readers find hard to use.** A review against the documentation and plain-language
  skills found the facts it checked accurate, but these pages hard to look things up in or follow:

  - `docs/reference/vm-management.md`, about 10,000 words, has no index and no heading per tool. Split it into VM
    management, templates, and snapshots, each opening with an index and giving every tool a heading with what it does,
    what it needs, inputs and defaults, output, refusals and an example, as `file-transfer.md` does. The section on a
    server that exits during a copy and "Sharing between sessions" move to `configuration.md`. Keep each operation's
    refusals and the state a failure leaves; reservations, lock buckets and journal order move to the designs.
  - `console-and-waits.md`, `jobs.md` and `screen-and-input.md` give no tool its own heading. `tools.md` should state
    once where defaults and limits live, and its "Details of single tools" covers five tools. The firmware-mode recipe
    and the TPM host setup in `vm-management.md` become how-to guides.
  - In `docs/how-to/`, the pool and `[manage]` basics move into one guide that the ISO and template guides start from.
    The template key table and the template volume contract move from `create-a-template-by-hand.md` to the reference,
    and `ocr-models.md` drops its internals.
  - `tests/testbed/cases.md` gets area headings and the columns case or group, files, config and guest, a one-sentence
    purpose, and needs or skipped when. Timings, version pins and past attempts move to `docs/research/`, and
    `guests.md` names the `virtio-win` pin once and puts the Windows build steps in order.
  - Each concept gets one word: console generation and disk generation, template record and firmware record, frame
    and VM capture. The README and `docs/concepts.md` explain storage pool, guest agent, qcow2 and overlay where a
    reader first meets them. Sentences and paragraphs keep the length limits, which about 130 of the 470 sentences in
    `vm-management.md` exceed.
  - Smaller items: a generated page of each tool's parameters, an operations page for `virtmanager-mcp sweep` with a
    systemd timer unit, the MCP clients the project has exercised in `connect-an-mcp-client.md`, an end condition for
    the Windows limit on non-English text, and an `AGENTS.md` pointer to `tests/testbed/guests.md`.

  Done when each item is done or recorded as declined, and a subagent holding only the docs follows the README quick
  start and finds where `snapshot_revert` refuses.

- **Some tests fail now and then.** In one full run, `diag-crash-preserve` read the console before the
  `Kernel panic - not syncing` line reached it, and `win-transfer`'s copy into a path held by a file failed with
  `unpacking the archive in the guest failed: exit status 1` instead of the reply that names the file. Both passed on
  the rerun. The first is likely a race between the crash event and the console capture; the second is a reply that
  depends on timing, which an agent would see too. The unit test
  `dirpull::tests::an_archive_that_finished_over_the_cap_is_never_sent` failed once in a `cargo test` run during the
  custom templates build and passed in every run after; its cause is unknown. A full run on commit `2192d66` added two
  cases that passed in the two runs before it. In `diag-attribution` the guest began the reboot that
  `systemd-run --on-active=1 systemctl reboot` asked for more than 30 s late, so the wait for the guest agent matched
  the old boot. In `display-saved` the `set_display` refusal passed, but `virsh dominfo t-dpw` no longer reported the
  managed-save image afterwards; `set_display` refuses before it writes anything, and only `reset_vm` removes such an
  image, so the cause lies outside the server. Done when each cause is found and fixed, or the case waits for the
  state it needs, five full test-bed runs pass every case named here, and the unit test passes in a loop of runs.

- **Snapshots that protect any granted VM.** The goals prefer recovery, such as snapshots, over refusal, but the
  snapshot tools fall short of that in four ways. A running UEFI VM cannot be snapshotted on this host, because its
  OVMF has no qcow2 variables variant. Only internal qcow2 snapshots exist, so an existing VM with a raw disk has
  none. An existing VM keeps its UEFI variables in libvirt's root-owned directory, so its snapshots leave them out.
  And nothing snapshots a granted existing VM before an operation that cannot be undone. External snapshots would
  cover the first two; an automatic snapshot before such an operation, when `manage.snapshots` is on, covers the last.
  Needs a short design. Done when a running UEFI VM and a raw-disk VM can each be snapshotted and reverted on the test
  bed.

- **Host devices for VMs.** An agent testing hardware needs a USB-to-serial adapter or a whole USB device in a guest.
  The operator names each allowed device under `[manage.devices.<name>]`, either `serial` (a host serial device path
  such as `/dev/serial/by-id/…`, shown to the guest as a serial port and attached while the VM is shut off) or `usb`
  (vendor, product and an optional serial number, resolved to the device's bus address at each attach).
  `list_devices`, `attach_device` and `detach_device` act on owned VMs with `manage.reconfigure`; one VM holds a
  device at a time across the host; templates never carry devices. It needs a short design, and its test-bed cases
  need a USB-to-serial adapter and a spare USB device attached to the host. PCI passthrough stays a parked idea.

## Waiting

- **The event worker has three narrow gaps.** Waits on the next change to `src/events/worker.rs`, which these fixes
  join. The final code review of the seeing-what-happened feature approved the worker and found them, each optional.
  First, a batch the worker has taken is not yet in flight for a few microseconds, so a reconnect from a tool call in
  that window records a `during_gap` stop beside the real one. Second, a VM that libvirt reports as not found is cached
  as hidden, and only its `undefined` event clears that entry; when that event is lost to a queue overflow or a
  reconnect, a VM defined again under the same UUID and name records nothing until the server restarts. Third, no test
  covers a waiting event from an earlier pass followed by its VM's undefine. The fixes are to publish the batch as in
  flight under the queue's lock, to drop a not-found event without caching it, and to add the test.
- **Design operator trust and control.** Waits on the design of several VMs together, which decides where network
  policy belongs. An operator can let agents run with less supervision. This covers an audit log of changing calls
  (following `akarasulu/nested-mcp-server`), network policies for each VM, scoping per session, and tested
  `qemu:///session` support. The survey rates session scope as the strongest guardrail, because VMs there cannot reach
  the system VMs at all. Session mode runs as a second server beside the `qemu:///system` one, which stays the main
  mode: the Windows and Nix tests need guests the host reaches by address and multicast between guests, and on this
  host passt gave a Windows guest no address and AppArmor kept libvirt from stopping it, while user-mode networking
  broke a nixos-anywhere install after its kexec. `uri` is already a config key, but untested. `max_vms` already holds
  across every server process of one account through a lock file, and `manage-lock.json` shows a create waiting on
  another process. Done when the design is approved.
- **A restart of `QEMU-GA` can leave a Windows guest's agent unreachable.** Waits on a `virtio-win` release newer than
  0.1.302. With 0.1.302, 4 of about 22 restarts left libvirt reporting the channel disconnected until a power cycle
  ([probe note](docs/research/2026-11-11-windows-jobs-probe.md)). Retry with the newer release, and report it upstream
  if it persists. `win-jobs-restart.json` reproduces it.
- **`deny.toml` ignores the unmaintained-`chrono` advisory.** Waits on `rmcp` and `schemars` dropping `chrono`.
  RUSTSEC-2026-0543 marks `chrono` unmaintained, and `rmcp` 3.9.0 and `schemars` 1.2.3 depend on it; this crate does
  not use it. Once neither depends on it, remove the entry, and `cargo deny check advisories` must still pass.
- **Importing an ISO for agents without a shell.** Waits on an agent without a shell needing it. libvirt gives an ISO to
  `libvirt-qemu:kvm` at first use and keeps it, so it cannot be overwritten, but the owner of the ISO directory can
  delete it and copy the new file under the same name once no VM holds it in a CD-ROM; the how-to guide says so. An
  agent that reaches the host only through MCP has no way to do that, and a tool that copies an ISO from
  `host_share_dirs` into an ISO directory would give it one.
