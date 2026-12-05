//! Pure safe Rust read-only ext4 reader with JBD2 journal overlay.
//!
//! Used by Vivid to inspect overlayfs upper disks (`/upper`) directly on the host
//! without mounting, without invoking external tools (`debugfs`), and without
//! mutating the disk image.

pub mod journal;

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

const EXT4_SUPER_OFFSET: u64 = 1024;
const EXT4_SUPER_MAGIC: u16 = 0xEF53;
const MAX_DIR_DEPTH: usize = 256;

const EXT4_ROOT_INO: u32 = 2;
const EXT4_JOURNAL_INO: u32 = 8;

const EXT4_FEATURE_COMPAT_HAS_JOURNAL: u32 = 0x0004;
const EXT4_FEATURE_INCOMPAT_64BIT: u32 = 0x0080;

pub const EXT4_EXTENTS_FL: u32 = 0x0008_0000;
const EXT4_EXT_MAGIC: u16 = 0xF30A;
const EXT4_MAX_EXTENT_DEPTH: u16 = 5;
const EXT4_INIT_MAX_LEN: u16 = 32768;

const EXT4_XATTR_MAGIC: u32 = 0xEA02_0000;
const EXT4_FT_DIR_CSUM: u8 = 0xDE;

pub const S_IFMT: u32 = 0o170000;
pub const S_IFIFO: u32 = 0o010000;
pub const S_IFCHR: u32 = 0o020000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFBLK: u32 = 0o060000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFLNK: u32 = 0o120000;
pub const S_IFSOCK: u32 = 0o140000;

fn le_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn le_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

/// Decoded ext4 inode metadata and raw block/inline-xattr fields.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Ext4Inode {
    pub ino: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub links_count: u16,
    pub flags: u32,
    pub blocks_512: u64,
    pub file_acl: u64,
    pub i_block: [u8; 60],
    pub inline_xattr_area: Vec<u8>,
}

impl Ext4Inode {
    pub const fn file_type(&self) -> u32 {
        self.mode & S_IFMT
    }

    pub const fn perm_mode(&self) -> u32 {
        self.mode & 0o7777
    }

    pub const fn is_regular(&self) -> bool {
        self.file_type() == S_IFREG
    }

    pub const fn is_dir(&self) -> bool {
        self.file_type() == S_IFDIR
    }

    pub const fn is_symlink(&self) -> bool {
        self.file_type() == S_IFLNK
    }

    pub const fn is_char_dev(&self) -> bool {
        self.file_type() == S_IFCHR
    }

    pub const fn is_block_dev(&self) -> bool {
        self.file_type() == S_IFBLK
    }

    pub const fn is_fifo(&self) -> bool {
        self.file_type() == S_IFIFO
    }

    pub const fn is_socket(&self) -> bool {
        self.file_type() == S_IFSOCK
    }

    /// Decode `(major, minor)` for char/block device nodes (handles both old
    /// `i_block[0..4]` and new `i_block[4..8]` ext4 encodings).
    pub fn rdev(&self) -> (u32, u32) {
        let old = le_u32(&self.i_block, 0);
        if old != 0 {
            let major = (old >> 8) & 0xff;
            let minor = old & 0xff;
            return (major, minor);
        }
        let new = le_u32(&self.i_block, 4);
        if new != 0 {
            let major = (new >> 8) & 0xfff;
            let minor = (new & 0xff) | ((new >> 12) & 0xfff00);
            return (major, minor);
        }
        (0, 0)
    }
}

/// One directory entry returned by [`Ext4Reader::read_dir`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Ext4DirEntry {
    pub ino: u32,
    pub file_type: u8,
    pub name: Vec<u8>,
}

/// Extended attribute `(name, value)` pair decoded from an ext4 inode.
pub type Ext4Xattr = (Vec<u8>, Vec<u8>);

/// One entry discovered while walking `/upper` on an overlayfs upper disk.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpperEntry {
    /// Guest-root-relative path (e.g. `"/etc/foo"`).
    pub path: String,
    pub inode: Ext4Inode,
    pub xattrs: Vec<Ext4Xattr>,
    pub is_whiteout: bool,
    pub is_opaque: bool,
}

/// Returns `true` if `inode` is an overlayfs whiteout (`S_IFCHR` with `rdev == (0, 0)`).
pub fn is_overlay_whiteout(inode: &Ext4Inode) -> bool {
    inode.is_char_dev() && inode.rdev() == (0, 0)
}

