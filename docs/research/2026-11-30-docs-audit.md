# Documentation audit at 0.5.1

This record condenses three read-only reviews of the project's documents: a critique of the landing documents, a review
of the user documentation, and a truth audit against the code. All three read the repository at commit `c9cf313`
(release 0.5.1) on 30.11.2026. No command from the documents and nothing on the libvirt test bed was run, so no
example, step or behaviour claim was executed. Use the record to find, by document, what is wrong and which way the fix
goes. A finding is Should fix unless it says Must fix. A tag in parentheses names the source report (`landing` for the
critique, `docs` for the user-docs review, `truth` for the audit) and its original number; two tags mean two reports
found the same thing. "Decision needed" marks a choice I still have to make.

## Overall verdicts

The truth audit found no wrong command, path, flag, default or permission in the user documents. The verdicts below
judge whether a reader can use each document, so a page can be accurate and still not ready.

- `README.md`: not ready. No evidence it works, an overwrite hazard in the shortest path, governance before install.
- `CONTRIBUTING.md`: not ready. An outsider cannot send a change from it, and half of it is the release procedure.
- `SECURITY.md`: ready after changes. The channel works; scope, voice and next steps need work.
- `CHANGELOG.md`: ready after changes. Breaking changes unmarked, no dates, entries read as design notes.
- `LICENSE`: ready. The text was not diffed against the canonical GPL-2.0.
- `config.example.toml`: ready after changes. Complete, but live example values grant access if copied.
- `docs/tools.md`: ready after changes. A catalogue, not a reference; every tool is listed twice.
- `docs/guest-setup.md`: ready after changes. A required step hides in a note, nothing checks it, RDP does not belong.
- `docs/file-transfer.md`: ready after changes. Complete, but 50 to 100 word sentences and a buried data-loss hazard.
- `docs/screen-and-input.md`: ready after changes. One heading, no keyboard section, a second copy of the OCR guide.
- `docs/vm-management.md`: not ready. Eleven bullets of up to 330 words need headings and a split.
- `docs/templates.md`: ready after changes. The how-to ends before the template exists.
- `docs/limitations.md`: not ready. Fourteen behaviours of eight subjects; dissolve it.
- `docs/mcp-clients.md`: ready after changes. Two defects block a reader.
- `docs/goals.md`: not ready as user documentation. Contributor governance in the wrong place and voice.
- `docs/how-to/agent-test-vms.md`: ready after changes. The key caveat is last and the ISO step cannot be followed.
- `docs/how-to/ocr-models.md`: ready after changes. The best page in the set; the model for the others.
- `tests/testbed/README.md`: not ready. About 8,000 words; the catalogue comes before "run one case".

## README

- (landing F1) Must fix. Nothing shows the server working, yet the reader is asked to grant root-equivalent libvirt
  access. Fix: a "What it looks like" block under 25 lines, copied from a real test bed run (create a disposable VM,
  `exec`, delete), never written by hand.
- (landing F2) Must fix. Quick start step 3 runs `printf ... > ~/.config/virtmanager-mcp/config.toml` and destroys an
  existing file, and step 1's root-equivalent `libvirt` group is unmarked. Fix: "create the file, or add the two keys
  if it exists", and a warning on the group (a hazard is the one allowed use of bold).
