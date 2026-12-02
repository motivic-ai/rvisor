//! Helpers for constructing `RVIM` [`ImageIndex`] fixtures in `LocalDirStore` for Vivid root
//! disk tests.

use std::collections::BTreeMap;

use rvisor_blob::{BlobId, BlobStore};
use rvisor_image::{
    DEFAULT_SMALL_FILE_THRESHOLD, ImageConfig, ImageDirent, ImageExtent, ImageIndex, ImageInode,
    ImageInodeId, ImageXattr, InodeKind, MODE_PERM_MASK, ROOT_INODE_ID, XATTR_SECURITY_CAPABILITY,
};

/// Metadata for a node added to [`ImageTreeBuilder`].
#[derive(Clone, Debug)]
pub struct NodeSpec {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub xattrs: Vec<ImageXattr>,
}

impl NodeSpec {
    pub fn file(mode: u32) -> Self {
        Self {
            mode,
            uid: 0,
            gid: 0,
            mtime_sec: 1_700_000_000,
            mtime_nsec: 0,
            xattrs: Vec::new(),
        }
    }

    pub fn dir(mode: u32) -> Self {
        Self::file(mode)
    }

    pub fn symlink() -> Self {
        Self::file(0o777)
    }

    pub fn owner(mut self, uid: u32, gid: u32) -> Self {
        self.uid = uid;
        self.gid = gid;
        self
    }

    pub fn mtime(mut self, sec: i64, nsec: u32) -> Self {
        self.mtime_sec = sec;
        self.mtime_nsec = nsec;
        self
    }

    pub fn xattr(mut self, name: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) -> Self {
        self.xattrs.push(ImageXattr::new(name, value));
        self.xattrs.sort_by(|a, b| a.name.cmp(&b.name));
        self
    }
}

enum BuiltPayload {
    Directory(BTreeMap<Vec<u8>, usize>),
    Regular {
        size: u64,
        extents: Vec<(u64, BlobId, u32, u32)>,
    },
    Symlink(Vec<u8>),
    CharDevice {
        major: u32,
        minor: u32,
    },
    BlockDevice {
        major: u32,
        minor: u32,
    },
    Fifo,
}

struct BuiltNode {
    kind: InodeKind,
    spec: NodeSpec,
    payload: BuiltPayload,
}

/// Ergonomic builder that constructs a validated `RVIM` [`ImageIndex`] directly in a [`BlobStore`]
/// without going through tar/OCI layers, supporting arbitrary raw byte names, hard links, sparse
/// files, special device nodes, FIFOs, xattrs, and arbitrary mtimes.
pub struct ImageTreeBuilder {
    nodes: Vec<BuiltNode>,
}

impl Default for ImageTreeBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl ImageTreeBuilder {
    pub fn new() -> Self {
        Self {
            nodes: vec![BuiltNode {
                kind: InodeKind::Directory,
                spec: NodeSpec::dir(0o755),
                payload: BuiltPayload::Directory(BTreeMap::new()),
            }],
        }
    }

    pub fn root_spec(&mut self, spec: NodeSpec) {
        self.nodes[0].spec = spec;
    }

    /// Ensure every directory along `parts` exists (creating missing ones with `0o755 root:root`).
    fn ensure_dirs(&mut self, parts: &[&[u8]]) -> usize {
        let mut cur = 0usize;
        for &part in parts {
            let existing = match &self.nodes[cur].payload {
                BuiltPayload::Directory(map) => map.get(part).copied(),
                _ => panic!("parent component is not a directory"),
            };
            if let Some(child) = existing {
                cur = child;
            } else {
                let idx = self.nodes.len();
                self.nodes.push(BuiltNode {
                    kind: InodeKind::Directory,
                    spec: NodeSpec::dir(0o755),
                    payload: BuiltPayload::Directory(BTreeMap::new()),
                });
                if let BuiltPayload::Directory(map) = &mut self.nodes[cur].payload {
                    map.insert(part.to_vec(), idx);
                }
                cur = idx;
            }
        }
        cur
    }

    fn insert_at(&mut self, path: &[&[u8]], node_idx: usize) {
        let (leaf, parents) = path.split_last().expect("non-empty path");
        let parent = self.ensure_dirs(parents);
        if let BuiltPayload::Directory(map) = &mut self.nodes[parent].payload {
            map.insert(leaf.to_vec(), node_idx);
        }
    }

