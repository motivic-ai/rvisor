#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

//! The read-only EROFS lower of a root and the empty ext4 upper that goes over it.
//!
//! The lower is read back here by a reader written from the kernel's (`fs/erofs` of Linux 6.1):
//! a name is found by the same two binary searches, with a name's end where the kernel takes it
//! to be. Where erofs-utils is installed, `fsck.erofs` and `dump.erofs` look at the image too.

use std::cmp::Ordering;
use std::fs;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Barrier;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::thread;
use std::time::{Duration, SystemTime};

use rvisor_blob::{BlobId, LocalDirStore};
use rvisor_image::{
    EvictRootLowersStats, ImageError, ROOT_LOWER_ALIGN, RootLower, RootLowerCacheOptions,
    XATTR_SECURITY_CAPABILITY, build_root_lower, build_root_upper, ensure_root_lower,
    ensure_root_lower_with_options, evict_root_lowers, root_lower_key,
};

#[allow(dead_code)]
#[path = "support/vivid_images.rs"]
mod vivid_images;
use vivid_images::{ImageTreeBuilder, NodeSpec, build_rich_image};

const BS: usize = 4096;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-lower-{label}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

// ---------------------------------------------------------------------------
// A reader after the kernel's
// ---------------------------------------------------------------------------

struct Erofs {
    img: fs::File,
    root: u64,
    inodes: u64,
    blocks: u64,
}

#[derive(Clone, Debug)]
struct Inode {
    nid: u64,
    layout: u16,
    xattr_len: usize,
    mode: u16,
    size: u64,
    unit: u32,
    uid: u32,
    gid: u32,
    mtime: i64,
    nsec: u32,
    links: u32,
}

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

impl Erofs {
    /// `erofs_read_superblock`.
    fn open(path: &Path) -> Self {
        let img = fs::File::open(path).expect("open image");
        let mut block = [0; BS];
        img.read_exact_at(&mut block, 0).unwrap();
        let sb = &block[1024..];
        assert_eq!(le32(sb, 0), 0xE0F5_E1E2, "magic");
        let mut zeroed = sb.to_vec();
        zeroed[4..8].fill(0);
        assert_eq!(le32(sb, 4), !crc32c::crc32c(&zeroed), "superblock checksum");
        assert_eq!(le32(sb, 8), 0x3, "sb_chksum and mtime");
        assert_eq!((sb[12], sb[13]), (12, 0), "4 KiB blocks, no extra slots");
        // The file ends at the next 2 MiB after the file system's last block.
        let used = u64::from(le32(sb, 36)) * BS as u64;
        let len = img.metadata().unwrap().len();
        assert_eq!(used.next_multiple_of(2 << 20), len, "blocks");
        let mut padding = vec![0; (len - used) as usize];
        img.read_exact_at(&mut padding, used).unwrap();
        assert!(padding.iter().all(|&b| b == 0));
        assert_eq!((le32(sb, 40), le32(sb, 44)), (0, 0), "meta and xattr start");
        assert_eq!(le32(sb, 80), 0, "no incompatible feature");
        assert!(sb[84..128].iter().all(|&b| b == 0));
        Self {
            root: u64::from(le16(sb, 14)),
            inodes: le64(sb, 16),
            blocks: u64::from(le32(sb, 36)),
            img,
        }
    }

    /// `erofs_read_inode`, for the 64-byte form.
    fn inode(&self, nid: u64) -> Inode {
        let at = nid as usize * 32;
        assert!(at % BS + 64 <= BS, "inode {nid} crosses a block");
        let mut bytes = [0; 64];
        self.img.read_exact_at(&mut bytes, at as u64).unwrap();
        let b = &bytes;
        let format = le16(b, 0);
        assert_eq!(format & 1, 1, "extended inode");
        assert_eq!(format >> 4, 0, "unknown format bits");
        let icount = usize::from(le16(b, 2));
        assert!(b[6..8].iter().chain(&b[48..64]).all(|&x| x == 0));
        Inode {
            nid,
            layout: format >> 1,
            xattr_len: if icount == 0 {
                0
            } else {
                12 + 4 * (icount - 1)
            },
            mode: le16(b, 4),
            size: le64(b, 8),
            unit: le32(b, 16),
            uid: le32(b, 24),
            gid: le32(b, 28),
            mtime: le64(b, 32) as i64,
            nsec: le32(b, 40),
            links: le32(b, 44),
        }
    }

    /// `erofs_map_blocks_flatmode`: where the block of `inode` at `block` starts.
    fn block_at(&self, inode: &Inode, block: usize) -> usize {
        let blocks = (inode.size as usize).div_ceil(BS);
        let inline = inode.layout == 2;
        assert!(inode.layout == 0 || inline, "layout {}", inode.layout);
        assert!(block < blocks);
        if block < blocks - usize::from(inline) {
            return inode.unit as usize * BS + block * BS;
        }
        let at = inode.nid as usize * 32 + 64 + inode.xattr_len;
        let len = inode.size as usize - block * BS;
        assert!(at % BS + len <= BS, "inline data crosses a block");
        at
    }

    fn block(&self, inode: &Inode, block: usize) -> [u8; BS] {
        let mut bytes = [0; BS];
        let len = (inode.size as usize - block * BS).min(BS);
        self.img
            .read_exact_at(&mut bytes[..len], self.block_at(inode, block) as u64)
            .unwrap();
        bytes
    }

    fn data(&self, inode: &Inode) -> Vec<u8> {
        let mut out = Vec::with_capacity(inode.size as usize);
        for block in 0..(inode.size as usize).div_ceil(BS) {
            let len = (inode.size as usize - block * BS).min(BS);
            out.extend_from_slice(&self.block(inode, block)[..len]);
        }
        out
    }

    /// `erofs_dirnamecmp`: the name on disk ends at the next offset or the first zero.
    fn name_cmp(name: &[u8], on_disk: &[u8]) -> Ordering {
        let end = on_disk
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(on_disk.len());
        name.cmp(&on_disk[..end])
    }

    fn dirent(block: &[u8], i: usize) -> (u64, usize, u8) {
        let at = i * 12;
        (
            le64(block, at),
            usize::from(le16(block, at + 8)),
            block[at + 10],
        )
    }

    /// `erofs_namei`: `erofs_find_target_block`, then `find_target_dirent`.
    fn lookup(&self, dir: &Inode, name: &[u8]) -> Option<(u64, u8)> {
        let entry = |block: &[u8], i| {
            let (nid, off, kind) = Self::dirent(block, i);
            (nid, off & (BS - 1), kind)
        };
        let (mut head, mut back) = (0isize, (dir.size as usize).div_ceil(BS) as isize - 1);
        let mut candidate = None;
        while head <= back {
            let mid = head + (back - head) / 2;
            let block = self.block(dir, mid as usize);
            let nameoff = entry(&block, 0).1;
            let count = nameoff / 12;
            assert!(count > 0, "corrupted dir block");
            let end = if count == 1 { BS } else { entry(&block, 1).1 };
            match Self::name_cmp(name, &block[nameoff..end]) {
                Ordering::Less => back = mid - 1,
                Ordering::Equal => {
                    let (nid, _, kind) = entry(&block, 0);
                    return Some((nid, kind));
                }
                Ordering::Greater => {
                    candidate = Some((block, count));
                    head = mid + 1;
                }
            }
        }
        let (block, count) = candidate?;
        let (mut head, mut back) = (1isize, count as isize - 1);
        while head <= back {
            let mid = (head + (back - head) / 2) as usize;
            let (nid, nameoff, kind) = entry(&block, mid);
            let end = if mid >= count - 1 {
                BS
            } else {
                entry(&block, mid + 1).1
            };
            match Self::name_cmp(name, &block[nameoff..end]) {
                Ordering::Equal => return Some((nid, kind)),
                Ordering::Greater => head = mid as isize + 1,
                Ordering::Less => back = mid as isize - 1,
            }
        }
        None
    }

