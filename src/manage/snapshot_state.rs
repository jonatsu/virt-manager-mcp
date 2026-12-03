//! The variables and TPM state that a snapshot of a shut-off VM saves, as the pool volumes `<vm>@<snapshot>.vars` and
//! `<vm>@<snapshot>.tpm` (`docs/plans/custom-templates-design.md`, "Snapshots").
//!
//! The sequence is apart from libvirt, behind `StateVolumes` and `SnapshotCalls`, so that a test can fail each step.
//! Every volume name comes from the VM and snapshot names through `volnames`, and a name is acted on only when
//! `volnames::copy_of` reads it back as a copy of that VM: no step matches by prefix. A VM named `tpl` owns no copy,
//! because `tpl@<name>.vars` is a template's volume. Only the volumes of `manage.disk_pool` are reached, through
//! `PoolVolumes`, which is built from the pool `disk_pool` returns.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, anyhow, bail};
use virt::connect::Connect;
use virt::error::ErrorNumber;
use virt::storage_pool::StoragePool;
use virt::storage_vol::StorageVol;

use super::{delete_by_handle, disk_pool, volume_listed};
use crate::hypervisor::Hypervisor;
use crate::image::{self, Format};
use crate::volnames::{self, CopyRole, StateKind};

/// The kinds of state a VM has, in the order the copies are made.
const KINDS: [StateKind; 2] = [StateKind::Vars, StateKind::Tpm];

/// The pool volumes the sequence reads and changes, by name.
pub(super) trait StateVolumes {
    /// Rescans the pool, so that files libvirt made outside the server's calls, such as `<vm>.vars` at the VM's first
    /// start, are listed.
    fn refresh(&mut self) -> Result<()>;
    /// Whether the pool holds a volume named `name`.
    fn exists(&mut self, name: &str) -> Result<bool>;
    /// Copies the volume `source` to the new volume `target`, raw, keeping the owner, and checks the copy. A failed
    /// copy leaves no `target` behind, and a `target` that exists already is never touched.
    fn copy(&mut self, source: &str, target: &str) -> Result<()>;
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

/// What `create` saved.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Saved {
    pub vars: bool,
    pub tpm: bool,
    /// A UEFI VM of a shut-off snapshot that has no `<vm>.vars` in the pool: its variables are not saved.
    pub no_variables: bool,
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
fn owns_no_copy(vm: &str) -> bool {
    vm == volnames::RESERVED_VM_NAME
}

/// The name of the volume that holds the VM's own state of `kind`.
fn own_name(vm: &str, kind: StateKind) -> String {
    match kind {
        StateKind::Vars => volnames::vars_name(vm),
        StateKind::Tpm => volnames::tpm_name(vm),
    }
}

/// The name of the copy of `kind` saved with `snapshot`.
fn copy_name(vm: &str, snapshot: &str, kind: StateKind) -> String {
    match kind {
        StateKind::Vars => volnames::snapshot_vars_name(vm, snapshot),
        StateKind::Tpm => volnames::snapshot_tpm_name(vm, snapshot),
    }
}

/// What a kind of state is called in a message.
fn what(kind: StateKind) -> &'static str {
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

/// Takes the snapshot of a shut-off VM and copies its variables and TPM state. `uefi` says that the definition has a
/// variables file. A failure deletes the snapshot and every copy this call made.
///
/// # Errors
///
/// Fails for a VM named `tpl`, when libvirt refuses the snapshot, and when a copy fails, naming what could not be
/// undone.
pub(super) fn create(
    calls: &mut impl SnapshotCalls,
    store: &mut impl StateVolumes,
    vm: &str,
    snapshot: &str,
    uefi: bool,
) -> Result<Saved> {
    check_vm(vm)?;
    calls.take()?;
    match save(store, vm, snapshot, uefi) {
        Ok(saved) => Ok(saved),
        Err(cause) => {
            let undone = match calls.remove() {
                Ok(()) => "the snapshot was deleted again".to_string(),
                Err(e) => format!(
                    "snapshot '{snapshot}' could not be deleted again ({e:#}) and stays without its state copies"
                ),
            };
            Err(anyhow!(
                "cannot save the state of snapshot '{snapshot}' of '{vm}': {cause:#}; {undone}"
            ))
        }
    }
}

/// Copies the VM's variables and TPM state, after a rescan of the pool. A failure deletes the copies it made.
fn save(store: &mut impl StateVolumes, vm: &str, snapshot: &str, uefi: bool) -> Result<Saved> {
    store
        .refresh()
        .context("cannot refresh the disk pool to find the VM's state files")?;
    let mut made = Vec::new();
    match copy_state(store, vm, snapshot, &mut made) {
        Ok(saved) => Ok(Saved {
            no_variables: uefi && !saved.vars,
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
                        .map(|e| format!("'{name}' stays in the disk pool ({e:#})"))
                })
                .collect();
            if stays.is_empty() {
                Err(cause)
            } else {
                Err(anyhow!("{cause:#}; {}", stays.join("; ")))
            }
        }
    }
}

