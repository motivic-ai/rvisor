#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! Live Linux x86-64 `PtracePlatform` end-to-end tests for `rvisor-kernel-sys`.
//!
//! Runs real x86-64 ELF64 guest binaries on real `PtracePlatform` + `LinuxHost`
//! with ZERO `#[ignore]`:
//! 1. Live `x86_64-linux-musl/spinloop` booted via `load_static_elf64` +
//!    `run_task_loop_with_hooks`, waiting for `"ready\n"` on `ConsoleSink`,
//!    delivering `SIGTERM` via `TaskControl::terminate_graceful`, and verifying
//!    clean `TaskExit::GroupExited(0)`.
//! 2. Live x86-64 static ELF64 installing a `SIGTERM` handler via raw
//!    `rt_sigaction` with **NO `SA_RESTORER`** (forcing execution of the Rule H2
//!    trampoline at `X86_64_LAYOUT.sigreturn_trampoline_addr`), verifying
//!    `arch_prctl(ARCH_SET_FS/ARCH_GET_FS)` + `%fs:0`, 128-byte System V red-zone
//!    preservation, `rax` non-clobbering, GPR restoration, and live hardware
//!    `xmm0`/`xmm7`/`xmm15` FXSAVE preservation across handler clobbering.
//! 3. Live x86-64 static ELF64 exercising `g1-adjacent` syscalls (`getpid`,
//!    `gettid`, `getppid`, `getuid`, `getgid`, `geteuid`, `getegid`,
//!    `clock_getres`, `sigaltstack`, and `writev`) on real `PtracePlatform`.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::elf::{
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_X86_64, ET_EXEC, EV_CURRENT, PF_R, PF_W, PF_X, PT_LOAD,
};
use rvisor_kernel_abi::signal::{SIGTERM, SS_DISABLE};
use rvisor_kernel_abi::time::CLOCK_MONOTONIC;
use rvisor_kernel_arch::stack::{ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr};
use rvisor_kernel_arch::x86_64::{
    Regs as X86_64Regs, SIGRETURN_TRAMPOLINE_BYTES, X86_64_LAYOUT, arch_prctl as x86_prctl,
    syscall as x86_sys,
};
use rvisor_kernel_arch::{ArchKind, SignalFrameLayout};
use rvisor_kernel_core::{Platform, PlatformError, VcpuConfig, VcpuId, init_host};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_platform::{
    BackingRegistry, KvmPlatform, LinuxHost, PtracePlatform, SeccompTrapPlatform,
};
use rvisor_kernel_sys::{
    ElfLoadSpec, RunLoopHooks, SyscallArgs, TaskControl, TaskExit, load_static_elf64,
    run_task_loop_with_hooks,
};
use rvisor_kernel_table::{DeferredList, QuiescenceDomain};
use rvisor_kernel_task::{SpawnedTask, TaskHandleSet, TaskTables};

const PAGE_U64: u64 = PAGE_SIZE as u64;

// ============================================================================
// Process-wide LinuxHost + x86-64 Platforms sharing one BackingRegistry
// ============================================================================

struct X86HostState {
    host: &'static LinuxHost,
    ptrace: Arc<PtracePlatform>,
    systrap: Option<Arc<SeccompTrapPlatform>>,
    kvm: Option<Arc<KvmPlatform>>,
}

fn host_state() -> &'static X86HostState {
    static STATE: OnceLock<X86HostState> = OnceLock::new();
    STATE.get_or_init(|| {
        let registry = Arc::new(BackingRegistry::new());
        let host: &'static LinuxHost =
            Box::leak(Box::new(LinuxHost::with_registry(Arc::clone(&registry))));
        let _ = init_host(host);
        let ptrace = Arc::new(
            PtracePlatform::with_registry(Arc::clone(&registry))
                .expect("PtracePlatform::with_registry"),
        );
        let systrap = match SeccompTrapPlatform::with_registry(Arc::clone(&registry)) {
            Ok(p) => Some(Arc::new(p)),
            Err(PlatformError::Unsupported) => None,
            Err(err) => panic!("SeccompTrapPlatform::with_registry failed unexpectedly: {err}"),
        };
        let kvm = match KvmPlatform::with_registry(registry) {
            Ok(p) => Some(Arc::new(p)),
            Err(PlatformError::Unsupported) => None,
            Err(err) => panic!("KvmPlatform::with_registry failed unexpectedly: {err}"),
        };
        X86HostState {
            host,
            ptrace,
            systrap,
            kvm,
        }
    })
}

fn next_vcpu_id() -> VcpuId {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    VcpuId(NEXT.fetch_add(1, Ordering::Relaxed))
}

struct ConsoleCaptureGuard {
    _lock: MutexGuard<'static, ()>,
}

impl Drop for ConsoleCaptureGuard {
    fn drop(&mut self) {
        host_state().host.set_console_sink(None);
    }
}

type ConsoleSinkFn = Arc<dyn Fn(&[u8]) + Send + Sync>;

fn install_console_sink(sink: ConsoleSinkFn) -> ConsoleCaptureGuard {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let guard = LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    host_state().host.set_console_sink(Some(sink));
    ConsoleCaptureGuard { _lock: guard }
}

/// Locate or on-demand compile the musl-static `x86_64-linux-musl/spinloop` fixture.
fn load_x86_64_spinloop_fixture() -> Vec<u8> {
    if let Some(dir) = std::env::var_os("RVISOR_X86_64_FIXTURES_DIR") {
        let p = PathBuf::from(dir).join("spinloop");
        if p.is_file() {
            return fs::read(&p)
                .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", p.display()));
        }
    }

    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf();
    let prebuilt = workspace_root
        .join("target")
        .join("fixtures")
        .join("x86_64-linux-musl")
        .join("spinloop");
    let src = workspace_root.join("fixtures").join("spinloop.rs");
    let prebuilt_fresh = prebuilt.is_file()
        && match (
            fs::metadata(&prebuilt).and_then(|m| m.modified()),
            fs::metadata(&src).and_then(|m| m.modified()),
        ) {
            (Ok(bin_m), Ok(src_m)) => bin_m >= src_m,
            _ => true,
        };
    if prebuilt_fresh {
        return fs::read(&prebuilt)
            .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", prebuilt.display()));
    }

    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_dir = TempDirGuard(std::env::temp_dir().join(format!(
        "rvisor-sys-x86-64-spinloop-{}-{seq}",
        std::process::id()
    )));
    fs::create_dir_all(&tmp_dir.0).expect("create temp dir for x86_64 fixture build");
    let tmp_out = tmp_dir.0.join("spinloop");

    let status = std::process::Command::new("rustc")
        .current_dir(&workspace_root)
        .args([
            "--edition=2024",
            "--target",
            "x86_64-unknown-linux-musl",
            "-C",
            "linker=rust-lld",
            "-C",
            "target-feature=+crt-static",
            "-C",
            "relocation-model=static",
            "-O",
            "-o",
        ])
        .arg(&tmp_out)
        .arg(&src)
        .status()
        .unwrap_or_else(|e| panic!("failed to invoke rustc for x86_64 spinloop fixture: {e}"));

    assert!(
        status.success(),
        "x86_64 spinloop fixture missing/stale at {} and on-demand rustc exited with {status}",
        prebuilt.display()
    );
    fs::read(&tmp_out)
        .unwrap_or_else(|e| panic!("failed to read compiled x86_64 spinloop fixture: {e}"))
}

