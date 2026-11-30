//! Reads the facts `capture::check` decides on from libvirt, and the pure parts of that reading: the VM's definition,
//! the boot disk's volume and its chain, the volumes' modification times and the first bytes of a raw disk.
//!
//! `gather` runs under the management lock and the capture lock. It refreshes the pool first, because the pool lists a
//! volume's backing store from its last scan, and a template's volumes only after one.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use virt::connect::Connect;
use virt::domain::Domain;
use virt::storage_pool::StoragePool;
use virt::storage_vol::StorageVol;
use virt::stream::Stream;

use super::{BootDisk, CaptureFacts, HostProbe, LockProbe, Mark, VmState};
use crate::config::SecureBoot;
use crate::firmware;
use crate::hypervisor::{self, Hypervisor};
use crate::image::QCOW2_MAGIC;
use crate::manage::{self, Owner};
use crate::record::DiskBus;
use crate::volnames;

/// How many bytes of a raw boot disk `gather` reads to look for the qcow2 magic.
const HEAD_LEN: u64 = 4096;

/// The longest backing chain `gather` follows, so that a loop in the volumes ends in a refusal.
const MAX_CHAIN: usize = 32;

/// Where a disk of the definition gets its data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiskSource {
    /// A volume of a pool, as `<source pool=… volume=…/>` names it.
    Volume { pool: String, volume: String },
    /// A file or device path.
    Path(String),
    /// No source, such as an empty CD-ROM drive.
    None,
}

/// One `<disk>` of the definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskDef {
    pub target: String,
    /// `disk` or `cdrom`, and what else libvirt knows.
    pub device: String,
    pub readonly: bool,
    /// The disk's `<boot order=…/>`, when it has one.
    pub boot_order: Option<u32>,
    /// The driver type the definition names, such as `qcow2`.
    pub driver: String,
    pub bus: String,
    pub source: DiskSource,
}

/// What a capture needs of a VM's persistent definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    pub uefi: bool,
    pub machine: String,
    pub windows: bool,
    pub memory_mib: u64,
    pub vcpus: u32,
    pub tpm: bool,
    pub hibernate: bool,
    pub secure_boot: SecureBoot,
    pub disks: Vec<DiskDef>,
    /// What the definition holds that a template record cannot, in words for the reply.
    pub left_out: Vec<String>,
}

fn child<'a, 'i>(node: roxmltree::Node<'a, 'i>, tag: &str) -> Option<roxmltree::Node<'a, 'i>> {
    node.children().find(|n| n.has_tag_name(tag))
}

