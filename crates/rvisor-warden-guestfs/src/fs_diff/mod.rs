//! Host-side `O(dirty_inodes)` overlay upper-layer filesystem diff (`FsDiff`).
//!
//! Computes added, modified, and deleted paths directly from [`ExtentFs::overlay_changes_with_paths`]
//! and [`ExtentImageSource`] without guest `exec` and without scanning untouched base directories.

mod patch;

#[cfg(test)]
mod fs_diff_test;

use std::collections::{BTreeMap, HashSet};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::abi::{
    S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFMT, S_IFREG, S_IFSOCK, is_dir, is_reg,
};
use rvisor_kernel_fs::{
    EXTENT_ROOT_INO, ExtentDirChange, ExtentFs, ExtentImageSource, ExtentInodeChange,
};
use rvisor_kernel_table::RegisteredThread;

use patch::{PatchBuilder, PatchFileChange};

/// Default maximum total byte length of the generated unified patch (`1 MiB`).
pub const DEFAULT_MAX_PATCH_BYTES: usize = 1024 * 1024;

/// Default maximum per-file byte size eligible for unified text patch generation (`256 KiB`).
pub const DEFAULT_MAX_FILE_BYTES: usize = 256 * 1024;

/// Options controlling [`compute_extent_fs_diff`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FsDiffOptions {
    /// When `true`, generate a bounded unified text diff in [`FsDiff::patch`].
    pub include_patch: bool,
    /// Maximum byte length of [`FsDiff::patch`] before truncating cleanly on a UTF-8 boundary.
    pub max_patch_bytes: usize,
    /// Maximum byte size of a single regular file to include in [`FsDiff::patch`].
    pub max_file_bytes: usize,
    /// When `true`, omit empty warden-created scaffold directories (e.g. `/proc`, `/sys`, `/dev`).
    pub exclude_scaffold_dirs: bool,
}

impl Default for FsDiffOptions {
    fn default() -> Self {
        Self {
            include_patch: false,
            max_patch_bytes: DEFAULT_MAX_PATCH_BYTES,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            exclude_scaffold_dirs: true,
        }
    }
}

/// File type classification for a [`FsDiffEntry`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum FsDiffFileKind {
    Regular,
    Directory,
    Symlink,
    CharDev,
    BlockDev,
    Fifo,
    Socket,
    Other,
}

impl FsDiffFileKind {
    /// Convert a POSIX `st_mode` value (with `S_IFMT` bits) into [`FsDiffFileKind`].
    #[inline]
    pub const fn from_mode(mode: u32) -> Self {
        match mode & S_IFMT {
            S_IFREG => Self::Regular,
            S_IFDIR => Self::Directory,
            S_IFLNK => Self::Symlink,
            S_IFCHR => Self::CharDev,
            S_IFBLK => Self::BlockDev,
            S_IFIFO => Self::Fifo,
            S_IFSOCK => Self::Socket,
            _ => Self::Other,
        }
    }
}

/// Single added, modified, or deleted entry reported in [`FsDiff`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FsDiffEntry {
    /// Canonical absolute path starting with `/` (e.g. `"/etc/nginx/conf.d/app.conf"`).
    pub path: String,
    pub kind: FsDiffFileKind,
    /// Current size in bytes (for `deleted`, the base entry's size).
    pub size: u64,
    /// Previous base-image size in bytes (present for `modified` and `deleted`, `None` for `added`).
    pub old_size: Option<u64>,
    /// Full POSIX mode including `S_IFMT` bits (for `deleted`, the base entry's mode).
    pub mode: u32,
    /// Byte delta attributed to this entry:
    /// - `added` regular file: `size`
    /// - `deleted` regular file: `old_size`
    /// - `modified` regular file (in-place): `max(changed_extent_bytes, |new_size - old_size|)`
    /// - `modified` regular file (replaced): `max(new_size, old_size)`
    /// - non-regular entries: `0`
    pub delta_bytes: u64,
}

