//! MCP tool definitions.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResponse, CallToolResult, ContentBlock, Implementation, ProgressNotificationParam,
    ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::agent::{self, Agent, ExecSpec, Shell, shell_spec};
use crate::config::{Config, SecureBoot};
use crate::console::{
    CLOSED_BY_CONSOLE_CLOSE, Consoles, LibvirtOpener, OpenRequest, Pacing, Run, VmId,
};
use crate::events::{self, Cause, Events, Kind, Record};
use crate::graphics::DisplayKind;
use crate::guestpath::GuestPath;
use crate::hypervisor::{self, Hypervisor};
use crate::image::ForcedFormat;
use crate::manage::DiskBus;
use crate::start::Starting;
use crate::templates;
use crate::{
    addresses, ansi, dirpull, display, fsops, jobs, manage, mouse, ocrfetch, pull, push, stats,
    transfer, wait,
};

/// Time a console write may take beyond its pauses, for a slow guest to take the bytes.
const WRITE_MARGIN: Duration = Duration::from_secs(10);

/// How long stop_vm waits for a console session to see its stream end once the VM is off; the reader polls every
/// 30 ms, so this is ample.
const CONSOLE_END_WAIT: Duration = Duration::from_secs(2);

/// Tools hidden in read-only mode.
const MUTATING_TOOLS: &[&str] = &[
    "guest_info",
    "exec",
    "write_file",
    "console_write",
    "screenshot",
    "send_keys",
    "type_text",
    "mouse",
    "start_vm",
    "stop_vm",
    "copy_to_vm",
    "copy_from_vm",
    "copy_dir_to_vm",
    "copy_dir_from_vm",
    "job_start",
    "job_stop",
];

/// Tools behind [manage] create / delete / reconfigure / snapshots.
const CREATE_TOOLS: &[&str] = &["create_vm"];
/// Tools behind [manage] create with at least one template.
const TEMPLATE_TOOLS: &[&str] = &["list_templates", "create_vm_from_template"];
/// Behind [manage] create and `agent_templates`, whatever the config's templates are.
const AGENT_TEMPLATE_CREATE_TOOLS: &[&str] = &["template_create"];
/// Behind [manage] delete and `agent_templates`: an agent-made template is deleted like a VM.
const AGENT_TEMPLATE_DELETE_TOOLS: &[&str] = &["template_delete"];
/// Behind [manage] create and delete with at least one template, because a reset destroys disk state.
const RESET_TOOLS: &[&str] = &["reset_vm"];
const DELETE_TOOLS: &[&str] = &["delete_vm"];
const RECONFIGURE_TOOLS: &[&str] = &[
    "configure_vm",
    "attach_disk",
    "detach_disk",
    "set_cdrom",
    "set_display",
    "attach_nic",
    "detach_nic",
];
const SNAPSHOT_TOOLS: &[&str] = &[
    "snapshot_create",
    "snapshot_list",
    "snapshot_revert",
    "snapshot_delete",
];

pub struct State {
    pub hv: Hypervisor,
    pub consoles: Consoles,
    /// The OCR recogniser, loaded from `display.ocr_models` by the first `screen_text` wait and shared after.
    pub ocr: Mutex<Option<Arc<display::Recognizer>>>,
    /// The model download that `VIRTMANAGER_OCR_DOWNLOAD=1` started, which the first load waits on.
    pub ocr_download: Option<Arc<ocrfetch::Download>>,
    /// Host destinations of the pulls running in this process.
    pub pulls: pull::Destinations,
    /// Copies running in, or finished by, this process.
    pub transfers: transfer::Transfers,
    /// Every visible VM's event log.
    pub events: Arc<Events>,
    /// The VMs whose start is under way.
    pub starting: Starting,
}

#[derive(Clone)]
pub struct VirtServer {
    state: Arc<State>,
    tool_router: ToolRouter<Self>,
}

