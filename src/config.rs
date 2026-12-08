use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::consolelog::LogTarget;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Contents of the TOML configuration file. Every field is optional; CLI flags
/// override what is read from here.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// libvirt connection URI.
    pub uri: String,
    /// Names of the VMs the AI may access. `"*"` allows every VM.
    /// An empty list means no VM is accessible.
    pub allowed_vms: Vec<String>,
    /// VMs the AI may start and stop. They must also be in `allowed_vms`;
    /// `"*"` means every allowed VM. Empty by default.
    pub power_vms: Vec<String>,
    /// Host directories whose files `copy_to_vm` may copy into a guest.
    /// Empty by default, which disables the tool.
    pub host_share_dirs: Vec<PathBuf>,
    /// Also lets `copy_to_vm` read from the directory the server was started in.
    /// Claude Code starts stdio servers in the session's project directory.
    pub share_project_dir: bool,
    /// Host directories that pulls from a guest may write into. Empty by default, which hides the pull tools. A
    /// pull directory may not overlap a share directory, an ISO directory or a storage pool.
    pub host_pull_dirs: Vec<PathBuf>,
    /// Disables command execution, file writes, console input, keyboard input,
    /// screenshots and guest info queries.
    pub read_only: bool,
    pub limits: Limits,
    pub http: Http,
    pub manage: Manage,
    pub display: DisplayOptions,
}

/// Graphical display settings.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DisplayOptions {
    /// Absolute directory holding the `ocrs` models that `scripts/fetch-ocr-models.sh` downloads. Unset turns
    /// screen text recognition off, unless `VIRTMANAGER_OCR_DOWNLOAD=1` points it at the download directory after
    /// validation; set, the directory and both model files must exist.
    pub ocr_models: Option<PathBuf>,
}

/// File name of the `ocrs` text detection model in `display.ocr_models`.
pub const OCR_DETECTION_MODEL: &str = "text-detection.onnx";
/// File name of the `ocrs` text recognition model in `display.ocr_models`.
pub const OCR_RECOGNITION_MODEL: &str = "text-recognition.onnx";

/// VM management (create, delete, reconfigure, snapshots). Everything is off by default.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Manage {
    /// Allows `create_vm`.
    pub create: bool,
    /// Allows `delete_vm`.
    pub delete: bool,
    /// Allows changing vCPUs, memory, disks, CD-ROM media and network interfaces.
    pub reconfigure: bool,
    /// Allows creating, listing, reverting and deleting snapshots.
    pub snapshots: bool,
    /// Existing VMs (also in `allowed_vms`) the enabled operations may act on, in
    /// addition to the VMs this server created. `"*"` means every allowed VM.
    pub manage_vms: Vec<String>,
    /// libvirt storage pool where new disk images are created. Required for `create`.
    pub disk_pool: String,
    /// Host directories install / driver ISOs may be used from.
    pub iso_dirs: Vec<PathBuf>,
    /// libvirt networks VMs may be connected to.
    pub networks: Vec<String>,
    /// Max number of VMs created by this server that may exist at once.
    pub max_vms: u32,
    pub max_vcpus: u32,
    pub max_memory_mib: u64,
    /// Max memory of every VM created by this server that runs at once, checked whenever one starts. Unset means no
    /// cap beyond `max_vms` times `max_memory_mib`.
    pub max_total_memory_mib: Option<u64>,
    /// Max size of a single disk.
    pub max_disk_gib: u64,
    /// Longest lifetime an agent may give a VM made from a template.
    pub max_lifetime_minutes: u32,
    /// Templates VMs can be made from, by name. Empty hides the template tools, unless `agent_templates` is on.
    pub templates: BTreeMap<String, Template>,
    /// Shows the template tools and runs the expiry sweep even when no template is configured, so agents can make
    /// and use templates of their own. Needs `create`.
    pub agent_templates: bool,
    /// Most agent-made templates the disk pool may hold at once, finished or not, whether captured or imported.
    /// Checked before a capture or an import, which a full pool refuses with the numbers. Needs `agent_templates`.
    pub max_templates: u32,
    /// Most GiB the agent-made templates may occupy together, counting the space allocated on disk, not the disks'
    /// virtual sizes, so that a mostly empty 80 GiB disk costs what it holds. Checked before a capture or an import.
    pub max_template_gib: u64,
    /// Crash action written into every VM the server creates.
    pub on_crash: OnCrash,
}

/// A template volume that disposable VMs get a thin overlay on.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Template {
    /// qcow2 or raw volume in `manage.disk_pool`. VMs made from it use it as their backing file.
    pub volume: String,
    #[serde(default)]
    pub os: GuestOs,
    #[serde(default)]
    pub firmware: Firmware,
    /// UEFI only. `"off"` (or false) turns Secure Boot off, for a template whose boot loader is not signed; `"setup"`
    /// has Secure Boot firmware with no keys enrolled.
    #[serde(default)]
    pub secure_boot: SecureBoot,
    #[serde(default)]
    pub description: String,
    /// Whether a new VM gets a NoCloud seed disk. Without it, a Linux template uses `"nocloud"` and a Windows one
    /// `"none"`. With `"none"` a VM keeps the template's hostname and identity, and `user_data` is refused.
    pub seed: Option<Seed>,
    /// cloud-config file put into each new VM's seed. It must start with a `#cloud-config` line.
    pub user_data: Option<PathBuf>,
    /// Memory of a new VM, at least 256 MiB. Without it, a VM gets the default. A value above `manage.max_memory_mib`
    /// refuses the create and names the limit.
    pub memory_mib: Option<u64>,
    /// vCPUs of a new VM. Without it, a VM gets the default. A value above `manage.max_vcpus` refuses the create and
    /// names the limit.
    pub vcpus: Option<u32>,
    /// Gives a new VM an emulated TPM 2.0, which a Windows 11 template needs.
    #[serde(default)]
    pub tpm: bool,
    /// Lets a new VM hibernate, as `hibernate` does for `create_vm`.
    #[serde(default)]
    pub hibernate: bool,
}

