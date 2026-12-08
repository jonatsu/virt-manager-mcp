//! The revert of a shut-off VM to a snapshot that saved variables or TPM state, with a journal
//! (`docs/plans/custom-templates-design.md`, "Snapshots").
//!
//! A revert writes the VM's own variables and TPM state over with the snapshot's copies, and the disk revert that
//! follows can fail, so each state file first gets a journal, `<vm>@@revert@<snapshot>.vars` or `.tpm`, that holds the
//! file as it was. A journal is a full copy that was read back before anything else changed, and no step overwrites
//! one. The journals go when the revert is whole, and come back into the state files when it fails or when a call with
//! `abandon` says so. While a journal exists, the funnel in `manage` refuses every call that changes the VM, which
//! names the snapshot, so a revert that was cut short at any step is found and finished or rolled back.
//!
//! The sequence runs apart from libvirt, behind `RevertIo`, so that a test can stop it before each step.
//!
//! The order of the steps is what keeps the VM's state. For each state file the VM uses:
//!
//! 1. The journals are written in the order of `KINDS`: variables, then TPM state. A journal that exists is kept, and
//!    one is written only while no journal of a later kind exists (see `needs_journal`).
//! 2. Each state file is replaced by the snapshot's copy. libvirt cannot clone onto an existing name, and an upload
//!    over a longer volume leaves the old tail behind (`docs/research/2026-11-24-custom-templates-build-probes.md`,
//!    probe 6), so the file is deleted and cloned again. The clone carries the owner.
//! 3. The disk is reverted. When that fails, or a copy in step 2 fails, the journals are copied back into the state
//!    files, and then deleted in the reverse order of `KINDS`.
//! 4. The journals are deleted in the order of `KINDS`.
//!
//! So a state file is never missing or changed while its journal is absent, except after step 3, when the revert has
//! happened already. A cut in step 1 leaves the journals of a prefix of `KINDS`, and so does a cut while the rollback
//! of step 3 deletes them. A cut in step 4 leaves those of a suffix, which is how a repeated call tells a finished
//! revert from the other two.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, anyhow, bail};

use virt::domain_snapshot::DomainSnapshot;

use super::snapshot_state::{
    Definition, KINDS, PoolVolumes, Source, StateVolumes, copy_name, own_name, owns_no_copy, what,
};
use crate::volnames::{self, CopyRole, StateKind};

/// The libvirt calls of a revert: the pool volumes, and the disk revert that comes between the copies.
pub(super) trait RevertIo: StateVolumes {
    /// Reverts the VM's disks to the snapshot, as libvirt does.
    fn revert_disk(&mut self) -> Result<()>;
}

/// A revert that was cut short: its journals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unfinished {
    /// The snapshot the revert was to.
    pub snapshot: String,
    /// The journal volumes, sorted.
    pub volumes: Vec<String>,
}

/// What a revert or an abandon did, for the reply.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Reverted {
    /// The state written back into the VM, with the volume it came from.
    pub restored: Vec<(StateKind, String)>,
    /// Each state the VM has that was not restored, with the cause.
    pub unrestored: Vec<String>,
}

impl Reverted {
    /// The text a reply adds, which starts with `; `, and is empty when there is nothing to say.
    pub(super) fn note(&self) -> String {
        let mut note = String::new();
        for (kind, from) in &self.restored {
            note.push_str(&format!("; restored its {} from {from}", what(*kind)));
        }
        for why in &self.unrestored {
            note.push_str(&format!("; {why}"));
        }
        note
    }
}

/// The name of the journal of `kind` for a revert of `vm` to `snapshot`.
fn journal_name(vm: &str, snapshot: &str, kind: StateKind) -> String {
    match kind {
        StateKind::Vars => volnames::journal_vars_name(vm, snapshot),
        StateKind::Tpm => volnames::journal_tpm_name(vm, snapshot),
    }
}

/// The name of the copy of `kind` that `snapshot` saved, when `copy_of` reads it back as that copy of `vm`. A snapshot
/// made outside the server may carry a name, such as one with an `@`, that would build another volume's name.
fn saved_copy_name(vm: &str, snapshot: &str, kind: StateKind) -> Option<String> {
    let name = copy_name(vm, snapshot, kind);
    volnames::copy_of(vm, &name)
        .is_some_and(|copy| {
            copy.role == CopyRole::Snapshot && copy.snapshot == snapshot && copy.kind == kind
        })
        .then_some(name)
}

/// The unfinished reverts of `vm` that the pool's `volumes` show, by snapshot, sorted.
pub(crate) fn unfinished(vm: &str, volumes: &[String]) -> Vec<Unfinished> {
    if owns_no_copy(vm) {
        return Vec::new();
    }
    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for volume in volumes {
        if let Some(copy) = volnames::copy_of(vm, volume)
            && copy.role == CopyRole::Journal
        {
            found.entry(copy.snapshot).or_default().push(volume.clone());
        }
    }
    found
        .into_iter()
        .map(|(snapshot, mut volumes)| {
            volumes.sort();
            Unfinished { snapshot, volumes }
        })
        .collect()
}

/// The refusal for a VM that has `unfinished` reverts, which names each snapshot and says how to go on.
pub(crate) fn refusal(vm: &str, unfinished: &[Unfinished]) -> String {
    let each: Vec<String> = unfinished
        .iter()
        .map(|u| {
            format!(
                "an unfinished revert to snapshot '{}' (journal {})",
                u.snapshot,
                u.volumes.join(", ")
            )
        })
        .collect();
    let first = unfinished.first().map_or("", |u| u.snapshot.as_str());
    format!(
        "VM '{vm}' has {}; snapshot_revert to '{first}' completes the revert after it checks that the journal is whole, \
         and refuses without changing anything when it is not; snapshot_revert to '{first}' with abandon: true copies \
         the journal back without that check, also once the snapshot is gone, so it is wrong for a journal that failed \
         its read-back and for one that a reset left behind; reset_vm and delete_vm delete the journal with the VM's \
         other volumes",
        each.join(" and ")
    )
}

/// Refuses what a revert of `vm` to `snapshot` may not do, before it changes anything: a journal of another snapshot,
/// a journal when the snapshot was taken while the VM ran, and a running VM whose snapshot has saved state or a
/// journal. `volumes` is the pool's listing, `active` whether the VM runs, and `activates` whether the revert leaves
/// it running or paused.
///
/// # Errors
///
/// Fails with each of those refusals.
pub(crate) fn check_revert(
    vm: &str,
    snapshot: &str,
    volumes: &[String],
    active: bool,
    activates: bool,
) -> Result<()> {
    let found = unfinished(vm, volumes);
    let others: Vec<Unfinished> = found
        .iter()
        .filter(|u| u.snapshot != snapshot)
        .cloned()
        .collect();
    if !others.is_empty() || (activates && !found.is_empty()) {
        let blocking = if others.is_empty() { &found } else { &others };
        bail!("{}", refusal(vm, blocking));
    }
    if active && !activates && !owns_no_copy(vm) {
        let held: Vec<String> = KINDS
            .into_iter()
            .filter_map(|kind| saved_copy_name(vm, snapshot, kind))
            .filter(|name| volumes.contains(name))
            .chain(found.iter().flat_map(|u| u.volumes.clone()))
            .collect();
        if !held.is_empty() {
            bail!(
                "VM '{vm}' is running, and snapshot '{snapshot}' has saved state ({}): libvirt stops the VM inside \
                 the revert, so the server has no step in which to copy it in; run stop_vm first, then revert again",
                held.join(", ")
            );
        }
    }
    Ok(())
}

/// A state file the revert replaces, with the volumes around it.
struct Item {
    kind: StateKind,
    /// The VM's own file.
    own: String,
    /// The snapshot's copy.
    copy: String,
    journal: String,
}

/// What a revert does for each state the VM keeps in the pool, and what it leaves.
struct Plan {
    items: Vec<Item>,
    unrestored: Vec<String>,
}

/// "were" or "was", for the noun of `kind` in a message.
fn verb(kind: StateKind) -> &'static str {
    match kind {
        StateKind::Vars => "were",
        StateKind::Tpm => "was",
    }
}

/// The definition's source of `kind`.
fn source_of(definition: &Definition, kind: StateKind) -> &Source {
    match kind {
        StateKind::Vars => &definition.vars,
        StateKind::Tpm => &definition.tpm,
    }
}

