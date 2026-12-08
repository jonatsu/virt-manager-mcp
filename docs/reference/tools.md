# Tools

This page lists every tool the server can offer, what each tool needs, and what turns it on or hides it. Each tool's
parameters, defaults and results are in its schema, which your MCP client lists.

## What hides a tool

A tool that is off is not advertised at all, so an agent never sees it. These settings hide tools:

- The `read_only` setting hides every tool that changes a VM or the host, and `guest_info` and `screenshot`, which
  read what runs inside a guest. The "Available in read-only mode" column of
  the tables below marks which tools stay.
- A feature that is not set up hides the tools that depend on it. The "Enabled by" column names the setting.
- `start_vm` and `stop_vm` are hidden while `power_vms` is empty, unless VM management is on.
- The copy tools are hidden while their host directories are not configured. `copy_to_vm` and `copy_dir_to_vm` need a
  shared host directory (`host_share_dirs` or `share_project_dir`). `copy_from_vm` and `copy_dir_from_vm` need
  `host_pull_dirs`.

[How the server decides what an agent can reach](../concepts.md) explains the settings behind these columns.

## How the server reaches the guest

The QEMU guest agent (`qemu-ga`) is a service that runs inside the guest. The server talks to it over a virtio-serial
channel, and through it the server runs commands and reads and writes files in the guest. Most tools need it. [Set up
a guest](../how-to/set-up-a-guest.md) installs it.

| Channel | Tools | What the VM or guest needs |
| -- | -- | -- |
| Guest agent | `exec`, `read_file`, `write_file`, `list_dir`, `stat_path`, `guest_info`, the copy tools, `job_*` | The guest agent running in the guest. Jobs work on Linux and Windows guests. |
| Console | `console_open`, `console_read`, `console_write`, `console_close` | A `<console>` or `<serial>` device, and a getty on it in the guest. |
| Graphical display | `screenshot`, `send_keys`, `type_text` | A graphics device. SPICE and VNC both serve these tools. |
| QEMU monitor | `mouse` | A graphics device and a USB tablet. |
| libvirt | `start_vm`, `stop_vm`, `vm_events`, `vm_stats`, and the VM management tools | Nothing. A graceful `stop_vm` needs ACPI or the guest agent. |
| Several channels | `wait_for` | Whatever each condition needs; `screen_text` needs the OCR models. |

`list_dir` and `stat_path` run fixed helper commands through the guest agent's `guest-exec` call: `stat` and `find` on
Linux, PowerShell on Windows. The guest agent has no directory listing of its own. The path reaches the helper as
data, never as shell code.

## Tools by task

### See VMs and what happened to them

| Tool | What it does | Needs | Enabled by | Available in read-only mode |
| -- | -- | -- | -- | -- |
| `list_vms` | Lists the VMs you may access with their power state, whether `start_vm` and `stop_vm` may act on them, whether the management tools may, and for running VMs the guest agent status and OS family. | Nothing | Always | Yes |
| `vm_addresses` | Gives a running VM's addresses per interface, with the source of each. | Nothing | Always | Yes, without the guest agent as a source |
| `vm_events` | Lists what happened to a VM since the server started, with the cause of each. | Nothing | Always | Yes |
| `vm_stats` | Reports a running VM's CPU, memory, disk, network and filesystem use from two samples a second apart. | Guest memory figures need a balloon device with a stats period and a balloon driver in the guest. Filesystems need the guest agent. | Always | Yes, without filesystems |

### Run commands and read files in the guest

| Tool | What it does | Needs | Enabled by | Available in read-only mode |
| -- | -- | -- | -- | -- |
| `exec` | Runs a shell command (`sh`, `bash`, `cmd` or `powershell`) or a program with arguments, with a timeout. | Guest agent | Always | No |
| `read_file` | Reads a guest file as text, or as base64 for binary content. | Guest agent | Always | Yes |
| `write_file` | Overwrites or appends to a guest file, from text or base64. | Guest agent, and `guest-exec` on Linux guests | Always | No |
| `list_dir` | Lists a guest directory. | Guest agent | Always | Yes |
| `stat_path` | Gives the metadata of one guest file or directory. | Guest agent | Always | Yes |
| `guest_info` | Gives the guest's OS, hostname, network interfaces, filesystems, users and timezone. | Guest agent | Always | No |

### Copy files between the host and a guest

[File transfer](file-transfer.md) describes the host directories and the rules of each tool.

