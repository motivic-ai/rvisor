use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Read};
use std::sync::Arc;

use rvisor_blob::{BlobId, BlobSlice, BlobStore, ExtentPacker, split_fixed};
use sha2::{Digest as _, Sha256};
use tar::{Archive, EntryType};

use crate::error::ImageError;
use crate::format::{
    ImageXattr, InodeKind, MAX_NAME_LEN, MAX_PATH_LEN, MAX_XATTRS_PER_INODE, MODE_PERM_MASK,
    validate_xattr_name, validate_xattr_value,
};

use super::budget::{IngestBudget, LimitedReader, MaybeGzipReader, StoreRef, count_entry};
use super::dedup::{FileContent, Node, NodeBody, ROOT_NODE_IDX};
use super::tree::TreeState;
use super::{IngestOptions, STREAM_SPILL_THRESHOLD};

// ---------------------------------------------------------------------------
// Tar Metadata & Streaming Helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) struct TarMeta {
    pub(super) mode: u32,
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) mtime_sec: i64,
    pub(super) mtime_nsec: u32,
    pub(super) xattrs: Vec<ImageXattr>,
}

/// One filesystem mutation extracted from an OCI/Docker tar layer with its file payloads already
/// persisted into a [`BlobStore`]. Paths are held joined by `/` (see [`split_path`]), so an op
/// costs memory in proportion to its path bytes rather than its depth.
#[derive(Clone, Debug)]
pub(crate) enum LayerOp {
    RootMeta(TarMeta),
    OpaqueWhiteout {
        parents: Vec<u8>,
    },
    SingleWhiteout {
        parents: Vec<u8>,
        target_name: Vec<u8>,
    },
    Directory {
        parents: Vec<u8>,
        name: Vec<u8>,
        meta: TarMeta,
    },
    Regular {
        parents: Vec<u8>,
        name: Vec<u8>,
        meta: TarMeta,
        size: u64,
        slices: Vec<BlobSlice>,
    },
    Symlink {
        parents: Vec<u8>,
        name: Vec<u8>,
        meta: TarMeta,
        target: Vec<u8>,
    },
    Hardlink {
        parents: Vec<u8>,
        name: Vec<u8>,
        target: Vec<u8>,
    },
    Special {
        parents: Vec<u8>,
        name: Vec<u8>,
        kind: InodeKind,
        meta: TarMeta,
        rdev_major: u32,
        rdev_minor: u32,
    },
}

/// Pre-extracted, content-addressed OCI tar layer ready to be replayed onto any [`TreeState`]
/// (and cached across pulls sharing base layers).
#[derive(Clone, Debug)]
pub(crate) struct LayerDelta {
    pub ops: Vec<LayerOp>,
    /// Sorted unique data [`BlobId`]s backing all regular files in this layer.
    pub blob_ids: Vec<BlobId>,
    /// Decompressed tar bytes read while extracting this layer (charged on cache hits).
    pub uncompressed_bytes: u64,
    /// Tar entries seen while extracting this layer (checked on cache hits).
    pub entry_count: u64,
}

/// Safety limits enforced while decompressing and extracting a single OCI tar layer.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct LayerExtractLimits {
    pub max_uncompressed_bytes: u64,
    pub max_entries: u64,
}