    /// `erofs_readdir` and `erofs_fill_dentries`.
    fn readdir(&self, dir: &Inode) -> Vec<(Vec<u8>, u64, u8)> {
        let mut out = Vec::new();
        for i in 0..(dir.size as usize).div_ceil(BS) {
            let block = self.block(dir, i);
            let maxsize = ((dir.size - (i * BS) as u64) as u32).min(BS as u32) as usize;
            let first = Self::dirent(&block, 0).1;
            assert!(
                first != 0 && first < BS && first.is_multiple_of(12),
                "de[0].nameoff"
            );
            let count = first / 12;
            for k in 0..count {
                let (nid, nameoff, kind) = Self::dirent(&block, k);
                let len = if k + 1 < count {
                    Self::dirent(&block, k + 1).1 - nameoff
                } else {
                    assert!(maxsize > nameoff, "bogus dirent");
                    let rest = &block[nameoff..maxsize];
                    rest.iter().position(|&b| b == 0).unwrap_or(rest.len())
                };
                assert!(
                    (1..=255).contains(&len) && nameoff + len <= maxsize,
                    "bogus dirent"
                );
                out.push((block[nameoff..nameoff + len].to_vec(), nid, kind));
            }
        }
        out
    }

    /// The attributes after an inode: `(name index, name, value)`.
    fn xattrs(&self, inode: &Inode) -> Vec<(u8, Vec<u8>, Vec<u8>)> {
        if inode.xattr_len == 0 {
            return Vec::new();
        }
        assert!(inode.xattr_len > 12, "a header and nothing else");
        let start = inode.nid as usize * 32 + 64;
        let mut body = vec![0; inode.xattr_len];
        self.img.read_exact_at(&mut body, start as u64).unwrap();
        assert!(body[..12].iter().all(|&b| b == 0), "no shared attributes");
        let (mut at, mut out) = (12, Vec::new());
        while at < body.len() {
            let (name_len, index) = (usize::from(body[at]), body[at + 1]);
            let value_len = usize::from(le16(&body, at + 2));
            let name = body[at + 4..at + 4 + name_len].to_vec();
            let value = body[at + 4 + name_len..at + 4 + name_len + value_len].to_vec();
            out.push((index, name, value));
            at += (4 + name_len + value_len).next_multiple_of(4);
        }
        assert_eq!(at, body.len());
        out
    }

    fn at(&self, path: &str) -> Inode {
        let mut inode = self.inode(self.root);
        for name in path.split('/').filter(|c| !c.is_empty()) {
            let (nid, _) = self
                .lookup(&inode, name.as_bytes())
                .unwrap_or_else(|| panic!("{name} of {path} not found"));
            inode = self.inode(nid);
        }
        inode
    }
}

fn lower_of(
    tmp: &TempDir,
    build: impl FnOnce(&LocalDirStore, &mut ImageTreeBuilder),
) -> (PathBuf, rvisor_image::RootLowerStats) {
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let mut b = ImageTreeBuilder::new();
    build(&store, &mut b);
    let (image_id, _) = b.finish(&store);
    let out = tmp.path.join("lower.erofs");
    let stats = build_root_lower(&store, &image_id, &out).expect("build_root_lower");
    (out, stats)
}

fn tool(name: &str) -> Option<PathBuf> {
    ["/usr/bin", "/usr/sbin", "/bin", "/sbin", "/usr/local/bin"]
        .iter()
        .map(|dir| Path::new(dir).join(name))
        .find(|p| p.is_file())
}

