# Project goals

## Purpose

virtmanager-mcp gives AI agents the tools to manage and control VMs on a libvirt/QEMU host. An agent can create,
configure, run, snapshot and delete VMs, and work inside them: run commands, move files, read the console, see the
screen and type, and find out what happened. The operator grants which VMs and which operations an agent may use, and
inside that grant the agent can do what the operator could do in virt-manager. The tool serves any VM, whether
short-lived or long-lived.

## Goals

The goals are in priority order. Each one gives way only to the constraints below, or to a reason stated where the
trade-off is made.

1. Agents can fully use any VM the operator grants them.
2. The tool is easy for agents to use. Common operations work well in most use cases without workarounds, so agents
   have no reason to build their own scripts around it or to avoid it. Tools describe themselves, common tasks take
   few calls, and errors say what went wrong and what to do next.
3. The tool is easy for operators to set up: a simple TOML configuration, and documentation with worked examples, such
   as creating a template VM by hand and making a template from an existing VM.

## Success signals

Goal 1, agents can fully use any VM the operator grants them:

- An agent takes a VM from a template, an installer ISO or a built disk image to a tested result, and cleans up after
  itself, without operator help.
- Asked to do a task in an existing VM the operator has granted, an agent finishes it without operator help.

Goal 2, the tool is easy for agents to use:

- In real sessions, agents do common VM operations through the tools, not through `virsh`, `ssh` or scripts of their
  own. Each workaround an agent needed is recorded in [`TODO.md`](../TODO.md) as a defect, and fixing it closes the gap.

Goal 3, the tool is easy for operators to set up:

- A reader with only the documentation gets from the README to an agent using a VM, and builds a template by hand,
  without help. A subagent given only the docs counts as a stand-in reader until a person has tried it.

## Constraints

These hold in every case:

- Safety at the boundary. An agent cannot reach a VM, storage pool or host directory the operator did not grant, and
  cannot claim a VM it does not own. Check: the refusal tests in `cargo test`.
- The operator stays in control. The operator can always see which VMs agents hold, watch or take over any of them
  through VNC or RDP, cap how many agents create, and reclaim them. Check: the test bed covers each.
- Platform: a Linux host with QEMU/KVM through libvirt, and Linux and Windows guests. Membership of the `libvirt`
  group is enough to run the server, with no root. Check: the test bed runs without sudo.
- License: GPL-2.0-only, the GPL version 2 that upstream ships.
- Every commit passes the build gate in [`AGENTS.md`](../AGENTS.md), and `tests/testbed/run-all.sh` passes before each
  release.
- Below 1.0, a breaking change raises the minor version and the changelog marks it as breaking. Check: the release
  review.

Guardrails sit at the boundary of what the operator grants, and each stays proportionate to the risk it covers. Inside
the grant, prefer recovery, such as snapshots, over refusal. A refusal that blocks an ordinary task inside the grant is
a defect.

## Scope

In scope:

- any VM on the host that the operator grants, whether an agent created it or it already existed;
- templates, installer ISOs and built disk images as starting points;
- small networks of VMs;
- a human watching or taking over a VM through VNC or RDP;
- the features on the [roadmap](../ROADMAP.md).

Out of scope:

- other hypervisors and libvirt drivers, such as Xen or LXC, and cloud providers;
- a graphical interface like virt-manager's;
- building images: the server boots built images but does not build them;
- remote libvirt hosts, such as `qemu+ssh://`, until a feature on the roadmap takes them up;
- a host shared by people who do not trust each other;
- following upstream. By default no upstream change is taken; a good feature may be taken case by case.

## Method

Agents choose the approach and the tools within the rules in [`AGENTS.md`](../AGENTS.md), as long as these goals hold.
Each feature on the roadmap needs an approved design before it is built.

## Changing these goals

A change to these goals or their scope needs my approval. Agents stop and ask before work that would break a goal or
a constraint, or widen the scope.
