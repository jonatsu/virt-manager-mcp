//! The variables and TPM state that a snapshot of a shut-off VM saves, as the pool volumes `<vm>@<snapshot>.vars` and
//! `<vm>@<snapshot>.tpm` (`docs/plans/custom-templates-design.md`, "Snapshots").
//!
//! The sequence is apart from libvirt, behind `StateVolumes` and `SnapshotCalls`, so that a test can fail each step.
//! Every volume name comes from the VM and snapshot names through `volnames`, and a name is acted on only when
//! `volnames::copy_of` reads it back as a copy of that VM: no step matches by prefix. A VM named `tpl` owns no copy,
//! because `tpl@<name>.vars` is a template's volume. Only the volumes of `manage.disk_pool` are reached, through
//! `PoolVolumes`, which is built from the pool `disk_pool` returns.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use virt::connect::Connect;
use virt::error::ErrorNumber;
use virt::storage_pool::StoragePool;
use virt::storage_vol::StorageVol;

use super::{delete_by_handle, disk_pool, volume_listed};
use crate::capture;
use crate::hypervisor::Hypervisor;
use crate::image::{self, Format};
use crate::tpm;
use crate::volnames::{self, CopyRole, StateKind};

/// The kinds of state a VM has, in the order the copies are made.
pub(super) const KINDS: [StateKind; 2] = [StateKind::Vars, StateKind::Tpm];

/// The most bytes `StateVolumes::same` reads from one volume. A variables or TPM state file is a few hundred KiB.
const READ_BACK_LIMIT: u64 = 32 << 20;

/// The pool volumes the sequence reads and changes, by name.
pub(super) trait StateVolumes {
    /// Rescans the pool, so that files libvirt made outside the server's calls, such as `<vm>.vars` at the VM's first
    /// start, are listed.
    fn refresh(&mut self) -> Result<()>;
    /// Whether the pool holds a volume named `name`.
    fn exists(&mut self, name: &str) -> Result<bool>;
    /// Copies the volume `source` to the new volume `target`, raw, keeping the owner, and checks the copy. It refuses a
    /// `source` that is not a plain raw state file of a sane size (`check_source`) before it makes anything. A failed
    /// copy leaves no `target` behind, and a `target` that exists already is never touched.
    fn copy(&mut self, source: &str, target: &str) -> Result<()>;
    /// Runs the check of `source` that `copy` runs first, and changes nothing. A caller that deletes a volume to copy
    /// onto its name calls it before the delete, so that a source that `copy` would refuse costs no volume.
    fn check_copyable(&mut self, source: &str) -> Result<()>;
    /// Reads both volumes in full and tells whether their bytes are equal, which `copy`'s check of the first bytes does
    /// not. A revert reads its journal back with it.
    fn same(&mut self, first: &str, second: &str) -> Result<bool>;
    /// Deletes the volume `name`: `true` when it was deleted, `false` when the pool had none.
    fn delete(&mut self, name: &str) -> Result<bool>;
    /// The name of every volume in the pool, from libvirt's listing.
    fn names(&mut self) -> Result<Vec<String>>;
}

/// The libvirt calls that make and drop the snapshot itself.
pub(super) trait SnapshotCalls {
    /// Takes the snapshot.
    fn take(&mut self) -> Result<()>;
    /// Deletes the snapshot that `take` made.
    fn remove(&mut self) -> Result<()>;
}

/// Where a kind of state of a VM lives, as its definition says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Source {
    /// The VM has none: no UEFI variables, or no TPM.
    Absent,
    /// The pool volume `<vm>.vars` or `<vm>.tpm`.
    Pool,
    /// Somewhere else, such as libvirt's own directory: the path, or a word for it when the definition names none.
    Elsewhere(String),
}

/// The state files a VM's definition uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Definition {
    pub vars: Source,
    pub tpm: Source,
}

/// What `create` saved.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Saved {
    pub vars: bool,
    pub tpm: bool,
    /// Why a state the VM has was not saved, as a phrase for the reply.
    pub unsaved: Vec<String>,
}

/// What a removal did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Removal {
    pub deleted: Vec<String>,
    /// Each volume that stays, with the cause.
    pub failed: Vec<(String, String)>,
    /// Why the pool could not be listed, so that copies of no snapshot that exists may have stayed.
    pub listing: Option<String>,
}

impl Removal {
    /// The text a reply adds for the removal, which starts with `; `, and is empty when nothing happened.
    pub(super) fn note(&self) -> String {
        let mut note = String::new();
        if !self.deleted.is_empty() {
            note.push_str(&format!(
                "; deleted the saved state {}",
                self.deleted.join(", ")
            ));
        }
        for (name, why) in &self.failed {
            note.push_str(&format!(
                "; could not delete {name} ({why}), which stays in the disk pool"
            ));
        }
        if let Some(why) = &self.listing {
            note.push_str(&format!(
                "; could not list the disk pool ({why}), so saved state of snapshots that no longer exist may stay"
            ));
        }
        note
    }

    /// Whether a volume stays or the listing failed.
    pub(super) fn incomplete(&self) -> bool {
        !self.failed.is_empty() || self.listing.is_some()
    }

    /// The removal itself when it left nothing behind, for the expiry sweep of `vm`.
    ///
    /// # Errors
    ///
    /// Fails when a volume stays or the listing failed, so that the sweep keeps the VM and retries it.
    pub(super) fn require_complete(self, vm: &str) -> Result<Self> {
        if self.incomplete() {
            bail!(
                "could not finish deleting the saved state of the snapshots of '{vm}'{}; VM '{vm}' is kept so the \
                 next sweep retries it",
                self.note()
            );
        }
        Ok(self)
    }
}

/// The reply of `snapshot_delete` for a snapshot that libvirt no longer has, after `removal` of its copies. `None`
/// when there were no copies either, which leaves the snapshot not found.
pub(super) fn gone_reply(vm: &str, snapshot: &str, removal: &Removal) -> Option<String> {
    if removal.deleted.is_empty() && removal.failed.is_empty() {
        return None;
    }
    Some(format!(
        "snapshot '{snapshot}' of '{vm}' does not exist in libvirt{}",
        removal.note()
    ))
}

/// The copies and journals of a VM that the pool holds.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct StateListing {
    /// Every copy and journal, sorted.
    pub volumes: Vec<String>,
    /// For each snapshot, what its copies hold.
    pub saved: BTreeMap<String, Vec<StateKind>>,
    /// The copies of no snapshot that exists, and every journal.
    pub leftovers: Vec<String>,
}

/// Whether `vm` is the name that owns no copy: `tpl@<name>.vars` is a template's volume (`volnames::RESERVED_VM_NAME`).
pub(super) fn owns_no_copy(vm: &str) -> bool {
    vm == volnames::RESERVED_VM_NAME
}

/// The name of the volume that holds the VM's own state of `kind`.
pub(super) fn own_name(vm: &str, kind: StateKind) -> String {
    match kind {
        StateKind::Vars => volnames::vars_name(vm),
        StateKind::Tpm => volnames::tpm_name(vm),
    }
}

/// The name of the copy of `kind` saved with `snapshot`.
pub(super) fn copy_name(vm: &str, snapshot: &str, kind: StateKind) -> String {
    match kind {
        StateKind::Vars => volnames::snapshot_vars_name(vm, snapshot),
        StateKind::Tpm => volnames::snapshot_tpm_name(vm, snapshot),
    }
}

/// What a kind of state is called in a message.
pub(super) fn what(kind: StateKind) -> &'static str {
    match kind {
        StateKind::Vars => "variables",
        StateKind::Tpm => "TPM state",
    }
}

/// The names of the copies of `snapshot` of `vm`. A name that `copy_of` does not read back as that copy is left out: a
/// snapshot made outside the server may carry a name, such as one with an `@`, that would build another volume's name.
fn derived(vm: &str, snapshot: &str) -> Vec<String> {
    if owns_no_copy(vm) {
        return Vec::new();
    }
    KINDS
        .into_iter()
        .map(|kind| (kind, copy_name(vm, snapshot, kind)))
        .filter(|(kind, name)| {
            volnames::copy_of(vm, name).is_some_and(|copy| {
                copy.role == CopyRole::Snapshot && copy.snapshot == snapshot && copy.kind == *kind
            })
        })
        .map(|(_, name)| name)
        .collect()
}

