//! Finding templates: the one place that answers which templates exist and whether one is usable.
//!
//! Every template question goes through here: the tool gates, the startup log of template problems, the lookup when a
//! VM is created or reset, and the expiry sweep's gate. Today the only templates are the config's `manage.templates`.
//! This module is the only code outside `config.rs` that reads them, so a second source joins here.

use anyhow::{Context, Result, anyhow, bail};
use virt::connect::Connect;
use virt::storage_vol::StorageVol;
use virt::sys;

use crate::config::{Firmware, GuestOs, Manage, SecureBoot, Seed, Template};
use crate::manage::{
    check_memory, check_secure_boot, check_vcpus, disk_pool, parse_disks, uses_volume,
    volume_format,
};
use crate::seed;

/// Where a template is defined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// An entry of `manage.templates`.
    Config,
}

/// The format of a template's volume, which its overlays name as their backing format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskFormat {
    Qcow2,
    Raw,
}

impl DiskFormat {
    /// The format libvirt reports for a volume, if a template may have it.
    ///
    /// # Errors
    ///
    /// Fails for any format but qcow2 and raw.
    pub fn of_volume(format: &str) -> Result<Self> {
        match format {
            "qcow2" => Ok(Self::Qcow2),
            "raw" => Ok(Self::Raw),
            other => bail!("the format is {other}, not qcow2 or raw"),
        }
    }

    /// The word libvirt's XML uses.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Qcow2 => "qcow2",
            Self::Raw => "raw",
        }
    }
}

/// A template that passed its checks.
pub struct Resolved {
    #[expect(dead_code, reason = "first reader: unit 13")]
    pub origin: Origin,
    /// What the template records: its operating system, firmware, Secure Boot mode and description.
    pub spec: Template,
    /// The hardware the template records, which a new VM takes as its defaults.
    pub hardware: Hardware,
    /// Host path of the template's disk.
    pub path: String,
    /// Format of the disk, which a VM's overlay names as its backing format.
    pub format: DiskFormat,
    /// Virtual size of the disk in bytes.
    pub capacity: u64,
    /// Whether a new VM gets a seed disk.
    pub seed: Seed,
    /// The cloud-config for a new VM's seed. Empty when `seed` is `None`, which has no user data.
    pub user_data: String,
}

/// Whether any template source exists: a config template, or agents may make their own.
pub fn has_source(m: &Manage) -> bool {
    m.agent_templates || !m.templates.is_empty()
}

/// The names of the templates the config defines, in order.
pub fn names(m: &Manage) -> impl Iterator<Item = &str> {
    m.templates.keys().map(String::as_str)
}

/// Finds template `name` and checks it as the design requires on every use: its volume is a qcow2 in the disk pool
/// that no domain uses as a disk, and its user data, if any, is readable cloud-config that fits the seed. The volume
/// is a qcow2 or a raw file.
pub fn resolve(conn: &Connect, m: &Manage, name: &str) -> Result<Resolved> {
    let t = m
        .templates
        .get(name)
        .ok_or_else(|| anyhow!("no template named '{name}'; list_templates shows them"))?;
    let pool = disk_pool(conn, m)?;
    let vol = StorageVol::lookup_by_name(&pool, &t.volume).map_err(|e| {
        anyhow!(
            "template volume '{}' is not in pool '{}': {}",
            t.volume,
            m.disk_pool,
            e.message()
        )
    })?;
    let format = DiskFormat::of_volume(&volume_format(&vol.get_xml_desc(0)?)?)
        .with_context(|| format!("template volume '{}'", t.volume))?;
    let path = vol.get_path()?;
    for dom in conn.list_all_domains(0)? {
        // The live XML too, for a disk hot-plugged into a running VM only. A domain that went away after the
        // listing has no disks left; its error would name it to the agent, so it is logged and skipped.
        let mut disks = Vec::new();
        let mut views = vec![sys::VIR_DOMAIN_XML_INACTIVE];
        if dom.is_active().unwrap_or(false) {
            views.push(0);
        }
        for flags in views {
            match dom.get_xml_desc(flags) {
                Ok(xml) => disks.extend(parse_disks(&xml)?),
                Err(e) => tracing::warn!("template check skipped a VM: {}", e.message()),
            }
        }
        if uses_volume(&disks, &path, &m.disk_pool, &t.volume) {
            // The VM may be one the agent cannot see, so its name goes to the log only.
            tracing::warn!(
                "template '{name}': volume '{}' is a disk of VM '{}'",
                t.volume,
                dom.get_name().unwrap_or_default()
            );
            bail!(
                "template volume '{}' is attached to a VM as a disk, and a template must never be; the server log \
                 names the VM",
                t.volume
            );
        }
    }
    let seed_choice = t.seed();
    let user_data = match (seed_choice, &t.user_data) {
        (Seed::None, _) => String::new(),
        (Seed::Nocloud, Some(file)) => std::fs::read_to_string(file).map_err(|e| {
            tracing::warn!("template '{name}': cannot read user data {}: {e}", file.display());
            anyhow!("the user data file of template '{name}' cannot be read; the server log has the reason")
        })?,
        (Seed::Nocloud, None) => format!("{}\n", seed::CLOUD_CONFIG_HEADER),
    };
    if seed_choice == Seed::Nocloud {
        seed::check_user_data(&user_data)
            .with_context(|| format!("user data of template '{name}'"))?;
    }
    Ok(Resolved {
        origin: Origin::Config,
        spec: t.clone(),
        hardware: Hardware::of(t),
        path,
        format,
        capacity: vol.get_info()?.capacity,
        seed: seed_choice,
        user_data,
    })
}