impl Template {
    /// The seed choice, with the default of the template's operating system when the config sets none.
    pub fn seed(&self) -> Seed {
        self.seed.unwrap_or(match self.os {
            GuestOs::Linux => Seed::Nocloud,
            GuestOs::Windows => Seed::None,
        })
    }
}

/// Whether VMs made from a template get a NoCloud seed disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Seed {
    /// A seed disk gives the VM its own identity and the template's user data.
    Nocloud,
    /// No seed disk: the VM keeps the template's hostname and identity.
    None,
}

impl Seed {
    /// The word an operator writes for this choice.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nocloud => "nocloud",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GuestOs {
    #[default]
    Linux,
    Windows,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Firmware {
    #[default]
    Bios,
    Uefi,
}

/// How a VM's UEFI firmware treats Secure Boot. Read from a boolean, where true is `On` and false is `Off`, or from
/// one of the words `"off"`, `"on"` and `"setup"`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SecureBoot {
    /// Secure Boot and the enrolled keys are both off.
    Off,
    /// Secure Boot with Microsoft's keys enrolled, which refuses an unsigned boot loader.
    #[default]
    On,
    /// Secure Boot firmware with no keys enrolled, so the guest can enrol its own.
    Setup,
}

impl SecureBoot {
    /// The word an agent or an operator writes for this mode.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::Setup => "setup",
        }
    }

    /// The mode a word from `as_str` names, or `None` for any other text.
    pub fn from_word(word: &str) -> Option<Self> {
        match word {
            "off" => Some(Self::Off),
            "on" => Some(Self::On),
            "setup" => Some(Self::Setup),
            _ => None,
        }
    }
}

impl Serialize for SecureBoot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SecureBoot {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = SecureBoot;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("true, false, \"off\", \"on\" or \"setup\"")
            }

            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<SecureBoot, E> {
                Ok(if v { SecureBoot::On } else { SecureBoot::Off })
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<SecureBoot, E> {
                match v {
                    "off" => Ok(SecureBoot::Off),
                    "on" => Ok(SecureBoot::On),
                    "setup" => Ok(SecureBoot::Setup),
                    _ => Err(E::invalid_value(serde::de::Unexpected::Str(v), &self)),
                }
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

impl schemars::JsonSchema for SecureBoot {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SecureBoot".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "description": "UEFI only. true or \"on\" (the default): Secure Boot with Microsoft's keys enrolled, which \
                refuses an unsigned boot loader. false or \"off\": no Secure Boot, for installers that are not signed. \
                \"setup\": Secure Boot firmware with no keys enrolled, for a guest that enrols its own.",
            "oneOf": [
                { "type": "boolean" },
                { "type": "string", "enum": ["off", "on", "setup"] }
            ]
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Default wall-clock limit for `exec` (overridable per call).
    pub exec_timeout_secs: u64,
    /// Max bytes returned per stream (stdout / stderr) by `exec` (overridable per call).
    pub max_output_bytes: usize,
    /// Max bytes returned by `read_file` (overridable per call).
    pub max_file_read_bytes: usize,
    /// Timeout for a single guest agent request.
    pub agent_timeout_secs: i32,
    /// Size of the per-VM serial console scrollback buffer.
    pub console_buffer_bytes: usize,
    /// Most bytes of console output one log file in the first pull directory holds.
    pub console_log_bytes: u64,
    /// Longest a waiting call may block: `wait_for`, and a paced `console_write`. Several MCP clients cut tool
    /// calls off at 60 s, so the default stays below that.
    pub max_wait_secs: u64,
    /// Most file bytes one pull from a guest may write on the host.
    pub max_pull_bytes: u64,
    /// Most entries one directory pull from a guest may hold.
    pub max_pull_entries: u64,
    /// Most copies one server process runs at once.
    pub max_transfers: usize,
    /// Most events the server keeps for each VM; older ones are dropped and counted.
    pub max_events: usize,
    /// Most GiB of data a `create_vm` `disk_image` upload may carry. The upload runs inside the call, so the cap keeps
    /// it inside a client's call timeout at disk speed; a larger image is refused, with the advice to import it with
    /// `template_create` where `manage.agent_templates` is on.
    pub max_disk_image_gib: u64,
}

/// What libvirt does with a VM the server created when its guest crashes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnCrash {
    /// Keep the crashed VM stopped in place, holding its memory, until it is stopped with `force`.
    #[default]
    Preserve,
    /// Stop the VM and free its memory.
    Destroy,
}

impl OnCrash {
    /// The value of the domain's `<on_crash>` element.
    pub fn as_xml(self) -> &'static str {
        match self {
            Self::Preserve => "preserve",
            Self::Destroy => "destroy",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Http {
    /// Address to listen on in HTTP mode.
    pub bind: String,
    /// Bearer token required in HTTP mode. Can also come from the
    /// `VIRTMANAGER_MCP_TOKEN` environment variable.
    pub token: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            uri: "qemu:///system".into(),
            allowed_vms: Vec::new(),
            power_vms: Vec::new(),
            host_share_dirs: Vec::new(),
            share_project_dir: false,
            host_pull_dirs: Vec::new(),
            read_only: false,
            limits: Limits::default(),
            http: Http::default(),
            manage: Manage::default(),
            display: DisplayOptions::default(),
        }
    }
}

impl Default for Manage {
    fn default() -> Self {
        Self {
            create: false,
            delete: false,
            reconfigure: false,
            snapshots: false,
            manage_vms: Vec::new(),
            disk_pool: String::new(),
            iso_dirs: Vec::new(),
            networks: Vec::new(),
            max_vms: 2,
            max_vcpus: 2,
            max_memory_mib: 4096,
            max_total_memory_mib: None,
            max_disk_gib: 32,
            max_lifetime_minutes: 1440,
            templates: BTreeMap::new(),
            agent_templates: false,
            max_templates: 4,
            max_template_gib: 100,
            on_crash: OnCrash::default(),
        }
    }
}

impl Manage {
    /// Whether any management operation is enabled.
    pub fn enabled(&self) -> bool {
        self.create || self.delete || self.reconfigure || self.snapshots
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            exec_timeout_secs: 60,
            max_output_bytes: 1024 * 1024,
            max_file_read_bytes: 10 * 1024 * 1024,
            agent_timeout_secs: 10,
            console_buffer_bytes: 256 * 1024,
            console_log_bytes: 64 << 20,
            max_wait_secs: 50,
            max_pull_bytes: 1 << 30,
            max_pull_entries: 100_000,
            max_transfers: 4,
            max_events: 256,
            max_disk_image_gib: 8,
        }
    }
}

