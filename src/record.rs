//! The record of an agent-made template: one 64 KiB JSON volume, `tpl@<name>.meta`, that says what the template is.
//!
//! The record is padded to a fixed length and carries the SHA-256 of its own content, so a torn or damaged write is
//! found when it is read. The checksum does not authenticate the record: anyone who can write the pool can forge one,
//! so the resolver takes volume names from the template name and never from a record.

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use virt::connect::Connect;
use virt::storage_pool::StoragePool;
use virt::storage_vol::StorageVol;
use virt::stream::Stream;

use crate::config::{Firmware, GuestOs, SecureBoot, Seed};
use crate::manage::{create_raw_volume, upload};
use crate::volnames;

/// The exact length of a record volume.
pub const RECORD_LEN: usize = 64 * 1024;

/// How often `write` uploads the record before it gives up: the first try and two retries.
const WRITE_TRIES: usize = 3;

/// Where an agent-made template came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// A copy of a VM the server created.
    Captured,
    /// A disk image file from a share directory.
    Imported,
}

/// How far the template's making got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// The copy is under way or failed; the template is not usable.
    Building,
    /// The copy finished.
    Ready,
}

/// The bus the template's disk was built on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiskBus {
    Virtio,
    Sata,
    Usb,
}

/// What a template record holds. Every field is data: none of it names a volume the server will open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub origin: Source,
    pub state: State,
    /// The ID of the capture or import that made the template.
    pub capture_id: String,
    /// The UUID of the captured VM; an import has none.
    pub vm_uuid: Option<String>,
    pub os: GuestOs,
    pub machine: String,
    pub disk_bus: DiskBus,
    pub firmware: Firmware,
    /// Path of the firmware code file the captured VM started with.
    pub firmware_code: Option<String>,
    /// SHA-256 of that file, in lower-case hex.
    pub firmware_sha256: Option<String>,
    pub secure_boot: SecureBoot,
    pub tpm: bool,
    pub memory_mib: Option<u64>,
    pub vcpus: Option<u32>,
    pub seed: Seed,
    pub hibernate: bool,
    /// Seconds since the epoch.
    pub created: u64,
}

/// The record's content as stored, with the checksum of that content beside it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    sha256: String,
    record: Record,
}

/// The lower-case hex SHA-256 of the record's JSON.
fn checksum(record: &Record) -> Result<String> {
    use sha2::{Digest, Sha256};
    let json = serde_json::to_vec(record)?;
    Ok(Sha256::digest(&json)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// The record as JSON with its checksum, padded with spaces to exactly `RECORD_LEN` bytes.
///
/// # Errors
///
/// Fails when the record does not fit.
pub fn encode(record: &Record) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(&serde_json::json!({
        "sha256": checksum(record)?,
        "record": record,
    }))?;
    if bytes.len() > RECORD_LEN {
        bail!(
            "the record is {} bytes, over the {RECORD_LEN} it may take",
            bytes.len()
        );
    }
    bytes.resize(RECORD_LEN, b' ');
    Ok(bytes)
}

/// The most characters of a parse error that `decode` keeps. An unknown field's name is in the error and has no bound.
const PARSE_ERROR_CHARS: usize = 200;

/// The longest `capture_id` a record may hold.
const CAPTURE_ID_MAX: usize = 64;

/// The smallest memory a record may ask for, as in the config's templates.
const MEMORY_MIB_MIN: u64 = 256;

/// Reads a record back from the bytes `encode` made.
///
/// # Errors
///
/// Fails when the length is not `RECORD_LEN`, the JSON does not parse, the checksum does not match the content, or a
/// value is out of bounds: `vcpus` of 0, `memory_mib` under 256, a `capture_id` over 64 characters or with any
/// character but ASCII letters, digits, `-` and `_`, a `firmware_sha256` that is not 64 hexadecimal characters, or a
/// `firmware_code` that is not an absolute path of at most 4096 bytes without control characters.
pub fn decode(bytes: &[u8]) -> Result<Record> {
    if bytes.len() != RECORD_LEN {
        bail!("the record is {} bytes, not {RECORD_LEN}", bytes.len());
    }
    let envelope: Envelope = serde_json::from_slice(bytes)
        .map_err(|e| anyhow!("the record does not parse: {}", clip(&e.to_string())))?;
    if checksum(&envelope.record)? != envelope.sha256 {
        bail!("the record fails its checksum");
    }
    check_bounds(&envelope.record)?;
    Ok(envelope.record)
}

/// `text` cut to `PARSE_ERROR_CHARS` characters, with `...` where it was cut.
fn clip(text: &str) -> String {
    match text.char_indices().nth(PARSE_ERROR_CHARS) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_string(),
    }
}

