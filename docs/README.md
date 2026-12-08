# virtmanager-mcp documentation

These pages are for operators who run the server and set up VMs for agents, and for agents that use its tools. Start
with the [README](../README.md) to install the server and connect a first VM.

## Understand how access works

- [How the server decides what an agent can reach](concepts.md): the grant in the config, the VMs the server owns,
  and the terms the docs use.
- [Project goals](goals.md): what the project is for, its constraints and its scope.

## Set things up

- [Set up a guest](how-to/set-up-a-guest.md): install the QEMU guest agent and a serial console in Linux and Windows
  guests.
- [Enable RDP in a guest](how-to/enable-rdp-in-a-guest.md): reach a Windows or GNOME guest with a remote desktop client.
- [Connect an MCP client](how-to/connect-an-mcp-client.md): register the server over stdio or HTTP, and give your
  agents instructions.
- [Give agents their own test VMs, and none of yours](how-to/agent-test-vms.md): create the storage pool and give
  agents VMs of their own while yours stay hidden.
- [Create a template by hand](how-to/create-a-template-by-hand.md): build a template volume in that pool, state what a
  template must hold, and register it in the config.
- [Install the text recognition models](how-to/ocr-models.md): enable the `screen_text` wait condition.

## Look up a tool or behaviour

- [Tools](reference/tools.md): every tool, how it reaches the guest, and what read-only mode hides.
- [VM management](reference/vm-management.md): creating, reconfiguring, snapshotting and deleting VMs, and templates.
- [File transfer](reference/file-transfer.md): host directories and the copy tools, including Windows directories.
- [Screen and input](reference/screen-and-input.md): screenshots, keyboard and mouse input, and screen text
  recognition.
- [Console and waits](reference/console-and-waits.md): the serial console, boot capture, console logs and `wait_for`.
- [Jobs](reference/jobs.md): background commands in a guest, on Linux and Windows.
- [Configuration](reference/configuration.md): where the config file lives, command-line flags and environment
  variables.
- [`config.example.toml`](../config.example.toml): every configuration key with its default.

## Work on the project

- [Contributing](../CONTRIBUTING.md): how to send a change.
- [Test bed](../tests/testbed/README.md): run the libvirt-backed test cases.
- [TODO](../TODO.md): open work, in the order it is taken up.
- [Roadmap](../ROADMAP.md): the features, in the order they are taken up.
- [Designs](design/README.md): how each feature works, with its implementation plans.
- [Closed fixes](plans/archive/fixes-done.md): the numbered fixes that older commits cite.
- [Make a release](how-to/release.md): tag a version and publish its GitHub release.