/// Returns `true` if `xattrs` contains `trusted.overlay.opaque == b"y"`.
pub fn is_overlay_opaque(xattrs: &[Ext4Xattr]) -> bool {
    xattrs
        .iter()
        .any(|(name, val)| name == b"trusted.overlay.opaque" && val == b"y")
}

/// Returns `true` if `name` is an internal overlayfs xattr (`trusted.overlay.*`).
pub fn is_overlay_internal_xattr(name: &[u8]) -> bool {
    name.starts_with(b"trusted.overlay.")
}

#[derive(Clone, Copy, Debug)]
struct Ext4Superblock {
    inodes_count: u32,
    blocks_count: u64,
    first_data_block: u32,
    block_size: usize,
    blocks_per_group: u32,
    inodes_per_group: u32,
    inode_size: usize,
    desc_size: usize,
    feature_compat: u32,
    feature_incompat: u32,
}

#[derive(Clone, Copy, Debug)]
struct LeafExtent {
    logical: u32,
    physical: u64,
    len: u32,
    unwritten: bool,
}

/// Read-only ext4 disk image reader with optional JBD2 journal overlay.
#[derive(Debug)]
pub struct Ext4Reader {
    file: File,
    file_len: u64,
    sb: Ext4Superblock,
    inode_tables: Vec<u64>,
    journal_overlay: HashMap<u64, Vec<u8>>,
}

impl Ext4Reader {
    /// Open an ext4 disk image at `path` read-only and load any committed JBD2 journal overlay.
    pub fn open(path: &Path) -> Result<Self, String> {
        let file =
            File::open(path).map_err(|e| format!("open ext4 image {}: {e}", path.display()))?;
        Self::from_file(file)
    }

    /// Construct an [`Ext4Reader`] from an already-opened read-only [`File`].
    pub fn from_file(file: File) -> Result<Self, String> {
        let file_len = file
            .metadata()
            .map_err(|e| format!("stat ext4 image: {e}"))?
            .len();
        if file_len < EXT4_SUPER_OFFSET + 1024 {
            return Err(format!("ext4 image too small ({file_len} bytes)"));
        }

        let mut sb_buf = [0u8; 1024];
        file.read_exact_at(&mut sb_buf, EXT4_SUPER_OFFSET)
            .map_err(|e| format!("read ext4 superblock: {e}"))?;

        let sb = parse_superblock(&sb_buf)?;
        let mut reader = Self {
            file,
            file_len,
            sb,
            inode_tables: Vec::new(),
            journal_overlay: HashMap::new(),
        };

        reader.inode_tables = reader.load_group_inode_tables()?;

        if (reader.sb.feature_compat & EXT4_FEATURE_COMPAT_HAS_JOURNAL) != 0 {
            reader.load_journal()?;
        }

        Ok(reader)
    }

    /// Filesystem block size in bytes.
    pub const fn block_size(&self) -> usize {
        self.sb.block_size
    }

    /// Number of filesystem blocks currently overlaid from committed JBD2 journal transactions.
    pub fn journal_overlay_len(&self) -> usize {
        self.journal_overlay.len()
    }

    fn load_group_inode_tables(&self) -> Result<Vec<u64>, String> {
        let total_file_blocks = self.file_len / self.sb.block_size as u64;
        let groups = self
            .sb
            .blocks_count
            .saturating_sub(u64::from(self.sb.first_data_block))
            .div_ceil(u64::from(self.sb.blocks_per_group))
            .max(1);
        let gdt_start_block = u64::from(self.sb.first_data_block) + 1;
        let gdt_bytes = usize::try_from(groups)
            .map_err(|_| "ext4 group count overflow".to_string())?
            .checked_mul(self.sb.desc_size)
            .ok_or_else(|| "ext4 GDT size overflow".to_string())?;
        let gdt_blocks = gdt_bytes.div_ceil(self.sb.block_size);
        let gdt_end = gdt_start_block
            .checked_add(gdt_blocks as u64)
            .ok_or_else(|| "ext4 GDT block range overflow".to_string())?;
        if gdt_end > total_file_blocks {
            return Err(format!(
                "ext4 GDT range {gdt_start_block}..{gdt_end} exceeds image blocks ({total_file_blocks})"
            ));
        }

        let mut gdt = Vec::with_capacity(gdt_blocks * self.sb.block_size);
        for i in 0..gdt_blocks {
            let blk = self.read_block(gdt_start_block + i as u64)?;
            gdt.extend_from_slice(&blk);
        }

        let is_64bit = (self.sb.feature_incompat & EXT4_FEATURE_INCOMPAT_64BIT) != 0
            && self.sb.desc_size >= 64;
        let mut tables = Vec::with_capacity(groups as usize);
        for g in 0..(groups as usize) {
            let off = g * self.sb.desc_size;
            let lo = u64::from(le_u32(&gdt, off + 8));
            let hi = if is_64bit {
                u64::from(le_u32(&gdt, off + 40))
            } else {
                0
            };
            tables.push((hi << 32) | lo);
        }
        Ok(tables)
    }

