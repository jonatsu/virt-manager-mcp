//! The firmware record of a UEFI VM: the code file libvirt resolved at the VM's first start and its SHA-256, kept in
//! the VM's owner element so that a capture can later tell whether the file changed
//! (`docs/plans/custom-templates-design.md`, "Capturing a VM"). This module holds the pure parts: which start to record,
//! what to read from the definition, and the hash. `manage::record_firmware` does the libvirt calls.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::manage::Owner;
use crate::volnames;

/// The largest firmware code file read. OVMF's is under 4 MiB; a bigger file is not firmware the server should hash.
const MAX_CODE_BYTES: u64 = 64 << 20;

/// Whether a start is the first of a VM the server made, with its variables file in the pool, and so the one whose
/// firmware to record. All of these must hold:
///
/// - the management tools may act on the VM (`may_manage`, from `Hypervisor::can_manage`), because the record is a
///   management write: a VM that only `power_vms` lists, or any VM while management is off, is never recorded;
/// - the VM's inactive definition carries the owner element (`owner` is `Some`);
/// - that element has no firmware record yet;
/// - the definition's `<nvram>` names `<vm>.vars` in `pool_dir`, which excludes BIOS VMs and any other file;
/// - the pool listed no `<vm>.vars` before the start (`vars_listed_before`, read after a rescan), so libvirt creates
///   it at this start. A VM started first by another client already has the file, and the server did not see which
///   code file that start used.
pub fn should_record(
    may_manage: bool,
    owner: Option<&Owner>,
    inactive_xml: &str,
    pool_dir: &Path,
    vm: &str,
    vars_listed_before: bool,
) -> bool {
    may_manage
        && owner.is_some_and(|o| !o.has_firmware_record())
        && !vars_listed_before
        && nvram_is_pool_vars(inactive_xml, pool_dir, vm)
}

/// Whether the definition's `<nvram>` names the file `<vm>.vars` directly in `pool_dir`.
fn nvram_is_pool_vars(inactive_xml: &str, pool_dir: &Path, vm: &str) -> bool {
    let Ok(doc) = roxmltree::Document::parse(inactive_xml) else {
        return false;
    };
    let nvram = doc
        .root_element()
        .children()
        .find(|n| n.has_tag_name("os"))
        .and_then(|os| os.children().find(|n| n.has_tag_name("nvram")))
        .and_then(|n| n.text())
        .map(str::trim);
    nvram.is_some_and(|p| Path::new(p) == pool_dir.join(volnames::vars_name(vm)))
}

/// The UEFI variables file the definition's `<nvram>` names when it lies outside `pool_dir`, which a delete must keep
/// because deletion removes only what is in `manage.disk_pool`. `None` for a VM without `<nvram>`, or with its file
/// directly in `pool_dir`. An `<nvram>` that names no file, such as one backed by a network source, counts as outside.
///
/// # Errors
///
/// Fails when the definition is not XML.
pub fn nvram_outside_pool(inactive_xml: &str, pool_dir: Option<&Path>) -> Result<Option<String>> {
    let doc = roxmltree::Document::parse(inactive_xml)
        .context("reading the <nvram> of the definition")?;
    let Some(nvram) = doc
        .root_element()
        .children()
        .find(|n| n.has_tag_name("os"))
        .and_then(|os| os.children().find(|n| n.has_tag_name("nvram")))
    else {
        return Ok(None);
    };
    let path = nvram
        .children()
        .find(|n| n.has_tag_name("source"))
        .and_then(|s| s.attribute("file"))
        .or_else(|| nvram.text())
        .map(str::trim)
        .filter(|p| !p.is_empty());
    match path {
        Some(p) if pool_dir.is_some_and(|dir| Path::new(p).parent() == Some(dir)) => Ok(None),
        Some(p) => Ok(Some(p.to_owned())),
        None => Ok(Some(
            "(a variables store the definition names by no file path)".to_owned(),
        )),
    }
}

