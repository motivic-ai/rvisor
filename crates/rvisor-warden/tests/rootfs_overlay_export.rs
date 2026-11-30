#![forbid(unsafe_code)]

//! Overlay export: what a sandbox wrote into its `RVIM`-rooted `ExtentFs` becomes a new image
//! (`rvisor_warden::rootfs::export_image_root`) that shares every untouched extent with the base.
//! Fidelity is checked by mounting the exported image as a fresh sandbox root and comparing a
//! full walk of it against the live overlay.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rvisor_blob::{BlobId, BlobStore, LocalDirStore, MemoryStore};
use rvisor_image::{
    ImageConfig, ImageDirent, ImageExtent, ImageIndex, ImageInode, ImageInodeId, ImageOverlay,
    ImageReader, IngestOptions, InodeKind, OverlayCommitResult, apply_overlay_to_image,
    commit_image_delta, ingest_dir,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_fs::abi::{S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFMT, S_IFREG, S_IFSOCK};
use rvisor_kernel_fs::{
    DEFAULT_MAX_COPYUP_EXTENT_SIZE, FdTable, OpenFlags, StandaloneFileContentHost, UtimeSpec, Vfs,
    makedev,
};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;
use rvisor_warden::fs_mount::{RootSource, SandboxFs, SandboxFsConfig};
use rvisor_warden::rootfs::{RvimExtentImageSource, export_image_root, image_delta};
use rvisor_warden::runtime::ensure_host_initialized;
use sha2::{Digest, Sha256};

const BIG_LEN: usize = 16 * 1024 * 1024;
const BIG_OFF: u64 = 5 * 1024 * 1024 + 8192;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rvisor-export-{label}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[3])
        .collect()
}

/// The base tree every fidelity case starts from.
fn ingest_base(tmp: &TempDir, with_mountpoints: bool) -> (Arc<dyn BlobStore>, ImageReader) {
    let root = tmp.0.join("rootfs");
    let mut dirs = vec![
        "etc",
        "data",
        "dir_a/x/y",
        "dir_b",
        "swap_dir",
        "empty_base_dir",
        "bin",
    ];
    if with_mountpoints {
        dirs.extend(["dev", "proc", "sys", "tmp", "run/rvisor"]);
    }
    for d in dirs {
        fs::create_dir_all(root.join(d)).unwrap();
    }
    let files: [(&str, Vec<u8>); 15] = [
        ("etc/greeting", b"hello from an RVIM rootfs\n".to_vec()),
        ("etc/pair_a", b"one inode, two names\n".to_vec()),
        ("etc/meta", b"metadata only\n".to_vec()),
        ("etc/doomed", b"unlink me\n".to_vec()),
        ("data/big", pattern(BIG_LEN)),
        ("data/small", b"hello".to_vec()),
        ("data/trunc_down", pattern(100 * 1024)),
        ("data/trunc_up", pattern(10 * 1024)),
        ("data/append", b"line1\n".to_vec()),
        ("data/held", b"open, then unlinked\n".to_vec()),
        ("data/renamed_from", b"same dir rename\n".to_vec()),
        ("dir_a/x/y/file", b"deep in a moved directory\n".to_vec()),
        (
            "swap_dir/inner",
            b"inside a dir that becomes a file\n".to_vec(),
        ),
        ("recreate", b"old incarnation\n".to_vec()),
        ("target_exists", b"replaced by a rename\n".to_vec()),
    ];
    for (path, bytes) in &files {
        fs::write(root.join(path), bytes).unwrap();
    }
    fs::write(root.join("swap_file"), b"a file that becomes a dir\n").unwrap();
    fs::write(root.join("srcfile"), b"renamed over target_exists\n").unwrap();
    fs::hard_link(root.join("etc/greeting"), root.join("etc/hard")).unwrap();
    fs::hard_link(root.join("etc/pair_a"), root.join("etc/pair_b")).unwrap();
    symlink("greeting", root.join("etc/link")).unwrap();
    symlink("busybox", root.join("bin/sh")).unwrap();
    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(tmp.0.join("blobs")).unwrap());
    let ingested = ingest_dir(
        store.as_ref(),
        &root,
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .unwrap();
    let reader = ImageReader::load(store.as_ref(), &ingested.image_id).unwrap();
    (store, reader)
}