impl Default for Http {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:8765".into(),
            token: None,
        }
    }
}

impl Config {
    /// Where console logs go: the first pull directory, or nowhere when none is configured or in read-only mode,
    /// which promises no change on the host.
    pub fn console_log(&self) -> Option<LogTarget> {
        if self.read_only {
            return None;
        }
        self.host_pull_dirs.first().map(|dir| LogTarget {
            dir: dir.clone(),
            max_bytes: self.limits.console_log_bytes,
        })
    }

    pub fn default_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(base.join("virtmanager-mcp").join("config.toml"))
    }

    /// Loads `path`. A missing file is only an error when the path was given explicitly.
    pub fn load(path: &Path, explicit: bool) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text)
                .with_context(|| format!("invalid config file {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !explicit => {
                tracing::warn!("config file {} not found, using defaults", path.display());
                Ok(Self::default())
            }
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    /// Checks limits, resolves `host_share_dirs` to canonical paths and, with
    /// `share_project_dir`, adds the working directory to them.
    pub fn validate(&mut self) -> Result<()> {
        if self.limits.agent_timeout_secs <= 0 {
            bail!("limits.agent_timeout_secs must be positive");
        }
        if self.limits.console_buffer_bytes == 0 {
            bail!("limits.console_buffer_bytes must be positive");
        }
        if self.limits.console_log_bytes == 0 {
            bail!("limits.console_log_bytes must be positive");
        }
        if self.limits.max_transfers == 0 {
            bail!("limits.max_transfers must be positive");
        }
        if self.limits.max_pull_entries == 0 {
            bail!("limits.max_pull_entries must be positive");
        }
        if self.limits.max_pull_bytes == 0 {
            bail!("limits.max_pull_bytes must be positive");
        }
        if self.limits.max_wait_secs == 0 {
            bail!("limits.max_wait_secs must be positive");
        }
        if self.limits.max_disk_image_gib == 0 {
            bail!("limits.max_disk_image_gib must be positive");
        }
        canonicalize_dirs(&mut self.host_share_dirs, "host_share_dirs")?;
        canonicalize_dirs(&mut self.manage.iso_dirs, "manage.iso_dirs")?;
        if let Some(dir) = &mut self.display.ocr_models {
            *dir = ocr_models_dir(dir)?;
        }
        let m = &self.manage;
        if m.create && m.disk_pool.is_empty() {
            bail!("manage.create needs manage.disk_pool");
        }
        if m.agent_templates && !m.create {
            bail!("manage.agent_templates needs manage.create");
        }
        if m.max_vcpus == 0 || m.max_memory_mib == 0 || m.max_disk_gib == 0 {
            bail!("manage.max_vcpus, max_memory_mib and max_disk_gib must be positive");
        }
        if m.max_lifetime_minutes == 0 {
            bail!("manage.max_lifetime_minutes must be positive");
        }
        if m.max_templates == 0 {
            bail!("manage.max_templates must be positive");
        }
        if m.max_template_gib == 0 {
            bail!("manage.max_template_gib must be positive");
        }
        if m.max_total_memory_mib.is_some_and(|mib| mib < 256) {
            bail!("manage.max_total_memory_mib must be at least 256, the smallest VM");
        }
        if self.limits.max_events == 0 {
            bail!("limits.max_events must be positive");
        }
        for (name, t) in &m.templates {
            if !is_hostname(name) {
                bail!(
                    "manage.templates.{name}: a template name uses lowercase letters, digits and \
                     hyphens, starts with a letter and has at most 63 characters"
                );
            }
            if t.volume.is_empty() || t.volume.contains('/') || t.volume.starts_with('.') {
                bail!(
                    "manage.templates.{name}.volume must name a volume in manage.disk_pool, not a path"
                );
            }
            if t.user_data.is_some() && t.seed() == Seed::None {
                bail!(
                    "manage.templates.{name}.user_data needs a seed disk, and this template has seed = \"none\"; \
                     remove user_data, or set seed = \"nocloud\""
                );
            }
            if t.vcpus == Some(0) {
                bail!("manage.templates.{name}.vcpus must be positive");
            }
            if t.memory_mib.is_some_and(|mib| mib < 256) {
                bail!("manage.templates.{name}.memory_mib must be at least 256, the smallest VM");
            }
            if t.firmware == Firmware::Bios && t.secure_boot != SecureBoot::On {
                bail!(
                    "manage.templates.{name}: secure_boot \"off\" and \"setup\" need firmware = \"uefi\""
                );
            }
        }
        if self.share_project_dir {
            let cwd = std::env::current_dir()?.canonicalize()?;
            let home = std::env::var_os("HOME").and_then(|h| PathBuf::from(h).canonicalize().ok());
            match project_dir(cwd, home.as_deref()) {
                Ok(dir) => self.host_share_dirs.push(dir),
                Err(e) => tracing::warn!("share_project_dir: {e:#}"),
            }
        }
        canonicalize_dirs(&mut self.host_pull_dirs, "host_pull_dirs")?;
        refuse_overlaps(
            &self.host_pull_dirs,
            &[
                (
                    "host_share_dirs (or the shared project directory)",
                    &self.host_share_dirs,
                ),
                ("manage.iso_dirs", &self.manage.iso_dirs),
            ],
        )?;
        Ok(())
    }

    pub fn is_allowed(&self, vm: &str) -> bool {
        self.allowed_vms.iter().any(|a| a == "*" || a == vm)
    }

    pub fn can_power(&self, vm: &str) -> bool {
        self.is_allowed(vm) && self.power_vms.iter().any(|a| a == "*" || a == vm)
    }

    /// Whether `vm` is listed in `manage.manage_vms` (VMs created by this server are
    /// recognised separately, from their libvirt metadata).
    pub fn in_manage_vms(&self, vm: &str) -> bool {
        self.is_allowed(vm) && self.manage.manage_vms.iter().any(|a| a == "*" || a == vm)
    }

    /// Resolves `path` (symlinks and `..` included) and checks that it is a regular
    /// file inside one of `host_share_dirs`.
    pub fn share_file(&self, path: &str) -> Result<PathBuf> {
        file_in(&self.host_share_dirs, path, "host_share_dirs")
    }

    /// Like `share_file`, for ISO images in `manage.iso_dirs`.
    pub fn iso_file(&self, path: &str) -> Result<PathBuf> {
        file_in(&self.manage.iso_dirs, path, "manage.iso_dirs")
    }
}

