//! Strict `O(dirty_inodes)` filesystem diff for Vivid overlayfs upper disks.
//!
//! Walks `/upper` on the host ext4 upper disk via [`Ext4Reader`] and performs
//! `O(depth)` point lookups against either an `RVIM` image (`RvimLower`) or an
//! EROFS root lower (`ErofsLower`). Never scans untouched lower files unless an
//! opaque directory explicitly replaces a lower subtree.

mod patch;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use rvisor_blob::{BlobId, BlobStore};
use rvisor_image::{ImageReader, InodeKind};

use crate::erofs_reader::ErofsReader;
use crate::ext4_reader::{
    Ext4Reader, S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFMT, S_IFREG, S_IFSOCK, UpperEntry,
};
use patch::PatchBuilder;

/// Default maximum unified patch length (1 MiB).
pub const DEFAULT_MAX_PATCH_BYTES: usize = 1024 * 1024;

/// Default maximum individual file size eligible for unified text diffing (256 KiB).
pub const DEFAULT_MAX_FILE_BYTES: usize = 256 * 1024;

const SCAFFOLD_DIRS: [&str; 4] = ["/dev", "/proc", "/run", "/sys"];

/// Options controlling [`compute_upper_disk_diff_against_rvim`] and
/// [`compute_upper_disk_diff_against_erofs`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FsDiffOptions {
    pub include_patch: bool,
    pub max_patch_bytes: usize,
    pub max_file_bytes: usize,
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

/// File kind reported in an [`FsDiffEntry`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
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
    /// Decode a POSIX `st_mode` file type into [`FsDiffFileKind`].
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

    /// Encode this kind as a compact wire byte.
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Regular => 1,
            Self::Directory => 2,
            Self::Symlink => 3,
            Self::CharDev => 4,
            Self::BlockDev => 5,
            Self::Fifo => 6,
            Self::Socket => 7,
            Self::Other => 0,
        }
    }

    const fn from_rvim_kind(kind: InodeKind) -> Self {
        match kind {
            InodeKind::Regular => Self::Regular,
            InodeKind::Directory => Self::Directory,
            InodeKind::Symlink => Self::Symlink,
            InodeKind::CharDevice => Self::CharDev,
            InodeKind::BlockDevice => Self::BlockDev,
            InodeKind::Fifo => Self::Fifo,
        }
    }
}

/// One added, modified, or deleted entry in an [`FsDiff`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FsDiffEntry {
    pub path: String,
    pub kind: FsDiffFileKind,
    pub size: u64,
    pub old_size: Option<u64>,
    pub mode: u32,
    pub delta_bytes: u64,
}

/// Structured filesystem diff between a base lower image and a Vivid overlayfs upper disk.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FsDiff {
    pub added: Vec<FsDiffEntry>,
    pub modified: Vec<FsDiffEntry>,
    pub deleted: Vec<FsDiffEntry>,
    pub total_delta_bytes: u64,
    pub patch: Option<String>,
    pub patch_truncated: bool,
}

impl FsDiff {
    /// Returns `true` when there are no added, modified, or deleted entries.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.deleted.is_empty()
    }

    /// Total number of added, modified, and deleted entries.
    pub fn total_changes(&self) -> usize {
        self.added.len() + self.modified.len() + self.deleted.len()
    }
}

/// Lightweight metadata returned by [`LowerImageLookup`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LowerEntryMeta {
    pub kind: FsDiffFileKind,
    pub size: u64,
    pub mode: u32,
}

/// Read-only `O(depth)` lookup interface over a lower filesystem image.
pub trait LowerImageLookup {
    /// Look up `path` without following a final symlink.
    fn lookup(&self, path: &str) -> Result<Option<LowerEntryMeta>, String>;

    /// Read the full byte payload of regular file `path` (or `None` if absent or non-regular).
    fn read_file_bytes(&self, path: &str) -> Result<Option<Vec<u8>>, String>;

    /// List all descendants strictly beneath `dir_path` (called ONLY for opaque directories
    /// or whited-out lower directories).
    fn list_subtree(&self, dir_path: &str) -> Result<Vec<(String, LowerEntryMeta)>, String>;
}

/// [`LowerImageLookup`] backed by an `RVIM` [`ImageReader`] and [`BlobStore`].
pub struct RvimLower<'a, S: BlobStore + ?Sized> {
    store: &'a S,
    reader: ImageReader,
}

impl<'a, S: BlobStore + ?Sized> RvimLower<'a, S> {
    pub fn load(store: &'a S, image_id: &BlobId) -> Result<Self, String> {
        let reader = ImageReader::load(store, image_id)
            .map_err(|e| format!("load RVIM image {image_id:?}: {e}"))?;
        Ok(Self { store, reader })
    }

