//! VM management: creating, deleting and reconfiguring VMs, and snapshots.
//!
//! VMs created here carry a metadata element in the `OWNER_NS` namespace. That
//! marker is what makes them accessible, power-controllable and manageable without
//! being listed in the config file.

use std::ffi::OsString;
use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::ops::Deref;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use virt::connect::Connect;
use virt::domain::Domain;
use virt::domain_snapshot::DomainSnapshot;
use virt::error::ErrorNumber;
use virt::network::Network;
use virt::storage_pool::StoragePool;
use virt::storage_vol::StorageVol;
use virt::stream::Stream;
use virt::sys;

use crate::capture::{Captured, HostProbe, LockProbe, Mark};
use crate::config::{Config, Firmware, GuestOs, Manage, OnCrash, SecureBoot, Seed, is_hostname};
use crate::firmware;
use crate::graphics::{self, DisplayKind};
use crate::hypervisor::{self, Hypervisor};
use crate::image::{self, ForcedFormat, Format, Source};
use crate::record;
use crate::seed;
use crate::shutdown::Shutdown;
use crate::templates::{self, DiskFormat};
use crate::tpm::{self, SwtpmIds};
use crate::volnames;

use snapshot_state::{PoolVolumes, StateVolumes};

pub(crate) mod import;
mod reset_tpm;
mod snapshot_revert;
mod snapshot_state;
mod template_capture;
mod template_delete;

pub use import::{NewTemplate, PreparedImport, prepare_import};
pub use template_capture::{NewCapture, PreparedCapture, prepare_capture};
pub use template_delete::delete_template;

/// XML namespace of the metadata element that marks VMs created by this server.
const OWNER_NS: &str = "http://virtmanager-mcp/owner/1";

/// Undefining a VM also removes its managed save, snapshot and checkpoint metadata, NVRAM and TPM state.
const UNDEFINE_FLAGS: u32 = sys::VIR_DOMAIN_UNDEFINE_MANAGED_SAVE
    | sys::VIR_DOMAIN_UNDEFINE_SNAPSHOTS_METADATA
    | sys::VIR_DOMAIN_UNDEFINE_CHECKPOINTS_METADATA
    | sys::VIR_DOMAIN_UNDEFINE_NVRAM
    | sys::VIR_DOMAIN_UNDEFINE_TPM;

/// The host files a VM's definition names that libvirt would delete on undefine and that are not the VM's own `<vm>.tpm`
/// and `<vm>.vars` in `manage.disk_pool`: TPM state and the UEFI variables file. A delete keeps them, because deletion
/// removes only what the server made for the VM in the pool, and a path in the pool that the definition names by hand,
/// such as another VM's file or a template's, is not that.
#[derive(Debug, Default)]
struct KeptOutside {
    /// TPM state paths, as `tpm::state_outside_pool` lists them.
    tpm: Vec<String>,
    /// The UEFI variables file, as `firmware::nvram_outside_pool` names it.
    nvram: Option<String>,
}

impl KeptOutside {
    /// What `inactive_xml`, the definition of VM `vm`, names besides the VM's own files in `pool_dir`.
    fn of(inactive_xml: &str, pool_dir: Option<&Path>, vm: &str) -> Result<Self> {
        Ok(Self {
            tpm: tpm::state_outside_pool(inactive_xml, pool_dir, vm)?,
            nvram: firmware::nvram_outside_pool(inactive_xml, pool_dir, vm)?,
        })
    }

    /// The flags to undefine the VM: `UNDEFINE_FLAGS`, except that libvirt keeps each kind of file listed here.
    fn undefine_flags(&self) -> u32 {
        let mut flags = UNDEFINE_FLAGS;
        if !self.tpm.is_empty() {
            flags = (flags & !sys::VIR_DOMAIN_UNDEFINE_TPM) | sys::VIR_DOMAIN_UNDEFINE_KEEP_TPM;
        }
        if self.nvram.is_some() {
            flags = (flags & !sys::VIR_DOMAIN_UNDEFINE_NVRAM) | sys::VIR_DOMAIN_UNDEFINE_KEEP_NVRAM;
        }
        flags
    }

    /// The report text naming the kept files, empty when there are none. A kept file may lie in the pool, as another
    /// VM's or a template's, so the text says why it stays and not where it is.
    fn note(&self) -> String {
        let mut note = String::new();
        if !self.tpm.is_empty() {
            note.push_str(&format!(
                "; left TPM state in place, because it is not this VM's own file in manage.disk_pool: {}",
                self.tpm.join(", ")
            ));
        }
        if let Some(nvram) = &self.nvram {
            note.push_str(&format!(
                "; left UEFI variables in place, because they are not this VM's own file in manage.disk_pool: {nvram}"
            ));
        }
        note
    }
}

/// How long an operation waits for another holder to release the management lock.
pub(crate) const LOCK_WAIT: Duration = Duration::from_secs(30);

/// Takes the management lock, so that a limit checked here, such as `max_vms`, still holds when the operation acts.
/// The lock is an exclusive `flock` on a lock file. Every open of the file has its own lock, so it excludes other
/// threads of this process as well as other server processes and `sweep` commands of this account. It is released
/// when the returned guard is dropped or the process dies.
fn lock() -> Result<Held> {
    lock_file(&lock_path(std::env::var_os("HOME"))?, LOCK_WAIT)
}

/// A held management lock, released on drop. The release is explicit: a child that another thread forks meanwhile
/// shares the open file, and closing ours alone would leave the lock held until that child execs.
#[derive(Debug)]
pub struct Held(File);

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// The lock file, `~/.cache/virtmanager-mcp/manage.lock`. It depends only on the home directory, which every process
/// of one account shares, so a server and a `sweep` timer that lacks a login session's variables find the same file.
fn lock_path(home: Option<OsString>) -> Result<PathBuf> {
    let home = home
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| {
            anyhow!("cannot place the management lock file: HOME is not an absolute path")
        })?;
    Ok(home
        .join(".cache")
        .join("virtmanager-mcp")
        .join("manage.lock"))
}

/// Opens `path`, creating it and its directory for this account only, and locks it exclusively, waiting up to `wait`
/// for another holder to let go.
fn lock_file(path: &Path, wait: Duration) -> Result<Held> {
    if let Some(dir) = path.parent() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("creating {}", dir.display()))?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("opening the management lock file {}", path.display()))?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Held(file)),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(TryLockError::WouldBlock) => bail!(
                "another virtmanager-mcp operation has held the management lock {} for over {} s; try again once it \
                 ends",
                path.display(),
                wait.as_secs()
            ),
            Err(TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("locking {}", path.display()));
            }
        }
    }
}

/// Where the management lock comes from, so that tests can take it on a temporary file with a short wait.
pub trait Locker {
    /// Takes the lock, waiting for another holder as `lock_file` does.
    ///
    /// # Errors
    ///
    /// Fails when the lock is not free in time or its file cannot be opened.
    fn acquire(&self) -> Result<Held>;
}

/// The management lock of this account, the only `Locker` outside tests. Only `lock_for_change`, `lock_for_create`
/// and `start_guard` name it, which a source test in this file holds them to.
struct HomeLock;

impl Locker for HomeLock {
    fn acquire(&self) -> Result<Held> {
        lock()
    }
}

/// What a call that changes a VM checks under the lock, beyond the capture mark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checks {
    /// The capture mark alone. Delete, reset and expiry use it, so that a journal never keeps a VM alive, and each
    /// removes the journal with the VM's other volumes. Stop uses it too: it writes no state, and a VM that runs while
    /// a journal exists must stay stoppable, because the revert, the abandon and delete ask for that. `snapshot_revert`
    /// uses it and reads the journal itself, because it is the call that completes or rolls back a journal.
    Mark,
    /// The capture mark and the journal of a revert that was cut short, which refuses the call and names the snapshot.
    /// Every other call that changes a VM uses it.
    MarkAndJournal,
}

/// The VM a call that changes it acts on, as the call has it.
pub enum Target<'a> {
    /// A name, through `Hypervisor::manage_domain`.
    Managed(&'a str),
    /// A name, through `Hypervisor::power_domain`, which also reaches VMs in `power_vms` that the server does not
    /// manage.
    Powered(&'a str),
    /// A UUID, with no check of the allow-lists: the expiry sweep and the firmware record make their own.
    Uuid(&'a str),
    /// A domain the caller already looked up.
    Domain(&'a Domain),
}

/// A domain that `Changing` owns or borrows from its caller.
pub enum DomRef<'a> {
    Owned(Domain),
    Borrowed(&'a Domain),
}

impl Deref for DomRef<'_> {
    type Target = Domain;

    fn deref(&self) -> &Domain {
        match self {
            DomRef::Owned(dom) => dom,
            DomRef::Borrowed(dom) => dom,
        }
    }
}

/// A VM that a call may change: it is under no live capture, and the management lock is held when the VM has an owner
/// element. A function below the entry point takes `&Changing`, or `&Held` where the guard is all it needs, as proof of
/// the lock, and never takes the lock again: a second take in one process waits `LOCK_WAIT` and fails.
pub struct Changing<'a> {
    pub dom: DomRef<'a>,
    /// The management lock, or `None` for a VM without an owner element, which the call changes without it. A function
    /// that needs the lock gets it only by handling the `None`.
    pub guard: Option<Held>,
}

/// What `lock_checked` and `check_unlocked` need of a VM, apart so that tests need no libvirt.
trait CaptureSubject {
    /// The VM's name, for the refusal.
    fn name(&self) -> String;
    /// The owner element of the persistent definition, or `None` when it has none. It is the persistent one, not the
    /// live one: a redefinition of a running VM changes only the persistent definition.
    fn persistent_owner(&self) -> Result<Option<Owner>>;
    /// The reverts that a journal in the disk pool shows were cut short, one for each snapshot.
    fn unfinished_reverts(&self) -> Result<Vec<snapshot_revert::Unfinished>>;
    /// Removes the capture mark from the persistent definition.
    fn clear_mark(&self) -> Result<()>;
}

/// What the owner element says about a capture.
enum CaptureState {
    /// No owner element, which no mark and no journal can belong to.
    Unowned,
    /// An owner element without a mark.
    Unmarked,
    /// A mark that no longer claims the VM.
    Stale,
}

/// The capture mark in `owner`, with the refusals every reader shares: a mark that cannot be read fails, because it
/// cannot be called stale, and so does one whose lock cannot be probed. `None` for an element without a mark. The
/// `bool` says whether the mark is live at `now`.
///
/// # Errors
///
/// Fails when the attribute is unreadable or the probe cannot tell whether the lock is held.
pub(crate) fn read_mark(
    name: &str,
    owner: &Owner,
    now: u64,
    probe: &impl LockProbe,
) -> Result<Option<(Mark, bool)>> {
    let Some(mark) = owner
        .mark()
        .with_context(|| format!("VM '{name}' has an unreadable capture mark and is refused; remove the capturing attribute from its owner element once no capture runs"))?
    else {
        return Ok(None);
    };
    let live = mark.live(now, probe).with_context(|| {
        format!("cannot tell whether the capture of VM '{name}' is still running")
    })?;
    Ok(Some((mark, live)))
}

/// Reads the capture mark of `vm` at `now`. A live mark is the refusal `Captured`; an unreadable one fails too.
fn capture_state(
    vm: &impl CaptureSubject,
    now: u64,
    probe: &impl LockProbe,
) -> Result<CaptureState> {
    let Some(owner) = vm.persistent_owner()? else {
        return Ok(CaptureState::Unowned);
    };
    let name = vm.name();
    match read_mark(&name, &owner, now, probe)? {
        None => Ok(CaptureState::Unmarked),
        Some((mark, true)) => Err(Captured {
            vm: name,
            template: mark.template,
            capture_id: mark.capture_id,
        }
        .into()),
        Some((_, false)) => Ok(CaptureState::Stale),
    }
}

/// What a call that changes a VM does with a stale capture mark, one that no longer claims the VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StaleMark {
    /// Rewrites the definition without the mark.
    Clear,
    /// Treats the mark as absent and leaves the definition alone.
    Ignore,
}

/// Takes the lock through `locker`, then refuses a VM under a live capture mark and clears a stale mark when `stale` says
/// so. A VM without an owner element has neither mark nor journal, and none can be added to it, so it takes no lock
/// and skips both checks: the result is `None`. The owner element is read before the lock, to tell the two apart, and
/// again under it. The lock is held for the caller on success and released on any failure.
fn lock_checked(
    locker: &impl Locker,
    vm: &impl CaptureSubject,
    checks: Checks,
    stale: StaleMark,
    now: u64,
    probe: &impl LockProbe,
) -> Result<Option<Held>> {
    if vm.persistent_owner()?.is_none() {
        return Ok(None);
    }
    let guard = locker.acquire()?;
    let state = capture_state(vm, now, probe)?;
    if matches!(state, CaptureState::Stale) && stale == StaleMark::Clear {
        vm.clear_mark()?;
    }
    if checks == Checks::MarkAndJournal && !matches!(state, CaptureState::Unowned) {
        check_journal(vm)?;
    }
    Ok(Some(guard))
}

/// Refuses a VM whose last revert left a journal of its variables and TPM state, naming the snapshot. A pool that cannot
/// be read refuses too, because a journal in it could not be ruled out.
fn check_journal(vm: &impl CaptureSubject) -> Result<()> {
    let found = vm.unfinished_reverts()?;
    if found.is_empty() {
        return Ok(());
    }
    bail!("{}", snapshot_revert::refusal(&vm.name(), &found))
}

/// Reads the capture mark of `vm` at `now` without a lock and clears nothing: a live mark is refused, a stale or absent
/// one passes.
fn check_unlocked(vm: &impl CaptureSubject, now: u64, probe: &impl LockProbe) -> Result<()> {
    capture_state(vm, now, probe).map(drop)
}

/// Takes the lock for a call that makes a VM, and checks nothing else.
fn lock_open(locker: &impl Locker) -> Result<Held> {
    locker.acquire()
}

/// The guard a function takes when its caller may already hold the lock: none when it does, else a new one.
pub(crate) fn guard_for(held: Option<&Held>, locker: &impl Locker) -> Result<Option<Held>> {
    match held {
        Some(_) => Ok(None),
        None => locker.acquire().map(Some),
    }
}

/// A real domain, for `lock_checked` and `check_unlocked`. A check that clears nothing needs no `Hypervisor`.
struct LibvirtVm<'a> {
    hv: Option<&'a Hypervisor>,
    dom: &'a Domain,
}

impl CaptureSubject for LibvirtVm<'_> {
    fn name(&self) -> String {
        self.dom.get_name().unwrap_or_default()
    }

    fn persistent_owner(&self) -> Result<Option<Owner>> {
        owner_in_domain_xml(&inactive_xml(self.dom)?)
    }

    fn unfinished_reverts(&self) -> Result<Vec<snapshot_revert::Unfinished>> {
        let hv = self
            .hv
            .ok_or_else(|| anyhow!("a check without the lock reads no journal"))?;
        // Without a pool there is nowhere for a journal to be.
        if hv.config().manage.disk_pool.is_empty() {
            return Ok(Vec::new());
        }
        let name = self.name();
        let volumes = hv
            .with_conn(|conn| PoolVolumes::open(hv, conn)?.names())
            .with_context(|| {
                format!("cannot read the disk pool to look for an unfinished revert of VM '{name}'")
            })?;
        Ok(snapshot_revert::unfinished(&name, &volumes))
    }

    fn clear_mark(&self) -> Result<()> {
        let hv = self
            .hv
            .ok_or_else(|| anyhow!("a check without the lock clears no mark"))?;
        redefine_with_capturing(hv, self.dom, None)
    }
}

/// Redefines `dom` from its persistent definition with the capture mark set to `mark`, or removed with `None`.
fn redefine_with_capturing(hv: &Hypervisor, dom: &Domain, mark: Option<&Mark>) -> Result<()> {
    let xml = with_capturing(&definition_xml(dom)?, mark)?;
    hv.with_conn(|conn| {
        Domain::define_xml(conn, &xml).map_err(|e| {
            anyhow!(
                "cannot rewrite the capture mark of '{}': {}",
                dom.get_name().unwrap_or_default(),
                e.message()
            )
        })?;
        Ok(())
    })
}

/// Writes `mark` into the owner element of `dom`, which the capture's caller holds the management lock for (`_held`). It
/// refuses a VM without an owner element and one that carries a mark already.
///
/// # Errors
///
/// Fails as `with_capturing` does, or when libvirt refuses the redefinition.
pub fn set_mark(hv: &Hypervisor, _held: &Held, dom: &Domain, mark: &Mark) -> Result<()> {
    redefine_with_capturing(hv, dom, Some(mark))
}

/// Removes the capture mark from the owner element of `dom`, under the management lock (`_held`).
///
/// # Errors
///
/// Fails when the VM has no owner element or libvirt refuses the redefinition.
pub fn clear_mark(hv: &Hypervisor, _held: &Held, dom: &Domain) -> Result<()> {
    redefine_with_capturing(hv, dom, None)
}

/// The entry point of a call that changes a VM that exists: looks `target` up, reads the persistent owner element, and
/// for a VM that has one takes the management lock once, refuses the VM when a live capture mark claims it, clears a stale
/// mark when `Hypervisor::can_manage` allows the server to change the VM, and returns the VM with the guard. A VM
/// without an owner element, such as one in `manage_vms` or `power_vms` that the server did not create, has no mark,
/// and none can be added to it, so the call takes no lock and the guard is `None`.
///
/// # Errors
///
/// Fails when the VM cannot be looked up or read, the lock is not free in time, a live mark claims the VM (`Captured`), a
/// mark is unreadable, or libvirt refuses to clear a stale one.
pub fn lock_for_change<'a>(
    hv: &Hypervisor,
    target: Target<'a>,
    checks: Checks,
) -> Result<Changing<'a>> {
    let dom = match target {
        Target::Managed(name) => DomRef::Owned(hv.manage_domain(name)?),
        Target::Powered(name) => DomRef::Owned(hv.power_domain(name)?),
        Target::Uuid(uuid) => DomRef::Owned(hv.with_conn(|conn| {
            Domain::lookup_by_uuid_string(conn, uuid)
                .map_err(|e| anyhow!("cannot find VM {uuid}: {}", e.message()))
        })?),
        Target::Domain(dom) => DomRef::Borrowed(dom),
    };
    let vm = LibvirtVm {
        hv: Some(hv),
        dom: &dom,
    };
    // A stale mark is rewritten only where the server may change the VM: it is no mark for a VM that `can_manage`
    // refuses, such as an owned VM while management is off, and its definition stays as it is.
    let stale = if hv.can_manage(&dom) {
        StaleMark::Clear
    } else {
        StaleMark::Ignore
    };
    let guard = lock_checked(&HomeLock, &vm, checks, stale, now_epoch(), &HostProbe)?;
    Ok(Changing { dom, guard })
}

/// The entry point of a call that makes a VM or a template: takes the management lock and nothing else.
///
/// # Errors
///
/// Fails when the lock is not free in time.
pub fn lock_for_create(_hv: &Hypervisor) -> Result<Held> {
    lock_open(&HomeLock)
}

/// Refuses a VM under a live capture mark, without the lock and without clearing a stale mark. It serves a caller that
/// holds no lock and acts later under `lock_for_change`, such as `start_vm`, so that a refusal comes before the work
/// that precedes the lock.
///
/// # Errors
///
/// Fails as `lock_for_change` does about the mark.
pub fn check_capturing(dom: &Domain) -> Result<()> {
    check_unlocked(&LibvirtVm { hv: None, dom }, now_epoch(), &HostProbe)
}

/// `xml` with its owner element's `capturing` attribute set to `mark`, or removed with `None`. The attribute never
/// creates the element: a definition without one is refused. A mark does not replace another: a second capture of the
/// same VM is refused.
fn with_capturing(xml: &str, mark: Option<&Mark>) -> Result<String> {
    let owner = owner_in_domain_xml(xml)?.ok_or_else(|| anyhow!("the VM has no owner element"))?;
    if mark.is_some() && owner.capturing.is_some() {
        bail!("the VM's owner element already carries a capture mark");
    }
    replace_owner(
        xml,
        &Owner {
            capturing: mark.map(Mark::encode),
            ..owner
        },
    )
}

/// Whether `dom` was created by this server.
pub fn is_owned(dom: &Domain) -> bool {
    dom.get_metadata(sys::VIR_DOMAIN_METADATA_ELEMENT as i32, Some(OWNER_NS), 0)
        .is_ok()
}

/// Attributes of the owner element. A UEFI VM carries the Secure Boot mode it was asked for; VMs made from a template
/// carry the template's name and the disk generation, and an expiry when they have a lifetime; a UEFI VM the server
/// started first carries the firmware record; and a VM that a capture is copying carries the capture mark. Only the server
/// writes them: the create tools when they define a domain, and, on a VM that already carries the element, a reset
/// (`generation` only), the first start (the firmware record) and a capture (`capturing`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Owner {
    pub template: Option<String>,
    pub generation: Option<u32>,
    /// UTC time in seconds since the epoch after which the VM is deleted.
    pub expires: Option<u64>,
    /// The Secure Boot mode a UEFI VM was made with. A loader pinned by path cannot tell setup from on, so this does.
    /// Absent for BIOS and for VMs made before it was recorded.
    pub secure_boot: Option<SecureBoot>,
    /// The firmware code file libvirt resolved at the VM's first start, which the server made.
    pub firmware_code: Option<String>,
    /// The SHA-256 of that file at that start, in lower-case hex.
    pub firmware_sha256: Option<String>,
    /// The ID of the capture that made the template the VM was made from, for a VM made from a captured template.
    pub capture_id: Option<String>,
    /// The value of the `capturing` attribute, as `Mark::encode` writes it, while a capture copies the VM. It stays text
    /// here, so that a rewrite of the element keeps a value this server cannot read; `mark` reads it.
    pub capturing: Option<String>,
}

impl Owner {
    /// The owner element as it goes into a domain's `<metadata>`.
    fn element(&self) -> String {
        let mut attrs = String::new();
        if let Some(t) = &self.template {
            attrs.push_str(&format!(" template='{}'", esc(t)));
        }
        if let Some(g) = self.generation {
            attrs.push_str(&format!(" generation='{g}'"));
        }
        if let Some(e) = self.expires {
            attrs.push_str(&format!(" expires='{e}'"));
        }
        if let Some(mode) = self.secure_boot {
            attrs.push_str(&format!(" secure_boot='{}'", mode.as_str()));
        }
        if let Some(code) = &self.firmware_code {
            attrs.push_str(&format!(" firmware_code='{}'", esc(code)));
        }
        if let Some(sum) = &self.firmware_sha256 {
            attrs.push_str(&format!(" firmware_sha256='{}'", esc(sum)));
        }
        if let Some(id) = &self.capture_id {
            attrs.push_str(&format!(" capture_id='{}'", esc(id)));
        }
        if let Some(mark) = &self.capturing {
            attrs.push_str(&format!(" capturing='{}'", esc(mark)));
        }
        format!("<vmm:owner xmlns:vmm='{OWNER_NS}'{attrs}/>")
    }

    /// Reads the attributes from an owner element, as libvirt returns it for the `OWNER_NS` metadata. An
    /// attribute that does not parse counts as absent.
    fn from_element(xml: &str) -> Result<Self> {
        let doc = roxmltree::Document::parse(xml)?;
        Ok(Self::from_node(doc.root_element()))
    }

    fn from_node(node: roxmltree::Node<'_, '_>) -> Self {
        Self {
            template: node.attribute("template").map(str::to_string),
            generation: node.attribute("generation").and_then(|g| g.parse().ok()),
            expires: node.attribute("expires").and_then(|e| e.parse().ok()),
            secure_boot: node
                .attribute("secure_boot")
                .and_then(SecureBoot::from_word),
            firmware_code: node.attribute("firmware_code").map(str::to_string),
            firmware_sha256: node.attribute("firmware_sha256").map(str::to_string),
            capture_id: node.attribute("capture_id").map(str::to_string),
            capturing: node.attribute("capturing").map(str::to_string),
        }
    }

    /// The owner element of a new VM made by `create_vm`: no template, and for a UEFI VM the Secure Boot mode asked
    /// for. A template VM adds its own attributes to this.
    fn for_new_vm(uefi: bool, secure_boot: SecureBoot) -> Self {
        Self {
            secure_boot: uefi.then_some(secure_boot),
            ..Self::default()
        }
    }

    /// Whether the element carries any part of the firmware record.
    pub fn has_firmware_record(&self) -> bool {
        self.firmware_code.is_some() || self.firmware_sha256.is_some()
    }

    /// The capture mark, or `None` when the element has none.
    ///
    /// # Errors
    ///
    /// Fails when the attribute holds a value `Mark::encode` did not write. Callers refuse the VM then, because a
    /// mark that cannot be read cannot be called stale.
    pub fn mark(&self) -> Result<Option<Mark>> {
        self.capturing
            .as_deref()
            .map(Mark::decode)
            .transpose()
            .context("the owner element's capturing attribute is unreadable")
    }
}

/// The owner attributes of `dom`, or `None` when this server did not create it.
pub fn owner_of(dom: &Domain) -> Option<Owner> {
    let xml = dom
        .get_metadata(sys::VIR_DOMAIN_METADATA_ELEMENT as i32, Some(OWNER_NS), 0)
        .ok()?;
    Owner::from_element(&xml).ok()
}

/// The owner attributes in a domain's XML, or `None` when it has no owner element in `OWNER_NS`. Given the inactive
/// definition, it reads the persistent element, which `owner_of` does not for a running VM: libvirt's metadata call
/// reads the live definition then, and a redefinition changes only the persistent one.
pub(crate) fn owner_in_domain_xml(xml: &str) -> Result<Option<Owner>> {
    let doc = roxmltree::Document::parse(xml)?;
    let Some(metadata) = child(doc.root_element(), "metadata") else {
        return Ok(None);
    };
    Ok(metadata
        .children()
        .find(|n| n.has_tag_name((OWNER_NS, "owner")))
        .map(Owner::from_node))
}

/// Parameters of a new VM, already validated against the config by `create`.
pub struct NewVm {
    pub name: String,
    pub windows: bool,
    pub vcpus: u32,
    pub memory_mib: u64,
    /// The system disk: a new empty one, or a copy of an image.
    pub disk: NewDisk,
    /// The bus the system disk sits on.
    pub disk_bus: DiskBus,
    pub uefi: bool,
    pub tpm: bool,
    /// Only a UEFI VM may have it off or in setup mode.
    pub secure_boot: SecureBoot,
    pub iso: Option<String>,
    pub driver_iso: Option<String>,
    /// More read-only SATA CD-ROMs after the installer and driver drives, at most `MAX_EXTRA_ISOS`.
    pub extra_isos: Vec<String>,
    /// Writes `<suspend-to-disk enabled='yes'/>`, so a guest that hibernates shuts the VM off and `start_vm` resumes it.
    pub hibernate: bool,
    /// The display the VM gets.
    pub display: DisplayKind,
    pub network: Option<String>,
}

/// The host paths and the network a create resolved from its parameters.
struct CreatePaths {
    iso: Option<PathBuf>,
    driver_iso: Option<PathBuf>,
    extra_isos: Vec<PathBuf>,
    network: Option<String>,
}

/// Resolves the ISO `path` inside `manage.iso_dirs` (`Config::iso_file`), and refuses a file that lies directly in the
/// directory of any storage pool, because that file is one of the pool's volumes, a template's disk or another VM's
/// among them. Every ISO a tool attaches comes through here, and a pool list that libvirt cannot give refuses the ISO.
fn iso_file(hv: &Hypervisor, path: &str) -> Result<PathBuf> {
    let real = hv.config().iso_file(path)?;
    let pools = hv
        .pool_targets()
        .context("listing libvirt storage pools to check that the ISO is no pool volume")?;
    crate::config::refuse_iso_in_pool(&real, &pools)?;
    Ok(real)
}

pub fn create(hv: &Hypervisor, mut vm: NewVm) -> Result<String> {
    let config = hv.config();
    let m = &config.manage;
    check_vm_name(&vm.name, "VM name")?;
    check_vcpus(m, vm.vcpus)?;
    check_memory(m, vm.memory_mib)?;
    if let NewDisk::Empty { gib } = &vm.disk {
        check_disk(m, *gib)?;
    }
    check_secure_boot(vm.uefi, vm.secure_boot)?;
    check_extra_isos(&vm.extra_isos)?;
    check_create_sata(
        &vm.name,
        vm.disk_bus,
        vm.driver_iso.is_some(),
        vm.extra_isos.len(),
    )?;
    let paths = CreatePaths {
        iso: vm.iso.as_deref().map(|p| iso_file(hv, p)).transpose()?,
        driver_iso: vm
            .driver_iso
            .as_deref()
            .map(|p| iso_file(hv, p))
            .transpose()?,
        extra_isos: vm
            .extra_isos
            .iter()
            .map(|p| iso_file(hv, p))
            .collect::<Result<Vec<_>>>()?,
        network: match vm.network.take() {
            Some(n) => Some(n),
            None => m.networks.first().cloned(),
        },
    };
    match &vm.disk {
        NewDisk::Empty { gib } => create_empty(hv, &config, &vm, &paths, *gib),
        NewDisk::Image { path, forced_raw } => {
            create_from_image(hv, &config, &vm, &paths, path, *forced_raw)
        }
    }
}

/// Refuses a create when the `owned` VMs and the `in_flight` image copies, which become VMs when they are defined,
/// already fill `max_vms`.
fn check_vm_slots(owned: usize, in_flight: usize, max_vms: u32) -> Result<()> {
    if owned.saturating_add(in_flight) < max_vms as usize {
        return Ok(());
    }
    let copies = match in_flight {
        0 => String::new(),
        1 => " and 1 more being copied from an image".to_string(),
        n => format!(" and {n} more being copied from images"),
    };
    bail!(
        "this server already has {owned} VMs{copies} (manage.max_vms = {max_vms}); delete one first"
    )
}

/// Checks what a create needs before it makes anything: the network, a free name and room under `max_vms`, where
/// `in_flight` image copies count as VMs. Returns the disk pool.
fn check_create_room(
    config: &Config,
    conn: &Connect,
    vm: &NewVm,
    paths: &CreatePaths,
    in_flight: usize,
) -> Result<StoragePool> {
    let m = &config.manage;
    if let Some(n) = &paths.network {
        check_network(conn, m, n)?;
    }
    if Domain::lookup_by_name(conn, &vm.name).is_ok() {
        bail!("a VM named '{}' already exists", vm.name);
    }
    let owned = conn
        .list_all_domains(0)?
        .iter()
        .filter(|d| is_owned(d))
        .count();
    check_vm_slots(owned, in_flight, m.max_vms)?;
    disk_pool(conn, m)
}

/// A VM with a new empty qcow2 disk, all under the manage lock.
fn create_empty(
    hv: &Hypervisor,
    config: &Config,
    vm: &NewVm,
    paths: &CreatePaths,
    gib: u64,
) -> Result<String> {
    let m = &config.manage;
    let _guard = lock_for_create(hv)?;
    hv.with_conn(|conn| {
        let pool = check_create_room(config, conn, vm, paths, 0)?;
        check_no_leftover_state_in(hv, &pool, &vm.name)?;
        if vm.uefi {
            check_no_leftover_vars(hv, &pool, &vm.name)?;
        }
        // The TPM state is made before anything is created in the pool, so a missing swtpm-tools or swtpm user fails
        // a create that has nothing to undo.
        let tpm_state = prepare_tpm(hv, conn, &pool, vm)?;
        let vol_name = format!("{}.qcow2", vm.name);
        let vol = create_volume(&pool, &vol_name, gib)?;
        let description = format!("{gib} GiB disk {}/{vol_name}", m.disk_pool);
        let boot = BootVolume {
            vol: &vol,
            format: DiskFormat::Qcow2,
            description: &description,
        };
        define_vm(config, conn, &pool, vm, paths, &boot, tpm_state)
    })
}

/// The TPM state of a create with `tpm`, generated up front, or nothing.
fn prepare_tpm(
    hv: &Hypervisor,
    conn: &Connect,
    pool: &StoragePool,
    vm: &NewVm,
) -> Result<Option<(SwtpmIds, Vec<u8>)>> {
    if !vm.tpm {
        return Ok(None);
    }
    tpm::check_libvirt(conn.get_lib_version()?)?;
    check_no_leftover_tpm(hv, pool, &vm.name)?;
    Ok(Some((tpm::swtpm_ids()?, tpm::generate_state()?)))
}

/// The volume a VM boots from, which exists before the VM is defined.
struct BootVolume<'a> {
    vol: &'a StorageVol,
    /// The format the domain XML pins for it.
    format: DiskFormat,
    /// What the reply says about the disk.
    description: &'a str,
}

/// Makes the TPM volume, defines the VM around the boot volume and describes it. A failure deletes the boot volume and
/// the TPM volume.
fn define_vm(
    config: &Config,
    conn: &Connect,
    pool: &StoragePool,
    vm: &NewVm,
    paths: &CreatePaths,
    boot: &BootVolume<'_>,
    tpm_state: Option<(SwtpmIds, Vec<u8>)>,
) -> Result<String> {
    let m = &config.manage;
    let vol = boot.vol;
    let tpm_vol = match make_tpm_volume(conn, pool, &vm.name, tpm_state.as_ref()) {
        Ok(v) => v,
        Err(e) => return Err(with_orphans(e, discard_volumes(config, &[vol]))),
    };
    let disk = match vol.get_path() {
        Ok(path) => path,
        Err(e) => {
            let mut volumes = vec![vol];
            volumes.extend(tpm_vol.as_ref());
            let notes = discard_volumes(config, &volumes);
            return Err(with_orphans(e.into(), notes));
        }
    };
    let nvram = vm.uefi.then(|| vars_path(&disk, &vm.name));
    let tpm_file = tpm_vol.is_some().then(|| tpm_path(&disk, &vm.name));
    let disks = create_disks(
        Disk::System {
            path: &disk,
            format: boot.format,
            bus: vm.disk_bus,
        },
        paths.iso.as_deref(),
        paths.driver_iso.as_deref(),
        &paths.extra_isos,
    );
    let spec = DomainSpec {
        name: &vm.name,
        machine: DEFAULT_MACHINE,
        windows: vm.windows,
        vcpus: vm.vcpus,
        memory_mib: vm.memory_mib,
        uefi: vm.uefi,
        tpm: tpm_file.as_deref(),
        secure_boot: vm.secure_boot,
        hibernate: vm.hibernate,
        display: vm.display,
        pinned: None,
        nvram: nvram.as_deref(),
        on_crash: m.on_crash,
        disks,
        network: paths.network.as_deref(),
        uuid: None,
        mac: None,
        owner: Owner::for_new_vm(vm.uefi, vm.secure_boot),
    };
    let mut volumes = vec![vol];
    volumes.extend(tpm_vol.as_ref());
    define_new_vm(
        &spec,
        &mut LibvirtDefiner {
            config,
            conn,
            name: &vm.name,
            volumes,
        },
    )?;
    let mut msg = format!(
        "created VM '{}' ({} vCPUs, {} MiB, {}, {}{}); it is shut off, start it with start_vm",
        vm.name,
        vm.vcpus,
        vm.memory_mib,
        boot.description,
        match (vm.uefi, vm.secure_boot) {
            (false, _) => "BIOS",
            (true, SecureBoot::On) => "UEFI",
            (true, SecureBoot::Off) => "UEFI without Secure Boot",
            (true, SecureBoot::Setup) => "UEFI with Secure Boot in setup mode, no keys enrolled",
        },
        if vm.tpm { ", TPM" } else { "" },
    );
    if vm.disk_bus != DiskBus::Virtio {
        msg.push_str(&format!(
            "; the system disk is on the {} bus",
            vm.disk_bus.as_str()
        ));
    }
    if let Some(n) = &paths.network {
        msg.push_str(&format!("; network '{n}'"));
    }
    Ok(msg)
}

/// A VM whose disk is a sparse copy of an image from `host_share_dirs`. The checks and the upload run with no lock;
/// the manage lock covers only the recheck of the name and `max_vms` and the definition.
fn create_from_image(
    hv: &Hypervisor,
    config: &Config,
    vm: &NewVm,
    paths: &CreatePaths,
    path: &str,
    forced_raw: bool,
) -> Result<String> {
    let m = &config.manage;
    let source = open_checked(config, &hv.pool_targets()?, path, forced_raw)?;
    let free = hv.with_conn(|conn| {
        let pool = disk_pool(conn, m)?;
        let dir = pool_dir(&pool)?.context("the disk pool has no directory to measure")?;
        image::unprivileged_free_bytes(&dir)
    })?;
    image::check_size_limits(
        m.max_disk_gib,
        config.limits.max_disk_image_gib,
        source.checked.virtual_size,
        source.data_len,
        free,
        m.agent_templates,
    )?;
    // The check above read the file's size once; the upload stops at this much data, whatever the file holds by then.
    let budget = image::upload_budget(config.limits.max_disk_image_gib, free);
    // The same room checks run again under the lock. Running them first refuses a doomed create before the copy
    // starts, and the copies in flight count here, so that parallel calls cannot together pass `max_vms` or the free
    // space. The reservation lasts until this function returns, whatever way it ends.
    let reservation = hv.image_reservations.reserve(budget, free, |in_flight| {
        hv.with_conn(|conn| check_create_room(config, conn, vm, paths, in_flight).map(drop))
    })?;
    run_image_create(&mut LibvirtImageCreate {
        hv,
        config,
        vm,
        paths,
        source,
        budget,
        _reservation: reservation,
        tpm_state: None,
        conn: None,
        vol: None,
        guard: None,
    })
}

/// The libvirt side of `ImageCreate`.
struct LibvirtImageCreate<'a> {
    hv: &'a Hypervisor,
    /// The config the create took at its start, which every step uses.
    config: &'a Config,
    vm: &'a NewVm,
    paths: &'a CreatePaths,
    source: Source,
    /// The most data the upload may send.
    budget: u64,
    /// The space and the VM slot this create holds until it ends.
    _reservation: image::ImageReservation,
    /// The TPM state `preflight` made, for the VM's `<name>.tpm`.
    tpm_state: Option<(SwtpmIds, Vec<u8>)>,
    /// The private connection the upload ran on, which the volume handle keeps using.
    conn: Option<Connect>,
    /// The volume this create made. Whoever deletes it takes the handle out first, so the volume is deleted once and
    /// only through the handle this create got when it made it, never by looking the name up again.
    vol: Option<StorageVol>,
    /// The manage lock, once taken.
    guard: Option<Held>,
}

impl LibvirtImageCreate<'_> {
    fn volume_name(&self) -> String {
        format!(
            "{}.{}",
            self.vm.name,
            self.source.checked.format.extension()
        )
    }
}

impl Drop for LibvirtImageCreate<'_> {
    fn drop(&mut self) {
        // The volume handle goes before the connection it lives on.
        self.vol = None;
        if let Some(mut conn) = self.conn.take() {
            let _ = conn.close();
        }
    }
}

impl ImageCreate for LibvirtImageCreate<'_> {
    fn preflight(&mut self) -> Result<()> {
        let (hv, vm) = (self.hv, self.vm);
        self.tpm_state = hv.with_conn(|conn| {
            let pool = disk_pool(conn, &self.config.manage)?;
            check_no_leftover_state_in(hv, &pool, &vm.name)?;
            if vm.uefi {
                check_no_leftover_vars(hv, &pool, &vm.name)?;
            }
            prepare_tpm(hv, conn, &pool, vm)
        })?;
        Ok(())
    }

    fn upload(&mut self) -> Result<()> {
        let conn = self.hv.open_private()?;
        let staged = stage_image(
            self.hv,
            self.config,
            &conn,
            &self.vm.name,
            &self.volume_name(),
            &self.source,
            self.budget,
        );
        match staged {
            Ok(vol) => {
                self.vol = Some(vol);
                self.conn = Some(conn);
                Ok(())
            }
            Err(e) => {
                let mut conn = conn;
                let _ = conn.close();
                Err(e)
            }
        }
    }

    fn lock(&mut self) -> Result<()> {
        self.guard = Some(lock_for_create(self.hv)?);
        Ok(())
    }

    fn recheck(&mut self) -> Result<()> {
        let (hv, vm) = (self.hv, self.vm);
        hv.with_conn(|conn| {
            let pool = check_create_room(self.config, conn, vm, self.paths, 0)?;
            check_no_leftover_state_in(hv, &pool, &vm.name)?;
            if vm.uefi {
                check_no_leftover_vars(hv, &pool, &vm.name)?;
            }
            if vm.tpm {
                check_no_leftover_tpm(hv, &pool, &vm.name)?;
            }
            Ok(())
        })
    }

    fn define(&mut self) -> Result<String> {
        let (hv, vm) = (self.hv, self.vm);
        let config = self.config;
        let m = &config.manage;
        let name = self.volume_name();
        let vol = self
            .vol
            .take()
            .context("the uploaded volume's handle is missing")?;
        let tpm_state = self.tpm_state.take();
        // `define_vm` deletes the volume when it fails. A failure before it, such as a pool that is gone, deletes here.
        let mut reached_define = false;
        let defined = hv.with_conn(|conn| {
            let pool = disk_pool(conn, m)?;
            reached_define = true;
            let description = format!(
                "{} GiB {} disk {}/{name} copied from {} ({} GiB of data)",
                image::gib_text(self.source.checked.virtual_size),
                self.source.checked.format.as_str(),
                m.disk_pool,
                self.source.path.display(),
                image::gib_text(self.source.data_len),
            );
            let boot = BootVolume {
                vol: &vol,
                format: self.source.checked.format.into(),
                description: &description,
            };
            define_vm(config, conn, &pool, vm, self.paths, &boot, tpm_state)
        });
        if defined.is_err()
            && !reached_define
            && let Err(note) = delete_by_handle(&vol)
        {
            tracing::warn!("cannot delete volume '{name}' after the failed create: {note}");
            return defined.map_err(|e| e.context(orphan_note(config, &name, &note)));
        }
        defined
    }

    fn delete_volume(&mut self) -> Result<()> {
        let Some(vol) = self.vol.take() else {
            return Ok(());
        };
        let name = self.volume_name();
        delete_by_handle(&vol).map_err(|note| {
            tracing::warn!("cannot delete volume '{name}' after the failed create: {note}");
            anyhow!("{}", orphan_note(self.config, &name, &note))
        })
    }
}

/// Deletes the volume `vol` points at. The error is libvirt's message.
fn delete_by_handle(vol: &StorageVol) -> std::result::Result<(), String> {
    vol.delete(0).map_err(|e| e.message().to_string())
}

/// What a failed create tells about a volume it could not delete, so the operator can.
fn orphan_note(config: &crate::config::Config, volume: &str, cause: &str) -> String {
    let (uri, pool) = (&config.uri, &config.manage.disk_pool);
    format!(
        "the volume '{volume}' could not be deleted ({cause}) and stays in the pool '{pool}'; remove it with: virsh -c \
         {uri} vol-delete --pool {pool} {volume}"
    )
}

/// The libvirt calls of `stage_volume`, apart so that a test can fail each of them.
trait StageSteps {
    type Vol;
    /// Makes the empty volume.
    fn create(&mut self) -> Result<Self::Vol>;
    /// Copies the image into it.
    fn upload(&mut self, vol: &Self::Vol) -> Result<()>;
    /// Reads libvirt's view of the volume and refuses it when it is not what the upload was to make.
    fn verify(&mut self, vol: &Self::Vol) -> Result<()>;
    /// Deletes the volume by its handle. The error is libvirt's message.
    fn delete(&mut self, vol: &Self::Vol) -> std::result::Result<(), String>;
}

/// Makes the volume `name`, uploads into it and verifies it, and hands the volume's handle back. A failed upload, a
/// failed verification or a failed finish of the stream deletes the volume by its handle, once. When that delete
/// fails too, the log has a warning and the error names the volume that stays, and how to remove it.
fn stage_volume<S: StageSteps>(
    steps: &mut S,
    config: &crate::config::Config,
    name: &str,
) -> Result<S::Vol> {
    let vol = steps.create()?;
    let (cause, kept, deleted) = match steps.upload(&vol) {
        Err(e) => (
            e,
            format!("cannot upload volume '{name}'"),
            format!("cannot upload volume '{name}'"),
        ),
        Ok(()) => match steps.verify(&vol) {
            Ok(()) => return Ok(vol),
            Err(e) => (
                e,
                format!("the uploaded volume '{name}' failed its check"),
                format!("the uploaded volume '{name}' was deleted"),
            ),
        },
    };
    match steps.delete(&vol) {
        Ok(()) => Err(anyhow!("{deleted}: {cause:#}")),
        Err(note) => {
            tracing::warn!("cannot delete volume '{name}' after the failed image copy: {note}");
            Err(anyhow!(
                "{kept}: {cause:#}; {}",
                orphan_note(config, name, &note)
            ))
        }
    }
}

/// The libvirt side of `StageSteps`: a volume of an image's format and size in `pool`, filled over `conn`.
struct LibvirtStage<'a> {
    conn: &'a Connect,
    pool: &'a StoragePool,
    name: &'a str,
    source: &'a Source,
    budget: u64,
    /// Counts the image bytes sent, for a transfer's progress.
    progress: Option<&'a std::sync::atomic::AtomicU64>,
    /// Stops the upload and aborts its stream when the server exits.
    shutdown: &'a Shutdown,
}

impl StageSteps for LibvirtStage<'_> {
    type Vol = StorageVol;

    fn create(&mut self) -> Result<StorageVol> {
        let xml = image_volume_xml(
            self.name,
            self.source.checked.format,
            self.source.checked.virtual_size,
        );
        StorageVol::create_xml(self.pool, &xml, 0)
            .map_err(|e| anyhow!("cannot create volume '{}': {}", self.name, e.message()))
    }

    fn upload(&mut self, vol: &StorageVol) -> Result<()> {
        image::upload_sparse(
            self.conn,
            vol,
            self.source,
            self.budget,
            self.progress,
            self.shutdown,
        )
    }

    fn verify(&mut self, vol: &StorageVol) -> Result<()> {
        image::verify_volume(self.conn, vol, self.source.checked.format)
    }

    fn delete(&mut self, vol: &StorageVol) -> std::result::Result<(), String> {
        delete_by_handle(vol)
    }
}

/// Makes the volume `name` over `conn`, uploads the image into it sparsely and checks libvirt's view of the result.
/// A failure deletes the volume by the handle this call made. Success returns that handle.
fn stage_image(
    hv: &Hypervisor,
    config: &Config,
    conn: &Connect,
    vm: &str,
    name: &str,
    source: &Source,
    budget: u64,
) -> Result<StorageVol> {
    // The exit waits for this upload to abort its stream and delete its volume.
    let _busy = hv
        .shutdown
        .track(format!("disk_image upload for VM '{vm}'"))?;
    let m = &config.manage;
    let pool = disk_pool(conn, m)?;
    check_no_leftover(
        &HvPool { hv, pool: &pool },
        name,
        || file_in_pool(&pool, name),
        || leftover_disk_error(&config.uri, &m.disk_pool, vm, name),
    )?;
    stage_volume(
        &mut LibvirtStage {
            conn,
            pool: &pool,
            name,
            source,
            budget,
            progress: None,
            shutdown: &hv.shutdown,
        },
        config,
        name,
    )
}

/// Makes the volume `<vm>.tpm` from `state`, the swtpm user and the state `create` made, or nothing for a VM without
/// a TPM.
fn make_tpm_volume(
    conn: &Connect,
    pool: &StoragePool,
    vm: &str,
    state: Option<&(SwtpmIds, Vec<u8>)>,
) -> Result<Option<StorageVol>> {
    state
        .map(|(ids, bytes)| tpm::create_volume(conn, pool, vm, bytes, *ids))
        .transpose()
}

/// The bus the overlay of a VM from `template` sits on: the captured VM's disk bus, else virtio.
fn overlay_bus(template: &templates::Resolved) -> DiskBus {
    template
        .captured
        .as_ref()
        .map_or(DiskBus::Virtio, |c| c.disk_bus.into())
}

/// The owner element of a new VM made from a template. A template that an agent made gives its `capture_id`; a VM from a
/// captured UEFI template also carries the firmware record of the code file it will run, because no first start
/// resolves one for it, and so that a capture of the VM can find it.
fn template_vm_owner(
    template: &str,
    capture_id: Option<&str>,
    generation: u32,
    expires: Option<u64>,
    uefi: bool,
    secure_boot: SecureBoot,
    firmware: Option<&templates::FirmwarePlan>,
) -> Owner {
    Owner {
        template: Some(template.to_string()),
        generation: Some(generation),
        expires,
        capture_id: capture_id.map(str::to_string),
        firmware_code: firmware.map(|f| f.code.clone()),
        firmware_sha256: firmware.map(|f| f.sha256.clone()),
        ..Owner::for_new_vm(uefi, secure_boot)
    }
}

impl From<record::DiskBus> for DiskBus {
    fn from(bus: record::DiskBus) -> Self {
        match bus {
            record::DiskBus::Virtio => Self::Virtio,
            record::DiskBus::Sata => Self::Sata,
            record::DiskBus::Usb => Self::Usb,
        }
    }
}

/// Parameters of a new VM made from a template; `None` takes the template's value, or the default.
pub struct NewTemplateVm {
    pub name: String,
    pub template: String,
    pub vcpus: Option<u32>,
    pub memory_mib: Option<u64>,
    pub disk_gib: Option<u64>,
    pub network: Option<String>,
    pub lifetime_minutes: Option<u32>,
    /// Adds or drops the TPM the template records.
    pub tpm: Option<bool>,
    /// Turns hibernation on or off, whatever the template records.
    pub hibernate: Option<bool>,
    /// Firmware and Secure Boot mode of a VM from a config template.
    pub firmware: Option<Firmware>,
    pub secure_boot: Option<SecureBoot>,
    /// The ID that `list_templates` shows for an agent-made template. The create is refused when the template under
    /// `template` has another ID now.
    pub capture_id: Option<String>,
}

/// Lists the templates that pass their checks, with how many VMs this server made from each, and the agent-made ones
/// that cannot be used, with the reason. A config template that fails is left out, and its reason is logged.
pub fn list_templates(hv: &Hypervisor) -> Result<Value> {
    let config = hv.config();
    let m = &config.manage;
    hv.with_conn(|conn| {
        let owners: Vec<Owner> = conn
            .list_all_domains(0)?
            .iter()
            .filter_map(owner_of)
            .collect();
        let listing = templates::list(conn, m)?;
        let usable: Vec<Value> = listing
            .usable
            .iter()
            .map(|(name, t)| {
                let used_by = owners
                    .iter()
                    .filter(|o| o.template.as_deref() == Some(name))
                    .count();
                templates::describe(name, t, used_by)
            })
            .collect();
        let incomplete: Vec<Value> = listing
            .incomplete
            .iter()
            .map(|i| serde_json::json!({ "name": i.name, "reason": i.reason }))
            .collect();
        Ok(serde_json::json!({ "templates": usable, "incomplete": incomplete }))
    })
}

/// Logs every template that fails its checks, so the operator sees it at startup.
pub fn log_template_problems(hv: &Hypervisor) {
    let config = hv.config();
    let m = &config.manage;
    if !m.create || !templates::has_source(m) {
        return;
    }
    let _ = hv.with_conn(|conn| {
        // `list` logs each config template it hides.
        for i in templates::list(conn, m)?.incomplete {
            tracing::warn!("template '{}' is incomplete: {}", i.name, i.reason);
        }
        Ok(())
    });
}

/// Whether any of `disks` is the volume `volume` of pool `pool_name` at `path`, given either by file path or as a
/// pool-volume reference. A `<backingStore>` inside a disk does not count: `parse_disks` reads only direct sources.
pub(crate) fn uses_volume(disks: &[DiskInfo], path: &str, pool_name: &str, volume: &str) -> bool {
    disks.iter().any(|d| {
        d.file.as_deref() == Some(path)
            || (d.pool.as_deref() == Some(pool_name) && d.volume.as_deref() == Some(volume))
    })
}

/// The `<target><format type=…>` of a volume's XML.
pub(crate) fn volume_format(xml: &str) -> Result<String> {
    let doc = roxmltree::Document::parse(xml)?;
    Ok(child(doc.root_element(), "target")
        .and_then(|t| child(t, "format"))
        .and_then(|f| f.attribute("type"))
        .unwrap_or("unknown")
        .to_string())
}

/// Names of the volumes of disk generation `generation` of VM `name`.
fn generation_volumes(name: &str, generation: u32) -> (String, String) {
    (
        format!("{name}-g{generation}.qcow2"),
        format!("{name}-g{generation}-seed.img"),
    )
}

/// The expiry time for a lifetime starting now, refused above `manage.max_lifetime_minutes`.
fn expiry(m: &Manage, lifetime_minutes: Option<u32>, now: u64) -> Result<Option<u64>> {
    let Some(minutes) = lifetime_minutes else {
        return Ok(None);
    };
    if minutes == 0 || minutes > m.max_lifetime_minutes {
        bail!(
            "lifetime_minutes must be between 1 and {} (manage.max_lifetime_minutes)",
            m.max_lifetime_minutes
        );
    }
    Ok(Some(now + u64::from(minutes) * 60))
}

/// Seconds since the epoch, UTC.
pub fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Defines a VM made from a template: an overlay on the template volume, a seed disk with the VM's identity, the TPM
/// state when the VM has a TPM, and the owner element. Volumes created before a failing step are deleted. The VM is
/// left shut off.
pub fn create_from_template(hv: &Hypervisor, vm: NewTemplateVm) -> Result<String> {
    let config = hv.config();
    let m = &config.manage;
    if !is_hostname(&vm.name) {
        bail!(
            "a VM made from a template is named like a hostname: lowercase letters, digits and hyphens, starting \
             with a letter, not ending with a hyphen, at most 63 characters"
        );
    }
    check_vm_name(&vm.name, "VM name")?;
    if let Some(n) = vm.vcpus {
        check_vcpus(m, n)?;
    }
    if let Some(mib) = vm.memory_mib {
        check_memory(m, mib)?;
    }
    if let Some(gib) = vm.disk_gib {
        check_disk(m, gib)?;
    }
    let expires = expiry(m, vm.lifetime_minutes, now_epoch())?;
    let network = vm.network.clone().or_else(|| m.networks.first().cloned());

    let _guard = lock_for_create(hv)?;
    hv.with_conn(|conn| {
        if let Some(n) = &network {
            check_network(conn, m, n)?;
        }
        if Domain::lookup_by_name(conn, &vm.name).is_ok() {
            bail!("a VM named '{}' already exists", vm.name);
        }
        let owned = conn
            .list_all_domains(0)?
            .iter()
            .filter(|d| is_owned(d))
            .count();
        if owned >= m.max_vms as usize {
            bail!(
                "this server already has {owned} VMs (manage.max_vms = {}); delete one first",
                m.max_vms
            );
        }
        let template = templates::resolve(conn, m, &vm.template)?;
        let t = &template.spec;
        templates::check_capture_id(
            &vm.template,
            template.capture_id.as_deref(),
            vm.capture_id.as_deref(),
        )?;
        let overrides = templates::Overrides {
            vcpus: vm.vcpus,
            memory_mib: vm.memory_mib,
            firmware: vm.firmware,
            secure_boot: vm.secure_boot,
            tpm: vm.tpm,
            hibernate: vm.hibernate,
        };
        if let Some(captured) = &template.captured {
            templates::check_fixed_firmware(&vm.template, &overrides)?;
            templates::check_libvirt(conn.get_lib_version()?)?;
            templates::check_machine(&captured.machine)?;
        }
        let hw = templates::choose(m, &vm.template, t, &template.hardware, &overrides)?;
        // The code file of a captured UEFI template is checked before anything is made: no descriptor naming it, or a
        // file the host lacks, refuses the create, and a changed file only warns.
        let firmware_plan = match (&template.captured, hw.uefi) {
            (Some(captured), true) => Some(templates::plan_firmware(
                &vm.template,
                captured,
                hw.secure_boot,
                &firmware::DESCRIPTOR_DIRS.map(Path::new),
            )?),
            _ => None,
        };
        let capacity = templates::disk_capacity(vm.disk_gib, template.capacity);
        let pool = disk_pool(conn, m)?;
        check_no_leftover_state_in(hv, &pool, &vm.name)?;
        if hw.uefi {
            check_no_leftover_vars(hv, &pool, &vm.name)?;
        }
        // The TPM state is made before anything is created in the pool, so a missing swtpm-tools or swtpm user fails
        // a create that has nothing to undo.
        let tpm_state = if hw.tpm {
            tpm::check_libvirt(conn.get_lib_version()?)?;
            check_no_leftover_tpm(hv, &pool, &vm.name)?;
            Some((tpm::swtpm_ids()?, tpm::generate_state()?))
        } else {
            None
        };
        let uuid = new_uuid();
        let generation = 1;
        let (overlay_name, seed_name) = generation_volumes(&vm.name, generation);
        // A template without a seed makes no seed disk, so the VM keeps the template's hostname and identity.
        let seed_image = match template.seed {
            Seed::Nocloud => Some(seed::build(
                &format!("{uuid}-{generation}"),
                &vm.name,
                &template.user_data,
            )?),
            Seed::None => None,
        };

        // Dropping `made` deletes what it holds, so each `?` below leaves nothing behind.
        let mut made = templates::Made::new();
        let overlay_path = made
            .add(create_overlay(
                &pool,
                &overlay_name,
                capacity,
                &template.path,
                template.format,
            )?)
            .get_path()?;
        let seed_path = match &seed_image {
            Some(image) => Some(
                made.add(create_raw_volume(conn, &pool, &seed_name, image)?)
                    .get_path()?,
            ),
            None => None,
        };
        let tpm_file = match make_tpm_volume(conn, &pool, &vm.name, tpm_state.as_ref())? {
            Some(vol) => {
                made.add(vol);
                Some(tpm_path(&overlay_path, &vm.name))
            }
            None => None,
        };
        let nvram = hw.uefi.then(|| vars_path(&overlay_path, &vm.name));
        // A captured UEFI template gives the explicit loader: libvirt refuses a user variables template under
        // autoselection (`docs/research/2026-11-24-custom-templates-build-probes.md`, probe 1).
        let pinned = firmware_plan
            .as_ref()
            .zip(nvram.as_ref())
            .map(|(plan, vars)| PinnedFirmware {
                loader: plan.code.clone(),
                secure: hw.secure_boot != SecureBoot::Off,
                template: plan.vars_template.clone(),
                vars: vars.clone(),
            });
        let spec = DomainSpec {
            name: &vm.name,
            machine: template
                .captured
                .as_ref()
                .map_or(DEFAULT_MACHINE, |c| c.machine.as_str()),
            windows: t.os == GuestOs::Windows,
            vcpus: hw.vcpus,
            memory_mib: hw.memory_mib,
            uefi: hw.uefi,
            tpm: tpm_file.as_deref(),
            secure_boot: hw.secure_boot,
            hibernate: hw.hibernate,
            display: DisplayKind::Spice,
            pinned: pinned.as_ref(),
            nvram: nvram.as_deref().filter(|_| pinned.is_none()),
            on_crash: m.on_crash,
            disks: template_disks(&overlay_path, seed_path.as_deref(), overlay_bus(&template)),
            network: network.as_deref(),
            uuid: Some(&uuid),
            mac: None,
            owner: template_vm_owner(
                &vm.template,
                template.capture_id.as_deref(),
                generation,
                expires,
                hw.uefi,
                hw.secure_boot,
                firmware_plan.as_ref(),
            ),
        };
        // `made` deletes the volumes, so the definer holds none.
        define_new_vm(
            &spec,
            &mut LibvirtDefiner {
                config: &config,
                conn,
                name: &vm.name,
                volumes: Vec::new(),
            },
        )?;
        made.keep();
        let mut message = format!(
            "created VM '{}' from template '{}' ({} vCPUs, {} MiB, {} GiB disk {}/{overlay_name})",
            vm.name,
            vm.template,
            hw.vcpus,
            hw.memory_mib,
            capacity >> 30,
            m.disk_pool,
        );
        message.push_str(match (hw.uefi, hw.secure_boot) {
            (false, _) => "",
            (true, SecureBoot::On) => "; UEFI",
            (true, SecureBoot::Off) => "; UEFI without Secure Boot",
            (true, SecureBoot::Setup) => "; UEFI with Secure Boot in setup mode, no keys enrolled",
        });
        if hw.tpm {
            message.push_str("; TPM");
        }
        if hw.hibernate {
            message.push_str("; hibernation on");
        }
        if let Some(id) = &template.capture_id {
            message.push_str(&format!("; from capture '{id}'"));
        }
        if let Some(warning) = firmware_plan
            .as_ref()
            .and_then(templates::FirmwarePlan::warning)
        {
            message.push_str(&format!("; WARNING: {warning}"));
        }
        if let Some(n) = &network {
            message.push_str(&format!("; network '{n}'"));
        }
        match expires {
            Some(at) => message.push_str(&format!(
                "; it expires at {at} (Unix time, in {} minutes) and is then deleted",
                vm.lifetime_minutes.unwrap_or_default()
            )),
            None => message.push_str("; it does not expire"),
        }
        Ok(message)
    })
}

/// The owner element a reset writes: every attribute of the element in `persistent_xml`, with `generation` set to
/// `next`. It reads the persistent definition, not `owner_of`: a running VM's live element lacks the firmware record,
/// which only the persistent definition holds until the next start.
fn reset_owner(persistent_xml: &str, next: u32) -> Result<Owner> {
    let owner = owner_in_domain_xml(persistent_xml)?
        .ok_or_else(|| anyhow!("the VM has no owner element"))?;
    Ok(Owner {
        generation: Some(next),
        ..owner
    })
}

/// Returns a VM made from a template to the template's state, keeping its name, UUID, MAC address, hardware and
/// expiry. The new disks exist before the old ones are deleted, so a failure leaves the VM with one complete set.
/// The VM is left shut off; `start_after_reset` starts it. `before_power_off` runs once every check has passed,
/// just before the VM is forced off, so a refused reset leaves the caller's state, such as its console, alone.
///
/// A VM whose definition keeps `<vm>.tpm` in the disk pool gets fresh TPM state, unless `keep_tpm`. The state is
/// generated among the checks, so a failure refuses the reset with the VM running, and the file is replaced after the
/// disks, so every failure before that leaves the old file. A failure of the replace itself is an error that says
/// what the VM has and that a repeated reset recovers.
pub fn reset(
    hv: &Hypervisor,
    name: &str,
    keep_tpm: bool,
    before_power_off: impl FnOnce(),
) -> Result<String> {
    let config = hv.config();
    let m = &config.manage;
    let changing = lock_for_change(hv, Target::Managed(name), Checks::Mark)?;
    let dom = &*changing.dom;
    // can_manage also passes VMs listed in manage_vms, so ownership and the template come from the owner element.
    let owner =
        owner_of(dom).ok_or_else(|| anyhow!("VM '{name}' was not created by this server"))?;
    let (Some(template_name), Some(generation)) = (owner.template.clone(), owner.generation) else {
        bail!(
            "VM '{name}' was not made from a template; only VMs from create_vm_from_template can be reset"
        );
    };
    // Another process's sweep may be deleting it right now, which could orphan the new disks.
    if is_expired(&owner, now_epoch()) {
        bail!("VM '{name}' has expired and is about to be deleted; create a new VM instead");
    };
    hv.with_conn(|conn| {
        // 1. Everything that can fail without changing anything.
        let template = templates::resolve(conn, m, &template_name)?;
        templates::check_reset_capture(
            name,
            &template_name,
            owner.capture_id.as_deref(),
            template.capture_id.as_deref(),
        )?;
        let pool = disk_pool(conn, m)?;
        let (old_overlay_name, _) = generation_volumes(name, generation);
        let old_overlay = StorageVol::lookup_by_name(&pool, &old_overlay_name).map_err(|e| {
            anyhow!(
                "cannot find the VM's disk '{old_overlay_name}': {}; delete_vm it instead",
                e.message()
            )
        })?;
        let capacity = old_overlay.get_info()?.capacity.max(template.capacity);
        let next = generation.checked_add(1).ok_or_else(|| {
            anyhow!("VM '{name}' has run out of generations; delete_vm it instead")
        })?;
        let uuid = dom.get_uuid_string()?;
        let (overlay_name, seed_name) = generation_volumes(name, next);
        let new_volumes = match template.seed {
            Seed::Nocloud => vec![&overlay_name, &seed_name],
            Seed::None => vec![&overlay_name],
        };
        for vol in new_volumes {
            if StorageVol::lookup_by_name(&pool, vol).is_ok() {
                bail!(
                    "volume '{vol}' already exists in the disk pool, where the reset would put the VM's new disk; \
                     nothing was changed"
                );
            }
        }
        let seed_image = match template.seed {
            Seed::Nocloud => Some(seed::build(
                &format!("{uuid}-{next}"),
                name,
                &template.user_data,
            )?),
            Seed::None => None,
        };
        // The new TPM state is made here, while the VM still runs and its file is untouched.
        let definition = definition_xml(dom)?;
        let uefi = reset_flags(&definition)? != 0;
        let tpm_source = snapshot_state::definition(&definition, pool_dir(&pool)?.as_deref(), name)?.tpm;
        let tpm_plan = reset_tpm::plan(
            name,
            &tpm_source,
            keep_tpm,
            || {
                let file = volnames::tpm_name(name);
                volume_listed(
                    &file,
                    StorageVol::lookup_by_name(&pool, &file)
                        .map(drop)
                        .map_err(|e| (e.code(), e.message().to_string())),
                )
            },
            || Ok((tpm::swtpm_ids()?, tpm::generate_state()?)),
        )?;

        // 2. Power off and drop saved memory and snapshot metadata; the snapshots' data lives in the old overlay.
        before_power_off();
        if dom.is_active()? {
            dom.destroy()
                .map_err(|e| anyhow!("cannot power off '{name}': {}", e.message()))?;
        }
        let off = "the VM was powered off, and some of its snapshots may be gone; its disks are unchanged";
        // A managed save would restore memory that refers to the old disks.
        if dom.has_managed_save(0).context(off)? {
            dom.managed_save_remove(0)
                .map_err(|e| anyhow!("cannot remove the saved state of '{name}': {}", e.message()))
                .context(off)?;
        }
        // The names are read first: the copies of these snapshots go by their derived names once the disks are replaced.
        let snapshots = snapshot_names(dom).context(off)?;
        for snap in dom.list_all_snapshots(0).context(off)? {
            snap.delete(sys::VIR_DOMAIN_SNAPSHOT_DELETE_METADATA_ONLY)
                .map_err(|e| anyhow!("cannot remove a snapshot of '{name}': {}", e.message()))
                .context(off)?;
        }
        let partial = "the VM was powered off and its snapshots were removed; its disks are unchanged";

        // 3. The next generation's disks.
        let overlay = create_overlay(
            &pool,
            &overlay_name,
            capacity,
            &template.path,
            template.format,
        )
        .map_err(|e| e.context(partial))?;
        let seed_vol = match &seed_image {
            Some(image) => match create_raw_volume(conn, &pool, &seed_name, image) {
                Ok(v) => Some(v),
                Err(e) => {
                    let _ = overlay.delete(0);
                    return Err(e.context(partial));
                }
            },
            None => None,
        };

        // 4. The same domain with the new disks and owner attributes.
        let redefined = (|| -> Result<Vec<DiskInfo>> {
            let old_xml = definition_xml(dom)?;
            let overlay_path = overlay.get_path()?;
            let seed_path = seed_vol.as_ref().map(StorageVol::get_path).transpose()?;
            let new_owner = reset_owner(&old_xml, next)?;
            let (xml, old) = replace_disks(
                &old_xml,
                &template_disks(&overlay_path, seed_path.as_deref(), overlay_bus(&template)),
            )?;
            let xml = replace_owner(&xml, &new_owner)?;
            Domain::define_xml(conn, &xml)
                .map_err(|e| anyhow!("cannot redefine '{name}': {}", e.message()))?;
            Ok(old)
        })();
        let old_disks = match redefined {
            Ok(old) => old,
            Err(e) => {
                if let Some(vol) = &seed_vol {
                    let _ = vol.delete(0);
                }
                let _ = overlay.delete(0);
                return Err(e.context(partial));
            }
        };

        // 5. Remove every pool disk of the old state.
        let mut msg =
            format!("reset VM '{name}' to template '{template_name}' (generation {next})");
        let mut failed = Vec::new();
        let mut outside = Vec::new();
        for d in &old_disks {
            match pool_volume(conn, &pool, &m.disk_pool, d) {
                Some(vol) => {
                    if let Err(e) = vol.delete(0) {
                        failed.push(format!("{} ({})", d.source(), e.message()));
                    }
                }
                None => outside.push(d.source()),
            }
        }
        if !failed.is_empty() {
            msg.push_str(&format!(
                "; could not delete old disks: {}",
                failed.join(", ")
            ));
        }
        if !outside.is_empty() {
            msg.push_str(&format!(
                "; not deleted, because they are not volumes in manage.disk_pool (already deleted, or outside it): {}",
                outside.join(", ")
            ));
        }
        // 6. The TPM state, after the disks: a failure of any earlier step leaves the old file, and a failure here
        // leaves the VM with the template's disks, which hold nothing bound to the old state.
        let tpm_failure = match tpm_plan {
            reset_tpm::Plan::Replace { ids, state } => {
                let mut store = reset_tpm::PoolTpm {
                    conn,
                    pool: &pool,
                };
                match reset_tpm::replace(&mut store, name, &state, ids) {
                    Ok(()) => {
                        msg.push_str("; its TPM state is fresh, so keys and objects the guest made in the TPM are gone");
                        None
                    }
                    Err(e) => Some(e),
                }
            }
            reset_tpm::Plan::Leave { note } => {
                if let Some(note) = note {
                    msg.push_str(&format!("; {note}"));
                }
                None
            }
        };
        if uefi {
            msg.push_str(reset_tpm::variables_note(tpm_failure.is_some()));
        }
        // The snapshots are gone, so the variables and TPM state saved for them are orphans, and a journal of an
        // unfinished revert would refuse the start that follows and, rolled back, write the old state into the reset VM.
        // Both go by derived name, as `delete` removes them, and the reply names what stays.
        match delete_saved_state(hv, conn, name, &snapshots) {
            Ok(removal) => msg.push_str(&removal.note()),
            Err(e) => msg.push_str(&format!(
                "; could not reach the disk pool to delete the saved state of the VM's snapshots and any journal: {e:#}"
            )),
        }
        if let Some(e) = tpm_failure {
            // An error, not a note: the caller starts the VM after a successful reset, and this one cannot start.
            bail!(
                "{msg}; but its TPM state was not replaced and the VM was left shut off: {e:#}. Use reset_vm again, \
                 which makes the TPM state"
            );
        }
        Ok(msg)
    })
}

/// The VM to start after a reset, and the libvirt start flags that return a UEFI VM's firmware variables to the
/// template's defaults.
pub fn reset_start(hv: &Hypervisor, name: &str) -> Result<(Domain, u32)> {
    let dom = hv.manage_domain(name)?;
    let flags = reset_flags(&inactive_xml(&dom)?)?;
    Ok((dom, flags))
}

/// The disks of a VM made from a template: its overlay on `bus`, which a captured template records, then the seed disk
/// when the template has a seed.
fn template_disks<'a>(overlay: &'a str, seed: Option<&'a str>, bus: DiskBus) -> Vec<Disk<'a>> {
    let overlay = match bus {
        DiskBus::Virtio => Disk::Qcow2(overlay),
        DiskBus::Sata | DiskBus::Usb => Disk::System {
            path: overlay,
            format: DiskFormat::Qcow2,
            bus,
        },
    };
    let mut disks = vec![overlay];
    disks.extend(seed.map(Disk::ReadOnlyRaw));
    disks
}

/// Replaces every `device='disk'` disk in a domain's XML with `disks`, keeping CD-ROMs and everything else.
/// Returns the new XML and the disks it removed.
fn replace_disks(xml: &str, disks: &[Disk<'_>]) -> Result<(String, Vec<DiskInfo>)> {
    let removed: Vec<DiskInfo> = parse_disks(xml)?
        .into_iter()
        .filter(|d| d.device == "disk")
        .collect();
    let Some(first) = removed.first() else {
        bail!("the VM has no disk to replace");
    };
    let insert_at = first.range.start;
    let mut out = String::with_capacity(xml.len());
    let mut pos = 0;
    for d in &removed {
        out.push_str(&xml[pos..d.range.start]);
        if d.range.start == insert_at {
            out.push_str(&disk_xml(disks).concat());
        }
        pos = d.range.end;
    }
    out.push_str(&xml[pos..]);
    Ok((out, removed))
}

/// Replaces the owner element in a domain's XML. Refuses XML without one: the owner element is never added to a
/// VM that lacks it.
fn replace_owner(xml: &str, owner: &Owner) -> Result<String> {
    let doc = roxmltree::Document::parse(xml)?;
    let node = child(doc.root_element(), "metadata")
        .and_then(|md| md.children().find(|n| n.has_tag_name((OWNER_NS, "owner"))))
        .ok_or_else(|| anyhow!("the VM has no owner element"))?;
    let range = node.range();
    Ok(format!(
        "{}{}{}",
        &xml[..range.start],
        owner.element(),
        &xml[range.end..]
    ))
}

/// `xml` with the firmware record in its owner element: the code file `path` and its SHA-256 `sha256`. The other
/// attributes stay. Refuses a definition without an owner element, which no record may create, and one that already
/// holds a record, which describes the first start only.
fn with_firmware_record(xml: &str, path: &str, sha256: &str) -> Result<String> {
    let owner = owner_in_domain_xml(xml)?.ok_or_else(|| anyhow!("the VM has no owner element"))?;
    if owner.has_firmware_record() {
        bail!("the VM's owner element already holds a firmware record");
    }
    replace_owner(
        xml,
        &Owner {
            firmware_code: Some(path.to_string()),
            firmware_sha256: Some(sha256.to_string()),
            ..owner
        },
    )
}

/// `xml` with the firmware record of a VM made from a captured template replaced by the code file `path` and its
/// SHA-256 `sha256`, which libvirt resolved at the VM's first start. The record of such a VM exists from the create,
/// and the file may have changed since. The other attributes stay. Refuses a definition without an owner element,
/// which no record may create, and an owner element without a capture ID or without a record, which are not this case.
fn refresh_firmware_record(xml: &str, path: &str, sha256: &str) -> Result<String> {
    let owner = owner_in_domain_xml(xml)?.ok_or_else(|| anyhow!("the VM has no owner element"))?;
    if owner.capture_id.is_none() || !owner.has_firmware_record() {
        bail!("the VM's owner element has no capture ID and firmware record to refresh");
    }
    replace_owner(
        xml,
        &Owner {
            firmware_code: Some(path.to_string()),
            firmware_sha256: Some(sha256.to_string()),
            ..owner
        },
    )
}

/// The definition to redefine at a first start that found code file `path` with SHA-256 `sha256`, or `None` when it
/// needs none: a VM without a record takes it (`with_firmware_record`), and a VM from a captured template, whose record
/// the create wrote, takes it only when the file or its hash differs (`refresh_firmware_record`).
///
/// # Errors
///
/// Fails for a definition without an owner element, and for one that holds a record but no capture ID.
fn firmware_record_update(xml: &str, path: &str, sha256: &str) -> Result<Option<String>> {
    let owner = owner_in_domain_xml(xml)?.ok_or_else(|| anyhow!("the VM has no owner element"))?;
    if !owner.has_firmware_record() {
        return with_firmware_record(xml, path, sha256).map(Some);
    }
    if owner.firmware_code.as_deref() == Some(path)
        && owner.firmware_sha256.as_deref() == Some(sha256)
    {
        return Ok(None);
    }
    refresh_firmware_record(xml, path, sha256).map(Some)
}

/// Owned VMs with an expiry, as (UUID, owner) pairs, for the sweep to choose from.
pub fn owned_with_expiry(hv: &Hypervisor) -> Result<Vec<(String, Owner)>> {
    hv.with_conn(|conn| {
        Ok(conn
            .list_all_domains(0)?
            .iter()
            .filter_map(|d| {
                let owner = owner_of(d)?;
                owner.expires?;
                Some((d.get_uuid_string().ok()?, owner))
            })
            .collect())
    })
}

/// Whether `e` is libvirt's "no such domain", at the top of the error or anywhere in its chain, which a context layer
/// leaves in place. A message that flattened the libvirt error into text no longer matches.
fn is_no_domain(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause
            .downcast_ref::<virt::error::Error>()
            .is_some_and(|e| e.code() == ErrorNumber::NoDomain)
    })
}

/// Deletes the VM with `uuid` if it is still owned and expired at `now`, looked up first and read again under the
/// lock, so a VM deleted and recreated meanwhile is left alone. Powers it off first, then deletes its pool volumes,
/// then undefines it, so a failure part-way leaves a domain the next sweep finds again. Returns what was done, or
/// `None` when there was nothing to do.
pub fn expire(hv: &Hypervisor, uuid: &str, now: u64) -> Result<Option<String>> {
    let config = hv.config();
    let m = &config.manage;
    // Another process may delete the VM at any step, also while this call waits for the lock; finding it gone means
    // the work is done.
    let gone = |e: &virt::error::Error| e.code() == ErrorNumber::NoDomain;
    let found = hv.with_conn(|conn| match Domain::lookup_by_uuid_string(conn, uuid) {
        Ok(dom) => Ok(Some(dom)),
        Err(e) if gone(&e) => Ok(None),
        Err(e) => bail!("cannot look up VM {uuid}: {}", e.message()),
    })?;
    let Some(dom) = found else {
        return Ok(None);
    };
    // A VM under a live capture is left for the next sweep, not reported as a failure.
    let changing = match lock_for_change(hv, Target::Domain(&dom), Checks::Mark) {
        Ok(changing) => changing,
        Err(e) if e.downcast_ref::<Captured>().is_some() => {
            tracing::info!("the sweep leaves VM {uuid} for a later sweep: {e}");
            return Ok(None);
        }
        Err(e) if is_no_domain(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    let dom = &*changing.dom;
    hv.with_conn(|conn| {
        if !should_expire(owner_of(dom).as_ref(), now) {
            return Ok(None);
        }
        let name = dom.get_name()?;
        match dom.is_active() {
            Ok(true) => match dom.destroy() {
                Ok(()) => {}
                Err(e) if gone(&e) => return Ok(None),
                Err(e) => bail!("cannot power off '{name}': {}", e.message()),
            },
            Ok(false) => {}
            Err(e) if gone(&e) => return Ok(None),
            Err(e) => bail!("cannot read the state of '{name}': {}", e.message()),
        }
        let xml = match dom.get_xml_desc(sys::VIR_DOMAIN_XML_INACTIVE) {
            Ok(xml) => xml,
            Err(e) if gone(&e) => return Ok(None),
            Err(e) => bail!("cannot read '{name}': {}", e.message()),
        };
        let disks: Vec<DiskInfo> = parse_disks(&xml)?
            .into_iter()
            .filter(|d| d.device == "disk")
            .collect();
        let pool = disk_pool(conn, m)?;
        // libvirt deletes the TPM state and UEFI variables its definition names, so files outside the pool are kept.
        let kept = KeptOutside::of(&xml, pool_dir(&pool)?.as_deref(), &name)?;
        // The saved state of the snapshots goes before the disks, so that a failure keeps the VM with its boot disk.
        let saved_state =
            delete_saved_state(hv, conn, &name, &snapshot_names(dom)?)?.require_complete(&name)?;
        let outcomes = delete_disks_boot_last(&disks, |d| {
            match pool_volume(conn, &pool, &m.disk_pool, d) {
                Some(vol) => match vol.delete(0) {
                    Ok(()) => DiskDeletion::Deleted,
                    Err(e) => DiskDeletion::Failed(e.message().to_string()),
                },
                None => DiskDeletion::NotInPool,
            }
        });
        // A volume left behind keeps the domain, so the next sweep finds the VM again and retries it.
        let mut msg = expiry_report(&name, uuid, &outcomes, &kept)?;
        msg.push_str(&saved_state.note());
        match dom.undefine_flags(kept.undefine_flags()) {
            Ok(_) => Ok(Some(msg)),
            Err(e) if gone(&e) => Ok(None),
            Err(e) => bail!("cannot undefine '{name}': {}", e.message()),
        }
    })
}

/// What happened to one disk of an expiring VM.
#[derive(Debug, PartialEq, Eq)]
enum DiskDeletion {
    Deleted,
    /// Not a volume in `manage.disk_pool`: already deleted, or outside it. It is left in place.
    NotInPool,
    Failed(String),
}

/// Deletes `disks` with `delete` in reverse document order, so the boot disk, which comes first, goes last, and stops
/// at the first failure. A VM kept after a failed deletion therefore still has its boot disk and every disk before
/// the one that failed. Returns each tried disk's source and outcome.
fn delete_disks_boot_last(
    disks: &[DiskInfo],
    mut delete: impl FnMut(&DiskInfo) -> DiskDeletion,
) -> Vec<(String, DiskDeletion)> {
    let mut outcomes = Vec::new();
    for d in disks.iter().rev() {
        let outcome = delete(d);
        let failed = matches!(outcome, DiskDeletion::Failed(_));
        outcomes.push((d.source(), outcome));
        if failed {
            break;
        }
    }
    outcomes
}

/// The log line for an expiry whose disks fared as `outcomes`, given as (source path, outcome) pairs.
///
/// # Errors
///
/// Fails when any pool volume could not be deleted, so the caller keeps the domain for the next sweep to retry.
fn expiry_report(
    name: &str,
    uuid: &str,
    outcomes: &[(String, DiskDeletion)],
    kept: &KeptOutside,
) -> Result<String> {
    let failed: Vec<String> = outcomes
        .iter()
        .filter_map(|(source, o)| match o {
            DiskDeletion::Failed(why) => Some(format!("{source}: {why}")),
            _ => None,
        })
        .collect();
    if !failed.is_empty() {
        bail!(
            "could not delete disk {}; VM '{name}' is kept so the next sweep retries it",
            failed.join(", disk ")
        );
    }
    let mut msg = format!("expired VM '{name}' ({uuid}) deleted");
    msg.push_str(&kept.note());
    for (source, o) in outcomes {
        match o {
            DiskDeletion::Deleted => msg.push_str(&format!("; deleted disk {source}")),
            DiskDeletion::NotInPool => msg.push_str(&format!(
                "; disk {source} is not a volume in manage.disk_pool (already deleted, or outside it), so it was not deleted"
            )),
            DiskDeletion::Failed(_) => {}
        }
    }
    Ok(msg)
}

/// Whether the sweep acts on a VM with this owner element: only a VM this server made, with an expiry that has
/// passed at `now`.
fn should_expire(owner: Option<&Owner>, now: u64) -> bool {
    owner.is_some_and(|o| is_expired(o, now))
}

/// Whether an owner's expiry has passed at `now`. VMs without an expiry never expire.
pub fn is_expired(owner: &Owner, now: u64) -> bool {
    owner.expires.is_some_and(|at| at <= now)
}

/// Undefines a shut-off VM and deletes its disk volumes that are in the disk pool.
pub fn delete(hv: &Hypervisor, name: &str) -> Result<String> {
    let changing = lock_for_change(hv, Target::Managed(name), Checks::Mark)?;
    let dom = &*changing.dom;
    if dom.is_active()? {
        bail!("VM '{name}' is running; shut it down with stop_vm first");
    }
    let xml = inactive_xml(dom)?;
    let disks: Vec<DiskInfo> = parse_disks(&xml)?
        .into_iter()
        .filter(|d| d.device == "disk")
        .collect();
    hv.with_conn(|conn| {
        let config = hv.config();
        let m = &config.manage;
        let pool = if m.disk_pool.is_empty() {
            None
        } else {
            Some(disk_pool(conn, m)?)
        };
        let mut remove = Vec::new();
        let mut kept = Vec::new();
        for d in &disks {
            match pool
                .as_ref()
                .and_then(|p| pool_volume(conn, p, &m.disk_pool, d))
            {
                Some(vol) => remove.push(vol),
                None => kept.push(d.source()),
            }
        }
        // libvirt deletes the TPM state and UEFI variables its definition names, so files outside the pool are kept.
        let dir = match &pool {
            Some(p) => pool_dir(p)?,
            None => None,
        };
        let outside = KeptOutside::of(&xml, dir.as_deref(), name)?;
        // The snapshots go with the definition, so their names are read first: each one's saved state is deleted by
        // its derived name.
        let snapshots = snapshot_names(dom)?;
        dom.undefine_flags(outside.undefine_flags())
            .map_err(|e| anyhow!("cannot undefine '{name}': {}", e.message()))?;

        let mut msg = format!("deleted VM '{name}'");
        for vol in remove {
            let path = vol.get_path().unwrap_or_default();
            match vol.delete(0) {
                Ok(()) => msg.push_str(&format!("; deleted disk {path}")),
                Err(e) => msg.push_str(&format!("; could not delete disk {path}: {}", e.message())),
            }
        }
        if pool.is_some() {
            match delete_saved_state(hv, conn, name, &snapshots) {
                Ok(removal) => msg.push_str(&removal.note()),
                Err(e) => msg.push_str(&format!(
                    "; could not reach the disk pool to delete the saved state of the VM's snapshots: {e:#}"
                )),
            }
        }
        if !kept.is_empty() {
            msg.push_str(&format!(
                "; left disks outside manage.disk_pool in place: {}",
                kept.join(", ")
            ));
        }
        msg.push_str(&outside.note());
        Ok(msg)
    })
}

/// The directory of the pool `manage.disk_pool` names, or `None` when it is unset, missing or has no directory. It
/// serves a hint, so a lookup that fails reads as no directory.
pub fn disk_pool_dir(hv: &Hypervisor) -> Option<PathBuf> {
    let name = &hv.config().manage.disk_pool;
    if name.is_empty() {
        return None;
    }
    hv.with_conn(|conn| {
        let pool = StoragePool::lookup_by_name(conn, name)?;
        pool_dir(&pool)
    })
    .ok()
    .flatten()
}

/// The directory `pool` keeps its volumes in, from its XML target path; `None` when the pool has none.
pub(crate) fn pool_dir(pool: &StoragePool) -> Result<Option<PathBuf>> {
    hypervisor::pool_target(&pool.get_xml_desc(0)?)
}

/// Hardware summary of a VM's persistent configuration.
pub fn describe(hv: &Hypervisor, name: &str) -> Result<Value> {
    let dom = hv.manage_domain(name)?;
    let xml = inactive_xml(&dom)?;
    let doc = roxmltree::Document::parse(&xml)?;
    let root = doc.root_element();
    let text = |tag: &str| {
        child(root, tag)
            .and_then(|n| n.text())
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    let vcpu = child(root, "vcpu");
    let os = child(root, "os");
    let uefi =
        os.is_some_and(|o| o.attribute("firmware") == Some("efi") || child(o, "loader").is_some());
    // The persistent element: a running VM's live one lacks what a redefinition added.
    let recorded = owner_in_domain_xml(&xml)?.and_then(|o| o.secure_boot);
    let (secure_boot, secure_boot_mode) = secure_boot_fields(uefi, os, recorded);
    let devices = child(root, "devices");
    let has = |tag: &str| devices.is_some_and(|d| child(d, tag).is_some());

    let config = hv.config();
    let m = &config.manage;
    let disks: Vec<Value> = hv.with_conn(|conn| {
        let pool = if m.disk_pool.is_empty() { None } else { disk_pool(conn, m).ok() };
        Ok(parse_disks(&xml)?
            .iter()
            .map(|d| {
                let in_pool = d.device == "disk" && pool.as_ref().and_then(|p| pool_volume(conn, p, &m.disk_pool, d)).is_some();
                let mut v = json!({ "target": d.target, "device": d.device, "bus": d.bus, "source": d.source() });
                if d.device == "disk" {
                    v["in_disk_pool"] = json!(in_pool);
                }
                v
            })
            .collect())
    })?;
    // The variables and TPM state saved with snapshots, and any journal, as the pool lists them. A VM with none, and a
    // pool that cannot be read, show empty lists.
    let snapshots = snapshot_names(&dom).unwrap_or_default();
    let volumes = pool_names(hv).unwrap_or_default();
    let state = snapshot_state::listing(name, &snapshots, &volumes);
    let unfinished: Vec<String> = snapshot_revert::unfinished(name, &volumes)
        .into_iter()
        .map(|found| found.snapshot)
        .collect();
    // The port exists only while the VM runs, and only the live definition has it.
    let vnc = if dom.is_active()? {
        graphics::vnc_endpoint(&dom.get_xml_desc(0)?)
            .map(|(address, port)| json!({ "address": address, "port": port }))
    } else {
        None
    };
    Ok(json!({
        "name": name,
        "state": hypervisor::state_name(&dom),
        "created_by_this_server": is_owned(&dom),
        "vcpus": vcpu.and_then(|v| v.attribute("current")).map(str::to_string).unwrap_or_else(|| text("vcpu")),
        "max_vcpus": text("vcpu"),
        "memory_mib": kib_text(&xml, "currentMemory").or_else(|| kib_text(&xml, "memory")).map(|k| k / 1024),
        "firmware": if uefi { "uefi" } else { "bios" },
        "secure_boot": secure_boot,
        "secure_boot_mode": secure_boot_mode,
        "tpm": has("tpm"),
        "snapshots_with_saved_state": state.saved.keys().collect::<Vec<_>>(),
        "saved_state_volumes": state.volumes,
        "unfinished_reverts": unfinished,
        "hibernate": suspends_to_disk(root),
        "displays": graphics::displays(&xml)?,
        "vnc": vnc,
        "disks": disks,
        "interfaces": parse_nics(&xml)?,
        "note": "vcpus/memory are the persistent configuration and take effect at the next boot",
    }))
}

/// Changes vCPUs and/or memory in the persistent configuration (applies at next boot).
pub fn set_resources(
    hv: &Hypervisor,
    name: &str,
    vcpus: Option<u32>,
    memory_mib: Option<u64>,
) -> Result<String> {
    let config = hv.config();
    let m = &config.manage;
    if vcpus.is_none() && memory_mib.is_none() {
        bail!("provide vcpus and/or memory_mib");
    }
    let changing = lock_for_change(hv, Target::Managed(name), Checks::MarkAndJournal)?;
    let dom = &*changing.dom;
    // The definition keeps a display password through a rewrite, and so serves the checks and the rewrite only.
    let xml = definition_xml(dom)?;
    let doc = roxmltree::Document::parse(&xml)?;
    let cfg = sys::VIR_DOMAIN_AFFECT_CONFIG;
    let mut done = Vec::new();
    if let Some(n) = vcpus {
        check_vcpus(m, n)?;
        match with_vcpus(&xml, n)? {
            Some(rewritten) => hv.with_conn(|conn| {
                Domain::define_xml(conn, &rewritten)
                    .map_err(|e| anyhow!("cannot set vCPUs: {}", e.message()))?;
                Ok(())
            })?,
            None => {
                let max: u32 = child(doc.root_element(), "vcpu")
                    .and_then(|v| v.text())
                    .and_then(|t| t.trim().parse().ok())
                    .context("cannot read the VM's vcpu count")?;
                // The current count may never exceed the maximum, so order the two calls.
                let steps = if n >= max {
                    [cfg | sys::VIR_DOMAIN_VCPU_MAXIMUM, cfg]
                } else {
                    [cfg, cfg | sys::VIR_DOMAIN_VCPU_MAXIMUM]
                };
                for flags in steps {
                    dom.set_vcpus_flags(n, flags)
                        .map_err(|e| anyhow!("cannot set vCPUs: {}", e.message()))?;
                }
            }
        }
        done.push(format!("{n} vCPUs"));
    }
    if let Some(mib) = memory_mib {
        check_memory(m, mib)?;
        let kib = mib * 1024;
        let max = kib_text(&xml, "memory").context("cannot read the VM's memory size")?;
        let steps = if kib >= max {
            [cfg | sys::VIR_DOMAIN_MEM_MAXIMUM, cfg]
        } else {
            [cfg, cfg | sys::VIR_DOMAIN_MEM_MAXIMUM]
        };
        for flags in steps {
            dom.set_memory_flags(kib, flags)
                .map_err(|e| anyhow!("cannot set memory: {}", e.message()))?;
        }
        done.push(format!("{mib} MiB memory"));
    }
    let mut msg = format!("VM '{name}' configured with {}", done.join(" and "));
    if dom.is_active()? {
        msg.push_str(
            "; the VM is running, so this takes effect after it is shut down and started again",
        );
    }
    Ok(msg)
}

/// Creates a new volume in the disk pool and attaches it as a virtio disk.
pub fn attach_disk(hv: &Hypervisor, name: &str, size_gib: u64) -> Result<String> {
    let config = hv.config();
    let m = &config.manage;
    check_disk(m, size_gib)?;
    let changing = lock_for_change(hv, Target::Managed(name), Checks::MarkAndJournal)?;
    let dom = &*changing.dom;
    let used: Vec<String> = parse_disks(&inactive_xml(dom)?)?
        .into_iter()
        .map(|d| d.target)
        .collect();
    let target = ('b'..='z')
        .map(|c| format!("vd{c}"))
        .find(|t| !used.contains(t))
        .context("no free virtio disk target left")?;
    hv.with_conn(|conn| {
        let pool = disk_pool(conn, m)?;
        let vol_name = format!("{name}-{target}.qcow2");
        let vol = create_volume(&pool, &vol_name, size_gib)?;
        // A file path rather than a pool/volume reference, like virt-manager writes it:
        // some distributions' AppArmor setup does not label volume-type disks.
        let xml = format!(
            "<disk type='file' device='disk'><driver name='qemu' type='qcow2' discard='unmap'/>\
             <source file='{}'/><target dev='{target}' bus='virtio'/></disk>",
            esc(&vol.get_path()?)
        );
        if let Err(e) = dom.attach_device_flags(&xml, live_and_config(dom)?) {
            let _ = vol.delete(0);
            bail!("cannot attach disk: {}{}", e.message(), running_hint(dom));
        }
        Ok(format!(
            "attached new {size_gib} GiB disk {}/{vol_name} to '{name}' as {target}",
            m.disk_pool
        ))
    })
}

/// Detaches a disk from a shut-off VM and deletes its volume if it is in the disk pool.
pub fn detach_disk(hv: &Hypervisor, name: &str, target: &str) -> Result<String> {
    let config = hv.config();
    let m = &config.manage;
    let changing = lock_for_change(hv, Target::Managed(name), Checks::MarkAndJournal)?;
    let dom = &*changing.dom;
    if dom.is_active()? {
        bail!(
            "VM '{name}' is running; shut it down with stop_vm first (the disk is deleted after detaching)"
        );
    }
    let xml = inactive_xml(dom)?;
    let disk = parse_disks(&xml)?
        .into_iter()
        .find(|d| d.target == target && d.device == "disk")
        .with_context(|| format!("VM '{name}' has no disk with target '{target}' (CD-ROMs are changed with set_cdrom)"))?;
    hv.with_conn(|conn| {
        let vol = if m.disk_pool.is_empty() {
            None
        } else {
            pool_volume(conn, &disk_pool(conn, m)?, &m.disk_pool, &disk)
        };
        dom.detach_device_flags(&xml[disk.range.clone()], sys::VIR_DOMAIN_AFFECT_CONFIG)
            .map_err(|e| anyhow!("cannot detach {target}: {}", e.message()))?;
        let mut msg = format!("detached {target} from '{name}'");
        match vol {
            Some(vol) => match vol.delete(0) {
                Ok(()) => msg.push_str(&format!("; deleted {}", disk.source())),
                Err(e) => msg.push_str(&format!(
                    "; could not delete {}: {}",
                    disk.source(),
                    e.message()
                )),
            },
            None => msg.push_str(&format!(
                "; {} is outside manage.disk_pool and was left in place",
                disk.source()
            )),
        }
        Ok(msg)
    })
}

/// Inserts an ISO into a CD-ROM drive, or ejects it with `iso: None`. Without
/// `target` the first CD-ROM drive is used; a shut-off VM without one gets a new drive. A `target` of the form
/// `sd<letter>` that no device uses adds a drive there on a shut-off VM, up to q35's six SATA ports.
pub fn set_cdrom(
    hv: &Hypervisor,
    name: &str,
    target: Option<&str>,
    iso: Option<&str>,
) -> Result<String> {
    let iso = iso.map(|p| iso_file(hv, p)).transpose()?;
    let changing = lock_for_change(hv, Target::Managed(name), Checks::MarkAndJournal)?;
    let dom = &*changing.dom;
    let active = dom.is_active()?;
    // The live definition carries the fields libvirt compares when changing media.
    let xml = if active {
        dom.get_xml_desc(0)?
    } else {
        inactive_xml(dom)?
    };
    let disks = parse_disks(&xml)?;
    let source = iso
        .as_deref()
        .map(|p| format!("<source file='{}'/>", esc(&p.to_string_lossy())))
        .unwrap_or_default();
    let what = match &iso {
        Some(p) => format!("inserted {}", p.display()),
        None => "ejected the medium".to_string(),
    };
    let cdrom = match plan_cdrom(name, &disks, active, target)? {
        CdromPlan::Change(i) => &disks[i],
        CdromPlan::Add(t) => {
            let dev = format!(
                "<disk type='file' device='cdrom'><driver name='qemu' type='raw'/>{source}<target dev='{t}' bus='sata'/><readonly/></disk>"
            );
            dom.attach_device_flags(&dev, sys::VIR_DOMAIN_AFFECT_CONFIG)
                .map_err(|e| anyhow!("cannot add a CD-ROM drive: {}", e.message()))?;
            return Ok(format!("added CD-ROM drive {t} to '{name}' and {what}"));
        }
    };

    // Keep the drive's definition and swap only its <source>.
    let el = &xml[cdrom.range.clone()];
    let doc = roxmltree::Document::parse(el)?;
    let root = doc.root_element();
    let body_start = el.find('>').context("malformed disk element")? + 1;
    // Replace the old <source> in place, or insert the new one before <target>.
    let cut = match (child(root, "source"), child(root, "target")) {
        (Some(s), _) => s.range(),
        (None, Some(t)) => t.range().start..t.range().start,
        (None, None) => body_start..body_start,
    };
    let dev = format!(
        "<disk type='file' device='cdrom'>{}{source}{}",
        &el[body_start..cut.start],
        &el[cut.end..]
    );
    dom.update_device_flags(&dev, live_and_config(dom)?)
        .map_err(|e| anyhow!("cannot change media in {}: {}", cdrom.target, e.message()))?;
    Ok(format!("{what} in {} of '{name}'", cdrom.target))
}

/// Refuses `set_display` on a VM with a managed-save image: the next start restores the saved memory with the old
/// display and ignores the new definition. `saved` is whether libvirt reports the image.
fn refuse_saved_state(name: &str, saved: bool) -> Result<()> {
    if saved {
        bail!(
            "VM '{name}' has saved state, which would restore its old display at the next start; discard the saved \
             state, and the memory in it, with `virsh managedsave-remove {name}`, then try again"
        );
    }
    Ok(())
}

/// The flags `definition_xml` reads a definition with: the persistent one, with the security info. libvirt leaves
/// `passwd` and `passwdValidTo` out of `<graphics>` unless `VIR_DOMAIN_XML_SECURE` is set, so without it a password
/// would be neither seen nor kept when the definition is written back.
const DEFINITION_XML_FLAGS: u32 = sys::VIR_DOMAIN_XML_INACTIVE | sys::VIR_DOMAIN_XML_SECURE;

/// Replaces the `<graphics>` elements of a shut-off VM's persistent definition with those of `display`, and nothing
/// else. The VM must be one the server may manage, and not under a capture. The definition it reads holds secrets, so it
/// serves the check and the rewrite only, and no log line, error or reply carries any of it.
pub fn set_display(hv: &Hypervisor, name: &str, display: DisplayKind) -> Result<String> {
    let changing = lock_for_change(hv, Target::Managed(name), Checks::MarkAndJournal)?;
    let dom = &*changing.dom;
    if dom.is_active()? {
        bail!(
            "VM '{name}' is running; shut it down with stop_vm first (the display changes at the next start)"
        );
    }
    refuse_saved_state(
        name,
        dom.has_managed_save(0)
            .map_err(|e| anyhow!("cannot read the saved state of '{name}': {}", e.message()))?,
    )?;
    let xml = graphics::with_display(&definition_xml(dom)?, display)
        .with_context(|| format!("cannot change the display of VM '{name}'"))?;
    hv.with_conn(|conn| {
        Domain::define_xml(conn, &xml)
            .map_err(|e| anyhow!("cannot redefine '{name}': {}", e.message()))?;
        Ok(())
    })?;
    Ok(format!(
        "set the display of '{name}' to {}; it applies from the next start, and start_vm names the VNC port",
        display.word()
    ))
}

/// The suffix `start_vm` adds to its reply: where the VNC display of the running VM listens, or nothing when the
/// server may not manage the VM, it has no VNC display, or the live definition cannot be read. The address and port
/// of a VM the server does not manage are the operator's business.
pub fn vnc_note(hv: &Hypervisor, dom: &Domain) -> String {
    if !hv.can_manage(dom) {
        return String::new();
    }
    dom.get_xml_desc(0)
        .ok()
        .and_then(|xml| graphics::vnc_endpoint(&xml))
        .map(|(address, port)| format!("; VNC on {address}:{port}"))
        .unwrap_or_default()
}

pub fn attach_nic(hv: &Hypervisor, name: &str, network: &str) -> Result<String> {
    let config = hv.config();
    let m = &config.manage;
    let changing = lock_for_change(hv, Target::Managed(name), Checks::MarkAndJournal)?;
    let dom = &*changing.dom;
    hv.with_conn(|conn| check_network(conn, m, network))?;
    let before: Vec<String> = parse_nics(&inactive_xml(dom)?)?
        .into_iter()
        .map(|n| n.mac)
        .collect();
    let xml = format!(
        "<interface type='network'><source network='{}'/><model type='virtio'/></interface>",
        esc(network)
    );
    dom.attach_device_flags(&xml, live_and_config(dom)?)
        .map_err(|e| {
            anyhow!(
                "cannot attach network interface: {}{}",
                e.message(),
                running_hint(dom)
            )
        })?;
    let mac = parse_nics(&inactive_xml(dom)?)?
        .into_iter()
        .map(|n| n.mac)
        .find(|mac| !before.contains(mac))
        .unwrap_or_default();
    Ok(format!(
        "attached a network interface on '{network}' to '{name}' (MAC {mac})"
    ))
}

pub fn detach_nic(hv: &Hypervisor, name: &str, mac: &str) -> Result<String> {
    let changing = lock_for_change(hv, Target::Managed(name), Checks::MarkAndJournal)?;
    let dom = &*changing.dom;
    let xml = inactive_xml(dom)?;
    let nic = parse_nics(&xml)?
        .into_iter()
        .find(|n| n.mac.eq_ignore_ascii_case(mac))
        .with_context(|| format!("VM '{name}' has no network interface with MAC {mac}"))?;
    dom.detach_device_flags(&xml[nic.range.clone()], live_and_config(dom)?)
        .map_err(|e| anyhow!("cannot detach network interface: {}", e.message()))?;
    Ok(format!(
        "detached network interface {} from '{name}'",
        nic.mac
    ))
}

/// Whether `snapshot_create` copies a VM's variables and TPM state into the pool with the snapshot: for a shut-off VM
/// the server created, with a pool to put them in. A revert restores the state only for such a VM, because it writes
/// the files under the management lock, which a VM without an owner element does not take. A running VM's files are
/// not copied.
fn saves_state(owned: bool, shut_off: bool, pool_set: bool) -> bool {
    owned && shut_off && pool_set
}

/// What `snapshot_create` tells about the variables and TPM state of a shut-off VM that the server did not create,
/// when the VM has some.
const NOT_OWNED_UNSAVED: &str = "no variables or TPM state was saved, because the server did not create the VM, and a \
     revert restores that state only for a VM it created";

pub fn snapshot_create(
    hv: &Hypervisor,
    name: &str,
    snapshot: &str,
    description: Option<&str>,
) -> Result<String> {
    check_name(snapshot, "snapshot name")?;
    snapshot_state::check_vm(name)?;
    let changing = lock_for_change(hv, Target::Managed(name), Checks::MarkAndJournal)?;
    let dom = &*changing.dom;
    let xml = format!(
        "<domainsnapshot><name>{}</name><description>{}</description></domainsnapshot>",
        esc(snapshot),
        esc(description.unwrap_or_default())
    );
    let mut calls = LibvirtSnapshot {
        dom,
        snapshot,
        xml,
        taken: None,
    };
    // The guard is there exactly when the VM has an owner element, as in `snapshot_revert`.
    let owned = changing.guard.is_some();
    let shut_off = !dom.is_active()?;
    let pool_set = !hv.config().manage.disk_pool.is_empty();
    let mut saved = if saves_state(owned, shut_off, pool_set) {
        let xml = inactive_xml(dom)?;
        hv.with_conn(|conn| {
            let mut pool = PoolVolumes::open(hv, conn)?;
            // Only the state the definition names as the pool's own volumes is copied.
            let definition = snapshot_state::definition(&xml, pool.dir()?.as_deref(), name)?;
            snapshot_state::create(&mut calls, &mut pool, name, snapshot, &definition)
        })?
    } else {
        snapshot_state::create_running(&mut calls, name)?
    };
    if !owned && shut_off && pool_set && keeps_state(&inactive_xml(dom)?, name)? {
        saved.unsaved.push(NOT_OWNED_UNSAVED.to_string());
    }
    let mut msg = format!(
        "created snapshot '{snapshot}' of '{name}' ({})",
        hypervisor::state_name(dom)
    );
    if saved.vars {
        msg.push_str(&format!(
            "; saved its variables as {}",
            volnames::snapshot_vars_name(name, snapshot)
        ));
    }
    if saved.tpm {
        msg.push_str(&format!(
            "; saved its TPM state as {}",
            volnames::snapshot_tpm_name(name, snapshot)
        ));
    }
    for why in &saved.unsaved {
        msg.push_str(&format!("; {why}"));
    }
    Ok(msg)
}

/// The names of the snapshots of `dom`.
///
/// # Errors
///
/// Fails when libvirt cannot list them.
fn snapshot_names(dom: &Domain) -> Result<Vec<String>> {
    let snapshots = dom
        .list_all_snapshots(0)
        .map_err(|e| anyhow!("cannot list the snapshots: {}", e.message()))?;
    Ok(snapshots.iter().filter_map(|s| s.get_name().ok()).collect())
}

/// Deletes the saved variables and TPM state of every snapshot of `vm`, and every other copy and journal of it, from
/// `disk_pool`: those of `snapshots` by derived name, and those that `copy_of` reads from the pool's listing.
///
/// # Errors
///
/// Fails when the pool cannot be opened.
fn delete_saved_state(
    hv: &Hypervisor,
    conn: &Connect,
    vm: &str,
    snapshots: &[String],
) -> Result<snapshot_state::Removal> {
    let mut pool = PoolVolumes::open(hv, conn)?;
    Ok(snapshot_state::delete_all(&mut pool, vm, snapshots))
}

/// The libvirt snapshot that `snapshot_create` makes, and deletes again when a copy of the state fails.
struct LibvirtSnapshot<'a> {
    dom: &'a Domain,
    snapshot: &'a str,
    xml: String,
    taken: Option<DomainSnapshot>,
}

impl snapshot_state::SnapshotCalls for LibvirtSnapshot<'_> {
    fn take(&mut self) -> Result<()> {
        let snapshot = self.snapshot;
        let taken = DomainSnapshot::create_xml(self.dom, &self.xml, 0).map_err(|e| {
            let mut msg = format!("cannot create snapshot '{snapshot}': {}", e.message());
            if e.message().contains("pflash") {
                msg.push_str(
                    " (a running UEFI VM cannot be snapshotted here; shut it down with stop_vm first)",
                );
            }
            anyhow!(msg)
        })?;
        self.taken = Some(taken);
        Ok(())
    }

    fn remove(&mut self) -> Result<()> {
        let taken = self.taken.take().context("the snapshot was not taken")?;
        taken.delete(0).map_err(|e| anyhow!("{}", e.message()))
    }
}

/// The snapshots of a VM, and what the pool holds of their saved state.
pub struct SnapshotListing {
    pub snapshots: Vec<Value>,
    /// Copies of no snapshot that exists, and journals, named for the reply to tell. Empty when there are none.
    pub leftovers: Vec<String>,
    /// What to do about the journals of reverts that were cut short, when the pool shows any.
    pub unfinished: Option<String>,
}

/// The names of every volume in `disk_pool`, or `None` when the pool is not set or cannot be read. A listing that
/// serves a read-only call fails quietly: the call shows what it can.
fn pool_names(hv: &Hypervisor) -> Option<Vec<String>> {
    if hv.config().manage.disk_pool.is_empty() {
        return None;
    }
    hv.with_conn(|conn| PoolVolumes::open(hv, conn)?.names())
        .map_err(|e| tracing::warn!("cannot list the disk pool: {e:#}"))
        .ok()
}

pub fn snapshot_list(hv: &Hypervisor, name: &str) -> Result<SnapshotListing> {
    let dom = hv.manage_domain(name)?;
    let mut out = Vec::new();
    let snapshots = dom.list_all_snapshots(0)?;
    let mut names = Vec::new();
    for snap in &snapshots {
        names.extend(snap.get_name().ok());
    }
    let volumes = pool_names(hv);
    let state = volumes
        .as_deref()
        .map(|volumes| snapshot_state::listing(name, &names, volumes));
    let unfinished = volumes
        .as_deref()
        .map(|volumes| snapshot_revert::unfinished(name, volumes))
        .filter(|found| !found.is_empty())
        .map(|found| snapshot_revert::refusal(name, &found));
    for snap in snapshots {
        let xml = snap.get_xml_desc(0)?;
        let doc = roxmltree::Document::parse(&xml)?;
        let root = doc.root_element();
        let text = |tag: &str| child(root, tag).and_then(|n| n.text()).map(str::to_string);
        let mut entry = json!({
            "name": text("name"),
            "description": text("description"),
            "vm_state": text("state"),
            "created": text("creationTime").and_then(|t| t.parse::<i64>().ok()),
            "parent": child(root, "parent").and_then(|p| child(p, "name")).and_then(|n| n.text()),
            "current": snap.is_current(0).unwrap_or(false),
        });
        // What the pool holds for this snapshot, when the pool could be read.
        if let Some(state) = &state {
            let kinds = text("name")
                .and_then(|n| state.saved.get(&n))
                .map(|kinds| kinds.iter().map(|k| state_kind_label(*k)).collect())
                .unwrap_or_else(Vec::<&str>::new);
            entry["saved_state"] = json!(kinds);
        }
        out.push(entry);
    }
    out.sort_by_key(|v| v["created"].as_i64());
    Ok(SnapshotListing {
        snapshots: out,
        leftovers: state.map(|s| s.leftovers).unwrap_or_default(),
        unfinished,
    })
}

/// What a kind of saved state is called in the listings.
fn state_kind_label(kind: volnames::StateKind) -> &'static str {
    match kind {
        volnames::StateKind::Vars => "variables",
        volnames::StateKind::Tpm => "tpm",
    }
}

/// A snapshot to revert to, and whether the VM was running when it was taken, so the revert starts the VM.
pub struct RevertTarget {
    pub dom: Domain,
    pub snap: DomainSnapshot,
    /// The snapshot was taken while the VM ran, so the revert boots it.
    pub running: bool,
    /// The revert leaves the VM active, running or paused, so it counts toward `max_total_memory_mib`.
    pub activates: bool,
    /// The memory of the domain the revert restores, when the snapshot records it.
    pub memory_mib: Option<u64>,
}

/// Looks up the managed VM `name` and its snapshot `snapshot` for a revert.
pub fn snapshot_target(hv: &Hypervisor, name: &str, snapshot: &str) -> Result<RevertTarget> {
    let dom = hv.manage_domain(name)?;
    let snap = DomainSnapshot::lookup_by_name(&dom, snapshot, 0)
        .map_err(|e| anyhow!("snapshot '{snapshot}' not found: {}", e.message()))?;
    let xml = snap.get_xml_desc(0)?;
    let running = snapshot_was_running(&xml)?;
    let activates = running || snapshot_state(&xml)?.as_deref() == Some("paused");
    let memory_mib = snapshot_memory_mib(&xml)?;
    Ok(RevertTarget {
        dom,
        snap,
        running,
        activates,
        memory_mib,
    })
}

/// The state a snapshot's XML says the VM was in when it was taken.
fn snapshot_state(xml: &str) -> Result<Option<String>> {
    let doc = roxmltree::Document::parse(xml)?;
    Ok(doc
        .root_element()
        .children()
        .find(|n| n.has_tag_name("state"))
        .and_then(|n| n.text())
        .map(str::to_string))
}

/// Whether a snapshot's XML says the VM was running when it was taken.
fn snapshot_was_running(xml: &str) -> Result<bool> {
    Ok(snapshot_state(xml)?.as_deref() == Some("running"))
}

/// The memory, in MiB rounded up, of the domain a snapshot restores, from its `<domain><memory>`; `None` when the
/// snapshot records no domain.
fn snapshot_memory_mib(xml: &str) -> Result<Option<u64>> {
    let doc = roxmltree::Document::parse(xml)?;
    let Some(memory) = doc
        .root_element()
        .children()
        .find(|n| n.has_tag_name("domain"))
        .and_then(|d| d.children().find(|n| n.has_tag_name("memory")))
    else {
        return Ok(None);
    };
    let value: u64 = memory
        .text()
        .unwrap_or_default()
        .trim()
        .parse()
        .context("the snapshot's domain memory is not a number")?;
    let unit: u64 = match memory.attribute("unit").unwrap_or("KiB") {
        "b" | "bytes" => 1,
        "KB" => 1000,
        "k" | "KiB" => 1 << 10,
        "MB" => 1000 * 1000,
        "M" | "MiB" => 1 << 20,
        "GB" => 1000 * 1000 * 1000,
        "G" | "GiB" => 1 << 30,
        "TB" => 1000 * 1000 * 1000 * 1000,
        "T" | "TiB" => 1 << 40,
        other => bail!("the snapshot's domain memory has an unknown unit '{other}'"),
    };
    Ok(Some(value.saturating_mul(unit).div_ceil(1 << 20)))
}

/// Reverts to `target`'s snapshot: paused when it was running, so the caller can open the console before the guest
/// runs on, and as recorded otherwise.
pub fn snapshot_revert(target: &RevertTarget, snapshot: &str) -> Result<()> {
    let flags = if target.running {
        sys::VIR_DOMAIN_SNAPSHOT_REVERT_PAUSED
    } else {
        0
    };
    target
        .snap
        .revert(flags)
        .map_err(|e| anyhow!("cannot revert to '{snapshot}': {}", e.message()))?;
    Ok(())
}

/// Whether the definition `xml` of VM `vm` has any variables or TPM state, wherever it is kept, so that a revert needs
/// the pool to tell whether the pool holds it. A BIOS VM without a TPM does not.
fn keeps_state(xml: &str, vm: &str) -> Result<bool> {
    Ok(snapshot_revert::keeps_state(&snapshot_state::definition(
        xml, None, vm,
    )?))
}

/// Refuses what a revert of the VM of `target` to `snapshot` may not do, before anything changes, for a VM whose state
/// files the revert writes (one the server created): a journal of an unfinished revert to another snapshot, and a
/// running VM whose snapshot has saved state. The pool is read, and a pool that cannot be read refuses, unless the VM
/// has no variables and no TPM state, which the pool could not hold. The funnel's check, for every other call, always
/// refuses on a pool it cannot read.
///
/// # Errors
///
/// Fails with each of those refusals, and when the pool cannot be read.
pub fn check_revert(hv: &Hypervisor, target: &RevertTarget, snapshot: &str) -> Result<()> {
    if hv.config().manage.disk_pool.is_empty() {
        return Ok(());
    }
    let name = target.dom.get_name()?;
    let volumes = match hv.with_conn(|conn| PoolVolumes::open(hv, conn)?.names()) {
        Ok(volumes) => volumes,
        Err(e) if !keeps_state(&inactive_xml(&target.dom)?, &name)? => {
            tracing::warn!("cannot read the disk pool to look for journals of '{name}': {e:#}");
            return Ok(());
        }
        Err(e) => {
            return Err(e.context(format!(
                "cannot read the disk pool to look for the saved state of snapshot '{snapshot}'"
            )));
        }
    };
    snapshot_revert::check_revert(
        &name,
        snapshot,
        &volumes,
        target.dom.is_active()?,
        target.activates,
    )
}

/// Reverts the VM of `target`, which was snapshotted shut off, to `snapshot`, and its variables and TPM state with it
/// when `owned` says the server created the VM and the snapshot saved them (`snapshot_revert::revert`). A VM the server
/// did not create, and a server with no disk pool, revert the disk only. Returns what to add to the reply.
///
/// # Errors
///
/// Fails as `snapshot_revert::revert` does, and when the pool or the definition cannot be read.
pub fn revert_shut_off(
    hv: &Hypervisor,
    target: &RevertTarget,
    name: &str,
    snapshot: &str,
    owned: bool,
) -> Result<String> {
    if !owned || hv.config().manage.disk_pool.is_empty() {
        snapshot_revert(target, snapshot)?;
        return Ok(String::new());
    }
    let xml = inactive_xml(&target.dom)?;
    hv.with_conn(|conn| {
        let pool = match PoolVolumes::open(hv, conn) {
            Ok(pool) => pool,
            // A VM with no variables and no TPM state needs nothing from the pool.
            Err(e) if !keeps_state(&xml, name)? => {
                tracing::warn!("cannot open the disk pool for the revert of '{name}': {e:#}");
                snapshot_revert(target, snapshot)?;
                return Ok(String::new());
            }
            Err(e) => return Err(e),
        };
        // Only the state the definition names as the pool's own volumes is written.
        let definition = snapshot_state::definition(&xml, pool.dir()?.as_deref(), name)?;
        let mut io = snapshot_revert::LibvirtRevertIo::new(pool, &target.snap, snapshot);
        Ok(snapshot_revert::revert(&mut io, name, snapshot, &definition)?.note())
    })
}

/// Rolls back the unfinished revert of the VM `name` to `snapshot`: copies the journal's variables and TPM state back
/// and deletes it, whether or not the snapshot still exists. The caller holds the management lock, as `held` shows.
///
/// # Errors
///
/// Fails when the VM runs, has no owner element or no disk pool is set, and as `snapshot_revert::abandon` does.
pub fn abandon_revert(
    hv: &Hypervisor,
    dom: &Domain,
    name: &str,
    snapshot: &str,
    held: Option<&Held>,
) -> Result<String> {
    if held.is_none() || hv.config().manage.disk_pool.is_empty() {
        bail!("VM '{name}' has no unfinished revert to snapshot '{snapshot}'");
    }
    if dom.is_active()? {
        bail!(
            "VM '{name}' is running; run stop_vm first, because the rollback writes its variables and TPM state"
        );
    }
    let xml = inactive_xml(dom)?;
    hv.with_conn(|conn| {
        let mut pool = PoolVolumes::open(hv, conn)?;
        let definition = snapshot_state::definition(&xml, pool.dir()?.as_deref(), name)?;
        let done = snapshot_revert::abandon(&mut pool, name, snapshot, &definition)?;
        Ok(format!(
            "rolled back the unfinished revert of '{name}' to snapshot '{snapshot}'{}; the disk stays as the revert \
             left it",
            done.note()
        ))
    })
}

pub fn snapshot_delete(hv: &Hypervisor, name: &str, snapshot: &str) -> Result<String> {
    let changing = lock_for_change(hv, Target::Managed(name), Checks::MarkAndJournal)?;
    let snap = match DomainSnapshot::lookup_by_name(&changing.dom, snapshot, 0) {
        Ok(snap) => snap,
        Err(e) => {
            let not_found = anyhow!("snapshot '{snapshot}' not found: {}", e.message());
            // A copy stays when its snapshot went without it: a failed delete, or a snapshot removed outside the
            // server. Only libvirt's own "no such snapshot" says that; any other failure leaves the copies alone.
            if e.code() != ErrorNumber::NoDomainSnapshot {
                return Err(not_found);
            }
            return match delete_snapshot_state(hv, name, snapshot) {
                Ok(removal) => {
                    snapshot_state::gone_reply(name, snapshot, &removal).ok_or(not_found)
                }
                Err(_) => Err(not_found),
            };
        }
    };
    snap.delete(0)
        .map_err(|e| anyhow!("cannot delete snapshot '{snapshot}': {}", e.message()))?;
    let mut msg = format!("deleted snapshot '{snapshot}' of '{name}'");
    // The saved state goes after the snapshot, so that a failure leaves copies that `delete_vm` and a repeated
    // `snapshot_delete` still find, never a snapshot whose state is gone.
    if !hv.config().manage.disk_pool.is_empty() {
        match delete_snapshot_state(hv, name, snapshot) {
            Ok(removal) => msg.push_str(&removal.note()),
            Err(e) => msg.push_str(&format!(
                "; could not reach the disk pool to delete the saved state of the snapshot: {e:#}"
            )),
        }
    }
    Ok(msg)
}

/// Deletes the copies of snapshot `snapshot` of `vm` from `disk_pool`, by their derived names.
///
/// # Errors
///
/// Fails when the pool is not set or cannot be opened.
fn delete_snapshot_state(
    hv: &Hypervisor,
    vm: &str,
    snapshot: &str,
) -> Result<snapshot_state::Removal> {
    hv.with_conn(|conn| {
        let mut pool = PoolVolumes::open(hv, conn)?;
        Ok(snapshot_state::delete_snapshot(&mut pool, vm, snapshot))
    })
}

#[derive(Serialize)]
pub struct IsoFile {
    path: String,
    size_bytes: u64,
}

/// `.iso` files in `manage.iso_dirs` (searched up to three directory levels deep).
pub fn list_isos(m: &Manage) -> Vec<IsoFile> {
    fn walk(dir: &Path, depth: u32, out: &mut Vec<IsoFile>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if meta.is_dir() && depth < 3 {
                walk(&path, depth + 1, out);
            } else if meta.is_file()
                && path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("iso"))
            {
                out.push(IsoFile {
                    path: path.to_string_lossy().into_owned(),
                    size_bytes: meta.len(),
                });
            }
        }
    }
    let mut out = Vec::new();
    for dir in &m.iso_dirs {
        walk(dir, 0, &mut out);
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

// ---- helpers ------------------------------------------------------------------

pub(crate) fn check_name(name: &str, what: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && !name.starts_with(['.', '-']);
    if !ok {
        bail!(
            "{what} must be 1-64 characters of A-Z, a-z, 0-9, '.', '_', '-' and not start with '.' or '-'"
        );
    }
    Ok(())
}

/// Checks the name of a new VM: `check_name`, and not `tpl`, which `volnames` keeps for template volumes.
pub(crate) fn check_vm_name(name: &str, what: &str) -> Result<()> {
    check_name(name, what)?;
    if name == volnames::RESERVED_VM_NAME {
        bail!("{what} cannot be '{name}', which names the template volumes");
    }
    Ok(())
}

pub(crate) fn check_vcpus(m: &Manage, n: u32) -> Result<()> {
    if n == 0 || n > m.max_vcpus {
        bail!(
            "vcpus must be between 1 and {} (manage.max_vcpus)",
            m.max_vcpus
        );
    }
    Ok(())
}

pub(crate) fn check_memory(m: &Manage, mib: u64) -> Result<()> {
    if !(256..=m.max_memory_mib).contains(&mib) {
        bail!(
            "memory_mib must be between 256 and {} (manage.max_memory_mib)",
            m.max_memory_mib
        );
    }
    if let Some(cap) = m.max_total_memory_mib
        && mib > cap
    {
        bail!(
            "memory_mib must be at most {cap} (manage.max_total_memory_mib), or the VM could never start"
        );
    }
    Ok(())
}

/// Checks that the VMs this server created that are running, paused or suspended, with `dom` added, stay within
/// `manage.max_total_memory_mib`, under the management lock, which the caller keeps until libvirt has started the VM,
/// so two starts cannot both pass the check. A caller that holds the lock already passes its guard as `held`, and
/// gets `None` back: the lock is never taken twice. Without `held`, it takes the lock itself and returns the guard,
/// except that it takes none, and returns `None`, when no cap is set or `dom` is not a VM this server created.
///
/// `memory_mib` replaces `dom`'s own memory, for a revert, which restores the snapshot's.
pub fn start_guard(
    hv: &Hypervisor,
    dom: &Domain,
    memory_mib: Option<u64>,
    held: Option<&Held>,
) -> Result<Option<Held>> {
    let Some(cap) = hv.config().manage.max_total_memory_mib else {
        return Ok(None);
    };
    if !is_owned(dom) {
        return Ok(None);
    }
    let guard = guard_for(held, &HomeLock)?;
    let uuid = dom.get_uuid_string()?;
    let name = dom.get_name()?;
    let own = match memory_mib {
        Some(mib) => mib,
        None => dom.get_max_memory()?.div_ceil(1024),
    };
    let running = hv.with_conn(|conn| {
        // A VM that went away after the listing uses no memory any more; any other error refuses the start, so the
        // check never passes on a count it could not make.
        let gone = |e: &virt::error::Error| e.code() == ErrorNumber::NoDomain;
        let mut running = Vec::new();
        for d in conn.list_all_domains(sys::VIR_CONNECT_LIST_DOMAINS_ACTIVE)? {
            let facts = d
                .get_uuid_string()
                .and_then(|u| Ok((u, d.get_name()?, d.get_max_memory()?)));
            match facts {
                Ok((u, n, kib)) => {
                    if u != uuid && is_owned(&d) {
                        running.push((n, kib.div_ceil(1024)));
                    }
                }
                Err(e) if gone(&e) => {}
                Err(e) => bail!(
                    "cannot count the memory of running VMs for manage.max_total_memory_mib: {}",
                    e.message()
                ),
            }
        }
        Ok(running)
    })?;
    check_total_memory(cap, &name, own, &running)?;
    Ok(guard)
}

/// Refuses a start of `name`, using `own` MiB, that would bring the server's running VMs past `cap` MiB.
fn check_total_memory(cap: u64, name: &str, own: u64, running: &[(String, u64)]) -> Result<()> {
    let used: u64 = running.iter().map(|(_, mib)| mib).sum();
    if used + own > cap {
        let list = if running.is_empty() {
            "none".to_string()
        } else {
            running
                .iter()
                .map(|(n, mib)| format!("{n} {mib} MiB"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        bail!(
            "starting '{name}' ({own} MiB) would bring this server's running VMs to {used} + {own} MiB, over \
             manage.max_total_memory_mib = {cap}; stop one first (running: {list})"
        );
    }
    Ok(())
}

fn check_disk(m: &Manage, gib: u64) -> Result<()> {
    if gib == 0 || gib > m.max_disk_gib {
        bail!(
            "disk size must be between 1 and {} GiB (manage.max_disk_gib)",
            m.max_disk_gib
        );
    }
    Ok(())
}

/// A UEFI domain's Secure Boot mode, from its `secure-boot` and `enrolled-keys` firmware features or, when they are
/// absent, from its loader's `secure` attribute, which libvirt fills in when it picks the firmware and which the
/// explicit form (a VM that hibernates, or one from a captured template) always carries. Secure Boot without enrolled
/// keys is setup mode. `None` when nothing says, as for a loader named by path alone.
///
/// A secure loader alone cannot tell setup from on. The mode the owner element records (`recorded`) settles that;
/// without one, the variables template's file name does (`template_without_keys`), as for a VM made before the mode
/// was recorded. The record never overrides what the definition says about Secure Boot being off.
pub(crate) fn secure_boot_state(
    os: roxmltree::Node<'_, '_>,
    recorded: Option<SecureBoot>,
) -> Option<SecureBoot> {
    let feature = |name: &str| {
        child(os, "firmware").and_then(|f| {
            f.children()
                .find(|n| n.has_tag_name("feature") && n.attribute("name") == Some(name))
                .and_then(|n| n.attribute("enabled"))
        })
    };
    let loader = child(os, "loader").and_then(|l| l.attribute("secure"));
    match feature("secure-boot").or(loader)? {
        "yes" if feature("enrolled-keys") == Some("no") => Some(SecureBoot::Setup),
        "yes" if feature("secure-boot").is_none() => Some(match recorded {
            Some(mode @ (SecureBoot::Setup | SecureBoot::On)) => mode,
            Some(SecureBoot::Off) | None if template_without_keys(os) => SecureBoot::Setup,
            Some(SecureBoot::Off) | None => SecureBoot::On,
        }),
        "yes" => Some(SecureBoot::On),
        "no" => Some(SecureBoot::Off),
        _ => None,
    }
}

/// Whether a domain's variables template is one without enrolled keys. The explicit form has no `enrolled-keys`
/// feature, so the template says it: Debian names the keyed one `OVMF_VARS_4M.ms.fd` and Fedora
/// `OVMF_VARS.secboot.fd`, and the template of setup and off is the plain `OVMF_VARS*.fd`. A domain without a
/// template says nothing, so it reads as on.
fn template_without_keys(os: roxmltree::Node<'_, '_>) -> bool {
    child(os, "nvram")
        .and_then(|n| n.attribute("template"))
        .and_then(|t| t.rsplit('/').next())
        .is_some_and(|file| !file.contains(".ms.") && !file.contains(".secboot."))
}

/// Whether a domain's `<pm>` enables suspend to disk.
pub(crate) fn suspends_to_disk(root: roxmltree::Node<'_, '_>) -> bool {
    child(root, "pm")
        .and_then(|pm| child(pm, "suspend-to-disk"))
        .and_then(|n| n.attribute("enabled"))
        == Some("yes")
}

/// The `secure_boot` boolean and the `secure_boot_mode` word `describe_vm` reports. Setup mode reads as false in the
/// boolean, which says whether the VM's keys are enrolled. A BIOS VM has no Secure Boot; for a UEFI VM, `None` means
/// the XML does not say. `recorded` is the mode the owner element holds, which `secure_boot_state` uses.
fn secure_boot_fields(
    uefi: bool,
    os: Option<roxmltree::Node<'_, '_>>,
    recorded: Option<SecureBoot>,
) -> (Option<bool>, Option<&'static str>) {
    if !uefi {
        return (Some(false), Some(SecureBoot::Off.as_str()));
    }
    match os.and_then(|os| secure_boot_state(os, recorded)) {
        Some(mode) => (Some(mode == SecureBoot::On), Some(mode.as_str())),
        None => (None, None),
    }
}

/// The path of the pool file `name` beside the VM's disk volume at `disk_path`.
fn pool_file_path(disk_path: &str, name: String) -> String {
    match Path::new(disk_path).parent() {
        Some(dir) => dir.join(name).to_string_lossy().into_owned(),
        None => name,
    }
}

/// The path of a UEFI VM's own variables file: `<vm>.vars` beside the VM's disk volume in `disk_pool`.
fn vars_path(disk_path: &str, vm: &str) -> String {
    pool_file_path(disk_path, volnames::vars_name(vm))
}

/// The path of a VM's TPM state: `<vm>.tpm` beside the VM's disk volume in `disk_pool`. The server builds it, and no
/// tool parameter can change it.
fn tpm_path(disk_path: &str, vm: &str) -> String {
    pool_file_path(disk_path, volnames::tpm_name(vm))
}

/// What `delete` may do with a disk of a VM.
#[derive(Debug, PartialEq, Eq)]
enum DiskRef<'a> {
    /// A volume of the pool, named by its pool and volume.
    Volume(&'a str),
    /// A volume of another pool, which `delete` never names.
    OtherPool,
    /// A file or device path, which libvirt places in a pool or not.
    Path(&'a str),
    /// No source.
    Empty,
}

fn disk_ref<'a>(disk: &'a DiskInfo, pool_name: &str) -> DiskRef<'a> {
    match (&disk.pool, &disk.volume, &disk.file) {
        (Some(p), Some(v), _) if p == pool_name => DiskRef::Volume(v),
        (Some(_), Some(_), _) => DiskRef::OtherPool,
        (_, _, Some(f)) => DiskRef::Path(f),
        _ => DiskRef::Empty,
    }
}

/// The refusal for a create that finds `<vm>.vars` already in the pool.
fn leftover_vars_error(uri: &str, pool: &str, vm: &str) -> anyhow::Error {
    let vars = volnames::vars_name(vm);
    anyhow!(
        "volume '{vars}' already exists in the disk pool '{pool}', so a new VM '{vm}' would start from another VM's \
         firmware variables; nothing was created. Remove it with: virsh -c {uri} vol-delete --pool {pool} {vars}"
    )
}

/// The refusal for a create that finds `<vm>.tpm` already in the pool.
fn leftover_tpm_error(uri: &str, pool: &str, vm: &str) -> anyhow::Error {
    let tpm = volnames::tpm_name(vm);
    anyhow!(
        "volume '{tpm}' already exists in the disk pool '{pool}', so a new VM '{vm}' would start from another VM's \
         TPM state; nothing was created. Remove it with: virsh -c {uri} vol-delete --pool {pool} {tpm}"
    )
}

/// A pool's volume listing, apart so a test can stand in for the pool.
trait PoolListing {
    /// Rescans the pool, so the listing shows files libvirt made outside the server's own calls.
    ///
    /// # Errors
    ///
    /// Fails when the pool refuses the scan.
    fn refresh(&self) -> Result<()>;
    /// Whether the pool holds a volume named `name`.
    ///
    /// # Errors
    ///
    /// Fails when the lookup fails for any reason but the volume's absence.
    fn has_volume(&self, name: &str) -> Result<bool>;
    /// The name of every volume the pool holds, from its listing.
    ///
    /// # Errors
    ///
    /// Fails when the listing fails.
    fn volume_names(&self) -> Result<Vec<String>>;
}

/// A pool found on a connection the caller holds, listed and rescanned through the hypervisor, so that a rescan of a
/// pool that a template copy keeps busy fails at once and names that copy.
struct HvPool<'a> {
    hv: &'a Hypervisor,
    pool: &'a StoragePool,
}

impl PoolListing for HvPool<'_> {
    fn refresh(&self) -> Result<()> {
        let name = self.pool.get_name().unwrap_or_default();
        self.hv.refresh_pool(self.pool).map_err(|failed| {
            anyhow::Error::new(failed).context(format!("cannot refresh storage pool '{name}'"))
        })
    }

    fn has_volume(&self, name: &str) -> Result<bool> {
        volume_listed(
            name,
            StorageVol::lookup_by_name(self.pool, name)
                .map(drop)
                .map_err(|e| (e.code(), e.message().to_string())),
        )
    }

    fn volume_names(&self) -> Result<Vec<String>> {
        let volumes = self
            .pool
            .list_all_volumes(0)
            .map_err(|e| anyhow!("cannot list the volumes of the disk pool: {}", e.message()))?;
        Ok(volumes
            .iter()
            .filter_map(|vol| vol.get_name().ok())
            .collect())
    }
}

/// Reads the outcome of a volume lookup, given as libvirt's error number and message on failure: only libvirt's
/// no-such-volume error means the volume is absent, and any other failure leaves the question open.
fn volume_listed(
    name: &str,
    found: std::result::Result<(), (ErrorNumber, String)>,
) -> Result<bool> {
    match found {
        Ok(()) => Ok(true),
        Err((ErrorNumber::NoStorageVolume, _)) => Ok(false),
        Err((_, message)) => bail!("cannot look up volume '{name}': {message}"),
    }
}

/// Refuses a create while the pool lists `volume`, after a rescan whose failure fails the check: a listing that could
/// not be refreshed may be stale, and a stale listing without the leftover must not pass. libvirt reuses a state file
/// at a VM's first start, so a leftover of an earlier VM would give the new one its variables or TPM state. A pool
/// that a volume copy keeps busy is answered by `on_disk` instead, as in `listed_after_rescan`.
fn check_no_leftover(
    pool: &impl PoolListing,
    volume: &str,
    on_disk: impl FnOnce() -> Result<bool>,
    refusal: impl FnOnce() -> anyhow::Error,
) -> Result<()> {
    if listed_after_rescan(pool, volume, on_disk)? {
        return Err(refusal());
    }
    Ok(())
}

/// Whether the file `volume` lies directly in `pool`'s directory, which is what a rescan of the pool would list.
///
/// # Errors
///
/// Fails when the pool has no directory, or the file's state cannot be read for any reason but its absence.
fn file_in_pool(pool: &StoragePool, volume: &str) -> Result<bool> {
    let dir = pool_dir(pool)?.context("the disk pool has no directory to look in")?;
    file_exists(&dir.join(volume))
}

/// The refusal for a create that finds snapshot copies or journals of an earlier VM of the same name in the pool. A
/// copy would be written into the new VM by a revert to a snapshot of the same name, and a journal would refuse every
/// call that changes the new VM and, rolled back, write the old VM's state into it.
fn leftover_state_error(uri: &str, pool: &str, vm: &str, volumes: &[String]) -> anyhow::Error {
    let removals: Vec<String> = volumes
        .iter()
        .map(|volume| format!("virsh -c {uri} vol-delete --pool {pool} {volume}"))
        .collect();
    anyhow!(
        "the disk pool '{pool}' holds {} left by an earlier VM named '{vm}', so a new VM '{vm}' would meet another VM's \
         saved state; nothing was created. Remove {}: {}",
        volumes.join(", "),
        if volumes.len() == 1 { "it" } else { "them" },
        removals.join("; ")
    )
}

/// Refuses a create while the pool holds any snapshot copy or revert journal of a VM named `vm`, that is, any volume
/// that `volnames::copy_of` reads as one. The rescan comes first, and its failure fails the check, as in
/// `check_no_leftover`, except a busy pool: the cached listing holds what this server made. `refusal` builds the error
/// from the volumes found.
fn check_no_leftover_state(
    pool: &impl PoolListing,
    vm: &str,
    refusal: impl FnOnce(&[String]) -> anyhow::Error,
) -> Result<()> {
    // Copies and journals are made through libvirt calls of this server, so libvirt's cached listing holds them: a pool
    // that is busy with a template copy, whose rescan is refused at once, does not stop a create. Any other failure of
    // the rescan fails the check.
    if let Err(e) = pool.refresh() {
        if e.downcast_ref::<hypervisor::RefreshFailed>()
            .is_some_and(|failed| failed.busy)
        {
            tracing::warn!(
                "looking for saved state of '{vm}' in the cached listing of a busy pool: {e:#}"
            );
        } else {
            return Err(e);
        }
    }
    let mut found: Vec<String> = pool
        .volume_names()?
        .into_iter()
        .filter(|volume| volnames::copy_of(vm, volume).is_some())
        .collect();
    if found.is_empty() {
        return Ok(());
    }
    found.sort();
    Err(refusal(&found))
}

/// `check_no_leftover_state` for the pool of a create, with the refusal that names the volumes and how to remove them.
fn check_no_leftover_state_in(hv: &Hypervisor, pool: &StoragePool, vm: &str) -> Result<()> {
    check_no_leftover_state(&HvPool { hv, pool }, vm, |found| {
        let config = hv.config();
        leftover_state_error(&config.uri, &config.manage.disk_pool, vm, found)
    })
}

/// Refuses a UEFI create while `<vm>.vars` is in the pool, as `check_no_leftover` finds it.
fn check_no_leftover_vars(hv: &Hypervisor, pool: &StoragePool, vm: &str) -> Result<()> {
    let volume = volnames::vars_name(vm);
    check_no_leftover(
        &HvPool { hv, pool },
        &volume,
        || file_in_pool(pool, &volume),
        || {
            let config = hv.config();
            leftover_vars_error(&config.uri, &config.manage.disk_pool, vm)
        },
    )
}

/// Refuses a create with a TPM while `<vm>.tpm` is in the pool, as `check_no_leftover` finds it. The state would
/// otherwise be another VM's, with its keys.
fn check_no_leftover_tpm(hv: &Hypervisor, pool: &StoragePool, vm: &str) -> Result<()> {
    let volume = volnames::tpm_name(vm);
    check_no_leftover(
        &HvPool { hv, pool },
        &volume,
        || file_in_pool(pool, &volume),
        || {
            let config = hv.config();
            leftover_tpm_error(&config.uri, &config.manage.disk_pool, vm)
        },
    )
}

/// Whether the pool lists `volume` after a rescan. libvirt's cached listing does not show a file made outside its own
/// calls, such as the `<vm>.vars` a `virsh start` creates, so the lookup never runs before the rescan.
///
/// A pool that stays busy with a volume copy refuses the rescan, and a template copy takes minutes. Only then does
/// `on_disk` answer instead, by looking for the file itself, which is what the rescan would have listed. Without that,
/// a create that checks for a leftover state file or disk would be refused for the whole copy, and the first start of
/// a UEFI VM during a copy would record nothing, so that VM would never have a firmware record and could not be
/// captured.
///
/// # Errors
///
/// Fails when the rescan fails for any reason but a busy pool, when the lookup fails, or when `on_disk` does. A caller
/// then refuses the create, or records no firmware, because a listing it cannot trust may hide a file made earlier.
fn listed_after_rescan(
    pool: &impl PoolListing,
    volume: &str,
    on_disk: impl FnOnce() -> Result<bool>,
) -> Result<bool> {
    match pool.refresh() {
        Ok(()) => pool.has_volume(volume),
        Err(e)
            if e.downcast_ref::<hypervisor::RefreshFailed>()
                .is_some_and(|failed| failed.busy) =>
        {
            on_disk()
        }
        Err(e) => Err(e),
    }
}

/// Whether the file `path` exists, for a name directly in a pool's directory.
///
/// # Errors
///
/// Fails when the file's state cannot be read for any reason but its absence.
fn file_exists(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("looking for {}", path.display())),
    }
}

/// Rescans `disk_pool`, so that files libvirt made outside the server's own calls are listed, such as `<vm>.vars`,
/// which it creates at the VM's first start.
///
/// # Errors
///
/// Fails when `manage.disk_pool` is not set, or the pool is missing or refuses the scan.
pub fn refresh_pool(hv: &Hypervisor) -> Result<()> {
    let config = hv.config();
    let m = &config.manage;
    if m.disk_pool.is_empty() {
        bail!("manage.disk_pool is not set");
    }
    hv.refresh_disk_pool()
        .map_err(|failed| anyhow!("cannot refresh storage pool '{}': {failed}", m.disk_pool))
}

/// Before a start of `dom`, named `name`: whether it is the first start of a VM the server made and the management
/// tools may act on (`can_manage`), with a UEFI variables file in the pool, so that `record_firmware` should follow
/// it. The pool is rescanned first, because
/// libvirt's listing does not show a `<name>.vars` that another client's start made. A VM that cannot qualify costs
/// no rescan. A failure to read the VM or the pool counts as no: nothing is recorded on a listing that cannot be
/// trusted.
pub fn firmware_record_due(hv: &Hypervisor, dom: &Domain, name: &str) -> bool {
    let due = || -> Result<bool> {
        let Some(dir) = disk_pool_dir(hv) else {
            return Ok(false);
        };
        let may_manage = hv.can_manage(dom);
        let xml = inactive_xml(dom)?;
        let owner = owner_in_domain_xml(&xml)?;
        if !records_first_start(may_manage, owner.as_ref(), &xml, &dir, name, false) {
            return Ok(false);
        }
        let listed = hv.with_conn(|conn| {
            let pool = disk_pool(conn, &hv.config().manage)?;
            listed_after_rescan(
                &HvPool { hv, pool: &pool },
                &volnames::vars_name(name),
                || file_exists(&dir.join(volnames::vars_name(name))),
            )
        })?;
        Ok(records_first_start(
            may_manage,
            owner.as_ref(),
            &xml,
            &dir,
            name,
            listed,
        ))
    };
    due().unwrap_or_else(|e| {
        tracing::warn!("cannot tell whether the start of '{name}' is its first: {e:#}");
        false
    })
}

/// Whether a start is the first of a VM whose owner element should hold the firmware record afterwards: a VM that has
/// none yet (`firmware::should_record`), or a VM from a captured template, whose record from the create is checked
/// against the file libvirt resolves (`firmware::should_refresh`).
fn records_first_start(
    may_manage: bool,
    owner: Option<&Owner>,
    inactive_xml: &str,
    pool_dir: &Path,
    vm: &str,
    vars_listed_before: bool,
) -> bool {
    firmware::should_record(
        may_manage,
        owner,
        inactive_xml,
        pool_dir,
        vm,
        vars_listed_before,
    ) || firmware::should_refresh(
        may_manage,
        owner,
        inactive_xml,
        pool_dir,
        vm,
        vars_listed_before,
    )
}

/// After the first start of the VM with `uuid`, named `name`: records the firmware code file that libvirt resolved
/// and its SHA-256 in the VM's owner element, and for a VM from a captured template, whose record the create wrote,
/// replaces that record when the file or its hash differs. It takes the management lock, rescans the pool, reads the loader path
/// from the live definition, hashes the file, and redefines the VM from its inactive definition with the element
/// replaced. A redefinition of a running VM changes only its persistent definition, which is where a later capture reads
/// the record. Its checks run again under the lock: a concurrent delete, or a VM that no longer qualifies, records
/// nothing. The caller must not hold the lock.
///
/// # Errors
///
/// Fails when the lock is not free in time, the VM is gone or no longer qualifies, the loader or its file cannot be
/// read, or libvirt refuses the redefinition. The start has already succeeded, so the caller logs it.
pub fn record_firmware(hv: &Hypervisor, uuid: &str, name: &str) -> Result<()> {
    // The record rewrites the VM's owner element, so a VM under a live capture gets none.
    let changing = lock_for_change(hv, Target::Uuid(uuid), Checks::Mark)?;
    hv.with_conn(|conn| {
        let dom = &*changing.dom;
        if dom.get_name()? != name {
            bail!("VM '{name}' was renamed");
        }
        // No rescan is needed or wanted: the record rests on `firmware_record_due`'s decision from before the start, not
        // on the listing, and a rescan fails while a template copy keeps the pool busy, which would leave the VM
        // without a record for good. `disk_pool` tries one rescan and goes on without it.
        let pool = disk_pool(conn, &hv.config().manage)?;
        let dir = pool_dir(&pool)?.ok_or_else(|| anyhow!("the pool has no directory"))?;
        // The listing was checked before the start; here only the VM's own state is. It is read again after the
        // hash, because the hash takes time and another libvirt client, which takes no lock, may change the
        // persistent definition meanwhile; redefining a copy read earlier would undo its change.
        let qualifying_definition = || -> Result<String> {
            let inactive = definition_xml(dom)?;
            let owner = owner_in_domain_xml(&inactive)?;
            if !records_first_start(
                hv.can_manage(dom),
                owner.as_ref(),
                &inactive,
                &dir,
                name,
                false,
            ) {
                bail!("'{name}' no longer qualifies for a firmware record");
            }
            Ok(inactive)
        };
        qualifying_definition()?;
        let live = dom.get_xml_desc(0).map_err(|e| {
            anyhow!(
                "cannot read the live definition of '{name}': {}",
                e.message()
            )
        })?;
        let code = firmware::loader_path(&live)?;
        let sha256 = firmware::sha256_file(Path::new(&code))?;
        // A VM from a captured template has its record from the create; it is replaced only when the file libvirt
        // resolved now is not the one recorded then.
        let Some(xml) = firmware_record_update(&qualifying_definition()?, &code, &sha256)? else {
            return Ok(());
        };
        Domain::define_xml(conn, &xml)
            .map_err(|e| anyhow!("cannot redefine '{name}': {}", e.message()))?;
        Ok(())
    })
}

/// Whether a domain's `<os>` has a variables file that a reset can restore from its template: libvirt's firmware
/// autoselection, or an explicit flash loader with an `<nvram>`.
fn has_variables_file(os: roxmltree::Node<'_, '_>) -> bool {
    os.attribute("firmware") == Some("efi")
        || (child(os, "loader").and_then(|l| l.attribute("type")) == Some("pflash")
            && child(os, "nvram").is_some())
}

/// The libvirt start flags of a reset, for a VM with inactive definition `xml`.
fn reset_flags(xml: &str) -> Result<u32> {
    let doc = roxmltree::Document::parse(xml)?;
    let uefi = child(doc.root_element(), "os").is_some_and(has_variables_file);
    Ok(if uefi {
        sys::VIR_DOMAIN_START_RESET_NVRAM
    } else {
        0
    })
}

pub(crate) fn check_secure_boot(uefi: bool, secure_boot: SecureBoot) -> Result<()> {
    if !uefi && secure_boot != SecureBoot::On {
        bail!("secure_boot \"off\" and \"setup\" need firmware \"uefi\"");
    }
    Ok(())
}

fn check_network(conn: &Connect, m: &Manage, network: &str) -> Result<()> {
    if !m.networks.iter().any(|n| n == network) {
        bail!(
            "network '{network}' is not in manage.networks ({})",
            m.networks.join(", ")
        );
    }
    Network::lookup_by_name(conn, network)
        .map_err(|e| anyhow!("network '{network}': {}", e.message()))?;
    Ok(())
}

pub(crate) fn disk_pool(conn: &Connect, m: &Manage) -> Result<StoragePool> {
    if m.disk_pool.is_empty() {
        bail!("manage.disk_pool is not set");
    }
    let pool = StoragePool::lookup_by_name(conn, &m.disk_pool)
        .map_err(|e| anyhow!("storage pool '{}': {}", m.disk_pool, e.message()))?;
    if !pool.is_active()? {
        bail!("storage pool '{}' is not active", m.disk_pool);
    }
    let _ = pool.refresh(0);
    Ok(pool)
}

fn create_volume(pool: &StoragePool, name: &str, gib: u64) -> Result<StorageVol> {
    if StorageVol::lookup_by_name(pool, name).is_ok() {
        bail!("volume '{name}' already exists in the disk pool");
    }
    let xml = format!(
        "<volume><name>{}</name><capacity unit='GiB'>{gib}</capacity><allocation>0</allocation>\
         <target><format type='qcow2'/></target></volume>",
        esc(name)
    );
    StorageVol::create_xml(pool, &xml, 0)
        .map_err(|e| anyhow!("cannot create volume '{name}': {}", e.message()))
}

/// Creates a qcow2 overlay of `capacity` bytes whose backing file is the file at `backing`, which has `format`.
fn create_overlay(
    pool: &StoragePool,
    name: &str,
    capacity: u64,
    backing: &str,
    format: DiskFormat,
) -> Result<StorageVol> {
    if StorageVol::lookup_by_name(pool, name).is_ok() {
        bail!("volume '{name}' already exists in the disk pool");
    }
    StorageVol::create_xml(pool, &overlay_xml(name, capacity, backing, format), 0)
        .map_err(|e| anyhow!("cannot create volume '{name}': {}", e.message()))
}

fn overlay_xml(name: &str, capacity: u64, backing: &str, backing_format: DiskFormat) -> String {
    format!(
        "<volume><name>{}</name><capacity unit='bytes'>{capacity}</capacity><allocation>0</allocation>\
         <target><format type='qcow2'/></target>\
         <backingStore><path>{}</path><format type='{}'/></backingStore></volume>",
        esc(name),
        esc(backing),
        backing_format.as_str()
    )
}

/// Creates a raw volume holding exactly `data`, uploaded through a libvirt stream.
pub(crate) fn create_raw_volume(
    conn: &Connect,
    pool: &StoragePool,
    name: &str,
    data: &[u8],
) -> Result<StorageVol> {
    if StorageVol::lookup_by_name(pool, name).is_ok() {
        bail!("volume '{name}' already exists in the disk pool");
    }
    let xml = format!(
        "<volume><name>{}</name><capacity unit='bytes'>{}</capacity><allocation>0</allocation>\
         <target><format type='raw'/></target></volume>",
        esc(name),
        data.len()
    );
    let vol = StorageVol::create_xml(pool, &xml, 0)
        .map_err(|e| anyhow!("cannot create volume '{name}': {}", e.message()))?;
    if let Err(e) = upload(conn, &vol, data) {
        let _ = vol.delete(0);
        return Err(e.context(format!("cannot upload volume '{name}'")));
    }
    Ok(vol)
}

/// Writes `data` to the start of `vol`. Every error path aborts the stream: the `virt` crate's `Stream` panics on
/// drop when freeing an unfinished stream fails.
pub(crate) fn upload(conn: &Connect, vol: &StorageVol, data: &[u8]) -> Result<()> {
    // The exit waits for the stream to end, and never refuses it: a cancelled import writes and deletes records here.
    let _busy = crate::shutdown::process().hold("write to a volume");
    let stream = Stream::new(conn, 0).map_err(|e| anyhow!("{}", e.message()))?;
    if let Err(e) = vol.upload(&stream, 0, data.len() as u64, 0) {
        let _ = stream.abort();
        bail!("{}", e.message());
    }
    let mut sent = 0;
    while sent < data.len() {
        match stream.send(&data[sent..]) {
            Ok(0) => {
                let _ = stream.abort();
                bail!("the stream accepted no data");
            }
            Ok(n) => sent += n,
            Err(e) => {
                let _ = stream.abort();
                bail!("{}", e.message());
            }
        }
    }
    stream.finish().map_err(|e| anyhow!("{}", e.message()))
}

/// A new random UUID for a domain, chosen before the domain exists because its seed's instance ID contains it.
fn new_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// The pool volume backing `disk`, if it lives in the pool named `pool_name`.
fn pool_volume(
    conn: &Connect,
    pool: &StoragePool,
    pool_name: &str,
    disk: &DiskInfo,
) -> Option<StorageVol> {
    let path = match disk_ref(disk, pool_name) {
        DiskRef::Volume(v) => return StorageVol::lookup_by_name(pool, v).ok(),
        DiskRef::OtherPool | DiskRef::Empty => return None,
        DiskRef::Path(f) => f,
    };
    let vol = StorageVol::lookup_by_path(conn, path).ok()?;
    let owner = StoragePool::lookup_by_volume(&vol).ok()?.get_name().ok()?;
    (owner == pool_name).then_some(vol)
}

/// Device changes go to the persistent config, and to the live VM too if it is running.
fn live_and_config(dom: &Domain) -> Result<u32> {
    let mut flags = sys::VIR_DOMAIN_AFFECT_CONFIG;
    if dom.is_active()? {
        flags |= sys::VIR_DOMAIN_AFFECT_LIVE;
    }
    Ok(flags)
}

/// Suffix for hot-plug errors: the same change usually works on a shut-off VM.
fn running_hint(dom: &Domain) -> &'static str {
    if dom.is_active().unwrap_or(false) {
        " (the VM is running; shutting it down with stop_vm and retrying may work)"
    } else {
        ""
    }
}

pub(crate) fn inactive_xml(dom: &Domain) -> Result<String> {
    Ok(dom.get_xml_desc(sys::VIR_DOMAIN_XML_INACTIVE)?)
}

/// A domain's XML as libvirt gives it for a set of flags, so that a test can stand in for libvirt, which leaves a display
/// password out of the XML unless the flags ask for the security info.
trait XmlDesc {
    fn xml_desc(&self, flags: u32) -> Result<String>;
}

impl XmlDesc for Domain {
    fn xml_desc(&self, flags: u32) -> Result<String> {
        Ok(self.get_xml_desc(flags)?)
    }
}

/// The persistent definition of `dom`, read to be defined again after a change. Every `Domain::define_xml` call that
/// writes back a definition it read takes it from here, because `inactive_xml` omits `passwd` and `passwdValidTo` from
/// `<graphics>`, so a definition written back from it would lose a display password. The definition holds secrets, so
/// it serves the rewrite only, and no log line, error or reply carries any of it.
fn definition_xml(source: &impl XmlDesc) -> Result<String> {
    source.xml_desc(DEFINITION_XML_FLAGS)
}

/// The `<cpu>` element of a VM this server defines: the host's CPU, with every vCPU a core of one socket. Without a
/// topology QEMU presents one socket per vCPU, and Windows client editions use at most two sockets.
fn cpu_xml(vcpus: u32) -> String {
    format!("<cpu mode='host-passthrough'>{}</cpu>", topology_xml(vcpus))
}

fn topology_xml(vcpus: u32) -> String {
    format!("<topology sockets='1' cores='{vcpus}' threads='1'/>")
}

/// `xml` with `vcpus` as both the maximum and the current vCPU count, and its CPU topology, when it has one, made one
/// socket of `vcpus` cores. libvirt refuses a new maximum that its topology does not multiply out to, so a VM with a
/// topology changes its count through this rewrite. `None` when the definition has no `<cpu><topology>`.
fn with_vcpus(xml: &str, vcpus: u32) -> Result<Option<String>> {
    let doc = roxmltree::Document::parse(xml).context("reading the definition")?;
    let root = doc.root_element();
    let Some(topology) = child(root, "cpu").and_then(|cpu| child(cpu, "topology")) else {
        return Ok(None);
    };
    let vcpu = child(root, "vcpu").context("the definition has no <vcpu>")?;
    // The other attributes, such as placement, stay; `current` goes, so every vCPU is online.
    let attrs: String = vcpu
        .attributes()
        .filter(|a| a.name() != "current")
        .map(|a| format!(" {}='{}'", a.name(), esc(a.value())))
        .collect();
    let mut edits = [
        (vcpu.range(), format!("<vcpu{attrs}>{vcpus}</vcpu>")),
        (topology.range(), topology_xml(vcpus)),
    ];
    edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    let mut out = xml.to_owned();
    for (range, text) in edits {
        out.replace_range(range, &text);
    }
    Ok(Some(out))
}

fn child<'a, 'i>(node: roxmltree::Node<'a, 'i>, tag: &str) -> Option<roxmltree::Node<'a, 'i>> {
    node.children().find(|n| n.has_tag_name(tag))
}

/// Value of a top-level memory element (`memory`, `currentMemory`) in KiB.
pub(crate) fn kib_text(xml: &str, tag: &str) -> Option<u64> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let n = child(doc.root_element(), tag)?;
    let v: u64 = n.text()?.trim().parse().ok()?;
    let factor = match n.attribute("unit").unwrap_or("KiB") {
        "b" | "bytes" => return Some(v / 1024),
        "KiB" | "k" => 1,
        "MiB" | "M" => 1024,
        "GiB" | "G" => 1024 * 1024,
        _ => return None,
    };
    Some(v * factor)
}

pub(crate) struct DiskInfo {
    device: String,
    target: String,
    bus: String,
    file: Option<String>,
    pool: Option<String>,
    volume: Option<String>,
    /// Byte range of the `<disk>` element in the XML it was parsed from.
    range: std::ops::Range<usize>,
}

impl DiskInfo {
    fn source(&self) -> String {
        match (&self.file, &self.pool, &self.volume) {
            (Some(f), _, _) => f.clone(),
            (None, Some(p), Some(v)) => format!("{p}/{v}"),
            _ => "(empty)".into(),
        }
    }
}

pub(crate) fn parse_disks(xml: &str) -> Result<Vec<DiskInfo>> {
    let doc = roxmltree::Document::parse(xml)?;
    let Some(devices) = child(doc.root_element(), "devices") else {
        return Ok(Vec::new());
    };
    Ok(devices
        .children()
        .filter(|n| n.has_tag_name("disk"))
        .map(|d| {
            let source = child(d, "source");
            let src = |a: &str| source.and_then(|s| s.attribute(a)).map(str::to_string);
            let target = child(d, "target");
            DiskInfo {
                device: d.attribute("device").unwrap_or("disk").to_string(),
                target: target
                    .and_then(|t| t.attribute("dev"))
                    .unwrap_or_default()
                    .to_string(),
                bus: target
                    .and_then(|t| t.attribute("bus"))
                    .unwrap_or_default()
                    .to_string(),
                file: src("file").or_else(|| src("dev")),
                pool: src("pool"),
                volume: src("volume"),
                range: d.range(),
            }
        })
        .collect())
}

#[derive(Serialize)]
struct NicInfo {
    mac: String,
    #[serde(rename = "type")]
    kind: String,
    source: String,
    model: String,
    #[serde(skip)]
    range: std::ops::Range<usize>,
}

fn parse_nics(xml: &str) -> Result<Vec<NicInfo>> {
    let doc = roxmltree::Document::parse(xml)?;
    let Some(devices) = child(doc.root_element(), "devices") else {
        return Ok(Vec::new());
    };
    Ok(devices
        .children()
        .filter(|n| n.has_tag_name("interface"))
        .map(|i| {
            let attr = |tag: &str, a: &str| {
                child(i, tag)
                    .and_then(|n| n.attribute(a))
                    .unwrap_or_default()
                    .to_string()
            };
            let source = child(i, "source")
                .and_then(|s| {
                    s.attribute("network")
                        .or(s.attribute("bridge"))
                        .or(s.attribute("dev"))
                })
                .unwrap_or_default()
                .to_string();
            NicInfo {
                mac: attr("mac", "address"),
                kind: i.attribute("type").unwrap_or_default().to_string(),
                source,
                model: attr("model", "type"),
                range: i.range(),
            }
        })
        .collect())
}

/// Escapes text for use in XML content and single- or double-quoted attributes.
pub(crate) fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\'', "&apos;")
        .replace('"', "&quot;")
}

/// A disk of a new domain. Every disk refers to its file by path: a seed given as a pool-volume reference failed
/// to open on a later start (`docs/research/2026-11-10-fatfs-seed-boot.md`).
#[derive(Clone)]
enum Disk<'a> {
    /// A writable qcow2 disk on the virtio bus.
    Qcow2(&'a str),
    /// A read-only raw disk on the virtio bus, such as a NoCloud seed.
    ReadOnlyRaw(&'a str),
    /// A SATA CD-ROM, empty when `None`.
    Cdrom(Option<&'a Path>),
    /// A writable disk of a new VM in `format`, pinned in the XML, on `bus`: the system disk `create_vm` makes.
    System {
        path: &'a str,
        format: DiskFormat,
        bus: DiskBus,
    },
}

/// The bus a new VM's system disk sits on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum DiskBus {
    /// virtio-blk, the default.
    #[default]
    Virtio,
    /// A port of the SATA controller, which a Windows installer reads without a driver.
    Sata,
    /// A removable USB disk, as a flashed stick is.
    Usb,
}

impl DiskBus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Virtio => "virtio",
            Self::Sata => "sata",
            Self::Usb => "usb",
        }
    }
}

/// Where a new VM's system disk comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewDisk {
    /// A new empty qcow2 volume of this many GiB.
    Empty { gib: u64 },
    /// A copy of an image file from `host_share_dirs`.
    Image { path: String, forced_raw: bool },
}

/// Reads the parameters that choose the system disk: an empty disk needs `disk_gib`, an image comes with
/// `disk_image` and may carry `format`.
///
/// # Errors
///
/// Fails when both or neither of `disk_gib` and `disk_image` are given, and on `format` without `disk_image`.
pub fn disk_source(
    disk_gib: Option<u64>,
    disk_image: Option<String>,
    format: Option<ForcedFormat>,
) -> Result<NewDisk> {
    match (disk_gib, disk_image, format) {
        (Some(_), Some(_), _) => bail!(
            "disk_gib and disk_image exclude each other: the image sets the disk's size; to make the disk larger, \
             resize it in the guest or give a larger image"
        ),
        (None, None, _) => bail!(
            "give either disk_gib, for a new empty disk, or disk_image, for a disk made from an image"
        ),
        (Some(gib), None, None) => Ok(NewDisk::Empty { gib }),
        (Some(_), None, Some(_)) => {
            bail!("format applies to disk_image only, and no disk_image was given")
        }
        (None, Some(path), format) => Ok(NewDisk::Image {
            path,
            forced_raw: format == Some(ForcedFormat::Raw),
        }),
    }
}

/// The machine type of a VM that no captured template gives one.
const DEFAULT_MACHINE: &str = "q35";

/// Everything `domain_xml` puts into a new domain.
#[derive(Clone)]
struct DomainSpec<'a> {
    name: &'a str,
    /// The machine type: `q35`, or the versioned `pc-q35-…` a captured template records.
    machine: &'a str,
    windows: bool,
    vcpus: u32,
    memory_mib: u64,
    uefi: bool,
    /// The file that keeps the VM's TPM 2.0 state, which the server made in the pool. `None` has no TPM.
    tpm: Option<&'a str>,
    /// With `uefi`, the Secure Boot features the firmware is asked for.
    secure_boot: SecureBoot,
    /// Writes `<suspend-to-disk enabled='yes'/>`.
    hibernate: bool,
    /// The VM's graphics devices.
    display: DisplayKind,
    /// With `uefi`, the firmware pinned by path, which replaces `firmware='efi'` and the Secure Boot features.
    pinned: Option<&'a PinnedFirmware>,
    /// With `uefi` and autoselection, the path of the VM's own variables file in `disk_pool`, which libvirt creates
    /// at the first start. A pinned firmware carries its own.
    nvram: Option<&'a str>,
    /// The domain's `<on_crash>` action.
    on_crash: OnCrash,
    /// In order: the first writable disk boots first, the first CD-ROM second.
    disks: Vec<Disk<'a>>,
    network: Option<&'a str>,
    /// Kept by a reset; libvirt picks one when `None`.
    uuid: Option<&'a str>,
    /// MAC address of the network interface; libvirt picks one when `None`.
    mac: Option<&'a str>,
    owner: Owner,
}

fn disk_xml(disks: &[Disk<'_>]) -> Vec<String> {
    let (mut virtio, mut sata) = (b'a', b'a');
    let (mut disk_boot, mut cdrom_boot) = (false, false);
    disks
        .iter()
        .map(|d| match d {
            Disk::Qcow2(path) | Disk::ReadOnlyRaw(path) => {
                let dev = format!("vd{}", char::from(virtio));
                virtio += 1;
                let (driver, tail) = match d {
                    Disk::Qcow2(_) if !disk_boot => {
                        disk_boot = true;
                        ("type='qcow2' discard='unmap'", "<boot order='1'/>")
                    }
                    Disk::Qcow2(_) => ("type='qcow2' discard='unmap'", ""),
                    _ => ("type='raw'", "<readonly/>"),
                };
                format!(
                    "<disk type='file' device='disk'><driver name='qemu' {driver}/>\
                     <source file='{}'/><target dev='{dev}' bus='virtio'/>{tail}</disk>",
                    esc(path)
                )
            }
            Disk::System { path, format, bus } => {
                // The virtio disks have their own letters; SATA and USB disks take `sd` letters from the counter
                // the CD-ROM drives use.
                let dev = if *bus == DiskBus::Virtio {
                    virtio += 1;
                    format!("vd{}", char::from(virtio - 1))
                } else {
                    sata += 1;
                    format!("sd{}", char::from(sata - 1))
                };
                let removable = if *bus == DiskBus::Usb { " removable='on'" } else { "" };
                let boot = if disk_boot { "" } else { "<boot order='1'/>" };
                disk_boot = true;
                format!(
                    "<disk type='file' device='disk'><driver name='qemu' type='{}' discard='unmap'/>\
                     <source file='{}'/><target dev='{dev}' bus='{}'{removable}/>{boot}</disk>",
                    format.as_str(),
                    esc(path),
                    bus.as_str()
                )
            }
            Disk::Cdrom(iso) => {
                let dev = format!("sd{}", char::from(sata));
                sata += 1;
                let source = iso
                    .map(|p| format!("<source file='{}'/>", esc(&p.to_string_lossy())))
                    .unwrap_or_default();
                let boot = if cdrom_boot {
                    ""
                } else {
                    cdrom_boot = true;
                    "<boot order='2'/>"
                };
                format!(
                    "<disk type='file' device='cdrom'><driver name='qemu' type='raw'/>{source}\
                     <target dev='{dev}' bus='sata'/><readonly/>{boot}</disk>"
                )
            }
        })
        .collect()
}

/// Ports of q35's built-in SATA controller.
const SATA_PORTS: usize = 6;
/// Most `extra_isos` one `create_vm` takes.
const MAX_EXTRA_ISOS: usize = 4;

fn check_extra_isos(isos: &[String]) -> Result<()> {
    if isos.len() > MAX_EXTRA_ISOS {
        bail!(
            "extra_isos takes at most {MAX_EXTRA_ISOS} ISOs, and {} were given",
            isos.len()
        );
    }
    Ok(())
}

/// The disks of a new VM, in the order they are written: the system disk, the installer drive (empty without an
/// ISO), the driver ISO, then the extra ISOs. `disk_xml` gives the boot order to the first writable disk and the
/// first CD-ROM only.
fn create_disks<'a>(
    boot: Disk<'a>,
    iso: Option<&'a Path>,
    driver_iso: Option<&'a Path>,
    extra_isos: &'a [PathBuf],
) -> Vec<Disk<'a>> {
    let mut disks = vec![boot, Disk::Cdrom(iso)];
    disks.extend(driver_iso.map(|p| Disk::Cdrom(Some(p))));
    disks.extend(extra_isos.iter().map(|p| Disk::Cdrom(Some(p.as_path()))));
    disks
}

/// How many of `disks` sit on the SATA bus, and so use a port of q35's built-in controller.
fn sata_devices(disks: &[DiskInfo]) -> usize {
    disks.iter().filter(|d| d.bus == "sata").count()
}

/// Refuses a VM whose SATA devices (CD-ROMs and disks on bus `sata`) would pass the controller's ports.
fn check_sata_ports(name: &str, devices: usize) -> Result<()> {
    if devices > SATA_PORTS {
        bail!(
            "VM '{name}' would have {devices} SATA devices (CD-ROM drives and SATA disks), but q35's SATA controller \
             has {SATA_PORTS} ports"
        );
    }
    Ok(())
}

/// Refuses a `create_vm` whose SATA devices would pass the controller's ports: the installer drive, the driver ISO, the
/// extra ISOs and a system disk on the SATA bus.
fn check_create_sata(name: &str, bus: DiskBus, driver_iso: bool, extra_isos: usize) -> Result<()> {
    // The installer drive is always there, empty without an ISO.
    check_sata_ports(
        name,
        1 + usize::from(driver_iso) + extra_isos + usize::from(bus == DiskBus::Sata),
    )
}

/// The XML of the volume a `disk_image` is uploaded into: the probed format, exactly the image's virtual size, and no
/// allocation, so the sparse upload decides what the volume occupies.
fn image_volume_xml(name: &str, format: Format, capacity: u64) -> String {
    format!(
        "<volume><name>{}</name><capacity unit='bytes'>{capacity}</capacity><allocation>0</allocation>\
         <target><format type='{}'/></target></volume>",
        esc(name),
        format.as_str()
    )
}

/// The refusal for a create that finds the boot disk's volume `volume` in the pool already.
fn leftover_disk_error(uri: &str, pool: &str, vm: &str, volume: &str) -> anyhow::Error {
    anyhow!(
        "volume '{volume}' already exists in the disk pool '{pool}', and the new VM '{vm}' would claim its name for its \
         disk; nothing was created. A volume left by an earlier crash is neither reused nor deleted here: remove it \
         with: virsh -c {uri} vol-delete --pool {pool} {volume}"
    )
}

/// Opens the image `path` for a `create_vm` against every storage pool of the connection, whose targets
/// `Hypervisor::pool_targets` lists, and not only `disk_pool`: a file inside any pool directory is a volume.
fn open_checked(
    config: &crate::config::Config,
    pool_targets: &[(String, PathBuf)],
    path: &str,
    forced_raw: bool,
) -> Result<Source> {
    let dirs: Vec<PathBuf> = pool_targets.iter().map(|(_, dir)| dir.clone()).collect();
    image::open_source(config, &dirs, path, forced_raw)
}

/// The steps of a `create_vm` with a `disk_image`, apart so that a test can drive their order. The checks and the
/// upload run first, with no lock held; only the rechecks and the definition run under the manage lock.
trait ImageCreate {
    /// Checks what the create needs from the pool and the host before it makes anything, as `create_empty` does:
    /// leftover firmware variables and TPM state, the libvirt version and the swtpm user.
    fn preflight(&mut self) -> Result<()>;
    /// Makes the volume and uploads the image into it. A failure has deleted the volume, or says why it could not.
    fn upload(&mut self) -> Result<()>;
    /// Takes the manage lock.
    fn lock(&mut self) -> Result<()>;
    /// Under the lock, checks again that the name is free, that `max_vms` is not reached and that no leftover file
    /// has appeared.
    fn recheck(&mut self) -> Result<()>;
    /// Under the lock, defines the VM and returns the reply. A failure has deleted the volume, so the caller does
    /// not delete it again.
    fn define(&mut self) -> Result<String>;
    /// Deletes the uploaded volume by the handle `upload` got, once, and fails when it cannot, naming the volume.
    fn delete_volume(&mut self) -> Result<()>;
}

/// Runs the steps in order. A failure of `preflight` or `upload` leaves nothing to delete. A failure of the lock or
/// the recheck deletes the volume. A failure of `define` has already deleted it, and deleting it again could remove a
/// volume that a parallel call made under the same name since.
fn run_image_create(steps: &mut impl ImageCreate) -> Result<String> {
    steps.preflight()?;
    steps.upload()?;
    if let Err(e) = steps.lock().and_then(|()| steps.recheck()) {
        return Err(match steps.delete_volume() {
            Ok(()) => e,
            Err(orphan) => anyhow!("{e:#}; {orphan:#}"),
        });
    }
    steps.define()
}

/// What `set_cdrom` does with a drive.
#[derive(Debug, PartialEq, Eq)]
enum CdromPlan {
    /// Change the medium of the drive at this index of the parsed disks.
    Change(usize),
    /// Add a drive with this target to a shut-off VM.
    Add(String),
}

/// Whether `target` is `sd` and one lowercase letter.
fn is_sata_target(target: &str) -> bool {
    target
        .strip_prefix("sd")
        .is_some_and(|rest| rest.len() == 1 && rest.starts_with(|c: char| c.is_ascii_lowercase()))
}

/// Decides what `set_cdrom` does: change the medium of the named CD-ROM drive (the first one without a target), or
/// add a drive at a free `sd<letter>` target on a shut-off VM within the SATA ports.
fn plan_cdrom(
    name: &str,
    disks: &[DiskInfo],
    active: bool,
    target: Option<&str>,
) -> Result<CdromPlan> {
    if let Some(i) = disks
        .iter()
        .position(|d| d.device == "cdrom" && target.is_none_or(|t| d.target == t))
    {
        return Ok(CdromPlan::Change(i));
    }
    let target = match target {
        Some(t) if disks.iter().any(|d| d.target == t) => {
            bail!(
                "'{t}' of VM '{name}' is a disk, not a CD-ROM drive (disks are changed with attach_disk and detach_disk)"
            )
        }
        Some(t) if !is_sata_target(t) => {
            bail!(
                "VM '{name}' has no CD-ROM drive '{t}'; a new drive needs a free target of the form sd<letter>, such as sdc"
            )
        }
        Some(t) => t.to_string(),
        None if active => bail!("VM '{name}' has no CD-ROM drive; shut it down to add one"),
        None => ('a'..='z')
            .map(|c| format!("sd{c}"))
            .find(|t| !disks.iter().any(|d| &d.target == t))
            .context("no free SATA target left")?,
    };
    if active {
        bail!("VM '{name}' is running; shut it down to add a CD-ROM drive at {target}");
    }
    check_sata_ports(name, sata_devices(disks) + 1)?;
    Ok(CdromPlan::Add(target))
}

/// The UEFI firmware a VM that hibernates is pinned to: libvirt's autoselection refuses `<suspend-to-disk>`, so the
/// server reads what autoselection resolved and writes it back as an explicit loader and variables template.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PinnedFirmware {
    /// The code file.
    loader: String,
    /// The loader's `secure` attribute.
    secure: bool,
    /// The variables template.
    template: String,
    /// The VM's own variables file.
    vars: String,
}

/// What a VM's first, autoselected definition resolved, which the redefinition keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedDefinition {
    firmware: PinnedFirmware,
    uuid: String,
    /// `None` for a VM without a network interface.
    mac: Option<String>,
}

impl ResolvedDefinition {
    /// Reads the resolved firmware, the UUID and the MAC address from a VM's inactive definition. Refuses a
    /// definition that lacks the loader, the variables template or the variables file, because pinning a guess
    /// would define a VM that cannot start.
    fn from_inactive_xml(xml: &str) -> Result<Self> {
        let doc = roxmltree::Document::parse(xml).context("the definition is not XML")?;
        let root = doc.root_element();
        let text = |node: Option<roxmltree::Node<'_, '_>>| {
            node.and_then(|n| n.text())
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(String::from)
        };
        let uuid = text(child(root, "uuid")).context("the definition has no uuid")?;
        let os = child(root, "os").context("the definition has no <os>")?;
        let loader_node = child(os, "loader");
        let loader = text(loader_node).context("the definition has no <loader> path")?;
        let nvram = child(os, "nvram");
        let template = nvram
            .and_then(|n| n.attribute("template"))
            .filter(|t| !t.is_empty())
            .context("the <nvram> has no template")?;
        let vars = text(nvram).context("the definition has no <nvram> variables path")?;
        let mac = child(root, "devices")
            .and_then(|d| child(d, "interface"))
            .and_then(|i| child(i, "mac"))
            .and_then(|m| m.attribute("address"))
            .map(String::from);
        Ok(Self {
            firmware: PinnedFirmware {
                loader,
                secure: loader_node.and_then(|l| l.attribute("secure")) == Some("yes"),
                template: template.to_string(),
                vars,
            },
            uuid,
            mac,
        })
    }
}

impl PinnedFirmware {
    /// The explicit `<os>` element of machine type `machine`: no `firmware` attribute and no `<firmware>` features, a
    /// read-only flash loader and a variables file with its template, all in raw format. `secure` is always written,
    /// so that `secure_boot_state` can tell Secure Boot off from a loader that says nothing.
    fn os_xml(&self, machine: &str) -> String {
        format!(
            "<os><type arch='x86_64' machine='{}'>hvm</type>\
             <loader readonly='yes' secure='{}' type='pflash' format='raw'>{}</loader>\
             <nvram template='{}' templateFormat='raw' format='raw'>{}</nvram></os>",
            esc(machine),
            if self.secure { "yes" } else { "no" },
            esc(&self.loader),
            esc(&self.template),
            esc(&self.vars),
        )
    }
}

/// The libvirt calls that define a new VM, so a test can fail each of them.
trait VmDefiner {
    fn define(&mut self, xml: &str) -> Result<()>;
    fn inactive_xml(&mut self) -> Result<String>;
    /// Undefines the VM, which an earlier `define` made.
    fn undefine(&mut self);
    /// Deletes the volumes the VM was to use, and returns a note for each that could not be deleted, naming it and how
    /// to remove it.
    fn delete_disks(&mut self) -> Vec<String>;
}

/// Defines a new VM. A UEFI VM that hibernates is defined twice, because libvirt's firmware autoselection refuses
/// `<suspend-to-disk enabled='yes'/>` (`docs/research/2026-11-24-custom-templates-build-probes.md`, probes 3 and
/// 8): first by autoselection without `<pm>`, then, under the same name, UUID and MAC address, with the firmware
/// it resolved written out as an explicit loader and variables template, plus `<pm>`. A step that fails undefines
/// what was defined and deletes the disks, and the error names the step.
fn define_new_vm(spec: &DomainSpec<'_>, definer: &mut impl VmDefiner) -> Result<()> {
    let name = spec.name;
    if let Err(e) = definer.define(&domain_xml(spec)) {
        let notes = definer.delete_disks();
        return Err(with_orphans(
            anyhow!("cannot define VM '{name}': {e:#}"),
            notes,
        ));
    }
    // A VM from a captured template is defined in the explicit form at once, with `<pm>`, so it needs no second step.
    if spec.uefi
        && spec.hibernate
        && spec.pinned.is_none()
        && let Err(e) = pin_firmware(spec, definer)
    {
        definer.undefine();
        let notes = definer.delete_disks();
        return Err(with_orphans(e, notes));
    }
    Ok(())
}

/// The second step of `define_new_vm` for a UEFI VM that hibernates.
fn pin_firmware(spec: &DomainSpec<'_>, definer: &mut impl VmDefiner) -> Result<()> {
    let name = spec.name;
    let xml = definer.inactive_xml().map_err(|e| {
        anyhow!("cannot read VM '{name}' after defining it, to pin its firmware: {e:#}")
    })?;
    let resolved = ResolvedDefinition::from_inactive_xml(&xml)
        .map_err(|e| anyhow!("cannot pin the firmware of VM '{name}': {e:#}"))?;
    let pinned = DomainSpec {
        pinned: Some(&resolved.firmware),
        uuid: Some(&resolved.uuid),
        mac: resolved.mac.as_deref(),
        ..spec.clone()
    };
    definer.define(&domain_xml(&pinned)).map_err(|e| {
        anyhow!("cannot redefine VM '{name}' with its firmware pinned for hibernation: {e:#}")
    })
}

/// `cause`, followed by the notes of the volumes a cleanup could not delete.
fn with_orphans(cause: anyhow::Error, notes: Vec<String>) -> anyhow::Error {
    if notes.is_empty() {
        return cause;
    }
    anyhow!("{cause:#}; {}", notes.join("; "))
}

/// Deletes each of `vols` by its handle. A volume that stays is logged at `warn`, and a note for the error names it
/// and the command that removes it.
fn discard_volumes(config: &crate::config::Config, vols: &[&StorageVol]) -> Vec<String> {
    vols.iter()
        .filter_map(|vol| {
            let cause = delete_by_handle(vol).err()?;
            let name = vol
                .get_name()
                .unwrap_or_else(|_| "(a volume with no name)".to_string());
            tracing::warn!("cannot delete volume '{name}' after the failed create: {cause}");
            Some(orphan_note(config, &name, &cause))
        })
        .collect()
}

/// The libvirt calls of `define_new_vm`, on the volumes the new VM was to use.
struct LibvirtDefiner<'a> {
    config: &'a crate::config::Config,
    conn: &'a Connect,
    name: &'a str,
    volumes: Vec<&'a StorageVol>,
}

impl VmDefiner for LibvirtDefiner<'_> {
    fn define(&mut self, xml: &str) -> Result<()> {
        Domain::define_xml(self.conn, xml)
            .map(drop)
            .map_err(|e| anyhow!("{}", e.message()))
    }

    fn inactive_xml(&mut self) -> Result<String> {
        let dom =
            Domain::lookup_by_name(self.conn, self.name).map_err(|e| anyhow!("{}", e.message()))?;
        inactive_xml(&dom)
    }

    fn undefine(&mut self) {
        if let Ok(dom) = Domain::lookup_by_name(self.conn, self.name)
            && let Err(e) = dom.undefine_flags(UNDEFINE_FLAGS)
        {
            tracing::warn!(
                "cannot undefine '{}' after a failed create: {}",
                self.name,
                e.message()
            );
        }
    }

    fn delete_disks(&mut self) -> Vec<String> {
        discard_volumes(self.config, &self.volumes)
    }
}

/// The Secure Boot features and loader that ask libvirt's autoselection for a UEFI VM's firmware. Without features,
/// libvirt picks the host's preferred descriptor, which may not be the mode asked for. With them alone it may pick a
/// stateless ROM build such as OVMF.amdsev.fd, which keeps no boot entries, so the loader type asks for flash with
/// its own variables.
fn autoselection_features(spec: &DomainSpec<'_>) -> String {
    if !spec.uefi {
        return String::new();
    }
    let (secure, keys) = match spec.secure_boot {
        SecureBoot::Off => ("no", "no"),
        SecureBoot::On => ("yes", "yes"),
        SecureBoot::Setup => ("yes", "no"),
    };
    format!(
        "<firmware><feature enabled='{secure}' name='secure-boot'/>\
         <feature enabled='{keys}' name='enrolled-keys'/></firmware><loader type='pflash'/>"
    )
}

/// The `<nvram>` element that gives an autoselected UEFI VM its own variables file. libvirt keeps a path the
/// definition names, and at the first start creates the file from the chosen descriptor's variables template, so
/// code and variables come from one descriptor.
fn autoselection_nvram(spec: &DomainSpec<'_>) -> String {
    match spec.nvram.filter(|_| spec.uefi) {
        Some(path) => format!("<nvram format='raw'>{}</nvram>", esc(path)),
        None => String::new(),
    }
}

fn domain_xml(spec: &DomainSpec<'_>) -> String {
    // Root ports for every PCIe device plus spares, so disks and NICs can be hot-plugged.
    let mut devices = vec!["<controller type='pci' index='0' model='pcie-root'/>".to_string()];
    devices.extend(std::iter::repeat_n(
        "<controller type='pci' model='pcie-root-port'/>".to_string(),
        14,
    ));
    devices.extend(disk_xml(&spec.disks));
    if let Some(n) = spec.network {
        let mac = spec
            .mac
            .map(|m| format!("<mac address='{}'/>", esc(m)))
            .unwrap_or_default();
        devices.push(format!(
            "<interface type='network'>{mac}<source network='{}'/><model type='virtio'/></interface>",
            esc(n)
        ));
    }
    devices.extend(
        [
            "<controller type='usb' model='qemu-xhci'/>",
            "<input type='tablet' bus='usb'/>",
            "<channel type='unix'><target type='virtio' name='org.qemu.guest_agent.0'/></channel>",
            "<serial type='pty'><target type='isa-serial'/></serial>",
            "<console type='pty'><target type='serial'/></console>",
        ]
        .map(String::from),
    );
    // The virtio video device serves SPICE and VNC alike.
    devices.push(spec.display.graphics_xml());
    devices.extend(
        [
            "<video><model type='virtio'/></video>",
            // The stats period makes the balloon report the guest's own memory figures.
            "<memballoon model='virtio'><stats period='5'/></memballoon>",
            "<rng model='virtio'><backend model='random'>/dev/urandom</backend></rng>",
        ]
        .map(String::from),
    );
    if let Some(path) = spec.tpm {
        devices.push(tpm::device_xml(path));
    }
    // A panic device turns a guest crash into libvirt's crashed event: Debian loads the pvpanic driver for `isa`, and
    // Windows reports a stop error through the Hyper-V crash registers.
    devices.push(format!(
        "<panic model='{}'/>",
        if spec.windows { "hyperv" } else { "isa" }
    ));
    let features = if spec.windows {
        "<acpi/><apic/><hyperv mode='custom'><relaxed state='on'/><vapic state='on'/>\
         <spinlocks state='on' retries='8191'/><vpindex state='on'/><synic state='on'/>\
         <stimer state='on'/><frequencies state='on'/></hyperv>"
    } else {
        "<acpi/><apic/>"
    };
    let clock = if spec.windows {
        "<clock offset='localtime'><timer name='rtc' tickpolicy='catchup'/><timer name='pit' tickpolicy='delay'/>\
         <timer name='hpet' present='no'/><timer name='hypervclock' present='yes'/></clock>"
    } else {
        "<clock offset='utc'><timer name='rtc' tickpolicy='catchup'/><timer name='pit' tickpolicy='delay'/>\
         <timer name='hpet' present='no'/></clock>"
    };
    format!(
        "<domain type='kvm'>\
         <name>{name}</name>{uuid}\
         <metadata>{owner}</metadata>\
         <memory unit='MiB'>{mem}</memory><currentMemory unit='MiB'>{mem}</currentMemory>\
         <vcpu>{vcpus}</vcpu>\
         {os}\
         <features>{features}{smm}</features>\
         {cpu}\
         {clock}\
         <on_crash>{on_crash}</on_crash>\
         {pm}\
         <devices>{devices}</devices>\
         </domain>",
        name = esc(spec.name),
        uuid = spec
            .uuid
            .map(|u| format!("<uuid>{}</uuid>", esc(u)))
            .unwrap_or_default(),
        owner = spec.owner.element(),
        mem = spec.memory_mib,
        vcpus = spec.vcpus,
        cpu = cpu_xml(spec.vcpus),
        on_crash = spec.on_crash.as_xml(),
        os = match spec.pinned.filter(|_| spec.uefi) {
            Some(pinned) => pinned.os_xml(spec.machine),
            None => format!(
                "<os{}><type arch='x86_64' machine='{}'>hvm</type>{}{}</os>",
                if spec.uefi { " firmware='efi'" } else { "" },
                esc(spec.machine),
                autoselection_features(spec),
                autoselection_nvram(spec),
            ),
        },
        // libvirt refuses a secure loader without SMM, and fills SMM in itself only under autoselection.
        smm = if spec.pinned.is_some_and(|p| p.secure) && spec.uefi {
            "<smm state='on'/>"
        } else {
            ""
        },
        // Autoselection refuses suspend to disk, so a UEFI VM that hibernates gets `<pm>` with the pinned firmware.
        pm = if spec.uefi && spec.hibernate && spec.pinned.is_none() {
            String::new()
        } else {
            format!(
                "<pm><suspend-to-mem enabled='no'/><suspend-to-disk enabled='{}'/></pm>",
                if spec.hibernate { "yes" } else { "no" }
            )
        },
        devices = devices.concat(),
    )
}

/// The management lock on a temporary file, with the short wait tests give it, for the tests here and in `start`.
#[cfg(test)]
pub(crate) struct FileLock {
    path: PathBuf,
    wait: Duration,
}

#[cfg(test)]
impl FileLock {
    pub(crate) fn at(path: PathBuf) -> Self {
        Self {
            path,
            wait: Duration::from_millis(200),
        }
    }
}

#[cfg(test)]
impl Locker for FileLock {
    fn acquire(&self) -> Result<Held> {
        lock_file(&self.path, self.wait)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture;

    #[test]
    fn a_revert_to_a_paused_snapshot_activates_the_vm_and_restores_the_snapshot_s_memory() {
        let snap = |state: &str, memory: &str| {
            format!(
                "<domainsnapshot><state>{state}</state><domain>{memory}</domain></domainsnapshot>"
            )
        };
        for (state, running, active) in [
            ("running", true, true),
            ("paused", false, true),
            ("shutoff", false, false),
        ] {
            let xml = snap(state, "");
            let activates = snapshot_was_running(&xml).unwrap()
                || snapshot_state(&xml).unwrap().as_deref() == Some("paused");
            assert_eq!(snapshot_was_running(&xml).unwrap(), running, "{state}");
            assert_eq!(activates, active, "{state}");
        }
        let mib = |memory: &str| snapshot_memory_mib(&snap("running", memory)).unwrap();
        assert_eq!(mib("<memory unit='KiB'>12582912</memory>"), Some(12288));
        assert_eq!(mib("<memory>1048576</memory>"), Some(1024));
        assert_eq!(mib("<memory unit='GiB'>2</memory>"), Some(2048));
        assert_eq!(mib("<memory unit='b'>1</memory>"), Some(1));
        assert_eq!(mib(""), None);
        assert!(snapshot_memory_mib(&snap("running", "<memory unit='parsec'>1</memory>")).is_err());
    }

    #[test]
    fn the_total_memory_cap_refuses_a_start_that_would_pass_it_and_names_the_running_vms() {
        let running = vec![("t-a".to_string(), 4096), ("t-b".to_string(), 2048)];
        assert!(check_total_memory(16384, "w", 10240, &running).is_ok());
        let err = check_total_memory(16384, "w", 12288, &running)
            .unwrap_err()
            .to_string();
        assert!(err.contains("starting 'w' (12288 MiB)"), "{err}");
        assert!(err.contains("6144 + 12288 MiB"), "{err}");
        assert!(err.contains("max_total_memory_mib = 16384"), "{err}");
        assert!(err.contains("t-a 4096 MiB, t-b 2048 MiB"), "{err}");
        let alone = check_total_memory(1024, "w", 2048, &[])
            .unwrap_err()
            .to_string();
        assert!(alone.contains("running: none"), "{alone}");
    }

    #[test]
    fn a_vm_larger_than_the_total_memory_cap_is_refused_at_create_and_configure() {
        let mut m = Manage {
            max_memory_mib: 12288,
            ..Manage::default()
        };
        assert!(check_memory(&m, 12288).is_ok());
        m.max_total_memory_mib = Some(8192);
        assert!(check_memory(&m, 8192).is_ok());
        let err = check_memory(&m, 8193).unwrap_err().to_string();
        assert!(err.contains("manage.max_total_memory_mib"), "{err}");
    }

    #[test]
    fn a_revert_runs_only_a_snapshot_of_a_running_vm() {
        let snap = |state: &str| {
            format!(
                "<domainsnapshot><name>s</name><state>{state}</state><domain/></domainsnapshot>"
            )
        };
        assert!(snapshot_was_running(&snap("running")).unwrap());
        for state in ["shutoff", "paused", "disk-snapshot"] {
            assert!(!snapshot_was_running(&snap(state)).unwrap(), "{state}");
        }
        assert!(!snapshot_was_running("<domainsnapshot><name>s</name></domainsnapshot>").unwrap());
    }

    /// A fresh directory for one lock test, removed by the test.
    fn lock_test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "virtmanager-mcp-lock-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_held_lock_file_makes_another_holder_wait_and_then_fail() {
        let dir = lock_test_dir("held");
        let path = dir.join("virtmanager-mcp").join("manage.lock");
        // Each open file has its own lock, as in another process, so a second open conflicts with the first.
        let first = lock_file(&path, Duration::ZERO).unwrap();

        let started = Instant::now();
        let err = lock_file(&path, Duration::from_millis(300))
            .unwrap_err()
            .to_string();
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert!(
            err.contains("another virtmanager-mcp operation has held the management lock"),
            "{err}"
        );

        drop(first);
        let second = lock_file(&path, Duration::ZERO);
        assert!(second.is_ok(), "{second:?}");
        drop(second);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_waiting_holder_gets_the_lock_file_once_it_is_released() {
        let dir = lock_test_dir("released");
        let path = dir.join("manage.lock");
        let first = lock_file(&path, Duration::ZERO).unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(first);
        });
        assert!(lock_file(&path, Duration::from_secs(10)).is_ok());
        releaser.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_lock_file_and_its_directory_belong_to_this_account_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = lock_test_dir("modes");
        let path = dir.join("virtmanager-mcp").join("manage.lock");
        drop(lock_file(&path, Duration::ZERO).unwrap());
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_lock_file_sits_in_the_home_directory_cache() {
        assert_eq!(
            lock_path(Some("/home/me".into())).unwrap(),
            Path::new("/home/me/.cache/virtmanager-mcp/manage.lock")
        );
        for home in [None, Some(OsString::new()), Some("home/me".into())] {
            let err = lock_path(home).unwrap_err().to_string();
            assert!(err.contains("HOME is not an absolute path"), "{err}");
        }
    }

    #[test]
    fn two_threads_of_one_process_exclude_each_other() {
        let dir = lock_test_dir("threads");
        let path = dir.join("manage.lock");
        let first = lock_file(&path, Duration::ZERO).unwrap();
        let other = path.clone();
        let err = std::thread::spawn(move || lock_file(&other, Duration::ZERO).map(drop))
            .join()
            .unwrap()
            .unwrap_err()
            .to_string();
        assert!(err.contains("has held the management lock"), "{err}");
        drop(first);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn names() {
        assert!(check_name("test-vm_1.2", "n").is_ok());
        for bad in ["", "-x", ".x", "a b", "a/b", "a'b", &"x".repeat(65)] {
            assert!(check_name(bad, "n").is_err(), "{bad}");
        }
    }

    #[test]
    fn snapshot_and_vm_names_cannot_hold_the_volume_separator() {
        for bad in ["a@b", "@", "@@revert@s", "tpl@s1"] {
            assert!(check_name(bad, "n").is_err(), "{bad}");
            assert!(check_vm_name(bad, "n").is_err(), "{bad}");
        }
    }

    #[test]
    fn check_vm_name_refuses_tpl_only() {
        let err = check_vm_name("tpl", "VM name").unwrap_err().to_string();
        assert!(err.contains("tpl"), "{err}");
        for ok in ["tpl2", "my-tpl", "Tpl", "tpl.1", "tpl_", "t", "test-vm_1.2"] {
            assert!(check_vm_name(ok, "n").is_ok(), "{ok}");
        }
        for bad in ["", "-x", ".x", "a b", &"x".repeat(65)] {
            assert!(check_vm_name(bad, "n").is_err(), "{bad}");
        }
    }

    fn spec<'a>(disks: Vec<Disk<'a>>) -> DomainSpec<'a> {
        DomainSpec {
            name: "t",
            machine: DEFAULT_MACHINE,
            windows: false,
            vcpus: 2,
            memory_mib: 2048,
            uefi: false,
            tpm: None,
            secure_boot: SecureBoot::On,
            hibernate: false,
            display: DisplayKind::Spice,
            pinned: None,
            nvram: None,
            on_crash: OnCrash::Preserve,
            disks,
            network: Some("net"),
            uuid: None,
            mac: None,
            owner: Owner::default(),
        }
    }

    /// The `enabled` value of each firmware feature in a domain's `<os>`, by name.
    fn firmware_features(xml: &str) -> Vec<(String, String)> {
        let doc = roxmltree::Document::parse(xml).unwrap();
        doc.descendants()
            .filter(|n| {
                n.has_tag_name("feature") && n.parent().is_some_and(|p| p.has_tag_name("firmware"))
            })
            .map(|n| {
                (
                    n.attribute("name").unwrap().into(),
                    n.attribute("enabled").unwrap().into(),
                )
            })
            .collect()
    }

    fn features(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, enabled)| ((*name).into(), (*enabled).into()))
            .collect()
    }

    #[test]
    fn set_display_refuses_a_vm_with_saved_state_and_names_the_way_out() {
        assert!(refuse_saved_state("t-a", false).is_ok());
        let err = refuse_saved_state("t-a", true).unwrap_err().to_string();
        assert!(
            err.contains("'t-a'") && err.contains("virsh managedsave-remove"),
            "{err}"
        );
    }

    #[test]
    fn a_definition_is_read_with_the_security_info_that_carries_passwords() {
        // libvirt leaves passwd and passwdValidTo out of <graphics> unless VIR_DOMAIN_XML_SECURE is set.
        assert_eq!(
            DEFINITION_XML_FLAGS,
            sys::VIR_DOMAIN_XML_INACTIVE | sys::VIR_DOMAIN_XML_SECURE
        );
    }

    #[test]
    fn domain_xml_writes_the_graphics_of_each_display_beside_one_virtio_video_device() {
        for (display, expected) in [
            (DisplayKind::Spice, vec!["spice"]),
            (DisplayKind::Vnc, vec!["vnc"]),
            (DisplayKind::Both, vec!["spice", "vnc"]),
        ] {
            let xml = domain_xml(&DomainSpec {
                display,
                ..spec(vec![Disk::Qcow2("/pool/t.qcow2")])
            });
            assert_eq!(graphics::displays(&xml).unwrap(), expected);
            assert_eq!(
                xml.matches("<video><model type='virtio'/></video>").count(),
                1
            );
            assert!(!xml.contains("passwd"));
            if display != DisplayKind::Spice {
                assert!(xml.contains("<listen type='address' address='127.0.0.1'/>"));
            }
        }
        // The default is what a VM got before the display existed.
        assert!(domain_xml(&spec(vec![])).contains(
            "<graphics type='spice' autoport='yes'><listen type='address'/><image compression='off'/></graphics>"
        ));
    }

    #[test]
    fn domain_xml_writes_the_firmware_features_of_each_secure_boot_mode() {
        let uefi = |secure_boot| {
            domain_xml(&DomainSpec {
                uefi: true,
                secure_boot,
                ..spec(vec![Disk::Qcow2("/pool/t.qcow2")])
            })
        };
        for (mode, expected) in [
            (
                SecureBoot::Off,
                features(&[("secure-boot", "no"), ("enrolled-keys", "no")]),
            ),
            (
                SecureBoot::On,
                features(&[("secure-boot", "yes"), ("enrolled-keys", "yes")]),
            ),
            (
                SecureBoot::Setup,
                features(&[("secure-boot", "yes"), ("enrolled-keys", "no")]),
            ),
        ] {
            let xml = uefi(mode);
            assert_eq!(firmware_features(&xml), expected, "{mode:?}");
            let doc = roxmltree::Document::parse(&xml).unwrap();
            let os = child(doc.root_element(), "os").unwrap();
            assert_eq!(os.attribute("firmware"), Some("efi"), "{mode:?}");
            assert_eq!(
                child(os, "loader").and_then(|l| l.attribute("type")),
                Some("pflash"),
                "{mode:?}"
            );
            // What the reader says about the definition the server wrote.
            assert_eq!(secure_boot_state(os, None), Some(mode), "{mode:?}");
        }
        // BIOS has no firmware element, whatever the mode says.
        assert!(firmware_features(&domain_xml(&spec(vec![Disk::Qcow2("/p/t.qcow2")]))).is_empty());
    }

    #[test]
    fn secure_boot_is_read_only_from_what_the_xml_says() {
        let state = |os_inner: &str| {
            let xml = format!("<domain><os firmware='efi'>{os_inner}</os></domain>");
            let doc = roxmltree::Document::parse(&xml).unwrap();
            secure_boot_state(child(doc.root_element(), "os").unwrap(), None)
        };
        // What libvirt fills in after picking the secure-enrolled firmware.
        assert_eq!(
            state(
                "<firmware><feature enabled='yes' name='secure-boot'/></firmware>\
                 <loader secure='yes' type='pflash'>/usr/share/OVMF/OVMF_CODE_4M.ms.fd</loader>"
            ),
            Some(SecureBoot::On)
        );
        assert_eq!(
            state("<loader secure='no' type='pflash'>/x.fd</loader>"),
            Some(SecureBoot::Off)
        );
        // Secure Boot firmware without enrolled keys is setup mode, even when libvirt added the loader's own flag.
        assert_eq!(
            state(
                "<firmware><feature enabled='yes' name='secure-boot'/>\
                 <feature enabled='no' name='enrolled-keys'/></firmware>\
                 <loader secure='yes' type='pflash'>/usr/share/OVMF/OVMF_CODE_4M.secboot.fd</loader>"
            ),
            Some(SecureBoot::Setup)
        );
        // Without Secure Boot, the keys do not matter.
        assert_eq!(
            state(
                "<firmware><feature enabled='no' name='secure-boot'/>\
                 <feature enabled='yes' name='enrolled-keys'/></firmware>"
            ),
            Some(SecureBoot::Off)
        );
        // A loader named by path alone, as virt-manager writes, says nothing.
        assert_eq!(
            state("<loader readonly='yes' type='pflash'>/usr/share/OVMF/OVMF_CODE_4M.fd</loader>"),
            None
        );
        assert_eq!(state(""), None);
    }

    #[test]
    fn describe_keeps_the_boolean_and_adds_the_mode() {
        let fields = |uefi, os_inner: &str| {
            let xml = format!("<domain><os firmware='efi'>{os_inner}</os></domain>");
            let doc = roxmltree::Document::parse(&xml).unwrap();
            secure_boot_fields(uefi, child(doc.root_element(), "os"), None)
        };
        let feature = |secure: &str, keys: &str| {
            format!(
                "<firmware><feature enabled='{secure}' name='secure-boot'/>\
                 <feature enabled='{keys}' name='enrolled-keys'/></firmware>"
            )
        };
        assert_eq!(
            fields(true, &feature("yes", "yes")),
            (Some(true), Some("on"))
        );
        assert_eq!(
            fields(true, &feature("no", "no")),
            (Some(false), Some("off"))
        );
        // Setup mode has Secure Boot firmware, but no keys, so the boolean reads false.
        assert_eq!(
            fields(true, &feature("yes", "no")),
            (Some(false), Some("setup"))
        );
        // The XML does not say: both fields are unknown.
        assert_eq!(fields(true, ""), (None, None));
        // A BIOS VM has no Secure Boot.
        assert_eq!(fields(false, ""), (Some(false), Some("off")));
    }

    #[test]
    fn secure_boot_off_and_setup_need_uefi() {
        for mode in [SecureBoot::On, SecureBoot::Off, SecureBoot::Setup] {
            assert!(check_secure_boot(true, mode).is_ok(), "{mode:?}");
        }
        assert!(check_secure_boot(false, SecureBoot::On).is_ok());
        for mode in [SecureBoot::Off, SecureBoot::Setup] {
            let err = check_secure_boot(false, mode).unwrap_err().to_string();
            assert_eq!(
                err, "secure_boot \"off\" and \"setup\" need firmware \"uefi\"",
                "{mode:?}"
            );
        }
    }

    /// The crash action, the panic models and the balloon's stats period in a domain's XML.
    fn crash_devices(xml: &str) -> (Option<String>, Vec<String>, Option<String>) {
        let doc = roxmltree::Document::parse(xml).unwrap();
        let root = doc.root_element();
        let on_crash = child(root, "on_crash")
            .and_then(|n| n.text())
            .map(String::from);
        let panics = doc
            .descendants()
            .filter(|n| n.has_tag_name("panic"))
            .filter_map(|n| n.attribute("model").map(String::from))
            .collect();
        let period = doc
            .descendants()
            .find(|n| {
                n.has_tag_name("stats") && n.parent().is_some_and(|p| p.has_tag_name("memballoon"))
            })
            .and_then(|n| n.attribute("period").map(String::from));
        (on_crash, panics, period)
    }

    #[test]
    fn created_vms_get_a_panic_device_stats_and_the_crash_action() {
        for (windows, model) in [(false, "isa"), (true, "hyperv")] {
            for secure_boot in [SecureBoot::On, SecureBoot::Off, SecureBoot::Setup] {
                for on_crash in [OnCrash::Preserve, OnCrash::Destroy] {
                    let xml = domain_xml(&DomainSpec {
                        windows,
                        uefi: true,
                        secure_boot,
                        on_crash,
                        ..spec(vec![Disk::Qcow2("/pool/t.qcow2")])
                    });
                    assert_eq!(
                        crash_devices(&xml),
                        (
                            Some(on_crash.as_xml().into()),
                            vec![model.into()],
                            Some("5".into())
                        ),
                        "windows {windows}, secure_boot {secure_boot:?}"
                    );
                    let doc = roxmltree::Document::parse(&xml).unwrap();
                    let os = child(doc.root_element(), "os").unwrap();
                    assert_eq!(secure_boot_state(os, None), Some(secure_boot));
                }
            }
        }
    }

    #[test]
    fn a_reset_keeps_what_the_vm_has() {
        // A VM made before this server wrote crash devices: no panic device, no stats period, libvirt's own action.
        let old = format!(
            "<domain type='kvm'><name>t</name><metadata>{}</metadata><on_crash>destroy</on_crash>\
             <devices><disk type='file' device='disk'><driver name='qemu' type='qcow2'/>\
             <source file='/pool/t-g1.qcow2'/><target dev='vda' bus='virtio'/></disk>\
             <memballoon model='virtio'/></devices></domain>",
            Owner::default().element()
        );
        let (xml, _) = replace_disks(&old, &[Disk::Qcow2("/pool/t-g2.qcow2")]).unwrap();
        let xml = replace_owner(&xml, &Owner::default()).unwrap();
        assert_eq!(crash_devices(&xml), (Some("destroy".into()), vec![], None));
    }

    const POOL: &str = "/var/lib/libvirt/images/agent-vms";
    const UUID: &str = "c29b872d-e13c-4c6a-8477-154fd6b9940e";
    const MAC: &str = "52:54:00:fb:99:ec";

    /// A VM's inactive definition right after its first define by autoselection, with the `<os>` element of each
    /// Secure Boot mode as probe 8 recorded it (`docs/research/2026-11-24-custom-templates-build-probes.md`).
    fn autoselected(mode: SecureBoot) -> String {
        let (secure, keys, loader, template, smm) = match mode {
            SecureBoot::Off => (
                "no",
                "no",
                "<loader readonly='yes' type='pflash' format='raw'>/usr/share/OVMF/OVMF_CODE_4M.fd</loader>",
                "/usr/share/OVMF/OVMF_VARS_4M.fd",
                "",
            ),
            SecureBoot::Setup => (
                "yes",
                "no",
                "<loader readonly='yes' secure='yes' type='pflash' format='raw'>\
                 /usr/share/OVMF/OVMF_CODE_4M.secboot.fd</loader>",
                "/usr/share/OVMF/OVMF_VARS_4M.fd",
                "<smm state='on'/>",
            ),
            SecureBoot::On => (
                "yes",
                "yes",
                "<loader readonly='yes' secure='yes' type='pflash' format='raw'>\
                 /usr/share/OVMF/OVMF_CODE_4M.ms.fd</loader>",
                "/usr/share/OVMF/OVMF_VARS_4M.ms.fd",
                "<smm state='on'/>",
            ),
        };
        format!(
            "<domain type='kvm'><name>t-ph</name><uuid>{UUID}</uuid>\
             <os firmware='efi'><type arch='x86_64' machine='pc-q35-10.2'>hvm</type>\
             <firmware><feature enabled='{keys}' name='enrolled-keys'/>\
             <feature enabled='{secure}' name='secure-boot'/></firmware>{loader}\
             <nvram template='{template}' templateFormat='raw' format='raw'>{POOL}/t-ph.vars</nvram>\
             <boot dev='hd'/></os><features><acpi/><apic/>{smm}</features>\
             <pm><suspend-to-mem enabled='no'/><suspend-to-disk enabled='no'/></pm>\
             <devices><interface type='network'><mac address='{MAC}'/><source network='default'/>\
             <model type='virtio'/></interface></devices></domain>"
        )
    }

    fn pinned(mode: SecureBoot) -> PinnedFirmware {
        ResolvedDefinition::from_inactive_xml(&autoselected(mode))
            .unwrap()
            .firmware
    }

    /// The `<suspend-to-mem>` and `<suspend-to-disk>` values of a domain's `<pm>`, or `None` without `<pm>`.
    fn pm(xml: &str) -> Option<(String, String)> {
        let doc = roxmltree::Document::parse(xml).unwrap();
        let pm = child(doc.root_element(), "pm")?;
        let enabled = |tag: &str| {
            child(pm, tag)
                .and_then(|n| n.attribute("enabled"))
                .unwrap_or("absent")
                .to_string()
        };
        Some((enabled("suspend-to-mem"), enabled("suspend-to-disk")))
    }

    fn pm_is(mem: &str, disk: &str) -> Option<(String, String)> {
        Some((mem.into(), disk.into()))
    }

    #[test]
    fn hibernate_sets_suspend_to_disk_and_leaves_suspend_to_memory_off() {
        let xml = |uefi, hibernate| {
            domain_xml(&DomainSpec {
                uefi,
                hibernate,
                ..spec(vec![Disk::Qcow2("/p/t.qcow2")])
            })
        };
        assert_eq!(pm(&xml(false, true)), pm_is("no", "yes"));
        assert_eq!(pm(&xml(false, false)), pm_is("no", "no"));
        assert_eq!(pm(&xml(true, false)), pm_is("no", "no"));
    }

    #[test]
    fn a_uefi_vm_that_hibernates_is_first_defined_without_pm() {
        // Autoselection refuses `<suspend-to-disk enabled='yes'/>`, so the first definition leaves `<pm>` out.
        let xml = domain_xml(&DomainSpec {
            uefi: true,
            hibernate: true,
            ..spec(vec![Disk::Qcow2("/p/t.qcow2")])
        });
        assert_eq!(pm(&xml), None);
        assert!(xml.contains("<os firmware='efi'>"), "{xml}");
    }

    #[test]
    fn the_explicit_os_names_the_resolved_files_of_each_mode() {
        // Probe 8: libvirt resolved these files, and accepted the explicit form with `<pm>` for each mode.
        let want = [
            (SecureBoot::Off, "OVMF_CODE_4M.fd", "OVMF_VARS_4M.fd", None),
            (
                SecureBoot::Setup,
                "OVMF_CODE_4M.secboot.fd",
                "OVMF_VARS_4M.fd",
                Some("yes"),
            ),
            (
                SecureBoot::On,
                "OVMF_CODE_4M.ms.fd",
                "OVMF_VARS_4M.ms.fd",
                Some("yes"),
            ),
        ];
        for (mode, code, vars, secure) in want {
            let os = pinned(mode).os_xml(DEFAULT_MACHINE);
            let doc = roxmltree::Document::parse(&os).unwrap();
            let os = doc.root_element();
            assert_eq!(os.tag_name().name(), "os", "{mode:?}");
            assert_eq!(os.attribute("firmware"), None, "{mode:?}");
            assert!(child(os, "firmware").is_none(), "{mode:?}");
            let loader = child(os, "loader").unwrap();
            assert_eq!(
                loader.text(),
                Some(format!("/usr/share/OVMF/{code}").as_str()),
                "{mode:?}"
            );
            assert_eq!(loader.attribute("type"), Some("pflash"));
            assert_eq!(loader.attribute("readonly"), Some("yes"));
            assert_eq!(loader.attribute("format"), Some("raw"));
            // Secure Boot off is written as `secure='no'`, so that the reader still sees a mode.
            assert_eq!(loader.attribute("secure"), Some(secure.unwrap_or("no")));
            let nvram = child(os, "nvram").unwrap();
            assert_eq!(
                nvram.attribute("template"),
                Some(format!("/usr/share/OVMF/{vars}").as_str())
            );
            assert_eq!(nvram.attribute("templateFormat"), Some("raw"));
            assert_eq!(nvram.attribute("format"), Some("raw"));
            assert_eq!(nvram.text(), Some(format!("{POOL}/t-ph.vars").as_str()));
        }
    }

    #[test]
    fn the_resolved_definition_keeps_the_uuid_and_the_mac_address() {
        let resolved =
            ResolvedDefinition::from_inactive_xml(&autoselected(SecureBoot::Off)).unwrap();
        assert_eq!(resolved.uuid, UUID);
        assert_eq!(resolved.mac.as_deref(), Some(MAC));
        let without_nic = autoselected(SecureBoot::Off)
            .replace(&format!("<mac address='{MAC}'/>"), "")
            .replace("<interface type='network'>", "<interface type='user'>");
        assert!(
            ResolvedDefinition::from_inactive_xml(&without_nic)
                .unwrap()
                .mac
                .is_none()
        );
    }

    #[test]
    fn a_definition_without_a_loader_a_template_or_variables_is_refused() {
        let off = autoselected(SecureBoot::Off);
        let loader = "<loader readonly='yes' type='pflash' format='raw'>/usr/share/OVMF/OVMF_CODE_4M.fd</loader>";
        let template = " template='/usr/share/OVMF/OVMF_VARS_4M.fd'";
        let vars = format!("{POOL}/t-ph.vars");
        let cases = [
            ("loader", off.replace(loader, "")),
            (
                "loader",
                off.replace(">/usr/share/OVMF/OVMF_CODE_4M.fd</loader>", "></loader>"),
            ),
            ("template", off.replace(template, "")),
            ("nvram", off.replace(&vars, "")),
            ("uuid", off.replace(&format!("<uuid>{UUID}</uuid>"), "")),
        ];
        for (missing, xml) in cases {
            let err = ResolvedDefinition::from_inactive_xml(&xml)
                .unwrap_err()
                .to_string();
            assert!(err.contains(missing), "{missing}: {err}");
        }
        assert!(ResolvedDefinition::from_inactive_xml("<domain><name>x</name></domain>").is_err());
    }

    #[test]
    fn the_second_definition_is_explicit_and_carries_pm_smm_uuid_and_mac() {
        for mode in [SecureBoot::Off, SecureBoot::Setup, SecureBoot::On] {
            let resolved = ResolvedDefinition::from_inactive_xml(&autoselected(mode)).unwrap();
            let xml = domain_xml(&DomainSpec {
                uefi: true,
                secure_boot: mode,
                hibernate: true,
                pinned: Some(&resolved.firmware),
                uuid: Some(&resolved.uuid),
                mac: resolved.mac.as_deref(),
                ..spec(vec![Disk::Qcow2("/p/t.qcow2")])
            });
            let doc = roxmltree::Document::parse(&xml).unwrap();
            let root = doc.root_element();
            let os = child(root, "os").unwrap();
            assert_eq!(os.attribute("firmware"), None, "{mode:?}");
            assert!(firmware_features(&xml).is_empty(), "{mode:?}");
            assert_eq!(pm(&xml), pm_is("no", "yes"), "{mode:?}");
            assert_eq!(
                child(root, "uuid").and_then(|n| n.text()),
                Some(UUID),
                "{mode:?}"
            );
            assert!(xml.contains(&format!("<mac address='{MAC}'/>")), "{mode:?}");
            // libvirt refuses a secure loader without SMM: "Secure boot requires SMM feature enabled".
            let smm =
                child(child(root, "features").unwrap(), "smm").and_then(|n| n.attribute("state"));
            assert_eq!(smm, (mode != SecureBoot::Off).then_some("on"), "{mode:?}");
        }
    }

    #[test]
    fn the_explicit_form_still_shows_its_secure_boot_mode() {
        for mode in [SecureBoot::Off, SecureBoot::Setup, SecureBoot::On] {
            let xml = domain_xml(&DomainSpec {
                uefi: true,
                secure_boot: mode,
                hibernate: true,
                pinned: Some(&pinned(mode)),
                ..spec(vec![Disk::Qcow2("/p/t.qcow2")])
            });
            let doc = roxmltree::Document::parse(&xml).unwrap();
            let os = child(doc.root_element(), "os");
            assert_eq!(
                os.and_then(|o| secure_boot_state(o, None)),
                Some(mode),
                "{mode:?}"
            );
            let (boolean, word) = secure_boot_fields(true, os, None);
            assert_eq!(boolean, Some(mode == SecureBoot::On), "{mode:?}");
            assert_eq!(word, Some(mode.as_str()), "{mode:?}");
        }
    }

    /// The firmware a captured template gives a new VM named `t-new`: the recorded code file, the template's
    /// variables and the VM's own.
    fn captured_firmware(mode: SecureBoot) -> PinnedFirmware {
        PinnedFirmware {
            loader: "/usr/share/OVMF/OVMF_CODE_4M.ms.fd".into(),
            secure: mode != SecureBoot::Off,
            template: format!("{POOL}/tpl@t-cap.vars"),
            vars: format!("{POOL}/t-new.vars"),
        }
    }

    fn captured_owner(mode: SecureBoot) -> Owner {
        Owner {
            template: Some("t-cap".into()),
            generation: Some(1),
            capture_id: Some("cap-7_a".into()),
            firmware_code: Some("/usr/share/OVMF/OVMF_CODE_4M.ms.fd".into()),
            firmware_sha256: Some("ab".repeat(32)),
            ..Owner::for_new_vm(true, mode)
        }
    }

    #[test]
    fn a_vm_from_a_captured_uefi_template_gets_the_explicit_loader_for_each_secure_boot_mode() {
        for mode in [SecureBoot::Off, SecureBoot::Setup, SecureBoot::On] {
            let firmware = captured_firmware(mode);
            let xml = domain_xml(&DomainSpec {
                machine: "pc-q35-10.2",
                uefi: true,
                secure_boot: mode,
                pinned: Some(&firmware),
                owner: captured_owner(mode),
                ..spec(vec![Disk::Qcow2(&format!("{POOL}/t-new-g1.qcow2"))])
            });
            let doc = roxmltree::Document::parse(&xml).unwrap();
            let root = doc.root_element();
            let os = child(root, "os").unwrap();
            // Probe 1: libvirt 12.0.0 refuses autoselection with a user variables template.
            assert_eq!(os.attribute("firmware"), None, "{mode:?}");
            assert!(child(os, "firmware").is_none(), "{mode:?}");
            assert!(firmware_features(&xml).is_empty(), "{mode:?}");
            assert_eq!(
                child(os, "type").and_then(|t| t.attribute("machine")),
                Some("pc-q35-10.2"),
                "{mode:?}"
            );
            let loader = child(os, "loader").unwrap();
            assert_eq!(loader.text(), Some(firmware.loader.as_str()), "{mode:?}");
            assert_eq!(loader.attribute("type"), Some("pflash"), "{mode:?}");
            assert_eq!(loader.attribute("readonly"), Some("yes"), "{mode:?}");
            assert_eq!(loader.attribute("format"), Some("raw"), "{mode:?}");
            let secure = (mode != SecureBoot::Off).then_some("yes");
            assert_eq!(
                loader.attribute("secure"),
                secure.or(Some("no")),
                "{mode:?}"
            );
            let nvram = child(os, "nvram").unwrap();
            assert_eq!(
                nvram.attribute("template"),
                Some(format!("{POOL}/tpl@t-cap.vars").as_str()),
                "{mode:?}"
            );
            assert_eq!(nvram.attribute("templateFormat"), Some("raw"), "{mode:?}");
            assert_eq!(nvram.attribute("format"), Some("raw"), "{mode:?}");
            assert_eq!(
                nvram.text(),
                Some(format!("{POOL}/t-new.vars").as_str()),
                "{mode:?}"
            );
            let smm =
                child(child(root, "features").unwrap(), "smm").and_then(|n| n.attribute("state"));
            assert_eq!(smm, secure.map(|_| "on"), "{mode:?}");
            // The owner element settles on from setup, which the template's file name cannot.
            let owner = owner_in_domain_xml(&xml).unwrap().unwrap();
            assert_eq!(
                secure_boot_state(os, owner.secure_boot),
                Some(mode),
                "{mode:?}"
            );
            assert_eq!(owner, captured_owner(mode), "{mode:?}");
            // The loader is the file the owner element records, so a capture of this VM finds its firmware record.
            assert_eq!(owner.firmware_code.as_deref(), loader.text(), "{mode:?}");
            assert!(owner.has_firmware_record(), "{mode:?}");
        }
    }

    #[test]
    fn the_owner_element_carries_the_capture_id_and_reads_it_back() {
        let xml = captured_owner(SecureBoot::On).element();
        assert!(xml.contains(" capture_id='cap-7_a'"), "{xml}");
        let owner = Owner::from_element(&xml).unwrap();
        assert_eq!(owner.capture_id.as_deref(), Some("cap-7_a"));
        assert_eq!(owner, captured_owner(SecureBoot::On));
        // A quote in a value cannot end the attribute.
        let odd = Owner {
            capture_id: Some("a'b".into()),
            ..Owner::default()
        };
        assert_eq!(
            Owner::from_element(&odd.element())
                .unwrap()
                .capture_id
                .as_deref(),
            Some("a'b")
        );
        // An element from before this change, and one without the attribute, read as no capture.
        let old = format!("<o xmlns='{OWNER_NS}' template='debian13' generation='3'/>");
        assert_eq!(Owner::from_element(&old).unwrap().capture_id, None);
        assert!(!Owner::default().element().contains("capture_id"));
    }

    #[test]
    fn a_reset_and_a_first_start_keep_the_capture_id_of_the_owner_element() {
        let owner = captured_owner(SecureBoot::On);
        let firmware = captured_firmware(SecureBoot::On);
        let xml = domain_xml(&DomainSpec {
            uefi: true,
            pinned: Some(&firmware),
            owner: Owner {
                firmware_code: None,
                firmware_sha256: None,
                ..owner.clone()
            },
            ..spec(vec![Disk::Qcow2("/p/t.qcow2")])
        });
        let recorded = with_firmware_record(&xml, "/o/CODE.fd", &"cd".repeat(32)).unwrap();
        let after = owner_in_domain_xml(&recorded).unwrap().unwrap();
        assert_eq!(after.capture_id, owner.capture_id);
        let next = reset_owner(&recorded, 2).unwrap();
        assert_eq!(next.capture_id, owner.capture_id);
        assert_eq!(next.generation, Some(2));
    }

    #[test]
    fn a_captured_uefi_vm_that_hibernates_is_defined_once_in_the_explicit_form() {
        // The explicit form already carries `<pm>`, so the redefinition that hibernation needs under
        // autoselection would only define the same VM again.
        let firmware = captured_firmware(SecureBoot::Off);
        let spec = DomainSpec {
            uefi: true,
            hibernate: true,
            secure_boot: SecureBoot::Off,
            pinned: Some(&firmware),
            ..spec(vec![Disk::Qcow2("/p/t.qcow2")])
        };
        let mut libvirt = FakeLibvirt::default();
        define_new_vm(&spec, &mut libvirt).unwrap();
        assert_eq!(libvirt.calls, ["define"]);
        assert_eq!(pm(&libvirt.defined[0]), pm_is("no", "yes"));
        assert!(!libvirt.defined[0].contains("firmware='efi'"));
    }

    fn plan() -> templates::FirmwarePlan {
        templates::FirmwarePlan {
            code: "/usr/share/OVMF/OVMF_CODE_4M.ms.fd".into(),
            sha256: "cd".repeat(32),
            recorded_sha256: "ab".repeat(32),
            changed: true,
            vars_template: format!("{POOL}/tpl@t-cap.vars"),
        }
    }

    #[test]
    fn a_vm_from_a_captured_template_carries_the_capture_id_and_the_firmware_it_will_run() {
        let owner = template_vm_owner(
            "t-cap",
            Some("cap-7"),
            1,
            Some(99),
            true,
            SecureBoot::Setup,
            Some(&plan()),
        );
        assert_eq!(
            owner,
            Owner {
                template: Some("t-cap".into()),
                generation: Some(1),
                expires: Some(99),
                secure_boot: Some(SecureBoot::Setup),
                capture_id: Some("cap-7".into()),
                // The hash of the file as it is now, not the one the record holds: the VM runs this file.
                firmware_code: Some("/usr/share/OVMF/OVMF_CODE_4M.ms.fd".into()),
                firmware_sha256: Some("cd".repeat(32)),
                capturing: None,
            }
        );
        assert!(owner.has_firmware_record());
    }

    #[test]
    fn a_vm_from_a_config_or_imported_template_keeps_its_firmware_record_for_the_first_start() {
        let config = template_vm_owner("debian13", None, 1, None, true, SecureBoot::On, None);
        assert_eq!(config.capture_id, None);
        assert!(!config.has_firmware_record());
        assert_eq!(config.secure_boot, Some(SecureBoot::On));
        let imported =
            template_vm_owner("t-imp", Some("imp-2"), 1, None, true, SecureBoot::Off, None);
        assert_eq!(imported.capture_id.as_deref(), Some("imp-2"));
        assert!(!imported.has_firmware_record());
        let bios = template_vm_owner(
            "t-bios",
            Some("cap-3"),
            1,
            None,
            false,
            SecureBoot::On,
            None,
        );
        assert_eq!(
            (bios.secure_boot, bios.capture_id.as_deref()),
            (None, Some("cap-3"))
        );
        assert!(!bios.has_firmware_record());
    }

    #[test]
    fn the_normal_record_never_overwrites_the_firmware_record_of_a_captured_vm() {
        // Guardrail: the normal first-start record takes the firmware record once. A VM from a captured template has
        // it from the create, so that path records nothing and refuses to overwrite it; only the narrow refresh of
        // `firmware_record_update` replaces it, at the first start.
        let firmware = captured_firmware(SecureBoot::On);
        let owner = template_vm_owner(
            "t-cap",
            Some("c"),
            1,
            None,
            true,
            SecureBoot::On,
            Some(&plan()),
        );
        let xml = domain_xml(&DomainSpec {
            uefi: true,
            pinned: Some(&firmware),
            owner: owner.clone(),
            ..spec(vec![Disk::Qcow2("/p/t.qcow2")])
        });
        assert!(!firmware::should_record(
            true,
            Some(&owner),
            &xml,
            Path::new(POOL),
            "t",
            false
        ));
        let err = with_firmware_record(&xml, "/o/OTHER.fd", &"ef".repeat(32))
            .unwrap_err()
            .to_string();
        assert!(err.contains("already holds a firmware record"), "{err}");
        // A VM without an owner element never gains one, from a record or from a reset of its attributes.
        let unowned = xml.replace(&owner.element(), "");
        assert!(replace_owner(&unowned, &owner).is_err());
        assert!(with_firmware_record(&unowned, "/o/C.fd", "ab").is_err());
    }

    #[test]
    fn the_first_start_of_a_captured_vm_replaces_its_record_only_when_the_file_changed() {
        let firmware = captured_firmware(SecureBoot::On);
        let owner = template_vm_owner(
            "t-cap",
            Some("cap-7"),
            1,
            Some(99),
            true,
            SecureBoot::On,
            Some(&plan()),
        );
        let xml = domain_xml(&DomainSpec {
            uefi: true,
            pinned: Some(&firmware),
            owner: owner.clone(),
            ..spec(vec![Disk::Qcow2("/p/t.qcow2")])
        });
        // The same file with the same hash leaves the definition as it is.
        let (code, sum) = (
            owner.firmware_code.clone().unwrap(),
            owner.firmware_sha256.clone().unwrap(),
        );
        assert_eq!(firmware_record_update(&xml, &code, &sum).unwrap(), None);
        // A new hash, or a new path, replaces the record and keeps every other attribute.
        for (path, hash) in [
            (code.as_str(), "ef".repeat(32)),
            ("/usr/share/OVMF/OVMF_CODE_4M.new.fd", sum.clone()),
        ] {
            let new = firmware_record_update(&xml, path, &hash).unwrap().unwrap();
            assert_eq!(
                owner_in_domain_xml(&new).unwrap().unwrap(),
                Owner {
                    firmware_code: Some(path.into()),
                    firmware_sha256: Some(hash.clone()),
                    ..owner.clone()
                }
            );
            assert_eq!(
                new.replace(&new_owner_element(path, &hash, &owner), &owner.element()),
                xml
            );
        }
    }

    /// The owner element of `owner` with another firmware record.
    fn new_owner_element(path: &str, sha256: &str, owner: &Owner) -> String {
        Owner {
            firmware_code: Some(path.into()),
            firmware_sha256: Some(sha256.into()),
            ..owner.clone()
        }
        .element()
    }

    #[test]
    fn the_refresh_of_a_firmware_record_needs_an_owner_with_a_capture_id_and_a_record() {
        // Guardrail: the record is rewritten only on a VM that already has the owner element, and a VM that has no
        // record yet takes the normal first-start record instead.
        let firmware = captured_firmware(SecureBoot::On);
        let owned = |owner: Owner| {
            domain_xml(&DomainSpec {
                uefi: true,
                pinned: Some(&firmware),
                owner,
                ..spec(vec![Disk::Qcow2("/p/t.qcow2")])
            })
        };
        let captured = template_vm_owner(
            "t-cap",
            Some("c"),
            1,
            None,
            true,
            SecureBoot::On,
            Some(&plan()),
        );
        let unowned = owned(captured.clone()).replace(&captured.element(), "");
        assert!(refresh_firmware_record(&unowned, "/o/C.fd", &"ef".repeat(32)).is_err());
        assert!(firmware_record_update(&unowned, "/o/C.fd", &"ef".repeat(32)).is_err());
        // No capture ID: a VM that the normal path recorded keeps its record.
        let no_id = owned(Owner {
            capture_id: None,
            ..captured.clone()
        });
        assert!(refresh_firmware_record(&no_id, "/o/C.fd", &"ef".repeat(32)).is_err());
        // No record: the refresh is not the way to make one.
        let no_record = owned(Owner {
            firmware_code: None,
            firmware_sha256: None,
            ..captured
        });
        assert!(refresh_firmware_record(&no_record, "/o/C.fd", &"ef".repeat(32)).is_err());
        // The dispatcher takes the normal record for it, and the owner element is still the only one.
        let recorded = firmware_record_update(&no_record, "/o/C.fd", &"ef".repeat(32))
            .unwrap()
            .unwrap();
        assert_eq!(recorded.matches("<vmm:owner").count(), 1);
        assert_eq!(
            owner_in_domain_xml(&recorded)
                .unwrap()
                .unwrap()
                .firmware_code
                .as_deref(),
            Some("/o/C.fd")
        );
    }

    #[test]
    fn a_template_disk_bus_converts_to_the_bus_of_the_overlay() {
        assert_eq!(DiskBus::from(record::DiskBus::Virtio), DiskBus::Virtio);
        assert_eq!(DiskBus::from(record::DiskBus::Sata), DiskBus::Sata);
        assert_eq!(DiskBus::from(record::DiskBus::Usb), DiskBus::Usb);
    }

    #[test]
    fn the_machine_type_is_q35_unless_a_captured_template_records_another() {
        let xml = |machine| {
            domain_xml(&DomainSpec {
                machine,
                ..spec(vec![Disk::Qcow2("/p/t.qcow2")])
            })
        };
        assert!(xml(DEFAULT_MACHINE).contains("<type arch='x86_64' machine='q35'>hvm</type>"));
        assert!(xml("pc-q35-9.2").contains("<type arch='x86_64' machine='pc-q35-9.2'>hvm</type>"));
        // Autoselection names it the same way.
        let uefi = domain_xml(&DomainSpec {
            machine: "pc-q35-9.2",
            ..uefi_with_vars(SecureBoot::On)
        });
        assert!(uefi.contains("machine='pc-q35-9.2'"), "{uefi}");
    }

    #[test]
    fn the_overlay_of_a_template_vm_sits_on_the_bus_the_template_records() {
        let xml = |bus| {
            domain_xml(&DomainSpec {
                disks: template_disks("/pool/t-g1.qcow2", Some("/pool/t-g1-seed.img"), bus),
                ..spec(vec![])
            })
        };
        let virtio = xml(DiskBus::Virtio);
        assert!(virtio.contains(
            "<source file='/pool/t-g1.qcow2'/><target dev='vda' bus='virtio'/><boot order='1'/>"
        ));
        let sata = xml(DiskBus::Sata);
        assert!(
            sata.contains(
                "<source file='/pool/t-g1.qcow2'/><target dev='sda' bus='sata'/><boot order='1'/>"
            ),
            "{sata}"
        );
        // The seed stays a read-only virtio disk, named after the disks on that bus only.
        assert!(sata.contains(
            "<source file='/pool/t-g1-seed.img'/><target dev='vda' bus='virtio'/><readonly/>"
        ));
        let usb = xml(DiskBus::Usb);
        assert!(
            usb.contains("<target dev='sda' bus='usb' removable='on'/><boot order='1'/>"),
            "{usb}"
        );
        // Without a seed the overlay is the only disk.
        let alone = domain_xml(&DomainSpec {
            disks: template_disks("/pool/t-g1.qcow2", None, DiskBus::Sata),
            ..spec(vec![])
        });
        assert_eq!(alone.matches("<disk ").count(), 1, "{alone}");
    }

    #[test]
    fn setup_and_on_differ_in_the_explicit_form_by_their_variables_template() {
        let state = |loader: &str, template: &str| {
            let xml = format!(
                "<domain><os><loader secure='yes' type='pflash'>{loader}</loader>\
                 <nvram template='{template}'>/v.vars</nvram></os></domain>"
            );
            let doc = roxmltree::Document::parse(&xml).unwrap();
            secure_boot_state(child(doc.root_element(), "os").unwrap(), None)
        };
        // Debian's names and Fedora's, where the keys are in the `.ms` or `.secboot` variables.
        assert_eq!(
            state("/o/CODE_4M.secboot.fd", "/o/VARS_4M.fd"),
            Some(SecureBoot::Setup)
        );
        assert_eq!(
            state("/o/CODE_4M.ms.fd", "/o/VARS_4M.ms.fd"),
            Some(SecureBoot::On)
        );
        assert_eq!(
            state("/o/CODE.secboot.fd", "/o/VARS.secboot.fd"),
            Some(SecureBoot::On)
        );
        assert_eq!(
            state("/o/CODE.secboot.fd", "/o/VARS.fd"),
            Some(SecureBoot::Setup)
        );
        // Without a template to tell, a secure loader reads as on, as it did before this form existed.
        let xml =
            "<domain><os><loader secure='yes' type='pflash'>/o/CODE.fd</loader></os></domain>";
        let doc = roxmltree::Document::parse(xml).unwrap();
        assert_eq!(
            secure_boot_state(child(doc.root_element(), "os").unwrap(), None),
            Some(SecureBoot::On)
        );
    }

    #[test]
    fn describe_reports_hibernate_from_the_persistent_definition() {
        let reads = |xml: &str| {
            let doc = roxmltree::Document::parse(xml).unwrap();
            suspends_to_disk(doc.root_element())
        };
        let xml = |hibernate| {
            domain_xml(&DomainSpec {
                hibernate,
                ..spec(vec![Disk::Qcow2("/p/t.qcow2")])
            })
        };
        assert!(reads(&xml(true)));
        assert!(!reads(&xml(false)));
        // A VM without `<pm>`, as virt-manager defines one.
        assert!(!reads("<domain><name>x</name></domain>"));
    }

    /// A fake libvirt that records its calls and fails the one named.
    #[derive(Default)]
    struct FakeLibvirt {
        calls: Vec<String>,
        defined: Vec<String>,
        /// Fails the call with this number, counting `define` and `inactive_xml` together from 1.
        fail_at: Option<usize>,
        /// What `inactive_xml` returns.
        inactive: String,
        /// The notes `delete_disks` returns, for volumes it could not delete.
        orphans: Vec<String>,
    }

    impl FakeLibvirt {
        fn step(&mut self, what: &str) -> Result<()> {
            self.calls.push(what.into());
            if self.fail_at == Some(self.calls.len()) {
                bail!("{what} failed in libvirt");
            }
            Ok(())
        }
    }

    impl VmDefiner for FakeLibvirt {
        fn define(&mut self, xml: &str) -> Result<()> {
            self.step("define")?;
            self.defined.push(xml.into());
            Ok(())
        }

        fn inactive_xml(&mut self) -> Result<String> {
            self.step("inactive_xml")?;
            Ok(self.inactive.clone())
        }

        fn undefine(&mut self) {
            self.calls.push("undefine".into());
        }

        fn delete_disks(&mut self) -> Vec<String> {
            self.calls.push("delete_disks".into());
            self.orphans.clone()
        }
    }

    fn hibernating(uefi: bool) -> DomainSpec<'static> {
        DomainSpec {
            uefi,
            hibernate: true,
            secure_boot: SecureBoot::Off,
            nvram: Some("/p/t-ph.vars"),
            ..spec(vec![Disk::Qcow2("/p/t.qcow2")])
        }
    }

    /// A UEFI spec for `mode` whose variables sit in the pool.
    fn uefi_with_vars(mode: SecureBoot) -> DomainSpec<'static> {
        DomainSpec {
            uefi: true,
            secure_boot: mode,
            nvram: Some("/var/lib/libvirt/images/agent-vms/t.vars"),
            ..spec(vec![Disk::Qcow2(
                "/var/lib/libvirt/images/agent-vms/t.qcow2",
            )])
        }
    }

    #[test]
    fn a_uefi_vm_keeps_its_variables_in_the_pool_in_every_secure_boot_mode() {
        for mode in [SecureBoot::Off, SecureBoot::On, SecureBoot::Setup] {
            let xml = domain_xml(&uefi_with_vars(mode));
            let doc = roxmltree::Document::parse(&xml).unwrap();
            let os = child(doc.root_element(), "os").unwrap();
            let nvram: Vec<_> = os.children().filter(|n| n.has_tag_name("nvram")).collect();
            assert_eq!(nvram.len(), 1, "{mode:?}: {xml}");
            assert_eq!(
                nvram[0].text(),
                Some("/var/lib/libvirt/images/agent-vms/t.vars"),
                "{mode:?}"
            );
            assert_eq!(nvram[0].attribute("format"), Some("raw"), "{mode:?}");
            // Autoselection picks the template: naming one would make libvirt reject it, or pin the firmware.
            assert_eq!(nvram[0].attribute("template"), None, "{mode:?}");
            assert_eq!(os.attribute("firmware"), Some("efi"), "{mode:?}");
            // The variables element does not change what the mode reads as.
            assert_eq!(secure_boot_state(os, None), Some(mode), "{mode:?}");
            assert_eq!(firmware_features(&xml).len(), 2, "{mode:?}");
        }
    }

    #[test]
    fn every_vcpu_is_a_core_of_one_socket() {
        let s = DomainSpec {
            vcpus: 6,
            ..spec(vec![Disk::Qcow2("/p/t.qcow2")])
        };
        let xml = domain_xml(&s);
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let topology = doc
            .descendants()
            .find(|n| n.has_tag_name("topology"))
            .expect("a topology");
        assert!(topology.parent().unwrap().has_tag_name("cpu"));
        assert_eq!(
            topology.parent().unwrap().attribute("mode"),
            Some("host-passthrough")
        );
        let attr = |name| topology.attribute(name).unwrap();
        assert_eq!(
            (attr("sockets"), attr("cores"), attr("threads")),
            ("1", "6", "1")
        );
        assert!(xml.contains("<vcpu>6</vcpu>"), "{xml}");
    }

    #[test]
    fn a_vcpu_change_rewrites_a_topology_and_leaves_a_definition_without_one() {
        let with = "<domain><name>v</name><vcpu placement='static' current='2'>4</vcpu>\
                    <cpu mode='host-passthrough'><topology sockets='4' cores='1' threads='1'/></cpu>\
                    <devices><graphics type='vnc' passwd='s&amp;cret'/></devices></domain>";
        let out = with_vcpus(with, 6).unwrap().expect("a rewrite");
        assert!(out.contains("<vcpu placement='static'>6</vcpu>"), "{out}");
        assert!(
            out.contains("<topology sockets='1' cores='6' threads='1'/>"),
            "{out}"
        );
        // Everything else stays as it was, the display password included.
        assert!(
            out.contains("<graphics type='vnc' passwd='s&amp;cret'/>"),
            "{out}"
        );
        assert!(roxmltree::Document::parse(&out).is_ok());
        let without = "<domain><name>v</name><vcpu>4</vcpu><cpu mode='host-passthrough'/></domain>";
        assert_eq!(with_vcpus(without, 6).unwrap(), None);
        assert_eq!(
            with_vcpus("<domain><vcpu>4</vcpu></domain>", 6).unwrap(),
            None
        );
    }

    #[test]
    fn a_bios_vm_has_no_nvram_element() {
        let bios = DomainSpec {
            nvram: Some("/p/t.vars"),
            ..spec(vec![Disk::Qcow2("/p/t.qcow2")])
        };
        // Not even when a caller hands it a path.
        assert!(!domain_xml(&bios).contains("nvram"));
        assert!(!domain_xml(&spec(vec![Disk::Qcow2("/p/t.qcow2")])).contains("nvram"));
        // A UEFI spec without a path, as nothing builds today, leaves libvirt its own default.
        let none = DomainSpec {
            nvram: None,
            ..uefi_with_vars(SecureBoot::On)
        };
        assert!(!domain_xml(&none).contains("nvram"));
    }

    #[test]
    fn the_variables_file_sits_beside_the_disk_volume() {
        assert_eq!(
            vars_path("/var/lib/libvirt/images/agent-vms/t-x.qcow2", "t-x"),
            "/var/lib/libvirt/images/agent-vms/t-x.vars"
        );
        // The pool is wherever the disk is, and a VM's name carries no path.
        assert_eq!(vars_path("/srv/pool/t.qcow2", "t"), "/srv/pool/t.vars");
        assert_eq!(vars_path("t.qcow2", "t"), "t.vars");
    }

    #[test]
    fn the_leftover_refusal_names_the_volume_and_the_command_that_removes_it() {
        let err = leftover_vars_error("qemu:///system", "agent-vms", "t-lv").to_string();
        assert!(err.contains("t-lv.vars"), "{err}");
        assert!(
            err.contains("virsh -c qemu:///system vol-delete --pool agent-vms t-lv.vars"),
            "{err}"
        );
        assert!(err.contains("nothing was created"), "{err}");
    }

    /// A pool that answers from a fixed listing and records the calls made to it.
    struct FakePool {
        refresh: std::result::Result<(), &'static str>,
        volumes: Vec<&'static str>,
        /// The error a lookup of a volume fails with, in place of the listing.
        lookup_error: Option<&'static str>,
        calls: std::cell::RefCell<Vec<&'static str>>,
        /// A refresh failure is the busy pool of a running volume copy.
        busy: bool,
    }

    impl PoolListing for FakePool {
        fn refresh(&self) -> Result<()> {
            self.calls.borrow_mut().push("refresh");
            self.refresh.map_err(|m| {
                if self.busy {
                    anyhow::Error::new(hypervisor::RefreshFailed {
                        message: m.into(),
                        busy: true,
                    })
                } else {
                    anyhow!("{m}")
                }
            })
        }

        fn has_volume(&self, name: &str) -> Result<bool> {
            self.calls.borrow_mut().push("has_volume");
            if let Some(m) = self.lookup_error {
                return Err(anyhow!("{m}"));
            }
            Ok(self.volumes.contains(&name))
        }

        fn volume_names(&self) -> Result<Vec<String>> {
            self.calls.borrow_mut().push("volume_names");
            if let Some(m) = self.lookup_error {
                return Err(anyhow!("{m}"));
            }
            Ok(self.volumes.iter().map(ToString::to_string).collect())
        }
    }

    fn fake_pool(
        refresh: std::result::Result<(), &'static str>,
        volumes: &[&'static str],
    ) -> FakePool {
        FakePool {
            refresh,
            volumes: volumes.to_vec(),
            lookup_error: None,
            busy: false,
            calls: Default::default(),
        }
    }

    /// A pool whose cached listing lacks a file until the pool is rescanned, as libvirt's does for a file another
    /// client made.
    struct CachedPool {
        on_disk: bool,
        scanned: std::cell::Cell<bool>,
        refresh_fails: bool,
        /// Whether the failure is the busy pool of a running volume copy.
        busy: bool,
    }

    impl PoolListing for CachedPool {
        fn refresh(&self) -> Result<()> {
            if self.refresh_fails {
                return Err(anyhow::Error::new(hypervisor::RefreshFailed {
                    message: "pool is busy".into(),
                    busy: self.busy,
                }));
            }
            self.scanned.set(true);
            Ok(())
        }

        fn has_volume(&self, _name: &str) -> Result<bool> {
            Ok(self.on_disk && self.scanned.get())
        }

        fn volume_names(&self) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn a_vars_file_made_by_another_client_shows_in_the_listing_only_after_the_rescan() {
        let pool = |on_disk, refresh_fails| CachedPool {
            on_disk,
            scanned: false.into(),
            refresh_fails,
            busy: false,
        };
        let never = || -> Result<bool> { panic!("the file is looked for only after a busy pool") };
        assert!(listed_after_rescan(&pool(true, false), "t-x.vars", never).unwrap());
        assert!(!listed_after_rescan(&pool(false, false), "t-x.vars", never).unwrap());
        // A rescan that fails gives no answer, so no record follows from a stale listing.
        assert!(listed_after_rescan(&pool(false, true), "t-x.vars", never).is_err());
    }

    #[test]
    fn a_pool_busy_with_a_copy_at_a_first_start_is_answered_from_the_file_on_disk() {
        let busy = CachedPool {
            on_disk: false,
            scanned: false.into(),
            refresh_fails: true,
            busy: true,
        };
        // The rescan is refused while a template copy runs. The file's absence says this start makes it, so the
        // firmware is recorded; its presence says another client's start made it, so nothing is.
        assert!(!listed_after_rescan(&busy, "t-x.vars", || Ok(false)).unwrap());
        assert!(listed_after_rescan(&busy, "t-x.vars", || Ok(true)).unwrap());
        // A file that cannot be looked at is no answer.
        let err =
            listed_after_rescan(&busy, "t-x.vars", || bail!("permission denied")).unwrap_err();
        assert!(format!("{err:#}").contains("permission denied"), "{err:#}");
    }

    #[test]
    fn a_file_in_the_pool_directory_exists_when_something_is_there_and_not_when_it_is_missing() {
        let dir =
            std::env::temp_dir().join(format!("virtmanager-mcp-exists-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!file_exists(&dir.join("t-x.vars")).unwrap());
        std::fs::write(dir.join("t-x.vars"), b"vars").unwrap();
        assert!(file_exists(&dir.join("t-x.vars")).unwrap());
        // A dangling symlink is still something there: libvirt would list it.
        std::os::unix::fs::symlink("/nonexistent", dir.join("t-y.vars")).unwrap();
        assert!(file_exists(&dir.join("t-y.vars")).unwrap());
        // A name below a file is not a missing file but an unreadable one.
        assert!(file_exists(&dir.join("t-x.vars").join("sub")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn refusal() -> anyhow::Error {
        anyhow!("leftover refusal")
    }

    fn never_on_disk() -> Result<bool> {
        panic!("the file is looked for only when a copy keeps the pool busy")
    }

    #[test]
    fn a_pool_busy_with_a_copy_answers_the_leftover_check_from_the_file_on_disk() {
        let mut pool = fake_pool(Err("pool has asynchronous jobs running"), &[]);
        pool.busy = true;
        // The create goes on while a template copies, when no file of the name is there.
        check_no_leftover(&pool, "t-lv.vars", || Ok(false), refusal).unwrap();
        // A leftover file still refuses it.
        let err = check_no_leftover(&pool, "t-lv.vars", || Ok(true), refusal).unwrap_err();
        assert_eq!(err.to_string(), "leftover refusal");
        // A file that cannot be looked at refuses it too.
        let err = check_no_leftover(&pool, "t-lv.vars", || bail!("permission denied"), refusal)
            .unwrap_err();
        assert!(format!("{err:#}").contains("permission denied"), "{err:#}");
        // The cached listing is never read.
        assert!(!pool.calls.borrow().contains(&"has_volume"));
    }

    #[test]
    fn a_failed_pool_refresh_fails_the_leftover_check_instead_of_reading_a_stale_listing() {
        // The stale listing has no leftover, and the check must still not pass.
        let pool = fake_pool(Err("pool is busy"), &[]);
        let err = check_no_leftover(&pool, "t-lv.vars", never_on_disk, refusal).unwrap_err();
        assert!(format!("{err:#}").contains("pool is busy"), "{err:#}");
        assert!(!format!("{err:#}").contains("leftover refusal"), "{err:#}");
        // The listing is not read after the refresh failed.
        assert_eq!(*pool.calls.borrow(), ["refresh"]);
    }

    #[test]
    fn the_leftover_check_refreshes_the_pool_before_it_reads_the_listing() {
        let pool = fake_pool(Ok(()), &[]);
        check_no_leftover(&pool, "t-lv.vars", never_on_disk, refusal).unwrap();
        assert_eq!(*pool.calls.borrow(), ["refresh", "has_volume"]);
    }

    #[test]
    fn the_leftover_check_refuses_a_volume_the_refreshed_pool_lists() {
        let pool = fake_pool(Ok(()), &["t-lv.vars", "t-other.vars"]);
        let err = check_no_leftover(&pool, "t-lv.vars", never_on_disk, refusal).unwrap_err();
        assert_eq!(err.to_string(), "leftover refusal");
        check_no_leftover(&pool, "t-lv.tpm", never_on_disk, refusal).unwrap();
    }

    #[test]
    fn a_create_refuses_the_snapshot_copies_and_journals_of_an_earlier_vm_of_the_name_and_names_them()
     {
        let pool = fake_pool(
            Ok(()),
            &[
                "t-x.qcow2",
                "t-x@s1.vars",
                "t-x@@revert@s1.tpm",
                "t-xy@s1.vars",
                "t-xy@@revert@s1.vars",
                "tpl@t-x.vars",
                "t-x@.vars",
            ],
        );
        let err = check_no_leftover_state(&pool, "t-x", |found| {
            leftover_state_error("qemu:///system", "agent-vms", "t-x", found)
        })
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("t-x@s1.vars") && err.contains("t-x@@revert@s1.tpm"),
            "{err}"
        );
        // Another VM's copies, a template's variables and a name `copy_of` does not read stay out of it.
        for other in [
            "t-xy@s1.vars",
            "t-xy@@revert@s1.vars",
            "tpl@t-x.vars",
            "t-x@.vars",
            "t-x.qcow2",
        ] {
            assert!(!err.contains(other), "{other} in {err}");
        }
        assert!(
            err.contains("nothing was created") && err.contains("vol-delete"),
            "{err}"
        );
        // The rescan comes first, and a pool without such volumes passes.
        assert_eq!(pool.calls.borrow()[..2], ["refresh", "volume_names"]);
        let clean = fake_pool(Ok(()), &["t-x.qcow2", "t-xy@s1.vars", "tpl@t-x.vars"]);
        check_no_leftover_state(&clean, "t-x", |_| refusal()).unwrap();
        // A failed rescan or listing fails the check instead of passing it.
        let stale = fake_pool(Err("pool is busy"), &[]);
        let err = check_no_leftover_state(&stale, "t-x", |_| refusal()).unwrap_err();
        assert!(format!("{err:#}").contains("pool is busy"), "{err:#}");
        let mut broken = fake_pool(Ok(()), &[]);
        broken.lookup_error = Some("pool is gone");
        let err = check_no_leftover_state(&broken, "t-x", |_| refusal()).unwrap_err();
        assert!(format!("{err:#}").contains("pool is gone"), "{err:#}");
    }

    #[test]
    fn a_create_goes_on_with_the_cached_listing_while_a_template_copy_keeps_the_pool_busy() {
        // The copies and journals are made through libvirt calls of this server, so the cached listing holds them. A
        // plain create must not wait for an import or a capture to end, as it did not before the check existed.
        let mut clean = fake_pool(Err("pool is busy"), &["t-x.qcow2", "t-xy@s1.vars"]);
        clean.busy = true;
        check_no_leftover_state(&clean, "t-x", |_| refusal()).unwrap();
        assert_eq!(*clean.calls.borrow(), ["refresh", "volume_names"]);
        // A leftover in the cached listing still refuses it.
        let mut left = fake_pool(Err("pool is busy"), &["t-x@@revert@s1.vars"]);
        left.busy = true;
        let err = check_no_leftover_state(&left, "t-x", |found| {
            leftover_state_error("qemu:///system", "agent-vms", "t-x", found)
        })
        .unwrap_err()
        .to_string();
        assert!(err.contains("t-x@@revert@s1.vars"), "{err}");
        // A refresh that fails for another reason fails the check, as before.
        let other = fake_pool(Err("pool is gone"), &[]);
        let err = check_no_leftover_state(&other, "t-x", |_| refusal()).unwrap_err();
        assert!(format!("{err:#}").contains("pool is gone"), "{err:#}");
    }

    #[test]
    fn a_failed_volume_lookup_fails_the_leftover_check_instead_of_reading_as_absent() {
        // A pool that cannot answer must not pass the check as if the leftover were not there.
        let mut pool = fake_pool(Ok(()), &[]);
        pool.lookup_error = Some("pool is gone");
        let err = check_no_leftover(&pool, "t-lv.tpm", never_on_disk, refusal).unwrap_err();
        assert!(format!("{err:#}").contains("pool is gone"), "{err:#}");
        assert!(!format!("{err:#}").contains("leftover refusal"), "{err:#}");
    }

    #[test]
    fn only_libvirts_no_such_volume_error_means_the_volume_is_absent() {
        let found = || Ok::<(), (ErrorNumber, String)>(());
        assert!(volume_listed("v", found()).unwrap());
        let missing = Err((ErrorNumber::NoStorageVolume, "no volume".to_string()));
        assert!(!volume_listed("v", missing).unwrap());
        for code in [
            ErrorNumber::NoStoragePool,
            ErrorNumber::OperationInvalid,
            ErrorNumber::InternalError,
        ] {
            let err = volume_listed("v.tpm", Err((code, "it broke".to_string())))
                .unwrap_err()
                .to_string();
            assert!(err.contains("v.tpm") && err.contains("it broke"), "{err}");
        }
    }

    #[test]
    fn a_reset_restores_variables_from_either_uefi_form() {
        let flags = |os: &str| reset_flags(&format!("<domain><os{os}</os></domain>")).unwrap();
        let reset = sys::VIR_DOMAIN_START_RESET_NVRAM;
        // Autoselection, as every VM from the server's create tools is defined.
        assert_eq!(flags(" firmware='efi'><type>hvm</type>"), reset);
        // An explicit flash loader with variables: a hibernating VM, or one from a captured template.
        assert_eq!(
            flags(
                "><loader type='pflash' readonly='yes'>/usr/share/OVMF/OVMF_CODE_4M.fd</loader>\
                 <nvram template='/usr/share/OVMF/OVMF_VARS_4M.fd'>/p/t.vars</nvram>"
            ),
            reset
        );
        // BIOS, a ROM firmware and a flash loader without variables have nothing to restore.
        assert_eq!(flags("><type>hvm</type>"), 0);
        assert_eq!(
            flags("><loader type='rom'>/usr/share/ovmf/OVMF.amdsev.fd</loader>"),
            0
        );
        assert_eq!(
            flags("><loader type='pflash'>/usr/share/OVMF/OVMF_CODE_4M.fd</loader>"),
            0
        );
        assert_eq!(
            flags("><loader type='rom'>/f.fd</loader><nvram>/p/t.vars</nvram>"),
            0
        );
    }

    #[test]
    fn delete_names_only_the_disks_of_the_pool() {
        // The server's own UEFI VM: one disk, and the variables, which libvirt deletes with the VM and `delete`
        // never looks up as a disk.
        let xml = domain_xml(&uefi_with_vars(SecureBoot::On));
        let disks = parse_disks(&xml).unwrap();
        assert_eq!(disks.len(), 1);
        assert!(disks.iter().all(|d| !d.source().ends_with(".vars")));
        // A volume of another pool is never named, whatever its volume name; a path is left to libvirt's lookup
        // of the pool that holds it, which `pool_volume` compares with the configured pool.
        let by_ref = |pool: &str| {
            let xml = format!(
                "<domain><devices><disk type='volume' device='disk'><source pool='{pool}' volume='x.vars'/>\
                 <target dev='vda'/></disk></devices></domain>"
            );
            parse_disks(&xml).unwrap()
        };
        let own = by_ref("agent-vms");
        assert_eq!(disk_ref(&own[0], "agent-vms"), DiskRef::Volume("x.vars"));
        let other = by_ref("elsewhere");
        assert_eq!(disk_ref(&other[0], "agent-vms"), DiskRef::OtherPool);
        let path = disk_at("/etc/passwd");
        assert_eq!(disk_ref(&path, "agent-vms"), DiskRef::Path("/etc/passwd"));
        let none = DiskInfo {
            file: None,
            ..disk_at("")
        };
        assert_eq!(disk_ref(&none, "agent-vms"), DiskRef::Empty);
    }

    #[test]
    fn a_bios_vm_that_hibernates_is_defined_once_with_pm() {
        let mut libvirt = FakeLibvirt::default();
        define_new_vm(&hibernating(false), &mut libvirt).unwrap();
        assert_eq!(libvirt.calls, ["define"]);
        assert_eq!(pm(&libvirt.defined[0]), pm_is("no", "yes"));
    }

    #[test]
    fn a_uefi_vm_without_hibernate_is_defined_once_by_autoselection() {
        let mut libvirt = FakeLibvirt::default();
        let spec = DomainSpec {
            hibernate: false,
            ..hibernating(true)
        };
        define_new_vm(&spec, &mut libvirt).unwrap();
        assert_eq!(libvirt.calls, ["define"]);
        assert!(libvirt.defined[0].contains("firmware='efi'"));
        assert_eq!(pm(&libvirt.defined[0]), pm_is("no", "no"));
    }

    #[test]
    fn a_uefi_vm_that_hibernates_is_defined_twice_and_the_second_keeps_its_identity() {
        let mut libvirt = FakeLibvirt {
            inactive: autoselected(SecureBoot::Off),
            ..Default::default()
        };
        define_new_vm(&hibernating(true), &mut libvirt).unwrap();
        assert_eq!(libvirt.calls, ["define", "inactive_xml", "define"]);
        let (first, second) = (&libvirt.defined[0], &libvirt.defined[1]);
        assert_eq!(pm(first), None);
        assert!(first.contains("firmware='efi'"));
        // The first definition asks for a variables file in the pool, and the second keeps the path libvirt
        // resolved from it, which is that file.
        assert!(
            first.contains("<nvram format='raw'>/p/t-ph.vars</nvram>"),
            "{first}"
        );
        assert!(
            second.contains(&format!("format='raw'>{POOL}/t-ph.vars</nvram>")),
            "{second}"
        );
        assert_eq!(second.matches("<nvram").count(), 1, "{second}");
        assert_eq!(pm(second), pm_is("no", "yes"));
        assert!(!second.contains("firmware"), "{second}");
        assert!(second.contains(&format!("<uuid>{UUID}</uuid>")));
        assert!(second.contains(&format!("<mac address='{MAC}'/>")));
        assert!(second.contains("OVMF_CODE_4M.fd"));
    }

    #[test]
    fn each_failed_step_discards_the_vm_and_names_the_step() {
        // (call that fails, text the error names, calls made)
        let cases: [(usize, &str, &[&str]); 3] = [
            // A define that failed made nothing to undefine.
            (1, "cannot define VM 't'", &["define", "delete_disks"]),
            (
                2,
                "read VM 't' after defining it",
                &["define", "inactive_xml", "undefine", "delete_disks"],
            ),
            (
                3,
                "redefine VM 't'",
                &[
                    "define",
                    "inactive_xml",
                    "define",
                    "undefine",
                    "delete_disks",
                ],
            ),
        ];
        for (fail_at, names, calls) in cases {
            let mut libvirt = FakeLibvirt {
                inactive: autoselected(SecureBoot::Off),
                fail_at: Some(fail_at),
                ..Default::default()
            };
            let err = define_new_vm(&hibernating(true), &mut libvirt).unwrap_err();
            let err = format!("{err:#}");
            assert!(err.contains(names), "{err}");
            assert!(err.contains("failed in libvirt"), "{err}");
            assert_eq!(libvirt.calls, calls, "{err}");
        }
    }

    #[test]
    fn a_failed_define_whose_cleanup_fails_too_names_the_volumes_that_stay() {
        let orphans = vec![
            "the volume 't.qcow2' could not be deleted (busy) and stays in the pool 'p'"
                .to_string(),
            "the volume 't.tpm' could not be deleted (busy) and stays in the pool 'p'".to_string(),
        ];
        for (fail_at, spec) in [
            (1, spec(vec![Disk::Qcow2("/p/t.qcow2")])),
            (3, hibernating(true)),
        ] {
            let mut libvirt = FakeLibvirt {
                inactive: autoselected(SecureBoot::Off),
                fail_at: Some(fail_at),
                orphans: orphans.clone(),
                ..Default::default()
            };
            let err = format!("{:#}", define_new_vm(&spec, &mut libvirt).unwrap_err());
            assert!(err.contains("failed in libvirt"), "{err}");
            for note in &orphans {
                assert!(err.contains(note.as_str()), "failing at {fail_at}: {err}");
            }
        }
        // With nothing left over the error is the cause alone.
        let mut libvirt = FakeLibvirt {
            fail_at: Some(1),
            ..Default::default()
        };
        let err = format!(
            "{:#}",
            define_new_vm(&spec(vec![Disk::Qcow2("/p/t.qcow2")]), &mut libvirt).unwrap_err()
        );
        assert!(!err.contains("stays"), "{err}");
    }

    #[test]
    fn a_failed_cleanup_note_joins_the_cause_and_every_note() {
        let cause = anyhow!("make_tpm failed");
        assert_eq!(
            with_orphans(cause, Vec::new()).to_string(),
            "make_tpm failed"
        );
        let err = with_orphans(
            anyhow!("make_tpm failed"),
            vec!["note one".to_string(), "note two".to_string()],
        );
        assert_eq!(format!("{err:#}"), "make_tpm failed; note one; note two");
    }

    #[test]
    fn a_definition_that_resolved_no_loader_is_refused_and_discarded() {
        let mut libvirt = FakeLibvirt {
            inactive: autoselected(SecureBoot::Off)
                .replace(">/usr/share/OVMF/OVMF_CODE_4M.fd</loader>", "></loader>"),
            ..Default::default()
        };
        let err = format!(
            "{:#}",
            define_new_vm(&hibernating(true), &mut libvirt).unwrap_err()
        );
        assert!(
            err.contains("pin the firmware of VM 't'") && err.contains("loader"),
            "{err}"
        );
        assert_eq!(
            libvirt.calls,
            ["define", "inactive_xml", "undefine", "delete_disks"]
        );
    }

    fn extra_isos(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| format!("/isos/{n}.iso")).collect()
    }

    /// The disks of a definition with the given (device, target, bus) triples.
    fn disks_of(devices: &[(&str, &str, &str)]) -> Vec<DiskInfo> {
        let body: String = devices
            .iter()
            .map(|(device, target, bus)| {
                format!("<disk type='file' device='{device}'><target dev='{target}' bus='{bus}'/></disk>")
            })
            .collect();
        parse_disks(&format!("<domain><devices>{body}</devices></domain>")).unwrap()
    }

    #[test]
    fn five_extra_isos_are_refused_and_four_are_not() {
        assert!(check_extra_isos(&extra_isos(&["a", "b", "c", "d"])).is_ok());
        assert!(check_extra_isos(&[]).is_ok());
        let err = check_extra_isos(&extra_isos(&["a", "b", "c", "d", "e"]))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("extra_isos") && err.contains("at most 4") && err.contains('5'),
            "{err}"
        );
    }

    #[test]
    fn create_writes_installer_driver_and_extras_in_order_and_only_the_first_boots() {
        let extras = [
            PathBuf::from("/isos/x1.iso"),
            PathBuf::from("/isos/x2.iso"),
            PathBuf::from("/isos/x3.iso"),
        ];
        let xml = domain_xml(&spec(create_disks(
            Disk::Qcow2("/pool/t.qcow2"),
            Some(Path::new("/isos/install.iso")),
            Some(Path::new("/isos/drivers.iso")),
            &extras,
        )));
        let disks = parse_disks(&xml).unwrap();
        let layout: Vec<_> = disks
            .iter()
            .map(|d| {
                (
                    d.target.as_str(),
                    d.bus.as_str(),
                    d.device.as_str(),
                    d.file.as_deref().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            layout,
            [
                ("vda", "virtio", "disk", "/pool/t.qcow2"),
                ("sda", "sata", "cdrom", "/isos/install.iso"),
                ("sdb", "sata", "cdrom", "/isos/drivers.iso"),
                ("sdc", "sata", "cdrom", "/isos/x1.iso"),
                ("sdd", "sata", "cdrom", "/isos/x2.iso"),
                ("sde", "sata", "cdrom", "/isos/x3.iso"),
            ]
        );
        // Only the system disk (1) and the installer drive (2) have a boot order; every extra drive is read-only.
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let boots: Vec<_> = doc
            .descendants()
            .filter(|n| n.has_tag_name("disk"))
            .map(|d| {
                let target = child(d, "target").unwrap().attribute("dev").unwrap();
                let order = child(d, "boot").and_then(|b| b.attribute("order"));
                (target, order, child(d, "readonly").is_some())
            })
            .collect();
        assert_eq!(
            boots,
            [
                ("vda", Some("1"), false),
                ("sda", Some("2"), true),
                ("sdb", None, true),
                ("sdc", None, true),
                ("sdd", None, true),
                ("sde", None, true),
            ]
        );
    }

    #[test]
    fn create_without_a_driver_iso_puts_the_extras_right_after_the_installer() {
        let extras = [PathBuf::from("/isos/x1.iso")];
        let xml = domain_xml(&spec(create_disks(
            Disk::Qcow2("/pool/t.qcow2"),
            None,
            None,
            &extras,
        )));
        let targets: Vec<_> = parse_disks(&xml)
            .unwrap()
            .into_iter()
            .map(|d| (d.target, d.file))
            .collect();
        assert_eq!(
            targets,
            [
                ("vda".to_string(), Some("/pool/t.qcow2".to_string())),
                ("sda".to_string(), None),
                ("sdb".to_string(), Some("/isos/x1.iso".to_string())),
            ]
        );
    }

    #[test]
    fn sata_devices_counts_cdroms_and_sata_disks_but_not_virtio_ones() {
        let extras = [
            PathBuf::from("/isos/x1.iso"),
            PathBuf::from("/isos/x2.iso"),
            PathBuf::from("/isos/x3.iso"),
        ];
        let xml = domain_xml(&spec(create_disks(
            Disk::Qcow2("/pool/t.qcow2"),
            None,
            Some(Path::new("/isos/drivers.iso")),
            &extras,
        )));
        // The installer drive, the driver ISO and three extras; the virtio system disk uses no port.
        assert_eq!(sata_devices(&parse_disks(&xml).unwrap()), 5);
        let mixed = disks_of(&[
            ("disk", "vda", "virtio"),
            ("disk", "sda", "sata"),
            ("cdrom", "sdb", "sata"),
            ("disk", "sdc", "usb"),
            ("cdrom", "hda", "ide"),
        ]);
        assert_eq!(sata_devices(&mixed), 2);
    }

    #[test]
    fn six_sata_devices_fit_and_a_seventh_is_refused_by_name() {
        assert!(check_sata_ports("t-x", 6).is_ok());
        let err = check_sata_ports("t-x", 7).unwrap_err().to_string();
        assert!(
            err.contains("t-x") && err.contains('7') && err.contains("SATA") && err.contains('6'),
            "{err}"
        );
    }

    #[test]
    fn set_cdrom_changes_the_named_or_first_cdrom_drive_even_when_running() {
        let disks = disks_of(&[
            ("disk", "vda", "virtio"),
            ("cdrom", "sda", "sata"),
            ("cdrom", "sdb", "sata"),
        ]);
        assert_eq!(
            plan_cdrom("t-x", &disks, true, None).unwrap(),
            CdromPlan::Change(1)
        );
        assert_eq!(
            plan_cdrom("t-x", &disks, true, Some("sdb")).unwrap(),
            CdromPlan::Change(2)
        );
        assert_eq!(
            plan_cdrom("t-x", &disks, false, Some("sda")).unwrap(),
            CdromPlan::Change(1)
        );
    }

    #[test]
    fn set_cdrom_adds_a_drive_at_a_free_sd_target_on_a_shut_off_vm() {
        let disks = disks_of(&[("disk", "vda", "virtio"), ("cdrom", "sda", "sata")]);
        assert_eq!(
            plan_cdrom("t-x", &disks, false, Some("sdc")).unwrap(),
            CdromPlan::Add("sdc".into())
        );
        // Without a CD-ROM drive, no target means the first free one.
        let none = disks_of(&[("disk", "vda", "virtio"), ("disk", "vdb", "virtio")]);
        assert_eq!(
            plan_cdrom("t-x", &none, false, None).unwrap(),
            CdromPlan::Add("sda".into())
        );
        assert_eq!(
            plan_cdrom("t-x", &none, false, Some("sdc")).unwrap(),
            CdromPlan::Add("sdc".into())
        );
    }

    #[test]
    fn set_cdrom_refuses_a_used_target_a_non_sd_name_and_a_running_vm() {
        let disks = disks_of(&[
            ("disk", "vda", "virtio"),
            ("disk", "sda", "sata"),
            ("cdrom", "sdb", "sata"),
        ]);
        // A used target that holds a disk is no CD-ROM drive.
        for used in ["vda", "sda"] {
            let err = plan_cdrom("t-x", &disks, false, Some(used))
                .unwrap_err()
                .to_string();
            assert!(err.contains(used) && err.contains("not a CD-ROM"), "{err}");
        }
        // Only sd<letter> names a new drive.
        for bad in [
            "hdc", "vdc", "sd", "sdc1", "sdAB", "SDC", "sdC", "sd1", "", "sdc'",
        ] {
            let err = plan_cdrom("t-x", &disks, false, Some(bad))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("sd<letter>") || err.contains("sda to sdz"),
                "{bad}: {err}"
            );
        }
        // A running VM keeps refusing to gain a drive, with or without a target.
        for target in [Some("sdc"), None] {
            let none = disks_of(&[("disk", "vda", "virtio")]);
            let err = plan_cdrom("t-x", &none, true, target)
                .unwrap_err()
                .to_string();
            assert!(err.contains("shut it down"), "{err}");
        }
    }

    #[test]
    fn set_cdrom_refuses_a_seventh_sata_device_and_adds_a_sixth() {
        let five: Vec<_> = ["sda", "sdb", "sdc", "sdd", "sde"]
            .iter()
            .map(|t| ("cdrom", *t, "sata"))
            .collect();
        let five = disks_of(&five);
        assert_eq!(
            plan_cdrom("t-x", &five, false, Some("sdf")).unwrap(),
            CdromPlan::Add("sdf".into())
        );
        let six: Vec<_> = ["sda", "sdb", "sdc", "sdd", "sde", "sdf"]
            .iter()
            .map(|t| ("cdrom", *t, "sata"))
            .collect();
        let six = disks_of(&six);
        let err = plan_cdrom("t-x", &six, false, Some("sdg"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("7") && err.contains("SATA"), "{err}");
        // A SATA disk takes a port too.
        let mixed = disks_of(&[
            ("disk", "sda", "sata"),
            ("cdrom", "sdb", "sata"),
            ("cdrom", "sdc", "sata"),
            ("cdrom", "sdd", "sata"),
            ("cdrom", "sde", "sata"),
            ("cdrom", "sdf", "sata"),
        ]);
        assert!(plan_cdrom("t-x", &mixed, false, Some("sdg")).is_err());
        // Changing media in a full VM is no new device.
        assert_eq!(
            plan_cdrom("t-x", &six, false, Some("sdf")).unwrap(),
            CdromPlan::Change(5)
        );
    }

    #[test]
    fn domain_xml_parses_and_escapes() {
        let xml = domain_xml(&DomainSpec {
            windows: true,
            uefi: true,
            tpm: Some("/pool/t.tpm"),
            ..spec(vec![
                Disk::Qcow2("/pool/t.qcow2"),
                Disk::Cdrom(Some(Path::new("/isos/a'b&c.iso"))),
                Disk::Cdrom(None),
            ])
        });
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let disks = parse_disks(&xml).unwrap();
        assert_eq!(disks[0].file.as_deref(), Some("/pool/t.qcow2"));
        assert_eq!(disks[1].file.as_deref(), Some("/isos/a'b&c.iso"));
        let targets: Vec<_> = disks.iter().map(|d| d.target.as_str()).collect();
        assert_eq!(targets, ["vda", "sda", "sdb"]);
        let boots: Vec<_> = doc
            .descendants()
            .filter(|n| n.has_tag_name("boot"))
            .filter_map(|n| n.attribute("order"))
            .collect();
        assert_eq!(boots, ["1", "2"]);
        assert!(doc.descendants().any(|n| n.has_tag_name("tpm")));
        assert!(doc.descendants().any(|n| n.has_tag_name("hyperv")));
        assert_eq!(
            child(doc.root_element(), "os")
                .unwrap()
                .attribute("firmware"),
            Some("efi")
        );
        assert!(child(doc.root_element(), "uuid").is_none());
        assert_eq!(kib_text(&xml, "memory"), Some(2048 * 1024));
        assert_eq!(owner_in_domain_xml(&xml).unwrap(), Some(Owner::default()));
    }

    #[test]
    fn a_tpm_is_a_file_source_in_the_pool_and_only_when_asked_for() {
        let tpm_source = |spec: &DomainSpec<'_>| {
            let xml = domain_xml(spec);
            let doc = roxmltree::Document::parse(&xml).unwrap();
            let tpms: Vec<_> = doc
                .descendants()
                .filter(|n| n.has_tag_name("tpm"))
                .collect();
            assert!(tpms.len() <= 1, "{xml}");
            tpms.first().map(|tpm| {
                let source = doc
                    .descendants()
                    .find(|n| n.has_tag_name("source") && n.parent() == child(*tpm, "backend"))
                    .unwrap_or_else(|| panic!("no file source: {xml}"));
                (
                    tpm.attribute("model").map(String::from),
                    source.attribute("type").map(String::from),
                    source.attribute("path").map(String::from),
                )
            })
        };
        let path = "/var/lib/libvirt/images/agent-vms/t.tpm";
        let disks = || vec![Disk::Qcow2("/var/lib/libvirt/images/agent-vms/t.qcow2")];
        for uefi in [false, true] {
            let with = DomainSpec {
                uefi,
                tpm: Some(path),
                ..spec(disks())
            };
            assert_eq!(
                tpm_source(&with),
                Some((
                    Some("tpm-crb".into()),
                    Some("file".into()),
                    Some(path.into())
                )),
                "uefi {uefi}"
            );
            let without = DomainSpec {
                uefi,
                tpm: None,
                ..spec(disks())
            };
            assert_eq!(tpm_source(&without), None, "uefi {uefi}");
        }
        // The hibernation redefinition keeps the TPM beside the pinned firmware.
        let pinned_spec = DomainSpec {
            uefi: true,
            hibernate: true,
            tpm: Some(path),
            ..spec(disks())
        };
        assert!(domain_xml(&pinned_spec).contains(&format!("path='{path}'")));
    }

    #[test]
    fn the_tpm_state_sits_beside_the_disk_volume_in_the_pool() {
        assert_eq!(
            tpm_path("/var/lib/libvirt/images/agent-vms/t-x.qcow2", "t-x"),
            "/var/lib/libvirt/images/agent-vms/t-x.tpm"
        );
        assert_eq!(tpm_path("/srv/pool/t.qcow2", "t"), "/srv/pool/t.tpm");
        // A name that `check_vm_name` accepts holds no separator, so the path stays in the disk's directory.
        for name in ["a", "a.b", "a_b-c", "..", "x.tpm"] {
            if check_vm_name(name, "n").is_err() {
                continue;
            }
            let path = tpm_path("/srv/pool/d.qcow2", name);
            assert_eq!(
                Path::new(&path).parent(),
                Some(Path::new("/srv/pool")),
                "{name}: {path}"
            );
            assert_eq!(
                Path::new(&path).file_name().unwrap().to_str(),
                Some(format!("{name}.tpm").as_str())
            );
        }
    }

    #[test]
    fn the_tpm_leftover_refusal_names_the_volume_and_the_command_that_removes_it() {
        let err = leftover_tpm_error("qemu:///system", "agent-vms", "t-lv").to_string();
        assert!(
            err.contains("volume 't-lv.tpm' already exists in the disk pool 'agent-vms'"),
            "{err}"
        );
        assert!(
            err.contains("virsh -c qemu:///system vol-delete --pool agent-vms t-lv.tpm"),
            "{err}"
        );
        assert!(err.contains("nothing was created"), "{err}");
        assert!(err.contains("TPM state"), "{err}");
    }

    #[test]
    fn template_domain_xml() {
        let owner = Owner {
            template: Some("debian13".into()),
            generation: Some(2),
            expires: Some(1_794_300_000),
            ..Owner::default()
        };
        let xml = domain_xml(&DomainSpec {
            uuid: Some("8a3f0c55-1d2e-4c6b-9f00-5b6d1e2f3a4b"),
            mac: Some("52:54:00:12:34:56"),
            owner: owner.clone(),
            ..spec(vec![
                Disk::Qcow2("/pool/t-g2.qcow2"),
                Disk::ReadOnlyRaw("/pool/t-g2-seed.img"),
            ])
        });
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let disks = parse_disks(&xml).unwrap();
        assert_eq!(disks.len(), 2);
        assert_eq!(
            (disks[1].target.as_str(), disks[1].file.as_deref()),
            ("vdb", Some("/pool/t-g2-seed.img"))
        );
        let seed = doc
            .descendants()
            .filter(|n| n.has_tag_name("disk"))
            .nth(1)
            .unwrap();
        assert!(child(seed, "readonly").is_some());
        assert_eq!(
            child(seed, "driver").unwrap().attribute("type"),
            Some("raw")
        );
        assert!(child(seed, "boot").is_none());
        assert_eq!(
            child(doc.root_element(), "uuid").unwrap().text(),
            Some("8a3f0c55-1d2e-4c6b-9f00-5b6d1e2f3a4b")
        );
        assert_eq!(parse_nics(&xml).unwrap()[0].mac, "52:54:00:12:34:56");
        assert!(
            child(doc.root_element(), "os")
                .unwrap()
                .attribute("firmware")
                .is_none()
        );
        assert_eq!(owner_in_domain_xml(&xml).unwrap(), Some(owner));
    }

    #[test]
    fn owner_element_round_trips() {
        let owner = Owner {
            template: Some("a'b".into()),
            generation: Some(7),
            expires: Some(42),
            secure_boot: Some(SecureBoot::Setup),
            firmware_code: Some("/o/it's \"CODE\" <4M>&.fd".into()),
            firmware_sha256: Some("ab".repeat(32)),
            capture_id: Some("c-1_x".into()),
            capturing: Some(capture_mark().encode()),
        };
        assert_eq!(Owner::from_element(&owner.element()).unwrap(), owner);
        assert_eq!(
            Owner::from_element(&Owner::default().element()).unwrap(),
            Owner::default()
        );
        let garbled =
            format!("<o xmlns='{OWNER_NS}' generation='x' expires='-1' secure_boot='maybe'/>");
        assert_eq!(Owner::from_element(&garbled).unwrap(), Owner::default());
    }

    #[test]
    fn domains_without_our_owner_element_are_not_owned() {
        let plain = "<domain><name>x</name></domain>";
        assert_eq!(owner_in_domain_xml(plain).unwrap(), None);
        let other = "<domain><name>x</name><metadata>\
                     <o:owner xmlns:o='http://example.com/owner/1' template='debian13'/>\
                     </metadata></domain>";
        assert_eq!(owner_in_domain_xml(other).unwrap(), None);
        let renamed =
            format!("<domain><metadata><v:creator xmlns:v='{OWNER_NS}'/></metadata></domain>");
        assert_eq!(owner_in_domain_xml(&renamed).unwrap(), None);
    }

    #[test]
    fn overlay_xml_names_backing_file() {
        let xml = overlay_xml(
            "t-g1.qcow2",
            10 << 30,
            "/pool/tpl&.qcow2",
            DiskFormat::Qcow2,
        );
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let backing = doc
            .descendants()
            .find(|n| n.has_tag_name("backingStore"))
            .unwrap();
        assert_eq!(
            child(backing, "path").unwrap().text(),
            Some("/pool/tpl&.qcow2")
        );
        assert_eq!(
            child(backing, "format").unwrap().attribute("type"),
            Some("qcow2")
        );
        assert_eq!(
            child(doc.root_element(), "capacity").unwrap().text(),
            Some("10737418240")
        );
    }

    #[test]
    fn an_overlay_of_a_raw_template_names_the_raw_format_for_its_backing_file_only() {
        let xml = overlay_xml("t-g1.qcow2", 10 << 30, "/pool/tpl.img", DiskFormat::Raw);
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let backing = doc
            .descendants()
            .find(|n| n.has_tag_name("backingStore"))
            .unwrap();
        assert_eq!(
            child(backing, "format").unwrap().attribute("type"),
            Some("raw")
        );
        // The overlay itself stays qcow2.
        let target = child(doc.root_element(), "target").unwrap();
        assert_eq!(
            child(target, "format").unwrap().attribute("type"),
            Some("qcow2")
        );
    }

    #[test]
    fn a_vm_without_a_seed_has_the_overlay_as_its_only_disk() {
        let with = template_disks(
            "/pool/t-g1.qcow2",
            Some("/pool/t-g1-seed.img"),
            DiskBus::Virtio,
        );
        let without = template_disks("/pool/t-g1.qcow2", None, DiskBus::Virtio);
        let xml = |disks| domain_xml(&spec(disks));
        let found: Vec<_> = parse_disks(&xml(with))
            .unwrap()
            .iter()
            .map(|d| (d.target.clone(), d.source()))
            .collect();
        assert_eq!(
            found,
            [
                ("vda".to_string(), "/pool/t-g1.qcow2".to_string()),
                ("vdb".to_string(), "/pool/t-g1-seed.img".to_string())
            ]
        );
        let found: Vec<_> = parse_disks(&xml(without))
            .unwrap()
            .iter()
            .map(|d| (d.target.clone(), d.source()))
            .collect();
        assert_eq!(found, [("vda".to_string(), "/pool/t-g1.qcow2".to_string())]);
    }

    #[test]
    fn a_reset_changes_between_a_seeded_and_a_seedless_vm_and_removes_the_old_disks() {
        let seeded = template_vm_xml();
        // Seed left off by the template: the old seed disk goes with the other old disks.
        let (new, removed) = replace_disks(
            &seeded,
            &template_disks("/pool/t-g2.qcow2", None, DiskBus::Virtio),
        )
        .unwrap();
        assert_eq!(removed.len(), 3);
        assert!(removed.iter().any(|d| d.source() == "/pool/t-g1-seed.img"));
        let now: Vec<_> = parse_disks(&new)
            .unwrap()
            .iter()
            .map(|d| (d.device.clone(), d.source()))
            .collect();
        assert_eq!(
            now,
            [
                ("disk".to_string(), "/pool/t-g2.qcow2".to_string()),
                ("cdrom".to_string(), "(empty)".to_string())
            ]
        );
        // And back: the seedless VM gains a seed disk, and only its overlay is removed.
        let (again, removed) = replace_disks(
            &new,
            &template_disks(
                "/pool/t-g3.qcow2",
                Some("/pool/t-g3-seed.img"),
                DiskBus::Virtio,
            ),
        )
        .unwrap();
        let removed: Vec<_> = removed.iter().map(|d| d.source()).collect();
        assert_eq!(removed, ["/pool/t-g2.qcow2"]);
        assert_eq!(parse_disks(&again).unwrap().len(), 3);
    }

    #[test]
    fn nested_backing_store_is_not_a_disk_source() {
        // A running overlay VM's live XML names its template inside <backingStore>; only the direct source counts.
        let xml = "<domain><devices><disk type='file' device='disk'>\
                   <source file='/pool/t-g1.qcow2'/>\
                   <backingStore type='file'><format type='qcow2'/><source file='/pool/tpl.qcow2'/></backingStore>\
                   <target dev='vda' bus='virtio'/></disk></devices></domain>";
        let disks = parse_disks(xml).unwrap();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].file.as_deref(), Some("/pool/t-g1.qcow2"));
    }

    #[test]
    fn template_in_use_by_path_or_pool_volume() {
        let by_path = "<domain><devices><disk type='file' device='disk'>\
                       <source file='/pool/tpl.qcow2'/><target dev='vda'/></disk></devices></domain>";
        let by_volume = "<domain><devices><disk type='volume' device='disk'>\
                         <source pool='agent-vms' volume='tpl.qcow2'/><target dev='vda'/></disk></devices></domain>";
        let other_pool = "<domain><devices><disk type='volume' device='disk'>\
                          <source pool='elsewhere' volume='tpl.qcow2'/><target dev='vda'/></disk></devices></domain>";
        let uses = |xml: &str| {
            uses_volume(
                &parse_disks(xml).unwrap(),
                "/pool/tpl.qcow2",
                "agent-vms",
                "tpl.qcow2",
            )
        };
        assert!(uses(by_path));
        assert!(uses(by_volume));
        assert!(!uses(other_pool));
        let overlay = "<domain><devices><disk type='file' device='disk'><source file='/pool/t-g1.qcow2'/>\
                       <backingStore type='file'><source file='/pool/tpl.qcow2'/></backingStore>\
                       <target dev='vda'/></disk></devices></domain>";
        assert!(!uses(overlay));
    }

    #[test]
    fn sweep_acts_only_on_owned_expired_vms() {
        let owned = |expires| Owner {
            template: Some("debian13".into()),
            generation: Some(1),
            expires,
            ..Owner::default()
        };
        // expire() re-reads the owner just before acting, so these are the states it can find.
        assert!(should_expire(Some(&owned(Some(100))), 100));
        assert!(
            !should_expire(None, u64::MAX),
            "a VM this server did not make"
        );
        assert!(
            !should_expire(Some(&owned(None)), u64::MAX),
            "a VM without an expiry"
        );
        assert!(
            !should_expire(Some(&owned(Some(1000))), 100),
            "a VM recreated with a later expiry"
        );
    }

    #[test]
    fn expiry_with_a_failed_volume_deletion_keeps_the_vm() {
        let outcomes = [
            ("/pool/t-g1.qcow2".to_string(), DiskDeletion::Deleted),
            (
                "/pool/t-vdc.qcow2".to_string(),
                DiskDeletion::Failed("Permission denied".into()),
            ),
        ];
        let err = expiry_report("t", "u-1", &outcomes, &KeptOutside::default())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("/pool/t-vdc.qcow2: Permission denied"),
            "{err}"
        );
        assert!(
            err.contains("is kept so the next sweep retries it"),
            "{err}"
        );
    }

    fn disk_at(file: &str) -> DiskInfo {
        DiskInfo {
            device: "disk".into(),
            target: String::new(),
            bus: String::new(),
            file: Some(file.into()),
            pool: None,
            volume: None,
            range: 0..0,
        }
    }

    #[test]
    fn expiry_deletes_the_boot_disk_last_and_stops_at_a_failure() {
        let disks = [
            disk_at("/pool/t-g1.qcow2"),
            disk_at("/pool/t-g1-seed.img"),
            disk_at("/pool/t-vdc.qcow2"),
        ];
        let mut tried = Vec::new();
        let outcomes = delete_disks_boot_last(&disks, |d| {
            tried.push(d.source());
            DiskDeletion::Deleted
        });
        assert_eq!(
            tried,
            [
                "/pool/t-vdc.qcow2",
                "/pool/t-g1-seed.img",
                "/pool/t-g1.qcow2"
            ]
        );
        assert_eq!(outcomes.len(), 3);

        let mut tried = Vec::new();
        let outcomes = delete_disks_boot_last(&disks, |d| {
            tried.push(d.source());
            DiskDeletion::Failed("Operation not permitted".into())
        });
        assert_eq!(
            tried,
            ["/pool/t-vdc.qcow2"],
            "the seed and the boot disk stay"
        );
        assert!(expiry_report("t", "u-1", &outcomes, &KeptOutside::default()).is_err());
    }

    #[test]
    fn expiry_report_names_deleted_and_outside_disks() {
        let outcomes = [
            ("/pool/t-g1.qcow2".to_string(), DiskDeletion::Deleted),
            ("/home/u/extra.img".to_string(), DiskDeletion::NotInPool),
        ];
        let msg = expiry_report("t", "u-1", &outcomes, &KeptOutside::default()).unwrap();
        assert!(msg.starts_with("expired VM 't' (u-1) deleted; deleted disk /pool/t-g1.qcow2"));
        assert!(msg.contains("disk /home/u/extra.img is not a volume in manage.disk_pool"));
        assert!(msg.ends_with("so it was not deleted"));
    }

    #[test]
    fn expiry_report_names_tpm_state_kept_outside_the_pool() {
        let outside = KeptOutside {
            tpm: vec!["/home/u/other.tpm".to_string()],
            nvram: None,
        };
        let msg = expiry_report("t", "u-1", &[], &outside).unwrap();
        assert!(msg.contains("/home/u/other.tpm"), "{msg}");
        assert!(msg.contains("TPM state"), "{msg}");
        assert!(
            msg.contains("not this VM's own file in manage.disk_pool"),
            "{msg}"
        );
        let none = expiry_report("t", "u-1", &[], &KeptOutside::default()).unwrap();
        assert!(!none.contains("TPM"), "{none}");
    }

    #[test]
    fn state_outside_the_pool_is_kept_by_the_undefine_flags() {
        let (del_tpm, keep_tpm) = (
            sys::VIR_DOMAIN_UNDEFINE_TPM,
            sys::VIR_DOMAIN_UNDEFINE_KEEP_TPM,
        );
        let (del_nvram, keep_nvram) = (
            sys::VIR_DOMAIN_UNDEFINE_NVRAM,
            sys::VIR_DOMAIN_UNDEFINE_KEEP_NVRAM,
        );
        // Nothing outside the pool: today's flags, which delete the pool files.
        assert_eq!(KeptOutside::default().undefine_flags(), UNDEFINE_FLAGS);
        assert_ne!(UNDEFINE_FLAGS & del_tpm, 0);
        assert_ne!(UNDEFINE_FLAGS & del_nvram, 0);
        assert_eq!(UNDEFINE_FLAGS & (keep_tpm | keep_nvram), 0);
        // TPM state outside the pool: libvirt keeps it, and every other cleanup stays.
        let tpm = KeptOutside {
            tpm: vec!["/home/u/x.tpm".to_string()],
            nvram: None,
        }
        .undefine_flags();
        assert_eq!(tpm, (UNDEFINE_FLAGS & !del_tpm) | keep_tpm);
        // A variables file outside the pool: libvirt keeps it, and every other cleanup stays.
        let nvram = KeptOutside {
            tpm: vec![],
            nvram: Some("/var/lib/libvirt/qemu/nvram/v_VARS.fd".to_string()),
        }
        .undefine_flags();
        assert_eq!(nvram, (UNDEFINE_FLAGS & !del_nvram) | keep_nvram);
        // Both outside: both kept.
        let both = KeptOutside {
            tpm: vec!["/home/u/x.tpm".to_string()],
            nvram: Some("/elsewhere/v.vars".to_string()),
        }
        .undefine_flags();
        assert_eq!(
            both,
            (UNDEFINE_FLAGS & !del_tpm & !del_nvram) | keep_tpm | keep_nvram
        );
    }

    #[test]
    fn state_files_in_the_pool_that_are_not_the_vms_own_are_kept_by_the_undefine_flags() {
        // The refusal: a definition that names another VM's file, or a name built like a template volume's, in the
        // pool directory gives the KEEP flags, so libvirt deletes neither. The VM's own files are deleted as before.
        let pool = Path::new("/pool");
        let definition = |nvram: &str, tpm: &str| {
            format!(
                "<domain><name>t-a</name><os firmware='efi'><nvram>{nvram}</nvram></os><devices>\
                 <tpm model='tpm-crb'><backend type='emulator' version='2.0'>\
                 <source type='file' path='{tpm}'/></backend></tpm></devices></domain>"
            )
        };
        let flags = |nvram: &str, tpm: &str| {
            KeptOutside::of(&definition(nvram, tpm), Some(pool), "t-a")
                .unwrap()
                .undefine_flags()
        };
        assert_eq!(flags("/pool/t-a.vars", "/pool/t-a.tpm"), UNDEFINE_FLAGS);
        let keep_nvram = (UNDEFINE_FLAGS & !sys::VIR_DOMAIN_UNDEFINE_NVRAM)
            | sys::VIR_DOMAIN_UNDEFINE_KEEP_NVRAM;
        let keep_tpm =
            (UNDEFINE_FLAGS & !sys::VIR_DOMAIN_UNDEFINE_TPM) | sys::VIR_DOMAIN_UNDEFINE_KEEP_TPM;
        assert_eq!(flags("/pool/other.vars", "/pool/t-a.tpm"), keep_nvram);
        assert_eq!(flags("/pool/t-a.vars", "/pool/tpl@x.tpm"), keep_tpm);
        let keep_both =
            (UNDEFINE_FLAGS & !sys::VIR_DOMAIN_UNDEFINE_NVRAM & !sys::VIR_DOMAIN_UNDEFINE_TPM)
                | sys::VIR_DOMAIN_UNDEFINE_KEEP_NVRAM
                | sys::VIR_DOMAIN_UNDEFINE_KEEP_TPM;
        assert_eq!(flags("/pool/tpl@x.vars", "/pool/other.tpm"), keep_both);
    }

    #[test]
    fn snapshot_create_copies_state_only_for_a_shut_off_vm_the_server_created() {
        // The refusal: a VM without an owner element is shut off with a pool set, and its snapshot copies no state,
        // because a revert restores none for it and the copy would run without the management lock.
        assert!(saves_state(true, true, true));
        assert!(!saves_state(false, true, true));
        assert!(!saves_state(true, false, true));
        assert!(!saves_state(true, true, false));
        assert!(NOT_OWNED_UNSAVED.contains("did not create the VM"));
        assert!(NOT_OWNED_UNSAVED.contains("only for a VM it created"));
        // The owner is told by the management lock's guard, which `revert` reads the same way: only a VM with an
        // owner element has one.
        let (code, _) = include_str!("manage.rs")
            .split_once("#[cfg(test)]\nmod tests {")
            .expect("the tests module follows the code");
        let body: Vec<&str> = lines_by_function(code)
            .into_iter()
            .filter(|(name, _)| name == "snapshot_create")
            .map(|(_, line)| line)
            .collect();
        assert!(
            body.iter()
                .any(|l| l.contains("let owned = changing.guard.is_some();"))
        );
        assert!(body.iter().any(|l| l.contains("saves_state(owned,")));
    }

    #[test]
    fn a_kept_note_lists_every_path_and_is_empty_without_any() {
        assert_eq!(KeptOutside::default().note(), "");
        let note = KeptOutside {
            tpm: vec!["/a/x.tpm".to_string(), "/b/y.tpm".to_string()],
            nvram: Some("/c/v_VARS.fd".to_string()),
        }
        .note();
        assert!(note.starts_with("; "), "{note}");
        assert!(
            note.contains(
                "; left TPM state in place, because it is not this VM's own file in manage.disk_pool: /a/x.tpm, /b/y.tpm"
            ),
            "{note}"
        );
        assert!(
            note.contains(
                "; left UEFI variables in place, because they are not this VM's own file in manage.disk_pool: /c/v_VARS.fd"
            ),
            "{note}"
        );
        // The text no longer says where the file is: a kept file can lie in the pool.
        assert!(!note.contains("outside"), "{note}");
    }

    #[test]
    fn lifetime_is_capped() {
        let m = Manage {
            max_lifetime_minutes: 60,
            ..Manage::default()
        };
        assert_eq!(expiry(&m, None, 1000).unwrap(), None);
        assert_eq!(expiry(&m, Some(1), 1000).unwrap(), Some(1060));
        assert_eq!(expiry(&m, Some(60), 1000).unwrap(), Some(4600));
        for bad in [0, 61, u32::MAX] {
            assert!(expiry(&m, Some(bad), 1000).is_err(), "{bad}");
        }
    }

    #[test]
    fn generation_volume_names() {
        assert_eq!(
            generation_volumes("t-vm1", 3),
            ("t-vm1-g3.qcow2".into(), "t-vm1-g3-seed.img".into())
        );
    }

    #[test]
    fn volume_format_reads_target() {
        let xml = "<volume><name>v</name><target><path>/p/v</path><format type='qcow2'/></target></volume>";
        assert_eq!(volume_format(xml).unwrap(), "qcow2");
        assert_eq!(
            volume_format("<volume><name>v</name></volume>").unwrap(),
            "unknown"
        );
    }

    /// A domain as libvirt returns it for a VM made from a template, after an agent attached a disk.
    fn template_vm_xml() -> String {
        let mut xml = domain_xml(&DomainSpec {
            uuid: Some("8a3f0c55-1d2e-4c6b-9f00-5b6d1e2f3a4b"),
            mac: Some("52:54:00:12:34:56"),
            owner: Owner {
                template: Some("debian13".into()),
                generation: Some(1),
                expires: Some(99),
                ..Owner::default()
            },
            ..spec(vec![
                Disk::Qcow2("/pool/t-g1.qcow2"),
                Disk::ReadOnlyRaw("/pool/t-g1-seed.img"),
                Disk::Cdrom(None),
            ])
        });
        let extra = "<disk type='file' device='disk'><source file='/pool/t-vdc.qcow2'/>\
                     <target dev='vdc' bus='virtio'/></disk>";
        xml = xml.replacen(
            "<controller type='usb'",
            &format!("{extra}<controller type='usb'"),
            1,
        );
        xml
    }

    #[test]
    fn reset_replaces_every_disk_and_keeps_the_rest() {
        let old = template_vm_xml();
        let (new, removed) = replace_disks(
            &old,
            &[
                Disk::Qcow2("/pool/t-g2.qcow2"),
                Disk::ReadOnlyRaw("/pool/t-g2-seed.img"),
            ],
        )
        .unwrap();
        let removed: Vec<_> = removed.iter().map(|d| d.source()).collect();
        assert_eq!(
            removed,
            [
                "/pool/t-g1.qcow2",
                "/pool/t-g1-seed.img",
                "/pool/t-vdc.qcow2"
            ]
        );
        let disks = parse_disks(&new).unwrap();
        let now: Vec<_> = disks
            .iter()
            .map(|d| (d.device.as_str(), d.source()))
            .collect();
        assert_eq!(
            now,
            [
                ("disk", "/pool/t-g2.qcow2".to_string()),
                ("disk", "/pool/t-g2-seed.img".to_string()),
                ("cdrom", "(empty)".to_string()),
            ]
        );
        assert_eq!(parse_nics(&new).unwrap()[0].mac, "52:54:00:12:34:56");
        let doc = roxmltree::Document::parse(&new).unwrap();
        assert_eq!(
            child(doc.root_element(), "uuid").unwrap().text(),
            Some("8a3f0c55-1d2e-4c6b-9f00-5b6d1e2f3a4b")
        );
        assert_eq!(kib_text(&new, "memory"), Some(2048 * 1024));
    }

    #[test]
    fn reset_rewrites_owner_attributes_only_where_present() {
        let next = Owner {
            template: Some("debian13".into()),
            generation: Some(2),
            expires: Some(99),
            ..Owner::default()
        };
        let new = replace_owner(&template_vm_xml(), &next).unwrap();
        assert_eq!(owner_in_domain_xml(&new).unwrap(), Some(next.clone()));
        // A VM without our owner element never gains one.
        let plain = "<domain><name>x</name><metadata><o:owner xmlns:o='http://example.com/o'/></metadata></domain>";
        assert!(replace_owner(plain, &next).is_err());
        assert!(replace_owner("<domain><name>x</name></domain>", &next).is_err());
    }

    #[test]
    fn a_reset_keeps_the_firmware_record_of_the_persistent_definition() {
        // A running VM's live element lacks the record that `record_firmware` wrote to the persistent one.
        let live = Owner {
            template: Some("debian13".into()),
            generation: Some(1),
            expires: Some(99),
            secure_boot: Some(SecureBoot::On),
            ..Owner::default()
        };
        let persistent = Owner {
            firmware_code: Some("/o/CODE.fd".into()),
            firmware_sha256: Some("ab".repeat(32)),
            ..live.clone()
        };
        assert!(!live.has_firmware_record());
        let xml = replace_owner(&template_vm_xml(), &persistent).unwrap();
        let next = reset_owner(&xml, 2).unwrap();
        assert_eq!(
            next,
            Owner {
                generation: Some(2),
                ..persistent
            }
        );
    }

    #[test]
    fn a_missing_firmware_attribute_reads_as_absent() {
        let only_code = format!("<o xmlns='{OWNER_NS}' firmware_code='/o/CODE.fd'/>");
        let owner = Owner::from_element(&only_code).unwrap();
        assert_eq!(owner.firmware_code.as_deref(), Some("/o/CODE.fd"));
        assert_eq!(owner.firmware_sha256, None);
        assert!(owner.has_firmware_record());
        assert!(!Owner::default().has_firmware_record());
        // An owner element from before this change reads with no record and no mode.
        let old = format!("<o xmlns='{OWNER_NS}' template='debian13' generation='3'/>");
        let owner = Owner::from_element(&old).unwrap();
        assert_eq!((owner.secure_boot, owner.firmware_code), (None, None));
    }

    #[test]
    fn a_new_vm_records_the_secure_boot_mode_it_was_asked_for_when_it_is_uefi() {
        for mode in [SecureBoot::Off, SecureBoot::Setup, SecureBoot::On] {
            let owner = Owner::for_new_vm(true, mode);
            assert_eq!(owner.secure_boot, Some(mode), "{mode:?}");
            let xml = domain_xml(&DomainSpec {
                uefi: true,
                secure_boot: mode,
                owner,
                ..spec(vec![Disk::Qcow2("/p/t.qcow2")])
            });
            let recorded = owner_in_domain_xml(&xml).unwrap().unwrap();
            assert_eq!(recorded.secure_boot, Some(mode), "{mode:?}");
            // The firmware record waits for the first start.
            assert!(!recorded.has_firmware_record());
        }
        assert_eq!(Owner::for_new_vm(false, SecureBoot::On), Owner::default());
    }

    #[test]
    fn a_recorded_mode_settles_what_a_pinned_loader_cannot_tell() {
        let state = |loader_secure: &str, template: &str, recorded| {
            let xml = format!(
                "<domain><os><loader secure='{loader_secure}' type='pflash'>/o/CODE.fd</loader>\
                 <nvram template='{template}'>/v.vars</nvram></os></domain>"
            );
            let doc = roxmltree::Document::parse(&xml).unwrap();
            secure_boot_state(child(doc.root_element(), "os").unwrap(), recorded)
        };
        // The file name still answers for a VM made before the mode was recorded.
        assert_eq!(state("yes", "/o/VARS.fd", None), Some(SecureBoot::Setup));
        assert_eq!(state("yes", "/o/VARS.ms.fd", None), Some(SecureBoot::On));
        // The record wins over a template whose name says otherwise, in both directions.
        assert_eq!(
            state("yes", "/o/custom-vars.bin", Some(SecureBoot::Setup)),
            Some(SecureBoot::Setup)
        );
        assert_eq!(
            state("yes", "/o/VARS.fd", Some(SecureBoot::On)),
            Some(SecureBoot::On)
        );
        assert_eq!(
            state("yes", "/o/VARS.ms.fd", Some(SecureBoot::Setup)),
            Some(SecureBoot::Setup)
        );
        // A loader that says Secure Boot is off stays off: the record only separates setup from on.
        assert_eq!(
            state("no", "/o/VARS.fd", Some(SecureBoot::On)),
            Some(SecureBoot::Off)
        );
        // `describe_vm` reports the recorded mode through both of its fields.
        let xml = "<domain><os><loader secure='yes' type='pflash'>/o/C.fd</loader>\
                   <nvram template='/o/custom.bin'>/v.vars</nvram></os></domain>";
        let doc = roxmltree::Document::parse(xml).unwrap();
        let os = child(doc.root_element(), "os");
        assert_eq!(
            secure_boot_fields(true, os, Some(SecureBoot::Setup)),
            (Some(false), Some("setup"))
        );
    }

    #[test]
    fn recording_the_firmware_keeps_every_other_owner_attribute_and_the_rest_of_the_definition() {
        let before = Owner {
            template: Some("debian13".into()),
            generation: Some(2),
            expires: Some(99),
            secure_boot: Some(SecureBoot::Setup),
            ..Owner::default()
        };
        let xml = replace_owner(&template_vm_xml(), &before).unwrap();
        let new = with_firmware_record(&xml, "/o/CODE.fd", &"cd".repeat(32)).unwrap();
        let after = owner_in_domain_xml(&new).unwrap().unwrap();
        assert_eq!(
            after,
            Owner {
                firmware_code: Some("/o/CODE.fd".into()),
                firmware_sha256: Some("cd".repeat(32)),
                ..before
            }
        );
        let old_owner = xml.find("<vmm:owner").unwrap();
        assert_eq!(&xml[..old_owner], &new[..old_owner]);
        // The suffix after the element is unchanged too.
        let (old_end, new_end) = (
            old_owner + xml[old_owner..].find("/>").unwrap() + 2,
            old_owner + new[old_owner..].find("/>").unwrap() + 2,
        );
        assert_ne!(&xml[old_owner..old_end], &new[old_owner..new_end]);
        assert_eq!(&xml[old_end..], &new[new_end..]);
    }

    #[test]
    fn the_firmware_record_never_gives_a_vm_an_owner_element() {
        // The guardrail: only the create tools set the owner element, so a record written to a definition without
        // one fails, and never claims the VM.
        let record = |xml: &str| with_firmware_record(xml, "/o/CODE.fd", &"ab".repeat(32));
        assert!(record("<domain><name>x</name></domain>").is_err());
        assert!(record("<domain><name>x</name><metadata/></domain>").is_err());
        let foreign = "<domain><name>x</name><metadata>\
                       <o:owner xmlns:o='http://example.com/o'/></metadata></domain>";
        let err = record(foreign).unwrap_err().to_string();
        assert!(err.contains("no owner element"), "{err}");
    }

    #[test]
    fn a_firmware_record_is_written_once() {
        let owner = Owner {
            firmware_code: Some("/o/CODE.fd".into()),
            firmware_sha256: Some("ab".repeat(32)),
            ..Owner::default()
        };
        let xml = replace_owner(&template_vm_xml(), &owner).unwrap();
        assert!(with_firmware_record(&xml, "/o/OTHER.fd", &"cd".repeat(32)).is_err());
    }

    #[test]
    fn new_uuids_differ() {
        let (a, b) = (new_uuid(), new_uuid());
        assert_ne!(a, b);
        assert_eq!(a.len(), 36);
    }

    fn capture_mark() -> Mark {
        Mark {
            template: "t-base".into(),
            capture_id: "0b9f6c2e".into(),
            started: 1_000_000,
            uid: 1000,
            lock_path: capture::lock_path(Some("/home/me".into()), "t-base").unwrap(),
        }
    }

    /// A probe of the process "uid 1000, HOME /home/me" whose capture locks are all held, or all free.
    struct FakeProbe {
        uid: u32,
        held: bool,
    }

    impl LockProbe for FakeProbe {
        fn uid(&self) -> u32 {
            self.uid
        }
        fn lock_path(&self, template: &str) -> Option<PathBuf> {
            capture::lock_path(Some("/home/me".into()), template)
        }
        fn held(&self, _path: &Path) -> Result<bool> {
            Ok(self.held)
        }
    }

    const CAPTURE_HELD: FakeProbe = FakeProbe {
        uid: 1000,
        held: true,
    };
    const CAPTURE_FREE: FakeProbe = FakeProbe {
        uid: 1000,
        held: false,
    };

    impl FileLock {
        fn new(name: &str) -> Self {
            Self::at(lock_test_dir(name).join("manage.lock"))
        }

        fn remove(self) {
            std::fs::remove_dir_all(self.path.parent().unwrap()).unwrap();
        }
    }

    /// A VM whose persistent owner element is `owner`, counting the times a mark was cleared.
    struct FakeVm {
        owner: std::cell::RefCell<Option<Owner>>,
        cleared: std::cell::Cell<u32>,
        /// The unfinished reverts the pool shows, or the reason it cannot be read.
        journals: std::cell::RefCell<std::result::Result<Vec<snapshot_revert::Unfinished>, String>>,
    }

    impl FakeVm {
        fn marked(mark: &Mark) -> Self {
            Self::with(Some(Owner {
                capturing: Some(mark.encode()),
                ..Owner::default()
            }))
        }

        fn with(owner: Option<Owner>) -> Self {
            Self {
                owner: owner.into(),
                cleared: 0.into(),
                journals: Ok(Vec::new()).into(),
            }
        }

        /// The VM with a journal of a revert to `snapshot` in the pool.
        fn with_journal(self, snapshot: &str) -> Self {
            *self.journals.borrow_mut() = Ok(vec![snapshot_revert::Unfinished {
                snapshot: snapshot.into(),
                volumes: vec![format!("t-a@@revert@{snapshot}.vars")],
            }]);
            self
        }
    }

    impl CaptureSubject for FakeVm {
        fn name(&self) -> String {
            "t-a".into()
        }
        fn persistent_owner(&self) -> Result<Option<Owner>> {
            Ok(self.owner.borrow().clone())
        }
        fn unfinished_reverts(&self) -> Result<Vec<snapshot_revert::Unfinished>> {
            self.journals.borrow().clone().map_err(|e| anyhow!("{e}"))
        }
        fn clear_mark(&self) -> Result<()> {
            self.cleared.set(self.cleared.get() + 1);
            if let Some(owner) = self.owner.borrow_mut().as_mut() {
                owner.capturing = None;
            }
            Ok(())
        }
    }

    const NOW: u64 = 1_000_100;

    #[test]
    fn a_live_mark_is_refused_naming_the_template_and_the_lock_is_let_go() {
        let (vm, locker) = (FakeVm::marked(&capture_mark()), FileLock::new("live"));
        for checks in [Checks::Mark, Checks::MarkAndJournal] {
            let refused = lock_checked(&locker, &vm, checks, StaleMark::Clear, NOW, &CAPTURE_HELD)
                .unwrap_err();
            let captured = refused
                .downcast_ref::<Captured>()
                .expect("a Captured refusal");
            assert_eq!(captured.template, "t-base");
            assert!(refused.to_string().contains("'t-base'"), "{refused}");
            // The refusal returns no guard, so the next call can take the lock at once.
            drop(locker.acquire().unwrap());
        }
        assert_eq!(vm.cleared.get(), 0);
        locker.remove();
    }

    #[test]
    fn a_stale_mark_goes_on_and_is_cleared() {
        let (vm, locker) = (FakeVm::marked(&capture_mark()), FileLock::new("stale"));
        let guard = lock_checked(
            &locker,
            &vm,
            Checks::Mark,
            StaleMark::Clear,
            NOW,
            &CAPTURE_FREE,
        )
        .unwrap();
        assert!(guard.is_some());
        assert_eq!(vm.cleared.get(), 1);
        assert_eq!(vm.owner.borrow().as_ref().unwrap().capturing, None);
        // The lock is the caller's, held until it drops the guard.
        assert!(locker.acquire().is_err());
        drop(guard);
        drop(locker.acquire().unwrap());
        locker.remove();
    }

    #[test]
    fn a_stale_mark_is_left_in_the_definition_when_the_call_may_not_rewrite_it() {
        let (vm, locker) = (FakeVm::marked(&capture_mark()), FileLock::new("ignore"));
        let guard = lock_checked(
            &locker,
            &vm,
            Checks::Mark,
            StaleMark::Ignore,
            NOW,
            &CAPTURE_FREE,
        )
        .unwrap();
        // The call goes on as with no mark, under the lock, and nothing is redefined.
        assert!(guard.is_some());
        assert_eq!(vm.cleared.get(), 0);
        assert!(vm.owner.borrow().as_ref().unwrap().capturing.is_some());
        drop(guard);
        // A live mark still refuses the call.
        let refused = lock_checked(
            &locker,
            &vm,
            Checks::Mark,
            StaleMark::Ignore,
            NOW,
            &CAPTURE_HELD,
        );
        assert!(refused.unwrap_err().downcast_ref::<Captured>().is_some());
        locker.remove();
    }

    #[test]
    fn a_mark_of_another_process_is_live_for_24_hours_whatever_its_lock_says() {
        let locker = FileLock::new("foreign");
        let other = FakeProbe {
            uid: 1001,
            held: false,
        };
        let young = FakeVm::marked(&capture_mark());
        let refused = lock_checked(
            &locker,
            &young,
            Checks::Mark,
            StaleMark::Clear,
            1_000_000 + 23 * 3600,
            &other,
        );
        assert!(refused.unwrap_err().downcast_ref::<Captured>().is_some());
        assert_eq!(young.cleared.get(), 0);

        let old = FakeVm::marked(&capture_mark());
        lock_checked(
            &locker,
            &old,
            Checks::Mark,
            StaleMark::Clear,
            1_000_000 + 25 * 3600,
            &other,
        )
        .unwrap();
        assert_eq!(old.cleared.get(), 1);
        locker.remove();
    }

    #[test]
    fn no_mark_goes_on_and_clears_nothing() {
        let (vm, locker) = (
            FakeVm::with(Some(Owner::default())),
            FileLock::new("nomark"),
        );
        let guard = lock_checked(
            &locker,
            &vm,
            Checks::MarkAndJournal,
            StaleMark::Clear,
            NOW,
            &CAPTURE_HELD,
        )
        .unwrap();
        // A VM with an owner element takes the lock whether or not it carries a mark.
        assert!(guard.is_some());
        assert!(locker.acquire().is_err());
        drop(guard);
        assert_eq!(vm.cleared.get(), 0);
        locker.remove();
    }

    #[test]
    fn a_journal_refuses_a_call_that_changes_the_vm_naming_the_snapshot_and_lets_go_of_the_lock() {
        let (vm, locker) = (
            FakeVm::with(Some(Owner::default())).with_journal("s1"),
            FileLock::new("journal"),
        );
        let refused = lock_checked(
            &locker,
            &vm,
            Checks::MarkAndJournal,
            StaleMark::Clear,
            NOW,
            &CAPTURE_HELD,
        )
        .unwrap_err()
        .to_string();
        assert!(
            refused.contains("'s1'") && refused.contains("'t-a'"),
            "{refused}"
        );
        assert!(refused.contains("abandon: true"), "{refused}");
        // The refusal returns no guard, so the next call can take the lock at once.
        drop(locker.acquire().unwrap());
        locker.remove();
    }

    #[test]
    fn delete_reset_and_expiry_go_on_with_a_journal_present() {
        // They check the mark only, so they reach the VM and delete the journal with its other volumes.
        let (vm, locker) = (
            FakeVm::with(Some(Owner::default())).with_journal("s1"),
            FileLock::new("journal-mark"),
        );
        let guard = lock_checked(
            &locker,
            &vm,
            Checks::Mark,
            StaleMark::Clear,
            NOW,
            &CAPTURE_HELD,
        )
        .unwrap();
        assert!(guard.is_some());
        drop(guard);
        locker.remove();
    }

    #[test]
    fn stop_goes_on_with_a_journal_present_and_with_a_pool_that_cannot_be_read() {
        // `stop_vm` checks the mark only. A VM started outside the server while a journal exists must be stoppable,
        // because the revert, the abandon and `delete_vm` all tell the caller to stop it first.
        let (with_journal, unreadable, locker) = (
            FakeVm::with(Some(Owner::default())).with_journal("s1"),
            FakeVm::with(Some(Owner::default())),
            FileLock::new("stop-journal"),
        );
        *unreadable.journals.borrow_mut() = Err("the pool is not active".into());
        for vm in [&with_journal, &unreadable] {
            let guard = lock_checked(
                &locker,
                vm,
                Checks::Mark,
                StaleMark::Clear,
                NOW,
                &CAPTURE_HELD,
            )
            .unwrap();
            assert!(guard.is_some());
            drop(guard);
        }
        locker.remove();
    }

    #[test]
    fn a_read_only_check_goes_on_with_a_journal_present() {
        let vm = FakeVm::with(Some(Owner::default())).with_journal("s1");
        check_unlocked(&vm, NOW, &CAPTURE_HELD).unwrap();
    }

    #[test]
    fn a_pool_that_cannot_be_read_refuses_the_journal_check_and_not_the_mark_check() {
        let (vm, locker) = (
            FakeVm::with(Some(Owner::default())),
            FileLock::new("journal-unreadable"),
        );
        *vm.journals.borrow_mut() = Err("the pool is not active".into());
        let refused = lock_checked(
            &locker,
            &vm,
            Checks::MarkAndJournal,
            StaleMark::Clear,
            NOW,
            &CAPTURE_HELD,
        )
        .unwrap_err()
        .to_string();
        assert!(refused.contains("the pool is not active"), "{refused}");
        drop(locker.acquire().unwrap());
        lock_checked(
            &locker,
            &vm,
            Checks::Mark,
            StaleMark::Clear,
            NOW,
            &CAPTURE_HELD,
        )
        .unwrap();
        locker.remove();
    }

    #[test]
    fn a_vm_without_an_owner_element_is_not_asked_for_a_journal() {
        let vm = FakeVm::with(None).with_journal("s1");
        let guard = lock_checked(
            &NoLock,
            &vm,
            Checks::MarkAndJournal,
            StaleMark::Clear,
            NOW,
            &CAPTURE_HELD,
        )
        .unwrap();
        assert!(guard.is_none());
    }

    /// A locker for a call that must not lock: taking it fails the test.
    struct NoLock;

    impl Locker for NoLock {
        fn acquire(&self) -> Result<Held> {
            panic!("the call took the management lock")
        }
    }

    #[test]
    fn a_vm_without_an_owner_element_takes_no_lock_skips_both_checks_and_is_never_given_a_mark() {
        let vm = FakeVm::with(None);
        for checks in [Checks::Mark, Checks::MarkAndJournal] {
            let guard =
                lock_checked(&NoLock, &vm, checks, StaleMark::Clear, NOW, &CAPTURE_HELD).unwrap();
            assert!(guard.is_none());
        }
        check_unlocked(&vm, NOW, &CAPTURE_HELD).unwrap();
        assert_eq!(vm.cleared.get(), 0);
        assert_eq!(*vm.owner.borrow(), None);
    }

    /// A connection to libvirt's in-process test driver, which reaches no host, with libvirt's error printing off.
    fn test_driver() -> virt::connect::Connect {
        virt::error::clear_error_callback();
        virt::connect::Connect::open(Some("test:///default")).unwrap()
    }

    /// libvirt's own "no such domain" error.
    fn no_domain_error() -> virt::error::Error {
        let conn = test_driver();
        let err = Domain::lookup_by_name(&conn, "t-nothing-like-it").unwrap_err();
        assert_eq!(err.code(), ErrorNumber::NoDomain);
        err
    }

    /// A VM whose persistent definition cannot be read: another process deleted it.
    struct GoneVm(virt::error::Error);

    impl CaptureSubject for GoneVm {
        fn name(&self) -> String {
            "t-a".into()
        }
        fn persistent_owner(&self) -> Result<Option<Owner>> {
            Err(self.0.clone().into())
        }
        fn unfinished_reverts(&self) -> Result<Vec<snapshot_revert::Unfinished>> {
            unreachable!("a VM that is gone has no journal to read")
        }
        fn clear_mark(&self) -> Result<()> {
            unreachable!("a VM that is gone has no mark to clear")
        }
    }

    #[test]
    fn a_vm_deleted_before_or_during_the_checks_is_told_apart_from_any_other_failure() {
        let locker = FileLock::new("gone");
        let gone = GoneVm(no_domain_error());
        let err = lock_checked(
            &locker,
            &gone,
            Checks::Mark,
            StaleMark::Clear,
            NOW,
            &CAPTURE_FREE,
        )
        .unwrap_err();
        assert!(is_no_domain(&err), "{err:#}");
        // A context layer on top keeps the libvirt error findable.
        assert!(is_no_domain(&err.context("checking the VM")));
        // The lock is let go.
        drop(locker.acquire().unwrap());
        // A live mark, a plain failure and another libvirt error are not "gone".
        let captured = lock_checked(
            &locker,
            &FakeVm::marked(&capture_mark()),
            Checks::Mark,
            StaleMark::Clear,
            NOW,
            &CAPTURE_HELD,
        )
        .unwrap_err();
        assert!(!is_no_domain(&captured));
        assert!(!is_no_domain(&anyhow!("no such domain")));
        let conn = test_driver();
        let pool = virt::storage_pool::StoragePool::lookup_by_name(&conn, "t-no-pool").unwrap_err();
        assert_eq!(pool.code(), ErrorNumber::NoStoragePool);
        assert!(!is_no_domain(&pool.into()));
        locker.remove();
    }

    #[test]
    fn a_mark_that_cannot_be_read_is_refused_not_called_stale() {
        let vm = FakeVm::with(Some(Owner {
            capturing: Some("v9:garbled".into()),
            ..Owner::default()
        }));
        let locker = FileLock::new("garbled");
        let refused = lock_checked(
            &locker,
            &vm,
            Checks::Mark,
            StaleMark::Clear,
            NOW,
            &CAPTURE_FREE,
        )
        .unwrap_err()
        .to_string();
        assert!(
            refused.contains("t-a") && refused.contains("unreadable"),
            "{refused}"
        );
        assert!(check_unlocked(&vm, NOW, &CAPTURE_FREE).is_err());
        assert_eq!(vm.cleared.get(), 0);
        drop(locker.acquire().unwrap());
        locker.remove();
    }

    #[test]
    fn a_body_that_takes_the_lock_again_inside_the_guard_fails_within_the_wait() {
        let (vm, locker) = (
            FakeVm::with(Some(Owner::default())),
            FileLock::new("nested"),
        );
        let _guard = lock_checked(
            &locker,
            &vm,
            Checks::Mark,
            StaleMark::Clear,
            NOW,
            &CAPTURE_FREE,
        )
        .unwrap()
        .expect("an owned VM takes the lock");
        for second in [
            lock_checked(
                &locker,
                &vm,
                Checks::Mark,
                StaleMark::Clear,
                NOW,
                &CAPTURE_FREE,
            )
            .map(drop),
            lock_open(&locker).map(drop),
        ] {
            let started = Instant::now();
            let _ = second.as_ref().expect_err("a second take is refused");
            assert!(started.elapsed() < Duration::from_secs(5));
        }
        let started = Instant::now();
        let err = locker.acquire().unwrap_err().to_string();
        assert!(err.contains("has held the management lock"), "{err}");
        assert!(
            started.elapsed() >= Duration::from_millis(200)
                && started.elapsed() < Duration::from_secs(5)
        );
        drop(_guard);
        locker.remove();
    }

    #[test]
    fn the_create_entry_point_takes_the_lock_and_checks_nothing_else() {
        let locker = FileLock::new("create");
        let guard = lock_open(&locker).unwrap();
        assert!(lock_open(&locker).is_err());
        drop(guard);
        drop(lock_open(&locker).unwrap());
        locker.remove();
    }

    #[test]
    fn the_unlocked_check_refuses_a_live_mark_and_leaves_a_stale_one_alone() {
        // It takes no locker, so a held management lock cannot stop it.
        let locker = FileLock::new("unlocked");
        let _held = locker.acquire().unwrap();
        let vm = FakeVm::marked(&capture_mark());
        let refused = check_unlocked(&vm, NOW, &CAPTURE_HELD).unwrap_err();
        assert!(refused.downcast_ref::<Captured>().is_some(), "{refused}");
        check_unlocked(&vm, NOW, &CAPTURE_FREE).unwrap();
        assert_eq!(vm.cleared.get(), 0);
        assert!(vm.owner.borrow().as_ref().unwrap().capturing.is_some());
        drop(_held);
        locker.remove();
    }

    #[test]
    fn a_function_that_is_passed_the_guard_never_takes_the_lock_and_one_without_takes_it() {
        let locker = FileLock::new("passed");
        let held = locker.acquire().unwrap();
        // With the caller's guard, a second take would wait and fail.
        assert!(guard_for(Some(&held), &locker).unwrap().is_none());
        assert!(guard_for(None, &locker).is_err());
        drop(held);
        let own = guard_for(None, &locker)
            .unwrap()
            .expect("a guard of its own");
        assert!(locker.acquire().is_err());
        drop(own);
        locker.remove();
    }

    /// The name of the function around each line of `code`, with the line.
    fn lines_by_function(code: &str) -> Vec<(String, &str)> {
        let mut current = String::new();
        let mut out = Vec::new();
        for line in code.lines() {
            let t = line.trim_start();
            let signature = t
                .strip_prefix("pub(crate) ")
                .or_else(|| t.strip_prefix("pub "))
                .unwrap_or(t);
            if let Some(rest) = signature.strip_prefix("fn ") {
                current = rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
            }
            if !t.starts_with("//") {
                out.push((current.clone(), line));
            }
        }
        out
    }

    /// Whether `line` calls the function `name`: the name, then `(`, not part of a longer name or a method.
    fn calls(line: &str, name: &str) -> bool {
        line.match_indices(&format!("{name}(")).any(|(i, _)| {
            let before = line[..i].chars().next_back();
            !before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.')
                && !line[..i].trim_end().ends_with("fn")
        })
    }

    #[test]
    fn only_delete_reset_expiry_stop_the_firmware_record_and_the_revert_calls_skip_the_journal_check()
     {
        // Every other call that changes a VM refuses while a journal exists. `revert` and `abandon_revert` read the
        // journal on their own terms, `record_firmware` runs only inside a start that the check let through, and `stop`
        // writes no state, so a VM that runs with a journal can still be stopped, which delete, revert and abandon ask for.
        let sources = [
            include_str!("manage.rs"),
            include_str!("start.rs"),
            include_str!("hypervisor.rs"),
            include_str!("manage/template_capture.rs"),
            include_str!("manage/template_delete.rs"),
            include_str!("manage/import.rs"),
        ];
        let mut names: Vec<String> = Vec::new();
        for source in sources {
            let (code, _) = source
                .split_once("#[cfg(test)]\nmod tests {")
                .unwrap_or((source, ""));
            names.extend(
                lines_by_function(code)
                    .into_iter()
                    .filter(|(_, line)| {
                        line.contains("Checks::Mark") && !line.contains("Checks::MarkAndJournal")
                    })
                    .map(|(name, _)| name),
            );
        }
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "abandon_revert",
                "delete",
                "expire",
                "record_firmware",
                "reset",
                "revert",
                "stop"
            ]
        );
    }

    #[test]
    fn reset_reads_the_snapshot_names_before_it_removes_them_and_deletes_their_saved_state_after_the_redefine()
     {
        // `reset` removes every snapshot's metadata, so the copies of those snapshots and any journal are orphans, and
        // the start that follows would meet the journal. They go by derived name, as `delete` removes them, after the
        // new disks are in the definition, and the reply names what stays. Its orchestration needs libvirt, so this
        // reads the order from the source; `snapshot_state::delete_all` has its own tests.
        let (code, _) = include_str!("manage.rs")
            .split_once("#[cfg(test)]\nmod tests {")
            .expect("the tests module follows the code");
        let body: Vec<&str> = lines_by_function(code)
            .into_iter()
            .filter(|(name, _)| name == "reset")
            .map(|(_, line)| line)
            .collect();
        let at = |needle: &str| {
            body.iter()
                .position(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("reset has no line with {needle}"))
        };
        let names = at("snapshot_names(");
        let removed = at("VIR_DOMAIN_SNAPSHOT_DELETE_METADATA_ONLY");
        let redefined = at("Domain::define_xml");
        let deleted = at("delete_saved_state(");
        assert!(
            names < removed && redefined < deleted,
            "{names} {removed} {redefined} {deleted}"
        );
        assert!(
            body.iter().any(|line| line.contains(".note()")),
            "the reply names what stays"
        );
    }

    #[test]
    fn reset_makes_the_new_tpm_state_before_the_power_off_and_replaces_the_file_after_the_disks() {
        // A failed `swtpm_setup` must refuse the reset with the VM running and the old file untouched, so the state is
        // made among the checks. The file is replaced after the old disks are deleted, so a failure before that leaves
        // it, and a failure of the replace is an error, which the caller does not follow with a start. The
        // orchestration needs libvirt, so this reads the order from the source; `reset_tpm` has its own tests.
        let (code, _) = include_str!("manage.rs")
            .split_once("#[cfg(test)]\nmod tests {")
            .expect("the tests module follows the code");
        let body: Vec<&str> = lines_by_function(code)
            .into_iter()
            .filter(|(name, _)| name == "reset")
            .map(|(_, line)| line)
            .collect();
        let at = |needle: &str| {
            body.iter()
                .position(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("reset has no line with {needle}"))
        };
        let planned = at("reset_tpm::plan(");
        let hook = at("before_power_off();");
        let off = at("dom.destroy()");
        let redefined = at("Domain::define_xml");
        let old_disks_deleted = at("failed.push(");
        let replaced = at("reset_tpm::replace(");
        let saved_state = at("delete_saved_state(");
        let refused = at("TPM state was not replaced");
        // The note on the variables depends on whether the replace failed: only a successful reset is followed by a start.
        let variables = at("variables_note(tpm_failure.is_some())");
        assert!(
            replaced < variables && variables < saved_state,
            "{replaced} {variables} {saved_state}"
        );
        assert!(planned < hook && hook < off, "{planned} {hook} {off}");
        assert!(
            redefined < old_disks_deleted && old_disks_deleted < replaced && replaced < saved_state,
            "{redefined} {old_disks_deleted} {replaced} {saved_state}"
        );
        assert!(saved_state < refused, "the error follows every step");
    }

    #[test]
    fn every_create_path_refuses_the_saved_state_of_an_earlier_vm_of_the_name() {
        // Each path that makes a VM looks for snapshot copies and journals under its name, whether or not the VM has
        // UEFI variables or a TPM: a revert to a snapshot of the same name would write the old copy into it. The
        // paths: `create` with a new disk, the image create's preflight and its recheck under the lock, and the
        // template create. The calls need libvirt, so this reads the source.
        let (code, _) = include_str!("manage.rs")
            .split_once("#[cfg(test)]\nmod tests {")
            .expect("the tests module follows the code");
        let lines = lines_by_function(code);
        for function in [
            "create_empty",
            "preflight",
            "recheck",
            "create_from_template",
        ] {
            assert!(
                lines
                    .iter()
                    .any(|(name, line)| name == function
                        && line.contains("check_no_leftover_state_in(")),
                "{function} does not look for saved state"
            );
        }
    }

    #[test]
    fn only_the_entry_points_and_start_guard_name_the_management_lock() {
        let source = include_str!("manage.rs");
        let (code, _) = source
            .split_once("#[cfg(test)]\nmod tests {")
            .expect("the tests module follows the code");
        let lines = lines_by_function(code);
        let owners = |f: &dyn Fn(&str) -> bool| {
            let mut names: Vec<&str> = lines
                .iter()
                .filter(|(_, line)| f(line))
                .map(|(name, _)| name.as_str())
                .collect();
            names.sort_unstable();
            names
        };
        // The one call of lock() is the home lock's own.
        assert_eq!(owners(&|l| calls(l, "lock")), ["acquire"]);
        // The home lock itself is named by the two entry points and start_guard, each once, and by nothing else.
        let named = owners(&|l| {
            l.contains("HomeLock") && !l.contains("struct HomeLock") && !l.contains("for HomeLock")
        });
        assert_eq!(named, ["lock_for_change", "lock_for_create", "start_guard"]);
        // Opening the lock file is `lock`'s job, and the test locker's, which `FileLock` alone is.
        assert_eq!(owners(&|l| calls(l, "lock_file")), ["acquire", "lock"]);
        // The only lockers: the home lock, and `FileLock` under `cfg(test)`.
        assert_eq!(
            locker_impls(code),
            [
                ("impl Locker for HomeLock {".to_string(), false),
                ("impl Locker for FileLock {".to_string(), true),
            ]
        );
    }

    /// The `impl ... Locker for` lines of `code`, each with whether `#[cfg(test)]` stands on the line before it.
    fn locker_impls(code: &str) -> Vec<(String, bool)> {
        let lines: Vec<&str> = code.lines().collect();
        lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.trim_start().starts_with("impl") && l.contains("Locker for "))
            .map(|(i, l)| {
                (
                    l.trim().to_string(),
                    i > 0 && lines[i - 1].trim() == "#[cfg(test)]",
                )
            })
            .collect()
    }

    #[test]
    fn the_source_check_sees_a_call_it_should_refuse() {
        // The check must be able to fail: a stray call in another function shows up.
        let stray = "fn record_it() {\n    let _guard = lock()?;\n}\n";
        let lines = lines_by_function(stray);
        let found: Vec<&str> = lines
            .iter()
            .filter(|(_, l)| calls(l, "lock"))
            .map(|(n, _)| n.as_str())
            .collect();
        assert_eq!(found, ["record_it"]);
        assert!(!calls("file.try_lock()", "lock"));
        assert!(!calls("self.0.unlock();", "lock"));
        assert!(!calls("fn lock() -> Result<Held> {", "lock"));

        // The same for opening the lock file, and for a new `Locker`, whether or not it is marked as a test's.
        let stray = "fn record_it() {\n    let _guard = lock_file(&path, wait)?;\n}\n\
            impl Locker for Sneaky {\n}\n\
            #[cfg(test)]\nimpl<'a> Locker for &'a Quiet {\n}\n\
            // impl Locker for Commented {\n";
        let found: Vec<String> = lines_by_function(stray)
            .into_iter()
            .filter(|(_, l)| calls(l, "lock_file"))
            .map(|(n, _)| n)
            .collect();
        assert_eq!(found, ["record_it"]);
        assert!(!calls("fn lock_file(path: &Path) {", "lock_file"));
        assert_eq!(
            locker_impls(stray),
            [
                ("impl Locker for Sneaky {".to_string(), false),
                ("impl<'a> Locker for &'a Quiet {".to_string(), true),
            ]
        );
    }

    const OWNED_DOMAIN: &str = "<domain type='kvm'><name>t-a</name><metadata>\
        <vmm:owner xmlns:vmm='http://virtmanager-mcp/owner/1' template='debian13' generation='3'/>\
        </metadata><memory>1</memory></domain>";

    #[test]
    fn a_mark_is_set_and_cleared_through_the_owner_element_and_changes_nothing_else() {
        let mark = capture_mark();
        let marked = with_capturing(OWNED_DOMAIN, Some(&mark)).unwrap();
        let owner = owner_in_domain_xml(&marked).unwrap().unwrap();
        assert_eq!(owner.mark().unwrap(), Some(mark));
        assert_eq!(owner.template.as_deref(), Some("debian13"));
        assert_eq!(owner.generation, Some(3));
        assert!(marked.ends_with("<memory>1</memory></domain>"));
        // Clearing gives the definition back as it was, and clearing an unmarked one changes nothing.
        let cleared = with_capturing(&marked, None).unwrap();
        assert_eq!(
            owner_in_domain_xml(&cleared).unwrap().unwrap().capturing,
            None
        );
        assert_eq!(
            owner_in_domain_xml(&cleared).unwrap(),
            owner_in_domain_xml(OWNED_DOMAIN).unwrap()
        );
        assert_eq!(with_capturing(OWNED_DOMAIN, None).unwrap(), cleared);
    }

    #[test]
    fn a_mark_never_gives_a_vm_an_owner_element() {
        // The guardrail: only the create tools set the owner element, so a mark written to a definition without one
        // fails, and never claims the VM.
        let mark = capture_mark();
        let set = |xml: &str| with_capturing(xml, Some(&mark));
        assert!(set("<domain><name>x</name></domain>").is_err());
        assert!(set("<domain><name>x</name><metadata/></domain>").is_err());
        let foreign = "<domain><name>x</name><metadata>\
                       <o:owner xmlns:o='http://example.com/o'/></metadata></domain>";
        let err = set(foreign).unwrap_err().to_string();
        assert!(err.contains("no owner element"), "{err}");
        assert!(with_capturing(foreign, None).is_err());
    }

    #[test]
    fn a_second_capture_does_not_take_over_a_mark() {
        let marked = with_capturing(OWNED_DOMAIN, Some(&capture_mark())).unwrap();
        let other = Mark {
            capture_id: "other".into(),
            ..capture_mark()
        };
        let err = with_capturing(&marked, Some(&other))
            .unwrap_err()
            .to_string();
        assert!(err.contains("already carries a capture mark"), "{err}");
    }

    /// A VM whose VNC display has the password `x`, as libvirt shows it: the password is in the XML only when the flags
    /// ask for the security info.
    struct PasswordDefinition;

    impl XmlDesc for PasswordDefinition {
        fn xml_desc(&self, flags: u32) -> Result<String> {
            if flags & sys::VIR_DOMAIN_XML_INACTIVE == 0 {
                bail!("the live definition is not the one to write back");
            }
            let password = if flags & sys::VIR_DOMAIN_XML_SECURE == 0 {
                ""
            } else {
                " passwd='x'"
            };
            Ok(OWNED_DOMAIN.replace(
                "</metadata>",
                &format!(
                    "</metadata><devices><graphics type='vnc' port='-1'{password}/></devices>"
                ),
            ))
        }
    }

    #[test]
    fn the_mark_rewrite_keeps_a_display_password() {
        // `redefine_with_capturing` defines `with_capturing` of `definition_xml`, for the set and the clear alike.
        let read = definition_xml(&PasswordDefinition).unwrap();
        let marked = with_capturing(&read, Some(&capture_mark())).unwrap();
        assert!(
            marked.contains("<graphics type='vnc' port='-1' passwd='x'/>"),
            "the set lost the password"
        );
        let cleared = with_capturing(&marked, None).unwrap();
        assert!(
            cleared.contains("passwd='x'"),
            "the clear lost the password"
        );
        // The stand-in is faithful: a read without the security info loses the password, which is what `inactive_xml`
        // does, and a read of the live definition is refused.
        let plain = PasswordDefinition
            .xml_desc(sys::VIR_DOMAIN_XML_INACTIVE)
            .unwrap();
        assert!(!plain.contains("passwd"), "{plain}");
        assert!(
            PasswordDefinition
                .xml_desc(sys::VIR_DOMAIN_XML_SECURE)
                .is_err()
        );
    }

    /// The `.rs` files under `src/`, each as its path under `src/` and its code before the tests module.
    fn production_sources() -> Vec<(String, String)> {
        fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, String)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, root, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let source = std::fs::read_to_string(&path).unwrap();
                    let (code, _) = source
                        .split_once("#[cfg(test)]\nmod tests {")
                        .unwrap_or((&source, ""));
                    let name = path.strip_prefix(root).unwrap().display().to_string();
                    out.push((name, code.to_string()));
                }
            }
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut out = Vec::new();
        walk(&root, &root, &mut out);
        out.sort();
        out
    }

    #[test]
    fn every_definition_that_is_written_back_is_read_with_the_security_info() {
        // libvirt leaves a display password out of an inactive definition unless it is asked for the security info, so a
        // definition read without it and defined again loses the password. Each function that calls `define_xml` reads
        // through `definition_xml`, which sets the flags, and through no other way that reads a persistent definition.
        let mut definers = Vec::new();
        for (file, code) in production_sources() {
            let lines = lines_by_function(&code);
            let mut names: Vec<&str> = lines
                .iter()
                .filter(|(_, line)| line.contains("Domain::define_xml("))
                .map(|(name, _)| name.as_str())
                .collect();
            names.sort_unstable();
            names.dedup();
            for name in names {
                let body: Vec<&str> = lines
                    .iter()
                    .filter(|(n, _)| n == name)
                    .map(|(_, line)| *line)
                    .collect();
                definers.push((file.clone(), name.to_string(), body.join("\n")));
            }
        }
        let found: Vec<(&str, &str)> = definers
            .iter()
            .map(|(file, name, _)| (file.as_str(), name.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("manage.rs", "define"),
                ("manage.rs", "record_firmware"),
                ("manage.rs", "redefine_with_capturing"),
                ("manage.rs", "reset"),
                ("manage.rs", "set_display"),
                ("manage.rs", "set_resources"),
            ],
            "a new caller of define_xml needs a place in this list, and a read through definition_xml"
        );
        for (file, name, body) in &definers {
            // `LibvirtDefiner::define` defines a definition that `domain_xml` built, and reads none.
            if name == "define" {
                continue;
            }
            assert!(
                body.contains("definition_xml("),
                "{file} {name} reads no definition_xml"
            );
            for line in body.lines() {
                let plain_read =
                    line.contains("get_xml_desc(") && !line.contains("get_xml_desc(0)");
                assert!(
                    !calls(line, "inactive_xml")
                        && !line.contains("VIR_DOMAIN_XML_INACTIVE")
                        && !plain_read,
                    "{file} {name} reads a definition another way: {line}"
                );
            }
        }
    }

    #[test]
    fn every_iso_path_is_resolved_through_the_pool_check() {
        // An ISO directly in a pool's directory is a pool volume. `Config::iso_file` does not know the pools, so the one
        // function that calls it also refuses such a file, and no tool calls `Config::iso_file` itself.
        let mut callers = Vec::new();
        let mut checked = false;
        for (file, code) in production_sources() {
            for (name, line) in lines_by_function(&code) {
                if line.contains(".iso_file(") {
                    callers.push((file.clone(), name.clone()));
                }
                if file == "manage.rs" && name == "iso_file" && line.contains("refuse_iso_in_pool(")
                {
                    checked = true;
                }
            }
        }
        callers.dedup();
        assert_eq!(callers, [("manage.rs".to_string(), "iso_file".to_string())]);
        assert!(checked, "manage::iso_file does not call refuse_iso_in_pool");
    }

    #[test]
    fn a_vm_made_by_create_vm_carries_no_mark() {
        assert_eq!(Owner::for_new_vm(true, SecureBoot::On).capturing, None);
        assert_eq!(Owner::for_new_vm(false, SecureBoot::On).capturing, None);
        let xml = domain_xml(&spec(vec![]));
        assert!(!xml.contains("capturing"), "{xml}");
        assert_eq!(
            owner_in_domain_xml(&xml).unwrap().unwrap().mark().unwrap(),
            None
        );
    }

    #[test]
    fn the_other_rewrites_of_the_owner_element_keep_the_mark() {
        let marked = with_capturing(&template_vm_xml(), Some(&capture_mark())).unwrap();
        // A reset reads the persistent definition, so it keeps the mark that definition holds, and only there.
        let reset = reset_owner(&marked, 4).unwrap();
        assert_eq!(reset.generation, Some(4));
        assert_eq!(reset.mark().unwrap(), Some(capture_mark()));
        // The record of the first start keeps it as well.
        let recorded = with_firmware_record(&marked, "/o/CODE.fd", &"ab".repeat(32)).unwrap();
        let owner = owner_in_domain_xml(&recorded).unwrap().unwrap();
        assert_eq!(owner.mark().unwrap(), Some(capture_mark()));
        assert!(owner.has_firmware_record());
    }

    /// A disk's target, bus, driver type, `removable` and boot order.
    type SystemDisk = (String, String, String, Option<String>, Option<String>);

    /// The writable `<disk>` elements of a definition.
    fn system_disks(xml: &str) -> Vec<SystemDisk> {
        let doc = roxmltree::Document::parse(xml).unwrap();
        doc.descendants()
            .filter(|n| n.has_tag_name("disk") && n.attribute("device") == Some("disk"))
            .map(|d| {
                let target = child(d, "target").unwrap();
                (
                    target.attribute("dev").unwrap().to_string(),
                    target.attribute("bus").unwrap().to_string(),
                    child(d, "driver")
                        .unwrap()
                        .attribute("type")
                        .unwrap()
                        .to_string(),
                    target.attribute("removable").map(str::to_string),
                    child(d, "boot")
                        .and_then(|b| b.attribute("order"))
                        .map(str::to_string),
                )
            })
            .collect()
    }

    #[test]
    fn disk_source_takes_a_size_or_an_image_and_refuses_both_neither_and_a_stray_format() {
        assert_eq!(
            disk_source(Some(20), None, None).unwrap(),
            NewDisk::Empty { gib: 20 }
        );
        assert_eq!(
            disk_source(None, Some("/share/a.img".into()), None).unwrap(),
            NewDisk::Image {
                path: "/share/a.img".into(),
                forced_raw: false
            }
        );
        assert_eq!(
            disk_source(None, Some("/share/a.img".into()), Some(ForcedFormat::Raw)).unwrap(),
            NewDisk::Image {
                path: "/share/a.img".into(),
                forced_raw: true
            }
        );
        let msg = disk_source(Some(20), Some("/share/a.img".into()), None)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("disk_gib") && msg.contains("disk_image"),
            "{msg}"
        );
        let msg = disk_source(None, None, None).unwrap_err().to_string();
        assert!(
            msg.contains("disk_gib") && msg.contains("disk_image"),
            "{msg}"
        );
        let msg = disk_source(Some(20), None, Some(ForcedFormat::Raw))
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("format") && msg.contains("disk_image"),
            "{msg}"
        );
    }

    #[test]
    fn the_system_disk_pins_its_format_and_takes_the_bus_asked_for() {
        // (format, bus, target, removable)
        let table = [
            (DiskFormat::Qcow2, DiskBus::Virtio, "vda", None),
            (DiskFormat::Raw, DiskBus::Virtio, "vda", None),
            (DiskFormat::Qcow2, DiskBus::Sata, "sda", None),
            (DiskFormat::Raw, DiskBus::Sata, "sda", None),
            (DiskFormat::Qcow2, DiskBus::Usb, "sda", Some("on")),
            (DiskFormat::Raw, DiskBus::Usb, "sda", Some("on")),
        ];
        for (format, bus, target, removable) in table {
            let xml = domain_xml(&spec(create_disks(
                Disk::System {
                    path: "/pool/t.img",
                    format,
                    bus,
                },
                None,
                None,
                &[],
            )));
            let disks = system_disks(&xml);
            let want = (
                target.to_string(),
                bus.as_str().to_string(),
                format.as_str().to_string(),
                removable.map(str::to_string),
                Some("1".to_string()),
            );
            assert_eq!(disks, [want], "{format:?} on {bus:?}: {xml}");
            let parsed = parse_disks(&xml).unwrap();
            assert_eq!(parsed[0].file.as_deref(), Some("/pool/t.img"));
        }
    }

    #[test]
    fn a_sata_or_usb_system_disk_and_the_cdroms_count_sd_letters_from_one_counter() {
        for bus in [DiskBus::Sata, DiskBus::Usb] {
            let xml = domain_xml(&spec(create_disks(
                Disk::System {
                    path: "/pool/t.img",
                    format: DiskFormat::Raw,
                    bus,
                },
                Some(Path::new("/isos/install.iso")),
                Some(Path::new("/isos/drivers.iso")),
                &[PathBuf::from("/isos/x1.iso")],
            )));
            let layout: Vec<_> = parse_disks(&xml)
                .unwrap()
                .into_iter()
                .map(|d| (d.target, d.bus, d.device))
                .collect();
            let b = bus.as_str().to_string();
            assert_eq!(
                layout,
                [
                    ("sda".to_string(), b, "disk".to_string()),
                    ("sdb".to_string(), "sata".to_string(), "cdrom".to_string()),
                    ("sdc".to_string(), "sata".to_string(), "cdrom".to_string()),
                    ("sdd".to_string(), "sata".to_string(), "cdrom".to_string()),
                ],
                "{bus:?}"
            );
        }
        // A virtio disk keeps the vd letters and leaves the sd letters to the drives.
        let xml = domain_xml(&spec(create_disks(
            Disk::System {
                path: "/pool/t.img",
                format: DiskFormat::Raw,
                bus: DiskBus::Virtio,
            },
            None,
            None,
            &[],
        )));
        let targets: Vec<_> = parse_disks(&xml)
            .unwrap()
            .into_iter()
            .map(|d| d.target)
            .collect();
        assert_eq!(targets, ["vda", "sda"]);
    }

    #[test]
    fn a_system_disk_on_sata_takes_one_of_the_six_ports_and_a_seventh_device_is_refused() {
        // The installer drive, the driver ISO and four extras fill six ports without a SATA system disk.
        check_create_sata("t-x", DiskBus::Virtio, true, 4).unwrap();
        check_create_sata("t-x", DiskBus::Usb, true, 4).unwrap();
        check_create_sata("t-x", DiskBus::Sata, true, 3).unwrap();
        check_create_sata("t-x", DiskBus::Sata, false, 4).unwrap();
        let err = check_create_sata("t-x", DiskBus::Sata, true, 4)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("t-x") && err.contains('7') && err.contains("SATA") && err.contains('6'),
            "{err}"
        );
    }

    #[test]
    fn an_image_volume_has_the_probed_format_the_exact_capacity_and_no_allocation() {
        for (format, word) in [(Format::Raw, "raw"), (Format::Qcow2, "qcow2")] {
            let xml = image_volume_xml("t-<x>.img", format, 4_294_967_296);
            let doc = roxmltree::Document::parse(&xml).unwrap();
            let root = doc.root_element();
            assert_eq!(child(root, "name").unwrap().text(), Some("t-<x>.img"));
            let capacity = child(root, "capacity").unwrap();
            assert_eq!(capacity.attribute("unit"), Some("bytes"));
            assert_eq!(capacity.text(), Some("4294967296"));
            assert_eq!(child(root, "allocation").unwrap().text(), Some("0"));
            let target = child(root, "target").unwrap();
            assert_eq!(
                child(target, "format").unwrap().attribute("type"),
                Some(word)
            );
            assert!(child(root, "backingStore").is_none());
        }
    }

    #[test]
    fn the_leftover_disk_refusal_names_the_volume_and_the_command_that_removes_it() {
        let msg = leftover_disk_error("qemu:///system", "agent-vms", "t-x", "t-x.img").to_string();
        assert!(
            msg.contains("t-x.img") && msg.contains("agent-vms"),
            "{msg}"
        );
        assert!(
            msg.contains("virsh -c qemu:///system vol-delete --pool agent-vms t-x.img"),
            "{msg}"
        );
        assert!(msg.contains("nothing was created"), "{msg}");
    }

    #[test]
    fn a_disk_image_inside_any_storage_pool_is_refused_not_only_one_in_disk_pool() {
        let root = std::env::temp_dir()
            .join(format!("vmm-manage-image-{}", std::process::id()))
            .canonicalize_or_self();
        let _ = std::fs::remove_dir_all(&root);
        let share = root.join("share");
        let (disk_pool, other_pool) = (share.join("agent-vms"), share.join("other-pool"));
        std::fs::create_dir_all(&disk_pool).unwrap();
        std::fs::create_dir_all(&other_pool).unwrap();
        let share = share.canonicalize().unwrap();
        let (disk_pool, other_pool) = (share.join("agent-vms"), share.join("other-pool"));
        let config = crate::config::Config {
            host_share_dirs: vec![share.clone()],
            ..crate::config::Config::default()
        };
        let targets = vec![
            ("agent-vms".to_string(), disk_pool.clone()),
            ("other-pool".to_string(), other_pool.clone()),
        ];
        let ok = share.join("ok.img");
        std::fs::write(&ok, vec![7u8; 8192]).unwrap();
        let source = open_checked(&config, &targets, ok.to_str().unwrap(), false).unwrap();
        assert_eq!(source.file_len, 8192);
        for pool in [&disk_pool, &other_pool] {
            let inside = pool.join("vol.img");
            std::fs::write(&inside, vec![7u8; 8192]).unwrap();
            let err = open_checked(&config, &targets, inside.to_str().unwrap(), false)
                .expect_err("a file in a storage pool is refused");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("storage pool") && msg.contains(pool.to_str().unwrap()),
                "{msg}"
            );
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    trait CanonicalizeOrSelf {
        fn canonicalize_or_self(self) -> PathBuf;
    }

    impl CanonicalizeOrSelf for PathBuf {
        fn canonicalize_or_self(self) -> PathBuf {
            self.canonicalize().unwrap_or(self)
        }
    }

    #[test]
    fn image_copies_in_flight_count_toward_max_vms_and_the_message_says_so() {
        check_vm_slots(2, 0, 3).unwrap();
        check_vm_slots(1, 1, 3).unwrap();
        let err = check_vm_slots(2, 1, 3).unwrap_err().to_string();
        assert!(
            err.contains("2 VMs and 1 more being copied") && err.contains("manage.max_vms = 3"),
            "{err}"
        );
        let err = check_vm_slots(1, 5, 3).unwrap_err().to_string();
        assert!(err.contains("5 more being copied"), "{err}");
        // With no copy in flight the refusal reads as it did before.
        assert_eq!(
            check_vm_slots(3, 0, 3).unwrap_err().to_string(),
            "this server already has 3 VMs (manage.max_vms = 3); delete one first"
        );
    }

    /// Records the steps of an image create, and fails at the one named. It also models a pool, where a volume is
    /// found by its name: libvirt resolves a volume handle by name, so a delete through a stale handle removes a
    /// volume that another call has since made under that name.
    struct FakeImageCreate {
        log: Vec<&'static str>,
        fail: Option<&'static str>,
        /// The volumes in the pool, by name, with the number of the call that made each.
        pool: std::collections::BTreeMap<&'static str, u32>,
        /// Whether the volume this create made is still its own to delete.
        holds_handle: bool,
        /// Makes the cleanup fail.
        delete_fails: bool,
        /// A parallel call makes a volume of the same name right after `define` deleted its own.
        swap_after_define: bool,
    }

    const VOLUME_NAME: &str = "t-img.qcow2";

    impl FakeImageCreate {
        fn new(fail: Option<&'static str>) -> Self {
            Self {
                log: Vec::new(),
                fail,
                pool: Default::default(),
                holds_handle: false,
                delete_fails: false,
                swap_after_define: false,
            }
        }

        fn step(&mut self, name: &'static str) -> Result<()> {
            self.log.push(name);
            if self.fail == Some(name) {
                bail!("{name} failed");
            }
            Ok(())
        }
    }

    impl ImageCreate for FakeImageCreate {
        fn preflight(&mut self) -> Result<()> {
            self.step("preflight")
        }
        fn upload(&mut self) -> Result<()> {
            self.step("upload")?;
            self.pool.insert(VOLUME_NAME, 1);
            self.holds_handle = true;
            Ok(())
        }
        fn lock(&mut self) -> Result<()> {
            self.step("lock")
        }
        fn recheck(&mut self) -> Result<()> {
            self.step("recheck")
        }
        fn define(&mut self) -> Result<String> {
            // Like the real step, it takes the handle, and deletes the volume when it fails.
            self.holds_handle = false;
            let result = self.step("define").map(|()| "defined".to_string());
            if result.is_err() {
                self.pool.remove(VOLUME_NAME);
                if self.swap_after_define {
                    self.pool.insert(VOLUME_NAME, 2);
                }
            }
            result
        }
        fn delete_volume(&mut self) -> Result<()> {
            self.log.push("delete_volume");
            if !self.holds_handle {
                return Ok(());
            }
            self.holds_handle = false;
            if self.delete_fails {
                bail!("the volume '{VOLUME_NAME}' stays in the pool");
            }
            self.pool.remove(VOLUME_NAME);
            Ok(())
        }
    }

    #[test]
    fn the_checks_and_the_upload_come_first_and_the_lock_only_after_them() {
        let mut steps = FakeImageCreate::new(None);
        assert_eq!(run_image_create(&mut steps).unwrap(), "defined");
        assert_eq!(
            steps.log,
            ["preflight", "upload", "lock", "recheck", "define"]
        );
    }

    #[test]
    fn a_failed_check_or_upload_makes_and_deletes_nothing_and_takes_no_lock() {
        for (fail, log) in [
            ("preflight", vec!["preflight"]),
            ("upload", vec!["preflight", "upload"]),
        ] {
            let mut steps = FakeImageCreate::new(Some(fail));
            let err = run_image_create(&mut steps).unwrap_err().to_string();
            assert!(err.contains(&format!("{fail} failed")), "{err}");
            assert_eq!(steps.log, log, "failing at {fail}");
        }
    }

    #[test]
    fn a_failure_at_the_lock_or_the_recheck_deletes_the_volume_once_by_its_handle() {
        for (fail, log) in [
            ("lock", vec!["preflight", "upload", "lock", "delete_volume"]),
            (
                "recheck",
                vec!["preflight", "upload", "lock", "recheck", "delete_volume"],
            ),
        ] {
            let mut steps = FakeImageCreate::new(Some(fail));
            let err = run_image_create(&mut steps).unwrap_err().to_string();
            assert!(err.contains(&format!("{fail} failed")), "{err}");
            assert_eq!(steps.log, log, "failing at {fail}");
            assert!(steps.pool.is_empty(), "failing at {fail}");
        }
    }

    #[test]
    fn a_failed_define_leaves_the_cleanup_to_define_and_never_touches_a_volume_made_since() {
        let mut steps = FakeImageCreate::new(Some("define"));
        steps.swap_after_define = true;
        let err = run_image_create(&mut steps).unwrap_err().to_string();
        assert!(err.contains("define failed"), "{err}");
        assert!(
            !steps.log.contains(&"delete_volume"),
            "the volume was deleted a second time: {:?}",
            steps.log
        );
        assert_eq!(
            steps.pool.get(VOLUME_NAME),
            Some(&2),
            "the volume of the parallel call is gone"
        );
    }

    #[test]
    fn a_cleanup_that_fails_is_named_in_the_error_beside_the_cause() {
        let mut steps = FakeImageCreate::new(Some("recheck"));
        steps.delete_fails = true;
        let err = format!("{:#}", run_image_create(&mut steps).unwrap_err());
        assert!(
            err.contains("recheck failed") && err.contains(&format!("'{VOLUME_NAME}' stays")),
            "{err}"
        );
    }

    /// The steps of `stage_volume`, which fail at the one named and record what was done.
    struct FakeStage {
        log: Vec<&'static str>,
        fail: Option<&'static str>,
        delete_error: Option<&'static str>,
    }

    impl FakeStage {
        fn step(&mut self, name: &'static str) -> Result<()> {
            self.log.push(name);
            if self.fail == Some(name) {
                bail!("{name} failed");
            }
            Ok(())
        }
    }

    impl StageSteps for FakeStage {
        type Vol = ();
        fn create(&mut self) -> Result<()> {
            self.step("create")
        }
        fn upload(&mut self, _: &()) -> Result<()> {
            self.step("upload")
        }
        fn verify(&mut self, _: &()) -> Result<()> {
            self.step("verify")
        }
        fn delete(&mut self, _: &()) -> std::result::Result<(), String> {
            self.log.push("delete");
            self.delete_error.map_or(Ok(()), |m| Err(m.to_string()))
        }
    }

    fn stage(
        fail: Option<&'static str>,
        delete_error: Option<&'static str>,
    ) -> (FakeStage, Result<()>) {
        let mut steps = FakeStage {
            log: Vec::new(),
            fail,
            delete_error,
        };
        let config = crate::config::Config::default();
        let result = stage_volume(&mut steps, &config, "t-img.qcow2");
        (steps, result)
    }

    #[test]
    fn a_staged_volume_is_deleted_once_after_a_failed_upload_or_check_and_never_after_a_failed_create()
     {
        let (steps, result) = stage(None, None);
        result.unwrap();
        assert_eq!(steps.log, ["create", "upload", "verify"]);
        // `upload` covers a stream whose finish failed, because `upload_sparse` returns that failure.
        for (fail, log) in [
            ("create", vec!["create"]),
            ("upload", vec!["create", "upload", "delete"]),
            ("verify", vec!["create", "upload", "verify", "delete"]),
        ] {
            let (steps, result) = stage(Some(fail), None);
            let err = format!("{:#}", result.unwrap_err());
            assert!(err.contains(&format!("{fail} failed")), "{err}");
            assert_eq!(steps.log, log, "failing at {fail}");
        }
    }

    #[test]
    fn a_volume_that_cannot_be_deleted_is_named_in_the_error_with_the_command_that_removes_it() {
        for fail in ["upload", "verify"] {
            let (_, result) = stage(Some(fail), Some("the pool is busy"));
            let err = format!("{:#}", result.unwrap_err());
            assert!(
                err.contains(&format!("{fail} failed"))
                    && err.contains("'t-img.qcow2' could not be deleted")
                    && err.contains("the pool is busy")
                    && err.contains("vol-delete --pool"),
                "{err}"
            );
        }
        let (_, result) = stage(Some("upload"), None);
        assert!(!format!("{:#}", result.unwrap_err()).contains("could not be deleted"));
    }
}