| Tool | What it does | Needs | Enabled by | Available in read-only mode |
| -- | -- | -- | -- | -- |
| `copy_to_vm` | Copies a host file into the guest. | Guest agent, and `guest-exec` on Linux guests | `host_share_dirs` or `share_project_dir` | No |
| `copy_dir_to_vm` | Pushes a host directory into a Linux or Windows guest as a `tar` archive. | Guest agent | `host_share_dirs` or `share_project_dir` | No |
| `copy_from_vm` | Copies a guest file into a pull directory on the host. | Guest agent | `host_pull_dirs` | No |
| `copy_dir_from_vm` | Pulls a Linux or Windows guest directory into a pull directory as a `tar` archive that the server unpacks itself. | Guest agent | `host_pull_dirs` | No |

### Run long commands in the background

[Jobs](jobs.md) describes where a job lives and how it ends.

| Tool | What it does | Needs | Enabled by | Available in read-only mode |
| -- | -- | -- | -- | -- |
| `job_start` | Starts a long command detached in a Linux or Windows guest. | Guest agent | Always | No |
| `job_read` | Reads a job's output and state. | Guest agent | Always | Yes |
| `job_list` | Lists the jobs in a guest. | Guest agent | Always | Yes |
| `job_stop` | Stops a running job. | Guest agent | Always | No |

### Use a console and wait for conditions

[Console and waits](console-and-waits.md) describes both.