    fn collect_subtree(
        &self,
        dir_ino: rvisor_image::ImageInodeId,
        prefix: &str,
        out: &mut Vec<(String, LowerEntryMeta)>,
    ) -> Result<(), String> {
        let entries = self
            .reader
            .readdir(dir_ino)
            .map_err(|e| format!("RVIM readdir {prefix}: {e}"))?;
        for entry in entries {
            let name = String::from_utf8_lossy(entry.name);
            let child_path = format!("{prefix}/{name}");
            let inode = self
                .reader
                .getattr(entry.inode)
                .map_err(|e| format!("RVIM getattr {child_path}: {e}"))?;
            let kind = FsDiffFileKind::from_rvim_kind(inode.kind);
            let size = match inode.kind {
                InodeKind::Regular | InodeKind::Symlink => inode.size,
                _ => 0,
            };
            out.push((
                child_path.clone(),
                LowerEntryMeta {
                    kind,
                    size,
                    mode: inode.mode & 0o7777,
                },
            ));
            if inode.kind.is_dir() {
                self.collect_subtree(entry.inode, &child_path, out)?;
            }
        }
        Ok(())
    }
}

impl<S: BlobStore + ?Sized> LowerImageLookup for RvimLower<'_, S> {
    fn lookup(&self, path: &str) -> Result<Option<LowerEntryMeta>, String> {
        let Some(ino) = self
            .reader
            .resolve_path(path)
            .map_err(|e| format!("RVIM lookup {path}: {e}"))?
        else {
            return Ok(None);
        };
        let inode = self
            .reader
            .getattr(ino)
            .map_err(|e| format!("RVIM getattr {path}: {e}"))?;
        let kind = FsDiffFileKind::from_rvim_kind(inode.kind);
        let size = match inode.kind {
            InodeKind::Regular | InodeKind::Symlink => inode.size,
            _ => 0,
        };
        Ok(Some(LowerEntryMeta {
            kind,
            size,
            mode: inode.mode & 0o7777,
        }))
    }

    fn read_file_bytes(&self, path: &str) -> Result<Option<Vec<u8>>, String> {
        let Some(ino) = self
            .reader
            .resolve_path(path)
            .map_err(|e| format!("RVIM lookup {path}: {e}"))?
        else {
            return Ok(None);
        };
        let inode = self
            .reader
            .getattr(ino)
            .map_err(|e| format!("RVIM getattr {path}: {e}"))?;
        if !inode.kind.is_regular() {
            return Ok(None);
        }
        let bytes = self
            .reader
            .read_file(self.store, ino)
            .map_err(|e| format!("RVIM read_file {path}: {e}"))?;
        Ok(Some(bytes))
    }

    fn list_subtree(&self, dir_path: &str) -> Result<Vec<(String, LowerEntryMeta)>, String> {
        let Some(ino) = self
            .reader
            .resolve_path(dir_path)
            .map_err(|e| format!("RVIM lookup {dir_path}: {e}"))?
        else {
            return Ok(Vec::new());
        };
        let inode = self
            .reader
            .getattr(ino)
            .map_err(|e| format!("RVIM getattr {dir_path}: {e}"))?;
        if !inode.kind.is_dir() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let prefix = dir_path.trim_end_matches('/');
        self.collect_subtree(ino, prefix, &mut out)?;
        Ok(out)
    }
}

/// [`LowerImageLookup`] backed by an uncompressed EROFS lower image ([`ErofsReader`]).
pub struct ErofsLower {
    reader: ErofsReader,
}

impl ErofsLower {
    pub fn open(path: &Path) -> Result<Self, String> {
        Ok(Self {
            reader: ErofsReader::open(path)?,
        })
    }

    fn collect_subtree(
        &self,
        dir_inode: &crate::erofs_reader::ErofsInode,
        prefix: &str,
        out: &mut Vec<(String, LowerEntryMeta)>,
    ) -> Result<(), String> {
        for entry in self.reader.read_dir(dir_inode)? {
            let name = String::from_utf8_lossy(&entry.name);
            let child_path = format!("{prefix}/{name}");
            let inode = self.reader.read_inode(entry.nid)?;
            let kind = FsDiffFileKind::from_mode(inode.mode);
            let size = if inode.is_regular() || inode.is_symlink() {
                inode.size
            } else {
                0
            };
            out.push((
                child_path.clone(),
                LowerEntryMeta {
                    kind,
                    size,
                    mode: inode.mode & 0o7777,
                },
            ));
            if inode.is_dir() {
                self.collect_subtree(&inode, &child_path, out)?;
            }
        }
        Ok(())
    }
}

