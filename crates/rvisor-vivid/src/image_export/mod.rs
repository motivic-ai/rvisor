//! Export a Vivid overlayfs upper disk onto its base `RVIM` image, producing a
//! new content-addressed portable `RVIM` image while reusing untouched base extents.

use std::collections::HashMap;
use std::path::Path;

use rvisor_blob::{BlobId, BlobStore, ExtentPacker};
use rvisor_image::{
    ImageOverlay, ImageReader, ImageXattr, IngestOptions, OverlayNodeMeta, ResolvedExtent,
    apply_overlay_to_image, validate_xattr_name, validate_xattr_value,
};

use crate::ext4_reader::{Ext4Inode, Ext4Reader, is_overlay_internal_xattr};

const INLINE_FILE_THRESHOLD: u64 = 256 * 1024;
const STREAM_CHUNK_BYTES: usize = 256 * 1024;
const MAX_NSEC: u32 = 999_999_999;

/// Summary statistics from [`export_upper_disk_image`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VividImageExportStats {
    pub added_entries: u64,
    pub modified_entries: u64,
    pub whiteouts: u64,
    pub opaque_dirs: u64,
    pub bytes_written: u64,
    pub reused_base_extents: u64,
}

/// Output of [`export_upper_disk_image`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VividImageExportResult {
    pub image_id: BlobId,
    pub stats: VividImageExportStats,
}

fn overlay_meta_from_ext4(inode: &Ext4Inode) -> OverlayNodeMeta {
    OverlayNodeMeta {
        mode: inode.perm_mode(),
        uid: inode.uid,
        gid: inode.gid,
        mtime_sec: inode.mtime_sec,
        mtime_nsec: inode.mtime_nsec.min(MAX_NSEC),
    }
}

fn stream_large_file_extents<S: BlobStore + ?Sized>(
    store: &S,
    ext4: &Ext4Reader,
    inode: &Ext4Inode,
    blob_cap: usize,
) -> Result<(Vec<ResolvedExtent>, u64), String> {
    let mut packer =
        ExtentPacker::new(store, blob_cap).map_err(|e| format!("init ExtentPacker: {e}"))?;
    let mut chunk_offsets: Vec<u64> = Vec::new();
    let mut offset = 0u64;
    let mut written = 0u64;

    while offset < inode.size {
        let len = (inode.size - offset).min(STREAM_CHUNK_BYTES as u64) as usize;
        let chunk = ext4.read_file_range(inode, offset, len)?;
        if !chunk.iter().all(|&b| b == 0) {
            packer
                .push(&chunk)
                .map_err(|e| format!("pack chunk at offset {offset}: {e}"))?;
            chunk_offsets.push(offset);
            written += chunk.len() as u64;
        }
        offset += len as u64;
    }

    let packed_runs = packer
        .finish()
        .map_err(|e| format!("finish ExtentPacker: {e}"))?;
    let mut extents = Vec::new();
    for (run_offset, slices) in chunk_offsets.into_iter().zip(packed_runs) {
        let mut cursor = run_offset;
        for slice in slices {
            extents.push(ResolvedExtent {
                file_offset: cursor,
                blob_id: slice.blob_id,
                blob_offset: slice.offset,
                len: slice.len,
            });
            cursor += u64::from(slice.len);
        }
    }
    Ok((extents, written))
}

