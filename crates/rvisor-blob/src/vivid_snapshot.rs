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
mod tests {
    use super::*;
    use crate::{hash_data, hash_index};

    fn example() -> VividSnapshotIndex {
        VividSnapshotIndex {
            state_blob: hash_data(b"state"),
            state_bytes: 17,
            ram_root: hash_index(b"ram"),
            ram_bytes: 32 * 1024,
            host_page_size: 16 * 1024,
            disks: vec![
                SnapshotDisk {
                    root: hash_index(b"a"),
                    bytes: 4096,
                },
                SnapshotDisk {
                    root: hash_index(b"b"),
                    bytes: 8192,
                },
            ],
            arch: HostArch::X86_64,
            created_unix_ms: 1796000000123,
            parent_snapshot: Some(hash_index(b"parent")),
        }
    }

    #[test]
    fn ordered_snapshot_refs_pin_state_ram_and_each_disk_without_pinning_parent() {
        let mut index = example();
        index.disks.push(index.disks[0]);
        for arch in [HostArch::X86_64, HostArch::Arm64] {
            index.arch = arch;
            for parent in [example().parent_snapshot, None] {
                index.parent_snapshot = parent;
                let wire = index.to_envelope().unwrap().encode().unwrap();
                assert_eq!(
                    IndexEnvelope::parse_refs(&wire).unwrap(),
                    (
                        IndexKind::VividSnapshot,
                        vec![
                            index.state_blob,
                            index.ram_root,
                            index.disks[0].root,
                            index.disks[1].root,
                            index.disks[0].root
                        ]
                    )
                );
                assert_eq!(
                    VividSnapshotIndex::from_envelope(&IndexEnvelope::decode(&wire).unwrap())
                        .unwrap(),
                    index
                );
            }
        }
        index.disks.clear();
        let env = index.to_envelope().unwrap();
        assert_eq!(env.refs, [index.state_blob, index.ram_root]);
        assert_eq!(VividSnapshotIndex::from_envelope(&env).unwrap(), index);
    }

    #[test]
    fn rejects_malformed_snapshot_header_refs_parent_and_disk_table() {
        let env = example().to_envelope().unwrap();
        let reject = |env: &IndexEnvelope| assert!(VividSnapshotIndex::from_envelope(env).is_err());
        for (off, value) in [
            (0, b'!'),
            (4, 2),
            (6, 0xff),
            (7, 2),
            (16, 3),
            (32, 1),
            (40, 0xff),
            (73, 1),
        ] {
            let mut bad = env.clone();
            bad.payload[off] = value;
            reject(&bad);
        }
        for page in [0u64, 3, 2048, 65536] {
            let mut bad = env.clone();
            bad.payload[16..24].copy_from_slice(&page.to_le_bytes());
            reject(&bad);
        }
        let mut bad = env.clone();
        bad.payload[40..73].fill(0);
        reject(&bad);
        let mut bad = env.clone();
        bad.kind = IndexKind::Manifest;
        reject(&bad);
        for len in 0..env.payload.len() {
            let mut bad = env.clone();
            bad.payload.truncate(len);
            reject(&bad);
        }
        for extra in [1, 8] {
            let mut bad = env.clone();
            bad.payload.resize(bad.payload.len() + extra, 0);
            reject(&bad);
        }
        for pos in 0..env.refs.len() {
            let mut bad = env.clone();
            bad.refs[pos] = BlobId::ZERO;
            reject(&bad);
            bad.refs[pos] = if pos == 0 {
                hash_index(b"class")
            } else {
                hash_data(b"class")
            };
            reject(&bad);
            bad.refs[pos].tag.0 |= 0x40;
            reject(&bad);
        }
        let mut bad = env.clone();
        bad.refs.push(hash_index(b"unused"));
        reject(&bad);
        bad.refs.truncate(1);
        reject(&bad);
    }

    #[test]
    fn encoder_checks_ids_classes_and_page_lengths() {
        let edits: [fn(&mut VividSnapshotIndex); 14] = [
            |i: &mut VividSnapshotIndex| i.state_blob = BlobId::ZERO,
            |i| i.state_blob = i.ram_root,
            |i| i.ram_root = BlobId::ZERO,
            |i| i.ram_root = i.state_blob,
            |i| i.disks[0].root = BlobId::ZERO,
            |i| i.disks[0].root.tag.0 |= 0x70,
            |i| i.parent_snapshot = Some(BlobId::ZERO),
            |i| i.parent_snapshot = Some(i.state_blob),
            |i| i.host_page_size = 0,
            |i| i.host_page_size = 3,
            |i| i.host_page_size = 2048,
            |i| i.ram_bytes += 4096,
            |i| i.ram_bytes += 1,
            |i| i.disks[0].bytes += 1,
        ];
        for edit in edits {
            let mut index = example();
            edit(&mut index);
            assert!(index.to_envelope().is_err());
        }
    }
}
