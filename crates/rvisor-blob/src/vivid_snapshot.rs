//! Vivid snapshot index. References in order are the state blob, RAM root, then disk roots.
//! The little-endian payload starts with `RVVV`, version (u16), architecture (u8) and
//! parent presence (u8). Four u64 fields give creation time in Unix milliseconds,
//! saving host page size, state length and RAM length. An optional 33-byte parent id
//! follows, then one u64 length per disk reference. An initrd-only guest has zero disks.
//!
//! # Not implemented yet
//!
//! - References for private pages of mapped devices.

use rvisor_protocol::HostArch;

use crate::{BlobClass, BlobError, BlobId, EXTENT_PAGE_SIZE, IndexEnvelope, IndexKind};

const MAGIC: [u8; 4] = rvisor_protocol::magic::VIVID_SNAPSHOT_MAGIC;
const VERSION: u16 = 1;

/// One block device in the monitor's attachment order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotDisk {
    pub root: BlobId,
    pub bytes: u64,
}

/// The snapshot id is the digest of this index in its envelope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VividSnapshotIndex {
    pub state_blob: BlobId,
    pub state_bytes: u64,
    pub ram_root: BlobId,
    pub ram_bytes: u64,
    pub host_page_size: u64,
    pub disks: Vec<SnapshotDisk>,
    pub arch: HostArch,
    pub created_unix_ms: u64,
    pub parent_snapshot: Option<BlobId>,
}

fn check_id(id: BlobId, class: BlobClass) -> Result<(), BlobError> {
    if id.is_zero() {
        return Err(BlobError::InvalidFormat(
            "zero Vivid snapshot blob id".into(),
        ));
    }
    id.tag.algorithm()?;
    let actual = id.tag.class();
    if actual != class {
        return Err(BlobError::InvalidBlobClass {
            expected: class,
            actual,
        });
    }
    Ok(())
}

impl VividSnapshotIndex {
    fn validate(&self) -> Result<(), BlobError> {
        check_id(self.state_blob, BlobClass::Data)?;
        check_id(self.ram_root, BlobClass::Index)?;
        if !self.host_page_size.is_power_of_two()
            || self.host_page_size < EXTENT_PAGE_SIZE
            || !self.ram_bytes.is_multiple_of(self.host_page_size)
        {
            return Err(BlobError::InvalidFormat(
                "invalid Vivid RAM size or host page size".into(),
            ));
        }
        for disk in &self.disks {
            check_id(disk.root, BlobClass::Index)?;
            if !disk.bytes.is_multiple_of(EXTENT_PAGE_SIZE) {
                return Err(BlobError::InvalidFormat(
                    "unaligned Vivid disk length".into(),
                ));
            }
        }
        if let Some(parent) = self.parent_snapshot {
            check_id(parent, BlobClass::Index)?;
        }
        Ok(())
    }

    /// Validate the fields and encode the ordered references and versioned payload.
    pub fn to_envelope(&self) -> Result<IndexEnvelope, BlobError> {
        self.validate()?;
        let mut refs = vec![self.state_blob, self.ram_root];
        let mut p = Vec::new();
        p.extend(MAGIC);
        p.extend(VERSION.to_le_bytes());
        p.push(self.arch as u8);
        p.push(u8::from(self.parent_snapshot.is_some()));
        p.extend(self.created_unix_ms.to_le_bytes());
        p.extend(self.host_page_size.to_le_bytes());
        p.extend(self.state_bytes.to_le_bytes());
        p.extend(self.ram_bytes.to_le_bytes());
        if let Some(parent) = self.parent_snapshot {
            p.extend(parent.to_bytes());
        }
        for disk in &self.disks {
            refs.push(disk.root);
            p.extend(disk.bytes.to_le_bytes());
        }
        Ok(IndexEnvelope::new(IndexKind::VividSnapshot, refs, p))
    }

    /// Decode the versioned payload and check every reference against its role.
    pub fn from_envelope(env: &IndexEnvelope) -> Result<Self, BlobError> {
        if env.kind != IndexKind::VividSnapshot {
            return Err(BlobError::InvalidFormat(
                "expected Vivid snapshot index".into(),
            ));
        }
        let [state_blob, ram_root, disk_roots @ ..] = env.refs.as_slice() else {
            return Err(BlobError::InvalidFormat(
                "missing Vivid snapshot refs".into(),
            ));
        };
        let Some((header, mut tail)) = env.payload.split_first_chunk::<40>() else {
            return Err(BlobError::BufferTooShort {
                expected: 40,
                actual: env.payload.len(),
            });
        };
        let magic = header[..4].try_into().unwrap();
        if magic != MAGIC {
            return Err(BlobError::InvalidMagic {
                expected: MAGIC,
                actual: magic,
            });
        }
        let version = u16::from_le_bytes(header[4..6].try_into().unwrap());
        if version != VERSION {
            return Err(BlobError::UnsupportedVersion {
                kind: "vivid_snapshot",
                version,
            });
        }
        let arch = match header[6] {
            1 => HostArch::Arm64,
            2 => HostArch::X86_64,
            v => {
                return Err(BlobError::InvalidDiscriminant {
                    field: "vivid_snapshot.arch",
                    value: v.into(),
                });
            }
        };
        let parent_snapshot = match header[7] {
            0 => None,
            1 => {
                let (parent, rest) = tail.split_first_chunk().ok_or(BlobError::BufferTooShort {
                    expected: BlobId::WIRE_LEN,
                    actual: tail.len(),
                })?;
                tail = rest;
                Some(BlobId::from_bytes(*parent))
            }
            v => {
                return Err(BlobError::InvalidDiscriminant {
                    field: "vivid_snapshot.has_parent",
                    value: v.into(),
                });
            }
        };
        let (lengths, remainder) = tail.as_chunks::<8>();
        if !remainder.is_empty() || lengths.len() != disk_roots.len() {
            return Err(BlobError::InvalidFormat(
                "Vivid disk lengths must match disk refs".into(),
            ));
        }
        let index = Self {
            state_blob: *state_blob,
            ram_root: *ram_root,
            created_unix_ms: u64::from_le_bytes(header[8..16].try_into().unwrap()),
            host_page_size: u64::from_le_bytes(header[16..24].try_into().unwrap()),
            state_bytes: u64::from_le_bytes(header[24..32].try_into().unwrap()),
            ram_bytes: u64::from_le_bytes(header[32..40].try_into().unwrap()),
            disks: disk_roots
                .iter()
                .zip(lengths)
                .map(|(&root, &len)| SnapshotDisk {
                    root,
                    bytes: u64::from_le_bytes(len),
                })
                .collect(),
            arch,
            parent_snapshot,
        };
        index.validate()?;
        Ok(index)
    }
}

#[cfg(test)]
#[path = "vivid_snapshot_test.rs"]
mod tests;