/// Build a static `ET_EXEC` x86-64 ELF64 binary with one RX code page at
/// `code_page_va` (code placed at `code_page_va + code_offset`) and one RW
/// data page at `data_page_va` initialized with `data_init`.
fn build_x86_64_exec_elf(
    code_page_va: u64,
    code_offset: usize,
    code: &[u8],
    data_page_va: u64,
    data_init: &[u8],
) -> Vec<u8> {
    assert!(code_offset >= ELF64_EHDR_SIZE + 2 * ELF64_PHDR_SIZE);
    assert!(code_offset + code.len() <= PAGE_SIZE);
    assert!(data_init.len() <= PAGE_SIZE);

    let mut img = vec![0u8; 2 * PAGE_SIZE];

    let mut e_ident = [0u8; 16];
    e_ident[0..4].copy_from_slice(&ELF_MAGIC);
    e_ident[4] = ELFCLASS64;
    e_ident[5] = ELFDATA2LSB;
    e_ident[6] = EV_CURRENT;

    let ehdr = Elf64Ehdr {
        e_ident,
        e_type: ET_EXEC,
        e_machine: EM_X86_64,
        e_version: u32::from(EV_CURRENT),
        e_entry: code_page_va + code_offset as u64,
        e_phoff: ELF64_EHDR_SIZE as u64,
        e_shoff: 0,
        e_flags: 0,
        e_ehsize: ELF64_EHDR_SIZE as u16,
        e_phentsize: ELF64_PHDR_SIZE as u16,
        e_phnum: 2,
        e_shentsize: 0,
        e_shnum: 0,
        e_shstrndx: 0,
    };
    img[0..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());

    let text_phdr = Elf64Phdr {
        p_type: PT_LOAD,
        p_flags: PF_R | PF_X,
        p_offset: 0,
        p_vaddr: code_page_va,
        p_paddr: code_page_va,
        p_filesz: PAGE_U64,
        p_memsz: PAGE_U64,
        p_align: PAGE_U64,
    };
    let data_phdr = Elf64Phdr {
        p_type: PT_LOAD,
        p_flags: PF_R | PF_W,
        p_offset: PAGE_U64,
        p_vaddr: data_page_va,
        p_paddr: data_page_va,
        p_filesz: PAGE_U64,
        p_memsz: PAGE_U64,
        p_align: PAGE_U64,
    };
    img[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE].copy_from_slice(&text_phdr.to_bytes());
    img[ELF64_EHDR_SIZE + ELF64_PHDR_SIZE..ELF64_EHDR_SIZE + 2 * ELF64_PHDR_SIZE]
        .copy_from_slice(&data_phdr.to_bytes());

    img[code_offset..code_offset + code.len()].copy_from_slice(code);
    img[PAGE_SIZE..PAGE_SIZE + data_init.len()].copy_from_slice(data_init);
    img
}

/// Tiny zero-unsafe x86-64 machine-code emitter for live hardware tests.
struct X86Asm {
    buf: Vec<u8>,
}

impl X86Asm {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }

    fn pos(&self) -> usize {
        self.buf.len()
    }

    fn emit(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    fn mov_rax_imm64(&mut self, imm: u64) {
        self.emit(&[0x48, 0xb8]);
        self.emit(&imm.to_le_bytes());
    }

    fn mov_rcx_imm64(&mut self, imm: u64) {
        self.emit(&[0x48, 0xb9]);
        self.emit(&imm.to_le_bytes());
    }

    fn mov_rdx_imm64(&mut self, imm: u64) {
        self.emit(&[0x48, 0xba]);
        self.emit(&imm.to_le_bytes());
    }

    fn mov_rsi_imm64(&mut self, imm: u64) {
        self.emit(&[0x48, 0xbe]);
        self.emit(&imm.to_le_bytes());
    }

    fn mov_rdi_imm64(&mut self, imm: u64) {
        self.emit(&[0x48, 0xbf]);
        self.emit(&imm.to_le_bytes());
    }

    fn mov_r10_imm64(&mut self, imm: u64) {
        self.emit(&[0x49, 0xba]);
        self.emit(&imm.to_le_bytes());
    }

    fn mov_r12_imm64(&mut self, imm: u64) {
        self.emit(&[0x49, 0xbc]);
        self.emit(&imm.to_le_bytes());
    }

    fn mov_r13_imm64(&mut self, imm: u64) {
        self.emit(&[0x49, 0xbd]);
        self.emit(&imm.to_le_bytes());
    }

    fn mov_r15_imm64(&mut self, imm: u64) {
        self.emit(&[0x49, 0xbf]);
        self.emit(&imm.to_le_bytes());
    }

    fn syscall(&mut self) {
        self.emit(&[0x0f, 0x05]);
    }

    fn ret(&mut self) {
        self.emit(&[0xc3]);
    }

    /// Emit `cmp rax, rcx; jne fail_code` (jumps to inline `exit_group(fail_code)`).
    fn assert_rax_eq_rcx(&mut self, fail_code: u32) {
        // cmp rax, rcx ; je +12 (skip mov edi,fail; mov eax,231; syscall)
        self.emit(&[0x48, 0x39, 0xc8, 0x74, 12]);
        self.exit_group_imm(fail_code);
    }

    fn exit_group_imm(&mut self, code: u32) {
        // mov edi, code (5B) + mov eax, 231 (5B) + syscall (2B) = 12 bytes
        self.emit(&[0xbf]);
        self.emit(&code.to_le_bytes());
        self.emit(&[0xb8]);
        self.emit(&(x86_sys::SYS_EXIT_GROUP as u32).to_le_bytes());
        self.syscall();
    }
}

// ============================================================================
// Test 1: Live musl-static `x86_64-linux-musl/spinloop` on real PtracePlatform
// ============================================================================