/// Decides which state files the revert replaces: those the definition keeps as the VM's pool volumes and for which the
/// snapshot saved a copy. A state of the VM that is not replaced is told in `unrestored`.
///
/// # Errors
///
/// Fails when a journal exists for a state that cannot go on with it: the definition no longer keeps the state in the
/// pool, or the snapshot's copy is gone.
fn plan(vm: &str, snapshot: &str, definition: &Definition, have: &BTreeSet<&str>) -> Result<Plan> {
    let mut plan = Plan {
        items: Vec::new(),
        unrestored: Vec::new(),
    };
    for kind in KINDS {
        let (own, journal) = (own_name(vm, kind), journal_name(vm, snapshot, kind));
        let noun = what(kind);
        let kept = have.contains(journal.as_str());
        match source_of(definition, kind) {
            Source::Absent => {
                if kept {
                    bail!(
                        "journal '{journal}' exists, but the VM has no {noun} any more; abandon cannot write it \
                         back either, and delete_vm deletes it"
                    );
                }
            }
            Source::Elsewhere(place) => {
                if kept {
                    bail!(
                        "journal '{journal}' exists, but the VM keeps its {noun} in {place}, not in '{own}'; \
                         neither a revert nor abandon writes it back, and delete_vm deletes it"
                    );
                }
                plan.unrestored.push(format!(
                    "the {noun} {} not restored, because the VM keeps them in {place}, not in the volume {own} of \
                     the disk pool",
                    verb(kind)
                ));
            }
            Source::Pool => match saved_copy_name(vm, snapshot, kind).filter(|c| have.contains(c.as_str())) {
                Some(copy) => plan.items.push(Item {
                    kind,
                    own,
                    copy,
                    journal,
                }),
                None if kept => bail!(
                    "journal '{journal}' exists, but snapshot '{snapshot}' has no saved {noun} any more; \
                     snapshot_revert with abandon: true rolls the revert back"
                ),
                None => plan.unrestored.push(format!(
                    "the {noun} {} not restored, because snapshot '{snapshot}' has no saved copy of {} ({})",
                    verb(kind),
                    if kind == StateKind::Vars { "them" } else { "it" },
                    copy_name(vm, snapshot, kind)
                )),
            },
        }
    }
    Ok(plan)
}

/// Replaces the volume `target` with a copy of `source`: libvirt clones onto no existing name, and an upload over a
/// longer volume leaves the old tail (probe 6), so `target` is deleted and cloned again. The clone has the owner of
/// `source`. `source` is checked before `target` is deleted, because a `source` that `copy` refuses, such as a journal
/// that no longer looks like a state file, would otherwise leave no state file at all.
fn replace(io: &mut impl StateVolumes, source: &str, target: &str) -> Result<()> {
    io.check_copyable(source)
        .with_context(|| format!("'{target}' is kept, because '{source}' cannot be copied"))?;
    io.delete(target)
        .with_context(|| format!("cannot delete '{target}' to replace it"))?;
    io.copy(source, target)
        .with_context(|| format!("cannot copy '{source}' to '{target}'"))
}

/// Whether the journal of `items[at]` is to be written: it does not exist, the state file does, and no journal of a
/// later kind exists. Journals are written and deleted in the order of `KINDS`, so one that is missing while a later one
/// exists was deleted already, after the state files had been replaced, and the file now holds the snapshot's state.
fn needs_journal(items: &[Item], at: usize, have: &BTreeSet<&str>) -> bool {
    let item = &items[at];
    have.contains(item.own.as_str())
        && !have.contains(item.journal.as_str())
        && !items[at + 1..]
            .iter()
            .any(|later| have.contains(later.journal.as_str()))
}

/// Writes the journal of `item` as a full copy of the state file and reads it back. A journal that fails the read-back
/// is deleted again.
///
/// # Errors
///
/// Fails when the copy fails, or the read-back finds it different or cannot read it.
fn write_journal(io: &mut impl StateVolumes, item: &Item) -> Result<()> {
    io.copy(&item.own, &item.journal).with_context(|| {
        format!(
            "cannot save the {} as '{}' before the revert",
            what(item.kind),
            item.journal
        )
    })?;
    let cause = match io.same(&item.own, &item.journal) {
        Ok(true) => return Ok(()),
        Ok(false) => anyhow!("it differs from '{}'", item.own),
        Err(e) => e,
    };
    let undone = match io.delete(&item.journal) {
        Ok(_) => "it was deleted".to_string(),
        Err(e) => format!(
            "it could not be deleted ({e:#}) and stays: do not roll back with it, and delete_vm deletes it"
        ),
    };
    Err(cause.context(format!(
        "the journal '{}' did not read back like the {} ({undone})",
        item.journal,
        what(item.kind)
    )))
}

/// Copies each journal of `kinds` that exists back into its state file, then deletes the journals in the reverse order of
/// `kinds`. The journals were written in the order of `kinds`, so a stop during the deletes leaves a prefix of them, as a
/// stop while writing them does, and a repeated revert reads the state as it reads that one (`needs_journal`).
///
/// # Errors
///
/// Fails at the first copy or delete that fails, with that journal still in the pool.
fn restore(
    io: &mut impl StateVolumes,
    vm: &str,
    snapshot: &str,
    kinds: &[StateKind],
) -> Result<Vec<(StateKind, String)>> {
    let names = io.names().context("cannot list the disk pool")?;
    let mut done = Vec::new();
    for &kind in kinds {
        let journal = journal_name(vm, snapshot, kind);
        if !names.contains(&journal) {
            continue;
        }
        replace(io, &journal, &own_name(vm, kind))?;
        done.push((kind, journal));
    }
    for (_, journal) in done.iter().rev() {
        io.delete(journal)
            .with_context(|| format!("cannot delete the journal '{journal}'"))?;
    }
    Ok(done)
}

/// What a rollback that failed left of the state files `items` name: each that is missing or holds the snapshot's
/// content, and the journals that stay. A lookup that fails is said so.
fn left_after_failed_rollback(io: &mut impl StateVolumes, items: &[Item]) -> String {
    let mut not_back = Vec::new();
    let mut stay = Vec::new();
    for item in items {
        let journal_stays = match io.exists(&item.journal) {
            Ok(stays) => stays,
            Err(e) => {
                not_back.push(format!(
                    "the journal '{}' could not be looked up ({e:#})",
                    item.journal
                ));
                continue;
            }
        };
        if journal_stays {
            stay.push(item.journal.as_str());
        }
        let own = match io.exists(&item.own) {
            Ok(true) => None,
            Ok(false) => Some("is missing".to_string()),
            Err(e) => Some(format!("could not be looked up ({e:#})")),
        };
        let state = match own {
            Some(state) => Some(state),
            None if !journal_stays => None,
            None => match (
                io.same(&item.own, &item.journal),
                io.same(&item.own, &item.copy),
            ) {
                (Ok(true), _) => None,
                (_, Ok(true)) => Some("holds the snapshot's content".to_string()),
                _ => Some("is in a state that could not be told".to_string()),
            },
        };
        if let Some(state) = state {
            not_back.push(format!("{} {state}", item.own));
        }
    }
    let back = if not_back.is_empty() {
        "every state file is back".to_string()
    } else {
        format!("not back: {}", not_back.join(", "))
    };
    let stays = if stay.is_empty() {
        "no journal stays".to_string()
    } else {
        format!("the journals that stay: {}", stay.join(", "))
    };
    format!("{back}; {stays}")
}

