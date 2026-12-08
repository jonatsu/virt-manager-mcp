//! The capture mark: the `capturing` attribute of a VM's owner element, which says that a capture is copying the VM's disk
//! into a template, and how a process tells a live mark from a stale one.
//!
//! A capture holds an advisory lock on `~/.cache/virtmanager-mcp/capture-NN.lock`, the file of the bucket its template's
//! name hashes to (`lock_path`), for as long as it runs. A process
//! of the same account, with the same `HOME`, sees that lock, so a mark is live while the lock is held and stale when
//! it is free. Any other process cannot see the lock and honours the mark for 24 hours. Nothing writes a mark yet;
//! `manage::set_mark` is the writer the capture will use.
//!
//! `check` is the first step of a capture (`docs/plans/custom-templates-design.md`, "Capturing a VM"): a pure function
//! from the facts about the VM and the pool to a plan or a refusal. It shares the name and cap checks with the import
//! in `manage::import`, so a capture and an import cannot claim one name or pass the caps together.

use std::ffi::OsString;
use std::fmt;
use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

use crate::config::{Config, Manage};
use crate::image;
use crate::manage::Owner;
use crate::manage::import::{
    PoolFacts, check_name_free, check_pool_free, check_template_count, check_template_name,
    check_template_space, check_virtual_size, template_cap, usage_of,
};
use crate::tpm;

mod gather;

pub use gather::{Definition, Stamps, VARS_HEAD_LEN, backing_path, disk_bus, gather, volume_mtime};

/// How long a process that cannot see the capture lock honours a mark.
pub const FOREIGN_MARK_SECS: u64 = 24 * 60 * 60;

/// How many capture lock files exist at most: a template's lock is the file of the bucket its name hashes to.
pub const LOCK_BUCKETS: u64 = 64;

/// The version tag of the encoded value, so a later layout cannot be read as this one.
const VERSION: &str = "v1";

/// A capture's claim on a VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    /// The template the capture makes.
    pub template: String,
    /// The capture's ID, which the template's record repeats.
    pub capture_id: String,
    /// When the capture began, in seconds since the epoch.
    pub started: u64,
    /// The uid of the process that holds the capture lock.
    pub uid: u32,
    /// The capture lock's path as that process computed it.
    pub lock_path: PathBuf,
}

/// What `Mark::live` needs to know about the process and its capture locks, apart so tests need no files.
pub trait LockProbe {
    /// This process's uid.
    fn uid(&self) -> u32;
    /// Where this process puts the capture lock of `template`, or `None` when it cannot, for a name that is no safe file
    /// name or a `HOME` that is not an absolute path.
    fn lock_path(&self, template: &str) -> Option<PathBuf>;
    /// Whether another open of the lock file at `path` holds the lock now.
    ///
    /// # Errors
    ///
    /// Fails when the answer cannot be had, which the caller reads as a live mark.
    fn held(&self, path: &Path) -> Result<bool>;
}

impl Mark {
    /// Whether the mark still claims the VM at `now`. One with this process's uid and lock path is live while the
    /// lock is held. Any other mark is live until it is 24 hours old, because this process cannot see its lock.
    ///
    /// # Errors
    ///
    /// Fails when the probe cannot tell whether the lock is held.
    pub fn live(&self, now: u64, probe: &impl LockProbe) -> Result<bool> {
        if self.uid == probe.uid()
            && probe.lock_path(&self.template).as_deref() == Some(self.lock_path.as_path())
        {
            return probe.held(&self.lock_path);
        }
        Ok(now < self.started.saturating_add(FOREIGN_MARK_SECS))
    }

    /// The value of the `capturing` attribute: the version, then the template, capture ID, start time, uid and lock path,
    /// separated by `:`. Each text field escapes every byte but letters, digits and `-._~` as `%XX`, so no field can
    /// hold a separator, a quote or markup, whatever bytes a path has.
    pub fn encode(&self) -> String {
        format!(
            "{VERSION}:{}:{}:{}:{}:{}",
            escape(self.template.as_bytes()),
            escape(self.capture_id.as_bytes()),
            self.started,
            self.uid,
            escape(self.lock_path.as_os_str().as_bytes())
        )
    }

    /// Reads a value `encode` wrote.
    ///
    /// # Errors
    ///
    /// Fails for any other value: another version, a wrong number of fields, a number that does not parse, or an
    /// escape that is cut off or not hexadecimal.
    pub fn decode(value: &str) -> Result<Self> {
        let fields: Vec<&str> = value.split(':').collect();
        let [version, template, capture_id, started, uid, path] = fields.as_slice() else {
            bail!("expected 6 fields separated by ':', found {}", fields.len());
        };
        if *version != VERSION {
            bail!("unknown version '{version}'");
        }
        Ok(Self {
            template: String::from_utf8(unescape(template)?).context("the template name")?,
            capture_id: String::from_utf8(unescape(capture_id)?).context("the capture ID")?,
            started: started.parse().context("the start time")?,
            uid: uid.parse().context("the uid")?,
            lock_path: PathBuf::from(OsString::from_vec(unescape(path)?)),
        })
    }
}

fn escape(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn unescape(text: &str) -> Result<Vec<u8>> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text
                .get(i + 1..i + 3)
                .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or_else(|| anyhow!("a '%' escape is cut off or not hexadecimal"))?;
            out.push(u8::from_str_radix(hex, 16)?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

/// The FNV-1a hash of `bytes`, written out here because the lock file of a name must be the same in every process
/// and release that reads a mark, and `std`'s hashers promise no such thing.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The capture lock of `template`: `<home>/.cache/virtmanager-mcp/capture-NN.lock`, where `NN` is the bucket, one of
/// `LOCK_BUCKETS`, that a hash of the name selects. A name can therefore never add a file beyond the buckets, whatever
/// an agent asks for. Two names in one bucket share a file, so a capture of one reads as a held lock to the other and
/// to a `template_delete` of it. That fails closed: the call is refused until the other capture ends, and nothing is
/// deleted or copied under a running capture. The files are never unlinked, because unlinking a file that processes
/// lock races: a process could lock the unlinked file while another locks a new one of the same name.
///
/// `None` when `home` is not an absolute path, or the name is empty, starts with a dot or holds a byte outside
/// letters, digits and `-._`, which no template has.
pub fn lock_path(home: Option<OsString>, template: &str) -> Option<PathBuf> {
    let safe = !template.is_empty()
        && !template.starts_with('.')
        && template
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'));
    let home = home.map(PathBuf::from).filter(|p| p.is_absolute())?;
    let bucket = fnv1a(template.as_bytes()) % LOCK_BUCKETS;
    safe.then(|| {
        home.join(".cache")
            .join("virtmanager-mcp")
            .join(format!("capture-{bucket:02}.lock"))
    })
}

/// The probe of this host: this process's uid, `HOME`, and `flock`.
pub struct HostProbe;

impl LockProbe for HostProbe {
    fn uid(&self) -> u32 {
        rustix::process::getuid().as_raw()
    }

    fn lock_path(&self, template: &str) -> Option<PathBuf> {
        lock_path(std::env::var_os("HOME"), template)
    }

    /// Takes the lock shared and at once, without waiting, and lets go again: a holder keeps it exclusive, so the
    /// attempt fails exactly while a capture holds it. A missing file means no capture ever held it, or none now.
    fn held(&self, path: &Path) -> Result<bool> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                return Err(e).context("opening the capture lock file");
            }
        };
        match file.try_lock_shared() {
            Ok(()) => {
                let _ = file.unlock();
                Ok(false)
            }
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(e)) => Err(e).context("probing the capture lock file"),
        }
    }
}

/// The capture lock of one template, held for as long as the capture runs. It is an exclusive `flock` on the lock file
/// at `path`, which `HostProbe::held` and `template_delete` probe. The release is explicit, as the management lock's
/// is: a child that another thread forks meanwhile shares the open file, and closing ours alone would leave the lock
/// held until that child execs.
#[derive(Debug)]
pub struct CaptureLock {
    file: File,
    path: PathBuf,
}