    pub fn add_dir(&mut self, path: &[&[u8]], spec: NodeSpec) -> usize {
        let (leaf, parents) = path.split_last().expect("non-empty path");
        let parent = self.ensure_dirs(parents);
        let existing = match &self.nodes[parent].payload {
            BuiltPayload::Directory(map) => map.get(*leaf).copied(),
            _ => unreachable!(),
        };
        if let Some(idx) = existing {
            self.nodes[idx].spec = spec;
            return idx;
        }
        let idx = self.nodes.len();
        self.nodes.push(BuiltNode {
            kind: InodeKind::Directory,
            spec,
            payload: BuiltPayload::Directory(BTreeMap::new()),
        });
        if let BuiltPayload::Directory(map) = &mut self.nodes[parent].payload {
            map.insert(leaf.to_vec(), idx);
        }
        idx
    }

    pub fn add_file<S: BlobStore + ?Sized>(
        &mut self,
        store: &S,
        path: &[&[u8]],
        bytes: &[u8],
        spec: NodeSpec,
    ) -> usize {
        let mut extents = Vec::new();
        if !bytes.is_empty() {
            let (blob_id, _) = store.put_data(bytes).expect("put_data");
            extents.push((0, blob_id, 0, bytes.len() as u32));
        }
        let idx = self.nodes.len();
        self.nodes.push(BuiltNode {
            kind: InodeKind::Regular,
            spec,
            payload: BuiltPayload::Regular {
                size: bytes.len() as u64,
                extents,
            },
        });
        self.insert_at(path, idx);
        idx
    }

    /// Add a regular file with explicit size and optional sparse extents `(file_offset, data)`.
    pub fn add_sparse_file<S: BlobStore + ?Sized>(
        &mut self,
        store: &S,
        path: &[&[u8]],
        size: u64,
        chunks: &[(u64, &[u8])],
        spec: NodeSpec,
    ) -> usize {
        let mut extents = Vec::new();
        for &(offset, data) in chunks {
            if !data.is_empty() {
                let (blob_id, _) = store.put_data(data).expect("put_data");
                extents.push((offset, blob_id, 0, data.len() as u32));
            }
        }
        let idx = self.nodes.len();
        self.nodes.push(BuiltNode {
            kind: InodeKind::Regular,
            spec,
            payload: BuiltPayload::Regular { size, extents },
        });
        self.insert_at(path, idx);
        idx
    }