/// The error of a step after the journals were written: `cause`, with the journals copied back into the state files,
/// and what happened to them. With no journal in play it is `cause` alone.
fn rolled_back(
    io: &mut impl StateVolumes,
    vm: &str,
    snapshot: &str,
    plan: &Plan,
    cause: anyhow::Error,
) -> anyhow::Error {
    let kinds: Vec<StateKind> = plan.items.iter().map(|item| item.kind).collect();
    match restore(io, vm, snapshot, &kinds) {
        Ok(back) if back.is_empty() => cause,
        Ok(back) => anyhow!(
            "{cause:#}; the saved state was copied back from {} and the journal was deleted, so the VM's variables \
             and TPM state are as they were",
            back.iter()
                .map(|(_, journal)| journal.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Err(e) => {
            let left = left_after_failed_rollback(io, &plan.items);
            anyhow!(
                "{cause:#}; copying the journal back failed ({e:#}); {left}. The journal that stays refuses every \
                 change to the VM: snapshot_revert to '{snapshot}' completes the revert, and with abandon: true it \
                 tries the copy back again"
            )
        }
    }
}

/// Reverts the shut-off VM `vm` to `snapshot`: journals, the snapshot's state files, the disk, and the journals gone.
///
/// # Errors
///
/// Fails when the pool cannot be listed, when a journal of another snapshot exists, when a journal cannot be written
/// and read back (nothing else has changed then), and when a step after it fails, which copies the journals back and
/// says whether that worked.
pub(super) fn revert(
    io: &mut impl RevertIo,
    vm: &str,
    snapshot: &str,
    definition: &Definition,
) -> Result<Reverted> {
    if owns_no_copy(vm) {
        io.revert_disk()?;
        return Ok(Reverted::default());
    }
    // A VM that keeps no state in the pool needs neither the rescan, which finds the files libvirt made, nor a listing
    // that succeeds. It is still checked for journals when the pool can be listed.
    let names = if uses_pool(definition) {
        io.refresh()
            .context("cannot refresh the disk pool to find the VM's state files")?;
        io.names().context("cannot list the disk pool")?
    } else {
        io.names().unwrap_or_else(|e| {
            tracing::warn!("cannot list the disk pool to look for journals of '{vm}': {e:#}");
            Vec::new()
        })
    };
    let others: Vec<Unfinished> = unfinished(vm, &names)
        .into_iter()
        .filter(|u| u.snapshot != snapshot)
        .collect();
    if !others.is_empty() {
        bail!("{}", refusal(vm, &others));
    }
    let have: BTreeSet<&str> = names.iter().map(String::as_str).collect();
    let plan = plan(vm, snapshot, definition, &have)?;

    // A journal that exists is trusted only when it still matches the state file it protects: the file as it was
    // (the revert has not replaced it yet) or the snapshot's copy (it has). Anything else may be a journal that failed
    // its read-back, or a clone that was cut off, and writing it over the state file would lose the state.
    for item in &plan.items {
        if !have.contains(item.journal.as_str()) || !have.contains(item.own.as_str()) {
            continue;
        }
        let whole = io
            .same(&item.own, &item.journal)
            .and_then(|same| Ok(same || io.same(&item.own, &item.copy)?))
            .with_context(|| {
                format!(
                    "cannot compare the journal '{}' with '{}'; nothing was changed",
                    item.journal, item.own
                )
            })?;
        if !whole {
            bail!(
                "journal '{}' matches neither the {} '{}' nor the snapshot's copy '{}', so it is not used and nothing was \
                 changed. Either the journal is damaged, or '{}' changed after the journal was written, for example \
                 because the VM ran outside the server. snapshot_revert to '{snapshot}' with abandon: true writes the \
                 journal back over '{}' without a check, which is right only if the journal is whole; delete_vm deletes \
                 the journal with the VM and all its other volumes",
                item.journal,
                what(item.kind),
                item.own,
                item.copy,
                item.own,
                item.own
            );
        }
    }

    // The journals. A failure here has changed nothing else, so it deletes the journals this call wrote.
    let mut made: Vec<&str> = Vec::new();
    for at in 0..plan.items.len() {
        if !needs_journal(&plan.items, at, &have) {
            continue;
        }
        let item = &plan.items[at];
        if let Err(cause) = write_journal(io, item) {
            let stays: String = made
                .iter()
                .rev()
                .filter_map(|journal| {
                    io.delete(journal)
                        .err()
                        .map(|e| format!("; '{journal}' stays in the disk pool ({e:#})"))
                })
                .collect();
            return Err(cause.context(format!(
                "cannot revert '{vm}' to '{snapshot}'; its state is as it was{stays}"
            )));
        }
        made.push(&item.journal);
    }

    // The snapshot's state files, then the disk. A failure copies the journals back.
    for item in &plan.items {
        if let Err(cause) = replace(io, &item.copy, &item.own) {
            return Err(rolled_back(io, vm, snapshot, &plan, cause));
        }
    }
    if let Err(cause) = io.revert_disk() {
        return Err(rolled_back(io, vm, snapshot, &plan, cause));
    }

    for item in &plan.items {
        io.delete(&item.journal).map_err(|e| {
            anyhow!(
                "reverted '{vm}' to '{snapshot}', but cannot delete the journal '{}' ({e:#}); it stays and refuses \
                 every change to the VM until snapshot_revert to '{snapshot}' runs again",
                item.journal
            )
        })?;
    }
    Ok(Reverted {
        restored: plan
            .items
            .into_iter()
            .map(|item| (item.kind, item.copy))
            .collect(),
        unrestored: plan.unrestored,
    })
}

/// Rolls back the unfinished revert of `vm` to `snapshot`: copies each journal back into its state file and deletes it.
/// It reads no copy of the snapshot, so it works when the snapshot is gone, and it leaves the disk as it is.
///
/// # Errors
///
/// Fails when the VM has no journal for `snapshot`, when a journal belongs to a state the definition does not keep in
/// the pool (nothing has changed then), and when a copy or delete fails, which leaves the journal.
pub(super) fn abandon(
    io: &mut impl StateVolumes,
    vm: &str,
    snapshot: &str,
    definition: &Definition,
) -> Result<Reverted> {
    let names = io.names().context("cannot list the disk pool")?;
    let found = unfinished(vm, &names);
    if !found.iter().any(|u| u.snapshot == snapshot) {
        let elsewhere = if found.is_empty() {
            String::new()
        } else {
            format!("; {}", refusal(vm, &found))
        };
        bail!("VM '{vm}' has no unfinished revert to snapshot '{snapshot}'{elsewhere}");
    }
    let mut kinds = Vec::new();
    for kind in KINDS {
        let journal = journal_name(vm, snapshot, kind);
        if !names.contains(&journal) {
            continue;
        }
        match source_of(definition, kind) {
            Source::Pool => kinds.push(kind),
            Source::Absent => bail!(
                "journal '{journal}' belongs to a {} that the VM does not have; nothing was written back, and \
                 delete_vm deletes it",
                what(kind)
            ),
            Source::Elsewhere(place) => bail!(
                "journal '{journal}' belongs to {} that the VM keeps in {place}, not in the disk pool; nothing was \
                 written back, and delete_vm deletes it",
                what(kind)
            ),
        }
    }
    let restored = restore(io, vm, snapshot, &kinds)?;
    // A state the VM keeps in the pool and that has no journal is not written back, and the reply says what it holds:
    // the snapshot's copy when the revert had replaced it already, as when its journal was deleted in the last step.
    let mut unrestored = Vec::new();
    for kind in KINDS {
        let own = own_name(vm, kind);
        if *source_of(definition, kind) != Source::Pool
            || restored.iter().any(|(restored, _)| *restored == kind)
        {
            continue;
        }
        let snapshots = saved_copy_name(vm, snapshot, kind);
        let holds_copy = match snapshots {
            Some(copy) if names.contains(&copy) => io.same(&own, &copy).unwrap_or(false),
            _ => false,
        };
        let left = if holds_copy {
            "left as the snapshot's"
        } else {
            "left as it is"
        };
        unrestored.push(format!("{}: no journal, {left}", what(kind)));
    }
    Ok(Reverted {
        restored,
        unrestored,
    })
}

/// Whether the definition keeps a state file as one of the VM's pool volumes, which a revert then journals.
pub(super) fn uses_pool(definition: &Definition) -> bool {
    KINDS
        .into_iter()
        .any(|kind| *source_of(definition, kind) == Source::Pool)
}

/// Whether the definition, read without the pool's directory, has any variables or TPM state, so that a revert needs
/// the pool to tell where it is.
pub(super) fn keeps_state(definition: &Definition) -> bool {
    KINDS
        .into_iter()
        .any(|kind| *source_of(definition, kind) != Source::Absent)
}

/// The libvirt calls of a revert on a real VM: the disk pool, and the snapshot's disk revert.
pub(super) struct LibvirtRevertIo<'a> {
    pool: PoolVolumes<'a>,
    snap: &'a DomainSnapshot,
    snapshot: &'a str,
}

impl<'a> LibvirtRevertIo<'a> {
    /// The calls of a revert to `snap`, which is named `snapshot`, with state files in `pool`.
    pub(super) fn new(pool: PoolVolumes<'a>, snap: &'a DomainSnapshot, snapshot: &'a str) -> Self {
        Self {
            pool,
            snap,
            snapshot,
        }
    }
}

impl StateVolumes for LibvirtRevertIo<'_> {
    fn refresh(&mut self) -> Result<()> {
        self.pool.refresh()
    }

    fn exists(&mut self, name: &str) -> Result<bool> {
        self.pool.exists(name)
    }

    fn check_copyable(&mut self, source: &str) -> Result<()> {
        self.pool.check_copyable(source)
    }

    fn copy(&mut self, source: &str, target: &str) -> Result<()> {
        self.pool.copy(source, target)
    }

    fn same(&mut self, first: &str, second: &str) -> Result<bool> {
        self.pool.same(first, second)
    }

    fn delete(&mut self, name: &str) -> Result<bool> {
        self.pool.delete(name)
    }

    fn names(&mut self) -> Result<Vec<String>> {
        self.pool.names()
    }
}

