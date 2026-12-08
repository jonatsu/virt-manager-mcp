//! `template_create` with a VM: a shut-off VM the server created becomes a template, in the background.
//!
//! Capturing runs in two parts, as an import does (`docs/plans/custom-templates-design.md`, "Capturing a VM").
//! `prepare_capture` runs in the tool call, under the management lock: it takes the capture lock, reads the facts,
//! checks them, reserves the space, marks the VM and writes the template's record in state `building`, which claims
//! the name. The returned `PreparedCapture` then runs as a background transfer on its own libvirt connection: it copies
//! the boot disk into a standalone qcow2 and the variables beside it, confirms that the VM did not change, writes the
//! record as `ready` and clears the mark. A failure at any step deletes what the capture made and clears the mark.
//! `CaptureIo` is the seam that lets a test fail each step.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use virt::connect::Connect;
use virt::domain::Domain;
use virt::storage_vol::StorageVol;

use super::import::{
    RecordLeft, check_template_name, default_seed, delete_record, discard_claimed_record,
    hardware_words, left_note, publish_record, removal, vol_delete_command,
};
use super::{
    Held, delete_by_handle, disk_pool, inactive_xml, lock_for_change, lock_for_create, now_epoch,
    owner_in_domain_xml, set_mark,
};
use crate::capture::{
    self, CaptureLock, CopyLimit, Definition, HostProbe, LockProbe, Mark, Plan, Stamps, disk_bus,
    gather, volume_mtime,
};
use crate::config::{Config, Firmware, GuestOs, Seed};
use crate::hypervisor::Hypervisor;
use crate::image::{self, Format, ImageReservation, Reservations};
use crate::record::{self, DiskBus, PoolStore, Record, Source, State};
use crate::volnames;

/// A capture request, as the tool receives it.
#[derive(Debug, Clone)]
pub struct NewCapture {
    /// The VM to capture.
    pub vm: String,
    /// The template's name.
    pub name: String,
    /// `None` takes the default of the VM's operating system: a seed disk for Linux, none for Windows.
    pub seed: Option<Seed>,
}

/// Everything a capture knows once its checks passed, apart from the guards it holds.
#[derive(Debug)]
struct Job {
    id: String,
    vm: String,
    uuid: String,
    name: String,
    /// The boot disk's volume in the disk pool.
    source_volume: String,
    /// The VM's `<vm>.vars` in the disk pool, for a UEFI VM.
    source_vars: Option<String>,
    /// The boot disk's capacity in bytes.
    capacity: u64,
    /// The size at which the boot disk's copy is abandoned, from the plan (`capture::disk_limit`). It can be above the
    /// copy's share of the reserved space.
    disk_limit: CopyLimit,
    /// The bytes the variables' copy may take at most: its share of the plan's space.
    vars_limit: u64,
    /// The modification times of the two source volumes when the VM was marked.
    stamps: Stamps,
    mark: Mark,
    /// The record in state `building`.
    record: Record,
    /// What the VM has that a record cannot hold, named in the reply.
    left_out: Vec<String>,
}

impl Job {
    fn disk_volume(&self) -> String {
        volnames::template_qcow2_name(&self.name)
    }

    fn vars_volume(&self) -> Option<String> {
        self.source_vars
            .as_ref()
            .map(|_| volnames::template_vars_name(&self.name))
    }
}

/// The steps of a capture, apart so that a test can fail each of them. The methods of the first group run under the
/// management lock, in the call; those of the second run on the transfer's thread.
trait CaptureIo {
    /// Writes the capture mark into the VM's owner element.
    fn set_mark(&mut self) -> Result<()>;
    /// Writes the record in state `building`, which claims the name.
    fn write_building(&mut self) -> Result<()>;
    /// Deletes whatever record volume the name has, after a failed write of this capture's own record.
    fn discard_record(&mut self) -> std::result::Result<(), RecordLeft>;

    /// Copies the boot disk into `tpl@<name>.qcow2` and checks that the copy is standalone. Returns the bytes the copy
    /// has allocated.
    fn copy_disk(&mut self) -> Result<u64>;
    /// Copies `<vm>.vars` to `tpl@<name>.vars`; nothing for a BIOS VM. Returns the bytes the copy has allocated.
    fn copy_vars(&mut self) -> Result<u64>;
    /// Confirms that the VM is still shut off and that its disk and variables have the times they had at the mark.
    fn confirm(&mut self) -> Result<()>;
    /// Writes the record as `ready` once the record there is this capture's own.
    fn publish(&mut self) -> std::result::Result<(), RecordLeft>;
    /// Deletes the volumes this capture made, each by its own handle. Returns each volume that stays, with the cause.
    fn delete_volumes(&mut self) -> Vec<(String, String)>;
    /// Deletes the record once it is this capture's own.
    fn delete_record(&mut self) -> std::result::Result<(), RecordLeft>;
    /// Removes this capture's mark from the VM's owner element.
    fn clear_mark(&mut self) -> Result<()>;
}

/// Joins a failure and the notes about what could not be undone.
fn with_notes(cause: anyhow::Error, notes: Vec<String>) -> anyhow::Error {
    if notes.is_empty() {
        cause
    } else {
        anyhow!("{cause:#}; {}", notes.join("; "))
    }
}

/// What a mark that stays tells.
fn mark_note(cause: &anyhow::Error) -> String {
    format!(
        "the capture mark stays in the VM's owner element ({cause:#}); it counts as stale once no capture holds the \
         lock, and the next call that changes the VM clears it"
    )
}

/// Marks the VM and writes the record in state `building`. A failed write undoes the mark, and says what it could not
/// undo.
fn claim(io: &mut impl CaptureIo, config: &Config, name: &str) -> Result<()> {
    io.set_mark()?;
    let Err(cause) = io.write_building() else {
        return Ok(());
    };
    let mut notes = Vec::new();
    // A write that failed may have left a damaged record, which would hold the name.
    if let Err(left) = io.discard_record() {
        notes.push(left_note(config, name, &left));
    }
    if let Err(e) = io.clear_mark() {
        notes.push(mark_note(&e));
    }
    Err(with_notes(cause, notes))
}

/// Gives a claim up before its transfer ran: deletes the record, which frees the name, and clears the mark. The error is
/// what could not be undone.
fn undo(io: &mut impl CaptureIo, config: &Config, name: &str) -> std::result::Result<(), String> {
    let mut notes = Vec::new();
    if let Err(left) = io.delete_record() {
        notes.push(left_note(config, name, &left));
    }
    if let Err(e) = io.clear_mark() {
        notes.push(mark_note(&e));
    }
    if notes.is_empty() {
        Ok(())
    } else {
        Err(notes.join("; "))
    }
}