/// `fsck.erofs` over the image, reading every file's data. Says so when it is not installed.
fn fsck(image: &Path) {
    let Some(fsck) = tool("fsck.erofs") else {
        eprintln!("SKIPPED fsck.erofs: erofs-utils is not installed");
        return;
    };
    let out = Command::new(fsck)
        .arg("--extract")
        .arg(image)
        .output()
        .expect("spawn fsck.erofs");
    assert!(
        out.status.success(),
        "fsck.erofs --extract failed ({}):\n{}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn rich_image_attributes_content_links_devices_xattrs_and_mtimes() {
    let tmp = TempDir::new("rich");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let (image_id, _, big_bytes) = build_rich_image(&store);
    let out = tmp.path.join("rich.erofs");
    let stats = build_root_lower(&store, &image_id, &out).expect("build_root_lower");
    let meta = fs::metadata(&out).unwrap();
    assert_eq!(stats.size_bytes, meta.len());
    assert_eq!(stats.allocated_bytes, meta.blocks() * 512);
    assert_eq!(stats.lower_key, root_lower_key(&image_id));
    assert_eq!(
        fs::read_dir(&tmp.path).unwrap().count(),
        2,
        "the store and the image, and no temporary file"
    );
    fsck(&out);

    let fs_ = Erofs::open(&out);
    assert_eq!(fs_.inodes, stats.inode_count);
    assert_eq!((stats.xattr_count, stats.special_inode_count), (6, 3));
    assert_eq!(
        stats.file_bytes,
        15 + big_bytes.len() as u64 + (2 << 20) + 23 + 4
    );

    let root = fs_.inode(fs_.root);
    assert_eq!((root.mode, root.mtime), (0o040_755, 1_700_000_000));
    // `.`, `..`, one more for each of dev, etc, hard, opt and var, and for the added proc, run
    // and sys.
    assert_eq!(root.links, 10);

    let etc_app = fs_.at("/etc/app");
    assert_eq!(etc_app.mode, 0o040_750);
    assert_eq!((etc_app.uid, etc_app.gid), (100, 200));
    assert_eq!((etc_app.mtime, etc_app.nsec), (315_532_800, 0));
    assert_eq!(
        fs_.xattrs(&etc_app),
        [(1, b"dir.tag".to_vec(), b"nested-dir-value".to_vec())]
    );
    assert_eq!(fs_.at("/var/tmp").mode, 0o041_777);
    assert_eq!(fs_.at("/var/shared").mode, 0o042_750);
    assert_eq!(fs_.at("/var").links, 4);
    let restricted = fs_.at("/opt/restricted");
    assert_eq!(
        (restricted.mode, restricted.uid, restricted.gid),
        (0o040_000, 1234, 5678)
    );
    let secret = fs_.at("/opt/restricted/secret");
    assert_eq!(secret.mode, 0o100_000);
    assert_eq!(fs_.data(&secret), b"inside-0000-dir");

    let empty = fs_.at("/empty");
    assert_eq!((empty.size, empty.mtime, empty.layout), (0, 0, 0));
    assert_eq!(fs_.at("/pre_epoch").mtime, -1);

    // A regular file is one run of blocks after all metadata, whatever its size.
    let big = fs_.at("/big.bin");
    assert_eq!((big.mode, big.uid, big.gid), (0o100_640, 1000, 1000));
    assert_eq!(big.layout, 0);
    assert!(u64::from(big.unit) * BS as u64 >= stats.meta_bytes);
    assert_eq!(fs_.data(&big), big_bytes);
    assert_eq!(secret.layout, 0);
    assert!(u64::from(secret.unit) * BS as u64 >= stats.meta_bytes);

    // Two megabytes of zeros take their blocks of the image and none of the file.
    let zeros = fs_.at("/zeros.bin");
    assert_eq!(zeros.size, 2 << 20);
    assert!(fs_.data(&zeros).iter().all(|&b| b == 0));
    assert!(
        stats.allocated_bytes + (2 << 20) <= stats.size_bytes,
        "allocated={} size={}",
        stats.allocated_bytes,
        stats.size_bytes
    );

    // A symlink's target follows its inode and its attributes.
    let short = fs_.at("/short.lnk");
    assert_eq!((short.mode, short.uid, short.gid), (0o120_777, 42, 43));
    assert_eq!((short.layout, fs_.data(&short)), (2, b"/empty".to_vec()));
    assert_eq!(
        fs_.xattrs(&short),
        [(1, b"sym.tag".to_vec(), b"short-sym".to_vec())]
    );
    let long = format!("/etc/app/{}", "target_segment_".repeat(6));
    assert_eq!(fs_.data(&fs_.at("/long.lnk")), long.as_bytes());

    let (a, b) = (fs_.at("/hard/a"), fs_.at("/hard/b"));
    assert_eq!((a.nid, a.links), (b.nid, 2));
    assert_eq!((a.mode, a.uid, a.gid), (0o104_755, 100_000, 200_000));
    assert_eq!((a.mtime, a.nsec), (4_102_444_800, 123_456_789));
    assert_eq!(fs_.data(&b), b"shared-hardlink-payload");
    let cap = XATTR_SECURITY_CAPABILITY
        .strip_prefix(b"security.")
        .unwrap();
    let mut expected_cap = vec![0x01, 0x00, 0x00, 0x02, 0x00, 0x20, 0x00, 0x00];
    expected_cap.resize(20, 0);
    assert_eq!(
        fs_.xattrs(&a),
        [
            (6, cap.to_vec(), expected_cap),
            (
                1,
                b"rvisor.meta".to_vec(),
                b"val\x00with\xffbinary".to_vec()
            ),
        ]
    );

    let (pipe_a, pipe_b) = (fs_.at("/dev/pipe_a"), fs_.at("/dev/pipe_b"));
    assert_eq!(
        (pipe_a.nid, pipe_a.links, pipe_a.mode),
        (pipe_b.nid, 2, 0o010_640)
    );
    assert_eq!(
        fs_.xattrs(&pipe_a),
        [(1, b"fifo.tag".to_vec(), b"fifo-val".to_vec())]
    );
    let null = fs_.at("/dev/null");
    assert_eq!((null.mode, null.unit, null.gid), (0o020_666, 0x103, 5));
    let loop0 = fs_.at("/dev/loop0");
    assert_eq!((loop0.mode, loop0.unit), (0o060_660, 0x700));

    // What a directory lists: itself and its parent among the names, in byte order, with types.
    let dev = fs_.at("/dev");
    let listed: Vec<(Vec<u8>, u64, u8)> = fs_.readdir(&dev);
    assert_eq!(
        listed,
        [
            (b".".to_vec(), dev.nid, 2),
            (b"..".to_vec(), fs_.root, 2),
            (b"loop0".to_vec(), loop0.nid, 4),
            (b"null".to_vec(), null.nid, 3),
            (b"pipe_a".to_vec(), pipe_a.nid, 5),
            (b"pipe_b".to_vec(), pipe_a.nid, 5),
        ]
    );
    assert_eq!(fs_.lookup(&fs_.inode(fs_.root), b"short.lnk").unwrap().1, 7);
    assert_eq!(fs_.lookup(&fs_.inode(fs_.root), b"big.bin").unwrap().1, 1);
}

/// Names that sort around `.` and `..`, and names that are prefixes of one another.
fn awkward_names() -> Vec<Vec<u8>> {
    [
        &b"!"[..],
        b"-",
        b"-a",
        b".a",
        b"..a",
        b"...",
        b"0",
        b"a",
        b"a.",
        b"aa",
        b"aaa",
        b"a\x7f",
        b"~",
        b"\xc3\xa9",
        b"\xff",
    ]
    .iter()
    .map(|name| name.to_vec())
    .collect()
}

#[test]
fn every_name_is_found_where_the_kernel_looks_and_no_other_is() {
    // Directories of every shape: entries that end short of a block, on its last byte and past
    // it, with the last block after the inode or in a block of its own.
    let mut dirs: Vec<(String, Vec<Vec<u8>>)> = Vec::new();
    for count in [
        0usize, 1, 2, 50, 150, 201, 202, 203, 204, 205, 300, 405, 406, 407, 410, 1500,
    ] {
        let names = (0..count)
            .map(|i| format!("f{i:07}").into_bytes())
            .collect();
        dirs.push((format!("n{count:04}"), names));
    }
    // 27 bytes of `.` and `..`, 202 names of 20 and one of 29 fill a block to its last byte.
    for extra in [0usize, 1, 2, 250] {
        let mut names: Vec<Vec<u8>> = (0..202 + extra)
            .map(|i| format!("f{i:07}").into_bytes())
            .collect();
        names.push(b"zzzzzzzzzzzzzzzzz".to_vec());
        dirs.push((format!("exact{extra}"), names));
    }
    // And two blocks: 203 names fill what the first can take, 203 more and one of 36 the second.
    let mut names: Vec<Vec<u8>> = (0..406).map(|i| format!("f{i:07}").into_bytes()).collect();
    names.push(vec![b'z'; 24]);
    dirs.push(("exact-two".to_owned(), names));
    // 64 bytes of inode, 27 of `.` and `..` and 37 of this name end on a slot's last byte: the
    // next inode would start where the name ends if nothing closed it.
    // Several in a row, so that each but one at a block's end has an inode right after it.
    for i in 0..8 {
        dirs.push((format!("slot{i}"), vec![vec![b's'; 25]]));
    }
    dirs.push(("awkward".to_owned(), awkward_names()));
    let mut varied = awkward_names();
    varied.extend((0..3000usize).map(|i| {
        let mut name = vec![b'a' + (i % 23) as u8; 1 + (i * 7) % 60];
        name.extend_from_slice(format!("{i}").as_bytes());
        name
    }));
    varied.push(vec![b'L'; 255]);
    dirs.push(("varied".to_owned(), varied));

    let tmp = TempDir::new("names");
    let (out, stats) = lower_of(&tmp, |_, b| {
        b.root_spec(NodeSpec::dir(0o755));
        for (dir, names) in &dirs {
            b.add_dir(&[dir.as_bytes()], NodeSpec::dir(0o755));
            for (i, name) in names.iter().enumerate() {
                let path = [dir.as_bytes(), name.as_slice()];
                match i % 3 {
                    0 => b.add_symlink(&path, name, NodeSpec::symlink()),
                    1 => b.add_dir(&path, NodeSpec::dir(0o700)),
                    _ => b.add_fifo(&path, NodeSpec::file(0o600)),
                };
            }
        }
    });
    fsck(&out);
    let fs_ = Erofs::open(&out);
    assert_eq!(fs_.blocks * BS as u64, stats.meta_bytes, "no file has data");

    let mut shapes = std::collections::BTreeSet::new();
    for (dir, names) in &dirs {
        let inode = fs_.at(dir);
        shapes.insert((
            inode.layout,
            inode.size as usize / BS,
            !(inode.size as usize).is_multiple_of(BS),
        ));
        let mut expected: Vec<&[u8]> = names.iter().map(Vec::as_slice).collect();
        expected.extend([&b"."[..], b".."]);
        expected.sort_unstable();
        let listed = fs_.readdir(&inode);
        let listed_names: Vec<&[u8]> = listed.iter().map(|(name, _, _)| name.as_slice()).collect();
        assert_eq!(listed_names, expected, "{dir}");
        let subdirs = names.iter().enumerate().filter(|(i, _)| i % 3 == 1).count();
        assert_eq!(inode.links as usize, 2 + subdirs, "{dir}");

        for (i, name) in names.iter().enumerate() {
            let (nid, kind) = fs_
                .lookup(&inode, name)
                .unwrap_or_else(|| panic!("{dir}/{:?} not found", String::from_utf8_lossy(name)));
            let child = fs_.inode(nid);
            match i % 3 {
                0 => {
                    assert_eq!((kind, child.mode), (7, 0o120_777));
                    assert_eq!(&fs_.data(&child), name, "{dir}");
                }
                1 => {
                    assert_eq!((kind, child.mode), (2, 0o040_700));
                    assert_eq!(fs_.lookup(&child, b".."), Some((inode.nid, 2)));
                    assert_eq!(fs_.lookup(&child, b"."), Some((nid, 2)));
                }
                _ => assert_eq!((kind, child.mode), (5, 0o010_600)),
            }
            // One byte more, one byte less, and a neighbour in byte order.
            let mut longer = name.clone();
            longer.push(b'0');
            let shorter = &name[..name.len() - 1];
            let mut next = name.clone();
            *next.last_mut().unwrap() = next.last().unwrap().wrapping_add(1);
            for absent in [longer.as_slice(), shorter, next.as_slice()] {
                if !absent.is_empty() && !absent.contains(&0) && !expected.contains(&absent) {
                    assert_eq!(
                        fs_.lookup(&inode, absent),
                        None,
                        "{dir}/{:?}",
                        String::from_utf8_lossy(absent)
                    );
                }
            }
        }
        assert_eq!(fs_.lookup(&inode, b"."), Some((inode.nid, 2)));
        assert_eq!(fs_.lookup(&inode, b".."), Some((fs_.root, 2)));
    }
    // The last block after the inode with and without whole blocks before it, a last block of
    // its own likewise, and directories that end with a block.
    for shape in [
        (2, 0, true),
        (2, 1, true),
        (0, 0, true),
        (0, 1, true),
        (0, 1, false),
        (0, 2, false),
    ] {
        assert!(shapes.contains(&shape), "{shape:?} of {shapes:?}");
    }
}

#[test]
fn holes_stay_holes_and_a_block_that_starts_with_zeros_keeps_its_bytes() {
    let tmp = TempDir::new("holes");
    // Data from the middle of one block to the middle of another, a hole of a megabyte, then
    // blocks whose first bytes are zero and whose last are not.
    let mut tail = vec![0u8; 3 * BS];
    for block in tail.chunks_mut(BS) {
        block[BS - 1] = 0xEE;
    }
    let chunks: [(u64, &[u8]); 3] = [
        (5000, b"\0\0\0\0from-5004"),
        (12_000, &[0x5a; 9000]),
        (1 << 20, &tail),
    ];
    let size = (1u64 << 20) + 3 * BS as u64 + 77;
    let (out, stats) = lower_of(&tmp, |store, b| {
        b.root_spec(NodeSpec::dir(0o755));
        b.add_sparse_file(store, &[b"holey"], size, &chunks, NodeSpec::file(0o644));
        b.add_file(store, &[b"after"], b"next file", NodeSpec::file(0o644));
        b.add_char_device(&[b"wide-minor"], 259, 0x1234, NodeSpec::file(0o600));
    });
    fsck(&out);
    let fs_ = Erofs::open(&out);
    let mut expected = vec![0u8; size as usize];
    for (offset, data) in chunks {
        expected[offset as usize..offset as usize + data.len()].copy_from_slice(data);
    }
    let holey = fs_.at("/holey");
    assert_eq!(holey.size, size);
    assert!(fs_.data(&holey) == expected, "the file's bytes");
    assert_eq!(fs_.data(&fs_.at("/after")), b"next file");
    assert_eq!(fs_.at("/wide-minor").unit, 0x0121_0334);
    // Of its 260 blocks the file has data in eight; the other file has one.
    assert!(
        stats.allocated_bytes <= stats.meta_bytes + 12 * BS as u64,
        "allocated={} meta={}",
        stats.allocated_bytes,
        stats.meta_bytes
    );
    assert_eq!(
        fs_.blocks * BS as u64,
        stats.meta_bytes + (size.div_ceil(BS as u64) + 1) * BS as u64
    );
    assert_eq!(
        stats.size_bytes,
        (fs_.blocks * BS as u64).next_multiple_of(ROOT_LOWER_ALIGN)
    );
}

#[test]
fn a_sparse_file_keeps_its_size_and_data_past_four_gib() {
    let tmp = TempDir::new("four-gib");
    let last = 1u64 << 32;
    let (out, stats) = lower_of(&tmp, |store, b| {
        b.add_sparse_file(
            store,
            &[b"large"],
            last + 1,
            &[(last, b"Z")],
            NodeSpec::file(0o644),
        );
    });
    let fs_ = Erofs::open(&out);
    let file = fs_.at("/large");
    assert_eq!(file.size, last + 1);
    let last_block = last as usize / BS;
    assert_eq!(fs_.block(&file, 0)[0], 0);
    assert_eq!(fs_.block(&file, last_block - 1)[BS - 1], 0);
    assert_eq!(fs_.block(&file, last_block)[0], b'Z');
    assert!(
        stats.allocated_bytes <= 4 * BS as u64,
        "{}",
        stats.allocated_bytes
    );
}

#[test]
fn the_lower_accepts_a_tree_over_the_root_disk_budgets() {
    use rvisor_image::{RootDiskOptions, RootDiskWriter, build_root_disk};

    let tmp = TempDir::new("budgets");
    let store = LocalDirStore::open(tmp.path.join("store")).unwrap();
    let mut opts = RootDiskOptions::new(64 << 20, tmp.path.join("work"));
    opts.writer = RootDiskWriter::Native;
    let size = opts.max_staged_bytes + 1;
    let mut b = ImageTreeBuilder::new();
    b.add_sparse_file(&store, &[b"large"], size, &[], NodeSpec::file(0o644));
    let (id, _) = b.finish(&store);
    for (inodes, expected) in [(1, "max_inodes"), (2, "max_staged_bytes")] {
        opts.max_inodes = inodes;
        let err = build_root_disk(&store, &id, &opts, &tmp.path.join("disk")).unwrap_err();
        assert!(
            matches!(err, ImageError::RootDiskBudgetExceeded { budget, .. } if budget == expected)
        );
    }
    let stats = build_root_lower(&store, &id, &tmp.path.join("lower")).unwrap();
    assert_eq!((stats.inode_count, stats.file_bytes), (6, size));
}

#[test]
fn the_root_has_the_inits_mountpoints_and_keeps_the_images_own() {
    let tmp = TempDir::new("mountpoints");
    let (out, stats) = lower_of(&tmp, |store, b| {
        b.add_dir(&[b"proc"], NodeSpec::dir(0o555).owner(7, 8).mtime(9, 0));
        b.add_file(store, &[b"proc", b"kept"], b"k", NodeSpec::file(0o644));
        b.add_symlink(&[b"run"], b"var/run", NodeSpec::symlink());
    });
    let fs_ = Erofs::open(&out);
    let root = fs_.inode(fs_.root);
    let names: Vec<_> = fs_
        .readdir(&root)
        .into_iter()
        .map(|(name, _, _)| name)
        .filter(|name| !name.starts_with(b"."))
        .collect();
    assert_eq!(
        names,
        [
            b"dev".to_vec(),
            b"proc".into(),
            b"run".into(),
            b"sys".into()
        ]
    );
    assert_eq!(root.links, 5);
    for added in ["/dev", "/sys"] {
        let dir = fs_.at(added);
        assert_eq!(
            (dir.mode, dir.uid, dir.gid, dir.mtime, dir.nsec, dir.links),
            (0o040755, 0, 0, 0, 0, 2),
            "{added}"
        );
        assert_eq!(fs_.readdir(&dir).len(), 2, "{added}");
    }
    let proc = fs_.at("/proc");
    assert_eq!(
        (proc.mode, proc.uid, proc.gid, proc.mtime),
        (0o040555, 7, 8, 9)
    );
    assert_eq!(fs_.data(&fs_.at("/proc/kept")), b"k");
    let run = fs_.at("/run");
    assert_eq!(run.mode & 0o170000, 0o120000);
    assert_eq!(fs_.data(&run), b"var/run");
    assert_eq!(stats.inode_count, 6);
    fsck(&out);
}

#[test]
fn inline_and_external_symlinks_end_before_regular_file_data() {
    let tmp = TempDir::new("symlinks");
    let target = vec![b'z'; BS - 1];
    let (out, stats) = lower_of(&tmp, |store, b| {
        b.add_file(store, &[b"a"], b"A", NodeSpec::file(0o644));
        b.add_symlink(&[b"short"], b"a", NodeSpec::symlink());
        b.add_symlink(&[b"z"], &target, NodeSpec::symlink());
    });
    let fs_ = Erofs::open(&out);
    let short = fs_.at("/short");
    assert_eq!(short.layout, 2);
    assert_eq!(fs_.data(&short), b"a");
    assert!(fs_.block_at(&short, 0) as u64 + short.size <= stats.meta_bytes);
    let long = fs_.at("/z");
    assert_eq!(long.layout, 0);
    assert_eq!(fs_.data(&long), target);
    assert!((fs_.block_at(&long, 0) + BS) as u64 <= stats.meta_bytes);
    let file = fs_.at("/a");
    assert!(fs_.block_at(&file, 0) as u64 >= stats.meta_bytes);
    assert_eq!(fs_.data(&file), b"A");
}

#[test]
fn empty_or_nul_image_symlinks_leave_no_lower_or_temporary_file() {
    let tmp = TempDir::new("invalid-link");
    let store = LocalDirStore::open(tmp.path.join("store")).unwrap();
    let out = tmp.path.join("lower.erofs");
    for target in [&b""[..], b"a\0b"] {
        let mut b = ImageTreeBuilder::new();
        b.add_symlink(&[b"link"], target, NodeSpec::symlink());
        let (image_id, _) = b.finish(&store);
        let err = build_root_lower(&store, &image_id, &out).unwrap_err();
        assert!(matches!(err, ImageError::InvalidFormat(_)), "{err}");
        assert!(!out.exists());
        assert_eq!(
            fs::read_dir(&tmp.path).unwrap().count(),
            1,
            "only the store"
        );
    }
}

#[test]
fn lookup_zero_fills_the_last_directory_block_after_its_logical_end() {
    let tmp = TempDir::new("dir-tail");
    let (out, _) = lower_of(&tmp, |store, b| {
        // Sorts after the added `sys`.
        b.add_file(store, &[b"tail"], b"", NodeSpec::file(0o644));
    });
    let fs_ = Erofs::open(&out);
    let mut dir = fs_.inode(fs_.root);
    assert_eq!(dir.layout, 2);
    // Remove the counted zero and put a nonzero byte directly after the directory's EOF.
    dir.size -= 1;
    let image = fs::OpenOptions::new().write(true).open(&out).unwrap();
    image
        .write_all_at(&dir.size.to_le_bytes(), dir.nid * 32 + 8)
        .unwrap();
    image
        .write_all_at(b"X", fs_.block_at(&dir, 0) as u64 + dir.size)
        .unwrap();
    let dir = fs_.inode(fs_.root);
    assert!(fs_.lookup(&dir, b"tail").is_some());
    assert!(fs_.lookup(&dir, b"tailX").is_none());
    assert_eq!(fs_.readdir(&dir).last().unwrap().0, b"tail");
}

#[test]
#[should_panic(expected = "bogus dirent")]
fn readdir_rejects_a_name_offset_that_lookup_masks() {
    let tmp = TempDir::new("dir-offset");
    let (out, _) = lower_of(&tmp, |store, b| {
        b.add_file(store, &[b"a"], b"", NodeSpec::file(0o644));
    });
    let fs_ = Erofs::open(&out);
    let dir = fs_.inode(fs_.root);
    let at = 2 * 12 + 8;
    let offset = le16(&fs_.block(&dir, 0), at) | (BS as u16);
    let image = fs::OpenOptions::new().write(true).open(&out).unwrap();
    image
        .write_all_at(&offset.to_le_bytes(), (fs_.block_at(&dir, 0) + at) as u64)
        .unwrap();
    assert!(fs_.lookup(&dir, b"a").is_some());
    fs_.readdir(&dir);
}

#[test]
fn attributes_of_any_size_keep_the_data_after_them_in_one_block() {
    let tmp = TempDir::new("xattr");
    let sizes = [0usize, 1, 3, 900, 3900, 4000, 4096, 9000, 60_000];
    let (out, stats) = lower_of(&tmp, |_, b| {
        b.root_spec(
            NodeSpec::dir(0o755)
                .xattr(b"com.apple.provenance", b"unused")
                .xattr(b"unknown.big", vec![0; 65_536]),
        );
        for (i, &size) in sizes.iter().enumerate() {
            let value = vec![b'a' + i as u8; size];
            let target = vec![b't'; 1 + i * 500];
            let spec = |s: NodeSpec| {
                s.xattr(b"user.big".to_vec(), value.clone())
                    .xattr(b"trusted.overlay.opaque".to_vec(), b"y".to_vec())
                    .xattr(b"system.posix_acl_default".to_vec(), b"\x02\0\0\0".to_vec())
                    .xattr(b"system.other".to_vec(), b"skipped".to_vec())
            };
            b.add_symlink(
                &[format!("l{i}").as_bytes()],
                &target,
                spec(NodeSpec::symlink()),
            );
            b.add_dir(
                &[format!("d{i}").as_bytes(), b"child"],
                NodeSpec::dir(0o755),
            );
            b.add_dir(&[format!("d{i}").as_bytes()], spec(NodeSpec::dir(0o755)));
        }
    });
    fsck(&out);
    let fs_ = Erofs::open(&out);
    assert_eq!(stats.xattr_count, 6 * sizes.len() as u64);
    assert_eq!(stats.skipped_xattr_count, 2 * sizes.len() as u64 + 2);
    assert_eq!(fs_.inode(fs_.root).xattr_len, 0);
    for (i, &size) in sizes.iter().enumerate() {
        let expected = [
            (3, Vec::new(), b"\x02\0\0\0".to_vec()),
            (4, b"overlay.opaque".to_vec(), b"y".to_vec()),
            (1, b"big".to_vec(), vec![b'a' + i as u8; size]),
        ];
        let link = fs_.at(&format!("l{i}"));
        assert_eq!(fs_.xattrs(&link), expected, "l{i}");
        assert_eq!(fs_.data(&link), vec![b't'; 1 + i * 500], "l{i}");
        let dir = fs_.at(&format!("d{i}"));
        assert_eq!(fs_.xattrs(&dir), expected, "d{i}");
        assert_eq!(fs_.at(&format!("d{i}/child")).mode, 0o040_755);
    }
}

#[test]
fn an_attribute_value_past_what_erofs_stores_is_refused() {
    let tmp = TempDir::new("xattr-big");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755).xattr(b"user.big".to_vec(), vec![1u8; 65_536]));
    let (image_id, _) = b.finish(&store);
    let out = tmp.path.join("lower.erofs");
    let err = build_root_lower(&store, &image_id, &out).unwrap_err();
    assert!(
        matches!(&err, ImageError::InvalidFormat(m) if m.contains("user.big") && m.contains("65536")),
        "{err:?}"
    );
    assert!(!out.exists());
    assert_eq!(
        fs::read_dir(&tmp.path).unwrap().count(),
        1,
        "only the store"
    );
}

