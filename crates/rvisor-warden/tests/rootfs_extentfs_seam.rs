#![forbid(unsafe_code)]

//! M2 rootfs seam: an ingested `RVIM` image served as `/` through `ExtentFs`
//! (`rvisor_warden::rootfs`), checked at the VFS level on any host and end to end
//! with a real musl-static guest on Linux `aarch64` / `x86_64`.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_image::{ImageConfig, IngestOptions, ingest_dir};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_fs::{
    DEFAULT_MAX_COPYUP_EXTENT_SIZE, DT_LNK, DT_REG, ExtentFs, ExtentImageSource, FdTable,
    OpenFlags, StandaloneFileContentHost, Vfs,
};
use rvisor_kernel_table::Handle;
use rvisor_kernel_table::QuiescenceDomain;
use rvisor_kernel_task::TaskTables;
use rvisor_warden::error::WardenError;
use rvisor_warden::fs_mount::{RootSource, SandboxFs, SandboxFsConfig};
use rvisor_warden::rootfs::RvimExtentImageSource;
use rvisor_warden::runtime::ensure_host_initialized;

const BIG_LEN: usize = 16 * 1024 * 1024;
const GREETING: &[u8] = b"hello from an RVIM rootfs\n";

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rvisor-rootfs-{label}-{}-{n}", std::process::id()));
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

/// Write a host rootfs tree (with executable `extra` files, `/etc/link -> greeting`,
/// `/etc/hard` hardlinked to `/etc/greeting`, and `/bin/{sh,cat,sleep} -> busybox`) and ingest it
/// into a fresh `LocalDirStore` with image working dir `working_dir`.
fn ingest_tree(
    tmp: &TempDir,
    extra: &[(&str, &[u8])],
    working_dir: &str,
) -> (Arc<dyn BlobStore>, RvimExtentImageSource) {
    let root = tmp.0.join("rootfs");
    for dir in ["etc", "bin", "data", "proc", "dev", "tmp"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(root.join("etc/greeting"), GREETING).unwrap();
    fs::write(root.join("etc/meta"), b"metadata only\n").unwrap();
    fs::write(root.join("etc/doomed"), b"unlink me\n").unwrap();
    fs::write(root.join("data/big"), pattern(BIG_LEN)).unwrap();
    symlink("greeting", root.join("etc/link")).unwrap();
    fs::hard_link(root.join("etc/greeting"), root.join("etc/hard")).unwrap();
    symlink("busybox", root.join("bin/sh")).unwrap();
    symlink("busybox", root.join("bin/cat")).unwrap();
    symlink("busybox", root.join("bin/sleep")).unwrap();
    for (path, bytes) in extra {
        fs::write(root.join(path), bytes).unwrap();
        fs::set_permissions(root.join(path), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(tmp.0.join("blobs")).unwrap());
    let config = ImageConfig {
        working_dir: working_dir.into(),
        ..ImageConfig::default()
    };
    let ingested = ingest_dir(store.as_ref(), &root, config, &IngestOptions::default()).unwrap();
    let source = RvimExtentImageSource::load(Arc::clone(&store), &ingested.image_id).unwrap();
    (store, source)
}

/// A `SandboxFs` with an `RVIM` root over a standalone page cache, plus a pinned share of
/// its root `FsContext` and the init FD table.
struct Mounted {
    fs: Option<SandboxFs>,
    fds: Arc<FdTable>,
    ctx: Handle<FsContext>,
    thread: rvisor_kernel_table::RegisteredThread,
    pool: Arc<ExtentPool>,
}

/// Borrowed accessors, so tests read `g.vfs()`, `g.fs_context()`, ...
struct View<'a>(&'a Mounted);

impl<'a> View<'a> {
    fn vfs(&self) -> &'a Arc<Vfs> {
        self.0.fs.as_ref().unwrap().vfs()
    }

    fn fs_context(&self) -> Handle<FsContext> {
        self.0.ctx
    }

    fn fd_table(&self) -> &'a FdTable {
        &self.0.fds
    }

    fn rootfs(&self) -> &'a ExtentFs {
        self.0.fs.as_ref().unwrap().extent_root().unwrap()
    }
}

impl Mounted {
    fn new(source: Arc<RvimExtentImageSource>) -> Self {
        Self::with_cwd(source, b"").unwrap_or_else(|(e, _)| panic!("mount: {e}"))
    }

    /// Mount and `chdir` to `cwd` (as the launch does for an image `working_dir`); on
    /// failure return the error and the sandbox pool.
    fn with_cwd(
        source: Arc<RvimExtentImageSource>,
        cwd: &[u8],
    ) -> Result<Self, (WardenError, Arc<ExtentPool>)> {
        ensure_host_initialized();
        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let thread = quiescence.register();
        let pool = Arc::new(ExtentPool::with_min_slab_pages(512));
        let host = StandaloneFileContentHost::new(Arc::clone(&pool));
        let config = SandboxFsConfig::with_root(RootSource::Image(source));
        let fs = match SandboxFs::build(&thread, &tasks, host, config) {
            Ok(fs) => fs,
            Err(err) => return Err((err, pool)),
        };
        if !cwd.is_empty()
            && let Err(err) = fs.chdir(&thread, cwd)
        {
            fs.teardown(&thread);
            return Err((err, pool));
        }
        let (fds, ctx) = fs.init_task_files(&thread);
        Ok(Self {
            fs: Some(fs),
            fds,
            ctx: ctx.expect("root fs context"),
            thread,
            pool,
        })
    }

    /// Tear down and return the pool's remaining live frames.
    fn finish(mut self) -> usize {
        self.release();
        self.pool.live_frames()
    }

    fn release(&mut self) {
        if let Some(fs) = self.fs.take() {
            fs.vfs().unpin_fs_context(&self.thread, self.ctx);
            fs.teardown(&self.thread);
        }
    }

    fn g(&self) -> View<'_> {
        View(self)
    }

    fn open(&self, path: &[u8], flags: OpenFlags) -> Result<u32, Errno> {
        let g = self.g();
        g.vfs()
            .open(&self.thread, g.fs_context(), g.fd_table(), path, flags, 0)
    }

    fn pread(&self, fd: u32, off: u64, len: usize) -> Vec<u8> {
        let mut buf = vec![0u8; len];
        let n = self
            .g()
            .vfs()
            .pread(&self.thread, self.g().fd_table(), fd, off, &mut buf)
            .unwrap();
        buf.truncate(n);
        buf
    }

    fn read_all(&self, path: &[u8]) -> Vec<u8> {
        let fd = self.open(path, OpenFlags::RDONLY).unwrap();
        let mut out = Vec::new();
        loop {
            let chunk = self.pread(fd, out.len() as u64, 64 * 1024);
            if chunk.is_empty() {
                break;
            }
            out.extend_from_slice(&chunk);
        }
        self.close(fd);
        out
    }

    fn close(&self, fd: u32) {
        self.g()
            .vfs()
            .close(&self.thread, self.g().fd_table(), fd)
            .unwrap();
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        self.release();
    }
}