fn run_musl_spinloop_sigterm_exits_zero<P: Platform + 'static>(platform: Arc<P>) {
    let fixture = load_x86_64_spinloop_fixture();

    let quiescence = QuiescenceDomain::new();
    let pool = Arc::new(ExtentPool::new());
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).expect("TaskTables::new"));
    let mm = MmManager::new(
        tasks.table_set(),
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig::default(),
    )
    .expect("MmManager::new");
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

    let loaded = load_static_elf64(
        &mm,
        &thread,
        as_handle,
        &fixture,
        &ElfLoadSpec::new(&[b"/bin/spinloop"], &[]),
    )
    .expect("load x86_64 spinloop ELF64");
    assert_eq!(loaded.arch, ArchKind::X86_64);
    assert_eq!(loaded.initial_sp % 16, 0);
    loaded.install_into_task(&tasks, &mut owner);

    let pspace = mm.platform_space(as_handle).expect("platform_space");
    let vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: next_vcpu_id(),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let ready_pair = Arc::new((Mutex::new(Vec::<u8>::new()), Condvar::new()));
    let ready_sink = Arc::clone(&ready_pair);
    let _console_guard = install_console_sink(Arc::new(move |bytes| {
        let (lock, cv) = &*ready_sink;
        let mut buf = lock.lock().unwrap_or_else(|e| e.into_inner());
        buf.extend_from_slice(bytes);
        if buf.windows(6).any(|w| w == b"ready\n") {
            cv.notify_all();
        }
    }));

    let control = TaskControl::new(
        Arc::clone(&platform) as Arc<dyn Platform>,
        Arc::clone(&tasks),
        thread_group,
        vcpu,
    );
    let ctrl_handle = control.clone();
    let ctrl_q = Arc::clone(&quiescence);
    let ctrl_ready = Arc::clone(&ready_pair);

    let controller = thread::spawn(move || {
        let ctrl_thread = ctrl_q.register();
        let (lock, cv) = &*ctrl_ready;
        let mut buf = lock.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !buf.windows(6).any(|w| w == b"ready\n") {
            if let Some(exit) = ctrl_handle.exit_status() {
                panic!("x86_64 spinloop exited early ({exit:?}) before printing `ready\\n`");
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for `ready\\n` from live x86_64 spinloop"
            );
            let (g, _) = cv
                .wait_timeout(buf, rem.min(Duration::from_millis(50)))
                .unwrap();
            buf = g;
        }
        drop(buf);
        ctrl_handle.terminate_graceful(Duration::from_secs(5), &ctrl_thread)
    });

    #[derive(Default)]
    struct SpinloopHooks {
        saw_arch_prctl: bool,
        saw_rt_sigaction: bool,
        saw_write: bool,
        saw_rt_sigreturn: bool,
        saw_exit_group: bool,
        sigterm_delivered: bool,
    }

    impl RunLoopHooks for SpinloopHooks {
        fn on_x86_64_syscall_enter(
            &mut self,
            nr: u64,
            _args: &SyscallArgs,
            _regs: &X86_64Regs,
            _bypass_seccomp: bool,
        ) {
            match nr {
                x86_sys::SYS_ARCH_PRCTL => self.saw_arch_prctl = true,
                x86_sys::SYS_RT_SIGACTION => self.saw_rt_sigaction = true,
                x86_sys::SYS_WRITE => self.saw_write = true,
                x86_sys::SYS_RT_SIGRETURN => self.saw_rt_sigreturn = true,
                x86_sys::SYS_EXIT_GROUP => self.saw_exit_group = true,
                _ => {}
            }
        }

        fn on_x86_64_signal_delivered(
            &mut self,
            signo: i32,
            _layout: &SignalFrameLayout,
            _handler_regs: &X86_64Regs,
        ) {
            if signo == SIGTERM {
                self.sigterm_delivered = true;
            }
        }
    }

    let mut hooks = SpinloopHooks::default();
    let outcome = run_task_loop_with_hooks(
        platform.as_ref(),
        &mm,
        &tasks,
        vcpu,
        pspace,
        owner,
        thread_group,
        as_handle,
        &mut thread,
        &mut hooks,
    )
    .expect("run_task_loop_with_hooks on live x86_64 PtracePlatform");
    let _ = platform.destroy_vcpu(vcpu);
    control.notify_exited(outcome.exit);
    ready_pair.1.notify_all();

    let ctrl_observed = controller.join().expect("controller thread join");
    assert_eq!(outcome.exit, TaskExit::GroupExited(0));
    assert_eq!(ctrl_observed, Some(TaskExit::GroupExited(0)));
    assert!(hooks.saw_arch_prctl, "musl CRT must call arch_prctl");
    assert!(hooks.saw_rt_sigaction, "spinloop must call rt_sigaction");
    assert!(hooks.saw_write, "spinloop must emit ready\\n via write");
    assert!(
        hooks.sigterm_delivered,
        "SIGTERM must be delivered to handler"
    );
    assert!(
        hooks.saw_rt_sigreturn,
        "handler must return via rt_sigreturn"
    );
    assert!(hooks.saw_exit_group, "spinloop must exit via exit_group(0)");
    assert!(outcome.stats.signals_delivered >= 1);

    let mut deferred = DeferredList::new();
    tasks.exit_task(outcome.owner, 0, &thread);
    let _ = tasks.reap_thread_group(thread_group, &thread, &mut deferred);
    tasks.drain_deferred_list(&mut deferred, &thread, |_| {});
    mm.destroy_address_space(&thread, as_handle)
        .expect("destroy_address_space");
    drop(mm);
    assert_eq!(pool.live_frames(), 0, "no ExtentPool frames leaked");
}

// ============================================================================
// Test 2: Live raw `rt_sigaction` (NO `SA_RESTORER` -> Rule H2 trampoline!) +
//         `arch_prctl` TLS + 128B red zone + live XMM0/XMM7/XMM15 preservation
// ============================================================================