impl Definition {
    /// Reads the persistent definition `xml`. `recorded` is the Secure Boot mode the owner element holds, which tells
    /// setup mode from on where the definition cannot.
    ///
    /// # Errors
    ///
    /// Fails when the XML does not parse, has no memory or vCPU count, or says nothing about the Secure Boot mode of a
    /// UEFI VM.
    pub fn parse(xml: &str, recorded: Option<SecureBoot>) -> Result<Self> {
        let doc = roxmltree::Document::parse(xml).context("reading the VM's definition")?;
        let root = doc.root_element();
        let os = child(root, "os");
        let uefi = os.is_some_and(|os| {
            os.attribute("firmware") == Some("efi")
                || child(os, "loader").is_some()
                || child(os, "nvram").is_some()
        });
        let machine = os
            .and_then(|os| child(os, "type"))
            .and_then(|t| t.attribute("machine"))
            .unwrap_or_default()
            .to_string();
        let secure_boot = if uefi {
            os.and_then(|os| manage::secure_boot_state(os, recorded))
                .or(recorded)
                .ok_or_else(|| {
                    anyhow!("the definition does not say which Secure Boot mode the UEFI VM has")
                })?
        } else {
            SecureBoot::Off
        };
        let memory_mib = manage::kib_text(xml, "memory")
            .map(|kib| kib / 1024)
            .context("the definition has no <memory>")?;
        let vcpus = child(root, "vcpu")
            .and_then(|v| v.text())
            .and_then(|t| t.trim().parse().ok())
            .context("the definition has no <vcpu> count")?;
        let devices = child(root, "devices");
        let disks = devices
            .map(|d| {
                d.children()
                    .filter(|n| n.has_tag_name("disk"))
                    .map(disk_def)
                    .collect()
            })
            .unwrap_or_default();
        let left_out = devices
            .map(|d| {
                d.children()
                    .filter(|n| n.has_tag_name("hostdev"))
                    .map(|n| {
                        format!(
                            "a host device ({})",
                            n.attribute("type").unwrap_or("of an unknown type")
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            uefi,
            machine,
            windows: child(root, "features").is_some_and(|f| child(f, "hyperv").is_some()),
            memory_mib,
            vcpus,
            tpm: devices.is_some_and(|d| child(d, "tpm").is_some()),
            hibernate: manage::suspends_to_disk(root),
            secure_boot,
            disks,
            left_out,
        })
    }

    /// The targets of the disks the guest can write: every `device='disk'` that is not read-only. CD-ROMs and a
    /// read-only disk, such as the cloud-init seed, do not count.
    pub fn writable_disks(&self) -> Vec<String> {
        self.disks
            .iter()
            .filter(|d| d.device == "disk" && !d.readonly)
            .map(|d| d.target.clone())
            .collect()
    }

    /// The disk the VM boots from: the `device='disk'` with the lowest boot order, else the first one.
    pub fn boot_disk(&self) -> Option<&DiskDef> {
        let disks = self.disks.iter().filter(|d| d.device == "disk");
        let first = disks.clone().next()?;
        disks
            .filter(|d| d.boot_order.is_some())
            .min_by_key(|d| d.boot_order)
            .or(Some(first))
    }
}

fn disk_def(node: roxmltree::Node<'_, '_>) -> DiskDef {
    let source = child(node, "source");
    let src = |name: &str| source.and_then(|s| s.attribute(name)).map(str::to_string);
    let target = child(node, "target");
    DiskDef {
        target: target
            .and_then(|t| t.attribute("dev"))
            .unwrap_or_default()
            .to_string(),
        device: node.attribute("device").unwrap_or("disk").to_string(),
        readonly: child(node, "readonly").is_some(),
        boot_order: child(node, "boot")
            .and_then(|b| b.attribute("order"))
            .and_then(|o| o.parse().ok()),
        driver: child(node, "driver")
            .and_then(|d| d.attribute("type"))
            .unwrap_or_default()
            .to_string(),
        bus: target
            .and_then(|t| t.attribute("bus"))
            .unwrap_or_default()
            .to_string(),
        source: match (
            src("pool"),
            src("volume"),
            src("file").or_else(|| src("dev")),
        ) {
            (Some(pool), Some(volume), _) => DiskSource::Volume { pool, volume },
            (_, _, Some(path)) => DiskSource::Path(path),
            _ => DiskSource::None,
        },
    }
}

/// The bus a template record can hold for the boot disk's bus `word`.
///
/// # Errors
///
/// Fails for a bus other than virtio, SATA and USB.
pub fn disk_bus(word: &str) -> Result<DiskBus> {
    match word {
        "virtio" => Ok(DiskBus::Virtio),
        "sata" => Ok(DiskBus::Sata),
        "usb" => Ok(DiskBus::Usb),
        other => bail!(
            "the boot disk sits on the '{other}' bus, and a template records only virtio, sata and usb"
        ),
    }
}

/// The name of the volume of the disk pool that `source` is. A capture copies only volumes of `manage.disk_pool`, so a
/// disk of another pool or a path elsewhere is refused.
///
/// # Errors
///
/// Fails for a disk with no source, in another pool, or at a path that is not directly in the pool's directory.
pub fn boot_volume_name(
    source: &DiskSource,
    pool_name: &str,
    pool_dir: Option<&Path>,
) -> Result<String> {
    match source {
        DiskSource::Volume { pool, volume } if pool == pool_name => Ok(volume.clone()),
        DiskSource::Volume { pool, .. } => bail!(
            "the boot disk is a volume of the pool '{pool}', not of the disk pool '{pool_name}', so it is not captured"
        ),
        DiskSource::Path(path) => pool_file_name(Path::new(path), pool_dir).ok_or_else(|| {
            anyhow!(
                "the boot disk {path} is not a file directly in the disk pool '{pool_name}', so it is not captured"
            )
        }),
        DiskSource::None => bail!("the boot disk has no source"),
    }
}

/// The name of the volume of the disk pool that the backing file `path` of a chain element is. The chain is read and
/// sized, and a template made from the disk must not depend on a host file or another pool's volume.
///
/// # Errors
///
/// Fails for a path that is not a file directly in the pool's directory.
pub fn chain_volume_name(path: &str, pool_name: &str, pool_dir: Option<&Path>) -> Result<String> {
    pool_file_name(Path::new(path), pool_dir).ok_or_else(|| {
        anyhow!(
            "the boot disk's backing file {path} is not a file directly in the disk pool '{pool_name}', so the disk \
             is not captured"
        )
    })
}

/// The name of the file `path` when it lies directly in `pool_dir`.
fn pool_file_name(path: &Path, pool_dir: Option<&Path>) -> Option<String> {
    match (
        path.parent(),
        path.file_name().and_then(|n| n.to_str()),
        pool_dir,
    ) {
        (Some(dir), Some(name), Some(pool)) if dir == pool => Some(name.to_string()),
        _ => None,
    }
}

/// The `<backingStore><path>` of a volume's XML, `None` when it has none.
///
/// # Errors
///
/// Fails when the XML does not parse.
pub fn backing_path(volume_xml: &str) -> Result<Option<String>> {
    let doc = roxmltree::Document::parse(volume_xml).context("reading the volume's XML")?;
    Ok(child(doc.root_element(), "backingStore")
        .and_then(|b| child(b, "path"))
        .and_then(|p| p.text())
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string))
}

/// The `<target><timestamps><mtime>` of a volume's XML, never the backing store's own times, as libvirt writes it, or `None` when it has none. Two readings are the
/// same time exactly when the texts are equal.
///
/// # Errors
///
/// Fails when the XML does not parse.
pub fn volume_mtime(volume_xml: &str) -> Result<Option<String>> {
    let doc = roxmltree::Document::parse(volume_xml).context("reading the volume's XML")?;
    Ok(child(doc.root_element(), "target")
        .and_then(|t| child(t, "timestamps"))
        .and_then(|t| child(t, "mtime"))
        .and_then(|m| m.text())
        .map(|m| m.trim().to_string()))
}

/// The modification times of the volumes a capture copies, read when it marks the VM and again before it writes
/// `ready`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamps {
    pub disk: Option<String>,
    pub vars: Option<String>,
}

/// The mark of `owner` when it claims the VM at `now`: `None` for a VM without an owner element, without a mark and
/// with a stale one.
///
/// # Errors
///
/// Fails, so that the VM is refused, when the mark cannot be read or its lock cannot be probed.
pub fn live_mark(
    vm: &str,
    owner: Option<&Owner>,
    now: u64,
    probe: &impl LockProbe,
) -> Result<Option<Mark>> {
    let Some(owner) = owner else {
        return Ok(None);
    };
    Ok(manage::read_mark(vm, owner, now, probe)?.and_then(|(mark, live)| live.then_some(mark)))
}

/// What `gather` read.
#[derive(Debug)]
pub struct Gathered {
    pub facts: CaptureFacts,
    pub definition: Definition,
    /// The VM's UUID, which the record repeats.
    pub uuid: String,
    /// The name of the boot disk's volume in the disk pool.
    pub boot_volume: Option<String>,
    pub stamps: Stamps,
}

/// Reads the facts about capturing `dom` as template `name`, on the shared connection.
///
/// # Errors
///
/// Fails when libvirt cannot be read, the pool cannot be refreshed, the capture mark of the VM cannot be read, or the
/// boot disk is not a volume of the disk pool. A fact that `check` can refuse is not an error here.
pub fn gather(hv: &Hypervisor, dom: &Domain, name: &str) -> Result<Gathered> {
    let vm = dom.get_name()?;
    let xml = manage::inactive_xml(dom)?;
    let owner = manage::owner_in_domain_xml(&xml)?;
    let live_mark = live_mark(&vm, owner.as_ref(), manage::now_epoch(), &HostProbe)?;
    let definition = Definition::parse(&xml, owner.as_ref().and_then(|o| o.secure_boot))?;
    let state = if dom.is_active()? {
        VmState::Other(hypervisor::state_name(dom).to_string())
    } else {
        VmState::ShutOff
    };
    let m = &hv.config.manage;
    let (pool_facts, boot, boot_volume, stamps, vars_present, libvirt_version) =
        hv.with_conn(|conn| {
            let pool_facts = manage::import::read_pool(hv, conn)?;
            let pool = manage::disk_pool(conn, m)?;
            let pool_dir = manage::pool_dir(&pool)?;
            let vars = volnames::vars_name(&vm);
            let vars_vol = StorageVol::lookup_by_name(&pool, &vars).ok();
            let vars_stamp = vars_vol
                .as_ref()
                .map(|v| volume_mtime(&v.get_xml_desc(0)?))
                .transpose()?
                .flatten();
            let mut boot = None;
            let mut boot_volume = None;
            let mut disk_stamp = None;
            if let Some(def) = definition.boot_disk() {
                let volume = boot_volume_name(&def.source, &m.disk_pool, pool_dir.as_deref())?;
                let vol = StorageVol::lookup_by_name(&pool, &volume).map_err(|e| {
                    anyhow!(
                        "cannot find the boot disk's volume '{volume}': {}",
                        e.message()
                    )
                })?;
                let vol_xml = vol.get_xml_desc(0)?;
                let capacity = vol.get_info()?.capacity;
                let qcow2_magic = def.driver == "raw"
                    && read_head(conn, &vol, HEAD_LEN)?.starts_with(&QCOW2_MAGIC);
                disk_stamp = volume_mtime(&vol_xml)?;
                boot = Some(BootDisk {
                    target: def.target.clone(),
                    definition_format: def.driver.clone(),
                    volume_format: manage::volume_format(&vol_xml)?,
                    qcow2_magic,
                    capacity,
                    allocated: chain_allocation(
                        &pool,
                        &m.disk_pool,
                        pool_dir.as_deref(),
                        &vol,
                        &vol_xml,
                    )?,
                });
                boot_volume = Some(volume);
            }
            Ok((
                pool_facts,
                boot,
                boot_volume,
                Stamps {
                    disk: disk_stamp,
                    vars: vars_stamp,
                },
                vars_vol.is_some(),
                conn.get_lib_version()?,
            ))
        })?;
    let code_sha256 = owner
        .as_ref()
        .and_then(|o| o.firmware_code.as_deref())
        .and_then(|code| firmware::sha256_file(Path::new(code)).ok());
    let facts = CaptureFacts {
        vm,
        name: name.to_string(),
        owner,
        live_mark,
        state,
        uefi: definition.uefi,
        vars_present,
        code_sha256,
        writable_disks: definition.writable_disks(),
        boot,
        pool: pool_facts,
        name_held: hv.image_reservations.holds_template(name),
        template_bytes: hv.image_reservations.template_bytes(),
        libvirt_version,
    };
    Ok(Gathered {
        facts,
        definition,
        uuid: dom.get_uuid_string()?,
        boot_volume,
        stamps,
    })
}

/// The bytes allocated to `vol` and every volume of its backing chain, which a standalone copy may take at most. Every
/// element of the chain must be a volume of `pool`.
fn chain_allocation(
    pool: &StoragePool,
    pool_name: &str,
    pool_dir: Option<&Path>,
    vol: &StorageVol,
    xml: &str,
) -> Result<u64> {
    let mut total = vol.get_info()?.allocation;
    let mut next = backing_path(xml)?;
    for _ in 0..MAX_CHAIN {
        let Some(path) = next else {
            return Ok(total);
        };
        let name = chain_volume_name(&path, pool_name, pool_dir)?;
        let backing = StorageVol::lookup_by_name(pool, &name).map_err(|e| {
            anyhow!(
                "cannot read the backing file {path} of the boot disk, so its size is unknown: {}",
                e.message()
            )
        })?;
        total = total.saturating_add(backing.get_info()?.allocation);
        next = backing_path(&backing.get_xml_desc(0)?)?;
    }
    bail!("the boot disk's backing chain is longer than {MAX_CHAIN} volumes")
}

/// The first `len` bytes of `vol`, through a download stream that every error path aborts, because `Stream` panics on
/// drop when freeing an unfinished stream fails.
fn read_head(conn: &Connect, vol: &StorageVol, len: u64) -> Result<Vec<u8>> {
    let stream = Stream::new(conn, 0).map_err(|e| anyhow!("{}", e.message()))?;
    if let Err(e) = vol.download(&stream, 0, len, 0) {
        let _ = stream.abort();
        bail!("cannot read the start of the boot disk: {}", e.message());
    }
    let mut head = Vec::new();
    let mut buf = vec![0; 4096];
    while (head.len() as u64) < len {
        match stream.recv(&mut buf) {
            Ok(0) => break,
            Ok(n) => head.extend_from_slice(&buf[..n]),
            Err(e) => {
                let _ = stream.abort();
                bail!("cannot read the start of the boot disk: {}", e.message());
            }
        }
    }
    // The download may hold more than `len`, and the stream is not at its end, so it is aborted, not finished.
    let _ = stream.abort();
    head.truncate(usize::try_from(len).unwrap_or(usize::MAX));
    Ok(head)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A definition like the ones `create_vm` writes: a boot disk, a read-only seed disk and a CD-ROM.
    fn xml(extra_devices: &str, os: &str) -> String {
        format!(
            "<domain type='kvm'><name>t-x</name><memory unit='KiB'>1048576</memory><vcpu placement='static'>2</vcpu>\
             {os}<features><acpi/></features>\
             <devices>\
             <disk type='file' device='disk'><driver name='qemu' type='qcow2'/><source file='/pool/t-x.qcow2'/>\
             <target dev='vda' bus='virtio'/><boot order='1'/></disk>\
             <disk type='file' device='disk'><driver name='qemu' type='raw'/><source file='/pool/t-x-seed.img'/>\
             <target dev='vdb' bus='virtio'/><readonly/></disk>\
             <disk type='file' device='cdrom'><driver name='qemu' type='raw'/><target dev='sda' bus='sata'/>\
             <readonly/></disk>{extra_devices}</devices></domain>"
        )
    }

    const BIOS: &str = "<os><type arch='x86_64' machine='pc-q35-9.2'>hvm</type></os>";
    const UEFI: &str = "<os firmware='efi'><type arch='x86_64' machine='pc-q35-9.2'>hvm</type>\
         <firmware><feature enabled='no' name='enrolled-keys'/><feature enabled='yes' name='secure-boot'/></firmware>\
         <loader secure='yes'/><nvram>/pool/t-x.vars</nvram></os>";

    fn parse(extra: &str, os: &str) -> Definition {
        Definition::parse(&xml(extra, os), None).unwrap()
    }

    #[test]
    fn cdroms_and_read_only_disks_are_no_writable_disk_and_a_second_writable_disk_is() {
        let d = parse("", BIOS);
        assert_eq!(d.writable_disks(), ["vda"]);
        let second = "<disk type='file' device='disk'><driver name='qemu' type='qcow2'/>\
             <source file='/pool/t-x-extra.qcow2'/><target dev='vdc' bus='virtio'/></disk>";
        assert_eq!(parse(second, BIOS).writable_disks(), ["vda", "vdc"]);
        // A CD-ROM drive is read-only whether or not its definition says so.
        let bare_cdrom = "<disk type='file' device='cdrom'><target dev='sdb' bus='sata'/></disk>";
        assert_eq!(parse(bare_cdrom, BIOS).writable_disks(), ["vda"]);
        // A VM whose only disk is read-only has none, and `boot_disk` still names it, so `check` refuses a VM with
        // no writable disk.
        let ro = "<domain><memory>1048576</memory><vcpu>1</vcpu><os><type machine='q35'>hvm</type></os><devices>\
             <disk type='file' device='disk'><driver type='raw'/><source file='/pool/a.img'/>\
             <target dev='vda' bus='virtio'/><readonly/></disk></devices></domain>";
        let d = Definition::parse(ro, None).unwrap();
        assert!(d.writable_disks().is_empty());
        assert_eq!(d.boot_disk().unwrap().target, "vda");
    }

    #[test]
    fn the_boot_disk_is_the_lowest_boot_order_among_disks_and_never_a_cdrom() {
        let d = parse("", BIOS);
        assert_eq!(d.boot_disk().unwrap().target, "vda");
        // No boot order anywhere: the first disk. A CD-ROM never counts.
        let plain = xml("", BIOS).replace("<boot order='1'/>", "");
        let d = Definition::parse(&plain, None).unwrap();
        assert_eq!(d.boot_disk().unwrap().target, "vda");
        // Among disks with an order, the lowest wins, and a disk with one beats an earlier one without.
        let ordered = xml("", BIOS)
            .replace("<boot order='1'/>", "<boot order='5'/>")
            .replace(
                "<readonly/></disk><disk type='file' device='cdrom'",
                "<boot order='3'/><readonly/></disk><disk type='file' device='cdrom'",
            );
        let d = Definition::parse(&ordered, None).unwrap();
        assert_eq!(d.boot_disk().unwrap().target, "vdb");
        let cdrom_only = "<domain><memory>1048576</memory><vcpu>1</vcpu><os><type machine='q35'>hvm</type></os><devices>\
             <disk type='file' device='cdrom'><target dev='sda' bus='sata'/></disk></devices></domain>";
        assert!(
            Definition::parse(cdrom_only, None)
                .unwrap()
                .boot_disk()
                .is_none()
        );
    }

    #[test]
    fn the_definition_gives_the_hardware_the_record_takes() {
        let d = parse(
            "<tpm model='tpm-crb'><backend type='emulator'/></tpm>",
            BIOS,
        );
        assert!(!d.uefi && d.tpm && !d.windows && !d.hibernate);
        assert_eq!((d.memory_mib, d.vcpus), (1024, 2));
        assert_eq!(d.machine, "pc-q35-9.2");
        assert_eq!(d.secure_boot, SecureBoot::Off);
        let boot = d.boot_disk().unwrap();
        assert_eq!(
            (boot.driver.as_str(), boot.bus.as_str()),
            ("qcow2", "virtio")
        );
        assert_eq!(boot.source, DiskSource::Path("/pool/t-x.qcow2".to_string()));
        let win = xml("", BIOS)
            .replace(
                "<acpi/>",
                "<acpi/><hyperv mode='custom'><relaxed state='on'/></hyperv>",
            )
            .replace(
                "</devices>",
                "</devices><pm><suspend-to-disk enabled='yes'/></pm>",
            );
        let d = Definition::parse(&win, None).unwrap();
        assert!(d.windows && d.hibernate);
    }

    #[test]
    fn a_uefi_definition_reads_firmware_and_the_secure_boot_mode() {
        let d = parse("", UEFI);
        assert!(d.uefi);
        // Secure Boot without enrolled keys is setup mode.
        assert_eq!(d.secure_boot, SecureBoot::Setup);
        let no_features = "<os><type machine='pc-q35-9.2'>hvm</type><loader readonly='yes' type='pflash'>/code.fd</loader>\
             <nvram>/pool/t-x.vars</nvram></os>";
        // A loader named by path alone says nothing, so the owner element's word decides, and with none the
        // definition is refused.
        let doc = xml("", no_features);
        assert_eq!(
            Definition::parse(&doc, Some(SecureBoot::Off))
                .unwrap()
                .secure_boot,
            SecureBoot::Off
        );
        let err = Definition::parse(&doc, None).unwrap_err();
        assert!(format!("{err:#}").contains("Secure Boot mode"), "{err:#}");
    }

    #[test]
    fn a_host_device_is_left_out_and_named() {
        let d = parse(
            "<hostdev mode='subsystem' type='usb' managed='yes'><source><vendor id='0x1'/></source></hostdev>",
            BIOS,
        );
        assert_eq!(d.left_out, ["a host device (usb)"]);
        assert!(parse("", BIOS).left_out.is_empty());
    }

    #[test]
    fn a_definition_without_memory_or_vcpus_is_refused() {
        let no_memory = xml("", BIOS).replace("<memory unit='KiB'>1048576</memory>", "");
        assert!(Definition::parse(&no_memory, None).is_err());
        let no_vcpu = xml("", BIOS).replace("<vcpu placement='static'>2</vcpu>", "");
        assert!(Definition::parse(&no_vcpu, None).is_err());
    }

    #[test]
    fn a_template_records_the_virtio_sata_and_usb_buses_only() {
        assert_eq!(disk_bus("virtio").unwrap(), DiskBus::Virtio);
        assert_eq!(disk_bus("sata").unwrap(), DiskBus::Sata);
        assert_eq!(disk_bus("usb").unwrap(), DiskBus::Usb);
        assert!(format!("{:#}", disk_bus("ide").unwrap_err()).contains("'ide'"));
    }

    #[test]
    fn only_a_volume_of_the_disk_pool_is_the_boot_volume() {
        let dir = PathBuf::from("/var/lib/pool");
        let volume = |pool: &str| DiskSource::Volume {
            pool: pool.into(),
            volume: "t-x.qcow2".into(),
        };
        assert_eq!(
            boot_volume_name(&volume("agent-vms"), "agent-vms", Some(&dir)).unwrap(),
            "t-x.qcow2"
        );
        let other = boot_volume_name(&volume("images"), "agent-vms", Some(&dir)).unwrap_err();
        assert!(format!("{other:#}").contains("'images'"), "{other:#}");
        let path = |p: &str| DiskSource::Path(p.into());
        assert_eq!(
            boot_volume_name(&path("/var/lib/pool/t-x.qcow2"), "agent-vms", Some(&dir)).unwrap(),
            "t-x.qcow2"
        );
        for outside in [
            "/elsewhere/t-x.qcow2",
            "/var/lib/pool/sub/t-x.qcow2",
            "/var/lib/pool/../t-x.qcow2",
        ] {
            let err = boot_volume_name(&path(outside), "agent-vms", Some(&dir)).unwrap_err();
            assert!(
                format!("{err:#}").contains("not a file directly in"),
                "{outside}: {err:#}"
            );
        }
        assert!(boot_volume_name(&path("/var/lib/pool/t-x.qcow2"), "agent-vms", None).is_err());
        assert!(boot_volume_name(&DiskSource::None, "agent-vms", Some(&dir)).is_err());
    }

    #[test]
    fn a_backing_file_of_the_chain_must_be_a_volume_of_the_disk_pool() {
        let dir = PathBuf::from("/var/lib/pool");
        assert_eq!(
            chain_volume_name("/var/lib/pool/base.qcow2", "agent-vms", Some(&dir)).unwrap(),
            "base.qcow2"
        );
        // The disk is in the pool, but its backing file is a host file or another pool's volume, which the capture
        // would read and size, and a template must not depend on.
        for outside in [
            "/etc/shadow",
            "/var/lib/other-pool/base.qcow2",
            "/var/lib/pool/sub/base.qcow2",
            "/var/lib/pool/../base.qcow2",
        ] {
            let err = chain_volume_name(outside, "agent-vms", Some(&dir)).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains(outside) && msg.contains("'agent-vms'"),
                "{outside}: {msg}"
            );
        }
        assert!(chain_volume_name("/var/lib/pool/base.qcow2", "agent-vms", None).is_err());
    }

