//! `template_create` with an image: an agent imports a file from the share as a template.
//!
//! Importing runs in two parts. `prepare_import` runs in the tool call, under the manage lock: it checks the request,
//! the caps and the space, reserves the space, and writes the template's record in state `building`, which claims the
//! name. The returned `PreparedImport` then runs as a background transfer: it makes the disk volume, uploads the image
//! sparsely, checks the volume and writes the record as `ready`. A failure deletes what the import made. Capture
//! (unit 19) will share the record and the caps.

use std::collections::BTreeSet;
use std::sync::atomic::AtomicU64;

use anyhow::{Context, Result, anyhow, bail};
use virt::connect::Connect;
use virt::error::ErrorNumber;
use virt::storage_vol::StorageVol;

use super::{
    LibvirtStage, check_memory, check_secure_boot, check_vcpus, delete_by_handle, disk_pool,
    lock_for_create, now_epoch, open_checked, orphan_note, pool_dir, stage_volume,
};
use crate::config::{Config, Firmware, GuestOs, Manage, SecureBoot, Seed, is_hostname};
use crate::hypervisor::Hypervisor;
use crate::image::{self, Format, ImageReservation, Source};
use crate::record::{self, DiskBus, PoolStore, Record, RecordStore, State};
use crate::shutdown::{Busy, Shutdown};
use crate::templates;
use crate::volnames;

const GIB: u64 = 1 << 30;

/// The machine type a VM made from a template gets. The record names it for a capture, which reads it from the VM.
const MACHINE: &str = "q35";

/// An import request, as the tool receives it.
#[derive(Debug, Clone)]
pub struct NewTemplate {
    pub name: String,
    /// Path of the image inside `host_share_dirs`.
    pub image: String,
    /// Treat the image as raw, and refuse one that starts with the qcow2 magic.
    pub forced_raw: bool,
    pub os: GuestOs,
    pub firmware: Firmware,
    pub secure_boot: SecureBoot,
    pub tpm: bool,
    /// `None` leaves the memory to the default of each VM made from the template.
    pub memory_mib: Option<u64>,
    /// `None` leaves the vCPUs to the default of each VM made from the template.
    pub vcpus: Option<u32>,
    /// `None` takes the default of the operating system: a seed disk for Linux, none for Windows.
    pub seed: Option<Seed>,
    pub hibernate: bool,
}

/// What an import needs to know about the pool, read under the manage lock.
#[derive(Debug, Default)]
pub(crate) struct PoolFacts {
    /// Every volume named `tpl@…` in the pool, with the bytes allocated to it.
    pub(crate) template_volumes: Vec<(String, u64)>,
    /// What an unprivileged user can still write on the pool's filesystem.
    pub(crate) free: u64,
}

/// What the image is, as `image::open_source` measured it.
#[derive(Debug, Clone, Copy, Default)]
struct ImageSize {
    virtual_size: u64,
    /// The data the file held when it was checked.
    data_len: u64,
    /// The bytes beyond `data_len` that the upload sends as data whatever they hold: the start of a qcow2 image.
    dense: u64,
}

impl ImageSize {
    fn of(source: &Source) -> Self {
        Self {
            virtual_size: source.checked.virtual_size,
            data_len: source.data_len,
            // `Source::plan` adds the start of a qcow2 image to a budget; its difference from a budget of 0 is that start.
            dense: source.plan(0).budget,
        }
    }
}

/// The extensions of the volumes that belong to a template, which `volnames` derives from its name.
const TEMPLATE_EXTENSIONS: [&str; 4] = [".qcow2", ".img", ".vars", ".meta"];

/// The names of the volumes a template of this name would own.
fn template_volume_names(name: &str) -> [String; 4] {
    [
        volnames::template_qcow2_name(name),
        volnames::template_raw_name(name),
        volnames::template_vars_name(name),
        volnames::template_meta_name(name),
    ]
}

/// The template a volume name belongs to, if it has the form of one.
fn template_of(volume: &str) -> Option<&str> {
    let rest = volume.strip_prefix("tpl@")?;
    TEMPLATE_EXTENSIONS
        .iter()
        .find_map(|ext| rest.strip_suffix(ext))
        .filter(|name| !name.is_empty())
}

/// What the agent-made templates in the pool take: how many there are, finished or not, and the bytes allocated to
/// their volumes.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Usage {
    pub(crate) templates: usize,
    pub(crate) bytes: u64,
}

pub(crate) fn usage_of(volumes: &[(String, u64)]) -> Usage {
    let mut names = BTreeSet::new();
    let mut bytes = 0u64;
    for (volume, allocated) in volumes {
        if let Some(name) = template_of(volume) {
            names.insert(name);
            bytes = bytes.saturating_add(*allocated);
        }
    }
    Usage {
        templates: names.len(),
        bytes,
    }
}

/// Refuses a template name that is no hostname or that a template in the server's config uses. An import and a
/// capture share it, so that neither can claim a name the other would refuse.
///
/// # Errors
///
/// Fails on a name that is no hostname, and on one that is a config template's.
pub(crate) fn check_template_name(m: &Manage, name: &str) -> Result<()> {
    if !is_hostname(name) {
        bail!(
            "a template name uses lowercase letters, digits and hyphens, starts with a letter, does not end with a \
             hyphen and has at most 63 characters; '{name}' does not"
        );
    }
    if m.templates.contains_key(name) {
        bail!("'{name}' is the name of a template in the server's config; choose another name");
    }
    Ok(())
}

/// Checks what the request says before anything is opened: the name, the hardware and the switch.
///
/// # Errors
///
/// Fails on a name that is no hostname or that a config template uses, on a hardware value above a limit and on a
/// Secure Boot mode that needs UEFI, and when agents may not make templates.
fn check_request(m: &Manage, t: &NewTemplate) -> Result<()> {
    if !m.agent_templates {
        bail!("agents may not make templates: manage.agent_templates is off");
    }
    check_template_name(m, &t.name)?;
    check_secure_boot(t.firmware == Firmware::Uefi, t.secure_boot)?;
    if let Some(mib) = t.memory_mib {
        check_memory(m, mib)?;
    }
    if let Some(vcpus) = t.vcpus {
        check_vcpus(m, vcpus)?;
    }
    Ok(())
}

/// Refuses a name whose template volumes are in the pool already. A record means a template exists or is being made;
/// any other volume is what an earlier crash left, and the refusal names the command that removes it.
///
/// # Errors
///
/// Fails when the pool holds a volume of the template's name.
pub(crate) fn check_name_free(
    config: &Config,
    volumes: &[(String, u64)],
    name: &str,
) -> Result<()> {
    let meta = volnames::template_meta_name(name);
    let has = |volume: &str| volumes.iter().any(|(v, _)| v == volume);
    if has(&meta) {
        bail!(
            "a template named '{name}' exists already, or is being made; list_templates shows it, finished or not"
        );
    }
    let (uri, pool) = (&config.uri, &config.manage.disk_pool);
    if let Some(volume) = template_volume_names(name).iter().find(|v| has(v)) {
        bail!(
            "volume '{volume}' is in the disk pool '{pool}' without a record, and the template '{name}' would claim \
             its name; nothing was created. A volume left by an earlier crash is neither reused nor deleted here: \
             remove it with: virsh -c {uri} vol-delete --pool {pool} {volume}"
        );
    }
    Ok(())
}

/// Refuses a disk whose virtual size is above `manage.max_disk_gib`, which no VM made from the template could have
/// under the current config. An import and a capture share it. `whose` names the disk in the message, such as "the
/// image's".
///
/// # Errors
///
/// Fails, with the numbers, when `virtual_size` is above the cap.
pub(crate) fn check_virtual_size(m: &Manage, virtual_size: u64, whose: &str) -> Result<()> {
    if virtual_size > m.max_disk_gib.saturating_mul(GIB) {
        bail!(
            "{whose} virtual size is {} GiB, above manage.max_disk_gib = {}",
            image::gib_text(virtual_size),
            m.max_disk_gib
        );
    }
    Ok(())
}

/// Refuses another template when the pool holds `manage.max_templates` already. Every template with a volume counts,
/// a half-built one and one with no record included.
///
/// # Errors
///
/// Fails, with the numbers, when `used` reaches the cap.
pub(crate) fn check_template_count(m: &Manage, used: &Usage) -> Result<()> {
    if used.templates >= m.max_templates as usize {
        bail!(
            "the pool already holds {} agent-made templates (manage.max_templates = {}); delete one first",
            used.templates,
            m.max_templates
        );
    }
    Ok(())
}

/// `manage.max_template_gib` in bytes.
pub(crate) fn template_cap(m: &Manage) -> u64 {
    m.max_template_gib.saturating_mul(GIB)
}

/// Refuses `send` more bytes when the templates on disk, the imports in flight and `send` pass
/// `manage.max_template_gib`. `holds` says what the new template holds, as one phrase for the message.
///
/// The cap counts the reservations of the imports in flight too, so two imports that start together cannot each
/// pass it on what is on disk. An import that has written some of its data is counted twice, once in `used` and once in
/// `in_flight`, which errs on the safe side.
///
/// # Errors
///
/// Fails, with the numbers, when the sum is above the cap.
pub(crate) fn check_template_space(
    m: &Manage,
    used: &Usage,
    in_flight: u64,
    send: u64,
    holds: &str,
) -> Result<()> {
    let cap = template_cap(m);
    if used.bytes.saturating_add(in_flight).saturating_add(send) > cap {
        bail!(
            "the agent-made templates occupy {} GiB, imports that are running have reserved {} GiB, and {holds}, \
             together above manage.max_template_gib = {}",
            image::gib_text(used.bytes),
            image::gib_text(in_flight),
            m.max_template_gib
        );
    }
    Ok(())
}