fn copyup_unit_len(source: &RvimExtentImageSource, path: &str, off: u64) -> u64 {
    let reader = source.reader();
    let ino = reader.resolve_path(path).unwrap().unwrap();
    let ext = reader
        .file_extents(ino)
        .unwrap()
        .into_iter()
        .find(|e| e.file_offset <= off && off < e.file_offset + u64::from(e.len))
        .expect("extent covering offset");
    let rel = off - ext.file_offset;
    let unit_start = rel - rel % DEFAULT_MAX_COPYUP_EXTENT_SIZE;
    (u64::from(ext.len) - unit_start).min(DEFAULT_MAX_COPYUP_EXTENT_SIZE)
}

#[test]
fn rvim_rootfs_reads_files_and_mounts_proc_dev_tmp() {
    let tmp = TempDir::new("read");
    let (_store, source) = ingest_tree(&tmp, &[], "");
    let m = Mounted::new(Arc::new(source));

    assert_eq!(m.read_all(b"/etc/greeting"), GREETING);
    assert_eq!(m.read_all(b"/data/big"), pattern(BIG_LEN));
    assert_eq!(
        m.open(b"/etc/missing", OpenFlags::RDONLY),
        Err(Errno::ENOENT)
    );

    let g = m.g();
    let stat = g
        .vfs()
        .stat(&m.thread, g.fs_context(), b"/data/big")
        .unwrap();
    assert_eq!(stat.size, BIG_LEN as u64);
    for path in [&b"/proc/meminfo"[..], b"/dev/null", b"/tmp"] {
        g.vfs()
            .stat(&m.thread, g.fs_context(), path)
            .unwrap_or_else(|e| panic!("stat {}: {e:?}", String::from_utf8_lossy(path)));
    }
    assert_eq!(g.rootfs().stats().data_extents_copied_up, 0);
}

#[test]
fn partial_4k_write_in_16mib_file_copies_up_one_extent() {
    let tmp = TempDir::new("copyup");
    let (_store, source) = ingest_tree(&tmp, &[], "");
    const OFF: u64 = 5 * 1024 * 1024 + 8192;
    let unit = copyup_unit_len(&source, "/data/big", OFF);
    let m = Mounted::new(Arc::new(source));

    let fd = m.open(b"/data/big", OpenFlags::RDWR).unwrap();
    let patch = vec![0xA5u8; 4096];
    let g = m.g();
    let n = g
        .vfs()
        .pwrite(&m.thread, g.fd_table(), fd, OFF, &patch)
        .unwrap();
    assert_eq!(n, patch.len());

    let stats = g.rootfs().stats();
    assert_eq!(stats.data_extents_copied_up, 1);
    assert_eq!(stats.data_bytes_copied_up, unit);
    assert!(unit < BIG_LEN as u64);

    let mut want = pattern(BIG_LEN);
    want[OFF as usize..OFF as usize + patch.len()].copy_from_slice(&patch);
    m.close(fd);
    assert_eq!(m.read_all(b"/data/big"), want);
    assert_eq!(g.rootfs().stats().data_extents_copied_up, 1);
}

/// Over a `LocalDirStore` the adapter opts in to `direct_reads`: reads of an untouched file
/// fill no page cache, and stay correct for concurrent readers, after a write into a page
/// already read, and after truncation.
#[test]
fn direct_reads_skip_the_page_cache_and_track_writes_and_truncation() {
    let tmp = TempDir::new("direct");
    let (_store, source) = ingest_tree(&tmp, &[], "");
    assert!(source.direct_reads());
    let m = Mounted::new(Arc::new(source));
    let frames = m.pool.live_frames();
    let mut want = pattern(BIG_LEN);
    assert_eq!(m.read_all(b"/data/big"), want);
    assert_eq!(m.pool.live_frames(), frames, "read filled the page cache");

    let fd = m.open(b"/data/big", OpenFlags::RDWR).unwrap();
    std::thread::scope(|s| {
        for t in 0..4u64 {
            let (m, want) = (&m, &want);
            s.spawn(move || {
                let thread = m.g().vfs().quiescence().register();
                for i in 0..64u64 {
                    let off = (t * 977 + i * 65_537) % (BIG_LEN as u64 - 8192);
                    let mut buf = vec![0u8; 8192];
                    let n = m
                        .g()
                        .vfs()
                        .pread(&thread, m.g().fd_table(), fd, off, &mut buf)
                        .unwrap();
                    assert_eq!(buf[..n], want[off as usize..off as usize + n]);
                }
            });
        }
    });

    const OFF: u64 = 3 * 1024 * 1024 + 100;
    assert_eq!(
        m.pread(fd, OFF - 100, 4096),
        want[OFF as usize - 100..][..4096]
    );
    let g = m.g();
    g.vfs()
        .pwrite(&m.thread, g.fd_table(), fd, OFF, &[0xA5; 300])
        .unwrap();
    want[OFF as usize..OFF as usize + 300].fill(0xA5);
    assert_eq!(
        m.pread(fd, OFF - 100, 4096),
        want[OFF as usize - 100..][..4096]
    );
    assert_eq!(m.read_all(b"/data/big"), want);

    const SHORT: usize = 5 * 1024 * 1024 + 7;
    g.vfs()
        .truncate(&m.thread, g.fs_context(), b"/data/big", SHORT as u64)
        .unwrap();
    assert_eq!(m.read_all(b"/data/big"), want[..SHORT]);
    g.vfs()
        .truncate(&m.thread, g.fs_context(), b"/data/big", BIG_LEN as u64)
        .unwrap();
    want[SHORT..].fill(0);
    assert_eq!(m.read_all(b"/data/big"), want);
    m.close(fd);
    assert_eq!(m.finish(), 0);
}