// ---- parameter types ----------------------------------------------------------

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VmParam {
    /// Name of the VM (as shown in virt-manager).
    pub vm: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExecParams {
    pub vm: String,
    /// Shell command line to run. Use either `command` or `program`.
    pub command: Option<String>,
    /// Shell that interprets `command`.
    #[serde(default)]
    pub shell: Shell,
    /// Program to run directly, without a shell (argv style). Use either `command` or `program`.
    pub program: Option<String>,
    /// Arguments for `program` only; `exec` refuses them with `command`. On Windows, `program` and `args` must be
    /// ASCII; use `command` for other text.
    #[serde(default)]
    pub args: Vec<String>,
    /// Data written to the process's stdin.
    pub stdin: Option<String>,
    /// Extra environment variables as "NAME=value". On Windows, each must be ASCII.
    #[serde(default)]
    pub env: Vec<String>,
    /// Kill the command after this many seconds (default from config).
    pub timeout_secs: Option<u64>,
    /// Max bytes returned for stdout and for stderr each (default from config).
    pub max_output_bytes: Option<usize>,
}

/// The program and arguments `exec` runs. `os` asks the guest for its OS. It is called at most once: for `command`,
/// and for `program` only when the call holds text that is not ASCII, so a refused call reaches no guest and an
/// ASCII `program` call sends no extra query.
///
/// The Windows guest agent fails a `guest-exec` whose path, arguments or environment are not ASCII, with only "invalid
/// utf-8 string" from libvirt, so such a call is refused on Windows before it is sent. `command` reaches the guest
/// inside an encoded command line, and so carries any text.
fn exec_spec(p: &ExecParams, os: impl FnOnce() -> Result<agent::GuestOs>) -> Result<ExecSpec> {
    let ascii = |s: &String| s.is_ascii();
    match (&p.command, &p.program) {
        (Some(_), None) if !p.args.is_empty() => {
            bail!(
                "`args` goes with `program`; with `command`, put the arguments in the command line"
            )
        }
        (Some(cmd), None) => {
            let os = os()?;
            refuse_windows_env(os, p)?;
            shell_spec(os, p.shell, cmd)
        }
        (None, Some(prog)) => {
            let argv_ascii = prog.is_ascii() && p.args.iter().all(ascii);
            if !argv_ascii || !p.env.iter().all(ascii) {
                let os = os()?;
                if os == agent::GuestOs::Windows && !argv_ascii {
                    bail!(
                        "the Windows guest agent cannot pass a program path or argument that is not ASCII; \
                         use `command`, which can"
                    );
                }
                refuse_windows_env(os, p)?;
            }
            Ok(ExecSpec::new(prog, p.args.clone()))
        }
        _ => bail!("provide exactly one of `command` or `program`"),
    }
}

/// Refuses an `env` entry that is not ASCII on Windows, where the guest agent fails it in either mode.
fn refuse_windows_env(os: agent::GuestOs, p: &ExecParams) -> Result<()> {
    if os == agent::GuestOs::Windows && !p.env.iter().all(|e| e.is_ascii()) {
        bail!(
            "the Windows guest agent cannot pass an `env` entry that is not ASCII; \
             set the variable inside `command` instead"
        );
    }
    Ok(())
}

#[derive(Deserialize, JsonSchema, Clone, Copy, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum ReadEncoding {
    /// UTF-8 text if the content is valid UTF-8, otherwise base64.
    #[default]
    Auto,
    /// UTF-8 text; invalid sequences are replaced.
    Text,
    Base64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadFileParams {
    pub vm: String,
    /// Absolute path inside the guest (e.g. /etc/os-release or C:\Windows\win.ini).
    pub path: String,
    /// Byte offset to start reading from.
    #[serde(default)]
    pub offset: u64,
    /// Max bytes to return (default from config).
    pub max_bytes: Option<usize>,
    #[serde(default)]
    pub encoding: ReadEncoding,
}

#[derive(Deserialize, JsonSchema, Clone, Copy, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum WriteEncoding {
    #[default]
    Text,
    Base64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteFileParams {
    pub vm: String,
    /// Absolute path inside the guest. Parent directory must exist.
    pub path: String,
    pub content: String,
    #[serde(default)]
    pub encoding: WriteEncoding,
    /// Append instead of overwriting.
    #[serde(default)]
    pub append: bool,
    /// Permission bits as octal, from "0" to "777" (e.g. "600"). A new file gets 644 when omitted; an existing
    /// file keeps its mode unless this is given. Linux guests only.
    pub mode: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PathParams {
    pub vm: String,
    /// Absolute path inside the guest.
    pub path: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CopyToVmParams {
    pub vm: String,
    /// Absolute path of the file on the host. Must be inside one of the directories listed in the server instructions.
    pub host_path: String,
    /// Absolute destination path inside the guest. Parent directory must exist; an existing file is overwritten.
    pub guest_path: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CopyFromVmParams {
    pub vm: String,
    /// Absolute path of the file inside the guest.
    pub guest_path: String,
    /// Absolute destination path on the host, inside one of the pull directories named in the server instructions.
    pub host_path: String,
    /// Replace an existing file at host_path (default false). A directory or symlink is never replaced.
    #[serde(default)]
    pub overwrite: bool,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CopyDirFromVmParams {
    pub vm: String,
    /// Absolute path of a directory inside the guest.
    pub guest_path: String,
    /// Absolute path of the directory to create on the host, inside one of the pull directories named in the server
    /// instructions; missing parent directories are created.
    pub host_path: String,
    /// Replace an existing directory at host_path with the pulled tree as a whole (default false). A file, symlink
    /// or special file there is never replaced.
    #[serde(default)]
    pub overwrite: bool,
    /// Paths to leave out, as gitignore patterns relative to guest_path, such as "build/" or "*.o". The server
    /// applies them on the host, so excluded files still cross the channel and count towards the limits.
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CopyDirToVmParams {
    pub vm: String,
    /// Absolute path of a directory on the host, inside one of the shared directories named in the server
    /// instructions.
    pub host_path: String,
    /// Absolute path of the directory to create in the guest; missing parent directories are created.
    pub guest_path: String,
    /// Replace an existing directory at guest_path with the pushed tree as a whole (default false). Refused for / or a
    /// Windows drive root and the directories directly below it, and for anything but a directory.
    #[serde(default)]
    pub replace: bool,
    /// Leave out what .gitignore and .git/info/exclude rules ignore, in the tree and in its parent directories inside
    /// the share (default true).
    #[serde(default = "yes")]
    pub respect_gitignore: bool,
    /// Send .git directories too (default false).
    #[serde(default)]
    pub include_git: bool,
    /// More paths to leave out, as gitignore patterns relative to host_path, such as "target/" or "*.log".
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StartVmParams {
    pub vm: String,
    /// After starting, wait up to this many seconds for the guest agent to respond (default 0, max 300).
    #[serde(default)]
    pub wait_for_agent_secs: u64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StopVmParams {
    pub vm: String,
    /// Power off immediately, like pulling the plug, instead of asking the guest to shut down.
    #[serde(default)]
    pub force: bool,
    /// How long to wait for a graceful shutdown to finish (default 60, max 300).
    pub wait_secs: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConsoleOpenParams {
    pub vm: String,
    /// Console device alias (e.g. "serial0", "console1"); omit for the first console.
    pub device: Option<String>,
    /// Take over the console even if another client (e.g. virt-manager) has it open. Also replaces this
    /// server's own live session for the VM, discarding its buffered output; without it, a live session is
    /// attached to.
    #[serde(default)]
    pub force: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VmEventsParams {
    pub vm: String,
    /// Return only records after this sequence number: pass `next` from the previous call. Default 0, the whole log.
    pub since: Option<u64>,
    /// Return only these kinds. Without `kinds`, the records returned count as seen, so no later reply announces
    /// them again.
    pub kinds: Option<Vec<Kind>>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConsoleReadParams {
    pub vm: String,
    /// "current" (default) reads the open session, or the one that ended last in this run of the VM; "previous"
    /// reads the run before it, which a restart or console_close moved aside, as closed with the reason it ended.
    /// A previous run has its own generation and offsets.
    #[serde(default)]
    pub run: Run,
    /// Absolute offset to read from (use `next` from the previous read). Omit to get the most recent output.
    pub since: Option<u64>,
    /// The `generation` returned with `since`. Needed whenever `since` is above 0, so an offset from an earlier
    /// console session is refused rather than misread.
    pub generation: Option<u64>,
    /// Max bytes to return (default 65536).
    pub max_bytes: Option<usize>,
    /// Wait up to this many milliseconds (max 30000) for output that no earlier read returned, then until the
    /// output pauses for half a second. 0 returns at once. Waiting works with any `since`, including 0.
    #[serde(default)]
    pub wait_ms: u64,
    /// Remove ANSI escape sequences (colors, cursor movement). Default true.
    pub strip_ansi: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobStartParams {
    pub vm: String,
    /// Command to run in the background: a `/bin/sh` command as root on Linux, a PowerShell script as SYSTEM on
    /// Windows. It is stored in the guest as data and run as is. On Windows the exit code is the one passed to `exit`,
    /// 1 after an uncaught error, and otherwise 0, even after a failing native program: end with
    /// `exit $LASTEXITCODE` to pass a program's code on, and `exit [int](-not (...))` for a test, since `$false` is
    /// not a failure.
    pub command: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobReadParams {
    pub vm: String,
    /// The job ID that job_start returned.
    pub job: String,
    /// Byte offset in the job's output to read from (use `next` from the previous read). Default 0.
    #[serde(default)]
    pub since: u64,
    /// Max bytes to return (default: limits.max_output_bytes).
    pub max_bytes: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobStopParams {
    pub vm: String,
    /// The job ID that job_start returned.
    pub job: String,
    /// Send SIGKILL instead of SIGTERM. A killed job records no exit code and reads "ended without status". Windows
    /// has no SIGTERM, so a Windows job's process tree always ends at once, whatever this says.
    #[serde(default)]
    pub force: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitForParams {
    /// Name of the VM. Required, except when `transfer_done` is the only condition: then it may name the VM, its UUID or
    /// the template the copy belongs to, and without it the transfer ID alone finds the copy.
    pub vm: Option<String>,
    /// Seconds to wait, at most limits.max_wait_secs (default 50), which is also the default. 0 checks console conditions once and is refused with agent, command, job and screen conditions.
    pub timeout_secs: Option<u64>,
    /// What to wait for, at most 16; the call returns on the first that holds.
    pub conditions: Vec<wait::Condition>,
    /// On a match, attach a PNG screenshot, downscaled to 1280 pixels wide, of the matched screen condition's display
    /// head, or of head 0 for other kinds; the result gives its size. Refused in read-only mode.
    pub screenshot: Option<bool>,
}

/// The VM a `wait_for` call names. Only a lone `transfer_done` may leave it out, and the handler answers that case
/// before it asks for the VM.
fn required_vm(vm: Option<&str>) -> Result<&str> {
    vm.context("vm is required, unless transfer_done is the only condition")
}

/// What a `template_create` call asks for.
enum TemplateRequest {
    Import(manage::NewTemplate),
    Capture(manage::NewCapture),
}

/// Reads a `template_create` call: `image` imports a file, `vm` captures a VM, and each takes only the parameters that
/// belong to it.
fn template_request(p: TemplateCreateParams) -> Result<TemplateRequest> {
    match (p.vm, p.image) {
        (Some(_), Some(_)) => {
            bail!("give either `vm` (capture a VM) or `image` (import a file), not both")
        }
        (None, None) => bail!(
            "template_create needs `image` to import a file from the share, or `vm` to capture a VM"
        ),
        (Some(vm), None) => {
            let given: Vec<&str> = [
                ("format", p.format.is_some()),
                ("os", p.os.is_some()),
                ("firmware", p.firmware.is_some()),
                ("secure_boot", p.secure_boot.is_some()),
                ("tpm", p.tpm.is_some()),
                ("memory_mib", p.memory_mib.is_some()),
                ("vcpus", p.vcpus.is_some()),
                ("hibernate", p.hibernate.is_some()),
            ]
            .into_iter()
            .filter_map(|(name, given)| given.then_some(name))
            .collect();
            if !given.is_empty() {
                bail!(
                    "a capture takes its operating system, firmware, Secure Boot mode, TPM, memory, vCPUs and \
                     hibernation from the VM; leave out {}",
                    given.join(", ")
                );
            }
            Ok(TemplateRequest::Capture(manage::NewCapture {
                vm,
                name: p.name,
                seed: p.seed,
            }))
        }
        (None, Some(image)) => {
            let os = p.os.context(
                "`os` is required with `image`: say whether the image holds linux or windows",
            )?;
            Ok(TemplateRequest::Import(manage::NewTemplate {
                name: p.name,
                image,
                forced_raw: p.format == Some(ForcedFormat::Raw),
                os: match os {
                    OsKind::Linux => crate::config::GuestOs::Linux,
                    OsKind::Windows => crate::config::GuestOs::Windows,
                },
                firmware: match p.firmware.unwrap_or_default() {
                    Firmware::Uefi => crate::config::Firmware::Uefi,
                    Firmware::Bios => crate::config::Firmware::Bios,
                },
                secure_boot: p.secure_boot.unwrap_or_default(),
                tpm: p.tpm.unwrap_or_default(),
                memory_mib: p.memory_mib,
                vcpus: p.vcpus,
                seed: p.seed,
                hibernate: p.hibernate.unwrap_or_default(),
            }))
        }
    }
}

/// Adds `note`, what cleaning up after a transfer that did not start left behind, to a failure of that transfer. The
/// note is given on every failure path: a refusal at the start, and a thread that could not be made, which the transfer
/// reports itself.
fn with_undo_note<T>(outcome: Result<T>, note: Option<String>) -> Result<T> {
    match (outcome, note) {
        (Err(failure), Some(note)) => Err(failure.context(note)),
        (outcome, _) => outcome,
    }
}

/// Whether a `wait_for` call attaches a screenshot to a match. Read-only mode refuses the attachment, which
/// `validate_conditions` cannot see.
fn attachment_wanted(config: &Config, screenshot: Option<bool>) -> Result<bool> {
    let wanted = screenshot.unwrap_or(false);
    if wanted && config.read_only {
        bail!("screenshot attachments are disabled in read-only mode");
    }
    Ok(wanted)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConsoleWriteParams {
    pub vm: String,
    /// Text to send. Control characters are sent as-is (e.g. "\u0003" for Ctrl+C, "\u0004" for Ctrl+D).
    pub text: String,
    /// Append a carriage return (Enter). Default true.
    pub press_enter: Option<bool>,
    /// Pause this many milliseconds (at most 1000) between bytes, for receivers that drop input sent back to
    /// back, such as firmware and bootloaders. All pauses together may take at most `limits.max_wait_secs`.
    pub inter_char_delay_ms: Option<u64>,
    /// Send in chunks of this many bytes, pausing `chunk_delay_ms` between them. Use instead of
    /// `inter_char_delay_ms`.
    pub chunk_size: Option<usize>,
    /// Pause between chunks, in milliseconds (at most 1000).
    pub chunk_delay_ms: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScreenshotParams {
    pub vm: String,
    /// Display head index (default 0).
    #[serde(default)]
    pub screen: u32,
    /// Downscale so the image is at most this many pixels wide (default 1280; 0 = original size).
    pub max_width: Option<u32>,
    /// Return only this part of the screen, cropped at full resolution before any downscaling. Its coordinates are
    /// pixels of a full-screen image from this tool without a region, with that image's size.
    pub region: Option<display::Region>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendKeysParams {
    pub vm: String,
    /// Key combos pressed one after another, e.g. ["ctrl+alt+delete"], ["enter"], ["win+r"], ["alt+f4"].
    /// Key names: a-z, 0-9, f1-f12, enter, esc, tab, space, backspace, delete, insert, home, end,
    /// pageup, pagedown, up, down, left, right, ctrl, alt, shift, win/meta/super, altgr, menu,
    /// capslock, printscreen, or a single punctuation character.
    pub keys: Vec<String>,
    /// How long each combo is held, in milliseconds (default 50).
    pub hold_ms: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TypeTextParams {
    pub vm: String,
    /// Text to type (printable ASCII; "\n" presses Enter, "\t" presses Tab). Uses a US keyboard layout.
    pub text: String,
    /// Delay between keystrokes in milliseconds (default 20).
    pub delay_ms: Option<u64>,
}

#[derive(Deserialize, JsonSchema, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum OsKind {
    Linux,
    /// Adds Hyper-V enlightenments and a local-time clock.
    Windows,
}

#[derive(Debug, Deserialize, JsonSchema, Clone, Copy, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Firmware {
    #[default]
    Uefi,
    Bios,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateVmParams {
    /// Name of the new VM: 1-64 characters of A-Z, a-z, 0-9, '.', '_', '-'.
    pub name: String,
    pub os: OsKind,
    pub vcpus: u32,
    pub memory_mib: u64,
    /// Size of the system disk, a new empty qcow2 volume in the disk pool. Needed unless `disk_image` is given, and
    /// refused beside it.
    pub disk_gib: Option<u64>,
    /// A disk image on the host, an absolute path inside the server's `host_share_dirs`, whose copy becomes the VM's
    /// system disk and goes with the VM. The file is raw or qcow2, read from its content: an image that names a backing
    /// file or an external data file, is encrypted or compressed, or is another format is refused. The copy is sparse,
    /// runs inside the call and is limited to `limits.max_disk_image_gib` GiB of data, and a larger image is refused:
    /// where `template_create` is shown, import it with that tool and make the VM with `create_vm_from_template`.
    /// A qcow2 file longer than its virtual size plus room for its tables is refused too. Its virtual size, in place
    /// of `disk_gib`, must fit `manage.max_disk_gib`. Boot it with the `firmware` the image was built for.
    pub disk_image: Option<String>,
    /// With `disk_image`: `"raw"` treats the file as a raw image and refuses one that starts with the qcow2 magic.
    /// Leave it out to let the server read the format from the file.
    pub format: Option<ForcedFormat>,
    /// The bus of the system disk, imported or new: `"virtio"` (default), `"sata"`, which a Windows installer reads
    /// without a driver, or `"usb"`, a removable USB disk. A SATA disk uses one of the 6 SATA ports.
    #[serde(default)]
    pub disk_bus: DiskBus,
    /// Default uefi.
    #[serde(default)]
    pub firmware: Firmware,
    /// Add an emulated TPM 2.0 (needed by Windows 11). Its state is kept as `<name>.tpm` in the disk pool, and the VM's
    /// deletion removes it.
    #[serde(default)]
    pub tpm: bool,
    /// UEFI only. Default `true`, or `"on"`: the host's firmware with Secure Boot and Microsoft's keys enrolled, which
    /// refuses an unsigned boot loader. `false` or `"off"` turns Secure Boot off, for installers that are not signed.
    /// `"setup"` has Secure Boot firmware with no keys enrolled, for a guest that enrols its own.
    #[serde(default)]
    pub secure_boot: SecureBoot,
    /// Install ISO (absolute host path from list_isos), attached as a bootable CD-ROM.
    pub iso: Option<String>,
    /// Second ISO attached as another CD-ROM, e.g. virtio-win.iso so a Windows installer can load
    /// the virtio disk and network drivers.
    pub driver_iso: Option<String>,
    /// Up to 4 more ISOs (absolute host paths from list_isos), each attached as a read-only CD-ROM after the
    /// install and driver drives, for example an answer-file ISO. They are never booted from. q35 has 6 SATA
    /// ports, and every CD-ROM uses one.
    #[serde(default)]
    pub extra_isos: Vec<String>,
    /// Let the guest hibernate (default `false`). The VM then has suspend to disk on and suspend to memory off. A guest
    /// that hibernates ends up shut off, and `start_vm` resumes it. The guest needs swap and resume settings of its
    /// own, and a Linux guest with Secure Boot `"on"` refuses to hibernate under kernel lockdown.
    #[serde(default)]
    pub hibernate: bool,
    /// The graphical display: `"spice"` (default), `"vnc"` or `"both"`. VNC listens on 127.0.0.1 only, on a port
    /// libvirt picks at each start, with no password; `describe_vm` and `start_vm` report the port. A VM has no RDP
    /// display: enable RDP inside the guest instead.
    #[serde(default)]
    pub display: DisplayKind,
    /// libvirt network to connect to (default: the first allowed network; none if no network is allowed).
    pub network: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TemplateCreateParams {
    /// Name of the new template: lowercase letters, digits and hyphens, starting with a letter, not ending with a
    /// hyphen, at most 63 characters. It must not name a template from the config or one that exists already.
    pub name: String,
    /// The VM to capture, to make a template from its boot disk and its UEFI variables: a VM that `create_vm` or
    /// `create_vm_from_template` made, shut off, with no writable disk but the boot disk. The call replies with a
    /// `transfer` ID when the copy outlasts `limits.max_wait_secs`. Give either `vm` or `image`. A capture takes the
    /// operating system, firmware, Secure Boot mode, TPM, memory, vCPUs and hibernation from the VM, so none of
    /// `os`, `firmware`, `secure_boot`, `tpm`, `memory_mib`, `vcpus`, `hibernate` and `format` may go with it. The VM
    /// cannot be started, changed or deleted until the capture ends. A hibernated guest carries its hibernation image
    /// into the template, so shut it down first.
    pub vm: Option<String>,
    /// The image to import, an absolute path inside the server's `host_share_dirs`. The file is raw or qcow2, read from
    /// its content: an image that names a backing file or an external data file, is encrypted or compressed, or is
    /// another format is refused. The copy is sparse and runs in the background. The image's virtual size must fit
    /// `manage.max_disk_gib`, and its data `manage.max_template_gib` together with the templates that exist. Give
    /// either `image` or `vm`.
    pub image: Option<String>,
    /// `"raw"` treats the file as a raw image and refuses one that starts with the qcow2 magic. Leave it out to let
    /// the server read the format from the file. Only with `image`.
    pub format: Option<ForcedFormat>,
    /// The guest's operating system, which sets the template's seed default and its VMs' hardware. Required with
    /// `image`; a capture reads it from the VM.
    pub os: Option<OsKind>,
    /// The firmware a VM from the template gets unless the call to create it says otherwise. Default uefi. The image
    /// must boot under it. Only with `image`.
    pub firmware: Option<Firmware>,
    /// UEFI only. Default `true`, or `"on"`: Secure Boot with Microsoft's keys. `false` or `"off"` turns it off.
    /// `"setup"` has Secure Boot firmware with no keys enrolled. Only with `image`.
    pub secure_boot: Option<SecureBoot>,
    /// Give VMs from the template an emulated TPM 2.0 (default `false`). The template holds no TPM state. Only with
    /// `image`.
    pub tpm: Option<bool>,
    /// Memory of a VM from the template, at least 256 and within `manage.max_memory_mib`. Without it, a VM gets the
    /// default. Only with `image`.
    pub memory_mib: Option<u64>,
    /// vCPUs of a VM from the template, within `manage.max_vcpus`. Without it, a VM gets the default. Only with
    /// `image`.
    pub vcpus: Option<u32>,
    /// `"nocloud"` gives each VM a seed disk with its hostname, which needs cloud-init in the image. `"none"` gives
    /// no seed disk, so a VM keeps the image's hostname and identity. Default: `"nocloud"` for Linux and `"none"` for
    /// Windows.
    pub seed: Option<crate::config::Seed>,
    /// Let VMs from the template hibernate (default `false`). Only with `image`.
    pub hibernate: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TemplateDeleteParams {
    /// Name of an agent-made template, as `list_templates` shows it, finished or incomplete. A template from the
    /// server's config is refused.
    pub name: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateFromTemplateParams {
    /// Name of the new VM, also its hostname: lowercase letters, digits and hyphens, starting with a letter, not
    /// ending with a hyphen, at most 63 characters.
    pub name: String,
    /// Template name, from list_templates.
    pub template: String,
    /// The `id` that list_templates shows for the template. The call is refused when the template under that name has
    /// another ID now, because someone deleted it and made another. Omit to take whatever template has the name.
    pub capture_id: Option<String>,
    /// The template's value, else 2 (or the limit if lower). Above the limit is refused, and so is a template
    /// that records more than the limit; list_templates shows what a template records.
    pub vcpus: Option<u32>,
    /// The template's value, else 1024 (or the limit if lower). Above the limit is refused.
    pub memory_mib: Option<u64>,
    /// Size of the system disk; never smaller than the template's. Default: the template's size.
    pub disk_gib: Option<u64>,
    /// Add (`true`) or drop (`false`) the emulated TPM 2.0. Default: the template's value, shown by list_templates.
    pub tpm: Option<bool>,
    /// Let the guest hibernate (`true`) or not (`false`). Default: the template's value. The guest needs swap and
    /// resume settings of its own, and a Linux guest with Secure Boot `"on"` refuses to hibernate.
    pub hibernate: Option<bool>,
    /// `"uefi"` or `"bios"`. Default: the template's firmware. The disk must boot under the firmware you pick.
    pub firmware: Option<Firmware>,
    /// UEFI only: `"on"` (or `true`), `"off"` (or `false`) or `"setup"`, as for create_vm. Default: the template's
    /// mode.
    pub secure_boot: Option<SecureBoot>,
    /// libvirt network to connect to (default: the first allowed network).
    pub network: Option<String>,
    /// Delete the VM this many minutes after creation. Omit for no expiry. The limit is in the server instructions.
    pub lifetime_minutes: Option<u32>,
    /// Start the VM after creating it (default true).
    pub start: Option<bool>,
    /// After starting, wait up to this many seconds for the guest agent to respond (default 60, max 300).
    pub wait_for_agent_secs: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResetVmParams {
    pub vm: String,
    /// Keep the VM's TPM state (default false: the TPM starts empty, so a disk that unlocks through the TPM no
    /// longer unlocks). Only a VM whose TPM state is a `<vm>.tpm` volume in the disk pool is affected; a reset
    /// cannot clear TPM state that libvirt keeps in its own location.
    pub keep_tpm: Option<bool>,
    /// After starting, wait up to this many seconds for the guest agent to respond (default 60, max 300).
    pub wait_for_agent_secs: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigureVmParams {
    pub vm: String,
    /// New number of vCPUs (takes effect at next boot).
    pub vcpus: Option<u32>,
    /// New memory size in MiB (takes effect at next boot).
    pub memory_mib: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachDiskParams {
    pub vm: String,
    /// Size of the new disk.
    pub size_gib: u64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DetachDiskParams {
    pub vm: String,
    /// Disk target as shown by describe_vm, e.g. "vdb".
    pub target: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetCdromParams {
    pub vm: String,
    /// Absolute host path of an ISO (from list_isos). Omit to eject.
    pub iso: Option<String>,
    /// CD-ROM target as shown by describe_vm, e.g. "sda". Omit for the first CD-ROM drive. On a shut-off VM, a
    /// free target of the form sd<letter>, such as "sdc", adds a new drive there; q35 has 6 SATA ports.
    pub target: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetDisplayParams {
    pub vm: String,
    /// `"spice"`, `"vnc"` (127.0.0.1 only, no password) or `"both"`. Replaces the VM's display from the next start.
    pub display: DisplayKind,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachNicParams {
    pub vm: String,
    /// libvirt network name (one of the allowed networks).
    pub network: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DetachNicParams {
    pub vm: String,
    /// MAC address of the interface, as shown by describe_vm.
    pub mac: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SnapshotParams {
    pub vm: String,
    /// Snapshot name.
    pub snapshot: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SnapshotRevertParams {
    pub vm: String,
    /// Snapshot name.
    pub snapshot: String,
    /// Roll back an unfinished revert to this snapshot instead of reverting: copies the journal's variables and TPM
    /// state back and deletes the journal. Works once the snapshot is deleted. Default false.
    pub abandon: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SnapshotCreateParams {
    pub vm: String,
    /// Snapshot name: 1-64 characters of A-Z, a-z, 0-9, '.', '_', '-'.
    pub snapshot: String,
    pub description: Option<String>,
}

/// The tools `config` hides: mutating tools in read-only mode, and tools whose feature is off.
pub fn hidden_tools(config: &Config) -> Vec<&'static str> {
    let mut hidden = Vec::new();
    if config.read_only {
        hidden.extend_from_slice(MUTATING_TOOLS);
    }
    // VMs created by this server can be powered on and off even when power_vms is empty.
    if config.power_vms.is_empty() && !config.manage.enabled() {
        hidden.extend_from_slice(&["start_vm", "stop_vm"]);
    }
    if config.host_share_dirs.is_empty() {
        hidden.extend_from_slice(&["copy_to_vm", "copy_dir_to_vm"]);
    }
    if config.host_pull_dirs.is_empty() {
        hidden.extend_from_slice(&["copy_from_vm", "copy_dir_from_vm"]);
    }
    let m = &config.manage;
    let off = |on: bool, tools: &'static [&'static str]| {
        if on && !config.read_only {
            &[][..]
        } else {
            tools
        }
    };
    for tools in [
        off(m.create, CREATE_TOOLS),
        off(m.create && templates::has_source(m), TEMPLATE_TOOLS),
        off(m.create && m.agent_templates, AGENT_TEMPLATE_CREATE_TOOLS),
        off(
            m.create && m.delete && templates::has_source(m),
            RESET_TOOLS,
        ),
        off(
            templates::delete_offered(config),
            AGENT_TEMPLATE_DELETE_TOOLS,
        ),
        off(m.delete, DELETE_TOOLS),
        off(m.reconfigure, RECONFIGURE_TOOLS),
        off(m.snapshots, SNAPSHOT_TOOLS),
        off(m.enabled(), &["describe_vm"]),
        off(
            (m.create || m.reconfigure) && !m.iso_dirs.is_empty(),
            &["list_isos"],
        ),
    ] {
        hidden.extend_from_slice(tools);
    }
    hidden.sort_unstable();
    hidden.dedup();
    hidden
}

// ---- tools --------------------------------------------------------------------

#[tool_router]
impl VirtServer {
    pub fn new(state: Arc<State>) -> Self {
        let mut tool_router = Self::tool_router();
        for name in hidden_tools(&state.hv.config()) {
            tool_router.remove_route(name);
        }
        Self { state, tool_router }
    }

    /// Runs blocking libvirt work off the async runtime.
    async fn blocking<F>(&self, f: F) -> Result<CallToolResult, ErrorData>
    where
        F: FnOnce(&Arc<State>) -> Result<Vec<ContentBlock>> + Send + 'static,
    {
        let state = self.state.clone();
        match tokio::task::spawn_blocking(move || f(&state)).await {
            Ok(Ok(content)) => Ok(CallToolResult::success(content)),
            Ok(Err(e)) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "{e:#}"
            ))])),
            Err(e) => Err(ErrorData::internal_error(e.to_string(), None)),
        }
    }

    #[tool(
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        ),
        description = "List VMs this server may access: power state, whether start_vm/stop_vm may be used on them, \
        whether the VM management tools may act on them (managed), and for running VMs whether the QEMU guest agent responds and the guest OS family."
    )]
    async fn list_vms(&self) -> Result<CallToolResult, ErrorData> {
        self.blocking(|s| {
            let config = s.hv.config();
            let timeout = config.limits.agent_timeout_secs.min(3);
            let vms: Vec<Value> =
                s.hv.allowed()?
                    .iter()
                    .map(|d| {
                        let name = d.get_name().unwrap_or_default();
                        let agent = Agent::new(d, timeout);
                        let ok = d.is_active().unwrap_or(false) && agent.ping();
                        json!({
                            "name": name,
                            "state": hypervisor::state_name(d),
                            "power_control": s.hv.can_power(d) && !config.read_only,
                            "managed": s.hv.can_manage(d) && !config.read_only,
                            "guest_agent": ok,
                            "os": if ok { agent.os().ok() } else { None },
                            "console_open": d
                                .get_uuid_string()
                                .is_ok_and(|uuid| s.consoles.is_open(&uuid)),
                        })
                    })
                    .collect();
            let mut out = vec![json_block(&vms)?];
            if vms.is_empty() {
                out.push(ContentBlock::text(
                    "No accessible VMs. Check that the VM exists and is listed in allowed_vms.",
                ));
            }
            Ok(out)
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        ),
        description = "List a running VM's network addresses, per interface by MAC address, without waiting. For \
        each interface the answer comes from libvirt's DHCP lease where one exists, else from the guest agent, else \
        from the host's ARP table, and `source` says which. A lease is handed out by libvirt itself; `agent` and \
        `arp` answers are what the guest claims, so a compromised guest can name an address that is not its own. \
        Loopback and IPv6 link-local addresses are left out. An empty list means no source knows an address yet; \
        `unavailable` names the sources that failed. Read-only mode skips the guest agent."
    )]
    async fn vm_addresses(
        &self,
        Parameters(p): Parameters<VmParam>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let dom = s.hv.domain(&p.vm)?;
            let config = s.hv.config();
            let answers = addresses::query(
                &dom,
                config.limits.agent_timeout_secs,
                addresses::sources(&config),
            );
            Ok(vec![ContentBlock::text(
                addresses::reply(&answers).to_string(),
            )])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        ),
        description = "Query the guest agent for OS details, hostname, network interfaces, filesystems, logged-in users and timezone."
    )]
    async fn guest_info(
        &self,
        Parameters(p): Parameters<VmParam>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let dom = s.hv.domain(&p.vm)?;
            let agent = s.agent(&dom);
            let mut info = serde_json::Map::new();
            for (key, cmd) in [
                ("os", "guest-get-osinfo"),
                ("hostname", "guest-get-host-name"),
                ("timezone", "guest-get-timezone"),
                ("users", "guest-get-users"),
                ("network", "guest-network-get-interfaces"),
                ("filesystems", "guest-get-fsinfo"),
            ] {
                let v = agent
                    .call(cmd, None)
                    .unwrap_or_else(|e| json!({ "error": format!("{e:#}") }));
                info.insert(key.into(), v);
            }
            Ok(vec![json_block(&info)?])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        ),
        description = "Run a command inside the guest via the QEMU guest agent and return exit code, stdout and stderr. \
        Non-interactive: the command must not wait for user input. Provide either `command` (run by a shell; default \
        /bin/sh on Linux, PowerShell on Windows) or `program` + `args` (run directly)."
    )]
    async fn exec(
        &self,
        Parameters(p): Parameters<ExecParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let dom = s.hv.domain(&p.vm)?;
            let config = s.hv.config();
            let agent = Agent::new(&dom, config.limits.agent_timeout_secs);
            let limits = &config.limits;
            let mut spec = exec_spec(&p, || agent.os())?;
            spec.env = p.env;
            spec.stdin = p.stdin.map(String::into_bytes);
            let timeout = Duration::from_secs(p.timeout_secs.unwrap_or(limits.exec_timeout_secs));
            let out = agent.exec(
                &spec,
                timeout,
                p.max_output_bytes.unwrap_or(limits.max_output_bytes),
            )?;

            let mut text = serde_json::to_string(&out)?;
            if out.timed_out {
                text.push_str(&format!(
                    "\ncommand did not finish within {}s",
                    timeout.as_secs()
                ));
            }
            text.push_str("\n--- stdout ---\n");
            text.push_str(&String::from_utf8_lossy(&out.stdout));
            text.push_str("\n--- stderr ---\n");
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            Ok(vec![ContentBlock::text(text)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        ),
        description = "Read a file from the guest via the QEMU guest agent. Returns text, or base64 for binary content."
    )]
    async fn read_file(
        &self,
        Parameters(p): Parameters<ReadFileParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let dom = s.hv.domain(&p.vm)?;
            let config = s.hv.config();
            let max = p.max_bytes.unwrap_or(config.limits.max_file_read_bytes);
            let agent = Agent::new(&dom, config.limits.agent_timeout_secs);
            let (data, eof) = agent.read_file(&p.path, p.offset, max)?;
            let (encoding, content) = match (p.encoding, String::from_utf8(data)) {
                (ReadEncoding::Base64, Ok(t)) => ("base64", B64.encode(t)),
                (ReadEncoding::Base64, Err(e)) => ("base64", B64.encode(e.into_bytes())),
                (_, Ok(t)) => ("text", t),
                (ReadEncoding::Text, Err(e)) => {
                    ("text", String::from_utf8_lossy(e.as_bytes()).into_owned())
                }
                (ReadEncoding::Auto, Err(e)) => ("base64", B64.encode(e.into_bytes())),
            };
            let meta = json!({
                "path": p.path,
                "offset": p.offset,
                "encoding": encoding,
                "truncated": !eof,
            });
            Ok(vec![
                ContentBlock::text(meta.to_string()),
                ContentBlock::text(content),
            ])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        ),
        description = "Write (or append to) a file in the guest via the QEMU guest agent. On Linux guests a new \
        file gets mode 644 unless `mode` says otherwise; an existing file keeps its mode."
    )]
    async fn write_file(
        &self,
        Parameters(p): Parameters<WriteFileParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let dom = s.hv.domain(&p.vm)?;
            let data = match p.encoding {
                WriteEncoding::Text => p.content.into_bytes(),
                WriteEncoding::Base64 => B64.decode(p.content.trim())?,
            };
            let mode = p.mode.as_deref().map(agent::parse_mode).transpose()?;
            let n = s.agent(&dom).write_file(&p.path, &data, p.append, mode)?;
            Ok(vec![ContentBlock::text(format!(
                "wrote {n} bytes to {}",
                p.path
            ))])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        ),
        description = "Copy a file from the host into the guest via the QEMU guest agent. The file is streamed \
        directly by the server, so it can be large and never passes through the conversation. Only files inside the \
        shared host directories (named in the server instructions) can be copied. A copy still running after \
        limits.max_wait_secs continues in the background and replies with a `transfer` ID; wait_for's \
        `transfer_done` condition reports how it ended."
    )]
    async fn copy_to_vm(
        &self,
        Parameters(p): Parameters<CopyToVmParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let dom = s.hv.domain(&p.vm)?;
            let config = s.hv.config();
            let src = config.share_file(&p.host_path)?;
            let file = std::fs::File::open(&src)
                .with_context(|| format!("cannot open {}", src.display()))?;
            let timeout = config.limits.agent_timeout_secs;
            let guest = dom.clone();
            s.copy(&p.vm, &dom, move |bytes| {
                let reader = transfer::CountingReader {
                    inner: std::io::BufReader::new(file),
                    count: bytes,
                };
                let n =
                    Agent::new(&guest, timeout).write_from(&p.guest_path, reader, false, None)?;
                Ok(format!(
                    "copied {n} bytes from {} to {}",
                    src.display(),
                    p.guest_path
                ))
            })
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        ),
        description = "Copy a file from the guest to the host via the QEMU guest agent, without passing it through \
        the conversation. host_path must lie inside one of the pull directories named in the server instructions; \
        missing parent directories there are created. The file arrives with mode 644, never executable, and appears \
        only once it is complete. An existing file at host_path is replaced only with overwrite: true; a directory, \
        symlink or special file there is never replaced. Files over limits.max_pull_bytes are refused. A copy still \
        running after limits.max_wait_secs continues in the background and replies with a `transfer` ID; wait_for's \
        `transfer_done` condition reports how it ended."
    )]
    async fn copy_from_vm(
        &self,
        Parameters(p): Parameters<CopyFromVmParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let config = s.hv.config();
            // The VM first, so a call naming a hidden or missing VM creates no directories on the host.
            let dom = s.hv.domain(&p.vm)?;
            let dest = pull::Destination::open(&config.host_pull_dirs, &p.host_path)?;
            dest.check_file(p.overwrite)?;
            let claim = s.pulls.claim(dest.path())?;
            let (timeout, max) = (
                config.limits.agent_timeout_secs,
                config.limits.max_pull_bytes,
            );
            let guest = dom.clone();
            s.copy(&p.vm, &dom, move |bytes| {
                let _claim = claim;
                let mut staged = dest.stage_file()?;
                let mut writer = transfer::CountingWriter {
                    inner: staged.file(),
                    count: bytes,
                };
                let n = Agent::new(&guest, timeout).read_to(&p.guest_path, &mut writer, max)?;
                staged.commit(&dest, p.overwrite)?;
                Ok(format!(
                    "copied {n} bytes from {} to {}",
                    p.guest_path,
                    dest.path().display()
                ))
            })
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        ),
        description = "Push a host directory, such as a checkout, into a Linux or Windows guest as a tar archive \
        through the QEMU guest agent; a Linux guest needs tar, and Windows uses its own tar.exe. host_path must be a \
        directory inside the shared host directories named in the server instructions. guest_path names the \
        directory to create (on Windows a drive path such as C:\\work\\app); an existing one is refused unless \
        replace: true, which swaps the whole new tree in, so files deleted on the host do not linger. A failed push \
        leaves the old tree in place. By default .gitignore rules apply and .git is left out; exclude adds gitignore \
        patterns. Symlinks are sent only when they stay inside the tree; other symlinks, FIFOs, sockets and devices \
        are skipped and named. On Windows every symlink is skipped, as is every name Windows cannot hold, such as \
        CON or a name differing from another only in case, and a file open in the old tree makes replace fail. \
        Files arrive owned by the guest agent's user, without setuid or setgid bits. The reply \
        counts files, bytes and the files .gitignore kept out. A push still running after limits.max_wait_secs \
        continues in the background and replies with a `transfer` ID; wait_for's `transfer_done` condition reports \
        how it ended. Temporary entries start with .vmm-: beside the target on Linux, and in %SystemRoot%\\Temp on \
        Windows."
    )]
    async fn copy_dir_to_vm(
        &self,
        Parameters(p): Parameters<CopyDirToVmParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let dom = s.hv.domain(&p.vm)?;
            let config = s.hv.config();
            let timeout = config.limits.agent_timeout_secs;
            let os = Agent::new(&dom, timeout).os()?;
            let tree = push::Tree::resolve(&config.host_share_dirs, &p.host_path)?;
            let options = push::Options {
                respect_gitignore: p.respect_gitignore,
                include_git: p.include_git,
                exclude: p.exclude,
            };
            tree.check(&options)?;
            let target = push::Target::parse(os, &p.guest_path, p.replace)?;
            let guest = dom.clone();
            let replace = p.replace;
            s.copy(&p.vm, &dom, move |bytes| {
                let agent = Agent::new(&guest, timeout);
                let on = push::OnGuest {
                    agent: &agent,
                    steps: push::Steps(os),
                };
                let summary = push::push(&on, &target, replace, bytes, |out| {
                    push::write_archive(&tree, &push::select(&tree, &options)?, os, out)
                })?;
                let mut reply = serde_json::to_value(&summary)?;
                reply["guest_path"] = json!(target.path);
                Ok(reply.to_string())
            })
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        ),
        description = "Pull a directory from a Linux or Windows guest, such as build output or test results, into a \
        pull directory on the host, without passing it through the conversation; a Linux guest needs tar, and \
        Windows uses its own tar.exe. The guest packs guest_path (on Windows a drive path such as C:\\work\\out) in \
        /var/tmp (or /tmp), or in %SystemRoot%\\Temp on Windows, and the server unpacks the archive itself. On \
        Windows tar.exe follows junctions, and any error it reports, such as a file another program holds open, \
        fails the pull. host_path names the \
        directory to create inside one of the pull directories named in the server instructions; an existing one is \
        replaced as a whole only with overwrite: true, and a file there never is. Files arrive with mode 644 and \
        directories with 755; symlinks, hard links, devices and FIFOs are skipped and named. exclude takes gitignore \
        patterns, applied on the host. limits.max_pull_bytes caps the archive and the files written, and \
        limits.max_pull_entries the entries, counting the directories their paths imply; an archive with absolute or \
        '..' paths, paths over 4096 bytes or 256 levels, repeated paths or sparse files fails the pull, which then \
        writes nothing. If tar reports that a file changed while it was read, the pull \
        succeeds with tar's warning. A pull still running after limits.max_wait_secs continues in the background and \
        replies with a `transfer` ID; wait_for's `transfer_done` condition reports how it ended."
    )]
    async fn copy_dir_from_vm(
        &self,
        Parameters(p): Parameters<CopyDirFromVmParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let config = s.hv.config();
            // The VM first, so a call naming a hidden or missing VM creates no directories on the host.
            let dom = s.hv.domain(&p.vm)?;
            let timeout = config.limits.agent_timeout_secs;
            let os = Agent::new(&dom, timeout).os()?;
            let guest_path = GuestPath::parse(os, &p.guest_path)?.normalized();
            let exclude = dirpull::excludes(&p.exclude)?;
            let dest = pull::Destination::open(&config.host_pull_dirs, &p.host_path)?;
            dest.check(pull::Kind::Directory, p.overwrite)?;
            let claim = s.pulls.claim(dest.path())?;
            let limits = dirpull::Limits {
                max_bytes: config.limits.max_pull_bytes,
                max_entries: config.limits.max_pull_entries,
            };
            let guest = dom.clone();
            s.copy(&p.vm, &dom, move |bytes| {
                let _claim = claim;
                let agent = Agent::new(&guest, timeout);
                let on = dirpull::OnGuest {
                    agent: &agent,
                    steps: dirpull::Steps(os),
                };
                let request = dirpull::Request {
                    guest_path: &guest_path,
                    dest: &dest,
                    overwrite: p.overwrite,
                    limits: &limits,
                    exclude: &exclude,
                    temp_dirs: dirpull::TEMP_DIRS,
                    poll: dirpull::POLL,
                    os,
                    remove_for: match os {
                        agent::GuestOs::Linux => Duration::ZERO,
                        agent::GuestOs::Windows => dirpull::REMOVE_FOR,
                    },
                };
                let unpacked = dirpull::pull(&on, &request, bytes)?;
                let mut reply = serde_json::to_value(&unpacked)?;
                reply["host_path"] = json!(dest.path());
                Ok(reply.to_string())
            })
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true
        ),
        description = "Start a VM that is shut off (or resume it if paused, wake it if suspended). \
        A boot captures the serial console from its first byte, so console_read from offset 0 shows the boot; a \
        Windows guest writes nothing there, so watch its boot with the screen tools. A crashed VM is refused until \
        stop_vm with force: true. The reply names the VNC port when the VM has a VNC display. Only VMs with power_control: true in list_vms can be started."
    )]
    async fn start_vm(
        &self,
        Parameters(p): Parameters<StartVmParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let mut msg = format!("VM '{}': {}", p.vm, s.start_vm(&p.vm)?);
            if let Ok(dom) = s.hv.domain(&p.vm) {
                msg.push_str(&manage::vnc_note(&s.hv, &dom));
            }
            let wait = Duration::from_secs(p.wait_for_agent_secs.min(300));
            if !wait.is_zero() {
                let dom = s.hv.domain(&p.vm)?;
                let agent = Agent::new(&dom, 2);
                let ready = agent::wait_for(wait, Duration::from_secs(1), || agent.ping());
                msg.push_str(if ready {
                    "; guest agent is responding"
                } else {
                    "; guest agent not responding yet (the guest may still be booting)"
                });
            }
            Ok(vec![ContentBlock::text(msg)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        ),
        description = "Shut down a VM. By default asks the guest to shut down cleanly (ACPI power button or guest \
        agent) and waits for it; with force: true it is powered off immediately, which can lose unsaved data. \
        If the wait runs out while the guest powers off later, vm_events records that stop with cause `outside`. \
        Only VMs with power_control: true in list_vms can be stopped."
    )]
    async fn stop_vm(
        &self,
        Parameters(p): Parameters<StopVmParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let wait = Duration::from_secs(p.wait_secs.unwrap_or(60).min(300));
            // Only the session open before the stop is marked, not one a concurrent start and open made meanwhile.
            // power_domain refuses a VM the server may not power before any expectation is recorded, so a refused
            // call claims none of the guest's own events.
            let dom = s.hv.power_domain(&p.vm)?;
            // A VM under a live capture is refused before any expectation is recorded; `stop` checks again under the
            // management lock.
            manage::check_capturing(&dom)?;
            let uuid = dom.get_uuid_string()?;
            let vm = VmId {
                uuid: &uuid,
                name: &p.vm,
            };
            let generation = s.consoles.generation(vm);
            // The stop and its shutdown are this call's; a guest that powers off after the wait gave up is outside.
            let expected = s
                .events
                .expect(&uuid, Cause::Tool("stop_vm"), &[Kind::Shutdown, Kind::Stopped]);
            let off = s.hv.stop(&p.vm, p.force, wait);
            s.events.finish(expected, manage::now_epoch());
            let off = off?;
            let msg = if off {
                // Keep any console session, so a later console_read reports the console closed instead of "no
                // console open"; wait for it to record the end first, so even a read with wait_ms 0 sees it.
                s.consoles.note_shut_off(vm, generation, CONSOLE_END_WAIT);
                format!("VM '{}' is shut off", p.vm)
            } else {
                format!(
                    "VM '{}' is still running after {}s; the guest may be ignoring the shutdown request. \
                     Wait longer or call stop_vm again with force: true.",
                    p.vm,
                    wait.as_secs()
                )
            };
            Ok(vec![ContentBlock::text(msg)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        ),
        description = "List a directory in the guest (name, type, size, modification time, mode, owner)."
    )]
    async fn list_dir(
        &self,
        Parameters(p): Parameters<PathParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let dom = s.hv.domain(&p.vm)?;
            Ok(vec![json_block(&fsops::list_dir(
                &s.agent(&dom),
                &p.path,
            )?)?])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        ),
        description = "Get metadata of a single file or directory in the guest."
    )]
    async fn stat_path(
        &self,
        Parameters(p): Parameters<PathParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let dom = s.hv.domain(&p.vm)?;
            Ok(vec![json_block(&fsops::stat(&s.agent(&dom), &p.path)?)?])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        ),
        description = "Attach to the VM's serial/virtio text console (like `virsh console`). A VM this server \
        started already has its console open from its first byte, and console_open attaches to that session; \
        otherwise output is buffered from this point on. Read it with console_read. Needs a <console>/<serial> device \
        in the VM and a getty or other program on it in the guest. A Windows guest writes nothing to its serial \
        console; use the screen tools for it."
    )]
    async fn console_open(
        &self,
        Parameters(p): Parameters<ConsoleOpenParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let dom = s.hv.domain(&p.vm)?;
            let uuid = dom.get_uuid_string()?;
            let opener = LibvirtOpener {
                hv: &s.hv,
                dom: &dom,
            };
            let config = s.hv.config();
            let result = s.consoles.open(
                &opener,
                OpenRequest {
                    vm: VmId {
                        uuid: &uuid,
                        name: &p.vm,
                    },
                    domain_id: dom.get_id(),
                    device: p.device.as_deref(),
                    force: p.force,
                    // A live session of this server is attached to, unless the caller asks for a new one.
                    replace: p.force,
                    buffer_bytes: config.limits.console_buffer_bytes,
                    log: config.console_log().as_ref(),
                },
            )?;
            Ok(vec![ContentBlock::text(result.into_message(&p.vm)?)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        ),
        description = "Read buffered output from an open serial console. Returns `next` and `generation`; pass both \
        as `since` and `generation` on the following call to get only new output. Each new session starts a new \
        generation (console_open on a live session attaches to it instead), and an offset from an earlier one is \
        refused. With `wait_ms`, waits for output no earlier read returned, then until it pauses for half a \
        second; a closed console returns at once. Works on a stopped VM, so the output of a console that ended with \
        the VM stays readable. `run: \"previous\"` reads the run before the current one, which a restart, \
        console_close, reset_vm or snapshot_revert moved aside, as closed with the reason it ended. After a start, \
        reset or template create by this server, `since: 0` reads the boot from its first byte. A Windows guest writes \
        nothing to its serial console, so read its screen with the screen tools instead."
    )]
    async fn console_read(
        &self,
        Parameters(p): Parameters<ConsoleReadParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let wait = Duration::from_millis(p.wait_ms.min(30_000));
            // Looked up like every other tool's VM, so a hidden or deleted VM answers as they do, and a stopped
            // VM still has its output.
            let uuid = s.hv.lookup(&p.vm)?.get_uuid_string()?;
            let r = s.consoles.read(
                VmId {
                    uuid: &uuid,
                    name: &p.vm,
                },
                p.run,
                p.since,
                p.generation,
                p.max_bytes.unwrap_or(64 * 1024),
                wait,
            )?;
            let text = if p.strip_ansi.unwrap_or(true) {
                String::from_utf8_lossy(&ansi::strip_final(&r.data)).into_owned()
            } else {
                String::from_utf8_lossy(&r.data).into_owned()
            };
            let meta = json!({
                "next": r.next,
                "generation": r.generation,
                "dropped_bytes": r.dropped,
                "closed": r.closed,
            });
            Ok(vec![
                ContentBlock::text(meta.to_string()),
                ContentBlock::text(text),
            ])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false
        ),
        description = "List what happened to a VM since this server started: starts, stops, pauses, crashes, \
        reboots, watchdog firings, the guest agent connecting and disconnecting, and gaps when the server lost its \
        libvirt connection. Each record has `seq`, `time` (UTC), `kind`, `detail` and `cause`: the tool that caused \
        it, `expiry` for the server's expiry sweep, or `outside` for the guest or anything else. Returns `next` to \
        pass as `since` on the following call, and how many old records the bound dropped. Works on a VM in any \
        state. After a crash, read the panic text with console_read: in the current run while the crashed VM stays \
        in place, and in the previous run (run: \"previous\") once the VM has started again."
    )]
    async fn vm_events(
        &self,
        Parameters(p): Parameters<VmEventsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            // Looked up like every other tool's VM, so a hidden or deleted VM answers as they do.
            let uuid = s.hv.lookup(&p.vm)?.get_uuid_string()?;
            let read = s
                .events
                .read(&uuid, p.since.unwrap_or(0), p.kinds.as_deref());
            let reply = json!({
                "records": read.records.iter().map(Record::to_json).collect::<Vec<_>>(),
                "next": read.next,
                "dropped": read.dropped,
            });
            Ok(vec![json_block(&reply)?])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false
        ),
        description = "Report a running VM's resource use from two samples about a second apart: CPU use as a \
        percentage of its vCPUs; memory configured, current, resident on the host and, when the balloon reports them, \
        the guest's own available, usable and unused figures and disk caches; per disk its read and write bytes per \
        second, capacity and allocation; per interface its received and sent bytes per second and drops; and per \
        guest filesystem its mount point, type, total and used bytes from the guest agent, which are the guest's own \
        claim. A filesystem's total is its used plus available space, as df's Used plus Avail, so it leaves out \
        blocks reserved for root. Sizes are in bytes. Missing guest memory figures or filesystems come with the reason; \
        a rate reads null when its counter went down between the samples, as on a restart. A VM in any other state gets its state. Read-only mode \
        skips the guest agent, so the reply has no filesystems."
    )]
    async fn vm_stats(
        &self,
        Parameters(p): Parameters<VmParam>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let dom = s.hv.lookup(&p.vm)?;
            let config = s.hv.config();
            let agent = Agent::new(&dom, config.limits.agent_timeout_secs);
            let reply = stats::report(&dom, &agent, config.read_only, stats::INTERVAL)?;
            Ok(vec![json_block(&reply)?])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        ),
        description = "Send text to an open serial console (by default followed by Enter). Returns the offset and \
        generation where the guest's answer starts; wait_for and console_read can start there. For a receiver that \
        drops input sent back to back, pace the write: inter_char_delay_ms pauses between bytes, or chunk_size with \
        chunk_delay_ms pauses between chunks. The pauses may total at most limits.max_wait_secs. One write runs at \
        a time per console; a second one is refused while the first is still sending. Send input only once the \
        program that should read it is waiting for it: right after a command line, the shell may still hold the \
        terminal in its own mode, so input that arrives before the command starts can be swallowed without echo, and \
        a Ctrl-D in it read as data. Wait for the program's prompt with wait_for, or pause, before sending its input."
    )]
    async fn console_write(
        &self,
        Parameters(p): Parameters<ConsoleWriteParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let uuid = s.hv.domain(&p.vm)?.get_uuid_string()?;
            let mut data = p.text.into_bytes();
            if p.press_enter.unwrap_or(true) {
                data.push(b'\r');
            }
            let max_wait = Duration::from_secs(s.hv.config().limits.max_wait_secs);
            let pacing = Pacing::from_options(
                p.inter_char_delay_ms,
                p.chunk_size,
                p.chunk_delay_ms,
                data.len(),
                max_wait,
            )?;
            // The pauses fit in max_wait; the margin leaves room for a slow guest to take the bytes.
            let budget = max_wait + WRITE_MARGIN;
            let vm = VmId {
                uuid: &uuid,
                name: &p.vm,
            };
            let (offset, generation) = s.consoles.write(vm, &data, pacing, budget)?;
            Ok(vec![ContentBlock::text(format!(
                "sent {} bytes; the answer starts at offset {offset} (generation {generation})",
                data.len()
            ))])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true
        ),
        description = "Detach from a VM's serial console. Its output stays readable with console_read `run: \
        \"previous\"`."
    )]
    async fn console_close(
        &self,
        Parameters(p): Parameters<VmParam>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let uuid = s.hv.lookup(&p.vm)?.get_uuid_string()?;
            let msg = if s.consoles.close(&uuid, CLOSED_BY_CONSOLE_CLOSE) {
                "console closed"
            } else {
                "no console was open"
            };
            Ok(vec![ContentBlock::text(msg)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        ),
        description = "Wait until the first of several conditions holds on a VM, and return which one. Kinds: \
        `console` (the open console session's output matches a regex; ANSI-stripped by default), `agent` (the guest \
        agent answers), `command` (a command run through the guest agent with exec's default shell, /bin/sh on Linux \
        and PowerShell on Windows, exits 0; not in read-only mode), `job_done` (a job from job_start has ended) and \
        `job_output` (a job's output from `since` matches a regex); job conditions work in read-only mode too. On \
        Windows a `command`'s exit code is the one passed to `exit`, 1 after an uncaught error or when the last \
        command is a failing native program or cmdlet, and 0 otherwise. $false is not a failure, so a bare \
        `Test-Path` holds at once; use `exit [int](-not (Test-Path ...))`. `screen_settled` holds once \
        the graphical display, captured every 500 ms, has stopped changing for `settle_secs`; `screen_text` holds \
        once OCR of the display, or of a region, matches a regex over the recognised lines joined by newlines, and \
        needs the server's display.ocr_models. Neither screen kind works in read-only mode; all screen conditions of \
        one wait read the same display head, and a failed capture, as on a VM without graphics, ends the call with \
        an error. Results: `matched` with the condition's index and the matched text (lowest index wins a tie; \
        console and job_output matches add `next`, console matches also `generation`, screen matches `screen`, and a \
        console match moves the session's wait cursor past it); `closed` when the VM stops or restarts or the \
        console session ends; `timed_out` with a resume point per console, job_output and event condition (pass it back as \
        `since`, with `generation` for a console, to keep matching output that arrived in between), each command's \
        running PID, and each screen_text condition's last OCR text, to loosen a pattern that missed. With \
        `screenshot: true`, a match attaches a screenshot and gives \
        its size as `screenshot`, or a `screenshot_note` when it could not be taken. A console condition without \
        `since` starts where the last console_write began, so write first, then wait; on a console this server \
        captured from boot it starts at offset 0 until the first write, so it also sees a prompt printed before the \
        call. A wait never changes what \
        console_read returns. `transfer_done` (a copy that replied with a `transfer` ID has ended) must be the only \
        condition of its wait and takes no screenshot. Its `vm` is optional, because the transfer ID finds the copy; \
        a `vm` you give must be the copy's VM name or UUID, or the template that a template_create import belongs \
        to. It matches with the copy's own reply as `text`, or its failure as `error`, and times out with the \
        bytes moved so far. It answers even after the VM stopped. \
        `event` (a record of one of `kinds`, such as `crashed` or `stopped`, lands in the VM's event log) matches \
        with the record as `record` and its `seq` as `next`; without `since` only records after the call began \
        count, so pass `next` from vm_events when an event could land between two calls. Event conditions are \
        checked before the check for a stopped VM, so a crash wins over the stop, and a wait on events alone works \
        on a VM in any state; an event match attaches no screenshot. An event wait on a VM deleted during it runs \
        to its timeout."
    )]
    async fn wait_for(
        &self,
        Parameters(p): Parameters<WaitForParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let ct = ctx.ct.clone();
        let progress = ctx
            .meta
            .get_progress_token()
            .map(|token| (token, ctx.peer.clone()));
        let runtime = tokio::runtime::Handle::current();
        self.blocking(move |s| {
            let config = s.hv.config();
            let max = config.limits.max_wait_secs;
            let timeout = Duration::from_secs(p.timeout_secs.unwrap_or(max).min(max));
            let notify = |waited: Duration| {
                if let Some((token, peer)) = &progress {
                    let mut param =
                        ProgressNotificationParam::new(token.clone(), waited.as_secs_f64());
                    param.total = Some(timeout.as_secs_f64());
                    let peer = peer.clone();
                    runtime.spawn(async move {
                        let _ = peer.notify_progress(param).await;
                    });
                }
            };
            // A lone transfer_done is answered from the transfer table before the VM is looked up, so a copy cut off
            // by a stopped, expired or deleted VM still reports how it ended.
            if let [wait::Condition::TransferDone { transfer }] = p.conditions.as_slice() {
                if p.screenshot == Some(true) {
                    bail!("transfer_done takes no screenshot attachment");
                }
                let result = transfer::transfer_done(
                    &s.transfers,
                    p.vm.as_deref(),
                    transfer,
                    timeout,
                    &|| ct.is_cancelled() || s.hv.shutdown.is_triggered(),
                    &notify,
                )?;
                return Ok(vec![ContentBlock::text(result.to_string())]);
            }
            let vm = required_vm(p.vm.as_deref())?;
            let checks = wait::validate_conditions(&config, timeout, &p.conditions)?;
            let attach = attachment_wanted(&config, p.screenshot)?;
            // A wait on events alone answers for a VM in any state, so it looks the VM up without requiring it to run.
            let dom = if checks
                .iter()
                .all(|c| matches!(c, wait::Check::Event { .. }))
            {
                s.hv.lookup(vm)?
            } else {
                s.hv.domain(vm)?
            };
            let recogniser = if checks.iter().any(wait::Check::reads_text) {
                Some(s.recogniser()?)
            } else {
                None
            };
            let uuid = dom.get_uuid_string()?;
            let env = wait::LiveEnv {
                consoles: &s.consoles,
                uuid: &uuid,
                vm,
                // The exit also ends a wait, so its screenshot polling does not use up the bounded wait.
                cancelled: Box::new(|| ct.is_cancelled() || s.hv.shutdown.is_triggered()),
                progress: Box::new(notify),
                recogniser,
                events: &s.events,
            };
            let started = std::time::Instant::now();
            let guest: Arc<dyn wait::Guest> = Arc::new(wait::LiveGuest(dom));
            let outcome = wait::run(&env, guest.clone(), checks, timeout)?;
            let mut result = outcome.to_json(started.elapsed());
            let attachment = if attach {
                wait::attach(&env, &guest, &outcome, started + timeout)
            } else {
                None
            };
            if let Some(attachment) = &attachment {
                attachment.describe(&mut result);
            }
            // The JSON goes first, so a client reading the first text block finds it.
            let mut content = vec![ContentBlock::text(result.to_string())];
            if let Some(wait::Attachment::Image { png, .. }) = attachment {
                content.push(ContentBlock::image(B64.encode(png), "image/png"));
            }
            Ok(content)
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        ),
        description = "Start a long-running command in a Linux or Windows guest as a background job, and return its \
        job ID at once. The job runs detached from the guest agent (on Linux through systemd-run, or setsid without \
        systemd; on Windows through WMI), so it survives an agent restart and a server restart. Its stdout and stderr \
        go to one log; read it with job_read, stop it with job_stop, and find jobs again with job_list. A reset or \
        deletion of the VM removes its jobs. On Linux the command runs with /bin/sh as root; where the guest's env \
        lacks --default-signal (busybox, coreutils before 9), the job starts with SIGINT and SIGQUIT ignored, and \
        under systemd SIGPIPE keeps its default action, so pipelines such as `cmd | head` end quietly. On Windows \
        the command is a PowerShell script run as SYSTEM in session 0, without a desktop, and its output is UTF-8."
    )]
    async fn job_start(
        &self,
        Parameters(p): Parameters<JobStartParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let dom = s.hv.domain(&p.vm)?;
            let agent = s.agent(&dom);
            let os = agent.os()?;
            let (id, how) = jobs::start(&agent, os, &p.command)?;
            Ok(vec![json_block(
                &json!({ "job": id.hyphenated().to_string(), "started": how }),
            )?])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        ),
        description = "Read a job's output from a byte offset, with its state: starting, running, exited (with \
        exit_code), or \"ended without status\" when its process is gone without an exit code, as after a reboot or \
        a forced stop. Pass `next` back as `since` to read on."
    )]
    async fn job_read(
        &self,
        Parameters(p): Parameters<JobReadParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let id = jobs::parse_id(&p.job)?;
            let dom = s.hv.domain(&p.vm)?;
            let config = s.hv.config();
            let agent = Agent::new(&dom, config.limits.agent_timeout_secs);
            let os = agent.os()?;
            let max = p.max_bytes.unwrap_or(config.limits.max_output_bytes);
            let r = jobs::read(&agent, os, &id, p.since, max)?
                .ok_or_else(|| anyhow!("no job {id} in this guest"))?;
            let meta = json!({
                "job": p.job,
                "state": r.state.name(),
                "exit_code": r.state.exit_code(),
                "next": r.next,
            });
            Ok(vec![
                ContentBlock::text(meta.to_string()),
                ContentBlock::text(String::from_utf8_lossy(&r.data).into_owned()),
            ])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        ),
        description = "Stop a running job. On Linux: SIGTERM to its process group, which still records the exit \
        code, or SIGKILL with force. On Windows: its process tree ends at once (taskkill /T /F), with or without \
        force, and the job reads \"ended without status\"; processes it detached from its tree keep running. Refused \
        when the job's process is no longer the one it started."
    )]
    async fn job_stop(
        &self,
        Parameters(p): Parameters<JobStopParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let id = jobs::parse_id(&p.job)?;
            let dom = s.hv.domain(&p.vm)?;
            let agent = s.agent(&dom);
            let os = agent.os()?;
            Ok(vec![ContentBlock::text(jobs::stop(
                &agent, os, &id, p.force,
            )?)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        ),
        description = "List the jobs in a guest with their state and start time (seconds since the epoch)."
    )]
    async fn job_list(
        &self,
        Parameters(p): Parameters<VmParam>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let dom = s.hv.domain(&p.vm)?;
            let agent = s.agent(&dom);
            let os = agent.os()?;
            Ok(vec![json_block(&jobs::list(&agent, os)?)?])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        ),
        description = "Take a screenshot of the VM's graphical display (PNG). The reply gives the image's size as \
            WxH. With `region`, it returns only that part of the screen, at full resolution: give the region in pixels \
            of a full-screen screenshot, with that image's size as image_width and image_height. A region image's \
            pixels are not click coordinates; the reply gives the region's origin and size in the full-screen image."
    )]
    async fn screenshot(
        &self,
        Parameters(p): Parameters<ScreenshotParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let dom = s.hv.domain(&p.vm)?;
            let region = p.region.map(|r| r.check()).transpose()?;
            let max_width = match p.max_width.unwrap_or(1280) {
                0 => None,
                w => Some(w),
            };
            let frame = display::capture(&dom, p.screen)?;
            let crop = region
                .map(|r| r.on_frame(frame.width(), frame.height()))
                .transpose()?;
            let (png, w, h) = display::encode_png(&frame, crop, max_width)?;
            let text = match region {
                None => format!("{w}x{h}"),
                Some(r) => format!(
                    "{w}x{h} image of the {r}. Its pixels are not click coordinates: use coordinates in \
                     the full-screen image."
                ),
            };
            Ok(vec![
                ContentBlock::image(B64.encode(png), "image/png"),
                ContentBlock::text(text),
            ])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        ),
        description = "Press key combinations on the VM's virtual keyboard, in order (e.g. ctrl+alt+delete, win+r, enter)."
    )]
    async fn send_keys(
        &self,
        Parameters(p): Parameters<SendKeysParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let dom = s.hv.domain(&p.vm)?;
            let combos: Vec<Vec<u32>> = p
                .keys
                .iter()
                .map(|k| display::parse_combo(k))
                .collect::<Result<_>>()?;
            for combo in &combos {
                display::send_combo(&dom, combo, p.hold_ms.unwrap_or(50))?;
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(vec![ContentBlock::text(format!(
                "sent {} key combo(s)",
                combos.len()
            ))])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        ),
        description = "Type text on the VM's virtual keyboard into whatever has focus (graphical or text console). \
        Assumes the guest uses a US keyboard layout."
    )]
    async fn type_text(
        &self,
        Parameters(p): Parameters<TypeTextParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let dom = s.hv.domain(&p.vm)?;
            display::type_text(
                &dom,
                &p.text,
                Duration::from_millis(p.delay_ms.unwrap_or(20)),
            )?;
            Ok(vec![ContentBlock::text(format!(
                "typed {} characters",
                p.text.chars().count()
            ))])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        ),
        description = "Move, click, double-click, drag or scroll the VM's mouse, through QEMU's input-send-event on \
            its USB tablet. Give x and y in pixels of a full-screen image from `screenshot` without a region or from a \
            wait's screenshot attachment, with that image's size as image_width and image_height; a region image's \
            pixels are not click coordinates. A drag also takes to_x and to_y, a scroll a direction. A VM without a \
            USB tablet is refused; VMs from create_vm and create_vm_from_template have one. libvirt marks a domain \
            that receives QEMU monitor commands as tainted (custom-monitor)."
    )]
    async fn mouse(
        &self,
        Parameters(p): Parameters<mouse::MouseParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let dom = s.hv.domain(&p.vm)?;
            let steps = mouse::plan(&p)?;
            mouse::require_tablet(&dom, &p.vm)?;
            mouse::send(&dom, &steps)?;
            Ok(vec![ContentBlock::text(format!(
                "sent the {} at ({}, {}) as {} input-send-event command(s)",
                p.action.name(),
                p.x,
                p.y,
                steps.len()
            ))])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        ),
        description = "Create a new VM (shut off; start it with start_vm). It gets a new empty qcow2 system disk of \
        disk_gib, or, with disk_image, a sparse copy of a raw or qcow2 image from the host's share directories that goes \
        with the VM (disk_bus puts the disk on virtio, sata or usb), an empty \
        or ISO-loaded SATA CD-ROM it boots from after the disk (driver_iso and up to 4 extra_isos add more), a virtio NIC, the QEMU guest agent channel, a serial \
        console and a SPICE display (display: \"vnc\" or \"both\" gives a VNC display on 127.0.0.1 instead or as well). \
        The guest agent must still be installed inside the guest. The copy of a disk_image runs inside the call. \
        Limits and allowed networks are named in the server instructions."
    )]
    async fn create_vm(
        &self,
        Parameters(p): Parameters<CreateVmParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let msg = manage::create(
                &s.hv,
                manage::NewVm {
                    name: p.name,
                    windows: p.os == OsKind::Windows,
                    vcpus: p.vcpus,
                    memory_mib: p.memory_mib,
                    disk: manage::disk_source(p.disk_gib, p.disk_image, p.format)?,
                    disk_bus: p.disk_bus,
                    uefi: p.firmware == Firmware::Uefi,
                    tpm: p.tpm,
                    secure_boot: p.secure_boot,
                    iso: p.iso,
                    driver_iso: p.driver_iso,
                    extra_isos: p.extra_isos,
                    hibernate: p.hibernate,
                    display: p.display,
                    network: p.network,
                },
            )?;
            Ok(vec![ContentBlock::text(msg)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        ),
        description = "List the templates create_vm_from_template can make VMs from, with each one's origin, ID, OS, \
        firmware, Secure Boot mode, TPM, hibernation, memory and vCPUs (null where the template records none and the \
        default applies), space on disk and how many VMs this server made from it. The incomplete list names the \
        templates that agents made and that cannot be used yet, with the reason."
    )]
    async fn list_templates(&self) -> Result<CallToolResult, ErrorData> {
        self.blocking(|s| Ok(vec![json_block(&manage::list_templates(&s.hv)?)?]))
            .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        ),
        description = "Create a disposable VM from a template in seconds: a thin copy-on-write disk on the template, \
        the guest agent already installed, and the VM's name as its hostname. By default it starts the VM and waits \
        for the guest agent. The VM takes the template's memory, vCPUs, TPM and hibernation unless the call sets \
        them, within the limits; a template that records more than a limit is refused. firmware and secure_boot \
        may be chosen per VM, except for a template captured from a VM, whose UEFI variables belong to the firmware it \
        was captured with: such a VM gets that firmware and Secure Boot mode, its machine type and disk bus, and a \
        copy of the template's variables, and the reply warns when the firmware code file has changed since the \
        capture. capture_id, from list_templates, refuses the call when the template under that name was replaced. \
        With lifetime_minutes the server deletes the VM, disks included, when it expires. \
        delete_vm removes it earlier."
    )]
    async fn create_vm_from_template(
        &self,
        Parameters(p): Parameters<CreateFromTemplateParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let name = p.name.clone();
            let mut msg = manage::create_from_template(
                &s.hv,
                manage::NewTemplateVm {
                    name: p.name,
                    template: p.template,
                    capture_id: p.capture_id,
                    vcpus: p.vcpus,
                    memory_mib: p.memory_mib,
                    disk_gib: p.disk_gib,
                    network: p.network,
                    lifetime_minutes: p.lifetime_minutes,
                    tpm: p.tpm,
                    hibernate: p.hibernate,
                    firmware: p.firmware.map(|f| match f {
                        Firmware::Uefi => crate::config::Firmware::Uefi,
                        Firmware::Bios => crate::config::Firmware::Bios,
                    }),
                    secure_boot: p.secure_boot,
                },
            )?;
            if !p.start.unwrap_or(true) {
                msg.push_str("; it is shut off, start it with start_vm");
                return Ok(vec![ContentBlock::text(msg)]);
            }
            // The VM exists from here on: a failure to start or to reach the agent is reported, not undone.
            let started = s
                .hv
                .power_domain(&name)
                .and_then(|dom| s.boot(&dom, &name, 0, "create_vm_from_template"));
            match started {
                Ok(how) => msg.push_str(&format!("; {how}")),
                Err(e) => {
                    msg.push_str(&format!(
                        "; the VM was created but could not be started ({e:#}); fix the cause and use start_vm, \
                         or delete_vm"
                    ));
                    return Ok(vec![ContentBlock::text(msg)]);
                }
            }
            msg.push_str(&agent_wait_report(s, &name, p.wait_for_agent_secs));
            Ok(vec![ContentBlock::text(msg)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        ),
        description = "Make a template that create_vm_from_template makes VMs from, in the background, by importing a \
        disk image or capturing a VM. With `image`: the raw or qcow2 file from the host's share directories, which the \
        server checks as create_vm's disk_image does (no backing file, external data file, encryption or compression) \
        and copies sparsely into the disk pool, with the hardware a VM from the template takes as its defaults: os, \
        firmware, secure_boot, tpm, memory_mib, vcpus, seed and hibernate. With `vm`: a VM that this server created, \
        shut off and with no writable disk but its boot disk, whose boot disk (chain merged, as one qcow2) and UEFI \
        variables are copied, with the hardware it has; the VM cannot be started, changed or deleted until the copy \
        ends, and a hibernated guest carries its hibernation image along, so shut it down first. A copy that finishes \
        within limits.max_wait_secs replies with the template; a longer one replies with a `transfer` ID, and \
        wait_for's `transfer_done` condition reports how it ended. list_templates shows the template as imported or \
        captured, with its ID, once it is ready, and as incomplete while it is not. Templates count toward \
        manage.max_templates and manage.max_template_gib, and a template that would pass either is refused with the \
        numbers."
    )]
    async fn template_create(
        &self,
        Parameters(p): Parameters<TemplateCreateParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| match template_request(p)? {
            TemplateRequest::Import(request) => s.import(manage::prepare_import(&s.hv, request)?),
            TemplateRequest::Capture(request) => {
                s.capture(manage::prepare_capture(&s.hv, request)?)
            }
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        ),
        description = "Delete an agent-made template, finished, half-built or damaged: its disk, its firmware \
        variables and its record, the record last. The call is refused while any volume in any active storage pool \
        backs onto the template's disk (the reply gives the count; delete those VMs first), while an import of the \
        template still runs, and for a template from the server's config. A volume the server cannot \
        read also refuses the call and is named. Any agent may delete any agent-made template. Cannot be undone."
    )]
    async fn template_delete(
        &self,
        Parameters(p): Parameters<TemplateDeleteParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let msg = manage::delete_template(&s.hv, &p.name, &|name| {
                s.transfers.template_import_running(name)
            })?;
            Ok(vec![ContentBlock::text(msg)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        ),
        description = "Return a VM made by create_vm_from_template to its template's state: it is powered off, its \
        disks, snapshots and attached disks are replaced by fresh ones from the template, and it starts again with \
        the same name, MAC address, hardware and expiry. Everything written to its disks is lost. A UEFI VM \
        starts from the template's firmware variables, so Secure Boot keys enrolled since the VM was made are gone. \
        A VM with a TPM gets fresh TPM state, so a disk that unlocks through the TPM no longer unlocks, unless \
        keep_tpm is true; TPM state that libvirt keeps in its own location, as for a VM made before the server \
        stored it in the disk pool, cannot be cleared. VMs made by create_vm cannot be reset."
    )]
    async fn reset_vm(
        &self,
        Parameters(p): Parameters<ResetVmParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let uuid = s.hv.lookup(&p.vm)?.get_uuid_string()?;
            // Claimed before the power-off, so no start can boot the VM while its disks are replaced.
            let _starting = s.starting.claim(&uuid, &p.vm)?;
            // The hook runs under the connection lock, so it only records the expectation: closing the console takes
            // the console lock, which an open holds while it takes the connection lock.
            let mut expected = None;
            let reset = manage::reset(&s.hv, &p.vm, p.keep_tpm.unwrap_or(false), || {
                expected = Some(s.events.expect(
                    &uuid,
                    Cause::Tool("reset_vm"),
                    &[Kind::Shutdown, Kind::Stopped],
                ));
            });
            if let Some(id) = expected {
                s.events.finish(id, manage::now_epoch());
                // Once the reset got as far as the power-off, the session moves to the previous run, so the output
                // from before the reset stays readable, whether the reset then succeeded or failed.
                s.consoles.close(&uuid, "closed by reset_vm");
            }
            let mut msg = reset?;
            let started = manage::reset_start(&s.hv, &p.vm)
                .and_then(|(dom, flags)| s.boot_claimed(&dom, &uuid, &p.vm, flags, "reset_vm"));
            match started {
                Ok(how) => msg.push_str(&format!("; {how}")),
                Err(e) => {
                    msg.push_str(&format!(
                        "; it could not be started ({e:#}); fix the cause, then use reset_vm again, which also \
                         resets a UEFI VM's firmware variables, or delete_vm"
                    ));
                    return Ok(vec![ContentBlock::text(msg)]);
                }
            }
            msg.push_str(&agent_wait_report(s, &p.vm, p.wait_for_agent_secs));
            Ok(vec![ContentBlock::text(msg)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        ),
        description = "Delete a shut-off VM with managed: true in list_vms, including its snapshots. Its disks, NVRAM and \
        TPM state in the server's disk pool, and the variables and TPM state saved with its snapshots, are deleted. \
        Disks outside the pool, and NVRAM and TPM state that are not the VM's own <vm>.vars and <vm>.tpm in the pool, \
        are left in place and named in the reply, and ISOs are left in place. Cannot be undone."
    )]
    async fn delete_vm(
        &self,
        Parameters(p): Parameters<VmParam>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let uuid = s.hv.lookup(&p.vm)?.get_uuid_string()?;
            let msg = manage::delete(&s.hv, &p.vm)?;
            // Nothing can read a deleted VM's output or events again, so none is kept.
            s.consoles.forget(&uuid);
            s.events.drop_vm(&uuid);
            Ok(vec![ContentBlock::text(msg)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        ),
        description = "Show the configuration of a VM with managed: true in list_vms: vCPUs, memory, firmware, TPM, \
        disks and CD-ROMs (with targets), network interfaces (with MACs), and the display types, with the VNC address and port while the VM runs."
    )]
    async fn describe_vm(
        &self,
        Parameters(p): Parameters<VmParam>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| Ok(vec![json_block(&manage::describe(&s.hv, &p.vm)?)?]))
            .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        ),
        description = "Change the vCPU count and/or memory of a managed VM. Changes the persistent configuration, \
        so a running VM picks them up after it is shut down and started again."
    )]
    async fn configure_vm(
        &self,
        Parameters(p): Parameters<ConfigureVmParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            Ok(vec![ContentBlock::text(manage::set_resources(
                &s.hv,
                &p.vm,
                p.vcpus,
                p.memory_mib,
            )?)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        ),
        description = "Create a new empty qcow2 disk in the server's disk pool and attach it to a managed VM as the \
        next free virtio disk (vdb, vdc, ...). Also works while the VM is running."
    )]
    async fn attach_disk(
        &self,
        Parameters(p): Parameters<AttachDiskParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            Ok(vec![ContentBlock::text(manage::attach_disk(
                &s.hv, &p.vm, p.size_gib,
            )?)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        ),
        description = "Detach a disk from a shut-off managed VM and DELETE its volume if it is in the server's disk \
        pool (disks elsewhere are only detached). Use describe_vm to find the target."
    )]
    async fn detach_disk(
        &self,
        Parameters(p): Parameters<DetachDiskParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            Ok(vec![ContentBlock::text(manage::detach_disk(
                &s.hv, &p.vm, &p.target,
            )?)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        ),
        description = "Insert an ISO (from list_isos) into a managed VM's CD-ROM drive, or eject it by omitting iso. \
        Works while the VM is running. A shut-off VM without a CD-ROM drive gets one added, and a shut-off VM gets \
        another at a free sd<letter> target you name, up to 6 SATA devices."
    )]
    async fn set_cdrom(
        &self,
        Parameters(p): Parameters<SetCdromParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let msg = manage::set_cdrom(&s.hv, &p.vm, p.target.as_deref(), p.iso.as_deref())?;
            Ok(vec![ContentBlock::text(msg)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true
        ),
        description = "Change the display of a shut-off managed VM to \"spice\", \"vnc\" (127.0.0.1 only, no password) \
        or \"both\", in its persistent definition. Refuses a running VM, a VM with saved state, and a VM with a display \
        that create_vm did not write, such as one with a password or any other setting; the error names it. start_vm \
        then names the VNC port."
    )]
    async fn set_display(
        &self,
        Parameters(p): Parameters<SetDisplayParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let msg = manage::set_display(&s.hv, &p.vm, p.display)?;
            Ok(vec![ContentBlock::text(msg)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        ),
        description = "Add a virtio network interface on an allowed libvirt network to a managed VM (also live)."
    )]
    async fn attach_nic(
        &self,
        Parameters(p): Parameters<AttachNicParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            Ok(vec![ContentBlock::text(manage::attach_nic(
                &s.hv, &p.vm, &p.network,
            )?)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        ),
        description = "Remove a network interface, identified by MAC address (see describe_vm), from a managed VM."
    )]
    async fn detach_nic(
        &self,
        Parameters(p): Parameters<DetachNicParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            Ok(vec![ContentBlock::text(manage::detach_nic(
                &s.hv, &p.vm, &p.mac,
            )?)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        ),
        description = "List the ISO images on the host that create_vm and set_cdrom may use."
    )]
    async fn list_isos(&self) -> Result<CallToolResult, ErrorData> {
        self.blocking(|s| Ok(vec![json_block(&manage::list_isos(&s.hv.config().manage))?]))
            .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        ),
        description = "Create a snapshot of a managed VM. For a running VM it includes the memory state, so \
        reverting resumes exactly where it was. The UEFI variables and TPM state of a shut-off VM that the server \
        created are copied to the disk pool with it, as <vm>@<snapshot>.vars and <vm>@<snapshot>.tpm; a VM it did \
        not create is snapshotted without them."
    )]
    async fn snapshot_create(
        &self,
        Parameters(p): Parameters<SnapshotCreateParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let msg = manage::snapshot_create(&s.hv, &p.vm, &p.snapshot, p.description.as_deref())?;
            Ok(vec![ContentBlock::text(msg)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        ),
        description = "List the snapshots of a managed VM, oldest first, with the kinds of saved state each has in \
        the disk pool (saved_state: variables, tpm). A second block names saved state that belongs to no snapshot."
    )]
    async fn snapshot_list(
        &self,
        Parameters(p): Parameters<VmParam>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            let listing = manage::snapshot_list(&s.hv, &p.vm)?;
            let mut blocks = vec![json_block(&listing.snapshots)?];
            if !listing.leftovers.is_empty() {
                blocks.push(ContentBlock::text(format!(
                    "Saved state in the disk pool that belongs to no snapshot, or to a revert that was cut short: {}. \
                     delete_vm deletes it with the VM.",
                    listing.leftovers.join(", ")
                )));
            }
            if let Some(text) = &listing.unfinished {
                blocks.push(ContentBlock::text(text.clone()));
            }
            Ok(blocks)
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        ),
        description = "Revert a managed VM to a snapshot. Changes made since the snapshot are lost. The console \
        session before the revert moves to the previous run. A revert to a snapshot of a running VM opens the console \
        before the guest runs on, so console_read from offset 0 holds its output from the snapshot on. A shut-off \
        VM's snapshot that saved variables or TPM state restores them with the disk; a VM that runs must be stopped \
        first (stop_vm) when its snapshot has saved state. A revert that was cut short leaves a journal in the disk \
        pool: every call that changes the VM then refuses and names the snapshot. Run snapshot_revert to that \
        snapshot again to complete it, or with abandon: true to copy the variables and TPM state back from the \
        journal, which also works once the snapshot is deleted."
    )]
    async fn snapshot_revert(
        &self,
        Parameters(p): Parameters<SnapshotRevertParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            Ok(vec![ContentBlock::text(s.revert(
                &p.vm,
                &p.snapshot,
                p.abandon.unwrap_or(false),
            )?)])
        })
        .await
    }

    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        ),
        description = "Delete a snapshot of a managed VM, with the variables and TPM state saved for it in the disk \
        pool. The VM itself is not changed."
    )]
    async fn snapshot_delete(
        &self,
        Parameters(p): Parameters<SnapshotParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.blocking(move |s| {
            Ok(vec![ContentBlock::text(manage::snapshot_delete(
                &s.hv,
                &p.vm,
                &p.snapshot,
            )?)])
        })
        .await
    }
}