/// Refuses a VM named `tpl`, whose snapshot copies would be named like a template's volumes.
///
/// # Errors
///
/// Fails for the name `tpl`.
pub(super) fn check_vm(vm: &str) -> Result<()> {
    if owns_no_copy(vm) {
        bail!(
            "cannot snapshot the VM '{vm}': a copy of its variables would be named like the variables of a template; \
             delete the VM and make it again under another name"
        );
    }
    Ok(())
}

/// Reads which state files the definition `xml` of VM `vm` uses, given the directory of `disk_pool`. A state counts as
/// the pool's only when the definition names exactly `<pool dir>/<vm>.vars` or `<pool dir>/<vm>.tpm`: another VM's file
/// in the same directory, or a path anywhere else, is not.
///
/// # Errors
///
/// Fails when `xml` is not a domain definition.
pub(super) fn definition(xml: &str, pool_dir: Option<&Path>, vm: &str) -> Result<Definition> {
    let doc = roxmltree::Document::parse(xml).context("reading the VM's definition")?;
    let root = doc.root_element();
    let place = |path: Option<String>, file: String, own: &str| match path {
        Some(path) if pool_dir.is_some_and(|dir| Path::new(&path) == dir.join(&file)) => {
            Source::Pool
        }
        Some(path) => Source::Elsewhere(path),
        None => Source::Elsewhere(own.to_string()),
    };
    let vars = match super::child(root, "os").filter(|os| super::has_variables_file(*os)) {
        None => Source::Absent,
        Some(os) => {
            let path = super::child(os, "nvram").and_then(|nvram| {
                super::child(nvram, "source")
                    .and_then(|s| s.attribute("file"))
                    .or_else(|| nvram.text())
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
            });
            place(
                path,
                volnames::vars_name(vm),
                "libvirt's own variables store",
            )
        }
    };
    let tpm = match root.descendants().find(|n| n.has_tag_name("tpm")) {
        None => Source::Absent,
        Some(tpm) => {
            let path = tpm
                .children()
                .filter(|n| n.has_tag_name("backend"))
                .flat_map(|backend| backend.children().filter(|n| n.has_tag_name("source")))
                .find_map(|source| source.attribute("path").map(str::to_string));
            place(
                path,
                volnames::tpm_name(vm),
                "libvirt's own TPM state location",
            )
        }
    };
    Ok(Definition { vars, tpm })
}

/// Takes the snapshot of a running VM, or of a VM whose state files the server cannot reach: nothing is copied.
///
/// # Errors
///
/// Fails for a VM named `tpl`, and when libvirt refuses the snapshot.
pub(super) fn create_running(calls: &mut impl SnapshotCalls, vm: &str) -> Result<Saved> {
    check_vm(vm)?;
    calls.take()?;
    Ok(Saved::default())
}

/// What `prepare` decided to copy, and what it did not.
#[derive(Default)]
struct Plan {
    kinds: Vec<StateKind>,
    unsaved: Vec<String>,
}

/// Rescans the pool and decides, before any snapshot exists, which state files to copy: those that the definition
/// names as the VM's pool volumes and that the pool holds. A volume that the definition does not use is never copied,
/// because a revert would write it back as the VM's own. A state the VM has but that is not copied is told in
/// `unsaved`.
///
/// # Errors
///
/// Fails when the pool cannot be rescanned or looked up, and when a copy's name is taken already.
fn prepare(
    store: &mut impl StateVolumes,
    vm: &str,
    snapshot: &str,
    definition: &Definition,
) -> Result<Plan> {
    store
        .refresh()
        .context("cannot refresh the disk pool to find the VM's state files")?;
    let mut plan = Plan::default();
    for kind in KINDS {
        let source = own_name(vm, kind);
        let (noun, pronoun) = match kind {
            StateKind::Vars => ("variables", "them"),
            StateKind::Tpm => ("TPM state", "it"),
        };
        match match kind {
            StateKind::Vars => &definition.vars,
            StateKind::Tpm => &definition.tpm,
        } {
            Source::Absent => {}
            Source::Elsewhere(place) => plan.unsaved.push(format!(
                "no {noun} {} saved, because the VM keeps {pronoun} in {place}, not in the volume {source} of the disk \
                 pool",
                verb(kind)
            )),
            Source::Pool => {
                // A copy under the snapshot's name refuses first, whether or not the state file is there: a revert to
                // this snapshot would write an earlier VM's copy into the VM.
                let target = copy_name(vm, snapshot, kind);
                if store.exists(&target)? {
                    bail!(
                        "volume '{target}' already exists in the disk pool, left by an earlier snapshot '{snapshot}' \
                         of '{vm}'; snapshot_delete with the name '{snapshot}' removes it. Nothing was created"
                    );
                }
                if !store.exists(&source)? {
                    plan.unsaved.push(format!(
                        "no {noun} {} saved, because the VM has no {source} volume in the disk pool",
                        verb(kind)
                    ));
                    continue;
                }
                plan.kinds.push(kind);
            }
        }
    }
    Ok(plan)
}

/// "was" or "were", for the noun of `kind` in a message.
fn verb(kind: StateKind) -> &'static str {
    match kind {
        StateKind::Vars => "were",
        StateKind::Tpm => "was",
    }
}

/// Takes the snapshot of a shut-off VM and copies the variables and TPM state that its definition keeps in the pool.
/// The pool is rescanned and checked before the snapshot is taken, so a busy pool or a leftover copy refuses first. A
/// failed copy deletes the snapshot and every copy this call made.
///
/// # Errors
///
/// Fails for a VM named `tpl`, when `prepare` does, when libvirt refuses the snapshot, and when a copy fails, naming
/// what could not be undone.
pub(super) fn create(
    calls: &mut impl SnapshotCalls,
    store: &mut impl StateVolumes,
    vm: &str,
    snapshot: &str,
    definition: &Definition,
) -> Result<Saved> {
    check_vm(vm)?;
    let plan = prepare(store, vm, snapshot, definition)?;
    calls.take()?;
    let mut made = Vec::new();
    match copy_state(store, vm, snapshot, &plan.kinds, &mut made) {
        Ok(saved) => Ok(Saved {
            unsaved: plan.unsaved,
            ..saved
        }),
        Err(cause) => {
            let stays: Vec<String> = made
                .iter()
                .rev()
                .filter_map(|name| {
                    store
                        .delete(name)
                        .err()
                        .map(|e| format!("; '{name}' stays in the disk pool ({e:#})"))
                })
                .collect();
            let undone = match calls.remove() {
                Ok(()) => "the snapshot was deleted again".to_string(),
                Err(e) => format!(
                    "snapshot '{snapshot}' could not be deleted again ({e:#}) and stays without its state copies"
                ),
            };
            Err(anyhow!(
                "cannot save the state of snapshot '{snapshot}' of '{vm}': {cause:#}{}; {undone}",
                stays.concat()
            ))
        }
    }
}

/// Copies each of `kinds` to its snapshot copy, and records each copy it made in `made`.
fn copy_state(
    store: &mut impl StateVolumes,
    vm: &str,
    snapshot: &str,
    kinds: &[StateKind],
    made: &mut Vec<String>,
) -> Result<Saved> {
    let mut saved = Saved::default();
    for &kind in kinds {
        let (source, target) = (own_name(vm, kind), copy_name(vm, snapshot, kind));
        store
            .copy(&source, &target)
            .with_context(|| format!("cannot save the {} as '{target}'", what(kind)))?;
        made.push(target);
        match kind {
            StateKind::Vars => saved.vars = true,
            StateKind::Tpm => saved.tpm = true,
        }
    }
    Ok(saved)
}

/// Deletes each of `names`, and collects what happened.
fn remove(store: &mut impl StateVolumes, names: impl IntoIterator<Item = String>) -> Removal {
    let mut removal = Removal::default();
    for name in names {
        match store.delete(&name) {
            Ok(true) => removal.deleted.push(name),
            Ok(false) => {}
            Err(e) => removal.failed.push((name, format!("{e:#}"))),
        }
    }
    removal
}

/// Deletes the copies of one snapshot, by their derived names.
pub(super) fn delete_snapshot(store: &mut impl StateVolumes, vm: &str, snapshot: &str) -> Removal {
    remove(store, derived(vm, snapshot))
}

