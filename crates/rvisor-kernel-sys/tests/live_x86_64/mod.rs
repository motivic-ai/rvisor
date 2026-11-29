//! Live x86-64 harness shared by `linux_x86_64_dynamic_elf.rs` and `benches/vdso_clock_gettime.rs`:
//! compile a C guest with the host toolchain, load it through `load_elf64` with the
//! host's own interpreter bytes, and run it on `SeccompTrapPlatform`.

#![forbid(unsafe_code)]
#![allow(dead_code)]

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::x86_64::{Regs as X86_64Regs, syscall as x86_sys};
use rvisor_kernel_core::host;
use rvisor_kernel_core::{GuestRange, Host, MapSource, Prot, SpaceId};
use rvisor_kernel_core::{Platform, VcpuConfig, VcpuId, init_host};
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_frames::ExtentSlice;
use rvisor_kernel_fs::{
    FdTable, FileContentHost, FileKind, FileOpContext, FileOps, MemFs, MountFlags, OpenFlags, Vfs,
};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_platform::vdso::x86_64::{calibrate_tsc_freq_hz, read_tsc};
use rvisor_kernel_platform::vdso::{
    VVAR_OFF_CNTFRQ_HZ, VVAR_OFF_CNTVCT_BASE, VVAR_OFF_MONO_BASE_NS, VVAR_OFF_MONO_CLAMP_NS,
    VVAR_OFF_MULT, VVAR_OFF_REAL_BASE_NS, VVAR_OFF_SHIFT,
};
use rvisor_kernel_platform::{
    BackingRegistry, LinuxHost, SeccompTrapPlatform, VDSO_PAGE_SIZE, X86_64_VDSO_PAGE,
    X86_64_VVAR_PAGE, build_x86_64_vdso_image, compute_mult_shift,
};
use rvisor_kernel_sys::{
    ElfImage, ElfLoadSpec, InterpResolver, RunLoopHooks, RunLoopServices, SyscallArgs, TaskControl,
    TaskExit, load_elf64, run_task_loop_with_services,
};
use rvisor_kernel_table::{QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{SpawnedTask, TaskHandleSet, TaskTables};

pub const GUEST_TIMEOUT: Duration = Duration::from_secs(30);
const COMPILE_TIMEOUT: Duration = Duration::from_secs(60);

pub struct HostState {
    pub host: &'static LinuxHost,
    pub platform: Option<Arc<SeccompTrapPlatform>>,
    pub console: Arc<Mutex<Vec<u8>>>,
}

/// One process-wide `LinuxHost` and `SeccompTrapPlatform` (`None` when the host lacks it).
pub fn host_state() -> &'static HostState {
    static STATE: OnceLock<HostState> = OnceLock::new();
    STATE.get_or_init(|| {
        let registry = Arc::new(BackingRegistry::new());
        let host: &'static LinuxHost =
            Box::leak(Box::new(LinuxHost::with_registry(Arc::clone(&registry))));
        let _ = init_host(host);
        let console = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&console);
        host.set_console_sink(Some(Arc::new(move |bytes: &[u8]| {
            sink.lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(bytes);
        })));
        let platform = match SeccompTrapPlatform::with_registry(registry) {
            Ok(p) => Some(Arc::new(p)),
            Err(e) => {
                eprintln!("SeccompTrapPlatform unavailable on this host: {e:?}");
                None
            }
        };
        HostState {
            host,
            platform,
            console,
        }
    })
}

