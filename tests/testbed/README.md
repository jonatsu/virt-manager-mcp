# Test bed

This directory holds the manual test bed for `virtmanager-mcp`. A small Python client drives the server over stdio
with scripted tool calls, on `qemu:///system`. Most cases run on `t-*` VMs that the server makes from templates, and
some on the kept Debian 13 guest `trial-deb13`, which
[the first evaluation](../../docs/research/2026-11-09-vm-management-mcp-evaluation.md) used too.

The scripts change libvirt on the host. They start and stop VMs, and create and delete VMs and volumes, on
`qemu:///system`. `run-all.sh` touches only `trial-deb13`, `t-owrt`, the `t-*` VMs, and the `t-*` and `tpl@t-*` volumes
and `tpl-scratch.qcow2` in the pool `agent-vms`. At the end it removes only the `t-*` VMs and the `t-*` and `tpl@t-*`
volumes it created. A case
that you run by hand reaches only the VMs its server config lists in `allowed_vms`, and the VMs the server creates.

The cases need the pool `agent-vms`, the guest `trial-deb13` and the template volume `tpl-debian13.qcow2`, which
`scripts/make-template.sh` builds. [guests.md](guests.md) says how to create both and the
other guests. [cases.md](cases.md) lists the cases, and the sections below say how to run one and how to check a run.