/// Hardware a template records. A VM made from it takes these values unless the call says otherwise.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Hardware {
    /// `None` takes the default.
    pub memory_mib: Option<u64>,
    /// `None` takes the default.
    pub vcpus: Option<u32>,
    pub tpm: bool,
    pub hibernate: bool,
}

impl Hardware {
    /// What a config template records.
    pub fn of(t: &Template) -> Self {
        Self {
            memory_mib: t.memory_mib,
            vcpus: t.vcpus,
            tpm: t.tpm,
            hibernate: t.hibernate,
        }
    }
}

/// What a call to create a VM from a template chooses itself. `None` takes the template's value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Overrides {
    pub vcpus: Option<u32>,
    pub memory_mib: Option<u64>,
    pub firmware: Option<Firmware>,
    pub secure_boot: Option<SecureBoot>,
    pub tpm: Option<bool>,
    pub hibernate: Option<bool>,
}

/// The hardware a new VM gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice {
    pub vcpus: u32,
    pub memory_mib: u64,
    pub uefi: bool,
    pub secure_boot: SecureBoot,
    pub tpm: bool,
    pub hibernate: bool,
}

/// vCPUs and memory of a VM made from a template that records neither, within the configured limits.
const DEFAULT_VCPUS: u32 = 2;
const DEFAULT_MEMORY_MIB: u64 = 1024;

/// Decides the hardware of a VM made from template `name`: the call's choice, else the template's record, else the
/// default. A firmware and Secure Boot choice is open for a config template. A recorded value above a current limit
/// refuses the call and names the limit, rather than shrinking the VM.
///
/// # Errors
///
/// Fails when a value is above a limit or Secure Boot is off or in setup mode without UEFI.
pub fn choose(
    m: &Manage,
    name: &str,
    spec: &Template,
    hw: &Hardware,
    o: &Overrides,
) -> Result<Choice> {
    let vcpus = match (o.vcpus, hw.vcpus) {
        (Some(n), _) => {
            check_vcpus(m, n)?;
            n
        }
        (None, Some(n)) if n > m.max_vcpus => {
            bail!(
                "template '{name}' records {n} vCPUs, above manage.max_vcpus = {}",
                m.max_vcpus
            )
        }
        (None, Some(n)) => n,
        (None, None) => DEFAULT_VCPUS.min(m.max_vcpus),
    };
    let memory_mib = match (o.memory_mib, hw.memory_mib) {
        (Some(mib), _) => {
            check_memory(m, mib)?;
            mib
        }
        (None, Some(mib)) => {
            if mib > m.max_memory_mib {
                bail!(
                    "template '{name}' records {mib} MiB, above manage.max_memory_mib = {}",
                    m.max_memory_mib
                );
            }
            if let Some(cap) = m.max_total_memory_mib
                && mib > cap
            {
                bail!(
                    "template '{name}' records {mib} MiB, above manage.max_total_memory_mib = {cap}"
                );
            }
            mib
        }
        (None, None) => DEFAULT_MEMORY_MIB
            .min(m.max_memory_mib)
            .min(m.max_total_memory_mib.unwrap_or(u64::MAX)),
    };
    let uefi = o.firmware.unwrap_or(spec.firmware) == Firmware::Uefi;
    let secure_boot = o.secure_boot.unwrap_or(if uefi {
        spec.secure_boot
    } else {
        SecureBoot::On
    });
    check_secure_boot(uefi, secure_boot)?;
    Ok(Choice {
        vcpus,
        memory_mib,
        uefi,
        secure_boot,
        tpm: o.tpm.unwrap_or(hw.tpm),
        hibernate: o.hibernate.unwrap_or(hw.hibernate),
    })
}