    fn load_journal(&mut self) -> Result<(), String> {
        let j_inode = match self.read_inode(EXT4_JOURNAL_INO) {
            Ok(ino) => ino,
            Err(_) => return Ok(()),
        };
        if j_inode.size < self.sb.block_size as u64 {
            return Ok(());
        }
        let j_blocks = self.resolve_all_block_map(&j_inode)?;
        let overlay = journal::load_journal_overlay(|jblk| {
            let Some(&phys) = j_blocks.get(&jblk) else {
                return Ok(vec![0u8; self.sb.block_size]);
            };
            match phys {
                Some(p) => self.read_raw_block(p),
                None => Ok(vec![0u8; self.sb.block_size]),
            }
        })?;
        if !overlay.is_empty() {
            self.journal_overlay = overlay;
            // Re-read GDT in case the journal updated group descriptors.
            self.inode_tables = self.load_group_inode_tables()?;
        }
        Ok(())
    }

    fn read_raw_block(&self, block: u64) -> Result<Vec<u8>, String> {
        let bs = self.sb.block_size;
        let offset = block
            .checked_mul(bs as u64)
            .ok_or_else(|| format!("block offset overflow for block {block}"))?;
        if offset + bs as u64 > self.file_len {
            return Err(format!(
                "block {block} (offset {offset}..{}) exceeds image length {}",
                offset + bs as u64,
                self.file_len
            ));
        }
        let mut buf = vec![0u8; bs];
        self.file
            .read_exact_at(&mut buf, offset)
            .map_err(|e| format!("read ext4 block {block}: {e}"))?;
        Ok(buf)
    }

    /// Read one filesystem block, consulting the JBD2 journal overlay first.
    pub fn read_block(&self, block: u64) -> Result<Vec<u8>, String> {
        if let Some(overlaid) = self.journal_overlay.get(&block) {
            return Ok(overlaid.clone());
        }
        self.read_raw_block(block)
    }

    /// Read and decode inode `ino` (1-based).
    pub fn read_inode(&self, ino: u32) -> Result<Ext4Inode, String> {
        if ino == 0 || ino > self.sb.inodes_count {
            return Err(format!(
                "ext4 inode {ino} out of range (1..={})",
                self.sb.inodes_count
            ));
        }
        let group = ((ino - 1) / self.sb.inodes_per_group) as usize;
        let index = ((ino - 1) % self.sb.inodes_per_group) as u64;
        let table_block = *self
            .inode_tables
            .get(group)
            .ok_or_else(|| format!("ext4 group {group} missing for inode {ino}"))?;

        let byte_in_table = index * self.sb.inode_size as u64;
        let bs = self.sb.block_size as u64;
        let block_num = table_block + byte_in_table / bs;
        let off_in_block = (byte_in_table % bs) as usize;

        let mut raw = vec![0u8; self.sb.inode_size];
        if off_in_block + self.sb.inode_size <= self.sb.block_size {
            let blk = self.read_block(block_num)?;
            raw.copy_from_slice(&blk[off_in_block..off_in_block + self.sb.inode_size]);
        } else {
            let blk1 = self.read_block(block_num)?;
            let blk2 = self.read_block(block_num + 1)?;
            let first = self.sb.block_size - off_in_block;
            raw[..first].copy_from_slice(&blk1[off_in_block..]);
            raw[first..].copy_from_slice(&blk2[..self.sb.inode_size - first]);
        }

        parse_inode(ino, &raw)
    }

    /// Collect all leaf extents for an extent-mapped inode.
    fn collect_extents(&self, inode: &Ext4Inode) -> Result<Vec<LeafExtent>, String> {
        let mut out = Vec::new();
        self.walk_extent_node(&inode.i_block, None, &mut out)?;
        Ok(out)
    }

