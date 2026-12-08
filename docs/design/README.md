# Designs

A design says how a feature works and why: its decisions, behaviour, invariants and risks. It stays current while the
feature exists, and where the code and a design disagree, the code wins and the design is corrected. An implementation
plan orders the build of one design, records each step's commits, test-bed results and reviews, and moves to
[`docs/plans/archive/`](../plans/archive/) once the build is done. The [roadmap](../../ROADMAP.md) lists the features,
and [`TODO.md`](../../TODO.md) the open work.

| Design | What it covers | Implementation plans |
| -- | -- | -- |
| [Disposable VMs](disposable-vms.md) | VMs made from templates in seconds, reset and expiry | [The build](../plans/archive/disposable-vms-implementation-plan.md) |
| [Live interaction](live-interaction.md) | Waits, console input, screen text, the mouse and background jobs | [Waits, console and Linux jobs](../plans/archive/live-interaction-run-1-implementation-plan.md), [screen and mouse](../plans/archive/live-interaction-run-2-implementation-plan.md), [Windows jobs](../plans/archive/live-interaction-run-3-implementation-plan.md) |
| [Guest transfer](guest-transfer.md) | File and directory copies between host and guest, and guest addresses | [Linux guests](../plans/archive/guest-transfer-run-1-implementation-plan.md), [Windows directories](../plans/archive/guest-transfer-run-2-implementation-plan.md), [Windows transfer fixes](../plans/archive/transfer-followups-implementation-plan.md) |
| [Windows push staging](windows-push-staging.md) | Where a push into a Windows guest unpacks before it moves into place | [The build](../plans/archive/windows-push-staging-implementation-plan.md) |
| [Seeing what happened](seeing-what-happened.md) | Console capture from the first byte, VM events and resource statistics | [The build](../plans/archive/seeing-what-happened-implementation-plan.md) |
| [Custom templates](custom-templates.md) | Templates captured from VMs or imported from images, built images and UEFI variables | [The build](../plans/archive/custom-templates-implementation-plan.md) |
| [Config reload](config-reload.md) | Reloading the config file on SIGUSR1 | Built without a plan |

## Before designing display, input or remote-host work

[DeskVNC](https://github.com/psmux/DeskVNC), an open-source Rust VNC client with MCP support, has served as the display
client for these VMs. Read its implementation before designing display, input or remote-host work. Two notes record
what it does at commit `a7176e6`: [display, input and RDP](../research/2026-11-30-deskvnc-display-and-input.md) and
[SSH tunnels](../research/2026-11-30-deskvnc-ssh-tunnels.md). Its SSH crates link `russh`, which is Apache-2.0 only and
cannot join a GPL-2.0-only build. Its own crates are MIT OR Apache-2.0, so the MIT option applies to them.
