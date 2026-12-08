# Contributing

This page tells you how to send a change to virtmanager-mcp and what I check before I accept it.
[`AGENTS.md`](AGENTS.md) is the instruction file for coding agents that work on this repository.

## Check that your change fits

I decide what goes into the project. A change has to fit [the project goals](docs/goals.md): its purpose, goals,
constraints and scope. A change that breaks a goal or a constraint, or widens the scope, needs my approval first.

Each feature on the [roadmap](ROADMAP.md) needs an approved design before anyone builds it. Open an issue before a
large change, so that we agree on the design before you write code. An idea outside the current scope also starts as an
issue.

## Set up

Building needs the libvirt development files, which are `libvirt-dev` on Debian and Ubuntu.
[The README](README.md#from-source) names the packages for other distributions. You also need:

- a Rust toolchain at the `rust-version` that `Cargo.toml` names, or later;
- [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) and [pre-commit](https://pre-commit.com), which the gate
  runs;
- [mise](https://mise.jdx.dev), for the hooks that check the Windows push helper, `src/winsteps/push-helper.cs`. Run
  `mise install` to get the .NET SDK that `mise.toml` pins.

Run `pre-commit install` once in each clone.

## What every change needs

Every commit passes this gate:

```sh
cargo fmt --check
cargo build --locked
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo deny check advisories
pre-commit run --all-files
```

CI runs the same gate on every push and pull request to `main`. It also runs the tests on the `rust-version` toolchain,
so raise `rust-version` and the toolchain in `.github/workflows/ci.yml` together. The unit tests never touch libvirt.

Formatting uses the default rustfmt settings. C# files use `dotnet format` with the `[*.cs]` rules in `.editorconfig`.
The Windows push helper must stay C# 5, because Windows PowerShell 5.1 compiles it, and `tools/winsteps-helper/` builds
it that way. Leave `docs/research/` and `examples/global-*.md` out of the Markdown formatters, because they hold dated
records and example instruction files.

Beyond the gate, each change needs:

- Conventional Commits messages, such as `fix(config): refuse an empty VM name`, with one logical change per commit.
- A line under `## [Unreleased]` in [`CHANGELOG.md`](CHANGELOG.md), in the same commit, when operators or agents will
  notice the change. Mark a change that breaks the public interface listed under Versions as breaking.
- Updated documentation for every page that describes what you changed. [The documentation index](docs/README.md) lists
  the pages.

## Changes to the guardrails

The server's safety comes from operator config that defaults to deny. A change must not weaken it as a side effect.
These four rules are the guardrails:

- An agent sees only the VMs that `allowed_vms` lists, or every VM when the list holds `"*"`. While VM management is on,
  the VMs the server created stay visible too (`Config::is_allowed` in `src/config.rs`).
- The server marks a VM as its own only when a create tool makes it, inside the new VM's XML. No tool may mark an
  existing VM, because an agent could then claim another VM. The server rewrites the mark's attributes only on a VM that
  already has it (`is_owned` in `src/manage.rs`).
- The management tools act only on VMs the server owns and on VMs that `manage_vms` lists
  (`Hypervisor::can_manage` in `src/hypervisor.rs`).
- Deleting a VM removes only volumes in the configured `disk_pool`.

A change to any of these needs a test that shows a refusal still happens.

## Test on a real libvirt host

You don't need a libvirt host to send a change. The unit tests never touch libvirt, and CI doesn't run the test bed
because hosted runners have no VMs to drive. When your change affects what the server does to libvirt, run the matching
cases from the [test bed](tests/testbed/README.md). I run all of them before each release.

The test bed changes libvirt on the host that runs it, on `qemu:///system`, where membership of the `libvirt` group is
effectively root. Read its README before you run a case, and leave every VM and storage pool it doesn't name alone.
Run `virt-install` as `/usr/bin/python3 /usr/bin/virt-install` wherever a version manager's Python shadows the system
Python, which provides the `gi` module.

## Send the pull request

Fork the repository, make your change on a branch, and open a pull request against `main`. The pull request template
holds a short checklist. I ask for changes to, or decline, a pull request that fails the gate, breaks a goal or a
constraint, weakens a guardrail without a refusal test, or mixes unrelated changes in one commit.

## Versions

Versions follow [Semantic Versioning](https://semver.org/). These parts of the project follow the version number:

- the MCP tools: their names, arguments, and what their results and refusals mean;
- the configuration file's keys and their defaults;
- the `virtmanager-mcp` command line, including the `sweep` command and its exit statuses; and
- the arguments of `scripts/make-template.sh` and `scripts/fetch-ocr-models.sh`.

While the version is below 1.0, a release that breaks any of these raises the minor number (0.2.3 to 0.3.0). A release
of fixes alone raises the patch number (0.3.0 to 0.3.1). Additions that break nothing also raise only the patch number
below 1.0. Examples are a new tool and a new configuration key with a safe default. A minor bump therefore always means
something broke. From 1.0 on, a break raises the major number and an addition the minor number.

The version lives in `Cargo.toml`, and the server reports it to MCP clients. I make releases with the steps in
[Make a release](docs/how-to/release.md).