/// The firmware code file a running VM's live definition names in `<loader>`.
///
/// # Errors
///
/// Fails when the definition is not XML or has no absolute `<loader>` path.
pub fn loader_path(live_xml: &str) -> Result<String> {
    let doc = roxmltree::Document::parse(live_xml).context("the live definition is not XML")?;
    let path = doc
        .root_element()
        .children()
        .find(|n| n.has_tag_name("os"))
        .and_then(|os| os.children().find(|n| n.has_tag_name("loader")))
        .and_then(|n| n.text())
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .context("the live definition has no <loader> path")?;
    if !Path::new(path).is_absolute() {
        bail!("the live definition's <loader> path '{path}' is not absolute");
    }
    Ok(path.to_string())
}

/// The SHA-256 of the file at `path`, in lower-case hex.
///
/// # Errors
///
/// Fails when the path is not a regular file, is over 64 MiB, or cannot be read.
pub fn sha256_file(path: &Path) -> Result<String> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    // The opened file's metadata, not the path's: the file checked is the file read.
    let meta = file
        .metadata()
        .with_context(|| format!("reading {}", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    if meta.len() > MAX_CODE_BYTES {
        bail!(
            "{} is {} bytes, over the {MAX_CODE_BYTES} the firmware record reads",
            path.display(),
            meta.len()
        );
    }
    sha256_reader(file, MAX_CODE_BYTES).with_context(|| format!("reading {}", path.display()))
}

/// The directories that hold firmware descriptors, in qemu's interop format (`docs/interop/firmware.json` in QEMU),
/// lowest priority first: a descriptor in a later directory replaces the one of the same file name in an earlier one.
pub const DESCRIPTOR_DIRS: [&str; 2] = ["/usr/share/qemu/firmware", "/etc/qemu/firmware"];

/// What `check_recorded_code` found out about a template's firmware code file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeCheck {
    /// The SHA-256 of the file now, in lower-case hex.
    pub sha256: String,
    /// Whether it differs from the recorded one.
    pub changed: bool,
}

/// The largest descriptor read. They are a few hundred bytes; a bigger file is not one.
const MAX_DESCRIPTOR_BYTES: u64 = 1 << 20;

/// Whether a firmware descriptor in `dirs` names `code` as the executable of a flash device, the kind a `<loader
/// type='pflash'>` takes. `dirs` run from the lowest priority to the highest, and a descriptor replaces the one of the
/// same file name in an earlier directory, so an empty file in `/etc/qemu/firmware` disables a descriptor of
/// `/usr/share/qemu/firmware`, as QEMU's interop document says. A directory that does not exist counts as empty, and a
/// file that is not a readable JSON descriptor names nothing.
///
/// # Errors
///
/// Fails when a directory exists and cannot be listed.
pub fn descriptor_names(code: &Path, dirs: &[&Path]) -> Result<bool> {
    let mut by_name: BTreeMap<std::ffi::OsString, Option<PathBuf>> = BTreeMap::new();
    for dir in dirs {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("listing the firmware descriptors in {}", dir.display())
                });
            }
        };
        for entry in entries {
            let entry = entry.with_context(|| {
                format!("listing the firmware descriptors in {}", dir.display())
            })?;
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            by_name.insert(entry.file_name(), flash_executable(&path));
        }
    }
    Ok(by_name.values().flatten().any(|named| named == code))
}

