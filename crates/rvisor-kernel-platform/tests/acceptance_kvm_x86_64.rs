//! Acceptance tests for Linux x86-64 `KvmPlatform` (K1).
//!
//! All tests are non-ignored and run on Linux x86-64 hosts with `/dev/kvm`.
//! On hosts without `/dev/kvm` (e.g. standard CI runners), `KvmPlatform::new()`
//! returns `Err(PlatformError::Unsupported)` and each test skips cleanly.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use core::ffi::{c_int, c_long};
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::signal::{
    BUS_ADRALN, SI_KERNEL, SIGBUS, SIGFPE, SIGILL, SIGSEGV, SIGTRAP, SIGUSR1,
};
use rvisor_kernel_arch::x86_64::{
    FpState, PAGE_SIZE, SIGRETURN_TRAMPOLINE, USER_CS, USER_DS, USER32_CS, X86_64, X86_64_LAYOUT,
    XFEATURE_MASK_FPSSE, XFEATURE_MASK_HI16_ZMM, XFEATURE_MASK_OPMASK, XFEATURE_MASK_YMM,
    XFEATURE_MASK_ZMM_HI256, XSAVE_XSTATE_BV_OFFSET, XSTATE_HEADER_SIZE, XSTATE_MIN_SIZE, eflags,
    syscall,
};
use rvisor_kernel_arch::{Arch, ArchKind};
use rvisor_kernel_core::{
    Access, CacheMode, DeviceRange, DirtyRange, Exit, ExtentRun, GuestRange, Host, MapSource,
    Platform, PlatformError, Prot, RegionId, SignalInfo, VcpuConfig, VcpuId,
};
use rvisor_kernel_platform::{
    BackingRegistry, KvmDirtyMode, KvmPageTableStats, KvmPlatform, LinuxHost,
};

const PAGE: usize = PAGE_SIZE as usize;
const HUGE_2M: usize = 2 * 1024 * 1024;
const HUGE_2M_U64: u64 = HUGE_2M as u64;

/// Encode a baseline `FpState` into a `kvm.caps().fp_state.size`-byte XSAVE/FXSAVE buffer.
fn fp_state_to_image(kvm: &KvmPlatform, fp: &FpState) -> Vec<u8> {
    let size = kvm.caps().fp_state.size as usize;
    let mut buf = vec![0u8; size];
    buf[..FpState::FXSAVE_SIZE].copy_from_slice(&fp.to_le_bytes());
    if size >= XSTATE_MIN_SIZE {
        buf[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8]
            .copy_from_slice(&XFEATURE_MASK_FPSSE.to_le_bytes());
    }
    buf
}

fn fp_state_from_image(buf: &[u8]) -> FpState {
    let fixed: &[u8; FpState::FXSAVE_SIZE] = buf[..FpState::FXSAVE_SIZE].try_into().unwrap();
    FpState::from_le_bytes(fixed)
}

/// Construct a `KvmPlatform`, returning `None` (clean skip) only when `/dev/kvm`
/// is unavailable on the host (`PlatformError::Unsupported`).
fn try_kvm() -> Option<KvmPlatform> {
    match KvmPlatform::new() {
        Ok(p) => Some(p),
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping KVM test: /dev/kvm not available on this host");
            None
        }
        Err(e) => panic!("unexpected KvmPlatform::new() error: {e:?}"),
    }
}

fn write_bytes(base: usize, offset: usize, bytes: &[u8]) {
    // SAFETY: Caller passes an active host backing mapping covering `[offset..offset + bytes.len())`.
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), (base + offset) as *mut u8, bytes.len());
    }
}

fn read_u64(base: usize, offset: usize) -> u64 {
    let mut buf = [0u8; 8];
    // SAFETY: Caller passes an active host backing mapping covering `[offset..offset + 8)`.
    unsafe {
        core::ptr::copy_nonoverlapping((base + offset) as *const u8, buf.as_mut_ptr(), 8);
    }
    u64::from_le_bytes(buf)
}

