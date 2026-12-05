# TODO

Open work on this repository, in the order I take it up. An entry leaves in the commit that closes it, and the
CHANGELOG or the document the work changed keeps what a later reader needs. The direction behind this work is in the
[roadmap](docs/plans/fork-roadmap.md), and closed fixes are in
[`docs/plans/archive/fixes-done.md`](docs/plans/archive/fixes-done.md).

## Now

- **Finish custom templates and images (outcome 5).** The
  [implementation plan](docs/plans/custom-templates-implementation-plan.md) builds it unit by unit, and its execution
  record holds each unit's commits, evidence and review. Done when its last unit has landed and its closing checks
  pass.

## Next

- **Design several VMs together (outcome 6).** The design settles the open question the roadmap names under the
  outcome. Done when the design is approved.

## Open fixes

A fix is a defect or gap found in use or in review. Each keeps its number, which commits and documents cite. Unless an
entry says what it waits on, it waits on a decision to schedule it.

- **16: A restart of `QEMU-GA` can leave a Windows guest's agent unreachable.** With `virtio-win` 0.1.302, 4 of about 22
  restarts left libvirt reporting the channel disconnected until a power cycle
  ([probe note](docs/research/2026-11-11-windows-jobs-probe.md)). Retry with a newer `virtio-win`, and report it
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
  adapter and a spare USB device on the test bed. PCI passthrough stays a parked idea. Waits for outcome 5.
- **37: Importing an ISO for agents without a shell.** libvirt gives an ISO to `libvirt-qemu:kvm` at first use and keeps
  it, so it cannot be overwritten, but the owner of the ISO directory can delete it and copy the new file under the
  same name once no VM holds it in a CD-ROM; the how-to guide says so. An agent that reaches the host only through
  MCP has no way to do that, and a tool that copies an ISO from `host_share_dirs` into an ISO directory would give it
  one. Low priority: it waits until an agent without a shell needs it.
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
- **47: Three tests fail now and then.** In one full run, `diag-crash-preserve` read the console before the
  `Kernel panic - not syncing` line reached it, and `win-transfer`'s copy into a path held by a file failed with
  `unpacking the archive in the guest failed: exit status 1` instead of the reply that names the file. Both passed on
  the rerun. The first is likely a race between the crash event and the console capture; the second is a reply that
  depends on timing, which an agent would see too. The unit test
  `dirpull::tests::an_archive_that_finished_over_the_cap_is_never_sent` failed once in a `cargo test` run during unit
  23 of the custom templates plan and passed in every run after; its cause is unknown. Done when each cause is found
  and fixed, or the case waits for the text it needs, five full test-bed runs pass both cases, and the unit test
  passes in a loop of runs.
- **48: A template copy blocks UEFI, TPM and `disk_image` creates.** libvirt refuses a pool rescan while a volume copy
  runs, so while an import or a capture copies a template, `create_vm` with a UEFI VM, a TPM or `disk_image` is refused
  at once and names the copy; for a large disk that lasts minutes. Those creates rescan only to learn whether
  `<vm>.vars`, `<vm>.tpm` or `<vm>.img` is already in the pool, which the file system answers without a rescan, as the
  first start of a UEFI VM already does through `symlink_metadata` in `vars_listed` (`src/manage.rs`). Done when those
  leftover checks fall back to the file system while the pool is busy, a leftover file still refuses the create, and on
  the test bed a UEFI VM is created while a capture copies.
- **49: A capture soon after a VM was made from a compressed image is abandoned.** A capture counts the boot disk's
  copy as the chain's allocation, a quarter more and 64 MiB (`capture::disk_space` in `src/capture.rs`), and abandons a
  copy that takes more. A compressed backing image grows by far more than a quarter when flattened: a fresh VM from the
  test bed's `debian13-uefi` template (`tpl-debian13.qcow2`, 0.65 GiB allocated of 3 GiB) holds about 0.74 GiB in its
  chain, its copy took 1.2 GiB against 0.99 GiB counted, and the capture failed with "the boot disk's copy took more
  than the capture was checked and reserved for". The capture cases pass only because they first write 1 to 1.5 GiB
  of random data into the guest. The fix keeps the estimate for the start checks and the reservation, and abandons a
  copy only when it passes the disk's largest flattened size (`disk_copy_limit`) or the room left under
  `manage.max_template_gib`. Counting the largest size everywhere was declined because it refuses large sparse disks
  that would fit, and a bigger margin because it is still a guess. A copy can then take more free space than it
  reserved, by at most the gap between the estimate and that largest size. Done when this rule is built, and on the
  test bed a VM made from `debian13-uefi` with no data written is captured. Before release D.