    fn walk_extent_node(
        &self,
        node: &[u8],
        expected_depth: Option<u16>,
        out: &mut Vec<LeafExtent>,
    ) -> Result<(), String> {
        if node.len() < 12 {
            return Err("ext4 extent header truncated".into());
        }
        let magic = le_u16(node, 0);
        if magic != EXT4_EXT_MAGIC {
            return Err(format!("invalid ext4 extent magic {magic:#06x}"));
        }
        let entries = le_u16(node, 2) as usize;
        let max_entries = le_u16(node, 4) as usize;
        let depth = le_u16(node, 6);
        if depth > EXT4_MAX_EXTENT_DEPTH {
            return Err(format!("ext4 extent depth {depth} exceeds max"));
        }
        if let Some(exp) = expected_depth
            && depth != exp
        {
            return Err(format!(
                "ext4 extent depth mismatch: expected {exp}, got {depth}"
            ));
        }
        if entries > max_entries || 12 + entries * 12 > node.len() {
            return Err(format!(
                "ext4 extent entries {entries} exceeds node capacity (max={max_entries}, len={})",
                node.len()
            ));
        }

        if depth == 0 {
            for i in 0..entries {
                let off = 12 + i * 12;
                let logical = le_u32(node, off);
                let raw_len = le_u16(node, off + 4);
                let (len, unwritten) = if raw_len > EXT4_INIT_MAX_LEN {
                    (u32::from(raw_len - EXT4_INIT_MAX_LEN), true)
                } else {
                    (u32::from(raw_len), false)
                };
                let hi = u64::from(le_u16(node, off + 6));
                let lo = u64::from(le_u32(node, off + 8));
                out.push(LeafExtent {
                    logical,
                    physical: (hi << 32) | lo,
                    len,
                    unwritten,
                });
            }
        } else {
            for i in 0..entries {
                let off = 12 + i * 12;
                let lo = u64::from(le_u32(node, off + 4));
                let hi = u64::from(le_u16(node, off + 8));
                let child_blk = (hi << 32) | lo;
                let child_data = self.read_block(child_blk)?;
                self.walk_extent_node(&child_data, Some(depth - 1), out)?;
            }
        }
        Ok(())
    }

    /// Resolve a logical block number to `Option<u64>` physical block (`None` = sparse/unwritten hole).
    fn resolve_legacy_block(&self, inode: &Ext4Inode, lblock: u32) -> Result<Option<u64>, String> {
        let ptrs_per_block = (self.sb.block_size / 4) as u64;
        let lb = u64::from(lblock);
        if lb < 12 {
            let p = le_u32(&inode.i_block, (lb as usize) * 4);
            return Ok((p != 0).then_some(u64::from(p)));
        }
        let lb = lb - 12;
        if lb < ptrs_per_block {
            let ind = le_u32(&inode.i_block, 12 * 4);
            if ind == 0 {
                return Ok(None);
            }
            let blk = self.read_block(u64::from(ind))?;
            let p = le_u32(&blk, (lb as usize) * 4);
            return Ok((p != 0).then_some(u64::from(p)));
        }
        let lb = lb - ptrs_per_block;
        let dbl_cap = ptrs_per_block * ptrs_per_block;
        if lb < dbl_cap {
            let dind = le_u32(&inode.i_block, 13 * 4);
            if dind == 0 {
                return Ok(None);
            }
            let b1 = self.read_block(u64::from(dind))?;
            let p1 = le_u32(&b1, ((lb / ptrs_per_block) as usize) * 4);
            if p1 == 0 {
                return Ok(None);
            }
            let b2 = self.read_block(u64::from(p1))?;
            let p2 = le_u32(&b2, ((lb % ptrs_per_block) as usize) * 4);
            return Ok((p2 != 0).then_some(u64::from(p2)));
        }
        let lb = lb - dbl_cap;
        if lb / dbl_cap >= ptrs_per_block {
            return Err(format!(
                "ext4 legacy logical block {lblock} exceeds triple-indirect capacity"
            ));
        }
        let tind = le_u32(&inode.i_block, 14 * 4);
        if tind == 0 {
            return Ok(None);
        }
        let b1 = self.read_block(u64::from(tind))?;
        let p1 = le_u32(&b1, ((lb / dbl_cap) as usize) * 4);
        if p1 == 0 {
            return Ok(None);
        }
        let rem = lb % dbl_cap;
        let b2 = self.read_block(u64::from(p1))?;
        let p2 = le_u32(&b2, ((rem / ptrs_per_block) as usize) * 4);
        if p2 == 0 {
            return Ok(None);
        }
        let b3 = self.read_block(u64::from(p2))?;
        let p3 = le_u32(&b3, ((rem % ptrs_per_block) as usize) * 4);
        Ok((p3 != 0).then_some(u64::from(p3)))
    }