fn write_u64(base: usize, offset: usize, val: u64) {
    write_bytes(base, offset, &val.to_le_bytes());
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let pid = std::process::id();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-kvm-{tag}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Runs `body` on its own thread and fails with the step it last noted when it has not
/// returned within `limit`: a wait that never ends fails one test with a diagnostic
/// instead of stalling the whole binary. The stuck thread is left behind.
fn run_bounded(limit: Duration, body: impl FnOnce(&dyn Fn(String)) + Send + 'static) {
    let step = Arc::new(Mutex::new(String::from("start")));
    let (tx, rx) = mpsc::channel();
    let worker = {
        let step = Arc::clone(&step);
        std::thread::spawn(move || {
            body(&|s| *step.lock().unwrap() = s);
            let _ = tx.send(());
        })
    };
    match rx.recv_timeout(limit) {
        Ok(()) => {}
        Err(RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(worker.join().expect_err("body dropped its sender"))
        }
        Err(RecvTimeoutError::Timeout) => {
            panic!(
                "not finished after {limit:?}; last step: {}",
                step.lock().unwrap()
            )
        }
    }
}

#[test]
fn kvm_x86_64_syscall_trap_fs_base_tls_and_thread_movability() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let kvm = Arc::new(kvm);

    // Verify object safety (`&dyn Platform`), PlatformCaps, and Rule H2 layout.
    let dyn_platform: &dyn Platform = &*kvm;
    let caps = dyn_platform.caps();
    assert_eq!(caps.arch, ArchKind::X86_64);
    assert!(caps.cpu_feature_masking);
    assert!(caps.native_dirty_tracking);
    assert!(caps.precise_fault_access);
    assert!(!caps.device_mapping);
    assert!(caps.vcpu_thread_movable);
    assert!(caps.fp_state.size as usize >= FpState::FXSAVE_SIZE);
    assert_eq!(
        caps.fp_state.align,
        if caps.fp_state.size as usize > FpState::FXSAVE_SIZE {
            64
        } else {
            16
        }
    );
    assert_eq!(
        caps.fp_state.feature_mask & XFEATURE_MASK_FPSSE,
        XFEATURE_MASK_FPSSE
    );
    assert_eq!(dyn_platform.layout(), X86_64_LAYOUT);

    let host = LinuxHost::new();
    let backing = host.alloc_backing(3 * PAGE).expect("alloc backing");

    // Page 0: code
    //   mov r12, qword ptr fs:[0]   ; 64 4c 8b 24 25 00 00 00 00  (9 bytes)
    //   syscall                     ; 0f 05                       (2 bytes -> RIP = +11)
    //   mov r13, rax                ; 49 89 c5                    (3 bytes)
    //   mov r14, qword ptr fs:[8]   ; 64 4c 8b 34 25 08 00 00 00  (9 bytes)
    //   mov rax, 60                 ; 48 c7 c0 3c 00 00 00        (7 bytes)
    //   syscall                     ; 0f 05                       (2 bytes -> RIP = +32)
    let code: &[u8] = &[
        0x64, 0x4c, 0x8b, 0x24, 0x25, 0x00, 0x00, 0x00, 0x00, // mov r12, fs:[0]
        0x0f, 0x05, // syscall #1
        0x49, 0x89, 0xc5, // mov r13, rax
        0x64, 0x4c, 0x8b, 0x34, 0x25, 0x08, 0x00, 0x00, 0x00, // mov r14, fs:[8]
        0x48, 0xc7, 0xc0, 0x3c, 0x00, 0x00, 0x00, // mov rax, 60
        0x0f, 0x05, // syscall #2
    ];
    write_bytes(backing.base, 0, code);

    // Page 1: TLS data
    let tls_val0 = 0x1122_3344_5566_7788u64;
    let tls_val1 = 0xaabb_ccdd_eeff_0011u64;
    write_u64(backing.base, PAGE, tls_val0);
    write_u64(backing.base, PAGE + 8, tls_val1);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_va = 0x0040_0000u64;
    let tls_va = 0x0050_0000u64;
    let stack_va = 0x0060_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(tls_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map tls");
    kvm.map(
        space,
        GuestRange::new(stack_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 2 * PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE - 8);
    X86_64::set_tls(&mut regs, tls_va);
    regs.rax = 39; // SYS_getpid
    regs.rdi = 0x1111;
    regs.rsi = 0x2222;
    regs.rdx = 0x3333;
    regs.r10 = 0x4444;
    regs.r8 = 0x5555;
    regs.r9 = 0x6666;

    let exit1 = kvm.run(vcpu, space, &mut regs).expect("run #1");
    assert_eq!(exit1, Exit::Syscall);
    assert_eq!(X86_64::syscall_nr(&regs), 39);
    assert_eq!(regs.rax, 39);
    assert_eq!(
        X86_64::syscall_args(&regs),
        [0x1111, 0x2222, 0x3333, 0x4444, 0x5555, 0x6666]
    );
    assert_eq!(regs.r12, tls_val0, "guest %fs:0 read must match TLS page");
    assert_eq!(X86_64::tls(&regs), tls_va, "fs_base must be preserved");
    assert_eq!(regs.rip, code_va + 11);
    assert_eq!(regs.rsp, stack_va + PAGE_SIZE - 8);

    // Move the vCPU to another OS thread and resume across the sysretq fast path.
    X86_64::set_syscall_ret(&mut regs, 0xdead_beef_cafe_1234);
    let kvm_clone = Arc::clone(&kvm);
    let regs_after = std::thread::spawn(move || {
        let exit2 = kvm_clone.run(vcpu, space, &mut regs).expect("run #2");
        assert_eq!(exit2, Exit::Syscall);
        regs
    })
    .join()
    .expect("join worker thread");

    assert_eq!(X86_64::syscall_nr(&regs_after), 60);
    assert_eq!(regs_after.r13, 0xdead_beef_cafe_1234);
    assert_eq!(regs_after.r14, tls_val1);
    assert_eq!(X86_64::tls(&regs_after), tls_va);
    assert_eq!(regs_after.rip, code_va + 32);

    // Verify `prepare_syscall_restart` cleanly exits the sysretq fast path and
    // re-executes the 2-byte `syscall` instruction with `orig_rax`.
    let mut restart_regs = regs_after;
    X86_64::prepare_syscall_restart(&mut restart_regs);
    assert_eq!(restart_regs.rip, code_va + 30);
    assert_eq!(
        kvm.run(vcpu, space, &mut restart_regs)
            .expect("run restarted syscall"),
        Exit::Syscall
    );
    assert_eq!(X86_64::syscall_nr(&restart_regs), 60);
    assert_eq!(restart_regs.rip, code_va + 32);

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_concurrent_multi_vcpu_shared_space_isolation() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let kvm = Arc::new(kvm);
    let host = LinuxHost::new();
    let backing = host.alloc_backing(3 * PAGE).expect("alloc backing");

    // Code: read `%fs:0` into r12, fault reading `[r12 + 0x100000]` (unmapped),
    // then after host advances RIP past the load, issue `syscall` with rax = r12.
    //   0: mov r12, qword ptr fs:[0]   (64 4c 8b 24 25 00 00 00 00)  9 bytes
    //   9: mov rax, [rdi]              (48 8b 07)                    3 bytes -> #PF(READ)
    //  12: mov rax, r12                (4c 89 e0)                    3 bytes
    //  15: syscall                     (0f 05)                       2 bytes
    let code: &[u8] = &[
        0x64, 0x4c, 0x8b, 0x24, 0x25, 0x00, 0x00, 0x00, 0x00, // mov r12, fs:[0]
        0x48, 0x8b, 0x07, // mov rax, [rdi]
        0x4c, 0x89, 0xe0, // mov rax, r12
        0x0f, 0x05, // syscall
    ];
    write_bytes(backing.base, 0, code);
    write_u64(backing.base, PAGE, 0xaaaa_1111_2222_3333);
    write_u64(backing.base, 2 * PAGE, 0xbbbb_4444_5555_6666);

    let space = kvm.new_address_space().expect("new_address_space");
    let code_va = 0x0040_0000u64;
    let tls0_va = 0x0050_0000u64;
    let tls1_va = 0x0051_0000u64;
    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(tls0_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ,
    )
    .expect("map tls0");
    kvm.map(
        space,
        GuestRange::new(tls1_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 2 * PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ,
    )
    .expect("map tls1");

    let vcpu0 = kvm.new_vcpu(&VcpuConfig::default()).expect("vcpu0");
    let vcpu1 = kvm.new_vcpu(&VcpuConfig::default()).expect("vcpu1");
    assert_ne!(vcpu0, vcpu1);

    let run_worker = |vcpu: VcpuId, tls_va: u64, fault_va: u64, expect_val: u64| {
        let kvm = Arc::clone(&kvm);
        std::thread::spawn(move || {
            for _ in 0..50 {
                let mut regs = X86_64::init_user_regs(code_va, tls_va);
                X86_64::set_tls(&mut regs, tls_va);
                regs.rdi = fault_va;
                assert_eq!(
                    kvm.run(vcpu, space, &mut regs).expect("fault run"),
                    Exit::Fault {
                        addr: fault_va,
                        access: Access::READ,
                    }
                );
                assert_eq!(regs.r12, expect_val);
                assert_eq!(regs.rip, code_va + 9);
                regs.rip = code_va + 12;
                assert_eq!(
                    kvm.run(vcpu, space, &mut regs).expect("syscall run"),
                    Exit::Syscall
                );
                assert_eq!(X86_64::syscall_nr(&regs), expect_val);
                assert_eq!(X86_64::tls(&regs), tls_va);
            }
        })
    };

    let t0 = run_worker(vcpu0, tls0_va, 0x0080_0000, 0xaaaa_1111_2222_3333);
    let t1 = run_worker(vcpu1, tls1_va, 0x0090_0000, 0xbbbb_4444_5555_6666);
    t0.join().expect("join t0");
    t1.join().expect("join t1");

    kvm.destroy_vcpu(vcpu0).expect("destroy vcpu0");
    kvm.destroy_vcpu(vcpu1).expect("destroy vcpu1");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_fp_state_round_trip_xmm_paddq() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let backing = host.alloc_backing(2 * PAGE).expect("alloc backing");

    // Page 0: SSE instructions operating on preloaded XMM0, XMM1 and memory [rbx]:
    //   movdqu xmm2, [rbx]   ; f3 0f 6f 13
    //   paddq  xmm0, xmm1    ; 66 0f d4 c1
    //   paddq  xmm0, xmm2    ; 66 0f d4 c2
    //   syscall              ; 0f 05
    let code: &[u8] = &[
        0xf3, 0x0f, 0x6f, 0x13, // movdqu xmm2, [rbx]
        0x66, 0x0f, 0xd4, 0xc1, // paddq xmm0, xmm1
        0x66, 0x0f, 0xd4, 0xc2, // paddq xmm0, xmm2
        0x0f, 0x05, // syscall
    ];
    write_bytes(backing.base, 0, code);

    // Page 1: 128-bit memory operand for xmm2
    let mem_lo = 0x0000_0001_0000_0005u64;
    let mem_hi = 0x0000_0002_0000_0007u64;
    write_u64(backing.base, PAGE, mem_lo);
    write_u64(backing.base, PAGE + 8, mem_hi);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_va = 0x0040_0000u64;
    let data_va = 0x0050_0000u64;
    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(data_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ,
    )
    .expect("map data");

    // Reject undersized buffers.
    assert_eq!(
        kvm.set_fp_state(vcpu, &[0u8; 64]),
        Err(PlatformError::InvalidArgument)
    );
    let mut small = [0u8; 64];
    assert_eq!(
        kvm.get_fp_state(vcpu, &mut small),
        Err(PlatformError::InvalidArgument)
    );

    let mut fp_in = FpState::default_user();
    fp_in.xmm_space[0] = [0x0000_0010_0000_0100, 0x0000_0020_0000_0200];
    fp_in.xmm_space[1] = [0x0000_0003_0000_0023, 0x0000_0004_0000_0045];
    fp_in.xmm_space[7] = [0xcafe_babe_1234_5678, 0x9abc_def0_fedc_ba98];
    kvm.set_fp_state(vcpu, &fp_state_to_image(&kvm, &fp_in))
        .expect("set_fp_state");

    let mut regs = X86_64::init_user_regs(code_va, data_va);
    regs.rbx = data_va;
    regs.rax = 1;

    let exit = kvm.run(vcpu, space, &mut regs).expect("run");
    assert_eq!(exit, Exit::Syscall);

    let mut out_bytes = vec![0u8; kvm.caps().fp_state.size as usize];
    kvm.get_fp_state(vcpu, &mut out_bytes)
        .expect("get_fp_state");
    let fp_out = fp_state_from_image(&out_bytes);

    let expect_lo = fp_in.xmm_space[0][0]
        .wrapping_add(fp_in.xmm_space[1][0])
        .wrapping_add(mem_lo);
    let expect_hi = fp_in.xmm_space[0][1]
        .wrapping_add(fp_in.xmm_space[1][1])
        .wrapping_add(mem_hi);
    assert_eq!(fp_out.xmm_space[0], [expect_lo, expect_hi]);
    assert_eq!(fp_out.xmm_space[1], fp_in.xmm_space[1]);
    assert_eq!(fp_out.xmm_space[2], [mem_lo, mem_hi]);
    assert_eq!(fp_out.xmm_space[7], fp_in.xmm_space[7]);
    assert_eq!(fp_out.fcw, FpState::DEFAULT_FCW);
    assert_eq!(fp_out.mxcsr, FpState::DEFAULT_MXCSR);

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_precise_pf_fault_access_and_signals() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let backing = host.alloc_backing(3 * PAGE).expect("alloc backing");

    // Page 0: small test snippets at known offsets:
    //   +0x00: mov rax, [rdi]    (48 8b 07)
    //   +0x10: mov [rdi], rax    (48 89 07)
    //   +0x20: ud2               (0f 0b)
    //   +0x30: int3              (cc)
    //   +0x40: xor edx, edx; xor ecx, ecx; div rcx (31 d2 31 c9 48 f7 f1)
    //   +0x50: hlt               (f4) -> #GP from Ring 3
    write_bytes(backing.base, 0x00, &[0x48, 0x8b, 0x07]);
    write_bytes(backing.base, 0x10, &[0x48, 0x89, 0x07]);
    write_bytes(backing.base, 0x20, &[0x0f, 0x0b]);
    write_bytes(backing.base, 0x30, &[0xcc]);
    write_bytes(
        backing.base,
        0x40,
        &[0x31, 0xd2, 0x31, 0xc9, 0x48, 0xf7, 0xf1],
    );
    write_bytes(backing.base, 0x50, &[0xf4]);
    // Page 2 (mapped RW, no EXEC): valid `nop; syscall` bytes so NX causes #PF(EXEC)
    write_bytes(backing.base, 2 * PAGE, &[0x90, 0x0f, 0x05]);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_va = 0x0040_0000u64;
    let ro_va = 0x0050_0000u64;
    let nx_va = 0x0060_0000u64;
    let unmapped_va = 0x0070_0123u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(ro_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ,
    )
    .expect("map ro");
    kvm.map(
        space,
        GuestRange::new(nx_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 2 * PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map nx");

    // 1. Unmapped read -> Access::READ
    let mut regs = X86_64::init_user_regs(code_va, nx_va + PAGE_SIZE - 8);
    regs.rdi = unmapped_va;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("unmapped read"),
        Exit::Fault {
            addr: unmapped_va,
            access: Access::READ,
        }
    );
    assert_eq!(regs.rip, code_va);

    // 2. Write to read-only page -> Access::WRITE
    regs.rip = code_va + 0x10;
    regs.rdi = ro_va + 0x40;
    regs.rax = 0x1234;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("ro write"),
        Exit::Fault {
            addr: ro_va + 0x40,
            access: Access::WRITE,
        }
    );
    assert_eq!(regs.rip, code_va + 0x10);

    // 3. Execute non-executable page -> Access::EXEC
    regs.rip = nx_va;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("nx exec"),
        Exit::Fault {
            addr: nx_va,
            access: Access::EXEC,
        }
    );
    assert_eq!(regs.rip, nx_va);

    // 4. Ring-3 attempt to read supervisor-only Ring-0 kernel VA -> Access::READ
    regs.rip = code_va;
    regs.rdi = 0xffff_8000_0000_0000;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("kernel va read"),
        Exit::Fault {
            addr: 0xffff_8000_0000_0000,
            access: Access::READ,
        }
    );

    // 5. `ud2` -> SIGILL (ILL_ILLOPC = 1)
    regs.rip = code_va + 0x20;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("ud2"),
        Exit::Signal(SignalInfo {
            signo: SIGILL,
            code: 1,
            addr: code_va + 0x20,
        })
    );

    // 6. `int3` -> SIGTRAP (trap advances RIP past the 1-byte 0xcc instruction)
    regs.rip = code_va + 0x30;
    match kvm.run(vcpu, space, &mut regs).expect("int3") {
        Exit::Signal(sig) => {
            assert_eq!(sig.signo, SIGTRAP);
        }
        other => panic!("expected SIGTRAP from int3, got {other:?}"),
    }
    assert_eq!(regs.rip, code_va + 0x31);

    // 7. `#DE` (div by zero) -> SIGFPE
    regs.rip = code_va + 0x40;
    match kvm.run(vcpu, space, &mut regs).expect("div0") {
        Exit::Signal(sig) => {
            assert_eq!(sig.signo, SIGFPE);
            assert_eq!(sig.addr, code_va + 0x40 + 4); // `div rcx` starts at +0x44
        }
        other => panic!("expected SIGFPE from div0, got {other:?}"),
    }

    // 8. `#GP` (`hlt` in Ring 3) -> SIGSEGV (SI_KERNEL, addr = 0)
    regs.rip = code_va + 0x50;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("hlt #GP"),
        Exit::Signal(SignalInfo {
            signo: SIGSEGV,
            code: SI_KERNEL,
            addr: 0,
        })
    );

    // Unused import check guard for BUS_ADRALN (also verify `#AC` if EFLAGS.AC is set):
    // Set EFLAGS.AC (bit 18) and load misaligned qword from `[rdi]` (`ro_va + 1`).
    regs.rip = code_va;
    regs.rdi = ro_va + 1;
    regs.eflags |= rvisor_kernel_arch::x86_64::eflags::AC;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("#AC"),
        Exit::Signal(SignalInfo {
            signo: SIGBUS,
            code: BUS_ADRALN,
            addr: code_va,
        })
    );

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_protect_unmap_tlb_invalidation_and_shootdown() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let kvm = Arc::new(kvm);
    let host = LinuxHost::new();
    let backing = host.alloc_backing(3 * PAGE).expect("alloc backing");

    // Page 0:
    //   +0x00: mov [rdi], rsi ; syscall  (48 89 37 0f 05)
    //   +0x10: mov rax, [rdi] ; syscall  (48 8b 07 0f 05)
    //   +0x20: inc qword ptr [rdi]; jmp -5 (48 ff 07 eb fb)  (for concurrent shootdown test)
    write_bytes(backing.base, 0x00, &[0x48, 0x89, 0x37, 0x0f, 0x05]);
    write_bytes(backing.base, 0x10, &[0x48, 0x8b, 0x07, 0x0f, 0x05]);
    write_bytes(backing.base, 0x20, &[0x48, 0xff, 0x07, 0xeb, 0xfb]);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_va = 0x0040_0000u64;
    let data_va = 0x0050_0000u64;
    let data_range = GuestRange::new(data_va, PAGE_SIZE);

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        data_range,
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data RW");

    // 1. Write succeeds on RW mapping (populates guest TLB with RW entry).
    let mut regs = X86_64::init_user_regs(code_va, data_va + PAGE_SIZE - 8);
    regs.rdi = data_va;
    regs.rsi = 0xa5a5_5a5a_dead_beef;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("rw write"),
        Exit::Syscall
    );
    assert_eq!(read_u64(backing.base, PAGE), 0xa5a5_5a5a_dead_beef);

    // 2. `protect` -> READ; immediate re-write on same vCPU/CR3 must fault with WRITE!
    kvm.protect(space, data_range, Prot::READ)
        .expect("protect READ");
    regs.rip = code_va;
    regs.rsi = 0x1111_2222_3333_4444;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("write after protect READ"),
        Exit::Fault {
            addr: data_va,
            access: Access::WRITE,
        }
    );
    assert_eq!(read_u64(backing.base, PAGE), 0xa5a5_5a5a_dead_beef);

    // 3. Read still succeeds under Prot::READ.
    regs.rip = code_va + 0x10;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("read under Prot::READ"),
        Exit::Syscall
    );
    assert_eq!(regs.rax, 0xa5a5_5a5a_dead_beef);

    // 4. `protect` -> NONE faults on read, then `protect` -> READ restores mapping!
    kvm.protect(space, data_range, Prot::NONE)
        .expect("protect NONE");
    regs.rip = code_va + 0x10;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("read under Prot::NONE"),
        Exit::Fault {
            addr: data_va,
            access: Access::READ,
        }
    );
    kvm.protect(space, data_range, Prot::READ)
        .expect("restore Prot::READ");
    regs.rip = code_va + 0x10;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("read after restore"),
        Exit::Syscall
    );
    assert_eq!(regs.rax, 0xa5a5_5a5a_dead_beef);

    // 5. `unmap` -> read must fault with Access::READ.
    kvm.unmap(space, data_range).expect("unmap data");
    regs.rip = code_va + 0x10;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("read after unmap"),
        Exit::Fault {
            addr: data_va,
            access: Access::READ,
        }
    );

    // 6. Concurrent cross-thread TLB shootdown: vCPU spins incrementing `[data_va]`
    //    while another thread downgrades `data_va` from RW to READ. Once `protect`
    //    returns, the counter MUST NEVER advance again and vCPU exits with #PF(WRITE).
    kvm.map(
        space,
        data_range,
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 2 * PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("remap data RW for shootdown");
    write_u64(backing.base, 2 * PAGE, 0);

    let kvm_runner = Arc::clone(&kvm);
    let started = Arc::new(AtomicBool::new(false));
    let started_runner = Arc::clone(&started);
    let handle = std::thread::spawn(move || {
        let mut r = X86_64::init_user_regs(code_va + 0x20, data_va + PAGE_SIZE - 8);
        r.rdi = data_va;
        started_runner.store(true, Ordering::Release);
        kvm_runner.run(vcpu, space, &mut r)
    });

    while !started.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    // Wait until guest has executed at least one increment in Ring 3.
    let deadline = Instant::now() + Duration::from_secs(2);
    while read_u64(backing.base, 2 * PAGE) == 0 {
        assert!(
            Instant::now() < deadline,
            "guest failed to start incrementing"
        );
        std::thread::yield_now();
    }

    kvm.protect(space, data_range, Prot::READ)
        .expect("concurrent protect READ");
    let count_after_protect = read_u64(backing.base, 2 * PAGE);
    let exit = handle.join().expect("join runner").expect("runner result");
    assert_eq!(
        exit,
        Exit::Fault {
            addr: data_va,
            access: Access::WRITE,
        }
    );
    assert_eq!(
        read_u64(backing.base, 2 * PAGE),
        count_after_protect,
        "no guest write may occur after protect() returns"
    );

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

const WRITER_CODE_VA: u64 = 0x0040_0000;
const WRITER_DATA_VA: u64 = 0x0050_0000;
const WRITER_PROBE_VA: u64 = 0x0060_0000;

/// A fresh VM whose vCPU writes `[WRITER_PROBE_VA]` and then counts at `[WRITER_DATA_VA]`
/// in a loop. Fresh matters: the first exception a VM delivers takes a nested page fault on
/// the IDT/TSS pages, the window in which a kick or shootdown signal interrupts delivery.
struct WriterVm {
    kvm: Arc<KvmPlatform>,
    host: LinuxHost,
    region: RegionId,
    base: usize,
    space: rvisor_kernel_core::SpaceId,
    vcpu: VcpuId,
}

impl WriterVm {
    /// Alternates `KVM_CAP_SYNC_REGS` on and off by `seq`; both share `handle_async_exit`.
    fn new(seq: usize, probe_prot: Prot) -> Self {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let kvm = Arc::new(if seq.is_multiple_of(2) {
            KvmPlatform::with_registry(registry).expect("KvmPlatform")
        } else {
            KvmPlatform::with_registry_without_sync_regs(registry).expect("KvmPlatform")
        });
        let backing = host.alloc_backing(3 * PAGE).expect("alloc backing");
        // `.l: mov [rsi], rax; inc qword [rdi]; jmp .l`
        write_bytes(
            backing.base,
            0,
            &[0x48, 0x89, 0x06, 0x48, 0xff, 0x07, 0xeb, 0xf8],
        );
        let space = kvm.new_address_space().expect("new_address_space");
        for (va, offset, prot) in [
            (WRITER_CODE_VA, 0, Prot::READ.union(Prot::EXEC)),
            (WRITER_DATA_VA, PAGE_SIZE, Prot::READ.union(Prot::WRITE)),
            (WRITER_PROBE_VA, 2 * PAGE_SIZE, probe_prot),
        ] {
            kvm.map(
                space,
                GuestRange::new(va, PAGE_SIZE),
                MapSource::Extents(ExtentRun {
                    region: backing.id,
                    offset,
                    len: PAGE_SIZE,
                }),
                prot,
            )
            .expect("map");
        }
        let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
        Self {
            kvm,
            host,
            region: backing.id,
            base: backing.base,
            space,
            vcpu,
        }
    }

    fn regs(&self) -> rvisor_kernel_arch::x86_64::Regs {
        let mut r = X86_64::init_user_regs(WRITER_CODE_VA, WRITER_DATA_VA + PAGE_SIZE - 8);
        r.rdi = WRITER_DATA_VA;
        r.rsi = WRITER_PROBE_VA;
        r
    }

    fn counter(&self) -> u64 {
        read_u64(self.base, PAGE)
    }

    fn probe(&self) -> GuestRange {
        GuestRange::new(WRITER_PROBE_VA, PAGE_SIZE)
    }
}

impl Drop for WriterVm {
    fn drop(&mut self) {
        let _ = self.kvm.kick(self.vcpu);
        let _ = self.kvm.destroy_vcpu(self.vcpu);
        let _ = self.kvm.destroy_address_space(self.space);
        let _ = self.host.release_region(self.region);
    }
}

const WRITE_FAULT: Exit = Exit::Fault {
    addr: WRITER_PROBE_VA,
    access: Access::WRITE,
};

/// A guest exception whose delivery a kick or TLB shootdown interrupted is reported as
/// that exception: a write to a revoked page always surfaces as `#PF(WRITE)` at that page
/// (regression: `Fault { addr: 0, access: READ }`, see `docs/roadmap/platform-x86.md` Traps).
#[test]
fn kvm_x86_64_revoke_and_kick_racing_a_faulting_vcpu_report_the_real_fault() {
    if try_kvm().is_none() {
        return;
    }
    run_bounded(Duration::from_secs(90), revoke_and_kick_rounds);
}

fn revoke_and_kick_rounds(step: &dyn Fn(String)) {
    const ROUNDS: usize = 20;
    const KICK_DELAY_STEP: Duration = Duration::from_nanos(250);

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut total_kicks = 0u64;
    for round in 0..ROUNDS {
        // 1. `protect(READ)` revokes a vCPU writing the page in a loop on another thread.
        step(format!("round {round}: revoke, {total_kicks} kicks so far"));
        let vm = WriterVm::new(round, Prot::READ.union(Prot::WRITE));
        let (tx, rx) = mpsc::channel();
        let (kvm, vcpu, space, mut r) = (Arc::clone(&vm.kvm), vm.vcpu, vm.space, vm.regs());
        std::thread::spawn(move || {
            let _ = tx.send(kvm.run(vcpu, space, &mut r));
        });
        let writer_deadline = Instant::now() + Duration::from_secs(5);
        while vm.counter() == 0 {
            assert!(
                Instant::now() < writer_deadline,
                "round {round}: writer never ran"
            );
            std::thread::yield_now();
        }
        vm.kvm
            .protect(vm.space, vm.probe(), Prot::READ)
            .expect("protect READ");
        let after = vm.counter();
        let exit = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("writer did not return after protect");
        assert_eq!(exit, Ok(WRITE_FAULT), "round {round}: revoke");
        assert!(
            vm.counter() <= after + 1,
            "round {round}: vCPU wrote through the revoked mapping"
        );
        drop(vm);

        // 2. The first fault of a read-only probe races kicks. A kick is sent `delay` after
        //    `run` returned for the one before it, and `delay` grows with every kick: the
        //    kicks sweep the entry and the exception delivery, and the vCPU outruns them
        //    in the end. A kick sent with no pause after the one before lands before the
        //    vCPU has got from entry to its first fault for as long as the kicker is not
        //    preempted, so unpaced kicks can hold `run` off that fault indefinitely.
        let vm = WriterVm::new(round + 1, Prot::READ);
        let started = Instant::now();
        let (tx, rx) = mpsc::channel();
        let (kvm, vcpu, space, regs) = (Arc::clone(&vm.kvm), vm.vcpu, vm.space, vm.regs());
        std::thread::spawn(move || {
            loop {
                let mut r = regs;
                let exit = kvm.run(vcpu, space, &mut r);
                if tx.send(exit).is_err() || exit != Ok(Exit::Kicked) {
                    break;
                }
            }
        });
        let (mut kicks, mut delay) = (0u64, Duration::ZERO);
        let exit = loop {
            assert!(
                Instant::now() < deadline,
                "round {round}: no fault after {kicks} kicked returns in {:?}, last delay \
                 {delay:?} (starved, not stuck)",
                started.elapsed()
            );
            let kick_at = Instant::now() + delay;
            while Instant::now() < kick_at {
                std::hint::spin_loop();
            }
            vm.kvm.kick(vm.vcpu).expect("kick");
            step(format!(
                "round {round}: waiting for `run` to return after kick {kicks}, sent {delay:?} \
                 after the one before; {total_kicks} kicks in earlier rounds"
            ));
            let exit = loop {
                match rx.try_recv() {
                    Ok(exit) => break exit,
                    Err(TryRecvError::Empty) => assert!(
                        Instant::now() < deadline,
                        "round {round}: `run` did not return after kick {kicks}, sent \
                         {delay:?} after the one before (stuck in `run`)"
                    ),
                    Err(TryRecvError::Disconnected) => panic!("round {round}: runner died"),
                }
            };
            if exit != Ok(Exit::Kicked) {
                break exit;
            }
            kicks += 1;
            delay += KICK_DELAY_STEP.max(delay / 32);
        };
        println!(
            "round {round}: fault after {kicks} kicked returns, last delay {delay:?}, {:?}",
            started.elapsed()
        );
        assert_eq!(
            exit,
            Ok(WRITE_FAULT),
            "round {round}: after {kicks} kicks, last delay {delay:?}"
        );
        assert_eq!(vm.counter(), 0, "round {round}: probe stayed read-only");
        total_kicks += kicks;
    }
    assert!(total_kicks > 0, "no kick landed in {ROUNDS} rounds");
}

struct Progress {
    events: u64,
    advanced: u64,
    kicked: u64,
}

const PROGRESS_WINDOWS: u64 = 10;

/// Runs the writer loop for `PROGRESS_WINDOWS` windows of 25 ms while the main thread kicks
/// the vCPU (or, with `shootdown`, re-protects the probe page unchanged, which bumps the TLB
/// generation and waits for the vCPU to leave the guest) `period` after the event before,
/// and counts the windows in which the guest's counter advanced. The runner calls `run`
/// again with the registers it got back after every `Exit::Kicked`, as the kernel does.
fn writer_progress(seq: usize, period: Duration, shootdown: bool) -> Progress {
    let vm = WriterVm::new(seq, Prot::READ.union(Prot::WRITE));
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let (kvm, vcpu, space, mut r) = (Arc::clone(&vm.kvm), vm.vcpu, vm.space, vm.regs());
    let stop_runner = Arc::clone(&stop);
    std::thread::spawn(move || {
        let mut kicked = 0u64;
        let res = loop {
            match kvm.run(vcpu, space, &mut r) {
                Ok(Exit::Kicked) if stop_runner.load(Ordering::SeqCst) => break Ok(kicked),
                Ok(Exit::Kicked) => kicked += 1,
                other => break Err(other),
            }
        };
        let _ = tx.send(res);
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while vm.counter() == 0 {
        assert!(Instant::now() < deadline, "writer never ran");
        std::thread::yield_now();
    }
    let (mut events, mut advanced, mut last) = (0u64, 0u64, vm.counter());
    for _ in 0..PROGRESS_WINDOWS {
        let end = Instant::now() + Duration::from_millis(25);
        while Instant::now() < end {
            let at = Instant::now() + period;
            while Instant::now() < at {
                std::hint::spin_loop();
            }
            if shootdown {
                vm.kvm
                    .protect(vm.space, vm.probe(), Prot::READ.union(Prot::WRITE))
                    .expect("protect");
            } else {
                vm.kvm.kick(vm.vcpu).expect("kick");
            }
            events += 1;
        }
        let now = vm.counter();
        advanced += u64::from(now != last);
        last = now;
    }
    stop.store(true, Ordering::SeqCst);
    vm.kvm.kick(vm.vcpu).expect("kick");
    let kicked = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("run did not return after the last kick")
        .expect("writer exit");
    Progress {
        events,
        advanced,
        kicked,
    }
}

/// Kicks, and TLB shootdowns, at least 100 us apart (more often than the kernel kicks today)
/// leave a guest loop advancing when `run` resumes it after each `Exit::Kicked`. Windows
/// without progress come from the host descheduling the vCPU thread; a starved vCPU has none.
#[test]
fn kvm_x86_64_kicks_and_shootdowns_100us_apart_leave_a_guest_loop_advancing() {
    if try_kvm().is_none() {
        return;
    }
    run_bounded(Duration::from_secs(60), |step| {
        for seq in [0, 1] {
            for shootdown in [false, true] {
                let case = format!("sync_regs={} shootdown={shootdown}", seq == 0);
                step(case.clone());
                let p = writer_progress(seq, Duration::from_micros(100), shootdown);
                println!(
                    "{case}: advanced in {} of {PROGRESS_WINDOWS} windows, {} events, {} kicked \
                     returns",
                    p.advanced, p.events, p.kicked
                );
                assert!(
                    p.advanced * 2 >= PROGRESS_WINDOWS,
                    "{case}: guest advanced in only {} of {PROGRESS_WINDOWS} 25 ms windows",
                    p.advanced
                );
                assert!(
                    shootdown || p.kicked > 0,
                    "{case}: no kick made `run` return"
                );
            }
        }
    });
}

#[test]
fn kvm_x86_64_cross_thread_kick_inflight_and_prelatched() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let kvm = Arc::new(kvm);
    let host = LinuxHost::new();
    let backing = host.alloc_backing(PAGE).expect("alloc backing");

    // Infinite spin loop: `jmp .` (`eb fe`)
    write_bytes(backing.base, 0, &[0xeb, 0xfe]);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map spin");

    // 1. Pre-latched kick: calling `kick` BEFORE `run` returns `Exit::Kicked` immediately.
    kvm.kick(vcpu).expect("pre-latched kick");
    let mut regs = X86_64::init_user_regs(code_va, code_va);
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("run after pre-latched kick"),
        Exit::Kicked
    );
    assert_eq!(regs.rip, code_va);

    // 2. In-flight cross-thread kick interrupts `jmp .` promptly.
    let kvm_runner = Arc::clone(&kvm);
    let started = Arc::new(AtomicBool::new(false));
    let started_runner = Arc::clone(&started);
    let runner = std::thread::spawn(move || {
        let mut r = X86_64::init_user_regs(code_va, code_va);
        started_runner.store(true, Ordering::Release);
        let res = kvm_runner.run(vcpu, space, &mut r);
        (res, r)
    });

    while !started.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    std::thread::sleep(Duration::from_millis(20));

    let kick_start = Instant::now();
    kvm.kick(vcpu).expect("in-flight kick");
    let (res, r_after) = runner.join().expect("join kicked runner");
    let elapsed = kick_start.elapsed();
    assert_eq!(res.expect("kicked run"), Exit::Kicked);
    assert_eq!(r_after.rip, code_va);
    assert!(
        elapsed < Duration::from_secs(2),
        "in-flight kick took too long: {elapsed:?}"
    );

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_rule_h2_layout_readonly_sources_and_sigreturn_trampoline() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let backing = host.alloc_backing(2 * PAGE).expect("alloc backing");
    let private_anon = host.alloc_region(PAGE).expect("alloc private anon");

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let ext1 = MapSource::Extents(ExtentRun {
        region: backing.id,
        offset: 0,
        len: PAGE_SIZE,
    });

    // Reject Rule H2 reserved holes and invalid ranges.
    assert_eq!(
        kvm.map(space, GuestRange::new(0, PAGE_SIZE), ext1, Prot::READ),
        Err(PlatformError::InvalidAddress),
        "must reject low_reserved at 0x0"
    );
    assert_eq!(
        kvm.map(space, GuestRange::new(0x1000, PAGE_SIZE), ext1, Prot::READ),
        Err(PlatformError::InvalidAddress),
        "must reject low_reserved at 0x1000"
    );
    assert_eq!(
        kvm.map(
            space,
            GuestRange::new(X86_64_LAYOUT.stub_reserved.start, PAGE_SIZE),
            ext1,
            Prot::READ,
        ),
        Err(PlatformError::InvalidAddress),
        "must reject stub_reserved"
    );
    assert_eq!(
        kvm.map(
            space,
            GuestRange::new(
                X86_64_LAYOUT.sigreturn_trampoline_page + PAGE_SIZE,
                PAGE_SIZE
            ),
            ext1,
            Prot::READ,
        ),
        Err(PlatformError::InvalidAddress),
        "must reject non-trampoline vdso_reserved page"
    );
    assert_eq!(
        kvm.map(
            space,
            GuestRange::new(0x0040_0001, PAGE_SIZE),
            ext1,
            Prot::READ
        ),
        Err(PlatformError::InvalidAddress),
        "must reject unaligned VA"
    );
    assert_eq!(
        kvm.map(space, GuestRange::new(0x0040_0000, 0), ext1, Prot::READ),
        Err(PlatformError::InvalidAddress),
        "must reject zero length"
    );

    // Reject private `Host::alloc_region` and `MapSource::Device`.
    assert_eq!(
        kvm.map(
            space,
            GuestRange::new(0x0040_0000, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: private_anon.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ,
        ),
        Err(PlatformError::InvalidArgument),
        "must reject private Host::alloc_region"
    );
    assert_eq!(
        kvm.map(
            space,
            GuestRange::new(0x0040_0000, PAGE_SIZE),
            MapSource::Device(DeviceRange {
                device_id: 0,
                offset: 0,
                len: PAGE_SIZE,
                cache_mode: CacheMode::Uncached,
            }),
            Prot::READ,
        ),
        Err(PlatformError::Unsupported),
        "must reject MapSource::Device"
    );

    // Verify read-only registered file source (`desc.base == 0`, mmap'd read-only once by KvmPlatform).
    let tmp = TempDir::new("rofile");
    let ro_path = tmp.0.join("ro.bin");
    {
        let mut f = File::create(&ro_path).expect("create ro file");
        let mut data = vec![0u8; PAGE];
        data[0..8].copy_from_slice(&0x55aa_ff00_1234_5678u64.to_le_bytes());
        f.write_all(&data).expect("write ro file");
        f.sync_all().expect("sync ro file");
    }
    let ro_src_id = host
        .register_readonly_file(File::open(&ro_path).expect("open ro file"))
        .expect("register_readonly_file");
    let ro_ext = MapSource::Extents(ExtentRun {
        region: RegionId(ro_src_id),
        offset: 0,
        len: PAGE_SIZE,
    });
    assert_eq!(
        kvm.map(
            space,
            GuestRange::new(0x0041_0000, PAGE_SIZE),
            ro_ext,
            Prot::READ.union(Prot::WRITE),
        ),
        Err(PlatformError::InvalidArgument),
        "must reject writable mapping of read-only file source"
    );
    kvm.map(
        space,
        GuestRange::new(0x0041_0000, PAGE_SIZE),
        ro_ext,
        Prot::READ,
    )
    .expect("map read-only file source");

    // Verify guest can read from the read-only file source.
    write_bytes(backing.base, PAGE, &[0x48, 0x8b, 0x07, 0x0f, 0x05]); // mov rax, [rdi]; syscall
    kvm.map(
        space,
        GuestRange::new(0x0042_0000, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map reader code");
    let mut regs = X86_64::init_user_regs(0x0042_0000, 0x0042_0000);
    regs.rdi = 0x0041_0000;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("read ro file"),
        Exit::Syscall
    );
    assert_eq!(regs.rax, 0x55aa_ff00_1234_5678);

    // Permit `sigreturn_trampoline_page` RX and execute `SIGRETURN_TRAMPOLINE` bytes.
    write_bytes(backing.base, 0, SIGRETURN_TRAMPOLINE);
    kvm.map(
        space,
        GuestRange::new(X86_64_LAYOUT.sigreturn_trampoline_page, PAGE_SIZE),
        ext1,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map sigreturn trampoline page");

    let mut tramp_regs =
        X86_64::init_user_regs(X86_64_LAYOUT.sigreturn_trampoline_addr, 0x0042_0000);
    let exit = kvm
        .run(vcpu, space, &mut tramp_regs)
        .expect("run sigreturn trampoline");
    assert_eq!(exit, Exit::Syscall);
    assert_eq!(
        X86_64::syscall_nr(&tramp_regs),
        syscall::SYS_RT_SIGRETURN,
        "sigreturn trampoline must trap SYS_RT_SIGRETURN (15)"
    );

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.unregister_source(ro_src_id).expect("unregister ro");
    host.release_region(private_anon.id).expect("release anon");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_native_dirty_tracking_two_regions() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let reg_a = host.alloc_backing(8 * PAGE).expect("alloc region A");
    let reg_b = host.alloc_backing(8 * PAGE).expect("alloc region B");

    // Code snippet 0 (+0x00): warm-up reads of code page, reg_a page 0, and reg_b page 0
    //   before opening the dirty-tracking window (in Linux KVM, cold NPT faults on a
    //   writable memfd slot eagerly create writable 4 KiB SPTEs; enabling
    //   KVM_MEM_LOG_DIRTY_PAGES write-protects existing SPTEs so subsequent reads and
    //   instruction fetches produce zero dirty bits).
    // Code snippet 1 (+0x20):
    //   Read reg_a page 0 and reg_b page 0 (must NOT mark either dirty!), then write:
    //   reg_a page 1 ([rdi + 0x1000]), reg_a page 2 ([rdi + 0x2000]),
    //   reg_a page 6 ([rdi + 0x6000]), reg_b page 4 ([rsi + 0x4000]), then syscall.
    // Code snippet 2 (+0x60):
    //   Write ONLY reg_a page 1 ([rdi + 0x1000]), then syscall (verifies re-arming).
    let snippet0: &[u8] = &[
        0x48, 0x8b, 0x07, // mov rax, [rdi]             (warm-read page 0 of A)
        0x48, 0x8b, 0x06, // mov rax, [rsi]             (warm-read page 0 of B)
        0x0f, 0x05, // syscall
    ];
    let snippet1: &[u8] = &[
        0x48, 0x8b, 0x07, // mov rax, [rdi]             (read page 0 of A)
        0x48, 0x8b, 0x06, // mov rax, [rsi]             (read page 0 of B)
        0x48, 0xc7, 0x87, 0x00, 0x10, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, // mov qword [rdi+0x1000], 1
        0x48, 0xc7, 0x87, 0x00, 0x20, 0x00, 0x00, 0x02, 0x00, 0x00,
        0x00, // mov qword [rdi+0x2000], 2
        0x48, 0xc7, 0x87, 0x00, 0x60, 0x00, 0x00, 0x06, 0x00, 0x00,
        0x00, // mov qword [rdi+0x6000], 6
        0x48, 0xc7, 0x86, 0x00, 0x40, 0x00, 0x00, 0x04, 0x00, 0x00,
        0x00, // mov qword [rsi+0x4000], 4
        0x0f, 0x05, // syscall
    ];
    let snippet2: &[u8] = &[
        0x48, 0xc7, 0x87, 0x00, 0x10, 0x00, 0x00, 0x99, 0x00, 0x00,
        0x00, // mov qword [rdi+0x1000], 0x99
        0x0f, 0x05, // syscall
    ];
    write_bytes(code_reg.base, 0x00, snippet0);
    write_bytes(code_reg.base, 0x20, snippet1);
    write_bytes(code_reg.base, 0x60, snippet2);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_va = 0x0040_0000u64;
    let va_a = 0x0100_0000u64;
    let va_b = 0x0200_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(va_a, 8 * PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: reg_a.id,
            offset: 0,
            len: 8 * PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map reg_a");
    kvm.map(
        space,
        GuestRange::new(va_b, 8 * PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: reg_b.id,
            offset: 0,
            len: 8 * PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map reg_b");

    // Exactly 3 whole-region backing memslots (1 per RegionId, never per-page).
    assert_eq!(kvm.backing_memslot_count(), 3);

    // Disabled by default -> take_dirty returns None.
    assert_eq!(kvm.take_dirty(), None);

    // Run warm-up reads (code page + reg_a[0] + reg_b[0]) before enabling dirty tracking.
    let mut regs = X86_64::init_user_regs(code_va, va_a + 7 * PAGE_SIZE);
    regs.rdi = va_a;
    regs.rsi = va_b;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("run warmup"),
        Exit::Syscall
    );

    // Enable native KVM dirty tracking (write-protects existing NPT/EPT SPTEs).
    kvm.set_dirty_tracking(true)
        .expect("set_dirty_tracking(true)");

    // Execute snippet 1 (re-reads code page, reg_a[0], reg_b[0]; writes specific pages).
    regs.rip = code_va + 0x20;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("run snippet1"),
        Exit::Syscall
    );

    let dirty1 = kvm.take_dirty().expect("take_dirty while enabled");
    assert_eq!(
        dirty1.ranges,
        vec![
            DirtyRange {
                region: reg_a.id,
                page_offset: 1,
                page_count: 2,
            },
            DirtyRange {
                region: reg_a.id,
                page_offset: 6,
                page_count: 1,
            },
            DirtyRange {
                region: reg_b.id,
                page_offset: 4,
                page_count: 1,
            },
        ],
        "dirty ranges must match exact written pages mapped to RegionId (never GPAs)"
    );

    // Second drain with no guest writes must be empty.
    let dirty2 = kvm.take_dirty().expect("take_dirty second drain");
    assert!(
        dirty2.ranges.is_empty(),
        "expected empty dirty set on second drain, got {:?}",
        dirty2.ranges
    );

    // Execute snippet 2 (re-write page 1 of reg_a) -> confirms KVM re-armed write-protection!
    regs.rip = code_va + 0x60;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("run snippet2"),
        Exit::Syscall
    );
    let dirty3 = kvm.take_dirty().expect("take_dirty after re-write");
    assert_eq!(
        dirty3.ranges,
        vec![DirtyRange {
            region: reg_a.id,
            page_offset: 1,
            page_count: 1,
        }]
    );

    // Also verify a brand-new backing region mapped WHILE dirty tracking is enabled
    // automatically registers with KVM_MEM_LOG_DIRTY_PAGES.
    let reg_c = host.alloc_backing(4 * PAGE).expect("alloc region C");
    let va_c = 0x0300_0000u64;
    kvm.map(
        space,
        GuestRange::new(va_c, 4 * PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: reg_c.id,
            offset: 0,
            len: 4 * PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map reg_c while dirty tracking active");
    assert_eq!(kvm.backing_memslot_count(), 4);
    regs.rip = code_va + 0x60; // writes [rdi + 0x1000] (page 1)
    regs.rdi = va_c;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("run reg_c write"),
        Exit::Syscall
    );
    let dirty4 = kvm.take_dirty().expect("take_dirty for reg_c");
    assert_eq!(
        dirty4.ranges,
        vec![DirtyRange {
            region: reg_c.id,
            page_offset: 1,
            page_count: 1,
        }]
    );

    // Disable dirty tracking -> take_dirty returns None again.
    kvm.set_dirty_tracking(false)
        .expect("set_dirty_tracking(false)");
    assert_eq!(kvm.take_dirty(), None);

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(reg_c.id).expect("release reg_c");
    host.release_region(reg_b.id).expect("release reg_b");
    host.release_region(reg_a.id).expect("release reg_a");
    host.release_region(code_reg.id).expect("release code_reg");
}

#[test]
fn kvm_x86_64_cpuid_feature_masking_and_fxsave_xcr0_cap() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let backing = host.alloc_backing(PAGE).expect("alloc backing");

    // +0x00: CPUID leaf 1 -> r12 = ECX, r13 = EDX, syscall
    let leaf1_code: &[u8] = &[
        0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
        0x31, 0xc9, // xor ecx, ecx
        0x0f, 0xa2, // cpuid
        0x49, 0x89, 0xcc, // mov r12, rcx
        0x49, 0x89, 0xd5, // mov r13, rdx
        0x0f, 0x05, // syscall
    ];
    // +0x20: CPUID leaf 7 subleaf 0 -> r12 = EBX, r13 = ECX, r14 = EDX, syscall
    let leaf7_code: &[u8] = &[
        0xb8, 0x07, 0x00, 0x00, 0x00, // mov eax, 7
        0x31, 0xc9, // xor ecx, ecx
        0x0f, 0xa2, // cpuid
        0x49, 0x89, 0xdc, // mov r12, rbx
        0x49, 0x89, 0xcd, // mov r13, rcx
        0x49, 0x89, 0xd6, // mov r14, rdx
        0x0f, 0x05, // syscall
    ];
    // +0x40: CPUID leaf 0xD subleaf 0 -> r12 = EAX, r13 = EBX, r14 = ECX, r15 = EDX, syscall
    let leaf0d_code: &[u8] = &[
        0xb8, 0x0d, 0x00, 0x00, 0x00, // mov eax, 0x0d
        0x31, 0xc9, // xor ecx, ecx
        0x0f, 0xa2, // cpuid
        0x49, 0x89, 0xc4, // mov r12, rax
        0x49, 0x89, 0xdd, // mov r13, rbx
        0x49, 0x89, 0xce, // mov r14, rcx
        0x49, 0x89, 0xd7, // mov r15, rdx
        0x0f, 0x05, // syscall
    ];
    write_bytes(backing.base, 0x00, leaf1_code);
    write_bytes(backing.base, 0x20, leaf7_code);
    write_bytes(backing.base, 0x40, leaf0d_code);

    let space = kvm.new_address_space().expect("new_address_space");
    let code_va = 0x0040_0000u64;
    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    const BIT_FMA: u32 = 1 << 12;
    const BIT_SSE4_2: u32 = 1 << 20;
    const BIT_XSAVE: u32 = 1 << 26;
    const BIT_AVX: u32 = 1 << 28;
    const BIT_F16C: u32 = 1 << 29;
    const BIT_FSGSBASE: u32 = 1 << 0;
    const BIT_AVX2: u32 = 1 << 5;
    const BIT_MPX: u32 = 1 << 14;
    const BIT_AVX512F: u32 = 1 << 16;
    const BIT_PKU: u32 = 1 << 3;
    const BIT_OSPKE: u32 = 1 << 4;
    const BIT_AMX_TILE: u32 = 1 << 24;
    const XFEATURE_MASK_AVX512: u64 =
        XFEATURE_MASK_OPMASK | XFEATURE_MASK_ZMM_HI256 | XFEATURE_MASK_HI16_ZMM;

    // `host_cpu_features()` must strip FSGSBASE/MPX/PKU/AMX and align `xcr0` with `caps().fp_state`.
    let fp_layout = kvm.caps().fp_state;
    let host_features = kvm.host_cpu_features();
    assert_eq!(host_features.leaf7_ebx & (BIT_FSGSBASE | BIT_MPX), 0);
    assert_eq!(host_features.leaf7_ecx & (BIT_PKU | BIT_OSPKE), 0);
    assert_eq!(host_features.leaf7_edx & BIT_AMX_TILE, 0);
    if (host_features.leaf1_ecx & BIT_XSAVE) != 0 {
        assert_eq!(host_features.xcr0, fp_layout.feature_mask);
    }
    assert_ne!(
        host_features.leaf1_ecx & BIT_SSE4_2,
        0,
        "expected host CPUID leaf 1 ECX to advertise SSE4.2 (got 0x{:08x})",
        host_features.leaf1_ecx
    );

    // vCPU 0: default (unmasked) CPUID — passes through host+KVM vector features while
    // keeping FSGSBASE/MPX/PKU/AMX stripped and leaf 0xD coherent with `caps().fp_state`.
    let vcpu_full = kvm
        .new_vcpu(&VcpuConfig {
            id: VcpuId(0),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu full");
    let mut regs_full = X86_64::init_user_regs(code_va, code_va);
    assert_eq!(
        kvm.run(vcpu_full, space, &mut regs_full)
            .expect("run leaf1 full"),
        Exit::Syscall
    );
    let full_ecx = regs_full.r12 as u32;
    assert_ne!(full_ecx & BIT_SSE4_2, 0, "unmasked guest should see SSE4.2");
    assert_eq!(
        (full_ecx & BIT_AVX) != 0,
        (fp_layout.feature_mask & XFEATURE_MASK_YMM) != 0,
        "AVX CPUID bit must match YMM bit in fp_state.feature_mask"
    );

    regs_full.rip = code_va + 0x20;
    assert_eq!(
        kvm.run(vcpu_full, space, &mut regs_full)
            .expect("run leaf7 full"),
        Exit::Syscall
    );
    let full_leaf7_ebx = regs_full.r12 as u32;
    let full_leaf7_ecx = regs_full.r13 as u32;
    let full_leaf7_edx = regs_full.r14 as u32;
    assert_eq!(
        full_leaf7_ebx & (BIT_FSGSBASE | BIT_MPX),
        0,
        "FSGSBASE and MPX must always be stripped"
    );
    assert_eq!(
        full_leaf7_ecx & (BIT_PKU | BIT_OSPKE),
        0,
        "PKU and OSPKE must always be stripped"
    );
    assert_eq!(
        full_leaf7_edx & BIT_AMX_TILE,
        0,
        "AMX_TILE must always be stripped"
    );
    assert_eq!(
        (full_leaf7_ebx & BIT_AVX512F) != 0,
        (fp_layout.feature_mask & XFEATURE_MASK_AVX512) == XFEATURE_MASK_AVX512,
        "AVX512F CPUID bit must match AVX-512 bits in fp_state.feature_mask"
    );

    if (full_ecx & BIT_XSAVE) != 0 {
        regs_full.rip = code_va + 0x40;
        assert_eq!(
            kvm.run(vcpu_full, space, &mut regs_full)
                .expect("run leaf0d full"),
            Exit::Syscall
        );
        let xcr0_lo = regs_full.r12 as u32;
        let xsave_cur_sz = regs_full.r13 as u32;
        let xsave_max_sz = regs_full.r14 as u32;
        let xcr0_hi = regs_full.r15 as u32;
        assert_eq!(xcr0_lo, fp_layout.feature_mask as u32);
        assert_eq!(xcr0_hi, (fp_layout.feature_mask >> 32) as u32);
        assert_eq!(xsave_cur_sz, fp_layout.size);
        assert_eq!(xsave_max_sz, fp_layout.size);
    }

    // vCPU 1: caller mask clearing SSE4.2 and AVX (while attempting to request FSGSBASE/PKU/AMX).
    // Dependent sweep must clear FMA/F16C/AVX2/AVX512F and cap leaf 0xD back to FPSSE (576B).
    let mut reduced = host_features;
    reduced.leaf1_ecx &= !(BIT_SSE4_2 | BIT_AVX);
    reduced.leaf7_ebx |= BIT_FSGSBASE | BIT_MPX;
    reduced.leaf7_ecx |= BIT_PKU | BIT_OSPKE;
    reduced.leaf7_edx |= BIT_AMX_TILE;

    let vcpu_masked = kvm
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: reduced,
        })
        .expect("new_vcpu masked");
    let mut regs_masked = X86_64::init_user_regs(code_va, code_va);
    assert_eq!(
        kvm.run(vcpu_masked, space, &mut regs_masked)
            .expect("run leaf1 masked"),
        Exit::Syscall
    );
    let masked_ecx = regs_masked.r12 as u32;
    let masked_edx = regs_masked.r13 as u32;
    assert_eq!(
        masked_ecx & (BIT_SSE4_2 | BIT_AVX | BIT_FMA | BIT_F16C),
        0,
        "masked guest must NOT observe SSE4.2 or AVX/FMA/F16C (got 0x{masked_ecx:08x})"
    );
    assert_ne!(masked_ecx, full_ecx);
    assert_ne!(masked_edx & (1 << 26), 0, "SSE2 bit must stay enabled");

    regs_masked.rip = code_va + 0x20;
    assert_eq!(
        kvm.run(vcpu_masked, space, &mut regs_masked)
            .expect("run leaf7 masked"),
        Exit::Syscall
    );
    assert_eq!(
        (regs_masked.r12 as u32) & (BIT_FSGSBASE | BIT_MPX | BIT_AVX2 | BIT_AVX512F),
        0,
        "caller mask clearing AVX must sweep AVX2/AVX512F and never re-enable FSGSBASE/MPX"
    );
    assert_eq!(
        (regs_masked.r13 as u32) & (BIT_PKU | BIT_OSPKE),
        0,
        "caller mask must not re-enable PKU/OSPKE"
    );
    assert_eq!(
        (regs_masked.r14 as u32) & BIT_AMX_TILE,
        0,
        "caller mask must not re-enable AMX_TILE"
    );

    if (masked_ecx & BIT_XSAVE) != 0 {
        regs_masked.rip = code_va + 0x40;
        assert_eq!(
            kvm.run(vcpu_masked, space, &mut regs_masked)
                .expect("run leaf0d masked"),
            Exit::Syscall
        );
        let expected_fpsse_sz = (FpState::FXSAVE_SIZE + XSTATE_HEADER_SIZE) as u32;
        assert_eq!(regs_masked.r12 as u32, XFEATURE_MASK_FPSSE as u32);
        assert_eq!(regs_masked.r15 as u32, 0);
        assert_eq!(regs_masked.r13 as u32, expected_fpsse_sz);
        assert_eq!(regs_masked.r14 as u32, expected_fpsse_sz);

        // Passing a full-platform-mask XSAVE image to a narrowed-XCR0 vCPU must
        // filter to that vCPU's `xcr0` (`FPSSE`) and zero higher components.
        let mut wide_img = fp_state_to_image(&kvm, &FpState::default_user());
        if wide_img.len() > XSTATE_MIN_SIZE {
            wide_img[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8]
                .copy_from_slice(&fp_layout.feature_mask.to_le_bytes());
            wide_img[XSTATE_MIN_SIZE..].fill(0xaa);
        }
        kvm.set_fp_state(vcpu_masked, &wide_img)
            .expect("set_fp_state on narrowed-XCR0 vCPU must filter cleanly");
        let mut narrow_out = vec![0u8; fp_layout.size as usize];
        kvm.get_fp_state(vcpu_masked, &mut narrow_out)
            .expect("get_fp_state on narrowed-XCR0 vCPU");
        let narrow_bv = u64::from_le_bytes(
            narrow_out[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8]
                .try_into()
                .unwrap(),
        );
        assert_eq!(narrow_bv, XFEATURE_MASK_FPSSE);
        assert!(
            narrow_out[XSTATE_MIN_SIZE..].iter().all(|&b| b == 0),
            "extended components above narrowed vCPU xcr0 must read back zero"
        );
    }

    // vCPU 2 (when host+KVM expose AVX-512): caller mask clearing AVX512F while keeping AVX/AVX2.
    if (fp_layout.feature_mask & XFEATURE_MASK_AVX512) == XFEATURE_MASK_AVX512 {
        let mut avx2_only = host_features;
        avx2_only.leaf7_ebx &= !BIT_AVX512F;
        let vcpu_avx2 = kvm
            .new_vcpu(&VcpuConfig {
                id: VcpuId(2),
                cpu_features: avx2_only,
            })
            .expect("new_vcpu avx2_only");
        let mut regs_avx2 = X86_64::init_user_regs(code_va, code_va);
        assert_eq!(
            kvm.run(vcpu_avx2, space, &mut regs_avx2)
                .expect("run leaf1 avx2"),
            Exit::Syscall
        );
        assert_ne!(
            (regs_avx2.r12 as u32) & BIT_AVX,
            0,
            "AVX must stay enabled when only AVX512F is masked off"
        );
        regs_avx2.rip = code_va + 0x20;
        assert_eq!(
            kvm.run(vcpu_avx2, space, &mut regs_avx2)
                .expect("run leaf7 avx2"),
            Exit::Syscall
        );
        assert_eq!(
            (regs_avx2.r12 as u32) & BIT_AVX512F,
            0,
            "AVX512F must be cleared"
        );
        regs_avx2.rip = code_va + 0x40;
        assert_eq!(
            kvm.run(vcpu_avx2, space, &mut regs_avx2)
                .expect("run leaf0d avx2"),
            Exit::Syscall
        );
        assert_eq!(
            regs_avx2.r12 as u32,
            (XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM) as u32
        );
        assert_eq!(regs_avx2.r13 as u32, 832);
        assert_eq!(regs_avx2.r14 as u32, 832);
        kvm.destroy_vcpu(vcpu_avx2).expect("destroy avx2_only");
    }

    kvm.destroy_vcpu(vcpu_masked).expect("destroy masked");
    kvm.destroy_vcpu(vcpu_full).expect("destroy full");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_cve_2012_0217_noncanonical_and_high_canonical_rip_after_syscall() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let backing = host.alloc_backing(PAGE).expect("alloc backing");
    // +0x00: `syscall; syscall`
    // +0x10: `jmp rax` (`ff e0`) -> Ring-3 indirect branch to supervisor VA
    write_bytes(backing.base, 0x00, &[0x0f, 0x05, 0x0f, 0x05]);
    write_bytes(backing.base, 0x10, &[0xff, 0xe0]);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    // 1. Trigger `Exit::Syscall` so the vCPU is parked at `LSTAR_SYSRET_VA` (`at_sysret_stub == true`).
    let mut regs = X86_64::init_user_regs(code_va, code_va);
    regs.rax = 39;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("initial syscall"),
        Exit::Syscall
    );

    // 2. Non-canonical `rip = 0x0000_8000_0000_0000` (CVE-2012-0217) immediately after syscall.
    regs.rip = 0x0000_8000_0000_0000;
    regs.rcx = 0x0000_8000_0000_0000;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("non-canonical rip after syscall"),
        Exit::Signal(SignalInfo {
            signo: SIGSEGV,
            code: SI_KERNEL,
            addr: 0,
        })
    );

    // 3. Re-arm `at_sysret_stub == true` via a normal syscall, then set high-canonical
    //    supervisor VA `0xffff_8000_0000_1000` (Ring-0 stub page): must NEVER execute
    //    via `sysretq` in Ring 0; must enter Ring 3 and fault `#PF(EXEC)` on `U/S = 0`.
    regs.rip = code_va;
    regs.rax = 39;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("re-arm syscall"),
        Exit::Syscall
    );

    let high_canonical = 0xffff_8000_0000_1000u64;
    regs.rip = high_canonical;
    regs.rcx = high_canonical;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("high-canonical rip after syscall"),
        Exit::Fault {
            addr: high_canonical,
            access: Access::EXEC,
        }
    );

    // 4. Also verify a live Ring-3 `jmp rax` into the Ring-0 stub page faults `#PF(EXEC)`
    //    via hardware `U/S = 0` page protection.
    regs.rip = code_va + 0x10;
    regs.rax = high_canonical;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("ring-3 jmp to supervisor stub"),
        Exit::Fault {
            addr: high_canonical,
            access: Access::EXEC,
        }
    );

    // 5. Confirm the vCPU remains healthy and can resume normal user execution.
    regs.rip = code_va + 2;
    regs.rax = 60;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("normal syscall after CVE check"),
        Exit::Syscall
    );
    assert_eq!(X86_64::syscall_nr(&regs), 60);

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_rflags_sanitization_strips_privileged_bits_and_blocks_port_io() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let backing = host.alloc_backing(2 * PAGE).expect("alloc backing");

    // +0x00: `pushfq; pop r12; syscall` (observe actual Ring-3 hardware RFLAGS)
    write_bytes(backing.base, 0x00, &[0x9c, 0x41, 0x5c, 0x0f, 0x05]);
    // +0x10: `out 0x80, al` -> must `#GP` in Ring 3 even if caller requested IOPL=3
    write_bytes(backing.base, 0x10, &[0xe6, 0x80]);
    // +0x20: `in al, 0x80` -> must `#GP` in Ring 3 even if caller requested IOPL=3
    write_bytes(backing.base, 0x20, &[0xe4, 0x80]);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let stack_va = 0x0050_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(stack_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let forbidden_bits = eflags::IOPL
        | eflags::NT
        | eflags::VM
        | eflags::VIF
        | eflags::VIP
        | (1 << 3)
        | (1 << 5)
        | (1 << 15)
        | (0xffff_ffffu64 << 32);

    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE - 8);
    regs.eflags = eflags::CF | forbidden_bits; // deliberately omit FIXED/IF too

    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("run pushfq"),
        Exit::Syscall
    );
    let observed = regs.r12;
    assert_eq!(
        observed & forbidden_bits,
        0,
        "privileged/reserved RFLAGS bits must be stripped (got 0x{observed:016x})"
    );
    assert_eq!(
        observed & (eflags::FIXED | eflags::IF | eflags::CF),
        eflags::FIXED | eflags::IF | eflags::CF,
        "FIXED, IF, and allowed user flags must be preserved"
    );

    // Ring-3 `out 0x80, al` with IOPL=3 requested must trap `#GP` -> `SIGSEGV`.
    regs.rip = code_va + 0x10;
    regs.eflags = eflags::DEFAULT_USER_EFLAGS | eflags::IOPL | eflags::VM | eflags::NT;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("ring3 out #GP"),
        Exit::Signal(SignalInfo {
            signo: SIGSEGV,
            code: SI_KERNEL,
            addr: 0,
        })
    );

    // Ring-3 `in al, 0x80` with IOPL=3 requested must trap `#GP` -> `SIGSEGV`.
    regs.rip = code_va + 0x20;
    regs.eflags = eflags::DEFAULT_USER_EFLAGS | eflags::IOPL;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("ring3 in #GP"),
        Exit::Signal(SignalInfo {
            signo: SIGSEGV,
            code: SI_KERNEL,
            addr: 0,
        })
    );

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_gs_base_read_write_and_preservation_across_syscalls_and_faults() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let backing = host.alloc_backing(3 * PAGE).expect("alloc backing");

    // Page 0:
    //   0: mov r12, qword ptr gs:[0]   ; 65 4c 8b 24 25 00 00 00 00  (9 bytes)
    //   9: mov qword ptr gs:[8], r12   ; 65 4c 89 24 25 08 00 00 00  (9 bytes)
    //  18: syscall                     ; 0f 05                       (2 bytes -> +20)
    //  20: mov rax, [rdi]              ; 48 8b 07                    (3 bytes -> #PF at +20)
    //  23: mov r13, qword ptr gs:[8]   ; 65 4c 8b 2c 25 08 00 00 00  (9 bytes)
    //  32: syscall                     ; 0f 05                       (2 bytes -> +34)
    let code: &[u8] = &[
        0x65, 0x4c, 0x8b, 0x24, 0x25, 0x00, 0x00, 0x00, 0x00, // mov r12, gs:[0]
        0x65, 0x4c, 0x89, 0x24, 0x25, 0x08, 0x00, 0x00, 0x00, // mov gs:[8], r12
        0x0f, 0x05, // syscall #1
        0x48, 0x8b, 0x07, // mov rax, [rdi] (#PF)
        0x65, 0x4c, 0x8b, 0x2c, 0x25, 0x08, 0x00, 0x00, 0x00, // mov r13, gs:[8]
        0x0f, 0x05, // syscall #2
    ];
    write_bytes(backing.base, 0, code);

    let gs_magic = 0xfeed_face_c0de_1234u64;
    write_u64(backing.base, PAGE, gs_magic);
    write_u64(backing.base, PAGE + 8, 0);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let gs_va = 0x0050_0000u64;
    let fs_va = 0x0060_0000u64;
    let fault_va = 0x0070_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(gs_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map gs page");
    kvm.map(
        space,
        GuestRange::new(fs_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 2 * PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map fs page");

    let mut regs = X86_64::init_user_regs(code_va, fs_va + PAGE_SIZE - 8);
    regs.fs_base = fs_va;
    regs.gs_base = gs_va;
    regs.rdi = fault_va;

    // 1. Syscall #1: verifies %gs read and write + preserved fs_base/gs_base.
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("gs syscall #1"),
        Exit::Syscall
    );
    assert_eq!(regs.r12, gs_magic);
    assert_eq!(read_u64(backing.base, PAGE + 8), gs_magic);
    assert_eq!(regs.gs_base, gs_va);
    assert_eq!(regs.fs_base, fs_va);
    assert_eq!(regs.rip, code_va + 20);

    // 2. `#PF` slow path (invokes `ioctl_get_sregs`): verifies fs_base/gs_base preserved.
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("gs fault"),
        Exit::Fault {
            addr: fault_va,
            access: Access::READ,
        }
    );
    assert_eq!(regs.gs_base, gs_va);
    assert_eq!(regs.fs_base, fs_va);
    assert_eq!(regs.rip, code_va + 20);

    // 3. Skip faulting load and verify %gs:[8] still reads back cleanly across syscall #2.
    regs.rip = code_va + 23;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("gs syscall #2"),
        Exit::Syscall
    );
    assert_eq!(regs.r13, gs_magic);
    assert_eq!(regs.gs_base, gs_va);
    assert_eq!(regs.fs_base, fs_va);

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_protect_rejects_write_on_readonly_private_file_after_prot_none() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let code_backing = host.alloc_backing(PAGE).expect("alloc code backing");

    // +0x00: `mov rax, [rdi]; syscall`
    write_bytes(code_backing.base, 0x00, &[0x48, 0x8b, 0x07, 0x0f, 0x05]);
    // +0x10: `mov [rdi], rax; syscall`
    write_bytes(code_backing.base, 0x10, &[0x48, 0x89, 0x07, 0x0f, 0x05]);

    let tmp = TempDir::new("ro-protect");
    let ro_path = tmp.0.join("ro.bin");
    let expected = 0x1357_9bdf_2468_ace0u64;
    {
        let mut f = File::create(&ro_path).expect("create ro file");
        let mut data = vec![0u8; PAGE];
        data[0..8].copy_from_slice(&expected.to_le_bytes());
        f.write_all(&data).expect("write ro file");
        f.sync_all().expect("sync ro file");
    }

    let ro_src_id = host
        .register_readonly_file(File::open(&ro_path).expect("open ro file"))
        .expect("register_readonly_file");
    let ro_priv_region = host
        .map_readonly_private(ro_src_id, 0, PAGE)
        .expect("map_readonly_private");

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let ro_va_a = 0x0050_0000u64;
    let ro_va_b = 0x0051_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    for (va, region) in [(ro_va_a, RegionId(ro_src_id)), (ro_va_b, ro_priv_region.id)] {
        let range = GuestRange::new(va, PAGE_SIZE);
        let src = MapSource::Extents(ExtentRun {
            region,
            offset: 0,
            len: PAGE_SIZE,
        });
        assert_eq!(
            kvm.map(space, range, src, Prot::READ.union(Prot::WRITE)),
            Err(PlatformError::InvalidArgument),
            "map() must reject Prot::WRITE on PrivateFile"
        );
        kvm.map(space, range, src, Prot::READ)
            .expect("map PrivateFile READ");

        // Direct upgrade to WRITE must be rejected.
        assert_eq!(
            kvm.protect(space, range, Prot::READ.union(Prot::WRITE)),
            Err(PlatformError::InvalidArgument),
            "protect(RW) must reject PrivateFile"
        );

        // Transition through Prot::NONE and attempt Prot::WRITE / Prot::RW — must still reject!
        kvm.protect(space, range, Prot::NONE)
            .expect("protect NONE on PrivateFile");
        assert_eq!(
            kvm.protect(space, range, Prot::WRITE),
            Err(PlatformError::InvalidArgument),
            "protect(WRITE) after Prot::NONE must reject PrivateFile"
        );
        assert_eq!(
            kvm.protect(space, range, Prot::READ.union(Prot::WRITE)),
            Err(PlatformError::InvalidArgument),
            "protect(RW) after Prot::NONE must reject PrivateFile"
        );

        // Restoring Prot::READ succeeds and serves exact file bytes, while guest writes fault.
        kvm.protect(space, range, Prot::READ)
            .expect("restore READ on PrivateFile");
        let mut regs = X86_64::init_user_regs(code_va, code_va);
        regs.rdi = va;
        assert_eq!(
            kvm.run(vcpu, space, &mut regs).expect("read PrivateFile"),
            Exit::Syscall
        );
        assert_eq!(regs.rax, expected);

        regs.rip = code_va + 0x10;
        regs.rax = 0xdead;
        assert_eq!(
            kvm.run(vcpu, space, &mut regs)
                .expect("write PrivateFile faults"),
            Exit::Fault {
                addr: va,
                access: Access::WRITE,
            }
        );
    }

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(ro_priv_region.id)
        .expect("release ro_priv_region");
    host.unregister_source(ro_src_id)
        .expect("unregister ro_src_id");
    host.release_region(code_backing.id)
        .expect("release code_backing");
}

