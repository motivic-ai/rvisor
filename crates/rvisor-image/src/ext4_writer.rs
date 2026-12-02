//! Writes the ext4 file system of a Vivid root disk itself: one pass over the image's data, no
//! staging directory and no external tool.
//!
//! Layout, front to back: superblock and group descriptors; every group's bitmaps and inode
//! table (`flex_bg`); the journal; directory, attribute and long-symlink blocks; file data in
//! inode order. A directory's entries get neighbouring inode numbers. An all-zero 4 KiB block of
//! a file is a hole. The features are the tool-built disk's without `resize_inode`.
//!
//! Directories of more than one block are hash trees (half-MD4, unsigned, seeded) with full
//! leaves. An inode's extended attributes must fit its in-inode space plus one block.

use std::borrow::Cow;
use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};

use rvisor_blob::BlobStore;

use crate::error::ImageError;
use crate::format::{ImageIndex, ImageXattr, InodeKind};
use crate::vivid_disk::{DiskNode, MergedTree, NodePayload, encode_ext4_time, is_all_zero};

const BS: usize = 4096;
const BLOCK: u64 = BS as u64;
const GROUP_BLOCKS: u64 = 32768;
const INODE_SIZE: usize = 256;
const INODES_PER_BLOCK: u64 = BLOCK / INODE_SIZE as u64;
const DESC_SIZE: usize = 64;
/// Fixed fields of an inode past the first 128 bytes; attributes start after them.
const EXTRA_ISIZE: usize = 32;
const INODE_RATIO: u64 = 16384;
const ROOT_INO: u32 = 2;
const JOURNAL_INO: u32 = 8;
const LOST_FOUND_INO: u32 = 11;
const LOST_FOUND_BLOCKS: usize = 4;
const LINK_MAX: u32 = 65000;
/// The largest file an extent map of 4 KiB blocks describes: Linux refuses a longer one.
const MAX_FILE_BYTES: u64 = u32::MAX as u64 * BLOCK;
const EXTENT_MAX_LEN: u32 = 32768;
const EXTENTS_PER_BLOCK: usize = (BS - 12) / 12;
/// Where the checksum entry of a directory leaf starts.
const LEAF_END: usize = BS - 12;
const DX_ROOT_LIMIT: usize = (BS - 32) / 8 - 1;
const DX_NODE_LIMIT: usize = (BS - 8) / 8 - 1;
const EXTENTS_FL: u32 = 0x8_0000;
const INDEX_FL: u32 = 0x1000;
const XATTR_MAGIC: u32 = 0xEA02_0000;
const DISK_BUF: usize = 4 << 20;
const READ_BUF: usize = 256 << 10;

const COMPAT_HAS_JOURNAL: u32 = 0x4;
const COMPAT_EXT_ATTR: u32 = 0x8;
const COMPAT_DIR_INDEX: u32 = 0x20;
/// filetype, extents, 64bit, flex_bg
const INCOMPAT: u32 = 0x2 | 0x40 | 0x80 | 0x200;
/// sparse_super, large_file, huge_file, dir_nlink, extra_isize, metadata_csum
const RO_COMPAT: u32 = 0x1 | 0x2 | 0x8 | 0x20 | 0x40 | 0x400;

pub(crate) struct Ext4Params {
    pub size_bytes: u64,
    pub uuid: [u8; 16],
    pub hash_seed: [u8; 16],
    /// Every time the file system itself carries, and each inode's creation time.
    pub time: u32,
    /// Inodes to provide at least, whatever the size.
    pub min_inodes: u64,
}

pub(crate) struct Ext4Stats {
    pub xattrs: u64,
    pub special_inodes: u64,
}

fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

/// ext4's checksum step: CRC-32C with no inversion at either end.
fn csum(seed: u32, data: &[u8]) -> u32 {
    !crc32c::crc32c_append(!seed, data)
}

fn invalid(message: String) -> ImageError {
    ImageError::InvalidFormat(message)
}

// ---------------------------------------------------------------------------
// Geometry and block allocation
// ---------------------------------------------------------------------------

struct Geometry {
    blocks: u64,
    groups: u64,
    inodes_per_group: u64,
    gdt_blocks: u64,
    journal_blocks: u64,
}

impl Geometry {
    fn new(size_bytes: u64, min_inodes: u64) -> Result<Self, ImageError> {
        let mut blocks = size_bytes / BLOCK;
        if blocks > u64::from(u32::MAX) {
            return Err(invalid(format!(
                "{size_bytes} bytes is more than this writer lays out (16 TiB)"
            )));
        }
        let mut groups = blocks.div_ceil(GROUP_BLOCKS).max(1);
        let gdt_blocks = |groups: u64| (groups * DESC_SIZE as u64).div_ceil(BLOCK);
        // A last group too short to be worth its descriptor stays outside the file system.
        let tail = blocks % GROUP_BLOCKS;
        if groups > 1 && tail != 0 && tail < 256 + gdt_blocks(groups) {
            groups -= 1;
            blocks = groups * GROUP_BLOCKS;
        }
        let inodes = min_inodes.max(size_bytes / INODE_RATIO);
        let inodes_per_group = inodes.div_ceil(groups).next_multiple_of(INODES_PER_BLOCK);
        if inodes_per_group > 8 * BLOCK || groups * inodes_per_group > u64::from(u32::MAX) {
            return Err(ImageError::RootDiskTooSmall {
                requested: size_bytes,
                required: inodes.div_ceil(8 * BLOCK) * GROUP_BLOCKS * BLOCK,
                detail: format!(
                    "{inodes} inodes need more block groups than {size_bytes} bytes make"
                ),
            });
        }
        // The sizes mke2fs 1.47 picks.
        let journal_blocks = match blocks {
            0..2048 => 0,
            2048..32768 => 1024,
            32768..0x4_0000 => 4096,
            0x4_0000..0x8_0000 => 8192,
            0x8_0000..0x40_0000 => 16384,
            0x40_0000..0x80_0000 => 32768,
            0x80_0000..0x100_0000 => 65536,
            0x100_0000..0x200_0000 => 131_072,
            _ => 262_144,
        };
        Ok(Self {
            blocks,
            groups,
            inodes_per_group,
            gdt_blocks: gdt_blocks(groups),
            journal_blocks,
        })
    }

    fn group_blocks(&self, group: u64) -> u64 {
        (self.blocks - group * GROUP_BLOCKS).min(GROUP_BLOCKS)
    }
}

/// Groups that start with a copy of the superblock and the descriptors (`sparse_super`).
fn has_backup(group: u64) -> bool {
    group <= 1
        || [3u64, 5, 7].iter().any(|&p| {
            let mut n = p;
            while n < group {
                n *= p;
            }
            n == group
        })
}

/// Hands out blocks front to back and remembers what it gave.
struct Alloc {
    next: u64,
    blocks: u64,
    backup_len: u64,
    size_bytes: u64,
    /// Ascending, merged where they touch.
    used: Vec<(u64, u64)>,
}

impl Alloc {
    fn mark(&mut self, start: u64, len: u64) {
        match self.used.last_mut() {
            Some(last) if last.0 + last.1 == start => last.1 += len,
            _ => self.used.push((start, len)),
        }
    }

    /// The end of the group `next` is in, after stepping over a superblock copy at its start.
    fn group_end(&mut self) -> Result<u64, ImageError> {
        if self.next >= self.blocks {
            return Err(ImageError::RootDiskTooSmall {
                requested: self.size_bytes,
                required: self.size_bytes + BLOCK,
                detail: "the file system ran out of blocks".into(),
            });
        }
        let start = self.next - self.next % GROUP_BLOCKS;
        if self.next == start && has_backup(start / GROUP_BLOCKS) {
            self.mark(start, self.backup_len);
            self.next += self.backup_len;
        }
        Ok((start + GROUP_BLOCKS).min(self.blocks))
    }

    /// Up to `want` contiguous blocks; a run ends where its group does.
    fn run(&mut self, want: u64) -> Result<(u64, u64), ImageError> {
        let end = self.group_end()?;
        let (at, len) = (self.next, want.min(end - self.next));
        self.mark(at, len);
        self.next += len;
        Ok((at, len))
    }

    /// Exactly `n` contiguous blocks, from the next group if this one has too few left.
    fn exact(&mut self, n: u64) -> Result<u64, ImageError> {
        loop {
            let end = self.group_end()?;
            if end - self.next >= n {
                return Ok(self.run(n)?.0);
            }
            self.next = end;
        }
    }
}

/// Buffers writes that mostly follow one another.
struct Disk<'a> {
    file: &'a File,
    buf: Vec<u8>,
    at: u64,
}

fn write_at(mut file: &File, offset: u64, data: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(data)
}