#[test]
fn chmod_copies_metadata_only_and_unlink_leaves_whiteout() {
    let tmp = TempDir::new("meta");
    let (_store, source) = ingest_tree(&tmp, &[], "");
    let etc = u64::from(source.reader().resolve_path("/etc").unwrap().unwrap().0);
    let m = Mounted::new(Arc::new(source));
    let g = m.g();
    let before = g.rootfs().stats();

    g.vfs()
        .chmod(&m.thread, g.fs_context(), b"/etc/meta", 0o600)
        .unwrap();
    let stat = g
        .vfs()
        .stat(&m.thread, g.fs_context(), b"/etc/meta")
        .unwrap();
    assert_eq!(stat.mode & 0o7777, 0o600);
    let stats = g.rootfs().stats();
    assert_eq!(stats.metadata_copyups, before.metadata_copyups + 1);
    assert_eq!(stats.data_extents_copied_up, 0);
    assert_eq!(stats.data_bytes_copied_up, 0);
    assert_eq!(m.read_all(b"/etc/meta"), b"metadata only\n");

    g.vfs()
        .unlink(&m.thread, g.fs_context(), b"/etc/doomed")
        .unwrap();
    assert!(g.rootfs().has_whiteout(etc, b"doomed"));
    assert_eq!(
        g.rootfs().stats().whiteouts_created,
        before.whiteouts_created + 1
    );
    assert_eq!(
        m.open(b"/etc/doomed", OpenFlags::RDONLY),
        Err(Errno::ENOENT)
    );
    let dir = m
        .open(b"/etc", OpenFlags::RDONLY | OpenFlags::DIRECTORY)
        .unwrap();
    let names: Vec<Vec<u8>> = g
        .vfs()
        .readdir(&m.thread, g.fd_table(), dir, 64)
        .unwrap()
        .into_iter()
        .map(|d| d.name)
        .collect();
    assert!(names.iter().any(|n| n == b"greeting"));
    assert!(!names.iter().any(|n| n == b"doomed"));
    m.close(dir);
}

#[test]
fn symlinks_and_hardlinks_resolve_through_the_image() {
    let tmp = TempDir::new("links");
    let (_store, source) = ingest_tree(&tmp, &[], "");
    let m = Mounted::new(Arc::new(source));
    let g = m.g();

    assert_eq!(m.read_all(b"/etc/link"), GREETING);
    assert_eq!(m.read_all(b"/etc/hard"), GREETING);
    let target = g
        .vfs()
        .readlink(&m.thread, g.fs_context(), b"/etc/link")
        .unwrap();
    assert_eq!(target, b"greeting");
    let busybox = g
        .vfs()
        .readlink(&m.thread, g.fs_context(), b"/bin/sh")
        .unwrap();
    assert_eq!(busybox, b"busybox");

    let orig = g
        .vfs()
        .stat(&m.thread, g.fs_context(), b"/etc/greeting")
        .unwrap();
    let hard = g
        .vfs()
        .stat(&m.thread, g.fs_context(), b"/etc/hard")
        .unwrap();
    assert_eq!(hard.ino, orig.ino);
    assert_eq!(hard.nlink, 2);

    let dir = m
        .open(b"/etc", OpenFlags::RDONLY | OpenFlags::DIRECTORY)
        .unwrap();
    let entries = g.vfs().readdir(&m.thread, g.fd_table(), dir, 64).unwrap();
    let dtype = |name: &[u8]| entries.iter().find(|d| d.name == name).unwrap().d_type;
    assert_eq!(dtype(b"link"), DT_LNK);
    assert_eq!(dtype(b"hard"), DT_REG);
    m.close(dir);
}

