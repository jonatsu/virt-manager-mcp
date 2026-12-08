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
use virt::connect::Connect;
use virt::storage_vol::StorageVol;
use virt::stream::Stream;

use crate::config::Config;
use crate::hypervisor::resolve_existing;
use crate::shutdown::Shutdown;
use crate::templates::DiskFormat;

/// The bytes `read_head` returns at most; a qcow2 header and its extensions fit the first cluster, 64 KiB by default.
pub const HEAD_LEN: usize = 64 * 1024;

/// The format a checked image has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Qcow2,
    Raw,
}

impl Format {
    /// The word libvirt's XML uses for the format.
    pub fn as_str(self) -> &'static str {
        DiskFormat::from(self).as_str()
    }

    /// The extension of the volume that holds an image of this format.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Qcow2 => "qcow2",
            Self::Raw => "img",
        }
    }
}

impl From<Format> for DiskFormat {
    fn from(format: Format) -> Self {
        match format {
            Format::Qcow2 => Self::Qcow2,
            Format::Raw => Self::Raw,
        }
    }
}

/// What `check_head` found out about an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checked {
    pub format: Format,
    /// The disk size a guest sees, in bytes.
    pub virtual_size: u64,
}

/// An open, checked image file.
#[derive(Debug)]
pub struct Source {
    /// The open file; its read position is not defined, so read with offsets. The upload reads the rest of the image
    /// from it and never opens `path` again.
    pub file: File,
    /// The resolved path the file was opened from.
    pub path: PathBuf,
    /// The first bytes of the file, which `check_head` accepted.
    pub head: Vec<u8>,
    pub checked: Checked,
    /// The file's size in bytes, from the open file.
    pub file_len: u64,
    /// The bytes of the file that hold data: its length, or the space allocated to it when that is less, because a
    /// sparse file costs no more to store than its data.
    pub data_len: u64,
}

/// Name endings of compressed images, which the server does not unpack.
const COMPRESSED: [&str; 5] = [".zst", ".gz", ".xz", ".bz2", ".zip"];

/// The magic a qcow2 file starts with.
pub(crate) const QCOW2_MAGIC: [u8; 4] = *b"QFI\xfb";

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
/// (`VDI_SIGNATURE`, little endian, after the 64-byte text). libvirt's `src/storage_file/storage_file_probe.c` probes
/// two more: the UML COW image (`OOOM`), which names a backing file, and ploop (`WithouFreSpacExt`). `crypto/block-luks-priv.h` gives LUKS. The compressed
/// formats follow RFC 1952 (gzip), RFC 8878 (zstd, magic 0xFD2FB528 little endian), the xz file format specification
/// and the bzip2 `BZh` stream header.
const FOREIGN: [Foreign; 14] = [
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
        name: "UML COW",
        at: 0,
        signature: b"OOOM",
        compressed: false,
    },
    Foreign {
        name: "ploop",
        at: 0,
        signature: b"WithouFreSpacExt",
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

/// A qcow2 file may be longer than its virtual size by this fraction's divisor, and by `QCOW2_METADATA_FLOOR` more.
///
/// The file holds the guest's data, which fits the virtual size, and the format's own tables. Those are 8 bytes of L2
/// table and 2 bytes of refcount per cluster at most, so 10 bytes per 512-byte cluster at the smallest cluster size is
/// 1/51 of the virtual size, and 1/32 covers it. The floor covers the header, the L1 and refcount tables and the small
/// images, whose tables are large next to their data. A longer file holds something the disk does not: internal
/// snapshots, or a length set only to make the upload read zeros.
pub(crate) const QCOW2_METADATA_DIVISOR: u64 = 32;

/// See `QCOW2_METADATA_DIVISOR`.
pub(crate) const QCOW2_METADATA_FLOOR: u64 = 64 << 20;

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
    let meta = file
        .metadata()
        .with_context(|| format!("reading the size of {}", resolved.display()))?;
    let file_len = meta.len();
    let data_len = file_len.min(meta.blocks().saturating_mul(512));
    let head = read_head(&file, file_len)?;
    let checked = check_head(&head, forced_raw, file_len)
        .with_context(|| format!("checking {}", resolved.display()))?;
    Ok(Source {
        file,
        path: resolved,
        head,
        checked,
        file_len,
        data_len,
    })
}

/// Reads the first bytes of `file`, at most `HEAD_LEN` and never more than `file_len`.
///
/// # Errors
///
/// Fails when the file is shorter than `file_len` says, because it shrank after its size was read.
pub fn read_head(file: &File, file_len: u64) -> Result<Vec<u8>> {
    let len = usize::try_from(file_len).map_or(HEAD_LEN, |n| n.min(HEAD_LEN));
    let mut head = vec![0u8; len];
    file.read_exact_at(&mut head, 0)
        .context("reading the start of the image; the file changed while it was read")?;
    Ok(head)
}

/// The first `len` bytes of `vol`, through a download stream that every error path aborts, because `Stream` panics on
/// drop when freeing an unfinished stream fails. A volume shorter than `len` gives what it has. libvirt answers a
/// download while another volume is being copied into the pool, and a pool rescan is no part of it, so it reads what
/// the file holds now, which a stale record of the pool cannot.
///
/// # Errors
///
/// Fails when libvirt refuses the download or the stream fails.
pub fn download_head(conn: &Connect, vol: &StorageVol, len: u64) -> Result<Vec<u8>> {
    // The exit waits for the stream to end, and never refuses it: a cancelled copy checks and deletes through here.
    let _busy = crate::shutdown::process().hold("download of a volume's start");
    let stream = Stream::new(conn, 0).map_err(|e| anyhow!("{}", e.message()))?;
    if let Err(e) = vol.download(&stream, 0, len, 0) {
        let _ = stream.abort();
        bail!("cannot download the start of the volume: {}", e.message());
    }
    let mut head = Vec::new();
    let mut buf = vec![0; 4096];
    while (head.len() as u64) < len {
        match stream.recv(&mut buf) {
            Ok(0) => break,
            Ok(n) => head.extend_from_slice(&buf[..n]),
            Err(e) => {
                let _ = stream.abort();
                bail!("cannot download the start of the volume: {}", e.message());
            }
        }
    }
    // The download may hold more than `len`, and the stream is not at its end, so it is aborted, not finished.
    let _ = stream.abort();
    head.truncate(usize::try_from(len).unwrap_or(usize::MAX));
    Ok(head)
}

/// Checks the first bytes `head` of an image of `file_len` bytes and returns its format and virtual size.
///
/// Bytes that start with the qcow2 magic are a qcow2 image, and `forced_raw` refuses them. Bytes that start with the
/// signature of another image format, an encrypted volume or compressed data are refused, `forced_raw` or not. Any
/// other bytes are a raw image whose size is the file's. A qcow2 image must be version 2 or 3, must name no backing
/// file, no external data file, no encryption and no data-file header extension, its extension list must parse, and
/// its file must not be longer than its virtual size plus room for its tables.
///
/// # Errors
///
/// Fails on each of those refusals, and on an empty file.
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
        return check_qcow2(head, file_len);
    }
    if file_len == 0 {
        bail!("the image file is empty");
    }
    Ok(Checked {
        format: Format::Raw,
        virtual_size: file_len,
    })
}

/// The format an agent may force for an image: raw, whatever the file's start looks like.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ForcedFormat {
    Raw,
}

/// The granularity of zero detection: a run of zeros shorter than this is sent as data.
pub const BLOCK: usize = 4096;

/// A stretch of a buffer that `chunks` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Run {
    /// Bytes to send.
    Data(std::ops::Range<usize>),
    /// Whole blocks of zeros, which travel as a hole.
    Zero(std::ops::Range<usize>),
}

/// Splits `buf` into data runs and zero runs at `BLOCK` granularity.
pub fn chunks(buf: &[u8]) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for (index, block) in buf.chunks(BLOCK).enumerate() {
        let range = index * BLOCK..index * BLOCK + block.len();
        let zero = block.iter().all(|b| *b == 0);
        match runs.last_mut() {
            Some(Run::Zero(r)) if zero => r.end = range.end,
            Some(Run::Data(r)) if !zero => r.end = range.end,
            _ if zero => runs.push(Run::Zero(range)),
            _ => runs.push(Run::Data(range)),
        }
    }
    runs
}

/// Where `send_sparse` puts what it finds: bytes, and holes whose bytes are zeros.
pub trait SparseSink {
    /// Sends `bytes` to the volume at the current offset.
    fn data(&mut self, bytes: &[u8]) -> Result<()>;
    /// Skips `len` bytes of zeros.
    fn hole(&mut self, len: u64) -> Result<()>;
}