impl Disk<'_> {
    fn put(&mut self, block: u64, data: &[u8]) -> io::Result<()> {
        let offset = block * BLOCK;
        if offset != self.at + self.buf.len() as u64 || self.buf.len() >= DISK_BUF {
            self.flush()?;
            self.at = offset;
        }
        self.buf.extend_from_slice(data);
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            write_at(self.file, self.at, &self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Inode numbers
// ---------------------------------------------------------------------------

struct Plan {
    /// `(inode number, node)` from the root on; no node is a `/lost+found` the image lacks.
    inodes: Vec<(u32, Option<usize>)>,
    /// By node; 0 for a node nothing reaches.
    ino_of: Vec<u32>,
    /// By node, for directories.
    parent_ino: Vec<u32>,
    /// By node: how many names it has.
    names: Vec<u32>,
    last_ino: u32,
}

impl Plan {
    fn new(tree: &MergedTree) -> Result<Self, ImageError> {
        let n = tree.nodes.len();
        let (mut ino_of, mut parent_ino, mut names) = (vec![0u32; n], vec![0u32; n], vec![0u32; n]);
        let mut inodes = vec![(ROOT_INO, Some(0)), (LOST_FOUND_INO, None)];
        (ino_of[0], parent_ino[0]) = (ROOT_INO, ROOT_INO);
        let mut next = LOST_FOUND_INO + 1;
        let mut stack = vec![0usize];
        while let Some(dir) = stack.pop() {
            let NodePayload::Directory(children) = &tree.nodes[dir].payload else {
                unreachable!("only directories are stacked");
            };
            let first = stack.len();
            for (name, &child) in children {
                names[child] += 1;
                let is_dir = tree.nodes[child].kind == InodeKind::Directory;
                let lost_found = dir == 0 && name == b"lost+found";
                if lost_found && !is_dir {
                    return Err(invalid("/lost+found is not a directory".into()));
                }
                if ino_of[child] != 0 {
                    if is_dir {
                        return Err(invalid(format!(
                            "directory {:?} has a second name",
                            String::from_utf8_lossy(name)
                        )));
                    }
                    continue;
                }
                if lost_found {
                    ino_of[child] = LOST_FOUND_INO;
                    inodes[1].1 = Some(child);
                } else {
                    ino_of[child] = next;
                    inodes.push((next, Some(child)));
                    next = next
                        .checked_add(1)
                        .ok_or_else(|| invalid("more inodes than ext4 can number".into()))?;
                }
                if is_dir {
                    parent_ino[child] = ino_of[dir];
                    stack.push(child);
                }
            }
            stack[first..].reverse();
        }
        Ok(Self {
            inodes,
            ino_of,
            parent_ino,
            names,
            last_ino: next - 1,
        })
    }
}

// ---------------------------------------------------------------------------
// Directories
// ---------------------------------------------------------------------------

struct Entry<'a> {
    name: &'a [u8],
    ino: u32,
    file_type: u8,
    hash: u32,
}

pub(crate) const fn file_type(kind: InodeKind) -> u8 {
    match kind {
        InodeKind::Regular => 1,
        InodeKind::Directory => 2,
        InodeKind::CharDevice => 3,
        InodeKind::BlockDevice => 4,
        InodeKind::Fifo => 5,
        InodeKind::Symlink => 7,
    }
}

const fn rec_len(name: &[u8]) -> usize {
    (8 + name.len() + 3) & !3
}

fn put_entry(block: &mut [u8], at: usize, len: usize, ino: u32, file_type: u8, name: &[u8]) {
    put32(block, at, ino);
    put16(block, at + 4, len as u16);
    block[at + 6] = name.len() as u8;
    block[at + 7] = file_type;
    block[at + 8..at + 8 + name.len()].copy_from_slice(name);
}

/// One leaf block: the entries, the last taking the space that is left, and the checksum.
fn fill_leaf(block: &mut [u8], entries: &[Entry<'_>], seed: u32) {
    let mut at = 0;
    for (i, e) in entries.iter().enumerate() {
        let len = if i + 1 == entries.len() {
            LEAF_END - at
        } else {
            rec_len(e.name)
        };
        put_entry(block, at, len, e.ino, e.file_type, e.name);
        at += len;
    }
    if entries.is_empty() {
        put_entry(block, 0, LEAF_END, 0, 0, b"");
    }
    put_entry(block, LEAF_END, 12, 0, 0xDE, b"");
    put32(block, LEAF_END + 8, csum(seed, &block[..LEAF_END]));
}

/// A hash-tree index at `at`: `(hash, block)` per child, the first hash implied, then the checksum.
fn put_index(block: &mut [u8], at: usize, limit: usize, children: &[(u32, u32)], seed: u32) {
    put16(block, at, limit as u16);
    put16(block, at + 2, children.len() as u16);
    put32(block, at + 4, children[0].1);
    for (i, &(hash, child)) in children.iter().enumerate().skip(1) {
        put32(block, at + 8 * i, hash);
        put32(block, at + 8 * i + 4, child);
    }
    let tail = at + limit * 8;
    let mut c = csum(seed, &block[..at + children.len() * 8]);
    c = csum(c, &block[tail..tail + 4]);
    c = csum(c, &[0; 4]);
    put32(block, tail + 4, c);
}

/// The blocks of a directory, and whether they are a hash tree.
fn build_dir(
    ino: u32,
    parent: u32,
    mut children: Vec<Entry<'_>>,
    hash_seed: &[u32; 4],
    seed: u32,
) -> Result<(Vec<u8>, bool), ImageError> {
    let dot = |name, ino| Entry {
        name,
        ino,
        file_type: 2,
        hash: 0,
    };
    if 24 + children.iter().map(|e| rec_len(e.name)).sum::<usize>() <= LEAF_END {
        let mut block = vec![0u8; BS];
        children.splice(0..0, [dot(b".", ino), dot(b"..", parent)]);
        fill_leaf(&mut block, &children, seed);
        return Ok((block, false));
    }

    for e in &mut children {
        e.hash = dir_hash(e.name, hash_seed);
    }
    children.sort_unstable_by(|a, b| (a.hash, a.name).cmp(&(b.hash, b.name)));
    let mut leaves = Vec::new();
    let (mut start, mut used) = (0, 0);
    for (i, e) in children.iter().enumerate() {
        if used + rec_len(e.name) > LEAF_END {
            leaves.push((start, i));
            (start, used) = (i, 0);
        }
        used += rec_len(e.name);
    }
    leaves.push((start, children.len()));

    let nodes = if leaves.len() <= DX_ROOT_LIMIT {
        0
    } else {
        leaves.len().div_ceil(DX_NODE_LIMIT)
    };
    if nodes > DX_ROOT_LIMIT {
        return Err(invalid(format!(
            "a directory of {} entries is more than a two-level ext4 hash tree holds",
            children.len()
        )));
    }
    let mut blocks = vec![0u8; (1 + nodes + leaves.len()) * BS];
    let mut index = Vec::with_capacity(leaves.len());
    for (i, &(from, to)) in leaves.iter().enumerate() {
        let at = (1 + nodes + i) * BS;
        fill_leaf(&mut blocks[at..at + BS], &children[from..to], seed);
        // A leaf that starts inside a run of one hash says so in the low bit.
        let hash = children[from].hash;
        let continued = from > 0 && children[from - 1].hash == hash;
        index.push((hash + u32::from(continued), (1 + nodes + i) as u32));
    }
    if nodes > 0 {
        let mut upper = Vec::with_capacity(nodes);
        for (n, under) in index.chunks(DX_NODE_LIMIT).enumerate() {
            let block = &mut blocks[(1 + n) * BS..(2 + n) * BS];
            put16(block, 4, BS as u16);
            put_index(block, 8, DX_NODE_LIMIT, under, seed);
            upper.push((under[0].0, (1 + n) as u32));
        }
        index = upper;
    }
    let root = &mut blocks[..BS];
    put_entry(root, 0, 12, ino, 2, b".");
    put_entry(root, 12, BS - 12, parent, 2, b"..");
    // Hash version 1 is half-MD4; the superblock's flag makes it the unsigned one.
    root[28] = 1;
    root[29] = 8;
    root[30] = u8::from(nodes > 0);
    put_index(root, 32, DX_ROOT_LIMIT, &index, seed);
    Ok((blocks, true))
}

/// The seed as the superblock's four little-endian words.
fn seed_words(seed: &[u8; 16]) -> [u32; 4] {
    let mut words = [0u32; 4];
    for (word, bytes) in words.iter_mut().zip(seed.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*bytes);
    }
    words
}

/// ext4's half-MD4 directory hash over unsigned bytes.
fn dir_hash(name: &[u8], seed: &[u32; 4]) -> u32 {
    let mut state = if seed.iter().any(|&w| w != 0) {
        *seed
    } else {
        [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476]
    };
    let mut rest = name;
    loop {
        half_md4(&mut state, &hash_words(rest));
        if rest.len() <= 32 {
            break;
        }
        rest = &rest[32..];
    }
    match state[1] & !1 {
        0xffff_fffe => 0xffff_fffc,
        hash => hash,
    }
}

/// Up to 32 bytes of `msg` as eight words, padded with its whole length.
fn hash_words(msg: &[u8]) -> [u32; 8] {
    let len = msg.len() as u32;
    let mut pad = len | (len << 8);
    pad |= pad << 16;
    let mut words = [pad; 8];
    let (mut val, mut at) = (pad, 0);
    for (i, &byte) in msg.iter().take(32).enumerate() {
        val = u32::from(byte).wrapping_add(val << 8);
        if i % 4 == 3 {
            words[at] = val;
            at += 1;
            val = pad;
        }
    }
    if at < 8 {
        words[at] = val;
    }
    words
}

fn half_md4(state: &mut [u32; 4], x: &[u32; 8]) {
    const K2: u32 = 0x5a82_7999;
    const K3: u32 = 0x6ed9_eba1;
    let f = |x: u32, y: u32, z: u32| z ^ (x & (y ^ z));
    let g = |x: u32, y: u32, z: u32| (x & y).wrapping_add((x ^ y) & z);
    let h = |x: u32, y: u32, z: u32| x ^ y ^ z;
    let [mut a, mut b, mut c, mut d] = *state;
    macro_rules! round {
        ($f:ident, $a:ident, $b:ident, $c:ident, $d:ident, $x:expr, $s:expr) => {
            $a = $a
                .wrapping_add($f($b, $c, $d))
                .wrapping_add($x)
                .rotate_left($s);
        };
    }
    for i in [0, 4] {
        round!(f, a, b, c, d, x[i], 3);
        round!(f, d, a, b, c, x[i + 1], 7);
        round!(f, c, d, a, b, x[i + 2], 11);
        round!(f, b, c, d, a, x[i + 3], 19);
    }
    for i in [1, 0] {
        round!(g, a, b, c, d, x[i].wrapping_add(K2), 3);
        round!(g, d, a, b, c, x[i + 2].wrapping_add(K2), 5);
        round!(g, c, d, a, b, x[i + 4].wrapping_add(K2), 9);
        round!(g, b, c, d, a, x[i + 6].wrapping_add(K2), 13);
    }
    for [i, j, k, l] in [[3, 7, 2, 6], [1, 5, 0, 4]] {
        round!(h, a, b, c, d, x[i].wrapping_add(K3), 3);
        round!(h, d, a, b, c, x[j].wrapping_add(K3), 9);
        round!(h, c, d, a, b, x[k].wrapping_add(K3), 11);
        round!(h, b, c, d, a, x[l].wrapping_add(K3), 15);
    }
    for (s, v) in state.iter_mut().zip([a, b, c, d]) {
        *s = s.wrapping_add(v);
    }
}

// ---------------------------------------------------------------------------
// Extended attributes
// ---------------------------------------------------------------------------

/// The name index ext4 stores for a prefix, and the rest of the name.
fn xattr_index(name: &[u8]) -> (u8, &[u8]) {
    const WHOLE: [(&[u8], u8); 3] = [
        (b"system.posix_acl_access", 2),
        (b"system.posix_acl_default", 3),
        (b"system.richacl", 8),
    ];
    const PREFIX: [(&[u8], u8); 5] = [
        (b"user.", 1),
        (b"trusted.", 4),
        (b"security.", 6),
        (b"system.", 7),
        (b"gnu.", 10),
    ];
    if let Some(&(_, index)) = WHOLE.iter().find(|(whole, _)| name == *whole) {
        return (index, b"");
    }
    PREFIX
        .iter()
        .find_map(|&(prefix, index)| Some((index, name.strip_prefix(prefix)?)))
        .unwrap_or((0, name))
}

/// A POSIX ACL as `getxattr` returns it, in the form ext4 keeps on disk.
fn acl_to_disk(value: &[u8]) -> Option<Vec<u8>> {
    let entries = value.strip_prefix(&2u32.to_le_bytes())?;
    if !entries.len().is_multiple_of(8) {
        return None;
    }
    let mut out = 1u32.to_le_bytes().to_vec();
    for entry in entries.as_chunks::<8>().0 {
        match u16::from_le_bytes([entry[0], entry[1]]) {
            // The owner, the owning group, the mask and others carry no id.
            0x01 | 0x04 | 0x10 | 0x20 => out.extend_from_slice(&entry[..4]),
            0x02 | 0x08 => out.extend_from_slice(entry),
            _ => return None,
        }
    }
    Some(out)
}

fn xattr_entry_hash(name: &[u8], value: &[u8]) -> u32 {
    let mut hash = 0u32;
    for &byte in name {
        hash = hash.rotate_left(5) ^ u32::from(byte);
    }
    for word in value.chunks(4) {
        let mut le = [0u8; 4];
        le[..word.len()].copy_from_slice(word);
        hash = hash.rotate_left(16) ^ u32::from_le_bytes(le);
    }
    hash
}

/// Entries growing up from `entries_at` and values growing down from `values_at`.
struct XattrArea<'a> {
    buf: &'a mut [u8],
    entries_at: usize,
    values_at: usize,
    /// What a value's offset is counted from.
    base: usize,
    /// The hash of the entries so far; a block's entries carry hashes, an inode's do not.
    hash: Option<u32>,
    /// An entry hashed to zero, which leaves the block's hash zero: the kernel never shares it.
    zero_hash: bool,
}