#[test]
fn kvm_x86_64_set_fp_state_sanitizes_invalid_upper_mxcsr_bits() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let backing = host.alloc_backing(PAGE).expect("alloc backing");
    // `paddq xmm0, xmm1; syscall`
    write_bytes(backing.base, 0, &[0x66, 0x0f, 0xd4, 0xc1, 0x0f, 0x05]);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    let mut fp_in = FpState::default_user();
    fp_in.mxcsr = 0xffff_ffff;
    fp_in.mxcsr_mask = 0xffff_ffff;
    fp_in.xmm_space[0] = [0x0000_0001_0000_0002, 0x0000_0003_0000_0004];
    fp_in.xmm_space[1] = [0x0000_0010_0000_0020, 0x0000_0030_0000_0040];

    // Must sanitize upper reserved MXCSR bits instead of failing or #GP'ing in XRSTOR.
    kvm.set_fp_state(vcpu, &fp_state_to_image(&kvm, &fp_in))
        .expect("set_fp_state with invalid upper MXCSR bits must sanitize");

    let mut out_before = vec![0u8; kvm.caps().fp_state.size as usize];
    kvm.get_fp_state(vcpu, &mut out_before)
        .expect("get_fp_state before run");
    let fp_before = fp_state_from_image(&out_before);
    assert_ne!(fp_before.mxcsr_mask, 0);
    assert_eq!(
        fp_before.mxcsr & !fp_before.mxcsr_mask,
        0,
        "reserved MXCSR bits outside hardware mxcsr_mask ({:#010x}) must be stripped (got {:#010x})",
        fp_before.mxcsr_mask,
        fp_before.mxcsr
    );
    assert_ne!(fp_before.mxcsr, 0xffff_ffff);
    assert_eq!(fp_before.xmm_space[0], fp_in.xmm_space[0]);

    let mut regs = X86_64::init_user_regs(code_va, code_va);
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("run SSE after mxcsr sanitize"),
        Exit::Syscall
    );

    let mut out_after = vec![0u8; kvm.caps().fp_state.size as usize];
    kvm.get_fp_state(vcpu, &mut out_after)
        .expect("get_fp_state after run");
    let fp_after = fp_state_from_image(&out_after);
    assert_eq!(
        fp_after.xmm_space[0],
        [0x0000_0011_0000_0022, 0x0000_0033_0000_0044]
    );
    assert_eq!(fp_after.mxcsr & !fp_after.mxcsr_mask, 0);

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_multi_space_isolation_recycling_and_concurrent_destroy_stress() {
    // Also exercise isolated `BackingRegistry` + `KvmPlatform::with_registry` + `registry()`.
    let registry = Arc::new(BackingRegistry::new());
    let kvm = match KvmPlatform::with_registry(Arc::clone(&registry)) {
        Ok(p) => Arc::new(p),
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping KVM test: /dev/kvm not available on this host");
            return;
        }
        Err(e) => panic!("unexpected KvmPlatform::with_registry error: {e:?}"),
    };
    assert!(Arc::ptr_eq(kvm.registry(), &registry));

    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let backing = host.alloc_backing(3 * PAGE).expect("alloc backing");

    // +0x00: `mov rax, [rdi]; syscall`
    write_bytes(backing.base, 0x00, &[0x48, 0x8b, 0x07, 0x0f, 0x05]);
    // +0x10: `jmp .` (infinite spin for concurrent destroy stress)
    write_bytes(backing.base, 0x10, &[0xeb, 0xfe]);
    write_u64(backing.base, PAGE, 0xaaaa_1111_2222_3333);
    write_u64(backing.base, 2 * PAGE, 0xbbbb_4444_5555_6666);

    let code_va = 0x0040_0000u64;
    let data_va = 0x0050_0000u64;

    // Part A: Multi-SpaceId isolation on the same vCPU and same guest VA.
    let space_a = kvm.new_address_space().expect("space_a");
    let space_b = kvm.new_address_space().expect("space_b");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("vcpu");

    for (space, data_off) in [(space_a, PAGE_SIZE), (space_b, 2 * PAGE_SIZE)] {
        kvm.map(
            space,
            GuestRange::new(code_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        kvm.map(
            space,
            GuestRange::new(data_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: data_off,
                len: PAGE_SIZE,
            }),
            Prot::READ,
        )
        .expect("map data");
    }

    for _ in 0..8 {
        let mut regs_a = X86_64::init_user_regs(code_va, code_va);
        regs_a.rdi = data_va;
        assert_eq!(
            kvm.run(vcpu, space_a, &mut regs_a).expect("run a"),
            Exit::Syscall
        );
        assert_eq!(regs_a.rax, 0xaaaa_1111_2222_3333);

        let mut regs_b = X86_64::init_user_regs(code_va, code_va);
        regs_b.rdi = data_va;
        assert_eq!(
            kvm.run(vcpu, space_b, &mut regs_b).expect("run b"),
            Exit::Syscall
        );
        assert_eq!(regs_b.rax, 0xbbbb_4444_5555_6666);
    }

    kvm.destroy_address_space(space_a).expect("destroy space_a");
    kvm.destroy_address_space(space_b).expect("destroy space_b");

    // Part B: Page-table recycling across 64 create/map/run/destroy iterations.
    for iter in 0..64u64 {
        let s = kvm.new_address_space().expect("recycle space");
        kvm.map(
            s,
            GuestRange::new(code_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map recycle code");
        let off = if iter % 2 == 0 {
            PAGE_SIZE
        } else {
            2 * PAGE_SIZE
        };
        kvm.map(
            s,
            GuestRange::new(data_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: off,
                len: PAGE_SIZE,
            }),
            Prot::READ,
        )
        .expect("map recycle data");

        let mut regs = X86_64::init_user_regs(code_va, code_va);
        regs.rdi = data_va;
        assert_eq!(
            kvm.run(vcpu, s, &mut regs).expect("run recycle"),
            Exit::Syscall
        );
        let expect = if iter % 2 == 0 {
            0xaaaa_1111_2222_3333
        } else {
            0xbbbb_4444_5555_6666
        };
        assert_eq!(regs.rax, expect);
        kvm.destroy_address_space(s).expect("destroy recycle space");
    }

    // Part C: Concurrent `destroy_address_space()` racing with active `run()`
    // followed immediately by recycling page tables into a fresh space.
    for _ in 0..8 {
        let s_victim = kvm.new_address_space().expect("victim space");
        kvm.map(
            s_victim,
            GuestRange::new(code_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map victim spin");

        let started = Arc::new(AtomicBool::new(false));
        let started_t = Arc::clone(&started);
        let kvm_t = Arc::clone(&kvm);
        let runner = std::thread::spawn(move || {
            let mut r = X86_64::init_user_regs(code_va + 0x10, code_va);
            started_t.store(true, Ordering::Release);
            kvm_t.run(vcpu, s_victim, &mut r)
        });

        while !started.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(5));

        kvm.destroy_address_space(s_victim)
            .expect("concurrent destroy_address_space");

        // Immediately allocate & use a new space (reuses recycled page-table pages!).
        let s_fresh = kvm.new_address_space().expect("fresh space after destroy");
        kvm.map(
            s_fresh,
            GuestRange::new(code_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map fresh code");
        kvm.map(
            s_fresh,
            GuestRange::new(data_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: PAGE_SIZE,
                len: PAGE_SIZE,
            }),
            Prot::READ,
        )
        .expect("map fresh data");

        let res = runner.join().expect("join victim runner");
        assert!(
            matches!(res, Err(PlatformError::InvalidArgument) | Ok(Exit::Kicked)),
            "expected InvalidArgument or Kicked after concurrent destroy_address_space, got {res:?}"
        );

        let mut regs = X86_64::init_user_regs(code_va, code_va);
        regs.rdi = data_va;
        assert_eq!(
            kvm.run(vcpu, s_fresh, &mut regs)
                .expect("run fresh space on recycled page tables"),
            Exit::Syscall
        );
        assert_eq!(regs.rax, 0xaaaa_1111_2222_3333);
        kvm.destroy_address_space(s_fresh).expect("destroy fresh");
    }

    // Part D: Concurrent `destroy_vcpu()` racing with active `run()` + immediate `new_vcpu()`
    // recycling its Slot-0 GDT/TSS/stack page.
    let s_spin = kvm.new_address_space().expect("spin space");
    kvm.map(
        s_spin,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map spin code");
    kvm.map(
        s_spin,
        GuestRange::new(data_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ,
    )
    .expect("map spin data");

    for _ in 0..8 {
        let v_victim = kvm.new_vcpu(&VcpuConfig::default()).expect("victim vcpu");
        let started = Arc::new(AtomicBool::new(false));
        let started_t = Arc::clone(&started);
        let kvm_t = Arc::clone(&kvm);
        let runner = std::thread::spawn(move || {
            let mut r = X86_64::init_user_regs(code_va + 0x10, code_va);
            started_t.store(true, Ordering::Release);
            kvm_t.run(v_victim, s_spin, &mut r)
        });

        while !started.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(5));

        kvm.destroy_vcpu(v_victim).expect("concurrent destroy_vcpu");
        let v_reused = kvm.new_vcpu(&VcpuConfig::default()).expect("reused vcpu");

        let res = runner.join().expect("join destroyed vcpu runner");
        assert!(
            matches!(res, Ok(Exit::Kicked) | Err(PlatformError::InvalidArgument)),
            "expected Kicked or InvalidArgument after concurrent destroy_vcpu, got {res:?}"
        );

        let mut regs = X86_64::init_user_regs(code_va, code_va);
        regs.rdi = data_va;
        assert_eq!(
            kvm.run(v_reused, s_spin, &mut regs)
                .expect("run reused vcpu"),
            Exit::Syscall
        );
        assert_eq!(regs.rax, 0xaaaa_1111_2222_3333);
        kvm.destroy_vcpu(v_reused).expect("destroy reused vcpu");
    }

    // Part E: Verify `BackingSlot` reclamation after `unmap` + `Host::release_region()`
    // (no dangling HVA alias and bounded memslot count).
    kvm.destroy_address_space(s_spin).expect("destroy spin");
    kvm.destroy_vcpu(vcpu).expect("destroy vcpu");
    host.release_region(backing.id).expect("release backing");

    // Mapping a fresh backing triggers reclamation of the unmapped, released slot.
    let backing2 = host.alloc_backing(PAGE).expect("alloc backing2");
    // `mov rax, 0x1337; syscall`
    write_bytes(
        backing2.base,
        0,
        &[0x48, 0xc7, 0xc0, 0x37, 0x13, 0x00, 0x00, 0x0f, 0x05],
    );
    let s_after = kvm.new_address_space().expect("space after release");
    kvm.map(
        s_after,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing2.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map backing2");
    assert_eq!(
        kvm.backing_memslot_count(),
        1,
        "released & unmapped backing slot must be reclaimed"
    );

    // Regression: calling `map()` with a destroyed/invalid `SpaceId` on a still-mapped
    // backing must NOT double-decrement `mapped_pages` or prematurely reclaim the live slot.
    for _ in 0..2 {
        assert_eq!(
            kvm.map(
                s_spin,
                GuestRange::new(code_va, PAGE_SIZE),
                MapSource::Extents(ExtentRun {
                    region: backing2.id,
                    offset: 0,
                    len: PAGE_SIZE,
                }),
                Prot::READ.union(Prot::EXEC),
            ),
            Err(PlatformError::InvalidArgument)
        );
    }
    host.release_region(backing2.id).expect("release backing2");
    let backing3 = host.alloc_backing(PAGE).expect("alloc backing3");
    let s_other = kvm.new_address_space().expect("space other");
    kvm.map(
        s_other,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing3.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map backing3");
    assert_eq!(
        kvm.backing_memslot_count(),
        2,
        "backing2 is still live in s_after and must not be reclaimed after failed invalid-space map"
    );
    let v_check = kvm
        .new_vcpu(&VcpuConfig {
            id: VcpuId(810),
            cpu_features: Default::default(),
        })
        .expect("v_check");
    let mut regs = X86_64::init_user_regs(code_va, code_va);
    assert_eq!(
        kvm.run(v_check, s_after, &mut regs)
            .expect("run live backing2 in s_after"),
        Exit::Syscall
    );
    assert_eq!(regs.rax, 0x1337);

    kvm.destroy_vcpu(v_check).expect("destroy v_check");
    kvm.destroy_address_space(s_after).expect("destroy s_after");
    kvm.destroy_address_space(s_other).expect("destroy s_other");
    host.release_region(backing3.id).expect("release backing3");
}

#[test]
fn kvm_x86_64_dirty_tracking_nonzero_extent_offset() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let data_reg = host.alloc_backing(16 * PAGE).expect("alloc 16-page data");

    // +0x00: warm-up read `[rdi]` -> syscall
    write_bytes(code_reg.base, 0x00, &[0x48, 0x8b, 0x07, 0x0f, 0x05]);
    // +0x10: write `[rdi]` (extent page 0 -> backing page 5),
    //        write `[rdi + 0x2000]` (extent page 2 -> backing page 7),
    //        write `[rdi + 0x3000]` (extent page 3 -> backing page 8),
    //        then syscall.
    let write_snippet: &[u8] = &[
        0x48, 0xc7, 0x07, 0x01, 0x00, 0x00, 0x00, // mov qword [rdi], 1
        0x48, 0xc7, 0x87, 0x00, 0x20, 0x00, 0x00, 0x02, 0x00, 0x00,
        0x00, // mov qword [rdi+0x2000], 2
        0x48, 0xc7, 0x87, 0x00, 0x30, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x00, // mov qword [rdi+0x3000], 3
        0x0f, 0x05, // syscall
    ];
    write_bytes(code_reg.base, 0x10, write_snippet);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let data_va = 0x0100_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    // Non-zero ExtentRun::offset = 5 pages into `data_reg`.
    kvm.map(
        space,
        GuestRange::new(data_va, 6 * PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: data_reg.id,
            offset: 5 * PAGE_SIZE,
            len: 6 * PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data with nonzero extent offset");

    // Warm-up read before enabling dirty tracking.
    let mut regs = X86_64::init_user_regs(code_va, data_va + 5 * PAGE_SIZE);
    regs.rdi = data_va;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("warmup"),
        Exit::Syscall
    );

    kvm.set_dirty_tracking(true)
        .expect("set_dirty_tracking(true)");

    regs.rip = code_va + 0x10;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("run writes"),
        Exit::Syscall
    );

    let dirty = kvm.take_dirty().expect("take_dirty");
    assert_eq!(
        dirty.ranges,
        vec![
            DirtyRange {
                region: data_reg.id,
                page_offset: 5,
                page_count: 1,
            },
            DirtyRange {
                region: data_reg.id,
                page_offset: 7,
                page_count: 2,
            },
        ],
        "DirtyRange.page_offset must reflect backing-relative page indices (5, 7..9)"
    );

    kvm.set_dirty_tracking(false)
        .expect("set_dirty_tracking(false)");
    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(data_reg.id).expect("release data_reg");
    host.release_region(code_reg.id).expect("release code_reg");
}

#[test]
fn kvm_x86_64_huge_2m_mapping_execution_protect_unmap_and_reclaim() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();

    // Register a small 4 KiB backing first so `MemSlots::alloc_gpa` must align
    // the subsequent 4 MiB backing up to a 2 MiB GPA boundary.
    let small_reg = host.alloc_backing(PAGE).expect("alloc 4 KiB backing");
    let huge_reg = host
        .alloc_backing(2 * HUGE_2M)
        .expect("alloc 4 MiB backing");

    // Place small guest helper stubs in `small_reg`:
    // +0x00: write `rsi` to `[rdi]`, then `syscall` (`48 89 37 0f 05`)
    write_bytes(small_reg.base, 0x00, &[0x48, 0x89, 0x37, 0x0f, 0x05]);
    // +0x10: read `r12 = [rdi]`, then `syscall` (`4c 8b 27 0f 05`)
    write_bytes(small_reg.base, 0x10, &[0x4c, 0x8b, 0x27, 0x0f, 0x05]);

    // Also place an executable stub inside the first 2 MiB huge page itself
    // (+0x00: `mov qword ptr [rdi], rsi; mov r12, [rdx]; syscall`).
    write_bytes(
        huge_reg.base,
        0x00,
        &[0x48, 0x89, 0x37, 0x4c, 0x8b, 0x22, 0x0f, 0x05],
    );
    write_u64(huge_reg.base, HUGE_2M + 0x10_1000, 0xdead_beef_cafe_2222);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let small_va = 0x0040_0000u64;
    let huge_va = 0x0200_0000u64; // 2 MiB aligned

    kvm.map(
        space,
        GuestRange::new(small_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: small_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map small code");
    kvm.map(
        space,
        GuestRange::new(huge_va, 2 * HUGE_2M_U64),
        MapSource::Extents(ExtentRun {
            region: huge_reg.id,
            offset: 0,
            len: 2 * HUGE_2M_U64,
        }),
        Prot::READ.union(Prot::WRITE).union(Prot::EXEC),
    )
    .expect("map 4 MiB huge backing");

    // 1. Verify 2 MiB leaf PDEs were installed directly (ZERO PT pages allocated for the 4 MiB range).
    let stats = kvm.page_table_stats(space).expect("page_table_stats");
    assert_eq!(
        stats,
        KvmPageTableStats {
            huge_pdes: 2,
            small_ptes: 1,
            // 1 PML4 + 1 PDPT + 1 PD + 1 PT (for `small_va` only) = 4
            pt_pages: 4,
        },
        "4 MiB aligned mapping must use 2 huge PDEs and zero extra PT pages"
    );

    // 2. Execute directly from the first 2 MiB huge page, writing into page 511 of huge page 0
    //    and reading from page 257 of huge page 1.
    let mut regs = X86_64::init_user_regs(huge_va, huge_va + HUGE_2M_U64 - 8);
    regs.rdi = huge_va + 0x1f_f000;
    regs.rsi = 0x1122_3344_5566_7788;
    regs.rdx = huge_va + HUGE_2M_U64 + 0x10_1000;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("exec inside huge page"),
        Exit::Syscall
    );
    assert_eq!(regs.r12, 0xdead_beef_cafe_2222);
    assert_eq!(read_u64(huge_reg.base, 0x1f_f000), 0x1122_3344_5566_7788);

    // 3. Full-2 MiB protect -> Prot::READ must update the single huge PDE in place (zero split).
    let second_huge_va = huge_va + HUGE_2M_U64;
    kvm.protect(
        space,
        GuestRange::new(second_huge_va, HUGE_2M_U64),
        Prot::READ,
    )
    .expect("protect second huge page RO");
    assert_eq!(
        kvm.page_table_stats(space).expect("stats after RO"),
        stats,
        "full-2 MiB protect must not split huge PDE"
    );

    // Write to RO huge page -> precise #PF(WRITE); read succeeds.
    regs.rip = small_va;
    regs.rdi = second_huge_va + 0x10_1000;
    regs.rsi = 0x9999;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("write to RO huge page"),
        Exit::Fault {
            addr: second_huge_va + 0x10_1000,
            access: Access::WRITE,
        }
    );
    regs.rip = small_va + 0x10;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("read from RO huge page"),
        Exit::Syscall
    );
    assert_eq!(regs.r12, 0xdead_beef_cafe_2222);

    // 4. Full-2 MiB protect -> Prot::NONE preserves huge PDE without splitting, faults on read,
    //    and restoring RW makes writes succeed again.
    kvm.protect(
        space,
        GuestRange::new(second_huge_va, HUGE_2M_U64),
        Prot::NONE,
    )
    .expect("protect second huge page NONE");
    assert_eq!(
        kvm.page_table_stats(space).expect("stats after NONE"),
        stats,
        "Prot::NONE huge PDE must remain tracked as huge_pde"
    );
    regs.rip = small_va + 0x10;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("read from NONE huge page"),
        Exit::Fault {
            addr: second_huge_va + 0x10_1000,
            access: Access::READ,
        }
    );

    kvm.protect(
        space,
        GuestRange::new(second_huge_va, HUGE_2M_U64),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("restore second huge page RW");
    regs.rip = small_va;
    regs.rsi = 0xfeed_face_0000_2222;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("write after RW restore"),
        Exit::Syscall
    );
    assert_eq!(
        read_u64(huge_reg.base, HUGE_2M + 0x10_1000),
        0xfeed_face_0000_2222
    );

    // 5. Full-2 MiB unmap clears the second huge PDE cleanly.
    kvm.unmap(space, GuestRange::new(second_huge_va, HUGE_2M_U64))
        .expect("unmap second huge page");
    assert_eq!(
        kvm.page_table_stats(space).expect("stats after unmap"),
        KvmPageTableStats {
            huge_pdes: 1,
            small_ptes: 1,
            pt_pages: 4,
        }
    );
    regs.rip = small_va + 0x10;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("read unmapped huge page"),
        Exit::Fault {
            addr: second_huge_va + 0x10_1000,
            access: Access::READ,
        }
    );

    // 6. Leave the first 2 MiB huge page as `Prot::NONE`, release the backing in `LinuxHost`,
    //    and destroy `space`: `free_user_page_tables` must account all 512 mapped_pages of the
    //    `Prot::NONE` huge PDE so the backing memslot is reclaimed immediately.
    kvm.protect(space, GuestRange::new(huge_va, HUGE_2M_U64), Prot::NONE)
        .expect("protect first huge page NONE");
    let slots_before = kvm.backing_memslot_count();
    host.release_region(huge_reg.id).expect("release huge_reg");
    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    assert!(
        kvm.backing_memslot_count() < slots_before,
        "Prot::NONE 2 MiB huge PDE must drop all 512 mapped_pages on destroy_address_space"
    );

    host.release_region(small_reg.id)
        .expect("release small_reg");
}

#[test]
fn kvm_x86_64_huge_2m_transparent_split_on_sub_2m_protect_unmap_remap_and_promote() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let huge_reg = host.alloc_backing(3 * HUGE_2M).expect("alloc 6 MiB huge");
    let patch_reg = host.alloc_backing(PAGE).expect("alloc 4 KiB override");

    // +0x00: write `rsi` to `[rdi]`, then `syscall`
    write_bytes(code_reg.base, 0x00, &[0x48, 0x89, 0x37, 0x0f, 0x05]);
    // +0x10: read `r12 = [rdi]`, then `syscall`
    write_bytes(code_reg.base, 0x10, &[0x4c, 0x8b, 0x27, 0x0f, 0x05]);

    // Distinct sentinels in the third huge page (pages 4, 5, 6) and in `patch_reg`.
    write_u64(huge_reg.base, 2 * HUGE_2M + 4 * PAGE, 0x4444_0000);
    write_u64(huge_reg.base, 2 * HUGE_2M + 5 * PAGE, 0x5555_0000);
    write_u64(huge_reg.base, 2 * HUGE_2M + 6 * PAGE, 0x6666_0000);
    write_u64(patch_reg.base, 0, 0xaaaa_bbbb_cccc_dddd);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let base_va = 0x0200_0000u64;
    let va0 = base_va;
    let va1 = base_va + HUGE_2M_U64;
    let va2 = base_va + 2 * HUGE_2M_U64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(base_va, 3 * HUGE_2M_U64),
        MapSource::Extents(ExtentRun {
            region: huge_reg.id,
            offset: 0,
            len: 3 * HUGE_2M_U64,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map 6 MiB huge");

    assert_eq!(
        kvm.page_table_stats(space).expect("initial stats"),
        KvmPageTableStats {
            huge_pdes: 3,
            small_ptes: 1,
            pt_pages: 4,
        }
    );

    let mut regs = X86_64::init_user_regs(code_va, base_va + PAGE_SIZE);

    // 1. Sub-2 MiB protect of page 10 inside `va0` -> transparent split into 512 4 KiB PTEs.
    kvm.protect(
        space,
        GuestRange::new(va0 + 10 * PAGE_SIZE, PAGE_SIZE),
        Prot::READ,
    )
    .expect("sub-2M protect");
    assert_eq!(
        kvm.page_table_stats(space)
            .expect("stats after split protect"),
        KvmPageTableStats {
            huge_pdes: 2,
            small_ptes: 1 + 512,
            pt_pages: 5,
        }
    );

    // Page 10 faults on write; neighbors (0, 9, 11, 511) remain writable.
    regs.rip = code_va;
    regs.rdi = va0 + 10 * PAGE_SIZE;
    regs.rsi = 0x1010;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("write page 10"),
        Exit::Fault {
            addr: va0 + 10 * PAGE_SIZE,
            access: Access::WRITE,
        }
    );
    for page_idx in [0u64, 9, 11, 511] {
        regs.rip = code_va;
        regs.rdi = va0 + page_idx * PAGE_SIZE;
        regs.rsi = 0x1000 + page_idx;
        assert_eq!(
            kvm.run(vcpu, space, &mut regs).expect("write neighbor"),
            Exit::Syscall
        );
        assert_eq!(
            read_u64(huge_reg.base, (page_idx as usize) * PAGE),
            0x1000 + page_idx
        );
    }

    // 2. Sub-2 MiB unmap of page 20 inside `va1` -> transparent split + 1 cleared PTE.
    kvm.unmap(space, GuestRange::new(va1 + 20 * PAGE_SIZE, PAGE_SIZE))
        .expect("sub-2M unmap");
    assert_eq!(
        kvm.page_table_stats(space)
            .expect("stats after split unmap"),
        KvmPageTableStats {
            huge_pdes: 1,
            small_ptes: 1 + 512 + 511,
            pt_pages: 6,
        }
    );
    regs.rip = code_va + 0x10;
    regs.rdi = va1 + 20 * PAGE_SIZE;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("read unmapped page 20"),
        Exit::Fault {
            addr: va1 + 20 * PAGE_SIZE,
            access: Access::READ,
        }
    );
    for page_idx in [0u64, 19, 21, 511] {
        regs.rip = code_va;
        regs.rdi = va1 + page_idx * PAGE_SIZE;
        regs.rsi = 0x2000 + page_idx;
        assert_eq!(
            kvm.run(vcpu, space, &mut regs).expect("write va1 neighbor"),
            Exit::Syscall
        );
        assert_eq!(
            read_u64(huge_reg.base, HUGE_2M + (page_idx as usize) * PAGE),
            0x2000 + page_idx
        );
    }

    // 3. Sub-2 MiB map overriding page 5 inside `va2` -> transparent split + new backing at page 5.
    kvm.map(
        space,
        GuestRange::new(va2 + 5 * PAGE_SIZE, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: patch_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ,
    )
    .expect("sub-2M map override");
    assert_eq!(
        kvm.page_table_stats(space).expect("stats after split map"),
        KvmPageTableStats {
            huge_pdes: 0,
            small_ptes: 1 + 512 + 511 + 512,
            pt_pages: 7,
        }
    );
    for (page_idx, expected) in [
        (4u64, 0x4444_0000u64),
        (5, 0xaaaa_bbbb_cccc_dddd),
        (6, 0x6666_0000),
    ] {
        regs.rip = code_va + 0x10;
        regs.rdi = va2 + page_idx * PAGE_SIZE;
        assert_eq!(
            kvm.run(vcpu, space, &mut regs).expect("read va2"),
            Exit::Syscall
        );
        assert_eq!(regs.r12, expected);
    }

    // 4. Promote split 4 KiB region `va0` back to a 2 MiB huge PDE: old PT page must be retired.
    kvm.map(
        space,
        GuestRange::new(va0, HUGE_2M_U64),
        MapSource::Extents(ExtentRun {
            region: huge_reg.id,
            offset: 0,
            len: HUGE_2M_U64,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("promote va0 back to huge PDE");
    assert_eq!(
        kvm.page_table_stats(space).expect("stats after promote"),
        KvmPageTableStats {
            huge_pdes: 1,
            small_ptes: 1 + 511 + 512,
            pt_pages: 6,
        }
    );
    // Page 10 is writable again after promotion.
    regs.rip = code_va;
    regs.rdi = va0 + 10 * PAGE_SIZE;
    regs.rsi = 0x7777;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("write promoted page 10"),
        Exit::Syscall
    );
    assert_eq!(read_u64(huge_reg.base, 10 * PAGE), 0x7777);

    // 5. Full-2 MiB unmap of split 4 KiB region `va1` retires its PT page cleanly.
    kvm.unmap(space, GuestRange::new(va1, HUGE_2M_U64))
        .expect("full 2 MiB unmap of split va1");
    assert_eq!(
        kvm.page_table_stats(space).expect("stats after bulk unmap"),
        KvmPageTableStats {
            huge_pdes: 1,
            small_ptes: 1 + 512,
            pt_pages: 5,
        }
    );

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(patch_reg.id).expect("release patch");
    host.release_region(huge_reg.id).expect("release huge");
    host.release_region(code_reg.id).expect("release code");
}

#[test]
fn kvm_x86_64_huge_2m_dirty_tracking_and_readonly_private_file_invariant() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let huge_reg = host.alloc_backing(HUGE_2M).expect("alloc 2 MiB huge");

    // +0x00: read `r12 = [rdi]`, then `syscall`
    write_bytes(code_reg.base, 0x00, &[0x4c, 0x8b, 0x27, 0x0f, 0x05]);
    // +0x10: write 1 to `[rdi + 0x10_1000]` (page 257) and 2 to `[rdi + 0x1f_f000]` (page 511),
    //        then `syscall`.
    let write_two: &[u8] = &[
        0x48, 0xc7, 0x87, 0x00, 0x10, 0x10, 0x00, 0x01, 0x00, 0x00,
        0x00, // mov qword [rdi+0x101000], 1
        0x48, 0xc7, 0x87, 0x00, 0xf0, 0x1f, 0x00, 0x02, 0x00, 0x00,
        0x00, // mov qword [rdi+0x1ff000], 2
        0x0f, 0x05, // syscall
    ];
    write_bytes(code_reg.base, 0x10, write_two);

    // Create a 2 MiB read-only file backing for testing the RO invariant on huge PDEs.
    let tmp = TempDir::new("huge-ro");
    let file_path = tmp.0.join("ro_2m.bin");
    {
        let mut f = File::create(&file_path).expect("create ro file");
        let mut data = vec![0u8; HUGE_2M];
        data[0..8].copy_from_slice(&0x1234_5678_9abc_def0u64.to_le_bytes());
        data[0x1f_f000..0x1f_f008].copy_from_slice(&0x0fed_cba9_8765_4321u64.to_le_bytes());
        f.write_all(&data).expect("write ro 2 MiB file");
    }
    let ro_source = host
        .register_readonly_file(File::open(&file_path).expect("open ro file"))
        .expect("register ro source");
    let ro_reg = host
        .map_readonly_private(ro_source, 0, HUGE_2M)
        .expect("map_readonly_private 2 MiB");

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let rw_huge_va = 0x0200_0000u64;
    let ro_huge_va = 0x0220_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(rw_huge_va, HUGE_2M_U64),
        MapSource::Extents(ExtentRun {
            region: huge_reg.id,
            offset: 0,
            len: HUGE_2M_U64,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map rw huge");
    kvm.map(
        space,
        GuestRange::new(ro_huge_va, HUGE_2M_U64),
        MapSource::Extents(ExtentRun {
            region: ro_reg.id,
            offset: 0,
            len: HUGE_2M_U64,
        }),
        Prot::READ,
    )
    .expect("map ro huge");

    assert_eq!(
        kvm.page_table_stats(space).expect("stats"),
        KvmPageTableStats {
            huge_pdes: 2,
            small_ptes: 1,
            pt_pages: 4,
        }
    );

    // 1. Verify guest reads from the 2 MiB read-only PrivateFile huge PDE.
    let mut regs = X86_64::init_user_regs(code_va, rw_huge_va + PAGE_SIZE);
    regs.rdi = ro_huge_va + 0x1f_f000;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("read ro huge tail"),
        Exit::Syscall
    );
    assert_eq!(regs.r12, 0x0fed_cba9_8765_4321);

    // 2. Reject writable protect on RO huge PDE (both full-2 MiB and sub-2 MiB, and after Prot::NONE).
    assert_eq!(
        kvm.protect(
            space,
            GuestRange::new(ro_huge_va, HUGE_2M_U64),
            Prot::READ.union(Prot::WRITE)
        ),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        kvm.protect(
            space,
            GuestRange::new(ro_huge_va + PAGE_SIZE, PAGE_SIZE),
            Prot::READ.union(Prot::WRITE)
        ),
        Err(PlatformError::InvalidArgument)
    );
    kvm.protect(space, GuestRange::new(ro_huge_va, HUGE_2M_U64), Prot::NONE)
        .expect("protect ro huge NONE");
    assert_eq!(
        kvm.protect(
            space,
            GuestRange::new(ro_huge_va, HUGE_2M_U64),
            Prot::READ.union(Prot::WRITE)
        ),
        Err(PlatformError::InvalidArgument),
        "PTE_SW_BACKING_WRITABLE == 0 must survive Prot::NONE on a 2 MiB huge PDE"
    );
    // Still unsplit after rejected write attempts!
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 2);

    // 3. KVM_GET_DIRTY_LOG tracks exact 4 KiB dirty pages beneath a 2 MiB guest leaf PDE.
    regs.rip = code_va;
    regs.rdi = rw_huge_va;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("warmup read"),
        Exit::Syscall
    );
    kvm.set_dirty_tracking(true)
        .expect("set_dirty_tracking(true)");
    regs.rip = code_va + 0x10;
    regs.rdi = rw_huge_va;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("write two pages in huge PDE"),
        Exit::Syscall
    );

    let dirty = kvm.take_dirty().expect("take_dirty");
    assert_eq!(
        dirty.ranges,
        vec![
            DirtyRange {
                region: huge_reg.id,
                page_offset: 257,
                page_count: 1,
            },
            DirtyRange {
                region: huge_reg.id,
                page_offset: 511,
                page_count: 1,
            },
        ],
        "KVM_GET_DIRTY_LOG must report exact 4 KiB dirty pages inside a 2 MiB guest PDE"
    );

    kvm.set_dirty_tracking(false)
        .expect("set_dirty_tracking(false)");
    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(ro_reg.id).expect("release ro_reg");
    host.unregister_source(ro_source)
        .expect("unregister ro_source");
    host.release_region(huge_reg.id).expect("release huge_reg");
    host.release_region(code_reg.id).expect("release code_reg");
}