/// Parse a raw or gzip-compressed tar layer and persist all regular-file payloads into `store`
/// scoped to this single layer (so identical layers always yield identical packed `BlobId`s
/// regardless of upper layers).
///
/// Enforces `limits` on decompressed byte volume and tar entry count (zip-bomb defense), charges
/// decompressed bytes against the image-wide `budget`, and deduplicates file payloads by
/// `(len, sha256)` digest so raw file bytes are never retained in RAM after being written to
/// `store`.
pub(crate) fn extract_layer_delta<S: BlobStore + ?Sized>(
    store: &S,
    layer_reader: impl Read,
    opts: &IngestOptions,
    limits: LayerExtractLimits,
    budget: &IngestBudget,
) -> Result<LayerDelta, ImageError> {
    opts.validate()?;
    let stream = MaybeGzipReader::new(layer_reader).map_err(|e| budget.map_err(e))?;
    if stream.is_empty() {
        return Ok(LayerDelta {
            ops: Vec::new(),
            blob_ids: Vec::new(),
            uncompressed_bytes: 0,
            entry_count: 0,
        });
    }

    let bytes_before = budget.total_bytes();
    let bounded_stream = LimitedReader::layer(stream, limits.max_uncompressed_bytes, budget);

    let store_ref = StoreRef(store);
    let mut ops = Vec::new();
    let mut small_dedupe: HashMap<(u64, [u8; 32]), usize> = HashMap::new();
    let mut split_dedupe: HashMap<(u64, [u8; 32]), Vec<BlobSlice>> = HashMap::new();
    let mut pending_packed: Vec<(usize, usize)> = Vec::new();
    let mut packer = ExtentPacker::new(&store_ref, opts.blob_cap)?;
    let effective_pack_limit = opts
        .small_file_threshold
        .min(opts.blob_cap.saturating_sub(1));

    let mut entry_count = 0u64;
    let mut archive = Archive::new(bounded_stream);
    for entry_res in archive.entries().map_err(|e| budget.map_io(e))? {
        let mut entry = entry_res.map_err(|e| budget.map_io(e))?;
        count_entry(&mut entry_count, limits.max_entries, "tar layer")?;

        let entry_type = entry.header().entry_type();

        if matches!(
            entry_type,
            EntryType::XHeader
                | EntryType::XGlobalHeader
                | EntryType::GNULongName
                | EntryType::GNULongLink
        ) {
            continue;
        }

        let raw_path = entry.path_bytes().into_owned();
        let components = normalize_path_components(&raw_path)?;
        let meta = extract_tar_meta(&mut entry).map_err(|e| budget.map_err(e))?;

        let Some((name, parents_slice)) = components.split_last() else {
            if entry_type == EntryType::Directory {
                ops.push(LayerOp::RootMeta(meta));
                continue;
            }
            return Err(ImageError::InvalidArchive(
                "tar layer has non-directory entry at root path".into(),
            ));
        };
        let parents = parents_slice.join(&b'/');

        let parent_parts = parents_slice.iter().map(Vec::as_slice);
        if name == b".wh..wh..opq" {
            check_image_path(parent_parts)?;
            ops.push(LayerOp::OpaqueWhiteout { parents });
            continue;
        }
        if let Some(target_name) = name.strip_prefix(b".wh.") {
            if target_name.is_empty() || target_name.starts_with(b".wh.") {
                continue;
            }
            check_image_path(parent_parts.chain([target_name]))?;
            ops.push(LayerOp::SingleWhiteout {
                parents,
                target_name: target_name.to_vec(),
            });
            continue;
        }
        check_image_path(parent_parts.chain([name.as_slice()]))?;

        match entry_type {
            EntryType::Directory => {
                ops.push(LayerOp::Directory {
                    parents,
                    name: name.clone(),
                    meta,
                });
            }
            EntryType::Regular | EntryType::Continuous => {
                let content = read_tar_file_content(&store_ref, &mut entry, opts.blob_cap)
                    .map_err(|e| budget.map_err(e))?;
                match content {
                    FileContent::InMemory(bytes) => {
                        let size = bytes.len() as u64;
                        if bytes.is_empty() {
                            ops.push(LayerOp::Regular {
                                parents,
                                name: name.clone(),
                                meta,
                                size: 0,
                                slices: Vec::new(),
                            });
                        } else {
                            let content_key = (size, Sha256::digest(bytes.as_slice()).into());
                            if opts.pack_small_files && bytes.len() <= effective_pack_limit {
                                let run_idx = match small_dedupe.get(&content_key) {
                                    Some(&existing) => existing,
                                    None => {
                                        let run = packer.push(&bytes)?;
                                        small_dedupe.insert(content_key, run);
                                        run
                                    }
                                };
                                let op_idx = ops.len();
                                ops.push(LayerOp::Regular {
                                    parents,
                                    name: name.clone(),
                                    meta,
                                    size,
                                    slices: Vec::new(),
                                });
                                pending_packed.push((op_idx, run_idx));
                            } else if let Some(existing_slices) = split_dedupe.get(&content_key) {
                                ops.push(LayerOp::Regular {
                                    parents,
                                    name: name.clone(),
                                    meta,
                                    size,
                                    slices: existing_slices.clone(),
                                });
                            } else {
                                let slices = split_fixed(&store_ref, &bytes, opts.blob_cap)?;
                                split_dedupe.insert(content_key, slices.clone());
                                ops.push(LayerOp::Regular {
                                    parents,
                                    name: name.clone(),
                                    meta,
                                    size,
                                    slices,
                                });
                            }
                        }
                    }
                    FileContent::Stored { size, slices } => {
                        ops.push(LayerOp::Regular {
                            parents,
                            name: name.clone(),
                            meta,
                            size,
                            slices,
                        });
                    }
                    FileContent::DataBlob { .. }
                    | FileContent::Spooled { .. }
                    | FileContent::Packed { .. } => {
                        unreachable!("read_tar_file_content only returns InMemory or Stored")
                    }
                }
            }
            EntryType::Symlink => {
                let target = entry
                    .link_name_bytes()
                    .ok_or_else(|| {
                        ImageError::InvalidArchive("symlink tar entry missing target".into())
                    })?
                    .into_owned();
                check_symlink_target(&target)?;
                ops.push(LayerOp::Symlink {
                    parents,
                    name: name.clone(),
                    meta,
                    target,
                });
            }
            EntryType::Link => {
                let link_raw = entry
                    .link_name_bytes()
                    .ok_or_else(|| {
                        ImageError::InvalidArchive("hardlink tar entry missing target".into())
                    })?
                    .into_owned();
                let target = normalize_path_components(&link_raw)?.join(&b'/');
                ops.push(LayerOp::Hardlink {
                    parents,
                    name: name.clone(),
                    target,
                });
            }
            EntryType::Char | EntryType::Block => {
                let kind = if entry_type == EntryType::Char {
                    InodeKind::CharDevice
                } else {
                    InodeKind::BlockDevice
                };
                let major = entry.header().device_major()?.unwrap_or(0);
                let minor = entry.header().device_minor()?.unwrap_or(0);
                ops.push(LayerOp::Special {
                    parents,
                    name: name.clone(),
                    kind,
                    meta,
                    rdev_major: major,
                    rdev_minor: minor,
                });
            }
            EntryType::Fifo => {
                ops.push(LayerOp::Special {
                    parents,
                    name: name.clone(),
                    kind: InodeKind::Fifo,
                    meta,
                    rdev_major: 0,
                    rdev_minor: 0,
                });
            }
            other => {
                return Err(ImageError::InvalidArchive(format!(
                    "unsupported tar entry type {other:?}"
                )));
            }
        }
    }

    let packed_runs = packer.finish()?;
    for (op_idx, run_idx) in pending_packed {
        if let LayerOp::Regular { slices, .. } = &mut ops[op_idx] {
            *slices = packed_runs[run_idx].clone();
        }
    }

    let mut unique_blobs = BTreeSet::new();
    for op in &ops {
        if let LayerOp::Regular { slices, .. } = op {
            for s in slices {
                unique_blobs.insert(s.blob_id);
            }
        }
    }

    let uncompressed_bytes = budget.total_bytes().saturating_sub(bytes_before);

    Ok(LayerDelta {
        ops,
        blob_ids: unique_blobs.into_iter().collect(),
        uncompressed_bytes,
        entry_count,
    })
}