/// Deletes what a failed capture made and clears the mark. The record goes last, and stays when a volume could not be
/// deleted, so that `template_delete` finds the leftovers.
fn abandon(
    io: &mut impl CaptureIo,
    config: &Config,
    name: &str,
    cause: anyhow::Error,
) -> anyhow::Error {
    let stays = io.delete_volumes();
    let mut notes = Vec::new();
    if stays.is_empty() {
        if let Err(left) = io.delete_record() {
            notes.push(left_note(config, name, &left));
        }
    } else {
        for (volume, why) in &stays {
            tracing::warn!("cannot delete volume '{volume}' after the failed capture: {why}");
        }
        let meta = volnames::template_meta_name(name);
        let mut all: Vec<&str> = stays.iter().map(|(v, _)| v.as_str()).collect();
        all.push(&meta);
        notes.push(format!(
            "{} could not be deleted ({}) and stays in the pool '{}' under the record of template '{name}', which stays \
             incomplete; remove it with: {}",
            stays
                .iter()
                .map(|(v, _)| format!("volume '{v}'"))
                .collect::<Vec<_>>()
                .join(", "),
            stays
                .iter()
                .map(|(_, why)| why.as_str())
                .collect::<Vec<_>>()
                .join("; "),
            config.manage.disk_pool,
            removal(config, name, &all)
        ));
    }
    if let Err(e) = io.clear_mark() {
        notes.push(mark_note(&e));
    }
    with_notes(cause, notes)
}

/// Runs the transfer's steps in order. Returns the note about a mark that could not be cleared after a good capture.
///
/// A failed copy, confirm or write of the volumes deletes the volumes and the record and clears the mark. A record that
/// cannot be written as `ready` stays with the volumes as an incomplete template, which the error names the commands
/// for, and the mark is cleared in that case too.
fn transfer(
    io: &mut impl CaptureIo,
    config: &Config,
    name: &str,
    job: &Job,
) -> Result<Option<String>> {
    let staged = io
        .copy_disk()
        .and_then(|bytes| capture::check_copy_size("the boot disk's copy", bytes, job.disk_limit))
        .and_then(|()| io.copy_vars())
        .and_then(|bytes| {
            capture::check_copy_size(
                "the variables' copy",
                bytes,
                CopyLimit::variables(job.vars_limit),
            )
        })
        .and_then(|()| io.confirm());
    if let Err(cause) = staged {
        return Err(abandon(io, config, name, cause));
    }
    let published = io.publish();
    let cleared = io.clear_mark();
    match published {
        Ok(()) => Ok(cleared.err().map(|e| mark_note(&e))),
        Err(left) => {
            let meta = volnames::template_meta_name(name);
            let mut volumes = vec![job.disk_volume()];
            volumes.extend(job.vars_volume());
            let copied: Vec<&str> = volumes.iter().map(String::as_str).collect();
            let mut all = copied.clone();
            all.push(&meta);
            let remove_all = removal(config, name, &all);
            let mut error = match left {
                RecordLeft::Failed(cause) => anyhow!(
                    "the disk was copied, but the record that makes template '{name}' usable could not be written \
                     ({cause}); the template stays incomplete, and list_templates shows it so; remove its volumes \
                     with: {remove_all}"
                ),
                RecordLeft::Unreadable(cause) => anyhow!(
                    "the disk was copied, but the record of template '{name}' could not be read ({cause}), so it was \
                     not made usable; the template stays incomplete, and list_templates shows it so; remove its \
                     volumes with: {remove_all}"
                ),
                RecordLeft::NotMine(why) => anyhow!(
                    "the disk was copied, but {why}; the copied volumes stay in the pool, and {} removes them",
                    copied
                        .iter()
                        .map(|v| vol_delete_command(config, v))
                        .collect::<Vec<_>>()
                        .join("; ")
                ),
            };
            if let Err(e) = cleared {
                error = anyhow!("{error:#}; {}", mark_note(&e));
            }
            Err(error)
        }
    }
}

/// The reply of a finished capture.
fn capture_reply(job: &Job, allocated: Option<u64>, mark_note: Option<&str>) -> String {
    let record = &job.record;
    let mut out = format!(
        "captured VM '{}' as template '{}' (id {}): a {} GiB qcow2 disk",
        job.vm,
        job.name,
        record.capture_id,
        image::gib_text(job.capacity),
    );
    if let Some(bytes) = allocated {
        out.push_str(&format!(" holding {} GiB of data", image::gib_text(bytes)));
    }
    out.push_str(&hardware_words(record));
    out.push_str(&format!(
        ", seed {}; make VMs from it with create_vm_from_template",
        record.seed.as_str()
    ));
    if !job.left_out.is_empty() {
        out.push_str(&format!(
            "; left out of the template: {}",
            job.left_out.join(", ")
        ));
    }
    if let Some(note) = mark_note {
        out.push_str(&format!("; {note}"));
    }
    out
}

/// The record of a capture in state `building`, from the VM's definition, the plan and the call.
///
/// # Errors
///
/// Fails when the boot disk's bus is none a record holds, and when the record would not read back: a VM with under
/// 256 MiB of memory, for instance.
fn building_record(
    def: &Definition,
    bus: DiskBus,
    plan: &Plan,
    uuid: &str,
    id: &str,
    seed: Option<Seed>,
    now: u64,
) -> Result<Record> {
    let os = if def.windows {
        GuestOs::Windows
    } else {
        GuestOs::Linux
    };
    let record = Record {
        origin: Source::Captured,
        state: State::Building,
        capture_id: id.to_string(),
        vm_uuid: Some(uuid.to_string()),
        os,
        machine: def.machine.clone(),
        disk_bus: bus,
        firmware: if def.uefi {
            Firmware::Uefi
        } else {
            Firmware::Bios
        },
        firmware_code: plan.firmware.as_ref().map(|f| f.code.clone()),
        firmware_sha256: plan.firmware.as_ref().map(|f| f.sha256.clone()),
        secure_boot: def.secure_boot,
        tpm: def.tpm,
        memory_mib: Some(def.memory_mib),
        vcpus: Some(def.vcpus),
        seed: seed.unwrap_or(default_seed(os)),
        hibernate: def.hibernate,
        created: now,
    };
    // A record that does not read back makes the template unusable, so a VM that no record can describe is refused now.
    record::decode(&record::encode(&record)?)
        .context("the VM's hardware cannot be recorded in a template")?;
    Ok(record)
}

