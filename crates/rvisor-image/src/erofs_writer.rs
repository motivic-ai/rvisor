//! Writes a merged tree as an EROFS image: a read-only lower that every job of an image can
//! share under a private writable upper.
//!
//! Layout, front to back: the superblock's block; every inode in directory order, each followed
//! by its attributes and, where they fit the block, a directory's last block or a symlink's
//! target; the other blocks of directories and symlinks; file data in inode order. Everything
//! before the file data is metadata, in one run. A regular file is uncompressed and contiguous (`FLAT_PLAIN`),
//! which is also what a DAX mount maps. Nothing is compressed, shared between inodes or chunked,
//! and an aligned all-zero 4 KiB of a file is left a hole in the output file.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;

use rvisor_blob::BlobStore;

use crate::error::ImageError;
use crate::ext4_writer::file_type;
use crate::format::{ImageIndex, ImageXattr, InodeKind};
use crate::vivid_disk::{MergedTree, NodePayload, is_all_zero};

const BS: usize = 4096;
const BLOCK: u64 = BS as u64;
const SUPER_OFFSET: usize = 1024;
const MAGIC: u32 = 0xE0F5_E1E2;
/// An inode's number is where it starts, in slots of this many bytes.
const SLOT: u64 = 32;
const INODE_SIZE: u64 = 64;
const DIRENT_SIZE: usize = 12;
const XATTR_HEADER: usize = 12;
/// Bit 0: the 64-byte inode. The data layout is in the bits above it.
const EXTENDED: u16 = 1;
const FLAT_PLAIN: u16 = 0;
const FLAT_INLINE: u16 = 2 << 1;
const NO_BLOCKS: u32 = u32::MAX;
/// The superblock has a checksum; an inode's time is when it was last modified.
const FEATURE_COMPAT: u32 = 0x1 | 0x2;
const OUT_BUF: usize = 4 << 20;
const READ_BUF: usize = 256 << 10;

pub(crate) struct ErofsParams {
    pub uuid: [u8; 16],
    pub time: u32,
}

pub(crate) struct ErofsStats {
    pub size_bytes: u64,
    /// The bytes before the first block of file data.
    pub meta_bytes: u64,
    pub inodes: u64,
    /// Attributes written to the image.
    pub xattrs: u64,
    /// Attributes left out: EROFS has no name index for them, so no guest could read them.
    pub skipped_xattrs: u64,
    pub special_inodes: u64,
}

fn invalid(message: String) -> ImageError {
    ImageError::InvalidFormat(message)
}

/// Buffers writes that mostly follow one another; a short gap is written as zeros.
struct Out<'a> {
    file: &'a File,
    buf: Vec<u8>,
    at: u64,
}

fn write_at(mut file: &File, offset: u64, data: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(data)
}