#[test]
fn two_builds_are_the_same_bytes_and_the_key_is_the_images() {
    let tmp = TempDir::new("same");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let (image_id, _, _) = build_rich_image(&store);
    let build = |name: &str, image_id: &rvisor_blob::BlobId| {
        let out = tmp.path.join(name);
        let stats = build_root_lower(&store, image_id, &out).expect("build_root_lower");
        (fs::read(&out).unwrap(), stats)
    };
    let (first, first_stats) = build("a.erofs", &image_id);
    let (again, again_stats) = build("b.erofs", &image_id);
    assert_eq!(first, again);
    assert_eq!(first_stats, again_stats);
    assert_eq!(first_stats.lower_key, root_lower_key(&image_id));

    // Another image is another key, and so another UUID in the superblock.
    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    let (other_id, _) = b.finish(&store);
    let (other, other_stats) = build("c.erofs", &other_id);
    assert_ne!(other_stats.lower_key, first_stats.lower_key);
    assert_ne!(other[1024 + 48..1024 + 64], first[1024 + 48..1024 + 64]);
}

#[test]
fn ensure_builds_once_hands_the_lower_out_open_and_builds_over_what_is_not_the_keys() {
    let tmp = TempDir::new("ensure");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let (image_id, _, _) = build_rich_image(&store);
    let direct = tmp.path.join("direct.erofs");
    build_root_lower(&store, &image_id, &direct).expect("build_root_lower");
    let want = fs::read(&direct).unwrap();
    let read = |lower: &RootLower| {
        let mut bytes = vec![0; want.len()];
        lower.file.read_exact_at(&mut bytes, 0).unwrap();
        bytes
    };
    // The directory is made by the first build.
    let cache = tmp.path.join("cache").join("lowers");
    let ensure = || ensure_root_lower(&store, &image_id, &cache).expect("ensure_root_lower");

    let first = ensure();
    assert!(first.built);
    let key = rvisor_blob::hex_encode(&root_lower_key(&image_id));
    assert_eq!(first.path, cache.join(format!("{key}.erofs")));
    assert_eq!(fs::read(&first.path).unwrap(), want);

    let again = ensure();
    assert!(!again.built);
    assert_eq!(
        again.file.metadata().unwrap().ino(),
        first.file.metadata().unwrap().ino()
    );

    // With its name removed an open lower still reads, and the next call builds another.
    fs::remove_file(&first.path).unwrap();
    assert_eq!(read(&first), want);
    assert!(ensure().built);

    // A file cut short is built over.
    let cut = fs::metadata(&first.path).unwrap().len() - BS as u64;
    fs::OpenOptions::new()
        .write(true)
        .open(&first.path)
        .unwrap()
        .set_len(cut)
        .unwrap();
    let rebuilt = ensure();
    assert!(rebuilt.built);
    assert_eq!(read(&rebuilt), want);

    // So is another image's lower under this name.
    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    let (other_id, _) = b.finish(&store);
    build_root_lower(&store, &other_id, &first.path).expect("build_root_lower");
    let rebuilt = ensure();
    assert!(rebuilt.built);
    assert_eq!(read(&rebuilt), want);
    assert!(!ensure().built);

    // So is a link under the name, here to a lower of the key: the name handed out is a file
    // that a hard link of it reads as.
    fs::remove_file(&first.path).unwrap();
    std::os::unix::fs::symlink("../../direct.erofs", &first.path).unwrap();
    assert_eq!(fs::read(&first.path).unwrap(), want);
    let rebuilt = ensure();
    assert!(rebuilt.built);
    assert!(fs::symlink_metadata(&rebuilt.path).unwrap().is_file());
    let linked = tmp.path.join("linked.erofs");
    fs::hard_link(&rebuilt.path, &linked).unwrap();
    assert_eq!(fs::read(&linked).unwrap(), want);

    // A directory under the name is an error, and stays.
    fs::remove_file(&first.path).unwrap();
    fs::create_dir(&first.path).unwrap();
    let refused = ensure_root_lower(&store, &image_id, &cache).unwrap_err();
    assert!(matches!(refused, ImageError::Io(_)), "{refused:?}");
    assert!(first.path.is_dir());
}

