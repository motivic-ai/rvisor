use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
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

/// Cap on simultaneously open directory file descriptors during a deep host walk so
/// trees deeper than `RLIMIT_NOFILE` never fail with `EMFILE`. Root is always kept open.
#[cfg(unix)]
const MAX_OPEN_DIR_FDS: usize = 64;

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

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
pub(super) fn stat_dev_ino(stat: &rustix::fs::Stat) -> (u64, u64) {
    (stat.st_dev as u64, stat.st_ino as u64)
}

#[cfg(unix)]
pub(super) fn open_host_root_dir(root: &Path) -> Result<(OwnedFd, rustix::fs::Stat), ImageError> {
    use rustix::fs::{CWD, Mode, OFlags, fstat, openat};
    let fd = openat(
        CWD,
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|err| {
        if err == rustix::io::Errno::NOTDIR {
            ImageError::InvalidPath(format!(
                "ingest_dir path {} is not a directory",
                root.display()
            ))
        } else {
            ImageError::Io(io::Error::from(err))
        }
    })?;
    let stat = fstat(&fd).map_err(io::Error::from)?;
    Ok((fd, stat))
}

/// Return `true` if the open directory `dir_fd` equals or is a descendant of `target_dev_ino`,
/// walking `".."` strictly via `openat` + `fstat` without ever calling `canonicalize()`.
#[cfg(unix)]
pub(super) fn dir_fd_is_within(
    dir_fd: BorrowedFd<'_>,
    target_dev_ino: (u64, u64),
) -> io::Result<bool> {
    use rustix::fs::{Mode, OFlags, fstat, openat};

    #[cfg(target_os = "linux")]
    let walk_flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let walk_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;

    let mut cur_id = stat_dev_ino(&fstat(dir_fd).map_err(io::Error::from)?);
    if cur_id == target_dev_ino {
        return Ok(true);
    }
    let mut owned_cur: Option<OwnedFd> = None;
    loop {
        let parent_fd = {
            let cur_borrow = owned_cur.as_ref().map_or(dir_fd, AsFd::as_fd);
            openat(cur_borrow, "..", walk_flags, Mode::empty()).map_err(io::Error::from)?
        };
        let parent_id = stat_dev_ino(&fstat(&parent_fd).map_err(io::Error::from)?);
        if parent_id == target_dev_ino {
            return Ok(true);
        }
        if parent_id == cur_id {
            return Ok(false);
        }
        cur_id = parent_id;
        owned_cur = Some(parent_fd);
    }
}

#[cfg(unix)]
fn read_dir_fd_sorted(dir_fd: BorrowedFd<'_>) -> Result<Vec<Vec<u8>>, ImageError> {
    let dir = rustix::fs::Dir::read_from(dir_fd).map_err(io::Error::from)?;
    let mut entries = Vec::new();
    for entry_res in dir {
        let entry = entry_res.map_err(io::Error::from)?;
        let name_bytes = entry.file_name().to_bytes();
        if name_bytes == b"." || name_bytes == b".." {
            continue;
        }
        if name_bytes.is_empty() || name_bytes.contains(&b'/') || name_bytes.contains(&0) {
            return Err(ImageError::InvalidPath(
                "host directory entry name contains invalid characters".into(),
            ));
        }
        entries.push(name_bytes.to_vec());
    }
    entries.sort();
    Ok(entries)
}

#[cfg(unix)]
struct HostDirFrame {
    dir_fd: Option<OwnedFd>,
    dev_ino: (u64, u64),
    name_in_parent: Option<Vec<u8>>,
    entries: std::vec::IntoIter<Vec<u8>>,
    rel: String,
    node: usize,
    link: Option<(usize, Vec<u8>)>,
}

#[cfg(unix)]
fn ensure_top_dir_fd(stack: &mut [HostDirFrame]) -> Result<(), ImageError> {
    use rustix::fs::{FileType, Mode, OFlags, fstat, openat};

    let last_idx = stack.len() - 1;
    if stack[last_idx].dir_fd.is_some() {
        return Ok(());
    }
    let anc_idx = stack
        .iter()
        .rposition(|f| f.dir_fd.is_some())
        .expect("root frame always holds an open directory fd");
    let mut reopened: Option<OwnedFd> = None;
    for frame in &stack[(anc_idx + 1)..=last_idx] {
        let name = frame
            .name_in_parent
            .as_deref()
            .expect("non-root frame has name_in_parent");
        let cur_fd = reopened
            .as_ref()
            .map(AsFd::as_fd)
            .unwrap_or_else(|| stack[anc_idx].dir_fd.as_ref().unwrap().as_fd());
        let next_fd = openat(
            cur_fd,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|err| {
            if matches!(err, rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) {
                ImageError::InvalidPath(format!(
                    "host directory {:?} changed during ingest",
                    frame.rel
                ))
            } else {
                ImageError::Io(io::Error::from(err))
            }
        })?;
        let next_stat = fstat(&next_fd).map_err(io::Error::from)?;
        if FileType::from_raw_mode(next_stat.st_mode) != FileType::Directory
            || stat_dev_ino(&next_stat) != frame.dev_ino
        {
            return Err(ImageError::InvalidPath(format!(
                "host directory {:?} changed during ingest",
                frame.rel
            )));
        }
        reopened = Some(next_fd);
    }
    stack[last_idx].dir_fd = reopened;
    Ok(())
}

