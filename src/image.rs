//! Checks on a host image that an agent names, before anything is uploaded.
//!
//! The path comes from an agent and the bytes are untrusted. `open_source` resolves the path with
//! `Config::share_file`, opens it without following a final symlink, confirms from `/proc/self/fd` that the open
//! file still lies inside `host_share_dirs` and outside every storage pool, and reads and checks its first bytes.
//! The caller sends those same bytes as the start of the upload, so the file cannot change between check and copy.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use rustix::fs::{Mode, OFlags};

use crate::config::Config;
use crate::hypervisor::resolve_existing;

/// The bytes `read_head` returns at most; a qcow2 header and its extensions fit the first cluster, 64 KiB by default.
pub const HEAD_LEN: usize = 64 * 1024;

/// The format a checked image has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "first caller: unit 15"))]
pub enum Format {
    Qcow2,
    Raw,
}

/// What `check_head` found out about an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "first caller: unit 15"))]
pub struct Checked {
    pub format: Format,
    /// The disk size a guest sees, in bytes.
    pub virtual_size: u64,
}

/// An open, checked image file.
#[derive(Debug)]
#[cfg_attr(not(test), expect(dead_code, reason = "first caller: unit 15"))]
pub struct Source {
    /// The open file; its read position is not defined, so read with offsets.
    #[expect(dead_code, reason = "first caller: unit 15; no test reads it")]
    pub file: File,
    /// The resolved path the file was opened from.
    pub path: PathBuf,
    /// The first bytes of the file, which `check_head` accepted.
    pub head: Vec<u8>,
    pub checked: Checked,
    /// The file's size in bytes, from the open file.
    pub file_len: u64,
}

/// Name endings of compressed images, which the server does not unpack.
const COMPRESSED: [&str; 5] = [".zst", ".gz", ".xz", ".bz2", ".zip"];

/// The magic a qcow2 file starts with.
const QCOW2_MAGIC: [u8; 4] = *b"QFI\xfb";

/// A format that is neither raw nor qcow2, told by its first bytes.
struct Foreign {
    name: &'static str,
    /// Where the signature starts.
    at: usize,
    signature: &'static [u8],
    compressed: bool,
}

/// Signatures of formats a raw check would otherwise accept. QEMU's probes give the image formats: `block/vmdk.c`
/// (`KDMV`, `COWD` and a `#` descriptor file), `block/qed.h` (`QED_MAGIC`, the bytes `QED\0`), `block/vhdx.c`
/// (`vhdxfile`), `block/vpc.c` (`conectix`, which a dynamic VHD repeats at offset 0) and `block/vdi.c`
/// (`VDI_SIGNATURE`, little endian, after the 64-byte text). `crypto/block-luks-priv.h` gives LUKS. The compressed
/// formats follow RFC 1952 (gzip), RFC 8878 (zstd, magic 0xFD2FB528 little endian), the xz file format specification
/// and the bzip2 `BZh` stream header.
const FOREIGN: [Foreign; 12] = [
    Foreign {
        name: "VMDK",
        at: 0,
        signature: b"KDMV",
        compressed: false,
    },
    Foreign {
        name: "VMDK",
        at: 0,
        signature: b"COWD",
        compressed: false,
    },
    Foreign {
        name: "VMDK",
        at: 0,
        signature: b"# Disk DescriptorFile",
        compressed: false,
    },
    Foreign {
        name: "QED",
        at: 0,
        signature: b"QED\0",
        compressed: false,
    },
    Foreign {
        name: "VHDX",
        at: 0,
        signature: b"vhdxfile",
        compressed: false,
    },
    Foreign {
        name: "VHD",
        at: 0,
        signature: b"conectix",
        compressed: false,
    },
    Foreign {
        name: "VDI",
        at: 64,
        signature: &[0x7f, 0x10, 0xda, 0xbe],
        compressed: false,
    },
    Foreign {
        name: "LUKS",
        at: 0,
        signature: b"LUKS\xba\xbe",
        compressed: false,
    },
    Foreign {
        name: "gzip",
        at: 0,
        signature: &[0x1f, 0x8b],
        compressed: true,
    },
    Foreign {
        name: "zstd",
        at: 0,
        signature: &[0x28, 0xb5, 0x2f, 0xfd],
        compressed: true,
    },
    Foreign {
        name: "xz",
        at: 0,
        signature: &[0xfd, b'7', b'z', b'X', b'Z', 0],
        compressed: true,
    },
    Foreign {
        name: "bzip2",
        at: 0,
        signature: b"BZh",
        compressed: true,
    },
];