impl Out<'_> {
    fn put(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        let end = self.at + self.buf.len() as u64;
        if offset >= end && offset - end < BLOCK && self.buf.len() < OUT_BUF {
            self.buf.resize(self.buf.len() + (offset - end) as usize, 0);
        } else if offset != end || self.buf.len() >= OUT_BUF {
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
// Directories
// ---------------------------------------------------------------------------

/// A directory's entries as EROFS keeps them: `.` and `..` among the names, in byte order.
fn dir_entries(
    children: &BTreeMap<Vec<u8>, usize>,
    me: usize,
    parent: usize,
) -> Vec<(&[u8], usize)> {
    let mut entries: Vec<(&[u8], usize)> = Vec::with_capacity(children.len() + 2);
    entries.push((b".", me));
    entries.push((b"..", parent));
    entries.extend(
        children
            .iter()
            .map(|(name, &child)| (name.as_slice(), child)),
    );
    entries.sort_unstable_by_key(|&(name, _)| name);
    entries
}

/// How many entries each block of a directory takes, and the bytes used in each.
///
/// A name ends where the next one starts, at a zero byte or with its block. The last block is
/// cut short, so unless it is full it keeps one zero byte after its last name.
fn dir_blocks(name_lens: impl Iterator<Item = usize>) -> Vec<(usize, usize)> {
    let mut blocks = vec![(0, 0)];
    for len in name_lens {
        let need = DIRENT_SIZE + len;
        if blocks.last().is_some_and(|&(_, used)| used + need > BS) {
            blocks.push((0, 0));
        }
        let last = blocks.last_mut().expect("never empty");
        *last = (last.0 + 1, last.1 + need);
    }
    if let Some(last) = blocks.last_mut().filter(|last| last.1 < BS) {
        last.1 += 1;
    }
    blocks
}

fn dir_size(blocks: &[(usize, usize)], name: &[u8]) -> Result<u64, ImageError> {
    let last = blocks.last().map_or(0, |&(_, used)| used);
    let size = (blocks.len() - 1) as u64 * BLOCK + last as u64;
    // Linux 6.1 erofs_readdir takes the remaining directory size as an unsigned int.
    if size > u64::from(u32::MAX) {
        return Err(invalid(format!(
            "directory {:?} is {size} bytes, more than Linux can enumerate",
            String::from_utf8_lossy(name)
        )));
    }
    Ok(size)
}

fn dir_bytes(entries: &[(&[u8], usize)], kinds: &[InodeKind], nid_of: &[u64]) -> Vec<u8> {
    let blocks = dir_blocks(entries.iter().map(|(name, _)| name.len()));
    let mut out = Vec::with_capacity(blocks.len() * BS);
    let mut entries = entries.iter();
    for (i, &(count, used)) in blocks.iter().enumerate() {
        let start = out.len();
        let mut name_at = count * DIRENT_SIZE;
        let in_block: Vec<_> = entries.by_ref().take(count).collect();
        for &&(name, node) in &in_block {
            out.extend_from_slice(&nid_of[node].to_le_bytes());
            out.extend_from_slice(&(name_at as u16).to_le_bytes());
            out.extend_from_slice(&[file_type(kinds[node]), 0]);
            name_at += name.len();
        }
        for &&(name, _) in &in_block {
            out.extend_from_slice(name);
        }
        let len = if i + 1 == blocks.len() { used } else { BS };
        out.resize(start + len, 0);
    }
    out
}

// ---------------------------------------------------------------------------
// Extended attributes
// ---------------------------------------------------------------------------

/// The name index EROFS stores for a prefix, and the rest of the name; none for a name of no
/// prefix Linux reads from EROFS.
fn xattr_index(name: &[u8]) -> Option<(u8, &[u8])> {
    const WHOLE: [(&[u8], u8); 2] = [
        (b"system.posix_acl_access", 2),
        (b"system.posix_acl_default", 3),
    ];
    const PREFIX: [(&[u8], u8); 3] = [(b"user.", 1), (b"trusted.", 4), (b"security.", 6)];
    if let Some(&(_, index)) = WHOLE.iter().find(|(whole, _)| name == *whole) {
        return Some((index, b""));
    }
    PREFIX
        .iter()
        .find_map(|&(prefix, index)| Some((index, name.strip_prefix(prefix)?)))
}

/// An inode's attributes as they follow it: a header, then each entry on a 4-byte boundary.
/// Empty when none has a name index.
fn encode_xattrs(xattrs: &[ImageXattr]) -> Result<Vec<u8>, ImageError> {
    let mut out = vec![0u8; XATTR_HEADER];
    for xattr in xattrs {
        let Some((index, name)) = xattr_index(&xattr.name) else {
            continue;
        };
        let (Ok(name_len), Ok(value_len)) =
            (u8::try_from(name.len()), u16::try_from(xattr.value.len()))
        else {
            return Err(invalid(format!(
                "attribute {:?} with a value of {} bytes is more than EROFS stores",
                String::from_utf8_lossy(&xattr.name),
                xattr.value.len()
            )));
        };
        out.extend_from_slice(&[name_len, index]);
        out.extend_from_slice(&value_len.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(&xattr.value);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    if out.len() == XATTR_HEADER {
        return Ok(Vec::new());
    }
    if xattr_icount(out.len()) > usize::from(u16::MAX) {
        return Err(invalid(format!(
            "{} bytes of attributes on one inode are more than EROFS stores",
            out.len()
        )));
    }
    Ok(out)
}

/// What the inode records for an attribute area of `len` bytes.
const fn xattr_icount(len: usize) -> usize {
    if len == 0 {
        0
    } else {
        (len - XATTR_HEADER) / 4 + 1
    }
}

// ---------------------------------------------------------------------------
// Placement
// ---------------------------------------------------------------------------

/// Where an inode goes when the inode area is used up to `pos`, and whether `tail` bytes of its
/// data follow it there.
///
/// The inode itself stays within a block, and the data kept with it must end in the block its
/// attributes end in. An inode whose tail fits a fresh block and not this one starts the next.
fn place(pos: u64, xattr_len: u64, tail: u64) -> (u64, bool) {
    let mut at = pos.next_multiple_of(SLOT);
    if at % BLOCK + INODE_SIZE > BLOCK {
        at = at.next_multiple_of(BLOCK);
    }
    let fits = |at: u64| (at + INODE_SIZE + xattr_len) % BLOCK + tail <= BLOCK;
    if tail == 0 {
        (at, false)
    } else if fits(at) {
        (at, true)
    } else if fits(at.next_multiple_of(BLOCK)) {
        (at.next_multiple_of(BLOCK), true)
    } else {
        (at, false)
    }
}

struct Placed {
    node: usize,
    nid: u64,
    size: u64,
    links: u32,
    /// Blocks outside the inode area, and where they start.
    blocks: u32,
    blkaddr: u32,
    /// Whether the last, partial block of the data follows the inode.
    inline: bool,
}

struct Plan {
    placed: Vec<Placed>,
    /// By node; 0 for a node nothing reaches.
    nid_of: Vec<u64>,
    /// By node, for directories.
    parent: Vec<usize>,
    meta_blocks: u64,
    blocks: u64,
}

fn add_name(count: u32) -> Result<u32, ImageError> {
    count
        .checked_add(1)
        .ok_or_else(|| invalid("an inode has more names than EROFS counts".into()))
}

impl Plan {
    fn new(tree: &MergedTree) -> Result<Self, ImageError> {
        let n = tree.nodes.len();
        let (mut names, mut parent, mut seen) = (vec![0u32; n], vec![0usize; n], vec![false; n]);
        // By node, for directories: the size, which is refused here before anything is laid out.
        let mut dir_sizes = vec![0u64; n];
        let mut order = vec![0usize];
        seen[0] = true;
        let mut stack = vec![(0usize, b"/".as_slice())];
        while let Some((dir, name)) = stack.pop() {
            let NodePayload::Directory(children) = &tree.nodes[dir].payload else {
                unreachable!("only directories are stacked");
            };
            let entries = dir_entries(children, dir, parent[dir]);
            let blocks = dir_blocks(entries.iter().map(|(name, _)| name.len()));
            dir_sizes[dir] = dir_size(&blocks, name)?;
            let first = stack.len();
            for (name, &child) in children {
                names[child] = add_name(names[child])?;
                let is_dir = tree.nodes[child].kind == InodeKind::Directory;
                if seen[child] {
                    if is_dir {
                        return Err(invalid(format!(
                            "directory {:?} has a second name",
                            String::from_utf8_lossy(name)
                        )));
                    }
                    continue;
                }
                seen[child] = true;
                order.push(child);
                if is_dir {
                    parent[child] = dir;
                    stack.push((child, name));
                }
            }
            stack[first..].reverse();
        }

        let (mut placed, mut nid_of) = (Vec::with_capacity(order.len()), vec![0u64; n]);
        // The superblock has the first block to itself, so its checksum covers nothing else.
        let mut pos = BLOCK;
        for node in order {
            let disk_node = &tree.nodes[node];
            let (size, tail, blocks, links) = match &disk_node.payload {
                NodePayload::Directory(children) => {
                    let size = dir_sizes[node];
                    let subdirs = children
                        .values()
                        .filter(|&&c| tree.nodes[c].kind == InodeKind::Directory)
                        .count();
                    (size, size % BLOCK, size / BLOCK, 2 + subdirs as u64)
                }
                NodePayload::Symlink(target) if target.len() >= BS => {
                    return Err(invalid(format!(
                        "a symlink target of {} bytes is longer than EROFS stores",
                        target.len()
                    )));
                }
                NodePayload::Symlink(target) => {
                    let len = target.len() as u64;
                    (len, len, 0, u64::from(names[node]))
                }
                NodePayload::ImageRegular { size, .. } => {
                    (*size, 0, size.div_ceil(BLOCK), u64::from(names[node]))
                }
                NodePayload::OverlayRegular(bytes) => {
                    let len = bytes.len() as u64;
                    (len, 0, len.div_ceil(BLOCK), u64::from(names[node]))
                }
                NodePayload::CharDevice { .. }
                | NodePayload::BlockDevice { .. }
                | NodePayload::Fifo => (0, 0, 0, u64::from(names[node])),
            };
            let xattr_len = encode_xattrs(&disk_node.xattrs)?.len() as u64;
            let (at, inline) = place(pos, xattr_len, tail);
            pos = at + INODE_SIZE + xattr_len + if inline { tail } else { 0 };
            let blocks = blocks + u64::from(tail > 0 && !inline);
            nid_of[node] = at / SLOT;
            placed.push(Placed {
                node,
                nid: at / SLOT,
                size,
                links: u32::try_from(links)
                    .map_err(|_| invalid("an inode has more names than EROFS counts".into()))?,
                blocks: u32::try_from(blocks)
                    .map_err(|_| invalid("a file is larger than EROFS maps".into()))?,
                blkaddr: NO_BLOCKS,
                inline,
            });
        }

        let mut next = pos.div_ceil(BLOCK);
        let mut meta_blocks = next;
        for metadata in [true, false] {
            for p in &mut placed {
                let is_metadata = matches!(
                    tree.nodes[p.node].kind,
                    InodeKind::Directory | InodeKind::Symlink
                );
                if is_metadata == metadata && p.blocks > 0 {
                    p.blkaddr = u32::try_from(next).unwrap_or(NO_BLOCKS);
                    next += u64::from(p.blocks);
                }
            }
            if metadata {
                meta_blocks = next;
            }
        }
        if next >= u64::from(NO_BLOCKS) {
            return Err(invalid(format!(
                "{next} blocks are more than an EROFS image addresses"
            )));
        }
        Ok(Self {
            placed,
            nid_of,
            parent,
            meta_blocks,
            blocks: next,
        })
    }
}

// ---------------------------------------------------------------------------
// The image
// ---------------------------------------------------------------------------

fn superblock(params: &ErofsParams, root_nid: u64, inodes: u64, blocks: u64) -> [u8; BS] {
    let mut block = [0u8; BS];
    let sb = &mut block[SUPER_OFFSET..];
    sb[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    sb[8..12].copy_from_slice(&FEATURE_COMPAT.to_le_bytes());
    sb[12] = BS.trailing_zeros() as u8;
    sb[14..16].copy_from_slice(&(root_nid as u16).to_le_bytes());
    sb[16..24].copy_from_slice(&inodes.to_le_bytes());
    sb[24..32].copy_from_slice(&u64::from(params.time).to_le_bytes());
    sb[36..40].copy_from_slice(&(blocks as u32).to_le_bytes());
    sb[48..64].copy_from_slice(&params.uuid);
    // CRC-32C from all ones with no inversion at the end, over the block from the superblock
    // on with this field zero.
    let checksum = !crc32c::crc32c(sb);
    sb[4..8].copy_from_slice(&checksum.to_le_bytes());
    block
}

/// The length in bytes that the superblock of `file` gives, if it is an EROFS image with `uuid`.
pub(crate) fn image_bytes_of(file: &File, uuid: &[u8; 16]) -> io::Result<Option<u64>> {
    let mut sb = [0u8; 64];
    match file.read_exact_at(&mut sb, SUPER_OFFSET as u64) {
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        read => read?,
    }
    if sb[0..4] != MAGIC.to_le_bytes() || sb[48..64] != *uuid {
        return Ok(None);
    }
    let blocks = u32::from_le_bytes([sb[36], sb[37], sb[38], sb[39]]);
    Ok(Some(u64::from(blocks) * BLOCK))
}

const fn encode_dev(major: u32, minor: u32) -> u32 {
    (minor & 0xff) | (major << 8) | ((minor & !0xff) << 12)
}

pub(crate) fn write_erofs<S: BlobStore + ?Sized>(
    store: &S,
    image: &ImageIndex,
    tree: &MergedTree,
    out: &File,
    params: &ErofsParams,
) -> Result<ErofsStats, ImageError> {
    let plan = Plan::new(tree)?;
    let kinds: Vec<InodeKind> = tree.nodes.iter().map(|n| n.kind).collect();
    let mut stats = ErofsStats {
        size_bytes: plan.blocks * BLOCK,
        meta_bytes: plan.meta_blocks * BLOCK,
        inodes: plan.placed.len() as u64,
        xattrs: 0,
        skipped_xattrs: 0,
        special_inodes: 0,
    };
    let mut disk = Out {
        file: out,
        buf: Vec::with_capacity(OUT_BUF + READ_BUF),
        at: 0,
    };

    for (i, p) in plan.placed.iter().enumerate() {
        let node = &tree.nodes[p.node];
        let stored = node
            .xattrs
            .iter()
            .filter(|x| xattr_index(&x.name).is_some());
        let stored = stored.count() as u64;
        stats.xattrs += stored;
        stats.skipped_xattrs += node.xattrs.len() as u64 - stored;
        stats.special_inodes += u64::from(node.is_special());
        let xattrs = encode_xattrs(&node.xattrs)?;
        let data = match &node.payload {
            NodePayload::Directory(children) => {
                let entries = dir_entries(children, p.node, plan.parent[p.node]);
                dir_bytes(&entries, &kinds, &plan.nid_of)
            }
            NodePayload::Symlink(target) => target.clone(),
            _ => Vec::new(),
        };
        let unit = match node.payload {
            NodePayload::CharDevice { major, minor }
            | NodePayload::BlockDevice { major, minor } => encode_dev(major, minor),
            NodePayload::Fifo => 0,
            _ => p.blkaddr,
        };

        let mut inode = [0u8; INODE_SIZE as usize];
        let layout = if p.inline { FLAT_INLINE } else { FLAT_PLAIN };
        inode[0..2].copy_from_slice(&(EXTENDED | layout).to_le_bytes());
        inode[2..4].copy_from_slice(&(xattr_icount(xattrs.len()) as u16).to_le_bytes());
        inode[4..6].copy_from_slice(&(node.full_mode() as u16).to_le_bytes());
        inode[8..16].copy_from_slice(&p.size.to_le_bytes());
        inode[16..20].copy_from_slice(&unit.to_le_bytes());
        inode[20..24].copy_from_slice(&(i as u32 + 1).to_le_bytes());
        inode[24..28].copy_from_slice(&node.uid.to_le_bytes());
        inode[28..32].copy_from_slice(&node.gid.to_le_bytes());
        inode[32..40].copy_from_slice(&node.mtime_sec.to_le_bytes());
        inode[40..44].copy_from_slice(&node.mtime_nsec.to_le_bytes());
        inode[44..48].copy_from_slice(&p.links.to_le_bytes());

        let at = p.nid * SLOT;
        disk.put(at, &inode)?;
        disk.put(at + INODE_SIZE, &xattrs)?;
        let outside = if p.inline {
            let outside = data.len() - (p.size % BLOCK) as usize;
            disk.put(at + INODE_SIZE + xattrs.len() as u64, &data[outside..])?;
            outside
        } else {
            data.len()
        };
        if outside > 0 {
            // Past the inode area: written at once, so the run of inodes stays one stream.
            write_at(out, u64::from(p.blkaddr) * BLOCK, &data[..outside])?;
        }
    }

    let mut scratch = vec![0u8; READ_BUF];
    for p in &plan.placed {
        let base = u64::from(p.blkaddr) * BLOCK;
        // An image that loaded has no extent past its file's size.
        let mut put = |mut offset: u64, mut data: &[u8]| -> Result<(), ImageError> {
            while !data.is_empty() {
                let n = (BS - (offset % BLOCK) as usize).min(data.len());
                if !is_all_zero(&data[..n]) {
                    disk.put(base + offset, &data[..n])?;
                }
                offset += n as u64;
                data = &data[n..];
            }
            Ok(())
        };
        match &tree.nodes[p.node].payload {
            NodePayload::ImageRegular { image_inode, .. } => {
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
                        put(extent.file_offset + done as u64, &scratch[..n])?;
                        done += n;
                    }
                }
            }
            NodePayload::OverlayRegular(bytes) => put(0, bytes)?,
            _ => {}
        }
    }
    disk.flush()?;

    let root_nid = plan.placed[0].nid;
    write_at(
        out,
        0,
        &superblock(params, root_nid, stats.inodes, plan.blocks),
    )?;
    out.set_len(stats.size_bytes)?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dots_sort_among_the_names_by_byte() {
        let children: BTreeMap<Vec<u8>, usize> = [&b"!"[..], b"-", b".a", b"a"]
            .iter()
            .enumerate()
            .map(|(i, name)| (name.to_vec(), i + 2))
            .collect();
        let names: Vec<&[u8]> = dir_entries(&children, 0, 1)
            .iter()
            .map(|&(name, _)| name)
            .collect();
        assert_eq!(names, [&b"!"[..], b"-", b".", b"..", b".a", b"a"]);
    }

    #[test]
    fn a_directory_block_takes_what_fits_and_the_last_one_ends_in_a_zero() {
        // 27 bytes for `.` and `..`, then 20 a name: 203 names fill 4087 bytes, the next starts
        // a block.
        let lens = |n: usize| [1usize, 2].into_iter().chain(std::iter::repeat_n(8, n));
        assert_eq!(dir_blocks(lens(0)), [(2, 28)]);
        assert_eq!(dir_size(&dir_blocks(lens(0)), b"/").unwrap(), 28);
        assert_eq!(dir_blocks(lens(203)), [(205, 4088)]);
        assert_eq!(dir_blocks(lens(204)), [(205, 4087), (1, 21)]);
        assert_eq!(dir_size(&dir_blocks(lens(204)), b"/").unwrap(), 4096 + 21);
        // A last block that is exactly full has no room for the zero and needs none.
        let full = [1usize, 2, 17]
            .into_iter()
            .chain(std::iter::repeat_n(8, 202));
        let blocks = dir_blocks(full);
        assert_eq!(blocks, [(205, 4096)]);
        assert_eq!(dir_size(&blocks, b"/").unwrap(), 4096);
    }

    #[test]
    fn directory_packing_stops_at_the_kernels_32_bit_size_limit() {
        // Sixteen 244-byte names fill a block. Vary only the last name in the last block.
        let pack = |last| {
            let lens = std::iter::repeat_n(244, (1 << 24) - 1).chain([last]);
            dir_size(&dir_blocks(lens), b"many")
        };
        assert_eq!(pack(242).unwrap(), u64::from(u32::MAX));
        assert!(matches!(pack(243), Err(ImageError::InvalidFormat(m)) if m.contains("many")));
    }

    #[test]
    fn a_name_count_past_u32_is_refused() {
        assert_eq!(add_name(u32::MAX - 1).unwrap(), u32::MAX);
        assert!(matches!(
            add_name(u32::MAX),
            Err(ImageError::InvalidFormat(_))
        ));
    }

    #[test]
    fn directory_bytes_name_each_entry_from_its_blocks_start() {
        let children: BTreeMap<Vec<u8>, usize> = (0..300usize)
            .map(|i| (format!("f{i:07}").into_bytes(), i + 1))
            .collect();
        let entries = dir_entries(&children, 0, 0);
        let kinds = vec![InodeKind::Directory]
            .into_iter()
            .chain(std::iter::repeat_n(InodeKind::Regular, 300))
            .collect::<Vec<_>>();
        let nid_of: Vec<u64> = (0..301).map(|i| 1000 + i).collect();
        let bytes = dir_bytes(&entries, &kinds, &nid_of);
        // 205 entries in the first block (4087 bytes, padded), 97 in the second and a zero.
        assert_eq!(bytes.len(), 4096 + 97 * 20 + 1);
        assert!(bytes[4087..4096].iter().all(|&b| b == 0));
        let second = &bytes[4096..];
        assert_eq!(u16::from_le_bytes([second[8], second[9]]) as usize, 97 * 12);
        assert_eq!(&second[97 * 12..97 * 12 + 8], b"f0000203");
        assert_eq!(u64::from_le_bytes(second[..8].try_into().unwrap()), 1204);
        assert_eq!(second[10], 1);
        assert_eq!(*second.last().unwrap(), 0);
        // `.` and `..` lead the first block and are directories.
        assert_eq!(&bytes[205 * 12..205 * 12 + 3], b"...");
        assert_eq!((bytes[10], bytes[22]), (2, 2));
    }

    #[test]
    fn an_inode_stays_in_a_block_and_its_tail_ends_where_its_attributes_do() {
        // No tail: the next slot.
        assert_eq!(place(4096 + 70, 0, 0), (4096 + 96, false));
        // Sixty-four bytes do not fit the last slot of a block.
        assert_eq!(place(8192 - 32, 0, 0), (8192, false));
        // A tail that fits follows the inode; one that only fits a fresh block starts it.
        assert_eq!(place(4096, 0, 4032), (4096, true));
        assert_eq!(place(4096 + 64, 0, 4032), (8192, true));
        // One that fits no block goes outside, and the inode stays where it was.
        assert_eq!(place(4096 + 64, 0, 4033), (4096 + 64, false));
        // Attributes that end on a block's last byte leave the next block whole for the tail.
        assert_eq!(place(4096, 4032, 4096 - 1), (4096, true));
        assert_eq!(place(4096, 4032 + 4, 4096 - 1), (4096, false));
    }

    #[test]
    fn attributes_take_a_prefix_index_and_align_to_four_bytes() {
        assert_eq!(xattr_index(b"user.a"), Some((1, &b"a"[..])));
        assert_eq!(xattr_index(b"system.posix_acl_access"), Some((2, &b""[..])));
        assert_eq!(
            xattr_index(b"system.posix_acl_default"),
            Some((3, &b""[..]))
        );
        assert_eq!(
            xattr_index(b"trusted.overlay.opaque"),
            Some((4, &b"overlay.opaque"[..]))
        );
        assert_eq!(
            xattr_index(b"security.capability"),
            Some((6, &b"capability"[..]))
        );
        assert_eq!(xattr_index(b"system.other"), None);

        assert!(encode_xattrs(&[]).unwrap().is_empty());
        let body = encode_xattrs(&[
            ImageXattr::new(&b"user.ab"[..], &b"xyz"[..]),
            ImageXattr::new(&b"security.capability"[..], &b"1234"[..]),
        ])
        .unwrap();
        let mut expected = vec![0u8; 12];
        expected.extend_from_slice(&[2, 1, 3, 0]);
        expected.extend_from_slice(b"abxyz\0\0\0");
        expected.extend_from_slice(&[10, 6, 4, 0]);
        expected.extend_from_slice(b"capability1234\0\0");
        assert_eq!(body, expected);
        assert_eq!(xattr_icount(body.len()), 1 + (12 + 20) / 4);
        assert_eq!(xattr_icount(0), 0);

        let long = ImageXattr::new(&b"user.a"[..], vec![0u8; 65536]);
        assert!(encode_xattrs(&[long]).is_err());
    }

    #[test]
    fn device_numbers_take_the_kernels_new_encoding() {
        assert_eq!(encode_dev(1, 3), 0x103);
        assert_eq!(encode_dev(259, 0x12345), 0x1231_0345);
    }

    #[test]
    fn the_superblock_checksum_is_the_kernels() {
        let params = ErofsParams {
            uuid: [7; 16],
            time: 1_700_000_000,
        };
        let block = superblock(&params, 128, 3, 9);
        let mut zeroed = block[SUPER_OFFSET..].to_vec();
        let stored = u32::from_le_bytes(zeroed[4..8].try_into().unwrap());
        zeroed[4..8].fill(0);
        // Bit by bit: the register starts all ones and is not inverted at the end.
        let mut crc = !0u32;
        for byte in zeroed {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0x82F6_3B78 & 0u32.wrapping_sub(crc & 1));
            }
        }
        assert_eq!(stored, crc);
        assert_eq!(&block[SUPER_OFFSET..SUPER_OFFSET + 4], &MAGIC.to_le_bytes());
        assert_eq!(block[SUPER_OFFSET + 12], 12);
        assert_eq!(
            &block[SUPER_OFFSET + 14..SUPER_OFFSET + 16],
            &128u16.to_le_bytes()
        );
    }
}
