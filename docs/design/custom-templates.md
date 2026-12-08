# Custom templates and images: design

Status: built. Its decisions came from an interview, and the test-bed probes in
[`2026-11-24-custom-templates-probes.md`](../research/2026-11-24-custom-templates-probes.md) and
[`2026-11-24-custom-templates-build-probes.md`](../research/2026-11-24-custom-templates-build-probes.md) settled the
ones that were provisional. The code wins on detail, and this design follows it.
Basis: the feature “Custom templates and images” on the [roadmap](../../ROADMAP.md). It extends
[`disposable-vms.md`](disposable-vms.md), whose overlays, seeds, reset, expiry and invariants still hold
unless this design changes them. The terms image, volume and template are used as the
[Terms section of the concepts page](../concepts.md#terms) defines them.

## Summary

Agents test images built anywhere and keep prepared VMs as templates. Behind a config switch, an agent captures a
shut-off VM the server created into a template, or imports a disk image file from a share directory as one, and deletes
templates agents made. A template is a disk together with the UEFI variables and the hardware it was built with, so a
fully updated Windows keeps its Secure Boot certificates in every VM made from it and after every reset. `create_vm`
boots a built image directly, takes more CD-ROMs, and offers Secure Boot setup mode and hibernation. Every UEFI VM the
server creates keeps its variables as a volume in the pool, which is what lets the server copy them for captures and
snapshots, and so does the TPM state of a VM that has one.

Two needs drive it. A dotfiles repository builds a Windows 11 VM with every update, WSL and SSH, keeps that state as a
template, and runs each test in a fresh VM from it. A Nix configuration repository boots each ISO and disk image it
builds, under BIOS, UEFI and UEFI with its own Secure Boot keys and a TPM, and tests hibernation.

## Decisions

Device passthrough was settled in the same interview but is its own entry in [`TODO.md`](../../TODO.md), host devices
for VMs, outside this design.

| Decision | Recommended | Chosen | Why | Status |
| -- | -- | -- | -- | -- |
| Where agent-made templates are recorded | A metadata volume `tpl@<name>.meta` in `disk_pool`, beside `tpl@<name>.qcow2` and `tpl@<name>.vars` (the `@` names follow review finding B2) | As recommended | Keeps every part of a template in one known location that every server using the pool sees, and that outlives any server's own state | resolved |
| Switch and caps for agent-made templates | `manage.agent_templates` (off by default, also needs `manage.create`), `max_templates = 4`, `max_template_gib = 100` counting allocated space of every agent-made template; checked before a capture or import, which is refused with the numbers | As recommended | Space is the real limit; a virtual-size cap would block a mostly empty 80 GiB Windows disk | resolved |
| Deleting templates | `template_delete` removes an agent-made template's disk, variables and record; needs `manage.delete`; refuses while any VM on the host backs onto it (count in the reply, names in the log); config templates are never deleted by a tool; any agent may delete any agent-made template | As recommended | Versioned templates pile up otherwise and the caps would block new captures; sharing matches how VMs work | resolved |
| Which VMs can be captured | Only VMs the server created (owned), not `manage_vms` | As recommended | Sharing an operator VM's contents with every agent must be an explicit act: import its disk, or capture a copy a create tool made | resolved |
| What a capture copies | The boot disk as one standalone qcow2, chain merged and internal snapshots dropped; no seed disk, no CD-ROMs; a VM with a second writable disk is refused until it is detached; hardware the template cannot record, such as a host device added by hand, is left out and named in the reply | As recommended | The template must not depend on an older one, nothing the guest relies on is lost silently, and host devices belong to one host and moment | resolved |
| Capture in the call or in the background | Background: `template_create` waits up to `limits.max_wait_secs` and replies with the template when the copy ends in that time, otherwise with a transfer ID that `wait_for` `transfer_done` reports; the template is listed only when complete; a failure deletes the partial volumes; starting the VM being captured is refused | As recommended | A copy of 30 GB or more can outlast an MCP client's call timeout | resolved |
| Host device passthrough | Its own roadmap item, outside this design: operator-named devices in `[manage.devices.<name>]`, either `serial` (a host serial device such as a `/dev/serial/by-id/` path, shown to the guest as a serial port, attach while shut off) or `usb` (vendor, product, optional serial number resolved to the bus address at each attach, hot-pluggable); `list_devices`, `attach_device`, `detach_device` on owned VMs with `manage.reconfigure`; one VM per device across the host; templates never carry devices; tested with a USB-to-serial adapter and a spare USB device; PCI passthrough stays parked | As recommended | A guest driving physical hardware is a new trust boundary, so each device is named by the operator with no wildcards | resolved |
| Tying a template to its firmware build | Variables stored as `tpl@<name>.vars`; each VM names the captured VM's firmware code file and starts from a copy through `<nvram template=…>`; the code file's path is pinned and its hash recorded; a changed hash warns in the reply and the VM still starts | As recommended | A routine `ovmf` upgrade must not break every template, and the variable store format is stable; the Secure Boot template test catches a breaking firmware change | resolved |
| Where VM variables live, and snapshots | Each UEFI VM the server creates keeps its variables as `<vm>.vars` in `disk_pool`, named in `<nvram>` and created by libvirt from the chosen firmware descriptor's variables at first start, or from the template's variables for a VM from a captured template; capture copies it to `tpl@<name>.vars`; a snapshot of a shut-off UEFI VM copies it to `<vm>@<snapshot>.vars`, revert copies it back, snapshot and VM deletion delete the copies; UEFI VMs made earlier cannot be captured and their snapshots stay without variables | As recommended | libvirt's own NVRAM path is root-owned and has no API to read or write it, so the server could neither capture nor snapshot variables there | resolved: the first probe held on libvirt 12.0.0 ([probe note](../research/2026-11-24-custom-templates-probes.md)): libvirt accepts the pool path, creates the file at first start, QEMU writes it under the generated AppArmor profile, and libvirt's storage calls copy it |
| Hardware a template records, and per-VM overrides | A template records OS, firmware, Secure Boot mode (off, Microsoft keys, setup), TPM, memory and vCPUs (disk size from the volume); capture takes them from the VM, import from the call, config templates may set them; a VM defaults to them and may override memory and vCPUs within limits, grow the disk, add or drop the TPM; firmware and Secure Boot are fixed for a captured template and chosen per VM for an imported or config template; values above a limit are refused with the limit named | As recommended | The Windows template needs its build hardware back, one imported image must boot in every mode, and a captured template's variables belong to one firmware | resolved |
| Cloud-init seed per template | `seed = "nocloud"` or `"none"`, default `nocloud` for Linux and `none` for Windows, set at capture, import or in the config; with `none` the VM keeps the template's hostname and identity and `user_data` is refused; `nocloud` on Windows is the cloudbase-init opt-in, which its first user verifies | As recommended | Windows shows the seed as a stray drive, and images without cloud-init gain nothing from it | resolved |
| Importing an image, and `disk_image` | Source inside `host_share_dirs`, resolved like `copy_to_vm` (a `/nix/store` result is copied in with `cp -L`); raw or qcow2 kept as-is, so a template may be raw; a qcow2 naming a backing file or an external data file is refused; virtual size within `max_disk_gib`, space counted toward the template cap; runs in the background with a transfer ID; `create_vm` `disk_image` makes the copy the VM's own disk, deleted with it, with `disk_bus` `virtio` (default), `sata` or `usb`; every upload is sparse: zero runs and holes go as holes through `virStreamSendHole` with `VIR_STORAGE_VOL_UPLOAD_SPARSE_STREAM`, and a capture's `qemu-img convert` copy already skips zeros; non-sparse sources are accepted | As recommended, with sparse uploads | One copy path serves both uses; a backing reference would let QEMU open host files; sparse uploads keep raw images small without asking agents to prepare them | resolved |
| Secure Boot setup mode, and TPM state on reset | `secure_boot` takes `"off"`, `"on"` (Microsoft keys) or `"setup"` (no keys enrolled), with `true` and `false` still read as on and off, in `create_vm`, templates and per-VM choices; setup mode combines with `tpm: true`, and keys the guest enrolls live in its variables, so a capture carries them; a VM's TPM state is a file volume `<vm>.tpm` in `disk_pool`, named in the domain XML (libvirt 10.10 or later), which the server generates with `swtpm_setup` and uploads as a volume owned by the host's swtpm user; `reset_vm` gives an empty TPM by deleting and recreating `<vm>.tpm` while the VM is shut off, and keeps it with `keep_tpm: true`; TPM state persists across reboots and shutdowns; the generated state has no endorsement-key (EK) certificate; the host needs `swtpm-tools` and a root-made AppArmor rule for swtpm | As recommended | Lanzaboote and `sbctl` need firmware with no keys; a reset must return to the template, which never carries TPM state, while TPM-bound disks opt in to keep it. In libvirt's own state location nothing clears the state while the UUID stays, short of an undefine and define that leaves a gap or a new UUID; a file in the pool is deleted and recreated in place, and the server can copy it for snapshots | resolved: the TPM probes ([probe note](../research/2026-11-24-custom-templates-probes.md)) showed the file form works with the AppArmor rule, keeps the UUID and never leaves the VM undefined |
| More CD-ROMs | `create_vm` `extra_isos`: up to 4 ISOs from `iso_dirs`, each a read-only SATA CD-ROM after the installer and driver drives, never booted from; `set_cdrom` on a shut-off VM adds a drive at a free named target | As recommended | An unattended Windows install needs the installer, virtio-win and an answer-file ISO; an existing VM can only gain a drive through `set_cdrom` | resolved |
| Hibernation per VM | `hibernate` on `create_vm` and templates, off by default, sets `<suspend-to-disk enabled='yes'/>` with suspend to memory still off; a hibernating guest shuts the VM off, `vm_events` records it, `start_vm` resumes it; a capture records it; `vm_events` shows what libvirt reports, since libvirt keeps no hibernated state for a shut-off VM; on UEFI the VM pins its firmware path, because autoselection refuses suspend to disk ([build probes](../research/2026-11-24-custom-templates-build-probes.md), probes 3 and 8) | As recommended; the pinned path follows probe 3 | nix-config's hibernate-and-resume path with LUKS swap needs a VM to cover it | resolved |
| Nested virtualization | No new setting: `host-passthrough` with the host's `kvm_intel nested=Y` already exposes it; a test-bed check shows `/dev/kvm` in a Linux template VM, and the dotfiles WSL 2 run covers Windows | As recommended | It already works but nothing proves it | resolved |

## Behaviour

### Names

Agent-made template volumes and the copies of variables and TPM state use `@`, which no VM or snapshot name can
contain, because `check_name` allows only `A-Z`, `a-z`, `0-9`, `.`, `_` and `-`. One clash remains: a VM named `tpl`
with a snapshot `s1` would make `tpl@s1.vars`, the variables of a template named `s1`. No new VM may therefore be named
`tpl`, `snapshot_create` refuses a VM that already has that name, and copies are deleted by their exact derived names,
never by a `<vm>@` prefix. With that rule no VM can be named so that its volumes land on a template's:

| Volume | Holds |
| -- | -- |
| `tpl@<name>.qcow2` or `tpl@<name>.img` | An agent-made template's disk, qcow2 or raw. VMs back onto it and never write it. |
| `tpl@<name>.vars` | A UEFI template's firmware variables, which every VM made from it starts from. |
| `tpl@<name>.meta` | An agent-made template's record. |
| `<vm>.vars` | A UEFI VM's own firmware variables. |
| `<vm>@<snapshot>.vars` | The variables saved with a snapshot of a shut-off UEFI VM. |
| `<vm>.tpm` | A VM's own TPM state, owned by the host's swtpm user. |
| `<vm>@<snapshot>.tpm` | The TPM state saved with a snapshot of a shut-off VM. |
| `<vm>@@revert@<snapshot>.vars` or `.tpm` | The journal of a revert: the state file's content from before it, kept until the revert is whole. |

Templates from the config keep the volume names the operator gave them. Template names follow the hostname rule, and
one name space covers config and agent-made templates.

### The record

The record is a JSON document padded to a fixed 64 KiB, with its SHA-256 inside, written in one upload and read back to
confirm it. A write that does not read back is retried twice; after that the capture fails, the template stays
incomplete, and `template_delete` removes it. It holds the template's origin (`captured` or `imported`), its state
(`building` or `ready`), the capture's ID, the captured VM's UUID, OS, machine type, disk bus, firmware, firmware code
file path and SHA-256, Secure Boot mode, TPM, memory, vCPUs, seed choice, hibernation setting and creation time. The
checksum detects a torn or damaged record; it does not authenticate one, and anyone who can write the pool can forge a
record, as they can forge any volume. The server therefore never trusts the record further than it must:

- volume names come from the template name, never from the record;
- a firmware code path is used only when one of the host's firmware descriptors in `/usr/share/qemu/firmware` names it;
- a record that does not parse, or whose checksum fails, makes the template unusable, and `template_delete` still
  removes the volumes its name derives.

A template from the config has no record and keeps working as today. It may now set the same hardware fields, `seed`,
`hibernate`, and a raw disk. A config template with `user_data` and `seed = "none"` stops the server at start, and that
includes a Windows template with no `seed`, whose default is `"none"`. A template is usable when its record says
`ready`, or it comes from the config, and every volume it needs exists. `list_templates` returns an object. Its
`templates` list has the usable templates, with origin, capture ID, hardware, firmware, Secure Boot mode, seed choice,
space on disk and the number of owned VMs using each. Its `incomplete` list has the agent-made templates that cannot be
used, each with the reason: the record says `building`, or does not read, parse or match its checksum, or has another
length than 64 KiB; the disk volume is missing, or both the qcow2 and the raw volume exist; a captured UEFI template
lacks its variables; or a config template has the same name. The capture ID is the transfer ID of the `template_create`
call that made the template, so one ID ties the call, `wait_for`'s `transfer_done` and `list_templates` together.

### Finding templates

One resolver answers every question about templates, from the config's entries and the pool's records together: the
tool gates (`create_vm_from_template`, `reset_vm`, `list_templates`, `template_create`, `template_delete`), the startup
log of template problems, the lookup at create and reset, and the expiry sweep's gate, which today refuses to run
without a config template. With `agent_templates` on and no template in the config, the template tools are advertised
and VMs with a lifetime still expire.

### Free space

Every check of free space uses what an unprivileged user can still write on the pool's filesystem, from `statvfs` on
the pool's directory. libvirt's own figure includes the filesystem's root reserve, because libvirt runs as root: on
this host it reports 145.8 GiB where an ordinary user sees 99 GiB, so a check against it would let a copy eat into the
reserve.

### Capturing a VM

`template_create` with `vm` and `name` captures a VM. It needs `manage.agent_templates` and `manage.create`.

```mermaid
flowchart LR
  A[Under the manage lock:<br/>take capture lock, check,<br/>mark VM, create record] --> B[Copy boot disk<br/>to tpl@name]
  B --> C[Copy variables<br/>to tpl@name.vars]
  C --> D[Confirm VM unchanged,<br/>record state ready]
  D --> E[Clear the mark,<br/>release the capture lock]
  B -. failure .-> X[Delete volumes made,<br/>clear the mark]
  C -. failure .-> X
  D -. failure .-> X
```

1. Under the manage lock, the server takes an advisory lock on `~/.cache/virtmanager-mcp/capture-NN.lock`, the file of
   one of 64 buckets that a hash of the name selects (two names in one bucket refuse each other, which fails closed),
   then
   checks, marks and claims in one step. The checks refuse:
   - a VM whose owner element the server did not write, read with `owner_of` and not `can_manage`, so a VM in
     `manage_vms` is refused;
   - a VM that is not shut off;
   - a UEFI VM without a `<vm>.vars` volume, which covers UEFI VMs made before this design such as `t-win11`, and a UEFI
     VM whose firmware code file changed since its first start. The server records, in the VM's owner element, the code
     file path and SHA-256 that libvirt resolved at the VM's first start, read from the live definition, and the capture
     takes the record's firmware from there, never from a fresh match against the descriptors. A VM whose first start
     the server did not make has no such entry and is refused. So is a VM whose first start failed after libvirt created
     its `.vars` file: it stays unrecorded, like a VM made earlier;
   - a UEFI VM whose `<vm>.vars` volume is not plain variables. The guest writes that file too, and libvirt probes it
     from its header at the next rescan, so the capture refuses it unless libvirt reports it as `raw` with no backing
     store, it is at most 8 MiB, and its first 4 KiB, read through a download stream, carry no image or container
     signature (qcow2, VMDK, QED, VHD, VHDX, VDI, UML COW, ploop, LUKS, compressed data);
   - a VM with no writable disk or a second one, or a boot disk whose backing chain leaves the disk pool or whose
     virtual size is above `manage.max_disk_gib`, so that every template, captured or imported, fits what the config
     lets a VM have;
   - a boot disk whose format in the VM's definition differs from the format libvirt reports for its volume, and a raw
     boot disk whose first 4 KiB, read through a download stream, begin with the qcow2 magic. A guest writes its own
     raw disk, and libvirt would probe such a disk as a qcow2 that names a backing file of the guest's choosing;
   - a name in use, and a capture that would pass `max_templates`, `max_template_gib` or the free space. The space
     estimate is the boot disk's allocated size, its chain included, a quarter more and 64 MiB for qcow2's tables, at
     most the disk's virtual size with that room, plus 8 MiB for the variables of a UEFI VM. A standalone copy of a
     chain with a compressed element grows, by more than a quarter for a fresh VM from a compressed image (0.74 GiB of
     chain became 1.2 GiB on the test bed), so the estimate is a guess and no bound. The checks count the estimate, and
     the capture reserves it while it copies. The copy is abandoned only when it passes the smaller of the disk's
     largest standalone size (its virtual size, a thirty-second more and 64 MiB) and the room left under
     `max_template_gib` at check time: the cap less the templates in the pool, the running imports' and captures'
     reservations, and the variables' share. A copy can take more free space than it reserved, by at most the gap
     between the estimate and the disk's largest size. Counting the largest size everywhere would refuse large sparse
     disks that fit, and a bigger margin would still be a guess.
2. The mark is a `capturing` attribute on the VM's owner element, holding the template name, the capture's ID, its start
   time, and the uid and lock path of the process that holds it. A mark is live while that capture lock is held. A
   process with the same uid and lock path that finds the lock free treats the mark as stale, ignores it, and clears it;
   any other process treats the mark as live until it is 24 hours old, because it cannot see the lock. Every management
   call that changes a VM, `start_vm` and `stop_vm` included, checks the mark under the manage lock, through one helper,
   and refuses a live one, naming the template; so does the expiry sweep. `start_vm` holds the lock only for the check
   and libvirt's create call, not for the rest of its boot; step 5 covers the moments outside the lock. Only the server
   writes owner attributes, as for `generation` and `expires`. Other libvirt clients, such as `virsh` or virt-manager,
   ignore the mark; step 5 catches what they change.
3. The record is created with state `building` and the volume-existence check, which claims the name. A capture cut
   short by a crash leaves a `building` record and a free capture lock. `template_delete` of a `building` record refuses
   while the capture lock is held, so it never deletes under a running copy; once the lock is free, it deletes the
   volumes. The VM's mark is already stale at that point, whether or not anyone deletes the record.
4. The boot disk is copied with libvirt's volume copy into a standalone qcow2, which merges the overlay chain, drops
   internal snapshots and skips zero blocks. The seed disk and CD-ROMs are not copied. `<vm>.vars` is copied to
   `tpl@<name>.vars`, and the record takes the hardware, machine type and disk bus from the VM's definition. Hardware
   the record cannot hold, such as a host device added by hand, is left out and named in the result.
5. Before it writes `ready`, the server confirms that the VM is still shut off and that the modification times of its
   boot disk and `<vm>.vars`, read from the volume XML, are those it saw when it marked the VM. Anything else fails the
   capture.
6. When the transfer cannot start, for example because `max_transfers` is reached, the record, the mark and the capture
   lock are rolled back before the call returns the refusal. Otherwise the call waits up to `limits.max_wait_secs` and
   replies with the template when the copy has ended, or with a transfer ID. The copy runs on its own libvirt
   connection, so it does not hold the shared connection's lock for minutes. `wait_for` with `transfer_done` ends with
   the result or the failure. A failure deletes the volumes the capture made and clears the
   mark. A copy that hangs inside libvirt holds the capture lock until the server process ends; there is no cancel.

A guest that hibernated, rather than shut down, carries its hibernation image in its swap, and a capture copies it, so
every VM from the template would try to resume it. Shut such a guest down before capturing it; the server cannot tell.

### Importing an image

`template_create` with `image`, `name`, `os` and the hardware fields imports a file. It needs the same switches as a
capture and runs in the background the same way, with the template name as the transfer's owner, so `wait_for` with only
a `transfer_done` condition no longer needs `vm`.

- The source is resolved with `Config::share_file`, which follows symlinks and checks `host_share_dirs`, and is
  refused when it resolves into a storage pool's directory. The server then opens the resolved path with `O_NOFOLLOW`
  and checks the open file's real path, through `/proc/self/fd`, against the same rules, so a symlink swapped in
  between the check and the open is refused.
- The server reads the first cluster, at least 4 KiB, from that open file, checks that buffer, and sends the same
  buffer as the first part of the upload, so the file cannot change between the check and the copy. A qcow2 image is
  refused when it names a backing file, sets the external-data-file feature bit or carries a data-file header
  extension, or is encrypted. A raw image that begins with the qcow2 magic is refused, because libvirt would probe it
  as qcow2. Any other format, compressed images such as `.img.zst` included, is refused; the agent decompresses first.
  An optional `format: "raw"` refuses a file that begins with the qcow2 magic instead of reading it as qcow2. A qcow2
  file longer than its virtual size plus a thirty-second of it and 64 MiB is refused, because the surplus holds data
  outside the disk. A hard link in a share to a file outside it is not refused: making one needs write access to the
  share, the kernel's `protected_hardlinks` limits the targets, and refusing every linked file would reject ordinary
  ones.
- The virtual size must fit `max_disk_gib`, and the data size the caps and the free space. The data size is the
  smaller of the file's length and its allocated blocks. The import reserves it, with the pool's free space, against
  other copies and counts it in `max_template_gib` while it runs, and its upload stops with an error and deletes the
  volume at that size, which catches a file that gains data after the check. An import counts toward neither `max_vms`
  nor `limits.max_disk_image_gib`.
- The server creates the volume with the declared format and the exact capacity, then uploads in libvirt's sparse mode:
  holes, and runs of zero blocks found while reading, travel as holes through `virStreamSendHole` with
  `VIR_STORAGE_VOL_UPLOAD_SPARSE_STREAM`, a trailing hole included, so the volume is sparse whatever the source was.
  `virt` 0.4.3 has no wrapper for it, so the call goes through `virt-sys` 0.3.1. The stream is aborted on every error
  path.
- After the upload, the server downloads the first 64 KiB of the new volume and deletes the volume when they are not an
  image of the declared format with no backing file, judged as the source was. It reads the file, not libvirt's record
  of it, which goes stale after a copy and cannot be rescanned while a template copy runs. Only one template copy, an
  import or a capture, runs at a time, because libvirt refuses to rescan a pool that has a volume copy running.
- An imported template has no variables. Its VMs start from the firmware's stock variables, and each VM may choose
  firmware and Secure Boot mode.

### Firmware in a VM's definition

A VM that is not made from a captured template keeps libvirt's firmware autoselection, as today: `firmware='efi'`, the
mode's features and `<loader type='pflash'/>`, plus an `<nvram>` element naming `<vm>.vars` in the pool. libvirt keeps
a user-given variables path under autoselection and, at the first start, creates the file from the chosen descriptor's
variables template, so code and variables always come from one descriptor and nothing pins a firmware path in the VM's
definition. Before defining the VM, the server checks that no `<vm>.vars` volume exists, so a leftover file fails the
create loudly instead of being reused; the error names the volume, and the operator removes it with
`virsh vol-delete`. A VM that has never started has no `<vm>.vars` yet; a snapshot of it copies nothing, and a capture
refuses it. The pool lists the file only after a refresh, so the server refreshes the pool after a first start before
it reads or copies the file. libvirt refuses a plain `undefine` of a UEFI VM with an `<nvram>`, so the server passes
`--nvram`, or `--keep-nvram` where it deletes the volume itself. On this host the features select:

| Mode | Features | Code file | Variables template |
| -- | -- | -- | -- |
| `off` | neither | `OVMF_CODE_4M.fd` | `OVMF_VARS_4M.fd` |
| `on` | `secure-boot`, `enrolled-keys` | `OVMF_CODE_4M.ms.fd` | `OVMF_VARS_4M.ms.fd` |
| `setup` | `secure-boot` without `enrolled-keys` | `OVMF_CODE_4M.secboot.fd` | `OVMF_VARS_4M.fd` |

libvirt's documentation says a user `<nvram template>` overrides the descriptor's template under autoselection, but
libvirt 12.0.0 refuses to define a VM that combines autoselection with a template of the user's, for Secure Boot off and
on ([build probe 1](../research/2026-11-24-custom-templates-build-probes.md)). A VM from a captured template therefore
gets `<loader readonly='yes' secure='yes|no' type='pflash' format='raw'>` with the recorded code file,
`<nvram template='…/tpl@<name>.vars' templateFormat='raw' format='raw'>` naming `<vm>.vars`, and `<smm state='on'/>`
when `secure` is yes, and no `firmware` attribute. `secure` is yes for Secure Boot on and setup, and no for off, which
is how `describe_vm` tells the modes apart; the probe started a VM from this form with the template's variables
present. `templateFormat` needs libvirt 10.10.0 or later, so the server refuses to capture or create from a captured
template on an older libvirt, a BIOS VM's capture included.

The server uses a recorded code file only when the first descriptor that names it, in QEMU's order (a file in
`/etc/qemu/firmware` replaces one of the same name in `/usr/share/qemu/firmware`, and an empty one disables it), is raw
split flash firmware for x86_64 with a variables template and the Secure Boot features of the template's mode. A
recorded hash must be 64 hexadecimal digits and a code path an absolute path of at most 4096 bytes without control
characters. A code file that no longer exists, or that no suitable descriptor names, refuses the create. At a VM's first
start the server reads the code file that libvirt resolved and its hash, and replaces the owner element's record when
either differs from what the create wrote. The server rescans the pool before a start to tell whether it is the first,
and a VM that cannot qualify costs no rescan.

