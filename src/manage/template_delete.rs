//! `template_delete`: an agent deletes an agent-made template, finished, half-built or damaged.
//!
//! Under the manage lock, `run_delete` refuses a config template, a template that an import or a capture is still
//! building, and a template whose disk any volume of any active pool backs onto. It then deletes the disk, the variables
//! and, last, the record, so that a failure in between leaves a template that `list_templates` still shows and a later
//! call can finish removing. Every volume name comes from the template name through `volnames`, and only the volumes of
//! `manage.disk_pool` are touched.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use virt::connect::Connect;
use virt::error::ErrorNumber;
use virt::storage_pool::StoragePool;
use virt::storage_vol::StorageVol;
use virt::sys;

use super::import::{RecordLeft, RecordVolumes, check_owner, vol_delete_command};
use super::{disk_pool, lock_for_create};
use crate::capture::{HostProbe, LockProbe};
use crate::config::{Config, is_hostname};
use crate::hypervisor::{self, Hypervisor};
use crate::image::Reservations;
use crate::record::{self, PoolStore, Record, RecordStore, State};
use crate::volnames;

/// A volume of an active pool, as the scan for backing files read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Scanned {
    pub pool: String,
    pub volume: String,
    /// The volume's XML, or why libvirt could not give it.
    pub xml: std::result::Result<String, String>,
}

/// What `run_delete` needs from the pool, apart from the record store, so that a test can fail each step.
pub(super) trait DeletePool: RecordVolumes {
    /// The host path of volume `volume` of the disk pool.
    fn disk_path(&self, volume: &str) -> std::result::Result<String, String>;
    /// The XML of every volume of every active pool.
    ///
    /// # Errors
    ///
    /// Fails when a pool cannot be listed, which leaves nobody able to say what backs onto the template.
    fn scan(&self) -> Result<Vec<Scanned>>;
}

/// The volumes of the scan that back onto one path, and those that could not be read.
#[derive(Debug, Default, PartialEq, Eq)]
struct Backing {
    /// `pool/volume` of each volume that backs onto the path.
    backers: Vec<String>,
    /// `pool/volume` of each unreadable volume, with the reason.
    unreadable: Vec<(String, String)>,
}

/// Whether `a` and `b` name one file: the same text, or the same path once the symlinks in their existing parts are
/// resolved.
fn same_path(a: &str, b: &str) -> bool {
    a == b
        || hypervisor::resolve_existing(Path::new(a)) == hypervisor::resolve_existing(Path::new(b))
}

/// Whether volume XML `xml` names `path` as a backing file, directly or further down a chain of `backingStore`
/// elements.
///
/// # Errors
///
/// Fails when the XML does not parse.
fn backs_onto(xml: &str, path: &str) -> Result<bool> {
    let doc = roxmltree::Document::parse(xml).context("parsing volume XML")?;
    Ok(doc
        .descendants()
        .filter(|n| n.has_tag_name("backingStore"))
        .filter_map(|n| n.children().find(|c| c.has_tag_name("path")))
        .filter_map(|p| p.text())
        .any(|backing| same_path(backing.trim(), path)))
}

/// Sorts the scan into the volumes that back onto `path` and the ones that could not be read.
fn find_backing(scan: &[Scanned], path: &str) -> Backing {
    let mut found = Backing::default();
    for s in scan {
        let label = format!("{}/{}", s.pool, s.volume);
        match s
            .xml
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|xml| backs_onto(xml, path).map_err(|e| format!("{e:#}")))
        {
            Ok(true) => found.backers.push(label),
            Ok(false) => {}
            Err(why) => found.unreadable.push((label, why)),
        }
    }
    found
}

/// Checks the name before any call to libvirt: it must be a template name, so that the volume names derived from it
/// stay plain names in the disk pool, and no config template may own it or the volumes it derives.
///
/// # Errors
///
/// Fails on a name that is no hostname, a config template's name, and a name whose volumes a config template uses.
fn check_name(config: &Config, name: &str) -> Result<()> {
    if !is_hostname(name) {
        bail!(
            "'{name}' is not a template name: a template name uses lowercase letters, digits and hyphens, starts with a \
             letter, does not end with a hyphen and has at most 63 characters"
        );
    }
    if config.manage.templates.contains_key(name) {
        bail!(
            "'{name}' is a template from the server's config; no tool deletes one, and the operator removes it from \
             the config"
        );
    }
    let owned = owned_volumes(name);
    if let Some((other, volume)) = config
        .manage
        .templates
        .iter()
        .find_map(|(other, t)| owned.iter().find(|v| **v == t.volume).map(|v| (other, v)))
    {
        bail!(
            "the config template '{other}' uses the volume '{volume}', which template '{name}' would own; nothing was \
             deleted"
        );
    }
    Ok(())
}

/// The disk, variables and record volumes that template `name` owns, in the order they are deleted: the record last.
fn owned_volumes(name: &str) -> [String; 4] {
    [
        volnames::template_qcow2_name(name),
        volnames::template_raw_name(name),
        volnames::template_vars_name(name),
        volnames::template_meta_name(name),
    ]
}

/// Reads and decodes the record `meta`, once more when the first read fails.
fn read_record(pool: &dyn DeletePool, meta: &str) -> std::result::Result<Record, String> {
    let read = || pool.read(meta).and_then(|bytes| record::decode(&bytes));
    read().or_else(|_| read()).map_err(|e| format!("{e:#}"))
}