impl LowerImageLookup for ErofsLower {
    fn lookup(&self, path: &str) -> Result<Option<LowerEntryMeta>, String> {
        let Some(inode) = self.reader.lookup_path(path)? else {
            return Ok(None);
        };
        let kind = FsDiffFileKind::from_mode(inode.mode);
        let size = if inode.is_regular() || inode.is_symlink() {
            inode.size
        } else {
            0
        };
        Ok(Some(LowerEntryMeta {
            kind,
            size,
            mode: inode.mode & 0o7777,
        }))
    }

    fn read_file_bytes(&self, path: &str) -> Result<Option<Vec<u8>>, String> {
        let Some(inode) = self.reader.lookup_path(path)? else {
            return Ok(None);
        };
        if !inode.is_regular() {
            return Ok(None);
        }
        Ok(Some(self.reader.read_file_bytes(&inode)?))
    }

    fn list_subtree(&self, dir_path: &str) -> Result<Vec<(String, LowerEntryMeta)>, String> {
        let Some(inode) = self.reader.lookup_path(dir_path)? else {
            return Ok(Vec::new());
        };
        if !inode.is_dir() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let prefix = dir_path.trim_end_matches('/');
        self.collect_subtree(&inode, prefix, &mut out)?;
        Ok(out)
    }
}

/// Compute a filesystem diff between an `RVIM` base image and a Vivid ext4 upper disk.
pub fn compute_upper_disk_diff_against_rvim<S: BlobStore + ?Sized>(
    store: &S,
    base_image_id: &BlobId,
    upper_disk_path: &Path,
    opts: &FsDiffOptions,
) -> Result<FsDiff, String> {
    let lower = RvimLower::load(store, base_image_id)?;
    compute_upper_disk_diff(&lower, upper_disk_path, opts)
}

/// Compute a filesystem diff between an EROFS lower disk and a Vivid ext4 upper disk.
pub fn compute_upper_disk_diff_against_erofs(
    lower_disk_path: &Path,
    upper_disk_path: &Path,
    opts: &FsDiffOptions,
) -> Result<FsDiff, String> {
    let lower = ErofsLower::open(lower_disk_path)?;
    compute_upper_disk_diff(&lower, upper_disk_path, opts)
}