| Tool | What it does | Needs | Enabled by | Available in read-only mode |
| -- | -- | -- | -- | -- |
| `console_open` | Attaches to the VM's serial console. | A console device and a getty | Always | Yes |
| `console_read` | Reads buffered console output. | An open console, or a VM that has run one | Always | Yes |
| `console_write` | Sends text to the console, optionally paced per byte or per chunk. | An open console | Always | No |
| `console_close` | Detaches from the console. | An open console | Always | Yes |
| `wait_for` | Waits for the first of several conditions and says which one held. A match can attach a screenshot. | See the conditions in [Console and waits](console-and-waits.md#conditions) | Always | Yes, except the `command` and screen conditions and the screenshot attachment |

### Start and stop VMs

| Tool | What it does | Needs | Enabled by | Available in read-only mode |
| -- | -- | -- | -- | -- |
| `start_vm` | Starts a shut-off VM, resumes a paused one, or wakes a suspended one. | Nothing | The VM in `power_vms`, or a VM the server created while VM management is on | No |
| `stop_vm` | Shuts a VM down gracefully, or powers it off with `force`. | Nothing; a graceful stop needs ACPI or the guest agent | As `start_vm` | No |

### See the screen and send input

[Screen and input](screen-and-input.md) describes coordinates, the keyboard and the mouse.

| Tool | What it does | Needs | Enabled by | Available in read-only mode |
| -- | -- | -- | -- | -- |
| `screenshot` | Takes a PNG of the whole screen or of a `region`, downscaled to 1280 pixels wide by default. | A graphics device | Always | No |
| `send_keys` | Presses key combinations such as `ctrl+alt+delete` or `win+r`. | A graphics device | Always | No |
| `type_text` | Types text on a US keyboard layout. | A graphics device | Always | No |
| `mouse` | Moves, clicks, double-clicks, drags or scrolls at a point of a full-screen screenshot. | A graphics device and a USB tablet | Always | No |

### Create, change and delete VMs

[VM management](vm-management.md) describes each operation. In read-only mode the server hides every tool in these
tables.

| Tool | What it does | Needs | Enabled by | Available in read-only mode |
| -- | -- | -- | -- | -- |
| `create_vm` | Creates a shut-off VM, with a new empty disk or a sparse copy of an image from the host, on the virtio, SATA or USB bus. | A `disk_pool`, and `host_share_dirs` for `disk_image` | `manage.create` | No |
| `list_templates` | Lists the templates that `create_vm_from_template` can use, with their origin, ID, OS, firmware, Secure Boot mode, TPM, hibernation, memory, vCPUs, space on disk and the number of VMs made from them, and lists the agent-made templates that are incomplete, with the reason. | A template | `manage.create`, and a template or `manage.agent_templates` | No |
| `template_create` | Makes a template in the background: imports a raw or qcow2 image from the host with the hardware a VM from it takes as its defaults, or captures a shut-off VM that the server created, with its boot disk, UEFI variables and hardware. | `host_share_dirs` for an image | `manage.create` and `manage.agent_templates` | No |
| `template_delete` | Deletes an agent-made template, finished or not: its disk, its firmware variables and its record. It refuses while any volume backs onto the disk, while the template's import or capture still runs, and for a config template. | Nothing | `manage.agent_templates` and `manage.delete` | No |
| `create_vm_from_template` | Creates a disposable VM from a template, optionally with a lifetime. It takes the template's memory, vCPUs, TPM and hibernation unless the call overrides them, and may choose firmware and Secure Boot, which a template captured from a VM refuses. It takes an optional `capture_id`, the ID that `list_templates` shows, and refuses a template that has another ID now. | A template | `manage.create`, and a template or `manage.agent_templates` | No |
| `reset_vm` | Returns a VM made from a template to the template's state. | A template | `manage.create`, `manage.delete`, and a template or `manage.agent_templates` | No |
| `delete_vm` | Deletes a shut-off VM, its disks in `disk_pool` and the state saved with its snapshots. | Nothing | `manage.delete` | No |
| `describe_vm` | Shows a VM's configuration. | Nothing | Any `manage` operation | No |
| `list_isos` | Lists the ISO files that `create_vm` and `set_cdrom` may use. | `iso_dirs` | `manage.create` or `manage.reconfigure`, and `iso_dirs` | No |
| `configure_vm` | Changes a VM's vCPUs and memory in its persistent configuration. | Nothing | `manage.reconfigure` | No |
| `attach_disk` | Creates a new disk in `disk_pool` and attaches it. | A `disk_pool` | `manage.reconfigure` | No |
| `detach_disk` | Detaches a disk from a shut-off VM and deletes its volume if it is in `disk_pool`. | Nothing | `manage.reconfigure` | No |
| `set_cdrom` | Inserts or ejects an ISO, or adds a CD-ROM drive to a shut-off VM. | `iso_dirs` | `manage.reconfigure` | No |
| `set_display` | Changes a shut-off VM's display to SPICE, VNC or both. | Nothing | `manage.reconfigure` | No |
| `attach_nic` | Adds a network interface on an allowed network. | Nothing | `manage.reconfigure` | No |
| `detach_nic` | Removes a network interface by its MAC address. | Nothing | `manage.reconfigure` | No |
| `snapshot_create` | Creates a snapshot, and saves a shut-off VM's variables and TPM state with it. | Nothing | `manage.snapshots` | No |
| `snapshot_list` | Lists a VM's snapshots, oldest first, with the state saved for each. | Nothing | `manage.snapshots` | No |
| `snapshot_revert` | Reverts a VM to a snapshot, with its variables and TPM state when it is shut off, or rolls back a revert that was cut short (`abandon`). | Nothing | `manage.snapshots` | No |
| `snapshot_delete` | Deletes a snapshot and the state saved with it. | Nothing | `manage.snapshots` | No |

## Details of single tools

### `exec`

`exec` is not interactive: it returns the output when the process exits. When the timeout passes, the server tries to
kill the process, with `kill -KILL` on Linux and `taskkill /F /T` on Windows. On Linux, children of the shell may
survive.

### `write_file`

On a Linux guest, `write_file` gives a new file mode 644, or the octal `mode` you pass, up to `777`. An overwrite or an
append keeps an existing file's mode unless you pass `mode`. A Windows guest has no mode bits and refuses `mode`.

The guest agent itself would create the file world-writable, so the server sets the mode before it writes any data. For
that it runs `test`, `chmod` and `rm` through `guest-exec`. An agent that allows file operations but blocks
`guest-exec` therefore cannot write files, and neither can `copy_to_vm`, on a Linux guest.

### `stop_vm`

Without `force`, `stop_vm` asks the guest to shut down and waits up to `wait_secs`, 60 seconds by default and at most
300\. A guest that ignores ACPI and has no guest agent does not shut down. Call `stop_vm` with `force: true` to power it
off. Windows also ignores the ACPI power button while a user is logged on, so a graceful stop relies on the guest agent
there.

### `vm_addresses`

For each interface, `vm_addresses` takes libvirt's DHCP lease, then the guest agent's answer, then the host's ARP
table, and names the source it used. Only a lease comes from outside the guest. The agent's answer and the ARP table
are the guest's own claims, so a compromised guest can name another VM's address or a host address.

A VM can have a network interface without a host-side device name, such as a passed-through device. Then the server
skips the lease and ARP sources, and only the guest agent can answer.

### `vm_events`

The server records each visible VM's starts, stops, crashes, reboots and similar events in memory. It keeps up to
`limits.max_events` per VM, until the server exits or the VM is deleted. `vm_events` lists them.

Some events happen outside any tool call, such as a guest panic. The next reply to a call that names the VM then ends
with a notice. The notice appears once per server process, whichever client makes the call. With several agents on one
server, only the first sees the notice, and the others find the records with `vm_events`.

### `vm_stats`

`vm_stats` reports one snapshot from two samples about a second apart. It keeps no history, so a spike that ended before
the call leaves no trace. Its filesystem figures come from the guest agent and are the guest's own claim.