/// The first bytes of a qcow2 source that `send_sparse` sends as data, whatever they hold.
pub const DENSE_PREFIX: u64 = 1 << 20;

/// What `send_sparse` may do: how many bytes it reads, how much data it may send, and how much of the start it sends
/// as data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// The image's length; `send_sparse` never reads a byte past it.
    pub len: u64,
    /// The most bytes of data, not counting holes, that may be sent, the dense start included. The send fails at the
    /// first byte past it.
    pub budget: u64,
    /// The first bytes sent as data even where they are zeros.
    pub dense: u64,
}

impl Source {
    /// The plan for sending this image with at most `budget` bytes of data, not counting the start that goes as data.
    ///
    /// A qcow2 image sends its first `DENSE_PREFIX` bytes as data, because a hole leaves what the fresh qcow2 volume
    /// holds there, which is the volume's own metadata and not zeros. The check measured the file's data without those
    /// bytes, since they may be holes in the file, so the plan adds them, up to the file's length, to the budget.
    pub fn plan(&self, budget: u64) -> Plan {
        let dense = match self.checked.format {
            Format::Qcow2 => DENSE_PREFIX,
            Format::Raw => 0,
        };
        Plan {
            len: self.file_len,
            budget: budget.saturating_add(dense.min(self.file_len)),
            dense,
        }
    }
}

/// Sends the `plan.len` bytes of an image to `sink`: `head`, the checked start, first, then the rest read from `file`
/// at offsets, and never a byte past `plan.len`. Zero runs go as holes, except in the first `plan.dense` bytes.
///
/// # Errors
///
/// Fails when `head` is longer than `plan.len`, when the file is shorter than `plan.len`, when the data to send passes
/// `plan.budget`, and when the sink fails.
pub fn send_sparse(sink: &mut impl SparseSink, head: &[u8], file: &File, plan: Plan) -> Result<()> {
    let len = plan.len;
    if head.len() as u64 > len {
        bail!("the checked start of the image is longer than the image");
    }
    let mut out = Feeder {
        sink,
        offset: 0,
        hole: 0,
        sent: 0,
        plan,
    };
    out.feed(head)?;
    let mut buf = vec![0u8; READ_LEN];
    while out.offset < len {
        let n = usize::try_from(len - out.offset).map_or(READ_LEN, |rest| rest.min(READ_LEN));
        let at = out.offset;
        file.read_exact_at(&mut buf[..n], at).with_context(|| {
            format!("reading the image at byte {at}; the file changed while it was read")
        })?;
        out.feed(&buf[..n])?;
    }
    out.finish()
}

/// What `send_sparse` reads from the open file at a time after the checked start.
const READ_LEN: usize = 1 << 20;

/// Turns buffers into sink calls: data as it comes, and zero runs as holes joined across buffers.
struct Feeder<'a, S: SparseSink> {
    sink: &'a mut S,
    /// How many bytes of the image the sink has been given or has a hole pending for.
    offset: u64,
    /// Zeros not yet sent, which the next data or the end sends as one hole.
    hole: u64,
    /// The bytes of data given to the sink so far.
    sent: u64,
    plan: Plan,
}

impl<S: SparseSink> Feeder<'_, S> {
    fn feed(&mut self, buf: &[u8]) -> Result<()> {
        // The start that goes as data whatever it holds, then the rest split into data and zero runs.
        let dense = usize::try_from(self.plan.dense.saturating_sub(self.offset))
            .map_or(buf.len(), |n| n.min(buf.len()));
        if dense > 0 {
            self.data(&buf[..dense])?;
        }
        for run in chunks(&buf[dense..]) {
            match run {
                Run::Data(r) => self.data(&buf[dense + r.start..dense + r.end])?,
                Run::Zero(r) => self.hole += (r.end - r.start) as u64,
            }
        }
        self.offset += buf.len() as u64;
        Ok(())
    }

    fn data(&mut self, bytes: &[u8]) -> Result<()> {
        let total = self.sent.saturating_add(bytes.len() as u64);
        if total > self.plan.budget {
            bail!("{}", over_budget(self.plan.budget));
        }
        self.flush_hole()?;
        self.sink.data(bytes)?;
        self.sent = total;
        Ok(())
    }

    fn flush_hole(&mut self) -> Result<()> {
        if self.hole > 0 {
            let len = std::mem::take(&mut self.hole);
            self.sink.hole(len)?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.flush_hole()
    }
}

/// The refusal for an upload whose data passes `budget`. The check measured the file's data as the space allocated to
/// it (`Source::data_len`) and set the budget from that and the limits, so passing it means the file holds more data
/// than its allocated size showed, or grew after the check. A file system that compresses, such as btrfs or ZFS with
/// compression on, allocates less space than the data a file holds, so a compressible image meets this refusal.
fn over_budget(budget: u64) -> String {
    format!(
        "the image holds more than {budget} bytes ({} GiB) of data, the most this upload may send, which is the \
         smaller of limits.max_disk_image_gib and the free space of the disk pool's filesystem. The file has more \
         data than it had when it was checked, or more than its allocated size shows. A file system that compresses \
         files, such as btrfs or ZFS with compression on, allocates less space than the data holds. Copy the image \
         to a file system without compression, or make sure the file does not change while it is read",
        gib_text(budget)
    )
}

/// Uploads the image `source` into `vol`, which must be a fresh volume of the image's format and virtual size, over
/// `conn`. The stream is sparse: zero runs go as holes, which libvirt writes as a seek and a truncate, with no zeros.
/// A hole therefore leaves what the fresh volume already holds at that place. A fresh qcow2 volume holds its own
/// metadata in its first 200 KiB or so, so the first `DENSE_PREFIX` bytes of a qcow2 source go as data, zeros
/// included; elsewhere the fresh volume holds nothing, and a hole reads back as zeros. The upload is exactly
/// `source.file_len` bytes, the checked start first, and it carries at most `budget` bytes of data: it fails at the
/// first byte past that. With `progress`, the bytes the stream took, holes included, are added to it as they go.
///
/// Every error path aborts the stream, because `virt`'s `Stream` panics on drop when freeing an unfinished stream
/// fails, and because libvirt before 12.8.0 hangs when a connection closes with a stream open (`crate::shutdown`).
/// Once `shutdown` triggers, the next write fails and the upload takes that path.
///
/// # Errors
///
/// Fails when libvirt refuses the upload, when the file changed while it was read, when its data passes `budget`,
/// when the shutdown has started or when the stream breaks. The volume is then in an undefined state, and the caller
/// deletes it.
pub fn upload_sparse(
    conn: &Connect,
    vol: &StorageVol,
    source: &Source,
    budget: u64,
    progress: Option<&std::sync::atomic::AtomicU64>,
    shutdown: &Shutdown,
) -> Result<()> {
    shutdown.check()?;
    let stream = Stream::new(conn, 0).map_err(|e| anyhow!("opening a stream: {}", e.message()))?;
    if let Err(e) = vol.upload(
        &stream,
        0,
        source.file_len,
        virt_sys::VIR_STORAGE_VOL_UPLOAD_SPARSE_STREAM,
    ) {
        let _ = stream.abort();
        bail!("starting the upload: {}", e.message());
    }
    let own = std::sync::atomic::AtomicU64::new(0);
    let sent = send_unless_shut_down(
        &mut CountingSink {
            inner: StreamSink(&stream),
            count: progress.unwrap_or(&own),
        },
        source,
        budget,
        shutdown,
    );
    settle_upload(sent, stream)
}

/// Sends `source` to `sink` as `send_sparse` does with `source.plan(budget)`, except that the first write after
/// `shutdown` triggers fails with "the server is shutting down", so a copy in flight stops there and takes its error
/// path.
///
/// # Errors
///
/// Fails as `send_sparse` does, and when the shutdown has started.
pub fn send_unless_shut_down(
    sink: &mut impl SparseSink,
    source: &Source,
    budget: u64,
    shutdown: &Shutdown,
) -> Result<()> {
    let mut sink = CancelSink {
        inner: sink,
        shutdown,
    };
    send_sparse(&mut sink, &source.head, &source.file, source.plan(budget))
}

/// The two ends of an upload stream, apart so that a test can see which one a run takes. Both consume the stream, as
/// `virt`'s do.
trait UploadEnd {
    /// Ends the stream after all its data, which makes libvirt finish the volume.
    fn finish(self) -> Result<()>;
    /// Gives the stream up, which frees it on both sides.
    fn abort(self);
}