/// Refuses `send` bytes that do not fit the `free` bytes an ordinary user can still write on the pool's filesystem.
///
/// # Errors
///
/// Fails, with the numbers, when `send` is above `free`.
pub(crate) fn check_pool_free(send: u64, free: u64, holds: &str) -> Result<()> {
    if send > free {
        bail!(
            "{holds}, and the disk pool's filesystem has {} GiB free for an ordinary user",
            image::gib_text(free)
        );
    }
    Ok(())
}

/// What `plan_import` allows an import.
#[derive(Debug, PartialEq, Eq)]
struct ImportPlan {
    /// The data the check measured, which `Source::plan` turns into the upload's hard stop by adding the start of a
    /// qcow2 image. A file with more data than it had at the check fails the upload.
    budget: u64,
    /// The space the import holds against the copies that run beside it, which is the most its upload may send: the
    /// budget and the qcow2 start.
    reserve: u64,
}

/// Checks an image against the caps and the free space. Imports count toward neither `manage.max_vms` nor
/// `limits.max_disk_image_gib`, which belongs to the copy that runs inside a `create_vm` call. `in_flight` is the bytes
/// that the imports running may still write, from `Reservations::template_bytes`, because their volumes show little
/// allocation on disk yet.
///
/// # Errors
///
/// Fails, with the numbers, when the name is taken, the pool holds `manage.max_templates` templates, the image's virtual
/// size is above `manage.max_disk_gib`, the templates, the imports running and the image's data would pass
/// `manage.max_template_gib`, or the data does not fit the free space.
fn plan_import(
    config: &Config,
    facts: &PoolFacts,
    size: ImageSize,
    name: &str,
    in_flight: u64,
) -> Result<ImportPlan> {
    let m = &config.manage;
    check_name_free(config, &facts.template_volumes, name)?;
    let used = usage_of(&facts.template_volumes);
    check_template_count(m, &used)?;
    check_virtual_size(m, size.virtual_size, "the image's")?;
    // What the upload may send: the data the check found, and the start of a qcow2 image that goes as data whatever
    // it holds.
    let send = size.data_len.saturating_add(size.dense);
    let holds = format!(
        "the image holds {} GiB of data",
        image::gib_text(size.data_len)
    );
    check_template_space(m, &used, in_flight, send, &holds)?;
    check_pool_free(send, facts.free, &holds)?;
    Ok(ImportPlan {
        budget: size.data_len,
        reserve: send,
    })
}

/// The seed a template gets when its maker names none: a seed disk for Linux, none for Windows.
pub(super) fn default_seed(os: GuestOs) -> Seed {
    match os {
        GuestOs::Linux => Seed::Nocloud,
        GuestOs::Windows => Seed::None,
    }
}

/// The record of a template in state `building`, which claims its name until the upload ends.
fn building_record(t: &NewTemplate, id: &str, now: u64) -> Record {
    Record {
        origin: record::Source::Imported,
        state: State::Building,
        capture_id: id.to_string(),
        vm_uuid: None,
        os: t.os,
        machine: MACHINE.to_string(),
        disk_bus: DiskBus::Virtio,
        firmware: t.firmware,
        firmware_code: None,
        firmware_sha256: None,
        secure_boot: t.secure_boot,
        tpm: t.tpm,
        memory_mib: t.memory_mib,
        vcpus: t.vcpus,
        seed: t.seed.unwrap_or(default_seed(t.os)),
        hibernate: t.hibernate,
        created: now,
    }
}

/// The firmware, Secure Boot mode, TPM and hibernation a record holds, as the words that follow a template's size in a
/// reply, each led by a comma.
pub(super) fn hardware_words(record: &Record) -> String {
    let mut out = String::from(match (record.firmware, record.secure_boot) {
        (Firmware::Bios, _) => ", BIOS",
        (Firmware::Uefi, SecureBoot::On) => ", UEFI",
        (Firmware::Uefi, SecureBoot::Off) => ", UEFI without Secure Boot",
        (Firmware::Uefi, SecureBoot::Setup) => ", UEFI with Secure Boot in setup mode",
    });
    if record.tpm {
        out.push_str(", TPM");
    }
    if record.hibernate {
        out.push_str(", hibernation on");
    }
    out
}

/// The reply of a finished import.
fn import_reply(name: &str, record: &Record, format: Format, size: ImageSize) -> String {
    let mut out = format!(
        "imported template '{name}' (id {}): a {} GiB {} disk holding {} GiB of data",
        record.capture_id,
        image::gib_text(size.virtual_size),
        format.as_str(),
        image::gib_text(size.data_len),
    );
    out.push_str(&hardware_words(record));
    out.push_str(&format!(
        ", seed {}; make VMs from it with create_vm_from_template",
        record.seed.as_str()
    ));
    out
}

/// Why a step left a record as it was.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RecordLeft {
    /// The record is another import's, so it was not written or deleted. The text says whose.
    NotMine(String),
    /// The record could not be read, twice, so nobody knows whose it is, and it was not written or deleted. The text is
    /// the read's error.
    Unreadable(String),
    /// libvirt refused the read, write or delete. The text is its message.
    Failed(String),
}

/// A record store that also tells whether a volume exists and deletes one.
pub(super) trait RecordVolumes: RecordStore {
    /// Whether the pool has the volume.
    fn exists(&self, volume: &str) -> std::result::Result<bool, String>;
    /// Deletes the volume.
    fn delete(&self, volume: &str) -> std::result::Result<(), String>;
}

impl RecordVolumes for PoolStore<'_> {
    fn exists(&self, volume: &str) -> std::result::Result<bool, String> {
        match StorageVol::lookup_by_name(self.pool, volume) {
            Ok(_) => Ok(true),
            Err(e) if e.code() == ErrorNumber::NoStorageVolume => Ok(false),
            Err(e) => Err(e.message().to_string()),
        }
    }

    fn delete(&self, volume: &str) -> std::result::Result<(), String> {
        StorageVol::lookup_by_name(self.pool, volume)
            .and_then(|vol| vol.delete(0))
            .map_err(|e| e.message().to_string())
    }
}

/// Reads the record of template `name`, once more if the first read fails, and checks that it is the import `id`'s own.
/// Another import may hold the name by now, after a delete freed it, and a write or a delete would then reach that
/// import's record.
pub(super) fn check_owner(
    store: &dyn RecordStore,
    name: &str,
    id: &str,
) -> std::result::Result<(), RecordLeft> {
    let meta = volnames::template_meta_name(name);
    let read = || store.read(&meta).and_then(|bytes| record::decode(&bytes));
    // A read can fail once on a connection that is busy or was reset, and a failure here leaves a record that nobody
    // can then tell apart from another import's.
    let found = match read().or_else(|_| read()) {
        Ok(found) => found,
        Err(e) => return Err(RecordLeft::Unreadable(format!("{e:#}"))),
    };
    if found.capture_id != id {
        return Err(RecordLeft::NotMine(format!(
            "the record '{meta}' belongs to another import or capture (id {}), not to this one (id {id}), so it was left as it \
             is",
            found.capture_id
        )));
    }
    Ok(())
}

/// Writes `ready` as the record of template `name` once the record there is the import `id`'s own.
pub(super) fn publish_record(
    store: &dyn RecordStore,
    name: &str,
    id: &str,
    ready: &Record,
) -> std::result::Result<(), RecordLeft> {
    check_owner(store, name, id)?;
    record::write(store, name, ready).map_err(|e| RecordLeft::Failed(format!("{e:#}")))
}

/// Deletes the record of template `name` once it is the import `id`'s own. A record that is not there is deleted.
fn remove_record(
    store: &dyn RecordVolumes,
    name: &str,
    id: &str,
) -> std::result::Result<(), RecordLeft> {
    let meta = volnames::template_meta_name(name);
    if !store.exists(&meta).map_err(RecordLeft::Failed)? {
        return Ok(());
    }
    check_owner(store, name, id)?;
    store.delete(&meta).map_err(RecordLeft::Failed)
}