/// Upper-layer filesystem diff computed strictly from overlay state in `O(dirty_inodes)`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FsDiff {
    pub added: Vec<FsDiffEntry>,
    pub modified: Vec<FsDiffEntry>,
    pub deleted: Vec<FsDiffEntry>,
    /// Saturating sum of `delta_bytes` across `added`, `modified`, and `deleted`.
    pub total_delta_bytes: u64,
    /// Optional bounded unified text patch (present iff [`FsDiffOptions::include_patch`] is `true`).
    pub patch: Option<String>,
    /// `true` if `patch` was truncated due to `max_patch_bytes` or skipped a file exceeding `max_file_bytes`.
    pub patch_truncated: bool,
}

impl FsDiff {
    /// Returns `true` when there are no added, modified, or deleted entries.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.deleted.is_empty()
    }

    /// Total number of changed paths (`added + modified + deleted`).
    #[inline]
    pub fn total_changes(&self) -> usize {
        self.added.len() + self.modified.len() + self.deleted.len()
    }
}

enum ClassifiedChange {
    Added {
        entry: FsDiffEntry,
        patch: Option<PatchFileChange>,
    },
    Modified {
        entry: FsDiffEntry,
        patch: Option<PatchFileChange>,
    },
    Deleted {
        entry: FsDiffEntry,
        patch: Option<PatchFileChange>,
    },
}

