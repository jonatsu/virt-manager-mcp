# Create a template by hand

A template is a qcow2 or raw volume in `manage.disk_pool`, registered under a name, that the server makes VMs from. Each
VM gets an overlay on the template and, unless the template says otherwise, a seed disk, so the template itself never
changes. The overlay is a thin qcow2 disk that holds only that VM's changes and reads everything else from the template,
its backing file. The seed disk is a small read-only disk that carries the VM's hostname and your optional cloud-config
to the guest, where cloud-init reads it. cloud-init is the tool that Linux cloud images run at first boot.
[Terms](../concepts.md#terms) defines template, image and volume.

`scripts/make-template.sh` builds a template from the official Debian 13 cloud image. It installs the QEMU guest agent
and cleans the image's cloud-init state and machine ID. The script covers Debian 13 only. You can register a volume you
built another way. [What a template volume must hold](#what-a-template-volume-must-hold) says what it needs.

This guide covers templates that you register in the config. With `manage.agent_templates` on, agents can also make
templates themselves, from an image on the host or from a VM they created. [Let agents make
templates](agent-test-vms.md#let-agents-make-templates) turns that on, and
[VM management](../reference/vm-management.md#import-an-image-as-a-template) describes the calls.

This guide builds the volume, states what a volume must hold, registers it, checks it and shows how to replace it.

## What you need

- A libvirt host, with access to `qemu:///system` through membership of the `libvirt` group.
- The storage pool the server uses for disks. [Create the storage pool](agent-test-vms.md#create-the-storage-pool)
  makes `agent-vms`, the pool this guide uses.
- Network access, for the image download and for the guest's package install.
- The libvirt `default` network, running. The build VM uses it for the package install.
  `virsh -c qemu:///system net-list` lists it with the state `active`. If it is missing, `net-list --all` shows whether
  it exists but is stopped. Start a stopped one with `virsh -c qemu:///system net-start default`.
- These commands: `virsh`, `virt-install`, `curl`, `sha512sum`, `xorriso`, `jq` and `base64`. On Debian and Ubuntu,
  install `libvirt-clients`, `virt-install`, `curl`, `xorriso` and `jq` with `apt`. `sha512sum` and `base64` come with
  `coreutils`.

## Build the volume

Run the script on the libvirt host, from the directory that holds `scripts/`. That is the root of the repository
checkout, or the unpacked release directory, which ships `scripts/make-template.sh`:

```sh
scripts/make-template.sh --pool agent-vms --volume tpl-debian13.qcow2
```

It takes about a minute. The script also accepts these options:

- `--uri URI` sets the libvirt connection, `qemu:///system` by default.
- `--cache DIR` sets the download directory, `$XDG_CACHE_HOME/virtmanager-mcp/images` by default, or
  `~/.cache/virtmanager-mcp/images` when `XDG_CACHE_HOME` is unset.

If `virt-install` fails with a missing `gi` module because a version manager's Python shadows the system one, run the
script with `VIRT_INSTALL="/usr/bin/python3 /usr/bin/virt-install"`.

The script:

1. downloads `debian-13-genericcloud-amd64.qcow2` into the download directory and checks it against the Debian
   `SHA512SUMS`;
2. uploads it as the new volume, refusing a name that already exists;
3. boots it once as the temporary VM `t-tpl-build`, with 1 vCPU, 1 GiB and a seed that installs and enables
   `qemu-guest-agent`;
4. runs `cloud-init clean --logs --machine-id` in the guest, so each VM made from the template gets its own identity;
5. shuts the guest down and removes the temporary VM and its seed volume.

On any failure it removes the unfinished volume and the temporary VM, so a half-built template never stays in the pool.
The last line of a successful run says that the template volume is ready.

### If the build stops

- The downloaded image does not match `SHA512SUMS`: the script stops before it creates a volume, so nothing is left in
  the pool. Run it again.

- The script reports that the volume already exists: it never rebuilds a template in place. Choose another volume name,
  or delete the old volume once no VM uses it.

- The script reports that the domain `t-tpl-build` or the volume `t-tpl-build-seed.iso` exists: a killed run left them
  behind. A script that ends normally, or on an interrupt or termination signal, removes them itself. A run killed
  without a chance to clean up, such as with `kill -KILL`, leaves them. Remove them, and delete the unfinished template
  volume too if that run created it:

  ```sh
  virsh -c qemu:///system destroy t-tpl-build
  virsh -c qemu:///system undefine t-tpl-build
  virsh -c qemu:///system vol-delete --pool agent-vms t-tpl-build-seed.iso
  virsh -c qemu:///system vol-delete --pool agent-vms tpl-debian13.qcow2
  ```

  `destroy` reports an error when the temporary VM is not running. Go on with the next command. Never delete a volume
  that existed before the run: it may be a finished template.

## What a template volume must hold

The script builds a volume that meets these requirements. Meet them yourself for any other system. The server checks the
volume in the pool, then defines the VM around it. It does not look inside the guest, so a volume that passes the checks
can still boot without the hostname or the guest agent.

- The disk. The volume is a qcow2 or raw volume in `manage.disk_pool`, and no VM uses it as a disk. The overlay is
  always qcow2, and it names the volume's format for its backing file, so a raw template needs no conversion.
  Registration names the volume, not a path. The VM boots from its overlay alone, with no installer ISO. It is a q35
  machine with a virtio disk and a virtio network interface, so the guest needs drivers for both. The `firmware` key
  must match how the volume boots, BIOS or UEFI.
- The seed disk, unless the template sets `seed = "none"`. It is a 2 MiB raw disk, formatted FAT12 and labelled
  `CIDATA`, with two files in its root directory. `meta-data` holds `instance-id`, which is the VM's UUID and its disk
  generation, and `local-hostname`, which is the VM's name. `user-data` holds the template's `user_data` file, or only
  the line `#cloud-config` when the template sets none. This is the layout of the NoCloud data source, the one
  cloud-init reads from a disk.
- A reader for the seed. The guest must read the seed, or its hostname and `user_data` have no effect. cloud-init does
  this, and the server's code names no other reader. The server doesn't check that the guest has one. An image with no
  reader gains nothing from a seed: set `seed = "none"`, and every VM keeps the hostname and identity the volume holds.
  The volume must then hold no per-machine state, because two VMs from it would share a machine ID and host keys.
- A clean first-boot state. cloud-init uses the instance ID to tell a first boot from a later one, and each VM gets a
  new ID. Run `cloud-init clean --logs --machine-id` as the last step in the guest, as the script does, then shut the
  guest down. It removes cloud-init's stored state, so every VM boots like a new instance. It also resets
  `/etc/machine-id` on a systemd guest, so each VM makes its own machine ID. The
  [cloud-init CLI reference](https://docs.cloud-init.io/en/latest/reference/cli.html) describes both options. A guest
  without cloud-init needs the equivalent: no machine ID or other per-machine state in the volume.
- The guest agent. Every VM has the agent's virtio channel, but only an agent running in the guest answers it.
  `create_vm_from_template` and `reset_vm` wait for it after they start the VM: 60 seconds unless the call sets
  `wait_for_agent_secs`, at most 300. The reply says whether it answered. A silent agent doesn't fail the call, but
  `exec` and the file tools need it. [Set up a guest](set-up-a-guest.md) shows how to install it.

`os = "windows"` changes only how the server defines the VM. It turns on the Hyper-V enlightenments, uses the `hyperv`
panic device instead of `isa`, and sets the guest clock to local time instead of UTC. [VM
management](../reference/vm-management.md) lists the three. A Windows template has `seed = "none"` by default, because
Windows shows the seed as a stray drive. `seed = "nocloud"` on a Windows template opts into the seed, which only
cloudbase-init reads. The [Windows capture record](../research/2026-12-08-windows-captured-template.md) shows a template
captured with `template_create` from a VM the server created, whose cloudbase-init set the new VM's hostname from the
seed. A Windows volume prepared by hand, and whether it needs a sysprep step, is untested.

## Register the template

Add the pool, the switch that allows creating VMs, and one table per template to the config file,
`~/.config/virtmanager-mcp/config.toml` by default. If the file already has a `[manage]` table, add the keys to it
instead of a second table, because TOML allows each table once:

```toml
[manage]
create = true
delete = true           # also needed for reset_vm
disk_pool = "agent-vms"
networks = ["default"]  # optional: without it, VMs get no network interface

[manage.templates.debian13]
volume = "tpl-debian13.qcow2" # qcow2 or raw volume in disk_pool
firmware = "bios"             # or "uefi"; os = "linux" (default) or "windows"
# secure_boot = "off"                                # UEFI only: "on" (default), "off" or "setup"
description = "Debian 13 with qemu-guest-agent"
# user_data = "/etc/virtmanager-mcp/debian13.yaml"   # optional cloud-config for every new VM
# seed = "none"                                      # no seed disk: a VM keeps the template's hostname
# memory_mib = 2048                                  # optional hardware: also vcpus, tpm and hibernate
```

`create = true` and `disk_pool` are required: the template tools appear only while `manage.create` is on and a template
exists, either one in the config or `manage.agent_templates` for templates that agents make, and `manage.create` needs
`manage.disk_pool`. `reset_vm`, which returns a VM to its template's state, also needs `manage.delete`, which
`delete = true` sets.

The Debian cloud image boots under both BIOS and UEFI, and its boot loader is signed for Secure Boot. One volume can
therefore serve one template per boot mode:

```toml
[manage.templates.debian13-uefi]
volume = "tpl-debian13.qcow2"
firmware = "uefi"
description = "Debian 13, UEFI boot with Secure Boot"

[manage.templates.debian13-uefi-nosb]
volume = "tpl-debian13.qcow2"
firmware = "uefi"
secure_boot = "off"
description = "Debian 13, UEFI boot without Secure Boot"
```

A template table takes these keys:

| Key | Meaning | Default |
| -- | -- | -- |
| `volume` | The name of a qcow2 or raw volume in `disk_pool`. A name, not a path. | Required |
| `os` | `"linux"` or `"windows"`. | `"linux"` |
| `firmware` | `"bios"` or `"uefi"`. | `"bios"` |
| `secure_boot` | UEFI only. `"on"`, `"off"` for a boot loader that is not signed, or `"setup"` for firmware with no keys enrolled. `true` and `false` also work, as `"on"` and `"off"`. | `"on"` |
| `description` | The text `list_templates` shows. | Empty |
| `seed` | `"nocloud"` gives each new VM a seed disk with its hostname. `"none"` gives it none, so it keeps the template's hostname and identity, and `user_data` is refused. | `"nocloud"` for Linux, `"none"` for Windows |
| `user_data` | The path of a cloud-config file that goes into the seed of every new VM. Its first line must be `#cloud-config`, and it must not exceed 1 MiB. | Only the `#cloud-config` line |
| `memory_mib` | The memory of a new VM in MiB, at least 256. | 1024, or `max_memory_mib` if lower |
| `vcpus` | The vCPUs of a new VM. | 2, or `max_vcpus` if lower |
| `tpm` | Gives a new VM an emulated TPM 2.0. Windows 11 needs one. The host needs the [TPM setup](../reference/vm-management.md#host-setup-for-a-tpm). | `false` |
| `hibernate` | Lets a new VM hibernate, as `hibernate` does for `create_vm`. | `false` |

The template name is the table name. It uses lowercase letters, digits and hyphens, starts with a letter, does not end
with a hyphen, and has at most 63 characters, the rule for a hostname. The server refuses to start when a name or a
`volume` breaks these rules, when `secure_boot` is `"off"` or `"setup"` with `firmware = "bios"`, when `user_data` is
set and the template's seed is `"none"`, or when `vcpus` is 0 or `memory_mib` is below 256. A `vcpus` or `memory_mib`
above the limits is not refused at start-up, because the limits may change: the call that makes a VM from the template
is refused and names the limit.

`networks` is optional for templates. Without `manage.networks`, a VM made from a template gets no network interface.
Its guest agent still works, because the agent talks to the host over its own virtio channel, not over a network. With
the key, the VM joins the first listed network unless the call names another listed one.

`max_lifetime_minutes` in `[manage]` sets the longest lifetime an agent may give a VM made from a template.
[`config.example.toml`](../../config.example.toml) shows its default.

The server reads the file when it starts and again when it receives SIGUSR1. To apply an added or changed template to a
running server, send the signal:

```sh
pkill -USR1 -x virtmanager-mcp
```

Then read the server's log. A good reload logs `config reloaded from <file>: applied manage.templates`. A file that
fails a check changes nothing, and the log says why and ends with `keeping the running config`. Reloading does not
apply the first template of a config that had none, or the removal of the last, because they change the tool list. The
log then says `needs a restart`. For that case, and for any other key, start a new session with Claude Code, which
starts the server again. With another client, restart the client, or the proxy that starts the server. [The
configuration reference](../reference/configuration.md#reloading-the-config-file) lists what a reload applies.

## Check it

Ask an agent to call `list_templates`. It lists each usable template with its description, `os`, `firmware`,
`secure_boot_mode`, `seed`, `tpm`, `hibernate`, `memory_mib` and `vcpus` (null where the template records none) and the
number of VMs made from it.

The server checks a template every time it uses it, and hides one that fails. A template is hidden when:

- its volume is missing from `disk_pool`, or is neither qcow2 nor raw;
- its volume is attached to any VM as a disk;
- its seed is `"nocloud"` and its `user_data` file cannot be read, does not start with a `#cloud-config` line, or
  exceeds 1 MiB.

The server log says why a template is hidden, and the server logs each such template at startup.

Then ask the agent to call `create_vm_from_template` with a template name, a VM name and `lifetime_minutes: 60`. The
reply reports that the guest agent responds. The VM's name follows the hostname rule above and is also its hostname
inside the guest. The VM's overlay is `<name>-g1.qcow2`, and its seed disk is `<name>-g1-seed.img`, which a template
with `seed = "none"` does not make. The `g1` is the disk generation, a number that `reset_vm` raises when it gives the
VM new disks. The server starts the VM and waits for the guest agent unless the call says otherwise. After the lifetime,
the server deletes the VM and its disks. [VM management](../reference/vm-management.md) covers expiry and `reset_vm`.

## Update a template

> [!CAUTION]
> Never change, boot or delete a template volume while VMs use it. Every VM made from a template reads the template
> volume as its backing file, so doing so corrupts all of them.

To update a template:

1. Build a new volume under a new name, such as `tpl-debian13-2.qcow2`.
2. Change `volume` in the template table to the new name, and reload the config with `pkill -USR1 -x virtmanager-mcp`.
3. Delete the old volume once no VM uses it.