fn foreign_format(head: &[u8]) -> Option<&'static Foreign> {
    FOREIGN
        .iter()
        .find(|f| head.get(f.at..f.at + f.signature.len()) == Some(f.signature))
}

/// The header extension that names an external data file.
const EXT_DATA_FILE: u32 = 0x4441_5441;

/// The incompatible-feature bit that says the image keeps its data in an external file.
const INCOMPAT_DATA_FILE: u64 = 1 << 2;

/// The incompatible-feature bits the qcow2 specification defines: dirty, corrupt, external data file, compression
/// type and extended L2 entries. A higher bit is a feature this check cannot judge.
const INCOMPAT_KNOWN: u64 = 0b1_1111;

/// Opens the image file `path` names, checks it and reads its first bytes.
///
/// `path` must resolve, through `Config::share_file`, to a regular file inside `host_share_dirs` and outside every
/// directory in `pool_dirs`. The caller passes the target of every storage pool, such as `Hypervisor::pool_targets`
/// lists, and this function resolves each entry again, so a pool behind a symlink or written with `..` still counts.
/// The open refuses a final symlink, and the open file's own path must satisfy the same rules, so a path swapped after
/// the first check is refused. `forced_raw` treats the file as
/// raw and refuses one that starts with the qcow2 magic.
///
/// # Errors
///
/// Fails on a compressed file name, a path outside the share or inside a pool, a file that is not regular, moved or
/// deleted after the open, and on every refusal of `check_head`.
#[cfg_attr(not(test), expect(dead_code, reason = "first caller: unit 15"))]
pub fn open_source(
    config: &Config,
    pool_dirs: &[PathBuf],
    path: &str,
    forced_raw: bool,
) -> Result<Source> {
    refuse_compressed(Path::new(path))?;
    let pool_dirs: Vec<PathBuf> = pool_dirs.iter().map(|d| resolve_existing(d)).collect();
    let resolved = config.share_file(path)?;
    refuse_compressed(&resolved)?;
    refuse_pool(&resolved, &pool_dirs)?;
    let file = open_nofollow(&resolved)?;
    confirm_location(&file, config, &pool_dirs)?;
    let file_len = file
        .metadata()
        .with_context(|| format!("reading the size of {}", resolved.display()))?
        .len();
    let head = read_head(&file, file_len)?;
    let checked = check_head(&head, forced_raw, file_len)
        .with_context(|| format!("checking {}", resolved.display()))?;
    Ok(Source {
        file,
        path: resolved,
        head,
        checked,
        file_len,
    })
}

/// Reads the first bytes of `file`, at most `HEAD_LEN` and never more than `file_len`.
///
/// # Errors
///
/// Fails when the file is shorter than `file_len` says, because it shrank after its size was read.
#[cfg_attr(not(test), expect(dead_code, reason = "first caller: unit 15"))]
pub fn read_head(file: &File, file_len: u64) -> Result<Vec<u8>> {
    let len = usize::try_from(file_len).map_or(HEAD_LEN, |n| n.min(HEAD_LEN));
    let mut head = vec![0u8; len];
    file.read_exact_at(&mut head, 0)
        .context("reading the start of the image; the file changed while it was read")?;
    Ok(head)
}

/// Checks the first bytes `head` of an image of `file_len` bytes and returns its format and virtual size.
///
/// Bytes that start with the qcow2 magic are a qcow2 image, and `forced_raw` refuses them. Bytes that start with the
/// signature of another image format, an encrypted volume or compressed data are refused, `forced_raw` or not. Any
/// other bytes are a raw image whose size is the file's. A qcow2 image must be version 2 or 3 and must name no backing file, no external
/// data file, no encryption and no data-file header extension, and its extension list must parse.
///
/// # Errors
///
/// Fails on each of those refusals, and on an empty file.
#[cfg_attr(not(test), expect(dead_code, reason = "first caller: unit 15"))]
pub fn check_head(head: &[u8], forced_raw: bool, file_len: u64) -> Result<Checked> {
    if let Some(found) = foreign_format(head) {
        if found.compressed {
            bail!(
                "the file holds {} compressed data; decompress it first and name the decompressed image",
                found.name
            );
        }
        bail!(
            "the file is a {} image, and only raw and qcow2 images are accepted; convert it first",
            found.name
        );
    }
    let qcow2 = head.starts_with(&QCOW2_MAGIC);
    if qcow2 && forced_raw {
        bail!(
            "the file is declared raw but starts with the qcow2 magic, which libvirt would read as qcow2; \
             leave out the raw format, or write the image without that start"
        );
    }
    if qcow2 {
        return check_qcow2(head);
    }
    if file_len == 0 {
        bail!("the image file is empty");
    }
    Ok(Checked {
        format: Format::Raw,
        virtual_size: file_len,
    })
}