/// The refusal for a template whose import is under way.
fn import_running_error(name: &str) -> anyhow::Error {
    anyhow!(
        "template '{name}' is being imported by a transfer that still runs; wait for it with wait_for and only a \
         transfer_done condition, then delete it"
    )
}

/// Refuses a template whose record is not `ready` while an import or a capture may still be building it.
fn check_not_building(
    name: &str,
    import_running: &dyn Fn(&str) -> bool,
    probe: &impl LockProbe,
) -> Result<()> {
    if import_running(name) {
        return Err(import_running_error(name));
    }
    // A name that cannot make a lock path cannot have a capture of this account behind it.
    if let Some(path) = probe.lock_path(name) {
        match probe.held(&path) {
            Ok(false) => {}
            Ok(true) => bail!(
                "template '{name}' is being captured, or another capture whose name maps to the same capture lock is; \
                 try again once the capture has finished"
            ),
            Err(e) => bail!(
                "cannot tell whether a capture of template '{name}' is running, so it was not deleted: {e:#}"
            ),
        }
    }
    Ok(())
}

/// What a refused check of the record's owner says.
fn claimed(left: RecordLeft, meta: &str, outcome: &str) -> anyhow::Error {
    match left {
        RecordLeft::NotMine(why) => anyhow!("{why}; {outcome}"),
        RecordLeft::Unreadable(cause) => anyhow!(
            "the record '{meta}' could not be read again to check whose it is ({cause}); {outcome}"
        ),
        RecordLeft::Failed(cause) => anyhow!("{cause}; {outcome}"),
    }
}

/// Refuses while a volume backs onto one of `disks`, or a volume cannot be read.
fn check_backing(pool: &dyn DeletePool, name: &str, disks: &[&String]) -> Result<()> {
    let scan = pool.scan()?;
    let mut backers = Vec::new();
    let mut unreadable = Vec::new();
    for disk in disks {
        let path = pool
            .disk_path(disk)
            .map_err(|cause| anyhow!("cannot read the path of volume '{disk}': {cause}"))?;
        let found = find_backing(&scan, &path);
        backers.extend(found.backers);
        unreadable.extend(found.unreadable);
    }
    backers.sort();
    backers.dedup();
    unreadable.sort();
    unreadable.dedup();
    if !backers.is_empty() {
        tracing::warn!(
            "template '{name}' is not deleted: {} back onto its disk: {}",
            backers.len(),
            backers.join(", ")
        );
        let n = backers.len();
        let (noun, verb) = if n == 1 {
            ("volume", "backs")
        } else {
            ("volumes", "back")
        };
        bail!(
            "template '{name}' was not deleted: {n} {noun} {verb} onto its disk, so deleting it would break {}; \
             delete the VMs made from it first (the server log names the volumes)",
            if n == 1 { "that volume" } else { "them" }
        );
    }
    if !unreadable.is_empty() {
        let list: Vec<String> = unreadable
            .iter()
            .map(|(volume, why)| format!("{volume} ({why})"))
            .collect();
        bail!(
            "template '{name}' was not deleted: the server cannot read {}, so it cannot tell whether that volume backs \
             onto the template; fix or remove it, then delete the template again",
            list.join(", ")
        );
    }
    Ok(())
}

/// Whether an import of template `name` is under way in this process: its transfer runs, or its hold on the name exists.
/// The hold is taken under the manage lock before the record is written and lasts until the import ends, so it also
/// covers the time before the transfer exists.
fn import_under_way(
    reservations: &Reservations,
    running: &dyn Fn(&str) -> bool,
    name: &str,
) -> bool {
    running(name) || reservations.holds_template(name)
}