/// A `SandboxFs` whose root is `image`, over a standalone page cache.
struct Sandbox {
    fs: Option<SandboxFs>,
    fds: Arc<FdTable>,
    ctx: Handle<FsContext>,
    thread: RegisteredThread,
}

impl Sandbox {
    fn mount(store: &Arc<dyn BlobStore>, image: &BlobId) -> Self {
        ensure_host_initialized();
        let source = RvimExtentImageSource::load(Arc::clone(store), image).unwrap();
        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let thread = quiescence.register();
        let pool = Arc::new(ExtentPool::with_min_slab_pages(512));
        let host = StandaloneFileContentHost::new(pool);
        let config = SandboxFsConfig::with_root(RootSource::Image(Arc::new(source)));
        let fs = SandboxFs::build(&thread, &tasks, host, config).unwrap();
        let (fds, ctx) = fs.init_task_files(&thread);
        Self {
            fs: Some(fs),
            fds,
            ctx: ctx.unwrap(),
            thread,
        }
    }

    fn vfs(&self) -> &Arc<Vfs> {
        self.fs.as_ref().unwrap().vfs()
    }

    fn export(&self, base: &ImageReader, store: &Arc<dyn BlobStore>) -> OverlayCommitResult {
        let efs = self.fs.as_ref().unwrap().extent_root().unwrap();
        export_image_root(efs, &self.thread, base, store.as_ref()).unwrap()
    }

    fn open(&self, path: &str, flags: OpenFlags, mode: u32) -> Result<u32, Errno> {
        self.vfs().open(
            &self.thread,
            self.ctx,
            &self.fds,
            path.as_bytes(),
            flags,
            mode,
        )
    }

    fn close(&self, fd: u32) {
        self.vfs().close(&self.thread, &self.fds, fd).unwrap();
    }

    fn pwrite(&self, path: &str, off: u64, bytes: &[u8]) {
        let fd = self.open(path, OpenFlags::WRONLY, 0).unwrap();
        let n = self
            .vfs()
            .pwrite(&self.thread, &self.fds, fd, off, bytes)
            .unwrap();
        assert_eq!(n, bytes.len());
        self.close(fd);
    }

    fn write_new(&self, path: &str, bytes: &[u8]) {
        let flags = OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC;
        let fd = self.open(path, flags, 0o644).unwrap();
        let n = self
            .vfs()
            .write(&self.thread, &self.fds, fd, bytes)
            .unwrap();
        assert_eq!(n, bytes.len());
        self.close(fd);
    }

    fn append(&self, path: &str, bytes: &[u8]) {
        let fd = self
            .open(path, OpenFlags::WRONLY | OpenFlags::APPEND, 0)
            .unwrap();
        self.vfs()
            .write(&self.thread, &self.fds, fd, bytes)
            .unwrap();
        self.close(fd);
    }

    fn read(&self, path: &str) -> Vec<u8> {
        let fd = self.open(path, OpenFlags::RDONLY, 0).unwrap();
        let mut out = Vec::new();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = self
                .vfs()
                .pread(&self.thread, &self.fds, fd, out.len() as u64, &mut buf)
                .unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        self.close(fd);
        out
    }

    fn names(&self, dir: &str) -> Vec<Vec<u8>> {
        let fd = self
            .open(dir, OpenFlags::RDONLY | OpenFlags::DIRECTORY, 0)
            .unwrap();
        let mut names = Vec::new();
        loop {
            let batch = self
                .vfs()
                .readdir(&self.thread, &self.fds, fd, 256)
                .unwrap();
            if batch.is_empty() {
                break;
            }
            names.extend(
                batch
                    .into_iter()
                    .map(|d| d.name)
                    .filter(|n| n != b"." && n != b".."),
            );
        }
        self.close(fd);
        names.sort();
        names.dedup();
        names
    }