/// Refuses the values a record may not hold, because agents see them and the server uses them to build VMs.
fn check_bounds(record: &Record) -> Result<()> {
    if record.vcpus == Some(0) {
        bail!("the record's vcpus is 0");
    }
    if record.memory_mib.is_some_and(|mib| mib < MEMORY_MIB_MIN) {
        bail!("the record's memory_mib is under {MEMORY_MIB_MIN}, the smallest VM");
    }
    let id = &record.capture_id;
    if id.len() > CAPTURE_ID_MAX
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!(
            "the record's capture_id is over {CAPTURE_ID_MAX} characters or has a character but ASCII letters, digits, '-' and '_'"
        );
    }
    if let Some(sum) = &record.firmware_sha256
        && (sum.len() != SHA256_HEX_LEN || !sum.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        bail!("the record's firmware_sha256 is not {SHA256_HEX_LEN} hexadecimal characters");
    }
    if let Some(code) = &record.firmware_code
        && (!code.starts_with('/')
            || code.len() > FIRMWARE_CODE_MAX
            || code.chars().any(char::is_control))
    {
        bail!(
            "the record's firmware_code is not an absolute path of at most {FIRMWARE_CODE_MAX} bytes without control \
             characters"
        );
    }
    Ok(())
}

/// The length of a SHA-256 in hexadecimal.
const SHA256_HEX_LEN: usize = 64;

/// The longest firmware code path a record may name, in bytes: Linux's `PATH_MAX`.
const FIRMWARE_CODE_MAX: usize = 4096;

/// A place that keeps record volumes, which the real pool and a test fake both are.
pub trait RecordStore {
    /// Stores `bytes` as volume `volume`, replacing what it held.
    fn write(&self, volume: &str, bytes: &[u8]) -> Result<()>;
    /// The bytes of volume `volume`.
    fn read(&self, volume: &str) -> Result<Vec<u8>>;
}

/// Stores the record of template `template`, reads it back and compares. A write that does not read back is tried
/// twice more.
///
/// # Errors
///
/// Fails when the record does not fit or no try reads back what it wrote.
pub fn write(store: &dyn RecordStore, template: &str, record: &Record) -> Result<()> {
    let volume = volnames::template_meta_name(template);
    let bytes = encode(record)?;
    let mut last = anyhow!("no try was made");
    for attempt in 1..=WRITE_TRIES {
        let tried = store.write(&volume, &bytes).and_then(|()| {
            if store.read(&volume)? == bytes {
                Ok(())
            } else {
                bail!("the record read back differs from what was written")
            }
        });
        match tried {
            Ok(()) => return Ok(()),
            Err(e) => {
                tracing::warn!("writing record '{volume}', try {attempt} of {WRITE_TRIES}: {e:#}");
                last = e;
            }
        }
    }
    Err(last.context(format!(
        "writing record '{volume}' failed {WRITE_TRIES} times"
    )))
}

/// The pool's record volumes.
pub struct PoolStore<'a> {
    pub conn: &'a Connect,
    pub pool: &'a StoragePool,
}

