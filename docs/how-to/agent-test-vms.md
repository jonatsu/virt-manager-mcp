# Give agents their own test VMs, and none of yours

This guide sets up the server so that agents can create, install, run and delete their own VMs, while every VM you
already have stays hidden from them. The agents boot installer ISOs that you or they place in one directory, under
UEFI.

To make VMs from templates instead of installing from ISOs, read only "What you need" and "Create the storage pool"
below. Then follow [Create a template by hand](create-a-template-by-hand.md).

The server marks each VM it creates as its own, in the VM's libvirt metadata. While any management operation is on, it
treats its own VMs as if they were listed in `allowed_vms` and `power_vms`. So you do not need to know the names of the
agents' VMs in advance, and `allowed_vms` can stay empty. No tool can add that mark to a VM the server did not create.

> [!CAUTION]
> Every agent that reaches this server shares the VMs it creates. Through a shared MCP proxy, any session can stop or
> delete a VM that another session made. The config below sets `delete = true`. Leave it off if sessions must not delete
> each other's VMs; a VM with a lifetime is still deleted when its lifetime ends.

## What you need

- A Linux host with libvirt and QEMU/KVM, the server installed, and your user in the `libvirt` group. That group is
  effectively root on the host. [Before you start](../../README.md#before-you-start) in the README says more.
- `virsh`, which is in the `libvirt-clients` package on Debian and Ubuntu.
- `sudo`, once, to create the ISO directory.
- A libvirt storage pool of type `dir` for the agents' disks. "Create the storage pool" below makes one.
- The user and group QEMU runs as. On Debian and Ubuntu they are `libvirt-qemu` and `kvm`, which this guide uses. Other
  distributions name them differently, and the user can be `qemu`.

## Create the storage pool

The server keeps the disks of the VMs it creates in a libvirt storage pool of type `dir`, the pool the config names as
`manage.disk_pool`. Create one if you have none. This guide and
[Create a template by hand](create-a-template-by-hand.md) call it `agent-vms`. If a pool of that name exists, skip the
commands and use it.

```sh
virsh -c qemu:///system pool-define-as agent-vms dir --target /var/lib/libvirt/images/agent-vms
virsh -c qemu:///system pool-build agent-vms
virsh -c qemu:///system pool-start agent-vms
virsh -c qemu:///system pool-autostart agent-vms
```

`virsh -c qemu:///system pool-info agent-vms` now reports `State: running`.

## Prepare the ISO directory

1. Create a directory for installer ISOs that you own, outside your home directory:

   ```sh
   sudo install -d -o "$USER" -g "$USER" -m 755 /var/lib/libvirt/images/vm-isos
   ```

   QEMU runs as another user under `qemu:///system`. It cannot open an ISO inside a home directory that gives other
   users no access, which is the usual case.

   Keep this directory out of every libvirt storage pool. The server refuses an ISO that lies directly in a pool's
   directory, because that file is one of the pool's volumes. virt-manager makes such a pool when you browse to a
   directory in its file dialog, so check with `virsh -c qemu:///system pool-list --all --details`. If a pool uses the
   directory, put the ISOs in a subdirectory and name that in `iso_dirs`.

2. Put each installer ISO into that directory. You and the agents can do so without sudo. To download Debian's network
   installer, run these commands. They read the file name from Debian's checksum list, so they need no version number:

   ```sh
   cd /var/lib/libvirt/images/vm-isos
   base=https://cdimage.debian.org/debian-cd/current/amd64/iso-cd
   curl -fLO "$base/SHA256SUMS"
   iso=$(awk '$2 ~ /^debian-[0-9.]+-amd64-netinst\.iso$/ { print $2 }' SHA256SUMS)
   curl -fLO "$base/$iso"
   sha256sum --check --ignore-missing SHA256SUMS
   ```

   The last command prints `OK` after the file name. If it prints `FAILED`, delete the ISO and download it again. The
   check finds a damaged download. [Verifying authenticity of Debian images](https://www.debian.org/CD/verify) shows how
   to check that the file is Debian's.

   To use an ISO that is already a volume in a pool, copy it out instead:

   ```sh
   virsh -c qemu:///system vol-download --pool agent-vms debian-13-netinst.iso \
     /var/lib/libvirt/images/vm-isos/debian-13-netinst.iso
   ```

## Inspect the pool with virsh, not ls

The pool directory belongs to `root` with mode `0711`, the mode `pool-build` gives a `dir` pool, and each volume has
mode `0600`. `ls` therefore cannot list the pool or read its volumes. Use libvirt's commands instead:

```sh
virsh -c qemu:///system vol-list agent-vms                # names and paths
virsh -c qemu:///system vol-info --pool agent-vms NAME    # size and space used on disk
virsh -c qemu:///system vol-download --pool agent-vms NAME FILE
virsh -c qemu:///system vol-delete --pool agent-vms NAME
```

A new volume belongs to `root`. When a VM starts with it, libvirt gives it to the user QEMU runs as, so some volumes in
the list belong to `root` and others to `libvirt-qemu`.

## Replace an ISO

libvirt gives an ISO in the ISO directory to the user QEMU runs as, `libvirt-qemu:kvm` on Debian and Ubuntu, at the
first start of a VM that uses it. The file stays that way after the VM stops. You can still read it through the `kvm`
group and delete it, because you own the directory, but you cannot overwrite it. To replace an ISO:

1. Eject the old file from every VM that holds it in a CD-ROM, for example with `set_cdrom`.
2. Delete the old file from the ISO directory.
3. Copy the new file in under the same name.

A copy you make gets the mode your umask allows, such as `640` with umask `0027`. QEMU reads it anyway, because libvirt
changes its owner first.

## Write the config

1. Add these keys to `~/.config/virtmanager-mcp/config.toml`. Keep the file if it exists, such as the one the README's
   Quick start writes, and leave its `allowed_vms` and `power_vms` lines as they are. A file with no such lines, or with
   empty lists, hides all of your existing VMs from agents. The default `uri` is `qemu:///system`. If the file already
   has a `[manage]` table, add the keys to it instead of a second table, because TOML allows each table once:

   ```toml
   [manage]
   create = true
   delete = true                                  # deletes only disks in disk_pool, of VMs the server created
   reconfigure = true
   snapshots = true
   manage_vms = []
   disk_pool = "agent-vms"
   iso_dirs = ["/var/lib/libvirt/images/vm-isos"]
   networks = ["default"]
   max_vms = 2
   max_vcpus = 2
   max_memory_mib = 4096
   max_total_memory_mib = 6144
   max_disk_gib = 40
   ```

   Set `max_total_memory_mib` to the memory your host can spare for the agents' VMs. It caps the memory of all the VMs
   the server created that run at once, so one large VM, such as Windows, and one small one can share it. The
   `iso_dirs` entry is the directory from step 1 of "Prepare the ISO directory". Any directory that QEMU can read
   works.

2. If you want agents to wait for text on a VM's screen, such as an installer's prompt, add
   `VIRTMANAGER_OCR_DOWNLOAD=1` to the server's environment.
   [Install, update and remove the OCR models](ocr-models.md) describes this and the alternative.

3. Restart the server, or the client or proxy that starts it, so it reads the new file. With Claude Code, start a new
   session.

When the server starts with an empty `allowed_vms`, it logs that only VMs it creates will be accessible. The server
writes its log to standard error, and `RUST_LOG` sets how much it writes. Your MCP client decides where that output
goes; with `--transport http` it appears in the terminal where you started the server. If the log says that no VM will
be accessible instead, the server did not read this file. Check that the file is at the default path, or name it with
`--config`. The server refuses to start on a file with an unknown key.

## Check it

Ask an agent to do each step, and check its answer:

1. `list_vms` answers with an empty list and the note `No accessible VMs.` If it shows your VMs, `allowed_vms` is not
   empty. A VM that you listed on purpose, such as `my-vm` from the README's Quick start, shows too.
2. `list_isos` shows the ISOs in `/var/lib/libvirt/images/vm-isos`. If it shows none, check that `iso_dirs` names the
   directory exactly and that the files end in `.iso`.
3. `create_vm` with one of those ISOs, `firmware: "uefi"` and `secure_boot: "off"` creates a VM that is shut off. Keep
   Secure Boot on for an installer that is signed for it.
4. `start_vm` boots it, and `screenshot` shows the installer. If QEMU cannot open the ISO, check that every directory
   on its path lets other users in.
5. `stop_vm` with `force: true` shuts it off, and `delete_vm` removes the VM and its disk. `delete_vm` needs a shut-off
   VM. Afterwards
   `virsh -c qemu:///system vol-list agent-vms` no longer lists the VM's volume.

An installer without the QEMU guest agent can only be driven through the screen tools and, where it writes to one, the
serial console, which [Screen and input](../reference/screen-and-input.md) covers. `exec` and the file tools work once
the running system has the guest agent.

## Make disposable VMs from a template

A template gives agents a running VM with the guest agent in seconds, instead of an install from an ISO. Its disk is a
volume in the pool you created above, such as `/var/lib/libvirt/images/agent-vms/tpl-debian13.qcow2`, and you inspect
it with the `virsh vol-*` commands above. [Create a template by hand](create-a-template-by-hand.md) builds a template
and registers it.

## Let agents make templates

Agents can also make templates themselves, for an image they built or a VM they prepared. Add these keys to the
`[manage]` table of the config, which already has `create = true`:

```toml
[manage]
agent_templates = true # needs create = true
max_templates = 4      # most templates the pool holds, finished or not
max_template_gib = 100 # most GiB they occupy together, counted as allocated on disk
```

With the switch on, `template_create` imports a raw or qcow2 image from `host_share_dirs`, or captures a shut-off VM
that the server created. `template_delete` removes a template again, and it needs `delete = true` too, which the config
above sets. The template tools are shown even when the config has no template of its own. An import or a capture that
would pass either cap is refused with the numbers, and so is one that does not fit the pool's free space. An image must
lie in a directory in `host_share_dirs`, so importing one needs that setting too, as [File
transfer](../reference/file-transfer.md#push-directories) describes.

Every agent that reaches the server shares these templates, and any agent can delete any of them.
[VM management](../reference/vm-management.md#what-sharing-templates-risks) describes the risk and the checks that
limit it. A VM with a TPM, whether made from a template or not, needs the
[host setup for a TPM](../reference/vm-management.md#host-setup-for-a-tpm).

## Know what agents can reach

Agents reach only the VMs this server created, the volumes in `disk_pool`, the ISOs in `iso_dirs`, and the files in
`host_share_dirs`, which they can import as images. Guests on
libvirt's `default` network get NAT addresses that the host can reach directly, so `vm_addresses` gives an address for
SSH from the host.