fn run_raw_sigaction_no_sa_restorer_trampoline_and_xmm_preservation<P: Platform + 'static>(
    platform: Arc<P>,
) {
    let code_page = 0x0000_0000_0040_0000u64;
    let code_off = 0x100usize;
    let data_page = 0x0000_0000_0050_0000u64;

    // Data page layout:
    // +0x000 (4B):  volatile stop flag (written to 1 by SIGTERM handler)
    // +0x008 (4B):  signo recorded by SIGTERM handler
    // +0x010 (6B):  "ready\n"
    // +0x020 (32B): KernelSigAction { handler, flags=0, restorer=0, mask=0 }
    // +0x040 (8B):  TLS block (%fs:0 canary = 0x1122_3344_5566_7788)
    // +0x050 (8B):  ARCH_GET_FS output buffer
    // +0x060 (16B): expected XMM0
    // +0x070 (16B): expected XMM7
    // +0x080 (16B): expected XMM15
    // +0x100 (48B): post-sigreturn XMM0/XMM7/XMM15 dump slots
    let flag_va = data_page;
    let ready_va = data_page + 0x010;
    let kact_va = data_page + 0x020;
    let tls_va = data_page + 0x040;
    let getfs_out_va = data_page + 0x050;
    let xmm0_in_va = data_page + 0x060;
    let xmm7_in_va = data_page + 0x070;
    let xmm15_in_va = data_page + 0x080;
    let xmm_out_va = data_page + 0x100;

    let tls_canary: u64 = 0x1122_3344_5566_7788;
    let redzone_canary: u64 = 0xDEAD_BEEF_1234_5678;
    let rax_canary: u64 = 0xCAFE_BABE_0000_0042;
    let r12_canary: u64 = 0x1212_1212_1212_1212;
    let r13_canary: u64 = 0x1313_1313_1313_1313;
    let xmm0_val: [u64; 2] = [0x1111_2222_3333_4444, 0x5555_6666_7777_8888];
    let xmm7_val: [u64; 2] = [0xaaaa_bbbb_cccc_dddd, 0x0102_0304_0506_0708];
    let xmm15_val: [u64; 2] = [0xfedc_ba98_7654_3210, 0x1337_c0de_cafe_babe];

    // Assemble handler at a known offset after main; compute exact handler_va by
    // assembling main first, then patching handler_va into data_init[0x20..0x28].
    let mut asm = X86Asm::new();

    // 1. arch_prctl(ARCH_SET_FS, tls_va)
    asm.mov_rax_imm64(x86_sys::SYS_ARCH_PRCTL);
    asm.mov_rdi_imm64(x86_prctl::ARCH_SET_FS);
    asm.mov_rsi_imm64(tls_va);
    asm.syscall();
    asm.mov_rcx_imm64(0);
    asm.assert_rax_eq_rcx(1);

    // 2. arch_prctl(ARCH_GET_FS, getfs_out_va) -> verify [getfs_out_va] == tls_va
    asm.mov_rax_imm64(x86_sys::SYS_ARCH_PRCTL);
    asm.mov_rdi_imm64(x86_prctl::ARCH_GET_FS);
    asm.mov_rsi_imm64(getfs_out_va);
    asm.syscall();
    asm.mov_rcx_imm64(0);
    asm.assert_rax_eq_rcx(2);
    asm.mov_rcx_imm64(getfs_out_va);
    asm.emit(&[0x48, 0x8b, 0x01]); // mov rax, [rcx]
    asm.mov_rcx_imm64(tls_va);
    asm.assert_rax_eq_rcx(3);

    // 3. Verify %fs:0 reads tls_canary BEFORE signal delivery.
    asm.emit(&[0x64, 0x48, 0x8b, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00]); // mov rax, fs:[0]
    asm.mov_rcx_imm64(tls_canary);
    asm.assert_rax_eq_rcx(4);

    // 4. Raw rt_sigaction(SIGTERM, kact_va, NULL, 8) with sa_flags = 0 (NO SA_RESTORER!).
    asm.mov_rax_imm64(x86_sys::SYS_RT_SIGACTION);
    asm.mov_rdi_imm64(SIGTERM as u64);
    asm.mov_rsi_imm64(kact_va);
    asm.mov_rdx_imm64(0);
    asm.mov_r10_imm64(8);
    asm.syscall();
    asm.mov_rcx_imm64(0);
    asm.assert_rax_eq_rcx(5);

    // 5. Write red-zone canary at [rsp - 64], load XMM0/XMM7/XMM15, set r12/r13/r15.
    asm.mov_rax_imm64(redzone_canary);
    asm.emit(&[0x48, 0x89, 0x44, 0x24, 0xc0]); // mov [rsp - 64], rax
    asm.mov_rcx_imm64(xmm0_in_va);
    asm.emit(&[0xf3, 0x0f, 0x6f, 0x01]); // movdqu xmm0, [rcx]
    asm.mov_rcx_imm64(xmm7_in_va);
    asm.emit(&[0xf3, 0x0f, 0x6f, 0x39]); // movdqu xmm7, [rcx]
    asm.mov_rcx_imm64(xmm15_in_va);
    asm.emit(&[0xf3, 0x44, 0x0f, 0x6f, 0x39]); // movdqu xmm15, [rcx]
    asm.mov_r12_imm64(r12_canary);
    asm.mov_r13_imm64(r13_canary);
    asm.mov_r15_imm64(flag_va);

    // 6. Emit "ready\n" via write(1, ready_va, 6).
    asm.mov_rax_imm64(x86_sys::SYS_WRITE);
    asm.mov_rdi_imm64(1);
    asm.mov_rsi_imm64(ready_va);
    asm.mov_rdx_imm64(6);
    asm.syscall();

    // 7. Load rax_canary and spin without touching rax/r12/r13/xmm0/xmm7/xmm15/redzone
    //    until SIGTERM handler sets dword ptr [r15] = 1 and returns via Rule H2 trampoline!
    asm.mov_rax_imm64(rax_canary);
    // .Lspin: cmp dword ptr [r15], 0 (4B: 41 83 3f 00); je -6 (2B: 74 fa)
    asm.emit(&[0x41, 0x83, 0x3f, 0x00, 0x74, 0xfa]);

    // 8. Post-rt_sigreturn verifications in live guest code!
    // 8a. rax must STILL equal rax_canary (rt_sigreturn never clobbered rax!).
    asm.mov_rcx_imm64(rax_canary);
    asm.assert_rax_eq_rcx(10);

    // 8b. r12 & r13 must be preserved across handler clobbering.
    asm.emit(&[0x4c, 0x89, 0xe0]); // mov rax, r12
    asm.mov_rcx_imm64(r12_canary);
    asm.assert_rax_eq_rcx(11);
    asm.emit(&[0x4c, 0x89, 0xe8]); // mov rax, r13
    asm.mov_rcx_imm64(r13_canary);
    asm.assert_rax_eq_rcx(12);

    // 8c. Red-zone canary at [rsp - 64] must be untouched.
    asm.emit(&[0x48, 0x8b, 0x44, 0x24, 0xc0]); // mov rax, [rsp - 64]
    asm.mov_rcx_imm64(redzone_canary);
    asm.assert_rax_eq_rcx(13);

    // 8d. %fs:0 must STILL read tls_canary.
    asm.emit(&[0x64, 0x48, 0x8b, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00]); // mov rax, fs:[0]
    asm.mov_rcx_imm64(tls_canary);
    asm.assert_rax_eq_rcx(14);

    // 8e. Store restored xmm0, xmm7, xmm15 to xmm_out_va and verify all 6 u64 lanes.
    asm.mov_rcx_imm64(xmm_out_va);
    asm.emit(&[0xf3, 0x0f, 0x7f, 0x01]); // movdqu [rcx], xmm0
    asm.mov_rcx_imm64(xmm_out_va + 16);
    asm.emit(&[0xf3, 0x0f, 0x7f, 0x39]); // movdqu [rcx], xmm7
    asm.mov_rcx_imm64(xmm_out_va + 32);
    asm.emit(&[0xf3, 0x44, 0x0f, 0x7f, 0x39]); // movdqu [rcx], xmm15

    let expected_lanes = [
        (xmm_out_va, xmm0_val[0], 20u32),
        (xmm_out_va + 8, xmm0_val[1], 21u32),
        (xmm_out_va + 16, xmm7_val[0], 22u32),
        (xmm_out_va + 24, xmm7_val[1], 23u32),
        (xmm_out_va + 32, xmm15_val[0], 24u32),
        (xmm_out_va + 40, xmm15_val[1], 25u32),
    ];
    for (addr, expected, code) in expected_lanes {
        asm.mov_rcx_imm64(addr);
        asm.emit(&[0x48, 0x8b, 0x01]); // mov rax, [rcx]
        asm.mov_rcx_imm64(expected);
        asm.assert_rax_eq_rcx(code);
    }

    // All checks passed -> exit_group(0)!
    asm.exit_group_imm(0);

    // ---- Signal handler (aligned to 16 bytes) ----
    while !asm.pos().is_multiple_of(16) {
        asm.emit(&[0x90]); // nop
    }
    let handler_va = code_page + (code_off + asm.pos()) as u64;
    // Aggressively clobber XMM0, XMM7, XMM15 (all 1s) and rax/r12/r13 inside handler!
    asm.emit(&[0x66, 0x0f, 0x76, 0xc0]); // pcmpeqd xmm0, xmm0
    asm.emit(&[0x66, 0x0f, 0x76, 0xff]); // pcmpeqd xmm7, xmm7
    asm.emit(&[0x66, 0x45, 0x0f, 0x76, 0xff]); // pcmpeqd xmm15, xmm15
    asm.mov_rax_imm64(0xBAD0_BAD0_BAD0_BAD0);
    asm.mov_r12_imm64(0xBAD1_BAD1_BAD1_BAD1);
    asm.mov_r13_imm64(0xBAD2_BAD2_BAD2_BAD2);
    // Record signo (edi) at [flag_va + 8] and set flag [flag_va] = 1.
    asm.mov_rcx_imm64(flag_va);
    asm.emit(&[0x89, 0x79, 0x08]); // mov dword ptr [rcx + 8], edi
    asm.emit(&[0xc7, 0x01, 0x01, 0x00, 0x00, 0x00]); // mov dword ptr [rcx], 1
    // Plain `ret`: pops Rule H2 `X86_64_LAYOUT.sigreturn_trampoline_addr` into rip!
    asm.ret();

    // Populate initial data page.
    let mut data_init = vec![0u8; PAGE_SIZE];
    data_init[0x010..0x016].copy_from_slice(b"ready\n");
    // KernelSigAction at +0x020: handler = handler_va, flags = 0 (NO SA_RESTORER!), restorer = 0, mask = 0.
    data_init[0x020..0x028].copy_from_slice(&handler_va.to_le_bytes());
    data_init[0x040..0x048].copy_from_slice(&tls_canary.to_le_bytes());
    data_init[0x060..0x068].copy_from_slice(&xmm0_val[0].to_le_bytes());
    data_init[0x068..0x070].copy_from_slice(&xmm0_val[1].to_le_bytes());
    data_init[0x070..0x078].copy_from_slice(&xmm7_val[0].to_le_bytes());
    data_init[0x078..0x080].copy_from_slice(&xmm7_val[1].to_le_bytes());
    data_init[0x080..0x088].copy_from_slice(&xmm15_val[0].to_le_bytes());
    data_init[0x088..0x090].copy_from_slice(&xmm15_val[1].to_le_bytes());

    let elf = build_x86_64_exec_elf(code_page, code_off, &asm.buf, data_page, &data_init);

    let quiescence = QuiescenceDomain::new();
    let pool = Arc::new(ExtentPool::new());
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).expect("TaskTables::new"));
    let mm = MmManager::new(
        tasks.table_set(),
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig::default(),
    )
    .expect("MmManager::new");
    let mut thread = quiescence.register();
    let as_handle = mm.create_address_space(&thread).unwrap();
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
        .unwrap();

    let loaded = load_static_elf64(
        &mm,
        &thread,
        as_handle,
        &elf,
        &ElfLoadSpec::new(&[b"/bin/x86_raw_trampoline"], &[]),
    )
    .expect("load raw trampoline ELF64");
    loaded.install_into_task(&tasks, &mut owner);

    let pspace = mm.platform_space(as_handle).unwrap();
    let vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: next_vcpu_id(),
            cpu_features: Default::default(),
        })
        .unwrap();

    let ready_pair = Arc::new((Mutex::new(Vec::<u8>::new()), Condvar::new()));
    let ready_sink = Arc::clone(&ready_pair);
    let _console_guard = install_console_sink(Arc::new(move |bytes| {
        let (lock, cv) = &*ready_sink;
        let mut buf = lock.lock().unwrap_or_else(|e| e.into_inner());
        buf.extend_from_slice(bytes);
        if buf.windows(6).any(|w| w == b"ready\n") {
            cv.notify_all();
        }
    }));

    let control = TaskControl::new(
        Arc::clone(&platform) as Arc<dyn Platform>,
        Arc::clone(&tasks),
        thread_group,
        vcpu,
    );
    let ctrl_handle = control.clone();
    let ctrl_q = Arc::clone(&quiescence);
    let ctrl_ready = Arc::clone(&ready_pair);

    let sender = thread::spawn(move || {
        let ctrl_thread = ctrl_q.register();
        let (lock, cv) = &*ctrl_ready;
        let mut buf = lock.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !buf.windows(6).any(|w| w == b"ready\n") {
            if let Some(exit) = ctrl_handle.exit_status() {
                panic!("raw trampoline guest exited early ({exit:?}) before printing `ready\\n`");
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for `ready\\n`");
            let (g, _) = cv
                .wait_timeout(buf, rem.min(Duration::from_millis(50)))
                .unwrap();
            buf = g;
        }
        drop(buf);
        ctrl_handle
            .send_sigterm(&ctrl_thread)
            .expect("send SIGTERM");
    });

    #[derive(Default)]
    struct TrampolineHooks {
        delivered_restorer: Option<u64>,
        sigreturn_rip: Option<u64>,
    }

    impl RunLoopHooks for TrampolineHooks {
        fn on_x86_64_syscall_enter(
            &mut self,
            nr: u64,
            _args: &SyscallArgs,
            regs: &X86_64Regs,
            _bypass_seccomp: bool,
        ) {
            if nr == x86_sys::SYS_RT_SIGRETURN {
                self.sigreturn_rip = Some(regs.rip);
            }
        }

        fn on_x86_64_signal_delivered(
            &mut self,
            signo: i32,
            layout: &SignalFrameLayout,
            _handler_regs: &X86_64Regs,
        ) {
            if signo == SIGTERM {
                self.delivered_restorer = Some(layout.restorer_addr);
            }
        }
    }

    let mut hooks = TrampolineHooks::default();
    let outcome = run_task_loop_with_hooks(
        platform.as_ref(),
        &mm,
        &tasks,
        vcpu,
        pspace,
        owner,
        thread_group,
        as_handle,
        &mut thread,
        &mut hooks,
    )
    .expect("run_task_loop_with_hooks");
    let _ = platform.destroy_vcpu(vcpu);
    control.notify_exited(outcome.exit);
    ready_pair.1.notify_all();
    sender.join().expect("join sender");

    assert_eq!(
        outcome.exit,
        TaskExit::GroupExited(0),
        "all live guest assertions (TLS, red zone, rax, GPRs, XMM0/7/15) must pass"
    );
    assert_eq!(
        hooks.delivered_restorer,
        Some(X86_64_LAYOUT.sigreturn_trampoline_addr),
        "no-SA_RESTORER handler must use Rule H2 x86-64 trampoline"
    );
    assert_eq!(
        hooks.sigreturn_rip,
        Some(X86_64_LAYOUT.sigreturn_trampoline_addr + SIGRETURN_TRAMPOLINE_BYTES.len() as u64),
        "handler `ret` must execute `movq $15, %rax; syscall` on the mapped Rule H2 trampoline page"
    );

    // Also verify handler recorded signo == SIGTERM at [flag_va + 8].
    let mut sig_bytes = [0u8; 4];
    mm.copy_in(as_handle, flag_va + 8, &mut sig_bytes).unwrap();
    assert_eq!(i32::from_le_bytes(sig_bytes), SIGTERM);

    let mut deferred = DeferredList::new();
    tasks.exit_task(outcome.owner, 0, &thread);
    let _ = tasks.reap_thread_group(thread_group, &thread, &mut deferred);
    tasks.drain_deferred_list(&mut deferred, &thread, |_| {});
    mm.destroy_address_space(&thread, as_handle).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0, "no ExtentPool frames leaked");
}