/// How to remove the leftovers of template `name`, whose record still exists: the tool `template_delete` where agents
/// may use it, and otherwise the `virsh` commands for `volumes`. A volume with no record is no template, so a caller
/// with one gives the commands itself.
pub(super) fn removal(config: &Config, name: &str, volumes: &[&str]) -> String {
    if templates::delete_offered(config) {
        format!("template_delete, with the name '{name}'")
    } else {
        volumes
            .iter()
            .map(|volume| vol_delete_command(config, volume))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// What a failed import tells about a record it left: the tool or command that removes one it could not delete, or why
/// it was not touched.
pub(super) fn left_note(config: &Config, name: &str, left: &RecordLeft) -> String {
    let meta = volnames::template_meta_name(name);
    match left {
        RecordLeft::NotMine(why) => why.clone(),
        RecordLeft::Failed(cause) if templates::delete_offered(config) => format!(
            "the record '{meta}' could not be deleted ({cause}) and stays in the pool '{}'; remove it with: {}",
            config.manage.disk_pool,
            removal(config, name, &[&meta])
        ),
        RecordLeft::Failed(cause) => orphan_note(config, &meta, cause),
        RecordLeft::Unreadable(cause) => format!(
            "the record '{meta}' could not be read ({cause}), so it was left as it is; if it is this one's, remove it \
             with: {}",
            removal(config, name, &[&meta])
        ),
    }
}

/// The command that deletes `volume` from the disk pool.
pub(super) fn vol_delete_command(config: &Config, volume: &str) -> String {
    format!(
        "virsh -c {} vol-delete --pool {} {volume}",
        config.uri, config.manage.disk_pool
    )
}

/// The steps of the background part, apart so that a test can fail each of them.
trait ImportSteps {
    /// Makes the disk volume, uploads the image and checks the volume. A failure has deleted the volume, or says why it
    /// could not.
    fn stage(&mut self) -> Result<()>;
    /// Writes the record as `ready`, which makes the template usable, once the record there is this import's own.
    fn publish(&mut self) -> std::result::Result<(), RecordLeft>;
    /// Deletes the record, once it is this import's own.
    fn delete_record(&mut self) -> std::result::Result<(), RecordLeft>;
    /// Deletes the disk volume by its name, when the pool holds it. Only a panic in `stage` calls it, because `stage`
    /// then cannot delete the volume itself. The name is the import's own: it was free when the import claimed it,
    /// and the import's record has held it since. The error is libvirt's message.
    fn delete_volume(&mut self) -> std::result::Result<(), String>;
}

/// The error a panic in an import's upload gives, after the volume the upload may have made is deleted.
fn after_panic(steps: &mut impl ImportSteps, config: &Config, disk_volume: &str) -> anyhow::Error {
    const PANICKED: &str = "the import failed with an internal error (a panic)";
    match steps.delete_volume() {
        Ok(()) => anyhow!(PANICKED),
        Err(note) => {
            tracing::warn!(
                "cannot delete volume '{disk_volume}' after a panic in its import: {note}"
            );
            anyhow!("{PANICKED}; {}", orphan_note(config, disk_volume, &note))
        }
    }
}

/// Runs the steps in order. A failed upload deletes the record, which frees the name; a panic in it deletes the disk
/// volume first, which the upload had no chance to. A record that cannot be written as `ready` stays, with the volume,
/// as an incomplete template, which the error names with the commands that remove it.
fn run_steps(
    steps: &mut impl ImportSteps,
    config: &Config,
    name: &str,
    disk_volume: &str,
) -> Result<()> {
    // The transfer catches a panic too, but it cannot clean up after the import.
    let staged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| steps.stage()))
        .unwrap_or_else(|_| Err(after_panic(steps, config, disk_volume)));
    if let Err(cause) = staged {
        return Err(match steps.delete_record() {
            Ok(()) => cause,
            Err(left) => {
                tracing::warn!(
                    "the record of template '{name}' stays after the failed import: {left:?}"
                );
                anyhow!("{cause:#}; {}", left_note(config, name, &left))
            }
        });
    }
    steps.publish().map_err(|left| {
        let meta = volnames::template_meta_name(name);
        let remove_both = removal(config, name, &[disk_volume, &meta]);
        match left {
            RecordLeft::Failed(cause) => anyhow!(
                "the image was uploaded, but the record that makes template '{name}' usable could not be written \
                 ({cause}); the template stays incomplete, and list_templates shows it so; remove its volumes with: \
                 {remove_both}"
            ),
            RecordLeft::Unreadable(cause) => anyhow!(
                "the image was uploaded, but the record of template '{name}' could not be read ({cause}), so it was \
                 not made usable; the template stays incomplete, and list_templates shows it so; remove its volumes \
                 with: {remove_both}"
            ),
            RecordLeft::NotMine(why) => anyhow!(
                "the image was uploaded, but {why}; the uploaded volume '{disk_volume}' stays in the pool, and {} \
                 removes it",
                vol_delete_command(config, disk_volume)
            ),
        }
    })
}

/// An import that passed its checks and holds its record, space and open file, waiting for its transfer to run.
#[derive(Debug)]
pub struct PreparedImport {
    id: String,
    name: String,
    source: Source,
    size: ImageSize,
    record: Record,
    /// The most data the upload may send.
    budget: u64,
    /// The space this import holds against the other copies until it ends.
    _reservation: ImageReservation,
    /// Registers the import with the shutdown from before its record exists until `run` or `cancel` has ended, so that
    /// the exit waits for the upload to abort its stream and for the deletion of the volume and the record.
    _busy: Busy,
}

impl PreparedImport {
    /// The ID of the import, which is also the transfer's and the record's.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The template's name, which owns the transfer.
    pub fn name(&self) -> &str {
        &self.name
    }

    fn disk_volume(&self) -> String {
        match self.source.checked.format {
            Format::Qcow2 => volnames::template_qcow2_name(&self.name),
            Format::Raw => volnames::template_raw_name(&self.name),
        }
    }

    /// Runs the import on its own connection and returns the reply. `bytes` counts the image bytes sent, holes
    /// included. Every failure deletes the volume and the record the import made, except a record that cannot be
    /// written as `ready`, which stays.
    ///
    /// # Errors
    ///
    /// Fails when the connection, the upload or the checks of the uploaded volume fail, or the final record is not
    /// written.
    pub fn run(self, hv: &Hypervisor, bytes: &AtomicU64) -> Result<String> {
        let disk = self.disk_volume();
        let config = hv.config();
        let mut steps = LibvirtImport {
            hv,
            config: &config,
            prepared: &self,
            disk: &disk,
            bytes,
            conn: None,
        };
        run_steps(&mut steps, &config, &self.name, &disk)?;
        let mut ready = self.record.clone();
        ready.state = State::Ready;
        Ok(import_reply(
            &self.name,
            &ready,
            self.source.checked.format,
            self.size,
        ))
    }

    /// Gives the import up before it ran: deletes the record, which frees the name. The reservation goes when the
    /// import drops.
    ///
    /// # Errors
    ///
    /// Fails with a note for the caller to give, when the record cannot be deleted or is no longer this import's.
    pub fn cancel(self, hv: &Hypervisor) -> std::result::Result<(), String> {
        let config = hv.config();
        delete_record(hv, &config, &self.name, &self.id)
            .map_err(|left| left_note(&config, &self.name, &left))
    }
}

/// The libvirt side of `ImportSteps`. The private connection opens in `stage`, so that a failure to connect or to find
/// the pool deletes the record like any other failure of that step.
struct LibvirtImport<'a> {
    hv: &'a Hypervisor,
    /// The config the import took at its start, which every step uses.
    config: &'a Config,
    prepared: &'a PreparedImport,
    disk: &'a str,
    bytes: &'a AtomicU64,
    conn: Option<Connect>,
}

impl Drop for LibvirtImport<'_> {
    fn drop(&mut self) {
        if let Some(mut conn) = self.conn.take() {
            let _ = conn.close();
        }
    }
}

impl ImportSteps for LibvirtImport<'_> {
    fn stage(&mut self) -> Result<()> {
        let p = self.prepared;
        let conn = &*self.conn.insert(self.hv.open_private()?);
        let pool = disk_pool(conn, &self.config.manage)?;
        stage_volume(
            &mut LibvirtStage {
                conn,
                pool: &pool,
                name: self.disk,
                source: &p.source,
                budget: p.budget,
                progress: Some(self.bytes),
                shutdown: &self.hv.shutdown,
            },
            self.config,
            self.disk,
        )
        .map(drop)
    }

    fn publish(&mut self) -> std::result::Result<(), RecordLeft> {
        let conn = self.conn.as_ref().ok_or_else(|| {
            RecordLeft::Failed("the import has no connection to write the record on".into())
        })?;
        let pool = disk_pool(conn, &self.config.manage)
            .map_err(|e| RecordLeft::Failed(format!("{e:#}")))?;
        let mut ready = self.prepared.record.clone();
        ready.state = State::Ready;
        publish_record(
            &PoolStore { conn, pool: &pool },
            &self.prepared.name,
            &self.prepared.id,
            &ready,
        )
    }

    fn delete_record(&mut self) -> std::result::Result<(), RecordLeft> {
        delete_record(self.hv, self.config, &self.prepared.name, &self.prepared.id)
    }

    fn delete_volume(&mut self) -> std::result::Result<(), String> {
        self.hv
            .with_conn(|conn| {
                let pool = disk_pool(conn, &self.config.manage)?;
                Ok(match StorageVol::lookup_by_name(&pool, self.disk) {
                    Ok(vol) => delete_by_handle(&vol),
                    Err(e) if e.code() == ErrorNumber::NoStorageVolume => Ok(()),
                    Err(e) => Err(e.message().to_string()),
                })
            })
            .unwrap_or_else(|e| Err(format!("{e:#}")))
    }
}

/// Deletes the record of template `name` through the shared connection, once it is the import `id`'s own.
pub(super) fn delete_record(
    hv: &Hypervisor,
    config: &Config,
    name: &str,
    id: &str,
) -> std::result::Result<(), RecordLeft> {
    hv.with_conn(|conn| {
        let pool = disk_pool(conn, &config.manage)?;
        Ok(remove_record(&PoolStore { conn, pool: &pool }, name, id))
    })
    .unwrap_or_else(|e| Err(RecordLeft::Failed(format!("{e:#}"))))
}

/// Deletes whatever record volume template `name` has, through the shared connection. `prepare_import` and
/// `prepare_capture` call it, under the manage lock and right after they found the name free, when the failed write of
/// their own record may have left a damaged one that no ownership check could read.
pub(super) fn discard_claimed_record(
    hv: &Hypervisor,
    config: &Config,
    name: &str,
) -> std::result::Result<(), RecordLeft> {
    hv.with_conn(|conn| {
        let pool = disk_pool(conn, &config.manage)?;
        let store = PoolStore { conn, pool: &pool };
        let meta = volnames::template_meta_name(name);
        Ok(match store.exists(&meta) {
            Ok(true) => store.delete(&meta).map_err(RecordLeft::Failed),
            Ok(false) => Ok(()),
            Err(cause) => Err(RecordLeft::Failed(cause)),
        })
    })
    .unwrap_or_else(|e| Err(RecordLeft::Failed(format!("{e:#}"))))
}

