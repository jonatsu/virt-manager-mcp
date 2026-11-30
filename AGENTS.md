# virtmanager-mcp

This repository is a Rust MCP server that gives AI agents the tools to manage and control libvirt VMs. It began as a
GPL-2.0 fork of `KubeRl/MCP-Server-For-VirtManager-AI` and takes no upstream change by default.

## Ground rules

- Work within the project's goals in `docs/goals.md`: its purpose, goals, constraints, success signals and scope. A
  change to them needs the user's approval, so stop and ask before work that would break a goal or a constraint, or
  widen the scope.
- Track planned work in `docs/plans/fork-roadmap.md`, and mark each item done in the commit that lands it.
- Keep dated evidence in `docs/research/`. Cite it from the roadmap rather than copying it.
- Treat `examples/global-CLAUDE.md` and `examples/global-AGENTS.md` as example instruction files for the server's users.
  They are not instructions for working on this repository.
- Use image, volume and template only as the Terms section of `docs/concepts.md` defines them.
- Use Conventional Commits, one logical change per commit.
- Record each change that operators or agents notice under `## Unreleased` in `CHANGELOG.md`, in the commit that makes
  it. `CONTRIBUTING.md` defines the version rules, and `docs/how-to/release.md` the release steps.
- Keep designs in `docs/plans/<name>-design.md` short and plain: summary, decisions, behaviour, invariants, risks,
  open questions. Do not use arc42 or other heavy document formats.
- Write plans and designs in the project's own voice. State what holds and what was decided, not who decided it or
  when, and never refer to the maintainer in the third person.

## Where to read

- Read before work that could change the project's purpose, goals, constraints or scope:
  [the project goals](docs/goals.md).
- Read when a change affects what operators or agents see, to find each page that must change with it:
  [the documentation index](docs/README.md).
- Read when you plan, record or close work: [the roadmap](docs/plans/fork-roadmap.md).
- Read before a libvirt-backed test: [the test bed](tests/testbed/README.md).
- Read before a release or a version bump: [the release steps](docs/how-to/release.md).

## Build gate

Building needs the libvirt development files (`libvirt-dev` on Debian and Ubuntu). The pre-commit hooks for the
Windows push helper, `src/winsteps/push-helper.cs`, need [mise](https://mise.jdx.dev), which installs the .NET SDK
that `mise.toml` pins with `mise install`. Every commit passes:

```sh
cargo fmt --check
cargo build --locked
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo deny check advisories
pre-commit run --all-files
```

CI (`.github/workflows/ci.yml`) runs this gate, and the tests again on the `rust-version` toolchain; raise the two
together. Formatting uses default rustfmt settings, and for C#, `dotnet format` with the `[*.cs]` rules in
`.editorconfig`. The helper must stay C# 5, because Windows PowerShell 5.1 compiles it; `tools/winsteps-helper/`
builds it that way. The unit tests never touch libvirt. Run `pre-commit install` once
per clone. Leave `docs/research/` and `examples/global-*.md` out of the Markdown formatters: they hold dated records,
some copied verbatim, and example instruction files.

## Guardrails

The server's safety comes from operator config that defaults to deny. Do not weaken it as a side effect.

- `Config::is_allowed` in `src/config.rs` hides every VM that `allowed_vms` does not list, unless the list holds
  `"*"`. While VM management is on, VMs the server created stay visible too.
- `is_owned` in `src/manage.rs` reads the owner element in the `OWNER_NS` metadata namespace. Only the create tools
  set it, inside the new domain's XML. No tool may add it to an existing VM, because an agent could then claim another
  VM; the server rewrites its attributes (`generation`, `expires`, the firmware record and `sealing`) only on a VM
  that already has it.
- `Hypervisor::can_manage` in `src/hypervisor.rs` limits management tools to owned VMs and to `manage_vms`.
- Deletion removes only volumes in the configured `disk_pool`.

A change to any of these needs a test that shows a refusal still happens.

## Test bed

Manual and libvirt-backed testing uses `tests/testbed/`; its README explains how to run a case. Never touch a VM
other than `trial-deb13`, or a pool other than `agent-vms`, on `qemu:///system`. The host runs the user's own VMs
there, and membership of the `libvirt` group is effectively root.

Run `virt-install` as `/usr/bin/python3 /usr/bin/virt-install` wherever a version manager's Python shadows the
system Python, which provides the `gi` module.