// ============================================================================
// Test 3: Live `g1-adjacent` syscalls + `writev` on real x86-64 PtracePlatform
// ============================================================================

fn run_g1_adjacent_syscalls_and_writev<P: Platform + 'static>(platform: Arc<P>) {
    let code_page = 0x0000_0000_0040_0000u64;
    let code_off = 0x100usize;
    let data_page = 0x0000_0000_0050_0000u64;

    // Data layout:
    // +0x000 (16B): clock_getres Timespec output
    // +0x020 (24B): sigaltstack old_ss output
    // +0x040 (48B): 3 iovecs -> ("hello ", "", "x86_64\n")
    // +0x080 (6B):  "hello "
    // +0x090 (7B):  "x86_64\n"
    let ts_va = data_page;
    let ss_va = data_page + 0x020;
    let iov_va = data_page + 0x040;
    let s1_va = data_page + 0x080;
    let s2_va = data_page + 0x090;

    let mut asm = X86Asm::new();

    // getpid() == 1 (init)
    asm.mov_rax_imm64(x86_sys::SYS_GETPID);
    asm.syscall();
    asm.mov_rcx_imm64(1);
    asm.assert_rax_eq_rcx(1);

    // gettid() == 1
    asm.mov_rax_imm64(x86_sys::SYS_GETTID);
    asm.syscall();
    asm.mov_rcx_imm64(1);
    asm.assert_rax_eq_rcx(2);

    // getppid() == 0
    asm.mov_rax_imm64(x86_sys::SYS_GETPPID);
    asm.syscall();
    asm.mov_rcx_imm64(0);
    asm.assert_rax_eq_rcx(3);

    // getuid / getgid / geteuid / getegid == 0
    for (idx, nr) in [
        x86_sys::SYS_GETUID,
        x86_sys::SYS_GETGID,
        x86_sys::SYS_GETEUID,
        x86_sys::SYS_GETEGID,
    ]
    .iter()
    .enumerate()
    {
        asm.mov_rax_imm64(*nr);
        asm.syscall();
        asm.mov_rcx_imm64(0);
        asm.assert_rax_eq_rcx(4 + idx as u32);
    }

    // clock_getres(CLOCK_MONOTONIC, ts_va) == 0, tv_sec == 0, tv_nsec == 1
    asm.mov_rax_imm64(x86_sys::SYS_CLOCK_GETRES);
    asm.mov_rdi_imm64(CLOCK_MONOTONIC as u64);
    asm.mov_rsi_imm64(ts_va);
    asm.syscall();
    asm.mov_rcx_imm64(0);
    asm.assert_rax_eq_rcx(10);
    asm.mov_rcx_imm64(ts_va + 8);
    asm.emit(&[0x48, 0x8b, 0x01]); // mov rax, [ts_va + 8] (tv_nsec)
    asm.mov_rcx_imm64(1);
    asm.assert_rax_eq_rcx(11);

    // sigaltstack(NULL, ss_va) == 0, old.flags == SS_DISABLE
    asm.mov_rax_imm64(x86_sys::SYS_SIGALTSTACK);
    asm.mov_rdi_imm64(0);
    asm.mov_rsi_imm64(ss_va);
    asm.syscall();
    asm.mov_rcx_imm64(0);
    asm.assert_rax_eq_rcx(12);
    asm.mov_rcx_imm64(ss_va + 8);
    asm.emit(&[0x8b, 0x01]); // mov eax, dword ptr [rcx] (zero-extends to rax)
    asm.mov_rcx_imm64(u64::from(SS_DISABLE));
    asm.assert_rax_eq_rcx(13);

    // writev(1, iov_va, 3) == 13 ("hello x86_64\n")
    asm.mov_rax_imm64(x86_sys::SYS_WRITEV);
    asm.mov_rdi_imm64(1);
    asm.mov_rsi_imm64(iov_va);
    asm.mov_rdx_imm64(3);
    asm.syscall();
    asm.mov_rcx_imm64(13);
    asm.assert_rax_eq_rcx(14);

    asm.exit_group_imm(0);

    let mut data_init = vec![0u8; PAGE_SIZE];
    data_init[0x080..0x086].copy_from_slice(b"hello ");
    data_init[0x090..0x097].copy_from_slice(b"x86_64\n");
    // iov[0]: (s1_va, 6)
    data_init[0x040..0x048].copy_from_slice(&s1_va.to_le_bytes());
    data_init[0x048..0x050].copy_from_slice(&6u64.to_le_bytes());
    // iov[1]: (0, 0)
    // iov[2]: (s2_va, 7)
    data_init[0x060..0x068].copy_from_slice(&s2_va.to_le_bytes());
    data_init[0x068..0x070].copy_from_slice(&7u64.to_le_bytes());

    let elf = build_x86_64_exec_elf(code_page, code_off, &asm.buf, data_page, &data_init);

    let quiescence = QuiescenceDomain::new();
    let pool = Arc::new(ExtentPool::new());
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
    let mm = MmManager::new(
        tasks.table_set(),
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig::default(),
    )
    .unwrap();
    let mut thread = quiescence.register();
    let as_handle = mm.create_address_space(&thread).unwrap();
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
        .unwrap();

    let loaded = load_static_elf64(
        &mm,
        &thread,
        as_handle,
        &elf,
        &ElfLoadSpec::new(&[b"/bin/x86_g1_adjacent"], &[]),
    )
    .unwrap();
    loaded.install_into_task(&tasks, &mut owner);

    let pspace = mm.platform_space(as_handle).unwrap();
    let vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: next_vcpu_id(),
            cpu_features: Default::default(),
        })
        .unwrap();

    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let cap_sink = Arc::clone(&captured);
    let _console_guard = install_console_sink(Arc::new(move |bytes| {
        cap_sink.lock().unwrap().extend_from_slice(bytes);
    }));

    let mut hooks = rvisor_kernel_sys::NoopHooks;
    let outcome = run_task_loop_with_hooks(
        platform.as_ref(),
        &mm,
        &tasks,
        vcpu,
        pspace,
        owner,
        thread_group,
        as_handle,
        &mut thread,
        &mut hooks,
    )
    .unwrap();
    let _ = platform.destroy_vcpu(vcpu);

    assert_eq!(outcome.exit, TaskExit::GroupExited(0));
    assert_eq!(&*captured.lock().unwrap(), b"hello x86_64\n");

    let mut deferred = DeferredList::new();
    tasks.exit_task(outcome.owner, 0, &thread);
    let _ = tasks.reap_thread_group(thread_group, &thread, &mut deferred);
    tasks.drain_deferred_list(&mut deferred, &thread, |_| {});
    mm.destroy_address_space(&thread, as_handle).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0, "no ExtentPool frames leaked");
}