/// Generic `O(dirty_inodes)` diff engine over any [`LowerImageLookup`] and an ext4 upper disk.
pub fn compute_upper_disk_diff<L: LowerImageLookup + ?Sized>(
    lower: &L,
    upper_disk_path: &Path,
    opts: &FsDiffOptions,
) -> Result<FsDiff, String> {
    let ext4 = Ext4Reader::open(upper_disk_path)?;
    let upper_entries = ext4.walk_upper()?;

    // Track non-whiteout upper paths (for opaque-dir subtree subtraction) and which dirs have children.
    let mut upper_present: HashSet<&str> = HashSet::with_capacity(upper_entries.len());
    let mut dirs_with_children: HashSet<String> = HashSet::new();
    let mut upper_by_path: HashMap<&str, &UpperEntry> = HashMap::with_capacity(upper_entries.len());

    for entry in &upper_entries {
        if !entry.is_whiteout {
            upper_present.insert(entry.path.as_str());
        }
        upper_by_path.insert(entry.path.as_str(), entry);
        if let Some((parent, _)) = entry.path.rsplit_once('/')
            && !parent.is_empty()
        {
            dirs_with_children.insert(parent.to_string());
        }
    }

    let mut added_map: BTreeMap<String, FsDiffEntry> = BTreeMap::new();
    let mut modified_map: BTreeMap<String, FsDiffEntry> = BTreeMap::new();
    let mut deleted_map: BTreeMap<String, FsDiffEntry> = BTreeMap::new();

    for entry in &upper_entries {
        if entry.is_whiteout {
            if let Some(lower_meta) = lower.lookup(&entry.path)? {
                deleted_map.insert(
                    entry.path.clone(),
                    FsDiffEntry {
                        path: entry.path.clone(),
                        kind: lower_meta.kind,
                        size: 0,
                        old_size: Some(lower_meta.size),
                        mode: lower_meta.mode,
                        delta_bytes: lower_meta.size,
                    },
                );
                if lower_meta.kind == FsDiffFileKind::Directory {
                    for (sub_path, sub_meta) in lower.list_subtree(&entry.path)? {
                        deleted_map.entry(sub_path.clone()).or_insert(FsDiffEntry {
                            path: sub_path,
                            kind: sub_meta.kind,
                            size: 0,
                            old_size: Some(sub_meta.size),
                            mode: sub_meta.mode,
                            delta_bytes: sub_meta.size,
                        });
                    }
                }
            }
            continue;
        }

        let perm_mode = entry.inode.perm_mode();
        if entry.inode.is_dir() {
            if opts.exclude_scaffold_dirs
                && SCAFFOLD_DIRS.contains(&entry.path.as_str())
                && !dirs_with_children.contains(&entry.path)
            {
                continue;
            }
            let lower_meta = lower.lookup(&entry.path)?;
            if entry.is_opaque
                && let Some(lm) = lower_meta
                && lm.kind == FsDiffFileKind::Directory
            {
                for (sub_path, sub_meta) in lower.list_subtree(&entry.path)? {
                    if !upper_present.contains(sub_path.as_str()) {
                        deleted_map.entry(sub_path.clone()).or_insert(FsDiffEntry {
                            path: sub_path,
                            kind: sub_meta.kind,
                            size: 0,
                            old_size: Some(sub_meta.size),
                            mode: sub_meta.mode,
                            delta_bytes: sub_meta.size,
                        });
                    }
                }
            }
            match lower_meta {
                None => {
                    added_map.insert(
                        entry.path.clone(),
                        FsDiffEntry {
                            path: entry.path.clone(),
                            kind: FsDiffFileKind::Directory,
                            size: 0,
                            old_size: None,
                            mode: perm_mode,
                            delta_bytes: 0,
                        },
                    );
                }
                Some(lm) => {
                    // Only report an existing directory as modified if its type or mode changed;
                    // skip unchanged ancestor directories that overlayfs merely copied up.
                    if lm.kind != FsDiffFileKind::Directory || lm.mode != perm_mode {
                        modified_map.insert(
                            entry.path.clone(),
                            FsDiffEntry {
                                path: entry.path.clone(),
                                kind: FsDiffFileKind::Directory,
                                size: 0,
                                old_size: Some(lm.size),
                                mode: perm_mode,
                                delta_bytes: 0,
                            },
                        );
                    }
                }
            }
            continue;
        }

        let kind = FsDiffFileKind::from_mode(entry.inode.mode);
        let size = if entry.inode.is_regular() || entry.inode.is_symlink() {
            entry.inode.size
        } else {
            0
        };
        match lower.lookup(&entry.path)? {
            None => {
                added_map.insert(
                    entry.path.clone(),
                    FsDiffEntry {
                        path: entry.path.clone(),
                        kind,
                        size,
                        old_size: None,
                        mode: perm_mode,
                        delta_bytes: size,
                    },
                );
            }
            Some(lm) => {
                modified_map.insert(
                    entry.path.clone(),
                    FsDiffEntry {
                        path: entry.path.clone(),
                        kind,
                        size,
                        old_size: Some(lm.size),
                        mode: perm_mode,
                        delta_bytes: size,
                    },
                );
            }
        }
    }

    let added: Vec<FsDiffEntry> = added_map.into_values().collect();
    let modified: Vec<FsDiffEntry> = modified_map.into_values().collect();
    let deleted: Vec<FsDiffEntry> = deleted_map.into_values().collect();

    let mut total_delta_bytes = 0u64;
    for e in added.iter().chain(modified.iter()).chain(deleted.iter()) {
        total_delta_bytes = total_delta_bytes.saturating_add(e.delta_bytes);
    }

    let (patch, patch_truncated) = if opts.include_patch {
        let mut builder = PatchBuilder::new(opts.max_patch_bytes, opts.max_file_bytes);
        let max_file_bytes_u64 = opts.max_file_bytes as u64;

        // Collect all regular-file patch candidates with known sizes in sorted path order
        // so oversized files are skipped BEFORE allocating/reading file payloads.
        let mut patch_paths: BTreeMap<&str, (bool, u64, bool, u64)> = BTreeMap::new();
        for e in &added {
            if e.kind == FsDiffFileKind::Regular {
                patch_paths.insert(e.path.as_str(), (false, 0, true, e.size));
            }
        }
        for e in &modified {
            if e.kind == FsDiffFileKind::Regular {
                patch_paths.insert(
                    e.path.as_str(),
                    (true, e.old_size.unwrap_or(0), true, e.size),
                );
            }
        }
        for e in &deleted {
            if e.kind == FsDiffFileKind::Regular {
                patch_paths.insert(
                    e.path.as_str(),
                    (true, e.old_size.unwrap_or(e.size), false, 0),
                );
            }
        }

        for (path, (has_old, old_size, has_new, new_size)) in patch_paths {
            if builder.is_full() {
                break;
            }
            if old_size > max_file_bytes_u64 || new_size > max_file_bytes_u64 {
                builder.push_oversized_note(path);
                continue;
            }
            let old_bytes = if has_old {
                lower.read_file_bytes(path)?
            } else {
                None
            };
            let new_bytes = if has_new {
                let entry = upper_by_path[path];
                Some(ext4.read_file_bytes(&entry.inode)?)
            } else {
                None
            };
            builder.push_file_diff(path, old_bytes.as_deref(), new_bytes.as_deref());
        }

        let (text, trunc) = builder.finish();
        (Some(text), trunc)
    } else {
        (None, false)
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

#[cfg(test)]
#[path = "fs_diff_test.rs"]
mod tests;