/// Rescans the disk pool and reads what it holds of templates and what an ordinary user can still write there. The
/// rescan comes first and its failure fails the read: a listing that could not be refreshed may hide a template. It
/// runs before the connection is taken, because it may wait for a busy pool.
///
/// # Errors
///
/// Fails when the pool cannot be rescanned or read.
pub(crate) fn rescan_and_read_pool(hv: &Hypervisor, config: &Config) -> Result<PoolFacts> {
    hv.refresh_disk_pool().map_err(|failed| {
        anyhow!(
            "cannot refresh storage pool '{}': {failed}",
            config.manage.disk_pool
        )
    })?;
    hv.with_conn(|conn| read_pool(config, conn))
}

/// Reads what the pool holds of templates and what an ordinary user can still write there. The caller has rescanned the
/// pool just before.
fn read_pool(config: &Config, conn: &Connect) -> Result<PoolFacts> {
    let pool = disk_pool(conn, &config.manage)?;
    let dir = pool_dir(&pool)?.context("the disk pool has no directory to measure")?;
    let free = image::unprivileged_free_bytes(&dir)?;
    let failure = |e: virt::error::Error| (e.code(), e.message().to_string());
    let template_volumes = template_volumes_of(
        pool.list_all_volumes(0)?,
        |vol| vol.get_name().map_err(failure),
        |vol| vol.get_info().map(|info| info.allocation).map_err(failure),
    )?;
    Ok(PoolFacts {
        template_volumes,
        free,
    })
}

/// A lookup's failure as libvirt's error number and message.
type LookupFailure = (ErrorNumber, String);

/// The name and allocated bytes of each template volume among `volumes`. A volume that vanished since the listing, which
/// libvirt reports as no such volume, is left out: a template's own import or delete can remove one at any time. Any
/// other failure fails the read, because the caps and the free space would then rest on a guess.
fn template_volumes_of<V>(
    volumes: Vec<V>,
    name_of: impl Fn(&V) -> std::result::Result<String, LookupFailure>,
    allocation_of: impl Fn(&V) -> std::result::Result<u64, LookupFailure>,
) -> Result<Vec<(String, u64)>> {
    let gone = |failure: &LookupFailure| failure.0 == ErrorNumber::NoStorageVolume;
    let mut found = Vec::new();
    for volume in &volumes {
        let name = match name_of(volume) {
            Ok(name) => name,
            Err(failure) if gone(&failure) => continue,
            Err(failure) => bail!("cannot read a volume of the disk pool: {}", failure.1),
        };
        if template_of(&name).is_none() {
            continue;
        }
        match allocation_of(volume) {
            Ok(bytes) => found.push((name, bytes)),
            Err(failure) if gone(&failure) => {}
            Err(failure) => bail!("cannot read volume '{name}': {}", failure.1),
        }
    }
    Ok(found)
}

/// Checks an import and claims its name and its space.
///
/// The checks of the request and of the image come first, with no lock. The manage lock then covers the check of the
/// name, the caps and the space, the reservation and the write of the record in state `building`, so that two imports
/// cannot claim the same name or pass the caps together.
///
/// # Errors
///
/// Fails on each refusal of `check_request`, `image::open_source` and `plan_import`, and when the record cannot be
/// written, which deletes it again.
pub fn prepare_import(hv: &Hypervisor, request: NewTemplate) -> Result<PreparedImport> {
    // First, so that a server that is exiting refuses the import before anything exists to clean up.
    let busy = begin_import(&hv.shutdown, &request.name)?;
    let config = hv.config();
    let m = &config.manage;
    check_request(m, &request)?;
    let source = open_checked(
        &config,
        &hv.pool_targets()?,
        &request.image,
        request.forced_raw,
    )?;
    let size = ImageSize::of(&source);
    let _lock = lock_for_create(hv)?;
    hv.image_reservations.check_no_template_copy()?;
    let facts = rescan_and_read_pool(hv, &config)?;
    let ImportPlan { budget, reserve } = plan_import(
        &config,
        &facts,
        size,
        &request.name,
        hv.image_reservations.template_bytes(),
    )?;
    let reservation = hv
        .image_reservations
        .reserve_template(&request.name, reserve, facts.free)?;
    let id = uuid::Uuid::new_v4().simple().to_string();
    let record = building_record(&request, &id, now_epoch());
    let written = hv.with_conn(|conn| {
        let pool = disk_pool(conn, m)?;
        record::write(&PoolStore { conn, pool: &pool }, &request.name, &record)
    });
    if let Err(cause) = written {
        // A write that failed may have left a damaged record, which would hold the name.
        return Err(match discard_claimed_record(hv, &config, &request.name) {
            Ok(()) => cause,
            Err(left) => anyhow!("{cause:#}; {}", left_note(&config, &request.name, &left)),
        });
    }
    Ok(PreparedImport {
        id,
        name: request.name,
        source,
        size,
        record,
        budget,
        _reservation: reservation,
        _busy: busy,
    })
}

/// Registers an import of template `name` with the shutdown, which refuses once the exit has begun.
///
/// # Errors
///
/// Fails with "the server is shutting down" after the shutdown has started.
fn begin_import(shutdown: &Shutdown, name: &str) -> Result<Busy> {
    shutdown.track(format!("import of template '{name}'"))
}

#[cfg(test)]
mod tests {
    use super::super::StageSteps;
    use super::*;

    const MIB: u64 = 1 << 20;

    fn config() -> Config {
        let mut config = Config::default();
        config.manage.disk_pool = "agent-vms".into();
        config.manage.agent_templates = true;
        config.manage.create = true;
        config
    }

    fn request() -> NewTemplate {
        NewTemplate {
            name: "t-img".into(),
            image: "/share/image.img".into(),
            forced_raw: false,
            os: GuestOs::Linux,
            firmware: Firmware::Uefi,
            secure_boot: SecureBoot::On,
            tpm: false,
            memory_mib: None,
            vcpus: None,
            seed: None,
            hibernate: false,
        }
    }

    fn gone() -> LookupFailure {
        (ErrorNumber::NoStorageVolume, "no storage vol".into())
    }

    #[test]
    fn a_template_volume_that_vanished_mid_listing_is_skipped_and_any_other_failure_fails_the_read()
    {
        let name = |v: &(&str, Option<u64>)| Ok(v.0.to_string());
        let size = |v: &(&str, Option<u64>)| v.1.ok_or_else(gone);
        let vols = vec![
            ("tpl@t-a.qcow2", Some(3 * MIB)),
            ("some-vm.qcow2", Some(9 * MIB)),
            ("tpl@t-b.qcow2", None),
            ("tpl@t-a.meta", Some(MIB)),
        ];
        assert_eq!(
            template_volumes_of(vols, name, size).unwrap(),
            [
                ("tpl@t-a.qcow2".to_string(), 3 * MIB),
                ("tpl@t-a.meta".to_string(), MIB)
            ]
        );
        // The same volume vanishing at the name lookup is skipped too.
        let no_name = |_: &(&str, Option<u64>)| Err(gone());
        assert!(
            template_volumes_of(vec![("tpl@t-b.qcow2", None)], no_name, size)
                .unwrap()
                .is_empty()
        );
        // Any other failure fails the read, and says what failed.
        let busy = || (ErrorNumber::InternalError, "pool is busy".to_string());
        let broken_size = |_: &(&str, Option<u64>)| Err(busy());
        let broken_name = |_: &(&str, Option<u64>)| Err(busy());
        let err =
            template_volumes_of(vec![("tpl@t-b.qcow2", Some(MIB))], name, broken_size).unwrap_err();
        assert!(format!("{err:#}").contains("pool is busy"), "{err:#}");
        let err =
            template_volumes_of(vec![("tpl@t-b.qcow2", Some(MIB))], broken_name, size).unwrap_err();
        assert!(format!("{err:#}").contains("pool is busy"), "{err:#}");
    }

    fn refusal(config: &Config, t: &NewTemplate) -> String {
        format!("{:#}", check_request(&config.manage, t).unwrap_err())
    }

    #[test]
    fn a_request_needs_the_switch_a_hostname_and_a_name_no_config_template_has() {
        let config = config();
        check_request(&config.manage, &request()).unwrap();

        let mut off = config.clone();
        off.manage.agent_templates = false;
        assert!(refusal(&off, &request()).contains("manage.agent_templates is off"));

        for bad in [
            "T-img",
            "1img",
            "img-",
            "a_b",
            "a.b",
            "",
            &"a".repeat(64),
            "t-é",
        ] {
            let msg = refusal(
                &config,
                &NewTemplate {
                    name: bad.into(),
                    ..request()
                },
            );
            assert!(msg.contains("lowercase letters"), "{bad:?}: {msg}");
        }
        let mut named = config.clone();
        named.manage.templates.insert(
            "debian".into(),
            toml::from_str("volume = \"tpl-debian.qcow2\"").unwrap(),
        );
        let msg = refusal(
            &named,
            &NewTemplate {
                name: "debian".into(),
                ..request()
            },
        );
        assert!(
            msg.contains("config") && msg.contains("choose another name"),
            "{msg}"
        );
    }

    #[test]
    fn hardware_above_a_limit_or_secure_boot_without_uefi_is_refused_with_the_limit() {
        let config = config();
        let m = &config.manage;
        let msg = refusal(
            &config,
            &NewTemplate {
                memory_mib: Some(m.max_memory_mib + 1),
                ..request()
            },
        );
        assert!(msg.contains("manage.max_memory_mib"), "{msg}");
        let msg = refusal(
            &config,
            &NewTemplate {
                memory_mib: Some(255),
                ..request()
            },
        );
        assert!(msg.contains("between 256"), "{msg}");
        let msg = refusal(
            &config,
            &NewTemplate {
                vcpus: Some(m.max_vcpus + 1),
                ..request()
            },
        );
        assert!(msg.contains("manage.max_vcpus"), "{msg}");
        let msg = refusal(
            &config,
            &NewTemplate {
                vcpus: Some(0),
                ..request()
            },
        );
        assert!(msg.contains("manage.max_vcpus"), "{msg}");
        for mode in [SecureBoot::Off, SecureBoot::Setup] {
            let bios = NewTemplate {
                firmware: Firmware::Bios,
                secure_boot: mode,
                ..request()
            };
            assert!(
                refusal(&config, &bios).contains("need firmware \"uefi\""),
                "{mode:?}"
            );
        }
        // Values at the limit pass.
        let at = NewTemplate {
            memory_mib: Some(m.max_memory_mib),
            vcpus: Some(m.max_vcpus),
            ..request()
        };
        check_request(m, &at).unwrap();
    }