    /// Every path under `/` outside the warden's mounts, with what a `stat` + read shows.
    fn walk(&self) -> BTreeMap<String, Node> {
        const MOUNTED: [&str; 5] = ["/dev", "/proc", "/sys", "/tmp", "/run/rvisor"];
        let mut out = BTreeMap::new();
        let mut inos: HashMap<u64, Vec<String>> = HashMap::new();
        let mut stack = vec!["/".to_string()];
        while let Some(dir) = stack.pop() {
            for name in self.names(&dir) {
                let name = String::from_utf8(name).unwrap();
                let path = if dir == "/" {
                    format!("/{name}")
                } else {
                    format!("{dir}/{name}")
                };
                if MOUNTED.contains(&path.as_str()) {
                    continue;
                }
                let st = self
                    .vfs()
                    .lstat(&self.thread, self.ctx, path.as_bytes())
                    .unwrap();
                let body = match st.mode & S_IFMT {
                    S_IFREG => hex(&Sha256::digest(self.read(&path))),
                    S_IFLNK => {
                        let t = self
                            .vfs()
                            .readlink(&self.thread, self.ctx, path.as_bytes())
                            .unwrap();
                        String::from_utf8(t).unwrap()
                    }
                    S_IFDIR => {
                        stack.push(path.clone());
                        String::new()
                    }
                    _ => format!("rdev {:#x}", st.rdev),
                };
                if st.mode & S_IFMT != S_IFDIR {
                    inos.entry(st.ino).or_default().push(path.clone());
                }
                let mtime_ns = if st.mode & S_IFMT == S_IFDIR {
                    0
                } else {
                    st.mtime_ns
                };
                out.insert(
                    path,
                    Node {
                        mode: st.mode,
                        uid: st.uid,
                        gid: st.gid,
                        size: if st.mode & S_IFMT == S_IFDIR {
                            0
                        } else {
                            st.size
                        },
                        nlink: st.nlink,
                        mtime_ns,
                        body,
                        links: Vec::new(),
                    },
                );
            }
        }
        for mut group in inos.into_values() {
            group.sort();
            for p in &group {
                out.get_mut(p).unwrap().links = group.clone();
            }
        }
        out
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if let Some(fs) = self.fs.take() {
            fs.vfs().unpin_fs_context(&self.thread, self.ctx);
            fs.teardown(&self.thread);
        }
    }
}