/// The notice for a VM's records that have one and that no reply has announced yet, which marks them as shown.
/// `lookup` gives the VM's UUID and whether it sits in libvirt's crashed state, or fails for a VM the server may not
/// see, which then gets no notice.
fn take_notice(
    events: &Events,
    vm: &str,
    lookup: impl FnOnce() -> Result<(String, bool)>,
) -> Option<String> {
    let (uuid, crashed_now) = lookup().ok()?;
    let (name, records) = events.take_notices(&uuid);
    let name = if name.is_empty() { vm } else { &name };
    // A crash under `preserve` keeps the VM in place, holding its memory, until a forced stop.
    let holds_memory = crashed_now
        && records
            .iter()
            .any(|r| r.kind == Kind::Crashed && !r.stopped);
    events::notice_text(name, &records, holds_memory)
}

/// Adds `notice` to a tool's reply as a block of its own after the result or error, which it never replaces.
fn append_notice(result: &mut CallToolResult, notice: Option<String>) {
    if let Some(notice) = notice {
        result.content.push(ContentBlock::text(notice));
    }
}

impl VirtServer {
    /// The notice for the VM a call named, if any, found off the async runtime.
    async fn notice(&self, vm: String) -> Option<String> {
        // Most replies have nothing to announce; only those that might pay for the libvirt lookup.
        if !self.state.events.has_pending_notice(&vm) {
            return None;
        }
        let state = self.state.clone();
        tokio::task::spawn_blocking(move || {
            take_notice(&state.events, &vm, || {
                let dom = state.hv.lookup(&vm)?;
                let crashed = dom.get_state()?.0 == virt::sys::VIR_DOMAIN_CRASHED;
                Ok((dom.get_uuid_string()?, crashed))
            })
        })
        .await
        .ok()
        .flatten()
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for VirtServer {
    /// Runs the tool, then adds a notice for unannounced records of the VM the call named, such as a crash that
    /// happened outside any tool call.
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let vm = request
            .arguments
            .as_ref()
            .and_then(|a| a.get("vm"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let tcc = ToolCallContext::new(self, request, context);
        match (self.tool_router.call(tcc).await?, vm) {
            (CallToolResponse::Complete(mut result), Some(vm)) => {
                append_notice(&mut result, self.notice(vm).await);
                Ok(CallToolResponse::Complete(result))
            }
            (response, _) => Ok(response),
        }
    }

    fn get_info(&self) -> ServerConfig {
        let config = self.state.hv.config();
        let mut extra = String::new();
        if config.read_only {
            extra.push_str(
                " The server is in READ-ONLY mode: only listing VMs, reading files/directories, reading the serial \
                 console, reading and listing existing jobs, and wait_for without command conditions are available.",
            );
        } else {
            if config.power_vms.is_empty() && !config.manage.enabled() {
                extra.push_str(" This server cannot start or stop VMs.");
            } else {
                extra.push_str(" start_vm/stop_vm can power VMs on and off where list_vms shows power_control: true.");
            }
            if !config.host_share_dirs.is_empty() {
                let dirs: Vec<String> = config
                    .host_share_dirs
                    .iter()
                    .map(|d| d.display().to_string())
                    .collect();
                extra.push_str(&format!(
                    " copy_to_vm and copy_dir_to_vm can copy host files and directories from these directories into a guest: {}.",
                    dirs.join(", ")
                ));
            }
            if !config.host_pull_dirs.is_empty() {
                let dirs: Vec<String> = config
                    .host_pull_dirs
                    .iter()
                    .map(|d| d.display().to_string())
                    .collect();
                extra.push_str(&format!(
                    " copy_from_vm and copy_dir_from_vm can copy guest files and directories to the host, into these pull directories only: {}.",
                    dirs.join(", ")
                ));
            }
            extra.push_str(&manage_instructions(&config.manage));
        }
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")))
            .with_instructions(format!(
                "Access to libvirt/virt-manager VMs (Linux and Windows guests). Start with list_vms. \
                 exec, file and info tools need the QEMU guest agent running in the guest. console_* tools use the \
                 serial console; screenshot/send_keys/type_text use the graphical display. To wait for a prompt, a \
                 boot, a command or a job, use wait_for instead of sleeping and rereading: it returns on the first \
                 of several conditions, so list failure signs such as \"Kernel panic\" next to the success you \
                 expect. For work longer than an exec timeout, use job_start, then job_read or \
                 wait_for with job_done or job_output; job_list finds jobs again.{extra}"
            ))
    }
}

impl State {
    fn agent<'a>(&self, dom: &'a virt::domain::Domain) -> Agent<'a> {
        Agent::new(dom, self.hv.config().limits.agent_timeout_secs)
    }

    /// Runs a copy of `dom` as a transfer and waits for it up to `limits.max_wait_secs`. The reply is the copy's
    /// own once it finished in time, or the transfer's ID and progress while it still runs.
    fn copy(
        &self,
        vm: &str,
        dom: &virt::domain::Domain,
        work: impl FnOnce(&std::sync::atomic::AtomicU64) -> Result<String> + Send + 'static,
    ) -> Result<Vec<ContentBlock>> {
        let owner = transfer::Owner {
            vm: vm.to_string(),
            uuid: dom.get_uuid_string().unwrap_or_default(),
        };
        let config = self.hv.config();
        let id = self
            .transfers
            .start(owner, config.limits.max_transfers, work)?;
        self.await_transfer(&config, &id, vm)
    }

    /// Runs a prepared template import as a transfer owned by the template, and waits for it up to
    /// `limits.max_wait_secs`, as `copy` does. A transfer that cannot start, because `limits.max_transfers` run or
    /// no thread could be made, deletes the import's record first, so the name is free again; what that cleanup could not
    /// undo is named in the error.
    fn import(self: &Arc<Self>, prepared: manage::PreparedImport) -> Result<Vec<ContentBlock>> {
        let (id, name) = (prepared.id().to_string(), prepared.name().to_string());
        let owner = transfer::Owner {
            vm: name.clone(),
            // A template has no UUID, so no name but the template's own finds the transfer.
            uuid: String::new(),
        };
        self.prepared_transfer(
            id,
            &name,
            owner,
            prepared,
            |prepared, hv, bytes| prepared.run(hv, bytes),
            |prepared, hv| prepared.cancel(hv),
        )
    }

    /// Runs a prepared capture as a transfer owned by the captured VM, as `import` does for an import. A transfer that
    /// cannot start deletes the capture's record and clears the VM's mark first.
    fn capture(self: &Arc<Self>, prepared: manage::PreparedCapture) -> Result<Vec<ContentBlock>> {
        let (id, vm) = (prepared.id().to_string(), prepared.vm().to_string());
        let owner = transfer::Owner {
            vm: vm.clone(),
            uuid: prepared.uuid().to_string(),
        };
        self.prepared_transfer(
            id,
            &vm,
            owner,
            prepared,
            |prepared, hv, bytes| prepared.run(hv, bytes),
            |prepared, hv| prepared.cancel(hv),
        )
    }

    /// Starts `item`, which holds what a call prepared, as the transfer `id` of `owner`, and waits for it as `copy`
    /// does. When the transfer does not start, `cancel` undoes the preparation, and what it could not undo is named in
    /// the error.
    fn prepared_transfer<T: Send + 'static>(
        self: &Arc<Self>,
        id: String,
        wait_owner: &str,
        owner: transfer::Owner,
        item: T,
        run: fn(T, &Hypervisor, &std::sync::atomic::AtomicU64) -> Result<String>,
        cancel: fn(T, &Hypervisor) -> std::result::Result<(), String>,
    ) -> Result<Vec<ContentBlock>> {
        let config = self.hv.config();
        let undone = Arc::new(Mutex::new(None));
        let note = undone.clone();
        let (running, cancelling) = (self.clone(), self.clone());
        let started = self.transfers.start_owned(
            id.clone(),
            owner,
            config.limits.max_transfers,
            item,
            move |item, bytes| run(item, &running.hv, bytes),
            move |item| {
                if let Err(why) = cancel(item, &cancelling.hv) {
                    *note.lock().unwrap_or_else(PoisonError::into_inner) = Some(why);
                }
            },
        );
        // The cleanup note is read after the wait: a thread that could not be made is no refusal, so the transfer ends
        // with the error and this call only finds that out by waiting.
        let outcome = started.and_then(|_| self.await_transfer(&config, &id, wait_owner));
        let why = undone.lock().unwrap_or_else(PoisonError::into_inner).take();
        with_undo_note(outcome, why)
    }