#[test]
fn kvm_x86_64_huge_2m_edge_cases_prot_none_split_ro_split_and_mixed_alignment() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    // 6 MiB backing to exercise mixed unaligned lead + aligned 2 MiB middle + trailing 4 KiB
    // AND unaligned `run.offset` fallback.
    let big_reg = host.alloc_backing(3 * HUGE_2M).expect("alloc 6 MiB");

    // +0x00: write `rsi` to `[rdi]`, then `syscall`
    write_bytes(code_reg.base, 0x00, &[0x48, 0x89, 0x37, 0x0f, 0x05]);
    // +0x10: read `r12 = [rdi]`, then `syscall`
    write_bytes(code_reg.base, 0x10, &[0x4c, 0x8b, 0x27, 0x0f, 0x05]);

    write_u64(big_reg.base, 0, 0x1111_aaaa);
    write_u64(big_reg.base, 10 * PAGE, 0x2222_bbbb);
    write_u64(big_reg.base, 20 * PAGE, 0x3333_cccc);

    // 2 MiB read-only PrivateFile backing for RO-split invariant test.
    let tmp = TempDir::new("huge-ro-split");
    let ro_path = tmp.0.join("ro_split.bin");
    {
        let mut f = File::create(&ro_path).expect("create ro file");
        let mut data = vec![0u8; HUGE_2M];
        data[0..8].copy_from_slice(&0x5555_6666_7777_8888u64.to_le_bytes());
        f.write_all(&data).expect("write ro 2 MiB");
    }
    let ro_src = host
        .register_readonly_file(File::open(&ro_path).expect("open ro file"))
        .expect("register ro source");
    let ro_reg = host
        .map_readonly_private(ro_src, 0, HUGE_2M)
        .expect("map_readonly_private");

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    let mut regs = X86_64::init_user_regs(code_va, 0x0200_1000);

    // 1. Sub-2 MiB split of a `Prot::NONE` 2 MiB huge PDE:
    //    Map 2 MiB RW -> protect full 2 MiB to NONE -> sub-2M protect page 10 to READ ->
    //    sub-2M unmap page 20. Sibling pages must remain NONE (fault on read), page 10
    //    readable, and destroy_address_space must reclaim all remaining mapped pages cleanly.
    let none_va = 0x0200_0000u64;
    kvm.map(
        space,
        GuestRange::new(none_va, HUGE_2M_U64),
        MapSource::Extents(ExtentRun {
            region: big_reg.id,
            offset: 0,
            len: HUGE_2M_U64,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map none_va");
    kvm.protect(space, GuestRange::new(none_va, HUGE_2M_U64), Prot::NONE)
        .expect("protect none_va NONE");
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 1);

    kvm.protect(
        space,
        GuestRange::new(none_va + 10 * PAGE_SIZE, PAGE_SIZE),
        Prot::READ,
    )
    .expect("split Prot::NONE huge PDE via sub-2M protect");
    assert_eq!(
        kvm.page_table_stats(space).expect("stats after NONE split"),
        KvmPageTableStats {
            huge_pdes: 0,
            small_ptes: 1 + 512,
            pt_pages: 5,
        }
    );
    // Page 10 is readable; sibling page 0 remains Prot::NONE.
    regs.rip = code_va + 0x10;
    regs.rdi = none_va + 10 * PAGE_SIZE;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("read page 10"),
        Exit::Syscall
    );
    assert_eq!(regs.r12, 0x2222_bbbb);
    regs.rip = code_va + 0x10;
    regs.rdi = none_va;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("read NONE sibling 0"),
        Exit::Fault {
            addr: none_va,
            access: Access::READ,
        }
    );
    // Sub-2M unmap on another page inside the split Prot::NONE region drops count to 511.
    kvm.unmap(space, GuestRange::new(none_va + 20 * PAGE_SIZE, PAGE_SIZE))
        .expect("unmap page 20");
    assert_eq!(
        kvm.page_table_stats(space).expect("stats").small_ptes,
        1 + 511
    );
    // Also test direct sub-2M `unmap` of a `Prot::NONE` huge PDE without prior protect split.
    kvm.map(
        space,
        GuestRange::new(none_va, HUGE_2M_U64),
        MapSource::Extents(ExtentRun {
            region: big_reg.id,
            offset: 0,
            len: HUGE_2M_U64,
        }),
        Prot::NONE,
    )
    .expect("remap none_va NONE huge");
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 1);
    kvm.unmap(space, GuestRange::new(none_va + 5 * PAGE_SIZE, PAGE_SIZE))
        .expect("split Prot::NONE huge PDE via sub-2M unmap");
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 0);
    assert_eq!(
        kvm.page_table_stats(space).expect("stats").small_ptes,
        1 + 511
    );

    // 2. Read-only PrivateFile 2 MiB huge PDE: `PTE_SW_BACKING_WRITABLE == 0` must survive
    //    sub-2M split (both on the Prot::NONE target page and on untouched sibling pages).
    let ro_va = 0x0220_0000u64;
    kvm.map(
        space,
        GuestRange::new(ro_va, HUGE_2M_U64),
        MapSource::Extents(ExtentRun {
            region: ro_reg.id,
            offset: 0,
            len: HUGE_2M_U64,
        }),
        Prot::READ,
    )
    .expect("map ro huge");
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 1);
    kvm.protect(
        space,
        GuestRange::new(ro_va + 7 * PAGE_SIZE, PAGE_SIZE),
        Prot::NONE,
    )
    .expect("split RO huge via sub-2M NONE");
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 0);
    assert_eq!(
        kvm.protect(
            space,
            GuestRange::new(ro_va + 7 * PAGE_SIZE, PAGE_SIZE),
            Prot::READ.union(Prot::WRITE),
        ),
        Err(PlatformError::InvalidArgument),
        "split Prot::NONE page from RO huge PDE must reject Prot::WRITE"
    );
    assert_eq!(
        kvm.protect(
            space,
            GuestRange::new(ro_va, PAGE_SIZE),
            Prot::READ.union(Prot::WRITE),
        ),
        Err(PlatformError::InvalidArgument),
        "untouched sibling page from split RO huge PDE must reject Prot::WRITE"
    );

    // 3. Single `map()` spanning unaligned leading 4 KiB + aligned middle 2 MiB huge PDE +
    //    trailing 4 KiB: middle 2 MiB must install a huge PDE while lead & trail use 4 KiB PTEs.
    let mixed_space = kvm.new_address_space().expect("mixed_space");
    let mixed_va = 0x0400_0000u64 - PAGE_SIZE; // 1 page before 2 MiB boundary
    let mixed_len = PAGE_SIZE + HUGE_2M_U64 + PAGE_SIZE;
    let mixed_off = HUGE_2M_U64 - PAGE_SIZE; // aligns GPA at `mixed_va + PAGE_SIZE` to 2 MiB!
    kvm.map(
        mixed_space,
        GuestRange::new(mixed_va, mixed_len),
        MapSource::Extents(ExtentRun {
            region: big_reg.id,
            offset: mixed_off,
            len: mixed_len,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map mixed lead + huge + trail");
    assert_eq!(
        kvm.page_table_stats(mixed_space).expect("mixed stats"),
        KvmPageTableStats {
            huge_pdes: 1,
            small_ptes: 2,
            // 1 PML4 + 1 PDPT + 1 PD + 2 PTs (lead & trail slots) = 5
            pt_pages: 5,
        }
    );

    // 4. 2 MiB-aligned VA with unaligned `run.offset` (+4 KiB) must fall back to 4 KiB PTEs.
    let unaligned_off_space = kvm.new_address_space().expect("unaligned_off_space");
    kvm.map(
        unaligned_off_space,
        GuestRange::new(0x0400_0000, HUGE_2M_U64),
        MapSource::Extents(ExtentRun {
            region: big_reg.id,
            offset: PAGE_SIZE,
            len: HUGE_2M_U64,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map unaligned offset");
    assert_eq!(
        kvm.page_table_stats(unaligned_off_space)
            .expect("unaligned offset stats"),
        KvmPageTableStats {
            huge_pdes: 0,
            small_ptes: 512,
            pt_pages: 4,
        }
    );

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(unaligned_off_space)
        .expect("destroy unaligned_off_space");
    kvm.destroy_address_space(mixed_space)
        .expect("destroy mixed_space");
    let slots_before = kvm.backing_memslot_count();
    host.release_region(ro_reg.id).expect("release ro_reg");
    host.unregister_source(ro_src).expect("unregister ro_src");
    host.release_region(big_reg.id).expect("release big_reg");
    kvm.destroy_address_space(space).expect("destroy space");
    assert!(
        kvm.backing_memslot_count() < slots_before,
        "split Prot::NONE / RO huge PDEs must reclaim backing slots cleanly"
    );
    host.release_region(code_reg.id).expect("release code_reg");
}

#[test]
fn kvm_x86_64_huge_2m_concurrent_vcpu_live_split_and_promote_stress() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let kvm = Arc::new(kvm);
    let host = LinuxHost::new();
    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let huge_reg = host.alloc_backing(HUGE_2M).expect("alloc 2 MiB");

    // Guest loop touching untouched sibling pages (page 0 and page 511) inside a 2 MiB
    // huge page while another host thread concurrently splits (`protect` / `unmap` on
    // page 100) and promotes (`map` 2 MiB) the exact same 2 MiB PDE:
    //   .loop:
    //     mov rax, [rdi]             ; 48 8b 07       (page 0)
    //     mov rbx, [rdi + 0x1ff000]  ; 48 8b 9f 00 f0 1f 00 (page 511)
    //     add r12, 1                 ; 49 83 c4 01
    //     mov [rdi + 8], r12         ; 4c 89 67 08    (host-visible progress)
    //     jmp .loop                  ; eb ec          (rel8 = -20)
    let spin_code: &[u8] = &[
        0x48, 0x8b, 0x07, // mov rax, [rdi]
        0x48, 0x8b, 0x9f, 0x00, 0xf0, 0x1f, 0x00, // mov rbx, [rdi+0x1ff000]
        0x49, 0x83, 0xc4, 0x01, // add r12, 1
        0x4c, 0x89, 0x67, 0x08, // mov [rdi+8], r12
        0xeb, 0xec, // jmp -20 (back to offset 0)
    ];
    write_bytes(code_reg.base, 0, spin_code);
    write_u64(huge_reg.base, 0, 0x1234_5678_0000_0001);
    write_u64(huge_reg.base, 0x1f_f000, 0x1234_5678_0000_0511);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let huge_va = 0x0200_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    let huge_src = MapSource::Extents(ExtentRun {
        region: huge_reg.id,
        offset: 0,
        len: HUGE_2M_U64,
    });
    kvm.map(
        space,
        GuestRange::new(huge_va, HUGE_2M_U64),
        huge_src,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map huge");

    let running = Arc::new(AtomicBool::new(false));
    let kvm_vcpu = Arc::clone(&kvm);
    let running_vcpu = Arc::clone(&running);

    let vcpu_thread = std::thread::spawn(move || {
        let mut regs = X86_64::init_user_regs(code_va, huge_va + PAGE_SIZE);
        regs.rdi = huge_va;
        regs.r12 = 0;
        running_vcpu.store(true, Ordering::Release);
        let exit = kvm_vcpu.run(vcpu, space, &mut regs).expect("vcpu run");
        (exit, regs)
    });

    while !running.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while read_u64(huge_reg.base, 8) == 0 {
        assert!(Instant::now() < deadline, "vCPU never ran the guest loop");
        std::thread::yield_now();
    }

    // Repeatedly split (2M -> 4K via sub-2M protect & unmap on page 100) and promote
    // (4K -> 2M via full-2M map) while the vCPU actively reads pages 0 and 511!
    // `SpaceQuiesceGuard` guarantees zero TLB multihit and zero spurious `#PF` on sibling pages.
    for iter in 0..25u32 {
        if iter % 2 == 0 {
            kvm.protect(
                space,
                GuestRange::new(huge_va + 100 * PAGE_SIZE, PAGE_SIZE),
                Prot::READ,
            )
            .expect("live sub-2M protect split");
        } else {
            kvm.unmap(space, GuestRange::new(huge_va + 100 * PAGE_SIZE, PAGE_SIZE))
                .expect("live sub-2M unmap split");
        }
        assert_eq!(
            kvm.page_table_stats(space).expect("split stats").huge_pdes,
            0
        );

        kvm.map(
            space,
            GuestRange::new(huge_va, HUGE_2M_U64),
            huge_src,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("live 4K -> 2M promote");
        assert_eq!(
            kvm.page_table_stats(space)
                .expect("promote stats")
                .huge_pdes,
            1
        );
    }

    kvm.kick(vcpu).expect("kick vcpu");
    let (exit, regs) = vcpu_thread.join().expect("join vcpu thread");
    assert_eq!(
        exit,
        Exit::Kicked,
        "concurrent live 2 MiB <-> 4 KiB transitions must never cause spurious faults"
    );
    assert!(
        regs.r12 > 0,
        "vCPU must have executed guest loop iterations"
    );
    assert_eq!(regs.rax, 0x1234_5678_0000_0001);
    assert_eq!(regs.rbx, 0x1234_5678_0000_0511);

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(huge_reg.id).expect("release huge");
    host.release_region(code_reg.id).expect("release code");
}

/// Fallback-path injection coverage: exercises `KvmPlatform` with
/// `KVM_CAP_SYNC_REGS` forced disabled (`has_sync_regs == false`) so every
/// vCPU entry/exit takes the `KVM_SET_REGS` / `KVM_GET_REGS` / `KVM_SET_SREGS`
/// ioctl fallback path across syscalls (including back-to-back `use_sysret_fast_path`
/// / `need_sregs_sync == false`), `#PF` (READ/WRITE/EXEC), `fs_base`/`gs_base`
/// TLS updates, multi-space `CR3` switching, in-flight `kick()`, FP state round-trip,
/// and concurrent 2 MiB `PDE_PS` live split/promote quiescing.
#[test]
fn kvm_x86_64_no_sync_regs_ioctl_fallback_full_lifecycle() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let kvm = match KvmPlatform::with_registry_without_sync_regs(Arc::clone(&registry)) {
        Ok(k) => Arc::new(k),
        Err(PlatformError::Unsupported) => {
            eprintln!(
                "skipping kvm_x86_64_no_sync_regs_ioctl_fallback_full_lifecycle: /dev/kvm unavailable"
            );
            return;
        }
        Err(e) => panic!("unexpected KvmPlatform::with_registry_without_sync_regs error: {e:?}"),
    };
    assert!(
        !kvm.has_sync_regs(),
        "injected KVM instance MUST disable KVM_CAP_SYNC_REGS"
    );

    const PAGE_USIZE: usize = PAGE_SIZE as usize;
    let code_reg = host.alloc_backing(2 * PAGE_USIZE).expect("alloc code");
    let data_reg = host.alloc_backing(2 * PAGE_USIZE).expect("alloc data");
    let huge_reg = host.alloc_backing(HUGE_2M).expect("alloc 2M huge");
    write_u64(data_reg.base, 0x18, 0xdead_beef_cafe_babe);
    write_u64(data_reg.base, PAGE_USIZE + 0x18, 0x1122_3344_5566_7788);
    write_u64(huge_reg.base, 0, 0xfeed_face_0000_0001);
    write_u64(huge_reg.base, 511 * PAGE_USIZE, 0xfeed_face_0000_0511);

    // Block 0 (+0x00):
    //   1. read fs:[0x18] -> rbx
    //   2. store [rdi] = rbx (#PF(WRITE) on unmapped or RO fault_va)
    //   3. SYS_getpid (39) -> Exit::Syscall #1 (arms `exec.at_sysret_stub = true`)
    //   4. add rax, 1; mov r10, rax; SYS_gettid (186) -> Exit::Syscall #2 via
    //      `need_sregs_sync == false && use_sysret_fast_path` under `!has_sync_regs`
    //   5. mov rax, [rsi] (#PF(READ) on unmapped read_fault_va)
    #[rustfmt::skip]
    let block0: &[u8] = &[
        0x64, 0x48, 0x8b, 0x1c, 0x25, 0x18, 0x00, 0x00, 0x00, // mov rbx, fs:[0x18]
        0x48, 0x89, 0x1f,                                     // mov [rdi], rbx
        0xb8, 0x27, 0x00, 0x00, 0x00,                         // mov eax, 39 (SYS_getpid)
        0x0f, 0x05,                                           // syscall
        0x48, 0x83, 0xc0, 0x01,                               // add rax, 1
        0x49, 0x89, 0xc2,                                     // mov r10, rax
        0xb8, 0xba, 0x00, 0x00, 0x00,                         // mov eax, 186 (SYS_gettid)
        0x0f, 0x05,                                           // syscall
        0x48, 0x8b, 0x06,                                     // mov rax, [rsi]
    ];
    // Block 1 (+0x40): tight loop reading huge page ends, incrementing r12, and publishing
    // r12 to `[rcx]` (a host-visible readiness counter outside `huge_va`) for deterministic
    // live split/promote + kick synchronization.
    #[rustfmt::skip]
    let block1: &[u8] = &[
        0x48, 0x8b, 0x06,                   // mov rax, [rsi]
        0x48, 0x8b, 0x1a,                   // mov rbx, [rdx]
        0x49, 0xff, 0xc4,                   // inc r12
        0x4c, 0x89, 0x21,                   // mov [rcx], r12
        0xeb, 0xf2,                         // jmp -14
    ];
    write_bytes(code_reg.base, 0x00, block0);
    write_bytes(code_reg.base, 0x40, block1);

    let space_a = kvm.new_address_space().expect("space_a");
    let space_b = kvm.new_address_space().expect("space_b");
    let vcpu = kvm
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let code_va = 0x0040_0000u64;
    let tls_va = 0x0042_0000u64;
    let fault_va = 0x0044_0000u64;
    let read_fault_va = 0x0046_0000u64;
    let huge_va = 0x0060_0000u64; // 2 MiB-aligned

    for (sp, tls_off) in [(space_a, 0u64), (space_b, PAGE_SIZE)] {
        kvm.map(
            sp,
            GuestRange::new(code_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: code_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        kvm.map(
            sp,
            GuestRange::new(tls_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: data_reg.id,
                offset: tls_off,
                len: PAGE_SIZE,
            }),
            Prot::READ,
        )
        .expect("map tls");
    }

    // 1. Space A: fs_base = tls_va -> #PF(WRITE) on unmapped fault_va -> demand-map ->
    //    Syscall #1 (SYS_getpid) -> back-to-back resume on same space (`need_sregs_sync == false`
    //    `use_sysret_fast_path` under `!has_sync_regs`) -> Syscall #2 (SYS_gettid) ->
    //    #PF(READ) on unmapped read_fault_va -> #PF(EXEC) on RW non-exec fault_va.
    let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
    regs.fs_base = tls_va;
    regs.rdi = fault_va;
    regs.rsi = read_fault_va;
    assert_eq!(
        kvm.run(vcpu, space_a, &mut regs).expect("run write fault"),
        Exit::Fault {
            addr: fault_va,
            access: Access::WRITE,
        }
    );
    assert_eq!(regs.rbx, 0xdead_beef_cafe_babe);
    assert_eq!(regs.rip, code_va + 9);

    kvm.map(
        space_a,
        GuestRange::new(fault_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("demand-map fault_va");
    assert_eq!(
        kvm.run(vcpu, space_a, &mut regs).expect("run syscall #1"),
        Exit::Syscall
    );
    assert_eq!(regs.orig_rax, 39);
    assert_eq!(read_u64(code_reg.base, PAGE_USIZE), 0xdead_beef_cafe_babe);

    // Resume `space_a` directly with `rax = 42` so `!has_sync_regs` takes the
    // `need_sregs_sync == false && use_sysret_fast_path` (`ioctl_set_regs` only) branch.
    regs.rax = 42;
    assert_eq!(
        kvm.run(vcpu, space_a, &mut regs).expect("run syscall #2"),
        Exit::Syscall
    );
    assert_eq!(regs.orig_rax, 186);
    assert_eq!(
        regs.r10, 43,
        "sysret fast path under !has_sync_regs must deliver updated rax=42"
    );

    // Resume past SYS_gettid to hit `#PF(READ)` on unmapped `read_fault_va`.
    regs.rax = 0;
    assert_eq!(
        kvm.run(vcpu, space_a, &mut regs).expect("run read fault"),
        Exit::Fault {
            addr: read_fault_va,
            access: Access::READ,
        }
    );

    // Jump to `fault_va` (mapped READ | WRITE, no EXEC) to verify `#PF(EXEC)` under `!has_sync_regs`.
    regs.rip = fault_va;
    assert_eq!(
        kvm.run(vcpu, space_a, &mut regs).expect("run exec fault"),
        Exit::Fault {
            addr: fault_va,
            access: Access::EXEC,
        }
    );

    // 2. Space B: CR3 switch + gs_base update + protect RO -> #PF(WRITE) on space_b.
    kvm.map(
        space_b,
        GuestRange::new(fault_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ,
    )
    .expect("map RO fault_va in space_b");
    let mut regs_b = X86_64::init_user_regs(code_va, 0x0041_0000);
    regs_b.fs_base = tls_va;
    regs_b.gs_base = tls_va + 0x10;
    regs_b.rdi = fault_va;
    assert_eq!(
        kvm.run(vcpu, space_b, &mut regs_b)
            .expect("run space_b RO fault"),
        Exit::Fault {
            addr: fault_va,
            access: Access::WRITE,
        }
    );
    assert_eq!(regs_b.rbx, 0x1122_3344_5566_7788);
    assert_eq!(regs_b.gs_base, tls_va + 0x10);

    // 3. FP state set/get round-trip under !has_sync_regs.
    let mut fp_in = FpState::default_user();
    fp_in.xmm_space[0] = [0x1357_9bdf_0123_4567, 0x89ab_cdef_fedc_ba98];
    fp_in.xmm_space[15] = [0x2468_ace0_1111_2222, 0x3333_4444_5555_6666];
    kvm.set_fp_state(vcpu, &fp_state_to_image(&kvm, &fp_in))
        .expect("set_fp_state");
    let mut fp_out_bytes = vec![0u8; kvm.caps().fp_state.size as usize];
    kvm.get_fp_state(vcpu, &mut fp_out_bytes)
        .expect("get_fp_state");
    let fp_out = fp_state_from_image(&fp_out_bytes);
    assert_eq!(
        fp_out.xmm_space[0],
        [0x1357_9bdf_0123_4567, 0x89ab_cdef_fedc_ba98]
    );
    assert_eq!(
        fp_out.xmm_space[15],
        [0x2468_ace0_1111_2222, 0x3333_4444_5555_6666]
    );

    // 4. Concurrent 2 MiB PDE_PS live split/promote + Dekker quiesce + in-flight kick under !has_sync_regs.
    let huge_src = MapSource::Extents(ExtentRun {
        region: huge_reg.id,
        offset: 0,
        len: HUGE_2M_U64,
    });
    kvm.map(
        space_a,
        GuestRange::new(huge_va, HUGE_2M_U64),
        huge_src,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map 2M huge");
    assert_eq!(kvm.page_table_stats(space_a).expect("stats").huge_pdes, 1);

    // Host-visible guest loop counter at `fault_va + 8` (`code_reg` page 1, offset 8).
    write_u64(code_reg.base, PAGE_USIZE + 8, 0);
    let progress_ptr = (code_reg.base + PAGE_USIZE + 8) as *const AtomicU64;

    struct KickAndJoinGuard {
        kvm: Arc<KvmPlatform>,
        vcpu: VcpuId,
        handle: Option<std::thread::JoinHandle<(Exit, <X86_64 as Arch>::Regs)>>,
    }

    impl Drop for KickAndJoinGuard {
        fn drop(&mut self) {
            if let Some(h) = self.handle.take() {
                let _ = self.kvm.kick(self.vcpu);
                let _ = h.join();
            }
        }
    }

    let bar = Arc::new(std::sync::Barrier::new(2));
    let kvm_t = Arc::clone(&kvm);
    let bar_t = Arc::clone(&bar);
    let mut runner = KickAndJoinGuard {
        kvm: Arc::clone(&kvm),
        vcpu,
        handle: Some(std::thread::spawn(move || {
            let mut r = X86_64::init_user_regs(code_va + 0x40, 0x0041_0000);
            r.rsi = huge_va;
            r.rdx = huge_va + 511 * PAGE_SIZE;
            r.rcx = fault_va + 8;
            r.r12 = 0;
            bar_t.wait();
            let exit = kvm_t.run(vcpu, space_a, &mut r).expect("run huge loop");
            (exit, r)
        })),
    };
    bar.wait();

    // Wait deterministically until the guest has executed at least one full loop iteration
    // before mutating the 2 MiB huge PDE and issuing `kick()`.
    let wait_start = std::time::Instant::now();
    loop {
        // SAFETY: `progress_ptr` points to 8-byte aligned host memory in `code_reg` page 1.
        let iters = unsafe { (*progress_ptr).load(Ordering::Acquire) };
        if iters > 0 {
            break;
        }
        assert!(
            wait_start.elapsed() < Duration::from_secs(5),
            "guest huge-page loop failed to make progress within 5s under !has_sync_regs"
        );
        std::thread::yield_now();
    }

    for i in 0..6 {
        if i % 2 == 0 {
            kvm.protect(
                space_a,
                GuestRange::new(huge_va + 64 * PAGE_SIZE, PAGE_SIZE),
                Prot::READ,
            )
            .expect("live split protect under !has_sync_regs");
        } else {
            kvm.unmap(
                space_a,
                GuestRange::new(huge_va + 64 * PAGE_SIZE, PAGE_SIZE),
            )
            .expect("live split unmap under !has_sync_regs");
        }
        kvm.map(
            space_a,
            GuestRange::new(huge_va, HUGE_2M_U64),
            huge_src,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("live promote under !has_sync_regs");
    }
    kvm.kick(vcpu).expect("kick vcpu under !has_sync_regs");
    let (exit, r_final) = runner
        .handle
        .take()
        .expect("runner handle")
        .join()
        .expect("join runner");
    assert_eq!(exit, Exit::Kicked);
    assert!(r_final.r12 > 0);
    assert_eq!(r_final.rax, 0xfeed_face_0000_0001);
    assert_eq!(r_final.rbx, 0xfeed_face_0000_0511);

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space_a).expect("destroy space_a");
    kvm.destroy_address_space(space_b).expect("destroy space_b");
    host.release_region(huge_reg.id).expect("release huge");
    host.release_region(data_reg.id).expect("release data");
    host.release_region(code_reg.id).expect("release code");
}

/// Helper: build a small Ring-3 guest loop that writes `rsi` pages starting at
/// `rdi` with byte stride `rdx` (storing `cl`), then executes `syscall`.
///
/// ```asm
///   test rsi, rsi       ; 48 85 f6
///   jz done (+10)       ; 74 0a
/// loop:
///   mov [rdi], cl       ; 88 0f
///   add rdi, rdx        ; 48 01 d7
///   dec rsi             ; 48 ff ce
///   jnz loop (-10)      ; 75 f6
/// done:
///   mov eax, 39         ; b8 27 00 00 00  (SYS_getpid)
///   syscall             ; 0f 05
/// ```
const DIRTY_LOOP_CODE: [u8; 23] = [
    0x48, 0x85, 0xf6, // test rsi, rsi
    0x74, 0x0a, // jz +10
    0x88, 0x0f, // mov [rdi], cl
    0x48, 0x01, 0xd7, // add rdi, rdx
    0x48, 0xff, 0xce, // dec rsi
    0x75, 0xf6, // jnz -10
    0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
    0x0f, 0x05, // syscall
    0x90, // nop
];

fn expand_dirty_ranges(ranges: &[DirtyRange], target_region: RegionId) -> Vec<u64> {
    let mut pages = Vec::new();
    for r in ranges {
        if r.region == target_region {
            for p in r.page_offset..(r.page_offset + r.page_count) {
                pages.push(p);
            }
        }
    }
    pages.sort_unstable();
    pages
}

/// 1. Fast path (`DirtyRing`) vs forced legacy fallback (`LegacyBitmap`) parity
///    on clean pass (0 dirty), single-page write, multi-page sparse writes, and
///    2 MiB huge-page write.
#[test]
fn kvm_x86_64_dirty_mode_parity_clean_sparse_and_2m_huge() {
    let Some(probe) = try_kvm() else {
        return;
    };
    let modes = if probe.dirty_mode() == KvmDirtyMode::DirtyRing {
        vec![KvmDirtyMode::DirtyRing, KvmDirtyMode::LegacyBitmap]
    } else {
        vec![KvmDirtyMode::LegacyBitmap]
    };
    drop(probe);

    for mode in modes {
        let host = LinuxHost::new();
        let kvm = KvmPlatform::with_registry_and_dirty_mode(host.registry(), mode)
            .expect("KvmPlatform with explicit dirty mode");
        assert_eq!(kvm.dirty_mode(), mode);

        let code_reg = host.alloc_backing(PAGE).expect("alloc code");
        write_bytes(code_reg.base, 0, &DIRTY_LOOP_CODE);

        // 4 MiB backing mapped as two 2 MiB `PDE_PS` huge pages.
        let data_len = 2 * HUGE_2M;
        let data_reg = host.alloc_backing(data_len).expect("alloc 4 MiB data");

        let space = kvm.new_address_space().expect("new_address_space");
        let vcpu = kvm
            .new_vcpu(&VcpuConfig {
                id: VcpuId(0),
                ..Default::default()
            })
            .expect("new_vcpu");

        let code_va = 0x0040_0000u64;
        let data_va = 0x0080_0000u64; // 2 MiB-aligned
        kvm.map(
            space,
            GuestRange::new(code_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: code_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        kvm.map(
            space,
            GuestRange::new(data_va, data_len as u64),
            MapSource::Extents(ExtentRun {
                region: data_reg.id,
                offset: 0,
                len: data_len as u64,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map 4 MiB huge data");
        let stats = kvm.page_table_stats(space).expect("page_table_stats");
        assert_eq!(stats.huge_pdes, 2, "4 MiB mapping must use two 2 MiB PDEs");

        // Warm-up writes before enabling dirty tracking.
        let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs.rdi = data_va;
        regs.rsi = 8;
        regs.rdx = 128 * PAGE_SIZE;
        regs.rcx = 0x11;
        assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);

        // Enable dirty tracking: immediate clean pass must return empty.
        // Warm up `code_reg` NPT entry before opening the dirty-tracking window.
        let mut warm = X86_64::init_user_regs(code_va, 0x0041_0000);
        warm.rsi = 0;
        assert_eq!(kvm.run(vcpu, space, &mut warm).unwrap(), Exit::Syscall);

        kvm.set_dirty_tracking(true)
            .expect("set_dirty_tracking(true)");
        let clean = kvm.take_dirty().expect("take_dirty clean");
        assert!(
            clean.ranges.is_empty(),
            "{mode:?}: expected empty dirty set right after enable, got {:?}",
            clean.ranges
        );

        // Single-page write inside 2 MiB huge page (page 513 = 2nd 2 MiB page, 4 KiB page #1).
        let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs.rdi = data_va + 513 * PAGE_SIZE;
        regs.rsi = 1;
        regs.rdx = PAGE_SIZE;
        regs.rcx = 0x22;
        assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);
        let d1 = kvm.take_dirty().expect("take_dirty single page");
        assert_eq!(
            d1.ranges,
            vec![DirtyRange {
                region: data_reg.id,
                page_offset: 513,
                page_count: 1,
            }],
            "{mode:?}: single 4 KiB write inside 2 MiB huge page must report exact 4 KiB offset"
        );

        // Clean pass after drain must be empty.
        let clean2 = kvm.take_dirty().expect("take_dirty clean2");
        assert!(clean2.ranges.is_empty(), "{mode:?}: expected empty clean2");

        // Multi-page sparse write across both 2 MiB huge pages: pages 0, 128, 256, ..., 896.
        let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs.rdi = data_va;
        regs.rsi = 8;
        regs.rdx = 128 * PAGE_SIZE;
        regs.rcx = 0x33;
        assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);
        let d2 = kvm.take_dirty().expect("take_dirty sparse");
        let expected_sparse: Vec<DirtyRange> = (0..8u64)
            .map(|i| DirtyRange {
                region: data_reg.id,
                page_offset: i * 128,
                page_count: 1,
            })
            .collect();
        assert_eq!(
            d2.ranges, expected_sparse,
            "{mode:?}: sparse dirty mismatch"
        );

        kvm.set_dirty_tracking(false)
            .expect("set_dirty_tracking(false)");
        kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
        kvm.destroy_address_space(space).expect("destroy space");
        host.release_region(data_reg.id).expect("release data");
        host.release_region(code_reg.id).expect("release code");
    }
}

/// 2. Large dirty burst (> 4096 dirty pages, 5000 pages = ~20 MiB) verifying zero
///    lost dirty pages and exercising transparent `KVM_EXIT_DIRTY_RING_FULL`
///    handling inside `KvmPlatform::run`.
#[test]
fn kvm_x86_64_dirty_tracking_large_burst_over_ring_capacity() {
    let Some(probe) = try_kvm() else {
        return;
    };
    let modes = if probe.dirty_mode() == KvmDirtyMode::DirtyRing {
        vec![KvmDirtyMode::DirtyRing, KvmDirtyMode::LegacyBitmap]
    } else {
        vec![KvmDirtyMode::LegacyBitmap]
    };
    drop(probe);

    const BURST_PAGES: usize = 5000;
    const DATA_LEN: usize = 20 * 1024 * 1024; // 5120 pages (10 x 2 MiB)

    for mode in modes {
        let host = LinuxHost::new();
        let kvm =
            KvmPlatform::with_registry_and_dirty_mode(host.registry(), mode).expect("KvmPlatform");

        let code_reg = host.alloc_backing(PAGE).expect("alloc code");
        write_bytes(code_reg.base, 0, &DIRTY_LOOP_CODE);
        let data_reg = host.alloc_backing(DATA_LEN).expect("alloc 20 MiB data");

        let space = kvm.new_address_space().expect("new_address_space");
        let vcpu = kvm
            .new_vcpu(&VcpuConfig {
                id: VcpuId(0),
                ..Default::default()
            })
            .expect("new_vcpu");

        let code_va = 0x0040_0000u64;
        let data_va = 0x0080_0000u64;
        kvm.map(
            space,
            GuestRange::new(code_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: code_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        kvm.map(
            space,
            GuestRange::new(data_va, DATA_LEN as u64),
            MapSource::Extents(ExtentRun {
                region: data_reg.id,
                offset: 0,
                len: DATA_LEN as u64,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map 20 MiB data");

        // Warm up `code_reg` NPT entry before opening the dirty-tracking window.
        let mut warm = X86_64::init_user_regs(code_va, 0x0041_0000);
        warm.rsi = 0;
        assert_eq!(kvm.run(vcpu, space, &mut warm).unwrap(), Exit::Syscall);

        kvm.set_dirty_tracking(true)
            .expect("set_dirty_tracking(true)");

        // Single guest run writes 5000 contiguous pages (exceeds 4096-entry dirty ring,
        // forcing at least one transparent KVM_EXIT_DIRTY_RING_FULL drain & resume).
        let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs.rdi = data_va + 17 * PAGE_SIZE;
        regs.rsi = BURST_PAGES as u64;
        regs.rdx = PAGE_SIZE;
        regs.rcx = 0x5a;
        assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);
        assert_eq!(
            regs.rsi, 0,
            "{mode:?}: guest loop must finish all {BURST_PAGES} iterations"
        );

        let dirty = kvm.take_dirty().expect("take_dirty after 5000-page burst");
        assert_eq!(
            dirty.ranges,
            vec![DirtyRange {
                region: data_reg.id,
                page_offset: 17,
                page_count: BURST_PAGES as u64,
            }],
            "{mode:?}: all {BURST_PAGES} dirty pages must be reported and coalesced with zero loss"
        );

        // Verify second drain is completely empty.
        assert!(kvm.take_dirty().unwrap().ranges.is_empty());

        kvm.set_dirty_tracking(false)
            .expect("set_dirty_tracking(false)");
        kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
        kvm.destroy_address_space(space).expect("destroy space");
        host.release_region(data_reg.id).expect("release data");
        host.release_region(code_reg.id).expect("release code");
    }
}

/// 3. Multi-vCPU concurrent dirtying + `destroy_vcpu` BEFORE `take_dirty()`
///    verifying no dirty pages from the destroyed vCPU are lost.
#[test]
fn kvm_x86_64_dirty_tracking_multi_vcpu_and_destroy_vcpu_preserves_dirty_pages() {
    let Some(probe) = try_kvm() else {
        return;
    };
    drop(probe);

    let host = LinuxHost::new();
    let kvm = Arc::new(KvmPlatform::with_registry(host.registry()).expect("KvmPlatform"));

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    write_bytes(code_reg.base, 0, &DIRTY_LOOP_CODE);
    let data_reg = host.alloc_backing(256 * PAGE).expect("alloc 1 MiB data");

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu0 = kvm
        .new_vcpu(&VcpuConfig {
            id: VcpuId(0),
            ..Default::default()
        })
        .expect("new_vcpu 0");
    let vcpu1 = kvm
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            ..Default::default()
        })
        .expect("new_vcpu 1");

    let code_va = 0x0040_0000u64;
    let data_va = 0x0060_0000u64;
    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(data_va, 256 * PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: data_reg.id,
            offset: 0,
            len: 256 * PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data");

    kvm.set_dirty_tracking(true)
        .expect("set_dirty_tracking(true)");

    // Run both vCPUs concurrently: vCPU 0 writes pages 0..64, vCPU 1 writes pages 100..164.
    let kvm0 = Arc::clone(&kvm);
    let t0 = std::thread::spawn(move || {
        let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs.rdi = data_va;
        regs.rsi = 64;
        regs.rdx = PAGE_SIZE;
        regs.rcx = 0xa0;
        assert_eq!(kvm0.run(vcpu0, space, &mut regs).unwrap(), Exit::Syscall);
    });
    let kvm1 = Arc::clone(&kvm);
    let t1 = std::thread::spawn(move || {
        let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs.rdi = data_va + 100 * PAGE_SIZE;
        regs.rsi = 64;
        regs.rdx = PAGE_SIZE;
        regs.rcx = 0xb1;
        assert_eq!(kvm1.run(vcpu1, space, &mut regs).unwrap(), Exit::Syscall);
    });
    t0.join().expect("join vcpu0");
    t1.join().expect("join vcpu1");

    // Destroy vcpu1 BEFORE calling take_dirty() — its dirty pages (100..164) must NOT be lost!
    kvm.destroy_vcpu(vcpu1).expect("destroy vcpu1");

    let dirty = kvm.take_dirty().expect("take_dirty after destroy_vcpu");
    let pages = expand_dirty_ranges(&dirty.ranges, data_reg.id);
    let mut expected: Vec<u64> = (0..64).collect();
    expected.extend(100..164);
    assert_eq!(
        pages, expected,
        "dirty pages from both live vcpu0 and destroyed vcpu1 must be preserved"
    );

    kvm.set_dirty_tracking(false)
        .expect("set_dirty_tracking(false)");
    kvm.destroy_vcpu(vcpu0).expect("destroy vcpu0");
    kvm.destroy_address_space(space).expect("destroy space");
    host.release_region(data_reg.id).expect("release data");
    host.release_region(code_reg.id).expect("release code");
}

#[test]
fn kvm_x86_64_protect_and_unmap_skip_unnecessary_tlb_shootdowns() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let kvm = Arc::new(kvm);
    let host = LinuxHost::new();

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let page_reg = host.alloc_backing(PAGE).expect("alloc 4k page");
    let huge_reg = host.alloc_backing(HUGE_2M).expect("alloc 2m page");
    let progress_reg = host.alloc_backing(PAGE).expect("alloc progress");

    // +0x00: touch `[rdi]` (read + write) to set hardware PTE A/D bits, then `syscall`
    //   mov rax, qword ptr [rdi]   ; 48 8b 07
    //   inc rax                    ; 48 ff c0
    //   mov qword ptr [rdi], rax   ; 48 89 07
    //   syscall                    ; 0f 05
    write_bytes(
        code_reg.base,
        0x00,
        &[
            0x48, 0x8b, 0x07, 0x48, 0xff, 0xc0, 0x48, 0x89, 0x07, 0x0f, 0x05,
        ],
    );
    // +0x20: read `[rdi]` into `r12`, then `syscall`
    //   mov r12, qword ptr [rdi]   ; 4c 8b 27
    //   syscall                    ; 0f 05
    write_bytes(code_reg.base, 0x20, &[0x4c, 0x8b, 0x27, 0x0f, 0x05]);
    // +0x40: tight write loop on `[rdi]` with host-visible progress at `[rsi]`
    //   inc r12                    ; 49 ff c4
    //   mov qword ptr [rdi], r12   ; 4c 89 27
    //   mov qword ptr [rsi], r12   ; 4c 89 26
    //   jmp -11                    ; eb f5
    write_bytes(
        code_reg.base,
        0x40,
        &[
            0x49, 0xff, 0xc4, 0x4c, 0x89, 0x27, 0x4c, 0x89, 0x26, 0xeb, 0xf5,
        ],
    );
    // +0x60: tight read loop on `[rdi]` with host-visible progress at `[rsi]`
    //   mov rax, qword ptr [rdi]   ; 48 8b 07
    //   inc r12                    ; 49 ff c4
    //   mov qword ptr [rsi], r12   ; 4c 89 26
    //   jmp -11                    ; eb f5
    write_bytes(
        code_reg.base,
        0x60,
        &[
            0x48, 0x8b, 0x07, 0x49, 0xff, 0xc4, 0x4c, 0x89, 0x26, 0xeb, 0xf5,
        ],
    );

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_va = 0x0040_0000u64;
    let progress_va = 0x0050_0000u64;
    let page4k_va = 0x0060_0000u64;
    let huge_va = 0x0080_0000u64;
    let hole_va = 0x0100_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(progress_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: progress_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map progress");

    // 1. Unmapped holes: `unmap` and `protect` must NOT bump `tlb_gen`.
    let gen0 = kvm.debug_space_tlb_gen(space).expect("tlb_gen");
    kvm.unmap(space, GuestRange::new(hole_va, PAGE_SIZE))
        .expect("unmap 4k hole");
    kvm.unmap(space, GuestRange::new(hole_va, HUGE_2M_U64))
        .expect("unmap 2m hole");
    kvm.protect(space, GuestRange::new(hole_va, PAGE_SIZE), Prot::READ)
        .expect("protect 4k hole");
    kvm.protect(space, GuestRange::new(hole_va, HUGE_2M_U64), Prot::NONE)
        .expect("protect 2m hole");
    assert_eq!(
        kvm.debug_space_tlb_gen(space).expect("tlb_gen"),
        gen0,
        "unmap/protect on unmapped holes must not bump tlb_gen"
    );

    // 2. 4 KiB page: idempotent protect (even after hardware A/D bits are set),
    //    `Prot::NONE -> Prot::READ` upgrade, and `unmap(Prot::NONE)` must NOT bump `tlb_gen`.
    let page4k_src = MapSource::Extents(ExtentRun {
        region: page_reg.id,
        offset: 0,
        len: PAGE_SIZE,
    });
    write_u64(page_reg.base, 0, 0x41);
    kvm.map(
        space,
        GuestRange::new(page4k_va, PAGE_SIZE),
        page4k_src,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map 4k RW");

    let mut regs = X86_64::init_user_regs(code_va, code_va);
    regs.rdi = page4k_va;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("touch 4k page"),
        Exit::Syscall
    );
    assert_eq!(read_u64(page_reg.base, 0), 0x42);

    let gen_after_touch = kvm.debug_space_tlb_gen(space).expect("tlb_gen");
    kvm.protect(
        space,
        GuestRange::new(page4k_va, PAGE_SIZE),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("idempotent 4k RW protect");
    assert_eq!(
        kvm.debug_space_tlb_gen(space).expect("tlb_gen"),
        gen_after_touch,
        "idempotent 4 KiB protect must not bump tlb_gen even after A/D bits are set"
    );

    // Restricting RW -> RO MUST bump `tlb_gen`.
    kvm.protect(space, GuestRange::new(page4k_va, PAGE_SIZE), Prot::READ)
        .expect("4k RW -> RO");
    let gen_ro = kvm.debug_space_tlb_gen(space).expect("tlb_gen");
    assert_eq!(gen_ro, gen_after_touch + 1);

    // Idempotent RO -> RO must NOT bump `tlb_gen`.
    kvm.protect(space, GuestRange::new(page4k_va, PAGE_SIZE), Prot::READ)
        .expect("idempotent 4k RO");
    assert_eq!(kvm.debug_space_tlb_gen(space).expect("tlb_gen"), gen_ro);

    // Restricting RO -> NONE MUST bump `tlb_gen`.
    kvm.protect(space, GuestRange::new(page4k_va, PAGE_SIZE), Prot::NONE)
        .expect("4k RO -> NONE");
    let gen_none = kvm.debug_space_tlb_gen(space).expect("tlb_gen");
    assert_eq!(gen_none, gen_ro + 1);

    // Upgrading NONE -> READ must NOT bump `tlb_gen` (no positive TLB entry can exist for P=0).
    kvm.protect(space, GuestRange::new(page4k_va, PAGE_SIZE), Prot::READ)
        .expect("4k NONE -> READ");
    assert_eq!(
        kvm.debug_space_tlb_gen(space).expect("tlb_gen"),
        gen_none,
        "4 KiB Prot::NONE -> Prot::READ upgrade must not bump tlb_gen"
    );
    regs = X86_64::init_user_regs(code_va + 0x20, code_va);
    regs.rdi = page4k_va;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("read after NONE->READ"),
        Exit::Syscall
    );
    assert_eq!(regs.r12, 0x42);

    // Transition back to NONE (bumps), then unmap the Prot::NONE 4 KiB PTE (must NOT bump).
    kvm.protect(space, GuestRange::new(page4k_va, PAGE_SIZE), Prot::NONE)
        .expect("4k READ -> NONE");
    let gen_none2 = kvm.debug_space_tlb_gen(space).expect("tlb_gen");
    assert_eq!(gen_none2, gen_none + 1);

    kvm.unmap(space, GuestRange::new(page4k_va, PAGE_SIZE))
        .expect("unmap 4k NONE");
    assert_eq!(
        kvm.debug_space_tlb_gen(space).expect("tlb_gen"),
        gen_none2,
        "unmap of Prot::NONE 4 KiB page must not bump tlb_gen"
    );

    // Full 2 MiB unmap of a 4 KiB PT page retires the PT page -> MUST bump `tlb_gen`
    // (paging-structure-cache safety invariant before freeing retired PT pages).
    kvm.unmap(space, GuestRange::new(page4k_va, HUGE_2M_U64))
        .expect("unmap full 2M retiring empty PT page");
    let gen_retired = kvm.debug_space_tlb_gen(space).expect("tlb_gen");
    assert_eq!(
        gen_retired,
        gen_none2 + 1,
        "retiring a 4 KiB PT page must bump tlb_gen before freeing it"
    );

    // 3. 2 MiB huge PDE: idempotent full & sub-2 MiB protect (without splitting!),
    //    `Prot::NONE -> Prot::READ`, and `unmap(Prot::NONE)` must NOT bump `tlb_gen`.
    let huge_src = MapSource::Extents(ExtentRun {
        region: huge_reg.id,
        offset: 0,
        len: HUGE_2M_U64,
    });
    write_u64(huge_reg.base, 0, 0x100);
    kvm.map(
        space,
        GuestRange::new(huge_va, HUGE_2M_U64),
        huge_src,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map 2M huge RW");
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 1);

    regs = X86_64::init_user_regs(code_va, code_va);
    regs.rdi = huge_va;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("touch 2M huge page"),
        Exit::Syscall
    );
    assert_eq!(read_u64(huge_reg.base, 0), 0x101);

    let gen_huge = kvm.debug_space_tlb_gen(space).expect("tlb_gen");
    kvm.protect(
        space,
        GuestRange::new(huge_va, HUGE_2M_U64),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("idempotent full 2M RW");
    assert_eq!(
        kvm.debug_space_tlb_gen(space).expect("tlb_gen"),
        gen_huge,
        "idempotent full 2 MiB protect must not bump tlb_gen"
    );
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 1);

    kvm.protect(
        space,
        GuestRange::new(huge_va + PAGE_SIZE, PAGE_SIZE),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("idempotent sub-2M RW");
    assert_eq!(
        kvm.debug_space_tlb_gen(space).expect("tlb_gen"),
        gen_huge,
        "idempotent sub-2 MiB protect must not bump tlb_gen"
    );
    assert_eq!(
        kvm.page_table_stats(space).expect("stats").huge_pdes,
        1,
        "idempotent sub-2 MiB protect must NOT split the 2 MiB huge PDE"
    );

    // Full 2 MiB RW -> NONE (bumps), NONE -> READ (no bump), READ -> NONE (bumps),
    // unmap NONE 2 MiB (no bump).
    kvm.protect(space, GuestRange::new(huge_va, HUGE_2M_U64), Prot::NONE)
        .expect("2M RW -> NONE");
    let gen_huge_none = kvm.debug_space_tlb_gen(space).expect("tlb_gen");
    assert_eq!(gen_huge_none, gen_huge + 1);

    kvm.protect(space, GuestRange::new(huge_va, HUGE_2M_U64), Prot::READ)
        .expect("2M NONE -> READ");
    assert_eq!(
        kvm.debug_space_tlb_gen(space).expect("tlb_gen"),
        gen_huge_none,
        "2 MiB Prot::NONE -> Prot::READ upgrade must not bump tlb_gen"
    );
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 1);

    kvm.protect(space, GuestRange::new(huge_va, HUGE_2M_U64), Prot::NONE)
        .expect("2M READ -> NONE");
    let gen_huge_none2 = kvm.debug_space_tlb_gen(space).expect("tlb_gen");
    assert_eq!(gen_huge_none2, gen_huge_none + 1);

    kvm.unmap(space, GuestRange::new(huge_va, HUGE_2M_U64))
        .expect("unmap 2M NONE");
    assert_eq!(
        kvm.debug_space_tlb_gen(space).expect("tlb_gen"),
        gen_huge_none2,
        "unmap of Prot::NONE 2 MiB huge PDE must not bump tlb_gen"
    );
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 0);

    // 4. Live concurrent vCPU revocation: RW -> RO, RO -> NONE, unmap 4 KiB, unmap 2 MiB
    //    must all bump `tlb_gen` and immediately fault the spinning vCPU.
    let progress_ptr = progress_reg.base as *const AtomicU64;
    let run_until_revoked =
        |rip: u64, target_va: u64, expected_access: Access, revoke: &dyn Fn(&KvmPlatform)| {
            write_u64(progress_reg.base, 0, 0);
            let kvm_t = Arc::clone(&kvm);
            let handle = std::thread::spawn(move || {
                let mut r = X86_64::init_user_regs(rip, code_va);
                r.rdi = target_va;
                r.rsi = progress_va;
                r.r12 = 0;
                kvm_t.run(vcpu, space, &mut r).expect("run spinning vcpu")
            });
            let start = Instant::now();
            loop {
                // SAFETY: `progress_ptr` points to 8-byte aligned host memory in `progress_reg`.
                if unsafe { (*progress_ptr).load(Ordering::Acquire) } > 0 {
                    break;
                }
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "spinning vCPU failed to make progress"
                );
                std::thread::yield_now();
            }
            let gen_before = kvm.debug_space_tlb_gen(space).expect("tlb_gen before");
            revoke(&kvm);
            let gen_after = kvm.debug_space_tlb_gen(space).expect("tlb_gen after");
            assert!(
                gen_after > gen_before,
                "revoking mapped access must bump tlb_gen ({gen_before} -> {gen_after})"
            );
            let exit = handle.join().expect("join spinning vcpu");
            assert_eq!(
                exit,
                Exit::Fault {
                    addr: target_va,
                    access: expected_access,
                }
            );
        };

    // 4a. 4 KiB RW -> RO revokes write.
    kvm.map(
        space,
        GuestRange::new(page4k_va, PAGE_SIZE),
        page4k_src,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map 4k RW for live revoke");
    run_until_revoked(code_va + 0x40, page4k_va, Access::WRITE, &|k| {
        k.protect(space, GuestRange::new(page4k_va, PAGE_SIZE), Prot::READ)
            .expect("live 4k RW -> RO");
    });

    // 4b. 4 KiB RO -> NONE revokes read.
    run_until_revoked(code_va + 0x60, page4k_va, Access::READ, &|k| {
        k.protect(space, GuestRange::new(page4k_va, PAGE_SIZE), Prot::NONE)
            .expect("live 4k RO -> NONE");
    });

    // 4c. 4 KiB unmap revokes write.
    kvm.protect(
        space,
        GuestRange::new(page4k_va, PAGE_SIZE),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("4k NONE -> RW");
    run_until_revoked(code_va + 0x40, page4k_va, Access::WRITE, &|k| {
        k.unmap(space, GuestRange::new(page4k_va, PAGE_SIZE))
            .expect("live 4k unmap");
    });

    // 4d. 2 MiB huge unmap revokes write.
    kvm.map(
        space,
        GuestRange::new(huge_va, HUGE_2M_U64),
        huge_src,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map 2M RW for live unmap");
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 1);
    run_until_revoked(code_va + 0x40, huge_va, Access::WRITE, &|k| {
        k.unmap(space, GuestRange::new(huge_va, HUGE_2M_U64))
            .expect("live 2M unmap");
    });

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(progress_reg.id)
        .expect("release progress");
    host.release_region(huge_reg.id).expect("release huge");
    host.release_region(page_reg.id).expect("release page");
    host.release_region(code_reg.id).expect("release code");
}

fn run_repeated_ring3_kicks_case(kvm: Arc<KvmPlatform>) {
    let host = LinuxHost::with_registry(Arc::clone(kvm.registry()));
    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let data_reg = host.alloc_backing(2 * PAGE).expect("alloc data");

    // Tight Ring-3 loop loading `fs:[0]` into `rax`, `gs:[0]` into `rdx`, incrementing `r12`,
    // and publishing `r12` to `[rdi]`:
    //   mov rax, qword ptr fs:[0]   ; 64 48 8b 04 25 00 00 00 00 (9 bytes)
    //   mov rdx, qword ptr gs:[0]   ; 65 48 8b 14 25 00 00 00 00 (9 bytes)
    //   inc r12                     ; 49 ff c4                   (3 bytes)
    //   mov qword ptr [rdi], r12    ; 4c 89 27                   (3 bytes)
    //   jmp -26                     ; eb e6                      (2 bytes)
    write_bytes(
        code_reg.base,
        0x00,
        &[
            0x64, 0x48, 0x8b, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, 0x65, 0x48, 0x8b, 0x14, 0x25,
            0x00, 0x00, 0x00, 0x00, 0x49, 0xff, 0xc4, 0x4c, 0x89, 0x27, 0xeb, 0xe6,
        ],
    );

    const FS_VAL_A: u64 = 0x1111_2222_3333_4444;
    const GS_VAL_A: u64 = 0x5555_6666_7777_8888;
    const FS_VAL_B: u64 = 0xaaaa_bbbb_cccc_dddd;
    const GS_VAL_B: u64 = 0xeeee_ffff_0000_1111;
    write_u64(data_reg.base, 0x00, FS_VAL_A);
    write_u64(data_reg.base, 0x10, GS_VAL_A);
    write_u64(data_reg.base, 0x20, FS_VAL_B);
    write_u64(data_reg.base, 0x30, GS_VAL_B);
    write_u64(data_reg.base, PAGE, 0);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let tls_va = 0x0050_0000u64;
    let progress_va = 0x0050_1000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(tls_va, 2 * PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: data_reg.id,
            offset: 0,
            len: 2 * PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map tls+progress");

    let mut regs = X86_64::init_user_regs(code_va, code_va);
    regs.rdi = progress_va;
    regs.rsi = 0x1020_3040_5060_7080;
    regs.rbx = 0x0123_4567_89ab_cdef;
    regs.rbp = 0xfedc_ba98_7654_3210;
    regs.r8 = 0x8888_0000_0000_0008;
    regs.r9 = 0x9999_0000_0000_0009;
    regs.r12 = 0;
    regs.r13 = 0xdead_beef_1313_1313;
    regs.r14 = 0xcafe_babe_1414_1414;
    regs.r15 = 0xfeed_face_1515_1515;
    regs.fs_base = tls_va;
    regs.gs_base = tls_va + 0x10;

    let progress_ptr = (data_reg.base + PAGE) as *const AtomicU64;
    let mut prev_r12 = 0u64;
    let mut expected_fs = FS_VAL_A;
    let mut expected_gs = GS_VAL_A;

    for round in 0..12u32 {
        if round == 6 {
            regs.fs_base = tls_va + 0x20;
            regs.gs_base = tls_va + 0x30;
            expected_fs = FS_VAL_B;
            expected_gs = GS_VAL_B;
            // Require at least 2 loop iterations after switching bases so both
            // `fs:[0]` and `gs:[0]` are guaranteed reloaded even if interrupted
            // mid-iteration on the previous kick.
        }
        let target_progress = prev_r12 + 2;
        let expected_fs_base = regs.fs_base;
        let expected_gs_base = regs.gs_base;

        let kvm_t = Arc::clone(&kvm);
        let handle = std::thread::spawn(move || {
            let mut r = regs;
            let exit = kvm_t.run(vcpu, space, &mut r).expect("run ring3 kick loop");
            (exit, r)
        });

        let start = Instant::now();
        loop {
            // SAFETY: `progress_ptr` points to 8-byte aligned host memory in `data_reg`.
            if unsafe { (*progress_ptr).load(Ordering::Acquire) } >= target_progress {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "guest loop stalled on kick round {round} (has_sync_regs={})",
                kvm.has_sync_regs()
            );
            std::thread::yield_now();
        }

        kvm.kick(vcpu).expect("kick vcpu");
        let (exit, next_regs) = handle.join().expect("join vcpu");
        assert_eq!(exit, Exit::Kicked, "round {round}");
        assert!(
            next_regs.r12 >= target_progress,
            "round {round}: r12 did not advance ({} < {target_progress})",
            next_regs.r12
        );
        assert_eq!(next_regs.rax, expected_fs, "round {round}: fs:[0] mismatch");
        assert_eq!(next_regs.rdx, expected_gs, "round {round}: gs:[0] mismatch");
        assert_eq!(
            next_regs.fs_base, expected_fs_base,
            "round {round}: fs_base"
        );
        assert_eq!(
            next_regs.gs_base, expected_gs_base,
            "round {round}: gs_base"
        );
        assert_eq!(next_regs.rdi, progress_va);
        assert_eq!(next_regs.rsi, 0x1020_3040_5060_7080);
        assert_eq!(next_regs.rbx, 0x0123_4567_89ab_cdef);
        assert_eq!(next_regs.rbp, 0xfedc_ba98_7654_3210);
        assert_eq!(next_regs.r8, 0x8888_0000_0000_0008);
        assert_eq!(next_regs.r9, 0x9999_0000_0000_0009);
        assert_eq!(next_regs.r13, 0xdead_beef_1313_1313);
        assert_eq!(next_regs.r14, 0xcafe_babe_1414_1414);
        assert_eq!(next_regs.r15, 0xfeed_face_1515_1515);

        prev_r12 = next_regs.r12;
        regs = next_regs;
    }

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(data_reg.id).expect("release data");
    host.release_region(code_reg.id).expect("release code");
}

/// 4. `set_dirty_tracking(true)` -> dirty -> `set_dirty_tracking(false)` ->
///    `set_dirty_tracking(true)` -> clean `take_dirty()` returns empty (no leaked
///    stale dirty entries from rings or pending buffer).
#[test]
fn kvm_x86_64_dirty_tracking_disable_reenable_clears_stale_entries() {
    let Some(probe) = try_kvm() else {
        return;
    };
    drop(probe);

    let host = LinuxHost::new();
    let kvm = KvmPlatform::with_registry(host.registry()).expect("KvmPlatform");

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    write_bytes(code_reg.base, 0, &DIRTY_LOOP_CODE);
    let data_reg = host.alloc_backing(64 * PAGE).expect("alloc data");

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm
        .new_vcpu(&VcpuConfig {
            id: VcpuId(0),
            ..Default::default()
        })
        .expect("new_vcpu");

    let code_va = 0x0040_0000u64;
    let data_va = 0x0060_0000u64;
    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(data_va, 64 * PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: data_reg.id,
            offset: 0,
            len: 64 * PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data");

    // Window 1: enable, dirty 16 pages, do NOT call take_dirty(), then disable.
    kvm.set_dirty_tracking(true)
        .expect("set_dirty_tracking(true) #1");
    let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
    regs.rdi = data_va;
    regs.rsi = 16;
    regs.rdx = PAGE_SIZE;
    regs.rcx = 0x77;
    assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);

    kvm.set_dirty_tracking(false)
        .expect("set_dirty_tracking(false)");
    assert_eq!(kvm.take_dirty(), None);

    // Window 2: re-enable without any guest writes -> take_dirty() MUST be empty!
    kvm.set_dirty_tracking(true)
        .expect("set_dirty_tracking(true) #2");
    let clean = kvm
        .take_dirty()
        .expect("take_dirty after re-enable with no writes");
    assert!(
        clean.ranges.is_empty(),
        "stale dirty entries leaked across disable/re-enable: {:?}",
        clean.ranges
    );

    // Subsequent write in window 2 must still be tracked normally.
    let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
    regs.rdi = data_va + 5 * PAGE_SIZE;
    regs.rsi = 1;
    regs.rdx = PAGE_SIZE;
    regs.rcx = 0x88;
    assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);
    let d = kvm.take_dirty().expect("take_dirty in window 2");
    assert_eq!(
        d.ranges,
        vec![DirtyRange {
            region: data_reg.id,
            page_offset: 5,
            page_count: 1,
        }]
    );

    kvm.set_dirty_tracking(false)
        .expect("set_dirty_tracking(false) final");
    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space).expect("destroy space");
    host.release_region(data_reg.id).expect("release data");
    host.release_region(code_reg.id).expect("release code");
}

/// 5. Continuous `dirty_tracking == true` across repeated region alloc -> map ->
///    dirty -> unmap -> release -> `take_dirty()` cycles recycles deferred
///    memslot IDs without leaking slots, returning `OutOfMemory`, or
///    misattributing pre-reclaim dirty entries to recycled slot IDs.
#[test]
fn kvm_x86_64_dirty_tracking_continuous_slot_recycling() {
    let Some(probe) = try_kvm() else {
        return;
    };
    drop(probe);

    let host = LinuxHost::new();
    let kvm = KvmPlatform::with_registry(host.registry()).expect("KvmPlatform");

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    write_bytes(code_reg.base, 0, &DIRTY_LOOP_CODE);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm
        .new_vcpu(&VcpuConfig {
            id: VcpuId(0),
            ..Default::default()
        })
        .expect("new_vcpu");

    let code_va = 0x0040_0000u64;
    let data_va = 0x0060_0000u64;
    let data_len = 4 * PAGE_SIZE;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    // Warm up `code_reg` NPT entry before opening the dirty-tracking window.
    let mut warm = X86_64::init_user_regs(code_va, 0x0041_0000);
    warm.rsi = 0;
    assert_eq!(kvm.run(vcpu, space, &mut warm).unwrap(), Exit::Syscall);

    kvm.set_dirty_tracking(true)
        .expect("set_dirty_tracking(true)");

    // Phase 1: alloc -> map -> dirty -> take_dirty -> unmap -> release (64 iterations).
    for i in 0..64u64 {
        let data_reg = host.alloc_backing(4 * PAGE).expect("alloc data phase 1");
        kvm.map(
            space,
            GuestRange::new(data_va, data_len),
            MapSource::Extents(ExtentRun {
                region: data_reg.id,
                offset: 0,
                len: data_len,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map data phase 1");

        let page_off = i % 4;
        let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs.rdi = data_va + page_off * PAGE_SIZE;
        regs.rsi = 1;
        regs.rdx = PAGE_SIZE;
        regs.rcx = 0x40 + (i & 0x3f);
        assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);

        let dirty = kvm.take_dirty().expect("take_dirty phase 1");
        // Ignore `code_reg` (a writable anonymous backing whose NPT entry may be
        // re-faulted after KVM zaps TDP on memslot add/delete).
        let data_ranges: Vec<_> = dirty
            .ranges
            .into_iter()
            .filter(|r| r.region != code_reg.id)
            .collect();
        assert_eq!(
            data_ranges,
            vec![DirtyRange {
                region: data_reg.id,
                page_offset: page_off,
                page_count: 1,
            }],
            "phase 1 iteration {i}: unexpected dirty ranges"
        );

        kvm.unmap(space, GuestRange::new(data_va, data_len))
            .expect("unmap data phase 1");
        host.release_region(data_reg.id)
            .expect("release data phase 1");
        assert!(
            kvm.backing_memslot_count() <= 2,
            "phase 1 iteration {i}: backing memslot leak ({})",
            kvm.backing_memslot_count()
        );
    }

    // Phase 2: alloc -> map -> dirty -> release -> unmap -> take_dirty (64 iterations).
    // Releasing before unmap triggers immediate `reclaim_released_slots()` while a
    // dirty-ring entry for the reclaimed `slot_id` is still unread in the vCPU ring;
    // `take_dirty()` must harvest and drop the released slot's entry and recycle the
    // deferred slot ID while `dirty_tracking` stays `true`.
    for i in 0..64u64 {
        let data_reg = host.alloc_backing(4 * PAGE).expect("alloc data phase 2");
        kvm.map(
            space,
            GuestRange::new(data_va, data_len),
            MapSource::Extents(ExtentRun {
                region: data_reg.id,
                offset: 0,
                len: data_len,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map data phase 2");

        let page_off = i % 4;
        let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs.rdi = data_va + page_off * PAGE_SIZE;
        regs.rsi = 1;
        regs.rdx = PAGE_SIZE;
        regs.rcx = 0x80 + (i & 0x3f);
        assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);

        host.release_region(data_reg.id)
            .expect("release data phase 2");
        kvm.unmap(space, GuestRange::new(data_va, data_len))
            .expect("unmap data phase 2");
        assert_eq!(
            kvm.backing_memslot_count(),
            1,
            "phase 2 iteration {i}: released slot was not reclaimed"
        );

        let dirty = kvm.take_dirty().expect("take_dirty phase 2");
        let data_ranges: Vec<_> = dirty
            .ranges
            .into_iter()
            .filter(|r| r.region != code_reg.id)
            .collect();
        assert!(
            data_ranges.is_empty(),
            "phase 2 iteration {i}: released slot leaked dirty ranges: {:?}",
            data_ranges
        );
    }

    // Phase 3: fresh region reusing a recycled slot ID must report exact dirty page
    // with zero stale ABA attribution from prior iterations.
    let final_reg = host.alloc_backing(4 * PAGE).expect("alloc final");
    kvm.map(
        space,
        GuestRange::new(data_va, data_len),
        MapSource::Extents(ExtentRun {
            region: final_reg.id,
            offset: 0,
            len: data_len,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map final");
    let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
    regs.rdi = data_va + 2 * PAGE_SIZE;
    regs.rsi = 1;
    regs.rdx = PAGE_SIZE;
    regs.rcx = 0xee;
    assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);
    let dirty = kvm.take_dirty().expect("take_dirty final");
    let data_ranges: Vec<_> = dirty
        .ranges
        .into_iter()
        .filter(|r| r.region != code_reg.id)
        .collect();
    assert_eq!(
        data_ranges,
        vec![DirtyRange {
            region: final_reg.id,
            page_offset: 2,
            page_count: 1,
        }]
    );

    kvm.set_dirty_tracking(false)
        .expect("set_dirty_tracking(false) final");
    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space).expect("destroy space");
    host.release_region(final_reg.id).expect("release final");
    host.release_region(code_reg.id).expect("release code");
}

#[test]
fn kvm_x86_64_repeated_ring3_kicks_preserve_state_and_advance() {
    let Some(kvm_sync) = try_kvm() else {
        return;
    };
    run_repeated_ring3_kicks_case(Arc::new(kvm_sync));

    let kvm_no_sync =
        KvmPlatform::with_registry_without_sync_regs(Arc::new(BackingRegistry::new()))
            .expect("KvmPlatform::with_registry_without_sync_regs");
    assert!(!kvm_no_sync.has_sync_regs());
    run_repeated_ring3_kicks_case(Arc::new(kvm_no_sync));
}

const SYS_GETTID: c_long = 186;
const SYS_TGKILL: c_long = 234;

unsafe extern "C" {
    #[link_name = "syscall"]
    fn host_syscall(num: c_long, ...) -> c_long;
}

fn current_tid() -> c_int {
    // SAFETY: `SYS_gettid` takes no arguments and always returns the calling thread ID.
    unsafe { host_syscall(SYS_GETTID) as c_int }
}

fn send_signal_to_thread(tid: c_int, sig: c_int) {
    let pid = std::process::id() as c_int;
    // SAFETY: `SYS_tgkill` takes integer thread-group ID, thread ID, and signal number.
    unsafe {
        let _ = host_syscall(SYS_TGKILL, pid as c_long, tid as c_long, sig as c_long);
    }
}

struct SetOnDrop<'a>(&'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn read_bytes(base: usize, offset: usize, dst: &mut [u8]) {
    // SAFETY: Caller passes an active host backing mapping covering `[offset..offset + dst.len())`.
    unsafe {
        core::ptr::copy_nonoverlapping((base + offset) as *const u8, dst.as_mut_ptr(), dst.len());
    }
}

fn apply_dirty_ranges(copy: &mut [u8], base: usize, region: RegionId, ranges: &[DirtyRange]) {
    for r in ranges {
        if r.region != region {
            continue;
        }
        let start = (r.page_offset as usize) * PAGE;
        let len = (r.page_count as usize) * PAGE;
        read_bytes(base, start, &mut copy[start..start + len]);
    }
}

#[test]
fn kvm_take_dirty_survives_signals_during_the_ring_reset() {
    let Some(probe) = try_kvm() else {
        return;
    };
    if probe.dirty_mode() != KvmDirtyMode::DirtyRing {
        eprintln!(
            "skipping KVM dirty-ring test: host KVM dirty mode is {:?}, not DirtyRing",
            probe.dirty_mode()
        );
        return;
    }
    drop(probe);

    run_bounded(Duration::from_secs(20), move |note| {
        const TARGET_PAGES: usize = 3000;
        const FIRST_TARGET_PAGE: usize = 17;
        const DATA_LEN: usize = 16 * 1024 * 1024; // 4096 pages (8 x 2 MiB)

        let host = LinuxHost::new();
        let kvm =
            KvmPlatform::with_registry_and_dirty_mode(host.registry(), KvmDirtyMode::DirtyRing)
                .expect("KvmPlatform(DirtyRing)");

        let code_reg = host.alloc_backing(PAGE).expect("alloc code");
        write_bytes(code_reg.base, 0, &DIRTY_LOOP_CODE);
        let data_reg = host.alloc_backing(DATA_LEN).expect("alloc 16 MiB data");

        let space = kvm.new_address_space().expect("new_address_space");
        let vcpu = kvm
            .new_vcpu(&VcpuConfig {
                id: VcpuId(0),
                ..Default::default()
            })
            .expect("new_vcpu");

        let code_va = 0x0040_0000u64;
        let data_va = 0x0080_0000u64;
        kvm.map(
            space,
            GuestRange::new(code_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: code_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        kvm.map(
            space,
            GuestRange::new(data_va, DATA_LEN as u64),
            MapSource::Extents(ExtentRun {
                region: data_reg.id,
                offset: 0,
                len: DATA_LEN as u64,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map 16 MiB data");

        let mut warm = X86_64::init_user_regs(code_va, 0x0041_0000);
        warm.rsi = 0;
        assert_eq!(kvm.run(vcpu, space, &mut warm).unwrap(), Exit::Syscall);

        kvm.set_dirty_tracking(true)
            .expect("set_dirty_tracking(true)");

        let mut copy = vec![0u8; DATA_LEN];
        read_bytes(data_reg.base, 0, &mut copy);

        note("pass 1: guest writes 3000 pages".into());
        let mut regs1 = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs1.rdi = data_va + (FIRST_TARGET_PAGE as u64) * PAGE_SIZE;
        regs1.rsi = TARGET_PAGES as u64;
        regs1.rdx = PAGE_SIZE;
        regs1.rcx = 0x11;
        assert_eq!(kvm.run(vcpu, space, &mut regs1).unwrap(), Exit::Syscall);
        assert_eq!(regs1.rsi, 0, "pass 1 must write all {TARGET_PAGES} pages");

        note("take_dirty under SIGUSR1 storm".into());
        let target_tid = current_tid();
        let stop_storm = AtomicBool::new(false);
        let signals_sent = AtomicU64::new(0);
        let dirty1 = std::thread::scope(|s| {
            let storm = s.spawn(|| {
                while !stop_storm.load(Ordering::Relaxed) {
                    send_signal_to_thread(target_tid, SIGUSR1);
                    signals_sent.fetch_add(1, Ordering::Release);
                }
            });
            let _stop_storm = SetOnDrop(&stop_storm);

            let wait_deadline = Instant::now() + Duration::from_secs(2);
            while signals_sent.load(Ordering::Acquire) < 32 && Instant::now() < wait_deadline {
                std::thread::yield_now();
            }
            assert!(
                signals_sent.load(Ordering::Acquire) >= 32,
                "signal storm thread did not start"
            );

            let dirty = kvm.take_dirty().expect("take_dirty under SIGUSR1 storm");

            stop_storm.store(true, Ordering::Release);
            storm.join().expect("storm thread panicked");
            dirty
        });
        apply_dirty_ranges(&mut copy, data_reg.base, data_reg.id, &dirty1.ranges);

        note("pass 2: guest overwrites the same 3000 pages".into());
        let mut regs2 = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs2.rdi = data_va + (FIRST_TARGET_PAGE as u64) * PAGE_SIZE;
        regs2.rsi = TARGET_PAGES as u64;
        regs2.rdx = PAGE_SIZE;
        regs2.rcx = 0x22;
        assert_eq!(kvm.run(vcpu, space, &mut regs2).unwrap(), Exit::Syscall);
        assert_eq!(regs2.rsi, 0, "pass 2 must write all {TARGET_PAGES} pages");

        note("final take_dirty".into());
        let dirty2 = kvm.take_dirty().expect("final take_dirty");
        apply_dirty_ranges(&mut copy, data_reg.base, data_reg.id, &dirty2.ranges);

        let mut actual = vec![0u8; DATA_LEN];
        read_bytes(data_reg.base, 0, &mut actual);
        if copy != actual {
            let total_pages = DATA_LEN / PAGE;
            let mismatched_pages: usize = (0..total_pages)
                .filter(|&p| {
                    let s = p * PAGE;
                    copy[s..s + PAGE] != actual[s..s + PAGE]
                })
                .count();
            let target_mismatched: usize = (FIRST_TARGET_PAGE..FIRST_TARGET_PAGE + TARGET_PAGES)
                .filter(|&p| {
                    let s = p * PAGE;
                    copy[s..s + PAGE] != actual[s..s + PAGE]
                })
                .count();
            panic!(
                "monitor copy diverged from guest memory: {mismatched_pages} mismatched pages total \
                 ({target_mismatched}/{TARGET_PAGES} target pages lost; \
                 dirty1_pages={}, dirty2_pages={})",
                expand_dirty_ranges(&dirty1.ranges, data_reg.id).len(),
                expand_dirty_ranges(&dirty2.ranges, data_reg.id).len(),
            );
        }

        kvm.set_dirty_tracking(false)
            .expect("set_dirty_tracking(false)");
        kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
        kvm.destroy_address_space(space).expect("destroy space");
        host.release_region(data_reg.id).expect("release data");
        host.release_region(code_reg.id).expect("release code");
    });
}

fn run_fs_or_gs_null_load_case(kvm: &KvmPlatform, host: &LinuxHost, is_gs: bool) {
    let seg_name = if is_gs { "gs" } else { "fs" };
    let seg_prefix = if is_gs { 0x65u8 } else { 0x64u8 };
    let mov_seg_ax_modrm = if is_gs { 0xe8u8 } else { 0xe0u8 };

    let backing = host.alloc_backing(3 * PAGE).expect("alloc backing");
    let sentinel = 0x1122_3344_5566_7788u64;
    write_u64(backing.base, PAGE, sentinel);

    // 1. Read seg:[0] -> r12; syscall (#1)
    // 2. xor eax, eax; mov seg, ax; syscall (#2)
    // 3. Read seg:[0] -> r13 (faults at 0 if hardware cleared base, else succeeds); syscall (#3)
    #[rustfmt::skip]
    let code: [u8; 43] = [
        seg_prefix, 0x4c, 0x8b, 0x24, 0x25, 0x00, 0x00, 0x00, 0x00, // mov r12, seg:[0]
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39 (SYS_getpid)
        0x0f, 0x05, // syscall #1
        0x31, 0xc0, // xor eax, eax
        0x8e, mov_seg_ax_modrm, // mov fs/gs, ax (null selector)
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05, // syscall #2
        seg_prefix, 0x4c, 0x8b, 0x2c, 0x25, 0x00, 0x00, 0x00, 0x00, // mov r13, seg:[0]
        0xb8, 0x3c, 0x00, 0x00, 0x00, // mov eax, 60 (SYS_exit)
        0x0f, 0x05, // syscall #3
    ];
    write_bytes(backing.base, 0, &code);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let tls_va = 0x0050_0000u64;
    let stack_va = 0x0060_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(tls_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map tls");
    kvm.map(
        space,
        GuestRange::new(stack_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 2 * PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE - 8);
    if is_gs {
        regs.gs_base = tls_va;
        regs.gs = 0;
    } else {
        X86_64::set_tls(&mut regs, tls_va);
    }

    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("run #1"),
        Exit::Syscall
    );
    assert_eq!(regs.r12, sentinel, "{seg_name}: initial seg:[0] read");
    let (sel1, base1) = if is_gs {
        (regs.gs, regs.gs_base)
    } else {
        (regs.fs, regs.fs_base)
    };
    assert_eq!(sel1, 0, "{seg_name}: initial selector");
    assert_eq!(base1, tls_va, "{seg_name}: initial base");

    // Resume across sysretq fast path into `mov seg, ax` (ax = 0) and syscall #2.
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("run #2"),
        Exit::Syscall
    );
    let (sel2, base2) = if is_gs {
        (regs.gs, regs.gs_base)
    } else {
        (regs.fs, regs.fs_base)
    };

    // Probe actual hardware base by letting the guest dereference `seg:[0]`.
    let exit3 = kvm.run(vcpu, space, &mut regs).expect("run #3");
    let hw_base = match exit3 {
        Exit::Fault {
            addr: 0,
            access: Access::READ,
        } => 0,
        Exit::Syscall if regs.r13 == sentinel => tls_va,
        other => panic!("{seg_name}: unexpected exit probing hardware base: {other:?}"),
    };
    assert_eq!(sel2, 0, "{seg_name}: selector after null mov");
    assert_eq!(
        base2, hw_base,
        "{seg_name}: syscall #2 Regs base must match hardware base after null `mov {seg_name}, ax`"
    );

    // Also verify non-null selector loads (`USER_CS` read-only code segment and `USER_DS`),
    // forcing a full sregs reload while `USER_DS` is active before clearing back to null.
    #[rustfmt::skip]
    let code2: [u8; 45] = [
        0x66, 0xb8, USER_CS as u8, 0x00, // mov ax, USER_CS (0x33)
        0x8e, mov_seg_ax_modrm, // mov fs/gs, ax
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05, // syscall #1
        0x66, 0xb8, USER_DS as u8, 0x00, // mov ax, USER_DS (0x2b)
        0x8e, mov_seg_ax_modrm, // mov fs/gs, ax
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05, // syscall #2
        0x31, 0xc0, // xor eax, eax
        0x66, 0x8c, mov_seg_ax_modrm, // mov ax, fs/gs
        0x49, 0x89, 0xc4, // mov r12, rax
        0x31, 0xc0, // xor eax, eax
        0x8e, mov_seg_ax_modrm, // mov fs/gs, ax (null)
        0xb8, 0x3c, 0x00, 0x00, 0x00, // mov eax, 60
        0x0f, 0x05, // syscall #3
    ];
    write_bytes(backing.base, 0, &code2);
    let mut regs2 = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE - 8);
    if is_gs {
        regs2.gs_base = tls_va;
        regs2.gs = 0;
    } else {
        X86_64::set_tls(&mut regs2, tls_va);
    }
    assert_eq!(
        kvm.run(vcpu, space, &mut regs2)
            .expect("non-null cs run #1"),
        Exit::Syscall
    );
    let (sel_cs, base_cs) = if is_gs {
        (regs2.gs, regs2.gs_base)
    } else {
        (regs2.fs, regs2.fs_base)
    };
    assert_eq!(sel_cs, USER_CS, "{seg_name}: selector after mov USER_CS");
    assert_eq!(base_cs, 0, "{seg_name}: base after mov USER_CS");

    assert_eq!(
        kvm.run(vcpu, space, &mut regs2)
            .expect("non-null ds run #2"),
        Exit::Syscall
    );
    let (sel_nn, base_nn) = if is_gs {
        (regs2.gs, regs2.gs_base)
    } else {
        (regs2.fs, regs2.fs_base)
    };
    assert_eq!(sel_nn, USER_DS, "{seg_name}: selector after mov USER_DS");
    assert_eq!(base_nn, 0, "{seg_name}: base after mov USER_DS");

    // Mutate the other base so the next run reloads sregs through `user_data_segment`.
    if is_gs {
        regs2.fs_base = tls_va;
    } else {
        regs2.gs_base = tls_va;
    }
    assert_eq!(
        kvm.run(vcpu, space, &mut regs2).expect("null clear run #3"),
        Exit::Syscall
    );
    assert_eq!(
        regs2.r12, USER_DS,
        "{seg_name}: guest readback of USER_DS after sregs reload"
    );
    let (sel_z, base_z) = if is_gs {
        (regs2.gs, regs2.gs_base)
    } else {
        (regs2.fs, regs2.fs_base)
    };
    assert_eq!(sel_z, 0, "{seg_name}: selector after clearing back to null");
    assert_eq!(base_z, 0, "{seg_name}: base after clearing back to null");

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space).expect("destroy space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_ring3_fs_gs_selector_load_readback() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    run_fs_or_gs_null_load_case(&kvm, &host, false);
    run_fs_or_gs_null_load_case(&kvm, &host, true);

    let kvm_no_sync = KvmPlatform::with_registry_without_sync_regs(host.registry())
        .expect("KvmPlatform::with_registry_without_sync_regs");
    assert!(!kvm_no_sync.has_sync_regs());
    run_fs_or_gs_null_load_case(&kvm_no_sync, &host, false);
    run_fs_or_gs_null_load_case(&kvm_no_sync, &host, true);
}

fn run_ds_es_case(kvm: &KvmPlatform, host: &LinuxHost, want_ds: u16, want_es: u16) {
    let backing = host.alloc_backing(3 * PAGE).expect("alloc backing");

    // 1. Load ds = want_ds, es = want_es; syscall #1
    // 2. Store to [rdi] (unmapped -> #PF(WRITE))
    // 3. After host maps [rdi] and changes fs_base (forcing sregs reload), read back ds/es via
    //    `mov ax, ds` / `mov bx, es` into r12/r13 and syscall #2.
    #[rustfmt::skip]
    let code: [u8; 45] = [
        0x66, 0xb8, want_ds as u8, (want_ds >> 8) as u8, // mov ax, want_ds
        0x8e, 0xd8, // mov ds, ax
        0x66, 0xb8, want_es as u8, (want_es >> 8) as u8, // mov ax, want_es
        0x8e, 0xc0, // mov es, ax
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05, // syscall #1
        0xc6, 0x07, 0x42, // mov byte ptr [rdi], 0x42 -> #PF(WRITE)
        0x31, 0xc0, // xor eax, eax
        0x66, 0x8c, 0xd8, // mov ax, ds
        0x49, 0x89, 0xc4, // mov r12, rax
        0x31, 0xc0, // xor eax, eax
        0x66, 0x8c, 0xc0, // mov ax, es
        0x49, 0x89, 0xc5, // mov r13, rax
        0xb8, 0x3c, 0x00, 0x00, 0x00, // mov eax, 60
        0x0f, 0x05, // syscall #2
    ];
    write_bytes(backing.base, 0, &code);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let stack_va = 0x0060_0000u64;
    let fault_va = 0x0070_0000u64;
    let tls_va = 0x0080_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(stack_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE - 8);
    regs.ds = if want_ds == USER_DS as u16 {
        0
    } else {
        USER_DS
    };
    regs.es = if want_es == USER_DS as u16 {
        0
    } else {
        USER_DS
    };
    regs.rdi = fault_va;

    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("syscall #1"),
        Exit::Syscall
    );
    assert_eq!(regs.ds, u64::from(want_ds), "ds on syscall #1");
    assert_eq!(regs.es, u64::from(want_es), "es on syscall #1");

    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("#PF"),
        Exit::Fault {
            addr: fault_va,
            access: Access::WRITE,
        }
    );
    assert_eq!(regs.ds, u64::from(want_ds), "ds on #PF exit");
    assert_eq!(regs.es, u64::from(want_es), "es on #PF exit");

    // Demand-map faulting page and change fs_base to force a full sregs reload.
    kvm.map(
        space,
        GuestRange::new(fault_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 2 * PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map fault page");
    regs.fs_base = tls_va;

    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("syscall #2"),
        Exit::Syscall
    );
    assert_eq!(
        regs.ds,
        u64::from(want_ds),
        "ds on syscall #2 after sregs reload"
    );
    assert_eq!(
        regs.es,
        u64::from(want_es),
        "es on syscall #2 after sregs reload"
    );
    assert_eq!(
        regs.r12,
        u64::from(want_ds),
        "guest `mov ax, ds` after sregs reload"
    );
    assert_eq!(
        regs.r13,
        u64::from(want_es),
        "guest `mov ax, es` after sregs reload"
    );

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space).expect("destroy space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_ring3_ds_es_readback_and_reload_persistence() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    // GDT index 5 (DPL 3 data): Ring-3 load succeeds for RPL 0..=3 (max(CPL, RPL) <= DPL) and preserves RPL.
    run_ds_es_case(&kvm, &host, 0, USER_CS as u16);
    run_ds_es_case(&kvm, &host, USER32_CS as u16, 0);
    run_ds_es_case(&kvm, &host, USER_DS as u16, 0x28);
    run_ds_es_case(&kvm, &host, 0x29, 0x2a);

    let kvm_no_sync = KvmPlatform::with_registry_without_sync_regs(host.registry())
        .expect("KvmPlatform::with_registry_without_sync_regs");
    assert!(!kvm_no_sync.has_sync_regs());
    run_ds_es_case(&kvm_no_sync, &host, 0, USER_CS as u16);
    run_ds_es_case(&kvm_no_sync, &host, USER32_CS as u16, 0);
    run_ds_es_case(&kvm_no_sync, &host, USER_DS as u16, 0x28);
    run_ds_es_case(&kvm_no_sync, &host, 0x29, 0x2a);
}

fn run_selector_sanitization_and_updates(kvm: &KvmPlatform, host: &LinuxHost) {
    let backing = host.alloc_backing(4 * PAGE).expect("alloc backing");
    let fs_sentinel = 0xfeed_face_cafe_beefu64;
    let gs_sentinel = 0x1234_5678_9abc_def0u64;
    write_u64(backing.base, PAGE, fs_sentinel);
    write_u64(backing.base, 2 * PAGE, gs_sentinel);

    // Code A (at code_va): read ds -> r12, es -> r13, fs -> r14, gs -> r15; syscall #1.
    #[rustfmt::skip]
    let read_segs_code: [u8; 43] = [
        0x31, 0xc0, 0x66, 0x8c, 0xd8, 0x49, 0x89, 0xc4, // xor eax,eax; mov ax,ds; mov r12,rax
        0x31, 0xc0, 0x66, 0x8c, 0xc0, 0x49, 0x89, 0xc5, // xor eax,eax; mov ax,es; mov r13,rax
        0x31, 0xc0, 0x66, 0x8c, 0xe0, 0x49, 0x89, 0xc6, // xor eax,eax; mov ax,fs; mov r14,rax
        0x31, 0xc0, 0x66, 0x8c, 0xe8, 0x49, 0x89, 0xc7, // xor eax,eax; mov ax,gs; mov r15,rax
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05, // syscall
        0x90, 0x90, 0x90, 0x90,
    ];
    write_bytes(backing.base, 0, &read_segs_code);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let tls_fs_va = 0x0050_0000u64;
    let tls_gs_va = 0x0051_0000u64;
    let stack_va = 0x0060_0000u64;

    for (i, (va, prot)) in [
        (code_va, Prot::READ.union(Prot::EXEC)),
        (tls_fs_va, Prot::READ.union(Prot::WRITE)),
        (tls_gs_va, Prot::READ.union(Prot::WRITE)),
        (stack_va, Prot::READ.union(Prot::WRITE)),
    ]
    .into_iter()
    .enumerate()
    {
        kvm.map(
            space,
            GuestRange::new(va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: (i as u64) * PAGE_SIZE,
                len: PAGE_SIZE,
            }),
            prot,
        )
        .expect("map");
    }

    let base_regs = {
        let mut r = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE - 8);
        X86_64::set_tls(&mut r, tls_fs_va);
        r.gs_base = tls_gs_va;
        r.ds = USER_CS;
        r.es = USER32_CS;
        r
    };

    // GDT index 5 (DPL 3 data): Ring-3 load succeeds for RPL 0..=3 (max(CPL, RPL) <= DPL) and preserves RPL.
    for &sel in &[0x28u64, 0x29, 0x2a, USER_DS] {
        for field in 0..4 {
            let mut r = base_regs;
            match field {
                0 => r.ds = sel,
                1 => r.es = sel,
                2 => r.fs = sel,
                _ => r.gs = sel,
            }
            assert_eq!(
                kvm.run(vcpu, space, &mut r)
                    .expect("valid index-5 selector must survive load"),
                Exit::Syscall,
                "valid selector {sel:#x} in field {field}"
            );
            let want_ds = if field == 0 { sel } else { USER_CS };
            let want_es = if field == 1 { sel } else { USER32_CS };
            let want_fs = if field == 2 { sel } else { 0 };
            let want_gs = if field == 3 { sel } else { 0 };
            assert_eq!(r.ds, want_ds, "valid {sel:#x} field {field}: regs.ds");
            assert_eq!(r.es, want_es, "valid {sel:#x} field {field}: regs.es");
            assert_eq!(r.fs, want_fs, "valid {sel:#x} field {field}: regs.fs");
            assert_eq!(r.gs, want_gs, "valid {sel:#x} field {field}: regs.gs");
            assert_eq!(r.r12, want_ds, "valid {sel:#x} field {field}: guest ds");
            assert_eq!(r.r13, want_es, "valid {sel:#x} field {field}: guest es");
            assert_eq!(r.r14, want_fs, "valid {sel:#x} field {field}: guest fs");
            assert_eq!(r.r15, want_gs, "valid {sel:#x} field {field}: guest gs");
            assert_eq!(
                r.fs_base, tls_fs_va,
                "valid {sel:#x} field {field}: regs.fs_base"
            );
            assert_eq!(
                r.gs_base, tls_gs_va,
                "valid {sel:#x} field {field}: regs.gs_base"
            );
        }
    }

    // Selectors Ring 3 could not load must fall back to null (selector 0, base 0),
    // matching Linux `loadsegment` `#GP` fixup, without returning an error.
    let bad_selectors: &[u64] = &[
        0x04,       // LDT (TI=1)
        0x08,       // KERNEL_CS (DPL=0)
        0x0b,       // KERNEL_CS with RPL=3 (DPL=0)
        0x10,       // KERNEL_DS (DPL=0)
        0x13,       // KERNEL_DS with RPL=3 (DPL=0)
        0x18,       // Unused not-present entry
        0x38,       // TSS (S=0)
        0x3b,       // TSS with RPL=3 (S=0)
        0x48,       // Past GDT limit
        0x0100,     // Out of range
        1u64 << 16, // Non-zero upper bits
        u64::MAX,
    ];
    for &bad in bad_selectors {
        for field in 0..4 {
            let mut r = base_regs;
            match field {
                0 => r.ds = bad,
                1 => r.es = bad,
                2 => r.fs = bad,
                _ => r.gs = bad,
            }
            assert_eq!(
                kvm.run(vcpu, space, &mut r)
                    .expect("bad selector must sanitize rather than error"),
                Exit::Syscall,
                "bad selector {bad:#x} in field {field}"
            );
            let want_ds = if field == 0 { 0 } else { USER_CS };
            let want_es = if field == 1 { 0 } else { USER32_CS };
            let want_fs_base = if field == 2 { 0 } else { tls_fs_va };
            let want_gs_base = if field == 3 { 0 } else { tls_gs_va };
            assert_eq!(r.ds, want_ds, "bad {bad:#x} field {field}: regs.ds");
            assert_eq!(r.es, want_es, "bad {bad:#x} field {field}: regs.es");
            assert_eq!(r.fs, 0, "bad {bad:#x} field {field}: regs.fs");
            assert_eq!(r.gs, 0, "bad {bad:#x} field {field}: regs.gs");
            assert_eq!(r.r12, want_ds, "bad {bad:#x} field {field}: guest ds");
            assert_eq!(r.r13, want_es, "bad {bad:#x} field {field}: guest es");
            assert_eq!(r.r14, 0, "bad {bad:#x} field {field}: guest fs");
            assert_eq!(r.r15, 0, "bad {bad:#x} field {field}: guest gs");
            assert_eq!(
                r.fs_base, want_fs_base,
                "bad {bad:#x} field {field}: regs.fs_base"
            );
            assert_eq!(
                r.gs_base, want_gs_base,
                "bad {bad:#x} field {field}: regs.gs_base"
            );
        }
    }

    // Valid run after sanitization: guest zeroes fs (clearing FS.base), then caller restores
    // the original `tls_fs_va` (cache must notice hardware diverged) and updates ds/es.
    #[rustfmt::skip]
    let update_code: [u8; 56] = [
        0x31, 0xc0, // xor eax, eax
        0x8e, 0xe0, // mov fs, ax (null: clears FS.base on Intel)
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05, // syscall #1
        0x31, 0xc0, 0x66, 0x8c, 0xd8, 0x49, 0x89, 0xc4, // ds -> r12
        0x31, 0xc0, 0x66, 0x8c, 0xc0, 0x49, 0x89, 0xc5, // es -> r13
        0x64, 0x4c, 0x8b, 0x34, 0x25, 0x00, 0x00, 0x00, 0x00, // mov r14, fs:[0]
        0x65, 0x4c, 0x8b, 0x3c, 0x25, 0x00, 0x00, 0x00, 0x00, // mov r15, gs:[0]
        0xb8, 0x3c, 0x00, 0x00, 0x00, // mov eax, 60
        0x0f, 0x05, // syscall #2
        0x90, 0x90, 0x90, 0x90,
    ];
    write_bytes(backing.base, 0, &update_code);

    let mut regs = base_regs;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("syscall #1"),
        Exit::Syscall
    );
    regs.fs_base = tls_fs_va;
    regs.ds = USER_CS;
    regs.es = USER32_CS;

    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("syscall #2"),
        Exit::Syscall
    );
    assert_eq!(regs.r12, USER_CS, "guest must see caller-updated ds");
    assert_eq!(regs.r13, USER32_CS, "guest must see caller-updated es");
    assert_eq!(
        regs.r14, fs_sentinel,
        "guest must see reloaded fs_base after null mov"
    );
    assert_eq!(regs.r15, gs_sentinel, "guest must see preserved gs_base");
    assert_eq!(regs.ds, USER_CS);
    assert_eq!(regs.es, USER32_CS);
    assert_eq!(regs.fs_base, tls_fs_va);
    assert_eq!(regs.gs_base, tls_gs_va);

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space).expect("destroy space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_segment_selector_validation_and_caller_updates() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    run_selector_sanitization_and_updates(&kvm, &host);

    let kvm_no_sync = KvmPlatform::with_registry_without_sync_regs(host.registry())
        .expect("KvmPlatform::with_registry_without_sync_regs");
    assert!(!kvm_no_sync.has_sync_regs());
    run_selector_sanitization_and_updates(&kvm_no_sync, &host);
}

// ---------------------------------------------------------------------------
// Platform::reset_vcpu acceptance tests (x86-64 KVM)
// ---------------------------------------------------------------------------

mod reset_vcpu_helpers {
    use super::*;
    use rvisor_kernel_core::SpaceId;

    pub const CODE_VA: u64 = 0x0000_0000_0040_0000;
    pub const STACK_VA: u64 = 0x0000_0000_0050_0000;
    pub const STACK_TOP: u64 = STACK_VA + PAGE_SIZE - 8;
    pub const OUT_VA: u64 = 0x0000_0000_0060_0000;
    pub const TLS_FS_VA: u64 = 0x0000_0000_0070_0000;
    pub const TLS_GS_VA: u64 = 0x0000_0000_0071_0000;

    /// `mov eax, 39 (SYS_getpid); syscall`
    pub const CODE_GETPID: [u8; 7] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];

    /// Task A: load `ds = USER_CS (0x33)`, `es = USER32_CS (0x23)`, null `fs`/`gs`
    /// (clearing hardware `FS.base`/`GS.base`), set `DF=1` and `AC=1`, then `syscall`.
    #[rustfmt::skip]
    pub const CODE_TASK_A: [u8; 36] = [
        0x66, 0xb8, 0x33, 0x00,             // mov ax, 0x33 (USER_CS)
        0x8e, 0xd8,                         // mov ds, ax
        0x66, 0xb8, 0x23, 0x00,             // mov ax, 0x23 (USER32_CS)
        0x8e, 0xc0,                         // mov es, ax
        0x31, 0xc0,                         // xor eax, eax
        0x8e, 0xe0,                         // mov fs, ax (null -> clears FS.base)
        0x8e, 0xe8,                         // mov gs, ax (null -> clears GS.base)
        0xfd,                               // std (DF=1)
        0x9c,                               // pushfq
        0x48, 0x81, 0x0c, 0x24, 0x00, 0x00, 0x04, 0x00, // or qword ptr [rsp], 0x40000 (AC=1)
        0x9d,                               // popfq
        0xb8, 0x27, 0x00, 0x00, 0x00,       // mov eax, 39 (SYS_getpid)
        0x0f, 0x05,                         // syscall
    ];

    /// Task B: store all 16 GPRs, RFLAGS, DS/ES/FS/GS selectors, and `fs:[0]`/`gs:[0]`
    /// into `[rdi + 0x00 .. 0xb8)` before modifying any register, then `syscall`.
    #[rustfmt::skip]
    pub const CODE_TASK_B_PROBE: [u8; 159] = [
        0x48, 0x89, 0x07,                   // mov [rdi+0x00], rax
        0x48, 0x89, 0x5f, 0x08,             // mov [rdi+0x08], rbx
        0x48, 0x89, 0x4f, 0x10,             // mov [rdi+0x10], rcx
        0x48, 0x89, 0x57, 0x18,             // mov [rdi+0x18], rdx
        0x48, 0x89, 0x77, 0x20,             // mov [rdi+0x20], rsi
        0x48, 0x89, 0x7f, 0x28,             // mov [rdi+0x28], rdi
        0x48, 0x89, 0x6f, 0x30,             // mov [rdi+0x30], rbp
        0x48, 0x89, 0x67, 0x38,             // mov [rdi+0x38], rsp
        0x4c, 0x89, 0x47, 0x40,             // mov [rdi+0x40], r8
        0x4c, 0x89, 0x4f, 0x48,             // mov [rdi+0x48], r9
        0x4c, 0x89, 0x57, 0x50,             // mov [rdi+0x50], r10
        0x4c, 0x89, 0x5f, 0x58,             // mov [rdi+0x58], r11
        0x4c, 0x89, 0x67, 0x60,             // mov [rdi+0x60], r12
        0x4c, 0x89, 0x6f, 0x68,             // mov [rdi+0x68], r13
        0x4c, 0x89, 0x77, 0x70,             // mov [rdi+0x70], r14
        0x4c, 0x89, 0x7f, 0x78,             // mov [rdi+0x78], r15
        0x9c,                               // pushfq
        0x58,                               // pop rax
        0x48, 0x89, 0x87, 0x80, 0x00, 0x00, 0x00, // mov [rdi+0x80], rax (RFLAGS)
        0x31, 0xc0, 0x66, 0x8c, 0xd8, 0x48, 0x89, 0x87, 0x88, 0x00, 0x00, 0x00, // ds -> +0x88
        0x31, 0xc0, 0x66, 0x8c, 0xc0, 0x48, 0x89, 0x87, 0x90, 0x00, 0x00, 0x00, // es -> +0x90
        0x31, 0xc0, 0x66, 0x8c, 0xe0, 0x48, 0x89, 0x87, 0x98, 0x00, 0x00, 0x00, // fs -> +0x98
        0x31, 0xc0, 0x66, 0x8c, 0xe8, 0x48, 0x89, 0x87, 0xa0, 0x00, 0x00, 0x00, // gs -> +0xa0
        0x64, 0x48, 0x8b, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, // mov rax, fs:[0]
        0x48, 0x89, 0x87, 0xa8, 0x00, 0x00, 0x00, // fs:[0] -> +0xa8
        0x65, 0x48, 0x8b, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, // mov rax, gs:[0]
        0x48, 0x89, 0x87, 0xb0, 0x00, 0x00, 0x00, // gs:[0] -> +0xb0
        0xb8, 0x27, 0x00, 0x00, 0x00,       // mov eax, 39 (SYS_getpid)
        0x0f, 0x05,                         // syscall
    ];

    /// `paddq xmm0, xmm1; movdqa xmm2, xmm0; paddq xmm2, xmm1; mov eax, 39; syscall`
    pub const CODE_FP_ADD: [u8; 19] = [
        0x66, 0x0f, 0xd4, 0xc1, // paddq xmm0, xmm1
        0x66, 0x0f, 0x6f, 0xd0, // movdqa xmm2, xmm0
        0x66, 0x0f, 0xd4, 0xd1, // paddq xmm2, xmm1
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05, // syscall
    ];

    pub fn map_region(
        plat: &dyn Platform,
        space: SpaceId,
        va: u64,
        region: RegionId,
        offset: u64,
        prot: Prot,
    ) {
        plat.map(
            space,
            GuestRange::new(va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region,
                offset,
                len: PAGE_SIZE,
            }),
            prot,
        )
        .expect("Platform::map");
    }

    pub fn make_fp(base: u64, xmm0: [u64; 2], xmm1: [u64; 2], mxcsr: u32) -> FpState {
        let mut fp = FpState::default();
        for (i, slot) in fp.xmm_space.iter_mut().enumerate() {
            *slot = [
                base.wrapping_add((i as u64) * 3 + 1),
                base.wrapping_add((i as u64) * 5 + 2),
            ];
        }
        fp.xmm_space[0] = xmm0;
        fp.xmm_space[1] = xmm1;
        fp.mxcsr = mxcsr;
        fp
    }
}

fn run_kvm_reset_unknown_never_ran_and_reuse(kvm: &KvmPlatform, host: &LinuxHost) {
    use reset_vcpu_helpers::{CODE_GETPID, CODE_VA, STACK_TOP, map_region};

    let plat: &dyn Platform = kvm;
    assert_eq!(
        plat.reset_vcpu(VcpuId(999_999)),
        Err(PlatformError::InvalidArgument)
    );

    let space_a = plat.new_address_space().expect("space_a");
    let space_b = plat.new_address_space().expect("space_b");
    let code_reg = host.alloc_backing(PAGE).expect("code backing");
    write_bytes(code_reg.base, 0, &CODE_GETPID);
    map_region(
        plat,
        space_a,
        CODE_VA,
        code_reg.id,
        0,
        Prot::READ.union(Prot::EXEC),
    );
    map_region(
        plat,
        space_b,
        CODE_VA,
        code_reg.id,
        0,
        Prot::READ.union(Prot::EXEC),
    );

    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(201),
            cpu_features: kvm.host_cpu_features(),
        })
        .expect("new_vcpu");

    // Resetting a vCPU that never ran succeeds and keeps it runnable with the same id.
    plat.reset_vcpu(vcpu).expect("reset never-ran vcpu");

    for (space, seed) in [(space_a, 1u64), (space_b, 2), (space_a, 3)] {
        let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
        regs.rbx = 0x1111_0000 | seed;
        regs.r12 = 0x2222_0000 | seed;
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.orig_rax, syscall::SYS_GETPID);
        assert_eq!(regs.rip, CODE_VA + CODE_GETPID.len() as u64);
        assert_eq!(regs.rbx, 0x1111_0000 | seed);
        assert_eq!(regs.r12, 0x2222_0000 | seed);
        plat.reset_vcpu(vcpu).expect("reset after run");
    }

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    assert_eq!(
        plat.reset_vcpu(vcpu),
        Err(PlatformError::InvalidArgument),
        "reset_vcpu must refuse destroyed id"
    );

    plat.destroy_address_space(space_b)
        .expect("destroy space_b");
    plat.destroy_address_space(space_a)
        .expect("destroy space_a");
    host.release_region(code_reg.id).expect("release code");
}

#[test]
fn kvm_x86_64_reset_vcpu_unknown_destroyed_never_ran_and_reuse() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    run_kvm_reset_unknown_never_ran_and_reuse(&kvm, &host);

    let kvm_no_sync = KvmPlatform::with_registry_without_sync_regs(host.registry())
        .expect("KvmPlatform::with_registry_without_sync_regs");
    run_kvm_reset_unknown_never_ran_and_reuse(&kvm_no_sync, &host);
}

fn run_kvm_reset_clears_latched_kick(kvm: &KvmPlatform, host: &LinuxHost) {
    use reset_vcpu_helpers::{CODE_GETPID, CODE_VA, STACK_TOP, map_region};

    let plat: &dyn Platform = kvm;
    let space = plat.new_address_space().expect("space");
    let code_reg = host.alloc_backing(PAGE).expect("code backing");
    write_bytes(code_reg.base, 0, &CODE_GETPID);
    map_region(
        plat,
        space,
        CODE_VA,
        code_reg.id,
        0,
        Prot::READ.union(Prot::EXEC),
    );

    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);

    // Control: without reset_vcpu, a latched kick interrupts the next run.
    plat.kick(vcpu).expect("control kick");
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Kicked));
    assert_eq!(regs.rip, CODE_VA);

    // Latched kick before first guest execution is cleared by reset_vcpu.
    plat.kick(vcpu).expect("pre-kick 1");
    plat.reset_vcpu(vcpu).expect("reset clears kick 1");
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.orig_rax, syscall::SYS_GETPID);

    // Latched kick after a guest run is cleared by reset_vcpu.
    regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    plat.kick(vcpu).expect("pre-kick 2");
    plat.reset_vcpu(vcpu).expect("reset clears kick 2");
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.orig_rax, syscall::SYS_GETPID);

    // A kick after reset_vcpu still latches normally.
    regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    plat.kick(vcpu).expect("post-reset kick");
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Kicked));

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space).expect("destroy space");
    host.release_region(code_reg.id).expect("release code");
}

#[test]
fn kvm_x86_64_reset_vcpu_clears_latched_kick() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    run_kvm_reset_clears_latched_kick(&kvm, &host);

    let kvm_no_sync = KvmPlatform::with_registry_without_sync_regs(host.registry())
        .expect("KvmPlatform::with_registry_without_sync_regs");
    run_kvm_reset_clears_latched_kick(&kvm_no_sync, &host);
}

fn run_kvm_reset_nothing_crosses(kvm: &KvmPlatform, host: &LinuxHost) {
    use reset_vcpu_helpers::{
        CODE_TASK_A, CODE_TASK_B_PROBE, CODE_VA, OUT_VA, STACK_TOP, STACK_VA, TLS_FS_VA, TLS_GS_VA,
        map_region,
    };

    let plat: &dyn Platform = kvm;
    let space_a = plat.new_address_space().expect("space_a");
    let space_b = plat.new_address_space().expect("space_b");

    // 5 pages per space: code, stack, out_buf, tls_fs, tls_gs.
    let reg_a = host.alloc_backing(5 * PAGE).expect("reg_a");
    let reg_b = host.alloc_backing(5 * PAGE).expect("reg_b");
    write_bytes(reg_a.base, 0, &CODE_TASK_A);
    write_bytes(reg_b.base, 0, &CODE_TASK_B_PROBE);

    let fs_a = 0xaaaa_1111_2222_3333u64;
    let gs_a = 0xaaaa_4444_5555_6666u64;
    let fs_b = 0xbbbb_7777_8888_9999u64;
    let gs_b = 0xbbbb_cafe_babe_1234u64;
    write_bytes(reg_a.base, 3 * PAGE, &fs_a.to_le_bytes());
    write_bytes(reg_a.base, 4 * PAGE, &gs_a.to_le_bytes());
    write_bytes(reg_b.base, 3 * PAGE, &fs_b.to_le_bytes());
    write_bytes(reg_b.base, 4 * PAGE, &gs_b.to_le_bytes());

    let rw = Prot::READ.union(Prot::WRITE);
    let rx = Prot::READ.union(Prot::EXEC);
    for (space, reg_id) in [(space_a, reg_a.id), (space_b, reg_b.id)] {
        map_region(plat, space, CODE_VA, reg_id, 0, rx);
        map_region(plat, space, STACK_VA, reg_id, PAGE_SIZE, rw);
        map_region(plat, space, OUT_VA, reg_id, 2 * PAGE_SIZE, rw);
        map_region(plat, space, TLS_FS_VA, reg_id, 3 * PAGE_SIZE, rw);
        map_region(plat, space, TLS_GS_VA, reg_id, 4 * PAGE_SIZE, rw);
    }

    let make_b_regs = || {
        let mut r = X86_64::init_user_regs(CODE_VA, STACK_TOP);
        r.rax = 0x0101_0101_0101_0101;
        r.rbx = 0x0202_0202_0202_0202;
        r.rcx = 0x0303_0303_0303_0303;
        r.rdx = 0x0404_0404_0404_0404;
        r.rsi = 0x0505_0505_0505_0505;
        r.rdi = OUT_VA;
        r.rbp = 0x0606_0606_0606_0606;
        r.r8 = 0x0808_0808_0808_0808;
        r.r9 = 0x0909_0909_0909_0909;
        r.r10 = 0x0a0a_0a0a_0a0a_0a0a;
        r.r11 = 0x0b0b_0b0b_0b0b_0b0b;
        r.r12 = 0x0c0c_0c0c_0c0c_0c0c;
        r.r13 = 0x0d0d_0d0d_0d0d_0d0d;
        r.r14 = 0x0e0e_0e0e_0e0e_0e0e;
        r.r15 = 0x0f0f_0f0f_0f0f_0f0f;
        r.fs_base = TLS_FS_VA;
        r.gs_base = TLS_GS_VA;
        r
    };

    // Baseline from a brand-new vCPU running Task B in space_b.
    let fresh_vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("fresh vcpu");
    let mut fresh_regs = make_b_regs();
    assert_eq!(
        plat.run(fresh_vcpu, space_b, &mut fresh_regs),
        Ok(Exit::Syscall)
    );
    let mut expected_words = [0u64; 23];
    for (i, slot) in expected_words.iter_mut().enumerate() {
        *slot = read_u64(reg_b.base, 2 * PAGE + i * 8);
    }
    plat.destroy_vcpu(fresh_vcpu).expect("destroy fresh vcpu");

    // Task A runs on `vcpu` in space_a with distinctive GPRs, segments, DF, AC, and single-step #DB.
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
    let mut regs_a = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    regs_a.rax = 0xaaaa_0000_0000_0001;
    regs_a.rbx = 0xaaaa_0000_0000_0002;
    regs_a.rcx = 0xaaaa_0000_0000_0003;
    regs_a.rdx = 0xaaaa_0000_0000_0004;
    regs_a.rsi = 0xaaaa_0000_0000_0005;
    regs_a.rdi = 0xaaaa_0000_0000_0006;
    regs_a.rbp = 0xaaaa_0000_0000_0007;
    regs_a.r8 = 0xaaaa_0000_0000_0008;
    regs_a.r9 = 0xaaaa_0000_0000_0009;
    regs_a.r10 = 0xaaaa_0000_0000_000a;
    regs_a.r11 = 0xaaaa_0000_0000_000b;
    regs_a.r12 = 0xaaaa_0000_0000_000c;
    regs_a.r13 = 0xaaaa_0000_0000_000d;
    regs_a.r14 = 0xaaaa_0000_0000_000e;
    regs_a.r15 = 0xaaaa_0000_0000_000f;
    regs_a.fs_base = TLS_FS_VA;
    regs_a.gs_base = TLS_GS_VA;
    regs_a.ds = USER_DS;
    regs_a.es = USER_DS;
    regs_a.eflags |= eflags::TF | eflags::CF | eflags::ZF | eflags::OF;

    // First instruction with TF=1 triggers #DB (sets DR6.BS in hardware).
    let step_exit = plat.run(vcpu, space_a, &mut regs_a).expect("task A step");
    assert_eq!(
        step_exit,
        Exit::Signal(SignalInfo {
            signo: SIGTRAP,
            code: 2, // TRAP_TRACE
            addr: CODE_VA + 4,
        })
    );
    regs_a.eflags &= !eflags::TF;
    assert_eq!(plat.run(vcpu, space_a, &mut regs_a), Ok(Exit::Syscall));
    assert_eq!(regs_a.ds, USER_CS);
    assert_eq!(regs_a.es, USER32_CS);
    assert_eq!(regs_a.fs, 0);
    assert_eq!(regs_a.gs, 0);
    assert_eq!(regs_a.fs_base, 0);
    assert_eq!(regs_a.gs_base, 0);
    assert_ne!(regs_a.eflags & eflags::DF, 0, "Task A must have set DF");
    assert_ne!(regs_a.eflags & eflags::AC, 0, "Task A must have set AC");

    // Reset vCPU and run Task B in space_b.
    plat.reset_vcpu(vcpu).expect("reset_vcpu");
    write_bytes(reg_b.base, 2 * PAGE, &[0u8; 23 * 8]);
    let mut regs_b = make_b_regs();
    assert_eq!(plat.run(vcpu, space_b, &mut regs_b), Ok(Exit::Syscall));

    let labels = [
        "rax", "rbx", "rcx", "rdx", "rsi", "rdi", "rbp", "rsp", "r8", "r9", "r10", "r11", "r12",
        "r13", "r14", "r15", "rflags", "ds", "es", "fs", "gs", "fs:[0]", "gs:[0]",
    ];
    for (i, label) in labels.iter().enumerate() {
        let got = read_u64(reg_b.base, 2 * PAGE + i * 8);
        assert_eq!(
            got, expected_words[i],
            "Task B observed stale {label}: got={got:#x} expected={:#x}",
            expected_words[i]
        );
    }
    assert_eq!(
        read_u64(reg_b.base, 2 * PAGE + 16 * 8) & (eflags::DF | eflags::AC | eflags::TF),
        0
    );
    assert_eq!(read_u64(reg_b.base, 2 * PAGE + 21 * 8), fs_b);
    assert_eq!(read_u64(reg_b.base, 2 * PAGE + 22 * 8), gs_b);

    // Same-space #1693 stale-base case: Task A zeroes FS/GS in space_a, reset, Task B runs
    // in space_a with the same TLS_FS_VA/TLS_GS_VA bases and reads them back from Ring 3.
    write_bytes(reg_a.base, 0, &CODE_TASK_A);
    let mut regs_a2 = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    regs_a2.fs_base = TLS_FS_VA;
    regs_a2.gs_base = TLS_GS_VA;
    assert_eq!(plat.run(vcpu, space_a, &mut regs_a2), Ok(Exit::Syscall));
    plat.reset_vcpu(vcpu).expect("reset_vcpu same-space");

    write_bytes(reg_a.base, 0, &CODE_TASK_B_PROBE);
    write_bytes(reg_a.base, 2 * PAGE, &[0u8; 23 * 8]);
    let mut regs_b_same = make_b_regs();
    assert_eq!(plat.run(vcpu, space_a, &mut regs_b_same), Ok(Exit::Syscall));
    assert_eq!(read_u64(reg_a.base, 2 * PAGE + 17 * 8), 0, "same-space ds");
    assert_eq!(read_u64(reg_a.base, 2 * PAGE + 18 * 8), 0, "same-space es");
    assert_eq!(
        read_u64(reg_a.base, 2 * PAGE + 21 * 8),
        fs_a,
        "same-space fs:[0]"
    );
    assert_eq!(
        read_u64(reg_a.base, 2 * PAGE + 22 * 8),
        gs_a,
        "same-space gs:[0]"
    );

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space_b)
        .expect("destroy space_b");
    plat.destroy_address_space(space_a)
        .expect("destroy space_a");
    host.release_region(reg_b.id).expect("release reg_b");
    host.release_region(reg_a.id).expect("release reg_a");
}

#[test]
fn kvm_x86_64_reset_vcpu_nothing_crosses() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    run_kvm_reset_nothing_crosses(&kvm, &host);

    let kvm_no_sync = KvmPlatform::with_registry_without_sync_regs(host.registry())
        .expect("KvmPlatform::with_registry_without_sync_regs");
    run_kvm_reset_nothing_crosses(&kvm_no_sync, &host);
}