const fn xattr_len(name: &[u8], value: &[u8]) -> (usize, usize) {
    ((16 + name.len() + 3) & !3, (value.len() + 3) & !3)
}

/// Which of `sizes` to keep in `room` bytes so that the fewest bytes are left for the block.
fn pick_inside(sizes: &[usize], room: usize) -> Vec<bool> {
    let mut best = vec![0usize; room + 1];
    // took[i][r]: the best use of r bytes by the first i + 1 sizes includes size i.
    let mut took = vec![vec![false; room + 1]; sizes.len()];
    for (i, &size) in sizes.iter().enumerate() {
        for r in (size..=room).rev() {
            if best[r - size] + size > best[r] {
                best[r] = best[r - size] + size;
                took[i][r] = true;
            }
        }
    }
    let mut inside = vec![false; sizes.len()];
    let mut r = room;
    for i in (0..sizes.len()).rev() {
        if took[i][r] {
            inside[i] = true;
            r -= sizes[i];
        }
    }
    inside
}

impl XattrArea<'_> {
    fn put(&mut self, index: u8, name: &[u8], value: &[u8]) -> bool {
        let (entry_len, value_len) = xattr_len(name, value);
        // Four zero bytes end the entries.
        if self.entries_at + entry_len + 4 + value_len > self.values_at {
            return false;
        }
        self.values_at -= value_len;
        self.buf[self.values_at..self.values_at + value.len()].copy_from_slice(value);
        let at = self.entries_at;
        self.buf[at] = name.len() as u8;
        self.buf[at + 1] = index;
        put16(self.buf, at + 2, (self.values_at - self.base) as u16);
        put32(self.buf, at + 8, value.len() as u32);
        if let Some(hash) = &mut self.hash {
            let entry = xattr_entry_hash(name, value);
            put32(self.buf, at + 12, entry);
            *hash = hash.rotate_left(16) ^ entry;
            self.zero_hash |= entry == 0;
        }
        self.buf[at + 16..at + 16 + name.len()].copy_from_slice(name);
        self.entries_at += entry_len;
        true
    }
}

/// Fills an inode's attribute space and returns the block for what did not fit there, without
/// its checksum.
fn encode_xattrs(xattrs: &[ImageXattr], body: &mut [u8]) -> Result<Option<Vec<u8>>, ImageError> {
    let mut all = Vec::with_capacity(xattrs.len());
    for x in xattrs {
        let (index, name) = xattr_index(&x.name);
        let value = if matches!(index, 2 | 3) {
            Cow::Owned(acl_to_disk(&x.value).ok_or_else(|| {
                invalid(format!(
                    "{:?} is not a POSIX ACL",
                    String::from_utf8_lossy(&x.name)
                ))
            })?)
        } else {
            Cow::Borrowed(x.value.as_slice())
        };
        if name.len() > 255 {
            return Err(invalid(format!(
                "attribute name {:?} is longer than ext4 stores",
                String::from_utf8_lossy(&x.name)
            )));
        }
        all.push((index, name, value));
    }
    // The order the kernel searches a block in.
    all.sort_by(|a, b| (a.0, a.1.len(), a.1).cmp(&(b.0, b.1.len(), b.1)));

    let mut block = vec![0u8; BS];
    let end = body.len();
    let mut inside = XattrArea {
        buf: body,
        entries_at: 4,
        values_at: end,
        base: 4,
        hash: None,
        zero_hash: false,
    };
    let mut outside = XattrArea {
        buf: &mut block,
        entries_at: 32,
        values_at: BS,
        base: 0,
        hash: Some(0),
        zero_hash: false,
    };
    // An inode's own entries are searched one by one, so any of them may stay there: the choice
    // that leaves the block the least is the one that fits whenever any does.
    let sizes: Vec<usize> = all
        .iter()
        .map(|(_, name, value)| {
            let (entry_len, value_len) = xattr_len(name, value);
            entry_len + value_len
        })
        .collect();
    let stays = pick_inside(&sizes, end.saturating_sub(8));
    for ((index, name, value), stays) in all.iter().zip(stays) {
        let area = if stays { &mut inside } else { &mut outside };
        if !area.put(*index, name, value) {
            return Err(invalid(format!(
                "the extended attributes of an inode take more than ext4's in-inode space and one block (at {:?})",
                String::from_utf8_lossy(name)
            )));
        }
    }
    let (in_inode, in_block) = (inside.entries_at > 4, outside.entries_at > 32);
    let hash = outside.hash.filter(|_| !outside.zero_hash);
    if in_inode {
        put32(body, 0, XATTR_MAGIC);
    }
    if !in_block {
        return Ok(None);
    }
    put32(&mut block, 0, XATTR_MAGIC);
    put32(&mut block, 4, 1);
    put32(&mut block, 8, 1);
    put32(&mut block, 12, hash.unwrap_or(0));
    Ok(Some(block))
}

// ---------------------------------------------------------------------------
// The writer
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Extent {
    logical: u32,
    physical: u64,
    len: u32,
}

fn extent_node(block: &mut [u8], depth: u16, max: usize, entries: &[[u8; 12]]) {
    put16(block, 0, 0xF30A);
    put16(block, 2, entries.len() as u16);
    put16(block, 4, max as u16);
    put16(block, 6, depth);
    for (i, e) in entries.iter().enumerate() {
        block[12 + 12 * i..24 + 12 * i].copy_from_slice(e);
    }
}

fn extent_leaf_entry(e: &Extent) -> [u8; 12] {
    let mut out = [0u8; 12];
    put32(&mut out, 0, e.logical);
    put16(&mut out, 4, e.len as u16);
    put16(&mut out, 6, (e.physical >> 32) as u16);
    put32(&mut out, 8, e.physical as u32);
    out
}

fn extent_index_entry(logical: u32, block: u64) -> [u8; 12] {
    let mut out = [0u8; 12];
    put32(&mut out, 0, logical);
    put32(&mut out, 4, block as u32);
    put16(&mut out, 8, (block >> 32) as u16);
    out
}