    /// Waits up to `limits.max_wait_secs` for transfer `id` of `owner`: the reply is the copy's own once it finished
    /// in time, or the transfer's ID and progress while it still runs.
    fn await_transfer(&self, config: &Config, id: &str, owner: &str) -> Result<Vec<ContentBlock>> {
        let wait = Duration::from_secs(config.limits.max_wait_secs);
        match self
            .transfers
            .wait(id, Some(owner), wait, &|| false, &|_| {})?
        {
            transfer::Status::Finished(Ok(reply)) => Ok(vec![ContentBlock::text(reply)]),
            transfer::Status::Finished(Err(error)) => Err(anyhow::anyhow!(error)),
            transfer::Status::Running { bytes } => Ok(vec![ContentBlock::text(
                transfer::running_reply(id, bytes).to_string(),
            )]),
        }
    }

    /// The shared OCR recogniser, loaded on first use. A failed load is not kept, so the next call tries again once
    /// the models are fixed.
    fn recogniser(&self) -> Result<Arc<dyn wait::Recognise>> {
        let config = self.hv.config();
        let dir = config
            .display
            .ocr_models
            .as_deref()
            .ok_or_else(|| anyhow!(wait::NO_OCR_MODELS))?;
        // The cache holds either nothing or a loaded recogniser, both valid, so a load that panicked leaves nothing to
        // repair and the next call tries again.
        let mut ocr = self.ocr.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(loaded) = &*ocr {
            return Ok(loaded.clone());
        }
        if let Some(download) = &self.ocr_download {
            download.ready()?;
        }
        let loaded = Arc::new(display::Recognizer::load(dir).with_context(|| {
            format!(
                "screen_text cannot load the OCR models in {}; scripts/fetch-ocr-models.sh downloads and checks them",
                dir.display()
            )
        })?);
        *ocr = Some(loaded.clone());
        Ok(loaded)
    }
}

