//! Binary codec and validation for [`ExtentTreeNode`] (`RVET`).

use std::collections::HashMap;

use rvisor_protocol::{BlobClass, BlobId, JobId, PlacementEpoch};

use crate::error::BlobError;
use crate::{IndexEnvelope, IndexKind};

use super::{
    EXTENT_INTERNAL_FANOUT, EXTENT_LEAF_SPAN, EXTENT_MAX_HEIGHT, EXTENT_MAX_LEAF_RUNS,
    EXTENT_TREE_MAGIC, EXTENT_TREE_VERSION, ExtentRun, ExtentSource, NODE_KIND_INTERNAL,
    NODE_KIND_LEAF, SRC_KIND_BLOB, SRC_KIND_PEER, SRC_KIND_ZERO, validate_page_aligned_len,
};

/// Encoded radix node stored as an [`IndexKind::ExtentTreeNode`] blob.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExtentTreeNode {
    /// Leaf covering `[bucket_index * EXTENT_LEAF_SPAN, (bucket_index + 1) * EXTENT_LEAF_SPAN)`.
    Leaf {
        bucket_index: u64,
        runs: Vec<ExtentRun>,
    },
    /// Internal radix node at `level >= 1` (`level == 1` children are leaves) with sparse
    /// `(slot in 0..EXTENT_INTERNAL_FANOUT, child_blob_id)` entries.
    Internal {
        level: u8,
        base_bucket: u64,
        children: Vec<(u8, BlobId)>,
    },
}

impl ExtentTreeNode {
    /// Wrap this node in an [`IndexEnvelope`] of kind [`IndexKind::ExtentTreeNode`] with every
    /// referenced data or child-node [`BlobId`] placed in `envelope.refs`.
    pub fn to_envelope(&self) -> Result<IndexEnvelope, BlobError> {
        let mut refs: Vec<BlobId> = Vec::new();
        let mut ref_map: HashMap<BlobId, u32> = HashMap::new();
        let mut intern = |id: BlobId| -> Result<u32, BlobError> {
            if let Some(&idx) = ref_map.get(&id) {
                return Ok(idx);
            }
            let idx = u32::try_from(refs.len()).map_err(|_| {
                BlobError::InvalidFormat("ExtentTreeNode ref count exceeds u32".into())
            })?;
            refs.push(id);
            ref_map.insert(id, idx);
            Ok(idx)
        };

        let mut payload = Vec::new();
        payload.extend_from_slice(&EXTENT_TREE_MAGIC);
        payload.extend_from_slice(&EXTENT_TREE_VERSION.to_le_bytes());

        match self {
            Self::Leaf { bucket_index, runs } => {
                payload.push(NODE_KIND_LEAF);
                payload.push(0); // level = 0
                payload.extend_from_slice(&bucket_index.to_le_bytes());
                let count = u32::try_from(runs.len()).map_err(|_| {
                    BlobError::InvalidFormat("ExtentTreeNode leaf run count exceeds u32".into())
                })?;
                payload.extend_from_slice(&count.to_le_bytes());
                payload.extend_from_slice(&0u32.to_le_bytes()); // reserved

                for run in runs {
                    payload.extend_from_slice(&run.guest_offset.to_le_bytes());
                    payload.extend_from_slice(&run.len.to_le_bytes());
                    match run.source {
                        ExtentSource::Zero => {
                            payload.push(SRC_KIND_ZERO);
                            payload.extend_from_slice(&[0u8; 7]);
                        }
                        ExtentSource::Blob {
                            blob_id,
                            blob_offset,
                        } => {
                            let ridx = intern(blob_id)?;
                            payload.push(SRC_KIND_BLOB);
                            payload.extend_from_slice(&[0u8; 3]);
                            payload.extend_from_slice(&ridx.to_le_bytes());
                            payload.extend_from_slice(&blob_offset.to_le_bytes());
                        }
                        ExtentSource::Peer {
                            worker_id,
                            job_id,
                            placement_epoch,
                            src_offset,
                        } => {
                            payload.push(SRC_KIND_PEER);
                            payload.extend_from_slice(&[0u8; 3]);
                            payload.extend_from_slice(&worker_id.to_le_bytes());
                            payload.extend_from_slice(&job_id.to_le_bytes());
                            payload.extend_from_slice(&placement_epoch.0.to_le_bytes());
                            payload.extend_from_slice(&src_offset.to_le_bytes());
                        }
                    }
                }
            }
            Self::Internal {
                level,
                base_bucket,
                children,
            } => {
                if *level == 0 {
                    return Err(BlobError::InvalidFormat(
                        "Internal ExtentTreeNode must have level >= 1".into(),
                    ));
                }
                payload.push(NODE_KIND_INTERNAL);
                payload.push(*level);
                payload.extend_from_slice(&base_bucket.to_le_bytes());
                let count = u32::try_from(children.len()).map_err(|_| {
                    BlobError::InvalidFormat("ExtentTreeNode child count exceeds u32".into())
                })?;
                payload.extend_from_slice(&count.to_le_bytes());
                payload.extend_from_slice(&0u32.to_le_bytes()); // reserved

                for &(slot, child_id) in children {
                    if usize::from(slot) >= EXTENT_INTERNAL_FANOUT {
                        return Err(BlobError::InvalidFormat(format!(
                            "ExtentTreeNode child slot {slot} >= {EXTENT_INTERNAL_FANOUT}"
                        )));
                    }
                    let ridx = intern(child_id)?;
                    payload.push(slot);
                    payload.extend_from_slice(&[0u8; 3]);
                    payload.extend_from_slice(&ridx.to_le_bytes());
                }
            }
        }

        Ok(IndexEnvelope::new(IndexKind::ExtentTreeNode, refs, payload))
    }