struct Writer<'a> {
    disk: Disk<'a>,
    alloc: Alloc,
    geometry: Geometry,
    csum_seed: u32,
    hash_seed: [u32; 4],
    time: u32,
    /// Every inode up to the last one in use.
    itable: Vec<u8>,
}

impl Writer<'_> {
    fn inode(&mut self, ino: u32) -> &mut [u8] {
        let at = (ino as usize - 1) * INODE_SIZE;
        &mut self.itable[at..at + INODE_SIZE]
    }

    fn inode_seed(&self, ino: u32) -> u32 {
        csum(csum(self.csum_seed, &ino.to_le_bytes()), &[0; 4])
    }

    fn init_inode(&mut self, ino: u32, node: &DiskNode, links: u32) {
        let (time, extra) = encode_ext4_time(node.mtime_sec, node.mtime_nsec);
        let created = self.time;
        let inode = self.inode(ino);
        put16(inode, 0x00, node.full_mode() as u16);
        put16(inode, 0x02, node.uid as u16);
        put16(inode, 0x78, (node.uid >> 16) as u16);
        put16(inode, 0x18, node.gid as u16);
        put16(inode, 0x7A, (node.gid >> 16) as u16);
        for at in [0x08, 0x0C, 0x10] {
            put32(inode, at, time);
        }
        for at in [0x84, 0x88, 0x8C] {
            put32(inode, at, extra);
        }
        put32(inode, 0x90, created);
        put16(inode, 0x1A, links as u16);
        put16(inode, 0x80, EXTRA_ISIZE as u16);
    }

    fn set_size(&mut self, ino: u32, size: u64) {
        let inode = self.inode(ino);
        put32(inode, 0x04, size as u32);
        put32(inode, 0x6C, (size >> 32) as u32);
    }

    fn set_flags(&mut self, ino: u32, flags: u32) {
        put32(self.inode(ino), 0x20, flags);
    }

    /// Counts `blocks` more file system blocks against the inode, in the 512-byte units it keeps.
    fn add_blocks(&mut self, ino: u32, blocks: u64) {
        let inode = self.inode(ino);
        let lo = u32::from_le_bytes(inode[0x1C..0x20].try_into().expect("four bytes"));
        let hi = u16::from_le_bytes(inode[0x74..0x76].try_into().expect("two bytes"));
        let sectors = ((u64::from(hi) << 32) | u64::from(lo)) + blocks * (BLOCK / 512);
        put32(inode, 0x1C, sectors as u32);
        put16(inode, 0x74, (sectors >> 32) as u16);
    }

    /// `n` blocks as extents from logical block 0.
    fn place(&mut self, n: u64) -> Result<Vec<Extent>, ImageError> {
        let mut extents = Vec::new();
        let mut logical = 0;
        while logical < n {
            let (physical, len) = self
                .alloc
                .run((n - logical).min(u64::from(EXTENT_MAX_LEN)))?;
            extents.push(Extent {
                logical: logical as u32,
                physical,
                len: len as u32,
            });
            logical += len;
        }
        Ok(extents)
    }

    /// Writes `blocks` (whole blocks) where `extents` say.
    fn put_blocks(&mut self, extents: &[Extent], blocks: &[u8]) -> io::Result<()> {
        for e in extents {
            let at = e.logical as usize * BS;
            self.disk
                .put(e.physical, &blocks[at..at + e.len as usize * BS])?;
        }
        Ok(())
    }

    /// Points the inode at `extents`, through tree blocks when four do not hold them, and counts
    /// the extents' blocks and the tree's against it.
    fn map(&mut self, ino: u32, extents: &[Extent]) -> Result<(), ImageError> {
        let seed = self.inode_seed(ino);
        let mut entries: Vec<[u8; 12]> = extents.iter().map(extent_leaf_entry).collect();
        let mut first: Vec<u32> = extents.iter().map(|e| e.logical).collect();
        let mut depth = 0;
        let mut tree_blocks = 0;
        while entries.len() > 4 {
            let (mut upper, mut upper_first) = (Vec::new(), Vec::new());
            for (under, under_first) in entries
                .chunks(EXTENTS_PER_BLOCK)
                .zip(first.chunks(EXTENTS_PER_BLOCK))
            {
                let (at, _) = self.alloc.run(1)?;
                let mut block = [0u8; BS];
                extent_node(&mut block, depth, EXTENTS_PER_BLOCK, under);
                let tail = 12 + 12 * EXTENTS_PER_BLOCK;
                let c = csum(seed, &block[..tail]);
                put32(&mut block, tail, c);
                self.disk.put(at, &block)?;
                upper.push(extent_index_entry(under_first[0], at));
                upper_first.push(under_first[0]);
                tree_blocks += 1;
            }
            (entries, first) = (upper, upper_first);
            depth += 1;
        }
        extent_node(&mut self.inode(ino)[0x28..0x64], depth, 4, &entries);
        let data: u64 = extents.iter().map(|e| u64::from(e.len)).sum();
        self.add_blocks(ino, data + tree_blocks);
        Ok(())
    }

    fn write_xattrs(&mut self, ino: u32, xattrs: &[ImageXattr]) -> Result<(), ImageError> {
        if xattrs.is_empty() {
            return Ok(());
        }
        let Some(mut block) = encode_xattrs(xattrs, &mut self.inode(ino)[128 + EXTRA_ISIZE..])?
        else {
            return Ok(());
        };
        let (at, _) = self.alloc.run(1)?;
        let c = csum(csum(self.csum_seed, &at.to_le_bytes()), &block);
        put32(&mut block, 16, c);
        self.disk.put(at, &block)?;
        let inode = self.inode(ino);
        put32(inode, 0x68, at as u32);
        put16(inode, 0x76, (at >> 32) as u16);
        self.add_blocks(ino, 1);
        Ok(())
    }

    /// Everything of an inode but a regular file's data.
    fn write_inode(
        &mut self,
        tree: &MergedTree,
        plan: &Plan,
        ino: u32,
        node: Option<usize>,
    ) -> Result<(), ImageError> {
        let lost_found = DiskNode {
            kind: InodeKind::Directory,
            mode: 0o700,
            uid: 0,
            gid: 0,
            mtime_sec: i64::from(self.time),
            mtime_nsec: 0,
            payload: NodePayload::Directory(Default::default()),
            xattrs: Vec::new(),
        };
        let disk_node = node.map_or(&lost_found, |n| &tree.nodes[n]);
        let mut links = node.map_or(1, |n| plan.names[n]);
        match &disk_node.payload {
            NodePayload::Directory(children) => {
                let mut entries: Vec<Entry<'_>> = children
                    .iter()
                    .map(|(name, &child)| Entry {
                        name,
                        ino: plan.ino_of[child],
                        file_type: file_type(tree.nodes[child].kind),
                        hash: 0,
                    })
                    .collect();
                if ino == ROOT_INO && plan.inodes[1].1.is_none() {
                    entries.push(Entry {
                        name: b"lost+found",
                        ino: LOST_FOUND_INO,
                        file_type: 2,
                        hash: 0,
                    });
                }
                let subdirs = entries.iter().filter(|e| e.file_type == 2).count() as u32;
                // With `dir_nlink` a directory of too many subdirectories counts 1.
                links = if subdirs + 2 > LINK_MAX {
                    1
                } else {
                    subdirs + 2
                };
                let parent = node.map_or(ROOT_INO, |n| plan.parent_ino[n]);
                let seed = self.inode_seed(ino);
                let (mut blocks, indexed) = build_dir(ino, parent, entries, &self.hash_seed, seed)?;
                if ino == LOST_FOUND_INO && !indexed {
                    // Room for what a later check moves here, as mke2fs leaves.
                    while blocks.len() < LOST_FOUND_BLOCKS * BS {
                        let at = blocks.len();
                        blocks.resize(at + BS, 0);
                        fill_leaf(&mut blocks[at..], &[], seed);
                    }
                }
                self.init_inode(ino, disk_node, links);
                let extents = self.place((blocks.len() / BS) as u64)?;
                self.put_blocks(&extents, &blocks)?;
                self.map(ino, &extents)?;
                self.set_size(ino, blocks.len() as u64);
                self.set_flags(ino, EXTENTS_FL | if indexed { INDEX_FL } else { 0 });
            }
            NodePayload::ImageRegular { .. } | NodePayload::OverlayRegular(_) => {
                self.init_inode(ino, disk_node, links);
                self.set_flags(ino, EXTENTS_FL);
            }
            NodePayload::Symlink(target) => {
                self.init_inode(ino, disk_node, links);
                self.set_size(ino, target.len() as u64);
                if target.len() < 60 {
                    self.inode(ino)[0x28..0x28 + target.len()].copy_from_slice(target);
                } else if target.len() < BS {
                    let mut block = [0u8; BS];
                    block[..target.len()].copy_from_slice(target);
                    let extents = self.place(1)?;
                    self.put_blocks(&extents, &block)?;
                    self.map(ino, &extents)?;
                    self.set_flags(ino, EXTENTS_FL);
                } else {
                    return Err(invalid(format!(
                        "a symlink target of {} bytes is longer than ext4 stores",
                        target.len()
                    )));
                }
            }
            NodePayload::CharDevice { major, minor }
            | NodePayload::BlockDevice { major, minor } => {
                self.init_inode(ino, disk_node, links);
                let inode = self.inode(ino);
                if *major < 256 && *minor < 256 {
                    put32(inode, 0x28, (major << 8) | minor);
                } else {
                    put32(
                        inode,
                        0x2C,
                        (minor & 0xff) | (major << 8) | ((minor & !0xff) << 12),
                    );
                }
            }
            NodePayload::Fifo => self.init_inode(ino, disk_node, links),
        }
        if disk_node.kind != InodeKind::Directory && links > LINK_MAX {
            return Err(invalid(format!(
                "an inode has {links} names and ext4 counts {LINK_MAX}"
            )));
        }
        self.write_xattrs(ino, &disk_node.xattrs)
    }

    /// The journal: a superblock that says it is empty, and blocks nothing was ever written to.
    fn write_journal(&mut self, uuid: &[u8; 16]) -> Result<(), ImageError> {
        let blocks = self.geometry.journal_blocks;
        if blocks == 0 {
            return Ok(());
        }
        let extents = self.place(blocks)?;
        let mut sb = [0u8; BS];
        let be = |b: &mut [u8], at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_be_bytes());
        be(&mut sb, 0x00, 0xC03B_3998);
        // A version 2 journal superblock.
        be(&mut sb, 0x04, 4);
        be(&mut sb, 0x0C, BLOCK as u32);
        be(&mut sb, 0x10, blocks as u32);
        be(&mut sb, 0x14, 1);
        be(&mut sb, 0x18, 1);
        sb[0x30..0x40].copy_from_slice(uuid);
        be(&mut sb, 0x40, 1);
        self.disk.put(extents[0].physical, &sb)?;

        let time = self.time;
        let inode = self.inode(JOURNAL_INO);
        put16(inode, 0x00, 0o100_600);
        for at in [0x08, 0x0C, 0x10, 0x90] {
            put32(inode, at, time);
        }
        put16(inode, 0x1A, 1);
        put16(inode, 0x80, EXTRA_ISIZE as u16);
        self.map(JOURNAL_INO, &extents)?;
        self.set_size(JOURNAL_INO, blocks * BLOCK);
        self.set_flags(JOURNAL_INO, EXTENTS_FL);
        Ok(())
    }
}