A UEFI VM with `hibernate` pins its firmware path too, because autoselection refuses a definition with
`<suspend-to-disk enabled='yes'/>`: no firmware descriptor on the host declares `acpi-s4`. The server defines the VM
by autoselection without `<pm>`, reads the resolved `<loader>` and `<nvram template>` from the inactive definition,
and redefines the same VM with them as an explicit loader and template, plus `<pm>`. The UUID stays, and the files
match the mode table. Only captured templates and these VMs pin a firmware path, so an `ovmf` upgrade that renames its
files affects only them.

`reset_start`, `describe_vm` and the Secure Boot reader read both forms, so every UEFI VM gets
`VIR_DOMAIN_START_RESET_NVRAM` on reset, which copies its variables template again: the template's for a VM from a
captured template, the descriptor's for any other. A server version from before this design reads only
`firmware='efi'`, so after a rollback its `reset_vm` of a VM from a captured template would keep the old variables; the
changelog entry says so, and rollback past this change is unsupported for such VMs.

### Creating VMs

`create_vm_from_template` takes the template's recorded values as defaults:

- memory and vCPUs may be overridden within the limits, the disk grown but not shrunk, and `tpm` and `hibernate` set
  either way;
- for an imported or config template, `firmware` and `secure_boot` may be chosen per VM; for a captured template they
  are fixed, because its variables belong to that firmware, and either argument is refused, even one equal to the
  record's;