/// Free bytes an unprivileged user can still write on the filesystem that holds `dir`.
///
/// libvirt reports the root-reserved blocks as free as well, so a check against its figure could eat into the reserve.
///
/// # Errors
///
/// Fails when `statvfs` fails on `dir`.
#[cfg_attr(not(test), expect(dead_code, reason = "first caller: unit 15"))]
pub fn unprivileged_free_bytes(dir: &Path) -> Result<u64> {
    let stat = rustix::fs::statvfs(dir)
        .with_context(|| format!("reading the free space of {}", dir.display()))?;
    Ok(free_bytes_from(stat.f_bavail, stat.f_frsize))
}

fn free_bytes_from(available_blocks: u64, fragment_size: u64) -> u64 {
    available_blocks.saturating_mul(fragment_size)
}

/// Opens `path` read-only without following a final symlink and without blocking on a pipe, and refuses what is not
/// a regular file.
fn open_nofollow(path: &Path) -> Result<File> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .with_context(|| format!("opening {} without following a symlink", path.display()))?;
    let file = File::from(fd);
    let meta = file
        .metadata()
        .with_context(|| format!("reading {}", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    Ok(file)
}

/// Checks the path the kernel reports for the open `file` against the share and pool rules, so a directory or file
/// swapped or moved after `share_file` is caught.
fn confirm_location(file: &File, config: &Config, pool_dirs: &[PathBuf]) -> Result<()> {
    let meta = file.metadata().context("reading the open image file")?;
    if meta.nlink() == 0 {
        bail!("the image file was deleted after it was opened");
    }
    let link = format!("/proc/self/fd/{}", file.as_raw_fd());
    let real = std::fs::read_link(&link).context("reading the path of the open image file")?;
    if !config.host_share_dirs.iter().any(|d| real.starts_with(d)) {
        bail!(
            "the open image file is at {}, which is not inside host_share_dirs; it moved after the check",
            real.display()
        );
    }
    refuse_pool(&real, pool_dirs)
}

fn refuse_pool(real: &Path, pool_dirs: &[PathBuf]) -> Result<()> {
    if let Some(pool) = pool_dirs.iter().find(|d| real.starts_with(d)) {
        bail!(
            "{} is inside the storage pool directory {}; an image there is a volume, not a host file",
            real.display(),
            pool.display()
        );
    }
    Ok(())
}

fn refuse_compressed(path: &Path) -> Result<()> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if COMPRESSED.iter().any(|ext| name.ends_with(ext)) {
        bail!(
            "{} is a compressed file; decompress it first and name the decompressed image",
            path.display()
        );
    }
    Ok(())
}

fn be32(buf: &[u8], at: usize) -> Result<u32> {
    buf.get(at..at + 4)
        .and_then(|b| b.try_into().ok())
        .map(u32::from_be_bytes)
        .ok_or_else(|| anyhow!("the qcow2 header is truncated"))
}

fn be64(buf: &[u8], at: usize) -> Result<u64> {
    buf.get(at..at + 8)
        .and_then(|b| b.try_into().ok())
        .map(u64::from_be_bytes)
        .ok_or_else(|| anyhow!("the qcow2 header is truncated"))
}

fn check_qcow2(head: &[u8]) -> Result<Checked> {
    let version = be32(head, 4)?;
    if version != 2 && version != 3 {
        bail!("qcow2 version {version} is not supported; only versions 2 and 3 are");
    }
    if be64(head, 8)? != 0 || be32(head, 16)? != 0 {
        bail!("the qcow2 image names a backing file");
    }
    let cluster_bits = be32(head, 20)?;
    if !(9..=21).contains(&cluster_bits) {
        bail!("the qcow2 cluster size 2^{cluster_bits} is not valid");
    }
    let virtual_size = be64(head, 24)?;
    if virtual_size == 0 {
        bail!("the qcow2 image has a virtual size of zero");
    }
    if be32(head, 32)? != 0 {
        bail!("the qcow2 image is encrypted");
    }
    let header_len = if version == 3 {
        let len = be32(head, 100)?;
        if len < 104 || !len.is_multiple_of(8) {
            bail!("the qcow2 header length {len} is not valid");
        }
        let incompatible = be64(head, 72)?;
        if incompatible & INCOMPAT_DATA_FILE != 0 {
            bail!("the qcow2 image uses an external data file");
        }
        if incompatible & !INCOMPAT_KNOWN != 0 {
            bail!(
                "the qcow2 image sets incompatible feature bits {:#x} that this server does not know",
                incompatible & !INCOMPAT_KNOWN
            );
        }
        len
    } else {
        72
    };
    // The extensions end inside the first cluster, and `head` may hold less than that.
    let limit = head.len().min(1 << cluster_bits);
    check_extensions(head, usize::try_from(header_len)?, limit)?;
    Ok(Checked {
        format: Format::Qcow2,
        virtual_size,
    })
}