    fn vol(name: &str, gib: u64) -> (String, u64) {
        (name.to_string(), gib * GIB)
    }

    fn facts(volumes: Vec<(String, u64)>, free_gib: u64) -> PoolFacts {
        PoolFacts {
            template_volumes: volumes,
            free: free_gib * GIB,
        }
    }

    fn small() -> ImageSize {
        ImageSize {
            virtual_size: 10 * GIB,
            data_len: 2 * GIB,
            dense: 0,
        }
    }

    fn plan(config: &Config, facts: &PoolFacts, size: ImageSize) -> String {
        format!(
            "{:#}",
            plan_import(config, facts, size, "t-img", 0).unwrap_err()
        )
    }

    #[test]
    fn usage_counts_each_template_once_and_only_the_bytes_of_template_volumes() {
        let volumes = vec![
            vol("tpl@a.qcow2", 3),
            vol("tpl@a.meta", 0),
            vol("tpl@b.img", 5),
            vol("tpl@b.vars", 1),
            vol("tpl@b.meta", 0),
            // A volume that is no template part counts for nothing, and a lone record is a template.
            vol("tpl@c.meta", 0),
            vol("tpl@.meta", 7),
            vol("tpl@d.bak", 9),
            vol("vm.qcow2", 20),
        ];
        assert_eq!(
            usage_of(&volumes),
            Usage {
                templates: 3,
                bytes: 9 * GIB
            }
        );
        assert_eq!(
            usage_of(&[]),
            Usage {
                templates: 0,
                bytes: 0
            }
        );
    }

    #[test]
    fn a_template_name_with_a_record_is_refused_as_taken_and_a_lone_volume_names_the_command() {
        let config = config();
        let taken = facts(
            vec![vol("tpl@t-img.qcow2", 1), vol("tpl@t-img.meta", 0)],
            50,
        );
        let msg = plan(&config, &taken, small());
        assert!(
            msg.contains("'t-img' exists already") && !msg.contains("vol-delete"),
            "{msg}"
        );
        // A record in any state holds the name, a building one included.
        for volume in ["tpl@t-img.qcow2", "tpl@t-img.img", "tpl@t-img.vars"] {
            let leftover = facts(vec![vol(volume, 1)], 50);
            let msg = plan(&config, &leftover, small());
            assert!(
                msg.contains(volume)
                    && msg.contains("virsh -c qemu:///system vol-delete --pool agent-vms")
                    && msg.contains("nothing was created"),
                "{volume}: {msg}"
            );
        }
        // Another template's volumes leave the name free.
        let other = facts(
            vec![vol("tpl@t-imgs.meta", 1), vol("tpl@t-im.qcow2", 1)],
            50,
        );
        plan_import(&config, &other, small(), "t-img", 0).unwrap();
    }

    #[test]
    fn the_template_count_is_refused_at_the_cap_and_not_below() {
        let mut config = config();
        config.manage.max_templates = 2;
        let one = facts(vec![vol("tpl@a.meta", 0)], 50);
        plan_import(&config, &one, small(), "t-img", 0).unwrap();
        let two = facts(vec![vol("tpl@a.meta", 0), vol("tpl@b.img", 1)], 50);
        let msg = plan(&config, &two, small());
        assert!(
            msg.contains("holds 2 agent-made templates")
                && msg.contains("manage.max_templates = 2"),
            "{msg}"
        );
    }

    #[test]
    fn the_space_cap_counts_allocated_gib_and_the_images_data_and_names_the_numbers() {
        let mut config = config();
        config.manage.max_template_gib = 10;
        let held = facts(vec![vol("tpl@a.qcow2", 6), vol("tpl@a.meta", 0)], 50);
        // 6 GiB held and 4 GiB of data make exactly the cap, which passes.
        let four = ImageSize {
            virtual_size: 20 * GIB,
            data_len: 4 * GIB,
            dense: 0,
        };
        plan_import(&config, &held, four, "t-img", 0).unwrap();
        let over = ImageSize {
            data_len: 4 * GIB + 1,
            ..four
        };
        let msg = plan(&config, &held, over);
        assert!(
            msg.contains("occupy 6.00 GiB")
                && msg.contains("4.00 GiB of data")
                && msg.contains("manage.max_template_gib = 10"),
            "{msg}"
        );
        // A virtual size above the cap passes while the data fits: the cap counts what is on disk.
        let sparse = ImageSize {
            virtual_size: 30 * GIB,
            data_len: GIB,
            dense: 0,
        };
        config.manage.max_disk_gib = 32;
        plan_import(&config, &facts(vec![], 50), sparse, "t-img", 0).unwrap();
    }

    #[test]
    fn the_space_cap_counts_the_imports_in_flight_so_parallel_imports_cannot_pass_it_together() {
        let mut config = config();
        config.manage.max_template_gib = 100;
        config.manage.max_disk_gib = 100;
        let pool = facts(vec![], 500);
        let big = ImageSize {
            virtual_size: 60 * GIB,
            data_len: 60 * GIB,
            dense: 0,
        };
        let reservations = image::Reservations::default();
        // The first import passes and holds its reservation, which no allocation on disk shows yet.
        plan_import(
            &config,
            &pool,
            big,
            "t-first",
            reservations.template_bytes(),
        )
        .unwrap();
        let first = reservations
            .reserve_template("t-first", 60 * GIB, 500 * GIB)
            .unwrap();
        // The second would take the templates to 120 GiB of the 100.
        let err = plan_import(
            &config,
            &pool,
            big,
            "t-second",
            reservations.template_bytes(),
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("occupy 0.00 GiB")
                && msg.contains("imports that are running have reserved 60.00 GiB")
                && !msg.contains("may still be written")
                && msg.contains("60.00 GiB of data")
                && msg.contains("manage.max_template_gib = 100"),
            "{msg}"
        );
        // A smaller one that fits beside it passes, and exactly the cap passes.
        let forty = ImageSize {
            data_len: 40 * GIB,
            ..big
        };
        plan_import(
            &config,
            &pool,
            forty,
            "t-second",
            reservations.template_bytes(),
        )
        .unwrap();
        let over = ImageSize {
            data_len: 40 * GIB + 1,
            ..big
        };
        assert!(
            plan_import(
                &config,
                &pool,
                over,
                "t-second",
                reservations.template_bytes()
            )
            .is_err()
        );
        // The reservation ends with the import, and then the second passes.
        drop(first);
        plan_import(
            &config,
            &pool,
            big,
            "t-second",
            reservations.template_bytes(),
        )
        .unwrap();
        // The volumes the first import left on disk count as allocated, as before.
        let on_disk = facts(
            vec![vol("tpl@t-first.img", 60), vol("tpl@t-first.meta", 0)],
            500,
        );
        assert!(plan_import(&config, &on_disk, big, "t-second", 0).is_err());
    }

    #[test]
    fn the_virtual_size_is_refused_above_max_disk_gib_and_passes_at_it() {
        let mut config = config();
        config.manage.max_disk_gib = 32;
        let free = facts(vec![], 90);
        let at = ImageSize {
            virtual_size: 32 * GIB,
            data_len: GIB,
            dense: 0,
        };
        plan_import(&config, &free, at, "t-img", 0).unwrap();
        let msg = plan(
            &config,
            &free,
            ImageSize {
                virtual_size: 32 * GIB + 1,
                ..at
            },
        );
        assert!(
            msg.contains("manage.max_disk_gib = 32") && msg.contains("32.00"),
            "{msg}"
        );
    }

    #[test]
    fn the_data_must_fit_the_free_space_for_an_ordinary_user() {
        let config = config();
        let size = ImageSize {
            virtual_size: 10 * GIB,
            data_len: 5 * GIB,
            dense: 0,
        };
        plan_import(&config, &facts(vec![], 5), size, "t-img", 0).unwrap();
        let tight = PoolFacts {
            template_volumes: vec![],
            free: 5 * GIB - 1,
        };
        let msg = plan(&config, &tight, size);
        assert!(
            msg.contains("5.00 GiB of data") && msg.contains("free for an ordinary user"),
            "{msg}"
        );
    }

    #[test]
    fn the_budget_and_the_reservation_are_the_data_the_check_measured_and_a_qcow2_start() {
        let config = config();
        let empty = facts(vec![vol("tpl@a.qcow2", 30)], 500);
        // A raw image may send what it held at the check, and reserves exactly that.
        let plan = plan_import(&config, &empty, small(), "t-img", 0).unwrap();
        assert_eq!(
            plan,
            ImportPlan {
                budget: 2 * GIB,
                reserve: 2 * GIB
            }
        );
        // A qcow2 image also sends its first MiB as data whatever it holds, which `Source::plan` adds to the budget
        // itself, so the budget is the measured data and the reservation includes the start.
        let qcow2 = ImageSize {
            dense: MIB,
            ..small()
        };
        let plan = plan_import(&config, &empty, qcow2, "t-img", 0).unwrap();
        assert_eq!(
            plan,
            ImportPlan {
                budget: 2 * GIB,
                reserve: 2 * GIB + MIB
            }
        );
        // The cap and the free space are checked against what may be sent, the start included.
        let mut tight = config.clone();
        tight.manage.max_template_gib = 32;
        plan_import(&tight, &empty, small(), "t-img", 0).unwrap();
        let msg = format!(
            "{:#}",
            plan_import(&tight, &empty, qcow2, "t-img", 0).unwrap_err()
        );
        assert!(msg.contains("manage.max_template_gib = 32"), "{msg}");
        let exact = PoolFacts {
            free: 2 * GIB + MIB,
            ..facts(vec![], 0)
        };
        plan_import(&config, &exact, qcow2, "t-img", 0).unwrap();
        let short = PoolFacts {
            free: 2 * GIB + MIB - 1,
            ..exact
        };
        assert!(plan_import(&config, &short, qcow2, "t-img", 0).is_err());
    }