    #[test]
    fn a_volume_xml_gives_its_backing_path_and_its_mtime() {
        // The shape libvirt 12 writes: the volume's own times are under <target>, and the backing store lists its own.
        let overlay = "<volume type='file'><name>a</name><backingStore><path>/pool/base.qcow2</path>\
             <format type='qcow2'/><timestamps><atime>9.9</atime><mtime>9.8</mtime></timestamps></backingStore>\
             <target><path>/pool/a.qcow2</path><format type='qcow2'/><timestamps><atime>1.1</atime>\
             <mtime>1795548189.254</mtime><ctime>2.2</ctime></timestamps></target></volume>";
        assert_eq!(
            backing_path(overlay).unwrap().as_deref(),
            Some("/pool/base.qcow2")
        );
        assert_eq!(
            volume_mtime(overlay).unwrap().as_deref(),
            Some("1795548189.254")
        );
        let flat = "<volume><name>a</name><backingStore><format type='qcow2'/></backingStore><target/></volume>";
        assert_eq!(backing_path(flat).unwrap(), None);
        assert_eq!(volume_mtime(flat).unwrap(), None);
        assert!(backing_path("<volume").is_err() && volume_mtime("<volume").is_err());
    }

    struct Fixed(bool);

    impl LockProbe for Fixed {
        fn uid(&self) -> u32 {
            1000
        }
        fn lock_path(&self, template: &str) -> Option<PathBuf> {
            super::super::lock_path(Some("/home/me".into()), template)
        }
        fn held(&self, _path: &Path) -> Result<bool> {
            Ok(self.0)
        }
    }