/// Refuses a VM whose volumes show no modification time, because the confirm step would have nothing to compare.
fn require_stamps(stamps: &Stamps, uefi: bool) -> Result<()> {
    if stamps.disk.is_none() {
        bail!(
            "libvirt shows no modification time for the boot disk, so a change during the copy could not be found"
        );
    }
    if uefi && stamps.vars.is_none() {
        bail!(
            "libvirt shows no modification time for the variables volume, so a change during the copy could not be \
             found"
        );
    }
    Ok(())
}

/// Reserves the capture's space and name, under the management lock and right after `check` passed. The reservation is
/// checked against every copy in flight, VM copies included, counts in `max_template_gib` for later imports and
/// captures, and holds the name against `template_delete`, until the guard drops.
///
/// # Errors
///
/// Fails when the copies in flight and `plan.space` pass the free space.
fn reserve(
    reservations: &Reservations,
    name: &str,
    plan: &Plan,
    free: u64,
) -> Result<ImageReservation> {
    reservations.reserve_template(name, plan.space, free)
}

/// What the confirm step read from libvirt just before it writes `ready`.
struct Observed {
    /// Whether the VM is active.
    running: bool,
    /// The boot disk volume's modification time now.
    disk: Option<String>,
    /// The variables volume's modification time now, for a UEFI VM.
    vars: Option<String>,
}

/// Decides whether the VM is as it was when it was marked: still shut off, with the times of its boot disk and variables
/// the ones read then. A time that is no longer there counts as changed.
///
/// # Errors
///
/// Fails, naming the VM and what changed, when the VM runs or a time differs.
fn unchanged(job: &Job, now: &Observed) -> Result<()> {
    if now.running {
        bail!(
            "VM '{}' was started while it was copied, so the copy may not match it",
            job.vm
        );
    }
    if now.disk != job.stamps.disk {
        bail!(
            "the boot disk '{}' of VM '{}' changed while it was copied",
            job.source_volume,
            job.vm
        );
    }
    if let Some(vars) = &job.source_vars
        && now.vars != job.stamps.vars
    {
        bail!(
            "the variables '{vars}' of VM '{}' changed while they were copied",
            job.vm
        );
    }
    Ok(())
}

/// A capture that passed its checks and holds its capture lock, record, mark and space, waiting for its transfer to
/// run.
#[derive(Debug)]
pub struct PreparedCapture {
    job: Job,
    /// The capture lock, held until the capture ends, which `template_delete` and every other process read.
    _lock: CaptureLock,
    _reservation: ImageReservation,
}

impl PreparedCapture {
    /// The ID of the capture, which is also the transfer's and the record's.
    pub fn id(&self) -> &str {
        &self.job.id
    }

    /// The captured VM's name, which owns the transfer.
    pub fn vm(&self) -> &str {
        &self.job.vm
    }

    /// The captured VM's UUID.
    pub fn uuid(&self) -> &str {
        &self.job.uuid
    }

    /// Runs the capture on its own connection and returns the reply. `bytes` counts the bytes the copy took, once it
    /// has. Every failure deletes the volumes and the record the capture made and clears the mark, except a record
    /// that cannot be written as `ready`, which stays.
    ///
    /// # Errors
    ///
    /// Fails when a copy, the confirm step or the final record fails.
    pub fn run(self, hv: &Hypervisor, bytes: &AtomicU64) -> Result<String> {
        let config = hv.config();
        let mut io = LibvirtCapture::new(hv, config.clone(), &self.job, None, Some(bytes));
        let note = transfer(&mut io, &config, &self.job.name, &self.job)?;
        let allocated = io.allocated();
        Ok(capture_reply(&self.job, allocated, note.as_deref()))
    }

    /// Gives the capture up before it ran: deletes the record, which frees the name, and clears the mark. The lock and
    /// the reservation go when the capture drops.
    ///
    /// # Errors
    ///
    /// Fails with a note for the caller to give, when the record or the mark cannot be removed.
    pub fn cancel(self, hv: &Hypervisor) -> std::result::Result<(), String> {
        let config = hv.config();
        let mut io = LibvirtCapture::new(hv, config.clone(), &self.job, None, None);
        undo(&mut io, &config, &self.job.name)
    }
}

/// Checks a capture and claims its name, its space and the VM.
///
/// The management lock covers the whole of it: the VM is looked up and checked for a live mark, the capture lock is
/// taken, the facts are read and checked, the space is reserved, the VM is marked and the record is written in state
/// `building`. So two captures cannot claim one name or one VM, and a capture and an import cannot pass the caps
/// together.
///
/// # Errors
///
/// Fails on each refusal of `capture::check`, when the VM or the name cannot be used, when the capture lock is held, and
/// when the mark or the record cannot be written, which undoes both again.
pub fn prepare_capture(hv: &Hypervisor, request: NewCapture) -> Result<PreparedCapture> {
    let config = hv.config();
    let m = &config.manage;
    if !m.agent_templates {
        bail!("agents may not make templates: manage.agent_templates is off");
    }
    if !m.create {
        bail!("capturing a VM needs manage.create, which is off");
    }
    // The name is checked before the capture lock is taken, so that a refused name leaves no lock file.
    check_template_name(m, &request.name)?;
    let super::Changing { dom, guard } = lock_for_change(
        hv,
        super::Target::Managed(&request.vm),
        super::Checks::MarkAndJournal,
    )?;
    let Some(held) = guard else {
        // A VM without an owner element: no lock or mark may be taken for it, and nothing about it is read.
        return Err(capture::not_owned(&request.vm));
    };
    // Refused before anything is taken, while another import or capture copies: the rescan after it would fail anyway.
    hv.image_reservations.check_no_template_copy()?;
    let lock_path = HostProbe
        .lock_path(&request.name)
        .ok_or_else(|| anyhow!("cannot place the capture lock file for '{}': HOME is not an absolute path or the name is no file name", request.name))?;
    let lock = CaptureLock::take(&lock_path)?;
    let gathered = gather(hv, &config, &dom, &request.name)?;
    let plan = capture::check(&gathered.facts, &config)?;
    let reservation = reserve(
        &hv.image_reservations,
        &request.name,
        &plan,
        gathered.facts.pool.free,
    )?;
    require_stamps(&gathered.stamps, gathered.definition.uefi)?;
    let boot = gathered
        .facts
        .boot
        .as_ref()
        .context("the VM has no boot disk to capture")?;
    let source_volume = gathered
        .boot_volume
        .clone()
        .context("the boot disk has no volume in the disk pool")?;
    let bus = disk_bus(
        &gathered
            .definition
            .boot_disk()
            .context("the VM has no boot disk to capture")?
            .bus,
    )?;
    let id = uuid::Uuid::new_v4().simple().to_string();
    let now = now_epoch();
    let record = building_record(
        &gathered.definition,
        bus,
        &plan,
        &gathered.uuid,
        &id,
        request.seed,
        now,
    )?;
    let job = Job {
        id: id.clone(),
        vm: gathered.facts.vm.clone(),
        uuid: gathered.uuid.clone(),
        name: request.name.clone(),
        source_volume,
        source_vars: gathered
            .definition
            .uefi
            .then(|| volnames::vars_name(&gathered.facts.vm)),
        capacity: boot.capacity,
        disk_limit: plan.disk_limit,
        vars_limit: plan.vars_space,
        stamps: gathered.stamps.clone(),
        mark: Mark {
            template: request.name,
            capture_id: id,
            started: now,
            uid: HostProbe.uid(),
            lock_path: lock.path().to_path_buf(),
        },
        record,
        left_out: gathered.definition.left_out.clone(),
    };
    claim(
        &mut LibvirtCapture::new(hv, config.clone(), &job, Some(&held), None),
        &config,
        &job.name,
    )?;
    Ok(PreparedCapture {
        job,
        _lock: lock,
        _reservation: reservation,
    })
}

