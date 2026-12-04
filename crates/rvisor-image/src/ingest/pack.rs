use std::collections::{BTreeMap, HashMap};
use std::io::BufWriter;
use std::time::Instant;

use rvisor_blob::{BlobError, BlobId, BlobSlice, BlobStore, ExtentPacker};

use crate::error::ImageError;
use crate::format::{
    ImageConfig, ImageDirent, ImageExtent, ImageIndex, ImageInode, ImageInodeId, ImageXattr,
    MAX_TOTAL_XATTR_BYTES_PER_IMAGE, MODE_PERM_MASK, ROOT_INODE_ID,
};

use super::dedup::{
    FileContent, NodeBody, ROOT_NODE_IDX, SmallContentInput, SmallFileDeduper, push_packed_run,
    spool_read_exact_at,
};
use super::profile::{IngestMemoryBreakdown, IngestPhaseSample, ProcMemSnapshot};
use super::tree::TreeState;
use super::{IngestOptions, IngestResult, IngestStats};

impl TreeState {
    /// Assign canonical image-local inode IDs, persist deduplicated/packed file data blobs,
    /// encode the `RVIM` [`ImageIndex`] inside an [`IndexEnvelope`], and store it in `store`.
    pub(crate) fn finalize<S: BlobStore + ?Sized>(
        self,
        store: &S,
        config: ImageConfig,
        layers_applied: u32,
        opts: &IngestOptions,
    ) -> Result<IngestResult, ImageError> {
        self.finalize_with_profile(store, config, layers_applied, opts, None)
    }