    pub fn add_symlink(&mut self, path: &[&[u8]], target: &[u8], spec: NodeSpec) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(BuiltNode {
            kind: InodeKind::Symlink,
            spec,
            payload: BuiltPayload::Symlink(target.to_vec()),
        });
        self.insert_at(path, idx);
        idx
    }

    pub fn add_char_device(
        &mut self,
        path: &[&[u8]],
        major: u32,
        minor: u32,
        spec: NodeSpec,
    ) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(BuiltNode {
            kind: InodeKind::CharDevice,
            spec,
            payload: BuiltPayload::CharDevice { major, minor },
        });
        self.insert_at(path, idx);
        idx
    }

    pub fn add_block_device(
        &mut self,
        path: &[&[u8]],
        major: u32,
        minor: u32,
        spec: NodeSpec,
    ) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(BuiltNode {
            kind: InodeKind::BlockDevice,
            spec,
            payload: BuiltPayload::BlockDevice { major, minor },
        });
        self.insert_at(path, idx);
        idx
    }

    pub fn add_fifo(&mut self, path: &[&[u8]], spec: NodeSpec) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(BuiltNode {
            kind: InodeKind::Fifo,
            spec,
            payload: BuiltPayload::Fifo,
        });
        self.insert_at(path, idx);
        idx
    }

    /// Add a second directory entry (hard link) pointing to an existing node handle.
    pub fn add_hardlink(&mut self, path: &[&[u8]], target_node: usize) {
        self.insert_at(path, target_node);
    }

    /// Encode and store the constructed [`ImageIndex`] into `store`, returning `(image_id, index)`.
    pub fn finish<S: BlobStore + ?Sized>(self, store: &S) -> (BlobId, ImageIndex) {
        let mut nlinks = vec![0u32; self.nodes.len()];
        nlinks[0] = 2;
        for node in &self.nodes {
            if let BuiltPayload::Directory(children) = &node.payload {
                for &child_idx in children.values() {
                    nlinks[child_idx] += 1;
                    if self.nodes[child_idx].kind == InodeKind::Directory {
                        nlinks[child_idx] += 1;
                    }
                }
            }
        }
        // Account for subdirectories incrementing their parent's nlink.
        for (parent_idx, node) in self.nodes.iter().enumerate() {
            if let BuiltPayload::Directory(children) = &node.payload {
                for &child_idx in children.values() {
                    if self.nodes[child_idx].kind == InodeKind::Directory {
                        nlinks[parent_idx] += 1;
                    }
                }
            }
        }

        let mut refs: Vec<BlobId> = Vec::new();
        let mut ref_map: BTreeMap<BlobId, u32> = BTreeMap::new();
        let mut intern_ref = |id: BlobId| -> u32 {
            if let Some(&idx) = ref_map.get(&id) {
                return idx;
            }
            let idx = refs.len() as u32;
            refs.push(id);
            ref_map.insert(id, idx);
            idx
        };

        let mut inodes = Vec::with_capacity(self.nodes.len());
        let mut dirents = Vec::new();
        let mut extents = Vec::new();
        let mut string_pool = Vec::new();
        let mut xattrs: BTreeMap<ImageInodeId, Vec<ImageXattr>> = BTreeMap::new();

        for (idx, node) in self.nodes.iter().enumerate() {
            let id = ImageInodeId((idx + 1) as u32);
            if !node.spec.xattrs.is_empty() {
                xattrs.insert(id, node.spec.xattrs.clone());
            }

            let (size, rdev_major, rdev_minor, data_start, data_len) = match &node.payload {
                BuiltPayload::Directory(children) => {
                    let start = dirents.len() as u32;
                    for (name, &child_idx) in children {
                        let name_offset = string_pool.len() as u32;
                        string_pool.extend_from_slice(name);
                        dirents.push(ImageDirent {
                            name_offset,
                            name_len: name.len() as u32,
                            child: ImageInodeId((child_idx + 1) as u32),
                            kind: self.nodes[child_idx].kind,
                        });
                    }
                    (0, 0, 0, start, children.len() as u32)
                }
                BuiltPayload::Regular {
                    size,
                    extents: file_exts,
                } => {
                    let start = extents.len() as u32;
                    for &(file_offset, blob_id, blob_offset, len) in file_exts {
                        let ref_index = intern_ref(blob_id);
                        extents.push(ImageExtent {
                            file_offset,
                            ref_index,
                            blob_offset,
                            len,
                        });
                    }
                    (*size, 0, 0, start, file_exts.len() as u32)
                }
                BuiltPayload::Symlink(target) => {
                    let start = string_pool.len() as u32;
                    string_pool.extend_from_slice(target);
                    (target.len() as u64, 0, 0, start, target.len() as u32)
                }
                BuiltPayload::CharDevice { major, minor }
                | BuiltPayload::BlockDevice { major, minor } => (0, *major, *minor, 0, 0),
                BuiltPayload::Fifo => (0, 0, 0, 0, 0),
            };

            inodes.push(ImageInode {
                id,
                kind: node.kind,
                mode: node.spec.mode & MODE_PERM_MASK,
                uid: node.spec.uid,
                gid: node.spec.gid,
                size,
                mtime_sec: node.spec.mtime_sec,
                mtime_nsec: node.spec.mtime_nsec,
                nlink: nlinks[idx].max(1),
                rdev_major,
                rdev_minor,
                data_start,
                data_len,
            });
        }

        let index = ImageIndex {
            config: ImageConfig::default(),
            refs,
            inodes,
            dirents,
            extents,
            string_pool,
            xattrs,
        };
        let env = index.to_envelope().expect("to_envelope");
        let (image_id, _) = store.put_index(&env).expect("put_index");
        (image_id, index)
    }
}