/// The libvirt side of `CaptureIo`. The private connection opens at the first copy, so that a failure to connect or to
/// find the pool fails that step like any other.
struct LibvirtCapture<'a> {
    hv: &'a Hypervisor,
    /// The config the capture took at its start, which every step uses.
    config: Arc<Config>,
    job: &'a Job,
    /// The management lock, when the caller holds it; a step that needs it takes it otherwise.
    held: Option<&'a Held>,
    /// Counts the bytes the copy took, for the transfer's progress.
    bytes: Option<&'a AtomicU64>,
    conn: Option<Connect>,
    /// The volumes this capture made, each with the handle it made it by.
    made: Vec<(String, StorageVol)>,
}

impl<'a> LibvirtCapture<'a> {
    fn new(
        hv: &'a Hypervisor,
        config: Arc<Config>,
        job: &'a Job,
        held: Option<&'a Held>,
        bytes: Option<&'a AtomicU64>,
    ) -> Self {
        Self {
            hv,
            config,
            job,
            held,
            bytes,
            conn: None,
            made: Vec::new(),
        }
    }

    /// The bytes allocated to the disk copy.
    fn allocated(&self) -> Option<u64> {
        self.made
            .first()
            .and_then(|(_, vol)| vol.get_info().ok())
            .map(|info| info.allocation)
    }

    /// The captured VM, looked up by UUID on the shared connection.
    fn domain(&self) -> Result<Domain> {
        self.hv.with_conn(|conn| {
            Domain::lookup_by_uuid_string(conn, &self.job.uuid)
                .map_err(|e| anyhow!("cannot find VM '{}': {}", self.job.vm, e.message()))
        })
    }
}

impl Drop for LibvirtCapture<'_> {
    fn drop(&mut self) {
        // The handles go before the connection they belong to.
        self.made.clear();
        if let Some(mut conn) = self.conn.take() {
            let _ = conn.close();
        }
    }
}

/// The private connection in `slot`, opened on first use.
fn private_conn<'c>(slot: &'c mut Option<Connect>, hv: &Hypervisor) -> Result<&'c Connect> {
    if slot.is_none() {
        *slot = Some(hv.open_private()?);
    }
    slot.as_ref().context("the private connection is not open")
}

/// The XML of a new volume `name` of `capacity` bytes and `format`, for a copy of another volume.
fn copy_xml(name: &str, capacity: u64, format: &str) -> String {
    format!(
        "<volume><name>{}</name><capacity unit='bytes'>{capacity}</capacity>\
         <target><format type='{format}'/></target></volume>",
        super::esc(name)
    )
}