impl RevertIo for LibvirtRevertIo<'_> {
    fn revert_disk(&mut self) -> Result<()> {
        let snapshot = self.snapshot;
        self.snap
            .revert(0)
            .map_err(|e| anyhow!("cannot revert to '{snapshot}': {}", e.message()))
    }
}

#[cfg(test)]
mod tests {
    use super::super::snapshot_state::definition;
    use super::*;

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

    /// A pool and a disk as maps, recording what changes. It can be killed before any change: from then on every call
    /// fails and nothing changes, which is a process that died between two steps.
    #[derive(Clone)]
    struct World {
        volumes: BTreeMap<String, String>,
        /// What the VM's disk holds: "old" until the revert, then "reverted".
        disk: &'static str,
        /// The changes made so far: copies, deletes and the disk revert.
        log: Vec<String>,
        /// The change with this index never happens, and the process is dead.
        kill_at: Option<usize>,
        dead: bool,
        refresh_fails: bool,
        /// Listing the pool fails.
        names_fail: bool,
        /// Every copy out of a journal fails, as the copy back of a rollback.
        copy_from_journal_fails: bool,
        /// The read-back of a journal finds the copy wrong.
        same_fails: bool,
        /// These volumes fail the check of a copy's source, as a journal that the guest or a crash damaged would.
        bad_sources: Vec<String>,
        disk_fails: bool,
        /// A copy into this volume fails, once or always.
        copy_into_fails: Option<(String, bool)>,
        /// The volumes as the disk revert found them.
        at_disk: Option<BTreeMap<String, String>>,
    }

    impl World {
        /// VM `a`, whose state files of `kinds` hold "orig-<kind>" and whose snapshot `s1` saved "snap-<kind>", with
        /// other volumes that no step may touch.
        fn new(kinds: &[StateKind]) -> Self {
            let mut volumes: BTreeMap<String, String> = [
                "a.qcow2",
                "ab.vars",
                "ab@s1.vars",
                "ab@@revert@s1.vars",
                "tpl@s1.vars",
            ]
            .map(|n| (n.to_string(), format!("other {n}")))
            .into();
            for &kind in kinds {
                volumes.insert(own_name("a", kind), orig(kind));
                volumes.insert(copy_name("a", "s1", kind), snap(kind));
            }
            Self {
                volumes,
                disk: "old",
                log: Vec::new(),
                kill_at: None,
                dead: false,
                refresh_fails: false,
                names_fail: false,
                copy_from_journal_fails: false,
                same_fails: false,
                bad_sources: Vec::new(),
                disk_fails: false,
                copy_into_fails: None,
                at_disk: None,
            }
        }

        /// The same pool and disk after a restart: alive, with a fresh log.
        fn revived(&self) -> Self {
            Self {
                kill_at: None,
                dead: false,
                log: Vec::new(),
                at_disk: None,
                disk_fails: false,
                copy_into_fails: None,
                same_fails: false,
                refresh_fails: false,
                names_fail: false,
                copy_from_journal_fails: false,
                ..self.clone()
            }
        }

        /// Counts a change, or dies before it.
        fn change(&mut self, what: String) -> Result<()> {
            if self.dead {
                bail!("the process is dead");
            }
            if self.kill_at == Some(self.log.len()) {
                self.dead = true;
                bail!("the process was killed before: {what}");
            }
            self.log.push(what);
            Ok(())
        }

        fn alive(&self) -> Result<()> {
            if self.dead {
                bail!("the process is dead");
            }
            Ok(())
        }

        fn get(&self, name: &str) -> Option<&str> {
            self.volumes.get(name).map(String::as_str)
        }

        fn journals(&self) -> Vec<&str> {
            self.volumes
                .keys()
                .filter(|n| n.starts_with("a@@revert@"))
                .map(String::as_str)
                .collect()
        }

        fn names(&self) -> Vec<String> {
            self.volumes.keys().cloned().collect()
        }
    }

    fn orig(kind: StateKind) -> String {
        format!("orig-{}", what(kind))
    }

    fn snap(kind: StateKind) -> String {
        format!("snap-{}", what(kind))
    }

    fn journal(kind: StateKind) -> String {
        match kind {
            StateKind::Vars => volnames::journal_vars_name("a", "s1"),
            StateKind::Tpm => volnames::journal_tpm_name("a", "s1"),
        }
    }

    impl StateVolumes for World {
        fn refresh(&mut self) -> Result<()> {
            self.alive()?;
            if self.refresh_fails {
                bail!("the pool is busy");
            }
            Ok(())
        }

        fn exists(&mut self, name: &str) -> Result<bool> {
            self.alive()?;
            Ok(self.volumes.contains_key(name))
        }

        fn check_copyable(&mut self, source: &str) -> Result<()> {
            self.alive()?;
            if self.bad_sources.iter().any(|bad| bad == source) {
                bail!("the first bytes of '{source}' look like a disk image");
            }
            Ok(())
        }

        fn copy(&mut self, source: &str, target: &str) -> Result<()> {
            if self.bad_sources.iter().any(|bad| bad == source) {
                self.alive()?;
                bail!("copy refused the source '{source}'");
            }
            if let Some((into, always)) = self.copy_into_fails.clone()
                && into == target
            {
                if !always {
                    self.copy_into_fails = None;
                }
                self.alive()?;
                bail!("libvirt cannot copy into '{target}'");
            }
            if self.copy_from_journal_fails && source.contains("@@revert@") {
                self.alive()?;
                bail!("libvirt cannot copy out of '{source}'");
            }
            self.change(format!("copy {source} {target}"))?;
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
            self.alive()?;
            Ok(!self.same_fails && self.volumes.get(first) == self.volumes.get(second))
        }

        fn delete(&mut self, name: &str) -> Result<bool> {
            self.change(format!("delete {name}"))?;
            Ok(self.volumes.remove(name).is_some())
        }

        fn names(&mut self) -> Result<Vec<String>> {
            self.alive()?;
            if self.names_fail {
                bail!("the pool cannot be listed");
            }
            Ok(World::names(self))
        }
    }

    impl RevertIo for World {
        fn revert_disk(&mut self) -> Result<()> {
            self.change("revert disk".into())?;
            self.at_disk = Some(self.volumes.clone());
            if self.disk_fails {
                bail!("libvirt cannot revert the disk");
            }
            self.disk = "reverted";
            Ok(())
        }
    }

    fn kinds_of(definition: &Definition) -> Vec<StateKind> {
        let mut kinds = Vec::new();
        if definition.vars == Source::Pool {
            kinds.push(StateKind::Vars);
        }
        if definition.tpm == Source::Pool {
            kinds.push(StateKind::Tpm);
        }
        kinds
    }

    /// What a whole revert of `kinds` changes, in order: the journals, the state files, the disk, the journals gone.
    fn whole_sequence(kinds: &[StateKind]) -> Vec<String> {
        let mut log = Vec::new();
        for &k in kinds {
            log.push(format!("copy {} {}", own_name("a", k), journal(k)));
        }
        for &k in kinds {
            log.push(format!("delete {}", own_name("a", k)));
            log.push(format!(
                "copy {} {}",
                copy_name("a", "s1", k),
                own_name("a", k)
            ));
        }
        log.push("revert disk".into());
        for &k in kinds {
            log.push(format!("delete {}", journal(k)));
        }
        log
    }