// ============================================================================
// Test 4: Live x86-64 `nanosleep` interrupted by `SIGTERM` -> writes `rem`,
//         runs handler via Rule H2 trampoline, returns `-EINTR` in `rax`
// ============================================================================

fn run_nanosleep_interrupted_by_sigterm_writes_rem_and_returns_eintr<P: Platform + 'static>(
    platform: Arc<P>,
) {
    use rvisor_kernel_abi::errno::Errno;

    let code_page = 0x0000_0000_0040_0000u64;
    let code_off = 0x100usize;
    let data_page = 0x0000_0000_0050_0000u64;

    // Data layout:
    // +0x000 (4B):  handler_called flag
    // +0x010 (6B):  "ready\n"
    // +0x020 (32B): KernelSigAction { handler, flags=0 (no SA_RESTORER), restorer=0, mask=0 }
    // +0x040 (16B): req Timespec { tv_sec: 30, tv_nsec: 0 }
    // +0x050 (16B): rem Timespec output (initialized to 0xFFFF...)
    let flag_va = data_page;
    let ready_va = data_page + 0x010;
    let kact_va = data_page + 0x020;
    let req_va = data_page + 0x040;
    let rem_va = data_page + 0x050;

    let mut asm = X86Asm::new();

    // 1. Install SIGTERM handler (no SA_RESTORER -> Rule H2 trampoline).
    asm.mov_rax_imm64(x86_sys::SYS_RT_SIGACTION);
    asm.mov_rdi_imm64(SIGTERM as u64);
    asm.mov_rsi_imm64(kact_va);
    asm.mov_rdx_imm64(0);
    asm.mov_r10_imm64(8);
    asm.syscall();
    asm.mov_rcx_imm64(0);
    asm.assert_rax_eq_rcx(1);

    // 2. Emit "ready\n" so controller knows handler is installed and nanosleep is imminent.
    asm.mov_rax_imm64(x86_sys::SYS_WRITE);
    asm.mov_rdi_imm64(1);
    asm.mov_rsi_imm64(ready_va);
    asm.mov_rdx_imm64(6);
    asm.syscall();

    // 3. Call nanosleep(req_va, rem_va) — interrupted by SIGTERM, must return -EINTR in rax!
    asm.mov_rax_imm64(x86_sys::SYS_NANOSLEEP);
    asm.mov_rdi_imm64(req_va);
    asm.mov_rsi_imm64(rem_va);
    asm.syscall();
    asm.mov_rcx_imm64(Errno::EINTR.to_syscall_ret());
    asm.assert_rax_eq_rcx(2);

    // 4. Verify handler actually ran ([flag_va] == 1).
    asm.mov_rcx_imm64(flag_va);
    asm.emit(&[0x8b, 0x01]); // mov eax, dword ptr [rcx]
    asm.mov_rcx_imm64(1);
    asm.assert_rax_eq_rcx(3);

    asm.exit_group_imm(0);

    while !asm.pos().is_multiple_of(16) {
        asm.emit(&[0x90]);
    }
    let handler_va = code_page + (code_off + asm.pos()) as u64;
    asm.mov_rcx_imm64(flag_va);
    asm.emit(&[0xc7, 0x01, 0x01, 0x00, 0x00, 0x00]); // mov dword ptr [rcx], 1
    asm.ret();

    let mut data_init = vec![0u8; PAGE_SIZE];
    data_init[0x010..0x016].copy_from_slice(b"ready\n");
    data_init[0x020..0x028].copy_from_slice(&handler_va.to_le_bytes());
    data_init[0x040..0x048].copy_from_slice(&30i64.to_le_bytes()); // req.tv_sec = 30
    data_init[0x050..0x060].fill(0xFF); // rem sentinel

    let elf = build_x86_64_exec_elf(code_page, code_off, &asm.buf, data_page, &data_init);

    let quiescence = QuiescenceDomain::new();
    let pool = Arc::new(ExtentPool::new());
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
    let mm = MmManager::new(
        tasks.table_set(),
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig::default(),
    )
    .unwrap();
    let mut thread = quiescence.register();
    let as_handle = mm.create_address_space(&thread).unwrap();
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
        .unwrap();

    let loaded = load_static_elf64(
        &mm,
        &thread,
        as_handle,
        &elf,
        &ElfLoadSpec::new(&[b"/bin/x86_nanosleep"], &[]),
    )
    .unwrap();
    loaded.install_into_task(&tasks, &mut owner);

    let pspace = mm.platform_space(as_handle).unwrap();
    let vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: next_vcpu_id(),
            cpu_features: Default::default(),
        })
        .unwrap();

    let nanosleep_entered = Arc::new((Mutex::new(false), Condvar::new()));
    let ns_hook_flag = Arc::clone(&nanosleep_entered);

    let _console_guard = install_console_sink(Arc::new(|_| {}));

    let control = TaskControl::new(
        Arc::clone(&platform) as Arc<dyn Platform>,
        Arc::clone(&tasks),
        thread_group,
        vcpu,
    );
    let ctrl_handle = control.clone();
    let ctrl_q = Arc::clone(&quiescence);
    let ctrl_ns = Arc::clone(&nanosleep_entered);

    let sender = thread::spawn(move || {
        let ctrl_thread = ctrl_q.register();
        let (lock, cv) = &*ctrl_ns;
        let mut entered = lock.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !*entered {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for nanosleep entry");
            let (g, _) = cv
                .wait_timeout(entered, rem.min(Duration::from_millis(50)))
                .unwrap();
            entered = g;
        }
        drop(entered);
        // Brief yield so the task enters `sleep_interruptible_resumable`, then send SIGTERM.
        thread::sleep(Duration::from_millis(20));
        ctrl_handle
            .send_sigterm(&ctrl_thread)
            .expect("send SIGTERM");
    });

    struct NanosleepHook {
        entered: Arc<(Mutex<bool>, Condvar)>,
    }

    impl RunLoopHooks for NanosleepHook {
        fn on_x86_64_syscall_enter(
            &mut self,
            nr: u64,
            _args: &SyscallArgs,
            _regs: &X86_64Regs,
            _bypass_seccomp: bool,
        ) {
            if nr == x86_sys::SYS_NANOSLEEP {
                let (lock, cv) = &*self.entered;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            }
        }
    }

    let mut hooks = NanosleepHook {
        entered: ns_hook_flag,
    };
    let outcome = run_task_loop_with_hooks(
        platform.as_ref(),
        &mm,
        &tasks,
        vcpu,
        pspace,
        owner,
        thread_group,
        as_handle,
        &mut thread,
        &mut hooks,
    )
    .unwrap();
    let _ = platform.destroy_vcpu(vcpu);
    control.notify_exited(outcome.exit);
    sender.join().expect("join sender");

    assert_eq!(outcome.exit, TaskExit::GroupExited(0));

    // Verify `rem` was populated with remaining time strictly in (0, 30s].
    let mut rem_bytes = [0u8; 16];
    mm.copy_in(as_handle, rem_va, &mut rem_bytes).unwrap();
    let rem_sec = i64::from_le_bytes(rem_bytes[0..8].try_into().unwrap());
    let rem_nsec = i64::from_le_bytes(rem_bytes[8..16].try_into().unwrap());
    assert!(
        (0..=30).contains(&rem_sec) && (0..1_000_000_000).contains(&rem_nsec),
        "unexpected nanosleep rem: {rem_sec}s {rem_nsec}ns"
    );
    assert!(rem_sec > 0 || rem_nsec > 0, "remaining time should be > 0");

    let mut deferred = DeferredList::new();
    tasks.exit_task(outcome.owner, 0, &thread);
    let _ = tasks.reap_thread_group(thread_group, &thread, &mut deferred);
    tasks.drain_deferred_list(&mut deferred, &thread, |_| {});
    mm.destroy_address_space(&thread, as_handle).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0, "no ExtentPool frames leaked");
}