/// Serialises guest runs: they share the console sink.
pub fn run_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn next_vcpu_id() -> VcpuId {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    VcpuId(NEXT.fetch_add(1, Ordering::Relaxed))
}

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn wait(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        let child = self.0.as_mut()?;
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                self.0 = None;
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Compile `src` with `compiler` (e.g. `gcc`, `musl-gcc`); `None` if the compiler is missing.
pub fn compile_c(dir: &TempDir, compiler: &str, name: &str, src: &str) -> Option<Vec<u8>> {
    let src_path = dir.0.join(format!("{name}.c"));
    let bin_path = dir.0.join(name);
    fs::write(&src_path, src).expect("write guest source");
    let child = Command::new(compiler)
        .args(["-O2", "-o"])
        .arg(&bin_path)
        .arg(&src_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let status = ChildGuard(Some(child)).wait(COMPILE_TIMEOUT)?;
    if !status.success() {
        eprintln!("{compiler} failed to build {name}: {status}");
        return None;
    }
    fs::read(&bin_path).ok()
}

/// Run a host binary natively; returns its stdout.
pub fn run_native(path: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let out_path = path.with_extension("native-out");
    let out = fs::File::create(&out_path).ok()?;
    let child = Command::new(path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let status = ChildGuard(Some(child)).wait(GUEST_TIMEOUT)?;
    status.success().then(|| fs::read(&out_path).ok()).flatten()
}

/// Resolves `PT_INTERP` by reading the host's own interpreter file.
#[derive(Default)]
pub struct HostInterp {
    bytes: Vec<u8>,
    pub opened: Vec<Vec<u8>>,
}

impl InterpResolver for HostInterp {
    fn open_interp(&mut self, path: &[u8]) -> Result<ElfImage<'_>, Errno> {
        self.opened.push(path.to_vec());
        let path = std::str::from_utf8(path).map_err(|_| Errno::ENOENT)?;
        self.bytes = fs::read(path).map_err(|_| Errno::ENOENT)?;
        Ok(ElfImage::Bytes(&self.bytes))
    }
}

#[derive(Default)]
pub struct CountHooks {
    pub clock_gettime: u64,
    pub total: u64,
    pub seen: std::collections::BTreeSet<u64>,
}

impl RunLoopHooks for CountHooks {
    fn on_x86_64_syscall_enter(
        &mut self,
        nr: u64,
        _args: &SyscallArgs,
        _regs: &X86_64Regs,
        _bypass_seccomp: bool,
    ) {
        self.total += 1;
        self.seen.insert(nr);
        if nr == x86_sys::SYS_CLOCK_GETTIME {
            self.clock_gettime += 1;
        }
    }
}

struct StdioOps;

impl FileOps for StdioOps {
    fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
        Ok(0)
    }
    fn write(&self, _ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        host().write_console(data);
        Ok(data.len())
    }
}

/// A MemFs root holding `files` (absolute path, bytes) with stdio at fds 0..2.
struct GuestFiles {
    vfs: Arc<Vfs>,
    fds: Arc<FdTable>,
    fs_ctx: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::FsContext>,
    _root: MemFs,
}

fn build_files(
    tasks: &Arc<TaskTables>,
    mm: &Arc<MmManager<SeccompTrapPlatform>>,
    quiescence: &Arc<QuiescenceDomain>,
    thread: &RegisteredThread,
    files: &[(&str, Vec<u8>)],
) -> GuestFiles {
    let vfs = Vfs::with_content_host(
        Arc::clone(tasks),
        Arc::clone(mm) as Arc<dyn FileContentHost>,
    )
    .expect("Vfs::with_content_host");
    let root = MemFs::new(Arc::clone(quiescence), thread, Arc::clone(vfs.mem_store())).unwrap();
    vfs.mount_root(thread, root.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let fs_ctx = vfs.create_root_fs_context(thread, 0o022).unwrap();
    let fds = FdTable::with_default_limit();
    let stdio = FileKind(FileKind::CUSTOM_BASE);
    vfs.register_file_ops(stdio, Arc::new(StdioOps));
    for _ in 0..3 {
        vfs.create_anon_fd(thread, &fds, stdio, OpenFlags::RDWR, 0, 0)
            .expect("stdio fd");
    }
    let mut dirs = std::collections::HashMap::new();
    for (path, bytes) in files {
        let mut parent = root.filesystem().root_dentry();
        let mut parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        let name = parts.pop().expect("file name");
        let mut prefix = String::new();
        for part in parts {
            prefix.push('/');
            prefix.push_str(part);
            parent = *dirs.entry(prefix.clone()).or_insert_with(|| {
                root.create_dir(thread, parent, part.as_bytes(), 0o755)
                    .expect("create_dir")
                    .0
            });
        }
        root.create_file_with_bytes(thread, parent, name.as_bytes(), 0o755, bytes)
            .expect("create_file_with_bytes");
    }
    GuestFiles {
        vfs,
        fds,
        fs_ctx,
        _root: root,
    }
}

pub struct GuestRun {
    pub exit: TaskExit,
    pub stdout: Vec<u8>,
    pub hooks: CountHooks,
    pub interp_opened: Vec<Vec<u8>>,
    /// Time inside `load_elf64`.
    pub load: Duration,
    /// Time inside the run loop.
    pub wall: Duration,
}

/// How [`run_guest`] sets the guest up.
#[derive(Copy, Clone, Debug, Default)]
pub struct Opts {
    /// Map the platform vDSO and pass `AT_SYSINFO_EHDR`.
    pub vdso: bool,
    /// Hand the loader the exe and interpreter as `FileContent` (mapped, not copied).
    pub content: bool,
}

/// Resolver handing out one pre-built `FileContent`.
struct ContentInterp {
    fc: Option<rvisor_kernel_table::Handle<rvisor_kernel_core::kind::FileContent>>,
    opened: Vec<Vec<u8>>,
}

impl InterpResolver for ContentInterp {
    fn open_interp(&mut self, path: &[u8]) -> Result<ElfImage<'_>, Errno> {
        self.opened.push(path.to_vec());
        self.fc.map(ElfImage::Content).ok_or(Errno::ENOENT)
    }
}

/// The `PT_INTERP` path of an x86-64 ELF image, read from the host.
fn host_interp_bytes(exe: &[u8]) -> Option<Vec<u8>> {
    use rvisor_kernel_abi::elf::PT_INTERP;
    let parsed =
        rvisor_kernel_arch::stack::parse_elf64::<rvisor_kernel_arch::x86_64::X86_64>(exe).ok()?;
    let ph = parsed.phdrs.iter().find(|p| p.p_type == PT_INTERP)?;
    let raw = exe.get(ph.p_offset as usize..(ph.p_offset + ph.p_filesz) as usize)?;
    let path = raw.split(|&b| b == 0).next()?;
    fs::read(std::str::from_utf8(path).ok()?).ok()
}

struct Watchdog {
    done: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<bool>>,
}

impl Watchdog {
    fn spawn(control: TaskControl, quiescence: Arc<QuiescenceDomain>) -> Self {
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let bg = Arc::clone(&done);
        let handle = thread::spawn(move || {
            let t = quiescence.register();
            let deadline = Instant::now() + GUEST_TIMEOUT;
            let (lock, cv) = &*bg;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*finished {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    let _ = control.send_sigkill(&t);
                    return true;
                }
                finished = cv
                    .wait_timeout(finished, rem.min(Duration::from_millis(50)))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            false
        });
        Self {
            done,
            handle: Some(handle),
        }
    }

    fn disarm(mut self) -> bool {
        self.stop();
        self.handle
            .take()
            .map(|h| h.join().unwrap_or(true))
            .unwrap_or(false)
    }

    fn stop(&self) {
        let (lock, cv) = &*self.done;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cv.notify_all();
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.stop();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Safe test-local stand-in for `install_x86_64_vdso`, which is `unsafe` and so not
/// callable from `#![forbid(unsafe_code)]` crates: the platform's vDSO image and one
/// calibrated `vvar` snapshot (no later updates) go into pool extents mapped RX / RO at
/// the platform's fixed pages.
fn map_vdso(
    host: &LinuxHost,
    pool: &ExtentPool,
    platform: &SeccompTrapPlatform,
    space: SpaceId,
) -> [ExtentSlice; 2] {
    let mut vvar = [0u8; VDSO_PAGE_SIZE];
    if let Some(freq) = calibrate_tsc_freq_hz(host)
        && let Some((mult, shift)) = compute_mult_shift(freq)
    {
        let t0 = read_tsc();
        let mono = host.monotonic_nanos();
        let real = host.realtime_nanos();
        let t1 = read_tsc();
        let mut put =
            |off: usize, bytes: &[u8]| vvar[off..off + bytes.len()].copy_from_slice(bytes);
        put(VVAR_OFF_CNTVCT_BASE, &(t0 + (t1 - t0) / 2).to_le_bytes());
        put(VVAR_OFF_MONO_BASE_NS, &mono.to_le_bytes());
        put(VVAR_OFF_REAL_BASE_NS, &real.to_le_bytes());
        put(VVAR_OFF_MULT, &mult.to_le_bytes());
        put(VVAR_OFF_SHIFT, &shift.to_le_bytes());
        put(VVAR_OFF_CNTFRQ_HZ, &freq.to_le_bytes());
        put(VVAR_OFF_MONO_CLAMP_NS, &mono.to_le_bytes());
    }
    let image = build_x86_64_vdso_image();
    let mut slices = Vec::new();
    for (addr, bytes, prot) in [
        (X86_64_VVAR_PAGE, &vvar, Prot::READ),
        (X86_64_VDSO_PAGE, &image, Prot::READ.union(Prot::EXEC)),
    ] {
        let slice = pool.alloc_extent(1).expect("alloc vDSO page");
        pool.copy_to_guest(slice.extent, 0, bytes)
            .expect("write vDSO page");
        let run = pool.extent_run(slice).expect("extent_run");
        platform
            .map(
                space,
                GuestRange::new(addr, VDSO_PAGE_SIZE as u64),
                MapSource::Extents(run),
                prot,
            )
            .expect("map vDSO page");
        slices.push(slice);
    }
    [slices[0], slices[1]]
}

/// Load `exe` (resolving its interpreter from the host) and run it to completion.
/// With `opts.vdso`, the platform's vDSO is installed and passed as `AT_SYSINFO_EHDR`.
pub fn run_guest(
    platform: &Arc<SeccompTrapPlatform>,
    exe: &[u8],
    argv: &[&[u8]],
    opts: Opts,
    files: &[(&str, Vec<u8>)],
) -> GuestRun {
    let state = host_state();
    let _lock = run_lock();
    state.console.lock().unwrap().clear();

    let quiescence = QuiescenceDomain::new();
    let pool = Arc::new(ExtentPool::with_min_slab_pages(512));
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).expect("TaskTables::new"));
    let mm = Arc::new(
        MmManager::new(
            tasks.table_set(),
            Arc::clone(&pool),
            Arc::clone(platform),
            MmConfig::default(),
        )
        .expect("MmManager::new"),
    );
    let mut thread = quiescence.register();
    let as_handle = mm
        .create_address_space(&thread)
        .expect("create_address_space");
    let SpawnedTask {
        thread_group,
        mut owner,
        ..
    } = tasks
        .spawn_init_process(
            &thread,
            TaskHandleSet {
                address_space: as_handle,
                ..TaskHandleSet::default()
            },
        )
        .expect("spawn_init_process");
    let pspace = mm.platform_space(as_handle).expect("platform_space");
    let guest_files =
        (!files.is_empty()).then(|| build_files(&tasks, &mm, &quiescence, &thread, files));

    let installed = opts
        .vdso
        .then(|| map_vdso(state.host, &pool, platform.as_ref(), pspace));

    let mut spec = ElfLoadSpec::new(argv, &[]);
    spec.vdso_base = installed.as_ref().map(|_| X86_64_VDSO_PAGE);
    let mut fcs = Vec::new();
    let mut host_interp = HostInterp::default();
    let mut content_interp = ContentInterp {
        fc: None,
        opened: Vec::new(),
    };
    let image = if opts.content {
        let exe_fc = mm.create_file_content_from_bytes(&thread, exe).unwrap();
        fcs.push(exe_fc);
        if let Some(bytes) = host_interp_bytes(exe) {
            let fc = mm.create_file_content_from_bytes(&thread, &bytes).unwrap();
            fcs.push(fc);
            content_interp.fc = Some(fc);
        }
        ElfImage::Content(exe_fc)
    } else {
        ElfImage::Bytes(exe)
    };
    let interp: &mut dyn InterpResolver = if opts.content {
        &mut content_interp
    } else {
        &mut host_interp
    };
    let load_start = Instant::now();
    let loaded = load_elf64(&*mm, &thread, as_handle, image, interp, &spec).expect("load_elf64");
    let load = load_start.elapsed();
    loaded.install_into_task(&tasks, &mut owner);

    let vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: next_vcpu_id(),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");
    let control = TaskControl::new(
        Arc::clone(platform) as Arc<dyn Platform>,
        Arc::clone(&tasks),
        thread_group,
        vcpu,
    );
    let watchdog = Watchdog::spawn(control.clone(), Arc::clone(&quiescence));
    let mut hooks = CountHooks::default();
    let services = RunLoopServices {
        vfs: guest_files.as_ref().map(|f| f.vfs.as_ref()),
        fd_table: guest_files.as_ref().map(|f| &f.fds),
        fs_ctx: guest_files.as_ref().map(|f| f.fs_ctx),
        net: None,
        kernel: None,
    };
    let start = Instant::now();
    let outcome = run_task_loop_with_services(
        platform.as_ref(),
        &*mm,
        &tasks,
        vcpu,
        pspace,
        owner,
        thread_group,
        as_handle,
        &mut thread,
        &mut hooks,
        services,
    )
    .expect("run_task_loop");
    let wall = start.elapsed();
    let _ = platform.destroy_vcpu(vcpu);
    control.notify_exited(outcome.exit);
    assert!(
        !watchdog.disarm(),
        "guest timed out and was killed by the watchdog"
    );

    let mut deferred = rvisor_kernel_table::DeferredList::new();
    let _ = tasks.reap_thread_group(thread_group, &thread, &mut deferred);
    tasks.drain_deferred_list(&mut deferred, &thread, |_| {});
    let _ = mm.destroy_address_space(&thread, as_handle);
    for fc in fcs {
        let _ = mm.destroy_file_content(&thread, fc);
    }
    for slice in installed.into_iter().flatten() {
        let _ = pool.release_range(slice);
    }

    GuestRun {
        exit: outcome.exit,
        stdout: state.console.lock().unwrap().clone(),
        hooks,
        interp_opened: if opts.content {
            content_interp.opened
        } else {
            host_interp.opened
        },
        load,
        wall,
    }
}

pub const HELLO_C: &str = r#"#include <stdio.h>
int main(void) { puts("hello, dynamic world"); return 0; }
"#;

pub const CLOCK_C: &str = r#"#include <stdio.h>
#include <stdlib.h>
#include <time.h>
int main(int argc, char **argv) {
    long n = argc > 1 ? atol(argv[1]) : 100000;
    struct timespec a, b, t;
    clock_gettime(CLOCK_MONOTONIC, &a);
    for (long i = 0; i < n; i++) clock_gettime(CLOCK_MONOTONIC, &t);
    clock_gettime(CLOCK_MONOTONIC, &b);
    double ns = (double)(b.tv_sec - a.tv_sec) * 1e9 + (double)(b.tv_nsec - a.tv_nsec);
    printf("calls=%ld ns_per_call=%.1f\n", n, ns / (double)n);
    return 0;
}
"#;

/// Parse `ns_per_call=<f64>` from a guest's stdout.
pub fn ns_per_call(stdout: &[u8]) -> Option<f64> {
    let s = std::str::from_utf8(stdout).ok()?;
    let v = s.split("ns_per_call=").nth(1)?;
    v.split_whitespace().next()?.parse().ok()
}