impl UploadEnd for Stream {
    fn finish(self) -> Result<()> {
        Stream::finish(self).map_err(|e| anyhow!("finishing the upload: {}", e.message()))
    }

    fn abort(self) {
        let _ = Stream::abort(self);
    }
}

/// Finishes `end` when `sent` says all the data went, and aborts it when it did not, with `sent`'s error.
fn settle_upload(sent: Result<()>, end: impl UploadEnd) -> Result<()> {
    match sent {
        Ok(()) => end.finish(),
        Err(e) => {
            end.abort();
            Err(e)
        }
    }
}

/// A sink that fails once the shutdown has started, before it passes anything on, so that a copy in flight stops at its
/// next write and takes its error path.
struct CancelSink<'a, S> {
    inner: &'a mut S,
    shutdown: &'a Shutdown,
}

impl<S: SparseSink> SparseSink for CancelSink<'_, S> {
    fn data(&mut self, bytes: &[u8]) -> Result<()> {
        self.shutdown.check()?;
        self.inner.data(bytes)
    }

    fn hole(&mut self, len: u64) -> Result<()> {
        self.shutdown.check()?;
        self.inner.hole(len)
    }
}

/// A sink that adds the bytes its inner sink took, data and holes alike, to a counter, so that a transfer reports how
/// much of the image has gone. A call that fails adds nothing.
pub struct CountingSink<'a, S> {
    pub inner: S,
    pub count: &'a std::sync::atomic::AtomicU64,
}

impl<S: SparseSink> SparseSink for CountingSink<'_, S> {
    fn data(&mut self, bytes: &[u8]) -> Result<()> {
        self.inner.data(bytes)?;
        self.count
            .fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    fn hole(&mut self, len: u64) -> Result<()> {
        self.inner.hole(len)?;
        self.count
            .fetch_add(len, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

/// A libvirt stream as a sink.
struct StreamSink<'a>(&'a Stream);

impl SparseSink for StreamSink<'_> {
    fn data(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            match self.0.send(bytes) {
                Ok(0) => bail!("the upload stream accepted no data"),
                Ok(n) => bytes = &bytes[n..],
                Err(e) => bail!("sending data: {}", e.message()),
            }
        }
        Ok(())
    }

    fn hole(&mut self, len: u64) -> Result<()> {
        send_hole(self.0, len)
    }
}

/// Skips `len` bytes of the upload with `virStreamSendHole`, which `virt` 0.4.3 does not wrap.
fn send_hole(stream: &Stream, len: u64) -> Result<()> {
    let len = i64::try_from(len).context("a hole is longer than libvirt takes")?;
    // SAFETY: `stream.as_ptr()` is the pointer of a live stream, which is neither finished nor freed while the caller
    // holds the borrow, and `virStreamSendHole` only reads its arguments. Flags is 0, the only value libvirt defines.
    let rc = unsafe { virt_sys::virStreamSendHole(stream.as_ptr(), len, 0) };
    if rc < 0 {
        bail!(
            "skipping a hole: {}",
            virt::error::Error::last_error().message()
        );
    }
    Ok(())
}

/// Refuses the start `head` of a volume that is not an image of the `expected` format, or names a backing file.
///
/// `head` is the start of the volume as it lies in the file now, `capacity` the volume's capacity in bytes. It is
/// judged as `check_head` judges an image to import: a volume of `expected` raw must not start like a qcow2 image or any
/// other image or container format, so libvirt would not probe it as one, and a volume of `expected` qcow2 must be a
/// version 2 or 3 image with no backing file, no external data file and no encryption. The file's length is not
/// checked, because `capacity` stands in for it.
///
/// # Errors
///
/// Fails on each of those refusals, and when the head shows another format than `expected`.
pub fn verify_head(head: &[u8], capacity: u64, expected: Format) -> Result<()> {
    let checked = check_head(head, expected == Format::Raw, capacity)?;
    if checked.format != expected {
        bail!(
            "the volume starts like a {} image, not a {} one",
            checked.format.as_str(),
            expected.as_str()
        );
    }
    Ok(())
}

/// Checks the volume `vol` that was just written: its first bytes, read through a download stream, must be an image of
/// the `expected` format with no backing file (`verify_head`).
///
/// libvirt's record of a volume goes stale after a copy (`vol-dumpxml` can show a backing file that the file no longer
/// has, `docs/research/2026-11-24-custom-templates-build-probes.md`, probe 4), and a rescan that would refresh it is
/// refused while another volume is being copied into the pool. A download reads the file itself and needs neither. The
/// caller deletes the volume when this fails.
///
/// # Errors
///
/// Fails when the volume cannot be read, and on each refusal of `verify_head`.
pub fn verify_volume(conn: &Connect, vol: &StorageVol, expected: Format) -> Result<()> {
    let capacity = vol
        .get_info()
        .map_err(|e| anyhow!("reading the size of the new volume: {}", e.message()))?
        .capacity;
    let head = download_head(conn, vol, HEAD_LEN as u64).context("reading the new volume")?;
    verify_head(&head, capacity, expected)
}

/// Refuses an image whose virtual size is above `max_disk_gib`, whose data is above `max_image_gib` or does not fit
/// into `free` bytes. With `import_advice`, the refusal for data above `max_image_gib` also says to import the image
/// with `template_create`, which a server where agents may make templates offers.
///
/// # Errors
///
/// Fails on each of those, naming the limit and the figures.
pub fn check_size_limits(
    max_disk_gib: u64,
    max_image_gib: u64,
    virtual_size: u64,
    data_len: u64,
    free: u64,
    import_advice: bool,
) -> Result<()> {
    const GIB: u64 = 1 << 30;
    if virtual_size > max_disk_gib.saturating_mul(GIB) {
        bail!(
            "the image's virtual size is {} GiB, above manage.max_disk_gib = {max_disk_gib}",
            gib_text(virtual_size)
        );
    }
    if data_len > max_image_gib.saturating_mul(GIB) {
        let advice = if import_advice {
            "; import it with template_create, which runs in the background and has its own caps, and make the VM \
             with create_vm_from_template"
        } else {
            ""
        };
        bail!(
            "the image holds {} GiB of data, above limits.max_disk_image_gib = {max_image_gib}{advice}",
            gib_text(data_len)
        );
    }
    if data_len > free {
        bail!(
            "the image holds {} GiB of data, and the disk pool's filesystem has {} GiB free for an ordinary user",
            gib_text(data_len),
            gib_text(free)
        );
    }
    Ok(())
}

/// The most data an upload may send: the smaller of the `max_image_gib` cap and the `free` bytes of the pool's
/// filesystem. `check_size_limits` measured the file once, so the upload counts what it sends against this instead.
pub fn upload_budget(max_image_gib: u64, free: u64) -> u64 {
    max_image_gib.saturating_mul(1 << 30).min(free)
}

/// The image copies in flight in this process, each with the data it may still send.
///
/// A copy checks the pool's free space once, before it uploads. Copies that start together would each find the space
/// free, and together fill it, so every copy reserves its budget here first and a copy is refused when the budgets in
/// flight and its own pass the free space. A copy that becomes a VM, such as a `create_vm` `disk_image`, also counts
/// toward `manage.max_vms`, because a VM exists only once its copy is defined; an import or a capture of a template
/// does not. A reservation holds the record by reference count, so a transfer thread can own it.
#[derive(Debug, Default, Clone)]
pub struct Reservations {
    state: std::sync::Arc<std::sync::Mutex<ReservationState>>,
}

#[derive(Debug, Default)]
struct ReservationState {
    /// The number the next reservation gets.
    next: u64,
    /// Each reservation in flight.
    held: Vec<Held>,
}

/// What a reservation is for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    /// A copy that becomes a VM.
    VmCopy,
    /// An import or a capture that becomes the template of this name.
    Template(String),
}

#[derive(Debug)]
struct Held {
    id: u64,
    /// The data the copy may still send, in bytes.
    budget: u64,
    /// Whether the copy becomes a VM and so takes one of `manage.max_vms`.
    vm: bool,
    /// The name of the agent-made template the copy becomes, whose bytes `manage.max_template_gib` counts once they
    /// are on disk and, until then, through this reservation. The reservation also holds the name against a
    /// `template_delete`.
    template: Option<String>,
}

impl ReservationState {
    fn reserved(&self) -> u64 {
        self.held
            .iter()
            .fold(0u64, |sum, held| sum.saturating_add(held.budget))
    }