    fn resolve_all_block_map(
        &self,
        inode: &Ext4Inode,
    ) -> Result<HashMap<u32, Option<u64>>, String> {
        let total_file_blocks = self.file_len / self.sb.block_size as u64;
        let mut map = HashMap::new();
        if (inode.flags & EXT4_EXTENTS_FL) != 0 {
            for ext in self.collect_extents(inode)? {
                for i in 0..ext.len {
                    let logical = ext
                        .logical
                        .checked_add(i)
                        .ok_or_else(|| "ext4 extent logical block overflow".to_string())?;
                    let phys = if ext.unwritten {
                        None
                    } else {
                        Some(
                            ext.physical
                                .checked_add(u64::from(i))
                                .ok_or_else(|| "ext4 extent physical block overflow".to_string())?,
                        )
                    };
                    map.insert(logical, phys);
                }
            }
        } else {
            let nblocks_u64 = inode.size.div_ceil(self.sb.block_size as u64);
            if nblocks_u64 > total_file_blocks {
                return Err(format!(
                    "ext4 legacy inode {} block count ({nblocks_u64}) exceeds image blocks ({total_file_blocks})",
                    inode.ino
                ));
            }
            let nblocks = u32::try_from(nblocks_u64)
                .map_err(|_| "ext4 legacy inode block count overflow".to_string())?;
            for lb in 0..nblocks {
                if let Some(p) = self.resolve_legacy_block(inode, lb)? {
                    map.insert(lb, Some(p));
                }
            }
        }
        Ok(map)
    }

