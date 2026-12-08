# Fork roadmap

This fork, `jonatsu/virt-manager-mcp`, adapts
[`KubeRl/MCP-Server-For-VirtManager-AI`](https://github.com/KubeRl/MCP-Server-For-VirtManager-AI) so that AI
agents can manage and control VMs on a libvirt host. It branched from upstream commit `f47d3c3` and takes no upstream
change by default, only a good feature case by case. The project's purpose, goals, constraints, success signals and
scope are in the [project goals](../goals.md). The evidence behind the plan is
in [`2026-11-09-vm-management-mcp-evaluation.md`](../research/2026-11-09-vm-management-mcp-evaluation.md), and the
test bed is in [`tests/testbed/`](../../tests/testbed/README.md).

The roadmap describes the direction: the outcomes, in the order they are taken up, with their designs and evidence. An
outcome is a planned feature, named by what it lets an agent do, and needs an approved design before it is built. It
is done when its evidence holds. Open work, including fixes, the smaller defects and gaps found in use or in review,
is in [`TODO.md`](../../TODO.md), and closed fixes are in [`archive/fixes-done.md`](archive/fixes-done.md).

```mermaid
flowchart LR
  B[Baseline and defects: done] --> O1[1. Clean VM in seconds: done]
  O1 --> O2[2. Reliable interaction: done]
  O2 --> O3[3. Code and results in and out: done]
  O3 --> O4[4. Seeing what happened: done]
  O4 --> O5[5. Custom templates and images: done]
  O5 --> O6[6. Several VMs together]
  O6 --> O7[7. Operator trust and control]
  O1 -. builds on .-> O5
  O5 -. builds on .-> O6
  B --> A[Tool annotations: done]
  B --> IT[Integration tests: done]
```

## Outcomes

1. **Done: a clean VM in seconds, not minutes.** `create_vm_from_template` gives an agent a disposable VM from an
   operator-prepared template: a qcow2 overlay with a NoCloud seed. Its guest agent answered 11.9 s after the call on
   the test bed. `reset_vm` returns a VM to its template's state, and VMs with a lifetime expire through a sweep.
   `scripts/make-template.sh` builds a Debian 13 template. Design:
   [`disposable-vms-design.md`](disposable-vms-design.md). Evidence:
   [`disposable-vms-implementation-plan.md`](archive/disposable-vms-implementation-plan.md), whose execution record
   holds each unit's commits, test-bed results and reviews, and
   [`2026-11-10-fatfs-seed-boot.md`](../research/2026-11-10-fatfs-seed-boot.md).
2. **Done: reliable interaction with a live guest.** An agent knows when a guest is ready and does not lose input, with
   or without a guest agent: installers, bootloaders, kernels, Windows and appliances. `wait_for` waits on console
   text, screen text, a settled screen, the guest agent, a command or a job. The server also has the mouse, region
   screenshots, paced console input, and background jobs on Linux and Windows. Design:
   [`live-interaction-design.md`](live-interaction-design.md). It was built in three runs, and each plan's execution
   record holds the commits, test-bed results and reviews:
   - [run 1](archive/live-interaction-run-1-implementation-plan.md): console, guest-agent, command and job waits, paced
     `console_write`, and Linux jobs, with the OpenWrt guest `t-owrt`;
   - [run 2](archive/live-interaction-run-2-implementation-plan.md): screen waits through `ocrs` 0.14, region
     screenshots and the `mouse` tool, with the guests `t-inst` and `t-win`;
   - [run 3](archive/live-interaction-run-3-implementation-plan.md): Windows jobs, started through WMI and run as
     `SYSTEM`, and the command and job conditions on Windows, with the Windows 11 guest `t-win11`
     ([probe note](../research/2026-11-11-windows-jobs-probe.md)).
3. **Done: moving code and results in and out.** An agent pushes a checkout in and pulls artifacts or logs back
   without passing them through its context, and reaches services in the guest at its address. Design:
   [`guest-transfer-design.md`](guest-transfer-design.md), accepted. It covers pulling files and directories into
   operator-set pull directories, pushing directories, background copies, and `vm_addresses`, in two runs. Port
   forwarding is left to outcomes 6 and 7, where the host cannot route to a guest.
   - Done: [run 1](archive/guest-transfer-run-1-implementation-plan.md) built `copy_from_vm`, `copy_dir_to_vm`,
     `copy_dir_from_vm`, background copies with `transfer_done`, and `vm_addresses`, for Linux guests. On `t-win11`
     the file tools work, and `vm_addresses` returns an empty list because that guest has no network interface. Its
     execution record holds the commits, test-bed results and reviews.
   - Done: [run 2](archive/guest-transfer-run-2-implementation-plan.md) built `copy_dir_to_vm` and `copy_dir_from_vm`
     for Windows guests through the guest's own `tar.exe`, tested on `t-win11`
     ([probe note](../research/2026-11-12-windows-tar-probe.md)). Its execution record holds the commits, test-bed
     results and reviews.
4. **Done: seeing what happened.** When something fails in the guest, an agent can find out why. A VM this server
   boots has its console captured from the first byte, and each VM keeps one earlier run's output. `vm_events` lists
   starts, stops, crashes, reboots and similar events with what caused each, a reply that names the VM announces one
   that happened outside any tool call, and `wait_for` can wait on them. `vm_stats` reports CPU, memory, disk, network
   and filesystem use. Created VMs get a panic device, balloon statistics and the crash action `manage.on_crash`.
   Design: [`seeing-what-happened-design.md`](seeing-what-happened-design.md). Its
   [plan](archive/seeing-what-happened-implementation-plan.md)'s execution record holds each unit's commits, test-bed
   results and reviews, with the [crash and events probe](../research/2026-11-23-crash-and-events-probe.md).
5. **Done: custom templates and images.** An agent tests images built anywhere, such as installer ISOs and disk images
   from a Nix build, and keeps a prepared VM as a template: a fully updated Windows 11 with WSL, or a desktop to compare
   settings against. A template is a VM's disk together with its UEFI variables, so a Secure Boot certificate update
   carries into every VM made from it and survives `reset_vm`. Behind `manage.agent_templates`, agents capture a
   shut-off VM the server created as a template or import a disk image from `host_share_dirs`, and delete the
   templates agents made. `create_vm` boots a built image with `disk_image` and takes `extra_isos`; `secure_boot` gains
   a setup mode with no keys enrolled, for enrolling one's own keys; snapshots of a shut-off UEFI VM keep its variables;
   and a VM may hibernate. It takes in the parked idea of agents promoting a VM to a template. Design:
   [`custom-templates-design.md`](custom-templates-design.md). Its
   [plan](archive/custom-templates-implementation-plan.md)'s execution record holds each unit's commits, test-bed
   results and reviews, with the [Windows record](../research/2026-12-08-windows-captured-template.md). The plan's
   exceptions list the checks the test bed cannot run and what stands in for each: among them libvirt 10.10 as the
   floor, cloudbase-init beyond the hostname, a fresh Windows install, and a full test-bed run after the closing
   review's fixes.
6. **Several VMs together.** An agent can test small networks, such as a client and a server, including mDNS between
   guests. It builds on outcomes 1 and 5. The server creates and deletes networks of its own, owned and capped like
   VMs, limited to a configured name prefix and address range, as NAT or isolated networks with multicast between
   guests; only networks listed in `manage.networks` are usable today. Guests on one network reach each other, and
   mDNS on UDP port 5353 is the multicast case its checks test.
7. **Operator trust and control.** An operator can let agents run with less supervision. This covers an audit log of
   mutating calls (following `akarasulu/nested-mcp-server`), network policies for each VM, scoping per session, and
   tested `qemu:///session` support. The survey rates session scope as the strongest guardrail, because VMs there
   cannot reach the system VMs at all. Session mode runs as a second server beside the `qemu:///system` one, which
   stays the main mode: the Windows and Nix tests need guests the host reaches by address and multicast between
   guests, and on this host passt gave a Windows guest no address and AppArmor kept libvirt from stopping it, while
   user-mode networking broke a nixos-anywhere install after its kexec. `uri` is already a config key, but untested.
   Done ahead of the rest: `max_vms` holds across every server process of one account through a lock file, and
   `manage-lock.json` shows a create waiting on another process.

Two items stand outside the outcomes:

- **Done: MCP tool annotations.** Every tool sets `readOnlyHint`, `destructiveHint` and `idempotentHint`, so clients
  can gate destructive tools apart from reads. Tools that send input to the guest count as destructive, and so does
  `wait_for`, whose command condition runs a shell command. Tools that replace state, such as `set_cdrom`, count as
  destructive too. A unit test checks every tool's hints and the tools that read-only mode hides.
- **Done: integration tests against real libvirt.** Every test-bed case carries expectations that
  `mcp_call.py --check` enforces. `tests/testbed/run-all.sh` runs every case, and skips cleanly without the test bed.
  Only the root-only expiry check stays manual.

Open question for the designs: should outcome 6 bring its own network policy, or wait for outcome 7?

Parked ideas, which no outcome includes yet:

- **The server builds templates from a cloud image URL and checksum.** It means trusting outside images, and the first
  boot needs network access.
- **PCI device passthrough.** Fix 36 covers serial and USB devices only.
- **Remote libvirt hosts, such as `qemu+ssh://`.** The goals leave them out until an outcome takes them up, because
  host share and pull directories assume the server runs on the VM host, so file transfer needs a redesign first.
  [DeskVNC](https://github.com/psmux/DeskVNC) already reaches displays over SSH tunnels.

[DeskVNC](https://github.com/psmux/DeskVNC), an open-source Rust VNC client with MCP support, has served as the
display client for these VMs. Read its implementation before designing display, input or remote-host work, rather than
inventing those parts from scratch. Read it from a local clone under `.scratch/`, not through the GitHub API, and pin
the commit the design cites. Two notes record what it does at commit `a7176e6`:
[display, input and RDP](../research/2026-11-30-deskvnc-display-and-input.md) and
[SSH tunnels](../research/2026-11-30-deskvnc-ssh-tunnels.md). Its SSH crates link `russh`, which is Apache-2.0 only and
cannot join a GPL-2.0-only build; its own crates are MIT OR Apache-2.0, so the MIT option applies to them.