impl CaptureLock {
    /// Creates the lock file and its directory for this account only, and takes the lock at once, without waiting.
    ///
    /// # Errors
    ///
    /// Fails when the file cannot be made, and when another capture of the same template holds the lock.
    pub fn take(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .context("creating the capture lock directory")?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .context("opening the capture lock file")?;
        match file.try_lock() {
            Ok(()) => Ok(Self {
                file,
                path: path.to_path_buf(),
            }),
            Err(TryLockError::WouldBlock) => bail!(
                "another capture holds the capture lock that this template name maps to; try again once it has \
                 finished"
            ),
            Err(TryLockError::Error(e)) => Err(e).context("locking the capture lock file"),
        }
    }

    /// The lock file's path, which the capture mark repeats.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for CaptureLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// The refusal for a VM under a live capture, which a caller can tell from any other failure by downcasting.
#[derive(Debug)]
pub struct Captured {
    pub vm: String,
    pub template: String,
    pub capture_id: String,
}

impl fmt::Display for Captured {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "VM '{}' is being captured into template '{}' (capture {}); try again once the capture has finished",
            self.vm, self.template, self.capture_id
        )
    }
}

impl std::error::Error for Captured {}

/// The state of the VM to capture, as libvirt reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VmState {
    ShutOff,
    /// Any other state, as a word for the refusal, such as "running" or "paused".
    Other(String),
}

/// The most a UEFI variables file may hold: 8 MiB. OVMF's variables files are about half a MiB, and the file is a raw
/// copy of the guest's own flash, so a larger one is no variables file. The bound is part of every capture's space.
pub const MAX_VARS_BYTES: u64 = 8 << 20;

/// The `<vm>.vars` volume of a UEFI VM, as libvirt describes it after the pool was refreshed, and its first bytes.
///
/// The guest writes this file, and with Secure Boot off nothing stops it from writing the header of a qcow2 image
/// that names a backing file. libvirt would then probe the volume as that image, and a copy would follow the backing
/// file into a host file or another VM's disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VarsFile {
    /// The format libvirt reports for the volume.
    pub format: String,
    /// The `<backingStore><path>` of the volume's XML, when it has one.
    pub backing: Option<String>,
    /// The volume's capacity in bytes.
    pub capacity: u64,
    /// The first 4 KiB, read through a download stream.
    pub head: Vec<u8>,
}

/// The bytes a standalone qcow2 copy of a disk can take at most: the disk's virtual size `capacity`, a thirty-second of
/// it and 64 MiB for qcow2's own tables, which is the room `image::check_head` allows an image file beyond its data.
/// `allocated` sets the floor, for a disk whose chain somehow holds more than its virtual size.
pub fn disk_copy_limit(allocated: u64, capacity: u64) -> u64 {
    let data = allocated.max(capacity);
    data.saturating_add(data / image::QCOW2_METADATA_DIVISOR)
        .saturating_add(image::QCOW2_METADATA_FLOOR)
}

/// The share of the boot disk's copy is the chain's allocation and this fraction of it more.
const COPY_MARGIN_DIVISOR: u64 = 4;

/// The bytes a capture counts for the boot disk's copy against `manage.max_template_gib` and the free space, and
/// reserves while the copy runs: `allocated`, the chain's allocation, a quarter more and 64 MiB for qcow2's tables, but
/// never more than `disk_copy_limit`.
///
/// This is an estimate, not a bound. The allocation alone undershoots: a standalone copy writes every cluster that any
/// element of the chain holds in full, so a chain with a compressed element, such as a compressed cloud image, grows
/// when it is copied, by more than a quarter for a fresh VM from a compressed image (0.74 GiB of chain became 1.2 GiB
/// on the test bed). The copy is abandoned only when it passes `disk_limit`, which can be above this estimate by at
/// most the gap between the estimate and `disk_copy_limit`.
pub fn disk_space(allocated: u64, capacity: u64) -> u64 {
    allocated
        .saturating_add(allocated / COPY_MARGIN_DIVISOR)
        .saturating_add(image::QCOW2_METADATA_FLOOR)
        .min(disk_copy_limit(allocated, capacity))
}

/// The limit that a copy's size was held to, which a refusal names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyBound {
    /// The most a standalone copy of the boot disk can take (`disk_copy_limit`).
    DiskSize,
    /// The room left under `manage.max_template_gib`, which holds the cap in GiB.
    TemplateCap(u64),
    /// The most a UEFI variables file may hold (`MAX_VARS_BYTES`).
    Variables,
}

/// The bytes a copy may take before it is abandoned, and the limit that sets them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyLimit {
    pub bytes: u64,
    pub bound: CopyBound,
}

impl CopyLimit {
    /// The limit of a variables' copy: `bytes`, which is `Plan::vars_space`.
    pub fn variables(bytes: u64) -> Self {
        Self {
            bytes,
            bound: CopyBound::Variables,
        }
    }
}

/// The bytes the boot disk's copy may take before it is abandoned: the smaller of `disk_copy_limit` and `room`, the
/// space left under `manage.max_template_gib`. The room is the cap, less the template volumes in the pool (`used`), the
/// bytes that the imports and captures running have reserved (`in_flight`) and this capture's variables (`vars_space`).
///
/// The start checks already hold the estimate (`disk_space`) within the room, so the limit is never below the estimate.
/// Where the two bounds are equal, the disk's size is the one named.
pub fn disk_limit(
    m: &Manage,
    allocated: u64,
    capacity: u64,
    used: u64,
    in_flight: u64,
    vars_space: u64,
) -> CopyLimit {
    let room = template_cap(m)
        .saturating_sub(used)
        .saturating_sub(in_flight)
        .saturating_sub(vars_space);
    let largest = disk_copy_limit(allocated, capacity);
    if room < largest {
        CopyLimit {
            bytes: room,
            bound: CopyBound::TemplateCap(m.max_template_gib),
        }
    } else {
        CopyLimit {
            bytes: largest,
            bound: CopyBound::DiskSize,
        }
    }
}

/// Refuses a copy that took more than `limit`, so that the cap and the disk's own size hold.
///
/// # Errors
///
/// Fails when `allocated` passes `limit.bytes`, naming both and the limit that was passed.
pub fn check_copy_size(what: &str, allocated: u64, limit: CopyLimit) -> Result<()> {
    if allocated <= limit.bytes {
        return Ok(());
    }
    let took = image::gib_text(allocated);
    let most = image::gib_text(limit.bytes);
    match limit.bound {
        CopyBound::DiskSize => bail!(
            "{what} took {took} GiB, more than the {most} GiB that is the most a copy of this disk can take (its \
             virtual size, a thirty-second more and 64 MiB for qcow2's tables), so it was not kept"
        ),
        CopyBound::TemplateCap(gib) => bail!(
            "{what} took {took} GiB, more than the {most} GiB left under manage.max_template_gib = {gib} (the cap \
             less the agent-made templates, the imports and captures that were running, and the variables), so it was \
             not kept"
        ),
        CopyBound::Variables => bail!(
            "{what} took {allocated} bytes, more than the {} bytes (8 MiB) that a variables file may hold, so it was \
             not kept",
            limit.bytes
        ),
    }
}

/// The VM's boot disk, as its definition and its volume describe it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootDisk {
    /// The disk's target in the definition, such as `vda`.
    pub target: String,
    /// The driver type the definition names, such as `qcow2` or `raw`.
    pub definition_format: String,
    /// The format libvirt reports for the volume, after the pool was refreshed.
    pub volume_format: String,
    /// Whether the first 4 KiB of the disk begin with the qcow2 magic. Read only for a raw disk; false for any other.
    pub qcow2_magic: bool,
    /// The volume's capacity in bytes, which a VM made from the template gets as its disk's virtual size.
    pub capacity: u64,
    /// The bytes allocated to the volume and every volume of its backing chain. A standalone copy can take more, so
    /// the plan counts `disk_space` of it.
    pub allocated: u64,
}

