//! Restart-surviving fetch-unit presence bitmaps and host boot-ID marker.
//!
//! Each cached blob maintains a compact binary presence record at
//! `<cache_dir>/presence/<class>-<64-hex>.pres`, updated atomically via temp-file + `rename(2)`
//! only AFTER a fetch unit has been verified and `pwrite`n into its sparse blob file.
//!
//! On pager startup:
//! - If `<cache_dir>/boot_id` differs from the current host boot ID (Linux
//!   `/proc/sys/kernel/random/boot_id`), the entire cache directory is discarded automatically.
//! - Otherwise, `.pres` files are validated against their sparse blob files so completed units
//!   survive pager restarts while any torn/uncommitted units from a mid-fetch crash are re-fetched
//!   and re-verified.

use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::{BlobClass, BlobId, BlobTag, HashAlgorithm, hex_decode_32, hex_encode};

use crate::error::PagerError;

/// Magic header for presence bitmap files (`"RVPR"`).
pub const PRESENCE_MAGIC: [u8; 4] = *b"RVPR";

/// Current binary format version for presence bitmap files.
///
/// Version 1 records may describe a file that a trusted-mode cache filled with what a raw
/// blob's frame-shaped content decoded to, and version 2 records do not bind to the backing
/// cache file's `(dev, ino)` so a stale `.pres` written after cache-file replacement could
/// misdescribe the new file; no earlier record is recovered.
pub const PRESENCE_VERSION: u16 = 3;

/// Fixed header byte size before the presence bitmap payload.
pub const PRESENCE_HEADER_LEN: usize = 80;

/// Trailing CRC-32 checksum length in bytes.
pub const PRESENCE_CHECKSUM_LEN: usize = 4;

/// Restart-surviving bitmap recording which fetch units of a sparse blob file are complete and
/// verified on disk.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PresenceRecord {
    pub blob_id: BlobId,
    pub fetch_unit_bytes: u32,
    pub total_len: u64,
    pub unit_count: u32,
    pub file_dev: u64,
    pub file_ino: u64,
    bitmap: Vec<u8>,
}

impl PresenceRecord {
    /// Construct an empty presence record for `blob_id` with `fetch_unit_bytes` and `total_len`,
    /// bound to the backing sparse cache file's `(file_dev, file_ino)`.
    pub fn new(
        blob_id: BlobId,
        fetch_unit_bytes: u32,
        total_len: u64,
        file_dev: u64,
        file_ino: u64,
    ) -> Result<Self, PagerError> {
        let _alg = blob_id
            .tag
            .algorithm()
            .map_err(|e| PagerError::InvalidRequest(format!("invalid BlobId tag: {e}")))?;
        if fetch_unit_bytes == 0 {
            return Err(PagerError::InvalidConfig(
                "fetch_unit_bytes must be non-zero".into(),
            ));
        }
        let unit_count_u64 = total_len.div_ceil(u64::from(fetch_unit_bytes));
        let unit_count = u32::try_from(unit_count_u64).map_err(|_| {
            PagerError::InvalidConfig("blob fetch unit count exceeds u32::MAX".into())
        })?;
        let bitmap_len = (unit_count as usize).div_ceil(8);
        Ok(Self {
            blob_id,
            fetch_unit_bytes,
            total_len,
            unit_count,
            file_dev,
            file_ino,
            bitmap: vec![0u8; bitmap_len],
        })
    }

    /// Return `true` if `unit_idx` is recorded as complete and verified.
    #[inline]
    pub fn is_present(&self, unit_idx: u32) -> bool {
        if unit_idx >= self.unit_count {
            return false;
        }
        let byte_idx = (unit_idx / 8) as usize;
        let bit_mask = 1u8 << (unit_idx % 8);
        (self.bitmap[byte_idx] & bit_mask) != 0
    }

    /// Mark `unit_idx` as present. Returns `true` if the bit transitioned from `0` to `1`.
    pub fn set_present(&mut self, unit_idx: u32) -> bool {
        if unit_idx >= self.unit_count {
            return false;
        }
        let byte_idx = (unit_idx / 8) as usize;
        let bit_mask = 1u8 << (unit_idx % 8);
        let was_set = (self.bitmap[byte_idx] & bit_mask) != 0;
        self.bitmap[byte_idx] |= bit_mask;
        !was_set
    }

    /// Clear `unit_idx` from the bitmap. Returns `true` if the bit transitioned from `1` to `0`.
    pub fn clear_present(&mut self, unit_idx: u32) -> bool {
        if unit_idx >= self.unit_count {
            return false;
        }
        let byte_idx = (unit_idx / 8) as usize;
        let bit_mask = 1u8 << (unit_idx % 8);
        let was_set = (self.bitmap[byte_idx] & bit_mask) != 0;
        self.bitmap[byte_idx] &= !bit_mask;
        was_set
    }