#[test]
fn working_dir_sets_cwd_and_a_missing_one_is_an_error() {
    let tmp = TempDir::new("cwd");
    let (_store, source) = ingest_tree(&tmp, &[], "");
    let source = Arc::new(source);

    let m = Mounted::with_cwd(Arc::clone(&source), b"/etc")
        .unwrap_or_else(|(e, _)| panic!("mount: {e}"));
    assert_eq!(m.read_all(b"greeting"), GREETING);
    assert_eq!(m.read_all(b"../etc/link"), GREETING);
    drop(m);

    let (err, pool) = Mounted::with_cwd(Arc::clone(&source), b"/missing")
        .err()
        .expect("mount must fail");
    assert!(
        matches!(
            err,
            WardenError::Fs {
                errno: Errno::ENOENT,
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(pool.live_frames(), 0);
    let (err, _) = Mounted::with_cwd(source, b"/etc/greeting")
        .err()
        .expect("mount must fail");
    assert!(
        matches!(
            err,
            WardenError::Fs {
                errno: Errno::ENOTDIR,
                ..
            }
        ),
        "{err}"
    );
}

#[test]
fn teardown_releases_every_page_cache_frame() {
    let tmp = TempDir::new("teardown");
    let (_store, source) = ingest_tree(&tmp, &[], "");
    let m = Mounted::new(Arc::new(source));
    assert_eq!(m.read_all(b"/data/big").len(), BIG_LEN);
    let fd = m.open(b"/data/big", OpenFlags::RDWR).unwrap();
    let g = m.g();
    g.vfs()
        .pwrite(&m.thread, g.fd_table(), fd, 4096, &[1u8; 4096])
        .unwrap();
    assert!(m.pool.live_frames() > 0);
    m.close(fd);
    assert_eq!(m.finish(), 0);
}

/// A memory-only capture of an opaque image source must still refuse its missing filesystem.
#[test]
fn snapshot_guard_refuses_an_image_root() {
    let tmp = TempDir::new("guard");
    let (_store, source) = ingest_tree(&tmp, &[], "");
    let m = Mounted::new(Arc::new(source));
    let refusal =
        m.fs.as_ref()
            .unwrap()
            .snapshot_guard()
            .check()
            .expect_err("an image root is not captured")
            .to_string();
    assert!(
        refusal.contains("root filesystem is not captured"),
        "{refusal}"
    );
    assert_eq!(m.finish(), 0);
}

/// The adapter's 64 KiB blob fetch (one ExtentFs read-ahead window), then cold (fresh mount,
/// first touch) vs warm (page cache) `pread` through ExtentFs over the adapter, against the
/// same file read from host disk. Run with `--release --ignored --nocapture`.
#[test]
#[ignore = "benchmark: cargo test --release -p rvisor-warden --test rootfs_extentfs_seam -- --ignored --nocapture"]
fn bench_rootfs_pread_cold_warm_vs_host() {
    use std::os::unix::fs::FileExt;

    const ITERS: usize = 16;
    let tmp = TempDir::new("bench");
    let (_store, source) = ingest_tree(&tmp, &[], "");
    let source = Arc::new(source);
    let host_file = fs::File::open(tmp.0.join("rootfs/data/big")).unwrap();

    let ino = source.reader().resolve_path("/data/big").unwrap().unwrap();
    let extents = source.file_extents(u64::from(ino.0)).unwrap();
    let mut buf = vec![0u8; 64 * 1024];
    let mut fetch = Vec::new();
    for i in 0..ITERS {
        let e = extents[i % extents.len()];
        let t = Instant::now();
        source.read_blob_range(e.blob_id, 0, &mut buf).unwrap();
        fetch.push(t.elapsed().as_secs_f64() * 1e6);
    }
    println!(
        "adapter read_blob_range 64 KiB (us): {}",
        spread(&mut fetch)
    );
    println!("| read | extentfs cold (us) | extentfs warm (us) | host file (us) |");
    println!("|---|---|---|---|");
    for len in [4096usize, 1024 * 1024] {
        let (mut cold, mut warm, mut host) = (Vec::new(), Vec::new(), Vec::new());
        for i in 0..ITERS {
            let m = Mounted::new(Arc::clone(&source));
            let fd = m.open(b"/data/big", OpenFlags::RDONLY).unwrap();
            let off = (i * 2 * 1024 * 1024 % (BIG_LEN - len)) as u64;
            let t = Instant::now();
            assert_eq!(m.pread(fd, off, len).len(), len);
            cold.push(t.elapsed().as_secs_f64() * 1e6);
            let t = Instant::now();
            assert_eq!(m.pread(fd, off, len).len(), len);
            warm.push(t.elapsed().as_secs_f64() * 1e6);
            m.close(fd);
            let mut buf = vec![0u8; len];
            let t = Instant::now();
            host_file.read_exact_at(&mut buf, off).unwrap();
            host.push(t.elapsed().as_secs_f64() * 1e6);
        }
        println!(
            "| {} KiB | {} | {} | {} |",
            len / 1024,
            spread(&mut cold),
            spread(&mut warm),
            spread(&mut host)
        );
    }
}

fn spread(v: &mut [f64]) -> String {
    v.sort_by(f64::total_cmp);
    format!(
        "{:.1} (min {:.1}, max {:.1})",
        v[v.len() / 2],
        v[0],
        v[v.len() - 1]
    )
}

// ============================================================================
// Live guest: musl-static `cat-file` booted with the image as `/`
// ============================================================================

#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
mod live {
    use std::collections::BTreeMap;
    use std::process::{Command, Stdio};
    use std::sync::MutexGuard;
    use std::time::Duration;

    use rvisor_kernel_sys::TaskExit;
    use rvisor_protocol::{HostArch, JobId};
    use rvisor_warden::error::WardenError;
    use rvisor_warden::image::resolve_image_boot;
    use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};
    use rvisor_warden_snapshot::CaptureOptions;

    use super::*;

    const GUEST_TIMEOUT: Duration = Duration::from_secs(60);

    static CONSOLE: Mutex<Vec<u8>> = Mutex::new(Vec::new());
    static CONSOLE_USER: Mutex<()> = Mutex::new(());

    /// Captures the process-wide guest console; one in-process guest at a time.
    struct Console {
        _user: MutexGuard<'static, ()>,
    }

    impl Console {
        fn capture() -> Self {
            let user = CONSOLE_USER.lock().unwrap_or_else(|e| e.into_inner());
            CONSOLE.lock().unwrap().clear();
            set_console_sink(Some(Arc::new(|b: &[u8]| {
                CONSOLE.lock().unwrap().extend_from_slice(b)
            })));
            Self { _user: user }
        }

        fn bytes(&self) -> Vec<u8> {
            CONSOLE.lock().unwrap().clone()
        }
    }

    impl Drop for Console {
        fn drop(&mut self) {
            set_console_sink(None);
        }
    }

    fn target_triple() -> &'static str {
        if cfg!(target_arch = "aarch64") {
            "aarch64-unknown-linux-musl"
        } else {
            "x86_64-unknown-linux-musl"
        }
    }

    fn build_cat_file(out_dir: &Path) -> Vec<u8> {
        fs::read(build_fixture(out_dir, "cat_file")).unwrap()
    }

    /// Compile `fixtures/<name>.rs` musl-static into `out_dir/<name>`.
    fn build_fixture(out_dir: &Path, name: &str) -> PathBuf {
        build_guest(out_dir, &format!("../../fixtures/{name}.rs"))
    }

    fn build_guest(out_dir: &Path, source: &str) -> PathBuf {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join(source);
        let out = out_dir.join(source.file_stem().unwrap());
        let status = Command::new("rustc")
            .args([
                "--edition=2024",
                "--target",
                target_triple(),
                "-C",
                "linker=rust-lld",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-O",
                "-o",
            ])
            .arg(&out)
            .arg(&source)
            .status()
            .expect("invoke rustc for fixture");
        assert!(status.success(), "rustc {}: {status}", source.display());
        out
    }

    /// The cat fixture as `/bin/busybox`, reachable through `/bin/sh -> busybox`.
    fn image_with_cat(
        tmp: &TempDir,
        working_dir: &str,
    ) -> (Arc<dyn BlobStore>, RvimExtentImageSource) {
        let elf = build_cat_file(&tmp.0);
        ingest_tree(tmp, &[("bin/busybox", &elf)], working_dir)
    }

    fn hex(id: &rvisor_blob::BlobId) -> String {
        id.to_bytes().iter().map(|b| format!("{b:02x}")).collect()
    }

    /// `sh greeting link hard` in working dir `/etc`: `sh` resolves through `PATH` to the
    /// `/bin/sh -> busybox` symlink, and the guest opens relative paths against its cwd.
    #[test]
    fn guest_reads_file_from_rvim_root_and_exits_zero() {
        let tmp = TempDir::new("live");
        let (store, source) = image_with_cat(&tmp, "/etc");
        let image_id = source.reader().image_id();
        let argv = ["sh", "greeting", "link", "hard"]
            .map(String::from)
            .to_vec();
        let boot = resolve_image_boot(&store, &image_id, argv, &[]).unwrap();
        assert!(boot.rootfs.is_some());
        assert_eq!(boot.execfn, b"/bin/sh");

        let console = Console::capture();
        let mut sandbox = RunningSandbox::launch_native(boot).expect("launch");
        let arch = if cfg!(target_arch = "aarch64") {
            HostArch::Arm64
        } else {
            HostArch::X86_64
        };
        let snap =
            sandbox.snapshot_live(&store, CaptureOptions::durable_full(JobId::new(1, 1), arch));
        match snap {
            Err(WardenError::SandboxExited) => {}
            Err(other) => panic!("image-root snapshot failed: {other}"),
            Ok(c) => assert!(
                c.manifest
                    .fs_roots
                    .iter()
                    .any(|r| r.mount_path == "/" && r.root_blob == image_id)
            ),
        }
        let deadline = Instant::now() + GUEST_TIMEOUT;
        let done = loop {
            if let Some(c) = sandbox.recv_completion_timeout(Duration::from_millis(50)) {
                break c;
            }
            assert!(Instant::now() < deadline, "guest timed out");
        };

        let out = console.bytes();
        assert_eq!(
            done.result.expect("run loop"),
            TaskExit::GroupExited(0),
            "stdout={:?}",
            String::from_utf8_lossy(&out)
        );
        assert_eq!(out, GREETING.repeat(3));
        assert_eq!(done.live_frames_after_teardown, 0);
    }

    fn run_fd_owner_guest(mode: &str) -> String {
        let tmp = TempDir::new(mode);
        let elf = fs::read(build_guest(&tmp.0, "tests/guests/unshared_files.rs")).unwrap();
        let (store, source) = ingest_tree(&tmp, &[("bin/probe", &elf)], "/");
        let boot = resolve_image_boot(
            &store,
            &source.reader().image_id(),
            vec!["/bin/probe".into(), mode.into()],
            &[],
        )
        .unwrap();
        let console = Console::capture();
        let mut sandbox = RunningSandbox::launch_native(boot).unwrap();
        let done = sandbox
            .recv_completion_timeout(GUEST_TIMEOUT)
            .expect("guest timed out");
        let output = String::from_utf8(console.bytes()).unwrap();
        assert_eq!(done.result.unwrap(), TaskExit::GroupExited(0), "{output}");
        assert_eq!(done.live_frames_after_teardown, 0);
        output
    }

    #[test]
    fn fd_owner_init_exec_then_peer_exit_closes_writer() {
        let output = run_fd_owner_guest("pipe");
        assert!(output.contains("pipe read Ok(0)"), "{output}");
    }

    #[test]
    fn fd_owner_proc_lists_init_replacement() {
        let output = run_fd_owner_guest("proc");
        assert!(
            output.contains("fds [0, 1, 2, 3, 4] target \"/etc/meta\""),
            "{output}"
        );
    }

    #[test]
    fn snapshot_captures_init_fds_after_exec_unshares_files() {
        use rvisor_kernel_fs::{OpenFileTarget, VfsSnapshot};
        use rvisor_kernel_task::TaskTreeSnapshot;
        use rvisor_warden_snapshot::TableImageIndex;

        let tmp = TempDir::new("snapshot-unshared");
        let elf = fs::read(build_guest(&tmp.0, "tests/guests/unshared_files.rs")).unwrap();
        let (store, source) = ingest_tree(&tmp, &[("bin/probe", &elf)], "/");
        let boot = resolve_image_boot(
            &store,
            &source.reader().image_id(),
            vec!["/bin/probe".into()],
            &[],
        )
        .unwrap();
        let console = Console::capture();
        let mut sandbox = RunningSandbox::launch_native(boot).unwrap();
        let deadline = Instant::now() + GUEST_TIMEOUT;
        let output = loop {
            let in_time = Instant::now() < deadline;
            let output = String::from_utf8(console.bytes()).unwrap();
            if output.ends_with('\n') && output.lines().any(|line| line.starts_with("opened ")) {
                break output;
            }
            let done = sandbox.recv_completion_timeout(Duration::from_millis(5));
            assert!(
                done.is_none() && in_time,
                "guest did not report its descriptors: {}",
                String::from_utf8_lossy(&console.bytes())
            );
        };
        let fd = |prefix| -> u32 {
            output
                .lines()
                .find_map(|line| line.strip_prefix(prefix))
                .unwrap()
                .parse()
                .unwrap()
        };
        let opened = fd("opened ");
        let closed = fd("closed ");
        assert_ne!(opened, closed);
        let arch = if cfg!(target_arch = "aarch64") {
            HostArch::Arm64
        } else {
            HostArch::X86_64
        };
        let capture =
            sandbox.snapshot_live(&store, CaptureOptions::durable_full(JobId::new(2, 1), arch));
        sandbox.send_sigkill().unwrap();
        assert_eq!(
            sandbox
                .recv_completion_timeout(GUEST_TIMEOUT)
                .unwrap()
                .live_frames_after_teardown,
            0
        );
        let manifest = capture.unwrap().manifest;
        let tree = manifest.table_entry("task_tables_rvpt0001").unwrap();
        let bytes = TableImageIndex::load_from(store.as_ref(), &tree.image_blob)
            .unwrap()
            .load_base_bytes(store.as_ref())
            .unwrap();
        let tree = TaskTreeSnapshot::decode(&bytes).unwrap();
        let init = tree.tasks.iter().find(|task| task.tid == 1).unwrap();
        let root = manifest
            .fs_roots
            .iter()
            .find(|r| r.fs_kind == "vfs_rvfs0001")
            .unwrap();
        let vfs = VfsSnapshot::decode(&store.get_verified(&root.root_blob).unwrap()).unwrap();
        let table = vfs
            .fd_tables
            .iter()
            .find(|t| t.table_id == init.resources.fd_table_id)
            .unwrap();
        assert!(
            table.entries.iter().all(|e| e.fd != closed),
            "captured close-on-exec fd {closed}"
        );
        let entry = table
            .entries
            .iter()
            .find(|e| e.fd == opened)
            .expect("post-exec fd");
        assert!(matches!(&vfs.open_files[entry.ofd_id as usize].target,
            OpenFileTarget::ImagePath { path, .. } if path == b"/etc/meta"));
    }

    #[test]
    fn restore_closes_unused_fd_table() {
        use rvisor_kernel_fs::VfsSnapshot;

        let tmp = TempDir::new("unused-fd-table");
        let elf = fs::read(build_guest(&tmp.0, "tests/guests/rebind_listener.rs")).unwrap();
        let (store, source) = ingest_tree(&tmp, &[("bin/probe", &elf)], "/");
        let boot = resolve_image_boot(
            &store,
            &source.reader().image_id(),
            vec!["/bin/probe".into()],
            &[],
        )
        .unwrap();
        let console = Console::capture();
        let mut original = RunningSandbox::launch_native(boot).unwrap();
        let deadline = Instant::now() + GUEST_TIMEOUT;
        while !console.bytes().ends_with(b"LISTENING\n") {
            assert!(Instant::now() < deadline, "guest did not bind listener");
            std::thread::sleep(Duration::from_millis(5));
        }
        let arch = if cfg!(target_arch = "aarch64") {
            HostArch::Arm64
        } else {
            HostArch::X86_64
        };
        let mut manifest = original
            .snapshot_live(&store, CaptureOptions::durable_full(JobId::new(2, 1), arch))
            .unwrap()
            .manifest;
        original.send_sigkill().unwrap();
        original.recv_completion_timeout(GUEST_TIMEOUT).unwrap();

        let root = manifest
            .fs_roots
            .iter_mut()
            .find(|r| r.fs_kind == "vfs_rvfs0001")
            .unwrap();
        let mut vfs = VfsSnapshot::decode(&store.get_verified(&root.root_blob).unwrap()).unwrap();
        assert_eq!(vfs.fd_tables.len(), 1);
        let mut unused = vfs.fd_tables[0].clone();
        unused.table_id += 1;
        vfs.fd_tables.push(unused);
        root.root_blob = store.put_data(&vfs.encode()).unwrap().0;
        let id = manifest.commit(store.as_ref()).unwrap().0;
        let (mut restored, _) = RunningSandbox::restore_native(
            &store,
            &id,
            rvisor_warden_snapshot::RestoreOptions::resume(1),
        )
        .unwrap();
        let deadline = Instant::now() + GUEST_TIMEOUT;
        while !console.bytes().ends_with(b"MASTER CLOSED\n") {
            assert!(Instant::now() < deadline, "guest did not close PTY master");
            std::thread::sleep(Duration::from_millis(5));
        }
        let capture =
            restored.snapshot_live(&store, CaptureOptions::durable_full(JobId::new(2, 1), arch));
        restored
            .guestfs()
            .publish_maintenance(
                "rebind",
                rvisor_warden_guestfs::MaintenanceKind::Pause,
                u64::MAX,
            )
            .unwrap();
        let done = restored
            .recv_completion_timeout(GUEST_TIMEOUT)
            .expect("restored guest exit");
        capture.expect("live snapshot after restoring an unused fd table");
        assert_eq!(
            done.result.unwrap(),
            TaskExit::GroupExited(0),
            "{}",
            String::from_utf8_lossy(&console.bytes())
        );
    }

    #[test]
    fn restored_image_preserves_open_file_and_memory() {
        run_image_checkpoint(false);
    }

    #[test]
    fn image_checkpoint_refuses_cached_bytes_beyond_eof() {
        run_image_checkpoint(true);
    }

    fn run_image_checkpoint(dirty_tail: bool) {
        let tmp = TempDir::new("restore");
        let elf = fs::read(build_fixture(&tmp.0, "image_checkpoint")).unwrap();
        let (store, source) = ingest_tree(&tmp, &[("bin/probe", &elf)], "/");
        let image = source.reader().image_id();
        let mut argv = vec!["/bin/probe".into()];
        if dirty_tail {
            argv.push("dirty-tail".into());
        }
        let boot = resolve_image_boot(&store, &image, argv, &[]).unwrap();
        let console = Console::capture();
        let mut original = RunningSandbox::launch_native(boot).unwrap();
        let deadline = Instant::now() + GUEST_TIMEOUT;
        while !console.bytes().windows(6).any(|b| b == b"READY\n") {
            assert!(
                Instant::now() < deadline,
                "{}",
                String::from_utf8_lossy(&console.bytes())
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let arch = if cfg!(target_arch = "aarch64") {
            HostArch::Arm64
        } else {
            HostArch::X86_64
        };
        // A pre-seeded index can have missing children in a distinct destination.
        let destination: Arc<dyn BlobStore> =
            Arc::new(LocalDirStore::open(tmp.0.join("snapshot-store")).unwrap());
        destination
            .put(&image, &store.get_verified(&image).unwrap())
            .unwrap();
        let capture = original.snapshot_live(
            &destination,
            CaptureOptions::durable_full(JobId::new(2, 1), arch),
        );
        if dirty_tail {
            let err = capture.expect_err("must refuse nonzero cache bytes past EOF");
            assert!(err.to_string().contains("cached bytes past EOF"), "{err}");
            original.send_sigkill().unwrap();
            assert_eq!(
                original
                    .recv_completion_timeout(GUEST_TIMEOUT)
                    .unwrap()
                    .live_frames_after_teardown,
                0
            );
            return;
        }
        let committed = capture.unwrap();
        assert_eq!(committed.manifest.format_version, 3);
        assert!(
            committed
                .manifest
                .fs_roots
                .iter()
                .any(|r| r.mount_path == "/" && r.root_blob != image)
        );
        original.send_sigkill().unwrap();
        assert_eq!(
            original
                .recv_completion_timeout(GUEST_TIMEOUT)
                .unwrap()
                .live_frames_after_teardown,
            0
        );
        let (mut restored, _) = RunningSandbox::restore_native(
            &destination,
            &committed.manifest_id,
            rvisor_warden_snapshot::RestoreOptions::resume(1),
        )
        .unwrap();
        let done = restored
            .recv_completion_timeout(GUEST_TIMEOUT)
            .expect("restored guest exit");
        assert_eq!(
            done.result.unwrap(),
            TaskExit::GroupExited(0),
            "{}",
            String::from_utf8_lossy(&console.bytes())
        );
        assert_eq!(done.live_frames_after_teardown, 0);
        assert!(console.bytes().ends_with(b"PASS\n"));
    }

    /// An entry program whose inode claims 1 TiB (a hole past its extents) boots: the loader
    /// maps it from the image like `execve` does and never reads the whole file into memory.
    #[test]
    fn oversized_sparse_entry_program_boots_without_being_read() {
        let tmp = TempDir::new("live-huge");
        let (store, source) = image_with_cat(&tmp, "/");
        let reader = source.reader();
        let entry = reader.resolve_path("/bin/busybox").unwrap().unwrap();
        let mut index = reader.index().clone();
        index.inodes[entry.0 as usize - 1].size = 1 << 40;
        let (image_id, _) = store.put_index(&index.to_envelope().unwrap()).unwrap();

        let argv = ["/bin/busybox", "/etc/greeting"].map(String::from).to_vec();
        let boot = resolve_image_boot(&store, &image_id, argv, &[]).unwrap();
        let console = Console::capture();
        let mut sandbox = RunningSandbox::launch_native(boot).expect("launch");
        let done = sandbox
            .recv_completion_timeout(GUEST_TIMEOUT)
            .expect("guest finished");
        assert_eq!(done.result.ok(), Some(TaskExit::GroupExited(0)));
        assert_eq!(console.bytes(), GREETING);
        assert_eq!(done.live_frames_after_teardown, 0);
    }

    /// The guest maps files of the image (`MAP_PRIVATE`, read-only) and reads them through
    /// the mapping: a small file and all 16 MiB of `/data/big`, with the file closed.
    #[test]
    fn guest_mmaps_files_from_rvim_root() {
        let tmp = TempDir::new("mmap");
        let (store, source) = image_with_cat(&tmp, "");
        let argv = ["/bin/busybox", "--mmap", "/etc/greeting", "/data/big"]
            .map(String::from)
            .to_vec();
        let boot = resolve_image_boot(&store, &source.reader().image_id(), argv, &[]).unwrap();

        let console = Console::capture();
        let mut sandbox = RunningSandbox::launch_native(boot).expect("launch");
        let done = sandbox
            .recv_completion_timeout(GUEST_TIMEOUT)
            .expect("guest finished");

        let out = console.bytes();
        assert_eq!(done.result.ok(), Some(TaskExit::GroupExited(0)));
        assert_eq!(out.len(), GREETING.len() + BIG_LEN);
        assert!(out == [GREETING, &pattern(BIG_LEN)].concat());
        assert_eq!(done.live_frames_after_teardown, 0);
    }

    /// The static musl busybox from `cargo xtask fixtures`, or `None` (test skipped) when it
    /// has not been built; under `CI` a missing fixture fails (as `m2_busybox_acceptance`).
    fn busybox() -> Option<Vec<u8>> {
        let subdir = if cfg!(target_arch = "x86_64") {
            "x86_64-linux-musl"
        } else {
            "aarch64-linux-musl"
        };
        let bin = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/fixtures")
            .join(subdir)
            .join("busybox");
        match fs::read(&bin) {
            Ok(b) => Some(b),
            Err(_) if std::env::var_os("CI").is_some() => {
                panic!(
                    "{} missing: CI must run `cargo xtask fixtures` first",
                    bin.display()
                )
            }
            Err(_) => {
                eprintln!(
                    "SKIPPED: {} not built; run `cargo xtask fixtures`",
                    bin.display()
                );
                None
            }
        }
    }

    /// Real busybox from the image: `/bin/sh -> busybox` in working dir `/etc`; `sh` finds
    /// `sleep` and `cat` through `PATH`, forks and execs them from the image; `cat` reads a
    /// relative path and a symlink, and its stderr follows a `2>&1` to the console.
    #[test]
    fn busybox_sh_from_rvim_root() {
        let Some(busybox) = busybox() else { return };
        let tmp = TempDir::new("busybox");
        let (store, source) = ingest_tree(&tmp, &[("bin/busybox", &busybox)], "/etc");
        let script = "sleep 1 && cat greeting /etc/link && cat missing 2>&1 || echo ok";
        let argv = ["sh", "-c", script].map(String::from).to_vec();
        let env = ["PATH=/bin".to_owned()];
        let boot = resolve_image_boot(&store, &source.reader().image_id(), argv, &env).unwrap();

        let console = Console::capture();
        let mut sandbox = RunningSandbox::launch_native(boot).expect("launch");
        let done = sandbox
            .recv_completion_timeout(GUEST_TIMEOUT)
            .expect("busybox finished");

        let out = String::from_utf8_lossy(&console.bytes()).into_owned();
        assert_eq!(
            done.result.ok(),
            Some(TaskExit::GroupExited(0)),
            "stdout={out:?}"
        );
        let greeting = String::from_utf8_lossy(GREETING);
        assert_eq!(
            out,
            format!(
                "{greeting}{greeting}cat: can't open 'missing': No such file or directory\nok\n"
            )
        );
        assert_eq!(done.live_frames_after_teardown, 0);
    }

    #[test]
    fn missing_working_dir_fails_the_boot() {
        let tmp = TempDir::new("nocwd");
        let (store, source) = image_with_cat(&tmp, "/missing");
        let argv = ["/bin/sh", "/etc/greeting"].map(String::from).to_vec();
        let boot = resolve_image_boot(&store, &source.reader().image_id(), argv, &[]).unwrap();
        let err = RunningSandbox::launch_native(boot)
            .err()
            .expect("boot must fail");
        assert!(
            matches!(
                err,
                WardenError::Fs {
                    errno: Errno::ENOENT,
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn warden_cli_image_flag_boots_rvim_root() {
        let tmp = TempDir::new("cli");
        let (_store, source) = image_with_cat(&tmp, "");
        let child = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--image")
            .arg(hex(&source.reader().image_id()))
            .arg("--blob-dir")
            .arg(tmp.0.join("blobs"))
            .args(["--", "/bin/busybox", "/etc/greeting", "/etc/meta"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-warden");
        let out = ChildGuard(Some(child)).wait_output(GUEST_TIMEOUT);
        assert!(
            out.status.success(),
            "status={} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout, [GREETING, b"metadata only\n"].concat());
    }

    const PAYLOAD_LEN: usize = 4 * 1024 * 1024;
    const RAND_OPS: &str = "2000";
    const BENCH_RUNS: usize = 5;

    fn parse_kv(out: &[u8]) -> BTreeMap<String, String> {
        String::from_utf8_lossy(out)
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }

    fn guest_read_bench(
        store: &Arc<dyn BlobStore>,
        image: &rvisor_blob::BlobId,
        backend: PlatformBackend,
    ) -> BTreeMap<String, String> {
        let argv = ["/bin/read-bench", "/data/payload", "/tmp", RAND_OPS]
            .map(String::from)
            .to_vec();
        let boot = resolve_image_boot(store, image, argv, &[]).unwrap();
        let console = Console::capture();
        let mut sandbox = RunningSandbox::launch_on_backend(backend, boot).expect("launch");
        let done = sandbox
            .recv_completion_timeout(Duration::from_secs(300))
            .expect("read-bench finished");
        let out = console.bytes();
        assert_eq!(
            done.result.ok(),
            Some(TaskExit::GroupExited(0)),
            "{backend:?} stdout={:?}",
            String::from_utf8_lossy(&out)
        );
        assert_eq!(done.live_frames_after_teardown, 0);
        let mut kv = parse_kv(&out);
        if let Some(stats) = done.stats {
            kv.insert("warden_syscalls".into(), stats.syscalls.to_string());
            kv.insert("warden_faults".into(), stats.faults.to_string());
        }
        kv
    }

    /// `runsc` from `PATH` (or `/usr/local/bin`), with its version line.
    fn runsc() -> Option<(PathBuf, String)> {
        let bin = std::env::var_os("PATH")
            .into_iter()
            .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
            .chain([PathBuf::from("/usr/local/bin")])
            .map(|d| d.join("runsc"))
            .find(|b| b.is_file())?;
        let out = Command::new(&bin).arg("--version").output().ok()?;
        let version = String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()?
            .to_owned();
        Some((bin, version))
    }

    fn host_read_bench(cmd: &mut Command, what: &str) -> BTreeMap<String, String> {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("run read-bench {what}: {e}"));
        let out = ChildGuard(Some(child)).wait_output(Duration::from_secs(300));
        assert!(
            out.status.success(),
            "{what}: {} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        parse_kv(&out.stdout)
    }

    /// In-guest read path (`fixtures/read_bench.rs`): two sequential 64 KiB passes over a 4 MiB
    /// file, then random and same-page 4 KiB `pread`s over it, the same over a copy written to
    /// the guest's `/tmp`, 4 KiB `/dev/zero` reads and `getppid`. rvisor reads the file from an
    /// `RVIM` root (systrap, ptrace); native and `runsc do --platform=systrap` read the host
    /// file it was ingested from; `warden-cli` is the `rvisor-warden` binary (`RVISOR_WARDEN_BIN`
    /// or this build's) on systrap. Columns interleaved per run; median (min..max) over runs,
    /// `*_us` in microseconds, `warden_*` counted by the run loop.
    #[test]
    #[ignore = "benchmark: cargo test --release -p rvisor-warden --test rootfs_extentfs_seam -- --ignored --nocapture bench_guest_image_read_path"]
    fn bench_guest_image_read_path() {
        let tmp = TempDir::new("readbench");
        let bin = build_fixture(&tmp.0, "read_bench");
        let elf = fs::read(&bin).unwrap();
        let payload = pattern(PAYLOAD_LEN);
        let (store, source) = ingest_tree(
            &tmp,
            &[("bin/read-bench", &elf), ("data/payload", &payload)],
            "",
        );
        let image = source.reader().image_id();
        let host_file = tmp.0.join("rootfs/data/payload");
        let scratch = TempDir::new("readbench-scratch");
        let runsc = runsc();
        match &runsc {
            Some((_, version)) => println!("runsc: {version} --platform=systrap"),
            None => println!("runsc: not found; its column is empty"),
        }
        let warden = std::env::var_os("RVISOR_WARDEN_BIN").map_or_else(
            || PathBuf::from(env!("CARGO_BIN_EXE_rvisor-warden")),
            PathBuf::from,
        );
        let columns = ["native", "runsc", "systrap", "ptrace", "warden-cli"];
        let mut samples: BTreeMap<String, Vec<Vec<String>>> = BTreeMap::new();
        for run in 0..BENCH_RUNS {
            let load = fs::read_to_string("/proc/loadavg").unwrap_or_default();
            println!("run {} load average: {}", run + 1, load.trim());
            for (col, name) in columns.iter().enumerate() {
                let args = [
                    host_file.as_os_str(),
                    scratch.0.as_os_str(),
                    RAND_OPS.as_ref(),
                ];
                let kv = match (*name, &runsc) {
                    ("native", _) => host_read_bench(Command::new(&bin).args(args), name),
                    ("runsc", Some((runsc, _))) => host_read_bench(
                        Command::new(runsc)
                            .arg(format!("--root={}", scratch.0.join("runsc-root").display()))
                            .args(["--platform=systrap", "--rootless", "--ignore-cgroups"])
                            .args(["--network=none", "--overlay2=none", "do", "-quiet"])
                            .arg("-force-overlay=false")
                            .arg(&bin)
                            .args(args),
                        name,
                    ),
                    ("runsc", None) => continue,
                    ("systrap", _) => {
                        guest_read_bench(&store, &image, PlatformBackend::SeccompTrap)
                    }
                    ("ptrace", _) => guest_read_bench(&store, &image, PlatformBackend::Ptrace),
                    _ => host_read_bench(
                        Command::new(&warden)
                            .args(["--platform", "systrap", "--image", &hex(&image)])
                            .arg("--blob-dir")
                            .arg(tmp.0.join("blobs"))
                            .args(["--", "/bin/read-bench", "/data/payload", "/tmp", RAND_OPS]),
                        name,
                    ),
                };
                assert_eq!(kv["image_bytes"], PAYLOAD_LEN.to_string(), "{name}");
                let line: Vec<String> = kv
                    .iter()
                    .filter(|(k, _)| !k.ends_with("_sum") && !k.ends_with("_bytes"))
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect();
                println!("run {} {name}: {}", run + 1, line.join(" "));
                for (k, v) in kv {
                    let cells = samples
                        .entry(k)
                        .or_insert_with(|| vec![Vec::new(); columns.len()]);
                    cells[col].push(v);
                }
            }
        }
        println!("| metric | {} |", columns.join(" | "));
        println!("|---|---|---|---|---|---|");
        for (key, cells) in &samples {
            if key.ends_with("_sum") || key.ends_with("_bytes") {
                let first = &cells[0][0];
                assert!(
                    cells.iter().flatten().all(|v| v == first),
                    "{key} differs across runs or columns: {cells:?}"
                );
                continue;
            }
            let row: Vec<String> = cells
                .iter()
                .map(|c| {
                    let mut v: Vec<f64> = c.iter().map(|s| s.parse().unwrap()).collect();
                    v.sort_by(f64::total_cmp);
                    match v.len() {
                        0 => "-".to_owned(),
                        n => format!("{:.1} ({:.1}..{:.1})", v[n / 2], v[0], v[n - 1]),
                    }
                })
                .collect();
            println!("| {key} | {} |", row.join(" | "));
        }
    }

    struct ChildGuard(Option<std::process::Child>);

    impl ChildGuard {
        fn wait_output(mut self, timeout: Duration) -> std::process::Output {
            let deadline = Instant::now() + timeout;
            let child = self.0.as_mut().unwrap();
            while child.try_wait().unwrap().is_none() {
                assert!(Instant::now() < deadline, "rvisor-warden timed out");
                std::thread::sleep(Duration::from_millis(20));
            }
            self.0.take().unwrap().wait_with_output().unwrap()
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut c) = self.0.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}