/// Deletes template `name` from the pool behind `pool`.
///
/// # Errors
///
/// Fails, with nothing deleted, on every refusal the design lists; and, with the record kept, when a volume cannot be
/// deleted.
pub(super) fn run_delete(
    pool: &dyn DeletePool,
    config: &Config,
    name: &str,
    import_running: &dyn Fn(&str) -> bool,
    probe: &impl LockProbe,
) -> Result<String> {
    check_name(config, name)?;
    let pool_name = &config.manage.disk_pool;
    let [qcow2, raw, vars, meta] = owned_volumes(name);
    let present = |volume: &String| {
        pool.exists(volume)
            .map_err(|cause| anyhow!("cannot look for volume '{volume}': {cause}"))
    };
    if !present(&meta)? {
        let mut left = Vec::new();
        for volume in [&qcow2, &raw, &vars] {
            if present(volume)? {
                left.push(volume.as_str());
            }
        }
        let mut msg = format!(
            "no template named '{name}': the pool '{pool_name}' has no record '{meta}'; list_templates shows the templates"
        );
        if !left.is_empty() {
            let commands: Vec<String> = left
                .iter()
                .map(|volume| vol_delete_command(config, volume))
                .collect();
            msg.push_str(&format!(
                ". The volumes {} are in the pool without a record, and no tool deletes volumes that have none; the \
                 operator removes them with: {}",
                left.join(", "),
                commands.join("; ")
            ));
        }
        bail!("{msg}");
    }
    let record = read_record(pool, &meta);
    if !matches!(&record, Ok(r) if r.state == State::Ready) {
        check_not_building(name, import_running, probe)?;
    }
    let disks: Vec<&String> = {
        let mut disks = Vec::new();
        for disk in [&qcow2, &raw] {
            if present(disk)? {
                disks.push(disk);
            }
        }
        disks
    };
    if !disks.is_empty() {
        check_backing(pool, name, &disks)?;
    }
    // The record names the import or capture that owns it. A delete reads it again before each step that removes
    // something, so a name that another import claimed since is left alone.
    let id = record.as_ref().ok().map(|r| r.capture_id.as_str());
    let check_owner_still = |outcome: &str| -> Result<()> {
        match id {
            Some(id) => check_owner(pool, name, id).map_err(|left| claimed(left, &meta, outcome)),
            None => Ok(()),
        }
    };
    check_owner_still("nothing was deleted")?;
    let mut gone: Vec<&str> = Vec::new();
    for volume in [&qcow2, &raw, &vars] {
        if !present(volume)? {
            continue;
        }
        if let Err(cause) = pool.delete(volume) {
            let so_far = if gone.is_empty() {
                "none".to_string()
            } else {
                gone.join(", ")
            };
            bail!(
                "could not delete volume '{volume}' ({cause}); deleted so far: {so_far}. The record stays, so \
                 list_templates still shows the template; fix the cause and call template_delete again"
            );
        }
        gone.push(volume);
    }
    check_owner_still(&format!(
        "the record stays; volumes deleted: {}",
        if gone.is_empty() {
            "none".to_string()
        } else {
            gone.join(", ")
        }
    ))?;
    if let Err(cause) = pool.delete(&meta) {
        bail!(
            "deleted {}, but could not delete the record '{meta}' ({cause}); the template stays listed as incomplete: \
             call template_delete again",
            if gone.is_empty() {
                "no volume".to_string()
            } else {
                gone.join(", ")
            }
        );
    }
    gone.push(&meta);
    let mut msg = format!("deleted template '{name}': {}", gone.join(", "));
    if let Err(why) = &record {
        tracing::info!("the record of template '{name}' did not parse: {why}");
        msg.push_str("; its record did not parse");
    }
    Ok(msg)
}

/// The libvirt side of `DeletePool`: the volumes of `manage.disk_pool` and a scan of every active pool.
struct LibvirtDelete<'a> {
    conn: &'a Connect,
    pool: &'a StoragePool,
    store: PoolStore<'a>,
}

impl RecordStore for LibvirtDelete<'_> {
    fn write(&self, volume: &str, bytes: &[u8]) -> Result<()> {
        self.store.write(volume, bytes)
    }

    fn read(&self, volume: &str) -> Result<Vec<u8>> {
        self.store.read(volume)
    }
}

impl RecordVolumes for LibvirtDelete<'_> {
    fn exists(&self, volume: &str) -> std::result::Result<bool, String> {
        self.store.exists(volume)
    }

    fn delete(&self, volume: &str) -> std::result::Result<(), String> {
        self.store.delete(volume)
    }
}

impl DeletePool for LibvirtDelete<'_> {
    fn disk_path(&self, volume: &str) -> std::result::Result<String, String> {
        StorageVol::lookup_by_name(self.pool, volume)
            .and_then(|vol| vol.get_path())
            .map_err(|e| e.message().to_string())
    }

    fn scan(&self) -> Result<Vec<Scanned>> {
        let mut out = Vec::new();
        for pool in self
            .conn
            .list_all_storage_pools(sys::VIR_CONNECT_LIST_STORAGE_POOLS_ACTIVE)
            .context("listing the storage pools")?
        {
            let pool_name = pool.get_name().context("reading a storage pool's name")?;
            let volumes = pool.list_all_volumes(0).map_err(|e| {
                anyhow!(
                    "cannot list the volumes of storage pool '{pool_name}': {}",
                    e.message()
                )
            })?;
            for vol in volumes {
                // A volume deleted since the listing is no volume any more, and cannot back onto anything.
                let volume = match vol.get_name() {
                    Ok(name) => name,
                    Err(e) if e.code() == ErrorNumber::NoStorageVolume => continue,
                    Err(e) => {
                        out.push(Scanned {
                            pool: pool_name.clone(),
                            volume: "(a volume whose name cannot be read)".into(),
                            xml: Err(e.message().to_string()),
                        });
                        continue;
                    }
                };
                match vol.get_xml_desc(0) {
                    Ok(xml) => out.push(Scanned {
                        pool: pool_name.clone(),
                        volume,
                        xml: Ok(xml),
                    }),
                    Err(e) if e.code() == ErrorNumber::NoStorageVolume => {}
                    Err(e) => out.push(Scanned {
                        pool: pool_name.clone(),
                        volume,
                        xml: Err(e.message().to_string()),
                    }),
                }
            }
        }
        Ok(out)
    }
}