    /// Number of fetch units currently marked present.
    pub fn present_unit_count(&self) -> u32 {
        self.bitmap.iter().map(|b| b.count_ones()).sum()
    }

    /// Byte `(offset, len)` covered by `unit_idx`, accounting for a shorter final unit.
    pub fn unit_byte_range(&self, unit_idx: u32) -> Option<(u64, usize)> {
        if unit_idx >= self.unit_count {
            return None;
        }
        let unit_size = u64::from(self.fetch_unit_bytes);
        let start = u64::from(unit_idx).checked_mul(unit_size)?;
        let end = start.saturating_add(unit_size).min(self.total_len);
        let len = usize::try_from(end.checked_sub(start)?).ok()?;
        Some((start, len))
    }

    /// Exact sum of committed bytes across all present fetch units.
    pub fn committed_bytes(&self) -> u64 {
        if self.unit_count == 0 {
            return 0;
        }
        let unit_size = u64::from(self.fetch_unit_bytes);
        let count = u64::from(self.present_unit_count());
        let last_idx = self.unit_count - 1;
        if self.is_present(last_idx) {
            let last_rem = self.total_len % unit_size;
            if last_rem != 0 {
                return (count - 1) * unit_size + last_rem;
            }
        }
        count * unit_size
    }

    /// Encode this record into its canonical binary representation with trailing CRC-32.
    pub fn encode(&self) -> Vec<u8> {
        self.encode_as(PRESENCE_VERSION)
    }