/// Fast synthetic image generator using `ExtentPacker` for large-scale measurements (20k / 100k
/// files), producing non-zero deterministic file contents so `mke2fs` actually allocates blocks.
#[allow(dead_code)]
pub fn build_synthetic_image<S: BlobStore + ?Sized>(
    store: &S,
    dir_count: usize,
    files_per_dir: usize,
    file_size: usize,
) -> (BlobId, ImageIndex) {
    assert!(file_size <= DEFAULT_SMALL_FILE_THRESHOLD);
    let total_files = dir_count * files_per_dir;

    // Pack deterministic non-zero file chunks into one data blob so blob store writes are fast
    // while every file has non-zero blocks that ext4 must allocate.
    let distinct_payloads = 256usize;
    let mut packed = Vec::with_capacity(distinct_payloads * file_size);
    let mut offsets = Vec::with_capacity(distinct_payloads);
    for p in 0..distinct_payloads {
        offsets.push(packed.len() as u32);
        for i in 0..file_size {
            packed.push(((p.wrapping_mul(31) ^ i.wrapping_mul(17) ^ (i >> 8)) as u8) | 1);
        }
    }
    let (blob_id, _) = store.put_data(&packed).expect("put packed data blob");
    let refs = vec![blob_id];

    let mut inodes = Vec::with_capacity(1 + dir_count + total_files);
    let mut dirents = Vec::with_capacity(dir_count + total_files);
    let mut extents = Vec::with_capacity(total_files);
    let mut string_pool = Vec::with_capacity((dir_count + total_files) * 16);

    // Root inode (1).
    let root_dirent_start = 0u32;
    for d in 0..dir_count {
        let name = format!("d{d:04}");
        let name_offset = string_pool.len() as u32;
        string_pool.extend_from_slice(name.as_bytes());
        dirents.push(ImageDirent {
            name_offset,
            name_len: name.len() as u32,
            child: ImageInodeId((2 + d) as u32),
            kind: InodeKind::Directory,
        });
    }
    inodes.push(ImageInode {
        id: ROOT_INODE_ID,
        kind: InodeKind::Directory,
        mode: 0o755,
        uid: 0,
        gid: 0,
        size: 0,
        mtime_sec: 1_700_000_000,
        mtime_nsec: 0,
        nlink: (2 + dir_count) as u32,
        rdev_major: 0,
        rdev_minor: 0,
        data_start: root_dirent_start,
        data_len: dir_count as u32,
    });

    // Directory inodes (2 ..= 1 + dir_count).
    let first_file_ino = 2 + dir_count;
    for d in 0..dir_count {
        let dir_start = dirents.len() as u32;
        for f in 0..files_per_dir {
            let file_idx = d * files_per_dir + f;
            let name = format!("f{f:04}.dat");
            let name_offset = string_pool.len() as u32;
            string_pool.extend_from_slice(name.as_bytes());
            dirents.push(ImageDirent {
                name_offset,
                name_len: name.len() as u32,
                child: ImageInodeId((first_file_ino + file_idx) as u32),
                kind: InodeKind::Regular,
            });
        }
        inodes.push(ImageInode {
            id: ImageInodeId((2 + d) as u32),
            kind: InodeKind::Directory,
            mode: 0o755,
            uid: 0,
            gid: 0,
            size: 0,
            mtime_sec: 1_700_000_000,
            mtime_nsec: 0,
            nlink: 2,
            rdev_major: 0,
            rdev_minor: 0,
            data_start: dir_start,
            data_len: files_per_dir as u32,
        });
    }

    // File inodes.
    for file_idx in 0..total_files {
        let blob_offset = offsets[file_idx % distinct_payloads];
        let ext_start = extents.len() as u32;
        extents.push(ImageExtent {
            file_offset: 0,
            ref_index: 0,
            blob_offset,
            len: file_size as u32,
        });
        inodes.push(ImageInode {
            id: ImageInodeId((first_file_ino + file_idx) as u32),
            kind: InodeKind::Regular,
            mode: 0o644,
            uid: 0,
            gid: 0,
            size: file_size as u64,
            mtime_sec: 1_700_000_000,
            mtime_nsec: 0,
            nlink: 1,
            rdev_major: 0,
            rdev_minor: 0,
            data_start: ext_start,
            data_len: 1,
        });
    }

    let index = ImageIndex {
        config: ImageConfig::default(),
        refs,
        inodes,
        dirents,
        extents,
        string_pool,
        xattrs: BTreeMap::new(),
    };
    let env = index.to_envelope().expect("to_envelope");
    let (image_id, _) = store.put_index(&env).expect("put_index");
    (image_id, index)
}

