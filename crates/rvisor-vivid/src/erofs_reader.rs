//! Minimal pure safe Rust read-only EROFS reader for uncompressed lowers produced by
//! `rvisor_image::build_root_lower`.
//!
//! Supports `O(depth)` path lookup, directory listing, and regular file / symlink byte reads
//! for uncompressed `FLAT_PLAIN` and `FLAT_INLINE` layouts.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

const EROFS_SUPER_OFFSET: u64 = 1024;
const EROFS_SUPER_MAGIC: u32 = 0xE0F5_E1E2;
const EROFS_ISLOT_BYTES: u64 = 32;
const EROFS_DIRENT_SIZE: usize = 12;

const EROFS_INODE_EXTENDED_BIT: u16 = 1;
const EROFS_INODE_FLAT_PLAIN: u16 = 0;
const EROFS_INODE_FLAT_INLINE: u16 = 2;

const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;

fn le_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn le_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn le_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

/// Decoded EROFS inode metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ErofsInode {
    pub nid: u64,
    pub ino: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub nlink: u32,
    pub blkaddr: u32,
    pub layout: u16,
    inode_size: u64,
    xattr_bytes: u64,
}

impl ErofsInode {
    pub const fn file_type(&self) -> u32 {
        self.mode & S_IFMT
    }

    pub const fn is_dir(&self) -> bool {
        self.file_type() == S_IFDIR
    }

    pub const fn is_regular(&self) -> bool {
        self.file_type() == S_IFREG
    }

    pub const fn is_symlink(&self) -> bool {
        self.file_type() == S_IFLNK
    }
}

/// One directory entry decoded from an EROFS directory block.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ErofsDirEntry {
    pub nid: u64,
    pub file_type: u8,
    pub name: Vec<u8>,
}

/// Read-only reader for uncompressed EROFS root lower images.
pub struct ErofsReader {
    file: File,
    file_len: u64,
    block_size: usize,
    meta_offset: u64,
    root_nid: u64,
}

impl ErofsReader {
    /// Open an EROFS image at `path` strictly read-only.
    pub fn open(path: &Path) -> Result<Self, String> {
        let file =
            File::open(path).map_err(|e| format!("open EROFS image {}: {e}", path.display()))?;
        Self::from_file(file)
    }

    /// Construct an [`ErofsReader`] from an already-opened read-only [`File`].
    pub fn from_file(file: File) -> Result<Self, String> {
        let file_len = file
            .metadata()
            .map_err(|e| format!("stat EROFS image: {e}"))?
            .len();
        if file_len < EROFS_SUPER_OFFSET + 128 {
            return Err(format!("EROFS image too small ({file_len} bytes)"));
        }

        let mut sb = [0u8; 128];
        file.read_exact_at(&mut sb, EROFS_SUPER_OFFSET)
            .map_err(|e| format!("read EROFS superblock: {e}"))?;

        let magic = le_u32(&sb, 0);
        if magic != EROFS_SUPER_MAGIC {
            return Err(format!(
                "invalid EROFS magic {magic:#010x} (expected {EROFS_SUPER_MAGIC:#010x})"
            ));
        }

        let blkszbits = sb[12];
        if !(9..=16).contains(&blkszbits) {
            return Err(format!("unsupported EROFS blkszbits {blkszbits}"));
        }
        let block_size = 1usize << blkszbits;
        let root_nid = u64::from(le_u16(&sb, 14));
        let meta_blkaddr = u64::from(le_u32(&sb, 40));
        let meta_offset = meta_blkaddr
            .checked_mul(block_size as u64)
            .ok_or_else(|| "EROFS meta_blkaddr overflow".to_string())?;

        Ok(Self {
            file,
            file_len,
            block_size,
            meta_offset,
            root_nid,
        })
    }

    /// Root directory node ID.
    pub const fn root_nid(&self) -> u64 {
        self.root_nid
    }

    /// Block size in bytes.
    pub const fn block_size(&self) -> usize {
        self.block_size
    }

    fn nid_offset(&self, nid: u64) -> Result<u64, String> {
        nid.checked_mul(EROFS_ISLOT_BYTES)
            .and_then(|v| self.meta_offset.checked_add(v))
            .ok_or_else(|| format!("EROFS nid {nid} offset overflow"))
    }