/// Collects a file's bytes into blocks and gives each block that is not all zero a place.
struct FileData<'w, 'a> {
    writer: &'w mut Writer<'a>,
    extents: Vec<Extent>,
    partial: [u8; BS],
    partial_block: Option<u64>,
    last_block: Option<u64>,
}

impl FileData<'_, '_> {
    fn feed(&mut self, mut offset: u64, mut data: &[u8]) -> Result<(), ImageError> {
        while !data.is_empty() {
            let (block, within) = (offset / BLOCK, (offset % BLOCK) as usize);
            if self.partial_block.is_some_and(|b| b != block) {
                self.finish_partial()?;
            }
            let n = if within == 0 && data.len() >= BS && self.partial_block.is_none() {
                self.block(block, &data[..BS])?;
                BS
            } else {
                let n = (BS - within).min(data.len());
                if self.partial_block.is_none() {
                    self.partial.fill(0);
                    self.partial_block = Some(block);
                }
                self.partial[within..within + n].copy_from_slice(&data[..n]);
                n
            };
            offset += n as u64;
            data = &data[n..];
        }
        Ok(())
    }

    fn finish_partial(&mut self) -> Result<(), ImageError> {
        if let Some(block) = self.partial_block.take() {
            let bytes = self.partial;
            self.block(block, &bytes)?;
        }
        Ok(())
    }

    fn block(&mut self, logical: u64, bytes: &[u8]) -> Result<(), ImageError> {
        if self.last_block.is_some_and(|last| logical <= last) {
            return Err(invalid("a file's extents are not in order".into()));
        }
        self.last_block = Some(logical);
        if is_all_zero(bytes) {
            return Ok(());
        }
        let logical = u32::try_from(logical)
            .map_err(|_| invalid("a file is larger than ext4 maps".into()))?;
        let (physical, _) = self.writer.alloc.run(1)?;
        match self.extents.last_mut() {
            Some(e)
                if e.len < EXTENT_MAX_LEN
                    && e.logical + e.len == logical
                    && e.physical + u64::from(e.len) == physical =>
            {
                e.len += 1;
            }
            _ => self.extents.push(Extent {
                logical,
                physical,
                len: 1,
            }),
        }
        Ok(self.writer.disk.put(physical, bytes)?)
    }
}

pub(crate) fn write_ext4<S: BlobStore + ?Sized>(
    store: &S,
    image: &ImageIndex,
    tree: &MergedTree,
    out: &File,
    params: &Ext4Params,
) -> Result<Ext4Stats, ImageError> {
    let plan = Plan::new(tree)?;
    let geometry = Geometry::new(
        params.size_bytes,
        params.min_inodes.max(u64::from(plan.last_ino)),
    )?;
    let (groups, itable_blocks) = (
        geometry.groups,
        geometry.inodes_per_group / INODES_PER_BLOCK,
    );
    let mut w = Writer {
        disk: Disk {
            file: out,
            buf: Vec::with_capacity(DISK_BUF + BS),
            at: 0,
        },
        alloc: Alloc {
            next: 0,
            blocks: geometry.blocks,
            backup_len: 1 + geometry.gdt_blocks,
            size_bytes: params.size_bytes,
            used: Vec::new(),
        },
        geometry,
        csum_seed: csum(!0, &params.uuid),
        hash_seed: seed_words(&params.hash_seed),
        time: params.time,
        itable: vec![0u8; plan.last_ino as usize * INODE_SIZE],
    };

    let mut bitmaps_at = Vec::with_capacity(groups as usize);
    for _ in 0..groups {
        bitmaps_at.push((w.alloc.exact(1)?, 0u64, 0u64));
    }
    for at in &mut bitmaps_at {
        at.1 = w.alloc.exact(1)?;
    }
    for at in &mut bitmaps_at {
        at.2 = w.alloc.exact(itable_blocks)?;
    }
    w.write_journal(&params.uuid)?;

    let mut stats = Ext4Stats {
        xattrs: 0,
        special_inodes: 0,
    };
    for &(ino, node) in &plan.inodes {
        w.write_inode(tree, &plan, ino, node)?;
        if let Some(node) = node.map(|n| &tree.nodes[n]) {
            stats.xattrs += node.xattrs.len() as u64;
            stats.special_inodes += u64::from(node.is_special());
        }
    }

    let mut scratch = vec![0u8; READ_BUF];
    let mut data = FileData {
        writer: &mut w,
        extents: Vec::new(),
        partial: [0; BS],
        partial_block: None,
        last_block: None,
    };
    for &(ino, node) in &plan.inodes {
        let Some(node) = node else { continue };
        let size = match &tree.nodes[node].payload {
            NodePayload::ImageRegular { image_inode, size } => {
                if *size > MAX_FILE_BYTES {
                    return Err(invalid(format!(
                        "a file of {size} bytes is larger than ext4 maps"
                    )));
                }
                let inode = &image.inodes[(image_inode.0 - 1) as usize];
                let (from, len) = (inode.data_start as usize, inode.data_len as usize);
                for extent in &image.extents[from..from + len] {
                    let blob = &image.refs[extent.ref_index as usize];
                    let mut done = 0;
                    while done < extent.len as usize {
                        let n = (extent.len as usize - done).min(scratch.len());
                        store.get_range_into(
                            blob,
                            u64::from(extent.blob_offset) + done as u64,
                            &mut scratch[..n],
                        )?;
                        data.feed(extent.file_offset + done as u64, &scratch[..n])?;
                        done += n;
                    }
                }
                *size
            }
            NodePayload::OverlayRegular(bytes) => {
                data.feed(0, bytes)?;
                bytes.len() as u64
            }
            _ => continue,
        };
        data.finish_partial()?;
        data.last_block = None;
        let extents = std::mem::take(&mut data.extents);
        data.writer.map(ino, &extents)?;
        data.writer.set_size(ino, size);
        data.extents = extents;
        data.extents.clear();
    }
    w.disk.flush()?;
    w.finish(out, plan.last_ino, params, &bitmaps_at)?;
    Ok(stats)
}

fn set_bits(bits: &mut [u8], from: u64, to: u64) {
    let mut i = from;
    while i < to {
        if i.is_multiple_of(8) && to - i >= 8 {
            let whole = (to - i) / 8;
            bits[(i / 8) as usize..(i / 8 + whole) as usize].fill(0xFF);
            i += whole * 8;
        } else {
            bits[(i / 8) as usize] |= 1 << (i % 8);
            i += 1;
        }
    }
}

fn ones(bits: &[u8]) -> u64 {
    bits.iter().map(|b| u64::from(b.count_ones())).sum()
}