/// One walked path. Directory sizes and mtimes are not compared (a directory's entries are).
#[derive(Clone, Debug, Eq, PartialEq)]
struct Node {
    mode: u32,
    uid: u32,
    gid: u32,
    size: u64,
    nlink: u32,
    mtime_ns: u64,
    /// SHA-256 of a regular file, target of a symlink, rdev of a device.
    body: String,
    /// Every path naming the same non-directory inode.
    links: Vec<String>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `(blob_id, blob_offset, len)` per extent of regular file `path`.
fn extents(reader: &ImageReader, path: &str) -> Vec<(u64, BlobId, u32, u32)> {
    let ino = reader.resolve_path(path).unwrap().unwrap();
    reader
        .file_extents(ino)
        .unwrap()
        .into_iter()
        .map(|e| (e.file_offset, e.blob_id, e.blob_offset, e.len))
        .collect()
}

fn assert_same_walk(live: &BTreeMap<String, Node>, exported: &BTreeMap<String, Node>) {
    let paths = |m: &BTreeMap<String, Node>| m.keys().cloned().collect::<Vec<_>>();
    assert_eq!(paths(live), paths(exported), "path sets differ");
    for (path, node) in live {
        assert_eq!(Some(node), exported.get(path), "{path} differs");
    }
}

#[test]
fn untouched_root_exports_the_base_image_itself() {
    for with_mountpoints in [false, true] {
        let tmp = TempDir::new("untouched");
        let (store, base) = ingest_base(&tmp, with_mountpoints);
        let sb = Sandbox::mount(&store, &base.image_id());
        assert_eq!(sb.read("/etc/greeting"), b"hello from an RVIM rootfs\n");
        assert_eq!(sb.read("/data/big").len(), BIG_LEN);
        sb.vfs()
            .stat(&sb.thread, sb.ctx, b"/dir_a/x/y/file")
            .unwrap();
        sb.vfs()
            .chmod(&sb.thread, sb.ctx, b"/etc/meta", 0o644)
            .unwrap();
        let out = sb.export(&base, &store);
        assert_eq!(
            out.image_id,
            base.image_id(),
            "mountpoints={with_mountpoints}"
        );
        assert_eq!(out.data_blobs_written, 0);
    }
}

#[test]
fn small_write_in_big_file_shares_every_other_extent_with_the_base() {
    let tmp = TempDir::new("share");
    let (store, base) = ingest_base(&tmp, true);
    let sb = Sandbox::mount(&store, &base.image_id());
    sb.pwrite("/data/big", BIG_OFF, &[0xA5; 4096]);
    let out = sb.export(&base, &store);
    let new = &out.reader;
    assert_ne!(out.image_id, base.image_id());

    let unit_start = BIG_OFF - BIG_OFF % DEFAULT_MAX_COPYUP_EXTENT_SIZE;
    let unit_end = unit_start + DEFAULT_MAX_COPYUP_EXTENT_SIZE;
    assert_eq!(out.data_bytes_written, DEFAULT_MAX_COPYUP_EXTENT_SIZE);
    let old_big = extents(&base, "/data/big");
    let new_big = extents(new, "/data/big");
    let mut new_bytes = 0u64;
    for (off, id, boff, len) in &new_big {
        let end = off + u64::from(*len);
        if *off >= unit_start && end <= unit_end {
            assert!(!base.refs().contains(id), "the changed unit is new data");
            new_bytes += u64::from(*len);
            continue;
        }
        // Outside the unit: a slice of the same base extent, same blob, same offset.
        let (b_off, b_id, b_boff, _) = old_big
            .iter()
            .find(|(o, _, _, l)| *o <= *off && end <= *o + u64::from(*l))
            .unwrap_or_else(|| panic!("extent at {off} is not inside a base extent"));
        assert_eq!(b_id, id);
        assert_eq!(u64::from(*b_boff) + (off - b_off), u64::from(*boff));
    }
    assert_eq!(new_bytes, DEFAULT_MAX_COPYUP_EXTENT_SIZE);

    for path in [
        "/etc/greeting",
        "/data/small",
        "/data/trunc_down",
        "/dir_a/x/y/file",
    ] {
        assert_eq!(extents(&base, path), extents(new, path), "{path}");
    }
    let refs = |r: &ImageReader| {
        r.refs()
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert!(refs(&base).is_subset(&refs(new)));
    assert_eq!(new.inode_count(), base.inode_count());

    let mut want = pattern(BIG_LEN);
    want[BIG_OFF as usize..BIG_OFF as usize + 4096].fill(0xA5);
    let again = Sandbox::mount(&store, &out.image_id);
    assert!(again.read("/data/big") == want);
}

#[test]
fn metadata_only_changes_add_no_data_blobs() {
    let tmp = TempDir::new("meta");
    let (store, base) = ingest_base(&tmp, true);
    let sb = Sandbox::mount(&store, &base.image_id());
    let v = sb.vfs();
    v.chmod(&sb.thread, sb.ctx, b"/etc/meta", 0o600).unwrap();
    v.chown(
        &sb.thread,
        sb.ctx,
        b"/data/big",
        Some(1000),
        Some(100),
        true,
    )
    .unwrap();
    v.utimens(
        &sb.thread,
        sb.ctx,
        b"/etc/greeting",
        UtimeSpec::Omit,
        UtimeSpec::Set(1_600_000_000_123_456_789),
        true,
    )
    .unwrap();
    v.chmod(&sb.thread, sb.ctx, b"/dir_b", 0o700).unwrap();
    let out = sb.export(&base, &store);
    assert_eq!(out.data_blobs_written, 0);
    assert_eq!(out.data_bytes_written, 0);
    assert_eq!(out.reader.refs(), base.refs());
    for path in ["/etc/meta", "/data/big", "/etc/greeting"] {
        assert_eq!(extents(&base, path), extents(&out.reader, path));
    }
    let again = Sandbox::mount(&store, &out.image_id);
    assert_same_walk(&sb.walk(), &again.walk());
    let st = again
        .vfs()
        .stat(&again.thread, again.ctx, b"/data/big")
        .unwrap();
    assert_eq!((st.uid, st.gid), (1000, 100));
}

#[test]
fn every_kind_of_change_survives_the_export() {
    let tmp = TempDir::new("fidelity");
    let (store, base) = ingest_base(&tmp, false);
    let sb = Sandbox::mount(&store, &base.image_id());
    let (v, t, c) = (sb.vfs(), &sb.thread, sb.ctx);

    // Data: create, overwrite, append, 4 KiB patch, truncate down and up, a sparse new file.
    sb.write_new("/data/new.txt", b"brand new\n");
    sb.write_new("/data/small", b"replaced");
    sb.append("/data/append", b"line2\n");
    sb.pwrite("/data/big", BIG_OFF, &[0x5A; 4096]);
    v.truncate(t, c, b"/data/trunc_down", 1000).unwrap();
    v.truncate(t, c, b"/data/trunc_up", 1024 * 1024).unwrap();
    v.truncate(t, c, b"/data/append", 3).unwrap();
    sb.append("/data/append", b"-tail");
    sb.write_new("/data/sparse", b"");
    sb.pwrite("/data/sparse", 3 * 1024 * 1024, b"x");

    // Names: unlink, renames (same dir, across dirs, a directory, over an existing target).
    v.unlink(t, c, b"/etc/doomed").unwrap();
    v.rename(t, c, b"/data/renamed_from", b"/data/renamed_to", 0)
        .unwrap();
    v.rename(t, c, b"/data/new.txt", b"/dir_b/moved.txt", 0)
        .unwrap();
    v.rename(t, c, b"/dir_a/x", b"/dir_b/x2", 0).unwrap();
    sb.append("/dir_b/x2/y/file", b"written after the move\n");
    v.rename(t, c, b"/srcfile", b"/target_exists", 0).unwrap();

    // Directories, symlinks, hardlinks, special files.
    v.mkdir(t, c, b"/newdir", 0o750).unwrap();
    v.mkdir(t, c, b"/newdir/sub", 0o755).unwrap();
    sb.write_new("/newdir/sub/f", b"nested\n");
    v.rmdir(t, c, b"/empty_base_dir").unwrap();
    v.mkdir(t, c, b"/gone", 0o755).unwrap();
    v.rmdir(t, c, b"/gone").unwrap();
    v.symlink(t, c, b"../etc/greeting", b"/newdir/ln").unwrap();
    v.link(t, c, b"/etc/greeting", b"/newdir/hard_to_base")
        .unwrap();
    v.unlink(t, c, b"/etc/pair_b").unwrap();
    sb.write_new("/newdir/n1", b"two names for a new inode\n");
    v.link(t, c, b"/newdir/n1", b"/dir_b/n2").unwrap();
    v.mknod(t, c, b"/newdir/fifo", S_IFIFO | 0o644, 0).unwrap();
    v.mknod(t, c, b"/newdir/null", S_IFCHR | 0o666, makedev(1, 3))
        .unwrap();
    v.mknod(t, c, b"/newdir/sock", S_IFSOCK | 0o644, 0).unwrap();

    // Metadata.
    v.chmod(t, c, b"/etc/meta", 0o600).unwrap();
    v.chown(t, c, b"/etc/meta", Some(1000), Some(1000), true)
        .unwrap();
    v.utimens(
        t,
        c,
        b"/etc/meta",
        UtimeSpec::Omit,
        UtimeSpec::Set(1_234_567_890_123_456_789),
        true,
    )
    .unwrap();
    v.chmod(t, c, b"/dir_b", 0o700).unwrap();

    // Delete then recreate; a directory replaced by a file and the reverse.
    v.unlink(t, c, b"/recreate").unwrap();
    sb.write_new("/recreate", b"new incarnation\n");
    v.unlink(t, c, b"/swap_dir/inner").unwrap();
    v.rmdir(t, c, b"/swap_dir").unwrap();
    sb.write_new("/swap_dir", b"now a file\n");
    v.unlink(t, c, b"/swap_file").unwrap();
    v.mkdir(t, c, b"/swap_file", 0o755).unwrap();
    sb.write_new("/swap_file/child", b"inside the new dir\n");

    // Opened, written and unlinked while the guest still holds them: not in the name space.
    let held = sb.open("/data/held", OpenFlags::RDWR, 0).unwrap();
    v.pwrite(t, &sb.fds, held, 0, b"dirty").unwrap();
    v.unlink(t, c, b"/data/held").unwrap();
    let held_new = sb
        .open("/newdir/tmpfile", OpenFlags::RDWR | OpenFlags::CREAT, 0o600)
        .unwrap();
    v.write(t, &sb.fds, held_new, b"never linked again")
        .unwrap();
    v.unlink(t, c, b"/newdir/tmpfile").unwrap();

    let out = sb.export(&base, &store);
    let again = Sandbox::mount(&store, &out.image_id);
    let mut live = sb.walk();
    let exported = again.walk();

    // A socket has no `RVIM` kind: everything else is carried.
    assert!(live.remove("/newdir/sock").is_some());
    assert!(!exported.contains_key("/newdir/sock"));
    assert_same_walk(&live, &exported);

    // Spot checks against what the operations should have produced.
    let get = |p: &str| exported.get(p).unwrap_or_else(|| panic!("{p} missing"));
    assert_eq!(again.read("/data/append"), b"lin-tail");
    assert_eq!(again.read("/data/small"), b"replaced");
    assert_eq!(again.read("/dir_b/moved.txt"), b"brand new\n");
    assert_eq!(
        again.read("/dir_b/x2/y/file"),
        b"deep in a moved directory\nwritten after the move\n"
    );
    assert_eq!(
        again.read("/target_exists"),
        b"renamed over target_exists\n"
    );
    assert_eq!(again.read("/recreate"), b"new incarnation\n");
    assert_eq!(again.read("/swap_dir"), b"now a file\n");
    assert_eq!(again.read("/swap_file/child"), b"inside the new dir\n");
    assert_eq!(again.read("/data/trunc_down"), pattern(100 * 1024)[..1000]);
    let up = again.read("/data/trunc_up");
    assert_eq!(&up[..10 * 1024], &pattern(10 * 1024)[..]);
    assert!(up[10 * 1024..].iter().all(|&b| b == 0) && up.len() == 1024 * 1024);
    let sparse = again.read("/data/sparse");
    assert_eq!(sparse.len(), 3 * 1024 * 1024 + 1);
    assert!(sparse[..3 * 1024 * 1024].iter().all(|&b| b == 0));
    assert_eq!(sparse[3 * 1024 * 1024], b'x');
    for gone in [
        "/etc/doomed",
        "/data/renamed_from",
        "/data/new.txt",
        "/dir_a/x",
        "/srcfile",
        "/empty_base_dir",
        "/gone",
        "/etc/pair_b",
        "/data/held",
        "/newdir/tmpfile",
    ] {
        assert!(!exported.contains_key(gone), "{gone} should be gone");
    }
    assert_eq!(get("/etc/greeting").nlink, 3);
    assert_eq!(
        get("/etc/greeting").links,
        ["/etc/greeting", "/etc/hard", "/newdir/hard_to_base"]
    );
    assert_eq!(get("/etc/pair_a").nlink, 1);
    assert_eq!(get("/dir_b/n2").links, ["/dir_b/n2", "/newdir/n1"]);
    assert_eq!(get("/newdir/ln").body, "../etc/greeting");
    assert_eq!(get("/newdir/null").mode, S_IFCHR | 0o666 & !0o022);
    assert_eq!(
        get("/newdir/null").body,
        format!("rdev {:#x}", makedev(1, 3))
    );
    assert_eq!(get("/newdir/fifo").mode & S_IFMT, S_IFIFO);
    let meta = get("/etc/meta");
    assert_eq!(
        (meta.mode & 0o7777, meta.uid, meta.gid),
        (0o600, 1000, 1000)
    );
    assert_eq!(meta.mtime_ns, 1_234_567_890_123_456_789);
    assert_eq!(get("/newdir").mode, S_IFDIR | 0o750);
    assert_eq!(get("/dir_b").mode, S_IFDIR | 0o700);
    // The image stores holes as holes (only the 1 written byte at 3 MiB has an extent).
    let sparse_ext = extents(&out.reader, "/data/sparse");
    assert_eq!(sparse_ext.iter().map(|e| u64::from(e.3)).sum::<u64>(), 1);

    sb.close(held);
    sb.close(held_new);
}

#[test]
fn warden_mountpoints_are_left_out_unless_the_guest_uses_them() {
    let tmp = TempDir::new("scaffold");
    let (store, base) = ingest_base(&tmp, false);
    for missing in ["/dev", "/proc", "/sys", "/tmp", "/run"] {
        assert!(base.resolve_path(missing).unwrap().is_none());
    }
    let sb = Sandbox::mount(&store, &base.image_id());
    sb.write_new("/tmp/in_tmpfs", b"lives in the warden's tmpfs");
    assert_eq!(sb.export(&base, &store).image_id, base.image_id());

    sb.write_new("/run/app.pid", b"42\n");
    let out = sb.export(&base, &store);
    let r = &out.reader;
    assert!(r.resolve_path("/run/app.pid").unwrap().is_some());
    for absent in ["/dev", "/proc", "/sys", "/tmp", "/run/rvisor"] {
        assert!(r.resolve_path(absent).unwrap().is_none(), "{absent}");
    }
    let again = Sandbox::mount(&store, &out.image_id);
    assert_eq!(again.read("/run/app.pid"), b"42\n");
    assert_same_walk(&sb.walk(), &again.walk());
}

#[test]
fn base_entry_replaced_by_socket_does_not_resurrect() {
    let tmp = TempDir::new("sock-over-base");
    let (store, base) = ingest_base(&tmp, true);
    assert!(base.resolve_path("/etc/doomed").unwrap().is_some());
    assert!(base.resolve_path("/empty_base_dir").unwrap().is_some());

    let sb = Sandbox::mount(&store, &base.image_id());
    let (v, t, c) = (sb.vfs(), &sb.thread, sb.ctx);

    // Unlink a base file and replace it with a Unix domain socket at the same path.
    v.unlink(t, c, b"/etc/doomed").unwrap();
    v.mknod(t, c, b"/etc/doomed", S_IFSOCK | 0o644, 0).unwrap();

    // Also remove an empty base directory and replace it with a Unix domain socket.
    v.rmdir(t, c, b"/empty_base_dir").unwrap();
    v.mknod(t, c, b"/empty_base_dir", S_IFSOCK | 0o644, 0)
        .unwrap();

    let out = sb.export(&base, &store);
    assert_ne!(out.image_id, base.image_id());
    assert!(
        out.reader.resolve_path("/etc/doomed").unwrap().is_none(),
        "deleted base file replaced by S_IFSOCK must not resurrect"
    );
    assert!(
        out.reader
            .resolve_path("/empty_base_dir")
            .unwrap()
            .is_none(),
        "deleted base dir replaced by S_IFSOCK must not resurrect"
    );

    let again = Sandbox::mount(&store, &out.image_id);
    assert_eq!(
        again.vfs().lstat(&again.thread, again.ctx, b"/etc/doomed"),
        Err(Errno::ENOENT)
    );
    assert_eq!(
        again
            .vfs()
            .lstat(&again.thread, again.ctx, b"/empty_base_dir"),
        Err(Errno::ENOENT)
    );
}

#[test]
fn a_second_export_after_more_writes_still_sees_the_first_ones() {
    let tmp = TempDir::new("twice");
    let (store, base) = ingest_base(&tmp, true);
    let sb = Sandbox::mount(&store, &base.image_id());
    sb.pwrite("/data/big", 0, b"first");
    let first = sb.export(&base, &store);
    sb.pwrite("/data/big", 8 * 1024 * 1024, b"second");
    let second = sb.export(&base, &store);
    assert_ne!(first.image_id, second.image_id);
    let again = Sandbox::mount(&store, &second.image_id);
    let big = again.read("/data/big");
    assert_eq!(&big[..5], b"first");
    assert_eq!(&big[8 * 1024 * 1024..8 * 1024 * 1024 + 6], b"second");
}

// ============================================================================
// Benchmark: cost against image size for a one-file change
// ============================================================================

/// A synthetic image of `dirs` directories with `files` 4 KiB files each, all sharing one blob.
fn synthetic_image(store: &dyn BlobStore, dirs: u32, files: u32) -> ImageReader {
    let (blob, _) = store.put_data(&[7u8; 4096]).unwrap();
    let mut pool = Vec::new();
    let mut name = |s: String| {
        let off = pool.len() as u32;
        pool.extend_from_slice(s.as_bytes());
        (off, s.len() as u32)
    };
    let inode = |id: u32, kind, size, nlink, data_start, data_len| ImageInode {
        id: ImageInodeId(id),
        kind,
        mode: if kind == InodeKind::Directory {
            0o755
        } else {
            0o644
        },
        uid: 0,
        gid: 0,
        size,
        mtime_sec: 0,
        mtime_nsec: 0,
        nlink,
        rdev_major: 0,
        rdev_minor: 0,
        data_start,
        data_len,
    };
    let mut inodes = vec![inode(1, InodeKind::Directory, 0, 2 + dirs, 0, dirs)];
    let mut dirents = Vec::new();
    let mut files_dirents = Vec::new();
    let mut extents = Vec::new();
    for d in 0..dirs {
        let id = inodes.len() as u32 + 1;
        let (name_offset, name_len) = name(format!("d{d:05}"));
        dirents.push(ImageDirent {
            name_offset,
            name_len,
            child: ImageInodeId(id),
            kind: InodeKind::Directory,
        });
        inodes.push(inode(id, InodeKind::Directory, 0, 2, 0, files));
    }
    for d in 0..dirs {
        inodes[d as usize + 1].data_start = dirs + files_dirents.len() as u32;
        for f in 0..files {
            let id = inodes.len() as u32 + 1;
            let (name_offset, name_len) = name(format!("f{f:05}"));
            files_dirents.push(ImageDirent {
                name_offset,
                name_len,
                child: ImageInodeId(id),
                kind: InodeKind::Regular,
            });
            let start = extents.len() as u32;
            extents.push(ImageExtent {
                file_offset: 0,
                ref_index: 0,
                blob_offset: 0,
                len: 4096,
            });
            inodes.push(inode(id, InodeKind::Regular, 4096, 1, start, 1));
        }
    }
    dirents.extend(files_dirents);
    let index = ImageIndex {
        config: ImageConfig::default(),
        refs: vec![blob],
        inodes,
        dirents,
        extents,
        string_pool: pool,
        xattrs: Default::default(),
    };
    let (id, _) = store.put_index(&index.to_envelope().unwrap()).unwrap();
    ImageReader::load(store, &id).unwrap()
}

fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn spread(v: &mut [f64]) -> String {
    v.sort_by(f64::total_cmp);
    format!("{:.2} ({:.2}-{:.2})", v[v.len() / 2], v[0], v[v.len() - 1])
}

/// One 4 KiB write into one file of images of 5k, 50k and 500k inodes: the overlay scan and
/// delta (`image_delta`), the in-place commit (`commit_image_delta`) and, for the same change
/// as a path operation, the replaying commit (`apply_overlay_to_image`). Run with
/// `cargo test --release -p rvisor-warden --test rootfs_overlay_export -- --ignored --nocapture`.
#[test]
#[ignore = "benchmark: cargo test --release -p rvisor-warden --test rootfs_overlay_export -- --ignored --nocapture"]
fn bench_export_one_file_change_vs_image_size() {
    const TRIALS: usize = 5;
    println!(
        "| inodes | index bytes | scan + delta (ms) | in-place commit (ms) | replay commit (ms) | data blobs |"
    );
    println!("|---|---|---|---|---|---|");
    for (dirs, files) in [(50u32, 100u32), (500, 100), (500, 1000)] {
        let mem = Arc::new(MemoryStore::new());
        let store: Arc<dyn BlobStore> = Arc::clone(&mem) as _;
        let base = synthetic_image(store.as_ref(), dirs, files);
        let index_bytes = base.index().encode_payload().unwrap().len();
        let (mut scan, mut commit, mut replay) = (Vec::new(), Vec::new(), Vec::new());
        let mut blobs = 0;
        for trial in 0..TRIALS {
            let sb = Sandbox::mount(&store, &base.image_id());
            let path = format!("/d{:05}/f{:05}", trial as u32 % dirs, 42 % files);
            sb.pwrite(&path, 0, &[trial as u8 + 1; 4096]);
            let efs = sb.fs.as_ref().unwrap().extent_root().unwrap();

            let t = Instant::now();
            let delta = image_delta(
                efs,
                &sb.thread,
                &base,
                &rvisor_warden::fs_mount::MOUNTPOINTS,
            )
            .unwrap();
            scan.push(ms(t.elapsed()));
            let t = Instant::now();
            let out = commit_image_delta(store.as_ref(), &base, &delta, &IngestOptions::default())
                .unwrap();
            commit.push(ms(t.elapsed()));
            blobs = out.data_blobs_written;

            let mut ov = ImageOverlay::new();
            ov.write_file(&path, vec![trial as u8 + 1; 4096]).unwrap();
            let t = Instant::now();
            let replayed =
                apply_overlay_to_image(store.as_ref(), Some(&base), &ov, &IngestOptions::default())
                    .unwrap();
            replay.push(ms(t.elapsed()));
            assert_eq!(replayed.reader.inode_count(), out.reader.inode_count());
        }
        println!(
            "| {} | {} | {} | {} | {} | {} |",
            base.inode_count(),
            index_bytes,
            spread(&mut scan),
            spread(&mut commit),
            spread(&mut replay),
            blobs
        );
    }
}