/// An image with one of everything a root can hold: odd modes and owners, times before 1970 and
/// past 2038, a file of several megabytes, one of zeros, links of both kinds, special files
/// and attributes. Also returns the large file's bytes.
pub fn build_rich_image<S: BlobStore + ?Sized>(store: &S) -> (BlobId, ImageIndex, Vec<u8>) {
    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755).mtime(1_700_000_000, 0));

    // Nested directories with distinct modes, owners, mtimes, and xattrs.
    b.add_dir(
        &[b"etc", b"app"],
        NodeSpec::dir(0o750)
            .owner(100, 200)
            .mtime(315_532_800, 0) // 1980-01-01
            .xattr(b"user.dir.tag", b"nested-dir-value"),
    );
    b.add_dir(&[b"var", b"tmp"], NodeSpec::dir(0o1777).owner(0, 0));
    b.add_dir(&[b"var", b"shared"], NodeSpec::dir(0o2750).owner(500, 600));
    // Mode 0000 directory: staging must still be readable/removable by the invoking user!
    b.add_dir(
        &[b"opt", b"restricted"],
        NodeSpec::dir(0o000).owner(1234, 5678),
    );
    b.add_file(
        store,
        &[b"opt", b"restricted", b"secret"],
        b"inside-0000-dir",
        NodeSpec::file(0o000).owner(1234, 5678),
    );

    // Empty file.
    b.add_file(
        store,
        &[b"empty"],
        b"",
        NodeSpec::file(0o644).mtime(0, 0), // 1970-01-01
    );

    // Multi-megabyte file with non-block-aligned size (3 MiB + 137 bytes).
    let big_len = 3 * 1024 * 1024 + 137;
    let mut big_bytes = vec![0u8; big_len];
    for (i, byte) in big_bytes.iter_mut().enumerate() {
        *byte = ((i.wrapping_mul(131) ^ (i >> 7) ^ 0x5a) as u8) | 1;
    }
    b.add_file(
        store,
        &[b"big.bin"],
        &big_bytes,
        NodeSpec::file(0o640).owner(1000, 1000),
    );

    // Sparse-looking file of zeros (2 MiB).
    b.add_sparse_file(
        store,
        &[b"zeros.bin"],
        2 * 1024 * 1024,
        &[],
        NodeSpec::file(0o644),
    );

    // Short symlink (<= 60 bytes) and long symlink (> 60 bytes).
    b.add_symlink(
        &[b"short.lnk"],
        b"/empty",
        NodeSpec::symlink()
            .owner(42, 43)
            .xattr(b"user.sym.tag", b"short-sym"),
    );
    let long_target = format!("/etc/app/{}", "target_segment_".repeat(6));
    assert!(long_target.len() > 60);
    b.add_symlink(&[b"long.lnk"], long_target.as_bytes(), NodeSpec::symlink());

    // Hard link pair with setuid mode, non-root owner, and xattrs (security.capability + user.*).
    let vfs_cap_v2: [u8; 20] = [
        0x01, 0x00, 0x00, 0x02, // VFS_CAP_REVISION_2 | VFS_CAP_FLAGS_EFFECTIVE
        0x00, 0x20, 0x00, 0x00, // CAP_NET_RAW
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    let hard_node = b.add_file(
        store,
        &[b"hard", b"a"],
        b"shared-hardlink-payload",
        NodeSpec::file(0o4755)
            .owner(100_000, 200_000)
            .mtime(4_102_444_800, 123_456_789) // 2100-01-01 + nsec
            .xattr(XATTR_SECURITY_CAPABILITY, vfs_cap_v2)
            .xattr(b"user.rvisor.meta", b"val\x00with\xffbinary"),
    );
    b.add_hardlink(&[b"hard", b"b"], hard_node);

    // Pre-epoch mtime (-1 = 1969-12-31 23:59:59).
    b.add_file(
        store,
        &[b"pre_epoch"],
        b"1969",
        NodeSpec::file(0o644).mtime(-1, 0),
    );

    // FIFO + hard-linked FIFO pair + char device + block device.
    let fifo = b.add_fifo(
        &[b"dev", b"pipe_a"],
        NodeSpec::file(0o640)
            .owner(10, 20)
            .xattr(b"user.fifo.tag", b"fifo-val"),
    );
    b.add_hardlink(&[b"dev", b"pipe_b"], fifo);

    b.add_char_device(
        &[b"dev", b"null"],
        1,
        3,
        NodeSpec::file(0o666)
            .owner(0, 5)
            .xattr(b"user.dev.tag", b"chr-val"),
    );
    b.add_block_device(&[b"dev", b"loop0"], 7, 0, NodeSpec::file(0o660).owner(0, 6));

    let (id, index) = b.finish(store);
    (id, index, big_bytes)
}
