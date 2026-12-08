# Changelog

Notable changes for people who run the server and for the agents that use it, newest first. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html), and before 1.0 a breaking change raises the minor version.

## [Unreleased]

## [0.7.1] - 2026-12-08

### Added

- The server reloads its config file on SIGUSR1, so an operator can add a template without restarting the server or
  the proxy that starts it. A reload applies the templates in `[manage.templates]` (not the first one added to a config
  that has none, or the last one removed), the `manage` caps and `on_crash`, and the `[limits]` keys except
  `max_events`. Every other key stays at its running value until a restart, and the log names each such key whose value
  in the file differs. A reload that fails to parse, has an unknown key or fails a check changes nothing, and the log
  says why. The command-line flags still apply, so `--read-only` holds after a reload. SIGHUP still ends the server.
  [The configuration reference](docs/reference/configuration.md#reloading-the-config-file) has the table of keys.

### Fixed

- `create_vm` with a UEFI VM, a TPM or `disk_image` is no longer refused while a template import or capture copies.
  libvirt refuses a rescan of the pool during the copy, which can last minutes, and these creates rescanned only to
  find a leftover `<vm>.vars`, `<vm>.tpm` or `<vm>.img`. They now look for the file in the pool's directory while the
  pool is busy, and a leftover file still refuses the create.
- A panic while a `template_create` import copies its image no longer leaves the template's record and disk volume.
  The import deletes the volume and then the record, which frees the name and its share of `manage.max_templates`, and
  fails with an internal error. When the volume cannot be deleted, the error names it and the command that removes it.

## [0.7.0] - 2026-12-08

### Added

- `reset_vm` gives a VM whose TPM state is the `<vm>.tpm` volume in `disk_pool` new TPM state, with the same UUID, and
  takes the new argument `keep_tpm` to keep the state instead. The server makes the state with `swtpm_setup` before it
  powers the VM off, so a failure refuses the reset with the VM running and the old file untouched. After the disks are
  replaced it deletes the volume and creates it again; a failure there is an error that says whether the old file stays
  or is gone, and a repeated `reset_vm` makes it. A VM whose TPM state sits in libvirt's own location keeps it, and the
  reply says a reset cannot clear it. The reply and the tool description say that Secure Boot keys enrolled since the VM
  was made are gone after a reset of a UEFI VM, and that the TPM state is new unless `keep_tpm` is set. `keep_tpm` is
  refused before the power-off when the VM's `<vm>.tpm` volume is missing from the pool.

- `snapshot_create` of a shut-off VM that the server created also saves the VM's UEFI variables and TPM state, as the
  `disk_pool` volumes
  `<vm>@<snapshot>.vars` and `<vm>@<snapshot>.tpm`, when the definition names those volumes' files. A state that the VM
  keeps elsewhere, or whose volume is missing, is not saved, and the reply says why. The pool is checked before the
  snapshot is taken, and a copy left under the snapshot's name refuses the call and is named. A failed copy deletes the
  snapshot and the copies made. `snapshot_delete` deletes the snapshot's copies, also for a snapshot that libvirt no
  longer has, and `delete_vm` and the expiry sweep delete the copies of every snapshot and any other copy the pool holds
  for the VM. `snapshot_list` shows `saved_state` for each snapshot and names copies that belong to no snapshot;
  `describe_vm` shows `snapshots_with_saved_state` and `saved_state_volumes`. `snapshot_create` refuses a VM named
  `tpl`.

- `snapshot_revert` of a shut-off VM restores the VM's UEFI variables and TPM state from the snapshot's copies, with the
  disk. Before it changes a state file, it writes the file's content to a journal volume in `disk_pool`,
  `<vm>@@revert@<snapshot>.vars` or `.tpm`, reads it back, and deletes it when the revert is whole; a failed disk revert
  or copy puts the journal back. A snapshot without copies, or a state the VM keeps outside the pool, reverts the disk
  only, and the reply says which state was not restored. A revert that was cut short leaves the journal: the next
  `snapshot_revert` to the same snapshot completes it, and `snapshot_revert` with the new argument `abandon: true`
  copies the journal back and deletes it, also once the snapshot is deleted. `describe_vm` shows `unfinished_reverts`,
  and `snapshot_list` names the journal. Before a repeated `snapshot_revert` goes on, it compares each journal with the
  state file it protects and refuses a journal that matches neither the file nor the snapshot's copy. `abandon` names
  each state that had no journal. A revert of a VM with no variables and no TPM state needs no readable pool.

### Fixed

- A server that exits during an image import or a `disk_image` upload no longer freezes libvirtd. libvirt before 12.8.0
  deadlocks its main loop when a connection closes with a volume upload stream open, and libvirtd then stops answering
  every client until it restarts. When the MCP client closes stdin, when the HTTP server ends, and on SIGTERM, SIGINT or
  SIGHUP (unless it started with SIGHUP ignored, as under `nohup`), the server now cancels every copy that holds a
  libvirt stream. Each copy aborts its stream and deletes the volume it made, and an import deletes its record too. The
  server also aborts open console streams, waits up to 10 seconds in all, logs any work it leaves, and exits; a second
  signal skips the wait. A capture or a copy through the guest agent holds no libvirt stream, so the server does not
  wait for it. A crash or `kill -9` during an import can still trigger the bug on an older libvirt. The HTTP transport
  now stops at SIGINT, SIGTERM or SIGHUP without finishing the requests that still run.
  [VM management](docs/reference/vm-management.md#a-server-that-exits-during-a-copy) has the details.
- `template_create` of a VM made recently from a compressed image, such as a fresh VM from the test bed's
  `debian13-uefi` template, is no longer abandoned. The boot disk's copy is deleted only when it passes the disk's
  largest standalone size or the room left under `manage.max_template_gib`, and the error names which. The estimate that
  the checks count and the capture reserves is unchanged, so a copy can take more free space than it reserved, by at
  most the gap between the estimate and the disk's largest size.
- A display password is no longer dropped when the server defines a VM again. libvirt leaves `passwd` and
  `passwdValidTo` out of `<graphics>` unless it is asked for the security info, and the capture mark, `reset_vm`, the
  firmware record at a first start and a vCPU change read the definition without it. Every definition that the server
  writes back is now read with it, and no log line, error or reply carries any of it.
- `delete_vm` and the expiry sweep keep a UEFI variables file or TPM state that the VM's definition names anywhere but
  as the VM's own `<vm>.vars` or `<vm>.tpm` directly in `disk_pool`. Before, they kept only files outside the pool, so
  a `manage_vms` VM whose definition named another VM's file, or a template's variables, in the pool could make
  libvirt delete it. The reply now says that the file stays because it is not the VM's own file in `disk_pool`, and no
  longer says that it lies outside the pool.
- `snapshot_create` of a shut-off VM refuses to copy a variables or TPM state file that libvirt reports as anything
  but raw, that has a backing store, that is larger than 8 MiB (variables) or 1 MiB (TPM state), or that starts like
  an image or container, and leaves no copy. A guest with Secure Boot off can write the header of a qcow2 image that
  names a backing file into its variables, and the copy would have followed it. The journal and the restore of
  `snapshot_revert` check their sources the same way, and a revert or an abandon checks a source before it deletes
  the state file that the copy replaces, so a journal that fails the check leaves the file as it is. A volume with no
  capacity or no readable first bytes is refused as empty.
- `snapshot_create` copies variables and TPM state only for a VM that the server created, because `snapshot_revert`
  restores them only for such a VM, and the copy ran without the management lock for any other. For a shut-off VM that
  the server did not create and that has variables or TPM state, the reply says that none was saved.
- The refusal for an upload that sends more data than the check found says that the file holds more data than its
  allocated size shows, as on btrfs or ZFS with compression, where a compressible image allocates less space than it
  holds, and advises copying the image to a file system without compression. The upload still stops.
- A SIGINT, SIGTERM or SIGHUP that arrives while the server starts is no longer able to end it with a libvirt stream
  open. The handlers are registered before the server reads the template records through libvirt streams, and a signal
  that comes during the rest of the start stops the server through its shutdown as soon as it serves.

### Changed

- Breaking: `create_vm` and `set_cdrom` refuse an ISO that lies directly in the directory of a libvirt storage pool,
  which 0.6.1 accepted, and name the pool. Such a file is one of the pool's volumes, so an `iso_dirs` entry that is or
  holds a pool's directory let an agent attach another VM's disk or a template's disk as a CD-ROM. Move such an ISO
  into a subdirectory of the pool's directory or into another directory. No config stops the server from starting.
- While a journal of an unfinished revert exists, every call that changes the VM refuses and names the snapshot,
  except `delete_vm`, `reset_vm`, `stop_vm` and the expiry sweep. `delete_vm`, `reset_vm` and the sweep delete the
  journal with the VM, so that a journal never keeps a VM alive. `stop_vm` stays allowed on purpose: it writes no
  state, and the revert, the abandon and `delete_vm` all tell the caller to stop a running VM first, so a VM started
  outside the server while a journal exists must remain stoppable. Calls that only read proceed. The refused calls are
  `start_vm`, `configure_vm`, `set_display`, `set_cdrom`, `attach_disk`, `detach_disk`, `attach_nic`, `detach_nic`,
  `snapshot_create`, `snapshot_delete`, `template_create` of the VM, and a revert to another snapshot. A journal exists
  only after a revert of a shut-off snapshot with saved state, which needs the saved state that this release adds, so
  no VM of an earlier release is refused.
- `reset_vm` deletes the variables and TPM state saved with the snapshots it removes, and any journal, by their derived
  names, after the new disks are in place and before the start, and the reply names what it could not delete. Before,
  it deleted nothing, so a journal would have refused the start that follows a reset.
- `create_vm`, also with `disk_image`, and `create_vm_from_template` refuse a name for which the pool still holds
  a snapshot copy or a journal of an earlier VM of that name, and name the volumes. `snapshot_create` refuses a copy
  under its own name also when the VM has no state file in the pool. While a template import or capture copies, the
  create reads libvirt's cached listing, because the pool refuses the rescan, and so does not wait for the copy.
- The refusal for a journal says that a revert to the snapshot checks the journal and refuses a damaged one, that
  `abandon` writes it back without that check, and that `reset_vm` and `delete_vm` delete it. The refusal of a revert
  for a journal that matches neither the state file nor the snapshot's copy says the file may have changed since, for
  example because the VM ran outside the server.
- `snapshot_revert` of a running VM to a shut-off snapshot that has saved variables or TPM state is refused, with the
  advice to run `stop_vm` first, because libvirt stops the VM inside the revert and the server cannot copy the files at
  that point. A snapshot without saved state still reverts a running VM. Only a snapshot made by this release has saved
  state, so no earlier call is refused.

## [0.6.1] - 2026-12-03

### Added

- `template_create` imports a raw or qcow2 image from `host_share_dirs` as a template, in the background. It is shown
  while `manage.agent_templates` and `manage.create` are on, and takes `name`, `image`, `format`, `os` and the hardware
  the template records: `firmware`, `secure_boot`, `tpm`, `memory_mib`, `vcpus`, `seed` and `hibernate`. The image gets
  the checks of `create_vm`'s `disk_image`, and the copy is sparse. A copy that finishes within `limits.max_wait_secs`
  replies with the template; a longer one replies with a transfer ID that `wait_for`'s `transfer_done` reports. Until
  the copy ends, `list_templates` shows the template under `incomplete`; then it shows it as `imported`, with the
  transfer ID as its ID. A failed copy deletes its volume and its record.

- `template_create` with `vm` captures a shut-off VM that the server created as a template, in the background: the boot
  disk as one standalone qcow2, a copy of the VM's UEFI variables, and a record that takes the hardware, firmware and
  Secure Boot mode from the VM's definition. It takes `name`, `vm` and optionally `seed`, and refuses `image` and the
  hardware parameters beside `vm`. It refuses a VM the server did not create, one that is running, a UEFI VM without
  variables in the pool or without the firmware record of its first start, a UEFI VM whose variables file is not plain
  raw data of at most 8 MiB, a VM with no writable disk or a second one, a boot disk whose backing chain leaves
  `manage.disk_pool`, a raw boot disk that begins with the qcow2 magic, and a copy that would pass
  `manage.max_templates`, `manage.max_template_gib`, `manage.max_disk_gib` or the free space. While the capture runs,
  every call that changes the VM names the template and refuses. A copy that finishes within `limits.max_wait_secs`
  replies with the template; a longer one replies with a transfer ID that `wait_for`'s `transfer_done` reports. Hardware
  the record cannot hold, such as a host device, is left out and named in the reply. `list_templates` shows the template
  as `captured`, with the transfer ID as its ID. The capture counts and reserves the disk chain's allocated size, a
  quarter more and 64 MiB, because a chain with a compressed image grows when copied. A copy that takes more than that,
  or more than 8 MiB for the variables, fails the capture, which deletes it. The `bytes` of a running capture stay 0
  until its disk copy ends.

- `create_vm_from_template` makes VMs from a template that `template_create` captured with `vm`. A VM gets the
  template's firmware and Secure Boot mode, a copy of its UEFI variables, its machine type, the bus of its boot disk,
  and as defaults its TPM, memory, vCPUs and hibernation. A UEFI VM is defined with an explicit `<loader>` naming the
  code file the captured VM ran with, and an `<nvram template=…>` that starts the VM's own `<vm>.vars` from the
  template's variables, because libvirt 12.0.0 refuses a variables template under firmware autoselection. The server
  uses a code file only when a firmware descriptor in `/usr/share/qemu/firmware` or `/etc/qemu/firmware` names it as
  split raw flash firmware for x86_64 with a variables template, and lists the Secure Boot features of the template's
  mode (`secure-boot` and `enrolled-keys` for on, `secure-boot` alone for setup, neither for off). The call refuses
  `firmware` and `secure_boot`, a libvirt older than 10.10, a code file that is missing or that no suitable descriptor
  names, and a recorded value above a limit. A record whose firmware hash is not 64 hexadecimal characters, or whose
  code path is not an absolute path of at most 4096 bytes without control characters, is refused when it is read. When
  the code file's SHA-256 differs from the capture's, the reply warns and the VM is made. The reply names the capture
  ID, and the VM's owner element records it with the code path and hash, so that the VM can be captured in turn. At the
  VM's first start the server replaces that record when libvirt resolved another code file, or the file has another
  hash. `reset_vm` of such a VM is refused when its template is no longer the capture the VM was made from.

- `create_vm_from_template` takes an optional `capture_id`, the `id` that `list_templates` shows. The call is refused
  when the template under that name has another ID, which happens when it was deleted and made again.

- `template_delete` deletes an agent-made template: its disk, its firmware variables and, last, its record. It is shown
  while `manage.agent_templates` and `manage.delete` are on. Any agent may delete any agent-made template, a half-built
  or damaged one included. The call is refused, with nothing deleted, while a volume in any active storage pool backs
  onto the template's disk (the reply gives the count and the server log names the volumes), while a volume cannot be
  read, while the template's import or capture still runs, and for a template from the config.

- `manage.max_templates`, 4 by default, caps how many agent-made templates the pool holds, finished or not.
  `manage.max_template_gib`, 100 by default, caps the space they occupy together, counted as allocated on disk. An
  import or capture that would pass either is refused with the numbers. An import or a capture counts toward neither
  `manage.max_vms` nor `limits.max_disk_image_gib`, and it shares the pool's free space with `create_vm` copies of
  `disk_image`.

- One template copy, an import or a capture, runs at a time, because libvirt refuses to rescan a pool while a volume is
  being copied into it. A second `template_create` is refused with "another import or capture is copying a template".
  While a template copy runs, a call that must rescan the disk pool, such as `create_vm` with a UEFI VM, a TPM or a
  `disk_image`, or `template_delete`, is refused at once with a message that names the template. The first start of a
  UEFI VM still records its firmware.

### Changed

- A `create_vm` `disk_image` with more data than `limits.max_disk_image_gib` is refused as before. With
  `manage.agent_templates` on, the refusal now advises importing the image with `template_create` and making the VM from
  the template.

- An error of a failed `template_create` that left a record or a volume behind names `template_delete` as the way to
  remove it where `manage.agent_templates` and `manage.delete` are on, and the `virsh vol-delete` command otherwise.

- `wait_for` takes no `vm` when `transfer_done` is its only condition: the transfer ID finds the copy. A `vm` that is
  given must still be the copy's VM, by name or UUID.

- Rolling back to 0.4.0 or earlier is unsupported for VMs made from a captured template. Those releases recognise a UEFI
  VM only by `firmware='efi'` in its definition, and a VM from a captured template has an explicit `<loader>` instead.
  Their `reset_vm` of such a VM would keep its old variables and not return the template's. A VM created with
  `hibernate` since 0.5.0 has the same explicit form.

## [0.6.0] - 2026-11-30

### Added

- `manage.agent_templates`, off by default and refused unless `manage.create` is on, is the switch for templates that
  agents make. While it is on, `list_templates`, `create_vm_from_template` and `reset_vm` are shown, with the same
  `manage.create` and `manage.delete` rules as before, and the expiry sweep runs although the config has no template.
  No tool makes a template yet, so `list_templates` returns an empty list when the config has none.

- A config template may record hardware: `memory_mib`, `vcpus`, `tpm` and `hibernate`. A VM made from it takes those
  values, and `create_vm_from_template` has new parameters `tpm`, `hibernate`, `firmware` and `secure_boot`, besides
  the existing `vcpus` and `memory_mib`, to override them. A recorded or chosen value above `manage.max_vcpus`,
  `manage.max_memory_mib` or `manage.max_total_memory_mib` refuses the call and names the limit. The template's disk
  may still grow and never shrinks. `list_templates` now also shows `tpm`, `hibernate`, `memory_mib` and `vcpus`, and
  the reply of `create_vm_from_template` names UEFI, TPM and hibernation when the VM has them.

- A config template may name a raw volume as well as a qcow2 one. The VM's overlay is a qcow2 disk that names the
  template's format for its backing file, and `reset_vm` works the same.

- A config template may set `seed`. With `seed = "none"`, `create_vm_from_template` and `reset_vm` make no seed disk,
  so a VM keeps the template's hostname and identity. `list_templates` shows each template's `seed`.

- With `manage.agent_templates` on, the server reads the records of agent-made templates from `disk_pool`: the volume
  `tpl@<name>.meta` is a 64 KiB JSON record with its own checksum. A template is usable when its record says `ready`
  and its disk exists, and, for a captured UEFI template, its variables volume. `list_templates` shows each
  template's `origin`, `id`, `space_bytes` and the number of VMs made from it, and an `incomplete` list names the
  agent-made templates that are still building, do not read or are missing a volume, with the reason. No tool makes a
  template yet.

- `create_vm` has a new parameter `disk_image`: a raw or qcow2 image from `host_share_dirs` that becomes the VM's own
  system disk and goes with the VM. The server reads the format from the file; the new `format: "raw"` refuses a file
  that starts with the qcow2 magic instead of reading it as qcow2. The copy is sparse, runs inside the call and takes
  the management lock only to define the VM. An image with a backing file or an external data file, an encrypted or
  compressed image, another image format, and a file outside `host_share_dirs` or in a storage pool are refused.
  `disk_gib` is no longer required, and it is refused beside `disk_image`.

- `limits.max_disk_image_gib`, 8 by default, caps the data a `disk_image` may carry, and the image's virtual size must
  fit `manage.max_disk_gib`. A larger image is refused. The copy counts the data it sends against the cap and the
  pool's free space and stops with an error when a file changed after the check holds more. A qcow2 file longer than
  its virtual size plus room for its tables is refused. While one `disk_image` copy runs, another `create_vm` with
  `disk_image` is refused when the two could not fit together in the pool's free space, and the copies in progress
  count toward `manage.max_vms`. A `create_vm` that fails, at the copy or at the definition of the VM, and cannot
  delete its volumes names each volume and the `virsh vol-delete` command that removes it. A rescan of the disk pool
  that libvirt refuses with "pool has asynchronous jobs running", because another volume is being created, is tried
  again for up to 10 seconds, so parallel calls do not fail on it.

- `create_vm` has a new parameter `disk_bus`: `virtio` (the default), `sata` or `usb` for the system disk, imported or
  new. A USB disk is removable. A SATA disk takes one of the six SATA ports with the CD-ROM drives, and `create_vm`
  refuses a VM that needs a seventh.

### Fixed

- A Windows VM the server creates uses every vCPU it is given. New VMs present their vCPUs as the cores of one
  socket, where QEMU's default gave one socket per vCPU and Windows client editions use at most two sockets.
  `configure_vm` keeps a VM's CPU topology matching its new vCPU count. VMs created before keep their definition.
- `delete_vm` and expiry keep a UEFI variables file outside `disk_pool`, such as the one virt-manager gives a VM in
  libvirt's own directory, and the reply names it. Before, libvirt deleted it wherever it was, although deletion
  removes only what lies in the pool.

### Changed

- Breaking: `list_templates` returns an object, `{"templates": [...], "incomplete": [...]}`, where it returned a list of
  templates. Read the templates from its `templates` key.
- Breaking: a Windows config template now has `seed = "none"` by default, so a VM made from it gets no seed disk. Set
  `seed = "nocloud"` to keep the old behaviour, which is the cloudbase-init opt-in. A template with `user_data` and
  `seed = "none"`, set or by default, is refused when the server starts.
- Making a template from a VM is now called capturing it. The mark a capture leaves in a VM's owner element is the
  `capturing` attribute, where 0.5.1 read `sealing`, and the refusals name a capture instead of a seal. 0.5.1 wrote
  no such mark, so no VM carries the old one.
- The example instruction files moved to `examples/global-CLAUDE.md` and `examples/global-AGENTS.md`.
- The documentation pages moved into `docs/how-to/` and `docs/reference/`. `docs/limitations.md` is gone: its notes
  moved to the pages that own each subject, including the new `docs/reference/console-and-waits.md` and
  `docs/reference/jobs.md`. Enabling RDP has its own guide, `docs/how-to/enable-rdp-in-a-guest.md`.
- `config.example.toml` grants nothing as written: `allowed_vms` and `power_vms` are empty, and the HTTP token example
  asks for a random secret instead of showing a guessable one.
- The release tarball holds the documentation, `CONTRIBUTING.md`, `ROADMAP.md`, `SECURITY.md` and the example
  instruction files, so the README's links work in the unpacked directory.

## [0.5.1] - 2026-11-25

### Added

- A VM can have a VNC display, so a desktop VNC client can watch or take over the VM, including during an OS
  install. `create_vm` takes `display`: `"spice"` (the default), `"vnc"` or `"both"`, and `set_display` changes it on
  a shut-off VM with `manage.reconfigure`. VNC listens on 127.0.0.1 only, without a password, on a port libvirt picks
  at each start; `describe_vm` and `start_vm` report the port. The screen and input tools work with a VNC-only VM.
- The guest setup guide shows how to enable RDP in a Windows guest and in a GNOME guest.

### Changed

- More calls take the management lock on a VM the server created: `configure_vm`, `attach_nic`, `detach_nic`,
  `snapshot_create`, `snapshot_delete` and `stop_vm`. While another call holds the lock, they wait up to 30 seconds,
  then fail with "another virtmanager-mcp operation has held the management lock".

## [0.5.0] - 2026-11-24

### Added

- `secure_boot` takes `"setup"`, which gives a UEFI VM Secure Boot firmware with no keys enrolled, so the guest can
  enrol its own, as Lanzaboote and `sbctl` need. `describe_vm` and `list_templates` add `secure_boot_mode`.
- `secure_boot` `true` and `false` still mean `"on"` and `"off"`. With `firmware: "bios"`, `"off"` and `"setup"` are
  refused with `secure_boot "off" and "setup" need firmware "uefi"`.
- `create_vm` takes `extra_isos`, up to four more ISOs as read-only CD-ROMs, such as an answer file beside the Windows
  installer. `set_cdrom` adds a CD-ROM drive to a shut-off VM at a target you name.
- The ISOs for `extra_isos` come from `iso_dirs`. A `set_cdrom` target has the form `sd<letter>`, such as `sdc`, and no
  disk can already use it. The q35 SATA controller has six ports, so `create_vm` and `set_cdrom` refuse a VM that would
  need a seventh SATA device.
- `create_vm` takes `hibernate`, so a guest can hibernate; `start_vm` resumes it. A Linux guest with `secure_boot`
  `"on"` refuses to hibernate, because of kernel lockdown, so use `"off"` or `"setup"` for it. A UEFI VM with
  `hibernate` names its firmware code file in its definition instead of leaving the choice to libvirt, because libvirt's
  automatic choice refuses suspend to disk.
- The first start of a UEFI VM that the server created records the firmware code file that libvirt resolved, and its
  SHA-256, in the VM's owner element as `firmware_code` and `firmware_sha256`. The capture that 0.6.1 adds needs the
  record, so a VM that started before this release cannot be captured.

### Changed

- Breaking: `create_vm` with `tpm: true` now needs `swtpm-tools`, the `swtpm` user, libvirt 10.10 or later, and an
  AppArmor rule. Add `owner <disk_pool directory>/*.tpm rwk,` to `/etc/apparmor.d/local/usr.bin.swtpm` and reload the
  profile; without it, `start_vm` refuses the VM and names the line. The TPM state lives as `<name>.tpm` in
  `disk_pool`, and existing VMs keep theirs where it is.
- Breaking: the VM name `tpl` is reserved for template volumes. Give new VMs another name; existing VMs named `tpl`
  keep working.
- New UEFI VMs keep their firmware variables as `<name>.vars` in `disk_pool`, so `delete_vm`, expiry and `reset_vm`
  handle them with the VM. A create refuses a name whose `.vars` an earlier VM left behind, and names the
  `virsh vol-delete` command that removes it.
- `create_vm` with `tpm: true` refuses a name whose `.tpm` an earlier VM left behind, and names the `virsh vol-delete`
  command that removes it.
- `create_vm` with `secure_boot` on, the default, asks libvirt for firmware with the Secure Boot keys enrolled, rather
  than leaving the choice to libvirt.

### Security

- `delete_vm` and expiry no longer delete a TPM state path outside `disk_pool`. Before, deleting a VM listed in
  `manage_vms` deleted whatever path its `<tpm>` element named.

## [0.4.0] - 2026-11-24

### Added

- With `host_pull_dirs` set, every console session also writes its output to
  `console/<vm>/<UTC start>-g<generation>.log` in the first pull directory, so a boot log survives `delete_vm`. The
  replies of `console_open` and of a boot name the file. A log stops at `limits.console_log_bytes` (64 MiB by default),
  and the server never overwrites or deletes one. A log that cannot be written leaves the capture running, and the
  reply says why. Read-only mode writes no logs.
- `manage.max_total_memory_mib` caps the memory of all the VMs the server created that run at once. A start that would
  pass the cap is refused and names the running VMs, and a VM larger than the cap is refused when you create or
  reconfigure it. Unset by default, which means no cap.
- A how-to guide, `docs/how-to/agent-test-vms.md`, sets up a server whose agents create, install and delete their own
  VMs from installer ISOs, while every existing VM stays hidden from them.

### Changed

- Breaking: `copy_from_vm` and `copy_dir_from_vm` refuse a destination in or at `console/` in the first pull directory,
  where the console logs now go. Pull into another path.

### Fixed

- With `allowed_vms` empty and VM management on, the server no longer warns at startup that no VM will be accessible.
  It logs that only the VMs it creates will be.

## [0.3.0] - 2026-11-23

### Added

- Background jobs on Windows guests: `job_start`, `job_read`, `job_stop` and `job_list` run a PowerShell command as
  `SYSTEM`, and the job survives an agent restart. Its UTF-8 output can be read while the job runs. `job_start` refuses
  unless the job directory under `C:\ProgramData\virtmanager-mcp` is owned by `SYSTEM` or `Administrators` and grants
  no one else access. `job_stop` ends the job's process tree at once, with or without `force`, and the job then reads
  "ended without status". While a reader holds a job's log, up to 64 MiB of its output waits in memory. Beyond that,
  the log records how many bytes were dropped.
- `wait_for`'s `command`, `job_done` and `job_output` conditions work on Windows guests. The `command` condition runs
  its command with PowerShell, as `exec` does by default, and holds when it exits 0.
- `vm_addresses` lists a running VM's addresses per interface, on Linux and Windows guests. For each interface it
  prefers the lease from libvirt's DHCP server, which the guest cannot forge, then the guest agent's answer, then the
  host's ARP table, and says which source answered. A leased address needs no guest agent. Read-only mode skips the
  guest agent.
- `copy_from_vm` copies a guest file into a pull directory on the host without passing it through the conversation. The
  file arrives with mode 644 and appears only once complete, and missing parent directories are created with mode 755.
  An existing file is replaced only with `overwrite: true`, and a directory never is. `limits.max_pull_bytes` (default
  1 GiB) caps one pull. It works on Linux and Windows guests, and read-only mode hides it.
- The `host_pull_dirs` setting names the host directories that pulls from a guest may write into. The server refuses to
  start when one overlaps a share directory, the shared project directory, an ISO directory or any libvirt storage
  pool, or sits on a filesystem without `renameat2` support. Each gets a private `.vmm-staging/` directory. Pull
  directories may nest, but a pull never replaces one, or a directory that holds one.
- `copy_dir_to_vm` pushes a host directory from a share, such as a checkout, into a Linux guest that has `tar`, or into
  a Windows guest. It follows the `.gitignore` rules in the tree and in its parent directories inside the share, leaves
  `.git` out, and takes extra `exclude` patterns. A symlink goes along only when it stays inside the tree. The push
  skips and names other links, FIFOs, sockets and devices. An existing directory is replaced as a whole only with
  `replace: true`, never `/` or a directory directly below it, and a failed push leaves it in place. Read-only mode
  hides it.
- On a Windows guest, `copy_dir_to_vm` takes a drive path such as `C:\work\app`, never a UNC or drive-relative path or a
  drive root. With `replace`, it also refuses a directory directly below a drive root. It refuses a target whose path
  passes through a junction, a symbolic link or a mount point, and a reserved device name such as `CON`. It skips and
  names every symlink and every name Windows cannot hold, such as `a?b` or a name that differs from another only in
  case. A name outside the guest's code page fails the push, and a `replace` fails and keeps the old tree while a file
  in it is open. A guest whose PowerShell runs in Constrained Language Mode cannot take directory pushes.
- `copy_dir_from_vm` pulls a directory from a Linux guest that has `tar`, or from a Windows guest, into a pull
  directory. Files arrive with mode 644 and directories with 755, and the server skips and names links, devices and
  FIFOs. `exclude` takes gitignore patterns. An existing directory is replaced as a whole only with `overwrite: true`.
  An archive with absolute or `..` paths, paths over 4096 bytes or 256 levels, repeated paths or sparse files fails the
  pull, which then writes nothing. `limits.max_pull_bytes` caps the archive and the files written, and the new
  `limits.max_pull_entries` (default 100,000) caps the entries, counting the directories their paths imply. A Linux
  guest packs the archive in `/var/tmp`. A Windows guest packs it with its own `tar.exe` in `%SystemRoot%\Temp`, which
  follows junctions. A non-zero exit of `tar.exe` or a name outside the guest's code page fails the pull. Read-only
  mode hides the tool.
- A copy that outlasts `limits.max_wait_secs`, through `copy_to_vm`, `copy_from_vm`, `copy_dir_to_vm` or
  `copy_dir_from_vm`, goes on in the background and replies with a transfer ID instead of failing at the client's call
  timeout. `wait_for`'s `transfer_done` condition reports how it ended, and `limits.max_transfers` (default 4) caps how
  many run at once.
- `VIRTMANAGER_OCR_DOWNLOAD=1` in the server's environment downloads the OCR models with `curl` into
  `~/.local/share/virtmanager-mcp/ocr-models`, or under `$XDG_DATA_HOME`, while `display.ocr_models` is unset. The
  download runs in the background after startup and checks the same pinned sums as `scripts/fetch-ocr-models.sh`.
  Until it ends, `screen_text` replies that the models are still downloading, and after a failure it names the cause.
- `create_vm` takes `secure_boot`, true by default. False gives a UEFI VM firmware without Secure Boot, so an
  installer that is not signed boots; with `firmware: "bios"` it is refused. Template entries take the same
  `secure_boot` key. `list_templates` reports it, and `describe_vm` reports it from the VM's firmware, or `null`
  when the firmware does not say.
- VMs the server creates get a panic device (`isa` for Linux, `hyperv` for Windows) and a balloon that reports guest
  memory every 5 s. `manage.on_crash` sets the crash action: `preserve`, the default, keeps a crashed VM stopped in
  place until `stop_vm` with `force: true`, and `destroy` stops it. Any other value stops the server at start. Existing
  VMs keep their XML.
- `vm_events` lists what happened to a VM since the server started: starts, stops, pauses, crashes, reboots, watchdog
  firings, the guest agent connecting and disconnecting, and gaps while the libvirt connection was lost. Each record
  names its cause: the tool that caused it, `expiry` for the server's own expiry sweep, or `outside`. `outside`
  includes expiries by the `virtmanager-mcp sweep` command. The tool takes `since` and `kinds`, and works on a VM in
  any state and in read-only mode. `limits.max_events` (default 256) bounds the events kept for each VM.
- `wait_for` takes an `event` condition with `kinds` and `since`. It matches a record of the VM's event log and returns
  it as `record`, with its `seq` as `next`. After a stop or a closed console, the wait reads the log for 1 s more, so a
  crash wins over the stop it causes. A wait on events alone works on a VM in any state.
- A reply to any tool call that names a VM ends with a notice when something happened to the VM outside any tool call.
  The events are a crash, a stop, a reboot, a watchdog firing, a pause for an I/O error, or a gap in the event log. The
  notice is its own text block after the result or error, and it points to `vm_events` with `since` for the details. It
  appears once per server process, in the first such reply from any client. A crash under `preserve` adds that the VM
  holds its memory until `stop_vm` with `force: true`.
- `vm_stats` reports a running VM's resource use from two samples about a second apart: CPU use as a percentage of its
  vCPUs, memory, per-disk and per-interface rates, and the guest's filesystems from the guest agent, marked as the
  guest's claim. Memory includes the guest's own figures when the balloon reports them. A missing guest figure comes
  with its reason: no balloon device, no stats period, no balloon driver in the guest, or no answer from the agent. A VM
  in any other state gets its state. Read-only mode keeps `vm_stats` and skips the guest agent.
- Each VM keeps the console output of one earlier run. When a new run replaces a session, or `console_close`,
  `reset_vm` or `snapshot_revert` ends one, `console_read` with `run: "previous"` reads its output, closed, with the
  reason it ended and its own generation. `console_read` and `console_close` work on a stopped VM.

### Changed

- Breaking: every tool that takes arguments now refuses one it does not know, with an error that names it, instead of
  ignoring it. The tools' input schemas say so with `additionalProperties: false`. Stop sending extra fields.
- Breaking: `start_vm` and `snapshot_revert` refuse a VM that is already starting, with the error
  `VM '<name>' is starting; wait for that start to finish, then try again`. Wait for the first start to finish before
  you call again.
- Breaking: `exec` refuses `args` together with `command` and runs nothing. It used to run the command line and drop
  the arguments silently. Send `args` only with `program`.
- `start_vm`, `create_vm_from_template` and `reset_vm` boot a VM paused, open its serial console, then resume it, so
  `console_read` from offset 0 holds the boot from its first byte. A later `console_open` attaches to that capture. The
  reply says when the console could not be captured, for example because virt-manager holds it, and the VM starts
  anyway.
- `snapshot_revert` to a snapshot of a running VM reverts paused, opens the console, then resumes, so `console_read`
  from offset 0 holds the guest's output from the snapshot on. The session before the revert becomes the previous run.
- `console_open` on a console this server already holds open attaches to it and replies with its generation, instead of
  reporting it open. `force: true` still replaces the session.
- The example global instructions tell an agent to find out what happened before it retries: read a notice's records
  with `vm_events`, the panic text with `console_read`, and the VM's resource use with `vm_stats`.

### Fixed

- `exec` with PowerShell on Windows no longer fills stderr with CLIXML progress records such as "Preparing modules for
  first use", and reports a PowerShell error as the text a console shows, not as a `#< CLIXML` block.
- `exec` on a Windows guest refuses a `program` path or argument that is not ASCII, and suggests `command`, which
  passes any text. It also refuses an `env` entry that is not ASCII, with either `program` or `command`. The guest
  agent failed such calls with only `failed to parse JSON: invalid utf-8 string`.

## [0.2.0] - 2026-11-11

The first release of this fork. It covers every change since upstream's `v1.0`, including upstream's VM management.

### Added

- VM management, off by default and enabled per operation under `[manage]`: `create_vm`, `delete_vm`,
  `configure_vm`, `attach_disk`, `detach_disk`, `set_cdrom`, `attach_nic`, `detach_nic`, `describe_vm`,
  `list_isos` and the snapshot tools.
- Disposable VMs from templates: `create_vm_from_template`, `reset_vm` and `list_templates`, with lifetimes that
  expire through a sweep in every server process or the `virtmanager-mcp sweep` command.
  `scripts/make-template.sh` builds a Debian 13 template.
- `wait_for`, which waits for console text, the guest agent, a command, a job, a settled screen or text on the
  screen, and can attach a screenshot of the match.
- Background jobs in Linux guests: `job_start`, `job_read`, `job_stop` and `job_list`.
- Paced `console_write`, console session generations, and a wait cursor.
- Region screenshots and the `mouse` tool.
- Screen text recognition with the `ocrs` models, set with `display.ocr_models`. `scripts/fetch-ocr-models.sh`
  fetches them.
- `max_vms` holds across every server process of one account, through a lock file.

### Changed

- Breaking: `write_file` and `copy_to_vm` create files with mode 644, or the `mode` you give, instead of the guest
  agent's 666. Pass `mode` where a file needs other permissions.
- Tools state MCP annotations: `readOnlyHint`, `destructiveHint` and `idempotentHint`. Tools that send input to a
  guest, run commands, or replace state count as destructive, so a client's permission layer may now ask before
  `exec`, `console_write`, `send_keys`, `type_text`, `wait_for` and the management tools.
- `stop_vm` keeps the VM's console session, and `console_read` reports it closed. `console_open` with `force: true`
  replaces this server's own stale session.
- `console_read` with `wait_ms` waits for output it has not returned yet.

### Fixed

- `write_file` and `copy_to_vm` give an existing file its mode before they open it, so a failed `chmod` no longer
  empties the file.
- An unterminated OSC escape sequence no longer hides the console output after it.
- A slow `console_open` no longer stalls every wait.
- An expired VM whose disk cannot be deleted keeps its domain and its boot disk, so the next sweep finds it again.
- A refused `reset_vm` keeps the console open.

### Security

- The `rmcp` library is at 3.9.0, which fixes RUSTSEC-2026-0461.

[0.2.0]: https://github.com/jonatsu/virt-manager-mcp/releases/tag/v0.2.0
[0.3.0]: https://github.com/jonatsu/virt-manager-mcp/compare/v0.2.0...v0.3.0
[0.4.0]: https://github.com/jonatsu/virt-manager-mcp/compare/v0.3.0...v0.4.0
[0.5.0]: https://github.com/jonatsu/virt-manager-mcp/compare/v0.4.0...v0.5.0
[0.5.1]: https://github.com/jonatsu/virt-manager-mcp/compare/v0.5.0...v0.5.1
[0.6.0]: https://github.com/jonatsu/virt-manager-mcp/compare/v0.5.1...v0.6.0
[0.6.1]: https://github.com/jonatsu/virt-manager-mcp/compare/v0.6.0...v0.6.1
[0.7.0]: https://github.com/jonatsu/virt-manager-mcp/compare/v0.6.1...v0.7.0
[0.7.1]: https://github.com/jonatsu/virt-manager-mcp/compare/v0.7.0...v0.7.1
[unreleased]: https://github.com/jonatsu/virt-manager-mcp/compare/v0.7.1...HEAD
