//! The TPM state a reset replaces: the pool volume `<vm>.tpm`, made again from freshly generated state
//! (`docs/plans/custom-templates-design.md`, "TPM state").
//!
//! The new state is generated in `plan`, among the checks that run before the power-off, so a failed `swtpm_setup`
//! refuses the reset with the VM running and its file untouched. `replace` runs after the VM's disks are replaced. No
//! libvirt call makes a volume over an existing name (`docs/research/2026-11-24-custom-templates-build-probes.md`,
//! probe 6), so it deletes the volume and creates it again, which leaves a window with no file. The window is
//! recoverable: `plan` generates state for every VM whose definition names the pool file, whether or not the file is
//! there, and `replace` treats a missing file as already deleted.

use anyhow::{Context, Result, anyhow, bail};
use virt::connect::Connect;
use virt::error::ErrorNumber;
use virt::storage_pool::StoragePool;
use virt::storage_vol::StorageVol;

use super::delete_by_handle;
use super::snapshot_state::Source;
use crate::tpm::{self, SwtpmIds};
use crate::volnames;

/// What a reset does with the VM's TPM state.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Plan {
    /// The state stays. `note` tells the reply why, when the reply must.
    Leave { note: Option<String> },
    /// The state is replaced by `state`, to be written for the swtpm user `ids`.
    Replace { ids: SwtpmIds, state: Vec<u8> },
}

/// Decides what a reset does with the TPM state that the VM's definition keeps in `source`, and generates the new state
/// with `generate` when it replaces the file.
///
/// # Errors
///
/// Fails when `generate` does, naming the cause and that nothing was changed.
pub(super) fn plan(
    vm: &str,
    source: &Source,
    keep_tpm: bool,
    generate: impl FnOnce() -> Result<(SwtpmIds, Vec<u8>)>,
) -> Result<Plan> {
    let file = volnames::tpm_name(vm);
    Ok(match source {
        Source::Absent => Plan::Leave { note: None },
        Source::Elsewhere(_) if keep_tpm => Plan::Leave { note: None },
        Source::Elsewhere(place) => Plan::Leave {
            note: Some(format!(
                "the VM keeps its TPM state in {place}, not in the volume {file} of the disk pool, so a reset cannot \
                 clear it"
            )),
        },
        Source::Pool if keep_tpm => Plan::Leave {
            note: Some(format!("kept its TPM state {file}")),
        },
        Source::Pool => {
            let (ids, state) = generate().context(
                "cannot make fresh TPM state for the reset; nothing was changed. keep_tpm: true resets the VM and \
                 keeps its TPM state",
            )?;
            Plan::Replace { ids, state }
        }
    })
}

/// The pool volumes `replace` changes.
pub(super) trait TpmVolumes {
    /// Deletes the volume `name`: `true` when it was deleted, `false` when the pool had none.
    fn delete(&mut self, name: &str) -> Result<bool>;
    /// Creates the volume of the TPM state of `vm`, raw, owned by `ids` with mode 0600, holding `state`. A failed
    /// create leaves no volume behind.
    fn create(&mut self, vm: &str, state: &[u8], ids: SwtpmIds) -> Result<()>;
}

/// Replaces the volume `<vm>.tpm` with one that holds `state`: deletes it, then creates it again.
///
/// # Errors
///
/// Fails when the delete does, which leaves the old file, and when the create does, which leaves the VM without the
/// file. Each message says which.
pub(super) fn replace(
    store: &mut impl TpmVolumes,
    vm: &str,
    state: &[u8],
    ids: SwtpmIds,
) -> Result<()> {
    let file = volnames::tpm_name(vm);
    store.delete(&file).with_context(|| {
        format!("cannot delete the old TPM state '{file}', which stays in the disk pool")
    })?;
    store.create(vm, state, ids).with_context(|| {
        format!(
            "the old TPM state '{file}' was deleted and the new state could not be made, so the VM has no TPM state \
             file and cannot start until reset_vm makes one"
        )
    })
}

/// The disk pool's volumes, as `replace` reaches them.
pub(super) struct PoolTpm<'a> {
    pub conn: &'a Connect,
    pub pool: &'a StoragePool,
}