/// Compute a host-side [`FsDiff`] directly over `efs` and its read-only `base` image
/// in `O(dirty_inodes * path_depth)` with zero guest exec and zero scan of untouched
/// base directories.
///
/// Caller must invoke this while the guest is paused (e.g. under STW) so overlay state
/// is consistent.
pub fn compute_extent_fs_diff(
    efs: &ExtentFs,
    thread: &RegisteredThread,
    base: &dyn ExtentImageSource,
    scaffold: &[&[u8]],
    opts: &FsDiffOptions,
) -> Result<FsDiff, Errno> {
    let ov = efs.overlay_changes_with_paths(thread)?;
    let mut inodes: BTreeMap<u64, ExtentInodeChange> =
        ov.changes.inodes.into_iter().map(|i| (i.ino, i)).collect();
    let mut dirs: BTreeMap<u64, ExtentDirChange> =
        ov.changes.dirs.into_iter().map(|d| (d.ino, d)).collect();
    let dir_parents = &ov.dir_parents;
    let base_parents = &ov.base_parents;

    if opts.exclude_scaffold_dirs && !scaffold.is_empty() {
        strip_empty_scaffold_dirs(&mut dirs, &mut inodes, dir_parents, scaffold);
    }

    let mut classified: BTreeMap<String, ClassifiedChange> = BTreeMap::new();

    // Pass 1: directory-level additions, replacements, renames, and deletions.
    for d in dirs.values() {
        let Some(dir_path) = resolve_dir_path(dir_parents, d.ino) else {
            continue;
        };
        let live_names: HashSet<&[u8]> = d.entries.iter().map(|(n, _)| n.as_slice()).collect();

        // 1a. Removed entries not re-created in the same directory.
        for name in &d.removed {
            if live_names.contains(name.as_slice()) {
                continue;
            }
            if !ExtentFs::is_base_ino(d.ino) {
                continue;
            }
            let Some(base_ino) = base.lookup_child(d.ino, name)? else {
                continue;
            };
            let Some(base_info) = base.inode_info(base_ino)? else {
                continue;
            };
            let path = join_path(&dir_path, name);
            let kind = FsDiffFileKind::from_mode(base_info.mode);
            let delta_bytes = if kind == FsDiffFileKind::Regular {
                base_info.size
            } else {
                0
            };
            let patch = (kind == FsDiffFileKind::Regular).then_some(PatchFileChange::Deleted {
                old_base_ino: base_ino,
                old_size: base_info.size,
            });
            classified.insert(
                path.clone(),
                ClassifiedChange::Deleted {
                    entry: FsDiffEntry {
                        path,
                        kind,
                        size: base_info.size,
                        old_size: Some(base_info.size),
                        mode: base_info.mode,
                        delta_bytes,
                    },
                    patch,
                },
            );
        }

        // 1b. Entries present in the overlay directory (added, replaced, or renamed-in).
        for (name, child_ino) in &d.entries {
            let child_ino = *child_ino;
            let path = join_path(&dir_path, name);
            let base_existing_ino = if ExtentFs::is_base_ino(d.ino) {
                base.lookup_child(d.ino, name)?
            } else {
                None
            };

            let (mode, size, data_change) = if let Some(ch) = inodes.get(&child_ino) {
                (ch.mode, ch.size, ch.data.as_ref())
            } else if ExtentFs::is_base_ino(child_ino) {
                let Some(info) = base.inode_info(child_ino)? else {
                    continue;
                };
                (info.mode, info.size, None)
            } else {
                continue;
            };
            let kind = FsDiffFileKind::from_mode(mode);

            if let Some(old_base_ino) = base_existing_ino {
                let Some(old_info) = base.inode_info(old_base_ino)? else {
                    continue;
                };
                if old_base_ino == child_ino {
                    // Same base inode at its original path: only report if actually changed.
                    let Some(ch) = inodes.get(&child_ino) else {
                        continue;
                    };
                    if !base_inode_actually_changed(ch, &old_info) {
                        continue;
                    }
                    let delta_bytes = modified_in_place_delta_bytes(kind, ch, &old_info);
                    let patch = (kind == FsDiffFileKind::Regular
                        && is_reg(old_info.mode)
                        && (data_change.is_some() || size != old_info.size))
                        .then_some(PatchFileChange::Modified {
                            old_base_ino,
                            old_size: old_info.size,
                            new_ino: child_ino,
                            new_size: size,
                        });
                    classified.insert(
                        path.clone(),
                        ClassifiedChange::Modified {
                            entry: FsDiffEntry {
                                path,
                                kind,
                                size,
                                old_size: Some(old_info.size),
                                mode,
                                delta_bytes,
                            },
                            patch,
                        },
                    );
                } else {
                    // Atomic replace / unlink+recreate / rename-over an existing base path.
                    let delta_bytes = if kind == FsDiffFileKind::Regular || is_reg(old_info.mode) {
                        size.max(old_info.size)
                    } else {
                        0
                    };
                    let patch = if kind == FsDiffFileKind::Regular && is_reg(old_info.mode) {
                        Some(PatchFileChange::Modified {
                            old_base_ino,
                            old_size: old_info.size,
                            new_ino: child_ino,
                            new_size: size,
                        })
                    } else if kind == FsDiffFileKind::Regular {
                        Some(PatchFileChange::Added {
                            new_ino: child_ino,
                            new_size: size,
                        })
                    } else if is_reg(old_info.mode) {
                        Some(PatchFileChange::Deleted {
                            old_base_ino,
                            old_size: old_info.size,
                        })
                    } else {
                        None
                    };
                    classified.insert(
                        path.clone(),
                        ClassifiedChange::Modified {
                            entry: FsDiffEntry {
                                path,
                                kind,
                                size,
                                old_size: Some(old_info.size),
                                mode,
                                delta_bytes,
                            },
                            patch,
                        },
                    );
                }
            } else {
                // Path does not exist in base image -> Added.
                let delta_bytes = if kind == FsDiffFileKind::Regular {
                    size
                } else {
                    0
                };
                let patch = (kind == FsDiffFileKind::Regular).then_some(PatchFileChange::Added {
                    new_ino: child_ino,
                    new_size: size,
                });
                classified.insert(
                    path.clone(),
                    ClassifiedChange::Added {
                        entry: FsDiffEntry {
                            path,
                            kind,
                            size,
                            old_size: None,
                            mode,
                            delta_bytes,
                        },
                        patch,
                    },
                );
            }
        }
    }

    // Pass 2: in-place modified base inodes (data write, truncate, chmod/chown/utimens).
    for (&ino, ch) in &inodes {
        if !ExtentFs::is_base_ino(ino) {
            continue;
        }
        let Some(base_info) = base.inode_info(ino)? else {
            continue;
        };
        if !base_inode_actually_changed(ch, &base_info) {
            continue;
        }
        let kind = FsDiffFileKind::from_mode(ch.mode);
        let delta_bytes = modified_in_place_delta_bytes(kind, ch, &base_info);
        let patch = (kind == FsDiffFileKind::Regular
            && is_reg(base_info.mode)
            && (ch.data.is_some() || ch.size != base_info.size))
            .then_some(PatchFileChange::Modified {
                old_base_ino: ino,
                old_size: base_info.size,
                new_ino: ino,
                new_size: ch.size,
            });

        if is_dir(ch.mode) {
            let Some(path) = resolve_dir_path(dir_parents, ino) else {
                continue;
            };
            if path == "/" {
                continue;
            }
            classified
                .entry(path.clone())
                .or_insert(ClassifiedChange::Modified {
                    entry: FsDiffEntry {
                        path,
                        kind,
                        size: ch.size,
                        old_size: Some(base_info.size),
                        mode: ch.mode,
                        delta_bytes,
                    },
                    patch: None,
                });
        } else if let Some(parents) = base_parents.get(&ino) {
            for (parent_ino, name) in parents {
                // Skip if this link was whiteout-removed without being re-added.
                if let Some(d) = dirs.get(parent_ino)
                    && d.removed.iter().any(|r| r == name)
                    && !d.entries.iter().any(|(e, _)| e == name)
                {
                    continue;
                }
                let Some(dir_path) = resolve_dir_path(dir_parents, *parent_ino) else {
                    continue;
                };
                let path = join_path(&dir_path, name);
                classified
                    .entry(path.clone())
                    .or_insert(ClassifiedChange::Modified {
                        entry: FsDiffEntry {
                            path,
                            kind,
                            size: ch.size,
                            old_size: Some(base_info.size),
                            mode: ch.mode,
                            delta_bytes,
                        },
                        patch,
                    });
            }
        }
    }

    let mut added = Vec::new();
    let mut modified = Vec::new();
    let mut deleted = Vec::new();
    let mut total_delta_bytes = 0u64;
    let mut patch_builder = opts.include_patch.then(|| PatchBuilder::new(opts));

    for (path, change) in classified {
        match change {
            ClassifiedChange::Added { entry, patch } => {
                total_delta_bytes = total_delta_bytes.saturating_add(entry.delta_bytes);
                if let (Some(pb), Some(p)) = (patch_builder.as_mut(), patch) {
                    pb.add_file_patch(&path, p, efs, base)?;
                }
                added.push(entry);
            }
            ClassifiedChange::Modified { entry, patch } => {
                total_delta_bytes = total_delta_bytes.saturating_add(entry.delta_bytes);
                if let (Some(pb), Some(p)) = (patch_builder.as_mut(), patch) {
                    pb.add_file_patch(&path, p, efs, base)?;
                }
                modified.push(entry);
            }
            ClassifiedChange::Deleted { entry, patch } => {
                total_delta_bytes = total_delta_bytes.saturating_add(entry.delta_bytes);
                if let (Some(pb), Some(p)) = (patch_builder.as_mut(), patch) {
                    pb.add_file_patch(&path, p, efs, base)?;
                }
                deleted.push(entry);
            }
        }
    }

    let (patch, patch_truncated) = match patch_builder {
        Some(pb) => {
            let (text, trunc) = pb.finish();
            (Some(text), trunc)
        }
        None => (None, false),
    };

    Ok(FsDiff {
        added,
        modified,
        deleted,
        total_delta_bytes,
        patch,
        patch_truncated,
    })
}