/// Waits for the guest agent of a VM that create or reset just started, up to `wait_secs` (default 60, max 300).
/// Returns text to append to the result: the VM already exists, so a failure here is reported, never an error.
fn agent_wait_report(s: &State, vm: &str, wait_secs: Option<u64>) -> String {
    let wait = Duration::from_secs(wait_secs.unwrap_or(60).min(300));
    if wait.is_zero() {
        return String::new();
    }
    let dom = match s.hv.domain(vm) {
        Ok(dom) => dom,
        Err(e) => return format!("; the VM is not running now ({e:#})"),
    };
    let agent = Agent::new(&dom, 2);
    if agent::wait_for(wait, Duration::from_secs(1), || agent.ping()) {
        "; guest agent is responding".into()
    } else {
        "; guest agent not responding yet (the guest may still be booting)".into()
    }
}

fn manage_instructions(m: &crate::config::Manage) -> String {
    if !m.enabled() {
        return " This server cannot create, delete or reconfigure VMs.".into();
    }
    let mut ops = Vec::new();
    for (on, op) in [
        (m.create, "create"),
        (m.delete, "delete"),
        (m.reconfigure, "reconfigure"),
        (m.snapshots, "snapshot"),
    ] {
        if on {
            ops.push(op);
        }
    }
    let mut out = format!(
        " VM management: this server may {} VMs. Management tools act on VMs with managed: true in list_vms (VMs \
         this server created, which are also accessible and power-controllable, plus VMs the user listed). \
         Limits per VM: {} vCPUs, {} MiB memory, {} GiB per disk; at most {} VMs created by this server at once.",
        ops.join(", "),
        m.max_vcpus,
        m.max_memory_mib,
        m.max_disk_gib,
        m.max_vms,
    );
    if let Some(cap) = m.max_total_memory_mib {
        out.push_str(&format!(
            " The VMs this server created may use at most {cap} MiB of memory together while running; a start that \
             would pass it is refused, so stop a VM first."
        ));
    }
    if m.create || m.reconfigure {
        if m.networks.is_empty() {
            out.push_str(" No libvirt network is allowed, so VMs cannot get network interfaces.");
        } else {
            out.push_str(&format!(" Allowed networks: {}.", m.networks.join(", ")));
        }
        if m.iso_dirs.is_empty() {
            out.push_str(" No ISO directory is configured.");
        } else {
            out.push_str(" Use list_isos to find install/driver ISOs.");
        }
    }
    if m.create && templates::has_source(m) {
        out.push_str(&format!(
            " If list_templates shows a template, use create_vm_from_template for a fresh VM in seconds instead of \
             create_vm; such a VM may be given a lifetime of at most {} minutes, after which the server deletes it. \
             A template may record memory, vCPUs, TPM and hibernation, which list_templates shows and the call may \
             override within the limits above.",
            m.max_lifetime_minutes
        ));
        if m.delete {
            out.push_str(" reset_vm returns such a VM to its template's state.");
        }
    }
    if m.create && m.agent_templates {
        out.push_str(&format!(
            " template_create imports an image from the share directories as a template, or with vm captures a VM \
             this server created, in the background; wait for it with wait_for and only a transfer_done condition. \
             The server keeps at most {} templates, occupying at most {} GiB on disk together.",
            m.max_templates, m.max_template_gib
        ));
    }
    if m.agent_templates && m.delete {
        out.push_str(
            " template_delete deletes an agent-made template, and is refused while a VM's disk backs onto it, so delete \
             those VMs first.",
        );
    }
    out
}

