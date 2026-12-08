# virtmanager-mcp

This repository is a Rust MCP server that gives AI agents the tools to manage and control libvirt VMs. It began as a
GPL-2.0 fork of `KubeRl/MCP-Server-For-VirtManager-AI` and takes no upstream change by default.

## Ground rules

- Work within the project's goals in `docs/goals.md`: its purpose, goals, constraints, success signals and scope. A
  change to them needs the user's approval, so stop and ask before work that would break a goal or a constraint, or
  widen the scope.
- Keep open work in `TODO.md`: under Ready in the order it is taken up, or under Waiting, opening with what it waits
  on. Name each entry, and each feature in `ROADMAP.md`, by its title, never by a number. Remove an entry in the commit
  that closes it, and mark a feature done in `ROADMAP.md` in the commit that lands it.
- Keep dated evidence in `docs/research/`. Cite it from the document that relies on it rather than copying it.
- Treat `examples/global-CLAUDE.md` and `examples/global-AGENTS.md` as example instruction files for the server's users.
  They are not instructions for working on this repository.
- Use image, volume and template only as the Terms section of `docs/concepts.md` defines them.
- Use Conventional Commits, one logical change per commit.
- Record each change that operators or agents notice under `## [Unreleased]` in `CHANGELOG.md`, in the commit that makes
  it. `CONTRIBUTING.md` defines the version rules, and `docs/how-to/release.md` the release steps.
- Keep designs in `docs/design/<name>.md` short and plain: summary, decisions, behaviour, invariants, risks,
  open questions. Do not use arc42 or other heavy document formats.
- Write plans and designs in the project's own voice. State what holds and what was decided, not who decided it or
  when, and never refer to the maintainer in the third person.

## Where to read

- Read before work that could change the project's purpose, goals, constraints or scope:
  [the project goals](docs/goals.md).
- Read when a change affects what operators or agents see, to find each page that must change with it:
  [the documentation index](docs/README.md).
- Read when you plan, record or close work: [the TODO](TODO.md) for open work, [the roadmap](ROADMAP.md)
  for direction.
- Read before a libvirt-backed test: [the test bed](tests/testbed/README.md).
- Read before a release or a version bump: [the release steps](docs/how-to/release.md).

## Build gate

Every commit passes the gate in [CONTRIBUTING.md](CONTRIBUTING.md#what-every-change-needs). Read it before your first
commit in a session: it lists the commands, their prerequisites, the formatting rules and the C# 5 limit on the
Windows push helper. CI runs the same gate, so raise `rust-version` and the CI toolchain together.

## Guardrails

The server's safety comes from operator config that defaults to deny. Do not weaken it as a side effect.

- `Config::is_allowed` in `src/config.rs` hides every VM that `allowed_vms` does not list, unless the list holds
  `"*"`. While VM management is on, VMs the server created stay visible too.
- `is_owned` in `src/manage.rs` reads the owner element in the `OWNER_NS` metadata namespace. Only the create tools
  set it, inside the new domain's XML, with `template`, `generation`, `expires`, `secure_boot` and `capture_id`. No
  tool may add it to an existing VM, because an agent could then claim another VM; the server rewrites its attributes
  only on a VM that already has it: `generation` at a reset, the firmware record at a first start, and `capturing`
  while a capture copies the VM.
- `Hypervisor::can_manage` in `src/hypervisor.rs` limits management tools to owned VMs and to `manage_vms`.
- Deletion removes only volumes in the configured `disk_pool`: a VM's disks, its `<vm>.vars` and `<vm>.tpm`, and the
  copies and journals of its snapshots, each found by a name built from the VM and snapshot names, never by a prefix.
  `template_delete` removes only the volumes built from an agent-made template's name, and only while no volume in any
  active pool backs onto its disk.
- No code path writes, boots or attaches a template volume. An agent-made template comes only from a copy of an owned
  VM's disk or of a file in `host_share_dirs`, and no imported image names a backing file or an external data file. No
  tool parameter takes a TPM path or a volume name for TPM state: the server makes `<vm>.tpm` itself.

A change to any of these needs a test that shows a refusal still happens.

## Test bed

Manual and libvirt-backed testing uses `tests/testbed/`; its README explains how to run a case. On `qemu:///system`,
work only with the test bed's own VMs and volumes: `trial-deb13` and those named `t-*`, `tpl-*` or `tpl@t-*`, in the
pool `agent-vms`. Every other VM, every other pool and the host's libvirt config belong to the user or to other
projects, so leave them as they are and use no sudo. Membership of the `libvirt` group is effectively root. Delete
what a run created once it has finished, keep the guests the test-bed README lists as kept, and keep test VMs'
memory moderate, because this host once ran out of memory.

Run `virt-install` as `/usr/bin/python3 /usr/bin/virt-install` wherever a version manager's Python shadows the
system Python, which provides the `gi` module.