impl TreeState {
    /// Replay a pre-extracted [`LayerDelta`] onto this mutable filesystem tree at 1-based
    /// `layer_idx`.
    pub(crate) fn apply_layer_delta(
        &mut self,
        delta: &LayerDelta,
        layer_idx: u32,
    ) -> Result<(), ImageError> {
        for op in &delta.ops {
            match op {
                LayerOp::RootMeta(meta) => {
                    let root = &mut self.nodes[ROOT_NODE_IDX];
                    root.mode = meta.mode;
                    root.uid = meta.uid;
                    root.gid = meta.gid;
                    root.mtime_sec = meta.mtime_sec;
                    root.mtime_nsec = meta.mtime_nsec;
                    root.xattrs = meta.xattrs.clone();
                }
                LayerOp::OpaqueWhiteout { parents } => {
                    let parent_dir = self.ensure_parent_dir(&split_path(parents), layer_idx)?;
                    self.apply_opaque_whiteout(parent_dir, layer_idx);
                }
                LayerOp::SingleWhiteout {
                    parents,
                    target_name,
                } => {
                    if let Some(parent_dir) = self.lookup_existing_dir(&split_path(parents))? {
                        self.apply_single_whiteout(parent_dir, target_name, layer_idx);
                    }
                }
                LayerOp::Directory {
                    parents,
                    name,
                    meta,
                } => {
                    let parent_dir = self.ensure_parent_dir(&split_path(parents), layer_idx)?;
                    let existing_dir = match &self.nodes[parent_dir].body {
                        NodeBody::Directory(children) => children
                            .get(name)
                            .filter(|s| self.nodes[s.node].kind.is_dir())
                            .map(|s| s.node),
                        _ => None,
                    };
                    if let Some(dir_node) = existing_dir {
                        let node = &mut self.nodes[dir_node];
                        node.mode = meta.mode;
                        node.uid = meta.uid;
                        node.gid = meta.gid;
                        node.mtime_sec = meta.mtime_sec;
                        node.mtime_nsec = meta.mtime_nsec;
                        node.xattrs = meta.xattrs.clone();
                        if let NodeBody::Directory(children) = &mut self.nodes[parent_dir].body
                            && let Some(slot) = children.get_mut(name)
                        {
                            slot.touched_layer = layer_idx;
                        }
                    } else {
                        let dir_node = self.alloc_node(Node {
                            kind: InodeKind::Directory,
                            mode: meta.mode,
                            uid: meta.uid,
                            gid: meta.gid,
                            mtime_sec: meta.mtime_sec,
                            mtime_nsec: meta.mtime_nsec,
                            rdev_major: 0,
                            rdev_minor: 0,
                            body: NodeBody::Directory(BTreeMap::new()),
                            xattrs: meta.xattrs.clone(),
                        })?;
                        self.insert_entry(parent_dir, name.clone(), dir_node, layer_idx)?;
                    }
                }
                LayerOp::Regular {
                    parents,
                    name,
                    meta,
                    size,
                    slices,
                } => {
                    let parent_dir = self.ensure_parent_dir(&split_path(parents), layer_idx)?;
                    let node_id = self.alloc_node(Node {
                        kind: InodeKind::Regular,
                        mode: meta.mode,
                        uid: meta.uid,
                        gid: meta.gid,
                        mtime_sec: meta.mtime_sec,
                        mtime_nsec: meta.mtime_nsec,
                        rdev_major: 0,
                        rdev_minor: 0,
                        body: NodeBody::Regular(FileContent::Stored {
                            size: *size,
                            slices: slices.clone(),
                        }),
                        xattrs: meta.xattrs.clone(),
                    })?;
                    self.insert_entry(parent_dir, name.clone(), node_id, layer_idx)?;
                }
                LayerOp::Symlink {
                    parents,
                    name,
                    meta,
                    target,
                } => {
                    let parent_dir = self.ensure_parent_dir(&split_path(parents), layer_idx)?;
                    let node_id = self.alloc_node(Node {
                        kind: InodeKind::Symlink,
                        mode: meta.mode,
                        uid: meta.uid,
                        gid: meta.gid,
                        mtime_sec: meta.mtime_sec,
                        mtime_nsec: meta.mtime_nsec,
                        rdev_major: 0,
                        rdev_minor: 0,
                        body: NodeBody::Symlink(target.clone()),
                        xattrs: meta.xattrs.clone(),
                    })?;
                    self.insert_entry(parent_dir, name.clone(), node_id, layer_idx)?;
                }
                LayerOp::Hardlink {
                    parents,
                    name,
                    target,
                } => {
                    let parent_dir = self.ensure_parent_dir(&split_path(parents), layer_idx)?;
                    let Some(target_node) = self.lookup_node_nofollow(&split_path(target))? else {
                        return Err(ImageError::InvalidArchive(
                            "hardlink target does not exist in image tree".into(),
                        ));
                    };
                    if self.nodes[target_node].kind.is_dir() {
                        return Err(ImageError::InvalidArchive(
                            "hardlink target cannot be a directory".into(),
                        ));
                    }
                    self.insert_entry(parent_dir, name.clone(), target_node, layer_idx)?;
                }
                LayerOp::Special {
                    parents,
                    name,
                    kind,
                    meta,
                    rdev_major,
                    rdev_minor,
                } => {
                    let parent_dir = self.ensure_parent_dir(&split_path(parents), layer_idx)?;
                    let node_id = self.alloc_node(Node {
                        kind: *kind,
                        mode: meta.mode,
                        uid: meta.uid,
                        gid: meta.gid,
                        mtime_sec: meta.mtime_sec,
                        mtime_nsec: meta.mtime_nsec,
                        rdev_major: *rdev_major,
                        rdev_minor: *rdev_minor,
                        body: NodeBody::Special,
                        xattrs: meta.xattrs.clone(),
                    })?;
                    self.insert_entry(parent_dir, name.clone(), node_id, layer_idx)?;
                }
            }
        }
        Ok(())
    }
}

