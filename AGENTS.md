# AGENTS.md: virtmanager-mcp

Working contract for any coding agent in this repo; `CLAUDE.md` is a symlink to it. The user's global rules and skills
win over anything here.

## Boundaries

- **Only the user changes the purpose, goals, constraints, success signals and scope** in `docs/goals.md`: stop and ask
  before work that would break them or widen the scope.
- **On `qemu:///system`, touch only the test bed's own VMs and volumes:** `trial-deb13` and those named `t-*`, `tpl-*`
  or `tpl@t-*`, in the pool `agent-vms`. Every other VM, every other pool and the host's libvirt config belong to the
  user or to other projects: leave them as they are, and use no sudo. Membership of the `libvirt` group is effectively
  root.
- **Never weaken the operator's deny-by-default config as a side effect.** A change to any rule under Guardrails needs
  a test that shows a refusal still happens.
- **Take no upstream change by default.** The repo began as a GPL-2.0 fork of `KubeRl/MCP-Server-For-VirtManager-AI`;
  a good upstream feature is taken case by case.

## Core rules

- **Register every libvirt stream with the `Shutdown` flag in `src/shutdown.rs`:** a long copy with `track`, checking
  `check` between writes, and a short stream with `hold`. libvirt before 12.8.0 hangs every call on the host when a
  connection closes with an upload stream open.
- **Keep `src/winsteps/push-helper.cs` at C# 5.** Windows PowerShell 5.1 compiles it in the guest, and
  `tools/winsteps-helper/` builds it that way in pre-commit.
- **Leave `docs/research/` and `examples/global-*.md` out of the Markdown formatters.** The first holds dated records.
  The second holds example instruction files for the server's users, which are not instructions for this repo.
- **A full `tests/testbed/run-all.sh` includes `template-import-eof.json`, which can hang libvirt before 12.8.0.** Run
  it only on a libvirt that has the fix, or one you can restart.
- **Run `virt-install` as `/usr/bin/python3 /usr/bin/virt-install`** wherever a version manager's Python shadows the
  system Python, which provides the `gi` module.
- **Keep test VMs' memory moderate:** this host once ran out of memory.

## Orientation

A Rust MCP server that gives AI agents tools to manage and control libvirt VMs, built on `rmcp` and the `virt` crate.
`rust-version` in `Cargo.toml` and the CI toolchain in `.github/workflows/ci.yml` move together. `mise.toml` pins the
.NET SDK that builds the Windows push helper. The unit tests never touch libvirt.

```sh
cargo build --locked
cargo test --locked                                  # unit tests, no libvirt
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --check
cargo deny check advisories
pre-commit run --all-files                           # Markdown, C#, shell, secrets
tests/testbed/run-all.sh [<case>.json | <group>]     # libvirt-backed cases on qemu:///system
```

Every commit passes that gate, which `CONTRIBUTING.md` owns. CI runs the same gate.

- `src/server.rs`: the MCP tools. `src/main.rs`: start, signals and transports. `src/config.rs`: the config and its
  checks. `src/hypervisor.rs`: the libvirt connection and access control.
- `src/manage.rs` and `src/manage/`: creating, deleting and changing VMs, snapshots, and template import, capture and
  delete. The other `src/*.rs` files hold one feature each.
- `src/events/`: libvirt events. `src/jobs/` and `src/winsteps/`: scripts the server runs in Linux and Windows guests.
- `tools/winsteps-helper/`: builds the C# helper. `scripts/`: the template build and the OCR model download.
- `tests/testbed/`: libvirt-backed cases. `tests/fixtures/`: unit-test data.
- `docs/`: concepts, how-tos, references, `design/`, `plans/` and `research/`. `examples/`: instruction files for the
  server's users.

## Context index

| File | Read when |
| -- | -- |
| `docs/goals.md` | Before work that could change the purpose, goals, constraints or scope |
| `docs/README.md` | A change affects what operators or agents see, to find each page that changes with it |
| `docs/concepts.md` | Writing about images, volumes or templates, which its Terms section defines |
| `TODO.md` | Finding, recording or closing open work |
| `ROADMAP.md` and `docs/design/README.md` | Planning a feature, or tracing why one works as it does |
| `tests/testbed/README.md` | Before a libvirt-backed test |
| `tests/testbed/guests.md` | Creating, rebuilding or checking a kept test guest |
| `CONTRIBUTING.md` | Before the first commit in a session: the gate, its prerequisites and the version rules |
| `docs/how-to/release.md` | Before a release or a version bump |

## Working rules

- **Use Conventional Commits, one logical change per commit.**
- **Keep designs in `docs/design/<name>.md` short and plain:** summary, decisions, behaviour, invariants, risks, open
  questions, and no arc42 or other heavy formats. Implementation plans live in `docs/plans/` and move to
  `docs/plans/archive/` once built.
- **Write plans and designs in the project's own voice.** State what holds and what was decided, not who decided it or
  when, and never refer to the maintainer in the third person.
- **Use image, volume and template only as `docs/concepts.md` defines them.**
- **Delete what a test-bed run created once it has finished,** and keep the guests that `tests/testbed/guests.md` lists
  as kept.

## Records

| File | Update when |
| -- | -- |
| `CHANGELOG.md` | A change operators or agents notice: a line under `## [Unreleased]` in the same commit, marked `Breaking:` when it breaks the public interface |
| `TODO.md` | Open work changes: Ready in the order it is taken up, Waiting opening with what it waits on, each named by its title, never a number. Remove an entry in the commit that closes it |
| `ROADMAP.md` | A feature lands: mark it done, by its title, in that commit |
| `docs/design/*.md` | A design is accepted, or the code drifts from it |
| `docs/research/*.md` | Dated evidence a document relies on. Cite it rather than copying it |
| The pages `docs/README.md` lists | The behaviour they describe changes |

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