    pub(super) fn finalize_with_profile<S: BlobStore + ?Sized>(
        mut self,
        store: &S,
        config: ImageConfig,
        layers_applied: u32,
        opts: &IngestOptions,
        mut profile: Option<(&mut Vec<IngestPhaseSample>, Instant)>,
    ) -> Result<IngestResult, ImageError> {
        // Phase 1: Deterministic DFS from root to assign image-local inode IDs (`1..=N`)
        // and compute exact POSIX `nlink` counts over the surviving reachable graph.
        let mut node_to_ino: HashMap<usize, ImageInodeId> = HashMap::new();
        let mut ordered_nodes: Vec<usize> = Vec::new();
        let mut nlinks: Vec<u32> = Vec::new();

        node_to_ino.insert(ROOT_NODE_IDX, ROOT_INODE_ID);
        ordered_nodes.push(ROOT_NODE_IDX);
        nlinks.push(2); // '.' and '..'

        self.assign_inodes_dfs(&mut node_to_ino, &mut ordered_nodes, &mut nlinks)?;

        if let Some((phases, started)) = profile.as_mut() {
            let mut breakdown = self.memory_breakdown();
            breakdown.fill_dfs(&node_to_ino, ordered_nodes.capacity(), nlinks.capacity());
            phases.push(IngestPhaseSample {
                phase: "after_dfs",
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                proc_mem: ProcMemSnapshot::capture(),
                breakdown,
            });
        }

        // Phase 2: Pack surviving small files in canonical order and resolve stored extents.
        let mut small_run_by_ino: Vec<u32> = vec![u32::MAX; ordered_nodes.len()];
        let mut split_extents: HashMap<usize, Vec<BlobSlice>> = HashMap::new();
        let mut small_dedupe = SmallFileDeduper::new();
        let mut spool = self
            .spool
            .take()
            .map(BufWriter::into_inner)
            .transpose()
            .map_err(|e| e.into_error())?;
        let mut scratch = Vec::new();
        let mut verify_scratch = Vec::new();
        let mut small_blob_dedupe: HashMap<BlobId, u32> = HashMap::new();
        let mut split_blob_dedupe: HashMap<BlobId, Vec<BlobSlice>> = HashMap::new();
        let mut packer = ExtentPacker::new(store, opts.blob_cap)?;
        let effective_pack_limit = opts.pack_limit();

        let mut file_count = 0u32;
        let mut logical_bytes = 0u64;

        for (ino_idx, &node_idx) in ordered_nodes.iter().enumerate() {
            let node = &mut self.nodes[node_idx];
            let NodeBody::Regular(content) = &mut node.body else {
                continue;
            };
            let size = content.size();
            file_count = file_count
                .checked_add(1)
                .ok_or_else(|| ImageError::InvalidFormat("file count exceeds u32".into()))?;
            logical_bytes = logical_bytes
                .checked_add(size)
                .ok_or_else(|| ImageError::InvalidFormat("logical_bytes exceeds u64".into()))?;

            match content {
                FileContent::InMemory(_) | FileContent::Spooled { .. } => {
                    // Replace the node body immediately so duplicate `Arc<Vec<u8>>` payloads are
                    // released right away and unique in-memory payloads live only inside
                    // `small_dedupe` until it is dropped before `packer.finish_packed()`.
                    let prev = std::mem::replace(content, FileContent::Packed { size });
                    match prev {
                        FileContent::InMemory(arc) => {
                            if !arc.is_empty() {
                                let run = small_dedupe.dedupe_or_insert(
                                    SmallContentInput::InMemory(arc),
                                    spool.as_mut(),
                                    &mut verify_scratch,
                                    |bytes| push_packed_run(&mut packer, bytes),
                                )?;
                                small_run_by_ino[ino_idx] = run;
                            }
                        }
                        FileContent::Spooled { offset, len } => {
                            if len > 0 {
                                let file = spool.as_mut().expect("spooled content has a spool");
                                scratch.resize(len, 0);
                                spool_read_exact_at(file, offset, &mut scratch)?;
                                let run = small_dedupe.dedupe_or_insert(
                                    SmallContentInput::Spooled {
                                        offset,
                                        bytes: &scratch,
                                    },
                                    spool.as_mut(),
                                    &mut verify_scratch,
                                    |bytes| push_packed_run(&mut packer, bytes),
                                )?;
                                small_run_by_ino[ino_idx] = run;
                            }
                        }
                        _ => unreachable!(),
                    }
                }
                FileContent::Stored { .. } => {}
                FileContent::DataBlob { size, blob_id } => {
                    let size = *size;
                    let blob_id = *blob_id;
                    if size == 0 {
                        continue;
                    }
                    if size <= effective_pack_limit as u64 {
                        let run_idx = match small_blob_dedupe.get(&blob_id) {
                            Some(&existing) => existing,
                            None => {
                                let bytes = store.get(&blob_id)?;
                                if bytes.len() as u64 != size {
                                    return Err(ImageError::Blob(BlobError::LengthMismatch {
                                        expected: size,
                                        actual: bytes.len() as u64,
                                    }));
                                }
                                let run_u32 = push_packed_run(&mut packer, &bytes)?;
                                small_blob_dedupe.insert(blob_id, run_u32);
                                run_u32
                            }
                        };
                        small_run_by_ino[ino_idx] = run_idx;
                    } else if let Some(existing_slices) = split_blob_dedupe.get(&blob_id) {
                        split_extents.insert(ino_idx, existing_slices.clone());
                    } else if size <= opts.blob_cap as u64 {
                        let slices = vec![BlobSlice {
                            blob_id,
                            offset: 0,
                            len: size as u32,
                        }];
                        split_extents.insert(ino_idx, slices.clone());
                        split_blob_dedupe.insert(blob_id, slices);
                    } else {
                        let cap_u64 = opts.blob_cap as u64;
                        let chunk_count = usize::try_from(size.div_ceil(cap_u64)).unwrap_or(0);
                        let mut slices = Vec::with_capacity(chunk_count);
                        let mut offset = 0u64;
                        while offset < size {
                            let chunk_len = (size - offset).min(opts.blob_cap as u64) as usize;
                            let chunk = store.get_range(&blob_id, offset, chunk_len)?;
                            let (chunk_id, _) = store.put_data(&chunk)?;
                            slices.push(BlobSlice {
                                blob_id: chunk_id,
                                offset: 0,
                                len: chunk_len as u32,
                            });
                            offset += chunk_len as u64;
                        }
                        split_extents.insert(ino_idx, slices.clone());
                        split_blob_dedupe.insert(blob_id, slices);
                    }
                }
                FileContent::Packed { .. } => {
                    unreachable!("finalize visits each reachable node at most once");
                }
            }
        }

        // Release Phase 2 dedupe maps and spool scratch before finalizing the packer and entering
        // Phase 3.
        drop(small_dedupe);
        drop(small_blob_dedupe);
        drop(split_blob_dedupe);
        drop(spool);
        drop(scratch);
        drop(verify_scratch);

        let packed_runs = packer.finish_packed()?;

        if let Some((phases, started)) = profile.as_mut() {
            let mut breakdown = self.memory_breakdown();
            breakdown.fill_dfs(&node_to_ino, ordered_nodes.capacity(), nlinks.capacity());
            breakdown.fill_pack(small_run_by_ino.capacity(), &packed_runs, &split_extents);
            phases.push(IngestPhaseSample {
                phase: "after_pack",
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                proc_mem: ProcMemSnapshot::capture(),
                breakdown,
            });
        }

        // Phase 3: Emit flat `inodes`, `dirents`, `extents`, `string_pool`, and `refs`.
        let mut refs: Vec<BlobId> = Vec::new();
        let mut ref_map: HashMap<BlobId, u32> = HashMap::new();
        let mut inodes: Vec<ImageInode> = Vec::with_capacity(ordered_nodes.len());
        let mut dirents: Vec<ImageDirent> = Vec::new();
        let mut extents: Vec<ImageExtent> = Vec::new();
        let mut string_pool: Vec<u8> = Vec::new();
        let mut string_intern: HashMap<&[u8], u32> = HashMap::new();
        let mut xattrs: BTreeMap<ImageInodeId, Vec<ImageXattr>> = BTreeMap::new();
        let mut total_xattr_bytes = 0usize;

        for (ino_idx, &node_idx) in ordered_nodes.iter().enumerate() {
            let node = &self.nodes[node_idx];
            let id = ImageInodeId((ino_idx + 1) as u32);
            let nlink = nlinks[ino_idx];

            if !node.xattrs.is_empty() {
                for x in &node.xattrs {
                    total_xattr_bytes = total_xattr_bytes
                        .checked_add(x.name.len())
                        .and_then(|n| n.checked_add(x.value.len()))
                        .ok_or_else(|| {
                            ImageError::InvalidFormat("total xattr byte count overflow".into())
                        })?;
                    if total_xattr_bytes > MAX_TOTAL_XATTR_BYTES_PER_IMAGE {
                        return Err(ImageError::InvalidArchive(format!(
                            "total xattr bytes {total_xattr_bytes} exceeds MAX_TOTAL_XATTR_BYTES_PER_IMAGE ({MAX_TOTAL_XATTR_BYTES_PER_IMAGE})"
                        )));
                    }
                }
                xattrs.insert(id, node.xattrs.clone());
            }

            let (size, data_start, data_len) = match &node.body {
                NodeBody::Directory(children) => {
                    let start = u32::try_from(dirents.len()).map_err(|_| {
                        ImageError::InvalidFormat("dirent_count exceeds u32".into())
                    })?;
                    let count = u32::try_from(children.len()).map_err(|_| {
                        ImageError::InvalidFormat("dirent_count exceeds u32".into())
                    })?;
                    for (name, slot) in children {
                        let (name_offset, name_len) =
                            intern_bytes(&mut string_pool, &mut string_intern, name)?;
                        let child_ino = node_to_ino[&slot.node];
                        let child_kind = self.nodes[slot.node].kind;
                        dirents.push(ImageDirent {
                            name_offset,
                            name_len,
                            child: child_ino,
                            kind: child_kind,
                        });
                    }
                    (0u64, start, count)
                }
                NodeBody::Regular(content) => {
                    let start = u32::try_from(extents.len()).map_err(|_| {
                        ImageError::InvalidFormat("extent_count exceeds u32".into())
                    })?;
                    let count = if small_run_by_ino[ino_idx] != u32::MAX {
                        let run_slices = packed_runs.run_slices(small_run_by_ino[ino_idx] as usize);
                        let count = u32::try_from(run_slices.len()).map_err(|_| {
                            ImageError::InvalidFormat("extent_count exceeds u32".into())
                        })?;
                        let mut file_offset = 0u64;
                        for s in run_slices {
                            let blob_id = packed_runs.blobs()[s.blob_index as usize];
                            let ref_index = intern_ref(&mut refs, &mut ref_map, blob_id)?;
                            extents.push(ImageExtent {
                                file_offset,
                                ref_index,
                                blob_offset: s.offset,
                                len: s.len,
                            });
                            file_offset += u64::from(s.len);
                        }
                        count
                    } else if let FileContent::Stored { slices, .. } = content {
                        let count = u32::try_from(slices.len()).map_err(|_| {
                            ImageError::InvalidFormat("extent_count exceeds u32".into())
                        })?;
                        let mut file_offset = 0u64;
                        for s in slices {
                            let ref_index = intern_ref(&mut refs, &mut ref_map, s.blob_id)?;
                            extents.push(ImageExtent {
                                file_offset,
                                ref_index,
                                blob_offset: s.offset,
                                len: s.len,
                            });
                            file_offset += u64::from(s.len);
                        }
                        count
                    } else if let Some(slices) = split_extents.get(&ino_idx) {
                        let count = u32::try_from(slices.len()).map_err(|_| {
                            ImageError::InvalidFormat("extent_count exceeds u32".into())
                        })?;
                        let mut file_offset = 0u64;
                        for s in slices {
                            let ref_index = intern_ref(&mut refs, &mut ref_map, s.blob_id)?;
                            extents.push(ImageExtent {
                                file_offset,
                                ref_index,
                                blob_offset: s.offset,
                                len: s.len,
                            });
                            file_offset += u64::from(s.len);
                        }
                        count
                    } else {
                        0u32
                    };
                    (content.size(), start, count)
                }
                NodeBody::Symlink(target) => {
                    let (offset, len) = intern_bytes(&mut string_pool, &mut string_intern, target)?;
                    (target.len() as u64, offset, len)
                }
                NodeBody::Special => (0u64, 0u32, 0u32),
            };

            inodes.push(ImageInode {
                id,
                kind: node.kind,
                mode: node.mode & MODE_PERM_MASK,
                uid: node.uid,
                gid: node.gid,
                size,
                mtime_sec: node.mtime_sec,
                mtime_nsec: node.mtime_nsec,
                nlink,
                rdev_major: node.rdev_major,
                rdev_minor: node.rdev_minor,
                data_start,
                data_len,
            });
        }

        // Compute unique stored data-blob byte total.
        let mut unique_blob_bytes = 0u64;
        for blob_id in &refs {
            let meta = store
                .head(blob_id)?
                .ok_or(ImageError::Blob(BlobError::NotFound(*blob_id)))?;
            unique_blob_bytes = unique_blob_bytes
                .checked_add(meta.size)
                .ok_or_else(|| ImageError::InvalidFormat("unique_blob_bytes overflow".into()))?;
        }

        let inode_count = u32::try_from(inodes.len())
            .map_err(|_| ImageError::InvalidFormat("inode_count exceeds u32".into()))?;
        let blob_count = u32::try_from(refs.len())
            .map_err(|_| ImageError::InvalidFormat("blob_count exceeds u32".into()))?;

        let index = ImageIndex {
            config,
            refs,
            inodes,
            dirents,
            extents,
            string_pool,
            xattrs,
        };

        if let Some((phases, started)) = profile.as_mut() {
            let mut breakdown = self.memory_breakdown();
            breakdown.fill_dfs(&node_to_ino, ordered_nodes.capacity(), nlinks.capacity());
            breakdown.fill_pack(small_run_by_ino.capacity(), &packed_runs, &split_extents);
            breakdown.fill_index(&index, Some(&string_intern), Some(&ref_map));
            phases.push(IngestPhaseSample {
                phase: "after_index_tables",
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                proc_mem: ProcMemSnapshot::capture(),
                breakdown,
            });
        }

        // Release all Phase 1, Phase 2, and Phase 3 scratch structures (and the mutable tree
        // state) before allocating the encoded `IndexEnvelope`.
        drop(string_intern);
        drop(ref_map);
        drop(packed_runs);
        drop(small_run_by_ino);
        drop(split_extents);
        drop(node_to_ino);
        drop(ordered_nodes);
        drop(nlinks);
        drop(self);

        let envelope = index.to_envelope()?;

        if let Some((phases, started)) = profile.as_mut() {
            let mut breakdown = IngestMemoryBreakdown::default();
            breakdown.fill_index(&index, None, None);
            breakdown.envelope_bytes = (envelope.refs.capacity() * std::mem::size_of::<BlobId>()
                + envelope.payload.capacity()) as u64;
            phases.push(IngestPhaseSample {
                phase: "after_encode",
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                proc_mem: ProcMemSnapshot::capture(),
                breakdown,
            });
        }

        drop(index);

        let (image_id, _) = store.put_index(&envelope)?;

        Ok(IngestResult {
            image_id,
            stats: IngestStats {
                inode_count,
                file_count,
                logical_bytes,
                unique_blob_bytes,
                blob_count,
                layers_applied,
            },
        })
    }