pub(super) fn extract_tar_meta<R: Read>(
    entry: &mut tar::Entry<'_, R>,
) -> Result<TarMeta, ImageError> {
    let header = entry.header();
    let mode = header.mode().unwrap_or(0o644) & MODE_PERM_MASK;
    let mut uid = header
        .uid()
        .ok()
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let mut gid = header
        .gid()
        .ok()
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let mut mtime_sec = header.mtime().unwrap_or(0) as i64;
    let mut mtime_nsec = 0u32;
    let mut xattrs_map: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();

    if let Ok(Some(exts)) = entry.pax_extensions() {
        for ext_res in exts {
            let Ok(ext) = ext_res else {
                continue;
            };
            let key_bytes = ext.key_bytes();
            if let Some(xattr_name) = key_bytes
                .strip_prefix(b"SCHILY.xattr.")
                .or_else(|| key_bytes.strip_prefix(b"LIBARCHIVE.xattr."))
            {
                let value_bytes = ext.value_bytes();
                validate_xattr_name(xattr_name)
                    .map_err(|e| ImageError::InvalidArchive(e.to_string()))?;
                validate_xattr_value(value_bytes)
                    .map_err(|e| ImageError::InvalidArchive(e.to_string()))?;
                if !xattrs_map.contains_key(xattr_name) && xattrs_map.len() >= MAX_XATTRS_PER_INODE
                {
                    return Err(ImageError::InvalidArchive(format!(
                        "tar entry has more than MAX_XATTRS_PER_INODE ({MAX_XATTRS_PER_INODE}) xattrs"
                    )));
                }
                xattrs_map.insert(xattr_name.to_vec(), value_bytes.to_vec());
                continue;
            }
            let Ok(key) = ext.key() else {
                continue;
            };
            let Ok(val) = ext.value() else {
                continue;
            };
            match key {
                "uid" => {
                    if let Ok(v) = val.parse::<u32>() {
                        uid = v;
                    }
                }
                "gid" => {
                    if let Ok(v) = val.parse::<u32>() {
                        gid = v;
                    }
                }
                "mtime" => {
                    if let Some((sec, nsec)) = parse_pax_timestamp(val) {
                        mtime_sec = sec;
                        mtime_nsec = nsec;
                    }
                }
                _ => {}
            }
        }
    }

    let xattrs = xattrs_map
        .into_iter()
        .map(|(name, value)| ImageXattr { name, value })
        .collect();

    Ok(TarMeta {
        mode,
        uid,
        gid,
        mtime_sec,
        mtime_nsec,
        xattrs,
    })
}