#[cfg(unix)]
fn evict_oldest_dir_fd_if_needed(stack: &mut [HostDirFrame]) {
    let target = MAX_OPEN_DIR_FDS.saturating_sub(1);
    let mut open_count = stack.iter().filter(|f| f.dir_fd.is_some()).count();
    if open_count <= target {
        return;
    }
    for frame in stack.iter_mut().skip(1) {
        if frame.dir_fd.is_some() {
            frame.dir_fd = None;
            open_count -= 1;
            if open_count <= target {
                break;
            }
        }
    }
}

/// Depth-first, in sorted order, with an explicit stack so the depth of the host tree never
/// reaches the call stack. Walks strictly via `openat`/`statat`/`readlinkat` relative to the
/// pinned `root_fd`, verifying `(dev, ino)` across every `statat -> openat` boundary.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
pub(super) fn walk_host_dir_fd<S: BlobStore + ?Sized>(
    store: &S,
    root_fd: OwnedFd,
    root_dev_ino: (u64, u64),
    tree: &mut TreeState,
    hardlinks: &mut HashMap<(u64, u64), usize>,
    ignore: Option<&DockerIgnore>,
    normalize_owner: bool,
    ignored_entries: &mut u64,
    opts: &IngestOptions,
    budget: &IngestBudget,
) -> Result<(), ImageError> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, readlinkat, statat};

    if tree.excluded_dir_ids.contains(&root_dev_ino) {
        return Err(ImageError::InvalidPath(
            "ingest_dir root overlaps an excluded store or spool directory".into(),
        ));
    }

    let mut entry_count = 0u64;
    let mut layer_bytes = 0u64;
    let root_entries = read_dir_fd_sorted(root_fd.as_fd())?;
    let mut stack = vec![HostDirFrame {
        dir_fd: Some(root_fd),
        dev_ino: root_dev_ino,
        name_in_parent: None,
        entries: root_entries.into_iter(),
        rel: String::new(),
        node: ROOT_NODE_IDX,
        link: None,
    }];

    while let Some(frame) = stack.last_mut() {
        let Some(name_bytes) = frame.entries.next() else {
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

        ensure_top_dir_fd(&mut stack)?;
        let st = {
            let dir_fd = stack.last().unwrap().dir_fd.as_ref().unwrap().as_fd();
            statat(dir_fd, name_bytes.as_slice(), AtFlags::SYMLINK_NOFOLLOW)
                .map_err(io::Error::from)?
        };
        let ft = FileType::from_raw_mode(st.st_mode);

        if ft == FileType::Directory {
            if let Some(ig) = ignore
                && ig.can_prune_dir(&child_rel)
            {
                *ignored_entries += 1;
                continue;
            }
            let child_dev_ino = stat_dev_ino(&st);
            if tree.excluded_dir_ids.contains(&child_dev_ino) {
                return Err(ImageError::InvalidPath(format!(
                    "host directory {child_rel:?} overlaps an excluded store or spool directory"
                )));
            }
            count_entry(&mut entry_count, opts.max_layer_entries, "host directory")?;
            let child_fd = {
                let dir_fd = stack.last().unwrap().dir_fd.as_ref().unwrap().as_fd();
                openat(
                    dir_fd,
                    name_bytes.as_slice(),
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|err| {
                    if matches!(err, rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) {
                        ImageError::InvalidPath(format!(
                            "host directory entry {child_rel:?} changed during ingest"
                        ))
                    } else {
                        ImageError::Io(io::Error::from(err))
                    }
                })?
            };
            let child_fstat = fstat(&child_fd).map_err(io::Error::from)?;
            let opened_dev_ino = stat_dev_ino(&child_fstat);
            if FileType::from_raw_mode(child_fstat.st_mode) != FileType::Directory
                || opened_dev_ino != child_dev_ino
            {
                return Err(ImageError::InvalidPath(format!(
                    "host directory entry {child_rel:?} changed during ingest"
                )));
            }
            if tree.excluded_dir_ids.contains(&opened_dev_ino) {
                return Err(ImageError::InvalidPath(format!(
                    "host directory {child_rel:?} overlaps an excluded store or spool directory"
                )));
            }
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
            apply_host_stat(&mut node, &child_fstat);
            if normalize_owner {
                node.uid = 0;
                node.gid = 0;
            }
            let child_idx = tree.alloc_node(node)?;
            let child_entries = read_dir_fd_sorted(child_fd.as_fd())?;
            if stack.len() > 1 && stack.last().unwrap().entries.len() == 0 {
                stack.last_mut().unwrap().dir_fd = None;
            }
            evict_oldest_dir_fd_if_needed(&mut stack);
            stack.push(HostDirFrame {
                dir_fd: Some(child_fd),
                dev_ino: opened_dev_ino,
                name_in_parent: Some(name_bytes.clone()),
                entries: child_entries.into_iter(),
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
        if let Some(key) = stat_hardlink_key(&st)
            && let Some(&existing_node) = hardlinks.get(&key)
        {
            tree.insert_entry(dir_node_idx, name_bytes, existing_node, 1)?;
            continue;
        }

        let node_idx = if ft == FileType::Symlink {
            let target = {
                let dir_fd = stack.last().unwrap().dir_fd.as_ref().unwrap().as_fd();
                readlinkat(dir_fd, name_bytes.as_slice(), Vec::new())
                    .map_err(io::Error::from)?
                    .into_bytes()
            };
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
            apply_host_stat(&mut node, &st);
            if normalize_owner {
                node.uid = 0;
                node.gid = 0;
            }
            tree.alloc_node(node)?
        } else if ft == FileType::RegularFile {
            let file_fd = {
                let dir_fd = stack.last().unwrap().dir_fd.as_ref().unwrap().as_fd();
                openat(
                    dir_fd,
                    name_bytes.as_slice(),
                    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                    Mode::empty(),
                )
                .map_err(|err| {
                    if err == rustix::io::Errno::LOOP {
                        ImageError::InvalidPath(format!(
                            "host directory entry {child_rel:?} changed during ingest"
                        ))
                    } else {
                        ImageError::Io(io::Error::from(err))
                    }
                })?
            };
            let file_fstat = fstat(&file_fd).map_err(io::Error::from)?;
            if FileType::from_raw_mode(file_fstat.st_mode) != FileType::RegularFile
                || stat_dev_ino(&file_fstat) != stat_dev_ino(&st)
            {
                return Err(ImageError::InvalidPath(format!(
                    "host directory entry {child_rel:?} changed during ingest"
                )));
            }
            let file = File::from(file_fd);
            let content = read_host_file_from_open_file(
                tree,
                store,
                file,
                stat_size(&file_fstat),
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
            apply_host_stat(&mut node, &file_fstat);
            if normalize_owner {
                node.uid = 0;
                node.gid = 0;
            }
            tree.alloc_node(node)?
        } else if let Some((kind, major, minor)) = stat_special_node(&st) {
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
            apply_host_stat(&mut node, &st);
            if normalize_owner {
                node.uid = 0;
                node.gid = 0;
            }
            tree.alloc_node(node)?
        } else {
            // Skip Unix domain sockets or unsupported host filesystem entries.
            continue;
        };

        if let Some(key) = stat_hardlink_key(&st) {
            hardlinks.insert(key, node_idx);
        }
        tree.insert_entry(dir_node_idx, name_bytes, node_idx, 1)?;
    }

    Ok(())
}

/// A directory being walked: its remaining entries, its path relative to the walk's root, its
/// node, and the parent and name it is linked under once its walk is done.
#[cfg(not(unix))]
struct HostDirFrame {
    entries: std::vec::IntoIter<(Vec<u8>, PathBuf)>,
    rel: String,
    node: usize,
    link: Option<(usize, Vec<u8>)>,
}

/// Depth-first, in sorted order, with an explicit stack so the depth of the host tree never
/// reaches the call stack.
#[cfg(not(unix))]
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
        } else {
            continue;
        };

        let _ = hardlinks;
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
    let file = File::open(path)?;
    read_host_file_from_open_file(tree, store, file, size, opts, budget, layer_bytes)
}

pub(super) fn read_host_file_from_open_file<S: BlobStore + ?Sized>(
    tree: &mut TreeState,
    store: &S,
    file: File,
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
#[allow(clippy::unnecessary_cast)]
pub(super) fn apply_host_stat(node: &mut Node, stat: &rustix::fs::Stat) {
    node.mode = (stat.st_mode as u32) & MODE_PERM_MASK;
    node.uid = stat.st_uid as u32;
    node.gid = stat.st_gid as u32;
    node.mtime_sec = stat.st_mtime as i64;
    node.mtime_nsec = u32::try_from(stat.st_mtime_nsec)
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
#[allow(clippy::unnecessary_cast)]
fn stat_hardlink_key(stat: &rustix::fs::Stat) -> Option<(u64, u64)> {
    if (stat.st_nlink as u64) > 1 {
        Some(stat_dev_ino(stat))
    } else {
        None
    }
}

#[cfg(unix)]
fn stat_size(stat: &rustix::fs::Stat) -> u64 {
    u64::try_from(stat.st_size).unwrap_or(0)
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn stat_special_node(stat: &rustix::fs::Stat) -> Option<(InodeKind, u32, u32)> {
    use rustix::fs::FileType;
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::Fifo => Some((InodeKind::Fifo, 0, 0)),
        FileType::CharacterDevice => {
            let (maj, min) = decode_rdev(stat.st_rdev as u64);
            Some((InodeKind::CharDevice, maj, min))
        }
        FileType::BlockDevice => {
            let (maj, min) = decode_rdev(stat.st_rdev as u64);
            Some((InodeKind::BlockDevice, maj, min))
        }
        _ => None,
    }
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