/// The capacity of a new VM's disk: the size asked for, never less than the template's.
pub fn disk_capacity(requested_gib: Option<u64>, template_bytes: u64) -> u64 {
    requested_gib.map_or(0, |gib| gib << 30).max(template_bytes)
}

/// One template as `list_templates` shows it, with the number of VMs made from it.
pub fn describe(
    name: &str,
    spec: &Template,
    hw: &Hardware,
    vms_using_it: usize,
) -> serde_json::Value {
    let uefi = spec.firmware == Firmware::Uefi;
    serde_json::json!({
        "name": name,
        "description": spec.description,
        "os": match spec.os { GuestOs::Linux => "linux", GuestOs::Windows => "windows" },
        "firmware": if uefi { "uefi" } else { "bios" },
        "secure_boot": uefi && spec.secure_boot == SecureBoot::On,
        "secure_boot_mode": if uefi { spec.secure_boot.as_str() } else { "off" },
        "tpm": hw.tpm,
        "hibernate": hw.hibernate,
        "seed": spec.seed().as_str(),
        "memory_mib": hw.memory_mib,
        "vcpus": hw.vcpus,
        "vms_using_it": vms_using_it,
    })
}

/// A volume the guard below may delete.
pub trait Deletable {
    /// Deletes the volume; a failure is ignored, because the guard runs while another error is on its way out.
    fn delete_now(&self);
}

impl Deletable for StorageVol {
    fn delete_now(&self) {
        let _ = self.delete(0);
    }
}

/// The volumes a create made so far. Dropping the guard deletes them, newest first, so a step that fails with `?`
/// leaves nothing behind; `keep` ends the duty once the VM is defined.
pub struct Made<T: Deletable> {
    items: Vec<T>,
}

impl<T: Deletable> Made<T> {
    pub fn new() -> Self {
        Self { items: Vec::new() }
    }

    /// Takes over a volume that now exists, and lends it back.
    pub fn add(&mut self, item: T) -> &T {
        self.items.push(item);
        self.items.last().expect("an item was just pushed")
    }

    /// Ends the duty to delete: the volumes belong to a VM now.
    pub fn keep(mut self) {
        self.items.clear();
    }
}