#[test]
fn a_build_removes_the_temporary_files_a_crash_left_for_its_key() {
    let tmp = TempDir::new("ensure-left");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let (image_id, _, _) = build_rich_image(&store);
    let cache = tmp.path.join("cache");
    fs::create_dir(&cache).unwrap();
    let key = rvisor_blob::hex_encode(&root_lower_key(&image_id));
    // Every temporary name this process could take for the key next, as a worker restarted
    // under its old process id would find them, plus a live build's temp for another key whose
    // lock is held.
    let pid = std::process::id();
    for seq in 0..4096 {
        fs::write(cache.join(format!(".{key}.erofs.tmp-{pid}-{seq}")), b"").unwrap();
    }
    let other_key = "0".repeat(key.len());
    let other = format!(".{other_key}.erofs.tmp-1-0");
    let other_lock_name = format!("{other_key}.lock");
    let other_lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(cache.join(&other_lock_name))
        .unwrap();
    other_lock.lock().unwrap();
    fs::write(cache.join(&other), b"").unwrap();

    let lower = ensure_root_lower(&store, &image_id, &cache).expect("ensure_root_lower");
    assert!(lower.built);
    drop(other_lock);
    let mut names: Vec<String> = fs::read_dir(&cache)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    let mut expected = vec![
        other,
        other_lock_name,
        format!("{key}.erofs"),
        format!("{key}.lock"),
    ];
    expected.sort();
    assert_eq!(names, expected);
}