/// What `check` needs to know to decide on one capture. Unit 19's `gather` reads it from libvirt, under the manage
/// lock and the capture lock, with the pool refreshed first.
#[derive(Debug)]
pub struct CaptureFacts {
    /// The VM's name, for the messages.
    pub vm: String,
    /// The name the template would get.
    pub name: String,
    /// The persistent owner element, from `manage::owner_of`: `None` for a VM this server did not create, which
    /// includes every VM that only `manage_vms` lists.
    pub owner: Option<Owner>,
    /// The owner's capture mark when `Mark::live` calls it live, `None` for no mark or a stale one. A mark that cannot
    /// be read is a refusal of the gatherer, because it cannot be called stale.
    pub live_mark: Option<Mark>,
    pub state: VmState,
    pub uefi: bool,
    /// The pool's `<vm>.vars` of a UEFI VM, `None` when the pool has none. Read for a UEFI VM only.
    pub vars: Option<VarsFile>,
    /// The SHA-256 of the file the owner's firmware record names, as `firmware::sha256_file` reads it now; `None`
    /// when the file cannot be read.
    pub code_sha256: Option<String>,
    /// The targets of every disk the definition marks writable and that is no CD-ROM, the boot disk included.
    pub writable_disks: Vec<String>,
    /// `None` when the definition has no boot disk.
    pub boot: Option<BootDisk>,
    /// The template volumes in the pool and the free space, as the import reads them.
    pub pool: PoolFacts,
    /// Whether an import or another capture in this process holds the name (`Reservations::holds_template`).
    pub name_held: bool,
    /// The bytes the imports and captures in flight may still write (`Reservations::template_bytes`).
    pub template_bytes: u64,
    /// `Connect::get_lib_version`.
    pub libvirt_version: u32,
}

/// The firmware code file a captured UEFI VM started with, which the template's record repeats.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirmwareRecord {
    pub code: String,
    pub sha256: String,
}

/// What a capture that passed `check` may do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The boot disk's target.
    pub boot_target: String,
    /// The bytes the capture counts and reserves for its copies: `disk_space` and `vars_space`. The caps and the free
    /// space were checked against it, and the reservation holds it. The boot disk's copy is abandoned at `disk_limit`,
    /// which can be above its share, so a copy can take more free space than the capture reserved.
    pub space: u64,
    /// The estimate of the boot disk's copy, which the start checks count and the reservation holds (`disk_space`).
    pub disk_space: u64,
    /// The size at which the boot disk's copy is abandoned, checked once the copy has finished: the smaller of the disk's
    /// largest standalone copy and the room left under `manage.max_template_gib` at check time (`disk_limit`). It is
    /// never below `disk_space`.
    pub disk_limit: CopyLimit,
    /// The share of `space` for the variables' copy: `MAX_VARS_BYTES` for a UEFI VM, 0 for a BIOS VM.
    pub vars_space: u64,
    /// The firmware record of a UEFI VM, from the owner element and never from a fresh match; `None` for BIOS.
    pub firmware: Option<FirmwareRecord>,
}

/// Refuses a libvirt older than 10.10, the oldest the server's templates support.
fn check_libvirt(version: u32) -> Result<()> {
    if version < tpm::MIN_LIBVIRT {
        bail!(
            "capturing a VM needs libvirt 10.10 or later, the oldest release that the templates the server makes \
             support; this host runs {}",
            tpm::version_text(version)
        );
    }
    Ok(())
}

/// The refusal for a VM that no create tool of this server made, which includes one that only `manage_vms` lists.
pub fn not_owned(vm: &str) -> anyhow::Error {
    anyhow!(
        "VM '{vm}' was not created by this server, so it cannot be captured; import its disk, or capture a copy that a \
         create tool made"
    )
}

/// Decides whether the VM in `facts` may be captured, and what the capture may take.
///
/// # Errors
///
/// Fails, with nothing changed and a message that names the cause, when: libvirt is older than 10.10; the VM is not
/// owned by this server; a live capture mark claims it; it is not shut off; it is UEFI without `<vm>.vars` or without
/// a firmware record, or the code file changed; it has a second writable disk, a writable disk that is not the boot
/// disk, no writable disk at all, or no boot disk; the boot disk's format differs between definition and volume, or a
/// raw boot disk starts with the qcow2 magic; the name is no hostname, a config template's, or in use; or `manage.max_templates`,
/// `manage.max_disk_gib`, `manage.max_template_gib` or the free space would be passed. A live mark fails with `Captured`.
pub fn check(facts: &CaptureFacts, config: &Config) -> Result<Plan> {
    check_libvirt(facts.libvirt_version)?;
    let vm = &facts.vm;
    let Some(owner) = &facts.owner else {
        return Err(not_owned(vm));
    };
    if let Some(mark) = &facts.live_mark {
        return Err(Captured {
            vm: vm.clone(),
            template: mark.template.clone(),
            capture_id: mark.capture_id.clone(),
        }
        .into());
    }
    if let VmState::Other(state) = &facts.state {
        bail!(
            "VM '{vm}' is {state}, not shut off; shut it down before capturing it, because a capture copies a stopped disk"
        );
    }
    let firmware = check_firmware(facts, owner)?;
    let boot = check_disks(facts)?;
    // The name and the caps are the import's own checks, so that a capture and an import refuse the same.
    let m = &config.manage;
    let name = &facts.name;
    check_template_name(m, name)?;
    check_name_free(config, &facts.pool.template_volumes, name)?;
    if facts.name_held {
        bail!(
            "an import or a capture of a template named '{name}' is under way in this server; wait for it to finish, \
             or choose another name"
        );
    }
    let used = usage_of(&facts.pool.template_volumes);
    check_template_count(m, &used)?;
    check_virtual_size(m, boot.capacity, "the boot disk's")?;
    let vars_space = if firmware.is_some() {
        MAX_VARS_BYTES
    } else {
        0
    };
    let disk = disk_space(boot.allocated, boot.capacity);
    let space = disk.saturating_add(vars_space);
    let holds = format!(
        "the boot disk, with its backing chain, holds {} GiB and its copy may take {} GiB{}",
        image::gib_text(boot.allocated),
        image::gib_text(disk),
        if vars_space == 0 {
            ""
        } else {
            ", and the variables may take 8 MiB"
        }
    );
    check_template_space(m, &used, facts.template_bytes, space, &holds)?;
    check_pool_free(space, facts.pool.free, &holds)?;
    let limit = disk_limit(
        m,
        boot.allocated,
        boot.capacity,
        used.bytes,
        facts.template_bytes,
        vars_space,
    );
    Ok(Plan {
        boot_target: boot.target.clone(),
        space,
        disk_space: disk,
        disk_limit: limit,
        vars_space,
        firmware,
    })
}

/// Refuses a variables file that libvirt could treat as an image, or that is no variables file.
///
/// The guest writes the file. Its XML must say `raw` with no backing store, its capacity must stay within
/// `MAX_VARS_BYTES`, and its first 4 KiB must carry no signature of an image or container that `image::check_head`
/// knows, which is qcow2 first of all, because libvirt probes a volume's format from its header at the next rescan and
/// a qcow2 header may name a backing file of the guest's choosing.
///
/// # Errors
///
/// Fails on each of those.
pub(crate) fn check_vars_file(name: &str, vars: &VarsFile) -> Result<()> {
    check_state_file("variables", name, vars, |capacity| {
        check_vars_capacity(name, capacity)
    })
}

/// Refuses a state file, named `noun` in the refusals, that a copy could read as something else than the bytes it
/// holds: libvirt must report it as raw with no backing store, `check_capacity` must accept its capacity, and its first
/// bytes must carry no signature of an image or container (`image::check_head` with the file forced raw). The guest
/// writes the variables, and a snapshot's copy of a VM's state files reads them as well.
///
/// # Errors
///
/// Fails on each of those, and for a file with no capacity or no first bytes, which it calls empty.
pub(crate) fn check_state_file(
    noun: &str,
    name: &str,
    file: &VarsFile,
    check_capacity: impl FnOnce(u64) -> Result<()>,
) -> Result<()> {
    if file.format != "raw" {
        bail!(
            "the {noun} volume {name} is '{}' as libvirt reports it, not raw, so a copy would read it as an image",
            file.format
        );
    }
    if let Some(backing) = &file.backing {
        bail!(
            "libvirt shows a backing file, {backing}, for the {noun} volume {name}, so a copy would follow it"
        );
    }
    if file.capacity == 0 || file.head.is_empty() {
        bail!("the {noun} volume {name} is empty");
    }
    check_capacity(file.capacity)?;
    image::check_head(&file.head, true, file.capacity)
        .with_context(|| format!("the {noun} volume {name} starts like an image or container"))?;
    Ok(())
}

