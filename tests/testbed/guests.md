# Test bed guests

This page says how to create and remove the guests that the cases run on. [README.md](README.md) says how to run a
case, and [cases.md](cases.md) lists the cases. The commands below use `REPO` as the README's
[Run a case](README.md#run-a-case) does: it holds the repository root.

These guests are kept between runs, so a run never deletes them: `trial-deb13`, `t-inst`, `t-listed`, `t-owrt`,
`t-win`, `t-win11` and `t-win11net`. Every other `t-*` VM belongs to the run that created it, which deletes it when it
finishes.

## Recreate the guest

The pool and guest already exist on the development host. On a new host, create the pool once:

```sh
virsh -c qemu:///system pool-define-as agent-vms dir --target /var/lib/libvirt/images/agent-vms
virsh -c qemu:///system pool-build agent-vms
virsh -c qemu:///system pool-start agent-vms
virsh -c qemu:///system pool-autostart agent-vms
```

Wherever a version manager's Python shadows the system Python, run `virt-install` through `/usr/bin/python3`. The
system Python provides the `gi` module that `virt-install` needs.

Create the disk and run the network install. The installer reads `preseed.cfg` from the initrd:

```sh
virsh -c qemu:///system vol-create-as agent-vms trial-deb13.qcow2 10G --format qcow2
/usr/bin/python3 /usr/bin/virt-install --connect qemu:///system --name trial-deb13 --memory 2048 --vcpus 2 \
  --osinfo debian13 \
  --disk vol=agent-vms/trial-deb13.qcow2,bus=virtio --network network=default,model=virtio \
  --location https://deb.debian.org/debian/dists/trixie/main/installer-amd64/ \
  --initrd-inject "$REPO/tests/testbed/preseed.cfg" \
  --extra-args 'auto=true priority=critical console=ttyS0,115200' \
  --channel unix,target.type=virtio,target.name=org.qemu.guest_agent.0 \
  --graphics spice --noautoconsole
```

The guest powers off when the install finishes, because `preseed.cfg` ends with `debian-installer/exit/poweroff`.
Start it with the server's `start_vm` and `wait_for_agent_secs: 180`, and the guest agent then answers.

These commands ran on 2026-11-09 with virt-install 5.1.0, the Debian trixie netboot installer from deb.debian.org,
and guest kernel 6.12.107+deb13-amd64.

## The OpenWrt appliance

`t-owrt` is an OpenWrt x86-64 VM whose only channel is the serial console. It has no guest agent, no network and no
display, and `config-templates.toml` allows it. Create it once, from a scratch directory:

```sh
B=https://downloads.openwrt.org/releases/25.12.6/targets/x86/64
F=openwrt-25.12.6-x86-64-generic-ext4-combined.img.gz
curl -fsSLO "$B/sha256sums" && curl -fsSLO "$B/$F"
grep -F "$F" sha256sums | sha256sum -c -
gunzip -c "$F" > t-owrt.img || [ $? -eq 2 ]   # some releases carry trailing data, which gunzip reports with 2
virsh -c qemu:///system vol-create-as agent-vms t-owrt.img "$(stat -c %s t-owrt.img)" --format raw
virsh -c qemu:///system vol-upload --pool agent-vms t-owrt.img t-owrt.img
virsh -c qemu:///system define "$REPO/tests/testbed/t-owrt.xml"
```

`owrt-boot.json` starts the VM, which captures its console from boot, and attaches to it. After Enter, the boot log
ends in a `root@OpenWrt:~#` prompt, and the case then powers the VM off. This ran with OpenWrt 25.12.6, which booted
on the q35 machine type.

## The installer guests

`t-inst` and `t-win` boot installer ISOs for the screen cases. Their XML files came from
`/usr/bin/python3 /usr/bin/virt-install ... --print-xml` and are kept as generated.

- `t-inst.xml`: 1 GiB, 2 vCPUs, UEFI on q35, no network, a USB tablet, SPICE with virtio video, the Debian 13 netinst
  ISO `tpl-debian13-netinst.iso` as its CD-ROM, and the 8 GiB disk `t-inst.qcow2`. It also has the emulated TPM 2.0,
  random number generator and guest-agent channel that `virt-install` adds.
- `t-win.xml`: 4 GiB, 2 vCPUs, UEFI with Secure Boot and SMM, an emulated TPM 2.0, a USB tablet, SPICE with virtio
  video, the Windows 11 ISO `tpl-win11-26h2.iso` as its CD-ROM, and no disk.

Both guests' TPMs need `swtpm` on the host. Both ISOs are volumes in `agent-vms`. Define the guests by hand as
follows, which `run-all.sh` also does when they are missing:

```sh
virsh -c qemu:///system vol-create-as agent-vms t-inst.qcow2 8G --format qcow2
virsh -c qemu:///system define "$REPO/tests/testbed/t-inst.xml"
virsh -c qemu:///system define "$REPO/tests/testbed/t-win.xml"
```

Run a screen case with a config that allows the guests and sets `display.ocr_models`, such as the one `run-all.sh`
writes. To remove the guests, run `virsh -c qemu:///system undefine --nvram t-inst` and the same for `t-win`. Then run
`virsh -c qemu:///system vol-delete --pool agent-vms t-inst.qcow2`.

## The Windows guest

`t-win11` is a persistent Windows 11 Pro VM for the Windows jobs, waits and screen cases. `t-win11.xml` gives it 4 GiB,
2 vCPUs, UEFI with Secure Boot and Microsoft's keys, an emulated TPM 2.0, and a 64 GiB SATA disk `t-win11.qcow2`. It
also has a USB tablet, SPICE with virtio video, the guest-agent channel, no network and no serial console. Its disk
boots first, so the DVD's "press any key" prompt shows only while the disk is empty.

`win11/build.sh` installs the VM unattended from `tpl-win11-26h2.iso` with `win11/autounattend.xml`. The answer file
selects Pro by Microsoft's public KMS client key, so the guest stays unactivated. At first logon, it installs the
`virtio-win` serial driver with `pnputil` and the QEMU guest agent from its MSI.

The script needs 5 GiB of available memory and 70 GiB free in the pool. It also needs a local copy of
`virtio-win-0.1.302.iso`. The script pins that ISO's SHA-256, because the `virtio-win` project publishes checksums
only for its RPMs. Download the ISO from the `archive-virtio/virtio-win-0.1.302-1/` directory on `fedorapeople.org`.
Then run the script:

```sh
tests/testbed/win11/build.sh ~/Downloads/virtio-win-0.1.302.iso
```

The script uploads the ISO and the answer ISO as `tpl-virtio-win-0.1.302.iso` and `tpl-win11-answer.iso`. It reuses
an existing `tpl-virtio-win-0.1.302.iso` only when it hashes to the pinned sum, and an interrupted upload leaves no
volume. It then installs Windows, which takes about 10 minutes on this host. Finally it waits for the guest agent,
shuts the VM down and ejects the ISOs. `win-exec.json` checks the result.

The guest's local administrator `tester` logs on automatically. Its password in the answer file is a test value for
this offline VM only. The serial driver is signed, and Windows enforces that signature under Secure Boot.
`qemu-ga.exe` itself carries no Authenticode signature, so its integrity rests on the pinned SHA-256 of the ISO.

Windows ignores the ACPI power button while `tester` is logged on. Shut the VM down through its agent:
`virsh -c qemu:///system shutdown t-win11 --mode agent`.

A restart of the `QEMU-GA` service sometimes leaves the agent unreachable until the VM is powered off and on. The new
agent process runs, but libvirt reports the channel disconnected. This happened in 4 of about 22 restarts with
`virtio-win` 0.1.302 ([probe note](../../docs/research/2026-11-11-windows-jobs-probe.md)). For that reason
`run-all.sh` leaves `win-jobs-restart.json` out.

To remove the guest, run `virsh -c qemu:///system undefine t-win11 --nvram --tpm`. Then run
`virsh -c qemu:///system vol-delete --pool agent-vms t-win11.qcow2`.

## The networked Windows guest

`t-win11net` is a Windows 11 Pro VM that the server's own `create_vm` installs on libvirt's `default` network, with
8 GiB, 4 vCPUs, a 64 GiB virtio disk, UEFI with Secure Boot and a TPM. `win-network.json` uses it for the address and
SSH checks. It needs two ISOs in a directory that the server config lists in `iso_dirs`. `win11-26h2.iso` is the
Windows 11 install ISO. The other is `virtio-win-0.1.302.iso` with `win11/autounattend-net.xml` merged in, which
`win11/build-net-iso.sh` builds. The script pins the SHA-256 of the `virtio-win` ISO as `build.sh` does, and needs
`xorriso`:

```sh
tests/testbed/win11/build-net-iso.sh ~/Downloads/virtio-win-0.1.302.iso /path/to/iso_dir/virtio-win-0.1.302-net.iso
```

The answer file is `autounattend.xml` with a network. Setup loads the virtio storage and NetKVM drivers from the
CD-ROM drives, and the first-logon commands install the guest agent and the OpenSSH server. The server is an optional
Windows capability that downloads from Windows Update, which takes several minutes. The capability's firewall rule
covers only the Private profile, so the answer file opens it to every profile, because the guest's NAT network is
Public. The account `tester` has the same test-only password as on `t-win11`.

Create the VM with a server config that allows both ISOs and caps memory at 8192 MiB, vCPUs at 4 and disks at 64 GiB.
Then start it and press a key at the DVD's boot prompt, as `build.sh` does:

```json
{
  "tool": "create_vm",
  "args": {
    "name": "t-win11net",
    "os": "windows",
    "vcpus": 4,
    "memory_mib": 8192,
    "disk_gib": 64,
    "firmware": "uefi",
    "secure_boot": true,
    "tpm": true,
    "network": "default",
    "iso": "/path/to/iso_dir/win11-26h2.iso",
    "driver_iso": "/path/to/iso_dir/virtio-win-0.1.302-net.iso"
  }
}
```

Wait for the guest agent, then for `sshd`, which starts after the agent. Shut the VM down, then eject both CD-ROMs with
`set_cdrom` (`sda` and `sdb`).
[`docs/research/2026-11-24-windows-network-probe.md`](../../docs/research/2026-11-24-windows-network-probe.md) records
the install and the WSL 2 and snapshot checks.

Remove the VM with the server's `delete_vm`, or with `virsh -c qemu:///system undefine t-win11net --nvram --tpm` and
`virsh -c qemu:///system vol-delete --pool agent-vms t-win11net.qcow2`.