impl CaptureIo for LibvirtCapture<'_> {
    fn set_mark(&mut self) -> Result<()> {
        let held = self
            .held
            .context("the capture mark is written under the management lock")?;
        let dom = self.domain()?;
        set_mark(self.hv, held, &dom, &self.job.mark)
    }

    fn write_building(&mut self) -> Result<()> {
        let m = &self.config.manage;
        self.hv.with_conn(|conn| {
            let pool = disk_pool(conn, m)?;
            record::write(
                &PoolStore { conn, pool: &pool },
                &self.job.name,
                &self.job.record,
            )
        })
    }

    fn discard_record(&mut self) -> std::result::Result<(), RecordLeft> {
        discard_claimed_record(self.hv, &self.config, &self.job.name)
    }

    fn copy_disk(&mut self) -> Result<u64> {
        let job = self.job;
        let conn = private_conn(&mut self.conn, self.hv)?;
        let pool = disk_pool(conn, &self.config.manage)?;
        let source = StorageVol::lookup_by_name(&pool, &job.source_volume).map_err(|e| {
            anyhow!(
                "cannot find the boot disk's volume '{}': {}",
                job.source_volume,
                e.message()
            )
        })?;
        let name = job.disk_volume();
        let copy =
            StorageVol::create_xml_from(&pool, &copy_xml(&name, job.capacity, "qcow2"), &source, 0)
                .map_err(|e| anyhow!("cannot copy the boot disk into '{name}': {}", e.message()))?;
        let allocation = copy
            .get_info()
            .map(|info| info.allocation)
            .map_err(|e| anyhow!("cannot read the size of the copy '{name}': {}", e.message()));
        // The check reads the copy's own first bytes, not libvirt's record of it, which goes stale after a copy and
        // cannot be refreshed while another copy runs (`image::verify_volume`).
        let verified = image::verify_volume(conn, &copy, Format::Qcow2)
            .with_context(|| format!("the copy '{name}' is not a standalone qcow2 volume"));
        self.made.push((name.clone(), copy));
        verified?;
        let allocation = allocation?;
        if let Some(bytes) = self.bytes {
            bytes.store(allocation, Ordering::Relaxed);
        }
        Ok(allocation)
    }

    fn copy_vars(&mut self) -> Result<u64> {
        let job = self.job;
        let (Some(source_name), Some(name)) = (&job.source_vars, job.vars_volume()) else {
            return Ok(0);
        };
        let conn = private_conn(&mut self.conn, self.hv)?;
        let pool = disk_pool(conn, &self.config.manage)?;
        let source = StorageVol::lookup_by_name(&pool, source_name).map_err(|e| {
            anyhow!(
                "cannot find the variables volume '{source_name}': {}",
                e.message()
            )
        })?;
        let capacity = source.get_info()?.capacity;
        // The source was checked at the mark; a guest cannot have grown it since, but the copy does not rest on that.
        capture::check_vars_capacity(source_name, capacity)?;
        // The target is raw whatever libvirt thinks the source is, and the copy is checked against what it holds.
        let copy =
            StorageVol::create_xml_from(&pool, &copy_xml(&name, capacity, "raw"), &source, 0)
                .map_err(|e| anyhow!("cannot copy the variables into '{name}': {}", e.message()))?;
        let info = copy
            .get_info()
            .map_err(|e| anyhow!("cannot read the size of the copy '{name}': {}", e.message()));
        let verified = image::verify_volume(conn, &copy, Format::Raw)
            .with_context(|| format!("the copy '{name}' is not a raw variables volume"));
        self.made.push((name.clone(), copy));
        let info = info?;
        capture::check_vars_capacity(&name, info.capacity)?;
        verified?;
        Ok(info.allocation)
    }

    fn confirm(&mut self) -> Result<()> {
        let job = self.job;
        let conn = private_conn(&mut self.conn, self.hv)?;
        let dom = Domain::lookup_by_uuid_string(conn, &job.uuid)
            .map_err(|e| anyhow!("cannot find VM '{}': {}", job.vm, e.message()))?;
        let pool = disk_pool(conn, &self.config.manage)?;
        let mtime = |volume: &str| -> Result<Option<String>> {
            let vol = StorageVol::lookup_by_name(&pool, volume)
                .map_err(|e| anyhow!("cannot find volume '{volume}': {}", e.message()))?;
            volume_mtime(&vol.get_xml_desc(0)?)
        };
        let observed = Observed {
            running: dom.is_active()?,
            disk: mtime(&job.source_volume)?,
            vars: job.source_vars.as_deref().map(mtime).transpose()?.flatten(),
        };
        unchanged(job, &observed)
    }

    fn publish(&mut self) -> std::result::Result<(), RecordLeft> {
        let job = self.job;
        let conn = private_conn(&mut self.conn, self.hv)
            .map_err(|e| RecordLeft::Failed(format!("{e:#}")))?;
        let pool = disk_pool(conn, &self.config.manage)
            .map_err(|e| RecordLeft::Failed(format!("{e:#}")))?;
        let mut ready = job.record.clone();
        ready.state = State::Ready;
        publish_record(&PoolStore { conn, pool: &pool }, &job.name, &job.id, &ready)
    }

    fn delete_volumes(&mut self) -> Vec<(String, String)> {
        let mut stays = Vec::new();
        for (name, vol) in self.made.drain(..) {
            if let Err(why) = delete_by_handle(&vol) {
                stays.push((name, why));
            }
        }
        stays
    }

    fn delete_record(&mut self) -> std::result::Result<(), RecordLeft> {
        delete_record(self.hv, &self.config, &self.job.name, &self.job.id)
    }

    fn clear_mark(&mut self) -> Result<()> {
        let own;
        let held = match self.held {
            Some(held) => held,
            None => {
                own = lock_for_create(self.hv)?;
                &own
            }
        };
        let dom = self.domain()?;
        let owner = owner_in_domain_xml(&inactive_xml(&dom)?)?;
        // Only this capture's own mark goes: another capture may hold the VM by now, or an operator may have changed it.
        let ours = owner.and_then(|o| o.capturing).is_some_and(|value| {
            Mark::decode(&value).is_ok_and(|mark| mark.capture_id == self.job.id)
        });
        if ours {
            super::clear_mark(self.hv, held, &dom)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::capture::{CopyBound, FirmwareRecord};
    use crate::config::SecureBoot;
    use crate::transfer::{Owner, Transfers};

    fn config() -> Config {
        Config::default()
    }

    /// A fake whose steps log their name and fail on request.
    #[derive(Default)]
    struct Fake {
        log: RefCell<Vec<&'static str>>,
        /// The steps that fail.
        fail: Vec<&'static str>,
        /// The volumes `delete_volumes` cannot delete.
        stays: Vec<(String, String)>,
        publish_left: Option<RecordLeft>,
        record_left: Option<RecordLeft>,
        /// The bytes the copies report as allocated.
        disk_bytes: u64,
        vars_bytes: u64,
    }

    impl Fake {
        fn failing(step: &'static str) -> Self {
            Self {
                fail: vec![step],
                ..Self::default()
            }
        }

        fn step(&self, name: &'static str) -> Result<()> {
            self.log.borrow_mut().push(name);
            if self.fail.contains(&name) {
                bail!("{name} failed");
            }
            Ok(())
        }

        fn calls(&self) -> Vec<&'static str> {
            self.log.borrow().clone()
        }
    }

    impl CaptureIo for Fake {
        fn set_mark(&mut self) -> Result<()> {
            self.step("set_mark")
        }
        fn write_building(&mut self) -> Result<()> {
            self.step("write_building")
        }
        fn discard_record(&mut self) -> std::result::Result<(), RecordLeft> {
            self.step("discard_record")
                .map_err(|e| RecordLeft::Failed(e.to_string()))
        }
        fn copy_disk(&mut self) -> Result<u64> {
            self.step("copy_disk").map(|()| self.disk_bytes)
        }
        fn copy_vars(&mut self) -> Result<u64> {
            self.step("copy_vars").map(|()| self.vars_bytes)
        }
        fn confirm(&mut self) -> Result<()> {
            self.step("confirm")
        }
        fn publish(&mut self) -> std::result::Result<(), RecordLeft> {
            self.log.borrow_mut().push("publish");
            match self.publish_left.take() {
                Some(left) => Err(left),
                None => Ok(()),
            }
        }
        fn delete_volumes(&mut self) -> Vec<(String, String)> {
            self.log.borrow_mut().push("delete_volumes");
            self.stays.clone()
        }
        fn delete_record(&mut self) -> std::result::Result<(), RecordLeft> {
            self.log.borrow_mut().push("delete_record");
            match self.record_left.take() {
                Some(left) => Err(left),
                None if self.fail.contains(&"delete_record") => {
                    Err(RecordLeft::Failed("delete_record failed".into()))
                }
                None => Ok(()),
            }
        }
        fn clear_mark(&mut self) -> Result<()> {
            self.step("clear_mark")
        }
    }

    fn definition(uefi: bool) -> Definition {
        Definition {
            uefi,
            machine: "pc-q35-9.2".into(),
            windows: false,
            memory_mib: 2048,
            vcpus: 2,
            tpm: false,
            hibernate: false,
            secure_boot: if uefi {
                SecureBoot::On
            } else {
                SecureBoot::Off
            },
            disks: Vec::new(),
            left_out: Vec::new(),
        }
    }

    fn plan(uefi: bool) -> Plan {
        Plan {
            boot_target: "vda".into(),
            space: (3 << 30) + if uefi { 8 << 20 } else { 0 },
            disk_space: 3 << 30,
            disk_limit: CopyLimit {
                bytes: 4 << 30,
                bound: CopyBound::DiskSize,
            },
            vars_space: if uefi { 8 << 20 } else { 0 },
            firmware: uefi.then(|| FirmwareRecord {
                code: "/usr/share/OVMF/OVMF_CODE_4M.ms.fd".into(),
                sha256: "ab".repeat(32),
            }),
        }
    }

    fn job(uefi: bool) -> Job {
        let record = building_record(
            &definition(uefi),
            DiskBus::Virtio,
            &plan(uefi),
            "5f6a0f8e-3c3e-4f0c-9b53-0d5d6f1c2a11",
            "cap1",
            None,
            1_800_000_000,
        )
        .unwrap();
        Job {
            id: "cap1".into(),
            vm: "t-src".into(),
            uuid: "5f6a0f8e-3c3e-4f0c-9b53-0d5d6f1c2a11".into(),
            name: "t-new".into(),
            source_volume: "t-src.qcow2".into(),
            source_vars: uefi.then(|| "t-src.vars".into()),
            capacity: 8 << 30,
            disk_limit: plan(uefi).disk_limit,
            vars_limit: if uefi { 8 << 20 } else { 0 },
            stamps: Stamps {
                disk: Some("1.5".into()),
                vars: uefi.then(|| "2.5".into()),
            },
            mark: Mark {
                template: "t-new".into(),
                capture_id: "cap1".into(),
                started: 1_800_000_000,
                uid: 1000,
                lock_path: "/home/me/.cache/virtmanager-mcp/capture-17.lock".into(),
            },
            record,
            left_out: Vec::new(),
        }
    }

    #[test]
    fn a_full_capture_marks_claims_copies_confirms_publishes_and_clears_in_that_order() {
        let (config, job) = (config(), job(true));
        let mut io = Fake::default();
        claim(&mut io, &config, "t-new").unwrap();
        assert_eq!(io.calls(), ["set_mark", "write_building"]);
        let note = transfer(&mut io, &config, "t-new", &job).unwrap();
        assert_eq!(note, None);
        assert_eq!(
            io.calls(),
            [
                "set_mark",
                "write_building",
                "copy_disk",
                "copy_vars",
                "confirm",
                "publish",
                "clear_mark"
            ],
            "nothing is deleted on the way"
        );
    }

    #[test]
    fn a_failure_at_any_step_of_the_transfer_deletes_the_volumes_then_the_record_and_clears_the_mark()
     {
        let (config, job) = (config(), job(true));
        for (step, before) in [
            ("copy_disk", vec!["copy_disk"]),
            ("copy_vars", vec!["copy_disk", "copy_vars"]),
            ("confirm", vec!["copy_disk", "copy_vars", "confirm"]),
        ] {
            let mut io = Fake::failing(step);
            let err = transfer(&mut io, &config, "t-new", &job).unwrap_err();
            let mut expected = before;
            expected.extend(["delete_volumes", "delete_record", "clear_mark"]);
            assert_eq!(io.calls(), expected, "failing {step}");
            assert!(
                format!("{err:#}").contains(&format!("{step} failed")),
                "{step}: {err:#}"
            );
            assert!(!io.calls().contains(&"publish"), "{step} must not publish");
        }
    }

    #[test]
    fn a_copy_that_takes_more_than_its_limit_is_abandoned_like_a_failed_step() {
        let (config, job) = (config(), job(true));
        let limit = job.disk_limit.bytes;
        // The boot disk's copy at its limit passes, one byte over is abandoned before the variables are copied.
        let mut io = Fake {
            disk_bytes: limit,
            vars_bytes: 8 << 20,
            ..Fake::default()
        };
        transfer(&mut io, &config, "t-new", &job).unwrap();
        let mut io = Fake {
            disk_bytes: limit + 1,
            ..Fake::default()
        };
        let err = format!(
            "{:#}",
            transfer(&mut io, &config, "t-new", &job).unwrap_err()
        );
        assert_eq!(
            io.calls(),
            ["copy_disk", "delete_volumes", "delete_record", "clear_mark"]
        );
        assert!(
            err.contains("the boot disk's copy")
                && err.contains("more than the 4.00 GiB")
                && err.contains("copy of this disk can take"),
            "{err}"
        );
        // The variables' copy has no margin: its bytes may not pass the bound the plan counted.
        let mut io = Fake {
            vars_bytes: (8 << 20) + 1,
            ..Fake::default()
        };
        let err = format!(
            "{:#}",
            transfer(&mut io, &config, "t-new", &job).unwrap_err()
        );
        assert_eq!(
            io.calls(),
            [
                "copy_disk",
                "copy_vars",
                "delete_volumes",
                "delete_record",
                "clear_mark"
            ]
        );
        assert!(
            err.contains("the variables' copy") && err.contains("a variables file may hold"),
            "{err}"
        );
    }

    #[test]
    fn a_copy_over_the_room_under_the_template_cap_is_abandoned_naming_the_cap() {
        let (config, mut job) = (config(), job(false));
        job.disk_limit = CopyLimit {
            bytes: 2 << 30,
            bound: CopyBound::TemplateCap(10),
        };
        let mut io = Fake {
            disk_bytes: (2 << 30) + 1,
            ..Fake::default()
        };
        let err = format!(
            "{:#}",
            transfer(&mut io, &config, "t-new", &job).unwrap_err()
        );
        assert_eq!(
            io.calls(),
            ["copy_disk", "delete_volumes", "delete_record", "clear_mark"]
        );
        assert!(
            err.contains("manage.max_template_gib = 10") && !err.contains("quarter"),
            "{err}"
        );
    }

    #[test]
    fn a_volume_that_cannot_be_deleted_keeps_the_record_and_the_error_names_the_way_to_remove_both()
    {
        let config = config();
        let job = job(true);
        let mut io = Fake::failing("confirm");
        io.stays = vec![("tpl@t-new.qcow2".into(), "busy".into())];
        let err = format!(
            "{:#}",
            transfer(&mut io, &config, "t-new", &job).unwrap_err()
        );
        assert!(!io.calls().contains(&"delete_record"), "{:?}", io.calls());
        assert_eq!(io.calls().last(), Some(&"clear_mark"));
        assert!(
            err.contains("confirm failed")
                && err.contains("'tpl@t-new.qcow2'")
                && err.contains("busy")
                && err.contains("tpl@t-new.meta")
                && err.contains("virsh"),
            "{err}"
        );
    }

    #[test]
    fn a_record_and_a_mark_that_stay_after_a_failed_capture_are_named() {
        let (config, job) = (config(), job(false));
        let mut io = Fake::failing("clear_mark");
        io.record_left = Some(RecordLeft::Failed("pool busy".into()));
        io.fail.push("copy_disk");
        let err = format!(
            "{:#}",
            transfer(&mut io, &config, "t-new", &job).unwrap_err()
        );
        assert!(err.contains("copy_disk failed"), "{err}");
        assert!(
            err.contains("tpl@t-new.meta") && err.contains("pool busy"),
            "{err}"
        );
        assert!(
            err.contains("capture mark stays") && err.contains("clear_mark failed"),
            "{err}"
        );
    }

    #[test]
    fn a_record_that_cannot_be_written_as_ready_stays_with_the_volumes_and_the_mark_is_cleared() {
        let (config, job) = (config(), job(true));
        let mut io = Fake {
            publish_left: Some(RecordLeft::Failed("no space".into())),
            fail: vec!["clear_mark"],
            ..Fake::default()
        };
        let err = format!(
            "{:#}",
            transfer(&mut io, &config, "t-new", &job).unwrap_err()
        );
        assert_eq!(
            io.calls(),
            ["copy_disk", "copy_vars", "confirm", "publish", "clear_mark"],
            "no volume is deleted"
        );
        for part in [
            "could not be written",
            "no space",
            "tpl@t-new.qcow2",
            "tpl@t-new.vars",
            "tpl@t-new.meta",
            "capture mark stays",
        ] {
            assert!(err.contains(part), "{part}: {err}");
        }
        // A record that another capture owns is not touched, and only the volumes this one made are named.
        let mut io = Fake {
            publish_left: Some(RecordLeft::NotMine(
                "the record belongs to another import or capture".into(),
            )),
            ..Fake::default()
        };
        let err = format!(
            "{:#}",
            transfer(&mut io, &config, "t-new", &job).unwrap_err()
        );
        assert!(
            err.contains("another import or capture") && err.contains("vol-delete"),
            "{err}"
        );
        assert!(!err.contains("tpl@t-new.meta"), "{err}");
    }

    #[test]
    fn a_mark_that_cannot_be_cleared_after_a_good_capture_is_a_note_not_a_failure() {
        let (config, job) = (config(), job(false));
        let mut io = Fake::failing("clear_mark");
        let note = transfer(&mut io, &config, "t-new", &job).unwrap();
        assert!(note.unwrap().contains("capture mark stays"));
        assert!(!io.calls().contains(&"delete_volumes"));
    }

    #[test]
    fn a_claim_that_cannot_mark_the_vm_does_nothing_else() {
        let config = config();
        let mut io = Fake::failing("set_mark");
        assert!(claim(&mut io, &config, "t-new").is_err());
        assert_eq!(io.calls(), ["set_mark"]);
    }

    #[test]
    fn a_claim_that_cannot_write_its_record_discards_it_and_clears_the_mark() {
        let config = config();
        let mut io = Fake::failing("write_building");
        let err = claim(&mut io, &config, "t-new").unwrap_err();
        assert_eq!(
            io.calls(),
            ["set_mark", "write_building", "discard_record", "clear_mark"]
        );
        assert_eq!(format!("{err:#}"), "write_building failed");
        // What cannot be undone is named.
        let mut io = Fake::failing("write_building");
        io.fail.extend(["discard_record", "clear_mark"]);
        let err = format!("{:#}", claim(&mut io, &config, "t-new").unwrap_err());
        assert!(
            err.contains("write_building failed")
                && err.contains("tpl@t-new.meta")
                && err.contains("capture mark stays"),
            "{err}"
        );
    }

    #[test]
    fn giving_a_claim_up_deletes_the_record_and_clears_the_mark() {
        let config = config();
        let mut io = Fake::default();
        undo(&mut io, &config, "t-new").unwrap();
        assert_eq!(io.calls(), ["delete_record", "clear_mark"]);
        let mut io = Fake::failing("clear_mark");
        io.record_left = Some(RecordLeft::NotMine(
            "belongs to another import or capture".into(),
        ));
        let note = undo(&mut io, &config, "t-new").unwrap_err();
        assert!(
            note.contains("another import or capture") && note.contains("capture mark stays"),
            "{note}"
        );
    }

    #[test]
    fn a_transfer_that_cannot_start_rolls_the_claim_back_and_never_runs_the_capture() {
        // `max_transfers` reached: the table refuses, and `cancel` gets the item instead of `work`.
        let transfers = Transfers::default();
        let config = config();
        let io = RefCell::new(Fake::default());
        let ran = RefCell::new(false);
        let outcome = transfers.start_owned(
            "id1".into(),
            Owner {
                vm: "t-src".into(),
                uuid: "u".into(),
            },
            0,
            (),
            |(), _| {
                // Never runs; a thread would set this.
                Ok(String::new())
            },
            |()| {
                *ran.borrow_mut() = true;
                undo(&mut *io.borrow_mut(), &config, "t-new").unwrap();
            },
        );
        assert!(outcome.is_err());
        assert!(*ran.borrow(), "cancel ran");
        assert_eq!(io.borrow().calls(), ["delete_record", "clear_mark"]);
    }

    #[test]
    fn the_record_takes_hardware_machine_bus_and_firmware_from_the_definition_and_the_seed_from_the_call()
     {
        let mut def = definition(true);
        def.tpm = true;
        def.hibernate = true;
        def.secure_boot = SecureBoot::Setup;
        let rec = building_record(
            &def,
            DiskBus::Sata,
            &plan(true),
            "uuid-1",
            "cap9",
            Some(Seed::None),
            42,
        )
        .unwrap();
        assert_eq!(rec.origin, Source::Captured);
        assert_eq!(rec.state, State::Building);
        assert_eq!(rec.capture_id, "cap9");
        assert_eq!(rec.vm_uuid.as_deref(), Some("uuid-1"));
        assert_eq!((rec.os, rec.firmware), (GuestOs::Linux, Firmware::Uefi));
        assert_eq!(rec.machine, "pc-q35-9.2");
        assert_eq!(rec.disk_bus, DiskBus::Sata);
        assert_eq!(
            rec.firmware_code.as_deref(),
            Some("/usr/share/OVMF/OVMF_CODE_4M.ms.fd")
        );
        assert_eq!(rec.firmware_sha256, Some("ab".repeat(32)));
        assert_eq!(rec.secure_boot, SecureBoot::Setup);
        assert!(rec.tpm && rec.hibernate);
        assert_eq!((rec.memory_mib, rec.vcpus), (Some(2048), Some(2)));
        assert_eq!((rec.seed, rec.created), (Seed::None, 42));
        // BIOS: no firmware record. Linux defaults to a seed disk, Windows to none.
        let bios = building_record(
            &definition(false),
            DiskBus::Virtio,
            &plan(false),
            "u",
            "c",
            None,
            1,
        )
        .unwrap();
        assert_eq!(
            (bios.firmware, bios.firmware_code, bios.seed),
            (Firmware::Bios, None, Seed::Nocloud)
        );
        let mut win = definition(false);
        win.windows = true;
        let win = building_record(&win, DiskBus::Virtio, &plan(false), "u", "c", None, 1).unwrap();
        assert_eq!((win.os, win.seed), (GuestOs::Windows, Seed::None));
    }

    #[test]
    fn a_vm_no_record_can_describe_is_refused() {
        let mut tiny = definition(false);
        tiny.memory_mib = 128;
        let err =
            building_record(&tiny, DiskBus::Virtio, &plan(false), "u", "c", None, 1).unwrap_err();
        assert!(format!("{err:#}").contains("cannot be recorded"), "{err:#}");
        let mut no_cpu = definition(false);
        no_cpu.vcpus = 0;
        assert!(
            building_record(&no_cpu, DiskBus::Virtio, &plan(false), "u", "c", None, 1).is_err()
        );
    }

    #[test]
    fn the_confirm_step_fails_on_a_started_vm_and_on_a_changed_disk_or_variables_time() {
        let job = job(true);
        let same = || Observed {
            running: false,
            disk: Some("1.5".into()),
            vars: Some("2.5".into()),
        };
        unchanged(&job, &same()).unwrap();
        let err = |now: Observed| format!("{:#}", unchanged(&job, &now).unwrap_err());
        let started = err(Observed {
            running: true,
            ..same()
        });
        assert!(started.contains("'t-src' was started"), "{started}");
        let disk = err(Observed {
            disk: Some("1.6".into()),
            ..same()
        });
        assert!(
            disk.contains("boot disk 't-src.qcow2'") && disk.contains("changed"),
            "{disk}"
        );
        let vars = err(Observed {
            vars: Some("2.6".into()),
            ..same()
        });
        assert!(
            vars.contains("variables 't-src.vars'") && vars.contains("changed"),
            "{vars}"
        );
        // A time that vanished is a change too, and a BIOS VM has no variables to compare.
        assert!(
            err(Observed {
                disk: None,
                ..same()
            })
            .contains("changed")
        );
        assert!(
            err(Observed {
                vars: None,
                ..same()
            })
            .contains("variables")
        );
        let bios = self::job(false);
        unchanged(
            &bios,
            &Observed {
                vars: None,
                ..same()
            },
        )
        .unwrap();
    }

    #[test]
    fn the_capture_needs_the_times_the_confirm_step_compares() {
        let both = Stamps {
            disk: Some("1".into()),
            vars: Some("2".into()),
        };
        require_stamps(&both, true).unwrap();
        let no_vars = Stamps {
            disk: Some("1".into()),
            vars: None,
        };
        require_stamps(&no_vars, false).unwrap();
        assert!(format!("{:#}", require_stamps(&no_vars, true).unwrap_err()).contains("variables"));
        let none = Stamps {
            disk: None,
            vars: None,
        };
        assert!(format!("{:#}", require_stamps(&none, false).unwrap_err()).contains("boot disk"));
    }

    #[test]
    fn the_capture_reservation_is_checked_against_every_copy_counts_in_the_cap_and_holds_the_name()
    {
        let reservations = Reservations::default();
        let free = 10 << 30;
        let plan = plan(false);
        // A VM copy in flight leaves 5 GiB; the capture needs 3 GiB.
        let vm_copy = reservations.reserve(5 << 30, free, |_| Ok(())).unwrap();
        let first = reserve(&reservations, "t-new", &plan, free).unwrap();
        assert!(reservations.holds_template("t-new") && !reservations.holds_template("t-other"));
        assert_eq!(
            reservations.template_bytes(),
            3 << 30,
            "the VM copy does not count toward the template cap"
        );
        // Another capture is refused while this one copies, whatever the free space.
        let err = reserve(&reservations, "t-more", &plan, free).unwrap_err();
        assert!(
            format!("{err:#}").contains("another import or capture is copying a template"),
            "{err:#}"
        );
        drop(first);
        assert!(!reservations.holds_template("t-new"));
        assert_eq!(reservations.template_bytes(), 0);
        // The VM copy still holds 5 of the 10 GiB, so a capture of 6 does not fit beside it.
        let big = Plan {
            space: 6 << 30,
            ..plan.clone()
        };
        let err = reserve(&reservations, "t-big", &big, free).unwrap_err();
        assert!(
            format!("{err:#}").contains("another image copy is running"),
            "{err:#}"
        );
        reserve(&reservations, "t-more", &plan, free).unwrap();
        drop(vm_copy);
    }

    #[test]
    fn the_reply_names_the_disk_the_hardware_what_was_left_out_and_a_mark_that_stays() {
        let mut job = job(true);
        job.left_out = vec!["a host device (usb)".into()];
        job.record.tpm = true;
        let reply = capture_reply(&job, Some(3 << 30), None);
        for part in [
            "captured VM 't-src' as template 't-new' (id cap1)",
            "8.00 GiB qcow2 disk holding 3.00 GiB of data",
            ", UEFI",
            ", TPM",
            "seed nocloud",
            "create_vm_from_template",
            "left out of the template: a host device (usb)",
        ] {
            assert!(reply.contains(part), "{part}: {reply}");
        }
        assert!(!reply.contains("capture mark"));
        let with_note = capture_reply(&job, None, Some("the capture mark stays"));
        assert!(
            with_note.ends_with("; the capture mark stays") && !with_note.contains("holding"),
            "{with_note}"
        );
    }

    #[test]
    fn a_copy_of_a_volume_is_described_by_name_capacity_and_format_with_no_backing_store() {
        let xml = copy_xml("tpl@t-new.qcow2", 8 << 30, "qcow2");
        assert!(xml.contains("<name>tpl@t-new.qcow2</name>"), "{xml}");
        assert!(
            xml.contains("<capacity unit='bytes'>8589934592</capacity>"),
            "{xml}"
        );
        assert!(
            xml.contains("format type='qcow2'") && !xml.contains("backingStore"),
            "{xml}"
        );
    }
}