    /// Refuses while a template copy is in flight. libvirt counts a volume copy as an asynchronous job of the pool for
    /// as long as it runs and refuses a rescan of the pool meanwhile, which every import, capture, create and first
    /// start of a UEFI VM relies on, so one template copy runs at a time.
    fn check_no_template_copy(&self) -> Result<()> {
        if self.held.iter().any(|held| held.template.is_some()) {
            bail!("another import or capture is copying a template; try again when it finishes");
        }
        Ok(())
    }

    /// Adds a reservation of `budget` bytes, refusing it when the budgets in flight and its own pass `free`.
    fn add(&mut self, budget: u64, free: u64, kind: Kind) -> Result<u64> {
        let reserved = self.reserved();
        if reserved.saturating_add(budget) > free {
            bail!(
                "another image copy is running and may still write {} GiB; this one may write up to {} GiB, and the \
                 disk pool's filesystem has {} GiB free for an ordinary user; try again when the other copy has \
                 finished",
                gib_text(reserved),
                gib_text(budget),
                gib_text(free)
            );
        }
        let id = self.next;
        self.next += 1;
        self.held.push(Held {
            id,
            budget,
            vm: kind == Kind::VmCopy,
            template: match kind {
                Kind::Template(name) => Some(name),
                Kind::VmCopy => None,
            },
        });
        Ok(id)
    }
}

impl Reservations {
    fn lock(&self) -> std::sync::MutexGuard<'_, ReservationState> {
        // The state is a list that every operation leaves whole, so a panic in another thread leaves it valid.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Reserves `budget` bytes of the `free` bytes for a copy that becomes a VM, and holds the reservation until the
    /// guard drops.
    ///
    /// `room` runs first, under the record's lock, so that two copies cannot both pass a check against the count: it
    /// gets the number of VM copies in flight and refuses with its own error, such as for `manage.max_vms`.
    ///
    /// # Errors
    ///
    /// Fails with `room`'s error, and when the reservations in flight and `budget` together pass `free`.
    pub fn reserve(
        &self,
        budget: u64,
        free: u64,
        room: impl FnOnce(usize) -> Result<()>,
    ) -> Result<ImageReservation> {
        let mut state = self.lock();
        room(state.held.iter().filter(|held| held.vm).count())?;
        let id = state.add(budget, free, Kind::VmCopy)?;
        Ok(self.guard(id))
    }

    /// Reserves `budget` bytes of the `free` bytes for a copy that is no VM, such as the import or the capture of a
    /// template, and holds the reservation until the guard drops. It takes no VM slot. The reservation also holds the
    /// template's `name`, which `holds_template` reports until the guard drops. Only one template reservation exists
    /// at a time.
    ///
    /// # Errors
    ///
    /// Fails when another import or capture holds a template reservation, and when the reservations in flight and
    /// `budget` together pass `free`.
    pub fn reserve_template(&self, name: &str, budget: u64, free: u64) -> Result<ImageReservation> {
        let mut state = self.lock();
        state.check_no_template_copy()?;
        let id = state.add(budget, free, Kind::Template(name.to_string()))?;
        drop(state);
        Ok(self.guard(id))
    }

    fn guard(&self, id: u64) -> ImageReservation {
        ImageReservation {
            owner: self.clone(),
            id,
        }
    }

    /// The bytes that the imports and captures in flight may still write, which the template cap counts beside what is
    /// on disk.
    pub fn template_bytes(&self) -> u64 {
        self.lock()
            .held
            .iter()
            .filter(|held| held.template.is_some())
            .fold(0u64, |sum, held| sum.saturating_add(held.budget))
    }

    /// Refuses while an import or a capture is copying a template, so that the caller stops before it reads the pool.
    /// `reserve_template` makes the same check again under the lock that reserves.
    ///
    /// # Errors
    ///
    /// Fails when a template reservation is in flight.
    pub fn check_no_template_copy(&self) -> Result<()> {
        self.lock().check_no_template_copy()
    }

    /// The name of the template that an import or a capture in flight is copying, `None` when none is.
    pub fn template_in_flight(&self) -> Option<String> {
        self.lock()
            .held
            .iter()
            .find_map(|held| held.template.clone())
    }

    /// Whether an import or a capture of template `name` is in flight.
    pub fn holds_template(&self, name: &str) -> bool {
        self.lock()
            .held
            .iter()
            .any(|held| held.template.as_deref() == Some(name))
    }

    /// How many reservations are in flight.
    #[cfg(test)]
    pub fn in_flight(&self) -> usize {
        self.lock().held.len()
    }
}

/// One copy's reservation in `Reservations`, released when it drops, whatever way the copy ends.
#[derive(Debug)]
pub struct ImageReservation {
    owner: Reservations,
    id: u64,
}

impl Drop for ImageReservation {
    fn drop(&mut self) {
        self.owner.lock().held.retain(|held| held.id != self.id);
    }
}

/// `bytes` in GiB, to two decimals.
pub fn gib_text(bytes: u64) -> String {
    format!("{:.2}", bytes as f64 / (1u64 << 30) as f64)
}

/// Free bytes an unprivileged user can still write on the filesystem that holds `dir`.
///
/// libvirt reports the root-reserved blocks as free as well, so a check against its figure could eat into the reserve.
///
/// # Errors
///
/// Fails when `statvfs` fails on `dir`.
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

