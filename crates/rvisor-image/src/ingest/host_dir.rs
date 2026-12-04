use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use rvisor_blob::BlobStore;

use crate::dockerfile::DockerIgnore;
use crate::error::ImageError;
use crate::format::{InodeKind, MODE_PERM_MASK};

use super::IngestOptions;
use super::budget::{IngestBudget, LimitedReader, count_entry};
use super::dedup::{FileContent, Node, NodeBody, ROOT_NODE_IDX};
use super::tree::TreeState;

// ---------------------------------------------------------------------------
// Host Directory Walk (`ingest_dir`)
// ---------------------------------------------------------------------------

pub(crate) fn read_host_dir_sorted(host_dir: &Path) -> Result<Vec<(Vec<u8>, PathBuf)>, ImageError> {
    let mut entries: Vec<(Vec<u8>, PathBuf)> = Vec::new();
    for entry_res in fs::read_dir(host_dir)? {
        let entry = entry_res?;
        let name_bytes = os_str_to_bytes(&entry.file_name());
        if name_bytes.is_empty() || name_bytes.contains(&b'/') || name_bytes.contains(&0) {
            return Err(ImageError::InvalidPath(
                "host directory entry name contains invalid characters".into(),
            ));
        }
        entries.push((name_bytes, entry.path()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

/// A directory being walked: its remaining entries, its path relative to the walk's root, its
/// node, and the parent and name it is linked under once its walk is done.
struct HostDirFrame {
    entries: std::vec::IntoIter<(Vec<u8>, PathBuf)>,
    rel: String,
    node: usize,
    link: Option<(usize, Vec<u8>)>,
}

/// Depth-first, in sorted order, with an explicit stack so the depth of the host tree never
/// reaches the call stack.
#[allow(clippy::too_many_arguments)]
pub(super) fn walk_host_dir<S: BlobStore + ?Sized>(
    store: &S,
    host_root: &Path,
    tree: &mut TreeState,
    hardlinks: &mut HashMap<(u64, u64), usize>,
    ignore: Option<&DockerIgnore>,
    normalize_owner: bool,
    ignored_entries: &mut u64,
    opts: &IngestOptions,
    budget: &IngestBudget,
) -> Result<(), ImageError> {
    let mut entry_count = 0u64;
    let mut layer_bytes = 0u64;
    let mut stack = vec![HostDirFrame {
        entries: read_host_dir_sorted(host_root)?.into_iter(),
        rel: String::new(),
        node: ROOT_NODE_IDX,
        link: None,
    }];
    while let Some(frame) = stack.last_mut() {
        let Some((name_bytes, path)) = frame.entries.next() else {
            let done = stack.pop().expect("stack non-empty");
            if let Some((parent, name)) = done.link {
                let dir_is_ignored = ignore.is_some_and(|ig| ig.is_ignored(&done.rel));
                let has_kept_children = match &tree.nodes[done.node].body {
                    NodeBody::Directory(children) => !children.is_empty(),
                    _ => false,
                };
                if dir_is_ignored && !has_kept_children {
                    *ignored_entries += 1;
                } else {
                    tree.insert_entry(parent, name, done.node, 1)?;
                }
            }
            continue;
        };
        let dir_node_idx = frame.node;
        let name_lossy = String::from_utf8_lossy(&name_bytes);
        let child_rel = if frame.rel.is_empty() {
            name_lossy.into_owned()
        } else {
            format!("{}/{name_lossy}", frame.rel)
        };

        let meta = fs::symlink_metadata(&path)?;
        let file_type = meta.file_type();

        if file_type.is_dir() {
            if let Some(ig) = ignore
                && ig.can_prune_dir(&child_rel)
            {
                *ignored_entries += 1;
                continue;
            }
            count_entry(&mut entry_count, opts.max_layer_entries, "host directory")?;
            let mut node = Node {
                kind: InodeKind::Directory,
                mode: 0o755,
                uid: 0,
                gid: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                rdev_major: 0,
                rdev_minor: 0,
                body: NodeBody::Directory(BTreeMap::new()),
                xattrs: Vec::new(),
            };
            apply_host_meta(&mut node, &meta);
            if normalize_owner {
                node.uid = 0;
                node.gid = 0;
            }
            let child_idx = tree.alloc_node(node)?;
            stack.push(HostDirFrame {
                entries: read_host_dir_sorted(&path)?.into_iter(),
                rel: child_rel,
                node: child_idx,
                link: Some((dir_node_idx, name_bytes)),
            });
            continue;
        }

        if let Some(ig) = ignore
            && ig.is_ignored(&child_rel)
        {
            *ignored_entries += 1;
            continue;
        }

        count_entry(&mut entry_count, opts.max_layer_entries, "host directory")?;

        // Preserve hardlinks within the host directory tree on Unix.
        if let Some(key) = host_hardlink_key(&meta)
            && let Some(&existing_node) = hardlinks.get(&key)
        {
            tree.insert_entry(dir_node_idx, name_bytes, existing_node, 1)?;
            continue;
        }

        let node_idx = if file_type.is_symlink() {
            let target = os_str_to_bytes(fs::read_link(&path)?.as_os_str());
            let mut node = Node {
                kind: InodeKind::Symlink,
                mode: 0o777,
                uid: 0,
                gid: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                rdev_major: 0,
                rdev_minor: 0,
                body: NodeBody::Symlink(target),
                xattrs: Vec::new(),
            };
            apply_host_meta(&mut node, &meta);
            if normalize_owner {
                node.uid = 0;
                node.gid = 0;
            }
            tree.alloc_node(node)?
        } else if file_type.is_file() {
            let content = read_host_file_content(
                tree,
                store,
                &path,
                meta.len(),
                opts,
                budget,
                &mut layer_bytes,
            )?;
            let mut node = Node {
                kind: InodeKind::Regular,
                mode: 0o644,
                uid: 0,
                gid: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                rdev_major: 0,
                rdev_minor: 0,
                body: NodeBody::Regular(content),
                xattrs: Vec::new(),
            };
            apply_host_meta(&mut node, &meta);
            if normalize_owner {
                node.uid = 0;
                node.gid = 0;
            }
            tree.alloc_node(node)?
        } else if let Some((kind, major, minor)) = host_special_node(&meta) {
            let mut node = Node {
                kind,
                mode: 0o600,
                uid: 0,
                gid: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                rdev_major: major,
                rdev_minor: minor,
                body: NodeBody::Special,
                xattrs: Vec::new(),
            };
            apply_host_meta(&mut node, &meta);
            if normalize_owner {
                node.uid = 0;
                node.gid = 0;
            }
            tree.alloc_node(node)?
        } else {
            // Skip Unix domain sockets or unsupported host filesystem entries.
            continue;
        };

        if let Some(key) = host_hardlink_key(&meta) {
            hardlinks.insert(key, node_idx);
        }
        tree.insert_entry(dir_node_idx, name_bytes, node_idx, 1)?;
    }

    Ok(())
}

pub(crate) fn read_host_file_content<S: BlobStore + ?Sized>(
    tree: &mut TreeState,
    store: &S,
    path: &Path,
    size: u64,
    opts: &IngestOptions,
    budget: &IngestBudget,
    layer_bytes: &mut u64,
) -> Result<FileContent, ImageError> {
    if layer_bytes.saturating_add(size) > opts.max_layer_uncompressed_bytes {
        return Err(ImageError::InvalidArchive(format!(
            "host directory is larger than the max_layer_uncompressed_bytes budget of {} bytes",
            opts.max_layer_uncompressed_bytes
        )));
    }
    if budget.total_bytes().saturating_add(size) > opts.max_total_uncompressed_bytes {
        return Err(ImageError::InvalidArchive(budget.total_message()));
    }
    let file = File::open(path)?;
    let mut reader = LimitedReader::layer_at(
        file,
        *layer_bytes,
        opts.max_layer_uncompressed_bytes,
        "a host directory",
        budget,
    );
    let content = tree
        .read_file(store, &mut reader, size, opts)
        .map_err(|e| budget.map_err(e))?;
    *layer_bytes = reader.bytes_read();
    Ok(content)
}

#[cfg(unix)]
pub(crate) fn os_str_to_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    s.as_bytes().to_vec()
}

#[cfg(not(unix))]
pub(crate) fn os_str_to_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    s.to_string_lossy().into_owned().into_bytes()
}

#[cfg(unix)]
pub(super) fn apply_host_meta(node: &mut Node, meta: &fs::Metadata) {
    use std::os::unix::fs::MetadataExt;
    node.mode = meta.mode() & MODE_PERM_MASK;
    node.uid = meta.uid();
    node.gid = meta.gid();
    node.mtime_sec = meta.mtime();
    node.mtime_nsec = u32::try_from(meta.mtime_nsec())
        .unwrap_or(0)
        .min(999_999_999);
}

#[cfg(not(unix))]
pub(super) fn apply_host_meta(node: &mut Node, meta: &fs::Metadata) {
    if let Ok(modified) = meta.modified()
        && let Ok(dur) = modified.duration_since(std::time::UNIX_EPOCH)
    {
        node.mtime_sec = dur.as_secs() as i64;
        node.mtime_nsec = dur.subsec_nanos();
    }
}

#[cfg(unix)]
fn host_hardlink_key(meta: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    if meta.nlink() > 1 {
        Some((meta.dev(), meta.ino()))
    } else {
        None
    }
}

#[cfg(not(unix))]
fn host_hardlink_key(_meta: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

#[cfg(unix)]
fn host_special_node(meta: &fs::Metadata) -> Option<(InodeKind, u32, u32)> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let ft = meta.file_type();
    if ft.is_fifo() {
        Some((InodeKind::Fifo, 0, 0))
    } else if ft.is_char_device() {
        let (maj, min) = decode_rdev(meta.rdev());
        Some((InodeKind::CharDevice, maj, min))
    } else if ft.is_block_device() {
        let (maj, min) = decode_rdev(meta.rdev());
        Some((InodeKind::BlockDevice, maj, min))
    } else {
        None
    }
}

#[cfg(not(unix))]
fn host_special_node(_meta: &fs::Metadata) -> Option<(InodeKind, u32, u32)> {
    None
}

#[cfg(target_os = "linux")]
pub(super) fn decode_rdev(rdev: u64) -> (u32, u32) {
    let major = (((rdev >> 8) & 0x0fff) | ((rdev >> 32) & !0x0fff)) as u32;
    let minor = ((rdev & 0xff) | (((rdev >> 12) as u32 as u64) & !0xff)) as u32;
    (major, minor)
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(super) fn decode_rdev(rdev: u64) -> (u32, u32) {
    let major = ((rdev >> 24) & 0xff) as u32;
    let minor = (rdev & 0x00ff_ffff) as u32;
    (major, minor)
}