// ============================================================================
// Platform test matrix: PtracePlatform, SeccompTrapPlatform, KvmPlatform
// ============================================================================

#[test]
fn live_x86_64_ptrace_musl_spinloop_sigterm_exits_zero() {
    run_musl_spinloop_sigterm_exits_zero(Arc::clone(&host_state().ptrace));
}

#[test]
fn live_x86_64_ptrace_raw_sigaction_no_sa_restorer_trampoline_and_xmm_preservation() {
    run_raw_sigaction_no_sa_restorer_trampoline_and_xmm_preservation(Arc::clone(
        &host_state().ptrace,
    ));
}

#[test]
fn live_x86_64_ptrace_g1_adjacent_syscalls_and_writev() {
    run_g1_adjacent_syscalls_and_writev(Arc::clone(&host_state().ptrace));
}

#[test]
fn live_x86_64_ptrace_nanosleep_interrupted_by_sigterm_writes_rem_and_returns_eintr() {
    run_nanosleep_interrupted_by_sigterm_writes_rem_and_returns_eintr(Arc::clone(
        &host_state().ptrace,
    ));
}

#[test]
fn live_x86_64_systrap_musl_spinloop_sigterm_exits_zero() {
    let Some(plat) = host_state().systrap.as_ref() else {
        eprintln!("skipping live_x86_64_systrap_*: SeccompTrapPlatform unsupported");
        return;
    };
    run_musl_spinloop_sigterm_exits_zero(Arc::clone(plat));
}