#[test]
fn kvm_x86_64_reset_vcpu_destroys_previous_space_and_runs_in_another() {
    use reset_vcpu_helpers::{CODE_GETPID, CODE_VA, STACK_TOP, map_region};

    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let plat: &dyn Platform = &kvm;

    let space_a = plat.new_address_space().expect("space_a");
    let space_b = plat.new_address_space().expect("space_b");
    let code_reg = host.alloc_backing(PAGE).expect("code backing");
    write_bytes(code_reg.base, 0, &CODE_GETPID);
    map_region(
        plat,
        space_a,
        CODE_VA,
        code_reg.id,
        0,
        Prot::READ.union(Prot::EXEC),
    );
    map_region(
        plat,
        space_b,
        CODE_VA,
        code_reg.id,
        0,
        Prot::READ.union(Prot::EXEC),
    );

    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(plat.run(vcpu, space_a, &mut regs), Ok(Exit::Syscall));

    plat.reset_vcpu(vcpu).expect("reset_vcpu");
    plat.destroy_address_space(space_a)
        .expect("destroy space_a");

    let mut regs_b = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(plat.run(vcpu, space_b, &mut regs_b), Ok(Exit::Syscall));
    assert_eq!(regs_b.orig_rax, syscall::SYS_GETPID);

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space_b)
        .expect("destroy space_b");
    host.release_region(code_reg.id).expect("release code");
}