/// Whether `name` is a hostname label: lowercase letters, digits and hyphens, starting with a letter, not ending
/// with a hyphen, at most 63 characters. Names of VMs made from templates follow this rule, because the name
/// becomes the guest's hostname.
pub fn is_hostname(name: &str) -> bool {
    name.len() <= 63
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && !name.ends_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn canonicalize_dirs(dirs: &mut [PathBuf], key: &str) -> Result<()> {
    for dir in dirs {
        let real = dir
            .canonicalize()
            .with_context(|| format!("{key}: cannot access {}", dir.display()))?;
        if !real.is_dir() {
            bail!("{key}: {} is not a directory", dir.display());
        }
        *dir = real;
    }
    Ok(())
}

/// Refuses a pull directory that equals, contains or lies inside any of `others`, each a named list of canonical
/// directories. A guest writes into pull directories, so it must not reach what a push reads, an install image, or a
/// VM's disk.
pub fn refuse_overlaps(pull_dirs: &[PathBuf], others: &[(&str, &[PathBuf])]) -> Result<()> {
    for pull in pull_dirs {
        let overlaps: Vec<String> = others
            .iter()
            .flat_map(|(key, dirs)| {
                dirs.iter()
                    .filter(|d| pull.starts_with(d) || d.starts_with(pull))
                    .map(move |d| format!("{} in {key}", d.display()))
            })
            .collect();
        if !overlaps.is_empty() {
            bail!(
                "host_pull_dirs: {} overlaps {}; a guest could write there",
                pull.display(),
                overlaps.join(", ")
            );
        }
    }
    Ok(())
}

/// Refuses the ISO file `iso`, a canonical path that `Config::iso_file` accepted, when it lies directly in the directory
/// of any storage pool in `pools`, given as (pool name, directory). A directory pool lists only the files directly in
/// its directory as volumes, so such a file is one of the pool's volumes, and attaching it as a CD-ROM would give an
/// agent another VM's disk or a template's volume. A file in a subdirectory of a pool's directory is no volume of the
/// pool, so it passes: the documented place for ISOs is such a subdirectory.
///
/// # Errors
///
/// Fails when the file's parent directory is the directory of a pool, naming the pool.
pub fn refuse_iso_in_pool(iso: &Path, pools: &[(String, PathBuf)]) -> Result<()> {
    let Some(parent) = iso.parent() else {
        return Ok(());
    };
    if let Some((name, _)) = pools.iter().find(|(_, dir)| dir == parent) {
        bail!(
            "{} is a volume of storage pool '{name}', not an ISO; put ISOs in a directory of their own in manage.iso_dirs",
            iso.display()
        );
    }
    Ok(())
}

/// Checks that `dir` is an absolute directory holding both OCR models, and returns it resolved.
fn ocr_models_dir(dir: &Path) -> Result<PathBuf> {
    const KEY: &str = "display.ocr_models";
    if !dir.is_absolute() {
        bail!("{KEY}: {} must be an absolute path", dir.display());
    }
    let mut dirs = [dir.to_path_buf()];
    canonicalize_dirs(&mut dirs, KEY)?;
    let [real] = dirs;
    for model in [OCR_DETECTION_MODEL, OCR_RECOGNITION_MODEL] {
        if !real.join(model).is_file() {
            bail!(
                "{KEY}: {} has no {model}; scripts/fetch-ocr-models.sh downloads it",
                dir.display()
            );
        }
    }
    Ok(real)
}

fn file_in(dirs: &[PathBuf], path: &str, key: &str) -> Result<PathBuf> {
    let p = Path::new(path);
    if !p.is_absolute() {
        bail!("{path}: path must be absolute");
    }
    let real = p
        .canonicalize()
        .with_context(|| format!("cannot access {path}"))?;
    if !dirs.iter().any(|d| real.starts_with(d)) {
        bail!("{path} is not inside {key}");
    }
    if !real.is_file() {
        bail!("{path} is not a regular file");
    }
    Ok(real)
}

/// Accepts `cwd` as a project directory unless sharing it would expose too much.
fn project_dir(cwd: PathBuf, home: Option<&Path>) -> Result<PathBuf> {
    if cwd.parent().is_none() || home.is_some_and(|h| h.starts_with(&cwd)) {
        bail!(
            "not sharing {}: it is the root or home directory, not a project",
            cwd.display()
        );
    }
    Ok(cwd)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Hypervisor::lookup`, behind every per-VM tool including `mouse`, refuses a VM this check rejects.
    #[test]
    fn allowed_vms_admits_only_listed_vms_unless_it_holds_a_star() {
        assert!(!Config::default().is_allowed("trial-deb13"));
        let listed = Config {
            allowed_vms: vec!["trial-deb13".into()],
            ..Config::default()
        };
        assert!(listed.is_allowed("trial-deb13"));
        for other in ["trial-deb1", "trial-deb13 ", "*", ""] {
            assert!(!listed.is_allowed(other), "{other:?} is allowed");
        }
        let star = Config {
            allowed_vms: vec!["*".into()],
            ..Config::default()
        };
        assert!(star.is_allowed("anything"));
    }

    #[test]
    fn share_file_stays_inside_share_dirs() {
        let root =
            std::env::temp_dir().join(format!("virtmanager-mcp-test-{}", std::process::id()));
        let share = root.join("share");
        std::fs::create_dir_all(share.join("sub")).unwrap();
        std::fs::write(share.join("sub/ok.txt"), "x").unwrap();
        std::fs::write(root.join("secret.txt"), "x").unwrap();
        std::os::unix::fs::symlink(root.join("secret.txt"), share.join("link.txt")).unwrap();

        let mut config = Config {
            host_share_dirs: vec![share.clone()],
            ..Config::default()
        };
        config.validate().unwrap();
        let s = |p: &Path| p.to_str().unwrap().to_string();

        assert!(config.share_file(&s(&share.join("sub/ok.txt"))).is_ok());
        assert!(
            config
                .share_file(&s(&share.join("sub/../../secret.txt")))
                .is_err()
        );
        assert!(config.share_file(&s(&share.join("link.txt"))).is_err());
        assert!(config.share_file(&s(&share.join("sub"))).is_err());
        assert!(config.share_file("sub/ok.txt").is_err());
        assert!(config.iso_file(&s(&share.join("sub/ok.txt"))).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A guest writes into pull directories, so each overlap with a directory a push reads, an ISO directory or a
    /// storage pool is refused, in either direction.
    #[test]
    fn pull_dirs_may_not_overlap_shares_isos_or_pools() {
        let root =
            std::env::temp_dir().join(format!("virtmanager-mcp-pull-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["a/inner", "b", "c"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let root = root.canonicalize().unwrap();
        let (a, inner, b, c) = (
            root.join("a"),
            root.join("a/inner"),
            root.join("b"),
            root.join("c"),
        );
        let config = |pull: &Path, share: &Path, iso: &Path| Config {
            host_pull_dirs: vec![pull.to_path_buf()],
            host_share_dirs: vec![share.to_path_buf()],
            manage: Manage {
                iso_dirs: vec![iso.to_path_buf()],
                ..Manage::default()
            },
            ..Config::default()
        };

        config(&c, &a, &b).validate().unwrap();
        for (pull, share, iso, key) in [
            (&a, &a, &b, "host_share_dirs"),
            (&inner, &a, &b, "host_share_dirs"),
            (&a, &inner, &b, "host_share_dirs"),
            (&a, &b, &a, "manage.iso_dirs"),
            (&inner, &b, &a, "manage.iso_dirs"),
            (&a, &b, &inner, "manage.iso_dirs"),
        ] {
            let err = config(pull, share, iso).validate().unwrap_err().to_string();
            assert!(err.contains(key), "{} with {key}: {err}", pull.display());
        }

        // A pull directory reached through a symlink is compared by its real path.
        std::os::unix::fs::symlink(&a, root.join("link")).unwrap();
        let err = config(&root.join("link"), &a, &b)
            .validate()
            .unwrap_err()
            .to_string();
        assert!(err.contains("host_share_dirs"), "{err}");

        // Storage pool targets are checked at start, through the same function.
        let pool = [("storage pool agent-vms", std::slice::from_ref(&inner))];
        let err = refuse_overlaps(std::slice::from_ref(&a), &pool)
            .unwrap_err()
            .to_string();
        assert!(err.contains("storage pool agent-vms"), "{err}");
        refuse_overlaps(std::slice::from_ref(&c), &pool).unwrap();
        // The other direction: a pull directory inside a pool's target. Every overlapping pool is named.
        let pools = [
            ("storage pool default", std::slice::from_ref(&root)),
            ("storage pool vms", std::slice::from_ref(&a)),
        ];
        let err = refuse_overlaps(std::slice::from_ref(&inner), &pools)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("storage pool default") && err.contains("storage pool vms"),
            "{err}"
        );
        // share_project_dir adds the project directory to host_share_dirs before the pull check, so a project
        // directory is refused like any share; `project_dir` is what validate pushes.
        let project = project_dir(a.clone(), None).unwrap();
        let err = config(&inner, &project, &b)
            .validate()
            .unwrap_err()
            .to_string();
        assert!(err.contains("host_share_dirs"), "{err}");

        // A missing pull directory is refused before anything else.
        let err = config(&root.join("missing"), &a, &b)
            .validate()
            .unwrap_err()
            .to_string();
        assert!(err.contains("host_pull_dirs"), "{err}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_iso_directly_in_a_pool_directory_is_refused_and_one_in_a_subdirectory_is_not() {
        // The refusal: a file directly in a pool's directory is one of the pool's volumes, a template's or another VM's
        // disk among them, and `set_cdrom` or `create_vm` could attach it as a CD-ROM.
        let pools = [
            (
                "default".to_string(),
                PathBuf::from("/var/lib/libvirt/images"),
            ),
            (
                "agent-vms".to_string(),
                PathBuf::from("/srv/libvirt/agent-vms"),
            ),
        ];
        for iso in [
            "/var/lib/libvirt/images/debian.iso",
            "/srv/libvirt/agent-vms/tpl@t-x.qcow2",
        ] {
            let err = refuse_iso_in_pool(Path::new(iso), &pools)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(iso) && err.contains("storage pool"),
                "{iso}: {err}"
            );
        }
        let err = refuse_iso_in_pool(Path::new("/srv/libvirt/agent-vms/a.iso"), &pools)
            .unwrap_err()
            .to_string();
        assert!(err.contains("'agent-vms'"), "{err}");
        // A subdirectory of a pool's directory holds no volume of the pool, and it is where the how-to puts the ISOs,
        // under the default pool's directory. A directory beside a pool, and one that only looks like it, pass too.
        for iso in [
            "/var/lib/libvirt/images/vm-isos/debian.iso",
            "/var/lib/libvirt/images/vm-isos/sub/debian.iso",
            "/var/lib/libvirt/images-isos/debian.iso",
            "/srv/libvirt/isos/debian.iso",
        ] {
            refuse_iso_in_pool(Path::new(iso), &pools).unwrap();
        }
        // No pools, no refusal.
        refuse_iso_in_pool(Path::new("/var/lib/libvirt/images/debian.iso"), &[]).unwrap();
    }

    #[test]
    fn an_iso_directory_that_is_or_holds_a_pool_directory_still_starts() {
        // `iso_dirs = ["/var/lib/libvirt/images"]` beside the default pool is a valid config: the check is per file.
        let root =
            std::env::temp_dir().join(format!("virtmanager-mcp-iso-pool-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("images/vm-isos")).unwrap();
        let root = root.canonicalize().unwrap();
        let images = root.join("images");
        for dir in [&images, &root] {
            let mut config = Config {
                manage: Manage {
                    iso_dirs: vec![dir.clone()],
                    ..Manage::default()
                },
                ..Config::default()
            };
            config.validate().unwrap();
        }
        std::fs::write(images.join("vm-isos/a.iso"), "x").unwrap();
        std::fs::write(images.join("b.iso"), "x").unwrap();
        let config = Config {
            manage: Manage {
                iso_dirs: vec![images.clone()],
                ..Manage::default()
            },
            ..Config::default()
        };
        let pools = [("default".to_string(), images.clone())];
        let inside = config
            .iso_file(images.join("vm-isos/a.iso").to_str().unwrap())
            .unwrap();
        refuse_iso_in_pool(&inside, &pools).unwrap();
        let direct = config
            .iso_file(images.join("b.iso").to_str().unwrap())
            .unwrap();
        assert!(refuse_iso_in_pool(&direct, &pools).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn parse(text: &str) -> Result<Config> {
        let mut config: Config = toml::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    #[test]
    fn max_total_memory_mib_is_optional_and_at_least_one_small_vm() {
        assert_eq!(parse("").unwrap().manage.max_total_memory_mib, None);
        let config = parse("[manage]\nmax_total_memory_mib = 16384\n").unwrap();
        assert_eq!(config.manage.max_total_memory_mib, Some(16384));
        let err = parse("[manage]\nmax_total_memory_mib = 100\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("at least 256"), "{err}");
    }

    #[test]
    fn console_logs_go_to_the_first_pull_dir_and_never_in_read_only_mode() {
        let mut config: Config = toml::from_str("").unwrap();
        assert_eq!(config.console_log(), None, "no pull directory, no log");
        config.host_pull_dirs = vec!["/p/one".into(), "/p/two".into()];
        assert_eq!(
            config.console_log(),
            Some(LogTarget {
                dir: "/p/one".into(),
                max_bytes: 64 << 20,
            })
        );
        config.read_only = true;
        assert_eq!(
            config.console_log(),
            None,
            "read-only mode changes nothing on the host"
        );
        let err = parse("[limits]\nconsole_log_bytes = 0")
            .unwrap_err()
            .to_string();
        assert!(err.contains("console_log_bytes"), "{err}");
    }

    #[test]
    fn max_wait_defaults_below_client_cutoffs_and_refuses_zero() {
        assert_eq!(parse("").unwrap().limits.max_wait_secs, 50);
        let err = parse("[limits]\nmax_wait_secs = 0")
            .unwrap_err()
            .to_string();
        assert!(err.contains("max_wait_secs"), "{err}");
    }

    #[test]
    fn max_disk_image_gib_defaults_to_8_and_refuses_zero() {
        assert_eq!(parse("").unwrap().limits.max_disk_image_gib, 8);
        assert_eq!(
            parse("[limits]\nmax_disk_image_gib = 20")
                .unwrap()
                .limits
                .max_disk_image_gib,
            20
        );
        let err = parse("[limits]\nmax_disk_image_gib = 0")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("limits.max_disk_image_gib must be positive"),
            "{err}"
        );
    }

    #[test]
    fn templates_parse_with_defaults() {
        let config = parse(
            r#"
            [manage]
            create = true
            disk_pool = "agent-vms"
            [manage.templates.debian13]
            volume = "tpl-debian13.qcow2"
            [manage.templates.debian13-uefi]
            volume = "tpl-debian13.qcow2"
            os = "linux"
            firmware = "uefi"
            description = "Debian 13"
            user_data = "/etc/virtmanager-mcp/debian13.yaml"
            [manage.templates.cachyos]
            volume = "tpl-cachyos.qcow2"
            firmware = "uefi"
            secure_boot = false
            "#,
        )
        .unwrap();
        let m = &config.manage;
        assert_eq!(m.max_lifetime_minutes, 1440);
        let plain = &m.templates["debian13"];
        assert_eq!(
            (
                plain.os,
                plain.firmware,
                plain.secure_boot,
                plain.user_data.as_ref()
            ),
            (GuestOs::Linux, Firmware::Bios, SecureBoot::On, None)
        );
        let uefi = &m.templates["debian13-uefi"];
        assert_eq!(
            (uefi.firmware, uefi.secure_boot),
            (Firmware::Uefi, SecureBoot::On)
        );
        assert_eq!(m.templates["cachyos"].secure_boot, SecureBoot::Off);
        assert_eq!(
            uefi.user_data.as_deref(),
            Some(Path::new("/etc/virtmanager-mcp/debian13.yaml"))
        );
    }

    #[test]
    fn a_template_may_record_hardware() {
        let config = parse(
            r#"
            [manage]
            create = true
            disk_pool = "agent-vms"
            [manage.templates.plain]
            volume = "tpl.qcow2"
            [manage.templates.win]
            volume = "tpl-win.qcow2"
            os = "windows"
            firmware = "uefi"
            memory_mib = 4096
            vcpus = 4
            tpm = true
            hibernate = true
            "#,
        )
        .unwrap();
        let t = &config.manage.templates;
        assert_eq!(
            (
                t["plain"].memory_mib,
                t["plain"].vcpus,
                t["plain"].tpm,
                t["plain"].hibernate
            ),
            (None, None, false, false)
        );
        assert_eq!(
            (
                t["win"].memory_mib,
                t["win"].vcpus,
                t["win"].tpm,
                t["win"].hibernate
            ),
            (Some(4096), Some(4), true, true)
        );
    }

    #[test]
    fn a_template_seed_defaults_by_os_and_can_be_set() {
        let table = |extra: &str| {
            format!(
                "[manage]\ndisk_pool = \"p\"\n[manage.templates.t]\nvolume = \"t.qcow2\"\n{extra}"
            )
        };
        let seed = |extra: &str| parse(&table(extra)).unwrap().manage.templates["t"].seed();
        assert_eq!(seed(""), Seed::Nocloud);
        assert_eq!(seed("os = \"linux\""), Seed::Nocloud);
        assert_eq!(seed("os = \"windows\""), Seed::None);
        assert_eq!(seed("seed = \"none\""), Seed::None);
        assert_eq!(seed("os = \"windows\"\nseed = \"nocloud\""), Seed::Nocloud);
        for bad in ["seed = \"iso\"", "seed = true", "seed = \"None\""] {
            assert!(parse(&table(bad)).is_err(), "{bad} was accepted");
        }
    }

    #[test]
    fn user_data_is_refused_for_a_template_without_a_seed() {
        let table = |extra: &str| {
            format!(
                "[manage]\ndisk_pool = \"p\"\n[manage.templates.t]\nvolume = \"t.qcow2\"\n\
                 user_data = \"/etc/t.yaml\"\n{extra}"
            )
        };
        // The refusal covers the Windows default too, so user data is never silently dropped.
        for extra in ["seed = \"none\"", "os = \"windows\""] {
            let err = parse(&table(extra)).unwrap_err().to_string();
            assert!(
                err.contains("manage.templates.t.user_data"),
                "{extra}: {err}"
            );
            assert!(err.contains("seed"), "{extra}: {err}");
        }
        assert!(parse(&table("")).is_ok());
        assert!(parse(&table("os = \"windows\"\nseed = \"nocloud\"")).is_ok());
    }

    #[test]
    fn a_template_with_hardware_that_no_vm_could_have_is_refused() {
        let table = |extra: &str| {
            format!(
                "[manage]\ndisk_pool = \"p\"\n[manage.templates.debian13]\nvolume = \"t.qcow2\"\n{extra}"
            )
        };
        for (extra, named) in [
            ("vcpus = 0", "manage.templates.debian13.vcpus"),
            ("memory_mib = 255", "manage.templates.debian13.memory_mib"),
            ("memory_mib = 0", "manage.templates.debian13.memory_mib"),
        ] {
            let err = parse(&table(extra)).unwrap_err().to_string();
            assert!(err.contains(named), "{extra}: {err}");
        }
        // A value above the limit is not refused at load: the limit may change, and the call that uses it names the
        // limit.
        assert!(parse(&table("vcpus = 64\nmemory_mib = 999999")).is_ok());
        for bad in [
            "tpm = \"yes\"",
            "hibernate = 1",
            "vcpus = -1",
            "memory_mib = 1.5",
        ] {
            assert!(parse(&table(bad)).is_err(), "{bad} was accepted");
        }
    }

    #[test]
    fn secure_boot_takes_booleans_and_the_three_words() {
        let json = |v: serde_json::Value| serde_json::from_value::<SecureBoot>(v);
        for (value, mode) in [
            (serde_json::json!(true), SecureBoot::On),
            (serde_json::json!(false), SecureBoot::Off),
            (serde_json::json!("on"), SecureBoot::On),
            (serde_json::json!("off"), SecureBoot::Off),
            (serde_json::json!("setup"), SecureBoot::Setup),
        ] {
            assert_eq!(json(value.clone()).unwrap(), mode, "{value}");
        }
        for value in [
            serde_json::json!("yes"),
            serde_json::json!("true"),
            serde_json::json!("ON"),
            serde_json::json!(""),
            serde_json::json!(1),
            serde_json::json!(0),
            serde_json::json!(null),
            serde_json::json!(["on"]),
        ] {
            let err = json(value.clone()).unwrap_err().to_string();
            assert!(err.contains("\"setup\""), "{value}: {err}");
        }
        assert_eq!(SecureBoot::default(), SecureBoot::On);
    }

    #[test]
    fn a_template_takes_each_secure_boot_form() {
        let mode = |value: &str| {
            let config = parse(&format!(
                "[manage]\ndisk_pool = \"p\"\n[manage.templates.t]\nvolume = \"v.qcow2\"\n\
                 firmware = \"uefi\"\n{value}"
            ))
            .unwrap();
            config.manage.templates["t"].secure_boot
        };
        assert_eq!(mode(""), SecureBoot::On);
        assert_eq!(mode("secure_boot = true"), SecureBoot::On);
        assert_eq!(mode("secure_boot = false"), SecureBoot::Off);
        assert_eq!(mode("secure_boot = \"on\""), SecureBoot::On);
        assert_eq!(mode("secure_boot = \"off\""), SecureBoot::Off);
        assert_eq!(mode("secure_boot = \"setup\""), SecureBoot::Setup);
    }

    #[test]
    fn example_config_parses() {
        let config: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        assert!(config.manage.templates.is_empty());
        assert!(!config.manage.agent_templates);
        assert_eq!(config.limits.max_disk_image_gib, 8);
        assert!(include_str!("../config.example.toml").contains("max_disk_image_gib = 8"));
        // The example shows the template caps at their defaults, and the file parses to them.
        let example = include_str!("../config.example.toml");
        assert!(example.contains("max_templates = 4"), "{example}");
        assert!(example.contains("max_template_gib = 100"), "{example}");
        assert_eq!(config.manage.max_templates, 4);
        assert_eq!(config.manage.max_template_gib, 100);
    }

    #[test]
    fn template_caps_default_to_4_templates_and_100_gib_and_refuse_zero() {
        let m = parse("").unwrap().manage;
        assert_eq!((m.max_templates, m.max_template_gib), (4, 100));
        let m = parse("[manage]\nmax_templates = 6\nmax_template_gib = 250\n")
            .unwrap()
            .manage;
        assert_eq!((m.max_templates, m.max_template_gib), (6, 250));
        for key in ["max_templates", "max_template_gib"] {
            let err = parse(&format!("[manage]\n{key} = 0\n"))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(&format!("manage.{key} must be positive")),
                "{key}: {err}"
            );
        }
    }

    #[test]
    fn agent_templates_is_off_by_default_and_needs_create() {
        assert!(!parse("").unwrap().manage.agent_templates);
        let with = |create: bool| {
            parse(&format!(
                "[manage]\ncreate = {create}\ndisk_pool = \"p\"\nagent_templates = true\n"
            ))
        };
        assert!(with(true).unwrap().manage.agent_templates);
        let err = with(false).unwrap_err().to_string();
        assert!(
            err.contains("manage.agent_templates needs manage.create"),
            "{err}"
        );
    }

    #[test]
    fn config_without_templates_has_none() {
        let config = parse("[manage]\ncreate = false\n").unwrap();
        assert!(config.manage.templates.is_empty());
    }

    #[test]
    fn crash_action_and_event_bound_have_defaults_and_refusals() {
        let config = parse("").unwrap();
        assert_eq!(config.manage.on_crash, OnCrash::Preserve);
        assert_eq!(config.limits.max_events, 256);
        let destroy = parse("[manage]\non_crash = \"destroy\"\n").unwrap();
        assert_eq!(destroy.manage.on_crash.as_xml(), "destroy");

        let err = format!(
            "{:#}",
            parse("[manage]\non_crash = \"restart\"\n").unwrap_err()
        );
        assert!(
            err.contains("`preserve`") && err.contains("`destroy`"),
            "{err}"
        );
        assert!(parse("[manage]\non_crash = \"coredump-destroy\"\n").is_err());
        let err = parse("[limits]\nmax_events = 0\n").unwrap_err().to_string();
        assert!(err.contains("limits.max_events must be positive"), "{err}");
    }

    #[test]
    fn bad_template_config_is_refused() {
        let table = |extra: &str| {
            format!(
                "[manage]\ndisk_pool = \"p\"\n[manage.templates.debian13]\nvolume = \"t.qcow2\"\n{extra}"
            )
        };
        for (text, why) in [
            (table("firmware = \"coreboot\""), "unknown firmware"),
            (table("os = \"bsd\""), "unknown os"),
            (table("colour = \"blue\""), "unknown key"),
            (table("secure_boot = false"), "Secure Boot off on BIOS"),
            (table("secure_boot = \"off\""), "Secure Boot off on BIOS"),
            (
                table("secure_boot = \"setup\""),
                "Secure Boot setup on BIOS",
            ),
            (table("firmware = \"uefi\"\nsecure_boot = \"yes\""), "yes"),
            (table("firmware = \"uefi\"\nsecure_boot = 1"), "integer"),
            (
                table("firmware = \"uefi\"\nsecure_boot = \"On\""),
                "wrong case",
            ),
            (
                "[manage.templates.Debian]\nvolume = \"t.qcow2\"".into(),
                "uppercase name",
            ),
            (
                "[manage.templates.debian_13]\nvolume = \"t.qcow2\"".into(),
                "underscore",
            ),
            (
                "[manage.templates.13debian]\nvolume = \"t.qcow2\"".into(),
                "leading digit",
            ),
            (
                "[manage.templates.debian13]\nvolume = \"../t.qcow2\"".into(),
                "path volume",
            ),
            (
                "[manage.templates.debian13]\nvolume = \"\"".into(),
                "empty volume",
            ),
            (
                "[manage.templates.debian13]\nos = \"linux\"".into(),
                "missing volume",
            ),
            ("[manage]\nmax_lifetime_minutes = 0".into(), "zero lifetime"),
        ] {
            assert!(parse(&text).is_err(), "{why} was accepted");
        }
    }

    #[test]
    fn hostname_rule() {
        for ok in ["t-vm1", "a", "debian13", &"a".repeat(63)] {
            assert!(is_hostname(ok), "{ok}");
        }
        for bad in [
            "",
            "T-vm",
            "1vm",
            "-vm",
            "vm-",
            "vm_1",
            "vm.1",
            "vm@1",
            "vm 1",
            &"a".repeat(64),
        ] {
            assert!(!is_hostname(bad), "{bad}");
        }
    }

    #[test]
    fn ocr_models_must_hold_both_models_when_set() {
        assert_eq!(parse("").unwrap().display.ocr_models, None);

        let root =
            std::env::temp_dir().join(format!("virtmanager-mcp-ocr-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let config_for =
            |dir: &Path| format!("[display]\nocr_models = {:?}", dir.to_str().unwrap());
        let refusal = |dir: &Path| parse(&config_for(dir)).unwrap_err().to_string();

        let err = refusal(&root.join("missing"));
        assert!(err.contains("display.ocr_models"), "{err}");
        let err = refusal(Path::new("relative/models"));
        assert!(err.contains("absolute"), "{err}");
        std::fs::write(root.join(OCR_DETECTION_MODEL), "").unwrap();
        let err = refusal(&root);
        assert!(err.contains(OCR_RECOGNITION_MODEL), "{err}");
        let err = refusal(&root.join(OCR_DETECTION_MODEL));
        assert!(err.contains("not a directory"), "{err}");

        std::fs::write(root.join(OCR_RECOGNITION_MODEL), "").unwrap();
        let config = parse(&config_for(&root)).unwrap();
        assert_eq!(
            config.display.ocr_models,
            Some(root.canonicalize().unwrap())
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn project_dir_refuses_root_and_home() {
        let home = Path::new("/home/u");
        assert!(project_dir("/home/u/code/app".into(), Some(home)).is_ok());
        assert!(project_dir("/home/u".into(), Some(home)).is_err());
        assert!(project_dir("/home".into(), Some(home)).is_err());
        assert!(project_dir("/".into(), Some(home)).is_err());
    }
}