fn json_block<T: serde::Serialize>(v: &T) -> Result<ContentBlock> {
    Ok(ContentBlock::text(serde_json::to_string_pretty(v)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exec_params(json: Value) -> ExecParams {
        serde_json::from_value(json).unwrap()
    }

    fn no_guest() -> Result<agent::GuestOs> {
        panic!("a refused call must not ask the guest")
    }

    #[test]
    fn exec_refuses_args_with_command() {
        let p = exec_params(json!({"vm": "v", "command": "ls", "args": ["-l"]}));
        let err = exec_spec(&p, no_guest).unwrap_err().to_string();
        assert!(err.contains("`args` goes with `program`"), "{err}");
    }

    #[test]
    fn exec_refuses_neither_or_both_without_asking_the_guest() {
        for p in [
            json!({"vm": "v"}),
            json!({"vm": "v", "command": "ls", "program": "ls"}),
        ] {
            let err = exec_spec(&exec_params(p), no_guest)
                .unwrap_err()
                .to_string();
            assert!(err.contains("exactly one"), "{err}");
        }
    }

    #[test]
    fn exec_builds_command_and_program_specs_as_before() {
        let p = exec_params(json!({"vm": "v", "command": "ls -l"}));
        let spec = exec_spec(&p, || Ok(agent::GuestOs::Linux)).unwrap();
        assert_eq!(
            (spec.path.as_str(), spec.args),
            ("/bin/sh", vec!["-c".into(), "ls -l".into()])
        );

        let p = exec_params(json!({"vm": "v", "command": "ls", "args": []}));
        assert!(exec_spec(&p, || Ok(agent::GuestOs::Linux)).is_ok());

        let p = exec_params(json!({"vm": "v", "program": "ls", "args": ["-l", "/"]}));
        let spec = exec_spec(&p, no_guest).unwrap();
        assert_eq!(
            (spec.path.as_str(), spec.args),
            ("ls", vec!["-l".into(), "/".into()])
        );
    }

    #[test]
    fn exec_refuses_text_the_windows_agent_cannot_pass() {
        let windows = || Ok(agent::GuestOs::Windows);
        for p in [
            json!({"vm": "v", "program": "C:\\été\\x.exe"}),
            json!({"vm": "v", "program": "cmd.exe", "args": ["/c", "echo", "été"]}),
        ] {
            let err = exec_spec(&exec_params(p), windows).unwrap_err().to_string();
            assert!(err.contains("not ASCII; use `command`"), "{err}");
        }
        for p in [
            json!({"vm": "v", "program": "cmd.exe", "env": ["X=été"]}),
            json!({"vm": "v", "command": "$env:X", "env": ["X=été"]}),
        ] {
            let err = exec_spec(&exec_params(p), windows).unwrap_err().to_string();
            assert!(err.contains("`env` entry that is not ASCII"), "{err}");
        }
    }

    #[test]
    fn exec_passes_non_ascii_text_elsewhere() {
        let linux = || Ok(agent::GuestOs::Linux);
        let p =
            exec_params(json!({"vm": "v", "program": "echo", "args": ["été"], "env": ["X=été"]}));
        let spec = exec_spec(&p, linux).unwrap();
        assert_eq!(
            (spec.path.as_str(), spec.args),
            ("echo", vec!["été".into()])
        );

        let p = exec_params(json!({"vm": "v", "command": "echo été"}));
        assert!(exec_spec(&p, || Ok(agent::GuestOs::Windows)).is_ok());
    }

    #[test]
    fn exec_asks_nothing_for_an_ascii_program() {
        let p =
            exec_params(json!({"vm": "v", "program": "cmd.exe", "args": ["/c"], "env": ["X=1"]}));
        assert!(exec_spec(&p, no_guest).is_ok());
    }

    /// An event log holding one outside crash of `uuid`, under `preserve`.
    fn crashed_log(uuid: &str) -> Events {
        let events = Events::new(16);
        events.append(crate::events::Raw {
            uuid: uuid.into(),
            name: "t-a".into(),
            source: crate::events::Source::Lifecycle {
                event: virt::sys::VIR_DOMAIN_EVENT_CRASHED as i32,
                detail: virt::sys::VIR_DOMAIN_EVENT_CRASHED_PANICKED as i32,
            },
            time: 1_800_000_000,
        });
        events
    }

    fn texts(result: &CallToolResult) -> Vec<String> {
        result
            .content
            .iter()
            .map(|c| c.as_text().unwrap().text.clone())
            .collect()
    }

    #[test]
    fn a_notice_is_its_own_block_after_the_result_and_comes_once() {
        let events = crashed_log("u");
        let mut result = CallToolResult::success(vec![json_block(&json!({"a": 1})).unwrap()]);
        let notice = take_notice(&events, "t-a", || Ok(("u".into(), true)));
        append_notice(&mut result, notice);
        let blocks = texts(&result);
        assert_eq!(blocks.len(), 2);
        assert!(serde_json::from_str::<Value>(&blocks[0]).is_ok());
        assert!(
            blocks[1].starts_with("VM 't-a' crashed (panicked) at")
                && blocks[1].contains("holds its memory until stop_vm with force: true")
                && blocks[1].ends_with("see vm_events since 0"),
            "{}",
            blocks[1]
        );
        assert_eq!(take_notice(&events, "t-a", || Ok(("u".into(), true))), None);
    }

    #[test]
    fn an_error_keeps_its_error_and_gains_the_notice_after_it() {
        let events = crashed_log("u");
        let mut result = CallToolResult::error(vec![ContentBlock::text("VM 't-a' has crashed")]);
        append_notice(
            &mut result,
            take_notice(&events, "t-a", || Ok(("u".into(), false))),
        );
        assert_eq!(result.is_error, Some(true));
        let blocks = texts(&result);
        assert_eq!(blocks[0], "VM 't-a' has crashed");
        // Stopped since, so it no longer holds its memory.
        assert!(!blocks[1].contains("holds its memory"), "{}", blocks[1]);
    }

    #[test]
    fn a_hidden_vm_gets_no_notice_and_keeps_its_records_unannounced() {
        let events = crashed_log("u");
        let hidden = || anyhow::bail!("VM 't-a' is not in allowed_vms");
        assert_eq!(take_notice(&events, "t-a", hidden), None);
        assert_eq!(events.take_notices("u").1.len(), 1);
    }

    #[test]
    fn two_concurrent_calls_carry_the_notice_once_between_them() {
        let events = Arc::new(crashed_log("u"));
        let notices: Vec<Option<String>> = (0..2)
            .map(|_| {
                let events = events.clone();
                std::thread::spawn(move || take_notice(&events, "t-a", || Ok(("u".into(), true))))
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect();
        assert_eq!(notices.iter().filter(|n| n.is_some()).count(), 1);
    }

    #[test]
    fn every_tool_states_its_hints() {
        let tools = VirtServer::tool_router().list_all();
        assert_eq!(tools.len(), 49);
        let read_only_mode = hidden_tools(
            &toml::from_str(
                r#"
                read_only = true
                power_vms = ["*"]
                host_share_dirs = ["/srv"]
                host_pull_dirs = ["/pull"]
                [manage]
                create = true
                delete = true
                reconfigure = true
                snapshots = true
                [manage.templates.debian]
                volume = "tpl.qcow2"
                "#,
            )
            .unwrap(),
        );
        for tool in &tools {
            let name = tool.name.as_ref();
            let a = tool
                .annotations
                .as_ref()
                .unwrap_or_else(|| panic!("{name} has no annotations"));
            let (Some(read_only), Some(destructive), Some(_)) =
                (a.read_only_hint, a.destructive_hint, a.idempotent_hint)
            else {
                panic!("{name} leaves a hint unset: {a:?}");
            };
            assert!(
                !(read_only && destructive),
                "{name} is read-only and destructive"
            );
            // Read-only mode also hides some reads, such as describe_vm, with their feature; it must hide every
            // tool that changes something, apart from attaching to and detaching from the console, and wait_for,
            // whose command condition read-only mode refuses.
            if !read_only && !["console_open", "console_close", "wait_for"].contains(&name) {
                assert!(
                    read_only_mode.contains(&name),
                    "{name} changes something but read_only mode shows it"
                );
            }
        }
        // A read-only hint lets a client run the tool without asking, so the list is fixed here: adding a tool to
        // it is a deliberate change, made after checking that no argument lets the tool change anything.
        let mut read_only: Vec<&str> = tools
            .iter()
            .filter(|t| t.annotations.as_ref().unwrap().read_only_hint == Some(true))
            .map(|t| t.name.as_ref())
            .collect();
        read_only.sort_unstable();
        assert_eq!(
            read_only,
            [
                "console_read",
                "describe_vm",
                "guest_info",
                "job_list",
                "job_read",
                "list_dir",
                "list_isos",
                "list_templates",
                "list_vms",
                "read_file",
                "screenshot",
                "snapshot_list",
                "stat_path",
                "vm_addresses",
                "vm_events",
                "vm_stats",
            ]
        );
        // Read-only mode keeps the diagnostics.
        assert!(!read_only_mode.contains(&"vm_events"));
        assert!(!read_only_mode.contains(&"vm_stats"));
        // Input to the guest can run anything, such as `rm -rf /`; so can wait_for's command condition.
        for name in [
            "exec",
            "job_start",
            "console_write",
            "send_keys",
            "type_text",
            "mouse",
            "wait_for",
        ] {
            let tool = tools.iter().find(|t| t.name == name).unwrap();
            let a = tool.annotations.as_ref().unwrap();
            assert_eq!(a.destructive_hint, Some(true), "{name}");
        }
    }

    #[test]
    fn read_only_hides_job_start_and_stop_but_not_reads_or_waits() {
        let read_only = Config {
            read_only: true,
            ..Config::default()
        };
        let hidden = hidden_tools(&read_only);
        for tool in ["job_start", "job_stop", "exec", "console_write", "mouse"] {
            assert!(hidden.contains(&tool), "{tool} stays visible");
        }
        for tool in ["job_read", "job_list", "wait_for", "console_read"] {
            assert!(!hidden.contains(&tool), "{tool} is hidden");
        }
        let writable = hidden_tools(&Config::default());
        for tool in [
            "job_start",
            "job_stop",
            "job_read",
            "job_list",
            "wait_for",
            "mouse",
        ] {
            assert!(!writable.contains(&tool), "{tool} is hidden");
        }
    }

    #[test]
    fn read_only_mode_refuses_the_screenshot_attachment() {
        let read_only = Config {
            read_only: true,
            ..Config::default()
        };
        let err = attachment_wanted(&read_only, Some(true)).unwrap_err();
        assert!(
            err.to_string().contains("disabled in read-only mode"),
            "{err}"
        );
        assert!(!attachment_wanted(&read_only, Some(false)).unwrap());
        assert!(!attachment_wanted(&read_only, None).unwrap());
        assert!(attachment_wanted(&Config::default(), Some(true)).unwrap());
        assert!(!attachment_wanted(&Config::default(), None).unwrap());
    }

    #[test]
    fn a_cleanup_note_joins_every_failure_of_a_transfer_that_did_not_start() {
        let refusal = || -> Result<()> { Err(anyhow!("1 transfers are running")) };
        let spawn = || -> Result<()> { Err(anyhow!("could not start the transfer: no threads")) };
        for failure in [refusal(), spawn()] {
            let text = failure.as_ref().unwrap_err().to_string();
            let joined =
                with_undo_note(failure, Some("record 'tpl@t-a.meta' stays".into())).unwrap_err();
            let joined = format!("{joined:#}");
            assert!(
                joined.contains("record 'tpl@t-a.meta' stays") && joined.contains(&text),
                "{joined}"
            );
        }
        // Without a note the failure is as it was, and a success stays one.
        assert_eq!(
            format!("{:#}", with_undo_note(refusal(), None).unwrap_err()),
            "1 transfers are running"
        );
        assert_eq!(with_undo_note(Ok(7), None).unwrap(), 7);
    }

    #[test]
    fn wait_for_needs_a_vm_except_for_a_lone_transfer_done() {
        let schema = serde_json::to_value(schemars::schema_for!(WaitForParams)).unwrap();
        let required = schema["required"].as_array().unwrap();
        assert!(!required.contains(&json!("vm")), "{required:?}");
        assert!(required.contains(&json!("conditions")), "{required:?}");
        let lone = serde_json::from_value::<WaitForParams>(
            json!({ "conditions": [{ "kind": "transfer_done", "transfer": "abc" }] }),
        )
        .unwrap();
        assert_eq!(lone.vm, None);
        let err = required_vm(None).unwrap_err().to_string();
        assert!(
            err.contains("vm is required") && err.contains("transfer_done"),
            "{err}"
        );
        assert_eq!(required_vm(Some("a")).unwrap(), "a");
    }

    #[test]
    fn wait_for_advertises_the_screen_fields() {
        let schema = serde_json::to_value(schemars::schema_for!(WaitForParams)).unwrap();
        assert_eq!(
            schema["properties"]["screenshot"]["type"],
            json!(["boolean", "null"])
        );
        let text = schema.to_string();
        for field in [
            "screen_settled",
            "max_changed_pixels",
            "settle_secs",
            "region",
            "screen_text",
            "pattern",
        ] {
            assert!(text.contains(field), "{field} missing from {text}");
        }
    }

    #[test]
    fn mouse_requires_coordinates_with_their_image_size() {
        let schema = serde_json::to_value(schemars::schema_for!(mouse::MouseParams)).unwrap();
        let required = schema["required"].as_array().unwrap();
        for field in ["vm", "action", "x", "y", "image_width", "image_height"] {
            assert!(required.contains(&json!(field)), "{field} is optional");
        }
        assert_eq!(
            schema["$defs"]["Action"]["oneOf"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["const"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["move", "click", "double_click", "drag", "scroll"]
        );
    }

    #[test]
    fn create_vm_secure_boot_takes_booleans_and_words_and_advertises_them() {
        let base = |secure_boot: Option<Value>| {
            let mut params = json!({
                "name": "t-x", "os": "linux", "vcpus": 1, "memory_mib": 512, "disk_gib": 1
            });
            if let Some(v) = secure_boot {
                params["secure_boot"] = v;
            }
            serde_json::from_value::<CreateVmParams>(params)
        };
        assert_eq!(base(None).unwrap().secure_boot, SecureBoot::On);
        assert_eq!(
            base(Some(json!(false))).unwrap().secure_boot,
            SecureBoot::Off
        );
        assert_eq!(
            base(Some(json!("setup"))).unwrap().secure_boot,
            SecureBoot::Setup
        );
        for bad in [json!("yes"), json!(1), json!("Setup")] {
            assert!(base(Some(bad.clone())).is_err(), "{bad} was accepted");
        }
        let schema = serde_json::to_value(schemars::schema_for!(CreateVmParams)).unwrap();
        let text = schema["properties"]["secure_boot"].to_string() + &schema["$defs"].to_string();
        for offered in ["boolean", "off", "on", "setup"] {
            assert!(text.contains(offered), "{offered} missing from {text}");
        }
    }

    #[test]
    fn create_vm_extra_isos_defaults_to_none_and_takes_a_list_of_paths() {
        let base = |extra: Option<Value>| {
            let mut params = json!({
                "name": "t-x", "os": "linux", "vcpus": 1, "memory_mib": 512, "disk_gib": 1
            });
            if let Some(v) = extra {
                params["extra_isos"] = v;
            }
            serde_json::from_value::<CreateVmParams>(params)
        };
        assert!(base(None).unwrap().extra_isos.is_empty());
        assert_eq!(
            base(Some(json!(["/isos/a.iso", "/isos/b.iso"])))
                .unwrap()
                .extra_isos,
            ["/isos/a.iso", "/isos/b.iso"]
        );
        for bad in [json!("/isos/a.iso"), json!([1]), json!({"a": 1})] {
            assert!(base(Some(bad.clone())).is_err(), "{bad} was accepted");
        }
    }

    #[test]
    fn create_vm_takes_a_disk_size_or_an_image_and_a_bus() {
        let base = |extra: Value| {
            let mut params = json!({ "name": "t-x", "os": "linux", "vcpus": 1, "memory_mib": 512 });
            params
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value::<CreateVmParams>(params)
        };
        let sized = base(json!({ "disk_gib": 4 })).unwrap();
        assert_eq!(
            (sized.disk_gib, sized.disk_image.as_deref()),
            (Some(4), None)
        );
        assert_eq!(sized.disk_bus, DiskBus::Virtio);
        assert!(sized.format.is_none());
        let imaged =
            base(json!({ "disk_image": "/share/a.img", "format": "raw", "disk_bus": "sata" }))
                .unwrap();
        assert_eq!(imaged.disk_image.as_deref(), Some("/share/a.img"));
        assert_eq!(imaged.format, Some(ForcedFormat::Raw));
        assert_eq!(imaged.disk_bus, DiskBus::Sata);
        assert_eq!(
            base(json!({ "disk_gib": 4, "disk_bus": "usb" }))
                .unwrap()
                .disk_bus,
            DiskBus::Usb
        );
        for bad in [
            json!({ "disk_gib": 4, "disk_bus": "ide" }),
            json!({ "disk_gib": 4, "disk_bus": "SATA" }),
            json!({ "disk_image": "/share/a.img", "format": "qcow2" }),
            json!({ "disk_image": "/share/a.img", "format": "vmdk" }),
            json!({ "disk_gib": 4, "image": "/share/a.img" }),
        ] {
            assert!(base(bad.clone()).is_err(), "{bad} was accepted");
        }
        // Neither field is required by the schema: manage::disk_source refuses a call with both or neither.
        let schema = serde_json::to_value(schemars::schema_for!(CreateVmParams)).unwrap();
        let required = schema["required"].as_array().unwrap();
        for name in ["disk_gib", "disk_image", "format", "disk_bus"] {
            assert!(!required.iter().any(|r| r == name), "{name} is required");
        }
        assert_eq!(
            schema["properties"]["disk_image"]["type"],
            json!(["string", "null"])
        );
    }

    fn template_params(extra: Value) -> Result<TemplateCreateParams, serde_json::Error> {
        let mut params = json!({ "name": "t-img" });
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(params)
    }

    fn import_of(extra: Value) -> manage::NewTemplate {
        let mut params = json!({ "image": "/share/a.img", "os": "linux" });
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        match template_request(template_params(params).unwrap()).unwrap() {
            TemplateRequest::Import(request) => request,
            TemplateRequest::Capture(_) => panic!("an image is an import"),
        }
    }

    #[test]
    fn template_create_takes_an_image_and_the_hardware_a_template_records() {
        let plain = import_of(json!({}));
        assert_eq!(
            (plain.name.as_str(), plain.image.as_str()),
            ("t-img", "/share/a.img")
        );
        assert_eq!(plain.firmware, crate::config::Firmware::Uefi);
        assert_eq!(plain.secure_boot, SecureBoot::On);
        assert!(!plain.tpm && !plain.hibernate && !plain.forced_raw);
        assert!(plain.seed.is_none() && plain.memory_mib.is_none() && plain.vcpus.is_none());
        let full = import_of(json!({
            "format": "raw", "firmware": "bios", "secure_boot": "setup", "tpm": true, "memory_mib": 2048,
            "vcpus": 2, "seed": "none", "hibernate": true, "os": "windows"
        }));
        assert!(full.forced_raw);
        assert_eq!(full.firmware, crate::config::Firmware::Bios);
        assert_eq!(full.secure_boot, SecureBoot::Setup);
        assert_eq!(full.seed, Some(crate::config::Seed::None));
        assert!(full.os == crate::config::GuestOs::Windows && full.tpm && full.hibernate);
        for bad in [
            json!({ "format": "qcow2" }),
            json!({ "seed": "cloud" }),
            json!({ "firmware": "efi" }),
            json!({ "disk_bus": "sata" }),
        ] {
            let mut params = json!({ "image": "/a.img", "os": "linux" });
            params
                .as_object_mut()
                .unwrap()
                .extend(bad.as_object().unwrap().clone());
            assert!(template_params(params).is_err(), "{bad} was accepted");
        }
        // Only the name is required by the schema: the call says either `image` or `vm`, which `template_request` checks.
        let schema = serde_json::to_value(schemars::schema_for!(TemplateCreateParams)).unwrap();
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap())
            .collect();
        assert_eq!(required, ["name"]);
    }

    #[test]
    fn template_create_with_a_vm_captures_it_and_takes_only_the_name_and_the_seed() {
        let request = |extra: Value| template_request(template_params(extra).unwrap());
        let Ok(TemplateRequest::Capture(capture)) =
            request(json!({ "vm": "t-src", "seed": "none" }))
        else {
            panic!("a VM is a capture");
        };
        assert_eq!(
            (capture.vm.as_str(), capture.name.as_str(), capture.seed),
            ("t-src", "t-img", Some(crate::config::Seed::None))
        );
        let err = |extra: Value| format!("{:#}", request(extra).err().expect("a refusal"));
        // `vm` and `image` together, and neither, are refused.
        assert!(err(json!({ "vm": "t-src", "image": "/a.img" })).contains("not both"));
        assert!(err(json!({})).contains("`image`") && err(json!({})).contains("`vm`"));
        // Everything the VM already says is refused beside `vm`, and named.
        let refused = err(json!({
            "vm": "t-src", "os": "linux", "firmware": "uefi", "secure_boot": true, "tpm": false, "memory_mib": 512,
            "vcpus": 1, "hibernate": false, "format": "raw"
        }));
        for name in [
            "format",
            "os",
            "firmware",
            "secure_boot",
            "tpm",
            "memory_mib",
            "vcpus",
            "hibernate",
        ] {
            assert!(refused.contains(name), "{name}: {refused}");
        }
        for one in [
            json!({ "tpm": false }),
            json!({ "hibernate": true }),
            json!({ "os": "linux" }),
        ] {
            let mut p = json!({ "vm": "t-src" });
            p.as_object_mut()
                .unwrap()
                .extend(one.as_object().unwrap().clone());
            assert!(err(p).contains("leave out"), "{one}");
        }
        // An import still needs its OS.
        assert!(err(json!({ "image": "/a.img" })).contains("`os` is required"));
    }

    #[test]
    fn template_create_shows_only_with_the_agent_switch_and_create() {
        let config = |create: bool, switch: bool, read_only: bool| -> Config {
            let mut config: Config = toml::from_str(&format!(
                "read_only = {read_only}\n[manage]\ncreate = {create}\nagent_templates = {switch}\n"
            ))
            .unwrap_or_default();
            config.manage.create = create;
            config.manage.agent_templates = switch;
            config.manage.disk_pool = "pool".into();
            config.read_only = read_only;
            config
        };
        for (create, switch, read_only, shown) in [
            (true, true, false, true),
            (true, false, false, false),
            (false, true, false, false),
            (false, false, false, false),
            (true, true, true, false),
        ] {
            let hidden = hidden_tools(&config(create, switch, read_only));
            assert_eq!(
                !hidden.contains(&"template_create"),
                shown,
                "create {create}, switch {switch}, read_only {read_only}"
            );
        }
        // A config template alone does not offer it: only the switch lets agents make templates.
        let mut table = config(true, false, false);
        table.manage.templates.insert(
            "debian".into(),
            toml::from_str("volume = \"tpl.qcow2\"").unwrap(),
        );
        assert!(hidden_tools(&table).contains(&"template_create"));
    }

    #[test]
    fn template_delete_shows_only_with_the_agent_switch_and_delete() {
        let config = |delete: bool, switch: bool, read_only: bool| -> Config {
            let mut config: Config = toml::from_str(&format!(
                "read_only = {read_only}\n[manage]\ncreate = true\ndelete = {delete}\nagent_templates = {switch}\n"
            ))
            .unwrap_or_default();
            config.manage.create = true;
            config.manage.delete = delete;
            config.manage.agent_templates = switch;
            config.manage.disk_pool = "pool".into();
            config.read_only = read_only;
            config
        };
        for (delete, switch, read_only, shown) in [
            (true, true, false, true),
            (true, false, false, false),
            (false, true, false, false),
            (false, false, false, false),
            (true, true, true, false),
        ] {
            let config = config(delete, switch, read_only);
            let hidden = hidden_tools(&config);
            let case = format!("delete {delete}, switch {switch}, read_only {read_only}");
            assert_eq!(!hidden.contains(&"template_delete"), shown, "{case}");
            assert_eq!(templates::delete_offered(&config), shown, "{case}");
        }
        // A config template and delete do not offer it: only the switch lets agents make templates, and so delete them.
        let mut table = config(true, false, false);
        table.manage.templates.insert(
            "debian".into(),
            toml::from_str("volume = \"tpl.qcow2\"").unwrap(),
        );
        assert!(hidden_tools(&table).contains(&"template_delete"));
    }

    #[test]
    fn template_delete_takes_a_name_and_nothing_else_and_is_destructive() {
        let ok = serde_json::from_value::<TemplateDeleteParams>(json!({ "name": "t-x" })).unwrap();
        assert_eq!(ok.name, "t-x");
        for bad in [
            json!({}),
            json!({ "name": "t-x", "force": true }),
            json!({ "name": "t-x", "volume": "tpl@t-x.qcow2" }),
        ] {
            assert!(
                serde_json::from_value::<TemplateDeleteParams>(bad.clone()).is_err(),
                "{bad} was accepted"
            );
        }
        let tools = VirtServer::tool_router().list_all();
        let tool = tools.iter().find(|t| t.name == "template_delete").unwrap();
        let a = tool.annotations.as_ref().unwrap();
        assert_eq!(
            (a.read_only_hint, a.destructive_hint),
            (Some(false), Some(true))
        );
        assert_eq!(tool.input_schema["additionalProperties"], json!(false));
        let props = tool.input_schema["properties"].as_object().unwrap();
        assert_eq!(props.keys().collect::<Vec<_>>(), ["name"]);
    }

    #[test]
    fn the_descriptions_say_which_state_a_snapshot_copies_and_a_delete_keeps() {
        // A snapshot copies state only for a VM the server created, and a delete keeps every state file that is not the
        // VM's own `<vm>.vars` and `<vm>.tpm` in the pool, one in the pool included.
        let tools = VirtServer::tool_router().list_all();
        let description = |name: &str| {
            tools
                .iter()
                .find(|t| t.name == name)
                .and_then(|t| t.description.as_deref())
                .unwrap_or_else(|| panic!("no description for {name}"))
                .to_string()
        };
        let snapshot = description("snapshot_create");
        assert!(
            snapshot.contains("shut-off VM that the server created"),
            "{snapshot}"
        );
        let delete = description("delete_vm");
        assert!(
            delete.contains("that are not the VM's own <vm>.vars and <vm>.tpm in the pool"),
            "{delete}"
        );
        assert!(!delete.contains("outside the pool are left"), "{delete}");
    }

    #[test]
    fn the_instructions_name_template_delete_with_the_switch_and_delete() {
        let mut m = crate::config::Manage {
            create: true,
            agent_templates: true,
            ..Default::default()
        };
        assert!(!manage_instructions(&m).contains("template_delete"));
        m.delete = true;
        let text = manage_instructions(&m);
        assert!(
            text.contains("template_delete") && text.contains("backs onto"),
            "{text}"
        );
        m.agent_templates = false;
        assert!(!manage_instructions(&m).contains("template_delete"));
    }

    #[test]
    fn the_instructions_name_template_create_and_its_caps_with_the_switch() {
        let mut m = crate::config::Manage {
            create: true,
            ..Default::default()
        };
        assert!(!manage_instructions(&m).contains("template_create"));
        m.agent_templates = true;
        m.max_templates = 3;
        m.max_template_gib = 50;
        let text = manage_instructions(&m);
        assert!(
            text.contains("template_create")
                && text.contains("imports an image")
                && text.contains("with vm captures a VM")
                && text.contains("at most 3 templates")
                && text.contains("50 GiB")
                && text.contains("transfer_done"),
            "{text}"
        );
    }

    #[test]
    fn the_disk_image_description_names_the_cap_and_points_to_template_create() {
        let schema = serde_json::to_value(schemars::schema_for!(CreateVmParams)).unwrap();
        let text = schema["properties"]["disk_image"]["description"]
            .as_str()
            .unwrap();
        assert!(text.contains("limits.max_disk_image_gib"), "{text}");
        assert!(text.contains("larger image is refused"), "{text}");
        assert!(
            text.contains("qcow2 file longer than its virtual size"),
            "{text}"
        );
        // template_create is shown only with the agent switch, so the text says where it applies.
        assert!(
            text.contains("template_create") && text.contains("create_vm_from_template"),
            "{text}"
        );
    }

    #[test]
    fn create_vm_hibernate_defaults_to_off_and_takes_only_a_boolean() {
        let base = |hibernate: Option<Value>| {
            let mut params = json!({
                "name": "t-x", "os": "linux", "vcpus": 1, "memory_mib": 512, "disk_gib": 1
            });
            if let Some(v) = hibernate {
                params["hibernate"] = v;
            }
            serde_json::from_value::<CreateVmParams>(params)
        };
        assert!(!base(None).unwrap().hibernate);
        assert!(base(Some(json!(true))).unwrap().hibernate);
        for bad in [json!("yes"), json!(1), json!(null)] {
            assert!(base(Some(bad.clone())).is_err(), "{bad} was accepted");
        }
        let schema = serde_json::to_value(schemars::schema_for!(CreateVmParams)).unwrap();
        assert_eq!(schema["properties"]["hibernate"]["type"], "boolean");
    }

    #[test]
    fn create_vm_display_defaults_to_spice_and_takes_three_words() {
        let base = |display: Option<Value>| {
            let mut params = json!({
                "name": "t-x", "os": "linux", "vcpus": 1, "memory_mib": 512, "disk_gib": 1
            });
            if let Some(v) = display {
                params["display"] = v;
            }
            serde_json::from_value::<CreateVmParams>(params)
        };
        assert_eq!(base(None).unwrap().display, DisplayKind::Spice);
        for (word, kind) in [
            ("spice", DisplayKind::Spice),
            ("vnc", DisplayKind::Vnc),
            ("both", DisplayKind::Both),
        ] {
            assert_eq!(base(Some(json!(word))).unwrap().display, kind);
        }
        for bad in [json!("rdp"), json!("VNC"), json!(true), json!(null)] {
            assert!(base(Some(bad.clone())).is_err(), "{bad} was accepted");
        }
    }

    #[test]
    fn set_display_needs_a_vm_and_a_display_and_takes_nothing_else() {
        let parse = |params: Value| serde_json::from_value::<SetDisplayParams>(params);
        assert_eq!(
            parse(json!({ "vm": "t-x", "display": "both" }))
                .unwrap()
                .display,
            DisplayKind::Both
        );
        for bad in [
            json!({ "vm": "t-x" }),
            json!({ "display": "vnc" }),
            json!({ "vm": "t-x", "display": "rdp" }),
            json!({ "vm": "t-x", "display": "vnc", "password": "x" }),
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad} was accepted");
        }
        let tools = VirtServer::tool_router().list_all();
        let tool = tools.iter().find(|t| t.name == "set_display").unwrap();
        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&json!(false))
        );
        let a = tool.annotations.as_ref().unwrap();
        assert_eq!(a.read_only_hint, Some(false));
        assert_eq!(a.idempotent_hint, Some(true));
    }

    #[test]
    fn set_display_follows_the_reconfigure_switch_and_read_only_mode() {
        let mut config = Config::default();
        assert!(hidden_tools(&config).contains(&"set_display"));
        config.manage.reconfigure = true;
        assert!(!hidden_tools(&config).contains(&"set_display"));
        config.read_only = true;
        assert!(hidden_tools(&config).contains(&"set_display"));
    }

    #[test]
    fn no_tool_parameter_takes_a_tpm_path_or_a_volume_name_for_tpm_state() {
        // The server builds the TPM state's path, in the pool next to the disk volume. The only TPM parameter is
        // the boolean `tpm` of create_vm and, optional, of create_vm_from_template and template_create, and the
        // optional boolean `keep_tpm` of reset_vm. No parameter of any tool names a `.tpm` file.
        let tools = VirtServer::tool_router().list_all();
        let mut tpm_parameters = Vec::new();
        for tool in &tools {
            let Some(properties) = tool
                .input_schema
                .get("properties")
                .and_then(Value::as_object)
            else {
                continue;
            };
            for (name, property) in properties {
                let text = format!(
                    "{name} {}",
                    property
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                );
                if name.to_lowercase().contains("tpm") {
                    tpm_parameters.push((
                        tool.name.to_string(),
                        name.clone(),
                        property["type"].clone(),
                    ));
                } else {
                    assert!(
                        !text.to_lowercase().contains(".tpm"),
                        "{} parameter {name} takes a TPM file: {text}",
                        tool.name
                    );
                }
            }
        }
        tpm_parameters.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            tpm_parameters,
            [
                ("create_vm".into(), "tpm".into(), json!("boolean")),
                (
                    "create_vm_from_template".into(),
                    "tpm".into(),
                    json!(["boolean", "null"])
                ),
                (
                    "reset_vm".into(),
                    "keep_tpm".into(),
                    json!(["boolean", "null"])
                ),
                (
                    "template_create".into(),
                    "tpm".into(),
                    json!(["boolean", "null"])
                ),
            ]
        );
    }

    #[test]
    fn snapshot_revert_takes_abandon_and_nothing_else_besides_the_vm_and_the_snapshot() {
        let params = |value: Value| serde_json::from_value::<SnapshotRevertParams>(value);
        assert_eq!(
            params(json!({ "vm": "a", "snapshot": "s1" }))
                .unwrap()
                .abandon,
            None
        );
        assert_eq!(
            params(json!({ "vm": "a", "snapshot": "s1", "abandon": true }))
                .unwrap()
                .abandon,
            Some(true)
        );
        assert!(params(json!({ "vm": "a", "snapshot": "s1", "abandon": "yes" })).is_err());
        let err = params(json!({ "vm": "a", "snapshot": "s1", "force": true }))
            .err()
            .unwrap();
        assert!(err.to_string().contains("unknown field `force`"), "{err}");
        // `snapshot_delete` takes no `abandon`.
        assert!(
            serde_json::from_value::<SnapshotParams>(
                json!({ "vm": "a", "snapshot": "s1", "abandon": true })
            )
            .is_err()
        );
    }

    #[test]
    fn every_tool_with_parameters_refuses_unknown_ones() {
        let tools = VirtServer::tool_router().list_all();
        let mut checked = 0;
        for tool in &tools {
            let schema = &tool.input_schema;
            if schema.get("properties").is_none_or(|p| p == &json!({})) {
                continue;
            }
            assert_eq!(
                schema.get("additionalProperties"),
                Some(&json!(false)),
                "{} accepts unknown arguments",
                tool.name
            );
            checked += 1;
        }
        assert!(
            checked > 30,
            "only {checked} of {} tools checked",
            tools.len()
        );

        let err = serde_json::from_value::<ScreenshotParams>(json!({ "vm": "a", "width": 10 }))
            .err()
            .unwrap();
        assert!(err.to_string().contains("unknown field `width`"), "{err}");

        // console_read reads the current run unless told otherwise, and refuses any other run name.
        let read = |extra: Value| {
            let mut params = json!({ "vm": "a" });
            params
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value::<ConsoleReadParams>(params)
        };
        assert_eq!(read(json!({})).unwrap().run, Run::Current);
        assert_eq!(
            read(json!({ "run": "previous" })).unwrap().run,
            Run::Previous
        );
        assert!(read(json!({ "run": "older" })).is_err());

        // A field-less condition is a struct variant, because serde ignores extra fields on a unit variant.
        let agent = |extra: Value| {
            let mut condition = json!({ "kind": "agent" });
            condition
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value::<WaitForParams>(json!({ "vm": "a", "conditions": [condition] }))
        };
        assert!(agent(json!({})).is_ok());
        let err = agent(json!({ "timeout_secs": 5 })).err().unwrap();
        assert!(
            err.to_string().contains("unknown field `timeout_secs`"),
            "{err}"
        );
    }

    #[test]
    fn read_only_hides_management_tools_even_when_enabled() {
        let mut config: Config = toml::from_str(
            r#"
            [manage]
            create = true
            delete = true
            reconfigure = true
            snapshots = true
            [manage.templates.debian]
            volume = "tpl.qcow2"
            "#,
        )
        .unwrap();
        let managed = [
            "create_vm",
            "create_vm_from_template",
            "reset_vm",
            "delete_vm",
            "configure_vm",
            "set_display",
            "snapshot_create",
            "snapshot_revert",
        ];
        let writable = hidden_tools(&config);
        for tool in managed {
            assert!(!writable.contains(&tool), "{tool} is hidden");
        }
        config.read_only = true;
        let hidden = hidden_tools(&config);
        for tool in managed {
            assert!(hidden.contains(&tool), "{tool} stays visible");
        }
    }

    #[test]
    fn template_tools_follow_a_template_source_create_and_delete() {
        const TEMPLATE_TOOLS: [&str; 2] = ["list_templates", "create_vm_from_template"];
        let config = |create: bool, delete: bool, source: &str, read_only: bool| -> Config {
            let mut config: Config = toml::from_str(&format!(
                "read_only = {read_only}\n[manage]\ncreate = {create}\ndelete = {delete}\n{source}"
            ))
            .unwrap();
            config.manage.disk_pool = "pool".into();
            config
        };
        let table = "[manage.templates.debian]\nvolume = \"tpl.qcow2\"\n";
        let switch = "agent_templates = true\n";
        // (create, delete, source, tools of the template group shown, reset_vm shown)
        for (create, delete, source, templates, reset) in [
            (true, true, table, true, true),
            (true, false, table, true, false),
            (true, true, switch, true, true),
            (true, false, switch, true, false),
            (true, true, "", false, false),
            (false, true, table, false, false),
            (false, false, table, false, false),
        ] {
            let hidden = hidden_tools(&config(create, delete, source, false));
            let case = format!("create {create}, delete {delete}, source {source:?}");
            for tool in TEMPLATE_TOOLS {
                assert_eq!(!hidden.contains(&tool), templates, "{tool}: {case}");
            }
            assert_eq!(!hidden.contains(&"reset_vm"), reset, "reset_vm: {case}");
            if !source.is_empty() {
                // Read-only mode hides every tool a source shows.
                let hidden = hidden_tools(&config(create, delete, source, true));
                for tool in TEMPLATE_TOOLS.into_iter().chain(["reset_vm"]) {
                    assert!(hidden.contains(&tool), "{tool} read-only: {case}");
                }
            }
        }
    }

    #[test]
    fn instructions_offer_templates_when_a_source_exists() {
        let mut m = crate::config::Manage {
            create: true,
            delete: true,
            ..Default::default()
        };
        assert!(!manage_instructions(&m).contains("list_templates"));
        m.agent_templates = true;
        let text = manage_instructions(&m);
        assert!(
            text.contains("list_templates") && text.contains("reset_vm"),
            "{text}"
        );
        assert!(
            text.contains("memory, vCPUs, TPM and hibernation"),
            "{text}"
        );
    }

    #[test]
    fn copy_from_vm_shows_only_with_pull_directories() {
        assert!(hidden_tools(&Config::default()).contains(&"copy_from_vm"));
        let pulls = Config {
            host_pull_dirs: vec!["/pull".into()],
            ..Config::default()
        };
        assert!(!hidden_tools(&pulls).contains(&"copy_from_vm"));
    }
}