    /// Collects the bytes `send_sparse` sends as data.
    #[derive(Default)]
    struct Counted {
        data: u64,
    }

    impl image::SparseSink for Counted {
        fn data(&mut self, bytes: &[u8]) -> Result<()> {
            self.data += bytes.len() as u64;
            Ok(())
        }

        fn hole(&mut self, _len: u64) -> Result<()> {
            Ok(())
        }
    }

    /// A 4 MiB file of data in every block, opened as a source whose measured data is `data_len`, the way a
    /// compressing filesystem or a file filled after the check reports less than the file holds.
    fn undercounted(format: Format, data_len: u64) -> Source {
        // A counter keeps the tests that run at once out of each other's directory.
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "virtmanager-mcp-import-{}-{:?}-{}",
            std::process::id(),
            format,
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("image.img");
        let bytes: Vec<u8> = (0..4 * MIB).map(|i| (i % 251) as u8 | 1).collect();
        std::fs::write(&path, &bytes).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        Source {
            file,
            path,
            head: bytes[..image::HEAD_LEN].to_vec(),
            checked: image::Checked {
                format,
                virtual_size: 4 * MIB,
            },
            file_len: 4 * MIB,
            data_len,
        }
    }

    #[test]
    fn an_upload_stops_at_the_reservation_when_the_file_holds_more_than_the_check_found() {
        let config = config();
        for (format, dense) in [(Format::Raw, 0), (Format::Qcow2, MIB)] {
            let source = undercounted(format, 64 * 1024);
            let size = ImageSize::of(&source);
            assert_eq!(size.dense, dense, "{format:?}");
            let plan = plan_import(&config, &facts(vec![], 50), size, "t-img", 0).unwrap();
            assert_eq!(plan.reserve, 64 * 1024 + dense, "{format:?}");
            let mut sink = Counted::default();
            let err = image::send_sparse(
                &mut sink,
                &source.head,
                &source.file,
                source.plan(plan.budget),
            )
            .unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("has more data than it had when it was checked"),
                "{format:?}: {msg}"
            );
            // Nothing past the reservation went out, so the pool cannot fill beyond what the import held.
            assert!(
                sink.data <= plan.reserve,
                "{format:?}: sent {} of {}",
                sink.data,
                plan.reserve
            );
        }
    }

    #[test]
    fn the_record_claims_the_name_as_building_and_takes_the_os_seed_default() {
        let linux = building_record(&request(), "id1", 1_764_000_000);
        assert_eq!(linux.state, State::Building);
        assert_eq!(linux.origin, record::Source::Imported);
        assert_eq!(
            (linux.capture_id.as_str(), linux.created),
            ("id1", 1_764_000_000)
        );
        assert_eq!(
            (linux.seed, linux.vm_uuid.as_deref()),
            (Seed::Nocloud, None)
        );
        assert!(linux.firmware_code.is_none() && linux.firmware_sha256.is_none());
        let windows = building_record(
            &NewTemplate {
                os: GuestOs::Windows,
                ..request()
            },
            "id2",
            0,
        );
        assert_eq!(windows.seed, Seed::None);
        let chosen = building_record(
            &NewTemplate {
                os: GuestOs::Windows,
                seed: Some(Seed::Nocloud),
                ..request()
            },
            "id3",
            0,
        );
        assert_eq!(chosen.seed, Seed::Nocloud);
        // The record round-trips through the codec the resolver reads, whatever the hardware.
        let full = NewTemplate {
            tpm: true,
            memory_mib: Some(2048),
            vcpus: Some(2),
            hibernate: true,
            secure_boot: SecureBoot::Setup,
            ..request()
        };
        let record = building_record(&full, "id4", 5);
        assert_eq!(
            record::decode(&record::encode(&record).unwrap()).unwrap(),
            record
        );
    }

    #[test]
    fn the_reply_names_the_hardware_and_the_next_step() {
        let size = ImageSize {
            virtual_size: 4 * GIB,
            data_len: GIB,
            dense: 0,
        };
        let plain = import_reply(
            "t-img",
            &building_record(&request(), "abc", 0),
            Format::Raw,
            size,
        );
        assert_eq!(
            plain,
            "imported template 't-img' (id abc): a 4.00 GiB raw disk holding 1.00 GiB of data, UEFI, seed nocloud; \
             make VMs from it with create_vm_from_template"
        );
        let full = NewTemplate {
            firmware: Firmware::Uefi,
            secure_boot: SecureBoot::Setup,
            tpm: true,
            hibernate: true,
            os: GuestOs::Windows,
            ..request()
        };
        let text = import_reply(
            "t-w",
            &building_record(&full, "abc", 0),
            Format::Qcow2,
            size,
        );
        assert!(
            text.contains("qcow2 disk")
                && text.contains(
                    "UEFI with Secure Boot in setup mode, TPM, hibernation on, seed none"
                ),
            "{text}"
        );
        let bios = NewTemplate {
            firmware: Firmware::Bios,
            ..request()
        };
        assert!(
            import_reply("t-b", &building_record(&bios, "abc", 0), Format::Raw, size)
                .contains(", BIOS,")
        );
    }

    /// Records the calls of `run_steps`, and fails the ones it is told to. A step in `not_mine` fails because the record
    /// belongs to another import.
    #[derive(Default)]
    struct Fake {
        calls: Vec<&'static str>,
        fail: Vec<&'static str>,
        not_mine: Vec<&'static str>,
        /// Whether `stage` panics.
        panics: bool,
    }

    impl Fake {
        fn failing(steps: &[&'static str]) -> Self {
            Self {
                fail: steps.to_vec(),
                ..Self::default()
            }
        }

        fn step(&mut self, step: &'static str, cause: &str) -> std::result::Result<(), RecordLeft> {
            self.calls.push(step);
            if self.not_mine.contains(&step) {
                return Err(RecordLeft::NotMine(
                    "the record 'tpl@t-img.meta' belongs to another import or capture (id other), not to this one (id mine), so \
                     it was left as it is"
                        .into(),
                ));
            }
            if self.fail.contains(&step) {
                return Err(RecordLeft::Failed(cause.into()));
            }
            Ok(())
        }
    }

    impl ImportSteps for Fake {
        fn stage(&mut self) -> Result<()> {
            self.calls.push("stage");
            assert!(!self.panics, "the stage panicked");
            if self.fail.contains(&"stage") {
                bail!("the upload broke");
            }
            Ok(())
        }

        fn publish(&mut self) -> std::result::Result<(), RecordLeft> {
            self.step("publish", "the record did not read back")
        }

        fn delete_record(&mut self) -> std::result::Result<(), RecordLeft> {
            self.step("delete_record", "the pool is busy")
        }

        fn delete_volume(&mut self) -> std::result::Result<(), String> {
            self.step("delete_volume", "the pool is busy")
                .map_err(|_| "the pool is busy".to_string())
        }
    }

    fn run(fake: &mut Fake) -> Result<()> {
        run_steps(fake, &config(), "t-img", "tpl@t-img.qcow2")
    }

    #[test]
    fn a_good_import_stages_then_publishes_and_deletes_nothing() {
        let mut fake = Fake::default();
        run(&mut fake).unwrap();
        assert_eq!(fake.calls, ["stage", "publish"]);
    }

    #[test]
    fn a_failed_upload_deletes_the_record_and_never_publishes() {
        let mut fake = Fake::failing(&["stage"]);
        let msg = format!("{:#}", run(&mut fake).unwrap_err());
        assert_eq!(fake.calls, ["stage", "delete_record"]);
        assert_eq!(msg, "the upload broke");
    }

    #[test]
    fn a_failed_upload_and_a_record_that_stays_name_the_record_and_the_command() {
        let mut fake = Fake::failing(&["stage", "delete_record"]);
        let msg = format!("{:#}", run(&mut fake).unwrap_err());
        assert_eq!(fake.calls, ["stage", "delete_record"]);
        assert!(
            msg.starts_with("the upload broke; ")
                && msg.contains("tpl@t-img.meta")
                && msg.contains("the pool is busy")
                && msg
                    .contains("virsh -c qemu:///system vol-delete --pool agent-vms tpl@t-img.meta"),
            "{msg}"
        );
    }

    #[test]
    fn a_record_that_cannot_be_published_stays_with_the_volume_and_the_error_names_both() {
        let mut fake = Fake::failing(&["publish"]);
        let msg = format!("{:#}", run(&mut fake).unwrap_err());
        // Nothing is deleted: the template stays incomplete for the operator or a later delete to remove.
        assert_eq!(fake.calls, ["stage", "publish"]);
        assert!(
            msg.contains("the record did not read back")
                && msg.contains("stays incomplete")
                && msg.contains("vol-delete --pool agent-vms tpl@t-img.qcow2")
                && msg.contains("vol-delete --pool agent-vms tpl@t-img.meta"),
            "{msg}"
        );
    }

    #[test]
    fn a_record_of_another_import_is_reported_and_no_command_removes_it() {
        // After a failed upload: the record is left, and the error says so without a command that would delete it.
        let mut fake = Fake {
            fail: vec!["stage"],
            not_mine: vec!["delete_record"],
            ..Fake::default()
        };
        let msg = format!("{:#}", run(&mut fake).unwrap_err());
        assert_eq!(fake.calls, ["stage", "delete_record"]);
        assert!(
            msg.starts_with("the upload broke; ")
                && msg.contains("belongs to another import or capture (id other)")
                && !msg.contains("vol-delete"),
            "{msg}"
        );
        // After a good upload: the record is not published over, and only the volume this import made is named.
        let mut fake = Fake {
            not_mine: vec!["publish"],
            ..Fake::default()
        };
        let msg = format!("{:#}", run(&mut fake).unwrap_err());
        assert_eq!(fake.calls, ["stage", "publish"]);
        assert!(
            msg.contains("belongs to another import or capture (id other)")
                && msg.contains("vol-delete --pool agent-vms tpl@t-img.qcow2")
                && !msg.contains("tpl@t-img.meta --")
                && !msg.contains("vol-delete --pool agent-vms tpl@t-img.meta"),
            "{msg}"
        );
    }

    fn with_delete_on() -> Config {
        let mut config = config();
        config.manage.delete = true;
        config
    }

    #[test]
    fn where_template_delete_is_offered_the_messages_name_it_for_a_record_that_stays() {
        let on = with_delete_on();
        for left in [
            RecordLeft::Failed("the pool is busy".into()),
            RecordLeft::Unreadable("the connection was reset".into()),
        ] {
            let note = left_note(&on, "t-img", &left);
            assert!(
                note.contains("template_delete")
                    && note.contains("'t-img'")
                    && !note.contains("vol-delete"),
                "{left:?}: {note}"
            );
        }
        // A record that is another import's is left, and no tool or command removes it.
        let note = left_note(&on, "t-img", &RecordLeft::NotMine("another's".into()));
        assert!(
            !note.contains("template_delete") && !note.contains("vol-delete"),
            "{note}"
        );
        // Without the tool the commands stay.
        let note = left_note(
            &config(),
            "t-img",
            &RecordLeft::Failed("the pool is busy".into()),
        );
        assert!(
            note.contains("vol-delete --pool agent-vms tpl@t-img.meta"),
            "{note}"
        );
        // A read-only server hides the tool.
        let mut read_only = with_delete_on();
        read_only.read_only = true;
        let note = left_note(&read_only, "t-img", &RecordLeft::Failed("busy".into()));
        assert!(
            note.contains("vol-delete") && !note.contains("template_delete"),
            "{note}"
        );
    }

    #[test]
    fn where_template_delete_is_offered_an_unpublished_record_points_to_it_and_other_cases_keep_virsh()
     {
        let mut fake = Fake::failing(&["publish"]);
        let err = run_steps(&mut fake, &with_delete_on(), "t-img", "tpl@t-img.qcow2").unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("remove its volumes with: template_delete")
                && msg.contains("'t-img'")
                && !msg.contains("vol-delete"),
            "{msg}"
        );
        // A record of another import: template_delete would delete that import's template, so the command for the
        // one volume this import made stays.
        let mut fake = Fake {
            not_mine: vec!["publish"],
            ..Fake::default()
        };
        let err = run_steps(&mut fake, &with_delete_on(), "t-img", "tpl@t-img.qcow2").unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("vol-delete --pool agent-vms tpl@t-img.qcow2")
                && !msg.contains("template_delete"),
            "{msg}"
        );
        // A volume without a record has no template for the tool to delete.
        let leftover = facts(vec![vol("tpl@t-img.qcow2", 1)], 50);
        let msg = plan(&with_delete_on(), &leftover, small());
        assert!(
            msg.contains("vol-delete --pool agent-vms tpl@t-img.qcow2")
                && !msg.contains("template_delete"),
            "{msg}"
        );
    }

    /// A pool's record volumes in memory.
    #[derive(Default)]
    struct Pool {
        volumes: std::cell::RefCell<std::collections::BTreeMap<String, Vec<u8>>>,
        fail_delete: bool,
        /// How many reads fail before one succeeds, and how many reads were made.
        failing_reads: std::cell::Cell<u32>,
        reads: std::cell::Cell<u32>,
    }

    impl Pool {
        fn holding(id: &str, state: State) -> Self {
            let pool = Self::default();
            let mut record = building_record(&request(), id, 0);
            record.state = state;
            pool.volumes.borrow_mut().insert(
                volnames::template_meta_name("t-img"),
                record::encode(&record).unwrap(),
            );
            pool
        }

        fn stored(&self) -> Option<Vec<u8>> {
            self.volumes
                .borrow()
                .get(&volnames::template_meta_name("t-img"))
                .cloned()
        }
    }

    impl RecordStore for Pool {
        fn write(&self, volume: &str, bytes: &[u8]) -> Result<()> {
            self.volumes
                .borrow_mut()
                .insert(volume.to_string(), bytes.to_vec());
            Ok(())
        }

        fn read(&self, volume: &str) -> Result<Vec<u8>> {
            self.reads.set(self.reads.get() + 1);
            if self.failing_reads.get() > 0 {
                self.failing_reads.set(self.failing_reads.get() - 1);
                bail!("libvirt: the connection was reset");
            }
            self.volumes
                .borrow()
                .get(volume)
                .cloned()
                .ok_or_else(|| anyhow!("no volume '{volume}'"))
        }
    }

    impl RecordVolumes for Pool {
        fn exists(&self, volume: &str) -> std::result::Result<bool, String> {
            Ok(self.volumes.borrow().contains_key(volume))
        }

        fn delete(&self, volume: &str) -> std::result::Result<(), String> {
            if self.fail_delete {
                return Err("the pool is busy".into());
            }
            self.volumes.borrow_mut().remove(volume);
            Ok(())
        }
    }

    fn ready_record(id: &str) -> Record {
        let mut record = building_record(&request(), id, 0);
        record.state = State::Ready;
        record
    }

    #[test]
    fn publishing_writes_over_this_imports_own_record_and_over_no_other() {
        let mine = Pool::holding("mine", State::Building);
        publish_record(&mine, "t-img", "mine", &ready_record("mine")).unwrap();
        let written = record::decode(&mine.stored().unwrap()).unwrap();
        assert_eq!(
            (written.state, written.capture_id.as_str()),
            (State::Ready, "mine")
        );

        // A record of another import, in any state, stays as it was, and the error names both IDs.
        for state in [State::Building, State::Ready] {
            let other = Pool::holding("other", state);
            let before = other.stored();
            let left = publish_record(&other, "t-img", "mine", &ready_record("mine")).unwrap_err();
            let RecordLeft::NotMine(why) = left else {
                panic!("{left:?}");
            };
            assert!(
                why.contains("tpl@t-img.meta")
                    && why.contains("id other")
                    && why.contains("id mine")
                    && why.contains("left as it is"),
                "{why}"
            );
            assert_eq!(other.stored(), before, "{state:?}");
        }
        // A record that does not decode, or that is gone, cannot be read as this import's, and stays as it is.
        let junk = Pool::default();
        junk.volumes
            .borrow_mut()
            .insert("tpl@t-img.meta".into(), vec![b'x'; 10]);
        assert!(matches!(
            publish_record(&junk, "t-img", "mine", &ready_record("mine")),
            Err(RecordLeft::Unreadable(_))
        ));
        assert_eq!(junk.stored(), Some(vec![b'x'; 10]));
        let gone = Pool::default();
        assert!(matches!(
            publish_record(&gone, "t-img", "mine", &ready_record("mine")),
            Err(RecordLeft::Unreadable(_))
        ));
        assert!(gone.stored().is_none());
    }

    #[test]
    fn a_record_that_fails_to_read_once_is_read_again_and_published() {
        let pool = Pool::holding("mine", State::Building);
        pool.failing_reads.set(1);
        publish_record(&pool, "t-img", "mine", &ready_record("mine")).unwrap();
        let written = record::decode(&pool.stored().unwrap()).unwrap();
        assert_eq!(written.state, State::Ready);
    }

    /// The steps of an import over `pool`, with the upload failing when `upload_fails`.
    struct Over<'a> {
        pool: &'a Pool,
        upload_fails: bool,
    }

    impl ImportSteps for Over<'_> {
        fn stage(&mut self) -> Result<()> {
            if self.upload_fails {
                bail!("the upload broke");
            }
            Ok(())
        }

        fn publish(&mut self) -> std::result::Result<(), RecordLeft> {
            publish_record(self.pool, "t-img", "mine", &ready_record("mine"))
        }

        fn delete_record(&mut self) -> std::result::Result<(), RecordLeft> {
            remove_record(self.pool, "t-img", "mine")
        }

        fn delete_volume(&mut self) -> std::result::Result<(), String> {
            Ok(())
        }
    }

    /// A sink that takes writes, and starts the shutdown at its first one when `trips` is set, as a signal that arrives
    /// while the image copies.
    struct Trips<'a> {
        shutdown: &'a Shutdown,
        trips: bool,
        writes: u32,
    }

    impl image::SparseSink for Trips<'_> {
        fn data(&mut self, _: &[u8]) -> Result<()> {
            self.writes += 1;
            if self.trips {
                self.shutdown.trigger();
            }
            Ok(())
        }

        fn hole(&mut self, _: u64) -> Result<()> {
            self.data(&[])
        }
    }

    /// The disk volumes of a pool, in memory, and the upload of an image into them through `send_unless_shut_down`.
    struct CopyingStage<'a> {
        volumes: &'a std::cell::RefCell<BTreeSet<String>>,
        source: &'a Source,
        sink: Trips<'a>,
    }

    impl StageSteps for CopyingStage<'_> {
        type Vol = String;

        fn create(&mut self) -> Result<String> {
            self.volumes.borrow_mut().insert("tpl@t-img.raw".into());
            Ok("tpl@t-img.raw".into())
        }

        fn upload(&mut self, _: &String) -> Result<()> {
            let shutdown = self.sink.shutdown;
            image::send_unless_shut_down(&mut self.sink, self.source, u64::MAX, shutdown)
        }

        fn verify(&mut self, _: &String) -> Result<()> {
            Ok(())
        }

        fn delete(&mut self, vol: &String) -> std::result::Result<(), String> {
            self.volumes.borrow_mut().remove(vol);
            Ok(())
        }
    }

    /// An import whose stage copies an image into `volumes` and whose record lives in `pool`.
    struct CopyingImport<'a> {
        pool: &'a Pool,
        stage: CopyingStage<'a>,
    }

    impl ImportSteps for CopyingImport<'_> {
        fn stage(&mut self) -> Result<()> {
            stage_volume(&mut self.stage, &config(), "tpl@t-img.raw").map(drop)
        }

        fn publish(&mut self) -> std::result::Result<(), RecordLeft> {
            publish_record(self.pool, "t-img", "mine", &ready_record("mine"))
        }

        fn delete_record(&mut self) -> std::result::Result<(), RecordLeft> {
            remove_record(self.pool, "t-img", "mine")
        }

        fn delete_volume(&mut self) -> std::result::Result<(), String> {
            self.stage.volumes.borrow_mut().remove("tpl@t-img.raw");
            Ok(())
        }
    }

    /// A sink that panics at its first write, as `virt`'s `Stream` does when it cannot free an unfinished stream.
    struct Panics;

    impl image::SparseSink for Panics {
        fn data(&mut self, _: &[u8]) -> Result<()> {
            panic!("the stream could not be freed");
        }

        fn hole(&mut self, _: u64) -> Result<()> {
            self.data(&[])
        }
    }

    #[test]
    fn a_panic_while_the_image_copies_deletes_the_volume_and_the_record() {
        let source = undercounted(Format::Raw, 4 * MIB);
        let pool = Pool::holding("mine", State::Building);
        let volumes = std::cell::RefCell::new(BTreeSet::new());
        let shutdown = Shutdown::default();
        let mut steps = PanickingImport {
            pool: &pool,
            volumes: &volumes,
            source: &source,
            shutdown: &shutdown,
        };
        let err = format!(
            "{:#}",
            run_steps(&mut steps, &config(), "t-img", "tpl@t-img.raw").unwrap_err()
        );
        assert_eq!(err, "the import failed with an internal error (a panic)");
        assert!(volumes.borrow().is_empty(), "the volume is deleted");
        assert!(pool.stored().is_none(), "the record is deleted");
    }

    #[test]
    fn a_panic_whose_volume_stays_names_it_and_still_deletes_the_record() {
        let mut fake = Fake::failing(&["delete_volume"]);
        fake.panics = true;
        let msg = format!("{:#}", run(&mut fake).unwrap_err());
        assert_eq!(fake.calls, ["stage", "delete_volume", "delete_record"]);
        assert!(
            msg.starts_with("the import failed with an internal error (a panic); "),
            "{msg}"
        );
        assert!(
            msg.contains("vol-delete --pool agent-vms tpl@t-img.qcow2"),
            "{msg}"
        );
    }

    /// An import whose stage makes its volume in `volumes` and then panics while it copies.
    struct PanickingImport<'a> {
        pool: &'a Pool,
        volumes: &'a std::cell::RefCell<BTreeSet<String>>,
        source: &'a Source,
        shutdown: &'a Shutdown,
    }

    impl ImportSteps for PanickingImport<'_> {
        fn stage(&mut self) -> Result<()> {
            self.volumes.borrow_mut().insert("tpl@t-img.raw".into());
            image::send_unless_shut_down(&mut Panics, self.source, u64::MAX, self.shutdown)
        }

        fn publish(&mut self) -> std::result::Result<(), RecordLeft> {
            publish_record(self.pool, "t-img", "mine", &ready_record("mine"))
        }

        fn delete_record(&mut self) -> std::result::Result<(), RecordLeft> {
            remove_record(self.pool, "t-img", "mine")
        }

        fn delete_volume(&mut self) -> std::result::Result<(), String> {
            self.volumes.borrow_mut().remove("tpl@t-img.raw");
            Ok(())
        }
    }

    #[test]
    fn an_import_cancelled_while_it_copies_stops_at_its_next_write_and_deletes_its_volume_and_record()
     {
        let source = undercounted(Format::Raw, 4 * MIB);
        for cancelled in [false, true] {
            let pool = Pool::holding("mine", State::Building);
            let volumes = std::cell::RefCell::new(BTreeSet::new());
            let shutdown = Shutdown::default();
            let mut steps = CopyingImport {
                pool: &pool,
                stage: CopyingStage {
                    volumes: &volumes,
                    source: &source,
                    sink: Trips {
                        shutdown: &shutdown,
                        trips: cancelled,
                        writes: 0,
                    },
                },
            };
            let result = run_steps(&mut steps, &config(), "t-img", "tpl@t-img.raw");
            if cancelled {
                let err = format!("{:#}", result.unwrap_err());
                assert!(err.contains("the server is shutting down"), "{err}");
                assert_eq!(
                    steps.stage.sink.writes, 1,
                    "the copy stops at the next write"
                );
                assert!(volumes.borrow().is_empty(), "the volume is deleted");
                assert!(pool.stored().is_none(), "the record is deleted");
            } else {
                result.unwrap();
                assert!(steps.stage.sink.writes > 1);
                assert_eq!(
                    volumes.borrow().len(),
                    1,
                    "an import nobody cancelled keeps its volume"
                );
                let ready = record::decode(&pool.stored().unwrap()).unwrap();
                assert_eq!(ready.state, State::Ready);
            }
        }
    }

    #[test]
    fn an_import_prepared_after_the_shutdown_began_is_refused_and_an_earlier_one_is_waited_for() {
        let shutdown = Shutdown::default();
        let busy = begin_import(&shutdown, "t-img").unwrap();
        assert_eq!(
            shutdown.wait_idle(std::time::Duration::ZERO),
            ["import of template 't-img'"]
        );

        shutdown.trigger();
        let err = begin_import(&shutdown, "t-other").unwrap_err();
        assert!(
            format!("{err:#}").contains("the server is shutting down"),
            "{err:#}"
        );
        // The refused import registered nothing, and the earlier one is still the only one the exit waits for.
        assert_eq!(
            shutdown.wait_idle(std::time::Duration::ZERO),
            ["import of template 't-img'"]
        );
        drop(busy);
        assert!(shutdown.wait_idle(std::time::Duration::ZERO).is_empty());
    }

    #[test]
    fn prepare_import_registers_with_the_shutdown_before_it_writes_the_record() {
        let code = include_str!("import.rs")
            .split_once("#[cfg(test)]\nmod tests {")
            .map_or("", |(code, _)| code);
        let body = code
            .split_once("pub fn prepare_import(")
            .expect("prepare_import is defined")
            .1;
        let registers = body.find("begin_import(").expect("it registers the import");
        let writes = body.find("record::write(").expect("it writes the record");
        assert!(
            registers < writes,
            "a refusal after the record exists would leave a building record"
        );
    }

    #[test]
    fn a_record_that_never_reads_is_left_and_the_error_gives_the_command_that_removes_it() {
        let meta_command = "vol-delete --pool agent-vms tpl@t-img.meta";
        for upload_fails in [false, true] {
            let pool = Pool::holding("mine", State::Building);
            pool.failing_reads.set(u32::MAX);
            let before = pool.stored();
            let mut steps = Over {
                pool: &pool,
                upload_fails,
            };
            let err = run_steps(&mut steps, &config(), "t-img", "tpl@t-img.qcow2").unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("could not be read") && msg.contains("the connection was reset"),
                "{upload_fails}: {msg}"
            );
            assert!(msg.contains(meta_command), "{upload_fails}: {msg}");
            assert_eq!(msg.contains("the upload broke"), upload_fails, "{msg}");
            // The record was not touched, and the read was tried twice, no more.
            assert_eq!(pool.stored(), before);
            assert_eq!(pool.reads.get(), 2, "{upload_fails}");
        }
        // The command is not offered for a record that belongs to another import.
        let other = Pool::holding("other", State::Building);
        let mut steps = Over {
            pool: &other,
            upload_fails: false,
        };
        let err = run_steps(&mut steps, &config(), "t-img", "tpl@t-img.qcow2").unwrap_err();
        assert!(!format!("{err:#}").contains(meta_command), "{err:#}");
    }

    #[test]
    fn removing_deletes_this_imports_own_record_and_leaves_any_other() {
        let mine = Pool::holding("mine", State::Building);
        remove_record(&mine, "t-img", "mine").unwrap();
        assert!(mine.stored().is_none());

        for state in [State::Building, State::Ready] {
            let other = Pool::holding("other", state);
            let before = other.stored();
            let left = remove_record(&other, "t-img", "mine").unwrap_err();
            assert!(
                matches!(&left, RecordLeft::NotMine(why) if why.contains("id other") && why.contains("id mine")),
                "{left:?}"
            );
            assert_eq!(other.stored(), before, "{state:?}");
        }
        let junk = Pool::default();
        junk.volumes
            .borrow_mut()
            .insert("tpl@t-img.meta".into(), vec![b'x'; 10]);
        assert!(matches!(
            remove_record(&junk, "t-img", "mine"),
            Err(RecordLeft::Unreadable(_))
        ));
        assert!(junk.stored().is_some());
        // No record is nothing to delete, and a refused delete is a failure, not an ownership question.
        remove_record(&Pool::default(), "t-img", "mine").unwrap();
        let stuck = Pool {
            fail_delete: true,
            ..Pool::holding("mine", State::Building)
        };
        assert_eq!(
            remove_record(&stuck, "t-img", "mine"),
            Err(RecordLeft::Failed("the pool is busy".into()))
        );
    }
}