/// The code file the descriptor at `path` names for a flash device, or `None` for a file that is empty, is not a
/// descriptor, or maps another kind of device.
fn flash_executable(path: &Path) -> Option<PathBuf> {
    let mut text = String::new();
    File::open(path)
        .ok()?
        .take(MAX_DESCRIPTOR_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    let doc: serde_json::Value = serde_json::from_str(&text).ok()?;
    let mapping = doc.get("mapping")?;
    if mapping.get("device")?.as_str()? != "flash" {
        return None;
    }
    Some(PathBuf::from(
        mapping.get("executable")?.get("filename")?.as_str()?,
    ))
}

/// Checks the firmware code file `code` that a template's record names, and hashes it. The record is data that anyone
/// with write access to the pool could forge, so a path is opened only after a descriptor in `dirs` has named it.
///
/// # Errors
///
/// Fails when `code` is not an absolute path that a flash descriptor names, is not on this host, or cannot be hashed.
pub fn check_recorded_code(code: &str, recorded_sha256: &str, dirs: &[&Path]) -> Result<CodeCheck> {
    let path = Path::new(code);
    if !path.is_absolute() || !descriptor_names(path, dirs)? {
        bail!(
            "the template's record names the firmware code file '{code}', which no firmware descriptor on this host \
             names; the server starts a VM only from code files that a descriptor in {} names, so capture the \
             template again from a VM made here",
            DESCRIPTOR_DIRS.join(" or ")
        );
    }
    if !path.is_file() {
        bail!(
            "the firmware code file '{code}' that the template was captured with is not on this host; install the \
             firmware package that provides it, or capture the template again from a VM made here"
        );
    }
    let sha256 = sha256_file(path)?;
    let changed = !sha256.eq_ignore_ascii_case(recorded_sha256);
    Ok(CodeCheck { sha256, changed })
}

/// The SHA-256 of what `reader` yields, in lower-case hex. A reader that yields more than `max` bytes, such as a file
/// that grew after its size was checked, is refused.
fn sha256_reader(reader: impl Read, max: u64) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut limited = reader.take(max.saturating_add(1));
    let mut buf = vec![0; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = limited.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > max {
            bail!("more than {max} bytes");
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const POOL: &str = "/var/lib/libvirt/images/agent-vms";

    fn definition(os: &str) -> String {
        format!("<domain><name>t-x</name><os>{os}</os></domain>")
    }

    fn uefi_definition() -> String {
        definition(&format!(
            "<loader readonly='yes' secure='yes' type='pflash'>/usr/share/OVMF/OVMF_CODE_4M.secboot.fd</loader>\
             <nvram template='/usr/share/OVMF/OVMF_VARS_4M.fd'>{POOL}/t-x.vars</nvram>"
        ))
    }

    fn owner() -> Owner {
        Owner::default()
    }

    #[test]
    fn a_variables_file_in_the_pool_or_no_nvram_needs_no_keeping() {
        let pool = Some(Path::new(POOL));
        assert_eq!(nvram_outside_pool(&uefi_definition(), pool).unwrap(), None);
        assert_eq!(
            nvram_outside_pool(&definition("<type>hvm</type>"), pool).unwrap(),
            None
        );
    }

    #[test]
    fn a_variables_file_outside_the_pool_is_named_for_keeping() {
        let pool = Some(Path::new(POOL));
        let libvirt = "/var/lib/libvirt/qemu/nvram/v_VARS.fd";
        let elsewhere = definition(&format!("<nvram>{libvirt}</nvram>"));
        assert_eq!(
            nvram_outside_pool(&elsewhere, pool).unwrap().as_deref(),
            Some(libvirt)
        );
        // A file in a subdirectory of the pool directory is not in the pool.
        let nested = definition(&format!("<nvram>{POOL}/sub/t-x.vars</nvram>"));
        assert!(nvram_outside_pool(&nested, pool).unwrap().is_some());
        // Without a pool directory, every file is outside it.
        assert!(
            nvram_outside_pool(&uefi_definition(), None)
                .unwrap()
                .is_some()
        );
        // The newer form names the file in a <source> child.
        let source = definition("<nvram type='file'><source file='/srv/v.fd'/></nvram>");
        assert_eq!(
            nvram_outside_pool(&source, pool).unwrap().as_deref(),
            Some("/srv/v.fd")
        );
        // A store named by no file path is kept too.
        let network =
            definition("<nvram type='network'><source protocol='iscsi' name='x'/></nvram>");
        assert!(nvram_outside_pool(&network, pool).unwrap().is_some());
        assert!(nvram_outside_pool("not xml", pool).is_err());
    }

    #[test]
    fn the_first_start_of_an_owned_uefi_vm_without_a_vars_volume_is_recorded() {
        let xml = uefi_definition();
        let pool = Path::new(POOL);
        assert!(should_record(
            true,
            Some(&owner()),
            &xml,
            pool,
            "t-x",
            false
        ));
    }

    #[test]
    fn no_other_start_is_recorded() {
        let xml = uefi_definition();
        let pool = Path::new(POOL);
        let recorded = Owner {
            firmware_code: Some("/c.fd".into()),
            firmware_sha256: Some("00".into()),
            ..owner()
        };
        // A second start: the record exists, and the variables file is listed.
        assert!(!should_record(
            true,
            Some(&recorded),
            &xml,
            pool,
            "t-x",
            true
        ));
        // A record alone, or a listed file alone, already rules a start out.
        assert!(!should_record(
            true,
            Some(&recorded),
            &xml,
            pool,
            "t-x",
            false
        ));
        assert!(!should_record(
            true,
            Some(&owner()),
            &xml,
            pool,
            "t-x",
            true
        ));
        // A VM the server did not make.
        assert!(!should_record(true, None, &xml, pool, "t-x", false));
        // BIOS has no variables file.
        let bios = definition("");
        assert!(!should_record(
            true,
            Some(&owner()),
            &bios,
            pool,
            "t-x",
            false
        ));
        // Variables kept elsewhere, or under another name, are not the pool's `<vm>.vars`.
        let elsewhere = definition("<nvram>/var/lib/libvirt/qemu/nvram/t-x_VARS.fd</nvram>");
        assert!(!should_record(
            true,
            Some(&owner()),
            &elsewhere,
            pool,
            "t-x",
            false
        ));
        let other_vm = definition(&format!("<nvram>{POOL}/t-y.vars</nvram>"));
        assert!(!should_record(
            true,
            Some(&owner()),
            &other_vm,
            pool,
            "t-x",
            false
        ));
        let nested = definition(&format!("<nvram>{POOL}/sub/t-x.vars</nvram>"));
        assert!(!should_record(
            true,
            Some(&owner()),
            &nested,
            pool,
            "t-x",
            false
        ));
        // Garbage is not a definition.
        assert!(!should_record(
            true,
            Some(&owner()),
            "<domain",
            pool,
            "t-x",
            false
        ));
    }

    #[test]
    fn a_vm_the_management_tools_may_not_act_on_is_never_recorded() {
        // The guardrail: `can_manage` is false for a VM that only `power_vms` lists, and for every VM while
        // management is off, and the record is a management write. Everything else qualifies.
        let xml = uefi_definition();
        let pool = Path::new(POOL);
        assert!(should_record(
            true,
            Some(&owner()),
            &xml,
            pool,
            "t-x",
            false
        ));
        assert!(!should_record(
            false,
            Some(&owner()),
            &xml,
            pool,
            "t-x",
            false
        ));
    }

    #[test]
    fn the_loader_path_comes_from_the_definition() {
        assert_eq!(
            loader_path(&uefi_definition()).unwrap(),
            "/usr/share/OVMF/OVMF_CODE_4M.secboot.fd"
        );
        for xml in [
            definition(""),
            definition("<loader/>"),
            definition("<loader>  </loader>"),
            definition("<loader>OVMF_CODE.fd</loader>"),
            "<domain".to_string(),
        ] {
            assert!(loader_path(&xml).is_err(), "{xml}");
        }
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "virtmanager-mcp-firmware-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_hash_is_the_files_sha256_in_lower_case_hex() {
        let dir = scratch_dir("hash");
        let file = dir.join("CODE.fd");
        std::fs::write(&file, b"abc").unwrap();
        assert_eq!(
            sha256_file(&file).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_over_the_cap_is_not_hashed() {
        let dir = scratch_dir("cap");
        // A sparse file one byte over the cap, which the size check refuses.
        let big = dir.join("BIG.fd");
        File::create(&big)
            .unwrap()
            .set_len(MAX_CODE_BYTES + 1)
            .unwrap();
        let err = format!("{:#}", sha256_file(&big).unwrap_err());
        assert!(err.contains("over the"), "{err}");
        // One at the cap is read.
        let exact = dir.join("EXACT.fd");
        File::create(&exact)
            .unwrap()
            .set_len(MAX_CODE_BYTES)
            .unwrap();
        assert!(sha256_file(&exact).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_reader_that_yields_more_than_the_cap_is_refused() {
        // A file that grew after its size was checked.
        let bytes = [7u8; 11];
        assert!(sha256_reader(&bytes[..], 10).is_err());
        assert_eq!(
            sha256_reader(&bytes[..10], 10).unwrap(),
            sha256_reader(&bytes[..10], 100).unwrap()
        );
    }

    #[test]
    fn only_a_regular_file_is_hashed() {
        let dir = scratch_dir("regular");
        assert!(sha256_file(&dir).is_err());
        assert!(sha256_file(&dir.join("missing.fd")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A descriptor in qemu's interop format, naming `code` as the executable of a `device` mapping.
    fn descriptor(device: &str, code: &Path) -> String {
        format!(
            "{{\"description\": \"fixture\", \"interface-types\": [\"uefi\"], \"mapping\": {{\"device\": \"{device}\", \
             \"executable\": {{\"filename\": \"{}\", \"format\": \"raw\"}}, \
             \"nvram-template\": {{\"filename\": \"/fixture/VARS.fd\", \"format\": \"raw\"}}}}, \
             \"targets\": [{{\"architecture\": \"x86_64\", \"machines\": [\"pc-q35-*\"]}}], \
             \"features\": [\"secure-boot\"], \"tags\": []}}",
            code.display()
        )
    }

    /// A host's firmware: the code file `OVMF_CODE.fd` holding `content`, and `usr` and `etc` descriptor directories.
    struct Host {
        root: PathBuf,
        code: PathBuf,
        usr: PathBuf,
        etc: PathBuf,
    }

    impl Host {
        fn new(name: &str, content: &[u8]) -> Self {
            let root = scratch_dir(name);
            let code = root.join("OVMF_CODE.fd");
            std::fs::write(&code, content).unwrap();
            let usr = root.join("usr-share-qemu-firmware");
            let etc = root.join("etc-qemu-firmware");
            std::fs::create_dir(&usr).unwrap();
            std::fs::create_dir(&etc).unwrap();
            Self {
                root,
                code,
                usr,
                etc,
            }
        }

        fn dirs(&self) -> [&Path; 2] {
            [&self.usr, &self.etc]
        }

        fn code_text(&self) -> &str {
            self.code.to_str().unwrap()
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn a_flash_descriptor_names_its_code_file() {
        let host = Host::new("names", b"code");
        std::fs::write(
            host.usr.join("60-fixture.json"),
            descriptor("flash", &host.code),
        )
        .unwrap();
        assert!(descriptor_names(&host.code, &host.dirs()).unwrap());
        // Another file, the pool's variables file for one, is named by no descriptor.
        let pool_file = Path::new(POOL).join("tpl@t-x.vars");
        assert!(!descriptor_names(&pool_file, &host.dirs()).unwrap());
        // A prefix or a relative form of the name is not the name.
        assert!(!descriptor_names(Path::new("OVMF_CODE.fd"), &host.dirs()).unwrap());
        assert!(!descriptor_names(&host.root, &host.dirs()).unwrap());
    }

    #[test]
    fn only_a_flash_descriptor_names_a_code_file_for_a_pflash_loader() {
        let host = Host::new("memory", b"code");
        std::fs::write(
            host.usr.join("60-fixture.json"),
            descriptor("memory", &host.code),
        )
        .unwrap();
        assert!(!descriptor_names(&host.code, &host.dirs()).unwrap());
    }

    #[test]
    fn a_descriptor_in_etc_replaces_the_one_of_the_same_name_in_usr_share() {
        let host = Host::new("mask", b"code");
        let other = host.root.join("OTHER_CODE.fd");
        std::fs::write(
            host.usr.join("60-fixture.json"),
            descriptor("flash", &host.code),
        )
        .unwrap();
        std::fs::write(
            host.etc.join("60-fixture.json"),
            descriptor("flash", &other),
        )
        .unwrap();
        assert!(!descriptor_names(&host.code, &host.dirs()).unwrap());
        assert!(descriptor_names(&other, &host.dirs()).unwrap());
        // An empty file of the same name disables the descriptor, as qemu's interop document says.
        std::fs::write(host.etc.join("60-fixture.json"), b"").unwrap();
        assert!(!descriptor_names(&host.code, &host.dirs()).unwrap());
        assert!(!descriptor_names(&other, &host.dirs()).unwrap());
        // A descriptor of another name in etc adds to the ones in usr.
        std::fs::remove_file(host.etc.join("60-fixture.json")).unwrap();
        std::fs::write(host.etc.join("70-other.json"), descriptor("flash", &other)).unwrap();
        assert!(descriptor_names(&host.code, &host.dirs()).unwrap());
        assert!(descriptor_names(&other, &host.dirs()).unwrap());
    }

    #[test]
    fn missing_directories_and_unreadable_descriptors_name_nothing() {
        let host = Host::new("junk", b"code");
        let absent = host.root.join("absent");
        std::fs::write(host.usr.join("10-junk.json"), b"{ not json").unwrap();
        std::fs::write(host.usr.join("20-array.json"), b"[1, 2]").unwrap();
        std::fs::write(
            host.usr.join("30-no-mapping.json"),
            b"{\"description\": \"x\"}",
        )
        .unwrap();
        std::fs::write(host.usr.join("README.txt"), descriptor("flash", &host.code)).unwrap();
        assert!(!descriptor_names(&host.code, &[&absent, &host.usr]).unwrap());
        // A path that is a file, not a directory, cannot be listed, which is no excuse to name nothing.
        let err = descriptor_names(&host.code, &[host.code.as_path()]).unwrap_err();
        assert!(format!("{err:#}").contains("OVMF_CODE.fd"), "{err:#}");
    }

    #[test]
    fn a_recorded_code_file_with_the_recorded_hash_passes() {
        let host = Host::new("same", b"abc");
        std::fs::write(
            host.usr.join("60-fixture.json"),
            descriptor("flash", &host.code),
        )
        .unwrap();
        let sum = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let check = check_recorded_code(host.code_text(), sum, &host.dirs()).unwrap();
        assert_eq!(check.sha256, sum);
        assert!(!check.changed);
        // The recorded hash is compared without regard to case.
        let upper = sum.to_ascii_uppercase();
        assert!(
            !check_recorded_code(host.code_text(), &upper, &host.dirs())
                .unwrap()
                .changed
        );
    }

    #[test]
    fn a_recorded_code_file_with_another_hash_is_reported_as_changed() {
        let host = Host::new("changed", b"abc");
        std::fs::write(
            host.usr.join("60-fixture.json"),
            descriptor("flash", &host.code),
        )
        .unwrap();
        let check = check_recorded_code(host.code_text(), &"0".repeat(64), &host.dirs()).unwrap();
        assert!(check.changed);
        assert_eq!(
            check.sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn a_recorded_path_that_no_descriptor_names_is_refused_unopened() {
        let host = Host::new("outside", b"abc");
        // The file exists and is readable, but no descriptor names it.
        let err = check_recorded_code(host.code_text(), &"0".repeat(64), &host.dirs())
            .unwrap_err()
            .to_string();
        assert!(err.contains(host.code_text()), "{err}");
        assert!(err.contains("no firmware descriptor"), "{err}");
        // A file of the pool, which a forged record could name, is refused the same way.
        let in_pool = host.root.join("tpl@t-x.vars");
        std::fs::write(&in_pool, b"vars").unwrap();
        std::fs::write(
            host.usr.join("60-fixture.json"),
            descriptor("flash", &host.code),
        )
        .unwrap();
        let err = check_recorded_code(in_pool.to_str().unwrap(), &"0".repeat(64), &host.dirs())
            .unwrap_err()
            .to_string();
        assert!(err.contains("no firmware descriptor"), "{err}");
        // So is a path that is not absolute, or one that reaches the named file through `..`.
        for path in [
            "OVMF_CODE.fd",
            &format!("{}/../{}", host.usr.display(), "OVMF_CODE.fd"),
        ] {
            assert!(
                check_recorded_code(path, &"0".repeat(64), &host.dirs()).is_err(),
                "{path}"
            );
        }
    }

    #[test]
    fn a_code_file_a_descriptor_names_but_the_host_lacks_is_refused() {
        let host = Host::new("missing", b"abc");
        std::fs::write(
            host.usr.join("60-fixture.json"),
            descriptor("flash", &host.code),
        )
        .unwrap();
        std::fs::remove_file(&host.code).unwrap();
        let err = check_recorded_code(host.code_text(), &"0".repeat(64), &host.dirs())
            .unwrap_err()
            .to_string();
        assert!(err.contains("is not on this host"), "{err}");
        assert!(err.contains(host.code_text()), "{err}");
    }
}