- the machine type and disk bus come from the record, and `reset_vm` keeps the disk bus;
- a recorded value above a current limit refuses the call and names the limit, rather than shrinking the VM;
- a template with `seed = "none"` gets no seed disk.

When the code file's SHA-256 differs from the record, the result warns that the firmware changed since the capture, and
the VM still starts. The result names the template's capture ID, which the VM's owner element also records, and the call
takes an optional `capture_id` that refuses the create when the template under that name has since been replaced, and
when the template has no capture ID, as a config template has none. `reset_vm` of a VM that carries a capture ID is
refused when the template under that name has another capture ID now, or none, because the new template's disk would
go under the old firmware record and variables.

`create_vm` gains:

- `disk_image`: a file checked and uploaded as for an import, which becomes the VM's own disk in place of a new empty
  one, and goes with `delete_vm`. The upload runs inside the call, so `limits.max_disk_image_gib`, 8 by default, caps
  its data, and a larger image is refused with advice to import it where `template_create` is shown. Each create that
  copies reserves its data size against the pool's free space and counts toward `max_vms` while it runs, so a parallel
  create can be refused;
- `disk_bus`: `virtio` (the default), `sata` or `usb`, for that disk; a `usb` disk is attached as removable, as a
  flashed stick is;
- `extra_isos`: up to 4 ISOs from `iso_dirs`, each a read-only SATA CD-ROM after the installer and driver drives,
  never booted from. q35's SATA controller has 6 ports, so a VM whose SATA devices would pass 6 is refused, and
  `set_cdrom` stops at the same limit;
