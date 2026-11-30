# Create a template by hand

A template is a qcow2 volume in `manage.disk_pool`, registered under a name, that the server makes VMs from. Each VM
gets a thin overlay on the template and a small seed disk that sets its identity, so the template itself never changes.
[Terms](../concepts.md#terms) defines template, image and volume.

`scripts/make-template.sh` builds a template from the official Debian 13 cloud image. It installs the QEMU guest agent
and cleans the image's cloud-init state and machine ID. The script covers Debian 13 only. Templates for other systems,
and templates that agents make from VMs, are an open item in the [roadmap](../plans/fork-roadmap.md), outcome 5.

This guide builds the volume, registers it, checks it and shows how to replace it.

## What you need

- A libvirt host, with access to `qemu:///system` through membership of the `libvirt` group.
- The storage pool the server uses for disks. [Give agents their own test VMs](agent-test-vms.md) creates `agent-vms`.
- Network access, for the image download and for the guest's package install.
- These commands: `virsh`, `virt-install`, `curl`, `sha512sum`, `xorriso`, `jq` and `base64`. On Debian and Ubuntu,
  install `libvirt-clients`, `virt-install`, `curl`, `xorriso` and `jq` with `apt`. `sha512sum` and `base64` come with
  `coreutils`.

## Build the volume

Run the script on the libvirt host:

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

## Register the template

Add the pool, the switch that allows creating VMs, and one table per template to the config file,
`~/.config/virtmanager-mcp/config.toml` by default:

```toml
[manage]
create = true
delete = true           # also needed for reset_vm
disk_pool = "agent-vms"

[manage.templates.debian13]
volume = "tpl-debian13.qcow2" # qcow2 volume in disk_pool
firmware = "bios"             # or "uefi"; os = "linux" (default) or "windows"
# secure_boot = "off"                                # UEFI only: "on" (default), "off" or "setup"
description = "Debian 13 with qemu-guest-agent"
# user_data = "/etc/virtmanager-mcp/debian13.yaml"   # optional cloud-config for every new VM
```

`create = true` and `disk_pool` are required: the template tools appear only while `manage.create` is on and at least
one template is configured, and `manage.create` needs `manage.disk_pool`. `reset_vm`, which
returns a VM to its template's state, also needs `manage.delete`, which `delete = true` sets.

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
| `volume` | The name of a qcow2 volume in `disk_pool`. A name, not a path. | Required |
| `os` | `"linux"` or `"windows"`. | `"linux"` |
| `firmware` | `"bios"` or `"uefi"`. | `"bios"` |
| `secure_boot` | UEFI only. `"on"`, `"off"` for a boot loader that is not signed, or `"setup"` for firmware with no keys enrolled. `true` and `false` also work, as `"on"` and `"off"`. | `"on"` |
| `description` | The text `list_templates` shows. | Empty |
| `user_data` | The path of a cloud-config file that goes into the seed of every new VM. Its first line must be `#cloud-config`, and it must not exceed 1 MiB. | Only the `#cloud-config` line |

The template name is the table name. It uses lowercase letters, digits and hyphens, starts with a letter, does not end
with a hyphen, and has at most 63 characters, the rule for a hostname. The server refuses to start when a name or a
`volume` breaks these rules, or when `secure_boot` is `"off"` or `"setup"` with `firmware = "bios"`.

`max_lifetime_minutes` in `[manage]` sets the longest lifetime an agent may give a VM made from a template.
[`config.example.toml`](../../config.example.toml) shows its default. Restart the server, or the client or proxy that
starts it, so it reads the file.

## Check it

Ask an agent to call `list_templates`. It lists each usable template with its description, `os`, `firmware`,
`secure_boot_mode` and the number of VMs made from it.

The server checks a template every time it uses it, and hides one that fails. A template is hidden when:

- its volume is missing from `disk_pool` or is not qcow2;
- its volume is attached to any VM as a disk;
- its `user_data` file cannot be read, does not start with a `#cloud-config` line, or exceeds 1 MiB.

The server log says why a template is hidden, and the server logs each such template at startup.

Then ask the agent to call `create_vm_from_template` with a template name, a VM name and `lifetime_minutes: 60`. The
reply reports that the guest agent responds. The VM's name follows the hostname rule above and is also its hostname
inside the guest. The VM gets a thin qcow2 overlay on the template, `<name>-g1.qcow2`, and a small read-only seed disk,
`<name>-g1-seed.img`, that cloud-init reads for the VM's identity. The server starts the VM and waits for the guest
agent unless the call says otherwise. After the lifetime, the server deletes the VM and its disks.
[VM management](../reference/vm-management.md) covers expiry and `reset_vm`.

## Update a template

> [!CAUTION]
> Never change, boot or delete a template volume while VMs use it. Every VM made from a template reads the template
> volume as its backing file, so doing so corrupts all of them.

To update a template:

1. Build a new volume under a new name, such as `tpl-debian13-2.qcow2`.
2. Change `volume` in the template table to the new name, and restart the server.
3. Delete the old volume once no VM uses it.