    fn marked(value: &str) -> Owner {
        Owner {
            capturing: Some(value.to_string()),
            ..Owner::default()
        }
    }

    fn mark_value() -> String {
        Mark {
            template: "t-base".into(),
            capture_id: "0b9f6c2e".into(),
            started: 1_000_000,
            uid: 1000,
            lock_path: super::super::lock_path(Some("/home/me".into()), "t-base").unwrap(),
        }
        .encode()
    }

    #[test]
    fn gather_refuses_a_mark_it_cannot_read_and_keeps_only_a_live_one() {
        let now = 1_000_100;
        // Unreadable: refused, because it cannot be called stale.
        let err = live_mark("t-x", Some(&marked("garbage")), now, &Fixed(false)).unwrap_err();
        assert!(
            format!("{err:#}").contains("unreadable capture mark"),
            "{err:#}"
        );
        // A probe that cannot tell refuses too.
        struct Blind;
        impl LockProbe for Blind {
            fn uid(&self) -> u32 {
                1000
            }
            fn lock_path(&self, template: &str) -> Option<PathBuf> {
                super::super::lock_path(Some("/home/me".into()), template)
            }
            fn held(&self, _path: &Path) -> Result<bool> {
                bail!("flock failed")
            }
        }
        let err = live_mark("t-x", Some(&marked(&mark_value())), now, &Blind).unwrap_err();
        assert!(format!("{err:#}").contains("still running"), "{err:#}");
        // Live while the lock is held, stale when it is free, none for no mark or no owner element.
        let live = live_mark("t-x", Some(&marked(&mark_value())), now, &Fixed(true)).unwrap();
        assert_eq!(live.unwrap().template, "t-base");
        assert!(
            live_mark("t-x", Some(&marked(&mark_value())), now, &Fixed(false))
                .unwrap()
                .is_none()
        );
        assert!(
            live_mark("t-x", Some(&Owner::default()), now, &Fixed(true))
                .unwrap()
                .is_none()
        );
        assert!(live_mark("t-x", None, now, &Fixed(true)).unwrap().is_none());
    }
}
