# Windows 11 captured as a template, with cloudbase-init

This record holds the Windows part of the custom-templates closing checks (unit 26, steps 2 and 3, of
[the implementation plan](../plans/custom-templates-implementation-plan.md)). A Windows 11 VM was captured with
`template_create`, and a VM made from the capture booted with Secure Boot on and a TPM, before and after `reset_vm`.
cloudbase-init read the capture's NoCloud seed and set the new VM's hostname. The run used the release build of commit
`52c015e` on `qemu:///system` on 8.12.2026.

## Source VM

The plan asked for a fresh Windows 11 install with every update. The run used an existing template volume instead,
`tpl-win11-wsl-20261203.qcow2` in pool `agent-vms`, which another project keeps. It holds Windows 11 Pro build 26300
with every update as of 3.12.2026 and automatic updates off, the QEMU guest agent, the OpenSSH server and an automatic
logon. Its capacity is 80 GiB, with 27.88 GiB allocated. The run used it only as a backing file, and its allocation and
modification time were the same afterwards.

The test config had `agent_templates` on, caps of 8192 MiB, 4 vCPUs, 80 GiB per disk and 60 GiB per template, and a
config template entry for the volume with `os = "windows"`, `firmware = "uefi"` and `tpm = true`. Only one 8 GiB VM ran
at a time.

## Results

`create_vm_from_template` made `t-wsrc` from the config entry with a TPM, and the guest agent answered 18 s after the
call started. Each check below ran in PowerShell through `exec`:

| Check | `t-wsrc` | `t-wcap` | `t-wcap` after `reset_vm` |
| -- | -- | -- | -- |
| `Confirm-SecureBootUEFI` | True | True | True |
| `db` holds "Windows UEFI CA 2023" | True | True | True |
| `Get-Tpm`: present, ready | True, True | True, True | True, True |
| Computer name | `WINVM` | `T-WCAP` | `T-WCAP` |

The certificate check was
`[System.Text.Encoding]::ASCII.GetString((Get-SecureBootUEFI db).bytes) -match 'Windows UEFI CA 2023'`. It does not
tell a captured `db` from a fresh one: the host's stock `/usr/share/OVMF/OVMF_VARS_4M.ms.fd` (package `ovmf`
2025.11-3ubuntu7.4) already holds the string, and `t-wsrc` started from those stock variables. The table shows that
the captured variables boot Windows with Secure Boot on and keep the certificate, not that a change Windows made to
its variables survives the capture and the reset. BitLocker
was off on C: (`manage-bde -status C:` reported Fully Decrypted, no key protectors), so the fresh TPM of each new VM
caused no recovery prompt.

The capture, `template_create` with `vm = "t-wsrc"` and `seed = "nocloud"`, finished in about 33 s. It reported an
80 GiB qcow2 disk holding 24.82 GiB, UEFI, TPM, 8192 MiB and 4 vCPUs, and `list_templates` gave `space_bytes`
26650206208. `virsh vol-dumpxml` of `tpl@win11-cap.qcow2` showed no `<backingStore>`, so the copy is standalone. Its
volumes were the disk, `tpl@win11-cap.vars` and `tpl@win11-cap.meta`.

`t-wcap`, made from the capture, had the loader `OVMF_CODE_4M.ms.fd` with `secure='yes'`, the template's variables as
its `<nvram template>`, a TPM 2.0 emulator with `t-wcap.tpm`, and a raw seed disk. The call refuses `secure_boot` for a
captured template, and the recorded mode, `on`, applied. `reset_vm` reported generation 2, fresh TPM state and the
template's variables, and started the VM itself. `delete_vm` and `template_delete` then removed every volume the run
made.

## cloudbase-init

The step was time-boxed to 45 minutes and took about 5. Inside `t-wsrc` before the capture, the official MSI was
downloaded from `https://cloudbase.it/downloads/CloudbaseInitSetup_x64.msi` (SHA-256
`8B6173BEF41379526C8FEE5CC2095B0492B6A93C4767BB3012E3CB546429739E`, Authenticode signature valid, signed by
Cloudbase Solutions Srl). It was installed with `msiexec /i ... /qn /norestart RUN_SERVICE_AS_LOCAL_SYSTEM=1`,
without sysprep. Its `cloudbase-init.conf` was replaced with one that enables one metadata service and one plugin:

```ini
metadata_services=cloudbaseinit.metadata.services.nocloudservice.NoCloudConfigDriveService
plugins=cloudbaseinit.plugins.common.sethostname.SetHostNamePlugin
config_drive_raw_hhd=true
config_drive_cdrom=true
config_drive_vfat=true
allow_reboot=true
stop_service_on_exit=true
inject_user_password=false
first_logon_behaviour=no
```

On the first boot of `t-wcap`, its log shows `Metadata service loaded: 'NoCloudConfigDriveService'`,
`Setting hostname: t-wcap` and a reboot. After the reboot it logs `Plugin 'SetHostNamePlugin' execution already done,
skipping`. A first boot is therefore two boots, and a guest-agent call that lands during the reboot fails with the
agent not responding. After `reset_vm`, the same sequence ran again from the new seed disk, so the name came from the
seed, not from the old disk, whose name is `WINVM`. Windows shows the name in capitals.

This shows that cloudbase-init reads the server's NoCloud seed for the hostname. It does not show user data, other
plugins, or a sysprepped image.