    fn read_exact_checked(&self, offset: u64, buf: &mut [u8]) -> Result<(), String> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| "EROFS read offset overflow".to_string())?;
        if end > self.file_len {
            return Err(format!(
                "EROFS read {offset}..{end} exceeds image length {}",
                self.file_len
            ));
        }
        self.file
            .read_exact_at(buf, offset)
            .map_err(|e| format!("read EROFS at offset {offset}: {e}"))
    }

    /// Read and decode the EROFS inode at `nid`.
    pub fn read_inode(&self, nid: u64) -> Result<ErofsInode, String> {
        let off = self.nid_offset(nid)?;
        let mut head = [0u8; 32];
        self.read_exact_checked(off, &mut head)?;

        let format = le_u16(&head, 0);
        let extended = (format & EROFS_INODE_EXTENDED_BIT) != 0;
        let layout = (format >> 1) & 0x7;
        if layout != EROFS_INODE_FLAT_PLAIN && layout != EROFS_INODE_FLAT_INLINE {
            return Err(format!(
                "unsupported EROFS data layout {layout} on nid {nid} (expected FLAT_PLAIN or FLAT_INLINE)"
            ));
        }

        let xattr_icount = u64::from(le_u16(&head, 2));
        let xattr_bytes = if xattr_icount == 0 {
            0
        } else {
            12 + (xattr_icount - 1) * 4
        };
        let mode = u32::from(le_u16(&head, 4));

        if extended {
            let mut full = [0u8; 64];
            self.read_exact_checked(off, &mut full)?;
            Ok(ErofsInode {
                nid,
                ino: le_u32(&full, 20),
                mode,
                uid: le_u32(&full, 24),
                gid: le_u32(&full, 28),
                size: le_u64(&full, 8),
                mtime_sec: le_u64(&full, 32) as i64,
                mtime_nsec: le_u32(&full, 40),
                nlink: le_u32(&full, 44),
                blkaddr: le_u32(&full, 16),
                layout,
                inode_size: 64,
                xattr_bytes,
            })
        } else {
            Ok(ErofsInode {
                nid,
                ino: le_u32(&head, 20),
                mode,
                uid: u32::from(le_u16(&head, 24)),
                gid: u32::from(le_u16(&head, 26)),
                size: u64::from(le_u32(&head, 8)),
                mtime_sec: 0,
                mtime_nsec: 0,
                nlink: u32::from(le_u16(&head, 6)),
                blkaddr: le_u32(&head, 16),
                layout,
                inode_size: 32,
                xattr_bytes,
            })
        }
    }

    /// Read a byte range `[offset..offset+len)` from `inode` (regular file, symlink, or directory).
    pub fn read_file_range(
        &self,
        inode: &ErofsInode,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, String> {
        if offset >= inode.size || len == 0 {
            return Ok(Vec::new());
        }
        let to_read = (inode.size - offset).min(len as u64) as usize;
        let bs = self.block_size as u64;
        let mut out = vec![0u8; to_read];

        match inode.layout {
            EROFS_INODE_FLAT_PLAIN => {
                let data_base = u64::from(inode.blkaddr)
                    .checked_mul(bs)
                    .ok_or_else(|| "EROFS blkaddr overflow".to_string())?;
                self.read_exact_checked(data_base + offset, &mut out)?;
            }
            EROFS_INODE_FLAT_INLINE => {
                let tail_len = inode.size % bs;
                let external_bytes = inode.size - tail_len;
                let inline_base =
                    self.nid_offset(inode.nid)? + inode.inode_size + inode.xattr_bytes;

                let mut written = 0usize;
                if offset < external_bytes {
                    let ext_take = (external_bytes - offset).min(to_read as u64) as usize;
                    let data_base = u64::from(inode.blkaddr)
                        .checked_mul(bs)
                        .ok_or_else(|| "EROFS blkaddr overflow".to_string())?;
                    self.read_exact_checked(data_base + offset, &mut out[..ext_take])?;
                    written += ext_take;
                }
                if written < to_read {
                    let inline_off = (offset + written as u64) - external_bytes;
                    let rem = to_read - written;
                    self.read_exact_checked(
                        inline_base + inline_off,
                        &mut out[written..written + rem],
                    )?;
                }
            }
            other => {
                return Err(format!("unsupported EROFS layout {other}"));
            }
        }

        Ok(out)
    }

    /// Read the complete byte payload of `inode`.
    pub fn read_file_bytes(&self, inode: &ErofsInode) -> Result<Vec<u8>, String> {
        let len = usize::try_from(inode.size).map_err(|_| {
            format!(
                "EROFS inode {} size {} exceeds usize",
                inode.nid, inode.size
            )
        })?;
        self.read_file_range(inode, 0, len)
    }

    /// List all entries of directory `inode` (excluding `.` and `..`).
    pub fn read_dir(&self, inode: &ErofsInode) -> Result<Vec<ErofsDirEntry>, String> {
        if !inode.is_dir() {
            return Err(format!("EROFS nid {} is not a directory", inode.nid));
        }
        let bs = self.block_size;
        let raw = self.read_file_bytes(inode)?;
        let mut out = Vec::new();
        for block in raw.chunks(bs) {
            parse_dir_block(block, &mut out)?;
        }
        Ok(out)
    }

    /// Look up a direct child `name` inside directory `dir_inode`.
    pub fn lookup_child(&self, dir_inode: &ErofsInode, name: &[u8]) -> Result<Option<u64>, String> {
        if !dir_inode.is_dir() {
            return Err(format!("EROFS nid {} is not a directory", dir_inode.nid));
        }
        let entries = self.read_dir(dir_inode)?;
        // EROFS directory entries are sorted in ascending byte order.
        let found = entries
            .binary_search_by(|e| e.name.as_slice().cmp(name))
            .ok()
            .map(|idx| entries[idx].nid);
        Ok(found)
    }

    /// `O(depth)` path lookup from the EROFS root directory without following a final symlink.
    pub fn lookup_path(&self, path: &str) -> Result<Option<ErofsInode>, String> {
        let mut cur = self.read_inode(self.root_nid)?;
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            if comp == "." {
                continue;
            }
            if !cur.is_dir() {
                return Ok(None);
            }
            let Some(child_nid) = self.lookup_child(&cur, comp.as_bytes())? else {
                return Ok(None);
            };
            cur = self.read_inode(child_nid)?;
        }
        Ok(Some(cur))
    }
}

