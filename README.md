# virtmanager-mcp

virtmanager-mcp lets AI agents create, run and work inside VMs on a Linux host that runs QEMU/KVM through libvirt.
You grant the agent the VMs and operations it may use, and nothing else on the host is reachable. An agent given
`virsh` instead could reach every VM and storage pool, because libvirt's system connection is effectively root.

It is a server for the [Model Context Protocol](https://modelcontextprotocol.io) (MCP), the standard way AI agents
such as Claude Code call tools. Agents can make VMs from templates, installer ISOs or built disk images, snapshot and
delete them, and also work in VMs you already have. Inside a VM they run commands, read the serial console, see the
screen and type, and find out why something failed, even in a guest with no network. They copy files between host and
guest without passing them through their own context. Guests can be Linux or Windows.

## Is it for you?

It fits if you run libvirt on a Linux host and want agents to do real work in VMs: test software or configurations on
other operating systems, install an OS from an ISO, or use a VM you already have, without handing the agent the whole
host.

It is not for you if:

- your VMs run on another hypervisor, such as VirtualBox, VMware, Hyper-V or Proxmox's own API, or in a cloud;
- the libvirt host is a different machine from the one that runs the server: remote hosts are not supported;
- you want a graphical VM manager: use [virt-manager](https://virt-manager.org);
- people who don't trust each other share the host.

## What agents can do

| Task | Main tools | Needs |
| -- | -- | -- |
| Run commands and work with files in a guest | `exec`, `job_start`, `read_file`, `write_file`, `list_dir` | the QEMU guest agent in the guest |
| Move files and directories between host and guest | `copy_to_vm`, `copy_dir_to_vm`, `copy_from_vm`, `copy_dir_from_vm` | host directories in the config |
| Watch and drive a guest without a guest agent | `console_read`, `console_write`, `screenshot`, `type_text`, `mouse`, `wait_for` | a serial console or a display |
| See what is happening | `list_vms`, `vm_addresses`, `vm_events`, `vm_stats` | nothing |
| Start and stop VMs | `start_vm`, `stop_vm` | the VM in `power_vms` |
| Create, change, snapshot and delete VMs | `create_vm`, `create_vm_from_template`, `configure_vm`, `snapshot_create`, `delete_vm` | `[manage]` switched on in the config |
| Keep an imported image or a prepared VM as a template | `template_create`, `template_delete` | `manage.agent_templates` switched on in the config |

The [tools reference](docs/reference/tools.md) lists every tool.

### What it looks like

This session ran on the test bed: an agent makes a disposable Debian VM from a template, runs a command in it, and
deletes it. Each `###` line is a tool call with its arguments, followed by the server's reply. The create call
returns once the guest agent answers, which took 13 seconds in a timed run on the same host.

```text
### create_vm_from_template {"name": "t-demo", "template": "debian13", "lifetime_minutes": 30}
created VM 't-demo' from template 'debian13' (2 vCPUs, 1024 MiB, 3 GiB disk agent-vms/t-demo-g1.qcow2); network 'default'; it expires at 1796060943 (Unix time, in 30 minutes) and is then deleted; started; console captured from boot (generation 1796059143001); guest agent is responding

### exec {"vm": "t-demo", "command": "uname -sr; . /etc/os-release; echo $PRETTY_NAME"}
{"pid":840,"exit_code":0,"signal":null,"timed_out":false,"kill_attempted":false,"stdout_truncated":false,"stderr_truncated":false}
--- stdout ---
Linux 6.12.115+deb13.1-cloud-amd64
Debian GNU/Linux 13 (trixie)

--- stderr ---

### stop_vm {"vm": "t-demo", "force": true}
VM 't-demo' is shut off

### delete_vm {"vm": "t-demo"}
deleted VM 't-demo'; deleted disk /var/lib/libvirt/images/agent-vms/t-demo-g1.qcow2; deleted disk /var/lib/libvirt/images/agent-vms/t-demo-g1-seed.img
```

The disk `t-demo-g1.qcow2` is the VM's overlay: a thin qcow2 disk on the template that holds only this VM's changes. The
`g1` is the disk generation, a number that `reset_vm` raises when it gives the VM new disks. `t-demo-g1-seed.img` is the
seed disk, a small read-only disk that carries the VM's hostname to cloud-init, the tool that Linux cloud images run at
first boot. A template is a name that points at a disk volume the server makes VMs from. You register one in the config,
or an agent registers one by capturing a VM or importing an image. [Terms](docs/concepts.md#terms) defines template,
image and volume.

## Before you start

You need:

- a Linux x86_64 host with libvirt and QEMU/KVM, using the `qemu:///system` connection, which is the only one tested;
- your user in the `libvirt` group. **Membership of the `libvirt` group is effectively root on the host**, so grant it
  only to a user you would trust with root;
- the QEMU guest agent in each guest where agents should run commands or copy files. [Set up a
  guest](docs/how-to/set-up-a-guest.md) shows how for Linux and Windows.

## Install

Install a release build, or build from source. Either way, the host needs the libvirt client library at run time. The
package is `libvirt0` on Debian and Ubuntu, `libvirt-libs` on Fedora and `libvirt` on Arch.

### From a release

Each release publishes an x86_64 Linux tarball and its SHA-256 checksum on the
[releases page](https://github.com/jonatsu/virt-manager-mcp/releases). The binary links dynamically against the libvirt
and glibc of GitHub's `ubuntu-latest` runner. Download both files, check the checksum, and unpack the tarball:

```sh
version=0.7.0
name=virtmanager-mcp-$version-x86_64-linux-gnu
base=https://github.com/jonatsu/virt-manager-mcp/releases/download/v$version
curl -fLO $base/$name.tar.gz -O $base/$name.tar.gz.sha256
sha256sum -c $name.tar.gz.sha256
tar -xzf $name.tar.gz
```

Copy the `virtmanager-mcp` binary from the unpacked directory to a directory on your `PATH`, such as `~/.local/bin`.
Then check that it runs:

```sh
mkdir -p ~/.local/bin
cp $name/virtmanager-mcp ~/.local/bin/
virtmanager-mcp --version
```

The command prints the version. If it says `command not found`, `~/.local/bin` is not on your `PATH`: use another
directory that is. The unpacked directory also holds `config.example.toml`, the helper scripts and the documentation
for that version.

### From source

Install Rust 1.94 or later and the libvirt development files: `libvirt-dev` on Debian and Ubuntu, `libvirt-devel` on
Fedora, or `libvirt` on Arch. Then build the binary:

```sh
cargo build --release --locked   # binary: target/release/virtmanager-mcp
```

Copy the binary to a directory on your `PATH` and run `virtmanager-mcp --version`, as in the release steps above.

## Quick start: let an agent use a VM you have

These steps assume Claude Code. [Connect an MCP client](docs/how-to/connect-an-mcp-client.md) covers other clients and
the HTTP transport.

1. Add your user to the `libvirt` group, then log in again, so that the shell that starts Claude Code has the group:

   ```sh
   sudo usermod -aG libvirt $USER
   ```

2. Install and start the QEMU guest agent in the VM, as [Set up a guest](docs/how-to/set-up-a-guest.md) shows. Stop
   before its last section: that check needs the server, so step 6 runs it.

3. Grant the VM in a config file. No VM is reachable until the config lists it. List your VMs and their names with
   `virsh -c qemu:///system list --all`. Set `vm` in the first line below to the name in the Name column. The commands
   write the file only when it does not exist yet. If it exists, they say so, and you add the two lines to it
   yourself, above any `[table]` header:

   ```sh
   vm=my-vm
   mkdir -p ~/.config/virtmanager-mcp
   f=~/.config/virtmanager-mcp/config.toml
   if [ -e "$f" ]; then
     echo "$f exists: add allowed_vms and power_vms to it yourself"
   else
     printf 'allowed_vms = ["%s"]\npower_vms = ["%s"]\n' "$vm" "$vm" > "$f"
     echo "wrote $f"
   fi
   ```

   The steps below call the VM `my-vm`.

4. Register the server with Claude Code. It talks to the client over stdio:

   ```sh
   claude mcp add virtmanager -- virtmanager-mcp
   ```

   Then run `claude mcp list`. It shows a status for each server, and `virtmanager` should read `✔ Connected`. If it
   reads `✘ Failed to connect`, run `virtmanager-mcp --version` in the same shell to check that the binary is on your
   `PATH`. Inside a Claude Code session, `/mcp` shows the same status. An open session may not list a server you added
   after it started, so start a new Claude Code session before the next step.

5. Ask the agent to list your VMs. It answers with the `list_vms` tool, and shows `my-vm`.

6. Start `my-vm` if it is shut off: ask the agent to start it, which `power_vms` allows. Wait for the guest to boot,
   then ask the agent to run `uname -a` in `my-vm`. On a Windows guest, ask for `hostname` instead. The agent calls
   `exec`. It works when the reply shows `"exit_code":0` and, under `--- stdout ---`, the guest's kernel line. If the
   call fails, or `list_vms` shows `guest_agent: false`, follow
   [Check that the agent works](docs/how-to/set-up-a-guest.md#check-that-the-agent-works).

To let agents create VMs of their own, start with
[Create the storage pool](docs/how-to/agent-test-vms.md#create-the-storage-pool). For disposable VMs from templates,
then follow [Create a template by hand](docs/how-to/create-a-template-by-hand.md). For VMs installed from ISOs,
continue with [Give agents their own test VMs, and none of yours](docs/how-to/agent-test-vms.md).

## Learn more

- [Documentation index](docs/README.md): every page, by task.
- [How the server decides what an agent can reach](docs/concepts.md): the grant, the VMs the server owns, and the
  terms image, volume and template.
- [Configuration](docs/reference/configuration.md): where the config file lives, command-line flags and environment
  variables. [`config.example.toml`](config.example.toml) documents every key with its default.

## Getting help

Search the [issues](https://github.com/jonatsu/virt-manager-mcp/issues) first, then open one with your host's
distribution, libvirt version and the server's log. Report a vulnerability privately, as [SECURITY.md](SECURITY.md)
describes.

## Upgrading

Until 1.0, a release that raises the minor version, such as 0.4 to 0.5, can break your config or the tools.
[CHANGELOG.md](CHANGELOG.md) opens each breaking change with `Breaking:` and says what to do. Read it before you
upgrade.

## Project

- [LICENSE](LICENSE): GPL-2.0-only. The project began as a fork of
  [KubeRl/MCP-Server-For-VirtManager-AI](https://github.com/KubeRl/MCP-Server-For-VirtManager-AI).
- [CONTRIBUTING.md](CONTRIBUTING.md): how to send a change.
- [Project goals](docs/goals.md): what the project is for, its constraints and scope.
- [ROADMAP.md](ROADMAP.md): where the project is going.