/// Deletes agent-made template `name`: its disk, its variables and, last, its record. `import_running` says whether a
/// transfer of this server still imports the template.
///
/// The manage lock covers the whole delete, so that no `create_vm_from_template` makes an overlay of the disk between
/// the check for backing files and the delete. The disk pool is rescanned first, because the listing may not show a
/// volume that another client made.
///
/// # Errors
///
/// Fails on each refusal of `run_delete`, and when `manage.agent_templates` or `manage.delete` is off, the lock is not
/// free in time, or the pool cannot be read.
pub fn delete_template(
    hv: &Hypervisor,
    name: &str,
    import_running: &dyn Fn(&str) -> bool,
) -> Result<String> {
    let config = hv.config();
    if !config.manage.agent_templates || !config.manage.delete {
        bail!(
            "agents may not delete templates: manage.agent_templates and manage.delete must both be on"
        );
    }
    check_name(&config, name)?;
    let _lock = lock_for_create(hv)?;
    // A template that is being copied is named as such, before a rescan that its own copy keeps the pool from doing.
    if import_under_way(&hv.image_reservations, import_running, name) {
        return Err(import_running_error(name));
    }
    // The rescan waits for a busy pool, so it comes before the connection is taken.
    hv.refresh_disk_pool().map_err(|failed| {
        anyhow!(
            "cannot refresh storage pool '{}': {failed}",
            config.manage.disk_pool
        )
    })?;
    hv.with_conn(|conn| {
        let pool = disk_pool(conn, &config.manage)?;
        let backend = LibvirtDelete {
            conn,
            pool: &pool,
            store: PoolStore { conn, pool: &pool },
        };
        run_delete(
            &backend,
            &config,
            name,
            &|n| import_under_way(&hv.image_reservations, import_running, n),
            &HostProbe,
        )
    })
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::config::{Firmware, GuestOs, SecureBoot, Seed, Template};
    use crate::record::{DiskBus, Source};

    fn config() -> Config {
        let mut config = Config::default();
        config.manage.disk_pool = "agent-vms".into();
        config.manage.agent_templates = true;
        config.manage.create = true;
        config.manage.delete = true;
        config
    }

    fn config_template(volume: &str) -> Template {
        toml::from_str(&format!("volume = {volume:?}")).unwrap()
    }

    fn record(state: State, id: &str) -> Record {
        Record {
            origin: Source::Imported,
            state,
            capture_id: id.into(),
            vm_uuid: None,
            os: GuestOs::Linux,
            machine: "q35".into(),
            disk_bus: DiskBus::Virtio,
            firmware: Firmware::Bios,
            firmware_code: None,
            firmware_sha256: None,
            secure_boot: SecureBoot::Off,
            tpm: false,
            memory_mib: None,
            vcpus: None,
            seed: Seed::Nocloud,
            hibernate: false,
            created: 1_764_000_000,
        }
    }

    fn bytes(state: State, id: &str) -> Vec<u8> {
        record::encode(&record(state, id)).unwrap()
    }

    /// A pool in memory. `records` holds, per record volume, the bytes each successive read returns; the last one
    /// repeats.
    #[derive(Default)]
    struct Fake {
        volumes: RefCell<Vec<String>>,
        records: RefCell<HashMap<String, Vec<Vec<u8>>>>,
        reads: RefCell<HashMap<String, usize>>,
        scanned: Vec<Scanned>,
        scan_error: Option<String>,
        /// Volume names whose deletion fails.
        stuck: Vec<String>,
        deleted: RefCell<Vec<String>>,
        calls: Cell<usize>,
        scans: Cell<usize>,
    }

    impl Fake {
        fn with(volumes: &[&str]) -> Self {
            Self {
                volumes: RefCell::new(volumes.iter().map(ToString::to_string).collect()),
                ..Self::default()
            }
        }

        fn record_reads(self, volume: &str, versions: Vec<Vec<u8>>) -> Self {
            self.records.borrow_mut().insert(volume.into(), versions);
            self
        }

        fn deleted(&self) -> Vec<String> {
            self.deleted.borrow().clone()
        }
    }

    impl RecordStore for Fake {
        fn write(&self, _volume: &str, _bytes: &[u8]) -> Result<()> {
            panic!("a delete must not write a record")
        }

        fn read(&self, volume: &str) -> Result<Vec<u8>> {
            self.calls.set(self.calls.get() + 1);
            let records = self.records.borrow();
            let versions = records
                .get(volume)
                .ok_or_else(|| anyhow!("no volume '{volume}'"))?;
            let mut reads = self.reads.borrow_mut();
            let n = reads.entry(volume.into()).or_default();
            let at = (*n).min(versions.len() - 1);
            *n += 1;
            Ok(versions[at].clone())
        }
    }

    impl RecordVolumes for Fake {
        fn exists(&self, volume: &str) -> std::result::Result<bool, String> {
            self.calls.set(self.calls.get() + 1);
            Ok(self.volumes.borrow().iter().any(|v| v == volume))
        }

        fn delete(&self, volume: &str) -> std::result::Result<(), String> {
            self.calls.set(self.calls.get() + 1);
            if self.stuck.iter().any(|v| v == volume) {
                return Err(format!("libvirt refused to delete {volume}"));
            }
            self.volumes.borrow_mut().retain(|v| v != volume);
            self.deleted.borrow_mut().push(volume.into());
            Ok(())
        }
    }

    impl DeletePool for Fake {
        fn disk_path(&self, volume: &str) -> std::result::Result<String, String> {
            Ok(format!("/pool/{volume}"))
        }

        fn scan(&self) -> Result<Vec<Scanned>> {
            self.calls.set(self.calls.get() + 1);
            self.scans.set(self.scans.get() + 1);
            match &self.scan_error {
                Some(why) => Err(anyhow!("{why}")),
                None => Ok(self.scanned.clone()),
            }
        }
    }

    /// A probe whose capture lock is held or free, or cannot be read.
    struct Probe {
        held: std::result::Result<bool, &'static str>,
        path: Option<PathBuf>,
    }

    impl Probe {
        fn free() -> Self {
            Self {
                held: Ok(false),
                path: Some("/home/a/.cache/virtmanager-mcp/capture-t-x.lock".into()),
            }
        }
    }

    impl LockProbe for Probe {
        fn uid(&self) -> u32 {
            1000
        }

        fn lock_path(&self, _template: &str) -> Option<PathBuf> {
            self.path.clone()
        }

        fn held(&self, _path: &Path) -> Result<bool> {
            self.held.map_err(|why| anyhow!("{why}"))
        }
    }

    fn nothing_runs(_: &str) -> bool {
        false
    }

    fn overlay_xml(backing: &str) -> String {
        format!(
            "<volume type='file'><name>t-vm.qcow2</name><key>/pool/t-vm.qcow2</key>\
             <target><path>/pool/t-vm.qcow2</path><format type='qcow2'/></target>\
             <backingStore><path>{backing}</path><format type='qcow2'/></backingStore></volume>"
        )
    }

    fn scanned(pool: &str, volume: &str, xml: &str) -> Scanned {
        Scanned {
            pool: pool.into(),
            volume: volume.into(),
            xml: Ok(xml.into()),
        }
    }

    fn ready_template(name: &str) -> Fake {
        Fake::with(&[
            &format!("tpl@{name}.qcow2"),
            &format!("tpl@{name}.vars"),
            &format!("tpl@{name}.meta"),
        ])
        .record_reads(
            &format!("tpl@{name}.meta"),
            vec![bytes(State::Ready, "id-1")],
        )
    }

    fn delete(fake: &Fake, name: &str) -> Result<String> {
        run_delete(fake, &config(), name, &nothing_runs, &Probe::free())
    }

    fn refusal(fake: &Fake, name: &str) -> String {
        format!("{:#}", delete(fake, name).unwrap_err())
    }

    #[test]
    fn a_volume_that_names_the_disk_as_its_backing_file_backs_onto_it() {
        let xml = overlay_xml("/pool/tpl@t-x.qcow2");
        assert!(backs_onto(&xml, "/pool/tpl@t-x.qcow2").unwrap());
    }

    #[test]
    fn another_backing_file_a_longer_name_and_no_backing_file_are_a_miss() {
        let xml = overlay_xml("/pool/tpl@t-x.qcow2.bak");
        assert!(!backs_onto(&xml, "/pool/tpl@t-x.qcow2").unwrap());
        assert!(!backs_onto(&overlay_xml("/pool/other.qcow2"), "/pool/tpl@t-x.qcow2").unwrap());
        let plain = "<volume><name>a</name><target><path>/pool/a.img</path></target></volume>";
        assert!(!backs_onto(plain, "/pool/tpl@t-x.qcow2").unwrap());
    }

    #[test]
    fn a_chain_of_backing_files_reaches_the_template_at_its_end() {
        let xml = "<volume><name>c</name><backingStore><path>/pool/b.qcow2</path>\
                   <backingStore><path>/pool/tpl@t-x.qcow2</path></backingStore></backingStore></volume>";
        assert!(backs_onto(xml, "/pool/tpl@t-x.qcow2").unwrap());
    }

    #[test]
    fn volume_xml_that_does_not_parse_is_an_error() {
        assert!(backs_onto("<volume><name>", "/pool/a").is_err());
    }

    /// A scratch directory that goes with the test, under the system's temporary directory.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "virtmanager-mcp-tdel-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir.canonicalize().unwrap())
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_backing_path_reached_by_a_symlink_dotdot_or_a_second_directory_is_the_same_file() {
        let scratch = Scratch::new("same-file");
        let root = scratch.0.clone();
        let (real, other_dir) = (root.join("real"), root.join("a"));
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(&other_dir).unwrap();
        let disk = real.join("tpl@t-x.qcow2");
        std::fs::write(&disk, b"qcow2").unwrap();
        std::fs::write(real.join("tpl@t-y.qcow2"), b"qcow2").unwrap();
        // A symlinked directory, and a symlink to the file itself in a second directory.
        std::os::unix::fs::symlink(&real, root.join("link")).unwrap();
        std::os::unix::fs::symlink(&disk, other_dir.join("alias.qcow2")).unwrap();
        let backs = |backing: &Path| {
            backs_onto(
                &overlay_xml(&backing.display().to_string()),
                &disk.display().to_string(),
            )
            .unwrap()
        };
        for same in [
            disk.clone(),
            root.join("link/tpl@t-x.qcow2"),
            root.join("a/../real/tpl@t-x.qcow2"),
            root.join("link/../real/./tpl@t-x.qcow2"),
            other_dir.join("alias.qcow2"),
        ] {
            assert!(
                backs(&same),
                "{} was not read as the template's disk",
                same.display()
            );
        }
        // A different file, a file of that name that does not exist, and a directory with the same tail are no match.
        for different in [
            real.join("tpl@t-y.qcow2"),
            root.join("link/tpl@t-x.qcow2.bak"),
            other_dir.join("tpl@t-x.qcow2"),
            root.join("a/../tpl@t-x.qcow2"),
        ] {
            assert!(
                !backs(&different),
                "{} was read as the template's disk",
                different.display()
            );
        }
    }

    #[test]
    fn the_scan_counts_the_backers_and_names_the_volumes_it_cannot_read() {
        let path = "/pool/tpl@t-x.qcow2";
        let scan = vec![
            scanned("agent-vms", "a.qcow2", &overlay_xml(path)),
            scanned("agent-vms", "b.qcow2", &overlay_xml("/pool/other")),
            scanned("other", "c.qcow2", &overlay_xml(path)),
            Scanned {
                pool: "other".into(),
                volume: "d.img".into(),
                xml: Err("permission denied".into()),
            },
            scanned("other", "e.qcow2", "<volume"),
        ];
        let found = find_backing(&scan, path);
        assert_eq!(found.backers, ["agent-vms/a.qcow2", "other/c.qcow2"]);
        let names: Vec<&str> = found.unreadable.iter().map(|(v, _)| v.as_str()).collect();
        assert_eq!(names, ["other/d.img", "other/e.qcow2"]);
        assert!(found.unreadable[0].1.contains("permission denied"));
    }

    #[test]
    fn a_config_template_is_refused_by_its_name_before_any_call_to_the_pool() {
        let mut config = config();
        config
            .manage
            .templates
            .insert("debian13".into(), config_template("tpl-debian13.qcow2"));
        let fake = ready_template("debian13");
        let err = format!(
            "{:#}",
            run_delete(&fake, &config, "debian13", &nothing_runs, &Probe::free()).unwrap_err()
        );
        assert!(
            err.contains("'debian13'") && err.contains("config"),
            "{err}"
        );
        assert_eq!(fake.calls.get(), 0);
        assert!(fake.deleted().is_empty());
    }

    #[test]
    fn a_name_whose_volumes_a_config_template_uses_is_refused() {
        let mut config = config();
        config
            .manage
            .templates
            .insert("mine".into(), config_template("tpl@t-x.qcow2"));
        let fake = ready_template("t-x");
        let err = format!(
            "{:#}",
            run_delete(&fake, &config, "t-x", &nothing_runs, &Probe::free()).unwrap_err()
        );
        assert!(
            err.contains("'mine'") && err.contains("tpl@t-x.qcow2"),
            "{err}"
        );
        assert_eq!(fake.calls.get(), 0);
    }

    #[test]
    fn a_name_that_is_no_template_name_never_reaches_the_pool_or_yields_a_volume_outside_it() {
        for name in [
            "",
            "../etc",
            "a/b",
            "..",
            "t-x/../../y",
            "T-X",
            "t-x@y",
            "t x",
            "t-x.qcow2",
            "-t",
            "t-x\n",
            "/var/lib/libvirt/images/agent-vms/x",
        ] {
            let fake = ready_template("t-x");
            let err = delete(&fake, name).unwrap_err().to_string();
            assert!(err.contains("template name"), "{name:?}: {err}");
            assert_eq!(fake.calls.get(), 0, "{name:?} reached the pool");
            assert!(fake.deleted().is_empty(), "{name:?} deleted a volume");
        }
        // A name that passes yields four plain names that start with `tpl@` and hold no path separator.
        for name in ["t-x", "a", "debian13-uefi", &"a".repeat(63)] {
            let owned = owned_volumes(name);
            assert_eq!(owned.len(), 4);
            for volume in owned {
                assert!(
                    volume.starts_with("tpl@")
                        && volume.contains(name)
                        && !volume.contains('/')
                        && !volume.contains(".."),
                    "{volume}"
                );
            }
        }
    }

    #[test]
    fn a_template_without_a_record_is_refused_and_the_leftover_volumes_are_named() {
        let fake = Fake::with(&["tpl@t-x.qcow2"]);
        let err = refusal(&fake, "t-x");
        assert!(
            err.contains("no template named 't-x'")
                && err.contains("tpl@t-x.meta")
                && err
                    .contains("virsh -c qemu:///system vol-delete --pool agent-vms tpl@t-x.qcow2"),
            "{err}"
        );
        assert!(fake.deleted().is_empty());
        let none = Fake::default();
        let err = refusal(&none, "t-x");
        assert!(err.contains("no template named 't-x'"), "{err}");
        assert!(!err.contains("vol-delete"), "{err}");
    }

    #[test]
    fn a_ready_template_is_deleted_with_its_record_last() {
        let fake = ready_template("t-x");
        let reply = delete(&fake, "t-x").unwrap();
        assert_eq!(
            fake.deleted(),
            ["tpl@t-x.qcow2", "tpl@t-x.vars", "tpl@t-x.meta"]
        );
        assert!(fake.volumes.borrow().is_empty());
        assert!(
            reply.contains("deleted template 't-x'")
                && reply.contains("tpl@t-x.qcow2")
                && reply.contains("tpl@t-x.meta"),
            "{reply}"
        );
    }

    #[test]
    fn a_raw_template_is_deleted_as_well_and_a_missing_variables_volume_is_no_obstacle() {
        let fake = Fake::with(&["tpl@t-r.img", "tpl@t-r.meta"])
            .record_reads("tpl@t-r.meta", vec![bytes(State::Ready, "id-1")]);
        delete(&fake, "t-r").unwrap();
        assert_eq!(fake.deleted(), ["tpl@t-r.img", "tpl@t-r.meta"]);
    }

    #[test]
    fn a_record_that_names_other_volumes_deletes_only_the_volumes_the_name_derives() {
        let mut hostile = record(State::Ready, "id-1");
        hostile.firmware_code = Some("/etc/passwd".into());
        hostile.vm_uuid = Some("tpl@t-other.qcow2".into());
        hostile.machine = "victim.qcow2".into();
        let fake = Fake::with(&[
            "tpl@t-x.qcow2",
            "tpl@t-x.meta",
            "victim.qcow2",
            "tpl@t-other.qcow2",
            "tpl@t-other.meta",
        ])
        .record_reads("tpl@t-x.meta", vec![record::encode(&hostile).unwrap()]);
        delete(&fake, "t-x").unwrap();
        assert_eq!(fake.deleted(), ["tpl@t-x.qcow2", "tpl@t-x.meta"]);
        assert_eq!(
            *fake.volumes.borrow(),
            ["victim.qcow2", "tpl@t-other.qcow2", "tpl@t-other.meta"]
        );
    }

    #[test]
    fn a_volume_that_backs_onto_the_disk_refuses_the_delete_with_the_count_and_deletes_nothing() {
        let mut fake = ready_template("t-x");
        fake.scanned = vec![
            scanned(
                "agent-vms",
                "t-a.qcow2",
                &overlay_xml("/pool/tpl@t-x.qcow2"),
            ),
            scanned(
                "agent-vms",
                "t-b.qcow2",
                &overlay_xml("/pool/tpl@t-x.qcow2"),
            ),
            scanned(
                "agent-vms",
                "t-c.qcow2",
                &overlay_xml("/pool/tpl@t-y.qcow2"),
            ),
        ];
        let err = refusal(&fake, "t-x");
        assert!(
            err.contains("2 volumes back onto") && err.contains("'t-x'"),
            "{err}"
        );
        // The names go to the log, not to the reply.
        assert!(!err.contains("t-a.qcow2"), "{err}");
        assert!(fake.deleted().is_empty());
        fake.scanned.truncate(1);
        let err = refusal(&fake, "t-x");
        assert!(err.contains("1 volume backs onto"), "{err}");
    }

    #[test]
    fn a_volume_in_another_pool_that_backs_onto_the_disk_refuses_it_too() {
        let mut fake = ready_template("t-x");
        fake.scanned = vec![scanned(
            "elsewhere",
            "o.qcow2",
            &overlay_xml("/pool/tpl@t-x.qcow2"),
        )];
        let err = refusal(&fake, "t-x");
        assert!(err.contains("1 volume backs onto"), "{err}");
        assert!(fake.deleted().is_empty());
    }

    #[test]
    fn a_volume_that_cannot_be_read_refuses_the_delete_and_is_named() {
        let mut fake = ready_template("t-x");
        fake.scanned = vec![
            scanned("agent-vms", "ok.qcow2", &overlay_xml("/pool/other")),
            Scanned {
                pool: "boot-scratch".into(),
                volume: "locked.img".into(),
                xml: Err("permission denied".into()),
            },
        ];
        let err = refusal(&fake, "t-x");
        assert!(
            err.contains("boot-scratch/locked.img") && err.contains("permission denied"),
            "{err}"
        );
        assert!(fake.deleted().is_empty());
    }

    #[test]
    fn a_pool_that_cannot_be_listed_refuses_the_delete() {
        let mut fake = ready_template("t-x");
        fake.scan_error = Some("cannot list the volumes of pool 'p'".into());
        let err = refusal(&fake, "t-x");
        assert!(err.contains("cannot list the volumes of pool 'p'"), "{err}");
        assert!(fake.deleted().is_empty());
    }

    #[test]
    fn a_template_with_no_disk_needs_no_scan_and_is_deleted() {
        let fake = Fake::with(&["tpl@t-broken.meta"])
            .record_reads("tpl@t-broken.meta", vec![vec![b'x'; 65536]]);
        delete(&fake, "t-broken").unwrap();
        assert_eq!(fake.deleted(), ["tpl@t-broken.meta"]);
        assert_eq!(fake.scans.get(), 0);
    }

    #[test]
    fn a_building_record_is_refused_while_an_import_runs_or_the_capture_lock_is_held() {
        let fake = Fake::with(&["tpl@t-x.qcow2", "tpl@t-x.meta"])
            .record_reads("tpl@t-x.meta", vec![bytes(State::Building, "id-1")]);
        let running = |name: &str| name == "t-x";
        let err = format!(
            "{:#}",
            run_delete(&fake, &config(), "t-x", &running, &Probe::free()).unwrap_err()
        );
        assert!(
            err.contains("being imported") && err.contains("transfer_done"),
            "{err}"
        );
        // Another template's import does not count.
        let elsewhere = |name: &str| name == "t-y";
        let held = Probe {
            held: Ok(true),
            ..Probe::free()
        };
        let err = format!(
            "{:#}",
            run_delete(&fake, &config(), "t-x", &elsewhere, &held).unwrap_err()
        );
        assert!(err.contains("being captured"), "{err}");
        let unreadable = Probe {
            held: Err("flock failed"),
            ..Probe::free()
        };
        let err = format!(
            "{:#}",
            run_delete(&fake, &config(), "t-x", &nothing_runs, &unreadable).unwrap_err()
        );
        assert!(
            err.contains("flock failed") && err.contains("capture"),
            "{err}"
        );
        assert!(fake.deleted().is_empty());
        // Both free: the build is over or dead, and the template goes.
        run_delete(&fake, &config(), "t-x", &nothing_runs, &Probe::free()).unwrap();
        assert_eq!(fake.deleted(), ["tpl@t-x.qcow2", "tpl@t-x.meta"]);
    }

    #[test]
    fn a_hold_on_the_name_refuses_a_building_record_before_any_transfer_exists() {
        let fake = Fake::with(&["tpl@t-x.meta"])
            .record_reads("tpl@t-x.meta", vec![bytes(State::Building, "id-1")]);
        let reservations = Reservations::default();
        let hold = reservations
            .reserve_template("t-x", 1 << 20, 1 << 30)
            .unwrap();
        // No transfer entry runs: only the hold stands for the import.
        let under_way = |n: &str| import_under_way(&reservations, &nothing_runs, n);
        let err = format!(
            "{:#}",
            run_delete(&fake, &config(), "t-x", &under_way, &Probe::free()).unwrap_err()
        );
        assert!(err.contains("being imported"), "{err}");
        assert!(fake.deleted().is_empty());
        // Another template's hold does not count, and the transfer's own entry still does.
        let other = Reservations::default();
        let _other = other.reserve_template("t-y", 1 << 20, 1 << 30).unwrap();
        assert!(!import_under_way(&other, &nothing_runs, "t-x"));
        assert!(import_under_way(&other, &|n| n == "t-x", "t-x"));
        // Once the import ends and the hold drops, the same call deletes the template.
        drop(hold);
        run_delete(&fake, &config(), "t-x", &under_way, &Probe::free()).unwrap();
        assert_eq!(fake.deleted(), ["tpl@t-x.meta"]);
    }

    #[test]
    fn a_record_that_does_not_parse_is_treated_as_unfinished_and_still_deleted_once_nothing_builds()
    {
        let fake = Fake::with(&["tpl@t-x.qcow2", "tpl@t-x.meta"])
            .record_reads("tpl@t-x.meta", vec![vec![0; 100]]);
        let running = |name: &str| name == "t-x";
        let err = format!(
            "{:#}",
            run_delete(&fake, &config(), "t-x", &running, &Probe::free()).unwrap_err()
        );
        assert!(err.contains("being imported"), "{err}");
        assert!(fake.deleted().is_empty());
        delete(&fake, "t-x").unwrap();
        assert_eq!(fake.deleted(), ["tpl@t-x.qcow2", "tpl@t-x.meta"]);
    }

    #[test]
    fn a_ready_record_is_deleted_whatever_the_capture_lock_says() {
        let fake = ready_template("t-x");
        let held = Probe {
            held: Ok(true),
            ..Probe::free()
        };
        let running = |_: &str| true;
        run_delete(&fake, &config(), "t-x", &running, &held).unwrap();
        assert_eq!(fake.deleted().len(), 3);
    }

    #[test]
    fn a_lock_path_that_cannot_be_named_leaves_nothing_to_probe() {
        let fake = Fake::with(&["tpl@t-x.meta"])
            .record_reads("tpl@t-x.meta", vec![bytes(State::Building, "id-1")]);
        let blind = Probe {
            held: Err("must not be asked"),
            path: None,
        };
        run_delete(&fake, &config(), "t-x", &nothing_runs, &blind).unwrap();
        assert_eq!(fake.deleted(), ["tpl@t-x.meta"]);
    }

    #[test]
    fn a_record_another_import_claimed_since_is_left_and_no_volume_is_deleted() {
        // The first read, which says what the template is, finds this import's record; the check before the deletes
        // finds the name held by another import.
        let fake = Fake::with(&["tpl@t-x.qcow2", "tpl@t-x.meta"]).record_reads(
            "tpl@t-x.meta",
            vec![bytes(State::Ready, "id-1"), bytes(State::Building, "id-2")],
        );
        let err = refusal(&fake, "t-x");
        assert!(
            err.contains("id-2") && err.contains("another import"),
            "{err}"
        );
        assert!(fake.deleted().is_empty());
    }

    #[test]
    fn a_record_claimed_after_the_volumes_went_is_not_deleted() {
        // Reads: the first, the check before the volumes, then the check before the record.
        let fake = Fake::with(&["tpl@t-x.qcow2", "tpl@t-x.meta"]).record_reads(
            "tpl@t-x.meta",
            vec![
                bytes(State::Ready, "id-1"),
                bytes(State::Ready, "id-1"),
                bytes(State::Building, "id-2"),
            ],
        );
        let err = refusal(&fake, "t-x");
        assert!(
            err.contains("id-2") && err.contains("another import"),
            "{err}"
        );
        assert_eq!(fake.deleted(), ["tpl@t-x.qcow2"]);
        assert!(fake.volumes.borrow().contains(&"tpl@t-x.meta".to_string()));
    }

    #[test]
    fn a_volume_that_cannot_be_deleted_keeps_the_record_and_says_to_call_again() {
        let mut fake = ready_template("t-x");
        fake.stuck = vec!["tpl@t-x.vars".into()];
        let err = refusal(&fake, "t-x");
        assert!(
            err.contains("tpl@t-x.vars")
                && err.contains("libvirt refused")
                && err.contains("template_delete again")
                && err.contains("tpl@t-x.qcow2"),
            "{err}"
        );
        assert_eq!(fake.deleted(), ["tpl@t-x.qcow2"]);
        assert!(fake.volumes.borrow().contains(&"tpl@t-x.meta".to_string()));
        // The call after the cause is fixed finishes the job, though the disk is gone and nothing backs onto it.
        let mut again = fake;
        again.stuck.clear();
        delete(&again, "t-x").unwrap();
        assert!(again.volumes.borrow().is_empty());
    }
}