    /// Read a byte range `[offset..offset+len)` from a regular file (or block-backed inode),
    /// clamping at `inode.size` and zero-filling sparse holes and unwritten extents.
    pub fn read_file_range(
        &self,
        inode: &Ext4Inode,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, String> {
        if offset >= inode.size || len == 0 {
            return Ok(Vec::new());
        }
        let to_read = (inode.size - offset).min(len as u64) as usize;
        let mut out = vec![0u8; to_read];
        let bs = self.sb.block_size as u64;

        let extents = if (inode.flags & EXT4_EXTENTS_FL) != 0 {
            Some(self.collect_extents(inode)?)
        } else {
            None
        };

        let mut pos = 0usize;
        while pos < to_read {
            let cur_off = offset + pos as u64;
            let lblock = (cur_off / bs) as u32;
            let in_block = (cur_off % bs) as usize;
            let chunk = (self.sb.block_size - in_block).min(to_read - pos);

            let phys = match &extents {
                Some(exts) => find_extent_physical(exts, lblock),
                None => self.resolve_legacy_block(inode, lblock)?,
            };

            if let Some(pblock) = phys {
                let blk = self.read_block(pblock)?;
                out[pos..pos + chunk].copy_from_slice(&blk[in_block..in_block + chunk]);
            }
            pos += chunk;
        }
        Ok(out)
    }

    /// Read the complete bytes of a regular file inode.
    pub fn read_file_bytes(&self, inode: &Ext4Inode) -> Result<Vec<u8>, String> {
        let len = usize::try_from(inode.size)
            .map_err(|_| format!("inode {} size {} exceeds usize", inode.ino, inode.size))?;
        self.read_file_range(inode, 0, len)
    }

    /// Read the target bytes of a symbolic link inode (fast inline or block-backed).
    pub fn read_symlink(&self, inode: &Ext4Inode) -> Result<Vec<u8>, String> {
        if !inode.is_symlink() {
            return Err(format!("inode {} is not a symlink", inode.ino));
        }
        let acl_sectors = if inode.file_acl != 0 {
            (self.sb.block_size / 512) as u64
        } else {
            0
        };
        let data_sectors = inode.blocks_512.saturating_sub(acl_sectors);
        if inode.size <= 60 && (inode.flags & EXT4_EXTENTS_FL) == 0 && data_sectors == 0 {
            return Ok(inode.i_block[..inode.size as usize].to_vec());
        }
        self.read_file_bytes(inode)
    }

    /// Read all extended attributes (inline + external xattr block) for `inode`.
    pub fn read_xattrs(&self, inode: &Ext4Inode) -> Result<Vec<Ext4Xattr>, String> {
        let mut out = Vec::new();
        if inode.inline_xattr_area.len() >= 4
            && le_u32(&inode.inline_xattr_area, 0) == EXT4_XATTR_MAGIC
        {
            self.parse_xattr_area(&inode.inline_xattr_area, 4, 4, &mut out)?;
        }
        if inode.file_acl != 0 {
            let blk = self.read_block(inode.file_acl)?;
            if blk.len() >= 32 && le_u32(&blk, 0) == EXT4_XATTR_MAGIC {
                self.parse_xattr_area(&blk, 32, 0, &mut out)?;
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    fn parse_xattr_area(
        &self,
        buf: &[u8],
        entries_start: usize,
        value_base: usize,
        out: &mut Vec<Ext4Xattr>,
    ) -> Result<(), String> {
        let mut off = entries_start;
        while off + 4 <= buf.len() {
            if le_u32(buf, off) == 0 {
                break;
            }
            if off + 16 > buf.len() {
                break;
            }
            let name_len = buf[off] as usize;
            let name_index = buf[off + 1];
            let value_offs = le_u16(buf, off + 2) as usize;
            let value_inum = le_u32(buf, off + 4);
            let value_size = le_u32(buf, off + 8) as usize;

            if off + 16 + name_len > buf.len() {
                return Err("ext4 xattr entry name extends past buffer".into());
            }
            let suffix = &buf[off + 16..off + 16 + name_len];
            let full_name = decode_xattr_name(name_index, suffix);

            let value = if value_inum != 0 {
                let ea_inode = self.read_inode(value_inum)?;
                self.read_file_range(&ea_inode, 0, value_size)?
            } else {
                let vstart = value_base + value_offs;
                let vend = vstart.saturating_add(value_size);
                if vend > buf.len() {
                    return Err("ext4 xattr value extends past buffer".into());
                }
                buf[vstart..vend].to_vec()
            };

            out.push((full_name, value));
            off += (16 + name_len).next_multiple_of(4);
        }
        Ok(())
    }

    /// Iterate all entries in directory `inode` (both linear and HTree directories),
    /// skipping `inode == 0`, `.`, `..`, and the `0xDE` checksum tail.
    pub fn read_dir(&self, inode: &Ext4Inode) -> Result<Vec<Ext4DirEntry>, String> {
        if !inode.is_dir() {
            return Err(format!("inode {} is not a directory", inode.ino));
        }
        let bs = self.sb.block_size;
        let num_blocks = inode.size.div_ceil(bs as u64) as u32;
        let extents = if (inode.flags & EXT4_EXTENTS_FL) != 0 {
            Some(self.collect_extents(inode)?)
        } else {
            None
        };

        let mut entries = Vec::new();
        for lb in 0..num_blocks {
            let phys = match &extents {
                Some(exts) => find_extent_physical(exts, lb),
                None => self.resolve_legacy_block(inode, lb)?,
            };
            let Some(pblock) = phys else {
                continue;
            };
            let blk = self.read_block(pblock)?;
            let mut off = 0usize;
            while off + 8 <= blk.len() {
                let child_ino = le_u32(&blk, off);
                let rec_len = le_u16(&blk, off + 4) as usize;
                let name_len = blk[off + 6] as usize;
                let file_type = blk[off + 7];

                if rec_len < 8 || off + rec_len > blk.len() {
                    break;
                }
                if child_ino != 0
                    && file_type != EXT4_FT_DIR_CSUM
                    && off + 8 + name_len <= blk.len()
                {
                    let name = &blk[off + 8..off + 8 + name_len];
                    if name != b"." && name != b".." {
                        entries.push(Ext4DirEntry {
                            ino: child_ino,
                            file_type,
                            name: name.to_vec(),
                        });
                    }
                }
                off += rec_len;
            }
        }
        Ok(entries)
    }

    /// Resolve a path (e.g. `"/upper/etc/hosts"`) from the ext4 root directory without following symlinks.
    pub fn lookup_path(&self, path: &str) -> Result<Option<u32>, String> {
        let mut cur_ino = EXT4_ROOT_INO;
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            if comp == "." {
                continue;
            }
            let inode = self.read_inode(cur_ino)?;
            if !inode.is_dir() {
                return Ok(None);
            }
            let entries = self.read_dir(&inode)?;
            let Some(found) = entries.into_iter().find(|e| e.name == comp.as_bytes()) else {
                return Ok(None);
            };
            cur_ino = found.ino;
        }
        Ok(Some(cur_ino))
    }

    /// Walk `/upper` in deterministic depth-first order (strictly `O(dirty_inodes)`),
    /// skipping `/work` and `/lost+found`.
    pub fn walk_upper(&self) -> Result<Vec<UpperEntry>, String> {
        let Some(upper_ino) = self.lookup_path("/upper")? else {
            return Err("overlayfs upper directory /upper not found in ext4 image".into());
        };
        let upper_inode = self.read_inode(upper_ino)?;
        if !upper_inode.is_dir() {
            return Err("/upper is not a directory".into());
        }

        let mut results = Vec::new();
        let mut ancestors = HashSet::new();
        ancestors.insert(upper_inode.ino);
        self.walk_dir_recursive(&upper_inode, "", 0, &mut ancestors, &mut results)?;
        Ok(results)
    }

    fn walk_dir_recursive(
        &self,
        dir_inode: &Ext4Inode,
        prefix: &str,
        depth: usize,
        ancestors: &mut HashSet<u32>,
        out: &mut Vec<UpperEntry>,
    ) -> Result<(), String> {
        if depth >= MAX_DIR_DEPTH {
            return Err(format!(
                "ext4 directory depth exceeds limit ({MAX_DIR_DEPTH}) at {prefix}"
            ));
        }
        let mut entries = self.read_dir(dir_inode)?;
        entries.sort_by(|a, b| a.name.cmp(&b.name));

        for entry in entries {
            let name_str = String::from_utf8_lossy(&entry.name);
            let child_path = format!("{prefix}/{name_str}");
            let inode = self.read_inode(entry.ino)?;
            let xattrs = self.read_xattrs(&inode)?;
            let is_whiteout = is_overlay_whiteout(&inode);
            let is_opaque = inode.is_dir() && is_overlay_opaque(&xattrs);
            let is_dir = inode.is_dir();

            let dir_for_recurse = if is_dir { Some(inode.clone()) } else { None };
            out.push(UpperEntry {
                path: child_path.clone(),
                inode,
                xattrs,
                is_whiteout,
                is_opaque,
            });
            if let Some(sub) = dir_for_recurse {
                if !ancestors.insert(sub.ino) {
                    return Err(format!(
                        "ext4 directory cycle detected at {child_path} (inode {})",
                        sub.ino
                    ));
                }
                let res = self.walk_dir_recursive(&sub, &child_path, depth + 1, ancestors, out);
                ancestors.remove(&sub.ino);
                res?;
            }
        }
        Ok(())
    }
}

fn find_extent_physical(extents: &[LeafExtent], lblock: u32) -> Option<u64> {
    let idx = extents.partition_point(|e| e.logical.saturating_add(e.len) <= lblock);
    let ext = extents.get(idx)?;
    if lblock < ext.logical || lblock >= ext.logical.saturating_add(ext.len) || ext.unwritten {
        return None;
    }
    Some(ext.physical + u64::from(lblock - ext.logical))
}

fn parse_superblock(buf: &[u8; 1024]) -> Result<Ext4Superblock, String> {
    let magic = le_u16(buf, 0x38);
    if magic != EXT4_SUPER_MAGIC {
        return Err(format!(
            "invalid ext4 superblock magic {magic:#06x} (expected {EXT4_SUPER_MAGIC:#06x})"
        ));
    }
    let inodes_count = le_u32(buf, 0x00);
    let blocks_lo = u64::from(le_u32(buf, 0x04));
    let first_data_block = le_u32(buf, 0x14);
    let log_block_size = le_u32(buf, 0x18);
    if log_block_size > 6 {
        return Err(format!(
            "unsupported ext4 s_log_block_size {log_block_size}"
        ));
    }
    let block_size = 1024usize << log_block_size;
    let blocks_per_group = le_u32(buf, 0x20);
    let inodes_per_group = le_u32(buf, 0x28);
    if blocks_per_group == 0 || inodes_per_group == 0 {
        return Err("invalid ext4 superblock: zero blocks_per_group or inodes_per_group".into());
    }
    let rev_level = le_u32(buf, 0x4C);
    let inode_size = if rev_level == 0 {
        128
    } else {
        usize::from(le_u16(buf, 0x58)).max(128)
    };
    if inode_size > block_size {
        return Err(format!(
            "invalid ext4 superblock: inode_size ({inode_size}) exceeds block_size ({block_size})"
        ));
    }
    let feature_compat = le_u32(buf, 0x5C);
    let feature_incompat = le_u32(buf, 0x60);
    let is_64bit = (feature_incompat & EXT4_FEATURE_INCOMPAT_64BIT) != 0;
    let desc_size = if is_64bit {
        usize::from(le_u16(buf, 0xFE)).max(32)
    } else {
        32
    };
    if desc_size > block_size {
        return Err(format!(
            "invalid ext4 superblock: desc_size ({desc_size}) exceeds block_size ({block_size})"
        ));
    }
    let blocks_hi = if is_64bit {
        u64::from(le_u32(buf, 0x150))
    } else {
        0
    };
    let blocks_count = (blocks_hi << 32) | blocks_lo;
    if blocks_count == 0 {
        return Err("invalid ext4 superblock: zero blocks_count".into());
    }

    Ok(Ext4Superblock {
        inodes_count,
        blocks_count,
        first_data_block,
        block_size,
        blocks_per_group,
        inodes_per_group,
        inode_size,
        desc_size,
        feature_compat,
        feature_incompat,
    })
}

fn parse_inode(ino: u32, raw: &[u8]) -> Result<Ext4Inode, String> {
    if raw.len() < 128 {
        return Err(format!("ext4 inode {ino} buffer too small ({})", raw.len()));
    }
    let mode = u32::from(le_u16(raw, 0x00));
    let uid_lo = u32::from(le_u16(raw, 0x02));
    let size_lo = u64::from(le_u32(raw, 0x04));
    let mtime_lo = le_u32(raw, 0x10);
    let gid_lo = u32::from(le_u16(raw, 0x18));
    let links_count = le_u16(raw, 0x1A);
    let blocks_lo = u64::from(le_u32(raw, 0x1C));
    let flags = le_u32(raw, 0x20);

    let mut i_block = [0u8; 60];
    i_block.copy_from_slice(&raw[0x28..0x64]);

    let file_acl_lo = u64::from(le_u32(raw, 0x68));
    let size_hi = u64::from(le_u32(raw, 0x6C));
    let blocks_hi = u64::from(le_u16(raw, 0x74));
    let file_acl_hi = u64::from(le_u16(raw, 0x76));
    let uid_hi = u32::from(le_u16(raw, 0x78));
    let gid_hi = u32::from(le_u16(raw, 0x7A));

    let size = if (mode & S_IFMT) == S_IFREG {
        (size_hi << 32) | size_lo
    } else {
        size_lo
    };

    let (mtime_sec, mtime_nsec, inline_xattr_area) = if raw.len() > 128 {
        let extra_isize = usize::from(le_u16(raw, 0x80));
        let (sec, nsec) = if extra_isize >= 16 && raw.len() >= 0x90 {
            decode_ext4_time(mtime_lo, le_u32(raw, 0x8C))
        } else {
            (i64::from(mtime_lo as i32), 0)
        };
        let xattr_start = 128 + extra_isize;
        let area = if xattr_start < raw.len() {
            raw[xattr_start..].to_vec()
        } else {
            Vec::new()
        };
        (sec, nsec, area)
    } else {
        (i64::from(mtime_lo as i32), 0, Vec::new())
    };

    Ok(Ext4Inode {
        ino,
        mode,
        uid: (uid_hi << 16) | uid_lo,
        gid: (gid_hi << 16) | gid_lo,
        size,
        mtime_sec,
        mtime_nsec,
        links_count,
        flags,
        blocks_512: (blocks_hi << 32) | blocks_lo,
        file_acl: (file_acl_hi << 32) | file_acl_lo,
        i_block,
        inline_xattr_area,
    })
}

fn decode_ext4_time(lo: u32, extra: u32) -> (i64, u32) {
    let epoch = i64::from(extra & 0x3);
    let sec = i64::from(lo as i32) + (epoch << 32);
    let nsec = (extra >> 2).min(999_999_999);
    (sec, nsec)
}

fn decode_xattr_name(index: u8, suffix: &[u8]) -> Vec<u8> {
    let prefix: &[u8] = match index {
        1 => b"user.",
        2 => b"system.posix_acl_access",
        3 => b"system.posix_acl_default",
        4 => b"trusted.",
        6 => b"security.",
        7 => b"system.",
        _ => b"",
    };
    let mut out = Vec::with_capacity(prefix.len() + suffix.len());
    out.extend_from_slice(prefix);
    out.extend_from_slice(suffix);
    out
}

#[cfg(test)]
#[path = "ext4_reader_test.rs"]
mod tests;