- `hibernate`: off by default, which writes `<suspend-to-disk enabled='yes'/>` and leaves suspend to memory off.

`secure_boot` in `create_vm`, in templates and in per-VM choices takes `"off"`, `"on"` (Microsoft's keys enrolled) or
`"setup"` (Secure Boot firmware with no keys enrolled), and still reads `true` and `false` as on and off. Setup mode
combines with `tpm: true`, and keys a guest enrolls stay in its variables, so a capture carries them.

`set_cdrom` on a shut-off VM adds a drive at a free target it names, where it refuses today.

### Snapshots

The snapshot tools take the manage lock for their whole sequence. A snapshot of a shut-off VM rescans the pool and
checks every target name, so a leftover copy or a busy pool refuses the call with nothing made. It then takes libvirt's
snapshot and copies `<vm>.vars` to `<vm>@<snapshot>.vars`; a failed copy deletes the snapshot and the copies again. A
shut-off VM that has `<vm>.tpm` also gets `<vm>@<snapshot>.tpm` in the same step, because libvirt's own
`snapshot-revert` restores only the disk and leaves the TPM state alone. A state is copied only when the definition's
`<nvram>` or TPM source is `<vm>.vars` or `<vm>.tpm` in `disk_pool`. A VM that keeps the state elsewhere is
snapshotted as before, and the reply says why it saved none; so is a VM when no `disk_pool` is set. A copy keeps its
source's owner, group and mode, a numeric owner and group with a plain mode, because a TPM copy owned by root would stop
the VM. Snapshot names of UEFI VMs follow `check_name`.

`snapshot_revert` of a shut-off VM restores the disk, the variables and the TPM state. It first writes the current
content of each state file in full to a journal, `<vm>@@revert@<snapshot>.vars` or `.tpm`, a name no snapshot can
produce, and reads each journal back before it deletes the state file. It never overwrites a journal. It then clones
the snapshot's copy to the state file's name, because libvirt clones onto no existing name, reverts the disk, and
deletes the journals. When the disk revert fails, the rollback restores every journal before it deletes any, so a stop
at any point leaves a prefix of journals, in the forward run and in the rollback. A VM that the server does not own,
or that keeps no state in the pool, reverts its disk only. A running VM whose snapshot has copies is refused with the
advice to run `stop_vm` first, because libvirt stops the VM inside the revert and the server has no step in which to
copy the files.

A journal found at the start of a call that changes the VM means an earlier revert was cut short: the call refuses,
naming the snapshot. `delete_vm`, `reset_vm`, the expiry sweep, the revert itself, `abandon`, the firmware record and
`stop_vm` still run. `stop_vm` writes no state, and a VM started outside the server while a journal exists must stay
stoppable. `reset_vm`, `delete_vm` and the sweep delete the journal with the VM's other volumes. A repeated
`snapshot_revert` of that snapshot completes the revert from where it stopped. It reuses a journal only when the state
file equals the journal or the snapshot's copy, and otherwise refuses and names the journal. `snapshot_revert` with
`abandon: true` copies the journal's content back and deletes it, which also works when the snapshot is gone, needs the
VM shut off, and leaves the disk as it is. It writes the journal back without that comparison, and names each state that
had no journal. Read-only calls are not refused. A snapshot of a UEFI VM that has `<vm>.vars` but no copy for that
snapshot, because a crash fell between the two steps or the snapshot predates this design, reverts the disk only, and
the result says the variables were not restored; the same holds for TPM state. `describe_vm` and `snapshot_list` show
leftover variable copies and journals, and `snapshot_list` shows each snapshot's `saved_state`.

`snapshot_delete` deletes the snapshot's copies, and for a snapshot that libvirt no longer has it still deletes the
copies of that name. `delete_vm`, `reset_vm` and the expiry sweep delete every copy and journal by their derived names.
A create refuses a name whose earlier VM left copies or journals, because a revert would write the old copy into the new
VM. While a template copy keeps the pool busy, a create reads the cached listing, which holds every volume this server
made. A running UEFI VM still cannot be snapshotted, as today: libvirt refuses an internal snapshot of a running VM
whose `<nvram>` is a raw file, as `<vm>.vars` is.

### TPM state

A template never carries TPM state, so a VM made from a captured template gets fresh state. A VM's TPM state is the file
volume `<vm>.tpm` in `disk_pool`, which the domain XML names:

```xml
<tpm model='tpm-crb'>
  <backend type='emulator' version='2.0'><source type='file' path='<pool dir>/<vm>.tpm'/></backend>
</tpm>
```

It needs libvirt 10.10 or later, and it persists across reboots and shutdowns as today.

libvirt starts swtpm as the swtpm user, which cannot create the file in the root-owned pool directory (mode 0711), and
libvirt does not change the owner of a pool file. The server therefore makes the state itself:

1. It runs `swtpm_setup` as the server's own user in a private temporary directory, on an empty file.
2. It creates the volume `<vm>.tpm` with the uid and gid of the host's swtpm user, mode 0600, and uploads the state with
   libvirt's storage calls. The server looks the user and group up, and hard-codes neither (114 and 117 on this host).
   The state grows in use, so the volume's capacity follows the uploaded size.

The host needs `swtpm-tools`. The generated state has no endorsement-key (EK) certificate. Windows 11 setup, BitLocker,
`sbctl` and measured boot do not need one; remote attestation, such as Intune, does. A later option is
`swtpm_setup --create-ek-cert` with a certificate authority of the server's own.

The host also needs a root-made AppArmor rule in `/etc/apparmor.d/local/usr.bin.swtpm`, because swtpm's stock profile
allows writes only under `/var/lib/libvirt/swtpm/` and `/var/lib/swtpm/`:

```text
owner <pool dir>/*.tpm rwk,
```

Without it, a start fails at `swtpm_setup`. libvirt reports that failure with a bare exit status, which a wrong owner
also causes, so a failed start of a VM with a `<vm>.tpm` volume returns a refusal that names the rule as the first thing
to check. [Host setup for a TPM](../reference/vm-management.md#host-setup-for-a-tpm) documents the rule.

`reset_vm` gives the VM an empty TPM by replacing `<vm>.tpm` while it is shut off. The server makes the new state
before it powers the VM off, so a failure there refuses the reset with the VM running and the old file untouched.
After the new disks are in the definition and the old disks are deleted, it deletes the old volume and creates it
again from the new state, owned by the swtpm user with mode 0600, as a create does, and not with the old file's
permissions. A failed replace returns an error that says whether the old file stays or none is left, and the VM is not
started; a repeated `reset_vm` makes the file, because the state is made whenever the definition names the pool file.
The UUID is kept and the VM is never undefined. `keep_tpm: true` skips this, for a guest whose disk unlocks through
the TPM, and is refused before the power-off when the definition names `<vm>.tpm` and the pool has no such volume.
`reset_vm` also starts the VM from the template's variables, so Secure Boot keys enrolled since the VM was made are
gone after it; a test of Lanzaboote or TPM2 unlocking should therefore not use `reset_vm` between its steps.

`virsh undefine` without `--keep-tpm` deletes the pool state file, whether or not `--tpm` is given. Wherever the server
undefines a VM it means to keep, it passes `--keep-tpm`. Deletion removes `<vm>.tpm` through the pool, like other
volumes, and keeps a TPM file or directory outside `disk_pool`, as it keeps disks there, by passing `--keep-tpm` and
naming the path in the reply. A VM made before this change keeps its TPM state in libvirt's own location; a reset
cannot clear it and says so, as a capture says for a UEFI VM made earlier.

### Hibernation

A guest that hibernates shuts its VM off: libvirt reports it as shut off with the reason shutdown. `start_vm` sees a
shut-off VM and starts it, and the guest resumes from its swap. libvirt keeps no hibernated state for a shut-off VM,
so `vm_events` is where an agent sees it: libvirt emits `pmsuspended` with the reason disk just before the shutdown.
`reset_vm` and `delete_vm` on such a VM discard the saved state without a warning.

A UEFI VM hibernates in Secure Boot modes off and setup. In mode `on`, a Linux guest whose kernel enforces lockdown
refuses to hibernate. The server does not refuse that combination, because another guest may allow it, and the docs say
so.

### Deleting templates

`template_delete` needs `manage.agent_templates` and `manage.delete`. It refuses a template from the config. Under the
manage lock, which `create_vm_from_template` also takes while it creates an overlay, it reads the `<backingStore>` of
every volume in every active libvirt pool and refuses while any volume backs onto the template's disk; the result gives
the count and the server log names the volumes. An unreadable volume refuses the delete and is named in the result, so
the operator can fix or remove it. A guest that writes a fake qcow2 header into a raw disk can make its volume appear
to back onto a template, which only blocks that template's deletion. It then deletes the volumes and the record, last.
Any agent may delete any agent-made template.

A record that does not say `ready` makes the call check for work in progress: it refuses while an import's transfer
runs, while a `template_create` call that holds the name has not started its transfer yet, or while the capture lock
is held, and an unparseable record is checked the same way, because a damaged record may belong to a running import.
Once nothing runs, the call deletes a template whose record says `building` or does not parse, and one with no disk
volume at all. A name with no record is refused, and the reply names its volumes and the `virsh vol-delete` commands
that remove them, so that the tool never deletes a volume that a config template might use. Only `disk_pool` is
rescanned before the scan of backing files; the other pools are read as libvirt lists them, because they belong to
others. The scan reads every volume of every active pool under the manage lock, one call each. The call checks the
record's capture ID again before it deletes anything and before it deletes the record, so a name that another import
claimed in between is left alone.

### Gating

`template_create` and `template_delete` are advertised only when `manage.agent_templates` is on with `create` or
`delete` respectively, and read-only mode hides them. `create_vm_from_template`, `reset_vm` and `list_templates` are
advertised when the resolver finds any template source: a config template, or `agent_templates` on. Configs without
`agent_templates` behave as today, apart from the new `create_vm` options and the variables volume of new UEFI VMs.

## Invariants

- No code path writes, boots or attaches a template volume. Only `template_delete` deletes one, and only volumes whose
  names derive from an agent-made template's name, while no pool volume backs onto them.
- An agent-made template comes only from a copy of an owned VM's disk or of a file in `host_share_dirs`, into new
  volumes. No call turns an existing volume into a template.
- No imported image or `disk_image` names a backing file or an external data file when it is uploaded, and no capture
  copies a disk whose format or header could make libvirt follow a backing file.
- No VM or snapshot name can produce a template's volume name or another VM's or snapshot's variables or TPM state
  volume, given that no VM the server manages is named `tpl`.
- A template is usable only when its record says `ready`, its checksum holds, and every volume it needs exists.
- Templates never carry TPM state or host devices.
- A VM's TPM state is a volume in `disk_pool` that the server makes and deletes, never a path an agent names, and no
  undefine the server makes for a VM it keeps deletes it.
- A VM under a live capture is refused by every management call that changes it and by the expiry sweep, and a capture
  whose VM changed anyway fails.
- The guardrails in `AGENTS.md` hold: `is_owned`, `can_manage` and deletion only within `disk_pool` are unchanged. The
  `capturing` attribute is written only by the server, on a VM that already carries the owner element, and the
  guardrail text in `AGENTS.md` gains it when the code lands.

## Risks

01. Variables in the pool are a departure from libvirt's default. On paper libvirt keeps a user `<nvram>` path under
    autoselection and virt-aa-helper allows QEMU to write it; the first probe confirmed both on this host.
02. An `ovmf` upgrade changes the code file under captured templates, the only VMs that pin one. The variable store
    format is stable, so VMs usually still boot, and the warning names the cause when one does not.
03. Secure Boot certificate and revocation updates live in the variables. A captured template keeps them; an imported
    template starts from the host's stock variables, which may refuse an updated Windows boot manager.
04. A broken or tampered template spreads to every VM made from it: to the agents' own VMs and the pool, and through
    their guest output and guest-agent replies into every agent's context that uses those VMs.
05. `max_template_gib` can exceed the pool's free space, which the free-space check covers; other users of the
    filesystem can still fill it during a copy.
06. Any agent can delete a template another agent's workflow relies on, and another agent can then reuse its name for
    different contents. The capture ID in results and the optional `capture_id` on create let a workflow notice.
07. A captured Windows whose disk is bound to the TPM, such as with BitLocker, does not unlock in VMs from the template,
    because templates carry no TPM state.
08. The backing check sees only volumes in libvirt pools; a disk outside every pool that backs onto a template is
    invisible to it. `max_vms`, the manage lock and the capture lock are per account and `HOME`, as in the disposable
    design; a process under another account or `HOME` honours a capture mark for 24 hours, so a capture that outlasts
    that while such a process runs can be disturbed.
09. cloudbase-init reading a NoCloud seed is unverified; its first user checks it.
10. TPM state in the pool needs a root-made AppArmor rule and `swtpm-tools` on every host that runs the server. Without
    the rule, a start fails and the refusal names it.
11. The generated TPM state has no EK certificate, so a guest that needs remote attestation, such as Intune enrolment,
    cannot get one.
12. A VM made before this change keeps its TPM state in libvirt's own location, where `reset_vm` cannot clear it.
13. When the state file still equals the snapshot's copy and a journal was cut short while it was made, a failed disk
    revert's rollback writes the partial journal over the file. A repeated `snapshot_revert` repairs the file from the
    snapshot's copy, but not after `snapshot_delete` removes the copy.

## Open questions

| Question | Status | Answer |
| -- | -- | -- |
| Does libvirt's firmware autoselection accept a user `<nvram template>` that no descriptor names? | Answered by [build probe 1](../research/2026-11-24-custom-templates-build-probes.md) | No, not on libvirt 12.0.0: `virsh define` refuses it for Secure Boot off and on. A VM from a captured template pins its firmware path with the explicit loader, as "Firmware in a VM's definition" describes. |

## Checks

- `delete_vm` and an expiry remove `<vm>.vars` and `<vm>.tpm`, and a VM the server keeps through an undefine keeps
  `<vm>.tpm`.
- A Windows 11 VM installed fresh through `create_vm`, with every update applied, shows Microsoft's 2023 certificate in
  its firmware database; it is captured, and a VM from the template boots with Secure Boot on, before and after
  `reset_vm`. `t-win11` cannot be captured, because its variables are not in the pool.
- A capture of a template VM gives a standalone qcow2: `qemu-img info --backing-chain` shows no backing file, and the
  source template's checksum is unchanged.
- An imported raw image of 4 GiB with 1 GiB of data occupies about 1 GiB in the pool.
- Each is refused: a qcow2 naming a backing file or an external data file, an encrypted qcow2, a raw file with the qcow2
  magic, an image outside the share directories or inside a pool, a capture of a VM in `manage_vms`, of a running VM or
  over the caps, `template_delete` of a config template or of a template in use, and a start, snapshot, disk change,
  reset, delete or expiry of a VM being captured.
- One imported image boots in three VMs: BIOS, UEFI without Secure Boot, and UEFI in setup mode with a TPM, where
  `sbctl status` reports setup mode.
- A shut-off UEFI VM's snapshot keeps a boot entry made after it: after the revert, the entry is gone.
- `reset_vm` leaves an empty TPM and the same UUID, and one with `keep_tpm` keeps a captured TPM object.
- A revert to a shut-off VM's snapshot removes a TPM object made after the snapshot.
- A start without the AppArmor rule is refused with a message that names it.
- A VM with `hibernate` resumes a process after `systemctl hibernate` and `start_vm`, and `vm_events` shows what libvirt
  reported.
- A Linux VM from a template shows `/dev/kvm`.
- A raw `disk_image` VM whose guest writes the qcow2 magic and a backing path to its disk is refused at capture.
- A `virsh start` of a VM under a live capture fails on the disk's write lock, and a change to the VM's variables during
  the copy fails the capture; a capture whose process is killed leaves a stale mark
  that the next call clears, and `template_delete` removes its volumes.
- With `agent_templates` on and no config template, the template tools are advertised and a VM with a lifetime
  expires.
- A revert killed between each pair of its steps leaves a journal that the next call names; a repeated revert
  completes it, and `abandon: true` restores the variables, also after the snapshot is deleted.
- Unit tests cover the record's parsing and checksum, the qcow2 header check on one buffer, the hole detection, the
  caps, the free-space figure, the template resolver, the mark helper, the SATA limit, the hardware defaults and limits,
  the `secure_boot` values, and the XML for each firmware mode and the captured form.
