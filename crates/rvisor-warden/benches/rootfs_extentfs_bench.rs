#![forbid(unsafe_code)]

//! ExtentFs rootfs `pread` (cold/warm vs host) and in-guest image read-path benchmarks.
//!
//! Run with:
//! `cargo bench -p rvisor-warden --bench rootfs_extentfs_bench`
//! (pass `-- pread` or `-- guest_read` to run a single benchmark).

use std::fs;
use std::os::unix::fs::{FileExt, PermissionsExt, symlink};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_image::{ImageConfig, IngestOptions, ingest_dir};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_fs::{ExtentImageSource, FdTable, OpenFlags, StandaloneFileContentHost, Vfs};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;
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

struct Mounted {
    fs: Option<SandboxFs>,
    fds: Arc<FdTable>,
    ctx: Handle<FsContext>,
    thread: RegisteredThread,
}

impl Mounted {
    fn new(source: Arc<RvimExtentImageSource>) -> Self {
        ensure_host_initialized();
        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let thread = quiescence.register();
        let pool = Arc::new(ExtentPool::with_min_slab_pages(512));
        let host = StandaloneFileContentHost::new(pool);
        let config = SandboxFsConfig::with_root(RootSource::Image(source));
        let fs = SandboxFs::build(&thread, &tasks, host, config).unwrap();
        let (fds, ctx) = fs.init_task_files(&thread);
        Self {
            fs: Some(fs),
            fds,
            ctx: ctx.expect("root fs context"),
            thread,
        }
    }

    fn vfs(&self) -> &Arc<Vfs> {
        self.fs.as_ref().unwrap().vfs()
    }

    fn open(&self, path: &[u8], flags: OpenFlags) -> Result<u32, Errno> {
        self.vfs()
            .open(&self.thread, self.ctx, &self.fds, path, flags, 0)
    }

    fn pread(&self, fd: u32, offset: u64, len: usize) -> Vec<u8> {
        let mut buf = vec![0u8; len];
        let n = self
            .vfs()
            .pread(&self.thread, &self.fds, fd, offset, &mut buf)
            .unwrap();
        buf.truncate(n);
        buf
    }

    fn close(&self, fd: u32) {
        self.vfs().close(&self.thread, &self.fds, fd).unwrap();
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if let Some(fs) = self.fs.take() {
            fs.vfs().unpin_fs_context(&self.thread, self.ctx);
            fs.teardown(&self.thread);
        }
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

fn bench_rootfs_pread_cold_warm_vs_host() {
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

#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
mod live {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::{Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    use rvisor_kernel_sys::TaskExit;
    use rvisor_warden::image::resolve_image_boot;
    use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};

    use super::*;

    const PAYLOAD_LEN: usize = 4 * 1024 * 1024;
    const RAND_OPS: &str = "2000";
    const BENCH_RUNS: usize = 5;

    static CONSOLE: Mutex<Vec<u8>> = Mutex::new(Vec::new());
    static CONSOLE_USER: Mutex<()> = Mutex::new(());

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

    fn build_fixture(out_dir: &Path, name: &str) -> PathBuf {
        let source =
            Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../fixtures/{name}.rs"));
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

    fn hex(id: &rvisor_blob::BlobId) -> String {
        id.to_bytes().iter().map(|b| format!("{b:02x}")).collect()
    }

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

    pub fn bench_guest_image_read_path() {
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
}

fn main() {
    let filter = std::env::args().nth(1);
    match filter.as_deref() {
        Some("pread") => bench_rootfs_pread_cold_warm_vs_host(),
        Some("guest_read") => {
            #[cfg(all(
                target_os = "linux",
                any(target_arch = "aarch64", target_arch = "x86_64")
            ))]
            live::bench_guest_image_read_path();
            #[cfg(not(all(
                target_os = "linux",
                any(target_arch = "aarch64", target_arch = "x86_64")
            )))]
            println!("guest_read: Linux x86_64/aarch64 only; skipped");
        }
        _ => {
            bench_rootfs_pread_cold_warm_vs_host();
            #[cfg(all(
                target_os = "linux",
                any(target_arch = "aarch64", target_arch = "x86_64")
            ))]
            live::bench_guest_image_read_path();
        }
    }
}
