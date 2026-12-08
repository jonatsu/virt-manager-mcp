# How virtmanager-mcp decides what an agent can reach

The operator's config file grants an agent access to VMs, host directories and operations. Nothing outside that
grant is reachable, and every setting starts closed. This page explains the parts of the grant, the VMs the server
owns, and the terms the rest of the documentation uses. [`config.example.toml`](../config.example.toml) lists every
key with its default.

## The grant has three layers

**Seeing a VM.** `allowed_vms` names the VMs an agent can see and work in, or `"*"` for every VM on the host. A VM
that the list leaves out is hidden: `list_vms` doesn't show it, and every other tool refuses it as not in
`allowed_vms`. While VM management is on, the VMs the server created stay visible too.

**Starting and stopping a VM.** `power_vms` names the visible VMs that `start_vm` and `stop_vm` may act on.

**Managing VMs.** The `[manage]` table switches each kind of operation on separately: `create`, `delete`,
`reconfigure` and `snapshots`. All of them are off by default. The management tools act only on VMs the server
created and on existing VMs listed in both `allowed_vms` and `manage_vms`.

Host directories have a grant of their own. Copies into a VM read only from `host_share_dirs`, or from the project
directory when `share_project_dir` is on. Copies out of a VM write only into `host_pull_dirs`. With `read_only` on,
the server hides every tool that changes a VM or the host, whatever the rest of the config says.

## The server owns the VMs it creates

When a create tool makes a VM, the server writes an owner marker into the VM's libvirt metadata. Only the create tools
write it, and no tool adds it to an existing VM, so an agent can't claim a VM the operator didn't give it. The marker
is how the server tells its own VMs apart:

- `max_vms` caps how many of them exist at once, across every server process of the same user.
- Deleting one removes only its disks in the configured `disk_pool`, never a volume in another pool.
- A VM made from a template can be given a lifetime. When the lifetime ends, the server deletes the VM and its disks,
  even when `manage.delete` is off. The lifetime is the operator's policy, capped by `max_lifetime_minutes`, and it
  applies only to owned VMs that have one.

## Guardrails sit at the edge of the grant

Inside the grant, an agent can do what the operator could do in virt-manager. The guardrails sit where the grant
ends, and each stays in proportion to the risk it covers. To protect a granted VM that is worth keeping, take a
snapshot: the server prefers recovery to refusal. The [project goals](goals.md) state this rule.

## Terms

The documentation uses these words in one sense each:

- **Image:** a file that holds an operating system or its installer, wherever it comes from: an installer ISO, a cloud
  image, or a disk image a build produced.
- **Volume:** a file in a libvirt storage pool. The VMs the server creates keep their disks as volumes in
  `manage.disk_pool`.
- **Template:** a name that points at a qcow2 or raw volume in `manage.disk_pool`, the template volume, and says how
  the server makes VMs from it. Two templates can share one volume, for example one for each boot mode. Each VM gets a
  thin overlay on the volume, so the template volume never changes. A template comes from one of three routes.
  The operator copies an image into the pool and registers it with a `[manage.templates.<name>]` entry in the config.
  Or, with `manage.agent_templates` on, an agent imports an image with `template_create` and `image`, or captures a
  shut-off VM that the server created with `template_create` and `vm`, which copies the VM's boot disk and, for a UEFI
  VM, its variables; the server records either one in the pool. `template_delete` removes a template that agents made.
- **Screenshot:** a picture of a VM's screen. It is never called an image.
