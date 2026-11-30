# Set up a guest

The QEMU guest agent is a service inside the guest that the host reaches through a virtio-serial channel, a virtual
serial port between host and guest. The server uses it to run commands and to read, write and copy files. It also lists
directories, reports guest information and runs jobs, the long commands that `job_start` runs detached.
[Tools](../reference/tools.md) names the tools that need it. A guest without the agent can still be driven through the
screen and console tools.

This guide gives the guest an agent channel and installs the agent, on Linux and on Windows. A VM that this server
creates already has the channel. To reach a guest's desktop over the network, see
[Enable RDP in a guest](enable-rdp-in-a-guest.md).

## Add the guest agent channel

virt-manager adds a guest agent channel automatically for new VMs. Check the XML (*Details → Overview → XML*) for:

```xml
<channel type="unix">
  <target type="virtio" name="org.qemu.guest_agent.0"/>
</channel>
```

If it is missing, add it (*Add Hardware → Channel → org.qemu.guest_agent.0*) and power-cycle the VM.

Without virt-manager, check from the host's shell instead:

```sh
virsh -c qemu:///system dumpxml VM_NAME | grep org.qemu.guest_agent
```

Replace `VM_NAME` with the VM's name from `virsh -c qemu:///system list --all`. The command prints the channel's
`<target type='virtio' name='org.qemu.guest_agent.0' ...>` line when the channel exists, and nothing when it is missing.
To add a missing channel, run `virsh -c qemu:///system edit VM_NAME`, paste the XML above inside the `<devices>`
element, and power-cycle the VM.

## Linux guest

### Install the agent

Run the commands in this section in a shell inside the guest. Open one in the VM's console window in virt-manager, or
over SSH. `virsh -c qemu:///system console VM_NAME` also works once the guest has a serial login, which "Enable the
serial console" below sets up.

Install the package for your distribution:

- On Debian and Ubuntu, run `sudo apt install qemu-guest-agent`.
- On Fedora, RHEL and its derivatives, run `sudo dnf install qemu-guest-agent`.
- On Arch, run `sudo pacman -S qemu-guest-agent`.

Then start the agent and enable it at boot:

```sh
sudo systemctl enable --now qemu-guest-agent
```

### Unblock `guest-exec` and file operations on RHEL

On RHEL, CentOS, Rocky Linux and AlmaLinux, the packaged agent blocks `guest-exec` and the file operations by default.
`exec` and the file tools need them, and `write_file` and `copy_to_vm` also run commands through `guest-exec`, so
unblock all of them:

1. Open `/etc/sysconfig/qemu-ga` and find the line that filters the agent's commands. It takes one of three forms,
   depending on the release:

   - `FILTER_RPC_ARGS="--allow-rpcs=..."`, the default on RHEL 9. Add the commands below it lacks to the list.
   - `FILTER_RPC_ARGS="--block-rpcs=..."`. Remove the commands below from the list.
   - `BLACKLIST_RPC=...`, on RHEL 7 and 8. Remove the commands below from the list.

   The commands are `guest-exec`, `guest-exec-status`, `guest-file-open`, `guest-file-close`, `guest-file-read`,
   `guest-file-write`, `guest-file-seek` and `guest-file-flush`.

2. Restart the agent:

   ```sh
   sudo systemctl restart qemu-guest-agent
   ```

### Enable the serial console

The `console_*` tools need a serial console with a login. The default virt-manager VM has a `pty` serial console. Enable
a login on it with:

```sh
sudo systemctl enable --now serial-getty@ttyS0.service
```

To also see kernel and boot messages there, add `console=ttyS0` to the kernel command line.

Then [check that the agent works](#check-that-the-agent-works), once the server is set up.

## Windows guest

### Install the drivers and the agent

1. Download `virtio-win.iso` from
   [`fedorapeople.org`](https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/stable-virtio/virtio-win.iso).
   The [virtio-win download page][virtio-win] lists the other builds. To attach the ISO with the server's tools, put it
   in a directory listed in `manage.iso_dirs`.
2. Attach the ISO to the VM as a CD-ROM. In virt-manager, add it as a CD-ROM device. For a VM the server manages, an
   agent can use `set_cdrom`, and `create_vm` takes the ISO as its driver ISO.
3. In the guest, open the CD-ROM drive and run `virtio-win-guest-tools.exe`. The installer adds the virtio drivers,
   among them the VirtIO serial driver, and the QEMU Guest Agent service
   ([virtio-win-guest-tools-installer][installer]).
4. Check that the QEMU Guest Agent service is running (`services.msc`).

Then [check that the agent works](#check-that-the-agent-works), once the server is set up. If it does not answer after
the install, power the VM off and on.

### What differs from Linux

`exec` defaults to PowerShell on Windows, and `shell: "cmd"` is also available. `list_dir` and `stat_path` need
PowerShell. Windows does not offer a serial console login by default, so use `exec` or
`screenshot`, `send_keys` and `type_text` instead of `console_*`.

[Jobs](../reference/jobs.md#windows-guests) describes how jobs run on Windows. [Console and
waits](../reference/console-and-waits.md) explains the exit code of a `wait_for` `command` condition in PowerShell.

### Known limitations

Windows support is tested on English Windows 11 Pro guests, one offline and one on libvirt's `default` network.

- The job tools read a job's state from the guest agent's English error texts. On a guest in another display language,
  `job_read`, `job_list` and the job conditions may fail.
- Restarting the `QEMU-GA` service sometimes leaves the agent unreachable until the VM is powered off and on. The new
  agent runs, but libvirt reports its channel disconnected. This was seen with `virtio-win` 0.1.302. The
  [roadmap](../plans/fork-roadmap.md) lists it as an open fix to retest with a newer `virtio-win`.
- A graceful stop of a Windows guest relies on the guest agent. [`stop_vm`](../reference/tools.md#stop_vm) says why.

## Check that the agent works

This check needs the server configured and registered with your client. The README's Quick start does that in steps 3
and 4, and links to this section from its last step.

Ask an agent to call `list_vms` with the VM running. The VM must be in `allowed_vms`, or one the server created. The
reply shows `guest_agent: true` for the VM, and `os` names the guest's OS family. Then call `exec` with the command
`echo ok`. It returns `ok`.

If `guest_agent` is `false`:

- Check that the VM is running. `guest_agent` is always `false` for a VM that is shut off.
- Check that the channel from the first section is in the VM's XML. Add it and power-cycle the VM if it is missing.
- On Linux, check the service with `systemctl status qemu-guest-agent`. On Windows, check it in `services.msc`.
- On Windows after a restart of the `QEMU-GA` service, power the VM off and on.

If `guest_agent` is `true` but `exec` or a file tool fails, the agent blocks the command. Follow the RHEL steps in the
Linux section.

[installer]: https://github.com/virtio-win/virtio-win-guest-tools-installer
[virtio-win]: https://github.com/virtio-win/virtio-win-pkg-scripts
