//! Canonical binary backup manifest format (`RVBK` v1) with CRC32C integrity trailer.

use rvisor_blob::BlobId;
use rvisor_protocol::LeaderTerm;

use crate::error::DataError;
use crate::proto::{BinReader, BinWriter};
use crate::util::crc32c;

/// 4-byte binary magic prefix identifying a `rvisor-infra-data` backup manifest (`"RVBK"`).
pub const BACKUP_MANIFEST_MAGIC: [u8; 4] = *b"RVBK";

/// Current canonical binary format version for [`BackupManifest`].
pub const BACKUP_MANIFEST_VERSION: u16 = 1;

/// Minimum encoded byte length of an `RVBK` v1 manifest:
/// `magic(4) + version(2) + reserved(2) + cluster_id_len(4) + region_name_len(4)
/// + region_id(4) + taken_at_unix_ms(8) + last_applied_index(8) + last_applied_term(8)
/// + snapshot_blob_id(33) + snapshot_bytes_len(8) + snapshot_crc32c(4)
/// + referenced_blobs_count(4) + crc32c(4) = 97`.
const BACKUP_MANIFEST_MIN_LEN: usize =
    4 + 2 + 2 + 4 + 4 + 4 + 8 + 8 + 8 + BlobId::WIRE_LEN + 8 + 4 + 4 + 4;

/// Point-in-time Raft snapshot backup manifest (`RVBK` v1).
///
/// Stored as a content-addressed [`rvisor_blob::BlobClass::Index`] blob so cluster backups
/// can be listed without scanning snapshot or spilled data payloads.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackupManifest {
    pub cluster_id: String,
    pub region_name: String,
    pub region_id: u32,
    pub taken_at_unix_ms: u64,
    pub last_applied_index: u64,
    pub last_applied_term: LeaderTerm,
    pub snapshot_blob_id: BlobId,
    pub snapshot_bytes_len: u64,
    pub snapshot_crc32c: u32,
    pub referenced_blob_ids: Vec<BlobId>,
}

impl BackupManifest {
    /// Encode this manifest into canonical `RVBK` v1 little-endian binary format with a
    /// trailing 4-byte CRC32C checksum.
    ///
    /// `referenced_blob_ids` are deduplicated and sorted ascending before encoding so
    /// identical manifests always produce identical bytes and [`BlobId`]s.
    pub fn encode(&self) -> Result<Vec<u8>, DataError> {
        if self.cluster_id.is_empty() {
            return Err(DataError::InvalidArgument(
                "backup manifest cluster_id must not be empty".into(),
            ));
        }
        let mut refs = self.referenced_blob_ids.clone();
        refs.sort_unstable();
        refs.dedup();
        let ref_count = u32::try_from(refs.len()).map_err(|_| {
            DataError::InvalidFrame("backup manifest referenced_blob_ids exceeds u32::MAX".into())
        })?;

        let capacity = BACKUP_MANIFEST_MIN_LEN
            .saturating_add(self.cluster_id.len())
            .saturating_add(self.region_name.len())
            .saturating_add(refs.len().saturating_mul(BlobId::WIRE_LEN));
        let mut w = BinWriter::with_capacity(capacity);
        w.write_raw(&BACKUP_MANIFEST_MAGIC);
        w.write_u16(BACKUP_MANIFEST_VERSION);
        w.write_u16(0); // reserved
        w.write_str(&self.cluster_id);
        w.write_str(&self.region_name);
        w.write_u32(self.region_id);
        w.write_u64(self.taken_at_unix_ms);
        w.write_u64(self.last_applied_index);
        w.write_u64(self.last_applied_term.0);
        w.write_raw(&self.snapshot_blob_id.to_bytes());
        w.write_u64(self.snapshot_bytes_len);
        w.write_u32(self.snapshot_crc32c);
        w.write_u32(ref_count);
        for id in &refs {
            w.write_raw(&id.to_bytes());
        }
        let crc = crc32c(w.as_slice());
        w.write_u32(crc);
        Ok(w.into_vec())
    }

    /// Decode and strictly validate an `RVBK` v1 binary manifest.
    ///
    /// Verifies minimum length, CRC32C checksum, magic (`"RVBK"`), version (`1`), reserved
    /// bits (`0`), non-empty `cluster_id`, and exact payload consumption (zero trailing bytes).
    pub fn decode(bytes: &[u8]) -> Result<Self, DataError> {
        if bytes.len() < BACKUP_MANIFEST_MIN_LEN {
            return Err(DataError::InvalidFrame(format!(
                "backup manifest truncated: {} bytes < {BACKUP_MANIFEST_MIN_LEN}",
                bytes.len()
            )));
        }

        let (payload, crc_tail) = bytes.split_at(bytes.len() - 4);
        let expected_crc = u32::from_le_bytes(crc_tail.try_into().expect("4-byte CRC32C tail"));
        let actual_crc = crc32c(payload);
        if actual_crc != expected_crc {
            return Err(DataError::InvalidFrame(format!(
                "backup manifest CRC32C mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
            )));
        }

        if payload[0..4] != BACKUP_MANIFEST_MAGIC {
            return Err(DataError::InvalidFrame(format!(
                "backup manifest invalid magic: expected {:?}, got {:?}",
                BACKUP_MANIFEST_MAGIC,
                &payload[0..4]
            )));
        }

        let mut r = BinReader::new(&payload[4..]);
        let version = r.read_u16()?;
        if version != BACKUP_MANIFEST_VERSION {
            return Err(DataError::InvalidFrame(format!(
                "unsupported backup manifest version {version} (expected {BACKUP_MANIFEST_VERSION})"
            )));
        }
        let reserved = r.read_u16()?;
        if reserved != 0 {
            return Err(DataError::InvalidFrame(format!(
                "backup manifest has non-zero reserved bits: {reserved:#06x}"
            )));
        }

        let cluster_id = r.read_string()?;
        if cluster_id.is_empty() {
            return Err(DataError::InvalidFrame(
                "backup manifest cluster_id must not be empty".into(),
            ));
        }
        let region_name = r.read_string()?;
        let region_id = r.read_u32()?;
        let taken_at_unix_ms = r.read_u64()?;
        let last_applied_index = r.read_u64()?;
        let last_applied_term = LeaderTerm(r.read_u64()?);
        let snapshot_blob_id = r.read_blob_id()?;
        let snapshot_bytes_len = r.read_u64()?;
        let snapshot_crc32c = r.read_u32()?;

        let ref_count = r.read_checked_count(BlobId::WIRE_LEN)?;
        let mut referenced_blob_ids = Vec::with_capacity(ref_count);
        for _ in 0..ref_count {
            referenced_blob_ids.push(r.read_blob_id()?);
        }
        r.finish()?;

        Ok(Self {
            cluster_id,
            region_name,
            region_id,
            taken_at_unix_ms,
            last_applied_index,
            last_applied_term,
            snapshot_blob_id,
            snapshot_bytes_len,
            snapshot_crc32c,
            referenced_blob_ids,
        })
    }
}