impl TpmVolumes for PoolTpm<'_> {
    fn delete(&mut self, name: &str) -> Result<bool> {
        let vol = match StorageVol::lookup_by_name(self.pool, name) {
            Ok(vol) => vol,
            Err(e) if e.code() == ErrorNumber::NoStorageVolume => return Ok(false),
            Err(e) => bail!("cannot look up volume '{name}': {}", e.message()),
        };
        delete_by_handle(&vol).map_err(|why| anyhow!("{why}"))?;
        Ok(true)
    }

    fn create(&mut self, vm: &str, state: &[u8], ids: SwtpmIds) -> Result<()> {
        tpm::create_volume(self.conn, self.pool, vm, state, ids).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const IDS: SwtpmIds = SwtpmIds { uid: 114, gid: 117 };

    /// A pool as a map from volume name to content, recording its calls.
    #[derive(Default)]
    struct Fake {
        volumes: BTreeMap<String, Vec<u8>>,
        calls: Vec<String>,
        delete_fails: bool,
        create_fails: bool,
        owners: Vec<SwtpmIds>,
    }

    impl Fake {
        fn holding(name: &str, content: &[u8]) -> Self {
            Self {
                volumes: BTreeMap::from([(name.to_string(), content.to_vec())]),
                ..Self::default()
            }
        }
    }

    impl TpmVolumes for Fake {
        fn delete(&mut self, name: &str) -> Result<bool> {
            self.calls.push(format!("delete {name}"));
            if self.delete_fails {
                bail!("libvirt refused");
            }
            Ok(self.volumes.remove(name).is_some())
        }

        fn create(&mut self, vm: &str, state: &[u8], ids: SwtpmIds) -> Result<()> {
            let name = volnames::tpm_name(vm);
            self.calls.push(format!("create {name}"));
            if self.create_fails {
                bail!("no space");
            }
            if self.volumes.contains_key(&name) {
                bail!("volume '{name}' already exists in the disk pool");
            }
            self.volumes.insert(name, state.to_vec());
            self.owners.push(ids);
            Ok(())
        }
    }

    fn fresh() -> Result<(SwtpmIds, Vec<u8>)> {
        Ok((IDS, b"fresh".to_vec()))
    }

    fn never() -> Result<(SwtpmIds, Vec<u8>)> {
        panic!("no state is generated");
    }

    #[test]
    fn a_pool_file_is_replaced_with_state_generated_for_the_swtpm_user() {
        assert_eq!(
            plan("vm", &Source::Pool, false, fresh).unwrap(),
            Plan::Replace {
                ids: IDS,
                state: b"fresh".to_vec()
            }
        );
    }

    #[test]
    fn a_failed_generation_refuses_the_reset_with_the_cause_and_says_nothing_was_changed() {
        let e = plan("vm", &Source::Pool, false, || bail!("swtpm_setup failed")).unwrap_err();
        let text = format!("{e:#}");
        assert!(text.contains("nothing was changed"), "{text}");
        assert!(text.contains("swtpm_setup failed"), "{text}");
        assert!(text.contains("keep_tpm"), "{text}");
    }

    #[test]
    fn keep_tpm_generates_nothing_and_leaves_the_file() {
        let Plan::Leave { note } = plan("vm", &Source::Pool, true, never).unwrap() else {
            panic!("the file is kept");
        };
        assert!(note.unwrap().contains("vm.tpm"));
    }

    #[test]
    fn a_vm_without_a_tpm_generates_nothing_and_says_nothing() {
        for keep in [false, true] {
            assert_eq!(
                plan("vm", &Source::Absent, keep, never).unwrap(),
                Plan::Leave { note: None }
            );
        }
    }

    #[test]
    fn state_in_libvirts_own_location_is_left_and_the_reply_says_a_reset_cannot_clear_it() {
        let place = Source::Elsewhere("libvirt's own TPM state location".to_string());
        let Plan::Leave { note } = plan("vm", &place, false, never).unwrap() else {
            panic!("the state is left");
        };
        let note = note.expect("a note");
        assert!(note.contains("libvirt's own TPM state location"), "{note}");
        assert!(note.contains("a reset cannot clear it"), "{note}");
        // The caller asked to keep it, so there is nothing to explain.
        assert_eq!(
            plan("vm", &place, true, never).unwrap(),
            Plan::Leave { note: None }
        );
    }

    #[test]
    fn the_file_is_deleted_then_made_again_for_the_swtpm_user_with_the_new_state() {
        let mut store = Fake::holding("vm.tpm", b"old");
        replace(&mut store, "vm", b"fresh", IDS).unwrap();
        assert_eq!(store.calls, ["delete vm.tpm", "create vm.tpm"]);
        assert_eq!(store.volumes["vm.tpm"], b"fresh");
        assert_eq!(store.owners, [IDS]);
    }

    #[test]
    fn a_missing_file_is_made_so_a_second_reset_recovers_from_a_failed_create() {
        let mut store = Fake::default();
        replace(&mut store, "vm", b"fresh", IDS).unwrap();
        assert_eq!(store.volumes["vm.tpm"], b"fresh");
    }

    #[test]
    fn a_failed_delete_leaves_the_old_file_and_makes_nothing() {
        let mut store = Fake::holding("vm.tpm", b"old");
        store.delete_fails = true;
        let e = format!(
            "{:#}",
            replace(&mut store, "vm", b"fresh", IDS).unwrap_err()
        );
        assert_eq!(store.calls, ["delete vm.tpm"]);
        assert_eq!(store.volumes["vm.tpm"], b"old");
        assert!(e.contains("stays in the disk pool"), "{e}");
        assert!(e.contains("libvirt refused"), "{e}");
    }

    #[test]
    fn a_failed_create_says_the_old_file_is_gone_and_the_vm_has_none() {
        let mut store = Fake::holding("vm.tpm", b"old");
        store.create_fails = true;
        let e = format!(
            "{:#}",
            replace(&mut store, "vm", b"fresh", IDS).unwrap_err()
        );
        assert!(store.volumes.is_empty());
        assert!(e.contains("was deleted"), "{e}");
        assert!(e.contains("no TPM state file"), "{e}");
        assert!(e.contains("no space"), "{e}");
    }

    #[test]
    fn only_the_volume_of_the_named_vm_is_touched() {
        let mut store = Fake::holding("vm.tpm", b"old");
        store.volumes.insert("other.tpm".into(), b"theirs".to_vec());
        store.volumes.insert("vm@s1.tpm".into(), b"copy".to_vec());
        replace(&mut store, "vm", b"fresh", IDS).unwrap();
        assert_eq!(store.volumes["other.tpm"], b"theirs");
        assert_eq!(store.volumes["vm@s1.tpm"], b"copy");
    }
}