impl RecordStore for PoolStore<'_> {
    fn write(&self, volume: &str, bytes: &[u8]) -> Result<()> {
        match StorageVol::lookup_by_name(self.pool, volume) {
            Ok(vol) => upload(self.conn, &vol, bytes),
            Err(_) => create_raw_volume(self.conn, self.pool, volume, bytes).map(|_| ()),
        }
    }

    /// Reads a volume of exactly `RECORD_LEN` bytes. A volume of another length is refused without reading it, so a
    /// large file under a `.meta` name costs nothing.
    fn read(&self, volume: &str) -> Result<Vec<u8>> {
        let vol = StorageVol::lookup_by_name(self.pool, volume)
            .map_err(|e| anyhow!("no volume '{volume}': {}", e.message()))?;
        let capacity = vol
            .get_info()
            .map_err(|e| anyhow!("{}", e.message()))?
            .capacity;
        if capacity != RECORD_LEN as u64 {
            bail!("the record is {capacity} bytes, not {RECORD_LEN}");
        }
        // `Stream` panics on drop when freeing an unfinished stream fails, so every error path aborts it.
        // The exit waits for the stream to end, and never refuses it: a cancelled import reads its record to delete it.
        let _busy = crate::shutdown::process().hold("read of a record");
        let stream = Stream::new(self.conn, 0).map_err(|e| anyhow!("{}", e.message()))?;
        if let Err(e) = vol.download(&stream, 0, RECORD_LEN as u64, 0) {
            let _ = stream.abort();
            bail!("{}", e.message());
        }
        let mut bytes = Vec::with_capacity(RECORD_LEN);
        let mut buf = vec![0; 16 * 1024];
        loop {
            match stream.recv(&mut buf) {
                Ok(0) => break,
                Ok(n) => bytes.extend_from_slice(&buf[..n]),
                Err(e) => {
                    let _ = stream.abort();
                    bail!("{}", e.message());
                }
            }
            if bytes.len() > RECORD_LEN {
                let _ = stream.abort();
                bail!("the volume gave more than {RECORD_LEN} bytes");
            }
        }
        stream.finish().map_err(|e| anyhow!("{}", e.message()))?;
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;

    use super::*;

    pub(crate) fn sample() -> Record {
        Record {
            origin: Source::Captured,
            state: State::Ready,
            capture_id: "cap-1".into(),
            vm_uuid: Some("5f6a0f8e-3c3e-4f0c-9b53-0d5d6f1c2a11".into()),
            os: GuestOs::Windows,
            machine: "pc-q35-9.2".into(),
            disk_bus: DiskBus::Sata,
            firmware: Firmware::Uefi,
            firmware_code: Some("/usr/share/OVMF/OVMF_CODE_4M.ms.fd".into()),
            firmware_sha256: Some("ab".repeat(32)),
            secure_boot: SecureBoot::Setup,
            tpm: true,
            memory_mib: Some(4096),
            vcpus: Some(4),
            seed: Seed::None,
            hibernate: true,
            created: 1_764_000_000,
        }
    }

    /// A store in memory. `bad_reads` is how many of the next reads return a damaged copy.
    #[derive(Default)]
    struct Fake {
        volumes: RefCell<HashMap<String, Vec<u8>>>,
        writes: Cell<usize>,
        bad_reads: Cell<usize>,
    }

    impl RecordStore for Fake {
        fn write(&self, volume: &str, bytes: &[u8]) -> Result<()> {
            self.writes.set(self.writes.get() + 1);
            self.volumes
                .borrow_mut()
                .insert(volume.to_string(), bytes.to_vec());
            Ok(())
        }

        fn read(&self, volume: &str) -> Result<Vec<u8>> {
            let mut bytes = self
                .volumes
                .borrow()
                .get(volume)
                .cloned()
                .ok_or_else(|| anyhow!("no volume {volume}"))?;
            if self.bad_reads.get() > 0 {
                self.bad_reads.set(self.bad_reads.get() - 1);
                bytes[10] ^= 0x01;
            }
            Ok(bytes)
        }
    }

    #[test]
    fn a_record_survives_encode_and_decode_at_exactly_64_kib() {
        let bytes = encode(&sample()).unwrap();
        assert_eq!(bytes.len(), RECORD_LEN);
        assert_eq!(decode(&bytes).unwrap(), sample());
        // The padding is spaces, so the volume is readable as text.
        assert_eq!(*bytes.last().unwrap(), b' ');
    }

    #[test]
    fn a_changed_byte_in_the_content_fails_the_checksum() {
        let mut bytes = encode(&sample()).unwrap();
        let at = bytes
            .windows(14)
            .position(|w| w == b"\"memory_mib\":4")
            .expect("the memory value is in the record")
            + 13;
        assert_eq!(bytes[at], b'4');
        bytes[at] = b'5';
        let err = decode(&bytes).unwrap_err().to_string();
        assert!(err.contains("checksum"), "{err}");
    }

    #[test]
    fn a_record_of_the_wrong_length_is_refused() {
        let bytes = encode(&sample()).unwrap();
        for cut in [0, 100, RECORD_LEN - 1] {
            let err = decode(&bytes[..cut]).unwrap_err().to_string();
            assert!(err.contains("65536"), "{cut}: {err}");
        }
        let mut longer = bytes.clone();
        longer.push(b' ');
        assert!(decode(&longer).unwrap_err().to_string().contains("65536"));
    }

    #[test]
    fn bytes_that_are_not_a_record_are_refused() {
        for junk in [vec![0; RECORD_LEN], vec![b'x'; RECORD_LEN]] {
            assert!(decode(&junk).is_err());
        }
        let mut text = br#"{"sha256":"00","record":{"origin":"captured"}}"#.to_vec();
        text.resize(RECORD_LEN, b' ');
        assert!(decode(&text).is_err());
    }

    #[test]
    fn a_record_with_bounds_broken_is_refused_whatever_its_checksum() {
        let cases = [
            (
                "vcpus",
                Record {
                    vcpus: Some(0),
                    ..sample()
                },
            ),
            (
                "memory_mib",
                Record {
                    memory_mib: Some(255),
                    ..sample()
                },
            ),
            (
                "capture_id",
                Record {
                    capture_id: "a".repeat(65),
                    ..sample()
                },
            ),
            (
                "capture_id",
                Record {
                    capture_id: "a b".into(),
                    ..sample()
                },
            ),
            (
                "capture_id",
                Record {
                    capture_id: "tpl@x.qcow2".into(),
                    ..sample()
                },
            ),
            (
                "capture_id",
                Record {
                    capture_id: "caf\u{e9}".into(),
                    ..sample()
                },
            ),
            (
                "firmware_sha256",
                Record {
                    firmware_sha256: Some("ab".repeat(31)),
                    ..sample()
                },
            ),
            (
                "firmware_sha256",
                Record {
                    firmware_sha256: Some(format!("{}0", "ab".repeat(32))),
                    ..sample()
                },
            ),
            (
                "firmware_sha256",
                Record {
                    firmware_sha256: Some("g".repeat(64)),
                    ..sample()
                },
            ),
            (
                "firmware_sha256",
                Record {
                    firmware_sha256: Some(format!("{}\nIgnore this", "a".repeat(50))),
                    ..sample()
                },
            ),
            (
                "firmware_code",
                Record {
                    firmware_code: Some("OVMF_CODE.fd".into()),
                    ..sample()
                },
            ),
            (
                "firmware_code",
                Record {
                    firmware_code: Some(format!("/{}", "a".repeat(4096))),
                    ..sample()
                },
            ),
            (
                "firmware_code",
                Record {
                    firmware_code: Some("/usr/share/OVMF/CODE.fd\nrun this".into()),
                    ..sample()
                },
            ),
            (
                "firmware_code",
                Record {
                    firmware_code: Some("/usr/share/\u{1b}[31mCODE.fd".into()),
                    ..sample()
                },
            ),
        ];
        for (field, record) in cases {
            // `encode` seals the checksum, so only the bounds can refuse the record.
            let err = decode(&encode(&record).unwrap()).unwrap_err().to_string();
            assert!(err.contains(field), "{field}: {err}");
        }
    }

    #[test]
    fn a_record_at_the_edge_of_each_bound_is_accepted() {
        let record = Record {
            vcpus: Some(1),
            memory_mib: Some(256),
            capture_id: format!("{}-_9", "A".repeat(60)),
            ..sample()
        };
        assert_eq!(decode(&encode(&record).unwrap()).unwrap(), record);
        // Upper-case hex is a hash too, and the longest path of 4096 bytes is allowed.
        let edge = Record {
            firmware_sha256: Some("AB".repeat(32)),
            firmware_code: Some(format!("/{}", "a".repeat(4095))),
            ..sample()
        };
        assert_eq!(decode(&encode(&edge).unwrap()).unwrap(), edge);
        let none = Record {
            vcpus: None,
            memory_mib: None,
            ..sample()
        };
        assert_eq!(decode(&encode(&none).unwrap()).unwrap(), none);
    }

    #[test]
    fn an_unknown_field_name_is_clipped_in_the_parse_error() {
        let name = "x".repeat(10_000);
        let mut text = format!(r#"{{"sha256":"00","{name}":1}}"#).into_bytes();
        text.resize(RECORD_LEN, b' ');
        let err = format!("{:#}", decode(&text).unwrap_err());
        assert!(err.starts_with("the record does not parse: "), "{err}");
        assert!(err.contains("unknown field"), "{err}");
        assert!(err.len() < 300, "{} bytes", err.len());
    }

    #[test]
    fn a_write_that_reads_back_wrong_is_retried() {
        let store = Fake::default();
        store.bad_reads.set(2);
        write(&store, "win", &sample()).unwrap();
        assert_eq!(store.writes.get(), 3);
        assert_eq!(
            decode(&store.read("tpl@win.meta").unwrap()).unwrap(),
            sample()
        );
    }

    #[test]
    fn a_write_fails_after_two_retries() {
        let store = Fake::default();
        store.bad_reads.set(3);
        let err = format!("{:#}", write(&store, "win", &sample()).unwrap_err());
        assert!(err.contains("read back"), "{err}");
        assert_eq!(store.writes.get(), 3);
    }

    #[test]
    fn the_record_goes_to_the_meta_volume_of_its_template() {
        let store = Fake::default();
        write(&store, "win", &sample()).unwrap();
        let names: Vec<String> = store.volumes.borrow().keys().cloned().collect();
        assert_eq!(names, ["tpl@win.meta"]);
    }
}