/// Walks the header extensions from `start` and refuses a data-file extension and a list that does not end with the
/// end marker before `limit`.
fn check_extensions(head: &[u8], start: usize, limit: usize) -> Result<()> {
    let mut at = start;
    loop {
        if at.checked_add(8).is_none_or(|end| end > limit) {
            bail!("the qcow2 header extensions are truncated or have no end");
        }
        let kind = be32(head, at)?;
        let len = u64::from(be32(head, at + 4)?);
        if kind == 0 {
            return Ok(());
        }
        if kind == EXT_DATA_FILE {
            bail!("the qcow2 image has a data file header extension");
        }
        let next = (at as u64)
            .checked_add(8)
            .and_then(|n| n.checked_add(len.next_multiple_of(8)));
        match next.and_then(|n| usize::try_from(n).ok()) {
            Some(next) if next <= limit => at = next,
            _ => bail!("the qcow2 header extensions are truncated"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;

    const MAGIC: [u8; 4] = *b"QFI\xfb";
    const GIB: u64 = 1 << 30;

    /// A qcow2 header of `version` in a zero-filled 4 KiB buffer: 64 KiB clusters, `GIB` of virtual size, no backing
    /// file, no encryption, an empty extension list.
    fn header(version: u32) -> Vec<u8> {
        let mut h = vec![0u8; 4096];
        h[..4].copy_from_slice(&MAGIC);
        h[4..8].copy_from_slice(&version.to_be_bytes());
        h[20..24].copy_from_slice(&16u32.to_be_bytes());
        h[24..32].copy_from_slice(&GIB.to_be_bytes());
        if version == 3 {
            h[96..100].copy_from_slice(&4u32.to_be_bytes());
            h[100..104].copy_from_slice(&104u32.to_be_bytes());
        }
        h
    }

    /// Writes one header extension at `at` and returns the offset where the next one starts.
    fn extension(h: &mut [u8], at: usize, kind: u32, data: &[u8]) -> usize {
        h[at..at + 4].copy_from_slice(&kind.to_be_bytes());
        h[at + 4..at + 8].copy_from_slice(&u32::try_from(data.len()).unwrap().to_be_bytes());
        h[at + 8..at + 8 + data.len()].copy_from_slice(data);
        at + 8 + data.len().next_multiple_of(8)
    }

    fn refusal(buf: &[u8], forced_raw: bool, file_len: u64) -> String {
        format!(
            "{:#}",
            check_head(buf, forced_raw, file_len).expect_err("the header is refused")
        )
    }

    #[test]
    fn a_clean_qcow2_of_either_version_passes() {
        for version in [2, 3] {
            let checked = check_head(&header(version), false, 200_000).unwrap();
            assert_eq!(
                checked,
                Checked {
                    format: Format::Qcow2,
                    virtual_size: GIB
                },
                "version {version}"
            );
        }
    }

    #[test]
    fn extensions_other_than_a_data_file_pass_and_are_stepped_over_padded() {
        let mut h = header(3);
        // A five-byte payload pads to eight, so the next extension starts 16 bytes on.
        let next = extension(&mut h, 104, 0x6803_f857, b"abcde");
        extension(&mut h, next, 0x2385_2875, &[0; 24]);
        assert!(check_head(&h, false, 200_000).is_ok());
    }

    #[test]
    fn a_file_without_the_magic_is_raw_and_its_size_is_the_files() {
        let checked = check_head(b"\x00\x01 not qcow2", false, 12_345).unwrap();
        assert_eq!(
            checked,
            Checked {
                format: Format::Raw,
                virtual_size: 12_345
            }
        );
        let forced = check_head(b"\x00\x01 not qcow2", true, 12_345).unwrap();
        assert_eq!(forced.format, Format::Raw);
    }

    #[test]
    fn an_empty_file_is_refused() {
        assert!(refusal(b"", false, 0).contains("empty"));
    }

    #[test]
    fn a_forced_raw_file_with_the_qcow2_magic_is_refused() {
        let msg = refusal(&header(3), true, 200_000);
        assert!(msg.contains("raw") && msg.contains("qcow2 magic"), "{msg}");
    }

    #[test]
    fn a_backing_file_is_refused() {
        let mut h = header(3);
        h[8..16].copy_from_slice(&512u64.to_be_bytes());
        h[16..20].copy_from_slice(&9u32.to_be_bytes());
        assert!(refusal(&h, false, 200_000).contains("backing file"));
        // The size alone gives the same answer.
        let mut h = header(2);
        h[16..20].copy_from_slice(&9u32.to_be_bytes());
        assert!(refusal(&h, false, 200_000).contains("backing file"));
    }

    #[test]
    fn the_external_data_file_bit_is_refused() {
        let mut h = header(3);
        h[72..80].copy_from_slice(&0b100u64.to_be_bytes());
        assert!(refusal(&h, false, 200_000).contains("external data file"));
        // The dirty, corrupt, compression type and extended L2 bits are not this refusal.
        let mut h = header(3);
        h[72..80].copy_from_slice(&0b1_1011u64.to_be_bytes());
        assert!(check_head(&h, false, 200_000).is_ok());
    }

    #[test]
    fn an_unknown_incompatible_feature_bit_is_refused() {
        for bit in [5u32, 6, 32, 63] {
            let mut h = header(3);
            h[72..80].copy_from_slice(&(1u64 << bit).to_be_bytes());
            let msg = refusal(&h, false, 200_000);
            assert!(msg.contains("incompatible feature"), "bit {bit}: {msg}");
        }
    }

    /// Each signature is the one QEMU probes for: `block/vmdk.c` (`KDMV`, `COWD` and a `#` descriptor), `block/qed.h`
    /// (`QED_MAGIC`, bytes `QED\0`), `block/vhdx.c` (`vhdxfile`), `block/vpc.c` (`conectix`, which a dynamic VHD
    /// repeats at offset 0), `block/vdi.c` (`VDI_SIGNATURE` after the 64-byte text, little endian) and
    /// `crypto/block-luks-priv.h` (`LUKS\xba\xbe`); gzip is RFC 1952, zstd is RFC 8878, xz is its file format
    /// specification and bzip2 starts with `BZh`.
    #[test]
    fn a_signature_of_another_format_is_refused_by_name() {
        let table: [(&str, usize, &[u8]); 12] = [
            ("VMDK", 0, b"KDMV"),
            ("VMDK", 0, b"COWD"),
            ("VMDK", 0, b"# Disk DescriptorFile\nversion=1\n"),
            ("QED", 0, b"QED\0"),
            ("VHDX", 0, b"vhdxfile"),
            ("VHD", 0, b"conectix"),
            ("VDI", 64, &[0x7f, 0x10, 0xda, 0xbe]),
            ("LUKS", 0, b"LUKS\xba\xbe"),
            ("gzip", 0, &[0x1f, 0x8b, 0x08]),
            ("zstd", 0, &[0x28, 0xb5, 0x2f, 0xfd]),
            ("xz", 0, &[0xfd, b'7', b'z', b'X', b'Z', 0]),
            ("bzip2", 0, b"BZh9"),
        ];
        for (name, at, signature) in table {
            let mut head = vec![0u8; 4096];
            head[at..at + signature.len()].copy_from_slice(signature);
            for forced_raw in [false, true] {
                let msg = refusal(&head, forced_raw, 200_000);
                assert!(
                    msg.contains(name),
                    "{name} (forced raw {forced_raw}): {msg}"
                );
                let compressed = ["gzip", "zstd", "xz", "bzip2"].contains(&name);
                assert_eq!(msg.contains("decompress"), compressed, "{name}: {msg}");
            }
        }
        // The same bytes anywhere else, or a short head, are raw data.
        let mut head = vec![0u8; 4096];
        head[512..520].copy_from_slice(b"conectix");
        head[200..204].copy_from_slice(&[0x7f, 0x10, 0xda, 0xbe]);
        assert!(check_head(&head, false, 200_000).is_ok());
        assert!(check_head(&[0x7f, 0x10], false, 200_000).is_ok());
    }

    #[test]
    fn a_data_file_header_extension_is_refused() {
        let mut h = header(3);
        let next = extension(&mut h, 104, 0x6803_f857, &[0; 8]);
        extension(&mut h, next, 0x4441_5441, b"/etc/shadow");
        assert!(refusal(&h, false, 200_000).contains("data file"));
        let mut h = header(2);
        extension(&mut h, 72, 0x4441_5441, b"x");
        assert!(refusal(&h, false, 200_000).contains("data file"));
    }

    #[test]
    fn an_encrypted_image_is_refused() {
        for method in [1u32, 2] {
            let mut h = header(3);
            h[32..36].copy_from_slice(&method.to_be_bytes());
            assert!(
                refusal(&h, false, 200_000).contains("encrypted"),
                "method {method}"
            );
        }
    }

    #[test]
    fn a_version_other_than_2_or_3_is_refused() {
        for version in [0u32, 1, 4, u32::MAX] {
            let msg = refusal(&header(version), false, 200_000);
            assert!(msg.contains("version"), "version {version}: {msg}");
        }
    }

    #[test]
    fn an_unparseable_extension_list_is_refused() {
        // The payload, padded to eight bytes, runs one step past the end of the buffer.
        let mut h = header(3);
        h[104..108].copy_from_slice(&0x6803_f857u32.to_be_bytes());
        h[108..112].copy_from_slice(&3985u32.to_be_bytes());
        assert!(refusal(&h, false, 200_000).contains("extensions"));
        // The payload length is far beyond anything, and must not overflow.
        let mut h = header(3);
        h[104..108].copy_from_slice(&0x6803_f857u32.to_be_bytes());
        h[108..112].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(refusal(&h, false, 200_000).contains("extensions"));
        // No end marker before the buffer ends.
        let mut h = header(3);
        let mut at = 104;
        while at + 8 <= h.len() {
            at = extension(&mut h, at, 0x6803_f857, &[]);
        }
        assert!(refusal(&h, false, 200_000).contains("extensions"));
    }

    #[test]
    fn a_truncated_or_malformed_header_is_refused() {
        assert!(refusal(&MAGIC, false, 200_000).contains("truncated"));
        assert!(refusal(&header(3)[..60], false, 200_000).contains("truncated"));
        // A version 3 header of 100 bytes, or of 108, is not a length qemu writes.
        for length in [100u32, 108, 0] {
            let mut h = header(3);
            h[100..104].copy_from_slice(&length.to_be_bytes());
            assert!(
                refusal(&h, false, 200_000).contains("header length"),
                "{length}"
            );
        }
        let mut h = header(3);
        h[100..104].copy_from_slice(&8192u32.to_be_bytes());
        assert!(refusal(&h, false, 200_000).contains("truncated"));
        for bits in [0u32, 8, 22, u32::MAX] {
            let mut h = header(3);
            h[20..24].copy_from_slice(&bits.to_be_bytes());
            assert!(
                refusal(&h, false, 200_000).contains("cluster"),
                "bits {bits}"
            );
        }
        let mut h = header(3);
        h[24..32].copy_from_slice(&0u64.to_be_bytes());
        assert!(refusal(&h, false, 200_000).contains("virtual size"));
    }

    #[test]
    fn the_free_space_arithmetic_is_exact_and_does_not_overflow() {
        assert_eq!(free_bytes_from(7, 4096), 28_672);
        assert_eq!(free_bytes_from(0, 4096), 0);
        assert_eq!(free_bytes_from(u64::MAX, 4096), u64::MAX);
    }

    #[test]
    fn free_space_on_a_directory_is_positive_and_within_the_filesystem() {
        let dir = std::env::temp_dir();
        let free = unprivileged_free_bytes(&dir).unwrap();
        let stat = rustix::fs::statvfs(&dir).unwrap();
        assert!(free > 0);
        assert!(free <= stat.f_blocks * stat.f_frsize);
        assert!(free <= stat.f_bfree * stat.f_frsize);
        assert!(unprivileged_free_bytes(&dir.join("vmm-image-no-such-dir")).is_err());
    }

    /// A scratch tree with a share directory, an outside directory and a pool directory inside the share, removed
    /// when dropped.
    struct Tree {
        root: PathBuf,
        share: PathBuf,
        outside: PathBuf,
        pool: PathBuf,
        config: Config,
    }

    impl Tree {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("vmm-image-{name}-{}", std::process::id()))
                .canonicalize_or_self();
            let _ = fs::remove_dir_all(&root);
            let share = root.join("share");
            let outside = root.join("outside");
            let pool = share.join("pool");
            fs::create_dir_all(&pool).unwrap();
            fs::create_dir_all(&outside).unwrap();
            let share = share.canonicalize().unwrap();
            let pool = pool.canonicalize().unwrap();
            let outside = outside.canonicalize().unwrap();
            let config = Config {
                host_share_dirs: vec![share.clone()],
                ..Config::default()
            };
            Self {
                root,
                share,
                outside,
                pool,
                config,
            }
        }

        fn pools(&self) -> Vec<PathBuf> {
            vec![self.pool.clone()]
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    trait CanonicalizeOrSelf {
        fn canonicalize_or_self(self) -> PathBuf;
    }

    impl CanonicalizeOrSelf for PathBuf {
        fn canonicalize_or_self(self) -> PathBuf {
            self.canonicalize().unwrap_or(self)
        }
    }

    fn s(p: &Path) -> &str {
        p.to_str().unwrap()
    }

    fn open_err(tree: &Tree, path: &Path, forced_raw: bool) -> String {
        format!(
            "{:#}",
            open_source(&tree.config, &tree.pools(), s(path), forced_raw)
                .expect_err("the source is refused")
        )
    }

    #[test]
    fn open_source_returns_the_checked_head_of_a_share_file() {
        let tree = Tree::new("ok");
        let mut bytes = header(3);
        bytes.extend_from_slice(&[7; 10_000]);
        let image = tree.share.join("disk.qcow2");
        fs::write(&image, &bytes).unwrap();

        let source = open_source(&tree.config, &tree.pools(), s(&image), false).unwrap();
        assert_eq!(source.checked.format, Format::Qcow2);
        assert_eq!(source.checked.virtual_size, GIB);
        assert_eq!(source.file_len, bytes.len() as u64);
        assert_eq!(source.head, bytes, "the whole short file is the head");
        assert_eq!(source.path, image);

        let raw = tree.share.join("disk.img");
        fs::write(&raw, vec![1u8; 100_000]).unwrap();
        let source = open_source(&tree.config, &tree.pools(), s(&raw), false).unwrap();
        assert_eq!(source.checked.format, Format::Raw);
        assert_eq!(source.checked.virtual_size, 100_000);
        assert_eq!(source.head.len(), HEAD_LEN);
        assert_eq!(source.head, vec![1u8; HEAD_LEN]);
    }

    #[test]
    fn open_source_applies_forced_raw_and_the_header_refusals() {
        let tree = Tree::new("checks");
        let image = tree.share.join("disk.img");
        fs::write(&image, header(3)).unwrap();
        assert!(open_err(&tree, &image, true).contains("qcow2 magic"));
        let mut h = header(3);
        h[8..16].copy_from_slice(&512u64.to_be_bytes());
        fs::write(&image, h).unwrap();
        assert!(open_err(&tree, &image, false).contains("backing file"));
    }

    #[test]
    fn a_compressed_file_name_is_refused_with_the_advice_to_decompress() {
        let tree = Tree::new("compressed");
        for name in [
            "a.img.zst",
            "a.raw.gz",
            "a.qcow2.xz",
            "a.img.bz2",
            "a.zip",
            "A.IMG.ZST",
        ] {
            let image = tree.share.join(name);
            fs::write(&image, vec![1u8; 4096]).unwrap();
            let msg = open_err(&tree, &image, false);
            assert!(msg.contains("decompress"), "{name}: {msg}");
        }
        // A link with a plain name to a compressed file is refused by the name it resolves to.
        let packed = tree.share.join("real.img.zst");
        fs::write(&packed, vec![1u8; 4096]).unwrap();
        let link = tree.share.join("plain.img");
        symlink(&packed, &link).unwrap();
        assert!(open_err(&tree, &link, false).contains("decompress"));
    }

    #[test]
    fn a_path_outside_host_share_dirs_is_refused() {
        let tree = Tree::new("outside");
        let secret = tree.outside.join("secret.img");
        fs::write(&secret, vec![1u8; 4096]).unwrap();
        assert!(open_err(&tree, &secret, false).contains("host_share_dirs"));
        // A symlink inside the share that points outside resolves outside.
        let link = tree.share.join("link.img");
        symlink(&secret, &link).unwrap();
        assert!(open_err(&tree, &link, false).contains("host_share_dirs"));
        assert!(open_err(&tree, Path::new("relative.img"), false).contains("absolute"));
        assert!(open_err(&tree, &tree.share, false).contains("regular file"));
    }

    #[test]
    fn a_path_that_resolves_into_a_pool_directory_is_refused() {
        let tree = Tree::new("pool");
        let volume = tree.pool.join("vm.img");
        fs::write(&volume, vec![1u8; 4096]).unwrap();
        assert!(open_err(&tree, &volume, false).contains("storage pool"));
        // A link outside the pool directory that resolves into it is refused too.
        let link = tree.share.join("to-pool.img");
        symlink(&volume, &link).unwrap();
        assert!(open_err(&tree, &link, false).contains("storage pool"));
    }

    #[test]
    fn a_pool_directory_given_as_a_symlink_or_with_dots_still_refuses_its_files() {
        let tree = Tree::new("pool-spelling");
        let volume = tree.pool.join("vm.img");
        fs::write(&volume, vec![1u8; 4096]).unwrap();
        let link = tree.outside.join("pool-link");
        symlink(&tree.pool, &link).unwrap();
        let dotted = tree.share.join("pool/../pool");
        let missing = tree.outside.join("no-such-pool");
        for (spelling, pool) in [("symlink", link), ("dots", dotted)] {
            let pools = [missing.clone(), pool];
            let err = open_source(&tree.config, &pools, s(&volume), false)
                .expect_err("the volume is in a pool");
            assert!(
                format!("{err:#}").contains("storage pool"),
                "{spelling}: {err:#}"
            );
        }
    }

    #[test]
    fn a_symlink_swapped_in_after_the_check_is_refused_by_the_open() {
        let tree = Tree::new("nofollow");
        let target = tree.outside.join("secret.img");
        fs::write(&target, vec![1u8; 4096]).unwrap();
        let swapped = tree.share.join("disk.img");
        symlink(&target, &swapped).unwrap();
        assert!(open_nofollow(&swapped).is_err());

        let plain = tree.share.join("plain.img");
        fs::write(&plain, vec![1u8; 4096]).unwrap();
        assert!(open_nofollow(&plain).is_ok());
    }

    #[test]
    fn a_file_that_is_not_a_regular_file_is_refused_without_blocking() {
        let tree = Tree::new("special");
        assert!(format!("{:#}", open_nofollow(&tree.share).unwrap_err()).contains("regular file"));
        let fifo = tree.share.join("pipe.img");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from(0o600),
            0,
        )
        .unwrap();
        assert!(format!("{:#}", open_nofollow(&fifo).unwrap_err()).contains("regular file"));
    }

    #[test]
    fn a_file_moved_outside_the_share_after_the_open_is_refused() {
        let tree = Tree::new("moved");
        let image = tree.share.join("disk.img");
        fs::write(&image, vec![1u8; 4096]).unwrap();
        let file = open_nofollow(&image).unwrap();
        confirm_location(&file, &tree.config, &tree.pools()).unwrap();

        fs::rename(&image, tree.outside.join("disk.img")).unwrap();
        let msg = format!(
            "{:#}",
            confirm_location(&file, &tree.config, &tree.pools()).unwrap_err()
        );
        assert!(msg.contains("host_share_dirs"), "{msg}");
    }

    #[test]
    fn a_file_moved_into_a_pool_directory_after_the_open_is_refused() {
        let tree = Tree::new("moved-pool");
        let image = tree.share.join("disk.img");
        fs::write(&image, vec![1u8; 4096]).unwrap();
        let file = open_nofollow(&image).unwrap();
        fs::rename(&image, tree.pool.join("disk.img")).unwrap();
        let msg = format!(
            "{:#}",
            confirm_location(&file, &tree.config, &tree.pools()).unwrap_err()
        );
        assert!(msg.contains("storage pool"), "{msg}");
    }

    #[test]
    fn a_file_deleted_after_the_open_is_refused() {
        let tree = Tree::new("deleted");
        let image = tree.share.join("disk.img");
        fs::write(&image, vec![1u8; 4096]).unwrap();
        let file = open_nofollow(&image).unwrap();
        fs::remove_file(&image).unwrap();
        let msg = format!(
            "{:#}",
            confirm_location(&file, &tree.config, &tree.pools()).unwrap_err()
        );
        assert!(msg.contains("deleted"), "{msg}");
    }

    #[test]
    fn read_head_fails_when_the_file_shrank_after_the_size_was_read() {
        let tree = Tree::new("shrunk");
        let image = tree.share.join("disk.img");
        fs::write(&image, vec![1u8; 100]).unwrap();
        let file = open_nofollow(&image).unwrap();
        assert!(read_head(&file, 4096).is_err());
        assert_eq!(read_head(&file, 100).unwrap(), vec![1u8; 100]);
    }
}