#[test]
fn of_several_callers_one_builds_and_all_get_its_file() {
    let tmp = TempDir::new("ensure-many");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let (image_id, _, _) = build_rich_image(&store);
    let cache = tmp.path.join("cache");
    let barrier = Barrier::new(8);
    let lowers: Vec<RootLower> = thread::scope(|scope| {
        let callers: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    ensure_root_lower(&store, &image_id, &cache).expect("ensure_root_lower")
                })
            })
            .collect();
        callers.into_iter().map(|c| c.join().unwrap()).collect()
    });
    assert_eq!(lowers.iter().filter(|lower| lower.built).count(), 1);
    let ino = lowers[0].file.metadata().unwrap().ino();
    assert!(
        lowers
            .iter()
            .all(|lower| lower.file.metadata().unwrap().ino() == ino)
    );

    // The lower and its lock, and no temporary file.
    let key = rvisor_blob::hex_encode(&root_lower_key(&image_id));
    let mut names: Vec<String> = fs::read_dir(&cache)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, [format!("{key}.erofs"), format!("{key}.lock")]);
}

#[test]
fn what_dump_erofs_reports_is_what_was_asked_for() {
    let Some(dump) = tool("dump.erofs") else {
        eprintln!("SKIPPED dump.erofs: erofs-utils is not installed");
        return;
    };
    let tmp = TempDir::new("dump");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let (image_id, _, big_bytes) = build_rich_image(&store);
    let out = tmp.path.join("rich.erofs");
    let stats = build_root_lower(&store, &image_id, &out).expect("build_root_lower");
    let run = |args: &[&str]| {
        let output = Command::new(&dump)
            .env("TZ", "UTC")
            .args(args)
            .arg(&out)
            .output()
            .expect("spawn dump.erofs");
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let squeezed = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");

    let sb = squeezed(&run(&["-s"]));
    assert!(
        sb.contains(&format!("Filesystem blocks: {}", Erofs::open(&out).blocks)),
        "{sb}"
    );
    assert!(
        sb.contains(&format!("Filesystem inode count: {}", stats.inode_count)),
        "{sb}"
    );
    assert!(sb.contains("Filesystem features: sb_csum mtime"), "{sb}");

    let big = squeezed(&run(&["--path=/big.bin"]));
    assert!(big.contains(&format!("Size: {}", big_bytes.len())), "{big}");
    assert!(big.contains("regular file"), "{big}");
    assert!(big.contains("Links: 1 Layout: 0"), "{big}");
    assert!(
        big.contains("Uid: 1000 Gid: 1000 Access: 0640/rw-r-----"),
        "{big}"
    );

    let hard = squeezed(&run(&["--path=/hard/b"]));
    assert!(hard.contains("Links: 2"), "{hard}");
    // The tool prints the permission bits and not the set-user-ID bit above them.
    assert!(
        hard.contains("Uid: 100000 Gid: 200000 Access: 0755/"),
        "{hard}"
    );
    assert!(
        hard.contains("Timestamp: 2100-01-01 00:00:00.123456789"),
        "{hard}"
    );
    assert!(hard.contains("Xattr size: 80"), "{hard}");

    let dev = squeezed(&run(&["--path=/dev", "--ls"]));
    for entry in ["2 .", "2 ..", "4 loop0", "3 null", "5 pipe_a", "5 pipe_b"] {
        assert!(dev.contains(entry), "{entry}: {dev}");
    }
}

#[test]
fn lower_and_upper_leave_an_existing_temporary_sibling_alone() {
    let tmp = TempDir::new("held");
    let store = LocalDirStore::open(tmp.path.join("store")).unwrap();
    let (image_id, _) = ImageTreeBuilder::new().finish(&store);
    let held = tmp.path.join("held");
    fs::create_dir(&held).unwrap();
    let out = held.join("out");
    let pid = std::process::id();
    for seq in 0..4096 {
        fs::write(held.join(format!(".out.tmp-{pid}-{seq}")), b"theirs").unwrap();
    }
    for err in [
        build_root_lower(&store, &image_id, &out).unwrap_err(),
        build_root_upper(2 << 20, &out).unwrap_err(),
    ] {
        assert!(matches!(err, ImageError::Io(e) if e.kind() == std::io::ErrorKind::AlreadyExists));
    }
    assert!(!out.exists());
    assert_eq!(fs::read_dir(&held).unwrap().count(), 4096);
    for entry in fs::read_dir(held).unwrap() {
        assert_eq!(fs::read(entry.unwrap().path()).unwrap(), b"theirs");
    }
}

#[test]
fn the_upper_is_an_empty_ext4_with_the_two_directories_overlayfs_needs() {
    let tmp = TempDir::new("upper");
    let out = tmp.path.join("upper.ext4");
    let size = 96u64 << 20;
    build_root_upper(size, &out).expect("build_root_upper");
    let meta = fs::metadata(&out).unwrap();
    assert_eq!(meta.len(), size);
    assert!(
        meta.blocks() * 512 < 1 << 20,
        "{} bytes allocated",
        meta.blocks() * 512
    );
    assert_eq!(fs::read_dir(&tmp.path).unwrap().count(), 1);

    let again = tmp.path.join("again.ext4");
    build_root_upper(size, &again).expect("build_root_upper");
    assert!(
        fs::read(&out).unwrap() == fs::read(&again).unwrap(),
        "same bytes"
    );
    let other = tmp.path.join("other.ext4");
    build_root_upper(size + 4096 * 8192, &other).expect("build_root_upper");
    assert_ne!(fs::metadata(&other).unwrap().len(), size);

    for bad in [0, 4096, (2 << 20) - 4096, (64 << 20) + 1] {
        let err = build_root_upper(bad, &tmp.path.join("bad.ext4")).unwrap_err();
        assert!(
            matches!(err, ImageError::InvalidFormat(_)),
            "{bad}: {err:?}"
        );
    }
    assert!(!tmp.path.join("bad.ext4").exists());

    let sbin = |name: &str| {
        ["/usr/sbin", "/sbin"]
            .iter()
            .map(|dir| Path::new(dir).join(name))
            .find(|p| p.is_file())
            .unwrap_or_else(|| panic!("{name} (e2fsprogs) is not installed"))
    };
    let fsck = Command::new(sbin("e2fsck"))
        .arg("-fn")
        .arg(&out)
        .output()
        .expect("spawn e2fsck");
    assert!(fsck.status.success(), "{fsck:?}");
    let ls = Command::new(sbin("debugfs"))
        .args(["-R", "ls -l /"])
        .arg(&out)
        .output()
        .expect("spawn debugfs");
    let listing = String::from_utf8_lossy(&ls.stdout);
    let names: Vec<&str> = listing
        .lines()
        .filter_map(|line| line.split_whitespace().last())
        .collect();
    let mut names = names;
    names.sort_unstable();
    assert_eq!(
        names,
        [".", "..", "lost+found", "upper", "work"],
        "{listing}"
    );
    let dirs = listing.lines().filter(|l| l.contains(" 40755 ")).count();
    assert_eq!(dirs, 4, "{listing}");
}

fn build_tagged_image(store: &LocalDirStore, tag: &[u8]) -> BlobId {
    let mut b = ImageTreeBuilder::new();
    b.add_file(store, &[b"tag"], tag, NodeSpec::file(0o644));
    b.finish(store).0
}

fn set_lower_mtime_secs_ago(erofs_path: &Path, secs: u64) -> SystemTime {
    let target = SystemTime::now()
        .checked_sub(Duration::from_secs(secs))
        .expect("timestamp in range");
    fs::File::open(erofs_path)
        .unwrap()
        .set_modified(target)
        .unwrap();
    let lock_path = erofs_path.with_extension("lock");
    if let Ok(lock) = fs::File::open(&lock_path) {
        lock.set_modified(target).unwrap();
    }
    fs::metadata(erofs_path).unwrap().modified().unwrap()
}

#[test]
fn lru_eviction_removes_least_recently_handed_out_lower_first() {
    let tmp = TempDir::new("lru-evict");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let cache = tmp.path.join("cache");
    let img_a = build_tagged_image(&store, b"image-a");
    let img_b = build_tagged_image(&store, b"image-b");
    let img_c = build_tagged_image(&store, b"image-c");
    let img_d = build_tagged_image(&store, b"image-d");

    let a = ensure_root_lower(&store, &img_a, &cache).expect("build a");
    let b = ensure_root_lower(&store, &img_b, &cache).expect("build b");
    let c = ensure_root_lower(&store, &img_c, &cache).expect("build c");
    assert_eq!(fs::metadata(&a.path).unwrap().len(), ROOT_LOWER_ALIGN);
    assert_eq!(fs::metadata(&b.path).unwrap().len(), ROOT_LOWER_ALIGN);
    assert_eq!(fs::metadata(&c.path).unwrap().len(), ROOT_LOWER_ALIGN);

    // Make A oldest, B middle, C newest, then hand out A again so B becomes LRU.
    let mtime_a_old = set_lower_mtime_secs_ago(&a.path, 60);
    let mtime_b = set_lower_mtime_secs_ago(&b.path, 40);
    let mtime_c = set_lower_mtime_secs_ago(&c.path, 20);

    let hit_a =
        ensure_root_lower_with_options(&store, &img_a, &cache, RootLowerCacheOptions::default())
            .expect("hit a");
    assert!(!hit_a.built);
    assert_eq!(
        fs::metadata(&a.path).unwrap().modified().unwrap(),
        mtime_a_old,
        "cache hit must not mutate the shared lower's own mtime"
    );
    let lock_mtime_a_new = fs::metadata(a.path.with_extension("lock"))
        .unwrap()
        .modified()
        .unwrap();
    assert!(lock_mtime_a_new > mtime_a_old);
    assert!(lock_mtime_a_new > mtime_c);
    assert!(mtime_b < mtime_c);

    // Building D with room for 3 lowers evicts B and keeps A, C, D.
    let d = ensure_root_lower_with_options(
        &store,
        &img_d,
        &cache,
        RootLowerCacheOptions {
            max_bytes: Some(3 * ROOT_LOWER_ALIGN),
        },
    )
    .expect("build d");
    assert!(d.built);
    assert!(!b.path.exists(), "B should be evicted as LRU");
    assert!(a.path.exists(), "A was recently handed out");
    assert!(c.path.exists(), "C is newer than B");
    assert!(d.path.exists(), "D was just built");

    // Explicit eviction down to 2 lowers removes C next.
    let stats = evict_root_lowers(&cache, 2 * ROOT_LOWER_ALIGN).expect("evict");
    assert_eq!(
        stats,
        EvictRootLowersStats {
            evicted_lowers: 1,
            evicted_bytes: ROOT_LOWER_ALIGN,
            removed_temps: 0,
            remaining_bytes: 2 * ROOT_LOWER_ALIGN,
        }
    );
    assert!(!c.path.exists(), "C should be evicted next");
    assert!(a.path.exists());
    assert!(d.path.exists());
}

#[test]
fn mode_0444_cache_hit_updates_recency_for_lru_eviction() {
    let tmp = TempDir::new("lru-0444");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let cache = tmp.path.join("cache");
    let img_a = build_tagged_image(&store, b"0444-a");
    let img_b = build_tagged_image(&store, b"0444-b");
    let img_c = build_tagged_image(&store, b"0444-c");

    let a = ensure_root_lower(&store, &img_a, &cache).expect("build a");
    let b = ensure_root_lower(&store, &img_b, &cache).expect("build b");

    let mtime_a_before = set_lower_mtime_secs_ago(&a.path, 60);
    let mtime_b = set_lower_mtime_secs_ago(&b.path, 30);

    // Match the worker, which marks shared lowers 0444 before handing them to monitors.
    fs::set_permissions(&a.path, fs::Permissions::from_mode(0o444)).unwrap();

    let hit_a =
        ensure_root_lower_with_options(&store, &img_a, &cache, RootLowerCacheOptions::default())
            .expect("hit 0444 a");
    assert!(!hit_a.built);
    assert_eq!(
        fs::metadata(&a.path).unwrap().modified().unwrap(),
        mtime_a_before,
        "cache hit on mode-0444 lower must leave lower.erofs mtime immutable"
    );
    let lock_mtime_a_after = fs::metadata(a.path.with_extension("lock"))
        .unwrap()
        .modified()
        .unwrap();
    assert!(
        lock_mtime_a_after > mtime_a_before,
        "lock mtime on mode-0444 lower should advance on hit"
    );
    assert!(lock_mtime_a_after > mtime_b);

    let c = ensure_root_lower_with_options(
        &store,
        &img_c,
        &cache,
        RootLowerCacheOptions {
            max_bytes: Some(2 * ROOT_LOWER_ALIGN),
        },
    )
    .expect("build c");
    assert!(c.built);
    assert!(!b.path.exists(), "B should be evicted before mode-0444 A");
    assert!(a.path.exists(), "mode-0444 A should be retained");
    assert!(c.path.exists());
}

#[test]
fn pinned_lower_with_nlink_gt_one_is_skipped_until_unlinked() {
    let tmp = TempDir::new("lru-nlink");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let cache = tmp.path.join("cache");
    let job_dir = tmp.path.join("job");
    fs::create_dir(&job_dir).unwrap();
    let img_a = build_tagged_image(&store, b"pin-a");
    let img_b = build_tagged_image(&store, b"pin-b");
    let img_c = build_tagged_image(&store, b"pin-c");

    let a = ensure_root_lower(&store, &img_a, &cache).expect("build a");
    let b = ensure_root_lower(&store, &img_b, &cache).expect("build b");
    set_lower_mtime_secs_ago(&a.path, 60);
    set_lower_mtime_secs_ago(&b.path, 30);

    // Pin the oldest lower (A) by hard-linking it into a job directory.
    let job_link = job_dir.join("lower.erofs");
    fs::hard_link(&a.path, &job_link).unwrap();
    assert_eq!(fs::metadata(&a.path).unwrap().nlink(), 2);

    // Build C with a 1-lower budget: B is evicted, pinned A and newly built C both stay.
    let c = ensure_root_lower_with_options(
        &store,
        &img_c,
        &cache,
        RootLowerCacheOptions {
            max_bytes: Some(ROOT_LOWER_ALIGN),
        },
    )
    .expect("build c");
    assert!(c.built);
    assert!(!b.path.exists(), "unpinned B should be evicted");
    assert!(a.path.exists(), "pinned A (nlink=2) must not be evicted");
    assert!(c.path.exists(), "newly built C must not be evicted");

    // Explicit eviction to 0 bytes evicts C but still skips pinned A without error.
    let stats = evict_root_lowers(&cache, 0).expect("evict with pin");
    assert_eq!(
        stats,
        EvictRootLowersStats {
            evicted_lowers: 1,
            evicted_bytes: ROOT_LOWER_ALIGN,
            removed_temps: 0,
            remaining_bytes: ROOT_LOWER_ALIGN,
        }
    );
    assert!(!c.path.exists());
    assert!(a.path.exists());

    // Once the job unlinks its hard link (nlink drops to 1), A can be evicted.
    fs::remove_file(&job_link).unwrap();
    assert_eq!(fs::metadata(&a.path).unwrap().nlink(), 1);
    let stats = evict_root_lowers(&cache, 0).expect("evict after unpin");
    assert_eq!(
        stats,
        EvictRootLowersStats {
            evicted_lowers: 1,
            evicted_bytes: ROOT_LOWER_ALIGN,
            removed_temps: 0,
            remaining_bytes: 0,
        }
    );
    assert!(!a.path.exists());
}

#[test]
fn newly_built_lower_larger_than_budget_is_not_evicted() {
    let tmp = TempDir::new("lru-protect");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let cache = tmp.path.join("cache");
    let img_a = build_tagged_image(&store, b"protect-a");
    let img_b = build_tagged_image(&store, b"protect-b");

    let tiny = RootLowerCacheOptions { max_bytes: Some(1) };
    let a = ensure_root_lower_with_options(&store, &img_a, &cache, tiny).expect("build a");
    assert!(a.built);
    assert!(a.path.exists(), "newly built lower must not evict itself");

    let b = ensure_root_lower_with_options(&store, &img_b, &cache, tiny).expect("build b");
    assert!(b.built);
    assert!(
        !a.path.exists(),
        "previous unpinned lower should be evicted"
    );
    assert!(b.path.exists(), "newly built lower B must not evict itself");
}

#[test]
fn cross_key_crash_temp_sweep_removes_unlocked_and_keeps_locked() {
    let tmp = TempDir::new("lru-temps");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let cache = tmp.path.join("cache");
    fs::create_dir(&cache).unwrap();

    let key_x = "a".repeat(64);
    let key_y = "b".repeat(64);
    let tmp_x0 = cache.join(format!(".{key_x}.erofs.tmp-99999-0"));
    let tmp_x1 = cache.join(format!(".{key_x}.erofs.tmp-99999-1"));
    let tmp_y0 = cache.join(format!(".{key_y}.erofs.tmp-88888-0"));
    fs::write(&tmp_x0, b"crashed-0").unwrap();
    fs::write(&tmp_x1, b"crashed-1").unwrap();
    fs::write(&tmp_y0, b"live-build").unwrap();

    // Hold key_y's lock exclusively to simulate a live concurrent build.
    let lock_y = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(cache.join(format!("{key_y}.lock")))
        .unwrap();
    lock_y.lock().unwrap();

    // Building an unrelated key sweeps unlocked crash temps even without a byte budget.
    let img_z = build_tagged_image(&store, b"sweep-z");
    let z = ensure_root_lower(&store, &img_z, &cache).expect("build z");
    assert!(z.built);
    assert!(!tmp_x0.exists(), "unlocked crash temp 0 should be swept");
    assert!(!tmp_x1.exists(), "unlocked crash temp 1 should be swept");
    assert!(tmp_y0.exists(), "locked live build temp must remain");

    // Explicit sweep removes newly planted unlocked temps while keeping locked ones.
    let tmp_x2 = cache.join(format!(".{key_x}.erofs.tmp-99999-2"));
    fs::write(&tmp_x2, b"crashed-2").unwrap();
    let stats = evict_root_lowers(&cache, u64::MAX).expect("evict with lock_y");
    assert_eq!(
        stats,
        EvictRootLowersStats {
            evicted_lowers: 0,
            evicted_bytes: 0,
            removed_temps: 1,
            remaining_bytes: ROOT_LOWER_ALIGN,
        }
    );
    assert!(!tmp_x2.exists());
    assert!(tmp_y0.exists());

    // Once lock_y is released, key_y's abandoned temp is swept too.
    drop(lock_y);
    let stats = evict_root_lowers(&cache, u64::MAX).expect("evict after unlock");
    assert_eq!(
        stats,
        EvictRootLowersStats {
            evicted_lowers: 0,
            evicted_bytes: 0,
            removed_temps: 1,
            remaining_bytes: ROOT_LOWER_ALIGN,
        }
    );
    assert!(!tmp_y0.exists());

    // Sweeping a nonexistent directory is a no-op.
    assert_eq!(
        evict_root_lowers(&tmp.path.join("absent"), 0).expect("absent dir"),
        EvictRootLowersStats::default()
    );
}