    fn complete(world: &World, kinds: &[StateKind]) {
        for &k in kinds {
            assert_eq!(world.get(&own_name("a", k)), Some(snap(k).as_str()));
            assert_eq!(world.get(&journal(k)), None, "the journal is deleted");
        }
        assert_eq!(world.disk, "reverted");
        assert!(world.journals().is_empty(), "{:?}", world.journals());
        // The volumes of other VMs and of templates are as they were.
        let other = World::new(kinds);
        for name in [
            "a.qcow2",
            "ab.vars",
            "ab@s1.vars",
            "ab@@revert@s1.vars",
            "tpl@s1.vars",
        ] {
            assert_eq!(world.get(name), other.get(name), "{name}");
        }
    }

    #[test]
    fn a_revert_writes_the_journal_then_the_snapshots_state_then_reverts_the_disk_then_deletes_the_journal()
     {
        for definition in [&VARS, &BOTH, &TPM_ONLY] {
            let kinds = kinds_of(definition);
            let mut world = World::new(&kinds);
            let done = revert(&mut world, "a", "s1", definition).unwrap();
            assert_eq!(world.log, whole_sequence(&kinds));
            complete(&world, &kinds);
            assert_eq!(done.restored.len(), kinds.len(), "{done:?}");
            assert!(done.unrestored.is_empty(), "{done:?}");
            // The journal held the state as it was when the disk was reverted.
            let at_disk = world.at_disk.as_ref().unwrap();
            for &k in &kinds {
                assert_eq!(at_disk.get(&journal(k)), Some(&orig(k)));
                assert_eq!(at_disk.get(&own_name("a", k)), Some(&snap(k)));
            }
            // The journal was read back after it was written, before the first state file changed.
        }
    }

    /// No state file is lost: one that differs from the original, or is missing, has its journal, unless the disk was
    /// reverted already and the journals were being deleted. A journal holds the state as it was.
    fn assert_nothing_lost(world: &World, kinds: &[StateKind], label: &str) {
        for &k in kinds {
            let own = world.get(&own_name("a", k));
            let kept = world.get(&journal(k));
            if own != Some(orig(k).as_str()) {
                assert!(
                    kept == Some(orig(k).as_str()) || world.disk == "reverted",
                    "{label}: {k:?} has no journal"
                );
            }
            if let Some(kept) = kept {
                assert_eq!(
                    kept,
                    orig(k),
                    "{label}: the journal holds the state as it was"
                );
            }
        }
    }

    /// What must hold of the pool and the disk after the process died: `after` is the world as the restart finds it.
    /// `pristine` says nothing changed before the stop.
    fn after_a_stop(
        after: &World,
        kinds: &[StateKind],
        definition: &Definition,
        label: &str,
        pristine: bool,
    ) {
        assert_nothing_lost(after, kinds, label);

        // The next call that changes the VM refuses, naming the snapshot, once anything has been written.
        let found = unfinished("a", &after.names());
        if pristine {
            assert!(found.is_empty(), "{label}");
        } else {
            assert_eq!(found.len(), 1, "{label}: {found:?}");
            assert_eq!(found[0].snapshot, "s1");
            let text = refusal("a", &found);
            assert!(text.contains("'s1'") && text.contains("abandon"), "{text}");
        }

        // A repeated revert that stops before each of its own changes loses nothing either, and the one after it
        // completes: the journals written by the first attempt are never replaced by later state.
        let repeated = {
            let mut probe = after.revived();
            let _ = revert(&mut probe, "a", "s1", definition);
            probe.log.len()
        };
        for second in 0..repeated {
            let mut again = after.revived();
            again.kill_at = Some(second);
            revert(&mut again, "a", "s1", definition).unwrap_err();
            let label = format!("{label}, then before change {second} of the repeat");
            assert_nothing_lost(&again.revived(), kinds, &label);
            let mut third = again.revived();
            revert(&mut third, "a", "s1", definition)
                .unwrap_or_else(|e| panic!("{label}: third revert: {e:#}"));
            complete(&third, kinds);
        }

        // A repeated revert completes.
        let mut again = after.revived();
        revert(&mut again, "a", "s1", definition)
            .unwrap_or_else(|e| panic!("{label}: repeated revert: {e:#}"));
        complete(&again, kinds);

        // Abandon puts back what each journal holds, also when the snapshot is gone, and leaves the disk alone.
        for snapshot_gone in [false, true] {
            let mut undone = after.revived();
            if snapshot_gone {
                for &k in kinds {
                    undone.volumes.remove(&copy_name("a", "s1", k));
                }
            }
            let result = abandon(&mut undone, "a", "s1", definition);
            if pristine {
                result.unwrap_err();
                continue;
            }
            let done = result.unwrap_or_else(|e| panic!("{label}: abandon: {e:#}"));
            for &k in kinds {
                let had_journal = after.get(&journal(k)).is_some();
                let expected = if had_journal {
                    orig(k)
                } else {
                    after.get(&own_name("a", k)).unwrap().to_string()
                };
                assert_eq!(
                    undone.get(&own_name("a", k)),
                    Some(expected.as_str()),
                    "{label}"
                );
                // The reply names each state that had no journal, so that nothing is taken for restored.
                let said = done.note().contains(&format!("{}: no journal", what(k)));
                assert_eq!(said, !had_journal, "{label}: {}", done.note());
                // It says the file holds the snapshot's content only when it does, and the copy is there to show it.
                let holds_copy = after.get(&own_name("a", k)) == Some(snap(k).as_str());
                let says_copy = done
                    .note()
                    .contains(&format!("{}: no journal, left as the snapshot's", what(k)));
                assert_eq!(
                    says_copy,
                    !had_journal && holds_copy && !snapshot_gone,
                    "{label}: {}",
                    done.note()
                );
            }
            assert!(undone.journals().is_empty(), "{label}");
            assert_eq!(
                undone.disk, after.disk,
                "{label}: abandon does not touch the disk"
            );
        }
    }

    /// The step table: the revert stops before each of its changes, and the state is checked each time.
    fn stops_before_each_step(definition: &Definition) {
        let kinds = kinds_of(definition);
        let total = whole_sequence(&kinds).len();
        for step in 0..total {
            let mut world = World::new(&kinds);
            world.kill_at = Some(step);
            revert(&mut world, "a", "s1", definition).unwrap_err();
            assert_eq!(world.log.len(), step, "stopped before change {step}");
            let label = format!("stopped before change {step} of {total}: {:?}", world.log);
            after_a_stop(&world.revived(), &kinds, definition, &label, step == 0);
        }
    }

    /// The rollback table: the disk revert fails, so the journals are copied back, and the process stops before each
    /// change of that rollback.
    fn stops_during_a_rollback(definition: &Definition) {
        let kinds = kinds_of(definition);
        let first = whole_sequence(&kinds)
            .iter()
            .position(|c| c == "revert disk")
            .unwrap()
            + 1;
        let mut probe = World::new(&kinds);
        probe.disk_fails = true;
        revert(&mut probe, "a", "s1", definition).unwrap_err();
        let total = probe.log.len();
        assert!(total > first, "{:?}", probe.log);
        for step in first..total {
            let mut world = World::new(&kinds);
            world.disk_fails = true;
            world.kill_at = Some(step);
            revert(&mut world, "a", "s1", definition).unwrap_err();
            let label = format!(
                "rollback stopped before change {step} of {total}: {:?}",
                world.log
            );
            after_a_stop(&world.revived(), &kinds, definition, &label, false);
        }
    }

    #[test]
    fn a_rollback_stopped_before_each_change_loses_nothing_for_variables_alone() {
        stops_during_a_rollback(&VARS);
    }

    #[test]
    fn a_rollback_stopped_before_each_change_loses_nothing_for_variables_and_tpm_state() {
        stops_during_a_rollback(&BOTH);
    }

    #[test]
    fn a_rollback_stopped_before_each_change_loses_nothing_for_tpm_state_alone() {
        stops_during_a_rollback(&TPM_ONLY);
    }

    #[test]
    fn a_revert_stopped_before_each_step_loses_nothing_for_variables_alone() {
        stops_before_each_step(&VARS);
    }