fn check_qcow2(head: &[u8], file_len: u64) -> Result<Checked> {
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
    let allowed = virtual_size
        .saturating_add(virtual_size / QCOW2_METADATA_DIVISOR)
        .saturating_add(QCOW2_METADATA_FLOOR);
    if file_len > allowed {
        bail!(
            "the qcow2 file is {file_len} bytes, more than its virtual size of {virtual_size} bytes and the room its \
             tables need ({allowed} bytes); it holds data outside the disk, such as internal snapshots; copy the disk \
             out with qemu-img convert -O qcow2 first"
        );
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
    /// repeats at offset 0), `block/vdi.c` (`VDI_SIGNATURE` after the 64-byte text, little endian), libvirt's
    /// `storage_file_probe.c` (`OOOM` and `WithouFreSpacExt`) and `crypto/block-luks-priv.h` (`LUKS\xba\xbe`); gzip is RFC 1952, zstd is RFC 8878, xz is its file format
    /// specification and bzip2 starts with `BZh`.
    #[test]
    fn a_signature_of_another_format_is_refused_by_name() {
        let table: [(&str, usize, &[u8]); 14] = [
            ("VMDK", 0, b"KDMV"),
            ("VMDK", 0, b"COWD"),
            ("VMDK", 0, b"# Disk DescriptorFile\nversion=1\n"),
            ("QED", 0, b"QED\0"),
            ("VHDX", 0, b"vhdxfile"),
            ("VHD", 0, b"conectix"),
            ("VDI", 64, &[0x7f, 0x10, 0xda, 0xbe]),
            ("UML COW", 0, b"OOOM"),
            ("ploop", 0, b"WithouFreSpacExt"),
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

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        Data(Vec<u8>),
        Hole(u64),
    }

    /// A sink that records what `send_sparse` sends, and fails on request.
    #[derive(Default)]
    struct Recorder {
        events: Vec<Event>,
        /// Fails the call with this index, counting from zero.
        fail_at: Option<usize>,
        calls: usize,
    }

    impl Recorder {
        fn step(&mut self) -> Result<()> {
            let call = self.calls;
            self.calls += 1;
            if self.fail_at == Some(call) {
                bail!("the stream broke at call {call}");
            }
            Ok(())
        }

        /// The bytes the volume would hold: data as sent, holes as zeros.
        fn bytes(&self) -> Vec<u8> {
            let mut out = Vec::new();
            for event in &self.events {
                match event {
                    Event::Data(d) => out.extend_from_slice(d),
                    Event::Hole(n) => out.resize(out.len() + usize::try_from(*n).unwrap(), 0),
                }
            }
            out
        }
    }

    impl SparseSink for Recorder {
        fn data(&mut self, bytes: &[u8]) -> Result<()> {
            self.step()?;
            self.events.push(Event::Data(bytes.to_vec()));
            Ok(())
        }

        fn hole(&mut self, len: u64) -> Result<()> {
            self.step()?;
            self.events.push(Event::Hole(len));
            Ok(())
        }
    }

    #[test]
    fn the_progress_counter_counts_what_the_stream_took_and_not_a_failed_call() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let count = AtomicU64::new(0);
        let mut sink = CountingSink {
            inner: Recorder {
                fail_at: Some(3),
                ..Recorder::default()
            },
            count: &count,
        };
        sink.data(&[1; 100]).unwrap();
        sink.hole(4096).unwrap();
        sink.data(&[2; 50]).unwrap();
        assert_eq!(count.load(Ordering::Relaxed), 100 + 4096 + 50);
        // The fourth call breaks, and what it carried is not counted.
        assert!(sink.hole(8192).is_err());
        assert_eq!(count.load(Ordering::Relaxed), 100 + 4096 + 50);
        assert_eq!(sink.inner.events.len(), 3);
    }

    /// `n` bytes that are never zero and differ from block to block.
    fn data_of(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| (i / BLOCK) as u8 ^ seed ^ (i as u8 | 1))
            .map(|b| if b == 0 { 1 } else { b })
            .collect()
    }

    /// Writes `bytes` to a new file in `tree`'s share, opens it as `open_source` does and returns the source.
    fn source_of(tree: &Tree, name: &str, bytes: &[u8]) -> Source {
        let path = tree.share.join(name);
        fs::write(&path, bytes).unwrap();
        open_source(&tree.config, &tree.pools(), s(&path), false).unwrap()
    }

    fn send(source: &Source) -> Recorder {
        let mut sink = Recorder::default();
        send_sparse(&mut sink, &source.head, &source.file, source.plan(u64::MAX)).unwrap();
        sink
    }

    #[test]
    fn chunks_of_a_buffer_without_zero_blocks_is_one_data_run() {
        assert_eq!(
            chunks(&data_of(3 * BLOCK + 17, 3)),
            vec![Run::Data(0..3 * BLOCK + 17)]
        );
        assert_eq!(chunks(&[]), vec![]);
        assert_eq!(chunks(&[9; 100]), vec![Run::Data(0..100)]);
    }

    #[test]
    fn chunks_finds_leading_trailing_and_embedded_zero_runs() {
        let mut buf = vec![0u8; 2 * BLOCK];
        buf.extend(data_of(BLOCK, 1));
        buf.extend(vec![0u8; 3 * BLOCK]);
        buf.extend(data_of(2 * BLOCK, 2));
        buf.extend(vec![0u8; BLOCK]);
        assert_eq!(
            chunks(&buf),
            vec![
                Run::Zero(0..2 * BLOCK),
                Run::Data(2 * BLOCK..3 * BLOCK),
                Run::Zero(3 * BLOCK..6 * BLOCK),
                Run::Data(6 * BLOCK..8 * BLOCK),
                Run::Zero(8 * BLOCK..9 * BLOCK),
            ]
        );
    }

    #[test]
    fn chunks_sends_a_zero_run_that_does_not_fill_a_block_as_data() {
        // Data, then zeros from byte 2048 to 10240, then data: only the block 4096..8192 is all zeros.
        let mut buf = vec![5u8; 2048];
        buf.extend(vec![0u8; 8192]);
        buf.extend(vec![6u8; 2048]);
        assert_eq!(
            chunks(&buf),
            vec![
                Run::Data(0..BLOCK),
                Run::Zero(BLOCK..2 * BLOCK),
                Run::Data(2 * BLOCK..buf.len()),
            ]
        );
        // A run of fewer than a block stays data.
        let mut short = vec![5u8; BLOCK];
        short.extend(vec![0u8; BLOCK - 1]);
        short.extend(vec![5u8; BLOCK]);
        assert_eq!(chunks(&short), vec![Run::Data(0..short.len())]);
    }

    #[test]
    fn chunks_reads_a_short_last_block_as_a_block() {
        assert_eq!(chunks(&[0; 5000]), vec![Run::Zero(0..5000)]);
        let mut buf = vec![0u8; BLOCK];
        buf.extend(vec![0u8; 10]);
        buf[BLOCK + 3] = 1;
        assert_eq!(
            chunks(&buf),
            vec![Run::Zero(0..BLOCK), Run::Data(BLOCK..BLOCK + 10)]
        );
    }

    #[test]
    fn chunks_covers_a_buffer_without_gaps_and_zero_runs_are_zero() {
        let mut state = 12345u32;
        let mut buf = Vec::new();
        for _ in 0..200 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let len = (state >> 16) as usize % 9000;
            let zero = state & 1 == 0;
            buf.extend(vec![if zero { 0u8 } else { 7 }; len]);
        }
        let mut at = 0;
        for run in chunks(&buf) {
            let (range, zero) = match run {
                Run::Data(r) => (r, false),
                Run::Zero(r) => (r, true),
            };
            assert_eq!(range.start, at, "a run starts where the last ended");
            assert!(range.end > range.start);
            if zero {
                assert!(buf[range.clone()].iter().all(|b| *b == 0));
                assert_eq!(range.start % BLOCK, 0);
            }
            at = range.end;
        }
        assert_eq!(at, buf.len());
    }

    #[test]
    fn send_sparse_reproduces_a_file_with_every_kind_of_zero_run() {
        let tree = Tree::new("sparse-mix");
        let mut bytes = data_of(10_000, 1);
        bytes.extend(vec![0u8; 100 * 1024]);
        bytes.extend(data_of(5000, 2));
        bytes.extend(vec![0u8; 3 << 20]);
        bytes.extend(data_of(HEAD_LEN, 3));
        bytes.extend(vec![0u8; 2 << 20]);
        let source = source_of(&tree, "mix.img", &bytes);
        let sink = send(&source);
        assert_eq!(sink.bytes(), bytes);
        // The 3 MiB run starts and ends inside a block, so the hole covers it less up to two partial blocks, and it
        // is one hole although the run spans several reads.
        let big: Vec<u64> = sink
            .events
            .iter()
            .filter_map(|e| match e {
                Event::Hole(n) if *n >= 1 << 20 => Some(*n),
                _ => None,
            })
            .collect();
        assert!(
            big.len() == 2 && big[0] >= (3 << 20) - 2 * BLOCK as u64,
            "{big:?}"
        );
    }

    #[test]
    fn send_sparse_joins_zero_runs_across_reads_and_ends_with_a_trailing_hole() {
        let tree = Tree::new("sparse-join");
        let mut bytes = vec![0u8; 5 << 20];
        bytes.extend(data_of(BLOCK, 4));
        let source = source_of(&tree, "lead.img", &bytes);
        assert_eq!(
            send(&source).events,
            vec![Event::Hole(5 << 20), Event::Data(data_of(BLOCK, 4))]
        );

        let mut bytes = data_of(BLOCK, 5);
        bytes.extend(vec![0u8; 2 << 20]);
        let source = source_of(&tree, "trail.img", &bytes);
        assert_eq!(
            send(&source).events,
            vec![Event::Data(data_of(BLOCK, 5)), Event::Hole(2 << 20)]
        );
    }

    #[test]
    fn send_sparse_sends_the_checked_head_and_never_reads_those_bytes_again() {
        let tree = Tree::new("sparse-head");
        let bytes = data_of(HEAD_LEN + 3 * BLOCK, 6);
        let source = source_of(&tree, "head.img", &bytes);
        // Change the file under the open handle, as another process could after the check.
        let other = fs::OpenOptions::new()
            .write(true)
            .open(&source.path)
            .unwrap();
        other.write_all_at(&[0xEE; 4096], 0).unwrap();
        let sink = send(&source);
        assert_eq!(
            &sink.bytes()[..HEAD_LEN],
            &bytes[..HEAD_LEN],
            "the head is the checked buffer"
        );
        assert_eq!(&sink.bytes()[HEAD_LEN..], &bytes[HEAD_LEN..]);
    }

    #[test]
    fn send_sparse_reads_from_the_open_file_and_not_from_the_path() {
        let tree = Tree::new("sparse-path");
        let bytes = data_of(HEAD_LEN + 5 * BLOCK, 7);
        let source = source_of(&tree, "swap.img", &bytes);
        // Another file takes the name after the check: a reopen of the path would read it.
        let replacement = tree.share.join("replacement.img");
        fs::write(&replacement, data_of(bytes.len(), 99)).unwrap();
        fs::rename(&replacement, &source.path).unwrap();
        assert_eq!(send(&source).bytes(), bytes);
    }

    #[test]
    fn send_sparse_sends_no_more_than_the_length_the_check_saw() {
        let tree = Tree::new("sparse-grow");
        let bytes = data_of(HEAD_LEN + 2 * BLOCK, 8);
        let source = source_of(&tree, "grow.img", &bytes);
        // The file grows after the check, by data and by a long zero run.
        let other = fs::OpenOptions::new()
            .append(true)
            .open(&source.path)
            .unwrap();
        other
            .write_all_at(&data_of(1 << 20, 9), source.file_len)
            .unwrap();
        other
            .write_all_at(&[0u8; 1 << 20], source.file_len + (1 << 20))
            .unwrap();
        let sink = send(&source);
        assert_eq!(sink.bytes(), bytes, "the appended bytes are not sent");
    }

    #[test]
    fn send_sparse_refuses_a_file_that_shrank_and_a_head_longer_than_the_length() {
        let tree = Tree::new("sparse-short");
        let bytes = data_of(HEAD_LEN + 2 * BLOCK, 10);
        let source = source_of(&tree, "short.img", &bytes);
        fs::OpenOptions::new()
            .write(true)
            .open(&source.path)
            .unwrap()
            .set_len(HEAD_LEN as u64)
            .unwrap();
        let err = send_sparse(
            &mut Recorder::default(),
            &source.head,
            &source.file,
            source.plan(u64::MAX),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("changed"), "{err:#}");
        let short = Plan {
            len: 100,
            ..source.plan(u64::MAX)
        };
        let err =
            send_sparse(&mut Recorder::default(), &source.head, &source.file, short).unwrap_err();
        assert!(format!("{err:#}").contains("longer"), "{err:#}");
    }

    #[test]
    fn send_sparse_stops_at_the_first_sink_failure() {
        let tree = Tree::new("sparse-fail");
        let mut bytes = data_of(BLOCK, 11);
        bytes.extend(vec![0u8; 1 << 20]);
        bytes.extend(data_of(BLOCK, 12));
        let source = source_of(&tree, "fail.img", &bytes);
        let mut sink = Recorder {
            fail_at: Some(1),
            ..Recorder::default()
        };
        let err =
            send_sparse(&mut sink, &source.head, &source.file, source.plan(u64::MAX)).unwrap_err();
        assert!(format!("{err:#}").contains("broke"), "{err:#}");
        assert_eq!(sink.calls, 2, "nothing is sent after the failure");
    }

    /// An upload stream that records how it ended.
    struct FakeEnd<'a>(&'a std::cell::RefCell<Vec<&'static str>>);

    impl UploadEnd for FakeEnd<'_> {
        fn finish(self) -> Result<()> {
            self.0.borrow_mut().push("finish");
            Ok(())
        }

        fn abort(self) {
            self.0.borrow_mut().push("abort");
        }
    }

    /// A recording sink that starts the shutdown once it has taken its first call, as a signal arrives mid-copy.
    struct ShutsDownAfterFirstCall<'a> {
        inner: Recorder,
        shutdown: &'a Shutdown,
    }

    impl SparseSink for ShutsDownAfterFirstCall<'_> {
        fn data(&mut self, bytes: &[u8]) -> Result<()> {
            let taken = self.inner.data(bytes);
            self.shutdown.trigger();
            taken
        }

        fn hole(&mut self, len: u64) -> Result<()> {
            let taken = self.inner.hole(len);
            self.shutdown.trigger();
            taken
        }
    }

    #[test]
    fn an_upload_cancelled_mid_copy_fails_at_its_next_write_and_aborts_its_stream_without_finishing_it()
     {
        let tree = Tree::new("sparse-cancel");
        let mut bytes = data_of(BLOCK, 11);
        bytes.extend(vec![0u8; 1 << 20]);
        bytes.extend(data_of(BLOCK, 12));
        let source = source_of(&tree, "cancel.img", &bytes);
        let ends = std::cell::RefCell::new(Vec::new());

        // Without a shutdown the same upload runs to its end and finishes the stream.
        let calm = Shutdown::default();
        let sent = send_unless_shut_down(&mut Recorder::default(), &source, u64::MAX, &calm);
        settle_upload(sent, FakeEnd(&ends)).unwrap();
        assert_eq!(*ends.borrow(), ["finish"]);
        ends.borrow_mut().clear();

        // With one that starts after the first call, the second call fails, and the stream is aborted.
        let shutdown = Shutdown::default();
        let mut sink = ShutsDownAfterFirstCall {
            inner: Recorder::default(),
            shutdown: &shutdown,
        };
        let sent = send_unless_shut_down(&mut sink, &source, u64::MAX, &shutdown);
        let err = settle_upload(sent, FakeEnd(&ends)).unwrap_err();
        assert!(
            format!("{err:#}").contains("the server is shutting down"),
            "{err:#}"
        );
        assert_eq!(*ends.borrow(), ["abort"]);
        assert_eq!(sink.inner.calls, 1, "nothing is sent after the shutdown");
    }

    #[test]
    fn open_source_reports_the_data_a_sparse_file_holds_apart_from_its_length() {
        let tree = Tree::new("data-len");
        let dense = source_of(&tree, "dense.img", &data_of(1 << 20, 13));
        assert!(dense.data_len > 0 && dense.data_len <= dense.file_len);
        let sparse_path = tree.share.join("sparse.img");
        let f = fs::File::create(&sparse_path).unwrap();
        f.set_len(64 << 20).unwrap();
        f.write_all_at(&data_of(BLOCK, 14), 0).unwrap();
        let sparse = open_source(&tree.config, &tree.pools(), s(&sparse_path), false).unwrap();
        assert_eq!(sparse.file_len, 64 << 20);
        assert!(
            sparse.data_len < sparse.file_len / 2,
            "a 64 MiB file with one block of data has data_len {}",
            sparse.data_len
        );
    }

    /// A source that holds almost no data when it is opened and a lot by the time it is sent, as a file an agent fills
    /// during the upload. Returns the source and the data it held at the check.
    fn source_filled_after_the_check(tree: &Tree) -> (Source, u64) {
        let path = tree.share.join("filled.img");
        let f = fs::File::create(&path).unwrap();
        f.set_len(8 << 20).unwrap();
        f.write_all_at(&data_of(BLOCK, 20), 0).unwrap();
        let source = open_source(&tree.config, &tree.pools(), s(&path), false).unwrap();
        let measured = source.data_len;
        assert!(measured < 1 << 20, "the check saw {measured} bytes of data");
        f.write_all_at(&data_of(8 << 20, 21), 0).unwrap();
        (source, measured)
    }

    #[test]
    fn send_sparse_fails_when_the_data_passes_the_budget_and_sends_nothing_past_it() {
        let tree = Tree::new("sparse-budget");
        let (source, measured) = source_filled_after_the_check(&tree);
        let mut sink = Recorder::default();
        let err =
            send_sparse(&mut sink, &source.head, &source.file, source.plan(measured)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("more than") && msg.contains("data"), "{msg}");
        // The file holds more data than its allocated size showed, which is what a compressing file system makes of a
        // compressible image, so the refusal says so and what to do. It stays a refusal: nothing is sent past the budget.
        assert!(
            msg.contains("more than its allocated size shows")
                && msg.contains("file system that compresses")
                && msg.contains("btrfs")
                && msg.contains("ZFS"),
            "{msg}"
        );
        let data: usize = sink
            .events
            .iter()
            .map(|e| match e {
                Event::Data(d) => d.len(),
                Event::Hole(_) => 0,
            })
            .sum();
        assert!(data as u64 <= measured, "{data} bytes of data were sent");
    }

    #[test]
    fn send_sparse_sends_exactly_as_much_data_as_the_budget_allows() {
        let tree = Tree::new("sparse-budget-edge");
        let mut bytes = data_of(3 * BLOCK, 22);
        bytes.extend(vec![0u8; 1 << 20]);
        bytes.extend(data_of(2 * BLOCK, 23));
        let source = source_of(&tree, "edge.img", &bytes);
        let data_bytes = 5 * BLOCK as u64;
        let mut sink = Recorder::default();
        send_sparse(
            &mut sink,
            &source.head,
            &source.file,
            source.plan(data_bytes),
        )
        .unwrap();
        assert_eq!(sink.bytes(), bytes);
        let err = send_sparse(
            &mut Recorder::default(),
            &source.head,
            &source.file,
            source.plan(data_bytes - 1),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("more than"), "{err:#}");
    }

    #[test]
    fn the_upload_budget_is_the_smaller_of_the_cap_and_the_free_space() {
        let gib = 1u64 << 30;
        assert_eq!(upload_budget(8, 100 * gib), 8 * gib);
        assert_eq!(upload_budget(8, 3 * gib), 3 * gib);
        assert_eq!(upload_budget(u64::MAX, 3 * gib), 3 * gib);
    }

    /// The bytes of a qcow2 image whose clusters are `cluster_bits` wide: a header and zeros up to `len`, with one block
    /// of data at the end.
    fn qcow2_bytes(len: usize) -> Vec<u8> {
        let mut bytes = header(3);
        bytes.resize(len - BLOCK, 0);
        bytes.extend(data_of(BLOCK, 24));
        bytes
    }

    #[test]
    fn a_qcow2_source_sends_its_first_mebibyte_as_data_even_where_it_is_zeros() {
        let tree = Tree::new("sparse-dense");
        let bytes = qcow2_bytes(4 << 20);
        let path = tree.share.join("dense.qcow2");
        fs::write(&path, &bytes).unwrap();
        let source = open_source(&tree.config, &tree.pools(), s(&path), false).unwrap();
        assert_eq!(source.checked.format, Format::Qcow2);
        let sink = send(&source);
        assert_eq!(sink.bytes(), bytes);
        // The head and the rest of the first mebibyte arrive as two data calls, and then comes the one hole.
        let shape: Vec<String> = sink
            .events
            .iter()
            .map(|e| match e {
                Event::Data(d) => format!("data {}", d.len()),
                Event::Hole(n) => format!("hole {n}"),
            })
            .collect();
        let dense = DENSE_PREFIX as usize;
        assert_eq!(
            shape,
            [
                format!("data {HEAD_LEN}"),
                format!("data {}", dense - HEAD_LEN),
                format!("hole {}", (4 << 20) - dense - BLOCK),
                format!("data {BLOCK}")
            ]
        );
    }

    #[test]
    fn the_dense_start_of_a_qcow2_source_is_added_to_the_budget_and_capped_at_the_file() {
        let tree = Tree::new("sparse-dense-budget");
        // A qcow2 whose first MiB past the header is zeros and whose last block holds the only other data.
        let bytes = qcow2_bytes(4 << 20);
        let path = tree.share.join("budget.qcow2");
        fs::write(&path, &bytes).unwrap();
        let source = open_source(&tree.config, &tree.pools(), s(&path), false).unwrap();
        let sent = |budget| {
            send_sparse(
                &mut Recorder::default(),
                &source.head,
                &source.file,
                source.plan(budget),
            )
        };
        // The data outside the first MiB is one block; the first MiB comes on top, so the budget the check works
        // out from the file's data is enough.
        sent(BLOCK as u64).unwrap();
        let err = sent(BLOCK as u64 - 1).unwrap_err();
        assert!(format!("{err:#}").contains("more than"), "{err:#}");
        // A file shorter than the dense start adds only its own length.
        let small = fs::File::create(tree.share.join("small.qcow2")).unwrap();
        let mut head = header(3);
        head.resize(DENSE_PREFIX as usize / 2, 0);
        small.write_all_at(&head, 0).unwrap();
        let source = open_source(
            &tree.config,
            &tree.pools(),
            s(&tree.share.join("small.qcow2")),
            false,
        )
        .unwrap();
        assert_eq!(source.plan(0).budget, DENSE_PREFIX / 2);
        assert_eq!(source.plan(5).budget, DENSE_PREFIX / 2 + 5);
        assert_eq!(source.plan(u64::MAX).budget, u64::MAX);
    }

    #[test]
    fn a_raw_source_sends_its_zero_start_as_a_hole() {
        let tree = Tree::new("sparse-raw-start");
        let mut bytes = vec![0u8; 2 << 20];
        bytes.extend(data_of(BLOCK, 25));
        let source = source_of(&tree, "zero-start.img", &bytes);
        assert_eq!(source.checked.format, Format::Raw);
        assert!(matches!(send(&source).events[0], Event::Hole(_)));
    }

    #[test]
    fn a_qcow2_file_longer_than_its_virtual_size_and_the_metadata_allowance_is_refused() {
        let allowed = GIB + GIB / QCOW2_METADATA_DIVISOR + QCOW2_METADATA_FLOOR;
        assert!(check_head(&header(3), false, allowed).is_ok());
        assert!(check_head(&header(2), false, allowed).is_ok());
        for version in [2, 3] {
            let msg = refusal(&header(version), false, allowed + 1);
            assert!(
                msg.contains("virtual size") && msg.contains("qemu-img convert"),
                "{msg}"
            );
        }
        // A raw file is as long as its virtual size by definition, so only a qcow2 header sets the rule.
        assert!(check_head(b"\x00\x01 not qcow2", false, allowed * 8).is_ok());
    }

    const FREE: u64 = 10 * GIB;

    #[test]
    fn a_copy_is_refused_when_the_budgets_in_flight_and_its_own_pass_the_free_space() {
        let reservations = Reservations::default();
        let first = reservations.reserve(6 * GIB, FREE, |_| Ok(())).unwrap();
        let err = reservations
            .reserve(4 * GIB + 1, FREE, |_| Ok(()))
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("another image copy") && msg.contains("6.00") && msg.contains("10.00"),
            "{msg}"
        );
        // The refused copy holds nothing, and a copy that fits exactly is let in.
        assert_eq!(reservations.in_flight(), 1);
        let second = reservations.reserve(4 * GIB, FREE, |_| Ok(())).unwrap();
        assert_eq!(reservations.in_flight(), 2);
        drop((first, second));
    }

    #[test]
    fn dropping_a_reservation_frees_its_bytes_and_its_place_on_every_path() {
        let reservations = Reservations::default();
        let first = reservations.reserve(8 * GIB, FREE, |_| Ok(())).unwrap();
        assert!(reservations.reserve(8 * GIB, FREE, |_| Ok(())).is_err());
        drop(first);
        assert_eq!(reservations.in_flight(), 0);
        let again = reservations.reserve(8 * GIB, FREE, |_| Ok(())).unwrap();
        // A panic unwinds through the guard too, and the record stays usable after it.
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = reservations.reserve(1, FREE, |_| Ok(())).unwrap();
            panic!("the copy panicked");
        }));
        assert!(unwound.is_err());
        assert_eq!(reservations.in_flight(), 1);
        drop(again);
        assert_eq!(reservations.in_flight(), 0);
    }

    #[test]
    fn the_room_check_sees_the_copies_in_flight_and_its_refusal_reserves_nothing() {
        let reservations = Reservations::default();
        let seen = std::cell::RefCell::new(Vec::new());
        let a = reservations
            .reserve(1, FREE, |n| {
                seen.borrow_mut().push(n);
                Ok(())
            })
            .unwrap();
        let b = reservations
            .reserve(1, FREE, |n| {
                seen.borrow_mut().push(n);
                Ok(())
            })
            .unwrap();
        let err = reservations
            .reserve(1, FREE, |n| bail!("{n} VMs are the limit"))
            .unwrap_err();
        assert_eq!(*seen.borrow(), [0, 1]);
        assert!(err.to_string().contains("2 VMs are the limit"), "{err:#}");
        assert_eq!(reservations.in_flight(), 2);
        drop((a, b));
    }

    #[test]
    fn parallel_copies_cannot_all_pass_a_check_that_only_one_fits() {
        let reservations = Reservations::default();
        let granted = std::sync::atomic::AtomicUsize::new(0);
        let done = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let held = reservations.reserve(6 * GIB, FREE, |_| Ok(()));
                    if held.is_ok() {
                        granted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    // Every thread holds its result until all have asked, so none releases early.
                    done.wait();
                });
            }
        });
        assert_eq!(granted.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(reservations.in_flight(), 0);
    }

    #[test]
    fn a_space_reservation_shares_the_free_space_but_is_no_vm_slot() {
        let reservations = Reservations::default();
        let seen = std::cell::RefCell::new(Vec::new());
        let import = reservations.reserve_template("t-x", 6 * GIB, FREE).unwrap();
        // The import is in flight, yet the room check of a VM copy sees no copy that counts toward `max_vms`.
        let copy = reservations
            .reserve(3 * GIB, FREE, |n| {
                seen.borrow_mut().push(n);
                Ok(())
            })
            .unwrap();
        assert_eq!(*seen.borrow(), [0]);
        // A VM copy counts for the next one, and the import does not.
        let err = reservations
            .reserve(1, FREE, |n| bail!("{n} VMs are the limit"))
            .unwrap_err();
        assert!(err.to_string().contains("1 VMs are the limit"), "{err:#}");
        // The space is shared: 6 and 3 GiB are held, so another 2 GiB of a VM copy does not fit.
        let msg = format!(
            "{:#}",
            reservations.reserve(2 * GIB, FREE, |_| Ok(())).unwrap_err()
        );
        assert!(
            msg.contains("another image copy") && msg.contains("9.00") && msg.contains("2.00"),
            "{msg}"
        );
        assert_eq!(reservations.in_flight(), 2);
        // A VM copy of exactly the rest fits beside the import.
        let exact = reservations.reserve(GIB, FREE, |_| Ok(())).unwrap();
        drop((import, copy, exact));
        assert_eq!(reservations.in_flight(), 0);
        // The space is shared the other way too: a template copy that does not fit beside a VM copy is refused.
        let copy = reservations.reserve(9 * GIB, FREE, |_| Ok(())).unwrap();
        let msg = format!(
            "{:#}",
            reservations
                .reserve_template("t-x", 2 * GIB, FREE)
                .unwrap_err()
        );
        assert!(
            msg.contains("another image copy") && msg.contains("9.00"),
            "{msg}"
        );
        drop(copy);
    }

    #[test]
    fn the_template_bytes_in_flight_count_template_copies_only_and_end_with_their_reservations() {
        let reservations = Reservations::default();
        assert_eq!(reservations.template_bytes(), 0);
        let first = reservations.reserve_template("t-x", 3 * GIB, FREE).unwrap();
        // A copy that becomes a VM holds space too, but it is no template and counts toward no template cap.
        let copy = reservations.reserve(GIB, FREE, |_| Ok(())).unwrap();
        assert_eq!(reservations.template_bytes(), 3 * GIB);
        drop(first);
        assert_eq!(reservations.template_bytes(), 0);
        let second = reservations.reserve_template("t-x", 2 * GIB, FREE).unwrap();
        assert_eq!(reservations.template_bytes(), 2 * GIB);
        drop((second, copy));
        assert_eq!(reservations.template_bytes(), 0);
        // A refused import holds nothing.
        let held = reservations.reserve_template("t-x", 9 * GIB, FREE).unwrap();
        assert!(reservations.reserve_template("t-x", 2 * GIB, FREE).is_err());
        assert_eq!(reservations.template_bytes(), 9 * GIB);
        drop(held);
    }

    #[test]
    fn an_import_holds_its_template_name_until_its_reservation_drops() {
        let reservations = Reservations::default();
        assert!(!reservations.holds_template("t-a"));
        let a = reservations.reserve_template("t-a", GIB, FREE).unwrap();
        assert!(reservations.holds_template("t-a") && !reservations.holds_template("t-b"));
        // Only the exact name counts, and a copy that becomes a VM holds no template name.
        let copy = reservations.reserve(GIB, FREE, |_| Ok(())).unwrap();
        for other in ["t-", "t-ab", "", "T-A", "vm"] {
            assert!(!reservations.holds_template(other), "{other:?}");
        }
        // A refused import holds no name.
        assert!(reservations.reserve_template("t-b", GIB, FREE).is_err());
        assert!(!reservations.holds_template("t-b"));
        // The guard carries the name to the thread that ends the import.
        std::thread::spawn(move || drop(a)).join().unwrap();
        assert!(!reservations.holds_template("t-a"));
        let big = reservations.reserve_template("t-c", FREE + 1, FREE);
        assert!(big.is_err() && !reservations.holds_template("t-c"));
        drop(copy);
    }

    #[test]
    fn a_reservation_moves_to_another_thread_and_frees_its_bytes_there() {
        let reservations = Reservations::default();
        let held = reservations.reserve_template("t-x", 9 * GIB, FREE).unwrap();
        assert!(reservations.reserve_template("t-x", 2 * GIB, FREE).is_err());
        // A transfer thread owns its reservation, so it cannot borrow the record.
        std::thread::spawn(move || drop(held)).join().unwrap();
        assert_eq!(reservations.in_flight(), 0);
        reservations.reserve_template("t-x", 2 * GIB, FREE).unwrap();
    }

    #[test]
    fn a_volume_whose_start_is_the_expected_image_without_a_backing_file_passes() {
        verify_head(&header(3), GIB, Format::Qcow2).unwrap();
        verify_head(&header(2), GIB, Format::Qcow2).unwrap();
        verify_head(&[0; 4096], 4 * GIB, Format::Raw).unwrap();
        verify_head(b"\x00\x01 a boot sector", 4 * GIB, Format::Raw).unwrap();
        // A short volume gives a short head, and it is still the volume.
        verify_head(&[0; 512], 512, Format::Raw).unwrap();
    }

    #[test]
    fn a_volume_that_libvirt_would_read_as_another_image_or_that_names_a_backing_file_is_refused() {
        let msg =
            |head: &[u8], expected| format!("{:#}", verify_head(head, GIB, expected).unwrap_err());
        // A raw volume that starts with the qcow2 magic is read as qcow2 at the next rescan.
        let m = msg(&header(3), Format::Raw);
        assert!(m.contains("qcow2") && m.contains("raw"), "{m}");
        // A qcow2 volume with a backing file: the file's name sits after the header, its offset and size in it.
        let mut backed = header(3);
        backed[8..16].copy_from_slice(&512u64.to_be_bytes());
        backed[16..20].copy_from_slice(&11u32.to_be_bytes());
        let m = msg(&backed, Format::Qcow2);
        assert!(m.contains("backing file"), "{m}");
        // A qcow2 volume that has become raw data, and one of another image format.
        let m = msg(&[0; 4096], Format::Qcow2);
        assert!(m.contains("raw") && m.contains("qcow2"), "{m}");
        for (what, head) in [("VMDK", b"KDMV".as_slice()), ("gzip", &[0x1f, 0x8b][..])] {
            for expected in [Format::Raw, Format::Qcow2] {
                let m = msg(head, expected);
                assert!(m.contains(what), "{what}: {m}");
            }
        }
        // An empty raw volume is no image.
        assert!(verify_head(&[], 0, Format::Raw).is_err());
    }

    /// The library's seam for a copy in flight: a second template copy is refused, which keeps the pool free of two
    /// copies' asynchronous jobs.
    #[test]
    fn a_second_template_copy_is_refused_while_one_is_in_flight_and_allowed_when_it_ends() {
        let reservations = Reservations::default();
        assert_eq!(reservations.template_in_flight(), None);
        let first = reservations.reserve_template("t-a", GIB, FREE).unwrap();
        assert_eq!(reservations.template_in_flight().as_deref(), Some("t-a"));
        let err = reservations.reserve_template("t-b", GIB, FREE).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("another import or capture is copying a template")
                && msg.contains("try again when it finishes"),
            "{msg}"
        );
        assert!(!reservations.holds_template("t-b"));
        // A copy that becomes a VM is no template copy and is not refused for one.
        let vm_copy = reservations.reserve(GIB, FREE, |_| Ok(())).unwrap();
        drop(first);
        assert_eq!(reservations.template_in_flight(), None);
        reservations.reserve_template("t-b", GIB, FREE).unwrap();
        drop(vm_copy);
    }

    #[test]
    fn the_size_limits_hold_at_their_edges_and_the_refusals_carry_the_numbers() {
        let gib = 1u64 << 30;
        // Virtual size.
        check_size_limits(32, 8, 32 * gib, gib, 10 * gib, false).unwrap();
        let msg = format!(
            "{:#}",
            check_size_limits(32, 8, 32 * gib + 1, gib, 10 * gib, false).unwrap_err()
        );
        assert!(
            msg.contains("manage.max_disk_gib") && msg.contains("32"),
            "{msg}"
        );
        // Data size, with the way out for an image above the cap.
        check_size_limits(32, 8, 32 * gib, 8 * gib, 10 * gib, false).unwrap();
        let msg = format!(
            "{:#}",
            check_size_limits(32, 8, 32 * gib, 8 * gib + 1, 10 * gib, false).unwrap_err()
        );
        assert!(
            msg.contains("limits.max_disk_image_gib") && msg.contains("8"),
            "{msg}"
        );
        // Where agents may import, the refusal says how: template_create, then a VM from the template.
        assert!(!msg.contains("template_create"), "{msg}");
        let msg = format!(
            "{:#}",
            check_size_limits(32, 8, 32 * gib, 8 * gib + 1, 10 * gib, true).unwrap_err()
        );
        assert!(
            msg.contains("limits.max_disk_image_gib")
                && msg.contains("template_create")
                && msg.contains("create_vm_from_template"),
            "{msg}"
        );
        // The advice belongs to that refusal only: a virtual size or free space refusal gives none.
        for refusal in [
            check_size_limits(32, 8, 32 * gib + 1, gib, 10 * gib, true).unwrap_err(),
            check_size_limits(32, 8, 32 * gib, 8 * gib, 8 * gib - 1, true).unwrap_err(),
        ] {
            assert!(!format!("{refusal:#}").contains("template_create"));
        }
        // Free space.
        check_size_limits(32, 8, 32 * gib, 8 * gib, 8 * gib, false).unwrap();
        let msg = format!(
            "{:#}",
            check_size_limits(32, 8, 32 * gib, 8 * gib, 8 * gib - 1, false).unwrap_err()
        );
        assert!(msg.contains("free"), "{msg}");
        // A cap near the top of the range does not overflow.
        check_size_limits(u64::MAX, u64::MAX, 1, 1, 1, false).unwrap();
    }
}