pub(crate) fn parse_pax_timestamp(raw: &str) -> Option<(i64, u32)> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let (negative, rest) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let (sec_str, frac_str) = match rest.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (rest, None),
    };
    let sec_abs = sec_str.parse::<i64>().ok()?;
    let nsec_raw = match frac_str {
        Some(f) if !f.is_empty() => {
            if !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let mut nsec = 0u32;
            let mut place = 100_000_000u32;
            for b in f.bytes().take(9) {
                nsec += u32::from(b - b'0') * place;
                place /= 10;
            }
            nsec
        }
        _ => 0u32,
    };

    if negative {
        if nsec_raw == 0 {
            Some((-sec_abs, 0))
        } else {
            Some((-sec_abs - 1, 1_000_000_000 - nsec_raw))
        }
    } else {
        Some((sec_abs, nsec_raw))
    }
}

/// Strict PAX timestamp parser for build-context uploads.
///
/// Unlike [`parse_pax_timestamp`], rejects leading/trailing whitespace, empty integer or
/// fractional parts, and out-of-range values; accepts `i64::MIN` (`"-9223372036854775808"`) and
/// floors negative fractional timestamps toward negative infinity (e.g. `"-10.25"` -> `(-11,
/// 750_000_000)`, matching POSIX `tv_sec`).
pub(crate) fn parse_pax_timestamp_strict(raw: &str) -> Option<(i64, u32)> {
    if raw.is_empty() {
        return None;
    }
    let (negative, rest) = match raw.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, raw.strip_prefix('+').unwrap_or(raw)),
    };
    let (sec_str, frac_str) = match rest.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (rest, None),
    };
    if sec_str.is_empty() || !sec_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let sec_mag = sec_str.parse::<u64>().ok()?;
    let (nsec_raw, has_nonzero_frac) = match frac_str {
        Some(f) => {
            if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let mut nsec = 0u32;
            let mut place = 100_000_000u32;
            for b in f.bytes().take(9) {
                nsec += u32::from(b - b'0') * place;
                place /= 10;
            }
            let any_nonzero = f.bytes().any(|b| b != b'0');
            (nsec, any_nonzero)
        }
        None => (0u32, false),
    };

    if !negative {
        let sec = i64::try_from(sec_mag).ok()?;
        return Some((sec, nsec_raw));
    }

    let min_abs = i64::MIN.unsigned_abs();
    if !has_nonzero_frac {
        if sec_mag > min_abs {
            return None;
        }
        let sec = if sec_mag == min_abs {
            i64::MIN
        } else {
            -(sec_mag as i64)
        };
        Some((sec, 0))
    } else {
        let floored_abs = sec_mag.checked_add(1)?;
        if floored_abs > min_abs {
            return None;
        }
        let sec = if floored_abs == min_abs {
            i64::MIN
        } else {
            -(floored_abs as i64)
        };
        let nsec = if nsec_raw == 0 {
            999_999_999
        } else {
            1_000_000_000 - nsec_raw
        };
        Some((sec, nsec))
    }
}