    #[test]
    fn a_revert_stopped_before_each_step_loses_nothing_for_variables_and_tpm_state() {
        stops_before_each_step(&BOTH);
    }

    #[test]
    fn a_revert_stopped_before_each_step_loses_nothing_for_tpm_state_alone() {
        stops_before_each_step(&TPM_ONLY);
    }

    #[test]
    fn a_journal_that_fails_its_read_back_is_deleted_and_nothing_else_changes() {
        let mut world = World::new(&kinds_of(&BOTH));
        let before = world.volumes.clone();
        world.same_fails = true;
        let err = format!("{:#}", revert(&mut world, "a", "s1", &BOTH).unwrap_err());
        assert!(
            err.contains("a@@revert@s1.vars") && err.contains("read back"),
            "{err}"
        );
        assert_eq!(
            world.volumes, before,
            "no journal stays and no state file changed"
        );
        assert_eq!(world.disk, "old");
        assert_eq!(
            world.log,
            ["copy a.vars a@@revert@s1.vars", "delete a@@revert@s1.vars"]
        );
    }

    #[test]
    fn a_failed_second_journal_deletes_the_first_before_anything_changes() {
        let mut world = World::new(&kinds_of(&BOTH));
        let before = world.volumes.clone();
        world.copy_into_fails = Some(("a@@revert@s1.tpm".into(), true));
        let err = format!("{:#}", revert(&mut world, "a", "s1", &BOTH).unwrap_err());
        assert!(err.contains("a@@revert@s1.tpm"), "{err}");
        assert_eq!(world.volumes, before);
        assert_eq!(world.disk, "old");
    }

    #[test]
    fn a_journal_that_matches_neither_the_state_file_nor_the_snapshots_copy_is_refused_and_changes_nothing()
     {
        // A bad journal that a failed read-back could not delete, or a clone that a crash cut off.
        for definition in [&VARS, &BOTH] {
            let kinds = kinds_of(definition);
            let mut world = World::new(&kinds);
            world
                .volumes
                .insert(journal(StateKind::Vars), "half a journal".into());
            let before = world.volumes.clone();
            let err = format!(
                "{:#}",
                revert(&mut world, "a", "s1", definition).unwrap_err()
            );
            assert!(err.contains("a@@revert@s1.vars"), "{err}");
            assert!(
                err.contains("abandon: true") && err.contains("neither"),
                "{err}"
            );
            // The state file may have changed since the journal was written, and the exits are named.
            assert!(err.contains("ran outside the server"), "{err}");
            assert!(
                err.contains("without a check") && err.contains("delete_vm"),
                "{err}"
            );
            assert_eq!(world.volumes, before);
            assert!(world.log.is_empty(), "{:?}", world.log);
            assert_eq!(world.disk, "old");
        }
        // The same holds for the TPM journal when the variables have none.
        let mut world = World::new(&kinds_of(&BOTH));
        world
            .volumes
            .insert(journal(StateKind::Tpm), "half a journal".into());
        let before = world.volumes.clone();
        let err = format!("{:#}", revert(&mut world, "a", "s1", &BOTH).unwrap_err());
        assert!(err.contains("a@@revert@s1.tpm"), "{err}");
        assert_eq!(world.volumes, before);
        assert!(world.log.is_empty());
    }

    #[test]
    fn a_journal_equal_to_the_state_file_or_to_the_copy_that_replaced_it_is_accepted() {
        // Not yet replaced: the state file equals its journal. Already replaced: it equals the snapshot's copy.
        let mut world = World::new(&kinds_of(&VARS));
        world
            .volumes
            .insert(journal(StateKind::Vars), orig(StateKind::Vars));
        revert(&mut world, "a", "s1", &VARS).unwrap();
        complete(&world, &kinds_of(&VARS));
        let mut world = World::new(&kinds_of(&VARS));
        world
            .volumes
            .insert(journal(StateKind::Vars), orig(StateKind::Vars));
        world.volumes.insert("a.vars".into(), snap(StateKind::Vars));
        revert(&mut world, "a", "s1", &VARS).unwrap();
        complete(&world, &kinds_of(&VARS));
        // A state file that is missing, as after a cut between its delete and its clone, has nothing to compare.
        let mut world = World::new(&kinds_of(&VARS));
        world
            .volumes
            .insert(journal(StateKind::Vars), orig(StateKind::Vars));
        world.volumes.remove("a.vars");
        revert(&mut world, "a", "s1", &VARS).unwrap();
        complete(&world, &kinds_of(&VARS));
    }

    #[test]
    fn the_refusal_for_a_journal_says_what_each_exit_does_and_that_a_reset_clears_it() {
        let found = unfinished("a", &["a@@revert@s1.vars".into()]);
        let text = refusal("a", &found);
        // A revert to the snapshot checks the journal and refuses a damaged one without changing anything.
        assert!(
            text.contains("checks that the journal is whole") && text.contains("refuses"),
            "{text}"
        );
        // Abandon writes the journal back without that check, so it is wrong for a damaged journal, and for one that a
        // reset left behind, whose state is from before the reset.
        assert!(
            text.contains("abandon: true") && text.contains("without that check"),
            "{text}"
        );
        assert!(
            text.contains("read-back") && text.contains("reset_vm") && text.contains("delete_vm"),
            "{text}"
        );
        assert!(!text.contains("neither is safe"), "{text}");
    }

    #[test]
    fn a_rollback_that_cannot_finish_lists_each_state_file_that_is_missing_or_holds_the_snapshots_content()
     {
        let mut world = World::new(&kinds_of(&BOTH));
        world.disk_fails = true;
        world.copy_from_journal_fails = true;
        let err = format!("{:#}", revert(&mut world, "a", "s1", &BOTH).unwrap_err());
        // The variables were deleted and could not be copied back; the TPM state still holds the snapshot's copy.
        assert!(err.contains("a.vars is missing"), "{err}");
        assert!(err.contains("a.tpm holds the snapshot's content"), "{err}");
        assert!(
            err.contains("a@@revert@s1.vars") && err.contains("a@@revert@s1.tpm"),
            "{err}"
        );
        assert_eq!(world.get("a@@revert@s1.vars"), Some("orig-variables"));
        assert_eq!(world.get("a@@revert@s1.tpm"), Some("orig-TPM state"));
    }

    #[test]
    fn abandon_names_each_state_whose_journal_is_gone() {
        // The deletes of a whole revert are half done: the variables' journal is gone, the TPM state's stays.
        let mut world = World::new(&kinds_of(&BOTH));
        world.disk = "reverted";
        for k in KINDS {
            world.volumes.insert(own_name("a", k), snap(k));
        }
        world
            .volumes
            .insert(journal(StateKind::Tpm), orig(StateKind::Tpm));
        let done = abandon(&mut world, "a", "s1", &BOTH).unwrap();
        assert_eq!(world.get("a.tpm"), Some("orig-TPM state"));
        assert_eq!(world.get("a.vars"), Some("snap-variables"));
        assert!(
            done.note()
                .contains("; variables: no journal, left as the snapshot's"),
            "{}",
            done.note()
        );
        assert!(
            !done.note().contains("TPM state: no journal"),
            "{}",
            done.note()
        );
    }

    #[test]
    fn a_revert_of_a_vm_with_no_state_in_the_pool_needs_neither_the_rescan_nor_the_listing() {
        let outside = Definition {
            vars: Source::Elsewhere("/var/lib/libvirt/qemu/nvram/a_VARS.fd".into()),
            tpm: Source::Absent,
        };
        for definition in [&NEITHER, &outside] {
            let mut world = World::new(&kinds_of(&BOTH));
            world.refresh_fails = true;
            world.names_fail = true;
            revert(&mut world, "a", "s1", definition).unwrap();
            assert_eq!(world.log, ["revert disk"]);
        }
        // A readable pool is still listed for journals, and one of another snapshot refuses.
        let mut world = World::new(&[]);
        world.refresh_fails = true;
        world.volumes.insert("a@@revert@s2.vars".into(), "j".into());
        let err = format!("{:#}", revert(&mut world, "a", "s1", &NEITHER).unwrap_err());
        assert!(err.contains("'s2'"), "{err}");
        assert!(world.log.is_empty());
        // The rescan is skipped, so a refused rescan does not matter.
        let mut world = World::new(&[]);
        world.refresh_fails = true;
        revert(&mut world, "a", "s1", &NEITHER).unwrap();
    }