/// Refuses a variables volume of more than `MAX_VARS_BYTES`.
///
/// # Errors
///
/// Fails when `capacity` passes the bound.
pub fn check_vars_capacity(name: &str, capacity: u64) -> Result<()> {
    if capacity > MAX_VARS_BYTES {
        bail!(
            "the variables volume {name} holds {capacity} bytes, more than the 8 MiB a UEFI variables file may hold"
        );
    }
    Ok(())
}

/// The firmware record of a UEFI VM, or `None` for BIOS.
///
/// # Errors
///
/// Fails for a UEFI VM without `<vm>.vars` in the pool, for variables that `check_vars_file` refuses, without a complete firmware record in its owner element, or
/// whose code file no longer has the recorded hash.
fn check_firmware(facts: &CaptureFacts, owner: &Owner) -> Result<Option<FirmwareRecord>> {
    if !facts.uefi {
        return Ok(None);
    }
    let vm = &facts.vm;
    let vars_name = crate::volnames::vars_name(vm);
    let Some(vars) = &facts.vars else {
        bail!(
            "UEFI VM '{vm}' has no {vars_name} in the pool, as a VM made before the variables moved there has not, so \
             its variables cannot be copied"
        );
    };
    check_vars_file(&vars_name, vars)?;
    let (Some(code), Some(recorded)) = (&owner.firmware_code, &owner.firmware_sha256) else {
        bail!(
            "UEFI VM '{vm}' has no firmware record in its owner element: the server records the code file at a VM's \
             first start and did not make this VM's first start"
        );
    };
    match &facts.code_sha256 {
        Some(now) if now == recorded => Ok(Some(FirmwareRecord {
            code: code.clone(),
            sha256: recorded.clone(),
        })),
        Some(_) => bail!(
            "the firmware code file {code} of UEFI VM '{vm}' has changed since its first start, so the variables might \
             not match it"
        ),
        None => bail!(
            "the firmware code file {code} of UEFI VM '{vm}' cannot be read, so its hash cannot be compared with the \
             record"
        ),
    }
}