/// Copies each state file that exists to its snapshot copy, and records each copy it made in `made`.
fn copy_state(
    store: &mut impl StateVolumes,
    vm: &str,
    snapshot: &str,
    made: &mut Vec<String>,
) -> Result<Saved> {
    let mut saved = Saved::default();
    for kind in KINDS {
        let source = own_name(vm, kind);
        if !store.exists(&source)? {
            continue;
        }
        let target = copy_name(vm, snapshot, kind);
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

/// Reads the permissions of the volume that `volume_xml` describes.
///
/// # Errors
///
/// Fails when the XML does not parse or has no owner, group and mode: a copy made without them would be owned by root,
/// and a TPM state file that the swtpm user cannot open keeps its VM from starting.
fn permissions_of(volume_xml: &str) -> Result<Permissions> {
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
        let pool = disk_pool(conn, &hv.config.manage)?;
        Ok(Self { hv, conn, pool })
    }

    fn lookup(&self, name: &str) -> std::result::Result<StorageVol, virt::error::Error> {
        StorageVol::lookup_by_name(&self.pool, name)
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

    fn copy(&mut self, source: &str, target: &str) -> Result<()> {
        let from = self
            .lookup(source)
            .map_err(|e| anyhow!("cannot find volume '{source}': {}", e.message()))?;
        let capacity = from
            .get_info()
            .map_err(|e| anyhow!("cannot read the size of '{source}': {}", e.message()))?
            .capacity;
        // The copy names the source's owner, group and mode, because a TPM state file that the swtpm user cannot open
        // keeps its VM from starting, and libvirt would otherwise give the copy to the server's own user.
        let permissions =
            permissions_of(&from.get_xml_desc(0).map_err(|e| {
                anyhow!("cannot read the permissions of '{source}': {}", e.message())
            })?)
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

    const UEFI: bool = true;

    fn make(store: &mut Fake, vm: &str, snapshot: &str, uefi: bool) -> (Snaps, Result<Saved>) {
        let mut snaps = Snaps::default();
        let result = create(&mut snaps, store, vm, snapshot, uefi);
        (snaps, result)
    }

    #[test]
    fn a_shut_off_uefi_vm_saves_its_variables_as_vm_at_snapshot() {
        let mut store = Fake::with(&["a.vars", "a.qcow2"]);
        let (snaps, saved) = make(&mut store, "a", "s1", UEFI);
        assert_eq!(
            saved.unwrap(),
            Saved {
                vars: true,
                tpm: false,
                no_variables: false
            }
        );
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
        let (_, saved) = make(&mut store, "a", "s1", UEFI);
        assert_eq!(
            saved.unwrap(),
            Saved {
                vars: true,
                tpm: true,
                no_variables: false
            }
        );
        assert_eq!(
            store.names_now(),
            ["a.tpm", "a.vars", "a@s1.tpm", "a@s1.vars"]
        );
        // A BIOS VM with a TPM saves the TPM state alone, and says nothing about variables.
        let mut store = Fake::with(&["a.tpm"]);
        let (_, saved) = make(&mut store, "a", "s1", false);
        assert_eq!(
            saved.unwrap(),
            Saved {
                vars: false,
                tpm: true,
                no_variables: false
            }
        );
        assert_eq!(store.names_now(), ["a.tpm", "a@s1.tpm"]);
    }

    #[test]
    fn a_failed_second_copy_deletes_the_snapshot_and_the_first_copy() {
        let mut store = Fake::with(&["a.vars", "a.tpm"]);
        store.copy_fails = Some("a@s1.tpm".into());
        let (snaps, saved) = make(&mut store, "a", "s1", UEFI);
        let err = format!("{:#}", saved.unwrap_err());
        assert!(err.contains("a@s1.tpm"), "{err}");
        assert!(
            snaps.taken && snaps.removed,
            "the snapshot is deleted again"
        );
        assert_eq!(store.names_now(), ["a.tpm", "a.vars"]);
    }

    #[test]
    fn a_copy_that_finds_its_target_never_deletes_the_volume_that_was_there() {
        // A copy left by an earlier crash, whose snapshot is gone.
        let mut store = Fake::with(&["a.vars", "a.tpm", "a@s1.tpm"]);
        let (snaps, saved) = make(&mut store, "a", "s1", UEFI);
        assert!(saved.is_err());
        assert!(snaps.removed);
        // The new vars copy goes, the old tpm copy stays.
        assert_eq!(store.names_now(), ["a.tpm", "a.vars", "a@s1.tpm"]);
        assert_eq!(store.volumes["a@s1.tpm"], "content of a@s1.tpm");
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
        let err = create(&mut snaps, &mut store, "a", "s1", UEFI).unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("a@s1.vars"), "{err}");
        assert!(err.contains("stays"), "{err}");
        assert!(err.contains("snapshot 's1'"), "{err}");
        assert!(!snaps.removed);
    }

    #[test]
    fn a_pool_that_cannot_be_rescanned_deletes_the_snapshot_and_copies_nothing() {
        let mut store = Fake::with(&["a.vars"]);
        store.refresh_fails = true;
        let (snaps, saved) = make(&mut store, "a", "s1", UEFI);
        assert!(format!("{:#}", saved.unwrap_err()).contains("busy"));
        assert!(snaps.removed);
        assert_eq!(store.names_now(), ["a.vars"]);
    }

    #[test]
    fn a_vm_without_vars_or_tpm_gets_no_copies_and_a_uefi_one_is_told_so() {
        let mut store = Fake::with(&["a.qcow2"]);
        let (snaps, saved) = make(&mut store, "a", "s1", UEFI);
        assert_eq!(
            saved.unwrap(),
            Saved {
                vars: false,
                tpm: false,
                no_variables: true
            }
        );
        assert!(snaps.taken && !snaps.removed);
        assert_eq!(store.names_now(), ["a.qcow2"]);

        let (snaps, saved) = make(&mut store, "a", "s2", false);
        assert_eq!(saved.unwrap(), Saved::default());
        assert!(snaps.taken);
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
    fn a_snapshot_that_libvirt_refuses_touches_no_volume() {
        let mut store = Fake::with(&["a.vars"]);
        let mut snaps = Snaps {
            take_fails: true,
            ..Snaps::default()
        };
        assert!(create(&mut snaps, &mut store, "a", "s1", UEFI).is_err());
        assert!(store.calls.is_empty());
        assert!(!snaps.removed);
    }

    #[test]
    fn a_vm_named_tpl_is_refused_before_anything_is_done() {
        let mut store = Fake::with(&["tpl.vars", "tpl@s1.vars"]);
        let (snaps, saved) = make(&mut store, "tpl", "s2", UEFI);
        let err = saved.unwrap_err().to_string();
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

    const TPM_VOLUME_XML: &str = "<volume type='file'><name>a.tpm</name><key>/p/a.tpm</key>\
        <capacity unit='bytes'>4096</capacity><allocation unit='bytes'>4096</allocation>\
        <target><path>/p/a.tpm</path><format type='raw'/>\
        <permissions><mode>0600</mode><owner>114</owner><group>117</group><label>x</label></permissions>\
        </target></volume>";

    #[test]
    fn a_copy_is_made_with_the_owner_group_and_mode_of_its_source() {
        let permissions = permissions_of(TPM_VOLUME_XML).unwrap();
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
            assert!(permissions_of(xml).is_err(), "{xml}");
        }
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