#[test]
fn kvm_x86_64_reset_vcpu_fp_isolation_across_spaces() {
    use reset_vcpu_helpers::{CODE_FP_ADD, CODE_VA, STACK_TOP, make_fp, map_region};

    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let plat: &dyn Platform = &kvm;

    let space_a = plat.new_address_space().expect("space_a");
    let space_b = plat.new_address_space().expect("space_b");
    let code_reg = host.alloc_backing(PAGE).expect("code backing");
    write_bytes(code_reg.base, 0, &CODE_FP_ADD);
    map_region(
        plat,
        space_a,
        CODE_VA,
        code_reg.id,
        0,
        Prot::READ.union(Prot::EXEC),
    );
    map_region(
        plat,
        space_b,
        CODE_VA,
        code_reg.id,
        0,
        Prot::READ.union(Prot::EXEC),
    );

    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let fp_size = plat.caps().fp_state.size as usize;
    let mut out = vec![0u8; fp_size];

    // 1. Run in A with FP image X.
    let fp_x = make_fp(0xaaaa_0000, [100, 200], [300, 400], 0x1f80);
    plat.set_fp_state(vcpu, &fp_state_to_image(&kvm, &fp_x))
        .expect("set fp X");
    let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(plat.run(vcpu, space_a, &mut regs), Ok(Exit::Syscall));

    // 2. Reset, set Y, run in B then directly in A (no intervening get_fp_state).
    plat.reset_vcpu(vcpu).expect("reset_vcpu 1");
    let fp_y = make_fp(0xbbbb_0000, [10, 20], [30, 40], 0x3f80);
    plat.set_fp_state(vcpu, &fp_state_to_image(&kvm, &fp_y))
        .expect("set fp Y");
    regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(plat.run(vcpu, space_b, &mut regs), Ok(Exit::Syscall));
    regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(plat.run(vcpu, space_a, &mut regs), Ok(Exit::Syscall));

    plat.get_fp_state(vcpu, &mut out)
        .expect("get fp after B->A");
    let got = fp_state_from_image(&out);
    assert_eq!(got.xmm_space[0], [70, 100]);
    assert_eq!(got.xmm_space[2], [100, 140]);
    for i in [1usize].into_iter().chain(3..16) {
        assert_eq!(got.xmm_space[i], fp_y.xmm_space[i], "xmm{i} mismatch");
    }
    assert_eq!(got.mxcsr, fp_y.mxcsr);

    // 3. Reset, destroy A, get_fp_state + set_fp_state + run in B must succeed.
    plat.reset_vcpu(vcpu).expect("reset_vcpu 2");
    plat.destroy_address_space(space_a)
        .expect("destroy space_a");
    plat.get_fp_state(vcpu, &mut out)
        .expect("get_fp_state after destroy A");
    let fp_y2 = make_fp(0xcccc_0000, [1, 2], [3, 4], 0x1f80);
    plat.set_fp_state(vcpu, &fp_state_to_image(&kvm, &fp_y2))
        .expect("set fp Y2");
    regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(plat.run(vcpu, space_b, &mut regs), Ok(Exit::Syscall));
    plat.get_fp_state(vcpu, &mut out).expect("get fp after B");
    let got2 = fp_state_from_image(&out);
    assert_eq!(got2.xmm_space[0], [4, 6]);
    assert_eq!(got2.xmm_space[2], [7, 10]);
    assert_eq!(got2.xmm_space[15], fp_y2.xmm_space[15]);

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space_b)
        .expect("destroy space_b");
    host.release_region(code_reg.id).expect("release code");
}

