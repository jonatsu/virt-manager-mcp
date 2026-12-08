# Windows 11 captured as a template, with cloudbase-init

This record holds the Windows part of the custom-templates closing checks (unit 26, steps 2 and 3, of
[the implementation plan](../plans/archive/custom-templates-implementation-plan.md)). A Windows 11 VM was captured with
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

## A variable Windows writes survives the capture and the reset

A second run, with the release build of commit `2192d66`, checked what the certificate check above cannot. In a new
`t-wsrc` made from the same config entry, PowerShell running as SYSTEM through `exec` enabled
`SeSystemEnvironmentPrivilege` and wrote the UEFI variable `VmmTest` under the vendor GUID
`{3e62c1fc-f561-4972-9e84-fd6511907006}` with `SetFirmwareEnvironmentVariableExW`. The attributes were non-volatile,
boot-service and runtime (`7`), and the value was `vmm-test 2026-12-08`. Windows writes Secure Boot database updates
into the same variable store.

| Where | `VmmTest` read with `GetFirmwareEnvironmentVariableExW` | Secure Boot |
| -- | -- | -- |
| `t-wsrc` before the write | absent (Win32 error 203, `ERROR_ENVVAR_NOT_FOUND`) | True |
| `t-wsrc` after the write | 19 bytes, attributes 7, `vmm-test 2026-12-08` | True |
| `t-wvar`, made from the capture | the same | True |
| `t-wvar` after `stop_vm` and `reset_vm` | the same | True |

`t-wsrc` was shut down with a plain `stop_vm` and captured as `win11-var` in about 40 s: an 80 GiB qcow2 holding
28.13 GiB, a 528 KiB `tpl@win11-var.vars` and the record. The stock `/usr/share/OVMF/OVMF_VARS_4M.ms.fd` (SHA-256
`d2e3a79d28c1c93286048a3e876570882dab4538d6a842ab2e0e53265cbcc983`) holds no `VmmTest`, in ASCII or UTF-16, so the
variable in `t-wvar` came through the template's variables. The pool's files are readable only by root and
`libvirt-qemu`, so the variable was read in the guest and not in `tpl@win11-var.vars` itself.

A first capture in this run was lost to the test client, which exited while the capture still copied. The server left
the template incomplete, with its record in state `building` and the VM's `capturing` mark, as the capture section of
`docs/reference/vm-management.md` describes; `template_delete` removed it, and the next call on `t-wsrc` cleared the
stale mark.