    #[test]
    fn only_a_definition_with_a_pool_volume_needs_the_pool_state() {
        assert!(uses_pool(&VARS) && uses_pool(&BOTH) && uses_pool(&TPM_ONLY));
        assert!(!uses_pool(&NEITHER));
        assert!(!uses_pool(&Definition {
            vars: Source::Elsewhere("x".into()),
            tpm: Source::Elsewhere("y".into()),
        }));
        // Read without a pool directory, a BIOS VM has no state at all, and a UEFI VM has state somewhere.
        let bios = "<domain><os><type>hvm</type></os><devices/></domain>";
        let uefi = "<domain><os firmware='efi'><type>hvm</type></os><devices/></domain>";
        assert!(!keeps_state(&definition(bios, None, "a").unwrap()));
        assert!(keeps_state(&definition(uefi, None, "a").unwrap()));
    }

    #[test]
    fn a_journal_that_exists_is_never_overwritten() {
        let mut world = World::new(&kinds_of(&VARS));
        world
            .volumes
            .insert(journal(StateKind::Vars), orig(StateKind::Vars));
        revert(&mut world, "a", "s1", &VARS).unwrap();
        assert!(
            !world
                .log
                .iter()
                .any(|c| c.ends_with(&journal(StateKind::Vars)) && c.starts_with("copy")),
            "{:?}",
            world.log
        );
        let at_disk = world.at_disk.as_ref().unwrap();
        assert_eq!(
            at_disk.get(&journal(StateKind::Vars)),
            Some(&orig(StateKind::Vars))
        );
        complete(&world, &kinds_of(&VARS));
    }

    #[test]
    fn a_journal_of_another_snapshot_refuses_the_revert_and_changes_nothing() {
        let mut world = World::new(&kinds_of(&BOTH));
        world.volumes.insert("a@@revert@s2.vars".into(), "j".into());
        let before = world.volumes.clone();
        let err = format!("{:#}", revert(&mut world, "a", "s1", &BOTH).unwrap_err());
        assert!(err.contains("'s2'") && err.contains("abandon"), "{err}");
        assert_eq!(world.volumes, before);
        assert!(world.log.is_empty(), "{:?}", world.log);
    }

    #[test]
    fn a_pool_that_cannot_be_rescanned_refuses_before_anything_changes() {
        let mut world = World::new(&kinds_of(&VARS));
        world.refresh_fails = true;
        let err = format!("{:#}", revert(&mut world, "a", "s1", &VARS).unwrap_err());
        assert!(err.contains("busy"), "{err}");
        assert!(world.log.is_empty());
    }

    #[test]
    fn a_failed_disk_revert_copies_the_journal_back_and_deletes_it() {
        for definition in [&VARS, &BOTH] {
            let kinds = kinds_of(definition);
            let mut world = World::new(&kinds);
            world.disk_fails = true;
            let err = format!(
                "{:#}",
                revert(&mut world, "a", "s1", definition).unwrap_err()
            );
            assert!(err.contains("cannot revert the disk"), "{err}");
            assert!(err.contains("copied back"), "{err}");
            for &k in &kinds {
                assert_eq!(world.get(&own_name("a", k)), Some(orig(k).as_str()));
                assert_eq!(world.get(&copy_name("a", "s1", k)), Some(snap(k).as_str()));
            }
            assert!(world.journals().is_empty());
            assert_eq!(world.disk, "old");
        }
    }

    #[test]
    fn a_failed_copy_of_the_snapshots_state_is_rolled_back_from_the_journal() {
        let mut world = World::new(&kinds_of(&BOTH));
        world.copy_into_fails = Some(("a.tpm".into(), false));
        let err = format!("{:#}", revert(&mut world, "a", "s1", &BOTH).unwrap_err());
        assert!(
            err.contains("a.tpm") && err.contains("copied back"),
            "{err}"
        );
        assert_eq!(world.get("a.vars"), Some("orig-variables"));
        assert_eq!(world.get("a.tpm"), Some("orig-TPM state"));
        assert!(world.journals().is_empty());
        assert_eq!(
            world.disk, "old",
            "the disk is not reverted after a failed copy"
        );
    }

    #[test]
    fn a_rollback_that_cannot_finish_leaves_the_journal_and_says_so() {
        let mut world = World::new(&kinds_of(&VARS));
        // Every copy into `a.vars` fails: the snapshot's copy cannot go in, and the journal cannot be copied back.
        world.copy_into_fails = Some(("a.vars".into(), true));
        let err = format!("{:#}", revert(&mut world, "a", "s1", &VARS).unwrap_err());
        assert!(
            err.contains("a@@revert@s1.vars") && err.contains("stays"),
            "{err}"
        );
        assert_eq!(world.get("a@@revert@s1.vars"), Some("orig-variables"));
        assert_eq!(unfinished("a", &world.names()).len(), 1);
    }

    #[test]
    fn a_snapshot_without_copies_reverts_the_disk_only_and_says_what_was_not_restored() {
        let mut world = World::new(&kinds_of(&BOTH));
        for k in KINDS {
            world.volumes.remove(&copy_name("a", "s1", k));
        }
        let done = revert(&mut world, "a", "s1", &BOTH).unwrap();
        assert_eq!(world.log, ["revert disk"]);
        assert_eq!(world.get("a.vars"), Some("orig-variables"));
        assert_eq!(world.get("a.tpm"), Some("orig-TPM state"));
        let note = done.note();
        assert!(
            note.contains("variables") && note.contains("a@s1.vars"),
            "{note}"
        );
        assert!(
            note.contains("TPM state") && note.contains("a@s1.tpm"),
            "{note}"
        );
        assert!(note.contains("not restored"), "{note}");
        // A snapshot with the variables' copy only restores those, and says so of the TPM state.
        let mut world = World::new(&kinds_of(&BOTH));
        world.volumes.remove("a@s1.tpm");
        let done = revert(&mut world, "a", "s1", &BOTH).unwrap();
        assert_eq!(world.get("a.vars"), Some("snap-variables"));
        assert_eq!(world.get("a.tpm"), Some("orig-TPM state"));
        assert!(done.note().contains("TPM state") && done.note().contains("not restored"));
        assert!(
            !done.note().contains("variables were not restored"),
            "{}",
            done.note()
        );
    }

    #[test]
    fn state_that_the_definition_does_not_use_is_never_written() {
        // The pool holds `a.vars` and a copy, but the definition keeps the variables elsewhere, and has no TPM.
        let outside = Definition {
            vars: Source::Elsewhere("/var/lib/libvirt/qemu/nvram/a_VARS.fd".into()),
            tpm: Source::Absent,
        };
        let mut world = World::new(&kinds_of(&BOTH));
        let before = world.volumes.clone();
        let done = revert(&mut world, "a", "s1", &outside).unwrap();
        assert_eq!(world.log, ["revert disk"]);
        assert_eq!(world.volumes, before);
        assert!(
            done.note()
                .contains("/var/lib/libvirt/qemu/nvram/a_VARS.fd"),
            "{}",
            done.note()
        );
    }

    #[test]
    fn a_vm_named_tpl_has_no_state_copies_so_its_revert_touches_the_disk_only() {
        let mut world = World::new(&[]);
        world.volumes.insert("tpl.vars".into(), "t".into());
        world
            .volumes
            .insert("tpl@s1.vars".into(), "a template's".into());
        let before = world.volumes.clone();
        revert(&mut world, "tpl", "s1", &VARS).unwrap();
        assert_eq!(world.log, ["revert disk"]);
        assert_eq!(world.volumes, before);
    }

    #[test]
    fn every_delete_names_a_volume_of_the_vm_and_other_volumes_stay() {
        let mut world = World::new(&kinds_of(&BOTH));
        revert(&mut world, "a", "s1", &BOTH).unwrap();
        let derived: Vec<String> = KINDS
            .into_iter()
            .flat_map(|k| [own_name("a", k), journal(k)])
            .collect();
        for call in world.log.iter().filter(|c| c.starts_with("delete ")) {
            let name = call.trim_start_matches("delete ");
            assert!(derived.iter().any(|d| d == name), "{call}");
        }
        complete(&world, &kinds_of(&BOTH));
    }