fn parse_dir_block(block: &[u8], out: &mut Vec<ErofsDirEntry>) -> Result<(), String> {
    if block.len() < EROFS_DIRENT_SIZE {
        return Ok(());
    }
    let first_nameoff = usize::from(le_u16(block, 8));
    if first_nameoff < EROFS_DIRENT_SIZE
        || first_nameoff > block.len()
        || !first_nameoff.is_multiple_of(EROFS_DIRENT_SIZE)
    {
        return Err(format!(
            "invalid EROFS directory block first nameoff {first_nameoff} (block len {})",
            block.len()
        ));
    }
    let count = first_nameoff / EROFS_DIRENT_SIZE;
    for i in 0..count {
        let off = i * EROFS_DIRENT_SIZE;
        let nid = le_u64(block, off);
        let name_start = usize::from(le_u16(block, off + 8));
        let file_type = block[off + 10];
        let name_end = if i + 1 < count {
            usize::from(le_u16(block, (i + 1) * EROFS_DIRENT_SIZE + 8))
        } else {
            block.len()
        };
        if name_start > name_end || name_end > block.len() {
            return Err(format!(
                "invalid EROFS dirent name range {name_start}..{name_end} (block len {})",
                block.len()
            ));
        }
        let raw_name = &block[name_start..name_end];
        let trimmed = match raw_name.iter().position(|&b| b == 0) {
            Some(pos) => &raw_name[..pos],
            None => raw_name,
        };
        if trimmed == b"." || trimmed == b".." {
            continue;
        }
        out.push(ErofsDirEntry {
            nid,
            file_type,
            name: trimmed.to_vec(),
        });
    }
    Ok(())
}

#[cfg(test)]
#[path = "erofs_reader_test.rs"]
mod tests;