/// The boot disk, once the disks pass.
///
/// # Errors
///
/// Fails for a second writable disk, for no boot disk, for no writable disk at all, for a writable disk that is not the
/// boot disk, for a format that differs between the definition and the volume, and for a raw disk that starts with the
/// qcow2 magic.
fn check_disks(facts: &CaptureFacts) -> Result<&BootDisk> {
    let vm = &facts.vm;
    if facts.writable_disks.len() > 1 {
        bail!(
            "VM '{vm}' has a second writable disk ({}); a template takes one disk, so detach the others first",
            facts.writable_disks.join(", ")
        );
    }
    let Some(boot) = &facts.boot else {
        bail!("VM '{vm}' has no boot disk to capture");
    };
    if facts.writable_disks.is_empty() {
        bail!(
            "VM '{vm}' has no writable disk; its boot disk {} is read-only, so it holds no system a template could \
             carry",
            boot.target
        );
    }
    // A copy of the boot disk drops any other writable disk's data, so a writable disk that is not the boot disk is
    // refused, as a second writable disk is.
    if facts.writable_disks != [boot.target.clone()] {
        bail!(
            "VM '{vm}' has a writable disk ({}) that is not the boot disk {}, which is not writable; a copy of the \
             boot disk would drop that disk's data",
            facts.writable_disks.join(", "),
            boot.target
        );
    }
    if boot.definition_format != boot.volume_format {
        bail!(
            "the boot disk {} of VM '{vm}' is '{}' in its definition and '{}' as libvirt reports the volume; the \
             formats differ, so the copy would read it wrongly",
            boot.target,
            boot.definition_format,
            boot.volume_format
        );
    }
    if boot.definition_format == "raw" && boot.qcow2_magic {
        bail!(
            "the raw boot disk {} of VM '{vm}' starts with the qcow2 magic; libvirt would read it as a qcow2 image \
             that names a backing file of the guest's choosing, so it is not captured",
            boot.target
        );
    }
    Ok(boot)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark() -> Mark {
        Mark {
            template: "t-base".into(),
            capture_id: "0b9f6c2e".into(),
            started: 1_000_000,
            uid: 1000,
            lock_path: lock_path(Some("/home/me".into()), "t-base").unwrap(),
        }
    }

    /// A probe with fixed answers and no files.
    struct Fixed {
        uid: u32,
        home: Option<&'static str>,
        held: Result<bool, &'static str>,
    }

    impl Fixed {
        fn mine(held: bool) -> Self {
            Self {
                uid: 1000,
                home: Some("/home/me"),
                held: Ok(held),
            }
        }
    }

    impl LockProbe for Fixed {
        fn uid(&self) -> u32 {
            self.uid
        }
        fn lock_path(&self, template: &str) -> Option<PathBuf> {
            lock_path(self.home.map(OsString::from), template)
        }
        fn held(&self, _path: &Path) -> Result<bool> {
            self.held.map_err(|e| anyhow!(e))
        }
    }

    #[test]
    fn a_mark_of_this_process_is_live_while_its_lock_is_held_and_stale_when_it_is_free() {
        let m = mark();
        // The age does not matter for such a mark: the lock says it all.
        let day = FOREIGN_MARK_SECS;
        assert!(m.live(m.started + 5 * day, &Fixed::mine(true)).unwrap());
        assert!(!m.live(m.started, &Fixed::mine(false)).unwrap());
    }

    #[test]
    fn a_mark_the_process_cannot_see_the_lock_of_is_live_for_24_hours() {
        let m = mark();
        let hour = 3600;
        let other_uid = Fixed {
            uid: 1001,
            ..Fixed::mine(false)
        };
        let other_home = Fixed {
            home: Some("/home/you"),
            ..Fixed::mine(false)
        };
        let no_home = Fixed {
            home: None,
            ..Fixed::mine(false)
        };
        for probe in [&other_uid, &other_home, &no_home] {
            // A free lock is no evidence here: the lock this probe would look at is not the capture's.
            assert!(m.live(m.started + 23 * hour, probe).unwrap());
            assert!(m.live(m.started + 24 * hour - 1, probe).unwrap());
            assert!(!m.live(m.started + 24 * hour, probe).unwrap());
            assert!(!m.live(m.started + 25 * hour, probe).unwrap());
        }
    }

    #[test]
    fn a_mark_from_the_future_is_live() {
        let m = mark();
        let probe = Fixed {
            uid: 1001,
            ..Fixed::mine(false)
        };
        assert!(m.live(m.started - 10, &probe).unwrap());
        let late = Mark {
            started: u64::MAX,
            ..m
        };
        assert!(late.live(0, &probe).unwrap());
    }

    #[test]
    fn a_probe_that_cannot_tell_fails_instead_of_calling_the_mark_stale() {
        let probe = Fixed {
            held: Err("permission denied"),
            ..Fixed::mine(false)
        };
        let e = mark().live(mark().started, &probe).unwrap_err();
        assert!(e.to_string().contains("permission denied"), "{e}");
    }

    #[test]
    fn the_encoding_round_trips_whatever_the_fields_hold() {
        let nasty = [
            "",
            "plain",
            "a:b",
            "100%",
            "%41",
            "it's",
            "say \"hi\"",
            "<vmm:owner a='b'/>",
            "a&b;c",
            "line\nbreak\ttab",
            "ünïcödé 日本",
            ":::",
        ];
        for text in nasty {
            let m = Mark {
                template: text.into(),
                capture_id: text.into(),
                lock_path: PathBuf::from(format!("/x/{text}")),
                ..mark()
            };
            let value = m.encode();
            assert_eq!(value.split(':').count(), 6, "{value}");
            assert!(
                value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b":%-._~".contains(&b)),
                "{value}"
            );
            assert_eq!(Mark::decode(&value).unwrap(), m, "{value}");
        }
    }

    #[test]
    fn a_path_that_is_not_utf8_survives_the_encoding() {
        let raw = OsString::from_vec(b"/home/\xff\xfe/capture.lock".to_vec());
        let m = Mark {
            lock_path: PathBuf::from(raw),
            ..mark()
        };
        assert_eq!(Mark::decode(&m.encode()).unwrap(), m);
    }

    #[test]
    fn a_value_that_encode_did_not_write_is_refused() {
        let good = mark().encode();
        let bad = [
            String::new(),
            "v1".into(),
            good.replacen("v1", "v2", 1),
            format!("{good}:extra"),
            good.replace("1000000", "soon"),
            good.replace(":1000:", ":-1:"),
            "v1:a:b:1:2:%4".into(),
            "v1:a:b:1:2:%zz".into(),
            "v1:%FF:b:1:2:/p".into(),
        ];
        for value in bad {
            assert!(Mark::decode(&value).is_err(), "{value:?} was accepted");
        }
    }

    #[test]
    fn the_capture_lock_sits_beside_the_management_lock_and_takes_only_safe_names() {
        let path = lock_path(Some("/home/me".into()), "t-base").unwrap();
        assert_eq!(
            path.parent().unwrap(),
            Path::new("/home/me/.cache/virtmanager-mcp")
        );
        for name in ["", ".hidden", "a/b", "..", "a b", "a\0b", "../x"] {
            assert_eq!(lock_path(Some("/home/me".into()), name), None, "{name:?}");
        }
        for home in [None, Some(OsString::new()), Some("home/me".into())] {
            assert_eq!(lock_path(home, "t-base"), None);
        }
    }

    /// The names `t-0`, `t-1`, … whose lock files are in `bucket_of`'s bucket, the first two that share one.
    fn two_names_in_one_bucket() -> (String, String) {
        let path = |name: &str| lock_path(Some("/home/me".into()), name).unwrap();
        let first = "t-first".to_string();
        let second = (0..10_000)
            .map(|i| format!("t-{i}"))
            .find(|name| *name != first && path(name) == path(&first))
            .expect("64 buckets hold two of 10000 names");
        (first, second)
    }

    #[test]
    fn the_lock_file_is_keyed_on_a_bounded_hash_of_the_name() {
        let path = |name: &str| lock_path(Some("/home/me".into()), name).unwrap();
        let file = |name: &str| {
            path(name)
                .file_name()
                .and_then(|f| f.to_str())
                .unwrap()
                .to_string()
        };
        // The file names a bucket and not the template, and the same name always gets the same file.
        assert!(
            file("t-base").starts_with("capture-")
                && file("t-base").ends_with(".lock")
                && !file("t-base").contains("t-base"),
            "{}",
            file("t-base")
        );
        assert_eq!(path("t-base"), path("t-base"));
        // However many names come, the files stay within the buckets, and the names spread over most of them.
        let files: std::collections::HashSet<PathBuf> =
            (0..5000).map(|i| path(&format!("t-{i}"))).collect();
        assert!(files.len() as u64 <= LOCK_BUCKETS, "{} files", files.len());
        assert!(
            files.len() as u64 > LOCK_BUCKETS / 2,
            "{} files",
            files.len()
        );
    }

    #[test]
    fn two_names_in_one_bucket_refuse_each_other_and_the_refusal_hides_the_home_directory() {
        let (first, second) = two_names_in_one_bucket();
        let home = std::env::temp_dir().join(format!(
            "virtmanager-mcp-capture-bucket-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home);
        let path = |name: &str| lock_path(Some(home.clone().into()), name).unwrap();
        let held = CaptureLock::take(&path(&first)).unwrap();
        // A collision reads as a held lock, which fails closed: the second capture waits, and a delete of that name
        // is refused, until the first capture ends.
        let err = CaptureLock::take(&path(&second)).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("another capture holds"), "{text}");
        assert!(
            !text.contains(home.to_str().unwrap()) && !text.contains(".lock"),
            "the refusal shows the lock path: {text}"
        );
        assert!(HostProbe.held(&path(&second)).unwrap());
        drop(held);
        drop(CaptureLock::take(&path(&second)).unwrap());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_refused_name_leaves_no_new_lock_file_beyond_the_buckets() {
        let home = std::env::temp_dir().join(format!(
            "virtmanager-mcp-capture-count-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home);
        let keeper =
            CaptureLock::take(&lock_path(Some(home.clone().into()), "t-keeper").unwrap()).unwrap();
        for i in 0..300 {
            let path = lock_path(Some(home.clone().into()), &format!("t-loop-{i}")).unwrap();
            // Either it takes the lock or the keeper's bucket refuses it; neither adds a file past the buckets.
            drop(CaptureLock::take(&path));
        }
        let dir = home.join(".cache").join("virtmanager-mcp");
        let files = std::fs::read_dir(&dir).unwrap().count() as u64;
        assert!(files <= LOCK_BUCKETS, "{files} lock files");
        drop(keeper);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn the_host_probe_sees_a_lock_held_through_another_open_of_the_file() {
        let dir =
            std::env::temp_dir().join(format!("virtmanager-mcp-capture-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("capture-t-x.lock");
        // No file: no capture holds it.
        assert!(!HostProbe.held(&path).unwrap());
        let holder = File::create(&path).unwrap();
        assert!(!HostProbe.held(&path).unwrap());
        holder.lock().unwrap();
        assert!(HostProbe.held(&path).unwrap());
        // The probe lets go again, so it does not keep a capture from taking the lock.
        holder.unlock().unwrap();
        assert!(!HostProbe.held(&path).unwrap());
        holder.try_lock().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_second_take_of_the_capture_lock_is_refused_and_a_dropped_one_is_free_again() {
        let dir = std::env::temp_dir().join(format!(
            "virtmanager-mcp-capture-take-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        // The directory does not exist yet: `take` makes it, for this account only.
        let path = dir.join("cache").join("capture-t-x.lock");
        let first = CaptureLock::take(&path).unwrap();
        assert_eq!(first.path(), path);
        assert!(HostProbe.held(&path).unwrap());
        let mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions();
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
            0o700
        );
        let err = CaptureLock::take(&path).unwrap_err();
        assert!(
            format!("{err:#}").contains("another capture holds"),
            "{err:#}"
        );
        // Another template's lock is another file.
        let other = CaptureLock::take(&dir.join("cache").join("capture-t-y.lock")).unwrap();
        drop(first);
        assert!(!HostProbe.held(&path).unwrap());
        let again = CaptureLock::take(&path).unwrap();
        drop((again, other));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_refusal_names_the_vm_the_template_and_the_capture() {
        let text = Captured {
            vm: "t-a".into(),
            template: "t-base".into(),
            capture_id: "0b9f".into(),
        }
        .to_string();
        assert!(
            text.contains("'t-a'") && text.contains("'t-base'") && text.contains("0b9f"),
            "{text}"
        );
    }

    const GIB: u64 = 1 << 30;

    fn config() -> Config {
        let mut config = Config::default();
        config.manage.disk_pool = "agent-vms".into();
        config.manage.agent_templates = true;
        config.manage.create = true;
        config
    }

    fn vol(name: &str, gib: u64) -> (String, u64) {
        (name.to_string(), gib * GIB)
    }

    fn bios_owner() -> Owner {
        Owner::default()
    }

    fn uefi_owner() -> Owner {
        Owner {
            firmware_code: Some("/usr/share/OVMF/OVMF_CODE_4M.fd".into()),
            firmware_sha256: Some("ab".repeat(32)),
            ..Owner::default()
        }
    }

    /// A VM that passes every check: owned, shut off, BIOS, one 10 GiB writable disk, a free name and room.
    fn bios() -> CaptureFacts {
        CaptureFacts {
            vm: "t-src".into(),
            name: "t-new".into(),
            owner: Some(bios_owner()),
            live_mark: None,
            state: VmState::ShutOff,
            uefi: false,
            vars: None,
            code_sha256: None,
            writable_disks: vec!["vda".into()],
            boot: Some(BootDisk {
                target: "vda".into(),
                definition_format: "qcow2".into(),
                volume_format: "qcow2".into(),
                qcow2_magic: false,
                capacity: 20 * GIB,
                allocated: 10 * GIB,
            }),
            pool: PoolFacts {
                template_volumes: vec![],
                free: 500 * GIB,
            },
            name_held: false,
            template_bytes: 0,
            libvirt_version: 12_000_000,
        }
    }

    /// A variables file as OVMF's 4M build makes it: raw, 528 KiB, and no image signature at its start.
    fn vars_file() -> VarsFile {
        VarsFile {
            format: "raw".into(),
            backing: None,
            capacity: 540_672,
            head: vec![0; 4096],
        }
    }

    fn uefi() -> CaptureFacts {
        CaptureFacts {
            owner: Some(uefi_owner()),
            uefi: true,
            vars: Some(vars_file()),
            code_sha256: Some("ab".repeat(32)),
            ..bios()
        }
    }

    /// The refusal's whole chain as text.
    fn refusal(facts: &CaptureFacts, config: &Config) -> String {
        format!("{:#}", check(facts, config).unwrap_err())
    }

    #[test]
    fn a_bios_vm_passes_with_a_plan_that_holds_the_space_estimate_and_no_firmware() {
        let plan = check(&bios(), &config()).unwrap();
        assert_eq!(
            plan,
            Plan {
                boot_target: "vda".into(),
                space: 12 * GIB + GIB / 2 + (64 << 20),
                disk_space: 12 * GIB + GIB / 2 + (64 << 20),
                disk_limit: CopyLimit {
                    bytes: disk_copy_limit(10 * GIB, 20 * GIB),
                    bound: CopyBound::DiskSize,
                },
                vars_space: 0,
                firmware: None,
            }
        );
    }

    #[test]
    fn the_estimate_is_the_chain_and_a_quarter_more_within_the_room_any_copy_of_the_disk_needs() {
        // A 10 GiB disk can take a thirty-second more, 320 MiB, and 64 MiB beyond that, whatever its chain holds.
        let limit = disk_copy_limit(2 * GIB, 10 * GIB);
        assert_eq!(limit, 10 * GIB + 10 * GIB / 32 + (64 << 20));
        // A chain that holds more than the disk's virtual size sets the floor, and an empty disk still has tables.
        assert_eq!(
            disk_copy_limit(12 * GIB, 10 * GIB),
            disk_copy_limit(12 * GIB, 12 * GIB)
        );
        assert_eq!(disk_copy_limit(0, 0), 64 << 20);
        assert_eq!(disk_copy_limit(u64::MAX, u64::MAX), u64::MAX);

        // The share is the chain, a quarter more and 64 MiB of tables.
        let share = disk_space(2 * GIB, 10 * GIB);
        assert_eq!(share, 2 * GIB + GIB / 2 + (64 << 20));
        // A chain near the disk's virtual size is held to what any copy of the disk can take, never more.
        assert_eq!(disk_space(9 * GIB, 10 * GIB), limit);
        assert_eq!(disk_space(0, 0), 64 << 20);
        assert_eq!(disk_space(u64::MAX, u64::MAX), u64::MAX);
    }

    /// The test bed's fresh VM from the compressed `debian13-uefi` template: 0.74 GiB in its chain and a 3 GiB disk.
    fn debian() -> CaptureFacts {
        let mut facts = uefi();
        facts.boot = Some(BootDisk {
            allocated: GIB * 74 / 100,
            capacity: 3 * GIB,
            ..facts.boot.take().unwrap()
        });
        facts
    }

    #[test]
    fn a_copy_over_the_estimate_and_under_both_limits_is_kept() {
        let mut config = config();
        config.manage.max_template_gib = 4;
        let plan = check(&debian(), &config).unwrap();
        let estimate = disk_space(GIB * 74 / 100, 3 * GIB);
        let copy = GIB * 12 / 10;
        assert!(copy > estimate, "the copy is over the estimate");
        assert_eq!(plan.disk_space, estimate, "the estimate is unchanged");
        assert_eq!(plan.disk_limit.bound, CopyBound::DiskSize);
        assert_eq!(
            plan.disk_limit.bytes,
            disk_copy_limit(GIB * 74 / 100, 3 * GIB)
        );
        check_copy_size("the boot disk's copy", copy, plan.disk_limit).unwrap();
        // The estimate still sets what the capture reserves, and the limit is never below it.
        assert_eq!(plan.space, estimate + MAX_VARS_BYTES);
        assert!(plan.disk_limit.bytes >= plan.disk_space);
    }

    #[test]
    fn the_start_checks_count_the_estimate_and_not_the_limit() {
        let mut config = config();
        config.manage.max_template_gib = 1;
        // The estimate, 0.99 GiB with the variables, fits the cap of 1 GiB.
        let plan = check(&debian(), &config).unwrap();
        assert_eq!(
            plan.space,
            disk_space(GIB * 74 / 100, 3 * GIB) + MAX_VARS_BYTES
        );
        // Half a GiB reserved by a running import leaves the estimate over the cap, and the estimate is what refuses.
        let facts = CaptureFacts {
            template_bytes: GIB / 2,
            ..debian()
        };
        let msg = refusal(&facts, &config);
        assert!(msg.contains("manage.max_template_gib = 1"), "{msg}");
        // The free space is checked against the estimate too: one byte short of it refuses, and it passes.
        config.manage.max_template_gib = 100;
        let mut facts = debian();
        facts.pool.free = plan.space - 1;
        assert!(refusal(&facts, &config).contains("free"));
        facts.pool.free = plan.space;
        check(&facts, &config).unwrap();
    }

    #[test]
    fn a_copy_over_the_room_under_the_template_cap_is_abandoned_naming_the_cap() {
        let mut config = config();
        config.manage.max_template_gib = 10;
        // 6 GiB of templates on disk and 2 GiB reserved by a running import leave 2 GiB, less the variables' 8 MiB.
        let facts = CaptureFacts {
            template_bytes: 2 * GIB,
            pool: PoolFacts {
                template_volumes: vec![vol("tpl@a.qcow2", 6), vol("tpl@a.meta", 0)],
                free: 500 * GIB,
            },
            ..debian()
        };
        let plan = check(&facts, &config).unwrap();
        let room = 2 * GIB - MAX_VARS_BYTES;
        assert_eq!(
            plan.disk_limit,
            CopyLimit {
                bytes: room,
                bound: CopyBound::TemplateCap(10)
            }
        );
        check_copy_size("the boot disk's copy", room, plan.disk_limit).unwrap();
        let msg = format!(
            "{:#}",
            check_copy_size("the boot disk's copy", room + 1, plan.disk_limit).unwrap_err()
        );
        assert!(
            msg.contains("manage.max_template_gib = 10")
                && msg.contains("the boot disk's copy took 1.99 GiB")
                && !msg.contains("quarter"),
            "{msg}"
        );
        // Each share the cap gives up lowers the room by exactly that, and a used-up cap leaves none.
        let room_with = |used: u64, in_flight: u64, vars: u64| {
            disk_limit(&config.manage, GIB, 20 * GIB, used, in_flight, vars).bytes
        };
        assert_eq!(room_with(6 * GIB, 2 * GIB, 8 << 20), 2 * GIB - (8 << 20));
        assert_eq!(room_with(6 * GIB, 0, 8 << 20), 4 * GIB - (8 << 20));
        assert_eq!(room_with(6 * GIB, 2 * GIB, 0), 2 * GIB);
        assert_eq!(room_with(0, 2 * GIB, 8 << 20), 8 * GIB - (8 << 20));
        assert_eq!(room_with(10 * GIB, 2 * GIB, 8 << 20), 0);
    }

    #[test]
    fn a_copy_over_the_disks_largest_size_is_abandoned_naming_the_disk() {
        let mut config = config();
        config.manage.max_template_gib = 100;
        let plan = check(&debian(), &config).unwrap();
        let largest = 3 * GIB + 3 * GIB / 32 + (64 << 20);
        assert_eq!(plan.disk_limit.bytes, largest);
        check_copy_size("the boot disk's copy", largest, plan.disk_limit).unwrap();
        let msg = format!(
            "{:#}",
            check_copy_size("the boot disk's copy", largest + 1, plan.disk_limit).unwrap_err()
        );
        assert!(
            msg.contains("copy of this disk can take") && !msg.contains("max_template_gib"),
            "{msg}"
        );
        // Where the room and the disk's size are equal, the disk's size is named.
        let at = disk_limit(&config.manage, GIB, 3 * GIB, 100 * GIB - largest, 0, 0);
        assert_eq!(
            at,
            CopyLimit {
                bytes: largest,
                bound: CopyBound::DiskSize
            }
        );
    }

    #[test]
    fn a_variables_copy_over_its_bound_is_abandoned_naming_the_variables() {
        let limit = CopyLimit::variables(MAX_VARS_BYTES);
        check_copy_size("the variables' copy", MAX_VARS_BYTES, limit).unwrap();
        let msg = format!(
            "{:#}",
            check_copy_size("the variables' copy", MAX_VARS_BYTES + 1, limit).unwrap_err()
        );
        assert!(msg.contains("variables file may hold"), "{msg}");
    }

    #[test]
    fn a_uefi_vm_passes_with_its_firmware_record_taken_from_the_owner_element() {
        let plan = check(&uefi(), &config()).unwrap();
        assert_eq!(
            plan,
            Plan {
                boot_target: "vda".into(),
                space: 12 * GIB + GIB / 2 + (64 << 20) + MAX_VARS_BYTES,
                disk_space: 12 * GIB + GIB / 2 + (64 << 20),
                disk_limit: CopyLimit {
                    bytes: disk_copy_limit(10 * GIB, 20 * GIB),
                    bound: CopyBound::DiskSize,
                },
                vars_space: MAX_VARS_BYTES,
                firmware: Some(FirmwareRecord {
                    code: "/usr/share/OVMF/OVMF_CODE_4M.fd".into(),
                    sha256: "ab".repeat(32),
                }),
            }
        );
    }

    fn with_vars(vars: VarsFile) -> CaptureFacts {
        CaptureFacts {
            vars: Some(vars),
            ..uefi()
        }
    }

    #[test]
    fn a_variables_file_that_libvirt_reads_as_an_image_or_gives_a_backing_store_is_refused() {
        // A guest with Secure Boot off writes the header of a qcow2 that names a backing file into its flash; after a
        // rescan libvirt probes the volume as that image, and a copy would follow the backing file.
        let qcow2 = VarsFile {
            format: "qcow2".into(),
            ..vars_file()
        };
        let msg = refusal(&with_vars(qcow2), &config());
        assert!(
            msg.contains("t-src.vars") && msg.contains("qcow2") && msg.contains("raw"),
            "{msg}"
        );
        let backed = VarsFile {
            backing: Some("/etc/shadow".into()),
            ..vars_file()
        };
        let msg = refusal(&with_vars(backed), &config());
        assert!(
            msg.contains("t-src.vars")
                && msg.contains("backing file")
                && msg.contains("/etc/shadow"),
            "{msg}"
        );
        check(&with_vars(vars_file()), &config()).unwrap();
    }

    #[test]
    fn a_variables_file_above_8_mib_is_refused_and_one_at_the_bound_passes() {
        let at = VarsFile {
            capacity: MAX_VARS_BYTES,
            ..vars_file()
        };
        check(&with_vars(at), &config()).unwrap();
        let over = VarsFile {
            capacity: MAX_VARS_BYTES + 1,
            ..vars_file()
        };
        let msg = refusal(&with_vars(over), &config());
        assert!(msg.contains("t-src.vars") && msg.contains("8 MiB"), "{msg}");
    }

    #[test]
    fn a_variables_file_that_starts_with_an_image_or_container_signature_is_refused() {
        let at = |offset: usize, bytes: &[u8]| {
            let mut head = vec![0; 4096];
            head[offset..offset + bytes.len()].copy_from_slice(bytes);
            VarsFile {
                head,
                ..vars_file()
            }
        };
        for (what, vars) in [
            ("qcow2", at(0, b"QFI\xfb")),
            ("VMDK", at(0, b"KDMV")),
            ("QED", at(0, b"QED\0")),
            ("VHD", at(0, b"conectix")),
            ("VHDX", at(0, b"vhdxfile")),
            ("VDI", at(64, &[0x7f, 0x10, 0xda, 0xbe])),
            ("LUKS", at(0, b"LUKS\xba\xbe")),
            ("gzip", at(0, &[0x1f, 0x8b])),
            ("zstd", at(0, &[0x28, 0xb5, 0x2f, 0xfd])),
        ] {
            let msg = refusal(&with_vars(vars), &config());
            assert!(
                msg.contains("t-src.vars") && msg.contains(what),
                "{what}: {msg}"
            );
        }
    }

    #[test]
    fn the_variables_bound_is_part_of_a_uefi_capture_space() {
        let mut tight = config();
        let disk = disk_space(10 * GIB, 20 * GIB);
        // The disk alone fits the free space, the disk and the variables bound do not.
        let mut facts = uefi();
        facts.pool.free = disk + MAX_VARS_BYTES - 1;
        let msg = refusal(&facts, &tight);
        assert!(msg.contains("free"), "{msg}");
        facts.pool.free = disk + MAX_VARS_BYTES;
        check(&facts, &tight).unwrap();
        // A BIOS VM has no variables to count.
        let mut bios_facts = bios();
        bios_facts.pool.free = disk;
        check(&bios_facts, &tight).unwrap();
        // The same holds for the template cap, which counts the whole copy.
        tight.manage.max_template_gib = 13;
        let in_flight = 13 * GIB - disk;
        let bios_facts = CaptureFacts {
            template_bytes: in_flight,
            ..bios()
        };
        check(&bios_facts, &tight).unwrap();
        let facts = CaptureFacts {
            template_bytes: in_flight,
            ..uefi()
        };
        let msg = refusal(&facts, &tight);
        assert!(msg.contains("max_template_gib"), "{msg}");
    }

    #[test]
    fn a_vm_without_an_owner_element_is_refused_even_when_manage_vms_lists_it() {
        let facts = CaptureFacts {
            owner: None,
            ..bios()
        };
        let mut config = config();
        config.manage.manage_vms = vec!["t-src".into()];
        let msg = refusal(&facts, &config);
        assert!(
            msg.contains("'t-src'") && msg.contains("not created by this server"),
            "{msg}"
        );
    }

    #[test]
    fn a_vm_under_a_live_capture_mark_is_refused_naming_the_template_and_the_capture() {
        let facts = CaptureFacts {
            live_mark: Some(mark()),
            ..bios()
        };
        let err = check(&facts, &config()).unwrap_err();
        let captured = err.downcast_ref::<Captured>().expect("a Captured refusal");
        assert_eq!(captured.template, "t-base");
        let msg = err.to_string();
        assert!(
            msg.contains("being captured into template 't-base'") && msg.contains("0b9f6c2e"),
            "{msg}"
        );
    }

    #[test]
    fn a_vm_that_is_not_shut_off_is_refused_naming_its_state() {
        let facts = CaptureFacts {
            state: VmState::Other("running".into()),
            ..bios()
        };
        let msg = refusal(&facts, &config());
        assert!(
            msg.contains("is running") && msg.contains("shut off"),
            "{msg}"
        );
    }

    #[test]
    fn a_uefi_vm_without_a_variables_file_in_the_pool_is_refused() {
        let facts = CaptureFacts {
            vars: None,
            ..uefi()
        };
        let msg = refusal(&facts, &config());
        assert!(
            msg.contains("t-src.vars") && msg.contains("made before"),
            "{msg}"
        );
    }

    #[test]
    fn a_uefi_vm_without_a_complete_firmware_record_is_refused() {
        let none = Owner::default();
        let code_only = Owner {
            firmware_sha256: None,
            ..uefi_owner()
        };
        let hash_only = Owner {
            firmware_code: None,
            ..uefi_owner()
        };
        for owner in [none, code_only, hash_only] {
            let facts = CaptureFacts {
                owner: Some(owner),
                ..uefi()
            };
            let msg = refusal(&facts, &config());
            assert!(
                msg.contains("no firmware record") && msg.contains("first start"),
                "{msg}"
            );
        }
    }

    #[test]
    fn a_uefi_vm_whose_firmware_code_file_changed_or_cannot_be_read_is_refused() {
        let changed = CaptureFacts {
            code_sha256: Some("cd".repeat(32)),
            ..uefi()
        };
        let msg = refusal(&changed, &config());
        assert!(
            msg.contains("OVMF_CODE_4M.fd") && msg.contains("has changed since"),
            "{msg}"
        );
        let unreadable = CaptureFacts {
            code_sha256: None,
            ..uefi()
        };
        let msg = refusal(&unreadable, &config());
        assert!(
            msg.contains("OVMF_CODE_4M.fd") && msg.contains("cannot be read"),
            "{msg}"
        );
    }

    #[test]
    fn a_bios_vm_needs_no_firmware_record_and_no_variables_file() {
        // A stray record or hash on a BIOS VM changes nothing.
        let facts = CaptureFacts {
            owner: Some(uefi_owner()),
            code_sha256: Some("cd".repeat(32)),
            ..bios()
        };
        assert_eq!(check(&facts, &config()).unwrap().firmware, None);
    }

    #[test]
    fn a_second_writable_disk_is_refused_naming_the_disks() {
        let facts = CaptureFacts {
            writable_disks: vec!["vda".into(), "vdb".into()],
            ..bios()
        };
        let msg = refusal(&facts, &config());
        assert!(
            msg.contains("second writable disk") && msg.contains("vda, vdb"),
            "{msg}"
        );
    }

    #[test]
    fn a_vm_without_a_boot_disk_is_refused() {
        let facts = CaptureFacts {
            boot: None,
            writable_disks: vec![],
            ..bios()
        };
        let msg = refusal(&facts, &config());
        assert!(msg.contains("no boot disk"), "{msg}");
    }

    #[test]
    fn a_boot_disk_whose_format_differs_between_definition_and_volume_is_refused() {
        let mut facts = bios();
        facts.boot.as_mut().unwrap().definition_format = "raw".into();
        let msg = refusal(&facts, &config());
        assert!(
            msg.contains("'raw'") && msg.contains("'qcow2'") && msg.contains("differ"),
            "{msg}"
        );
    }

    #[test]
    fn a_raw_boot_disk_that_starts_with_the_qcow2_magic_is_refused() {
        let mut facts = bios();
        let boot = facts.boot.as_mut().unwrap();
        boot.definition_format = "raw".into();
        boot.volume_format = "raw".into();
        check(&facts, &config()).unwrap();
        facts.boot.as_mut().unwrap().qcow2_magic = true;
        let msg = refusal(&facts, &config());
        assert!(
            msg.contains("raw") && msg.contains("qcow2 magic") && msg.contains("backing file"),
            "{msg}"
        );
    }

    #[test]
    fn a_name_that_is_no_hostname_or_that_a_config_template_uses_is_refused() {
        let facts = CaptureFacts {
            name: "T_new".into(),
            ..bios()
        };
        let msg = refusal(&facts, &config());
        assert!(
            msg.contains("lowercase letters") && msg.contains("'T_new'"),
            "{msg}"
        );
        let mut with_config = config();
        with_config.manage.templates.insert(
            "t-new".into(),
            toml::from_str("volume = \"tpl-debian.qcow2\"").unwrap(),
        );
        let msg = refusal(&bios(), &with_config);
        assert!(
            msg.contains("'t-new'") && msg.contains("template in the server's config"),
            "{msg}"
        );
    }

    #[test]
    fn a_name_whose_record_or_volume_is_in_the_pool_is_refused_as_the_import_would() {
        let mut facts = bios();
        facts.pool.template_volumes = vec![vol("tpl@t-new.meta", 0)];
        let msg = refusal(&facts, &config());
        assert!(
            msg.contains("'t-new' exists already") && !msg.contains("vol-delete"),
            "{msg}"
        );
        for volume in ["tpl@t-new.qcow2", "tpl@t-new.img", "tpl@t-new.vars"] {
            facts.pool.template_volumes = vec![vol(volume, 1)];
            let msg = refusal(&facts, &config());
            assert!(
                msg.contains(volume)
                    && msg.contains("vol-delete")
                    && msg.contains("without a record"),
                "{volume}: {msg}"
            );
        }
        // Another template's volumes leave the name free.
        facts.pool.template_volumes = vec![vol("tpl@t-news.meta", 1), vol("tpl@t-ne.qcow2", 1)];
        check(&facts, &config()).unwrap();
    }

    #[test]
    fn a_name_that_an_import_in_flight_holds_is_refused() {
        let facts = CaptureFacts {
            name_held: true,
            ..bios()
        };
        let msg = refusal(&facts, &config());
        assert!(
            msg.contains("'t-new'") && msg.contains("import") && msg.contains("under way"),
            "{msg}"
        );
    }

    #[test]
    fn the_template_count_is_refused_at_max_templates_and_not_below() {
        let mut config = config();
        config.manage.max_templates = 2;
        let mut facts = bios();
        facts.pool.template_volumes = vec![vol("tpl@a.meta", 0)];
        check(&facts, &config).unwrap();
        // A record-less volume and a building record count as templates too.
        facts.pool.template_volumes = vec![vol("tpl@a.meta", 0), vol("tpl@b.img", 1)];
        let msg = refusal(&facts, &config);
        assert!(
            msg.contains("holds 2 agent-made templates")
                && msg.contains("manage.max_templates = 2"),
            "{msg}"
        );
    }

    #[test]
    fn the_space_cap_counts_templates_on_disk_imports_in_flight_and_the_boot_disk_with_its_chain() {
        let mut config = config();
        config.manage.max_template_gib = 20;
        let mut facts = bios();
        facts.pool.template_volumes = vec![vol("tpl@a.qcow2", 6), vol("tpl@a.meta", 0)];
        facts.template_bytes = 4 * GIB - (64 << 20);
        facts.boot.as_mut().unwrap().allocated = 8 * GIB;
        // 6 on disk, 4 less 64 MiB in flight, and 8 for the chain with a quarter and 64 MiB more for the copy make
        // exactly the cap, which passes.
        check(&facts, &config).unwrap();
        facts.boot.as_mut().unwrap().allocated = 8 * GIB + 4;
        let msg = refusal(&facts, &config);
        assert!(
            msg.contains("occupy 6.00 GiB")
                && msg.contains("imports that are running have reserved 3.94 GiB")
                && msg.contains("boot disk, with its backing chain, holds 8.00 GiB and its copy may take 10.06 GiB")
                && msg.contains("manage.max_template_gib = 20"),
            "{msg}"
        );
    }

    #[test]
    fn the_copy_must_fit_the_free_space_for_an_ordinary_user() {
        let mut facts = bios();
        // The chain holds 10 GiB, so the copy may take 12.5 GiB and 64 MiB.
        facts.pool.free = 12 * GIB + GIB / 2 + (64 << 20);
        check(&facts, &config()).unwrap();
        facts.pool.free -= 1;
        let msg = refusal(&facts, &config());
        assert!(
            msg.contains("boot disk")
                && msg.contains("free for an ordinary user")
                && msg.contains("12.56 GiB"),
            "{msg}"
        );
    }

    #[test]
    fn a_libvirt_older_than_10_10_is_refused_naming_the_version() {
        let facts = CaptureFacts {
            libvirt_version: 10_009_999,
            ..bios()
        };
        let msg = refusal(&facts, &config());
        assert!(
            msg.contains("libvirt 10.10 or later")
                && msg.contains("10.9.999")
                && !msg.contains("variables"),
            "{msg}"
        );
        let edge = CaptureFacts {
            libvirt_version: 10_010_000,
            ..bios()
        };
        check(&edge, &config()).unwrap();
    }

    #[test]
    fn a_writable_disk_that_is_not_the_boot_disk_is_refused_so_its_data_is_not_dropped() {
        // The boot disk is read-only and a data disk is writable: a copy of the boot disk would lose the data disk.
        let facts = CaptureFacts {
            writable_disks: vec!["vdb".into()],
            ..bios()
        };
        let msg = refusal(&facts, &config());
        assert!(
            msg.contains("boot disk vda") && msg.contains("vdb") && msg.contains("not writable"),
            "{msg}"
        );
        // A VM whose only writable disk is the boot disk passes.
        check(&bios(), &config()).unwrap();
    }

    #[test]
    fn a_vm_with_no_writable_disk_is_refused_because_its_boot_disk_is_a_read_only_one() {
        // With every writable disk detached, the lowest-ordered `device='disk'` can be the read-only seed disk, and a
        // copy of that is no system.
        let read_only = CaptureFacts {
            writable_disks: vec![],
            ..bios()
        };
        let msg = refusal(&read_only, &config());
        assert!(
            msg.contains("no writable disk") && msg.contains("vda"),
            "{msg}"
        );
    }

    #[test]
    fn the_virtual_size_is_refused_above_max_disk_gib_and_passes_at_it() {
        let mut config = config();
        config.manage.max_disk_gib = 32;
        let mut facts = bios();
        facts.boot.as_mut().unwrap().capacity = 32 * GIB;
        check(&facts, &config).unwrap();
        facts.boot.as_mut().unwrap().capacity = 32 * GIB + 1;
        let msg = refusal(&facts, &config);
        assert!(
            msg.contains("boot disk")
                && msg.contains("manage.max_disk_gib = 32")
                && msg.contains("32.00"),
            "{msg}"
        );
    }
}