    /// Pre-order walk, iterative so that the depth of the tree never reaches the call stack.
    fn assign_inodes_dfs(
        &self,
        node_to_ino: &mut HashMap<usize, ImageInodeId>,
        ordered_nodes: &mut Vec<usize>,
        nlinks: &mut Vec<u32>,
    ) -> Result<(), ImageError> {
        let NodeBody::Directory(root_children) = &self.nodes[ROOT_NODE_IDX].body else {
            unreachable!("root is a directory");
        };
        let mut stack = vec![(0usize, root_children.values())];
        while let Some((parent_idx, children)) = stack.last_mut() {
            let parent_idx = *parent_idx;
            let Some(slot) = children.next() else {
                stack.pop();
                continue;
            };
            if let Some(&existing_ino) = node_to_ino.get(&slot.node) {
                let idx = (existing_ino.0 - 1) as usize;
                nlinks[idx] = nlinks[idx]
                    .checked_add(1)
                    .ok_or_else(|| ImageError::InvalidFormat("nlink overflow".into()))?;
                continue;
            }

            let next_raw = u32::try_from(ordered_nodes.len() + 1)
                .map_err(|_| ImageError::InvalidFormat("inode count exceeds u32".into()))?;
            let child_ino = ImageInodeId(next_raw);
            node_to_ino.insert(slot.node, child_ino);
            ordered_nodes.push(slot.node);

            if let NodeBody::Directory(grandchildren) = &self.nodes[slot.node].body {
                nlinks.push(2);
                nlinks[parent_idx] = nlinks[parent_idx]
                    .checked_add(1)
                    .ok_or_else(|| ImageError::InvalidFormat("directory nlink overflow".into()))?;
                stack.push((ordered_nodes.len() - 1, grandchildren.values()));
            } else {
                nlinks.push(1);
            }
        }
        Ok(())
    }
}

fn intern_ref(
    refs: &mut Vec<BlobId>,
    ref_map: &mut HashMap<BlobId, u32>,
    id: BlobId,
) -> Result<u32, ImageError> {
    if let Some(&idx) = ref_map.get(&id) {
        return Ok(idx);
    }
    let idx = u32::try_from(refs.len())
        .map_err(|_| ImageError::InvalidFormat("ref table exceeds u32".into()))?;
    refs.push(id);
    ref_map.insert(id, idx);
    Ok(idx)
}

fn intern_bytes<'a>(
    pool: &mut Vec<u8>,
    intern: &mut HashMap<&'a [u8], u32>,
    bytes: &'a [u8],
) -> Result<(u32, u32), ImageError> {
    let len = u32::try_from(bytes.len())
        .map_err(|_| ImageError::InvalidFormat("string exceeds u32".into()))?;
    if bytes.is_empty() {
        return Ok((0, 0));
    }
    if let Some(&offset) = intern.get(bytes) {
        return Ok((offset, len));
    }
    let offset = u32::try_from(pool.len())
        .map_err(|_| ImageError::InvalidFormat("string_pool exceeds u32".into()))?;
    pool.extend_from_slice(bytes);
    intern.insert(bytes, offset);
    Ok((offset, len))
}
