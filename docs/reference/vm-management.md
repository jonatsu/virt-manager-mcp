# VM management

This page covers the tools that create, change, snapshot and delete VMs. [Tools](tools.md#create-change-and-delete-vms)
lists them with the setting that enables each.

## Turn management on

Every management operation is off by default. Turn on the ones you need in the `[manage]` section of the config file.
This example enables creating VMs, with a pool for their disks and a directory for install ISOs:

```toml
[manage]
create = true
disk_pool = "default"               # libvirt pool for new disks, required for create
iso_dirs = ["/var/lib/libvirt/iso"]
```

`create`, `delete`, `reconfigure` and `snapshots` each switch on one group of tools.
[`config.example.toml`](../../config.example.toml) lists every `[manage]` key with its default, including `manage_vms`,
`networks` and the `max_*` limits.

### Which VMs the tools act on

The management tools act on VMs this server created and on VMs listed in `manage_vms`. A VM that the server created
carries a marker in its libvirt metadata. While any management operation is on, the server treats such VMs as if they
were in `allowed_vms` and `power_vms`. An agent can then start them and use `exec` on them. Other VMs stay off limits.

`list_vms` shows `managed: true` for the VMs that the tools may act on. [Give agents their own test
VMs](../how-to/agent-test-vms.md) sets up a server whose agents see only such VMs.

## Create a VM

`create_vm` takes a name, `os` (`linux` or `windows`), vCPUs, memory, either a disk size or a disk image,
`firmware`, an optional [TPM 2.0](#tpm), an install ISO and a network. It also takes a second driver ISO, such as
`virtio-win.iso` for Windows, and up to four `extra_isos`, such as an answer-file ISO. The VM is created shut off.

Every VM gets a q35 machine with the host's CPU model, its vCPUs as the cores of one socket, and these devices:

- a system disk, which is a new qcow2 volume `<name>.qcow2` in `disk_pool` or a copy of an image
  ([below](#boot-from-a-disk-image)), on the virtio bus unless `disk_bus` says otherwise;
- a SATA CD-ROM that the VM boots from after the disk;
- a virtio network interface, the guest agent channel and a serial console;
- a display, SPICE by default;
- spare PCIe ports for hot-plugging;
- a balloon that reports guest memory every 5 seconds.

Every VM the server creates, here or from a template, also gets a panic device, which turns a guest crash into libvirt's
crashed event. Linux and Windows guests differ in three places:

| Item | Linux | Windows |
| -- | -- | -- |
| Panic device | `isa` | `hyperv` |
| Hyper-V enlightenments, the settings that improve how Windows runs under KVM | None | On |
| Clock | UTC | Local time |

### CD-ROMs

The driver ISO and each extra ISO are read-only SATA CD-ROMs after the install drive. The install drive is the only
CD-ROM the VM boots from. The q35 SATA controller has six ports, one per CD-ROM or SATA disk. A system disk with
`disk_bus: "sata"` uses one of them, and `create_vm` refuses a VM that would need a seventh.

### Boot from a disk image

`disk_gib` makes a new empty disk. `disk_image` instead makes the VM's system disk a copy of an image file on the host,
such as one built with a tool outside libvirt. The two are exclusive, and the call needs one of them. The image's own
virtual size is the disk's size, so it must fit `manage.max_disk_gib`.

The file must be a raw or qcow2 image inside `host_share_dirs`, and it may not lie in any libvirt storage pool's
directory. The server reads the format from the file: a qcow2 header means qcow2, and anything else is raw. Pass
`format: "raw"` to refuse a file that starts with the qcow2 magic instead of reading it as qcow2. The server refuses
these, naming the reason:

- a qcow2 image that names a backing file or an external data file, or that is encrypted, or whose file is longer
  than its virtual size plus 1/32 of it and 64 MiB, which holds data outside the disk, such as internal snapshots;
- a file in another image format, such as VMDK or VHD, and a compressed file, which you decompress first;
- a path outside `host_share_dirs`, including a symlink that leads out of it.

The copy runs inside the call, on its own libvirt connection and without the management lock, which the call takes only
to define the VM. It is sparse: runs of zeros in the image become holes, so a raw image costs about its data. The volume
is `<name>.img` for raw and `<name>.qcow2` for qcow2, in `disk_pool`, and the VM's definition names the format, so
libvirt never has to guess it. The copy belongs to the VM, and `delete_vm` removes it. The server refuses a volume of
that name that already exists, names it, and leaves it alone: remove it with the `virsh vol-delete` command in the
error. Before the copy starts, the call runs the same checks as a new empty disk, such as a leftover `<name>.vars` or
`<name>.tpm` and the TPM requirements, checks the pool's free space for an ordinary user, and reserves the most data the
copy may write. A parallel `create_vm` with `disk_image` is refused, naming the figures, when its reservation and those
of the copies running would pass the free space, and the copies running count toward `manage.max_vms`. The pool rescans
that the call makes, which libvirt refuses while another create runs on the pool, are tried again for up to 10 seconds.
After the copy, it rescans the pool, reads the volume back from libvirt, and deletes it and fails when libvirt shows a
backing file or another format. A failure at any step deletes the volume, and one that cannot delete it names the volume
and the `virsh vol-delete` command that removes it.

`limits.max_disk_image_gib`, 8 by default, caps the data in the image, which keeps the copy within a client's call
timeout. A larger image is refused. With `manage.agent_templates` on, the refusal advises importing it with
[`template_create`](#import-an-image-as-a-template) and making the VM from the template. The copy counts the data it
sends, and stops with an error and deletes the volume when that passes the smaller of the cap and the pool's free
space, which happens when the file grows after the check, or sits on a file system that compresses, such as btrfs or ZFS
with compression on, where a file's allocated size is less than the data it holds. `disk_bus` puts the system disk,
imported or new, on `virtio` (the default), `sata` or `usb`. SATA suits an installer or an image whose guest has no
virtio driver. A USB disk is attached as removable, as a flashed stick is.

### Firmware and Secure Boot

`firmware` is `uefi`, the default, or `bios`. A UEFI VM uses the host's OVMF firmware, which is the UEFI firmware for
QEMU virtual machines. Secure Boot refuses an installer that is not signed. `secure_boot` takes three values:

- `"on"`, the default, keeps Secure Boot on.
- `"off"` boots an unsigned installer.
- `"setup"` has Secure Boot firmware with no keys enrolled, so the guest can enrol its own.

`true` and `false` still mean `"on"` and `"off"`. `"off"` and `"setup"` need `firmware: "uefi"`. `describe_vm` and
`list_templates` report the mode as `secure_boot_mode`. Their `secure_boot` field is true only for `"on"`, so a VM in
setup mode reads `secure_boot: false` with `secure_boot_mode: "setup"`.

A UEFI VM keeps its firmware variables, such as boot entries and Secure Boot keys, as `<name>.vars` in `disk_pool`.
libvirt creates the file at the VM's first start, so it is absent until then. The server rescans the pool after each
start.

A `<name>.vars` that already exists in the pool, a leftover of an earlier VM, makes `create_vm` and
`create_vm_from_template` refuse the name. libvirt would give the new VM the old variables. The error names the command
that removes the file: `virsh vol-delete --pool <disk_pool> <name>.vars`.

### Boot one image under each firmware mode

An image you built boots under any mode that its boot loader supports. Make one VM per mode with `create_vm` and
`disk_image`, or import the image once with [`template_create`](#import-an-image-as-a-template) and make each VM with
`create_vm_from_template`, which takes the same `firmware` and `secure_boot` arguments. Give each VM its own name. The
modes differ in two arguments:

| Mode | `firmware` | `secure_boot` | What the guest sees |
| -- | -- | -- | -- |
| BIOS | `"bios"` | Leave it out. | A legacy BIOS. |
| UEFI without Secure Boot | `"uefi"` | `"off"` | UEFI that runs any boot loader. |
| UEFI with Secure Boot | `"uefi"` | `"on"`, the default | Microsoft's keys enrolled, so a boot loader that is not signed is refused. |
| UEFI in setup mode | `"uefi"` | `"setup"` | Secure Boot firmware with no keys enrolled, so the guest can enrol its own. |

Add `tpm: true` to give the VM an emulated TPM 2.0 in any UEFI mode, setup mode included. A TPM needs the
[host setup](#host-setup-for-a-tpm) below. The image has to boot under the firmware you choose. A guest in setup mode
reads the EFI variable `SetupMode` as 1 and `SecureBoot` as 0, and `sbctl status` reports setup mode. The server does
not look inside the image. `exec` and the file tools work only if the image runs the QEMU guest agent. Without it, use
the console and screen tools, which [Tools](tools.md#how-the-server-reaches-the-guest) lists.

### TPM

`tpm: true` gives a VM an emulated TPM 2.0 (a `tpm-crb` device backed by `swtpm`), which Windows 11 needs. The TPM state
is the volume `<name>.tpm` in `disk_pool`. It stays across reboots and shutdowns, and `delete_vm` deletes it with the
VM. A snapshot of a shut-off VM saves a copy of it, as [Snapshots](#variables-and-tpm-state) says. A template holds no
TPM state, so each VM made from one starts with new state, and a disk that is bound to a TPM, such as a BitLocker
volume, does not unlock in it. `reset_vm` gives a VM new TPM state unless you pass `keep_tpm`.

The server makes the state with `swtpm_setup`, which has no endorsement-key certificate. Windows 11 setup, BitLocker,
`sbctl` and measured boot work without one. Remote attestation, such as Intune enrolment, does not. A VM made before
the server kept TPM state in the pool keeps it in libvirt's own location, where a reset cannot clear it.

A leftover `<name>.tpm` from an earlier VM makes the create refuse the name and name the `virsh vol-delete` command
that removes it.

#### Host setup for a TPM

A host needs three things before a VM with a TPM can start:

- libvirt 10.10 or later, which can name a TPM state file in the domain XML.

- The `swtpm-tools` package. It provides `swtpm_setup`, which the server runs as its own user, and the `swtpm` user,
  whose uid and gid the server reads with `getent` and gives to the state volume. The volume has mode 0600.

- An AppArmor rule for swtpm. libvirt starts swtpm as the `swtpm` user, and swtpm's stock profile lets it write only
  under `/var/lib/libvirt/swtpm/` and `/var/lib/swtpm/`. Add this line to `/etc/apparmor.d/local/usr.bin.swtpm`, with
  your `disk_pool` directory in place of `<disk_pool directory>`:

  ```text
  owner <disk_pool directory>/*.tpm rwk,
  ```

  Then reload the swtpm profile as root: `apparmor_parser -r /etc/apparmor.d/usr.bin.swtpm`. The profile includes the
  local file, so the reload picks up the line.

Without the rule, `start_vm` fails and the refusal names the file and the line, because libvirt reports the failure of
`swtpm_setup` as a bare exit status. A state volume that the `swtpm` user does not own fails the same way. `create_vm`
makes the VM and its state whether or not the rule exists, so the failure shows at the first start.

### When a guest crashes

`manage.on_crash` is the crash action of every VM the server creates. With `preserve`, the default, a crashed VM stays
stopped in place and keeps its memory until you call `stop_vm` with `force: true`. With `destroy`, libvirt stops it.

### ISO paths

ISOs must be inside `iso_dirs`, resolved like `host_share_dirs`, symlinks included. QEMU, which runs as `libvirt-qemu`
or `qemu`, must be able to read them. `list_isos` lists the `.iso` files found there.

An ISO may not lie directly in the directory of a libvirt storage pool, because a directory pool lists the files
directly in its directory as its volumes. `create_vm` and `set_cdrom` check each ISO against every pool on the
connection and refuse one that is a pool's volume, naming the pool, so an agent cannot attach another VM's disk or a
template's disk as a CD-ROM. An `iso_dirs` entry may still be or hold a pool's directory, and an ISO in a subdirectory
of a pool's directory is accepted, which is where [the ISO directory in the how-to](../how-to/agent-test-vms.md) puts
them. `list_isos` lists the `.iso` files of the directories without this check.

### Disk references

The server creates VMs that reference their disks by file path, as virt-manager does, and not as volume-type sources
(`<source pool=… volume=…/>`).

## Display

`create_vm` takes `display`: `"spice"` (the default), `"vnc"` or `"both"`. One virtio video device serves both displays.
`screenshot`, `send_keys`, `type_text` and `mouse` work with either, a VNC-only VM included.

VNC listens on 127.0.0.1 only, on a port that libvirt picks at each start, and has no password, as SPICE has none.
`describe_vm` lists the display types and, while the VM runs, the VNC address and port. `start_vm` names the port in its
reply. A desktop client on the host connects to that address and port, also during an OS install.

`set_display` changes the display of a shut-off VM that the server may manage. It rewrites only the `<graphics>`
elements of the VM's persistent definition. When SPICE goes, it also rewrites the SPICE audio backend, which libvirt
refuses without SPICE. It refuses these cases:

- a running VM;
- a VM with saved state;
- a display the server did not write, naming the setting: another type than SPICE or VNC, a password, a fixed port, a
  listener other than loopback TCP, or any other setting, such as a SPICE clipboard rule or a keymap;
- removing SPICE from a VM with a `spicevmc` channel or a redirected USB device.

A VM may have a display password that someone set outside the server, for example with `virsh edit`. libvirt leaves that
password out of a definition unless it is asked for the security info, so every change that defines the VM again reads
the definition with it and keeps the password: the capture mark, `reset_vm`, the firmware record at a first start, a
vCPU change and `set_display`. The server logs and replies with none of that definition.

libvirt offers no RDP display, so enable RDP inside the guest instead. [Enable RDP in a
guest](../how-to/enable-rdp-in-a-guest.md) describes how.

## Hibernation

`create_vm` with `hibernate: true` turns suspend to disk on and leaves suspend to memory off. A guest that hibernates,
for example with `systemctl hibernate`, ends up shut off, and `start_vm` resumes it from its swap. `describe_vm` shows
`hibernate`.

> [!CAUTION]
> `reset_vm` and `delete_vm` discard the saved state of a hibernated VM without a warning.

libvirt keeps no saved state for a hibernated VM, so `vm_events` is where you see it: a `pmsuspended` event with the
reason disk comes just before the shutdown. The guest needs swap at least as large as its memory and the `resume`
settings of its own.

A UEFI VM with `hibernate` has its firmware named by path in its definition, not chosen by libvirt, because libvirt's
automatic choice refuses suspend to disk. `describe_vm` still reports the mode.

A Linux guest with `secure_boot` `"on"` runs under kernel lockdown, which refuses hibernation. Use `"off"` or `"setup"`
for a VM that has to hibernate. The server does not refuse the combination, because another guest may allow it.

## Disposable VMs from templates

A template is a qcow2 or raw volume in `disk_pool`, registered under a name, as [Terms](../concepts.md#terms) defines.
You register one in the config, or, with `manage.agent_templates` on, an agent registers one by importing an image or
capturing a VM. [Create a template by hand](../how-to/create-a-template-by-hand.md) builds and registers one, and
[`config.example.toml`](../../config.example.toml) lists the `[manage.templates.<name>]` keys.

> [!CAUTION]
> Never change or delete a template volume while VMs use it. Every VM made from it reads the volume as its
> backing file. [Update a template](../how-to/create-a-template-by-hand.md#update-a-template) says how to replace one
> safely.

`create_vm_from_template` makes a VM in seconds from a template. The VM gets a thin qcow2 overlay on the template, named
`<name>-g1.qcow2`, and a small read-only seed disk, `<name>-g1-seed.img`. The `g1` is the disk generation, a number that
`reset_vm` raises. cloud-init reads the seed disk for the VM's identity, and the VM's name is also its hostname. The
overlay is qcow2 even when the template is raw. A template with `seed = "none"`, which is the default for a Windows
template, gets no seed disk: its VMs have the overlay as their only disk, keep the template's hostname and identity,
and `reset_vm` makes no seed disk either. `seed = "nocloud"` on a Windows template gives it a seed disk, which only
cloudbase-init reads, and whether that works is not verified. By default the call starts the VM and waits
for the guest agent.

A VM takes the hardware its template records, which `list_templates` shows: memory, vCPUs, a TPM and hibernation.
Where the template records nothing, it gets 1024 MiB and 2 vCPUs, or the limit if that is lower. The call may override
each value:

- `vcpus` and `memory_mib` within `manage.max_vcpus`, `manage.max_memory_mib` and `manage.max_total_memory_mib`. A
  template that records more than a limit refuses the call and names the template and the limit, and the call can pass
  a lower value to make the VM anyway.
- `tpm` and `hibernate`, either way. A TPM needs libvirt 10.10 or later and the host set-up that `create_vm` with `tpm`
  needs, and the VM's TPM state is deleted with the VM, as for `create_vm`.
- `firmware` and `secure_boot`, with the values and rules `create_vm` has. `secure_boot` `"off"` or `"setup"` needs
  UEFI. The template's disk must boot under the firmware you choose. A template captured from a VM fixes both, as
  [Make a VM from a captured template](#make-a-vm-from-a-captured-template) says.
- `disk_gib`, which may grow the disk and never shrinks it below the template's size.
- `capture_id`, the ID that `list_templates` shows for an agent-made template. The call is refused when the template
  under that name has another ID now, so a VM is not made from a template that someone deleted and made again.

`manage.agent_templates`, which needs `manage.create`, is the switch for templates that agents make. While it is on,
the template tools are shown and expiry runs even when the config has no template, and the server reads the records of
agent-made templates from `disk_pool`. A record is the volume `tpl@<name>.meta`, a 64 KiB JSON document with its own
checksum, beside the template's disk `tpl@<name>.qcow2` or `tpl@<name>.img`. `template_create` writes them, for an
imported image and for a captured VM, as the next two sections describe.

### Import an image as a template

`template_create` imports an image from `host_share_dirs` as a template that `create_vm_from_template` makes VMs from.
It needs `manage.create` and `manage.agent_templates`, and read-only mode hides it. The call takes:

- `name`, by the hostname rule that config templates follow, which no config template and no other template in the pool
  may use;
- `image` and the optional `format: "raw"`, with the rules and refusals of [`disk_image`](#boot-from-a-disk-image),
  except that `limits.max_disk_image_gib` does not apply, because the copy runs in the background;
- `os`, and the hardware the template records, with the values and limits `create_vm` has: `firmware` (default
  `uefi`), `secure_boot`, `tpm`, `memory_mib`, `vcpus` and `hibernate`. `seed` is `"nocloud"` or `"none"`, and defaults
  to `"nocloud"` for Linux and `"none"` for Windows. A VM made from the template takes these values as its defaults,
  and the call that makes it may override them.

The call checks the request and the image first. Under the management lock it then checks the name, the caps and the
free space, and writes the template's record in state `building`, which claims the name. The copy runs in the background
on its own libvirt connection, sparse as a `disk_image` copy is, and ends with the same check of the new volume's first
bytes. Only then does the record say `ready`. Until then `list_templates` lists the template under `incomplete` with the
reason that the record says `building`. The call waits up to `limits.max_wait_secs`. It replies with the template when
the copy finishes in time, and otherwise with a transfer ID. `wait_for` with a lone `transfer_done` condition reports
how the copy ended, and its `vm` may name the template or be left out. The ID is also the template's ID in
`list_templates`.

Two caps limit the templates in the pool, and both count every template there, finished or not:

- `manage.max_templates`, 4 by default, is how many templates the pool may hold;
- `manage.max_template_gib`, 100 by default, is how much space their volumes may occupy together. It counts the space
  allocated on disk, not the disks' virtual sizes, so a mostly empty 80 GiB disk costs what it holds. It also counts
  the space that imports running have reserved, so that imports that start together cannot each pass it on what is on
  disk. An import that has already written some of its data counts twice, once as what it wrote and once as its
  reservation.

An import that would pass either is refused with the numbers, and so is one whose virtual size is above
`manage.max_disk_gib` or whose data does not fit the pool's free space for an ordinary user. An import counts toward
neither `manage.max_vms` nor `limits.max_disk_image_gib`, but it takes one of `limits.max_transfers`, and it shares
the free space with `disk_image` copies: it reserves the data the image held when it was checked, and a copy that
would pass the free space with the reservations running is refused, naming the figures. The upload stops with an
error and deletes the volume when it sends more data than that reservation, which happens when the file grows or
fills in after the check, or sits on a filesystem that compresses and so reports less data than it holds. The check
measures a file's data as the space allocated to it. On btrfs or ZFS with compression on, a compressible image
allocates less space than the data it holds, so it passes the check and fails during the copy. The error then says that
the file holds more data than its allocated size shows, as on a file system that compresses files. The stop stays: copy
the image to a directory on a file system without compression, put that directory in `host_share_dirs`, and name the
copy. The first MiB of a qcow2 image goes as data whatever it holds, and the reservation includes it. A call that
finds every transfer slot taken deletes its record again and is refused. Only one template copy, an import or a
capture, runs at a time (see [one template copy at a time](#one-template-copy-at-a-time)).

A failed copy deletes the volume and the record. When the server cannot delete one, the error names the volume and the
command that removes it: `template_delete` where `manage.delete` is on, and otherwise the `virsh vol-delete` command.
The server reads the record before it deletes or finishes it, and leaves one that carries another import's ID, which
the error names, because the name has passed to that import. A record that cannot be written as `ready`, because it
does not read back after two more tries, stays with the volume as an incomplete template, and the error names both and
how to remove them. The template has no firmware variables of its own: each VM made from it starts from the firmware's
stock variables, and may choose firmware and Secure Boot. Secure Boot certificate and revocation updates live in the
variables, so the stock ones may refuse an updated Windows boot manager. A captured template keeps the updates of the
VM it came from. The disk of every template must boot on a virtio disk.

`list_templates` returns an object with two lists. `templates` has each usable template's name, description, origin
(`config`, `captured` or `imported`), ID, OS, firmware, Secure Boot mode, seed choice, TPM, hibernation, memory,
vCPUs, `space_bytes` and `vms_using_it`. `space_bytes` is what the template's disk, and the firmware variables of a
captured UEFI template, occupy in the pool. `vms_using_it` counts the VMs this server made from it. The ID is the
capture or import that made an agent-made template, and null for a config template. Memory and vCPUs are null where
the template records none.

`incomplete` has the agent-made templates that cannot be used, each with its name and the reason: the record says
`building`, does not read, parse or match its checksum, or has a length other than 64 KiB; the disk is missing or both
disk volumes exist; a captured UEFI template lacks its `tpl@<name>.vars` volume; or a config template has the same name.
It is empty while `manage.agent_templates` is off.

A usable agent-made template has a record that says `ready` and every volume it needs. The server derives the volume
names from the template name and takes nothing from the record's other fields, so a record cannot point at another
volume. A config template, which has no record, keeps the volume it names.

`list_templates` hides a template that cannot be used and logs why, in these cases:

- its volume is missing, is neither qcow2 nor raw, or is attached to any VM. For an agent-made template the same
  reasons appear in `incomplete`;
- its seed is `nocloud` and its user data is unreadable, does not start with a `#cloud-config` line, or exceeds 1 MiB.

### A server that exits during a copy

libvirt before 12.8.0 deadlocks when a client's connection closes while a volume upload stream of that client is still
open. The bug is in libvirtd's main loop, and upstream fixed it in commit `9eb741a439` ("remote: fix daemon deadlock
when a stream event closes its client"). The symptom is that libvirtd stops answering every client, `virsh` and
virt-manager included, until you restart it. An open console stream can reach the same code.

The server avoids the bug when it ends in an orderly way. That covers the MCP client closing stdin, the end of the HTTP
server, and SIGTERM, SIGINT or SIGHUP on either transport. A server started with SIGHUP ignored, as `nohup` starts
one, keeps ignoring it and ends on the other signals only. The server first cancels every running copy that holds a
libvirt stream, which means template imports and `disk_image` uploads. Each copy fails at its next write with "the
server is shutting down", aborts its stream, and deletes the volume it made, and an import deletes its record too. A
copy that starts after the shutdown began is refused. The server also aborts every open console stream, and lets a
short stream, such as a screenshot or the read of a record, end. A `wait_for` stops polling.

The server waits up to 10 seconds in all for the copies and the console streams, and then exits. Work that has not
finished by then is left, and the log names it. An import that was left shows under `incomplete` in `list_templates`. A
second SIGINT, SIGTERM or SIGHUP during the wait skips it, and the server exits at once. On the HTTP transport, a signal
also stops the server without finishing the requests that still run.

SIGUSR1 is not a shutdown signal. The server reloads its config file when it receives it, as
[the configuration reference](configuration.md#reloading-the-config-file) describes.

A capture and a copy through the guest agent hold no libvirt stream, so the server does not wait for them. One that
runs at exit is left as before. A capture leaves its mark on the VM, and the next call on the VM clears the mark as
stale (see [capture a VM as a template](#capture-a-vm-as-a-template)).

A crash, `kill -9` or a power loss during an import still closes the connection with the stream open, so it can freeze
libvirtd on a libvirt before 12.8.0. Upgrade libvirt to 12.8.0 or later to remove the risk. On an older host, avoid
ending the server while an import runs, and restart libvirtd when it stops answering.

### Capture a VM as a template

`template_create` with `vm` instead of `image` captures a VM that this server created, as a template that
`create_vm_from_template` makes VMs from. It needs `manage.create` and `manage.agent_templates`, and read-only mode
hides it. The call takes the `name` of the new template, by the rules of an import, the `vm`, and optionally `seed`,
which defaults to `"nocloud"` for a Linux guest and `"none"` for a Windows one. It refuses `image`, `format`, `os`,
`firmware`, `secure_boot`, `tpm`, `memory_mib`, `vcpus` and `hibernate` beside `vm`, because the template takes the
operating system (Windows when the definition has Hyper-V enlightenments), firmware, Secure Boot mode, TPM, memory,
vCPUs, hibernation, machine type and disk bus from the VM's definition.

The template holds the boot disk as one standalone qcow2, with its backing chain merged and its internal snapshots
dropped, and, for a UEFI VM, a copy of the VM's own `<vm>.vars` as `tpl@<name>.vars`. It holds no seed disk, no CD-ROM
and no TPM state. Hardware that a record cannot hold, such as a `<hostdev>`, is left out, and the reply names it. A
hibernated guest carries its hibernation image in its swap, and a capture copies it, so shut such a guest down first.

The call refuses, with nothing changed, in these cases:

- the VM is not one that a create tool made, which includes a VM that only `manage_vms` lists, or it is not shut off;
- a live capture mark claims the VM, or a mark on it cannot be read;
- the VM is a UEFI one without a `<vm>.vars` volume in the pool, without the firmware record that the server writes at
  the VM's first start, or whose firmware code file no longer has the recorded SHA-256;
- the VM is a UEFI one whose `<vm>.vars` volume is not plain variables: libvirt reports it as anything but `raw`, shows
  a backing file for it, it holds more than 8 MiB, or its first 4 KiB begin like an image or container (qcow2, VMDK,
  QED, VHD, VHDX, VDI, UML COW, ploop, LUKS or compressed data). The guest writes that file, and a header with a
  backing file would make libvirt follow it into a host file or another VM's disk;
- the VM has no writable disk, or a writable disk besides the boot disk, or a boot disk whose format in its definition
  differs from the format libvirt reports for the volume, or a raw boot disk whose first 4 KiB begin with the qcow2
  magic, because libvirt would read such a disk as a qcow2 that names a backing file of the guest's choosing, or a boot
  disk outside `manage.disk_pool`, with a backing file outside it, or above `manage.max_disk_gib`;
- the name is in use, `manage.max_templates` or `manage.max_template_gib` would be passed, counting the space of the
  imports and captures that run, or the copy does not fit the pool's free space for an ordinary user. The estimate is
  the boot disk's allocated size with its backing chain, a quarter more and 64 MiB for qcow2's tables, but no more
  than the disk's virtual size with that room, and 8 MiB more for a UEFI VM's variables. The estimate is what the
  checks count and what the capture reserves while it copies. A chain with a compressed element, such as a compressed
  cloud image, takes more space as a standalone copy than it does stored, and can grow by more than a quarter, so the
  copy is not held to the estimate. Its size is checked once it has finished, and it is deleted only when it takes
  more than the disk's virtual size, a thirty-second more and 64 MiB, or more than the room left under
  `manage.max_template_gib` when the capture started (the cap less the templates in the pool, the imports and captures
  that were running, and the variables). The error names the limit that was passed. A copy can therefore take more
  free space than the capture reserved, by at most the gap between the estimate and the disk's largest size. For a
  large disk that holds little, that gap can be most of the pool's free space, which the pool's other volumes share;
- libvirt is older than 10.10.

Under the management lock the call takes the capture lock, one of 64 files `~/.cache/virtmanager-mcp/capture-NN.lock`
that a hash of the template's name selects. Two names that share a file refuse each other, which is safe. The call then
reads and checks the facts after a rescan of the pool, reserves the copy's space and the name, marks the VM with a
`capturing` attribute on its owner element, and writes the record in state `building`. The copy then runs in the
background on its own libvirt connection and holds the lock. It copies the boot disk and the variables, and fails the
capture when the disk's copy takes more than the disk's virtual size, a thirty-second more and 64 MiB for qcow2's own
tables, or more than the room left under `manage.max_template_gib`, or when the variables' copy takes more than 8 MiB.
It also confirms that the VM is still shut off and that the modification times of its disk and variables are those it
read when it marked the VM. Only then does the record say `ready`. The mark
goes, and the lock is let go. The call waits up to `limits.max_wait_secs` and replies with the template, or with a
transfer ID that `wait_for`'s `transfer_done` reports; the ID is also the template's ID in `list_templates`. A capture
takes one of `limits.max_transfers`, and a call that finds none free undoes the mark and the record before it refuses.

The `bytes` that `wait_for` reports for a running capture stay 0 until the disk copy ends, because libvirt reports no
progress of a volume copy.

While the mark is live, every call that changes the VM, including `start_vm` and `stop_vm`, and the expiry sweep,
refuses and names the template. A mark whose capture lock is free, in a process of the same account, is stale, and the
next call on the VM clears it. A process that cannot see the lock honours a mark for 24 hours. Other libvirt clients
ignore the mark, and the confirm step catches what they change.

A failed copy deletes the volumes it made and the record, and clears the mark. When the server cannot delete a volume,
the record stays so that `template_delete` finds the volume, and the error names both. A record that cannot be written
as `ready` stays with the volumes as an incomplete template, and the error says how to remove them. A copy that hangs
inside libvirt holds the capture lock until the server ends, and there is no cancel.

### Make a VM from a captured template

`create_vm_from_template` makes a VM from a template that `template_create` captured with `vm`, and the VM gets what
the capture recorded: the firmware and its Secure Boot mode, a copy of the template's UEFI variables, the machine
type, the bus of the boot disk and, as defaults, the TPM, memory, vCPUs and hibernation. A Windows template that
carries its Secure Boot certificates in its variables keeps them in every VM made from it. The call takes the same
parameters as for any template, and these rules differ:

- `firmware` and `secure_boot` are refused, because the variables belong to the firmware they were written under. To
  get another firmware, capture a VM that has it.
- `tpm`, `hibernate`, `vcpus`, `memory_mib` and `disk_gib` work as above. A recorded value above a limit refuses the
  call and names the limit. A template with `seed = "none"` gets no seed disk.
- The machine type and the disk bus come from the record. A machine type that is not `q35` or `pc-q35-` and a version
  is refused, because the record is not trusted and its value goes into the definition.
- libvirt must be 10.10 or later, which added the format of the variables template that the VM names.

A UEFI VM from a captured template is defined with an explicit loader and no firmware autoselection, because libvirt
12.0.0 refuses autoselection together with a variables template of the user's. There is no `firmware` attribute and no
`<firmware>` feature in its definition, and `describe_vm` shows the form:

```xml
<loader readonly='yes' secure='yes' type='pflash' format='raw'>CODE</loader>
<nvram template='POOL/tpl@<name>.vars' templateFormat='raw' format='raw'>POOL/<vm>.vars</nvram>
```

`CODE` is the firmware code file that the captured VM ran with. `<smm state='on'/>` joins the features whenever the
loader is `secure='yes'`, which is every Secure Boot mode but `"off"`: the Secure Boot builds of the code file need
SMM, and the `"off"` loader says `secure='no'`, so that `describe_vm` can tell the mode. libvirt creates
`<vm>.vars` from the template's variables at the VM's first start, so the VM begins with the template's
variables, and `<vm>.vars` is deleted with the VM like any other.

The server uses a code file only when a firmware descriptor names it. The descriptors are JSON files in QEMU's
firmware interop format, in `/usr/share/qemu/firmware` and `/etc/qemu/firmware`, where a file in `/etc` replaces the
one of the same name in `/usr/share` and an empty one disables it. A descriptor counts when its
`mapping.executable.filename` is the recorded path and all of these hold:

- its `mapping.device` is `flash`, and its `mapping.mode` is `split` or absent, which QEMU reads as `split`;
- its `mapping.executable.format` is `raw` or absent, which QEMU reads as `raw`, because the server writes the loader
  as raw;
- it has an `nvram-template`, and an `x86_64` entry in `targets`;
- its `features` suit the template's Secure Boot mode: `secure-boot` and `enrolled-keys` for `"on"`, `secure-boot`
  without `enrolled-keys` for `"setup"`, and no `secure-boot` for `"off"`. On a Debian host these are the descriptors
  for `OVMF_CODE_4M.ms.fd`, `OVMF_CODE_4M.secboot.fd` and `OVMF_CODE_4M.fd`.

A record that names any other path, a file in the pool included, or a file whose descriptor breaks a rule, is refused
without the file being opened, because anyone who can write the pool can forge a record. A forged record could otherwise
name a code file without Secure Boot for a template that says Secure Boot is on, and `describe_vm` would report it
falsely. A record whose `firmware_sha256` is not 64 hexadecimal characters, or whose `firmware_code` is not an absolute
path of at most 4096 bytes without control characters, is refused when the record is read. A code file that a
descriptor names but the host lacks is refused too, and the error says to install the firmware package or capture the
template again. Wherever a refusal or warning prints the recorded path or hash, it prints them with escapes.

When the code file exists but its SHA-256 differs from the record, for instance after an `ovmf` upgrade, the VM is
made and the reply carries a warning with both hashes, compared without regard to the case of the recorded hex. The
VM's owner element records the hash of the file it will run, so a capture of that VM later passes its own firmware
check.

The reply names the template's capture ID (`from capture 'ID'`), and the VM's owner element carries it as `capture_id`
besides the firmware code path and hash, so that the VM can be captured in turn. At the VM's first start the server
reads the code file that libvirt resolved and its SHA-256, and replaces the record in the owner element when either
differs from what the create wrote, as after an `ovmf` upgrade between the create and the start. The owner element is
never added at that point, and a VM without one gets no record.

`reset_vm` of such a VM is refused when the template under the VM's template name is not the capture the VM was made
from any more, because it was deleted and made again, or is a template with another ID. The error names both IDs and
says to delete the VM and make a new one. A reset would otherwise put the new template's disk under the old firmware
record and variables.

#### One template copy at a time

libvirt counts a volume copy as a job of its pool until the copy ends, and refuses a rescan of the pool meanwhile.
Every import and capture, every `create_vm` that checks the pool for leftovers, and the check of a finished copy would
otherwise fail or wait while a template copy runs. So one template copy, an import or a capture, runs at a time, and a
second `template_create` is refused at once with "another import or capture is copying a template; try again when it
finishes". The copy's own check of its result reads the first bytes of the new volume and needs no rescan. While a
template copy runs, `template_delete` and `snapshot_create` of a shut-off VM, which have to rescan the pool, are
refused at once with a message that names the template being copied. `create_vm` with a UEFI VM, a TPM or a
`disk_image`, and the first start of a UEFI VM, look for the files they check directly in the pool's directory instead,
so they are not held up, and a leftover file still refuses the create.

### Delete a template

`template_delete` deletes an agent-made template, finished, half-built or damaged. It needs `manage.agent_templates` and
`manage.delete`, and read-only mode hides it. The call takes the template's `name`, as `list_templates` shows it, in
either of its lists. Any agent may delete any agent-made template. A template from the config is refused, because the
operator owns it.

The call runs under the management lock, which `create_vm_from_template` also takes while it makes an overlay, so no VM
can be made from the template while the call checks and deletes. It then refuses, and deletes nothing, in these cases:

- A volume in any active storage pool, not only `manage.disk_pool`, names the template's disk as its backing file. The
  reply gives the count, and the server log names the volumes. Delete the VMs made from the template first.
- A volume of an active pool cannot be read, so the server cannot tell whether it backs onto the template. The reply
  names the volume and why.
- The record does not say `ready`, and an import or a capture of the template is under way: the transfer of an import
  runs, the `template_create` call that started the import or the capture holds the name and has not started the
  transfer yet, or the capture lock of the template is held. Wait for it with `wait_for` and a lone `transfer_done`
  condition. Once nothing runs, the same call deletes a template whose record says `building` or does not parse, and a
  template with no disk volume at all.
- The pool has no record `tpl@<name>.meta` for the name. Volumes that carry a template's name but have no record are no
  template: the reply names them and the `virsh vol-delete` commands that remove them.

The server deletes `tpl@<name>.qcow2` or `tpl@<name>.img`, then `tpl@<name>.vars` if it exists, and the record last. It
derives the volume names from the template name and takes nothing from the record, and it touches only volumes of
`manage.disk_pool`. Before it deletes anything, and again before it deletes the record, it reads the record and checks
that it still carries the ID it had at the start, so a name that another import claimed in between is left alone. A
volume that cannot be deleted stops the call and leaves the record, so `list_templates` still shows the template under
`incomplete`, and the same call again finishes the job.

The check sees only volumes that libvirt lists in its pools, so a disk outside every pool that backs onto a template is
invisible to it. It does not see an import that runs in another server process either.

### What sharing templates risks

Every agent that reaches the server sees every agent-made template, and any agent can delete one. A template that is
broken or has been tampered with spreads to every VM made from it. What those VMs print and what their guest agents
reply then reaches the context of every agent that uses them. Another agent can also delete a template and reuse its
name for different contents, which `capture_id` on `create_vm_from_template` catches. The record's checksum detects a
damaged record but proves nothing about who wrote it, because anyone who can write the pool can forge a volume.
`max_template_gib` can exceed the pool's free space. The free-space check covers that, but other users of the file
system can still fill the pool during a copy.

### Lifetime and expiry

With `lifetime_minutes`, at most `max_lifetime_minutes`, the server deletes the VM and its disks once the time has
passed. If the VM runs, the server powers it off first. Expiry works without `manage.delete`, because the lifetime is
your policy. It touches only VMs the server created that have an expiry.

Every running server checks for expired VMs once a minute. `virtmanager-mcp sweep` does one check and exits, for a
systemd timer when no server runs. The command:

- needs `manage.create` and a template source, which is a template in the config or `manage.agent_templates`, and
  refuses to run in read-only mode;
- exits 1 when any expired VM could not be deleted, so a timer records the failure.

A VM whose disk cannot be deleted stays, and the next sweep retries it. A running server's `vm_events` records its own
expiry as cause `expiry`, and an expiry by `virtmanager-mcp sweep` as `outside`.

### Reset a VM

> [!CAUTION]
> `reset_vm` discards everything written to the VM's disks, and its snapshots. It also discards the saved state
> of a hibernated VM.

`reset_vm` returns a VM made from a template to the template's state: new disks, no snapshots, and the same name, MAC
address, hardware and expiry. It also deletes the variables and TPM state saved with the removed snapshots and any
journal of an unfinished revert, and the reply names what it could not delete. A VM made by `create_vm` cannot be
reset. `reset_vm` needs `manage.delete` as well as `manage.create`, because a reset destroys disk state. A VM whose
owner element names a capture, which a VM made from a captured or imported template has, is not reset when its
template now has another capture ID or none: the template was replaced, so delete the VM and make a new one.

A reset also returns what a VM keeps outside its disks:

- A UEFI VM starts from its template's variables, so Secure Boot keys that the guest enrolled since the VM was made are
  gone, and so is a variable the guest wrote since then. A variable in the template's variables, such as one a captured
  VM wrote before its capture, stays. The reply says so. A test of Lanzaboote or TPM2 unlocking that relies on
  enrolled keys therefore does not use `reset_vm` between its steps.
- A VM whose TPM state is the `<vm>.tpm` volume in `disk_pool` gets new TPM state: the server makes it with
  `swtpm_setup` before it powers the VM off, so a failure refuses the reset with the VM running and the old file
  untouched. After the disks are replaced it deletes the old volume and creates it again, owned by the swtpm user with
  mode 0600. The UUID stays, and the VM is never undefined. The new state has a new endorsement key, and a TPM object
  made earlier is gone, so a disk that unlocks through the TPM no longer unlocks.
- `keep_tpm: true` keeps the TPM state, for a guest whose disk is bound to it. When the definition names `<vm>.tpm` and
  the pool has no such volume, the call is refused before anything changes, because the VM could not start; a reset
  without `keep_tpm` makes the file.
- When the replace fails, `reset_vm` returns an error that says whether the old file stays or the VM has no TPM state
  file, and leaves the VM shut off with its new disks and without the start that returns a UEFI VM's variables to the
  template's. A repeated `reset_vm` makes the file, also when it is missing, and returns the variables.
- A VM whose TPM state sits in libvirt's own location, as for a VM made before the server kept it in the pool, keeps
  it: a reset cannot clear it, and the reply says so.

## Change a VM

`configure_vm` changes vCPUs and memory in the persistent configuration. A running VM picks the change up at its next
boot. When the definition has a CPU topology, the change makes it one socket of that many cores.

`attach_disk` creates a new volume in `disk_pool` and attaches it, also while the VM is running.

> [!CAUTION]
> `detach_disk` deletes the volume as well, when it is in `disk_pool`. The VM must be shut off.

`set_cdrom` inserts or ejects ISOs. On a shut-off VM, a `target` of the form `sd<letter>` that no device uses adds a new
CD-ROM drive there, within the six SATA ports.

`attach_nic` and `detach_nic` add and remove interfaces on allowed networks. `describe_vm` shows targets and MAC
addresses.

## Snapshots

Snapshots are libvirt's internal qcow2 snapshots. A running VM's snapshot includes its memory.

libvirt refuses to snapshot a running UEFI VM on hosts whose OVMF firmware has no qcow2 NVRAM variant, such as Arch and
Ubuntu. Shut the VM down first. BIOS VMs work either way.

### Variables and TPM state

libvirt's snapshot covers the disk and, for a running VM, its memory. It does not cover the UEFI variables or the TPM
state, which are files. A snapshot of a shut-off VM therefore also copies them into `disk_pool`, in the same call:

| Volume | Holds |
| -- | -- |
| `<vm>@<snapshot>.vars` | The variables from `<vm>.vars`, when the VM's `<nvram>` names that volume's file. |
| `<vm>@<snapshot>.tpm` | The TPM state from `<vm>.tpm`, when the VM's TPM backend names that volume's file. |

A state is copied only when the VM's definition names exactly `<disk_pool directory>/<vm>.vars` or `<vm>.tpm`, so a
volume that the VM does not use is never copied. The copies carry the owner, group and mode of the original, which a TPM
state file needs; the server refuses a source whose owner or group is not a number, or whose mode has a setuid, setgid
or sticky bit. The reply names each copy it made. A VM that has such state somewhere else, such as variables in
libvirt's own directory, or whose pool volume is missing, is snapshotted as before, and the reply says which state was
not saved and why. A running VM's snapshot copies nothing, and the server has no pool to copy into when
`manage.disk_pool` is not set.

Only a VM that the server created has its state copied, because `snapshot_revert` restores state only for such a VM, and
the copy needs the management lock, which a VM without the server's owner element does not take. A VM in `manage_vms`
that the server did not create is snapshotted without copies, and the reply says that no variables or TPM state was
saved when the VM has some, so `snapshot_list` shows no saved state for it either.

The guest writes `<vm>.vars` and, as long as Secure Boot is off, can put the header of a qcow2 image that names a
backing file into it, which libvirt then reports as that image. A copy therefore checks its source before it makes a
volume, as a capture checks the variables: libvirt must report the volume as raw with no backing store, its capacity
may be at most 8 MiB for variables and 1 MiB for TPM state, and its first 4 KiB must not start like a qcow2, VMDK or
other image or container. A source that fails refuses the call, names the volume and the reason, and leaves no copy.
This holds for every copy the server makes of these files: a snapshot's, a revert's journal and the restore of a
revert. Where a copy replaces a state file, as the revert and the abandon do, the server checks the source before it
deletes the file, so a source that fails leaves the file as it is.

The server rescans the pool and checks the copies' names before it takes the snapshot, so
that the variables file libvirt makes at the VM's first start is found. While a template import or capture is copying,
libvirt refuses the rescan, and `snapshot_create` fails without a snapshot; run it again once the copy ends. A copy that
exists already under a snapshot's name, left by a failed delete or a snapshot removed outside the server, refuses the
call and is named; `snapshot_delete` with that name removes it.

A failed copy deletes the libvirt snapshot and every copy made for it. `snapshot_delete` deletes the snapshot's copies.
For a snapshot that libvirt no longer has, it still deletes the copies of that name and says that the snapshot did not
exist; with no copies it reports the snapshot as not found. `delete_vm` and the expiry sweep delete the copies of every
snapshot of the VM, and every other copy that the pool holds for it, including copies whose snapshot is gone. The sweep
keeps a VM whose copies it could not delete, and retries it. Each copy is found by the name the server builds from the
VM and snapshot names, never by a name prefix, so another VM's volumes and a template's stay. `snapshot_create` refuses
a VM named `tpl`, because `tpl@<name>.vars` is the variables of a template named `<name>`. `reset_vm` removes every
snapshot of the VM, so it deletes the copies of those snapshots and any journal by the same derived names, after it has
put the new disks into the definition and before the start, and the reply names anything it could not delete. A create
that finds such a copy or journal in the pool, left by an earlier VM of the same name, is refused and names the volumes,
because a revert would write the old copy into the new VM. While a template import or capture copies, libvirt refuses
the rescan of the pool, and the check then reads libvirt's cached listing, which holds the copies and journals this
server made, so a create does not wait for the copy. A snapshot that finds a copy under its own name is refused
the same way, whether or not the VM has its state file in the pool.

`snapshot_list` shows the kinds of state each snapshot has in `saved_state` (`variables`, `tpm`), and a second block
names copies that belong to no snapshot or to a revert that was cut short. `describe_vm` shows
`snapshots_with_saved_state`, `saved_state_volumes` and `unfinished_reverts`.

### Revert and its journal

`snapshot_revert` of a shut-off VM restores the disk, and the variables and TPM state from the snapshot's copies. A
snapshot that has no copy of a state the VM keeps in the pool reverts the disk only, and the reply says which state was
not restored. The same holds for a state that the VM keeps outside the pool, and for a VM the server did not create,
which reverts its disk only. A state file is written back only when the definition names it as `<vm>.vars` or `<vm>.tpm`
in the pool.

A running VM whose snapshot has copies is refused with the advice to run `stop_vm` first: libvirt stops the VM inside
the revert call, so the server has no step in which to copy the files. A snapshot without copies still reverts a
running VM, and a revert to a snapshot that was taken while the VM ran is unchanged.

Before it changes a state file, the revert writes the file's current content in full to a journal,
`<vm>@@revert@<snapshot>.vars` or `.tpm`, reads it back, and never overwrites a journal that exists. It then replaces
the state file with the snapshot's copy (libvirt clones onto no existing name, and an upload over a longer volume leaves
the old tail, so the file is deleted and cloned again), reverts the disk, and deletes the journal. When the disk revert
or a copy fails, the journal is copied back and deleted, and the error says so.

A revert that was cut short, such as by a killed server, leaves the journal. While it exists, every call that changes
the VM except `delete_vm`, `reset_vm`, `stop_vm` and the expiry sweep is refused, and the error names the snapshot.
`stop_vm` writes no state, and the revert, the abandon and `delete_vm` all ask for a stopped VM, so a VM that runs while
a journal exists, started outside the server, must stay stoppable. Calls that only read, such as `describe_vm` and
`snapshot_list`, show the journal and are not refused. Two calls end it:

- `snapshot_revert` to the same snapshot completes the revert from where it stopped. Before it goes on, it compares
  each journal with the state file it protects: the file must equal its journal (not replaced yet) or the snapshot's
  copy (replaced already). A journal that matches neither, such as one that failed its read-back and could not be
  deleted, or a clone that was cut off, is refused and named, and nothing changes. The state file may also have
  changed since the journal was written, for example because the VM ran outside the server.
- `snapshot_revert` with `abandon: true` copies the journal's content back into the state files and deletes the journal.
  It needs no snapshot, so it works once the snapshot is deleted, and it leaves the disk as it is: libvirt cannot undo a
  disk revert that has happened. It needs the VM shut off. When a state has no journal, because the revert had deleted
  it already, the reply names that state and says what it holds. `abandon` writes the journal back without a check, so
  it is wrong for a journal that is not whole, and for one that a `reset_vm` left behind because its cleanup failed,
  whose state is from before the reset. `reset_vm` and `delete_vm` delete the journal with the VM's other volumes, and a
  repeated `reset_vm` clears it.

The copy back of a rollback writes every state file first and deletes the journals after, in the reverse order of
their writing, so that a stop in the middle leaves the journals of the first states, as a stop in the middle of the
writing does. A rollback that cannot finish lists each state file that is missing or holds the snapshot's content, and
the journals that stay.

A journal of one snapshot refuses a revert to another. `delete_vm`, `reset_vm` and the expiry sweep delete the journal
with the VM's other volumes, so a journal never keeps a VM alive. A journal is a volume in `disk_pool`, and the server
finds it by the name it derives from the VM and snapshot names, never by a prefix. A VM with no variables and no TPM
state reverts without the pool when the pool cannot be read; every other call that the journal check covers refuses on
a pool it cannot read, because a journal in it could not be ruled out.

> [!CAUTION]
> `snapshot_revert` discards the changes made since the snapshot.

## Delete a VM

> [!CAUTION]
> `delete_vm` cannot be undone. It also discards the saved state of a hibernated VM.

`delete_vm` needs the VM to be shut off. It removes the VM with its snapshots, firmware variables and TPM state, deletes
the variables and TPM state saved with its snapshots, and deletes the VM's disks that are volumes in `disk_pool`. It
never deletes disks elsewhere or ISOs. It also keeps a UEFI variables file or TPM state that the VM's definition names
anywhere but as the VM's own `<vm>.vars` or `<vm>.tpm` directly in `disk_pool`. That covers files outside the pool, such
as the variables of a VM virt-manager made in libvirt's own directory, and files in the pool that belong to another VM
or a template, which a definition written by hand can name. The reply names each kept file. Expiry keeps them the same
way. The same applies to VMs in `manage_vms`.

## Limits

`max_vcpus`, `max_memory_mib` and `max_disk_gib` apply to create and reconfigure; for `disk_image`, `max_disk_gib`
applies to the image's virtual size. `max_vms` caps how many VMs the server created may exist at once.

When you set `max_total_memory_mib`, it caps the memory of every VM the server created that runs, is paused or is
suspended, taken together. Every start of such a VM checks it. That covers `start_vm`, `create_vm_from_template`,
`reset_vm`, and a revert to a running or paused snapshot, which counts the snapshot's memory. A start that would pass
the cap is refused, and the error names the running VMs. The server refuses a VM larger than the cap at create and
reconfigure. Other VMs on the host do not count.

### Sharing between sessions

`max_vms` holds across every server process and `sweep` command of one account, such as several Claude Code sessions.
The calls that make a VM, and the calls that change a VM the server created, take the lock file
`~/.cache/virtmanager-mcp/manage.lock`. They wait up to 30 seconds for another operation to release it.

A call that changes a VM the server did not create, such as one in `manage_vms` or `power_vms`, takes no lock.
`start_vm` and `stop_vm` on such a VM need no usable `HOME`. Processes that run as different accounts, or with a
different `HOME`, do not share the lock.