| File | Purpose |
| -- | -- |
| `mcp_call.py` | MCP stdio client using only the standard library. It runs a JSON list of tool calls and prints each reply. |
| `run-all.sh` | Runs every case with `--check`, with the `virsh` steps between them. See [Check a run](#check-a-run). |
| `config.toml` | Server config that allows only `trial-deb13`, caps created VMs at one, and uses `agent-vms`. |
| `config-agent-templates.toml` | Server config for templates that agents make: `config-templates.toml` with `manage.agent_templates` on and no template of its own. |
| `config-templates.toml` | Server config for VMs made from templates: no `trial-deb13`, at most three 1 GiB VMs, and its template definitions. |
| `preseed.cfg` | Unattended Debian 13 install with `qemu-guest-agent` and a serial getty on `ttyS0`. |
| `t-inst.xml`, `t-win.xml` | Installer guests for the screen cases. See [The installer guests](guests.md#the-installer-guests). |
| `t-owrt.xml` | Serial-only OpenWrt appliance. See [The OpenWrt appliance](guests.md#the-openwrt-appliance). |
| `t-win11.xml`, `win11/` | Windows 11 guest and its unattended build, `win11/build.sh` with `autounattend.xml`. See [The Windows guest](guests.md#the-windows-guest). |
| `win11/build-net-iso.sh` | Builds the driver ISO of the networked Windows guest `t-win11net`, with `win11/autounattend-net.xml`. See [The networked Windows guest](guests.md#the-networked-windows-guest). |
| `tpm-gate.sh` | The TPM gate: exits 0 when a VM whose TPM state is a `.tpm` file volume in `agent-vms` starts, and 1 when it does not or the host lacks `swtpm-tools`. It makes and removes its own `t-tpmgate` names. `run-all.sh` runs it once. |
| `cases/*.json` | Call lists, one per area. |
| `cases.md` | The catalogue of the cases, with what each exercises and expects, and two checks that run by hand. |
| `guests.md` | How to create and remove the guests that the cases run on. |

## Run a case

The client saves screenshots as `shot-N.png` in the current directory, so run each case from a scratch directory. Set
`REPO` to the repository root, then build the server and run the case:

```sh
cargo build --release --locked
mkdir -p /tmp/testbed-run && cd /tmp/testbed-run
python3 -I "$REPO/tests/testbed/mcp_call.py" "$REPO/tests/testbed/cases/smoke.json" -- \
  "$REPO/target/release/virtmanager-mcp" --config "$REPO/tests/testbed/config.toml"
```

A call list may use three special tools. `__list__` prints every advertised tool with its input properties.
`__sleep__` pauses for `args.secs` seconds. `__time__` prints a timestamp, so the time between two of them measures
the calls in between.

A call may also carry `"save": {"name": "field"}`, which keeps that field of the reply's JSON under the name. A later
argument holding `${name}` gets the value. Saved values persist in `vars.json` in the current directory, so a later
case file run from there can use them.

A call may carry `"retry": {"times": N, "until": "text"}`, which sends it again, up to N times in all, until the reply
holds the text. The case files use it to wait for a copy to end, a `wait_for` of one second at a time, so that a slow
host does not fail a case. `mcp_call.py` prints and checks only the last reply.

## Check a run

With `--check` before the case file, `mcp_call.py` checks each reply against the call's `expect` and exits 1 when a
check fails. Its docstring describes the format. Every case carries expectations taken from its row in the
[case tables](cases.md). Values that change between runs, such as job IDs, offsets and generations, are matched by
pattern. The timings that `__time__` lines measure are not checked, so read them from the output.

`run-all.sh` runs every case with `--check`. Give it case files or group names from its `MEMBERS` list to run a
subset. Run it from the repository root:

> [!CAUTION]
> A full run includes `template-import-eof.json`. On libvirt older than 12.8.0 that case can hang `libvirtd` until you
> restart it. Run it only on a fixed libvirt, or on one you can restart.

```sh
tests/testbed/run-all.sh                            # every case
tests/testbed/run-all.sh templates-reset jobs.json  # a subset
```

The script builds the release binary and runs the cases in a fixed order. Between cases it does the `virsh` steps
that [cases.md](cases.md) describes. It defines `t-listed`, clones and deletes `tpl-scratch.qcow2`, shuts `trial-deb13`
off for `console-after-start.json`, and saves `t-u`. It also attaches the outside disk, waits out expiries, runs the
`sweep` command, and logs root out of `ttyS0`. For the transfer cases it builds the share and pull directories in its
log directory and checks what arrives in the pull directory.

VMs the server created that exist before the run, such as the kept `t-win11net` or another session's VMs, count toward
`manage.max_vms`. The script names them at the start and runs each case from copies of its config and case file whose
`max_vms` values, and the `manage.max_vms = N` a refusal names, are raised by their count. While one of them runs,
it skips `memory-cap.json` and names the VM, because that VM's memory counts toward the case's cap.

Naming one case of a dependent pair, such as `jobs.json` and `jobs-reopen.json`, runs both. Logs go to a new
directory under `/tmp`, which the script prints. At the end the script removes the `t-*` VMs and the `t-*` and `tpl@t-*`
volumes it created and leaves `trial-deb13` running. It then prints a summary and exits 1 if a case failed.

The script prints `skipped: <reason>` and exits 0 when `virsh` cannot reach `qemu:///system`. It does the same when
pool `agent-vms`, `trial-deb13` or `tpl-debian13.qcow2` is missing. Without `t-owrt`, it skips the OpenWrt cases and
`mouse-refusals.json`. It skips the Windows cases without `t-win11`, or with less than 5 GiB of memory available for
it. Otherwise it writes `config-windows.toml` with `t-win11` allowed. It starts the VM for the cases after
`win-exec.json` and shuts it down through its agent afterwards.

The root check, [A failed volume deletion during
expiry](cases.md#a-failed-volume-deletion-during-expiry-needs-root), stays manual. A full run takes about 11 minutes,
or about 13 with the screen cases. The Windows cases add about 3.5 minutes.

The screen cases need the OCR models. `VIRTMANAGER_OCR_MODELS` names their directory, such as the one that
`scripts/fetch-ocr-models.sh` fills, as an absolute path. Without the variable, the script uses the directory that a
server started with `VIRTMANAGER_OCR_DOWNLOAD=1` fills, `~/.local/share/virtmanager-mcp/ocr-models`, when it holds
both models. The script itself never downloads them. With neither, the summary lists the screen cases as skipped with
that reason. With models, the script writes the screen config into its `/tmp` directory as `config-screen.toml`. It
defines `t-inst` and `t-win` from their XML files and creates `t-inst.qcow2`, each unless it exists. It runs one of
the two VMs at a time, after checking that the host has the VM's memory plus 1 GiB available. At the end it removes
the VMs and the disk it created:

```sh
VIRTMANAGER_OCR_MODELS=~/.local/share/virtmanager-mcp/ocr-models tests/testbed/run-all.sh screen-installer
```

## Credentials

The guest's root password is `trial`, and the SSH server is installed. The guest sits on libvirt's NAT network
`default`, so only this host can reach it. Do not attach the guest to a bridged network with this password.

## Pitfalls

Importing a cloud image with `virt-install --import` failed on this host when the user data came from
`virt-install --cloud-init user-data=...`, and with the `nocloud` image. Each attempt uploaded the image with
`vol-create-as`, `vol-upload` and `vol-resize 10G`, then ran `virt-install --import`:

- Debian 13 `genericcloud` and `generic` with `--cloud-init user-data=...` never applied the user data. The hostname
  stayed `localhost`, and no user or guest agent existed. The cause is unknown.
- Debian 13 `nocloud` without cloud-init rejected an empty root password on the console.

A seed disk instead of `--cloud-init` works. [Create a template by hand](../../docs/how-to/create-a-template-by-hand.md)
boots the official Debian 13 cloud image with a seed disk.

During the first boot of a cloud-init import, virt-install powers the VM off when the guest reboots, so a reboot looks
like a crash.