/// Export a Vivid ext4 upper disk on top of `base_image_id` into `store`,
/// returning a new portable `RVIM` image ID and export statistics.
pub fn export_upper_disk_image<S: BlobStore + ?Sized>(
    store: &S,
    base_image_id: &BlobId,
    upper_disk_path: &Path,
) -> Result<VividImageExportResult, String> {
    let base_reader = ImageReader::load(store, base_image_id)
        .map_err(|e| format!("load base RVIM image {base_image_id:?}: {e}"))?;
    let ext4 = Ext4Reader::open(upper_disk_path)?;
    let upper_entries = ext4.walk_upper()?;

    let ingest_opts = IngestOptions::default();
    let mut overlay = ImageOverlay::new();
    let mut stats = VividImageExportStats::default();
    let mut seen_non_dir_inos: HashMap<u32, String> = HashMap::new();
    let mut preserved_xattrs: Vec<(String, Vec<ImageXattr>)> = Vec::new();
    let mut streamed_bytes = 0u64;

    for entry in &upper_entries {
        if entry.is_whiteout {
            overlay
                .whiteout(&entry.path)
                .map_err(|e| format!("overlay whiteout {}: {e}", entry.path))?;
            stats.whiteouts += 1;
            continue;
        }

        let meta = overlay_meta_from_ext4(&entry.inode);
        let base_ino = base_reader
            .resolve_path(&entry.path)
            .map_err(|e| format!("lookup base path {}: {e}", entry.path))?;

        let user_xattrs: Vec<ImageXattr> = entry
            .xattrs
            .iter()
            .filter(|(name, _)| !is_overlay_internal_xattr(name))
            .filter(|(name, value)| {
                validate_xattr_name(name).is_ok() && validate_xattr_value(value).is_ok()
            })
            .map(|(name, value)| ImageXattr {
                name: name.clone(),
                value: value.clone(),
            })
            .collect();

        if entry.is_opaque {
            overlay
                .mkdir_opaque(&entry.path, meta)
                .map_err(|e| format!("overlay mkdir_opaque {}: {e}", entry.path))?;
            stats.opaque_dirs += 1;
            if base_ino.is_none() {
                stats.added_entries += 1;
            } else {
                stats.modified_entries += 1;
            }
            if !user_xattrs.is_empty() {
                preserved_xattrs.push((entry.path.clone(), user_xattrs));
            }
            continue;
        }

        if entry.inode.is_dir() {
            match base_ino {
                None => {
                    overlay
                        .mkdir(&entry.path, meta)
                        .map_err(|e| format!("overlay mkdir {}: {e}", entry.path))?;
                    stats.added_entries += 1;
                    if !user_xattrs.is_empty() {
                        preserved_xattrs.push((entry.path.clone(), user_xattrs));
                    }
                }
                Some(b_ino) => {
                    let b_inode = base_reader
                        .getattr(b_ino)
                        .map_err(|e| format!("base getattr {}: {e}", entry.path))?;
                    let meta_changed = !b_inode.kind.is_dir()
                        || (b_inode.mode & 0o7777) != meta.mode
                        || b_inode.uid != meta.uid
                        || b_inode.gid != meta.gid;
                    if meta_changed {
                        overlay
                            .mkdir(&entry.path, meta)
                            .map_err(|e| format!("overlay mkdir {}: {e}", entry.path))?;
                        stats.modified_entries += 1;
                    }
                    if !user_xattrs.is_empty() {
                        preserved_xattrs.push((entry.path.clone(), user_xattrs));
                    }
                }
            }
            continue;
        }

        // Non-directory: detect hardlinks by upper inode number.
        if let Some(first_path) = seen_non_dir_inos.get(&entry.inode.ino) {
            overlay
                .link(&entry.path, first_path)
                .map_err(|e| format!("overlay link {} -> {first_path}: {e}", entry.path))?;
            if base_ino.is_none() {
                stats.added_entries += 1;
            } else {
                stats.modified_entries += 1;
            }
            continue;
        }

        if entry.inode.is_regular() {
            seen_non_dir_inos.insert(entry.inode.ino, entry.path.clone());
            if entry.inode.size <= INLINE_FILE_THRESHOLD {
                let bytes = ext4.read_file_bytes(&entry.inode)?;
                overlay
                    .write_file_with_meta(&entry.path, meta, bytes)
                    .map_err(|e| format!("overlay write_file {}: {e}", entry.path))?;
            } else {
                let (extents, written) =
                    stream_large_file_extents(store, &ext4, &entry.inode, ingest_opts.blob_cap)?;
                streamed_bytes += written;
                overlay
                    .put_file_extents(&entry.path, meta, entry.inode.size, extents)
                    .map_err(|e| format!("overlay put_file_extents {}: {e}", entry.path))?;
            }
        } else if entry.inode.is_symlink() {
            seen_non_dir_inos.insert(entry.inode.ino, entry.path.clone());
            let target = ext4.read_symlink(&entry.inode)?;
            overlay
                .symlink_with_meta(&entry.path, meta, target)
                .map_err(|e| format!("overlay symlink {}: {e}", entry.path))?;
        } else if entry.inode.is_char_dev() {
            seen_non_dir_inos.insert(entry.inode.ino, entry.path.clone());
            let (major, minor) = entry.inode.rdev();
            overlay
                .mknod_char(&entry.path, meta, major, minor)
                .map_err(|e| format!("overlay mknod_char {}: {e}", entry.path))?;
        } else if entry.inode.is_block_dev() {
            seen_non_dir_inos.insert(entry.inode.ino, entry.path.clone());
            let (major, minor) = entry.inode.rdev();
            overlay
                .mknod_block(&entry.path, meta, major, minor)
                .map_err(|e| format!("overlay mknod_block {}: {e}", entry.path))?;
        } else if entry.inode.is_fifo() {
            seen_non_dir_inos.insert(entry.inode.ino, entry.path.clone());
            overlay
                .mknod_fifo(&entry.path, meta)
                .map_err(|e| format!("overlay mknod_fifo {}: {e}", entry.path))?;
        } else {
            // Skip sockets / unknown special nodes not representable in RVIM.
            continue;
        }

        if base_ino.is_none() {
            stats.added_entries += 1;
        } else {
            stats.modified_entries += 1;
        }
        if !user_xattrs.is_empty() {
            preserved_xattrs.push((entry.path.clone(), user_xattrs));
        }
    }

    let commit = apply_overlay_to_image(store, Some(&base_reader), &overlay, &ingest_opts)
        .map_err(|e| format!("apply_overlay_to_image: {e}"))?;

    let final_image_id = if preserved_xattrs.is_empty() {
        commit.image_id
    } else {
        let mut index = commit.reader.index().clone();
        for (path, mut xattrs) in preserved_xattrs {
            if let Some(ino) = commit
                .reader
                .resolve_path(&path)
                .map_err(|e| format!("resolve committed path {path}: {e}"))?
            {
                xattrs.sort_by(|a, b| a.name.cmp(&b.name));
                index.xattrs.insert(ino, xattrs);
            }
        }
        let env = index
            .to_envelope()
            .map_err(|e| format!("encode RVIM envelope with xattrs: {e}"))?;
        let (id, _) = store
            .put_index(&env)
            .map_err(|e| format!("store RVIM index with xattrs: {e}"))?;
        id
    };

    stats.bytes_written = commit.data_bytes_written.saturating_add(streamed_bytes);
    stats.reused_base_extents = commit.reused_base_extents as u64;

    Ok(VividImageExportResult {
        image_id: final_image_id,
        stats,
    })
}

#[cfg(test)]
#[path = "image_export_test.rs"]
mod tests;