fn base_inode_actually_changed(
    ch: &ExtentInodeChange,
    base_info: &rvisor_kernel_fs::ImageInodeInfo,
) -> bool {
    ch.data.is_some()
        || ch.size != base_info.size
        || (ch.mode & 0o7777) != (base_info.mode & 0o7777)
        || ch.uid != base_info.uid
        || ch.gid != base_info.gid
        || ch.mtime_ns != base_info.mtime_ns
}

fn modified_in_place_delta_bytes(
    kind: FsDiffFileKind,
    ch: &ExtentInodeChange,
    base_info: &rvisor_kernel_fs::ImageInodeInfo,
) -> u64 {
    if kind != FsDiffFileKind::Regular {
        return 0;
    }
    let run_bytes: u64 = ch.data.as_ref().map_or(0, |d| {
        d.runs
            .iter()
            .fold(0u64, |acc, &(s, e)| acc.saturating_add(e.saturating_sub(s)))
    });
    run_bytes.max(ch.size.abs_diff(base_info.size))
}

fn strip_empty_scaffold_dirs(
    dirs: &mut BTreeMap<u64, ExtentDirChange>,
    inodes: &mut BTreeMap<u64, ExtentInodeChange>,
    dir_parents: &BTreeMap<u64, (u64, Vec<u8>)>,
    scaffold: &[&[u8]],
) {
    let mut paths = scaffold.to_vec();
    paths.sort_by_key(|p| std::cmp::Reverse(p.len()));

    // Pre-compute canonical paths of dirty directories once without touching `base`.
    let mut path_to_dir_ino: BTreeMap<String, u64> = BTreeMap::new();
    for &dir_ino in dirs.keys() {
        if let Some(p) = resolve_dir_path(dir_parents, dir_ino) {
            path_to_dir_ino.insert(p, dir_ino);
        }
    }

    for raw_path in paths {
        let comps: Vec<&[u8]> = raw_path
            .split(|&b| b == b'/')
            .filter(|c| !c.is_empty())
            .collect();
        let Some((name, parents)) = comps.split_last() else {
            continue;
        };
        let parent_path = if parents.is_empty() {
            "/".to_string()
        } else {
            let joined: Vec<String> = parents
                .iter()
                .map(|c| String::from_utf8_lossy(c).into_owned())
                .collect();
            format!("/{}", joined.join("/"))
        };
        let Some(&parent_ino) = path_to_dir_ino.get(&parent_path) else {
            continue;
        };
        let Some(child_ino) = dirs
            .get(&parent_ino)
            .and_then(|d| d.entries.iter().find(|(n, _)| n.as_slice() == *name))
            .map(|&(_, c)| c)
        else {
            continue;
        };
        if ExtentFs::is_base_ino(child_ino) {
            continue;
        }
        let is_overlay_dir = inodes
            .get(&child_ino)
            .is_some_and(|i| (i.mode & S_IFMT) == S_IFDIR);
        let is_empty = dirs.get(&child_ino).is_none_or(|d| d.entries.is_empty());
        if !is_overlay_dir || !is_empty {
            continue;
        }
        if let Some(parent_dir) = dirs.get_mut(&parent_ino) {
            parent_dir.entries.retain(|(n, _)| n.as_slice() != *name);
        }
        dirs.remove(&child_ino);
        inodes.remove(&child_ino);
    }
}

fn resolve_dir_path(dir_parents: &BTreeMap<u64, (u64, Vec<u8>)>, mut ino: u64) -> Option<String> {
    if ino == EXTENT_ROOT_INO {
        return Some("/".into());
    }
    let mut parts = Vec::new();
    let mut depth = 0usize;
    while ino != EXTENT_ROOT_INO {
        let (parent, name) = dir_parents.get(&ino)?;
        parts.push(String::from_utf8_lossy(name).into_owned());
        ino = *parent;
        depth += 1;
        if depth > 4096 {
            return None;
        }
    }
    parts.reverse();
    Some(format!("/{}", parts.join("/")))
}

fn join_path(dir_path: &str, name: &[u8]) -> String {
    let name_str = String::from_utf8_lossy(name);
    if dir_path == "/" {
        format!("/{name_str}")
    } else {
        format!("{dir_path}/{name_str}")
    }
}