#[test]
fn live_x86_64_systrap_raw_sigaction_no_sa_restorer_trampoline_and_xmm_preservation() {
    let Some(plat) = host_state().systrap.as_ref() else {
        eprintln!("skipping live_x86_64_systrap_*: SeccompTrapPlatform unsupported");
        return;
    };
    run_raw_sigaction_no_sa_restorer_trampoline_and_xmm_preservation(Arc::clone(plat));
}

#[test]
fn live_x86_64_systrap_g1_adjacent_syscalls_and_writev() {
    let Some(plat) = host_state().systrap.as_ref() else {
        eprintln!("skipping live_x86_64_systrap_*: SeccompTrapPlatform unsupported");
        return;
    };
    run_g1_adjacent_syscalls_and_writev(Arc::clone(plat));
}

#[test]
fn live_x86_64_systrap_nanosleep_interrupted_by_sigterm_writes_rem_and_returns_eintr() {
    let Some(plat) = host_state().systrap.as_ref() else {
        eprintln!("skipping live_x86_64_systrap_*: SeccompTrapPlatform unsupported");
        return;
    };
    run_nanosleep_interrupted_by_sigterm_writes_rem_and_returns_eintr(Arc::clone(plat));
}

#[test]
fn live_x86_64_kvm_musl_spinloop_sigterm_exits_zero() {
    let Some(plat) = host_state().kvm.as_ref() else {
        eprintln!("skipping live_x86_64_kvm_*: KvmPlatform unsupported (/dev/kvm unavailable)");
        return;
    };
    run_musl_spinloop_sigterm_exits_zero(Arc::clone(plat));
}

#[test]
fn live_x86_64_kvm_raw_sigaction_no_sa_restorer_trampoline_and_xmm_preservation() {
    let Some(plat) = host_state().kvm.as_ref() else {
        eprintln!("skipping live_x86_64_kvm_*: KvmPlatform unsupported (/dev/kvm unavailable)");
        return;
    };
    run_raw_sigaction_no_sa_restorer_trampoline_and_xmm_preservation(Arc::clone(plat));
}

#[test]
fn live_x86_64_kvm_g1_adjacent_syscalls_and_writev() {
    let Some(plat) = host_state().kvm.as_ref() else {
        eprintln!("skipping live_x86_64_kvm_*: KvmPlatform unsupported (/dev/kvm unavailable)");
        return;
    };
    run_g1_adjacent_syscalls_and_writev(Arc::clone(plat));
}

#[test]
fn live_x86_64_kvm_nanosleep_interrupted_by_sigterm_writes_rem_and_returns_eintr() {
    let Some(plat) = host_state().kvm.as_ref() else {
        eprintln!("skipping live_x86_64_kvm_*: KvmPlatform unsupported (/dev/kvm unavailable)");
        return;
    };
    run_nanosleep_interrupted_by_sigterm_writes_rem_and_returns_eintr(Arc::clone(plat));
}