#[test]
fn kvm_x86_64_reset_vcpu_reuse_200_no_thread_or_fd_leak() {
    use reset_vcpu_helpers::{CODE_GETPID, CODE_VA, STACK_TOP, map_region};

    const HELPER_ENV: &str = "RVISOR_KVM_RESET_LEAK_HELPER";
    const DEADLINE_SECS: u64 = 60;

    if std::env::var_os(HELPER_ENV).is_none() {
        struct ChildGuard(Option<std::process::Child>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if let Some(mut c) = self.0.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }
        let exe = std::env::current_exe().expect("current_exe");
        let child = std::process::Command::new(exe)
            .env(HELPER_ENV, "1")
            .args([
                "--exact",
                "kvm_x86_64_reset_vcpu_reuse_200_no_thread_or_fd_leak",
                "--test-threads=1",
                "--nocapture",
            ])
            .spawn()
            .expect("spawn isolated helper");
        let mut guard = ChildGuard(Some(child));
        let deadline = Instant::now() + Duration::from_secs(DEADLINE_SECS);
        let status = loop {
            if let Some(st) = guard
                .0
                .as_mut()
                .expect("child")
                .try_wait()
                .expect("try_wait")
            {
                guard.0 = None;
                break st;
            }
            assert!(
                Instant::now() < deadline,
                "isolated leak-check helper timed out after {DEADLINE_SECS}s"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(
            status.success(),
            "isolated leak-check helper failed: {status}"
        );
        return;
    }

    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let plat: &dyn Platform = &kvm;

    let count_dir = |path: &str| -> usize {
        fs::read_dir(path)
            .expect("read_dir")
            .filter_map(Result::ok)
            .count()
    };

    let space_a = plat.new_address_space().expect("space_a");
    let space_b = plat.new_address_space().expect("space_b");
    let code_reg = host.alloc_backing(PAGE).expect("code backing");
    write_bytes(code_reg.base, 0, &CODE_GETPID);
    map_region(
        plat,
        space_a,
        CODE_VA,
        code_reg.id,
        0,
        Prot::READ.union(Prot::EXEC),
    );
    map_region(
        plat,
        space_b,
        CODE_VA,
        code_reg.id,
        0,
        Prot::READ.union(Prot::EXEC),
    );

    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let init_fp = fp_state_to_image(&kvm, &FpState::default());

    // Warm up both spaces before snapshotting /proc/self/{task,fd}.
    for space in [space_a, space_b] {
        plat.set_fp_state(vcpu, &init_fp).expect("warmup set_fp");
        let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        plat.reset_vcpu(vcpu).expect("warmup reset");
    }

    let tasks_before = count_dir("/proc/self/task");
    let fds_before = count_dir("/proc/self/fd");
    let deadline = Instant::now() + Duration::from_secs(DEADLINE_SECS);

    for i in 0..200u64 {
        assert!(
            Instant::now() < deadline,
            "200-iter reuse loop exceeded {DEADLINE_SECS}s at iter {i}"
        );
        let space = if i % 2 == 0 { space_a } else { space_b };
        plat.set_fp_state(vcpu, &init_fp).expect("set_fp");
        let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
        regs.rbx = 0x5500 + i;
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.orig_rax, syscall::SYS_GETPID);
        assert_eq!(regs.rbx, 0x5500 + i);
        plat.reset_vcpu(vcpu).expect("reset_vcpu");
    }

    let tasks_after = count_dir("/proc/self/task");
    let fds_after = count_dir("/proc/self/fd");
    assert!(
        tasks_after <= tasks_before,
        "thread leak: before={tasks_before}, after={tasks_after}"
    );
    assert!(
        fds_after <= fds_before,
        "fd leak: before={fds_before}, after={fds_after}"
    );

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space_b)
        .expect("destroy space_b");
    plat.destroy_address_space(space_a)
        .expect("destroy space_a");
    host.release_region(code_reg.id).expect("release code");
}