pub(super) fn read_tar_file_content<S: BlobStore + ?Sized, R: Read>(
    store: &S,
    entry: &mut tar::Entry<'_, R>,
    blob_cap: usize,
) -> Result<FileContent, ImageError> {
    let declared_size = entry.size();
    if declared_size <= STREAM_SPILL_THRESHOLD {
        // Cap initial capacity so a forged tar header cannot pre-allocate past a small budget.
        let mut bytes = Vec::with_capacity((declared_size as usize).min(64 * 1024));
        entry.read_to_end(&mut bytes)?;
        return Ok(FileContent::InMemory(Arc::new(bytes)));
    }

    let mut slices = Vec::new();
    let mut total_size = 0u64;
    let mut buf = vec![0u8; blob_cap];
    loop {
        let filled = read_full_chunk(entry, &mut buf)?;
        if filled == 0 {
            break;
        }
        let (blob_id, _) = store.put_data(&buf[..filled])?;
        slices.push(BlobSlice {
            blob_id,
            offset: 0,
            len: filled as u32,
        });
        total_size += filled as u64;
    }
    Ok(FileContent::Stored {
        size: total_size,
        slices,
    })
}

pub(crate) fn read_full_chunk(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Longest raw archive path read: [`MAX_PATH_LEN`] with room for a leading `./`, a trailing `/`
/// and the `.wh.` of a whiteout, refused before it is split so it costs no more than its bytes.
const MAX_RAW_PATH_LEN: usize = MAX_PATH_LEN + 16;

pub(crate) fn normalize_path_components(raw: &[u8]) -> Result<Vec<Vec<u8>>, ImageError> {
    if raw.len() > MAX_RAW_PATH_LEN {
        return Err(ImageError::InvalidPath(format!(
            "path starting {:?} is longer than {MAX_RAW_PATH_LEN} bytes",
            String::from_utf8_lossy(&raw[..64])
        )));
    }
    if raw.contains(&0) {
        return Err(ImageError::InvalidPath("path contains NUL byte".into()));
    }
    let mut parts: Vec<Vec<u8>> = Vec::new();
    for seg in raw.split(|&b| b == b'/') {
        if seg.is_empty() || seg == b"." {
            continue;
        }
        if seg == b".." {
            if parts.pop().is_none() {
                return Err(ImageError::InvalidPath(format!(
                    "path {:?} escapes root directory",
                    String::from_utf8_lossy(raw)
                )));
            }
            continue;
        }
        parts.push(seg.to_vec());
    }
    Ok(parts)
}

/// Refuse a name longer than [`MAX_NAME_LEN`] or an absolute path longer than [`MAX_PATH_LEN`]:
/// the path an entry names, the target of a whiteout, the directory of an opaque whiteout.
pub(crate) fn check_image_path<'a>(
    parts: impl IntoIterator<Item = &'a [u8]>,
) -> Result<(), ImageError> {
    let mut len = 0;
    for part in parts {
        len += 1 + part.len();
        if part.len() > MAX_NAME_LEN || len > MAX_PATH_LEN {
            return Err(ImageError::InvalidPath(format!(
                "name {:?} is longer than {MAX_NAME_LEN} bytes or its path longer than {MAX_PATH_LEN}",
                String::from_utf8_lossy(&part[..part.len().min(64)])
            )));
        }
    }
    Ok(())
}

/// The components of a [`LayerOp`] path (normalized, joined by `/`; empty for the root).
pub(super) fn split_path(joined: &[u8]) -> Vec<Vec<u8>> {
    joined
        .split(|&b| b == b'/')
        .filter(|c| !c.is_empty())
        .map(<[u8]>::to_vec)
        .collect()
}

pub(crate) fn check_symlink_target(target: &[u8]) -> Result<(), ImageError> {
    if target.len() > MAX_PATH_LEN {
        return Err(ImageError::InvalidPath(format!(
            "symlink target is longer than {MAX_PATH_LEN} bytes"
        )));
    }
    Ok(())
}