impl Writer<'_> {
    /// Inode checksums and tables, bitmaps, descriptors and superblocks.
    fn finish(
        &mut self,
        out: &File,
        last_ino: u32,
        params: &Ext4Params,
        bitmaps_at: &[(u64, u64, u64)],
    ) -> io::Result<()> {
        let (groups, ipg, blocks) = (
            self.geometry.groups,
            self.geometry.inodes_per_group,
            self.geometry.blocks,
        );
        let mut dirs = vec![0u32; groups as usize];
        for ino in 1..=last_ino {
            let seed = self.inode_seed(ino);
            let inode = self.inode(ino);
            if inode.iter().all(|&b| b == 0) {
                continue;
            }
            let c = csum(seed, inode);
            put16(inode, 0x7C, c as u16);
            put16(inode, 0x82, (c >> 16) as u16);
            if inode[1] >> 4 == 4 {
                dirs[((u64::from(ino) - 1) / ipg) as usize] += 1;
            }
        }

        let mut block_bits = vec![0u8; groups as usize * BS];
        for &(start, len) in &self.alloc.used {
            set_bits(&mut block_bits, start, start + len);
        }
        for group in (0..groups).filter(|&g| has_backup(g)) {
            let start = group * GROUP_BLOCKS;
            set_bits(&mut block_bits, start, start + self.alloc.backup_len);
        }
        set_bits(&mut block_bits, blocks, groups * GROUP_BLOCKS);

        let mut gdt = vec![0u8; self.geometry.gdt_blocks as usize * BS];
        let mut free_blocks = 0;
        for (group, &(block_bitmap, inode_bitmap, itable)) in bitmaps_at.iter().enumerate() {
            let in_group = self.geometry.group_blocks(group as u64);
            let bits = &block_bits[group * BS..(group + 1) * BS];
            let free = in_group - (ones(bits) - (GROUP_BLOCKS - in_group));
            free_blocks += free;
            write_at(out, block_bitmap * BLOCK, bits)?;

            let used = u64::from(last_ino)
                .saturating_sub(group as u64 * ipg)
                .min(ipg);
            let mut inode_bits = vec![0u8; BS];
            set_bits(&mut inode_bits, 0, used);
            set_bits(&mut inode_bits, ipg, 8 * BLOCK);
            write_at(out, inode_bitmap * BLOCK, &inode_bits)?;
            let from = group * ipg as usize * INODE_SIZE;
            write_at(
                out,
                itable * BLOCK,
                &self.itable[from.min(self.itable.len())..][..used as usize * INODE_SIZE],
            )?;

            let d = &mut gdt[group * DESC_SIZE..(group + 1) * DESC_SIZE];
            for (at, block) in [(0x00, block_bitmap), (0x04, inode_bitmap), (0x08, itable)] {
                put32(d, at, block as u32);
                put32(d, at + 0x20, (block >> 32) as u32);
            }
            let block_csum = csum(self.csum_seed, bits);
            let inode_csum = csum(self.csum_seed, &inode_bits[..(ipg / 8) as usize]);
            // Each a low half and, 0x20 on, a high half.
            for (at, value) in [
                (0x0C, free as u32),
                (0x0E, (ipg - used) as u32),
                (0x10, dirs[group]),
                (0x18, block_csum),
                (0x1A, inode_csum),
            ] {
                put16(d, at, value as u16);
                put16(d, at + 0x20, (value >> 16) as u16);
            }
            put16(d, 0x1C, (ipg - used) as u16);
            put16(d, 0x32, ((ipg - used) >> 16) as u16);
            // The inode table needs no zeroing; a group with no inode in use says so.
            put16(d, 0x12, 0x4 | u16::from(used == 0));
            let c = csum(csum(self.csum_seed, &(group as u32).to_le_bytes()), d);
            put16(d, 0x1E, c as u16);
        }

        let has_journal = self.geometry.journal_blocks > 0;
        let journal = self.inode(JOURNAL_INO).to_vec();
        let mut sb = [0u8; 1024];
        put32(&mut sb, 0x00, (groups * ipg) as u32);
        for (lo, hi, value) in [
            (0x04, 0x150, blocks),
            (0x08, 0x154, blocks / 20),
            (0x0C, 0x158, free_blocks),
        ] {
            put32(&mut sb, lo, value as u32);
            put32(&mut sb, hi, (value >> 32) as u32);
        }
        put32(&mut sb, 0x10, (groups * ipg) as u32 - last_ino);
        // 4 KiB blocks and clusters.
        put32(&mut sb, 0x18, 2);
        put32(&mut sb, 0x1C, 2);
        put32(&mut sb, 0x20, GROUP_BLOCKS as u32);
        put32(&mut sb, 0x24, GROUP_BLOCKS as u32);
        put32(&mut sb, 0x28, ipg as u32);
        for at in [0x30, 0x40, 0x108] {
            put32(&mut sb, at, params.time);
        }
        // No check by mount count; clean; on an error, continue.
        put16(&mut sb, 0x36, 0xFFFF);
        put16(&mut sb, 0x38, 0xEF53);
        put16(&mut sb, 0x3A, 1);
        put16(&mut sb, 0x3C, 1);
        put32(&mut sb, 0x4C, 1);
        put32(&mut sb, 0x54, LOST_FOUND_INO);
        put16(&mut sb, 0x58, INODE_SIZE as u16);
        let journal_feature = if has_journal { COMPAT_HAS_JOURNAL } else { 0 };
        put32(
            &mut sb,
            0x5C,
            COMPAT_EXT_ATTR | COMPAT_DIR_INDEX | journal_feature,
        );
        put32(&mut sb, 0x60, INCOMPAT);
        put32(&mut sb, 0x64, RO_COMPAT);
        sb[0x68..0x78].copy_from_slice(&params.uuid);
        sb[0xEC..0xFC].copy_from_slice(&params.hash_seed);
        // Half-MD4, which the flag at 0x160 makes the unsigned one.
        sb[0xFC] = 1;
        put32(&mut sb, 0x160, 0x2);
        put16(&mut sb, 0xFE, DESC_SIZE as u16);
        // user_xattr and acl
        put32(&mut sb, 0x100, 0xC);
        if has_journal {
            put32(&mut sb, 0xE0, JOURNAL_INO);
            // A copy of the journal inode's map and size.
            sb[0xFD] = 1;
            sb[0x10C..0x148].copy_from_slice(&journal[0x28..0x64]);
            sb[0x148..0x14C].copy_from_slice(&journal[0x6C..0x70]);
            sb[0x14C..0x150].copy_from_slice(&journal[0x04..0x08]);
        }
        put16(&mut sb, 0x15C, EXTRA_ISIZE as u16);
        put16(&mut sb, 0x15E, EXTRA_ISIZE as u16);
        // Sixteen groups to a flex group; CRC-32C.
        sb[0x174] = 4;
        sb[0x175] = 1;
        for group in (0..groups).filter(|&g| has_backup(g)) {
            put16(&mut sb, 0x5A, group as u16);
            let c = csum(!0, &sb[..0x3FC]);
            put32(&mut sb, 0x3FC, c);
            let start = group * GROUP_BLOCKS * BLOCK;
            // The first copy shares its block with the boot sector's 1 KiB.
            write_at(out, start + if group == 0 { 1024 } else { 0 }, &sb)?;
            write_at(out, start + BLOCK, &gdt)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn superblock_copies_are_in_groups_0_1_and_powers_of_3_5_and_7() {
        let with: Vec<u64> = (0..400).filter(|&g| has_backup(g)).collect();
        assert_eq!(with, [0, 1, 3, 5, 7, 9, 25, 27, 49, 81, 125, 243, 343]);
    }

    #[test]
    fn geometry_follows_the_size_and_the_inodes_asked_for() {
        let g = |size: u64, inodes| Geometry::new(size, inodes);
        let small = g(64 << 20, 0).expect("64 MiB");
        assert_eq!(
            (
                small.blocks,
                small.groups,
                small.inodes_per_group,
                small.journal_blocks
            ),
            (16384, 1, 4096, 1024)
        );
        assert_eq!(g(6 << 20, 0).expect("6 MiB").journal_blocks, 0);
        // More inodes than the size alone gives, rounded up to whole inode-table blocks.
        assert_eq!(
            g(64 << 20, 5000).expect("5000 inodes").inodes_per_group,
            5008
        );

        // A last group of 5 MiB is kept; one of 512 KiB is left outside the file system.
        let kept = g((128 << 20) + (5 << 20), 0).expect("133 MiB");
        assert_eq!(
            (kept.groups, kept.blocks, kept.group_blocks(1)),
            (2, 32768 + 1280, 1280)
        );
        let dropped = g((128 << 20) + (512 << 10), 0).expect("128.5 MiB");
        assert_eq!((dropped.groups, dropped.blocks), (1, 32768));

        let big = g(64 << 30, 0).expect("64 GiB");
        assert_eq!(
            (big.groups, big.gdt_blocks, big.journal_blocks),
            (512, 8, 131_072)
        );
        // The journal mke2fs 1.47.0 gives a disk of each size, in blocks.
        for (size, journal) in [
            ((2 << 30) - BLOCK, 8192),
            (2 << 30, 16384),
            ((16 << 30) - BLOCK, 16384),
            (16 << 30, 32768),
            (32 << 30, 65536),
            ((128 << 30) - BLOCK, 131_072),
            (128 << 30, 262_144),
        ] {
            assert_eq!(g(size, 0).expect("size").journal_blocks, journal, "{size}");
        }
        // 16 TiB is one block more than the superblock's 32-bit counts describe.
        assert!(g((1 << 44) - BLOCK, 0).is_ok());
        assert!(matches!(g(1 << 44, 0), Err(ImageError::InvalidFormat(_))));
        assert!(matches!(g(64 << 40, 0), Err(ImageError::InvalidFormat(_))));
        // Whole inode-table blocks for every group can be one inode past 32 bits.
        assert!(matches!(
            g((1 << 44) - BLOCK, u64::from(u32::MAX)),
            Err(ImageError::RootDiskTooSmall { .. })
        ));
        assert!(matches!(
            g(2 << 30, 1_000_000),
            Err(ImageError::RootDiskTooSmall { .. })
        ));
    }

    #[test]
    fn allocator_steps_over_superblock_copies_and_ends_a_run_with_its_group() {
        let mut alloc = Alloc {
            next: 0,
            blocks: 3 * GROUP_BLOCKS - 100,
            backup_len: 2,
            size_bytes: 0,
            used: Vec::new(),
        };
        assert_eq!(alloc.run(10).unwrap(), (2, 10));
        alloc.next = GROUP_BLOCKS - 5;
        assert_eq!(alloc.run(100).unwrap(), (GROUP_BLOCKS - 5, 5));
        assert_eq!(alloc.run(100).unwrap(), (GROUP_BLOCKS + 2, 100));
        // Not enough left in the group for the whole of it: the next group, which has no copy.
        alloc.next = 2 * GROUP_BLOCKS - 3;
        assert_eq!(alloc.exact(10).unwrap(), 2 * GROUP_BLOCKS);
        // Runs that touch are one.
        assert_eq!(
            alloc.used,
            [(0, 12), (GROUP_BLOCKS - 5, 107), (2 * GROUP_BLOCKS, 10)]
        );
        alloc.next = alloc.blocks - 1;
        assert_eq!(alloc.run(8).unwrap(), (alloc.blocks - 1, 1));
        assert!(matches!(
            alloc.run(1),
            Err(ImageError::RootDiskTooSmall { .. })
        ));
        assert!(matches!(
            alloc.exact(1),
            Err(ImageError::RootDiskTooSmall { .. })
        ));
    }

    #[test]
    fn set_bits_sets_the_range_and_nothing_else() {
        for (from, to) in [
            (0, 0),
            (0, 1),
            (3, 5),
            (3, 8),
            (3, 9),
            (0, 64),
            (7, 71),
            (8, 24),
            (9, 200),
        ] {
            let mut bits = vec![0u8; 32];
            set_bits(&mut bits, from, to);
            for i in 0..256u64 {
                let set = bits[(i / 8) as usize] >> (i % 8) & 1 == 1;
                assert_eq!(set, (from..to).contains(&i), "bit {i} of {from}..{to}");
            }
            assert_eq!(ones(&bits), to - from);
        }
    }

    #[test]
    fn attribute_names_and_acls_take_ext4s_form() {
        assert_eq!(xattr_index(b"user.a"), (1, b"a".as_slice()));
        assert_eq!(xattr_index(b"system.posix_acl_access"), (2, b"".as_slice()));
        assert_eq!(
            xattr_index(b"system.posix_acl_default"),
            (3, b"".as_slice())
        );
        assert_eq!(
            xattr_index(b"trusted.overlay.opaque"),
            (4, b"overlay.opaque".as_slice())
        );
        assert_eq!(
            xattr_index(b"security.capability"),
            (6, b"capability".as_slice())
        );
        assert_eq!(xattr_index(b"system.other"), (7, b"other".as_slice()));
        assert_eq!(
            xattr_index(b"gnu.translator"),
            (10, b"translator".as_slice())
        );
        assert_eq!(xattr_index(b"odd"), (0, b"odd".as_slice()));

        // user::rw-, user:1000:r--, other::---
        let acl = [
            2u32.to_le_bytes().as_slice(),
            &[1, 0, 6, 0, 0xff, 0xff, 0xff, 0xff],
            &[2, 0, 4, 0, 0xe8, 3, 0, 0],
            &[0x20, 0, 0, 0, 0xff, 0xff, 0xff, 0xff],
        ]
        .concat();
        let disk = [
            1, 0, 0, 0, 1, 0, 6, 0, 2, 0, 4, 0, 0xe8, 3, 0, 0, 0x20, 0, 0, 0,
        ];
        assert_eq!(acl_to_disk(&acl).as_deref(), Some(disk.as_slice()));
        assert_eq!(acl_to_disk(&acl[..acl.len() - 1]), None);
        assert_eq!(acl_to_disk(&[&[1, 0, 0, 0], &acl[4..]].concat()), None);
        assert_eq!(
            acl_to_disk(&[&acl[..4], &[3, 0, 0, 0, 0, 0, 0, 0]].concat()),
            None
        );
    }

    /// `(name index, name, value)` of each entry from `at`, values counted from `base`.
    fn xattr_entries(buf: &[u8], mut at: usize, base: usize) -> Vec<(u8, Vec<u8>, Vec<u8>)> {
        let mut out = Vec::new();
        while buf[at..at + 4] != [0; 4] {
            let name_len = buf[at] as usize;
            let offset = base + u16::from_le_bytes([buf[at + 2], buf[at + 3]]) as usize;
            let size = u32::from_le_bytes(buf[at + 8..at + 12].try_into().unwrap()) as usize;
            out.push((
                buf[at + 1],
                buf[at + 16..at + 16 + name_len].to_vec(),
                buf[offset..offset + size].to_vec(),
            ));
            at += (16 + name_len + 3) & !3;
        }
        out
    }

    #[test]
    fn attributes_fill_the_inode_first_and_a_block_in_the_kernels_search_order() {
        let x = |name: &str, len: usize| ImageXattr::new(name, vec![name.len() as u8; len]);
        let xattrs = [
            x("user.bb", 300),
            x("user.a", 300),
            x("trusted.z", 300),
            x("user.ccc", 9),
            x("security.x", 300),
            x("user.c", 1),
            x("user.zz", 300),
            x("user.aaa", 300),
        ];
        let mut body = [0u8; INODE_SIZE - 128 - EXTRA_ISIZE];
        let block = encode_xattrs(&xattrs, &mut body)
            .expect("encode")
            .expect("a block");

        assert_eq!(body[..4], XATTR_MAGIC.to_le_bytes());
        let inside = xattr_entries(&body, 4, 4);
        assert_eq!(
            inside,
            [
                (1, b"c".to_vec(), vec![6]),
                (1, b"ccc".to_vec(), vec![8; 9])
            ]
        );
        assert_eq!(block[..4], XATTR_MAGIC.to_le_bytes());
        let outside = xattr_entries(&block, 32, 0);
        let order: Vec<(u8, &[u8])> = outside.iter().map(|e| (e.0, e.1.as_slice())).collect();
        // Shorter names first within an index: `zz` before `aaa`.
        assert_eq!(
            order,
            [
                (1, b"a".as_slice()),
                (1, b"bb"),
                (1, b"zz"),
                (1, b"aaa"),
                (4, b"z"),
                (6, b"x")
            ]
        );
        assert!(outside.iter().all(|e| e.2.len() == 300));

        let mut body = [0u8; INODE_SIZE - 128 - EXTRA_ISIZE];
        assert!(
            encode_xattrs(&xattrs[3..4], &mut body)
                .expect("encode")
                .is_none()
        );
        assert!(encode_xattrs(&[x("user.big", 4050)], &mut body).is_err());
    }

    #[test]
    fn attributes_that_fit_some_way_round_are_placed_that_way() {
        // In the block's order `b` comes first and fits the inode, which would leave `aa` and
        // `zzzz` 16 bytes more than a block holds. `aa` in the inode leaves room for the others.
        let x = |name: &str, len: usize| ImageXattr::new(name, vec![b'v'; len]);
        let xattrs = [x("user.aa", 64), x("user.b", 8), x("user.zzzz", 3996)];
        let mut body = [0u8; INODE_SIZE - 128 - EXTRA_ISIZE];
        let block = encode_xattrs(&xattrs, &mut body)
            .expect("encode")
            .expect("a block");
        let names = |entries: Vec<(u8, Vec<u8>, Vec<u8>)>| -> Vec<(Vec<u8>, usize)> {
            entries.into_iter().map(|e| (e.1, e.2.len())).collect()
        };
        assert_eq!(names(xattr_entries(&body, 4, 4)), [(b"aa".to_vec(), 64)]);
        assert_eq!(
            names(xattr_entries(&block, 32, 0)),
            [(b"b".to_vec(), 8), (b"zzzz".to_vec(), 3996)]
        );

        assert_eq!(pick_inside(&[], 88), [false; 0]);
        assert_eq!(
            pick_inside(&[92, 40, 48, 36], 88),
            [false, true, true, false]
        );
        assert_eq!(pick_inside(&[24, 24, 24], 88), [true; 3]);
    }

    #[test]
    fn a_block_with_an_entry_that_hashes_to_zero_has_the_hash_zero() {
        // 31 zero words turn the name's hash half round and the last word cancels it.
        let mut cancels = vec![0u8; 128];
        cancels[124] = b'a';
        assert_eq!(xattr_entry_hash(b"a", &cancels), 0);
        assert_eq!(xattr_entry_hash(b"b", &[0; 128]), 0x62);
        let header = |xattrs: &[ImageXattr]| {
            let mut body = [0u8; INODE_SIZE - 128 - EXTRA_ISIZE];
            let block = encode_xattrs(xattrs, &mut body)
                .expect("encode")
                .expect("a block");
            u32::from_le_bytes(block[12..16].try_into().unwrap())
        };
        let (a, b) = (
            ImageXattr::new("user.a", cancels),
            ImageXattr::new("user.b", vec![0; 128]),
        );
        assert_eq!(header(std::slice::from_ref(&b)), 0x62);
        assert_eq!(header(&[a, b]), 0);
    }

    fn entries(names: &[Vec<u8>]) -> Vec<Entry<'_>> {
        let mut out = Vec::with_capacity(names.len());
        for (i, name) in names.iter().enumerate() {
            out.push(Entry {
                name,
                ino: 100 + i as u32,
                file_type: 1,
                hash: 0,
            });
        }
        out
    }

    /// Two names of one hash, 254 names that sort before them and 300 that sort after: 255
    /// entries of 16 bytes fill a leaf, so the second leaf starts inside the pair's hash.
    fn names_with_a_split_hash(seed: &[u32; 4]) -> (Vec<Vec<u8>>, u32) {
        let mut hashed: Vec<(u32, Vec<u8>)> = (0..400_000)
            .map(|i| format!("n{i:07}").into_bytes())
            .map(|name| (dir_hash(&name, seed), name))
            .collect();
        hashed.sort();
        let pair = (254..hashed.len() - 301)
            .find(|&i| hashed[i].0 == hashed[i + 1].0 && hashed[i - 1].0 != hashed[i].0)
            .expect("two names of one hash");
        let names = hashed[pair - 254..pair + 302]
            .iter()
            .map(|(_, name)| name.clone());
        (names.collect(), hashed[pair].0)
    }

    #[test]
    fn a_leaf_that_starts_inside_one_hash_says_so_in_the_index() {
        let seed = [1, 2, 3, 4];
        let (names, hash) = names_with_a_split_hash(&seed);
        let (blocks, indexed) = build_dir(50, 2, entries(&names), &seed, 0).expect("build");
        assert!(indexed);
        // The root, then three leaves of 255, 255 and 46 entries.
        assert_eq!(blocks.len(), 4 * BS);
        let word = |at: usize| u32::from_le_bytes(blocks[at..at + 4].try_into().unwrap());
        assert_eq!(
            (word(32) & 0xffff, word(32) >> 16),
            (DX_ROOT_LIMIT as u32, 3)
        );
        assert_eq!((word(36), word(40), word(44)), (1, hash + 1, 2));
        assert_eq!(hash & 1, 0);
        assert_eq!(word(48) & 1, 0, "the third leaf starts a hash of its own");
    }

    /// The inode ext4's lookup reaches for a name: at each index level the last entry whose hash
    /// is not above the name's (`dx_probe`), then the leaf, then the next leaf for as long as its
    /// index entry continues the same hash (`ext4_htree_next_block`).
    fn lookup(blocks: &[u8], seed: &[u32; 4], name: &[u8]) -> Option<u32> {
        let word = |at: usize| u32::from_le_bytes(blocks[at..at + 4].try_into().unwrap());
        let count = |index: usize| (word(index) >> 16) as usize;
        let probe = |index: usize, hash: u32| {
            let (mut p, mut q) = (1, count(index) - 1);
            while p <= q {
                let m = p + (q - p) / 2;
                if word(index + 8 * m) > hash {
                    q = m - 1;
                } else {
                    p = m + 1;
                }
            }
            p - 1
        };
        let under = |(index, at): (usize, usize)| word(index + 8 * at + 4) as usize * BS;
        let hash = dir_hash(name, seed);
        let mut frames = vec![(32, probe(32, hash))];
        if blocks[30] == 1 {
            let node = under(frames[0]) + 8;
            frames.push((node, probe(node, hash)));
        }
        loop {
            let leaf = under(*frames.last().unwrap());
            let mut at = leaf;
            while at < leaf + BS {
                let rec = u16::from_le_bytes([blocks[at + 4], blocks[at + 5]]) as usize;
                let len = blocks[at + 6] as usize;
                if word(at) != 0 && &blocks[at + 8..at + 8 + len] == name {
                    return Some(word(at));
                }
                assert!(rec >= 12, "a record of {rec} bytes at {at}");
                at += rec;
            }
            let mut level = frames.len();
            loop {
                level = level.checked_sub(1)?;
                frames[level].1 += 1;
                if frames[level].1 < count(frames[level].0) {
                    break;
                }
            }
            if word(frames[level].0 + 8 * frames[level].1) & !1 != hash {
                return None;
            }
            for lower in level + 1..frames.len() {
                frames[lower] = (under(frames[lower - 1]) + 8, 0);
            }
        }
    }

    #[test]
    fn every_name_is_found_by_the_kernels_walk_of_the_index() {
        let seed = [1, 2, 3, 4];
        // 19 names of 200 bytes fill a leaf: 10,000 make 527 leaves under two index nodes.
        let names: Vec<Vec<u8>> = (0..10_000)
            .map(|i| format!("{i:0200}").into_bytes())
            .collect();
        let (blocks, indexed) = build_dir(50, 2, entries(&names), &seed, 0).expect("build");
        assert!(indexed);
        assert_eq!((blocks[30], blocks.len() / BS), (1, 1 + 2 + 527));
        for (i, name) in names.iter().enumerate() {
            assert_eq!(lookup(&blocks, &seed, name), Some(100 + i as u32), "{i}");
        }
        assert_eq!(
            lookup(&blocks, &seed, format!("{:0200}", 10_000).as_bytes()),
            None
        );

        // One index level, and two names of one hash on either side of a leaf boundary.
        let (names, _) = names_with_a_split_hash(&seed);
        let (blocks, _) = build_dir(50, 2, entries(&names), &seed, 0).expect("build");
        assert_eq!(blocks[30], 0);
        for (i, name) in names.iter().enumerate() {
            assert_eq!(lookup(&blocks, &seed, name), Some(100 + i as u32), "{i}");
        }
        assert_eq!(lookup(&blocks, &seed, b"absent"), None);
    }

    #[cfg(target_os = "linux")]
    mod with_e2fsprogs {
        use std::collections::BTreeMap;
        use std::path::{Path, PathBuf};
        use std::process::Command;

        use rvisor_blob::MemoryStore;

        use super::super::*;
        use super::{entries, names_with_a_split_hash};
        use crate::format::ImageConfig;

        fn tool(name: &str) -> PathBuf {
            let found = ["/usr/sbin", "/sbin", "/usr/bin", "/bin"]
                .iter()
                .map(|dir| Path::new(dir).join(name))
                .find(|path| path.is_file());
            found.unwrap_or_else(|| panic!("{name} not found"))
        }

        /// What `debugfs` computes for the same name and seed; 4 is the unsigned half-MD4.
        fn debugfs_hash(name: &str, seed: &[u8; 16]) -> u32 {
            let hex: String = seed.iter().map(|b| format!("{b:02x}")).collect();
            let uuid = format!(
                "{}-{}-{}-{}-{}",
                &hex[..8],
                &hex[8..12],
                &hex[12..16],
                &hex[16..20],
                &hex[20..]
            );
            let out = Command::new(tool("debugfs"))
                .args(["-R", &format!("dx_hash -h 4 -s {uuid} {name}")])
                .output()
                .expect("debugfs");
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            let value = text
                .split("is 0x")
                .nth(1)
                .unwrap_or_else(|| panic!("{text}"));
            u32::from_str_radix(value.split_whitespace().next().unwrap(), 16).expect("hex")
        }

        #[test]
        fn the_directory_hash_is_the_one_debugfs_computes() {
            let seed: [u8; 16] = std::array::from_fn(|i| (i * 17 + 3) as u8);
            let words = seed_words(&seed);
            let long = "x".repeat(255);
            for name in [
                "a",
                "abc",
                "abcd",
                "lost+found",
                "f0000000",
                "é-ÿ-日本語",
                &"y".repeat(32),
                &"z".repeat(33),
                &long,
            ] {
                assert_eq!(
                    dir_hash(name.as_bytes(), &words),
                    debugfs_hash(name, &seed),
                    "{name}"
                );
            }
            // No seed is the hash's own starting state.
            assert_eq!(dir_hash(b"plain", &[0; 4]), debugfs_hash("plain", &[0; 16]));
        }

        #[test]
        fn a_directory_with_a_leaf_inside_one_hash_passes_the_checker() {
            let params = Ext4Params {
                size_bytes: 16 << 20,
                uuid: [7; 16],
                hash_seed: std::array::from_fn(|i| i as u8 + 1),
                time: 1_700_000_000,
                min_inodes: 0,
            };
            let (names, _) = names_with_a_split_hash(&seed_words(&params.hash_seed));
            let node = |kind, payload| DiskNode {
                kind,
                mode: 0o755,
                uid: 0,
                gid: 0,
                mtime_sec: 1_700_000_000,
                mtime_nsec: 0,
                payload,
                xattrs: Vec::new(),
            };
            let children: BTreeMap<Vec<u8>, usize> = entries(&names)
                .iter()
                .enumerate()
                .map(|(i, e)| (e.name.to_vec(), i + 1))
                .collect();
            let mut nodes = vec![node(InodeKind::Directory, NodePayload::Directory(children))];
            nodes.resize(
                names.len() + 1,
                node(InodeKind::Regular, NodePayload::OverlayRegular(Vec::new())),
            );
            let image = ImageIndex {
                config: ImageConfig::default(),
                refs: Vec::new(),
                inodes: Vec::new(),
                dirents: Vec::new(),
                extents: Vec::new(),
                string_pool: Vec::new(),
                xattrs: BTreeMap::new(),
            };

            struct Dir(PathBuf);
            impl Drop for Dir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            // The guard takes a directory this test created, never one that was there.
            let dir = loop {
                let dir = std::env::temp_dir().join(format!(
                    "rvisor-ext4-unit-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                ));
                match std::fs::create_dir(&dir) {
                    Ok(()) => break Dir(dir),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => panic!("{}: {e}", dir.display()),
                }
            };
            let path = dir.0.join("disk.img");
            let file = File::create_new(&path).expect("create");
            file.set_len(params.size_bytes).expect("size");
            let written = write_ext4(
                &MemoryStore::new(),
                &image,
                &MergedTree { nodes },
                &file,
                &params,
            );
            let fsck = Command::new(tool("e2fsck"))
                .args(["-f", "-n"])
                .arg(&path)
                .output();
            let dump = Command::new(tool("debugfs"))
                .args(["-R", "htree_dump /"])
                .arg(&path)
                .output();
            written.expect("write");
            let fsck = fsck.expect("e2fsck");
            assert!(
                fsck.status.success(),
                "{}",
                String::from_utf8_lossy(&fsck.stdout)
            );
            // The second leaf's entry in the index is the only one marked as continuing a hash.
            let dump = String::from_utf8_lossy(&dump.expect("debugfs").stdout).into_owned();
            let marked: std::collections::BTreeSet<&str> =
                dump.lines().filter(|l| l.contains("(**)")).collect();
            assert_eq!(marked.len(), 1, "{dump}");
            assert!(
                marked.iter().all(|l| l.starts_with("Entry #1:")),
                "{marked:?}"
            );
        }
    }
}