- (landing F3) The first sentence defines MCP, not the project, and sentence 7 has 27 words. Fix: open with one sentence
  like the GitHub description ("MCP server that lets AI agents create, snapshot and destroy throwaway libvirt VMs,
  behind operator guardrails"), then one on the guardrails. Move the capability run to "What agents can do".
- (landing F4) The quick start serves attaching to an existing VM, not disposable VMs, and step 4 uses
  `/path/to/virtmanager-mcp` after Install put the binary on `PATH`. Fix: a second path for throwaway VMs, or a line
  saying which path this is; use `virtmanager-mcp`.
- (landing F5) Goals sit before Install: Purpose repeats the opening and the conflict rule is process. `AGENTS.md`,
  `docs/goals.md`, the roadmap and README Scope link to `README.md#goals`. Fix: keep a short "What it is not for", move
  Purpose and the rule to `docs/goals.md`, update the four anchors in one commit. Decision needed.
- (landing F6) The limits are buried and no alternative is named, although
  `docs/research/2026-11-09-vm-management-mcp-evaluation.md` surveys them. Fix: an "Is it for you?" block (who, what it
  does not do, upstream against this fork, two or three alternatives). I confirm each alternative sentence.
- (landing F7; truth T7) Prerequisites sit in six places, maturity is unstated, "ubuntu-latest" is unresolvable on
  Debian 12, and "Rust 1.94" is a third copy of `rust-version` that no rule updates. Fix: one Requirements block above
  Install (host, architecture, libvirt access, guest agent, only `qemu:///system` tested, 0.x minor releases may break),
  the minimum glibc and libvirt or "build from source", and `rust-version` named instead of the number.
- (landing F8) Configuration is 36 lines of reference that already drift (it omits `max_events` and `max_transfers`),
  and `sweep` has no home. Fix: keep three facts (where the file is read, the default denies everything, the example
  documents every key); move the rest to a configuration page or generate it from `--help`.
- (landing F9) The Safety model comes late and omits what stays possible: an allowed VM is fully controllable including
  its network, `exec` runs as root in the guest, the `libvirt` group is root on the host. Fix: move it after "What
  agents can do" with a "What it does not protect" paragraph. I supply the residual-risk facts.
- (truth T1) The Safety model and the `sweep` bullet omit that expiry deletes without `manage.delete` and that `sweep`
  refuses in read-only mode. Fix: one sentence and a link to `docs/vm-management.md`.
- (landing F10) Terms sit before Install and serve the agent rule that `AGENTS.md` pins to them. Line 70 is a naming
  rule for maintainers, "Today that registration is" goes stale, and the bold lead-ins break the bold rule. Fix: move
  Terms below the Quick start, or into `docs/vm-management.md` with `AGENTS.md` repointed; drop line 70.
- (landing F11; docs F2; truth T11) No help route. The Documentation list omits `docs/templates.md` and
  `docs/how-to/ocr-models.md`, sorts by file not by task, and "planned work" links a 362-line working ledger. Fix: an
  ordered help route (`--help`, `RUST_LOG=debug`, known limits, issue search, new issue; I confirm each), both pages,
  grouping by task, and links to the docs hub and `ROADMAP.md`.
- (landing F12; truth T8) No upgrade note, although a newer config with an unknown key fails on an older binary. The
  snippet hard-codes `version=0.5.1` and the tarball contents. Fix: "Upgrading" under Install (read `Breaking:`
  entries); take the version from the releases page; comment the CI packaging step to name the README sentence.
- (landing Consider, truth T12; cheap) Add a table of contents, three badges (CI, release, licence), `--version` as the
  install check, and "main tools" as the label of the table, which lists 32 of 47 tools.

## CONTRIBUTING

- (landing C1) Must fix. "How do I get a change accepted?" has no answer; the file sends readers to `AGENTS.md`, which
  speaks to agents. Fix: "Send a change" with the six gate commands, prerequisites (`libvirt-dev`, `mise install`),
  Conventional Commits, the `## Unreleased` entry, the refusal-test rule, the fork and pull request flow, and what gets
  a change rejected. Copy it once from `AGENTS.md` and let `AGENTS.md` point back.
- (landing C2) The release procedure sits in the outsider's file. Fix: move it to `docs/releasing.md`; repoint
  `AGENTS.md` line 18, the comment in `.github/workflows/ci.yml`, and the README Project list.
- (landing C3) The version policy has a 34-word sentence and an odd opener. Fix: split it, write "These parts of the
  project follow the version number:", link it from README Upgrading. Keep the public-interface list.
- (landing C4) Who decides is unstated. Fix: two first-person sentences: I decide, and an out-of-scope idea starts as an
  issue.
- (landing C5) Fix: say the unit tests need no libvirt and the test bed is optional for a pull request (I confirm).

## SECURITY

- (landing S1) The disclosure paragraph is plural and third person. Fix: "I will ...".
- (landing S2) "What happens next" promises nothing. Fix: state only what I will do: reply in the advisory, say when a
  fix ships, list it under `### Security` in the changelog. Give a time window only if I keep it.
- (landing S3) Nothing says what counts. Fix: four lines. Reaching a VM `allowed_vms` hides, claiming an existing VM,
  writing outside `host_pull_dirs`, deleting outside `disk_pool`, or HTTP without the token is a vulnerability; an agent
  doing what an allowed VM permits, or the `libvirt` group being root-equivalent, is not. Ask for the redacted config
  and the transport.

## CHANGELOG

- (landing CL1) Must fix. No entry is marked breaking. Examples: 0.3.0 refuses unknown tool arguments, 0.4.0 refuses
  pull destinations under `console/`, 0.5.0 needs `swtpm-tools`, libvirt 10.10 and an AppArmor rule for `tpm: true`.
  Fix: start each with `Breaking:` plus the action, first in its group.
- (landing CL2) No release has a date. Tag commit dates: 0.2.0 11.11.2026, 0.3.0 23.11.2026, 0.4.0 and 0.5.0 24.11.2026,
  0.5.1 25.11.2026. Decision needed: ISO in the heading (recommended) or dd.mm.yyyy. The CI step "Extract the changelog
  section" matches `$0 == "## X.Y.Z"`, so the same commit changes that awk line, `CONTRIBUTING.md` release step 1 and
  the `Unreleased` convention in `AGENTS.md`.
- (landing CL3) Bullets run 5 to 14 lines as design notes (0.3.0 `copy_dir_to_vm`, 0.5.0 `hibernate`). Fix: one effect
  sentence, one action, one pointer; start with 0.5.0 and 0.5.1. The 0.5.0 `<name>.vars` and AppArmor entries are the
  model.
- (landing CL4; truth T2) The 0.5.1 seal entry uses undefined jargon and says "Nothing writes a mark yet". Fix: move it
  to the release that ships sealing, or cut it to one sentence.
- (landing CL5) No entry links its release. Fix: compare links at the foot.
- (landing Consider; cheap) One group order (Keep a Changelog's), and say the file follows it and Semantic Versioning.

## LICENSE

No Must or Should findings. One cheap item (landing Consider): the README and `AGENTS.md` say "GPL-2.0", which is
ambiguous. `Cargo.toml` has no `license` field and no source file has an SPDX header. Decision needed: "only" or "or
later". Then add the `license` field and fix the wording.

## config.example.toml

- (landing E1; docs F88) Must fix. The live lines `allowed_vms = ["fedora-test", "win11"]` and
  `power_vms = ["fedora-test"]` give access and power control to VMs of those names after a plain copy, against the
  deny-all default. Fix: comment them out or use a placeholder that cannot match, and state `[]` as the default.
- (landing E2) The header names one load path. Fix: name `$XDG_CONFIG_HOME` and `--config`, and say an unknown key stops
  the server.
- (landing E3; docs F91) `# token = "change-me"` invites a known token. Fix: `YOUR_TOKEN`, the environment variable
  first, a note that the file value is plain text, and `openssl rand -hex 32`. `docs/mcp-clients.md` repeats it.
- (landing E4; docs F89; truth T10) "see docs/templates.md" and "docs/tools.md in the repository" point nowhere in a
  copy. Fix: full GitHub URLs.
- (docs F90) Defaults are implied: `os`, `firmware`, `description`, valid `uri` values, units (`max_output_bytes =
  1048576`), `max_lifetime_minutes` unset. Fix: "Default: X. Values: Y." per key.
- (truth T1) The `delete` comment omits that expiry and `sweep` delete without it. Fix: add it.
- (docs F92; landing Consider) Say "agent", not "the AI", and give the reason in a clause where `host_pull_dirs` says
  "the guest controls what a pull writes".
- (truth T9; landing Consider; cheap) One comment line per start-up rule: template name is a hostname label of at most
  63 characters, `volume` is a name not a path, `max_total_memory_mib` at least 256, zero refused for twelve limits,
  listed directories must exist. Soften the Claude Code start-directory claim (line 18).

## docs/tools.md

- (docs F12) No parameters, defaults or results. Fix: say parameters live in the tool schemas. Decision needed (see
  Set-level).
- (docs F13) The read-only column holds only emoji. Fix: "Available in read-only mode" with Yes, No, "Yes (no
  filesystems)".
- (docs F14, F16, F17) Every tool is listed twice, the conditions that hide a tool sit in cells and a closing paragraph,
  and the title covers half the page. Fix: one table per task group (Tool, What it does, Needs, Enabled by, Read-only
  mode), titled "Tools".
- (docs F15) Table 1 names libvirt calls a caller does not rely on. Fix: keep the guest and host requirements, drop the
  call names.

## docs/guest-setup.md

- (docs F18) Must fix. The RHEL block-list instruction hides in a note, names three settings without saying which
  applies, and gives no restart command. Fix: a numbered step with the exact edit and
  `sudo systemctl restart qemu-guest-agent`.
- (docs F19) Must fix. Nothing shows the agent works or what to do if it does not. Fix: "Check it" with `list_vms`, and
  a short failure list.
- (docs F20) Must fix. Windows step 1 links a source repository, not a download, and does not say how to get the
  installer into the guest or whether to restart. Fix: the download source, how to attach the ISO, the restart answer.
- (docs F21, F22) "Guest agent" is undefined, and `dnf install ... # or apt / pacman` is not copyable. Fix: two defining
  sentences confirmed against `docs/tools.md`, and one line per package manager.
- (docs F23) The Windows jobs and exit-code paragraphs are `job_*` and `wait_for` reference, and `limitations.md` links
  back in a circle. Fix: move both to one jobs section.
- (docs F24, F25, F26, F27) RDP is a second how-to with test-bed residue, no caution before opening port 3389, an NLA
  command that reads as optional, and an unlinked GNOME citation. Fix: move to `how-to/enable-rdp-in-a-guest.md`, drop
  test-bed statements, add the caution (who can reach the port, the account needs a password), say "run this to require
  NLA", and link the GNOME page with its version.
- (docs F28; truth T5) Test statements read as history, and "tested on an offline guest" is wrong because the networked
  guest is tested too. Fix: "English Windows 11 Pro guests, one offline and one on libvirt's default network"; keep
  the workaround and language limit as known limitations with the condition that ends each.

## docs/file-transfer.md

- (docs F29) Must fix. "Do not bind-mount a pull directory elsewhere ... because an overwrite deletes the replaced tree
  with whatever is mounted in it" is the fourth sentence of a 170-word bullet. Fix: a caution before the Pulls
  configuration, and one for the start-up refusals.
- (docs F30, F35, F10) 26 of 59 sentences exceed 25 words, "the AI" appears, and defaults are copied (1 GiB, 100,000, 4,
  "newest 64"). Fix: one rule per sentence, a table (Argument, Default, Effect) for `replace`, `overwrite`,
  `respect_gitignore`, `include_git`, `exclude`, and key names instead of values.
- (docs F31, F32) No `toml` example, no example call, and the start-up refusals give no message or fix. Fix: add them.
- (docs F33, F34) The `vm_addresses`, console-log and background-copy facts belong elsewhere, the Windows section needs
  headings, and "pull", "push", "staging directory" and `renameat2` are undefined. Fix: move, add headings, define.

## docs/screen-and-input.md

- (docs F36, F40) One heading covers 59 lines and there is no worked example. Fix: H2s (Coordinates, Screen conditions,
  Text recognition, Mouse, Read-only mode) and one screenshot, click and parameters.
- (docs F37; truth T6) Lines 29 to 50 copy `how-to/ocr-models.md`. Fix: one sentence and a link; define OCR on first
  use.
- (docs F38, F39) `send_keys` and `type_text` have no section, and "display head", "frame" and "tainted" are
  unexplained. Fix: a Keyboard section (key syntax, US-layout limit, early-input advice) and definitions.

## docs/vm-management.md

- (docs F41) Must fix. `detach_disk` deleting a `disk_pool` volume, `reset_vm` or `delete_vm` discarding saved state,
  and changing a template volume in use all come late in long bullets. Fix: a caution before each operation.
- (docs F42, F43, F48) Eleven bold-labelled bullets, 25 of 59 sentences over 25 words, "the AI", and `"off"` against
  `false`. Fix: an H2 per subject, a hardware table (Item, Linux, Windows), one feature per sentence. Split by headings
  before sentence work.
- (docs F44) "All of it is off by default" has no antecedent, and the first block enables four operations while saying
  "separately". Fix: show `create = true`, `disk_pool`, `iso_dirs` only.
- (docs F45; truth T2) "A VM under a seal" is undefined and no tool can create a seal. Fix: remove the phrase until
  sealing ships, then define it. Also define or link "generation", "enlightenments", "tainted" and "OVMF".
- (docs F46, F47) The template block (lines 73 to 101) is a third copy, the `sweep` timer has no unit, and the page
  holds a past-version note and session-sharing rationale. Fix: one paragraph and a link, a timer unit or an operations
  page, the note to the changelog, and a "Sharing between sessions" section.
- (truth T1) Expiry and `sweep` delete a server-created VM and its `disk_pool` volumes when `manage.delete` is false,
  and no document says so. This is intended: `docs/plans/disposable-vms-design.md` says of the sweep, "It does not need
  `manage.delete`, because the lifetime is the operator's policy, but it touches only owned VMs that have `expires`."
  The gap is documentation only, with no code change. Fix: in the templates paragraph say expiry deletes without
  `manage.delete`, `sweep` refuses in read-only mode, and `sweep` exits 1 when any deletion failed (a public interface
  per `CONTRIBUTING.md`, stated today only in the test bed README). This page owns the `sweep` contract.

## docs/templates.md

- (docs F49) Must fix. The how-to builds a volume and stops. Fix: "Register the template" (the
  `[manage.templates.<name>]` block, `manage.create`, `disk_pool`) and "Check it" with `list_templates`.
- (docs F50, F51) Eight tools with no package names, and thin failure paths. Fix: Debian and Ubuntu package names, and
  one line each for a checksum mismatch, an existing `t-tpl-build`, a killed script.
- (docs F52) The hazard closes the page as a rule. Fix: an "Update a template" section with the caution first; this page
  owns it and the other three copies link here.
- (docs F53) The title promises more than the Debian 13 build. Fix: say so, and point to the open custom-templates item.
- (truth T13; cheap) Name `--uri` and `--cache`; the cache follows `XDG_CACHE_HOME`.

## docs/limitations.md

- (docs F54, F56) Dissolve the page by subject, with a word comparison for each move. Console bullets and early input go
  to a console page that opens with the model (session, run, generation, offset); waits to a `wait_for` page; job files
  to a jobs page; `vm_events` and `vm_stats` to `tools.md`; `exec`, `write_file` and `stop_vm` to their tool sections;
  `type_text` to the Keyboard section; disks and AppArmor to `vm-management.md`; `RUST_LOG` to the README. Then delete
  the file and its README line.
- (docs F55) `write_file` and `copy_to_vm` need `guest-exec`, a setup prerequisite in a footnote. Fix: state it once in
  `guest-setup.md`.
- (docs F57, F58) Bullets of 100 to 130 words, and "Volume-type disks failed to open under Ubuntu's AppArmor setup" is
  past tense. Fix: one rule per sentence; state present behaviour with the platform, or drop it.

## docs/mcp-clients.md

- (docs F59) Must fix. The instruction files are plain code with no link and are not in the tarball. Fix: link them in
  the repository (or their new location).
- (docs F60) Must fix. The HTTP example's first command runs in the foreground, and `change-me` invites copying. Fix:
  say the second command needs another terminal, use `YOUR_TOKEN`, and note the header token is visible to local users.
- (docs F61, F62, F63) No `--config` or environment example for stdio, a promise of other clients it does not show, and
  "inventory directory" undefined. Fix: show `--config` and `-e KEY=value`, state which clients were exercised, add one
  sentence, and link the Safety model.

## docs/goals.md

Wording changes to the goals need approval under the project's goal-change rule, so decide before editing.

- (docs F64, F66) It is contributor governance in the user docs, and three files each carry a piece of the goals. Fix:
  keep it out of the user hub, and either merge it into the README Goals section or CONTRIBUTING and delete it, or keep
  it as the single goals page. Decision needed.
- (docs F65) It uses third-person wording for who approves changes, as do README Scope and `AGENTS.md`. Fix: decide the
  wording once, in first person or a neutral passive.
- (docs F67) The Method section is a rule for every task that belongs once in `AGENTS.md`, and "the guardrail refusal
  tests prove it" vouches. Fix: move the rule; say what the tests check.

## docs/how-to/agent-test-vms.md

- (docs F68) Must fix. "Every agent that reaches this server shares those VMs" comes last but decides whether to set
  `delete = true`. Fix: a caution in the introduction.
- (docs F69) Must fix. Step 3 assumes an ISO already in a pool. Fix: say where ISOs come from, with a checksum check and
  a download command.
- (docs F70, F73) Prerequisites are scattered (`libvirt-qemu:kvm` is Debian and Ubuntu only), and no step shows success,
  failure, or where the log is. Fix: one prerequisites block and expected output with failure paths.
- (docs F71, F72) Two tasks in one guide, and "Who owns the files" is 25 lines of explanation. Fix: move the template
  steps to `docs/templates.md`; keep the `virsh vol-*` rule and the replace-an-ISO step.
- (docs F74) "1440 is the default" copies a value, `secure_boot = false` clashes with `"off"`, and `iso_dirs` differs
  from `vm-management.md`. Fix: name the key, use one spelling, note the path.

## docs/how-to/ocr-models.md

- (docs F75, F76; truth T6) Two explanation sections, the `ocrs` and `rten` versions (mirrors of `Cargo.lock`), the 15
  minutes, a test sentence, and a dated research note cited for where the hashes live. Fix: keep what an operator acts
  on; name the files that hold the sums. This page owns the OCR facts (about 12 MiB, 4 threads, directory, hashes);
  other pages keep one-line pointers.
- (docs F77, F78) A second `claude mcp add` of the same name may fail, the page is Claude Code only, "the issue tracker"
  has no link, and "from a checkout" omits the tarball. Fix: give the removal or config alternative, link
  `docs/mcp-clients.md` and the tracker, say "release directory or checkout".

## tests/testbed/README.md

- (docs F79) Must fix. Nothing says the scripts change libvirt on the host. Fix: a caution at the top that they touch
  only `trial-deb13`, the pool `agent-vms` and names starting `t-` (check what `run-all.sh` deletes first).
- (docs F80, F81, F82) The catalogue comes before "Run a case", prerequisites are scattered, and table cells reach 2,500
  characters that repeat each case's `expect` fields. Fix: Prerequisites and "Run a case" first, a one-line purpose per
  case grouped by area, then split into `README.md`, `guests.md` and `manual-checks.md`, one move at a time.
- (docs F83, F84, F85) Dated trials, "on this host" and failed attempts sit in a living page, ten references like
  `See "The Windows guest"` have no links, and pins are copied inline (`virtio-win-0.1.302`, OpenWrt URL, ISO names).
  Fix: state each pin once with what, why and how to update; move failed attempts to `docs/research/`; use anchors.
- (docs F86) The root-only expiry check sets `chattr +i` in step 2 and clears it in step 5, so a failure between leaves
  the pool stuck. Fix: a caution before step 2 with the undo command.
- (docs F87) Cells hold 30 to 50 word sentences, and "the unit", "the gate" and "the caps case" are undefined. Fix:
  define or avoid them.
- (truth T3) "Cloud images did not work on this host" contradicts the template feature. Fix: scope it to
  `virt-install --cloud-init user-data=...`, say the seed-disk route works, link `docs/templates.md`.
- (truth T4) The file table says `config-templates.toml` defines five templates; it defines six. Fix: drop the count.

## Set-level

- (docs F1, truth T10; landing Consider) Must fix. The tarball has no `docs/`, `CONTRIBUTING.md`, `SECURITY.md` or
  example instruction files, so relative links in the shipped README, `config.example.toml` and `docs/mcp-clients.md`
  point at nothing. Fix: absolute GitHub URLs, and "release directory or checkout" where a script is used. Decision
  needed: ship `docs/` instead.
- (docs F3) Must fix. A new operator meets questions no page answers: troubleshooting (empty `list_vms`, permission
  denied before the group change applies, an overlapping pull directory, `401`, a silent guest agent), where parameters
  live, operations (a `sweep` timer, HTTP as a service, clearing console logs), a table of which VMs an agent reaches,
  non-Debian paths, a route from an empty host to a first disposable VM, and a page for agent users. Fix: write each
  page when its first content exists.
- (docs F2) There is no hub. Fix: `docs/README.md` grouped by task (Set up, Use the tools, Safety model, Configuration,
  Fix a problem, Contribute), with a "start here" line per reader, linking by title and holding no facts.
- (docs F4, F5, F6; truth duplicates table) The same facts sit in several pages, and pages mix rule, procedure and
  rationale. Keep the home page's text and replace the rest with a sentence and a link:

| Fact | Home |
| -- | -- |
| Which tools read-only mode and missing config hide; `vm_addresses` order | `docs/tools.md` |
| Server-created VMs count as allowed; the `sweep` contract | `docs/vm-management.md` |
| Defaults and limits | `config.example.toml` |
| OCR models | `docs/how-to/ocr-models.md` |
| Template block; "never change a template volume" | `docs/templates.md` |
| Pull and share directory rules | `docs/file-transfer.md` |
| `guest-exec` for file writes; the Windows `QEMU-GA` restart bug | `docs/guest-setup.md` |
| `wait_for` and background copies; Linux and Windows jobs | a new `wait_for` page; one jobs section |
| Rust version; release contents and version | `Cargo.toml`; `ci.yml`, README as pointer |
| `RUST_LOG` | README |

- (docs F7; landing voice) House-rule departures: bold lead-ins (11 in `vm-management.md`, product names in
  `guest-setup.md`, README Terms), "the AI" in three files, third-person self-reference in `goals.md`, `SECURITY.md` and
  `AGENTS.md`, the README calling the reader "the operator" then "your", and ISO dates in test bed prose. The
  markdownlint config promises trailing-backslash breaks that no file uses. Decision needed: fix the comment or adopt
  the backslash.
- (docs F8, F10) Noise: past-version notes, dated trials, contributor process in user pages, path-shaped link text.
  Defaults copied into prose (1440, 64 results, 50 s, 600, 12 MiB, 5 s). Fix: name the role and key and link.
- (docs F9) Define in README Terms or a glossary: guest agent, agent (user of the tools), server-created against managed
  VM, pull and push, job, and the console model. Use one label (`qemu-ga`, "QEMU-GA", "guest agent" are one concept).
- (docs F11) Decision needed: link per-tool parameters to the tool schemas, or generate a reference page from them.

## Layout

- (layout) The context checker reported 18 findings at `39f8b60`: 15 pages unreachable (`CONTRIBUTING.md`,
  `SECURITY.md`, every `docs/*.md` and `docs/how-to/*`, the example files) because `AGENTS.md` has no routing index, and
  3 line-number references in a finished plan. Fix: a routing index in `AGENTS.md` or the hub.
- (layout) `docs/plans/` holds 18 flat files: five designs, twelve implementation plans and the roadmap ledger. Only the
  custom-templates plan is active. Fix: `git mv` finished plans to `docs/plans/archive/` in their own commit, and
  correct stale status lines ("Status: plan for ..." on built plans, "approved design; plan for the build" on
  windows-push-staging). Open question: whether designs move to `docs/design/`.
- (landing; docs F1, F59; layout) `example-global-CLAUDE.md` and `example-global-AGENTS.md` look like instruction files
  at the root. Fix: move them under names other than exactly `CLAUDE.md` or `AGENTS.md`, so an agent working there does
  not load them. Decision needed: `examples/` or `docs/examples/`. Same commit: `docs/mcp-clients.md` lines 40 to 41,
  `AGENTS.md` lines 13 and 43, `.pre-commit-config.yaml` lines 153 and 168, `.markdownlint-cli2.jsonc` line 132, an
  `## Unreleased` entry. Leave 0.3.0 and `docs/plans/` mentions.
- (landing) `AGENTS.md` and the `CLAUDE.md` symlink stay; one line in `CONTRIBUTING.md` says what `AGENTS.md` is. The
  untracked scratch directory is missing from `.gitignore`, which holds only `/target`.
- (landing; layout) `docs/plans/fork-roadmap.md` is a 4.8k-word working ledger linked as "planned work". Add a one-page,
  undated `ROADMAP.md` (Now, Next, Later, Not planned) and keep the ledger. `tests/testbed/README.md` splits as above.

| Missing file | Action | Reason |
| -- | -- | -- |
| `.github/ISSUE_TEMPLATE/` (bug form, `config.yml`) | Add | Issues are the only help channel; bugs need versions, guest, agent status, redacted config, log. Disable blank issues; link security reports to the advisory form. |
| `.github/PULL_REQUEST_TEMPLATE.md` | Add, small | Five lines linking the gate in `CONTRIBUTING.md`; low urgency, no outside pull request exists. |
| `ROADMAP.md` | Add | See above. |
| `CODE_OF_CONDUCT.md` | Defer | No outside interaction yet; adopt the Contributor Covenant verbatim at the first outside contributor. |
| Feature request template, `SUPPORT.md`, `GOVERNANCE.md`, `FUNDING.yml` | Skip | The roadmap, README help route and one `CONTRIBUTING.md` sentence serve; no sign of funding. |

## Unverified

| Claim | Check |
| -- | -- |
| Tarball holds exactly the listed files | `gh release download v0.5.1` into an empty directory, then `tar -tzf` |
| Binary's glibc and libvirt minimums; Fedora and Arch package names; `libvirt` group | Install on each distribution |
| `claude mcp add` as shown, a repeated add, `--header`, Claude Desktop JSON, the Codex path | Run against a throwaway Claude Code configuration |
| Changelog behaviour claims, tag dates, and what counts as breaking | Read each entry against `src/`; compare release times; I decide |
| `LICENSE` equals the canonical text; upstream's licence agrees | Diff against the FSF text; read upstream's `LICENSE` |
| Test bed expectations, what `run-all.sh` removes, the 4 of about 22 restart rate, timings | Run `run-all.sh` on the development host; read its cleanup |
| Whether `mcp_call.py` accepts a description field | Read `tests/testbed/mcp_call.py` |
| Windows behaviour (`taskkill`, `tar.exe`, code pages), `virtio-win` source and restart | Run the `win-*` cases on `t-win11`; read the virtio-win page |
| RHEL `BLOCK_RPCS`, `FILTER_RPC_ARGS`; package names for the guest agent and template tools | Read the RHEL package sysconfig and package indexes |
| GNOME `grdctl` steps | Run them in a GNOME guest |
| Linux `copy_dir_to_vm` ownership (the archive writes uid 0) | Run `transfer-push.json` |
| `make-template.sh` steps; OCR download host, sizes, exit codes | Run each script in a throwaway directory |
| Pool modes 0711 and 0600; `allowed_vms = []` with management on hides existing VMs | Run `agent-test-vms.md` on a clean host |