/// Deletes every copy and journal of the VM: those of each of `snapshots` by derived name, and every volume that the
/// pool lists and `copy_of` reads as a copy of the VM. A listing that fails is reported, and the derived names are
/// still deleted.
pub(super) fn delete_all(store: &mut impl StateVolumes, vm: &str, snapshots: &[String]) -> Removal {
    if owns_no_copy(vm) {
        return Removal::default();
    }
    let mut names: BTreeSet<String> = snapshots.iter().flat_map(|s| derived(vm, s)).collect();
    let mut listing = None;
    match store.names() {
        Ok(listed) => names.extend(
            listed
                .into_iter()
                .filter(|n| volnames::copy_of(vm, n).is_some()),
        ),
        Err(e) => listing = Some(format!("{e:#}")),
    }
    Removal {
        listing,
        ..remove(store, names)
    }
}

/// Sorts the pool's `volumes` into the VM's copies and journals, and tells which of `snapshots` have copies.
pub(super) fn listing(vm: &str, snapshots: &[String], volumes: &[String]) -> StateListing {
    let mut out = StateListing::default();
    if owns_no_copy(vm) {
        return out;
    }
    let mut saved: BTreeMap<String, (bool, bool)> = BTreeMap::new();
    for volume in volumes {
        let Some(copy) = volnames::copy_of(vm, volume) else {
            continue;
        };
        out.volumes.push(volume.clone());
        if copy.role == CopyRole::Snapshot && snapshots.contains(&copy.snapshot) {
            let kinds = saved.entry(copy.snapshot).or_default();
            match copy.kind {
                StateKind::Vars => kinds.0 = true,
                StateKind::Tpm => kinds.1 = true,
            }
        } else {
            out.leftovers.push(volume.clone());
        }
    }
    out.volumes.sort();
    out.leftovers.sort();
    out.saved = saved
        .into_iter()
        .map(|(snapshot, (vars, tpm))| {
            let kinds = [(vars, StateKind::Vars), (tpm, StateKind::Tpm)]
                .into_iter()
                .filter_map(|(present, kind)| present.then_some(kind))
                .collect();
            (snapshot, kinds)
        })
        .collect();
    out
}

/// A volume's owner, group and mode, as libvirt's volume XML shows them.
#[derive(Debug, PartialEq, Eq)]
struct Permissions {
    owner: String,
    group: String,
    mode: String,
}

/// Reads the permissions of `volume` from its XML `volume_xml`, for a copy to carry.
///
/// # Errors
///
/// Fails, naming the volume, when the XML does not parse or has no owner, group and mode: a copy made without them
/// would be owned by root, and a TPM state file that the swtpm user cannot open keeps its VM from starting. It also
/// fails when an owner or group is not a number, or when the mode is not three or four octal digits or sets a setuid,
/// setgid or sticky bit, because a copy must not carry more than a plain file's access.
fn permissions_of(volume: &str, volume_xml: &str) -> Result<Permissions> {
    let permissions = read_permissions(volume_xml)
        .with_context(|| format!("cannot copy the permissions of volume '{volume}'"))?;
    let numeric = |id: &str| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
    let plain_mode = {
        let mode = permissions.mode.as_str();
        (3..=4).contains(&mode.len())
            && mode.bytes().all(|b| (b'0'..=b'7').contains(&b))
            && (mode.len() == 3 || mode.starts_with('0'))
    };
    if !numeric(&permissions.owner) || !numeric(&permissions.group) {
        bail!(
            "volume '{volume}' has the owner '{}' and group '{}', which are not numeric ids",
            permissions.owner,
            permissions.group
        );
    }
    if !plain_mode {
        bail!(
            "volume '{volume}' has the mode '{}', which is not three or four octal digits without a setuid, setgid or \
             sticky bit",
            permissions.mode
        );
    }
    Ok(permissions)
}

/// The owner, group and mode that the XML of a volume shows, as text.
fn read_permissions(volume_xml: &str) -> Result<Permissions> {
    let doc = roxmltree::Document::parse(volume_xml).context("reading the volume's XML")?;
    let permissions = doc
        .root_element()
        .children()
        .find(|n| n.has_tag_name("target"))
        .and_then(|target| target.children().find(|n| n.has_tag_name("permissions")))
        .context("the volume's XML has no permissions")?;
    let field = |tag: &str| -> Result<String> {
        permissions
            .children()
            .find(|n| n.has_tag_name(tag))
            .and_then(|n| n.text())
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
            .with_context(|| format!("the volume's permissions have no {tag}"))
    };
    Ok(Permissions {
        owner: field("owner")?,
        group: field("group")?,
        mode: field("mode")?,
    })
}

/// The XML of a new raw volume `name` of `capacity` bytes that has `permissions`, for a copy of another volume.
/// libvirt gives a copy that names none the owner of the server's process, not the source's.
fn copy_volume_xml(name: &str, capacity: u64, permissions: &Permissions) -> String {
    format!(
        "<volume><name>{}</name><capacity unit='bytes'>{capacity}</capacity><target><format type='raw'/>\
         <permissions><owner>{}</owner><group>{}</group><mode>{}</mode></permissions></target></volume>",
        super::esc(name),
        super::esc(&permissions.owner),
        super::esc(&permissions.group),
        super::esc(&permissions.mode)
    )
}

/// The disk pool, as the connection `conn` that the caller holds sees it. It is built from the pool `disk_pool` returns,
/// which is the pool `manage.disk_pool` names, so no volume of another pool is reached.
pub(super) struct PoolVolumes<'a> {
    hv: &'a Hypervisor,
    conn: &'a Connect,
    pool: StoragePool,
}

impl<'a> PoolVolumes<'a> {
    /// Finds `manage.disk_pool` on `conn`.
    ///
    /// # Errors
    ///
    /// Fails when the pool is not set, missing or not active.
    pub(super) fn open(hv: &'a Hypervisor, conn: &'a Connect) -> Result<Self> {
        let pool = disk_pool(conn, &hv.config().manage)?;
        Ok(Self { hv, conn, pool })
    }

    /// The directory the pool keeps its volumes in, when it has one.
    ///
    /// # Errors
    ///
    /// Fails when libvirt cannot describe the pool.
    pub(super) fn dir(&self) -> Result<Option<PathBuf>> {
        super::pool_dir(&self.pool)
    }

    fn lookup(&self, name: &str) -> std::result::Result<StorageVol, virt::error::Error> {
        StorageVol::lookup_by_name(&self.pool, name)
    }

    /// Finds the volume `source` and refuses it unless `check_source` passes: the volume, its description and its
    /// capacity. It changes nothing, so a caller can run it before it deletes a volume that the copy is to replace.
    fn checked_source(&self, source: &str) -> Result<(StorageVol, String, u64)> {
        let from = self
            .lookup(source)
            .map_err(|e| anyhow!("cannot find volume '{source}': {}", e.message()))?;
        let capacity = from
            .get_info()
            .map_err(|e| anyhow!("cannot read the size of '{source}': {}", e.message()))?
            .capacity;
        let source_xml = from
            .get_xml_desc(0)
            .map_err(|e| anyhow!("cannot read the description of '{source}': {}", e.message()))?;
        // The guest writes the variables, and the clone would take the capacity of whatever libvirt reads the file as,
        // or follow a backing file the file names.
        let head = image::download_head(self.conn, &from, capacity.min(capture::VARS_HEAD_LEN))
            .with_context(|| format!("cannot read the start of '{source}'"))?;
        let file = capture::VarsFile {
            format: super::volume_format(&source_xml)?,
            backing: capture::backing_path(&source_xml)?,
            capacity,
            head,
        };
        check_source(source, &file).with_context(|| format!("cannot copy '{source}'"))?;
        Ok((from, source_xml, capacity))
    }
}

/// What a state volume holds, read from its name's ending, which every name `volnames` builds has: `.vars` or `.tpm`.
///
/// # Errors
///
/// Fails for any other name, so that a copy never takes a volume that is no state file.
fn kind_of_name(name: &str) -> Result<StateKind> {
    if name.ends_with(".vars") {
        Ok(StateKind::Vars)
    } else if name.ends_with(".tpm") {
        Ok(StateKind::Tpm)
    } else {
        bail!("volume '{name}' is neither a variables file nor TPM state")
    }
}

/// Refuses a TPM state volume of more than `tpm::MAX_STATE_BYTES`.
fn check_tpm_capacity(name: &str, capacity: u64) -> Result<()> {
    if capacity > tpm::MAX_STATE_BYTES {
        bail!(
            "the TPM state volume {name} holds {capacity} bytes, more than the {} bytes that TPM state may hold",
            tpm::MAX_STATE_BYTES
        );
    }
    Ok(())
}