impl<T: Deletable> Drop for Made<T> {
    fn drop(&mut self) {
        for item in self.items.iter().rev() {
            item.delete_now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_template() -> Manage {
        let mut m = Manage::default();
        m.templates.insert(
            "debian13".into(),
            toml::from_str::<Template>("volume = 'tpl.qcow2'").unwrap(),
        );
        m
    }

    #[test]
    fn a_source_is_a_config_template_or_the_agent_switch() {
        let mut m = Manage::default();
        assert!(!has_source(&m));
        m.agent_templates = true;
        assert!(has_source(&m));
        assert!(has_source(&with_template()));
    }

    #[test]
    fn names_lists_the_config_templates_in_order() {
        let mut m = with_template();
        m.templates.insert(
            "alpine".into(),
            toml::from_str::<Template>("volume = 'a.qcow2'").unwrap(),
        );
        assert_eq!(names(&m).collect::<Vec<_>>(), ["alpine", "debian13"]);
        assert_eq!(names(&Manage::default()).count(), 0);
    }

    fn tpl(extra: &str) -> Template {
        toml::from_str(&format!("volume = 'tpl.qcow2'\n{extra}")).unwrap()
    }

    fn limits() -> Manage {
        Manage {
            max_vcpus: 4,
            max_memory_mib: 4096,
            ..Manage::default()
        }
    }

    fn pick(m: &Manage, t: &Template, o: &Overrides) -> Result<Choice> {
        choose(m, "win", t, &Hardware::of(t), o)
    }

    #[test]
    fn a_template_that_records_nothing_gets_the_defaults_within_the_limits() {
        let t = tpl("");
        let c = pick(&limits(), &t, &Overrides::default()).unwrap();
        assert_eq!(
            c,
            Choice {
                vcpus: 2,
                memory_mib: 1024,
                uefi: false,
                secure_boot: SecureBoot::On,
                tpm: false,
                hibernate: false,
            }
        );
        // A limit below the default lowers it.
        let tight = Manage {
            max_vcpus: 1,
            max_memory_mib: 512,
            max_total_memory_mib: Some(400),
            ..Manage::default()
        };
        let c = pick(&tight, &t, &Overrides::default()).unwrap();
        assert_eq!((c.vcpus, c.memory_mib), (1, 400));
    }

    #[test]
    fn a_vm_takes_what_the_template_records() {
        let t =
            tpl("memory_mib = 3072\nvcpus = 3\ntpm = true\nhibernate = true\nfirmware = 'uefi'");
        let c = pick(&limits(), &t, &Overrides::default()).unwrap();
        assert_eq!(
            (
                c.vcpus,
                c.memory_mib,
                c.tpm,
                c.hibernate,
                c.uefi,
                c.secure_boot
            ),
            (3, 3072, true, true, true, SecureBoot::On)
        );
    }

    #[test]
    fn a_call_overrides_every_recorded_value() {
        let t =
            tpl("memory_mib = 3072\nvcpus = 3\ntpm = true\nhibernate = true\nfirmware = 'uefi'");
        let o = Overrides {
            vcpus: Some(1),
            memory_mib: Some(512),
            firmware: Some(Firmware::Bios),
            secure_boot: None,
            tpm: Some(false),
            hibernate: Some(false),
        };
        let c = pick(&limits(), &t, &o).unwrap();
        assert_eq!(
            (
                c.vcpus,
                c.memory_mib,
                c.tpm,
                c.hibernate,
                c.uefi,
                c.secure_boot
            ),
            (1, 512, false, false, false, SecureBoot::On)
        );
        // An override can also switch what the template leaves off.
        let plain = tpl("");
        let o = Overrides {
            tpm: Some(true),
            hibernate: Some(true),
            firmware: Some(Firmware::Uefi),
            secure_boot: Some(SecureBoot::Setup),
            ..Overrides::default()
        };
        let c = pick(&limits(), &plain, &o).unwrap();
        assert_eq!(
            (c.tpm, c.hibernate, c.uefi, c.secure_boot),
            (true, true, true, SecureBoot::Setup)
        );
    }

    #[test]
    fn secure_boot_follows_the_template_under_uefi_and_needs_uefi_to_leave_on() {
        let t = tpl("firmware = 'uefi'\nsecure_boot = false");
        let c = pick(&limits(), &t, &Overrides::default()).unwrap();
        assert_eq!(c.secure_boot, SecureBoot::Off);
        // Choosing BIOS drops the template's Secure Boot mode.
        let bios = Overrides {
            firmware: Some(Firmware::Bios),
            ..Overrides::default()
        };
        assert_eq!(
            pick(&limits(), &t, &bios).unwrap().secure_boot,
            SecureBoot::On
        );
        // Asking for another mode without UEFI is refused.
        let o = Overrides {
            secure_boot: Some(SecureBoot::Setup),
            ..Overrides::default()
        };
        let err = pick(&limits(), &tpl(""), &o).unwrap_err().to_string();
        assert!(err.contains("need firmware \"uefi\""), "{err}");
    }

    #[test]
    fn a_choice_above_a_limit_is_refused_and_names_the_limit() {
        let t = tpl("");
        for (o, limit) in [
            (
                Overrides {
                    vcpus: Some(5),
                    ..Overrides::default()
                },
                "manage.max_vcpus",
            ),
            (
                Overrides {
                    vcpus: Some(0),
                    ..Overrides::default()
                },
                "manage.max_vcpus",
            ),
            (
                Overrides {
                    memory_mib: Some(8192),
                    ..Overrides::default()
                },
                "manage.max_memory_mib",
            ),
            (
                Overrides {
                    memory_mib: Some(128),
                    ..Overrides::default()
                },
                "manage.max_memory_mib",
            ),
        ] {
            let err = pick(&limits(), &t, &o).unwrap_err().to_string();
            assert!(err.contains(limit), "{o:?}: {err}");
        }
        let capped = Manage {
            max_total_memory_mib: Some(2048),
            ..limits()
        };
        let o = Overrides {
            memory_mib: Some(3000),
            ..Overrides::default()
        };
        let err = pick(&capped, &t, &o).unwrap_err().to_string();
        assert!(err.contains("manage.max_total_memory_mib"), "{err}");
    }

    #[test]
    fn a_recorded_value_above_a_limit_refuses_the_call_and_names_template_and_limit() {
        let cases = [
            (
                "vcpus = 8",
                limits(),
                "template 'win' records 8 vCPUs, above manage.max_vcpus = 4",
            ),
            (
                "memory_mib = 8192",
                limits(),
                "template 'win' records 8192 MiB, above manage.max_memory_mib = 4096",
            ),
            (
                "memory_mib = 3000",
                Manage {
                    max_total_memory_mib: Some(2048),
                    ..limits()
                },
                "template 'win' records 3000 MiB, above manage.max_total_memory_mib = 2048",
            ),
        ];
        for (extra, m, message) in cases {
            let err = pick(&m, &tpl(extra), &Overrides::default())
                .unwrap_err()
                .to_string();
            assert_eq!(err, message);
        }
        // The call may lower it to a value the limits allow.
        let o = Overrides {
            vcpus: Some(2),
            memory_mib: Some(2048),
            ..Overrides::default()
        };
        assert!(pick(&limits(), &tpl("vcpus = 8\nmemory_mib = 8192"), &o).is_ok());
    }

    #[test]
    fn the_disk_grows_and_never_shrinks() {
        const GIB: u64 = 1 << 30;
        assert_eq!(disk_capacity(None, 3 * GIB), 3 * GIB);
        assert_eq!(disk_capacity(Some(10), 3 * GIB), 10 * GIB);
        assert_eq!(disk_capacity(Some(3), 3 * GIB), 3 * GIB);
        assert_eq!(disk_capacity(Some(1), 3 * GIB), 3 * GIB);
    }

    #[test]
    fn list_templates_shows_os_firmware_mode_tpm_memory_and_vcpus() {
        let t = tpl(
            "os = 'windows'\nfirmware = 'uefi'\nsecure_boot = 'setup'\ntpm = true\nmemory_mib = 4096\nvcpus = 4\n\
             description = 'Windows 11'",
        );
        let v = describe("win", &t, &Hardware::of(&t), 2);
        assert_eq!(
            v,
            serde_json::json!({
                "name": "win", "description": "Windows 11", "os": "windows", "firmware": "uefi",
                "secure_boot": false, "secure_boot_mode": "setup", "tpm": true, "hibernate": false,
                "seed": "none", "memory_mib": 4096, "vcpus": 4, "vms_using_it": 2,
            })
        );
        // A template that records nothing shows null for memory and vCPUs, and a BIOS one has Secure Boot off.
        let plain = tpl("");
        let v = describe("p", &plain, &Hardware::of(&plain), 0);
        assert_eq!(v["firmware"], "bios");
        assert_eq!(v["secure_boot_mode"], "off");
        assert_eq!(v["memory_mib"], serde_json::Value::Null);
        assert_eq!(v["vcpus"], serde_json::Value::Null);
        assert_eq!(v["tpm"], false);
        assert_eq!(v["seed"], "nocloud");
        let linux_without = tpl("seed = 'none'");
        assert_eq!(
            describe("n", &linux_without, &Hardware::of(&linux_without), 0)["seed"],
            "none"
        );
    }

    #[test]
    fn a_template_volume_is_qcow2_or_raw_and_nothing_else() {
        assert_eq!(DiskFormat::of_volume("qcow2").unwrap(), DiskFormat::Qcow2);
        assert_eq!(DiskFormat::of_volume("raw").unwrap(), DiskFormat::Raw);
        assert_eq!(DiskFormat::Qcow2.as_str(), "qcow2");
        assert_eq!(DiskFormat::Raw.as_str(), "raw");
        for other in ["vmdk", "iso", "unknown", "qcow"] {
            let err = DiskFormat::of_volume(other).unwrap_err().to_string();
            assert!(err.contains(other) && err.contains("qcow2 or raw"), "{err}");
        }
    }

    /// A volume that logs its deletion.
    struct Vol(
        &'static str,
        std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>,
    );

    impl Deletable for Vol {
        fn delete_now(&self) {
            self.1.borrow_mut().push(self.0);
        }
    }

    #[test]
    fn volumes_made_before_a_failure_are_deleted_newest_first() {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let step = || -> Result<()> {
            let mut made = Made::new();
            made.add(Vol("overlay", log.clone()));
            made.add(Vol("seed", log.clone()));
            made.add(Vol("tpm", log.clone()));
            bail!("define failed");
        };
        assert!(step().is_err());
        assert_eq!(*log.borrow(), ["tpm", "seed", "overlay"]);
    }

    #[test]
    fn volumes_of_a_defined_vm_are_kept() {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut made = Made::new();
        made.add(Vol("overlay", log.clone()));
        made.add(Vol("tpm", log.clone()));
        made.keep();
        assert!(log.borrow().is_empty());
    }
}
