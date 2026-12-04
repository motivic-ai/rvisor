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