    /// Decode and validate an [`ExtentTreeNode`] from its [`IndexEnvelope`].
    pub fn from_envelope(env: &IndexEnvelope) -> Result<Self, BlobError> {
        if env.kind != IndexKind::ExtentTreeNode {
            return Err(BlobError::InvalidFormat(format!(
                "expected IndexKind::ExtentTreeNode, got {:?}",
                env.kind
            )));
        }
        let p = &env.payload;
        if p.len() < 24 {
            return Err(BlobError::BufferTooShort {
                expected: 24,
                actual: p.len(),
            });
        }
        let magic: [u8; 4] = p[0..4].try_into().expect("4 bytes");
        if magic != EXTENT_TREE_MAGIC {
            return Err(BlobError::InvalidMagic {
                expected: EXTENT_TREE_MAGIC,
                actual: magic,
            });
        }
        let version = u16::from_le_bytes([p[4], p[5]]);
        if version != EXTENT_TREE_VERSION {
            return Err(BlobError::UnsupportedVersion {
                kind: "extent_tree_node",
                version,
            });
        }
        let node_kind = p[6];
        let level = p[7];
        let base_bucket = u64::from_le_bytes(p[8..16].try_into().expect("8 bytes"));
        let count = u32::from_le_bytes(p[16..20].try_into().expect("4 bytes")) as usize;
        let reserved = u32::from_le_bytes(p[20..24].try_into().expect("4 bytes"));
        if reserved != 0 {
            return Err(BlobError::NonZeroFlags {
                kind: "extent_tree_node",
                flags: reserved,
            });
        }

        let mut cursor = 24usize;
        match node_kind {
            NODE_KIND_LEAF => {
                if level != 0 {
                    return Err(BlobError::InvalidFormat(format!(
                        "leaf ExtentTreeNode must have level 0, got {level}"
                    )));
                }
                if count > EXTENT_MAX_LEAF_RUNS {
                    return Err(BlobError::InvalidFormat(format!(
                        "leaf ExtentTreeNode run count {count} exceeds max {EXTENT_MAX_LEAF_RUNS}"
                    )));
                }
                let bucket_start = base_bucket.checked_mul(EXTENT_LEAF_SPAN).ok_or_else(|| {
                    BlobError::InvalidFormat(format!(
                        "leaf ExtentTreeNode bucket_index {base_bucket} overflows byte offset"
                    ))
                })?;
                let bucket_end = bucket_start.saturating_add(EXTENT_LEAF_SPAN);
                let mut prev_end = bucket_start;
                let mut used_refs = vec![false; env.refs.len()];
                let mut runs = Vec::with_capacity(count);
                for _ in 0..count {
                    if p.len() - cursor < 17 {
                        return Err(BlobError::BufferTooShort {
                            expected: cursor + 17,
                            actual: p.len(),
                        });
                    }
                    let guest_offset =
                        u64::from_le_bytes(p[cursor..cursor + 8].try_into().expect("8 bytes"));
                    let len =
                        u64::from_le_bytes(p[cursor + 8..cursor + 16].try_into().expect("8 bytes"));
                    let src_kind = p[cursor + 16];
                    cursor += 17;

                    if len == 0 {
                        return Err(BlobError::InvalidFormat(
                            "ExtentTreeNode leaf run len cannot be 0".into(),
                        ));
                    }
                    validate_page_aligned_len(guest_offset)?;
                    validate_page_aligned_len(len)?;
                    let run_end = guest_offset.checked_add(len).ok_or_else(|| {
                        BlobError::InvalidFormat(
                            "ExtentTreeNode leaf run guest_offset + len overflow".into(),
                        )
                    })?;
                    if guest_offset < bucket_start || run_end > bucket_end {
                        return Err(BlobError::InvalidFormat(format!(
                            "ExtentTreeNode leaf run [{guest_offset:#x}..{run_end:#x}) outside bucket {base_bucket} [{bucket_start:#x}..{bucket_end:#x})"
                        )));
                    }
                    if guest_offset < prev_end {
                        return Err(BlobError::InvalidFormat(format!(
                            "ExtentTreeNode leaf runs unsorted or overlapping at {guest_offset:#x} < {prev_end:#x}"
                        )));
                    }
                    prev_end = run_end;

                    let source = match src_kind {
                        SRC_KIND_ZERO => {
                            if p.len() - cursor < 7 {
                                return Err(BlobError::BufferTooShort {
                                    expected: cursor + 7,
                                    actual: p.len(),
                                });
                            }
                            if p[cursor..cursor + 7] != [0u8; 7] {
                                return Err(BlobError::InvalidFormat(
                                    "non-zero padding in Zero ExtentRun".into(),
                                ));
                            }
                            cursor += 7;
                            ExtentSource::Zero
                        }
                        SRC_KIND_BLOB => {
                            if p.len() - cursor < 11 {
                                return Err(BlobError::BufferTooShort {
                                    expected: cursor + 11,
                                    actual: p.len(),
                                });
                            }
                            if p[cursor..cursor + 3] != [0u8; 3] {
                                return Err(BlobError::InvalidFormat(
                                    "non-zero padding in Blob ExtentRun".into(),
                                ));
                            }
                            let ridx = u32::from_le_bytes(
                                p[cursor + 3..cursor + 7].try_into().expect("4 bytes"),
                            ) as usize;
                            let blob_offset = u32::from_le_bytes(
                                p[cursor + 7..cursor + 11].try_into().expect("4 bytes"),
                            );
                            cursor += 11;
                            let blob_id = *env.refs.get(ridx).ok_or_else(|| {
                                BlobError::InvalidFormat(format!(
                                    "ExtentTreeNode leaf ref_index {ridx} out of bounds"
                                ))
                            })?;
                            if blob_id.tag.class() != BlobClass::Data {
                                return Err(BlobError::InvalidFormat(format!(
                                    "ExtentTreeNode leaf Blob run ref {blob_id:?} must be BlobClass::Data"
                                )));
                            }
                            validate_page_aligned_len(u64::from(blob_offset))?;
                            if u64::from(blob_offset)
                                .checked_add(len)
                                .is_none_or(|e| e > u64::from(u32::MAX))
                            {
                                return Err(BlobError::InvalidFormat(
                                    "ExtentTreeNode leaf Blob run blob_offset + len overflows u32"
                                        .into(),
                                ));
                            }
                            used_refs[ridx] = true;
                            ExtentSource::Blob {
                                blob_id,
                                blob_offset,
                            }
                        }
                        SRC_KIND_PEER => {
                            if p.len() - cursor < 37 {
                                return Err(BlobError::BufferTooShort {
                                    expected: cursor + 37,
                                    actual: p.len(),
                                });
                            }
                            if p[cursor..cursor + 3] != [0u8; 3] {
                                return Err(BlobError::InvalidFormat(
                                    "non-zero padding in Peer ExtentRun".into(),
                                ));
                            }
                            let worker_id = u64::from_le_bytes(
                                p[cursor + 3..cursor + 11].try_into().expect("8 bytes"),
                            );
                            let job_id = JobId::from_le_bytes(
                                p[cursor + 11..cursor + 21].try_into().expect("10 bytes"),
                            );
                            let placement_epoch = PlacementEpoch(u64::from_le_bytes(
                                p[cursor + 21..cursor + 29].try_into().expect("8 bytes"),
                            ));
                            let src_offset = u64::from_le_bytes(
                                p[cursor + 29..cursor + 37].try_into().expect("8 bytes"),
                            );
                            cursor += 37;
                            if src_offset.checked_add(len).is_none() {
                                return Err(BlobError::InvalidFormat(
                                    "ExtentTreeNode leaf Peer run src_offset + len overflows u64"
                                        .into(),
                                ));
                            }
                            ExtentSource::Peer {
                                worker_id,
                                job_id,
                                placement_epoch,
                                src_offset,
                            }
                        }
                        other => {
                            return Err(BlobError::InvalidDiscriminant {
                                field: "extent_run.source_kind",
                                value: other as u64,
                            });
                        }
                    };
                    runs.push(ExtentRun {
                        guest_offset,
                        len,
                        source,
                    });
                }
                if cursor != p.len() {
                    return Err(BlobError::InvalidFormat(format!(
                        "ExtentTreeNode leaf has {} trailing bytes",
                        p.len() - cursor
                    )));
                }
                if used_refs.iter().any(|&u| !u) {
                    return Err(BlobError::InvalidFormat(
                        "ExtentTreeNode leaf has unused entries in IndexEnvelope.refs".into(),
                    ));
                }
                Ok(Self::Leaf {
                    bucket_index: base_bucket,
                    runs,
                })
            }
            NODE_KIND_INTERNAL => {
                if level == 0 || level > EXTENT_MAX_HEIGHT {
                    return Err(BlobError::InvalidFormat(format!(
                        "internal ExtentTreeNode level {level} outside valid 1..={EXTENT_MAX_HEIGHT}"
                    )));
                }
                if count > EXTENT_INTERNAL_FANOUT {
                    return Err(BlobError::InvalidFormat(format!(
                        "internal ExtentTreeNode child count {count} exceeds fanout {EXTENT_INTERNAL_FANOUT}"
                    )));
                }
                let fanout = EXTENT_INTERNAL_FANOUT as u64;
                if let Some(span_buckets) = fanout.checked_pow(u32::from(level))
                    && !base_bucket.is_multiple_of(span_buckets)
                {
                    return Err(BlobError::InvalidFormat(format!(
                        "internal ExtentTreeNode base_bucket {base_bucket} not aligned to {span_buckets}"
                    )));
                }
                let expected_len = 24usize
                    .checked_add(count.checked_mul(8).ok_or_else(|| {
                        BlobError::InvalidFormat("internal node size overflow".into())
                    })?)
                    .ok_or_else(|| {
                        BlobError::InvalidFormat("internal node size overflow".into())
                    })?;
                if p.len() != expected_len {
                    return Err(BlobError::InvalidFormat(format!(
                        "internal ExtentTreeNode length {} != expected {expected_len}",
                        p.len()
                    )));
                }
                let mut children = Vec::with_capacity(count);
                let mut prev_slot: Option<u8> = None;
                let mut used_refs = vec![false; env.refs.len()];
                for _ in 0..count {
                    let slot = p[cursor];
                    if usize::from(slot) >= EXTENT_INTERNAL_FANOUT {
                        return Err(BlobError::InvalidFormat(format!(
                            "internal ExtentTreeNode child slot {slot} >= {EXTENT_INTERNAL_FANOUT}"
                        )));
                    }
                    if let Some(prev) = prev_slot
                        && slot <= prev
                    {
                        return Err(BlobError::InvalidFormat(format!(
                            "internal ExtentTreeNode child slots must be strictly ascending ({slot} <= {prev})"
                        )));
                    }
                    prev_slot = Some(slot);
                    if p[cursor + 1..cursor + 4] != [0u8; 3] {
                        return Err(BlobError::InvalidFormat(
                            "non-zero padding in internal ExtentTreeNode child".into(),
                        ));
                    }
                    let ridx =
                        u32::from_le_bytes(p[cursor + 4..cursor + 8].try_into().expect("4 bytes"))
                            as usize;
                    cursor += 8;
                    let child_id = *env.refs.get(ridx).ok_or_else(|| {
                        BlobError::InvalidFormat(format!(
                            "internal ExtentTreeNode ref_index {ridx} out of bounds"
                        ))
                    })?;
                    if child_id.tag.class() != BlobClass::Index {
                        return Err(BlobError::InvalidFormat(format!(
                            "internal ExtentTreeNode child ref {child_id:?} must be BlobClass::Index"
                        )));
                    }
                    used_refs[ridx] = true;
                    children.push((slot, child_id));
                }
                if used_refs.iter().any(|&u| !u) {
                    return Err(BlobError::InvalidFormat(
                        "internal ExtentTreeNode has unused entries in IndexEnvelope.refs".into(),
                    ));
                }
                Ok(Self::Internal {
                    level,
                    base_bucket,
                    children,
                })
            }
            other => Err(BlobError::InvalidDiscriminant {
                field: "extent_tree_node.kind",
                value: other as u64,
            }),
        }
    }
}