    pub(crate) fn encode_as(&self, version: u16) -> Vec<u8> {
        let bitmap_len = self.bitmap.len() as u32;
        let mut out =
            Vec::with_capacity(PRESENCE_HEADER_LEN + self.bitmap.len() + PRESENCE_CHECKSUM_LEN);
        out.extend_from_slice(&PRESENCE_MAGIC);
        out.extend_from_slice(&version.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // reserved flags
        out.extend_from_slice(&self.blob_id.to_bytes()); // 33 bytes (8..41)
        out.extend_from_slice(&[0u8; 3]); // reserved padding (41..44)
        out.extend_from_slice(&self.fetch_unit_bytes.to_le_bytes()); // 44..48
        out.extend_from_slice(&self.total_len.to_le_bytes()); // 48..56
        out.extend_from_slice(&self.unit_count.to_le_bytes()); // 56..60
        out.extend_from_slice(&bitmap_len.to_le_bytes()); // 60..64
        out.extend_from_slice(&self.file_dev.to_le_bytes()); // 64..72
        out.extend_from_slice(&self.file_ino.to_le_bytes()); // 72..80
        debug_assert_eq!(out.len(), PRESENCE_HEADER_LEN);
        out.extend_from_slice(&self.bitmap);
        let crc = crc32_ieee(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    /// Decode and strictly validate a presence record, checking magic, version, checksum, and
    /// bitmap invariants.
    pub fn decode(bytes: &[u8]) -> Result<Self, PagerError> {
        let min_len = PRESENCE_HEADER_LEN + PRESENCE_CHECKSUM_LEN;
        if bytes.len() < min_len {
            return Err(PagerError::Protocol(format!(
                "presence file too short: expected at least {min_len} bytes, got {}",
                bytes.len()
            )));
        }

        let payload_end = bytes.len() - PRESENCE_CHECKSUM_LEN;
        let expected_crc =
            u32::from_le_bytes(bytes[payload_end..].try_into().expect("4 checksum bytes"));
        let actual_crc = crc32_ieee(&bytes[..payload_end]);
        if actual_crc != expected_crc {
            return Err(PagerError::Protocol(format!(
                "presence file checksum mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
            )));
        }

        if bytes[0..4] != PRESENCE_MAGIC {
            return Err(PagerError::Protocol("invalid presence file magic".into()));
        }
        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        if version != PRESENCE_VERSION {
            return Err(PagerError::UnsupportedVersion {
                found: version,
                min: PRESENCE_VERSION,
                max: PRESENCE_VERSION,
            });
        }
        let flags = u16::from_le_bytes([bytes[6], bytes[7]]);
        if flags != 0 {
            return Err(PagerError::Protocol(format!(
                "non-zero presence flags: {flags:#x}"
            )));
        }

        let blob_bytes: [u8; BlobId::WIRE_LEN] = bytes[8..41].try_into().expect("33 bytes");
        let blob_id = BlobId::from_bytes(blob_bytes);
        let _alg = blob_id
            .tag
            .algorithm()
            .map_err(|e| PagerError::Protocol(format!("invalid presence BlobId tag: {e}")))?;

        if bytes[41..44] != [0, 0, 0] {
            return Err(PagerError::Protocol(
                "non-zero reserved bytes in presence header".into(),
            ));
        }

        let fetch_unit_bytes = u32::from_le_bytes(bytes[44..48].try_into().expect("4 bytes"));
        if fetch_unit_bytes == 0 {
            return Err(PagerError::Protocol(
                "presence file has zero fetch_unit_bytes".into(),
            ));
        }
        let total_len = u64::from_le_bytes(bytes[48..56].try_into().expect("8 bytes"));
        let unit_count = u32::from_le_bytes(bytes[56..60].try_into().expect("4 bytes"));
        let bitmap_len = u32::from_le_bytes(bytes[60..64].try_into().expect("4 bytes")) as usize;
        let file_dev = u64::from_le_bytes(bytes[64..72].try_into().expect("8 bytes"));
        let file_ino = u64::from_le_bytes(bytes[72..80].try_into().expect("8 bytes"));

        let expected_units = total_len.div_ceil(u64::from(fetch_unit_bytes));
        if u64::from(unit_count) != expected_units {
            return Err(PagerError::Protocol(format!(
                "presence unit_count {unit_count} mismatches total_len {total_len} / unit {fetch_unit_bytes} (expected {expected_units})"
            )));
        }
        let expected_bitmap_len = (unit_count as usize).div_ceil(8);
        if bitmap_len != expected_bitmap_len {
            return Err(PagerError::Protocol(format!(
                "presence bitmap_len {bitmap_len} mismatches expected {expected_bitmap_len}"
            )));
        }
        if PRESENCE_HEADER_LEN + bitmap_len != payload_end {
            return Err(PagerError::Protocol(
                "presence file length does not match header bitmap_len".into(),
            ));
        }

        let bitmap = bytes[PRESENCE_HEADER_LEN..payload_end].to_vec();
        // Verify trailing unused padding bits in the final bitmap byte are zero.
        let rem_bits = (unit_count % 8) as u8;
        if rem_bits != 0
            && let Some(&last) = bitmap.last()
        {
            let unused_mask = !((1u8 << rem_bits) - 1);
            if (last & unused_mask) != 0 {
                return Err(PagerError::Protocol(
                    "presence bitmap contains non-zero trailing unused bits".into(),
                ));
            }
        }

        Ok(Self {
            blob_id,
            fetch_unit_bytes,
            total_len,
            unit_count,
            file_dev,
            file_ino,
            bitmap,
        })
    }
}

/// Format `<class>-<64-hex>` cache filename stem for `blob_id`.
pub fn format_blob_filename(id: &BlobId) -> Result<String, PagerError> {
    let _alg = id
        .tag
        .algorithm()
        .map_err(|e| PagerError::InvalidRequest(format!("invalid BlobId tag: {e}")))?;
    Ok(format!(
        "{}-{}",
        id.tag.class().key_prefix(),
        hex_encode(&id.digest)
    ))
}

/// Parse `<class>-<64-hex>` cache filename stem back into a [`BlobId`].
pub fn parse_blob_filename(stem: &str) -> Option<BlobId> {
    let (class, hex) = if let Some(rest) = stem.strip_prefix("d-") {
        (BlobClass::Data, rest)
    } else {
        let rest = stem.strip_prefix("i-")?;
        (BlobClass::Index, rest)
    };
    let digest = hex_decode_32(hex).ok()?;
    Some(BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, class),
        digest,
    ))
}

/// Read the current Linux host boot UUID from `/proc/sys/kernel/random/boot_id` when available.
pub fn read_host_boot_id() -> Option<String> {
    let raw = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Check `<cache_dir>/boot_id` against the current host boot marker (or optional test override).
///
/// If a prior boot marker exists and differs, discards stale cache subdirectories (`blobs/`,
/// `presence/`, `manifests/`, `ext/`) and writes the new marker. Returns `Ok(true)` if stale
/// cache state was discarded, `Ok(false)` otherwise.
pub fn check_or_reset_boot_marker(
    cache_dir: &Path,
    override_boot_id: Option<&str>,
) -> Result<bool, PagerError> {
    fs::create_dir_all(cache_dir)?;
    let current = override_boot_id
        .map(str::to_owned)
        .or_else(read_host_boot_id)
        .unwrap_or_else(|| "default-boot".to_owned());

    let marker_path = cache_dir.join("boot_id");
    let mut discarded = false;
    match fs::read_to_string(&marker_path) {
        Ok(existing) if existing.trim() == current => {}
        Ok(_) => {
            for sub in ["blobs", "presence", "manifests", "ext"] {
                let p = cache_dir.join(sub);
                match fs::remove_dir_all(&p) {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(PagerError::Io(e)),
                }
            }
            write_file_atomic(cache_dir, &marker_path, current.as_bytes())?;
            discarded = true;
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            write_file_atomic(cache_dir, &marker_path, current.as_bytes())?;
        }
        Err(e) => return Err(PagerError::Io(e)),
    }

    Ok(discarded)
}

/// Remove any leftover `.tmp-*` staging files inside `dir` (safe on startup recovery).
pub(crate) fn cleanup_tmp_files(dir: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str()
            && name.starts_with(".tmp-")
        {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(())
}

/// Atomically write `data` to `final_path` by creating a unique temporary file in `dir` and
/// renaming it into place.
pub(crate) fn write_file_atomic(dir: &Path, final_path: &Path, data: &[u8]) -> io::Result<()> {
    stage_file(dir, data)?.rename_to(final_path)
}

pub(crate) fn stage_file(dir: &Path, data: &[u8]) -> io::Result<TempFileGuard> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();

    let (mut file, guard) = loop {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = dir.join(format!(".tmp-{pid}-{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => break (file, TempFileGuard::new(tmp_path)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };
    file.write_all(data)?;
    file.flush()?;
    Ok(guard)
}

pub(crate) struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    pub(crate) fn rename_to(mut self, final_path: &Path) -> io::Result<()> {
        fs::rename(
            self.path.as_ref().expect("temporary file still armed"),
            final_path,
        )?;
        self.path = None;
        Ok(())
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Standard IEEE 802.3 CRC-32 checksum (pure Rust, zero external crates).
fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use rvisor_blob::hash_data;

    use super::*;

    #[test]
    fn presence_record_bitmap_and_roundtrip() {
        let id = hash_data(b"presence test");
        let unit = 256 * 1024;
        // 3 full units + 1 partial unit (1000 bytes)
        let total = 3 * u64::from(unit) + 1000;
        let file_dev = 0x1122_3344_5566_7788;
        let file_ino = 0x99aa_bbcc_ddee_ff01;
        let mut rec = PresenceRecord::new(id, unit, total, file_dev, file_ino).unwrap();
        assert_eq!(rec.unit_count, 4);
        assert_eq!(rec.file_dev, file_dev);
        assert_eq!(rec.file_ino, file_ino);
        assert_eq!(rec.committed_bytes(), 0);

        assert!(rec.set_present(0));
        assert!(!rec.set_present(0));
        assert!(rec.set_present(3));
        assert!(rec.is_present(0));
        assert!(!rec.is_present(1));
        assert!(!rec.is_present(2));
        assert!(rec.is_present(3));
        assert_eq!(rec.present_unit_count(), 2);
        assert_eq!(rec.committed_bytes(), u64::from(unit) + 1000);

        let encoded = rec.encode();
        assert_eq!(
            encoded.len(),
            PRESENCE_HEADER_LEN + 1 + PRESENCE_CHECKSUM_LEN
        );
        let decoded = PresenceRecord::decode(&encoded).unwrap();
        assert_eq!(decoded, rec);
        assert_eq!((decoded.file_dev, decoded.file_ino), (file_dev, file_ino));

        // Corrupt a bitmap byte -> checksum failure
        let mut corrupt = encoded.clone();
        corrupt[PRESENCE_HEADER_LEN] ^= 0x01;
        assert!(PresenceRecord::decode(&corrupt).is_err());

        // Corrupt a byte in file_dev / file_ino -> checksum failure
        let mut corrupt_ino = encoded;
        corrupt_ino[72] ^= 0x01;
        assert!(PresenceRecord::decode(&corrupt_ino).is_err());
    }

    #[test]
    fn presence_record_rejects_earlier_versions_and_truncated_buffers() {
        let id = hash_data(b"presence version test");
        let rec = PresenceRecord::new(id, 256 * 1024, 512 * 1024, 7, 42).unwrap();

        for old_version in [1u16, 2u16] {
            let err = PresenceRecord::decode(&rec.encode_as(old_version)).unwrap_err();
            assert!(
                matches!(
                    err,
                    PagerError::UnsupportedVersion {
                        found,
                        min: PRESENCE_VERSION,
                        max: PRESENCE_VERSION,
                    } if found == old_version
                ),
                "expected UnsupportedVersion for v{old_version}, got {err:?}"
            );
        }

        // A v2-sized buffer (64-byte header + 1-byte bitmap + 4-byte CRC) is rejected as too short.
        let truncated = vec![0u8; 64 + 1 + PRESENCE_CHECKSUM_LEN];
        assert!(PresenceRecord::decode(&truncated).is_err());
    }

    #[test]
    fn blob_filename_roundtrip() {
        let id = hash_data(b"abc");
        let stem = format_blob_filename(&id).unwrap();
        assert!(stem.starts_with("d-"));
        assert_eq!(stem.len(), 66);
        assert_eq!(parse_blob_filename(&stem), Some(id));
        assert_eq!(parse_blob_filename("x-notvalid"), None);
    }
}