    #[test]
    fn abandon_keeps_the_state_file_when_the_journal_fails_the_source_check() {
        // The revert's state files were replaced already, and the journal holds the original. A journal that the check
        // of a copy's source refuses, as one whose first bytes became a disk image header would be, must not cost the
        // state file the delete that comes before the copy.
        let mut world = World::new(&kinds_of(&VARS));
        world.disk = "reverted";
        world
            .volumes
            .insert(own_name("a", StateKind::Vars), snap(StateKind::Vars));
        world
            .volumes
            .insert(journal(StateKind::Vars), orig(StateKind::Vars));
        world.bad_sources = vec![journal(StateKind::Vars)];
        let err = format!("{:#}", abandon(&mut world, "a", "s1", &VARS).unwrap_err());
        assert!(
            err.contains("'a.vars' is kept") && err.contains("look like a disk image"),
            "{err}"
        );
        assert_eq!(world.get("a.vars"), Some("snap-variables"), "{err}");
        assert_eq!(
            world.get(&journal(StateKind::Vars)),
            Some("orig-variables"),
            "the journal stays"
        );
        assert!(world.log.is_empty(), "nothing changed: {:?}", world.log);
    }

    #[test]
    fn a_revert_whose_snapshot_copy_fails_the_source_check_deletes_no_state_file_for_it() {
        let mut world = World::new(&kinds_of(&VARS));
        world.bad_sources = vec![copy_name("a", "s1", StateKind::Vars)];
        let err = format!("{:#}", revert(&mut world, "a", "s1", &VARS).unwrap_err());
        assert!(err.contains("'a.vars' is kept"), "{err}");
        // The only delete of the state file is the rollback's, after the failed step: the copy back of the journal.
        let deletes = world
            .log
            .iter()
            .filter(|call| *call == "delete a.vars")
            .count();
        assert_eq!(deletes, 1, "{:?}", world.log);
        assert!(!world.log.contains(&"revert disk".to_string()));
        assert_eq!(world.get("a.vars"), Some("orig-variables"), "{err}");
        assert!(world.journals().is_empty(), "{:?}", world.journals());
    }

    #[test]
    fn abandon_refuses_when_there_is_nothing_to_roll_back_and_names_other_journals() {
        let mut world = World::new(&kinds_of(&VARS));
        let err = format!("{:#}", abandon(&mut world, "a", "s1", &VARS).unwrap_err());
        assert!(
            err.contains("no unfinished revert") && err.contains("'s1'"),
            "{err}"
        );
        world.volumes.insert("a@@revert@s2.vars".into(), "j".into());
        let before = world.volumes.clone();
        let err = format!("{:#}", abandon(&mut world, "a", "s1", &VARS).unwrap_err());
        assert!(err.contains("'s2'"), "{err}");
        assert_eq!(world.volumes, before);
    }

    #[test]
    fn abandon_never_writes_state_the_definition_does_not_keep_in_the_pool() {
        let mut world = World::new(&kinds_of(&BOTH));
        world.volumes.insert(journal(StateKind::Vars), "j".into());
        let outside = Definition {
            vars: Source::Elsewhere("/nvram/a.fd".into()),
            tpm: Source::Pool,
        };
        let before = world.volumes.clone();
        let err = format!(
            "{:#}",
            abandon(&mut world, "a", "s1", &outside).unwrap_err()
        );
        assert!(
            err.contains("a@@revert@s1.vars") && err.contains("/nvram/a.fd"),
            "{err}"
        );
        assert_eq!(world.volumes, before);
        assert!(world.log.is_empty());
    }

    #[test]
    fn a_snapshot_name_that_builds_another_volumes_name_deletes_and_copies_nothing() {
        // The deletion guardrail: an agent names the snapshot of `abandon`, and a revert reads names from libvirt, so
        // a name with an `@` or a suffix must not reach another VM's or a template's volume.
        let mut world = World::new(&kinds_of(&BOTH));
        world.volumes.insert("a@@revert@s1.vars".into(), "j".into());
        let before = world.volumes.clone();
        for odd in [
            "s1.vars",
            "x@y",
            "a@@revert@s1",
            "",
            "../ab",
            "s1@@revert@s1",
        ] {
            abandon(&mut world, "a", odd, &BOTH).unwrap_err();
            assert_eq!(world.volumes, before, "{odd:?}");
            assert!(world.log.is_empty(), "{odd:?}: {:?}", world.log);
        }
        // A revert to such a snapshot reverts the disk only, because no copy can have its name.
        world.volumes.remove("a@@revert@s1.vars");
        let before = world.volumes.clone();
        let done = revert(&mut world, "a", "x@y", &BOTH).unwrap();
        assert_eq!(world.log, ["revert disk"]);
        assert_eq!(world.volumes, before);
        assert!(done.note().contains("not restored"), "{}", done.note());
    }

    #[test]
    fn unfinished_reverts_are_those_of_the_vm_alone() {
        let volumes: Vec<String> = [
            "a.vars",
            "a@s1.vars",
            "a@@revert@s2.tpm",
            "a@@revert@s2.vars",
            "a@@revert@s1.vars",
            "ab@@revert@s3.vars",
            "tpl@@revert@s4.vars",
        ]
        .map(String::from)
        .into();
        assert_eq!(
            unfinished("a", &volumes),
            [
                Unfinished {
                    snapshot: "s1".into(),
                    volumes: vec!["a@@revert@s1.vars".into()]
                },
                Unfinished {
                    snapshot: "s2".into(),
                    volumes: vec!["a@@revert@s2.tpm".into(), "a@@revert@s2.vars".into()]
                },
            ]
        );
        assert!(unfinished("tpl", &volumes).is_empty());
        assert!(unfinished("x", &volumes).is_empty());
    }

    #[test]
    fn the_refusal_names_each_snapshot_and_each_journal() {
        let found = unfinished(
            "a",
            &["a@@revert@s1.vars".into(), "a@@revert@s1.tpm".into()],
        );
        let text = refusal("a", &found);
        for needle in [
            "'a'",
            "'s1'",
            "a@@revert@s1.vars",
            "a@@revert@s1.tpm",
            "abandon: true",
        ] {
            assert!(text.contains(needle), "{needle} in {text}");
        }
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn a_running_vm_is_refused_a_revert_to_a_shut_off_snapshot_that_has_copies() {
        let pool = names(&["a.vars", "a@s1.vars"]);
        let err = check_revert("a", "s1", &pool, true, false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("stop_vm") && err.contains("a@s1.vars"),
            "{err}"
        );
        // A shut-off VM, and a snapshot that was taken while the VM ran, pass.
        check_revert("a", "s1", &pool, false, false).unwrap();
        check_revert("a", "s1", &pool, true, true).unwrap();
        // A copy of the TPM state alone counts as well.
        let tpm = names(&["a.tpm", "a@s1.tpm"]);
        assert!(check_revert("a", "s1", &tpm, true, false).is_err());
        // The copies of another snapshot, another VM, or a template do not.
        let other = names(&["a@s2.vars", "ab@s1.vars", "tpl@s1.vars"]);
        check_revert("a", "s1", &other, true, false).unwrap();
    }

    #[test]
    fn a_running_vm_still_reverts_to_a_snapshot_without_copies() {
        check_revert("a", "s1", &names(&["a.vars", "a.qcow2"]), true, false).unwrap();
        check_revert("a", "s1", &[], true, false).unwrap();
    }

    #[test]
    fn a_journal_of_another_snapshot_refuses_every_revert_naming_it() {
        let pool = names(&["a@@revert@s2.vars"]);
        for (active, activates) in [(false, false), (false, true), (true, true), (true, false)] {
            let err = check_revert("a", "s1", &pool, active, activates)
                .unwrap_err()
                .to_string();
            assert!(err.contains("'s2'"), "{err}");
        }
        // A journal of its own snapshot lets a revert of a shut-off VM go on, and refuses a running one.
        let own = names(&["a@@revert@s1.vars"]);
        check_revert("a", "s1", &own, false, false).unwrap();
        assert!(check_revert("a", "s1", &own, true, false).is_err());
        // A revert to a running snapshot cannot complete a revert to a shut-off one.
        assert!(check_revert("a", "s1", &own, false, true).is_err());
    }
}