/// Refuses a source volume that a copy must not clone: one libvirt reports as anything but raw or with a backing store,
/// one whose capacity passes the bound of its kind (`capture::MAX_VARS_BYTES` for variables, `tpm::MAX_STATE_BYTES` for
/// TPM state), and one whose first bytes look like an image or container. The guest writes `<vm>.vars` and, with Secure
/// Boot off, can put a qcow2 header that names a backing file in it. libvirt then reports the volume as that qcow2
/// image, and the clone would follow the backing file and take a capacity the guest chose. The checks are those of a
/// capture of the variables (`capture::check_vars_file`).
///
/// # Errors
///
/// Fails on each of those, and for a name that is neither `.vars` nor `.tpm`.
fn check_source(name: &str, file: &capture::VarsFile) -> Result<()> {
    match kind_of_name(name)? {
        StateKind::Vars => capture::check_vars_file(name, file),
        StateKind::Tpm => capture::check_state_file("TPM state", name, file, |capacity| {
            check_tpm_capacity(name, capacity)
        }),
    }
}

impl StateVolumes for PoolVolumes<'_> {
    fn refresh(&mut self) -> Result<()> {
        let name = self.pool.get_name().unwrap_or_default();
        self.hv.refresh_pool(&self.pool).map_err(|failed| {
            anyhow::Error::new(failed).context(format!("cannot refresh storage pool '{name}'"))
        })
    }

    fn exists(&mut self, name: &str) -> Result<bool> {
        volume_listed(
            name,
            self.lookup(name)
                .map(drop)
                .map_err(|e| (e.code(), e.message().to_string())),
        )
    }

    fn check_copyable(&mut self, source: &str) -> Result<()> {
        self.checked_source(source).map(drop)
    }

    fn copy(&mut self, source: &str, target: &str) -> Result<()> {
        // The source is checked before anything is made.
        let (from, source_xml, capacity) = self.checked_source(source)?;
        // The copy names the source's owner, group and mode, because a TPM state file that the swtpm user cannot open
        // keeps its VM from starting, and libvirt would otherwise give the copy to the server's own user.
        let permissions = permissions_of(source, &source_xml)
            .with_context(|| format!("cannot copy '{source}'"))?;
        let copy = StorageVol::create_xml_from(
            &self.pool,
            &copy_volume_xml(target, capacity, &permissions),
            &from,
            0,
        )
        .map_err(|e| anyhow!("{}", e.message()))?;
        // The check reads the copy's own first bytes, as the capture does after its copy of the variables.
        if let Err(cause) = image::verify_volume(self.conn, &copy, Format::Raw) {
            return Err(match delete_by_handle(&copy) {
                Ok(()) => cause.context(format!("the copy '{target}' was deleted")),
                Err(why) => anyhow!("{cause:#}; '{target}' stays in the disk pool ({why})"),
            });
        }
        Ok(())
    }

    fn same(&mut self, first: &str, second: &str) -> Result<bool> {
        let read = |name: &str| -> Result<Vec<u8>> {
            let vol = self
                .lookup(name)
                .map_err(|e| anyhow!("cannot find volume '{name}': {}", e.message()))?;
            let capacity = vol
                .get_info()
                .map_err(|e| anyhow!("cannot read the size of '{name}': {}", e.message()))?
                .capacity;
            if capacity > READ_BACK_LIMIT {
                bail!(
                    "volume '{name}' holds {capacity} bytes, more than the {READ_BACK_LIMIT} that a read-back reads"
                );
            }
            image::download_head(self.conn, &vol, capacity)
                .with_context(|| format!("cannot read volume '{name}'"))
        };
        let (first, second) = (read(first)?, read(second)?);
        Ok(first == second)
    }

    fn delete(&mut self, name: &str) -> Result<bool> {
        let vol = match self.lookup(name) {
            Ok(vol) => vol,
            Err(e) if e.code() == ErrorNumber::NoStorageVolume => return Ok(false),
            Err(e) => bail!("cannot look up volume '{name}': {}", e.message()),
        };
        delete_by_handle(&vol).map_err(|why| anyhow!("{why}"))?;
        Ok(true)
    }

    fn names(&mut self) -> Result<Vec<String>> {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A pool as a map from volume name to content, recording its calls.
    #[derive(Default)]
    struct Fake {
        volumes: BTreeMap<String, String>,
        calls: Vec<String>,
        refresh_fails: bool,
        names_fail: bool,
        /// The copy to this target fails.
        copy_fails: Option<String>,
        /// The delete of this volume fails.
        delete_fails: Option<String>,
    }

    impl Fake {
        fn with(names: &[&str]) -> Self {
            Self {
                volumes: names
                    .iter()
                    .map(|n| ((*n).to_string(), format!("content of {n}")))
                    .collect(),
                ..Self::default()
            }
        }

        fn names_now(&self) -> Vec<&str> {
            self.volumes.keys().map(String::as_str).collect()
        }
    }

    impl StateVolumes for Fake {
        fn refresh(&mut self) -> Result<()> {
            self.calls.push("refresh".into());
            if self.refresh_fails {
                bail!("the pool is busy");
            }
            Ok(())
        }

        fn exists(&mut self, name: &str) -> Result<bool> {
            self.calls.push(format!("exists {name}"));
            Ok(self.volumes.contains_key(name))
        }

        fn check_copyable(&mut self, source: &str) -> Result<()> {
            self.calls.push(format!("check {source}"));
            Ok(())
        }

        fn copy(&mut self, source: &str, target: &str) -> Result<()> {
            self.calls.push(format!("copy {source} {target}"));
            if self.copy_fails.as_deref() == Some(target) {
                bail!("libvirt cannot copy into '{target}'");
            }
            if self.volumes.contains_key(target) {
                bail!("volume '{target}' exists already");
            }
            let content = self
                .volumes
                .get(source)
                .ok_or_else(|| anyhow!("no volume '{source}'"))?
                .clone();
            self.volumes.insert(target.into(), content);
            Ok(())
        }

        fn same(&mut self, first: &str, second: &str) -> Result<bool> {
            self.calls.push(format!("same {first} {second}"));
            Ok(self.volumes.get(first) == self.volumes.get(second))
        }

        fn delete(&mut self, name: &str) -> Result<bool> {
            self.calls.push(format!("delete {name}"));
            if self.delete_fails.as_deref() == Some(name) {
                bail!("libvirt cannot delete '{name}'");
            }
            Ok(self.volumes.remove(name).is_some())
        }

        fn names(&mut self) -> Result<Vec<String>> {
            self.calls.push("names".into());
            if self.names_fail {
                bail!("the pool cannot be listed");
            }
            Ok(self.volumes.keys().cloned().collect())
        }
    }

    #[derive(Default)]
    struct Snaps {
        taken: bool,
        removed: bool,
        take_fails: bool,
        remove_fails: bool,
    }

    impl SnapshotCalls for Snaps {
        fn take(&mut self) -> Result<()> {
            if self.take_fails {
                bail!("libvirt cannot take the snapshot");
            }
            self.taken = true;
            Ok(())
        }

        fn remove(&mut self) -> Result<()> {
            if self.remove_fails {
                bail!("libvirt cannot delete the snapshot");
            }
            self.removed = true;
            Ok(())
        }
    }

    const VARS: Definition = Definition {
        vars: Source::Pool,
        tpm: Source::Absent,
    };
    const BOTH: Definition = Definition {
        vars: Source::Pool,
        tpm: Source::Pool,
    };
    const TPM_ONLY: Definition = Definition {
        vars: Source::Absent,
        tpm: Source::Pool,
    };
    const NEITHER: Definition = Definition {
        vars: Source::Absent,
        tpm: Source::Absent,
    };

    fn make(
        store: &mut Fake,
        vm: &str,
        snapshot: &str,
        definition: &Definition,
    ) -> (Snaps, Result<Saved>) {
        let mut snaps = Snaps::default();
        let result = create(&mut snaps, store, vm, snapshot, definition);
        (snaps, result)
    }

    fn saved(vars: bool, tpm: bool) -> Saved {
        Saved {
            vars,
            tpm,
            unsaved: Vec::new(),
        }
    }

    #[test]
    fn a_shut_off_uefi_vm_saves_its_variables_as_vm_at_snapshot() {
        let mut store = Fake::with(&["a.vars", "a.qcow2"]);
        let (snaps, result) = make(&mut store, "a", "s1", &VARS);
        assert_eq!(result.unwrap(), saved(true, false));
        assert!(snaps.taken && !snaps.removed);
        assert_eq!(store.names_now(), ["a.qcow2", "a.vars", "a@s1.vars"]);
        assert_eq!(store.volumes["a@s1.vars"], "content of a.vars");
        // The pool is rescanned before the source is looked for, because libvirt makes `<vm>.vars` at the first start.
        let refreshed = store.calls.iter().position(|c| c == "refresh").unwrap();
        let looked_up = store
            .calls
            .iter()
            .position(|c| c == "exists a.vars")
            .unwrap();
        assert!(refreshed < looked_up, "{:?}", store.calls);
    }

    #[test]
    fn a_shut_off_vm_with_a_tpm_file_also_saves_it_as_vm_at_snapshot_tpm() {
        let mut store = Fake::with(&["a.vars", "a.tpm"]);
        let (_, result) = make(&mut store, "a", "s1", &BOTH);
        assert_eq!(result.unwrap(), saved(true, true));
        assert_eq!(
            store.names_now(),
            ["a.tpm", "a.vars", "a@s1.tpm", "a@s1.vars"]
        );
        // A BIOS VM with a TPM saves the TPM state alone, and says nothing about variables.
        let mut store = Fake::with(&["a.tpm"]);
        let (_, result) = make(&mut store, "a", "s1", &TPM_ONLY);
        assert_eq!(result.unwrap(), saved(false, true));
        assert_eq!(store.names_now(), ["a.tpm", "a@s1.tpm"]);
    }

    #[test]
    fn a_failed_second_copy_deletes_the_snapshot_and_the_first_copy() {
        let mut store = Fake::with(&["a.vars", "a.tpm"]);
        store.copy_fails = Some("a@s1.tpm".into());
        let (snaps, result) = make(&mut store, "a", "s1", &BOTH);
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("a@s1.tpm"), "{err}");
        assert!(
            snaps.taken && snaps.removed,
            "the snapshot is deleted again"
        );
        assert_eq!(store.names_now(), ["a.tpm", "a.vars"]);
    }

    #[test]
    fn a_leftover_copy_of_the_name_refuses_before_a_snapshot_or_a_copy_is_made_and_is_named() {
        // A copy left by a failed delete, or by a snapshot removed outside the server.
        let mut store = Fake::with(&["a.vars", "a.tpm", "a@s1.tpm"]);
        let (snaps, result) = make(&mut store, "a", "s1", &BOTH);
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("a@s1.tpm"), "{err}");
        assert!(err.contains("snapshot_delete"), "{err}");
        assert!(err.contains("'s1'"), "{err}");
        assert!(!snaps.taken && !snaps.removed);
        // Nothing was copied, and the old copy is as it was.
        assert_eq!(store.names_now(), ["a.tpm", "a.vars", "a@s1.tpm"]);
        assert_eq!(store.volumes["a@s1.tpm"], "content of a@s1.tpm");
        assert!(!store.calls.iter().any(|c| c.starts_with("copy")));
    }

    #[test]
    fn a_leftover_copy_refuses_before_a_snapshot_is_made_even_when_the_vms_own_file_is_missing() {
        // A copy of an earlier VM of the name, for a VM that has no `a.vars` or `a.tpm` in the pool: a revert to the
        // new snapshot of that name would write the old copy into the VM, so the snapshot is refused all the same.
        for (leftover, definition) in [
            ("a@s1.vars", &VARS),
            ("a@s1.tpm", &TPM_ONLY),
            ("a@s1.tpm", &BOTH),
        ] {
            let mut store = Fake::with(&[leftover]);
            let (snaps, result) = make(&mut store, "a", "s1", definition);
            let err = format!("{:#}", result.unwrap_err());
            assert!(
                err.contains(leftover) && err.contains("snapshot_delete"),
                "{err}"
            );
            assert!(!snaps.taken && !snaps.removed);
            assert_eq!(store.names_now(), [leftover]);
        }
    }

    #[test]
    fn a_rollback_that_cannot_finish_says_what_stays() {
        let mut store = Fake::with(&["a.vars", "a.tpm"]);
        store.copy_fails = Some("a@s1.tpm".into());
        store.delete_fails = Some("a@s1.vars".into());
        let mut snaps = Snaps {
            remove_fails: true,
            ..Snaps::default()
        };
        let err = create(&mut snaps, &mut store, "a", "s1", &BOTH).unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("a@s1.vars"), "{err}");
        assert!(err.contains("stays"), "{err}");
        assert!(err.contains("snapshot 's1'"), "{err}");
        assert!(!snaps.removed);
    }

    #[test]
    fn a_pool_that_cannot_be_rescanned_refuses_before_any_snapshot_exists() {
        let mut store = Fake::with(&["a.vars"]);
        store.refresh_fails = true;
        let (snaps, result) = make(&mut store, "a", "s1", &VARS);
        assert!(format!("{:#}", result.unwrap_err()).contains("busy"));
        assert!(!snaps.taken && !snaps.removed);
        assert_eq!(store.calls, ["refresh"]);
        assert_eq!(store.names_now(), ["a.vars"]);
    }

    #[test]
    fn a_vm_whose_definition_has_no_state_gets_no_copies_and_nothing_is_said() {
        let mut store = Fake::with(&["a.qcow2"]);
        let (snaps, result) = make(&mut store, "a", "s2", &NEITHER);
        assert_eq!(result.unwrap(), saved(false, false));
        assert!(snaps.taken);
        assert_eq!(store.names_now(), ["a.qcow2"]);
    }

    #[test]
    fn a_definition_that_names_a_pool_volume_the_pool_lacks_is_told_so_and_snapshotted_anyway() {
        let mut store = Fake::with(&["a.qcow2"]);
        let (snaps, result) = make(&mut store, "a", "s1", &BOTH);
        let result = result.unwrap();
        assert!(!result.vars && !result.tpm);
        assert!(snaps.taken && !snaps.removed);
        assert_eq!(result.unsaved.len(), 2, "{:?}", result.unsaved);
        assert!(result.unsaved[0].contains("a.vars"), "{:?}", result.unsaved);
        assert!(result.unsaved[1].contains("a.tpm"), "{:?}", result.unsaved);
        assert_eq!(store.names_now(), ["a.qcow2"]);
    }

    #[test]
    fn a_pool_volume_that_the_definition_does_not_use_is_never_copied() {
        // A BIOS definition, and a UEFI one whose variables sit outside the pool, with `a.vars` in the pool anyway.
        let mut store = Fake::with(&["a.vars", "a.tpm"]);
        let outside = Definition {
            vars: Source::Elsewhere("/var/lib/libvirt/qemu/nvram/a_VARS.fd".into()),
            tpm: Source::Elsewhere("libvirt's own TPM state".into()),
        };
        for definition in [&NEITHER, &outside] {
            let (snaps, result) = make(&mut store, "a", "s1", definition);
            let result = result.unwrap();
            assert!(!result.vars && !result.tpm);
            assert!(snaps.taken && !snaps.removed);
            assert_eq!(store.names_now(), ["a.tpm", "a.vars"]);
            assert!(!store.calls.iter().any(|c| c.starts_with("copy")));
        }
        // The one that has a path says where the state is, and why it was not saved.
        let (_, result) = make(&mut store, "a", "s1", &outside);
        let result = result.unwrap();
        assert_eq!(result.unsaved.len(), 2, "{:?}", result.unsaved);
        assert!(
            result.unsaved[0].contains("/var/lib/libvirt/qemu/nvram/a_VARS.fd")
                && result.unsaved[0].contains("a.vars"),
            "{:?}",
            result.unsaved
        );
        assert!(
            result.unsaved[1].contains("libvirt's own TPM state")
                && result.unsaved[1].contains("a.tpm"),
            "{:?}",
            result.unsaved
        );
        // A definition without the state says nothing.
        let (_, result) = make(&mut store, "a", "s1", &NEITHER);
        assert!(result.unwrap().unsaved.is_empty());
    }

    const POOL: &str = "/var/lib/libvirt/images/agent-vms";

    fn domain(os: &str, devices: &str) -> String {
        format!("<domain><name>a</name><os>{os}</os><devices>{devices}</devices></domain>")
    }

    fn tpm_device(source: &str) -> String {
        format!(
            "<tpm model='tpm-crb'><backend type='emulator' version='2.0'>{source}</backend></tpm>"
        )
    }

    #[test]
    fn the_definition_decides_which_state_the_vm_uses() {
        let pool = Some(Path::new(POOL));
        let uefi =
            |nvram: &str| format!("<type>hvm</type><loader type='pflash'>/c.fd</loader>{nvram}");
        let own = format!("<nvram format='raw'>{POOL}/a.vars</nvram>");
        let tpm_own = tpm_device(&format!("<source type='file' path='{POOL}/a.tpm'/>"));
        let found = definition(&domain(&uefi(&own), &tpm_own), pool, "a").unwrap();
        assert_eq!(found, BOTH);

        // No UEFI, no TPM.
        let bios = domain("<type>hvm</type>", "");
        assert_eq!(definition(&bios, pool, "a").unwrap(), NEITHER);
        // Firmware autoselection, which fills in `<nvram>` at the define, also counts.
        let auto = "<domain><os firmware='efi'><type>hvm</type>\
            <nvram>/var/lib/libvirt/qemu/nvram/a_VARS.fd</nvram></os></domain>";
        let found = definition(auto, pool, "a").unwrap();
        assert_eq!(
            found.vars,
            Source::Elsewhere("/var/lib/libvirt/qemu/nvram/a_VARS.fd".into())
        );
        // UEFI with no `<nvram>`: nothing in the pool.
        let none = "<domain><os firmware='efi'><type>hvm</type></os></domain>";
        assert!(matches!(
            definition(none, pool, "a").unwrap().vars,
            Source::Elsewhere(_)
        ));
        // The pool directory but another VM's file, a longer path, a `..` and a relative name all fail the match.
        for path in [
            format!("{POOL}/b.vars"),
            format!("{POOL}/sub/a.vars"),
            format!("{POOL}/../agent-vms/x/a.vars"),
            "a.vars".to_string(),
            format!("{POOL}x/a.vars"),
        ] {
            let nvram = format!("<nvram>{path}</nvram>");
            let found = definition(&domain(&uefi(&nvram), ""), pool, "a").unwrap();
            assert_eq!(found.vars, Source::Elsewhere(path.clone()), "{path}");
            let source = format!("<source type='file' path='{path}'/>");
            let found = definition(&domain("", &tpm_device(&source)), pool, "a").unwrap();
            assert_eq!(found.tpm, Source::Elsewhere(path.clone()), "{path}");
        }
        // A TPM with no source keeps its state in libvirt's own location. Another VM's pool file is not this one's.
        let found = definition(&domain("", &tpm_device("")), pool, "a").unwrap();
        assert!(matches!(found.tpm, Source::Elsewhere(_)));
        let other = tpm_device(&format!("<source type='file' path='{POOL}/b.tpm'/>"));
        let found = definition(&domain("", &other), pool, "a").unwrap();
        assert_eq!(found.tpm, Source::Elsewhere(format!("{POOL}/b.tpm")));
        // Without a pool directory nothing is in the pool.
        let found = definition(&domain(&uefi(&own), &tpm_own), None, "a").unwrap();
        assert!(matches!(found.vars, Source::Elsewhere(_)));
        assert!(matches!(found.tpm, Source::Elsewhere(_)));
        assert!(definition("not xml", pool, "a").is_err());
    }

    #[test]
    fn a_running_vm_takes_the_snapshot_and_copies_nothing() {
        let mut snaps = Snaps::default();
        assert_eq!(create_running(&mut snaps, "a").unwrap(), Saved::default());
        assert!(snaps.taken && !snaps.removed);
        // The same refusal as a shut-off VM's.
        let mut snaps = Snaps::default();
        assert!(create_running(&mut snaps, "tpl").is_err());
        assert!(!snaps.taken);
        let mut snaps = Snaps {
            take_fails: true,
            ..Snaps::default()
        };
        assert!(create_running(&mut snaps, "a").is_err());
    }

    #[test]
    fn a_snapshot_that_libvirt_refuses_copies_and_deletes_no_volume() {
        let mut store = Fake::with(&["a.vars"]);
        let mut snaps = Snaps {
            take_fails: true,
            ..Snaps::default()
        };
        assert!(create(&mut snaps, &mut store, "a", "s1", &VARS).is_err());
        assert!(
            store
                .calls
                .iter()
                .all(|c| !c.starts_with("copy") && !c.starts_with("delete")),
            "{:?}",
            store.calls
        );
        assert!(!snaps.removed);
        assert_eq!(store.names_now(), ["a.vars"]);
    }

    #[test]
    fn a_vm_named_tpl_is_refused_before_anything_is_done() {
        let mut store = Fake::with(&["tpl.vars", "tpl@s1.vars"]);
        let (snaps, result) = make(&mut store, "tpl", "s2", &VARS);
        let err = result.unwrap_err().to_string();
        assert!(err.contains("'tpl'"), "{err}");
        assert!(!snaps.taken);
        assert!(store.calls.is_empty());
        assert!(check_vm("tpl").is_err());
        for ok in ["tpl2", "my-tpl", "a"] {
            assert!(check_vm(ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn deleting_a_snapshot_removes_its_copies_and_no_other_volume() {
        let mut store = Fake::with(&[
            "a.vars",
            "a.tpm",
            "a@s1.vars",
            "a@s1.tpm",
            "a@s2.vars",
            "ab@s1.vars",
            "ab@s1.tpm",
            "a.vars.vars",
        ]);
        let removal = delete_snapshot(&mut store, "a", "s1");
        assert_eq!(removal.deleted, ["a@s1.vars", "a@s1.tpm"]);
        assert!(removal.failed.is_empty());
        assert_eq!(
            store.names_now(),
            [
                "a.tpm",
                "a.vars",
                "a.vars.vars",
                "a@s2.vars",
                "ab@s1.tpm",
                "ab@s1.vars"
            ]
        );
    }

    #[test]
    fn deleting_the_copies_of_a_snapshot_without_any_is_not_a_failure() {
        let mut store = Fake::with(&["a.vars"]);
        assert_eq!(delete_snapshot(&mut store, "a", "s1"), Removal::default());
    }

    #[test]
    fn deleting_a_vm_removes_every_copy_and_journal_of_that_vm_alone() {
        let mut store = Fake::with(&[
            "a.vars",
            "a.tpm",
            "a.qcow2",
            "a@s1.vars",
            "a@s1.tpm",
            "a@s2.vars",
            "a@gone.vars",
            "a@@revert@s1.vars",
            "a@@revert@s1.tpm",
            "ab@s1.vars",
            "ab@@revert@s1.vars",
            "b@s1.vars",
            "tpl@s1.vars",
            "tpl@s1.qcow2",
        ]);
        let snapshots = vec!["s1".to_string(), "s2".to_string()];
        let removal = delete_all(&mut store, "a", &snapshots);
        let mut deleted = removal.deleted.clone();
        deleted.sort();
        assert_eq!(
            deleted,
            [
                "a@@revert@s1.tpm",
                "a@@revert@s1.vars",
                "a@gone.vars",
                "a@s1.tpm",
                "a@s1.vars",
                "a@s2.vars"
            ]
        );
        assert!(removal.failed.is_empty(), "{:?}", removal.failed);
        assert_eq!(
            store.names_now(),
            [
                "a.qcow2",
                "a.tpm",
                "a.vars",
                "ab@@revert@s1.vars",
                "ab@s1.vars",
                "b@s1.vars",
                "tpl@s1.qcow2",
                "tpl@s1.vars"
            ]
        );
    }

    #[test]
    fn a_vm_named_tpl_deletes_no_copies_so_a_template_s1_keeps_its_variables() {
        let mut store = Fake::with(&["tpl.vars", "tpl@s1.vars", "tpl@s1.qcow2", "tpl@s1.meta"]);
        let snapshots = vec!["s1".to_string()];
        assert_eq!(
            delete_all(&mut store, "tpl", &snapshots),
            Removal::default()
        );
        assert_eq!(delete_snapshot(&mut store, "tpl", "s1"), Removal::default());
        assert_eq!(
            store.names_now(),
            ["tpl.vars", "tpl@s1.meta", "tpl@s1.qcow2", "tpl@s1.vars"]
        );
        assert!(
            store.calls.iter().all(|c| !c.starts_with("delete")),
            "{:?}",
            store.calls
        );
    }

    #[test]
    fn every_delete_names_a_volume_that_copy_of_reads_as_a_copy_of_the_vm() {
        let mut store = Fake::with(&[
            "a@s1.vars",
            "a@s1.tpm",
            "a@x.vars",
            "ab@s1.vars",
            "a@@revert@s.tpm",
        ]);
        // A snapshot made outside the server may carry any name, such as one with the separator.
        let snapshots: Vec<String> = ["s1", "x@y", "@revert@s", "", "q.vars"]
            .map(String::from)
            .into();
        delete_all(&mut store, "a", &snapshots);
        let deletes: Vec<&str> = store
            .calls
            .iter()
            .filter_map(|c| c.strip_prefix("delete "))
            .collect();
        assert!(!deletes.is_empty());
        for name in deletes {
            assert!(volnames::copy_of("a", name).is_some(), "{name}");
        }
        assert_eq!(store.names_now(), ["ab@s1.vars"]);
    }

    #[test]
    fn a_failed_delete_does_not_stop_the_others_and_is_reported() {
        let mut store = Fake::with(&["a@s1.vars", "a@s1.tpm", "a@s2.vars"]);
        store.delete_fails = Some("a@s1.vars".into());
        let snapshots = vec!["s1".to_string(), "s2".to_string()];
        let removal = delete_all(&mut store, "a", &snapshots);
        assert_eq!(removal.failed.len(), 1);
        assert_eq!(removal.failed[0].0, "a@s1.vars");
        assert!(removal.failed[0].1.contains("cannot delete"));
        assert_eq!(store.names_now(), ["a@s1.vars"]);
    }

    #[test]
    fn a_pool_that_cannot_be_listed_still_loses_the_copies_of_the_snapshots_it_was_given() {
        let mut store = Fake::with(&["a@s1.vars", "a@gone.vars"]);
        store.names_fail = true;
        let removal = delete_all(&mut store, "a", &["s1".to_string()]);
        assert_eq!(removal.deleted, ["a@s1.vars"]);
        assert!(
            removal
                .listing
                .as_deref()
                .is_some_and(|w| w.contains("listed"))
        );
        assert!(removal.incomplete());
        assert_eq!(store.names_now(), ["a@gone.vars"]);
    }

    #[test]
    fn a_removal_is_told_in_a_note_that_starts_with_a_semicolon() {
        assert_eq!(Removal::default().note(), "");
        let removal = Removal {
            deleted: vec!["a@s1.vars".into(), "a@s1.tpm".into()],
            failed: vec![("a@s2.vars".into(), "busy".into())],
            listing: Some("no pool".into()),
        };
        assert_eq!(
            removal.note(),
            "; deleted the saved state a@s1.vars, a@s1.tpm; could not delete a@s2.vars (busy), which stays in the disk \
             pool; could not list the disk pool (no pool), so saved state of snapshots that no longer exist may stay"
        );
        assert!(removal.incomplete());
        assert!(!Removal::default().incomplete());
    }

    #[test]
    fn the_listing_shows_copies_by_snapshot_and_names_the_leftovers() {
        let volumes: Vec<String> = [
            "a.vars",
            "a@s1.vars",
            "a@s1.tpm",
            "a@s2.vars",
            "a@gone.tpm",
            "a@@revert@s1.vars",
            "ab@s1.vars",
            "tpl@s1.vars",
        ]
        .map(String::from)
        .into();
        let snapshots = vec!["s1".to_string(), "s2".to_string(), "s3".to_string()];
        let listing = listing("a", &snapshots, &volumes);
        assert_eq!(
            listing.volumes,
            [
                "a@@revert@s1.vars",
                "a@gone.tpm",
                "a@s1.tpm",
                "a@s1.vars",
                "a@s2.vars"
            ]
        );
        assert_eq!(
            listing.saved,
            BTreeMap::from([
                ("s1".to_string(), vec![StateKind::Vars, StateKind::Tpm]),
                ("s2".to_string(), vec![StateKind::Vars]),
            ])
        );
        assert_eq!(listing.leftovers, ["a@@revert@s1.vars", "a@gone.tpm"]);
        // A VM named `tpl` owns none.
        assert_eq!(
            super::listing("tpl", &["s1".to_string()], &volumes),
            StateListing::default()
        );
    }

    /// A state file as libvirt shows it and the guest or swtpm made it: raw, no backing store, and plain bytes.
    fn plain(capacity: u64) -> capture::VarsFile {
        capture::VarsFile {
            format: "raw".into(),
            backing: None,
            capacity,
            head: vec![1; 4096],
        }
    }

    #[test]
    fn a_source_that_a_clone_would_follow_or_size_by_the_guests_choice_is_refused() {
        // The refusal: the guest wrote a qcow2 header that names a backing file into its variables. libvirt then
        // reports the volume as qcow2 with that backing file, and `create_xml_from` would follow it and take the
        // capacity the guest chose. Each refusal comes from `check_source`, which `copy` runs before it makes a volume.
        let qcow2_head = {
            let mut head = vec![0; 4096];
            head[..4].copy_from_slice(b"QFI\xfb");
            head
        };
        let cases = [
            (
                "qcow2 as libvirt reports it",
                "a.vars",
                capture::VarsFile {
                    format: "qcow2".into(),
                    ..plain(540_672)
                },
                "not raw",
            ),
            (
                "a backing store",
                "a.vars",
                capture::VarsFile {
                    backing: Some("/etc/shadow".into()),
                    ..plain(540_672)
                },
                "backing file, /etc/shadow",
            ),
            (
                "variables over the bound",
                "a.vars",
                plain(capture::MAX_VARS_BYTES + 1),
                "more than the 8 MiB",
            ),
            (
                "TPM state over the bound",
                "a.tpm",
                plain(tpm::MAX_STATE_BYTES + 1),
                "TPM state may hold",
            ),
            (
                "qcow2 magic in a raw variables file",
                "a.vars",
                capture::VarsFile {
                    head: qcow2_head.clone(),
                    ..plain(540_672)
                },
                "starts like an image or container",
            ),
            (
                "qcow2 magic in raw TPM state",
                "a.tpm",
                capture::VarsFile {
                    head: qcow2_head,
                    ..plain(4096)
                },
                "starts like an image or container",
            ),
            (
                "an empty TPM state",
                "a.tpm",
                capture::VarsFile {
                    head: vec![],
                    ..plain(0)
                },
                "TPM state volume a.tpm is empty",
            ),
            (
                "variables with no capacity",
                "a.vars",
                plain(0),
                "variables volume a.vars is empty",
            ),
            (
                "variables whose first bytes could not be read",
                "a.vars",
                capture::VarsFile {
                    head: vec![],
                    ..plain(540_672)
                },
                "variables volume a.vars is empty",
            ),
            (
                "a name that is no state file",
                "a.qcow2",
                plain(4096),
                "neither a variables file nor TPM state",
            ),
        ];
        for (what, name, file, cause) in cases {
            let err = format!("{:#}", check_source(name, &file).unwrap_err());
            assert!(err.contains(cause), "{what}: {err}");
            if name.ends_with(".vars") || name.ends_with(".tpm") {
                assert!(err.contains(name), "{what} does not name the volume: {err}");
            }
        }
        // The same checks pass a plain file, also at the bound.
        check_source("a.vars", &plain(540_672)).unwrap();
        check_source("a.vars", &plain(capture::MAX_VARS_BYTES)).unwrap();
        check_source("a.tpm", &plain(4288)).unwrap();
        check_source("a.tpm", &plain(tpm::MAX_STATE_BYTES)).unwrap();
        check_source("a@s1.vars", &plain(540_672)).unwrap();
        check_source("a@@revert@s1.tpm", &plain(4288)).unwrap();
    }

    #[test]
    fn a_copy_checks_its_source_before_it_makes_the_volume() {
        // `copy` needs libvirt, so this reads the order from the source: a source that fails `check_source` must leave
        // no volume, so the clone comes after the checked source, and so does reading the permissions the copy would
        // carry. The check itself sees the head of the volume, and `check_copyable` runs the same check.
        let (code, _) = include_str!("snapshot_state.rs")
            .split_once("#[cfg(test)]\nmod tests {")
            .expect("the tests module follows the code");
        let method = |start: &str| {
            let (_, body) = code
                .split_once(start)
                .unwrap_or_else(|| panic!("{start} is in the file"));
            let (body, _) = body
                .split_once("\n    }\n")
                .expect("the method ends before the next one");
            body.to_string()
        };
        let at = |text: &str, needle: &str| {
            text.lines()
                .position(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("no line with {needle}"))
        };
        let copy = method("    fn copy(&mut self, source: &str, target: &str) -> Result<()> {\n");
        let checked = at(&copy, "self.checked_source(source)");
        assert!(
            checked < at(&copy, "permissions_of("),
            "the check comes first"
        );
        assert!(
            checked < at(&copy, "create_xml_from("),
            "the check comes first"
        );
        let source = method(
            "    fn checked_source(&self, source: &str) -> Result<(StorageVol, String, u64)> {\n",
        );
        assert!(
            at(&source, "download_head(") < at(&source, "check_source(source"),
            "the check sees the head"
        );
        let copyable = method("    fn check_copyable(&mut self, source: &str) -> Result<()> {\n");
        assert!(copyable.contains("self.checked_source(source)"));
    }

    const TPM_VOLUME_XML: &str = "<volume type='file'><name>a.tpm</name><key>/p/a.tpm</key>\
        <capacity unit='bytes'>4096</capacity><allocation unit='bytes'>4096</allocation>\
        <target><path>/p/a.tpm</path><format type='raw'/>\
        <permissions><mode>0600</mode><owner>114</owner><group>117</group><label>x</label></permissions>\
        </target></volume>";

    #[test]
    fn a_copy_is_made_with_the_owner_group_and_mode_of_its_source() {
        let permissions = permissions_of("a.tpm", TPM_VOLUME_XML).unwrap();
        assert_eq!(
            permissions,
            Permissions {
                owner: "114".into(),
                group: "117".into(),
                mode: "0600".into()
            }
        );
        let xml = copy_volume_xml("a@s1.tpm", 4096, &permissions);
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let text = |path: &[&str]| {
            let mut node = doc.root_element();
            for tag in path {
                node = node.children().find(|n| n.has_tag_name(*tag)).unwrap();
            }
            node.text().unwrap().to_string()
        };
        assert_eq!(text(&["name"]), "a@s1.tpm");
        assert_eq!(text(&["capacity"]), "4096");
        assert_eq!(text(&["target", "permissions", "owner"]), "114");
        assert_eq!(text(&["target", "permissions", "group"]), "117");
        assert_eq!(text(&["target", "permissions", "mode"]), "0600");
        let format = doc
            .descendants()
            .find(|n| n.has_tag_name("format"))
            .unwrap();
        assert_eq!(format.attribute("type"), Some("raw"));
    }

    #[test]
    fn a_source_that_shows_no_owner_is_refused_because_the_copy_would_be_root_s() {
        for xml in [
            "<volume><name>a.tpm</name><target><format type='raw'/></target></volume>",
            "<volume><target><permissions><mode>0600</mode><owner>1</owner></permissions></target></volume>",
            "not xml",
        ] {
            assert!(permissions_of("a.tpm", xml).is_err(), "{xml}");
        }
    }

    fn volume_with(owner: &str, group: &str, mode: &str) -> String {
        format!(
            "<volume><name>a.tpm</name><target><format type='raw'/><permissions><mode>{mode}</mode>\
             <owner>{owner}</owner><group>{group}</group></permissions></target></volume>"
        )
    }

    #[test]
    fn permissions_are_copied_only_as_numeric_ids_and_a_plain_mode() {
        // The shapes libvirt reports for the state files of this server, and a plain three-digit mode.
        for (owner, group, mode) in [
            ("114", "117", "0600"),
            ("64055", "991", "0600"),
            ("0", "0", "0644"),
            ("114", "117", "600"),
            ("114", "117", "0750"),
        ] {
            let xml = volume_with(owner, group, mode);
            let found = permissions_of("a.tpm", &xml);
            assert_eq!(
                found.unwrap(),
                Permissions {
                    owner: owner.into(),
                    group: group.into(),
                    mode: mode.into()
                },
                "{owner} {group} {mode}"
            );
        }
        // A name, a negative or empty id, an id with other characters; a mode with a special bit, a non-octal digit,
        // too few or too many digits, or nothing.
        for (owner, group, mode) in [
            ("root", "117", "0600"),
            ("114", "swtpm", "0600"),
            ("-1", "117", "0600"),
            ("", "117", "0600"),
            ("114", "", "0600"),
            ("11 4", "117", "0600"),
            ("+114", "117", "0600"),
            ("114", "117", "4755"),
            ("114", "117", "2755"),
            ("114", "117", "1777"),
            ("114", "117", "0800"),
            ("114", "117", "0600z"),
            ("114", "117", "06000"),
            ("114", "117", "60"),
            ("114", "117", ""),
        ] {
            let xml = volume_with(owner, group, mode);
            let err = permissions_of("a.tpm", &xml).unwrap_err();
            assert!(
                format!("{err:#}").contains("a.tpm"),
                "{owner} {group} {mode}: {err:#}"
            );
        }
    }

    #[test]
    fn a_snapshot_that_is_gone_has_its_copies_removed_and_the_reply_says_so() {
        let mut store = Fake::with(&["a.vars", "a@s1.vars", "a@s2.vars", "ab@s1.vars"]);
        let removal = delete_snapshot(&mut store, "a", "s1");
        let reply = gone_reply("a", "s1", &removal).expect("something was removed");
        assert!(
            reply.contains("snapshot 's1' of 'a' does not exist"),
            "{reply}"
        );
        assert!(reply.contains("a@s1.vars"), "{reply}");
        assert_eq!(store.names_now(), ["a.vars", "a@s2.vars", "ab@s1.vars"]);
    }

    #[test]
    fn a_snapshot_that_is_gone_and_has_no_copies_stays_not_found() {
        let mut store = Fake::with(&["a.vars", "a@s2.vars"]);
        let removal = delete_snapshot(&mut store, "a", "s1");
        assert_eq!(gone_reply("a", "s1", &removal), None);
        assert_eq!(store.names_now(), ["a.vars", "a@s2.vars"]);
        // A copy that cannot be deleted is still something the caller must hear about.
        let mut store = Fake::with(&["a@s1.vars"]);
        store.delete_fails = Some("a@s1.vars".into());
        let removal = delete_snapshot(&mut store, "a", "s1");
        let reply = gone_reply("a", "s1", &removal).expect("a copy stays");
        assert!(reply.contains("a@s1.vars"), "{reply}");
        // A VM named tpl has no copies to find, so a gone snapshot stays not found.
        let mut store = Fake::with(&["tpl@s1.vars"]);
        let removal = delete_snapshot(&mut store, "tpl", "s1");
        assert_eq!(gone_reply("tpl", "s1", &removal), None);
    }

    #[test]
    fn an_expiry_keeps_the_vm_when_a_saved_state_delete_or_the_listing_fails() {
        let mut store = Fake::with(&["a@s1.vars", "a@s2.vars"]);
        store.delete_fails = Some("a@s2.vars".into());
        let snapshots = vec!["s1".to_string(), "s2".to_string()];
        let removal = delete_all(&mut store, "a", &snapshots);
        let err = removal.require_complete("a").unwrap_err().to_string();
        assert!(err.contains("a@s2.vars"), "{err}");
        assert!(
            err.contains("VM 'a' is kept so the next sweep retries it"),
            "{err}"
        );

        let mut store = Fake::with(&["a@s1.vars"]);
        store.names_fail = true;
        let removal = delete_all(&mut store, "a", &["s1".to_string()]);
        let err = removal.require_complete("a").unwrap_err().to_string();
        assert!(err.contains("could not list the disk pool"), "{err}");
        assert!(err.contains("is kept"), "{err}");

        // Every copy gone, and the note for the reply.
        let mut store = Fake::with(&["a@s1.vars"]);
        let removal = delete_all(&mut store, "a", &["s1".to_string()]);
        let done = removal.require_complete("a").unwrap();
        assert_eq!(done.deleted, ["a@s1.vars"]);
    }

    #[test]
    fn only_the_configured_disk_pool_is_reached() {
        let source = include_str!("snapshot_state.rs");
        let (code, _) = source
            .split_once("#[cfg(test)]\nmod tests {")
            .expect("the tests module follows the code");
        // The pool comes from `disk_pool`, which looks `manage.disk_pool` up; no other lookup is in this file.
        for forbidden in [
            "StoragePool::lookup_by_name",
            "list_all_storage_pools",
            "lookup_by_path",
        ] {
            assert!(!code.contains(forbidden), "{forbidden}");
        }
        assert!(code.contains("disk_pool(conn"));
    }
}
